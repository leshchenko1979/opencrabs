//! #1190: the compaction continuation's session-context store stamp.
//!
//! The store (`agents/session/context_<session-uuid>.json`) is keyed by the
//! session id, which a compaction does NOT change — so the file survives a
//! compaction. Before #1190 nothing re-surfaced it: no production code outside
//! the `session_context` tool read the store, so it was write-only and the
//! agent could not know what it still held. The continuation prompt now carries
//! a fixed-size, count-only receipt pointing back at it.
//!
//! Fixtures are synthetic and carry no user identifiers.

use crate::brain::agent::service::compaction_prompts::context_store_stamp;
use crate::brain::agent::service::prompt_file::{CompactionPrompts, DEFAULT_PROMPT_TOML};
use crate::brain::tools::context::summary_counts;
use crate::config::profile::with_home_override;
use std::path::Path;

/// A store object shaped exactly as `ContextStore` deserialises: the private
/// `decisions`/`variables` fields cannot be set from this module, so the JSON
/// is built by hand. `facts`/`decisions` carry `#[serde(default)]`, so they
/// may be omitted, but every one of the fields below is what the real tool
/// writes.
fn store_json(session_id: &str, facts: &[&str], decisions: &[&str], variables: &[&str]) -> String {
    let vars: Vec<String> = variables
        .iter()
        .map(|k| {
            // `description` is an `Option` with NO `#[serde(default)]`, so it
            // must be PRESENT (null) or deserialisation fails on a missing
            // field — mirroring what the real tool writes.
            format!(
                "\"{k}\":{{\"key\":\"{k}\",\"value\":1,\
                 \"created_at\":\"2026-01-01T00:00:00Z\",\
                 \"updated_at\":\"2026-01-01T00:00:00Z\",\
                 \"description\":null,\"tags\":[]}}"
            )
        })
        .collect();
    let facts: Vec<String> = facts.iter().map(|f| format!("\"{f}\"")).collect();
    let decisions: Vec<String> = decisions.iter().map(|d| format!("\"{d}\"")).collect();
    format!(
        "{{\"session_id\":\"{session_id}\",\"variables\":{{{}}},\
         \"facts\":[{}],\"decisions\":[{}],\
         \"created_at\":\"2026-01-01T00:00:00Z\",\
         \"updated_at\":\"2026-01-01T00:00:00Z\"}}",
        vars.join(","),
        facts.join(","),
        decisions.join(",")
    )
}

/// Write `body` as the store for `session_id` under `home`, then read the
/// counts back through the same override — never the live profile home.
fn counts_under(home: &Path, session_id: &str, body: &str) -> (usize, usize, usize) {
    let store_dir = home.join("agents").join("session");
    std::fs::create_dir_all(&store_dir).expect("mkdir session dir");
    std::fs::write(store_dir.join(format!("context_{session_id}.json")), body).expect("write");
    let owned = home.to_path_buf();
    with_home_override(owned, || summary_counts(session_id))
}

#[test]
fn summary_counts_reads_a_populated_store() {
    let dir = tempfile::tempdir().expect("tempdir");
    let session = "11111111-2222-3333-4444-555555555555";
    let body = store_json(
        session,
        &["fact one", "fact two"],
        &["decision one"],
        &["alpha", "beta", "gamma"],
    );

    let got = counts_under(dir.path(), session, &body);
    assert_eq!(got, (2, 1, 3), "facts, decisions, variables counts");
}

#[test]
fn summary_counts_absent_file_is_all_zero() {
    let dir = tempfile::tempdir().expect("tempdir");
    // Nothing written: an unknown uuid must read as an empty store, never an
    // error — this rides the compaction path and cannot fail a compaction.
    let owned = dir.path().to_path_buf();
    let got = with_home_override(owned, || {
        summary_counts("99999999-8888-7777-6666-555555555555")
    });
    assert_eq!(got, (0, 0, 0));
}

#[test]
fn summary_counts_unparseable_file_is_all_zero() {
    // The read must fail OPEN: a truncated or corrupt store degrades to zero
    // counts rather than propagating an error into the compaction path.
    let dir = tempfile::tempdir().expect("tempdir");
    let got = counts_under(
        dir.path(),
        "aaaabbbb-cccc-dddd-eeee-ffff00001111",
        "{ this is not json",
    );
    assert_eq!(got, (0, 0, 0));
}

#[test]
fn empty_store_produces_no_stamp() {
    let prompts = CompactionPrompts::compiled_default();

    assert_eq!(
        context_store_stamp(&prompts, 0, 0, 0),
        "",
        "an all-zero store must add ZERO tokens to the continuation prompt"
    );

    let populated = context_store_stamp(&prompts, 2, 1, 3);
    assert!(
        !populated.is_empty(),
        "a populated store must produce a stamp"
    );
    // Exact phrases, not bare digits: the three counts must land on the RIGHT
    // placeholders, so a swapped facts/variables mapping fails here.
    assert!(
        populated.contains("2 fact(s)"),
        "facts count missing or misplaced: {populated}"
    );
    assert!(
        populated.contains("1 decision(s)"),
        "decisions count missing or misplaced: {populated}"
    );
    assert!(
        populated.contains("3 variable(s)"),
        "variables count missing or misplaced: {populated}"
    );
    assert!(
        populated.contains("SESSION CONTEXT STORE"),
        "the stamp must name the store so the model knows where to look: {populated}"
    );
    assert!(
        populated.contains("session_context"),
        "the stamp must name the tool that re-reads it: {populated}"
    );
    // Counts only, never content: the prompt must not grow with the store.
    assert!(
        !populated.contains("fact one"),
        "the stamp must not carry store CONTENT: {populated}"
    );
}

#[test]
fn an_old_override_without_the_new_key_still_parses() {
    // Regression guard for `#[serde(default)]` on
    // `SharedSuffixes::context_store_stamp`. `SharedSuffixes` is
    // `deny_unknown_fields` with no other defaults, so WITHOUT the attribute a
    // profile override written before #1190 (which omits the key) fails to
    // parse and `load` falls back WHOLESALE to the compiled-in default —
    // silently discarding the operator's customisations. With the attribute the
    // override is accepted and the stamp renders empty.
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::create_dir_all(dir.path().join("prompts")).expect("mkdir");

    // The compiled-in default minus the new key == a pre-#1190 override.
    let legacy: String = DEFAULT_PROMPT_TOML
        .lines()
        .filter(|line| !line.starts_with("context_store_stamp ="))
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        !legacy.contains("context_store_stamp"),
        "fixture must actually omit the key"
    );

    std::fs::write(dir.path().join("prompts/compaction.toml"), legacy).expect("write");

    let prompts = CompactionPrompts::load(dir.path());
    assert_eq!(
        prompts.source(),
        "file",
        "a pre-#1190 override must be ACCEPTED, not silently replaced by the default"
    );
    assert_eq!(
        context_store_stamp(&prompts, 2, 1, 3),
        "",
        "an override without the key renders an empty stamp (the no-op)"
    );
}
