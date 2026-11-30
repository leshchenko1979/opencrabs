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

/// One message-shaped mock per endpoint the delivery leg can reach, each with
/// an EXACT expectation, plus a `True` catch-all for chat actions.
///
/// Expectations are EXACT (`expect(N)`, `expect(0)` for the endpoints the arm
/// must NOT touch) because that is what makes `matched()` a real verdict:
/// `expect_at_least(0)` is trivially true at zero hits — `matched_hits` reads
/// `hits >= min` with `min = 0` — so a floor-of-zero mock reports "matched" on
/// a wire that was never touched, and the live-turn arm's negative assertion
/// (`!send.matched()`) would fail on every run while the dead-turn arm's
/// positive wait would pass without a single request (measured, gate round 1:
/// 46454303031 — the live arm panicked and the dead arm passed vacuously).
///
/// ORDER IS LOAD-BEARING: mockito resolves a request to the FIRST matching
/// mock that still expects hits, else the LAST matching mock in definition
/// order (docs.rs/mockito, `handle_request`). The endpoint-specific mocks are
/// created FIRST with exact budgets, so a `SendMessage` consumes its own mock
/// while it still has hits left; the catch-all is created LAST so requests
/// beyond an endpoint's budget fall through to `True` — which does not decode
/// as a `Message` and would read as a network error to the delivery leg. The
/// catch-all stays `expect_at_least(0)` because chat actions are
/// uncountable noise, never an assertion target.
///
/// Method segments are matched case-insensitively: teloxide 0.17 sends
/// PascalCase (`SendMessage`), the Bot API docs use lowercase.
async fn mocked_server(
    send_expect: usize,
    edit_expect: usize,
) -> (mockito::ServerGuard, mockito::Mock, mockito::Mock) {
    let mut server = mockito::Server::new_async().await;
    let send = server
        .mock(
            "POST",
            mockito::Matcher::Regex(r"(?i)/sendmessage".to_string()),
        )
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(MESSAGE_JSON)
        .expect(send_expect)
        .create_async()
        .await;
    let edit = server
        .mock(
            "POST",
            mockito::Matcher::Regex(r"(?i)/editmessagetext".to_string()),
        )
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(MESSAGE_JSON)
        .expect(edit_expect)
        .create_async()
        .await;
    // Created LAST: it only ever answers what the exact mocks above decline.
    server
        .mock("POST", mockito::Matcher::Regex(r"(?i)bot.*".to_string()))
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(r#"{"ok":true,"result":true}"#)
        .expect_at_least(0)
        .create_async()
        .await;
    (server, send, edit)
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
    // `expect(0)` on BOTH endpoints is the arm's own assertion surface: the
    // budget must still be INTACT when the test ends, because the Queue arm's
    // verdict is "nothing reached the wire" — and with an exact budget of zero
    // `matched()` reads false until a hit lands (a floor-of-zero mock reads
    // true always, see `mocked_server`'s doc). The 500 ms sleep gives a
    // wrongly-spawned delivery task time to reach the wire before the verdict.
    let (server, send, edit) = mocked_server(0, 0).await;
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
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    assert!(
        !send.matched_async().await && !edit.matched_async().await,
        "no delivery may be attempted while a live turn owns the queue"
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
    // `expect(1)` on SendMessage is the card's OWN wire shape: rich pinned off
    // → `try_send_intermediate_rich` returns `None` → the HTML fallback sends
    // the card as ONE `send_html_or_plain` chunk. The wait loop polls for the
    // hit; the final `send.assert()` then makes the count load-bearing.
    let (server, send, edit) = mocked_server(1, 0).await;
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

    // Delivery is a spawned task over a real HTTP round-trip; wait for the wire
    // hit it must produce. Bounded, and the assertion names the loss when it
    // never lands.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    let mut delivered = false;
    while std::time::Instant::now() < deadline {
        if send.matched_async().await || edit.matched_async().await {
            delivered = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert!(
        delivered,
        "the dead-turn arm must DELIVER the card (#1140) — 3 of 6 idle-merge \
         notices were lost when it only queued into a queue with no drainer"
    );
    // The exact budget makes the count load-bearing: the card lands as EXACTLY
    // one SendMessage and zero edits (rich pinned off, nothing to edit).
    send.assert_async().await;
    assert!(
        !edit.matched_async().await,
        "no edit leg may fire for a standalone card on the HTML floor"
    );
    assert!(
        queued_notices(&state).is_empty(),
        "delivery must not also leave a copy in the dead queue"
    );

    restore_config(prev);
}
