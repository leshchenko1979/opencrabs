//! #1210: `/compact` must render the post-compaction breakdown card.
//!
//! The card had exactly ONE emitter — `AgentService::note_compaction_success`,
//! the only constructor of `ProgressEvent::CompactionSummary`. `compact_context`
//! never called it, so a manual compaction's entire user-visible output was the
//! one-line confirmation. That is why the card could not be forced to verify
//! #1208 on the deployed binary: no path a person can invoke emitted one.
//!
//! So the property pinned here is not "the card renders correctly" — #824 and
//! #1208 own that, and `compaction_breakdown_test.rs` covers it. What is pinned
//! is that the EVENT EXISTS at all, carrying the figures the card needs on the
//! one basis it prints:
//!
//! - a `CompactionSummary` arrives at the progress callback;
//! - `before_budget_tokens` / `after_budget_tokens` / `after_budget_pct` are the
//!   card's `tokens` and `fill` rows, so they must move DOWN together (a
//!   compaction that freed room cannot report growth — #1208's defect);
//! - `truncated` is carried as a flag, so a cut document renders the "no
//!   summary (truncated)" card rather than silence (#994);
//! - and a `/compact` does not arm either brake (#1210's second half: a user
//!   command must not disarm the automatic safety net).
//!
//! Driven through the real `compact_context`, not a re-implementation: the
//! defect was a missing call on the production path, so a test of the pieces
//! would have passed while it was live.

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use uuid::Uuid;

use crate::brain::agent::context::AgentContext;
use crate::brain::agent::service::{AgentService, ProgressCallback, ProgressEvent};
use crate::brain::provider::{
    ContentBlock, LLMRequest, LLMResponse, Message, Provider, ProviderStream, Role, StopReason,
    TokenUsage,
};
use crate::config::profile::{home_for_profile, with_profile_home_async};
use crate::db::Database;
use crate::services::ServiceContext;

const MODEL: &str = "mock-model";

/// A continuation document that satisfies the §0 + manifest gate, so the
/// compaction lands as a real summary rather than the truncated notice.
const DOCUMENT: &str = "**Obligation status: OPEN**\n\n\
     ## 1. Summary\n\n\
     The pre-compaction window was summarised for the #1210 receipt test.\n\n\
     ## 10. Context Manifest\n\
     ```context-manifest\n\
     active_skills:\n\
     \x20 - opencrabs-dev\n\
     discard_skills:\n\
     required_tools:\n\
     \x20 - bash\n\
     ```";

/// Returns `DOCUMENT`, or an empty cut document when `cut` is set — the #994
/// shape a reasoning model produces when it spends the allowance thinking.
struct Summariser {
    cut: bool,
}

impl Summariser {
    fn answer(&self) -> LLMResponse {
        LLMResponse {
            id: "1210-response".to_string(),
            model: MODEL.to_string(),
            resolved_model: None,
            content: if self.cut {
                Vec::new()
            } else {
                vec![ContentBlock::Text {
                    text: DOCUMENT.to_string(),
                }]
            },
            stop_reason: Some(if self.cut {
                StopReason::MaxTokens
            } else {
                StopReason::EndTurn
            }),
            usage: TokenUsage {
                input_tokens: 100,
                output_tokens: 40,
                ..Default::default()
            },
            streaming_active_secs: None,
            tool_text_leak: false,
        }
    }
}

#[async_trait]
impl Provider for Summariser {
    async fn complete(&self, _request: LLMRequest) -> crate::brain::provider::Result<LLMResponse> {
        Ok(self.answer())
    }

    async fn stream(&self, _request: LLMRequest) -> crate::brain::provider::Result<ProviderStream> {
        use crate::brain::provider::{ContentDelta, MessageDelta, StreamEvent, StreamMessage};

        // Both arms are implemented: the compaction path streams unless the CLI
        // handles tools, so recording only `complete` would record nothing.
        let response = self.answer();
        let mut events = vec![Ok(StreamEvent::MessageStart {
            message: StreamMessage {
                id: response.id.clone(),
                model: response.model.clone(),
                role: Role::Assistant,
                usage: response.usage,
            },
        })];
        for (i, block) in response.content.iter().enumerate() {
            if let ContentBlock::Text { text } = block {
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
                events.push(Ok(StreamEvent::ContentBlockStop { index: i }));
            }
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
        "summariser-mock"
    }

    fn default_model(&self) -> &str {
        MODEL
    }

    fn supported_models(&self) -> Vec<String> {
        vec![MODEL.to_string()]
    }

    fn context_window(&self, _model: &str) -> Option<u32> {
        Some(200_000)
    }

    fn calculate_cost(&self, _model: &str, _input: u32, _output: u32) -> f64 {
        0.0
    }
}

/// A window with real content to summarise: a few turns of prose, well under
/// any gate — `/compact` is not budget-gated, which is the whole point.
fn context_with_history(window: usize) -> AgentContext {
    let mut context = AgentContext::new(Uuid::new_v4(), window);
    let body = "the quick brown fox jumps over the lazy dog ".repeat(120);
    for i in 0..6 {
        context.add_message(Message::user(format!("turn-{i} {body}")));
    }
    context
}

/// A service whose background compaction is OFF: with it on, the budget path
/// spawns a summariser task and this synchronous path is not the one under test.
async fn service_with(provider: Arc<dyn Provider>) -> AgentService {
    let db = Database::connect_in_memory().await.unwrap();
    db.run_migrations().await.unwrap();
    let pool = db.pool().clone();
    let context = ServiceContext::new(pool);
    let mut config = crate::config::Config::default();
    config.agent.background_compaction = false;
    AgentService::new(provider, context, &config).await
}

/// Collects every `ProgressEvent` the compaction emits.
fn recorder() -> (ProgressCallback, Arc<Mutex<Vec<ProgressEvent>>>) {
    let seen: Arc<Mutex<Vec<ProgressEvent>>> = Arc::new(Mutex::new(Vec::new()));
    let sink = seen.clone();
    let cb: ProgressCallback = Arc::new(move |_sid, event| {
        sink.lock().expect("events lock poisoned").push(event);
    });
    (cb, seen)
}

/// Run `f` under a throwaway profile home.
///
/// A successful summariser writes its document to the profile's daily memory
/// log, which must never be the live home — and `None` resolves the REAL default
/// profile, so passing it here would write into a running daemon's memory.
async fn in_temp_home<F, T>(f: F) -> T
where
    F: std::future::Future<Output = T>,
{
    let profile = format!("1210-card-test-{}", Uuid::new_v4());
    let out = with_profile_home_async(Some(&profile), f).await;
    let home = home_for_profile(Some(&profile));
    let _ = std::fs::remove_dir_all(&home);
    out
}

/// Pull the `CompactionSummary` out of the recorded stream, if any.
fn summary_event(events: &[ProgressEvent]) -> Option<&ProgressEvent> {
    events
        .iter()
        .find(|e| matches!(e, ProgressEvent::CompactionSummary { .. }))
}

/// The regression #1210 asks for: a manual compaction reaches the one emitter.
#[tokio::test]
async fn a_manual_compaction_emits_the_breakdown_card() {
    // A throwaway profile home: a successful summariser writes its document to
    // the profile's daily memory log, which must never be the live home.
    in_temp_home(async {
        let service = service_with(Arc::new(Summariser { cut: false })).await;
        let (cb, seen) = recorder();
        let mut context = context_with_history(200_000);
        let session_id = context.session_id;

        let applied = service
            .compact_context_for_test(session_id, &mut context, MODEL, Some(&cb))
            .await
            .expect("a healthy summariser must compact");

        assert!(
            !applied.truncated,
            "the fixture document satisfies the §0 + manifest gate, so this must be a summary"
        );

        let events = seen.lock().expect("events lock poisoned").clone();
        let event = summary_event(&events).unwrap_or_else(|| {
            panic!(
                "a /compact must emit CompactionSummary, or no card can render (#1210). \
                 Events seen: {}",
                events.len()
            )
        });

        let ProgressEvent::CompactionSummary {
            before_pct,
            before_budget_tokens,
            after_budget_tokens,
            after_budget_pct,
            truncated,
            summary,
            ..
        } = event
        else {
            unreachable!("summary_event only returns CompactionSummary");
        };

        // #1208: the card's `tokens` and `fill` rows share ONE basis, so a pass
        // that freed room must move both down. Reporting growth beside a fill
        // drop is exactly the defect #1208 fixed, and it would be re-introduced
        // here by feeding this event the raw local estimate.
        assert!(
            after_budget_tokens < before_budget_tokens,
            "the card's tokens row must show the drop: {before_budget_tokens} -> \
             {after_budget_tokens}"
        );
        assert!(
            after_budget_pct < before_pct,
            "the card's fill row must show the drop: {before_pct:.1}% -> {after_budget_pct:.1}%"
        );
        assert!(
            !*truncated,
            "a healthy document is not a truncated one, and the card renders that bit"
        );
        assert!(
            summary.contains("Obligation status"),
            "the card renders the document's own text; an empty summary would be the \
             #994 truncation shape"
        );
    })
    .await;
}

/// The other half: a CUT document still receipts, and says it was cut.
///
/// Silence here would be the #994 failure again — the window came down, and the
/// user is told nothing about what happened to their summary.
#[tokio::test]
async fn a_cut_document_still_emits_a_card_flagged_truncated() {
    in_temp_home(async {
        let service = service_with(Arc::new(Summariser { cut: true })).await;
        let (cb, seen) = recorder();
        let mut context = context_with_history(200_000);
        let session_id = context.session_id;

        let applied = service
            .compact_context_for_test(session_id, &mut context, MODEL, Some(&cb))
            .await
            .expect("a cut document is refused, not an error");

        assert!(applied.truncated, "a MaxTokens cut is not a summary (#994)");

        let events = seen.lock().expect("events lock poisoned").clone();
        let event = summary_event(&events)
            .expect("a cut document still compacted the window and must receipt");

        let ProgressEvent::CompactionSummary {
            truncated, summary, ..
        } = event
        else {
            unreachable!("summary_event only returns CompactionSummary");
        };
        assert!(
            *truncated,
            "the card renders 'no summary (truncated)' off this bit; false would claim a \
             document that does not exist"
        );
        assert!(
            summary.is_empty(),
            "a cut document leaves nothing to persist or render"
        );
    })
    .await;
}

/// #1210's second half: `/compact` must not arm either automatic brake.
///
/// Routing `Manual` through `note_compaction_success` gave it the loop-guard and
/// non-reducing streaks for free. Neither may count a user command: two
/// deliberate `/compact` calls with no tool result between them would otherwise
/// suppress the automatic gate on a window that never had a fill problem.
#[tokio::test]
async fn a_manual_compaction_arms_neither_brake() {
    use crate::brain::agent::service::compaction::trigger_counts_toward_brakes;
    use crate::brain::agent::service::compaction_event::CompactionTrigger;

    assert!(
        !trigger_counts_toward_brakes(CompactionTrigger::Manual),
        "a user request at any fill level is not a fill measurement"
    );

    in_temp_home(async {
        let service = service_with(Arc::new(Summariser { cut: false })).await;
        let (cb, _seen) = recorder();
        let mut context = context_with_history(200_000);
        let session_id = context.session_id;

        service
            .compact_context_for_test(session_id, &mut context, MODEL, Some(&cb))
            .await
            .expect("the fixture must compact, or the streak assertion proves nothing");

        let state = service.compaction_state(session_id);
        assert_eq!(
            state.compaction_streak, 0,
            "a manual compaction must not raise the #438 loop-guard streak"
        );
        assert_eq!(
            state.non_reducing_streak, 0,
            "a manual compaction must not arm the #833 non-reducing brake"
        );
    })
    .await;
}
