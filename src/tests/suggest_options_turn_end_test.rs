//! `suggest_options` must END the turn, not re-enter the model.
//!
//! Incident (owner report, 2027-01-01, session
//! `2fbfb2f8-9b08-417a-aae8-c75edc1de1ea`): one question, FIVE answer bubbles.
//! The log shows why — five `suggest_options` calls, each followed by
//! `🛑 Turn halted by option-surface tool (suggest_options)`
//! (`tool_loop.rs:9099`) and then, 64 ms later, another
//! `llm-gateway streaming request`. The halt never ended the turn:
//!
//! * `break` at the halt site (`:9103`) is the LAST statement of the
//!   per-tool `for` body (`:8275`), so it exits nothing — the outer turn
//!   `loop` (:3032) simply iterates and calls the model again.
//! * `option_surface_halt_seen` is read only at `:6211` (a log branch) and
//!   `:6430` (the #541 phantom-kill exemption). Neither terminates anything.
//!
//! So the tool's own contract sentence — "If this is your final action of the
//! turn, the turn ends with the options pending the user's pick" — was never
//! implemented. Each iteration's prose was delivered as its own bubble, and
//! the Telegram dedup then had five near-identical messages to choose from
//! (`delivery.rs` "sent_bubbles count=5", "deleted 1 superseded").
//!
//! These are BEHAVIOURAL drives, not source sentinels: the contract is about
//! how many times the provider is invoked, which only a real turn can show.
//! `phantom_halt_exemption_test` still pins the #541 exemption's control flow
//! (it has to — the exemption's read sits inside an 8k-line async fn).
//!
//! #1352 note: with the turn ending on the rendering iteration, no text-only
//! iteration follows a surface, so the #541 exemption is a backstop rather
//! than a live arm. What must NOT break is the pairing: the answer prose and
//! the buttons are the SAME iteration's output, so the user gets one answer
//! with buttons — never five bubbles, never an answer with no buttons.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use serde_json::json;

use crate::brain::agent::service::{AgentService, ProgressCallback, ProgressEvent};
use crate::brain::provider::{
    ContentBlock, ContentDelta, LLMRequest, LLMResponse, MessageDelta, Provider, ProviderStream,
    Role, StopReason, StreamEvent, StreamMessage, TokenUsage,
};
use crate::brain::tools::ToolRegistry;
use crate::brain::tools::suggest_options::SuggestOptionsTool;
use crate::db::Database;
use crate::services::{ServiceContext, SessionService};

/// Counts provider invocations and answers with a fixed script.
///
/// `script` is consumed one entry per request; the last entry repeats, so a
/// runaway loop is bounded and observable (and never hangs the test).
struct ScriptedProvider {
    calls: Arc<AtomicUsize>,
    script: Vec<LLMResponse>,
}

impl ScriptedProvider {
    fn new(script: Vec<LLMResponse>) -> (Arc<Self>, Arc<AtomicUsize>) {
        let calls = Arc::new(AtomicUsize::new(0));
        (
            Arc::new(Self {
                calls: calls.clone(),
                script,
            }),
            calls,
        )
    }

    fn next_response(&self) -> LLMResponse {
        let n = self.calls.fetch_add(1, Ordering::SeqCst);
        self.script
            .get(n)
            .or_else(|| self.script.last())
            .expect("script must not be empty")
            .clone()
    }
}

#[async_trait]
impl Provider for ScriptedProvider {
    async fn complete(&self, _request: LLMRequest) -> crate::brain::provider::Result<LLMResponse> {
        Ok(self.next_response())
    }

    async fn stream(&self, request: LLMRequest) -> crate::brain::provider::Result<ProviderStream> {
        let response = self.complete(request).await?;
        let mut events = vec![Ok(StreamEvent::MessageStart {
            message: StreamMessage {
                id: response.id.clone(),
                model: response.model.clone(),
                role: Role::Assistant,
                usage: response.usage,
            },
        })];
        for (i, block) in response.content.iter().enumerate() {
            match block {
                ContentBlock::Text { text } => {
                    events.push(Ok(StreamEvent::ContentBlockStart {
                        index: i,
                        content_block: ContentBlock::Text {
                            text: String::new(),
                        },
                    }));
                    events.push(Ok(StreamEvent::ContentBlockDelta {
                        index: i,
                        delta: ContentDelta::TextDelta { text: text.clone() },
                    }));
                }
                ContentBlock::ToolUse { id, name, input } => {
                    events.push(Ok(StreamEvent::ContentBlockStart {
                        index: i,
                        content_block: ContentBlock::ToolUse {
                            id: id.clone(),
                            name: name.clone(),
                            input: serde_json::Value::Object(Default::default()),
                        },
                    }));
                    events.push(Ok(StreamEvent::ContentBlockDelta {
                        index: i,
                        delta: ContentDelta::InputJsonDelta {
                            partial_json: serde_json::to_string(input).unwrap_or_default(),
                        },
                    }));
                }
                other => {
                    events.push(Ok(StreamEvent::ContentBlockStart {
                        index: i,
                        content_block: other.clone(),
                    }));
                }
            }
            events.push(Ok(StreamEvent::ContentBlockStop { index: i }));
        }
        events.push(Ok(StreamEvent::MessageDelta {
            delta: MessageDelta {
                stop_reason: response.stop_reason,
                stop_sequence: None,
            },
            usage: response.usage,
        }));
        events.push(Ok(StreamEvent::MessageStop));
        Ok(Box::pin(futures::stream::iter(events)))
    }

    fn name(&self) -> &str {
        "scripted-provider"
    }

    fn default_model(&self) -> &str {
        "mock-model"
    }

    fn supported_models(&self) -> Vec<String> {
        vec!["mock-model".to_string()]
    }

    fn context_window(&self, _model: &str) -> Option<u32> {
        Some(4096)
    }

    fn calculate_cost(&self, _model: &str, _input: u32, _output: u32) -> f64 {
        0.0
    }
}

fn text_response(text: &str) -> LLMResponse {
    LLMResponse {
        id: "scripted".to_string(),
        model: "mock-model".to_string(),
        resolved_model: None,
        content: vec![ContentBlock::Text {
            text: text.to_string(),
        }],
        stop_reason: Some(StopReason::EndTurn),
        usage: TokenUsage {
            input_tokens: 10,
            output_tokens: 20,
            ..Default::default()
        },
        streaming_active_secs: None,
        tool_text_leak: false,
    }
}

/// The shape the model actually produced on 2027-01-01: an answer, plus the
/// option surface as a tool call in the same response.
fn answer_plus_options_response(answer: &str) -> LLMResponse {
    LLMResponse {
        content: vec![
            ContentBlock::Text {
                text: answer.to_string(),
            },
            ContentBlock::ToolUse {
                id: "call-options".to_string(),
                name: "suggest_options".to_string(),
                input: json!({ "options": ["Run the tests", "Ship it as is"] }),
            },
        ],
        stop_reason: Some(StopReason::ToolUse),
        ..text_response(answer)
    }
}

/// What the user's surface saw, in order. Delivery of an answer and its
/// buttons is an ORDERED pair, so a count alone cannot pin it: this records
/// the sequence.
#[derive(Debug, Default)]
struct Observed {
    /// `SuggestedOptions` surfaces rendered.
    surfaces: usize,
    /// `StripStreamedContent` self-heal strips (the phantom guard's observable).
    strips: usize,
    /// `IntermediateText` payloads, in emission order.
    intermediate: Vec<String>,
    /// Order of the two events that make one delivery pair.
    order: Vec<&'static str>,
}

fn recorder() -> (ProgressCallback, Arc<Mutex<Observed>>) {
    let seen: Arc<Mutex<Observed>> = Arc::new(Mutex::new(Observed::default()));
    let sink = seen.clone();
    let cb: ProgressCallback = Arc::new(move |_session, event| {
        let mut s = sink.lock().unwrap();
        match event {
            ProgressEvent::SuggestedOptions(_) => {
                s.surfaces += 1;
                s.order.push("options");
            }
            ProgressEvent::StripStreamedContent { .. } => {
                s.strips += 1;
            }
            ProgressEvent::IntermediateText { text, .. } => {
                // Streaming chunks explain the answer text; IntermediateText is
                // the one that carries the whole iteration's prose into the
                // channel flow, which is what the delivery path renders.
                if !text.trim().is_empty() {
                    s.intermediate.push(text);
                    s.order.push("answer");
                }
            }
            _ => {}
        }
    });
    (cb, seen)
}

fn registry_with_surface() -> Arc<ToolRegistry> {
    let registry = ToolRegistry::new();
    registry.register(Arc::new(SuggestOptionsTool));
    Arc::new(registry)
}

async fn turn_with(provider: Arc<ScriptedProvider>) -> (Observed, String) {
    let db = Database::connect_in_memory().await.unwrap();
    db.run_migrations().await.unwrap();
    let context = ServiceContext::new(db.pool().clone());
    let service = AgentService::new_for_test(provider.clone(), context.clone())
        .await
        .with_tool_registry(registry_with_surface())
        .with_auto_approve_tools(true);
    let session = SessionService::new(context)
        .create_session(Some("suggest_options turn end".to_string()))
        .await
        .unwrap();
    let (cb, seen) = recorder();

    let response = service
        .send_message_with_tools_and_callback(
            session.id,
            "Should I add the tests?".to_string(),
            None,
            None,
            None,
            Some(cb),
            "test",
            None,
            None,
            None,
        )
        .await;

    let observed = std::mem::take(&mut *seen.lock().unwrap());
    let content = response.map(|r| r.content).unwrap_or_else(|e| {
        panic!("the turn must end cleanly after the surface renders: {e:?}");
    });
    (observed, content)
}

// ── the contract ────────────────────────────────────────────────────────

#[tokio::test]
async fn the_turn_ends_on_the_iteration_that_rendered_the_option_surface() {
    // The owner's symptom, reduced: one answer, one surface, and the model
    // is asked NOTHING further. Pre-fix this provider is invoked twice — the
    // halt's `break` exits the per-tool `for`, the outer loop iterates, and
    // the model is re-entered, which is how one question became five bubbles.
    let (provider, calls) = ScriptedProvider::new(vec![
        answer_plus_options_response("Yes — two tests would cover it."),
        // If the loop re-enters the model, this is what the user would see
        // as another bubble on the same question.
        text_response("SECOND ANSWER — the loop re-entered the model."),
    ]);

    let (observed, content) = turn_with(provider).await;

    assert_eq!(
        calls.load(Ordering::SeqCst),
        1,
        "suggest_options must end the turn: the provider must be invoked ONCE \
         (a second request is the model being re-entered and re-answering the \
         same question — the 5-bubble defect)"
    );
    assert_eq!(
        observed.surfaces, 1,
        "the option surface must render exactly once per turn, got {:?}",
        observed.order
    );
    assert!(
        content.contains("Yes — two tests would cover it."),
        "the answer text must survive the turn end — the surface is a trailer, \
         not a replacement: {content:?}"
    );
    assert!(
        !content.contains("SECOND ANSWER"),
        "no second answer may reach the user: {content:?}"
    );
}

#[tokio::test]
async fn the_answer_and_its_buttons_are_delivered_as_one_pair() {
    // The risk the termination creates: with no trailing text iteration there
    // is nothing for the options-pending reclaim to lift, so if the surface
    // were attached to nothing (or the answer landed with no buttons) the fix
    // would have traded five bubbles for zero buttons. Both halves must come
    // from the SAME iteration, in order: answer text, then the surface.
    let (provider, calls) = ScriptedProvider::new(vec![answer_plus_options_response(
        "Yes — two tests would cover it.",
    )]);

    let (observed, content) = turn_with(provider).await;

    assert_eq!(
        calls.load(Ordering::SeqCst),
        1,
        "one model invocation only — the pair is one iteration's output"
    );
    assert!(
        observed
            .intermediate
            .iter()
            .any(|t| t.contains("Yes — two tests would cover it.")),
        "the answer prose must reach the channel flow on the terminating \
         iteration, got {:?}",
        observed.intermediate
    );
    assert_eq!(
        observed.order,
        vec!["answer", "options"],
        "the delivery pair must be answer-then-buttons with nothing in between \
         and nothing after — got {:?}",
        observed.order
    );
    assert!(
        content.contains("Yes — two tests would cover it."),
        "the returned content must carry the same answer the surface trails: {content:?}"
    );
}

// ── positive control: the phantom guard must not go mute ────────────────

#[tokio::test]
async fn a_genuine_skipped_announcement_is_still_phantom_killed() {
    // The exemption this change rewires (#541) suppresses the kill for a
    // text-only iteration that FOLLOWS a rendered surface. If the exemption
    // were widened to "any text-only iteration", the guard would go mute and
    // a model that narrates instead of acting would sail through. This turn
    // never renders a surface, so the kill must still fire.
    let (provider, calls) = ScriptedProvider::new(vec![
        // Verified to fire `has_phantom_tool_intent_no_tools` in
        // `phantom_post_success_exemption_test::standard_phantom_detector_still_fires_on_zero_tool_case`.
        text_response("Good, on main. Let me dig into the delete invitation endpoint."),
        text_response("The tree is clean."),
    ]);

    let (observed, _content) = turn_with(provider).await;

    assert!(
        observed.strips >= 1,
        "a genuine skipped-announcement iteration must still be phantom-stripped \
         (StripStreamedContent) — the #541 exemption must not disarm the guard"
    );
    assert!(
        calls.load(Ordering::SeqCst) >= 2,
        "the phantom guard must re-enter the model with its correction nudge \
         (1 call means the kill never fired): {}",
        calls.load(Ordering::SeqCst)
    );
}
