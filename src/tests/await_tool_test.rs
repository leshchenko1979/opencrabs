//! Tests for the `await` tool (#1139) — ONE wait verb over three substrates,
//! absorbing `await_external` (#344) and `task_wait` (#692).
//!
//! Two halves, kept deliberately separate.
//!
//! **The park half** asserts through the READER, never the writer. The whole
//! point of #344 is that a lane can believe it is parked while no reader can
//! ever see it, so every assertion about parking is made against what the boot
//! classifier and the periodic sweep actually read (`awaiting_for_channel`),
//! plus the `end_turn` metadata the tool loop reads at the result boundary.
//!
//! **The path-selection half** pins the design that has no `mode` parameter:
//! the tool picks block vs park from what it can observe (subject + whether
//! `wait_secs` was given), and the refusals exist so a caller cannot reach a
//! path that would strand it. A park on an id that resolves to nothing is a
//! coma with a legitimate-looking receipt, so that case must fail LOUDLY.

use crate::brain::tools::await_tool::AwaitTool;
use crate::brain::tools::r#trait::{Tool, ToolCapability, ToolExecutionContext};
use crate::db::models::Session;
use crate::db::{BindingOrigin, Database, SessionBindingRepository, SessionRepository};
use uuid::Uuid;

async fn test_db() -> Database {
    let db = Database::connect_in_memory()
        .await
        .expect("Failed to create database");
    db.run_migrations().await.expect("Failed to run migrations");
    db
}

/// Create a session row (and optionally its telegram binding).
///
/// Bindings INNER JOIN `sessions`, so both rows are required before an await
/// record can be read back by `awaiting_for_channel`.
async fn make_session(
    db: &Database,
    session: Uuid,
    binding: Option<(&str, Option<i32>)>,
) -> String {
    SessionRepository::new(db.pool().clone())
        .create(&Session {
            id: session,
            title: None,
            model: None,
            provider_name: None,
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
            archived_at: None,
            token_count: 0,
            total_cost: 0.0,
            working_directory: None,
            auto_title_attempted: false,
            project_id: None,
            channel_chat_key: None,
            parent_session_id: None,
        })
        .await
        .expect("Failed to create session row");
    let sid = session.to_string();
    if let Some((chat, thread)) = binding {
        SessionBindingRepository::new(db.pool().clone())
            .upsert(sid.clone(), "telegram", chat, thread, BindingOrigin::Text)
            .await
            .expect("Failed to upsert binding");
    }
    sid
}

fn tool_for(db: &Database) -> AwaitTool {
    AwaitTool::new(SessionBindingRepository::new(db.pool().clone()))
}

/// What the boot classifier and the sweep would read: the session ids on this
/// channel that carry an await record.
async fn awaiting(db: &Database) -> Vec<String> {
    SessionBindingRepository::new(db.pool().clone())
        .awaiting_for_channel("telegram")
        .await
        .expect("awaiting_for_channel failed")
        .into_iter()
        .map(|b| b.session_id)
        .collect()
}

/// Drive one tool call, returning the result.
async fn call(
    db: &Database,
    session: Uuid,
    input: serde_json::Value,
) -> crate::brain::tools::r#trait::ToolResult {
    let ctx = ToolExecutionContext::new(session);
    tool_for(db)
        .execute(input, &ctx)
        .await
        .expect("tool execution must not error at the Result level")
}

// ---------------------------------------------------------------- surface

#[tokio::test]
async fn name_is_await() {
    let db = test_db().await;
    assert_eq!(tool_for(&db).name(), "await");
}

#[tokio::test]
async fn description_names_all_three_subjects_and_durability() {
    let db = test_db().await;
    let d = tool_for(&db).description().to_lowercase();
    for subject in ["run", "child", "external"] {
        assert!(d.contains(subject), "must name the {subject} subject");
    }
    assert!(d.contains("park"), "must say it can park");
    assert!(d.contains("restart"), "must say it survives a restart");
    assert!(d.contains("clear"), "must tell the lane to clear it");
}

#[tokio::test]
async fn schema_exposes_set_and_clear_and_requires_action() {
    let db = test_db().await;
    let schema = tool_for(&db).input_schema();
    let actions: Vec<&str> = schema["properties"]["action"]["enum"]
        .as_array()
        .expect("action enum")
        .iter()
        .map(|v| v.as_str().expect("string"))
        .collect();
    assert_eq!(actions, vec!["set", "clear"]);
    assert_eq!(schema["required"], serde_json::json!(["action"]));
}

#[tokio::test]
async fn schema_carries_no_mode_parameter() {
    // The whole design: the tool picks the path from state it can observe. A
    // `mode` field would let a caller pick `block` while believing it is
    // restart-safe, which is the one way this merge could mislead.
    let db = test_db().await;
    let schema = tool_for(&db).input_schema();
    assert!(
        schema["properties"].get("mode").is_none(),
        "no `mode` — path selection is the tool's job, not the caller's"
    );
}

#[tokio::test]
async fn parking_never_requires_approval() {
    // A tool a lane must call every time it parks cannot cost an approval
    // round-trip, so it must stay off the destructive/open-world gate.
    let db = test_db().await;
    let hints = tool_for(&db).hints();
    assert!(!hints.destructive, "a park is additive, never destructive");
    assert!(
        hints.idempotent,
        "re-declaring a wait is the intended switch"
    );
    assert!(!hints.open_world, "it touches no external entity");
}

#[tokio::test]
async fn declares_system_modification_capability() {
    // It writes scheduling state, so it is not read-only.
    let db = test_db().await;
    let caps = tool_for(&db).capabilities();
    assert!(caps.contains(&ToolCapability::SystemModification));
}

// ------------------------------------------- acceptance: set then read back

#[tokio::test]
async fn park_makes_awaiting_for_channel_return_the_row() {
    let db = test_db().await;
    let session = Uuid::new_v4();
    let sid = make_session(&db, session, Some(("-100123", Some(249)))).await;

    let res = call(
        &db,
        session,
        serde_json::json!({"action": "set", "subject": "external", "kind": "peer_lane", "ref": "377"}),
    )
    .await;

    assert!(res.success, "park must succeed: {:?}", res.error);
    assert_eq!(awaiting(&db).await, vec![sid], "the reader must see it");
    let b = SessionBindingRepository::new(db.pool().clone())
        .awaiting_for_channel("telegram")
        .await
        .unwrap()
        .remove(0);
    assert_eq!(b.await_kind.as_deref(), Some("peer_lane"));
    assert_eq!(b.await_ref.as_deref(), Some("377"));
}

#[tokio::test]
async fn park_asks_the_loop_to_end_the_turn() {
    // The park path's whole mechanism: the record is written, then the result
    // asks the loop to end the turn. Without this the lane would sit in a
    // tool loop believing it had parked.
    let db = test_db().await;
    let session = Uuid::new_v4();
    make_session(&db, session, Some(("-100123", Some(249)))).await;

    let res = call(
        &db,
        session,
        serde_json::json!({"action": "set", "subject": "external", "kind": "peer_lane", "ref": "ops"}),
    )
    .await;

    assert!(res.success, "{:?}", res.error);
    assert!(
        res.requests_turn_end(),
        "a park must ask the loop to end the turn, got metadata {:?}",
        res.metadata
    );
    assert!(
        res.output.contains("Parked on"),
        "the note must say it parked, got: {}",
        res.output
    );
}

#[tokio::test]
async fn a_run_park_records_the_local_run_kind() {
    // `local_run` is one of the two kinds #1139 adds. Without it a lane waiting
    // on its OWN work had to misreport the kind as `external`, which made the
    // boot log and the sweep line say something untrue.
    let db = test_db().await;
    let session = Uuid::new_v4();
    make_session(&db, session, Some(("-100123", Some(249)))).await;

    let res = call(
        &db,
        session,
        serde_json::json!({"action": "set", "subject": "run", "ref": "run-abc"}),
    )
    .await;

    assert!(res.success, "{:?}", res.error);
    let b = SessionBindingRepository::new(db.pool().clone())
        .awaiting_for_channel("telegram")
        .await
        .unwrap()
        .remove(0);
    assert_eq!(
        b.await_kind.as_deref(),
        Some("local_run"),
        "a run park is a local_run, not an external"
    );
}

#[tokio::test]
async fn clear_makes_awaiting_for_channel_stop_returning_the_row() {
    let db = test_db().await;
    let session = Uuid::new_v4();
    make_session(&db, session, Some(("-100123", Some(249)))).await;

    call(
        &db,
        session,
        serde_json::json!({"action": "set", "subject": "external", "kind": "peer_lane", "ref": "377"}),
    )
    .await;
    assert_eq!(awaiting(&db).await.len(), 1);

    let res = call(&db, session, serde_json::json!({"action": "clear"})).await;
    assert!(res.success, "clear must succeed: {:?}", res.error);
    assert!(
        awaiting(&db).await.is_empty(),
        "the reader must stop seeing it"
    );
}

#[tokio::test]
async fn an_omitted_kind_on_external_defaults_to_external() {
    // `kind` is a refinement of `external`, not a requirement: a lane parking on
    // something that fits no named class must not be forced to invent one.
    let db = test_db().await;
    let session = Uuid::new_v4();
    make_session(&db, session, Some(("-100123", Some(249)))).await;

    let res = call(
        &db,
        session,
        serde_json::json!({"action": "set", "subject": "external", "ref": "something"}),
    )
    .await;
    assert!(res.success, "{:?}", res.error);

    let b = SessionBindingRepository::new(db.pool().clone())
        .awaiting_for_channel("telegram")
        .await
        .unwrap()
        .remove(0);
    assert_eq!(
        b.await_kind.as_deref(),
        Some("external"),
        "an omitted kind must store as 'external', never NULL"
    );
}

#[tokio::test]
async fn ref_is_optional_for_a_named_kind() {
    let db = test_db().await;
    let session = Uuid::new_v4();
    make_session(&db, session, Some(("-100123", Some(249)))).await;

    let res = call(
        &db,
        session,
        serde_json::json!({"action": "set", "subject": "external", "kind": "owner_gate"}),
    )
    .await;
    assert!(res.success, "ref is optional: {:?}", res.error);

    let b = SessionBindingRepository::new(db.pool().clone())
        .awaiting_for_channel("telegram")
        .await
        .unwrap()
        .remove(0);
    assert_eq!(b.await_kind.as_deref(), Some("owner_gate"));
    assert!(b.await_ref.is_none(), "an omitted ref must store as NULL");
}

// ------------------------------------------------------- path selection

#[tokio::test]
async fn a_child_with_wait_secs_is_refused_naming_status() {
    // `status` owns child blocking. Two blocking reads for one subject is the
    // duplication this merge exists to delete, so the refusal must name it.
    let db = test_db().await;
    let session = Uuid::new_v4();
    make_session(&db, session, Some(("-100123", Some(249)))).await;

    let res = call(
        &db,
        session,
        serde_json::json!({"action": "set", "subject": "child", "ref": "abc", "wait_secs": 30}),
    )
    .await;

    assert!(!res.success, "child + wait_secs must be refused");
    let err = res.error.unwrap_or_default();
    assert!(
        err.contains("status"),
        "the refusal must point at status, got: {err}"
    );
    assert!(
        awaiting(&db).await.is_empty(),
        "a refused call must record nothing"
    );
}

#[tokio::test]
async fn a_child_that_does_not_resolve_is_refused_and_records_nothing() {
    // Guard 2: a park naming a subject that does not exist is a coma with a
    // legitimate-looking receipt.
    let db = test_db().await;
    let session = Uuid::new_v4();
    make_session(&db, session, Some(("-100123", Some(249)))).await;

    let res = call(
        &db,
        session,
        serde_json::json!({"action": "set", "subject": "child", "ref": "deadbeef"}),
    )
    .await;

    assert!(!res.success, "an unresolvable child must not park");
    assert!(
        res.error.unwrap_or_default().contains("resolves"),
        "the error must say the id did not resolve"
    );
    assert!(
        awaiting(&db).await.is_empty(),
        "nothing may become readable as awaiting"
    );
}

#[tokio::test]
async fn pattern_off_the_run_subject_is_refused() {
    // `pattern` shapes a blocking return; a park returns nothing to match.
    let db = test_db().await;
    let session = Uuid::new_v4();
    make_session(&db, session, Some(("-100123", Some(249)))).await;

    let res = call(
        &db,
        session,
        serde_json::json!({"action": "set", "subject": "external", "pattern": "boom"}),
    )
    .await;

    assert!(!res.success, "pattern off-run must be refused");
    assert!(
        res.error.unwrap_or_default().contains("pattern"),
        "the error must name the field"
    );
}

#[tokio::test]
async fn an_unknown_subject_is_refused_before_any_store_write() {
    let db = test_db().await;
    let session = Uuid::new_v4();
    make_session(&db, session, Some(("-100123", Some(249)))).await;

    let res = call(
        &db,
        session,
        serde_json::json!({"action": "set", "subject": "planet", "ref": "x"}),
    )
    .await;

    assert!(!res.success, "an unknown subject must be refused");
    assert!(
        res.error.unwrap_or_default().contains("Unknown subject"),
        "the error must name the problem"
    );
    assert!(awaiting(&db).await.is_empty());
}

// ------------------------------------------------------- honesty guards

#[tokio::test]
async fn park_on_a_session_with_no_binding_is_refused_not_silently_successful() {
    // The precise lie #344 exists to remove: a lane told it is parked while
    // nothing can ever wake it, because there is no binding row to resume.
    let db = test_db().await;
    let session = Uuid::new_v4();
    make_session(&db, session, None).await;

    let res = call(
        &db,
        session,
        serde_json::json!({"action": "set", "subject": "external", "kind": "peer_lane", "ref": "377"}),
    )
    .await;

    assert!(
        !res.success,
        "an unrecordable await must not report success"
    );
    let err = res.error.unwrap_or_default();
    assert!(
        err.contains("NOT recorded"),
        "the error must say plainly that nothing was recorded, got: {err}"
    );
    assert!(
        awaiting(&db).await.is_empty(),
        "nothing may become readable as awaiting"
    );
}

#[tokio::test]
async fn an_unknown_kind_is_refused_and_records_nothing() {
    let db = test_db().await;
    let session = Uuid::new_v4();
    make_session(&db, session, Some(("-100123", Some(249)))).await;

    let res = call(
        &db,
        session,
        serde_json::json!({"action": "set", "subject": "external", "kind": "vibes", "ref": "x"}),
    )
    .await;

    assert!(!res.success, "an unknown kind must be refused");
    assert!(
        res.error.unwrap_or_default().contains("Unknown kind"),
        "the error must name the problem"
    );
    assert!(
        awaiting(&db).await.is_empty(),
        "a refused set must record nothing"
    );
}

#[tokio::test]
async fn ci_run_is_refused_because_nothing_dereferences_it() {
    // #1176: `ci_run` advertised a completion push that does not exist. The
    // sweep selects on `await_at` age alone and only LOGS the kind, so parking
    // on a CI run woke the lane at `await_stale_secs` (default 3600s), never
    // when the run finished. A lane awaiting a 10-minute gate was woken at 60.
    //
    // The honest recipe is a detached `gh run watch <id> --exit-status` awaited
    // as `subject='run'`, which has a real completion push.
    //
    // This test pins the REMOVAL: if the kind is ever re-added without also
    // wiring a real notifier, the schema would once again promise a wake the
    // mechanism cannot deliver.
    let db = test_db().await;
    let session = Uuid::new_v4();
    make_session(&db, session, Some(("-100123", Some(249)))).await;

    let res = call(
        &db,
        session,
        serde_json::json!({"action": "set", "subject": "external", "kind": "ci_run", "ref": "46754073639"}),
    )
    .await;

    assert!(
        !res.success,
        "ci_run must be refused, not silently accepted"
    );
    let err = res.error.unwrap_or_default();
    assert!(
        err.contains("Unknown kind"),
        "the error must name the problem, got: {err}"
    );
    assert!(
        awaiting(&db).await.is_empty(),
        "a refused set must record nothing"
    );
}

#[tokio::test]
async fn an_unknown_action_is_refused() {
    let db = test_db().await;
    let session = Uuid::new_v4();
    make_session(&db, session, Some(("-100123", Some(249)))).await;

    let res = call(&db, session, serde_json::json!({"action": "park"})).await;
    assert!(!res.success);
    assert!(res.error.unwrap_or_default().contains("Unknown action"));
}

#[tokio::test]
async fn clear_on_a_session_that_never_awaited_is_a_safe_no_op() {
    // Clearing is the routine "the run finished" call, and a lane may make it
    // defensively; it must not error, and it must not invent a record.
    let db = test_db().await;
    let session = Uuid::new_v4();
    make_session(&db, session, Some(("-100123", Some(249)))).await;

    let res = call(&db, session, serde_json::json!({"action": "clear"})).await;
    assert!(res.success, "clear must never error: {:?}", res.error);
    assert!(awaiting(&db).await.is_empty());
}

#[tokio::test]
async fn re_declaring_switches_the_wait_in_place() {
    // A lane moving from one CI run to the next re-declares rather than
    // clearing first, so the record must be replaced, never duplicated.
    let db = test_db().await;
    let session = Uuid::new_v4();
    let sid = make_session(&db, session, Some(("-100123", Some(249)))).await;

    call(
        &db,
        session,
        serde_json::json!({"action": "set", "subject": "external", "kind": "peer_lane", "ref": "377"}),
    )
    .await;
    call(
        &db,
        session,
        serde_json::json!({"action": "set", "subject": "external", "kind": "peer_lane", "ref": "378"}),
    )
    .await;

    let rows = awaiting(&db).await;
    assert_eq!(rows, vec![sid], "one lane must appear exactly once");
    let b = SessionBindingRepository::new(db.pool().clone())
        .awaiting_for_channel("telegram")
        .await
        .unwrap()
        .remove(0);
    assert_eq!(b.await_ref.as_deref(), Some("378"), "the latest ref wins");
}

#[tokio::test]
async fn another_sessions_await_is_untouched() {
    // The write is keyed on the calling session only.
    let db = test_db().await;
    let mine = Uuid::new_v4();
    let theirs = Uuid::new_v4();
    let mine_sid = make_session(&db, mine, Some(("-100123", Some(249)))).await;
    let theirs_sid = make_session(&db, theirs, Some(("-100456", Some(456)))).await;

    call(
        &db,
        theirs,
        serde_json::json!({"action": "set", "subject": "external", "kind": "peer_lane", "ref": "other"}),
    )
    .await;
    call(
        &db,
        mine,
        serde_json::json!({"action": "set", "subject": "external", "kind": "owner_gate", "ref": "377"}),
    )
    .await;
    call(&db, mine, serde_json::json!({"action": "clear"})).await;

    let rows = awaiting(&db).await;
    assert_eq!(
        rows,
        vec![theirs_sid],
        "clearing my own wait must leave theirs alone"
    );
    assert!(!rows.contains(&mine_sid));
}

// -------------------------------------------- the no-waiter invariant (#1036)

#[tokio::test]
async fn await_registers_no_subagent_waiter() {
    // The module doc claims `await` takes NO waiter on any path. A comment is
    // not proof, so this drives the one path where a waiter would matter — a
    // park on a CHILD — against a REAL `SubAgentManager` and reads the
    // manager's own waiter counter back.
    //
    // What it proves: the park did not call `enter_wait`, so the child's
    // completion is still PUSHED into the session. `mark_completed` returns
    // true only when nobody is waiting, and for a park the push IS the wake —
    // suppressing it is the coma this tool must not create.
    //
    // What it cannot prove: that no waiter exists anywhere else in the process.
    // The manager asserted on is the one the context was handed, and the
    // run-block path has no manager at all (a detached run has no completion
    // push to suppress, which is the whole reason `WaitGuard` is irrelevant
    // there).
    use crate::brain::tools::subagent::{SubAgent, SubAgentManager};
    use std::sync::Arc;

    let db = test_db().await;
    let session = Uuid::new_v4();
    let sid = make_session(&db, session, Some(("-100123", Some(249)))).await;

    let mgr = Arc::new(SubAgentManager::new());
    mgr.insert(SubAgent::new(
        "kid0001",
        "child-research",
        Uuid::new_v4(),
        session,
    ));
    assert_eq!(
        mgr.waiter_count("kid0001"),
        Some(0),
        "precondition: the child is on the roster and nobody waits on it yet"
    );

    let mut ctx = ToolExecutionContext::new(session);
    ctx.subagent_manager = Some(mgr.clone());

    let res = tool_for(&db)
        .execute(
            serde_json::json!({"action": "set", "subject": "child", "ref": "kid0001"}),
            &ctx,
        )
        .await
        .expect("tool execution must not error at the Result level");

    assert!(
        res.success,
        "a park on a live child must succeed: {:?}",
        res.error
    );
    assert_eq!(
        mgr.waiter_count("kid0001"),
        Some(0),
        "the park must take NO waiter: `await` parks, and for a child the push IS the wake"
    );
    assert_eq!(
        awaiting(&db).await,
        vec![sid],
        "the row must be written and be readable by the same reader the sweep uses"
    );
    assert!(
        mgr.mark_completed("kid0001", "done".to_string()),
        "the completion path must still push into the session: a registered waiter would \
         have suppressed it (#1036)"
    );
}
