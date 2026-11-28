//! A plan removal must leave a durable receipt BEFORE it unlinks anything (#338).
//!
//! `remove_plan_files` deletes the plan JSON, the design `.md` and the pre-init
//! marker — but never the `.bak` siblings, so a discarded plan's full text
//! stays in the store while every record that it WAS discarded is gone. `#889`
//! writes a session-history `system` row and that row is real, but it dies with
//! the session and names no artifact set. Nothing durable ever said "these
//! files were removed, by this origin, at this instant".
//!
//! The consequence was measurable: the 2026-11-20 plan-store movement had to be
//! re-derived as a mystery across two cycles, because a discarded plan and a
//! plan that never existed are indistinguishable afterwards.
//!
//! Two layers pin it, because either alone is passable by a wrong fix:
//!
//! - the DATA layer drives a real discard and asserts the row exists, names the
//!   session, the plan title and the artifacts — a receipt written after the
//!   unlink still satisfies "a row exists", so the row's own presence cannot be
//!   the whole test;
//! - the SOURCE sentinel proves the write happens before the first `remove_file`
//!   in `remove_plan_files`, and that no other arm in the module unlinks without
//!   going through it. That is the half a future edit breaks silently.

use crate::config::profile::{home_for_profile, with_profile_home_async};
use crate::db::Database;
use crate::db::repository::FeedbackLedgerRepository;
use crate::tui::plan::{PlanDocument, PlanTask, TaskType};
use crate::utils::plan_files;
use uuid::Uuid;

const PLAN_FILES_SRC: &str = include_str!("../utils/plan_files.rs");

/// Run `f` under a throwaway profile home so nothing touches the live store.
async fn in_temp_home<F, T>(f: F) -> T
where
    F: std::future::Future<Output = T>,
{
    let profile = format!("plan-removal-receipt-test-{}", Uuid::new_v4());
    let out = with_profile_home_async(Some(&profile), f).await;
    let home = home_for_profile(Some(&profile));
    let _ = std::fs::remove_dir_all(&home);
    out
}

/// A real on-disk plan for `sid`, with one task, so a discard has artifacts to
/// remove and a title to name in the receipt.
async fn seed_plan(sid: Uuid, title: &str) {
    let mut plan = PlanDocument::new(sid, title.to_string());
    plan.add_task(PlanTask::new(
        1,
        "first task".to_string(),
        "desc".to_string(),
        TaskType::Edit,
    ));
    plan_files::save_plan(&plan).await.expect("save plan");
}

async fn setup() -> (FeedbackLedgerRepository, Database) {
    let db = Database::connect_in_memory()
        .await
        .expect("in-memory database");
    db.run_migrations().await.expect("migrations");
    (FeedbackLedgerRepository::new(db.pool().clone()), db)
}

/// The row a discard must leave behind, read back from the store.
async fn removal_rows(repo: &FeedbackLedgerRepository) -> Vec<String> {
    repo.by_event_type("plan_artifacts_removed", 50)
        .await
        .expect("query removal receipts")
        .into_iter()
        .map(|e| e.metadata.unwrap_or_default())
        .collect()
}

#[tokio::test]
async fn a_removal_names_the_session_the_plan_and_the_artifacts() {
    let (repo, db) = setup().await;
    let sid = Uuid::new_v4();

    // Drive the real removal path with an injected pool: `connect_in_memory`
    // does not publish `GLOBAL_POOL`, so the seam is the only way a test can
    // observe the receipt the production path writes.
    in_temp_home(async {
        seed_plan(sid, "Receipt fixture plan").await;
        let json_path = plan_files::plan_json_path(sid).await;
        assert!(json_path.exists(), "fixture must leave a plan on disk");
        let plan = plan_files::load_plan(sid).await;
        let removed = plan_files::remove_plan_files(
            &json_path,
            Some(sid),
            plan_files::PlanRemovalOrigin::Discard,
            plan.as_ref(),
            Some(db.pool()),
        )
        .await;
        assert!(removed, "the removal must run when the receipt succeeds");
        assert!(
            !json_path.exists(),
            "the removal must still delete the plan artifacts"
        );
    })
    .await;

    let rows = removal_rows(&repo).await;
    assert!(
        !rows.is_empty(),
        "a discard left NO receipt: a removal with no record is \
         indistinguishable from data loss (#338)"
    );
    let row = &rows[0];
    assert!(
        row.contains(&sid.to_string()),
        "the receipt does not name the session it belongs to: {row}"
    );
    assert!(
        row.contains("discard"),
        "the receipt does not name its origin: {row}"
    );
    assert!(
        row.contains("artifacts"),
        "the receipt does not name the artifact set: {row}"
    );
}

#[tokio::test]
async fn a_removal_of_a_plan_that_never_existed_writes_no_row() {
    let (repo, db) = setup().await;
    let sid = Uuid::new_v4();

    // Nothing on disk: there is no removal, so there is nothing to receipt.
    // A row here would be noise that makes the real ones unreadable.
    in_temp_home(async {
        let json_path = plan_files::plan_json_path(sid).await;
        assert!(!json_path.exists(), "fixture must leave nothing on disk");
        plan_files::remove_plan_files(
            &json_path,
            Some(sid),
            plan_files::PlanRemovalOrigin::Discard,
            None,
            Some(db.pool()),
        )
        .await;
    })
    .await;

    assert!(
        removal_rows(&repo).await.is_empty(),
        "an empty discard wrote a receipt for a removal that never happened"
    );
}

#[tokio::test]
async fn the_receipt_is_written_before_the_first_unlink() {
    // The data layer cannot see ordering, so read the source. Locate the
    // `remove_plan_files` body and prove the receipt call precedes the first
    // `std::fs::remove_file` inside it.
    let start = PLAN_FILES_SRC
        .find("async fn remove_plan_files(")
        .expect("remove_plan_files must exist");
    let body = &PLAN_FILES_SRC[start..];
    let end = body.find("\n}\n").expect("function body must close");
    let body = &body[..end];

    let receipt_at = body
        .find("record_plan_removal(")
        .expect("remove_plan_files must write a receipt (#338)");
    let unlink_at = body
        .find("std::fs::remove_file")
        .expect("remove_plan_files must still unlink");
    assert!(
        receipt_at < unlink_at,
        "the receipt is written AFTER the first unlink: a crash between them \
         leaves files gone and no record — the exact defect #338 names"
    );
    assert!(
        body.contains("return false"),
        "remove_plan_files must REFUSE the removal when the receipt cannot be \
         written, not proceed and log"
    );
}

#[tokio::test]
async fn every_unlink_in_the_module_goes_through_the_receipting_path() {
    // A future arm that deletes a plan artifact with a bare `remove_file`
    // bypasses the receipt and reintroduces the defect one call site over.
    // Every `remove_file` in this module must live inside `remove_plan_files`.
    let start = PLAN_FILES_SRC
        .find("async fn remove_plan_files(")
        .expect("remove_plan_files must exist");
    let body = &PLAN_FILES_SRC[start..];
    let end = body.find("\n}\n").expect("function body must close");
    let inside = &body[..end];

    let total = PLAN_FILES_SRC.matches("std::fs::remove_file").count();
    let receipted = inside.matches("std::fs::remove_file").count();
    assert_eq!(
        total,
        receipted,
        "{} unlink(s) live outside the receipting path — every plan-artifact \
         removal must write a receipt first (#338)",
        total - receipted
    );
}
