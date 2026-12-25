//! Regression for #1304: a stripped row's tool-call index must never read as
//! the assistant's own voice.
//!
//! Before this fix `clean_rows_for_llm` stripped the `<!-- tools-v2: [...] -->`
//! ledger from an assistant row and APPENDED the plain-text call index to that
//! same assistant message's content. The model read it as its own prior voice
//! and continued the format: session row 73428 (37,815 chars) carried the real
//! answer, then 7 `- bash: ... → failed/ok` lines, the last truncated
//! mid-command when the repetition detector killed the stream at 3,666 bytes,
//! and the delivered Telegram message shipped those lines verbatim.
//!
//! Three layers:
//! 1. the index is emitted as a SEPARATE synthetic user-role note row opened
//!    with `TOOL_INDEX_SENTINEL`, never appended to the assistant row;
//! 2. the sentinel row is never re-persisted (the no-summary truncation path
//!    writes every non-marker row of `context.messages` back to the DB);
//! 3. an outbound guard (`strip_trailing_tool_index`, called from
//!    `strip_llm_artifacts`) drops a TRAILING index block from delivered text,
//!    footer-optional — the reproduced incident had no footer.

use chrono::Utc;
use uuid::Uuid;

use crate::brain::agent::service::context_rows::{
    TOOL_INDEX_SENTINEL, clean_rows_for_llm, is_tool_index_note,
};
use crate::db::models::Message as DbMessage;
use crate::utils::sanitize::{strip_llm_artifacts, strip_trailing_tool_index};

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

/// A v2 ledger carrying `entry` (repeated `n` times).
fn ledger_of(entry: &str, n: usize) -> String {
    format!(
        "<!-- tools-v2: [{}] -->",
        std::iter::repeat_n(entry, n).collect::<Vec<_>>().join(",")
    )
}

const OK_ENTRY: &str = r#"{"d":"bash: cargo test --all-features","s":true,"o":"running 8300 tests ... test result: ok","p":"/tmp/opencrabs/spill/tool_output/abc123.txt"}"#;
const FAILED_ENTRY: &str =
    r#"{"d":"bash: git push origin fix/1304","s":false,"o":"fatal: could not read"}"#;

// ─── 1. the index stops living in assistant voice ────────────────────

#[test]
fn the_tool_index_is_a_separate_user_note_not_the_assistants_own_text() {
    let ledger = format!("<!-- tools-v2: [{OK_ENTRY},{FAILED_ENTRY}] -->");
    let mut rows = vec![row(
        "assistant",
        &format!("Here is the answer: [report](docs/report.md).\n\n{ledger}"),
    )];

    clean_rows_for_llm(&mut rows, false);

    // No assistant-role row carries an index line.
    for msg in rows.iter().filter(|m| m.role == "assistant") {
        assert!(
            !msg.content.contains(" → ok") && !msg.content.contains(" → failed"),
            "an assistant row must not read as its own call index: {}",
            msg.content
        );
        assert!(
            !msg.content.lines().any(|l| l.starts_with("- ")),
            "an assistant row carries no `- ` index line: {}",
            msg.content
        );
    }

    // A separate user-role note carries the same index text, marked by the
    // sentinel.
    let note = rows
        .iter()
        .find(|m| m.role == "user" && is_tool_index_note(&m.content))
        .expect("a synthetic user-role tool-index note row exists");
    assert!(
        note.content.starts_with(TOOL_INDEX_SENTINEL),
        "the note opens with the sentinel: {:?}",
        note.content
    );
    assert!(
        note.content
            .contains("- bash: cargo test --all-features → ok"),
        "the note names the call and its outcome: {}",
        note.content
    );
    assert!(
        note.content
            .contains("- bash: git push origin fix/1304 → failed"),
        "and the failed call: {}",
        note.content
    );
    assert!(
        note.content
            .contains("[tool outputs omitted from this message"),
        "the note carries its closing line: {}",
        note.content
    );
    assert!(
        rows[0].content.contains("Here is the answer:"),
        "the assistant keeps the real answer: {}",
        rows[0].content
    );
    assert!(
        !rows[0].content.contains("tools-v2"),
        "the ledger is gone from the assistant row: {}",
        rows[0].content
    );
}

// ─── 2. the incident shape, footer-optional ──────────────────────────

#[test]
fn the_incident_shape_trailing_three_line_run_without_a_footer_is_dropped() {
    let answer = "Full report: [2026-12-24-sber-payments.md](docs/2026-12-24-sber-payments.md)";
    let text = format!(
        "{answer}\n\n\
         - bash: cd /root/client-data && python3 - <<'PY' → ok {p}\n\
         - bash: grep -n sber payments.md → failed\n\
         - bash: cd /root/client-data/credentials && python3 - <<'PY'",
        p = "/tmp/opencrabs/spill/tool_output/abc123.txt"
    );

    assert_eq!(
        strip_trailing_tool_index(&text),
        answer,
        "the trailing run — including the truncated last line with no arrow — \
         and the blank separator it leaves must be gone"
    );
}

#[test]
fn strip_llm_artifacts_inherits_the_trailing_index_guard() {
    let answer = "Delivery finished.";
    let text =
        format!("{answer}\n\n- bash: ls → ok\n- bash: cat missing.txt → failed\n- bash: make");
    assert_eq!(
        strip_llm_artifacts(&text),
        answer,
        "the outbound guard runs inside strip_llm_artifacts, so every delivery path inherits it"
    );
}

// ─── 3. negatives preserved ─────────────────────────────────────────

#[test]
fn ordinary_bullet_list_without_outcome_arrows_survives() {
    let text = "Things to check:\n- alpha\n- beta\n- gamma";
    assert_eq!(strip_trailing_tool_index(text), text);
}

#[test]
fn prose_containing_an_arrow_survives() {
    let text = "The arrow → sits in prose, mid-paragraph.\nAnd here is more prose.";
    assert_eq!(strip_trailing_tool_index(text), text);
}

#[test]
fn a_lone_dash_item_with_no_footer_and_no_run_survives() {
    let text = "One result:\n- item → done";
    assert_eq!(
        strip_trailing_tool_index(text),
        text,
        "a single `- item → done` with no footer is not a call index"
    );
}

#[test]
fn a_mid_text_outcome_line_followed_by_prose_survives() {
    let text = "Intro prose.\n- a → ok\nstill prose here, so nothing trailing.";
    assert_eq!(
        strip_trailing_tool_index(text),
        text,
        "only a TRAILING run is touched"
    );
}

// ─── 4. footer-present arm ──────────────────────────────────────────

#[test]
fn footer_present_with_a_single_entry_line_is_dropped() {
    let answer = "Answer only.";
    let text = format!(
        "{answer}\n\n- bash: ls → ok\n[tool outputs omitted from this message — listed 1 of 1 calls; spill files are temporary and may have been pruned, so re-run a call whose path is gone]"
    );
    assert_eq!(strip_trailing_tool_index(&text), answer);
}

// ─── 5. the sentinel predicate ──────────────────────────────────────

#[test]
fn is_tool_index_note_matches_the_sentinel_and_nothing_else() {
    let note = format!("{TOOL_INDEX_SENTINEL}- bash → ok\n[tool outputs omitted]");
    assert!(is_tool_index_note(&note));
    assert!(!is_tool_index_note("please fix the build"));
    assert!(
        !is_tool_index_note("- bash → ok"),
        "an unmarked line is not a synthetic note"
    );
}

#[test]
fn strip_llm_artifacts_removes_the_sentinel_line_itself() {
    let text = format!("{TOOL_INDEX_SENTINEL}please fix the build");
    assert_eq!(strip_llm_artifacts(&text), "please fix the build");
}

// ─── 6. the synthetic row is never re-persisted ─────────────────────

#[test]
fn repersist_skips_the_sentinel_row_on_the_predicate() {
    // `repersist_context_tail_after_marker` writes every non-marker row of
    // `context.messages` back to the DB on a no-summary truncation cut, so the
    // sentinel row must be excluded by the same predicate.
    let note = format!("{TOOL_INDEX_SENTINEL}- bash → ok");
    assert!(
        is_tool_index_note(&note),
        "the predicate the repersist loop calls must exclude the note"
    );
    assert!(!is_tool_index_note("a real user message"));
    assert!(!is_tool_index_note(""));

    // Positive control on the wiring: the skip is in the repersist loop.
    const SRC: &str = include_str!("../brain/agent/service/compaction_persist.rs");
    let call = SRC
        .find("is_tool_index_note(&content)")
        .expect("repersist_context_tail_after_marker skips the tool-index note");
    let window = &SRC[call..call + 200];
    assert!(
        window.contains("continue;"),
        "the sentinel check must skip (continue) before create_message: {window}"
    );
}

/// Positive control: `clean_rows_for_llm` really inserts a row rather than
/// appending to the assistant, and only after the assistant row it describes.
#[test]
fn the_index_row_lands_immediately_after_its_assistant_row() {
    let ledger = ledger_of(OK_ENTRY, 1);
    let mut rows = vec![
        row("user", "run the suite"),
        row("assistant", &format!("Answer.\n\n{ledger}")),
        row("user", "next question"),
    ];

    clean_rows_for_llm(&mut rows, false);

    assert_eq!(rows.len(), 4, "one synthetic note row was inserted");
    assert_eq!(rows[0].role, "user");
    assert_eq!(rows[1].role, "assistant");
    assert_eq!(rows[2].role, "user");
    assert!(is_tool_index_note(&rows[2].content));
    assert_eq!(rows[3].content, "next question");
    assert!(!rows[1].content.contains("→"));
}
