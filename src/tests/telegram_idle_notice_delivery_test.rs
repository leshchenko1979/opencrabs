//! #1140 — the idle-consolidation notice must survive the turn that spawned it.
//!
//! # The defect these tests pin
//!
//! `idle_post_turn` consolidation is spawned at the END of an agent turn and
//! applies 30 s – 3 min later. By then the turn has cancelled the edit loop,
//! the stream loop has `break`-ed on that cancel, and the terminal take has
//! already emptied `display_queue`. The `IdleCompactionSummary` arm used to
//! push the `🧹 idle merge:` card into that emptied queue — whose only
//! continuous drainer no longer exists. Measured on `cbb3de996`, ops profile,
//! 2026-11-30: of 6 idle-merge notices, 3 arrived (39–168 s late, carried by a
//! *subsequent* user message) and 3 were lost outright.
//!
//! The fix is a discriminator on `StreamingState`: `turn_live` is `true` at
//! construction and cleared inside the SAME lock guard that takes the queue, so
//! the notice arm can tell "a live `stream_loop` will drain this" from "nobody
//! will". The dead-turn case delivers through the shared intermediate pipeline
//! (`delivery::drain_remaining_display` — the same fold/promote/dedup the turn
//! tail uses, #502) instead of queueing into a queue nothing reads.
//!
//! Both arms are driven through the REAL callback `progress::build_progress_cb`
//! returns, so what is pinned is the branch a production event takes.

use std::sync::Arc;

use teloxide::types::ChatId;
use uuid::Uuid;

use crate::brain::agent::service::ProgressEvent;
use crate::channels::telegram::TelegramState;
use crate::channels::telegram::flow::{DisplayItem, StreamingState};
use crate::channels::telegram::progress::{IdleNoticeRoute, build_progress_cb, idle_notice_route};
use crate::tests::telegram_flow_telemetry_test::base_test_state;

/// A private chat: `pace_send` passes DMs through untouched, so neither the
/// send pacer nor the group quiet-window gates the delivery leg.
const CHAT: i64 = 12345;

/// A full `Message` envelope: `sendMessage`/`editMessageText` decode their
/// result into `Message`, and a bare `{"message_id":…}` fails to deserialize.
const MESSAGE_JSON: &str = r#"{"ok":true,"result":{"message_id":9001,"date":1757166400,"chat":{"id":12345,"type":"private"},"text":"ok"}}"#;

/// The Bot API's reply for a method whose result is `True` (chat actions).
const TRUE_JSON: &str = r#"{"ok":true,"result":true}"#;

type Shared = Arc<std::sync::Mutex<StreamingState>>;

/// Pin the process-wide config mirror for one test.
///
/// Two keys matter: `agent.compaction_notice` (the arm assembles no notice at
/// all when the chrome is off — #1686) and `channels.telegram.rich_messages`
/// (pinned OFF so the promoted bubble rides the HTML leg — one deterministic
/// wire shape). The mirror is a process singleton, so the house pattern
/// applies: take `registry_guard()` first, restore last.
fn pin_config() -> Arc<crate::config::Config> {
    let prev = crate::config::Config::current();
    let mut pinned: crate::config::Config =
        toml::from_str(include_str!("../../config.toml.example"))
            .expect("embedded config.toml.example must parse");
    pinned.agent.compaction_notice = true;
    pinned.channels.telegram.rich_messages = false;
    crate::config::Config::set_current(pinned);
    prev
}

fn restore_config(prev: Arc<crate::config::Config>) {
    crate::config::Config::set_current((*prev).clone());
}

/// The event the summariser emits when an idle consolidation lands.
fn summary_event() -> ProgressEvent {
    ProgressEvent::IdleCompactionSummary {
        before_pct: 71.0,
        after_pct: 34.0,
        before_tokens: 142_000,
        after_tokens: 68_000,
        // #1208: the receipt renders the budget basis; the raw pair and the
        // anchored `after_pct` stay on the event for other consumers.
        before_budget_tokens: 142_000,
        after_budget_tokens: 68_000,
        after_budget_pct: 34.0,
        segments_before: 9,
        segments_after: 3,
        elapsed: std::time::Duration::from_secs(47),
        cache_hint: None,
    }
}

/// A fixture in the shape a turn's own constructor produces, with `turn_live`
/// set by the test: `true` = the turn is still running, `false` = the terminal
/// take already ran.
fn state_with_turn(turn_live: bool) -> Shared {
    let mut s = base_test_state();
    s.display_queue.clear();
    s.sent_bubbles.clear();
    s.flow_entries.clear();
    s.open_group_msg_id = None;
    s.turn_live = turn_live;
    Arc::new(std::sync::Mutex::new(s))
}

fn queued_notices(state: &Shared) -> Vec<String> {
    let s = state.lock().unwrap_or_else(|e| e.into_inner());
    s.display_queue
        .iter()
        .filter_map(|item| match item {
            DisplayItem::Intermediate(text) => Some(text.clone()),
            _ => None,
        })
        .collect()
}

/// A bot pointed at the mockito server. `Bot::with_client` (not `Bot::new`) so
/// teloxide's default request timeout never races the delivery.
fn test_bot(server: &mockito::ServerGuard) -> teloxide::Bot {
    teloxide::Bot::with_client(
        "TESTTOKEN",
        reqwest_teloxide::Client::builder().build().unwrap(),
    )
    .set_api_url(server.url().parse().unwrap())
}

/// Every request that actually reached the mock server, in arrival order.
///
/// This is the wire instrument, and it is deliberately NOT a mock budget.
/// mockito's `matched()` cannot express "nothing was sent": `matched_hits`
/// (mockito-1.7.2/src/mock.rs:719) reads `hits >= at_least && hits <= at_most`,
/// so an `expect(0)` mock is `0 >= 0 && 0 <= 0` — TRUE before a single request
/// lands. That is why both earlier rounds failed the same way (gate rounds
/// 46454303031 and 46477395968): the live arm's `!send.matched()` was `!true`,
/// and the dead arm's wait loop broke on its first poll because the `expect(0)`
/// edit mock read "matched" on a wire nothing had touched.
///
/// A zero budget is unobservable from the serving side too: `is_missing_hits`
/// (server.rs:78) reads `hits < at_most`, so a zero-budget mock declines to
/// serve, `handle_request` (server.rs:539-551) falls through to the LAST
/// matching mock, and a stray request would be counted against the catch-all
/// while the endpoint mock still read zero hits. A budget cannot see the wire;
/// an arrival log can.
#[derive(Default)]
struct Wire {
    paths: std::sync::Mutex<Vec<String>>,
}

impl Wire {
    /// Record one arriving request. Called from `match_request`
    /// (mock.rs:327): `handle_request` (server.rs:540) evaluates
    /// `mock.matches()` for every mock on every request the listener actually
    /// received, and `matches` (server.rs:38) runs the `request_matcher` last —
    /// so this runs exactly once per arriving request, before any routing,
    /// budget or response decision.
    fn record(&self, path: &str) {
        self.paths
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(path.to_string());
    }

    /// Snapshot of the arrival log, for a failure message.
    fn paths(&self) -> Vec<String> {
        self.paths.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// How many requests of ANY kind reached the wire.
    fn total_hits(&self) -> usize {
        self.paths.lock().unwrap_or_else(|e| e.into_inner()).len()
    }

    /// How many `sendMessage` requests reached the wire.
    fn send_hits(&self) -> usize {
        self.count("sendmessage")
    }

    /// How many `editMessageText` requests reached the wire.
    fn edit_hits(&self) -> usize {
        self.count("editmessagetext")
    }

    fn count(&self, method: &str) -> usize {
        self.paths
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .filter(|path| path.to_ascii_lowercase().contains(method))
            .count()
    }
}

/// A mock server that RECORDS what it receives instead of asserting a budget.
///
/// ONE `Matcher::Any` mock, so no request can be routed past the recorder. The
/// body is chosen per path so the delivery leg sees the shape it expects: a
/// full `Message` for `sendMessage` (teloxide decodes the result into one, and
/// a bare `{"message_id":…}` fails that decode) and `True` for everything else
/// (chat actions). `with_body_from_request` (mock.rs:524) runs inside
/// `respond_with_mock` (server.rs:563) for the request that just arrived, so the
/// path it sees is the path on the wire.
///
/// `expect_at_least(0)` keeps the mock always-serving: `is_missing_hits`
/// (server.rs:78) is `hits < 0`, never true, so `handle_request` takes its
/// `matching_mocks.last_mut()` arm and every request is answered — never 501'd
/// into a teloxide retry storm that would inflate the count.
///
/// The `Mock` is returned so the caller binds it for the test's lifetime; the
/// registration lives in the server's state, and `assert_on_drop` is false
/// (server.rs:157), so dropping it neither removes nor asserts anything.
async fn wire_server() -> (mockito::ServerGuard, Arc<Wire>, mockito::Mock) {
    let mut server = mockito::Server::new_async().await;
    let wire = Arc::new(Wire::default());
    let recorder = wire.clone();
    let mock = server
        .mock("POST", mockito::Matcher::Any)
        .match_request(move |req| {
            recorder.record(req.path());
            true
        })
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body_from_request(|req| {
            if req.path().to_ascii_lowercase().contains("sendmessage") {
                MESSAGE_JSON.as_bytes().to_vec()
            } else {
                TRUE_JSON.as_bytes().to_vec()
            }
        })
        .expect_at_least(0)
        .create_async()
        .await;
    (server, wire, mock)
}

// ---------------------------------------------------------------------------
// the discriminator
// ---------------------------------------------------------------------------

/// The pure decision, both arms. This is the whole fix in one predicate: a live
/// turn drains `display_queue`, so queue; a dead one cannot, so deliver.
#[test]
fn the_route_is_queue_only_while_a_turn_is_live() {
    assert_eq!(
        idle_notice_route(true),
        IdleNoticeRoute::Queue,
        "a live turn owns a stream_loop that drains the queue"
    );
    assert_eq!(
        idle_notice_route(false),
        IdleNoticeRoute::Deliver,
        "with no drainer left, queueing is the loss #1140 measures"
    );
}

/// `turn_live` opens `true` and is cleared exactly ONCE per turn path, inside
/// the SAME guard that takes the queue.
///
/// The single-guard requirement is pinned structurally: a second lock
/// acquisition would leave a window in which the queue is empty but the state
/// still reads live, and a notice landing in that window would be queued into a
/// queue nobody drains — the exact bug, reintroduced.
#[test]
fn the_flag_opens_live_and_is_cleared_inside_the_terminal_take() {
    assert!(
        base_test_state().turn_live,
        "the shared fixture (and therefore a fresh StreamingState) opens live"
    );

    const HANDLER: &str = include_str!("../channels/telegram/handler.rs");
    const RESUME: &str = include_str!("../channels/telegram/resume.rs");
    const TAKE: &str = "std::mem::take(&mut s.display_queue)";
    const CLEAR: &str = "s.turn_live = false;";

    for (name, src) in [("handler.rs", HANDLER), ("resume.rs", RESUME)] {
        assert!(
            src.contains("turn_live: true,"),
            "{name}: the constructor must open the turn live"
        );
        assert_eq!(
            src.matches(CLEAR).count(),
            1,
            "{name}: exactly one clearing site — the terminal take"
        );
        let take = src
            .find(TAKE)
            .unwrap_or_else(|| panic!("{name}: no terminal take of display_queue"));
        let guard = src[..take]
            .rfind("let mut s = streaming.lock()")
            .unwrap_or_else(|| panic!("{name}: no lock guard before the take"));
        let clear = src.find(CLEAR).expect("clear site");
        assert!(
            take < clear && clear - take < 200,
            "{name}: `turn_live` must be cleared in the SAME guard that takes \
             the queue, not in a second acquisition"
        );
        let block_end = src[clear..]
            .find("};")
            .map(|rel| clear + rel)
            .expect("guard block end");
        assert!(
            guard < clear && clear < block_end,
            "{name}: the clear sits outside the take's guard block"
        );
    }
}

// ---------------------------------------------------------------------------
// the live arm — today's behaviour, unchanged
// ---------------------------------------------------------------------------

/// `turn_live == true` → the notice is QUEUED and nothing is delivered.
///
/// A delivery here would double-post the card: the live `stream_loop` owns
/// every item in `display_queue`.
#[tokio::test]
async fn a_live_turn_queues_the_notice_and_delivers_nothing() {
    let _guard = crate::channels::telegram::governor::test_support::registry_guard().await;
    let prev = pin_config();
    // The verdict is the ARRIVAL LOG, never a mock budget: `expect(0)` is
    // satisfied by zero hits (see `Wire`), so it cannot fail and this arm would
    // pass with a delivery on the wire. The log is appended to from inside
    // `match_request`, so an empty log means no request arrived at all.
    let (server, wire, _mock) = wire_server().await;
    let bot = test_bot(&server);
    let tg = Arc::new(TelegramState::new());
    let dir = tempfile::tempdir().expect("tempdir");
    let state = state_with_turn(true);

    let cb = build_progress_cb(&state, &bot, ChatId(CHAT), None, 200_000, &tg, dir.path());
    cb(Uuid::new_v4(), summary_event());

    let queued = queued_notices(&state);
    assert_eq!(queued.len(), 1, "the live arm enqueues exactly one notice");
    assert!(
        queued[0].contains("🧹 idle merge:"),
        "the queued item is the idle-merge card: {}",
        queued[0]
    );

    // The delivery leg is a spawned task, so give a wrongly-spawned one time to
    // reach the wire before concluding it did not. Real sleep: this runtime is
    // not paused.
    tokio::time::sleep(std::time::Duration::from_millis(750)).await;
    let seen = wire.paths();
    assert_eq!(
        wire.total_hits(),
        0,
        "no request of ANY kind may reach the wire while a live turn owns the \
         queue — a live `stream_loop` drains it, so a delivery here double-posts \
         the card. Arrived: {seen:?}"
    );
    assert_eq!(
        queued_notices(&state).len(),
        1,
        "the notice must still be waiting for the stream loop"
    );

    restore_config(prev);
}

// ---------------------------------------------------------------------------
// the dead-turn arm — the loss this issue closes
// ---------------------------------------------------------------------------

/// `turn_live == false` → nothing is queued, and the card is DELIVERED through
/// the shared drain (fold/promote/dedup, #502).
///
/// This is the measured shape: the summariser applied after the turn's terminal
/// take, so the queue had no drainer left.
#[tokio::test]
async fn a_dead_turn_delivers_the_notice_through_the_shared_drain() {
    let _guard = crate::channels::telegram::governor::test_support::registry_guard().await;
    let prev = pin_config();
    let (server, wire, _mock) = wire_server().await;
    let bot = test_bot(&server);
    let tg = Arc::new(TelegramState::new());
    let dir = tempfile::tempdir().expect("tempdir");
    let state = state_with_turn(false);

    let cb = build_progress_cb(&state, &bot, ChatId(CHAT), None, 200_000, &tg, dir.path());
    cb(Uuid::new_v4(), summary_event());

    assert!(
        queued_notices(&state).is_empty(),
        "a dead turn must NOT queue the notice — nothing would ever drain it"
    );

    // Delivery is a spawned task over a real HTTP round-trip; wait for the
    // SendMessage it must produce. Polling the ARRIVAL LOG (not `matched()`)
    // is what makes the wait real: an `expect(0)` edit mock reports "matched"
    // at zero hits, and polling that was gate round 2's bug — the loop broke on
    // its first poll at t≈0, so the delivery was never given a chance and the
    // `sendMessage` count was read before the task had run.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    while std::time::Instant::now() < deadline && wire.send_hits() == 0 {
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    // The loop exits on the request's ARRIVAL, which is recorded before the
    // response is written — so a settle window is what makes "exactly one"
    // meaningful: any second request the drain would make has time to land.
    tokio::time::sleep(std::time::Duration::from_millis(400)).await;
    let seen = wire.paths();
    assert!(
        wire.send_hits() >= 1,
        "the dead-turn arm must DELIVER the card (#1140) — 3 of 6 idle-merge \
         notices were lost when it only queued into a queue with no drainer. \
         Arrived on the wire: {seen:?}"
    );
    // The card's OWN wire shape: rich pinned off → `try_send_intermediate_rich`
    // returns `None` → the HTML fallback ships the card as ONE
    // `send_html_or_plain` chunk, and there is no open flow message to edit.
    // The counters make the count load-bearing in both directions — an extra
    // send is a double-post, an edit is the wrong plane.
    assert_eq!(
        wire.send_hits(),
        1,
        "the card lands as EXACTLY one sendMessage. Arrived: {seen:?}"
    );
    assert_eq!(
        wire.edit_hits(),
        0,
        "no edit leg may fire for a standalone card on the HTML floor. Arrived: {seen:?}"
    );
    assert!(
        queued_notices(&state).is_empty(),
        "delivery must not also leave a copy in the dead queue"
    );

    restore_config(prev);
}
