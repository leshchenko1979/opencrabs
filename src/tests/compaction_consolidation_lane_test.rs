//! Acceptance tests for #1011, #1013, #1014 and #1016 (parent #1000 consolidation
//! lane). #1012's partial-consolidation cap is gone (#1087): the merge now always
//! covers every frozen segment, and that is what the consolidation test pins.

use crate::brain::agent::context::{AgentContext, CompactionFloor, CompactionScope};
use crate::brain::agent::service::compaction::{
    BudgetPhase, CompactionOutcome, CompactionState, compaction_reduced,
};
use crate::brain::agent::service::request_budget::{
    COMPACTION_SUMMARY_MAX_TOKENS, COMPACTION_TARGET_PCT, DELTA_DOCUMENT_INPUT_FRACTION,
    compaction_document_budget_tokens,
};
use crate::brain::agent::service::{AgentService, ProgressCallback, ProgressEvent};
use crate::brain::provider::Message;
use crate::db::Database;
use crate::services::ServiceContext;
use crate::tests::agent_service_mocks::MockProvider;
use std::sync::{Arc, Mutex};

fn ctx(max_tokens: usize) -> AgentContext {
    AgentContext::new(uuid::Uuid::nil(), max_tokens)
}

fn text_of(msg: &Message) -> String {
    msg.content
        .iter()
        .filter_map(|b| match b {
            crate::brain::provider::ContentBlock::Text { text } => Some(text.clone()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join(" ")
}

// ── #1013 ─────────────────────────────────────────────────────────────────

#[test]
fn expected_summary_tokens_uses_median_not_last_outlier() {
    let mut trend = CompactionState::default();
    for &t in &[1800, 1900, 1850, 1950, 1800] {
        trend.recent_summary_tokens[trend.recent_summary_len as usize] = t;
        trend.recent_summary_len += 1;
    }
    trend.last_summary_tokens = 3000;
    let expected = trend.expected_summary_tokens();
    assert!(
        (1750..=1950).contains(&expected),
        "median should ignore the 3000 outlier in last_summary_tokens; got {expected}"
    );
}

#[test]
fn expected_summary_tokens_falls_back_to_default_with_no_history() {
    let trend = CompactionState::default();
    assert_eq!(
        trend.expected_summary_tokens(),
        AgentContext::DEFAULT_SUMMARY_TOKENS
    );
}

// ── #1011 ─────────────────────────────────────────────────────────────────

#[test]
fn segment_count_cap_forces_consolidation_below_floor() {
    let mut c = ctx(200_000);
    for i in 0..6 {
        c.add_message(Message::user(format!("q{i}")));
        AgentService::apply_scoped_compaction_summary(
            &mut c,
            CompactionScope::DeltaSinceMarker,
            &format!("SEG {i}"),
        );
    }
    c.add_message(Message::user("alpha ".repeat(5_000)));
    let expected = AgentContext::DEFAULT_SUMMARY_TOKENS;
    assert!(
        c.delta_token_count() > expected * 2,
        "probe: delta should pass the payoff test on its own"
    );
    assert_eq!(
        c.compaction_scope_with(expected, false),
        CompactionScope::SegmentConsolidation,
        "six frozen segments must consolidate even when floor+document is under 50%"
    );
}

#[test]
fn healthy_two_segments_still_deltas_when_payoff_passes() {
    let mut c = ctx(200_000);
    c.add_message(Message::user("q0"));
    AgentService::apply_scoped_compaction_summary(&mut c, CompactionScope::FullWindow, "FIRST");
    c.add_message(Message::user("alpha ".repeat(20_000)));
    assert_eq!(
        c.compaction_scope_with(AgentContext::DEFAULT_SUMMARY_TOKENS, false),
        CompactionScope::DeltaSinceMarker
    );
}

// ── consolidation merges every frozen segment ─────────────────────────────

/// Consolidation has no partial form: every frozen segment joins the merge, the
/// same as the synchronous path has always done. Pinned at five segments so a
/// reintroduced "oldest N" cap would leave survivors behind and fail here.
#[test]
fn consolidation_merges_every_frozen_segment() {
    let mut c = ctx(400_000);
    for i in 0..5 {
        c.add_message(Message::user(format!("q{i}")));
        AgentService::apply_scoped_compaction_summary(
            &mut c,
            CompactionScope::DeltaSinceMarker,
            &format!("MARKER_{i}"),
        );
    }
    c.add_message(Message::user("LIVE TAIL"));

    let (_, input, _) = c.compaction_input_for_scope(CompactionScope::SegmentConsolidation);
    let joined = text_of(&input[0]);
    for i in 0..5 {
        assert!(
            joined.contains(&format!("MARKER_{i}")),
            "MARKER_{i} must reach the consolidation input"
        );
    }

    AgentService::apply_scoped_compaction_summary(
        &mut c,
        CompactionScope::SegmentConsolidation,
        "FULL MERGE",
    );

    let texts: Vec<String> = c.messages.iter().map(text_of).collect();
    assert_eq!(texts.len(), 2, "one new marker plus the live tail");
    assert!(texts[0].contains("FULL MERGE"));
    assert!(texts[1].contains("LIVE TAIL"));
}

// ── #1014 ─────────────────────────────────────────────────────────────────

#[test]
fn delta_document_budget_is_quarter_of_input_capped_at_max() {
    let budget = compaction_document_budget_tokens(CompactionScope::DeltaSinceMarker, 8_000, None);
    assert_eq!(
        budget,
        (8_000_f64 * DELTA_DOCUMENT_INPUT_FRACTION).round() as u32,
        "8k input → 2k document budget"
    );
    let huge = compaction_document_budget_tokens(CompactionScope::DeltaSinceMarker, 50_000, None);
    assert_eq!(huge, COMPACTION_SUMMARY_MAX_TOKENS);
}

#[test]
fn consolidation_keeps_full_document_cap() {
    let budget =
        compaction_document_budget_tokens(CompactionScope::SegmentConsolidation, 8_000, None);
    assert_eq!(budget, COMPACTION_SUMMARY_MAX_TOKENS);
}

// ── #1255: the true floor, and the refusal it earns ───────────────────────

/// The measured session `40427d4f`, term by term.
///
/// `compaction_scope_with` above reported a floor of 5,825 against a 100,000
/// target — the floor of the MESSAGES, from zero — and spawned six passes on a
/// request whose real floor was 94.84%. Three of those six INCREASED the fill.
/// The three terms below are the missing ones: everything in `token_count` that
/// is not a message (the brain and its skill section), the document the pass
/// writes in its place, and the static request overhead the gate itself counts.
///
/// The numbers are the recorded ones: `token_count` 159,618, `segments` 2,933,
/// `delta` 4,712, `expected` 2,892, `static_overhead` 34,815, window 200,000.
#[test]
fn true_floor_matches_the_measured_six_pass_session() {
    let mut c = ctx(200_000);
    c.add_message(Message::user("q0"));
    AgentService::apply_scoped_compaction_summary(&mut c, CompactionScope::FullWindow, "FIRST");
    c.add_message(Message::user("the delta since the marker"));

    // Pin the two message spans the formula subtracts, then set `token_count`
    // so that the irreducible remainder is exactly the measured 151,973. The
    // spans themselves are whatever the tokenizer says — only the REMAINDER is
    // the measured quantity, and it is the one the defect dropped.
    let segments = c.segments_token_count();
    let delta = c.delta_token_count();
    assert!(segments > 0, "the fixture needs a frozen segment");
    assert!(delta > 0, "the fixture needs a live delta");
    c.token_count = 151_973 + segments + delta;

    let floor = c.true_floor(2_892, 34_815);

    assert_eq!(floor.skill_or_brain_tokens, 151_973);
    assert_eq!(floor.document_tokens, 2_892);
    assert_eq!(floor.static_overhead_tokens, 34_815);
    assert_eq!(
        floor.floor_tokens, 189_680,
        "151,973 + 2,892 + 34,815 = 189,680, i.e. 94.84% of the 200K window"
    );
    assert!(
        (floor.floor_pct - 94.84).abs() < 0.005,
        "floor must be 94.84% of the window, got {:.4}",
        floor.floor_pct
    );
    assert!(
        floor.above_gate(COMPACTION_TARGET_PCT),
        "a 94.84% floor is above the {COMPACTION_TARGET_PCT}% gate: no pass can reach it"
    );
    assert_eq!(
        floor.largest_term(),
        ("skill/brain", 151_973),
        "the largest irreducible term is the brain/skill block, which is what \
         makes the refusal actionable — no compaction rewrites the system prompt"
    );
}

/// A zero window reports 100%, matching `budget_usage_pct`'s own divisor guard
/// rather than producing NaN or 0.
#[test]
fn true_floor_reports_full_on_a_zero_window() {
    let c = ctx(0);
    let floor = c.true_floor(1_000, 5_000);
    assert_eq!(floor.floor_pct, 100.0);
    assert!(floor.above_gate(COMPACTION_TARGET_PCT));
}

/// `token_count` is set by more than one path (a swap, an anchor), so a
/// context whose count is smaller than its own message spans must saturate into
/// a SMALL floor — an underflow would wrap into a gigantic one and refuse to
/// compact every healthy session.
#[test]
fn true_floor_saturates_instead_of_underflowing() {
    let mut c = ctx(200_000);
    c.add_message(Message::user("q0"));
    AgentService::apply_scoped_compaction_summary(&mut c, CompactionScope::FullWindow, "FIRST");
    assert!(
        c.segments_token_count() > 1,
        "the fixture needs a segment bigger than the count we are about to set"
    );

    c.token_count = 1;
    let floor = c.true_floor(2_892, 34_815);

    assert_eq!(
        floor.skill_or_brain_tokens, 0,
        "a count below its own message spans saturates to zero, never wraps"
    );
    assert_eq!(floor.floor_tokens, 2_892 + 34_815);
    assert!(!floor.above_gate(COMPACTION_TARGET_PCT));
}

/// The card names ONE term, so a tie must resolve deterministically or the row
/// would change wording between runs on identical arithmetic.
#[test]
fn largest_term_ties_resolve_in_declaration_order() {
    let tie = CompactionFloor {
        skill_or_brain_tokens: 100,
        document_tokens: 100,
        static_overhead_tokens: 100,
        floor_tokens: 300,
        floor_pct: 1.0,
    };
    assert_eq!(tie.largest_term(), ("skill/brain", 100));

    let document_wins = CompactionFloor {
        skill_or_brain_tokens: 10,
        document_tokens: 500,
        static_overhead_tokens: 400,
        floor_tokens: 910,
        floor_pct: 1.0,
    };
    assert_eq!(document_wins.largest_term(), ("document", 500));

    let overhead_wins = CompactionFloor {
        skill_or_brain_tokens: 10,
        document_tokens: 20,
        static_overhead_tokens: 34_815,
        floor_tokens: 34_845,
        floor_pct: 17.4,
    };
    assert_eq!(overhead_wins.largest_term(), ("static overhead", 34_815));
}

/// The refusal's marker is what the model actually sees, and it is the only
/// place the arithmetic reaches the model at all. It must classify as a
/// SUSPENDED marker (nothing was summarised — a reload must not treat it as a
/// restart that summarised the history away) and it must name every term.
#[test]
fn floor_refusal_marker_is_suspended_and_names_each_term() {
    let mut c = ctx(200_000);
    c.add_message(Message::user("q0"));
    AgentService::apply_scoped_compaction_summary(&mut c, CompactionScope::FullWindow, "FIRST");
    let segments = c.segments_token_count();
    let delta = c.delta_token_count();
    c.token_count = 151_973 + segments + delta;
    let floor = c.true_floor(2_892, 34_815);

    let outcome = CompactionOutcome::FloorAboveGate(floor);
    let marker = outcome.marker("");

    assert!(
        marker.starts_with("[CONTEXT COMPACTION SUSPENDED"),
        "a refusal is a suspended marker, not a summary: {marker}"
    );
    assert_eq!(
        crate::brain::agent::compaction_boundary::classify_user_marker(&marker),
        Some(crate::brain::agent::compaction_boundary::MarkerKind::Suspended),
        "the reload boundary must read this as SUSPENDED, never as a restart"
    );
    assert!(
        !marker.contains("every summariser attempt failed"),
        "nothing was attempted, so the marker must not borrow Truncated's wording"
    );
    for term in ["151973", "2892", "34815", "94.8"] {
        assert!(
            marker.contains(term),
            "the marker must name each irreducible term; {term} is missing from: {marker}"
        );
    }
    assert!(
        outcome.marker(" (mid-loop)").contains("(mid-loop)"),
        "the trigger decoration the other variants interpolate still applies"
    );
}

/// The brake's predicate on the measured shape, and why it needed the budget
/// basis (#1255).
///
/// `before_pct` is handed to `note_compaction_success` as a BUDGET percentage —
/// the same number the gate measured. Comparing it against the ANCHORED
/// `context_usage_pct()` drops `static_overhead` on an un-anchored session, so
/// a pass that freed nothing read as a reclaim of exactly
/// `34,815 / 200,000` = 17.4 points, and the non-reducing brake could never arm
/// on the very sessions it exists to stop. On this shape the old basis called a
/// fill that ROSE a success.
#[test]
fn brake_reads_the_budget_basis_not_the_anchored_one() {
    // Measured: 97.22% before the pass, 97.68% after it on the budget basis.
    let before = 97.22;
    let after_budget = 97.68;
    let anchored_after = after_budget - (34_815.0 / 200_000.0 * 100.0);

    assert!(
        !compaction_reduced(before, after_budget),
        "the fill ROSE, so the pass bought nothing and must arm the brake"
    );
    assert!(
        compaction_reduced(before, anchored_after),
        "probe: the anchored basis reports a {:.1}-point reclaim for the same pass — \
         that phantom drop is the defect #1255 fixes",
        before - anchored_after
    );
}

// ── #1255: the refusal, driven through the real entry point ────────────────

/// A brain big enough to pin a small window's floor above the gate on its own.
///
/// The measured session's shape in miniature: a 200K window whose 133,866-token
/// skill section left a floor of 94.84% that no summariser pass could reach.
fn big_brain() -> String {
    "compactionTargetPct backpressureCeilingPct preTruncatePct ".repeat(400)
}

/// Every `CompactionFloor` row the callback saw, in order.
fn floor_rows(events: &[ProgressEvent]) -> Vec<f64> {
    events
        .iter()
        .filter_map(|e| match e {
            ProgressEvent::CompactionFloor { floor_pct, .. } => Some(*floor_pct),
            _ => None,
        })
        .collect()
}

/// Every `CompactionFloor` row's `(floor_pct, largest_term, largest_tokens,
/// gate_pct)` in order — the four fields the card row renders from.
fn floor_event_rows(events: &[ProgressEvent]) -> Vec<(f64, String, usize, f64)> {
    events
        .iter()
        .filter_map(|e| match e {
            ProgressEvent::CompactionFloor {
                floor_pct,
                largest_term,
                largest_tokens,
                gate_pct,
                ..
            } => Some((*floor_pct, largest_term.clone(), *largest_tokens, *gate_pct)),
            _ => None,
        })
        .collect()
}

fn progress_recorder() -> (ProgressCallback, Arc<Mutex<Vec<ProgressEvent>>>) {
    let log = Arc::new(Mutex::new(Vec::new()));
    let sink = log.clone();
    let cb: ProgressCallback = Arc::new(move |_sid, event| {
        sink.lock().unwrap().push(event);
    });
    (cb, log)
}

/// The whole point of #1255, through the real entry point: a window whose floor
/// is above the gate is REFUSED, and it says so exactly ONCE.
///
/// The "once" is not decoration. The gate is re-entered on every tool
/// iteration, so a refusal that announced itself each time would put a
/// `SUSPENDED` marker row and a card line into the window per iteration — and a
/// marker row COSTS tokens, so the refusal would grow the very fill it reports
/// on. The six-pass replay produced six announcements; the fix produces one.
#[tokio::test]
async fn a_floor_above_the_gate_refuses_once_and_announces_once() {
    const WINDOW: usize = 32_000;
    let db = Database::connect_in_memory().await.unwrap();
    db.run_migrations().await.unwrap();
    let mut config = crate::config::Config::default();
    // The refusal sits ahead of the background spawn, but pinning the sync path
    // keeps this test about the decision rather than about a spawned task.
    config.agent.background_compaction = false;
    let service = AgentService::new(
        Arc::new(MockProvider),
        ServiceContext::new(db.pool().clone()),
        &config,
    )
    .await
    .with_system_brain(big_brain());

    let session_id = uuid::Uuid::new_v4();
    let mut context = AgentContext::new(session_id, WINDOW).with_system_brain(big_brain());
    context.add_message(Message::user("hello"));
    context.add_message(Message::assistant("hi"));
    // Fill the window on the budget basis. Two tiny messages cannot reach 65%,
    // and the point of the fixture is a request whose FILL is over the gate
    // while its floor is over it too — the shape the measured session had.
    context.token_count = 26_000;

    // Probes. Without BOTH, a visit that never reached the refusal would pass
    // this test by accident.
    let usage_pct = service.budget_usage_pct(session_id, &context);
    assert!(
        usage_pct > COMPACTION_TARGET_PCT,
        "probe: the fixture must cross the {COMPACTION_TARGET_PCT}% gate, got {usage_pct:.1}%"
    );
    let static_overhead = service.static_overhead_for_session(session_id, &context);
    let floor = context.true_floor(AgentContext::DEFAULT_SUMMARY_TOKENS, static_overhead);
    assert!(
        floor.above_gate(COMPACTION_TARGET_PCT),
        "probe: the fixture's floor must be above the gate, got {:.1}%",
        floor.floor_pct
    );

    let (cb, log) = progress_recorder();

    // Visit one: the refusal, naming the floor and its largest term.
    let first = service
        .enforce_context_budget(
            session_id,
            &mut context,
            "mock-model",
            None,
            &Some(cb.clone()),
            BudgetPhase::MidLoop,
        )
        .await;
    match first {
        Some(CompactionOutcome::FloorAboveGate(refused)) => {
            assert_eq!(refused.floor_tokens, floor.floor_tokens);
            assert_eq!(refused.largest_term(), floor.largest_term());
        }
        other => panic!(
            "the visit must REFUSE on the floor, not spawn a pass: {}",
            other
                .as_ref()
                .map(|o| o.marker(""))
                .unwrap_or_else(|| "no outcome at all".to_string())
        ),
    }

    // Visit two: the same gate, one tool iteration later. The arithmetic has
    // not changed, so there is nothing new to say.
    let second = service
        .enforce_context_budget(
            session_id,
            &mut context,
            "mock-model",
            None,
            &Some(cb),
            BudgetPhase::MidLoop,
        )
        .await;
    assert!(
        !matches!(second, Some(CompactionOutcome::FloorAboveGate(_))),
        "the second visit must not re-announce arithmetic that has not moved"
    );

    let events = log.lock().unwrap();
    let rows = floor_rows(&events);
    assert_eq!(rows.len(), 1, "ONE card row, not six: {events:?}");
    assert!(
        (rows[0] - floor.floor_pct).abs() < 0.01,
        "the row names the floor the refusal computed"
    );
    // The event is what the card renders from, so its term fields must carry
    // the floor's own largest term — not a default and not the first declared
    // term. A card row naming the wrong term reads as true and is useless, and
    // the log would disagree with it.
    let card = floor_event_rows(&events);
    assert_eq!(card.len(), 1, "one refusal event: {events:?}");
    let (card_pct, card_term, card_tokens, card_gate) = &card[0];
    assert!(
        (card_pct - floor.floor_pct).abs() < 0.01,
        "the event carries the floor the refusal computed"
    );
    assert_eq!(
        (card_term.as_str(), *card_tokens),
        floor.largest_term(),
        "the refusal event must carry the floor's largest term and its token count"
    );
    assert_eq!(
        *card_gate, COMPACTION_TARGET_PCT,
        "the event carries the gate the floor is above"
    );
    // The card row renders FROM this event, so the rendered line must name the
    // same term the event carries — not a hardcoded one.
    let rendered = crate::channels::telegram::flow::compaction_floor_line(
        *card_pct,
        card_term,
        *card_tokens,
        *card_gate,
    );
    assert!(
        rendered.contains(card_term.as_str()),
        "the card row must name the event's largest term ({card_term}): {rendered}"
    );
    assert!(
        rendered.contains(&card_tokens.to_string()),
        "the card row must print that term's token count in full ({card_tokens}): {rendered}"
    );
    assert_eq!(
        rendered.lines().count(),
        1,
        "exactly ONE card line: {rendered:?}"
    );
    assert!(
        !events
            .iter()
            .any(|e| matches!(e, ProgressEvent::Compacting { .. })),
        "no pass was spawned, so no ⏳ compacting line may appear: {events:?}"
    );
}

// ── #1255: the compaction CARD row — what an operator actually reads ───────

/// The rendered card row for the measured session `40427d4f`.
///
/// The refusal EVENT is only half the contract; the card is the surface that
/// stayed silent through six measured passes. This pins the line Telegram's
/// progress/resume arms render through `flow::compaction_floor_line`: ONE line
/// naming the floor percentage, the largest irreducible term and its token
/// count in full (no "152K" — the row exists to reconcile against a gate), and
/// the gate the floor is above.
///
/// The measured terms are the issue's own and they reconcile exactly:
/// `(159,618 − 2,933 − 4,712) = 151,973` skill/brain, `2,892` document,
/// `34,815` static overhead, floor `189,680` = `94.84%` of the 200K window,
/// against the `65%` gate.
#[test]
fn compaction_floor_card_row_names_the_floor_and_its_largest_term() {
    let floor = CompactionFloor {
        skill_or_brain_tokens: 151_973,
        document_tokens: 2_892,
        static_overhead_tokens: 34_815,
        floor_tokens: 189_680,
        floor_pct: 94.84,
    };
    assert_eq!(
        floor.floor_tokens,
        floor.skill_or_brain_tokens + floor.document_tokens + floor.static_overhead_tokens,
        "the measured floor is the sum of its three terms: 189,680"
    );
    assert_eq!(
        floor.largest_term(),
        ("skill/brain", 151_973),
        "the measured floor's largest term is the brain/skill block"
    );
    assert!(
        floor.above_gate(COMPACTION_TARGET_PCT),
        "a 94.84% floor is above the {COMPACTION_TARGET_PCT}% gate: no pass can reach it"
    );

    let (term, tokens) = floor.largest_term();
    let line = crate::channels::telegram::flow::compaction_floor_line(
        floor.floor_pct,
        term,
        tokens,
        COMPACTION_TARGET_PCT,
    );

    assert_eq!(
        line, "⛔ compact refused: floor 94.8% — skill/brain 151973 tok; the gate needs 65%",
        "the card row must name the floor, the largest term in full, and the gate"
    );
    assert_eq!(line.lines().count(), 1, "exactly ONE card line: {line:?}");
    assert!(!line.contains('\n'), "the row must not wrap: {line:?}");
    assert!(
        line.contains("94.8%"),
        "the floor percentage must be legible: {line}"
    );
    assert!(
        line.contains("skill/brain"),
        "the largest term must be named: {line}"
    );
    assert!(
        line.contains("151973"),
        "the term's token count must be printed in full, not abbreviated: {line}"
    );
    assert!(
        line.contains("65%"),
        "the gate the floor is above must be named: {line}"
    );
}

/// The row names the ACTUAL largest term, not the first declared one (#1255).
///
/// `CompactionFloor::largest_term` picks the biggest of the three terms, so a
/// floor whose static overhead dwarfs the brain must render "static overhead",
/// and one whose document dwarfs both must render "document". A row hardcoding
/// the declaration order would name a 1,000-token term as the reason a
/// 50,000-token floor cannot come down — true-looking and useless.
#[test]
fn compaction_floor_card_row_names_the_actual_largest_term_not_the_first() {
    // Static overhead 50,000 dwarfs skill/brain 1,000. Window 60,000 so the
    // 53,892 floor is above the gate, as a refusal row's must be.
    let overhead_wins = CompactionFloor {
        skill_or_brain_tokens: 1_000,
        document_tokens: 2_892,
        static_overhead_tokens: 50_000,
        floor_tokens: 53_892,
        floor_pct: 89.82,
    };
    assert!(
        overhead_wins.above_gate(COMPACTION_TARGET_PCT),
        "probe: the fixture floor must be above the gate"
    );
    assert_eq!(
        overhead_wins.largest_term(),
        ("static overhead", 50_000),
        "static overhead is the largest term here, not the first declared"
    );
    let (term, tokens) = overhead_wins.largest_term();
    let line = crate::channels::telegram::flow::compaction_floor_line(
        overhead_wins.floor_pct,
        term,
        tokens,
        COMPACTION_TARGET_PCT,
    );
    assert_eq!(
        line, "⛔ compact refused: floor 89.8% — static overhead 50000 tok; the gate needs 65%",
        "the row must name the actual largest term"
    );
    assert_eq!(line.lines().count(), 1, "exactly ONE card line: {line:?}");
    assert!(
        !line.contains("skill/brain"),
        "the first-declared term must NOT be named when it is not the largest: {line}"
    );
    assert!(
        line.contains("static overhead"),
        "the actual largest term must be named: {line}"
    );
    assert!(
        line.contains("50000"),
        "the actual largest term's count must be printed in full: {line}"
    );

    // The middle-declared term wins next: document 500 beats both others.
    let document_wins = CompactionFloor {
        skill_or_brain_tokens: 10,
        document_tokens: 500,
        static_overhead_tokens: 400,
        floor_tokens: 910,
        floor_pct: 75.83,
    };
    assert_eq!(document_wins.largest_term(), ("document", 500));
    let (term, tokens) = document_wins.largest_term();
    let line = crate::channels::telegram::flow::compaction_floor_line(
        document_wins.floor_pct,
        term,
        tokens,
        COMPACTION_TARGET_PCT,
    );
    assert_eq!(
        line, "⛔ compact refused: floor 75.8% — document 500 tok; the gate needs 65%",
        "the middle term must render when it is the largest"
    );
    assert_eq!(line.lines().count(), 1, "exactly ONE card line: {line:?}");
    assert!(
        !line.contains("skill/brain") && !line.contains("static overhead"),
        "neither other term may be named when the document is the largest: {line}"
    );
}

/// The refusal must not fire on an ordinary window. A floor below the gate is
/// the normal case, and refusing it would disable compaction for every session
/// — the risk DESIGN.md names as the one this fix takes.
#[test]
fn a_floor_below_the_gate_is_not_a_refusal() {
    let mut c = ctx(200_000);
    c.add_message(Message::user("q0"));
    AgentService::apply_scoped_compaction_summary(&mut c, CompactionScope::FullWindow, "FIRST");
    // Grow a live delta until the window is over the gate. A pass CAN remove a
    // delta, so this window must keep compacting — the floor is what decides,
    // and it is nowhere near the gate. Grown rather than hand-sized so the
    // fixture does not depend on the tokenizer's exact rate.
    let mut i = 0usize;
    while c.budget_usage_pct(0) <= COMPACTION_TARGET_PCT {
        c.add_message(Message::user(format!(
            "delta-{i} {}",
            "the quick brown fox jumps over the lazy dog ".repeat(200)
        )));
        i += 1;
        assert!(i < 200, "the fixture must cross the gate");
    }

    let floor = c.true_floor(AgentContext::DEFAULT_SUMMARY_TOKENS, 0);
    assert!(
        !floor.above_gate(COMPACTION_TARGET_PCT),
        "a window filled with removable messages must still compact: floor {:.1}%",
        floor.floor_pct
    );
    assert!(
        c.budget_usage_pct(0) > COMPACTION_TARGET_PCT,
        "probe: the same window IS over the gate, so only the floor decides this"
    );
}
