//! Intermediate-message delivery: standalone narration posts (rich-first
//! with HTML fallback), footer append to the last intermediate, the
//! rate-limit-retrying send wrapper and the HTML-or-plain send.
//!
//! Moved VERBATIM out of handler.rs (#471 phase 1, pure decomposition —
//! only visibility widened to pub(crate) so the handler glob re-export
//! keeps every existing call site and test import stable).

use super::flow::SentBubble;
use super::handler::StreamingState;
use super::markdown::{markdown_to_telegram_html, split_message, strip_html_tags};
use super::send::message_in_thread;
use crate::utils::LocalImageFailure;
use std::sync::Arc;
use teloxide::prelude::*;
use teloxide::types::{MessageId, ParseMode, ReplyParameters};
use uuid::Uuid;

/// Send an HTML message, falling back to plain text if Telegram rejects the HTML.
/// Returns the resulting `MessageId` so callers that need to track or later delete
/// the message (e.g. intermediate cleanup on cancellation) can do so.
/// Build the edited message body for appending the ctx/tok-s footer to the
/// last intermediate message.
///
/// Used when a turn's final response text deduped to empty because all of
/// it was already delivered as intermediate messages (the common tool-
/// using case). Rather than drop the footer (which left the user never
/// seeing ctx budget on Telegram — 2026-06-06) or send a standalone
/// footer bubble (removed in 7a0ca1c9), we edit the last intermediate
/// message to carry the footer inline.
///
/// Reconstructs the last chunk exactly as it was originally sent
/// (`markdown_to_telegram_html` + `split_message(_, 4096)` then `.last()`),
/// appends the footer, and returns `None` when:
/// - the footer or intermediate text is empty, OR
/// - the combined result would exceed Telegram's 4096-char cap (never
///   truncate real content to make room for metadata).
///
/// Pure + free function so the fit/reconstruct logic is unit-testable
/// without a live bot.
// Channel-unused since the ctx footer moved onto the flow message (the
// intermediate-footer append path went with the pre-block status bubble);
// kept because the reconstruct-last-chunk logic is nontrivial and its tests
// pin the split/fit contract meanwhile.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn build_last_intermediate_with_footer(
    last_intermediate_text: &str,
    footer: &str,
) -> Option<String> {
    if footer.is_empty() || last_intermediate_text.is_empty() {
        return None;
    }
    let html = markdown_to_telegram_html(last_intermediate_text);
    let chunks = split_message(&html, 4096);
    let last_chunk = chunks.last()?;
    let combined = format!("{last_chunk}\n\n{footer}");
    if combined.chars().count() > 4096 {
        None
    } else {
        Some(combined)
    }
}

/// What an intermediate's rich send produced (#923): the bubble id, and the
/// response's own account of which documents it BOUND.
///
/// The receipt travels out of the sender because the sender is the only place
/// that sees the response, and the caller is the only place that knows which
/// PATHS those entries came from. Without it the caller had to assume that a
/// `200` meant every document the request named had landed — the false receipt
/// of #923.
pub(crate) struct IntermediateRichSend {
    pub(crate) message_id: MessageId,
    pub(crate) receipt: super::rich::RichMediaReceipt,
}

/// Send a structured intermediate segment as a native rich message, returning
/// its id for tracking. Mermaid-aware (#1044/#1202): fences resolve to a media
/// array; with no fence this is byte-identical to `send_rich_markdown_id`.
/// Returns `None` when the text carries no rich structure
/// or the rich API rejects it — the caller then falls back to the HTML path.
///
/// `media` carries resolved LOCAL images (#502) whose ids the caller has
/// already rewritten into `text` as `tg://photo?id=<id>` references. The media
/// array is the sole authority for such a reference (#334), so the gate below
/// must let a media-bearing message onto the rich plane even when its text has
/// no block structure — otherwise a thin prose intermediate with one chart
/// takes the `None` arm, falls back to HTML, and the picture is lost a second
/// time.
pub(crate) async fn try_send_intermediate_rich(
    tg: &super::state::TelegramState,
    session_id: Uuid,
    bot: &Bot,
    chat_id: ChatId,
    thread_id: Option<teloxide::types::ThreadId>,
    text: &str,
    media: &[super::rich::mermaid::MediaEntry],
) -> Option<IntermediateRichSend> {
    if !super::rich::should_send_native_rich_for_media(text, !media.is_empty()) {
        return None;
    }
    // Mermaid-aware sender (#1044/#1202): resolves fences into the rich
    // markdown media array; byte-identical to send_rich_markdown_id when no
    // fence is present, so non-diagram reports are unaffected. Guarded against
    // the abandoned-edit-loop duplicate (#500): this is the silent sender whose
    // message and the tail's landed as two copies of one turn's text.
    match super::delivery_dedup::send_rich_turn_guarded(
        session_id, bot, chat_id, thread_id, text, media,
        // #1291: the model-first refusal is a FINAL-reply rule. A progress
        // update still repairs itself around a refused entry — its fallback is
        // the HTML path below, which the reader already accepts for
        // intermediates, and holding it would stall the running turn.
        true,
    )
    .await
    {
        // #897: an intermediate CAN be the bubble the user keeps. When dedup
        // suppresses the final, this is the delivered message and the only leg
        // that ever held the sacrificed entries (measured 2026-11-19T18:33:49:
        // msg 101255 landed here and `suppressing final response` followed
        // 12 ms later). Reporting it here is what makes the notice fire on the
        // shape a sacrifice actually produces; the shared re-entry latch keeps
        // a double report to a single correction turn.
        Ok(sent) => {
            // #982: the render note rides the same report — a fence that
            // failed to render in the bubble the user keeps must reach the
            // model here, because dedup can make this the ONLY leg that ever
            // saw it.
            super::delivery::report_rich_plane_sacrifices(
                tg,
                session_id,
                &sent.sacrificed,
                &sent.mermaid_failures,
                "a progress update",
            );
            Some(IntermediateRichSend {
                message_id: MessageId(sent.message_id),
                receipt: sent.receipt,
            })
        }
        Err(e) => {
            tracing::warn!("Telegram: intermediate rich send failed, using HTML: {e}");
            None
        }
    }
}

/// True when an intermediate message contains a substantial markdown status report
/// (e.g. status/progress/pipeline heading or substantial section) worth delivering
/// as its own message rather than burying in collapsible flow (#215).
pub(crate) fn is_deliverable_status_report(text: &str) -> bool {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return false;
    }

    let total_chars = trimmed.chars().count();
    let line_count = text.lines().filter(|l| !l.trim().is_empty()).count();

    let mut in_fence = false;
    let mut fence_char = ' ';
    let mut fence_len = 0;
    let mut has_keyword_heading = false;
    let mut has_atx_heading = false;
    let mut has_status_callout = false;

    const STATUS_KEYWORDS: &[&str] = &[
        "status",
        "update",
        "progress",
        "pipeline",
        "summary",
        "verification",
        "verdict",
        "phase",
        "findings",
        "plan",
        "results",
    ];

    for line in text.lines() {
        let t = line.trim_start();
        let leading_spaces = line.len() - t.len();
        if leading_spaces < 4 {
            let fence_run: String = t.chars().take_while(|&c| c == '`' || c == '~').collect();
            if fence_run.len() >= 3 {
                let f_char = fence_run.chars().next().unwrap();
                if !in_fence {
                    in_fence = true;
                    fence_char = f_char;
                    fence_len = fence_run.len();
                    continue;
                } else if f_char == fence_char && fence_run.len() >= fence_len {
                    in_fence = false;
                    continue;
                }
            }
        }
        if in_fence {
            continue;
        }

        if super::rich::is_atx_heading(t) {
            has_atx_heading = true;
            let lower = t.to_lowercase();
            if STATUS_KEYWORDS.iter().any(|kw| lower.contains(kw)) {
                has_keyword_heading = true;
            }
        }

        // Rule C — structured callout: non-empty line starting with `>` and `**` followed by status/update/progress
        let trimmed_line = line.trim();
        if let Some(after_gt) = trimmed_line.strip_prefix('>') {
            let after_gt = after_gt.trim_start();
            if let Some(after_stars) = after_gt.strip_prefix("**") {
                let lower_callout = after_stars.to_lowercase();
                if lower_callout.starts_with("status")
                    || lower_callout.starts_with("update")
                    || lower_callout.starts_with("progress")
                {
                    has_status_callout = true;
                }
            }
        }
    }

    // Rule A — keyword heading: line_count >= 2 and total_chars >= 50
    if has_keyword_heading && line_count >= 2 && total_chars >= 50 {
        return true;
    }

    // Rule B — substantial section: any ATX heading, line_count >= 3 and total_chars >= 150
    if has_atx_heading && line_count >= 3 && total_chars >= 150 {
        return true;
    }

    // Rule C — structured callout: line_count >= 2 and total_chars >= 60
    if has_status_callout && line_count >= 2 && total_chars >= 60 {
        return true;
    }

    false
}

/// True when a folded intermediate is a substantial rich report worth
/// delivering as its OWN message rather than burying in the collapsed
/// processing log (#582). Keyed on a real markdown table plus some length, so
/// thin narration (no table) keeps folding and only report-shaped content —
/// which the model may emit before a tool call (e.g. text + `plan complete` in
/// one step) — is surfaced.
pub(crate) fn is_deliverable_rich_report(text: &str) -> bool {
    // #690 follow-up (#980): a table collapsed onto ONE line is invisible to
    // contains_table (which needs the header and separator each on their own
    // line), so a collapsed report would fail this gate and get buried in the
    // folded log as raw pipes. Reflow first — the same recovery the final-
    // response and HTML-render paths already apply. Idempotent.
    let reflowed = super::rich::reflow_collapsed_tables(text);
    // A mermaid fence (tagged or content-classified, #1202) is report-shaped
    // on its own: folding buries the diagram behind a tap-to-expand tap AND
    // leaves raw fence text in the log, because neither the fold renderer nor
    // the pre-fix rich path resolved fences. Surfaced intermediates go
    // through deliver_intermediate_message, which now resolves them.
    if super::rich::mermaid::has_mermaid_fence(&reflowed) {
        return true;
    }
    if super::rich::contains_table(&reflowed) && text.trim().chars().count() >= 200 {
        return true;
    }
    is_deliverable_status_report(text)
}

/// The promotion decision for a mid-turn intermediate (#582 + #502).
///
/// The fourth trigger: a reference to a picture this turn has not put in the
/// chat yet is report-shaped content on its own, and burying it in the
/// collapsed processing log loses it outright — the fold path strips image
/// references, and the final-response leg only re-scans the FINAL text, so a
/// turn that streams a chart and closes with a short summary delivered neither
/// the picture nor a notice (#502).
///
/// `fresh_images` counts images NOT yet delivered this turn — a reference whose
/// picture already rode an earlier bubble is not a reason to open a second one.
///
/// Deliberately a separate function rather than a wider
/// [`is_deliverable_rich_report`]: that predicate is pure and has 27 test call
/// sites, and putting the image count into its signature would drag the
/// filesystem (and the turn's delivered-path snapshot) into a pure verdict.
/// The text argument is the STRIPPED form, so the three existing arms see
/// byte-for-byte what they see today and no existing verdict moves.
pub(crate) fn should_promote_intermediate(text: &str, fresh_images: usize) -> bool {
    fresh_images > 0 || is_compaction_card(text) || is_deliverable_rich_report(text)
}

/// Longest paragraph that can still read as narration rather than answer prose
/// (#1222). Narration is a one- or two-sentence progress note; a longer
/// paragraph is carrying argument, so the run stops there.
const NARRATION_PARA_MAX_CHARS: usize = 300;

/// The fewest consecutive narration paragraphs worth folding (#1222). One
/// alone is too weak a signal: an answer may legitimately OPEN with a single
/// short line of framing ("Fixed it."), and moving that into the collapsed
/// block would hide the answer's own first line. Two in a row is a run, not an
/// opener.
const NARRATION_MIN_RUN: usize = 2;

/// Report furniture that can never be a progress note: ATX headings, fences,
/// quotes, list items. A paragraph opening with one of these belongs to the
/// answer's body by construction.
const NARRATION_FURNITURE_PREFIXES: &[&str] = &["#", "```", ">", "- ", "* ", "+ ", "1. ", "2. "];

/// Directive prefixes that carry a DELIVERY side effect, and so must never be
/// folded into the processing-log block (#1222).
///
/// The split runs before `extract_react_marker` and before the media walks, so
/// a paragraph folded away here takes its directive with it: a reaction would
/// never fire, and a picture reference would never be rewritten. Both are
/// silent losses, so a paragraph carrying one of these ENDS the run, and
/// everything from there down delivers exactly as it did before this change.
///
/// Deliberately NOT keyed on `<<` generally: persona markers like `<<bip>>`
/// are inert text, and refusing them would disable the fix on precisely the
/// turn it was measured from.
const DELIVERY_DIRECTIVE_PREFIXES: &[&str] =
    &["<<react:", "<<suggest_options:", "<<IMG:", "<<VID:"];

/// Is this paragraph shaped like a turn's progress note rather than answer
/// prose?
///
/// STRUCTURAL ONLY, and deliberately so. The obvious design — ask the phantom
/// detector (`has_phantom_tool_intent_no_tools`) about each paragraph — was
/// tried and measured against the #1222 turn itself, and it does not work: on
/// that turn the detector is silent on 20 of the 21 leading paragraphs. It is
/// a whole-message instrument, built to decide "is this entire completion a
/// broken promise of work"; it keys on a message's LEAD and TAIL, so a short
/// mid-run paragraph like `<<bip>> Confirmed live defect. Now the rest of the
/// cluster before I pick anything up.` carries no anchor it recognises, and a
/// `take_while` over it stops at paragraph zero. A per-paragraph semantic test
/// therefore finds nothing exactly where the defect lives.
///
/// So shape decides candidacy here, and semantics are applied ONCE to the whole
/// run by the caller (see [`split_leading_narration`]). Shape is what actually
/// separates a trace from a report on this turn: every narration paragraph is a
/// single short line, and the answer opens on a table.
///
/// Four guards keep anything belonging to a report's BODY out: a paragraph
/// carrying a table row or an embedded newline is body, a paragraph opening
/// with report furniture is body, a paragraph past the length cap is body, and
/// a paragraph carrying a delivery side effect is body (see
/// [`DELIVERY_DIRECTIVE_PREFIXES`] and the markdown-reference arm below).
fn is_narration_paragraph(para: &str) -> bool {
    let t = para.trim();
    if t.is_empty() || t.chars().count() > NARRATION_PARA_MAX_CHARS {
        return false;
    }
    // A table row, or anything hard-wrapped, is body — narration is one line.
    if t.contains('|') || t.contains('\n') {
        return false;
    }
    if NARRATION_FURNITURE_PREFIXES
        .iter()
        .any(|p| t.starts_with(*p))
    {
        return false;
    }
    // A delivery directive makes this paragraph the answer's, not the trace's.
    // The split runs before `extract_react_marker` and before the media walks,
    // so a paragraph folded away here takes its directive with it: a reaction
    // would never fire, and a picture reference would never be rewritten. Both
    // are silent losses, so the run stops at the first paragraph carrying one
    // and everything from there down delivers exactly as it did before #1222.
    //
    // Scoped to the PARAGRAPH, not the message: the common shape is an answer
    // whose LAST paragraph is a bare `<<react:…>>`, and refusing to split on
    // that would disable the fix on most rich replies for no gain.
    //
    // Deliberately NOT keyed on `<<` generally: persona markers like `<<bip>>`
    // are inert text, and refusing them would disable the fix on precisely the
    // turn it was measured from.
    if DELIVERY_DIRECTIVE_PREFIXES.iter().any(|p| t.contains(*p)) {
        return false;
    }
    // Same reasoning for the markdown forms. The media plane rewrites
    // `![alt](path)` and `[label](path)` as well as the `<<IMG:…>>` markers,
    // and it does so AFTER this split, so a paragraph folded here would take a
    // picture or a link reference with it. `](` is the cheap, exact signature
    // of both forms; narration never carries one.
    if t.contains("](") {
        return false;
    }
    true
}

/// Does this paragraph OPEN the answer, rather than continue the trace (#1222)?
///
/// Applied to the single paragraph where the narration run ends, which is the
/// guard that keeps a normal answer out of the collapsed block. A report opens
/// on furniture — an ATX heading, a fence, a table, a quote — or on a paragraph
/// too long to be a progress note. Prose that merely happens to be split into
/// short paragraphs does not qualify, which is what stops a three-paragraph
/// prose answer from being read as a trace.
fn opens_answer_body(para: &str) -> bool {
    let t = para.trim();
    if t.is_empty() {
        return false;
    }
    if t.starts_with('#') || t.starts_with("```") || t.starts_with('|') || t.starts_with('>') {
        return true;
    }
    t.chars().count() > NARRATION_PARA_MAX_CHARS
}

/// The share of the message the narration run must own before the split fires
/// (#1222).
///
/// This is the guard that keeps a normal answer's LEDE out of the collapsed
/// block. An answer legitimately opens with a sentence or two of framing
/// ("Fixed it. Here's the part that mattered.") and that framing belongs with
/// the answer. Narration, by contrast, is a turn's procedural trace — on the
/// measured #1222 turn, sixteen progress paragraphs against one report
/// paragraph. Requiring the run to be a third of the message by weight
/// separates "the message is mostly narration" from "the message opens with a
/// sentence", which is the whole distinction this predicate exists to draw.
const NARRATION_MIN_SHARE_PCT: usize = 34;

/// The trace arm's own floor: how few paragraphs can still be a TRACE (#1222).
///
/// The share arm above measures the run by WEIGHT, and that is the wrong
/// instrument for the shape the defect was measured on. Progress notes are one
/// short line each; a report's paragraphs carry argument and run three or four
/// times longer. So ten paragraphs of trace can weigh a fifth of the message
/// and still be a fifth of it only because every one of them is tiny —
/// measured on stored row `a12d4258`: 10 paragraphs / 425 chars of trace
/// against 9 paragraphs / 1572 chars of report, 21.3% by weight and 52.6% by
/// paragraph count. The weight guard refuses it; the paragraph count alone
/// would accept it, and would equally accept an answer whose opening prose
/// runs several paragraphs before its first heading.
///
/// So the trace arm is not a second constant in the same inequality. It is a
/// conjunction of four independent facts, none of which a legitimate
/// intro-before-heading answer satisfies together (see [`NARRATION_TRACE_MAX_DENSITY_PCT`]
/// for the one that does the real work).
const NARRATION_TRACE_MIN_RUN: usize = 3;

/// How many ATX sections the answer must carry before the trace arm fires
/// (#1222).
///
/// The measured row's answer opens on `## Verified` and runs three sections
/// (`Verified`, `Corrected`, `Trunk`). A report with a single heading is not
/// enough: "intro prose, then `## Details`" is the common legitimate shape, and
/// the trace arm must never take it.
const NARRATION_TRACE_MIN_SECTIONS: usize = 2;

/// How far the answer must out-weigh the narration run (percent) for the trace
/// arm (#1222).
///
/// 250% = the answer carries at least two and a half times the run's
/// characters. The measured row sits at 370%. This is the leg that says "the
/// deliverable is the message and the trace is its preamble", as opposed to the
/// share arm's "the trace is most of the message".
const NARRATION_TRACE_ANSWER_DOMINANCE_PCT: usize = 250;

/// How LIGHT a narration paragraph must be, relative to an answer paragraph,
/// before the trace arm may fire (#1222). THE LOAD-BEARING LEG.
///
/// This is what separates a trace from a lede, and it is a different question
/// from "how much of the message is the run". A turn's progress note is a
/// one-line status ("Both claims verified on the code, and one of them makes a
/// comment of mine stale." — 88 chars). Report prose is a paragraph that
/// carries an argument (the measured row's answer paragraphs average 173
/// chars). Measured density on the real row: 40.7 / 172.9 = 24%.
///
/// A legitimate answer that opens with several paragraphs of prose before its
/// first heading INVERTS this ratio: its intro paragraphs are as long as, or
/// longer than, the report paragraphs that follow. Measured on the adversarial
/// fixtures in `telegram_narration_routing_test`: a three-paragraph prose intro
/// before a three-section report runs at 191%, and a shorter one at 152%. Both
/// are far above this ceiling, so neither is ever folded, whatever its
/// paragraph count or its share of the message.
const NARRATION_TRACE_MAX_DENSITY_PCT: usize = 60;

/// Mean character count of the non-empty `\n\n`-separated paragraphs of `text`.
///
/// Returns 0 for text with no paragraphs, which the callers treat as "cannot
/// measure" and refuse rather than guess.
fn mean_paragraph_chars(text: &str) -> usize {
    let mut total = 0usize;
    let mut count = 0usize;
    for para in text.split("\n\n") {
        let t = para.trim();
        if t.is_empty() {
            continue;
        }
        total += t.chars().count();
        count += 1;
    }
    total.checked_div(count).unwrap_or(0)
}

/// How many ATX headings (`#` … `######` followed by a space) does `text` carry?
///
/// Deliberately its own count rather than [`super::rich::is_atx_heading`]'s
/// per-line predicate, because the trace arm needs a NUMBER: one heading is the
/// "intro then `## Details`" shape, two or more is a report with structure.
fn count_atx_headings(text: &str) -> usize {
    text.lines()
        .filter(|line| super::rich::is_atx_heading(line.trim_start()))
        .count()
}

/// Does the answer half stand on its own as a multi-section report (#1222)?
///
/// The second leg of the trace arm. A run of progress notes ends where the
/// report's body begins, and a report has SECTIONS — the measured row opens on
/// `## Verified` and continues through `## Corrected` and `## Trunk`. An answer
/// with one heading, or none, does not qualify: the trace arm's premise is that
/// everything above the first heading was said on the way to the report, and a
/// single-section answer cannot distinguish that premise from a lede.
fn answer_is_multisection_report(answer: &str) -> bool {
    let t = answer.trim();
    if t.is_empty() || !super::rich::is_atx_heading(t.lines().next().unwrap_or("").trim_start()) {
        return false;
    }
    count_atx_headings(t) >= NARRATION_TRACE_MIN_SECTIONS
}

/// Does the recombined narration run read as a turn's trace (#1222)?
///
/// The semantic leg, and it must speak for the WHOLE run, not just its lead.
/// The detector windows to `prose_lead_in` + `prose_tail`, and `prose_lead_in`
/// stops at the first STRUCTURAL line — a `• bullet`, a `3. note`, a table row.
/// Those pass [`is_narration_paragraph`] (its furniture list names only `1. `
/// and `2. `), so a run can legally contain one, and the lead window would then
/// cover only the paragraphs above it while reporting a verdict as though it
/// had read the run.
///
/// Two readings, either of which confirms the trace:
///
/// 1. the run as-is, which is the original call and keeps every turn it already
///    folded behaving identically;
/// 2. the run with its list markers removed, so no line is structural,
///    `prose_lead_in` falls through to the entire text (measured: a 27-line run
///    with no structural line yields a lead of the whole 451 chars) and every
///    paragraph is examined.
///
/// Reading 2 is additive — it can only ever ADD a confirmation, never remove
/// one, so no shape that split before stops splitting. It is not a weakening:
/// the detector still has to recognise the text as a trace, and both readings
/// are the same instrument over the same words.
fn run_reads_as_trace(narration: &str) -> bool {
    use crate::brain::agent::service::phantom::has_phantom_tool_intent_no_tools;
    if has_phantom_tool_intent_no_tools(narration) {
        return true;
    }
    let de_furnished = narration
        .lines()
        .map(strip_list_marker)
        .collect::<Vec<_>>()
        .join("\n");
    de_furnished != narration && has_phantom_tool_intent_no_tools(&de_furnished)
}

/// Drop a leading bullet or numbered-list marker from `line`.
///
/// Only the markers [`is_narration_paragraph`] would admit are relevant, and
/// only their PRESENCE matters here — the point is to make `is_structural_line`
/// stop recognising the line, so the semantic window cannot be cut short by a
/// marker that the splitter itself considers narration.
fn strip_list_marker(line: &str) -> &str {
    let t = line.trim_start();
    for marker in ["• ", "- ", "* ", "+ "] {
        if let Some(rest) = t.strip_prefix(marker) {
            return rest;
        }
    }
    // `12. text` / `3. text` — digits then `. `, matching is_structural_line.
    let digits = t.chars().take_while(char::is_ascii_digit).count();
    if digits > 0
        && let Some(rest) = t[digits..].strip_prefix(". ")
    {
        return rest;
    }
    line
}

/// Split a final answer into its leading narration run and the substantive
/// answer that follows (#1222).
///
/// A model can emit ONE text block that opens with progress narration and then
/// carries the actual deliverable — measured on the #1222 turn, sixteen
/// progress lines followed by a verdict table, in a single content block with
/// zero tool calls. Because it was one block, nothing ever folded: the flow
/// block was empty at delivery (`take_folded_final reclaimed nothing, flow
/// ended on empty`) and the whole blob shipped as the final message, so the
/// narration the collapsed block exists to absorb (#300) reached the reader as
/// the answer.
///
/// This returns `Some((narration, answer))` only when the structural gates hold
/// — a leading run of at least [`NARRATION_MIN_RUN`] narration-SHAPED
/// paragraphs (see [`is_narration_paragraph`] for why shape, not the phantom
/// detector, decides candidacy), the paragraph that ends the run opening the
/// answer's body ([`opens_answer_body`]), and the recombined run being
/// recognised by the phantom detector ([`run_reads_as_trace`]) — AND one of two
/// share readings:
///
/// * the run carries at least [`NARRATION_MIN_SHARE_PCT`] of the message by
///   WEIGHT, or
/// * the run is the deliverable's PREAMBLE: at least
///   [`NARRATION_TRACE_MIN_RUN`] paragraphs, ending at a multi-section report,
///   with the answer out-weighing it by
///   [`NARRATION_TRACE_ANSWER_DOMINANCE_PCT`] and the run's paragraphs far
///   lighter than the answer's ([`NARRATION_TRACE_MAX_DENSITY_PCT`]).
///
/// The second reading exists because weight alone is the wrong instrument for
/// the shape this defect actually takes: progress notes are one short line
/// each, so a ten-paragraph trace can be a fifth of the message by weight while
/// being over half of it by paragraph count. See [`NARRATION_TRACE_MAX_DENSITY_PCT`]
/// for why the density leg — not a paragraph-count swap of the share constant —
/// is what keeps a legitimate intro-before-heading answer out of the fold.
///
/// Both halves are returned — MOVE, never DELETE (#760, #928/#1009): the caller
/// folds `narration` into the processing-log block and delivers `answer`, so the
/// reader keeps every word; the narration simply lands where mid-turn narration
/// belongs.
///
/// `None` is the answer for every shape this must not touch: no narration run,
/// a single leading paragraph, a run with nothing left to deliver (pure
/// narration — the phantom path owns that text, not this splitter), a run that
/// does not end at an answer body, or a run that is neither most of the message
/// nor a light preamble to a structured report.
pub(crate) fn split_leading_narration(text: &str) -> Option<(String, String)> {
    // Invisible HTML comments are not content. A stored row carries
    // `<!-- phantom_blocked=1 -->` on its own first LINE (#1172), and delivery's
    // `accumulated_text` never includes it — but a resume path that rebuilt the
    // response from stored rows would, and that line glues itself to the first
    // narration paragraph by a single newline. A paragraph carrying a newline is
    // body by the shape test, so the run would read as zero and this splitter
    // would be inert on exactly the rows that carry a marker. Skip the leading
    // blank lines and comment lines before measuring, and re-attach them to the
    // narration half below so nothing is dropped (MOVE, never DELETE).
    let lead_end = text
        .split_inclusive('\n')
        .take_while(|line| {
            let t = line.trim();
            t.is_empty() || (t.starts_with("<!--") && t.ends_with("-->"))
        })
        .map(str::len)
        .sum::<usize>();
    let (lead, body) = text.split_at(lead_end);
    let paras: Vec<&str> = body.split("\n\n").collect();
    let run = paras
        .iter()
        .take_while(|p| is_narration_paragraph(p))
        .count();
    if run < NARRATION_MIN_RUN || run >= paras.len() {
        return None;
    }
    // The run must end where an ANSWER starts. Without this, three short prose
    // paragraphs are indistinguishable from three progress notes, and an
    // ordinary answer would be folded into the collapsed block.
    if !opens_answer_body(paras[run]) {
        return None;
    }
    let narration = format!("{lead}{}", paras[..run].join("\n\n"))
        .trim()
        .to_string();
    let answer = paras[run..].join("\n\n").trim().to_string();
    if narration.is_empty() || answer.is_empty() {
        return None;
    }
    // Semantic confirmation, applied to the RUN as a whole rather than to each
    // paragraph. This is the division of labour the measurement forced: the
    // phantom detector is a whole-message instrument, silent on individual
    // short paragraphs of the very turn this fixes, but it does recognise the
    // run once it is recombined. Without this leg the split would be purely
    // structural and would fold any report that opens on a short line.
    //
    // "The run as a whole" is load-bearing and the detector does NOT guarantee
    // it by itself. `has_phantom_tool_intent_no_tools` windows to
    // `prose_lead_in` + `prose_tail`, and `prose_lead_in` stops at the first
    // STRUCTURAL line — `• bullet`, `3. note`, a table row. Those pass
    // `is_narration_paragraph` (its furniture list carries only `1. ` and
    // `2. `), so a run may legally contain one, and the lead window would then
    // cover only the paragraphs above it while the verdict was reported as if
    // it spoke for the whole run. Feeding the de-furnished copy as well closes
    // that gap: with no structural line left, `prose_lead_in` falls through to
    // the entire run (measured: a 27-line run with no structural line yields a
    // lead of the whole 451 chars), so every paragraph is examined.
    if !run_reads_as_trace(&narration) {
        return None;
    }
    // SHARE ARM — the run is most of the message by WEIGHT.
    //
    // Unchanged from the original design, and it keeps every turn it already
    // folded: the measured #1222 turn of sixteen progress lines against one
    // report paragraph, and any message where narration dominates outright.
    let narration_chars = narration.chars().count();
    let answer_chars = answer.chars().count();
    let total = narration_chars + answer_chars;
    if total == 0 {
        return None;
    }
    if narration_chars * 100 >= total * NARRATION_MIN_SHARE_PCT {
        return Some((narration, answer));
    }
    // TRACE ARM — the run is the deliverable's PREAMBLE (#1222 follow-up).
    //
    // The share arm measures the run by weight, and weight is the wrong
    // instrument here: progress notes are one short line each, so a long trace
    // can still be a small share of a message whose report paragraphs carry
    // argument. Measured on stored row `a12d4258-c201-46a8-a74f-0ec39249ecad`:
    // 10 paragraphs / 425 chars of trace against 9 paragraphs / 1572 chars of
    // report — 21.3% by weight, which the share arm refuses, and 52.6% by
    // paragraph count, which would accept it.
    //
    // Swapping the constant for a paragraph count would be the wrong fix: it
    // would fold any answer whose opening prose runs several paragraphs before
    // its first heading. So this arm is a CONJUNCTION, and the leg that does
    // the work is density, not count. Four independent facts must hold:
    //
    //   1. the run is at least [`NARRATION_TRACE_MIN_RUN`] paragraphs — a long
    //      preamble, not a two-line opener;
    //   2. the answer OPENS on an ATX heading and carries at least
    //      [`NARRATION_TRACE_MIN_SECTIONS`] of them — a structured report, not
    //      "intro prose, then `## Details`";
    //   3. the answer carries at least
    //      [`NARRATION_TRACE_ANSWER_DOMINANCE_PCT`] of the run's characters —
    //      the deliverable is the message and the trace is its preamble;
    //   4. a narration paragraph is at most
    //      [`NARRATION_TRACE_MAX_DENSITY_PCT`] of an answer paragraph's length.
    //
    // Leg 4 is what refuses the legitimate intro-before-heading answer, and it
    // does so on a structural fact rather than a tuned constant: an intro that
    // argues a point writes paragraphs the same length as the report's, so its
    // ratio lands near or above 100% (measured 191% and 152% on the adversarial
    // fixtures), while a progress note is a one-line status at 24% on the real
    // row. The two shapes are separated by an order of magnitude, not by a
    // threshold picked to fit one example.
    if run < NARRATION_TRACE_MIN_RUN || !answer_is_multisection_report(&answer) {
        return None;
    }
    if answer_chars * 100 < narration_chars * NARRATION_TRACE_ANSWER_DOMINANCE_PCT {
        return None;
    }
    let run_mean = mean_paragraph_chars(&narration);
    let answer_mean = mean_paragraph_chars(&answer);
    if answer_mean == 0 || run_mean * 100 >= answer_mean * NARRATION_TRACE_MAX_DENSITY_PCT {
        return None;
    }
    Some((narration, answer))
}

/// True when a folded intermediate is the compaction breakdown card (#833).
///
/// The card's promotion used to ride on its pipe table — `contains_table` is a
/// leg of `is_deliverable_rich_report`, and the card's own text has no ATX
/// heading and no status callout, so none of Rules A/B/C reach it either. The
/// owner ordered the tables removed on 2026-11-15, which removed the promotion
/// trigger with them, so this arm was added: a card that fell into a
/// tap-to-expand `<details>` block is not a receipt.
///
/// #867 brought the table back (one GFM table, argued on
/// `flow::compaction_breakdown`), so the rich-report arm can now reach a long
/// card again. That does NOT retire this arm: the table arm needs a table AND
/// 200 characters, so a short card — no manifest, no documents, four rows —
/// still reaches no other arm at all. Keyed on the card's own header, which
/// `flow::compacted_flow_line` is the only producer of, so the predicate holds
/// whatever the card's body is shaped like.
pub(crate) fn is_compaction_card(text: &str) -> bool {
    text.lines().any(|line| {
        let line = line.trim_start();
        line.starts_with("🧹 compact:") || line.starts_with("🧹 idle merge:")
    })
}

/// Is a promoted bubble burial evidence — text the final rich message repeats,
/// and therefore safe to delete once that message lands?
///
/// #617: a bubble that carried a local image is a **deliverable**, not burial
/// evidence. The supersession cleanup (`delivery.rs`) deletes the ids a bubble
/// records in `sent_bubbles` when the rich fallback succeeds — and that
/// fallback carries no media — so giving a media bubble ids would remove the
/// only copy of the picture, *after* it was delivered. The final leg has
/// already skipped those paths via `delivered_image_paths`, so nothing
/// re-sends it. Such a bubble therefore records EMPTY ids.
///
/// Deliberately a pure predicate, for the same reason as
/// [`should_promote_intermediate`]: both directions are testable without a live
/// bot, and the caller keeps the lock discipline.
pub(crate) fn promoted_bubble_is_burial_evidence(media_count: usize) -> bool {
    media_count == 0
}

/// Normalize a bubble body for the dedup comparison — collapse runs of
/// whitespace (including newlines) to single spaces, so minor formatting
/// differences between a streamed intermediate and the final response do not
/// bypass dedup.
///
/// ONE home for the predicate (#620). Two consumers must agree on what "the
/// same text" means: the dedup that SUPPRESSES the final response, and the
/// burial that DELETES intermediates. Split them and either arm can be wrong
/// in both directions — a bubble deleted that the dedup never matched (silent
/// text loss), or a bubble spared whose text the rich message just re-sent
/// (a duplicate). So the comparison is shared by construction, not by
/// convention.
pub(crate) fn normalize_for_dedup(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Is a link target a MEDIA/FILE reference rather than a real hyperlink?
///
/// Only the three forms this crate's own walks produce count: a `tg://` media
/// reference, a `file://` URI, and an absolute filesystem path. A remote
/// `https://` link is deliberately NOT one — two replies that link different
/// web pages are different replies, and erasing that difference would let the
/// dedup swallow a genuinely new answer.
fn is_media_or_file_target(target: &str) -> bool {
    target.starts_with("tg://") || target.starts_with("file://") || target.starts_with('/')
}

/// Rewrite a text so that the SPELLING of a media/file reference cannot make
/// two identical replies compare unequal (#826 AC-1/2).
///
/// The same reply is written differently on each plane, and each plane records
/// its own form:
///
/// | plane | the reference reads |
/// |---|---|
/// | the model's answer (the final response) | `[report.pdf](/tmp/x.pdf)` |
/// | the rich body that goes out | `[report.pdf](tg://document?id=doc0)` |
/// | the `📎` marker, recorded in `sent_bubbles` | `📎 report.pdf` |
///
/// A whitespace comparison (`normalize_for_dedup`) therefore NEVER matches
/// them, and the final leg re-ships a reply that already landed. Measured
/// 2026-11-12 on this box: one reply carrying six documents went out as rich
/// message `96054`, the dedup found no match among the recorded bubbles, and a
/// second, degraded bubble `96056` followed 0.9 s later with every document
/// detached. The reply text was identical; only the reference spelling
/// differed.
///
/// Every form collapses to the LABEL, so the comparison answers "does this
/// bubble already say this?" and never "was this the same file?" — the file
/// question is the `delivered_image_paths` filter's, and conflating the two
/// would make a re-send look delivered.
pub(crate) fn normalize_reference_spelling(s: &str) -> String {
    let chars: Vec<char> = s.chars().collect();
    let mut out = String::with_capacity(s.len());
    let mut i = 0;
    while i < chars.len() {
        // The `📎 <label>` marker the stripped form records for a file it
        // declined. It is the reference's whole spelling on that plane, so the
        // emoji goes and the label stays.
        if chars[i] == '📎' {
            i += 1;
            while i < chars.len() && chars[i].is_whitespace() {
                i += 1;
            }
            continue;
        }
        let image = chars[i] == '!' && chars.get(i + 1) == Some(&'[');
        let open = if image { i + 1 } else { i };
        if chars[open] == '['
            && let Some((label, target, end)) = parse_link_at(&chars, open)
            && is_media_or_file_target(&target)
        {
            out.push_str(&label);
            i = end;
            continue;
        }
        out.push(chars[i]);
        i += 1;
    }
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Parse `[label](target)` starting at the `[` on `open`.
///
/// Returns the label, the target and the index just past the closing `)`.
/// `None` for anything that is not exactly that shape — a half-written link, a
/// nested bracket, a target carrying its own parentheses — because guessing
/// there would rewrite text the author wrote deliberately.
fn parse_link_at(chars: &[char], open: usize) -> Option<(String, String, usize)> {
    let mut i = open + 1;
    let label_start = i;
    let mut depth = 0usize;
    while i < chars.len() {
        match chars[i] {
            '[' => depth += 1,
            ']' if depth == 0 => break,
            ']' => depth -= 1,
            _ => {}
        }
        i += 1;
    }
    if i >= chars.len() || chars.get(i + 1) != Some(&'(') {
        return None;
    }
    let label: String = chars[label_start..i].iter().collect();
    let target_start = i + 2;
    let mut j = target_start;
    let mut parens = 0usize;
    while j < chars.len() {
        match chars[j] {
            '(' => parens += 1,
            ')' if parens == 0 => break,
            ')' => parens -= 1,
            _ => {}
        }
        j += 1;
    }
    if j >= chars.len() || parens != 0 {
        return None;
    }
    let target: String = chars[target_start..j].iter().collect();
    Some((label, target, j + 1))
}

/// Which intermediates does re-sending `rich_text` as one rich bubble REPLACE?
///
/// #620: the burial arm deleted EVERY id in the list on the premise that the
/// rich message supersedes all of them. It supersedes the bubbles whose text it
/// actually repeats — and only those. A narration bubble whose text the rich
/// message does not carry is the sole copy of that prose; deleting it loses the
/// text with no trace.
///
/// Composition with [`promoted_bubble_is_burial_evidence`] (#617) is deliberate
/// and one-directional: that guard keeps a media bubble's ids out of the list
/// entirely, so a media bubble reaches this filter carrying NO ids and can
/// contribute none. The guard stays load-bearing and is not duplicated here.
///
/// Pure + free function for the same reason as that predicate — both directions
/// (selected and spared) are testable without a live bot.
pub(crate) fn superseded_ids(bubbles: &[SentBubble], rich_text: &str) -> Vec<MessageId> {
    let norm_final = normalize_for_dedup(rich_text);
    bubbles
        .iter()
        .filter(|b| normalize_for_dedup(&b.text) == norm_final)
        .flat_map(|b| b.ids.iter().copied())
        .collect()
}

/// Does an UNDELETABLE bubble already carry `rich_text` — so that the rich
/// fallback's re-send would be pure duplication (#1939)?
///
/// The fallback arm's premise is that it REPLACES the intermediates it deletes.
/// A bubble that carried media records EMPTY ids (#617, [`promoted_bubble_is_burial_evidence`]),
/// so [`superseded_ids`] cannot select it and nothing is deleted — yet the arm
/// still sent, and the reader got the body twice: once in the media-bearing rich
/// intermediate and once in the fallback. The second copy's `📎` marker also
/// pointed nowhere, because the document rode the first.
///
/// Composition with [`superseded_ids`] is deliberate: the two answer different
/// questions about the same list. `superseded_ids` names what may be DELETED;
/// this names whether there is anything left to REPLACE. When it is true the
/// send is skipped, and `superseded_ids` is still consulted for the bubbles the
/// surviving copy supersedes.
///
/// Pure + free for the same reason as its neighbours: both directions are
/// testable without a live bot.
pub(crate) fn fallback_would_duplicate(bubbles: &[SentBubble], rich_text: &str) -> bool {
    let norm_final = normalize_for_dedup(rich_text);
    bubbles
        .iter()
        .any(|b| b.ids.is_empty() && normalize_for_dedup(&b.text) == norm_final)
}

/// The documents the intermediates being superseded already delivered, as
/// `(path, bubble id)` (#1939).
///
/// The rich fallback's own `file_links` is built from the FINAL leg's `delivered`
/// list, which is empty whenever the rich plane owns documents — nothing was
/// sent, so nothing could be linked. But the documents did reach the chat, in an
/// intermediate, and their addresses are recorded on the bubble that delivered
/// them. Restricted to the bubbles the fallback actually supersedes: a
/// narration bubble's documents belong to that bubble, which survives.
pub(crate) fn intermediate_file_links(
    bubbles: &[SentBubble],
    rich_text: &str,
) -> Vec<(std::path::PathBuf, i32)> {
    let norm_final = normalize_for_dedup(rich_text);
    bubbles
        .iter()
        .filter(|b| normalize_for_dedup(&b.text) == norm_final)
        .flat_map(|b| b.delivered_files.iter().cloned())
        .collect()
}

/// The files an intermediate's SCAN resolved but the rich plane did NOT take
/// (#779).
///
/// The SCAN is the source of "every file this reply referenced", because it is
/// the walk that saw every reference and it always resolves one whether or not
/// the rich plane will carry it. The rich walk's `entries` are then the
/// subtraction: since #820 a document that inlines leaves an entry, so a list
/// derived from `entries` alone would name only the INLINED files and drop
/// exactly the ones that need a bubble. Read off the scan, the skipped set is
/// then narrowed twice:
///
/// - by the rich plane's own entries — those ride the media array and must not
///   ship a second time as their own bubble;
/// - by `delivered`, the turn's delivered-media list — a path already in the
///   chat from an earlier bubble is the #502/#1916 double-send the final leg's
///   floor also guards against.
///
/// Pure so the predicate can be tested without a bot: the caller reads
/// `delivered` under the streaming lock and hands it in.
pub(crate) fn files_the_rich_plane_skipped(
    scan: &crate::utils::image::LocalFileScan,
    rich_entries: &[crate::utils::image::ResolvedFileRef],
    delivered: &[std::path::PathBuf],
) -> Vec<crate::utils::image::LocalFile> {
    scan.attachments
        .iter()
        .filter(|f| {
            !rich_entries.iter().any(|e| e.file.path == f.path) && !delivered.contains(&f.path)
        })
        .cloned()
        .collect()
}

/// The two halves of one intermediate turn's media partition (#465), plus the
/// image family's second rewrite (#732).
///
/// The image and video walks are one partition, not two independent scans: a
/// reference belongs to exactly one family, and only the pair can say which.
/// They travel as one value for that reason — and because taking them as two
/// more positional parameters would push the delivery below to nine
/// arguments, past the point a positional list stays readable
/// (`clippy::too_many_arguments`). #1918 adds the file family's rich walk, the
/// third of the same partition.
pub(crate) struct IntermediateMedia<'a> {
    /// The image family's rewrite for the RICH plane. Built on the video
    /// family's rich form (`vw.rich`), so both families' `tg://` references
    /// survive in `rich` for the media array to answer — a `tg://video` target
    /// classifies as a media ref, so the image walk leaves it verbatim.
    pub(crate) rich_images: &'a crate::utils::image::LocalImageRewrite,
    /// The image family's rewrite for the HTML plane and the dedup record.
    /// Built on the video family's stripped form (`vw.stripped`), so NEITHER
    /// family's reference survives: the HTML plane has no media array and would
    /// ship a `tg://` reference as dead visible markdown (#732).
    pub(crate) stripped_images: &'a crate::utils::image::LocalImageRewrite,
    /// The video family's rewrite. Its entries ride the rich media array beside
    /// the pictures, each carrying its own `MediaKind::Video`; only when the
    /// rich send is refused does a clip fall back to its own bubble.
    pub(crate) videos: &'a crate::utils::image::LocalVideoRewrite,
    /// The file family's rewrite for the RICH plane (#1918, live again #820).
    /// Built on the image family's rich form, so every family's `tg://`
    /// reference survives in `rich` for the shared media array to answer, and
    /// since #820 it records a real `tg://document` reference plus its entry per
    /// file, so a document inlines like a picture. `entries` is no longer empty
    /// by construction: it is empty only when the family declined every
    /// reference — a file this turn already delivered, or a link that never
    /// resolved — and those are exactly the references that keep the
    /// `📎 <label>` marker and fall to the detached floor. There is no file the
    /// family refuses: #823 deleted the last such carve-out, the `.md` that
    /// `inline_markdown_documents` used to hold out.
    pub(crate) rich_files: &'a crate::utils::image::LocalFileRewrite,
}

/// Deliver a promoted intermediate as its own message (rich-first, HTML
/// fallback) and record it in `sent_bubbles` so the final-response dedup will
/// not resend it and the supersession cleanup knows which ids it occupies.
/// Returns true when something was delivered.
///
/// Takes the rewrites WHOLE rather than as `&str`s (#502) so no call site can
/// hand this function the wrong text form. That matters: the rich form carries
/// `tg://photo?id=imgN` AND `tg://video?id=vidN` references that only resolve
/// against the media array sent with it, while the stripped form is the shape
/// the HTML fallback and the dedup record need — the HTML plane has no media
/// array and would ship a `tg://` reference as dead visible markdown.
///
/// [`IntermediateMedia`] carries all FOUR rewrites — see that type for why they
/// travel as one value rather than as more parameters.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn deliver_intermediate_message(
    session_id: Uuid,
    bot: &Bot,
    chat: ChatId,
    thread_id: Option<teloxide::types::ThreadId>,
    streaming: &Arc<std::sync::Mutex<StreamingState>>,
    tg: &super::state::TelegramState,
    base_dir: &std::path::Path,
    walks: IntermediateMedia<'_>,
) -> bool {
    let rw_rich = walks.rich_images;
    let rw_stripped = walks.stripped_images;
    let vw = walks.videos;
    // #690 follow-up (#980): re-expand a collapsed table once, up front, so the
    // dedup record, the rich send and the HTML fallback all see the same
    // expanded shape. The HTML path reflows again internally but is idempotent.
    let stripped_expanded = super::rich::reflow_collapsed_tables(&rw_stripped.stripped);
    // #1918: the FILE family's rich form is the body's source, and since #820 it
    // carries a `tg://document` reference per file beside the image and video
    // families' refs — the shared media array below answers all three kinds in
    // one send. A file the family declined still comes back as the `📎 <label>`
    // marker, which the array has nothing to answer, and the detached file floor
    // is the leg that puts a bubble behind it.
    //
    // The HTML fallback and the dedup record keep the MARKER form, deliberately:
    // that plane has no media array, so a `tg://document` reference there would
    // ship as dead visible markdown — and a marker at least names the document
    // the reader is about to get as its own bubble.
    let rich_expanded = super::rich::reflow_collapsed_tables(walks.rich_files.rich.as_str());
    let stripped_files =
        crate::utils::extract_local_files(stripped_expanded.as_str(), Some(base_dir));
    let rich = rich_expanded.as_str();
    let text = stripped_files.text.as_str();
    {
        let s = streaming.lock().unwrap_or_else(|e| e.into_inner());
        if s.sent_bubbles.iter().any(|prev| prev.text == text) {
            return true;
        }
    }

    // Read the resolved bytes ONCE for the rich media array. A read that fails
    // here is an honest failure for the notice, never a panic — the reference
    // validated seconds ago, but a file can disappear between the two.
    //
    // The failure list is the SHARED one (`intermediate_failures`), not
    // `rw_stripped.failures` alone: the two walks are two halves of one
    // partition, and only the pair knows which reference each family actually
    // claimed (#465).
    //
    // #732: the clip rides the rich media array BESIDE the pictures, exactly as
    // it does on the final leg. What makes that possible is the base this path's
    // image walk is given: `rw_rich` is built on `vw.rich`, so the video
    // family's `![clip](tg://video?id=vidN)` reference survives into the body
    // the rich plane sends, and the array entry below answers it. An entry whose
    // reference is absent is exactly what `neutralize_orphan_photo_refs` defuses
    // (`mermaid.rs:1285`), which is why the RICH-plane base is the one the media
    // array must be paired with.
    //
    // The clip's own bubble is not gone — it MOVED, into the HTML fallback at
    // the bottom of this function, where it is reached only when the rich send
    // returned `None`. The floor helper is the same one the final leg uses, so
    // kind selection, captions, telemetry and failure reasons cannot drift
    // between the two (#502). `vw.entries` already excludes anything this turn
    // has delivered, so a repeated intermediate cannot ship a clip twice.
    let mut failures = super::delivery::intermediate_failures(rw_stripped, vw);
    // #1918: the documents' read failures are their OWN list, exactly as they are
    // on the final leg — the notice names the family, so a document that could
    // not be read must not be answered with "Image not attached".
    let mut file_failures: Vec<LocalImageFailure> = Vec::new();
    let mut media: Vec<super::rich::mermaid::MediaEntry> = Vec::new();
    let (entries, image_failures, _) = super::delivery::read_media_entries(
        &rw_rich.entries,
        super::rich::mermaid::MediaKind::Photo,
        "promoted image",
        |_| None,
    )
    .await;
    media.extend(entries);
    failures.extend(image_failures);
    // #732: the clips ride the SAME array, each carrying its own kind so the
    // builder emits the string that matches the bytes — exactly as the final
    // leg does. Their `tg://video?id=vidN` references are present in `rich`
    // because it was built on the video family's rich form (`rw_rich`). A read
    // that fails here joins the failure list, never a panic.
    let (entries, video_failures, delivered_video_paths) = super::delivery::read_media_entries(
        &vw.entries,
        super::rich::mermaid::MediaKind::Video,
        "promoted video",
        |_| None,
    )
    .await;
    media.extend(entries);
    failures.extend(video_failures);

    // #1918: the documents ride the SAME array, each carrying its own kind and
    // the file's OWN name, which is what makes a document inline (#820). The
    // read is live again: #801 had emptied the producer, which left this as a
    // guard over an always-empty list. It must stay a read and not a bypass —
    // the entry's bytes are what the `tg://document` reference in the body
    // resolves against, and shipping the same bytes twice (inline AND floor) is
    // the failure mode to avoid. A read that fails here joins the failure list,
    // never a panic.
    let (entries, file_read_failures, file_read_paths) = super::delivery::read_media_entries(
        &walks.rich_files.entries,
        super::rich::mermaid::MediaKind::Document,
        "promoted file",
        |entry| Some(super::delivery::document_part_name(&entry.file.path)),
    )
    .await;
    media.extend(entries);
    file_failures.extend(file_read_failures);
    // The entries whose bytes actually READ — the ONE list this read produced
    // (#1918 review f10). Rebuilding it from `rich_files.entries` wholesale
    // would hand `send_local_files` the unreadable ones too, and it would report
    // each of them a second time — the same file, the same noun, two notices.
    // `file_read_paths` is consumed here and nowhere else: every path list below
    // is derived from THIS list, so the read set has one home instead of a
    // `Vec<PathBuf>` twin travelling beside it.
    let readable_files: Vec<crate::utils::image::LocalFile> = walks
        .rich_files
        .entries
        .iter()
        .filter(|entry| file_read_paths.contains(&entry.file.path))
        .map(|entry| entry.file.clone())
        .collect();
    // #779: the documents the RICH plane did NOT take — since #820 a minority,
    // not every one of them: a markdown file under the toggle, a file already
    // delivered this turn, or a reference the family declined. Such a reference
    // comes back as the plain `📎 <label>` marker with NO entry in
    // `rich_files.entries`, so a list derived from those entries alone has no
    // leg on EITHER plane: the marker is emitted with nothing behind it and no
    // address to link to — the dead-anchor shape the owner reported on bubble
    // 93966. The predicate lives in `files_the_rich_plane_skipped` above, where
    // it is unit-tested.
    let skipped_files: Vec<crate::utils::image::LocalFile> = {
        let delivered = {
            let s = streaming.lock().unwrap_or_else(|e| e.into_inner());
            s.delivered_image_paths.clone()
        };
        files_the_rich_plane_skipped(&stripped_files, &walks.rich_files.entries, &delivered)
    };

    // An image the bubble announced must not vanish silently when it cannot be
    // read: the notice rides the same bubble the model wrote (#502). The
    // documents get their own notice under their own noun (#1918) — same rule,
    // different family, which is why the wording is not shared.
    // #779: the documents the rich plane skipped ship BEFORE the body that names
    // them, so the marker can point at a bubble that already exists. Shipping
    // them after would leave the link dangling for as long as the body takes to
    // land — and the body is what carries the marker.
    let (skipped_delivered, skipped_refused): (
        Vec<super::delivery::DeliveredFile>,
        Vec<LocalImageFailure>,
    ) = if skipped_files.is_empty() {
        (Vec::new(), Vec::new())
    } else {
        super::delivery::send_local_files(session_id, bot, chat, thread_id, &skipped_files).await
    };
    file_failures.extend(skipped_refused);
    // #779: record these the moment they land, NOT inside the rich arm below.
    // The send above happens whatever the rich body does, so a rich send that
    // returns `None` still leaves these files in the chat — and the HTML
    // fallback's re-filter reads this list to avoid shipping a second copy.
    // Recording them only on the success path would double-send every skipped
    // file whenever the rich plane declined the body.
    if !skipped_delivered.is_empty() {
        let mut s = streaming.lock().unwrap_or_else(|e| e.into_inner());
        s.delivered_image_paths
            .extend(skipped_delivered.iter().map(|file| file.path.clone()));
    }
    // The marker the file walk left in `rich` carries the same bytes the scan
    // recorded (`push_file_marker` is the single home of its shape), so the link
    // pass finds it. A path with no link — a refused file, or a chat kind with
    // no message-link form — keeps its plain marker, which is honest: the marker
    // still names the document sitting below it.
    let rich_linked = super::delivery::link_file_markers(
        rich,
        &stripped_files,
        &super::delivery::delivered_file_links(&skipped_delivered, chat.0, thread_id),
    );
    let body = crate::utils::append_failure_notice(&rich_linked, &failures);
    let body = crate::utils::append_file_failure_notice(&body, &file_failures);

    if let Some(sent) =
        try_send_intermediate_rich(tg, session_id, bot, chat, thread_id, &body, &media).await
    {
        let id = sent.message_id;
        // ── #923: subtract against the WIRE, not against the request ────────
        //
        // Every line below used to read the request: `readable_files` is the
        // set whose BYTES WERE READ, and a `200` was taken as proof the API
        // attached them. It is not proof. A document entry the server discards
        // silently comes back with `rich_message.documents: []` and no error
        // (measured: msg 103595, `📎` marker with nothing behind it, turn
        // settled as success), and the final leg then never shipped it either
        // because this very block had already recorded the path as delivered —
        // the double-send guard turned one false receipt into a permanent loss.
        //
        // So the paths recorded as delivered are the CONFIRMED ones, and every
        // document the response does not name ships as its own bubble right
        // here, below the body that names it. That bubble is the document's
        // address: its id goes into `delivered_files` so the marker can point
        // at it exactly as it does for the entries that rode the array.
        // A response with no `rich_message` object at all is a shape we cannot
        // read: say so once, and keep the request-side assumption rather than
        // re-sending every document on a guess.
        if sent.receipt.is_unconfirmed() && !readable_files.is_empty() {
            tracing::debug!(
                "Telegram: intermediate rich response carried no rich_message — delivery of \
                 {} document(s) is UNCONFIRMED, keeping the request-side assumption (#923)",
                readable_files.len()
            );
        }
        let unbound_files =
            super::delivery::documents_the_response_did_not_bind(&readable_files, &sent.receipt);
        let (unbound_delivered, unbound_refused) = if unbound_files.is_empty() {
            (Vec::new(), Vec::new())
        } else {
            tracing::warn!(
                "Telegram: rich response did not bind {} document(s) the request carried — \
                 shipping them detached (#923): {}",
                unbound_files.len(),
                unbound_files
                    .iter()
                    .map(|file| file.path.display().to_string())
                    .collect::<Vec<_>>()
                    .join(", ")
            );
            super::delivery::send_local_files(session_id, bot, chat, thread_id, &unbound_files)
                .await
        };
        // A document the detached floor ALSO refused is a real loss, and it
        // rides the SAME report a sacrificed entry takes (#897): the guard
        // line plus the one synthetic correction turn. No new silent path.
        if !unbound_refused.is_empty() {
            let lost: Vec<super::rich::SacrificedEntry> = unbound_files
                .iter()
                .filter(|file| {
                    unbound_refused
                        .iter()
                        .any(|failure| failure.resolved.as_ref() == Some(&file.path))
                })
                .map(|file| {
                    let name = super::delivery::document_part_name(&file.path);
                    let id = walks
                        .rich_files
                        .entries
                        .iter()
                        .find(|entry| entry.file.path == file.path)
                        .map(|entry| entry.id.clone())
                        .unwrap_or_else(|| name.clone());
                    super::rich::SacrificedEntry {
                        id,
                        name: Some(name),
                        kind: super::rich::mermaid::MediaKind::Document,
                    }
                })
                .collect();
            super::delivery::report_rich_plane_sacrifices(
                tg,
                session_id,
                &lost,
                &[],
                "a progress update",
            );
        }
        // The bubble is non-sticky burial evidence (#1150): the flow block must
        // restick below its own output on the next append.
        tg.note_bot_bubble(chat.0, id.0);
        let mut s = streaming.lock().unwrap_or_else(|e| e.into_inner());
        // #617: only a bubble that carried NO media is burial evidence. A bubble
        // that carried a local image holds the only copy of that picture — the
        // rich-fallback cleanup deletes the ids a bubble carries, and the final
        // leg has already skipped these paths, so a delete would remove a picture
        // the user has already been shown. Such a bubble records EMPTY ids, which
        // is also what keeps it out of the #620 delete set.
        let ids = if promoted_bubble_is_burial_evidence(media.len()) {
            vec![id]
        } else {
            Vec::new()
        };
        // #1939: the documents rode THIS bubble's media array, so this bubble is
        // their address — the fallback leg needs it to point the `📎` marker at
        // something the reader can open. Recorded before the paths move into
        // `delivered_image_paths` below.
        // #779: the skipped documents did NOT ride this array — each has a
        // bubble of its own from above, so its OWN id is its address. Recorded
        // in the same list so the final leg's `intermediate_file_links` can
        // re-point a marker the closing answer repeats, exactly as it does for
        // the entries that rode the array (#1939).
        // #923: only the CONFIRMED documents ride this bubble. An unbound one
        // has a bubble of its own (below), and pointing its marker here would
        // name a message that does not hold it.
        let mut delivered_files: Vec<(std::path::PathBuf, i32)> = readable_files
            .iter()
            .filter(|file| {
                !unbound_files
                    .iter()
                    .any(|unbound| unbound.path == file.path)
            })
            .map(|file| (file.path.clone(), id.0))
            .collect();
        delivered_files.extend(
            skipped_delivered
                .iter()
                .map(|file| (file.path.clone(), file.message_id)),
        );
        // The detached floor's own bubbles are their files' addresses.
        delivered_files.extend(
            unbound_delivered
                .iter()
                .map(|file| (file.path.clone(), file.message_id)),
        );
        s.sent_bubbles.push(SentBubble {
            text: text.to_string(),
            ids,
            delivered_files,
        });
        // Record the paths that just rode this bubble, so neither a later
        // intermediate nor the final leg ships the same media twice (#502).
        // The API's own success is the receipt here: the bytes went out with
        // this request.
        //
        // One list for both families (#465): a path is either already in the
        // chat or it is not, whichever plane put it there, so the delivered-media
        // record is not split by kind. #732: the clips rode THIS request's media
        // array, so they are recorded here beside the pictures — the only copy
        // of each clip is now in the rich message the reader was shown.
        for entry in &rw_rich.entries {
            s.delivered_image_paths.push(entry.image.path.clone());
        }
        s.delivered_image_paths.extend(delivered_video_paths);
        // #1918: and the documents, for the same reason — the only copy of each
        // is now in the rich message the reader was shown, so the final leg's
        // floor must not ship it a second time as its own bubble.
        //
        // #923: CONFIRMED ones only. A document the response did not bind was
        // NOT shown inline; its copy is the detached bubble above, and it is
        // recorded from that send's own result — recording it here on the
        // strength of the request is the false receipt this issue is about.
        s.delivered_image_paths.extend(
            readable_files
                .iter()
                .filter(|file| {
                    !unbound_files
                        .iter()
                        .any(|unbound| unbound.path == file.path)
                })
                .map(|file| file.path.clone()),
        );
        s.delivered_image_paths
            .extend(unbound_delivered.iter().map(|file| file.path.clone()));
        return true;
    }

    // ── HTML fallback ───────────────────────────────────────────────────────
    // Uses the STRIPPED form, never a re-strip of the rich form: the HTML plane
    // has no media array, and `record_candidate` leaves a `tg://photo?id=` ref
    // verbatim (it classifies as MediaRef), so rendering the rich form here
    // would show the user dead markdown where the picture should be. The same
    // holds for `tg://video?id=` (#732) — `rw_stripped` is built on the video
    // family's stripped form, so NEITHER family's reference reaches this plane.
    //
    // The media is not lost on this plane either (#502): each resolved image
    // ships as its own bubble through the SAME helper the final leg uses, so
    // the two cannot drift on kind selection, captions or failure reasons.
    // #732: the clips ship here TOO — this is the site their bubble MOVED to,
    // from the pre-text send the rich path used to make unconditionally. It is
    // reached only when the rich send returned `None`, which is exactly when the
    // clip has nowhere else to go: it cannot ride an array this plane does not
    // have. Each family keeps its own helper and its own refusal list.
    let mut plain = crate::utils::append_failure_notice(text, &failures);
    let images: Vec<crate::utils::image::LocalImage> = rw_stripped
        .entries
        .iter()
        .map(|e| e.image.clone())
        .collect();
    let (delivered, refused) =
        super::delivery::send_local_images(session_id, bot, chat, thread_id, &images).await;
    if !delivered.is_empty() {
        let mut s = streaming.lock().unwrap_or_else(|e| e.into_inner());
        s.delivered_image_paths.extend(delivered);
    }
    plain = crate::utils::append_failure_notice(&plain, &refused);
    let videos: Vec<crate::utils::image::LocalVideo> =
        vw.entries.iter().map(|e| e.video.clone()).collect();
    let (delivered_videos, refused_videos) =
        super::delivery::send_local_videos(session_id, bot, chat, thread_id, &videos).await;
    if !delivered_videos.is_empty() {
        let mut s = streaming.lock().unwrap_or_else(|e| e.into_inner());
        s.delivered_image_paths.extend(delivered_videos);
    }
    // A clip the channel refused is an honest failure of the same turn, and it
    // rides the text bubble the reader is about to get — never a silent drop.
    plain = crate::utils::append_failure_notice(&plain, &refused_videos);
    // #1918: the documents ship here TOO — this is the site their bubble moved
    // to, reached only when the rich send returned `None`, which is exactly when
    // the document has nowhere else to go: it cannot ride an array this plane
    // does not have. Same helper as the final leg's floor, so kind selection,
    // the file's own name and the failure reasons cannot drift between them.
    // Only the files whose bytes were READ reach this floor. The unreadable
    // ones are already in `file_failures` above; handing them to
    // `send_local_files` as well would report each of them twice under the same
    // noun.
    // #779: this plane's floor ships what the rich plane skipped TOO. The
    // pre-#779 line sent `readable_files` alone — the rich plane's OWN entry
    // list — so a markdown document the plane declined had no leg here either,
    // which is the dead-anchor defect on the plane that actually renders the
    // marker. Upstream's floor ships the whole scan for exactly this reason
    // ("a marker with no delivery behind it would point at a file that never
    // reaches the chat"); our port kept only the entries half.
    //
    // Re-filtered against the turn's delivered list because the rich arm above
    // may have shipped these already, before its own send failed — and a second
    // copy is the #502/#1916 double-send the final leg's floor guards against.
    let fallback_files: Vec<crate::utils::image::LocalFile> = {
        let delivered = {
            let s = streaming.lock().unwrap_or_else(|e| e.into_inner());
            s.delivered_image_paths.clone()
        };
        let mut files = readable_files.clone();
        files.extend(
            skipped_files
                .iter()
                .filter(|f| !delivered.contains(&f.path))
                .cloned(),
        );
        files
    };
    let (delivered_files, refused_files) =
        super::delivery::send_local_files(session_id, bot, chat, thread_id, &fallback_files).await;
    if !delivered_files.is_empty() {
        let mut s = streaming.lock().unwrap_or_else(|e| e.into_inner());
        s.delivered_image_paths
            .extend(delivered_files.iter().map(|f| f.path.clone()));
    }
    // #1918: the documents that failed ride ONE notice. The refused ones (the
    // channel would not take them) and the unreadable ones (their bytes never
    // reached either send) are the same fault to the reader, so two consecutive
    // calls printed two lines for one problem (#1918 review f11).
    // #779: link the markers whose documents just shipped. The links are read
    // off the SEND's own result — its id is the bubble the chat actually has —
    // and merged with whatever the rich arm delivered above, since that leg ran
    // before its own body send failed and those bubbles remain the reader's
    // address for their files. `link_file_markers` looks a link up BY PATH and
    // leaves every marker it has no link for plain, so the merge cannot
    // mis-point one.
    let fallback_links: Vec<(std::path::PathBuf, String)> = {
        let mut links = super::delivery::delivered_file_links(&delivered_files, chat.0, thread_id);
        for file in &skipped_delivered {
            if links.iter().any(|(path, _)| path == &file.path) {
                continue;
            }
            if let Some(link) =
                super::delivery::file_message_link(chat.0, thread_id, file.message_id)
            {
                links.push((file.path.clone(), link));
            }
        }
        links
    };
    plain = super::delivery::link_file_markers(&plain, &stripped_files, &fallback_links);
    // #779: a file the rich arm refused is re-attempted by the floor above (it
    // is not in the delivered list), so its refusal arrives twice — once from
    // each attempt. One line per file, keeping the FIRST reason: the second
    // attempt's is the same fault told twice (#1918 review f11).
    let mut all_file_failures = refused_files;
    all_file_failures.extend(file_failures);
    let mut deduped_failures: Vec<LocalImageFailure> = Vec::new();
    for failure in all_file_failures {
        if deduped_failures
            .iter()
            .any(|kept| kept.raw == failure.raw && kept.resolved == failure.resolved)
        {
            continue;
        }
        deduped_failures.push(failure);
    }
    plain = crate::utils::append_file_failure_notice(&plain, &deduped_failures);

    // Resolve fences here too (#1142 parity): when the rich path rejected the
    // message, the HTML fallback must still render the diagram instead of
    // shipping raw fence text. Identical to markdown_to_telegram_html when
    // the feature is off or no fence is present.
    let html = super::rich::markdown_to_html_mermaid(&plain).await;
    if html.is_empty() {
        return false;
    }
    let mut sent_ids: Vec<MessageId> = Vec::new();
    for chunk in split_message(&html, 4096) {
        match send_html_or_plain(bot, chat, thread_id, chunk, "turn", None).await {
            Ok(id) => {
                tg.note_bot_bubble(chat.0, id.0);
                sent_ids.push(id);
            }
            Err(e) => {
                tracing::warn!("Telegram: rich-intermediate send failed ({e})");
                return false;
            }
        }
    }
    let mut s = streaming.lock().unwrap_or_else(|e| e.into_inner());
    // ONE text, N ids — the HTML plane chunks a single bubble across as many
    // messages as 4096 chars requires. Pairing them here is the whole point of
    // `SentBubble`: two parallel vectors could not say which ids carry which
    // text, which is what made the #620 over-delete unfixable at the cleanup.
    s.sent_bubbles.push(SentBubble {
        text: text.to_string(),
        ids: sent_ids,
        // #1939: on this plane each document shipped as its OWN bubble from the
        // file floor above, so the fallback leg cannot derive their addresses
        // from this bubble's ids — they travel here instead.
        delivered_files: delivered_files
            .iter()
            .map(|file| (file.path.clone(), file.message_id))
            // #779: and the documents the rich arm shipped before its body send
            // failed — those bubbles are their address too, and the final leg
            // must be able to re-point a marker the closing answer repeats.
            .chain(
                skipped_delivered
                    .iter()
                    .map(|file| (file.path.clone(), file.message_id)),
            )
            .collect(),
    });
    true
}

/// Threshold for treating a Telegram 429 as a "long rate-limit" (#1110).
///
/// When Telegram returns `Retry-After: N` where N > this threshold, the chat
/// is flood-banned for hours (28442s = 7.9 hours observed). Retrying the
/// send ladder burns 90 seconds (3 × 30s clamped wait) for no gain: the
/// window won't clear in that time. Instead, bail immediately and let the
/// caller surface the rate-limit to the user.
///
/// One hour is the boundary: typical flood windows (placeholder-edit churn,
/// command bursts) are seconds and stay under the inline cap. Anything over
/// an hour is a multi-hour ban, not a throttle.
const LONG_RATE_LIMIT_THRESHOLD: std::time::Duration = std::time::Duration::from_secs(3600);

/// Run a Telegram send, waiting out `RetryAfter` (429) up to 3 attempts.
///
/// Command replies are programmatic: a per-chat rate limit (typically a
/// streaming turn editing its placeholder into the same chat) must DELAY
/// them, never drop them. The command branches used a bare `.await?`, so
/// the 429 propagated out of the handler and the reply vanished with a
/// single error log line — /models looked "stuck" while a turn streamed
/// and worked right after it completed (#297). Non-429 errors and
/// exhausted retries still propagate to the caller.
///
/// Long rate-limits (>1 hour) bail immediately without retrying (#1110).
pub(crate) async fn send_retrying_rate_limit<T, F, Fut>(
    what: &str,
    mut send: F,
) -> std::result::Result<T, teloxide::RequestError>
where
    F: FnMut() -> Fut,
    Fut: std::future::IntoFuture<Output = std::result::Result<T, teloxide::RequestError>>,
{
    const MAX_RETRIES: u32 = 3;
    let mut attempt = 0u32;
    loop {
        match send().await {
            Err(teloxide::RequestError::RetryAfter(secs)) => {
                let requested = secs.duration();
                // Long rate-limit (>1 hour): bail immediately, don't retry (#1110).
                // The chat is flood-banned for hours; retrying burns 90s for no gain.
                if requested > LONG_RATE_LIMIT_THRESHOLD {
                    tracing::error!(
                        "Telegram: {what} long rate-limit ({}s > {}s threshold) — bailing immediately, \
                         no retry ladder (#1110)",
                        requested.as_secs(),
                        LONG_RATE_LIMIT_THRESHOLD.as_secs()
                    );
                    return Err(teloxide::RequestError::RetryAfter(secs));
                }
                if attempt < MAX_RETRIES {
                    attempt += 1;
                    let outcome = super::rate_limit::wait_out(
                        what,
                        requested,
                        &format!(" (attempt {attempt}/{MAX_RETRIES})"),
                        None,
                    )
                    .await;
                    if matches!(outcome, super::rate_limit::WaitOutcome::Deferred) {
                        return Err(teloxide::RequestError::RetryAfter(secs));
                    }
                } else {
                    tracing::error!(
                        "Telegram: {what} still rate-limited after {MAX_RETRIES} retries ({}s) — giving up",
                        requested.as_secs()
                    );
                    return Err(teloxide::RequestError::RetryAfter(secs));
                }
            }
            // No success line here (review F1): the wrapper is generic and
            // has no correlation fields, so its line carried nothing the
            // chokepoint telemetry doesn't already say with full fields.
            other => return other,
        }
    }
}

pub(crate) async fn send_html_or_plain(
    bot: &Bot,
    chat_id: ChatId,
    thread_id: Option<teloxide::types::ThreadId>,
    html: &str,
    origin: &str,
    reply_to: Option<i32>,
) -> std::result::Result<MessageId, teloxide::RequestError> {
    // G3 send pacing (#1211): the universal outbox ladder funnels cron
    // deliveries, tool sends and chunked replies through here, so the
    // ~1/s + 18/min per-forum pacer applies at this one seam. DMs pass
    // through untouched; pacing delays, never drops (#297).
    super::governor::pace_send(chat_id).await;
    // Correlation telemetry (#1085 P1a, review F8): this is the chokepoint
    // carrying chunked final replies, command acks and error notices.
    // `origin` is threaded by the caller (turn | tool | cron | system) so
    // an outbox/cron send is never mislabeled "turn". Every exit logs;
    // metadata only, never content.
    let thread = thread_id.map(|t| t.0.0);
    let hash8 = super::telemetry::content_hash8(html);
    let len = html.len();
    let log_ok = |path: &str, m: &MessageId, len: usize, hash8: &str| {
        super::telemetry::log_send_success(
            origin,
            "-",
            "-",
            "html_or_plain",
            path,
            chat_id.0,
            thread,
            m.0,
            len,
            hash8,
        );
    };
    // HTML rides the shared retry ladder (#1085 P1b R1): up to 3 attempts
    // with `rate_limit::wait_out` between them (#297 delay-never-drop),
    // matching every other send path — previously this hand-rolled a single
    // retry. Only a final failure falls back to plain text, and the
    // fallback rides the same ladder so a 429 cannot drop it either.
    // `reply_to` (optional) attaches Telegram reply_parameters so the same
    // seam carries tool-reply targeting without a separate writer (#1230).
    match send_retrying_rate_limit("HTML send", || {
        let mut req = message_in_thread(bot, chat_id, thread_id, html);
        if let Some(mid) = reply_to {
            req = req.reply_parameters(ReplyParameters::new(MessageId(mid)));
        }
        req.parse_mode(ParseMode::Html)
    })
    .await
    {
        Ok(m) => {
            log_ok("html", &m.id, len, &hash8);
            Ok(m.id)
        }
        Err(e) => {
            tracing::warn!("Telegram: HTML send failed after retries ({e}), sending as plain text");
            let plain = strip_html_tags(html);
            // Review F2: hash and len must describe the text that actually
            // landed on the wire (the stripped plain text), not the HTML
            // source — a duplicate-correlation query must match payloads.
            let plain_hash8 = super::telemetry::content_hash8(&plain);
            let plain_len = plain.len();
            match send_retrying_rate_limit("plain fallback", || {
                let mut req = message_in_thread(bot, chat_id, thread_id, plain.as_str());
                if let Some(mid) = reply_to {
                    req = req.reply_parameters(ReplyParameters::new(MessageId(mid)));
                }
                req
            })
            .await
            {
                Ok(m) => {
                    log_ok("plain_fallback", &m.id, plain_len, &plain_hash8);
                    Ok(m.id)
                }
                Err(e2) => {
                    super::telemetry::log_send_failure(
                        origin,
                        "-",
                        "-",
                        "html_or_plain",
                        "plain_fallback",
                        chat_id.0,
                        thread,
                        plain_len,
                        &plain_hash8,
                        &e2.to_string(),
                    );
                    Err(e2)
                }
            }
        }
    }
}
