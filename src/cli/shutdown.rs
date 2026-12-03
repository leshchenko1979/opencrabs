//! The daemon's shutdown path (#1086).
//!
//! Before this module the daemon installed `tokio::signal::ctrl_c()` and
//! nothing else, which is **SIGINT only**. `systemctl --user restart` sends
//! **SIGTERM**, so the process took the kernel's default action and died
//! instantly, mid-tool:
//!
//! * no live child was cancelled, so every one of them was killed inside
//!   whatever tool call it happened to be in;
//! * no `JoinHandle` was ever collected — `take_join_handle` had no production
//!   caller at all — so nothing waited for a child to reach a clean stop;
//! * the terminal status write in a child's own exit block never ran, so its
//!   status file stayed `Running` forever and the next boot's reconcile had to
//!   infer `Interrupted` from a dead process.
//!
//! The drain is ordered, and the order is the point: raise the shutdown flag
//! **before** cancelling (a cancellation that arrives with the flag still clear
//! is indistinguishable from a user stop, and the tool loop deletes the
//! recovery row of a turn it believes was abandoned — #481), then cancel, then
//! wait within a bound, then record, then take the detached runs down, then
//! release the profile locks **last** so a replacement process cannot claim the
//! profile while this one still has children unwinding.

use std::sync::Arc;
use std::time::Duration;

use crate::brain::agent::service::background_tasks::{BackgroundTaskManager, KillOutcome};
use crate::brain::tools::subagent::{DrainOutcome, SubAgentManager};

/// Which signal asked this process to stop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopSignal {
    /// `SIGTERM` — what `systemctl stop` / `restart` sends.
    Terminate,
    /// `SIGINT` — Ctrl+C, or a `kill -2`.
    Interrupt,
}

impl StopSignal {
    /// Name for the log line and the shutdown notice.
    pub fn as_str(self) -> &'static str {
        match self {
            StopSignal::Terminate => "SIGTERM",
            StopSignal::Interrupt => "SIGINT",
        }
    }
}

/// Wait for a request to stop: `SIGTERM` **or** `SIGINT` on unix.
///
/// Both are handled because they mean the same thing to the operator and only
/// one of them was ever caught. `signal()` is used rather than `ctrl_c()` even
/// for SIGINT: the two arms then come from the same mechanism, so there is no
/// chance of the SIGINT arm silently swallowing an error the SIGTERM arm would
/// have reported.
///
/// Registration happens when this future is FIRST POLLED, which is why the
/// caller awaits it directly rather than spawning it — a handler installed late
/// leaves a window where `systemctl restart` still kills the process outright.
///
/// A registration failure is logged and that arm is dropped, not propagated:
/// losing SIGTERM handling degrades to the old behaviour (the process dies),
/// while refusing to run the daemon at all would be a worse trade for a signal
/// that is only needed at exit.
#[cfg(unix)]
pub async fn wait_for_stop_signal() -> StopSignal {
    use tokio::signal::unix::{SignalKind, signal};

    let mut terminate = match signal(SignalKind::terminate()) {
        Ok(s) => Some(s),
        Err(e) => {
            tracing::error!(
                "Could not install a SIGTERM handler ({e}); a service restart will kill live \
                 sub-agents mid-tool with no terminal write"
            );
            None
        }
    };
    let mut interrupt = match signal(SignalKind::interrupt()) {
        Ok(s) => Some(s),
        Err(e) => {
            tracing::error!("Could not install a SIGINT handler ({e})");
            None
        }
    };

    // `select!` over `Option`s: an arm whose handler failed to install is
    // replaced by a future that never resolves, so the surviving arm still
    // works instead of the whole wait erroring out.
    tokio::select! {
        _ = async {
            match terminate.as_mut() {
                Some(sig) => { sig.recv().await; }
                None => std::future::pending::<()>().await,
            }
        } => StopSignal::Terminate,
        _ = async {
            match interrupt.as_mut() {
                Some(sig) => { sig.recv().await; }
                None => std::future::pending::<()>().await,
            }
        } => StopSignal::Interrupt,
    }
}

/// Non-unix fallback: Ctrl+C is the only portable stop request.
#[cfg(not(unix))]
pub async fn wait_for_stop_signal() -> StopSignal {
    let _ = tokio::signal::ctrl_c().await;
    StopSignal::Interrupt
}

/// The full ordered shutdown sequence, after a stop signal has arrived.
///
/// Steps, in this order and for these reasons:
///
/// 1. **Raise the shutdown flag** (`mark_shutting_down`) — before any cancel, so
///    a child's exit block reads "the process is going down" instead of "my
///    parent stopped me", and the tool loop keeps recovery rows it would
///    otherwise delete (#481, #1462).
/// 2. **Drain the children** — cancel, bounded wait, terminal records. See
///    [`SubAgentManager::drain_for_shutdown`]. With no live children this is a
///    single lock read and an immediate return: no sleep, no log line, no disk.
/// 3. **Take the detached runs down** (#1173) — SIGTERM each run's `setsid`
///    group, one bounded wait against a single absolute deadline, SIGKILL the
///    survivors, and a terminal record per run through the same
///    `write_finish` path the completion uses. This step is HERE, after the
///    sub-agents and before the locks, for two reasons: a detached run is a
///    sibling unit in its own transient scope, so no stop of this unit reaches
///    it and nothing in systemd reaps it once the process exits; and a run
///    still in the roster is a run this process owns, which stops being true
///    the moment the profile is released.
/// 4. **Release the profile locks** — last, because a replacement process that
///    claims the profile while children are still unwinding would start a
///    second set of children over the same session rows.
///
/// Returns the drain outcome for callers that want the counts. The drain logs
/// its own single-line summary when it had live children, so a caller that
/// ignores this return value loses nothing and duplicates nothing; with an
/// empty roster it logs nothing at all. The run kill logs its own line under
/// the same rule, and its counts are returned in [`KillOutcome`].
pub async fn drain_and_release(
    manager: Option<&Arc<SubAgentManager>>,
    background: Option<&[Arc<BackgroundTaskManager>]>,
    drain_deadline: Duration,
    kill_grace: Duration,
) -> (DrainOutcome, KillOutcome) {
    // Step 1.
    crate::brain::agent::service::shutdown::mark_shutting_down();

    // Step 2.
    let outcome = match manager {
        Some(mgr) => mgr.drain_for_shutdown(drain_deadline).await,
        // No manager was wired (a very early failure, or a build path that
        // never registers sub-agent tools). Nothing to drain; the flag is
        // still raised, which is what the tool loop and the child exit block
        // read.
        None => DrainOutcome::default(),
    };

    // Step 3 (#1173). `None` here is a build path with no background
    // manager — a daemon whose surface never wired an enqueue route — and it
    // means no run was ever handed over, so there is nothing to take down.
    //
    // EVERY manager, not the one the caller happens to hold: a daemon holds one
    // per service, and a run started from a channel (Telegram, Discord) lives on
    // that channel's `Arc`. Draining only the TUI/daemon manager left exactly
    // those runs alive across a restart — measured 2026-12-03: three runs
    // recorded `Signalled { Restart }` and a fourth, started from Telegram, was
    // still running after the bounce with no finish record at all.
    let kill = match background {
        Some(passed) => drain_every_manager(passed, kill_grace).await,
        None => KillOutcome::default(),
    };

    // Step 4.
    crate::config::profile::release_all_locks();

    (outcome, kill)
}

/// The manager list the shutdown kill walks: the process-wide registry, plus an
/// explicitly passed manager the registry does not know about.
///
/// Deduped by `Arc::ptr_eq`, which is why this is a named function and not three
/// lines at the call site: a manager that is BOTH registered and passed must
/// appear ONCE. Two copies would be two concurrent drains over the same roster —
/// both snapshot it before either signals, so both signal and both write a
/// terminal record, and the summed counts would report twice the runs that
/// exist.
pub(crate) fn run_managers_to_drain(
    explicit: &[Arc<BackgroundTaskManager>],
) -> Vec<Arc<BackgroundTaskManager>> {
    let mut managers = crate::brain::agent::service::child_watchdog::live_run_managers();
    for mgr in explicit {
        if !managers.iter().any(|m| Arc::ptr_eq(m, mgr)) {
            managers.push(Arc::clone(mgr));
        }
    }
    managers
}

/// How many detached runs this process holds, across EVERY manager.
///
/// The opt-out warning counts these: a run started from a channel session lives
/// on that session's manager, so a count taken from one service understates the
/// work a `kill_detached_on_shutdown = false` restart is choosing to abandon.
pub(crate) fn live_detached_run_count() -> usize {
    crate::brain::agent::service::child_watchdog::live_run_managers()
        .into_iter()
        .map(|mgr| mgr.all_handles().len())
        .sum()
}

/// Take the detached runs of EVERY manager down, concurrently, on one grace.
///
/// The passed list is unioned with the process-wide registry rather than
/// trusted alone, and deduped by pointer identity: the registry is the truth
/// about which managers can hold a run (a channel service's manager is in it and
/// the caller may never have seen it), while the passed list covers a manager
/// that was built but not registered. A manager appearing in both is drained
/// ONCE — a second pass would find an empty roster and log a second "0 run(s)"
/// line, which reads to an operator as a manager that lost its work.
///
/// **Concurrently, not in sequence.** Each `drain_for_shutdown` computes its own
/// absolute deadline at entry (`now + grace`), so starting them together makes
/// them share one window. Sequentially, the second manager would wait out the
/// first one's full grace — with a 30 s grace and two managers that is 60 s,
/// which overruns the unit's `TimeoutStopUSec` and gets the process SIGKILLed
/// with the runs still standing.
///
/// Each manager keeps its own [`KillOutcome`] and writes its own
/// `Signalled { origin: Restart }` records through its own `write_finish`: a run
/// is recorded by the manager that OWNS it, never moved onto a foreign one. Only
/// the counts are summed, for the return value; each drain logs its own line and
/// there is deliberately no second summary that would count the same run twice.
pub(crate) async fn drain_every_manager(
    passed: &[Arc<BackgroundTaskManager>],
    grace: Duration,
) -> KillOutcome {
    // Re-unioned here rather than trusting the caller's list: this is the
    // function that must not drain one manager twice, so the dedupe lives with
    // the drain, not only with whoever built the list.
    let managers = run_managers_to_drain(passed);

    // Owned clones, so each drain future borrows nothing from `managers` and
    // the joined set stays `Send` whatever the caller's runtime.
    let drains = managers
        .into_iter()
        .map(|mgr| async move { mgr.drain_for_shutdown(grace).await });
    let mut total = KillOutcome::default();
    for one in futures::future::join_all(drains).await {
        total.live += one.live;
        total.terminated += one.terminated;
        total.killed += one.killed;
        total.survived += one.survived;
        total.unsignalled += one.unsignalled;
        total.already_exited += one.already_exited;
    }
    total
}
