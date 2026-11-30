//! The redelivery counter must count DELIVERIES, not OFFERS (#1138).
//!
//! The measured defect: `count += 1` sat OUTSIDE the `if offer(...)` branch, so
//! a row re-parked by the `else` arm incremented the same counter a delivered
//! row did. On the `ops` profile the table held 200 rows — 130
//! `background_task`, 43 `[System: child watchdog]`, 18 `session_notify` aimed
//! at `subagent:` sessions that no longer run — and every hourly tick logged
//! `redelivered=202` while the table never shrank. None of those sessions has a
//! route, so `deliver_or_park` returned `false` for all of them; they were
//! PARKED, reported as DELIVERED.
//!
//! Two layers pin the fix. The data layer proves a pass whose offer declines
//! every row reports `delivered == 0` and `parked == N`. The source sentinel
//! proves the increment lives INSIDE the delivered branch, because the class
//! the bug produced — a table of all-parked rows — is exactly what a
//! repository-level assertion cannot tell apart from a healthy one.

use crate::brain::agent::service::notify_queue;
use crate::db::Database;
use crate::db::repository::NotifyQueueRepository;
use std::sync::atomic::{AtomicUsize, Ordering};
use uuid::Uuid;

const SERVICE_SRC: &str = include_str!("../brain/agent/service/notify_queue.rs");

async fn setup() -> (NotifyQueueRepository, Database) {
    let db = Database::connect_in_memory()
        .await
        .expect("in-memory database");
    db.run_migrations().await.expect("migrations");
    (NotifyQueueRepository::new(db.pool().clone()), db)
}

fn now_unix() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

async fn insert_session(db: &Database, session: Uuid, now: i64) {
    let id = session.to_string();
    raw(db, move |conn| {
        conn.execute(
            "INSERT INTO sessions (id, created_at, updated_at) VALUES (?1, ?2, ?2)",
            rusqlite::params![id, now],
        )
    })
    .await;
}

async fn insert_row(db: &Database, id: Uuid, session: Uuid, text: &str, created_at: i64) {
    let (id, session, text) = (id.to_string(), session.to_string(), text.to_string());
    raw(db, move |conn| {
        conn.execute(
            "INSERT INTO notify_queue \
             (id, session_id, context_text, display_text, origin, bg_meta, created_at) \
             VALUES (?1, ?2, ?3, ?3, 'session_notify', NULL, ?4)",
            rusqlite::params![id, session, text, created_at],
        )
    })
    .await;
}

async fn raw<F>(db: &Database, f: F)
where
    F: FnOnce(&rusqlite::Connection) -> rusqlite::Result<usize> + Send + 'static,
{
    db.pool()
        .get()
        .await
        .expect("pool connection")
        .interact(move |conn| f(conn))
        .await
        .expect("interact")
        .expect("raw sql");
}

/// The measured shape: a pass whose offer declines EVERY row is a pass of
/// parks, and must report `delivered=0`, `parked=N` — never `delivered=N`.
#[tokio::test]
async fn a_pass_of_all_parked_rows_reports_zero_delivered_and_n_parked() {
    let (repo, db) = setup().await;
    let now = now_unix();
    // Three live sessions with no route — the headless/archived-subagent class
    // the #1138 table was 200 rows of. Each row is young, so none is reaped;
    // the pass must simply decline all three and say so.
    for i in 0..3 {
        let session = Uuid::new_v4();
        insert_session(&db, session, now).await;
        insert_row(
            &db,
            Uuid::new_v4(),
            session,
            &format!("[System: child watchdog] notice {i}"),
            now - 60,
        )
        .await;
    }

    let offers = AtomicUsize::new(0);
    let report = notify_queue::redeliver_pass_with(&repo, |_, _| {
        offers.fetch_add(1, Ordering::SeqCst);
        false // deliver_or_park: no route, re-parked
    })
    .await;

    assert_eq!(offers.load(Ordering::SeqCst), 3, "every row is offered");
    assert_eq!(
        report.delivered, 0,
        "a declined offer is not a delivery — this is the #1138 defect: the old \
         counter reported 3 here"
    );
    assert_eq!(report.parked, 3, "all three rows parked again");
    assert_eq!(
        repo.all().await.expect("all").len(),
        3,
        "a parked row survives the pass, which is why the churn loop never shrank"
    );
}

/// A mixed pass keeps the two counts apart: one route takes its row, one
/// declines.
#[tokio::test]
async fn a_mixed_pass_separates_delivered_from_parked() {
    let (repo, db) = setup().await;
    let now = now_unix();
    let (routed, unrouted) = (Uuid::new_v4(), Uuid::new_v4());
    insert_session(&db, routed, now).await;
    insert_session(&db, unrouted, now).await;
    insert_row(&db, Uuid::new_v4(), routed, "will be taken", now - 60).await;
    insert_row(&db, Uuid::new_v4(), unrouted, "will be declined", now - 60).await;

    let report =
        notify_queue::redeliver_pass_with(&repo, move |session, _| session == routed).await;

    assert_eq!(report.delivered, 1, "the routed session's row was accepted");
    assert_eq!(report.parked, 1, "the unrouted session's row was declined");
}

/// Source sentinel: the delivered counter is incremented INSIDE the delivered
/// branch, and the parked counter inside the else. A future edit that hoists
/// either back out re-creates #1138 exactly.
#[test]
fn the_increments_live_inside_their_own_branches() {
    let deliver_arm = SERVICE_SRC
        .find("if offer(row.session_id, msg) {")
        .expect("the offer branch must exist");
    let else_arm = SERVICE_SRC
        .find("} else {")
        .expect("the park branch must exist");
    let delivered_inc = SERVICE_SRC
        .find("report.delivered += 1;")
        .expect("the delivered counter must be incremented");
    let parked_inc = SERVICE_SRC
        .find("report.parked += 1;")
        .expect("the parked counter must be incremented");

    assert!(
        deliver_arm < delivered_inc && delivered_inc < else_arm,
        "report.delivered += 1 must sit between the offer check and its else: \
         outside it, a re-parked row counts as delivered (#1138)"
    );
    assert!(
        parked_inc > else_arm,
        "report.parked += 1 must sit in the else (declined) branch"
    );
    assert!(
        !SERVICE_SRC.contains("count += 1;"),
        "the single combined counter is the bug: every row incremented it whether \
         or not a route took it"
    );
}
