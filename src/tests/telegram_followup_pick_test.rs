//! A tapped follow-up is recorded on its own block, not spoken by the bot (#844).
//!
//! Tapping a suggestion posted a new message containing the chosen text. The
//! Bot API has no send-as-user, so that bubble carries the bot's name, avatar
//! and badge, and a continuation the user chose reads as the bot saying it.
//!
//! #787 tried to fix this by prefixing the echo with a `>` quote. Quote
//! formatting sits inside a bubble that is still labelled as the bot, so the
//! attribution did not change. The block is now edited in place instead, which
//! reads as a selected control and drops the keyboard at the moment the rest of
//! the options stop working.
//!
//! Fixtures are synthetic and carry no user identifiers.

use std::sync::Arc;

use teloxide::types::MessageId;

use crate::channels::telegram::state::{MergedHost, TelegramState};
use crate::channels::telegram::suggest_options::{
    PickRewrite, SINGLE_BUTTON_MAX_UNITS, SuggestLayout, disable_button_rows, echo_fallback,
    enforce_button_fit, go_button_label, go_tier_lines, mark_picked_button, pick_layout,
    pick_rewrite, picked_block, row_fits, suggestion_rows_rich_html,
};

const CHOICE: &str = "Update the SKILL.md with the new callback routing";

#[test]
fn the_edited_block_is_not_quoted() {
    // A leading `>` is what #787 added. It renders as a quote inside a bot
    // bubble, which is the appearance being fixed.
    let block = picked_block(CHOICE, None);
    assert!(
        !block.starts_with('>'),
        "the in-place record must not be quoted: {block}"
    );
}

#[test]
fn the_edited_block_marks_the_choice_and_keeps_the_text() {
    let block = picked_block(CHOICE, None);
    assert!(block.starts_with('\u{25b6}'), "must lead with the marker");
    assert!(block.contains(CHOICE), "the chosen text must survive");
}

#[test]
fn the_fallback_stays_quoted() {
    // Only reached when the block cannot be edited. Quoting is the weaker
    // presentation, which is why it is the fallback and not the default.
    let echo = echo_fallback(CHOICE, None);
    assert!(
        echo.starts_with("> "),
        "fallback must remain a quote: {echo}"
    );
    assert!(echo.contains(CHOICE));
}

#[test]
fn the_two_shapes_differ() {
    // If these ever converge, the fix has been undone: the whole point is
    // that the in-place record does not look like the old echo.
    assert_ne!(picked_block(CHOICE, None), echo_fallback(CHOICE, None));
}

#[test]
fn text_is_passed_through_untouched() {
    // The suggestion may contain markdown, backticks or angle brackets. This
    // layer must not mangle them; escaping is md_to_html's job at the call
    // site, and doing it twice would double-escape.
    for text in [
        "Run `cargo clippy` and report",
        "Compare <old> against <new>",
        "Fix the **bold** claim",
        "",
    ] {
        assert!(
            picked_block(text, None).ends_with(text),
            "text was altered: {text}"
        );
    }
}

// ── Attribution (#893) ──────────────────────────────────────────────────────

#[test]
fn the_chooser_is_named_when_known() {
    // In a group, an unattributed line says nothing about who acted.
    let block = picked_block(CHOICE, Some("Daniel"));
    assert!(block.contains("Daniel"), "chooser missing: {block}");
    assert!(block.contains(CHOICE), "the choice must survive: {block}");
}

#[test]
fn an_unknown_chooser_falls_back_to_the_plain_record() {
    // Identity is not always available; the pick must still be recorded.
    for chooser in [None, Some(""), Some("   ")] {
        let block = picked_block(CHOICE, chooser);
        assert!(block.contains(CHOICE), "the choice was lost: {block}");
        assert!(
            !block.contains("—"),
            "an empty name left a dangling separator"
        );
    }
}

#[test]
fn the_fallback_echo_names_the_chooser_too() {
    let echo = echo_fallback(CHOICE, Some("Daniel"));
    assert!(echo.starts_with("> "), "fallback must stay quoted: {echo}");
    assert!(echo.contains("Daniel"));
    assert!(echo.contains(CHOICE));
}

// ── Post-tap rewrite body (#39) ─────────────────────────────────────────────

#[test]
fn classic_host_body_keeps_answer_and_pick() {
    // The exact regression from the owner report 2026-08-29 23:51Z: the
    // classic merged host edited the answer HTML alone and the pick
    // record vanished. The body must carry BOTH, answer first.
    let rewrite = pick_rewrite(
        Some(("<b>the answer</b>", false, None)),
        &picked_block(CHOICE, None),
        &picked_block(CHOICE, None),
        0,
    );
    let PickRewrite::ClassicHost(body) = rewrite else {
        panic!("a classic host must stay classic: {rewrite:?}")
    };
    assert!(
        body.starts_with("<b>the answer</b>"),
        "answer html first: {body}"
    );
    assert!(body.contains(CHOICE), "pick record survives: {body}");
    assert!(body.contains('\u{25b6}'), "pick marker survives: {body}");
}

#[test]
fn rich_host_body_keeps_answer_and_omits_verbal_pick() {
    // #282: rich merged hosts omit the verbal choice text because the
    // visual button state provides the sole receipt.
    let rewrite = pick_rewrite(
        Some(("<b>the answer</b>", true, None)),
        &picked_block(CHOICE, None),
        &picked_block(CHOICE, None),
        0,
    );
    let PickRewrite::RichHost(body) = rewrite else {
        panic!("a rich host must stay rich: {rewrite:?}")
    };
    assert_eq!(body, "<b>the answer</b>");
    assert!(!body.contains(CHOICE), "verbal pick omitted: {body}");
}

#[test]
fn standalone_body_is_the_pick_record_alone() {
    let record = picked_block(CHOICE, None);
    assert_eq!(
        pick_rewrite(None, &record, &record, 0),
        PickRewrite::Standalone(record)
    );
}

#[test]
fn the_rich_flag_splits_classic_verbal_pick_and_rich_clean_body() {
    // #282: classic hosts append the verbal pick record (no embedded buttons
    // in bubble); rich hosts omit the verbal text and keep the clean body.
    let picked = picked_block(CHOICE, None);
    let classic = pick_rewrite(Some(("host", false, None)), &picked, &picked, 0);
    let rich = pick_rewrite(Some(("host", true, None)), &picked, &picked, 0);
    let PickRewrite::ClassicHost(classic_body) = classic else {
        panic!("must be classic: {classic:?}")
    };
    let PickRewrite::RichHost(rich_body) = rich else {
        panic!("must be rich: {rich:?}")
    };
    assert_eq!(classic_body, format!("host\n\n{picked}"));
    assert_eq!(rich_body, "host");
}

// ---- #59: stale-shell taps must know the host shape after a #597 clear ----
//
// The #597 clear wipes the stash when the user sends their own message, but
// RICH-merged buttons keep rendering inside the bubble body. The clear now
// rescues the merged-host record into a bounded stale map, so the stale-shell
// tap can strip by host shape instead of firing a blind markup strip (a
// guaranteed no-op on rich bubbles — the zombie).
//
// (Adapted to the upstream MergedHost shape: no `glued` field — that is the
// fork's #55 glue tier, disposition ASK, not ported.)

fn host(mid: i32, rich: bool) -> MergedHost {
    MergedHost {
        message_id: MessageId(mid),
        html: "<p>answer</p><tg-button-row><tg-button>Go</tg-button></tg-button-row>".into(),
        rich,
        markdown: None,
    }
}

async fn register_one(state: &TelegramState, sid: uuid::Uuid, token_tag: u8) -> String {
    let token = state
        .register_pending_followups(sid, vec![format!("Option {token_tag}")])
        .await;
    state
        .attach_followup_host(&token, host(100 + i32::from(token_tag), true))
        .await;
    token
}

#[tokio::test]
async fn clear_rescues_host_records_for_stale_taps() {
    let state = Arc::new(TelegramState::new());
    let sid = uuid::Uuid::new_v4();
    let token = register_one(&state, sid, 1).await;

    // No stale record before the clear.
    assert!(state.peek_stale_host(&token).await.is_none());

    state.clear_pending_followups(sid).await;

    // After the clear the stash is gone, but the rescued record survives.
    let h = state
        .peek_stale_host(&token)
        .await
        .expect("clear must rescue the merged-host record (#59)");
    assert!(h.rich);
    assert_eq!(h.message_id.0, 101);
}

#[tokio::test]
async fn forget_removes_only_the_stripped_record() {
    let state = Arc::new(TelegramState::new());
    let sid = uuid::Uuid::new_v4();
    let a = register_one(&state, sid, 1).await;
    let b = register_one(&state, sid, 2).await;
    state.clear_pending_followups(sid).await;

    state.forget_stale_host(&a).await;
    assert!(state.peek_stale_host(&a).await.is_none());
    assert!(
        state.peek_stale_host(&b).await.is_some(),
        "unrelated records must survive a forget"
    );
    // Idempotent: forgetting again is a no-op, not a panic.
    state.forget_stale_host(&a).await;
}

#[tokio::test]
async fn unmerged_entries_leave_no_stale_record() {
    let state = Arc::new(TelegramState::new());
    let sid = uuid::Uuid::new_v4();
    // Registered but the merge never landed: no host to attach, nothing to
    // strip later — the clear must NOT mint a stale record for it.
    let _ = state
        .register_pending_followups(sid, vec!["Bare option".to_string()])
        .await;
    state.clear_pending_followups(sid).await;
    assert_eq!(state.stale_host_count().await, 0);
}

#[tokio::test]
async fn stale_map_is_bounded_at_the_cap() {
    let state = Arc::new(TelegramState::new());
    let sid = uuid::Uuid::new_v4();
    // CAP + 5 registrations, all cleared in one sweep: the deque must shed
    // the oldest records down to the cap.
    for i in 0..37 {
        let _ = register_one(&state, sid, (i % 250 + 1) as u8).await;
    }
    state.clear_pending_followups(sid).await;
    assert!(
        state.stale_host_count().await <= 32,
        "stale-host map must be bounded (FIFO eviction)"
    );
}

// ── #1175: a stale keyboard is DISABLED, not stripped (owner order) ─────────

#[test]
fn stale_keyboard_is_disabled_in_place_never_stripped() {
    // A styled set: #71 says a styled button renders ENABLED-LOOKING even
    // when disabled, so the style-drop leg only means something here.
    use crate::brain::tools::suggest_options::{SuggestionItem, SuggestionStyle};
    let styled = suggestion_rows_rich_html(
        &[
            SuggestionItem::new("Approve", SuggestionStyle::Primary),
            SuggestionItem::new("Decline", SuggestionStyle::Danger),
        ],
        "tok",
    );
    assert!(
        styled.contains("style=\"primary\""),
        "fixture must carry a styled button, else the style leg is vacuous: {styled}"
    );
    let body = disable_button_rows(&styled);
    // The rows survive: the bubble still shows what the options WERE.
    assert!(
        body.contains("<tg-button-row>"),
        "rows must survive the stale rewrite: {body}"
    );
    assert!(
        body.contains("Approve") && body.contains("Decline"),
        "both labels must survive: {body}"
    );
    // Every button is inert: no callback payload, rich-plane disabled type.
    assert!(
        !body.contains("followup:"),
        "no callback data may survive a disable: {body}"
    );
    assert!(
        !body.contains("data="),
        "callback payload must be stripped: {body}"
    );
    assert_eq!(
        body.matches("type=\"disabled\"").count(),
        2,
        "every button disabled: {body}"
    );
    // #71: a styled button renders enabled-looking even when disabled.
    assert!(
        !body.contains("style=\"primary\"") && !body.contains("style=\"danger\""),
        "styled buttons must drop their style to render grayed: {body}"
    );
    // Nothing is picked — a stale keyboard has no chosen option.
    assert!(
        !body.contains("style=\"success\""),
        "no button may read as picked: {body}"
    );
    assert!(
        !body.contains('\u{2713}'),
        "no checkmark on a stale set: {body}"
    );
}

#[test]
fn disable_leaves_non_followup_markup_untouched() {
    // A URL button from another flow is not ours to disable.
    let html = "<p>hi</p><tg-button-row><tg-button type=\"url\" data=\"https://example.com\">Docs</tg-button></tg-button-row>";
    assert_eq!(disable_button_rows(html), html);
}

// ── #67 tap-redraw: mark_picked_button ──────────────────────────────────────
fn shared_row_html() -> String {
    // Build via the real renderer so the transform is tested against the
    // production markup shape, not a hand-typed lookalike.
    use crate::brain::tools::suggest_options::SuggestionItem;
    suggestion_rows_rich_html(
        &[
            SuggestionItem::default_styled("Approve"),
            SuggestionItem::default_styled("Decline"),
        ],
        "tok",
    )
}

#[test]
fn picked_button_flips_to_success_check_disabled() {
    let marked = mark_picked_button(&shared_row_html(), 0);
    let picked_btn = marked.split("<tg-button ").nth(1).unwrap();
    let picked_span = &picked_btn[..picked_btn.find("</tg-button>").unwrap()];
    assert!(
        picked_span.contains("style=\"success\""),
        "picked flips to success: {picked_span}"
    );
    assert!(
        picked_span.contains("type=\"disabled\""),
        "picked uses type=disabled: {picked_span}"
    );
    assert!(
        picked_span.ends_with("\u{2713} Approve"),
        "check prefix on the picked label: {picked_span}"
    );
}

#[test]
fn unpicked_buttons_disabled_drop_style_and_label() {
    let marked = mark_picked_button(&shared_row_html(), 0);
    let second = marked.split("<tg-button ").nth(2).unwrap();
    let span = &second[..second.find("</tg-button>").unwrap()];
    assert!(
        span.contains("type=\"disabled\""),
        "sibling uses type=disabled: {span}"
    );
    assert!(
        !span.contains("style="),
        "#71: sibling drops its style (style visually eats disabled): {span}"
    );
    assert!(!span.contains('\u{2713}'), "no check on siblings: {span}");
    assert!(span.ends_with(">Decline"), "label untouched: {span}");
}

#[test]
fn non_followup_markup_passes_through_byte_for_byte() {
    let html = "<p>hi</p><tg-button-row><tg-button type=\"url\" data=\"https://x\">x</tg-button></tg-button-row>";
    assert_eq!(mark_picked_button(html, 0), html);
}

#[test]
fn html_without_buttons_is_identity() {
    let html = "<b>answer</b>\n\n<p>record</p>";
    assert_eq!(mark_picked_button(html, 1), html);
}

#[test]
fn tap_redraw_rich_host_body_has_marked_rows_without_verbal_record() {
    // #282: rows rewritten to the picked state, verbal record omitted to
    // eliminate redundant message bubble clutter.
    let host = format!("<b>the answer</b>\n{}", shared_row_html());
    let rewrite = pick_rewrite(
        Some((&host, true, None)),
        &picked_block(CHOICE, None),
        &picked_block(CHOICE, None),
        1,
    );
    let PickRewrite::RichHost(body) = rewrite else {
        panic!("rich host stays rich")
    };
    assert!(body.contains("style=\"success\""), "picked marked: {body}");
    assert!(
        body.contains("type=\"disabled\""),
        "buttons disabled: {body}"
    );
    assert!(
        !body.contains("style=\"primary\"\">Approve"),
        "the picked label must be check-prefixed"
    );
    assert!(
        !body.contains(CHOICE),
        "verbal pick record omitted on rich host (#282): {body}"
    );
}

#[test]
fn markdown_host_redraws_in_the_markdown_plane() {
    // #79 piece 4: a markdown-plane host (markdown: Some) must produce the
    // RichMarkdownHost variant — the plane decides the transport.
    // #96: AND the redraw body must be built from the MARKDOWN column, not
    // the html strip-source — posting `<p>`/`<b>` html into the rich-markdown
    // endpoint renders every tag literally (the tag-soup bug).
    // #282: verbal pick record is omitted.
    let html = "<p>answer</p>\n<p>para two</p>";
    let md = "answer line\n\nplain paragraph";
    let rewrite = pick_rewrite(
        Some((html, true, Some(md))),
        &picked_block(CHOICE, None),
        &picked_block(CHOICE, None),
        0,
    );
    let PickRewrite::RichMarkdownHost(body) = rewrite else {
        panic!("markdown host must ride the markdown plane: {rewrite:?}")
    };
    assert_eq!(body, md, "body built from the MARKDOWN column: {body}");
    assert!(!body.contains("<p>"), "no html strip-source leaks: {body}");
    assert!(
        !body.contains(CHOICE),
        "verbal pick record omitted (#282): {body}"
    );
}

#[test]
fn markdown_host_pick_rows_are_rewritten_not_stripped() {
    // #96 end-to-end on the md plane: the markdown column carries the raw
    // `<tg-button>` rows (suggestion_rows_rich_html is appended to the md
    // payload), so the byte-level rewrite must mark them there too.
    // #282: verbal pick record is omitted.
    let rows = shared_row_html();
    let md = format!("answer line\n{rows}");
    let rewrite = pick_rewrite(
        Some(("<p>answer</p>", true, Some(md.as_str()))),
        &picked_block(CHOICE, None),
        &picked_block(CHOICE, None),
        1,
    );
    let PickRewrite::RichMarkdownHost(body) = rewrite else {
        panic!("markdown host must ride the markdown plane: {rewrite:?}")
    };
    assert!(body.contains("style=\"success\""), "picked marked: {body}");
    assert!(
        body.contains("type=\"disabled\""),
        "buttons disabled: {body}"
    );
    assert!(
        !body.contains("style=\"primary\"\">Approve"),
        "the picked label must be check-prefixed"
    );
    assert!(
        !body.contains(CHOICE),
        "verbal pick record omitted on md plane (#282): {body}"
    );
}

#[test]
fn md_plane_omits_verbal_pick_record() {
    // #282: rich markdown host omits verbal pick record entirely to avoid clutter.
    let record = picked_block(CHOICE, None);
    let md = "answer line";
    let rewrite = pick_rewrite(
        Some(("<p>answer</p>", true, Some(md))),
        "<p>escaped</p>",
        &record,
        0,
    );
    let PickRewrite::RichMarkdownHost(body) = rewrite else {
        panic!("markdown host must ride the markdown plane: {rewrite:?}")
    };
    assert_eq!(body, md, "plain md without verbal record: {body}");
    assert!(
        !body.contains("<p>escaped</p>"),
        "html record must not ride the md plane: {body}"
    );
    assert!(
        !body.contains(&record),
        "verbal record omitted on md plane (#282): {body}"
    );
}

#[test]
fn go_tier_lines_markdown_renders_119_lines() {
    // Set-size split (owner order 2026-09-09): n>=2 = the original plain
    // numbered list — Cyrillic and `|` stay verbatim (document-level
    // interpretation deliberately skipped).
    let list = go_tier_lines(&["первый".to_string(), "второй|с таблицей".to_string()]);
    assert_eq!(list, "1. первый\n2. второй|с таблицей");
    // n=1 = the bold Go! tier line.
    let single = go_tier_lines(&["первый".to_string()]);
    assert_eq!(single, "**Go: первый?**");
}

// ── #1175: the zombie keyboard across a restart ─────────────────────────────
//
// The #59 rescue kept the dead host shape in a process-local deque and the
// #597 clear DELETED the durable row in the same call. A restart therefore
// left every cleared bubble with no known shape, so the strip fell through to
// the blind markup edit, which on a rich host answers "message is not
// modified" — the buttons stay rendered and eat taps forever. These tests pin
// the durable half: the shape must survive into a FRESH state over the same DB.

use crate::db::Database;
use crate::db::repository::PendingFollowupRepository;

/// A migrated in-memory database. `connect_in_memory` builds NO schema, so a
/// store-backed test that skips `run_migrations` writes into a missing table
/// and every persist fails into a `tracing::warn` — the durable half silently
/// becomes a no-op and the test proves nothing.
async fn fresh_db() -> Database {
    let db = Database::connect_in_memory().await.unwrap();
    db.run_migrations().await.unwrap();
    db
}

async fn state_with_store(db: &Database) -> Arc<TelegramState> {
    let state = Arc::new(TelegramState::new());
    let repo = PendingFollowupRepository::new(db.pool().clone());
    state.set_followup_store(repo).await;
    state
}

#[tokio::test]
async fn cleared_keyboard_shape_survives_a_restart() {
    let db = fresh_db().await;
    let sid = uuid::Uuid::new_v4();

    // First process: arm a keyboard, attach its merged host, then have the
    // user send their own message (the #597 clear).
    let first = state_with_store(&db).await;
    let token = first
        .register_pending_followups(sid, vec!["Go".to_string()])
        .await;
    first.attach_followup_host(&token, host(4242, true)).await;
    first.clear_pending_followups(sid).await;

    // Second process over the SAME database — the restart.
    let second = state_with_store(&db).await;
    let h = second
        .peek_stale_host(&token)
        .await
        .expect("a cleared keyboard's host shape must survive the restart (#1175)");
    assert!(h.rich, "the rich flag decides which strip runs");
    assert_eq!(h.message_id.0, 4242);
}

#[tokio::test]
async fn stale_rows_never_hydrate_as_live_buttons() {
    let db = fresh_db().await;
    let sid = uuid::Uuid::new_v4();

    let first = state_with_store(&db).await;
    let token = first
        .register_pending_followups(sid, vec!["Go".to_string()])
        .await;
    first.attach_followup_host(&token, host(7, true)).await;
    first.clear_pending_followups(sid).await;

    // A restart must NOT bring the retired keyboard back as an armed stash —
    // a tap would then inject a suggestion the user already moved past.
    let second = state_with_store(&db).await;
    assert!(
        second.peek_followup_host(&token).await.is_none(),
        "a cleared keyboard must not re-arm at boot (#1175)"
    );
    assert!(
        second.take_pending_followup(&token, 0).await.is_none(),
        "a cleared keyboard must not be tappable after a restart (#1175)"
    );
}

#[tokio::test]
async fn stripping_retires_the_row_so_the_zombie_stays_dead() {
    let db = fresh_db().await;
    let sid = uuid::Uuid::new_v4();

    let first = state_with_store(&db).await;
    let token = first
        .register_pending_followups(sid, vec!["Go".to_string()])
        .await;
    first.attach_followup_host(&token, host(9, true)).await;
    first.clear_pending_followups(sid).await;

    // The strip lands, so the record is forgotten...
    let second = state_with_store(&db).await;
    assert!(second.peek_stale_host(&token).await.is_some());
    second.forget_stale_host(&token).await;
    assert!(second.peek_stale_host(&token).await.is_none());

    // ...and a THIRD process must not resurrect it from disk.
    let third = state_with_store(&db).await;
    assert!(
        third.peek_stale_host(&token).await.is_none(),
        "a stripped keyboard must not come back on the next boot (#1175)"
    );
}

#[tokio::test]
async fn unmerged_keyboard_leaves_no_stale_row() {
    let db = fresh_db().await;
    let sid = uuid::Uuid::new_v4();
    let state = state_with_store(&db).await;
    // Armed but the merge never landed: no host, so nothing to strip later.
    let token = state
        .register_pending_followups(sid, vec!["Bare".to_string()])
        .await;
    state.clear_pending_followups(sid).await;

    let repo = PendingFollowupRepository::new(db.pool().clone());
    assert!(
        repo.load_stale(&token).await.unwrap().is_none(),
        "a keyboard with no merged host must not mint a stale row (#1175)"
    );
}

// ── #1323: a tap must not re-decide the layout it shipped with ──────────────
//
// The live report: a Column set (one full-width button per option) whose label
// measured exactly the 30-unit solo budget. `mark_picked_button` prepends the
// 2-unit tick, the label then measured 32, and `enforce_button_fit` re-laid the
// set out as NumberedProse — where `go_button_label` took the tick as the
// first word, so the button read `1. ✓` and the option's name was destroyed.
//
// Three layers pin it: the width verdict measures the UNDECORATED label, a pick
// redraw is never re-laid-out, and the fold tier never mints a
// punctuation-only label.

/// A 30-unit option plus a shorter sibling — the exact live shape.
fn full_width_options() -> Vec<crate::brain::tools::suggest_options::SuggestionItem> {
    use crate::brain::tools::suggest_options::{SuggestionItem, SuggestionStyle};
    vec![
        SuggestionItem::new("Approve all three brain scrubs", SuggestionStyle::Primary),
        SuggestionItem::new("Leave brain files as they are", SuggestionStyle::Primary),
    ]
}

#[test]
fn tapped_full_width_option_keeps_its_label_through_the_funnel() {
    let options = full_width_options();
    let units = options[0].label.chars().count();
    assert_eq!(
        units, SINGLE_BUTTON_MAX_UNITS,
        "the fixture must sit exactly on the solo budget, else the tick proves nothing"
    );
    let rows = suggestion_rows_rich_html(&options, "tok");
    assert_eq!(
        rows.matches("<tg-button-row>").count(),
        2,
        "the set ships Column, one full-width button per row: {rows}"
    );
    assert_eq!(
        pick_layout(&[options[0].label.clone(), options[1].label.clone()]),
        SuggestLayout::Column
    );

    let host = format!("<b>the answer</b>\n{rows}");
    let rewrite = pick_rewrite(
        Some((&host, true, None)),
        &picked_block(CHOICE, None),
        &picked_block(CHOICE, None),
        0,
    );
    let PickRewrite::RichHost(body) = rewrite else {
        panic!("a rich host must stay rich: {rewrite:?}")
    };

    // The receipt the tap adds: the tick on the picked label, success style,
    // and the disabled type on every button.
    assert!(
        body.contains("\u{2713} Approve all three brain scrubs"),
        "the picked label must carry tick + its full text: {body}"
    );
    assert!(
        body.contains("style=\"success\""),
        "picked flips green: {body}"
    );
    assert!(
        body.matches("type=\"disabled\"").count() == 2,
        "both buttons disabled: {body}"
    );

    // The funnel runs on the redraw (edit_rich_html). It must not re-lay-out:
    // the rows that shipped are the rows that get disabled.
    let shipped = enforce_button_fit(&body);
    assert_eq!(
        shipped, body,
        "a tap must not change the geometry it shipped with: {shipped}"
    );
    assert!(
        !shipped.contains("<ol>"),
        "no fold list on a tap: {shipped}"
    );
    assert_eq!(
        shipped.matches("<tg-button-row>").count(),
        2,
        "still one full-width button per row: {shipped}"
    );
    assert!(
        shipped.contains("\u{2713} Approve all three brain scrubs"),
        "the label survives the funnel intact: {shipped}"
    );
    assert!(
        !shipped.contains("1. \u{2713}"),
        "the tick must never become the option's name: {shipped}"
    );
}

#[test]
fn the_pick_decoration_does_not_change_pick_layouts_verdict() {
    let plain = vec![
        "Approve all three brain scrubs".to_string(),
        "Leave brain files as they are".to_string(),
    ];
    let decorated: Vec<String> = plain.iter().map(|l| format!("\u{2713} {l}")).collect();
    // The decoration really does push the 30-unit label past the solo budget —
    // that is the mechanism, so the fixture must reproduce it.
    assert!(
        decorated[0].chars().count() > SINGLE_BUTTON_MAX_UNITS,
        "the tick must overflow the budget for this test to mean anything"
    );

    assert_eq!(pick_layout(&plain), SuggestLayout::Column);
    assert_eq!(
        pick_layout(&decorated),
        SuggestLayout::Column,
        "decoration must not change the verdict the pre-tap labels earned"
    );
    // The same at the single width authority both consumers call.
    assert!(row_fits(&[plain[0].as_str()]));
    assert!(
        row_fits(&[decorated[0].as_str()]),
        "row_fits must measure the undecorated label"
    );
    // A lone decorated option stays Column, never folds.
    assert_eq!(pick_layout(&decorated[..1]), SuggestLayout::Column);
}

#[test]
fn a_punctuation_only_first_word_never_becomes_the_button_label() {
    // The live defect verbatim: the decorated label's first token is the tick,
    // and the button read `1. ✓` with the option's name destroyed.
    assert_eq!(
        go_button_label(1, "\u{2713} Approve all three brain scrubs", false),
        "1. Approve"
    );
    // A label that is nothing but punctuation has no fold word — the number
    // alone is the only meaningful label left.
    assert_eq!(go_button_label(2, "\u{2713}", false), "2");
    assert_eq!(go_button_label(3, "— — —", false), "3");
    // The existing behaviour is untouched where the first word is a word.
    assert_eq!(go_button_label(2, "Cancel run", false), "2. Cancel");
    // And the single-option tier is unchanged.
    assert_eq!(go_button_label(1, "\u{2713} Anything", true), "Go!");
}
