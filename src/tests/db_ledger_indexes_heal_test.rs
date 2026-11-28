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
use crate::db::migration_heal::{
    has_index, heal_drop_usage_ledger_indexes, heal_feedback_ledger_type_created_index,
};

/// The three indexes the intermediate build's create-index heal created,
/// and that the #1076 revert never dropped (#1097).
const USAGE_LEDGER_ORPHANS: [&str; 3] = [
    "idx_usage_ledger_created",
    "idx_usage_ledger_session",
    "idx_usage_ledger_provider",
];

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
    assert!(
        !run_drop_usage_ledger_heal(&db).await,
        "no usage_ledger table means nothing to drop"
    );
}

async fn run_drop_usage_ledger_heal(db: &Database) -> bool {
    db.pool()
        .get()
        .await
        .unwrap()
        .interact(|conn| heal_drop_usage_ledger_indexes(conn))
        .await
        .unwrap()
        .unwrap()
}

/// Re-create the three indexes the reverted heal left behind, exactly as the
/// intermediate build defined them.
async fn create_usage_ledger_orphans(db: &Database) {
    db.pool()
        .get()
        .await
        .unwrap()
        .interact(|conn| {
            conn.execute_batch(
                "CREATE INDEX IF NOT EXISTS idx_usage_ledger_created \
                     ON usage_ledger(created_at); \
                 CREATE INDEX IF NOT EXISTS idx_usage_ledger_session \
                     ON usage_ledger(session_id); \
                 CREATE INDEX IF NOT EXISTS idx_usage_ledger_provider \
                     ON usage_ledger(provider, cost, token_count);",
            )
        })
        .await
        .unwrap()
        .unwrap();
}

/// #1097: the drop heal removes all three orphaned indexes and reports that it
/// did, is a no-op on the second call, and leaves the #1077 feedback index —
/// which is PROVEN used by the prune — untouched.
#[tokio::test]
async fn usage_ledger_orphan_indexes_are_dropped_and_the_feedback_index_survives() {
    let db = Database::connect_in_memory().await.unwrap();
    db.run_migrations().await.unwrap();

    create_usage_ledger_orphans(&db).await;
    for index in USAGE_LEDGER_ORPHANS {
        assert!(
            index_present(&db, index).await,
            "{index} must be present before the heal runs"
        );
    }
    assert!(
        index_present(&db, "idx_feedback_ledger_type_created").await,
        "the #1077 index must be present before the heal runs"
    );

    assert!(
        run_drop_usage_ledger_heal(&db).await,
        "the heal must report true when it dropped at least one index"
    );
    for index in USAGE_LEDGER_ORPHANS {
        assert!(
            !index_present(&db, index).await,
            "{index} must be gone after the heal"
        );
    }
    assert!(
        index_present(&db, "idx_feedback_ledger_type_created").await,
        "the #1077 feedback_ledger index must survive: the prune's range walk uses it"
    );

    assert!(
        !run_drop_usage_ledger_heal(&db).await,
        "second run over the same schema must be a no-op"
    );
    assert!(
        index_present(&db, "idx_feedback_ledger_type_created").await,
        "a no-op run must not disturb the #1077 index either"
    );
}

/// A healthy schema without the orphans — every profile that never ran the
/// intermediate build — reports `false` and is left untouched.
#[tokio::test]
async fn usage_ledger_drop_heal_is_a_no_op_without_the_indexes() {
    let db = Database::connect_in_memory().await.unwrap();
    db.run_migrations().await.unwrap();

    for index in USAGE_LEDGER_ORPHANS {
        assert!(!index_present(&db, index).await);
    }
    assert!(
        !run_drop_usage_ledger_heal(&db).await,
        "no orphaned index means nothing to report"
    );
    assert!(
        index_present(&db, "idx_feedback_ledger_type_created").await,
        "the #1077 index must be unaffected by a no-op drop heal"
    );
}
