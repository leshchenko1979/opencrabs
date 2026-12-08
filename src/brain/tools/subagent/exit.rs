//! Why a child's turn ended — the ONE classifier both run loops ask (#1164).
//!
//! A child's exit block has to tell three things apart, and before this module
//! each loop spelled the answer itself:
//!
//! * the token never fired — the loop's own outcome stands (`Ok` completed,
//!   `Err` failed);
//! * the token fired because the PARENT stopped the child;
//! * the token fired because the DAEMON is going down under it.
//!
//! A `CancellationToken` carries no reason, so the shutdown FLAG is the only
//! discriminator (`shutdown::is_shutting_down`), and reading it at three call
//! sites is how the two loops drifted: `spawn.rs` had all three cases,
//! `resume.rs` had two and sent the shutdown cut down its "genuine failure"
//! arm — writing a terminal `Failed` over a child that was merely cut off.
//!
//! That state is exactly what the revive lookup refuses
//! (`WorkStatus::is_revivable_agent` excludes `Completed | Failed |
//! Cancelled`), so the next boot found no record for a child sitting on disk
//! and resumed it on the MAIN service — #1160's hazard by another route.
//! Measured live 2026-12-02 on child `3b5a7b35`: `resume.rs:263 resumed and
//! failed: Cancelled` at 02:05:46.737, the same instant the record's
//! `finish.completed_at` was stamped, `state: "Failed"`.
//!
//! So the classification lives here once. Each loop still writes its own arm —
//! the writes differ (the spawn loop settles a worktree, the resume loop does
//! not) and a shared "settle" function would have to grow a flag per
//! difference — but the QUESTION is asked in one place, and
//! [`TurnExit::leaves_state`] states the answer the record must carry.
//! `exit_state_test` pins that mapping against `WorkStatus::is_revivable_agent`
//! on real records, so the writer and the lookup cannot drift apart again.

use tokio_util::sync::CancellationToken;

use crate::brain::agent::service::shutdown;
#[cfg(test)]
use crate::brain::agent::service::work_status::WorkState;

/// Why a child's turn ended, as far as the exit block is concerned.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TurnExit {
    /// The token never fired. The loop's own result is the truth: an `Ok`
    /// round completed, an `Err` round failed for its own reason.
    NotCancelled,
    /// The parent stopped this child. The work is abandoned by decision, so
    /// the record must say `Cancelled` and nothing is pushed — the parent is
    /// not waiting on a report about work it chose to drop (#924).
    Stopped,
    /// The daemon is going down under this child (#1086). The record must say
    /// `Interrupted`: nothing about the work is decided, and the next boot's
    /// revive is what picks it up.
    CutOff,
}

impl TurnExit {
    /// Classify a turn from its cancel token and the shutdown flag.
    ///
    /// The order is the whole content of the function: a token that never fired
    /// is never a stop, and a fired token during a shutdown is never the
    /// parent's decision — `drain_and_release` raises the flag BEFORE it cancels
    /// a single child for exactly this reason (`shutdown.rs:30-45`).
    pub(crate) fn classify(token: &CancellationToken) -> Self {
        if !token.is_cancelled() {
            Self::NotCancelled
        } else if shutdown::is_shutting_down() {
            Self::CutOff
        } else {
            Self::Stopped
        }
    }

    /// Whether a cancelled token means the PARENT stopped this child, as opposed
    /// to the daemon going down under it (#924).
    ///
    /// A thin, named read of [`Self::classify`] — not a second spelling of the
    /// same three-way question. It lives HERE, beside the classifier, because
    /// the run loop and both adapters ask it, and a helper for the ONE loop
    /// living inside the spawn adapter is the same divergence one layer down
    /// that #1204 exists to remove.
    pub(crate) fn is_deliberate_stop(token: &CancellationToken) -> bool {
        matches!(Self::classify(token), Self::Stopped)
    }

    /// The durable state this exit must leave behind, or `None` when the
    /// loop's own result already decides it.
    ///
    /// `None` is not "nothing is written": a `NotCancelled` round still writes
    /// `Completed` or `Failed` from its outcome. It means this classifier has
    /// no opinion on it, and the caller's existing terminal write stands.
    ///
    /// Test-only on purpose. The production loops match on the variant
    /// directly, because their arms differ in more than the state they write
    /// (the spawn loop settles a worktree, the resume loop does not). This
    /// method exists so the CONTRACT — variant → state → revivable — can be
    /// asserted against real records in `exit_state_test`, which is what keeps
    /// the writer and the revive lookup from drifting apart a third time.
    #[cfg(test)]
    pub(crate) fn leaves_state(self) -> Option<WorkState> {
        match self {
            Self::NotCancelled => None,
            Self::Stopped => Some(WorkState::Cancelled),
            Self::CutOff => Some(WorkState::Interrupted),
        }
    }
}
