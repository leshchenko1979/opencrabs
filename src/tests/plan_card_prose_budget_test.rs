//! Plan-card PROSE budget: fair-share allocation with honest truncation (#983).
//!
//! The classic card (`sendMessage`, 4096-char cap) spent one 2400-char prose
//! budget **first-come in document order** and cut each section with a
//! head-only `truncate_chars` that appends no marker. Measured on the live box
//! for the *Fix CI Ship Process* plan — 17,310 chars across five sections —
//! Context (3171) consumed the whole budget and the `break` then dropped the
//! four following sections entirely, so the implementation plan (11,369 chars)
//! never reached the message at all.
//!
//! These tests pin the replacement: every section gets a share, any section
//! that loses text says so inline, and OPTIONAL detail stays inside the budget.
//!
//! #1110 later narrowed the cap: `## Context` and `## Implementation steps`
//! carry the approval decision and are exempt, so the budget now binds the
//! supporting detail only. The required-section guarantees themselves live in
//! `plan_card_required_sections_test.rs`.
//!
//! Distinct from `plan_card_budget_test.rs`, which covers the TUI card HEIGHT
//! budget (#1750) — different budget, different surface.

use crate::channels::telegram::flow_chrome::ProseSection;
use crate::channels::telegram::plan_card::{render_plan_card_html, render_plan_card_rich_html};

/// The live fixture's section lengths, in document order: Context 3171 ·
/// Tool-log review 1224 · Design diagram 705 · Implementation steps 11369 ·
/// Verification and boundaries 841 — 17,310 chars total.
const LIVE_FIXTURE: [usize; 5] = [3171, 1224, 705, 11369, 841];

const HEADINGS: [&str; 5] = [
    "Context",
    "Tool-log review",
    "Design diagram",
    "Implementation steps",
    "Verification and boundaries",
];

/// A body of exactly `len` chars, deterministic and distinct per section so a
/// mixed-up section is visible rather than merely a wrong length.
fn body_of(heading: &str, len: usize) -> String {
    let seed = format!("{heading}: ");
    let mut s = String::with_capacity(len);
    while s.chars().count() < len {
        s.push_str(&seed);
    }
    s.chars().take(len).collect()
}

fn live_fixture() -> Vec<ProseSection> {
    LIVE_FIXTURE
        .iter()
        .zip(HEADINGS)
        .map(|(&len, heading)| ProseSection {
            heading: Some(heading.to_string()),
            body: body_of(heading, len),
        })
        .collect()
}

fn many_sections(n: usize) -> Vec<ProseSection> {
    (0..n)
        .map(|i| ProseSection {
            heading: Some(format!("Section {i}")),
            body: body_of(&format!("Section {i}"), 300),
        })
        .collect()
}

/// Visible text of a rendered fragment: every `<…>` span removed, so tag
/// names cannot be mistaken for prose.
fn strip_tags(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut in_tag = false;
    for c in s.chars() {
        match c {
            '<' => in_tag = true,
            '>' => in_tag = false,
            _ if !in_tag => out.push(c),
            _ => {}
        }
    }
    out
}

/// One per prose section actually delivered.
fn prose_section_count(html: &str) -> usize {
    html.matches("<blockquote expandable>").count()
}

/// #983 — the defect itself. Before the fix this render carried ONE section
/// (Context, cut mid-word) and no trace of the other four; the implementation
/// plan was simply absent. Every heading must now appear.
#[tokio::test]
async fn every_section_renders_when_budget_is_overspent() {
    let sections = live_fixture();
    let html = render_plan_card_html(Some("Fix CI Ship Process"), None, Some(&sections), None)
        .await
        .expect("a plan with prose renders a card");

    for heading in HEADINGS {
        assert!(
            html.contains(heading),
            "section '{heading}' is missing from the card: the prose budget \
             starved it, which is the #983 defect"
        );
    }
    assert_eq!(
        prose_section_count(&html),
        HEADINGS.len(),
        "every one of the five sections must reach the card"
    );
}

/// #983 + #1110 — the budget now binds the OPTIONAL prose only.
///
/// #983 made the budget a hard cap on total prose. #1110 changed the contract:
/// `## Context` and `## Implementation steps` carry the approval decision and
/// are exempt, so the cap applies to supporting detail. This test states the
/// new contract in both directions rather than dropping the bound — the
/// optional share is still capped, and the required sections are still the
/// reason the total exceeds it.
#[tokio::test]
async fn optional_prose_stays_within_budget_while_required_prose_is_exempt() {
    let sections = live_fixture();
    let html = render_plan_card_html(Some("Fix CI Ship Process"), None, Some(&sections), None)
        .await
        .expect("a plan with prose renders a card");

    // Per-section rendered prose, stripped of markup: each blockquote body
    // minus its bold heading line.
    let rendered: Vec<usize> = html
        .split("<blockquote expandable>")
        .skip(1)
        .map(|chunk| {
            let body = chunk.split("</blockquote>").next().unwrap_or_default();
            let without_heading = body.split('\n').skip(1).collect::<String>();
            strip_tags(&without_heading).chars().count()
        })
        .collect();
    assert_eq!(rendered.len(), HEADINGS.len(), "one block per section");

    // Optional sections (1, 2, 4 in document order) share the budget.
    let optional_total: usize = [1usize, 2, 4].iter().map(|&i| rendered[i]).sum();
    assert!(
        optional_total <= 2400,
        "optional prose is {optional_total} chars, over the 2400 budget: the \
         cap still binds supporting detail"
    );
    assert!(
        optional_total > 0,
        "the fixture must actually render optional prose, else the bound \
         proves nothing"
    );

    // The required sections are exempt, so the grand total is over budget by
    // design. Asserted as a lower bound rather than an exact count: markup
    // normalisation makes the exact rendered width the renderer's business,
    // while "the required prose alone exceeds the budget" is the contract.
    let required_total: usize = rendered[0] + rendered[3];
    assert!(
        required_total > 2400,
        "Context + Implementation steps render {required_total} chars; if they \
         fitted the budget this test would not be exercising the exemption"
    );
    // Thresholds, not exact widths: the bodies are passed through the markdown
    // renderer, which trims, so the rendered count is the renderer's business.
    // The pre-#1110 numbers are what these discriminate against — Context was
    // cut to 1,395 and Implementation steps received 0 and vanished entirely.
    assert!(
        rendered[0] > 3000,
        "Context must render whole regardless of the budget, got {} (pre-fix: 1395)",
        rendered[0]
    );
    assert!(
        rendered[3] > 11000,
        "Implementation steps must render whole regardless of the budget, got {} (pre-fix: 0, \
         the section did not appear at all)",
        rendered[3]
    );
}

/// A section that lost text must SAY so. The old head-only cut appended no
/// marker, so a truncated plan read as a complete one — the honesty half of
/// the fix (`truncate_chars_tail_preserving`, #490).
#[tokio::test]
async fn cut_sections_carry_the_omitted_marker() {
    let sections = live_fixture();
    let html = render_plan_card_html(Some("Fix CI Ship Process"), None, Some(&sections), None)
        .await
        .expect("a plan with prose renders a card");

    assert!(
        html.contains("truncated"),
        "a cut section must carry its marker; without it the card claims to \
         be the whole plan"
    );
}

/// A plan whose prose already fits renders byte-identically to before: no
/// marker, no cut, every section whole. The fix must not touch short plans.
#[tokio::test]
async fn short_plan_renders_every_section_whole() {
    let sections = vec![
        ProseSection {
            heading: Some("Context".to_string()),
            body: body_of("Context", 400),
        },
        ProseSection {
            heading: Some("Steps".to_string()),
            body: body_of("Steps", 500),
        },
    ];
    let html = render_plan_card_html(Some("Short plan"), None, Some(&sections), None)
        .await
        .expect("a plan with prose renders a card");

    assert!(
        !html.contains("truncated"),
        "a 900-char plan fits the 2400 budget and must not be cut"
    );
    assert_eq!(prose_section_count(&html), 2);
    for sec in &sections {
        assert!(
            html.contains(&sec.body),
            "an uncut body must appear verbatim in the card"
        );
    }
}

/// #983 step 2 — the card bounds how many sections it shows. Past
/// `MAX_CARD_SECTIONS` (12) every fair share falls under the 200-char
/// readable-body floor, so the card would carry twelve stubs instead of
/// twelve sections. The overflow is ANNOUNCED rather than silently dropped.
#[tokio::test]
async fn section_count_is_bounded_and_overflow_is_announced() {
    let sections = many_sections(20);
    let html = render_plan_card_html(Some("Twenty sections"), None, Some(&sections), None)
        .await
        .expect("a plan with prose renders a card");

    assert_eq!(
        prose_section_count(&html),
        12,
        "the classic card renders at most MAX_CARD_SECTIONS sections"
    );
    assert!(
        html.contains("8 more sections"),
        "the overflow must be announced with the count that was withheld \
         (20 - 12); got: {html}"
    );
    assert!(
        !html.contains("Section 19"),
        "a section past the bound must not render"
    );
}

/// The rich path is unbounded by design (32K cap, no budget): the same
/// 20-section document must render every section there. This is the control
/// proving the bound belongs to the classic arm, not to the document.
#[tokio::test]
async fn rich_path_renders_every_section_of_the_same_document() {
    let sections = many_sections(20);
    let html = render_plan_card_rich_html(Some("Twenty sections"), None, Some(&sections), None)
        .await
        .expect("a plan with prose renders a card");

    assert!(
        html.contains("Section 19"),
        "the rich path carries no budget and must render every section"
    );
    assert!(
        !html.contains("more sections"),
        "the rich path has no overflow to announce"
    );
}

// ---------------------------------------------------------------------------
// #649 — the BOUNDED rich card.
//
// The rich arm used to assemble the WHOLE design document and then throw it
// away when it exceeded `RICH_CARD_CEILING` (32,768), falling back to the
// 4,096-char classic card that cuts `## Context` / `## Implementation steps`
// mid-sentence. Measured on this box: one real plan was 338,887 chars, with
// its two required sections alone at 18,439 + 66,861 = 85,300.
//
// The owner's directive: the card becomes a BOUNDED SUMMARY, the `.md` stays
// the record, and the required sections render IN FULL whenever they fit.
// ---------------------------------------------------------------------------

use crate::channels::telegram::plan_card::{
    BoundedRichCard, CARD_TRIM_NOTICE, RICH_CARD_CEILING, plan_bounded_rich_prose,
    plan_bounded_rich_prose_with, render_plan_card_markdown, render_plan_card_markdown_bounded,
    truncate_markup_tail_preserving,
};

/// The #649 fixture: a required pair that FITS the ceiling, plus one optional
/// section that cannot. 10,000 + 12,000 + 40,000 = 62,000 chars of prose against
/// a 32,768 ceiling — bounded, but not by so much that budgeting is hopeless.
///
/// The brief's sketch said a 5,000-char Context; 10,000 is used instead on
/// purpose. At 5,000 the UNPROTECTED water-fill still hands Context its full
/// share (28,384 / 3 ≈ 9,461 > 5,000), so the negative control would only prove
/// half the guarantee — one required section cut, the other accidentally whole.
/// At 10,000 both required sections lose text when protection is off, which is
/// what makes the positive test non-vacuous.
fn bounded_fixture() -> Vec<ProseSection> {
    vec![
        ProseSection {
            heading: Some("Context".to_string()),
            body: body_of("Context", 10_000),
        },
        ProseSection {
            heading: Some("Implementation steps".to_string()),
            body: body_of("Implementation steps", 12_000),
        },
        ProseSection {
            heading: Some("Revision 41 — changelog".to_string()),
            body: body_of("Revision 41", 40_000),
        },
    ]
}

/// The positive guarantee: the required pair renders WHOLE, and only the
/// optional changelog section is cut.
#[tokio::test]
async fn bounded_rich_card_keeps_required_whole_and_cuts_optional() {
    let sections = bounded_fixture();
    let plan = plan_bounded_rich_prose(&sections, RICH_CARD_CEILING);

    assert!(
        !plan.required_truncated,
        "the required pair (22,000) fits the 32,768 ceiling, so this fixture \
         must take the budgeting path, not the overflow path"
    );
    assert_eq!(
        plan.render.len(),
        3,
        "every section still renders: {plan:?}"
    );
    assert!(
        plan.bodies[0].is_none(),
        "## Context must render verbatim: it carries the approval decision"
    );
    assert!(
        plan.bodies[1].is_none(),
        "## Implementation steps must render verbatim: it carries the approval \
         decision"
    );
    let optional = plan.bodies[2]
        .as_deref()
        .expect("the 40,000-char optional section cannot fit and must be cut");
    assert!(
        optional.chars().count() < 40_000,
        "the optional body must be shorter than its original 40,000 chars, got {}",
        optional.chars().count()
    );
    assert!(
        optional.contains("truncated"),
        "a cut body must carry `truncate_chars_tail_preserving`'s marker; \
         without it the card claims to be the whole design"
    );
    assert_eq!(
        plan.cuts.len(),
        1,
        "exactly one section lost text, so exactly one cut is recorded: {plan:?}"
    );
    assert_eq!(plan.cuts[0].heading, "Revision 41 — changelog");
}

/// The NEGATIVE CONTROL: the same fixture with protection switched off must
/// cut the required sections too. Without this, the test above would pass even
/// if the fixture simply fitted the ceiling.
#[tokio::test]
async fn negative_control_without_protection_required_is_cut_too() {
    let sections = bounded_fixture();
    let plan = plan_bounded_rich_prose_with(&sections, RICH_CARD_CEILING, false);

    assert!(
        plan.bodies[0].is_some(),
        "with no protection the water-fill must cut ## Context; it stayed \
         whole, so the fixture does not actually exercise the bound"
    );
    assert!(
        plan.bodies[1].is_some(),
        "with no protection the water-fill must cut ## Implementation steps; \
         it stayed whole, so the fixture does not actually exercise the bound"
    );
    // And the protected run over the SAME fixture keeps both whole — the two
    // assertions together are the proof.
    let protected = plan_bounded_rich_prose(&sections, RICH_CARD_CEILING);
    assert!(protected.bodies[0].is_none());
    assert!(protected.bodies[1].is_none());
}

/// A plan that already fits must render BYTE-IDENTICALLY to the fidelity card.
/// The bound has to be invisible to every plan that never needed it.
#[tokio::test]
async fn short_plan_bounded_render_is_byte_identical() {
    let sections = vec![
        ProseSection {
            heading: Some("Context".to_string()),
            body: body_of("Context", 400),
        },
        ProseSection {
            heading: Some("Implementation steps".to_string()),
            body: body_of("Implementation steps", 900),
        },
        ProseSection {
            heading: Some("Notes".to_string()),
            body: body_of("Notes", 300),
        },
    ];
    let rows = vec!["- [ ] step one".to_string(), "- [ ] step two".to_string()];

    let fidelity =
        render_plan_card_markdown(Some("Short plan"), Some(&rows), Some(&sections), None)
            .await
            .expect("a plan with prose renders a card");
    let bounded = render_plan_card_markdown_bounded(
        Some("Short plan"),
        Some(&rows),
        Some(&sections),
        None,
        0,
    )
    .await;
    let BoundedRichCard::Card(bounded) = bounded else {
        panic!("a 1,600-char plan fits the 32,768 ceiling and must render a card");
    };

    assert_eq!(
        bounded, fidelity,
        "the bounded render must be byte-identical to the fidelity render for a \
         plan that fits — otherwise the bound silently changes short cards"
    );
    assert!(
        !bounded.contains("truncated"),
        "nothing was cut, so no omission marker may appear"
    );
}

/// The measured archive case: the required pair ALONE is 85,300 chars, 2.6x the
/// ceiling. Budgeting cannot fix that, and the planner must say so instead of
/// producing an over-ceiling body.
#[tokio::test]
async fn required_alone_over_ceiling_ships_a_truncated_rich_card() {
    let sections = vec![
        ProseSection {
            heading: Some("Context".to_string()),
            body: body_of("Context", 18_439),
        },
        ProseSection {
            heading: Some("Implementation steps".to_string()),
            body: body_of("Implementation steps", 66_861),
        },
        ProseSection {
            heading: Some("Revision 41 — changelog".to_string()),
            body: body_of("Revision 41", 5_000),
        },
    ];
    let plan = plan_bounded_rich_prose(&sections, RICH_CARD_CEILING);

    assert!(
        plan.required_truncated,
        "18,439 + 66,861 = 85,300 chars of required prose cannot fit a 32,768 \
         ceiling, so the planner must take the smart-truncation path"
    );
    // The owner's directive: the card stays RICH and is truncated smartly. Both
    // required sections must still be present, each carrying its own inline
    // omission marker — not dropped, not stubbed, not handed to the classic arm.
    assert_eq!(
        plan.render.len(),
        2,
        "both required sections must still render: {plan:?}"
    );
    for (k, body) in plan.bodies.iter().enumerate() {
        let body = body
            .as_deref()
            .unwrap_or_else(|| panic!("required section {k} must carry a truncated body"));
        assert!(
            body.contains("… (truncated "),
            "required section {k} must state its own omission inline: {body:.80}"
        );
    }
    assert_eq!(
        plan.cuts.len(),
        2,
        "both required cuts must be recorded so each is logged and announced"
    );
    assert_eq!(
        plan.withheld, 1,
        "supporting detail cannot share a budget that is already overspent"
    );

    // And the RENDERER ships that card — a rich body inside the ceiling — rather
    // than degrading to the classic arm.
    let card = render_plan_card_markdown_bounded(
        Some("Fix CI Ship Process"),
        None,
        Some(&sections),
        None,
        0,
    )
    .await;
    let BoundedRichCard::Card(md) = card else {
        panic!(
            "an over-long design must still ship a RICH card with smart \
             truncation, not degrade to the plain classic card"
        );
    };
    assert!(
        md.chars().count() <= RICH_CARD_CEILING,
        "the truncated card must fit the ceiling: {} chars",
        md.chars().count()
    );
    for heading in ["Context", "Implementation steps"] {
        assert!(
            md.contains(heading),
            "the truncated rich card must still carry '{heading}'"
        );
    }
    assert!(
        md.contains("… (truncated "),
        "the truncated rich card must state its omission inline"
    );
    assert!(
        md.contains(CARD_TRIM_NOTICE.trim()),
        "the truncated rich card must point at the design document"
    );
}

/// REGRESSION (#649 follow-up): a design whose required pair is close to — but
/// still inside — the ceiling must NOT degrade to the plain classic card.
///
/// The planner decides overflow from an ESTIMATE (`bounded_card_reserve`), and
/// that estimate is deliberately generous: 4,096 chrome where the measured
/// non-prose cost is 2,496, plus 96 per section. A design landing in the band
/// between "required + estimate" and the true assembled size was therefore
/// declared unrenderable while it fit with thousands of chars to spare.
///
/// Measured live: required 28,696 + estimate 4,288 = 32,984 > 32,768 reported
/// overflow, while the assembled card was 30,083 chars — the owner saw a plain
/// card for a plan that fit the rich one.
#[tokio::test]
async fn required_pair_inside_the_ceiling_is_not_refused_by_the_estimate() {
    // 14,510 + 14,186 = 28,696 required chars: the exact live measurement.
    // Plus the 4,288 estimate this sums to 32,984, over the 32,768 ceiling —
    // so the ESTIMATE says overflow. The assembled card does not.
    let sections = vec![
        ProseSection {
            heading: Some("Context".to_string()),
            body: body_of("Context", 14_510),
        },
        ProseSection {
            heading: Some("Implementation steps".to_string()),
            body: body_of("Implementation steps", 14_186),
        },
    ];
    let plan = plan_bounded_rich_prose(&sections, RICH_CARD_CEILING);
    assert!(
        plan.required_truncated,
        "the ESTIMATE must still report overflow here — that is the condition \
         this test exercises: the estimate is pessimistic"
    );

    // The renderer must MEASURE before believing the estimate, and rescue the
    // card that actually fits.
    let card = render_plan_card_markdown_bounded(
        Some("Push-triggered gates"),
        None,
        Some(&sections),
        None,
        0,
    )
    .await;
    let BoundedRichCard::Card(md) = card else {
        panic!(
            "a 28,696-char required pair assembles to well under the 32,768 \
             ceiling and must render a rich card, not degrade to the classic one"
        );
    };
    assert!(
        md.chars().count() <= RICH_CARD_CEILING,
        "the rescued card must itself fit the ceiling: {} chars",
        md.chars().count()
    );
    // And it carries both required sections WHOLE — the point of the rescue.
    assert!(
        md.contains("Implementation steps"),
        "the rescued card must still carry the required sections"
    );

    // NEGATIVE CONTROL: the same measure-before-refuse logic must NOT rescue a
    // design that genuinely cannot fit. Without this, the test above would pass
    // on a renderer that simply never reports overflow.
    let oversized = vec![
        ProseSection {
            heading: Some("Context".to_string()),
            body: body_of("Context", 18_439),
        },
        ProseSection {
            heading: Some("Implementation steps".to_string()),
            body: body_of("Implementation steps", 66_861),
        },
    ];
    let card = render_plan_card_markdown_bounded(
        Some("Push-triggered gates"),
        None,
        Some(&oversized),
        None,
        0,
    )
    .await;
    let BoundedRichCard::Card(md) = card else {
        panic!(
            "an 85,300-char required pair must still ship a RICH card with \
             smart truncation — never the plain classic card"
        );
    };
    assert!(
        md.chars().count() <= RICH_CARD_CEILING,
        "even the truncated card must fit the ceiling: {} chars",
        md.chars().count()
    );
    assert!(
        md.contains("… (truncated "),
        "the truncated card must state what it dropped"
    );
}

/// REGRESSION (#649 follow-up): the truncation path must charge chrome for the
/// sections it actually RENDERS, not for every section in the document.
///
/// Measured live on a 42-section design (session `8daa376e`): required prose
/// 84,605 chars, but the shipped card carried only 75,680 — 8,925 dropped —
/// while still leaving 2,971 chars of headroom under the ceiling. The reserve
/// was `4_096 + 42 * 96 = 8,128`, charging markup for 40 sections the truncation
/// path withholds and never emits. Only two `<details>` blocks render, so the
/// reserve is `4_096 + 2 * 96 = 4,288`.
#[tokio::test]
async fn required_truncation_reserves_chrome_only_for_rendered_sections() {
    // Two required sections plus 40 optional ones the truncation path withholds.
    let mut sections = vec![
        ProseSection {
            heading: Some("Context".to_string()),
            body: body_of("Context", 18_437),
        },
        ProseSection {
            heading: Some("Implementation steps".to_string()),
            body: body_of("Implementation steps", 66_168),
        },
    ];
    for k in 0..40 {
        sections.push(ProseSection {
            heading: Some(format!("Revision {k} — changelog")),
            body: body_of("changelog", 5_000),
        });
    }
    let plan = plan_bounded_rich_prose(&sections, RICH_CARD_CEILING);
    assert!(plan.required_truncated, "84,605 required chars cannot fit");
    assert_eq!(plan.render.len(), 2, "only the required pair renders");

    let kept: usize = plan
        .bodies
        .iter()
        .flatten()
        .map(|b| b.chars().count())
        .sum();
    // With the bug the budget was 32_768 - 8_128 = 24_640; with the fix it is
    // 32_768 - 4_288 = 28_480. Assert the FIXED floor, so the old arithmetic
    // fails this test by 3,840 chars.
    assert!(
        kept > 27_000,
        "the truncation path must not reserve markup for sections it withholds: \
         kept {kept} chars, expected the ~28,480 budget the two rendered \
         sections actually share"
    );
}

// ---------------------------------------------------------------------------
// Markup-aware truncation (#649)
// ---------------------------------------------------------------------------

/// A body whose 2:1 head lands INSIDE an open fenced block.
///
/// Layout: 40 chars of prose, then a 6,000-char fence, then 2,000 chars of
/// prose. A 3,000-char budget puts the head at ~1,973 — 1,933 chars into the
/// fence — which is exactly the live failure: the preserved tail then renders
/// as code because the fence was never closed.
fn body_with_fence_across_the_head_cut() -> String {
    let mut s = String::from("## Implementation steps\n\nIntro line before the block.\n\n");
    s.push_str("```mermaid\n");
    for i in 0..200 {
        s.push_str(&format!("    A->>B: step {i} of the diagram\n"));
    }
    s.push_str("```\n\n");
    for i in 0..60 {
        s.push_str(&format!("{i}. trailing numbered step after the diagram\n"));
    }
    s
}

#[test]
fn cut_never_lands_inside_a_fenced_block() {
    let body = body_with_fence_across_the_head_cut();
    let total = body.chars().count();
    let budget = 3_000;
    let (out, dropped) = truncate_markup_tail_preserving(&body, budget);

    // The cut happened, and the reported loss is real.
    assert!(
        dropped > 0,
        "fixture must exceed the budget: {total} vs {budget}"
    );
    // The reported loss is the omitted MIDDLE: out is head + marker + tail, and
    // a straddled fence is REPAIRED at each cut (a closing delimiter appended to
    // the head, an opening one prepended to the tail). So strip the repair
    // delimiters first, then the invariant is head + tail + dropped == total.
    let (head_part, rest) = out
        .split_once("\n… (truncated")
        .expect("output must carry the omission marker");
    let tail_part = rest.split_once(" …\n").expect("marker must be closed").1;
    let head_raw = head_part.strip_suffix("\n```").unwrap_or(head_part);
    let tail_raw = tail_part.strip_prefix("```\n").unwrap_or(tail_part);
    assert_eq!(
        head_raw.chars().count() + tail_raw.chars().count() + dropped,
        total,
        "head + tail + dropped must reconstruct the original body"
    );
    assert!(
        body.starts_with(head_raw),
        "the kept head must be a verbatim prefix of the body"
    );
    assert!(
        body.ends_with(tail_raw),
        "the kept tail must be a verbatim suffix of the body"
    );

    // The guarantee: the head ends at the fence's OPENING delimiter, so the
    // preserved head carries no unbalanced fence.
    let head = out
        .split("\n… (truncated")
        .next()
        .expect("head before marker");
    assert_eq!(
        head.matches("```").count() % 2,
        0,
        "head must not end inside an open fence; got {} fences",
        head.matches("```").count()
    );

    // And the whole output is fence-balanced: what renders after the marker is
    // prose, not monospace.
    assert_eq!(
        out.matches("```").count() % 2,
        0,
        "output must be fence-balanced"
    );
}

/// The control: the plain character cut DOES break the fence on the same body.
/// Without this, the test above could pass on a fixture that never had a fence
/// straddling the boundary.
#[test]
fn naive_character_cut_breaks_the_same_fence() {
    let body = body_with_fence_across_the_head_cut();
    let (naive, _) = crate::utils::string::truncate_chars_tail_preserving(&body, 3_000);
    let head = naive
        .split("\n… (truncated")
        .next()
        .expect("head before marker");
    assert_eq!(
        head.matches("```").count() % 2,
        1,
        "the naive cut is expected to end INSIDE the fence — that is the defect"
    );
}

#[test]
fn cut_never_splits_an_html_tag() {
    let mut body = String::from("## Context\n\n");
    body.push_str(&"filler prose that pads the head. ".repeat(120));
    body.push_str("<b>CRITICAL-CLAIM</b>");
    body.push_str(&" tail prose after the tag. ".repeat(60));

    let (out, _) = truncate_markup_tail_preserving(&body, 2_600);
    let head = out
        .split("\n… (truncated")
        .next()
        .expect("head before marker");
    assert!(
        !head.ends_with("<b"),
        "head must not end mid-tag; ended with {:?}",
        &head[head.len().saturating_sub(12)..]
    );
    assert!(
        head.matches('<').count() >= head.matches('>').count(),
        "head must not leave a tag opened and unclosed"
    );
}

#[test]
fn short_body_is_returned_verbatim() {
    let body = "## Context\n\nShort.\n\n```\ncode\n```\n";
    let (out, dropped) = truncate_markup_tail_preserving(body, 4_000);
    assert_eq!(out, body, "under budget the body must be untouched");
    assert_eq!(dropped, 0);
}

/// REGRESSION (#649, measured live 2026-12-01): the bounded planner sized prose
/// against the RAW markdown it renders, but the body the API receives is that
/// markdown AFTER media substitution and the `#155` footer. On a 42-section
/// design the planner converged at 32,512 chars — inside `RICH_CARD_CEILING` —
/// while the assembled body measured 33,536, so the caller's verdict refused a
/// card the planner had sized to fit and the plain classic card shipped anyway.
///
/// The caller therefore passes the bytes its own assembly adds as `reserve`,
/// and the renderer must hold the card inside `ceiling - reserve`.
///
/// DISCRIMINATING PAIR: the same fixture rendered with and without a reserve
/// must differ. A renderer that ignored `reserve` would return the identical
/// card for both calls and pass a "fits the ceiling" assert on its own, so the
/// strict inequality is what proves the parameter is actually threaded.
#[tokio::test]
async fn reserve_shrinks_the_bounded_card_by_the_caller_overhead() {
    let oversized = vec![
        ProseSection {
            heading: Some("Context".to_string()),
            body: body_of("Context", 18_439),
        },
        ProseSection {
            heading: Some("Implementation steps".to_string()),
            body: body_of("Implementation steps", 66_861),
        },
    ];

    let unreserved = render_plan_card_markdown_bounded(
        Some("Push-triggered gates"),
        None,
        Some(&oversized),
        None,
        0,
    )
    .await;
    let BoundedRichCard::Card(unreserved) = unreserved else {
        panic!("the truncated fixture must ship a rich card without a reserve");
    };

    // The measured live overage was 1,024 chars; 4,096 is well inside the
    // ceiling for this fixture and large enough that a shrink is unmistakable.
    const RESERVE: usize = 4_096;
    let reserved = render_plan_card_markdown_bounded(
        Some("Push-triggered gates"),
        None,
        Some(&oversized),
        None,
        RESERVE,
    )
    .await;
    let BoundedRichCard::Card(reserved) = reserved else {
        panic!("the truncated fixture must still ship a rich card WITH a reserve");
    };

    let unreserved_len = unreserved.chars().count();
    let reserved_len = reserved.chars().count();
    assert!(
        reserved_len <= RICH_CARD_CEILING - RESERVE,
        "a reserved render must fit the shrunk ceiling: {reserved_len} chars \
         against {} (ceiling {} - reserve {RESERVE})",
        RICH_CARD_CEILING - RESERVE,
        RICH_CARD_CEILING
    );
    assert!(
        reserved_len < unreserved_len,
        "the reserve must actually shrink the card — got {reserved_len} reserved \
         vs {unreserved_len} unreserved. Equal lengths mean `reserve` is not \
         threaded into the planner and the caller's overhead is still unaccounted."
    );
    // Both arms keep the smart-truncation contract: a rich card that says what
    // it dropped, never a silent cut.
    for (label, card) in [("reserved", &reserved), ("unreserved", &unreserved)] {
        assert!(
            card.contains("… (truncated "),
            "the {label} card must state what it dropped"
        );
    }
}
