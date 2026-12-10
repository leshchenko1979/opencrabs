//! Regression for #703: the working directory must be isolated PER SESSION.
//!
//! Before this, `AgentService` held one process-global `Arc<RwLock<PathBuf>>`
//! shared by every session. Two sessions running concurrently in different
//! directories contaminated each other: a `cd` in one moved the other's cwd,
//! so the Runtime Info prompt line and tool execution reported the wrong
//! directory (observed: an ff7_remotion session's cwd leaking into the
//! opencrabs session's prompt while the footer stayed correct).
//!
//! These lock the isolation invariants at the `AgentService` API level.

use crate::brain::agent::service::AgentService;
use crate::brain::provider::Provider;
use crate::db::Database;
use crate::services::ServiceContext;
use crate::tests::agent_service_mocks::MockProvider;
use std::path::PathBuf;
use std::sync::Arc;
use uuid::Uuid;

async fn make_service() -> AgentService {
    let db = Database::connect_in_memory().await.unwrap();
    db.run_migrations().await.unwrap();
    let context = ServiceContext::new(db.pool().clone());
    let provider: Arc<dyn Provider> = Arc::new(MockProvider);
    AgentService::new_for_test(provider, context).await
}

/// Setting one session's cwd must not move another session's cwd.
#[tokio::test]
async fn sessions_have_independent_working_directories() {
    let svc = make_service().await;
    let a = Uuid::new_v4();
    let b = Uuid::new_v4();

    svc.set_working_directory_for_session(a, PathBuf::from("/tmp/session-a"));
    svc.set_working_directory_for_session(b, PathBuf::from("/tmp/session-b"));

    assert_eq!(
        svc.get_working_directory_for_session(a),
        PathBuf::from("/tmp/session-a")
    );
    assert_eq!(
        svc.get_working_directory_for_session(b),
        PathBuf::from("/tmp/session-b")
    );

    // Move A again; B stays put — the core contamination guard.
    svc.set_working_directory_for_session(a, PathBuf::from("/tmp/session-a-moved"));
    assert_eq!(
        svc.get_working_directory_for_session(a),
        PathBuf::from("/tmp/session-a-moved")
    );
    assert_eq!(
        svc.get_working_directory_for_session(b),
        PathBuf::from("/tmp/session-b")
    );
}

/// A background session mutating ITS OWN handle (as a tool `cd` does) must not
/// move the global cwd — the seed for future sessions.
#[tokio::test]
async fn per_session_cd_does_not_move_global() {
    let svc = make_service().await;
    let global_before = svc.get_working_directory();
    let bg = Uuid::new_v4();

    // First touch seeds from the global, then a `cd`-style mutation of the
    // session's own handle diverges it.
    let handle = svc.working_dir_handle_for_session(bg);
    assert_eq!(*handle.read().unwrap(), global_before);
    *handle.write().unwrap() = PathBuf::from("/tmp/background-cd");

    assert_eq!(
        svc.get_working_directory_for_session(bg),
        PathBuf::from("/tmp/background-cd")
    );
    // Global is untouched — a brand-new session still seeds from it.
    assert_eq!(svc.get_working_directory(), global_before);
    let fresh = Uuid::new_v4();
    assert_eq!(svc.get_working_directory_for_session(fresh), global_before);
}

/// An untouched session falls back to the global cwd (channels / first turn).
#[tokio::test]
async fn untouched_session_falls_back_to_global() {
    let svc = make_service().await;
    svc.set_working_directory(PathBuf::from("/tmp/global-seed"));
    let fresh = Uuid::new_v4();
    assert_eq!(
        svc.get_working_directory_for_session(fresh),
        PathBuf::from("/tmp/global-seed")
    );
}

// ── #1223: the restore claim must survive an early cwd READ ─────────────────
//
// The restore used to be gated on `session_working_dir_unset`, i.e. "no handle
// yet". But `get_working_directory_for_session` CREATES the handle, and the
// tool loop reads the session cwd to build the prompt and the Runtime Info
// line long before it reached the restore. So the guard was always false by
// then and the persisted `sessions.working_directory` was never applied —
// every channel session silently resolved relative paths against the launch
// directory while the DB claimed the user's pick.
//
// These pin the two properties that made the old guard wrong.

/// A cwd READ creates the handle. That is the side effect that disarmed the
/// old guard, and it is why the claim cannot be inferred from handle existence.
#[tokio::test]
async fn reading_the_session_cwd_creates_its_handle() {
    let svc = make_service().await;
    let sid = Uuid::new_v4();

    assert!(
        svc.session_working_dir_unset(sid),
        "precondition: a fresh session has no handle"
    );
    let _ = svc.get_working_directory_for_session(sid);
    assert!(
        !svc.session_working_dir_unset(sid),
        "a READ must be understood as creating the handle — this is exactly what \
         made the old restore guard dead code"
    );
}

/// The claim is once per session per process, and it does not care whether a
/// handle already exists.
#[tokio::test]
async fn the_restore_claim_is_once_per_session_even_after_a_read() {
    let svc = make_service().await;
    let sid = Uuid::new_v4();

    // A surface reads the cwd before any turn entry: a channel's progress
    // callback, the prompt builder, the Runtime Info line. This is the order
    // that broke the old guard.
    let _ = svc.get_working_directory_for_session(sid);

    assert!(
        svc.claim_session_cwd_restore(sid),
        "the restore must still be claimable after an earlier read"
    );
    assert!(
        !svc.claim_session_cwd_restore(sid),
        "a second turn in the same process must not re-read the DB over a /cd \
         the user has since made"
    );
}

/// Claims are per session: one session's restore must not spend another's.
#[tokio::test]
async fn the_restore_claim_is_scoped_to_one_session() {
    let svc = make_service().await;
    let a = Uuid::new_v4();
    let b = Uuid::new_v4();

    assert!(svc.claim_session_cwd_restore(a));
    assert!(
        svc.claim_session_cwd_restore(b),
        "session b's restore is independent of session a's"
    );
}

/// Hydrating from the DB must not move the global seed — a channel chat waking
/// up in its own repo cannot drag the TUI along with it (#703, #1223).
#[tokio::test]
async fn hydrating_a_session_cwd_leaves_the_global_alone() {
    let svc = make_service().await;
    svc.set_working_directory(PathBuf::from("/tmp/global-seed-1223"));
    let sid = Uuid::new_v4();

    svc.set_session_only_working_directory(sid, PathBuf::from("/tmp/restored-1223"));

    assert_eq!(
        svc.get_working_directory_for_session(sid),
        PathBuf::from("/tmp/restored-1223")
    );
    assert_eq!(
        svc.get_working_directory(),
        PathBuf::from("/tmp/global-seed-1223"),
        "restoring one session's persisted cwd must not move the process global"
    );
}
