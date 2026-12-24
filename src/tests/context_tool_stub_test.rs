//! The tool-call stub that survives the reload strip (#1300).
//!
//! `strip_llm_artifacts` deletes a `<!-- tools-v2: [json] -->` ledger whole,
//! which took the only in-context record of what a row's tools did along
//! with the payload (#1522): a reloaded session knew the assistant had
//! answered, not that it had run anything. `clean_rows_for_llm` now leaves a
//! plain-text index of those calls — description, success, spill path — in
//! place of the ledger. Never ledger syntax, never JSON, never the `o`
//! payload: the echo-prevention behind `0c0bf4126` needs the artifact itself
//! to stay gone.

use chrono::Utc;
use uuid::Uuid;

use crate::brain::agent::service::context_rows::clean_rows_for_llm;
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
    assert!(
        out.starts_with("Turn-1 visible answer."),
        "the answer survives the clean: {out}"
    );
    assert_eq!(
        entry_lines(out).len(),
        8,
        "at most 8 entry lines out of 12 calls: {out}"
    );
    let stub: Vec<&str> = out.lines().skip_while(|l| !l.starts_with("- ")).collect();
    assert_eq!(stub.len(), 9, "8 entry lines plus 1 closing line: {out}");
    assert!(
        stub[8].contains("listed 8 of 12 calls"),
        "the closing line accounts for what it left out: {out}"
    );
    assert!(
        out.contains(&format!(
            "- bash: cargo test --all-features → failed · {SPILL_PATH}"
        )),
        "entry line names the call, its outcome and the spill file: {out}"
    );
    assert!(
        out.contains("spill files are temporary"),
        "and warns the spill may be gone: {out}"
    );
    // Nothing of the ledger, its JSON, or the payload survives.
    assert!(!out.contains("<!--"), "no comment syntax: {out}");
    assert!(!out.contains("\"o\":"), "no ledger JSON: {out}");
    assert!(
        !out.contains("running 8300 tests"),
        "the tool output itself must not come back: {out}"
    );
    assert!(!out.contains("tools-v2"), "no ledger syntax: {out}");
}

#[test]
fn entries_without_a_spill_path_carry_no_dangling_separator() {
    let ledger = ledger_of(r#"{"d":"bash","o":"ok"}"#, 2);
    let mut rows = vec![row("assistant", &format!("Done.\n\n{ledger}"))];

    clean_rows_for_llm(&mut rows, false);

    let out = &rows[0].content;
    assert_eq!(
        entry_lines(out),
        vec!["- bash → ok", "- bash → ok"],
        "no `p`, so no `·`: {out}"
    );
    assert!(!out.contains('·'), "no dangling separator: {out}");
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

    let out = &rows[0].content;
    assert!(
        !out.contains("tool outputs omitted"),
        "ledgers are written to assistant rows only: {out}"
    );
    assert!(
        !out.contains("cargo test --all-features"),
        "a quoted ledger is history text, not a call list: {out}"
    );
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
        !out.contains("tool outputs omitted"),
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
        !out.contains("tool outputs omitted"),
        "the stub reads v2 ledgers only: {out}"
    );
    assert!(out.contains("Done."), "the answer survives: {out}");
}

#[test]
fn a_row_that_was_only_a_ledger_keeps_the_stub_as_its_content() {
    let ledger = ledger_of(r#"{"d":"bash","o":"ok"}"#, 1);
    let mut rows = vec![row("assistant", &ledger)];

    clean_rows_for_llm(&mut rows, false);

    let out = &rows[0].content;
    assert!(
        out.starts_with("- bash → ok"),
        "the stub is the whole content, with no leading blank line: {out:?}"
    );
    assert_eq!(
        out.lines().count(),
        2,
        "one entry line and the closing line: {out:?}"
    );
}
