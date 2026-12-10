//! Tree-sitter based symbol and call-edge extraction for the code graph.
//!
//! Parses source files into ASTs and extracts definitions (functions, types,
//! imports, and — since #1073 — Python classes and methods, since #1074 —
//! markdown headings, since #1094 — bash function definitions) plus caller →
//! callee edges, which `memory::db` stores as the symbol graph that
//! `index_search` with `scope="files"` answers "who calls X" from.
//!
//! Layout, one language per file so a new grammar is a new module and never an
//! edit to an existing language's arms:
//!
//! - [`types`] — the shared vocabulary: [`Symbol`], [`SymbolKind`],
//!   [`CallEdge`], the [`Language`] dispatch table, [`GRAPH_SEMANTICS_VERSION`]
//!   and [`is_parseable_source`] (the one predicate the indexing gates read).
//! - [`extractor`] — [`SymbolExtractor`]: parser ownership and the
//!   suffix/shebang → grammar dispatch.
//! - [`rust`] — the Rust node-kind walk (`.rs`). Since #1216 it also re-enters
//!   a macro invocation's `token_tree`, so calls written inside `format!`,
//!   `assert_eq!`, `println!` or `vec!` produce edges instead of vanishing.
//! - [`python`] — the Python node-kind walk (`.py`, #1073).
//! - [`markdown`] — the markdown reference walk (`.md`, #1074): heading
//!   symbols plus link and backtick-mention edges. No call edges exist in
//!   prose, so it writes none.
//! - [`bash`] — the bash walk (`.sh`/`.bash`/shebang, #1094): function symbols,
//!   `source`/`.` imports, and a closed-world call graph resolved against the
//!   file's own functions plus the corpus of tool names.
//! - [`store`] — [`extract_and_store_with_corpus`], the chokepoint that writes
//!   one file's graph rows.
//!
//! Feature-gated behind `code-graph`. This file is declarations and re-exports
//! only — functions never live in `mod.rs` (CONTRIBUTING.md).

pub(crate) mod bash;
pub(crate) mod extractor;
pub(crate) mod markdown;
pub(crate) mod python;
pub(crate) mod rust;
pub(crate) mod store;
pub(crate) mod types;

// One import path per name for every caller inside this module tree
// (`super::SymbolKind` from the language walks, `symbol_extractor::Symbol`
// from `memory::index`). Every name below has a non-test consumer, so the
// non-test lib target never carries an unused re-export.
pub(crate) use bash::BashCorpus;
pub(crate) use extractor::SymbolExtractor;
#[cfg(test)]
pub(crate) use store::extract_and_store;
pub(crate) use store::extract_and_store_with_corpus;
pub(crate) use types::{
    CallEdge, GRAPH_SEMANTICS_VERSION, Language, Symbol, SymbolKind, is_parseable_source,
};
