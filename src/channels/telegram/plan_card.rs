//! Persistent per-session plan card (#580): a single Telegram message that
//! shows the plan title + checklist and the Approve/Discard keyboard, edited in
//! place across the creation/execution/completion turns instead of re-rendered
//! inside each per-turn flow block. Tracked cross-turn on [`TelegramState`], so
//! there is exactly one card at a time rather than one checklist per turn.

use super::TelegramState;
use super::flow_chrome::{
    GoalSection, PlanKb, ProseSection, load_goal_section, load_plan_prose, load_plan_sections,
};
use super::handler::escape_html;
use super::send::message_in_thread;
use crate::brain::agent::AgentService;
use crate::config::Config;
use crate::utils::truncate_chars;
use std::sync::Arc;
use teloxide::prelude::*;
use teloxide::types::{MessageId, ParseMode, ThreadId};
use uuid::Uuid;

/// Total character budget for prose bodies on the classic card. The card
/// carries the title, checklist rows, and keyboard inside Telegram's 4096-char
/// message cap; sections past the budget are dropped (full prose via
/// /show-plan). The rich path (`sendRichMessage`, 32K chars) needs no budget.
pub(crate) const CARD_PROSE_BUDGET: usize = 2400;

/// Maximum prose sections rendered on the classic card (#983).
///
/// 2400 / 200 — 200 chars is the minimum body worth showing. This is a
/// readability bound, not an arithmetic consequence of the marker floor:
/// `truncate_markup_tail_preserving` reserves 40 chars for its marker and
/// silently degrades to a marker-less head-only cut below 80
/// (`src/utils/string.rs:57-64`), which at 2400 chars would only bite past
/// 29 sections. Without a bound at all, a 40-section document yields 40
/// sixty-char stubs — the silent cut this fix removes, returning by another
/// door. The rich path renders everything (32K cap) and is not bounded.
pub(crate) const MAX_CARD_SECTIONS: usize = 12;

/// The design document's two decision-carrying sections, lower-cased, matched
/// against the already-`##`-stripped heading from `split_plan_prose` (#1110).
///
/// One list, deliberately: the authoring validator
/// (`plan_files::template_section_warnings`) requires these same two headings
/// and refuses a plan without them, so the renderer's "never trim" set and the
/// writer's "must supply" set are the same set by construction. A test pins the
/// pair against `design_scaffold`, so a template rename cannot leave the
/// renderer protecting a heading nobody writes.
pub(crate) const REQUIRED_SECTION_HEADINGS: [&str; 2] = ["context", "implementation steps"];

/// What the card owes a section (#1110).
///
/// `Required` sections carry the approval decision: they render in full on
/// every arm, are exempt from `CARD_PROSE_BUDGET` and from
/// `MAX_CARD_SECTIONS`, and are never dropped or cut by allocation. `Optional`
/// sections are supporting detail — they may be trimmed, with the omission
/// announced.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SectionClass {
    Required,
    Optional,
}

/// Classify a section by its heading. Case-insensitive, because the scaffold
/// writes `## Implementation steps` while a hand-authored plan may write
/// `## Implementation Steps`. A heading-less section is the document preamble:
/// real prose, but not the `## Context` the validator requires, so it stays
/// `Optional` — the guarantee is about the NAMED sections.
pub(crate) fn section_class(heading: Option<&str>) -> SectionClass {
    let Some(heading) = heading else {
        return SectionClass::Optional;
    };
    let normalized = heading.trim().to_lowercase();
    if REQUIRED_SECTION_HEADINGS
        .iter()
        .any(|required| *required == normalized)
    {
        SectionClass::Required
    } else {
        SectionClass::Optional
    }
}

/// Documented `sendRichMessage` ceiling, in characters (was a comment-only
/// number before #1110). A card that outgrows it used to be discovered as an
/// API rejection, which fell through to the 4,096-char classic arm and lost
/// prose silently; measuring against it first makes the degradation a decision.
pub(crate) const RICH_CARD_CEILING: usize = 32_768;

/// Telegram's `sendMessage` cap, measured in-tree (`picker_limits.rs` records
/// `editMessageText` answering `MESSAGE_TOO_LONG` at 4,096). The classic card's
/// last-resort ceiling: when the required sections alone cannot fit it, they
/// are cut with `truncate_markup_tail_preserving` and the cut is WARNED (#1110).
pub(crate) const CLASSIC_CARD_CEILING: usize = 4_096;

/// The line a degraded card carries, so the reader knows the card is not the
/// whole design (#1110). Appended last, on whichever arm actually ships — the
/// classic fallback, and (#649) the bounded rich card that trimmed optional
/// sections to fit `RICH_CARD_CEILING`.
pub(crate) const CARD_TRIM_NOTICE: &str =
    "⚠️ card trimmed to fit Telegram — full design in the plan document";

/// Split `budget` across sections by fair share, so no single section can
/// starve the rest (#983).
///
/// Water-filling: each round offers every still-unfilled section
/// `remaining / still_unfilled`. A section whose body fits inside that offer
/// takes its whole length and returns the surplus to the pool, so the next
/// round can offer the rest more. When nothing fits under the fair share, the
/// remainder splits evenly and the odd chars go to the earliest sections.
///
/// `protected` indices (the required sections, #1110) are served FIRST and at
/// their full length; the remainder is water-filled across the rest exactly as
/// before. Returns `(alloc, shortfall)`, where `shortfall` is the number of
/// characters the protected sections could not be given — non-zero only when
/// they alone exceed `budget`, in which case they are still returned at full
/// length (never cut here) and the caller decides how to degrade.
///
/// With `protected = &[]` the result is byte-identical to the pre-#1110
/// allocator: the protected pass consumes nothing and the loop sees the same
/// pool it always did.
///
/// Pure arithmetic — no IO, no async — so the allocation is unit-testable on
/// its own, independent of rendering.
fn allocate_prose_budget(
    lens: &[usize],
    budget: usize,
    protected: &[usize],
) -> (Vec<usize>, usize) {
    let mut alloc = vec![0usize; lens.len()];

    // Protected sections first, at FULL length, and outside the water-fill:
    // the whole point is that no fair share can starve them (#1110).
    let mut is_protected = vec![false; lens.len()];
    let mut protected_total = 0usize;
    for &i in protected {
        // A repeated index must not be counted twice, and an out-of-range one
        // is caller error rather than a panic: ignore it.
        if is_protected.get(i).copied().unwrap_or(true) {
            continue;
        }
        is_protected[i] = true;
        alloc[i] = lens[i];
        protected_total += lens[i];
    }

    // Protected alone overran the pool. Report the overage and hand their full
    // lengths back: the caller escalates (announces the trim) rather than
    // cutting here, because a required section is never cut by arithmetic.
    if protected_total > budget {
        return (alloc, protected_total - budget);
    }

    let mut remaining = budget - protected_total;
    let mut open: Vec<usize> = (0..lens.len()).filter(|&i| !is_protected[i]).collect();

    while !open.is_empty() && remaining > 0 {
        let share = remaining / open.len();
        let mut fits: Vec<usize> = Vec::new();
        let mut still_open: Vec<usize> = Vec::new();
        for &i in &open {
            if lens[i] <= share {
                fits.push(i);
            } else {
                still_open.push(i);
            }
        }
        if fits.is_empty() {
            // Nothing fits under the fair share: hand out the remainder
            // evenly, the odd chars going to the earliest sections.
            let odd = remaining % open.len();
            for (k, &i) in open.iter().enumerate() {
                alloc[i] = share + usize::from(k < odd);
            }
            return (alloc, 0);
        }
        for &i in &fits {
            alloc[i] = lens[i];
            remaining -= lens[i];
        }
        open = still_open;
    }
    (alloc, 0)
}

/// Goal text budget (chars) on the classic card. The goal renders as a
/// collapsed expandable (ADR 0005 Decision 12), so the cap only trims the
/// expanded body, never the visible chrome.
const GOAL_TEXT_CAP: usize = 600;

/// Collapsible wrapper style for prose sections and goals.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum CollapsibleStyle {
    /// Classic `sendMessage` (4096 chars): `<blockquote expandable>`,
    /// prose truncated to `CARD_PROSE_BUDGET`.
    BlockquoteExpandable,
    /// Rich `sendRichMessage` (32K chars): `<details><summary>`, no truncation.
    /// Production callers migrated to the markdown+media dialect; the test-only
    /// `render_plan_card_rich_html` is the remaining constructor.
    #[cfg_attr(not(test), expect(dead_code))]
    DetailsSummary,
}

/// One section of the card, before it is committed to a target's HTML dialect.
///
/// Sections describe WHAT they are; the serializer decides how they are
/// separated. Letting each section pick its own line break is what collapsed
/// the checklist into a single line (#941): prose was converted to `<p>` for
/// the rich target and the title, checklist rows and goal separator were left
/// on bare `\n`, which the rich renderer treats as ordinary whitespace.
enum CardBlock {
    /// Inline content that must occupy its own line (the title, a checklist
    /// row). The serializer supplies whatever the target needs to break here.
    Line(String),
    /// Already block-level markup (`<details>`, `<blockquote>`, `<p>`-wrapped
    /// prose) that must not be wrapped again — `<p>` cannot contain `<details>`.
    Block(String),
    /// Raw markdown that must be delimited from adjacent HTML-block content by
    /// a BLANK LINE. A CommonMark HTML block (the title's `<p>`, a `<details>`)
    /// runs until a blank line, so raw markdown placed directly against one is
    /// swallowed as literal text and its markup never parses (#602). The classic
    /// serializer never receives one — its heading-less arm converts to HTML.
    Raw(String),
    /// A blank line before the goal on the classic card. The rich serializer
    /// ignores it: block-level elements already space themselves.
    ClassicGap,
}

/// Commit the card's sections to one target's HTML dialect.
///
/// This is the ONLY place a line-break convention is chosen. Adding a section
/// cannot get it wrong, because sections no longer decide.
fn serialize_card(style: CollapsibleStyle, blocks: &[CardBlock]) -> String {
    let mut out = String::new();
    match style {
        // Classic `ParseMode::Html` is Telegram's limited dialect: a bare
        // newline IS the line break and there is no `<p>`. One newline between
        // blocks; `ClassicGap` contributes the second.
        CollapsibleStyle::BlockquoteExpandable => {
            for b in blocks {
                match b {
                    CardBlock::Line(s) | CardBlock::Block(s) | CardBlock::Raw(s) => {
                        if !out.is_empty() {
                            out.push('\n');
                        }
                        out.push_str(s);
                    }
                    CardBlock::ClassicGap => {
                        if !out.is_empty() {
                            out.push('\n');
                        }
                    }
                }
            }
        }
        // `sendRichMessage` renders real HTML, where a newline is whitespace
        // and collapses. Every standalone line needs its own block-level
        // wrapper; the tags provide the spacing, so blocks join with nothing.
        CollapsibleStyle::DetailsSummary => {
            for b in blocks {
                match b {
                    CardBlock::Line(s) => {
                        out.push_str("<p>");
                        out.push_str(s);
                        out.push_str("</p>");
                    }
                    CardBlock::Block(s) => out.push_str(s),
                    // Never produced on this path (the rich-HTML card's
                    // heading-less arm converts to HTML), but the match must
                    // stay exhaustive. Treated as a block.
                    CardBlock::Raw(s) => out.push_str(s),
                    CardBlock::ClassicGap => {}
                }
            }
        }
    }
    out
}

/// Chrome reserve inside `CLASSIC_CARD_CEILING`: the title line, the keyboard,
/// the omission announcement and the trim notice all ride the same 4,096-char
/// message as the prose. Reserving for them keeps the last-resort cut from
/// producing a card that is still too long for the wire (#1110 step 6).
pub(crate) const CARD_CHROME_RESERVE: usize = 512;

/// A section a ceiling forced us to cut.
///
/// Carried out of [`plan_classic_prose`] so the renderer can WARN naming the
/// section and the exact character count lost (#1110 step 6). A cut required
/// section with a loud warning beats a silent one, and the warning is the only
/// way this case becomes measurable rather than folklore.
///
/// The same shape carries the bounded rich arm's OPTIONAL cuts
/// ([`BoundedRichPlan::cuts`], #649): there the section is supporting
/// detail rather than a required one, but the record the caller logs is
/// identical — a heading and a count.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RequiredCut {
    pub(crate) heading: String,
    pub(crate) dropped: usize,
}

/// What the classic arm will actually render, decided once, before any HTML is
/// produced (#983 + #1110).
///
/// Pure arithmetic and string slicing — no IO, no async — so the truncation
/// policy is unit-testable on its own, independent of the wire.
#[derive(Debug, Default)]
pub(crate) struct ClassicProsePlan {
    /// Indices into the caller's `sections`, in document order.
    pub(crate) render: Vec<usize>,
    /// Per-rendered-entry body override; `None` means "render the body verbatim".
    pub(crate) bodies: Vec<Option<String>>,
    /// Sections deliberately not rendered, announced on the card (#983).
    pub(crate) withheld: usize,
    /// Required sections the classic ceiling forced us to cut (step 6).
    pub(crate) required_cuts: Vec<RequiredCut>,
}

/// Decide the classic card's prose: which sections, and how much of each.
///
/// Two axes, deliberately separate:
///
/// * `protect_required` — the fix (#1110). When set, `## Context` and
///   `## Implementation steps` are exempt from `MAX_CARD_SECTIONS` and are
///   never cut by the prose budget; they render in full. `false` reproduces the
///   pre-#1110 first-come behaviour and exists ONLY so the negative-control
///   test can prove the positive one is not vacuous.
/// * `required_ceiling` — the last resort (step 6). `None` means "the card may
///   be as long as the document needs", which is what the renderer's callers
///   that are not the 4,096-char wire want. `Some(c)` means the required
///   sections must share `c` characters; whatever does not fit is cut
///   tail-preserving and reported in `required_cuts` so the caller warns.
///
/// Order of decisions:
///
/// 1. Required sections are always eligible and never consume the
///    `MAX_CARD_SECTIONS` allowance, which bounds optional detail only.
/// 2. If every eligible body fits `CARD_PROSE_BUDGET` and the required ones fit
///    the ceiling, nothing is touched: `bodies` is all `None` and the card is
///    byte-identical to the pre-#1110 renderer (the regression floor).
/// 3. Otherwise the required sections take their FULL length first — the
///    budget is a readability target for supporting detail, never a licence to
///    cut the sections the approval decision rests on. This is the fix: before
///    #1110 the budget was spent first-come in document order, so an 11,369-char
///    `## Implementation steps` body simply never reached the reader.
/// 4. The optional sections then share what is left: `CARD_PROSE_BUDGET`, or
///    less when a ceiling is in force and the required sections already spent
///    part of it. Water-filled exactly as #983 built it, so a section that fits
///    its share renders whole and a section that does not carries its marker.
/// 5. Only when a ceiling is in force and the required sections alone exceed it
///    is a required body cut — with the omission marker
///    `truncate_markup_tail_preserving` inserts — and the cut is RECORDED so the
///    caller can warn naming the section and the loss (step 6).
pub(crate) fn plan_classic_prose(
    sections: &[ProseSection],
    protect_required: bool,
    required_ceiling: Option<usize>,
) -> ClassicProsePlan {
    let classes: Vec<SectionClass> = sections
        .iter()
        .map(|s| {
            if protect_required {
                section_class(s.heading.as_deref())
            } else {
                SectionClass::Optional
            }
        })
        .collect();

    // Step 1: required always in; optional only while the allowance lasts.
    let mut eligible: Vec<usize> = Vec::with_capacity(sections.len());
    let mut withheld = 0usize;
    let mut allowance = MAX_CARD_SECTIONS;
    for (i, class) in classes.iter().enumerate() {
        match class {
            SectionClass::Required => eligible.push(i),
            SectionClass::Optional if allowance > 0 => {
                allowance -= 1;
                eligible.push(i);
            }
            SectionClass::Optional => withheld += 1,
        }
    }

    let lens: Vec<usize> = eligible
        .iter()
        .map(|&i| sections[i].body.chars().count())
        .collect();
    let protected: Vec<usize> = (0..eligible.len())
        .filter(|&pos| classes[eligible[pos]] == SectionClass::Required)
        .collect();
    let protected_total: usize = protected.iter().map(|&p| lens[p]).sum();

    // Step 2: nothing to decide. This is the path every short plan takes, and
    // it must stay byte-identical to the pre-#1110 renderer.
    let ceiling_bites = required_ceiling.is_some_and(|c| protected_total > c);
    if !ceiling_bites && lens.iter().sum::<usize>() <= CARD_PROSE_BUDGET {
        return ClassicProsePlan {
            render: eligible,
            bodies: vec![None; lens.len()],
            withheld,
            required_cuts: Vec::new(),
        };
    }

    // Step 3: the required sections take their FULL length, always. The prose
    // budget is a readability target for supporting detail; it is never a
    // licence to cut the two sections the approval decision rests on. This is
    // the whole fix (#1110): before it, document order spent the budget on
    // whatever came first, and an 11,369-char `## Implementation steps` body
    // simply never reached the reader.
    let mut alloc = vec![0usize; lens.len()];
    for &p in &protected {
        alloc[p] = lens[p];
    }

    // Step 4: last resort. Only a CEILING can cut a required section, and only
    // when the required sections alone exceed it. They then share it, the
    // losers are cut tail-preserving (marker + count), and each cut is
    // RECORDED so the caller warns naming the section and the loss (#1110
    // step 6). Without a ceiling — every non-wire caller — this never fires.
    let mut required_cuts: Vec<RequiredCut> = Vec::new();
    if let Some(ceiling) = required_ceiling
        && protected_total > ceiling
    {
        tracing::warn!(
            "Telegram plan card: required sections total {protected_total} chars, over the \
             {ceiling}-char classic card ceiling — cutting them tail-preserving (#1110)"
        );
        let required_lens: Vec<usize> = protected.iter().map(|&p| lens[p]).collect();
        let (required_alloc, _) = allocate_prose_budget(&required_lens, ceiling, &[]);
        for (k, &pos) in protected.iter().enumerate() {
            alloc[pos] = required_alloc[k];
            if required_alloc[k] < lens[pos] {
                required_cuts.push(RequiredCut {
                    heading: sections[eligible[pos]].heading.clone().unwrap_or_default(),
                    dropped: lens[pos] - required_alloc[k],
                });
            }
        }
    }

    // Step 4b: optional detail shares what the ceiling leaves after the
    // required sections, capped at the readability budget. With no ceiling in
    // force the budget is the whole pool.
    let optional_pool = match required_ceiling {
        Some(ceiling) => ceiling
            .saturating_sub(protected_total)
            .min(CARD_PROSE_BUDGET),
        None => CARD_PROSE_BUDGET,
    };
    let optional: Vec<usize> = (0..lens.len()).filter(|i| !protected.contains(i)).collect();
    if !optional.is_empty() && optional_pool > 0 {
        let optional_lens: Vec<usize> = optional.iter().map(|&i| lens[i]).collect();
        let (optional_alloc, _) = allocate_prose_budget(&optional_lens, optional_pool, &[]);
        for (k, &i) in optional.iter().enumerate() {
            alloc[i] = optional_alloc[k];
        }
    }

    // Commit. An optional section with no allocation is withheld and COUNTED
    // rather than rendered as an empty shell; a required one is cut only by the
    // ceiling above, and always carries its omission marker.
    let mut plan = ClassicProsePlan {
        render: Vec::with_capacity(eligible.len()),
        bodies: Vec::with_capacity(eligible.len()),
        withheld,
        required_cuts,
    };
    for (pos, &i) in eligible.iter().enumerate() {
        let len = lens[pos];
        let share = alloc[pos];
        if share == 0 && classes[i] == SectionClass::Optional {
            plan.withheld += 1;
            continue;
        }
        let cut =
            (share < len).then(|| truncate_markup_tail_preserving(&sections[i].body, share).0);
        plan.render.push(i);
        plan.bodies.push(cut);
    }
    plan
}

/// Fixed chrome the bounded rich card spends outside its prose bodies (#649).
///
/// `RICH_CARD_CEILING` bounds the ASSEMBLED body — title, prose, checklist,
/// goal, footer and markup — not the prose alone. Measured against a real
/// 43-section design document the non-prose parts cost: title line ~64, 20
/// checklist rows at ~64 each = 1,280, the goal collapsible ~768
/// (`GOAL_TEXT_CAP` 600 plus its wrapper), the footer signature ~256 and the
/// omission pointer ~128 — 2,496 in total. The reserve is set at 4,096 (one
/// classic message) so a longer checklist or a long goal cannot quietly eat
/// prose the planner believed it had.
pub(crate) const BOUNDED_CARD_CHROME_RESERVE: usize = 4_096;

/// Per-section markup the bounded rich card spends outside the body (#649):
/// `<details><summary><b></b></summary>` + two blank lines + `</details>` is
/// 47 chars, plus the heading (up to ~40 in the observed documents) and the
/// separating newline. 96 covers it with headroom, so a 43-section card
/// reserves 4,128 chars of markup.
pub(crate) const BOUNDED_SECTION_MARKUP: usize = 96;

/// The marker floor `truncate_markup_tail_preserving` documents
/// (`src/utils/string.rs`): below 80 chars it degrades to a marker-less
/// head-only cut. An optional section offered less than this is WITHHELD and
/// counted instead — a 40-char stub with no marker reads as the section.
pub(crate) const BOUNDED_MIN_SECTION_CHARS: usize = 80;

/// Total non-prose reserve for a bounded rich card carrying `section_count`
/// sections.
pub(crate) fn bounded_card_reserve(section_count: usize) -> usize {
    BOUNDED_CARD_CHROME_RESERVE + section_count * BOUNDED_SECTION_MARKUP
}

/// What the bounded rich card will actually render (#649).
///
/// Shaped like [`ClassicProsePlan`] because the two answer the same question
/// for different wires — which sections render, and how much of each — so the
/// renderer can consume either. The difference is the policy: the rich card is
/// bounded by `RICH_CARD_CEILING` and protects the required sections from the
/// BUDGET (not from a 4,096-char last resort) and truncates them by water-fill
/// when they cannot be whole, so its output is always a renderable rich body.
#[derive(Debug, Default)]
pub(crate) struct BoundedRichPlan {
    /// Indices into the caller's `sections`, in document order.
    pub(crate) render: Vec<usize>,
    /// Per-rendered-entry body override; `None` means "render the body verbatim".
    pub(crate) bodies: Vec<Option<String>>,
    /// Optional sections withheld because their fair share fell under
    /// [`BOUNDED_MIN_SECTION_CHARS`]; announced on the card.
    pub(crate) withheld: usize,
    /// Sections that lost text (or were withheld whole), so each loss can be
    /// logged by name and the card-level [`CARD_TRIM_NOTICE`] line can be
    /// appended. Required sections land here when the design is longer than the
    /// wire — that is the smart-truncation path, not a failure.
    pub(crate) cuts: Vec<RequiredCut>,
    /// The required sections alone did not fit `ceiling - reserve`, so they were
    /// truncated alongside the rest instead of being dropped. The card still
    /// ships — as a proportional summary of the whole design, every cut marked
    /// inline — and never degrades to the plain classic card for this reason.
    pub(crate) required_truncated: bool,
}

/// Decide the bounded rich card's prose (#649).
///
/// The owner's directive: the card becomes a **bounded summary** while the
/// design document `.md` stays the record. `## Context` and
/// `## Implementation steps` — the two sections the approval decision rests on
/// — render IN FULL whenever they fit; supporting detail is water-filled inside
/// what the ceiling leaves, and a cut is announced inline by
/// [`truncate_markup_tail_preserving`]'s own marker plus the card-level
/// [`CARD_TRIM_NOTICE`] line the renderer appends (the same sentence the
/// degraded classic card carries — reused, not duplicated: both say the full
/// design is in the plan document).
///
/// Decisions, in order:
///
/// 1. `ceiling` is `RICH_CARD_CEILING`; the chrome reserve is subtracted here
///    via [`bounded_card_reserve`] so the returned allocations are prose-only.
/// 2. If every section fits `ceiling - reserve`, return every body as `None`.
///    The caller then renders verbatim, so a short plan's bounded card is
///    BYTE-IDENTICAL to its fidelity card — the bound is invisible to plans
///    that never needed it. Hard requirement.
/// 3. If the required sections alone exceed `ceiling - reserve`, the card is
///    still RICH: [`plan_required_truncated`] shares the whole ceiling across
///    the required pair by water-fill and cuts each with its inline marker
///    (measured case: 18,439 + 66,861 = 85,300 chars against a 32,768 ceiling,
///    2.6×). Giving up on the rich arm here would hand the approval surface to
///    a 4,096-char classic card carrying stubs of the two sections the decision
///    rests on.
/// 4. Otherwise the required sections take their full length, and the optional
///    sections share `ceiling - reserve - required_len` through
///    [`allocate_prose_budget`] with `protected = &[]` — one allocator in this
///    file, not two.
///
/// Pure arithmetic and string slicing — no IO, no async — so the policy is
/// unit-testable without a wire.
pub(crate) fn plan_bounded_rich_prose(
    sections: &[ProseSection],
    ceiling: usize,
) -> BoundedRichPlan {
    plan_bounded_rich_prose_with(sections, ceiling, true)
}

/// The planner's body with the protection switch exposed (#649).
///
/// `protect_required = false` treats every section as optional — the pre-#1110
/// first-come behaviour, the same switch [`plan_classic_prose`] carries. It
/// exists so the negative-control test can prove the required-whole guarantee
/// is real: the SAME oversized fixture must have its required sections cut when
/// protection is off. Production callers use [`plan_bounded_rich_prose`].
pub(crate) fn plan_bounded_rich_prose_with(
    sections: &[ProseSection],
    ceiling: usize,
    protect_required: bool,
) -> BoundedRichPlan {
    if sections.is_empty() {
        return BoundedRichPlan::default();
    }
    let reserve = bounded_card_reserve(sections.len());
    let lens: Vec<usize> = sections.iter().map(|s| s.body.chars().count()).collect();
    let required: Vec<usize> = (0..sections.len())
        .filter(|&i| {
            protect_required
                && section_class(sections[i].heading.as_deref()) == SectionClass::Required
        })
        .collect();
    let required_total: usize = required.iter().map(|&i| lens[i]).sum();

    // Step 2: the whole card already fits. Nothing to decide, nothing to cut.
    if lens.iter().sum::<usize>() + reserve <= ceiling {
        return BoundedRichPlan {
            render: (0..sections.len()).collect(),
            bodies: vec![None; sections.len()],
            withheld: 0,
            cuts: Vec::new(),
            required_truncated: false,
        };
    }

    // Step 3: the required sections alone do not fit. Budgeting cannot rescue
    // them, but GIVING UP is not the answer either — the owner's directive is
    // that the card stays RICH and is truncated SMARTLY (#649 follow-up):
    // a plain classic card carrying 3,584-char stubs is not a card, it is a
    // notice. So the required pair shares the whole ceiling and each loses
    // text with its own inline omission marker.
    if required_total + reserve > ceiling {
        // Only the required sections RENDER on this path, so only THEIR markup
        // costs chrome. Charging the whole document's 96-per-section against a
        // two-section card reserved markup that is never emitted — 3,840 chars
        // of prose lost on a 42-section design (#649 follow-up).
        let required_reserve = bounded_card_reserve(required.len());
        return plan_required_truncated(sections, &lens, &required, ceiling, required_reserve);
    }

    // Step 4: required at FULL length, optional water-filled across the rest.
    let optional_budget = ceiling - reserve - required_total;
    let mut alloc = vec![0usize; lens.len()];
    for &i in &required {
        alloc[i] = lens[i];
    }
    let optional: Vec<usize> = (0..lens.len()).filter(|i| !required.contains(i)).collect();
    if !optional.is_empty() && optional_budget > 0 {
        let optional_lens: Vec<usize> = optional.iter().map(|&i| lens[i]).collect();
        let (optional_alloc, _) = allocate_prose_budget(&optional_lens, optional_budget, &[]);
        for (k, &i) in optional.iter().enumerate() {
            alloc[i] = optional_alloc[k];
        }
    }

    let mut plan = BoundedRichPlan {
        render: Vec::with_capacity(sections.len()),
        bodies: Vec::with_capacity(sections.len()),
        withheld: 0,
        cuts: Vec::new(),
        required_truncated: false,
    };
    for (i, &len) in lens.iter().enumerate() {
        let share = alloc[i];
        let is_required = required.contains(&i);
        if !is_required && share < BOUNDED_MIN_SECTION_CHARS.min(len) {
            // Nothing worth showing: withhold and COUNT it rather than render
            // an unmarked stub, and record the whole body as dropped.
            plan.withheld += 1;
            plan.cuts.push(RequiredCut {
                heading: sections[i].heading.clone().unwrap_or_default(),
                dropped: len,
            });
            continue;
        }
        let cut =
            (share < len).then(|| truncate_markup_tail_preserving(&sections[i].body, share).0);
        if cut.is_some() {
            // Under the default policy step 3 already refused the case where a
            // REQUIRED section would be cut, so every recorded cut is optional.
            plan.cuts.push(RequiredCut {
                heading: sections[i].heading.clone().unwrap_or_default(),
                dropped: len - share,
            });
        }
        plan.render.push(i);
        plan.bodies.push(cut);
    }
    plan
}

/// Step 3 of [`plan_bounded_rich_prose_with`]: the required sections alone
/// outgrow the ceiling, so the card cannot show them whole — but it CAN still
/// be a rich card (#649 follow-up).
///
/// The owner's directive: *"We need to send a rich card with smart truncation."*
/// A design whose required pair is 85,300 chars against a 32,768 ceiling has no
/// renderable form at full length, and the pre-existing answer — drop the rich
/// arm entirely and ship the 4,096-char classic card — turned the approval
/// surface into a stub of itself. This arm instead:
///
/// 1. shares the whole ceiling across the required pair by water-fill, so a
///    long `## Implementation steps` cannot starve `## Context` and vice versa;
/// 2. cuts each with [`truncate_markup_tail_preserving`], which keeps BOTH ends
///    (the headline at the top, the closing at the bottom) and states the exact
///    count dropped inline;
/// 3. records every cut in `cuts` so the card-level [`CARD_TRIM_NOTICE`] line
///    is appended and each loss is logged by heading and count.
///
/// Optional sections are WITHHELD here rather than squeezed: with the required
/// pair already over budget there is nothing left to share, and a 40-char stub
/// of supporting detail would cost the required pair real characters.
fn plan_required_truncated(
    sections: &[ProseSection],
    lens: &[usize],
    required: &[usize],
    ceiling: usize,
    reserve: usize,
) -> BoundedRichPlan {
    let required_budget = ceiling.saturating_sub(reserve);
    let required_lens: Vec<usize> = required.iter().map(|&i| lens[i]).collect();
    // Water-fill the required pair, protecting none: every member of the set is
    // already known to overflow, so a fair share is the whole point.
    let (alloc_required, _) = allocate_prose_budget(&required_lens, required_budget, &[]);

    let mut plan = BoundedRichPlan {
        render: Vec::with_capacity(sections.len()),
        bodies: Vec::with_capacity(sections.len()),
        withheld: 0,
        cuts: Vec::new(),
        required_truncated: true,
    };
    for (k, &i) in required.iter().enumerate() {
        let share = alloc_required[k];
        let len = lens[i];
        let cut =
            (share < len).then(|| truncate_markup_tail_preserving(&sections[i].body, share).0);
        if share < len {
            plan.cuts.push(RequiredCut {
                heading: sections[i].heading.clone().unwrap_or_default(),
                dropped: len - share,
            });
        }
        plan.render.push(i);
        plan.bodies.push(cut);
    }
    // Supporting detail cannot share a budget that is already overspent.
    plan.withheld = lens.len().saturating_sub(required.len());
    plan
}

/// How one card arm is configured (#1110). Grouped rather than passed as three
/// loose booleans, so a call site has to say WHICH arm it wants.
#[derive(Debug, Clone, Copy)]
pub(crate) struct CardOptions {
    /// Render `## Context` / `## Implementation steps` in full, exempt from the
    /// prose budget and from `MAX_CARD_SECTIONS`.
    pub(crate) protect_required: bool,
    /// Character ceiling the required sections alone must share. `None` means
    /// the card is not bounded by the 4,096-char wire.
    pub(crate) required_ceiling: Option<usize>,
    /// Append [`CARD_TRIM_NOTICE`] as the card's last line.
    pub(crate) trim_notice: bool,
}

impl CardOptions {
    /// The renderer's fidelity default: required sections protected, no wire
    /// ceiling. Every non-wire caller and the #983 suite use this shape.
    pub(crate) const FIDELITY: Self = Self {
        protect_required: true,
        required_ceiling: None,
        trim_notice: false,
    };

    /// The classic WIRE shape: fidelity plus the 4,096-char last resort.
    pub(crate) const WIRE: Self = Self {
        protect_required: true,
        required_ceiling: Some(CLASSIC_CARD_CEILING - CARD_CHROME_RESERVE),
        trim_notice: false,
    };
}

/// What to do with a rendered rich card, decided before any API call (#1110).
///
/// Split out as a pure function so the ceiling branch is testable without a
/// network mock or a live bot: the decision is arithmetic, and a test can hold
/// it to its contract directly.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RichCardVerdict {
    /// The card fits the documented ceiling: send it as rendered.
    Fits,
    /// The card exceeds `RICH_CARD_CEILING` by this many characters. The rich
    /// send is skipped entirely and the classic arm ships instead, carrying
    /// [`CARD_TRIM_NOTICE`] so the reader knows the design continues elsewhere.
    TooLong { overage: usize },
}

/// Measure an assembled rich card against `RICH_CARD_CEILING`.
///
/// The delta is returned rather than only logged so the caller can name it in
/// its own WARN, and so a test asserts the number instead of grepping a log.
pub(crate) fn rich_card_verdict(rich_md: &str) -> RichCardVerdict {
    let len = rich_md.chars().count();
    if len > RICH_CARD_CEILING {
        RichCardVerdict::TooLong {
            overage: len - RICH_CARD_CEILING,
        }
    } else {
        RichCardVerdict::Fits
    }
}

/// Unified plan card renderer. The two surfaces (classic sendMessage and rich
/// sendRichMessage) share title, checklist, and goal logic; only the
/// collapsible tag pair, the truncation budget, and the HTML dialect differ.
///
/// Returns `None` when the session has no plan content (no title and no
/// checklist) — the caller removes the card in that case.
///
/// Async because the rich arms render prose through the mermaid-aware
/// converter (`markdown_to_html_mermaid_p`), so a mermaid fence in plan
/// prose resolves to an embedded image exactly like one in a final reply
/// (#1142). The classic arms stay on the sync converter: classic
/// `sendMessage` HTML has no `<img>` tag, so a resolved image would get the
/// whole card rejected — a fence there stays a readable source code block.
async fn render_plan_card(
    style: CollapsibleStyle,
    title: Option<&str>,
    checklist: Option<&[String]>,
    prose: Option<&[ProseSection]>,
    goal: Option<&GoalSection>,
    opts: CardOptions,
) -> Option<String> {
    let mut blocks: Vec<CardBlock> = Vec::new();
    // Set when the card cannot carry the whole design, so the trim notice is
    // appended exactly once, on whichever arm renders (#1110 step 4/6).
    let mut degraded = opts.trim_notice;

    // Title: identical for both styles.
    if let Some(t) = title.map(str::trim).filter(|t| !t.is_empty()) {
        blocks.push(CardBlock::Line(format!("📋 <b>{}</b>", escape_html(t))));
    }

    // Prose: style-dependent collapsible tags + truncation budget.
    // Locked order: title, prose expandables, checklist rows, goal.
    if let Some(sections) = prose.filter(|s| !s.is_empty()) {
        match style {
            // Classic arm (#983 + #1110): every OPTIONAL section gets a fair
            // share, and the required two are never cut by allocation at all.
            CollapsibleStyle::BlockquoteExpandable => {
                let plan =
                    plan_classic_prose(sections, opts.protect_required, opts.required_ceiling);
                // Step 6: the last-resort cut is measured, not silent. Naming
                // the section and the count is what makes this case auditable.
                for cut in &plan.required_cuts {
                    tracing::warn!(
                        "Telegram plan card: required section '{}' cut by {} chars — the \
                         required sections alone exceed the {CLASSIC_CARD_CEILING}-char \
                         classic ceiling (#1110)",
                        cut.heading,
                        cut.dropped
                    );
                }
                degraded |= !plan.required_cuts.is_empty();
                for (k, &idx) in plan.render.iter().enumerate() {
                    let sec = &sections[idx];
                    // Truncate raw text BEFORE HTML conversion so the
                    // collapsible tags are always well-formed (truncating
                    // rendered HTML can cut mid-tag, causing Telegram to strip
                    // rich formatting).
                    let body: &str = plan.bodies[k].as_deref().unwrap_or(&sec.body);
                    blocks.push(CardBlock::Block(match &sec.heading {
                        Some(h) => format!(
                            "<blockquote expandable><b>{}</b>\n{}</blockquote>",
                            escape_html(h),
                            super::rich::markdown_to_html(body),
                        ),
                        // A heading-less section is the preamble: it ships as
                        // prose with no collapsible of its own.
                        None => super::rich::markdown_to_html(body),
                    }));
                }
                // Announce the overflow instead of ending the card as though
                // the plan had this many sections (#983).
                if plan.withheld > 0 {
                    blocks.push(CardBlock::Line(format!(
                        "… {} more sections — open the plan",
                        plan.withheld
                    )));
                }
            }
            // Rich HTML arm: unbounded (32K cap), so every section renders in
            // full — the budget machinery belongs to the classic wire alone.
            CollapsibleStyle::DetailsSummary => {
                for sec in sections {
                    blocks.push(CardBlock::Block(match &sec.heading {
                        Some(h) => format!(
                            "<details><summary><b>{}</b></summary>{}</details>",
                            escape_html(h),
                            super::rich::markdown_to_html_mermaid_p(&sec.body).await,
                        ),
                        None => super::rich::markdown_to_html_mermaid_p(&sec.body).await,
                    }));
                }
            }
        }
    }

    // Checklist: identical for both styles. Each row is its own line, and the
    // serializer decides what that means for the target — these rows rendering
    // as one run-on paragraph is the bug this structure prevents (#941).
    if let Some(rows) = checklist {
        for row in rows {
            blocks.push(CardBlock::Line(escape_html(row)));
        }
    }

    // Goal dart marker (owner option B, #77 — word dropped): truncation on classic only.
    if let Some(g) = goal {
        let text = g.text.trim();
        if !text.is_empty() {
            let has_prose = prose.is_some_and(|p| !p.is_empty());
            if checklist.is_some() || has_prose {
                blocks.push(CardBlock::ClassicGap);
            }
            let turns_str = g.turn_budget_str();
            blocks.push(CardBlock::Block(match style {
                CollapsibleStyle::BlockquoteExpandable => {
                    let capped = escape_html(truncate_chars(text, GOAL_TEXT_CAP));
                    format!(
                        "<blockquote expandable>{} {capped} {turns_str}</blockquote>",
                        g.prefix(true)
                    )
                }
                CollapsibleStyle::DetailsSummary => format!(
                    "<details><summary>{} {}</summary>\n{}</details>",
                    g.prefix(true),
                    turns_str,
                    escape_html(text)
                ),
            }));
        }
    }

    // The degradation notice is the card's LAST line, so a reader who scrolled
    // to the bottom learns the design continues in the document (#1110).
    if degraded {
        blocks.push(CardBlock::Line(CARD_TRIM_NOTICE.to_string()));
    }

    let out = serialize_card(style, &blocks);
    (!out.is_empty()).then_some(out)
}

/// Classic card, FIDELITY policy: `<blockquote expandable>` collapsibles, the
/// required sections whole, optional detail water-filled inside
/// `CARD_PROSE_BUDGET` (#983 + #1110).
///
/// NOT bounded by Telegram's 4,096-char `sendMessage` cap — that is
/// [`render_plan_card_html_wire`], which the send path uses. Keeping the two
/// apart is deliberate: the policy ("what may be cut") and the wire limit
/// ("what fits") are separate decisions, and only the latter needs a ceiling.
pub(crate) async fn render_plan_card_html(
    title: Option<&str>,
    checklist: Option<&[String]>,
    prose: Option<&[ProseSection]>,
    goal: Option<&GoalSection>,
) -> Option<String> {
    render_plan_card(
        CollapsibleStyle::BlockquoteExpandable,
        title,
        checklist,
        prose,
        goal,
        CardOptions::FIDELITY,
    )
    .await
}

/// Classic card, WIRE policy: the fidelity card plus the 4,096-char last
/// resort (#1110 step 6).
///
/// The classic message is capped at 4,096 characters, so a design whose
/// required sections alone exceed it cannot be rendered whole however much the
/// policy would like to. Rather than let Telegram reject the card outright
/// (which leaves the previous card in place and the reader with nothing), the
/// required sections share the ceiling, what does not fit is cut with its
/// omission marker, and the renderer WARNS naming the section and the loss.
pub(crate) async fn render_plan_card_html_wire(
    title: Option<&str>,
    checklist: Option<&[String]>,
    prose: Option<&[ProseSection]>,
    goal: Option<&GoalSection>,
) -> Option<String> {
    render_plan_card(
        CollapsibleStyle::BlockquoteExpandable,
        title,
        checklist,
        prose,
        goal,
        CardOptions::WIRE,
    )
    .await
}

/// Classic card that ADMITS it is not the whole design (#1110 step 4).
///
/// Used when the rich card exceeded `RICH_CARD_CEILING` and was skipped: the
/// reader is getting the fallback arm, so the card must say the design lives
/// elsewhere rather than passing a trimmed card off as the document.
pub(crate) async fn render_plan_card_html_trim_notice(
    title: Option<&str>,
    checklist: Option<&[String]>,
    prose: Option<&[ProseSection]>,
    goal: Option<&GoalSection>,
) -> Option<String> {
    render_plan_card(
        CollapsibleStyle::BlockquoteExpandable,
        title,
        checklist,
        prose,
        goal,
        CardOptions {
            trim_notice: true,
            ..CardOptions::WIRE
        },
    )
    .await
}

/// Rich `sendRichMessage` card: `<details><summary>` collapsibles, 32K-char
/// limit, no truncation — prose renders in full.
/// Production callers migrated to the markdown+media dialect (dd70fdd6);
/// kept for test coverage of the card-assembly invariants.
#[cfg(test)]
pub(crate) async fn render_plan_card_rich_html(
    title: Option<&str>,
    checklist: Option<&[String]>,
    prose: Option<&[ProseSection]>,
    goal: Option<&GoalSection>,
) -> Option<String> {
    render_plan_card(
        CollapsibleStyle::DetailsSummary,
        title,
        checklist,
        prose,
        goal,
        CardOptions::FIDELITY,
    )
    .await
}

/// Markdown-mode rich card (#134 family): the same blocks as the rich HTML
/// variant, but committed to the markdown input dialect — details/summary
/// collapsibles inline (the dialect parses them natively, live-Bot-API
/// probe J/K 2026-09-10) and checklist rows wrapped in `<p>` so each row
/// breaks. Prose bodies ship RAW markdown, separated from the `</summary>`
/// line by a blank line; converting them to HTML first broke lists, tables
/// and the mermaid fence (see the block comment inside). Mermaid fences
/// in prose are NOT resolved here: the caller resolves the ASSEMBLED body
/// once through `resolve_markdown_media_reporting`, so every card re-render
/// reuses one diagN numbering per body instead of per-section (reviewer major
/// #1) — and a fence that degrades is REPORTED to the owning session (#1174).
pub(crate) async fn render_plan_card_markdown(
    title: Option<&str>,
    checklist: Option<&[String]>,
    prose: Option<&[ProseSection]>,
    goal: Option<&GoalSection>,
) -> Option<String> {
    render_plan_card_markdown_with_plan(title, checklist, prose, goal, None)
}

/// BOUNDED rich card (#649): the markdown card, carrying only what fits
/// `RICH_CARD_CEILING`.
///
/// The design document `.md` is the record; this card is a summary of it.
/// [`plan_bounded_rich_prose`] decides which sections render and how much of
/// each — `## Context` and `## Implementation steps` whole whenever they fit,
/// optional detail trimmed with its inline omission marker and a final
/// [`CARD_TRIM_NOTICE`] line pointing at the document.
///
/// A design whose required sections alone exceed the ceiling is NOT handed to
/// the classic fallback: it ships as a rich card carrying a proportional
/// summary of both, every cut marked inline, ending with
/// [`CARD_TRIM_NOTICE`]. That is the owner's directive for #649 — smart
/// truncation on the rich arm, never a 4,096-char card of stubs.
pub(crate) async fn render_plan_card_markdown_bounded(
    title: Option<&str>,
    checklist: Option<&[String]>,
    prose: Option<&[ProseSection]>,
    goal: Option<&GoalSection>,
    reserve: usize,
) -> BoundedRichCard {
    // The caller reserves the bytes its assembly ADDS after this function
    // returns (media substitution + the #155 footer). Sizing against the full
    // ceiling measured 1,024 chars short on a 42-section design, so the caller
    // re-measured the real body and skipped the rich send (#649).
    let ceiling = RICH_CARD_CEILING.saturating_sub(reserve);
    // Bound ONCE so the truncation loop below can re-plan against a shrinking
    // budget without re-deriving the slice. `Option<&[T]>` is `Copy`.
    let sections = prose.filter(|s| !s.is_empty());
    let plan = sections.map(|s| plan_bounded_rich_prose(s, ceiling));
    if plan.as_ref().is_some_and(|p| p.required_truncated) {
        // The required pair could not be shown whole. The owner's directive
        // (#649 follow-up): *"We need to send a rich card with smart
        // truncation."* So this arm NEVER degrades to the plain classic card for
        // this reason — it renders the truncated body the planner already sized.
        //
        // One guard remains, and it is about the ESTIMATE, not the design: the
        // reserve above is deliberately generous (4,096 chrome where the
        // measured non-chrome cost is 2,496, plus 96 per section), so a design
        // that would actually fit can trip this branch. Measure the fidelity
        // card first and ship it whole when it fits — a plan in that band must
        // never be cut for no reason.
        //
        // Measured regression this fixes: a 28,696-char required pair plus the
        // 4,288 estimate read as 32,984 > 32,768, so the planner reported
        // overflow — while the assembled card was 30,083 chars and fit with
        // 2,685 to spare. Every plan in that band degraded to the plain card.
        if let Some(card) = render_plan_card_markdown_with_plan(title, checklist, prose, goal, None)
            && card.chars().count() <= ceiling
        {
            tracing::debug!(
                "Telegram plan card: required sections exceed the ESTIMATED \
                 reserve but the assembled card is {} chars, inside the \
                 {ceiling}-char ceiling — rendering it whole (#649)",
                card.chars().count()
            );
            return BoundedRichCard::Card(card);
        }
        // Genuinely longer than the wire: ship the truncated rich card.
        //
        // The planner sized the prose against an ESTIMATE of the chrome, and the
        // caller re-measures the assembled body (footer and media included) and
        // would skip the rich send if it overshot — which is exactly the
        // fallback this change exists to remove. So measure here and shrink the
        // prose budget by the overage until the assembled card provably fits.
        // Convergence is quick (each pass removes the measured excess plus a
        // margin for the growing omission markers); the bound is a safety net,
        // not the mechanism.
        // `sections` is `Some` here by construction — the plan that reported
        // `required_truncated` was built from it — but the binding is an
        // `Option`, so unwrap it explicitly rather than reach through.
        let Some(sections) = sections else {
            return BoundedRichCard::Empty;
        };
        let mut budget = ceiling;
        let mut best_fit: Option<(usize, BoundedRichPlan, String)> = None;
        for _ in 0..4 {
            let planned = plan_bounded_rich_prose(sections, budget);
            let Some(card) =
                render_plan_card_markdown_with_plan(title, checklist, prose, goal, Some(&planned))
            else {
                break;
            };
            let len = card.chars().count();
            if len <= ceiling {
                let headroom = ceiling - len;
                let improved = best_fit.as_ref().is_none_or(|(best, _, _)| len > *best);
                if improved {
                    best_fit = Some((len, planned, card));
                }
                // The planner sizes prose against an ESTIMATE of the chrome, so a
                // fitting card usually leaves headroom unspent. One grow pass
                // reclaims it — otherwise a 42-section design ships 2,971 chars
                // short of the ceiling for no reason (#649 follow-up).
                if headroom > 256 {
                    budget = budget.saturating_add(headroom - 256);
                    continue;
                }
                break;
            }
            // Over by `len - ceiling`; the marker of each newly-cut section
            // grows too, so take the overage plus a margin off the budget.
            budget = budget.saturating_sub((len - ceiling) + 256);
        }
        if let Some((len, planned, card)) = best_fit {
            for cut in &planned.cuts {
                tracing::warn!(
                    "Telegram plan card: required section '{}' truncated by {} chars — \
                     the design is longer than the {ceiling}-char rich \
                     ceiling, so the card carries a proportional summary (#649)",
                    cut.heading,
                    cut.dropped
                );
            }
            tracing::debug!(
                "Telegram plan card: required sections exceed the \
                 {ceiling}-char rich ceiling — shipping the \
                 SMART-TRUNCATED rich card ({len} chars) rather than degrading to \
                 the classic arm (#649)"
            );
            return BoundedRichCard::Card(card);
        }
        // Did not converge: no pass produced a card that fits. Shipping an
        // over-ceiling body here would be the very thing this change removes —
        // the caller would refuse it — so report Overflow and let the classic
        // arm carry the trim notice.
        tracing::warn!(
            "Telegram plan card: truncated rich card did not converge inside \
             {ceiling} chars after 4 passes — falling back to the \
             classic arm (#649)"
        );
        return BoundedRichCard::Overflow;
    }
    match render_plan_card_markdown_with_plan(title, checklist, prose, goal, plan.as_ref()) {
        Some(card) => BoundedRichCard::Card(card),
        None => BoundedRichCard::Empty,
    }
}

/// What [`render_plan_card_markdown_bounded`] produced (#649).
///
/// `Card` is a sendable body — including the smart-truncated one for a design
/// longer than the wire, which is still a rich card. `Empty` means there was no
/// plan content to render at all.
///
/// `Overflow` is now a genuine last resort, not the answer to "this design is
/// long": an over-long design ships a rich card with smart truncation (the
/// owner's directive for #649), and `Overflow` is reached only if the shrink
/// loop cannot converge on a body inside the ceiling in four passes — a case
/// that should not occur, and one where the classic card's trim notice is
/// better than an over-ceiling body the caller would refuse anyway.
pub(crate) enum BoundedRichCard {
    Card(String),
    Overflow,
    Empty,
}

/// Shared markdown-card assembly. `plan` is the bounded arm's decision
/// ([`BoundedRichPlan`]); `None` is the fidelity card, which renders every
/// section verbatim. Both arms share this one body so the bounded card is
/// byte-identical to the fidelity card whenever the planner cuts nothing.
///
/// Sync: the markdown arm ships prose RAW (no mermaid resolution, no HTML
/// conversion), so nothing here awaits. The two public wrappers stay `async`
/// because every other card arm is, and the call sites must not care which.
fn render_plan_card_markdown_with_plan(
    title: Option<&str>,
    checklist: Option<&[String]>,
    prose: Option<&[ProseSection]>,
    goal: Option<&GoalSection>,
    plan: Option<&BoundedRichPlan>,
) -> Option<String> {
    let mut blocks: Vec<CardBlock> = Vec::new();

    if let Some(t) = title.map(str::trim).filter(|t| !t.is_empty()) {
        blocks.push(CardBlock::Line(format!("📋 <b>{}</b>", escape_html(t))));
    }

    if let Some(sections) = prose.filter(|s| !s.is_empty()) {
        // Which sections render, and how much of each: the planner's decision on
        // the bounded arm, every section verbatim on the fidelity arm. ONE
        // selection list keeps both arms on the same code path, which is what
        // makes the bounded render byte-identical when nothing is cut.
        // Indexed rather than `zip`ped: this crate is on edition 2024, whose
        // match ergonomics reject an explicit `&` deref pattern against an
        // implicitly-borrowed tuple element, so `(0..len)` + indexing is the
        // form that compiles cleanly here.
        let selection: Vec<(usize, Option<&str>)> = match plan {
            Some(p) => (0..p.render.len())
                .map(|k| (p.render[k], p.bodies[k].as_deref()))
                .collect(),
            None => (0..sections.len()).map(|i| (i, None)).collect(),
        };
        // #649: every optional cut is named in the log, exactly as the classic
        // arm names its required cuts — a shortened card is then measurable
        // rather than inferable from a shorter body.
        if let Some(p) = plan {
            for cut in &p.cuts {
                tracing::debug!(
                    "Telegram plan card: optional section '{}' lost {} chars to the \
                     {RICH_CARD_CEILING}-char rich ceiling (#649)",
                    cut.heading,
                    cut.dropped
                );
            }
        }
        for (idx, override_body) in selection {
            let sec = &sections[idx];
            // Markdown mode ships the body RAW. Pre-converting it to HTML
            // (acb8e205) was wrong three ways, all visible in one card:
            //   * `render_list` emits a literal `•`/`1.` GLYPH inside a `<p>`
            //     — a paragraph starting with a dot, not a list;
            //   * `render_key_value` joins table rows with bare newlines and
            //     no block wrapper, so the rows fuse;
            //   * `markdown_to_html_mermaid_p` CONSUMES the mermaid fence, so
            //     the caller's `resolve_markdown_media_reporting` found nothing
            //     to turn into an image and the card shipped an empty media
            //     array.
            // Raw markdown keeps lists, pipe tables and fences intact for the
            // markdown input dialect.
            //
            // The BLANK LINE after </summary> is load-bearing: `<details>`
            // opens a CommonMark HTML block, and without a terminating blank
            // line the body is swallowed as HTML text and renders as literal
            // markdown — the #941 oneliner regression.
            let body = super::rich::mermaid::neutralize_prose_media_html(
                override_body.unwrap_or(sec.body.as_str()),
            );
            let body = body.trim();
            blocks.push(match &sec.heading {
                Some(h) => CardBlock::Block(format!(
                    "<details><summary><b>{}</b></summary>\n\n{body}\n\n</details>",
                    escape_html(h)
                )),
                // A heading-less section is the design document's PREAMBLE —
                // the prose before the first `##`. It ships raw markdown, so
                // it must be delimited from its neighbours by blank lines: the
                // title serialises to `<p>`, and a CommonMark HTML block runs
                // until a blank line, so a preamble placed directly against it
                // is swallowed as literal text and its markdown never parses
                // (#602). `CardBlock::Raw` carries that contract.
                None => CardBlock::Raw(body.to_string()),
            });
        }
        // Announce what the bound withheld, with the count, instead of letting
        // the card end as though the plan had this many sections (#983's
        // contract, carried to the bounded rich arm).
        if let Some(p) = plan
            && p.withheld > 0
        {
            blocks.push(CardBlock::Line(format!(
                "… {} more sections — open the plan",
                p.withheld
            )));
        }
    }

    if let Some(rows) = checklist {
        for row in rows {
            blocks.push(CardBlock::Line(escape_html(row)));
        }
    }

    if let Some(g) = goal {
        let text = g.text.trim();
        if !text.is_empty() {
            let has_prose = prose.is_some_and(|p| !p.is_empty());
            if checklist.is_some() || has_prose {
                blocks.push(CardBlock::ClassicGap);
            }
            let text_html = super::rich::markdown_to_html_p(text);
            let turns_str = g.turn_budget_str();
            blocks.push(CardBlock::Block(format!(
                "<details><summary>{} {}</summary>{}</details>",
                g.prefix(true),
                turns_str,
                text_html
            )));
        }
    }

    // #649: the bounded arm ADMITS what it cut, in the same sentence the
    // degraded classic arm carries — the design document is the record, and the
    // reader is told where the rest of it is.
    if plan.is_some_and(|p| !p.cuts.is_empty()) {
        blocks.push(CardBlock::Line(CARD_TRIM_NOTICE.to_string()));
    }

    // Markdown serializer: same single-variant shape as the DetailsSummary
    // serializer but with markdown line semantics — Lines are wrapped in <p>
    // to preserve individual paragraph lines in Telegram's rich message
    // client, Blocks carry their own collapsibles (<details>).
    let mut out = String::new();
    for b in &blocks {
        match b {
            CardBlock::Line(s) => {
                if !out.is_empty() {
                    out.push('\n');
                }
                out.push_str("<p>");
                out.push_str(s);
                out.push_str("</p>");
            }
            CardBlock::Block(s) => {
                // Skip the separator when the output already ends with a
                // blank line (an explicit ClassicGap) — otherwise the gap
                // doubles into two empty lines before the block.
                if !out.is_empty() && !out.ends_with("\n\n") {
                    out.push('\n');
                }
                out.push_str(s);
            }
            CardBlock::Raw(s) => {
                // Raw markdown must be FENCED OFF by a blank line on both
                // sides (#602). An HTML block — the title's `<p>`, a
                // `<details>` — runs until a blank line, so raw markdown
                // placed directly against one is swallowed as literal text
                // and its own markup never parses. This is the preamble arm:
                // the prose before the design document's first `##`.
                if !out.is_empty() && !out.ends_with("\n\n") {
                    out.push_str("\n\n");
                }
                out.push_str(s);
                out.push_str("\n\n");
            }
            CardBlock::ClassicGap => {
                if !out.is_empty() {
                    out.push_str("\n\n");
                }
            }
        }
    }
    (!out.is_empty()).then_some(out)
}

/// Result of a plan card edit attempt.
pub(crate) enum EditOutcome {
    /// Card saved successfully (or content unchanged).
    Saved,
    /// Rate-limited: card writes suppressed for a duration.
    Suppressed,
    /// Card gone/unusable: caller should try creating fresh.
    Gone,
    /// Non-fatal failure (formatting rejection, transient API error): the
    /// tracked message still exists, so the caller must NOT drop it nor post a
    /// duplicate card. The message ID stays tracked (#290).
    Preserved,
}

/// True when a Telegram edit error means the tracked message is genuinely
/// unusable — deleted, uneditable, or its thread/chat is gone. Only these
/// justify dropping the tracked card ID and posting a fresh message; every
/// other error (entity/photo rejection, transient 5xx, network timeout) is
/// recoverable in place and must not cascade into a duplicate card (#290).
///
/// Deliberately NOT the same predicate as [`super::governor::is_permanent_edit_error`]:
/// that one also treats "message is not modified" as permanent (for a queued
/// final the content is already there, so there is nothing left to do), while a
/// plan-card refresh reads it as a silent success. Merging the two would flip
/// that case for one of the callers.
pub(crate) fn is_message_gone_error(error: &str) -> bool {
    let lower = error.to_ascii_lowercase();
    const GONE_MARKERS: [&str; 7] = [
        "message to edit not found",
        "message can't be edited",
        "message_id_invalid",
        "chat not found",
        "topic_closed",
        "message thread not found",
        "thread not found",
    ];
    for marker in GONE_MARKERS {
        if lower.contains(marker) {
            return true;
        }
    }
    false
}

/// Classify a plan card edit failure and take the appropriate state action.
/// Handles "message is not modified" (silent success), rate-limiting (suppress
/// future writes), and message-gone errors (drop the tracked ID so the caller
/// recreates). Any other error returns `Preserved`: the tracked card ID is
/// kept so the caller can retry in place instead of posting a duplicate (#290).
pub(crate) async fn handle_edit_failure(
    error: &str,
    state: &TelegramState,
    session_id: Uuid,
    chat: ChatId,
    thread_id: Option<ThreadId>,
    signature: &str,
    mid: MessageId,
) -> EditOutcome {
    if error.contains("message is not modified") {
        state
            .set_plan_card(session_id, chat, thread_id, mid, signature.to_string())
            .await;
        return EditOutcome::Saved;
    }
    if let Some(wait) = super::rate_limit::parse_retry_after(error) {
        // A 429 learned here is a process-wide fact, not a per-card one: the
        // server is throttling this bot, and every other chat is about to hit
        // the same wall. Suppressing card writes locally teaches them nothing.
        // #635 step 4: route through the governor's ONE entry point for "a 429
        // happened" instead of writing the cooldown directly, so the process-wide
        // deadline and the per-chat pause are armed by the same call.
        super::governor::note_429_pause(chat, wait);
        tracing::warn!(
            "Telegram plan card edit throttled for session {session_id}: {error} — \
             pausing card writes for {}s",
            wait.as_secs()
        );
        state
            .suppress_plan_card(session_id, wait + super::rate_limit::RETRY_MARGIN)
            .await;
        return EditOutcome::Suppressed;
    }
    if is_message_gone_error(error) {
        tracing::debug!("Telegram plan card edit failed ({mid:?}): {error} — recreating");
        state.take_plan_card(session_id).await;
        return EditOutcome::Gone;
    }
    tracing::warn!("Telegram plan card edit failed ({mid:?}): {error} — preserving tracked card");
    EditOutcome::Preserved
}

/// Retry a failed plan-card update IN PLACE using the classic HTML dialect
/// (#290). Called when a rich-media edit failed for a non-fatal reason: the
/// tracked message is still there, so the card is edited again as HTML rather
/// than dropping the id and posting a duplicate. Returns `true` when the card
/// was handled (edited, or the failure was recoverable and the tracked id is
/// kept), `false` only when the message is genuinely gone and the caller must
/// recreate it.
#[allow(clippy::too_many_arguments)]
async fn edit_plan_card_html_in_place(
    bot: &Bot,
    chat: ChatId,
    thread_id: Option<ThreadId>,
    state: &Arc<TelegramState>,
    session_id: Uuid,
    title: Option<&str>,
    checklist: Option<&[String]>,
    prose: Option<&[ProseSection]>,
    goal: Option<&GoalSection>,
    footer_note: Option<&str>,
    plan_kb: PlanKb,
    mid: MessageId,
) -> bool {
    let Some(html) = render_plan_card_html_wire(title, checklist, prose, goal).await else {
        tracing::warn!(
            "Telegram plan card fallback HTML unavailable for mid={mid:?} — preserving tracked card"
        );
        return true;
    };
    let html = plan_card_with_footer(html, footer_note, false);
    let kb = plan_kb.keyboard();
    let html_sig = format!("{html}\u{1}{plan_kb:?}");
    let mut req = bot
        .edit_message_text(chat, mid, html)
        .parse_mode(ParseMode::Html);
    if let Some(ref k) = kb {
        req = req.reply_markup(k.clone());
    }
    match req.await {
        Ok(_) => {
            state
                .set_plan_card(session_id, chat, thread_id, mid, html_sig)
                .await;
            true
        }
        Err(e) => {
            let err = e.to_string();
            let outcome =
                handle_edit_failure(&err, state, session_id, chat, thread_id, &html_sig, mid).await;
            match outcome {
                EditOutcome::Saved | EditOutcome::Suppressed => true,
                // Only a genuinely gone message lets the caller recreate.
                EditOutcome::Gone => false,
                EditOutcome::Preserved => {
                    tracing::warn!(
                        "Telegram plan card in-place HTML fallback failed ({mid:?}): {err} — \
                         preserving tracked card"
                    );
                    true
                }
            }
        }
    }
}

/// Classify a plan card create failure. Suppresses future writes on rate-limit,
/// warns on other errors.
pub(crate) async fn handle_create_failure(
    error: &str,
    state: &TelegramState,
    session_id: Uuid,
    chat: ChatId,
) {
    if let Some(wait) = super::rate_limit::parse_retry_after(error) {
        // Same as the edit path: record it globally before suppressing locally.
        // #556: the creating chat names the throttle — without it a 429 line
        // cannot be attributed to a chat after the fact.
        // #635 step 4: same one entry point as the edit path above.
        super::governor::note_429_pause(chat, wait);
        tracing::warn!(
            "Telegram plan card create throttled for session {session_id}: {error} — \
             pausing card writes for {}s",
            wait.as_secs()
        );
        state
            .suppress_plan_card(session_id, wait + super::rate_limit::RETRY_MARGIN)
            .await;
    } else {
        tracing::warn!("Telegram plan card create failed: {error}");
    }
}

/// Spawn label for the plan-review worker (#155). The subagent spawn path
/// keys its single write-grant exception on this exact label, so the two
/// sides must never drift — both read this one constant.
pub(crate) const PLAN_REVIEW_LABEL: &str = crate::brain::tools::subagent::PLAN_REVIEW_LABEL;

/// Spawn label for the implementation review worker (#234).
pub(crate) const REVIEW_IMPL_LABEL: &str = crate::brain::tools::subagent::REVIEW_IMPL_LABEL;

/// Card footer while a review subagent is rewriting the plan (#155).
pub(crate) const PLAN_REVIEW_RUNNING_NOTE: &str = "🔍 Review subagent rewriting plan…";

/// Whether a finished plan-review child was cancelled by the owner (#186).
///
/// `SubAgentState::Cancelled` is reachable for a review child only from the
/// discard paths (the cancel-intent honour and the discard handler in
/// `agent.rs`), so a cancelled review means exactly "the owner killed the plan
/// mid-review". Such a run has no findings — the caller must NOT deliver a
/// report card for it.
pub(crate) fn plan_review_was_cancelled(
    state: Option<&crate::brain::tools::subagent::SubAgentState>,
) -> bool {
    matches!(
        state,
        Some(crate::brain::tools::subagent::SubAgentState::Cancelled)
    )
}

/// Cap on the one-line review delta rendered into the card footer. The delta
/// is a card line, not a report: the review worker is collected through
/// `status`, so its full report is deliberately NOT echoed into the
/// session — the delta is the only thing the owner is shown.
const PLAN_REVIEW_DELTA_CAP: usize = 200;

/// The keyboard a plan card should show, given whether a review is running
/// (#155). Only the Editing keyboard grays out — a running review must not
/// invent a keyboard for the checklist or absent states.
pub(crate) fn plan_review_effective_kb(plan_kb: PlanKb, reviewing: bool) -> PlanKb {
    if reviewing && plan_kb == PlanKb::ApproveDiscard {
        PlanKb::ReviewingApproveDiscard
    } else {
        plan_kb
    }
}

/// Format the running note for an in-flight review with live progress (#155).
///
/// `elapsed_secs` is the review's own wall clock, rendered through
/// [`super::flow::humanize_duration`] — the SAME formatter the flow chrome
/// footer uses (`45s`, then `1 min 30s`), so the review note and a turn's own
/// footer read alike instead of drifting into two time formats (owner order
/// 2026-09-12). `None` drops the segment rather than printing a placeholder.
pub(crate) fn format_plan_review_running_progress(
    progress: Option<&crate::brain::agent::service::work_status::ProgressSnapshot>,
    elapsed_secs: Option<u64>,
    source_label: Option<&str>,
) -> String {
    let mut segs: Vec<String> = Vec::new();
    if let Some(src) = source_label.filter(|s| !s.is_empty()) {
        segs.push(src.to_string());
    }
    // A snapshot that carries no tool news contributes no segment: `iteration
    // == 0 && tool_count == 0` is the shape a freshly-created status file has,
    // and its `last_tool` is not something the progress callback produces. That
    // guard stays — it is about the TOOL segments.
    if let Some(p) = progress.filter(|p| p.tool_count > 0 || p.iteration > 0) {
        if p.tool_count > 0 {
            segs.push(format!("🛠 {}", p.tool_count));
        }
        if let Some(tool) = p.last_tool.as_deref().filter(|t| !t.is_empty()) {
            segs.push(tool.to_string());
        }
    }
    // #186 D1: the clock is NOT gated behind `progress`. `WorkStatus.progress`
    // is written at ROUND END, so for a review's entire first round it is
    // `None` — exactly the stretch where the owner has nothing else to watch.
    // This function used to early-return the bare note in that case, silently
    // discarding `elapsed_secs` and dropping the live clock in the one case it
    // exists for.
    if let Some(secs) = elapsed_secs {
        segs.push(super::flow::humanize_duration(secs));
    }
    if segs.is_empty() {
        return PLAN_REVIEW_RUNNING_NOTE.to_string();
    }
    format!("🔍 Review subagent running ({})…", segs.join(" · "))
}

/// Footer note for the card, if any (#155). The running note wins over a
/// stale delta, so the owner never reads a previous review's summary while a
/// new one is mid-flight.
pub(crate) fn plan_review_footer_note(
    plan_kb: PlanKb,
    reviewing: bool,
    running_note: Option<String>,
    delta: Option<String>,
) -> Option<String> {
    // The footer belongs to the EDITING card only. The same renderer draws the
    // Active checklist card (Discard-only) and the None card, and a review
    // delta or a "reviewing…" note left over on either of those would describe
    // a plan state that no longer exists.
    if !matches!(
        plan_kb,
        PlanKb::ApproveDiscard | PlanKb::ReviewingApproveDiscard
    ) {
        return None;
    }
    if reviewing {
        return Some(
            running_note
                .filter(|n| !n.trim().is_empty())
                .unwrap_or_else(|| PLAN_REVIEW_RUNNING_NOTE.to_string()),
        );
    }
    delta.filter(|d| !d.trim().is_empty())
}

/// Append the footer to a rendered card body (#155). Deliberately outside the
/// renderers: both production arms of `refresh_plan_card` call one renderer
/// each, so appending here covers rich and classic alike — without threading a
/// fifth parameter through every renderer and its many test call sites.
///
/// `small` picks the dialect's footnote shape (owner order 2026-09-12, #155):
/// the rich arm passes `true`, so the review footer — live progress while a
/// review runs, or the last review's delta — rides as `<sub>` small text, the
/// same shape the flow chrome footer already uses. The classic HTML arm passes
/// `false`: classic Telegram HTML has no `<sub>` and 400s on the tag, so the
/// note stays plain there.
pub(crate) fn plan_card_with_footer(body: String, footer: Option<&str>, small: bool) -> String {
    let Some(note) = footer.map(str::trim).filter(|n| !n.is_empty()) else {
        return body;
    };
    if small {
        format!("{body}\n\n<sub>{note}</sub>")
    } else {
        format!("{body}\n\n{note}")
    }
}

/// Spawn input for the plan-review worker (#155). Pure so the test asserts the
/// exact contract the production path sends instead of a copy of it.
///
/// The worker's ONE privilege — exemption from the #649 Editing-parent
/// read-only strip, because rewriting the plan `.md` IS its job — is NOT in
/// this JSON (#1075). It travels on the trusted [`ToolExecutionContext`] as
/// `plan_review_worker`, stamped by the Review button's own code path. The
/// reason is the defect itself: this map is `spawn_agent` INPUT, and the tool
/// schema it answers to is authored by the MODEL. A privilege a model can
/// request by emitting a key is not a privilege — it only moves the hole from
/// comparing `label` to reading a boolean.
///
/// The same principle removed `plan_session` (#1319): the plan this worker
/// resolves is derived from the TRUSTED context too — the caller stamps
/// `plan_session_override = Some(session_id)` beside `plan_review_worker`, and
/// `spawn_agent` propagates `plan_session_override.unwrap_or(session_id)`.
/// No session id travels in this JSON, so no model-authored key can point a
/// worker at someone else's plan.
///
/// [`ToolExecutionContext`]: crate::brain::tools::ToolExecutionContext
pub(crate) fn plan_review_spawn_input(brief: String) -> serde_json::Value {
    serde_json::json!({
        "prompt": brief,
        "label": PLAN_REVIEW_LABEL,
        "read_only": false,
        "include_brain": true,
    })
}

/// Spawn input for the implementation-review worker (#234). Pure so the test
/// asserts the exact contract the production path sends. Like the plan-review
/// worker, its plan target is derived from the context, not from this map.
pub(crate) fn review_impl_spawn_input(brief: String) -> serde_json::Value {
    serde_json::json!({
        "prompt": brief,
        "label": REVIEW_IMPL_LABEL,
        "read_only": true,
        "include_brain": true,
    })
}

/// Construct the plan review brief prompt (#155, #256).
pub(crate) fn plan_review_brief(
    md_path: &std::path::Path,
    custom_instructions: Option<&str>,
) -> String {
    let mut brief = format!(
        "You are an adversarial software architecture and plan review agent.\n\
         Your mission is to upgrade the implementation plan in-place to ensure it is concrete, \
         feasible, edge-case hardened, and leaves zero ambiguity for the implementer.\n\
         \n\
         File: {}\n\
         \n\
         ### STEP 1: GROUNDING & CODEBASE VERIFICATION\n\
         1. Read the plan file completely.\n\
         2. Inspect the codebase (using grep, read_file, glob) to verify every referenced file, \
         function, struct, route, and tool exists and matches what the plan assumes.\n\
         3. Use `index_search` with scope=\"rules\" to check codified workspace rules and governance policies.\n\
         4. Use `index_search` with scope=\"files\" to inspect symbol definitions, callers, callees, and dependencies across the code graph.\n\
         5. If the plan assumes a non-existent API or wrong pattern, correct the plan to reflect real codebase ground truth.\n\
         \n\
         ### STEP 2: ELIMINATE AMBIGUITY & UNRESOLVED FORKS\n\
         - Hunt down all instances of \"or\", \"if needed\", \"optional\", \"TBD\", \"might\", \"consider\", or \"investigate later\".\n\
         - Make the concrete technical decision upfront: pick the exact file, exact function, exact type, and exact sequence.\n\
         - Do NOT leave design or scoping choices to the implementer unless strictly dependent on an external third party.\n\
         \n\
         ### STEP 3: ADVERSARIAL EDGE-CASE & FEASIBILITY AUDIT\n\
         - Concurrency & State: Are shared state, locks, and active-turn collisions guarded?\n\
         - Failure Modes: What happens on timeout, network drop, malformed payload, or missing data?\n\
         - Integration Completeness: Are all new modules, callbacks, and routes wired into their dispatch points?\n\
         - Acceptance Criteria: Ensure every step has verifiable, runnable commands and concrete outcomes (not vague prose).\n",
        md_path.display()
    );

    if let Some(custom) = custom_instructions.filter(|c| !c.trim().is_empty()) {
        brief.push_str(&format!(
            "\n### CUSTOM REVIEW STANDARDS & CONVENTIONS\n\
             Apply the following project/profile review directives during your audit:\n\
             {}\n",
            custom.trim()
        ));
    }

    brief.push_str(
        "\n### STEP 4: REWRITE THE PLAN IN PLACE\n\
         Rewrite the plan directly in the plan file ensuring:\n\
         - All edge-cases, concrete decisions, and verified paths are incorporated into the Implementation Steps.\n\
         - Section layout and Layer-2 contract are strictly preserved:\n\
           * `## Context` with single-line `**Problem:** ...`, `**Target state:** ...`, `**Intent:** ...`\n\
           * `## Implementation steps` with numbered items (`1. ...`, `2. ...`).\n\
         - Do not alter the user's high-level goal or remove required deliverables.\n\
         \n\
         ### STEP 5: STRUCTURED REPORT\n\
         End your output with three explicit sections:\n\
         \n\
         SUMMARY:\n\
         <Bullet list of major edge cases, ambiguity fixes, and codebase corrections applied>\n\
         \n\
         OPEN_QUESTIONS:\n\
         <If any major trade-offs, external blockers, or strategic questions require the operator's decision, list them here. If none, write: None>\n\
         \n\
         DELTA: <One concise summary sentence of what was changed>"
    );
    brief
}

/// Construct the implementation review brief prompt (#234, #256).
pub(crate) fn review_impl_brief(
    doc_title: &str,
    doc_checklist: &str,
    md_path: Option<&std::path::Path>,
    custom_instructions: Option<&str>,
) -> String {
    let mut brief = format!(
        "You are an adversarial software implementation audit and verification agent.\n\
         Your mission is to rigorously audit the delivered codebase changes for a completed task plan against ground truth, stated acceptance criteria, and architecture quality standards.\n\
         \n\
         ### COMPLETED PLAN\n\
         Title: {doc_title}\n\
         \n\
         Checklist & Deliverables:\n\
         {doc_checklist}\n"
    );
    if let Some(p) = md_path {
        brief.push_str(&format!("\nArchived Plan File: {}\n", p.display()));
    }
    brief.push_str(
        "\n### STEP 1: CONTEXT & ACCEPTANCE CRITERIA\n\
         1. Inspect the tasks, deliverables, and checkable acceptance criteria above.\n\
         2. Determine the commit range / changed files for this implementation using `git status`, `git log`, and `git diff`.\n\
         3. Use `index_search` with scope=\"rules\" to check codified workspace governance, rules, and security policies.\n\
         4. Use `index_search` with scope=\"files\" to check callers, callees, and impacted symbols across the code graph.\n\
         \n\
         ### STEP 2: CODE & ARCHITECTURE AUDIT\n\
         1. Inspect every modified and created file.\n\
         2. Verify code quality, DRY/modularisation, proper error handling, edge-case hardening, and absence of dead code or debug artifacts.\n\
         3. Check for proper synchronization/concurrency guards where shared state is modified.\n"
    );

    if let Some(custom) = custom_instructions.filter(|c| !c.trim().is_empty()) {
        brief.push_str(&format!(
            "\n### CUSTOM REVIEW STANDARDS & CONVENTIONS\n\
             Audit the codebase against the following project/profile review directives:\n\
             {}\n",
            custom.trim()
        ));
    }

    brief.push_str(
        "\n### STEP 3: TEST & ACCEPTANCE VERIFICATION\n\
         1. Verify unit/integration tests exist covering the new functionality.\n\
         2. Ensure every checkable acceptance criterion from the plan has been verified against real codebase receipts.\n\
         \n\
         ### STEP 4: STRUCTURED REPORT\n\
         Deliver your final findings in rich markdown using the following structure:\n\
         \n\
         ## Implementation Audit Report: <Title>\n\
         \n\
         ### 1. Executive Summary\n\
         - Verdict: [PASS | ISSUES DETECTED | INCOMPLETE]\n\
         - Overview of verified deliverables and scope.\n\
         \n\
         ### 2. Acceptance Criteria Checklist\n\
         | Task | Acceptance Criteria | Verified | Evidence / Notes |\n\
         |---|---|---|---|\n\
         \n\
         ### 3. Code Quality & Architectural Observations\n\
         - DRY & modularisation findings.\n\
         - Concurrency, error handling, and edge cases.\n\
         \n\
         ### 4. Actionable Recommendations\n\
         - Concrete fixes or next steps (or \"None — implementation is clean and ready\")."
    );
    brief
}

/// Child agent id from a `spawn_agent` tool result (#155). The spawn returns
/// `Spawned sub-agent '<label>' with id: <id>`; parse the id rather than
/// treating that acknowledgement as the worker's report — the defect the first
/// attempt shipped.
pub(crate) fn plan_review_agent_id(spawn_output: &str) -> Option<String> {
    let rest = spawn_output.split_once("with id: ")?.1;
    let id = rest.split_whitespace().next().unwrap_or_default();
    (!id.is_empty()).then(|| id.to_string())
}

/// Structured outcome of a finished plan review report.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PlanReviewReport {
    pub(crate) card_delta: String,
    pub(crate) full_summary: Option<String>,
    pub(crate) open_questions: Vec<String>,
}

impl PlanReviewReport {
    pub(crate) fn simple(card_delta: impl Into<String>) -> Self {
        Self {
            card_delta: card_delta.into(),
            full_summary: None,
            open_questions: Vec::new(),
        }
    }

    pub(crate) fn to_findings_markdown(&self) -> String {
        let mut out = String::from("### 🔍 Plan Review Findings\n\n");
        out.push_str(&format!("**Result:** {}\n\n", self.card_delta));
        if let Some(summary) = &self.full_summary {
            out.push_str("#### Summary of Changes\n");
            out.push_str(summary);
            out.push_str("\n\n");
        }
        if !self.open_questions.is_empty() {
            out.push_str("#### ❓ Open Questions for Discussion\n");
            for (i, q) in self.open_questions.iter().enumerate() {
                out.push_str(&format!("{}. {}\n", i + 1, q));
            }
            out.push('\n');
        }
        out
    }
}

/// Clean markdown headings (`### `, `## `), bold/italic (`**`, `__`), and leading list markers to extract clean section key/rest.
fn parse_section_header<'a>(trimmed: &'a str, marker: &str) -> Option<&'a str> {
    // Strip leading markdown heading tokens '#', bullets, asterisks, underscores, spaces, blockquotes
    let candidate = trimmed
        .trim_start_matches(['#', '*', '_', '-', ' ', '>'])
        .trim();

    // Check if candidate starts with the marker (case-insensitive)
    // `candidate` may begin with ANY character (leading markdown tokens were
    // stripped above), so `marker.len()` is a BYTE length that can land inside
    // a multi-byte codepoint (#538 — a 5-byte marker with `'→'` at bytes 4..7
    // panicked the plan-card update task). `.get()` yields `None` instead of
    // panicking, and a candidate that cannot be split at `marker.len()` cannot
    // start with the ASCII marker either, so the semantics are unchanged.
    if candidate.len() >= marker.len()
        && candidate
            .get(..marker.len())
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case(marker))
        && match candidate.as_bytes().get(marker.len()) {
            None => true,
            Some(b) => matches!(b, b':' | b'*' | b'_' | b' ' | b'-' | b'#'),
        }
    {
        let rest = candidate[marker.len()..].trim();
        let rest = rest.trim_matches(['*', '_', ':', ' ']).trim();
        Some(rest)
    } else {
        None
    }
}

/// Parse a review worker's full output into card delta, full summary, and open questions.
pub(crate) fn parse_plan_review_report(report: Option<&str>) -> PlanReviewReport {
    let Some(report) = report else {
        return PlanReviewReport::simple("✨ Review finished but returned no report.");
    };

    let mut open_questions = Vec::new();
    let mut in_open_questions = false;
    let mut summary_lines = Vec::new();
    let mut in_summary = false;
    let mut delta_line = None;
    let mut in_delta = false;

    for line in report.lines() {
        let trimmed = line.trim();

        if let Some(d) = parse_section_header(trimmed, "DELTA") {
            in_summary = false;
            in_open_questions = false;
            let clean = d.trim_start_matches(['>', '-', '*', '•', ' ']).trim();
            let clean = clean.trim_matches(['*', '_', ' ']).trim();
            if !clean.is_empty() {
                delta_line = Some(clean.to_string());
                in_delta = false;
            } else {
                in_delta = true;
            }
        } else if let Some(rest) = parse_section_header(trimmed, "OPEN_QUESTIONS")
            .or_else(|| parse_section_header(trimmed, "OPEN QUESTIONS"))
        {
            in_open_questions = true;
            in_summary = false;
            in_delta = false;
            if !rest.is_empty() {
                open_questions.push(rest.to_string());
            }
        } else if let Some(rest) = parse_section_header(trimmed, "SUMMARY") {
            in_summary = true;
            in_open_questions = false;
            in_delta = false;
            if !rest.is_empty() {
                summary_lines.push(rest.to_string());
            }
        } else if in_delta {
            if parse_section_header(trimmed, "SUMMARY").is_some()
                || parse_section_header(trimmed, "OPEN_QUESTIONS").is_some()
                || parse_section_header(trimmed, "OPEN QUESTIONS").is_some()
                || (trimmed.starts_with('#') && !trimmed.starts_with("### ?"))
            {
                in_delta = false;
            } else if !trimmed.is_empty() {
                let clean = trimmed.trim_start_matches(['>', '-', '*', '•', ' ']).trim();
                let clean = clean.trim_matches(['*', '_', ' ']).trim();
                if !clean.is_empty() {
                    delta_line = Some(clean.to_string());
                    in_delta = false;
                }
            }
        } else if in_open_questions {
            // Check if we hit another markdown section header
            if parse_section_header(trimmed, "DELTA").is_some()
                || parse_section_header(trimmed, "SUMMARY").is_some()
                || (trimmed.starts_with('#') && !trimmed.starts_with("### ?"))
            {
                in_open_questions = false;
            } else if trimmed.starts_with('-')
                || trimmed.starts_with('*')
                || trimmed.starts_with("•")
            {
                let q = trimmed.trim_start_matches(['-', '*', '•', ' ']).trim();
                if !q.is_empty() {
                    open_questions.push(q.to_string());
                }
            } else if !trimmed.is_empty() && trimmed.starts_with(|c: char| c.is_ascii_digit()) {
                let q = trimmed
                    .trim_start_matches(|c: char| {
                        c.is_ascii_digit() || c == '.' || c == ')' || c == ' '
                    })
                    .trim();
                if !q.is_empty() {
                    open_questions.push(q.to_string());
                }
            }
        } else if in_summary {
            if parse_section_header(trimmed, "DELTA").is_some()
                || parse_section_header(trimmed, "OPEN_QUESTIONS").is_some()
                || parse_section_header(trimmed, "OPEN QUESTIONS").is_some()
                || trimmed.starts_with('#')
            {
                in_summary = false;
            } else if !trimmed.is_empty() {
                summary_lines.push(trimmed.to_string());
            }
        }
    }

    let card_delta = match delta_line {
        Some(s) => format!("✨ Review: {}", clamp_review_delta(&s)),
        None => {
            if !summary_lines.is_empty() {
                format!("✨ Review: {}", clamp_review_delta(&summary_lines[0]))
            } else {
                "✨ Review finished (no summary line returned).".to_string()
            }
        }
    };

    let full_summary = if !summary_lines.is_empty() {
        Some(summary_lines.join("\n"))
    } else {
        None
    };

    PlanReviewReport {
        card_delta,
        full_summary,
        open_questions,
    }
}

/// One-line card delta from a finished review's report (#155). Reads the
/// worker's own `DELTA:` line; falls back to a status line so the card always
/// says something true about what happened.
#[cfg(test)]
pub(crate) fn plan_review_delta(report: Option<&str>) -> String {
    parse_plan_review_report(report).card_delta
}

/// Clamp a review summary to the footer budget, marking the cut with an
/// ellipsis — a silently shortened sentence reads as a complete one, and the
/// owner would never know the worker had more to say.
fn clamp_review_delta(s: &str) -> String {
    let cut = truncate_chars(s, PLAN_REVIEW_DELTA_CAP);
    if cut.len() == s.len() {
        s.to_string()
    } else {
        format!("{cut}…")
    }
}

/// #1174: report a plan card whose body carries a mermaid FAILURE block.
///
/// A reply's degraded fence already reaches the model through #982, but a plan
/// card is rendered from STORED plan state on a refresh cadence — possibly
/// outside any model turn — so the correction has to be a QUEUED turn rather
/// than a nudge appended to a reply in flight.
///
/// The consumer is the ONE shared post-delivery latch
/// ([`TelegramState::try_spend_image_reentry`]), the same one the image, file
/// and mermaid-delivery legs spend: it is per-session and re-armed on the
/// user's next message, so a ~5-minute card refresh cadence cannot spam — at
/// most one nudge per user turn, however long a broken diagram survives on the
/// card. The `warn!` fires regardless of the latch, so the event stays
/// measurable in the log even when the turn's one correction was already spent
/// elsewhere.
///
/// Called only when the card is about to be delivered with a CHANGED
/// signature: a sig-skip stays a skip, so one distinct card body reports once.
pub(crate) fn report_plan_card_mermaid_failures(
    state: &TelegramState,
    session_id: Uuid,
    failures: &[String],
) {
    if failures.is_empty() {
        return;
    }
    tracing::warn!(
        "Telegram plan card: {} mermaid diagram(s) shipped as a failure block in the \
         card body: {}",
        failures.len(),
        failures.join(" | ")
    );
    if state.try_spend_image_reentry(session_id) {
        let nudge = crate::brain::agent::service::nudge::mermaid_plan_card_failure_nudge(failures);
        tracing::info!(
            "Telegram: post-delivery mermaid re-entry queued for session {session_id} \
             ({} failed diagram(s) in the plan card)",
            failures.len()
        );
        state.enqueue_detached_result(
            session_id,
            crate::brain::agent::QueuedUserMessage::system(
                nudge,
                format!(
                    "📐 {} diagram(s) in the plan card could not be rendered — asking \
                     the model to update the plan document",
                    failures.len()
                ),
            ),
        );
    } else {
        tracing::info!(
            "Telegram: post-delivery mermaid re-entry latch already spent for session \
             {session_id}; notice only"
        );
    }
}

/// Create or update the session's plan card to reflect the live plan state,
/// carrying `plan_kb`. Removes the card when the plan is gone.
///
/// When `rich_messages` is enabled, the card is sent via `sendRichMessage`
/// (32K char limit, native `<details><summary>` collapsibles). On any rich
/// API failure, falls back to the classic HTML `sendMessage` path (4096 chars,
/// `<blockquote expandable>`).
///
/// Returns whether this refresh actually dealt with the card. `false` means the
/// suppression gate (#814 flood control) skipped the whole call before any read
/// or API work — the card still shows its previous state. A caller that records
/// "the card now shows X" must not do so on a `false`: it would mark content
/// rendered that was never sent, and the next refresh carrying that same
/// content would then skip (#187 D3). Every other exit reports `true`, because
/// each one either landed the content or handed it to the governor, which is
/// the authority on landing it.
pub(crate) async fn refresh_plan_card(
    bot: &Bot,
    chat: ChatId,
    thread_id: Option<ThreadId>,
    state: &Arc<TelegramState>,
    agent: &AgentService,
    session_id: Uuid,
    plan_kb: PlanKb,
) -> bool {
    // Telegram asked us to wait. The card is chrome, so skipping an update
    // beats renewing the flood-control window on every refresh (#814).
    // Checked BEFORE taking the lock, so a throttled session releases waiters
    // immediately instead of queueing them behind a write that will not happen.
    if state.plan_card_suppressed(session_id).await {
        return false;
    }

    // Serialise everything below (#822). The sequence is check-whether-a-card-
    // is-tracked, decide edit-or-post, record the id — and with nothing held
    // across it two concurrent refreshes both saw no card, both posted, and the
    // second id overwrote the first. The loser was left visible in the chat but
    // untracked, so it could never be edited or deleted again.
    //
    // Held across the API calls, not just the map reads: releasing before the
    // create is exactly what leaves the window open.
    let card_lock = state.plan_card_lock(session_id).await;
    let _guard = card_lock.lock().await;
    // #506: the `state` slot is taken briefly around the plan reads so the card
    // can never render a plan a concurrent mutation is midway through
    // replacing. Released immediately — it is the `card` slot, not this one,
    // that is held across the Telegram API calls below, so plan mutation never
    // queues behind Telegram latency (design 1.4, option (b)).
    let (json_title, checklist, prose) = {
        let state_lock = crate::utils::plan_files::plan_state_lock(session_id);
        let _state_guard = state_lock.lock().await;
        let (json_title, checklist) = load_plan_sections(session_id).await;
        let prose = load_plan_prose(session_id).await;
        (json_title, checklist, prose)
    };
    // #155 D2: the title normally comes from the plan JSON, and the `.md` H1 is
    // stripped out of the prose by design, so nothing else supplies one. When
    // the JSON is gone but the `.md` survives — a reviewer rewrite after a
    // discard, or a hand-authored plan — the card lost its `📋` header
    // entirely. Fall back to that H1.
    let title = match json_title {
        Some(t) => Some(t),
        None => super::flow_chrome::load_plan_md_title(session_id).await,
    };
    // Goal scoping (owner rule 2026-09-03, #84): a completed goal belongs to
    // the plan it was set under and renders only in the finalize chrome's ✅
    // card. The live card drops `completed` rows — the row survives in
    // goal_state after the turn-end judge marks it done, and without this
    // filter every NEWLY primed plan's card re-rendered the old goal text
    // (live instance: session 2fae1230, 2026-09-03). The flow path keeps its
    // own turn-local retained_goal guard for same-turn sighting.
    let goal = if checklist.is_some() {
        load_goal_section(agent, session_id)
            .await
            .filter(|g| !g.completed)
    } else {
        None
    };
    let use_rich = Config::current().channels.telegram.rich_messages;

    // #155: a plan review in flight grays the Review button and explains
    // itself in the footer; a finished review leaves its one-line delta there.
    let reviewing = state.is_plan_reviewing(session_id).await;
    let running_note = state.plan_review_running_note(session_id).await;
    let delta = state.plan_review_delta(session_id).await;
    let plan_kb = plan_review_effective_kb(plan_kb, reviewing);
    let footer_note = plan_review_footer_note(plan_kb, reviewing, running_note, delta);

    // Set when no bounded rich card can be sent — the design's required
    // sections alone outgrow `RICH_CARD_CEILING` (#649), or the assembled body
    // still measured over it (#1110 step 4): the classic arm must then ADMIT
    // the trim.
    let mut rich_card_skipped = false;

    // Try rich path first when enabled: sendRichMessage (32K) as the
    // markdown+media dialect (#134 family) — raw markdown prose with inline
    // details/summary collapsibles (probe-proven, 2026-09-10) and rendered
    // mermaid diagrams riding the media array instead of a bare HTML string
    // that drops every diagram (the defect HQ's card exposed). The assembled
    // body resolves through `resolve_markdown_media_reporting` exactly ONCE, so
    // diagN numbering is stable per body and a degraded fence is reported once
    // per distinct card (#1174).
    //
    // The body is assembled FIRST and measured against `RICH_CARD_CEILING`
    // before a single API call: an oversized card is then a decision taken
    // here (skip the rich send, ship a card that says so) instead of a
    // rejection discovered afterwards (#1110 step 4).
    // #649: the rich send uses the BOUNDED renderer. The card is a summary of
    // the design document, not a copy of it: `## Context` and
    // `## Implementation steps` render whole whenever they fit
    // `RICH_CARD_CEILING`, optional detail is trimmed with its omission marker
    // and a pointer to the document, and a design whose required sections alone
    // exceed the ceiling still ships RICH — a proportional summary of both with
    // every cut marked (#649 follow-up). Before that, such a design was
    // assembled in full and thrown away by the verdict, so a 338,887-char design
    // (measured) always lost the rich arm entirely.
    // #649: measure-and-shrink at the ONLY place the true body exists.
    // The bounded planner sizes prose against the RAW markdown it renders, but
    // the assembled body the API receives is that markdown AFTER media
    // substitution and the #155 footer. Measured on a 42-section design: the
    // planner converged at 32,512 chars (inside the ceiling) while the
    // assembled body measured 33,536 — so the verdict below refused a card the
    // planner had sized to fit and fell back to the classic arm. That is
    // exactly the degradation #649 exists to remove, so re-render with the
    // measured overage reserved until the assembled body fits.
    let mut rich_reserve = 0usize;
    let mut rich_assembled = None;
    let mut saw_card = false;
    for pass in 0..4 {
        let rich_card = if use_rich {
            render_plan_card_markdown_bounded(
                title.as_deref(),
                checklist.as_deref(),
                prose.as_deref(),
                goal.as_ref(),
                rich_reserve,
            )
            .await
        } else {
            BoundedRichCard::Empty
        };
        let md = match rich_card {
            BoundedRichCard::Card(md) => md,
            BoundedRichCard::Overflow => {
                rich_card_skipped = true;
                break;
            }
            BoundedRichCard::Empty => break,
        };
        saw_card = true;
        let (rich_md, media, failures) =
            super::rich::mermaid::resolve_markdown_media_reporting(&md).await;
        // Route through the SHARED media-aware entry (#334): it runs the image
        // shield against THIS card's resolved media, so the `tg://photo?id=diagN`
        // refs the resolver just created keep resolving while genuine orphans are
        // neutralized.
        let rich_md = super::rich::normalize_rich_markdown_with_media(&rich_md, &media);
        // #155 footer rides the body, so it lands inside the signature below —
        // a footer-only change (review started, or a new delta) must re-render.
        let rich_md = plan_card_with_footer(rich_md, footer_note.as_deref(), true);
        // The SAME verdict the send path trusts, so the loop and the send can
        // never disagree about what "fits" means.
        match rich_card_verdict(&rich_md) {
            RichCardVerdict::Fits => {
                tracing::debug!(
                    "Telegram plan card: assembled rich body {} chars fits the \
                     {RICH_CARD_CEILING} ceiling (pass {pass}, reserve {rich_reserve})",
                    rich_md.chars().count()
                );
                rich_assembled = Some((rich_md, media, failures));
                break;
            }
            RichCardVerdict::TooLong { overage } => {
                // The omission markers grow with each cut, so take the measured
                // overage plus a margin off the next budget.
                tracing::debug!(
                    "Telegram plan card: assembled rich body is {overage} chars over \
                     the {RICH_CARD_CEILING} ceiling (pass {pass}) — re-rendering \
                     with {rich_reserve} chars reserved"
                );
                rich_reserve = rich_reserve.saturating_add(overage + 256);
            }
        }
    }
    if saw_card && rich_assembled.is_none() {
        // Every pass overshot even after reserving. The classic arm must ADMIT
        // the trim rather than silently shipping a plain card (#1110 step 4).
        tracing::warn!(
            "Telegram plan card: assembled rich body still over the \
             {RICH_CARD_CEILING} ceiling after 4 reserve passes (reserve \
             {rich_reserve}) — falling back to the trimmed classic card"
        );
        rich_card_skipped = true;
    }
    if let Some((rich_md, media, failures)) = rich_assembled {
        // `rich_assembled` is only ever set on a `Fits` verdict above, so this
        // guard is belt-and-braces: it keeps the classic arm reachable if a
        // future arm stores a body the verdict has not blessed (#649).
        let verdict = rich_card_verdict(&rich_md);
        if verdict == RichCardVerdict::Fits {
            let kb_val = plan_kb
                .keyboard()
                .and_then(|m| serde_json::to_value(m).ok());
            // Sig covers the media array too: identical prose with a changed
            // diagram (re-render bytes/url) must not sig-skip.
            let rich_sig = format!(
                "richmd:{rich_md}\u{1}{:?}\u{1}{plan_kb:?}",
                media
                    .iter()
                    .map(|m| (
                        m.id.clone(),
                        m.url.clone(),
                        m.bytes.as_ref().map(|b| b.len())
                    ))
                    .collect::<Vec<_>>()
            );
            // #1174: a fence that degraded to a failure block is reported ONCE
            // per distinct card. `failures` is deliberately NOT folded into
            // `rich_sig`: a sig-skip must stay a skip, so the report sits
            // AFTER the comparison and the first render of a card's content
            // owns it. The shared post-delivery latch bounds the rest — one
            // nudge per user turn, however many refreshes a broken diagram
            // survives on the card's refresh cadence.
            let tracked = state.plan_card(session_id).await;
            if let Some((_, last_sig)) = &tracked
                && *last_sig == rich_sig
            {
                return true;
            }
            // Report AFTER the sig-skip above, so a card whose content is
            // unchanged never re-reports. A `None` tracked card means the
            // content is NEW either way (a card being re-created, or this
            // session's first rich render), so the report is owed.
            report_plan_card_mermaid_failures(state, session_id, &failures);
            if let Some((mid, _)) = tracked {
                // G2 flood governor (#1211): plan-card refreshes are FINAL class —
                // never dropped. When the edit bucket is empty the payload queues
                // latest-wins and the governor's drainer lands it on refill; the
                // tracked signature is saved now so identical later refreshes skip
                // (a permanently failed queue drain self-heals on the next
                // differing-content plan change). Media and keyboard ride the
                // queued final via EditPayload::rich_markdown_media (owner law: extend,
                // never bypass the governor, #155, #254).
                let admitted = super::governor::edit_admission(
                    bot,
                    chat,
                    mid,
                    super::governor::EditClass::Final,
                    super::governor::EditPayload::rich_markdown_media(
                        rich_md.clone(),
                        media.clone(),
                        kb_val.clone(),
                    ),
                )
                .await;
                if !admitted {
                    state
                        .set_plan_card(session_id, chat, thread_id, mid, rich_sig)
                        .await;
                    return true;
                }
                match super::rich::api::edit_rich_markdown_media(
                    bot.api_url().as_str(),
                    bot.token(),
                    chat.0,
                    mid.0,
                    &rich_md,
                    &media,
                    kb_val.as_ref(),
                    "turn",
                    "-",
                )
                .await
                {
                    Ok(()) => {
                        state
                            .set_plan_card(session_id, chat, thread_id, mid, rich_sig)
                            .await;
                        return true;
                    }
                    Err(e) => {
                        let outcome = handle_edit_failure(
                            &e.to_string(),
                            state,
                            session_id,
                            chat,
                            thread_id,
                            &rich_sig,
                            mid,
                        )
                        .await;
                        match outcome {
                            EditOutcome::Saved | EditOutcome::Suppressed => return true,
                            EditOutcome::Gone => { /* fall through to create */ }
                            EditOutcome::Preserved => {
                                // The message still exists — retry it in place with
                                // the classic HTML dialect instead of dropping the
                                // tracked id and posting a duplicate card (#290).
                                if edit_plan_card_html_in_place(
                                    bot,
                                    chat,
                                    thread_id,
                                    state,
                                    session_id,
                                    title.as_deref(),
                                    checklist.as_deref(),
                                    prose.as_deref(),
                                    goal.as_ref(),
                                    footer_note.as_deref(),
                                    plan_kb,
                                    mid,
                                )
                                .await
                                {
                                    return true;
                                }
                                // In-place edit reported the message genuinely gone:
                                // recreate via the rich API below.
                            }
                        }
                    }
                }
            }
            // No live card or edit failed: create fresh via rich API.
            // G3 send pacing (#1211): a fresh card is a full message post.
            super::governor::pace_send(chat).await;
            match super::rich::api::send_rich_markdown_media_target_id(
                bot.api_url().as_str(),
                bot.token(),
                chat.0,
                thread_id,
                None,
                &rich_md,
                &media,
                kb_val.as_ref(),
                "turn",
                "-",
            )
            .await
            {
                Ok(mid) => {
                    state
                        .set_plan_card(session_id, chat, thread_id, MessageId(mid), rich_sig)
                        .await;
                    return true;
                }
                Err(e) => {
                    tracing::warn!("Rich plan card create failed: {e} — falling back to HTML");
                }
            }
        } else {
            // Unreachable today (`rich_assembled` is only set on a `Fits`
            // verdict). If a future arm ever stores a body the verdict has not
            // blessed, the classic arm must ADMIT the trim rather than ship a
            // plain card silently (#1110 step 4).
            tracing::warn!(
                "Telegram plan card: assembled rich body failed its own verdict \
                 guard — falling back to the trimmed classic card (#649)"
            );
            rich_card_skipped = true;
        }
    }

    // Classic HTML path (sendMessage, 4096 chars, <blockquote expandable>).
    //
    // When the rich card was skipped for size (#1110), the fallback is the
    // DEGRADED card: same prose policy, plus a final line telling the reader the
    // design continues in the plan document. A silent fallback was the defect.
    let classic = if rich_card_skipped {
        render_plan_card_html_trim_notice(
            title.as_deref(),
            checklist.as_deref(),
            prose.as_deref(),
            goal.as_ref(),
        )
        .await
    } else {
        render_plan_card_html_wire(
            title.as_deref(),
            checklist.as_deref(),
            prose.as_deref(),
            goal.as_ref(),
        )
        .await
    };
    let Some(html) = classic else {
        // No live plan. If THIS settle just archived the plan, the completion
        // arrived on a path that didn't run the handler settle gate (a
        // flood-delayed settle via resume.rs/stream_loop drives refresh_plan_card
        // directly). Finalize the completed card and re-stick it to the bottom
        // instead of silently deleting it (#1231). Otherwise it's a genuine
        // plan-gone/discard removal.
        if crate::utils::plan_files::peek_plan_just_archived(session_id).await {
            // Finalize consumes the flag itself once the notice lands (#16);
            // a failed finalize leaves it in place for the next settle's retry.
            finalize_plan_card_locked(bot, chat, thread_id, state, session_id).await;
        } else {
            remove_plan_card_locked(bot, chat, state, session_id).await;
        }
        return true;
    };
    // #155: footer rides the body, so it lands inside `signature` below — a
    // footer-only change (review started, or a new delta) must re-render.
    let html = plan_card_with_footer(html, footer_note.as_deref(), false);
    let kb = plan_kb.keyboard();
    let signature = format!("{html}\u{1}{plan_kb:?}");

    if let Some((mid, last_sig)) = state.plan_card(session_id).await {
        if last_sig == signature {
            return true;
        }
        // G2 flood governor (#1211): same FINAL contract as the rich path —
        // queue latest-wins when the edit bucket is empty, never drop.
        let kb_val = kb.as_ref().and_then(|k| serde_json::to_value(k).ok());
        let admitted = super::governor::edit_admission(
            bot,
            chat,
            mid,
            super::governor::EditClass::Final,
            super::governor::EditPayload::classic_html_kb(html.clone(), kb_val),
        )
        .await;
        if !admitted {
            state
                .set_plan_card(session_id, chat, thread_id, mid, signature)
                .await;
            return true;
        }
        let mut req = bot
            .edit_message_text(chat, mid, html.clone())
            .parse_mode(ParseMode::Html);
        if let Some(ref k) = kb {
            req = req.reply_markup(k.clone());
        }
        match req.await {
            Ok(_) => {
                state
                    .set_plan_card(session_id, chat, thread_id, mid, signature)
                    .await;
                return true;
            }
            Err(e) => {
                let outcome = handle_edit_failure(
                    &e.to_string(),
                    state,
                    session_id,
                    chat,
                    thread_id,
                    &signature,
                    mid,
                )
                .await;
                match outcome {
                    // Preserved: the message is still there but the edit was
                    // rejected for a non-fatal reason — keep tracking it and
                    // skip the fresh post so no duplicate card appears (#290).
                    EditOutcome::Saved | EditOutcome::Suppressed | EditOutcome::Preserved => {
                        return true;
                    }
                    EditOutcome::Gone => { /* fall through to create */ }
                }
            }
        }
    }

    // No live card (or it was unusable): post a fresh one at the bottom.
    // G3 send pacing (#1211): a fresh card is a full message post.
    super::governor::pace_send(chat).await;
    let mut req = message_in_thread(bot, chat, thread_id, html).parse_mode(ParseMode::Html);
    if let Some(ref k) = kb {
        req = req.reply_markup(k.clone());
    }
    match req.await {
        Ok(m) => {
            state
                .set_plan_card(session_id, chat, thread_id, m.id, signature)
                .await
        }
        Err(e) => {
            handle_create_failure(&e.to_string(), state, session_id, chat).await;
        }
    }
    true
}

/// Delete the session's plan card and stop tracking it. Used both as terminal
/// removal (discard / plan gone) and — followed by a later [`refresh_plan_card`]
/// — as a re-stick so the next card posts fresh at the bottom of the
/// conversation, keeping exactly one card visible as it follows the turns down.
/// Completed-plan finalization (#1158, #1231): when a turn settles right after
/// the session's plan was archived, turn the card into its completed form and
/// RE-STICK IT TO THE BOTTOM of the thread: ✅ header, final checklist, keyboard
/// stripped (explicit EMPTY `inline_keyboard`; omitting `reply_markup` leaves
/// stale buttons attached per Bot API semantics), footer noting the archive.
/// The buried tracked card is deleted and a fresh completed card is posted at
/// the conversation's current position, so the finished plan lands where the
/// user is reading, not far up in history.
///
/// Flood-safe: the fresh card is posted FIRST (paced through G3); only if the
/// post fails do we fall back to editing the tracked card in place, so the
/// completed form is never lost on a flood-controlled settle. A successful
/// post then deletes the old card best-effort — a delete failure leaves the
/// stale card visible, never a duplicate (the new one is what users see).
///
/// One-shot (#809 lesson): success UNTRACKS the card, so no later refresh or
/// restart ever re-renders an archived plan as live. The "just archived THIS
/// settle" stamp is a durable flag; tool_loop archives at EVERY settling
/// plan-turn, so without that stamp a later settle would wrongly finalize an
/// unrelated archive forever.
///
/// Outcome-gated consumption (#16): finalize itself consumes the flag — but
/// only AFTER the completed card's post/edit is confirmed landed (or is
/// terminally impossible). A failed finalize leaves the flag in place, so
/// the NEXT settle retries instead of losing the completion notice forever.
/// Pre-#16 the gate site consumed the flag BEFORE calling finalize; when a
/// G3 pacing hold aborted the settle mid-await, finalize died before any API
/// call and any failure branch — zero logs, flag gone, notice lost. Returns
/// `true` when the notice landed or was terminally settled, `false` when the
/// flag was kept for retry.
pub(crate) async fn finalize_plan_card(
    bot: &Bot,
    chat: ChatId,
    thread_id: Option<ThreadId>,
    state: &Arc<TelegramState>,
    session_id: Uuid,
) -> bool {
    // Same lock discipline as refresh/remove (#822): held across API calls.
    let card_lock = state.plan_card_lock(session_id).await;
    let _guard = card_lock.lock().await;
    finalize_plan_card_locked(bot, chat, thread_id, state, session_id).await
}

/// Drop-guard WARN for a mid-flight finalize abort (#16): when the settle
/// task is cancelled while finalize awaits (the G3 pacing hold never
/// resolving before the settle context drops was the 2026-08-28 incident),
/// the future is dropped and NO code below the await runs — the abort was
/// forensic-silent. Drop is the one hook that still fires; a normal exit
/// disarms the guard first.
struct FinalizeAbortGuard {
    session_id: Uuid,
    armed: bool,
}

impl Drop for FinalizeAbortGuard {
    fn drop(&mut self) {
        if self.armed {
            tracing::warn!(
                "Telegram plan card finalize aborted mid-flight for session {} \
                 (task cancelled while awaiting — e.g. unresolved G3 pacing hold); \
                 just-archived flag retained, next settle retries",
                self.session_id
            );
        }
    }
}

/// Finalization body, for callers already holding the per-session card lock.
///
/// `refresh_plan_card` runs the same lock and, on its no-live-plan path (the
/// plan was just archived there), finalizes instead of deleting — calling the
/// lock-taking `finalize_plan_card` from inside that locked scope would
/// deadlock (the lock is not reentrant; same split as
/// `remove_plan_card_locked`).
async fn finalize_plan_card_locked(
    bot: &Bot,
    chat: ChatId,
    thread_id: Option<ThreadId>,
    state: &Arc<TelegramState>,
    session_id: Uuid,
) -> bool {
    let Some((_mid, _sig)) = state.plan_card(session_id).await else {
        // Nothing tracked: finalized once already, or never posted (card
        // tracking is in-memory — a restart empties it). Either way
        // deliberately NOT reposting is what kills resurrection. Consume
        // the flag (#16) so a stale stamp cannot gate every later settle.
        // Logged (#16 round 2): this consume drops the completion notice
        // permanently — it must never be forensic-silent again.
        tracing::warn!(
            "Telegram plan card finalize for session {session_id}: no tracked \
             card (already finalized or never posted) — consuming just-archived \
             flag, completion notice NOT posted"
        );
        crate::utils::plan_files::take_plan_just_archived(session_id).await;
        return true;
    };
    let Some(doc) = crate::utils::plan_files::latest_archived_plan(session_id).await else {
        // No archived document to render from: terminal, consume (#16).
        // Logged (#16 round 2): the stem-drift bug routed EVERY finalize
        // through this branch (reader prefix never matched the dot-less
        // archive names) — it must never be forensic-silent again.
        tracing::warn!(
            "Telegram plan card finalize for session {session_id}: no archived \
             plan document found — consuming just-archived flag, completion \
             notice NOT posted"
        );
        crate::utils::plan_files::take_plan_just_archived(session_id).await;
        return true;
    };
    // #16: armed across every await below; a normal exit disarms it. If the
    // enclosing task is cancelled mid-await instead, its Drop logs the abort
    // the old code never could.
    let mut abort_guard = FinalizeAbortGuard {
        session_id,
        armed: true,
    };
    let (title, checklist) = super::flow_chrome::plan_document_sections(&doc);
    let plan_kb = super::flow_chrome::PlanKb::CompletedReview;
    let empty_kb = plan_kb
        .keyboard()
        .and_then(|m| serde_json::to_value(m).ok())
        .unwrap_or_else(|| serde_json::json!({ "inline_keyboard": [] }));

    let use_rich = Config::current().channels.telegram.rich_messages;

    // Completed forms, mirrored dual-path as in refresh_plan_card. The rich
    // form rides the markdown dialect now (#134 family) — checklist-only
    // body, no media; the ✅/notice chrome is markdown-bold + plain italic.
    let rich = if use_rich {
        render_plan_card_markdown(title.as_deref(), checklist.as_deref(), None, None)
            .await
            .map(|mut r| {
                r = r.replacen("📋", "✅", 1);
                r.push_str("\n*Plan completed and archived.*");
                r
            })
    } else {
        None
    };
    let mut html = render_plan_card_html(title.as_deref(), checklist.as_deref(), None, None)
        .await
        .unwrap_or_else(|| "<b>Plan</b>".to_string());
    html = html.replacen("📋", "✅", 1);
    html.push_str("\n<i>Plan completed and archived.</i>");

    // Restick-to-bottom (#1231): post the completed card fresh at the bottom
    // FIRST, so a post failure can fall back to the card already present — the
    // completed form is never lost.
    let mut posted: Option<MessageId> = None;
    if use_rich && let Some(rich) = &rich {
        // G3 send pacing (#1211): a fresh card is a full message post.
        super::governor::pace_send(chat).await;
        match super::rich::api::send_rich_markdown_media_target_id(
            bot.api_url().as_str(),
            bot.token(),
            chat.0,
            thread_id,
            None,
            rich,
            &[],
            Some(&empty_kb),
            "turn",
            "-",
        )
        .await
        {
            Ok(mid) => posted = Some(MessageId(mid)),
            Err(e) => tracing::warn!("Telegram plan card rich restick failed: {e}"),
        }
    }
    if posted.is_none() {
        // G3 send pacing (#1211): a fresh card is a full message post.
        super::governor::pace_send(chat).await;
        let mut req =
            message_in_thread(bot, chat, thread_id, html.clone()).parse_mode(ParseMode::Html);
        if let Some(markup) = plan_kb.keyboard() {
            req = req.reply_markup(markup);
        }
        match req.await {
            Ok(m) => posted = Some(m.id),
            Err(e) => tracing::warn!("Telegram plan card restick post failed: {e}"),
        }
    }

    match posted {
        Some(new_mid) => {
            // The fresh completed card is at the bottom: the completion
            // notice has LANDED — consume the flag now, not before (#16).
            crate::utils::plan_files::take_plan_just_archived(session_id).await;
            tracing::info!(
                "Telegram plan card finalized for session {session_id}: \
                 completed card posted ({new_mid:?})"
            );
            // Delete the buried tracked card best-effort; a delete failure
            // leaves a stale card visible, never a duplicate. Both outcomes
            // are logged — a vanished card must stay forensic (#16).
            if let Some((mid, _)) = state.plan_card(session_id).await
                && new_mid != mid
            {
                super::telemetry::log_request(
                    "system",
                    "plan card restick",
                    &session_id.to_string(),
                    "delete",
                    "deleteMessage",
                    chat.0,
                    None,
                    Some(i64::from(mid.0)),
                );
                match bot.delete_message(chat, mid).await {
                    Ok(_) => {
                        tracing::info!("Telegram plan card restick deleted stale card ({mid:?})")
                    }
                    Err(e) => {
                        tracing::warn!("Telegram plan card restick delete failed ({mid:?}): {e}")
                    }
                }
            }
            state.take_plan_card(session_id).await;
            abort_guard.armed = false;
            true
        }
        None => {
            // Post failed (flood/API): fall back to editing the tracked card
            // in place so the completed form is still shown.
            let Some((mid, _)) = state.plan_card(session_id).await else {
                // Tracked card vanished mid-finalize: nothing left to edit,
                // and reposting from here would resurrect a deliberately
                // removed card. Terminal — consume the flag (#16). Logged
                // (#16 round 2): a vanished card plus a dropped notice must
                // stay forensic.
                tracing::warn!(
                    "Telegram plan card finalize for session {session_id}: \
                     tracked card vanished mid-finalize — consuming \
                     just-archived flag, completion notice NOT posted"
                );
                crate::utils::plan_files::take_plan_just_archived(session_id).await;
                abort_guard.armed = false;
                return true;
            };
            let mut edited = false;
            if use_rich && let Some(rich) = &rich {
                match super::rich::api::edit_rich_markdown_media(
                    bot.api_url().as_str(),
                    bot.token(),
                    chat.0,
                    mid.0,
                    rich,
                    &[],
                    Some(&empty_kb),
                    "turn",
                    "-",
                )
                .await
                {
                    Ok(()) => edited = true,
                    Err(e) => tracing::warn!(
                        "Telegram plan card rich finalize edit failed ({mid:?}): {e}"
                    ),
                }
            }
            if !edited {
                let mut req = bot
                    .edit_message_text(chat, mid, html.clone())
                    .parse_mode(teloxide::types::ParseMode::Html);
                if let Some(markup) = plan_kb.keyboard() {
                    req = req.reply_markup(markup);
                }
                match req.await {
                    Ok(_) => edited = true,
                    Err(e) => {
                        tracing::warn!("Telegram plan card finalize edit failed ({mid:?}): {e}")
                    }
                }
            }
            abort_guard.armed = false;
            if edited {
                // In-place edit LANDED: the completion notice is visible —
                // consume the flag and untrack (#16).
                crate::utils::plan_files::take_plan_just_archived(session_id).await;
                tracing::info!(
                    "Telegram plan card finalized in place ({mid:?}) for session \
                     {session_id} after post failure"
                );
                state.take_plan_card(session_id).await;
                true
            } else {
                // Post AND edit failed: keep the flag so the NEXT settle
                // retries finalize (#16). The stamp is durable; this WARN is
                // the visible retry trail until one lands.
                tracing::warn!(
                    "Telegram plan card finalize FAILED for session {session_id} \
                     (post + edit both failed) — just-archived flag retained, \
                     next settle retries"
                );
                false
            }
        }
    }
}

pub(crate) async fn remove_plan_card(
    bot: &Bot,
    chat: ChatId,
    state: &Arc<TelegramState>,
    session_id: Uuid,
) {
    // Same lock as refresh (#822). Removal clears tracking, so a refresh
    // interleaving here is guaranteed to see no card and post one, which is
    // the widest form of the race.
    //
    // Callers that ALREADY hold the lock must use remove_plan_card_locked
    // instead: the lock is not reentrant, so re-acquiring it deadlocks.
    let card_lock = state.plan_card_lock(session_id).await;
    let _guard = card_lock.lock().await;
    // #155: the card is going away, so the review footer goes with it — a
    // stale "✨ Review: …" must never resurface on a later plan in the same
    // session (the same stale-chrome family the goal-scoping filter fixed).
    state.clear_plan_review_delta(session_id).await;
    state.clear_plan_review_running_note(session_id).await;
    remove_plan_card_locked(bot, chat, state, session_id).await;
}

/// Settle-path plan-card tail (#69): the #62 re-stick block shared by BOTH
/// delivery paths. The normal settle runs it after final delivery; the
/// interrupt/replacement teardown (handle_message's cancel_token guard) runs
/// the SAME tail, because a preempted turn's `return Ok(())` used to skip the
/// re-stick entirely — during rapid-fire discussion the card stayed buried at
/// a stale position for as long as the interrupt chain lasted (#69 live
/// observation: zero normal settles for 2+ hours, resticks only from
/// stream_loop flow-burial). Same gates as the normal path, unchanged:
/// finalize-on-archive first, then the tracked-card claim on the shared
/// sticky-stack budget (#1150) — a cardless settle spends nothing and retries
/// on the next settle — then the in-place refresh riding G2, fresh post
/// riding G3 (#1211). No cooldown: the #814 legacy stays deleted.
///
/// `plan_kb` is passed by the caller: the normal path forwards the value its
/// settle render just computed (bit-identical to the pre-#69 block); the
/// interrupt path recomputes it for a finished turn (`load_plan_state_section`
/// with `turn_active == false`, mirroring the settle path's `refresh_sections`)
/// so the Approve/Discard keyboard rides the resticked card.
pub(crate) async fn restick_plan_card_after_turn(
    bot: &Bot,
    chat: ChatId,
    thread_id: Option<ThreadId>,
    state: &Arc<TelegramState>,
    agent: &AgentService,
    session_id: Uuid,
    plan_kb: PlanKb,
) {
    if crate::utils::plan_files::peek_plan_just_archived(session_id).await {
        // Plan completed THIS settle (#1158, #1231): finalize the tracked
        // card (✅ header, keyboard stripped, one-shot untrack) and re-stick
        // the completed card to the bottom of the thread instead of
        // re-sticking or refreshing a now-archived plan. Finalize consumes
        // the flag only after the notice LANDED (#16): a flood-aborted
        // finalize leaves it in place, so the next settle retries instead
        // of losing the completion notice forever.
        finalize_plan_card(bot, chat, thread_id, state, session_id).await;
    } else {
        // Gate the claim on a tracked card (in-memory only — cheap): a
        // cardless settle must not spend the sticky budget, or the
        // flow-block restick starves for 15s after EVERY settle (#62).
        if state.plan_card_cached(session_id).await.is_some()
            && state.claim_sticky_action(chat.0, TelegramState::STICKY_STACK_MIN_INTERVAL)
        {
            remove_plan_card(bot, chat, state, session_id).await;
        }
        refresh_plan_card(bot, chat, thread_id, state, agent, session_id, plan_kb).await;
    }
}

/// Removal body, for callers already holding the per-session card lock.
///
/// Split out because `refresh_plan_card` takes the lock and then needs to
/// remove on its no-content path. Calling the lock-taking version there
/// deadlocked the Telegram handler outright.
async fn remove_plan_card_locked(
    bot: &Bot,
    chat: ChatId,
    state: &Arc<TelegramState>,
    session_id: Uuid,
) {
    if let Some(mid) = state.take_plan_card(session_id).await {
        // #16: deleteMessage success used to be silent — a vanished card was
        // undetectable without cross-referencing a user report. Log both
        // outcomes so a removal is always forensic.
        super::telemetry::log_request(
            "system",
            "plan card drop",
            &session_id.to_string(),
            "delete",
            "deleteMessage",
            chat.0,
            None,
            Some(i64::from(mid.0)),
        );
        match bot.delete_message(chat, mid).await {
            Ok(_) => {
                tracing::info!("Telegram plan card deleted ({mid:?}) for session {session_id}")
            }
            Err(e) => tracing::warn!("Telegram plan card delete failed ({mid:?}): {e}"),
        }
    }
}

#[cfg(test)]
mod char_boundary_regression_tests {
    use super::parse_section_header;

    /// #538 site 3 — `candidate[..marker.len()]` panicked when the marker's
    /// BYTE length landed inside a multi-byte char. The recorded panic was
    /// `end byte index 5 is not a char boundary; it is inside '→' (bytes
    /// 4..7)` with a 5-byte marker, so `'→'` sits at 4..7 and the cut at 5 is
    /// exactly that layout. `candidate` can begin with any character because
    /// the leading markdown tokens are stripped first.
    #[test]
    fn marker_cut_inside_codepoint_does_not_panic() {
        let header = "abcd→DELTA: body";
        assert!(
            !header.is_char_boundary(5),
            "fixture must land mid-codepoint"
        );
        assert_eq!(parse_section_header(header, "DELTA"), None);
    }

    /// Positive control — a well-formed header still parses to its body.
    #[test]
    fn well_formed_header_still_parses() {
        assert_eq!(parse_section_header("DELTA: body", "DELTA"), Some("body"));
    }
}

#[cfg(test)]
mod prose_budget_tests {
    use super::allocate_prose_budget;

    /// #983 — the live fixture, measured on the *Fix CI Ship Process* plan:
    /// Context 3171 · 100 · Design diagram 705 · 100 · 100 against the 2400
    /// budget. Before the fix Context alone took the whole budget and the four
    /// following sections vanished. Now the three short sections survive WHOLE
    /// and the two long ones each get a real share.
    #[test]
    fn water_filling_keeps_short_sections_whole() {
        let (alloc, shortfall) = allocate_prose_budget(&[3171, 100, 705, 100, 100], 2400, &[]);
        assert_eq!(
            shortfall, 0,
            "nothing is protected here, so nothing can overrun"
        );
        assert!(
            alloc.iter().sum::<usize>() <= 2400,
            "allocation must fit the budget, got {}",
            alloc.iter().sum::<usize>()
        );
        assert_eq!(
            [alloc[1], alloc[3], alloc[4]],
            [100, 100, 100],
            "a section shorter than its fair share must render whole"
        );
        assert!(
            alloc[0] > 600 && alloc[2] > 600,
            "the two long sections must each get a real share, got {} and {}",
            alloc[0],
            alloc[2]
        );
        // The surplus the short sections returned rolls into Context, which is
        // the only section left open in the final round.
        assert_eq!(alloc, vec![1395, 100, 705, 100, 100]);
    }

    /// A document that already fits is untouched: every section gets its full
    /// length, so the whole-prose fast path and the allocator agree.
    #[test]
    fn sections_that_fit_are_allocated_whole() {
        assert_eq!(
            allocate_prose_budget(&[300, 400, 500], 2400, &[]).0,
            vec![300, 400, 500]
        );
    }

    /// Degenerate budgets still terminate and never exceed the budget — the
    /// `share == 0` round hands out one char each to the earliest sections.
    #[test]
    fn tiny_budget_never_exceeds_the_pool() {
        let (alloc, _) = allocate_prose_budget(&[10, 10, 10], 2, &[]);
        assert_eq!(alloc, vec![1, 1, 0]);
        assert_eq!(alloc.iter().sum::<usize>(), 2);
    }

    /// No sections, no allocation — the caller's empty-prose path stays a
    /// no-op rather than a panic on an empty vector.
    #[test]
    fn empty_input_allocates_nothing() {
        assert!(allocate_prose_budget(&[], 2400, &[]).0.is_empty());
    }

    /// #1110, the whole point. The live fixture that exposed the defect:
    /// Context 3,171 and Implementation steps 11,369 against a 2,400 budget.
    /// Before the fix Implementation steps received 0 and never reached the
    /// reader. Protected, it takes its FULL 11,369 while the optional sections
    /// share what the budget has left — and the shortfall is reported so the
    /// caller knows the budget was blown rather than silently overshooting.
    #[test]
    fn protected_sections_take_full_length_outside_the_water_fill() {
        let lens = [3171, 1224, 705, 11369, 841];
        let (alloc, shortfall) = allocate_prose_budget(&lens, 2400, &[0, 3]);
        assert_eq!(alloc[0], 3171, "Context must render whole");
        assert_eq!(alloc[3], 11369, "Implementation steps must render whole");
        assert_eq!(
            shortfall,
            3171 + 11369 - 2400,
            "the overrun past the budget is reported, not hidden"
        );
        assert_eq!(
            alloc[1] + alloc[2] + alloc[4],
            0,
            "with the required sections alone over budget there is nothing left to share"
        );
    }

    /// The protected pass is exempt from the water-fill but not from the
    /// arithmetic: with room left over, the optional sections still get theirs.
    #[test]
    fn optional_sections_share_what_the_required_ones_leave() {
        let lens = [1000, 500, 500];
        let (alloc, shortfall) = allocate_prose_budget(&lens, 1600, &[0]);
        assert_eq!(shortfall, 0);
        assert_eq!(alloc[0], 1000, "protected section renders whole");
        assert_eq!(
            alloc[1] + alloc[2],
            600,
            "the optional sections split exactly the remainder, got {alloc:?}"
        );
        assert_eq!(alloc.iter().sum::<usize>(), 1600, "no budget left unspent");
    }

    /// A repeated protected index must not be counted twice, and an
    /// out-of-range one is ignored rather than panicking: the caller passes
    /// indices derived from headings, and a panic here would take down a card
    /// refresh.
    #[test]
    fn duplicate_and_out_of_range_protected_indices_are_tolerated() {
        let (alloc, shortfall) = allocate_prose_budget(&[100, 200], 1000, &[0, 0, 99]);
        assert_eq!(alloc, vec![100, 200]);
        assert_eq!(shortfall, 0, "index 0 counted once, index 99 ignored");
    }
}

// ---------------------------------------------------------------------------
// Markup-aware truncation (#649)
// ---------------------------------------------------------------------------

/// Char spans of fenced code blocks as `(open_index, close_index_exclusive)`.
///
/// A delimiter is a run of three or more backticks. An unclosed fence runs to
/// the end of the text, so a card that opens a block and never closes it yields
/// one span reaching the final char.
fn fence_spans(chars: &[char]) -> Vec<(usize, usize)> {
    let mut spans: Vec<(usize, usize)> = Vec::new();
    let mut open: Option<usize> = None;
    let n = chars.len();
    let mut i = 0usize;
    while i < n {
        if chars[i] == '`' {
            let start = i;
            while i < n && chars[i] == '`' {
                i += 1;
            }
            if i - start >= 3 {
                match open {
                    None => open = Some(start),
                    Some(o) => {
                        spans.push((o, i));
                        open = None;
                    }
                }
            }
            continue;
        }
        i += 1;
    }
    if let Some(o) = open {
        spans.push((o, n));
    }
    spans
}

/// Pull `head_len` back so it never ends between `<` and `>`.
fn retreat_out_of_tag(chars: &[char], head_len: usize) -> usize {
    let mut i = head_len;
    while i > 0 {
        i -= 1;
        match chars[i] {
            '>' => return head_len, // a completed tag ends before the cut
            '<' => return i,        // cut sits inside an open tag: back up to it
            _ => {}
        }
    }
    head_len
}

/// Push `tail_start` forward so it never starts between `<` and `>`.
fn advance_out_of_tag(chars: &[char], tail_start: usize) -> usize {
    let n = chars.len();
    let mut i = tail_start;
    while i < n {
        match chars[i] {
            '<' => return tail_start, // a new tag opens at the cut: it is clean
            '>' => return i + 1,      // cut sits inside a tag: resume after it
            _ => {}
        }
        i += 1;
    }
    tail_start
}

/// Both-ends-preserving cut that never splits a fenced block or an HTML tag.
///
/// [`truncate_chars_tail_preserving`] cuts at a character offset, which can land
/// mid-``` fence: the preserved tail then renders as raw monospace instead of
/// formatted prose, and everything after it inherits the open fence. Measured on
/// a live card (#649): the marker fell inside a `mermaid` block 20,275 chars
/// before the fence closed, so the entire tail rendered as code.
///
/// This variant computes the same head-heavy window, then walks both boundaries
/// back to a safe position:
///
/// - head: if it would end inside a fence, it ends at that fence's opening
///   delimiter; if it would end inside an HTML tag, it ends at that tag's `<`.
/// - tail: if it would start inside a fence, it starts after that fence's
///   closing delimiter; if it would start inside an HTML tag, it starts after
///   that tag's `>`.
///
/// Both adjustments only shrink the window, so the result is never longer than
/// `max_chars`. The dropped count is the true difference between input and the
/// two preserved pieces.
pub(crate) fn truncate_markup_tail_preserving(s: &str, max_chars: usize) -> (String, usize) {
    let chars: Vec<char> = s.chars().collect();
    let total = chars.len();
    if total <= max_chars {
        return (s.to_string(), 0);
    }
    const MARKER_RESERVE: usize = 40;
    if max_chars <= MARKER_RESERVE * 2 {
        let head: String = chars[..max_chars].iter().collect();
        return (head, total - max_chars);
    }

    // Repairing a straddled fence costs a closing or opening delimiter (8 chars
    // with newlines), so the prose budget gives that back.
    const FENCE_REPAIR_RESERVE: usize = 8;
    let budget = max_chars - MARKER_RESERVE - FENCE_REPAIR_RESERVE;
    let mut head_len = budget * 2 / 3;
    let mut tail_start = total - (budget - head_len);

    // Tags first: a split tag is cheap to avoid and never costs a block.
    head_len = retreat_out_of_tag(&chars, head_len);
    tail_start = advance_out_of_tag(&chars, tail_start);

    // Keep the window ordered and non-empty after the adjustments.
    if tail_start <= head_len {
        tail_start = (head_len + 1).min(total);
    }

    // Fences are REPAIRED, not retreated past. Retreating to the opening
    // delimiter discards the whole block: measured on a 9,651-char fixture with
    // a 3,000-char budget, retreating kept 55 chars and dropped 8,609, while
    // closing the fence at the cut keeps 2,952. The reader loses half a diagram
    // either way; repairing loses it without also losing the prose around it.
    let spans = fence_spans(&chars);
    let head_inside = spans.iter().any(|&(o, c)| head_len > o && head_len < c);
    let tail_inside = spans.iter().any(|&(o, c)| tail_start > o && tail_start < c);

    let mut head: String = chars[..head_len].iter().collect();
    let mut tail: String = chars[tail_start..].iter().collect();
    if head_inside {
        head.push_str("\n```");
    }
    if tail_inside {
        tail.insert_str(0, "```\n");
    }

    let dropped = tail_start - head_len;
    (
        format!("{head}\n… (truncated {dropped} chars) …\n{tail}"),
        dropped,
    )
}
