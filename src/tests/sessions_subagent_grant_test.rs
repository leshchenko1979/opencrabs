//! `sessions.include_brain` / `sessions.read_only` — a spawned child's grant,
//! recorded on the child's own row (capability-gated preamble, step 7).
//!
//! Before this, a child's `include_brain` and `read_only` lived only on the
//! in-memory `SubAgent`. After a restart the only way to answer "how many
//! children ran with the workspace brain" was to string-match each child's
//! first message for the capability note — a reconstruction, not a query. The
//! spawn result that carries `Brain: lean` is a tool result, and the `messages`
//! table stores no tool-result role, so nothing durable held the answer.
//!
//! Supplied by a heal rather than a `MIGRATION_SQL` entry, for the reason
//! spelled out in `sessions_parent_session_id_test`: a new migration index
//! re-arms the pre-migration `VACUUM INTO` on every profile (#1034). An
//! `ALTER TABLE ... ADD COLUMN` on a nullable column touches no rows, so a
//! crash mid-way costs nothing a re-run cannot redo.

use crate::db::Database;
use crate::db::database::MIGRATION_SQL;
use crate::db::models::Session;
use crate::db::repository::SessionRepository;
use crate::services::{ServiceContext, SessionService};
use uuid::Uuid;

async fn has_grant_columns(db: &Database) -> (bool, bool) {
    db.pool()
        .get()
        .await
        .unwrap()
        .interact(|conn| {
            Ok::<_, rusqlite::Error>((
                crate::db::migration_heal::has_column(conn, "sessions", "include_brain")?,
                crate::db::migration_heal::has_column(conn, "sessions", "read_only")?,
            ))
        })
        .await
        .unwrap()
        .unwrap()
}

/// Reproduce the #1401 shape: a stamp at the full count over a schema that
/// lacks the columns. Every pre-existing database on this box is this shape for
/// these two columns, because nothing before this change ever added them.
async fn drop_grant_columns(db: &Database) {
    db.pool()
        .get()
        .await
        .unwrap()
        .interact(|conn| {
            conn.execute_batch(
                "ALTER TABLE sessions DROP COLUMN include_brain;\
                 ALTER TABLE sessions DROP COLUMN read_only;",
            )
        })
        .await
        .unwrap()
        .unwrap();
}

/// No migration may carry these columns. This is the assertion that keeps
/// `MIGRATION_COUNT` from growing, and growing it is what re-arms the
/// pre-migration snapshot on every profile (#1034).
#[tokio::test]
async fn no_migration_carries_the_grant_columns() {
    assert!(
        !MIGRATION_SQL
            .iter()
            .any(|sql| sql.contains("ADD COLUMN include_brain")
                || sql.contains("ADD COLUMN read_only")),
        "no migration may add the sub-agent grant columns: a new index raises \
         MIGRATION_COUNT and re-arms the pre-migration snapshot on every \
         profile (#1034)"
    );
}

/// The heal supplies both columns on a fresh database, so the write path below
/// has somewhere to land without a migration.
#[tokio::test]
async fn the_heal_supplies_the_columns_on_a_fresh_database() {
    let db = Database::connect_in_memory().await.unwrap();
    db.run_migrations().await.unwrap();
    assert_eq!(
        has_grant_columns(&db).await,
        (true, true),
        "the post-pass heal must supply both grant columns on a fresh database"
    );
}

/// The shape the heal exists for: a complete stamp over a schema that is short
/// the columns. Startup must add them and survive.
#[tokio::test]
async fn a_stamp_at_latest_over_missing_grant_columns_is_healed() {
    let db = Database::connect_in_memory().await.unwrap();
    db.run_migrations().await.unwrap();
    drop_grant_columns(&db).await;
    assert_eq!(
        has_grant_columns(&db).await,
        (false, false),
        "fixture: the columns are gone while the stamp still claims the list is complete"
    );

    db.run_migrations()
        .await
        .expect("startup must survive a schema that is short two columns");

    assert_eq!(
        has_grant_columns(&db).await,
        (true, true),
        "the post-pass heal must add the columns the stamp skipped"
    );
}

/// Idempotent: a second boot over a complete schema leaves it alone.
#[tokio::test]
async fn the_heal_is_a_no_op_on_a_complete_schema() {
    let db = Database::connect_in_memory().await.unwrap();
    db.run_migrations().await.unwrap();

    let healed = db
        .pool()
        .get()
        .await
        .unwrap()
        .interact(|conn| crate::db::migration_heal::heal_sessions_subagent_grant(conn))
        .await
        .unwrap()
        .unwrap();
    assert!(!healed, "the heal must not rewrite a complete schema");
}

/// Step 7's actual acceptance criterion: a child spawned with
/// `include_brain: true` is identifiable from its row, not by string-matching
/// its first message.
#[tokio::test]
async fn a_child_grant_is_identifiable_from_its_row() {
    let db = Database::connect_in_memory().await.unwrap();
    db.run_migrations().await.unwrap();
    let svc = SessionService::new(ServiceContext::new(db.pool().clone()));

    let parent = svc
        .create_session(Some("owning lane".into()))
        .await
        .unwrap();
    assert!(
        parent.include_brain.is_none() && parent.read_only.is_none(),
        "a top-level session carries no sub-agent grant"
    );

    let child = svc
        .create_child_session(
            Some("subagent: brainy".into()),
            None,
            None,
            None,
            parent.id,
            crate::services::session::ChildGrant {
                include_brain: true,
                read_only: false,
            },
        )
        .await
        .unwrap();
    assert_eq!(child.include_brain, Some(true));
    assert_eq!(child.read_only, Some(false));

    let read_back = svc.get_session_required(child.id).await.unwrap();
    assert_eq!(
        read_back.include_brain,
        Some(true),
        "the grant must survive the write and read — this is the query the \
         column exists to make possible"
    );
    assert_eq!(read_back.read_only, Some(false));
    assert_eq!(read_back.parent_session_id, Some(parent.id));
}

/// A lean, restricted child is distinguishable from a brainy, full-access one —
/// the two directions, so the column cannot be a constant.
#[tokio::test]
async fn the_two_grants_are_independently_recorded() {
    let db = Database::connect_in_memory().await.unwrap();
    db.run_migrations().await.unwrap();
    let svc = SessionService::new(ServiceContext::new(db.pool().clone()));
    let parent = svc.create_session(Some("lane".into())).await.unwrap();

    let lean_restricted = svc
        .create_child_session(
            Some("subagent: a".into()),
            None,
            None,
            None,
            parent.id,
            crate::services::session::ChildGrant {
                include_brain: false,
                read_only: true,
            },
        )
        .await
        .unwrap();
    let brainy_full = svc
        .create_child_session(
            Some("subagent: b".into()),
            None,
            None,
            None,
            parent.id,
            crate::services::session::ChildGrant {
                include_brain: true,
                read_only: false,
            },
        )
        .await
        .unwrap();

    assert_eq!(
        (lean_restricted.include_brain, lean_restricted.read_only),
        (Some(false), Some(true))
    );
    assert_eq!(
        (brainy_full.include_brain, brainy_full.read_only),
        (Some(true), Some(false))
    );
}

/// The repository `create` path persists the grant, and the channel INSERT path
/// always writes NULL — a channel session is never a spawned child.
#[tokio::test]
async fn repository_inserts_persist_the_grant_and_channels_leave_it_null() {
    let db = Database::connect_in_memory().await.unwrap();
    db.run_migrations().await.unwrap();
    let repo = SessionRepository::new(db.pool().clone());

    let mut child = Session::new(Some("subagent: repo".into()), None, None);
    child.parent_session_id = Some(Uuid::new_v4());
    child.include_brain = Some(true);
    child.read_only = Some(true);
    repo.create(&child).await.expect("create child");

    let read_back = repo.find_by_id(child.id).await.unwrap().unwrap();
    assert_eq!(read_back.include_brain, Some(true));
    assert_eq!(read_back.read_only, Some(true));

    let channel = Session::new(Some("chat [chat:-7]".into()), None, None);
    let stored = repo
        .insert_or_resolve_channel(&channel, "[chat:-7]")
        .await
        .expect("insert channel session");
    assert!(
        stored.include_brain.is_none() && stored.read_only.is_none(),
        "a channel session must not carry a sub-agent grant"
    );
    let read_channel = repo.find_by_id(stored.id).await.unwrap().unwrap();
    assert!(read_channel.include_brain.is_none());
    assert!(read_channel.read_only.is_none());
}

/// Rows that predate the columns read back as `None`, not `Some(false)`.
///
/// The distinction is load-bearing: `None` means "not recorded", `Some(false)`
/// means "recorded as lean". Collapsing the two would silently claim every
/// historical child ran lean, which is the exact forensics problem this column
/// exists to end.
#[tokio::test]
async fn a_pre_column_row_reads_back_as_unrecorded() {
    let db = Database::connect_in_memory().await.unwrap();
    db.run_migrations().await.unwrap();
    let repo = SessionRepository::new(db.pool().clone());

    let legacy = Session::new(Some("subagent: pre-column".into()), None, None);
    repo.create(&legacy).await.expect("create legacy row");

    let read_back = repo.find_by_id(legacy.id).await.unwrap().unwrap();
    assert_eq!(
        read_back.include_brain, None,
        "an unrecorded grant must not be invented as `false`"
    );
    assert_eq!(read_back.read_only, None);
}

/// The snapshot probe must stay quiet about these columns. Every existing
/// profile lacks them, so answering "yes" would re-arm the very `VACUUM INTO`
/// the heal exists to avoid — the reasoning `heals_would_write` already records
/// for the #855 FTS heal.
#[tokio::test]
async fn the_snapshot_probe_ignores_the_grant_columns() {
    let db = Database::connect_in_memory().await.unwrap();
    db.run_migrations().await.unwrap();
    let total = MIGRATION_SQL.len() as i64;

    drop_grant_columns(&db).await;

    let loud = db
        .pool()
        .get()
        .await
        .unwrap()
        .interact(move |conn| crate::db::migration_heal::heals_would_write(conn, total))
        .await
        .unwrap()
        .unwrap();
    assert!(
        !loud,
        "the grant columns must not request a snapshot: a nullable ADD COLUMN \
         touches no rows, and every existing profile lacks them, so asking \
         would re-arm the 331 s snapshot on every boot (#1034)"
    );
}
