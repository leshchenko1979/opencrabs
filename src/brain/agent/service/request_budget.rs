//! Context-aware request budgets.
//!
//! A model context window is shared by input, hidden reasoning, and output.
//! Reserving the global 65,536-token output cap unchanged on a 200K route
//! leaves barely 134K for the conversation and makes every tool round collide
//! with compaction. Keep this arithmetic pure and provider-agnostic: the caller
//! supplies the active context window, and this module leaves at least 80% for
//! input while respecting the configured output ceiling.

/// Maximum share of a context window one request may reserve for output.
const OUTPUT_WINDOW_PERCENT: u32 = 20;

/// Cap `configured_max` so output cannot consume more than 20% of `context_window`.
///
/// A zero window means "unknown"; preserve the configured value rather than
/// inventing a capacity. Non-zero windows use integer arithmetic deliberately:
/// rounding down leaves the extra fraction to input headroom.
pub(crate) fn bounded_output_tokens(configured_max: u32, context_window: u32) -> u32 {
    if context_window == 0 {
        return configured_max;
    }
    configured_max.min(context_window.saturating_mul(OUTPUT_WINDOW_PERCENT) / 100)
}

/// The compaction continuation DOCUMENT budget, in tokens.
///
/// This is the size the continuation document *should* be, and the value
/// `enforce_summary_budget` trims to. It is deliberately NOT the summariser
/// request's output allowance: on providers that bill hidden reasoning inside
/// `max_output_tokens`, a request allowed only this much comes back CUT at this
/// size, with the reasoning counted inside it (#1933). The request is allowed
/// `compaction_summary_request_allowance()` instead — the document budget plus
/// a reasoning allowance — and the guard trims the result back to this budget.
///
/// The request allowance and the input-side `output_reserve` MUST derive from
/// the SAME arithmetic. When they disagree the request reserves less room than
/// the call is allowed to consume, and nothing trims the result: measured
/// 2026-10-04 the allowance was `bounded_output_tokens(65_536, 200_000)` =
/// 40 000 tokens while the reserve was a hard-coded 9 000 (4.44x), and 208 of
/// 210 live markers exceeded this budget (mean 27.8 KB, max 69.2 KB).
/// See opencrabs/opencrabs#1930.
///
/// #1275: this is the DEFAULT, not the only input. `[agent]
/// compaction_summary_max_tokens` overrides it through
/// [`resolved_compaction_summary_max_tokens`], and every function below takes
/// the configured value as an `Option<u32>` so the arithmetic stays pure (no
/// global) and the effective budget is a parameter rather than a hidden
/// constant.
///
/// The default moved 3 000 → 6 000 on the 2026-12-21 measurement: over the 24
/// summariser attempt-end rows on the ops profile that day the highest
/// HEALTHY success read 2 989 `summary_tokens` and the three cuts read
/// 3 071 / 3 088 / 3 095 — every cut landed just ABOVE the old 3 000 wall and
/// 22 of 24 fitted under it. A document whose natural length is ~3 100 tokens
/// could never finish at a 3 000 budget, however many times it was re-asked.
pub(crate) const COMPACTION_SUMMARY_MAX_TOKENS: u32 = 6_000;

/// Lowest `[agent] compaction_summary_max_tokens` that is honoured.
///
/// A value below this is a misconfiguration, not a preference: it would trim
/// every document to nothing, and it sits below the 1 000-token input floor
/// under which a summariser span is refused outright as not worth summarising
/// (#996). A misconfiguration has to degrade to the shipped default, never to
/// the destructive end of the range.
pub(crate) const COMPACTION_SUMMARY_MIN_TOKENS: u32 = 1_000;

/// Resolve the configured document budget to the one actually used.
///
/// `None` (unset) and an out-of-range value both fall back to
/// [`COMPACTION_SUMMARY_MAX_TOKENS`]; the out-of-range case warns, so the
/// operator meets it in the log rather than in a truncated document.
pub(crate) fn resolved_compaction_summary_max_tokens(configured: Option<u32>) -> u32 {
    match configured {
        Some(v) if v >= COMPACTION_SUMMARY_MIN_TOKENS => v,
        Some(v) => {
            tracing::warn!(
                configured = v,
                fallback = COMPACTION_SUMMARY_MAX_TOKENS,
                "#1275: [agent] compaction_summary_max_tokens is below the {} token floor; \
                 using the shipped default",
                COMPACTION_SUMMARY_MIN_TOKENS
            );
            COMPACTION_SUMMARY_MAX_TOKENS
        }
        None => COMPACTION_SUMMARY_MAX_TOKENS,
    }
}

/// Margin the same-model re-ask adds ON TOP of the document budget (#1275).
///
/// The #1269 re-ask asked again at EXACTLY the document budget, so a document
/// whose natural length was above the budget was GUARANTEED to cut again:
/// measured 2026-12-21, the three ops-profile cuts landed at 3 071 / 3 088 /
/// 3 095 `summary_tokens` against a 3 000 budget, and the retry re-asked at
/// `max_tokens 3000` — the same wall. A re-ask at the same size buys one more
/// cut, not a document.
///
/// One thousand tokens: an order of magnitude above the largest measured
/// overshoot (95), so a document that merely overruns the stated budget can
/// finish, and deliberately BELOW [`COMPACTION_SUMMARY_REASONING_HEADROOM_TOKENS`]
/// so the re-ask never asks for more than the first attempt was allowed.
pub(crate) const COMPACTION_SUMMARY_RETRY_FINISHING_MARGIN_TOKENS: u32 = 1_000;

/// The output allowance for a same-model re-ask of the summariser (#1275).
///
/// The document budget PLUS [`COMPACTION_SUMMARY_RETRY_FINISHING_MARGIN_TOKENS`].
/// A re-ask sized at `document_budget_tokens` exactly is the measured defect
/// this replaces: it cannot finish a document that is even one token over.
/// Callers must go through here rather than pass the budget straight to
/// `with_max_tokens`.
pub(crate) fn compaction_summary_retry_allowance(document_budget_tokens: u32) -> u32 {
    document_budget_tokens.max(1) + COMPACTION_SUMMARY_RETRY_FINISHING_MARGIN_TOKENS
}

/// Reasoning tokens the summariser may burn INSIDE its output allowance.
///
/// On providers that bill hidden reasoning inside `max_output_tokens`, the
/// allowance bounds reasoning + visible text TOGETHER. Measured 2026-10-04
/// (#1933): a 3 000-token allowance returned `usage_output=3000,
/// usage_reasoning=1842`, so the visible document was cut to ~1 158 tokens and
/// lost its §10 fence before it was ever persisted. Sized above that
/// measurement with margin, so a full document still fits once the reasoning is
/// paid for.
pub(crate) const COMPACTION_SUMMARY_REASONING_HEADROOM_TOKENS: u32 = 2_500;

/// Headroom the summariser *prompt* needs on top of its output allowance (~1k tokens).
const COMPACTION_PROMPT_HEADROOM_TOKENS: usize = 1_000;

/// The continuation DOCUMENT budget, in tokens, for a configured value.
///
/// Single source for the size the document should be and the value the trim
/// guard enforces. NOT the request's output allowance — see
/// `compaction_summary_request_allowance()`.
pub(crate) fn compaction_summary_output_tokens(configured: Option<u32>) -> u32 {
    resolved_compaction_summary_max_tokens(configured)
}

/// Tokens the post-compaction window reserves for keeping the most recent
/// exchange(s) VERBATIM (#943).
///
/// The summary IS the conversation; this is only the immediate hand-off, so it
/// is deliberately small — the comment that used to justify passing `0` here
/// was right that a large raw tail duplicates half the window and defeats the
/// point of compacting. What it missed is that the summariser's own quotation
/// of the last 6-8 pairs (`prompts/compaction.default.toml`) is the ONLY other
/// carrier of that exchange, and it competes for
/// [`COMPACTION_SUMMARY_MAX_TOKENS`] with the rest of the document. So the
/// exact words the user is continuing from are present only at the trimmer's
/// pleasure: measured 2026-11-22, the largest block in a live
/// `memory/YYYY-MM-DD.md` was 8 319 B against a 3 000-token budget.
pub(crate) const COMPACTION_VERBATIM_TAIL_TOKENS: usize = 2_000;

/// The verbatim tail budget for a window of `max_tokens`.
///
/// Capped proportionally as well as absolutely: a 32k window cannot afford the
/// full constant, and a 1M window has no use for more of it. Two orders of
/// magnitude below the window, so the tail can never be the thing that makes
/// compaction pointless.
pub(crate) fn compaction_verbatim_tail_tokens(max_tokens: usize) -> usize {
    COMPACTION_VERBATIM_TAIL_TOKENS.min(max_tokens / 50)
}

/// The summariser REQUEST's output allowance, in tokens.
///
/// The document budget PLUS a reasoning allowance: this is what is passed to
/// `LLMRequest::with_max_tokens`, and it is deliberately LARGER than the
/// document budget because reasoning is billed inside the allowance (#1933).
/// A generous request allowance is safe precisely BECAUSE
/// `enforce_summary_budget` trims the result to the DOCUMENT budget — #1930's
/// protection is intact.
///
/// Single source for BOTH call sites (background `compaction.rs`, manual
/// `/compact` in `context.rs`) so they cannot drift apart again.
pub(crate) fn compaction_summary_request_allowance(configured: Option<u32>) -> u32 {
    resolved_compaction_summary_max_tokens(configured)
        + COMPACTION_SUMMARY_REASONING_HEADROOM_TOKENS
}

/// Share of the summariser *input* a delta continuation document may occupy (#1014).
pub(crate) const DELTA_DOCUMENT_INPUT_FRACTION: f64 = 0.25;

/// Document budget for one compaction scope and input size (#1014).
///
/// Delta passes cap at 25% of the input (never above the resolved
/// [`COMPACTION_SUMMARY_MAX_TOKENS`]); full-window and consolidation keep the
/// fixed cap. `configured` is `[agent] compaction_summary_max_tokens`, so the
/// cap every arm clamps to is the operator's, not a compile-time constant
/// (#1275).
pub(crate) fn compaction_document_budget_tokens(
    scope: crate::brain::agent::context::CompactionScope,
    input_tokens: usize,
    configured: Option<u32>,
) -> u32 {
    use crate::brain::agent::context::CompactionScope;
    let cap = resolved_compaction_summary_max_tokens(configured);
    match scope {
        CompactionScope::DeltaSinceMarker => {
            let relative = (input_tokens as f64 * DELTA_DOCUMENT_INPUT_FRACTION).round() as u32;
            relative.clamp(1, cap)
        }
        CompactionScope::FullWindow | CompactionScope::SegmentConsolidation => cap,
    }
}

/// Request output allowance matching [`compaction_document_budget_tokens`].
///
/// Derived from the SAME resolved budget as the document itself (#1275): a
/// delta pass asking for 25% of a small input reserves that much plus the
/// reasoning headroom, not the flat cap plus headroom.
pub(crate) fn compaction_summary_request_allowance_for(
    scope: crate::brain::agent::context::CompactionScope,
    input_tokens: usize,
    configured: Option<u32>,
) -> u32 {
    compaction_document_budget_tokens(scope, input_tokens, configured)
        + COMPACTION_SUMMARY_REASONING_HEADROOM_TOKENS
}

/// Room the input budget must reserve for the summariser call: its output
/// allowance plus the prompt headroom.
///
/// `context.rs` subtracts this from the snapshot's context window to size the
/// messages sent to the summariser. Deriving it from the same arithmetic is the
/// whole point: a reserve smaller than the allowance means the summariser is
/// handed more input than the window can hold.
///
/// Sized against the RESOLVED CAP rather than a scope-derived budget: it is
/// computed before the input is trimmed, so it has to be the worst case any
/// scope can ask for. No scope exceeds the cap.
pub(crate) fn compaction_summary_input_reserve(configured: Option<u32>) -> usize {
    compaction_summary_request_allowance(configured) as usize + COMPACTION_PROMPT_HEADROOM_TOKENS
}

/// Fill level at which Tier-1 compaction fires, as a percentage of the window.
pub(crate) const COMPACTION_TARGET_PCT: f64 = 65.0;

/// Fill level at which a turn stops running ahead of an in-flight summariser
/// and waits for it, and the fill the failure-only truncation cuts back to.
pub(crate) const BACKPRESSURE_CEILING_PCT: f64 = 80.0;

/// The historical pre-truncation trigger, as a percentage of the window.
///
/// NOT a gate. This tree has no pre-truncation step: the 85% target went away
/// when truncation became the failure-only net, and `safety_truncate_to_80`
/// now cuts to [`BACKPRESSURE_CEILING_PCT`]. The value is carried in
/// [`Thresholds`] because it is part of the threshold set a window is budgeted
/// against and is reported with the others for forensics — the boundary the
/// old design used is exactly what a reintroduction would need to know.
pub(crate) const PRE_TRUNCATE_PCT: f64 = 85.0;

/// Compaction thresholds as a function of the window they apply to.
///
/// These percentages used to be bare literals at separate call sites with
/// nothing tying them together, so a size-dependent policy could not be
/// expressed at all (#1045). They have one home now: a policy that varies with
/// the window is a change here and nowhere else.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Thresholds {
    /// Compaction target, as a percentage of the window: the Tier-1 soft
    /// trigger at or above which the summariser is asked to run.
    pub compaction_target_pct: f64,
    /// Backpressure ceiling, as a percentage of the window: at or above this a
    /// turn stops running ahead of an in-flight summariser and waits for it.
    /// It is also the fill the failure-only truncation cuts down to.
    pub backpressure_ceiling_pct: f64,
    /// Pre-truncation trigger, as a percentage of the window. Reported, never
    /// gated on — see [`PRE_TRUNCATE_PCT`].
    pub pre_truncate_pct: f64,
}

/// Thresholds for a given window.
///
/// Today every window gets the same values — that is the point of the seam
/// rather than of the numbers: a window-dependent policy lands here instead of
/// being spread across the gate, the ceiling and the truncation target.
pub(crate) const fn thresholds_for(_context_window: u32) -> Thresholds {
    Thresholds {
        compaction_target_pct: COMPACTION_TARGET_PCT,
        backpressure_ceiling_pct: BACKPRESSURE_CEILING_PCT,
        pre_truncate_pct: PRE_TRUNCATE_PCT,
    }
}
