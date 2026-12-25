//! Context-budget enforcement for a session's live context window.
//!
//! Extracted from `tool_loop.rs` (was lines 134-330) as part of the
//! 2026-05-04 Linor-flagged refactor: `tool_loop.rs` was 4,047 lines. Lives
//! next to the rest of `impl AgentService` in the same crate; callers still
//! invoke it as `self.enforce_context_budget(...)`: once at turn start, and at
//! each mid-loop budget check inside the tool loop (before a provider call,
//! after calibration, and after tool results).
//!
//! One visit runs these steps, in this order:
//!
//! 1. An in-flight summariser gets first refusal: a document that has landed
//!    is applied, and an unfinished one is WAITED for only when a reply is
//!    about to be composed (`BudgetPhase::TurnStart`) or the fill has reached
//!    the 80% back-pressure ceiling. An idle consolidation keeps running
//!    across turn starts instead (#1023) and is held for its own settle point.
//! 2. At or above 90% an inflated provider anchor is discarded first, so every
//!    measurement below reads the fill the provider will actually bill.
//! 3. Two brakes, both ahead of any provider call: the #438 loop guard and the
//!    #833 non-reducing brake. They suppress compaction instead of paying for
//!    a summary that cannot help, and may still safety-truncate a pinned
//!    window to 80%.
//! 4. Tier 1 (#996): summarise the OLDEST messages that fit the summariser's
//!    input budget, then cut exactly those, up to `MAX_HEAD_CUTS` passes.
//!    Nothing is announced or spawned while work is already in flight
//!    (`gate_announces_compaction`, #1686). With `background_compaction` on
//!    this is a spawned task whose document the next visit applies; otherwise
//!    the turn blocks on it.
//!
//!    Tier 0 tool-output offloading is NOT part of this visit any more (#1088):
//!    rewriting tool blocks deep in the cached prefix measured 3.13x
//!    cache-negative, and 26 of 36 offloads were followed by a compaction
//!    anyway (median gap 3.6 minutes). It now runs only on the consolidation
//!    path (`offload_before_consolidation_summariser`, #1009), where the
//!    summariser is about to rewrite the window regardless.
//! 5. Hard truncation to 80% (`safety_truncate_to_80`) is the FAILURE NET
//!    ONLY: after every summariser attempt has failed, inside the two brakes,
//!    and on the provider-overflow recovery (`try_emergency_head_cuts`, whose
//!    last resort is `apply_emergency_safety_truncate`). It is never the entry
//!    condition — pre-#996 a 90% floor truncated BEFORE any summariser ran, so
//!    the dropped messages were never described by anything.
//!
//! Every path that drops messages must persist a marker row
//! (`CompactionOutcome::marker`); a window that shrank without one reloads the
//! overflow it just shed on the next restart.

use super::builder::AgentService;
use super::compaction_event::{
    CompactionEventFields, CompactionEventStage, CompactionOutcomeKind, CompactionPath,
    CompactionRunContext, CompactionTrigger, emit_compaction_event,
};
use super::compaction_notice::CompactionNotifier;
use super::prompt_file::CompactionPrompts;
use super::types::{ProgressCallback, ProgressEvent, ToolSize};
use crate::brain::agent::context::{AgentContext, CompactionScope};
use crate::brain::agent::error::AgentError;
use std::sync::Arc;
use uuid::Uuid;

/// What `enforce_context_budget` did to the context on this visit.
///
/// Every variant MUST be persisted as a DB marker row. The summarised case is
/// obvious. The truncated case is the one that bit us: dropping the oldest
/// messages without writing a marker leaves `messages_from_last_compaction`
/// pointing at the same old anchor, so the next restart reloads the history
/// that just overflowed and overflows again on the first turn. Two sessions
/// died that way on 2026-05-05 (397% and 372% context, 793k tokens still in
/// the DB, a fresh loop on every user message). A marker with no summary is
/// lossy; no marker at all is unrecoverable.
pub(crate) enum CompactionOutcome {
    /// A summary was produced and swapped into the live context. The String is
    /// the exact marker text the apply step welded into the context — banner
    /// plus summary — so the persisted row carries the same bytes the live
    /// context does (#1928).
    Summarised(String),
    /// #994: the summariser's document was CUT at its output limit
    /// (`finish_reason=length`), so there is no summary — but this is NOT the
    /// `Truncated` class below, and conflating the two would be a lie in both
    /// directions. The summariser did not fail (it answered, and its answer was
    /// cut short), and the marker text says so; `Truncated`'s text claims every
    /// attempt failed, which is false here.
    ///
    /// The String is the exact marker text the apply welded in — the
    /// truncated-summary notice, scope-worded (#994) — so the persisted row
    /// carries the same bytes the live context does (#1928).
    TruncatedSummary(String),
    /// Every summariser attempt failed, so the oldest messages were dropped
    /// to fit the window instead. Nothing before this point survives.
    Truncated,
    /// #438 A3: compaction was SUPPRESSED, not performed — a run of
    /// compactions produced no completed tool call between them, so another
    /// attempt would spend a provider call on a context that has not come
    /// down. The marker still has to land: the #226 harm was a session that
    /// looped in SILENCE, and a break the model never sees is that same
    /// silence at a lower bill.
    LoopGuard,
    /// #833: compaction was SUPPRESSED because the last
    /// [`COMPACTION_NON_REDUCING_BRAKE_STREAK`] compactions each left the
    /// context at least as full as they found it.
    ///
    /// A distinct arm from `LoopGuard` because the evidence is different and so
    /// is the advice: the loop guard says "you have made no progress, stop
    /// re-summarising", this one says "compaction itself is adding to the
    /// window", which is the only case where doing LESS is the fix.
    NonReducingBrake,
    /// #1255: compaction was REFUSED because the request's TRUE FLOOR is above
    /// the gate — no pass can bring this window down, so spawning one would
    /// spend a provider call to learn what the arithmetic already says.
    ///
    /// Session `40427d4f` (2026-12-13): six passes, three of them increasing
    /// the fill, net +401 tokens on a 200K window whose floor was 94.84%. The
    /// selector had reported a 5,825-token floor against a 100,000-token target
    /// because it measured the MESSAGES from zero and dropped both the brain
    /// and the static request overhead; [`AgentContext::true_floor`] is that
    /// missing quantity, carried here so the marker can name each irreducible
    /// term.
    FloorAboveGate(crate::brain::agent::context::CompactionFloor),
}

impl CompactionOutcome {
    /// The marker row to persist. `trigger` names what prompted this
    /// compaction (empty for the ordinary paths), so each call site keeps its
    /// own wording without copying the marker text five times.
    pub(crate) fn marker(&self, trigger: &str) -> String {
        match self {
            // #1928: the payload IS the applied marker (banner + summary).
            // Persist those bytes; rebuilding the banner here is exactly how
            // the in-memory marker and the DB row drifted apart — a delta
            // segment's sentinel never reached the DB, so the loader counted
            // every segment as a fresh boundary and kept only the newest.
            // The trigger decoration rides the full-window banner's
            // "compacted." sentence; the delta and consolidation banners carry
            // no such sentence and are persisted unchanged.
            Self::Summarised(applied_marker) if trigger.is_empty() => applied_marker.clone(),
            Self::Summarised(applied_marker) => applied_marker.replacen(
                "automatically compacted.",
                &format!("automatically compacted{trigger}."),
                1,
            ),
            // #994: the payload IS the notice the apply welded in — the same
            // rule as `Summarised` (#1928), because a row rebuilt here could
            // drift from the bytes the live context carries. The full-window
            // notice opens with the same "automatically compacted." sentence,
            // so the trigger decoration applies to it and to nothing else.
            Self::TruncatedSummary(applied_marker) if trigger.is_empty() => applied_marker.clone(),
            Self::TruncatedSummary(applied_marker) => applied_marker.replacen(
                "automatically compacted.",
                &format!("automatically compacted{trigger}."),
                1,
            ),
            Self::Truncated => format!(
                "[CONTEXT COMPACTION — The conversation was automatically compacted{trigger}. \
                 No summary is available: every summariser attempt failed, so the oldest \
                 messages were dropped to fit the window. Older turns remain in the database — \
                 use the `session_search` tool (filter by time or message id) to recover the \
                 dropped span. The recent tail below this marker was kept verbatim.]"
            ),
            Self::LoopGuard => format!(
                "[CONTEXT COMPACTION SUSPENDED — The conversation crossed the compaction \
                 threshold{trigger}, but the last {streak} compactions ran with no completed \
                 tool call between them, so compacting again would spend another attempt on a \
                 context that has not come down. Nothing was summarised: this is the harness \
                 breaking a loop, not a fresh start. Anything the guard could free without a \
                 summary has already been freed, so finish the step you are on — or tell the \
                 user plainly what is blocking you — rather than re-summarising the \
                 conversation this turn.]",
                streak = COMPACTION_LOOP_GUARD_STREAK,
            ),
            Self::NonReducingBrake => format!(
                "[CONTEXT COMPACTION SUSPENDED — The conversation crossed the compaction \
                 threshold{trigger}, but the last {streak} compactions each left the context at \
                 least as full as they found them: summarising was adding more than it removed. \
                 Nothing was summarised this time, on purpose — the harness is not repeating a \
                 move that measurably does not work. Finish or abandon the step you are on, and \
                 tell the user plainly what is blocking you, rather than re-summarising the \
                 conversation.]",
                streak = COMPACTION_NON_REDUCING_BRAKE_STREAK,
            ),
            // #1255: the refusal's own marker. It names the floor and each
            // irreducible term, because "compaction declined" without the
            // arithmetic reads as a bug — the model's next move depends on
            // knowing that the window CANNOT come down by summarising, so the
            // only way forward is to finish the step or tell the user.
            Self::FloorAboveGate(floor) => {
                let terms = format!(
                    "skill/brain {a} tok, document {b} tok, static overhead {c} tok",
                    a = floor.skill_or_brain_tokens,
                    b = floor.document_tokens,
                    c = floor.static_overhead_tokens,
                );
                format!(
                    "[CONTEXT COMPACTION SUSPENDED — The conversation crossed the compaction \
                     threshold{trigger}, but this request's floor is {floor_pct:.1}% of the \
                     window ({floor_tokens} tok) — above the {gate:.0}% gate — so no summariser \
                     pass can bring it down. Nothing was summarised: the floor is {terms}. \
                     Compacting again would spend a call to relearn that. Finish or abandon the \
                     step you are on, and tell the user plainly what is blocking you.]",
                    floor_pct = floor.floor_pct,
                    floor_tokens = floor.floor_tokens,
                    gate = super::request_budget::COMPACTION_TARGET_PCT,
                )
            }
        }
    }
}

/// Per-session compaction TREND (#438 S1).
///
/// One definition, three readers: the compactor prompt reports the streak and
/// the window it started from (A4), the loop guard breaks a run of compactions
/// that produced no work (A3), and the shed decides whether the model already
/// ignored the budget (A5).
///
/// Lives in `AgentService`, NOT in `AgentContext`: the context is rebuilt from
/// the database at the start of every turn, so a counter kept there could never
/// observe two compactions in a row.
/// How many recent continuation-document sizes feed the median prior (#1013).
pub(crate) const RECENT_SUMMARY_CAPACITY: usize = 5;

#[derive(Debug, Clone, Copy)]
pub(crate) struct CompactionState {
    /// Consecutive compactions with no completed tool call between them.
    /// Cleared by any committed tool result. A value that keeps climbing is
    /// the signature of the #226 loop: the floor is not coming down.
    pub(crate) compaction_streak: u32,
    /// Consecutive successful compactions that left the fill at least as high
    /// as they found it (#833).
    ///
    /// Deliberately separate from `compaction_streak`: that one counts
    /// compactions with no completed tool call between them, which a busy lane
    /// never accumulates — it fired once in 396 compactions. This one counts
    /// compactions that measurably bought nothing, which is the busy-lane loop
    /// and the reason the existing brake could not see it.
    pub(crate) non_reducing_streak: u32,
    /// Tokens the last continuation document cost this session. 0 until the
    /// first compaction lands; the scope decision uses it as its prior, so a
    /// session that writes 6k-token documents is judged against 6k, not
    /// against the measured median.
    pub(crate) last_summary_tokens: usize,
    /// Ring of recent successful document sizes (#1013); oldest at index 0.
    pub(crate) recent_summary_tokens: [usize; RECENT_SUMMARY_CAPACITY],
    /// Count of valid entries in `recent_summary_tokens`.
    pub(crate) recent_summary_len: u8,
    /// #1255: has this session already been told that its TRUE FLOOR is above
    /// the compaction gate?
    ///
    /// The gate is re-entered on EVERY tool iteration, so a refusal that
    /// announced itself each time would put a `SUSPENDED` marker row and a card
    /// line into the window per iteration — the same six-row noise the six
    /// passes produced, except a marker row COSTS tokens instead of spending a
    /// provider call, so it would grow the very fill it is reporting on. The
    /// refusal is a statement of arithmetic that does not change until the
    /// window does, so it is announced once per episode and cleared when the
    /// gate stops firing or a real pass lands.
    pub(crate) floor_refusal_announced: bool,
}

impl Default for CompactionState {
    fn default() -> Self {
        Self {
            compaction_streak: 0,
            non_reducing_streak: 0,
            last_summary_tokens: 0,
            recent_summary_tokens: [0; RECENT_SUMMARY_CAPACITY],
            recent_summary_len: 0,
            floor_refusal_announced: false,
        }
    }
}

impl CompactionState {
    /// Median of recent documents, else last size, else the global prior (#1013).
    pub(crate) fn expected_summary_tokens(&self) -> usize {
        if self.recent_summary_len == 0 {
            return if self.last_summary_tokens > 0 {
                self.last_summary_tokens
            } else {
                AgentContext::DEFAULT_SUMMARY_TOKENS
            };
        }
        let len = self.recent_summary_len as usize;
        let mut values: Vec<usize> = self.recent_summary_tokens[..len].to_vec();
        values.sort_unstable();
        let mid = len / 2;
        if len.is_multiple_of(2) {
            (values[mid - 1] + values[mid]) / 2
        } else {
            values[mid]
        }
    }
}

/// Frozen segment count above which idle post-turn consolidation may run (#1016).
pub(crate) const IDLE_CONSOLIDATION_MIN_SEGMENTS: usize = 5;

/// Frozen segment block size (tokens) that may trigger idle consolidation (#1016).
pub(crate) const IDLE_CONSOLIDATION_MIN_SEGMENT_TOKENS: usize = 12_000;

/// Share of the RETAINED prefix an idle consolidation must reclaim before it is
/// worth invalidating the provider's prompt cache (#1023).
///
/// **The trade this number states.** A consolidation rewrites the context
/// prefix, and providers cache that prefix by exact bytes. The rewrite
/// invalidates the cache, so the next call re-creates every surviving token at
/// the cache-WRITE rate (1.25x input) instead of reading it at the cache-READ
/// rate (0.1x). The one-off cost of the bust is therefore `1.15 x retained`, and
/// the return is `0.1 x reclaimed` on each call after it — the reclaimed tokens
/// would themselves have been cache reads, and now are not sent at all.
///
/// Break-even is `N = 11.5 x retained / reclaimed` provider calls, so the share
/// is the whole decision: 25% pays back in ~46 calls, 10% in ~115, 1% in ~1,150.
/// At 25% a session that keeps working for another few dozen turns comes out
/// ahead, and a merge that clears a quarter of what survives is a real
/// consolidation rather than a reshuffle. Below it the arithmetic gets silly
/// fast — [`MIN_REDUCTION_PCT`] calls a 1-point drop "reducing", and 1% of a
/// 70k prefix would need 1,150 calls to repay a full cache re-creation, i.e. a
/// straight loss.
///
/// No share makes the bust pay for itself on the NEXT call alone: that needs
/// `reclaimed > 11.5 x retained`, and the reclaim is bounded by the window
/// itself, so the sum can never exceed ~8% of the retained prefix. In other
/// words every consolidation is a bet on the session continuing — which is why
/// this gate applies only to IDLE work, where nothing is forcing the merge.
pub(crate) const IDLE_CONSOLIDATION_MIN_GAIN_FRACTION: f64 = 0.25;

/// The reclaim, in tokens, that a retained prefix of this size must beat (#1023).
///
/// One place for the arithmetic so the gate and the log line that reports a
/// decline can never disagree about the threshold.
pub(crate) fn idle_consolidation_min_gain_tokens(retained_prefix_tokens: usize) -> usize {
    (retained_prefix_tokens as f64 * IDLE_CONSOLIDATION_MIN_GAIN_FRACTION).ceil() as usize
}

/// Is an idle/background consolidation worth busting the prompt cache for? (#1023)
///
/// Pure, so the boundary is testable without a service: the caller supplies the
/// projected reclaim and the prefix that survives the merge.
///
/// A merge that reclaims nothing can never pay for the provider call it costs,
/// so it is declined even when the retained prefix is empty and the threshold
/// is zero. The share itself is documented on
/// [`IDLE_CONSOLIDATION_MIN_GAIN_FRACTION`].
pub(crate) fn idle_consolidation_worth_the_cache(
    projected_reclaim_tokens: usize,
    retained_prefix_tokens: usize,
) -> bool {
    projected_reclaim_tokens > 0
        && projected_reclaim_tokens >= idle_consolidation_min_gain_tokens(retained_prefix_tokens)
}

/// A summariser running against a snapshot of a session's context while that
/// session keeps taking turns.
///
/// There is deliberately no cancel handle. Cancelling an in-flight summary to
/// make room is what produced the 2026-05-05 loop: the context was truncated,
/// the summary that would have justified the truncation was thrown away, and
/// no marker was written, so every restart replayed the overflow. When the
/// context outgrows the headroom the turn WAITS for this task instead.
pub(crate) struct PendingCompaction {
    handle: Option<
        tokio::task::JoinHandle<
            crate::brain::agent::error::Result<super::context::CompactionDocument>,
        >,
    >,
    /// Idle consolidation (#1016): the summariser runs detached; completion
    /// lands here instead of on a join handle the turn would cancel.
    idle_completion: Option<
        Arc<
            std::sync::Mutex<
                Option<crate::brain::agent::error::Result<super::context::CompactionDocument>>,
            >,
        >,
    >,
    idle_done: Arc<tokio::sync::Notify>,
    idle_cancel: Option<tokio_util::sync::CancellationToken>,
    /// Length of the message vector when the snapshot was taken. Everything
    /// after this index arrived while the summariser was thinking and is not
    /// described by the summary, so the swap re-appends it.
    snapshot_len: usize,
    /// What the summariser was pointed at (#1649): the whole window, the
    /// delta since the last marker, or the frozen segments. The apply path
    /// dispatches on this — a delta lands as a new frozen segment, a
    /// consolidation replaces the segments, a full window swaps everything.
    scope: CompactionScope,
    /// Fill level at spawn time, reported as the "before" on the receipt so
    /// the number reflects the context that was actually summarised.
    snapshot_usage_pct: f64,
    /// Token count at spawn time (#135) — absolute "before" for the
    /// receipt, same boundary as `snapshot_usage_pct`.
    snapshot_tokens: usize,
    /// Budget numerator at spawn time (#1037): `budget_token_count(static_overhead)`,
    /// the SAME quantity `snapshot_usage_pct` was computed from.
    ///
    /// Carried beside `snapshot_tokens` rather than replacing it because the
    /// `apply` record emits both: the old single field meant the raw estimate
    /// on one emission site and the budget numerator on another, so a reader
    /// reconciling `usage_pct_before` against it got a different answer per
    /// stage.
    snapshot_budget_tokens: usize,
    /// Token size of the input `scope` selected: the delta since the last
    /// marker, the joined segments, or the whole window (#833 follow-up).
    ///
    /// NOT the same quantity as `snapshot_tokens`, and the difference is the
    /// whole point of carrying both: `snapshot_tokens` is the window the
    /// receipt reports as "before", this is what the summariser actually read.
    /// On a `DeltaSinceMarker` pass the two differ by the frozen segments —
    /// which is exactly why the fill can climb while a delta runs.
    input_tokens: usize,
    /// Which trigger spawned this summariser (#1649): the auto-65% gate, the
    /// post-turn idle consolidation, or a manual `/compact`. The apply path
    /// dispatches on it — only `IdlePostTurn` results may be held for settle or
    /// applied eagerly from the idle-ready callback — and the receipt names it.
    spawn_trigger: CompactionTrigger,
    /// Frozen segment count at spawn (#1016 Telegram notice).
    segments_before: usize,
    /// The compaction boundary's identity at spawn (#1023): the `rowid` of the
    /// newest RESTART marker, `None` when the session had never been compacted.
    ///
    /// This is the whole witness the idle-apply guard needs. `messages` is
    /// append-only by design, so "the prefix changed" is exactly "a compaction
    /// moved the boundary": rows appended after spawn are legitimate (the
    /// summary never described them and the apply re-appends them as the
    /// delta), but a NEW boundary row means the window the summariser read was
    /// replaced by a synchronous compaction — or the summariser's own subject
    /// was cut — and its document may no longer be applied over fresher state.
    ///
    /// The field used to be `snapshot_prefix_hash: u64`, a content hash of the
    /// first `snapshot_len` messages. That could never match: it was computed
    /// on the LIVE `AgentContext` at spawn (`Vec<ContentBlock>` with ToolUse,
    /// ToolResult and Thinking intact) and on a DB-rehydrated context at apply
    /// (`Text` + optional `Thinking`), so any session with tool rows or
    /// reasoning produced different bytes on the two sides — and the
    /// `snapshot_len.min(len)` clamp hid a second divergence, since the
    /// reloaded window is shorter and a different number of messages was
    /// hashed. Measured on the live box: 10 `background_spawn` idle
    /// post-turns, 0 applies, 5 `eager apply skipped`.
    spawn_boundary_rowid: Option<i64>,
    started: std::time::Instant,
}

impl PendingCompaction {
    pub(super) fn is_still_running(&self) -> bool {
        if let Some(h) = &self.handle {
            return !h.is_finished();
        }
        if let Some(c) = &self.idle_completion {
            return c.lock().ok().is_some_and(|slot| slot.is_none());
        }
        false
    }

    /// Stop a summariser whose subject no longer exists.
    ///
    /// Not the same move as cancelling to reclaim headroom, which is what
    /// looped two sessions in May: there the summary was still the thing that
    /// would have made the truncation recoverable. Here the context it
    /// describes has already been replaced by a synchronous compaction, so
    /// the result could only overwrite fresher state. Letting it run would
    /// spend a provider call on a summary nothing may apply.
    pub(super) fn abort(self) {
        if let Some(h) = self.handle {
            h.abort();
        }
        if let Some(cancel) = self.idle_cancel {
            cancel.cancel();
        }
    }
}

/// Whether a compaction boundary moved between a summariser's spawn and its
/// apply (#1023).
///
/// The `messages` table is append-only, so this is the ONLY change that can
/// invalidate a background summary: a newer RESTART marker means a compaction
/// wrote a boundary after the summariser froze its window, and the document
/// describes state that has already been replaced. Rows APPENDED since spawn
/// are legitimate — the apply re-appends them as the delta — so a row count is
/// deliberately not part of this comparison.
///
/// `Option<i64>` is the complete witness: `None` means the session had no
/// boundary at all, which is a different window from any `Some(rowid)`.
pub(crate) fn compaction_boundary_moved(spawn: Option<i64>, current: Option<i64>) -> bool {
    spawn != current
}

/// Whether this visit must block on an in-flight idle consolidation.
fn must_wait_for_idle_compaction(phase: BudgetPhase, usage_pct: f64) -> bool {
    if phase == BudgetPhase::TurnStart {
        return false;
    }
    must_wait_for_compaction(phase, usage_pct)
}

/// Where in a turn a budget check is happening.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum BudgetPhase {
    /// About to answer a user. A summary in flight is waited for here: the
    /// reply would otherwise be composed against a context that is one swap
    /// away from being replaced, and the user is already waiting on a reply
    /// anyway, so the wait costs them nothing extra.
    TurnStart,
    /// Between provider calls inside the tool loop. A summary in flight keeps
    /// running unless the context has climbed to the ceiling.
    MidLoop,
    /// After a turn settles; idle consolidation spawns here (#1016).
    PostTurn,
}

impl BudgetPhase {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::TurnStart => "turn_start",
            Self::MidLoop => "mid_loop",
            Self::PostTurn => "post_turn",
        }
    }
}

/// What a visit found in the session's pending slot.
pub(crate) enum PendingState {
    /// Nothing in flight.
    Empty,
    /// Still thinking, and this visit is not obliged to wait for it.
    StillRunning,
    /// A compaction landed and was swapped into the live context. Carries the
    /// OUTCOME (#994), not just the marker text: a background summariser can
    /// finish CUT, and the visit that applies it must hand the caller
    /// `TruncatedSummary` rather than `Summarised` — the class decides both the
    /// persisted variant and what the card says. The payload is the exact
    /// marker text the apply welded in (#1928).
    Applied(CompactionOutcome),
    /// The task finished without a summary. Spawning another would just
    /// repeat the same failing call on every visit, so the caller falls back
    /// to the blocking path and its attempt budget.
    Failed,
}

/// What the 65% gate owes a session that has just crossed it (#1686).
///
/// True only when this visit starts or performs a summariser. The gate is
/// re-entered on every tool iteration while a background summariser is in
/// flight, and the announcement used to sit above that dispatch, so session
/// `a58b8714` logged 128 gate WARNs. Across 2026-09-22 and 23 the ratio was
/// 241 gate hits against 27 compactions that actually applied: roughly nine
/// announcements, spawns and ledger rows per summariser.
/// Each repeat paid three times: a WARN line, a `tokio::spawn`, and a
/// feedback-ledger row asserting a compaction had started.
///
/// A `Failed` visit does announce. It falls back to the blocking path, which
/// is a second summariser rather than a repeat of the first.
pub(crate) fn gate_announces_compaction(state: &PendingState) -> bool {
    matches!(state, PendingState::Empty | PendingState::Failed)
}

/// The body of the gate WARN, extracted so tests can assert what actually
/// prints. The value is shown with one decimal and the trigger is stated as a
/// label: the integer format once turned a 65.4% fill into
/// "Context at 65% (>65%)", a sentence contradicting its own claim (#1733).
pub(crate) fn gate_warn_message(usage_pct: f64) -> String {
    format!(
        "Context at {:.1}% (threshold 65%) — triggering LLM compaction",
        usage_pct
    )
}

/// Fill level at which a turn stops running ahead of the summariser and waits
/// for it. Above this there is not enough headroom left to be confident the
/// next provider call fits, and blocking here is exactly what the code did
/// before compaction went to the background.
///
/// The VALUE lives in `request_budget::thresholds_for` (#1045) — the one home
/// for the compaction percentages. It is read here as a const because
/// `must_wait_for_compaction` has no window in hand to pass; window 0 means
/// "unknown", which takes the default policy.
const BACKPRESSURE_CEILING_PCT: f64 =
    super::request_budget::thresholds_for(0).backpressure_ceiling_pct;

/// #438 A3: the streak at which a run of compactions stops being compaction and
/// starts being a loop.
///
/// Two, because compaction exists to buy the session room. The first one on a
/// context that never came down is a judgement call; the second, with no
/// completed tool call in between, is the #226 evidence — the floor is not
/// coming down on its own, and neither the in-flight path (`PendingState` has
/// no "abandoned" arm) nor Tier 2 can move a window pinned by one or two
/// outsized messages.
pub(crate) const COMPACTION_LOOP_GUARD_STREAK: u32 = 2;

/// #438 A3 — has this session's compaction run stopped being compaction?
///
/// Pure, over the streak S1 already maintains: no second counter, no clock, no
/// IO. The caller owns the break, so this stays testable without a service.
///
/// The guard, and what it is worth. `N` compactions with no completed tool call
/// between them means the context never came down, and `hard_truncate_to`
/// (`context.rs`) stopping at two messages is why: it cannot drop below two, so
/// a window held open by one or two outsized messages re-triggers compaction on
/// every visit. Compacting again cannot fix that, and the #226 harm was never
/// the compaction itself — it was the session looping in silence for ~7 h. So
/// the caller brakes visibly (`CompactionOutcome::LoopGuard`) instead of
/// summarising again.
///
/// What the brake cannot do matters as much as what it can. Keeping the floor
/// moving needs something the caller can reach that is NOT compaction, and
/// neither `PendingState` nor the safety truncation provides one: unresolved,
/// the turn proceeds unshrunken and the loop stays alive, spending turns rather
/// than provider calls. That is why `N` is 2 and why it must not be raised —
/// the only lever that would raise it (sparing the rare second, working
/// compaction via a `streak >= 1` tail) also admits the pathological
/// first-at-1-then-no-recovery run, and this predicate cannot tell those two
/// apart because it has no outcome to read. Sizing that bound is the escalation
/// half of #438 (a run that will not resolve must reach the owner); until it
/// lands, the guard brakes on the predicate it has.
pub(crate) fn compaction_loop_guard(compaction_streak: u32) -> bool {
    compaction_streak >= COMPACTION_LOOP_GUARD_STREAK
}

/// #1031 — does a compaction with this trigger count toward the BRAKES?
///
/// Both brakes this session keeps are fed from one receipt: the #438 loop-guard
/// streak (`compaction_streak`) and the #833 non-reducing streak
/// (`non_reducing_streak`). They are the same disease with a different pulse —
/// a floor that will not come down versus a lane that is working while each
/// compaction raises the fill — so one predicate governs both rather than two
/// copies that can drift.
///
/// Every trigger counts EXCEPT two, and each exclusion is structural rather
/// than a concession.
///
/// **`IdlePostTurn`** — the brake above exists for one shape: a window whose
/// floor will not come down, so compaction re-triggers on every visit while the
/// session loops in silence (#226). An idle post-turn consolidation cannot be
/// that shape, on both sides of its own gate:
///
/// - it only spawns while fill is **below** 65% (`maybe_spawn_idle_consolidation`),
///   so the floor has already come down — the exact opposite of the pathology;
/// - it runs **after** the turn settled, so by construction no completed tool
///   call can sit between it and the next compaction. Counting it would satisfy
///   the brake's predicate by definition rather than by evidence, and two
///   ordinary idle merges on a busy session would brake a lane that is working.
///
/// **`Manual`** (#1210) — this was a dead arm until `/compact` started reporting
/// through `note_compaction_success`: nothing constructed it for the receipt
/// path, so the exclusion costs nothing that was ever live. It is excluded for
/// the reason that makes the rest of the list coherent: every trigger below
/// fires because a FILL MEASUREMENT said the window is too full, which is where
/// "it did not come down" is a real measurement. `Manual` fires on a user's
/// request at any fill level, so it measures nothing. Counting it would let two
/// deliberate `/compact` calls with no tool result between them arm a brake
/// that suppresses the automatic gate on a window the user never complained
/// about — a user command silently disarming the safety net. The manual path is
/// also not gated: it summarises the whole window every time, so it cannot
/// loop on a floor it failed to move.
///
/// The gate-triggered paths (`Auto65`, `Emergency`, …) keep counting: those fire
/// at or above the threshold, which is where "it did not come down" is a real
/// measurement.
pub(crate) fn trigger_counts_toward_brakes(trigger: CompactionTrigger) -> bool {
    !matches!(
        trigger,
        CompactionTrigger::IdlePostTurn | CompactionTrigger::Manual
    )
}

/// #833: the run of non-reducing compactions at which the harness stops
/// spending summarisers.
///
/// Two, for the same reason as the loop guard: the first non-reducing
/// compaction is a judgement call on a window that may be pinned by one
/// outsized message, and the second one with no improvement in between is a
/// measurement — the scope is wrong for this session, and a third attempt with
/// the same inputs is a prediction, not an experiment. With the scope decision
/// escalating on the first non-reducer, reaching two means consolidation was
/// tried and also bought nothing.
pub(crate) const COMPACTION_NON_REDUCING_BRAKE_STREAK: u32 = 2;

/// How far the fill must come down for a compaction to count as having
/// reduced anything.
///
/// A compaction that lands a fraction of a point lower has bought no room, and
/// counting it as success is exactly how a treadmill reads as progress: the
/// measured loop landed 65% → 64% repeatedly while the floor climbed.
const MIN_REDUCTION_PCT: f64 = 1.0;

/// When the gap between the provider's anchored count and our estimate at anchor
/// exceeds this fraction of the window, the anchor is dropped before emergency
/// truncation (inflated OpenAI-compat usage receipts).
pub(crate) const INFLATED_ANCHOR_GAP_FRACTION: f64 = 0.20;

/// #833 — did this compaction buy anything?
///
/// Pure, so the boundary is testable without a service: the caller supplies
/// the two levels it already reports on the receipt.
pub(crate) fn compaction_reduced(before_pct: f64, after_pct: f64) -> bool {
    after_pct + MIN_REDUCTION_PCT <= before_pct
}

/// #996: the recent messages that are always kept verbatim after a head cut.
/// Same floor `AgentContext::hard_truncate_to` keeps (the most recent pair).
pub(crate) const MIN_TAIL_MESSAGES: usize = 2;

/// #996: the smallest head worth summarising. A continuation document costs
/// about `DEFAULT_SUMMARY_TOKENS` to re-send on every later turn, so cutting
/// less than that buys nothing a document does not spend back.
pub(crate) const COMPACTION_MIN_INPUT_TOKENS: usize = 1_000;

/// #996 — how many LEADING messages to summarise and then cut.
///
/// Pure, so the sizing is testable without a provider. It accumulates from the
/// front while the summariser input stays within `max_input_tokens` and the
/// removed span stays under `remove_tokens`. The boundary then moves forward
/// past any leading orphan `tool_result`, so the kept tail never opens with a
/// result whose `tool_use` was cut. Returns 0 when no useful head exists.
///
/// `model` is the encoding the budget is denominated in (#1063) — the same one
/// `compute_compaction_summary` trims its input with, so a planner and a trim
/// that disagreed could not both be right about the same span.
pub(crate) fn plan_head_chunk(
    messages: &[crate::brain::provider::Message],
    remove_tokens: usize,
    max_input_tokens: usize,
    model: &str,
) -> usize {
    let count = plan_head_chunk_count(messages, remove_tokens, max_input_tokens, model);
    if count == 0 || messages.len().saturating_sub(count) < MIN_TAIL_MESSAGES {
        return 0;
    }
    let chunk_tokens = head_chunk_tokens(messages, count, model);
    if chunk_tokens < COMPACTION_MIN_INPUT_TOKENS {
        return 0;
    }
    count
}

/// Tokens the head chunk of `count` messages weighs at `model` (#1063, #1269).
///
/// One arithmetic home for both sides: `plan_head_chunk` sizes the chunk with
/// it, and `compact_head_chunk` derives the request's allowance from it. Two
/// copies of this sum are how a planner and a request come to disagree about
/// the same span.
pub(crate) fn head_chunk_tokens(
    messages: &[crate::brain::provider::Message],
    count: usize,
    model: &str,
) -> usize {
    messages[..count.min(messages.len())]
        .iter()
        .map(|m| AgentContext::estimate_tokens_static_for(m, model))
        .sum()
}

fn plan_head_chunk_count(
    messages: &[crate::brain::provider::Message],
    remove_tokens: usize,
    max_input_tokens: usize,
    model: &str,
) -> usize {
    let mut count = 0;
    let mut acc = 0usize;
    for m in messages {
        let t = AgentContext::estimate_tokens_static_for(m, model);
        if acc + t > max_input_tokens || acc >= remove_tokens {
            break;
        }
        acc += t;
        count += 1;
    }
    // Do not leave the tail opening with a tool_result whose tool_use was cut.
    // Retreat the boundary rather than advance it: advancing would push the
    // summarised span past `max_input_tokens`.
    while count > 0
        && count < messages.len()
        && AgentContext::is_orphaned_tool_result_msg(&messages[count])
    {
        count -= 1;
    }
    count
}

/// Last-resort truncation to 80% of the window: the recovery that costs no
/// provider call.
///
/// Two callers share it — the exhausted-summariser safety net, and the #438 A3
/// loop guard, where compacting again would spend a call on a context that has
/// not come down. Returns whether messages were actually dropped, which is what
/// the caller's `truncated` bookkeeping and the persist-a-marker rule hang off.
///
/// The target is solved in EFFECTIVE space, not local space, because the 90%
/// floor that sends us here reads `AgentContext::effective_token_count()`
/// while `hard_truncate_to` only consumes `token_count`. Those two differ by
/// the anchor gap — `reported - estimated_at_anchor` — whenever a provider has
/// anchored the budget. Cutting the local count to 80% then leaves the
/// effective count at 80% plus that gap, and since `estimated_at_anchor` is a
/// one-shot snapshot the gap is constant across the cut: any gap wider than
/// 10% of the window re-trips the floor on the very next turn, every turn,
/// forever. So subtract the gap from the target and let the local cut run
/// deeper by exactly that much.
///
/// `saturating_sub` does double duty there: a zero gap (no anchor yet) leaves
/// the target at 80% unchanged, and a provider report LOWER than our own
/// estimate — a negative gap — clamps to zero rather than raising the target
/// above 80%.
///
/// Blind by design to the two-message floor in `AgentContext::hard_truncate_to`:
/// a window pinned by two outsized messages cannot be brought down this way, and
/// claiming otherwise would put a marker on a context that never shrank.
fn safety_truncate_to_80(context: &mut AgentContext, max_tokens: usize) -> bool {
    context.discard_inflated_provider_token_anchor(max_tokens, INFLATED_ANCHOR_GAP_FRACTION);
    // The truncation target IS the backpressure ceiling (#1045): the fill at
    // which a turn refuses to run ahead of the summariser is the fill the
    // failure net cuts back to. Both read the one threshold.
    let ceiling_pct =
        super::request_budget::thresholds_for(max_tokens as u32).backpressure_ceiling_pct;
    let effective_target = (max_tokens as f64 * ceiling_pct / 100.0) as usize;
    let effective_tokens = context.effective_token_count();
    if effective_tokens <= effective_target {
        return false;
    }
    // How far the provider's view runs ahead of the local count. Constant for
    // this call: `estimated_at_anchor` does not move as we drop messages.
    let anchor_gap = effective_tokens.saturating_sub(context.token_count);
    let target = effective_target.saturating_sub(anchor_gap);
    let before_len = context.messages.len();
    context.hard_truncate_to(target);
    context.trim_to_fit(0);
    context.messages.len() < before_len
}

/// #805: describe what a Tier 2 truncation attempt actually did.
///
/// Split out of `enforce_context_budget` so both shapes can be pinned by a
/// test. The pair of lines this replaces announced the attempt and then printed
/// the **pre-cut** percentage under the words "Hard truncation complete", so a
/// successful cut read as a failure (`158718 tokens (91%)` immediately after
/// cutting to 80%) and a no-op was indistinguishable from a cut. On a live
/// session that cost a day of diagnosis: 347 WARNs, 118 of which dropped
/// literally nothing.
///
/// `cut` is false whenever no message was dropped, and the message then makes
/// no claim that anything was truncated. A window pinned by a couple of outsized
/// messages cannot be brought down this way, and announcing a truncation that
/// did not happen is worse than announcing nothing.
///
/// Returns `(cut, message)`.
fn describe_truncation(
    before_messages: usize,
    before_tokens: usize,
    before_pct: f64,
    context: &AgentContext,
    max_tokens: usize,
) -> (bool, String) {
    let after_messages = context.messages.len();
    let after_tokens = context.token_count;
    let after_pct = if max_tokens > 0 {
        context.effective_token_count() as f64 / max_tokens as f64 * 100.0
    } else {
        100.0
    };
    let cut = after_messages < before_messages;
    let message = if cut {
        format!(
            "Hard truncation cut {before_messages} -> {after_messages} messages, \
             {before_tokens} -> {after_tokens} tokens ({before_pct:.0}% -> {after_pct:.0}% of window)"
        )
    } else {
        format!(
            "Hard truncation freed nothing: still {after_messages} messages, \
             {after_tokens} tokens ({after_pct:.0}% of window) — the 80% target is \
             unreachable from here, the window is pinned by messages this path cannot drop"
        )
    };
    (cut, message)
}

/// Whether this visit has to stop and wait for an in-flight summariser.
///
/// Waiting, never cancelling. Two reasons to stop running ahead of it:
/// a reply is about to be composed and must not be composed against a context
/// one swap away from replacement, or the context has climbed past the point
/// where the next provider call comfortably fits.
pub(crate) fn must_wait_for_compaction(phase: BudgetPhase, usage_pct: f64) -> bool {
    phase == BudgetPhase::TurnStart || usage_pct >= BACKPRESSURE_CEILING_PCT
}

impl AgentService {
    /// The static request overhead the budget gates add while un-anchored
    /// (#1030): the tool schemas actually sent. The system brain is NOT in this
    /// term — `token_count` already carries it, so adding it here charged the
    /// brain twice and overstated the gate by its own count (#1253). Zero once
    /// `provider_token_anchor` is set (the provider's count includes the
    /// schemas).
    pub(crate) fn static_overhead_for_session(
        &self,
        session_id: Uuid,
        context: &AgentContext,
    ) -> usize {
        if context.provider_token_anchor.is_none() {
            self.tool_schema_tokens_for_session(session_id) as usize
        } else {
            0
        }
    }

    /// Window fill as a percentage, from the ONE numerator every budget gate
    /// reads (#1030): [`AgentContext::budget_usage_pct`] over the same static
    /// overhead the apply side uses. The idle-spawn gate and the apply gate
    /// must both read this, or one can admit what the other declines within a
    /// turn — the divergence the un-anchored window used to open.
    pub(crate) fn budget_usage_pct(&self, session_id: Uuid, context: &AgentContext) -> f64 {
        context.budget_usage_pct(self.static_overhead_for_session(session_id, context))
    }

    /// Enforce context budget with non-blocking compaction.
    ///
    /// Tier 1 — soft trigger at 65%: either hands the summariser to a
    /// background task (when backgrounding is on) or blocks the turn on the
    /// head-chunk loop below. Subsequent visits check whether a spawned task
    /// has finished and atomically swap the summary in when it has.
    ///
    /// Summarise first, cut second (#996). The oldest messages that fit the
    /// summariser's input budget are summarised, and exactly those messages
    /// then leave the window; the recent tail is kept verbatim. Truncation is
    /// no longer the entry condition — it is the FAILURE-ONLY safety net that
    /// runs after the summariser has failed, so no message is ever dropped
    /// before something has been written about it.
    ///
    /// NOTE: 65% (~130k of 200k) is chosen because MiniMax (and likely other
    /// providers) start returning `400 Prompt exceeds max length` well below
    /// the documented limit, around 75-80% in practice. 65% gives enough
    /// headroom to summarise without bumping into the actual ceiling.
    ///
    /// Returns `Some(outcome)` on any visit that changed the context, and the
    /// caller MUST persist `outcome.marker(..)`. That includes the truncation
    /// path: a context that shrank without a marker cannot be reloaded.
    pub(crate) async fn enforce_context_budget(
        &self,
        session_id: Uuid,
        context: &mut AgentContext,
        model_name: &str,
        cancel_token: Option<&tokio_util::sync::CancellationToken>,
        progress_callback: &Option<ProgressCallback>,
        phase: BudgetPhase,
    ) -> Option<CompactionOutcome> {
        // Set by every branch that drops messages. Read at each of the three
        // exits: dropping messages without telling the DB is what turns a
        // recoverable overflow into a restart loop.
        let mut truncated = false;
        // Order, and why (#996):
        //
        //   Tier 1 (65% soft trigger): the head-chunk summarise-then-cut loop.
        //     Each pass summarises the oldest messages that fit the
        //     summariser's input budget and cuts exactly those; up to
        //     `MAX_HEAD_CUTS` passes, because the first cut is capped by that
        //     input budget and cannot reach a tail that is itself huge. A
        //     successful cut shrinks the window, so the loop converges.
        //
        //   Safety net: only after every summariser attempt has failed. Then,
        //     and only then, hard-truncate to 80% and persist the `Truncated`
        //     marker, which tells the model a drop happened.
        //
        // The old order truncated at 90% BEFORE any summariser ran, which is
        // the defect this reverses: the dropped messages were never summarised,
        // and the summariser was left describing a window that no longer
        // contained them (2026-11-24T18:57Z: a 2,979-character "Obligation
        // status: UNKNOWN" stub from an empty input, persisted as the summary).
        //
        // No async spawn/swap, no cancel-pending-on-90%, no per-call hard-
        // truncate fallback in the error arm — those were the additions that
        // produced the cascade-and-loop behaviour.
        let effective_max = context.max_tokens;
        let static_overhead = self.static_overhead_for_session(session_id, context);
        let budget_fill = |ctx: &AgentContext| ctx.budget_token_count(static_overhead);
        // The provider's own count when we have one. Measuring against the
        // local estimate is what let a request sail past a 1M limit while
        // being reported as 66% full.
        let effective_tokens = budget_fill(context);
        // The ONE numerator (#1030): the idle-spawn gate is handed this same
        // helper's value at turn settle, so spawn and apply cannot disagree.
        let usage_pct = context.budget_usage_pct(static_overhead);

        // The threshold set this window is budgeted against (#1045). Read
        // here once and reported, so the numbers a compaction is judged by are
        // visible in a trace instead of having to be inferred from the gates
        // that happen to fire.
        let thresholds = super::request_budget::thresholds_for(effective_max as u32);
        tracing::trace!(
            "Context budget: {} tokens / {} max = {:.1}% (static_overhead={}, \
             thresholds: compact>={:.0}% wait>={:.0}% pre-truncate={:.0}%)",
            effective_tokens,
            effective_max,
            usage_pct,
            static_overhead,
            thresholds.compaction_target_pct,
            thresholds.backpressure_ceiling_pct,
            thresholds.pre_truncate_pct,
        );

        // ── An in-flight summariser gets first refusal ──
        // Ahead of the 65% gate: a summary that finished on a previous visit
        // is free to apply, and a turn about to answer must not answer from a
        // context queued for replacement.
        let pending_state = self
            .resolve_pending_compaction(session_id, context, phase, usage_pct, progress_callback)
            .await;
        if let PendingState::Applied(outcome) = pending_state {
            return Some(outcome);
        }

        // ── Tier 1: soft trigger at 65% - LLM compaction ──
        let mut usage_pct = context.budget_usage_pct(static_overhead);
        let crossed_soft_trigger = usage_pct > super::nudge::PRESSURE_WARN_CEILING;
        if usage_pct >= 90.0 {
            // NOT a cut, and not a threshold anyone tuned: at 90 % the only
            // thing that happens is a self-heal. An anchor reported far above
            // our own estimate usually means a bad usage receipt that
            // double-counts cache creation, so it is discarded and the fill is
            // re-read on the local estimate. If the fill is still past the soft
            // trigger the code falls straight through to compaction below.
            // `ONTOLOGY.md` §The three budget thresholds carries the real set
            // (65 / 80 / 85); 90 is not among them.
            context.discard_inflated_provider_token_anchor(
                effective_max,
                INFLATED_ANCHOR_GAP_FRACTION,
            );
            usage_pct = context.budget_usage_pct(static_overhead);
        }
        if !crossed_soft_trigger {
            // Below the compaction trigger. Try to emit the pre-compaction
            // pressure warning if usage is in the 55-64% band (#909), and
            // re-arm the throttle when usage has dropped below the floor.
            self.maybe_emit_pressure_warning(session_id, context, usage_pct);
            // #833: the gate is not firing, so whatever non-reducing run this
            // session had is over — the window came down by some other means
            // (truncation, a smaller turn, a fresh context). Reset HERE rather
            // than on the next successful compaction, which by definition only
            // happens once the problem is back and would leave a stale streak
            // to brake on.
            self.reset_compaction_non_reducing(session_id);
            // #1255: and the floor-refusal episode too. A window that has come
            // back under the gate is no longer described by the arithmetic this
            // session was last told about, so the next climb gets its own
            // announcement instead of inheriting a stale "already announced".
            self.reset_floor_refusal_announced(session_id);
            // The failure-only safety net may have dropped messages to get us
            // here. The marker still has to land even though no summariser ran.
            return truncated.then_some(CompactionOutcome::Truncated);
        }

        // #438 A3 — the loop guard, and it sits HERE on purpose: after the
        // in-flight summariser had its first refusal, after the 65% gate, and
        // before the first compaction attempt. What it suppresses is the
        // provider call that cannot help; the free truncation inside the guard
        // still runs, so the recoveries that cost nothing are untouched. See
        // `compaction_loop_guard` for why a run this long cannot be fixed by
        // compacting again.
        let loop_guard_streak = self.compaction_state(session_id).compaction_streak;
        if compaction_loop_guard(loop_guard_streak) {
            tracing::warn!(
                "Compaction loop guard (#438): {} consecutive compactions with no completed \
                 tool call — suppressing compaction at {:.0}% rather than spending another \
                 summariser on a context that has not come down",
                loop_guard_streak,
                usage_pct,
            );
            // The floor may still be movable without a summary. When it is not
            // (two outsized messages pin the window), the marker the caller
            // persists is the whole break — deliberate, because a brake the
            // model cannot see is the silence #226 was about.
            //
            // #996: do NOT "fix" this call site by moving it after a
            // summariser. It fires only when compaction is already known to be
            // unable to help (`compaction_loop_guard`), it persists
            // `CompactionOutcome::LoopGuard` rather than pretending a summary
            // happened, and summarising here is the provider call the guard
            // exists to suppress. The defect #996 names was the truncate-first
            // 90% floor, not this brake.
            if safety_truncate_to_80(context, effective_max) {
                tracing::warn!(
                    "Compaction loop guard (#438): context still over 80% — safety-truncated \
                     without a summary"
                );
            }
            emit_compaction_event(
                CompactionEventStage::Suppress,
                session_id,
                &CompactionEventFields {
                    trigger: Some(CompactionTrigger::LoopGuard),
                    path: Some(CompactionPath::Sync),
                    phase: Some(phase),
                    outcome: Some(CompactionOutcomeKind::LoopGuard),
                    usage_pct_before: Some(usage_pct),
                    ..Default::default()
                },
            );
            return Some(CompactionOutcome::LoopGuard);
        }

        // #833 — the non-reducing brake, immediately after the loop guard and
        // before any summariser is spawned.
        //
        // This is the same disease as the #438 loop with a different pulse: the
        // lane IS working, so `compaction_streak` above never accumulates and
        // the guard never fires (once in 396 compactions). What accumulates
        // instead is a run of compactions that each left the fill at least as
        // high as they found it. Measured Nov 13–15: 252 of 257 consecutive
        // delta compactions raised the fill, median +1,850 tokens, and one
        // session needed 20 of them to reach the consolidation that finally
        // reset it to 17%.
        //
        // One non-reducer escalates the scope instead of braking (see
        // `compaction_scope_with`); two means consolidation was tried and also
        // bought nothing, so a third attempt would be a prediction.
        let non_reducing_streak = self.compaction_state(session_id).non_reducing_streak;
        if non_reducing_streak >= COMPACTION_NON_REDUCING_BRAKE_STREAK {
            tracing::warn!(
                "Compaction non-reducing brake (#833): {} consecutive compactions left the \
                 context at least as full as they found it — suppressing compaction at {:.0}% \
                 rather than adding another document to a window that is growing by them",
                non_reducing_streak,
                usage_pct,
            );
            // The floor may still be movable without a summary, exactly as in
            // the loop guard above.
            if safety_truncate_to_80(context, effective_max) {
                tracing::warn!(
                    "Compaction non-reducing brake (#833): context still over 80% — \
                     safety-truncated without a summary"
                );
            }
            emit_compaction_event(
                CompactionEventStage::Suppress,
                session_id,
                &CompactionEventFields {
                    trigger: Some(CompactionTrigger::NonReducing),
                    path: Some(CompactionPath::Sync),
                    phase: Some(phase),
                    outcome: Some(CompactionOutcomeKind::NonReducingBrake),
                    usage_pct_before: Some(usage_pct),
                    ..Default::default()
                },
            );
            return Some(CompactionOutcome::NonReducingBrake);
        }

        // ── Announce only on a visit that actually summarises (#1686, #1023) ──
        //
        // Both halves of the announcement used to sit ABOVE this guard: a
        // pre-guard WARN reading "triggering LLM compaction" and the
        // `gate_fire` record. Every tool iteration that re-entered the gate
        // while a background summariser was in flight therefore announced a
        // compaction it was not going to start — session `a58b8714` paid 128 of
        // them for one summariser. #1686 moved the `gate_warn_message` emit
        // below the guard but left the pre-guard WARN and the structured event
        // behind, so the duplicate survived in the log and the event stream.
        //
        // The owner's rule for this band (#1023): a session sitting above 65%
        // while a compaction is already under way is FINE for a while. It is
        // not an emergency, so it gets no announcement, no second summariser
        // and no brake — the visit simply carries on. The only remaining
        // blocking conditions are a turn about to answer (`TurnStart`, where a
        // reply must not be composed against a context one swap from
        // replacement) and the 80% back-pressure ceiling, both decided by
        // `must_wait_for_compaction`.
        if !gate_announces_compaction(&pending_state) {
            // Work is already under way against this exact conversation, or a
            // summary already landed. A second summariser would burn a provider
            // call describing a context the first one is about to replace.
            return truncated.then_some(CompactionOutcome::Truncated);
        }

        // #1255 — the TRUE FLOOR, and the refusal it earns.
        //
        // Every branch above measures the window; none asks whether the window
        // CAN come down. `compaction_scope_with` compares `segments + expected`
        // — the floor of the MESSAGES, from zero — against a 50% headroom
        // target, so session `40427d4f` printed "floor after delta 5825 (target
        // 100000)" and spawned six passes on a request whose real floor was
        // 94.84%. Three of those six passes INCREASED the fill; the six netted
        // +401 tokens. A pass that cannot reach the gate is a provider call
        // spent to relearn arithmetic the harness already has.
        //
        // Placed HERE, below the in-flight guard and above the GateFire record:
        // below the guard so a visit that re-enters the gate while a summariser
        // runs does not announce a refusal it is not making, and above the
        // record so a refusal emits its OWN event instead of a gate-fire that
        // then produces nothing.
        //
        // The 90%+ safety net is untouched: `safety_truncate_to_80` still runs
        // below when every summariser attempt has failed, and the emergency
        // path never reaches this function. A session whose floor is above the
        // gate can still be cut; what it can no longer do is pretend that
        // summarising will cut it.
        let floor = context.true_floor(
            self.compaction_state(session_id).expected_summary_tokens(),
            static_overhead,
        );
        if floor.above_gate(super::request_budget::COMPACTION_TARGET_PCT) {
            let (largest_term, largest_tokens) = floor.largest_term();
            // The floor may still be movable without a summary — a window
            // pinned by a few outsized messages is exactly the shape this
            // refusal describes, and `safety_truncate_to_80` is the free
            // recovery that costs no provider call. It runs on EVERY visit, not
            // just the announcing one: the fill keeps growing between tool
            // iterations, so a cut that could not reach 80% a moment ago may
            // reach it now.
            if safety_truncate_to_80(context, effective_max) {
                truncated = true;
                tracing::warn!(
                    "Compaction refused (#1255): context still over the 80% ceiling — \
                     safety-truncated without a summary"
                );
            }
            // Announced ONCE per episode (#1255). The gate is re-entered on
            // every tool iteration and the floor does not move between them, so
            // a refusal that returned an outcome each time would persist a
            // `SUSPENDED` marker row PLUS its continuation prompt per iteration
            // — twelve rows for the six-pass replay, and every one of them
            // costs window tokens, so the refusal would grow the fill it is
            // reporting on. Later visits still run the free truncation above
            // and still return a marker if it cut something; they just do not
            // re-announce arithmetic that has not changed.
            if self.compaction_state(session_id).floor_refusal_announced {
                return truncated.then_some(CompactionOutcome::Truncated);
            }
            tracing::warn!(
                "Compaction refused (#1255): the request's floor is {:.1}% ({} tok) — above the \
                 {:.0}% gate — so no summariser pass can bring this window down. Terms: \
                 skill/brain {} tok, document {} tok, static overhead {} tok (largest: {} {} tok)",
                floor.floor_pct,
                floor.floor_tokens,
                super::request_budget::COMPACTION_TARGET_PCT,
                floor.skill_or_brain_tokens,
                floor.document_tokens,
                floor.static_overhead_tokens,
                largest_term,
                largest_tokens,
            );
            emit_compaction_event(
                CompactionEventStage::Suppress,
                session_id,
                &CompactionEventFields {
                    trigger: Some(CompactionTrigger::FloorAboveGate),
                    path: Some(if self.background_compaction {
                        CompactionPath::Background
                    } else {
                        CompactionPath::Sync
                    }),
                    phase: Some(phase),
                    outcome: Some(CompactionOutcomeKind::FloorAboveGate),
                    usage_pct_before: Some(usage_pct),
                    budget_tokens_before: Some(context.budget_token_count(static_overhead)),
                    raw_tokens_before: Some(context.token_count),
                    anchor_in_force: Some(context.provider_token_anchor.is_some()),
                    static_overhead: Some(static_overhead),
                    messages_before: Some(context.messages.len()),
                    model: Some(model_name.to_string()),
                    ..Default::default()
                },
            );
            if let Some(cb) = progress_callback {
                cb(
                    session_id,
                    ProgressEvent::CompactionFloor {
                        floor_pct: floor.floor_pct,
                        floor_tokens: floor.floor_tokens,
                        largest_term: largest_term.to_string(),
                        largest_tokens,
                        gate_pct: super::request_budget::COMPACTION_TARGET_PCT,
                    },
                );
            }
            self.note_floor_refusal_announced(session_id);
            return Some(CompactionOutcome::FloorAboveGate(floor));
        }
        // The floor is below the gate, so whatever refusal episode this session
        // was in is over: the arithmetic that justified it no longer holds, and
        // the next time it does the refusal must be announced again rather than
        // swallowed by a stale flag (#1255).
        self.reset_floor_refusal_announced(session_id);

        tracing::warn!("{}", gate_warn_message(usage_pct));
        emit_compaction_event(
            CompactionEventStage::GateFire,
            session_id,
            &CompactionEventFields {
                trigger: Some(CompactionTrigger::Auto65),
                path: Some(if self.background_compaction {
                    CompactionPath::Background
                } else {
                    CompactionPath::Sync
                }),
                phase: Some(phase),
                usage_pct_before: Some(usage_pct),
                budget_tokens_before: Some(context.budget_token_count(static_overhead)),
                raw_tokens_before: Some(context.token_count),
                anchor_in_force: Some(context.provider_token_anchor.is_some()),
                static_overhead: Some(static_overhead),
                messages_before: Some(context.messages.len()),
                model: Some(model_name.to_string()),
                ..Default::default()
            },
        );
        self.record_provider_feedback(
            session_id,
            "context_compaction",
            model_name,
            Some(&format!("proactive_65pct tokens={}", context.token_count)),
        );

        match pending_state {
            // Nothing in flight and backgrounding is on: start the summariser
            // and let the turn carry on. This is the whole point — the user
            // sees the receipt afterwards instead of a minute of nothing.
            PendingState::Empty if self.background_compaction => {
                self.spawn_background_compaction(
                    session_id,
                    context,
                    model_name,
                    usage_pct,
                    phase,
                    progress_callback,
                )
                .await;
                return truncated.then_some(CompactionOutcome::Truncated);
            }
            // Backgrounding off, or the background attempt already failed:
            // block the turn, exactly as every compaction did before.
            PendingState::Empty | PendingState::Failed => {}
            PendingState::StillRunning | PendingState::Applied(_) => {
                unreachable!("gate_announces_compaction returns false for both")
            }
        }

        // Signal channels that the next 10-60s will produce zero
        // streaming chunks so their typing-indicator pingers can keep
        // firing. Carries the fill level so channels can render a visible
        // "compacting" line (#29); the percentage is a LEVEL, not progress.
        // The Instant anchors the elapsed duration reported on the
        // CompactionSummary emit below.
        let compact_started = std::time::Instant::now();
        let before_pct = usage_pct;
        // Absolute context size the summariser was invoked on (#135) —
        // the "from" half of the receipt, same boundary as `before_pct`.
        let before_tokens = context.token_count;
        // #1037: `before_pct` is a BUDGET percentage, so the token field beside
        // it must be the budget numerator it was computed from, not the raw
        // estimate. Captured here, pre-compaction, for the same reason
        // `before_tokens` is.
        let before_budget_tokens = context.budget_token_count(static_overhead);
        // E2 (#29): the ETA hint rides the event — the duration this
        // session's LAST successful compaction actually took. `None` on the
        // first compaction: no history, no prediction (a static guess is
        // never right — owner 2026-08-29).
        let predicted = self
            .last_compaction_elapsed
            .read()
            .ok()
            .and_then(|map| map.get(&session_id).copied());
        if let Some(cb) = progress_callback {
            cb(
                session_id,
                ProgressEvent::Compacting {
                    usage_pct,
                    predicted,
                },
            );
        }

        // #996: summarise the OLDEST messages that fit, then cut exactly those.
        //
        // Up to `MAX_HEAD_CUTS` passes, because the first cut is capped by the
        // summariser's input budget and cannot reach a tail that is itself
        // huge: one pass may land a document and still leave the window over
        // target. Each successful cut shrinks the window, so the loop
        // converges. Each pass gets up to `HEAD_CUT_ATTEMPTS` attempts because
        // a transient provider error (network blip, tokenizer-edge 400)
        // usually self-resolves on retry — a planner refusal does not, it is
        // `AgentError::Internal`, and it is not retried.
        const MAX_HEAD_CUTS: usize = 3;
        const HEAD_CUT_ATTEMPTS: usize = 2;
        let target_tokens = effective_max * 65 / 100;
        let mut summary_result: Option<super::context::AppliedCompaction> = None;
        // #1261: total tokens the summariser was handed across every cut that
        // landed. The last `AppliedCompaction` wins the document/marker, but a
        // multi-cut visit spent each chunk's input, so the receipt's `in`
        // figure is the sum rather than the final chunk alone.
        let mut total_input_tokens = 0usize;
        for cut in 1..=MAX_HEAD_CUTS {
            let mut cut_landed = false;
            for attempt in 1..=HEAD_CUT_ATTEMPTS {
                match self
                    .compact_head_chunk(
                        session_id,
                        context,
                        model_name,
                        cancel_token,
                        CompactionNotifier::auto_from(session_id, progress_callback.as_ref()),
                    )
                    .await
                {
                    Ok((summary, applied_marker, chunk_input_tokens)) => {
                        total_input_tokens += chunk_input_tokens;
                        summary_result = Some(super::context::AppliedCompaction {
                            summary,
                            applied_marker,
                            truncated: false,
                            input_tokens: total_input_tokens,
                        });
                        cut_landed = true;
                        break;
                    }
                    Err(AgentError::Internal(reason)) => {
                        // Not retryable: the planner refused, or the document
                        // came back CUT (#994). Another attempt would send the
                        // same request to the same summariser.
                        tracing::warn!(
                            "Head cut refused (cut {cut}/{MAX_HEAD_CUTS}, attempt {attempt}): \
                             {reason}"
                        );
                        break;
                    }
                    Err(e) => {
                        tracing::error!(
                            "Head-chunk summariser failed (cut {cut}/{MAX_HEAD_CUTS}, attempt \
                             {attempt}/{HEAD_CUT_ATTEMPTS}): {e}"
                        );
                    }
                }
            }
            // A pass that landed nothing has not moved the window; another
            // pass would re-send the same chunk. Fall through to the safety net.
            if !cut_landed {
                break;
            }
            if context.effective_token_count() <= target_tokens {
                break;
            }
            tracing::warn!(
                "Still at {} tokens after head cut {} (target {}), cutting again",
                context.effective_token_count(),
                cut,
                target_tokens,
            );
        }

        // Failure-only safety net (#996). This is now the ONLY truncation that
        // runs before the 65% gate, and it runs strictly AFTER summarisation
        // has failed: dropping messages without telling the model is what the
        // reorder exists to avoid, so it is the last resort, not the entry
        // condition.
        if summary_result.is_none() {
            let ceiling_pct = super::request_budget::thresholds_for(effective_max as u32)
                .backpressure_ceiling_pct;
            let safety_target = (effective_max as f64 * ceiling_pct / 100.0) as usize;
            if context.effective_token_count() > safety_target {
                let before_messages = context.messages.len();
                let before_tokens = context.token_count;
                let dropped = safety_truncate_to_80(context, effective_max);
                truncated |= dropped;
                let (cut, report) = describe_truncation(
                    before_messages,
                    before_tokens,
                    usage_pct,
                    context,
                    effective_max,
                );
                // One source of truth: the report derives `cut` from the
                // message count it can see, the cut reports what it dropped.
                debug_assert_eq!(cut, dropped, "truncation report disagrees with the cut");
                if cut {
                    tracing::warn!("Compaction exhausted — {}", report);
                } else {
                    tracing::warn!(
                        "Compaction exhausted, context still over 80% and pinned — {}",
                        report
                    );
                }
            } else {
                tracing::warn!(
                    "Compaction exhausted, but context is at {} tokens (<=80%) — proceeding \
                     with turn uncompacted",
                    context.token_count,
                );
            }
        }

        // Success: surface the outcome to channels (first-ever user-visible
        // compaction receipt, #29) and clear the #909 pressure throttle so
        // the settled ctx footer never wears the ❕ until usage climbs the
        // 55% floor again.
        if let Some(ref applied) = summary_result {
            self.note_compaction_success(
                session_id,
                context,
                applied,
                // #996: the synchronous path summarises the LEADING chunk of
                // this window, NOT the whole window. #1261: the summariser's
                // input is the chunk `compact_head_chunk` actually sent
                // (`applied.input_tokens`, summed over cuts); reporting
                // `before_tokens` here inflated the card's payoff ratio by the
                // kept tail. The ledger still records the window as the
                // before-state; the scope stays `FullWindow` because the marker
                // this path welds is a restart boundary.
                CompactionScope::FullWindow,
                before_pct,
                before_budget_tokens,
                before_tokens,
                applied.input_tokens,
                compact_started.elapsed(),
                progress_callback,
                CompactionPath::Sync,
                CompactionTrigger::Auto65,
                context.frozen_segment_count(),
            );
        }

        // Emit the token count the NEXT request will start with.
        if let Some(cb) = progress_callback {
            if let Some(ref applied) = summary_result {
                let model = self.provider_model_for_session(session_id);
                let marker_tokens =
                    AgentContext::estimate_tokens_for(&applied.applied_marker, &model) + 100;
                let brain_tokens = self
                    .default_system_brain
                    .as_deref()
                    .map(|brain| AgentContext::estimate_tokens_for(brain, &model))
                    .unwrap_or(0);
                cb(
                    session_id,
                    ProgressEvent::TokenCount(marker_tokens + brain_tokens),
                );
            } else {
                cb(session_id, ProgressEvent::TokenCount(context.token_count));
            }
        }

        match summary_result {
            // #994: the outcome variant is decided by what was APPLIED — a cut
            // document yields `TruncatedSummary`, never `Summarised`, so no
            // downstream surface can mistake the notice for a summary.
            Some(ref applied) => Some(applied.outcome()),
            None if truncated => Some(CompactionOutcome::Truncated),
            None => None,
        }
    }

    /// Provider / CLI "context too large" recovery (#996, #1008): head-cut
    /// summarisation before any blind pre-truncation.
    pub(super) async fn try_emergency_head_cuts(
        &self,
        session_id: Uuid,
        context: &mut AgentContext,
        model_name: &str,
        cancel_token: Option<&tokio_util::sync::CancellationToken>,
        progress_callback: &Option<ProgressCallback>,
    ) -> Option<super::context::AppliedCompaction> {
        const MAX_HEAD_CUTS: usize = 3;
        const HEAD_CUT_ATTEMPTS: usize = 2;
        let target_tokens = context.max_tokens * 65 / 100;
        let mut summary_result = None;
        // #1261: sum the input across cuts, same as `enforce_context_budget`.
        let mut total_input_tokens = 0usize;

        for cut in 1..=MAX_HEAD_CUTS {
            let mut cut_landed = false;
            for attempt in 1..=HEAD_CUT_ATTEMPTS {
                match self
                    .compact_head_chunk(
                        session_id,
                        context,
                        model_name,
                        cancel_token,
                        CompactionNotifier::auto_from(session_id, progress_callback.as_ref()),
                    )
                    .await
                {
                    Ok((summary, applied_marker, chunk_input_tokens)) => {
                        total_input_tokens += chunk_input_tokens;
                        summary_result = Some(super::context::AppliedCompaction {
                            summary,
                            applied_marker,
                            truncated: false,
                            input_tokens: total_input_tokens,
                        });
                        cut_landed = true;
                        break;
                    }
                    Err(AgentError::Internal(reason)) => {
                        tracing::warn!(
                            "Emergency head cut refused (cut {cut}/{MAX_HEAD_CUTS}, attempt \
                             {attempt}): {reason}"
                        );
                        break;
                    }
                    Err(e) => {
                        tracing::error!(
                            "Emergency head-chunk summariser failed (cut {cut}/{MAX_HEAD_CUTS}, \
                             attempt {attempt}/{HEAD_CUT_ATTEMPTS}): {e}"
                        );
                    }
                }
            }
            if !cut_landed {
                break;
            }
            if context.effective_token_count() <= target_tokens {
                break;
            }
        }
        summary_result
    }

    /// Last-resort cut after emergency summarisation failed (#1008).
    pub(super) fn apply_emergency_safety_truncate(
        context: &mut AgentContext,
        max_tokens: usize,
    ) -> bool {
        safety_truncate_to_80(context, max_tokens)
    }

    /// The two fill levels the waiting path reports (#1686).
    ///
    /// A background summariser is announced while the live context is still
    /// drifting down from Tier-2 trimming, so the live percentage and the
    /// percentage the gate requested are two different measurements of one
    /// event. Session `bee04b00` rendered a progress line reading 54% beside a
    /// receipt reading 66% -> 17%, and `cb1c7a07` rendered 21% beside 66% ->
    /// 16%: in both cases the progress figure sits under the 65% gate, so the
    /// line announced a compaction at a level that cannot have requested one.
    ///
    /// The progress line therefore always carries the requested level, which is
    /// the same `snapshot_usage_pct` the summary already reports as its
    /// "before". The live level stays in the log, where showing how far the
    /// context moved while the summariser ran is the whole point.
    pub(crate) fn waiting_report_levels(requested: f64, live: f64) -> (f64, f64) {
        (requested, live)
    }

    /// Bookkeeping every successful compaction owes, whichever path produced
    /// it: clear the #909 pressure throttle so the ctx footer drops its
    /// marker, remember how long this took so the next compaction can quote a
    /// real ETA instead of a guess, and hand channels the receipt (#29).
    /// 8 args: the receipt itself carries 6 fields — allow rather than
    /// bundle into a struct the single caller would immediately unpack
    /// (same shape as the #134 continuation helper).
    ///
    /// `pub(crate)`: the receipt has TWO callers since #1210 — the budget path
    /// here in `compaction`, and the synchronous `compact_context` in the
    /// sibling `context` module. Both must reach the ONE emitter, which is the
    /// whole point of the issue: a second emitter is how `/compact` came to be
    /// silent in the first place.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn note_compaction_success(
        &self,
        session_id: Uuid,
        context: &AgentContext,
        applied: &super::context::AppliedCompaction,
        scope: CompactionScope,
        before_pct: f64,
        before_budget_tokens: usize,
        before_raw_tokens: usize,
        input_tokens: usize,
        elapsed: std::time::Duration,
        progress_callback: &Option<ProgressCallback>,
        path: CompactionPath,
        trigger: CompactionTrigger,
        segments_before: usize,
    ) {
        if let Ok(mut map) = self.session_pressure_warned.write() {
            map.insert(session_id, false);
        }
        if let Ok(mut map) = self.last_compaction_elapsed.write() {
            map.insert(session_id, elapsed);
        }
        // #1255: a real pass just landed, so the arithmetic a floor refusal was
        // quoting no longer describes this window — the episode is over and the
        // next one gets its own announcement rather than being swallowed by a
        // flag left over from before the window moved.
        self.reset_floor_refusal_announced(session_id);
        // #438 S1: a compaction just completed — raise this session's streak.
        // The streak is cleared by the next committed tool result, so a value
        // that keeps climbing means the compaction produced no work (the #226
        // loop).
        //
        // #1031/#1210: `IdlePostTurn` and `Manual` are EXCLUDED — see
        // `trigger_counts_toward_brakes` for why neither can be part of the
        // loop this brake targets.
        let counts = trigger_counts_toward_brakes(trigger);
        if counts {
            self.note_compaction_streak(session_id);
        }
        // #833: what this compaction cost and whether it bought anything. The
        // document size becomes the prior for the next scope decision, and a
        // compaction that did not lower the fill escalates that decision
        // instead of being retried with the same inputs.
        //
        // Measured on the DECORATED summary — the string that was actually
        // welded into the window — so the prior describes the bytes the window
        // pays for, not the model's raw output.
        let after_pct = context.context_usage_pct();
        // #1255: the brake must compare like with like.
        //
        // `before_pct` is handed in by every caller as a BUDGET percentage
        // (`budget_usage_pct`, #1030) — the number the gate itself measured —
        // while the `after_pct` above is the ANCHORED basis
        // (`context_usage_pct()`), which DROPS `static_overhead` on an
        // un-anchored session. Comparing them makes a compaction that freed
        // nothing read as a reclaim of exactly `static_overhead / window`
        // points: on the measured 200K session with 34,815 tokens of overhead
        // that is 17.4 points of phantom saving, so the non-reducing brake
        // could never arm on the very sessions it exists to stop (#1255's
        // six-pass replay is that shape — three passes RAISED the fill and the
        // streak still reset).
        //
        // So `compaction_reduced` now reads the budget pair, and `after_pct`
        // keeps its anchored basis for the card (which renders
        // `after_budget_pct` anyway, #1208) and the record (#1037).
        // #1037: two "after" quantities, each named for what it is.
        //
        // The local `after_pct` keeps the ANCHORED basis (`context_usage_pct()`)
        // for the card and the record — #1208 makes the card render
        // `after_budget_pct` instead, and the event carries both. The record
        // gets its own percentage on the budget basis, so the log line is
        // internally coherent: both percentages reconcile against the
        // `budget_tokens_*` beside them, and `provider_token_anchor` says which
        // regime produced that basis (true = the provider's own count, false =
        // `raw_tokens_*` + `static_overhead`).
        //
        // #1255 is the one place the brake reads the budget basis instead:
        // `compaction_reduced` compares the budget BEFORE against the budget
        // AFTER, because the before figure every caller passes is already a
        // budget percentage (#1037's own rule for the record, applied to the
        // decision).
        //
        // Measured with the overhead in force NOW, not the before one: applying
        // a compaction clears any provider anchor, so a session that was
        // anchored at the gate is un-anchored by the time these run and its
        // message estimate genuinely owes the static top-up.
        let after_static_overhead = self.static_overhead_for_session(session_id, context);
        let after_budget_tokens = context.budget_token_count(after_static_overhead);
        let after_budget_pct = context.budget_usage_pct(after_static_overhead);
        let after_anchored = context.provider_token_anchor.is_some();
        // #994: a cut document leaves no summary to measure, so the notice the
        // apply welded in IS what the window pays for — measuring the empty
        // document would tell the next scope decision that compaction is free.
        let measured = if applied.truncated {
            applied.applied_marker.as_str()
        } else {
            applied.summary.as_str()
        };
        let model = self.provider_model_for_session(session_id);
        self.note_compaction_reduction(
            session_id,
            AgentContext::estimate_tokens_for(measured, &model),
            // #1255: one basis for both halves of the comparison — see the
            // `after_pct` comment above. `after_budget_pct` is the same
            // quantity `before_pct` is.
            compaction_reduced(before_pct, after_budget_pct),
            !applied.truncated,
            // #1210: the #833 streak is a brake on the AUTOMATIC path, so only
            // a trigger that fired on a fill measurement may arm it — the same
            // predicate the #438 streak above uses. A `/compact` on a window
            // the user compacted for their own reasons can easily be
            // non-reducing (a small context plus the marker is a net gain), and
            // two of those would suppress the automatic gate on a session that
            // never had a fill problem. The document-size prior and the
            // recent-summary history are still recorded either way: those
            // describe the compaction, they do not brake anything.
            counts,
        );
        // #929: which prompt text produced this summary. The marker row cannot
        // carry it — the persisted row IS the live context (#1928), so a byte
        // added here is a byte every subsequent request pays for — and the
        // feedback ledger is the durable per-session record of compactions, so
        // the stamp goes there: `SELECT metadata FROM feedback_ledger WHERE
        // session_id = ? AND event_type = 'context_compaction'` answers "which
        // prompt wrote this" instead of leaving it to archaeology.
        //
        // Loaded here rather than threaded from the produce site: one small
        // file read per compaction, and the produce site's own load already
        // logged the same fingerprint at INFO (`compaction prompt: source=…
        // fingerprint=…`), so a mid-compaction file swap is visible in the log
        // as two differing lines rather than silently mis-attributed.
        let prompt_stamp =
            CompactionPrompts::load(&crate::config::profile::resolve_profile_home()).stamp();
        self.record_provider_feedback(
            session_id,
            "context_compaction",
            "summary",
            Some(
                &serde_json::json!({
                    "prompt": prompt_stamp,
                    "scope": scope.label(),
                    "before_tokens": before_raw_tokens,
                    "after_tokens": context.token_count,
                    "input_tokens": input_tokens,
                    "elapsed_ms": elapsed.as_millis() as u64,
                })
                .to_string(),
            ),
        );
        // #1025: what this apply cost the provider's prompt cache. Read AFTER
        // the apply, so `invalidated` describes the prompt the next request
        // will carry. A truncated pass appended a notice without dropping
        // anything, and `mutation_after_apply` places its break at that notice
        // for free — the notice is a new message, so everything above it is
        // byte-identical to what the provider already cached.
        let mutation = super::cache_impact::mutation_after_apply(scope, context);
        let cache_impact = {
            let static_overhead = self.static_overhead_for_session(session_id, context);
            super::cache_impact::estimate(
                &context.messages,
                mutation,
                static_overhead,
                &context.model,
            )
        };
        let cache_hint = super::cache_impact::format_hint(&cache_impact);
        // Arm the outcome check: the first usage report after this apply is
        // the only response that can confirm the estimate (#1025).
        self.arm_cache_estimate(
            session_id,
            super::cache_impact::CacheEstimate::from_impact(mutation, cache_impact),
        );
        if let Some(cb) = progress_callback {
            // The same basis the gate measures on and the meter logs at
            // service/context.rs:1011. Dividing the raw `token_count` by
            // `max_tokens` here dropped the provider anchor, so a context the
            // log recorded at 17% was receipted at 19% (session bee04b00,
            // #1686): one compaction, two different after-numbers.
            // #824: the breakdown's tools rows. Measured on the set the next
            // request actually carries (`tool_schemas_for_session`), never the
            // registry upper bound — the card describes what the window pays
            // for, and a lazy-tools session sends a filtered subset. Measured
            // PER TOOL, each on its own JSON, because the card prints a KB and
            // a share-of-window figure beside every name and a total that is
            // the sum of those rows. Counted at the session's model (#1063,
            // `model` above), so the rows reconcile with the window they
            // describe.
            let tool_sizes: Vec<ToolSize> = self
                .tool_schemas_for_session(session_id)
                .iter()
                .map(|def| {
                    let json = serde_json::to_string(def).unwrap_or_default();
                    ToolSize {
                        name: def.name.clone(),
                        tokens: crate::brain::tokenizer::count_tokens_for_model(&json, &model),
                        bytes: json.len(),
                    }
                })
                .collect();
            // #846: the documents this compaction's manifest names, resolved
            // against what the session actually read — the SAME `resolve` the
            // registration in `apply_compaction_continuation` will call, so the
            // card can never list a document the harness then refuses. Done
            // here because registration runs AFTER this emit.
            let (retained_documents, document_refusals) =
                crate::brain::agent::service::context::parse_context_manifest(&applied.summary)
                    .map(|m| {
                        crate::brain::tools::retained_docs::resolve(
                            session_id,
                            &m.retained_documents,
                        )
                    })
                    .unwrap_or_default();
            if trigger == CompactionTrigger::IdlePostTurn {
                let segments_after = context.frozen_segment_count();
                cb(
                    session_id,
                    ProgressEvent::IdleCompactionSummary {
                        before_pct,
                        after_pct,
                        before_tokens: before_raw_tokens,
                        after_tokens: context.token_count,
                        // #1208: the budget numerators beside `before_pct` /
                        // `after_budget_pct`, so the receipt's `tokens` row and
                        // its `fill` row describe one basis.
                        before_budget_tokens,
                        after_budget_tokens,
                        after_budget_pct,
                        segments_before,
                        segments_after,
                        elapsed,
                        cache_hint: Some(cache_hint.clone()),
                    },
                );
            } else {
                cb(
                    session_id,
                    ProgressEvent::CompactionSummary {
                        summary: applied.summary.clone(),
                        // #994: the card renders the outcome class, never a parts
                        // count for a note that is not a summary.
                        truncated: applied.truncated,
                        scope: scope.label(),
                        input_tokens,
                        before_pct,
                        after_pct,
                        before_tokens: before_raw_tokens,
                        after_tokens: context.token_count,
                        // #1208: the card renders these, not the raw pair —
                        // one basis for every figure it prints.
                        before_budget_tokens,
                        after_budget_tokens,
                        after_budget_pct,
                        tool_sizes,
                        retained_documents,
                        document_refusals,
                        elapsed,
                        cache_hint: Some(cache_hint),
                    },
                );
            }
        }
        let outcome = applied.outcome();
        let event_trigger =
            if path == CompactionPath::Background && trigger != CompactionTrigger::IdlePostTurn {
                CompactionTrigger::BackgroundApply
            } else {
                trigger
            };
        emit_compaction_event(
            CompactionEventStage::Apply,
            session_id,
            &CompactionEventFields {
                trigger: Some(event_trigger),
                path: Some(path),
                scope: Some(scope),
                outcome: Some((&outcome).into()),
                usage_pct_before: Some(before_pct),
                usage_pct_after: Some(after_budget_pct),
                // #1037: every token figure carries its own quantity, so no
                // field means one thing at one stage and another elsewhere.
                //
                // `budget_tokens_before` is the numerator `usage_pct_before`
                // was computed from (that percentage has been the budget
                // figure since #1030); `raw_tokens_before` is the plain
                // `token_count`; `summary_input_tokens` is what the summariser
                // actually read, which for a delta or consolidation scope is
                // the scope and not the window.
                //
                // `usage_pct_after` is `budget_usage_pct` — the same basis as
                // `usage_pct_before` — so both percentages reconcile against
                // the `budget_tokens_*` beside them, under either anchor
                // regime. `provider_token_anchor` says which regime it was: true
                // means the budget figure IS the provider's count, false means
                // it is `raw_tokens_*` plus `static_overhead`.
                //
                // The card still renders `after_pct` (the anchored basis) —
                // that value feeds `compaction_reduced`, so re-basing it would
                // move the non-reducing brake. Log and card diverge here by
                // design; the log is the coherent one.
                budget_tokens_before: Some(before_budget_tokens),
                budget_tokens_after: Some(after_budget_tokens),
                raw_tokens_before: Some(before_raw_tokens),
                raw_tokens_after: Some(context.token_count),
                summary_input_tokens: Some(input_tokens),
                // The flag describes the AFTER boundary, the same one
                // `budget_tokens_after` and `static_overhead` describe — so the
                // three can be checked against each other: false means
                // `budget_tokens_after == raw_tokens_after + static_overhead`,
                // true means the provider's own count was in force instead.
                // The before pair needs no flag: `usage_pct_before` and
                // `budget_tokens_before` already share one basis, which is the
                // coherence this issue restores.
                anchor_in_force: Some(after_anchored),
                // The AFTER overhead — the one `budget_tokens_after` was
                // computed with. It can differ from the before value when the
                // apply itself cleared an anchor, which is exactly the case a
                // reader needs to see rather than infer.
                static_overhead: Some(after_static_overhead),
                messages_after: Some(context.messages.len()),
                cache_break_at_seq: Some(cache_impact.break_at_seq),
                cache_prefix_kept_tokens: Some(cache_impact.prefix_kept_tokens),
                cache_invalidated_tokens: Some(cache_impact.invalidated_tokens),
                cache_invalidated_pct: Some(cache_impact.invalidated_pct),
                duration_ms: Some(elapsed.as_millis() as u64),
                summary_tokens: Some(AgentContext::estimate_tokens_for(measured, &model)),
                truncated: Some(applied.truncated),
                ..Default::default()
            },
        );
    }

    /// Arm the cache-outcome check for this session's next provider response
    /// (#1025). Overwrites any un-consumed estimate: only the LATEST mutation
    /// describes the prefix the next request will carry.
    pub(super) fn arm_cache_estimate(
        &self,
        session_id: Uuid,
        estimate: super::cache_impact::CacheEstimate,
    ) {
        if let Ok(mut map) = self.pending_cache_estimate.write() {
            map.insert(session_id, estimate);
        }
    }

    /// The ETA hint for this session, grounded in its last observed
    /// compaction. `None` on the first one: no history, no prediction.
    fn predicted_compaction_elapsed(&self, session_id: Uuid) -> Option<std::time::Duration> {
        self.last_compaction_elapsed
            .read()
            .ok()
            .and_then(|map| map.get(&session_id).copied())
    }

    /// How long one summariser attempt gets before the chain walks on.
    ///
    /// Scaled from what this session's compactions actually cost, tripled, so
    /// a conversation that habitually takes four minutes is not declared hung
    /// at five. A session with no history has nothing to scale from and gets
    /// the floor, which is the per-request bound every HTTP provider already
    /// enforces.
    pub(super) fn compaction_attempt_deadline(&self, session_id: Uuid) -> std::time::Duration {
        self.predicted_compaction_elapsed(session_id)
            .map(|observed| observed * 3)
            .unwrap_or(AgentService::COMPACTION_ATTEMPT_FLOOR)
            .max(AgentService::COMPACTION_ATTEMPT_FLOOR)
    }

    /// Take the session's in-flight summariser out of the map.
    ///
    /// Taken rather than borrowed because awaiting it needs ownership, and
    /// holding a `std::sync::Mutex` across an await would poison every other
    /// session's budget check.
    pub(super) fn take_pending_compaction(&self, session_id: Uuid) -> Option<PendingCompaction> {
        self.pending_compactions
            .lock()
            .ok()
            .and_then(|mut map| map.remove(&session_id))
    }

    /// Compaction ledger + channel progress for tier-0 tool offloading (#1000 F15).
    #[allow(clippy::too_many_arguments)]
    pub(super) fn emit_tier0_offload_notice(
        &self,
        session_id: Uuid,
        offload: super::compaction_offload::ToolOffloadReport,
        before_fill: usize,
        before_raw_tokens: usize,
        effective_max: usize,
        static_overhead: usize,
        context: &AgentContext,
        phase: BudgetPhase,
        path: CompactionPath,
        progress_callback: &Option<ProgressCallback>,
    ) {
        if offload.blocks_offloaded == 0 {
            return;
        }
        let after_fill = context.budget_token_count(static_overhead);
        let before_pct = if effective_max > 0 {
            (before_fill as f64 / effective_max as f64) * 100.0
        } else {
            100.0
        };
        let after_pct = if effective_max > 0 {
            (after_fill as f64 / effective_max as f64) * 100.0
        } else {
            100.0
        };
        // #1025: the offload rewrote every stubbed tool result, so the prompt
        // stops matching the provider's cache at the OLDEST one. Read here,
        // post-mutation, so `invalidated` describes the prompt the next
        // request actually carries (the stubs) rather than the bodies that
        // just left. `None` means nothing was stubbed and there is no break.
        let impact = offload.first_offloaded.map(|first| {
            super::cache_impact::estimate(
                &context.messages,
                super::cache_impact::CacheMutation::ToolOffload {
                    first_offloaded: first,
                },
                static_overhead,
                &context.model,
            )
        });
        if let Some(impact) = impact {
            self.arm_cache_estimate(
                session_id,
                super::cache_impact::CacheEstimate::from_impact(
                    super::cache_impact::CacheMutation::ToolOffload {
                        first_offloaded: impact.break_at_seq,
                    },
                    impact,
                ),
            );
        }
        emit_compaction_event(
            CompactionEventStage::ToolOffload,
            session_id,
            &CompactionEventFields {
                trigger: Some(CompactionTrigger::Tier0ToolOffload),
                path: Some(path),
                phase: Some(phase),
                usage_pct_before: Some(before_pct),
                usage_pct_after: Some(after_pct),
                budget_tokens_before: Some(before_fill),
                budget_tokens_after: Some(after_fill),
                // The raw estimate as it stood BEFORE the offload — the same
                // boundary `before_fill` and `before_pct` describe. Reading
                // `context.token_count` here would be the post-offload figure
                // and would make the "before" pair disagree by exactly the
                // tokens this event is reporting as freed.
                raw_tokens_before: Some(before_raw_tokens),
                raw_tokens_after: Some(context.token_count),
                anchor_in_force: Some(context.provider_token_anchor.is_some()),
                static_overhead: Some(static_overhead),
                blocks_offloaded: Some(offload.blocks_offloaded),
                tokens_freed: Some(offload.tokens_freed),
                cache_break_at_seq: impact.as_ref().map(|i| i.break_at_seq),
                cache_prefix_kept_tokens: impact.as_ref().map(|i| i.prefix_kept_tokens),
                cache_invalidated_tokens: impact.as_ref().map(|i| i.invalidated_tokens),
                cache_invalidated_pct: impact.as_ref().map(|i| i.invalidated_pct),
                ..Default::default()
            },
        );
        if let Some(cb) = progress_callback {
            cb(
                session_id,
                ProgressEvent::ToolOutputOffloaded {
                    blocks_offloaded: offload.blocks_offloaded,
                    tokens_freed: offload.tokens_freed,
                    before_pct,
                    after_pct,
                    before_tokens: before_fill,
                    after_tokens: after_fill,
                    cache_hint: impact.as_ref().map(super::cache_impact::format_hint),
                },
            );
        }
    }

    /// The session's compaction-boundary rowid right now (#1023).
    ///
    /// This is the complete witness that the window a summariser read is still
    /// intact. `messages` is append-only by design, so a boundary that still
    /// sits on the same row proves every row the summariser saw is still there,
    /// in the same order — while rows APPENDED since spawn are legitimate and
    /// must not invalidate the summary. A row count would be the wrong witness
    /// for exactly that reason.
    ///
    /// A failed read collapses to `None`, the conservative direction in both
    /// cases: a spawn anchored on a row now mismatches (the document is
    /// discarded rather than welded over state nobody verified), and a spawn
    /// that had no boundary still has nothing that could invalidate it.
    async fn current_boundary_rowid(&self, session_id: Uuid) -> Option<i64> {
        let repo = crate::db::MessageRepository::new(self.context.pool());
        match repo
            .latest_boundary_rowid(
                session_id,
                &crate::brain::agent::compaction_boundary::BoundarySpec::canonical(),
            )
            .await
        {
            Ok(rowid) => rowid,
            Err(e) => {
                tracing::warn!(
                    "Compaction boundary read failed for {session_id}: {e} — treating as None"
                );
                None
            }
        }
    }

    /// Decide what to do with an in-flight summariser, and swap it in if it is
    /// this visit's job to.
    async fn resolve_pending_compaction(
        &self,
        session_id: Uuid,
        context: &mut AgentContext,
        phase: BudgetPhase,
        usage_pct: f64,
        progress_callback: &Option<ProgressCallback>,
    ) -> PendingState {
        let Some(mut pending) = self.take_pending_compaction(session_id) else {
            return PendingState::Empty;
        };

        let is_idle = pending.spawn_trigger == CompactionTrigger::IdlePostTurn;
        let must_wait = if is_idle {
            must_wait_for_idle_compaction(phase, usage_pct)
        } else {
            must_wait_for_compaction(phase, usage_pct)
        };

        // Idle consolidation keeps running across turn starts (#1023 fix 1).
        if pending.is_still_running() && !must_wait {
            if let Ok(mut map) = self.pending_compactions.lock() {
                map.insert(session_id, pending);
            }
            return PendingState::StillRunning;
        }

        if pending.is_still_running() && must_wait {
            if !is_idle {
                let (notice_pct, log_pct) =
                    Self::waiting_report_levels(pending.snapshot_usage_pct, usage_pct);
                tracing::warn!(
                    "Waiting on background compaction at {:.0}% ({:?} elapsed) — {}",
                    log_pct,
                    pending.started.elapsed(),
                    if phase == BudgetPhase::TurnStart {
                        "a reply must not be composed against a context queued for replacement"
                    } else {
                        "context reached the back-pressure ceiling"
                    },
                );
                if let Some(cb) = progress_callback {
                    cb(
                        session_id,
                        ProgressEvent::Compacting {
                            usage_pct: notice_pct,
                            predicted: self.predicted_compaction_elapsed(session_id),
                        },
                    );
                }
            }
            if pending.handle.is_none() {
                while pending.is_still_running() {
                    pending.idle_done.notified().await;
                }
            }
        }

        if is_idle && !Self::idle_apply_due(phase, usage_pct, Self::idle_result_ready(&pending)) {
            if let Ok(mut map) = self.pending_compactions.lock() {
                map.insert(session_id, pending);
            }
            return PendingState::StillRunning;
        }

        // The messages table is append-only, so a moved boundary is the ONLY
        // thing that can invalidate the document: it means a compaction wrote a
        // newer marker while the summariser ran, and the window this summary
        // describes has already been replaced (#1023). Rows appended since
        // spawn are not evidence of that — the apply re-appends them as the
        // delta.
        let current_boundary = self.current_boundary_rowid(session_id).await;
        if compaction_boundary_moved(pending.spawn_boundary_rowid, current_boundary) {
            tracing::info!(
                "Background compaction discarded ({:?}): compaction boundary moved since spawn \
                 (rowid {:?} != {:?})",
                pending.spawn_trigger,
                current_boundary,
                pending.spawn_boundary_rowid
            );
            return PendingState::Empty;
        }

        let document_result = match self.take_pending_document_result(&mut pending) {
            Some(r) => r,
            None if pending.is_still_running() => {
                if let Ok(mut map) = self.pending_compactions.lock() {
                    map.insert(session_id, pending);
                }
                return PendingState::StillRunning;
            }
            None => self.await_pending_document(&mut pending).await,
        };

        let PendingCompaction {
            snapshot_len,
            scope,
            snapshot_usage_pct,
            snapshot_tokens,
            snapshot_budget_tokens,
            input_tokens,
            spawn_trigger,
            segments_before,
            started,
            ..
        } = pending;

        match document_result {
            Ok(document) => {
                // #994: a cut document never becomes the marker body. The
                // notice takes its place through the same apply path, so the
                // tail that arrived while the summariser ran is preserved
                // either way — and nothing is persisted as a note.
                let applied_marker = if document.truncated {
                    tracing::warn!(
                        "Background compaction: summariser document was CUT at MaxTokens — \
                         welding the truncated-summary notice instead of a summary (#994)"
                    );
                    Self::apply_truncated_summary_notice_after(context, scope, snapshot_len)
                } else {
                    Self::apply_compaction_summary_after(
                        context,
                        scope,
                        &document.text,
                        snapshot_len,
                    )
                };
                // The field's contract: no document, no note text. A cut
                // fragment must not reach the manifest parser or the card —
                // both read `summary` and would describe a document that was
                // never finished (#994).
                let applied = super::context::AppliedCompaction {
                    summary: if document.truncated {
                        String::new()
                    } else {
                        document.text
                    },
                    applied_marker,
                    truncated: document.truncated,
                    input_tokens: document.input_tokens,
                };
                self.note_compaction_success(
                    session_id,
                    context,
                    &applied,
                    scope,
                    snapshot_usage_pct,
                    snapshot_budget_tokens,
                    snapshot_tokens,
                    input_tokens,
                    started.elapsed(),
                    progress_callback,
                    CompactionPath::Background,
                    spawn_trigger,
                    segments_before,
                );
                if let Some(cb) = progress_callback {
                    cb(session_id, ProgressEvent::TokenCount(context.token_count));
                }
                PendingState::Applied(applied.outcome())
            }
            Err(e) => {
                tracing::error!(
                    "Background compaction failed after {:?}: {e}",
                    started.elapsed()
                );
                if let Some(cb) = progress_callback {
                    cb(
                        session_id,
                        ProgressEvent::SelfHealingAlert {
                            message: format!("Background compaction failed: {e}"),
                        },
                    );
                }
                PendingState::Failed
            }
        }
    }

    fn idle_apply_due(phase: BudgetPhase, usage_pct: f64, result_ready: bool) -> bool {
        if !result_ready {
            return false;
        }
        match phase {
            // Held results from mid-turn idle work are not applied at the next
            // turn's gate visit — settle or a >65% mid-loop boundary only
            // (#1023).
            BudgetPhase::TurnStart => false,
            BudgetPhase::MidLoop => usage_pct > super::nudge::PRESSURE_WARN_CEILING,
            BudgetPhase::PostTurn => true,
        }
    }

    fn idle_result_ready(pending: &PendingCompaction) -> bool {
        pending
            .idle_completion
            .as_ref()
            .is_some_and(|c| c.lock().ok().is_some_and(|g| g.is_some()))
    }

    async fn await_pending_document(
        &self,
        pending: &mut PendingCompaction,
    ) -> crate::brain::agent::error::Result<super::context::CompactionDocument> {
        if let Some(handle) = pending.handle.take() {
            return match handle.await {
                Ok(r) => r,
                Err(e) => Err(AgentError::Internal(format!(
                    "background compaction task cancelled: {e}"
                ))),
            };
        }
        if let Some(c) = &pending.idle_completion
            && let Ok(mut slot) = c.lock()
            && let Some(r) = slot.take()
        {
            return r;
        }
        while pending.is_still_running() {
            pending.idle_done.notified().await;
        }
        pending
            .idle_completion
            .as_ref()
            .and_then(|c| c.lock().ok())
            .and_then(|mut g| g.take())
            .unwrap_or_else(|| {
                Err(AgentError::Internal(
                    "idle compaction finished without a result".into(),
                ))
            })
    }

    fn take_pending_document_result(
        &self,
        pending: &mut PendingCompaction,
    ) -> Option<crate::brain::agent::error::Result<super::context::CompactionDocument>> {
        if pending.handle.is_some() {
            return None;
        }
        pending.idle_completion.as_ref()?.lock().ok()?.take()
    }

    #[allow(clippy::too_many_arguments)]
    fn apply_background_compaction_document(
        &self,
        session_id: Uuid,
        context: &mut AgentContext,
        pending: &PendingCompaction,
        document: super::context::CompactionDocument,
        progress_callback: &Option<ProgressCallback>,
    ) -> CompactionOutcome {
        let applied_marker = if document.truncated {
            Self::apply_truncated_summary_notice_after(context, pending.scope, pending.snapshot_len)
        } else {
            Self::apply_compaction_summary_after(
                context,
                pending.scope,
                &document.text,
                pending.snapshot_len,
            )
        };
        let applied = super::context::AppliedCompaction {
            summary: if document.truncated {
                String::new()
            } else {
                document.text
            },
            applied_marker,
            truncated: document.truncated,
            input_tokens: document.input_tokens,
        };
        self.note_compaction_success(
            session_id,
            context,
            &applied,
            pending.scope,
            pending.snapshot_usage_pct,
            pending.snapshot_budget_tokens,
            pending.snapshot_tokens,
            pending.input_tokens,
            pending.started.elapsed(),
            progress_callback,
            CompactionPath::Background,
            pending.spawn_trigger,
            pending.segments_before,
        );
        if let Some(cb) = progress_callback {
            cb(session_id, ProgressEvent::TokenCount(context.token_count));
        }
        applied.outcome()
    }

    fn reinsert_pending_compaction(&self, session_id: Uuid, pending: PendingCompaction) {
        if let Ok(mut map) = self.pending_compactions.lock() {
            map.insert(session_id, pending);
        }
    }

    /// Apply a held idle consolidation result at turn settle (#1023 fix 1).
    #[allow(clippy::question_mark)]
    pub(crate) async fn apply_held_idle_compaction_at_settle(
        &self,
        session_id: Uuid,
        context: &mut AgentContext,
        progress_callback: &Option<ProgressCallback>,
    ) -> Option<CompactionOutcome> {
        let Some(mut pending) = self.take_pending_compaction(session_id) else {
            return None;
        };
        if pending.spawn_trigger != CompactionTrigger::IdlePostTurn {
            self.reinsert_pending_compaction(session_id, pending);
            return None;
        }
        if pending.is_still_running() || !Self::idle_result_ready(&pending) {
            self.reinsert_pending_compaction(session_id, pending);
            return None;
        }
        let current_boundary = self.current_boundary_rowid(session_id).await;
        if compaction_boundary_moved(pending.spawn_boundary_rowid, current_boundary) {
            tracing::info!(
                "Held idle compaction discarded at settle: compaction boundary moved since spawn \
                 (rowid {:?} != {:?})",
                current_boundary,
                pending.spawn_boundary_rowid
            );
            return None;
        }
        let effective_cb = progress_callback
            .clone()
            .or(self.take_idle_compaction_receipt(session_id));
        let cb = &effective_cb;
        let document_result = match self.take_pending_document_result(&mut pending) {
            Some(r) => r,
            None => self.await_pending_document(&mut pending).await,
        };
        match document_result {
            Ok(document) => {
                Some(self.apply_background_compaction_document(
                    session_id, context, &pending, document, cb,
                ))
            }
            Err(e) => {
                tracing::error!("Held idle compaction failed: {e}");
                None
            }
        }
    }

    /// Idle summariser finished while the session may be between turns (#1023 fix 1).
    pub(super) async fn on_idle_compaction_ready(&self, session_id: Uuid) {
        let Some(mut pending) = self.take_pending_compaction(session_id) else {
            return;
        };
        if pending.spawn_trigger != CompactionTrigger::IdlePostTurn
            || pending.is_still_running()
            || !Self::idle_result_ready(&pending)
        {
            self.reinsert_pending_compaction(session_id, pending);
            return;
        }
        // Checked BEFORE the document is taken out of the completion slot
        // (#1023): a reinsert after taking it would leave a pending whose
        // result has already been consumed. The anchor is independent of the
        // document, so nothing is lost by asking first — and a moved boundary
        // now skips the whole window reload below instead of paying for it.
        let current_boundary = self.current_boundary_rowid(session_id).await;
        if compaction_boundary_moved(pending.spawn_boundary_rowid, current_boundary) {
            tracing::info!(
                "Idle compaction eager apply skipped: compaction boundary moved since spawn \
                 (rowid {:?} != {:?})",
                current_boundary,
                pending.spawn_boundary_rowid
            );
            self.reinsert_pending_compaction(session_id, pending);
            return;
        }
        let model_name = self
            .session_models
            .read()
            .ok()
            .and_then(|m| m.get(&session_id).cloned())
            .unwrap_or_else(|| {
                self.provider_for_session(session_id)
                    .default_model()
                    .to_string()
            });
        let context_window = self.context_limit_for_session(session_id);
        // The window is loaded BEFORE the document is taken out of the
        // completion slot (#1029). The document is not an input to the load, so
        // this order is behaviour-preserving on the happy path and closes the
        // error path: taking it first and then failing the load would reinsert a
        // pending whose result has already been consumed, and `is_still_running`
        // reads a slot-less pending as running forever — wedging this session's
        // idle consolidation for the process lifetime.
        let mut db_messages = match crate::db::MessageRepository::new(self.context.pool())
            .load_compaction_window(
                session_id,
                &crate::brain::agent::compaction_boundary::BoundarySpec::canonical(),
            )
            .await
        {
            Ok(window) => window.messages,
            Err(e) => {
                tracing::warn!("Idle compaction eager apply: failed to load context: {e}");
                self.reinsert_pending_compaction(session_id, pending);
                return;
            }
        };
        // Only now is the document safe to consume — and only now is the
        // one-shot progress receipt worth spending, since a failed load above
        // must not burn it.
        let progress_callback = self.take_idle_compaction_receipt(session_id);
        let document_result = match self.take_pending_document_result(&mut pending) {
            Some(r) => r,
            None => self.await_pending_document(&mut pending).await,
        };
        let Ok(document) = document_result else {
            return;
        };
        let hoist_thinking_on_reload = !self.provider_for_session(session_id).cli_handles_tools()
            && crate::brain::provider::custom_openai_compatible::hoist_thinking_on_db_reload(
                self.provider_for_session(session_id).base_url(),
                &model_name,
            );
        super::context_rows::clean_rows_for_llm(&mut db_messages, hoist_thinking_on_reload);
        let mut context =
            AgentContext::from_db_messages(session_id, db_messages, context_window as usize)
                .with_model(model_name.as_str());
        if let Some(brain) = self.live_system_brain_for_session(session_id) {
            context.token_count += AgentContext::estimate_tokens_for(&brain, &context.model);
            context.system_brain = Some(brain);
        }
        let outcome = self.apply_background_compaction_document(
            session_id,
            &mut context,
            &pending,
            document,
            &progress_callback,
        );
        let message_service = crate::services::MessageService::new(self.context.clone());
        let _ = self
            .apply_compaction_continuation(
                session_id,
                &message_service,
                &mut context,
                &outcome,
                super::compaction_prompts::CompactionKind::Regular,
                " while idle",
                true,
            )
            .await
            .map_err(|e| tracing::error!("idle compaction eager persist failed: {e}"));
    }

    /// After a turn settles: merge a large frozen segment pile while fill is
    /// still below the 65% gate (#1016). Shares the pending-compaction slot with
    /// the gate path; an idle result applies at settle, mid-loop above 65%, or
    /// from the ready callback — and only while the compaction boundary is
    /// still the one it was spawned against (#1023).
    ///
    /// `usage_pct` is the BUDGET fill — `budget_token_count(static_overhead) /
    /// max_tokens` — and the caller supplies it, exactly as
    /// [`Self::resolve_pending_compaction`] takes its own (#1030). Reading
    /// `context.context_usage_pct()` here instead made this gate measure a
    /// different numerator from the apply gate's `idle_apply_due` whenever
    /// `provider_token_anchor` was unset: the apply side counts the static request
    /// overhead, `context_usage_pct()` does not, so a first-turn session could
    /// be spawned on by one gate and declined by the other within one turn.
    pub(super) async fn maybe_spawn_idle_consolidation(
        &self,
        session_id: Uuid,
        context: &mut AgentContext,
        model_name: &str,
        usage_pct: f64,
        progress_callback: &Option<ProgressCallback>,
    ) {
        if !self.background_compaction {
            return;
        }
        if context.last_marker_index().is_none() {
            return;
        }
        let compaction_target_pct =
            super::request_budget::thresholds_for(context.max_tokens as u32).compaction_target_pct;
        if usage_pct >= compaction_target_pct {
            return;
        }
        let segments = context.frozen_segment_count();
        let segment_tokens = context.segments_token_count();
        if segments < IDLE_CONSOLIDATION_MIN_SEGMENTS
            && segment_tokens < IDLE_CONSOLIDATION_MIN_SEGMENT_TOKENS
        {
            return;
        }
        if self
            .pending_compactions
            .lock()
            .ok()
            .is_some_and(|m| m.contains_key(&session_id))
        {
            return;
        }

        // ── The prompt-cache gate (#1023) ──
        // A consolidation rewrites the context prefix, which invalidates the
        // provider's prompt cache: the next call re-creates every surviving
        // token at the cold rate instead of reading it at the cache rate. That
        // is a one-time cost against a per-call saving, so a merge that clears
        // only a little of the window is a NET LOSS — a full cache re-read
        // bought to save a few thousand tokens. Below the 65% gate the session
        // is not in trouble, so nothing else forces the merge; only the saving
        // does.
        //
        // Evaluated BEFORE the offload below on purpose: the offload also
        // rewrites rows (it stubs stale tool results), so doing it for a
        // consolidation that then declines would bust the same cache for a
        // summary nobody writes. Offload only shrinks the retained prefix,
        // which can only make this gate easier to pass — declining first is
        // the conservative order.
        let expected_document = self.compaction_state(session_id).expected_summary_tokens();
        let (projected_reclaim, retained_prefix) =
            context.projected_consolidation_reclaim(segments, expected_document);
        if !idle_consolidation_worth_the_cache(projected_reclaim, retained_prefix) {
            tracing::info!(
                "Idle consolidation declined (#1023): projected reclaim {projected_reclaim} tokens \
                 ({segments} segments merged, {expected_document}-token \
                 document) is below the {} tokens required — {:.0}% of the {retained_prefix} \
                 retained-prefix tokens must be reclaimed to be worth busting the prompt cache",
                idle_consolidation_min_gain_tokens(retained_prefix),
                IDLE_CONSOLIDATION_MIN_GAIN_FRACTION * 100.0,
            );
            return;
        }

        let static_overhead = self.static_overhead_for_session(session_id, context);
        let before_fill = context.budget_token_count(static_overhead);
        // #1037: the spawn record's raw half, frozen before the offload below
        // rewrites `token_count`. `usage_pct` came from the pre-offload window.
        let idle_raw_before = context.token_count;
        let idle_anchored = context.provider_token_anchor.is_some();
        let offload = super::compaction_offload::offload_stale_tool_outputs_best_effort(
            session_id,
            context,
            static_overhead,
        )
        .await;
        if offload.blocks_offloaded > 0 {
            self.emit_tier0_offload_notice(
                session_id,
                offload,
                before_fill,
                idle_raw_before,
                context.max_tokens,
                static_overhead,
                context,
                BudgetPhase::PostTurn,
                CompactionPath::Background,
                progress_callback,
            );
        }

        tracing::info!(
            "Idle post-turn consolidation: {:.0}% fill, {segments} frozen segments ({segment_tokens} segment tokens)",
            usage_pct,
        );
        emit_compaction_event(
            CompactionEventStage::BackgroundSpawn,
            session_id,
            &CompactionEventFields {
                trigger: Some(CompactionTrigger::IdlePostTurn),
                path: Some(CompactionPath::Background),
                scope: Some(CompactionScope::SegmentConsolidation),
                phase: Some(BudgetPhase::PostTurn),
                usage_pct_before: Some(usage_pct),
                budget_tokens_before: Some(before_fill),
                raw_tokens_before: Some(idle_raw_before),
                anchor_in_force: Some(idle_anchored),
                static_overhead: Some(static_overhead),
                messages_before: Some(context.messages.len()),
                model: Some(model_name.to_string()),
                ..Default::default()
            },
        );
        if let Some(cb) = progress_callback.clone() {
            self.register_idle_compaction_receipt(session_id, cb);
        }

        let (scope, messages, token_count) =
            context.compaction_input_for_scope(CompactionScope::SegmentConsolidation);
        self.spawn_background_compaction_with(
            session_id,
            context,
            model_name,
            usage_pct,
            scope,
            messages,
            token_count,
            CompactionTrigger::IdlePostTurn,
            CompactionRunContext::idle_post_turn(),
        )
        .await;
    }

    /// Foreground offload on the live tail before a consolidation summariser (#1009).
    ///
    /// Unlike the #1003 gate pass, this is not gated on `usage_pct > 65%` so idle
    /// and escalated consolidations bill against a smaller tail.
    pub(crate) async fn offload_before_consolidation_summariser(
        &self,
        session_id: Uuid,
        context: &mut AgentContext,
        scope: CompactionScope,
        phase: BudgetPhase,
        path: CompactionPath,
        progress_callback: &Option<ProgressCallback>,
    ) {
        if scope != CompactionScope::SegmentConsolidation {
            return;
        }
        let effective_max = context.max_tokens;
        let static_overhead = self.static_overhead_for_session(session_id, context);
        let before_fill = context.budget_token_count(static_overhead);
        // #1037: raw estimate at the `before_fill` boundary.
        let before_raw_tokens = context.token_count;
        let offload = super::compaction_offload::offload_stale_tool_outputs_best_effort(
            session_id,
            context,
            static_overhead,
        )
        .await;
        self.emit_tier0_offload_notice(
            session_id,
            offload,
            before_fill,
            before_raw_tokens,
            effective_max,
            static_overhead,
            context,
            phase,
            path,
            progress_callback,
        );
    }

    /// Start a summariser against a snapshot and let the turn carry on.
    ///
    /// The spawned task still reads a clone; only a foreground Tier-0 offload (#1009)
    /// may mutate the live context when the scope is consolidation. The swap
    /// happens on a later visit, so the turn keeps streaming while the summary
    /// is written.
    async fn spawn_background_compaction(
        &self,
        session_id: Uuid,
        context: &mut AgentContext,
        model_name: &str,
        usage_pct: f64,
        phase: BudgetPhase,
        progress_callback: &Option<ProgressCallback>,
    ) {
        let trend = self.compaction_state(session_id);
        let expected_document = trend.expected_summary_tokens();
        let escalate = trend.non_reducing_streak >= 1;
        let scope = context.compaction_scope_with(expected_document, escalate);
        // #1037: freeze the spawn record's "before" figures BEFORE the Tier-0
        // offload below, which rewrites tool rows and drops `token_count`. The
        // caller's `usage_pct` was computed against the pre-offload window, so
        // anything read afterwards would not reconcile with it.
        let spawn_static_overhead = self.static_overhead_for_session(session_id, context);
        let spawn_budget_before = context.budget_token_count(spawn_static_overhead);
        let spawn_raw_before = context.token_count;
        let spawn_anchored = context.provider_token_anchor.is_some();
        self.offload_before_consolidation_summariser(
            session_id,
            context,
            scope,
            phase,
            CompactionPath::Background,
            progress_callback,
        )
        .await;
        let (scope, messages, token_count) =
            context.compaction_input_with(expected_document, escalate);
        let snapshot_len = context.messages.len();
        tracing::info!(
            "Spawning background compaction at {:.0}% ({snapshot_len} messages, {scope:?} scope)",
            usage_pct,
        );
        emit_compaction_event(
            CompactionEventStage::BackgroundSpawn,
            session_id,
            &CompactionEventFields {
                trigger: Some(CompactionTrigger::Auto65),
                path: Some(CompactionPath::Background),
                scope: Some(scope),
                usage_pct_before: Some(usage_pct),
                budget_tokens_before: Some(spawn_budget_before),
                raw_tokens_before: Some(spawn_raw_before),
                anchor_in_force: Some(spawn_anchored),
                static_overhead: Some(spawn_static_overhead),
                messages_before: Some(snapshot_len),
                model: Some(model_name.to_string()),
                ..Default::default()
            },
        );
        // Announce the spawn on the progress channel, HERE and not on the
        // synchronous path below `enforce_context_budget`'s `PendingState::Empty
        // if self.background_compaction` arm (#1047).
        //
        // That arm RETURNS to hand the turn back, so the `Compacting` emit that
        // sits under it only ever ran for a blocking compaction. A background
        // spawn therefore produced a `tracing::info!` line and a
        // `BackgroundSpawn` event — both invisible to the user — and no
        // `ProgressEvent::Compacting` at all. Channels render their "compacting"
        // flow line and pin the header state off exactly that event, so the
        // owner saw neither the line nor the header while the summariser ran.
        //
        // This cannot duplicate-announce: the spawn is reached only from
        // `PendingState::Empty`, and `gate_announces_compaction` returns true
        // only for `Empty | Failed`, so a visit that re-enters the gate while
        // this summariser is in flight takes the early `StillRunning` return
        // above and never gets here. One summariser, one announcement — the
        // invariant #1686 and #1023 fought for, when session `a58b8714` paid
        // 128 duplicate announcements for a single summariser. Do not move this
        // emit above the gate: that is the shape that produced those 128.
        //
        // #1065: the announcement is LOGGED here, on both branches. #1047 put
        // the emit in this function and logged nothing at the emit site, so
        // neither question the owner's report actually raises could be answered
        // from the log — "did the emit fire at all?" and "was anybody
        // listening?" — because both absences are the same absence: no line.
        // That is how #1047 shipped and then could not be judged on the box.
        //
        // `listening` is the load-bearing field. A channel binds its progress
        // callback at its own handler spawn point, so a headless or sub-agent
        // session passes `None` and its `Compacting` event reaches nobody — the
        // flow line and the header pin are channel surfaces by construction.
        // Without this field that case is indistinguishable from "the emit
        // never fired", which is exactly the ambiguity a smoke on a busy topic
        // cannot resolve.
        //
        // `info!`, not `debug!`: one line per summariser, so the volume is
        // bounded by the compaction rate (a handful per session per day), and
        // the line has to be readable at the DEFAULT level. A smoke that must
        // first raise a log level is a smoke nobody runs.
        let listening = if progress_callback.is_some() {
            "some"
        } else {
            "none"
        };
        tracing::info!(
            session_id = %session_id,
            usage_pct,
            listening,
            "Background compaction announcement emitted"
        );
        if let Some(cb) = progress_callback {
            cb(
                session_id,
                ProgressEvent::Compacting {
                    usage_pct,
                    predicted: self.predicted_compaction_elapsed(session_id),
                },
            );
        }
        self.spawn_background_compaction_with(
            session_id,
            context,
            model_name,
            usage_pct,
            scope,
            messages,
            token_count,
            CompactionTrigger::Auto65,
            CompactionRunContext::background_auto(),
        )
        .await;
    }

    #[allow(clippy::too_many_arguments)]
    async fn spawn_background_compaction_with(
        &self,
        session_id: Uuid,
        context: &AgentContext,
        model_name: &str,
        usage_pct: f64,
        scope: CompactionScope,
        messages: Vec<crate::brain::provider::Message>,
        token_count: usize,
        spawn_trigger: CompactionTrigger,
        run_ctx: CompactionRunContext,
    ) {
        // The boundary's identity, frozen with the snapshot (#1023). Read HERE,
        // in the same step that freezes `snapshot_len`, so the anchor and the
        // message count describe the same instant.
        let spawn_boundary_rowid = self.current_boundary_rowid(session_id).await;
        let snapshot_len = context.messages.len();
        let input_tokens = token_count;
        let segments_before = context.frozen_segment_count();
        // #1037: the spawn record must carry the SAME numerator its own
        // `usage_pct` was computed from, plus the regime that produced it.
        // `static_overhead_for_session` reads only `provider_token_anchor` and the
        // session's base tokens, so it is identical to the value the caller's
        // `usage_pct` was built with even though the offload above has since
        // changed `token_count`.
        let snapshot_budget_tokens =
            context.budget_token_count(self.static_overhead_for_session(session_id, context));

        let session_provider = self.provider_for_session(session_id);
        let summariser_pin = self.compaction_summariser_model.clone();
        let session_model = model_name.to_string();
        let fallbacks = self.fallback_chain_snapshot();
        let max_tokens = context.max_tokens;
        // #1275: the configured continuation-document budget, copied out on
        // `&self` like its neighbours — the spawned task owns the value and
        // never borrows the service. Every document-size decision in the task
        // (request allowance, prompt `{summary_budget_tokens}`, trim guard)
        // derives from this ONE setting.
        let summary_budget = self.compaction_summary_max_tokens;
        let document_budget = super::request_budget::compaction_document_budget_tokens(
            scope,
            token_count,
            summary_budget,
        );
        let max_output = super::request_budget::compaction_summary_request_allowance_for(
            scope,
            token_count,
            summary_budget,
        );
        let working_dir = self.get_working_directory_for_session(session_id);
        let auto_approve = self.auto_approve_tools;
        let subagents = self.subagent_manager.clone();
        let background_manager = self.background_manager.clone();
        let compaction_messages = messages;
        let tail_for_decorate = compaction_messages.clone();
        // #1182: read on `&self` BEFORE the summariser closure is built — the
        // task owns copies, it never borrows the service.
        let plan_session_for_decorate = self.plan_session_override;
        let attempt_deadline = self.compaction_attempt_deadline(session_id);
        // #138 part 2: the inventory stamp lists the UNION (active ∪ seen).
        // Re-injection below stays active-only on purpose.
        let stamp_skills = crate::brain::tools::seen_skills::stamp_skills_for_session(session_id);
        let seen_aux = crate::brain::tools::seen_skills::aux_seen_for_session(session_id);
        let active_tools = self.tool_registry.active_tools(session_id);
        let (documents, documents_omitted) =
            crate::brain::tools::retained_docs::inventory_documents(session_id);
        let context_inventory = Self::format_context_inventory(
            max_tokens,
            &stamp_skills,
            &seen_aux,
            &active_tools,
            Some(&self.tool_registry),
            &documents,
            documents_omitted,
        );
        // Its own token: this task answers to session teardown, never to a
        // context that grew impatient.
        let cancel = tokio_util::sync::CancellationToken::new();
        let is_idle_spawn = spawn_trigger == CompactionTrigger::IdlePostTurn;
        let idle_completion = is_idle_spawn.then(|| {
            Arc::new(std::sync::Mutex::new(
                None::<crate::brain::agent::error::Result<super::context::CompactionDocument>>,
            ))
        });
        let idle_done = Arc::new(tokio::sync::Notify::new());
        let idle_done_task = Arc::clone(&idle_done);
        let idle_completion_task = idle_completion.clone();
        let svc_weak = self.self_weak.lock().ok().and_then(|g| g.clone());
        let idle_cancel_stored = is_idle_spawn.then(|| cancel.clone());

        let summarise = async move {
            let (provider, summariser_model) = Self::resolve_compaction_summariser_pair(
                &session_model,
                summariser_pin.as_deref(),
                session_provider,
            )
            .await;
            let mut document = Self::compute_compaction_summary(
                provider.clone(),
                fallbacks.clone(),
                session_id,
                scope,
                compaction_messages.clone(),
                token_count,
                max_tokens,
                usage_pct,
                summariser_model.clone(),
                max_output,
                summary_budget,
                working_dir.clone(),
                auto_approve,
                cancel.clone(),
                attempt_deadline,
                None,
                context_inventory.clone(),
                run_ctx,
                1,
            )
            .await?;
            // #994: nothing to decorate or trim on the cut class — there is no
            // document, and the notice is built at apply time against the live
            // context (the snapshot may have outlived its turn by then).
            if document.truncated {
                return Ok(document);
            }
            // Named `summary` for the same reason as the synchronous path: the
            // #934 source pin reads this call site by argument name.
            let decorate_opts = super::context::CompactionDecorateOpts {
                session_id,
                // #1182: a delegated child's compaction must carry the OWNER's
                // checklist. Without the override it resolves its own fresh
                // session, finds `NoPlan`, and appends nothing — so the one
                // moment the plan is most likely to be lost is the moment it
                // is guaranteed to be dropped.
                plan_session: plan_session_for_decorate,
                harness: super::context::CompactionHarnessAttach {
                    subagents: subagents.clone(),
                    background: background_manager.clone(),
                },
                tail_messages: Some(tail_for_decorate.as_slice()),
            };
            let (mut summary, mut ok) = Self::gate_finalized_continuation_document(
                document.text,
                &decorate_opts,
                document_budget,
            )
            .await;
            if !ok {
                tracing::warn!(
                    "Background compaction: thin continuation document — retrying summariser \
                     once (#1018)"
                );
                document = Self::compute_compaction_summary(
                    provider,
                    fallbacks,
                    session_id,
                    scope,
                    compaction_messages,
                    token_count,
                    max_tokens,
                    usage_pct,
                    summariser_model,
                    max_output,
                    summary_budget,
                    working_dir,
                    auto_approve,
                    cancel,
                    attempt_deadline,
                    None,
                    context_inventory,
                    CompactionRunContext::background_auto(),
                    2,
                )
                .await?;
                if document.truncated {
                    return Ok(document);
                }
                (summary, ok) = Self::gate_finalized_continuation_document(
                    document.text,
                    &decorate_opts,
                    document_budget,
                )
                .await;
            }
            if !ok {
                tracing::warn!(
                    "Background compaction: thin document after retry — persisting as \
                     truncated-summary class (#1018)"
                );
                return Ok(super::context::CompactionDocument {
                    text: String::new(),
                    truncated: true,
                    input_tokens: document.input_tokens,
                });
            }
            Ok(super::context::CompactionDocument {
                text: summary,
                truncated: false,
                input_tokens: document.input_tokens,
            })
        };

        let handle = if is_idle_spawn {
            tokio::spawn(async move {
                let result = summarise.await;
                if let Some(completion) = &idle_completion_task
                    && let Ok(mut slot) = completion.lock()
                {
                    *slot = Some(result);
                }
                idle_done_task.notify_waiters();
                if let Some(weak) = svc_weak
                    && let Some(svc) = weak.upgrade()
                {
                    svc.on_idle_compaction_ready(session_id).await;
                }
            });
            None
        } else {
            Some(tokio::spawn(summarise))
        };

        if let Ok(mut map) = self.pending_compactions.lock() {
            map.insert(
                session_id,
                PendingCompaction {
                    handle,
                    idle_completion,
                    idle_done,
                    idle_cancel: idle_cancel_stored,
                    snapshot_len,
                    scope,
                    snapshot_usage_pct: usage_pct,
                    // The WHOLE window, not `token_count`: on the background path that
                    // variable is the third return of `compaction_input()`, which for
                    // `DeltaSinceMarker` is only the delta since the last marker (821
                    // tokens on a 134K window), and the card rendered it as the
                    // before-state — `821 → 134K (+16179.7%)` (#824 follow-up).
                    snapshot_tokens: context.token_count,
                    snapshot_budget_tokens,
                    input_tokens,
                    spawn_trigger,
                    segments_before,
                    spawn_boundary_rowid,
                    started: std::time::Instant::now(),
                },
            );
        }
    }

    /// Pre-compaction pressure-warning gate (#909).
    ///
    /// Called from `enforce_context_budget` when usage is at or below 65% (i.e.
    /// compaction is NOT firing this turn). Decides whether to append the
    /// behavioural "persist your state" nudge to the system brain:
    ///
    /// - usage **below** the 55% floor: clear the per-session throttle flag so
    ///   the next entry into the band warns again. No nudge.
    /// - usage **in** the 55-64% band AND not yet emitted this entry: append the
    ///   nudge to `system_brain`, count its tokens, set the throttle flag.
    /// - usage **in** the band but already emitted: no-op (once-per-entry).
    ///
    /// The nudge is transient: `system_brain` is rebuilt from disk every turn
    /// (`live_system_brain_for_session`), so the suffix never persists to the
    /// DB and cannot compound across turns.
    pub(super) fn maybe_emit_pressure_warning(
        &self,
        session_id: Uuid,
        context: &mut AgentContext,
        usage_pct: f64,
    ) {
        use super::nudge::should_emit_pressure_warning;

        // Re-arm the throttle once usage drops below the band floor so the
        // next climb back into the band warns again.
        if usage_pct < super::nudge::PRESSURE_WARN_FLOOR {
            if let Ok(mut map) = self.session_pressure_warned.write() {
                map.insert(session_id, false);
            }
            return;
        }

        let already_emitted = self
            .session_pressure_warned
            .read()
            .ok()
            .and_then(|map| map.get(&session_id).copied())
            .unwrap_or(false);

        if let Some(warning) = should_emit_pressure_warning(usage_pct, already_emitted) {
            if let Some(ref mut brain) = context.system_brain {
                tracing::info!(
                    "Context at {:.0}% - emitting pre-compaction pressure warning",
                    usage_pct
                );
                brain.push_str(warning);
                context.token_count += AgentContext::estimate_tokens_for(warning, &context.model);
            }
            // Mark emitted regardless of whether a brain existed, so a
            // missing brain doesn't retry every turn until the band ends.
            if let Ok(mut map) = self.session_pressure_warned.write() {
                map.insert(session_id, true);
            }
        }
        // else: in-band but already emitted -> no-op (once-per-entry).
    }

    /// True while the pre-compaction pressure nudge (#909, 55–64% band) is
    /// active for this session. The settled-flow ctx segment wears the quiet
    /// ❕ marker exactly when the hint is in the prompt (#29); the flag is
    /// cleared on compaction success and re-arms below the 55% floor.
    pub fn pressure_warning_active(&self, session_id: Uuid) -> bool {
        self.session_pressure_warned
            .read()
            .ok()
            .and_then(|map| map.get(&session_id).copied())
            .unwrap_or(false)
    }

    #[allow(dead_code)]
    #[doc(hidden)]
    pub(crate) async fn resolve_pending_compaction_for_tests(
        &self,
        session_id: Uuid,
        context: &mut AgentContext,
        phase: BudgetPhase,
        usage_pct: f64,
        progress_callback: &Option<ProgressCallback>,
    ) -> PendingState {
        self.resolve_pending_compaction(session_id, context, phase, usage_pct, progress_callback)
            .await
    }

    #[allow(dead_code)]
    #[doc(hidden)]
    pub(crate) fn has_pending_compaction_for_tests(&self, session_id: Uuid) -> bool {
        self.pending_compactions
            .lock()
            .ok()
            .is_some_and(|m| m.contains_key(&session_id))
    }

    #[allow(dead_code)]
    #[doc(hidden)]
    pub(crate) fn insert_pending_compaction_for_tests(
        &self,
        session_id: Uuid,
        pending: PendingCompaction,
    ) {
        if let Ok(mut map) = self.pending_compactions.lock() {
            map.insert(session_id, pending);
        }
    }

    /// `snapshot_len` of the pending currently in the slot, if any (#1023).
    ///
    /// A spawn always overwrites the slot with a pending built from the LIVE
    /// context, so a value that could not be the live length is proof the slot
    /// was never rewritten — i.e. that no second summariser was started.
    #[allow(dead_code)]
    #[doc(hidden)]
    pub(crate) fn pending_snapshot_len_for_tests(&self, session_id: Uuid) -> Option<usize> {
        self.pending_compactions
            .lock()
            .ok()
            .and_then(|m| m.get(&session_id).map(|p| p.snapshot_len))
    }

    /// [`Self::maybe_spawn_idle_consolidation`], reachable from `crate::tests`
    /// (the real one is `pub(super)`), so the prompt-cache gate can be asserted
    /// at the wiring and not only as a pure predicate (#1023).
    #[allow(dead_code)]
    #[doc(hidden)]
    pub(crate) async fn maybe_spawn_idle_consolidation_for_tests(
        &self,
        session_id: Uuid,
        context: &mut AgentContext,
        model_name: &str,
        usage_pct: f64,
        progress_callback: &Option<ProgressCallback>,
    ) {
        self.maybe_spawn_idle_consolidation(
            session_id,
            context,
            model_name,
            usage_pct,
            progress_callback,
        )
        .await;
    }

    /// [`Self::on_idle_compaction_ready`], reachable from `crate::tests` (the
    /// real one is `pub(super)`), so the ready path's failure handling can be
    /// driven directly (#1029).
    #[allow(dead_code)]
    #[doc(hidden)]
    pub(crate) async fn on_idle_compaction_ready_for_tests(&self, session_id: Uuid) {
        self.on_idle_compaction_ready(session_id).await;
    }

    /// What the two readers that gate an idle apply see for the pending in the
    /// slot: `(is_still_running, idle_result_ready)` (#1029).
    ///
    /// The pair is the whole wedge: a pending whose document was consumed but
    /// whose completion slot is empty reads as `(true, false)` — running
    /// forever, with no result that will ever arrive.
    #[allow(dead_code)]
    #[doc(hidden)]
    pub(crate) fn pending_readiness_for_tests(&self, session_id: Uuid) -> Option<(bool, bool)> {
        self.pending_compactions.lock().ok().and_then(|m| {
            m.get(&session_id)
                .map(|p| (p.is_still_running(), Self::idle_result_ready(p)))
        })
    }
}

/// An idle consolidation that is still IN FLIGHT (#1023 tests).
///
/// `is_still_running` reads the completion slot for a detached idle
/// summariser, so an unfilled slot is exactly "the task has not landed yet".
/// Nothing will ever notify `idle_done`, which is the point: a visit that
/// wrongly decides to wait on this will hang, and the caller can prove it did
/// not wait by wrapping the visit in a timeout.
///
/// `snapshot_len` is a parameter rather than the live length on purpose: a
/// value the live context could not have produced is the witness that the slot
/// was never overwritten by a second spawn.
#[allow(dead_code)]
#[doc(hidden)]
pub(crate) fn running_idle_pending_for_tests(
    context: &AgentContext,
    snapshot_len: usize,
    spawn_boundary_rowid: Option<i64>,
) -> PendingCompaction {
    let mut pending = finished_idle_pending_for_tests(
        context,
        super::context::CompactionDocument {
            text: String::new(),
            truncated: false,
            input_tokens: 0,
        },
        spawn_boundary_rowid,
    );
    pending.snapshot_len = snapshot_len;
    pending.idle_completion = Some(Arc::new(std::sync::Mutex::new(None)));
    pending
}

/// A GATE-spawned (non-idle) background compaction still in flight (#1023 tests).
///
/// The task never resolves, so `is_still_running` is true for as long as the
/// test runtime lives and a visit that waits on the join handle would hang.
#[allow(dead_code)]
#[doc(hidden)]
pub(crate) fn running_gate_pending_for_tests(
    context: &AgentContext,
    snapshot_len: usize,
    spawn_boundary_rowid: Option<i64>,
) -> PendingCompaction {
    type Doc = crate::brain::agent::error::Result<super::context::CompactionDocument>;
    let handle = tokio::spawn(async { std::future::pending::<Doc>().await });
    PendingCompaction {
        handle: Some(handle),
        idle_completion: None,
        idle_done: Arc::new(tokio::sync::Notify::new()),
        idle_cancel: None,
        snapshot_len,
        scope: CompactionScope::DeltaSinceMarker,
        snapshot_usage_pct: context.context_usage_pct(),
        snapshot_tokens: context.token_count,
        snapshot_budget_tokens: context.budget_token_count(0),
        input_tokens: 1_000,
        spawn_trigger: CompactionTrigger::Auto65,
        segments_before: context.frozen_segment_count(),
        spawn_boundary_rowid,
        started: std::time::Instant::now(),
    }
}

/// Pending idle compaction with a pre-filled summariser result (#1023 tests).
///
/// `spawn_boundary_rowid` is the anchor the guard compares against: pass the
/// rowid the test's DB actually holds to model a matching spawn, or anything
/// else to model a boundary that moved underneath the summariser.
#[allow(dead_code)]
#[doc(hidden)]
pub(crate) fn finished_idle_pending_for_tests(
    context: &AgentContext,
    document: super::context::CompactionDocument,
    spawn_boundary_rowid: Option<i64>,
) -> PendingCompaction {
    let snapshot_len = context.messages.len();
    PendingCompaction {
        handle: None,
        idle_completion: Some(Arc::new(std::sync::Mutex::new(Some(Ok(document))))),
        idle_done: Arc::new(tokio::sync::Notify::new()),
        idle_cancel: None,
        snapshot_len,
        scope: CompactionScope::SegmentConsolidation,
        snapshot_usage_pct: context.context_usage_pct(),
        snapshot_tokens: context.token_count,
        snapshot_budget_tokens: context.budget_token_count(0),
        input_tokens: 1_000,
        spawn_trigger: CompactionTrigger::IdlePostTurn,
        segments_before: context.frozen_segment_count(),
        spawn_boundary_rowid,
        started: std::time::Instant::now(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::brain::provider::Message;

    /// A message that estimates to a few thousand tokens, so a window can be
    /// filled with a handful of them and the drop loop has real work to do.
    fn filler() -> String {
        "the quick brown fox jumps over the lazy dog ".repeat(400)
    }

    /// A context filled to roughly `local_tokens` of local estimate, with more
    /// messages than the two-message floor so truncation is not blocked by it.
    fn context_with(window: usize, local_tokens: usize) -> AgentContext {
        let mut c = AgentContext::new(Uuid::new_v4(), window);
        while c.token_count < local_tokens {
            c.add_message(Message::user(filler()));
        }
        assert!(
            c.messages.len() > 2,
            "the two-message floor must not be what bounds this fixture"
        );
        c
    }

    #[test]
    fn truncation_lands_the_effective_count_under_80_percent() {
        // The loop this guards: the 90% floor reads `effective_token_count()`
        // while the cut only moves `token_count`. With an anchor gap wider than
        // 10% of the window, a local cut to 80% left the effective count back
        // over 90%, so the floor re-tripped on the next turn — every turn.
        let mut c = context_with(100_000, 85_000);
        let local = c.token_count;
        let gap = 10_000;
        c.record_provider_reported_tokens(local + gap);

        assert!(c.context_usage_pct() > 90.0, "the fixture trips the floor");
        assert!(c.effective_token_count() > 80_000);

        assert!(safety_truncate_to_80(&mut c, 100_000));
        assert!(
            c.effective_token_count() <= 80_000,
            "the cut must be solved in effective space, or the floor re-trips \
             forever: local {} + gap {} is still over 80%",
            c.token_count,
            gap
        );
        assert!(
            c.context_usage_pct() < 90.0,
            "and the floor stays untripped"
        );
    }

    #[test]
    fn without_an_anchor_the_target_is_plain_80_percent() {
        let mut c = context_with(100_000, 85_000);
        assert_eq!(c.effective_token_count(), c.token_count);

        assert!(safety_truncate_to_80(&mut c, 100_000));
        assert!(c.effective_token_count() <= 80_000);
    }

    #[test]
    fn a_report_below_our_estimate_does_not_raise_the_target() {
        // Negative gap: the provider counted less than we did. Subtracting it
        // must clamp to zero, never lift the target above 80% of the window.
        let mut c = context_with(100_000, 90_000);
        let local = c.token_count;
        c.record_provider_reported_tokens(local - 3_000);
        assert!(
            c.effective_token_count() > 80_000,
            "the fixture must still trip, or this proves nothing"
        );

        assert!(safety_truncate_to_80(&mut c, 100_000));
        assert!(c.token_count <= 80_000, "the target stayed at plain 80%");
    }

    #[test]
    fn a_context_already_under_the_target_is_left_alone() {
        let mut c = context_with(100_000, 50_000);
        let before = c.messages.len();
        assert!(!safety_truncate_to_80(&mut c, 100_000));
        assert_eq!(c.messages.len(), before);
    }

    #[test]
    fn inflated_anchor_is_dropped_and_avoids_deep_truncation() {
        let window = 200_000;
        let mut c = context_with(window, 100_000);
        let local = c.token_count;
        let gap = 120_000;
        c.record_provider_reported_tokens(local + gap);
        assert!(
            c.effective_token_count() as f64 / window as f64 > 0.9,
            "fixture must trip the 90% floor on the inflated anchor"
        );
        let messages_before = c.messages.len();
        let dropped = safety_truncate_to_80(&mut c, window);
        assert!(
            c.provider_token_anchor.is_none(),
            "inflated anchor must be cleared before local evaluation"
        );
        assert!(
            !dropped,
            "local fill is under 80% after dropping the bad anchor"
        );
        assert_eq!(
            c.messages.len(),
            messages_before,
            "must not deep-cut messages when only the anchor was wrong"
        );
    }

    /// #805: a successful cut reports where it ENDED, not where it started.
    ///
    /// The line this replaces printed the PRE-cut percentage under the words
    /// "Hard truncation complete", so cutting 91% down to 80% logged
    /// `158718 tokens (91%)` — a success that read as a failure.
    #[test]
    fn a_cut_reports_the_post_cut_percentage() {
        let window = 100_000usize;
        let mut c = context_with(window, 92_000);
        let before_messages = c.messages.len();
        let before_tokens = c.token_count;
        let before_pct = c.effective_token_count() as f64 / window as f64 * 100.0;

        assert!(
            safety_truncate_to_80(&mut c, window),
            "the fixture must cut"
        );
        let (cut, message) =
            describe_truncation(before_messages, before_tokens, before_pct, &c, window);

        assert!(cut, "the fixture dropped messages, so the report says so");
        let after_pct = c.effective_token_count() as f64 / window as f64 * 100.0;
        assert!(
            message.contains(&format!("{after_pct:.0}%")),
            "the report must carry the post-cut percentage {after_pct:.0}%, \
             not the pre-cut {before_pct:.0}%: {message}"
        );
        assert!(
            !message.contains(&format!("({before_pct:.0}%)")),
            "the pre-cut percentage must never be presented as the result: {message}"
        );
        assert!(
            message.contains(&format!("{before_messages} -> {}", c.messages.len())),
            "and it must name the message count it moved: {message}"
        );
    }

    /// #805: a no-op must say it freed nothing, never wear the success wording.
    ///
    /// The two-message floor makes `hard_truncate_to` refuse to drop anything
    /// while the local count is still over the target, and the window is not
    /// exceeded, so `trim_to_fit` finds nothing either. That is the shape that
    /// logged "Hard truncation complete" 118 times on `359fe71b` without moving
    /// a single token.
    #[test]
    fn a_no_op_does_not_claim_a_truncation() {
        let window = 100_000usize;
        let mut c = AgentContext::new(Uuid::new_v4(), window);

        // Two messages only, and sized so the pair lands between 80% and 100%
        // of the window. Measured rather than assumed: the tokenizer decides,
        // and a fixture that guessed would pass for the wrong reason.
        let mut per_message = filler();
        while AgentContext::estimate_tokens(&per_message) * 2 <= window * 4 / 5 {
            per_message.push_str(&filler());
        }
        c.add_message(Message::user(per_message.clone()));
        c.add_message(Message::user(per_message));

        assert_eq!(
            c.messages.len(),
            2,
            "the two-message floor is the mechanism under test"
        );
        assert!(
            c.token_count > window * 4 / 5,
            "precondition: over the 80% target, or the early return fires and \
             this proves nothing (local {})",
            c.token_count
        );
        assert!(
            c.token_count <= window,
            "precondition: under the window, or trim_to_fit drops and this is \
             not the no-op shape (local {})",
            c.token_count
        );

        let before_messages = c.messages.len();
        let before_tokens = c.token_count;
        let before_pct = c.effective_token_count() as f64 / window as f64 * 100.0;
        let dropped = safety_truncate_to_80(&mut c, window);
        let (cut, message) =
            describe_truncation(before_messages, before_tokens, before_pct, &c, window);

        assert!(!dropped, "the two-message floor must block the cut");
        assert_eq!(
            c.messages.len(),
            before_messages,
            "and nothing else may drop them either, or this is not the no-op shape"
        );
        assert!(
            !cut,
            "nothing was dropped, so the report must not claim a cut"
        );
        assert!(
            message.contains("freed nothing"),
            "a no-op must say so plainly: {message}"
        );
        assert!(
            !message.contains("Hard truncation cut"),
            "a no-op must not wear the success wording: {message}"
        );
    }
    // ── #996: the head-chunk planner ──────────────────────────────────────

    use crate::brain::provider::{ContentBlock, Role};

    /// A text message of a known shape, so the planner's arithmetic can be
    /// written against `estimate_tokens_static` instead of a guessed size.
    fn text_msg(role: Role, chars: usize) -> Message {
        let text = "x".repeat(chars);
        match role {
            Role::Assistant => Message::assistant(text),
            _ => Message::user(text),
        }
    }

    fn tokens_of(messages: &[Message]) -> usize {
        messages
            .iter()
            .map(AgentContext::estimate_tokens_static)
            .sum()
    }

    #[test]
    fn a_ten_message_window_plans_the_head_that_fits() {
        let messages: Vec<Message> = (0..10).map(|_| text_msg(Role::User, 4_000)).collect();
        // Exactly the first four messages' worth of input: the fifth must not
        // fit, so the boundary is where the budget says it is.
        let max_input = tokens_of(&messages[..4]);

        let count = plan_head_chunk(&messages, 1_000_000, max_input, "");

        assert_eq!(count, 4, "the first four messages are the ones that fit");
        assert!(
            tokens_of(&messages[..count]) <= max_input,
            "the summarised span must never exceed the summariser's input budget"
        );
        assert!(
            tokens_of(&messages[..count + 1]) > max_input,
            "and it must be maximal: the next message would not have fitted"
        );
    }

    #[test]
    fn a_boundary_that_would_orphan_a_tool_result_retreats() {
        // m0 text, m1 assistant(tool_use), m2 user(tool_result). The budget
        // stops after m1, which would leave the kept tail opening with m2 — a
        // tool_result whose tool_use was cut. The planner must retreat to 1,
        // never advance to 3 (that would push the span past `max_input`).
        let messages = vec![
            text_msg(Role::User, 10_000),
            Message {
                role: Role::Assistant,
                content: vec![ContentBlock::ToolUse {
                    id: "call_1".to_string(),
                    name: "bash".to_string(),
                    input: serde_json::json!({ "command": "ls" }),
                }],
                kind: None,
            },
            Message {
                role: Role::User,
                content: vec![ContentBlock::ToolResult {
                    tool_use_id: "call_1".to_string(),
                    content: "x".repeat(2_000),
                    is_error: None,
                }],
                kind: None,
            },
        ]
        .into_iter()
        .chain((0..7).map(|_| text_msg(Role::User, 2_000)))
        .collect::<Vec<Message>>();
        let max_input = tokens_of(&messages[..2]);

        assert!(
            AgentContext::is_orphaned_tool_result_msg(&messages[2]),
            "the fixture's naive boundary must land on the orphan, or it proves nothing"
        );

        let count = plan_head_chunk(&messages, 1_000_000, max_input, "");

        assert_eq!(count, 1, "the boundary retreats past the orphan");
        assert!(
            !AgentContext::is_orphaned_tool_result_msg(&messages[count]),
            "the kept tail must not open with a tool_result whose tool_use was cut"
        );
        assert!(
            tokens_of(&messages[..count]) <= max_input,
            "retreating, not advancing, is what keeps the span inside the budget"
        );
    }

    #[test]
    fn a_first_message_over_the_budget_plans_nothing() {
        let messages: Vec<Message> = (0..4).map(|_| text_msg(Role::User, 20_000)).collect();

        assert_eq!(
            plan_head_chunk(&messages, 1_000_000, 100, ""),
            0,
            "a window whose first message cannot fit cannot be head-cut"
        );
    }

    #[test]
    fn a_chunk_under_the_document_floor_plans_nothing() {
        // Eight small messages: they fit the input budget and leave a
        // two-message tail, but the span is under the 1,000-token floor — less
        // than a document costs to re-send on every later turn, so the cut
        // would be net-additive.
        let messages: Vec<Message> = (0..10).map(|_| text_msg(Role::User, 60)).collect();
        let max_input = tokens_of(&messages[..8]);
        assert!(
            tokens_of(&messages[..8]) < COMPACTION_MIN_INPUT_TOKENS,
            "the fixture must sit under the floor, or it proves nothing"
        );

        assert_eq!(plan_head_chunk(&messages, 1_000_000, max_input, ""), 0);
    }

    #[test]
    fn a_chunk_that_would_eat_the_whole_tail_plans_nothing() {
        let messages: Vec<Message> = (0..4).map(|_| text_msg(Role::User, 2_000)).collect();

        assert_eq!(
            plan_head_chunk(&messages, 1_000_000, 1_000_000, ""),
            0,
            "fewer than MIN_TAIL_MESSAGES must survive the cut"
        );
    }
}
