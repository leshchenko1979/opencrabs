//! #1193: the `session_context` store sweep leg (`1g`).
//!
//! `session_context` writes one JSON store per session at
//! `<home>/agents/session/context_<uuid>.json` and nothing ever deleted one:
//! 83 files / 466,906 B on `ops` at `3a4b4999`, of which 20 belonged to
//! sessions that could never read them again.
//!
//! Every test runs under `with_home_override_async` on a `tempfile` directory —
//! the leg resolves the store directory through `opencrabs_home()`, so a test
//! that forgot the override would sweep the LIVE profile. That is a hard
//! violation, not a flake: it would delete real stores.
//!
//! The arms are pinned one per test, because they have three different rules:
//! orphan = unconditional, archived = windowed (and `0` disables that arm
//! only), live = never touched.

use crate::config::profile::with_home_override_async;
use crate::db::Database;
use crate::services::context::ServiceContext;
use crate::services::maintenance::MaintenanceService;
use tempfile::tempdir;

/// Write a store file for `session_id` into the (overridden) store directory.
fn write_store(session_id: &str, body: &str) {
    let dir = crate::brain::tools::context::store_dir();
    std::fs::create_dir_all(&dir).expect("create store dir");
    std::fs::write(
        crate::brain::tools::context::store_path_for(session_id),
        body,
    )
    .expect("write store");
}

fn store_exists(session_id: &str) -> bool {
    crate::brain::tools::context::store_path_for(session_id).exists()
}

/// Insert one `sessions` row. `archived_at` is INTEGER unix seconds.
async fn seed_session(pool: &crate::db::Pool, id: &str, archived_at: Option<i64>) {
    let id = id.to_string();
    pool.get()
        .await
        .expect("pool connection")
        .interact(move |conn| {
            conn.execute(
                "INSERT INTO sessions (id, title, model, created_at, updated_at, archived_at) \
                 VALUES (?1, 't', 'm', 0, 0, ?2)",
                rusqlite::params![id, archived_at],
            )
        })
        .await
        .expect("interact")
        .expect("insert session");
}

/// An in-memory DB with the real schema, plus the sweep over it.
///
/// The `Database` is returned and must stay bound in the test: the in-memory
/// pool is `max_size(1)`, so dropping the last handle would close the only
/// connection and take the schema with it.
async fn fixture() -> (Database, MaintenanceService) {
    let db = Database::connect_in_memory().await.expect("in-memory db");
    db.run_migrations().await.expect("migrations");
    let svc = MaintenanceService::new(ServiceContext::new(db.pool().clone()));
    (db, svc)
}

/// A store whose session id has NO `sessions` row is deleted with no horizon.
///
/// This is the arm that needs no clock: the store path is derived from the
/// session id, so nothing can address the file again — `unarchive_session`
/// cannot resurrect a row that does not exist.
#[tokio::test]
async fn context_store_orphan_is_deleted_without_a_window() {
    let home = tempdir().expect("tempdir");
    with_home_override_async(home.path().to_path_buf(), async {
        let (_db, svc) = fixture().await;

        write_store("orphan-1", r#"{"session_id":"orphan-1","variables":{}}"#);
        // A second orphan, to prove the count is a count and not a boolean.
        write_store("orphan-2", r#"{"session_id":"orphan-2","variables":{}}"#);

        // `0` — the keep-forever default — must NOT protect an orphan: it
        // disables only the ARCHIVED arm.
        let (removed, kept) = svc
            .prune_context_stores(0)
            .await
            .expect("sweep with no archived window");

        assert_eq!(removed, 2, "both orphaned stores must be removed at 0 days");
        assert_eq!(kept, 0, "an orphan is never counted as kept");
        assert!(!store_exists("orphan-1"), "orphan-1 must be gone");
        assert!(!store_exists("orphan-2"), "orphan-2 must be gone");
    })
    .await;
}

/// An ARCHIVED session's store goes only once `archived_at` is past the
/// dedicated window.
///
/// `SessionService::unarchive_session` is a supported product path, so this arm
/// is deliberately two-clocked: `archived_at` says the session left the list,
/// the window says enough time has passed that it is not coming back.
#[tokio::test]
async fn context_store_archived_before_window_is_deleted() {
    let home = tempdir().expect("tempdir");
    with_home_override_async(home.path().to_path_buf(), async {
        let (db, svc) = fixture().await;

        let old = (chrono::Utc::now() - chrono::Duration::days(120)).timestamp();
        seed_session(db.pool(), "archived-old", Some(old)).await;
        write_store(
            "archived-old",
            r#"{"session_id":"archived-old","variables":{}}"#,
        );

        let (removed, kept) = svc
            .prune_context_stores(90)
            .await
            .expect("sweep at 90 days");

        assert_eq!(removed, 1, "a 120-day-old archive is past a 90-day window");
        assert_eq!(kept, 0);
        assert!(
            !store_exists("archived-old"),
            "the archived store must be removed"
        );
    })
    .await;
}

/// An ARCHIVED session inside its window keeps its store — the case that makes
/// an eager delete wrong.
#[tokio::test]
async fn context_store_archived_inside_window_is_kept() {
    let home = tempdir().expect("tempdir");
    with_home_override_async(home.path().to_path_buf(), async {
        let (db, svc) = fixture().await;

        let recent = (chrono::Utc::now() - chrono::Duration::days(3)).timestamp();
        seed_session(db.pool(), "archived-recent", Some(recent)).await;
        write_store(
            "archived-recent",
            r#"{"session_id":"archived-recent","variables":{}}"#,
        );

        let (removed, kept) = svc
            .prune_context_stores(90)
            .await
            .expect("sweep at 90 days");

        assert_eq!(removed, 0, "3 days old is well inside a 90-day window");
        assert_eq!(kept, 1, "the store must be counted as kept");
        assert!(
            store_exists("archived-recent"),
            "an archived session can be unarchived, so its store must survive"
        );
    })
    .await;
}

/// A LIVE session's store is never touched, at any window.
#[tokio::test]
async fn context_store_live_session_is_never_touched() {
    let home = tempdir().expect("tempdir");
    with_home_override_async(home.path().to_path_buf(), async {
        let (db, svc) = fixture().await;

        seed_session(db.pool(), "live-1", None).await;
        write_store("live-1", r#"{"session_id":"live-1","variables":{}}"#);

        // A one-day window is the most aggressive setting available; a live
        // session must still be untouched by it.
        let (removed, kept) = svc.prune_context_stores(1).await.expect("sweep at 1 day");

        assert_eq!(removed, 0, "a live session's store is never deleted");
        assert_eq!(kept, 1);
        assert!(store_exists("live-1"), "live-1 must survive");
    })
    .await;
}

/// `0` keeps archived stores forever — the upgrade-never-deletes contract.
///
/// The same call still deletes orphans, which is why the two arms are asserted
/// together: `0` disables ONE arm, not the leg.
#[tokio::test]
async fn context_store_zero_window_keeps_archived_forever() {
    let home = tempdir().expect("tempdir");
    with_home_override_async(home.path().to_path_buf(), async {
        let (db, svc) = fixture().await;

        // Archived 400 days ago: no window an operator could plausibly set is
        // narrower than this, so `0` is the only reason it survives.
        let ancient = (chrono::Utc::now() - chrono::Duration::days(400)).timestamp();
        seed_session(db.pool(), "archived-ancient", Some(ancient)).await;
        write_store(
            "archived-ancient",
            r#"{"session_id":"archived-ancient","variables":{}}"#,
        );
        write_store("orphan-3", r#"{"session_id":"orphan-3","variables":{}}"#);

        let (removed, kept) = svc
            .prune_context_stores(0)
            .await
            .expect("sweep with the archived arm disabled");

        assert_eq!(removed, 1, "only the orphan goes when the window is 0");
        assert_eq!(kept, 1, "the archived store is kept");
        assert!(
            store_exists("archived-ancient"),
            "0 must keep archived stores forever"
        );
        assert!(!store_exists("orphan-3"), "the orphan arm still runs at 0");
    })
    .await;
}

/// The leg reports its counts into `MaintenanceReport` (#1193).
///
/// Driven through `run_maintenance_inner` — not `run_maintenance_with` — so the
/// test never contends for the process-global single-flight permit. The config
/// is the temp home's default, so the archived window is `0`: the assertion
/// rides the unconditional orphan arm.
#[tokio::test]
async fn context_store_counts_land_in_the_maintenance_report() {
    let home = tempdir().expect("tempdir");
    with_home_override_async(home.path().to_path_buf(), async {
        let (db, svc) = fixture().await;

        write_store(
            "orphan-report",
            r#"{"session_id":"orphan-report","variables":{}}"#,
        );
        seed_session(db.pool(), "live-report", None).await;
        write_store(
            "live-report",
            r#"{"session_id":"live-report","variables":{}}"#,
        );

        let report = svc
            .run_maintenance_inner(crate::db::MaintenanceKnobs::default())
            .await
            .expect("sweep");

        assert_eq!(
            report.context_stores_pruned, 1,
            "the orphan must be counted in the report"
        );
        assert_eq!(
            report.context_stores_kept, 1,
            "the live store must be counted as kept"
        );
        assert!(!store_exists("orphan-report"), "orphan must be gone");
        assert!(store_exists("live-report"), "live store must survive");
    })
    .await;
}
