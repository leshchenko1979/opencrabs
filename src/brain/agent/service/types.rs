use crate::brain::provider::{ProviderStream, StopReason};
use crate::brain::tools::r#trait::DetachedHandover;
use serde_json::Value;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use uuid::Uuid;

use super::builder::AgentService;
use super::work_status::RunCause;

/// Result type alias used by approval/sudo callbacks
pub(super) type Result<T> = super::super::error::Result<T>;

/// Tool approval request information
#[derive(Debug, Clone)]
pub struct ToolApprovalInfo {
    /// Session this tool call belongs to
    pub session_id: Uuid,
    /// Tool name
    pub tool_name: String,
    /// Tool description
    pub tool_description: String,
    /// Tool input parameters
    pub tool_input: Value,
    /// Tool capabilities
    pub capabilities: Vec<String>,
}

/// Type alias for approval callback function.
/// Returns `(approved, always_approve)`:
/// - `approved`: whether this tool call is allowed
/// - `always_approve`: if true, skip approval for all subsequent tools in this loop
pub type ApprovalCallback = Arc<
    dyn Fn(ToolApprovalInfo) -> Pin<Box<dyn Future<Output = Result<(bool, bool)>> + Send>>
        + Send
        + Sync,
>;

/// Measured cost of one tool schema in the session's next request (#824).
///
/// Two units, because the breakdown card renders both: `bytes` is the schema's
/// own JSON size (the card's KB column) and `tokens` is that same JSON through
/// the request path's tokenizer (its share-of-window column). Carried per tool
/// rather than as one total so the card's total is the SUM of the rows it
/// prints — a stated total and its breakdown must never disagree.
#[derive(Debug, Clone)]
pub struct ToolSize {
    /// Tool name, exactly as the request sends it.
    pub name: String,
    /// Tokens this schema alone costs, measured on its own JSON.
    pub tokens: usize,
    /// Bytes of that same JSON.
    pub bytes: usize,
}

/// Progress event emitted during tool execution
#[derive(Debug, Clone)]
pub enum ProgressEvent {
    Thinking,
    ToolStarted {
        tool_name: String,
        tool_input: Value,
    },
    ToolCompleted {
        tool_name: String,
        tool_input: Value,
        success: bool,
        summary: String,
        /// Set when this call's work left the turn (#808): the channel layer
        /// announces the handover from here. `None` for every ordinary call,
        /// and for a tool that merely stamped a run id without detaching.
        detached: Option<DetachedHandover>,
    },
    /// Intermediate text the agent sends between tool call batches
    IntermediateText {
        text: String,
        reasoning: Option<String>,
    },
    /// A queued user message was injected between tool iterations
    QueuedUserMessage {
        text: String,
        origin: PushOrigin,
    },
    /// Real-time streaming chunk from the LLM (word-by-word)
    StreamingChunk {
        text: String,
    },
    /// Auto-compaction is about to run — the silent window produces zero
    /// streaming chunks. Carries the context FILL LEVEL at trigger time so
    /// channels can surface it (a level, not compaction progress — the
    /// summarizer call has no intermediate state, #29), plus the wall-clock
    /// duration the session's PREVIOUS successful compaction actually took,
    /// so channels can show a grounded ETA hint. `None` on a session's first
    /// compaction — a static guess is never right (observed live range:
    /// 10s → 29 min), so no history means no prediction (#29 E2).
    Compacting {
        usage_pct: f64,
        predicted: Option<std::time::Duration>,
    },
    /// Tier-0 tool-output offloading finished (#1003, #1020) — no LLM call.
    ///
    /// Emitted when `enforce_context_budget` replaced stale tool results with
    /// stubs and freed tokens. May arrive alone when offloading alone brought
    /// fill back under the trigger, or ahead of `Compacting` when a summariser
    /// still has to run.
    ///
    /// **No channel renders a card for it since #1125**: the Telegram
    /// `📎 offloaded:` notice was removed on owner order, and the TUI returns
    /// on the variant (`cli/ui.rs`). The variant is kept because the emit site
    /// is the harness's own account of an offload and dropping it would
    /// silently delete a measured fact; nothing reads the payload now, so the
    /// allowance below keeps a future narrowing of visibility from turning
    /// that into a `-D warnings` failure.
    #[allow(dead_code)] // #1125: retained deliberately, no renderer reads it.
    ToolOutputOffloaded {
        blocks_offloaded: u32,
        tokens_freed: usize,
        before_pct: f64,
        after_pct: f64,
        before_tokens: usize,
        after_tokens: usize,
        /// `cache: ~42k of 68k re-read (62%)` (#1025) — how much of the NEXT
        /// request's prompt prefix this offload un-cached, as a local estimate.
        /// `None` when nothing was stubbed, so a notice never prints a figure
        /// for a mutation that did not happen.
        ///
        /// A rendered STRING rather than the four numbers: the hint is one
        /// subline with fixed wording, and carrying the parts would invite a
        /// channel to re-derive a different phrasing for the same action.
        cache_hint: Option<String>,
    },
    /// Compaction finished — carry the summary so the TUI can display it,
    /// plus before/after fill levels and the wall-clock duration of the
    /// silent window so channels can render a completion line (#29).
    CompactionSummary {
        summary: String,
        /// #994: the summariser's document was CUT at its output limit, so
        /// `summary` is empty and the marker row carries the truncated-summary
        /// notice instead of a document.
        ///
        /// Carried as a flag rather than inferred from `summary.is_empty()`:
        /// the two are different facts (a healthy document can be empty only if
        /// a caller lied about it) and a channel must never have to guess which
        /// one it is looking at. The card renders "no summary (truncated)" off
        /// THIS bit.
        truncated: bool,
        before_pct: f64,
        after_pct: f64,
        elapsed: std::time::Duration,
        /// Raw local estimate (`AgentContext::token_count`) before the pass.
        /// NOT the numerator of `before_pct` — see `before_budget_tokens`.
        before_tokens: usize,
        /// Raw local estimate (`AgentContext::token_count`) after the pass.
        /// NOT the numerator of any percentage on the card — see
        /// `after_budget_tokens`.
        after_tokens: usize,
        /// Budget-basis numerator of `before_pct` (#1208): the provider's own
        /// count when anchored, else the raw estimate plus `static_overhead`.
        ///
        /// The card's `tokens` row renders THIS pair, so its delta is measured
        /// on the same basis as the `fill` row and the two reconcile. The card
        /// used to print the raw estimate beside a budget percentage, which let
        /// one card report growth (`98K → 100K`) for a pass that freed 38K.
        before_budget_tokens: usize,
        /// Budget-basis numerator of `after_budget_pct` (#1208) — the "after"
        /// half of the card's `tokens` row, captured with the overhead in force
        /// AFTER the apply (a compaction clears the provider anchor).
        after_budget_tokens: usize,
        /// `after` fill on the BUDGET basis (#1208) — `budget_usage_pct` with
        /// the post-apply overhead, the coherent partner of `before_pct`.
        ///
        /// Distinct from `after_pct`, which stays on the ANCHORED basis
        /// (`context_usage_pct()`) because `compaction_reduced` reads it and
        /// re-basing it would move the non-reducing brake. The card renders
        /// this value, never `after_pct`.
        after_budget_pct: f64,
        /// Which scope the summariser was pointed at (#833 follow-up).
        ///
        /// The notice has to say WHICH compaction happened, because the two
        /// scopes move the fill in opposite directions. A `DeltaSinceMarker`
        /// pass replaces only the tail and leaves the frozen segments standing,
        /// so its "before" and "after" are measurements of the same window
        /// minus one delta — while `SegmentConsolidation` rewrites the segments
        /// themselves. Reporting the percentages without the scope let a losing
        /// delta read exactly like a winning consolidation (#438).
        ///
        /// Carried as the LABEL (`"full"` / `"delta"` / `"consolidate"`), not
        /// as `CompactionScope`: this enum is `pub` and the scope type is
        /// `pub(crate)`, so naming it here is a `private_interfaces` error under
        /// `-D warnings` (gate run 43740608570). The words live on the type
        /// itself (`CompactionScope::label`), so no channel invents its own.
        scope: &'static str,
        /// Token size of the input that scope selected — the delta since the
        /// last marker, the joined segments, or the whole window.
        ///
        /// Paired with the document's own size (measured by the card from
        /// `summary`), this is the payoff ratio the scope policy decides on: a
        /// pass that spends a 1.8K-token document to remove an 800-token delta
        /// is a net loss however cheap the call was (#438).
        input_tokens: usize,
        /// Per-tool schema cost of the session's NEXT request (#824), one row
        /// per tool actually sent (`tool_schemas_for_session` — lazy sessions
        /// send a filtered subset, health annotations included), never the
        /// registry's upper bound. The breakdown card's total is the SUM of
        /// these rows, so its parts always reconcile with the number above them.
        tool_sizes: Vec<ToolSize>,
        /// The `.md` documents this compaction's manifest names, resolved and
        /// measured (#846) — what the card's `docs` row describes.
        ///
        /// Resolved HERE, at the emit site, rather than read from the
        /// `retained_docs` registry by the card: registration happens in
        /// `apply_compaction_continuation`, i.e. AFTER this event fires, so the
        /// registry at card time still holds the previous compaction's set.
        /// Carrying the entries on the event is the same shape `tool_sizes`
        /// already uses, and it means the card and the registration run the
        /// SAME `retained_docs::resolve` — a card that lists a document the
        /// harness then refuses is the failure this prevents.
        retained_documents: Vec<crate::brain::tools::retained_docs::DocEntry>,
        /// Paths the manifest named that resolution refused, each with its
        /// reason (#846). Carried so a compaction whose every path was refused
        /// prints `0 documents · N refused` instead of claiming the model asked
        /// for nothing.
        document_refusals: Vec<String>,
        /// The cache-invalidation subline (#1025) — see
        /// `ToolOutputOffloaded::cache_hint`. Same wording, same estimate.
        cache_hint: Option<String>,
    },
    /// Idle post-turn consolidation finished (#1016) — distinct from the 65% gate card.
    IdleCompactionSummary {
        before_pct: f64,
        after_pct: f64,
        /// Raw local estimate before the pass; see
        /// `CompactionSummary::before_tokens` (#1208).
        before_tokens: usize,
        /// Raw local estimate after the pass; see
        /// `CompactionSummary::after_tokens` (#1208).
        after_tokens: usize,
        /// Budget-basis numerator of `before_pct` (#1208) — what the idle
        /// receipt's `tokens` row renders, so it reconciles with its `fill` row.
        before_budget_tokens: usize,
        /// Budget-basis numerator of `after_budget_pct` (#1208).
        after_budget_tokens: usize,
        /// `after` fill on the BUDGET basis (#1208), the coherent partner of
        /// `before_pct`. `after_pct` stays anchored — other consumers read it.
        after_budget_pct: f64,
        segments_before: usize,
        segments_after: usize,
        elapsed: std::time::Duration,
        /// The cache-invalidation subline (#1025).
        cache_hint: Option<String>,
    },
    /// A single build-output line (e.g. "Compiling foo v1.0"). The TUI keeps a
    /// rolling window of the last few lines and clears them on RestartReady.
    BuildLine(String),
    /// Build completed — TUI should restart into the new binary.
    RestartReady {
        status: String,
        /// The binary to exec on restart. `Some` when the producer knows the
        /// exact path (e.g. a source build returns the freshly-built binary,
        /// which is NOT the running exe on a pre-built install). `None` when
        /// the running exe was replaced in place (e.g. `/evolve`) — the
        /// handler resolves it via `current_exe()`. Without this, a source
        /// build on a pre-built binary restarted into the stale exe instead of
        /// the binary it just built (#179 follow-up).
        binary_path: Option<std::path::PathBuf>,
    },
    /// Real-time token count update — fire after every API response and tool execution
    TokenCount(usize),
    /// Reasoning/thinking content from providers like MiniMax (display-only)
    ReasoningChunk {
        text: String,
    },
    /// Self-healing action was taken (config recovery, emergency compaction, truncation, etc.)
    SelfHealingAlert {
        message: String,
    },
    /// The just-streamed assistant text has been detected as a gaslighting
    /// refusal preamble (e.g. "tools aren't responding") emitted alongside a
    /// valid tool_use block. The UI should wipe its in-progress streaming
    /// buffer so the lie doesn't stay on screen.
    StripStreamedContent {
        /// Number of bytes to strip from the START of the streaming buffer.
        /// The gaslighting preamble is always leading, so consumers should
        /// drain exactly this many bytes (at a char boundary) rather than
        /// wiping the whole buffer — otherwise any legitimate draft that
        /// followed the preamble in the same text block is destroyed.
        bytes: usize,
        reason: String,
    },
    /// Sticky fallback promoted a new provider/model. Carries structured data
    /// so UIs can update the session + footer without parsing text.
    ProviderSwitched {
        from_name: String,
        from_model: String,
        to_name: String,
        to_model: String,
        reason: String,
    },
    /// A retry attempt is in progress (stream drop, network error, etc.).
    /// Transient notification — shows attempt count and reason.
    RetryAttempt {
        attempt: u32,
        max: u32,
        reason: String,
    },
    /// Passive recall injected context this turn (#928): one chrome line naming
    /// WHAT was recalled — MEMORY.md sections, active-skill sections, project
    /// directives — so a flow roll can show recall firing
    /// without the owner reading the prompt.
    ///
    /// The line arrives RENDERED: the brain layer built it from the same
    /// ranking that produced the injected text, so a channel folds it in as-is
    /// rather than re-deriving it. Never emitted when recall fired nothing.
    RecallLine {
        line: String,
    },
    /// #1255: compaction was REFUSED because the request's true floor is above
    /// the gate, so no summariser pass can bring the window down.
    ///
    /// A user-facing row, not just a log line: a lane that compacts forever
    /// gives the operator no signal that the FLOOR is the problem, and the six
    /// measured passes of session `40427d4f` netted +401 tokens with nothing
    /// on the card to say so. Carries the floor and its LARGEST term, which is
    /// what makes the arithmetic legible ("floor 94.8% — static overhead 34,815
    /// tok; the gate needs 65%").
    ///
    /// Fields rather than a rendered string: the channel decides the wording
    /// (`telegram::flow::compaction_floor_line`), and the numbers stay
    /// inspectable by a surface that wants its own phrasing.
    CompactionFloor {
        /// The floor as a percentage of the window (`CompactionFloor::floor_pct`).
        floor_pct: f64,
        /// The floor in tokens, on the budget basis the gate measures.
        floor_tokens: usize,
        /// Name of the largest irreducible term — `"skill/brain"`,
        /// `"document"` or `"static overhead"`.
        largest_term: String,
        /// That term's token count.
        largest_tokens: usize,
        /// The gate the floor is above (`request_budget::COMPACTION_TARGET_PCT`).
        gate_pct: f64,
    },
    /// Optional follow-up suggestions the user MAY accept or ignore, surfaced
    /// by the `suggest_options` tool (non-blocking). The TUI renders one
    /// option as ghost text in the input (Tab fills it) and several as a
    /// pick-list; accepting fills the input as editable text, never submits.
    SuggestedOptions(Vec<crate::brain::tools::suggest_options::SuggestionItem>),
}

/// Callback for reporting progress during agent execution.
/// The first parameter is the `session_id` the event belongs to.
pub type ProgressCallback = Arc<dyn Fn(Uuid, ProgressEvent) + Send + Sync>;

/// Events sent through `session_updated_tx` to notify the TUI about remote channel
/// session activity (Telegram, WhatsApp, Discord, Slack).
#[derive(Debug, Clone)]
pub enum ChannelSessionEvent {
    /// A remote channel started processing a session
    ProcessingStarted(uuid::Uuid),
    /// Session content was updated (tool result persisted, response complete, etc.)
    Updated(uuid::Uuid),
    /// A remote channel finished processing a session
    ProcessingFinished(uuid::Uuid),
    /// Session title was generated or changed (e.g. by the auto-title path).
    /// Carries the new title so the TUI can update its in-memory copy
    /// without a DB roundtrip. Cheap counterpart to `Updated` for the
    /// specific case of "the title changed and nothing else needs to
    /// reload" — see TuiEvent::SessionTitleUpdated for the consumer side.
    TitleUpdated(uuid::Uuid, String),
}

/// Callback for requesting sudo password from the user.
/// Takes the command string, returns Ok(Some(password)) or Ok(None) if cancelled.
pub type SudoCallback = Arc<
    dyn Fn(String) -> Pin<Box<dyn Future<Output = Result<Option<String>>> + Send>> + Send + Sync,
>;

/// Callback for requesting an SSH password from the user.
///
/// Same signature as `SudoCallback`; the input is a human-readable target
/// label (e.g. `"root@1.2.3.4 (ssh)"`) rather than a command string. Wired
/// up by the TUI to a password dialog and by channels (future) to an
/// approval card. When `None`, ssh commands that need a password fall back
/// to returning the raw probe stderr to the agent.
pub type SshPasswordCallback = SudoCallback;

/// Callback for checking if a user message has been queued for THIS session
/// during tool execution. Returns Some(message) if one is waiting for the
/// given `session_id`, None otherwise. Must not block.
///
/// The `session_id` parameter is required: prior to 2026-04-27 this callback
/// was nullary and read from a single process-wide slot, so when two panes
/// (or two channels) had concurrent agent loops, a message queued in pane A
/// could be drained by pane B's agent and injected into the wrong session.
pub type MessageQueueCallback = Arc<
    dyn Fn(Uuid) -> Pin<Box<dyn Future<Output = Option<QueuedUserMessage>> + Send>> + Send + Sync,
>;

/// Symmetric producer for the per-session message queue (#722): pushes a
/// `QueuedUserMessage` into `session_id`'s queue so it is drained at the next
/// tool-loop iteration boundary (or starts a fresh turn if the session is idle).
/// Each surface (TUI, channels) provides one that targets its own queue, so a
/// background-task watcher can resume any session without knowing the surface.
pub type MessageEnqueueCallback = Arc<dyn Fn(Uuid, QueuedUserMessage) + Send + Sync>;

/// A user message queued for injection between tool rounds, split into what
/// the LLM sees and what persists. Synthetic steering prefaces and reaction
/// guidance belong in `context_text` for the live turn ONLY; the DB and the
/// TUI history get `display_text` (the user's actual words, or a compact
/// "[System: ...]" tag), so prompt scaffolding never pollutes the session.
/// What produced a queued/injected message (#1221). The Telegram resume
/// callback uses it to decide whether the delivery earns a collapsible echo
/// bubble: background-task completions and cross-session session_notify
/// pushes do (the user must see WHAT woke the session), while sub-agent
/// results, ingress queueing and recovery replays do not render one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PushOrigin {
    /// A detached bash task finished (background_tasks completion path).
    BackgroundTask,
    /// A cross-session push via the session_notify tool (#1203). Echoes into
    /// the recipient's topic like background-task completions (#1221).
    SessionNotify,
    /// A spawned sub-agent reported back (spawn.rs push_result / notify).
    SubAgent,
    /// Startup crash-recovery replaying an interrupted turn.
    Recovery,
    /// A daemon-authored notice about a restart — never the human.
    RecoveryNotice,
    /// A user message queued mid-turn (ingress or reaction path).
    Ingress,
    /// Anything else — safe default, never renders a push echo.
    Other,
}

impl PushOrigin {
    /// Short label used in flow and tool-roll event summaries (`📥 in: <tag>`).
    pub fn tag(&self) -> &'static str {
        match self {
            PushOrigin::Ingress => "user",
            PushOrigin::SessionNotify => "session",
            PushOrigin::SubAgent => "subagent",
            PushOrigin::Recovery => "system",
            PushOrigin::RecoveryNotice => "system",
            PushOrigin::BackgroundTask => "task",
            PushOrigin::Other => "system",
        }
    }

    /// The row kind this producer knows first-hand, if any.
    ///
    /// `None` means "let the stored text decide" — a human ingress must stay
    /// `Human`, so the classifier is still the authority there.
    pub fn row_kind(&self) -> Option<crate::db::models::MessageKind> {
        use crate::db::models::MessageKind;
        match self {
            PushOrigin::BackgroundTask | PushOrigin::SessionNotify | PushOrigin::SubAgent => {
                Some(MessageKind::Push)
            }
            PushOrigin::RecoveryNotice => Some(MessageKind::Scaffold),
            PushOrigin::Recovery | PushOrigin::Ingress | PushOrigin::Other => None,
        }
    }
}

/// Typed receipt payload for a background-task completion push (#15).
///
/// The rendering surface (Telegram resume echo) builds the collapsible
/// receipt card from these fields instead of parsing `context_text` — the
/// `[System: ...]` shape belongs to the LLM and must stay free to evolve
/// without breaking the bubble.
/// Receipt payload for BackgroundTask-origin pushes (#111). Derives serde so
/// the durable notify queue (#111) can round-trip it through its JSON
/// column.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct BgTaskMeta {
    /// Exit 0 — the sole outcome signal the receipt card shows (the exit
    /// code itself stays in the context text, for the model only).
    pub success: bool,
    /// Short roster label (`short_label` form: ≤60 chars + ellipsis).
    pub label: String,
    /// Wall-clock runtime of the detached command, seconds.
    pub elapsed_secs: f32,
    /// Last 50 lines of merged stdout+stderr, verbatim.
    pub tail: String,
    /// The run's real exit code (#808 cue 9). `None` on legacy queue rows
    /// written before the field existed — `#[serde(default)]` is what lets
    /// the notify queue (#111) round-trip an old JSON column without a
    /// migration.
    ///
    /// This stays OUT of the `<summary>`: owner lock P3f makes the icon the
    /// sole outcome signal there. It rides the card BODY instead, where the
    /// exit code and the cause together answer "why did it stop" — the one
    /// question a bare `137` cannot.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    /// Why the run stopped (#786): `Ordinary` /
    /// `Signalled { signal, origin, group }` / `Ceiling { limit_secs }`. `None`
    /// on legacy rows, same round-trip reason as `exit_code`.
    ///
    /// Without it the card renders a ceiling kill, a kernel OOM kill and a
    /// command that ran `exit 137` itself as the same number — the defect
    /// #786 fixed in the agent-facing surfaces and #808 extends to the
    /// human-facing one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cause: Option<RunCause>,
}

/// Origin recorded on a `pending_requests` row for restart recovery (#12).
///
/// Distinct from [`PushOrigin`]: that one decides echo-bubble rendering for a
/// queued message; this one decides what BOOT does with a turn that was
/// killed mid-tool.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PendingOrigin {
    /// A user-initiated turn (channel ingress / TUI / button tap). Boot
    /// replays it with the continuation prompt — the behavior that predates
    /// #12, unchanged.
    User,
    /// A push-initiated turn (session_notify / background-task completion).
    /// Boot must NOT replay the LLM turn: re-running an interrupted tool
    /// call can double-execute side effects such as installs or binary
    /// swaps. Boot re-delivers the original push text to the owning
    /// surface instead, which re-drives the intent through the normal wake
    /// path.
    System,
    /// A sub-agent's own turn (#1150).
    ///
    /// Boot must revive it on a **child** service rebuilt from the recorded
    /// grant, never on the main one: the child's `read_only`, `allow_nested`
    /// and isolation live in the per-child service built at spawn, and the
    /// main registry carries none of them — a `read_only` child resumed there
    /// comes back writable, which is the class #852 was filed about.
    ///
    /// Naming the origin is the point: before this variant the child's row was
    /// indistinguishable from a user turn, so the channel string was the only
    /// clue and the revive path could not branch on it.
    SubAgent,
}

impl PendingOrigin {
    /// The value persisted in `pending_requests.origin`.
    pub fn as_db_str(self) -> &'static str {
        match self {
            PendingOrigin::User => "user",
            PendingOrigin::System => "system",
            PendingOrigin::SubAgent => "subagent",
        }
    }

    /// Parse a persisted `pending_requests.origin` value. Unknown or legacy
    /// values map to [`PendingOrigin::User`] so pre-#12 rows keep their
    /// historical replay behavior.
    pub fn from_db_str(value: &str) -> Self {
        match value {
            "system" => PendingOrigin::System,
            "subagent" => PendingOrigin::SubAgent,
            _ => PendingOrigin::User,
        }
    }
}

#[derive(Debug, Clone)]
pub struct QueuedUserMessage {
    /// Full text injected into the LLM context for the live turn.
    pub context_text: String,
    /// What persists to the DB and shows in the session history.
    pub display_text: String,
    /// Which producer built this message (#1221).
    pub origin: PushOrigin,
    /// Receipt payload for BackgroundTask-origin pushes (#15); `None` for
    /// every other producer.
    pub bg_meta: Option<BgTaskMeta>,
    /// What persists to the DB when it must be richer than the display tag
    /// (#1024); `None` = persist `display_text`.
    ///
    /// A sub-agent's completion report is context-only today: the model sees
    /// it for one turn and history keeps the bare tag, so any compaction
    /// erases the result from the parent's view while it sits intact on disk.
    /// This carries a bounded, self-describing record instead — tag, agent id,
    /// state, the full report's path and retention, plus head and tail.
    pub history_text: Option<String>,
}

impl QueuedUserMessage {
    /// What the transcript keeps for this push (#1024).
    ///
    /// One definition, because the slot has three writers — the
    /// `prepare_message_context_with_display` path and the two mid-turn
    /// injection sites in `tool_loop` — and a slot defined twice is a slot that
    /// drifts: the push path is exactly the one a sub-agent completion takes,
    /// so a writer that reads `display_text` alone re-opens the bug this field
    /// exists to close.
    pub fn history_or_display(&self) -> &str {
        self.history_text
            .as_deref()
            .unwrap_or(self.display_text.as_str())
    }

    /// A plain message with no synthetic framing: context and display match.
    pub fn plain(text: String) -> Self {
        Self {
            context_text: text.clone(),
            display_text: text,
            origin: PushOrigin::Other,
            bg_meta: None,
            history_text: None,
        }
    }

    /// A synthetic system message (#722): the LLM sees `context`, but history
    /// and the UI show the compact `display` tag so scaffolding never pollutes
    /// the session transcript.
    pub fn system(context: String, display: String) -> Self {
        Self {
            context_text: context,
            display_text: display,
            origin: PushOrigin::Other,
            bg_meta: None,
            history_text: None,
        }
    }

    /// Fold a drained queue into one message, joining the two halves
    /// SEPARATELY.
    ///
    /// Joining the queue into a single string and calling [`Self::plain`] on it
    /// looks equivalent, and is for typed messages where both halves match. It
    /// is not for a synthetic entry: collapsing there promotes the whole
    /// context into the display text, which published a background task's
    /// entire `[System: ...]` block, command and output included, as a user
    /// turn in the transcript (#765).
    ///
    /// `None` for an empty queue, so the caller can skip the injection.
    pub fn join(msgs: &[Self]) -> Option<Self> {
        if msgs.is_empty() {
            return None;
        }
        let join_on = |f: fn(&Self) -> &str| msgs.iter().map(f).collect::<Vec<_>>().join("\n");
        Some(Self {
            context_text: join_on(|m| m.context_text.as_str()),
            display_text: join_on(|m| m.display_text.as_str()),
            // #1221: a joined batch inherits the head message's origin — the
            // first-completed task dominates what the echo announces.
            origin: msgs[0].origin,
            // #15: same dominance rule for the receipt payload — the head
            // task's card is the one the echo renders.
            bg_meta: msgs[0].bg_meta.clone(),
            // #1024: a folded batch keeps every member's record, joined the
            // same way the other two halves are. Falling back to `None` here
            // would drop a sub-agent's report whenever its completion happened
            // to land in the same drain as anything else — the loss this field
            // exists to close, just on a narrower branch. Members with no
            // record contribute their display tag, so the joined text is never
            // poorer than what each member would have persisted alone.
            history_text: msgs.iter().any(|m| m.history_text.is_some()).then(|| {
                msgs.iter()
                    .map(|m| m.history_or_display())
                    .collect::<Vec<_>>()
                    .join("\n")
            }),
        })
    }
}

/// Response from the agent
#[derive(Debug, Clone)]
pub struct AgentResponse {
    /// Message ID in database
    pub message_id: Uuid,

    /// Response content
    pub content: String,

    /// Stop reason
    pub stop_reason: Option<StopReason>,

    /// Token usage (accumulated across all tool-loop iterations — for billing)
    pub usage: crate::brain::provider::TokenUsage,

    /// Actual context window usage from the last API call (for display)
    pub context_tokens: u32,

    /// Tokens per second for this turn (for display in channel footers)
    pub tokens_per_second: Option<f64>,

    /// Cost in USD
    pub cost: f64,

    /// Model used
    pub model: String,

    /// Provider that produced this response. Set from the per-session active
    /// provider at the moment of construction, so it reflects sticky-fallback
    /// targets too. Callers who persist `model` MUST persist `provider_name`
    /// from the same response in the same write — the {provider, model} pair
    /// is a locked unit, splitting them across writes lets a fallback's
    /// model leak onto a different provider's session row and produces
    /// cross-provider routing on the next turn (e.g. dialagram/glm-5.1
    /// where glm-5.1 belongs to zhipu's catalogue).
    pub provider_name: String,

    /// Whether this turn STARTED on the session's own saved provider (#705).
    /// `false` means the turn ran on a provider that did not match the session's
    /// saved `provider_name` — an involuntary remap, not a user pick or a real
    /// fallback. Callers that persist the {provider, model} pair back to the
    /// session row MUST skip the write when this is `false`, or a wrong pair
    /// silently overwrites the session's saved choice and survives restarts. A
    /// genuine fallback starts matched (`true`) and diverges later, and is
    /// persisted by the ProviderSwitched handler.
    pub started_on_session_provider: bool,

    /// The engine's own record that this turn ended in FAILURE even though it
    /// returned `Ok` (#1340). `None` = the turn really finished.
    ///
    /// A turn can fail and still return `Ok`: the model produced no visible
    /// answer and every recovery the loop owns was spent (five empty-answer
    /// nudges, then the whole fallback chain — a 402 on the last provider is
    /// the measured case). Returning `Err` there would be a different lie: the
    /// turn ran, tokens were billed, the transcript is real. So the failure
    /// travels BESIDE the response instead of replacing it, and a caller that
    /// has no answer to deliver — the sub-agent run loop — can fail the child
    /// instead of recording an empty report as its result.
    ///
    /// `Some` is a REASON, not a flag, so the consumer can hand the parent
    /// something it can act on. It is orthogonal to `content`: a failure
    /// record with a non-empty `content` means the engine recovered a partial
    /// answer and the caller decides which one wins.
    pub failure: Option<String>,
}

/// Streaming response from the agent
pub struct AgentStreamResponse {
    /// Session ID
    pub session_id: Uuid,

    /// Message ID that will be created
    pub message_id: Uuid,

    /// Stream of events
    pub stream: ProviderStream,

    /// Model being used
    pub model: String,
}

// Make AgentService's extract_text_from_response available to types that need it
impl AgentService {
    /// Extract text content from an LLM response (text blocks only — tool calls
    /// are displayed via the tool group UI, not as raw text).
    pub(super) fn extract_text_from_response(
        response: &crate::brain::provider::LLMResponse,
    ) -> String {
        let mut text = String::new();

        for content in &response.content {
            if let crate::brain::provider::ContentBlock::Text { text: t } = content
                && !t.trim().is_empty()
            {
                if !text.is_empty() {
                    text.push_str("\n\n");
                }
                text.push_str(t);
            }
        }

        text
    }

    /// Extract a usable title candidate from an LLM response, falling
    /// through several shapes some providers use for short prompts.
    /// Returns the cleaned candidate (already trimmed, dequoted, capped
    /// at 60 chars) or empty string if nothing usable was found.
    ///
    /// Order:
    /// 1. Concatenated `ContentBlock::Text` blocks (the normal path).
    /// 2. `ContentBlock::Thinking` content. Reasoning models like
    ///    `qwen-3.7-max-preview-thinking` sometimes return ONLY a
    ///    Thinking block for very short prompts ("generate a title")
    ///    and never finalize a Text block. Issue #121: auto-title ran
    ///    fine in isolation but produced empty titles on the reporter's
    ///    setup, so sessions stayed stuck on the default
    ///    channel-generated name forever.
    ///
    /// For the Thinking fallback we extract the last quoted phrase if
    /// any (most likely the candidate the model settled on), otherwise
    /// take the last short sentence trimmed to title length.
    pub(crate) fn extract_title_candidate(
        response: &crate::brain::provider::LLMResponse,
    ) -> String {
        let from_text = Self::clean_auto_title(&Self::extract_text_from_response(response));
        if !from_text.is_empty() {
            return from_text;
        }
        for content in &response.content {
            if let crate::brain::provider::ContentBlock::Thinking { thinking, .. } = content {
                let cand = pluck_title_from_thinking(thinking);
                let cleaned = Self::clean_auto_title(&cand);
                if !cleaned.is_empty() {
                    return cleaned;
                }
            }
        }
        String::new()
    }

    /// Strip injected channel preamble blocks from message text before it
    /// reaches the title-generation prompt. Channels prepend `[Channel: …]`,
    /// `[Reaction directive: …]`, `[Recent group history …]`, and similar
    /// bracket-delimited blocks for LLM context; the title LLM should only
    /// see the actual user text. Only strips leading blocks whose opening
    /// matches a known preamble prefix, so user text like `[BUG] Fix crash`
    /// is preserved. Handles nested brackets and multi-line spans. #688
    pub(crate) fn strip_channel_preamble(input: &str) -> String {
        /// Known preamble block prefixes injected by channel handlers.
        const PREAMBLE_PREFIXES: &[&str] = &[
            "[Channel:",
            "[Reaction directive:",
            "[Recent group history",
            // Discord and Slack say "channel" where Telegram and WhatsApp say
            // "group" (#1618, #1619, #1620). Without this the whole history
            // block reached the title prompt.
            "[Recent channel history",
            "[Telegram group",
            "[Telegram DM",
            "[Discord",
            "[Slack",
            "[WhatsApp",
            "[Trello",
            "[System:",
        ];

        let mut s = input.trim_start();
        loop {
            // Only strip blocks that match a known preamble prefix.
            if !PREAMBLE_PREFIXES.iter().any(|p| s.starts_with(p)) {
                break;
            }
            // Walk to the matching closing bracket, tracking depth so
            // nested brackets (e.g. group-history lines like "[13:57]")
            // don't terminate the block early.
            let mut depth = 0i32;
            let mut end: Option<usize> = None;
            for (i, ch) in s.char_indices() {
                match ch {
                    '[' => depth += 1,
                    ']' => {
                        depth -= 1;
                        if depth == 0 {
                            end = Some(i + ch.len_utf8());
                            break;
                        }
                    }
                    _ => {}
                }
            }
            match end {
                Some(pos) => s = s[pos..].trim_start(),
                None => break, // unmatched bracket, stop stripping
            }
        }
        s.to_string()
    }

    /// Post-process an LLM-generated auto-title: trim whitespace, strip
    /// surrounding quotes, and cap at 60 characters.
    pub(crate) fn clean_auto_title(raw: &str) -> String {
        let trimmed = raw.trim().trim_matches('"').trim_matches('\'');
        if trimmed.is_empty() {
            return String::new();
        }
        let char_count = trimmed.chars().count();
        if char_count > 60 {
            trimmed.chars().take(60).collect()
        } else {
            trimmed.to_string()
        }
    }

    /// Check if a session title is a default channel-generated title that
    /// should be replaced by auto-title. Default titles follow specific patterns:
    /// - Telegram DM: "Telegram: DM <name> (<id>) [chat:<id>]"
    /// - Discord channel: "Discord: #<channel>"
    /// - Slack channel: "Slack: #<channel>"
    /// - New Chat (exact match)
    ///
    /// Auto-titled sessions like "Telegram: Fix Bug Report [chat:456]" do NOT match
    /// these patterns, preventing auto-title from firing on every message.
    pub(crate) fn is_default_channel_title(title: &str) -> bool {
        // Exact match for "New Chat"
        if title == "New Chat" {
            return true;
        }

        // Telegram DM: "Telegram: DM <name> (<id>) [chat:<id>]"
        // After "Telegram: ", must have "DM " AND contain "(<id>)"
        if let Some(rest) = title.strip_prefix("Telegram: ") {
            return rest.starts_with("DM ") && rest.contains('(') && rest.contains(')');
        }

        // Discord channel: "Discord: #<channel>"
        // After "Discord: ", must start with "#"
        if let Some(rest) = title.strip_prefix("Discord: ") {
            return rest.starts_with('#');
        }

        // Slack channel: "Slack: #<channel>"
        // After "Slack: ", must start with "#"
        if let Some(rest) = title.strip_prefix("Slack: ") {
            return rest.starts_with('#');
        }

        // WhatsApp and Trello: no clear default pattern marker, skip auto-title
        // to prevent repeated firing. Users can manually rename if needed.

        false
    }

    /// Extract the channel prefix from a title if it exists.
    /// Returns the prefix (e.g., "Telegram: ") or empty string if none.
    pub(crate) fn extract_channel_prefix(title: &str) -> &str {
        let prefixes = [
            "Telegram: ",
            "Discord: ",
            "Slack: ",
            "WhatsApp: ",
            "Trello: ",
        ];
        for prefix in prefixes.iter() {
            if title.starts_with(prefix) {
                return prefix;
            }
        }
        ""
    }

    /// Extract the `[chat:ID]` suffix from a channel session title.
    /// This suffix is the stable identifier that `find_session_by_title_suffix`
    /// uses to resolve sessions across renames. Auto-title MUST preserve it
    /// or every subsequent message creates a new session (issue #115).
    pub(crate) fn extract_chat_id_suffix(title: &str) -> &str {
        // Find the last `[chat:` occurrence and return from there to end
        if let Some(pos) = title.rfind("[chat:") {
            let suffix = &title[pos..];
            // Validate it ends with `]`
            if suffix.ends_with(']') {
                return suffix;
            }
        }
        ""
    }
}

/// Pull a likely title out of a Thinking block. Reasoning models that
/// answer "generate a title" without producing a Text block typically
/// leave one or more candidate titles inside their thinking. Heuristic:
/// the LAST quoted phrase (single or double quotes) is usually the
/// model's settled choice; failing that, the LAST short sentence.
fn pluck_title_from_thinking(thinking: &str) -> String {
    let trimmed = thinking.trim();
    if trimmed.is_empty() {
        return String::new();
    }

    // Last quoted phrase. Try double quotes first, then single.
    for delim in ['"', '\''] {
        let mut last: Option<String> = None;
        let mut chars = trimmed.char_indices();
        while let Some((start, c)) = chars.next() {
            if c != delim {
                continue;
            }
            // Find the next matching delim.
            for (end, c2) in chars.by_ref() {
                if c2 == delim {
                    let inner = &trimmed[start + delim.len_utf8()..end];
                    if !inner.trim().is_empty() && inner.chars().count() <= 60 {
                        last = Some(inner.trim().to_string());
                    }
                    break;
                }
            }
        }
        if let Some(s) = last {
            return s;
        }
    }

    // Fallback: last short sentence. Split on `. ` `! ` `? ` and take
    // the last segment under 60 chars.
    let mut sentences: Vec<&str> = trimmed
        .split(['.', '!', '?', '\n'])
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .collect();
    while let Some(last) = sentences.pop() {
        if last.chars().count() <= 60 {
            return last.to_string();
        }
    }
    String::new()
}
