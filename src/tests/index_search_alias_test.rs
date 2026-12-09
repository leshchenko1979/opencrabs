//! The one-release `memory_search` → `index_search` alias (#1214).
//!
//! The tool was named after one of its corpora, and that name was a lie for
//! three of its four scopes: it searches code, docs and brain files as well as
//! past sessions. Renaming it is the cheap half. The expensive half is that the
//! old name is WRITTEN DOWN in places this repo does not own — saved cron
//! prompts, provider allowlists, skill text, a user's own AGENTS.md, and any
//! client that memorised the schema. A rename that breaks those is a rename
//! that loses capability silently: a cron job starts failing with "Tool not
//! found" weeks later, in a session nobody is watching.
//!
//! So the alias is a REGISTRY concern, not a second tool: `canonical_tool_name`
//! rewrites the name once, at the top of `execute`, and every lookup funnels
//! through it. There is no `LegacyMemorySearchTool` — two registered tools would
//! ship two schemas for one capability and the model would see the old name in
//! its prompt, which defeats the rename. These pins hold that shape:
//!
//! 1. the tool announces the canonical name and the old one is NOT registered;
//! 2. the alias resolves at every registry entry point (`get`, `has_tool`,
//!    `execute`), including the param-normalization table keyed by tool name;
//! 3. every legacy SCOPE spelling lands on the same corpus as its replacement,
//!    because scope names are written down in prompts too.

use crate::brain::tools::ToolRegistry;
use crate::brain::tools::index_search::{IndexSearchTool, SCOPES, canonical_scope};
use crate::brain::tools::registry::canonical_tool_name;
use crate::brain::tools::r#trait::Tool;
use serde_json::json;

/// The tool's own name is the canonical one, and the schema's enum is the
/// canonical scope set — no legacy spelling may linger in the enum, or the
/// model is offered a scope the tool silently remaps.
#[test]
fn the_tool_announces_the_canonical_name_and_scopes() {
    assert_eq!(IndexSearchTool.name(), "index_search");
    let want: &[&str] = &["history", "rules", "files", "all"];
    assert_eq!(SCOPES, want);

    let schema = IndexSearchTool.input_schema();
    let values: Vec<&str> = schema["properties"]["scope"]["enum"]
        .as_array()
        .expect("scope must be an enum")
        .iter()
        .map(|v| v.as_str().unwrap_or_default())
        .collect();
    assert_eq!(
        values.as_slice(),
        SCOPES,
        "the schema enum IS the canonical set"
    );
    assert_eq!(schema["properties"]["scope"]["default"], "history");
}

/// The legacy name resolves to the canonical tool at every entry point.
///
/// `execute` is the one that matters most: it is what a saved cron prompt hits
/// a release after the rename.
#[tokio::test]
async fn the_legacy_name_resolves_at_every_registry_entry_point() {
    let registry = ToolRegistry::new();
    registry.register(std::sync::Arc::new(IndexSearchTool));

    assert!(
        registry.get("index_search").is_some(),
        "the canonical name resolves"
    );
    assert!(
        registry.get("memory_search").is_some(),
        "the legacy name must resolve to the same tool, or saved prompts break"
    );
    assert!(registry.has_tool("memory_search"));
    assert!(
        !registry.list_tools().iter().any(|n| n == "memory_search"),
        "the legacy name must NOT be registered as a second tool: two schemas \
         for one capability puts the old name back in the prompt"
    );

    // Executing under the legacy name reaches the real tool. An empty query is
    // rejected by the tool itself, which proves the call arrived — a NotFound
    // would surface as an Err instead.
    let ctx = crate::brain::tools::ToolExecutionContext::new(uuid::Uuid::new_v4());
    let result = registry
        .execute("memory_search", json!({}), &ctx)
        .await
        .expect("the legacy name must resolve, not raise NotFound");
    assert!(!result.success, "empty query is refused by the tool");
    assert!(
        result
            .error
            .as_deref()
            .unwrap_or_default()
            .contains("query"),
        "the error must come from index_search's own validation, got {:?}",
        result.error
    );
}

/// `canonical_tool_name` is the single rewrite table. Every other name passes
/// through untouched — a rename of one tool must not quietly remap others.
#[test]
fn only_the_legacy_name_is_rewritten() {
    assert_eq!(canonical_tool_name("memory_search"), "index_search");
    assert_eq!(canonical_tool_name("index_search"), "index_search");
    for untouched in [
        "session_search",
        "channel_search",
        "web_search",
        "load_brain_file",
        "grep",
        "",
    ] {
        assert_eq!(
            canonical_tool_name(untouched),
            untouched,
            "unrelated name {untouched:?} must not be rewritten"
        );
    }
}

/// Every legacy scope spelling lands on the same corpus as its replacement.
///
/// Scope names are written into prompts, cron jobs and docs, so a rename that
/// only changed the enum would leave every one of them resolving to the
/// daily-log fallback — the silent-wrong-corpus failure #1020 was about.
#[test]
fn every_legacy_scope_spelling_lands_on_its_corpus() {
    for (requested, want) in [
        ("history", "history"),
        ("rules", "rules"),
        ("files", "files"),
        ("all", "all"),
        ("memory", "history"),
        ("brain", "rules"),
        ("external", "files"),
        ("", "history"),
        ("nonsense", "history"),
    ] {
        assert_eq!(
            canonical_scope(requested),
            want,
            "scope {requested:?} must resolve to {want:?}"
        );
    }
    // The legacy names must agree with their canonical spellings, corpus for
    // corpus — the property, stated without repeating the table.
    assert_eq!(canonical_scope("memory"), canonical_scope("history"));
    assert_eq!(canonical_scope("brain"), canonical_scope("rules"));
    assert_eq!(canonical_scope("external"), canonical_scope("files"));
}

/// The description names every scope and says which question each answers,
/// and it must not advertise the legacy spellings as first-class: the model
/// reads this text, not the enum.
#[test]
fn the_description_documents_the_canonical_scopes() {
    let d = IndexSearchTool.description();
    let lower = d.to_lowercase();
    for scope in SCOPES {
        assert!(
            lower.contains(&format!("\"{scope}\"")),
            "description must name the {scope:?} scope in quotes: {lower}"
        );
    }
    assert!(
        lower.contains("code symbol graph"),
        "description must lead with the mechanism that makes the name honest"
    );
    assert!(
        lower.contains("legacy"),
        "description must say the old spellings still work, so a model reading \
         a stale prompt knows they are not a mistake"
    );
}
