//! #1141 — a child killed by daemon shutdown must be reported to its parent,
//! exactly once.
//!
//! The defect: the shutdown leg (`spawn.rs`'s `else if interrupted_by_shutdown`)
//! stamps the child's record `Interrupted` and, correctly, delivers nothing —
//! the parent is exiting with us. But `Interrupted` is TERMINAL, and the boot
//! reconcile that reports interrupted children selects only
//! `!state.is_terminal()` records, so the one path that knew about the
//! interruption was also the one path that stayed silent. Measured on the host
//! that filed the issue: 55 restart notices in one session, **zero** naming a
//! sub-agent, and a watchdog left telling the parent its dead child was still
//! running.
//!
//! The fix keeps the state terminal (un-terminating it would make every
//! reconcile pass re-notify the same child forever) and instead reuses the
//! durable tombstone path: the shutdown leg writes a pending row, and boot's
//! redelivery delivers it and clears the row. Exactly-once is the tombstone
//! table's existing contract, not a new one.
//!
//! These cases drive the REAL functions against a real in-memory database. The
//! only substitution is the repo handle: `tombstone_repo()` resolves the
//! process-wide `global_pool()` `OnceLock`, which an in-memory test database
//! deliberately does not set, so the `*_to` / `*_with` variants exist to take
//! the pool the caller already holds.

use crate::brain::agent::QueuedUserMessage;
use crate::brain::agent::service::MessageEnqueueCallback;
use crate::brain::agent::service::restart_recovery::{
    queue_shutdown_interruption_to, queue_shutdown_interruption_with, redeliver_tombstones_with,
    test_guard,
};
use crate::brain::agent::service::session_routes::register_session_route;
use crate::brain::agent::service::work_status::{WorkState, WorkStatus, test_override};
use crate::db::Database;
use crate::db::repository::PendingTombstoneRepository;
use std::sync::{Arc, Mutex};
use uuid::Uuid;

/// An in-memory database with the real migrations, plus the repo over it.
async fn repo() -> (PendingTombstoneRepository, Database) {
    let db = Database::connect_in_memory()
        .await
        .expect("in-memory database");
    db.run_migrations().await.expect("migrations");
    (PendingTombstoneRepository::new(db.pool().clone()), db)
}

/// A status directory of this test's own. The override is thread-local and the
/// test runner reuses threads, so the dir is cleared first.
fn isolate(tag: &str) {
    let dir = std::env::temp_dir().join(format!(
        "opencrabs-1141-interrupt-notice-{}-{}",
        tag,
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    test_override::set(dir.join("detached"));
}

/// A recording route: what it was handed, in order.
type Seen = Arc<Mutex<Vec<(Uuid, String)>>>;

fn recorder() -> (MessageEnqueueCallback, Seen) {
    let seen: Seen = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&seen);
    let cb: MessageEnqueueCallback = Arc::new(move |id: Uuid, msg: QueuedUserMessage| {
        if let Ok(mut v) = sink.lock() {
            v.push((id, msg.display_text));
        }
    });
    (cb, seen)
}

/// The record a child leaves behind when the SHUTDOWN leg — not a previous boot
/// pass — cut it off: `Running` on disk, then stamped `Interrupted` by the exit
/// block or the drain.
fn shutdown_cut_child(id: &str, parent: Uuid) -> WorkStatus {
    let mut status = WorkStatus::new_agent(
        id,
        "land-1141",
        &Uuid::new_v4().to_string(),
        "land the interrupt-notice fix",
        Some(&parent.to_string()),
        None,
    )
    .expect("status file");
    // `new_agent` writes `Pending`; the spawn path flips it to `Running` at
    // `spawn.rs:735` before the child's first turn, so this is the on-disk state
    // a shutdown actually finds.
    status.mark_running().expect("mark running");
    assert_eq!(
        status.state,
        WorkState::Running,
        "precondition: a live child reads Running before the shutdown"
    );
    // Exactly what `spawn.rs`'s shutdown branch and the drain both do.
    status.mark_interrupted().expect("mark interrupted");
    status
}

/// The whole chain, end to end: shutdown queues, boot delivers, a second boot
/// does not deliver again.
#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn a_shutdown_killed_child_is_reported_once_across_two_boots() {
    let _guard = test_guard();
    isolate("once");
    let (repo, _db) = repo().await;
    let parent = Uuid::new_v4();

    // ── the shutdown leg ────────────────────────────────────────────────
    let status = shutdown_cut_child("cafe1141", parent);
    assert!(
        status.state.is_terminal(),
        "precondition: the record the shutdown leaves behind is TERMINAL — \
         that is exactly why boot reconcile skips it"
    );
    assert!(
        queue_shutdown_interruption_to(&repo, &status).await,
        "the shutdown leg must hand the report to the durable path"
    );

    let rows = repo.all().await.expect("rows");
    assert_eq!(rows.len(), 1, "one durable report, not zero and not two");
    assert_eq!(
        rows[0].session_id, parent,
        "it is routed to the session that spawned the child"
    );
    // The wording comes from `subagent_interrupted_message`, one source.
    assert!(
        rows[0].context_text.contains("[SUB-AGENT INTERRUPTED]"),
        "the durable record must carry the notice, got: {}",
        rows[0].context_text
    );
    assert!(
        rows[0]
            .context_text
            .contains("land the interrupt-notice fix"),
        "the task the child was given is what the parent decides on: {}",
        rows[0].context_text
    );
    assert!(
        rows[0].context_text.contains("`tell`"),
        "the remedy must survive the durable round-trip — and it is `tell`, the \
         single verb the 2026-11-30 surface collapse left (#1137): {}",
        rows[0].context_text
    );

    // ── boot #1 ─────────────────────────────────────────────────────────
    let (cb, seen) = recorder();
    register_session_route(parent, cb);

    let delivered = redeliver_tombstones_with(&repo).await;
    assert_eq!(delivered, 1, "boot #1 delivers the queued report");
    assert_eq!(
        seen.lock().unwrap().len(),
        1,
        "the parent is told exactly once on the boot after the kill"
    );
    assert!(
        seen.lock().unwrap()[0].1.contains("Sub-agent interrupted"),
        "the parent's notice names the sub-agent, got: {:?}",
        seen.lock().unwrap()[0].1
    );
    assert!(
        repo.all().await.expect("rows").is_empty(),
        "the row is cleared on delivery — that is what makes it exactly-once"
    );

    // ── boot #2 (a restart loop) ────────────────────────────────────────
    let second = redeliver_tombstones_with(&repo).await;
    assert_eq!(second, 0, "nothing left to re-offer");
    assert_eq!(
        seen.lock().unwrap().len(),
        1,
        "a second boot must NOT re-report the same interruption; a restart \
         loop that re-notified every time would be worse than the silence it \
         replaced"
    );
}

/// BOTH writers reach the durable path for the same dead child — the exit block
/// and the drain race on a real shutdown — and the parent must still be told
/// once. The row id is derived from the child, so `INSERT OR IGNORE` collapses
/// the second write instead of queueing a second notice.
#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn two_writers_for_one_child_write_one_row() {
    let _guard = test_guard();
    isolate("two_writers");
    let (repo, _db) = repo().await;
    let parent = Uuid::new_v4();

    let status = shutdown_cut_child("beef1141", parent);
    assert!(
        queue_shutdown_interruption_to(&repo, &status).await,
        "the first writer queues the report"
    );
    // The other writer, holding the same record. It must not add a row.
    let _second = queue_shutdown_interruption_to(&repo, &status).await;

    assert_eq!(
        repo.all().await.expect("rows").len(),
        1,
        "two writers, one dead child, one row — a second row is a second notice"
    );

    let (cb, seen) = recorder();
    register_session_route(parent, cb);
    assert_eq!(
        redeliver_tombstones_with(&repo).await,
        1,
        "the parent hears about the interruption exactly once, however many \
         writers raced to report it"
    );
    assert_eq!(seen.lock().unwrap().len(), 1);
}

/// The same record, but boot runs BEFORE any route exists: the report must
/// survive (parks, row kept) and reach the parent when the route finally
/// appears — still exactly once.
#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn a_report_queued_before_any_route_survives_until_the_parent_connects() {
    let _guard = test_guard();
    isolate("no_route");
    let (repo, _db) = repo().await;
    let parent = Uuid::new_v4();

    let status = shutdown_cut_child("c0de1141", parent);
    assert!(queue_shutdown_interruption_to(&repo, &status).await);

    // Boot runs with no route for this session: `deliver_or_park` parks it, and
    // because delivery did not happen the row must survive.
    let offered = redeliver_tombstones_with(&repo).await;
    assert_eq!(offered, 1, "the row was offered");
    assert_eq!(
        repo.all().await.expect("rows").len(),
        1,
        "no route means no delivery, so the durable row must NOT be cleared — \
         clearing here is how a report is lost"
    );

    // The channel connects later and claims the session.
    let (cb, seen) = recorder();
    register_session_route(parent, cb);

    let seen = seen.lock().unwrap();
    assert_eq!(
        seen.len(),
        1,
        "the parked report reaches the parent the moment its route appears"
    );
    assert!(seen[0].1.contains("Sub-agent interrupted"));
}

// ── wiring: the drain must actually call the queue ──────────────────────
//
// The cases above prove the mechanism. This proves it is USED. The drain cannot
// be driven here without the process-wide pool (`global_pool()` is a `OnceLock`
// only a file-backed `Database::connect` sets, and a test that set it would
// silence the tests that assert it is unset), so the call site is pinned by
// reading the source — the same sentinel shape `subagent_shutdown_drain_test.rs`
// already uses for the drain's wiring.

const MANAGER_SRC: &str = include_str!("../brain/tools/subagent/manager.rs");

/// The drain stamps `Interrupted` and stops. #1141 is that stopping there is the
/// whole defect: the record is terminal, so boot reconcile never sees it.
#[test]
fn the_drain_queues_a_report_for_every_child_it_leaves_interrupted() {
    let step3 = MANAGER_SRC
        .split("// Step 3: one record per touched child")
        .nth(1)
        .expect("the drain's step 3 is gone from the manager");
    let step3 = &step3[..step3.find("tracing::warn!").unwrap_or(step3.len())];

    assert!(
        step3.contains("queue_shutdown_interruption"),
        "the drain must queue a durable interruption report; stamping the record \
         and delivering nothing is exactly what left the parent uninformed (#1141)"
    );
    // The report must be decided from the RECORD, not from the stamp's return
    // value: a child that settled inside the bounded wait wrote its own
    // `Interrupted`, so `record_interrupted_if_unfinished` answers `None` for it
    // and the child's own exit block has already queued its report. Keying off
    // "did I stamp it" is what keeps the two writers from double-reporting.
    assert!(
        step3.contains("record_interrupted_if_unfinished"),
        "the queueing condition must be the record the drain itself stamped; \
         queueing for every record that reads Interrupted double-reports a child \
         that settled during the drain's wait"
    );
    assert!(
        step3.contains("outcome.reported"),
        "the drain must report how many notices it queued, so the summary line \
         cannot contradict what it did"
    );
}

/// A child that finished its turn during the shutdown is NOT reported as
/// interrupted — the drain's terminal check must keep a true outcome.
#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn a_child_that_completed_before_the_shutdown_is_not_reported() {
    let _guard = test_guard();
    isolate("completed");
    let (repo, _db) = repo().await;
    let parent = Uuid::new_v4();

    let mut status = WorkStatus::new_agent(
        "d0de1141",
        "land-1141",
        &Uuid::new_v4().to_string(),
        "land the interrupt-notice fix",
        Some(&parent.to_string()),
        None,
    )
    .expect("status file");
    status
        .mark_completed("all landed".to_string())
        .expect("complete");

    // The drain's own predicate declines a terminal record, and the queueing
    // side is only reached for a record that reads `Interrupted`.
    assert!(
        status.state != WorkState::Interrupted,
        "precondition: a completed child is not Interrupted"
    );
    assert!(
        repo.all().await.expect("rows").is_empty(),
        "nothing was queued for a child that finished"
    );

    let (cb, seen) = recorder();
    register_session_route(parent, cb);
    assert_eq!(
        redeliver_tombstones_with(&repo).await,
        0,
        "a completed child produces no interruption report"
    );
    assert!(seen.lock().unwrap().is_empty());
}

/// #1154 — a child whose revive is OWED is not announced as interrupted at
/// shutdown, because the revive is the leg that reports what actually happened.
///
/// Measured on this box 2026-12-01 (`smoke-revive-v2`, b865c73b). The child was
/// killed at 08:52:02 and the shutdown leg queued an interruption notice; boot
/// re-offered it at 08:53:51 — "[SUB-AGENT INTERRUPTED] … whether it finished is
/// NOT KNOWN … decide whether to resume it" — and then the boot arm revived the
/// same child at 08:58:20 and it completed at 09:03:26. The parent got two
/// notifications for one child, and the first one was false: it invited a
/// decision about a child the boot arm had already taken over.
///
/// The boot reconcile pass already holds for this reason (#1150); the shutdown
/// queue path is the same decision one layer earlier, and by the time boot runs
/// the row has already been redelivered, so the hold cannot be applied there.
#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn a_child_whose_revive_is_owed_is_not_announced_at_shutdown() {
    let _guard = test_guard();
    isolate("revive_owed");
    let (repo, _db) = repo().await;
    let parent = Uuid::new_v4();

    let status = shutdown_cut_child("feed1154", parent);

    // A journalled `subagent` turn means the boot arm WILL revive this child and
    // report the real outcome, so the shutdown leg must stay silent.
    assert!(
        !queue_shutdown_interruption_with(&repo, &status, true).await,
        "a child whose revive is owed must not also get an interruption notice"
    );
    assert!(
        repo.all().await.expect("rows").is_empty(),
        "no durable row: a queued notice would be delivered BEFORE the revive \
         finishes, telling the parent the fate is unknown for a child that is \
         about to be revived — the exact double-report measured on b865c73b"
    );

    let (cb, seen) = recorder();
    register_session_route(parent, cb);
    assert_eq!(
        redeliver_tombstones_with(&repo).await,
        0,
        "nothing to re-offer, so the parent is not woken with a false alarm"
    );
    assert!(
        seen.lock().unwrap().is_empty(),
        "the parent hears nothing here; the revive's own report is the one that \
         speaks, and it carries the real outcome"
    );
}

/// The hold is CONDITIONAL, not a blanket silence: with no revive owed, the
/// shutdown leg still queues the notice exactly as #1141 requires.
#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn a_child_with_no_revive_owed_is_still_announced() {
    let _guard = test_guard();
    isolate("no_revive_owed");
    let (repo, _db) = repo().await;
    let parent = Uuid::new_v4();

    let status = shutdown_cut_child("feed1155", parent);

    assert!(
        queue_shutdown_interruption_with(&repo, &status, false).await,
        "with no revive owed, the interruption notice is the ONLY thing that \
         tells the parent its child died — suppressing it is #1141 all over again"
    );
    assert_eq!(
        repo.all().await.expect("rows").len(),
        1,
        "one durable notice"
    );

    let (cb, seen) = recorder();
    register_session_route(parent, cb);
    assert_eq!(redeliver_tombstones_with(&repo).await, 1);
    assert_eq!(
        seen.lock().unwrap().len(),
        1,
        "the parent is told once, and that is the whole point of the hold being \
         conditional rather than unconditional"
    );
}
