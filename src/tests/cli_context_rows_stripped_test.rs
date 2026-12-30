//! Regression for #1522: persisted ledgers and reasoning blocks are cleaned
//! from loaded rows for every provider, CLI providers included.
//!
//! A session at ~168K on an API provider jumped to ~705K on switching to
//! claude-cli and the first request was refused as too long. Both loaded
//! the same 85 rows after the compaction marker; the API path counted them
//! at 141K tokens, the CLI path at 679K. The loader stripped the
//! `<!-- tools-v2 -->` replay ledgers and `<!-- reasoning -->` blocks for
//! API providers only, under a comment claiming the CLI subprocess never
//! saw that content. The CLI prompt builder flattens every text block
//! verbatim, so it saw all of it: of 2.6M characters, 1.9M were ledgers and
//! 0.4M were reasoning.
//!
//! The strip is the WHOLE treatment (#1322): the plain-text call index that
//! used to be re-emitted for a cleaned row is gone, so nothing of the ledger
//! — not its JSON, not its output body, not a `- <call> → ok` line — survives
//! into context.

use chrono::Utc;
use uuid::Uuid;

use crate::brain::agent::service::context_rows::clean_rows_for_llm;
use crate::db::models::Message as DbMessage;

fn row(role: &str, content: &str, thinking: Option<&str>) -> DbMessage {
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
        thinking: thinking.map(String::from),
        duration_secs: None,
        resolved_model: None,
        // What a writer (or the heal) records for these bytes: since #1308 step 4
        // the cleaner asks `classify_row`, which reads this column ALONE.
        kind: crate::brain::agent::compaction_boundary::kind_of_legacy_parts(role, content)
            .map(|k| k.as_str().to_string()),
    }
}

/// An assistant row the way the tool loop persists it: a reasoning block,
/// the visible answer, and a replay ledger many times larger than both.
fn ledger_row() -> DbMessage {
    let ledger_entry = r#"{"d":"bash: cargo test --all-features","i":{"command":"cargo test"},"o":"running 8300 tests ... test result: ok"}"#;
    let ledger = format!(
        "<!-- tools-v2: [{}] -->",
        std::iter::repeat_n(ledger_entry, 40)
            .collect::<Vec<_>>()
            .join(",")
    );
    let reasoning = format!(
        "<!-- reasoning -->\n{}\n<!-- /reasoning -->\n\n",
        "The user wants the suite run before the edit lands. ".repeat(30)
    );
    row(
        "assistant",
        &format!("{reasoning}Suite green, landing the edit now.\n\n{ledger}"),
        None,
    )
}

fn visible(rows: &[DbMessage]) -> String {
    rows.iter()
        .map(|r| r.content.clone())
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn ledgers_and_reasoning_are_dropped_without_a_thinking_hoist() {
    let mut rows = vec![ledger_row()];

    clean_rows_for_llm(&mut rows, false);

    let text = visible(&rows);
    assert!(
        text.starts_with("Suite green, landing the edit now."),
        "the visible answer survives the clean: {text}"
    );
    assert!(
        !text.contains("\"o\":"),
        "the ledger's JSON is gone: {text}"
    );
    assert!(
        !text.contains("→") && !text.contains("- bash"),
        "no call index is minted back (#1322): {text}"
    );
    assert!(
        !text.contains("running 8300 tests"),
        "and the output body stays out of context: {text}"
    );
    assert_eq!(rows.len(), 1, "the clean never grows the row list");
    assert!(
        !rows.iter().any(|r| r.content.contains("tool-index")),
        "no synthetic note row is inserted"
    );
    assert!(
        rows[0].thinking.is_none(),
        "no hoist: the reasoning is gone, not moved"
    );
}

#[test]
fn a_thinking_hoist_keeps_the_reasoning_in_the_thinking_column() {
    let mut rows = vec![ledger_row()];

    clean_rows_for_llm(&mut rows, true);

    assert!(
        visible(&rows).starts_with("Suite green, landing the edit now."),
        "the visible answer survives the clean: {}",
        visible(&rows)
    );
    let thinking = rows[0].thinking.as_deref().expect("reasoning hoisted");
    assert!(thinking.starts_with("The user wants the suite run"));
    assert!(
        !thinking.contains("<!--"),
        "markers never reach the thinking column"
    );
}

#[test]
fn user_rows_and_plain_rows_pass_through_untouched() {
    let mut rows = vec![
        row("user", "please run the suite", None),
        row("assistant", "Running it.", Some("kept as is")),
    ];
    clean_rows_for_llm(&mut rows, false);
    assert_eq!(rows[0].content, "please run the suite");
    assert_eq!(rows[1].content, "Running it.");
    assert_eq!(rows[1].thinking.as_deref(), Some("kept as is"));
}

/// #767: the marker row KEEPS its banner through the clean.
///
/// `is_compaction_marker_msg` keys on that prefix, so stripping it here made a
/// reloaded session look as if it had never compacted: `last_marker_index()`
/// was `None` and #1649's delta scope silently reverted to `FullWindow`, so
/// every prior summary was re-derived and re-billed into the next one. The
/// in-memory apply path has always kept its banner, so the two now agree.
#[test]
fn the_marker_row_keeps_its_banner_through_the_clean() {
    let mut rows = vec![row(
        "user",
        "[CONTEXT COMPACTION marker line]\n\nThe summary body.",
        None,
    )];
    clean_rows_for_llm(&mut rows, false);
    assert!(
        rows[0].content.starts_with("[CONTEXT COMPACTION"),
        "the marker identity must survive the clean, got: {}",
        rows[0].content
    );
    assert!(rows[0].content.contains("The summary body."));
}

/// The echo-prevention the strip exists for (`0c0bf4126`) is aimed at a model
/// echoing the banner — an ASSISTANT row, never a marker — and still holds.
#[test]
fn an_assistant_row_echoing_the_banner_is_still_stripped() {
    let mut rows = vec![row(
        "assistant",
        "[CONTEXT COMPACTION — echoed by the model]\n\nand here is my summary",
        None,
    )];
    clean_rows_for_llm(&mut rows, false);
    assert_eq!(rows[0].content, "and here is my summary");
}

/// The loader cleans rows for every provider and hoists reasoning only for
/// API models that need it back as `reasoning_content`.
#[test]
fn the_loader_no_longer_exempts_cli_providers() {
    const SRC: &str = include_str!("../brain/agent/service/tool_loop.rs");
    assert!(
        !SRC.contains("CLI providers MUST keep markers"),
        "the exemption and its rationale are gone"
    );
    let call = SRC
        .find("context_rows::clean_rows_for_llm(&mut db_messages, hoist_thinking_on_reload)")
        .expect("the loader cleans through context_rows");
    let before = &SRC[call.saturating_sub(400)..call];
    assert!(
        before.contains("let hoist_thinking_on_reload = !is_cli_provider"),
        "a CLI provider gets no thinking hoist"
    );
}
