//! `index_search` must be able to search brain files, not only daily logs
//! (#1020).
//!
//! `search_brain` existed, was used internally by `brain/hints.rs`, and was not
//! reachable by the agent. So "does a rule about this already exist" went
//! through the daily-log corpus, where 158 notes outrank nine brain files and
//! reuse the same words for unrelated things. Measured on a live index, the
//! agent-reachable path found the target rule on 2 of 5 phrasings; the same
//! queries scoped to brain files found it 5 of 5, for the same payload.
//!
//! The failure was silent — three confident irrelevant hits rather than none —
//! which is what made it expensive: an agent checking before appending a rule
//! reads "nothing similar" and writes the duplicate (#1017).
//!
//! A third search tool would have been the wrong fix; every tool schema is paid
//! for in context on every request. These pin the scope contract on the tool
//! that already exists.

use crate::brain::tools::index_search::IndexSearchTool;
use crate::brain::tools::r#trait::Tool;

/// All four corpora must be declared, so the model can pick one.
///
/// #1214 renamed the scopes to name the CORPUS rather than the store:
/// `memory` → `history`, `brain` → `rules`, `external` → `files`. The enum is
/// exactly this set — a stale spelling must not linger here, or the schema
/// advertises a scope the tool would silently remap.
#[test]
fn the_schema_offers_all_four_scopes() {
    let schema = IndexSearchTool.input_schema();
    let scope = &schema["properties"]["scope"];
    let values: Vec<String> = scope["enum"]
        .as_array()
        .expect("scope must be an enum")
        .iter()
        .map(|v| v.as_str().unwrap_or_default().to_string())
        .collect();
    assert_eq!(
        values,
        vec![
            "history".to_string(),
            "rules".to_string(),
            "files".to_string(),
            "all".to_string()
        ],
        "the enum is the canonical set, in schema order"
    );
}

/// The default must stay the daily-log corpus, or every existing caller
/// silently changes corpus. Only the intent WORD moved (`memory` → `history`);
/// the corpus behind it did not.
#[test]
fn the_default_scope_is_the_daily_log_corpus() {
    let schema = IndexSearchTool.input_schema();
    assert_eq!(schema["properties"]["scope"]["default"], "history");
    assert!(
        !schema["required"]
            .as_array()
            .expect("required list")
            .iter()
            .any(|v| v == "scope"),
        "scope must stay optional"
    );
}

/// The description must say which scope answers which question.
///
/// Picking the wrong corpus is the failure this issue is about, and the model
/// only has the description to go on.
#[test]
fn the_description_routes_rules_to_the_rules_scope() {
    let d = IndexSearchTool.description().to_lowercase();
    assert!(
        d.contains("brain"),
        "must say brain files are what `rules` covers"
    );
    assert!(
        d.contains("rules"),
        "must name the `rules` scope that answers the rule question"
    );
    assert!(
        d.contains("rule"),
        "must say the rules scope is where rules live"
    );
    assert!(
        d.contains("load_brain_file"),
        "must point at the tool that reads a full section once a hit locates it"
    );
}

/// The legacy spellings keep working for one release (#1214): saved cron
/// prompts, provider allowlists and skill text all still say `memory` /
/// `brain` / `external`. Every one of them must land on the same corpus as its
/// canonical replacement — the mapping is the whole compatibility story, so it
/// is pinned exhaustively rather than sampled.
#[test]
fn legacy_scope_spellings_map_to_the_same_corpus() {
    use crate::brain::tools::index_search::canonical_scope;
    for (requested, want) in [
        // Canonical names are idempotent.
        ("history", "history"),
        ("rules", "rules"),
        ("files", "files"),
        ("all", "all"),
        // One-release legacy spellings.
        ("memory", "history"),
        ("brain", "rules"),
        ("external", "files"),
        // An unrecognised value falls back to the daily-log corpus, which is
        // what the historical `_` arm did.
        ("", "history"),
        ("nonsense", "history"),
    ] {
        assert_eq!(
            canonical_scope(requested),
            want,
            "scope {requested:?} must resolve to {want:?}"
        );
    }
}
