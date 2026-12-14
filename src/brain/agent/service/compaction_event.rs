//! Structured `compaction_event` tracing for context-window compaction.
//!
//! Emits a stable, fielded record (`target = "compaction_event"`) so log
//! subscribers can grep or parse JSON without scraping prose lines.

use super::compaction::{BudgetPhase, CompactionOutcome};
use crate::brain::agent::context::CompactionScope;
use uuid::Uuid;

/// Lifecycle stage of one observability record.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CompactionEventStage {
    GateFire,
    BackgroundSpawn,
    SummariserAttemptStart,
    SummariserAttemptEnd,
    Apply,
    Suppress,
    ToolOffload,
    /// First provider response after a mutating action (#1025): compares the
    /// local invalidation estimate against the provider's own `cached_tokens`.
    CacheOutcome,
}

impl CompactionEventStage {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::GateFire => "gate_fire",
            Self::BackgroundSpawn => "background_spawn",
            Self::SummariserAttemptStart => "summariser_attempt_start",
            Self::SummariserAttemptEnd => "summariser_attempt_end",
            Self::Apply => "apply",
            Self::Suppress => "suppress",
            Self::ToolOffload => "tool_offload",
            Self::CacheOutcome => "cache_outcome",
        }
    }
}

/// Why compaction fired or was suppressed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CompactionTrigger {
    Auto65,
    Manual,
    Emergency,
    LoopGuard,
    NonReducing,
    /// #1255: the request's true floor is above the compaction gate, so no pass
    /// can bring the window down. The gate fired, the floor refused.
    FloorAboveGate,
    BackgroundApply,
    Tier0ToolOffload,
    /// Post-turn idle consolidation below the 65% gate (#1016).
    IdlePostTurn,
}

impl CompactionTrigger {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Auto65 => "auto_65",
            Self::Manual => "manual",
            Self::Emergency => "emergency",
            Self::LoopGuard => "loop_guard",
            Self::NonReducing => "non_reducing",
            Self::FloorAboveGate => "floor_above_gate",
            Self::BackgroundApply => "background_apply",
            Self::Tier0ToolOffload => "tier0_tool_offload",
            Self::IdlePostTurn => "idle_post_turn",
        }
    }
}

/// Sync compaction vs background summariser task.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CompactionPath {
    Sync,
    Background,
}

impl CompactionPath {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Sync => "sync",
            Self::Background => "background",
        }
    }
}

/// Caller context threaded into summariser attempts.
#[derive(Debug, Clone, Copy)]
pub(crate) struct CompactionRunContext {
    pub trigger: CompactionTrigger,
    pub path: CompactionPath,
    pub phase: Option<BudgetPhase>,
}

impl CompactionRunContext {
    pub(crate) const fn auto_sync(phase: BudgetPhase) -> Self {
        Self {
            trigger: CompactionTrigger::Auto65,
            path: CompactionPath::Sync,
            phase: Some(phase),
        }
    }

    pub(crate) const fn manual() -> Self {
        Self {
            trigger: CompactionTrigger::Manual,
            path: CompactionPath::Sync,
            phase: None,
        }
    }

    pub(crate) const fn background_auto() -> Self {
        Self {
            trigger: CompactionTrigger::Auto65,
            path: CompactionPath::Background,
            phase: None,
        }
    }

    pub(crate) const fn idle_post_turn() -> Self {
        Self {
            trigger: CompactionTrigger::IdlePostTurn,
            path: CompactionPath::Background,
            phase: Some(BudgetPhase::PostTurn),
        }
    }
}

/// Optional fields for one structured record. Unset options are omitted from the line.
#[derive(Debug, Clone, Default)]
pub(crate) struct CompactionEventFields {
    pub trigger: Option<CompactionTrigger>,
    pub path: Option<CompactionPath>,
    pub phase: Option<BudgetPhase>,
    pub scope: Option<CompactionScope>,
    pub outcome: Option<CompactionOutcomeKind>,
    pub usage_pct_before: Option<f64>,
    pub usage_pct_after: Option<f64>,
    /// The budget numerator `usage_pct_before` was computed from (#1037).
    ///
    /// `AgentContext::budget_token_count(static_overhead)` — the provider's own
    /// anchored count when one has been reported, else `token_count +
    /// static_overhead`. This is the ONE quantity that reconciles with
    /// `usage_pct_before`; nothing else in the record does.
    pub budget_tokens_before: Option<usize>,
    pub budget_tokens_after: Option<usize>,
    /// The raw local message estimate (`AgentContext::token_count`) (#1037).
    ///
    /// Never the budget basis: it omits both the provider anchor and the static
    /// request overhead. Emitted beside `budget_tokens_*` so the two are
    /// separable — the old single field carried one or the other depending on
    /// which emission site wrote it.
    pub raw_tokens_before: Option<usize>,
    pub raw_tokens_after: Option<usize>,
    /// Tokens the summariser actually READ (#1037).
    ///
    /// A third quantity again, and a legitimate one: for a delta or
    /// consolidation scope this is the scope's input, not the window. It used
    /// to ride in the budget field, where it read as a fill level and could be
    /// 821 tokens on a 134K window.
    pub summary_input_tokens: Option<usize>,
    /// Whether a provider-reported anchor was in force (#1037) — a
    /// **budget-basis switch**, not a cache anchor: it selects which count the
    /// budget trusts, and zeroing `static_overhead` is its consequence rather
    /// than its mechanism. (Renamed from `provider_anchor`, whose name invited
    /// exactly that misreading.)
    ///
    /// The discriminator between the two regimes: when true, `budget_tokens_*`
    /// is the provider's count moved by our own estimate and `static_overhead`
    /// is 0; when false, `budget_tokens_* == raw_tokens_* + static_overhead`.
    pub anchor_in_force: Option<bool>,
    /// Static request overhead added while un-anchored (#1037).
    pub static_overhead: Option<usize>,
    pub messages_before: Option<usize>,
    pub messages_after: Option<usize>,
    pub model: Option<String>,
    pub provider: Option<String>,
    pub attempt: Option<u32>,
    pub duration_ms: Option<u64>,
    pub summary_tokens: Option<usize>,
    pub truncated: Option<bool>,
    pub blocks_offloaded: Option<u32>,
    pub tokens_freed: Option<usize>,
    /// Prompt-cache invalidation estimate (#1025). Set on every stage whose
    /// action rewrote the replayed prompt; unset on the ones that did not
    /// (a suppress, a gate fire, a summariser attempt start).
    pub cache_break_at_seq: Option<usize>,
    pub cache_prefix_kept_tokens: Option<usize>,
    pub cache_invalidated_tokens: Option<usize>,
    pub cache_invalidated_pct: Option<f64>,
    /// Actual figures reported by the provider on the first response after
    /// the action, emitted on the `cache_outcome` stage. `None` when the
    /// provider reported no cache usage at all — an absent measurement, not
    /// a zero.
    pub actual_cached_tokens: Option<u64>,
    pub actual_prompt_tokens: Option<u64>,
    /// Which action the estimate on this line came from
    /// (`tool_offload` / `delta_apply` / `full_apply` / `consolidate`), so a
    /// `cache_outcome` record is readable on its own instead of needing the
    /// action's record correlated by timestamp.
    pub cache_mutation: Option<&'static str>,
}

/// Outcome without carrying marker text into logs.
#[derive(Debug, Clone, Copy)]
pub(crate) enum CompactionOutcomeKind {
    Summarised,
    TruncatedSummary,
    Truncated,
    LoopGuard,
    NonReducingBrake,
    /// #1255: refused because the true floor is above the gate.
    FloorAboveGate,
}

impl From<&CompactionOutcome> for CompactionOutcomeKind {
    fn from(value: &CompactionOutcome) -> Self {
        match value {
            CompactionOutcome::Summarised(_) => Self::Summarised,
            CompactionOutcome::TruncatedSummary(_) => Self::TruncatedSummary,
            CompactionOutcome::Truncated => Self::Truncated,
            CompactionOutcome::LoopGuard => Self::LoopGuard,
            CompactionOutcome::NonReducingBrake => Self::NonReducingBrake,
            CompactionOutcome::FloorAboveGate(_) => Self::FloorAboveGate,
        }
    }
}

impl CompactionOutcomeKind {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Summarised => "summarised",
            Self::TruncatedSummary => "truncated_summary",
            Self::Truncated => "truncated",
            Self::LoopGuard => "loop_guard",
            Self::NonReducingBrake => "non_reducing_brake",
            Self::FloorAboveGate => "floor_above_gate",
        }
    }
}

pub(crate) fn emit_compaction_event(
    stage: CompactionEventStage,
    session_id: Uuid,
    fields: &CompactionEventFields,
) {
    let trigger = fields.trigger.map(CompactionTrigger::as_str).unwrap_or("-");
    let path = fields.path.map(CompactionPath::as_str).unwrap_or("-");
    let phase = fields.phase.map(BudgetPhase::as_str).unwrap_or("-");
    let scope = fields.scope.map(CompactionScope::label).unwrap_or("-");
    let outcome = fields
        .outcome
        .map(CompactionOutcomeKind::as_str)
        .unwrap_or("-");

    let model = fields.model.as_deref().unwrap_or("-");
    let provider = fields.provider.as_deref().unwrap_or("-");
    tracing::info!(
        target: "compaction_event",
        session_id = %session_id,
        stage = stage.as_str(),
        trigger,
        path,
        phase,
        scope,
        outcome,
        usage_pct_before = ?fields.usage_pct_before,
        usage_pct_after = ?fields.usage_pct_after,
        budget_tokens_before = ?fields.budget_tokens_before,
        budget_tokens_after = ?fields.budget_tokens_after,
        raw_tokens_before = ?fields.raw_tokens_before,
        raw_tokens_after = ?fields.raw_tokens_after,
        summary_input_tokens = ?fields.summary_input_tokens,
        anchor_in_force = ?fields.anchor_in_force,
        static_overhead = ?fields.static_overhead,
        messages_before = ?fields.messages_before,
        messages_after = ?fields.messages_after,
        model,
        provider,
        attempt = ?fields.attempt,
        duration_ms = ?fields.duration_ms,
        summary_tokens = ?fields.summary_tokens,
        truncated = ?fields.truncated,
        blocks_offloaded = ?fields.blocks_offloaded,
        tokens_freed = ?fields.tokens_freed,
        cache_break_at_seq = ?fields.cache_break_at_seq,
        cache_prefix_kept_tokens = ?fields.cache_prefix_kept_tokens,
        cache_invalidated_tokens = ?fields.cache_invalidated_tokens,
        cache_invalidated_pct = ?fields.cache_invalidated_pct,
        actual_cached_tokens = ?fields.actual_cached_tokens,
        actual_prompt_tokens = ?fields.actual_prompt_tokens,
        cache_mutation = ?fields.cache_mutation,
        "compaction_event"
    );
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn emit_summariser_attempt_end(
    session_id: Uuid,
    run_ctx: CompactionRunContext,
    scope: CompactionScope,
    attempt: u32,
    model: &str,
    provider: &str,
    duration_ms: u64,
    summary_tokens: Option<usize>,
    truncated: Option<bool>,
) {
    emit_compaction_event(
        CompactionEventStage::SummariserAttemptEnd,
        session_id,
        &CompactionEventFields {
            trigger: Some(run_ctx.trigger),
            path: Some(run_ctx.path),
            phase: run_ctx.phase,
            scope: Some(scope),
            model: Some(model.to_string()),
            provider: Some(provider.to_string()),
            attempt: Some(attempt),
            duration_ms: Some(duration_ms),
            summary_tokens,
            truncated,
            ..Default::default()
        },
    );
}
