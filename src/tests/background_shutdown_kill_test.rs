//! #1173: the shutdown kill.
//!
//! A detached run is spawned under `setsid` inside its own transient scope, so
//! it is a SIBLING unit, not a child: stopping the daemon never reaches it, and
//! a restart therefore left every run alive, unwatchable and unreaped
//! (measured: 46 tasks / 640 MB over two weeks of restarts). The roster that
//! could have addressed them died with the process.
//!
//! Two things are worth pinning, and they fail differently:
//!
//! * the DECISION — [`kill_plan`] maps a probed snapshot to steps with no I/O,
//!   so its cases run without spawning anything. This is where the mistakes
//!   live: a group with no pid is not a group that exited, and a group nobody
//!   could probe is not a group that is gone.
//! * the ACTION — `drain_for_shutdown` really ends a live group, writes the
//!   terminal record, and stamps `Signalled { origin: Restart }` so the
//!   continuation that writes the same record next does not overwrite it with
//!   `External`. That one needs a real process tree, so it spawns one.

use crate::brain::agent::service::background_tasks::{
    BackgroundTaskManager, KillOutcome, KillStep, ProbedRun, kill_plan, probe_group,
};
use crate::brain::agent::service::work_status::{
    CommandPaths, GroupState, RunCause, SignalOrigin, WorkStatus, test_override,
};
use std::fs;
use std::sync::Arc;
use std::time::Duration;
use uuid::Uuid;

/// Point the status-file store at a directory of this test's own.
///
/// `test_override` is process-global, so every case that writes a status file
/// uses a distinct tag — two suites sharing a stem would read each other's
/// records and the failure would land in whichever ran second.
fn isolate(tag: &str) {
    let dir = std::env::temp_dir().join(format!(
        "opencrabs-1173-kill-{}-{}",
        tag,
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&dir);
    test_override::set(dir.join("detached"));
}

fn probed(id: &str, pid: Option<u32>, state: GroupState) -> ProbedRun {
    (id.to_string(), pid, state)
}

/// A group with no usable pid is COUNTED, never signalled and never claimed.
///
/// The pid is absent between reservation and spawn (#692), and `0` is this
/// process's own group — signalling either would be a fiction at best and a
/// self-kill at worst.
#[test]
fn a_run_without_a_pid_is_never_signalled() {
    let plan = kill_plan(&[
        probed("reserved", None, GroupState::Unknown),
        probed("zero-pid", Some(0), GroupState::Unknown),
    ]);

    assert_eq!(
        plan,
        vec![
            KillStep::Unsignalled {
                id: "reserved".to_string()
            },
            KillStep::Unsignalled {
                id: "zero-pid".to_string()
            },
        ],
        "an absent handle must not produce a signal step, got {plan:?}"
    );
}

/// A group the probe found empty is `AlreadyExited`, not `Terminate`: a signal
/// sent to it would be reported as a kill that never happened.
#[test]
fn an_already_exited_group_gets_no_signal() {
    let plan = kill_plan(&[probed("done", Some(4242), GroupState::Exited)]);

    assert_eq!(
        plan,
        vec![KillStep::AlreadyExited {
            id: "done".to_string()
        }],
        "an empty group must not be signalled, got {plan:?}"
    );
}

/// A live group is asked first and insisted on second: `Terminate` then
/// `Kill`, in that order, because the second is only honoured if a FRESH probe
/// still finds the group standing.
#[test]
fn a_live_group_is_planned_terminate_then_kill() {
    let plan = kill_plan(&[probed(
        "busy",
        Some(4243),
        GroupState::Survived {
            pgid: 4243,
            procs: Some(3),
        },
    )]);

    assert_eq!(
        plan,
        vec![
            KillStep::Terminate {
                id: "busy".to_string(),
                pgid: 4243,
            },
            KillStep::Kill {
                id: "busy".to_string(),
                pgid: 4243,
            },
        ],
        "a live group must be planned for both steps, in order, got {plan:?}"
    );
}

/// `Unknown` is NOT `Exited`.
///
/// A platform with no `/proc` could not look, so the group may well be alive.
/// Signalling it is the safe direction — a SIGTERM to a group that is already
/// gone is a no-op — while treating "nobody could look" as "nothing is there"
/// leaves work running that this process owns. This is the one case where a
/// wrong answer leaks the very processes the issue is about.
#[test]
fn an_unprobeable_group_is_treated_as_alive() {
    let plan = kill_plan(&[probed("opaque", Some(4244), GroupState::Unknown)]);

    assert_eq!(
        plan,
        vec![
            KillStep::Terminate {
                id: "opaque".to_string(),
                pgid: 4244,
            },
            KillStep::Kill {
                id: "opaque".to_string(),
                pgid: 4244,
            },
        ],
        "an unprobeable group must be signalled, not assumed gone, got {plan:?}"
    );
}

/// The mixed roster, which is the only case that can show the planner keeps
/// per-run decisions apart: one of each kind, in roster order.
#[test]
fn a_mixed_roster_keeps_each_decision_separate() {
    let plan = kill_plan(&[
        probed("no-pid", None, GroupState::Unknown),
        probed("gone", Some(5001), GroupState::Exited),
        probed(
            "alive",
            Some(5002),
            GroupState::Survived {
                pgid: 5002,
                procs: Some(1),
            },
        ),
    ]);

    assert_eq!(
        plan,
        vec![
            KillStep::Unsignalled {
                id: "no-pid".to_string()
            },
            KillStep::AlreadyExited {
                id: "gone".to_string()
            },
            KillStep::Terminate {
                id: "alive".to_string(),
                pgid: 5002,
            },
            KillStep::Kill {
                id: "alive".to_string(),
                pgid: 5002,
            },
        ],
        "each run's decision must stay its own, got {plan:?}"
    );
}

/// An empty roster plans nothing at all.
///
/// The common case: a restart with nothing detached must not look like an
/// event, and a planner that emitted a step for an absent run would make the
/// drain log a line on every ordinary stop.
#[test]
fn an_empty_roster_plans_nothing() {
    assert!(kill_plan(&[]).is_empty());
}

/// The default outcome is all zeros — the value a build path with no manager
/// reports, and what the drain returns for an empty roster.
#[test]
fn an_untouched_outcome_reports_nothing() {
    let outcome = KillOutcome::default();
    assert_eq!(
        (
            outcome.live,
            outcome.terminated,
            outcome.killed,
            outcome.survived,
            outcome.unsignalled,
            outcome.already_exited,
        ),
        (0, 0, 0, 0, 0, 0)
    );
}

/// The whole point, end to end: a REAL detached group is ended, its roster row
/// is dropped, and its terminal record says the restart did it.
///
/// The record is the load-bearing half. Two writers touch this run's status
/// file — the drain, because the process may exit before the continuation is
/// polled again, and the continuation, which derives a cause from the exit
/// status. A SIGTERM the continuation did not send would read there as
/// `External`, so the drain stamps the claim first and the continuation reads
/// it back. If this test only asserted "the process is gone", both writers
/// could disagree and it would still pass.
#[cfg(unix)]
#[tokio::test]
async fn the_drain_ends_a_live_group_and_records_the_restart_as_the_cause() {
    isolate("live-group");

    let mgr = Arc::new(BackgroundTaskManager::new());
    let sid = Uuid::new_v4();
    let id = Uuid::new_v4().to_string();

    // Its own process group, the same shape `setsid` gives a real detached run:
    // the pid IS the pgid, so the group form of the signal reaches the tree.
    let mut cmd = tokio::process::Command::new("/bin/sh");
    // `exec` so the group holds exactly ONE process: a plain `sh -c "sleep 60"`
    // forks the sleep and waits on it, and a group with two members would make
    // the "exactly one run ended" count depend on which of them the signal
    // reached first.
    cmd.arg("-c").arg("exec sleep 60");
    cmd.process_group(0);
    let mut child = cmd.spawn().expect("spawn the stand-in run");
    let pgid = child.id().expect("the child has a pid");
    assert!(
        matches!(probe_group(Some(pgid)), GroupState::Survived { .. }),
        "fixture must start as a live group"
    );

    // A running record, so the terminal write has something to finish — this is
    // what the drain's `write_finish` transitions, and a record that did not
    // exist would make the cause assertion vacuous.
    WorkStatus::new_command(
        &id,
        &sid.to_string(),
        "sleep 60",
        "sleep 60",
        CommandPaths::default(),
    )
    .expect("seed the run's status file");

    mgr.started_run(crate::brain::agent::service::background_tasks::RunHandle {
        id: id.clone(),
        session_id: sid,
        label: "sleep 60".to_string(),
        command: "sleep 60".to_string(),
        cwd: std::env::temp_dir(),
        started: std::time::Instant::now(),
        detached: true,
        pid: Some(pgid),
        output_out: crate::brain::agent::service::work_status::command_output_path(&id, false),
        output_err: crate::brain::agent::service::work_status::command_output_path(&id, true),
    });

    let outcome = mgr.drain_for_shutdown(Duration::from_secs(5)).await;

    assert_eq!(outcome.live, 1, "the roster had exactly one run");
    assert_eq!(
        (
            outcome.survived,
            outcome.unsignalled,
            outcome.already_exited
        ),
        (0, 0, 0),
        "the run must be gone, not survived/unsignalled/already-gone: {outcome:?}"
    );
    assert!(
        outcome.terminated + outcome.killed == 1,
        "the run must be counted exactly once as ended: {outcome:?}"
    );

    // The group is really empty — the assertion the issue is about.
    assert!(
        matches!(probe_group(Some(pgid)), GroupState::Exited),
        "the process group must be empty after the drain"
    );
    // And the roster no longer claims it: a drained run is not a live one.
    assert!(
        mgr.handle(&id).is_none(),
        "the drained run must leave the roster"
    );

    // The record, which is the half a "the process died" assertion would miss.
    let status = WorkStatus::read(&id).expect("the drain must write a terminal record");
    let finish = status.finish.expect("the record must be finished");
    assert_eq!(
        finish.code,
        Some(128 + 15),
        "the exit code must encode SIGTERM, got {:?}",
        finish.code
    );
    match finish.cause.expect("a terminal record must carry a cause") {
        RunCause::Signalled {
            signal,
            origin,
            group,
        } => {
            assert_eq!(signal, 15, "the record must name the signal it sent");
            assert_eq!(
                origin,
                SignalOrigin::Restart,
                "the cause must be attributed to the restart, not to an outside sender"
            );
            assert!(
                !matches!(group, GroupState::Survived { .. }),
                "a group that is gone must not be recorded as surviving, got {group:?}"
            );
        }
        other => panic!("expected a Signalled cause, got {other:?}"),
    }

    let _ = child.kill().await;
    let _ = child.wait().await;
}

/// An empty roster costs nothing and records nothing: one lock read, a default
/// outcome, no log line, no disk write.
///
/// Pinned because the alternative — a drain that always writes or always logs —
/// turns every ordinary stop into an event, and the operator learns to ignore
/// the line that matters.
#[tokio::test]
async fn an_empty_roster_drains_to_nothing() {
    let mgr = BackgroundTaskManager::new();
    let outcome = mgr.drain_for_shutdown(Duration::from_secs(5)).await;
    assert_eq!(
        outcome,
        KillOutcome::default(),
        "an empty roster must report nothing at all"
    );
}
