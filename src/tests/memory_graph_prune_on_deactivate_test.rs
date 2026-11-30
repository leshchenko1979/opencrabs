//! A pruned file must stop answering graph queries (#1143).
//!
//! **The defect.** Pruning a document only flipped `documents.active = 0`. Its
//! `symbols` and `call_edges` rows stayed, and no graph query looked at
//! document liveness, so a file deleted from disk kept answering `who calls X`
//! and `where is X defined` — indefinitely, until (and unless) a `gc_orphans`
//! maintenance pass happened to run, which is skipped whenever the freelist is
//! over cap.
//!
//! Measured on the live ops store 2026-11-30: 60 inactive documents still had
//! graph rows, 618 orphaned symbols, 4,074 orphaned edges, and a direct
//! execution of `query_callers_of`'s own SQL returned a hit for a callee that
//! existed only in a deleted file.
//!
//! **Both halves are pinned here**, because either alone is insufficient:
//!
//! * the PRUNE leg deletes the rows as part of deactivation, in the same
//!   transaction as the `active = 0` update — so the garbage is gone, not
//!   merely hidden, and the next re-index of the same path starts from a clean
//!   slate; and
//! * the READERS filter dead paths — so a row that survived some future prune
//!   path that forgot to delete still cannot be served.
//!
//! The test drives the real sweep rather than calling `deactivate_document`
//! directly: the sweep's prune leg is the caller the issue is about, and a fix
//! that only holds when a test calls the store method in isolation would not
//! have caught this defect in the first place.

#![cfg(feature = "code-graph")]

use crate::memory::COLLECTION_EXTERNAL;
use crate::memory::db::Store;
use crate::memory::external::ResolvedRoot;
use crate::memory::external_sweep::sweep_external_with;
use glob::Pattern;
use tempfile::TempDir;

/// One file defining two functions and calling one from the other, so the
/// extractor writes BOTH a symbol row and a call edge for the same path.
const SAMPLE: &str = "fn alpha() {\n    beta();\n}\n\nfn beta() {}\n";

fn rs_root(path: &std::path::Path) -> ResolvedRoot {
    ResolvedRoot {
        root: path.to_path_buf(),
        pattern: Pattern::new("**/*.rs").unwrap(),
        // Explicit pattern entry: the glob is the whole contract (#1144).
        admits_source: false,
    }
}

fn rows_for(store: &Store, path: &str) -> (i64, i64, i64, i64) {
    let count = |sql: &str| -> i64 {
        store
            .conn()
            .query_row(sql, [path], |r| r.get(0))
            .expect("count query")
    };
    (
        count("SELECT COUNT(*) FROM symbols WHERE file_path = ?1"),
        count("SELECT COUNT(*) FROM call_edges WHERE file_path = ?1"),
        count("SELECT COUNT(*) FROM imports WHERE file_path = ?1"),
        count("SELECT COUNT(*) FROM graph_semantics WHERE file_path = ?1"),
    )
}

/// The issue's reproduction, end to end: index a file, delete it, sweep, and
/// assert the graph can no longer answer from it.
#[test]
fn a_deleted_file_stops_answering_who_calls_after_the_sweep_prunes_it() {
    let temp = TempDir::new().unwrap();
    // The store lives OUTSIDE the swept root: SQLite's own file churn must not
    // be able to bump the root's mtime and confuse the walk.
    let root = temp.path().join("root");
    std::fs::create_dir_all(&root).unwrap();
    let file = root.join("gone.rs");
    std::fs::write(&file, SAMPLE).unwrap();

    let store = Store::open(&temp.path().join("mem.db")).expect("store");
    store.ensure_symbol_tables().expect("ensure_symbol_tables");

    let roots = vec![rs_root(&root)];
    let excludes: Vec<Pattern> = vec![];

    // --- Pass 1: cold sweep indexes the file and its graph. ---
    let (r1, dirs1) = sweep_external_with(&store, &roots, &excludes, None);
    assert_eq!(r1.indexed, 1, "the cold pass indexes gone.rs: {r1:?}");
    let key = file.to_string_lossy().to_string();

    let (symbols, edges, _imports, stamp) = rows_for(&store, &key);
    assert!(
        symbols >= 2,
        "setup: alpha and beta are stored, got {symbols}"
    );
    assert!(edges >= 1, "setup: alpha -> beta is stored, got {edges}");
    assert_eq!(stamp, 1, "setup: the extractor stamped the file");

    // The positive control: while the file is live, the graph answers.
    let before = store.query_callers_of("beta").expect("query_callers_of");
    assert!(
        before
            .iter()
            .any(|(caller, file, _)| caller == "alpha" && file == &key),
        "setup: a live file answers who-calls, got {before:?}"
    );
    let before_defs = store
        .query_symbols_by_name("alpha")
        .expect("query_symbols_by_name");
    assert!(
        before_defs.iter().any(|(_, file, _, _)| file == &key),
        "setup: a live file answers where-is-defined, got {before_defs:?}"
    );

    // --- Delete the file and sweep again: the prune leg runs. ---
    std::fs::remove_file(&file).unwrap();
    let (r2, _dirs2) = sweep_external_with(&store, &roots, &excludes, Some(&dirs1));
    assert_eq!(r2.pruned, 1, "the sweep prunes the deleted file: {r2:?}");
    assert_eq!(r2.on_disk, 0, "nothing is left on disk");

    // The document row is deactivated, not deleted — that contract is
    // unchanged (#1069 relies on the row surviving).
    let active = store
        .find_active_document(COLLECTION_EXTERNAL, &key)
        .expect("find_active_document");
    assert!(active.is_none(), "the document is inactive after the prune");

    // --- The fix, half 1: the rows are GONE, not merely hidden. ---
    assert_eq!(
        rows_for(&store, &key),
        (0, 0, 0, 0),
        "pruning must delete the file's symbols, call edges, imports and \
         graph_semantics stamp — rows for a file that no longer exists are \
         garbage, not a cache"
    );

    // --- The fix, half 2: the queries return nothing for that symbol. ---
    assert!(
        store
            .query_callers_of("beta")
            .expect("query_callers_of")
            .is_empty(),
        "a deleted file must not answer who-calls"
    );
    assert!(
        store
            .query_callees_of("alpha")
            .expect("query_callees_of")
            .is_empty(),
        "a deleted file must not answer what-does-it-call"
    );
    assert!(
        store
            .query_symbols_by_name("alpha")
            .expect("query_symbols_by_name")
            .is_empty(),
        "a deleted file must not answer where-is-defined"
    );
    assert!(
        store
            .query_callers_of_qualified("beta")
            .expect("query_callers_of_qualified")
            .is_empty(),
        "the qualified fallback must not answer either"
    );
    assert!(
        store
            .query_transitive_callers("beta", 3)
            .expect("query_transitive_callers")
            .is_empty(),
        "the transitive impact walk must not answer either"
    );
}

/// The reader filter is a guard INDEPENDENT of the prune delete: a graph row
/// whose document is inactive must not be served even though the row is still
/// on disk.
///
/// This is the state every store in the fleet is in right now — 4,074 edges
/// behind inactive documents on the ops profile — and the state any future
/// prune path that forgets the delete would produce. The rows are inserted
/// directly, bypassing `deactivate_document`, precisely so the delete cannot
/// be what makes this pass.
#[test]
fn an_inactive_documents_rows_are_not_served_even_while_still_present() {
    let temp = TempDir::new().unwrap();
    let store = Store::open(&temp.path().join("mem.db")).expect("store");
    store.ensure_symbol_tables().expect("ensure_symbol_tables");

    const DEAD: &str = "/fixture/dead.rs";
    const LIVE: &str = "/fixture/live.rs";

    // A document row, deactivated by a plain UPDATE — the pre-fix prune leg,
    // reproduced verbatim. `documents.hash` is a foreign key into `content`
    // (PRAGMA foreign_keys = ON), so the content row has to exist first.
    store
        .insert_content("hash_dead", "dead body", "now")
        .expect("insert dead content");
    store
        .insert_document(COLLECTION_EXTERNAL, DEAD, "dead", "hash_dead", "now", "now")
        .expect("insert dead document");
    store
        .conn()
        .execute(
            "UPDATE documents SET active = 0 WHERE collection = ?1 AND path = ?2",
            [COLLECTION_EXTERNAL, DEAD],
        )
        .expect("deactivate without touching the graph");

    store
        .insert_symbol("ghost", "function", DEAD, 1, 2)
        .expect("insert dead symbol");
    store
        .insert_call_edge("caller_in_dead_file", "ghost", DEAD, 83)
        .expect("insert dead edge");

    // The rows really are still there — otherwise this test proves nothing.
    let (symbols, edges, _, _) = rows_for(&store, DEAD);
    assert_eq!((symbols, edges), (1, 1), "setup: the stale rows survive");

    assert!(
        store
            .query_callers_of("ghost")
            .expect("query_callers_of")
            .is_empty(),
        "a stale edge behind an inactive document must not answer"
    );
    assert!(
        store
            .query_symbols_by_name("ghost")
            .expect("query_symbols_by_name")
            .is_empty(),
        "a stale symbol behind an inactive document must not answer"
    );

    // The control that keeps the filter from being satisfied by "return
    // nothing ever": an identical row behind a LIVE document still answers.
    store
        .insert_content("hash_live", "live body", "now")
        .expect("insert live content");
    store
        .insert_document(COLLECTION_EXTERNAL, LIVE, "live", "hash_live", "now", "now")
        .expect("insert live document");
    store
        .insert_symbol("ghost", "function", LIVE, 1, 2)
        .expect("insert live symbol");
    store
        .insert_call_edge("caller_in_live_file", "ghost", LIVE, 7)
        .expect("insert live edge");

    let callers = store.query_callers_of("ghost").expect("query_callers_of");
    assert_eq!(
        callers,
        vec![("caller_in_live_file".to_string(), LIVE.to_string(), 7)],
        "the live row answers and the dead one does not: {callers:?}"
    );
    let defs = store
        .query_symbols_by_name("ghost")
        .expect("query_symbols_by_name");
    assert_eq!(defs.len(), 1, "only the live definition: {defs:?}");
    assert_eq!(defs[0].1, LIVE);
}

/// A path that is active in ANY collection keeps its graph.
///
/// The graph's row identity is the path, not the (collection, path) pair — the
/// rule `gc_orphans` documents at length (#1074). So deactivating
/// `brain/AGENTS.md` must not wipe the graph of an external `/x/AGENTS.md`
/// that is still live. The same absolute path is used in both collections
/// here, which is the shape that would break if the delete were keyed on the
/// collection instead of the path.
#[test]
fn a_path_still_active_in_another_collection_keeps_its_graph() {
    let temp = TempDir::new().unwrap();
    let store = Store::open(&temp.path().join("mem.db")).expect("store");
    store.ensure_symbol_tables().expect("ensure_symbol_tables");

    const SHARED: &str = "/fixture/shared.rs";

    store
        .insert_content("hash_a", "shared body a", "now")
        .expect("insert shared content a");
    store
        .insert_document("brain", SHARED, "shared", "hash_a", "now", "now")
        .expect("insert brain document");
    store
        .insert_content("hash_b", "shared body b", "now")
        .expect("insert shared content b");
    store
        .insert_document(
            COLLECTION_EXTERNAL,
            SHARED,
            "shared",
            "hash_b",
            "now",
            "now",
        )
        .expect("insert external document");
    store
        .insert_symbol("kept", "function", SHARED, 1, 2)
        .expect("insert symbol");

    // Deactivate the brain copy only. The external row is still active.
    store
        .deactivate_document("brain", SHARED)
        .expect("deactivate brain copy");

    let (symbols, _, _, _) = rows_for(&store, SHARED);
    assert_eq!(
        symbols, 1,
        "a path still active in another collection must keep its graph — \
         under-pruning costs space, over-pruning costs correctness"
    );
    assert_eq!(
        store
            .query_symbols_by_name("kept")
            .expect("query_symbols_by_name")
            .len(),
        1,
        "and the reader must still serve it"
    );

    // Now deactivate the last active copy: the rows go.
    store
        .deactivate_document(COLLECTION_EXTERNAL, SHARED)
        .expect("deactivate external copy");
    assert_eq!(
        rows_for(&store, SHARED),
        (0, 0, 0, 0),
        "with every document row inactive the rows are garbage"
    );
}

/// A re-index of the SAME path must not lose its graph to the prune delete.
///
/// `replace_document` deliberately does not route through
/// `deactivate_document` — it inlines its own keyed `active = 0` UPDATE so the
/// deactivate + re-insert pair is one transaction and no reader ever observes
/// a hole (#1069). This test pins that the prune delete did not get smuggled
/// into that path: re-index changed bytes and the graph must be the NEW file's
/// graph, complete, with nothing deleted out from under it.
#[test]
fn a_reindex_of_the_same_path_keeps_a_complete_graph() {
    use crate::memory::index::index_file_sync_keyed;

    let temp = TempDir::new().unwrap();
    let store = Store::open(&temp.path().join("mem.db")).expect("store");
    store.ensure_symbol_tables().expect("ensure_symbol_tables");

    const KEY: &str = "/fixture/churn.rs";
    const V1: &str = "fn alpha() {\n    beta();\n}\n\nfn beta() {}\n";
    const V2: &str = "fn gamma() {\n    delta();\n}\n\nfn delta() {}\n";

    assert!(index_file_sync_keyed(&store, COLLECTION_EXTERNAL, KEY, V1).unwrap());
    assert!(!store.query_callers_of("beta").unwrap().is_empty());

    // Changed bytes: the re-index takes the replace_document path.
    assert!(index_file_sync_keyed(&store, COLLECTION_EXTERNAL, KEY, V2).unwrap());

    assert!(
        store
            .find_active_document(COLLECTION_EXTERNAL, KEY)
            .unwrap()
            .is_some(),
        "the document is active after the re-index"
    );
    let defs = store.query_symbols_by_name("gamma").unwrap();
    assert!(
        defs.iter().any(|(_, file, _, _)| file == KEY),
        "the NEW graph is present and served: {defs:?}"
    );
    assert!(
        !store.query_callers_of("delta").unwrap().is_empty(),
        "the new call edge survives the re-index"
    );
    assert!(
        store.query_callers_of("beta").unwrap().is_empty(),
        "the OLD graph is gone — replaced, not appended (#522)"
    );
    assert_eq!(
        store.graph_semantics_version(KEY),
        Some(crate::memory::symbol_extractor::GRAPH_SEMANTICS_VERSION),
        "the stamp describes the graph that is actually there"
    );
}
