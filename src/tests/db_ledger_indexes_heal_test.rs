//! The `feedback_ledger(event_type, created_at)` index heal (#1077) — supplied
//! by a post-pass heal, NOT by a migration entry.
//!
//! **Why there is no migration.** A new entry appended to [`MIGRATION_SQL`]
//! bumps `Database::MIGRATION_COUNT`, and `needs_pre_migration_snapshot`
//! returns `true` for every profile whose `user_version` sits below the new
//! count. That re-arms the pre-migration `VACUUM INTO` — measured 331 s / 1.31
//! GB on the ops profile behind a 90 s CLI cap (#1034). An index is additive
//! and preserves every row, so it needs no snapshot at all: the heal is a
//! `sqlite_master` probe on a healthy boot and a `CREATE INDEX` only where one
//! is missing.
//!
//! `no_migration_carries_the_index` pins the first half of that decision so a
//! later merge cannot quietly re-add the entry and re-arm the snapshot; the
//! rest pins the heal's contract (create what is missing, report it, and be a
//! no-op on the second call).
//!
//! `usage_ledger`'s three indexes (#1076) were reverted: on 41,174 rows / 3.7
//! MB they bought no warm read gain against a 1.97x write tax.

use crate::db::Database;
use crate::db::database::MIGRATION_SQL;
use crate::db::migration_heal::{has_index, heal_feedback_ledger_type_created_index};

/// #1077: the index may not come from a migration.
#[test]
fn no_migration_carries_the_index() {
    let marker = "idx_feedback_ledger_type_created";
    assert!(
        !MIGRATION_SQL.iter().any(|sql| sql.contains(marker)),
        "no migration may create {marker}: a new index raises MIGRATION_COUNT and \
         re-arms the pre-migration snapshot on every profile (#1077, #1034)"
    );
}

async fn index_present(db: &Database, index: &str) -> bool {
    let name = index.to_string();
    db.pool()
        .get()
        .await
        .unwrap()
        .interact(move |conn| has_index(conn, &name))
        .await
        .unwrap()
        .unwrap()
}

async fn drop_index(db: &Database, index: &str) {
    let sql = format!("DROP INDEX IF EXISTS {index};");
    db.pool()
        .get()
        .await
        .unwrap()
        .interact(move |conn| conn.execute_batch(&sql))
        .await
        .unwrap()
        .unwrap();
}

async fn run_feedback_heal(db: &Database) -> bool {
    db.pool()
        .get()
        .await
        .unwrap()
        .interact(|conn| heal_feedback_ledger_type_created_index(conn))
        .await
        .unwrap()
        .unwrap()
}

/// `feedback_ledger(event_type, created_at)` exists after `run_migrations`
/// (the heal is in the post-pass block), and a second call is a no-op.
#[tokio::test]
async fn feedback_ledger_type_created_index_exists_and_the_heal_is_idempotent() {
    let db = Database::connect_in_memory().await.unwrap();
    db.run_migrations().await.unwrap();

    assert!(
        index_present(&db, "idx_feedback_ledger_type_created").await,
        "the composite index must exist after run_migrations"
    );
    assert!(
        !run_feedback_heal(&db).await,
        "a healthy database must make the heal a no-op"
    );

    drop_index(&db, "idx_feedback_ledger_type_created").await;
    assert!(!index_present(&db, "idx_feedback_ledger_type_created").await);
    assert!(
        run_feedback_heal(&db).await,
        "the heal must report true when it re-created the index"
    );
    assert!(index_present(&db, "idx_feedback_ledger_type_created").await);
    assert!(
        !run_feedback_heal(&db).await,
        "second run over the same schema must be a no-op"
    );
}

/// A database whose tables do not exist yet (an old image mid-migration) is
/// left alone rather than erroring: the heal early-outs on `has_table`.
#[tokio::test]
async fn heals_are_no_ops_when_the_tables_are_absent() {
    let db = Database::connect_in_memory().await.unwrap();
    // No `run_migrations`: the schema is empty.
    assert!(
        !run_feedback_heal(&db).await,
        "no feedback_ledger table means nothing to index"
    );
}
