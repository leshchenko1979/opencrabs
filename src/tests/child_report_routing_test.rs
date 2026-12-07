//! A push addressed to a spawned CHILD belongs to the lane that spawned it (#192).
//!
//! Measured defect: 5 pushes sat in `notify_queue` for 49h addressed to one
//! `subagent:` session (`c46d9dcc`), re-offered at every boot and re-parked
//! every time. A child session owns no channel and nothing ever claims a route
//! for it, so the park was permanent by construction — the row could never
//! leave, and the reporter it was meant for never heard it.
//!
//! The fix has to live in the DELIVERY layer, not at the push sites, because
//! two independent legs deliver: the live path (`deliver_to_session`) and the
//! notify queue's redelivery pass (`restart_recovery::deliver_or_park`). The
//! measured rows travelled the second leg. A redirect written into only one of
//! them routes new pushes correctly while every already-parked row keeps
//! parking forever — the fix would look right and change nothing. So the rule
//! lives once, in `session_routes::redirect_child_target`, and both legs call
//! it. The tests below pin BOTH legs separately for exactly that reason.
//!
//! And the map has to be seeded from the DATABASE at boot: the stale rows were
//! written by a previous process, so nothing in memory knows those children are
//! children. `seed_child_parents` is what makes the measured rows deliverable,
//! which is why its test is here rather than left to a unit assertion.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use uuid::Uuid;

use crate::brain::agent::QueuedUserMessage;
use crate::brain::agent::service::restart_recovery::{deliver_or_park, test_guard};
use crate::brain::agent::service::session_routes::{
    Delivery, clear_child_parents, deliver_to_session, redirect_child_target,
    register_child_parent, register_session_route, seed_child_parents,
};
use crate::db::Database;

const ROUTES_SRC: &str = include_str!("../brain/agent/service/session_routes.rs");

fn msg(text: &str) -> QueuedUserMessage {
    QueuedUserMessage {
        context_text: text.to_string(),
        display_text: text.to_string(),
        origin: crate::brain::agent::PushOrigin::SubAgent,
        bg_meta: None,
        history_text: None,
    }
}

/// The shape every delivery route in this suite has: it is handed a target and
/// a queued message and returns nothing. Named so clippy's `type_complexity`
/// limit does not turn a test helper's signature into a lint failure.
type RecordingRoute = Arc<dyn Fn(Uuid, QueuedUserMessage) + Send + Sync>;

/// A route that records every text it receives, so a test can assert on the
/// exact bytes the recipient saw — the framed text, not the original.
fn recording_route() -> (RecordingRoute, Arc<AtomicUsize>) {
    let seen = Arc::new(AtomicUsize::new(0));
    let counter = seen.clone();
    let route: RecordingRoute = Arc::new(move |_id: Uuid, _queued: QueuedUserMessage| {
        counter.fetch_add(1, Ordering::SeqCst);
    });
    (route, seen)
}

async fn setup() -> Database {
    let db = Database::connect_in_memory()
        .await
        .expect("in-memory database");
    db.run_migrations().await.expect("migrations");
    db
}

async fn raw<F>(db: &Database, f: F)
where
    F: FnOnce(&rusqlite::Connection) -> rusqlite::Result<usize> + Send + 'static,
{
    db.pool()
        .get()
        .await
        .expect("pool connection")
        .interact(move |conn| f(conn))
        .await
        .expect("interact")
        .expect("raw sql");
}

/// A child session row, exactly as `create_child_session` leaves it: a normal
/// `sessions` row whose `parent_session_id` names the spawning lane.
async fn insert_child_session(db: &Database, child: Uuid, parent: Uuid) {
    let (child, parent) = (child.to_string(), parent.to_string());
    raw(db, move |conn| {
        conn.execute(
            "INSERT INTO sessions (id, created_at, updated_at, parent_session_id) \
             VALUES (?1, 1700000000, 1700000000, ?2)",
            rusqlite::params![child, parent],
        )
    })
    .await;
}

// ---------------------------------------------------------------------------
// Leg 1 — the LIVE path. This is the one a new push takes.
// ---------------------------------------------------------------------------

#[test]
fn the_live_leg_redirects_a_child_and_reports_where_it_went() {
    let _guard = test_guard();
    clear_child_parents();

    let child = Uuid::new_v4();
    let parent = Uuid::new_v4();
    register_child_parent(child, parent);
    let (route, seen) = recording_route();
    register_session_route(parent, route);

    let verdict = deliver_to_session(child, msg("the child's report"), true);

    assert_eq!(
        verdict,
        Delivery::Redirected { to: parent },
        "a delivery addressed to a child must be reported as redirected to the \
         spawning lane, not as delivered to the child — the caller's receipt is \
         how a sender learns its push went somewhere it did not name"
    );
    assert_eq!(
        seen.load(Ordering::SeqCst),
        1,
        "the parent's route must have received the push"
    );
}

// ---------------------------------------------------------------------------
// Leg 2 — the REDELIVERY path. This is the one the 5 measured rows travelled,
// and the reason a single-leg fix would not have helped them.
// ---------------------------------------------------------------------------

#[test]
fn the_redelivery_leg_redirects_a_child_and_does_not_park_it() {
    let _guard = test_guard();
    clear_child_parents();

    let child = Uuid::new_v4();
    let parent = Uuid::new_v4();
    register_child_parent(child, parent);
    let (route, seen) = recording_route();
    register_session_route(parent, route);

    let delivered = deliver_or_park(child, msg("the child's report"));

    assert!(
        delivered,
        "deliver_or_park must report success once it has redirected to the \
         parent's live route; reporting false would tell the redelivery pass \
         to keep the row, and it would park again at every boot — the \
         measured 49h loop"
    );
    assert_eq!(
        seen.load(Ordering::SeqCst),
        1,
        "the parent's route must have received the redelivered push"
    );
}

#[test]
fn a_redirected_push_carries_its_provenance_so_the_parent_knows_whose_it_is() {
    let _guard = test_guard();
    clear_child_parents();

    let child = Uuid::new_v4();
    let parent = Uuid::new_v4();
    register_child_parent(child, parent);

    // Capture the text the parent actually receives, which is the only way to
    // see the frame: the caller's own `msg` is untouched.
    let received: Arc<std::sync::Mutex<Option<String>>> = Arc::new(std::sync::Mutex::new(None));
    let slot = received.clone();
    register_session_route(
        parent,
        Arc::new(move |_id: Uuid, queued: QueuedUserMessage| {
            *slot.lock().unwrap_or_else(|e| e.into_inner()) = Some(queued.context_text);
        }),
    );

    assert!(deliver_or_park(child, msg("the child's report")));

    let text = received
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
        .expect("the parent's route must have been invoked");
    assert!(
        text.contains(&child.to_string()),
        "the frame must name the ORIGINAL addressee, or the parent cannot tell \
         which of its children the report is about; got: {text:?}"
    );
    assert!(
        text.contains("spawned child"),
        "the frame must say WHY it was redirected, not merely that it was; \
         got: {text:?}"
    );
    assert!(
        text.ends_with("the child's report"),
        "the frame is a PREFIX: the report itself must survive verbatim, or the \
         redirect has corrupted the message it was meant to deliver; got: {text:?}"
    );
}

// ---------------------------------------------------------------------------
// The control. A top-level session is the overwhelmingly common case, and it
// must be untouched: no redirect, no frame, no extra hop.
// ---------------------------------------------------------------------------

#[test]
fn a_top_level_session_is_never_redirected() {
    let _guard = test_guard();
    clear_child_parents();

    let top_level = Uuid::new_v4();
    let (target, hops) = redirect_child_target(top_level);

    assert_eq!(
        (target, hops),
        (top_level, 0),
        "a session with no parent must resolve to itself with zero hops; \
         anything else would rewrite the addressee of ordinary traffic"
    );
}

#[test]
fn a_child_whose_parent_has_no_route_still_pays_no_penalty() {
    // The seed is best-effort by design: a child whose parent is unknown (or
    // whose parent has no live route either) must degrade to today's
    // behaviour — park — and never to a lost or misdirected push.
    let _guard = test_guard();
    clear_child_parents();

    let child = Uuid::new_v4();
    let parent = Uuid::new_v4();
    register_child_parent(child, parent);

    let (target, hops) = redirect_child_target(child);
    assert_eq!(
        (target, hops),
        (parent, 1),
        "the walk must still resolve to the parent even when nobody can take it"
    );
    assert!(
        !deliver_or_park(child, msg("nobody home")),
        "with no route at the parent either, the push must park (false) rather \
         than claim a delivery that did not happen"
    );
}

// ---------------------------------------------------------------------------
// The walk must terminate. `allow_nested` (#1195) means a child's parent can
// itself be a child, so the chain is not one hop by construction and a cycle
// must not become an infinite loop on the delivery path.
// ---------------------------------------------------------------------------

#[test]
fn a_self_edge_is_refused_at_registration() {
    let _guard = test_guard();
    clear_child_parents();

    let session = Uuid::new_v4();
    register_child_parent(session, session);

    assert_eq!(
        redirect_child_target(session),
        (session, 0),
        "a session recorded as its own parent must not walk anywhere; the \
         registration is refused so the walk never sees the edge"
    );
}

#[test]
fn a_nested_chain_resolves_to_the_top_and_a_cycle_stops_at_the_cap() {
    let _guard = test_guard();
    clear_child_parents();

    // Nested child: grandchild → child → parent. The walk climbs to the lane
    // that actually owns a surface.
    let grandchild = Uuid::new_v4();
    let child = Uuid::new_v4();
    let parent = Uuid::new_v4();
    register_child_parent(grandchild, child);
    register_child_parent(child, parent);

    assert_eq!(
        redirect_child_target(grandchild),
        (parent, 2),
        "a nested child must resolve to the TOP of the chain, not to its \
         immediate parent, or the push lands on another surface-less child"
    );

    // Now poison it: make the chain cyclic. Registration refuses only a
    // self-edge, so a two-cycle is reachable — and must be survivable.
    register_child_parent(parent, grandchild);
    let (target, hops) = redirect_child_target(grandchild);
    assert!(
        hops <= 3,
        "the walk must be bounded by the hop cap even on a cycle, or a delivery \
         hangs the caller; got {hops} hops ending at {target}"
    );
}

// ---------------------------------------------------------------------------
// The boot seed. Without this the map is empty on the first boot after the
// rows were written, every measured row parks again, and the fix is inert.
// ---------------------------------------------------------------------------

#[tokio::test]
#[expect(clippy::await_holding_lock)]
async fn the_boot_seed_recognises_children_a_previous_process_spawned() {
    let _guard = test_guard();
    clear_child_parents();

    let db = setup().await;
    let child = Uuid::new_v4();
    let parent = Uuid::new_v4();
    insert_child_session(&db, child, parent).await;

    // Nothing in memory knows this child — exactly the state at boot.
    assert_eq!(
        redirect_child_target(child),
        (child, 0),
        "precondition: an unseeded registry cannot know the child, which is \
         precisely the bug"
    );

    let seeded = seed_child_parents(db.pool()).await;
    assert_eq!(
        seeded, 1,
        "the seed must register the one recorded child→parent edge"
    );
    assert_eq!(
        redirect_child_target(child),
        (parent, 1),
        "after the seed, the child's traffic resolves to the spawning lane — \
         this is what makes the already-parked rows deliverable"
    );
}

#[tokio::test]
#[expect(clippy::await_holding_lock)]
async fn a_top_level_session_is_not_seeded_as_its_own_child() {
    // The seed reads `WHERE parent_session_id IS NOT NULL`, so a top-level
    // session must not appear in the map at all. A seed that registered every
    // session (say, defaulting the parent to the session itself) would redirect
    // the whole world's traffic.
    let _guard = test_guard();
    clear_child_parents();

    let db = setup().await;
    let top_level = Uuid::new_v4();
    let top = top_level.to_string();
    raw(&db, move |conn| {
        conn.execute(
            "INSERT INTO sessions (id, title, created_at, updated_at) \
             VALUES (?1, 'top level', 1700000000, 1700000000)",
            rusqlite::params![top],
        )
    })
    .await;

    assert_eq!(seed_child_parents(db.pool()).await, 0, "nothing to seed");
    assert_eq!(
        redirect_child_target(top_level),
        (top_level, 0),
        "a top-level session must stay put after the seed"
    );
}

// ---------------------------------------------------------------------------
// Source sentinels. The boot seed sits in `recover`, which cannot be called
// from a test: it resolves its pool through the process-wide `global_pool()`
// `OnceLock` that only a real `Database::connect` sets, and it drives the
// whole recovery sequence. So the CALL SITE is pinned instead — the same
// technique `notify_queue_reap_order_test` uses for the reap ordering, and for
// the same reason: the ordering is the fix, and a test that only proves the
// parts work cannot catch the parts being wired in the wrong order.
// ---------------------------------------------------------------------------

const RECOVERY_SRC: &str = include_str!("../brain/agent/service/restart_recovery.rs");

#[test]
fn the_boot_seed_runs_before_the_notify_queue_is_redelivered() {
    let seed = RECOVERY_SRC.find("seed_child_parents(pool).await").expect(
        "`recover` must seed the child→parent registry from the database; \
             without it the map is empty on the boot that matters most — the \
             first one after the stale rows were written",
    );
    let redeliver = RECOVERY_SRC
        .find("notify_queue::redeliver_persisted().await")
        .expect("`recover` must still drain the durable notify queue");
    assert!(
        seed < redeliver,
        "the seed must run BEFORE the redelivery pass: the pass offers every \
         row immediately, so a seed that runs after it leaves this boot's \
         children unrecognised and their rows parked for another cycle"
    );
}

#[test]
fn both_delivery_legs_resolve_the_target_through_the_one_rule() {
    // The defect this whole file guards is a fix written into one leg only.
    // Both callers must go through `redirect_child_target`, and neither may
    // carry its own copy of the walk.
    let routes = ROUTES_SRC.matches("redirect_child_target(").count();
    assert!(
        routes >= 2,
        "`redirect_child_target` must be DEFINED and CALLED: a single \
         occurrence means one of the two legs stopped consulting it, which is \
         the measured bug returning"
    );
    let redelivery_calls = RECOVERY_SRC.matches("redirect_child_target(").count();
    assert_eq!(
        redelivery_calls, 1,
        "the redelivery leg must resolve through `redirect_child_target` \
         exactly once — the leg the measured rows travelled"
    );
}
