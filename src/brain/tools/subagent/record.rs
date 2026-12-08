//! The single writer for a sub-agent's state (#862 step 10).
//!
//! A child's state lives in two stores — the in-memory roster and the on-disk
//! record — and before this module every transition was two hand-written calls
//! at the call site, in an order only a comment recorded. A missed pair left
//! the stores disagreeing, and the disk record is what a restarted process
//! rehydrates from, so the disagreement outlived the process that caused it.
//!
//! Every transition now goes through here. The order is fixed and deliberate:
//! **disk first, then roster.** The disk record is the rehydration authority
//! (`WorkStatus::read` is how boot recovery learns anything at all), so a crash
//! between the two writes leaves the durable copy correct and the volatile one
//! rebuildable — the reverse order would leave the durable copy permanently
//! stale.
//!
//! A disk write failure is logged and never aborts the transition: a child that
//! finished must not read as unfinished because a file could not be written,
//! and the roster is still the live truth for every running process.
//!
//! ## Why the disk halves are `pub(super)`
//!
//! Three callers move the roster themselves and must not have it moved twice:
//! the panic guard (roster under one lock via `mark_failed_if_unfinished`, so a
//! racing completion cannot be clobbered), the cancelled half of that guard
//! (roster already moved by `cancel()`), and the shutdown drain (roster already
//! set to `Cancelled` in its own pass). Each calls the matching `*_on_disk` half
//! directly. Boot reconcile is the fourth: it has no manager at all and passes
//! the record it already read and mtime-validated, via [`mark_interrupted_status`].
//!
//! The point of the halves is that **no disk write lives outside this module** —
//! the criterion this module exists to satisfy.

use super::manager::SubAgentManager;
use crate::brain::agent::service::work_status::{ChildEvidence, WorkState, WorkStatus};

/// Stamp what the harness observed on this round's record (#1205).
///
/// Called by the run loop's exit block BEFORE the terminal transition, for both
/// entry paths and all four exits. It is its own write rather than an argument
/// to the terminal writer because `mark_completed_on_disk` SKIPS a record that
/// already reads `Completed` — an evidence stamp folded into that write would
/// be lost on exactly the path where the round had already settled.
///
/// Best-effort, like every other disk write here: a child that finished must not
/// read as unfinished because one file could not be written, and the evidence is
/// an observation, not the outcome.
pub(super) fn stamp_evidence(id: &str, evidence: ChildEvidence) {
    if let Some(mut status) = WorkStatus::read(id)
        && let Err(e) = status.stamp_evidence(evidence)
    {
        tracing::warn!(
            target: "subagent",
            "Sub-agent {id} finished but its evidence could not be written, so the record will \
             describe the outcome without it: {e}"
        );
    }
}

/// The disk half of a `Running` write.
///
/// Skipped when the record has already reached a terminal state: overwriting a
/// true outcome with `Running` would replace what happened with a lie.
pub(super) fn mark_running_on_disk(id: &str) {
    if let Some(mut status) = WorkStatus::read(id)
        && !status.state.is_terminal()
        && let Err(e) = status.mark_running()
    {
        tracing::error!(
            target: "subagent",
            "Sub-agent {id} could not be marked running on disk, so it will keep reading as its \
             previous state: {e}"
        );
    }
}

/// The disk half of an `AwaitingInput` write — the parked state a gated round
/// (approval prompt or iteration cap) leaves the child in.
pub(super) fn mark_awaiting_input_on_disk(id: &str) {
    if let Some(mut status) = WorkStatus::read(id)
        && let Err(e) = status.mark_awaiting_input()
    {
        tracing::error!(
            target: "subagent",
            "Sub-agent {id} could not be marked awaiting-input on disk, so it will keep reading \
             as running: {e}"
        );
    }
}

/// The disk half of a terminal `Completed` write, shared by [`mark_completed`]
/// and [`SubAgentManager::complete_and_deliver`] — the latter owns its own
/// roster transition (it needs the should-push `bool` from under the same
/// lock), so it calls this instead of [`mark_completed`] to avoid taking that
/// lock twice.
///
/// Skipped when the record already reads `Completed` (the transition is
/// idempotent and a second write would only re-serialize the same state) and
/// skipped when no record exists at all — a legacy spawner may never have
/// written one, and inventing a file would make it visible to every disk-based
/// surface as an agent it never was.
pub(super) fn mark_completed_on_disk(id: &str, output: &str) {
    if let Some(mut status) = WorkStatus::read(id)
        && status.state != WorkState::Completed
        && let Err(e) = status.mark_completed(output.to_string())
    {
        tracing::error!(
            target: "subagent",
            "Sub-agent {id} completed but its status could not be written, so it will keep \
             reading as unfinished on disk: {e}"
        );
    }
}

/// The disk half of a `Failed` write. The panic guard needs the roster half to
/// happen under its own lock (`mark_failed_if_unfinished`), so it takes the
/// file from here and the roster from the manager.
pub(super) fn mark_failed_on_disk(id: &str, error: &str) {
    if let Some(mut status) = WorkStatus::read(id)
        && let Err(e) = status.mark_failed(error.to_string())
    {
        tracing::error!(
            target: "subagent",
            "Sub-agent {id} failed but its failure status could not be written, so it will keep \
             reading as running: {e}"
        );
    }
}

/// The disk half of a `Cancelled` write. The deliberate-stop paths have already
/// moved the roster, so they take only the file from here.
pub(super) fn mark_cancelled_on_disk(id: &str) {
    if let Some(mut status) = WorkStatus::read(id)
        && let Err(e) = status.mark_cancelled()
    {
        tracing::error!(
            target: "subagent",
            "Sub-agent {id} was stopped but its cancelled status could not be written, so it \
             will keep reading as running: {e}"
        );
    }
}

/// The disk half of an `Interrupted` write, for a caller holding a `WorkStatus`
/// it has already read and validated. Boot reconcile is the only such caller:
/// it re-reads each record, checks the mtime has not moved since that read (a
/// child revived mid-pass must not be clobbered, #1081), and only then writes —
/// so it passes the validated record here rather than letting a fresh
/// `WorkStatus::read` reopen the window the mtime check just closed.
pub(super) fn mark_interrupted_status(status: &mut WorkStatus) {
    if let Err(e) = status.mark_interrupted() {
        tracing::error!(
            target: "subagent",
            "Sub-agent {} was interrupted by a restart but its status could not be updated, so \
             it will keep reading as running: {e}",
            status.id
        );
    }
}

/// The disk half of an `Interrupted` write for a caller holding only an id.
///
/// Skipped when the record is already terminal, on the same reasoning as
/// [`mark_running_on_disk`]. The shutdown drain uses this: it has already set
/// the roster to `Cancelled` in its own pass and needs only the durable copy.
///
/// Returns the record it stamped, or `None` when there was nothing to correct
/// (#1141). The shutdown drain counts the `Some`s as `interrupted` and queues an
/// interruption report for each, so it needs the RECORD rather than a bare
/// `bool`: the report is keyed by the child's id and carries the child's label,
/// and a second `WorkStatus::read` at the call site would reopen the window this
/// writer just closed — a child that settled in between would be reported as cut
/// off by the shutdown.
pub(super) fn mark_interrupted_on_disk(id: &str) -> Option<WorkStatus> {
    let Some(mut status) = WorkStatus::read(id) else {
        // No record on disk: a child that never got as far as writing one, or
        // a manager entry created outside a spawn. Nothing to correct.
        return None;
    };
    if status.state.is_terminal() {
        return None;
    }
    match status.mark_interrupted() {
        Ok(()) => Some(status),
        Err(e) => {
            tracing::error!(
                target: "subagent",
                "Sub-agent {id} was cut off by shutdown but its interrupted status could not be \
                 written, so it will keep reading as running: {e}"
            );
            None
        }
    }
}

/// The disk half of a `Failed` write, gated on the record still being
/// unfinished and reporting whether it wrote.
///
/// [`mark_failed_on_disk`] carries no terminal guard because its paired roster
/// call (`mark_failed_if_unfinished`) owns that decision under the roster lock.
/// The panic guard needs the same gate on the FILE half — its two stores are
/// settled independently, so it cannot borrow the roster's verdict — and it
/// counts what it settled, hence the `bool`.
pub(super) fn mark_failed_on_disk_if_unfinished(id: &str, error: &str) -> bool {
    let Some(mut status) = WorkStatus::read(id) else {
        tracing::warn!(
            target: "subagent",
            "Sub-agent {id} panicked but has no status record to settle"
        );
        return false;
    };
    if status.state.is_terminal() {
        return false;
    }
    match status.mark_failed(error.to_string()) {
        Ok(()) => true,
        Err(e) => {
            tracing::error!(
                target: "subagent",
                "Sub-agent {id} panicked and its failure status could not be written, so it will \
                 keep reading as running until the next boot reconcile: {e}"
            );
            false
        }
    }
}

/// The disk half of a `Cancelled` write, gated on the record still being
/// unfinished and reporting whether it wrote.
///
/// The `Cancelled` half of the panic guard: the child was stopped by its
/// parent and then panicked on its way out. The roster was already moved by
/// `manager.cancel()`, so only the file is settled here — and only when it
/// still reads as unfinished, since a terminal record is the truth and
/// overwriting it would replace a real outcome with a second one.
pub(super) fn mark_cancelled_on_disk_if_unfinished(id: &str) -> bool {
    let Some(mut status) = WorkStatus::read(id) else {
        return false;
    };
    if status.state.is_terminal() {
        return false;
    }
    match status.mark_cancelled() {
        Ok(()) => true,
        Err(e) => {
            tracing::error!(
                target: "subagent",
                "Sub-agent {id} was stopped and panicked; its cancelled status could not be \
                 written, so it will keep reading as running: {e}"
            );
            false
        }
    }
}

/// Transition the child to `Running` in both stores.
///
/// The roster call is unconditional — it only moves an `AwaitingInput` entry
/// back to `Running` and is a no-op otherwise.
pub(super) fn mark_running(manager: &SubAgentManager, id: &str) {
    mark_running_on_disk(id);
    manager.mark_running_again(id);
}

/// Transition the child to `AwaitingInput` in both stores.
pub(super) fn mark_awaiting_input(manager: &SubAgentManager, id: &str) {
    mark_awaiting_input_on_disk(id);
    manager.mark_awaiting_input(id);
}

/// Transition the child to `Completed` in both stores.
///
/// The roster call returns a should-push `bool`; it is discarded here, because
/// the push decision belongs to the caller. `complete_and_deliver` is that
/// caller, and it takes the value from its own roster transition — under the
/// same lock — which is why it uses [`mark_completed_on_disk`] for the file
/// half instead of this function.
pub(super) fn mark_completed(manager: &SubAgentManager, id: &str, output: String) {
    mark_completed_on_disk(id, &output);
    let _ = manager.mark_completed(id, output);
}

/// Transition the child to `Failed` in both stores and return whether the
/// failure should be pushed into the parent session.
pub(super) fn mark_failed(manager: &SubAgentManager, id: &str, error: String) -> bool {
    mark_failed_on_disk(id, &error);
    manager.mark_failed(id, error)
}

/// Transition the child to `Cancelled` in both stores.
///
/// `cancel` is the manager's only roster-side terminal transition: it moves the
/// entry to `Cancelled` and releases its token. The deliberate-stop paths that
/// call this have already run it, so the roster half is a no-op there; it is
/// kept so a caller that has NOT yet cancelled still settles the roster.
pub(super) fn mark_cancelled(manager: &SubAgentManager, id: &str) {
    mark_cancelled_on_disk(id);
    let _ = manager.cancel(id);
}

/// Settle a child the daemon shutdown cut off: `Interrupted` in both stores,
/// then the durable interruption report (#1141).
///
/// This is the whole of a `TurnExit::CutOff` settlement, and it is here — not
/// at either call site — because `spawn.rs` and `resume.rs` both need it and
/// the two run loops have already drifted once on exactly this state (#1164:
/// the resume loop wrote `Failed`). A second copy of the sequence is a second
/// chance to get the state wrong, and the state is load-bearing: it is what
/// `WorkStatus::is_revivable_agent` reads when the next boot decides whether to
/// revive the child.
///
/// The report is what makes the terminal state survivable. `Interrupted` is
/// terminal, so the boot reconcile pass (`!state.is_terminal()`) will never
/// select this record and nothing else would tell the parent — measured on the
/// host that filed #1141, 55 restart notices in one session and ZERO naming a
/// sub-agent. `queue_shutdown_interruption` is keyed by the agent id, so a
/// drain that also tries to report this child writes the SAME row rather than a
/// second notice, and #1154's hold suppresses it entirely while a revive is
/// owed.
///
/// `fallback` is the caller's own copy of the record, used only when the
/// post-write re-read fails: a report from a slightly stale copy still beats
/// silence, and the local copy is stale by at most the one write this function
/// just made.
pub(crate) async fn mark_interrupted_and_report(
    manager: &SubAgentManager,
    id: &str,
    fallback: Option<&WorkStatus>,
) {
    let stamped = mark_interrupted_on_disk(id);
    // Roster half: `cancel` is idempotent, so a state the shutdown drain
    // already set is left alone.
    let _ = manager.cancel(id);
    let record = stamped.or_else(|| fallback.cloned());
    match record {
        Some(record) => {
            crate::brain::agent::service::restart_recovery::queue_shutdown_interruption(&record)
                .await;
        }
        None => tracing::warn!(
            target: "subagent",
            "Sub-agent {id} was cut off by shutdown and has no status record to report from; \
             the parent will not be told"
        ),
    }
}
