//! `gc_orphans` must not prune a markdown graph it did not orphan (#1074).
//!
//! **The landmine.** Before markdown entered the code graph, the graph tables
//! held rows for external files only: `is_parseable_source` answered `.rs`/`.py`
//! and the external walk is the only place those live, so the gc's prune
//! predicate — `file_path NOT IN (SELECT path FROM documents WHERE collection =
//! 'external' AND active = 1)` — happened to name the whole population.
//!
//! #1074 breaks that identity. Brain files are indexed under `COLLECTION_BRAIN`
//! with a **basename** key (`AGENTS.md`), and their heading symbols and
//! reference imports land in these same three tables. Under the old predicate
//! every one of those rows was an orphan by construction: a `gc_orphans` pass
//! deleted the brain's entire markdown graph on every run.
//!
//! Worse, deleting the rows is not self-healing. The unchanged-content path in
//! `index_file_sync_keyed` re-extracts only when the `graph_semantics` stamp is
//! behind the current version, and a gc that deletes rows without deleting the
//! stamp leaves the stamp current — so nothing ever revisits the file and the
//! graph stays empty for as long as its bytes are unchanged. That is the
//! "wiped once and empty forever" shape, and it is why the stamp has to be
//! pruned alongside the rows it describes.

#![cfg(feature = "code-graph")]

use crate::memory::COLLECTION_BRAIN;
use crate::memory::COLLECTION_EXTERNAL;
use crate::memory::db::Store;
use crate::memory::index::index_file_sync_keyed;
use crate::memory::symbol_extractor::GRAPH_SEMANTICS_VERSION;
use tempfile::TempDir;

fn open_store() -> (TempDir, Store) {
    let temp = TempDir::new().unwrap();
    let store = Store::open(&temp.path().join("graph.db")).unwrap();
    store.ensure_symbol_tables().unwrap();
    (temp, store)
}

fn graph_rows(store: &Store) -> (i64, i64, i64) {
    store.symbol_graph_counts().expect("symbol_graph_counts")
}

/// (a) The regression: a brain markdown file's graph survives a gc pass.
///
/// Pre-fix this test fails on the first assertion after the gc — the prune keys
/// on `collection = 'external'`, so the brain file's rows are all orphans.
#[test]
fn a_brain_markdown_graph_survives_a_gc_pass() {
    let (_temp, store) = open_store();

    const KEY: &str = "AGENTS.md";
    const BODY: &str = "# Agents\n\nSee [TOOLS](TOOLS.md) and `memory_search`.\n";

    assert!(index_file_sync_keyed(&store, COLLECTION_BRAIN, KEY, BODY).unwrap());
    let before = graph_rows(&store);
    assert!(
        before.0 >= 1,
        "setup: heading symbol written, got {before:?}"
    );
    assert!(
        before.2 >= 1,
        "setup: reference import written, got {before:?}"
    );

    let report = store.gc_orphans().expect("gc_orphans");

    assert_eq!(
        graph_rows(&store),
        before,
        "gc pruned a brain markdown graph whose document is active — this is the \
         #1074 landmine: the predicate keyed on collection = 'external' while \
         brain files are COLLECTION_BRAIN. report={report:?}"
    );
    assert_eq!(report.orphaned_symbols_pruned, 0);
    assert_eq!(report.orphaned_imports_pruned, 0);
    assert_eq!(
        store.graph_semantics_version(KEY),
        Some(GRAPH_SEMANTICS_VERSION),
        "the stamp describes rows that are still there"
    );
}

/// (b) The other half: a file that genuinely left the index IS pruned, and its
/// stamp goes with its rows.
///
/// A fix that simply stopped pruning would pass (a) and leak forever, so the
/// positive control matters: deactivate the document and the graph must go.
#[test]
fn a_deactivated_document_loses_its_rows_and_its_stamp() {
    let (_temp, store) = open_store();

    const KEY: &str = "BASH.md";
    const BODY: &str = "# Shell\n\nSee [TOOLS](TOOLS.md).\n";

    assert!(index_file_sync_keyed(&store, COLLECTION_BRAIN, KEY, BODY).unwrap());
    assert!(graph_rows(&store).0 >= 1, "setup: rows written");

    store
        .deactivate_document(COLLECTION_BRAIN, KEY)
        .expect("deactivate");
    let report = store.gc_orphans().expect("gc_orphans");

    assert_eq!(
        graph_rows(&store),
        (0, 0, 0),
        "a deactivated document's graph rows are exactly the space gc reclaims: {report:?}"
    );
    assert_eq!(
        store.graph_semantics_version(KEY),
        None,
        "the stamp must be pruned with the rows it describes — a surviving stamp \
         tells the unchanged-content path the graph is current while it is empty"
    );
}

/// (c) A stamp never outlives the rows it describes, and a returning file gets
/// its graph back.
///
/// The invariant matters because `index_file_sync_keyed`'s unchanged-content
/// path trusts the stamp: a current stamp with no rows behind it is a file
/// declared "already extracted" while its graph is empty, and nothing revisits
/// it. That is precisely the state the old predicate produced for every brain
/// file (test (a)); this test pins that the gc cannot leave it behind.
///
/// Stated plainly: with the predicate fixed, a pruned file is one whose
/// document is inactive, so re-indexing it takes the insert path and rewrites
/// the graph whether or not the stamp survived. The stamp prune is therefore a
/// consistency guarantee rather than the only thing making this test pass — and
/// asserting the invariant directly is what keeps that honest.
#[test]
fn no_stamp_survives_without_its_rows_and_a_returning_file_re_extracts() {
    let (_temp, store) = open_store();

    const KEY: &str = "MEMORY.md";
    const BODY: &str = "# Memory\n\nSee [SOUL](SOUL.md).\n";

    assert!(index_file_sync_keyed(&store, COLLECTION_BRAIN, KEY, BODY).unwrap());
    store
        .deactivate_document(COLLECTION_BRAIN, KEY)
        .expect("deactivate");
    store.gc_orphans().expect("gc while gone");
    assert_eq!(graph_rows(&store), (0, 0, 0), "pruned while deactivated");

    // The invariant: no stamp names a path that has no active document. A
    // stamp left here is a file the index believes is already extracted.
    let orphan_stamps: i64 = store
        .conn()
        .query_row(
            "SELECT COUNT(*) FROM graph_semantics WHERE file_path NOT IN (
                 SELECT path FROM documents WHERE active = 1
             )",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        orphan_stamps, 0,
        "a pruned file's stamp must be pruned with its rows"
    );

    // The file returns with identical bytes: a plain insert (the document row
    // is inactive, so this is not the unchanged-content early return) followed
    // by the graph chokepoint.
    assert!(index_file_sync_keyed(&store, COLLECTION_BRAIN, KEY, BODY).unwrap());

    assert!(
        graph_rows(&store).0 >= 1,
        "a returning file must get its graph back"
    );
    assert_eq!(
        store.graph_semantics_version(KEY),
        Some(GRAPH_SEMANTICS_VERSION)
    );
}

/// (d) The external half still works: a live external file keeps its rows
/// across a gc pass, a deactivated one loses them at deactivation, and a
/// genuinely orphaned row — one whose path has no document at all — is still
/// collected by the gc.
///
/// This is the control that keeps (a) from being satisfied by a prune that
/// simply never fires. Since #1143 the deactivation itself deletes the rows
/// (in the same transaction as `active = 0`), so the gc has nothing left to
/// collect for a DEACTIVATED path and reports only the true orphan — the
/// assertion moved from "the gc pruned the deactivated file" to "the rows are
/// gone before the gc runs, and the gc still collects real orphans", which is
/// the pair of properties that actually matter.
#[test]
fn external_rows_survive_and_orphans_are_still_pruned() {
    let (_temp, store) = open_store();

    const LIVE: &str = "/fixture/live.rs";
    const GONE: &str = "/fixture/gone.rs";
    // A path with no `documents` row at all — the orphan shape the gc exists
    // for, and the one #1143's deactivation delete cannot reach.
    const ORPHAN: &str = "/fixture/never_documented.rs";
    const BODY: &str = "fn alpha() {}\n";

    assert!(index_file_sync_keyed(&store, COLLECTION_EXTERNAL, LIVE, BODY).unwrap());
    assert!(index_file_sync_keyed(&store, COLLECTION_EXTERNAL, GONE, BODY).unwrap());
    store
        .insert_symbol("orphaned_symbol", "function", ORPHAN, 1, 2)
        .expect("insert orphaned symbol");

    store
        .deactivate_document(COLLECTION_EXTERNAL, GONE)
        .expect("deactivate");

    let report = store.gc_orphans().expect("gc_orphans");

    let rows_for = |path: &str| -> i64 {
        store
            .conn()
            .query_row(
                "SELECT COUNT(*) FROM symbols WHERE file_path = ?1",
                [path],
                |r| r.get(0),
            )
            .unwrap()
    };

    assert!(
        rows_for(LIVE) >= 1,
        "an active external file keeps its symbols"
    );
    assert_eq!(
        rows_for(GONE),
        0,
        "a deactivated external file's rows are gone before the gc even runs"
    );
    assert_eq!(
        rows_for(ORPHAN),
        0,
        "a row whose path has no document at all is still the gc's to collect"
    );
    assert_eq!(
        report.orphaned_symbols_pruned, 1,
        "exactly the true orphan is pruned — the deactivated path was already \
         clean: {report:?}"
    );
}
