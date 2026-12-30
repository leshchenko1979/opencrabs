//! Clean persisted rows before they become LLM context.
//!
//! Rows carry more than the conversation: `<!-- tools-v2: ... -->` ledgers
//! for TUI replay and cancel-persist, `<!-- reasoning -->` blocks holding
//! the model's deliberation, phantom-blocked sections, and the compaction
//! banner on any row that is not itself a compaction marker. Feeding those
//! back teaches a model to echo the ledger format verbatim and lets it read
//! its own discarded narration as history.
//!
//! This ran for API providers only, on the belief that a CLI subprocess
//! never saw the content. It did: the CLI prompt builder flattens every
//! text block verbatim into stdin, so a session that had run on API
//! providers handed the CLI its whole replay ledger and every other model's
//! reasoning as conversation, about five times the real text (#1522).
//! Cleaning touches the in-memory copy only. Rows are appended to, never
//! rewritten from this copy, so TUI replay keeps its ledgers.
//!
//! The plain-text tool-call index that stands in for a stripped ledger is
//! emitted as a SEPARATE synthetic user-role row, never appended to the
//! assistant row that carried the ledger (#1304). In the assistant's own
//! content the model read the index as its own prior voice and continued the
//! format, shipping `- bash: … → ok|failed` lines to the user as the tail of
//! its answer (session row 73428, 37,815 chars, cut mid-command by the
//! repetition detector). A user-role note is context, not the assistant's
//! words, so there is nothing to continue; the note also carries
//! [`TOOL_INDEX_SENTINEL`] so no persistence path writes it back.

use crate::brain::agent::compaction_boundary::classify_row;
use crate::brain::agent::service::AgentService;
use crate::db::models::Message as DbMessage;

/// How many ledger entries the reload stub lists before it summarises the
/// rest. The stub exists so a reloaded row still says which calls it made
/// after the ledger that carried their output was stripped (#1300); past a
/// handful of lines that index stops being worth its tokens.
const TOOL_STUB_MAX_ENTRIES: usize = 8;

/// How much of an entry's output `o` the stub renders, in chars.
///
/// #1310: the index used to drop `o` entirely, which left 89% of calls with
/// nothing recoverable — only 11% carried a spill path `p`, so nine calls in
/// ten vanished with their output and the next turn re-fetched to learn what a
/// previous one had already found. The body is truncated rather than omitted:
/// enough of it to recognise the answer (a path, a count, the first line of a
/// file) and stop, without paying for the whole payload.
const TOOL_STUB_OUTPUT_CHARS: usize = 160;

/// How much of an entry's description `d` the stub renders, in chars.
///
/// The description is the whole command line the tool was called with, and it
/// measured 60%+ of the stub (mean 240 chars per entry over the 31 rows in a
/// live window). Paying for a truncated body without bounding the header would
/// have taken the note from +16% of the request to roughly +35%; at this cap
/// the two changes are near cost-neutral against the pre-#1310 note, and the
/// chars that survive are the ones a later turn can act on.
const TOOL_STUB_DESC_CHARS: usize = 100;

/// Leading marker of the synthetic user-role row that carries a stripped
/// row's tool-call index (#1304).
///
/// The index is context, not anybody's words: it rides a `user` row opened
/// with this sentinel so (a) the model cannot read it as its own prior voice
/// and continue the `- … → ok` format, and (b) every persistence path can
/// recognise it and refuse to write a synthetic note back to the database
/// ([`is_tool_index_note`]). Outbound sanitising also removes the marker line
/// itself if it ever leaks into delivered text.
pub(crate) const TOOL_INDEX_SENTINEL: &str =
    "<!-- tool-index: synthetic context note, not the user -->\n";

/// True for the synthetic tool-index note row [#1304].
///
/// The persisted rows never carry this marker — it is minted by
/// [`clean_rows_for_llm`] on the in-memory copy — so a row that starts with it
/// is a note that must never be persisted back (e.g. by
/// `repersist_context_tail_after_marker` on a no-summary truncation).
pub(crate) fn is_tool_index_note(content: &str) -> bool {
    content.starts_with(TOOL_INDEX_SENTINEL)
}

/// Prefix of a stub entry line, so the caller can count them back out for
/// the observation log without re-parsing the stub.
const STUB_ENTRY_PREFIX: &str = "- ";

/// A plain-text index of the tool calls a row's `<!-- tools-v2: … -->`
/// ledgers recorded, or `None` when the row carries no v2 ledger entry.
///
/// `strip_llm_artifacts` deletes the ledger whole (#1522), which took the
/// only in-context record of *what the row did* with it. This renders the
/// call list — description, success — plus a TRUNCATED `o`, never the full
/// payload (#1310): the point of the index is that a later turn can
/// recognise what a call returned without re-running it, which the call name
/// alone never told it. Always plain text, never ledger syntax: the
/// echo-prevention behind `0c0bf4126` needs the artifact itself to stay gone.
///
/// The ledger's spill path `p` is deliberately NOT rendered (#1320): over the
/// truncated window 6 984 paths were shown and 33 were ever read again later
/// in the same session — 0.47%. The key still rides the persisted ledger, so
/// the path is recoverable; what goes is its presence in the model's context.
/// Nothing consumes the path locally, so its cost was pure.
fn tool_stub_for(content: &str) -> Option<String> {
    let mut lines: Vec<String> = Vec::new();
    let mut total = 0usize;
    let mut rest = content;
    while let Some(ledger) = crate::tui::app::ledger_scan::next_ledger(rest) {
        if ledger.is_v2
            && let Ok(entries) = serde_json::from_str::<Vec<serde_json::Value>>(ledger.body)
        {
            for entry in entries {
                total += 1;
                if lines.len() >= TOOL_STUB_MAX_ENTRIES {
                    continue;
                }
                let d = entry["d"].as_str().unwrap_or("?");
                let status = if entry["s"].as_bool().unwrap_or(true) {
                    "ok"
                } else {
                    "failed"
                };
                let call =
                    truncate_oneline(d, TOOL_STUB_DESC_CHARS).unwrap_or_else(|| "?".to_string());
                // #1320: no spill path on the entry line — `p` is shown to the
                // model and read by nothing (0.47% reuse measured).
                let mut line = format!("{STUB_ENTRY_PREFIX}{call} → {status}");
                // #1310: what the call RETURNED, truncated, on the entry's own
                // line — a separate line at column zero would read as tool text
                // to the outbound guard behind `strip_trailing_tool_index`,
                // which walks the run of `- ` lines above its footer.
                if let Some(preview) =
                    truncate_oneline(entry["o"].as_str().unwrap_or(""), TOOL_STUB_OUTPUT_CHARS)
                {
                    line.push_str(" :: ");
                    line.push_str(&preview);
                }
                lines.push(line);
            }
        }
        rest = &rest[ledger.end..];
    }
    if lines.is_empty() {
        return None;
    }
    let listed = lines.len();
    lines.push(format!(
        "[tool outputs truncated to {TOOL_STUB_OUTPUT_CHARS} chars — listed {listed} of \
         {total} calls]"
    ));
    Some(lines.join("\n"))
}

/// One line of `text`, cut to `cap` chars with an ellipsis when it was longer,
/// or `None` when nothing is left after collapsing whitespace.
///
/// Collapsed onto one line first: a multi-line value would put arbitrary tool
/// text at column zero of the note, where it is indistinguishable from a `- `
/// entry line to every reader that counts them (the guard behind
/// `strip_trailing_tool_index` included).
fn truncate_oneline(text: &str, cap: usize) -> Option<String> {
    let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.is_empty() {
        return None;
    }
    if flat.chars().count() <= cap {
        return Some(flat);
    }
    let mut cut: String = flat.chars().take(cap).collect();
    cut.push('…');
    Some(cut)
}

/// Strip replay ledgers, reasoning markers, phantom-blocked sections and the
/// compaction banner from `rows`, in place.
///
/// A row that IS a compaction marker (`role == "user"` and content beginning
/// with [`COMPACTION_MARKER_PREFIX`](crate::brain::agent::context::COMPACTION_MARKER_PREFIX))
/// keeps its banner: that banner is the identity
/// `AgentContext::is_compaction_marker_msg` keys on, and #1649's delta scope
/// anchors on it (#767).
///
/// The ledger never survives the sweep, but a reloaded assistant row still
/// says which tools it ran: [`tool_stub_for`] renders a plain-text call index
/// (#1300), and that index is INSERTED as a separate synthetic user-role row
/// immediately after the assistant row — never appended to the assistant's own
/// content (#1304). Appended there, the model read the index as its own prior
/// words and continued `- … → ok` lines as the tail of its answer.
///
/// With `preserve_thinking`, an assistant row's reasoning is hoisted into
/// its `thinking` column so the encoder can return it as `reasoning_content`
/// for the models that require it (#654). Without it, the reasoning is
/// dropped with its markers: a CLI provider must never receive another
/// model's chain of thought as prompt text.
pub(crate) fn clean_rows_for_llm(rows: &mut Vec<DbMessage>, preserve_thinking: bool) {
    let mut stub_rows = 0usize;
    let mut stub_entries = 0usize;
    // Index loop: the tool-call index is a NEW row inserted after the row it
    // describes, so the vector grows under this walk.
    let mut i = 0usize;
    while i < rows.len() {
        let msg = &mut rows[i];
        // #1172: phantom-blocked sections must never re-enter LLM context
        // (#86). Strip them before the generic artifact sweep, which would
        // only remove their markers and leave the narration standing.
        if msg.content.contains("<!-- phantom_blocked=1 -->") {
            msg.content = crate::utils::sanitize::strip_phantom_blocked(&msg.content);
        }
        if preserve_thinking && msg.role == "assistant" {
            let (cleaned, reasoning) = crate::utils::sanitize::hoist_reasoning_blocks(&msg.content);
            if let Some(reasoning) = reasoning {
                msg.content = cleaned;
                match msg.thinking.as_mut() {
                    Some(existing) if !existing.trim().is_empty() => {
                        existing.push_str("\n\n");
                        existing.push_str(&reasoning);
                    }
                    _ => msg.thinking = Some(reasoning),
                }
            }
        }
        let mut index_note: Option<DbMessage> = None;
        if msg.content.contains("<!--") {
            // A ledger is only ever written to an ASSISTANT row; a quoted one
            // in a user row is history text, not a record of that row's calls.
            let stub = if msg.role == "assistant" {
                tool_stub_for(&msg.content)
            } else {
                None
            };
            let cleaned = crate::utils::sanitize::strip_llm_artifacts(&msg.content);
            if let Some(stub) = stub {
                stub_rows += 1;
                stub_entries += stub
                    .lines()
                    .filter(|line| line.starts_with(STUB_ENTRY_PREFIX))
                    .count();
                // #1304: the index is its own user-role note row, not a
                // suffix of the assistant's answer. In the assistant's voice
                // the model continued the `- … → ok` format and shipped it to
                // the user as the tail of its reply. `DbMessage::new` is the
                // same shape `MessageService::create_message` builds for a
                // marker row (fresh id, `Utc::now()`, `None` usage columns).
                index_note = Some(DbMessage::new(
                    msg.session_id,
                    "user".to_string(),
                    format!("{TOOL_INDEX_SENTINEL}{stub}"),
                    msg.sequence,
                ));
            }
            msg.content = cleaned;
        }
        // #767: a compaction MARKER keeps its banner through this clean.
        //
        // `is_compaction_marker_msg` keys on the banner prefix and #1649's
        // delta scope anchors on the marker it identifies, so stripping the
        // banner here silently reverted every RELOADED session to FullWindow:
        // the marker became an ordinary user row, `last_marker_index()` was
        // `None`, and the next compaction re-derived and re-billed every prior
        // summary. The in-memory apply path (`compact_with_summary`,
        // `compact_with_delta_summary`, `consolidate_segments`,
        // `hard_truncate_to`) has always kept its banner, so the two paths
        // disagreed about the same row; they now agree.
        //
        // The echo-prevention this strip was added for (`0c0bf4126`) still
        // holds where it was aimed: an assistant row echoing the banner — the
        // actual failure — is not a marker and is still stripped.
        // #987: the marker predicate has one home, so this cleaner and the
        // reload loader cannot disagree about which rows carry a banner.
        let is_marker = classify_row(msg).is_some();
        if !is_marker {
            AgentService::strip_compaction_banner(&mut msg.content);
        }
        if let Some(note) = index_note {
            rows.insert(i + 1, note);
            // Skip the note we just inserted; the row it describes is done.
            i += 1;
        }
        i += 1;
    }
    if stub_rows > 0 {
        tracing::debug!(
            target: "tool_stub",
            rows = stub_rows,
            entries = stub_entries,
            "tool-output index emitted as a separate user-role note"
        );
    }
}
