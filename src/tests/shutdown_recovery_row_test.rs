//! A turn cancelled by shutdown keeps its recovery row (#1462).
//!
//! Reported: a turn in flight during a manual restart was never resumed, while
//! non-CLI sessions with work in flight came back fine.
//!
//! Mechanism: quitting with Ctrl+C twice cancels the in-flight token *before*
//! setting `should_quit` (`tui/app/state.rs`). The cancelled turn then unwound
//! through the normal return path in `run_tool_loop` and deleted its own
//! `pending_requests` row, so the next boot had nothing to resume. Confirmed in
//! the logs of the reported incident:
//!
//! ```text
//! 00:05:12.960  Stream cancelled by user      (the generic message for ANY
//!                                              token fire, not proof of a
//!                                              deliberate stop)
//! 00:05:12.960  Stream aborted by cancellation (token fired during call)
//! 00:05:16.027  OpenCrabs debug logging enabled  ← the relaunch
//! 00:05:19.369  Found 1 interrupted request(s)   ← a DIFFERENT session
//! ```
//!
//! The distinction that matters is *why* the token fired. Both a deliberate
//! stop and a shutdown surface as `AgentError::Cancelled`, and
//! `CancellationToken` carries no reason, so the shutdown paths raise a flag
//! before cancelling and the decision reads it.

use crate::brain::agent::error::AgentError;
use crate::brain::agent::service::shutdown;

/// Guard so a case cannot leak the process-global flag into its neighbours.
///
/// The lock itself lives in `shutdown`, beside the flag: #924 added a SECOND
/// module that exercises it (`is_deliberate_stop`), and a per-module lock would
/// not exclude the two sets from each other — the flag is one `AtomicBool` for
/// the whole test binary, so one module's reset would land inside the other's
/// assertion. Same failure this module already found the hard way, one level up.
fn with_clean_flag<T>(f: impl FnOnce() -> T) -> T {
    let _guard = shutdown::test_guard();
    shutdown::reset_for_test();
    let out = f();
    shutdown::reset_for_test();
    out
}

#[test]
fn a_turn_cancelled_by_shutdown_keeps_its_row() {
    with_clean_flag(|| {
        shutdown::mark_shutting_down();
        let cancelled: Result<(), AgentError> = Err(AgentError::Cancelled);
        assert!(
            shutdown::keeps_recovery_row(&cancelled),
            "the row must survive a shutdown cancellation, or the next boot has \
             nothing to resume — this is the #1462 data loss"
        );
    });
}

#[test]
fn a_user_stop_still_deletes_the_row() {
    with_clean_flag(|| {
        // No shutdown: Esc twice, /stop, /discard, a stop word.
        let cancelled: Result<(), AgentError> = Err(AgentError::Cancelled);
        assert!(
            !shutdown::keeps_recovery_row(&cancelled),
            "a deliberately stopped turn must NOT be resumed; the user abandoned it"
        );
    });
}

#[test]
fn a_turn_that_finished_during_shutdown_still_deletes_its_row() {
    with_clean_flag(|| {
        shutdown::mark_shutting_down();
        let finished: Result<(), AgentError> = Ok(());
        assert!(
            !shutdown::keeps_recovery_row(&finished),
            "a turn that completed must never keep its row, even mid-shutdown, or \
             the next boot replays work that was already answered"
        );
    });
}

#[test]
fn other_failures_during_shutdown_do_not_keep_the_row() {
    with_clean_flag(|| {
        shutdown::mark_shutting_down();
        let failed: Result<(), AgentError> = Err(AgentError::SessionNotFound(uuid::Uuid::nil()));
        assert!(
            !shutdown::keeps_recovery_row(&failed),
            "only a cancellation is resumable; other errors would replay a turn \
             that failed for its own reasons"
        );
    });
}

// ── #1152: the synthesis arm must not swallow a shutdown cancel ──────────

/// The defect: the loop broke on a cancel, `final_response` was `None`, the
/// accumulated text made the synthesised-partial arm produce an `Ok`, and the
/// cleanup above then read `Ok` as "the turn finished" and deleted the row.
/// Measured on the live box 2026-12-01 04:48:07 — a sub-agent killed by the
/// shutdown drain logged "Synthesizing partial response from 21 chars", its
/// status was stamped `Interrupted`, and boot at 04:50:03 found zero
/// `origin=subagent` rows to revive.
#[test]
fn a_shutdown_cancel_beats_the_synthesised_partial() {
    with_clean_flag(|| {
        shutdown::mark_shutting_down();
        assert!(
            shutdown::cancel_beats_synthesis(false, 21, true),
            "a shutdown-cancelled turn with accumulated text must return Cancelled, \
             not a synthesised Ok — the Ok deletes the recovery row (#1152)"
        );
    });
}

/// The other half of the same discriminator. A deliberate stop cancels too, and
/// there the partial must still be delivered with its row deleted.
#[test]
fn a_user_stop_still_synthesises_its_partial() {
    with_clean_flag(|| {
        // No shutdown raised: Esc twice, /stop, /discard, a stop word.
        assert!(
            !shutdown::cancel_beats_synthesis(false, 21, true),
            "without the shutdown flag this is an abandoned turn: deliver the \
             partial and delete the row"
        );
    });
}

/// A turn that reached a real response was not cancelled, whatever the token
/// says by the time the cleanup runs — it must synthesise nothing and keep
/// nothing, or the next boot replays work that was already answered.
#[test]
fn a_finished_turn_is_never_short_circuited() {
    with_clean_flag(|| {
        shutdown::mark_shutting_down();
        assert!(!shutdown::cancel_beats_synthesis(true, 500, true));
        assert!(!shutdown::cancel_beats_synthesis(false, 0, true));
        assert!(!shutdown::cancel_beats_synthesis(false, 21, false));
    });
}

/// The wiring, in the same shape as `the_delete_is_guarded_by_the_shutdown_decision`:
/// the predicate could be perfect and still never be called.
#[test]
fn the_tool_loop_asks_the_predicate_before_synthesising() {
    let call_at = TOOL_LOOP_SRC
        .find("super::shutdown::cancel_beats_synthesis(")
        .expect("the tool loop must ask whether a cancel beats the synthesised partial (#1152)");
    let synth_at = TOOL_LOOP_SRC
        .find("Synthesizing partial response from")
        .expect("the synthesis arm is gone — this guard now guards nothing");

    assert!(
        call_at < synth_at,
        "the check must run BEFORE the synthesised partial: after it, the turn is \
         already an Ok and the recovery row is already forfeit (#1152)"
    );
}

#[test]
fn the_flag_starts_down_and_latches() {
    with_clean_flag(|| {
        assert!(!shutdown::is_shutting_down(), "must start down");
        shutdown::mark_shutting_down();
        assert!(shutdown::is_shutting_down(), "must latch once raised");
    });
}

// ── wiring: the flag has to be raised BEFORE the cancel ──────────────────

const STATE_SRC: &str = include_str!("../tui/app/state.rs");
const TOOL_LOOP_SRC: &str = include_str!("../brain/agent/service/tool_loop.rs");

/// The unit cases above prove the decision is correct; this proves the delete
/// actually asks it. Without this, `keeps_recovery_row` could be perfect and
/// still never consulted — which is exactly what the original bug was.
#[test]
fn the_delete_is_guarded_by_the_shutdown_decision() {
    assert!(
        TOOL_LOOP_SRC
            .contains("let cancelled_by_shutdown = super::shutdown::keeps_recovery_row(&result);"),
        "the recovery-row decision must be taken from shutdown::keeps_recovery_row; \
         a hardcoded value or an inline match silently reintroduces #1462"
    );

    let block = TOOL_LOOP_SRC
        .split("let cancelled_by_shutdown =")
        .nth(1)
        .expect("the shutdown decision is gone from the cleanup path");
    let block = &block[..block
        .find("Failed to clean up pending request")
        .unwrap_or(block.len())];

    assert!(
        block.contains("&& !cancelled_by_shutdown"),
        "the delete must be skipped when the turn was cancelled by shutdown; \
         without this guard the row is destroyed and the next boot has nothing \
         to resume (#1462)"
    );
}

#[test]
fn ctrl_c_quit_raises_the_flag_before_cancelling() {
    let block = STATE_SRC
        .split("// Second Ctrl+C within window — quit")
        .nth(1)
        .expect("the Ctrl+C quit path is gone");
    let block = &block[..block.find("should_quit = true").unwrap_or(block.len())];

    let flag_at = block
        .find("mark_shutting_down()")
        .expect("the Ctrl+C quit path must raise the shutdown flag (#1462)");
    let cancel_at = block
        .find("token.cancel()")
        .expect("the Ctrl+C quit path still cancels the in-flight token");

    assert!(
        flag_at < cancel_at,
        "the flag must be raised BEFORE the cancel; raising it afterwards races \
         the unwinding turn, which may already have deleted its row"
    );
}
