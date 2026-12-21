//! #1261 — the synchronous `full` compaction card must report the summariser's
//! real input, not the pre-window size.
//!
//! The Telegram breakdown card's `scope` row renders `input_tokens` as
//! `"<scope> <n> in · doc <m> · <ratio> payoff"`. The sync `full` path used to
//! pass `before_tokens` (the whole window the gate measured) into that slot,
//! but the path summarises only the LEADING chunk planned by
//! `plan_head_chunk` and keeps the tail verbatim — so the `in` figure and the
//! payoff ratio were overstated by the ratio of the window to the chunk
//! (measured live: `full 133K in · 56.1:1` for a 32,758-token summariser
//! call — the real ratio was ~13.8:1).
//!
//! This drives the real synchronous path through `enforce_context_budget` with
//! `background_compaction = false` and pins:
//!
//! - the emitted `CompactionSummary.input_tokens` equals the chunk's token
//!   sum (the same measure `plan_head_chunk` sized it with);
//! - it is strictly smaller than the window the gate was invoked against;
//! - the `tokens` row's before/after pair is untouched — only the input
//!   figure moves.

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use uuid::Uuid;

use crate::brain::agent::context::AgentContext;
use crate::brain::agent::service::compaction::{BudgetPhase, plan_head_chunk};
use crate::brain::agent::service::request_budget::compaction_summary_input_reserve;
use crate::brain::agent::service::{AgentService, ProgressCallback, ProgressEvent};
use crate::brain::provider::{
    ContentBlock, LLMRequest, LLMResponse, Message, Provider, ProviderStream, Role, StopReason,
    TokenUsage,
};
use crate::config::profile::{home_for_profile, with_profile_home_async};
use crate::db::Database;
use crate::services::ServiceContext;

const MODEL: &str = "mock-model";

const DOCUMENT: &str = "**Obligation status: OPEN**\n\n\
     ## 1. Summary\n\n\
     The leading chunk of this window was summarised for the #1261 input test.\n\n\
     ## 10. Context Manifest\n\
     ```context-manifest\n\
     active_skills:\n\
     \x20 - opencrabs-dev\n\
     discard_skills:\n\
     required_tools:\n\
     \x20 - bash\n\
     ```";

fn filler() -> String {
    "the quick brown fox jumps over the lazy dog ".repeat(200)
}

/// Fill a context past the 65% gate (well past 95%, like the head-cut fixture)
/// so the synchronous head-cut loop is the branch that runs.
fn context_over_95(window: usize) -> AgentContext {
    let mut context = AgentContext::new(Uuid::new_v4(), window);
    let mut i = 0usize;
    while context.context_usage_pct() <= 95.0 {
        context.add_message(Message::user(format!("msg-{i} {}", filler())));
        i += 1;
        assert!(i < 200, "fixture must reach the 90% floor");
    }
    assert!(
        context.messages.len() > 4,
        "the fixture needs a head AND a tail, or the cut has nothing to keep"
    );
    context
}

struct Summariser;

impl Summariser {
    fn answer(&self) -> LLMResponse {
        LLMResponse {
            id: "1261-response".to_string(),
            model: MODEL.to_string(),
            resolved_model: None,
            content: vec![ContentBlock::Text {
                text: DOCUMENT.to_string(),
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
}

#[async_trait]
impl Provider for Summariser {
    async fn complete(&self, _request: LLMRequest) -> crate::brain::provider::Result<LLMResponse> {
        Ok(self.answer())
    }

    async fn stream(&self, _request: LLMRequest) -> crate::brain::provider::Result<ProviderStream> {
        use crate::brain::provider::{ContentDelta, MessageDelta, StreamEvent, StreamMessage};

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
        Some(32_000)
    }

    fn calculate_cost(&self, _model: &str, _input: u32, _output: u32) -> f64 {
        0.0
    }
}

async fn service_with(provider: Arc<dyn Provider>) -> AgentService {
    let db = Database::connect_in_memory().await.unwrap();
    db.run_migrations().await.unwrap();
    let pool = db.pool().clone();
    let context = ServiceContext::new(pool);
    let mut config = crate::config::Config::default();
    config.agent.background_compaction = false;
    AgentService::new(provider, context, &config).await
}

fn recorder() -> (ProgressCallback, Arc<Mutex<Vec<ProgressEvent>>>) {
    let seen: Arc<Mutex<Vec<ProgressEvent>>> = Arc::new(Mutex::new(Vec::new()));
    let sink = seen.clone();
    let cb: ProgressCallback = Arc::new(move |_sid, event| {
        sink.lock().expect("events lock poisoned").push(event);
    });
    (cb, seen)
}

/// Run `f` under a throwaway profile home — a successful summariser writes its
/// document to the profile's daily memory log, which must never be the live
/// home.
async fn in_temp_home<F, T>(f: F) -> T
where
    F: std::future::Future<Output = T>,
{
    let profile = format!("1261-input-test-{}", Uuid::new_v4());
    let out = with_profile_home_async(Some(&profile), f).await;
    let home = home_for_profile(Some(&profile));
    let _ = std::fs::remove_dir_all(&home);
    out
}

#[tokio::test]
async fn sync_full_pass_reports_the_head_chunk_input_not_the_window() {
    in_temp_home(async {
        let service = service_with(Arc::new(Summariser)).await;
        let (cb, seen) = recorder();
        let mut context = context_over_95(32_000);
        let session_id = context.session_id;
        let before_raw = context.token_count;

        // The chunk the planner will size for this exact window (#996): the
        // same arithmetic `compact_head_chunk` runs, so the expected figure is
        // derived, not hard-coded.
        let max_input = context
            .max_tokens
            .saturating_sub(compaction_summary_input_reserve(None));
        let remove_tokens = context
            .effective_token_count()
            .saturating_sub(context.max_tokens * 50 / 100);
        let count = plan_head_chunk(&context.messages, remove_tokens, max_input, MODEL);
        assert!(
            count > 0 && count < context.messages.len(),
            "fixture must produce a head chunk smaller than the window (count={count})"
        );
        let expected_chunk: usize = context.messages[..count]
            .iter()
            .map(|m| AgentContext::estimate_tokens_static_for(m, MODEL))
            .sum();

        let outcome = service
            .enforce_context_budget(
                session_id,
                &mut context,
                MODEL,
                None,
                &Some(cb),
                BudgetPhase::MidLoop,
            )
            .await;
        assert!(
            outcome.is_some(),
            "the gate must have compacted the over-95% fixture"
        );

        let events = seen.lock().expect("events lock poisoned").clone();
        let event = events
            .iter()
            .find(|e| matches!(e, ProgressEvent::CompactionSummary { .. }))
            .expect("a successful sync compaction must emit CompactionSummary");

        let ProgressEvent::CompactionSummary {
            input_tokens,
            before_budget_tokens,
            before_tokens,
            ..
        } = event
        else {
            unreachable!("filtered for CompactionSummary");
        };

        assert_eq!(
            *input_tokens, expected_chunk,
            "the card's `in` must be the tokens the summariser was actually handed \
             (the head chunk), not the window"
        );
        assert!(
            *input_tokens < *before_budget_tokens,
            "the chunk is smaller than the pre-window it came from: chunk={} window={}",
            input_tokens,
            before_budget_tokens
        );
        assert!(
            *input_tokens < before_raw,
            "the chunk is smaller than the raw pre-window too: chunk={} raw={}",
            input_tokens,
            before_raw
        );
        assert_eq!(
            *before_tokens, before_raw,
            "the `tokens` row's before half stays the window — only `in` moves (#1261)"
        );
    })
    .await;
}

/// Fill a context until it carries at least `target` tokens — deeper than the
/// 95% fixture, so one head chunk (capped by the summariser's input budget)
/// cannot bring the window back under the 65% target and the loop must cut
/// more than once.
fn context_deep(window: usize, target: usize) -> AgentContext {
    let mut context = AgentContext::new(Uuid::new_v4(), window);
    let mut i = 0usize;
    while context.token_count < target {
        context.add_message(Message::user(format!("msg-{i} {}", filler())));
        i += 1;
        assert!(i < 200, "fixture must reach {target} tokens");
    }
    context
}

/// #1261 — a visit that lands more than one head cut reports the SUM of the
/// chunk inputs, not the last chunk alone and not the window. Each cut spends
/// its own summariser input, so the receipt's `in` figure is the total.
#[tokio::test]
async fn multi_cut_visit_sums_every_chunk_input() {
    in_temp_home(async {
        let service = service_with(Arc::new(Summariser)).await;
        let (cb, seen) = recorder();
        let mut context = context_deep(32_000, 60_000);
        let session_id = context.session_id;
        let before_raw = context.token_count;

        let max_input = context
            .max_tokens
            .saturating_sub(compaction_summary_input_reserve(None));
        let remove_tokens = context
            .effective_token_count()
            .saturating_sub(context.max_tokens * 50 / 100);
        assert!(
            remove_tokens > max_input,
            "fixture must force more than one head cut: effective={} remove={remove_tokens} \
             max_input={max_input}",
            context.effective_token_count()
        );

        let outcome = service
            .enforce_context_budget(
                session_id,
                &mut context,
                MODEL,
                None,
                &Some(cb),
                BudgetPhase::MidLoop,
            )
            .await;
        assert!(
            outcome.is_some(),
            "the gate must have compacted the deep fixture"
        );

        let events = seen.lock().expect("events lock poisoned").clone();
        let event = events
            .iter()
            .find(|e| matches!(e, ProgressEvent::CompactionSummary { .. }))
            .expect("a successful sync compaction must emit CompactionSummary");

        let ProgressEvent::CompactionSummary {
            input_tokens,
            before_budget_tokens,
            before_tokens,
            ..
        } = event
        else {
            unreachable!("filtered for CompactionSummary");
        };

        assert!(
            *input_tokens > max_input,
            "a multi-cut visit must report the SUM of every chunk's input, which exceeds one \
             chunk's {max_input}-token ceiling — got {}",
            input_tokens
        );
        assert!(
            *input_tokens < *before_budget_tokens,
            "the summed chunks are still smaller than the window they came from: input={} \
             window={}",
            input_tokens,
            before_budget_tokens
        );
        assert!(
            *input_tokens < before_raw,
            "the summed chunks are still smaller than the raw pre-window: input={} raw={before_raw}",
            input_tokens
        );
        assert_eq!(
            *before_tokens, before_raw,
            "the `tokens` row's before half stays the window — only `in` moves (#1261)"
        );
    })
    .await;
}
