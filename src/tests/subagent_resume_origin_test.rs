//! A resumed child's turn is journalled as a sub-agent turn (#1160).
//!
//! #1150 gave `pending_requests` a `subagent` origin and taught boot to branch
//! on it — but only the SPAWN path named it. `ChildRunner::run_turn_with_progress`
//! passes `PendingOrigin::SubAgent`; `ChildRunner::run_turn`, the path every
//! RESUMED round goes through (`subagent::resume` drives it), still called
//! `send_message_with_tools_and_mode`, which hardcodes `Some(PendingOrigin::User)`
//! and channel `"tui"`.
//!
//! So a child that boot had just revived wrote its next row back as a user turn.
//! Measured live 2026-12-01: `ce7ba327|subagent` became `ce7ba327|user` the
//! moment the revive began running. A second restart inside that window (the
//! revive runs a whole LLM turn) replays the row on the MAIN service with the
//! generic continuation prompt, where a `read_only` child comes back writable —
//! #852's class of defect, and exactly what `PendingOrigin::SubAgent` exists to
//! prevent.
//!
//! #1204 collapsed the two methods into one, so a resumed round now rides the
//! SAME `ChildRunner::run_turn_with_progress` the spawn round does. That is
//! stronger than the fix this file was written for: the origin is no longer
//! inherited by a resume-specific method that must remember to pass it, it is
//! inherited because there is only one call to make.
//!
//! These cases drive that one method against a real insert, and
//! read the row back from `pending_requests` from inside a tool call — the same
//! mid-turn probe `pending_resume_no_reinsert_test` uses, because a row only
//! exists WHILE its turn runs. Nothing is asserted against a formatted log line:
//! the row is the durable artefact boot reads, so the row is what is pinned.
//!
//! The negative control matters as much as the positive one: a test that made
//! every turn `subagent` would satisfy the first case while breaking user turns
//! outright, so `a_normal_user_turn_is_still_journalled_as_a_user_turn` asserts
//! the other half of the discrimination.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use async_trait::async_trait;
use uuid::Uuid;

use crate::brain::agent::ProgressCallback;
use crate::brain::agent::service::AgentService;
use crate::brain::tools::subagent::{ChildRunner, ChildTurn};
use crate::brain::tools::{Tool, ToolCapability, ToolExecutionContext, ToolRegistry, ToolResult};
use crate::db::{Database, PendingRequestRepository, Pool};
use crate::services::{ServiceContext, SessionService};
use crate::tests::agent_service_mocks::MockProviderWithNamedTool;

/// What the probe saw in `pending_requests` while the turn was running.
#[derive(Default, Clone)]
struct ObservedRow {
    origin: Option<String>,
    channel: Option<String>,
}

/// Reads the live `pending_requests` row for the running session and records
/// its origin and channel. Fires once per turn from the mock provider.
struct PendingRowProbe {
    pool: Pool,
    observed: Arc<std::sync::Mutex<ObservedRow>>,
    ran: Arc<AtomicUsize>,
}

#[async_trait]
impl Tool for PendingRowProbe {
    fn name(&self) -> &str {
        "pending_row_probe"
    }

    fn description(&self) -> &str {
        "Reads the running session's pending_requests row"
    }

    fn input_schema(&self) -> serde_json::Value {
        serde_json::json!({ "type": "object", "properties": {} })
    }

    fn capabilities(&self) -> Vec<ToolCapability> {
        vec![]
    }

    fn requires_approval(&self) -> bool {
        false
    }

    async fn execute(
        &self,
        _input: serde_json::Value,
        context: &ToolExecutionContext,
    ) -> crate::brain::tools::Result<ToolResult> {
        let repo = PendingRequestRepository::new(self.pool.clone());
        if let Ok(Some(row)) = repo.find_latest_for_session(context.session_id).await {
            let mut slot = self.observed.lock().unwrap();
            slot.origin = Some(row.origin);
            slot.channel = Some(row.channel);
        }
        self.ran.fetch_add(1, Ordering::SeqCst);
        Ok(ToolResult::success("probed".to_string()))
    }
}

/// A service whose one tool reports the pending row it can see, plus the
/// session to run turns on.
async fn probe_service(
    pool: Pool,
) -> (
    Arc<AgentService>,
    Uuid,
    Arc<std::sync::Mutex<ObservedRow>>,
    Arc<AtomicUsize>,
) {
    let context = ServiceContext::new(pool.clone());
    let session = SessionService::new(context.clone())
        .create_session(Some("Resume-path origin".to_string()))
        .await
        .expect("create the session the turn runs on");

    let observed = Arc::new(std::sync::Mutex::new(ObservedRow::default()));
    let ran = Arc::new(AtomicUsize::new(0));
    let registry = ToolRegistry::new();
    registry.register(Arc::new(PendingRowProbe {
        pool,
        observed: observed.clone(),
        ran: ran.clone(),
    }));

    let svc = Arc::new(
        AgentService::new_for_test(
            Arc::new(MockProviderWithNamedTool::new("pending_row_probe")),
            context,
        )
        .await
        .with_tool_registry(Arc::new(registry))
        .with_auto_approve_tools(true),
    );
    (svc, session.id, observed, ran)
}

// ── 1. The resume path ───────────────────────────────────────────────────

/// A resumed round records `origin = "subagent"`.
///
/// This drives `ChildRunner::run_turn_with_progress` — the one method BOTH entry
/// paths call since #1204, and the exact one `subagent::resume` drives for every
/// round of a resumed child — so a regression to
/// `send_message_with_tools_and_mode` fails here, at the row boot reads.
#[tokio::test]
async fn a_resumed_child_turn_is_journalled_as_a_subagent_turn() {
    let db = Database::connect_in_memory().await.unwrap();
    db.run_migrations().await.unwrap();
    let pool = db.pool().clone();

    let (svc, session_id, observed, ran) = probe_service(pool.clone()).await;

    // #1204: the progress callback is a required argument now, not an option
    // the resume path could leave unset — that omission IS the defect the merge
    // closes. The stub is empty because this case pins the journal row, not the
    // progress stream.
    let progress: ProgressCallback = Arc::new(|_, _| {});

    svc.run_turn_with_progress(
        ChildTurn {
            session_id,
            prompt: "[System: resume] continue the interrupted turn".to_string(),
            model_override: None,
            cancel: tokio_util::sync::CancellationToken::new(),
        },
        progress,
    )
    .await
    .expect("the resumed turn runs");

    assert_eq!(ran.load(Ordering::SeqCst), 1, "the probe should run once");

    let seen = observed.lock().unwrap().clone();
    assert_eq!(
        seen.origin.as_deref(),
        Some("subagent"),
        "a resumed child's row must carry origin 'subagent'. With 'user' a \
         second restart inside the revive window replays it on the MAIN service, \
         where a read_only child comes back writable (#1160, #852's class)"
    );

    // The channel is pinned alongside the origin, and for the same reason the
    // fix moved it: a child's row should be identical whether it was spawned or
    // resumed. `"tui"` was the shim's hardcoded label, not a fact about the
    // child. This is safe because boot branches on `origin` BEFORE it reads any
    // channel (`src/cli/ui.rs`, the `req.origin == "subagent"` arm), and the
    // row's channel column has no other production reader.
    assert_eq!(
        seen.channel.as_deref(),
        Some("subagent"),
        "a resumed child's row must carry channel 'subagent', matching the \
         spawn path — 'tui' claimed a surface the child never had (#1160)"
    );

    // Same delete-at-exit invariant as every other tracked turn: a completed
    // resume leaves no debris for the next boot.
    let repo = PendingRequestRepository::new(pool);
    assert!(
        repo.get_interrupted().await.unwrap().is_empty(),
        "a completed resumed turn must leave no pending row behind"
    );
}

// ── 2. The negative control ──────────────────────────────────────────────

/// A normal user turn is STILL journalled as `user`.
///
/// Without this, the case above could be satisfied by making every turn
/// `subagent` — which would send ordinary user turns down the child revive arm
/// and lose their own recovery. The discrimination is the fix; either half
/// alone is a bug.
#[tokio::test]
async fn a_normal_user_turn_is_still_journalled_as_a_user_turn() {
    let db = Database::connect_in_memory().await.unwrap();
    db.run_migrations().await.unwrap();
    let pool = db.pool().clone();

    let (svc, session_id, observed, ran) = probe_service(pool.clone()).await;

    svc.send_message_with_tools_and_mode(session_id, "do the thing".to_string(), None, None)
        .await
        .expect("the user turn runs");

    assert_eq!(ran.load(Ordering::SeqCst), 1, "the probe should run once");

    let seen = observed.lock().unwrap().clone();
    assert_eq!(
        seen.origin.as_deref(),
        Some("user"),
        "a normal user turn must keep origin 'user' — the resume-path fix must \
         not reach it (#1160)"
    );
    assert_eq!(
        seen.channel.as_deref(),
        Some("tui"),
        "a normal user turn must keep the 'tui' channel label"
    );
}

// ── 3. The ONE ChildRunner method ────────────────────────────────────────

/// The ONE runner method must ride the tracked entry point, with the child's
/// origin named.
///
/// Behaviour alone cannot see this: a future edit could route the method through
/// some third path that happens to insert the right origin today and stop
/// tomorrow. Before #1204 there were two methods and the invariant worth
/// pinning was "same call, one argument different"; there is one method now, so
/// the invariant is the stronger "there is only one call site to get right".
#[test]
fn the_child_runner_method_rides_the_tracked_entry_point() {
    const RUNNER_SRC: &str = include_str!("../brain/tools/subagent_host/runner.rs");
    // Comment lines are filtered so prose that names a call cannot trip this.
    let code: Vec<&str> = RUNNER_SRC
        .lines()
        .filter(|line| !line.trim_start().starts_with("//"))
        .collect();

    assert!(
        !code
            .iter()
            .any(|line| line.contains("send_message_with_tools_and_mode(")),
        "the ChildRunner method may not ride the four-argument shim: it \
         hardcodes PendingOrigin::User and channel \"tui\", so a child's turn \
         is journalled as a user turn (#1150 spawn path, #1160 resume path)"
    );

    let tracked = code
        .iter()
        .filter(|line| line.contains("send_message_with_tools_and_callback_tracked("))
        .count();
    assert_eq!(
        tracked, 1,
        "the ONE ChildRunner method must call the tracked entry point, found \
         {tracked} — a second call site is a second origin to keep in step, \
         which is what #1204 removed (#1160)"
    );

    let subagent_origin = code
        .iter()
        .filter(|line| line.contains("PendingOrigin::SubAgent"))
        .count();
    assert_eq!(
        subagent_origin, 1,
        "the method must pass PendingOrigin::SubAgent, found {subagent_origin}"
    );

    // The seam itself. A second `run_turn`-shaped method reappearing on the
    // trait is the split growing back — and with it a path that can silently
    // stop stamping progress (#1204) or stop naming the origin (#1160).
    const TRAIT_SRC: &str = include_str!("../brain/tools/subagent/runner.rs");
    let trait_methods = TRAIT_SRC
        .lines()
        .filter(|line| line.trim_start().starts_with("async fn "))
        .count();
    assert_eq!(
        trait_methods, 1,
        "the ChildRunner trait must declare exactly one method, found \
         {trait_methods} — two methods is two run paths, and #1204 exists \
         because they drifted (#1118 superseded)"
    );
}
