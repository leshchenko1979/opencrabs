//! Harness-driven brain-file hints (#767).
//!
//! TOOLS.md and friends are effectively dead weight: the model rarely loads
//! them proactively, so when a tool call misses (unknown name, bad params,
//! execution error) the error string carries zero guidance. This module fixes
//! that at the harness layer instead of relying on the model to remember a
//! rule from twenty turns ago.
//!
//! When a tool miss happens, the harness searches the brain files over the
//! EXISTING FTS5 index (`memory::search_brain`) and injects the relevant
//! snippets inline into the tool result. The model reads the guidance as part
//! of the result it already gets: no new rule to remember, no extra
//! `load_brain_file` round-trip.
//!
//! FTS-only on purpose. Hints ride the critical path of every tool miss, so
//! they must be sub-millisecond; we skip vector embeddings and RRF entirely.

use crate::memory::{self, MemoryResult};
use std::sync::atomic::{AtomicBool, Ordering};

/// Max snippets injected per hint block. Keeps tool results lean.
const MAX_SNIPPETS: usize = 2;
/// Per-snippet character cap. Defensive re-cap: `search_brain` already
/// extracts ~200-char snippets, so this rarely bites.
pub(crate) const SNIPPET_CHARS: usize = 500;
/// Hard cap on the whole hint block so a verbose brain file cannot bloat a
/// tool result.
pub(crate) const MAX_HINT_CHARS: usize = 900;
/// Minimum BM25 rank to trust a match. Below this a hit is noise.
const MIN_RANK: f64 = 0.1;

/// Guard: once we learn the FTS store is unavailable, stop retrying on every
/// tool miss. Set once, read many, no lock on the hot path.
static STORE_UNAVAILABLE: AtomicBool = AtomicBool::new(false);

/// Which path asked for a hint block.
///
/// Carried only so the one log line can separate the two mechanisms when
/// counting how often this feature fires (#1170): the miss path is unlimited,
/// the use path is windowed.
#[derive(Clone, Copy, Debug)]
pub enum HintTrigger {
    /// A tool call missed: unknown name, denied, or execution error.
    Miss,
    /// A tool call SUCCEEDED — guidance on use (#1170).
    Success,
}

impl HintTrigger {
    fn as_str(self) -> &'static str {
        match self {
            Self::Miss => "miss",
            Self::Success => "success",
        }
    }
}

/// Search the brain files for guidance relevant to a tool call and format it
/// as a hint block, or return `None` when nothing relevant was found.
///
/// `tool` names the tool the guidance is about (used only for the log line),
/// `trigger` says which mechanism asked, and `query` is the free text the
/// caller builds from the context, e.g. `"telegram_send tool not found"`,
/// `"telegram_send usage"`, or a `tool_search` query. The brain files are
/// indexed at startup, so this is a pure FTS read.
///
/// The one `tracing::debug!` below is the feature's only instrument (#1170):
/// before it, nobody could say whether hints fired a thousand times or never,
/// because a zero-hit grep over the ops log proved nothing. It fires ONLY when
/// a block is actually produced — a no-match call stays silent, or every tool
/// call would log noise.
pub async fn hints_for(tool: &str, trigger: HintTrigger, query: &str) -> Option<String> {
    if STORE_UNAVAILABLE.load(Ordering::Relaxed) {
        return None;
    }
    let store = match memory::get_store() {
        Ok(s) => s,
        Err(_) => {
            STORE_UNAVAILABLE.store(true, Ordering::Relaxed);
            return None;
        }
    };
    // Over-fetch then filter: ask for more than we show so the rank filter
    // still leaves us with the best MAX_SNIPPETS matches.
    let results = match memory::search_brain(store, query, MAX_SNIPPETS * 3).await {
        Ok(r) => r,
        Err(_) => return None,
    };
    let block = format_hints(&results)?;
    let sources: Vec<String> = selected(&results)
        .into_iter()
        .map(|r| snippet_name(&r.path))
        .collect();
    tracing::debug!(
        target: "brain::hints",
        "brain hint block produced: trigger={}, tool={}, query={:?}, snippets={}, sources={:?}, chars={}",
        trigger.as_str(),
        tool,
        query,
        sources.len(),
        sources,
        block.chars().count(),
    );
    Some(block)
}

/// The results a hint block will actually carry: rank-gated, then capped at
/// `MAX_SNIPPETS`. Shared by `format_hints` and the log line, so the counted
/// snippet set is by construction the injected one.
fn selected(results: &[MemoryResult]) -> Vec<&MemoryResult> {
    results
        .iter()
        .filter(|r| r.rank >= MIN_RANK)
        .take(MAX_SNIPPETS)
        .collect()
}

/// The brain file name a snippet came from — the last path component, so
/// `/home/u/.opencrabs/TOOLS.md` reads as `TOOLS.md`.
fn snippet_name(path: &str) -> String {
    std::path::Path::new(path)
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| path.to_string())
}

/// Format FTS results into a compact hint block.
///
/// Returns `None` when no result clears `MIN_RANK`. Caps the snippet count at
/// `MAX_SNIPPETS`, each snippet at `SNIPPET_CHARS`, and the whole block at
/// `MAX_HINT_CHARS`.
pub(crate) fn format_hints(results: &[MemoryResult]) -> Option<String> {
    let picked = selected(results);
    if picked.is_empty() {
        return None;
    }
    let mut block = String::from("\n\n─── relevant brain notes ───\n");
    for r in picked {
        let name = snippet_name(&r.path);
        let snippet: String = r.snippet.chars().take(SNIPPET_CHARS).collect();
        block.push_str(&format!("• **{name}**: {snippet}\n"));
    }
    if block.chars().count() > MAX_HINT_CHARS {
        let mut capped: String = block.chars().take(MAX_HINT_CHARS).collect();
        capped.push('…');
        return Some(capped);
    }
    Some(block)
}
