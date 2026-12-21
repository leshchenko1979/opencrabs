//! Regression for #1264: reasoning must not be persisted for providers whose
//! encoder never sends it back, and the empty-answer nudge must not leave a
//! `ContentBlock::Thinking` stub in the live turn.
//!
//! Two unconditional writes put reasoning where it does not belong:
//!
//! 1. `run_tool_loop` appended `<!-- reasoning --> … <!-- /reasoning -->` to
//!    `messages.content` on every iteration regardless of provider. Measured on
//!    one DeepSeek session (400 newest assistant rows): 372 rows carried the
//!    block, 18.9 MB; across 800 rows reasoning was 49 % of stored message
//!    chars of a 1.8 GB DB. `preserve_thinking` is false for DeepSeek/GLM/
//!    MiniMax, the encoder omits `reasoning_content`, and the reload clean
//!    strips the markers anyway — the block is dead weight in the DB.
//!
//! 2. The empty-answer nudge added `helpers::assistant_reasoning_stub(..)` — a
//!    message whose only block is `ContentBlock::Thinking` — to the LIVE
//!    `context.messages`. The drop-on-receipt strip in the normal assistant
//!    path never runs on the nudge arm, so for `!keep_thinking_through_turn`
//!    providers the block rode every remaining iteration of the turn (and
//!    inflated `token_count`) while being dropped by the encoder regardless.
//!
//! The gate is `preserve_thinking(base_url, model)` for persistence and
//! `keep_thinking_through_turn(base_url, model)` for the stub; the live TUI
//! reasoning events are untouched. A preserve provider (DashScope Qwen) keeps
//! both, pinned here so the gates cannot be "fixed" by dropping the block
//! everywhere.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;

use crate::brain::agent::service::AgentService;
use crate::brain::provider::{
    ContentBlock, ContentDelta, LLMRequest, LLMResponse, MessageDelta, Provider, ProviderError,
    ProviderStream, Role, StopReason, StreamEvent, StreamMessage, TokenUsage,
};
use crate::db::Database;
use crate::services::{MessageService, ServiceContext, SessionService};

/// First turn: reasoning only — no visible text, no tool calls. Triggers the
/// empty-answer nudge (`should_nudge_empty_answer(1, false, "")`).
const REASONING_ONE: &str =
    "The user asked a factual question. I know the answer without any tool.";
/// Second turn: reasoning plus the visible answer the turn delivers.
const REASONING_TWO: &str = "No tools needed here; state the number plainly.";
const ANSWER: &str = "The answer to your question is forty-two.";

/// One scripted streamed reply: optional reasoning chunks + optional text.
#[derive(Clone, Copy)]
struct Turn {
    reasoning: &'static str,
    text: &'static str,
}

fn events_for(turn: Turn, model: &str) -> Vec<Result<StreamEvent, ProviderError>> {
    let mut events = vec![
        Ok(StreamEvent::MessageStart {
            message: StreamMessage {
                id: "scripted-1264".to_string(),
                model: model.to_string(),
                role: Role::Assistant,
                usage: TokenUsage {
                    input_tokens: 5,
                    ..Default::default()
                },
            },
        }),
        // The OpenAI-compat encoder always opens a Text block before a
        // ReasoningDelta lands the delta is only consumed when
        // `index < block_states.len()` (helpers.rs).
        Ok(StreamEvent::ContentBlockStart {
            index: 0,
            content_block: ContentBlock::Text {
                text: String::new(),
            },
        }),
    ];
    if !turn.reasoning.is_empty() {
        events.push(Ok(StreamEvent::ContentBlockDelta {
            index: 0,
            delta: ContentDelta::ReasoningDelta {
                text: turn.reasoning.to_string(),
            },
        }));
    }
    if !turn.text.is_empty() {
        events.push(Ok(StreamEvent::ContentBlockDelta {
            index: 0,
            delta: ContentDelta::TextDelta {
                text: turn.text.to_string(),
            },
        }));
    }
    events.push(Ok(StreamEvent::ContentBlockStop { index: 0 }));
    events.push(Ok(StreamEvent::MessageDelta {
        delta: MessageDelta {
            stop_reason: Some(StopReason::EndTurn),
            stop_sequence: None,
        },
        usage: TokenUsage {
            input_tokens: 5,
            output_tokens: 7,
            ..Default::default()
        },
    }));
    events.push(Ok(StreamEvent::MessageStop));
    events
}

/// Serves a fixed script of streamed turns and records every `LLMRequest` it
/// is handed, so assertions read the exact wire request the loop would send.
struct ScriptedProvider {
    base_url: &'static str,
    model: &'static str,
    turns: Mutex<VecDeque<Turn>>,
    requests: Arc<Mutex<Vec<LLMRequest>>>,
}

impl ScriptedProvider {
    fn new(
        base_url: &'static str,
        model: &'static str,
        turns: Vec<Turn>,
    ) -> (Self, Arc<Mutex<Vec<LLMRequest>>>) {
        let requests = Arc::new(Mutex::new(Vec::new()));
        (
            Self {
                base_url,
                model,
                turns: Mutex::new(turns.into()),
                requests: Arc::clone(&requests),
            },
            requests,
        )
    }
}

#[async_trait]
impl Provider for ScriptedProvider {
    /// One-shot non-streaming call: the background auto-title task uses this,
    /// so it must NOT consume the stream script.
    async fn complete(&self, _request: LLMRequest) -> crate::brain::provider::Result<LLMResponse> {
        Ok(LLMResponse {
            id: "scripted-title".to_string(),
            model: self.model.to_string(),
            resolved_model: None,
            content: vec![ContentBlock::Text {
                text: "Session Title".to_string(),
            }],
            stop_reason: Some(StopReason::EndTurn),
            usage: TokenUsage {
                input_tokens: 5,
                output_tokens: 3,
                ..Default::default()
            },
            streaming_active_secs: None,
            tool_text_leak: false,
        })
    }

    async fn stream(&self, request: LLMRequest) -> crate::brain::provider::Result<ProviderStream> {
        self.requests.lock().unwrap().push(request);
        let turn = self
            .turns
            .lock()
            .unwrap()
            .pop_front()
            .expect("provider script exhausted — loop called stream more times than scripted");
        let events = events_for(turn, self.model);
        Ok(Box::pin(futures::stream::iter(events)))
    }

    fn name(&self) -> &str {
        "scripted-1264"
    }

    fn base_url(&self) -> Option<&str> {
        Some(self.base_url)
    }

    fn default_model(&self) -> &str {
        self.model
    }

    fn supported_models(&self) -> Vec<String> {
        vec![self.model.to_string()]
    }

    fn context_window(&self, _model: &str) -> Option<u32> {
        Some(200_000)
    }

    fn calculate_cost(&self, _model: &str, _input: u32, _output: u32) -> f64 {
        0.0
    }
}

/// Every `Message.content` block across the request, as the provider sees it.
fn blocks_of(request: &LLMRequest) -> Vec<ContentBlock> {
    request
        .messages
        .iter()
        .flat_map(|m| m.content.iter())
        .cloned()
        .collect()
}

fn thinking_texts(request: &LLMRequest) -> Vec<String> {
    blocks_of(request)
        .into_iter()
        .filter_map(|b| match b {
            ContentBlock::Thinking { thinking, .. } => Some(thinking),
            _ => None,
        })
        .collect()
}

fn text_of(request: &LLMRequest) -> String {
    blocks_of(request)
        .into_iter()
        .filter_map(|b| match b {
            ContentBlock::Text { text } => Some(text),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Drive one tool-loop turn whose first scripted reply is reasoning-only
/// (nudged) and whose second carries the visible answer.
async fn run_nudged_turn(
    base_url: &'static str,
    model: &'static str,
) -> (String, Vec<LLMRequest>, Vec<crate::db::models::Message>) {
    let db = Database::connect_in_memory().await.unwrap();
    db.run_migrations().await.unwrap();
    let context = ServiceContext::new(db.pool().clone());

    let (provider, requests) = ScriptedProvider::new(
        base_url,
        model,
        vec![
            Turn {
                reasoning: REASONING_ONE,
                text: "",
            },
            Turn {
                reasoning: REASONING_TWO,
                text: ANSWER,
            },
        ],
    );
    let service = AgentService::new_for_test(Arc::new(provider), context.clone()).await;

    let session = SessionService::new(context.clone())
        .create_session(Some("Reasoning Drop 1264".to_string()))
        .await
        .unwrap();

    let response = service
        .send_message_with_tools(session.id, "What is the answer?".to_string(), None)
        .await
        .expect("turn must complete");

    let captured = requests.lock().unwrap().clone();
    let rows = MessageService::new(context)
        .list_messages_for_session(session.id)
        .await
        .expect("rows readable");
    (response.content, captured, rows)
}

// ─── non-preserve provider: DeepSeek behind api.inferhub.dev ─────────

#[tokio::test]
async fn deepseek_inferhub_persists_no_reasoning_block() {
    let (content, captured, rows) =
        run_nudged_turn("https://api.inferhub.dev/v1", "cb/deepseek-v4.1-flash").await;

    assert!(
        content.contains(ANSWER),
        "the visible answer must still be delivered: {content:?}"
    );

    // The nudge fired (two provider calls: the empty reasoned turn, then the
    // answer) — the gate must not have suppressed the nudge itself.
    assert_eq!(
        captured.len(),
        2,
        "expected the empty-reasoning nudge to re-issue exactly one request"
    );

    let assistant_rows: Vec<_> = rows.iter().filter(|m| m.role == "assistant").collect();
    assert!(!assistant_rows.is_empty(), "assistant row must exist");
    assert!(
        assistant_rows.iter().any(|m| m.content.contains(ANSWER)),
        "the visible answer must be persisted: {:?}",
        assistant_rows
            .iter()
            .map(|m| &m.content)
            .collect::<Vec<_>>()
    );
    for row in &assistant_rows {
        assert!(
            !row.content.contains("<!-- reasoning -->")
                && !row.content.contains("<!-- /reasoning -->"),
            "non-preserve provider must persist no reasoning marker:\n{}",
            row.content
        );
        assert!(
            !row.content.contains(REASONING_ONE) && !row.content.contains(REASONING_TWO),
            "non-preserve provider must persist no reasoning body:\n{}",
            row.content
        );
    }
}

#[tokio::test]
async fn deepseek_inferhub_nudge_adds_no_thinking_stub_to_live_context() {
    let (_content, captured, _rows) =
        run_nudged_turn("https://api.inferhub.dev/v1", "cb/deepseek-v4.1-flash").await;

    assert_eq!(captured.len(), 2, "nudge must re-issue exactly one request");
    let after_nudge = &captured[1];

    // The nudge message is still there — only the stub was dropped.
    let text = text_of(after_nudge);
    assert!(
        text.contains("only internal reasoning"),
        "the empty-answer nudge itself must be kept:\n{text}"
    );

    let thinking = thinking_texts(after_nudge);
    assert!(
        thinking.is_empty(),
        "non-preserve provider must get no Thinking block in the live context: {thinking:?}"
    );
    assert!(
        !text.contains(REASONING_ONE) && !text.contains(REASONING_TWO),
        "live context must not carry reasoning for this provider:\n{text}"
    );
}

// ─── preserve provider: DashScope Qwen keeps both ─────────────────────

#[tokio::test]
async fn qwen_preserve_provider_keeps_persisted_reasoning_block() {
    let (content, captured, rows) = run_nudged_turn(
        "https://dashscope.aliyuncs.com/compatible-mode/v1",
        "qwen3.8-max-preview",
    )
    .await;

    assert!(content.contains(ANSWER), "answer delivered: {content:?}");
    assert_eq!(captured.len(), 2, "nudge re-issued one request");

    let persisted: String = rows
        .iter()
        .filter(|m| m.role == "assistant")
        .map(|m| m.content.as_str())
        .collect::<Vec<_>>()
        .join("\n");

    assert!(
        persisted.contains("<!-- reasoning -->") && persisted.contains("<!-- /reasoning -->"),
        "preserve provider must keep the stored reasoning block:\n{persisted}"
    );
    assert!(
        persisted.contains(REASONING_ONE),
        "the first turn's reasoning must be persisted for a preserve provider:\n{persisted}"
    );
}

#[tokio::test]
async fn qwen_preserve_provider_keeps_the_thinking_stub() {
    let (_content, captured, _rows) = run_nudged_turn(
        "https://dashscope.aliyuncs.com/compatible-mode/v1",
        "qwen3.8-max-preview",
    )
    .await;

    assert_eq!(captured.len(), 2, "nudge re-issued one request");
    let after_nudge = &captured[1];

    let thinking = thinking_texts(after_nudge);
    assert!(
        thinking.iter().any(|t| t == REASONING_ONE),
        "preserve provider must still receive the reasoning stub: {thinking:?}"
    );
    assert!(
        text_of(after_nudge).contains("only internal reasoning"),
        "the nudge itself must be present"
    );
}
