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
//! #1170 extends the same mechanism to tool USE: the first successful call of
//! each distinct tool in a window also carries its routing notes, because the
//! moment a tool is first used is exactly when its rules matter. That path is
//! windowed (`ToolUseHintWindows`) so a long session cannot accumulate
//! unbounded hint context; the miss path stays unlimited.
//!
//! FTS-only on purpose. Hints ride the critical path of every tool miss, so
//! they must be sub-millisecond; we skip vector embeddings and RRF entirely.

use crate::memory::{self, MemoryResult};
use crate::utils::string::truncate_at_line;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use uuid::Uuid;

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
/// #1170: how many DISTINCT tools may each emit one hint block per window.
/// Worst case 3 × `MAX_HINT_CHARS` ≈ 2.7 KB per window, once — a constant, so
/// hint context cannot grow with session length.
pub(crate) const MAX_TOOL_USE_HINTS: usize = 3;
/// #1170: hard ceiling on how many sessions may hold a window entry at once.
///
/// The precise eviction is `ToolUseHintWindows::forget`, called from
/// `AgentService::remove_session_provider`. That is the right home, but it is
/// reached only from tests today — a daemon that runs for weeks never calls
/// it. This bound is the safety net so the map cannot grow without limit
/// regardless: a window is cheap to lose (worst case one tool re-emits its
/// hints once), so a coarse wholesale clear is preferable to unbounded growth.
pub(crate) const MAX_TOOL_USE_HINT_SESSIONS: usize = 256;

/// Guard: once we learn the FTS store is unavailable, stop retrying on every
/// tool miss. Set once, read many, no lock on the hot path. Also the single
/// availability gate for the tool-use path (#1170) — there is deliberately no
/// second one.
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
    let picked = selected(&results);
    let sources: Vec<String> = picked.iter().map(|r| snippet_name(&r.path)).collect();
    // #1180: `snippets` is how many blocks were emitted, `sections` how many of
    // them are a whole rendered section (they begin with the heading line) as
    // opposed to the character-window fallback. Without both counters the next
    // measurement cannot tell the two shapes apart, and "did the section
    // retrieval actually take effect" would be unanswerable from the log.
    let sections = picked
        .iter()
        .filter(|r| r.snippet.trim_start().starts_with('#'))
        .count();
    tracing::debug!(
        target: "brain::hints",
        "brain hint block produced: trigger={}, tool={}, query={:?}, snippets={}, sections={}, sources={:?}, chars={}",
        trigger.as_str(),
        tool,
        query,
        sources.len(),
        sections,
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
        // Cut at a LINE boundary: a snippet that stops mid-word reads as
        // complete while it is not (#1180).
        let snippet = truncate_at_line(&r.snippet, SNIPPET_CHARS);
        block.push_str(&format!("• **{name}**: {snippet}\n"));
    }
    if block.chars().count() > MAX_HINT_CHARS {
        return Some(truncate_at_line(&block, MAX_HINT_CHARS));
    }
    Some(block)
}

/// One session's tool-use hint window: the distinct tool names that have
/// already consumed a hint slot since the last compaction.
///
/// Pure state — no IO, no async — so the windowing rules (once per distinct
/// tool, capped, failures free) are unit-testable without a live provider.
#[derive(Debug, Default)]
pub(crate) struct ToolUseHintWindow {
    tools: HashSet<String>,
}

impl ToolUseHintWindow {
    /// Claim a slot for `tool_name`. Returns `true` when this call should
    /// carry a hint block: the first SUCCESSFUL use of a tool not yet in the
    /// window, while the window still has room.
    ///
    /// A failed call claims nothing — it already gets its own unlimited
    /// miss-path hint, so it must not burn one of the three use-path slots.
    pub(crate) fn claim(&mut self, tool_name: &str, success: bool) -> bool {
        if !success || self.tools.contains(tool_name) || self.tools.len() >= MAX_TOOL_USE_HINTS {
            return false;
        }
        self.tools.insert(tool_name.to_owned());
        true
    }

    /// How many slots this window has consumed. Test-only: production reads
    /// the window through `claim`, never by inspecting its size.
    #[cfg(test)]
    pub(crate) fn slots_used(&self) -> usize {
        self.tools.len()
    }

    /// Drop every claimed slot — the window restarts at the compaction
    /// boundary, so the next window can surface the same tools again.
    pub(crate) fn reset(&mut self) {
        self.tools.clear();
    }
}

/// Per-session [`ToolUseHintWindow`]s (#1170).
///
/// Keyed by session so concurrent sessions never consume each other's slots.
/// Synchronous `RwLock`, matching the sibling per-session maps on
/// `AgentService`: every operation is a short set lookup/insert and the guard
/// is never held across an await (the caller claims, drops the guard, then
/// awaits the FTS read).
#[derive(Debug, Default)]
pub(crate) struct ToolUseHintWindows {
    windows: std::sync::RwLock<HashMap<Uuid, ToolUseHintWindow>>,
}

impl ToolUseHintWindows {
    /// Claim a slot for `tool_name` in `session_id`'s window. `false` means
    /// the caller injects nothing — a repeat, a failure, or a full window. A
    /// failed call does not even create the session's entry.
    pub(crate) fn claim(&self, session_id: Uuid, tool_name: &str, success: bool) -> bool {
        if !success {
            return false;
        }
        let mut windows = self
            .windows
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        // #1170: bound the map even if teardown is never reached. Only a NEW
        // session can push it over, and losing every window costs at most one
        // re-emitted hint per live tool — far cheaper than unbounded growth.
        if windows.len() >= MAX_TOOL_USE_HINT_SESSIONS && !windows.contains_key(&session_id) {
            windows.clear();
        }
        windows
            .entry(session_id)
            .or_default()
            .claim(tool_name, success)
    }

    /// Restart `session_id`'s window. Called from the single compaction choke
    /// point (`apply_compaction_continuation`), which every compaction path
    /// routes through, so a reset cannot be missed by a new site.
    ///
    /// The entry is cleared in place rather than removed: a session that just
    /// compacted is about to run more turns, so re-creating the entry on the
    /// very next tool call would be the common case, not the rare one.
    pub(crate) fn reset(&self, session_id: Uuid) {
        let mut windows = self
            .windows
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(window) = windows.get_mut(&session_id) {
            window.reset();
        }
    }

    /// Drop `session_id`'s entry outright. Distinct from `reset`, which keeps
    /// the entry for the session's next window: this is session TEARDOWN, so
    /// the map cannot grow with every session the daemon has ever served.
    /// Losing a window is cheap — worst case one tool re-emits its hints once.
    pub(crate) fn forget(&self, session_id: Uuid) {
        self.windows
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(&session_id);
    }

    /// How many sessions currently hold a window — test-only introspection for
    /// the eviction and bound behaviour.
    #[cfg(test)]
    pub(crate) fn entry_count(&self) -> usize {
        self.windows
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .len()
    }

    /// Whether `session_id` still has an entry — test-only introspection, and
    /// the only way to tell `forget` (removed) from `reset` (cleared in place),
    /// since both leave `slots_used` at zero.
    #[cfg(test)]
    pub(crate) fn holds(&self, session_id: Uuid) -> bool {
        self.windows
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .contains_key(&session_id)
    }

    /// Slots `session_id` has consumed — test-only introspection.
    #[cfg(test)]
    pub(crate) fn slots_used(&self, session_id: Uuid) -> usize {
        self.windows
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(&session_id)
            .map(|w| w.slots_used())
            .unwrap_or(0)
    }
}

/// Longest token [`query_words`] will keep.
///
/// A word-shaped token is a tool name, a flag-free argument, a file stem or a
/// subcommand. Anything longer is a base64 blob, a URL or a hash, and matching
/// on it is worthless to BM25 while making the query unreadable in the log.
const MAX_QUERY_WORD_LEN: usize = 32;
/// Hard character cap on a query built from call text, use path and miss path
/// alike, so neither can hand FTS an unbounded string.
const MAX_QUERY_LEN: usize = 64;
/// `bash` keeps at most this many command words — enough to say what the command
/// IS (`git rebase`, `cargo test`), short of describing its arguments.
const MAX_BASH_QUERY_WORDS: usize = 3;
/// Other tools keep at most this many word-shaped argument values.
const MAX_ARG_QUERY_WORDS: usize = 2;

/// Shell characters that END a command word: the operators a command line is
/// composed with (`|`, `;`, `&&`, `||`, `>`, `<`, `2>&1`) and subshell parens.
///
/// `$` is deliberately absent. Splitting on it would turn `$HOME` into the bare
/// word `HOME` — a variable NAME, and the worst possible search term. Leaving it
/// in the token makes the token fail [`is_query_word`], so a variable STOPS the
/// walk instead of contributing a word, which is what #1180 asks for.
const SHELL_SEPARATORS: [char; 7] = ['|', ';', '&', '>', '<', '(', ')'];

/// Whether `token` may go into a query.
///
/// Three rules, all from #1180:
///
/// - word-shaped: starts alphanumeric, then only alphanumerics and `._-`. A
///   path (`/root/x`), a flag (`-i`), a quoted string and a URL all fail here;
/// - not a pure number: it carries no meaning for BM25 and matches every
///   version number in every brain file;
/// - no `=`. The word class already excludes it, but `KEY=value` is the case
///   this rule exists for, so a later loosening of the class cannot silently
///   readmit it.
///
/// A token failing any rule STOPS the walk rather than being skipped, which is
/// what keeps `git rebase -i HEAD~3` from contributing `HEAD` and
/// `GITHUB_TOKEN=ghp_… gh api` from contributing anything at all.
pub(crate) fn is_query_word(token: &str) -> bool {
    if token.len() > MAX_QUERY_WORD_LEN {
        return false;
    }
    if token.contains('=') {
        return false;
    }
    if token.chars().all(|c| c.is_ascii_digit()) {
        return false;
    }
    let mut chars = token.chars();
    match chars.next() {
        Some(first) if first.is_ascii_alphanumeric() => {}
        _ => return false,
    }
    chars.all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '_' || c == '-')
}

/// The command-word sequence of a `bash` call.
///
/// `git rebase -i HEAD~3` → `git rebase` (the flag stops the walk);
/// `sqlite3 -readonly /root/x.db "select …"` → `sqlite3`; and
/// `GITHUB_TOKEN=ghp_… gh api` → nothing, because the assignment stops the walk
/// before any of it can reach the query.
pub(crate) fn bash_words(args: &serde_json::Value) -> Vec<String> {
    let Some(command) = args.get("command").and_then(serde_json::Value::as_str) else {
        return Vec::new();
    };
    let mut words = Vec::new();
    for token in command
        .split(|c: char| c.is_whitespace() || SHELL_SEPARATORS.contains(&c))
        .filter(|token| !token.is_empty())
    {
        if words.len() >= MAX_BASH_QUERY_WORDS || !is_query_word(token) {
            break;
        }
        words.push(token.to_owned());
    }
    words
}

/// Up to [`MAX_ARG_QUERY_WORDS`] word-shaped string arguments, in the order the
/// tool's schema declares them.
///
/// Same keep/stop rule as [`bash_words`]: the walk ends at the first value that
/// is not a plain word, so a path, a URL or free text stops it rather than
/// contributing its first word by accident.
pub(crate) fn argument_words(args: &serde_json::Value) -> Vec<String> {
    let mut words = Vec::new();
    let Some(map) = args.as_object() else {
        return words;
    };
    for value in map.values() {
        let Some(text) = value.as_str() else {
            continue;
        };
        if words.len() >= MAX_ARG_QUERY_WORDS || !is_query_word(text) {
            return words;
        }
        words.push(text.to_owned());
    }
    words
}

/// Word-shaped tokens of a free-text string, capped at `max`.
///
/// Unlike [`bash_words`], a non-word token is SKIPPED rather than ending the
/// walk. A command line has structure worth respecting — a flag ends the command
/// words — but an error message is prose, and stopping at its first colon would
/// throw away everything informative after it.
pub(crate) fn text_words(text: &str, max: usize) -> Vec<String> {
    text.split(|c: char| c.is_whitespace() || SHELL_SEPARATORS.contains(&c))
        .filter(|token| is_query_word(token))
        .take(max)
        .map(str::to_owned)
        .collect()
}

/// The query a tool MISS earns (#1180): the tool name plus the first few
/// word-shaped tokens of the error, redacted.
///
/// The miss path used to pass the whole error string into FTS. An error can run
/// to kilobytes — a JSON schema dump, a full command line — and none of that
/// belongs in a search query: BM25 weights every token, so the payload drowned
/// the signal and the query line in the log became unreadable.
///
/// The cap trades a little specificity for a bounded query. The tool name always
/// leads, so the tool's own routing notes still fire even when the error text
/// contributes nothing.
pub(crate) fn query_for_error(tool: &str, error: &str) -> String {
    let mut words = vec![tool.to_owned()];
    words.extend(text_words(error, MAX_BASH_QUERY_WORDS));
    let query = words.join(" ");
    let redacted = crate::utils::sanitize::redact_secrets_for_logs(&query).into_owned();
    // Hard length cap, same 64 as the use path. Redaction can only shorten, but
    // the cap is applied after it so the bound holds whatever it returns.
    crate::utils::string::truncate_chars(&redacted, MAX_QUERY_LEN).to_string()
}

/// The search query a tool call earns (#1180): the tool name plus the words the
/// CALL itself used, redacted, ending in `usage`.
///
/// The use path used to build `"{tool_name} usage"`, so every `bash` call
/// searched the literal string `bash usage` whether it ran `git rebase` or
/// `kill`: the least specific part of the call was the only signal, and the
/// brain files were searched for a word that describes all of them equally.
///
/// The projection is deliberately narrow — a command-word sequence, not the
/// command line. Redaction is mandatory rather than best effort, because a
/// projection is a guard and not a proof: a `sk-proj-…` value passes the word
/// class intact. [`crate::utils::sanitize::redact_secrets_for_logs`] is the
/// UNCONDITIONAL scrub, unlike `redact_secrets`, which consults the display
/// flag — a hint query is not a display surface, so a DM that deliberately shows
/// the owner their own key must not put that key into an FTS query and its log
/// line.
///
/// Falls back to the bare `"{tool_name} usage"` when no argument survives, which
/// is exactly the old behaviour — a call with nothing word-shaped to say still
/// gets the tool's own routing notes.
pub(crate) fn query_words(tool: &str, args: &serde_json::Value) -> String {
    let mut words = vec![tool.to_owned()];
    if tool == "bash" {
        words.extend(bash_words(args));
    } else {
        words.extend(argument_words(args));
    }
    words.push("usage".to_owned());
    let query = words.join(" ");
    let redacted = crate::utils::sanitize::redact_secrets_for_logs(&query).into_owned();
    crate::utils::string::truncate_chars(&redacted, MAX_QUERY_LEN).to_string()
}
