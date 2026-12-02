//! Regression (#941): the plan card's checklist must render one row per line
//! on BOTH targets, and every section of a card must break lines the same way.
//!
//! The two targets speak different HTML dialects. Classic `sendMessage` uses
//! Telegram's limited `ParseMode::Html`, where a bare `\n` IS the line break.
//! `sendRichMessage` renders real HTML, where a `\n` is ordinary whitespace and
//! collapses — so a bare newline there silently joins lines together.
//!
//! The bug: prose was converted to `<p>` for the rich target while the title,
//! checklist rows and goal separator were left on bare `\n`. Half the card had
//! been converted, so the checklist arrived as one run-on paragraph. These
//! tests pin the property that made that possible — sections choosing their own
//! convention — rather than only the one symptom.

use crate::channels::telegram::flow_chrome::{GoalSection, ProseSection};
use crate::channels::telegram::plan_card::{render_plan_card_html, render_plan_card_rich_html};

const TITLE: &str = "Merge PR #123 (schema heal) + fix on top + tests";

fn rows() -> Vec<String> {
    vec![
        "☑ First task".to_string(),
        "☑ Second task".to_string(),
        "☐ Third task".to_string(),
    ]
}

/// A block-level break in the rich dialect: anything that ends one line and
/// starts the next when the HTML is actually rendered. A bare `\n` is not one.
fn rich_has_block_break_between(html: &str, first: &str, second: &str) -> bool {
    let Some(a) = html.find(first) else {
        return false;
    };
    let Some(b) = html.find(second) else {
        return false;
    };
    if b <= a {
        return false;
    }
    let between = &html[a + first.len()..b];
    between.contains("</p>") || between.contains("<br") || between.contains("</details>")
}

#[tokio::test]
async fn rich_checklist_rows_are_separated_by_block_level_markup() {
    let html = render_plan_card_rich_html(Some(TITLE), Some(&rows()), None, None)
        .await
        .expect("a card with a title and checklist must render");

    // The exact failure from the report: consecutive rows joined by nothing a
    // rendering engine treats as a break.
    assert!(
        rich_has_block_break_between(&html, "First task", "Second task"),
        "checklist rows must be separated by block-level markup in the rich \
         dialect, otherwise they collapse into one line. Got:\n{html}"
    );
    assert!(
        rich_has_block_break_between(&html, "Second task", "Third task"),
        "every consecutive pair must break, not just the first. Got:\n{html}"
    );
    assert!(
        rich_has_block_break_between(&html, "</b>", "First task"),
        "the title must break before the first checklist row. Got:\n{html}"
    );
}

#[tokio::test]
async fn rich_card_never_relies_on_a_bare_newline_to_break_a_line() {
    // The property, not the symptom: in the rich dialect a `\n` between two
    // pieces of visible text does nothing. `\n` inside a tag's body (as in the
    // goal's `<details>`) is cosmetic source formatting, so this checks the
    // seams between sections, which is where a break has to be real.
    let prose = vec![ProseSection {
        heading: Some("Context".to_string()),
        body: "Some prose paragraph.".to_string(),
    }];
    let goal = GoalSection {
        text: "Ship it".to_string(),
        completed: false,
        turns_used: 1,
        max_turns: Some(20),
        state: Some("active".to_string()),
    };
    let html = render_plan_card_rich_html(Some(TITLE), Some(&rows()), Some(&prose), Some(&goal))
        .await
        .expect("full card must render");

    assert!(
        rich_has_block_break_between(&html, "</b>", "Some prose paragraph"),
        "title → prose seam must be a real break. Got:\n{html}"
    );
    assert!(
        rich_has_block_break_between(&html, "Some prose paragraph.", "First task"),
        "prose → checklist seam must be a real break. Got:\n{html}"
    );
    assert!(
        rich_has_block_break_between(&html, "Third task", "🎯"),
        "checklist → goal seam must be a real break. Got:\n{html}"
    );
}

#[tokio::test]
async fn rich_card_does_not_wrap_block_level_elements_in_a_paragraph() {
    // `<p>` cannot contain `<details>`; wrapping one in the other produces
    // markup the renderer will re-balance, moving content out of the card.
    let prose = vec![ProseSection {
        heading: Some("Context".to_string()),
        body: "Some prose.".to_string(),
    }];
    let html = render_plan_card_rich_html(Some(TITLE), None, Some(&prose), None)
        .await
        .expect("card with prose must render");

    assert!(
        !html.contains("<p><details"),
        "a collapsible must not be wrapped in a paragraph. Got:\n{html}"
    );
    assert!(
        !html.contains("<p><blockquote"),
        "a blockquote must not be wrapped in a paragraph. Got:\n{html}"
    );
}

#[tokio::test]
async fn classic_card_still_breaks_lines_with_newlines() {
    // The classic dialect has no `<p>`; a newline is the break. Unifying the
    // serializer must not leak the rich convention into this target.
    let html = render_plan_card_html(Some(TITLE), Some(&rows()), None, None)
        .await
        .expect("a card with a title and checklist must render");

    assert!(
        html.contains("☑ First task\n☑ Second task\n☐ Third task"),
        "classic rows must stay newline-separated. Got:\n{html}"
    );
    assert!(
        !html.contains("<p>"),
        "classic ParseMode::Html has no <p> tag — emitting one shows it as \
         literal text or gets the message rejected. Got:\n{html}"
    );
}

#[tokio::test]
async fn classic_card_keeps_the_blank_line_before_the_goal() {
    // Spacing the goal away from the body is a deliberate part of the classic
    // layout; the block model must preserve it exactly.
    let goal = GoalSection {
        text: "Ship it".to_string(),
        completed: false,
        turns_used: 1,
        max_turns: Some(20),
        state: Some("active".to_string()),
    };
    let html = render_plan_card_html(Some(TITLE), Some(&rows()), None, Some(&goal))
        .await
        .expect("card with a goal must render");

    assert!(
        html.contains("☐ Third task\n\n<blockquote"),
        "a blank line must separate the checklist from the goal. Got:\n{html}"
    );
}

#[tokio::test]
async fn classic_card_has_no_gap_before_the_goal_when_there_is_no_body() {
    // With neither checklist nor prose the gap is not added, so a title-only
    // card does not carry a stray blank line.
    let goal = GoalSection {
        text: "Ship it".to_string(),
        completed: false,
        turns_used: 1,
        max_turns: Some(20),
        state: Some("active".to_string()),
    };
    let html = render_plan_card_html(Some(TITLE), None, None, Some(&goal))
        .await
        .expect("title + goal must render");

    assert!(
        !html.contains("\n\n"),
        "no body means no gap before the goal. Got:\n{html}"
    );
}

#[tokio::test]
async fn an_empty_card_still_renders_nothing() {
    // The caller removes the card on `None`; the block model must not turn an
    // empty card into an empty-but-present one.
    assert!(
        render_plan_card_rich_html(None, None, None, None)
            .await
            .is_none()
    );
    assert!(
        render_plan_card_html(None, None, None, None)
            .await
            .is_none()
    );
    assert!(
        render_plan_card_rich_html(Some("   "), None, None, None)
            .await
            .is_none(),
        "a whitespace-only title is not content"
    );
}

// ---------------------------------------------------------------------------
// #1142: soft-break parity between the two HTML dialects, and the plan card's
// rich arms routing through the mermaid-aware converter. All inputs here are
// fence-free or non-mermaid so `should_render_mermaid` stays false and no test
// touches the network. A live mermaid fence through the card would call
// mermaid.ink under the embedded config defaults, so the figure/failure
// shapes stay pinned in telegram_mermaid_test.rs instead.
// ---------------------------------------------------------------------------

use crate::channels::telegram::rich::{markdown_to_html, markdown_to_html_p};

#[test]
fn soft_breaks_become_br_in_the_rich_paragraph_dialect() {
    let html = markdown_to_html_p("first line\nsecond line");
    assert_eq!(
        html, "<p>first line<br>second line</p>",
        "the rich sendRichMessage dialect collapses bare newlines to spaces; a \
         soft break must be an explicit <br> or the paragraph renders as one line"
    );
}

#[test]
fn soft_breaks_stay_literal_newlines_in_the_classic_dialect() {
    let html = markdown_to_html("first line\nsecond line");
    assert_eq!(
        html, "first line\nsecond line",
        "classic ParseMode::Html renders a literal newline as the break; leaking \
         <br> there shows as literal text"
    );
}

#[test]
fn a_soft_break_inside_styling_still_breaks_in_rich() {
    let html = markdown_to_html_p("**bold one\nbold two**");
    assert_eq!(
        html, "<p><b>bold one<br>bold two</b></p>",
        "a soft break inside a styled span must break too, not only in bare text"
    );
}

#[tokio::test]
async fn rich_card_prose_soft_breaks_render_as_br() {
    // End-to-end through the card: the exact squash from the #1142 report.
    let prose = vec![ProseSection {
        heading: Some("Context".to_string()),
        body: "Problem: two pipelines.\nFix: one converter.".to_string(),
    }];
    let html = render_plan_card_rich_html(Some(TITLE), None, Some(&prose), None)
        .await
        .expect("card with prose must render");
    assert!(
        html.contains("two pipelines.<br>Fix:"),
        "a soft break in card prose must render as <br> in the rich dialect. Got:\n{html}"
    );
}

#[tokio::test]
async fn rich_card_prose_routes_code_fences_through_the_gated_converter() {
    // A non-mermaid fence through the card's rich arm: the gate is off (no
    // mermaid fence), so this must stay a plain code block — proving the arm
    // calls the mermaid-aware pair without any network activity.
    let prose = vec![ProseSection {
        heading: Some("Context".to_string()),
        body: "```rust\nfn main() {}\n```".to_string(),
    }];
    let html = render_plan_card_rich_html(Some(TITLE), None, Some(&prose), None)
        .await
        .expect("card with prose must render");
    assert!(
        html.contains("<pre><code"),
        "a non-mermaid fence in card prose must render as a code block. Got:\n{html}"
    );
    assert!(
        !html.contains("<figure"),
        "no mermaid fence means no figure resolution must happen. Got:\n{html}"
    );
}

// ---------------------------------------------------------------------------
// #134 family: the rich card rides the MARKDOWN+media dialect. The body is
// raw markdown (details/summary inline — markdown mode parses them natively,
// live Bot API probes J/K + P1/P2, 2026-09-10), mermaid fences resolve
// through `resolve_markdown_media_reporting` into a media array instead of HTML
// conversion. Fence-free inputs only here — network-fencing shapes stay
// pinned in telegram_mermaid_test.rs.
// ---------------------------------------------------------------------------

use crate::channels::telegram::plan_card::render_plan_card_markdown;

#[tokio::test]
async fn markdown_card_checklist_rows_stay_on_their_own_lines() {
    let md = render_plan_card_markdown(Some(TITLE), Some(&rows()), None, None)
        .await
        .expect("a card with a title and checklist must render");

    assert!(
        md.contains("<p>☑ First task</p>\n<p>☑ Second task</p>\n<p>☐ Third task</p>"),
        "markdown rows must be wrapped in <p>...</p> blocks so Telegram's rich \
         message client preserves each checklist row on its own line. Got:\n{md}"
    );
    assert!(
        md.starts_with("<p>📋 <b>"),
        "the title must lead the card, bold-marked and wrapped in <p>. Got:\n{md}"
    );
}

#[tokio::test]
async fn markdown_card_prose_uses_inline_details_and_keeps_body_raw() {
    let prose = vec![ProseSection {
        heading: Some("Context".to_string()),
        body: "Plain **markdown** body.".to_string(),
    }];
    let md = render_plan_card_markdown(Some(TITLE), None, Some(&prose), None)
        .await
        .expect("card with prose must render");

    assert!(
        md.contains(
            "<details><summary><b>Context</b></summary>\n\nPlain **markdown** body.\n\n</details>"
        ),
        "prose must sit inside inline details as RAW markdown, separated from the \
         summary by a blank line so the markdown block resumes instead of being \
         swallowed as HTML text (the #941 oneliner regression). Got:\n{md}"
    );
    assert!(
        md.starts_with("<p>📋 <b>"),
        "title is wrapped in <p> while prose details are unmolested. Got:\n{md}"
    );
}

#[tokio::test]
async fn markdown_card_prose_keeps_the_mermaid_fence_for_the_media_pass() {
    // Regression guard (acb8e205): `markdown_to_html_mermaid_p` CONSUMED the
    // fence, so the caller's `resolve_markdown_media_reporting` found nothing to
    // turn into an image and the card shipped an EMPTY media array — the owner's
    // "the mermaid didn't render". The fence must survive this function.
    let prose = vec![ProseSection {
        heading: Some("Diagram".to_string()),
        body: "```mermaid\nflowchart TD\n    A --> B\n```".to_string(),
    }];
    let md = render_plan_card_markdown(Some(TITLE), None, Some(&prose), None)
        .await
        .expect("card with a mermaid fence must render");

    assert!(
        md.contains("```mermaid"),
        "the mermaid fence must ride through to the media pass untouched. Got:\n{md}"
    );
    assert!(
        !md.contains("mermaid.ink") && !md.contains("<figure"),
        "no HTML image note or figure may be emitted here — the media array \
         carries the picture. Got:\n{md}"
    );
}

#[tokio::test]
async fn markdown_card_prose_lists_stay_markdown() {
    // acb8e205 pre-converted the body to HTML, and `render_list` emits a
    // literal `•`/`1.` glyph inside a `<p>` — a paragraph starting with a dot,
    // not a list (the owner's "the lists don't render as lists"). Raw
    // markdown keeps the list markers the dialect parses.
    let prose = vec![ProseSection {
        heading: Some("Context".to_string()),
        body: "- **Problem:** one\n- **Target state:** two\n\n1. first step".to_string(),
    }];
    let md = render_plan_card_markdown(Some(TITLE), None, Some(&prose), None)
        .await
        .expect("card with prose must render");

    assert!(
        md.contains("- **Problem:** one"),
        "bullets must stay markdown list items. Got:\n{md}"
    );
    assert!(
        md.contains("1. first step"),
        "ordered items must stay markdown list items. Got:\n{md}"
    );
    assert!(
        !md.contains("•") && !md.contains("<p>1."),
        "no literal bullet glyph may be emitted into the markdown dialect. Got:\n{md}"
    );
}

#[tokio::test]
async fn markdown_card_goal_sits_inside_details_after_a_gap() {
    let goal = GoalSection {
        text: "Ship it".to_string(),
        completed: false,
        turns_used: 1,
        max_turns: Some(20),
        state: Some("active".to_string()),
    };
    let md = render_plan_card_markdown(Some(TITLE), Some(&rows()), None, Some(&goal))
        .await
        .expect("card with a goal must render");

    assert!(
        md.contains(
            "<p>☐ Third task</p>\n\n<details><summary><b>🎯</b> (1/20 turns)</summary><p>Ship it</p></details>"
        ),
        "the goal must follow a blank-line gap and render inside details. \
         Got:\n{md}"
    );
}

#[tokio::test]
async fn markdown_card_empty_inputs_render_nothing() {
    assert!(
        render_plan_card_markdown(None, None, None, None)
            .await
            .is_none()
    );
    assert!(
        render_plan_card_markdown(Some("   "), None, None, None)
            .await
            .is_none(),
        "a whitespace-only title is not content"
    );
}

#[tokio::test]
async fn markdown_card_neutralises_prose_media_tags() {
    // A LONE `<img>` in model-authored prose 400'd EVERY rich plan card
    // (RICH_MESSAGE_PHOTO_INVALID, len=19765 in the daemon log) and slid the
    // card into the classic-HTML fallback. Prose is text — the tag must ship
    // inert while staying readable. The `#134` this once cited is the
    // compaction-bypass defect and never described this incident.
    let prose = vec![ProseSection {
        heading: Some("What could break".to_string()),
        body: "Classic path untouched (no <img> in classic sendMessage HTML).".to_string(),
    }];
    let md = render_plan_card_markdown(Some(TITLE), None, Some(&prose), None)
        .await
        .expect("card with prose must render");

    assert!(
        !md.contains("<img"),
        "a live <img> tag must never reach the rich body. Got:\n{md}"
    );
    assert!(
        md.contains("&lt;img&gt;") || md.contains("&lt;img>") || md.contains("&amp;lt;img&gt;"),
        "the tag must stay readable as text. Got:\n{md}"
    );
}

#[tokio::test]
async fn markdown_card_keeps_media_tag_inside_a_code_span() {
    // #809: inside a BALANCED inline code span the tag is literal DATA, not
    // markup — the rich markdown parser does not decode entities in a code
    // span (which is exactly why the blanket escape shipped a visible `&lt;`
    // to the reader), and the classic-HTML plane escapes code content before
    // wrapping it in `<code>`. Escaping the span therefore buys no safety and
    // costs the reader the text they quoted.
    let prose = vec![ProseSection {
        heading: Some("What could break".to_string()),
        body: "Classic path untouched (no `<img>` in classic sendMessage HTML).".to_string(),
    }];
    let md = render_plan_card_markdown(Some(TITLE), None, Some(&prose), None)
        .await
        .expect("card with prose must render");

    assert!(
        md.contains("`<img>`"),
        "a tag inside a balanced code span must survive verbatim. Got:\n{md}"
    );
    assert!(
        !md.contains("&lt;img"),
        "the span must not ship an escape the reader would see. Got:\n{md}"
    );
}

#[tokio::test]
async fn markdown_card_keeps_ordinary_prose_html() {
    // The guard is scoped to media tags: prose markup that Telegram renders
    // (bold, iframes, comparison operators) must pass through untouched.
    let prose = vec![ProseSection {
        heading: Some("Context".to_string()),
        body: "<b>bold</b> and a < b".to_string(),
    }];
    let md = render_plan_card_markdown(Some(TITLE), None, Some(&prose), None)
        .await
        .expect("card with prose must render");

    assert!(
        md.contains("<b>bold</b> and a &lt; b") || md.contains("<b>bold</b> and a < b"),
        "non-media prose HTML must survive. Got:\n{md}"
    );
}

#[tokio::test]
async fn markdown_card_headingless_preamble_is_delimited_from_the_title_block() {
    // Regression (#602). A design document's PREAMBLE — the prose before its
    // first `##` — arrives as a heading-less ProseSection and ships RAW
    // markdown. The title serialises to `<p>…</p>`, and a CommonMark HTML
    // block runs until a BLANK line, so a preamble placed directly against it
    // was swallowed as HTML text: `**Issue:**` and its links rendered
    // literally instead of being parsed. The blank line is the fix.
    let prose = vec![ProseSection {
        heading: None,
        body: "**Issue:** https://example.invalid/1".to_string(),
    }];
    let md = render_plan_card_markdown(Some(TITLE), None, Some(&prose), None)
        .await
        .expect("card with a heading-less preamble must render");

    assert!(
        md.contains("</p>\n\n**Issue:**"),
        "the preamble must be separated from the title's `<p>` block by a \
         BLANK line, or the HTML block swallows it and its markdown renders \
         literally (#602). Got:\n{md}"
    );
    assert!(
        md.contains("**Issue:** https://example.invalid/1"),
        "the preamble must ship RAW markdown for the rich dialect to parse — \
         not pre-converted, not escaped. Got:\n{md}"
    );
}

#[tokio::test]
async fn markdown_card_preamble_does_not_swallow_the_following_section() {
    // The preamble sits BETWEEN the title's `<p>` and the first `<details>` —
    // exactly the shape of the owner's card (#602). Both boundaries need the
    // delimiter: the HTML block opened by `<p>` would otherwise run through
    // the preamble and consume the `<details>` opener with it.
    let prose = vec![
        ProseSection {
            heading: None,
            body: "**Issue:** https://example.invalid/1".to_string(),
        },
        ProseSection {
            heading: Some("Context".to_string()),
            body: "- one\n- two".to_string(),
        },
    ];
    let md = render_plan_card_markdown(Some(TITLE), None, Some(&prose), None)
        .await
        .expect("card with preamble + section must render");

    assert!(
        md.contains("</p>\n\n**Issue:**"),
        "preamble must be delimited from the title's HTML block. Got:\n{md}"
    );
    assert!(
        md.contains("https://example.invalid/1\n\n<details>"),
        "preamble must be delimited from the following `<details>`, or the \
         title's HTML block consumes the details opener too. Got:\n{md}"
    );
}
