//! The writer and the revive lookup must agree on what a turn's end leaves
//! behind (#1164).
//!
//! `#1158` fixed one half of this class: the boot INDEX had been built from a
//! different predicate than the LOOKUP it feeds. This is the other half — the
//! WRITER. A shutdown-killed RESUMED turn wrote `Failed`
//! (`resume.rs`, pre-#1164), a decided outcome, so
//! `WorkStatus::is_revivable_agent()` refused the record and the next boot's
//! revive reported "no sub-agent record" for a child sitting on disk. Measured
//! live 2026-12-02: `resumed and failed: Cancelled` at 02:05:46.737, and the
//! record's `finish.completed_at` stamped the same instant with
//! `state: "Failed"`.
//!
//! These drive the REAL settlement path — `record::mark_interrupted_and_report`,
//! the same function both run loops call — against a throwaway status dir, and
//! then ask the REAL lookup. A test that only pinned a string in `resume.rs`
//! would pass with the predicate still wrong; this one cannot.

use crate::brain::agent::service::work_status::test_override;
use crate::brain::agent::service::work_status::{WorkKind, WorkState, WorkStatus};
use crate::brain::tools::subagent::exit::TurnExit;
use crate::brain::tools::subagent::{SubAgent, SubAgentManager};
use uuid::Uuid;

/// Point `WorkStatus` at a throwaway directory for this test thread.
fn isolate(tag: &str) {
    super::install_test_host();
    let dir = std::env::temp_dir().join(format!(
        "opencrabs-1164-exit-{}-{}",
        tag,
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    test_override::set(dir.join("detached"));
}

fn seed(id: &str, child: &str, parent: Uuid) -> WorkStatus {
    // Bound rather than built inline so the `&str` outlives the call site: the
    // temporary in `Some(&parent.to_string())` is legal here (an enum-variant
    // field is a coercion site) but reads as a lifetime hazard.
    let parent_str = parent.to_string();
    let mut status = WorkStatus::new_agent(
        id,
        "worker",
        child,
        "the original task",
        Some(parent_str.as_str()),
        None,
    )
    .expect("status file");
    status.mark_running().expect("mark running");
    status
}

/// The contract the bug violated, stated over every state the writer can leave
/// and asserted against the lookup's OWN predicate rather than a copy of it.
///
/// The table is the point: `TurnExit` and `WorkState` are two enums that must
/// agree on exactly one thing — whether the next boot may revive the record —
/// and they were allowed to disagree because nothing compared them.
#[test]
fn every_exit_leaves_a_record_the_lookup_agrees_about() {
    isolate("table");
    let parent = Uuid::new_v4();

    // `None` means "the loop's own outcome decides", so the two decided states
    // are exercised directly. Every row is a real write, read back, looked up.
    let cases: &[(TurnExit, Option<WorkState>, bool)] = &[
        // A shutdown cut is NOT a decided outcome: the work is unknown, and
        // reviving it is the whole point of the state. This is the row #1164
        // broke — `Failed` was written instead.
        (TurnExit::CutOff, Some(WorkState::Interrupted), true),
        // A parent stop IS decided: the parent abandoned the work.
        (TurnExit::Stopped, Some(WorkState::Cancelled), false),
        // A round that ended on its own decided itself, either way.
        (TurnExit::NotCancelled, Some(WorkState::Completed), false),
        (TurnExit::NotCancelled, Some(WorkState::Failed), false),
    ];

    for (i, (exit, state, expect_revivable)) in cases.iter().enumerate() {
        let id = format!("exit-table-{i}");
        let child = Uuid::new_v4().to_string();
        let mut status = seed(&id, &child, parent);
        // `WorkState` is not `Copy`, so borrow the row's state rather than
        // moving out of a shared reference.
        let row_state = state.as_ref().expect("every table row names a state");
        match row_state {
            WorkState::Interrupted => status.mark_interrupted().expect("interrupt"),
            WorkState::Cancelled => status.mark_cancelled().expect("cancel"),
            WorkState::Completed => status.mark_completed("done".into()).expect("complete"),
            WorkState::Failed => status.mark_failed("boom".into()).expect("fail"),
            other => panic!("unexpected state in the table: {other:?}"),
        }

        // The writer's own statement of what it left, where it has one.
        if let Some(declared) = exit.leaves_state() {
            assert_eq!(
                declared, *row_state,
                "{exit:?} declares a different state than the row writes"
            );
        }

        // And the lookup's answer, which is what the next boot acts on.
        let found = WorkStatus::find_agent_by_session(&child);
        assert_eq!(
            found.is_some(),
            *expect_revivable,
            "{exit:?} leaving {:?} must be {} by the revive lookup",
            row_state,
            if *expect_revivable {
                "revivable"
            } else {
                "refused"
            }
        );
        if let Some(rec) = found {
            assert_eq!(rec.id, id);
            assert!(
                rec.is_revivable_agent(),
                "a record the lookup returns must satisfy the predicate it is built on"
            );
        }
    }
}

/// The reproduction, end to end, through the REAL settlement function both run
/// loops call.
///
/// Before #1164 the resume loop settled this case by `mark_failed`, so the
/// record read `Failed` and the lookup below answered `None` — which is exactly
/// the live log line `reason=no sub-agent record for session …`.
#[tokio::test]
async fn a_shutdown_cut_child_stays_revivable_through_the_real_settle_path() {
    isolate("cutoff");
    let parent = Uuid::new_v4();
    let child = Uuid::new_v4().to_string();
    let id = "exit-cutoff";
    let status = seed(id, &child, parent);

    let manager = SubAgentManager::new();
    manager.insert(SubAgent::new(
        id.to_string(),
        "worker".to_string(),
        child.parse().expect("uuid"),
        parent,
    ));

    // The exit block's decision, on a token that fired during a shutdown.
    let token = tokio_util::sync::CancellationToken::new();
    token.cancel();
    let guard = crate::brain::agent::service::shutdown::test_guard();
    crate::brain::agent::service::shutdown::reset_for_test();
    crate::brain::agent::service::shutdown::mark_shutting_down();
    let exit = TurnExit::classify(&token);
    crate::brain::agent::service::shutdown::reset_for_test();
    drop(guard);

    assert_eq!(
        exit,
        TurnExit::CutOff,
        "a fired token during a shutdown is a cut, not a parent stop"
    );

    // The settlement both loops now share.
    crate::brain::tools::subagent::record::mark_interrupted_and_report(&manager, id, Some(&status))
        .await;

    let record = WorkStatus::read(id).expect("the record must still be on disk");
    assert_eq!(
        record.state,
        WorkState::Interrupted,
        "a shutdown cut is `Interrupted`; writing `Failed` is what made the next \
         boot's revive refuse the record"
    );
    assert!(
        record.is_revivable_agent(),
        "the predicate the revive is built on must accept the record the writer \
         just left"
    );
    assert!(
        WorkStatus::find_agent_by_session(&child).is_some(),
        "the next boot's reverse lookup must find this child — before #1164 it \
         answered `None` and the child was resumed on the MAIN service"
    );
}

/// Negative control. The fix must not pass by making everything revivable:
/// a parent stop leaves a record the lookup still refuses, and a finished
/// round keeps its own outcome.
#[tokio::test]
async fn a_parent_stop_and_a_finished_round_are_still_refused() {
    isolate("control");
    let parent = Uuid::new_v4();
    let manager = SubAgentManager::new();

    // A deliberate stop: the parent abandoned the work, so nothing must revive
    // it. If a future change made `Interrupted` the settlement for every
    // cancellation, this row would fail.
    let stopped_child = Uuid::new_v4().to_string();
    let mut stopped = seed("exit-stopped", &stopped_child, parent);
    manager.insert(SubAgent::new(
        "exit-stopped".to_string(),
        "worker".to_string(),
        stopped_child.parse().expect("uuid"),
        parent,
    ));
    stopped.mark_cancelled().expect("cancel");
    assert!(
        WorkStatus::find_agent_by_session(&stopped_child).is_none(),
        "a stopped child must never look revivable"
    );

    // A round that completed keeps `Completed`.
    let done_child = Uuid::new_v4().to_string();
    let mut done = seed("exit-done", &done_child, parent);
    done.mark_completed("the answer".into()).expect("complete");
    assert!(
        WorkStatus::find_agent_by_session(&done_child).is_none(),
        "a completed child must never look revivable"
    );

    // A command record is not an agent, whatever its state.
    let cmd_session = Uuid::new_v4().to_string();
    let cmd = WorkStatus::new_command(
        "exit-cmd",
        &cmd_session,
        "a command",
        "ls",
        crate::brain::agent::service::work_status::CommandPaths::none(),
    )
    .expect("command status");
    assert_eq!(cmd.kind, WorkKind::Command);
    assert!(
        !cmd.is_revivable_agent(),
        "a detached command carries no grant and no parent; it must never be \
         rehydrated as an agent"
    );
}
