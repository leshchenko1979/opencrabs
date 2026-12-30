//! The tool-call stub that survives the reload strip (#1300, #1310).
//!
//! `strip_llm_artifacts` deletes a `<!-- tools-v2: [json] -->` ledger whole,
//! which took the only in-context record of what a row's tools did along
//! with the payload (#1522): a reloaded session knew the assistant had
//! answered, not that it had run anything. `clean_rows_for_llm` now leaves a
//! plain-text index of those calls — description, success and a TRUNCATED
//! output (#1310) — as a SEPARATE synthetic user-role note row right
//! after the assistant row it describes (#1304). Never in the assistant's own
//! content, never ledger syntax, never JSON, never the full `o` payload: the
//! echo-prevention behind `0c0bf4126` needs the artifact itself to stay gone,
//! and the index must not read as the assistant's own prior voice.
//!
//! Truncation is what makes the index worth its tokens: dropping `o` entirely
//! left 89% of calls with nothing recoverable (no `p`, no body), so the next
//! turn re-ran them to learn what a previous one had already found.

use chrono::Utc;
use uuid::Uuid;

use crate::brain::agent::service::context_rows::{clean_rows_for_llm, is_tool_index_note};
use crate::db::models::Message as DbMessage;

fn row(role: &str, content: &str) -> DbMessage {
    DbMessage {
        id: Uuid::new_v4(),
        session_id: Uuid::new_v4(),
        role: role.to_string(),
        content: content.to_string(),
        sequence: 0,
        created_at: Utc::now(),
        token_count: None,
        cost: None,
        input_tokens: None,
        cache_creation_tokens: None,
        cache_read_tokens: None,
        thinking: None,
        duration_secs: None,
        resolved_model: None,
        kind: None,
    }
}

/// A v2 ledger carrying `entry` repeated `n` times.
fn ledger_of(entry: &str, n: usize) -> String {
    format!(
        "<!-- tools-v2: [{}] -->",
        std::iter::repeat_n(entry, n).collect::<Vec<_>>().join(",")
    )
}

const SPILLED: &str = concat!(
    r#"{"d":"bash: cargo test --all-features","i":{"command":"cargo test"},"#,
    r#""s":false,"o":"running 8300 tests ... test result: ok","#,
    r#""p":"/tmp/opencrabs/spill/tool_output/abc123.txt"}"#
);

const SPILL_PATH: &str = "/tmp/opencrabs/spill/tool_output/abc123.txt";

/// Stub entry lines: everything the stub prefixes with `- `.
fn entry_lines(text: &str) -> Vec<&str> {
    text.lines().filter(|l| l.starts_with("- ")).collect()
}

#[test]
fn twelve_calls_render_eight_entry_lines_and_one_closing_line() {
    let ledger = ledger_of(SPILLED, 12);
    let mut rows = vec![row(
        "assistant",
        &format!("Turn-1 visible answer.\n\n{ledger}"),
    )];

    clean_rows_for_llm(&mut rows, false);

    let out = &rows[0].content;
    let note = &rows[1].content;
    assert_eq!(rows.len(), 2, "the index is its own row, not a suffix");
    assert_eq!(rows[1].role, "user", "the index rides a user-role note");
    assert!(is_tool_index_note(note), "and is marked by the sentinel");
    assert!(
        out.starts_with("Turn-1 visible answer."),
        "the answer survives the clean: {out}"
    );
    assert!(
        !out.contains("→") && !out.contains("- bash"),
        "the assistant row carries no index line: {out}"
    );
    assert_eq!(
        entry_lines(note).len(),
        8,
        "at most 8 entry lines out of 12 calls: {note}"
    );
    let stub: Vec<&str> = note.lines().skip_while(|l| !l.starts_with("- ")).collect();
    assert_eq!(stub.len(), 9, "8 entry lines plus 1 closing line: {note}");
    assert!(
        !note.contains("tools-v2"),
        "the note itself never quotes ledger syntax: {note}"
    );
    assert!(
        stub[8].contains("listed 8 of 12 calls"),
        "the closing line accounts for what it left out: {note}"
    );
    assert!(
        note.contains(&format!(
            "- bash: cargo test --all-features → failed :: running 8300 tests"
        )),
        "entry line names the call and its outcome, and carries no spill path (#1320): {note}"
    );
    assert!(
        !note.contains(SPILL_PATH),
        "the spill path is never rendered into context (#1320): {note}"
    );
    assert!(
        !note.contains('·'),
        "no separator, since no path is rendered (#1320): {note}"
    );
    assert!(
        !note.contains("spill files are temporary"),
        "and the footer no longer qualifies spill paths: {note}"
    );
    // Nothing of the ledger, its JSON, or the payload survives.
    assert!(
        !out.contains("<!--"),
        "no comment syntax in the answer row: {out}"
    );
    assert!(!out.contains("\"o\":"), "no ledger JSON: {out}");
    assert!(!note.contains("\"o\":"), "no ledger JSON: {note}");
    assert!(
        !out.contains("running 8300 tests"),
        "the tool output itself must not come back: {out}"
    );
    assert!(
        note.contains("running 8300 tests"),
        "but the body of it does, so a later turn can skip the call: {note}"
    );
    assert!(
        !note
            .lines()
            .any(|l| !l.starts_with("- ") && l.contains("running 8300 tests")),
        "and it rides the entry's own line, never a line of its own: {note}"
    );
    // This fixture's body is 36 chars — under `TOOL_STUB_OUTPUT_CHARS`, so it is
    // carried whole BY DESIGN; truncation is exercised by the 500-char test.
    assert!(!out.contains("tools-v2"), "no ledger syntax: {out}");
}

#[test]
fn no_entry_line_carries_a_separator_whether_or_not_a_path_was_spilled() {
    // #1320: the ledger's `p` is never rendered, so an entry line is
    // `- <desc> → <ok|failed> :: <output>` whether or not a spill happened.
    let plain = ledger_of(r#"{"d":"bash","o":"ok"}"#, 2);
    let spilled = ledger_of(SPILLED, 2);
    let mut rows = vec![
        row("assistant", &format!("Done.\n\n{plain}")),
        row("assistant", &format!("Done.\n\n{spilled}")),
    ];

    clean_rows_for_llm(&mut rows, false);

    assert_eq!(rows.len(), 4, "one note row per assistant ledger row");
    let plain_note = &rows[1].content;
    let spilled_note = &rows[3].content;

    assert_eq!(
        entry_lines(plain_note),
        vec!["- bash → ok :: ok", "- bash → ok :: ok"],
        "the body is truncated onto the entry line: {plain_note}"
    );
    assert!(!plain_note.contains('·'), "no separator: {plain_note}");
    assert_eq!(
        entry_lines(spilled_note),
        vec![
            "- bash: cargo test --all-features → failed :: running 8300 tests ... test result: ok",
            "- bash: cargo test --all-features → failed :: running 8300 tests ... test result: ok"
        ],
        "a spilled call renders exactly like an unspilled one: {spilled_note}"
    );
    assert!(
        !spilled_note.contains(SPILL_PATH) && !spilled_note.contains('·'),
        "the spill path and its separator are gone (#1320): {spilled_note}"
    );
}

#[test]
fn a_long_description_and_a_long_body_are_truncated_not_dropped() {
    let long_desc = "a".repeat(300);
    let long_body = "b".repeat(500);
    let entry = format!(r#"{{"d":"{long_desc}","s":true,"o":"{long_body}"}}"#);
    let mut rows = vec![row(
        "assistant",
        &format!("Done.\n\n{}", ledger_of(&entry, 1)),
    )];

    clean_rows_for_llm(&mut rows, false);

    let out = &rows[1].content;
    let entry_line = entry_lines(out)[0];
    assert!(
        entry_line.starts_with(&format!("- {}… → ok", "a".repeat(100))),
        "the description is cut to its cap and marked: {entry_line}"
    );
    assert!(
        entry_line.ends_with(&format!(" :: {}…", "b".repeat(160))),
        "the body is cut to its cap and marked: {entry_line}"
    );
    assert!(
        entry_line.chars().count() < 300,
        "so one entry cannot cost kilobytes: {} chars",
        entry_line.chars().count()
    );
}

#[test]
fn a_row_with_no_ledger_is_byte_identical() {
    let mut rows = vec![
        row("assistant", "Just prose, no ledger at all."),
        row("user", "and a follow-up question"),
    ];
    let before: Vec<String> = rows.iter().map(|r| r.content.clone()).collect();

    clean_rows_for_llm(&mut rows, false);

    let after: Vec<String> = rows.iter().map(|r| r.content.clone()).collect();
    assert_eq!(after, before, "a row with no ledger is untouched");
}

#[test]
fn a_user_row_quoting_a_ledger_gets_no_stub() {
    let ledger = ledger_of(SPILLED, 3);
    let mut rows = vec![row("user", &format!("Look at this:\n{ledger}"))];

    clean_rows_for_llm(&mut rows, false);

    {
        let out = &rows[0].content;
        assert!(
            !out.contains("tool outputs truncated"),
            "ledgers are written to assistant rows only: {out}"
        );
        assert!(
            !out.contains("cargo test --all-features"),
            "a quoted ledger is history text, not a call list: {out}"
        );
    }
}

#[test]
fn a_mid_line_quoted_opener_gets_no_stub() {
    let mut rows = vec![row(
        "assistant",
        "The log showed `<!-- tools-v2: [{\"d\":\"bash\",\"o\":\"ok\"}] -->` in prose.",
    )];

    clean_rows_for_llm(&mut rows, false);

    let out = &rows[0].content;
    assert!(
        !out.contains("tool outputs truncated"),
        "a quoted opener mid-sentence is text, not a ledger: {out}"
    );
    assert!(
        !out.contains("- bash"),
        "no entry line from a quoted opener: {out}"
    );
}

#[test]
fn a_v1_ledger_gets_no_stub() {
    let mut rows = vec![row("assistant", "Done.\n\n<!-- tools: bash | read -->")];

    clean_rows_for_llm(&mut rows, false);

    let out = &rows[0].content;
    assert!(
        !out.contains("tool outputs truncated"),
        "the stub reads v2 ledgers only: {out}"
    );
    assert!(out.contains("Done."), "the answer survives: {out}");
}

#[test]
fn a_row_that_was_only_a_ledger_leaves_an_empty_answer_and_a_note_row() {
    let ledger = ledger_of(r#"{"d":"bash","o":"ok"}"#, 1);
    let mut rows = vec![row("assistant", &ledger)];

    clean_rows_for_llm(&mut rows, false);

    assert_eq!(rows.len(), 2, "the index is a separate note row");
    assert_eq!(rows[0].role, "assistant");
    assert!(
        rows[0].content.trim().is_empty(),
        "the ledger-only assistant row has nothing left to say: {:?}",
        rows[0].content
    );
    let out = &rows[1].content;
    assert!(
        out.starts_with(crate::brain::agent::service::context_rows::TOOL_INDEX_SENTINEL),
        "the note opens with the sentinel: {out:?}"
    );
    assert!(
        out.contains("- bash → ok"),
        "and carries the stub entry: {out:?}"
    );
    assert_eq!(
        out.lines().filter(|l| l.starts_with("- ")).count(),
        1,
        "one entry line: {out:?}"
    );
    assert_eq!(
        out.lines().count(),
        3,
        "sentinel line, one entry line and the closing line: {out:?}"
    );
}
