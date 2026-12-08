//! The daemon's sub-agent shutdown drain (#1086).
//!
//! Reported: a `systemctl --user restart` killed the process mid-tool. The
//! daemon installed `tokio::signal::ctrl_c()` — SIGINT only — and `restart`
//! sends SIGTERM, so nothing ran at all: no child was cancelled, no
//! `JoinHandle` was collected (`take_join_handle` had no production caller),
//! and every live child's status file stayed `Running`, leaving the next boot's
//! reconcile to infer `Interrupted` from a dead process.
//!
//! These cases pin the drain's three properties: it cancels, it waits within a
//! bound, and it leaves a terminal record — but only for children that have not
//! already written one.

use crate::brain::agent::service::work_status::test_override;
use crate::brain::agent::service::work_status::{WorkState, WorkStatus};
use crate::brain::tools::subagent::{SubAgent, SubAgentManager, SubAgentState};
use std::fs;
use std::sync::Arc;
use std::time::Duration;
use uuid::Uuid;

fn isolate(tag: &str) {
    let dir = std::env::temp_dir().join(format!(
        "opencrabs-1086-drain-{}-{}",
        tag,
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&dir);
    test_override::set(dir.join("detached"));
}

fn seed_running(id: &str, parent: Uuid) -> WorkStatus {
    WorkStatus::new_agent(
        id,
        "worker",
        &Uuid::new_v4().to_string(),
        "do the thing",
        Some(&parent.to_string()),
        None,
    )
    .expect("status file")
}

fn read_state(id: &str) -> WorkState {
    WorkStatus::read(id)
        .unwrap_or_else(|| panic!("status record for {id} is gone"))
        .state
}

/// The common case: nothing live. No delay, no records, no noise.
#[tokio::test]
async fn an_empty_roster_returns_at_once() {
    let mgr = Arc::new(SubAgentManager::new());
    let started = std::time::Instant::now();
    let outcome = mgr.drain_for_shutdown(Duration::from_secs(30)).await;
    assert_eq!(outcome.live, 0);
    assert_eq!(outcome.settled, 0);
    assert_eq!(outcome.interrupted, 0);
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "an empty roster must not sit out the deadline"
    );
}

/// A live child is cancelled, its task is awaited, and its `Running` record is
/// moved to `Interrupted` — the terminal state the child's own exit block
/// cannot write, because the process is going down under it.
#[tokio::test]
async fn a_live_child_is_cancelled_and_recorded_interrupted() {
    isolate("live");
    let mgr = Arc::new(SubAgentManager::new());
    let parent = Uuid::new_v4();
    let id = "drain0001";
    let _status = seed_running(id, parent);

    let agent = SubAgent::new(id, "worker", Uuid::new_v4(), parent);
    let token = agent.cancel_token.clone();
    // The child's shape: park on its own token, which is what a sub-agent task
    // does while it waits for a tool to return.
    let handle = tokio::spawn(async move {
        token.cancelled().await;
    });
    mgr.insert(SubAgent {
        join_handle: Some(handle),
        ..agent
    });

    let outcome = mgr.drain_for_shutdown(Duration::from_secs(5)).await;

    assert_eq!(outcome.live, 1, "the child was live when the drain began");
    assert_eq!(
        outcome.settled, 1,
        "its task ends on the cancel it was given"
    );
    assert_eq!(
        outcome.interrupted, 1,
        "and it had no terminal record of its own"
    );
    assert_eq!(
        mgr.get_state(id),
        Some(SubAgentState::Cancelled),
        "the roster must read cancelled, not still running"
    );
    assert_eq!(
        read_state(id),
        WorkState::Interrupted,
        "boot recovery must not have to guess what happened to this child"
    );
}

/// A wedged child does not hold the shutdown open: the deadline is absolute, so
/// the drain returns and records it interrupted anyway.
#[tokio::test]
async fn a_wedged_child_is_recorded_after_the_deadline() {
    isolate("wedged");
    let mgr = Arc::new(SubAgentManager::new());
    let parent = Uuid::new_v4();
    let id = "drain0002";
    let _status = seed_running(id, parent);

    // Never resolves and never observes its token: the worst case — a tool call
    // stuck on a socket. Only the deadline ends the wait.
    let handle = tokio::spawn(std::future::pending::<()>());
    mgr.insert(SubAgent {
        join_handle: Some(handle),
        ..SubAgent::new(id, "worker", Uuid::new_v4(), parent)
    });

    let started = std::time::Instant::now();
    let outcome = mgr.drain_for_shutdown(Duration::from_millis(120)).await;
    let elapsed = started.elapsed();

    assert_eq!(outcome.live, 1);
    assert_eq!(outcome.settled, 0, "a wedged task never settles");
    assert_eq!(
        outcome.interrupted, 1,
        "the deadline must still leave a terminal record behind"
    );
    assert!(
        elapsed < Duration::from_secs(2),
        "shutdown must not hang on a wedged child; waited {elapsed:?}"
    );
    assert_eq!(read_state(id), WorkState::Interrupted);
}

/// A child that wrote its OWN terminal record during the drain is left alone.
/// Overwriting it would trade a true outcome (it finished) for a false one
/// (the process killed it).
#[tokio::test]
async fn a_child_that_already_settled_keeps_its_own_outcome() {
    isolate("settled");
    let mgr = Arc::new(SubAgentManager::new());
    let parent = Uuid::new_v4();
    let id = "drain0003";
    let mut status = seed_running(id, parent);
    status
        .mark_completed("the answer".to_string())
        .expect("write");

    let handle = tokio::spawn(async {});
    mgr.insert(SubAgent {
        join_handle: Some(handle),
        ..SubAgent::new(id, "worker", Uuid::new_v4(), parent)
    });

    let outcome = mgr.drain_for_shutdown(Duration::from_secs(5)).await;

    assert_eq!(outcome.live, 1);
    assert_eq!(outcome.settled, 1);
    assert_eq!(
        outcome.interrupted, 0,
        "a completed child has an outcome worth keeping"
    );
    assert_eq!(
        read_state(id),
        WorkState::Completed,
        "the drain must never overwrite a terminal record it did not write"
    );
}

/// Draining twice is harmless: the second pass finds no live child, so a
/// shutdown path that runs again (a signal arriving twice, a retry) neither
/// re-cancels nor rewrites anything.
#[tokio::test]
async fn a_second_drain_is_a_no_op() {
    isolate("twice");
    let mgr = Arc::new(SubAgentManager::new());
    let parent = Uuid::new_v4();
    let id = "drain0004";
    let _status = seed_running(id, parent);

    let agent = SubAgent::new(id, "worker", Uuid::new_v4(), parent);
    let token = agent.cancel_token.clone();
    let handle = tokio::spawn(async move { token.cancelled().await });
    mgr.insert(SubAgent {
        join_handle: Some(handle),
        ..agent
    });

    let first = mgr.drain_for_shutdown(Duration::from_secs(5)).await;
    assert_eq!(first.live, 1);

    let second = mgr.drain_for_shutdown(Duration::from_secs(5)).await;
    assert_eq!(second.live, 0, "the roster has no live child left");
    assert_eq!(second.interrupted, 0);
}

// ── wiring: the daemon must actually reach the drain ─────────────────────
//
// The cases above prove the drain is correct. These prove it is USED: a
// perfect drain that nothing calls is exactly the state this defect was in —
// `take_join_handle` existed, was tested, and had no production caller.

const UI_SRC: &str = include_str!("../cli/ui.rs");
const CLI_SHUTDOWN_SRC: &str = include_str!("../cli/shutdown.rs");
/// The ONE run loop (#1204). It used to be `spawn.rs`'s exit block, with
/// `resume.rs` held to the same seam by a second test; both now settle through
/// this file, so the two pins below read one source and cannot disagree.
const LOOP_SRC: &str = include_str!("../brain/tools/subagent/child_run.rs");

/// `ctrl_c()` alone is SIGINT only, and `systemctl --user restart` sends
/// SIGTERM. The daemon must install a SIGTERM handler.
#[test]
fn the_daemon_handles_sigterm() {
    assert!(
        CLI_SHUTDOWN_SRC.contains("SignalKind::terminate()"),
        "the shutdown module must register a SIGTERM handler; without one a \
         service restart kills the process mid-tool with no unwinding at all"
    );
    assert!(
        CLI_SHUTDOWN_SRC.contains("SignalKind::interrupt()"),
        "SIGINT must be handled by the same mechanism, so both stop requests \
         reach the drain"
    );
    assert!(
        UI_SRC.contains("crate::cli::shutdown::wait_for_stop_signal()"),
        "the daemon loop must await the signal helper; a handler installed and \
         never awaited catches nothing"
    );
    assert!(
        !UI_SRC.contains("tokio::signal::ctrl_c()"),
        "the SIGINT-only wait must be gone from the daemon path"
    );
}

/// The order is the fix: flag, then the sub-agent drain, then the detached-run
/// kill, then locks — never locks first.
///
/// The two drains are distinguished by their argument, because both are called
/// `drain_for_shutdown` on different managers. Their ORDER is the #1173
/// requirement: the run kill goes after the sub-agents (a run it kills may be
/// one a sub-agent was waiting on) and before the locks, because a run still in
/// the roster is a run this process owns and that stops being true the moment
/// the profile is released.
#[test]
fn the_drain_raises_the_flag_before_cancelling_and_releases_locks_last() {
    let body = CLI_SHUTDOWN_SRC
        .split("pub async fn drain_and_release")
        .nth(1)
        .expect("drain_and_release is gone from the shutdown module");
    let body = &body[..body.find("\n}").unwrap_or(body.len())];

    let flag_at = body
        .find("mark_shutting_down()")
        .expect("the drain must raise the shutdown flag");
    let cancel_at = body
        .find("drain_for_shutdown(drain_deadline)")
        .expect("the drain must call the sub-agent manager drain");
    // The detached-run kill moved behind `drain_every_manager` (#1173 smoke
    // fix): the daemon holds one manager per service, and draining only the
    // TUI's left a Telegram-started run alive across a restart. The ORDER this
    // test is about is unchanged — the kill is still one call, after the
    // sub-agent drain and before the locks.
    let kill_at = body
        .find("drain_every_manager(passed, kill_grace)")
        .expect("the drain must kill the detached runs (#1173)");
    let locks_at = body
        .find("release_all_locks()")
        .expect("the drain must release the profile locks");

    assert!(
        flag_at < cancel_at,
        "the flag must be raised BEFORE any child token is cancelled: a cancel \
         with the flag still clear is indistinguishable from a user stop, and \
         the tool loop deletes the recovery row of a turn it believes was \
         abandoned (#481)"
    );
    assert!(
        cancel_at < kill_at,
        "the detached-run kill must come AFTER the sub-agent drain: a run it \
         ends may be one a sub-agent is still waiting on"
    );
    assert!(
        kill_at < locks_at,
        "the run kill must happen BEFORE the locks are released: the roster is \
         this process's claim of ownership, and it stops meaning anything once \
         a replacement can claim the profile"
    );
}

/// A shutdown cancel must not be recorded as a failure — and it must not be
/// recorded as a completion either.
///
/// #1164: this used to assert on two literal arms of `spawn.rs`. Both loops now
/// ask ONE classifier (`subagent::exit::TurnExit`), so the assertion moved to
/// the seam that actually decides: the classifier reads the TOKEN and the
/// shutdown FLAG, and the run loop matches on its answer rather than
/// re-deriving it. #1204 then merged the loops themselves, so there is a single
/// exit block to hold to the seam — see `resume_exit_uses_the_shared_classifier`
/// below, which keeps the ORDERING half of the old pair.
#[test]
fn a_shutdown_cancel_is_recorded_interrupted_not_failed() {
    let classifier = include_str!("../brain/tools/subagent/exit.rs");

    // The classification is taken from the TOKEN plus the FLAG, not from the
    // outcome's shape: the parked path breaks `Ok` on a cancel, so a branch
    // that matched on `outcome` first would mark a cut-off child `Completed`.
    let classify = classifier
        .split("pub(crate) fn classify")
        .nth(1)
        .expect("the classifier is gone from exit.rs");
    // A `&str` pattern, not a char literal: the needle is three codepoints and
    // `find('\n    }')` does not compile.
    let classify = &classify[..classify.find("\n    }").unwrap_or(classify.len())];
    assert!(
        classify.contains("is_cancelled()"),
        "the classification must read the token; an outcome-shape test misses \
         the parked `Ok` break"
    );
    assert!(
        classify.contains("is_shutting_down()"),
        "the classification must read the shutdown flag; a token alone cannot \
         tell a parent stop from a process exit"
    );
    assert!(
        classify.contains("CutOff"),
        "a fired token during a shutdown must classify as `CutOff`, which is \
         the state boot recovery can revive"
    );

    // The run loop must ASK the classifier and must route its `CutOff` arm to
    // `Interrupted` — never `Failed`, never `Completed`, and never a push.
    assert!(
        LOOP_SRC.contains("TurnExit::classify(&cancel_clone)"),
        "the child exit block must classify through the shared seam; a second \
         copy of the decision is how the two loops drifted (#1164)"
    );
    let cut_off_arm = LOOP_SRC
        .split("TurnExit::CutOff => {")
        .nth(1)
        .expect("the CutOff arm is gone from the spawn exit block");
    let cut_off_arm = &cut_off_arm[..cut_off_arm
        .find("TurnExit::NotCancelled")
        .unwrap_or(cut_off_arm.len())];
    assert!(
        cut_off_arm.contains("mark_interrupted_and_report("),
        "a shutdown-cancelled child must be recorded `Interrupted` and reported \
         through the shared writer"
    );
    assert!(
        !cut_off_arm.contains("mark_failed("),
        "the shutdown arm must not also mark the child failed"
    );
    assert!(
        !cut_off_arm.contains("mark_completed("),
        "the shutdown arm must not mark the child completed"
    );
    assert!(
        !cut_off_arm.contains("complete_and_deliver("),
        "a child cut off by shutdown must not push its half-finished round to \
         the parent as a result"
    );
    assert!(
        cut_off_arm.contains("settle_worktree("),
        "the isolation tree must still settle: a shutdown is not a licence to \
         discard uncommitted work"
    );
}

/// #1164: a resumed child's exit must be decided by the SAME classifier as a
/// spawned one, and a `CutOff` must settle `Interrupted` — never `Failed`,
/// which the boot revive refuses.
///
/// #1204 merged the two loops, so this pin moved rather than relaxed. Its old
/// form asserted the classifier call and two `CutOff` arms inside `resume.rs`;
/// there is no exit block in `resume.rs` at all now. What still needs pinning is
/// the ARRANGEMENT that makes the fix structural: the resume adapter hands over,
/// and the one loop it hands over to classifies before it completes.
#[test]
fn resume_exit_uses_the_shared_classifier() {
    let resume = include_str!("../brain/tools/subagent/resume.rs");
    let loop_src = include_str!("../brain/tools/subagent/child_run.rs");

    // The adapter must not classify anything itself: it re-reads the record and
    // hands over. A classifier CALL or an exit ARM growing back here means the
    // second exit decision is being written again — the drift #1204 removed.
    // Matched on the call form, not on the bare name, so prose that explains
    // where the decision went does not read as a violation.
    assert!(
        !resume.contains("TurnExit::classify(") && !resume.contains("TurnExit::CutOff =>"),
        "the resume adapter must not decide an exit — that is the ONE exit \
         block in child_run.rs (#1204). Before #1164 this file decided on its \
         own with two arms and wrote `Failed` over a child the shutdown had \
         merely cut off"
    );
    assert!(
        resume.contains("spawn_child_run("),
        "the resume path must hand over to the shared run loop; without that \
         the guarantees below are not inherited by construction"
    );

    // ONE classifier call in the shared exit block, not one per path.
    let classify_calls = loop_src
        .matches("TurnExit::classify(&cancel_clone)")
        .count();
    assert_eq!(
        classify_calls, 1,
        "the shared exit block must classify through the seam exactly once; \
         found {classify_calls}"
    );
    // The `{` matters: the `reason` match above the exit block also names
    // `TurnExit::CutOff`, and counting that would pass this pin for the wrong
    // reason. Only an ARM has a body.
    let cut_off_arms = loop_src.matches("TurnExit::CutOff => {").count();
    assert_eq!(
        cut_off_arms, 1,
        "the shared exit block must have ONE `CutOff` arm; found {cut_off_arms} \
         — the old mid-round error arm and the post-loop exit are one block now"
    );
    for arm in loop_src.split("TurnExit::CutOff => {").skip(1) {
        // Bound the arm by the NEXT arm marker, not by an indented closing
        // brace: the arms sit at different indents, and a brace guess that
        // misses runs the slice on into the next arm — where it finds the
        // very `mark_interrupted_and_report` it is asserting on and passes
        // for the wrong reason.
        let arm = &arm[..arm.find("TurnExit::").unwrap_or(arm.len())];
        assert!(
            arm.contains("mark_interrupted_and_report("),
            "the CutOff arm must settle the record `Interrupted` through the \
             shared writer, never `Failed`"
        );
    }

    // The parked branch breaks the round's CONTENT, not an error, so what keeps
    // a cut-off round from being recorded `Completed` is ORDER: the exit block
    // classifies the token and settles `Stopped`/`CutOff` BEFORE the completion
    // write below it.
    let classify_at = loop_src
        .find("let exit = TurnExit::classify(&cancel_clone)")
        .expect("the exit block must classify through the shared seam");
    let complete_at = loop_src
        .find("complete_and_deliver(")
        .expect("the completion write is gone from the run loop");
    assert!(
        classify_at < complete_at,
        "the exit block must classify BEFORE it completes the round: a parked \
         child breaks its content on a cancel, so a classifier placed after the \
         completion write would let a shutdown kill be recorded `Completed`"
    );
}
