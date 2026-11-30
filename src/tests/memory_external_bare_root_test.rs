//! A bare extra path must reach the extensionless scripts no glob can name
//! (#1144).
//!
//! #1094 shipped bash symbol extraction and it worked — but every configured
//! root resolved to `**/*.md` / `**/*.py` / `**/*.rs`, so no root admitted the
//! fleet's extensionless `oc-*` tools. `Language::for_source` recognises those
//! by shebang, a check that cannot fire for a file the glob never yields: the
//! extractor was sound and the graph covered the empty set.
//!
//! Every test here writes a real script to a real temp dir, configures it as a
//! real extra path, runs the real sweep, and asks the real `symbols` table.
//! Nothing is asserted about the predicate in isolation, because a predicate
//! test is exactly what would have passed while the walk was broken.

#![cfg(feature = "code-graph")]

use crate::config::ExtraPath;
use crate::memory::COLLECTION_EXTERNAL;
use crate::memory::db::Store;
use crate::memory::external::resolve_roots_from;
use crate::memory::external_sweep::sweep_external_with;
use glob::Pattern;

/// A script in the shape the fleet actually ships: no suffix, shell shebang,
/// one function.
const LEDGER_SCRIPT: &str = "#!/usr/bin/env bash
set -euo pipefail

usage() {
    echo \"usage: oc-ledger <verb>\"
}

main() {
    usage
}

main \"$@\"
";

fn symbols_in(store: &Store, key: &str) -> Vec<String> {
    let mut stmt = store
        .conn()
        .prepare("SELECT symbol_name FROM symbols WHERE file_path = ?1 ORDER BY symbol_name")
        .expect("prepare symbols query");
    let rows = stmt
        .query_map([key], |r| r.get::<_, String>(0))
        .expect("query symbols");
    rows.map(|r| r.expect("symbol row")).collect()
}

fn active_paths(store: &Store) -> Vec<String> {
    let mut paths = store
        .get_active_document_paths(COLLECTION_EXTERNAL)
        .expect("active paths");
    paths.sort();
    paths
}

/// The regression. Before the fix this indexed ZERO documents and the script
/// carried no symbols at all, because `**/*.md` refused it at the walk.
#[test]
fn bare_root_indexes_an_extensionless_shell_script_and_yields_symbols() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let root = tmp.path().join("tools");
    std::fs::create_dir_all(&root).unwrap();
    let script = root.join("oc-ledger");
    std::fs::write(&script, LEDGER_SCRIPT).unwrap();
    // The walk keys documents by the CANONICAL path (it canonicalizes the root
    // first), so the expectation must be canonical too or the assertion below
    // compares two spellings of one file.
    let root = std::fs::canonicalize(&root).expect("canonicalize root");
    let script = root.join("oc-ledger");

    let store = Store::open(&tmp.path().join("mem.db")).expect("store");
    store.ensure_symbol_tables().expect("symbol tables");

    // A BARE entry — the live config's `"skills"` shape, no pattern of its own.
    let entries = [ExtraPath::Simple(root.to_string_lossy().to_string())];
    let (roots, report) = resolve_roots_from(&entries);
    assert_eq!(report.missing_roots, Vec::<String>::new());
    assert_eq!(roots.len(), 1, "the bare entry resolves to one root");
    assert!(
        roots[0].admits_source,
        "a bare entry carries the source leg; a patterned one does not"
    );

    let (sweep, _dirs) = sweep_external_with(&store, &roots, &[], None);
    assert_eq!(
        sweep.on_disk, 1,
        "the extensionless script is on disk under a bare root"
    );
    assert_eq!(sweep.indexed, 1, "and it is READ and indexed");

    let key = script.to_string_lossy().to_string();
    assert_eq!(
        active_paths(&store),
        vec![key.clone()],
        "the document is keyed by its absolute path"
    );

    let names = symbols_in(&store, &key);
    assert!(
        names.iter().any(|n| n == "usage"),
        "the bash walk must yield the `usage` function; got {names:?}"
    );
    assert!(
        names.iter().any(|n| n == "main"),
        "and `main`; got {names:?}"
    );
}

/// The counter-case that makes the fix honest: an EXPLICIT pattern is the whole
/// contract, so `{ path, pattern = "**/*.md" }` still does not reach the script.
///
/// This is what separates the fix from "widen everything": a user who names a
/// glob gets exactly that glob, and only a bare entry gets the directory's
/// default corpus.
#[test]
fn explicit_md_pattern_still_does_not_reach_the_script() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let root = tmp.path().join("tools");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("oc-ledger"), LEDGER_SCRIPT).unwrap();
    std::fs::write(root.join("README.md"), "# docs\n").unwrap();

    let store = Store::open(&tmp.path().join("mem.db")).expect("store");
    store.ensure_symbol_tables().expect("symbol tables");

    let entries = [ExtraPath::WithPattern {
        path: root.to_string_lossy().to_string(),
        pattern: "**/*.md".to_string(),
    }];
    let (roots, _report) = resolve_roots_from(&entries);
    assert!(!roots[0].admits_source, "an explicit pattern opts out");

    let (sweep, _dirs) = sweep_external_with(&store, &roots, &[], None);
    assert_eq!(sweep.on_disk, 1, "only the markdown matches");
    assert_eq!(sweep.indexed, 1);
    assert_eq!(
        active_paths(&store).len(),
        1,
        "the script is not indexed: {:#?}",
        active_paths(&store)
    );
    assert!(
        symbols_in(&store, &root.join("oc-ledger").to_string_lossy()).is_empty(),
        "an explicit **/*.md root mints no bash symbols"
    );
}

/// Not every suffixless file is a script. A `Makefile` has no shebang, so a
/// bare root must leave it alone — otherwise the fix trades an empty graph for
/// a text index full of build files.
#[test]
fn bare_root_still_refuses_a_suffixless_file_that_is_not_a_script() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let root = tmp.path().join("tools");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("Makefile"), "all:\n\techo hi\n").unwrap();
    std::fs::write(root.join("oc-ledger"), LEDGER_SCRIPT).unwrap();

    let store = Store::open(&tmp.path().join("mem.db")).expect("store");
    store.ensure_symbol_tables().expect("symbol tables");

    let entries = [ExtraPath::Simple(root.to_string_lossy().to_string())];
    let (roots, _report) = resolve_roots_from(&entries);
    let (sweep, _dirs) = sweep_external_with(&store, &roots, &[], None);

    assert_eq!(
        sweep.on_disk, 1,
        "only the script is admitted, not the Makefile"
    );
    let paths = active_paths(&store);
    assert!(
        paths.iter().any(|p| p.ends_with("oc-ledger")),
        "the script is indexed: {paths:?}"
    );
    assert!(
        !paths.iter().any(|p| p.ends_with("Makefile")),
        "the Makefile is not: {paths:?}"
    );
}

/// The #1092 interaction: `"skills"` (bare) and `{ path = "skills", pattern =
/// "**/*.md" }` share a pattern STRING but not a file set, so the sweep's
/// fingerprint must tell them apart or one entry's directory stamps will stand
/// in for the other's — the permanent-limbo trap, one layer over.
#[test]
fn bare_and_explicit_md_entries_do_not_share_a_fingerprint() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let root = tmp.path().join("tools");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("oc-ledger"), LEDGER_SCRIPT).unwrap();
    std::fs::write(root.join("a.md"), "# a\n").unwrap();

    let store = Store::open(&tmp.path().join("mem.db")).expect("store");
    store.ensure_symbol_tables().expect("symbol tables");
    let raw = root.to_string_lossy().to_string();

    // Pass 1: explicit `**/*.md` only. The script is invisible.
    let explicit = [ExtraPath::WithPattern {
        path: raw.clone(),
        pattern: "**/*.md".to_string(),
    }];
    let (roots1, _) = resolve_roots_from(&explicit);
    let (r1, dirs1) = sweep_external_with(&store, &roots1, &[], None);
    assert_eq!(r1.on_disk, 1, "only a.md");

    // Pass 2: the SAME directory as a BARE entry, nothing on disk changed.
    let bare = [ExtraPath::Simple(raw)];
    let (roots2, _) = resolve_roots_from(&bare);
    let (r2, _dirs2) = sweep_external_with(&store, &roots2, &[], Some(&dirs1));

    assert_eq!(r2.on_disk, 2, "the bare entry sees both files");
    assert_eq!(
        r2.indexed, 1,
        "the script is READ, not merely counted in on_disk (#1092 limbo)"
    );
    assert!(
        active_paths(&store)
            .iter()
            .any(|p| p.ends_with("oc-ledger")),
        "and it reaches the index"
    );
}

/// A bare entry whose directory holds only non-source must not mint symbols,
/// and a `.bak` copy of a script must never be indexed twice (#1094 Blocker 3,
/// re-pinned here because the walk changed underneath it).
#[test]
fn bare_root_skips_backup_copies_of_scripts() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let root = tmp.path().join("tools");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("oc-ship"), LEDGER_SCRIPT).unwrap();
    std::fs::write(root.join("oc-ship.2026-11-28T093740.bak"), LEDGER_SCRIPT).unwrap();

    let store = Store::open(&tmp.path().join("mem.db")).expect("store");
    store.ensure_symbol_tables().expect("symbol tables");

    let entries = [ExtraPath::Simple(root.to_string_lossy().to_string())];
    let (roots, _) = resolve_roots_from(&entries);
    let (sweep, _dirs) = sweep_external_with(&store, &roots, &[], None);

    assert_eq!(sweep.on_disk, 1, "the .bak copy is not admitted");
    let paths = active_paths(&store);
    assert_eq!(paths.len(), 1, "{paths:?}");
    assert!(
        !paths[0].ends_with(".bak"),
        "a backup copy must never be indexed: {paths:?}"
    );
}

/// The admission predicate and the extractor must not disagree — the defect
/// this issue is. For a mixed fixture: every file the walk admits is a file
/// `is_parseable_source` accepts, and every file it refuses is one the graph
/// either cannot parse or can already reach by suffix.
#[test]
fn the_walk_and_the_extractor_agree_about_what_is_source() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let root = tmp.path().join("mixed");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("oc-ledger"), LEDGER_SCRIPT).unwrap();
    std::fs::write(root.join("Makefile"), "all:\n\techo hi\n").unwrap();
    std::fs::write(root.join("a.rs"), "fn alpha() {}\n").unwrap();
    std::fs::write(root.join("b.py"), "def beta():\n    pass\n").unwrap();
    std::fs::write(root.join("c.md"), "# c\n").unwrap();
    std::fs::write(root.join("d.sh"), "#!/bin/sh\necho d\n").unwrap();
    std::fs::write(root.join("notes.txt"), "#!not-a-shebang\n").unwrap();

    let entries = [ExtraPath::Simple(root.to_string_lossy().to_string())];
    let (roots, _) = resolve_roots_from(&entries);
    let resolved = &roots[0];
    let walked = crate::memory::external::walk_root(resolved, &[]);
    let walked: Vec<String> = walked
        .iter()
        .map(|p| {
            p.strip_prefix(&resolved.root)
                .unwrap()
                .to_string_lossy()
                .replace('\\', "/")
        })
        .collect();

    // Admitted AND parseable: the script no glob can name, plus the markdown
    // its document leg names.
    for expected in ["oc-ledger", "c.md"] {
        assert!(
            walked.iter().any(|r| r == expected),
            "{expected} must be admitted; walked={walked:?}"
        );
    }
    // Refused: no shebang, or a suffix that is not a source type.
    for refused in ["Makefile", "notes.txt"] {
        assert!(
            !walked.iter().any(|r| r == refused),
            "{refused} must not be admitted; walked={walked:?}"
        );
    }
    // Refused, but for a documented reason: suffixed source is reachable by an
    // explicit pattern, so a bare entry does not pull it in (see
    // `ExtraPath::admits_source`).
    for suffixed in ["a.rs", "b.py", "d.sh"] {
        assert!(
            !walked.iter().any(|r| r == suffixed),
            "{suffixed} is not a bare entry's business; walked={walked:?}"
        );
    }

    // The invariant that matters: nothing admitted is unparseable. This is what
    // the pre-fix code violated in the other direction — the script was
    // parseable and never admitted.
    for rel in &walked {
        let abs = resolved.root.join(rel);
        let body = std::fs::read_to_string(&abs).expect("read fixture");
        assert!(
            crate::memory::symbol_extractor::is_parseable_source(&abs.to_string_lossy(), &body),
            "{rel} was admitted but the graph cannot parse it — the walk and the \
             extractor disagree, which is exactly #1144"
        );
    }
}

/// The other half of the narrowing: suffixed source is NOT lost, it is just not
/// a bare entry's business. Naming the pattern still reaches it, which is what
/// makes `{ path = "skills", pattern = "**/*.py" }` in the live config still
/// mean something after this change.
#[test]
fn an_explicit_source_pattern_still_reaches_suffixed_source() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let root = tmp.path().join("src");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("a.rs"), "fn alpha() {}\n").unwrap();
    std::fs::write(root.join("b.py"), "def beta():\n    pass\n").unwrap();
    std::fs::write(root.join("c.md"), "# c\n").unwrap();

    let store = Store::open(&tmp.path().join("mem.db")).expect("store");
    store.ensure_symbol_tables().expect("symbol tables");

    let raw = root.to_string_lossy().to_string();
    let entries = [
        ExtraPath::WithPattern {
            path: raw.clone(),
            pattern: "**/*.rs".to_string(),
        },
        ExtraPath::WithPattern {
            path: raw,
            pattern: "**/*.py".to_string(),
        },
    ];
    let (roots, _report) = resolve_roots_from(&entries);
    assert!(
        roots.iter().all(|r| !r.admits_source),
        "both entries carry an explicit pattern and opt out of the source leg"
    );

    let (sweep, _dirs) = sweep_external_with(&store, &roots, &[], None);
    assert_eq!(sweep.on_disk, 2, "a.rs and b.py, via their named globs");
    let paths = active_paths(&store);
    assert!(
        paths.iter().any(|p| p.ends_with("a.rs")),
        "**/*.rs still reaches the Rust file: {paths:?}"
    );
    assert!(
        paths.iter().any(|p| p.ends_with("b.py")),
        "**/*.py still reaches the Python file: {paths:?}"
    );
    assert!(
        !paths.iter().any(|p| p.ends_with("c.md")),
        "and neither glob silently widened to the markdown: {paths:?}"
    );
}

/// The live config names ONE directory twice — `"skills"` (bare) beside
/// `{ path = "skills", pattern = "**/*.py" }` — so this pins what that costs.
///
/// Two facts, both unchanged by #1144 and both worth stating out loud because
/// the narrowing depends on the first:
///
/// 1. Nested detection skips a root INSIDE another, not a root EQUAL to it
///    (`cand.root != k.root`), so the duplicate survives as two roots. That is
///    pre-existing behaviour, not something this fix introduces.
/// 2. The two roots' file sets are DISJOINT: a bare entry admits `**/*.md`
///    plus extensionless scripts, the patterned one admits `**/*.py`, and
///    nothing is in both. So the same directory being named twice costs one
///    extra `read_dir` pass and no double-indexing.
///
/// Point 2 is exactly what the narrower leg 2 buys. The first cut of this fix
/// had the bare entry admit everything the graph could parse, which would have
/// put every `.py` file in BOTH roots — the same file walked twice per pass for
/// no gain.
#[test]
fn a_directory_named_twice_keeps_two_roots_with_disjoint_file_sets() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let root = tmp.path().join("skills");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("oc-ledger"), LEDGER_SCRIPT).unwrap();
    std::fs::write(root.join("tool.py"), "def gamma():\n    pass\n").unwrap();
    std::fs::write(root.join("README.md"), "# skills\n").unwrap();

    let raw = root.to_string_lossy().to_string();
    let entries = [
        ExtraPath::Simple(raw.clone()),
        ExtraPath::WithPattern {
            path: raw,
            pattern: "**/*.py".to_string(),
        },
    ];
    let (roots, report) = resolve_roots_from(&entries);

    assert_eq!(
        roots.len(),
        2,
        "equal paths are not nested: both roots survive"
    );
    assert!(
        report.skipped_nested.is_empty(),
        "and neither is reported as nested: {:?}",
        report.skipped_nested
    );
    assert!(
        roots[0].admits_source,
        "the bare entry carries the source leg"
    );
    assert!(
        !roots[1].admits_source,
        "the patterned entry does not, even on the same directory"
    );

    // The two roots must not both claim the Python file.
    let bare_files = crate::memory::external::walk_root(&roots[0], &[]);
    let py_files = crate::memory::external::walk_root(&roots[1], &[]);
    let bare_names: Vec<String> = bare_files
        .iter()
        .map(|p| p.file_name().unwrap().to_string_lossy().to_string())
        .collect();
    let py_names: Vec<String> = py_files
        .iter()
        .map(|p| p.file_name().unwrap().to_string_lossy().to_string())
        .collect();
    assert!(
        !bare_names.contains(&"tool.py".to_string()),
        "the bare root must not admit the suffixed Python file: {bare_names:?}"
    );
    assert!(
        bare_names.contains(&"oc-ledger".to_string()),
        "but it does admit the extensionless script: {bare_names:?}"
    );
    assert_eq!(
        py_names,
        vec!["tool.py".to_string()],
        "the patterned root admits only what its glob names: {py_names:?}"
    );

    // End to end: the Python file is indexed once, not once per root.
    let store = Store::open(&tmp.path().join("mem.db")).expect("store");
    store.ensure_symbol_tables().expect("symbol tables");
    let (sweep, _dirs) = sweep_external_with(&store, &roots, &[], None);
    assert_eq!(sweep.on_disk, 3, "oc-ledger + README.md + tool.py, deduped");
    let paths = active_paths(&store);
    assert_eq!(
        paths.iter().filter(|p| p.ends_with("tool.py")).count(),
        1,
        "one document per absolute key: {paths:?}"
    );
}

/// A bare root is not a licence to re-walk the world: with the pattern set
/// unchanged, a second pass reads nothing. The fix must not turn every sweep
/// into a full re-read.
#[test]
fn a_settled_bare_root_reads_nothing_on_the_next_pass() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let root = tmp.path().join("tools");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("oc-ledger"), LEDGER_SCRIPT).unwrap();

    let store = Store::open(&tmp.path().join("mem.db")).expect("store");
    store.ensure_symbol_tables().expect("symbol tables");

    let entries = [ExtraPath::Simple(root.to_string_lossy().to_string())];
    let (roots, _) = resolve_roots_from(&entries);
    let (r1, dirs1) = sweep_external_with(&store, &roots, &[], None);
    assert_eq!(r1.indexed, 1);

    let (r2, _dirs2) = sweep_external_with(&store, &roots, &[], Some(&dirs1));
    assert_eq!(r2.reads, 0, "a settled tree reads nothing");
    assert_eq!(r2.indexed, 0);
    assert_eq!(r2.rewalked, 0, "fingerprint stable across passes");
    assert_eq!(r2.on_disk, 1);
}

/// Sanity: the fingerprint input the sweep keys on must be reachable through
/// the public shape the walk uses — a bare root's `pattern` string is still
/// `**/*.md`, so a reader who greps for the literal is not misled about what a
/// bare entry indexes.
#[test]
fn a_bare_entry_still_reports_the_md_pattern_as_its_document_leg() {
    let entry = ExtraPath::Simple("/tmp/x".to_string());
    assert_eq!(entry.pattern(), "**/*.md", "the document leg is unchanged");
    assert_eq!(Pattern::new(entry.pattern()).unwrap().as_str(), "**/*.md");
    assert!(
        entry.admits_source(),
        "and the source leg is what a bare entry adds"
    );

    let patterned = ExtraPath::WithPattern {
        path: "/tmp/x".to_string(),
        pattern: "**/*.md".to_string(),
    };
    assert!(
        !patterned.admits_source(),
        "an explicit pattern, even the default string, opts out"
    );
}
