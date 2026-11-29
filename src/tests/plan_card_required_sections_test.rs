//! Plan card REQUIRED SECTIONS (#1110): `## Context` and `## Implementation
//! steps` render in full, on every arm, and a card that cannot carry them says
//! so instead of quietly shipping a stub.
//!
//! The defect these pin: the classic card spent one 2,400-char prose budget
//! first-come in document order, so on the live *Fix CI Ship Process* plan the
//! 11,369-char `## Implementation steps` body received an allocation of **zero**
//! and never reached the reader at all. The plan a reviewer was asked to approve
//! did not contain its own implementation steps.
//!
//! Every claim here is stated as a discriminating PAIR — the protected render
//! and the unprotected one, `Fits` and `TooLong`, the notice present and absent
//! — because a bare `assert!(html.contains(...))` cannot tell a working
//! protection from a vacuous one.

use crate::channels::telegram::flow_chrome::ProseSection;
use crate::channels::telegram::plan_card::{
    CARD_TRIM_NOTICE, CardOptions, ClassicProsePlan, REQUIRED_SECTION_HEADINGS, RICH_CARD_CEILING,
    RichCardVerdict, SectionClass, plan_classic_prose, render_plan_card_html,
    render_plan_card_html_trim_notice, render_plan_card_html_wire, rich_card_verdict,
    section_class,
};

/// The live fixture, in document order: Context 3,171 · Tool-log review 1,224 ·
/// Design diagram 705 · Implementation steps 11,369 · Verification and
/// boundaries 841 — 17,310 chars total, which is the card that exposed #1110.
const LIVE_LENS: [usize; 5] = [3171, 1224, 705, 11369, 841];

const LIVE_HEADINGS: [&str; 5] = [
    "Context",
    "Tool-log review",
    "Design diagram",
    "Implementation steps",
    "Verification and boundaries",
];

/// Last-line sentinel for `## Context`, as the design specifies: matched from
/// the body's final characters, never by length.
const CONTEXT_SENTINEL: &str = "ZqMidContextSentinel";
/// Last-line sentinel for `## Implementation steps`.
const STEPS_SENTINEL: &str = "ZqMidStepsSentinel";
/// Mid-body sentinel for `## Implementation steps`.
///
/// Needed as well as the last-line one, and the reason is the point:
/// `truncate_chars_tail_preserving` keeps the head AND the tail of an over-long
/// body, so a last-line sentinel survives a cut and cannot, on its own, tell a
/// whole section from a stubbed one. Only a sentinel in the middle dies with the
/// dropped text, so only it discriminates.
const STEPS_MID_SENTINEL: &str = "ZqMidStepsBulk";
/// Mid-body sentinel for `## Context`.
const CONTEXT_MID_SENTINEL: &str = "ZqMidContextBulk";

/// A body of exactly `len` chars carrying `mid` at its midpoint and `tail` at
/// its end.
fn body_with_sentinels(heading: &str, len: usize, mid: &str, tail: &str) -> String {
    let seed = format!("{heading}. ");
    let mut filler = String::with_capacity(len);
    while filler.chars().count() < len {
        filler.push_str(&seed);
    }
    let mut chars: Vec<char> = filler.chars().take(len).collect();
    let mid_at = len / 2;
    for (k, c) in mid.chars().enumerate() {
        if mid_at + k < chars.len() {
            chars[mid_at + k] = c;
        }
    }
    let tail_at = len.saturating_sub(tail.chars().count());
    for (k, c) in tail.chars().enumerate() {
        if tail_at + k < chars.len() {
            chars[tail_at + k] = c;
        }
    }
    chars.into_iter().collect()
}

fn live_fixture() -> Vec<ProseSection> {
    LIVE_LENS
        .iter()
        .zip(LIVE_HEADINGS)
        .map(|(&len, heading)| ProseSection {
            heading: Some(heading.to_string()),
            body: match heading {
                "Context" => {
                    body_with_sentinels(heading, len, CONTEXT_MID_SENTINEL, CONTEXT_SENTINEL)
                }
                "Implementation steps" => {
                    body_with_sentinels(heading, len, STEPS_MID_SENTINEL, STEPS_SENTINEL)
                }
                _ => body_with_sentinels(heading, len, "", ""),
            },
        })
        .collect()
}

/// Rendered prose width of one section, as it reached the card: the blockquote
/// body minus its bold heading line, with every tag removed so markup cannot be
/// mistaken for prose.
fn rendered_prose_widths(html: &str) -> Vec<usize> {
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
    html.split("<blockquote expandable>")
        .skip(1)
        .map(|chunk| {
            let body = chunk.split("</blockquote>").next().unwrap_or_default();
            let without_heading: String = body.split('\n').skip(1).collect();
            strip_tags(&without_heading).chars().count()
        })
        .collect()
}

/// POSITIVE: the budget is overspent and the two required sections still arrive
/// whole, sentinels and all, while optional detail pays for it.
///
/// This is the #1110 fix stated as the reader experiences it: the implementation
/// steps are ON the card.
#[tokio::test]
async fn required_sections_render_whole_when_the_budget_is_overspent() {
    let sections = live_fixture();
    let total: usize = LIVE_LENS.iter().sum();
    assert_eq!(total, 17_310, "the live fixture is the 17,310-char card");

    let html = render_plan_card_html(Some("Fix CI Ship Process"), None, Some(&sections), None)
        .await
        .expect("a plan with prose renders a card");

    // Last-line match, per the design: a distinctive substring from the body's
    // final characters, not a length.
    assert!(
        html.contains(CONTEXT_SENTINEL),
        "`## Context` must render whole — its last-line sentinel is missing"
    );
    assert!(
        html.contains(STEPS_SENTINEL),
        "`## Implementation steps` must render whole — its last-line sentinel is \
         missing, which is exactly the #1110 defect: the implementation plan did \
         not reach the reader"
    );
    // And the mid-body sentinels, which a cut would have destroyed.
    assert!(
        html.contains(CONTEXT_MID_SENTINEL),
        "`## Context`'s mid-body text is missing: the section was cut"
    );
    assert!(
        html.contains(STEPS_MID_SENTINEL),
        "`## Implementation steps`' mid-body text is missing: the section was cut, \
         so the reader is approving a plan whose steps they cannot see"
    );

    let widths = rendered_prose_widths(&html);
    assert_eq!(widths.len(), LIVE_LENS.len(), "one block per section");
    assert!(
        widths[0] > 3000,
        "Context rendered {} chars, expected its full ~3,171",
        widths[0]
    );
    assert!(
        widths[3] > 11_000,
        "Implementation steps rendered {} chars, expected its full ~11,369 \
         (pre-#1110: 0, the section was withheld entirely)",
        widths[3]
    );

    // The protection is paid for, not free: optional detail is what gets cut,
    // and it says so rather than silently shrinking.
    assert!(
        html.contains("truncated"),
        "an optional section must carry the omission marker — without it the \
         card claims to be the whole design"
    );
}

/// NEGATIVE CONTROL: with the protection off, the same fixture produces the
/// stub the positive test says cannot happen.
///
/// Without this, `required_sections_render_whole_when_the_budget_is_overspent`
/// would pass just as happily if nothing were ever truncated. Here the
/// Implementation-steps sentinel is GONE, which is what makes the positive's
/// sentinel match meaningful.
#[test]
fn negative_control_without_protection_implementation_steps_is_stubbed() {
    let sections = live_fixture();
    let plan: ClassicProsePlan = plan_classic_prose(&sections, false, None);

    let section_at = sections
        .iter()
        .position(|s| s.heading.as_deref() == Some("Implementation steps"))
        .expect("the fixture carries the section");
    let rendered_at = plan
        .render
        .iter()
        .position(|&i| i == section_at)
        .expect("unprotected, it is still rendered — just cut");

    let body = plan.bodies[rendered_at]
        .as_deref()
        .expect("an over-budget section must carry a cut body, not render verbatim");

    assert!(
        body.chars().count() < 600,
        "without protection the 11,369-char section collapses to a {} char stub",
        body.chars().count()
    );
    // The honest, precise statement of what the cut does: the tail survives,
    // the middle does not. Asserting the tail is GONE would be a lie about
    // `truncate_chars_tail_preserving`, and asserting only the tail were present
    // would be a test that passes on the broken behaviour too.
    assert!(
        body.contains(STEPS_SENTINEL),
        "the tail-preserving cut keeps the body's last line — that is why the \
         last-line sentinel alone cannot discriminate"
    );
    assert!(
        !body.contains(STEPS_MID_SENTINEL),
        "the mid-body sentinel must be absent under the unprotected arm — if it \
         survives here, the positive test's mid-body assertion proves nothing"
    );
    assert!(
        body.contains("truncated"),
        "even the stubbed section admits it was cut"
    );
}

/// The renderer's "never trim" set and the authoring validator's "must supply"
/// set are the same two headings, pinned against the scaffold that writes them.
///
/// Without this, renaming a template section would leave the renderer
/// protecting a heading nobody writes — the protection would silently stop
/// applying to the section it was built for.
#[test]
fn design_scaffold_writes_exactly_the_headings_the_renderer_protects() {
    let scaffold = crate::utils::plan_files::design_scaffold("A test plan");
    for required in REQUIRED_SECTION_HEADINGS {
        // The scaffold writes `## Implementation steps`, so the heading line is
        // `## ` + the required name with only its first letter capitalised.
        let heading_line = format!("## {required}");
        assert!(
            scaffold.to_lowercase().contains(&heading_line),
            "design_scaffold must write `{heading_line}` — the renderer protects \
             `{required}`, and a template that stops writing it makes that \
             protection unreachable. Scaffold was:\n{scaffold}"
        );
    }
    assert_eq!(
        REQUIRED_SECTION_HEADINGS.len(),
        2,
        "the protected set is the two decision-carrying sections; adding a third \
         needs a matching scaffold change and this assertion is where to argue it"
    );
}

/// Classification is by heading text, case-insensitively, because the scaffold
/// writes `## Implementation steps` while a hand-authored plan may write
/// `## Implementation Steps`.
#[test]
fn section_class_recognises_the_required_headings_in_any_case() {
    for heading in [
        "Context",
        "context",
        "CONTEXT",
        "  Context  ",
        "Implementation steps",
        "Implementation Steps",
        "IMPLEMENTATION STEPS",
        "  implementation steps  ",
    ] {
        assert_eq!(
            section_class(Some(heading)),
            SectionClass::Required,
            "`{heading}` carries the approval decision and must be protected"
        );
    }
}

/// Everything else is optional detail: trimmable, and named so on the card.
#[test]
fn section_class_treats_supporting_detail_as_optional() {
    for heading in [
        "Design diagram",
        "Tool-log review",
        "Verification and boundaries",
        "Risks",
        "Contexts",          // not a prefix match
        "Implementation",    // not a prefix match either
        "The Context of it", // containing the word is not being the section
    ] {
        assert_eq!(
            section_class(Some(heading)),
            SectionClass::Optional,
            "`{heading}` is supporting detail, not a required section"
        );
    }
    assert_eq!(
        section_class(None),
        SectionClass::Optional,
        "a heading-less section is the document preamble, not the `## Context` \
         the validator requires — the guarantee is about the NAMED sections"
    );
}

/// STEP 6: the last resort. When the required sections ALONE exceed the classic
/// wire ceiling, they are cut tail-preserving, the cut is recorded for the
/// caller to warn about, and the body carries its marker.
///
/// The pair: with no ceiling the same section renders whole; with the ceiling it
/// is cut and reported. Neither assertion is meaningful without the other.
#[test]
fn required_section_is_cut_and_reported_only_when_it_alone_exceeds_the_ceiling() {
    let ceiling = 3584; // CLASSIC_CARD_CEILING - CARD_CHROME_RESERVE
    let sections = vec![ProseSection {
        heading: Some("Implementation steps".to_string()),
        body: body_with_sentinels(
            "Implementation steps",
            6000,
            STEPS_MID_SENTINEL,
            STEPS_SENTINEL,
        ),
    }];

    // No ceiling: the 6,000-char required body renders whole, uncut, unreported.
    let unbounded = plan_classic_prose(&sections, true, None);
    assert!(
        unbounded.required_cuts.is_empty(),
        "no ceiling means nothing to cut, even at 6,000 chars"
    );
    assert_eq!(
        unbounded.bodies[0], None,
        "an uncut section renders verbatim — no body override"
    );

    // Ceiling in force: cut, recorded, marked.
    let bounded = plan_classic_prose(&sections, true, Some(ceiling));
    assert_eq!(
        bounded.required_cuts.len(),
        1,
        "the over-ceiling required section must be reported to the caller so it \
         can warn naming it"
    );
    let cut = &bounded.required_cuts[0];
    assert_eq!(
        cut.heading, "Implementation steps",
        "the warning names the section that lost text"
    );
    assert!(
        cut.dropped > 0,
        "the reported loss must be a real count, got {}",
        cut.dropped
    );

    let body = bounded.bodies[0]
        .as_deref()
        .expect("a cut section carries its replacement body");
    assert!(
        body.contains("(truncated"),
        "the cut body must carry the omission marker; without it the card reads \
         as the whole design"
    );
    assert!(
        body.chars().count() <= ceiling,
        "the cut body is {} chars, over the {ceiling}-char ceiling it was cut to",
        body.chars().count()
    );
}

/// STEP 4: the rich card is measured BEFORE it is sent, so an oversized card is
/// a decision (skip the rich send, ship a card that admits the trim) rather than
/// an API rejection discovered afterwards.
///
/// The boundary pair is exact: 32,768 fits, 32,769 is one over.
#[test]
fn rich_card_verdict_splits_exactly_at_the_documented_ceiling() {
    let at_ceiling = "a".repeat(RICH_CARD_CEILING);
    assert_eq!(
        at_ceiling.chars().count(),
        32_768,
        "ceiling is 32,768 chars"
    );
    assert_eq!(
        rich_card_verdict(&at_ceiling),
        RichCardVerdict::Fits,
        "a card exactly at the ceiling is within the documented limit"
    );

    let one_over = "a".repeat(RICH_CARD_CEILING + 1);
    assert_eq!(
        rich_card_verdict(&one_over),
        RichCardVerdict::TooLong { overage: 1 },
        "one char past the ceiling is too long, and the overage is reported so \
         the caller can name it in its WARN"
    );

    // A comfortably small card, so the `Fits` above is not a coincidence of one
    // size. Counted in CHARS, not bytes: the ceiling is documented in chars.
    let multibyte = "é".repeat(1000);
    assert_eq!(
        rich_card_verdict(&multibyte),
        RichCardVerdict::Fits,
        "1,000 multi-byte chars are 1,000 chars — measuring bytes would call this \
         over the ceiling"
    );
}

/// STEP 4, the visible half: when the rich send is skipped the classic card
/// carries the notice, and it is the LAST line so a reader who scrolled to the
/// bottom learns the design continues in the document.
///
/// The pair: the ordinary wire card must NOT carry it, or the notice would be
/// noise on every card and mean nothing when it matters.
#[tokio::test]
async fn the_trim_notice_is_the_last_line_of_the_degraded_card_and_absent_otherwise() {
    let sections = live_fixture();

    let degraded =
        render_plan_card_html_trim_notice(Some("Fix CI Ship Process"), None, Some(&sections), None)
            .await
            .expect("a plan with prose renders a card");
    assert!(
        degraded.trim_end().ends_with(CARD_TRIM_NOTICE),
        "the notice must be the card's last line, so it is the last thing read; \
         card ended with: {:?}",
        degraded.chars().rev().take(80).collect::<String>()
    );

    // The control must be a card that genuinely is NOT degraded. The live
    // fixture is a poor control here: its required sections alone overrun the
    // wire ceiling, so even the ordinary wire arm cuts them and honestly says
    // so. A short plan is the case where nothing was lost and the notice would
    // be a lie.
    let small = vec![
        ProseSection {
            heading: Some("Context".to_string()),
            body: body_with_sentinels("Context", 400, CONTEXT_MID_SENTINEL, CONTEXT_SENTINEL),
        },
        ProseSection {
            heading: Some("Implementation steps".to_string()),
            body: body_with_sentinels(
                "Implementation steps",
                500,
                STEPS_MID_SENTINEL,
                STEPS_SENTINEL,
            ),
        },
    ];
    let ordinary = render_plan_card_html_wire(Some("Small plan"), None, Some(&small), None)
        .await
        .expect("a plan with prose renders a card");
    assert!(
        !ordinary.contains(CARD_TRIM_NOTICE),
        "a card that lost nothing must not carry the notice — otherwise the \
         notice stops meaning anything"
    );
    assert!(
        ordinary.contains(CONTEXT_SENTINEL) && ordinary.contains(STEPS_SENTINEL),
        "the control card renders both required sections whole, which is why it \
         is not degraded"
    );
}

/// The wire arm stays inside Telegram's 4,096-char `sendMessage` cap on the
/// 17,310-char live fixture. This is the limit the classic ceiling exists for:
/// a card that overruns it is rejected outright, leaving the reader with
/// nothing at all.
#[tokio::test]
async fn wire_card_stays_inside_the_telegram_message_cap() {
    let sections = live_fixture();
    let html = render_plan_card_html_wire(Some("Fix CI Ship Process"), None, Some(&sections), None)
        .await
        .expect("a plan with prose renders a card");

    assert!(
        html.chars().count() <= 4096,
        "the wire card is {} chars, over Telegram's 4,096-char sendMessage cap",
        html.chars().count()
    );
    assert!(
        html.chars().count() > 1000,
        "the wire card is only {} chars — the bound above would pass vacuously",
        html.chars().count()
    );
}

/// `CardOptions::WIRE` is `FIDELITY` plus a ceiling: the two arms differ in
/// exactly one field, so a change to the policy cannot silently miss the wire.
#[test]
// The assertions deliberately pin the const presets' shapes — clippy's
// tautology complaint is the test doing its job: a drifted field must fail
// HERE, before the renderer does.
#[allow(clippy::assertions_on_constants)]
fn wire_options_are_fidelity_plus_a_ceiling() {
    assert!(CardOptions::FIDELITY.protect_required);
    assert_eq!(CardOptions::FIDELITY.required_ceiling, None);
    assert!(!CardOptions::FIDELITY.trim_notice);

    assert!(CardOptions::WIRE.protect_required, "the wire protects too");
    assert_eq!(
        CardOptions::WIRE.required_ceiling,
        Some(4096 - 512),
        "the wire ceiling leaves 512 chars of chrome headroom inside the cap"
    );
    assert!(
        !CardOptions::WIRE.trim_notice,
        "the notice belongs to the DEGRADED arm only, not to every wire card"
    );
}

/// STEP 7 — the regression floor. A plan whose prose already fits must render
/// byte-identically to the pre-#1110 renderer.
///
/// The literal is captured from the serializer's contract rather than from the
/// renderer's own output, so this is a real assertion and not a tautology: the
/// classic arm joins its blocks with a single newline, the title is its own
/// line, and each section is `<blockquote expandable><b>{heading}</b>` + a
/// newline + the body + `</blockquote>`. If the protected-set change re-sliced
/// or re-ordered an already-fitting card, this comparison fails.
#[tokio::test]
async fn fitting_plan_renders_byte_identically_to_the_captured_literal() {
    const HEADINGS: [&str; 5] = ["Alpha", "Bravo", "Charlie", "Delta", "Echo"];
    const BODY_LEN: usize = 240; // 5 × 240 = 1,200 chars, well inside 2,400

    let sections: Vec<ProseSection> = HEADINGS
        .iter()
        .map(|h| ProseSection {
            heading: Some((*h).to_string()),
            body: "x".repeat(BODY_LEN),
        })
        .collect();
    assert_eq!(
        sections
            .iter()
            .map(|s| s.body.chars().count())
            .sum::<usize>(),
        1_200,
        "the fixture is the 1,200-char plan the design specifies"
    );

    let html = render_plan_card_html(Some("T"), None, Some(&sections), None)
        .await
        .expect("a plan with prose renders a card");

    let mut expected = String::from("📋 <b>T</b>");
    for h in HEADINGS {
        expected.push('\n');
        expected.push_str("<blockquote expandable><b>");
        expected.push_str(h);
        expected.push_str("</b>\n");
        expected.push_str(&"x".repeat(BODY_LEN));
        expected.push_str("</blockquote>");
    }

    assert_eq!(
        html, expected,
        "an already-fitting plan must render exactly as before: no re-slice, no \
         marker, no reordering"
    );
    assert!(
        !html.contains("truncated"),
        "nothing was cut, so nothing may be marked"
    );
}
