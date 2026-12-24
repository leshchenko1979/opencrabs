//! `session_notify` surface and delivery reporting (PR #1207, issue #1203).
//!
//! The tool is a thin wrapper over `deliver_to_session`, so what matters here
//! is its contract: the schema it advertises, and that it reports a PARKED
//! delivery as queued rather than as a missing route. Parking arrived with
//! #1206, after this tool was written against a two-state bool.
//!
//! #574 then split that park in two, because the two cases only LOOK alike:
//! a session WITH a binding whose channel has not claimed it since restart
//! still parks as queued, while a session with NO binding at all is refused
//! outright — no channel can ever claim it, so its park would be permanent
//! and its success receipt a lie. Both halves are pinned below; the second
//! is the control that keeps the refusal from swallowing real deliveries.

use uuid::Uuid;

use crate::brain::agent::QueuedUserMessage;
use crate::brain::agent::service::restart_recovery::{expect_channel_route, test_guard};
use crate::brain::agent::service::session_routes::{
    ChannelOwnership, Delivery, deliver_to_session, register_channel_owner_probe,
    register_session_route, register_turn_probe,
};
use crate::brain::tools::session::SessionNotifyTool;
use crate::brain::tools::r#trait::{Tool, ToolExecutionContext};
use crate::db::models::Session;
use crate::db::{
    BindingOrigin, Database, NotifyQueueRepository, SessionBindingRepository, SessionRepository,
};
use crate::services::ServiceContext;

fn msg() -> QueuedUserMessage {
    QueuedUserMessage {
        context_text: "[session-notify from=x]\n\nbody".to_string(),
        display_text: "notify".to_string(),
        origin: crate::brain::agent::PushOrigin::Other,
        bg_meta: None,
        history_text: None,
    }
}

#[tokio::test]
#[expect(clippy::await_holding_lock)]
async fn absent_session_fails_loudly_without_queue_residue() {
    let _guard = test_guard();
    let db = Database::connect_in_memory().await.expect("in-memory DB");
    db.run_migrations().await.expect("migrations");
    let absent = Uuid::new_v4();
    let mut context = ToolExecutionContext::new(Uuid::new_v4());
    context.service_context = Some(ServiceContext::new(db.pool().clone()));

    let result = SessionNotifyTool
        .execute(
            serde_json::json!({"target_session": absent.to_string(), "message": "probe"}),
            &context,
        )
        .await
        .expect("tool returns a verdict");

    assert!(
        !result.success,
        "absent session must fail loudly: {result:?}"
    );
    assert_eq!(
        result.metadata.get("notify_state").map(String::as_str),
        Some("undeliverable")
    );
    assert_eq!(
        result.metadata.get("notify_reason").map(String::as_str),
        Some("no_such_session")
    );
    // A failing verdict carries its text in `error`, not `output`:
    // `ToolResult::error` deliberately leaves `output` empty, and
    // `build_tool_result_content` renders `error` to the caller
    // (tool_loop.rs). Asserting on `output` here would pass on a verdict
    // that told the model nothing — which is the defect this test exists to
    // catch, so read the field the caller actually reads.
    let detail = result.error.as_deref().unwrap_or_default();
    assert!(detail.contains("a2a_send"), "got: {detail:?}");
    assert!(
        NotifyQueueRepository::new(db.pool().clone())
            .all()
            .await
            .expect("queue query")
            .is_empty(),
        "a rejected target must never leave durable queue residue"
    );
}

#[tokio::test]
#[expect(clippy::await_holding_lock)]
async fn existing_unbound_session_is_refused_without_queue_residue() {
    // #574, refusal half. A session with no `session_bindings` row can never
    // drain a queue: no channel can ever claim it. Pre-#574 the tool knew
    // that and still returned a SUCCESS receipt while parking the message
    // permanently — the park outlived every restart, because nothing could
    // ever clear it.
    let _guard = test_guard();
    let db = Database::connect_in_memory().await.expect("in-memory DB");
    db.run_migrations().await.expect("migrations");
    let target = Session::new(Some("headless target".into()), None, None);
    SessionRepository::new(db.pool().clone())
        .create(&target)
        .await
        .expect("seed session");
    // The in-memory awaiting-channel mark is kept DELIBERATELY. Pre-fix it is
    // what made `deliver_to_session` park this target and the tool report
    // success, so the setup is what makes this test a discriminator rather
    // than a restatement of the assertion. The refusal must fire before that
    // park is ever reached, which is why no queue row may survive.
    crate::brain::agent::service::restart_recovery::expect_channel_route(target.id);

    let mut context = ToolExecutionContext::new(Uuid::new_v4());
    context.service_context = Some(ServiceContext::new(db.pool().clone()));
    let result = SessionNotifyTool
        .execute(
            serde_json::json!({"target_session": target.id.to_string(), "message": "probe"}),
            &context,
        )
        .await
        .expect("tool returns a verdict");

    assert!(
        !result.success,
        "an unbound target must fail loudly instead of parking: {result:?}"
    );
    assert_eq!(
        result.metadata.get("notify_state").map(String::as_str),
        Some("undeliverable")
    );
    assert_eq!(
        result.metadata.get("notify_reason").map(String::as_str),
        Some("unclaimed_no_binding")
    );
    // Same field discipline as the absent-session test above: a failing
    // verdict carries its text in `error`, and asserting on `output` would
    // pass on a verdict that told the model nothing.
    let detail = result.error.as_deref().unwrap_or_default();
    assert!(detail.contains("a2a_send"), "got: {detail:?}");
    assert!(
        NotifyQueueRepository::new(db.pool().clone())
            .all()
            .await
            .expect("queue query")
            .is_empty(),
        "a refused target must never leave durable queue residue"
    );
}

#[tokio::test]
#[expect(clippy::await_holding_lock)]
async fn bound_but_unclaimed_session_still_parks_as_awaiting_channel_claim() {
    // #574, park half — the control for the refusal above. A session that HAS
    // a binding but whose channel has not claimed it since restart is exactly
    // what the durable queue exists for (#1206): it will be delivered as soon
    // as that channel next binds. Collapsing this arm into the refusal would
    // silently drop real deliveries, so it is pinned separately.
    let _guard = test_guard();
    let db = Database::connect_in_memory().await.expect("in-memory DB");
    db.run_migrations().await.expect("migrations");
    let target = Session::new(Some("channel-bound target".into()), None, None);
    SessionRepository::new(db.pool().clone())
        .create(&target)
        .await
        .expect("seed session");
    SessionBindingRepository::new(db.pool().clone())
        .upsert(
            target.id.to_string(),
            "telegram",
            "12345",
            Some(40695),
            BindingOrigin::Text,
        )
        .await
        .expect("seed binding");
    crate::brain::agent::service::restart_recovery::expect_channel_route(target.id);

    let mut context = ToolExecutionContext::new(Uuid::new_v4());
    context.service_context = Some(ServiceContext::new(db.pool().clone()));
    let result = SessionNotifyTool
        .execute(
            serde_json::json!({"target_session": target.id.to_string(), "message": "probe"}),
            &context,
        )
        .await
        .expect("tool returns a verdict");

    assert!(
        result.success,
        "a bound-but-unclaimed session must still park: {result:?}"
    );
    assert_eq!(
        result.metadata.get("notify_state").map(String::as_str),
        Some("queued")
    );
    assert_eq!(
        result.metadata.get("notify_reason").map(String::as_str),
        Some("awaiting_channel_claim")
    );
    assert!(result.output.contains("has not claimed it since"));
}

#[tokio::test]
#[expect(clippy::await_holding_lock)]
async fn unbound_session_with_a_live_route_still_delivers() {
    // #574, control for the refusal's PREDICATE. A durable binding is how a
    // session survives a restart; it is not the only way to be REACHABLE. A
    // channel holding the session right now has registered an in-memory
    // route, so refusing on the binding alone would reject a live,
    // deliverable target. This pins that the refusal does not fire there.
    let _guard = test_guard();
    let db = Database::connect_in_memory().await.expect("in-memory DB");
    db.run_migrations().await.expect("migrations");
    let target = Session::new(Some("live but unbound".into()), None, None);
    SessionRepository::new(db.pool().clone())
        .create(&target)
        .await
        .expect("seed session");
    let delivered = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counter = delivered.clone();
    register_session_route(
        target.id,
        std::sync::Arc::new(move |_id, _queued| {
            counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }),
    );

    let mut context = ToolExecutionContext::new(Uuid::new_v4());
    context.service_context = Some(ServiceContext::new(db.pool().clone()));
    let result = SessionNotifyTool
        .execute(
            serde_json::json!({"target_session": target.id.to_string(), "message": "probe"}),
            &context,
        )
        .await
        .expect("tool returns a verdict");

    assert!(
        result.success,
        "a session with a live route is reachable and must deliver: {result:?}"
    );
    assert_eq!(
        result.metadata.get("notify_state").map(String::as_str),
        Some("delivered")
    );
    assert_eq!(
        delivered.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "the registered route callback must actually have been invoked"
    );
}

#[tokio::test]
// The guard serializes suites touching the process-global parked-queue state
// (#1206); holding it across the tool `.await` below is the entire point —
// the awaited region must not interleave with another test's park.
#[allow(clippy::await_holding_lock)]
async fn test_notify_pushes_carry_sessionnotify_origin_for_topic_echo() {
    // #1221 notify lane: the Telegram resume callback echoes only origins it
    // knows about, so the tool must tag its pushes SessionNotify — the silent
    // Other default keeps every session_notify push invisible in topics.
    let _guard = test_guard();
    let session = Uuid::new_v4();
    let captured: std::sync::Arc<std::sync::Mutex<Option<QueuedUserMessage>>> =
        std::sync::Arc::new(std::sync::Mutex::new(None));
    let sink = captured.clone();
    crate::brain::agent::service::session_routes::register_session_route(
        session,
        std::sync::Arc::new(move |_id, queued| {
            *sink.lock().unwrap() = Some(queued);
        }),
    );

    let context = crate::brain::tools::r#trait::ToolExecutionContext::new(Uuid::new_v4());
    let outcome = SessionNotifyTool
        .execute(
            serde_json::json!({"target_session": session.to_string(), "message": "ping"}),
            &context,
        )
        .await;
    assert!(outcome.is_ok(), "delivery should succeed: {outcome:?}");
    let queued = captured.lock().unwrap().take().expect("message enqueued");
    assert_eq!(
        queued.origin,
        crate::brain::agent::PushOrigin::SessionNotify,
        "#1221: Other-tagged notify pushes never earn an echo bubble"
    );
}

#[test]
fn test_schema_requires_target_and_message() {
    let tool = SessionNotifyTool;
    assert_eq!(tool.name(), "session_notify");
    assert!(!tool.requires_approval());
    assert!(!tool.description().is_empty());

    let schema = tool.input_schema();
    let required: Vec<&str> = schema["required"]
        .as_array()
        .expect("required list")
        .iter()
        .map(|v| v.as_str().expect("required entry is a string"))
        .collect();
    // #1273 moved `message` off required so status calls validate; #1301
    // added `target` (an oc:// URL) as the alternative to `target_session`,
    // so the target is checked at execute time and nothing is unconditionally
    // required.
    assert!(required.is_empty(), "required: {required:?}");
    assert!(schema["properties"]["target_session"].is_object());
    assert!(
        schema["properties"]["target"].is_null(),
        "no separate target key"
    );
    assert!(schema["properties"]["reply"].is_object());
    assert!(schema["properties"]["sender_name"].is_object());
    assert!(schema["properties"]["message"].is_object());
}

#[test]
fn target_session_schema_states_the_process_boundary_and_the_bridge() {
    // #419: the same-process/profile constraint lived only in the runtime
    // refusal, so a lane discovered the boundary by FAILING A CALL. The
    // schema the caller reads before deciding the argument must name the
    // boundary, the refusal verdict it returns, and the sanctioned bridge.
    let schema = SessionNotifyTool.input_schema();
    let desc = schema["properties"]["target_session"]["description"]
        .as_str()
        .expect("target_session description");
    assert!(desc.contains("Same process"), "boundary missing: {desc}");
    assert!(desc.contains("no_route"), "verdict name missing: {desc}");
    assert!(desc.contains("a2a_send"), "bridge tool missing: {desc}");
}

#[test]
fn test_a_parked_delivery_is_not_a_missing_route() {
    // The distinction the tool reports on: a session whose channel has not
    // claimed it since a restart holds the message rather than losing it.
    let _guard = test_guard();
    let session = Uuid::new_v4();

    expect_channel_route(session);

    let outcome = deliver_to_session(session, msg(), false);
    assert_eq!(
        outcome,
        Delivery::Parked,
        "#1206: a park is queued, not lost — reporting it as a missing route \
         tells the caller the opposite of what happened"
    );
}

#[test]
fn test_headless_parking_fallback_reports_parked_not_delivered() {
    let _guard = test_guard();
    crate::brain::agent::service::session_routes::clear_local_route();
    let session = Uuid::new_v4();
    crate::brain::agent::service::session_routes::register_headless_parking_route(
        crate::brain::agent::service::restart_recovery::parking_route(),
    );
    assert_eq!(
        deliver_to_session(session, msg(), false),
        Delivery::Parked,
        "#88: falling back to parking in headless mode must return Delivery::Parked, not Delivered"
    );
    crate::brain::agent::service::session_routes::clear_local_route();
}

#[test]
fn test_interactive_local_fallback_reports_delivered() {
    let _guard = test_guard();
    crate::brain::agent::service::session_routes::clear_local_route();
    let session = Uuid::new_v4();
    let delivered_count = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let dc = delivered_count.clone();
    crate::brain::agent::service::session_routes::register_local_route(std::sync::Arc::new(
        move |_id, _msg| {
            dc.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        },
    ));
    assert_eq!(
        deliver_to_session(session, msg(), false),
        Delivery::Delivered,
        "Interactive TUI local route returns Delivered"
    );
    assert_eq!(delivered_count.load(std::sync::atomic::Ordering::SeqCst), 1);
    crate::brain::agent::service::session_routes::clear_local_route();
}

// ── In-flight gate (fork #13) ────────────────────────────────────────────
//
// #373 retired the delivery mode that made this refusal the DEFAULT, so no
// production caller passes `interrupt=false` any more — the notify tool, the
// A2A handler, cron and the quiet-batch release all queue instead. The
// refusal itself is retained at this API level for a caller that asks for it
// explicitly; this test pins that contract, not the default.

#[test]
fn test_inflight_target_refuses_without_interrupt() {
    let _guard = test_guard();
    let session = Uuid::new_v4();
    expect_channel_route(session);
    register_turn_probe(session, std::sync::Arc::new(|| true));
    assert_eq!(
        deliver_to_session(session, msg(), false),
        Delivery::RefusedInFlight {
            redirected_to: None
        },
        "#13: an explicit interrupt=false must still refuse a mid-turn target"
    );
}

#[test]
fn test_interrupt_true_delivers_to_inflight_target() {
    let _guard = test_guard();
    let session = Uuid::new_v4();
    expect_channel_route(session);
    register_turn_probe(session, std::sync::Arc::new(|| true));
    // Parked, not delivered: the channel route is expected but unclaimed, so
    // the point here is only that the gate let the message THROUGH.
    assert_eq!(
        deliver_to_session(session, msg(), true),
        Delivery::Parked,
        "#13: interrupt=true rides today's queue-for-boundary semantics"
    );
}

#[test]
fn test_idle_target_delivers_without_interrupt() {
    let _guard = test_guard();
    let session = Uuid::new_v4();
    expect_channel_route(session);
    register_turn_probe(session, std::sync::Arc::new(|| false));
    assert_eq!(
        deliver_to_session(session, msg(), false),
        Delivery::Parked,
        "#13: idle target — the gate never engages"
    );
}

#[test]
fn test_no_probe_fails_open() {
    let _guard = test_guard();
    let session = Uuid::new_v4();
    expect_channel_route(session);
    // No probe registered: a surface without turn state must stay notifyable.
    assert_eq!(
        deliver_to_session(session, msg(), false),
        Delivery::Parked,
        "#13: unknown turn state fails open — never refuse on missing semantics"
    );
}

#[tokio::test]
#[expect(clippy::await_holding_lock)]
async fn test_tool_default_queues_to_inflight_target() {
    let _guard = test_guard();
    let session = Uuid::new_v4();
    let captured: std::sync::Arc<std::sync::Mutex<Option<QueuedUserMessage>>> =
        std::sync::Arc::new(std::sync::Mutex::new(None));
    let sink = captured.clone();
    crate::brain::agent::service::session_routes::register_session_route(
        session,
        std::sync::Arc::new(move |_id, queued| {
            *sink.lock().unwrap() = Some(queued);
        }),
    );
    register_turn_probe(session, std::sync::Arc::new(|| true));

    let context = crate::brain::tools::r#trait::ToolExecutionContext::new(Uuid::new_v4());
    let outcome = SessionNotifyTool
        .execute(
            serde_json::json!({"target_session": session.to_string(), "message": "ping"}),
            &context,
        )
        .await;
    let result = outcome.expect("tool executes");
    // #373: this is the whole point of the change. A default notify to a
    // mid-turn target used to be REFUSED — reported as a failed hand-off —
    // because the default mode was `now`. It must now queue for the target's
    // next tool-loop boundary, which is the turn-end behaviour.
    assert!(
        result.success,
        "a mid-turn target must QUEUE the default delivery, not refuse it: {:?}",
        result.error
    );
    assert!(
        captured.lock().unwrap().is_some(),
        "#373: the message must actually reach the route, not be dropped"
    );
}

#[tokio::test]
#[expect(clippy::await_holding_lock)]
async fn test_tool_interrupt_param_reaches_delivery() {
    let _guard = test_guard();
    let session = Uuid::new_v4();
    let captured: std::sync::Arc<std::sync::Mutex<Option<QueuedUserMessage>>> =
        std::sync::Arc::new(std::sync::Mutex::new(None));
    let sink = captured.clone();
    crate::brain::agent::service::session_routes::register_session_route(
        session,
        std::sync::Arc::new(move |_id, queued| {
            *sink.lock().unwrap() = Some(queued);
        }),
    );
    register_turn_probe(session, std::sync::Arc::new(|| true));

    let context = crate::brain::tools::r#trait::ToolExecutionContext::new(Uuid::new_v4());
    let outcome = SessionNotifyTool
        .execute(
            serde_json::json!({
                "target_session": session.to_string(),
                "message": "ping",
                "interrupt": true
            }),
            &context,
        )
        .await;
    assert!(
        outcome.expect("tool executes").success,
        "interrupt=true must deliver"
    );
    let queued = captured.lock().unwrap().take().expect("message enqueued");
    assert!(
        !queued
            .context_text
            .contains("queued while you were working"),
        "framing is added by the channel queue branch, not by the tool"
    );
}

// ── Channel-ownership gate (fork #17) + redirect (fork #19) ─────────────
//
// A session REPLACED on its chat/topic (idle-timeout reset creates a
// successor) keeps its delivery route — routes are UUID-keyed and never
// evicted. Without the gate any push wakes the replaced session into the
// successor's conversation. The gate is the OUTERMOST check: it guards who
// owns the channel, not the target's turn state, so `interrupt` does not
// override it. Unknown ownership fails open, same posture as the turn gate.
//
// Occupied no longer REFUSES (#19): the message is REDIRECTED to the
// occupant — the session that owns the channel now — with a provenance
// frame on its context text, up to a 3-hop cap (cycle insurance), then
// parked. The original `interrupt` flag is honored against the FINAL
// target after redirecting.

#[test]
fn test_occupied_channel_redirects_delivery_to_occupant() {
    let _guard = test_guard();
    let session = Uuid::new_v4();
    let occupant = Uuid::new_v4();
    let captured: std::sync::Arc<std::sync::Mutex<Option<QueuedUserMessage>>> =
        std::sync::Arc::new(std::sync::Mutex::new(None));
    let sink = captured.clone();
    register_channel_owner_probe(
        session,
        std::sync::Arc::new(move || ChannelOwnership::Occupied { occupant }),
    );
    register_session_route(
        occupant,
        std::sync::Arc::new(move |_id, queued| {
            *sink.lock().unwrap() = Some(queued);
        }),
    );
    let outcome = deliver_to_session(session, msg(), false);
    assert_eq!(
        outcome,
        Delivery::Redirected { to: occupant },
        "#19: an occupied channel redirects to the occupant — delivered, never refused"
    );
    let queued = captured
        .lock()
        .unwrap()
        .take()
        .expect("occupant got the message");
    let frame = format!(
        "[redirected — originally for session {session}, which no longer owns this channel]"
    );
    assert!(
        queued.context_text.starts_with(&frame),
        "#19: the successor must see the provenance frame: {}",
        queued.context_text
    );
}

#[test]
fn test_occupied_channel_redirects_even_with_interrupt() {
    let _guard = test_guard();
    let session = Uuid::new_v4();
    let occupant = Uuid::new_v4();
    register_channel_owner_probe(
        session,
        std::sync::Arc::new(move || ChannelOwnership::Occupied { occupant }),
    );
    register_session_route(occupant, std::sync::Arc::new(|_id, _queued| {}));
    assert_eq!(
        deliver_to_session(session, msg(), true),
        Delivery::Redirected { to: occupant },
        "#19: interrupt overrides the TURN gate only — never channel ownership; \
         the redirect still happens"
    );
}

#[test]
fn test_ownership_gate_outranks_turn_gate() {
    let _guard = test_guard();
    let session = Uuid::new_v4();
    let occupant = Uuid::new_v4();
    register_turn_probe(session, std::sync::Arc::new(|| true));
    register_channel_owner_probe(
        session,
        std::sync::Arc::new(move || ChannelOwnership::Occupied { occupant }),
    );
    register_session_route(occupant, std::sync::Arc::new(|_id, _queued| {}));
    // Mid-turn AND replaced: the redirect wins — the message goes to the
    // occupant, whose own turn state (not the dead session's) gates it.
    assert_eq!(
        deliver_to_session(session, msg(), false),
        Delivery::Redirected { to: occupant },
        "#19: the ownership gate runs outside the turn gate"
    );
}

#[test]
fn test_redirect_honors_interrupt_against_occupant() {
    let _guard = test_guard();
    let session = Uuid::new_v4();
    let occupant = Uuid::new_v4();
    register_channel_owner_probe(
        session,
        std::sync::Arc::new(move || ChannelOwnership::Occupied { occupant }),
    );
    // The FINAL target (the occupant) is mid-turn: the sender's original
    // `interrupt` flag gates IT, not the replaced session.
    register_turn_probe(occupant, std::sync::Arc::new(|| true));
    register_session_route(occupant, std::sync::Arc::new(|_id, _queued| {}));
    assert_eq!(
        deliver_to_session(session, msg(), false),
        Delivery::RefusedInFlight {
            redirected_to: Some(occupant)
        },
        "#19: a redirect landing on a mid-turn occupant is refused with the \
         redirect context — the sender hears where the message WOULD have gone"
    );
    assert_eq!(
        deliver_to_session(session, msg(), true),
        Delivery::Redirected { to: occupant },
        "#19: interrupt=true still delivers through the redirect"
    );
}

#[test]
fn test_redirect_hop_cap_parks_beyond_three() {
    let _guard = test_guard();
    let session = Uuid::new_v4();
    let occ1 = Uuid::new_v4();
    let occ2 = Uuid::new_v4();
    let occ3 = Uuid::new_v4();
    let occ4 = Uuid::new_v4();
    // A replacing chain: each session's channel is occupied by the next.
    register_channel_owner_probe(
        session,
        std::sync::Arc::new(move || ChannelOwnership::Occupied { occupant: occ1 }),
    );
    register_channel_owner_probe(
        occ1,
        std::sync::Arc::new(move || ChannelOwnership::Occupied { occupant: occ2 }),
    );
    register_channel_owner_probe(
        occ2,
        std::sync::Arc::new(move || ChannelOwnership::Occupied { occupant: occ3 }),
    );
    register_channel_owner_probe(
        occ3,
        std::sync::Arc::new(move || ChannelOwnership::Occupied { occupant: occ4 }),
    );
    assert_eq!(
        deliver_to_session(session, msg(), false),
        Delivery::Parked,
        "#19: hop cap 3 is cycle insurance — past it the message is parked, \
         never looped and never dropped"
    );
}

#[test]
fn test_owned_channel_passes_ownership_gate() {
    let _guard = test_guard();
    let session = Uuid::new_v4();
    expect_channel_route(session);
    register_channel_owner_probe(session, std::sync::Arc::new(|| ChannelOwnership::Owned));
    assert_eq!(
        deliver_to_session(session, msg(), false),
        Delivery::Parked,
        "#17: an owning session passes the gate — parked here only because \
         the expected route is unclaimed"
    );
}

#[test]
fn test_unknown_ownership_fails_open() {
    let _guard = test_guard();
    let session = Uuid::new_v4();
    expect_channel_route(session);
    register_channel_owner_probe(session, std::sync::Arc::new(|| ChannelOwnership::Unknown));
    assert_eq!(
        deliver_to_session(session, msg(), false),
        Delivery::Parked,
        "#17: unknown ownership fails open — never refuse on missing semantics"
    );
}

#[tokio::test]
#[expect(clippy::await_holding_lock)]
async fn test_tool_reports_redirect_to_occupant() {
    let _guard = test_guard();
    let session = Uuid::new_v4();
    let occupant = Uuid::new_v4();
    register_channel_owner_probe(
        session,
        std::sync::Arc::new(move || ChannelOwnership::Occupied { occupant }),
    );
    register_session_route(occupant, std::sync::Arc::new(|_id, _queued| {}));

    let context = crate::brain::tools::r#trait::ToolExecutionContext::new(Uuid::new_v4());
    let outcome = SessionNotifyTool
        .execute(
            serde_json::json!({"target_session": session.to_string(), "message": "ping"}),
            &context,
        )
        .await;
    let result = outcome.expect("tool executes");
    assert!(result.success, "#19: a redirect is delivery, not failure");
    let message = result.output;
    assert!(!message.is_empty(), "#19: the outcome names where it went");
    assert!(
        message.contains(&occupant.to_string()),
        "#19: must name the session that owns the channel now: {message}"
    );
    assert!(
        message.contains("Redirected"),
        "#19: must say it was redirected: {message}"
    );
}

#[tokio::test]
async fn test_ownership_mirror_tracks_channel_replacement() {
    // The sync mirror behind the telegram probe (state.rs): binding a
    // successor to the same (chat, topic) must flip the old session to
    // Occupied naming the successor, while the successor reads Owned and a
    // never-bound session reads Unknown.
    use crate::channels::telegram::TelegramState;
    let state = TelegramState::new();
    let old = Uuid::new_v4();
    let successor = Uuid::new_v4();
    let (chat, topic) = (-100_123_456_i64, Some(42_i32));

    assert_eq!(
        state.channel_ownership_of(old),
        ChannelOwnership::Unknown,
        "#17: never-bound session — no binding recorded"
    );

    state.register_session_chat(old, chat, topic).await;
    assert_eq!(state.channel_ownership_of(old), ChannelOwnership::Owned);

    // Idle-timeout replacement: same channel, new session.
    state.register_session_chat(successor, chat, topic).await;
    assert_eq!(
        state.channel_ownership_of(old),
        ChannelOwnership::Occupied {
            occupant: successor
        },
        "#17: the replaced session must see its successor by name"
    );
    assert_eq!(
        state.channel_ownership_of(successor),
        ChannelOwnership::Owned,
        "#17: the successor owns the channel it just bound"
    );
}

#[tokio::test]
async fn test_ownership_mirror_keys_dm_and_general_buckets_separately() {
    // (chat, None) buckets — DMs / non-forum groups — are channels too: a
    // replacement there must occupy exactly that bucket and no other.
    use crate::channels::telegram::TelegramState;
    let state = TelegramState::new();
    let old = Uuid::new_v4();
    let successor = Uuid::new_v4();
    let chat = 777_i64;

    state.register_session_chat(old, chat, None).await;
    state.register_session_chat(successor, chat, None).await;
    assert_eq!(
        state.channel_ownership_of(old),
        ChannelOwnership::Occupied {
            occupant: successor
        }
    );
}

#[test]
fn test_an_unroutable_session_is_reported_as_such() {
    let _guard = test_guard();
    // No local route is registered in tests, so nothing can take it.
    assert_eq!(
        deliver_to_session(Uuid::new_v4(), msg(), false),
        Delivery::NoRoute
    );
}

// ── #1301: `target_session` URL routing + reply on the notify denote ─────

#[tokio::test]
async fn target_url_session_form_takes_the_local_fast_path() {
    let session = Uuid::new_v4();
    let captured: std::sync::Arc<std::sync::Mutex<Option<QueuedUserMessage>>> =
        std::sync::Arc::new(std::sync::Mutex::new(None));
    let sink = captured.clone();
    register_session_route(
        session,
        std::sync::Arc::new(move |_id, queued| {
            *sink.lock().unwrap() = Some(queued);
        }),
    );
    let context = ToolExecutionContext::new(Uuid::new_v4());
    let outcome = SessionNotifyTool
        .execute(
            serde_json::json!({
                "target_session": format!("oc://session/{session}"),
                "message": "ping",
                "reply": "sender"
            }),
            &context,
        )
        .await
        .expect("tool executes");
    assert!(
        outcome.success,
        "local URL target must deliver: {outcome:?}"
    );
    let queued = captured.lock().unwrap().take().expect("message enqueued");
    // The header is the profile-scoped return address; the reply instruction
    // rides UNDER it — never inside the brackets.
    let profile = crate::config::profile::current_profile_name();
    let expected = format!(
        "[session-notify from=oc://profile/{profile}/session/{}]\n\
         [session-notify-ctx reply=sender]\n\
         [session-notify-reply: answer via session_notify to the from= address — not in your channel]\n\
         \nping",
        context.session_id
    );
    assert_eq!(queued.context_text, expected);
}

#[tokio::test]
async fn sender_name_rides_the_ctx_line_and_never_the_brackets() {
    let session = Uuid::new_v4();
    let captured: std::sync::Arc<std::sync::Mutex<Option<QueuedUserMessage>>> =
        std::sync::Arc::new(std::sync::Mutex::new(None));
    let sink = captured.clone();
    register_session_route(
        session,
        std::sync::Arc::new(move |_id, queued| {
            *sink.lock().unwrap() = Some(queued);
        }),
    );
    let context = ToolExecutionContext::new(Uuid::new_v4());
    let outcome = SessionNotifyTool
        .execute(
            serde_json::json!({
                "target_session": session.to_string(),
                "message": "ping",
                "sender_name": "Ops Lane"
            }),
            &context,
        )
        .await
        .expect("tool executes");
    assert!(outcome.success, "{outcome:?}");
    let queued = captured.lock().unwrap().take().expect("message enqueued");
    let (header, body) =
        crate::brain::agent::service::notify_header::parse_notify_header(&queued.context_text);
    let header = header.expect("header parses");
    assert_eq!(header.name.as_deref(), Some("Ops Lane"));
    assert_eq!(
        header.reply,
        crate::brain::agent::service::notify_header::Reply::No
    );
    assert_eq!(body, "ping");
}

#[tokio::test]
async fn own_profile_url_stays_local() {
    let session = Uuid::new_v4();
    let profile = crate::config::profile::current_profile_name();
    let captured: std::sync::Arc<std::sync::Mutex<Option<QueuedUserMessage>>> =
        std::sync::Arc::new(std::sync::Mutex::new(None));
    let sink = captured.clone();
    register_session_route(
        session,
        std::sync::Arc::new(move |_id, queued| {
            *sink.lock().unwrap() = Some(queued);
        }),
    );
    let context = ToolExecutionContext::new(Uuid::new_v4());
    let outcome = SessionNotifyTool
        .execute(
            serde_json::json!({
                "target_session": format!("oc://profile/{profile}/session/{session}"),
                "message": "ping"
            }),
            &context,
        )
        .await
        .expect("tool executes");
    assert!(outcome.success, "own-profile URL must deliver: {outcome:?}");
    assert!(captured.lock().unwrap().is_some());
}

#[tokio::test]
async fn foreign_profile_unknown_name_is_refused_without_a_dial() {
    // A profile that does not exist: the endpoint resolver refuses before any
    // network leg, and the tool reports an honest transport_error verdict.
    let context = ToolExecutionContext::new(Uuid::new_v4());
    let outcome = SessionNotifyTool
        .execute(
            serde_json::json!({
                "target_session": format!("oc://profile/definitely-not-a-profile-xyz/session/{}", Uuid::new_v4()),
                "message": "ping"
            }),
            &context,
        )
        .await
        .expect("tool returns a verdict");
    assert!(!outcome.success, "unknown profile must not succeed");
    assert_eq!(
        outcome.metadata.get("notify_state").map(String::as_str),
        Some("transport_error")
    );
    assert_eq!(
        outcome.metadata.get("notify_reason").map(String::as_str),
        Some("cross_profile_failed")
    );
    // A failing verdict carries its text in `error` (the house shape).
    let detail = outcome.error.as_deref().unwrap_or_default();
    assert!(
        detail.contains("Valid profiles") || detail.contains("Unknown profile"),
        "got: {detail:?}"
    );
}

#[tokio::test]
async fn missing_target_and_bad_reply_are_input_errors() {
    let context = ToolExecutionContext::new(Uuid::new_v4());
    let err = SessionNotifyTool
        .execute(serde_json::json!({"message": "ping"}), &context)
        .await
        .expect_err("no target is an input error");
    assert!(err.to_string().contains("target_session"), "{err}");

    let err = SessionNotifyTool
        .execute(
            serde_json::json!({
                "target_session": Uuid::new_v4().to_string(),
                "message": "ping",
                "reply": "loud"
            }),
            &context,
        )
        .await
        .expect_err("unknown reply is an input error");
    assert!(err.to_string().contains("no | sender | owner"), "{err}");
}

#[tokio::test]
async fn profile_endpoint_target_is_refused_with_a_usable_hint() {
    let context = ToolExecutionContext::new(Uuid::new_v4());
    let err = SessionNotifyTool
        .execute(
            serde_json::json!({"target_session": "oc://profile/ops", "message": "ping"}),
            &context,
        )
        .await
        .expect_err("a profile endpoint names no session");
    let text = err.to_string();
    assert!(
        text.contains("oc://profile/<name>/session/<uuid>"),
        "{text}"
    );
}
