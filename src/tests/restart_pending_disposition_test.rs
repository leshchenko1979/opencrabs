//! Per-row disposition of interrupted boot rows (#481).
//!
//! The boot loop used to wipe `pending_requests` with a blanket `clear_all()`
//! *before* it had resumed anything, so a row whose hand-off never produced a
//! report was already gone: the work disappeared with nothing left to resume
//! and nothing said about it. `dispose_pending_row` is the replacement — it
//! clears ONE row, from the arm that accounted for it.
//!
//! These cases pin that it cannot quietly behave like the wipe it replaced. A
//! regression to `clear_all` semantics would sail through a test that merely
//! counted deletions, and fails here, because every assertion is about the
//! SURVIVING set rather than the number of calls.
//!
//! `NotDispatched` is the one arm the production boot loop reaches only
//! defensively (a `session_id` that is not a UUID cannot be reached by the
//! insert path), so this file is its primary coverage.
//!
//! No ambient state is read: an in-memory database, every input supplied here,
//! no profile home and nothing taken from the environment.

use uuid::Uuid;

use crate::brain::agent::service::restart_recovery::{
    RowOutcome, dispose_pending_row, revive_outcome,
};
use crate::db::Database;
use crate::db::repository::PendingRequestRepository;
use crate::db::repository::pending_request::PendingRequest;

/// Seed one in-flight row and return the id used for it.
async fn seed(repo: &PendingRequestRepository, session_id: Uuid, body: &str) -> Uuid {
    let id = Uuid::new_v4();
    repo.insert(id, session_id, body, "tui", None, None, "user")
        .await
        .expect("seed a pending row");
    id
}

/// The ids `get_interrupted` reports, sorted so comparisons are stable.
async fn surviving(repo: &PendingRequestRepository) -> Vec<String> {
    let mut ids: Vec<String> = repo
        .get_interrupted()
        .await
        .expect("read the table")
        .into_iter()
        .map(|r| r.id)
        .collect();
    ids.sort();
    ids
}

/// Fetch one row by id, so a case can hand the real struct to the helper
/// rather than a value it assembled itself.
async fn row(repo: &PendingRequestRepository, id: Uuid) -> PendingRequest {
    repo.get_interrupted()
        .await
        .expect("read the table")
        .into_iter()
        .find(|r| r.id == id.to_string())
        .expect("row should be present")
}

fn sorted(ids: Vec<Uuid>) -> Vec<String> {
    let mut v: Vec<String> = ids.into_iter().map(|u| u.to_string()).collect();
    v.sort();
    v
}

#[tokio::test]
async fn handed_off_and_superseded_delete_only_their_own_rows() {
    let db = Database::connect_in_memory().await.unwrap();
    db.run_migrations().await.unwrap();
    let repo = PendingRequestRepository::new(db.pool().clone());

    let session_a = Uuid::new_v4();
    let session_b = Uuid::new_v4();
    let a1 = seed(&repo, session_a, "first interrupted turn").await;
    let a2 = seed(&repo, session_a, "duplicate row for the same session").await;
    let b1 = seed(&repo, session_b, "an unrelated session").await;

    assert_eq!(surviving(&repo).await, sorted(vec![a1, a2, b1]));

    // (1) HandedOff — the row whose hand-off returned goes, and nothing else.
    let row_a1 = row(&repo, a1).await;
    assert!(
        dispose_pending_row(&repo, &row_a1, RowOutcome::HandedOff).await,
        "a cleared row reports true"
    );
    assert_eq!(
        surviving(&repo).await,
        sorted(vec![a2, b1]),
        "disposing one row must leave every other row in the table"
    );

    // (2) Superseded — the duplicate goes. This is the case that would pass a
    // deletion-counting test while behaving like `clear_all`; asserting the
    // survivors is what makes the difference visible.
    let row_a2 = row(&repo, a2).await;
    assert!(dispose_pending_row(&repo, &row_a2, RowOutcome::Superseded).await);
    assert_eq!(
        surviving(&repo).await,
        sorted(vec![b1]),
        "an unrelated session's row must survive both dispositions (#481)"
    );
}

#[tokio::test]
async fn not_dispatched_reports_and_leaves_the_row() {
    let db = Database::connect_in_memory().await.unwrap();
    db.run_migrations().await.unwrap();
    let repo = PendingRequestRepository::new(db.pool().clone());

    let b1 = seed(&repo, Uuid::new_v4(), "row no boot can resume").await;
    let row_b1 = row(&repo, b1).await;

    // A row whose session_id is not a UUID has no session to deliver to, so it
    // is reported and LEFT: it is the only evidence the session was ever
    // interrupted, and erasing it would hide the one fact worth keeping.
    assert!(
        !dispose_pending_row(&repo, &row_b1, RowOutcome::NotDispatched).await,
        "NotDispatched reports false — it did not clear the row"
    );
    assert_eq!(
        surviving(&repo).await,
        sorted(vec![b1]),
        "the never-resumable row must still be present (#481)"
    );
}

/// The spellings carried into the disposition log line. Pinned because the
/// line is the observability half of the design: a future smoke verdict greps
/// for these, so renaming a variant silently breaks that reading.
#[test]
fn outcome_spellings_are_stable() {
    assert_eq!(RowOutcome::HandedOff.as_str(), "handed_off");
    assert_eq!(RowOutcome::Superseded.as_str(), "superseded");
    assert_eq!(RowOutcome::NotDispatched.as_str(), "not_dispatched");
    assert_eq!(RowOutcome::RevivedChild.as_str(), "revived_child");
    assert_eq!(RowOutcome::ReviveFailed.as_str(), "revive_failed");
}

/// A FAILED revive must not be spelled as a successful one (#1158).
///
/// Measured live 2026-12-01T16:48:28: one boot logged `could not revive a
/// sub-agent row … reason=no sub-agent record for session e47882ce-…` and then,
/// 400 µs later, `boot recovery accounted for an interrupted row … outcome=
/// "revived_child"`. The two lines described opposite outcomes, and the
/// accounting line — the one a boot reader greps — said the child came back. It
/// had not: nothing was revived, and the parent had been handed an interruption
/// report instead.
///
/// This is a behavioural assertion, not a spelling echo: it checks that the
/// failure outcome is a DIFFERENT value from the success one and that the two
/// cannot be confused by a reader, which is what a shared spelling would do.
#[test]
fn a_failed_revive_is_not_spelled_as_a_revived_child() {
    assert_ne!(
        RowOutcome::ReviveFailed,
        RowOutcome::RevivedChild,
        "the failure outcome must be its own variant, not an alias"
    );
    assert_ne!(
        RowOutcome::ReviveFailed.as_str(),
        RowOutcome::RevivedChild.as_str(),
        "a shared spelling would put the wrong word on the disposal line again"
    );
    assert_eq!(
        RowOutcome::ReviveFailed.as_str(),
        "revive_failed",
        "the word a reader greps for after a failed revive"
    );

    // The failure outcome is still a DISPOSAL: the row goes. The revive reports
    // the interruption itself before returning, so keeping the row would replay
    // a doomed revive on every boot. That behaviour is asserted below against a
    // real table rather than assumed from the variant's name.
    assert_ne!(RowOutcome::ReviveFailed, RowOutcome::NotDispatched);
}

/// The boot arm's own mapping: a failed revive must not be disposed of as a
/// revived child (#1158).
///
/// This drives the function the boot arm actually calls, so the assertion is
/// about the decision a real boot makes rather than about the variant's name.
/// The failure carries a reason string — the live one is reproduced here,
/// because a mapping that happened to answer correctly only for some shapes of
/// error would still have mislabelled the boot that filed this.
#[test]
fn the_boot_arms_failure_verdict_is_not_a_revived_child() {
    let live_reason = format!(
        "no sub-agent record for session {} — it is missing, already terminal, or not an agent",
        Uuid::new_v4()
    );

    let failed = revive_outcome(Err(live_reason));
    assert_eq!(
        failed,
        RowOutcome::ReviveFailed,
        "a failed revive must be accounted for as a failure"
    );
    assert_ne!(
        failed,
        RowOutcome::RevivedChild,
        "this is the exact mislabelling that made a broken revive read as a working one"
    );
    assert_eq!(failed.as_str(), "revive_failed");

    // The success arm is unchanged — the control that stops this from being a
    // "always ReviveFailed" stub.
    assert_eq!(revive_outcome(Ok(())), RowOutcome::RevivedChild);
    assert_eq!(revive_outcome(Ok(())).as_str(), "revived_child");
}

/// A failed revive clears its row — the same disposal, a different verdict.
///
/// The distinction #1158 adds is in the WORD, not in whether the row survives.
/// Pinned against a real table because "the row is still cleared" is the half
/// that a careless fix would break: the obvious wrong repair for a mislabelled
/// failure is to stop deleting the row, which would resurrect the
/// replay-every-boot problem the delete exists to prevent.
#[tokio::test]
async fn a_failed_revive_still_clears_its_row() {
    let db = Database::connect_in_memory().await.unwrap();
    db.run_migrations().await.unwrap();
    let repo = PendingRequestRepository::new(db.pool().clone());

    let child = Uuid::new_v4();
    repo.insert(
        Uuid::new_v4(),
        child,
        "the child's turn",
        "subagent",
        None,
        None,
        "subagent",
    )
    .await
    .expect("seed a sub-agent row");

    let row = repo
        .get_interrupted()
        .await
        .expect("read the table")
        .into_iter()
        .find(|r| r.session_id == child.to_string())
        .expect("the row should be present");

    assert!(
        dispose_pending_row(&repo, &row, RowOutcome::ReviveFailed).await,
        "a failed revive still disposes of its row"
    );
    assert!(
        surviving(&repo).await.is_empty(),
        "the row is gone: the revive already reported the interruption, so \
         nothing is left for the next boot to replay"
    );
}
