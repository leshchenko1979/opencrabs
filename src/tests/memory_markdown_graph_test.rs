//! Markdown heading and reference extraction (#1074).
//!
//! Markdown was indexed as text and structurally invisible: ~450 active `.md`
//! documents holding zero symbols, zero call edges and zero imports. A call
//! graph is impossible for prose, so markdown contributes a **reference** graph
//! instead — headings become symbols, and link destinations plus backtick
//! identifier mentions become `imports` rows (target / source / line, the
//! existing shape, so no schema change).
//!
//! Every grammar shape asserted here was measured, not read off the docs: the
//! grammars were compiled against the `tree-sitter` 0.24.7 runtime and real
//! trees dumped. Those shapes were re-checked against the locked
//! `tree-sitter-md` 0.5.4 / `tree-sitter` 0.27.2 pair (#1096) — the grammar
//! delta is two unrelated lines and no node kind this test touches changed, so
//! the same traps, and the tests pinning them, still hold. The traps that
//! measurement found:
//!
//! - `# Foo ##` leaves `Foo ##` in the inline node — the closing hashes are
//!   unnamed leaf children, not part of the marker — so the text needs cleaning.
//! - `# C#` must keep its hash: a closing sequence is only a closing sequence
//!   when whitespace precedes it (CommonMark).
//! - `#` alone has no content child at all, so it names nothing.
//! - `[d](<a b.md>)` keeps its angle brackets, and `%20` stays percent-encoded.
//! - `![alt](p.png)` carries `link_destination` too, so an image is a reference.
//! - `[x]` is a `shortcut_link` with **no** destination: reference-style links
//!   are out of scope for #1074 and are skipped, not silently stored.
//!
//! Expected line numbers are computed from the fixture ([`row_of`]) rather than
//! hand-counted, so editing a fixture cannot leave a stale literal asserting
//! the wrong thing.

#![cfg(feature = "code-graph")]

use crate::memory::COLLECTION_BRAIN;
use crate::memory::COLLECTION_EXTERNAL;
use crate::memory::COLLECTION_MEMORY;
use crate::memory::db::Store;
use crate::memory::index::index_file_sync_keyed;
use crate::memory::symbol_extractor::{
    GRAPH_SEMANTICS_VERSION, Symbol, SymbolExtractor, SymbolKind, is_parseable_source,
};
use std::path::PathBuf;
use tempfile::TempDir;

/// 0-based row of the first fixture line containing `needle`.
fn row_of(source: &str, needle: &str) -> usize {
    source
        .lines()
        .position(|line| line.contains(needle))
        .unwrap_or_else(|| panic!("fixture has no line containing {needle:?}"))
}

/// Extract from a markdown fixture body.
fn markdown(source: &str) -> (Vec<Symbol>, Vec<String>) {
    let mut extractor = SymbolExtractor::new().expect("extractor");
    let (symbols, edges) = extractor
        .extract(&PathBuf::from("fixture.md"), source)
        .expect("markdown fixture must parse");
    assert!(
        edges.is_empty(),
        "markdown emits no call edges — prose calls nothing: {edges:?}"
    );
    let headings: Vec<String> = symbols
        .iter()
        .filter(|s| s.kind == SymbolKind::Module)
        .map(|s| s.name.clone())
        .collect();
    (symbols, headings)
}

/// `(name, line)` pairs for the `Import` rows — the reference edges.
fn references(symbols: &[Symbol]) -> Vec<(String, usize)> {
    let mut rows: Vec<(String, usize)> = symbols
        .iter()
        .filter(|s| s.kind == SymbolKind::Import)
        .map(|s| (s.name.clone(), s.start_line))
        .collect();
    rows.sort();
    rows
}

/// The reference targets alone, sorted — for fixtures where the line is not
/// the point.
fn targets(symbols: &[Symbol]) -> Vec<String> {
    let mut names: Vec<String> = symbols
        .iter()
        .filter(|s| s.kind == SymbolKind::Import)
        .map(|s| s.name.clone())
        .collect();
    names.sort();
    names
}

/// (1) ATX headings become symbols, at every level, with the closing hashes
/// stripped — and only when they really are a closing sequence.
#[test]
fn atx_headings_become_symbols() {
    const SOURCE: &str = "# Foo\n\n## Bar ##\n\n### Baz\n\n# C#\n";

    let (symbols, headings) = markdown(SOURCE);

    assert_eq!(
        headings,
        vec!["Foo", "Bar", "Baz", "C#"],
        "every heading level is a symbol; `## Bar ##` loses its closing run, \
         `# C#` keeps its hash because no whitespace precedes it"
    );

    let foo = symbols
        .iter()
        .find(|s| s.name == "Foo")
        .expect("Foo heading");
    assert_eq!(foo.kind, SymbolKind::Module);
    assert_eq!(foo.start_line, row_of(SOURCE, "# Foo"));
    assert_eq!(
        foo.end_line,
        row_of(SOURCE, "# Foo"),
        "an ATX heading spans one line; the node's own end would report the next"
    );
}

/// (2) Setext headings (`===` / `---` underlines) become symbols too.
#[test]
fn setext_headings_become_symbols() {
    const SOURCE: &str = "Title\n=====\n\nSection\n-------\n\nBody text.\n";

    let (symbols, headings) = markdown(SOURCE);

    assert_eq!(headings, vec!["Title", "Section"]);
    let title = symbols
        .iter()
        .find(|s| s.name == "Title")
        .expect("Title heading");
    assert_eq!(title.start_line, row_of(SOURCE, "Title"));
    assert_eq!(
        title.end_line,
        row_of(SOURCE, "Title"),
        "the underline is a sibling of the paragraph, not part of the heading's text"
    );
}

/// (3) A heading's inline content can hold links, and those are references.
#[test]
fn a_link_inside_a_heading_is_a_reference() {
    const SOURCE: &str = "## See [BASH.md](BASH.md) for shell rules\n";

    let (symbols, headings) = markdown(SOURCE);

    assert_eq!(headings, vec!["See BASH.md for shell rules"]);
    assert_eq!(targets(&symbols), vec!["BASH.md"]);
}

/// (3b) A heading's name is what a reader sees, not its markdown source.
///
/// The inline grammar's leaves mix syntax with text — `[`, `(` and `` ` `` are
/// delimiters, while the `.` in `BASH.md` and the `#` in `C#` are characters of
/// the name — so the name is built by cutting OUT the markup spans, never by
/// reassembling "the word-like nodes". Reassembling loses `BASHmd` and `C`.
#[test]
fn a_heading_name_is_rendered_not_its_markdown_source() {
    const SOURCE: &str =
        "# See [BASH.md](BASH.md) and `config.toml`\n\n## [**bold**](x.md) title\n\n### C#\n";

    let (_, headings) = markdown(SOURCE);

    assert_eq!(
        headings,
        vec!["See BASH.md and config.toml", "bold title", "C#"],
        "link brackets and destinations, code-span delimiters and emphasis runs \
         are markup; the words between them are the name"
    );
}

/// (4) `[text](path)` and `[text](#anchor)` both become reference rows, on the
/// line that holds them.
#[test]
fn links_become_reference_edges_on_their_own_line() {
    const SOURCE: &str = "# Doc\n\nSee [TOOLS](TOOLS.md) and [the intro](#intro).\n";

    let (symbols, _) = markdown(SOURCE);

    assert_eq!(
        references(&symbols),
        vec![
            ("#intro".to_string(), row_of(SOURCE, "See [TOOLS]")),
            ("TOOLS.md".to_string(), row_of(SOURCE, "See [TOOLS]")),
        ]
    );
}

/// (5) Angle-bracketed destinations lose their brackets; percent-encoding is
/// left alone, because decoding would make the stored target differ from the
/// bytes a reader sees.
#[test]
fn destinations_are_normalized_without_decoding() {
    const SOURCE: &str = "# Doc\n\n[a](<a b.md>) and [b](some%20file.md)\n";

    let (symbols, _) = markdown(SOURCE);

    assert_eq!(targets(&symbols), vec!["a b.md", "some%20file.md"]);
}

/// (6) An image is a reference like any other — it names a file.
#[test]
fn an_image_is_a_reference() {
    const SOURCE: &str = "# Doc\n\n![diagram](img/flow.png)\n";

    let (symbols, _) = markdown(SOURCE);

    assert_eq!(targets(&symbols), vec!["img/flow.png"]);
}

/// (7) Reference-style links are out of scope and are NOT stored as if the
/// label were a path.
#[test]
fn reference_style_links_are_skipped() {
    const SOURCE: &str = "# Doc\n\n[x]\n\n[y][label]\n\n[z][]\n\n[label]: real-target.md\n";

    let (symbols, _) = markdown(SOURCE);

    assert!(
        targets(&symbols).is_empty(),
        "shortcut / full / collapsed reference links and the definition itself \
         are out of scope (#1074); a label is not a path. Got {:?}",
        targets(&symbols)
    );
}

/// (8) Backtick identifier mentions become references; prose words do not.
#[test]
fn backtick_mentions_become_references_but_plan_vocabulary_does_not() {
    const SOURCE: &str = "# Doc\n\nCall `memory_search` then `oc-fmt`, and see \
        `src/tui/app/state.rs`. The plan tool takes `init` and `start` and `tasks`.\n";

    let (symbols, _) = markdown(SOURCE);

    assert_eq!(
        targets(&symbols),
        vec!["memory_search", "oc-fmt", "src/tui/app/state.rs"],
        "a bare lowercase word with no separator is prose, not an identifier \
         mention — measured through these same grammars over this repo's 76 \
         markdown files that class is 2,381 of the 6,841 identifier-valid \
         spans, dominated by `init`/`start`/`tasks`/`plan`"
    );
}

/// (9) Fenced code blocks are not mined, and a link-shaped line inside one
/// contributes nothing.
#[test]
fn fenced_code_blocks_are_not_mined() {
    const SOURCE: &str =
        "# Doc\n\n```\n# not a heading\n[not a link](nope.md)\n`not-a-mention`\n```\n";

    let (symbols, headings) = markdown(SOURCE);

    assert_eq!(
        headings,
        vec!["Doc"],
        "a `#` inside a fence is not a heading"
    );
    assert!(
        targets(&symbols).is_empty(),
        "fenced content is excluded by the grammar: it lands in `code_fence_content`, \
         which is not an inline node. Got {:?}",
        targets(&symbols)
    );
}

/// (10) A heading with no content (`#` alone) names nothing, and a document
/// with no headings yields no symbols rather than an error.
#[test]
fn empty_headings_and_headingless_documents_yield_nothing() {
    let (symbols, headings) = markdown("#\n\n##\n\njust prose\n");
    assert!(headings.is_empty(), "an empty ATX heading has no name");
    assert!(
        symbols.is_empty(),
        "no headings, no references: {symbols:?}"
    );
}

/// (10b) A table cell is not an `inline` node, so its links and mentions are
/// only visible if the cell text is re-parsed.
///
/// Measured: `pipe_table_cell` holds raw leaf characters — no `inline` child.
/// Tables are exactly where reference material lists files, so a walk that
/// visited only `inline` nodes would drop the most useful leg of this feature
/// on real documents.
#[test]
fn a_link_and_a_mention_inside_a_table_cell_are_references() {
    const SOURCE: &str = "# Doc\n\n| File | Tool |\n|---|---|\n| [BASH](BASH.md) | `oc-ship` |\n";

    let (symbols, _) = markdown(SOURCE);

    assert_eq!(
        targets(&symbols),
        vec!["BASH.md", "oc-ship"],
        "a table cell's text is parsed like any other inline content"
    );
    assert_eq!(
        references(&symbols)[0].1,
        row_of(SOURCE, "| [BASH]"),
        "the row is the cell's own line"
    );
}

/// (10c) A multi-line paragraph keeps every reference on its own line.
///
/// The inline grammar is re-run over one `inline` node's text, so its rows are
/// relative to that node — a two-line paragraph would report both links on the
/// same row without the offset.
#[test]
fn references_in_a_multi_line_paragraph_keep_their_own_lines() {
    const SOURCE: &str = "# Doc\n\nfirst line [a](x.md)\nsecond line [b](y.md)\n";

    let (symbols, _) = markdown(SOURCE);

    assert_eq!(
        references(&symbols),
        vec![
            ("x.md".to_string(), row_of(SOURCE, "first line")),
            ("y.md".to_string(), row_of(SOURCE, "second line")),
        ]
    );
}

/// (11) The same target named twice in one document is one row, keeping the
/// first line — `imports` is a target→source→line index, not an occurrence log.
#[test]
fn a_repeated_target_is_one_row() {
    const SOURCE: &str = "# Doc\n\n[one](AGENTS.md)\n\n[two](AGENTS.md)\n\n`AGENTS.md`\n";

    let (symbols, _) = markdown(SOURCE);

    assert_eq!(
        references(&symbols),
        vec![("AGENTS.md".to_string(), row_of(SOURCE, "[one](AGENTS.md)"))],
        "one row per target per document, at its first mention"
    );
}

/// (12) The stamp contract: markdown gets the current
/// `GRAPH_SEMANTICS_VERSION`, and re-indexing the SAME bytes is then skipped.
///
/// The bump to 4 is what makes the already-indexed documents re-extract — an
/// unchanged file is otherwise never revisited, so without it the ~450
/// markdown documents stay structurally invisible forever.
#[test]
fn markdown_file_stamps_and_skips_on_unchanged_reindex() {
    let temp = TempDir::new().unwrap();
    let store = Store::open(&temp.path().join("graph.db")).unwrap();
    store.ensure_symbol_tables().unwrap();

    let key = "/fixture/AGENTS.md";
    const BODY: &str = "# Agents\n\nSee [TOOLS](TOOLS.md).\n";

    assert!(index_file_sync_keyed(&store, COLLECTION_EXTERNAL, key, BODY).unwrap());
    assert_eq!(
        store.graph_semantics_version(key),
        Some(GRAPH_SEMANTICS_VERSION),
        "a successful extract must stamp the semantics that wrote it"
    );
    // A const block, not a runtime `assert!`: both sides are compile-time
    // constants, so the check belongs at compile time — lowering the version
    // below 4 must fail the build of this test, not a run of it. The runtime
    // half of the contract (the store actually stamps THIS value) is the
    // `graph_semantics_version` assertion above.
    const {
        assert!(
            GRAPH_SEMANTICS_VERSION >= 4,
            "#1074 must bump the stamp, or existing markdown rows never re-extract"
        )
    };

    let (symbols, _, _) = store.symbol_graph_counts().unwrap();
    assert!(
        symbols >= 1,
        "the heading must be stored: {symbols} symbols"
    );

    // Unchanged bytes: the document is skipped, the graph is not rewritten.
    assert!(!index_file_sync_keyed(&store, COLLECTION_EXTERNAL, key, BODY).unwrap());
    let (after, _, imports_after) = store.symbol_graph_counts().unwrap();
    assert_eq!(
        after, symbols,
        "re-indexing unchanged bytes must not stack a second copy of the graph"
    );
    assert!(imports_after >= 1, "the link row survives the skip");

    // An older stamp means the rows were written by superseded semantics, and
    // that alone must re-extract an otherwise unchanged file.
    store.stamp_graph_semantics(key, 3).unwrap();
    store.replace_file_graph(key).unwrap();
    assert_eq!(store.symbol_graph_counts().unwrap().0, 0, "rows cleared");
    assert!(
        index_file_sync_keyed(&store, COLLECTION_EXTERNAL, key, BODY).unwrap(),
        "a stale stamp must re-extract despite identical bytes"
    );
    assert!(
        store.symbol_graph_counts().unwrap().0 >= 1,
        "the re-extract must restore the heading"
    );
}

/// (13) A brain-collection markdown file gets a graph under its basename key.
///
/// This is the shape the gc landmine was made of: brain files are indexed under
/// `COLLECTION_BRAIN` with a bare basename, while the gc's prune predicate
/// looked only at `collection = 'external'`. Its own regression test is
/// `memory_gc_graph_survival_test`; this one pins that the rows exist at all.
#[test]
fn a_brain_markdown_file_gets_a_graph_under_its_basename() {
    let temp = TempDir::new().unwrap();
    let store = Store::open(&temp.path().join("graph.db")).unwrap();
    store.ensure_symbol_tables().unwrap();

    let key = "AGENTS.md";
    const BODY: &str = "# Agents\n\nSee [TOOLS](TOOLS.md).\n";

    assert!(index_file_sync_keyed(&store, COLLECTION_BRAIN, key, BODY).unwrap());

    assert!(
        store.symbol_graph_counts().unwrap().0 >= 1,
        "a brain markdown file must get heading symbols"
    );
    assert_eq!(
        store.graph_semantics_version(key),
        Some(GRAPH_SEMANTICS_VERSION)
    );
}

/// (14) The predicate the indexing gates read answers for `.md`, and the
/// extractor's dispatch agrees with it.
#[test]
fn markdown_is_a_parseable_source() {
    assert!(is_parseable_source("/fixture/README.md", ""));
    assert!(is_parseable_source("AGENTS.md", ""));

    let mut extractor = SymbolExtractor::new().expect("extractor");
    let (symbols, edges) = extractor
        .extract(&PathBuf::from("README.md"), "# Hi\n")
        .expect("markdown must parse");
    assert_eq!(symbols.len(), 1);
    assert_eq!(symbols[0].name, "Hi");
    assert_eq!(symbols[0].kind, SymbolKind::Module);
    assert!(edges.is_empty());
}

/// (15) A store with no graph tables must not be told a graph write happened.
///
/// `Store::open` creates the core schema only; the symbol tables are an
/// explicit `ensure_symbol_tables` opt-in (`memory::store`'s module docs say
/// so). A fixture that indexes a `.md` file on such a store therefore has no
/// `symbols` table to write, `extract_and_store` fails, and nothing is stamped
/// — which leaves the unchanged-content gate open on every pass. Answering
/// `true` there claimed a re-extract that never happened, and because the
/// absent stamp never settles the gate it claimed it again forever. That is
/// exactly what `memory_archive_index_test` caught in CI (#1074): its second
/// `index_file_sync_keyed` call on unchanged bytes reported a write.
#[test]
fn a_store_without_graph_tables_reports_no_write_it_could_not_do() {
    let temp = TempDir::new().unwrap();
    let store = Store::open(&temp.path().join("core-only.db")).unwrap();

    // Asserted, not assumed: `Store::open` alone creates no graph table, so the
    // graph write below genuinely cannot land.
    let graph_tables: i64 = store
        .conn()
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type='table' \
             AND name IN ('symbols','call_edges','imports','graph_semantics')",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        graph_tables, 0,
        "premise: Store::open creates the core schema only, not the graph tables"
    );

    let key = "archive/2026-09.md";
    const BODY: &str = "# Archived\n\nSee [TOOLS](TOOLS.md).\n";

    assert!(
        index_file_sync_keyed(&store, COLLECTION_MEMORY, key, BODY).unwrap(),
        "the document itself is indexed even when its graph cannot be"
    );
    assert_eq!(
        store.graph_semantics_version(key),
        None,
        "a graph write that could not land must leave no stamp"
    );

    // The regression: unchanged bytes plus an unwritable graph is a skip.
    assert!(
        !index_file_sync_keyed(&store, COLLECTION_MEMORY, key, BODY).unwrap(),
        "nothing was written, so nothing may be reported — a `true` here repeats \
         on every pass and hides the hash-skip the archive walk depends on"
    );
}
