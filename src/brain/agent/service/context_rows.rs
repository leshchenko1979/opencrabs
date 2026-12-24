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

use crate::brain::agent::compaction_boundary::classify_row;
use crate::brain::agent::service::AgentService;
use crate::db::models::Message as DbMessage;

/// How many ledger entries the reload stub lists before it summarises the
/// rest. The stub exists so a reloaded row still says which calls it made
/// after the ledger that carried their output was stripped (#1300); past a
/// handful of lines that index stops being worth its tokens.
const TOOL_STUB_MAX_ENTRIES: usize = 8;

/// Prefix of a stub entry line, so the caller can count them back out for
/// the observation log without re-parsing the stub.
const STUB_ENTRY_PREFIX: &str = "- ";

/// A plain-text index of the tool calls a row's `<!-- tools-v2: … -->`
/// ledgers recorded, or `None` when the row carries no v2 ledger entry.
///
/// `strip_llm_artifacts` deletes the ledger whole (#1522), which took the
/// only in-context record of *what the row did* with it; the full output
/// still lives in the spill file the ledger's `p` names. This renders the
/// call list — description, success, spill path — and never the output `o`,
/// and never in ledger syntax: the echo-prevention behind `0c0bf4126` needs
/// the artifact itself to stay gone.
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
                let line = match entry["p"].as_str() {
                    Some(p) => format!("{STUB_ENTRY_PREFIX}{d} → {status} · {p}"),
                    None => format!("{STUB_ENTRY_PREFIX}{d} → {status}"),
                };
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
        "[tool outputs omitted from this message — listed {listed} of {total} calls; \
         spill files are temporary and may have been pruned, so re-run a call whose path is gone]"
    ));
    Some(lines.join("\n"))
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
/// says which tools it ran: [`tool_stub_for`] leaves a plain-text call index
/// where the ledger was (#1300).
///
/// With `preserve_thinking`, an assistant row's reasoning is hoisted into
/// its `thinking` column so the encoder can return it as `reasoning_content`
/// for the models that require it (#654). Without it, the reasoning is
/// dropped with its markers: a CLI provider must never receive another
/// model's chain of thought as prompt text.
pub(crate) fn clean_rows_for_llm(rows: &mut [DbMessage], preserve_thinking: bool) {
    let mut stub_rows = 0usize;
    let mut stub_entries = 0usize;
    for msg in rows.iter_mut() {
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
        if msg.content.contains("<!--") {
            // A ledger is only ever written to an ASSISTANT row; a quoted one
            // in a user row is history text, not a record of that row's calls.
            let stub = if msg.role == "assistant" {
                tool_stub_for(&msg.content)
            } else {
                None
            };
            let mut cleaned = crate::utils::sanitize::strip_llm_artifacts(&msg.content);
            if let Some(stub) = stub {
                stub_rows += 1;
                stub_entries += stub
                    .lines()
                    .filter(|line| line.starts_with(STUB_ENTRY_PREFIX))
                    .count();
                // A row that was nothing but a ledger keeps the stub as its
                // whole content instead of a leading blank line, and a row
                // whose ledger sat at the end drops the gap the strip left
                // behind — exactly one blank line separates answer and stub.
                let keep = cleaned.trim_end().len();
                if keep == 0 {
                    cleaned = stub;
                } else {
                    cleaned.truncate(keep);
                    cleaned.push_str("\n\n");
                    cleaned.push_str(&stub);
                }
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
    }
    if stub_rows > 0 {
        tracing::debug!(
            target: "tool_stub",
            rows = stub_rows,
            entries = stub_entries,
            "tool-output stub appended"
        );
    }
}
