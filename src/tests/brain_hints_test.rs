//! Brain hint selection.
//!
//! Moved out of `src/brain/hints.rs`: tests live under `src/tests/`,
//! never inline beside the logic they exercise (#1076).

use crate::brain::hints::*;
use crate::memory::MemoryResult;

fn result(path: &str, snippet: &str, rank: f64) -> MemoryResult {
    MemoryResult {
        path: path.to_string(),
        snippet: snippet.to_string(),
        rank,
        corpus: "",
    }
}

/// `format_hints` formats what `search_brain` already selected. The query lives
/// in `search_brain`, which is what picks the whole section (#1180), so this
/// stays a pure formatter over `MemoryResult` and the fixtures below are the
/// already-rendered sections it will see.
fn hints(results: &[MemoryResult]) -> Option<String> {
    format_hints(results)
}

#[test]
fn empty_results_yield_none() {
    assert_eq!(hints(&[]), None);
}

#[test]
fn all_below_threshold_yield_none() {
    let results = vec![
        result("TOOLS.md", "telegram_send routing", 0.05),
        result("AGENTS.md", "github rules", 0.01),
    ];
    assert_eq!(hints(&results), None);
}

#[test]
fn relevant_results_yield_block() {
    let results = vec![result("TOOLS.md", "telegram_send is canonical", 0.9)];
    let block = hints(&results).expect("expected a hint block");
    assert!(block.contains("relevant brain notes"));
    assert!(block.contains("TOOLS.md"));
    assert!(block.contains("telegram_send is canonical"));
}

#[test]
fn low_rank_results_are_filtered() {
    let results = vec![
        result("TOOLS.md", "good match", 0.8),
        result("AGENTS.md", "noise", 0.02),
    ];
    let block = hints(&results).expect("expected a hint block");
    assert!(block.contains("TOOLS.md"));
    assert!(!block.contains("AGENTS.md"));
}

#[test]
fn caps_at_max_snippets() {
    let results = vec![
        result("TOOLS.md", "one", 0.9),
        result("AGENTS.md", "two", 0.8),
        result("CODE.md", "three", 0.7),
    ];
    let block = hints(&results).expect("expected a hint block");
    assert!(block.contains("TOOLS.md"));
    assert!(block.contains("AGENTS.md"));
    assert!(!block.contains("CODE.md"));
}

#[test]
fn truncates_long_snippets() {
    // A snippet that overruns the per-section cap is cut and MARKED (#1180).
    // The cut is at a line boundary, so the fixture is multi-line: a single
    // unbroken run has no line to cut at and would fall back to a character
    // cut, which is not the path this asserts.
    let mut long = String::new();
    for i in 0..200 {
        long.push_str(&format!("y{i}\n"));
    }
    let results = vec![result("TOOLS.md", &long, 0.9)];
    let block = hints(&results).expect("expected a hint block");
    assert!(
        block.trim_end().ends_with('…'),
        "a truncated snippet is marked as truncated"
    );
    let body = block.split("**TOOLS.md**: ").nth(1).unwrap_or_default();
    assert!(
        body.chars().count() <= SNIPPET_CHARS + 2,
        "the per-section cap holds: {} chars",
        body.chars().count()
    );
}

#[test]
fn caps_whole_block() {
    let results = vec![
        result("TOOLS.md", &"a".repeat(500), 0.9),
        result("AGENTS.md", &"b".repeat(500), 0.8),
    ];
    let block = hints(&results).expect("expected a hint block");
    // Whole-block cap: MAX_HINT_CHARS plus the cut marker ` …` (2 chars). The
    // marker is what distinguishes a capped block from one that simply ended,
    // so it is part of the contract and not slack (#1180).
    assert!(
        block.chars().count() <= MAX_HINT_CHARS + 2,
        "block of {} chars exceeds the cap",
        block.chars().count()
    );
    assert!(
        block.trim_end().ends_with('…'),
        "a capped block says it was capped"
    );
}

#[test]
fn uses_file_name_not_full_path() {
    let results = vec![result("/home/u/.opencrabs/TOOLS.md", "routing", 0.9)];
    let block = hints(&results).expect("expected a hint block");
    assert!(block.contains("TOOLS.md"));
    assert!(!block.contains("/home/u"));
}

#[test]
fn no_match_query_appends_no_block() {
    // #1170: the caller appends whatever `format_hints` returns, so `None`
    // is what guarantees no empty "relevant brain notes" header is injected
    // on a query that matched nothing. Every result here is below the rank
    // floor, which is what a no-match FTS query degrades to.
    let results = vec![
        result("TOOLS.md", "unrelated", 0.0),
        result("AGENTS.md", "also unrelated", 0.05),
    ];
    assert_eq!(hints(&results), None);
}

// ── #1170: hints on tool USE, once per distinct tool per window ──

#[test]
fn first_successful_use_emits_and_repeat_does_not() {
    let mut window = ToolUseHintWindow::default();
    assert!(
        window.claim("telegram_send", true),
        "the first successful use of a tool must claim a slot and emit a hint"
    );
    assert!(
        !window.claim("telegram_send", true),
        "a second use of the SAME tool must emit nothing"
    );
    assert_eq!(window.slots_used(), 1);
}

#[test]
fn failed_call_does_not_consume_a_slot() {
    let mut window = ToolUseHintWindow::default();
    assert!(
        !window.claim("bash", false),
        "a failed call gets its own miss-path hint, never a use-path one"
    );
    assert_eq!(window.slots_used(), 0, "a failure must claim no slot");
    // …and the failure must not have blocked the eventual successful use.
    assert!(window.claim("bash", true), "the later success still emits");
}

#[test]
fn three_tool_cap_holds() {
    let mut window = ToolUseHintWindow::default();
    assert!(window.claim("bash", true));
    assert!(window.claim("read_file", true));
    assert!(window.claim("github", true));
    assert_eq!(window.slots_used(), MAX_TOOL_USE_HINTS);
    assert!(
        !window.claim("telegram_send", true),
        "a fourth distinct tool must emit nothing once the window is full"
    );
    assert_eq!(
        window.slots_used(),
        MAX_TOOL_USE_HINTS,
        "the cap never grows"
    );
}

#[test]
fn reset_rearms_the_same_tool() {
    let mut window = ToolUseHintWindow::default();
    assert!(window.claim("telegram_send", true));
    assert!(!window.claim("telegram_send", true));
    window.reset();
    assert_eq!(window.slots_used(), 0);
    assert!(
        window.claim("telegram_send", true),
        "after the compaction reset the same tool fires again"
    );
}

#[test]
fn sessions_do_not_share_a_window() {
    let windows = ToolUseHintWindows::default();
    let a = uuid::Uuid::new_v4();
    let b = uuid::Uuid::new_v4();
    assert!(windows.claim(a, "telegram_send", true));
    assert!(
        windows.claim(b, "telegram_send", true),
        "another session has its own window and its own slots"
    );
    assert_eq!(windows.slots_used(a), 1);
    assert_eq!(windows.slots_used(b), 1);
    // A reset of one session must leave the other untouched.
    windows.reset(a);
    assert_eq!(windows.slots_used(a), 0);
    assert_eq!(windows.slots_used(b), 1);
}

#[test]
fn per_session_cap_is_independent() {
    let windows = ToolUseHintWindows::default();
    let a = uuid::Uuid::new_v4();
    let b = uuid::Uuid::new_v4();
    for tool in ["bash", "read_file", "github"] {
        assert!(windows.claim(a, tool, true));
    }
    assert!(!windows.claim(a, "telegram_send", true), "a is full");
    assert!(
        windows.claim(b, "telegram_send", true),
        "b's window is untouched by a having filled up"
    );
}

#[test]
fn failed_call_never_creates_a_session_entry() {
    let windows = ToolUseHintWindows::default();
    let a = uuid::Uuid::new_v4();
    assert!(!windows.claim(a, "bash", false));
    assert_eq!(windows.slots_used(a), 0);
}

#[test]
fn forget_removes_the_session_entry() {
    let windows = ToolUseHintWindows::default();
    let a = uuid::Uuid::new_v4();
    assert!(windows.claim(a, "bash", true));
    assert!(windows.holds(a), "claim creates the entry");

    windows.forget(a);
    assert!(
        !windows.holds(a),
        "teardown must REMOVE the entry, not clear it in place — otherwise \
         the map grows with every session the daemon ever serves"
    );
    assert_eq!(windows.slots_used(a), 0);
}

#[test]
fn forget_is_distinguishable_from_reset() {
    let windows = ToolUseHintWindows::default();
    let a = uuid::Uuid::new_v4();

    // Fill the window, then reset: the entry SURVIVES with free slots.
    for tool in ["bash", "read_file", "github"] {
        assert!(windows.claim(a, tool, true));
    }
    windows.reset(a);
    assert!(
        windows.holds(a),
        "reset keeps the entry for the next window"
    );
    assert!(
        windows.claim(a, "telegram_send", true),
        "reset freed the slots"
    );

    // Forget instead: the entry is GONE, and a later claim rebuilds it empty.
    windows.forget(a);
    assert!(!windows.holds(a));
    assert!(
        windows.claim(a, "telegram_send", true),
        "a forgotten window behaves like a brand-new one"
    );
    assert_eq!(windows.slots_used(a), 1, "the rebuilt window has one slot");
}

#[test]
fn forget_leaves_other_sessions_untouched() {
    let windows = ToolUseHintWindows::default();
    let a = uuid::Uuid::new_v4();
    let b = uuid::Uuid::new_v4();
    assert!(windows.claim(a, "bash", true));
    assert!(windows.claim(b, "bash", true));

    windows.forget(a);
    assert!(!windows.holds(a));
    assert!(
        windows.holds(b),
        "tearing down one session evicts only its own"
    );
    assert_eq!(windows.slots_used(b), 1);
}

#[test]
fn window_map_is_bounded_when_teardown_never_runs() {
    let windows = ToolUseHintWindows::default();
    // Fill to the ceiling with sessions that are never torn down — exactly the
    // daemon-runs-for-weeks case this bound exists for.
    let sessions: Vec<uuid::Uuid> = (0..MAX_TOOL_USE_HINT_SESSIONS)
        .map(|_| uuid::Uuid::new_v4())
        .collect();
    for sid in &sessions {
        assert!(windows.claim(*sid, "bash", true));
    }
    assert_eq!(windows.entry_count(), MAX_TOOL_USE_HINT_SESSIONS);

    // A session already holding a window does not trip the bound.
    let existing = sessions[0];
    windows.claim(existing, "read_file", true);
    assert_eq!(
        windows.entry_count(),
        MAX_TOOL_USE_HINT_SESSIONS,
        "an existing session must not clear the map"
    );

    // A brand-new session at the ceiling clears it wholesale instead of
    // growing the map past the ceiling.
    let fresh = uuid::Uuid::new_v4();
    assert!(windows.claim(fresh, "bash", true));
    assert_eq!(windows.entry_count(), 1, "cleared wholesale, not grown");
    assert!(
        windows.holds(fresh),
        "the claiming session keeps its window"
    );
}

// ── #1180: the query carries the call's own words ──

#[test]
fn bash_query_carries_the_command_words() {
    let args = serde_json::json!({ "command": "git rebase -i HEAD~3" });
    let q = query_words("bash", &args);
    assert!(
        q.contains("git"),
        "the command word must reach the query: {q}"
    );
    assert!(
        q.contains("rebase"),
        "the subcommand must reach the query: {q}"
    );
    // The walk STOPS at the flag, so what follows it never contributes.
    assert!(!q.contains("HEAD"), "a flag must stop the walk: {q}");
    assert!(
        q.ends_with("usage"),
        "the shape stays `<tool> <words> usage`: {q}"
    );
}

#[test]
fn bash_query_stops_at_a_variable_assignment() {
    // An assignment is the shape a secret arrives in, and it must stop the
    // walk before any of it can reach the query.
    let args = serde_json::json!({ "command": "GITHUB_TOKEN=ghp_abcdef123456 gh api user" });
    let q = query_words("bash", &args);
    assert!(
        !q.contains("ghp"),
        "a secret must never reach the query: {q}"
    );
    assert!(
        !q.contains("GITHUB_TOKEN"),
        "the assignment must stop the walk: {q}"
    );
    assert_eq!(
        q, "bash usage",
        "nothing word-shaped survives, so it degrades: {q}"
    );
}

#[test]
fn secret_shaped_arguments_never_reach_the_query() {
    // Word-shaped, so it passes the token rules — redaction is the only guard
    // left, which is why it is mandatory rather than best effort.
    // The fixture is deliberately SHORT enough to pass `is_query_word` and
    // word-shaped enough to pass the character class, so redaction is the only
    // thing standing between it and the query. A longer or more punctuated
    // secret would be rejected by the token rules instead, and this leg would
    // pass without exercising redaction at all.
    const SECRET: &str = "ghp_abcdefghij0123456789";
    assert!(
        is_query_word(SECRET),
        "fixture must survive the token rules, or this test proves nothing"
    );
    let args = serde_json::json!({ "token": SECRET });
    let q = query_words("read_file", &args);
    assert!(!q.contains(SECRET), "raw secret leaked into the query: {q}");
    assert!(q.contains("read_file"), "the tool name survives: {q}");
}

#[test]
fn a_path_argument_does_not_contribute_a_word() {
    let args = serde_json::json!({ "path": "/root/oc-work/x/src/main.rs" });
    let q = query_words("read_file", &args);
    assert_eq!(q, "read_file usage", "a path is not a query word: {q}");
}

#[test]
fn a_plain_argument_does_contribute_its_word() {
    let args = serde_json::json!({ "name": "MEMORY.md" });
    let q = query_words("load_brain_file", &args);
    assert!(
        q.contains("MEMORY.md"),
        "a word-shaped argument is kept: {q}"
    );
}

// ── #1180: the snippet is a whole section, not a character window ──

#[test]
fn brain_snippet_returns_a_complete_section() {
    let body = "\
# Other rules

Unrelated guidance about nothing in particular.

# Bash usage

When running a shell command, prefer the non-interactive form and pass flags
explicitly, because a bare REPL will hang the harness.

# Another section

More unrelated text here.
";
    let snippet = crate::memory::search::brain_snippet(body, "\"bash\"");
    assert!(
        snippet.trim_start().starts_with('#'),
        "a whole section starts at its heading, not mid-sentence: {snippet:?}"
    );
    assert!(
        snippet.contains("# Bash usage"),
        "the matching heading is carried: {snippet:?}"
    );
    assert!(
        !snippet.contains("# Other rules"),
        "the non-matching sections stay out: {snippet:?}"
    );
}

#[test]
fn brain_snippet_caps_at_a_line_boundary() {
    // One section whose body runs past the cap: the cut must land on a line
    // break, never mid-word.
    let mut body = String::from("# Long rule\n");
    for i in 0..200 {
        body.push_str(&format!("line {i} of a long rule body\n"));
    }
    let snippet = crate::memory::search::brain_snippet(&body, "\"long\"");
    assert!(
        snippet.chars().count() <= crate::memory::search::BRAIN_SNIPPET_CHARS + 4,
        "the cap holds (plus the marker): {} chars",
        snippet.chars().count()
    );
    let without_marker = snippet.trim_end_matches('…').trim_end();
    let last = without_marker.lines().last().unwrap_or_default();
    assert!(
        last.starts_with("line ") || last.starts_with('#'),
        "the cut landed on a whole line, not mid-word: {last:?}"
    );
}

#[test]
fn a_heading_less_file_is_capped_not_dumped_whole() {
    // No heading means ONE section spanning the whole document. It must still
    // be capped, or a "snippet" hands back the entire file.
    let body = "Plain text with no headings at all. ".repeat(400);
    let snippet = crate::memory::search::brain_snippet(&body, "\"plain\"");
    assert!(
        snippet.chars().count() <= crate::memory::search::BRAIN_SNIPPET_CHARS + 2,
        "the cap applies to a heading-less file too: {} chars",
        snippet.chars().count()
    );
}

#[test]
fn a_miss_query_is_capped_and_redacted() {
    // The miss path used to pass the whole error string into FTS. An error can
    // run to kilobytes, and none of that belongs in a search query (#1180).
    let long_error = "Error: schema validation failed ".repeat(200);
    let q = query_for_error("telegram_send", &long_error);
    assert!(
        q.chars().count() < 80,
        "the miss query stays bounded, got {} chars: {q}",
        q.chars().count()
    );
    assert!(
        q.starts_with("telegram_send"),
        "the tool name always leads: {q}"
    );

    // The secret is FIRST, so it sits inside the three tokens that survive the
    // cap. Anywhere later and the cap would exclude it, and this leg would pass
    // without redaction ever being consulted.
    let leaky = "ghp_abcdefghij0123456789 rejected by the provider";
    let q2 = query_for_error("http_request", &leaky);
    assert!(
        !q2.contains("ghp_abcdefghij0123456789"),
        "a secret in an error must never reach the query: {q2}"
    );
    assert!(
        q2.contains("http_request"),
        "the tool name still leads: {q2}"
    );
}
