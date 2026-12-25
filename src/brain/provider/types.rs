//! Core types for LLM provider abstraction
//!
//! Defines common types used across all LLM providers.

use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use uuid::Uuid;

/// Role of a message in the conversation
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    /// User message
    User,
    /// Assistant message
    Assistant,
    /// System message (not all providers support this)
    System,
}

/// A message in the conversation
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Message {
    /// Role of the message sender
    pub role: Role,
    /// Content blocks of the message
    pub content: Vec<ContentBlock>,
    /// The `messages.kind` this message was loaded from or written as, when
    /// known (#1308).
    ///
    /// Never reaches the wire: `#[serde(skip)]` keeps it out of the request
    /// body a provider sees, and a deserialized message reads `None`. `None`
    /// means "nobody recorded it" — the two in-memory marker readers then fall
    /// back to the banner bytes exactly as they did before the column existed.
    /// A reader that finds `Some` answers from the column and never sniffs.
    #[serde(skip)]
    pub kind: Option<crate::db::models::MessageKind>,
}

impl Message {
    /// Create a new user message with text content
    pub fn user(text: impl Into<String>) -> Self {
        Self {
            role: Role::User,
            content: vec![ContentBlock::Text { text: text.into() }],
            kind: None,
        }
    }

    /// Create a new assistant message with text content
    pub fn assistant(text: impl Into<String>) -> Self {
        Self {
            role: Role::Assistant,
            content: vec![ContentBlock::Text { text: text.into() }],
            kind: None,
        }
    }

    /// Create a new system message with text content
    pub fn system(text: impl Into<String>) -> Self {
        Self {
            role: Role::System,
            content: vec![ContentBlock::Text { text: text.into() }],
            kind: None,
        }
    }

    /// Stamp this message with the `messages.kind` it is recorded as (#1308).
    ///
    /// For the in-memory builders that know what they just built — the
    /// compaction markers — so a reader can answer from the field instead of
    /// re-reading the banner. Does not affect serialization.
    pub fn with_kind(mut self, kind: crate::db::models::MessageKind) -> Self {
        self.kind = Some(kind);
        self
    }
}

/// Content block in a message
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ContentBlock {
    /// Plain text content
    Text { text: String },
    /// Image content (base64 or URL)
    Image { source: ImageSource },
    /// Tool use request from assistant
    ToolUse {
        id: String,
        name: String,
        input: serde_json::Value,
    },
    /// Tool result from user
    ToolResult {
        tool_use_id: String,
        content: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        is_error: Option<bool>,
    },
    /// Thinking/reasoning content (extended thinking)
    Thinking {
        thinking: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        signature: Option<String>,
    },
}

/// Image source for image content blocks
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ImageSource {
    /// Base64-encoded image
    Base64 { media_type: String, data: String },
    /// Image URL
    Url { url: String },
}

/// LLM request parameters
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LLMRequest {
    /// Model to use
    pub model: String,
    /// Conversation messages
    pub messages: Vec<Message>,
    /// The system brain, as ONE string. Providers that support prefix caching
    /// stamp cache_control on it; the volatile per-session lines (Runtime Info:
    /// model / provider / working directory / date) ride inside it rather than
    /// in a second uncached block — [`LLMRequest::with_system`] carries why the
    /// two-block split was removed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub system: Option<String>,
    /// Available tools
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tools: Option<Vec<Tool>>,
    /// Temperature (0.0-1.0)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub temperature: Option<f32>,
    /// Maximum tokens to generate
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<u32>,
    /// Suppress provider-side reasoning for THIS request (#778).
    ///
    /// Set by a caller whose output is itself the payload — the compaction
    /// summariser. There, every reasoning token comes out of the same
    /// allowance the document needs, so a reasoning model can spend the whole
    /// budget thinking and return no document at all: measured 2026-10-15,
    /// 42 `MaxTokens` stops in one day with all 5500 output tokens spent on
    /// reasoning, 8 of them emitting nothing (#778).
    #[serde(skip)]
    pub disable_reasoning: bool,
    /// Whether to stream the response
    #[serde(skip)]
    pub stream: bool,
    /// Additional metadata
    #[serde(skip_serializing_if = "Option::is_none")]
    pub metadata: Option<HashMap<String, String>>,
    /// Working directory for proxy-aware providers (not serialized to API)
    #[serde(skip)]
    pub working_directory: Option<String>,
    /// Session ID — used by CLI providers to isolate sessions via --session-id
    #[serde(skip)]
    pub session_id: Option<Uuid>,
}

impl LLMRequest {
    /// Create a new LLM request
    pub fn new(model: impl Into<String>, messages: Vec<Message>) -> Self {
        Self {
            model: model.into(),
            messages,
            system: None,
            tools: None,
            temperature: None,
            max_tokens: None,
            disable_reasoning: false,
            stream: false,
            metadata: None,
            working_directory: None,
            session_id: None,
        }
    }

    /// The system prompt. Exactly one payload, never a pair of blocks — see
    /// [`LLMRequest::with_system`].
    pub fn system_full(&self) -> Option<String> {
        self.system.clone()
    }

    /// Set the system brain as a SINGLE string.
    ///
    /// This is the ONLY shape a request carries, and the constraint is not
    /// cosmetic: a 2-part (array) system message makes the [OI]-compatible
    /// endpoints — qwen Model Studio, modelscope, zhipu and the other fallbacks
    /// — stop emitting tool calls, so the agent narrates endlessly and never
    /// acts (#693). A single string is the shape every provider reliably calls
    /// tools with, and the prompt-cache hit the split was meant to buy is not
    /// worth a model that will not act.
    ///
    /// The cache cost of carrying the volatile lines inline is bounded: they are
    /// the Runtime Info block's per-session header (model, provider, date-only
    /// timestamp) plus the four other appends `ONTOLOGY.md` §Request anatomy
    /// lists as the closed volatile set, so a prefix break costs one re-read per
    /// session start or file edit, not per turn. The working directory is NOT
    /// one of them — it rides the newest user message.
    pub fn with_system(mut self, system: impl Into<String>) -> Self {
        self.system = Some(system.into());
        self
    }

    /// Set tools
    pub fn with_tools(mut self, tools: Vec<Tool>) -> Self {
        self.tools = Some(tools);
        self
    }

    /// Set temperature
    pub fn with_temperature(mut self, temperature: f32) -> Self {
        self.temperature = Some(temperature);
        self
    }

    /// Set max tokens
    pub fn with_max_tokens(mut self, max_tokens: u32) -> Self {
        self.max_tokens = Some(max_tokens);
        self
    }

    /// The one constructor for a request that belongs to a session.
    ///
    /// Every request this agent sends carries the same three pieces of session
    /// identity, and each was stamped by hand at the call site. Ten of the
    /// twelve sites sit in `run_tool_loop_inner` — the retry, compaction-retry
    /// and fallback blocks that rebuild the request mid-turn — and every one of
    /// them had to remember all three fields. That is a shape with no reason to
    /// be repeated: the working directory is what proxy-aware providers forward
    /// and what a `cd` mutates, the session id is what CLI providers isolate a
    /// conversation with (`--session-id`), and the allowance is bounded by this
    /// session's own context window.
    ///
    /// Why it exists: twelve call sites carried this same three-field stamp by
    /// hand, ten of them inside `run_tool_loop_inner`'s retry / compaction-retry
    /// / fallback blocks. Measured at `b814c08bb`, every one of them did stamp
    /// all three fields correctly, so this is a de-duplication, not a bug fix:
    /// what it removes is the chance that the NEXT rebuild block forgets the
    /// pair, which is a silent failure — a retry that resolves paths against no
    /// directory rather than an error anyone would notice.
    pub fn for_session(
        model: impl Into<String>,
        messages: Vec<Message>,
        session_id: Uuid,
        working_directory: &std::path::Path,
        max_tokens: u32,
    ) -> Self {
        let mut request = Self::new(model, messages).with_max_tokens(max_tokens);
        request.working_directory = Some(working_directory.to_string_lossy().to_string());
        request.session_id = Some(session_id);
        request
    }

    /// Turn provider-side reasoning off for this request (#778).
    ///
    /// For a request whose output IS the payload — the compaction
    /// summariser's document — reasoning is pure overhead charged to the same
    /// allowance the document needs. Providers honour this by dropping their
    /// reasoning knobs entirely (see `OpenAiProvider::to_openai_request`).
    pub fn with_reasoning_disabled(mut self) -> Self {
        self.disable_reasoning = true;
        self
    }

    /// Enable streaming
    pub fn with_streaming(mut self) -> Self {
        self.stream = true;
        self
    }
}

/// Tool definition for LLM
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Tool {
    /// Tool name
    pub name: String,
    /// Tool description
    pub description: String,
    /// Input schema (JSON Schema)
    pub input_schema: serde_json::Value,
}

/// LLM response
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LLMResponse {
    /// Response ID
    pub id: String,
    /// Model used
    pub model: String,
    /// The model identifier the backend actually served, when it reported one.
    /// `model` deliberately keeps the REQUESTED id: it is the provider/model
    /// session pair used for the next turn, and a gateway that strips a
    /// provider prefix would break turn 2 if a backend-local id replaced it.
    /// Family-keyed decisions (context window, tokenizer, cost) must prefer
    /// this value and fall back to `model` when it is `None`.
    #[serde(default)]
    pub resolved_model: Option<String>,
    /// Content blocks
    pub content: Vec<ContentBlock>,
    /// Stop reason
    pub stop_reason: Option<StopReason>,
    /// Token usage
    pub usage: TokenUsage,
    /// Sum of active-streaming windows for this response, in seconds.
    /// Excludes idle gaps >1s between content deltas (which would be
    /// tool execution, approval waits, or between-message-block
    /// round-trips). Used as the denominator for an accurate
    /// tokens-per-second display so the channel footer reports the
    /// model's actual sustained generation rate, not output-tokens
    /// divided by full turn wall-clock (which silently halves the rate
    /// on every tool-heavy turn). Only the streaming path populates
    /// this; non-streaming `parse_response` sites leave it `None`.
    #[serde(default)]
    pub streaming_active_secs: Option<f64>,
    /// True when the provider detected tool-call JSON dumped as plain text
    /// and could not recover it into structured ToolUse blocks (rescue
    /// failed). Raw call-shaped JSON is stripped from `content` at the
    /// parse boundary; the tool loop uses this flag for one corrective
    /// retry, then fails clean instead of delivering the residue.
    /// (fork #66, ex-upstream adolfousier/opencrabs#1260)
    #[serde(default)]
    pub tool_text_leak: bool,
}

/// Reason why the model stopped generating
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StopReason {
    /// Natural end of response
    EndTurn,
    /// Hit max tokens
    MaxTokens,
    /// Stop sequence encountered
    StopSequence,
    /// Tool use requested
    ToolUse,
}

/// Token usage information
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
pub struct TokenUsage {
    /// Input tokens (non-cached)
    pub input_tokens: u32,
    /// Output tokens
    pub output_tokens: u32,
    /// Reasoning tokens billed inside `output_tokens` (provider
    /// `usage.reasoning_tokens`). Zero for providers that don't split
    /// reasoning out. Lets the tool loop reconcile billed output against
    /// visible text — `output - reasoning ≈ visible tokens` — instead of
    /// letting thinking-heavy turns fake a usage gap (#36).
    #[serde(default)]
    pub reasoning_tokens: u32,
    /// Cache creation input tokens (Anthropic-specific)
    #[serde(default)]
    pub cache_creation_tokens: u32,
    /// Cache read input tokens (Anthropic-specific)
    #[serde(default)]
    pub cache_read_tokens: u32,
    /// Billing: cumulative cache creation across all CLI tool rounds.
    /// For non-CLI providers or single-round calls, this stays 0 and
    /// cache_creation_tokens is used for both context and billing.
    #[serde(default)]
    pub billing_cache_creation: u32,
    /// Billing: cumulative cache read across all CLI tool rounds.
    #[serde(default)]
    pub billing_cache_read: u32,
    /// Provider-reported cost for this call, in USD — e.g. OpenRouter's
    /// `usage.cost`, LiteLLM-style gateways. Where a provider tells us what
    /// it charged, that is the invoice; the local pricing table is only a
    /// guess about it, and a wrong guess is the drift reported in #1707.
    /// Accounting prefers this over the table computation when present.
    /// `None` = provider doesn't report dollars. `Some(0.0)` = the provider
    /// genuinely charged nothing (free model) — not a missing field.
    #[serde(default)]
    pub cost_usd: Option<f64>,
}

/// Pick the cost a turn writes to the ledger. `reported_sum` is the total of
/// provider-reported dollars across the counted iterations (None when no
/// iteration reported); `missing_cost_iters` counts iterations that reported
/// no cost — even one makes the partial sum untrustworthy and the table wins.
/// `table_cost` is the local pricing-table computation (#1707).
pub fn authoritative_cost(
    reported_sum: Option<f64>,
    missing_cost_iters: u32,
    table_cost: f64,
) -> f64 {
    match (reported_sum, missing_cost_iters) {
        (Some(reported), 0) => reported,
        _ => table_cost,
    }
}

impl TokenUsage {
    /// Non-cached tokens only — for context window tracking.
    pub fn total(&self) -> u32 {
        self.input_tokens + self.output_tokens
    }

    /// All tokens including cache — for billing/usage display.
    /// Uses cumulative billing fields when available (CLI multi-round),
    /// falls back to per-call cache fields for single-round providers.
    pub fn billable_input(&self) -> u32 {
        let cc = if self.billing_cache_creation > 0 {
            self.billing_cache_creation
        } else {
            self.cache_creation_tokens
        };
        let cr = if self.billing_cache_read > 0 {
            self.billing_cache_read
        } else {
            self.cache_read_tokens
        };
        self.input_tokens + cc + cr
    }

    /// Context window tokens — per-call cache values representing
    /// the actual prompt size sent to the model on the last API call.
    pub fn context_input(&self) -> u32 {
        self.input_tokens + self.cache_creation_tokens + self.cache_read_tokens
    }

    /// Total billable tokens (input + cache + output).
    pub fn billable_total(&self) -> u32 {
        self.billable_input() + self.output_tokens
    }
}

/// Streaming event from LLM
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum StreamEvent {
    /// Stream started
    MessageStart { message: StreamMessage },
    /// Content block started
    ContentBlockStart {
        index: usize,
        content_block: ContentBlock,
    },
    /// Content block delta (incremental update)
    ContentBlockDelta { index: usize, delta: ContentDelta },
    /// Content block stopped
    ContentBlockStop { index: usize },
    /// Message completed
    MessageDelta {
        delta: MessageDelta,
        usage: TokenUsage,
    },
    /// Stream finished
    MessageStop,
    /// Ping event (keep-alive)
    Ping,
    /// Error event
    Error { error: String },
    /// Claude CLI background-task lifecycle event, surfaced from the CLI's
    /// system channel (#1776). Informational: consumers may ignore it like
    /// [`StreamEvent::Ping`].
    BackgroundTask {
        /// `task_started` | `task_notification` | `background_tasks_changed`
        subtype: String,
        task_id: Option<String>,
        status: Option<String>,
        description: Option<String>,
        output_file: Option<String>,
    },
}

/// Partial message information at stream start
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StreamMessage {
    pub id: String,
    pub model: String,
    pub role: Role,
    pub usage: TokenUsage,
}

/// Content delta for streaming updates
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ContentDelta {
    /// Text delta
    TextDelta { text: String },
    /// Tool input delta (JSON)
    InputJsonDelta { partial_json: String },
    /// Reasoning/thinking content delta (display-only, not part of response text)
    ReasoningDelta { text: String },
    /// Anthropic native thinking delta (extended thinking — same as reasoning but uses `thinking` field)
    ThinkingDelta { thinking: String },
}

/// Message delta for final updates
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MessageDelta {
    pub stop_reason: Option<StopReason>,
    pub stop_sequence: Option<String>,
}
