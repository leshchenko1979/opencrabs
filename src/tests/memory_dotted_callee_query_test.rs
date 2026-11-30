//! Path-qualified callee queries (#1091).
//!
//! The graph stores a symbol EITHER bare (`clone`) or path-qualified
//! (`importlib.util.spec_from_loader`, `super::embedding::run_api_backfill`,
//! `Vec::new`), and Python's extractor keeps a module path whole by design
//! (#1073). The query parser, though, captured a single identifier, so
//! `who calls a.b.c` handed the lookup the string `a` and returned nothing.
//! #1071 taught the LOOKUP to reach a qualified edge from a bare name and left
//! the PARSER truncating the qualified name before the lookup ran.
//!
//! These tests pin both halves of the fix at the seam that broke — the query
//! text goes through `detect_structural_query` and the captured symbol into
//! `search_symbol_graph`, exactly as `search_external` composes them — plus the
//! regression guard that bare queries are untouched.
//!
//! Graph-tier throughout, like the query layer it exercises.

#![cfg(feature = "code-graph")]

use crate::memory::db::Store;
use crate::memory::search::{detect_structural_query, search_symbol_graph};
use tempfile::TempDir;

fn store_with_edges(edges: &[(&str, &str, &str, usize)]) -> (TempDir, Store) {
    let temp = TempDir::new().unwrap();
    let store = Store::open(&temp.path().join("dotted-callees.db")).unwrap();
    store.ensure_symbol_tables().unwrap();
    for (caller, callee, file, line) in edges {
        store.insert_call_edge(caller, callee, file, *line).unwrap();
    }
    (temp, store)
}

/// Run a natural-language query the way `search_external` does: parse it, then
/// hand the (verb, symbol) pair to the graph. Asserting on either half alone
/// would have missed this defect — each half was individually "fine".
fn query(store: &Store, text: &str) -> Vec<String> {
    let (query_type, symbol) = detect_structural_query(text)
        .unwrap_or_else(|| panic!("{text:?} must parse as a structural query"));
    search_symbol_graph(store, &query_type, &symbol, 25, 0)
        .unwrap_or_else(|e| panic!("{text:?} must not error: {e}"))
        .into_iter()
        .map(|r| r.snippet)
        .collect()
}

/// (a) The reported symptom, end to end: a Python module path is captured
/// WHOLE and the qualified callee is addressable — both call sites come back.
#[test]
fn who_calls_dotted_python_path_returns_every_call_site() {
    let (_temp, store) = store_with_edges(&[
        (
            "load",
            "importlib.util.spec_from_loader",
            "tests/negctl-462-dispatch-receipt.py",
            107,
        ),
        (
            "dispatch",
            "importlib.util.spec_from_loader",
            "tests/pytest/tools/test_issue_dispatch.py",
            44,
        ),
    ]);

    // The parser half: before #1091 this captured "importlib".
    assert_eq!(
        detect_structural_query("who calls importlib.util.spec_from_loader"),
        Some((
            "calls".to_string(),
            "importlib.util.spec_from_loader".to_string()
        )),
        "the parser must keep every dotted segment, not just the first"
    );

    assert_eq!(
        query(&store, "who calls importlib.util.spec_from_loader"),
        vec![
            "dispatch calls importlib.util.spec_from_loader at line 44".to_string(),
            "load calls importlib.util.spec_from_loader at line 107".to_string(),
        ],
        "both call sites of the qualified callee must be returned"
    );
}

/// (b) Rust paths are equally addressable: `a::b::c` is captured whole and
/// resolves to the edges stored under that exact qualified name. #1091 is not
/// a Python-only defect — the identifier class truncated `::` too.
#[test]
fn who_calls_rust_path_returns_its_call_sites() {
    let (_temp, store) = store_with_edges(&[("run", "a::b::c", "src/lib.rs", 12)]);

    assert_eq!(
        detect_structural_query("who calls a::b::c"),
        Some(("calls".to_string(), "a::b::c".to_string())),
        "a `::` path must survive extraction intact"
    );

    assert_eq!(
        query(&store, "who calls a::b::c"),
        vec!["run calls a::b::c at line 12".to_string()],
        "the qualified Rust path must find its call site"
    );
}

/// (c) Regression guard: every bare query keeps the behaviour it had before
/// the widening — same verb, same symbol, same flat listing. A capture class
/// that grew a `*` is exactly the kind of change that can start swallowing
/// trailing prose, so the bare forms are asserted verbatim.
#[test]
fn bare_name_queries_are_unchanged() {
    let (_temp, store) = store_with_edges(&[
        ("handler", "clone", "src/basic.rs", 7),
        ("other", "clone", "src/basic.rs", 9),
    ]);

    assert_eq!(
        detect_structural_query("who calls clone"),
        Some(("calls".to_string(), "clone".to_string())),
        "bare `who calls` must not capture beyond the identifier"
    );
    assert_eq!(
        detect_structural_query("what does process_message call"),
        Some(("called_by".to_string(), "process_message".to_string())),
        "bare `called_by` must not capture beyond the identifier"
    );
    assert_eq!(
        detect_structural_query("where is process_message defined"),
        Some(("defined_in".to_string(), "process_message".to_string())),
        "bare `defined_in` must not capture beyond the identifier"
    );
    assert_eq!(
        detect_structural_query("who implements Drawable"),
        Some(("implements".to_string(), "drawable".to_string())),
        "bare `implements` must not capture beyond the identifier"
    );

    assert_eq!(
        query(&store, "who calls clone"),
        vec![
            "handler calls clone at line 7".to_string(),
            "other calls clone at line 9".to_string(),
        ],
        "bare-name listing stays flat and complete"
    );
}

/// (d) A qualified query whose bare tail is AMBIGUOUS still reports the
/// ambiguity instead of dead-ending: the graph stores `Vec::new` and
/// `Arc::new`, the query names neither whole, and the answer groups per stored
/// source rather than picking one or returning nothing.
#[test]
fn qualified_query_with_ambiguous_tail_reports_grouped_ambiguity() {
    let (_temp, store) = store_with_edges(&[
        ("make_vec", "Vec::new", "src/a.rs", 1),
        ("make_arc", "Arc::new", "src/b.rs", 2),
    ]);

    assert_eq!(
        query(&store, "who calls foo.bar.new"),
        vec![
            "Arc::new (1 callers via this name)".to_string(),
            "make_arc calls Arc::new at line 2".to_string(),
            "Vec::new (1 callers via this name)".to_string(),
            "make_vec calls Vec::new at line 1".to_string(),
        ],
        "an unresolvable qualified query must fall back to its tail and group \
         the ambiguous sources, not answer empty"
    );
}

/// (e) A qualified query against a graph that stores the BARE name resolves
/// through the tail — the Rust walk normalizes `store.insert_symbol(..)` to
/// `insert_symbol`, so the qualified spelling must still reach those edges.
#[test]
fn qualified_query_resolves_against_bare_stored_form() {
    let (_temp, store) = store_with_edges(&[("handler", "insert_symbol", "src/db.rs", 7)]);

    assert_eq!(
        query(&store, "who calls store.insert_symbol"),
        vec!["handler calls store.insert_symbol at line 7".to_string()],
        "a qualified query must reach a bare-stored edge through its tail"
    );
}

/// (f) The other three verbs accept a qualified name too, and NAMES the symbol
/// it actually resolved: `caller_symbol` and `symbol_name` hold bare names, so
/// echoing the path back would claim a match that never happened.
#[test]
fn qualified_query_resolves_through_tail_for_the_other_verbs() {
    let (_temp, store) = store_with_edges(&[
        ("handler", "Vec::new", "src/a.rs", 1),
        ("handler", "clone", "src/a.rs", 2),
    ]);
    store
        .insert_symbol("handler", "function", "src/a.rs", 0, 9)
        .unwrap();

    assert_eq!(
        detect_structural_query("what does store.impl.handler call"),
        Some(("called_by".to_string(), "store.impl.handler".to_string())),
        "`called_by` must capture a qualified caller whole"
    );
    assert_eq!(
        query(&store, "what does store.impl.handler call"),
        vec![
            "handler calls Vec::new at line 1".to_string(),
            "handler calls clone at line 2".to_string(),
        ],
        "callee listing must name the resolved caller and return both callees"
    );

    assert_eq!(
        detect_structural_query("where is store.impl.handler defined"),
        Some(("defined_in".to_string(), "store.impl.handler".to_string())),
        "`defined_in` must capture a qualified name whole"
    );
    assert_eq!(
        query(&store, "where is store.impl.handler defined"),
        vec!["function handler defined at lines 0-9".to_string()],
        "definition listing must name the resolved symbol"
    );
}

/// (g) `implements` captures a qualified name whole and resolves it through
/// the tail like the other verbs.
#[test]
fn qualified_implements_resolves_through_tail() {
    let (_temp, store) = store_with_edges(&[]);
    store
        .insert_symbol("bar", "trait", "src/bar.rs", 0, 5)
        .unwrap();

    assert_eq!(
        detect_structural_query("who implements foo.Bar"),
        Some(("implements".to_string(), "foo.bar".to_string())),
        "`implements` must capture a qualified name whole (lowercased as before)"
    );
    assert_eq!(
        query(&store, "who implements foo.Bar"),
        vec!["trait bar defined at lines 0-5".to_string()],
        "implements listing must name the resolved symbol"
    );
}

/// (h) A qualified query that matches nothing anywhere still answers empty —
/// the tail fallback must not manufacture a match.
#[test]
fn qualified_query_with_no_match_stays_empty() {
    let (_temp, store) = store_with_edges(&[("handler", "clone", "src/basic.rs", 7)]);

    assert!(
        query(&store, "who calls nowhere.at.all").is_empty(),
        "an unresolvable qualified caller query must not fabricate rows"
    );
    assert!(
        query(&store, "where is nowhere.at.all defined").is_empty(),
        "an unresolvable qualified definition query must not fabricate rows"
    );
    assert!(
        query(&store, "what does nowhere.at.all call").is_empty(),
        "an unresolvable qualified callee query must not fabricate rows"
    );
}
