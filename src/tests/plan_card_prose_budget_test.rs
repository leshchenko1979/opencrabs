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
