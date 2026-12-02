//! #982: a mermaid fence that fails to RENDER at delivery must reach the model.
//!
//! The preflight (`preflight_parse_errors` → `mermaid_regen_nudge`) covers only
//! what the loop can predict before the reply goes final: a deterministic parse
//! rejection. At delivery a fence can still fail — a transient 4xx, a 429
//! cooldown fallback, a renderer hiccup between the two calls — and
//! `replacement_for` swaps in a failure block and returns. The reader sees a ⚠️
//! block; until #982 the model was told nothing and went on claiming the
//! diagram shipped.
//!
//! `resolve_markdown_media_reporting` carries the renderer's note out of the
//! resolver, the rich senders carry it to the caller, and
//! `delivery::report_rich_plane_sacrifices` is the single place that turns it
//! into ONE synthetic correction turn.
//!
//! These pin the reporting half — the latch accounting and the wording that
//! reaches the model — and, since #1174, the resolver itself: `resolve`
//! consults the render cache BEFORE it builds a client, so priming a
//! deterministic `ParseError` drives the note out of
//! `resolve_markdown_media_reporting` with no network. That note is collected
//! from the SAME `MermaidResult` that `replacement_for` turns into the failure
//! block the user sees, so the transport half is pinned by construction.
//!
//! #1174 extends the same reasoning to the PLAN CARD: it is rendered from
//! STORED plan state on a refresh cadence, so its notes cannot ride a reply —
//! they are queued through the same shared latch, and the nudge points at the
//! plan DOCUMENT rather than at a re-emitted reply fence.

use crate::channels::telegram::TelegramState;
use crate::channels::telegram::delivery::report_rich_plane_sacrifices;
use crate::channels::telegram::rich::SacrificedEntry;
use crate::channels::telegram::rich::mermaid::MediaKind;
use std::sync::Arc;
use uuid::Uuid;

fn note(text: &str) -> Vec<String> {
    vec![text.to_string()]
}

/// AC-2: a successful send whose fence failed buys EXACTLY ONE correction turn,
/// and the nudge it carries names the renderer note and the surface.
#[test]
fn a_failed_fence_buys_exactly_one_correction_turn() {
    let state = Arc::new(TelegramState::new());
    let sid = Uuid::new_v4();
    let notes = note("Parse error on line 2: Lexical error");

    report_rich_plane_sacrifices(&state, sid, &[], &notes, "your reply");

    let queued = state.drain_queued_items(sid);
    assert_eq!(
        queued.len(),
        1,
        "a diagram that shipped as a failure block must reach the model exactly once"
    );
    let nudge = &queued[0].msg.context_text;
    assert!(
        nudge.contains("Parse error on line 2: Lexical error"),
        "the correction must quote the renderer's own note: {nudge}"
    );
    assert!(
        nudge.contains("was NOT delivered as an image"),
        "the correction must state the diagram did not ship: {nudge}"
    );
    assert!(
        nudge.contains("in your reply"),
        "the correction must name the surface: {nudge}"
    );
    assert!(
        queued[0].msg.display_text.contains("diagram"),
        "the history tag must say a diagram was the subject: {:?}",
        queued[0].msg.display_text
    );

    // AC-2: the latch is spent. A second report inside the same exchange must
    // not queue a second synthetic turn — the correction turn itself delivers
    // through this same path, so an unlatched re-entry would chain forever.
    report_rich_plane_sacrifices(&state, sid, &[], &notes, "your reply");
    assert!(
        state.drain_queued_items(sid).is_empty(),
        "the shared post-delivery latch must admit ONE correction per exchange"
    );
}

/// AC-3: a send that degraded no fence queues nothing — and, crucially, does not
/// SPEND the latch, so a genuine failure later in the same exchange still heals.
#[test]
fn a_clean_send_queues_nothing_and_keeps_the_latch() {
    let state = Arc::new(TelegramState::new());
    let sid = Uuid::new_v4();

    report_rich_plane_sacrifices(&state, sid, &[], &[], "your reply");
    assert!(
        state.drain_queued_items(sid).is_empty(),
        "a reply with no failed fence must not nudge"
    );

    // The latch was never touched, so the first real loss still buys a turn.
    report_rich_plane_sacrifices(
        &state,
        sid,
        &[],
        &note("diagram renderer returned HTTP 503"),
        "your reply",
    );
    assert_eq!(
        state.drain_queued_items(sid).len(),
        1,
        "an idle report must not consume the exchange's one correction"
    );
}

/// The mermaid leg is a THIRD leg on the ONE shared latch, ordered after the
/// sacrificed arm: when both happen in one turn the turn still gets a single
/// correction, and the invisible loss (a dropped attachment) is the one it
/// speaks about.
#[test]
fn the_sacrificed_leg_wins_the_single_latch() {
    let state = Arc::new(TelegramState::new());
    let sid = Uuid::new_v4();
    let sacrificed = vec![SacrificedEntry {
        id: "doc0".to_string(),
        name: Some("q3-report.pdf".to_string()),
        kind: MediaKind::Document,
    }];

    report_rich_plane_sacrifices(
        &state,
        sid,
        &sacrificed,
        &note("Parse error on line 2: Lexical error"),
        "your reply",
    );

    let queued = state.drain_queued_items(sid);
    assert_eq!(
        queued.len(),
        1,
        "one turn gets one synthetic correction, not one per rich-plane loss"
    );
    assert!(
        queued[0]
            .msg
            .context_text
            .contains("dropped these attachments"),
        "the sacrificed arm owns the latch when it fires: {:?}",
        queued[0].msg.context_text
    );
}

/// The latch is per session: one session's failed diagram must not silence
/// another's.
#[test]
fn the_mermaid_latch_is_per_session() {
    let state = Arc::new(TelegramState::new());
    let spent = Uuid::new_v4();
    let fresh = Uuid::new_v4();
    let notes = note("Parse error on line 2: Lexical error");

    report_rich_plane_sacrifices(&state, spent, &[], &notes, "your reply");
    report_rich_plane_sacrifices(&state, fresh, &[], &notes, "your reply");

    assert_eq!(state.drain_queued_items(spent).len(), 1);
    assert_eq!(
        state.drain_queued_items(fresh).len(),
        1,
        "a second session must get its own correction turn"
    );
}

// ── #1174: the PLAN-CARD leg ────────────────────────────────────────────────
//
// The reasoning above extends to the plan card. A card is rendered from STORED
// plan state on a refresh cadence, so `resolve_markdown_media_reporting` is
// called with no reply in flight: the notes cannot be appended to anything.
// The caller queues them through the SAME shared post-delivery latch, which is
// per-session and re-armed on the user's next message — so a five-minute
// refresh cadence still buys at most one nudge per user turn.
//
// Network-free by the render cache: `resolve` consults `cache_get` before it
// ever builds a client, so priming a deterministic ParseError pins exactly the
// branch that produces a failure note.

use crate::channels::telegram::plan_card::report_plan_card_mermaid_failures;
use crate::channels::telegram::rich::mermaid::{
    MermaidResult, MermaidStyle, cache_put, resolve_markdown_media_reporting_with_style,
};

/// The degraded fence a plan document can carry: an unquoted `@` in a label is
/// read as a LINK_ID by the lexer, so the renderer rejects it deterministically.
const BROKEN_SOURCE: &str = "flowchart TD\n    A[mail me @host] --> B";
const BROKEN_NOTE: &str = "Parse error on line 2: Lexical error on line 1. Unrecognized text.";

/// AC: a plan card whose fence degraded buys EXACTLY ONE correction turn, and
/// the nudge points at the PLAN DOCUMENT — not at re-emitting a reply fence,
/// which the card would never read.
#[tokio::test]
async fn a_plan_card_failure_buys_exactly_one_correction_turn() {
    let state = Arc::new(TelegramState::new());
    let sid = Uuid::new_v4();

    // An empty report is a no-op: it must neither nudge nor spend the latch.
    report_plan_card_mermaid_failures(&state, sid, &[]);
    assert!(
        state.drain_queued_items(sid).is_empty(),
        "a card with no degraded fence must not nudge"
    );

    report_plan_card_mermaid_failures(&state, sid, &note(BROKEN_NOTE));
    let queued = state.drain_queued_items(sid);
    assert_eq!(
        queued.len(),
        1,
        "a card diagram that shipped as a failure block must reach the model once"
    );
    let nudge = &queued[0].msg.context_text;
    assert!(
        nudge.contains(BROKEN_NOTE),
        "the correction must quote the renderer's own note: {nudge}"
    );
    assert!(
        nudge.contains("plan card"),
        "the correction must name the surface: {nudge}"
    );
    assert!(
        nudge.contains("Update the plan document"),
        "the remedy is a document update, not a re-emitted reply fence: {nudge}"
    );
    assert!(
        queued[0].msg.display_text.contains("plan card"),
        "the history tag must name the card: {:?}",
        queued[0].msg.display_text
    );

    // The shared latch is spent: a second refresh of the same broken card must
    // not queue a second synthetic turn (the card re-renders every few minutes).
    report_plan_card_mermaid_failures(&state, sid, &note(BROKEN_NOTE));
    assert!(
        state.drain_queued_items(sid).is_empty(),
        "the shared post-delivery latch must admit ONE correction per user turn"
    );

    // Re-armed by the user's next message, exactly like the other legs.
    state.clear_image_reentry(sid);
    report_plan_card_mermaid_failures(&state, sid, &note(BROKEN_NOTE));
    assert_eq!(
        state.drain_queued_items(sid).len(),
        1,
        "the next user turn re-arms the latch for the still-broken card"
    );
}

/// #1174, the reporting half proven end to end: a fence the renderer rejects
/// comes back as a NOTE out of `resolve_markdown_media_reporting`, and the body
/// it returns carries the legible failure block the reader sees.
///
/// Network-free by the render cache: `resolve` consults `cache_get` BEFORE it
/// builds a client, so priming a deterministic `ParseError` pins the exact
/// branch that produces the note — no endpoint, no timeout, no flake.
#[tokio::test]
async fn a_degraded_fence_comes_back_as_a_note_from_the_resolver() {
    let style = MermaidStyle::from_values("auto", "auto");
    cache_put(
        &style,
        BROKEN_SOURCE,
        &MermaidResult::ParseError(BROKEN_NOTE.to_string()),
    );

    // `find_mermaid_fences` keeps the fence body's trailing newline while
    // `cache_key` strips it, so the primed entry matches the delivery lookup.
    let md = format!("## Implementation steps\n\n```mermaid\n{BROKEN_SOURCE}\n```\n");
    let (resolved, media, failures) = resolve_markdown_media_reporting_with_style(style, &md).await;

    assert_eq!(
        failures,
        vec![BROKEN_NOTE.to_string()],
        "the renderer's own note must ride out of the resolver"
    );
    assert!(
        media.is_empty(),
        "a rejected fence yields no media entry — the card carries the failure block"
    );
    assert!(
        resolved.contains("Mermaid diagram could not be rendered"),
        "the body must carry the legible failure block the reader sees: {resolved}"
    );
    assert!(
        !resolved.contains("```mermaid"),
        "the fence itself is replaced by the failure block: {resolved}"
    );
}
