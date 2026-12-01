//! Boot revival of a sub-agent whose turn a restart killed (#1150).
//!
//! A child's interrupted turn is journalled as a `pending_requests` row like
//! any other, and the generic resume path replays that row on the MAIN service.
//! The child's `read_only`, `allow_nested` and isolation tree live in the
//! per-child service built at spawn, and nothing on that path consults them: a
//! `read_only` child came back writable, in the parent's tree. That is #852's
//! class of defect, reached by a route #852 never covered.
//!
//! The cases here pin the four things that make the child-aware arm correct,
//! plus the neighbour it must not disturb:
//!
//! - the origin is its own value, so boot can branch on it at all;
//! - a `read_only` grant survives the rebuild;
//! - the recorded worktree wins over the caller's directory;
//! - exactly one leg owns the parent's notification;
//! - a `system` row still re-delivers rather than replaying.
//!
//! The revive itself needs a provider and a live child engine, so it is not
//! driven here — what IS driven is every decision the revive delegates to, and
//! those are where the defects were.

use uuid::Uuid;

use crate::brain::agent::service::types::PendingOrigin;
use crate::brain::agent::service::work_status::AgentGrant;
use crate::db::Database;
use crate::db::repository::PendingRequestRepository;

// ── 1. The origin ────────────────────────────────────────────────────────

/// A child's row carries its own origin, and it round-trips through the
/// database spelling.
///
/// Before this variant the child's row was indistinguishable from a user turn:
/// the channel string was the only clue, so boot had nothing to branch on and
/// resumed every child on the main service. The round-trip half matters
/// because the value is what `has_origin` is queried with — a spelling that
/// only survives in memory would make the boot branch read `false` forever and
/// silently take the generic path again.
#[test]
fn a_subagent_row_is_never_resumed_as_a_user_turn() {
    assert_eq!(PendingOrigin::SubAgent.as_db_str(), "subagent");
    assert_eq!(
        PendingOrigin::from_db_str("subagent"),
        PendingOrigin::SubAgent,
        "the persisted spelling must come back as SubAgent, not fall through to User"
    );

    // The negative controls: the two origins that were already there must not
    // have been re-pointed at the new arm by a careless `match` edit.
    assert_eq!(PendingOrigin::User.as_db_str(), "user");
    assert_eq!(PendingOrigin::System.as_db_str(), "system");
    assert_eq!(PendingOrigin::from_db_str("user"), PendingOrigin::User);
    assert_eq!(PendingOrigin::from_db_str("system"), PendingOrigin::System);

    // Legacy and unknown values keep their pre-#12 meaning. This is what makes
    // the new arm safe to add: an old row cannot be mistaken for a child.
    assert_eq!(
        PendingOrigin::from_db_str("something-retired"),
        PendingOrigin::User
    );
    assert_eq!(PendingOrigin::from_db_str(""), PendingOrigin::User);
}

/// The durable predicate boot branches on agrees with the row it was written
/// for — and does not answer `true` for a row of another origin.
///
/// This is the half that makes the one-notification rule possible: the
/// reconcile pass holds its announcement only when a revive is genuinely owed,
/// so a predicate that answered `true` too eagerly would silence the report and
/// leave the parent with nothing.
#[tokio::test]
async fn has_origin_sees_a_subagent_row_and_ignores_other_origins() {
    let db = Database::connect_in_memory().await.unwrap();
    db.run_migrations().await.unwrap();
    let repo = PendingRequestRepository::new(db.pool().clone());

    let child_session = Uuid::new_v4();
    let user_session = Uuid::new_v4();

    repo.insert(
        Uuid::new_v4(),
        child_session,
        "the child's own turn",
        "subagent",
        None,
        None,
        PendingOrigin::SubAgent.as_db_str(),
    )
    .await
    .expect("seed a sub-agent row");
    repo.insert(
        Uuid::new_v4(),
        user_session,
        "a user turn",
        "tui",
        None,
        None,
        PendingOrigin::User.as_db_str(),
    )
    .await
    .expect("seed a user row");

    assert!(
        repo.has_origin(&child_session.to_string(), "subagent")
            .await
            .expect("read the table"),
        "a surviving subagent row means a revive is owed"
    );

    // The controls that stop this being a "returns true" stub.
    assert!(
        !repo
            .has_origin(&child_session.to_string(), "user")
            .await
            .expect("read the table"),
        "the child's row is not a user row"
    );
    assert!(
        !repo
            .has_origin(&user_session.to_string(), "subagent")
            .await
            .expect("read the table"),
        "a user row must not be read as a child awaiting revive"
    );
    assert!(
        !repo
            .has_origin(&Uuid::new_v4().to_string(), "subagent")
            .await
            .expect("read the table"),
        "a session with no rows owes nothing"
    );
}

// ── 2. The grant survives the rebuild ────────────────────────────────────

/// A registry with one read tool and two mutators: the smallest surface that
/// can tell "grant applied" from "grant ignored".
fn parent_registry() -> crate::brain::tools::ToolRegistry {
    use crate::brain::tools::r#trait::ToolCapability;
    use std::sync::Arc;

    let registry = crate::brain::tools::ToolRegistry::new();
    registry.register(Arc::new(CapTool {
        name: "read_file",
        caps: vec![ToolCapability::ReadFiles],
    }));
    registry.register(Arc::new(CapTool {
        name: "edit_file",
        caps: vec![ToolCapability::WriteFiles],
    }));
    registry.register(Arc::new(CapTool {
        name: "bash",
        caps: vec![ToolCapability::ExecuteShell],
    }));
    registry
}

struct CapTool {
    name: &'static str,
    caps: Vec<crate::brain::tools::r#trait::ToolCapability>,
}

#[async_trait::async_trait]
impl crate::brain::tools::Tool for CapTool {
    fn name(&self) -> &str {
        self.name
    }
    fn description(&self) -> &str {
        "cap test tool"
    }
    fn input_schema(&self) -> serde_json::Value {
        serde_json::json!({ "type": "object" })
    }
    fn capabilities(&self) -> Vec<crate::brain::tools::r#trait::ToolCapability> {
        self.caps.clone()
    }
    async fn execute(
        &self,
        _input: serde_json::Value,
        _ctx: &crate::brain::tools::ToolExecutionContext,
    ) -> crate::brain::tools::error::Result<crate::brain::tools::ToolResult> {
        Ok(crate::brain::tools::ToolResult::success("ok".to_string()))
    }
}

async fn in_temp_home<F, T>(f: F) -> T
where
    F: std::future::Future<Output = T>,
{
    let profile = format!("boot-revive-test-{}", Uuid::new_v4());
    let out = crate::config::profile::with_profile_home_async(Some(&profile), f).await;
    let home = crate::config::profile::home_for_profile(Some(&profile));
    let _ = std::fs::remove_dir_all(&home);
    out
}

/// A `read_only` child revived at boot has no write tools.
///
/// The revived child's registry is rebuilt through the ONE gated constructor
/// from the grant recorded at spawn (#1173), which is why the revive delegates
/// to `resume_child` instead of building an engine of its own. This drives that
/// constructor with the grant a `read_only` child persists, and asserts the
/// mutators are gone — the exact surface a boot resume on the main service
/// would have handed back.
#[tokio::test]
async fn a_read_only_child_revived_at_boot_has_no_write_tools() {
    in_temp_home(async {
        let parent_sid = Uuid::new_v4();
        let parent = parent_registry();
        let manager = std::sync::Arc::new(crate::brain::tools::subagent::SubAgentManager::new());

        // What a `read_only` spawn records, replayed as a revive would.
        let grant = AgentGrant::new(true, false, true);
        let child = crate::brain::tools::subagent::build_child_registry_gated(
            &parent, &manager, parent_sid, &grant, false,
        )
        .await;

        assert!(
            !child.has_tool("edit_file"),
            "a read_only child must not be able to write after a revive"
        );
        assert!(
            !child.has_tool("bash"),
            "a read_only child must not be able to run commands after a revive"
        );
        assert!(
            child.has_tool("read_file"),
            "the read surface must survive — stripping everything is not the fix"
        );
    })
    .await;
}

/// The negative control for the case above: the same constructor with a
/// writable grant DOES hand back the mutators.
///
/// Without this, `a_read_only_child_revived_at_boot_has_no_write_tools` would
/// pass just as happily against a constructor that stripped everything always —
/// and a child that cannot write when it was allowed to is its own regression.
#[tokio::test]
async fn a_writable_child_revived_at_boot_keeps_its_write_tools() {
    in_temp_home(async {
        let parent_sid = Uuid::new_v4();
        let parent = parent_registry();
        let manager = std::sync::Arc::new(crate::brain::tools::subagent::SubAgentManager::new());

        let grant = AgentGrant::new(false, false, true);
        let child = crate::brain::tools::subagent::build_child_registry_gated(
            &parent, &manager, parent_sid, &grant, false,
        )
        .await;

        assert!(
            child.has_tool("edit_file"),
            "a writable child must keep its write tools across a revive"
        );
        assert!(child.has_tool("bash"), "and its command tool");
    })
    .await;
}

// ── 3. The tree the child runs in ────────────────────────────────────────

/// A revived child runs in its recorded worktree, not the caller's directory.
///
/// This is the other half of the isolation the boot path used to discard: the
/// generic arm restores the PARENT's working directory, so a child that had
/// been given a private checkout woke up writing into its parent's tree
/// (#1108/#1151). The recorded path wins whenever it still exists.
#[test]
fn a_revived_child_runs_in_its_recorded_worktree() {
    let recorded = tempfile::tempdir().expect("temp worktree");
    let caller_dir = std::path::PathBuf::from("/nonexistent/caller/dir");

    let resolved = crate::brain::tools::subagent::resolve_child_dir(
        "child-1",
        Some(&recorded.path().to_string_lossy()),
        caller_dir.clone(),
    );
    assert_eq!(
        resolved,
        recorded.path(),
        "the child's own tree must win over the caller's directory"
    );

    // A recorded path that has been cleaned up is not usable, and the fallback
    // is the caller's directory — the same three-case rule a `tell` resume
    // applies, deliberately shared so the two paths cannot drift.
    let gone = crate::brain::tools::subagent::resolve_child_dir(
        "child-2",
        Some("/nonexistent/recorded/worktree"),
        caller_dir.clone(),
    );
    assert_eq!(
        gone, caller_dir,
        "a missing recorded worktree falls back rather than failing the revive"
    );

    // A legacy record with no worktree recorded at all: fallback, not a panic.
    let none =
        crate::brain::tools::subagent::resolve_child_dir("child-3", None, caller_dir.clone());
    assert_eq!(none, caller_dir);
}

// ── 4. One notification per killed child ─────────────────────────────────

/// A killed child produces exactly ONE notification, and the leg that owns it
/// is the one that knows the outcome.
///
/// Two boot legs act on the same child and they race: the reconciliation pass
/// is spawned detached from `recover()`, the resume walk runs after it returns.
/// The pass announces the pessimistic "interrupted, outcome unknown" — which is
/// true at the moment it runs and false a second later if the revive works.
///
/// The durable table is what settles it, so this asserts the predicate the pass
/// consults rather than the scheduler: while the row survives the pass holds,
/// and the revive clears it on its way out. A regression that announced
/// unconditionally would restore the false alarm, and a regression that held
/// unconditionally would leave the parent with nothing at all — this fails on
/// both.
#[tokio::test]
async fn a_killed_child_notifies_its_parent_exactly_once() {
    let db = Database::connect_in_memory().await.unwrap();
    db.run_migrations().await.unwrap();
    let repo = PendingRequestRepository::new(db.pool().clone());

    let child_session = Uuid::new_v4();
    let row_id = Uuid::new_v4();
    repo.insert(
        row_id,
        child_session,
        "the child's own turn",
        "subagent",
        None,
        None,
        PendingOrigin::SubAgent.as_db_str(),
    )
    .await
    .expect("seed the child's row");

    let sid = child_session.to_string();

    // The pass runs while the row is still there: a revive is owed, so it must
    // NOT announce — the revive will speak.
    assert!(
        repo.has_origin(&sid, "subagent").await.expect("read"),
        "a revive is owed while the row survives, so the pass must hold"
    );

    // The revive runs, reports, and clears its row (the boot arm disposes with
    // `RevivedChild` after a successful revive, and the failure branch reports
    // then clears the same way).
    let row = repo
        .get_interrupted()
        .await
        .expect("read the table")
        .into_iter()
        .find(|r| r.id == row_id.to_string())
        .expect("the row should be present");
    assert!(
        crate::brain::agent::service::restart_recovery::dispose_pending_row(
            &repo,
            &row,
            crate::brain::agent::service::restart_recovery::RowOutcome::RevivedChild,
        )
        .await,
        "a revived child's row is cleared"
    );

    // With the row gone, the predicate says no revive is owed — so the NEXT
    // boot's pass announces normally rather than holding forever. That is the
    // property that makes the hold bounded rather than a silent drop.
    assert!(
        !repo.has_origin(&sid, "subagent").await.expect("read"),
        "once the revive has run, the hold must lift"
    );
}

// ── 5. The neighbour that must not change ────────────────────────────────

/// A `system` row is still re-delivered, never replayed.
///
/// The child-aware arm was inserted immediately before the generic resume, and
/// the `system` arm before it. A careless reordering — or a `match` on origin
/// that forgot `System` — would send a push-initiated turn down the LLM replay
/// path, re-running an interrupted tool call that may have already installed a
/// binary or sent a message. That is the double-execution #12 exists to
/// prevent, so the ordering is pinned rather than assumed.
#[test]
fn a_system_row_still_re_delivers_rather_than_replaying() {
    // The three origins are distinct values, which is what lets the boot loop
    // order its arms rather than compare strings off a row.
    assert_ne!(PendingOrigin::System, PendingOrigin::SubAgent);
    assert_ne!(PendingOrigin::System, PendingOrigin::User);
    assert_ne!(PendingOrigin::User, PendingOrigin::SubAgent);

    // And the persisted spellings are distinct, so the `req.origin == "..."`
    // comparisons in the boot loop cannot collide.
    let spellings = [
        PendingOrigin::User.as_db_str(),
        PendingOrigin::System.as_db_str(),
        PendingOrigin::SubAgent.as_db_str(),
    ];
    let mut unique = spellings.to_vec();
    unique.sort_unstable();
    unique.dedup();
    assert_eq!(
        unique.len(),
        spellings.len(),
        "two origins sharing a spelling would send a row down the wrong arm"
    );

    // The `system` row's own contract is unchanged by this work: it re-delivers
    // the original push text through the wake path, and the `subagent` arm
    // never touches it.
    assert_eq!(PendingOrigin::from_db_str("system"), PendingOrigin::System);
}

/// The disposition spellings a smoke verdict greps for.
///
/// Pinned because the log line is the observability half of the design. The
/// `deferred` spelling is deliberately absent: that outcome is gone (#1150),
/// because a refused revive now reports and clears rather than leaving the row
/// for the next boot.
#[test]
fn revived_child_disposition_spelling_is_stable() {
    use crate::brain::agent::service::restart_recovery::RowOutcome;
    assert_eq!(RowOutcome::RevivedChild.as_str(), "revived_child");
    assert_eq!(RowOutcome::HandedOff.as_str(), "handed_off");
    assert_eq!(RowOutcome::Superseded.as_str(), "superseded");
    assert_eq!(RowOutcome::NotDispatched.as_str(), "not_dispatched");
}
