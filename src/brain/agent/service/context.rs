use super::builder::AgentService;
use super::prompt_file::{BodyValues, CompactionPrompts};
use crate::brain::agent::context::{AgentContext, CompactionScope};
use crate::brain::agent::error::{AgentError, Result};
use crate::brain::agent::stamp_repair::{marker_head, reconcile_done_next_stamp};
use crate::brain::provider::{ContentBlock, LLMRequest, Message, Provider};
use crate::services::{MessageService, SessionService};
use std::path::PathBuf;
use std::sync::Arc;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
pub struct ContextManifest {
    #[serde(default)]
    pub active_skills: Vec<String>,
    #[serde(default)]
    pub discard_skills: Vec<String>,
    #[serde(default)]
    pub required_tools: Vec<String>,
    /// Documents the session read whole that must survive the compaction
    /// (#831). Paths, never bodies: the re-injection at wake reads them again
    /// inside the retained-set budget, so a document that grew or was deleted
    /// between compaction and wake is handled by the read, not by a stale copy.
    #[serde(default)]
    pub retained_documents: Vec<String>,
}

/// Extract and parse a machine-readable `ContextManifest` from a compaction summary.
///
/// Searches for a fenced code block tagged `context-manifest` (or `context_manifest`),
/// and parses it either as YAML or JSON. Fails soft (returns `None`) if omitted or malformed.
pub fn parse_context_manifest(summary: &str) -> Option<ContextManifest> {
    let block = extract_manifest_block(summary)?;
    parse_manifest_text(&block)
}

fn extract_manifest_block(summary: &str) -> Option<String> {
    let mut in_block = false;
    let mut fence_char = '`';
    let mut fence_len = 3;
    let mut content = String::new();

    for line in summary.lines() {
        let trimmed = line.trim();
        if !in_block {
            if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
                let f_char = if trimmed.starts_with('`') { '`' } else { '~' };
                let flen = trimmed.chars().take_while(|&c| c == f_char).count();
                let tag = trimmed[flen..].trim().to_lowercase();
                if tag == "context-manifest" || tag == "context_manifest" {
                    in_block = true;
                    fence_char = f_char;
                    fence_len = flen;
                    continue;
                }
            }
        } else {
            let chars_count = trimmed.chars().take_while(|&c| c == fence_char).count();
            if chars_count >= fence_len && trimmed[chars_count..].trim().is_empty() {
                return Some(content);
            }
            content.push_str(line);
            content.push('\n');
        }
    }
    if in_block && !content.trim().is_empty() {
        return Some(content);
    }
    None
}

pub fn parse_manifest_text(text: &str) -> Option<ContextManifest> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(manifest) = serde_json::from_str::<ContextManifest>(trimmed) {
        return Some(manifest);
    }

    let mut manifest = ContextManifest::default();
    let mut current_section: Option<&str> = None;
    let mut found_any_key = false;

    // One table for the four keys. Each row is (key with colon, destination
    // vector); the trailing colon is kept so the `- item` arms below can match
    // the same spelling.
    for line in trimmed.lines() {
        let line_trimmed = line.trim();
        if line_trimmed.is_empty() || line_trimmed.starts_with('#') {
            continue;
        }

        let mut is_key_line = false;
        for (key, target) in [
            ("active_skills:", &mut manifest.active_skills),
            ("discard_skills:", &mut manifest.discard_skills),
            ("required_tools:", &mut manifest.required_tools),
            ("retained_documents:", &mut manifest.retained_documents),
        ] {
            if let Some(rest) = line_trimmed.strip_prefix(key) {
                current_section = Some(key);
                found_any_key = true;
                is_key_line = true;
                let strict = key != "retained_documents:";
                let rest_trimmed = strip_yaml_comment(rest.trim());
                if !rest_trimmed.is_empty() {
                    parse_inline_items(rest_trimmed, target, strict);
                }
                break;
            }
        }
        if is_key_line {
            continue;
        }

        if let Some(item) = line_trimmed.strip_prefix('-') {
            let item_clean = strip_yaml_comment(item.trim())
                .trim_matches('"')
                .trim_matches('\'')
                .trim();
            let strict = current_section != Some("retained_documents:");
            if is_manifest_item(item_clean, strict) {
                match current_section {
                    Some("active_skills:") => manifest.active_skills.push(item_clean.to_string()),
                    Some("discard_skills:") => {
                        manifest.discard_skills.push(item_clean.to_string());
                    }
                    Some("required_tools:") => manifest.required_tools.push(item_clean.to_string()),
                    Some("retained_documents:") => {
                        manifest.retained_documents.push(item_clean.to_string());
                    }
                    _ => {}
                }
            } else if !item_clean.is_empty() {
                tracing::warn!(
                    "compaction: ignoring manifest list item that is not an identifier: {:?}",
                    item_clean
                );
            }
        }
    }

    if found_any_key { Some(manifest) } else { None }
}

/// Strip a trailing YAML comment (`# …`) from a scalar.
///
/// A `#` opens a comment only at the start of the scalar or after whitespace —
/// `a#b` is one scalar. Manifest values are slugs and paths, so this
/// conservative rule is sufficient and needs no quoting model.
fn strip_yaml_comment(s: &str) -> &str {
    let bytes = s.as_bytes();
    for (i, b) in bytes.iter().enumerate() {
        if *b == b'#' && (i == 0 || bytes[i - 1].is_ascii_whitespace()) {
            return s[..i].trim_end();
        }
    }
    s.trim_end()
}

/// Whether `s` is a plausible manifest item rather than prose or a comment.
///
/// A skill slug, an aux path (`slug/file.md`, optionally `/`-prefixed) and a
/// tool name contain no whitespace, brackets or `#`. Rejecting anything else
/// stops a comment-only or prose value from being minted into a permanent
/// ACTIVE registration: #903 recorded
/// `active_skills: []   # no pending task identified…` as a literal slug, which
/// matched no installed skill and so could never be shed.
///
/// `strict = false` is for `retained_documents`, whose values are filesystem
/// paths and may legitimately contain spaces (`/root/My Docs/x.md`). Bracket
/// and `#` rejection still applies there — those never appear in a path and are
/// exactly what a leaked comment or prose looks like.
fn is_manifest_item(s: &str, strict: bool) -> bool {
    if s.is_empty() {
        return false;
    }
    if s.chars().any(|c| c == '[' || c == ']' || c == '#') {
        return false;
    }
    !strict || !s.chars().any(char::is_whitespace)
}

fn parse_inline_items(s: &str, target: &mut Vec<String>, strict: bool) {
    let s = s.trim();
    if s.starts_with('[') && s.ends_with(']') {
        let inner = &s[1..s.len() - 1];
        for part in inner.split(',') {
            let clean = part.trim().trim_matches('"').trim_matches('\'').trim();
            if is_manifest_item(clean, strict) {
                target.push(clean.to_string());
            } else if !clean.is_empty() {
                tracing::warn!(
                    "compaction: ignoring manifest inline item that is not an identifier: {:?}",
                    clean
                );
            }
        }
    } else {
        let clean = s.trim_matches('"').trim_matches('\'').trim();
        if is_manifest_item(clean, strict) {
            target.push(clean.to_string());
        } else if !clean.is_empty() {
            tracing::warn!(
                "compaction: ignoring manifest value that is not an identifier: {:?}",
                clean
            );
        }
    }
}

/// Resolve the `ContextManifest` to apply after a compaction summary.
///
/// Unlike [`parse_context_manifest`], this never returns `None`. A document
/// that carries no `context-manifest` fence resolves to the pruning-safe
/// default — keep every active skill, discard none, activate no lazy tool —
/// and the substitution is warned about, because a missing fence is a
/// degradation the reload path must not swallow silently (#1933).
pub fn resolve_context_manifest(summary: &str) -> ContextManifest {
    if let Some(manifest) = parse_context_manifest(summary) {
        return manifest;
    }
    tracing::warn!(
        "compaction: continuation document carried no `context-manifest` fence; \
         substituting the pruning-safe default (keep-all-active, discard none) — \
         `required_tools` left EMPTY (not derivable from the document)"
    );
    ContextManifest::default()
}

/// One `## N.` section of a continuation document, heading and body verbatim.
struct SummarySection {
    /// The heading line as written, e.g. `## 1. Chronological Analysis`.
    heading: String,
    /// Heading + body, byte-for-byte.
    text: String,
    /// True for blocks a woken agent cannot recover from the document alone.
    must_keep: bool,
}

/// The sections a trimmed document must never lose: the obligation (0), the
/// recovery playbook (7), the next step (8), the continuation message (9) and
/// the manifest (10) — plus every UNNUMBERED section, which is the preamble
/// before the first heading and, more importantly, all three harness decoration
/// blocks (`## PLAN STATE (harness)`, `## Running Sub-Agents`, `## Live
/// Background Work`, `## Documents read pre-compaction`). Those carry state a
/// woken agent cannot recover from
/// the document, so they are kept rather than guessed at.
///
/// Section 9 is here for the reason the trimmer's size ordering makes concrete
/// (#934): it is the SHORTEST load-bearing block, so sorting trimmable sections
/// by size descending reached it second, right after §1 — the guard destroyed
/// the wake-up message before it ever touched the prose the sessions ranked
/// least important. This guard is now the ONLY thing protecting §9 from the
/// trimmer: the trimmer sorts by `Reverse(text.len())` and never by position,
/// so §9's place in the prompt buys it nothing here.
///
/// Position stopped being a second door with #994: a document cut at the
/// summariser's output limit is DISCARDED WHOLE and a truncated-summary notice
/// is welded in its place, so no placement survives a cut — and the prompt's
/// ordering exists instead to keep the document short enough not to be cut
/// (cheap load-bearing blocks first, §1 last), which is a budget-allocation
/// argument, not a truncation-safety one.
fn is_must_keep_section(number: Option<u32>) -> bool {
    matches!(
        number,
        None | Some(0) | Some(7) | Some(8) | Some(9) | Some(10)
    )
}

/// Split a continuation document at its level-2 (`## `) headings, numbered or
/// not. Lossless: the concatenation of the returned sections is the input, byte
/// for byte. Fence-aware — a `##` line inside a code block is content, not a
/// heading.
fn split_summary_sections(summary: &str) -> Vec<SummarySection> {
    let mut sections: Vec<SummarySection> = Vec::new();
    let mut heading = String::new();
    let mut number: Option<u32> = None;
    let mut cur = String::new();
    let mut open: Option<(char, usize)> = None;

    for line in summary.split_inclusive('\n') {
        let trimmed = line.trim_start();
        let fence = if trimmed.starts_with("```") {
            Some('`')
        } else if trimmed.starts_with("~~~") {
            Some('~')
        } else {
            None
        };
        let in_fence_before = open.is_some();
        match (open, fence) {
            (None, Some(c)) => {
                open = Some((c, trimmed.chars().take_while(|&x| x == c).count()));
            }
            (Some((c, len)), Some(c2))
                if c == c2 && trimmed.chars().take_while(|&x| x == c).count() >= len =>
            {
                open = None;
            }
            _ => {}
        }

        if !in_fence_before && fence.is_none() && is_section_heading(line) {
            if !cur.is_empty() {
                sections.push(SummarySection {
                    heading: std::mem::take(&mut heading),
                    text: std::mem::take(&mut cur),
                    must_keep: is_must_keep_section(number),
                });
            }
            number = parse_section_number(line);
            heading = line.trim_end().to_string();
        }
        cur.push_str(line);
    }
    if !cur.is_empty() {
        sections.push(SummarySection {
            heading,
            text: cur,
            must_keep: is_must_keep_section(number),
        });
    }
    sections
}

/// Any level-2 heading line, numbered or not.
///
/// The trimmer has to treat UNNUMBERED headings as section boundaries too,
/// because the harness appends its own blocks that way: `## PLAN STATE
/// (harness)`, `## Running Sub-Agents` and `## Documents read pre-compaction`.
/// Splitting on `## N.` alone absorbed those blocks into the span of the
/// preceding numbered section, so stubbing that section destroyed decoration
/// the trimmer is documented never to reach. Measured on the #934 gate: a
/// fixture whose last section was a trimmable §1 lost its entire documents
/// list, while production masked the bug because its last section (§10) happens
/// to be must-keep. `### ` is excluded — a sub-heading is content, not a
/// boundary.
fn is_section_heading(line: &str) -> bool {
    line.starts_with("## ") && !line.starts_with("### ")
}

/// `## 3. Title` → `Some(3)`. Any other line, `### 3.` included, is `None`.
fn parse_section_number(line: &str) -> Option<u32> {
    let rest = line.strip_prefix("## ")?;
    let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
    if digits.is_empty() || !rest[digits.len()..].starts_with('.') {
        return None;
    }
    digits.parse().ok()
}

/// A dropped section's replacement: its heading, so the document still reads
/// as a document, and a pointer to where the content really lives.
fn section_stub(section: &SummarySection) -> String {
    if section.heading.is_empty() {
        return String::new();
    }
    format!(
        "{}\n[section omitted to fit the compaction budget — recover it from the session \
         store with `session_search`]\n\n",
        section.heading
    )
}

/// Remove the largest fenced code block from `text`, replacing it with a
/// one-line pointer. A fence is removed whole, never cut in half. `None`
/// when no fenced block remains.
fn remove_largest_fenced_block(text: &str) -> Option<String> {
    let lines: Vec<&str> = text.split_inclusive('\n').collect();
    let mut blocks: Vec<(usize, usize)> = Vec::new();
    let mut open: Option<(usize, char, usize)> = None;

    for (i, line) in lines.iter().enumerate() {
        let trimmed = line.trim_start();
        let fence = if trimmed.starts_with("```") {
            Some('`')
        } else if trimmed.starts_with("~~~") {
            Some('~')
        } else {
            None
        };
        match (open, fence) {
            (None, Some(c)) => {
                open = Some((i, c, trimmed.chars().take_while(|&x| x == c).count()));
            }
            (Some((start, c, len)), Some(c2))
                if c == c2 && trimmed.chars().take_while(|&x| x == c).count() >= len =>
            {
                blocks.push((start, i + 1));
                open = None;
            }
            _ => {}
        }
    }
    if let Some((start, _, _)) = open {
        blocks.push((start, lines.len()));
    }

    let (start, end) = blocks
        .into_iter()
        .max_by_key(|&(s, e)| lines[s..e].iter().map(|l| l.len()).sum::<usize>())?;

    let mut out = String::new();
    for (i, line) in lines.iter().enumerate() {
        if i == start {
            out.push_str(
                "[fenced block omitted to fit the compaction budget — read it from the file \
                 named above]\n",
            );
        } else if i < start || i >= end {
            out.push_str(line);
        }
    }
    Some(out)
}

/// The §0 status line the prompt mandates, matched case-insensitively so a
/// capitalisation slip is not read as a lost obligation.
fn has_obligation_status(summary: &str) -> bool {
    summary.to_lowercase().contains("obligation status")
}

/// The two markers that make a superseded note keep issuing orders (#1022).
const OBLIGATION_STATUS_NEEDLE: &str = "obligation status:";
const CONTINUE_DIRECTIVE_NEEDLE: &str = "continue this task:";

/// Retire the obligation apparatus on a SUPERSEDED compaction marker (#1022).
///
/// A delta apply leaves every earlier frozen segment in the prompt verbatim, so
/// each one keeps its `**Obligation status: OPEN**` line, its `CONTINUE THIS
/// TASK:` directive and its §9 continuation message. The SYSTEM continuation
/// appended after every marker then tells the model an OPEN obligation is not
/// optional — so the leftovers compete with the real task long after their work
/// is done. Measured on session `185feba1` (25 Nov 2026): the restart at seq
/// 719 and the delta at seq 743 both stayed OPEN, and the bot re-asked the same
/// Drive-link question three times between 22:19 and 22:46 MSK after the work
/// had been finished.
///
/// Removed, and nothing else:
/// - the `Obligation status:` line, wherever it sits — the Елино markers put
///   it in the PREAMBLE with no `## 0.` heading, so a §0-scoped strip misses
///   exactly the documents that caused the incident;
/// - the `CONTINUE THIS TASK:` paragraph;
/// - the `## 9. Continuation Message` section, cut through
///   [`split_summary_sections`] so a fenced block is never severed;
/// - the `## 8. Next Step` section (#1070), which is an invocation rather than
///   a record — see [`drop_next_step_section`].
///
/// Chronology, files, the recovery playbook and the manifest stay: the marker
/// is still the record of what happened, it simply stops claiming unfinished
/// work. With the status line gone the existing rule already reads it as
/// UNKNOWN — "an absent status line means UNKNOWN, never OPEN".
///
/// `None` when nothing was removed, so a caller can skip the write. Idempotent:
/// stripping an already-stripped marker returns `None`.
pub(crate) fn retire_superseded_obligation(marker: &str) -> Option<String> {
    let without_section_nine = drop_continuation_section(marker);
    let without_next_step = drop_next_step_section(&without_section_nine);
    let stripped = strip_obligation_lines(&without_next_step);
    let stripped = drop_emptied_immediate_task_section(&stripped);
    (stripped != marker).then_some(stripped)
}

/// Drop a `## 0.` heading whose body the strip just emptied (#1022).
///
/// The status line and the directive WERE the section's content, so removing
/// them leaves `## 0. IMMEDIATE TASK` standing over nothing. An empty heading
/// is worse than no heading: it tells a woken model there is an immediate task
/// and then shows it none. Only a §0 that is empty AFTER the strip is removed,
/// so a superseded marker that never had one — the Елино preamble shape — is
/// untouched here and simply loses its lines.
fn drop_emptied_immediate_task_section(document: &str) -> String {
    let sections = split_summary_sections(document);
    // "Empty" is read from the section's OWN lines, not by matching its
    // heading text back out of the body: a heading line keeps its newline in
    // `text` but not in `heading`, so a prefix test would silently miss.
    let emptied = |s: &SummarySection| {
        parse_section_number(&s.heading) == Some(0)
            && s.text.lines().skip(1).all(|line| line.trim().is_empty())
    };
    if !sections.iter().any(emptied) {
        return document.to_string();
    }
    sections
        .iter()
        .filter(|s| !emptied(s))
        .map(|s| s.text.as_str())
        .collect()
}

/// Drop every `## 9. Continuation Message` block (#1022).
///
/// §9 restates §0's directive in the user's voice, so retiring one without the
/// other would leave the same instruction in the document. Split through
/// [`split_summary_sections`] for the same reason the trimmer does: a `##` line
/// inside a fence is content, and a section is removed whole rather than up to
/// a guessed heading.
fn drop_continuation_section(document: &str) -> String {
    let sections = split_summary_sections(document);
    if !sections.iter().any(|s| {
        s.heading
            .to_ascii_lowercase()
            .contains("continuation message")
    }) {
        return document.to_string();
    }
    sections
        .iter()
        .filter(|s| {
            !s.heading
                .to_ascii_lowercase()
                .contains("continuation message")
        })
        .map(|s| s.text.as_str())
        .collect()
}

/// Drop every `## 8. Next Step` block from a SUPERSEDED marker (#1070).
///
/// §8 is not a record, it is a command line: live superseded segments carry
/// `Run: gh issue create -R … --assignee …`, an invocation with nothing in the
/// document marking it finished. That is the same class #1022 retired §0 and
/// §9 for — the leftovers compete with the real task long after their work is
/// done — and §8 was simply never considered by that change.
///
/// §7 stays, deliberately and unchanged: the retention is test-pinned
/// (`compaction_superseded_obligation_test.rs`) and the doc comment above names
/// the recovery playbook as part of what a marker still records. Whether §7's
/// imperative SHAPE should change is a prompt-level question with its own
/// blast radius, tracked on #1070 rather than smuggled into this strip.
///
/// Split through [`split_summary_sections`] for the same reason the trimmer and
/// [`drop_continuation_section`] do: a `##` line inside a fence is content, and
/// §8 bodies are mostly fenced commands, so a line-based pass would cut into
/// exactly the payload it is trying to remove.
///
/// Matched on the heading TEXT, not on `parse_section_number(..) == Some(8)`,
/// because the summariser prompt enumerates no headings — the sections are
/// model-generated, so a bare number would one day delete an unrelated §8. The
/// failure direction is therefore deliberate: a §8 retitled to something that
/// does not say "next step" SURVIVES, which is the safe side for a strip. What
/// is observed in live documents and in the eval fixture is `## 8. Next Step`.
fn drop_next_step_section(document: &str) -> String {
    let sections = split_summary_sections(document);
    let is_next_step = |s: &SummarySection| s.heading.to_ascii_lowercase().contains("next step");
    if !sections.iter().any(is_next_step) {
        return document.to_string();
    }
    sections
        .iter()
        .filter(|s| !is_next_step(s))
        .map(|s| s.text.as_str())
        .collect()
}

/// Remove the status line and the `CONTINUE THIS TASK` paragraph (#1022).
///
/// Line-based on purpose: both markers are matched wherever they sit, so the
/// preamble variant (no `## 0.` heading) is covered by the same pass. The
/// trailing colon is part of the needle — a chronology sentence that merely
/// mentions "the obligation status was still OPEN" has no colon after the
/// phrase, so it survives, while `**Obligation status:**` and `Obligation
/// status: OPEN` both match.
fn strip_obligation_lines(document: &str) -> String {
    let mut out = String::with_capacity(document.len());
    let mut fence: Option<char> = None;
    let mut in_directive = false;
    let mut removed = false;
    for line in document.split_inclusive('\n') {
        let trimmed = line.trim_start();
        let marker = if trimmed.starts_with("```") {
            Some('`')
        } else if trimmed.starts_with("~~~") {
            Some('~')
        } else {
            None
        };
        // A fence is content: a sample that quotes either marker survives, and
        // a directive paragraph that happens to contain one is not truncated.
        let was_fenced = fence.is_some();
        match (fence, marker) {
            (None, Some(c)) => fence = Some(c),
            (Some(c), Some(c2)) if c == c2 => fence = None,
            _ => {}
        }
        if was_fenced || marker.is_some() {
            out.push_str(line);
            continue;
        }
        if in_directive {
            // The directive is a paragraph: it ends at its first blank line,
            // which is dropped with it. A heading also ends it — a document
            // that omitted the blank line must not lose the section below.
            if trimmed.trim().is_empty() || is_section_heading(line) {
                in_directive = false;
                if !trimmed.trim().is_empty() {
                    out.push_str(line);
                }
                continue;
            }
            removed = true;
            continue;
        }
        let head = marker_head(line);
        if head.starts_with(OBLIGATION_STATUS_NEEDLE) {
            removed = true;
            continue;
        }
        if head.starts_with(CONTINUE_DIRECTIVE_NEEDLE) {
            in_directive = true;
            removed = true;
            continue;
        }
        out.push_str(line);
    }
    if !removed {
        return document.to_string();
    }
    collapse_blank_runs(&out)
}

/// At most one blank line in a row, so a stripped document does not accumulate
/// a widening gap at each seam.
fn collapse_blank_runs(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut blanks = 0usize;
    for line in text.split_inclusive('\n') {
        if line.trim().is_empty() {
            blanks += 1;
            if blanks > 1 {
                continue;
            }
        } else {
            blanks = 0;
        }
        out.push_str(line);
    }
    out
}

/// Retire the obligation on every in-memory marker but the NEWEST (#1022).
///
/// `marker_indices` is window-ordered, so the last marker is the summary this
/// apply just wrote — and the SYSTEM continuation appended after it refers to
/// exactly that document, so it keeps its §0 and §9. Every earlier marker is
/// frozen text whose work the newest summary already records.
///
/// A SUSPENDED row neither supersedes nor is superseded: the loop guard
/// declined to compact, so nothing was summarised and the history above it is
/// still live. It is skipped on both sides — as a candidate for retirement, and
/// as the "newest" that protects everything else — because a suspension is not
/// a newer summary. The row sweep in
/// [`compaction_persist::retire_superseded_marker_rows`] applies the same rule,
/// so the in-memory window and a reload agree.
///
/// [`compaction_persist::retire_superseded_marker_rows`]: super::compaction_persist::retire_superseded_marker_rows
///
/// Index, not text: two deltas can carry identical summaries, and comparing the
/// strings would retire the newest of the pair along with the older one.
///
/// Returns how many markers were rewritten.
pub(crate) fn retire_superseded_marker_obligations(context: &mut AgentContext) -> usize {
    use crate::brain::agent::compaction_boundary::{MarkerKind, classify_user_marker};
    use crate::db::models::MessageKind;

    let summarised: Vec<usize> = context
        .marker_indices()
        .into_iter()
        .filter(|&i| {
            let msg = &context.messages[i];
            // #1308: a recorded kind answers the whole question — a
            // `CompactionSuspended` row is a declined pass, everything else
            // that reached here is a summarising marker. Only `kind: None` (a
            // row from before the column, or a message nobody recorded) still
            // reads its banner.
            if let Some(kind) = msg.kind {
                return kind != MessageKind::CompactionSuspended;
            }
            msg.content.first().is_some_and(|block| match block {
                ContentBlock::Text { text } => {
                    classify_user_marker(text) != Some(MarkerKind::Suspended)
                }
                _ => false,
            })
        })
        .collect();
    let Some((_newest, superseded)) = summarised.split_last() else {
        return 0;
    };
    let mut rewritten = 0usize;
    for &i in superseded {
        let Some(ContentBlock::Text { text }) = context.messages[i].content.first_mut() else {
            continue;
        };
        if let Some(stripped) = retire_superseded_obligation(text) {
            *text = stripped;
            rewritten += 1;
        }
    }
    if rewritten > 0 {
        context.recount_tokens_after_compaction();
    }
    rewritten
}

/// Inputs for harness decoration on a continuation document (#934, #1019).
#[derive(Clone, Default)]
pub(crate) struct CompactionHarnessAttach {
    pub subagents: Option<Arc<crate::brain::tools::subagent::SubAgentManager>>,
    pub background: Option<Arc<super::background_tasks::BackgroundTaskManager>>,
}

/// Session + harness snapshot passed into decoration/finalize (#1019).
pub(crate) struct CompactionDecorateOpts<'a> {
    pub session_id: Uuid,
    /// The plan session this turn resolves (#1182): `None` = the session's own
    /// plan (the normal case), `Some(parent)` = a delegated child, whose
    /// compaction must carry the OWNER's checklist rather than resolving its
    /// own fresh session to `NoPlan` and appending nothing at all.
    pub plan_session: Option<Uuid>,
    pub harness: CompactionHarnessAttach,
    pub tail_messages: Option<&'a [Message]>,
}

/// Both load-bearing blocks a continuation note must carry (#1933, #1018).
pub(crate) fn continuation_document_complete(document: &str) -> bool {
    parse_context_manifest(document).is_some() && has_obligation_status(document)
}

/// Spill directory for compaction arrivals that exceed the verbatim tail (#1017).
const COMPACTION_DELTA_SPILL_DIR: &str = "/tmp/opencrabs/compaction_delta";

/// User text and error tool results survive shedding; everything else is stubbed.
fn delta_message_must_keep_verbatim(msg: &Message) -> bool {
    use crate::brain::provider::Role;
    let mut has_text = false;
    let mut error_result = false;
    for block in &msg.content {
        match block {
            ContentBlock::Text { text } if msg.role == Role::User && !text.trim().is_empty() => {
                has_text = true;
            }
            ContentBlock::ToolResult {
                is_error: Some(true),
                ..
            } => error_result = true,
            _ => {}
        }
    }
    if AgentContext::is_orphaned_tool_result_msg(msg) {
        return false;
    }
    has_text || error_result
}

fn message_spill_body(msg: &Message) -> String {
    msg.content
        .iter()
        .map(|b| match b {
            ContentBlock::Text { text } => text.clone(),
            ContentBlock::ToolResult {
                content,
                tool_use_id,
                ..
            } => format!("[tool_result {tool_use_id}]\n{content}"),
            ContentBlock::ToolUse { name, input, id } => {
                format!("[tool_use {id} {name}]\n{}", input)
            }
            ContentBlock::Thinking { thinking, .. } => thinking.clone(),
            ContentBlock::Image { .. } => "[image block]".to_string(),
        })
        .collect::<Vec<_>>()
        .join("\n\n")
}

fn shed_compaction_delta_message(session_id: Uuid, msg: Message) -> Message {
    let body = message_spill_body(&msg);
    let spill_id = Uuid::new_v4();
    let file_path = format!("{COMPACTION_DELTA_SPILL_DIR}/session_{session_id}_{spill_id}.log");
    if let Err(e) = std::fs::create_dir_all(COMPACTION_DELTA_SPILL_DIR) {
        tracing::warn!(
            "Compaction delta spill: failed to create {COMPACTION_DELTA_SPILL_DIR}: {e}"
        );
    }
    if let Err(e) = std::fs::write(&file_path, body.as_bytes()) {
        tracing::warn!("Compaction delta spill: failed to write {file_path}: {e}");
    }
    let lines: Vec<&str> = body.lines().collect();
    const HEAD: usize = 20;
    const TAIL: usize = 20;
    let preview = if lines.len() > HEAD + TAIL {
        let head = lines[..HEAD].join("\n");
        let tail = lines[lines.len() - TAIL..].join("\n");
        let skipped = lines.len() - (HEAD + TAIL);
        format!("{head}\n\n[... {skipped} lines omitted ...]\n\n{tail}")
    } else if body.len() > 4_000 {
        let half = 2_000;
        let mut head_cut = half.min(body.len());
        while head_cut > 0 && !body.is_char_boundary(head_cut) {
            head_cut -= 1;
        }
        let mut tail_start = body.len().saturating_sub(half);
        while tail_start < body.len() && !body.is_char_boundary(tail_start) {
            tail_start += 1;
        }
        format!(
            "{}\n\n[... content omitted ...]\n\n{}",
            &body[..head_cut],
            &body[tail_start..]
        )
    } else {
        body.clone()
    };
    let notice = format!(
        "[Compaction arrival shed: this message arrived during the background summariser call \
         and was stubbed to fit the verbatim tail. Full text ({bytes} bytes) saved to: {file_path}. \
         Use read_file on the spill path if you need the exact content.]",
        bytes = body.len()
    );
    Message::user(format!("{notice}\n\n{preview}"))
}

/// Fit arrivals that landed during a background summariser call into the tail
/// budget without dropping them (#1017).
///
/// `keep_leading_orphans` is for a set that was HANDED OVER rather than
/// arrived: the rows a compaction may never lose, lifted out of the window the
/// apply is about to destroy (#1313). Those rows must reach the window even
/// when the call that answers for them is not in the set, because dropping them
/// is the very data loss the lift exists to prevent — so the drain is skipped
/// for that caller.
fn fit_compaction_arrival_delta(
    context: &AgentContext,
    mut delta: Vec<Message>,
    tail_budget: usize,
    keep_leading_orphans: bool,
) -> Vec<Message> {
    let orphans = delta
        .iter()
        .position(|m| !AgentContext::is_orphaned_tool_result_msg(m))
        .unwrap_or(delta.len());
    if orphans > 0 && !keep_leading_orphans {
        tracing::debug!("Compaction delta: dropping {orphans} orphaned tool results");
        delta.drain(..orphans);
    }
    if delta.is_empty() {
        return delta;
    }
    // Stubbing the row that answers for a kept tool result would leave that
    // result unanchored — the same rejection the drain above guards against,
    // reached through the budget instead (#1313). Only a COMPLETE pair is
    // shielded: a result whose call is absent stays stubbable, because a spill
    // notice is what repairs a lone result for the arrival path.
    let mut calls: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut errors: std::collections::HashSet<String> = std::collections::HashSet::new();
    for row in &delta {
        for block in &row.content {
            match block {
                ContentBlock::ToolUse { id, .. } => {
                    calls.insert(id.clone());
                }
                ContentBlock::ToolResult {
                    tool_use_id,
                    is_error: Some(true),
                    ..
                } => {
                    errors.insert(tool_use_id.clone());
                }
                _ => {}
            }
        }
    }
    let anchored_errors: std::collections::HashSet<String> =
        errors.intersection(&calls).cloned().collect();
    let shields_an_error_pair = |m: &Message| {
        m.content.iter().any(|b| match b {
            ContentBlock::ToolUse { id, .. } => anchored_errors.contains(id),
            ContentBlock::ToolResult { tool_use_id, .. } => anchored_errors.contains(tool_use_id),
            _ => false,
        })
    };
    let mut shed_count = 0usize;
    loop {
        let total: usize = delta
            .iter()
            .map(|m| context.estimate_message_tokens(m))
            .sum();
        if total <= tail_budget {
            break;
        }
        let Some(idx) = delta
            .iter()
            .position(|m| !delta_message_must_keep_verbatim(m) && !shields_an_error_pair(m))
        else {
            tracing::warn!(
                "Compaction delta: user/error arrivals alone are {total} tokens against a \
                 {tail_budget}-token tail — keeping them verbatim (#1017)"
            );
            break;
        };
        let stub = shed_compaction_delta_message(context.session_id, delta.remove(idx));
        delta.insert(idx, stub);
        shed_count += 1;
    }
    if shed_count > 0 {
        tracing::info!(
            "Compaction delta: shed {shed_count} arrival(s) above the {tail_budget}-token \
             verbatim tail — stubs point at spill files (#1017)"
        );
    }
    delta
}

fn redact_detached_task(task: &str) -> String {
    let one_line = task.lines().next().unwrap_or(task);
    let mut out: String = one_line.chars().take(120).collect();
    if one_line.len() > 120 {
        out.push('…');
    }
    out
}

fn pending_tool_calls_in_tail(messages: &[Message]) -> Vec<(String, String)> {
    let mut open: Vec<(String, String)> = Vec::new();
    let mut satisfied = std::collections::HashSet::new();
    for msg in messages {
        for block in &msg.content {
            match block {
                ContentBlock::ToolResult { tool_use_id, .. } => {
                    satisfied.insert(tool_use_id.clone());
                }
                ContentBlock::ToolUse { id, name, .. } => {
                    open.push((id.clone(), name.clone()));
                }
                _ => {}
            }
        }
    }
    open.retain(|(id, _)| !satisfied.contains(id));
    open
}

/// Harness block: live detached work the summariser cannot see (#1019).
fn format_live_background_work_for_compaction(
    session_id: Uuid,
    background: Option<Arc<super::background_tasks::BackgroundTaskManager>>,
    tail_messages: Option<&[Message]>,
) -> Option<String> {
    let session_str = session_id.to_string();
    let mut rows: Vec<String> = Vec::new();

    if let Some(mgr) = background {
        for t in mgr.running_tasks(session_id) {
            rows.push(format!(
                "| `{id}` | {label} | background shell | running | — |",
                id = t.id,
                label = t.label,
            ));
        }
    }

    if let Ok(run_ids) = super::work_status::list_session_runs(&session_str) {
        for id in run_ids {
            let Some(st) = super::work_status::WorkStatus::read(&id) else {
                continue;
            };
            if st.session_id != session_str || st.state.is_terminal() {
                continue;
            }
            let kind = match st.kind {
                super::work_status::WorkKind::Command => "detached command",
                super::work_status::WorkKind::Agent => "detached agent",
            };
            let task = redact_detached_task(&st.task);
            rows.push(format!(
                "| `{id}` | {label} | {kind} | {state} | `{task}` |",
                id = st.id,
                label = st.label,
                state = st.state.label(),
                task = task,
            ));
        }
    }

    if let Some(msgs) = tail_messages {
        for (id, name) in pending_tool_calls_in_tail(msgs) {
            rows.push(format!(
                "| `{id}` | — | pending tool call | awaiting result | `{name}` |",
            ));
        }
    }

    if rows.is_empty() {
        return None;
    }

    let mut block = String::from(
        "## Live Background Work\n\n\
         Work that was still running when this continuation note was written. \
         Inspect or wait before re-spawning.\n\n\
         | Id | Label | Kind | State | Detail |\n\
         |----|-------|------|-------|--------|\n",
    );
    for row in rows {
        block.push_str(&row);
        block.push('\n');
    }
    Some(block)
}

impl AgentService {
    /// The per-turn plan reminder pinned at the end of the prompt, keyed to
    /// the session's plan-mode state: an Active checklist gets the task
    /// nudge (`format_plan_reminder_for`), an Editing session (pre-init or)
    /// design prose) gets the Editing rules (`format_editing_reminder`),
    /// and NoPlan gets nothing. Loaded through the shared plan store so
    /// legacy statuses map (and terminal ones resolve) first.
    /// The user message as the model should see it: the raw text plus the
    /// per-turn plan reminder and any relevant MEMORY.md recall.
    ///
    /// Both additions are context-only. The DB always stores the clean
    /// `user_message`, so neither can pollute chat history, and neither piles
    /// up across turns.
    ///
    /// Shared because the two message paths had drifted (#995): the tool loop
    /// appended plan reminder AND recall, `prepare_message_context` appended
    /// only the reminder, and the two blocks were otherwise identical. Whether
    /// memory surfaced therefore depended on which code path a session took,
    /// which is not a property of the memory.
    /// Augment the user message for LLM context:
    /// 1. Temporal grounding: inject [Current time: YYYY-MM-DD HH:MM:SS UTC (user: ...)] (#153).
    /// 2. Active plan reminder.
    /// 3. Memory & directive passive recall (#799, #285).
    ///
    /// Returns the augmented text PLUS what recall injected (#928). The summary
    /// is `None` whenever recall fired nothing, so a caller that renders a
    /// receipt can stay silent instead of printing an empty chrome row; this
    /// layer stays channel-agnostic — it names sections, it never formats for a
    /// channel.
    pub(crate) async fn augment_user_message(
        session_id: Uuid,
        plan_session: Option<Uuid>,
        user_message: &str,
        brain_dir: Option<&std::path::Path>,
        working_dir: Option<&std::path::Path>,
    ) -> (String, Option<crate::brain::memory_recall::RecallSummary>) {
        // Temporal grounding (#153): inject context-only time marker at turn start.
        let now = chrono::Utc::now();
        let tz_info = brain_dir
            .and_then(|dir| crate::brain::timezone::GLOBAL_TZ_CACHE.resolve_from_brain_dir(dir));
        let time_marker = match tz_info {
            Some(ref info) => format!("[Current time: {}]", info.format_dual_time(&now)),
            None => format!(
                "[Current time: {}]",
                crate::brain::timezone::format_utc_time(&now)
            ),
        };

        // Working directory marker (#703 follow-up): the live cwd is NOT in the
        // system prompt any more — it moves on every `/cd` and the prompt is
        // inside the provider's cached prefix, so interpolating it there bought
        // one cache break per move. It rides here instead, next to the time
        // marker, as a user-role harness note: re-stamped on every turn, so a
        // `set_working_directory` shows up on the very next request, and it
        // survives compaction because the NEXT turn's message carries it again.
        // Tilde-collapsed so the local username never enters a transcript.
        let mut out = match working_dir {
            Some(dir) => format!(
                "{time_marker}\n[Working directory: {}]\n\n{user_message}",
                crate::brain::tools::error::collapse_home(dir)
            ),
            None => format!("{time_marker}\n\n{user_message}"),
        };

        if let Some(reminder) = Self::active_plan_reminder(session_id, plan_session).await {
            out.push_str("\n\n");
            out.push_str(&reminder);
        }

        // Ride relevant memory, active skills, and project directives along with the message (#799, #285).
        let mut recall_summary = None;
        if let Some(recall) =
            crate::brain::memory_recall::recall_for_session(session_id, working_dir, user_message)
                .await
        {
            tracing::info!(
                "Recalled {} chars for session {session_id}",
                recall.summary.chars
            );
            out.push_str("\n\n");
            out.push_str(&recall.text);
            recall_summary = Some(recall.summary);
        }
        (out, recall_summary)
    }

    /// Plan reminder for the turn (#908 option A, #1182).
    ///
    /// `plan_session` is the session whose plan state this turn resolves:
    /// `None` means the turn's own session (the normal case), `Some(parent)`
    /// is a delegated child rendering the PARENT's checklist. Without that
    /// second arm a child resolves its own fresh session to `NoPlan` and gets
    /// no reminder at all — which is how a delegated worker loses the plan it
    /// is executing.
    pub(super) async fn active_plan_reminder(
        session_id: Uuid,
        plan_session: Option<Uuid>,
    ) -> Option<String> {
        use crate::utils::plan_files::{self, PlanModeState};
        let sid = plan_session.unwrap_or(session_id);
        match plan_files::plan_mode_state(sid).await {
            PlanModeState::NoPlan => None,
            PlanModeState::PreInitEditing => Some(format_editing_reminder(None)),
            PlanModeState::PostInitEditing => {
                let md = plan_files::plan_md_path(sid).await;
                // Checklist plans have no design document (#1145): don't
                // point the reminder at a file that does not exist.
                Some(if md.exists() {
                    format_editing_reminder(Some(md))
                } else {
                    format_checklist_editing_reminder().to_string()
                })
            }
            PlanModeState::Active => {
                let plan = plan_files::load_plan(sid).await?;
                // The READER is the turn's own session, not the plan's: a
                // delegated child resolves the parent's plan but must read the
                // delegate's sentence, not the owner's (#1182).
                format_plan_reminder_for(&plan, Some(session_id))
            }
        }
    }

    /// Helper to prepare message context for LLM requests
    ///
    /// This extracts the common setup logic shared between send_message() and
    /// send_message_streaming() to reduce code duplication.
    pub(super) async fn prepare_message_context(
        &self,
        session_id: Uuid,
        user_message: String,
        model: Option<String>,
    ) -> Result<(String, LLMRequest, MessageService, SessionService)> {
        self.prepare_message_context_with_display(session_id, user_message, None, None, model)
            .await
    }

    /// Like [`prepare_message_context`](Self::prepare_message_context) but
    /// persists `display_text` (when set) to the DB instead of the full
    /// `user_message`. The LLM context still receives `user_message`, so
    /// turn-scoped scaffolding (reaction guidance, steering prefaces) reaches
    /// the model without polluting session history or future context.
    ///
    /// `history_text` (#1024) wins over `display_text` when both are set: it
    /// is the same "what persists" slot, for a producer whose durable record
    /// must be richer than the one-line tag it shows in the UI. A sub-agent's
    /// completion report is the case that motivated it — the tag is all the
    /// transcript kept, so a compaction erased a result that was intact on
    /// disk.
    pub(super) async fn prepare_message_context_with_display(
        &self,
        session_id: Uuid,
        user_message: String,
        display_text: Option<String>,
        history_text: Option<String>,
        model: Option<String>,
    ) -> Result<(String, LLMRequest, MessageService, SessionService)> {
        // Get or create session
        let session_service = SessionService::new(self.context.clone());
        let _session = session_service
            .get_session(session_id)
            .await
            .map_err(AgentError::db)?
            .ok_or(AgentError::SessionNotFound(session_id))?;

        // Load conversation context with budget-aware message trimming
        let message_service = MessageService::new(self.context.clone());
        // #854: the compaction boundary is pushed into SQL, so a session that has
        // already been compacted loads its tail instead of its whole history.
        // #987: the window arrives with its provenance (which row anchored it,
        // how many rows it skipped) from one query.
        let mut db_messages = crate::db::MessageRepository::new(self.context.pool())
            .load_compaction_window(
                session_id,
                &crate::brain::agent::compaction_boundary::BoundarySpec::canonical(),
            )
            .await
            .map_err(AgentError::db)?
            .messages;

        let model_name = model.unwrap_or_else(|| {
            self.provider_for_session(session_id)
                .default_model()
                .to_string()
        });
        let context_window = self.context_limit_for_session(session_id);

        // #813: the clean `run_tool_loop` already performs before it assembles
        // a context. This path never did it, so every persisted
        // `<!-- reasoning -->` block, every `<!-- tools-v2 -->` ledger, the
        // phantom-blocked sections and the compaction banner went to the
        // provider as prompt text on all the channel call sites that reach
        // here (model-switch confirmations, reaction guidance, interaction
        // replies). Rows are only ever appended to, so the DB keeps its
        // replay ledgers; only this in-memory copy is cleaned.
        //
        // Mirrors `run_tool_loop`: Moonshot kimi hoists on reload; Qwen omits
        // (#1006). CLI providers get no hoist (#1522).
        let hoist_thinking_on_reload = !self.provider_for_session(session_id).cli_handles_tools()
            && crate::brain::provider::custom_openai_compatible::hoist_thinking_on_db_reload(
                self.provider_for_session(session_id).base_url(),
                &model_name,
            );
        super::context_rows::clean_rows_for_llm(&mut db_messages, hoist_thinking_on_reload);

        let mut context =
            AgentContext::from_db_messages(session_id, db_messages, context_window as usize)
                .with_model(model_name.as_str());

        // Add system brain if available (count its tokens for accurate tracking).
        // `live_system_brain` rebuilds from disk when a brain file changed so
        // edits take effect on the next turn without a restart (#213). The
        // session-aware variant patches the Runtime Info Model/Provider lines
        // to the session's resolved pair, not the startup default.
        if let Some(brain) = self.live_system_brain_for_session(session_id) {
            context.token_count += AgentContext::estimate_tokens_for(&brain, &context.model);
            context.system_brain = Some(brain);
        }

        // Add user message. If a plan is actively executing, append a compact
        // reminder of its incomplete tasks so it rides at the END of the prompt
        // (best recall) every turn — without it the plan scrolls out of the
        // recency window in a long conversation and the model forgets it was
        // mid-plan (discussion #177). Regenerated each turn from the plan file;
        // the DB only ever stores the clean user message, so it never piles up.
        let brain_dir = self.brain_workspace_path();
        let working_directory = self.get_working_directory_for_session(session_id);
        // The recall summary is dropped here: this path has no progress
        // callback, so there is no flow roll to name it in (#928). The recall
        // text itself is unchanged.
        let (mut context_user_message, _recall) = Self::augment_user_message(
            session_id,
            self.plan_session_override,
            &user_message,
            brain_dir.as_deref(),
            Some(&working_directory),
        )
        .await;
        // Surface a small "Recently accessed" anchor section so the agent
        // re-uses real paths from prior sessions / pre-compaction turns instead
        // of hallucinating directory layouts. Filtered against the live
        // messages so we don't double-list paths the agent just touched in this
        // same session.
        //
        // It rides the MESSAGE TAIL, not the system prompt: the path set changes
        // whenever the agent reads or edits a file, so welding it onto the
        // system channel re-billed the whole cached prefix on every tool call.
        let recent_paths = self.recent_paths_for_dir(&working_directory).await;
        if let Some(note) = Self::recent_paths_note(&recent_paths, &context.messages) {
            context_user_message.push_str(&note);
        }
        let user_msg = Message::user(context_user_message);
        context.add_message(user_msg);

        // Save user message to database. When a display override is set,
        // history records the compact form; the full text was context-only.
        // #1024: `history_text` outranks the display tag — it is the same
        // slot, carrying a durable record instead of a one-line label.
        // The persisted text decides the kind, through the same helper the
        // tool loop calls (#1305 step 1). This path has no kind argument yet:
        // the channel — the layer that knows whether it handed over the human's
        // own words or a `[System: …]` tag — does not thread one down here, so
        // the row is classified exactly as a later reader would classify a
        // legacy row, and a `history_text` durable record is a `Push` (the
        // model saw a frame the row does not carry).
        let carries_durable_record = history_text.is_some();
        let persisted_text = history_text.or(display_text).unwrap_or(user_message);
        let kind = crate::brain::agent::compaction_boundary::user_row_kind(
            &persisted_text,
            carries_durable_record,
        );
        message_service
            .create_message(session_id, kind, persisted_text)
            .await
            .map_err(AgentError::db)?;

        // Build base LLM request. The output reservation is bounded by this
        // session's active context window so a 200K route keeps input headroom.
        //
        // The system channel is the brain EXACTLY as `live_system_brain_for_session`
        // rendered it — nothing is appended here any more. Every per-turn append
        // that used to be welded on (the cwd, the recently-accessed paths) now
        // rides the message tail, so this string changes only when a brain file
        // or the session's model/provider actually changes.
        let request = LLMRequest::for_session(
            model_name.clone(),
            context.messages.clone(),
            session_id,
            &working_directory,
            self.request_max_tokens_for_session(session_id),
        );

        let request = match context.system_brain.clone() {
            Some(system) => request.with_system(system),
            None => request,
        };

        Ok((model_name, request, message_service, session_service))
    }

    /// Render the "Recently accessed in this project" anchor note, listing only
    /// the paths from the persistent recent-paths store that don't already
    /// appear verbatim in any of the live messages.
    ///
    /// Returns `None` when there is nothing to surface — keeps the tail clean
    /// during normal uncompacted runs where the literal tool_call/tool_result
    /// blocks already mention the path.
    ///
    /// **This is a TAIL note, never a system-prompt append.** It used to be
    /// welded onto `context.system_brain` as `augment_system_with_recent_paths`,
    /// which put a value that changes whenever the agent touches a file INSIDE
    /// the provider's cached prefix: every read/edit re-wrote cached bytes and
    /// re-billed the whole system channel behind them. The note rides the user
    /// message instead, where a change costs one message and nothing else.
    pub(crate) fn recent_paths_note(
        recent_paths: &[String],
        messages: &[Message],
    ) -> Option<String> {
        if recent_paths.is_empty() {
            return None;
        }
        let context_blob: String = messages
            .iter()
            .flat_map(|m| m.content.iter())
            .filter_map(|b| match b {
                ContentBlock::Text { text } => Some(text.clone()),
                ContentBlock::ToolUse { input, .. } => Some(input.to_string()),
                ContentBlock::ToolResult { content, .. } => Some(content.clone()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n");
        let context_for_match = context_blob.to_lowercase();

        let surviving: Vec<&String> = recent_paths
            .iter()
            .filter(|p| !context_for_match.contains(&p.to_lowercase()))
            .collect();
        if surviving.is_empty() {
            return None;
        }
        let mut out = String::from(
            "\n--- Recently accessed in this project ---\n\
             (Real paths previously confirmed by read/edit/grep/ls. Prefer these as anchors \
             over guessing from naming conventions.)\n",
        );
        for p in surviving {
            out.push_str("  - ");
            out.push_str(p);
            out.push('\n');
        }
        Some(out)
    }

    /// The in-memory twin of
    /// [`MessageRepository::load_compaction_window`](crate::db::MessageRepository::load_compaction_window):
    /// keep only the rows at or after the last compaction boundary.
    ///
    /// Delegates to
    /// [`boundary_start_index`](crate::brain::agent::compaction_boundary::boundary_start_index)
    /// so the boundary rule has ONE definition (#987). This function used to
    /// re-derive the delta banner and run its own `rposition` while the SQL
    /// loader passed a prefix pair — two implementations of one rule, which is
    /// how they came to disagree.
    ///
    /// `all_messages` must be rowid-ordered
    /// ([`find_by_session`](crate::db::MessageRepository::find_by_session) is
    /// `ORDER BY rowid ASC`); the boundary is then the newest restart by
    /// insertion time, not by `sequence`.
    ///
    /// #1649 frozen segments: delta-segment markers EXTEND the window (the
    /// earlier segments stay in force), so they are not boundaries. Neither is a
    /// SUSPENDED row: the loop guard declined to compact, so nothing was
    /// summarised and the history above it is still live (#987).
    pub fn messages_from_last_compaction(
        mut all_messages: Vec<crate::db::models::Message>,
    ) -> Vec<crate::db::models::Message> {
        use crate::brain::agent::compaction_boundary::boundary_start_index;

        match boundary_start_index(&all_messages) {
            Some(idx) => {
                let kept = all_messages.len() - idx;
                tracing::info!(
                    "Found compaction boundary at message {}/{} — loading {} messages \
                     (boundary + segments + tail)",
                    idx,
                    all_messages.len(),
                    kept,
                );
                // `split_off` returns the tail without copying it: the dropped
                // prefix is freed rather than cloned into a second Vec (#854).
                all_messages.split_off(idx)
            }
            None => all_messages,
        }
    }

    /// Resolve which provider/model runs the compaction summariser (#1007).
    pub(super) async fn compaction_summariser_for_session(
        &self,
        session_id: Uuid,
        session_model: &str,
    ) -> (Arc<dyn Provider>, String) {
        Self::resolve_compaction_summariser_pair(
            session_model,
            self.compaction_summariser_model.as_deref(),
            self.provider_for_session(session_id),
        )
        .await
    }

    pub(super) async fn resolve_compaction_summariser_pair(
        session_model: &str,
        pin: Option<&str>,
        session_provider: Arc<dyn Provider>,
    ) -> (Arc<dyn Provider>, String) {
        let Some(pin) = pin else {
            return (session_provider, session_model.to_string());
        };
        let config = match crate::config::Config::load() {
            Ok(c) => c,
            Err(e) => {
                tracing::warn!(
                    "compaction_summariser_model: config load failed ({e}) — using session provider"
                );
                return (session_provider, session_model.to_string());
            }
        };
        let pair = crate::brain::provider_spec::normalize_in(
            &config,
            crate::brain::provider_spec::ProviderKey::COMPACTION_SUMMARISER,
            pin,
            None,
        );
        if let Some(note) = pair.note.as_deref() {
            tracing::warn!(
                "compaction_summariser_model corrected to '{}/{}': {note}",
                pair.provider,
                pair.model.as_deref().unwrap_or("(default)")
            );
        }
        match crate::brain::provider::factory::create_provider_by_name(&config, &pair.provider)
            .await
        {
            Ok(provider) => {
                let model = pair
                    .model
                    .unwrap_or_else(|| provider.default_model().to_string());
                tracing::info!(
                    "Compaction summariser pinned to {}/{} (#1007)",
                    provider.name(),
                    model
                );
                (provider, model)
            }
            Err(e) => {
                tracing::warn!(
                    "compaction_summariser_model: provider '{}' unavailable ({e}) — using session provider",
                    pair.provider
                );
                (session_provider, session_model.to_string())
            }
        }
    }

    /// Synchronous compaction: compute a summary and apply it to `context` in place,
    /// then report the result to channels.
    ///
    /// Used by the two explicit-request callsites — `/compact` at turn start
    /// (`tool_loop.rs`, `is_manual_compact`) and an agent-requested compaction
    /// mid-loop (`compact_requested_this_turn`). The async path used by
    /// `enforce_context_budget` does NOT go through here — it spawns
    /// `compute_compaction_summary` directly and applies the result via
    /// `apply_compaction_summary` once the LLM call finishes.
    ///
    /// #1210: this wrapper exists so a manual compaction reports through the
    /// SAME receipt as the budget path. `note_compaction_success` is the only
    /// constructor of `ProgressEvent::CompactionSummary`, so a path that skips
    /// it renders no breakdown card at all — which is what made the card
    /// impossible to force for #1208's verification. The before-state is
    /// captured here, on the budget basis (#1030), because the inner apply
    /// clears the provider anchor and rewrites the window: a "before" read
    /// afterwards would describe the wrong side of the boundary.
    ///
    /// The three truncation arms are receipts too. A cut document still
    /// compacted the window, and the card renders "no summary (truncated)" off
    /// `applied.truncated` — silence there would be the #994 failure again.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn compact_context(
        &self,
        session_id: Uuid,
        context: &mut AgentContext,
        model_name: &str,
        cancel_token: Option<&CancellationToken>,
        notifier: Option<super::compaction_notice::CompactionNotifier>,
        run_ctx: super::compaction_event::CompactionRunContext,
        attempt: u32,
        progress_callback: Option<&super::types::ProgressCallback>,
    ) -> Result<AppliedCompaction> {
        // Captured BEFORE the apply: `budget_token_count` folds in the static
        // overhead in force now, and the apply clears any provider anchor, so
        // these are the only values that describe the window the summariser
        // was invoked against.
        let static_overhead = self.static_overhead_for_session(session_id, context);
        let before_pct = context.budget_usage_pct(static_overhead);
        let before_budget_tokens = context.budget_token_count(static_overhead);
        let before_raw_tokens = context.token_count;
        let segments_before = context.frozen_segment_count();
        let started = std::time::Instant::now();

        let applied = self
            .compact_context_inner(
                session_id,
                context,
                model_name,
                cancel_token,
                notifier,
                run_ctx,
                attempt,
            )
            .await?;

        // FullWindow is this path's scope by definition (see the inner fn), but
        // its input is NOT the whole window: `compute_compaction_summary` trims
        // the snapshot to the summariser's input budget and the head-cut path
        // summarises only a leading chunk. `applied.input_tokens` carries what
        // the summariser was actually handed (#1261); reporting
        // `before_raw_tokens` here overstated the card's payoff ratio.
        //
        // Trigger and path come from `run_ctx` rather than being hardcoded:
        // both callers pass `CompactionRunContext::manual()` today, but the
        // receipt should describe the run that happened, not the run this
        // wrapper assumed. `CompactionRunContext` is `Copy`, so reading it here
        // costs the inner call nothing.
        let callback = progress_callback.cloned();
        self.note_compaction_success(
            session_id,
            context,
            &applied,
            CompactionScope::FullWindow,
            before_pct,
            before_budget_tokens,
            before_raw_tokens,
            applied.input_tokens,
            started.elapsed(),
            &callback,
            run_ctx.path,
            run_ctx.trigger,
            segments_before,
        );

        Ok(applied)
    }

    /// Test seam for the #1210 receipt regression.
    ///
    /// `compact_context` is `pub(super)` — both production callers live inside
    /// the `service` module — so a test in `src/tests` cannot reach it. The
    /// property #1210 is about (a manual compaction emits a `CompactionSummary`)
    /// can only be observed by driving the real method with a real progress
    /// callback, so this forwards verbatim and adds no behaviour of its own.
    /// `#[cfg(test)]`: no shipped build sees it.
    ///
    /// Same shape as the #934 seam in `compaction.rs`, for the same reason: a
    /// `pub(super)` boundary that is right for production, and an invariant
    /// only the production path can demonstrate.
    #[cfg(test)]
    pub(crate) async fn compact_context_for_test(
        &self,
        session_id: Uuid,
        context: &mut AgentContext,
        model_name: &str,
        progress_callback: Option<&super::types::ProgressCallback>,
    ) -> Result<AppliedCompaction> {
        self.compact_context(
            session_id,
            context,
            model_name,
            None,
            super::compaction_notice::CompactionNotifier::manual_from(
                session_id,
                progress_callback,
            ),
            super::compaction_event::CompactionRunContext::manual(),
            1,
            progress_callback,
        )
        .await
    }

    /// The compaction itself, with no receipt. See [`Self::compact_context`] for
    /// why the reporting lives one level up: every early return here is a
    /// success the caller must still report, so the emit has to sit at a single
    /// point that all of them reach.
    #[allow(clippy::too_many_arguments)]
    async fn compact_context_inner(
        &self,
        session_id: Uuid,
        context: &mut AgentContext,
        model_name: &str,
        cancel_token: Option<&CancellationToken>,
        notifier: Option<super::compaction_notice::CompactionNotifier>,
        run_ctx: super::compaction_event::CompactionRunContext,
        attempt: u32,
    ) -> Result<AppliedCompaction> {
        // This call replaces the whole context, so a background summariser
        // still describing the pre-call conversation is describing something
        // that will not exist by the time it returns. Applying its result
        // later would overwrite the compaction happening right here.
        if let Some(superseded) = self.take_pending_compaction(session_id) {
            tracing::info!("Background compaction superseded by a synchronous one — aborting it");
            superseded.abort();
        }

        let (provider, summariser_model) = self
            .compaction_summariser_for_session(session_id, model_name)
            .await;
        let cancel = cancel_token.cloned().unwrap_or_default();

        // #138 part 2: the inventory stamp lists the UNION (active ∪ seen).
        // Re-injection (tool_loop) stays active-only on purpose.
        let stamp_skills = crate::brain::tools::seen_skills::stamp_skills_for_session(session_id);
        let seen_aux = crate::brain::tools::seen_skills::aux_seen_for_session(session_id);
        let active_tools = self.tool_registry.active_tools(session_id);
        let (documents, documents_omitted) =
            crate::brain::tools::retained_docs::inventory_documents(session_id);
        let context_inventory = Self::format_context_inventory(
            context.max_tokens,
            &stamp_skills,
            &seen_aux,
            &active_tools,
            Some(&self.tool_registry),
            &documents,
            documents_omitted,
        );

        // #1275: the continuation-document budget, resolved once from
        // `[agent] compaction_summary_max_tokens`. This pass is FullWindow, so
        // the document budget is the cap itself and the request allowance is
        // the cap plus the reasoning headroom — both from the one setting.
        let summary_budget = self.compaction_summary_max_tokens;
        let document_budget =
            super::request_budget::compaction_summary_output_tokens(summary_budget);

        let mut document = Self::compute_compaction_summary(
            provider.clone(),
            self.fallback_chain_snapshot(),
            session_id,
            // Manual `/compact` and emergency recovery are full-window by
            // definition: the caller wants everything re-derived into one
            // marker now (#1649 scoping only applies to the background path).
            CompactionScope::FullWindow,
            context.messages.clone(),
            context.token_count,
            context.max_tokens,
            context.context_usage_pct(),
            summariser_model,
            super::request_budget::compaction_summary_request_allowance(summary_budget),
            summary_budget,
            self.get_working_directory_for_session(session_id),
            self.auto_approve_tools,
            cancel.clone(),
            self.compaction_attempt_deadline(session_id),
            notifier.clone(),
            context_inventory.clone(),
            run_ctx,
            attempt,
        )
        .await?;

        // #994: a document cut at source never becomes the window's marker
        // body. The window still has to come down — the summariser read those
        // messages and nothing describes them — so the notice takes the
        // document's place and says so. No note, no decoration: there is no
        // document to decorate.
        if document.truncated {
            let applied_marker =
                Self::apply_truncated_summary_notice(context, CompactionScope::FullWindow);
            tracing::warn!(
                "compact_context: summariser document was CUT at MaxTokens — persisted the \
                 truncated-summary marker instead of a summary (#994)"
            );
            return Ok(AppliedCompaction {
                summary: String::new(),
                applied_marker,
                truncated: true,
                input_tokens: document.input_tokens,
            });
        }

        let tail_messages = context.messages.as_slice();
        let decorate_opts = CompactionDecorateOpts {
            session_id,
            plan_session: self.plan_session_override,
            harness: CompactionHarnessAttach {
                subagents: self.subagent_manager.clone(),
                background: self.background_manager.clone(),
            },
            tail_messages: Some(tail_messages),
        };
        let (mut summary, mut ok) = Self::gate_finalized_continuation_document(
            document.text,
            &decorate_opts,
            document_budget,
        )
        .await;

        if !ok {
            tracing::warn!(
                "compact_context: continuation document missing §0 and/or manifest — \
                 retrying summariser once (#1018)"
            );
            document = Self::compute_compaction_summary(
                provider,
                self.fallback_chain_snapshot(),
                session_id,
                CompactionScope::FullWindow,
                context.messages.clone(),
                context.token_count,
                context.max_tokens,
                context.context_usage_pct(),
                model_name.to_string(),
                super::request_budget::compaction_summary_request_allowance(summary_budget),
                summary_budget,
                self.get_working_directory_for_session(session_id),
                self.auto_approve_tools,
                cancel,
                self.compaction_attempt_deadline(session_id),
                notifier,
                context_inventory,
                run_ctx,
                attempt.saturating_add(1),
            )
            .await?;
            if document.truncated {
                let applied_marker =
                    Self::apply_truncated_summary_notice(context, CompactionScope::FullWindow);
                return Ok(AppliedCompaction {
                    summary: String::new(),
                    applied_marker,
                    truncated: true,
                    input_tokens: document.input_tokens,
                });
            }
            (summary, ok) = Self::gate_finalized_continuation_document(
                document.text,
                &decorate_opts,
                document_budget,
            )
            .await;
        }

        if !ok {
            let applied_marker =
                Self::apply_truncated_summary_notice(context, CompactionScope::FullWindow);
            tracing::warn!(
                "compact_context: thin continuation document after retry — welding \
                 truncated-summary marker instead of a note (#1018)"
            );
            return Ok(AppliedCompaction {
                summary: String::new(),
                applied_marker,
                truncated: true,
                input_tokens: document.input_tokens,
            });
        }

        let applied_marker = Self::apply_compaction_summary(context, &summary);
        Ok(AppliedCompaction {
            summary,
            applied_marker,
            truncated: false,
            input_tokens: document.input_tokens,
        })
    }

    /// #996: summarise the OLDEST messages that fit, then cut exactly those.
    ///
    /// The reorder #996 asks for. `compact_context` cannot serve this: it is
    /// full-window by definition (`CompactionScope::FullWindow` over
    /// `context.messages.clone()`), so it would re-summarise the tail the head
    /// cut is supposed to keep verbatim, and its apply clears everything.
    ///
    /// The guarantee the old truncate-first order was there for is preserved
    /// from the other side: `plan_head_chunk` sizes the chunk against the
    /// summariser's input budget, so the request never exceeds what the window
    /// can hold — but now the messages it describes are exactly the messages
    /// that leave, instead of a window the truncation had already rewritten.
    ///
    /// Returns `(summary, applied_marker, input_tokens)`: the document, the
    /// exact marker text welded into the context (what the caller persists,
    /// #1928), and the tokens the summariser was actually handed for this
    /// chunk (#1261 — `document.input_tokens`, NOT the pre-window size).
    /// `AgentError::Internal` means the planner refused (nothing worth
    /// summarising), the document came back CUT (#994), or the document came
    /// back THIN (#1069) — none is retryable, and none may become a marker.
    pub(super) async fn compact_head_chunk(
        &self,
        session_id: Uuid,
        context: &mut AgentContext,
        model_name: &str,
        cancel_token: Option<&CancellationToken>,
        notifier: Option<super::compaction_notice::CompactionNotifier>,
    ) -> Result<(String, String, usize)> {
        // Same reason as `compact_context`: a background summariser describing
        // the pre-call conversation is describing a span this cut is about to
        // replace.
        if let Some(superseded) = self.take_pending_compaction(session_id) {
            tracing::info!("Background compaction superseded by a head cut — aborting it");
            superseded.abort();
        }

        // #1269: this is a summariser path like the manual and background
        // ones, so it resolves the pin the same way. Without it a session
        // running `auto` sent the request to the gateway's router, which picks
        // the model AFTER the request is built — so the per-family
        // off-spelling in `reasoning_disable::wire_for_disabled` was chosen
        // for "auto", matched no family, and fell through to the generic pair
        // gateways ignore (measured: `provider="llm-gateway" model="auto"` on
        // every sync attempt on a profile that HAS the pin set).
        let (provider, summariser_model) = self
            .compaction_summariser_for_session(session_id, model_name)
            .await;
        let cancel = cancel_token.cloned().unwrap_or_default();

        // #138 part 2: the inventory stamp lists the UNION (active ∪ seen).
        // Re-injection (tool_loop) stays active-only on purpose.
        let stamp_skills = crate::brain::tools::seen_skills::stamp_skills_for_session(session_id);
        let seen_aux = crate::brain::tools::seen_skills::aux_seen_for_session(session_id);
        let active_tools = self.tool_registry.active_tools(session_id);
        let (documents, documents_omitted) =
            crate::brain::tools::retained_docs::inventory_documents(session_id);
        let context_inventory = Self::format_context_inventory(
            context.max_tokens,
            &stamp_skills,
            &seen_aux,
            &active_tools,
            Some(&self.tool_registry),
            &documents,
            documents_omitted,
        );

        // How much has to leave to get back to half the window. The planner
        // stops there, so one cut can never empty more than the deficit.
        let remove_tokens = context
            .effective_token_count()
            .saturating_sub(context.max_tokens * 50 / 100);
        // #1275: the configured continuation-document budget, resolved once for
        // this whole head cut — the input reserve, the chunk's request
        // allowance, the prompt's `{summary_budget_tokens}` and the trim guard
        // all derive from this ONE value.
        let summary_budget = self.compaction_summary_max_tokens;
        // The head cut is full-window by scope (`CompactionScope::FullWindow`
        // below), so the document budget is the resolved cap itself.
        let document_budget =
            super::request_budget::compaction_summary_output_tokens(summary_budget);
        // The summariser's own ceiling, from the same reserve
        // `compute_compaction_summary` subtracts: sizing the chunk with one
        // arithmetic and the request with another is how the input trim used
        // to fire inside a span the caller believed was already small enough.
        let max_input = context.max_tokens.saturating_sub(
            super::request_budget::compaction_summary_input_reserve(summary_budget),
        );

        let count = super::compaction::plan_head_chunk(
            &context.messages,
            remove_tokens,
            max_input,
            &summariser_model,
        );
        if count == 0 {
            return Err(AgentError::Internal(format!(
                "head chunk refused: {} messages / {} tokens above target, {} input budget — \
                 no span worth a continuation document (#996)",
                context.messages.len(),
                remove_tokens,
                max_input,
            )));
        }

        // #1269: the request's allowance is derived from the chunk's OWN
        // input, the way the background spawn derives it from the span it
        // summarises — not the flat document-budget-plus-headroom constant.
        // The chunk is what the request pays for, and a chunk smaller than
        // the full budget must not borrow the full budget's allowance.
        let chunk_input_tokens =
            super::compaction::head_chunk_tokens(&context.messages, count, &summariser_model);
        let scope = CompactionScope::FullWindow;
        let max_output_tokens = super::request_budget::compaction_summary_request_allowance_for(
            scope,
            chunk_input_tokens,
            summary_budget,
        );

        // The snapshot is the chunk and ONLY the chunk. The budget fields stay
        // the real window's: `remaining_budget` in the prompt describes what
        // the request has left, not what the chunk happens to weigh.
        let snapshot = context.messages[..count].to_vec();
        let document = Self::compute_compaction_summary(
            provider,
            self.fallback_chain_snapshot(),
            session_id,
            scope,
            snapshot,
            context.token_count,
            context.max_tokens,
            context.context_usage_pct(),
            summariser_model,
            max_output_tokens,
            summary_budget,
            self.get_working_directory_for_session(session_id),
            self.auto_approve_tools,
            cancel,
            self.compaction_attempt_deadline(session_id),
            notifier,
            context_inventory,
            super::compaction_event::CompactionRunContext::auto_sync(
                super::compaction::BudgetPhase::MidLoop,
            ),
            1,
        )
        .await?;

        // #994: a document cut at MaxTokens is not a summary. Nothing here
        // welds a fragment over the span: the cut is refused, the caller's
        // safety net truncates with an explicit marker instead.
        if document.truncated {
            return Err(AgentError::Internal(
                "head chunk summariser document was CUT at MaxTokens — refusing the cut (#994)"
                    .to_string(),
            ));
        }

        let decorate_opts = CompactionDecorateOpts {
            session_id,
            plan_session: self.plan_session_override,
            harness: CompactionHarnessAttach {
                subagents: self.subagent_manager.clone(),
                background: self.background_manager.clone(),
            },
            tail_messages: Some(&context.messages[count..]),
        };
        // #1069: this was the one summariser path that welded the document in
        // unchecked, so a thin one — no §0, no manifest — became the summary of
        // the span it replaced, and nothing downstream could tell. The other
        // paths gate; this one now gates too, and refuses rather than retries
        // for the reason the CUT branch above already gives: another attempt
        // sends the same request to the same summariser, and the caller's
        // safety net truncates with an explicit marker instead.
        let (summary, ok) = Self::gate_finalized_continuation_document(
            document.text,
            &decorate_opts,
            document_budget,
        )
        .await;
        if !ok {
            return Err(AgentError::Internal(
                "head chunk summariser returned a thin continuation document — refusing the cut \
                 (#1069)"
                    .to_string(),
            ));
        }

        // The `&mut context` held across the await is the point: nothing can
        // append to the window while the summariser runs, so the span it read
        // is exactly the span this cuts.
        let (applied_marker, removed) =
            AgentContext::compact_head_with_summary(context, count, &summary);
        tracing::info!(
            "Head cut (#996): summarised and removed {removed} messages, kept the tail verbatim — \
             now at {:.0}% ({} tokens)",
            context.context_usage_pct(),
            context.token_count,
        );
        Ok((summary, applied_marker, document.input_tokens))
    }

    /// The documents block for the continuation document (#831).
    ///
    /// Paths only, never bodies: a body injected here is paid for on every
    /// subsequent turn of the new window, while a path costs one line and the
    /// agent can re-read what the pending work actually needs. Same cap and
    /// same newest-first order as the inventory table — one source, so the two
    /// surfaces cannot disagree about what this session read.
    ///
    /// `None` when nothing was read, so a session that reads no `.md` files
    /// gets a continuation document byte-identical to before.
    fn documents_block(session_id: Uuid) -> Option<String> {
        use crate::brain::tools::retained_docs::{DocStatus, inventory_documents};

        let (documents, omitted) = inventory_documents(session_id);
        if documents.is_empty() {
            return None;
        }
        let mut out = String::from(
            "## Documents read pre-compaction\n\
             Harness-written: `.md` files this session read whole. Bodies are not included — \
             re-read one with `read_file` when the pending work depends on it.\n",
        );
        for doc in &documents {
            let detail = match doc.status {
                DocStatus::Ok => format!("{} lines", doc.lines.unwrap_or(0)),
                DocStatus::TooLarge => {
                    format!("large: {} KiB", doc.bytes.unwrap_or(0).div_ceil(1024))
                }
                DocStatus::Unreadable => "unreadable".to_string(),
            };
            out.push_str(&format!("- {} ({detail})\n", doc.path.display()));
        }
        if omitted > 0 {
            out.push_str(&format!("- (+{omitted} more, older reads)\n"));
        }
        Some(out.trim_end().to_string())
    }

    /// Attach the state a model's prose summary cannot be trusted to carry.
    ///
    /// Three blocks are harness-written so they survive a summary that forgot
    /// them, and all three ride INSIDE the persisted marker rather than arriving
    /// as separate messages that can scroll away:
    ///
    /// - session plan artifacts, so the post-compaction agent resumes the plan
    ///   instead of rediscovering it;
    /// - live sub-agent IDs, so `status` / `tell` / `cancel` still have
    ///   something to address (#936);
    /// - documents this session read whole, so project law it obeyed survives
    ///   the summary that dropped it (#831).
    ///
    /// Owns no `&self` and takes the manager by value: the background
    /// summariser calls it from a spawned task with nothing but a snapshot.
    pub(crate) async fn decorate_compaction_summary(
        summary: String,
        opts: &CompactionDecorateOpts<'_>,
    ) -> String {
        // #1182: the INVARIANT half of a delegated child's brief, replayed
        // verbatim. It is frozen on disk because nothing can re-derive it —
        // the rules, the working directory and the task text exist only in the
        // spawn message the first compaction ate.
        //
        // UNNUMBERED `##` on purpose. `is_must_keep_section` protects
        // `None | 0 | 7 | 8 | 9 | 10`, so an unnumbered block is kept and a
        // `## 11.` block would be TRIMMABLE — the opposite of the design
        // document's assumption, which was written against an older trimmer.
        let summary = match opts.plan_session {
            Some(plan_sid) => match delegated_brief_block(plan_sid).await {
                Some(block) => format!("{summary}\n\n{block}"),
                None => summary,
            },
            None => summary,
        };
        // The MUTABLE half: title, done/total, every row and its status, read
        // from the plan file at THIS instant. Two blocks, two provenances — the
        // brief above can never assert a status because it carries none.
        let summary = match plan_state_block(opts.session_id, opts.plan_session).await {
            Some(block) => format!("{summary}\n\n{block}"),
            None => summary,
        };
        let summary = match opts
            .harness
            .subagents
            .as_ref()
            // #1233: scoped to THIS session. The manager is process-global, so
            // an unscoped read listed every lane's children under a "Do NOT
            // spawn duplicates" instruction that only ever applied to one.
            .and_then(|m| m.format_running_for_compaction(opts.session_id))
        {
            Some(block) => format!("{summary}\n\n{block}"),
            None => summary,
        };
        let summary = match format_live_background_work_for_compaction(
            opts.session_id,
            opts.harness.background.clone(),
            opts.tail_messages,
        ) {
            Some(block) => format!("{summary}\n\n{block}"),
            None => summary,
        };
        match Self::documents_block(opts.session_id) {
            Some(block) => format!("{summary}\n\n{block}"),
            None => summary,
        }
    }

    /// Decorate, then bound the WHOLE document (#934).
    ///
    /// `compute_compaction_summary` enforces the budget on the model's own
    /// output, because the #482 artifact correction must run against a trimmed
    /// document. But decoration is appended by the caller, AFTER that guard has
    /// already returned — so on 2026-11-21 the persisted document was
    /// budget-compliant in its generated half and over budget in total, by
    /// however much the plan block, the live sub-agent roster and the documents
    /// list happened to weigh. The overrun grew with the roster.
    ///
    /// Enforcement therefore runs a second time here, on the finished document.
    /// It is safe to trim at this point: every decoration block is an
    /// UNNUMBERED `##` heading, and `split_summary_sections` breaks on those
    /// too, so each becomes its own section whose `number` is `None` and which
    /// `is_must_keep_section` therefore protects — the trimmer cannot reach
    /// decoration, and the cut lands on the prose (§1, then §3, §5, §6) where
    /// the sessions ranked it. When decoration ALONE exceeds the budget the
    /// guard WARNs and ships it, which is the honest outcome: the roster is not
    /// something a woken agent can recover from the document.
    ///
    /// That boundary is load-bearing rather than incidental (#934): splitting
    /// on `## N.` alone absorbed the decoration into the span of whichever
    /// numbered section preceded it, so a document ending on a TRIMMABLE
    /// section lost its plan block, roster and documents list when that section
    /// was stubbed. Production masked it because the last numbered section is
    /// the manifest (§10, must-keep); a fixture ending at §1 did not.
    pub(crate) async fn finalize_continuation_document(
        summary: String,
        opts: &CompactionDecorateOpts<'_>,
        // #1275: the continuation-DOCUMENT budget, resolved from
        // `[agent] compaction_summary_max_tokens` (or its default). Passed in
        // rather than read from a constant, so the trim guard, the prompt's
        // `{summary_budget_tokens}` and the retry allowance all bound to the
        // one configured number.
        document_budget_tokens: u32,
    ) -> String {
        let decorated = Self::decorate_compaction_summary(summary, opts).await;
        Self::enforce_summary_budget(decorated, document_budget_tokens as usize)
    }

    /// Decorate and trim, then fail closed when §0 or the manifest is missing (#1018).
    pub(crate) async fn gate_finalized_continuation_document(
        summary: String,
        opts: &CompactionDecorateOpts<'_>,
        document_budget_tokens: u32,
    ) -> (String, bool) {
        let text =
            Self::finalize_continuation_document(summary, opts, document_budget_tokens).await;
        let ok = continuation_document_complete(&text);
        if !ok {
            Self::warn_on_summary_invariants(&text);
            tracing::warn!(
                "gate_finalized_continuation_document: thin continuation document — \
                 missing §0 and/or context-manifest; not acceptable as a summary (#1018)"
            );
        }
        (text, ok)
    }

    /// Send the summariser request, walking `[providers.fallback]` when the
    /// session's provider fails (#1247).
    ///
    /// Compaction used to call `provider.complete()` once and surface whatever
    /// came back. Every other request path in the process walks the chain, so
    /// a session whose primary was rate-limited or out of credit kept chatting
    /// happily via a fallback while `/compact` died on the dead primary — and
    /// with the context window full, a session that cannot compact cannot
    /// recover at all.
    ///
    /// Mirrors the tool loop's walk deliberately: skip the primary's own name,
    /// try every remaining entry in configured order (#1251 — no provider is
    /// ever dropped from the walk for having failed before), remap the model
    /// to each fallback's default when it doesn't carry the requested one,
    /// and report the whole ledger if everything dies.
    /// `pub(crate)` for the regression tests in `src/tests` — no caller outside
    /// Bound on a single summariser attempt for a session with no compaction
    /// history to scale from.
    ///
    /// Calibrated for real-world reasoning summarisers:
    /// TTFT (~10s) + ample reasoning headroom (60–90s) + generation of up to
    /// 8,000 output tokens at TPS=40 (200s) = ~270–300s.
    ///
    /// Not a guess: this covers the p95 of compaction durations across fleet
    /// operations while preventing premature truncation of reasoning models.
    pub(crate) const COMPACTION_ATTEMPT_FLOOR: std::time::Duration =
        std::time::Duration::from_secs(300);

    /// One summariser attempt, bounded.
    ///
    /// HTTP providers already cap a single request at
    /// `anthropic.rs::DEFAULT_TIMEOUT` (300s). CLI providers carry no timeout
    /// at all, so a summariser that stopped answering held the session for as
    /// long as the process felt like living, and the fallback chain below was
    /// never reached because the first attempt never returned (#1255). This
    /// extends the bound every HTTP provider already honours to the ones that
    /// do not, and a provider that blows it is handed on rather than waited
    /// out: `Timeout` is retryable, so `should_try_next_provider` walks.
    ///
    /// HTTP providers are asked through `stream()` and the stream is folded
    /// into one response by [`super::compaction_stream::collect_stream`]
    /// (#1519). The non-streaming request held the gateway's connection open
    /// until the whole summary existed, and a summary of a full window does
    /// not finish inside a gateway idle limit of about two minutes, so the
    /// request came back 504 on every retry while chat turns on the same
    /// model streamed fine. CLI providers keep `complete()`: there is no
    /// gateway in front of a subprocess, and their stream path is the one
    /// that runs tools.
    async fn compaction_attempt(
        provider: &Arc<dyn Provider>,
        request: LLMRequest,
        deadline: std::time::Duration,
    ) -> std::result::Result<
        crate::brain::provider::LLMResponse,
        crate::brain::provider::ProviderError,
    > {
        let attempt = async {
            if provider.cli_handles_tools() {
                provider.complete(request).await
            } else {
                let stream = provider.stream(request).await?;
                let idle_timeout = provider
                    .stream_idle_timeout()
                    .unwrap_or(std::time::Duration::from_secs(30));
                super::compaction_stream::collect_stream_with_timeout(stream, idle_timeout).await
            }
        };
        match tokio::time::timeout(deadline, attempt).await {
            Ok(result) => result,
            Err(_) => {
                tracing::warn!(
                    "Compaction: provider '{}' produced nothing in {:?} — moving on",
                    provider.name(),
                    deadline,
                );
                Err(crate::brain::provider::ProviderError::Timeout(
                    deadline.as_secs(),
                ))
            }
        }
    }

    /// compaction should send a summariser request.
    pub(crate) async fn complete_compaction_request(
        primary: &Arc<dyn Provider>,
        fallbacks: &[Arc<dyn Provider>],
        request: LLMRequest,
        cancel: &CancellationToken,
        attempt_deadline: std::time::Duration,
        notifier: Option<&super::compaction_notice::CompactionNotifier>,
    ) -> Result<crate::brain::provider::LLMResponse> {
        use super::compaction_notice::CompactionStep;
        use crate::brain::provider::error as provider_error;

        let primary_name = primary.name().to_string();
        let first_err = tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                tracing::info!("Compaction cancelled before completion");
                return Err(AgentError::Cancelled);
            }
            r = Self::compaction_attempt(primary, request.clone(), attempt_deadline) => match r {
                Ok(response) => return Ok(response),
                Err(e) => e,
            },
        };

        if fallbacks.is_empty() || !provider_error::should_try_next_provider(&first_err) {
            if let Some(n) = notifier {
                n.step(CompactionStep::Failed {
                    detail: format!(
                        "'{}': {}",
                        primary_name,
                        provider_error::short_error_reason(&first_err)
                    ),
                });
            }
            return Err(AgentError::Provider(first_err));
        }

        tracing::warn!(
            "Compaction: primary '{}' failed ({}) — walking fallback chain",
            primary_name,
            provider_error::short_error_reason(&first_err),
        );
        if let Some(n) = notifier {
            n.step(CompactionStep::AttemptFailed {
                provider: primary_name.clone(),
                reason: provider_error::short_error_reason(&first_err),
            });
        }

        // Size is the one failure where the order matters: a narrower window
        // than the one that just refused is a refusal spent before the
        // answer, so an overflow walks widest first (#1379). Everything else
        // keeps the configured order.
        let ordered: Vec<Arc<dyn Provider>> = if matches!(
            first_err,
            crate::brain::provider::ProviderError::ContextLengthExceeded(_)
        ) {
            crate::brain::provider::chain_order::widest_first(fallbacks)
        } else {
            fallbacks.to_vec()
        };

        let mut tried: Vec<String> = Vec::new();
        let mut last_err = first_err;

        for fallback in &ordered {
            let name = fallback.name().to_string();
            if name == primary_name {
                continue;
            }
            // A substitute runs its own configured model, not the one the
            // failed request carried; the same rule the chat chain applies,
            // through the same function (#1374).
            let fb_request =
                crate::brain::provider::fallback::substitute_request(fallback.as_ref(), &request);
            tracing::info!(
                "Compaction: trying fallback provider '{}' (model '{}')",
                name,
                fb_request.model
            );
            if let Some(n) = notifier {
                n.step(CompactionStep::TryingFallback {
                    provider: name.clone(),
                    model: fb_request.model.clone(),
                });
            }

            let err = tokio::select! {
                biased;
                _ = cancel.cancelled() => {
                    tracing::info!("Compaction cancelled while walking fallback chain");
                    return Err(AgentError::Cancelled);
                }
                r = Self::compaction_attempt(fallback, fb_request, attempt_deadline) => match r {
                    Ok(response) => {
                        tracing::info!("Compaction served by fallback '{}'", name);
                        return Ok(response);
                    }
                    Err(e) => e,
                },
            };

            tried.push(format!(
                "{}: {}",
                name,
                provider_error::short_error_reason(&err)
            ));
            if let Some(n) = notifier {
                n.step(CompactionStep::AttemptFailed {
                    provider: name.clone(),
                    reason: provider_error::short_error_reason(&err),
                });
            }
            last_err = err;
        }

        let summary = provider_error::chain_exhausted_summary(
            &primary_name,
            &provider_error::short_error_reason(&last_err),
            &tried,
        );
        tracing::error!("Compaction: fallback chain exhausted: {summary}");
        if let Some(n) = notifier {
            n.step(CompactionStep::Failed {
                detail: summary.clone(),
            });
        }
        Err(AgentError::Provider(provider_error::with_chain_summary(
            last_err, summary,
        )))
    }

    /// #778/#994: one summariser attempt, retried ONCE if the provider
    /// answered but produced no usable document.
    ///
    /// A short document is worse than no document. `enforce_summary_budget` can
    /// only re-attach the `context-manifest` fence and the §0 obligation line
    /// from a document that already carries them, so an empty stub lands as a
    /// fence-less document and the resuming turn loses its manifest. Measured
    /// 2026-10-15: 8 empty documents in a single day, one session compacting
    /// four times in two minutes because an empty summary bought it no room.
    ///
    /// Two shapes are retried, and they are the same failure at different
    /// points of the allowance (#994): an EMPTY document (#778), and a CUT one —
    /// `finish_reason=length` (`StopReason::MaxTokens`), which means the output
    /// limit ended the document mid-sentence. A cut document is the one the old
    /// predicate waved through: it is non-empty, so it was returned as healthy
    /// and persisted as a complete-looking note (measured 2026-11-24: an 848-byte
    /// note from a 21,904-character reasoning payload and zero text characters;
    /// 9 cut attempts in one day). It also fits the summary budget by
    /// construction, so `enforce_summary_budget`'s trimmer never sees it — the
    /// provider's own stop reason is the only place the cut is visible.
    ///
    /// An `Err` is the fallback walk's business inside
    /// `complete_compaction_request`, and re-driving it here would double the
    /// chain. The retry budget is exactly one extra request (owner cap 2, same
    /// as #778): a provider that cuts twice is not going to write the document
    /// on a third ask, and the caller turns the cut into an explicit
    /// no-summary instead of a short note. The notifier rides both attempts —
    /// `CompactionStep::Failed` is emitted on the error path alone, so a
    /// successful retry cannot double-report.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn complete_compaction_request_with_retry(
        primary: &Arc<dyn Provider>,
        fallbacks: &[Arc<dyn Provider>],
        request: LLMRequest,
        cancel: &CancellationToken,
        attempt_deadline: std::time::Duration,
        // #1269: the DOCUMENT budget for this scope/input, i.e. what the
        // re-ask is allowed once the reasoning headroom is no longer lent to
        // it. The first request carried document + reasoning headroom; the
        // re-ask carries the document budget plus a finishing margin (#1275),
        // because reasoning is what spent the allowance on the attempt that
        // cut and a re-ask at the budget exactly cannot finish an over-budget
        // document.
        document_budget_tokens: u32,
        notifier: Option<&super::compaction_notice::CompactionNotifier>,
        mut models_tried: Option<&mut Vec<String>>,
    ) -> Result<crate::brain::provider::LLMResponse> {
        use super::compaction_notice::CompactionStep;
        use crate::brain::provider::error as provider_error;
        use crate::brain::provider::fallback::substitute_request;

        let mut tried: Vec<String> = Vec::new();
        let mut push_tried = |provider: &Arc<dyn Provider>, model: &str| {
            let label = format!("{}/{}", provider.name(), model);
            tried.push(label.clone());
            if let Some(out) = models_tried.as_deref_mut() {
                out.push(label);
            }
        };

        let response = Self::complete_compaction_request(
            primary,
            fallbacks,
            request.clone(),
            cancel,
            attempt_deadline,
            notifier,
        )
        .await?;
        push_tried(primary, &request.model);

        if !Self::summariser_answer_is_retryable(&response) {
            return Ok(response);
        }

        tracing::warn!(
            "compute_compaction_summary: the summariser returned {} \
             (stop_reason={:?}, output_tokens={}, reasoning_tokens={}) — re-asking the primary \
             once at the document budget plus a finishing margin (#778/#994/#1269/#1275)",
            if Self::completion_is_cut(&response) {
                "a CUT document"
            } else {
                "an EMPTY document"
            },
            response.stop_reason,
            response.usage.output_tokens,
            response.usage.reasoning_tokens
        );

        let primary_name = primary.name().to_string();
        let mut last_retryable = response;

        // #1269: the model that CUT is the first thing to re-ask, and this
        // walk never did — it went straight to the fallback chain, so the one
        // provider measured as able to serve this session was not asked
        // again, and every fallback inherited the allowance that had just
        // failed. Two corrections make the second ask worth its cost:
        //
        // 1. the allowance drops from the reasoning-inclusive request
        //    allowance to the DOCUMENT budget the prompt itself states, so a
        //    model that spent its allowance thinking is not handed the same
        //    amount to spend thinking again;
        // 2. the model id becomes the one the gateway reported as SERVED
        //    (`resolved_model`) when it reported one. The off-spelling in
        //    `reasoning_disable::wire_for_disabled` is keyed on the model id,
        //    so a request carrying "auto" matched no family and fell through
        //    to the generic pair gateways ignore — which is how a request that
        //    asked for reasoning off came back with 4 000-6 600 reasoning
        //    tokens and no document.
        let mut retry_request = request
            .clone()
            // #1275: the re-ask is allowed the document budget PLUS a finishing
            // margin, never the budget exactly. Measured 2026-12-21, the three
            // ops-profile cuts landed at 3 071 / 3 088 / 3 095 tokens against a
            // 3 000 budget and the re-ask was sized at `max_tokens 3000` — the
            // same wall — so it cut again. A document that merely overruns the
            // stated budget must be able to FINISH on the re-ask.
            .with_max_tokens(super::request_budget::compaction_summary_retry_allowance(
                document_budget_tokens,
            ));
        if let Some(served) = last_retryable
            .resolved_model
            .as_deref()
            .map(str::trim)
            .filter(|m| !m.is_empty())
        {
            // The same invariant `compute_compaction_summary` enforces before
            // the first request: never send this provider a model id it does
            // not publish. An empty `supported_models()` means "unknown, take
            // the caller's word", which is the gateway case this aims at.
            let supported = primary.supported_models();
            if supported.is_empty() || supported.iter().any(|m| m == served) {
                retry_request.model = served.to_string();
            } else {
                tracing::info!(
                    "Compaction: served model '{}' is not in the supported list of '{}' — \
                     keeping '{}' for the re-ask (#1269)",
                    served,
                    primary_name,
                    retry_request.model,
                );
            }
        }
        tracing::info!(
            "Compaction: re-asking primary '{}' once at the document budget plus a finishing \
             margin (model '{}', max_tokens {}, budget {}) (#1269/#1275)",
            primary_name,
            retry_request.model,
            retry_request.max_tokens.unwrap_or_default(),
            document_budget_tokens,
        );
        push_tried(primary, &retry_request.model);

        let retry = tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                tracing::info!("Compaction cancelled before the primary re-ask (#1269)");
                return Err(AgentError::Cancelled);
            }
            r = Self::compaction_attempt(primary, retry_request, attempt_deadline) => r,
        };

        match retry {
            Ok(resp) if !Self::summariser_answer_is_retryable(&resp) => {
                tracing::info!(
                    "Compaction: primary '{}' produced a usable summariser document on the \
                     re-ask (#1269)",
                    primary_name
                );
                if !tried.is_empty() {
                    tracing::info!(
                        target: "compaction_event",
                        summariser_models_tried = %tried.join(", "),
                        "compaction summariser models tried"
                    );
                }
                return Ok(resp);
            }
            Ok(resp) => {
                if let Some(n) = notifier {
                    n.step(CompactionStep::AttemptFailed {
                        provider: primary_name.clone(),
                        reason: "empty or cut summariser document on the re-ask".to_string(),
                    });
                }
                last_retryable = resp;
            }
            Err(e) if provider_error::should_try_next_provider(&e) => {
                if let Some(n) = notifier {
                    n.step(CompactionStep::AttemptFailed {
                        provider: primary_name.clone(),
                        reason: provider_error::short_error_reason(&e),
                    });
                }
            }
            Err(e) => {
                if let Some(n) = notifier {
                    n.step(CompactionStep::Failed {
                        detail: format!(
                            "'{primary_name}': {}",
                            provider_error::short_error_reason(&e)
                        ),
                    });
                }
                return Err(AgentError::Provider(e));
            }
        }

        tracing::warn!(
            "compute_compaction_summary: the primary is still without a usable document \
             after the re-ask — walking the fallback chain (#778/#994/#1007)"
        );

        for fallback in fallbacks {
            if fallback.name() == primary_name {
                continue;
            }
            let fb_request = substitute_request(fallback.as_ref(), &request);
            let fb_name = fallback.name().to_string();
            tracing::info!(
                "Compaction: retryable summariser answer — trying fallback '{}' (model '{}')",
                fb_name,
                fb_request.model
            );
            if let Some(n) = notifier {
                n.step(CompactionStep::TryingFallback {
                    provider: fb_name.clone(),
                    model: fb_request.model.clone(),
                });
            }
            push_tried(fallback, &fb_request.model);

            let attempt = tokio::select! {
                biased;
                _ = cancel.cancelled() => {
                    tracing::info!("Compaction cancelled while walking fallback chain for retryable answer");
                    return Err(AgentError::Cancelled);
                }
                r = Self::compaction_attempt(fallback, fb_request, attempt_deadline) => r,
            };

            match attempt {
                Ok(resp) if !Self::summariser_answer_is_retryable(&resp) => {
                    tracing::info!(
                        "Compaction: fallback '{}' produced a usable summariser document",
                        fb_name
                    );
                    if !tried.is_empty() {
                        tracing::info!(
                            target: "compaction_event",
                            summariser_models_tried = %tried.join(", "),
                            "compaction summariser models tried"
                        );
                    }
                    return Ok(resp);
                }
                Ok(resp) => {
                    if let Some(n) = notifier {
                        n.step(CompactionStep::AttemptFailed {
                            provider: fb_name,
                            reason: "empty or cut summariser document".to_string(),
                        });
                    }
                    last_retryable = resp;
                }
                Err(e) if provider_error::should_try_next_provider(&e) => {
                    if let Some(n) = notifier {
                        n.step(CompactionStep::AttemptFailed {
                            provider: fb_name.clone(),
                            reason: provider_error::short_error_reason(&e),
                        });
                    }
                    // #1269: a billing refusal that names an affordable size
                    // is an instruction, not a dead end — the SAME provider
                    // will answer at the size it named. Re-asking it there
                    // buys a document now instead of a truncated-summary
                    // marker later, for one request. The size comes out of
                    // the error body; a refusal that names none falls through
                    // to the next provider exactly as before.
                    let Some(affordable) = provider_error::affordable_output_tokens(&e) else {
                        continue;
                    };
                    let affordable_request =
                        substitute_request(fallback.as_ref(), &request).with_max_tokens(affordable);
                    tracing::info!(
                        "Compaction: fallback '{}' refused the allowance and named {} — \
                         re-asking it at that size (#1269)",
                        fb_name,
                        affordable
                    );
                    let sized = tokio::select! {
                        biased;
                        _ = cancel.cancelled() => {
                            tracing::info!("Compaction cancelled before the affordable-size re-ask");
                            return Err(AgentError::Cancelled);
                        }
                        r = Self::compaction_attempt(fallback, affordable_request, attempt_deadline) => r,
                    };
                    match sized {
                        Ok(resp) if !Self::summariser_answer_is_retryable(&resp) => {
                            tracing::info!(
                                "Compaction: fallback '{}' produced a usable summariser \
                                 document at {} tokens (#1269)",
                                fb_name,
                                affordable
                            );
                            if !tried.is_empty() {
                                tracing::info!(
                                    target: "compaction_event",
                                    summariser_models_tried = %tried.join(", "),
                                    "compaction summariser models tried"
                                );
                            }
                            return Ok(resp);
                        }
                        Ok(resp) => last_retryable = resp,
                        Err(e) if provider_error::should_try_next_provider(&e) => {
                            if let Some(n) = notifier {
                                n.step(CompactionStep::AttemptFailed {
                                    provider: fb_name,
                                    reason: provider_error::short_error_reason(&e),
                                });
                            }
                        }
                        Err(e) => {
                            if let Some(n) = notifier {
                                n.step(CompactionStep::Failed {
                                    detail: format!(
                                        "'{}': {}",
                                        fb_name,
                                        provider_error::short_error_reason(&e)
                                    ),
                                });
                            }
                            return Err(AgentError::Provider(e));
                        }
                    }
                }
                Err(e) => {
                    if let Some(n) = notifier {
                        n.step(CompactionStep::Failed {
                            detail: format!(
                                "'{}': {}",
                                fb_name,
                                provider_error::short_error_reason(&e)
                            ),
                        });
                    }
                    return Err(AgentError::Provider(e));
                }
            }
        }

        if !tried.is_empty() {
            tracing::warn!(
                target: "compaction_event",
                summariser_models_tried = %tried.join(", "),
                "compaction summariser: all attempts empty or cut"
            );
        }
        Ok(last_retryable)
    }

    /// #778/#994: whether this answer is worth ONE more summariser request.
    ///
    /// Empty (the provider wrote nothing) or cut (`finish_reason=length`, the
    /// output allowance ran out mid-document). Anything else is a document, and
    /// a document must not cost a second request.
    ///
    /// `pub(crate)` so the truth table in `src/tests/compaction_retry_test.rs`
    /// pins the classification directly, not only through a mock provider.
    pub(crate) fn summariser_answer_is_retryable(
        response: &crate::brain::provider::LLMResponse,
    ) -> bool {
        Self::extract_text_from_response(response).trim().is_empty()
            || Self::completion_is_cut(response)
    }

    /// #994: the answer is a document CUT at source — the output limit ended it.
    ///
    /// Read once the retry budget is spent: whatever text arrived, the
    /// provider's own verdict says the document is incomplete, so it must not
    /// be persisted as a summary. `warn_if_summary_truncated` (#1933) states
    /// the same rule for the log; this is the predicate the persistence path
    /// acts on.
    pub(crate) fn completion_is_cut(response: &crate::brain::provider::LLMResponse) -> bool {
        matches!(
            response.stop_reason,
            Some(crate::brain::provider::StopReason::MaxTokens)
        )
    }

    /// #1930: the summariser's system prompt. Dense knowledge transfer under a
    /// hard budget — the document is trimmed mechanically if it overruns, so
    /// the instruction is completeness of FACTS, not volume of prose.
    ///
    /// #929: the text lives in the prompt file now; this reads the compiled-in
    /// default, which is what the source-pinned budget test asserts against.
    #[allow(dead_code)]
    pub(crate) fn compaction_system_prompt() -> String {
        CompactionPrompts::compiled_default()
            .system_prompt()
            .to_string()
    }

    /// #1930: the closing directive of the continuation-document prompt — the
    /// hard budget and the order in which it is spent.
    ///
    /// The prompt used to close by ordering maximum verbosity, with no stated
    /// size and nothing trimming the result: measured 2026-10-04 that produced a
    /// 27.8 KB mean (max 69.2 KB) against a 3 000-token budget. Retention is
    /// ordered so the blocks a woken agent cannot work without (obligation
    /// status, the `context-manifest` fence, the next step, the Recovery
    /// Playbook) are named MUST, and the cheapest content to drop (long
    /// snippets, long quotes) is named FIRST TO GO.
    ///
    /// #929: the text lives in the prompt file now; this reads the compiled-in
    /// default, which is what the source-pinned budget test asserts against.
    #[allow(dead_code)]
    pub(crate) fn compaction_budget_directive(summary_budget_tokens: u32) -> String {
        CompactionPrompts::compiled_default().budget_directive(summary_budget_tokens)
    }

    /// #1649: the scope header prepended to the summariser prompt. Empty for
    /// `FullWindow` — the first-compaction prompt stays byte-identical to the
    /// classic one (the parity probe pins this). Delta and consolidation get
    /// a short prelude that re-aims the same exhaustive body at their
    /// narrower input instead of duplicating the whole prompt per scope.
    ///
    /// #929: the text lives in the prompt file now; this reads the compiled-in
    /// default, which is what the scope-prelude test asserts against.
    #[allow(dead_code)]
    pub(crate) fn compaction_scope_prelude(scope: CompactionScope) -> String {
        CompactionPrompts::compiled_default().scope_prelude(scope)
    }

    /// Size cell for the inventory table. `None` means "we could not weigh this
    /// name" and renders `—` (#856): a fabricated number is worse than a dash,
    /// because the dash is visibly unknown and the number gets copied.
    fn inventory_size(tokens: Option<usize>) -> String {
        match tokens {
            Some(t) => t.to_string(),
            None => "—".to_string(),
        }
    }

    /// Percentage cell for the inventory table. `None` is unweighable → `—`.
    fn inventory_pct(tokens: Option<usize>, snapshot_max_tokens: usize) -> String {
        match tokens {
            None => "—".to_string(),
            Some(_) if snapshot_max_tokens == 0 => "0.0%".to_string(),
            Some(t) => format!("{:.1}%", (t as f64 / snapshot_max_tokens as f64) * 100.0),
        }
    }

    /// Format dynamic markdown table of currently active skills, consumed auxiliary
    /// skill documents, documents the session read whole, and lazy tools, their token
    /// sizes, and percentage of total context window for the compaction prompt.
    ///
    /// #856: a name that resolves to nothing is still LISTED (the model needs to
    /// see the vocabulary it used was wrong) but carries `—` for size and share
    /// and is not charged to the footer. Nothing is active, so nothing is billed.
    pub fn format_context_inventory(
        snapshot_max_tokens: usize,
        active_skills: &std::collections::HashSet<String>,
        seen_aux: &std::collections::HashMap<String, Vec<String>>,
        active_tools: &std::collections::HashSet<String>,
        tool_registry: Option<&std::sync::Arc<crate::brain::tools::ToolRegistry>>,
        documents: &[crate::brain::tools::retained_docs::DocEntry],
        documents_omitted: usize,
    ) -> String {
        let all_skills = crate::brain::skills::load_all_skills();
        // Cells are pre-rendered: a document row may carry `(skipped: 12 KiB)`
        // or `—` where a skill row carries a token count and a percentage.
        let mut rows: Vec<(String, &'static str, String, String)> = Vec::new();
        let mut total_tokens = 0usize;

        let mut sorted_skills: Vec<_> = active_skills.iter().collect();
        sorted_skills.sort();
        for skill_name in sorted_skills {
            // #179: one canonicalisation rule for the whole crate. The table
            // must name the same string the manifest rule tells the model to
            // write — it used to render "/canarya" beside a rule saying
            // "<skill-slug>", so the prompt argued with itself and the spelling
            // the model was told to follow was the one that did not work.
            let normalized = crate::brain::skills::normalize_skill_slug(skill_name);
            // Resolved through the catalog lookup, not by name equality: an
            // active key may be a qualified `<repo-dir-name>/<slug>` or the
            // directory spelling of a skill whose frontmatter says otherwise
            // (#1314 step 5). Name equality would bill those rows as
            // `(unknown skill)`.
            let skill = crate::brain::skills::find_in(&all_skills, &normalized);
            // #856: an unresolved slug is a name the manifest invented — 33 of
            // 254 `active_skills` entries on 2026-11-15 (`coding` for
            // `coding-process`; `coding-standards` for a brain file that was
            // never a skill). Rendering it as a plausible 100-token row made
            // this table — the very vocabulary the prompt tells the model to
            // copy from — endorse the typo, so the summariser carried it into
            // every later manifest. The row stays, for continuity and so the
            // model can see the name it used was never real; but it carries no
            // size, no share and no charge to the footer, because nothing is
            // active. Same discipline the documents block below already
            // follows.
            let skill_tokens = skill.map(|s| AgentContext::estimate_tokens(&s.body));
            if let Some(t) = skill_tokens {
                total_tokens += t;
            } else {
                tracing::warn!(
                    slug = %normalized,
                    raw = %skill_name,
                    "#856: active skill slug resolves to no loaded skill — listed as \
                     (unknown skill), not billed"
                );
            }
            rows.push((
                match skill_tokens {
                    Some(_) => normalized.clone(),
                    None => format!("{normalized} (unknown skill)"),
                },
                "Skill",
                Self::inventory_size(skill_tokens),
                Self::inventory_pct(skill_tokens, snapshot_max_tokens),
            ));

            // Issue #216: account consumed auxiliary skill documents.
            if let Some(files) = seen_aux.get(&normalized) {
                for file_name in files {
                    // #856: the same fabrication one level down — an aux name
                    // that resolves to no real auxiliary file of a real skill
                    // was billed 100 tokens and rendered as a measured row.
                    let aux_tokens = skill.and_then(|s| {
                        s.auxiliary_files
                            .iter()
                            .find(|a| &a.name == file_name)
                            .map(|aux| AgentContext::estimate_tokens(&aux.body))
                    });
                    if let Some(t) = aux_tokens {
                        total_tokens += t;
                    } else {
                        tracing::warn!(
                            slug = %normalized,
                            file = %file_name,
                            "#856: aux document resolves to nothing — listed, not billed"
                        );
                    }
                    rows.push((
                        format!("{normalized}/{file_name}"),
                        "Skill aux",
                        Self::inventory_size(aux_tokens),
                        Self::inventory_pct(aux_tokens, snapshot_max_tokens),
                    ));
                }
            }
        }

        // #831: documents this session read whole. Listed, not injected — the
        // summariser decides which ones to carry into `retained_documents`.
        // Their tokens are deliberately NOT added to `total_tokens`: nothing is
        // active yet, and the footer counts active skills & tools.
        for doc in documents {
            let size_cell = match doc.status {
                crate::brain::tools::retained_docs::DocStatus::Ok => doc.tokens.to_string(),
                crate::brain::tools::retained_docs::DocStatus::TooLarge => {
                    format!("(skipped: {} KiB)", doc.bytes.unwrap_or(0).div_ceil(1024))
                }
                crate::brain::tools::retained_docs::DocStatus::Unreadable => {
                    "(unreadable)".to_string()
                }
            };
            let pct_cell = match doc.status {
                crate::brain::tools::retained_docs::DocStatus::Ok => {
                    let pct = if snapshot_max_tokens > 0 {
                        (doc.tokens as f64 / snapshot_max_tokens as f64) * 100.0
                    } else {
                        0.0
                    };
                    format!("{pct:.1}%")
                }
                _ => "—".to_string(),
            };
            rows.push((
                doc.path.display().to_string(),
                "Document",
                size_cell,
                pct_cell,
            ));
        }
        if documents_omitted > 0 {
            rows.push((
                format!("(+{documents_omitted} more documents read, older)"),
                "",
                String::new(),
                String::new(),
            ));
        }

        let mut sorted_tools: Vec<_> = active_tools.iter().collect();
        sorted_tools.sort();
        for tool_name in sorted_tools {
            // #856: same class — a name the registry does not know was billed a
            // fabricated 150 tokens and rendered as a real lazy tool. A `None`
            // registry means "not supplied", which is equally unweighable, so
            // both land on `—` rather than a guess.
            let tool_tokens = tool_registry
                .and_then(|reg| reg.get(tool_name))
                .map(|t| AgentContext::estimate_tokens(&t.input_schema().to_string()));
            if let Some(t) = tool_tokens {
                total_tokens += t;
            } else if tool_registry.is_some() {
                tracing::warn!(
                    tool = %tool_name,
                    "#856: active lazy tool resolves to no registered tool — listed as \
                     (unknown tool), not billed"
                );
            }
            rows.push((
                match tool_tokens {
                    Some(_) => tool_name.clone(),
                    None if tool_registry.is_some() => format!("{tool_name} (unknown tool)"),
                    None => tool_name.clone(),
                },
                "Lazy Tool",
                Self::inventory_size(tool_tokens),
                Self::inventory_pct(tool_tokens, snapshot_max_tokens),
            ));
        }

        if rows.is_empty() {
            return "*(No active skills or extended lazy tools currently loaded)*\n".to_string();
        }

        let mut out = String::new();
        out.push_str("| Item | Type | Size (Tokens) | % Context |\n");
        out.push_str("|---|---|---|---|\n");
        for (item, kind, tokens, pct) in rows {
            if kind.is_empty() {
                // Full-width continuation row: an omission has to be visible,
                // and it is not itself an item with a type and a size.
                out.push_str(&format!("| {item} | | | |\n"));
            } else {
                out.push_str(&format!("| `{item}` | {kind} | {tokens} | {pct} |\n"));
            }
        }

        let total_pct = if snapshot_max_tokens > 0 {
            (total_tokens as f64 / snapshot_max_tokens as f64) * 100.0
        } else {
            0.0
        };
        let target_tokens =
            crate::brain::skills::configured_retained_set_budget_tokens(snapshot_max_tokens);
        // #1106: the percentage is RENDERED from the configured ratio, never
        // typed. A card telling the model "5%" while the compaction enforces
        // 15% is the prompt/enforcement disagreement the design removes.
        let target_pct = crate::brain::skills::configured_retained_set_budget_ratio() * 100.0;
        out.push_str(&format!(
            "\nTotal active skills & tools: {} tokens ({:.1}% of context window, {} total tokens).\n\
             Guidance: aim to keep active skills and lazy tools <= {:.0}% target (~{} tokens).\n",
            total_tokens, total_pct, snapshot_max_tokens, target_pct, target_tokens
        ));
        if !documents.is_empty() {
            out.push_str(
                "Documents re-injected on wake take the retained-set leftover, with a floor of 10% of the context window.\n",
            );
        }

        out
    }

    /// #994: the marker welded in when the summariser's document was CUT at its
    /// output limit — the honest terminal state for that class.
    ///
    /// The banner must state three things and no more, because each is checked
    /// against the code that runs beside it: (1) no summary exists — the
    /// document was cut short, which is what `finish_reason=length` means; (2)
    /// what happened to the window — the full-window and delta arms DO drop the
    /// messages they would have described, and the consolidation arm replaces
    /// nothing at all (a cut consolidation keeps every frozen segment and only
    /// appends this notice), so the three banners say three different things;
    /// (3) what the woken agent should do instead of guessing.
    ///
    /// Every banner opens with `COMPACTION_MARKER_PREFIX`, so the row classifies
    /// as a marker; the delta and segment arms carry `SEGMENT_SENTINEL` because
    /// the prior segments stay in force and a reload must not anchor on them
    /// (`compaction_boundary`).
    pub(crate) fn truncated_summary_notice(scope: CompactionScope) -> String {
        use crate::brain::agent::context::{COMPACTION_MARKER_PREFIX, SEGMENT_SENTINEL};
        const ASK: &str = "Ask the user to restate anything you need rather than guessing at \
                           what was lost.";
        match scope {
            CompactionScope::FullWindow => format!(
                "{COMPACTION_MARKER_PREFIX} — The conversation was automatically compacted. \
                 NO SUMMARY IS AVAILABLE: the summariser's output hit its token limit and the \
                 continuation document was cut short before it finished writing, so this marker \
                 carries no description of the messages that were dropped to fit the window. \
                 {ASK}]"
            ),
            CompactionScope::DeltaSinceMarker => format!(
                "{COMPACTION_MARKER_PREFIX} — {SEGMENT_SENTINEL} This block carries NO summary: \
                 the summariser's output hit its token limit and the document was cut short \
                 before it finished writing, so the messages since the previous compaction \
                 marker were dropped to fit the window without a summary of them. The earlier \
                 frozen segments above remain in force unchanged; do not re-derive or merge \
                 them. {ASK}]"
            ),
            // Nothing was replaced: the frozen segments stay exactly as they
            // were and this notice rides after them, so the text must NOT claim
            // anything was dropped or superseded.
            CompactionScope::SegmentConsolidation => format!(
                "{COMPACTION_MARKER_PREFIX} — {SEGMENT_SENTINEL} This block carries NO summary: \
                 consolidating the accumulated compaction summaries was skipped because the \
                 summariser's output hit its token limit and the document was cut short before \
                 it finished writing. Every earlier frozen segment above remains in force \
                 unchanged — nothing was replaced or dropped. {ASK}]"
            ),
        }
    }

    /// #994: weld the truncated-summary notice into the window.
    ///
    /// The window still has to come down: the summariser read those messages and
    /// nothing describes them. So the notice takes the document's place exactly
    /// where a summary would have gone — same apply path, same scope dispatch,
    /// different body — and the caller persists this marker instead of a note.
    ///
    /// The one asymmetry is consolidation: replacing the segments with a notice
    /// would DELETE every summary the session had accumulated, which is a far
    /// worse outcome than a failed consolidation. There the notice is appended
    /// as a segment and every prior segment is left standing.
    pub(crate) fn apply_truncated_summary_notice(
        context: &mut AgentContext,
        scope: CompactionScope,
    ) -> String {
        match scope {
            CompactionScope::FullWindow => {
                let tail = context.verbatim_tail_tokens();
                context.compact_with_verbatim_tail_banner(
                    String::new(),
                    tail,
                    &Self::truncated_summary_notice(CompactionScope::FullWindow),
                )
            }
            CompactionScope::DeltaSinceMarker => context.compact_with_delta_summary_banner(
                String::new(),
                &Self::truncated_summary_notice(CompactionScope::DeltaSinceMarker),
            ),
            CompactionScope::SegmentConsolidation => {
                if context.last_marker_index().is_none() {
                    // No segment run to preserve: this is the first compaction
                    // by construction, so the full-window arm is the truthful
                    // one (it drops history, and says so).
                    let tail = context.verbatim_tail_tokens();
                    return context.compact_with_verbatim_tail_banner(
                        String::new(),
                        tail,
                        &Self::truncated_summary_notice(CompactionScope::FullWindow),
                    );
                }
                context.append_segment_marker(&Self::truncated_summary_notice(
                    CompactionScope::SegmentConsolidation,
                ))
            }
        }
    }

    /// #996: is this summariser input too small to produce a document?
    ///
    /// `Some(reason)` means refuse: the call would spend a provider round trip
    /// to write a stub about nothing. Two ways to qualify —
    ///
    /// - no messages at all: the measured 2026-11-24T18:57Z case, where an
    ///   empty snapshot came back as a 2,979-character "Obligation status:
    ///   UNKNOWN" and was persisted as the session's compaction summary;
    /// - fewer than `COMPACTION_MIN_INPUT_TOKENS` (1_000) of input: a
    ///   continuation document costs about that to re-send on EVERY later
    ///   turn, so summarising less than it is net-additive — the window grows
    ///   by the document and the span it replaced was smaller than the
    ///   document.
    ///
    /// `pub(crate)` on purpose: `src/tests/` is outside the `service` module,
    /// and pinning this decision by calling it beats the source-text assertion
    /// `compaction_summary_budget_test` had to use for `pub(super)` items.
    pub(crate) fn summariser_input_rejection(
        included_messages: usize,
        included_tokens: usize,
    ) -> Option<String> {
        if included_messages == 0 {
            return Some(
                "compaction refused: the summariser input is empty — an empty window cannot \
                 produce a continuation document (#996)"
                    .to_string(),
            );
        }
        if included_tokens < super::compaction::COMPACTION_MIN_INPUT_TOKENS {
            return Some(format!(
                "compaction refused: {included_messages} messages / {included_tokens} tokens is \
                 below the {} token floor — a document costs more to re-send than the span it \
                 would replace (#996)",
                super::compaction::COMPACTION_MIN_INPUT_TOKENS,
            ));
        }
        None
    }

    /// Compute a compaction summary from a snapshot of messages.
    ///
    /// This is the LLM-facing half of compaction. It does not touch any live
    /// session state — it operates entirely on the cloned snapshot — so it
    /// is safe to call from a background `tokio::spawn` task while the agent
    /// keeps appending new messages to the live context.
    ///
    /// Returns the document WITH the provider's verdict on it (#994): callers
    /// must check `truncated` before persisting anything. Callers that want to
    /// apply it to a live context should call `apply_compaction_summary` once
    /// the future resolves.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn compute_compaction_summary(
        provider: Arc<dyn Provider>,
        fallbacks: Vec<Arc<dyn Provider>>,
        session_id: Uuid,
        scope: CompactionScope,
        snapshot_messages: Vec<Message>,
        snapshot_token_count: usize,
        snapshot_max_tokens: usize,
        snapshot_usage_pct: f64,
        model_name: String,
        max_output_tokens: u32,
        // #1275: `[agent] compaction_summary_max_tokens`, unresolved. Every
        // document-size decision inside (the prompt's `{summary_budget_tokens}`,
        // the trim budget, the retry allowance, the input reserve) derives from
        // this ONE value, so they cannot disagree about the cap.
        configured_summary_budget: Option<u32>,
        working_directory: PathBuf,
        auto_approve_tools: bool,
        cancel: CancellationToken,
        attempt_deadline: std::time::Duration,
        notifier: Option<super::compaction_notice::CompactionNotifier>,
        context_inventory: String,
        run_ctx: super::compaction_event::CompactionRunContext,
        attempt: u32,
    ) -> Result<CompactionDocument> {
        use super::compaction_event::{
            CompactionEventFields, CompactionEventStage, emit_compaction_event,
        };
        use std::time::Instant;

        let attempt_started = Instant::now();
        let model_for_log = model_name.clone();
        emit_compaction_event(
            CompactionEventStage::SummariserAttemptStart,
            session_id,
            &CompactionEventFields {
                trigger: Some(run_ctx.trigger),
                path: Some(run_ctx.path),
                phase: run_ctx.phase,
                scope: Some(scope),
                usage_pct_before: Some(snapshot_usage_pct),
                // #1037: `snapshot_token_count` is the raw local estimate, so
                // it goes in the raw field. `budget_tokens_before` is left
                // UNSET on purpose: this function holds no `AgentContext`, so
                // it cannot read the static request overhead that separates
                // the two — and inventing one here is the exact ambiguity this
                // issue exists to remove. The stage that owns the context
                // (`gate_fire`, `background_spawn`) carries the budget figure.
                raw_tokens_before: Some(snapshot_token_count),
                messages_before: Some(snapshot_messages.len()),
                model: Some(model_for_log.clone()),
                provider: Some(provider.name().to_string()),
                attempt: Some(attempt),
                ..Default::default()
            },
        );

        let remaining_budget = snapshot_max_tokens.saturating_sub(snapshot_token_count);

        // Skip any leading user messages that consist only of ToolResult blocks —
        // they are orphaned (their tool_use was removed by a prior trim) and would
        // cause the API to reject the request with a 400.
        let start = snapshot_messages
            .iter()
            .position(|m| {
                !(m.role == crate::brain::provider::Role::User
                    && !m.content.is_empty()
                    && m.content.iter().all(|b| {
                        matches!(b, crate::brain::provider::ContentBlock::ToolResult { .. })
                    }))
            })
            .unwrap_or(snapshot_messages.len());

        // Reserve room for the summariser's OUTPUT budget + prompt headroom.
        // Both derive from the SAME resolved budget as the request's
        // `max_output_tokens` (#1930/#1275): a reserve that disagrees with the
        // allowance hands the summariser more input than the window can hold.
        let output_reserve =
            super::request_budget::compaction_summary_input_reserve(configured_summary_budget);
        let max_input_budget = snapshot_max_tokens.saturating_sub(output_reserve);
        let all_msgs = &snapshot_messages[start..];
        let mut running_tokens = 0usize;
        let msgs_to_include: Vec<&Message> = all_msgs
            .iter()
            .rev()
            .take_while(|m| {
                // Counted at the summariser's model (#1063): this trim decides
                // how much the window can hand it, so the estimate has to be
                // in the vocabulary that model will actually be charged in.
                let t = AgentContext::estimate_tokens_static_for(m, &model_name);
                if running_tokens + t <= max_input_budget {
                    running_tokens += t;
                    true
                } else {
                    tracing::warn!(
                        "Compaction: dropping oldest messages to fit input budget ({}/{} tokens used)",
                        running_tokens,
                        max_input_budget,
                    );
                    false
                }
            })
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect();

        tracing::info!(
            "Compaction: sending {} / {} messages to summarizer ({} / {} input tokens, reserving {} for output)",
            msgs_to_include.len(),
            all_msgs.len(),
            running_tokens,
            snapshot_max_tokens,
            output_reserve,
        );

        // #996: an input that cannot produce a document fails CLOSED.
        //
        // Measured 2026-11-24T18:57Z: an empty snapshot reached the summariser,
        // which answered with a 2,979-character "Obligation status: UNKNOWN"
        // stub that was persisted as the session's compaction summary. A
        // document costs ~2,000 tokens to re-send on every later turn, so a
        // span too small to be worth one is a refusal, not a request.
        if let Some(reason) =
            Self::summariser_input_rejection(msgs_to_include.len(), running_tokens)
        {
            return Err(AgentError::Internal(reason));
        }

        let mut summary_messages: Vec<Message> = msgs_to_include.into_iter().cloned().collect();
        summary_messages = super::thinking_trim::strip_thinking_for_summariser(summary_messages);

        // #929: the continuation-document prompt is data now — one load per
        // compaction (not per message), then explicit `{name}` substitution.
        // `format!` cannot take a runtime string, so `body()` renders the
        // template against `BODY_PLACEHOLDERS`, which validation pins.
        let prompts = CompactionPrompts::load(&crate::config::profile::resolve_profile_home());
        let document_budget = super::request_budget::compaction_document_budget_tokens(
            scope,
            snapshot_token_count,
            configured_summary_budget,
        );
        let base_prompt = prompts.body(&BodyValues {
            snapshot_usage_pct,
            snapshot_token_count,
            snapshot_max_tokens,
            remaining_budget,
            context_inventory: context_inventory.as_str(),
            auto_approve_tools,
            summary_budget_tokens: document_budget,
        });

        // #1649: the scope prelude rides in front of the unchanged body;
        // FullWindow gets an empty prelude, so the first-compaction prompt is
        // byte-identical to the classic one.
        let mut compaction_prompt = prompts.scope_prelude(scope);
        compaction_prompt.push_str(&base_prompt);
        summary_messages.push(Message::user(compaction_prompt));

        // Never send a {provider, model} pair the user didn't configure.
        // If the requested model isn't supported by this provider, remap to
        // the provider's own default — same invariant `stream_complete` enforces.
        let mut effective_model = model_name;
        let supported = provider.supported_models();
        if !supported.is_empty() && !supported.iter().any(|m| m == &effective_model) {
            let remapped = provider.default_model().to_string();
            tracing::warn!(
                "compute_compaction_summary: provider '{}' does not support model '{}' — remapping to '{}'",
                provider.name(),
                effective_model,
                remapped,
            );
            effective_model = remapped;
        }

        // #778: the summary document is the payload, and reasoning tokens are
        // charged to the same output allowance — a reasoning model that thinks
        // its way through all 5500 tokens returns no document at all. Measured
        // 2026-10-15: 42 `MaxTokens` stops in one day, 8 of them empty. The
        // summariser formats; it has nothing to reason about.
        let request = LLMRequest::for_session(
            effective_model,
            summary_messages,
            session_id,
            &working_directory,
            max_output_tokens,
        )
        .with_reasoning_disabled()
        .with_system(prompts.system_prompt().to_string());

        // The summariser's output never reaches a UI: the stream is folded
        // into one response inside `compaction_attempt`, no progress callback
        // is attached (#1519). `cancel` aborts the request mid-flight if the
        // caller signals (e.g. 90% hard-truncate firing on the same session).
        // #778/#1007: the retry wrapper walks fallbacks on empty/cut answers.
        let mut summariser_models_tried: Vec<String> = Vec::new();
        let response = match Self::complete_compaction_request_with_retry(
            &provider,
            &fallbacks,
            request,
            &cancel,
            attempt_deadline,
            // #1269: the re-ask is aimed at the DOCUMENT budget, not the
            // reasoning-inclusive request allowance the first attempt carried.
            // Passing the same allowance again is what let a reasoning model
            // spend the re-ask exactly as it spent the first ask.
            document_budget,
            notifier.as_ref(),
            Some(&mut summariser_models_tried),
        )
        .await
        {
            Ok(response) => response,
            Err(e) => {
                super::compaction_event::emit_summariser_attempt_end(
                    session_id,
                    run_ctx,
                    scope,
                    attempt,
                    &model_for_log,
                    provider.name(),
                    attempt_started.elapsed().as_millis() as u64,
                    None,
                    None,
                );
                return Err(e);
            }
        };

        // #1933: a `MaxTokens` stop means the request hit its output allowance
        // and the document is CUT, whatever its token count reads. The trim
        // guard cannot see this — a capped document sits exactly at the budget,
        // which the guard's `before > budget` test never inspects — so the
        // response's own verdict is read here, at the source.
        Self::warn_if_summary_truncated(response.stop_reason.clone(), &response.usage);

        // #994: a CUT document is not a summary. The provider's own stop reason
        // says the output limit ended it, so whatever text arrived is a prefix of
        // a document that was never finished — and it FITS the summary budget by
        // construction, which is why the trimmer never saw the class. Persisting
        // it is exactly how a truncated fragment came to wear the shape of a
        // document (measured 2026-11-24: an 848-byte note from a 21,904-character
        // reasoning payload and zero text characters; 9 cut attempts in one day).
        //
        // So nothing here writes a note: no daily-log entry, no budget trim, no
        // artifact correction. The text is handed back with the verdict attached
        // and the caller persists the explicit truncated-summary marker instead.
        if Self::completion_is_cut(&response) {
            let text = Self::extract_text_from_response(&response);
            tracing::warn!(
                "compute_compaction_summary: no usable summary — the document was cut at \
                 MaxTokens ({} text chars, output {} / reasoning {} tokens); persisting the \
                 truncated-summary marker instead of a note (#994)",
                text.chars().count(),
                response.usage.output_tokens,
                response.usage.reasoning_tokens,
            );
            let doc = CompactionDocument {
                text,
                truncated: true,
                input_tokens: running_tokens,
            };
            super::compaction_event::emit_summariser_attempt_end(
                session_id,
                run_ctx,
                scope,
                attempt,
                &model_for_log,
                response.model.as_str(),
                attempt_started.elapsed().as_millis() as u64,
                Some(AgentContext::estimate_tokens_for(&doc.text, &model_for_log)),
                Some(true),
            );
            return Ok(doc);
        }

        let summary = Self::extract_text_from_response(&response);

        // #929: stamp the summary with the prompt that produced it. `prompts` is
        // the set this request was built from — the same load, not a fresh one.
        if let Err(e) = Self::save_compaction_summary_to_memory(&summary, &prompts.stamp()).await {
            tracing::warn!("Failed to save compaction summary to daily log: {}", e);
        }

        // Index the updated memory file in the background so index_search picks it up.
        let memory_path = crate::config::opencrabs_home()
            .join("memory")
            .join(format!("{}.md", chrono::Local::now().format("%Y-%m-%d")));
        tokio::spawn(async move {
            match crate::memory::get_store() {
                Ok(store) => {
                    if let Err(e) = crate::memory::index_file(store, &memory_path).await {
                        tracing::warn!("Failed to index daily note after compaction: {e}");
                    }
                }
                Err(e) => tracing::warn!("Memory store unavailable, daily note not indexed: {e}"),
            }
        });

        // #1930: the prompt ASKS for a ~3 000-token document, but asking is not
        // enforcing — measured 2026-10-04, 208 of the 210 live markers exceeded
        // the budget (mean 27.8 KB, max 69.2 KB) because a 40 000-token output
        // allowance sat against a 9 000-token input reserve. Trim structurally
        // HERE, after generation and BEFORE the #482 correction below, so the
        // correction always survives into the persisted marker.
        let summary = Self::enforce_summary_budget(summary, document_budget as usize);

        // #482: the summary is obeyed as the continuation document, so an
        // artifact it reports as complete is acted on — the incident claimed a
        // finished transcription, quoted the "exact text" of files that had
        // never been written, and ordered the woken agent to transcribe it.
        // The detectors that guard a live turn are not wired onto this path,
        // and this is the one surface whose output becomes durable context, so
        // the artifact-existence check runs against the very messages being
        // summarised.
        let summary = Self::flag_unbacked_artifacts(summary, &snapshot_messages);

        let doc = CompactionDocument {
            text: summary,
            truncated: false,
            input_tokens: running_tokens,
        };
        super::compaction_event::emit_summariser_attempt_end(
            session_id,
            run_ctx,
            scope,
            attempt,
            &model_for_log,
            response.model.as_str(),
            attempt_started.elapsed().as_millis() as u64,
            Some(AgentContext::estimate_tokens_for(&doc.text, &model_for_log)),
            Some(false),
        );
        Ok(doc)
    }

    /// Enforce the continuation document's token budget, structurally (#1930).
    ///
    /// The summariser prompt *asks* for a document of `budget_tokens`, but
    /// asking is not enforcing: on 2026-10-04 the live markers read a mean of
    /// 27 831 B against an ~11.7 KB budget (max 69 154 B; 208 of 210 over), and
    /// a 40 000-token output allowance against a 9 000-token input reserve
    /// guaranteed a model could produce one. A summary that is not trimmed
    /// becomes the woken agent's ENTIRE context and is re-loaded every turn, so
    /// its cost compounds with the session's own length.
    ///
    /// Trimming is at SECTION granularity and never inside a fence: a fenced
    /// block is dropped whole or not at all. Five blocks are never candidates,
    /// because a woken agent cannot recover them from the document alone —
    /// section 0 (the obligation), section 7 (recovery), section 8 (next step),
    /// section 9 (the continuation message the user reads first on wake, #934)
    /// and the `context-manifest` fence — and the preamble before the first
    /// heading is kept rather than guessed at. If the must-keep set alone
    /// exceeds the budget the guard WARNs and ships it: that is a prompt
    /// defect, not a trimming one, and silently cutting the obligation out
    /// would be worse than an over-budget document.
    pub(crate) fn enforce_summary_budget(summary: String, budget_tokens: usize) -> String {
        let before = crate::brain::tokenizer::count_tokens(&summary);
        if before <= budget_tokens {
            // #1933: an under-budget document can still be INCOMPLETE. When the
            // summariser is cut at source (`stop_reason = MaxTokens`) the visible
            // document is short — it FITS the budget — while missing the §10
            // fence entirely. This early return is exactly why the one failure
            // that removes the fence was the one the guard never inspected, so
            // the invariants are checked on BOTH paths.
            Self::warn_on_summary_invariants(&summary);
            return summary;
        }

        let sections = split_summary_sections(&summary);
        let manifest = extract_manifest_block(&summary);

        // Largest trimmable section first; must-keep sections are never in this
        // list, so neither pass can reach the four load-bearing blocks.
        let mut trimmable: Vec<usize> = sections
            .iter()
            .enumerate()
            .filter(|(_, s)| !s.must_keep)
            .map(|(i, _)| i)
            .collect();
        trimmable.sort_by_key(|&i| std::cmp::Reverse(sections[i].text.len()));

        let mut rendered: Vec<String> = sections.iter().map(|s| s.text.clone()).collect();
        let mut total = before;

        // Pass 1 — fenced code blocks go first, the directive's own order
        // ("name the file and line instead of pasting the block").
        for &i in &trimmable {
            while total > budget_tokens {
                let Some(next) = remove_largest_fenced_block(&rendered[i]) else {
                    break;
                };
                let next_total = total - crate::brain::tokenizer::count_tokens(&rendered[i])
                    + crate::brain::tokenizer::count_tokens(&next);
                if next_total >= total {
                    break;
                }
                rendered[i] = next;
                total = next_total;
            }
            if total <= budget_tokens {
                break;
            }
        }

        // Pass 2 — drop whole trimmable sections, largest first, leaving the
        // heading plus a one-line pointer so the document stays navigable.
        for &i in &trimmable {
            if total <= budget_tokens {
                break;
            }
            let stub = section_stub(&sections[i]);
            let next_total = total - crate::brain::tokenizer::count_tokens(&rendered[i])
                + crate::brain::tokenizer::count_tokens(&stub);
            if next_total >= total {
                continue;
            }
            rendered[i] = stub;
            total = next_total;
        }

        let mut result = rendered.concat();

        // Section 10 keeps the manifest fence in the normal shape, but a sloppy
        // model may place it anywhere; re-attach it if trimming reached it.
        if let Some(block) = manifest
            && parse_context_manifest(&result).is_none()
        {
            result.push_str("\n```context-manifest\n");
            result.push_str(&block);
            if !block.ends_with('\n') {
                result.push('\n');
            }
            result.push_str("```\n");
        }

        let after = crate::brain::tokenizer::count_tokens(&result);

        // The two invariants this guard exists to protect. WARN rather than
        // ship a document that violates them.
        Self::warn_on_summary_invariants(&result);
        if after > budget_tokens {
            tracing::warn!(
                "enforce_summary_budget: must-keep sections alone are {} tokens against a {} \
                 budget — the summariser prompt is asking for more than it can keep (#1930)",
                after,
                budget_tokens
            );
        }

        tracing::info!(
            "enforce_summary_budget: trimmed: {} -> {} tokens (budget {})",
            before,
            after,
            budget_tokens
        );
        result
    }

    /// WARN when a continuation document is missing a block a woken agent cannot
    /// recover from anywhere else (#1930, #1933).
    ///
    /// Runs on the UNDER-budget path too, not only after a trim: a document cut
    /// at source is short AND incomplete at once, and the trim-only check could
    /// never see that combination. `parse_context_manifest` is
    /// position-independent, so this is a real presence test rather than a shape
    /// guess.
    fn warn_on_summary_invariants(document: &str) {
        if parse_context_manifest(document).is_none() {
            tracing::warn!(
                "enforce_summary_budget: continuation document carries no context-manifest fence (#1933)"
            );
        }
        if !has_obligation_status(document) {
            tracing::warn!(
                "enforce_summary_budget: continuation document carries no §0 obligation-status line (#1933)"
            );
        }
    }

    /// WARN when the summariser's own stop reason says the document is
    /// incomplete (#1933).
    ///
    /// A `MaxTokens` stop means the request hit its output allowance: the
    /// document is CUT, whatever its token count reads. On 2026-10-04 the cut
    /// landed before §10, so the persisted marker carried no `context-manifest`
    /// fence — and the trim guard never saw it, because a capped document sits
    /// exactly at the budget and the guard only inspected over-budget ones.
    /// This is the visibility leg: read the response's own verdict, not the
    /// document's size.
    pub(crate) fn warn_if_summary_truncated(
        stop_reason: Option<crate::brain::provider::StopReason>,
        usage: &crate::brain::provider::TokenUsage,
    ) {
        if matches!(
            stop_reason,
            Some(crate::brain::provider::StopReason::MaxTokens)
        ) {
            tracing::warn!(
                "compute_compaction_summary: summariser stopped at MaxTokens (output {} / reasoning {}) \
                 — the continuation document is TRUNCATED and may have lost its load-bearing blocks (#1933)",
                usage.output_tokens,
                usage.reasoning_tokens,
            );
        }
    }

    /// Append a harness-written correction for artifacts the summary reports as
    /// complete but which no tool call in the summarised conversation produced
    /// (#482).
    ///
    /// Rides inside the persisted marker, like `decorate_compaction_summary`'s
    /// blocks: a correction a summary cannot be trusted to carry has to arrive
    /// WITH it, not as a later message that can scroll away. The correction
    /// quotes each claim back, the posture of `nudge::unbacked_facts_nudge` —
    /// the model cannot reword its way past a name that appears nowhere.
    fn flag_unbacked_artifacts(summary: String, messages: &[Message]) -> String {
        let claims = crate::brain::agent::service::phantom::claimed_artifacts(&summary);
        if claims.is_empty() {
            return summary;
        }
        let evidence = Self::compaction_evidence(messages);
        let unbacked: Vec<String> = claims
            .into_iter()
            .filter(|claim| {
                crate::brain::agent::service::phantom::claimed_artifact_unbacked(claim, &evidence)
            })
            .collect();
        if unbacked.is_empty() {
            return summary;
        }
        let quoted = unbacked
            .iter()
            .map(|f| format!("`{f}`"))
            .collect::<Vec<_>>()
            .join(", ");
        tracing::warn!(
            "Compaction summary reports artifacts with no producing call: {}",
            quoted
        );
        format!(
            "{summary}\n\n[System: This summary reports {quoted} as completed, but no tool call in \
             the summarised conversation produced it — no `write_file`/`edit_file` names it and no \
             tool result contains it. Treat it as NOT produced and re-derive the work from the \
             conversation above; do not transcribe or extend anything the summary describes as \
             finished. An artifact is real only when a tool call in this conversation created it.]"
        )
    }

    /// Everything the summarised conversation observed: tool results, tool
    /// inputs (what was actually run — a path in a `write_file` argument is as
    /// real as one in its result) and the user's own text.
    ///
    /// The summariser's own output is deliberately absent: the summary is the
    /// claim under test, and letting it vouch for itself is the defect.
    fn compaction_evidence(messages: &[Message]) -> String {
        let mut evidence = String::new();
        for msg in messages {
            for block in &msg.content {
                match block {
                    ContentBlock::ToolResult { content, .. } => {
                        evidence.push_str(content);
                        evidence.push('\n');
                    }
                    ContentBlock::ToolUse { input, .. } => {
                        evidence.push_str(&input.to_string());
                        evidence.push('\n');
                    }
                    ContentBlock::Text { text }
                        if msg.role == crate::brain::provider::Role::User =>
                    {
                        evidence.push_str(text);
                        evidence.push('\n');
                    }
                    _ => {}
                }
            }
        }
        evidence
    }

    /// Apply a previously-computed compaction summary to a live `AgentContext`.
    ///
    /// Builds the recovered-brain preamble plus a snapshot of the most recent
    /// messages, then calls `AgentContext::compact_with_summary` to do the
    /// in-place swap (replace older messages with the summary, keep the recent
    /// tail within 55% of the window).
    /// Apply a summary that was computed in the background, keeping whatever
    /// the turn appended while the summariser was still thinking.
    ///
    /// `apply_compaction_summary` clears the whole message vector, which is
    /// right when the summariser blocked the turn: nothing could arrive in the
    /// meantime. A background summariser leaves a gap, and everything in that
    /// gap (the tool calls and results of the turn still running) is work the
    /// summary never saw and cannot describe. Clearing it would silently
    /// delete the most recent thing the agent did.
    pub(crate) fn apply_compaction_summary_after(
        context: &mut AgentContext,
        scope: CompactionScope,
        summary: &str,
        snapshot_len: usize,
    ) -> String {
        Self::apply_after(context, scope, summary, snapshot_len, false)
    }

    /// #994: the same apply, welding the truncated-summary notice instead of a
    /// document. The tail-preservation rules are identical — the messages that
    /// arrived while the summariser ran are still work it never saw — so this
    /// shares [`Self::apply_after`] rather than copying them.
    pub(crate) fn apply_truncated_summary_notice_after(
        context: &mut AgentContext,
        scope: CompactionScope,
        snapshot_len: usize,
    ) -> String {
        Self::apply_after(context, scope, "", snapshot_len, true)
    }

    fn apply_after(
        context: &mut AgentContext,
        scope: CompactionScope,
        summary: &str,
        snapshot_len: usize,
        truncated: bool,
    ) -> String {
        // The index addresses the message vector this turn is appending to.
        //
        // A vector shorter than the snapshot is NOT proof that the pending
        // entry outlived its turn (#1313). `snapshot_len` counts the LIVE
        // vector at spawn; the apply runs against the turn's window, rebuilt
        // from the database at the start of every turn by `from_db_messages`,
        // which drops rows carrying neither content nor thinking, with
        // `clean_rows_for_llm` applied on the reload path. A live 132-message
        // vector and a rehydrated 132- or 15-message window are the SAME
        // conversation read at two fidelities, so the two lengths can never be
        // expected to agree — measured 2026-12-29 in this profile's log, the
        // guard fired eight times with windows of 41, 56, 105 and 132 rows
        // against snapshots of 118, 67, 115 and 142.
        //
        // The old reading of that mismatch — "there is no delta to keep, only a
        // summary to apply" — threw away whatever the window held and left the
        // summary alone. When the window held the user message this turn had
        // just loaded, the model answered a summary it had never been asked to
        // continue from: the live incident in #1313, where the operator's
        // message never reached the provider.
        //
        // The summary does describe the window's older content — it was
        // computed from a vector that contained it — so re-appending the whole
        // window would duplicate what the document already says. What must
        // survive are the rows a compaction is never allowed to lose: user text
        // and error results (`delta_message_must_keep_verbatim`). Those are
        // lifted out before the swap and re-appended through the same budgeted
        // path the arrival delta uses, so a window full of oversized tool
        // output cannot crowd them out.
        if snapshot_len > context.messages.len() {
            let window_len = context.messages.len();
            // Which rows is this apply about to destroy? That — and only that —
            // is the region whose protected rows must be carried. For a full
            // window the summary describes the whole vector; for a delta or a
            // consolidation the frozen segments stay in force, so the region is
            // everything after the last marker. Emptying the whole vector for
            // those two scopes would destroy the segments the summary extends
            // and make `compact_with_delta_summary_banner` fall through to its
            // no-prior-marker arm — losing exactly what the delta pass exists
            // to keep. Both scopes are the shapes this guard actually sees in
            // the field: on 2026-12-29 the four logged hits were three
            // `DeltaSinceMarker` and two `SegmentConsolidation`.
            let region_start = match scope {
                CompactionScope::FullWindow => 0,
                CompactionScope::DeltaSinceMarker => {
                    context.last_marker_index().map_or(0, |i| i + 1)
                }
                CompactionScope::SegmentConsolidation => {
                    context.last_marker_index().map_or(0, |i| i + 1)
                }
            };
            let destroying: Vec<Message> = context.messages.split_off(region_start);
            // A row that must survive may not be carried alone. A tool result
            // whose call is gone is rejected by every provider, so
            // `fit_compaction_arrival_delta` normally drains leading orphans
            // before it touches the budget. Measured on gate 52512450631 and
            // again on 52521932285: an error result is protected only because
            // it is an error, while the assistant row carrying its `ToolUse`
            // is an ordinary row the filter drops — so the carried set reached
            // the drain as a result with no call and was drained. Two things
            // keep the pair: this filter selects the error result on its own
            // `is_error` flag, and the answering call alongside it, and the
            // handed-over set is fitted with `keep_leading_orphans: true`.
            let mut error_ids: std::collections::HashSet<String> = std::collections::HashSet::new();
            for msg in &destroying {
                for block in &msg.content {
                    if let ContentBlock::ToolResult {
                        tool_use_id,
                        is_error: Some(true),
                        ..
                    } = block
                    {
                        error_ids.insert(tool_use_id.clone());
                    }
                }
            }
            let protected: Vec<Message> = destroying
                .into_iter()
                .filter(|m| {
                    delta_message_must_keep_verbatim(m)
                        || m.content.iter().any(|b| {
                            matches!(
                                b,
                                ContentBlock::ToolResult {
                                    is_error: Some(true),
                                    ..
                                }
                            )
                        })
                        || m.content.iter().any(|b| match b {
                            ContentBlock::ToolUse { id, .. } => error_ids.contains(id),
                            _ => false,
                        })
                })
                .collect();
            let protected_count = protected.len();

            let applied_marker = if truncated {
                Self::apply_truncated_summary_notice(context, scope)
            } else {
                Self::apply_scoped_compaction_summary(context, scope, summary)
            };

            let tail_budget = context.verbatim_tail_tokens();
            let carried = fit_compaction_arrival_delta(context, protected, tail_budget, true);
            let kept = carried.len();
            let shed = protected_count.saturating_sub(kept);
            for msg in carried {
                context.add_message(msg);
            }
            // #1313 point 4: this was a WARN that read as benign. It is the
            // normal shape of a mid-turn spawn, and the two counts are what
            // tells a reader whether the window was actually preserved.
            tracing::info!(
                snapshot_len,
                window_len,
                region_start,
                carried = kept,
                shed,
                "Compaction: snapshot exceeded the rehydrated window — summary applied, \
                 protected rows carried"
            );
            return applied_marker;
        }

        let mut delta = context.messages.split_off(snapshot_len);
        // The summary replaces everything the snapshot covered, so it is
        // computed against exactly what it summarises — scoped (#1649): a
        // delta segment replaces only what followed the last marker, a
        // consolidation replaces the segment run, full window clears all.
        let applied_marker = if truncated {
            Self::apply_truncated_summary_notice(context, scope)
        } else {
            Self::apply_scoped_compaction_summary(context, scope, summary)
        };

        // #943: the carried tail is bounded, oldest dropped first. It used to
        // be unbounded — its size was whatever arrived while the summariser
        // ran, so a busy lane (cron fires, sub-agent wakes) could re-inflate
        // the window the summary had just cleared, with no token accounting
        // anywhere in this function.
        let tail_budget = context.verbatim_tail_tokens();
        delta = fit_compaction_arrival_delta(context, delta, tail_budget, false);

        let kept = delta.len();
        for msg in delta {
            context.add_message(msg);
        }
        tracing::info!("Compaction: kept {kept} messages appended during the summariser call");
        applied_marker
    }

    /// Returns the marker text the apply welded into the context (#1928).
    pub(super) fn apply_compaction_summary(context: &mut AgentContext, summary: &str) -> String {
        // The synchronous path (`/compact`, the two emergency recoveries):
        // full-window by definition — the summary was computed against the
        // whole window, so the apply clears everything and prepends one
        // marker. The background path goes through
        // `apply_compaction_summary_after` with the scope it spawned with.
        Self::apply_scoped_compaction_summary(context, CompactionScope::FullWindow, summary)
    }

    /// Scope-aware apply (#1649). Welds the recovered brain context onto the
    /// summary, then: full window clears all and prepends one marker
    /// (classic behaviour); delta appends a frozen segment after the existing
    /// markers; consolidation replaces the segment run with one superseding
    /// marker.
    pub(crate) fn apply_scoped_compaction_summary(
        context: &mut AgentContext,
        scope: CompactionScope,
        summary: &str,
    ) -> String {
        // No verbatim recent-pairs snapshot is welded onto the marker: the
        // summary prompt's "IMMEDIATE TASK" section already quotes the last
        // exchange from the history, so a second copy duplicated it inside
        // the marker and re-billed it on every subsequent compaction (#1649).
        // The raw tail a background compaction keeps
        // (`apply_compaction_summary_after`) covers continuation mechanically.
        // No brain files are welded on either: SOUL.md, USER.md and AGENTS.md
        // are injected into the system prompt on EVERY turn
        // (`prompt_builder::CORE_BRAIN_FILES` / `ALWAYS_LOADED_FILES`), and
        // `system_brain` survives compaction untouched. Welding them here
        // duplicated ~16k tokens onto the in-memory marker while the marker
        // persisted to the DB carried none, so the confirmation reported a
        // size the next request never had, and the background path re-sent
        // the duplicate on every turn until the next reload (#1676).
        // #1295: the prompt ASKS for a coherent obligation and section 8 does
        // not always obey — a prompt is a hint, this is the guarantee. The
        // contradiction it produces most often is the self-cancelling stamp
        // `next: none — deliver the final report`: the stamp says nothing is
        // owed and the same line orders a send. A resumed lane reads the order
        // (it is the imperative) and re-emits a report the user already has.
        // Measured 2026-12-28 over both profiles: 36 DONE summaries carried an
        // empty `next:` that still named an outbound act. Repair, never erase:
        // the delivery half is kept, the "nothing owed" claim is dropped, so
        // the document stops asserting two opposite things about one act.
        let marker_body = reconcile_done_next_stamp(summary);

        let applied_marker = match scope {
            CompactionScope::FullWindow => {
                // After compaction, the summary IS the conversation — it's
                // prepended as a single user message and the agent picks up
                // from there. The pre-compaction tail is NOT preserved at
                // full width: the summary already embeds the recent-snapshot
                // prose, so keeping the whole raw tail on top would duplicate
                // ~half the window and defeat the purpose of compacting.
                //
                // It is preserved at TAIL width (#943). This arm used to pass
                // `0`, which keeps literally nothing (`available` saturates to
                // zero, the reverse walk breaks on its first message, and the
                // `max(2)` floor is gated on a non-zero budget). So the exact
                // words the user is continuing from survived only as the
                // summariser's prose quotation — and `enforce_summary_budget`
                // then trims that quotation to the document budget.
                let tail = context.verbatim_tail_tokens();
                context.compact_with_verbatim_tail(marker_body, tail)
            }
            CompactionScope::DeltaSinceMarker => {
                // The prior frozen segments stay in force verbatim; only the
                // messages the delta summary described are replaced by this
                // new segment marker.
                context.compact_with_delta_summary(marker_body)
            }
            CompactionScope::SegmentConsolidation => {
                // The segments merge into ONE superseding marker; the tail
                // after the segment run is untouched.
                context.consolidate_segments(marker_body)
            }
        };

        // #1022: only the NEWEST marker may carry an obligation. The apply
        // above left every earlier frozen segment in place, and each one still
        // says `Obligation status: OPEN` beside a directive the SYSTEM
        // continuation treats as mandatory. Retire those now, in the same step
        // that rewrote the window: doing it later would bust the prompt-cache
        // prefix outside a compaction.
        let retired = retire_superseded_marker_obligations(context);
        if retired > 0 {
            tracing::info!(
                "Compaction ({scope:?}): retired the obligation in {retired} superseded \
                 marker(s) — only the newest may be OPEN"
            );
        }

        // #1065: the session id rides the line. Without it a per-session poll
        // cannot be answered from this emitter at all — "no compaction ran for
        // me" and "one ran, but the line is unattributable" are the same
        // absence in a shared log, and that is the question the owner's
        // "I get no compaction notices" report has to be settled with.
        tracing::info!(
            session_id = %context.session_id,
            scope = ?scope,
            usage_pct = context.context_usage_pct(),
            tokens = context.token_count,
            "Context compacted"
        );
        applied_marker
    }

    /// Save a compaction summary to a daily memory log at `~/.opencrabs/memory/YYYY-MM-DD.md`.
    ///
    /// Multiple compactions per day append to the same file. The brain workspace's
    /// `MEMORY.md` is left untouched — it stays as user-curated durable memory.
    ///
    /// `prompt_stamp` (`source:sha256-prefix`, from
    /// [`CompactionPrompts::stamp`]) rides in the header, so a summary on disk
    /// can be matched to the prompt text that produced it. #929 exists because
    /// nobody could answer "which prompt wrote this summary?"; the stamp is the
    /// cheap half of that answer. It is passed in rather than re-loaded here on
    /// purpose — a second `load()` could read a different file than the one that
    /// built the request, which is the misattribution the stamp prevents.
    pub(super) async fn save_compaction_summary_to_memory(
        summary: &str,
        prompt_stamp: &str,
    ) -> std::result::Result<(), String> {
        let memory_dir = crate::config::opencrabs_home().join("memory");

        std::fs::create_dir_all(&memory_dir)
            .map_err(|e| format!("Failed to create memory directory: {}", e))?;

        let date = chrono::Local::now().format("%Y-%m-%d");
        let memory_path = memory_dir.join(format!("{}.md", date));

        // Read existing content (if any — multiple compactions per day stack)
        let existing = std::fs::read_to_string(&memory_path).unwrap_or_default();

        let timestamp = chrono::Local::now().format("%Y-%m-%d %H:%M:%S");
        let new_content = format!(
            "{}\n\n---\n\n## Auto-Compaction Summary ({}) [prompt {}]\n\n{}\n",
            existing.trim(),
            timestamp,
            prompt_stamp,
            summary
        );

        std::fs::write(&memory_path, new_content.trim_start())
            .map_err(|e| format!("Failed to write daily memory log: {}", e))?;

        tracing::info!("Saved compaction summary to {}", memory_path.display());
        Ok(())
    }
}

/// What one compaction's summariser call produced, and whether it is
/// usable (#994).
pub(crate) struct CompactionDocument {
    /// The continuation document the summariser wrote. Empty when the
    /// document was cut before any text arrived.
    pub(crate) text: String,
    /// The final attempt ended on `StopReason::MaxTokens`: the document is
    /// CUT at source. It is not persisted as a note and never becomes the
    /// window's marker body — the caller replaces it with the
    /// truncated-summary notice.
    pub(crate) truncated: bool,
    /// The tokens the summariser was actually handed (#1261): the sum over
    /// the messages that survived the input trim in
    /// `compute_compaction_summary` (`running_tokens`), measured at the
    /// summariser's model. NOT the size of the window the pass was invoked
    /// against — the card's `scope` row prints this as `in`, so substituting
    /// the window there overstated the payoff by the ratio of the two.
    pub(crate) input_tokens: usize,
}

/// What `compact_context` did to the window (#994).
pub(crate) struct AppliedCompaction {
    /// The continuation document, trimmed and decorated — the text a caller
    /// persists as the note. Empty when the summariser's document was cut
    /// at source: nothing usable exists to persist.
    pub(crate) summary: String,
    /// The exact marker text welded into the context (#1928). A caller that
    /// persists a marker row MUST write THIS string rather than rebuild a
    /// banner of its own.
    pub(crate) applied_marker: String,
    /// The document was cut at source (#994): `applied_marker` is the
    /// truncated-summary notice, not a summary.
    pub(crate) truncated: bool,
    /// Tokens actually sent to the summariser for this pass (#1261), carried
    /// from `CompactionDocument::input_tokens`. The sync `full` path used to
    /// report the whole pre-window size here; it summarises only the head
    /// chunk, so the two differ by the kept tail.
    pub(crate) input_tokens: usize,
}

impl AppliedCompaction {
    /// The outcome the caller persists and renders (#994).
    ///
    /// The variant is what carries the honesty downstream: `Summarised`
    /// for a document, `TruncatedSummary` for the notice — the card renders
    /// "no summary (truncated)" off the same value.
    pub(crate) fn outcome(&self) -> super::compaction::CompactionOutcome {
        if self.truncated {
            super::compaction::CompactionOutcome::TruncatedSummary(self.applied_marker.clone())
        } else {
            super::compaction::CompactionOutcome::Summarised(self.applied_marker.clone())
        }
    }
}

/// The replayed INVARIANT half of a delegated child's spawn brief (#1182).
///
/// Returns `None` when no brief is on disk — which is the normal case for every
/// session that is not a delegated child, and is what keeps a non-delegated
/// compaction output byte-identical to before this change.
pub(crate) async fn delegated_brief_block(plan_sid: Uuid) -> Option<String> {
    let brief = crate::utils::plan_files::read_plan_brief(plan_sid).await?;
    Some(format!(
        "## Delegated plan brief (harness, verbatim)\n{brief}"
    ))
}

/// Harness-written plan-state block appended to every compaction summary
/// while session plan artifacts exist: state (Editing / Active), the
/// absolute `.md` path when present, and one line on what to do next.
/// `None` when the session is NoPlan (no plan chatter in the summary).
pub(crate) async fn plan_state_block(
    session_id: Uuid,
    plan_session: Option<Uuid>,
) -> Option<String> {
    use crate::utils::plan_files::{self, PlanModeState};
    // #1182: a delegated child resolves the OWNER's plan here. This is the leg
    // that survives compaction — the spawn brief is a one-shot injection into
    // message history, so the first compaction eats it, while this block is
    // re-derived from the plan file on every compaction.
    let sid = plan_session.unwrap_or(session_id);
    let md = plan_files::plan_md_path(sid).await;
    match plan_files::plan_mode_state(sid).await {
        PlanModeState::NoPlan => None,
        PlanModeState::PreInitEditing => Some(format_editing_reminder(None)),
        PlanModeState::PostInitEditing => {
            // A checklist plan has no design .md to refine (#1145).
            if md.exists() {
                Some(format_editing_reminder(Some(md)))
            } else {
                Some(format_checklist_editing_reminder().to_string())
            }
        }
        PlanModeState::Active => {
            let plan = plan_files::load_plan(sid).await?;
            let done = plan
                .tasks
                .iter()
                .filter(|t| {
                    matches!(
                        t.status,
                        crate::tui::plan::TaskStatus::Completed
                            | crate::tui::plan::TaskStatus::Skipped
                    )
                })
                .count();
            let total = plan.tasks.len();
            let title = plan.title.clone();
            let md_line = if md.exists() {
                format!("\nPlan document (frozen): {}", md.display())
            } else {
                String::new()
            };
            // #1182: the checklist itself, bounded. Task rows run 1.2–7.6 KB
            // for 4–14 tasks on the live plans measured for this change, so
            // they inline comfortably; the design PROSE stays a path only,
            // because that is where the size actually is.
            let rows: String = plan
                .tasks
                .iter()
                .map(|t| {
                    format!(
                        "\n  {} Task #{}: {}",
                        crate::tui::plan::status_mark(&t.status),
                        t.order,
                        t.title
                    )
                })
                .collect();
            // #1182: the compaction block gets the same reader distinction as
            // the turn reminder. A delegated child that compacted mid-work must
            // be told the checklist is ITS pen; the owner must be told who holds
            // it. Rendering the owner's sentence to the child would tell the
            // worker to stop driving the plan it was spawned to drive.
            //
            // The comparison is against the READER (`session_id`), never
            // `plan_session`: a delegate resolves the OWNER's plan, so
            // `plan_session` is the parent's id and matching on it would hand
            // the child exactly the sentence meant for its parent.
            let delegate_line = match plan.delegated_to.as_ref() {
                Some(d) if d.session_id == session_id => format!(
                    "\nDelegation: YOU own this checklist (since {}). `start` and `complete` \
                     it; `init`/`add_tasks`/`approve`/`discard` stay with the owning session.",
                    d.since.to_rfc3339()
                ),
                Some(d) => format!(
                    "\nDelegation: sub-agent {} owns this checklist since {}; your own \
                     `start`/`complete` are refused until it finishes or is reclaimed.",
                    d.session_id,
                    d.since.to_rfc3339()
                ),
                None => String::new(),
            };
            Some(format!(
                "## PLAN STATE (harness)\n\
                 State: Active checklist \"{title}\" ({done}/{total} done).{md_line}\n\
                 Checklist:{rows}\n\
                 Next: call plan start (no args) to resurface the in-progress task, \
                 then continue executing the checklist.{delegate_line}"
            ))
        }
    }
}

/// The Editing reminder for a CHECKLIST plan: the checklist is the
/// deliverable and there is no design document to refine (#1145 — checklist
/// init no longer writes the scaffold `.md`). Pure, like
/// [`format_editing_reminder`].
pub(crate) fn format_checklist_editing_reminder() -> &'static str {
    "[PLAN MODE — injected by the harness, not from the user]\n\
     \n\
     **State:** Checklist plan in Editing (no design document)\n\
     \n\
     **Now:**\n\
     1. The task list is already visible to the user in the plan card.\n\
     2. Do NOT restate the tasks in chat.\n\
     \n\
     **Next:** Wait for the user to approve (Approve button or `/execute`).\n\
     \n\
     **Constraints:**\n\
     - No `plan start`/`complete`\n\
     - No project file edits"
}

/// Build the pinned Editing reminder: the session is in Plan mode, so the
/// turn refines the SESSION PLAN instead of executing. `md_path` is the
/// design document once `plan init` created it (post-init); `None` means
/// pre-init (no document yet). Pure (no IO) so it's unit-testable.
pub(crate) fn format_editing_reminder(md_path: Option<std::path::PathBuf>) -> String {
    match md_path {
        Some(md) => format!(
            "[PLAN MODE — Design Editing, injected by the harness]\n\
             Edit the design in `{}`. Re-read it before changing it. Keep `## Context` \
             (Problem, Target state, Intent) and numbered `## Implementation steps` \
             complete; name what could break and how each step is verified. \
             Do not run shell commands, edit project files, start/complete checklist \
             tasks, or paste the plan in chat. When ready, stop and wait for approval.",
            md.display()
        ),
        None => "[PLAN MODE — Pre-init, injected by the harness]\n\
                 Explore with read-only tools, including read-only shell commands. \
                 Then call `plan init mode='design' title='<3-8 words>'` \
                 to create the design .md. Do not edit project files or paste a plan in chat."
            .to_string(),
    }
}

/// The pinned plan reminder as rendered FOR a particular reader (#1182).
///
/// `None` unless the checklist is live (Active) with unresolved tasks —
/// Editing (pre-init flag or design prose) gets no execution nagging. Pure (no
/// IO) so it's unit-testable; `active_plan_reminder` does the file load.
///
/// The reader is a REQUIRED argument, not an optional convenience: the
/// delegation line has two readings of the same fact, and rendering the
/// owner's version to the delegate would be actively wrong — a child told "a
/// sub-agent owns this checklist, your transitions will be refused" would stop
/// driving the very plan it was spawned to drive. So `reader_session` decides —
/// `Some(id)` equal to the recorded delegate gets "this is yours", everyone else
/// gets the lockout notice, and `None` (a pure/unit caller) gets the owner's.
pub(crate) fn format_plan_reminder_for(
    plan: &crate::tui::plan::PlanDocument,
    reader_session: Option<Uuid>,
) -> Option<String> {
    use crate::tui::plan::{PlanStatus, TaskStatus};

    if plan.status != PlanStatus::Active || plan.pre_init_editing {
        return None;
    }
    let total = plan.tasks.len();
    let done = plan
        .tasks
        .iter()
        .filter(|t| matches!(t.status, TaskStatus::Completed))
        .count();
    // Skipped tasks are intentionally resolved; once every task is done or
    // skipped there's nothing left to nag about — and nothing left to report
    // as open work. `unresolved_tasks` is the single definition of that
    // predicate; the goal evidence pack reads it too (#299).
    if unresolved_tasks(plan).is_empty() {
        return None;
    }

    let mut out = format!(
        "[ACTIVE PLAN REMINDER — injected by the harness, not from the user]\n\
         📋 Plan: \"{}\" ({done}/{total} done). Keep executing it; do not abandon it. \
         Use the plan tool's `complete` as you finish each task — it names the next eligible \
         one — then `start` that task; `start` also (re)surfaces its full details.\n\
         Do NOT repeat the plan title or this reminder text in your response — the \
         plan is already displayed to the user by the surface they are reading.\n",
        plan.title
    );
    // #1182: while a delegated child holds the checklist, the owner cannot
    // transition it — and a lockout the owner cannot explain reads as a broken
    // tool. Naming the holder (and the reclaim window) turns a refusal the
    // model would otherwise retry into a fact it can work with.
    //
    // The DELEGATE reads the opposite sentence. It is the one holding the pen,
    // so telling it "your transitions will be refused" would stop the work this
    // whole feature exists to enable.
    if let Some(delegate) = &plan.delegated_to {
        if reader_session == Some(delegate.session_id) {
            out.push_str(&format!(
                "✅ YOU OWN this checklist (delegated since {}). Drive it: `start` the task \
                 you are on, `complete` it with your verdict, then `start` the next eligible \
                 one. `init`, `add_tasks`, `approve` and `discard` stay with the owning \
                 session.\n",
                delegate.since.to_rfc3339()
            ));
        } else {
            out.push_str(&format!(
                "⚠️ DELEGATED: sub-agent {} owns this checklist since {} and is driving it. \
                 Your own `start`/`complete` will be refused until it finishes or its \
                 heartbeat goes quiet long enough for you to reclaim it; `show_plan` always \
                 shows current progress.\n",
                delegate.session_id,
                delegate.since.to_rfc3339()
            ));
        }
    }
    let mut tasks: Vec<&crate::tui::plan::PlanTask> = plan.tasks.iter().collect();
    tasks.sort_by_key(|t| t.order);
    // Resolve the set of completed/skipped task ids once, so we can name a
    // blocked task's specific unmet dependencies.
    let resolved_ids: std::collections::HashSet<uuid::Uuid> = plan
        .tasks
        .iter()
        .filter(|t| matches!(t.status, TaskStatus::Completed | TaskStatus::Skipped))
        .map(|t| t.id)
        .collect();
    for t in &tasks {
        // [Type, N★] suffix gives the model the task shape at a glance.
        let meta = format!("[{}, {}★]", t.task_type, t.complexity.clamp(1, 5));
        match &t.status {
            TaskStatus::InProgress => {
                out.push_str(&format!("→ Task {}: {} {meta}\n", t.order, t.title));
                if !t.description.is_empty() {
                    let desc: String = t.description.chars().take(160).collect();
                    out.push_str(&format!("  {desc}\n"));
                }
                if !t.acceptance_criteria.is_empty() {
                    let crit = t.acceptance_criteria.join(" • ");
                    out.push_str(&format!("  Criteria: • {crit}\n"));
                }
            }
            TaskStatus::Pending => {
                // Pending but with unmet deps → call it out as blocked, naming them.
                let unmet: Vec<usize> = t
                    .dependencies
                    .iter()
                    .filter_map(|d| d.as_uuid())
                    .filter(|id| !resolved_ids.contains(id))
                    .filter_map(|id| plan.tasks.iter().find(|x| x.id == id).map(|x| x.order))
                    .collect();
                if unmet.is_empty() {
                    out.push_str(&format!("☐ Task {}: {} {meta}\n", t.order, t.title));
                } else {
                    let blockers = unmet
                        .iter()
                        .map(|o| o.to_string())
                        .collect::<Vec<_>>()
                        .join(", ");
                    out.push_str(&format!(
                        "⊘ Task {}: {} {meta} (blocked: {blockers})\n",
                        t.order, t.title
                    ));
                }
            }
            TaskStatus::Failed => out.push_str(&format!(
                "✗ Task {}: {} {meta} (failed — retry/fix)\n",
                t.order, t.title
            )),
            TaskStatus::Blocked(reason) => out.push_str(&format!(
                "⊘ Task {}: {} {meta} (blocked: {reason})\n",
                t.order, t.title
            )),
            TaskStatus::Completed | TaskStatus::Skipped => {}
        }
    }
    Some(out)
}

/// #834: the hold prompt injected when an Active checklist is still open at the
/// end of a text-only iteration.
///
/// Pure, like `format_plan_reminder_for` above: the wording stays unit-testable
/// without a provider. Whether it is injected at all is the loop's decision
/// (`tool_loop::plan_hold_allowed`) because that needs turn-local state.
///
/// The last sentence is load-bearing: the honest exit has to be cheaper than a
/// fabricated continuation, or the hold becomes a re-reporting loop.
pub(crate) fn format_plan_hold(unresolved: &[String]) -> Option<String> {
    if unresolved.is_empty() {
        return None;
    }
    let n = unresolved.len();
    let noun = if n == 1 { "task" } else { "tasks" };
    let mut out = format!(
        "[PLAN HOLD — injected by the harness, not from the user]\n\
         The checklist is still Active with {n} {noun} open:\n"
    );
    for task in unresolved {
        out.push_str(&format!("  {task}\n"));
    }
    out.push_str(
        "Advance the next eligible task NOW: `start` it, do its work, then `complete` it. \
         Do not summarise the plan, restate progress, or ask what to do next — the checklist \
         is already on the user's screen. If you genuinely cannot proceed, say what blocks \
         you and stop.\n",
    );
    Some(out)
}

/// The plan's unresolved tasks, as `"<order>. <title>"`, in plan order.
///
/// A task is unresolved unless it is `Completed` or `Skipped`: `Pending`,
/// `InProgress`, `Failed` and `Blocked` are all still outstanding work. This is
/// the ONE definition of that predicate — the plan reminder uses it to decide
/// whether to nag at all, and the goal evidence pack (#299) uses it to tell the
/// judge what is still open, so the two can never disagree about whether a plan
/// is finished.
pub(crate) fn unresolved_tasks(plan: &crate::tui::plan::PlanDocument) -> Vec<String> {
    use crate::tui::plan::TaskStatus;

    let mut tasks: Vec<&crate::tui::plan::PlanTask> = plan
        .tasks
        .iter()
        .filter(|t| !matches!(t.status, TaskStatus::Completed | TaskStatus::Skipped))
        .collect();
    tasks.sort_by_key(|t| t.order);
    tasks
        .into_iter()
        .map(|t| format!("{}. {} ({})", t.order, t.title, t.status))
        .collect()
}
