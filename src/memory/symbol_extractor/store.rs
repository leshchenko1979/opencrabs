//! The indexing chokepoint: one file's source in, its graph rows out.
//!
//! Called from `memory::index::index_file_sync_keyed`, so every path that
//! indexes content — the cold external walk, the periodic sweep, the lazy
//! refresh — writes the graph from this one place.

use super::super::db::Store;
use super::{BashCorpus, GRAPH_SEMANTICS_VERSION, SymbolExtractor, SymbolKind};

/// Extract symbols, call edges and imports from one source file and store them
/// in the symbol graph.
///
/// Creating a fresh [`SymbolExtractor`] per file is deliberate: the chokepoint
/// is a free function with no state to carry a parser across calls, and parser
/// construction is a cheap once-per-file allocation.
///
/// Returns `true` only when the file's graph rows were actually replaced.
/// `false` means nothing was written — extractor init, extraction or the
/// replace failed, or the extension has no grammar — and, critically, nothing
/// was stamped. A caller may report this as its own "did I index?" answer: a
/// silent `true` on a failed write claims work that did not happen, and on the
/// unchanged-content path it claims it again on every pass, because no stamp
/// means the retry gate stays open forever (#1074).
#[cfg(test)]
pub(crate) fn extract_and_store(store: &Store, key: &str, body: &str) -> bool {
    extract_and_store_with_corpus(store, key, body, None)
}

/// `extract_and_store`, with the corpus bash's inter-file callee tier
/// resolves against (#1094).
///
/// Only the external walk builds one, from the file list it is about to index;
/// every other caller passes `None` and bash edges resolve against the file's
/// own functions, which is the honest answer for a lone file. Kept as a
/// separate function so the twenty-odd existing `extract_and_store` call sites
/// (tests included) need no new argument.
pub(crate) fn extract_and_store_with_corpus(
    store: &Store,
    key: &str,
    body: &str,
    corpus: Option<&BashCorpus>,
) -> bool {
    let mut extractor = match SymbolExtractor::new() {
        Ok(e) => match corpus {
            Some(c) => e.with_bash_corpus(c.clone()),
            None => e,
        },
        Err(e) => {
            tracing::debug!("code-graph: extractor init failed: {e}");
            return false;
        }
    };
    let path = std::path::Path::new(key);
    match extractor.extract(path, body) {
        Ok((symbols, call_edges)) => {
            // Replace, not append: re-indexing a changed file must not stack a
            // second copy of its graph (#522). On a replace failure we return
            // WITHOUT inserting: the transaction rolled back, so the file keeps
            // its previous graph (stale) rather than gaining a second copy
            // (doubled). For a row-doubling defect, stale is the safe direction.
            //
            // `false`, not a bare `return`: the caller uses this to decide
            // whether it may report a write. A store that never had the graph
            // tables created (a fixture that opened `Store::open` without
            // `ensure_symbol_tables`, or a build whose symbol tables are
            // absent) fails here on every pass, and claiming `true` made the
            // unchanged-content path report a re-index it never performed —
            // forever, because the missing stamp keeps the retry gate open
            // (#1074).
            if let Err(e) = store.replace_file_graph(key) {
                tracing::warn!("code-graph: replace_file_graph {key}: {e}");
                return false;
            }
            // Definitions (everything except imports)
            for sym in symbols.iter().filter(|s| s.kind != SymbolKind::Import) {
                if let Err(e) = store.insert_symbol(
                    &sym.name,
                    &sym.kind.to_string(),
                    key,
                    sym.start_line,
                    sym.end_line,
                ) {
                    tracing::debug!("code-graph: insert_symbol {key} {}: {e}", sym.name);
                }
            }
            // Caller -> callee edges
            for edge in call_edges {
                if let Err(e) = store.insert_call_edge(&edge.caller, &edge.callee, key, edge.line) {
                    tracing::debug!("code-graph: insert_call_edge {key} {}: {e}", edge.caller);
                }
            }
            // Imports tracked separately
            for sym in symbols.iter().filter(|s| s.kind == SymbolKind::Import) {
                if let Err(e) = store.insert_import(&sym.name, key, sym.start_line) {
                    tracing::debug!("code-graph: insert_import {key} {}: {e}", sym.name);
                }
            }
            // Stamp only after the rows landed. A failed replace returns early
            // above, and a stamp on a graph that was not written would hide the
            // file from every later pass (#489).
            //
            // A stamp failure is reported as `false` for the same reason the
            // replace failure is: without a stamp the file is still stale, so
            // the caller must not claim the graph is current.
            if let Err(e) = store.stamp_graph_semantics(key, GRAPH_SEMANTICS_VERSION) {
                tracing::debug!("code-graph: stamp_graph_semantics {key}: {e}");
                return false;
            }
            true
        }
        Err(e) => {
            tracing::debug!("code-graph: failed to extract symbols from {key}: {e}");
            false
        }
    }
}
