//! A sub-agent that PANICS mid-run must end up terminal, not `Running` (#1090).
//!
//! The child body runs inside `tokio::spawn`, and its only terminal write lives
//! in the single exit block at the end of that body. A panic anywhere inside
//! unwinds straight past it, so before this BOTH surfaces — the in-memory
//! roster entry and the durable `WorkStatus` file — kept reading `Running`
//! forever. Nothing awaits the `JoinHandle` on the normal path either, so the
//! panic was swallowed and the parent was never told; `resume_agent` then
//! refused the child because its precondition is a terminal state. The child
//! was unreachable by every verb its parent had.
//!
//! These pin the GUARD (`settle_panicked_child`) rather than a live spawn: the
//! seam it acts on is exactly (roster, status file), and driving a real panic
//! through the spawn path would need a provider, a session store and a registry
//! — none of which the rule depends on. The decision the guard makes is
//! therefore tested directly, which is the same split `subagent_push_result_test`
//! uses for the push rule.

use crate::brain::agent::service::work_status::test_override;
use crate::brain::agent::service::work_status::{WorkState, WorkStatus};
use crate::brain::tools::subagent::spawn::{
    panic_failure_message, panic_payload_detail, settle_panicked_child,
};
use crate::brain::tools::subagent::{SubAgent, SubAgentManager};
use uuid::Uuid;

/// Point `WorkStatus` at a throwaway directory for this test thread.
///
/// Without it the guard would read and write the LIVE status directory, and
/// the assertions would be about whatever a running daemon happened to have on
/// disk.
fn isolate(tag: &str) {
    let dir = std::env::temp_dir().join(format!(
        "opencrabs-1090-panic-{}-{}",
        tag,
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    test_override::set(dir.join("detached"));
}

/// A manager holding one live child, plus the status file the spawn path would
/// have written for it. Both start `Running`, which is the state a panic
/// leaves behind.
fn running_child(id: &str, parent: Uuid) -> SubAgentManager {
    let manager = SubAgentManager::new();
    manager.insert(SubAgent::new(
        id.to_string(),
        "worker".to_string(),
        Uuid::new_v4(),
        parent,
    ));

    let mut status = WorkStatus::new_agent(
        id,
        "worker",
        &Uuid::new_v4().to_string(),
        "the original task",
        Some(&parent.to_string()),
        None,
    )
    .expect("write status");
    status.mark_running().expect("mark running");
    manager
}

/// The defect itself: a panic settles the child on BOTH surfaces.
///
/// `Running` is the state that makes `wait_agent` poll to its deadline,
/// `tasks_list` list a child that can never move, and `resume_agent` refuse
/// with "still running" — so asserting anything less than "terminal" would
/// leave the reported bug in place.
#[test]
fn a_panicked_child_is_settled_not_left_running() {
    isolate("settle");
    let parent = Uuid::new_v4();
    let manager = running_child("panic-1", parent);

    // A waiter is registered so the guard does NOT push: the push travels
    // `deliver_to_session` into the notify queue, which is a live DB surface,
    // and a unit test must not write there. The push DECISION is pinned
    // separately below, on `mark_failed_if_unfinished`'s own return value.
    assert!(manager.enter_wait("panic-1"));
    let payload: &'static str = "status file";
    let settled =
        settle_panicked_child(&manager, "panic-1", "worker", Some(parent), false, &payload);
    assert!(settled, "a panic on a running child must settle something");

    let roster = manager
        .get_state("panic-1")
        .expect("the child is still on the roster");
    assert!(
        roster.is_terminal(),
        "the roster must not keep reading Running after a panic, got {roster:?}"
    );

    let file = WorkStatus::read("panic-1").expect("status file still present");
    assert!(
        file.state.is_terminal(),
        "the durable record must not keep reading Running after a panic, got {:?}",
        file.state
    );
    assert_eq!(
        file.state,
        WorkState::Failed,
        "a panic is a failure, not a cancellation or a completion"
    );
}

/// The failure text is what the parent reads, so it must name the panic AND
/// point at the transcript — the session and its messages survive the panic,
/// and that is where the parent learns how far the work got.
#[test]
fn the_failure_text_names_the_payload_and_the_transcript() {
    let msg = panic_failure_message("status file");

    assert!(
        msg.contains("status file"),
        "the panic payload must survive into the parent's text: {msg}"
    );
    assert!(
        msg.contains("panicked"),
        "the text must say the child panicked: {msg}"
    );
    assert!(
        msg.contains("transcript"),
        "the text must point at the surviving transcript: {msg}"
    );
}

/// An opaque payload must not leak a `{:?}` dump into the parent's context;
/// the generic wording is the honest answer when the payload says nothing.
#[test]
fn an_opaque_payload_falls_back_to_generic_wording() {
    // A payload that is neither `&'static str` nor `String` — the shape a
    // `panic_any` of some custom type produces.
    let opaque = 42u32;
    assert_eq!(
        panic_payload_detail(&opaque),
        "",
        "an unreadable payload yields no detail rather than a debug dump"
    );

    let msg = panic_failure_message(&panic_payload_detail(&opaque));
    assert!(msg.contains("panicked"));
    assert!(msg.contains("transcript"));
    assert!(
        !msg.contains("42"),
        "the fallback must not carry the opaque value: {msg}"
    );

    // The two payload shapes that DO carry text: a literal `panic!("…")` and a
    // formatted one — which covers every `expect`/`unwrap` in the child body.
    let literal: &'static str = "literal";
    assert_eq!(panic_payload_detail(&literal), "literal");
    let formatted: String = String::from("formatted");
    assert_eq!(panic_payload_detail(&formatted), "formatted");
}

/// The guard must not overwrite a child that REACHED its exit block and
/// settled: replacing a true outcome with "it panicked" would report a
/// completed child as broken, and for an unwatched child would push a second,
/// contradictory result.
#[test]
fn the_guard_does_not_overwrite_a_completed_child() {
    isolate("no-clobber");
    let parent = Uuid::new_v4();
    let manager = running_child("panic-2", parent);

    // The child finished normally before the guard ran.
    manager.mark_completed("panic-2", "the real output".to_string());
    let mut file = WorkStatus::read("panic-2").expect("status file");
    file.mark_completed("the real output".to_string())
        .expect("mark completed");

    let payload: &'static str = "boom";
    let settled =
        settle_panicked_child(&manager, "panic-2", "worker", Some(parent), false, &payload);
    assert!(
        !settled,
        "a terminal child must be left exactly as it settled"
    );

    assert_eq!(
        manager.get_state("panic-2"),
        Some(crate::brain::tools::subagent::SubAgentState::Completed),
        "the completed state must survive the guard"
    );
    let after = WorkStatus::read("panic-2").expect("status file");
    assert_eq!(
        after.state,
        WorkState::Completed,
        "the durable completion must survive the guard"
    );
}

/// The two surfaces are written as separate steps, so a panic BETWEEN them
/// leaves one terminal and the other `Running`. Each is gated on its own
/// verdict — this pins that the guard settles the half that is still open and
/// leaves the half that already settled alone.
#[test]
fn each_surface_is_settled_on_its_own_verdict() {
    isolate("split");
    let parent = Uuid::new_v4();
    let manager = running_child("panic-3", parent);

    // The file already reached a terminal state; the roster did not.
    let mut file = WorkStatus::read("panic-3").expect("status file");
    file.mark_completed("done".to_string()).expect("completed");

    // A waiter suppresses the push, keeping this off the live notify queue.
    assert!(manager.enter_wait("panic-3"));

    let payload: &'static str = "boom";
    let settled =
        settle_panicked_child(&manager, "panic-3", "worker", Some(parent), false, &payload);
    assert!(
        settled,
        "the roster half was still Running and must be settled"
    );

    let after = WorkStatus::read("panic-3").expect("status file");
    assert_eq!(
        after.state,
        WorkState::Completed,
        "the already-terminal file must not be rewritten as a panic"
    );
    assert!(
        manager
            .get_state("panic-3")
            .expect("on roster")
            .is_terminal(),
        "the roster half is the one that needed settling"
    );
}

/// A child the parent STOPPED, which then panicked on its way out, is a
/// cancellation and not a fault: recording it as `Failed` would tell the parent
/// its own decision crashed (#924).
#[test]
fn a_stopped_child_that_panics_records_cancelled_not_failed() {
    isolate("cancelled");
    let parent = Uuid::new_v4();
    let manager = running_child("panic-4", parent);

    // The stop path moves the roster before the child unwinds.
    assert!(
        manager.cancel("panic-4"),
        "precondition: the child was running"
    );

    let payload: &'static str = "boom";
    let settled =
        settle_panicked_child(&manager, "panic-4", "worker", Some(parent), true, &payload);
    assert!(
        settled,
        "the status file was still Running and must be settled"
    );

    let file = WorkStatus::read("panic-4").expect("status file");
    assert_eq!(
        file.state,
        WorkState::Cancelled,
        "a stop is not a failure, even when the child panics on its way out"
    );
}

/// The push decision the guard relies on: an unwatched child must be reported
/// (nothing else will ever carry the outcome), a watched one must not (the
/// waiter reads it inline, so a push would duplicate it), and a terminal child
/// must be left alone.
#[test]
fn the_push_decision_follows_the_waiter_count_and_terminality() {
    let parent = Uuid::new_v4();

    // Unwatched: the parent has to be told.
    let manager = SubAgentManager::new();
    manager.insert(SubAgent::new(
        "push-1".to_string(),
        "worker".to_string(),
        Uuid::new_v4(),
        parent,
    ));
    assert_eq!(
        manager.mark_failed_if_unfinished("push-1", "boom".to_string()),
        Some(true),
        "nobody waits, so nothing else would carry the failure"
    );

    // Watched: `wait_agent` returns it as its own result.
    let manager = SubAgentManager::new();
    manager.insert(SubAgent::new(
        "push-2".to_string(),
        "worker".to_string(),
        Uuid::new_v4(),
        parent,
    ));
    assert!(manager.enter_wait("push-2"));
    assert_eq!(
        manager.mark_failed_if_unfinished("push-2", "boom".to_string()),
        Some(false),
        "a waiter reads the outcome inline"
    );

    // Already terminal: nothing to change, nothing to push.
    let manager = SubAgentManager::new();
    manager.insert(SubAgent::new(
        "push-3".to_string(),
        "worker".to_string(),
        Uuid::new_v4(),
        parent,
    ));
    manager.mark_completed("push-3", "done".to_string());
    assert_eq!(
        manager.mark_failed_if_unfinished("push-3", "boom".to_string()),
        None,
        "a settled child must not be re-reported as failed"
    );

    // Unknown id: not this guard's business.
    assert_eq!(
        SubAgentManager::new().mark_failed_if_unfinished("ghost", "boom".to_string()),
        None
    );
}
