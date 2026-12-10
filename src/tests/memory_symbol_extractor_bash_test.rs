//! Bash symbol and call-edge extraction (#1094).
//!
//! Fixtures are raw source strings, byte-identical to the inline originals, in
//! the same shape as `memory_symbol_extractor_tree_test`. The five cases below
//! are the acceptance criteria of the issue: a function definition yields a
//! symbol, a call to a defined function yields an edge, a call to an undefined
//! name yields NO edge (closed world), an extensionless shebang script is
//! detected as bash, and a `.bak` file is never parsed.

#![cfg(feature = "code-graph")]

use crate::memory::symbol_extractor::{
    BashCorpus, GRAPH_SEMANTICS_VERSION, SymbolExtractor, SymbolKind,
};
use std::path::PathBuf;

/// (i) A bash function definition yields a `Function` symbol.
#[test]
fn test_bash_function_definition_yields_symbol() {
    let source = r#"#!/usr/bin/env bash
set -euo pipefail

greet() {
    echo "hello"
}

function farewell {
    echo "bye"
}
"#;
    let mut extractor = SymbolExtractor::new().unwrap();
    let (symbols, _edges) = extractor
        .extract(&PathBuf::from("tools/demo.sh"), source)
        .unwrap();

    let functions: Vec<&str> = symbols
        .iter()
        .filter(|s| s.kind == SymbolKind::Function)
        .map(|s| s.name.as_str())
        .collect();

    assert!(
        functions.contains(&"greet"),
        "posix `foo() {{}}` form must yield a Function symbol, got {functions:?}"
    );
    assert!(
        functions.contains(&"farewell"),
        "bash `function foo` form must yield a Function symbol, got {functions:?}"
    );
}

/// (ii) A call to a function defined in the same file yields a call edge.
#[test]
fn test_bash_intra_file_call_edge() {
    let source = r#"#!/bin/bash
helper() {
    echo "helping"
}

main() {
    helper
    echo "done"
}
"#;
    let mut extractor = SymbolExtractor::new().unwrap();
    let (_symbols, edges) = extractor
        .extract(&PathBuf::from("demo.sh"), source)
        .unwrap();

    let helper_edges: Vec<&str> = edges
        .iter()
        .filter(|e| e.caller == "main" && e.callee == "helper")
        .map(|e| e.callee.as_str())
        .collect();

    assert_eq!(
        helper_edges.len(),
        1,
        "`main` calling the file-local `helper` must mint exactly one edge, got {:?}",
        edges
            .iter()
            .map(|e| format!("{}->{}", e.caller, e.callee))
            .collect::<Vec<_>>()
    );
}

/// (iii) A call to a name that is neither defined in the file nor in the
/// corpus yields NO edge — this is the closed-world rule that keeps `echo`,
/// `grep` and `[` out of the graph.
#[test]
fn test_bash_undefined_callee_yields_no_edge() {
    let source = r#"#!/bin/bash
main() {
    echo "not a symbol"
    grep -q foo bar
    totally_unknown_tool --flag
}
"#;
    let mut extractor = SymbolExtractor::new().unwrap();
    let (_symbols, edges) = extractor
        .extract(&PathBuf::from("demo.sh"), source)
        .unwrap();

    assert!(
        edges.is_empty(),
        "no call may resolve against an empty corpus, got {:?}",
        edges
            .iter()
            .map(|e| format!("{}->{}", e.caller, e.callee))
            .collect::<Vec<_>>()
    );
}

/// (ii-b) The inter-file tier: a command whose basename is a corpus file
/// resolves, and one that is not stays out.
#[test]
fn test_bash_inter_file_corpus_resolution() {
    let source = r#"#!/usr/bin/env bash
main() {
    oc-ledger claim editor abc
    oc-not-in-corpus do-something
}
"#;
    let corpus = BashCorpus::from_paths(["tools/state/oc-ledger", "tools/ship/oc-ship"]);
    let mut extractor = SymbolExtractor::new().unwrap().with_bash_corpus(corpus);
    let (_symbols, edges) = extractor
        .extract(&PathBuf::from("tools/ship/oc-ship"), source)
        .unwrap();

    let callees: Vec<&str> = edges.iter().map(|e| e.callee.as_str()).collect();
    assert!(
        callees.contains(&"oc-ledger"),
        "a corpus file named on the command line must resolve, got {callees:?}"
    );
    assert!(
        !callees.contains(&"oc-not-in-corpus"),
        "an unknown command must not resolve, got {callees:?}"
    );
}

/// (iv) An extensionless script with a shell shebang is detected as bash.
#[test]
fn test_bash_shebang_detection_extensionless() {
    let source = r#"#!/usr/bin/env bash
main() {
    echo hi
}
"#;
    // No suffix at all — exactly the shape of 50 of the fleet's 79 tools.
    let mut extractor = SymbolExtractor::new().unwrap();
    let (symbols, _edges) = extractor
        .extract(&PathBuf::from("tools/state/oc-ledger"), source)
        .unwrap();

    assert_eq!(
        symbols.len(),
        1,
        "extensionless shebang script must be parsed as bash"
    );
    assert_eq!(symbols[0].name, "main");
    assert_eq!(symbols[0].kind, SymbolKind::Function);
}

/// (iv-b) A non-shell shebang is NOT bash.
#[test]
fn test_bash_shebang_negative_cases() {
    let python_source = "#!/usr/bin/env python3\nprint('hi')\n";
    let mut extractor = SymbolExtractor::new().unwrap();
    // Extensionless, but the shebang names python: no grammar applies. The
    // extractor reports that as an explicit error rather than an empty graph,
    // so an unparsed file is distinguishable from a file that defines nothing.
    assert!(
        extractor
            .extract(&PathBuf::from("tools/notes"), python_source)
            .is_err(),
        "a python shebang must not select the bash grammar"
    );
    // A registered non-shell suffix likewise never reaches the bash arm.
    assert!(
        extractor
            .extract(&PathBuf::from("notes.txt"), "#!python3\nx = 1\n")
            .is_err(),
        "an unregistered suffix must not be sniffed"
    );
}

/// (v) A `.bak` file is never parsed, even when its first line is a shell
/// shebang.
#[test]
fn test_bash_backup_file_skipped() {
    let source = r#"#!/usr/bin/env bash
main() {
    echo hi
}
"#;
    let mut extractor = SymbolExtractor::new().unwrap();
    let result = extractor.extract(
        &PathBuf::from("tools/state/oc-ledger.2026-11-28T093740.bak"),
        source,
    );
    assert!(
        result.is_err(),
        "a .bak file must never be parsed, got {:?}",
        result.map(|(s, _)| s.len())
    );
}

/// (v-b) The backup predicate itself: `.bak` in any spelling is a backup,
/// and a name that merely contains "bak" is not.
#[test]
fn test_is_backup_file_predicate() {
    use crate::memory::types::is_backup_file;

    assert!(is_backup_file("tools/state/oc-ledger.bak"));
    assert!(is_backup_file(
        "tools/state/oc-ledger.2026-11-28T093740.bak"
    ));
    assert!(is_backup_file("/abs/path/x.bak"));
    assert!(!is_backup_file("tools/state/oc-ledger"));
    assert!(!is_backup_file("tools/backup/oc-ledger"));
    assert!(!is_backup_file(".bak"));
}

/// A `source`/`.` include becomes an `Import` symbol, routed to the same
/// imports table a Rust `use` writes.
#[test]
fn test_bash_source_include_is_import() {
    let source = r#"#!/bin/bash
source lib/common.sh
. ./other.sh
"#;
    let mut extractor = SymbolExtractor::new().unwrap();
    let (symbols, _edges) = extractor
        .extract(&PathBuf::from("demo.sh"), source)
        .unwrap();

    let imports: Vec<&str> = symbols
        .iter()
        .filter(|s| s.kind == SymbolKind::Import)
        .map(|s| s.name.as_str())
        .collect();

    assert!(
        imports.contains(&"lib/common.sh"),
        "`source lib/common.sh` must be an import, got {imports:?}"
    );
    assert!(
        imports.contains(&"./other.sh"),
        "`. ./other.sh` must be an import, got {imports:?}"
    );
}

/// The version contract for bash (#1094): extraction ADDS rows and makes no
/// stored row wrong, so bash owes no bump of its own.
///
/// This is the mechanism, not a preference. Before #1094 `Language::for_path`
/// returned `None` for `.sh`/`.bash`/extensionless, so no bash file was ever
/// passed to `extract_and_store` and none was ever stamped — its stamp is
/// `None`. The re-extract gate in `memory::index` compares
/// `graph_semantics_version(key) != Some(GRAPH_SEMANTICS_VERSION)`, and
/// `None != Some(4)` is already true, so every bash file re-extracts on the
/// first pass that reads it WITHOUT a bump. The Rust, Python and markdown
/// walks were byte-identical to the tree this branched from, so a bump for
/// bash's sake would have re-extracted the whole already-stamped corpus to
/// rewrite byte-identical rows.
///
/// The constant is now 5, and the bump is #1216's, not bash's: the Rust walk
/// gained a `macro_invocation` arm, which CHANGES the rows an already-stamped
/// `.rs` file stores (calls inside `format!`/`assert_eq!`/`vec!` gain edges
/// they never had) — the #1074 case, not this one. Bash's own claim is
/// unchanged: it entered at 4 because its stamp was `None`, and it would enter
/// at any version for the same reason.
///
/// Pinned as a compile-time assertion, matching the #1074 test's style: raising
/// the constant for a reason that does not change what an already-stamped file
/// stores must fail the BUILD, not quietly cost a full re-index at runtime.
#[test]
fn test_bash_does_not_bump_graph_semantics_version() {
    const {
        assert!(
            GRAPH_SEMANTICS_VERSION == 5,
            "#1094 (bash) adds rows and makes no stored row wrong, so bash owes \
             no bump; 5 is #1216's Rust macro-invocation change, which does make \
             already-stamped .rs rows wrong. Bump only when an already-stamped \
             file's rows actually change."
        )
    };
}
