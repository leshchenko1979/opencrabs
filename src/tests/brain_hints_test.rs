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

#[test]
fn empty_results_yield_none() {
    assert_eq!(format_hints(&[]), None);
}

#[test]
fn all_below_threshold_yield_none() {
    let results = vec![
        result("TOOLS.md", "telegram_send routing", 0.05),
        result("AGENTS.md", "github rules", 0.01),
    ];
    assert_eq!(format_hints(&results), None);
}

#[test]
fn relevant_results_yield_block() {
    let results = vec![result("TOOLS.md", "telegram_send is canonical", 0.9)];
    let block = format_hints(&results).expect("expected a hint block");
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
    let block = format_hints(&results).expect("expected a hint block");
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
    let block = format_hints(&results).expect("expected a hint block");
    assert!(block.contains("TOOLS.md"));
    assert!(block.contains("AGENTS.md"));
    assert!(!block.contains("CODE.md"));
}

#[test]
fn truncates_long_snippets() {
    let long = "y".repeat(600);
    let results = vec![result("TOOLS.md", &long, 0.9)];
    let block = format_hints(&results).expect("expected a hint block");
    let ys: usize = block.chars().filter(|c| *c == 'y').count();
    assert_eq!(ys, SNIPPET_CHARS);
}

#[test]
fn caps_whole_block() {
    let results = vec![
        result("TOOLS.md", &"a".repeat(500), 0.9),
        result("AGENTS.md", &"b".repeat(500), 0.8),
    ];
    let block = format_hints(&results).expect("expected a hint block");
    // Whole-block cap: MAX_HINT_CHARS plus the trailing ellipsis.
    assert!(block.chars().count() <= MAX_HINT_CHARS + 1);
}

#[test]
fn uses_file_name_not_full_path() {
    let results = vec![result("/home/u/.opencrabs/TOOLS.md", "routing", 0.9)];
    let block = format_hints(&results).expect("expected a hint block");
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
    assert_eq!(format_hints(&results), None);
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
