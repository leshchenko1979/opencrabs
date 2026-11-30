//! A session's mid-turn queue must be reachable from ANY surface's agent (#1134).
//!
//! The measured bug: boot recovery resumes every interrupted turn on the TUI
//! agent, so a resumed Telegram turn asked the TUI map for queued messages,
//! found nothing, and left the inbound message sitting in
//! `TelegramState::pending_reactions` until the end-of-turn flush — 93 minutes
//! on 2026-11-30. The queue is a property of the SESSION, so the drain table is
//! process-wide (`session_routes::QUEUE_DRAINS`), exactly as delivery routing
//! is (`SESSION_ROUTES`, #940).
//!
//! Every test here takes `session_routes::queue_drain_test_guard()`, which holds
//! the parked-queue lock the other callback suites take (so this suite cannot
//! interleave with them) AND starts the drain table empty (so a sibling's
//! `"telegram"` registration cannot answer this suite's fall-through query).

use crate::brain::agent::QueuedUserMessage;
use crate::brain::agent::service::session_routes::{queue_drain_test_guard, tui_queue_callback};
use crate::channels::telegram::TelegramState;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use uuid::Uuid;

/// The TUI's queue map, same shape as `App::queued_messages`.
type TuiQueue = Arc<Mutex<HashMap<Uuid, Vec<QueuedUserMessage>>>>;

fn empty_tui_queue() -> TuiQueue {
    Arc::new(Mutex::new(HashMap::new()))
}

fn enqueue_tui(queue: &TuiQueue, session_id: Uuid, text: &str) {
    queue
        .lock()
        .unwrap()
        .entry(session_id)
        .or_default()
        .push(QueuedUserMessage::plain(text.to_string()));
}

/// The fix, in the direction the bug was measured: a turn running on the TUI
/// agent for a Telegram-bound session reaches the channel's queue.
#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn a_tui_driven_turn_drains_a_telegram_sessions_queue() {
    let _guard = queue_drain_test_guard();
    let sid = Uuid::new_v4();
    let state = Arc::new(TelegramState::new());
    // Registers the telegram drain; the callback itself is not used here.
    let _telegram_cb = state.reaction_queue_callback();
    state.enqueue_reaction(
        sid,
        QueuedUserMessage::plain("inbound from telegram".into()),
    );

    let tui = tui_queue_callback(empty_tui_queue());
    assert_eq!(
        tui(sid).await.map(|m| m.context_text).as_deref(),
        Some("inbound from telegram"),
        "a turn on the TUI agent must see the channel's queue (#1134)"
    );
    assert!(
        tui(sid).await.is_none(),
        "the drain consumed the message — no duplicate at turn end"
    );
}

/// The mirror: a turn running on the Telegram agent for a TUI-owned session
/// reaches the TUI map. Without this half the registry is one-way and the next
/// boot-recovery shape re-opens the same hole from the other side.
#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn a_telegram_driven_turn_drains_a_tui_sessions_queue() {
    let _guard = queue_drain_test_guard();
    let sid = Uuid::new_v4();
    let tui_map = empty_tui_queue();
    enqueue_tui(&tui_map, sid, "typed in the TUI");
    let _tui_cb = tui_queue_callback(tui_map);

    let state = Arc::new(TelegramState::new());
    let cb = state.reaction_queue_callback();
    assert_eq!(
        cb(sid).await.map(|m| m.context_text).as_deref(),
        Some("typed in the TUI"),
        "the telegram callback must reach the TUI's queue too"
    );
}

/// The regression this must not introduce: the caller's OWN map keeps priority,
/// and the other surface's backlog lands at the next round-end rather than
/// being lost to the fall-through.
#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn the_own_map_is_drained_before_any_other_surface() {
    let _guard = queue_drain_test_guard();
    let sid = Uuid::new_v4();
    let state = Arc::new(TelegramState::new());
    let _telegram_cb = state.reaction_queue_callback();
    state.enqueue_reaction(sid, QueuedUserMessage::plain("telegram".into()));

    let tui_map = empty_tui_queue();
    enqueue_tui(&tui_map, sid, "tui");
    let tui = tui_queue_callback(tui_map);

    assert_eq!(
        tui(sid).await.map(|m| m.context_text).as_deref(),
        Some("tui"),
        "own map first — unchanged pre-#1134 behaviour"
    );
    assert_eq!(
        tui(sid).await.map(|m| m.context_text).as_deref(),
        Some("telegram"),
        "the other surface's backlog is injected at the NEXT round-end, not dropped"
    );
}

/// Routing is per session: consulting another surface must never hand one
/// session another session's message.
#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn a_drained_surface_never_answers_another_session() {
    let _guard = queue_drain_test_guard();
    let mine = Uuid::new_v4();
    let theirs = Uuid::new_v4();
    let state = Arc::new(TelegramState::new());
    let _telegram_cb = state.reaction_queue_callback();
    state.enqueue_reaction(theirs, QueuedUserMessage::plain("not mine".into()));

    let tui = tui_queue_callback(empty_tui_queue());
    assert!(
        tui(mine).await.is_none(),
        "an unrelated session must not drain it"
    );
    assert_eq!(
        tui(theirs).await.map(|m| m.context_text).as_deref(),
        Some("not mine"),
        "the owning session still gets it"
    );
}

/// A callback whose own map is empty asks the table for OTHER surfaces and
/// skips itself — no re-entry, no stack growth, and no double-drain when the
/// same surface is the only one registered.
#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn a_surface_skips_itself_in_the_drain_table() {
    let _guard = queue_drain_test_guard();
    let sid = Uuid::new_v4();
    let state = Arc::new(TelegramState::new());
    let cb = state.reaction_queue_callback();
    state.enqueue_reaction(sid, QueuedUserMessage::plain("once".into()));

    assert_eq!(
        cb(sid).await.map(|m| m.context_text).as_deref(),
        Some("once")
    );
    // Empty own map → falls through to the table → finds itself → SKIPS itself.
    // A missing `own` filter would loop here instead of returning.
    assert!(cb(sid).await.is_none());
}

/// Acceptance 2: the TUI's own path is UNCHANGED. A burst queued into
/// `app.queued_messages` still comes out of ONE drain as one FIFO-joined
/// message, and nothing lingers — the behaviour every TUI turn depends on.
#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn a_tui_turn_drains_its_own_burst_as_one_injection() {
    let _guard = queue_drain_test_guard();
    let sid = Uuid::new_v4();
    let tui_map = empty_tui_queue();
    enqueue_tui(&tui_map, sid, "first");
    enqueue_tui(&tui_map, sid, "second");
    let tui = tui_queue_callback(tui_map);

    let drained = tui(sid).await.expect("the burst must be drainable");
    assert_eq!(
        drained.context_text, "first\nsecond",
        "one drain answers the whole burst, in FIFO order (#1837)"
    );
    assert_eq!(
        drained.display_text, "first\nsecond",
        "the two halves are joined separately, identically for typed text"
    );
    assert!(
        tui(sid).await.is_none(),
        "nothing may linger after the single drain"
    );
}

/// The #765 regression, at the callback level: a synthetic entry's context and
/// display halves must stay apart through the drain. Collapsing them published
/// a background task's whole `[System: ...]` block into the transcript.
#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn the_tui_drain_keeps_context_and_display_halves_apart() {
    let _guard = queue_drain_test_guard();
    let sid = Uuid::new_v4();
    let tui_map = empty_tui_queue();
    tui_map
        .lock()
        .unwrap()
        .entry(sid)
        .or_default()
        .push(QueuedUserMessage::system(
            "full [System: ...] block".into(),
            "✅ bg task".into(),
        ));
    let tui = tui_queue_callback(tui_map);

    let drained = tui(sid).await.expect("synthetic entry must drain");
    assert_eq!(drained.context_text, "full [System: ...] block");
    assert_eq!(drained.display_text, "✅ bg task");
}
