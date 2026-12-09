//! Search — hybrid FTS5 + vector search via Reciprocal Rank Fusion.

use super::db::{SearchResult, Store};
use std::path::Path;
use std::sync::Mutex;

use super::embedding::{embed_query_api, engine_if_ready};
use super::{
    COLLECTION_BRAIN, COLLECTION_EXTERNAL, COLLECTION_MEMORY, MemoryResult,
    embedding_api_configured, extra_paths_config,
};

/// Minimum effective cap for structural graph listings (#89): callers/callees/
/// definitions are rank-1 one-liners where the full set is the answer, so a
/// search-default n=5 would truncate arbitrarily. Applies to structural
/// listings only — never to ranked FTS/vector search paths.
#[cfg(feature = "code-graph")]
pub(crate) const MIN_STRUCTURAL_RESULTS: usize = 25;

/// Impact chains walk at most this many hops (#89): depth 1 = direct
/// callers, depth 2 adds callers-of-callers. Deeper than that the noise
/// outweighs the signal for a one-screen answer.
#[cfg(feature = "code-graph")]
pub(crate) const IMPACT_MAX_DEPTH: usize = 2;

/// Impact chains cap total rows across all depths (#89): a hub symbol in a
/// 96k-edge graph can have hundreds of transitive callers; beyond this many
/// indented lines the model stops reading them anyway.
#[cfg(feature = "code-graph")]
pub(crate) const MAX_IMPACT_ROWS: usize = 50;

/// The symbol class every structural pattern captures (#1091): one identifier
/// segment followed by any number of `.`- or `::`-joined segments.
///
/// A symbol in the graph is EITHER bare (`clone`) or path-qualified
/// (`importlib.util.spec_from_loader`, `super::embedding::run_api_backfill`,
/// `Vec::new`) and the qualified form is stored WHOLE — so the query parser
/// must capture it whole. The identifier-only class this replaces truncated
/// `who calls a.b.c` to `a` before the lookup ever ran, which made the 49% of
/// Python edges that carry a module path (2,310 of 4,698 on the live index)
/// unaddressable by any structural verb. Same defect class as #1071, one
/// layer earlier: #1071 taught the LOOKUP to reach a qualified edge from a
/// bare name, this teaches the PARSER to hand it the qualified name.
#[cfg(feature = "code-graph")]
const SYMBOL_PATH: &str = r"[a-zA-Z_][a-zA-Z0-9_]*(?:(?:\.|::)[a-zA-Z_][a-zA-Z0-9_]*)*";

/// Detect if a query is asking for structural code relationships.
///
/// Returns `Some((query_type, symbol))` where query_type is one of:
/// - "calls" - "who calls X", "what calls X"
/// - "called_by" - "what does X call", "what X calls"
/// - "implements" - "show implementations of X", "who implements X"
/// - "defined_in" - "where is X defined", "show definition of X"
///
/// Returns `None` for conceptual queries that should use BM25+vector.
#[cfg(feature = "code-graph")]
pub(crate) fn detect_structural_query(query: &str) -> Option<(String, String)> {
    let query_lower = query.to_lowercase();

    // "who calls X transitively" / "transitive callers of X" → impact chain (#89).
    // MUST precede the plain "who calls X" pattern, which would otherwise
    // swallow the same query and answer depth-0 only.
    if let Some(caps) = structural_regex(
        r"(?i)(?:who\s+calls|transitive\s+callers\s+of)\s+({SYMBOL_PATH})\s+transitively",
    )
    .and_then(|re| re.captures(&query_lower))
    {
        return Some(("impact".to_string(), caps[1].to_string()));
    }

    // "impact of X" / "what breaks if I change X" → impact chain (#89)
    if let Some(caps) = structural_regex(
        r"(?i)(?:impact\s+(?:of|for)|what\s+breaks\s+if\s+(?:i|we)\s+(?:change|touch|modify))\s+({SYMBOL_PATH})",
    )
    .and_then(|re| re.captures(&query_lower))
    {
        return Some(("impact".to_string(), caps[1].to_string()));
    }

    // "who calls X" / "what calls X" → find callers of X
    if let Some(caps) = structural_regex(r"(?i)(who|what)\s+calls\s+({SYMBOL_PATH})")
        .and_then(|re| re.captures(&query_lower))
    {
        return Some(("calls".to_string(), caps[2].to_string()));
    }

    // "what does X call" / "what X calls" → find callees of X
    if let Some(caps) = structural_regex(r"(?i)what\s+(?:does\s+)?({SYMBOL_PATH})\s+call")
        .and_then(|re| re.captures(&query_lower))
    {
        return Some(("called_by".to_string(), caps[1].to_string()));
    }

    // "show implementations of X" / "who implements X" → find impl blocks
    if let Some(caps) = structural_regex(
        r"(?i)(?:show\s+)?(?:implementations?\s+of|who\s+implements)\s+({SYMBOL_PATH})",
    )
    .and_then(|re| re.captures(&query_lower))
    {
        return Some(("implements".to_string(), caps[1].to_string()));
    }

    // "where is X defined" / "show definition of X" → find symbol definition
    if let Some(caps) =
        structural_regex(r"(?i)(?:where\s+is|show\s+(?:the\s+)?definition\s+of)\s+({SYMBOL_PATH})")
            .and_then(|re| re.captures(&query_lower))
    {
        return Some(("defined_in".to_string(), caps[1].to_string()));
    }

    None
}

/// Compile one structural pattern with [`SYMBOL_PATH`] substituted into its
/// single `{SYMBOL_PATH}` placeholder (#1091).
///
/// The placeholder keeps the four verbs on ONE character class: before this,
/// each pattern carried its own copy of `[a-zA-Z_][a-zA-Z0-9_]*`, so widening
/// the capture for qualified names meant editing four regexes and hoping none
/// was missed. `None` on a bad pattern (unreachable — the templates are
/// literal) matches the `.ok()?` shape the callers already had: a broken
/// pattern must degrade to a conceptual search, never panic on a user query.
#[cfg(feature = "code-graph")]
fn structural_regex(template: &str) -> Option<regex::Regex> {
    let pattern = template.replace("{SYMBOL_PATH}", SYMBOL_PATH);
    regex::Regex::new(&pattern).ok()
}

/// The last segment of a (possibly path-qualified) symbol (#1091):
/// `importlib.util.spec_from_loader` → `spec_from_loader`,
/// `super::embedding::run_api_backfill` → `run_api_backfill`. A bare name is
/// its own tail, so every caller that passes a bare query is unaffected.
#[cfg(feature = "code-graph")]
fn bare_tail(symbol: &str) -> &str {
    symbol.rsplit(['.', ':']).next().unwrap_or(symbol)
}

/// True when the query names a path rather than one bare identifier — the
/// case #1091 made reachable at all.
#[cfg(feature = "code-graph")]
fn is_qualified(symbol: &str) -> bool {
    bare_tail(symbol) != symbol
}

/// Execute a structural query against the symbol graph.
///
/// Structural listings ("who calls X") are RANK-1 result sets, not a ranked
/// search: every hit matters, so the search-default n=5 cap would truncate
/// the answer arbitrarily. The effective cap is floored at
/// [`MIN_STRUCTURAL_RESULTS`] here — and ONLY here. Ranked FTS/vector paths
/// keep the caller's requested `n` by design (Issue-Ref: leshchenko1979/opencrabs#89).
#[cfg(feature = "code-graph")]
pub(crate) fn search_symbol_graph(
    store: &Store,
    query_type: &str,
    symbol: &str,
    n: usize,
    offset: usize,
) -> Result<Vec<MemoryResult>, String> {
    let n = n.max(MIN_STRUCTURAL_RESULTS);
    match query_type {
        "calls" => {
            // Who calls this symbol. Real caller sets are unbounded —
            // measured in a live index: to_string=5404 callers — so the
            // listing reports its own truncation, paginates via offset, and
            // switches to a per-file rollup on mega-sets (#89).
            //
            // #1071: call_edges stores callee_symbol EITHER bare (`clone`)
            // or path-qualified (`super::embedding::run_api_backfill`), so a
            // bare query needs the exact match AND the bare-name projection
            // to see the qualified remainder. #1091 extends the same two-step
            // to a QUALIFIED query, which the parser could not even produce
            // before: the exact match resolves the stored qualified form, and
            // the projection (keyed on the tail) resolves a graph that stored
            // the bare name instead. Exact first (unchanged behaviour for the
            // 78%); the projection returns the stored form that matched so an
            // ambiguous name (`new` → `Vec::new` / `Arc::new` / …) can be
            // grouped per source instead of printing a flat
            // multi-thousand-row list.
            //
            // Known boundary, deliberate: when the exact match DOES hit, the
            // bare-tail edges of the same function are not unioned in, so a
            // qualified query reports the edges stored under the qualified
            // spelling only. Unioning would silently widen every `Vec::new`
            // answer with rows stored as plain `new`; the qualified form is
            // the unambiguous handle, and that is what it answers for.
            let callers = store.query_callers_of(symbol)?;
            let total = callers.len();
            if total > MAX_CALLER_LINE_ROWS {
                return Ok(caller_rollup(callers, symbol));
            }
            if total == 0 {
                // Exact came back empty: the bare name lives on qualified
                // edges only. Grouped fetch gives one (stored_form, rows)
                // batch per distinct source, sorted deterministically.
                //
                // #1091: the projection compares a stored edge's bare TAIL
                // to the key, so the key must be a tail too. Keyed on the
                // whole query (as before this fix), a qualified query
                // (`importlib.util.spec_from_loader`) could never equal one
                // and dead-ended exactly where #1071's fallback was meant to
                // reach. Two stages, cheapest first:
                //   1. the query itself — identical to #1071 for a bare query
                //      (its tail IS the query), and it still catches a stored
                //      form that only GAINS a prefix (`x.a.b.c` for `a.b.c`);
                //   2. the query's tail — a qualified query against a graph
                //      that stores the bare name (`store.insert_symbol` →
                //      `insert_symbol`, which is how the Rust walk normalizes
                //      a method call), or whose tail is ambiguous (`new` →
                //      `Vec::new` / `Arc::new`), still answers, and the
                //      grouped rendering names each stored source so the
                //      ambiguity stays visible instead of collapsing into a
                //      silent empty result.
                let mut grouped = store.query_callers_of_qualified_grouped(symbol)?;
                if grouped.is_empty() && is_qualified(symbol) {
                    grouped = store.query_callers_of_qualified_grouped(bare_tail(symbol))?;
                }
                if grouped.is_empty() {
                    return Ok(vec![]);
                }
                let qualified_total: usize = grouped.iter().map(|(_, b)| b.len()).sum();
                if qualified_total > MAX_CALLER_LINE_ROWS {
                    // Mega-set: same per-file rollup contract as the exact
                    // path (#89) — grouping would defeat the response budget
                    // exactly the way the flat list would.
                    let rows = grouped.into_iter().flat_map(|(_, batch)| batch).collect();
                    return Ok(caller_rollup(rows, symbol));
                }
                if grouped.len() == 1 {
                    // Exactly one distinct stored form — render flat as today
                    // (the stored form IS the bare name here, so the snippet
                    // reads unchanged).
                    let (_, batch) = grouped.into_iter().next().expect("checked len 1");
                    let total = batch.len();
                    let mut results: Vec<MemoryResult> = batch
                        .into_iter()
                        .skip(offset)
                        .take(n)
                        .map(|(caller, file_path, line)| MemoryResult {
                            path: file_path,
                            snippet: format!("{caller} calls {symbol} at line {line}"),
                            rank: 1.0,
                            corpus: COLLECTION_EXTERNAL,
                        })
                        .collect();
                    if offset + results.len() < total {
                        let remaining = total - offset - results.len();
                        results.push(truncation_marker("callers", symbol, remaining));
                    }
                    return Ok(results);
                }
                // Ambiguous bare name: one header line per stored source
                // (`Vec::new`, `Arc::new`, …) carrying that source's caller
                // count, then up to n caller lines for the source. Each batch
                // keeps the projection query's (caller, file, line) order; a
                // batch larger than n is reported with the ordinary
                // truncation marker, so the pagination contract survives
                // grouping intact.
                let mut results: Vec<MemoryResult> = Vec::new();
                for (source, batch) in grouped {
                    results.push(MemoryResult {
                        path: String::new(),
                        snippet: format!("{source} ({} callers via this name)", batch.len()),
                        rank: 1.0,
                        corpus: COLLECTION_EXTERNAL,
                    });
                    for (caller, file_path, line) in batch.iter().take(n) {
                        results.push(MemoryResult {
                            path: file_path.clone(),
                            snippet: format!("{caller} calls {source} at line {line}"),
                            rank: 1.0,
                            corpus: COLLECTION_EXTERNAL,
                        });
                    }
                    if batch.len() > n {
                        let remaining = batch.len() - n;
                        results.push(truncation_marker("callers", &source, remaining));
                    }
                }
                return Ok(results);
            }
            let mut results: Vec<MemoryResult> = callers
                .into_iter()
                .skip(offset)
                .take(n)
                .map(|(caller, file_path, line)| MemoryResult {
                    path: file_path,
                    snippet: format!("{} calls {} at line {}", caller, symbol, line),
                    rank: 1.0,
                    corpus: COLLECTION_EXTERNAL,
                })
                .collect();
            if offset + results.len() < total {
                let remaining = total - offset - results.len();
                results.push(truncation_marker("callers", symbol, remaining));
            }
            Ok(results)
        }
        "called_by" => {
            // Find what this symbol calls.
            //
            // #1091: `call_edges.caller_symbol` is BARE by construction —
            // both extractors record the enclosing function's own name — so a
            // qualified query (`Type::method`, `module.func`) can only resolve
            // through its tail. Exact first (a bare query resolves here and
            // behaves exactly as before), then the tail when the query is
            // qualified. `resolved` is what the lines and the truncation
            // marker name, so the answer says which symbol was actually
            // walked rather than echoing a path that matched nothing.
            let mut callees = store.query_callees_of(symbol)?;
            let mut resolved = symbol;
            if callees.is_empty() && is_qualified(symbol) {
                let tail = bare_tail(symbol);
                callees = store.query_callees_of(tail)?;
                resolved = tail;
            }
            let total = callees.len();
            let mut results: Vec<MemoryResult> = callees
                .into_iter()
                .skip(offset)
                .take(n)
                .map(|(callee, file_path, line)| MemoryResult {
                    path: file_path,
                    snippet: format!("{} calls {} at line {}", resolved, callee, line),
                    rank: 1.0,
                    corpus: COLLECTION_EXTERNAL,
                })
                .collect();
            if offset + results.len() < total {
                let remaining = total - offset - results.len();
                results.push(truncation_marker("callees", resolved, remaining));
            }
            Ok(results)
        }
        "impact" => {
            // Transitive callers, indented by depth, breadth-capped (#89).
            //
            // #1091: the recursive seed already matches a stored callee by
            // exact name OR by bare tail (#1071), so a qualified query lands
            // on a dotted edge directly — but a graph that stores the bare
            // form needs the tail, exactly as `called_by` does. `resolved`
            // names what was actually walked.
            let mut rows = store.query_transitive_callers(symbol, IMPACT_MAX_DEPTH)?;
            let mut resolved = symbol;
            if rows.is_empty() && is_qualified(symbol) {
                let tail = bare_tail(symbol);
                rows = store.query_transitive_callers(tail, IMPACT_MAX_DEPTH)?;
                resolved = tail;
            }
            let total = rows.len();
            let mut results: Vec<MemoryResult> = rows
                .into_iter()
                .skip(offset)
                .take(MAX_IMPACT_ROWS.min(n))
                .map(|(caller, file_path, line, depth)| MemoryResult {
                    path: file_path,
                    snippet: format!(
                        "{indent}{caller} calls {resolved} at line {line} (depth {depth})",
                        indent = "  ".repeat(depth.saturating_sub(1))
                    ),
                    rank: 1.0,
                    corpus: COLLECTION_EXTERNAL,
                })
                .collect();
            if offset + results.len() < total {
                let remaining = total - offset - results.len();
                results.push(truncation_marker("transitive callers", resolved, remaining));
            }
            Ok(results)
        }
        "implements" | "defined_in" => {
            // Find symbol definitions.
            //
            // #1091: `symbols.symbol_name` holds a bare function/method/type
            // name (imports keep their full path), so — exactly as in
            // `called_by` — a qualified query resolves through its tail. Exact
            // first keeps bare queries byte-identical to before; `resolved` is
            // what the lines name.
            let mut symbols = store.query_symbols_by_name(symbol)?;
            let mut resolved = symbol;
            if symbols.is_empty() && is_qualified(symbol) {
                let tail = bare_tail(symbol);
                symbols = store.query_symbols_by_name(tail)?;
                resolved = tail;
            }
            let total = symbols.len();
            let mut results: Vec<MemoryResult> = symbols
                .into_iter()
                .skip(offset)
                .take(n)
                .map(|(kind, file_path, start_line, end_line)| MemoryResult {
                    path: file_path,
                    snippet: format!(
                        "{} {} defined at lines {}-{}",
                        kind, resolved, start_line, end_line
                    ),
                    rank: 1.0,
                    corpus: COLLECTION_EXTERNAL,
                })
                .collect();
            if offset + results.len() < total {
                let remaining = total - offset - results.len();
                results.push(truncation_marker("definitions", resolved, remaining));
            }
            Ok(results)
        }
        _ => Ok(vec![]),
    }
}

/// Mega-set threshold for caller listings (#89): above this many callers the
/// one-line-per-caller listing would blow the response budget (measured live:
/// `to_string` has 5404 callers), so the listing collapses to a per-file
/// rollup the model can target.
#[cfg(feature = "code-graph")]
pub(crate) const MAX_CALLER_LINE_ROWS: usize = 500;

/// The trailing truncation line for a structural listing (#89): silent
/// truncation on mega-symbols hid most of the answer; when anything is cut,
/// the listing says how much remains and how to page to it. Rendered as a
/// result with an empty path — the formatter prints it bare.
#[cfg(feature = "code-graph")]
pub(crate) fn truncation_marker(kind: &str, symbol: &str, remaining: usize) -> MemoryResult {
    MemoryResult {
        path: String::new(),
        snippet: format!(
            "… and {remaining} more {kind} of {symbol} (re-query with higher n or offset)"
        ),
        rank: 1.0,
        corpus: COLLECTION_EXTERNAL,
    }
}

/// Per-file rollup of a mega caller set (#89): one line per file with its
/// call-site count, sorted by file, plus the total line. Keeps a 5k-caller
/// answer at ~tens of lines and gives the model a file to target.
#[cfg(feature = "code-graph")]
fn caller_rollup(callers: Vec<(String, String, usize)>, symbol: &str) -> Vec<MemoryResult> {
    use std::collections::BTreeMap;

    let total = callers.len();
    let mut by_file: BTreeMap<String, usize> = BTreeMap::new();
    for (_, file, _) in callers {
        *by_file.entry(file).or_default() += 1;
    }
    let mut results: Vec<MemoryResult> = by_file
        .into_iter()
        .map(|(file, count)| MemoryResult {
            path: file,
            snippet: format!("{count} call sites of {symbol}"),
            rank: 1.0,
            corpus: COLLECTION_EXTERNAL,
        })
        .collect();
    // Rollup totals read differently from a paged remainder: nothing was
    // shown per-line, so the line states the full count (HQ amendment #89).
    results.push(MemoryResult {
        path: String::new(),
        snippet: format!(
            "… {total} total callers of {symbol} (per-file rollup; target a file for detail)"
        ),
        rank: 1.0,
        corpus: COLLECTION_EXTERNAL,
    });
    results
}

/// Hybrid search across ALL collections in the store: FTS5 (BM25) + vector
/// (cosine) via RRF.
///
/// Kept collection-wide so existing callers (e.g. a2a debate context) see
/// everything. Scope-specific variants: `search_memory`, `search_brain`,
/// `search_external` (#1051).
///
/// Falls back to FTS-only when the embedding engine is unavailable.
/// Returns up to `n` results sorted by relevance.
pub async fn search(
    store: &'static Mutex<Store>,
    query: &str,
    n: usize,
) -> Result<Vec<MemoryResult>, String> {
    // Refresh brain files whose mtime moved since indexing (#1018). The index
    // was a boot-time snapshot, so a rule written mid-session was invisible
    // here until the next restart — precisely when a duplicate check needs it.
    // Stat-only for unchanged files, single-flight guarded, never fatal.
    super::freshness::refresh_stale_brain_files().await;
    search_core(store, query, n, None).await
}

/// Hybrid search over the memory-log collection only (#1051 `scope="history"`,
/// the default; the pre-#1214 spelling `memory` still maps here).
pub(crate) async fn search_memory(
    store: &'static Mutex<Store>,
    query: &str,
    n: usize,
) -> Result<Vec<MemoryResult>, String> {
    search_core(store, query, n, Some(COLLECTION_MEMORY)).await
}

/// Hybrid search over the EXTERNAL collection (#1051 `scope="files"`; the
/// pre-#1214 spelling `external` still maps here).
///
/// Tier-1 freshness (ADR-002): after the first pass, refresh any hit whose
/// mtime moved and re-query once, so an in-place edit is reflected. The
/// tier-2 sweep handles additions and deletions; this catches content edits
/// that don't bump the parent directory's mtime.
///
/// Structural queries (code-graph feature): "who calls X", "what does X call",
/// etc. route to the symbol graph instead of BM25+vector search.
pub(crate) async fn search_external(
    store: &'static Mutex<Store>,
    query: &str,
    n: usize,
    offset: usize,
) -> Result<Vec<MemoryResult>, String> {
    // Check for structural query (code-graph feature). Offset applies ONLY
    // here — ranked FTS/vector pagination is by rank, not by window (#89).
    #[cfg(feature = "code-graph")]
    if let Some((query_type, symbol)) = detect_structural_query(query) {
        let store_lock = store
            .lock()
            .map_err(|e| format!("Store lock poisoned: {e}"))?;
        return search_symbol_graph(&store_lock, &query_type, &symbol, n, offset);
    }
    let _ = offset; // ranked path: offset deliberately unused
    let results = search_core(store, query, n, Some(COLLECTION_EXTERNAL)).await?;
    let paths: Vec<String> = results.iter().map(|r| r.path.clone()).collect();
    if super::freshness::refresh_stale_external(&paths).await > 0 {
        return search_core(store, query, n, Some(COLLECTION_EXTERNAL)).await;
    }
    Ok(results)
}

/// Core hybrid search over one collection, or all collections when
/// `collection` is `None`.
pub(crate) async fn search_core(
    store: &'static Mutex<Store>,
    query: &str,
    n: usize,
    collection: Option<&'static str>,
) -> Result<Vec<MemoryResult>, String> {
    let fts_query = sanitize_fts_query(query);
    if fts_query.is_empty() {
        return Ok(vec![]);
    }
    // #1129: when the AND of the content terms matches nothing (one term is
    // absent from the corpus), retry once as OR over the same terms.
    let or_fts_query = sanitize_fts_query_or(query);

    let query_owned = query.to_string();

    // API path: embed query via HTTP before entering spawn_blocking
    let api_embedding = if embedding_api_configured() {
        match embed_query_api(query).await {
            Ok(emb) => Some(emb),
            Err(e) => {
                tracing::warn!("API embedding failed for query, falling back to FTS-only: {e}");
                None
            }
        }
    } else {
        None
    };

    tokio::task::spawn_blocking(move || {
        // Local engine path: embed query via GGUF
        let query_embedding: Option<Vec<f32>> = if !embedding_api_configured() {
            engine_if_ready().and_then(|em| {
                em.lock()
                    .ok()
                    .and_then(|mut e| e.embed_query(&query_owned).ok().map(|r| r.embedding))
            })
        } else {
            api_embedding // Use the pre-fetched API embedding
        };

        // Store lock → search
        let store = store
            .lock()
            .map_err(|e| format!("Store lock poisoned: {e}"))?;
        let home = crate::config::opencrabs_home();

        let fts_results = fts_with_or_fallback(&fts_query, or_fts_query.as_deref(), |q| {
            store
                .search_fts(q, n, collection)
                .map_err(|e| format!("FTS search failed: {e}"))
        })?;

        // Hybrid path: combine FTS + vector results via Reciprocal Rank Fusion
        if let Some(ref query_emb) = query_embedding {
            // Chunk-aware (#998): a vector search that joins on
            // `hash || '_0'` only ever sees a document's first chunk, which
            // would make chunked embeddings write-only.
            let db_path = super::store::memory_dir().join("memory.db");
            let vec_hits = super::vector_search::search_chunks(&db_path, query_emb, n, collection)
                .unwrap_or_default();

            if !vec_hits.is_empty() {
                let fts_tuples =
                    results_to_tuples_for(&store, &home, &fts_results, Some(&fts_query));
                let vec_tuples = chunk_hits_to_tuples(&store, &home, &vec_hits);
                let rrf = hybrid_search_rrf(fts_tuples, vec_tuples, 60);

                return Ok(rrf
                    .into_iter()
                    .take(n)
                    .map(|r| MemoryResult {
                        path: r.file,
                        snippet: extract_snippet(&r.body, &fts_query, 200),
                        rank: r.score,
                        corpus: collection.unwrap_or(""),
                    })
                    .collect());
            }
        }

        // FTS-only fallback
        Ok(fts_results
            .iter()
            .map(|r| {
                let snippet = match store.get_document(&r.doc.collection_name, &r.doc.path) {
                    Ok(Some(doc)) => {
                        let body = doc.body.as_deref().unwrap_or("");
                        extract_snippet(body, &fts_query, 200)
                    }
                    _ => r.doc.title.clone(),
                };
                MemoryResult {
                    path: resolve_path(&home, &r.doc.collection_name, &r.doc.path),
                    snippet,
                    rank: r.score,
                    corpus: collection.unwrap_or(""),
                }
            })
            .collect())
    })
    .await
    .map_err(|e| format!("spawn_blocking failed: {e}"))?
}

/// FTS-only search over the brain-file collection (no vector overhead).
///
/// Sub-millisecond BM25 over the indexed brain files (SOUL/USER/AGENTS/TOOLS/
/// CODE/SECURITY/MEMORY/BOOT/HEARTBEAT). Used by the harness brain-hints layer
/// (#767) to inject relevant guidance into tool errors and `tool_search`
/// results without paying the embedding round-trip the hybrid `search` does.
pub async fn search_brain(
    store: &'static Mutex<Store>,
    query: &str,
    n: usize,
) -> Result<Vec<MemoryResult>, String> {
    // Refresh brain files whose mtime moved since indexing (#1018). The index
    // was a boot-time snapshot, so a rule written mid-session was invisible
    // here until the next restart — precisely when a duplicate check needs it.
    // Stat-only for unchanged files, single-flight guarded, never fatal.
    super::freshness::refresh_stale_brain_files().await;

    let fts_query = sanitize_fts_query(query);
    if fts_query.is_empty() {
        return Ok(vec![]);
    }
    // #1129: same AND-then-OR fallback as `search_core`.
    let or_fts_query = sanitize_fts_query_or(query);

    tokio::task::spawn_blocking(move || {
        let store = store
            .lock()
            .map_err(|e| format!("Store lock poisoned: {e}"))?;
        let home = crate::config::opencrabs_home();

        let fts_results = fts_with_or_fallback(&fts_query, or_fts_query.as_deref(), |q| {
            store
                .search_fts(q, n, Some(COLLECTION_BRAIN))
                .map_err(|e| format!("FTS search failed: {e}"))
        })?;

        Ok(fts_results
            .iter()
            .map(|r| {
                let snippet = match store.get_document(&r.doc.collection_name, &r.doc.path) {
                    Ok(Some(doc)) => {
                        let body = doc.body.as_deref().unwrap_or("");
                        // #1180: a whole section, not a 200-char window.
                        brain_snippet(body, &fts_query)
                    }
                    _ => r.doc.title.clone(),
                };
                MemoryResult {
                    path: resolve_path(&home, &r.doc.collection_name, &r.doc.path),
                    snippet,
                    rank: r.score,
                    corpus: COLLECTION_BRAIN,
                }
            })
            .collect())
    })
    .await
    .map_err(|e| format!("spawn_blocking failed: {e}"))?
}

/// Convert chunk hits to RRF tuple format: (file_path, display_path, title, body).
///
/// The BODY is the whole document, not the matching chunk. The chunk decided
/// WHICH document is relevant; the caller still snippets the full text, and
/// handing back only the chunk would lose the surrounding context that makes a
/// snippet readable.
fn chunk_hits_to_tuples(
    store: &Store,
    home: &Path,
    hits: &[super::vector_search::ChunkHit],
) -> Vec<(String, String, String, String)> {
    hits.iter()
        .map(|h| {
            let file_path = resolve_path(home, &h.collection, &h.path);
            let body = store
                .get_document(&h.collection, &h.path)
                .ok()
                .flatten()
                .and_then(|d| d.body)
                .unwrap_or_default();
            (file_path.clone(), file_path, h.title.clone(), body)
        })
        .collect()
}

/// One RRF candidate: `(file_path, display_path, title, body)`.
pub(crate) type FusionTuple = (String, String, String, String);

/// The two candidate lists the shipped fusion consumes, built exactly the way
/// [`search_core`] builds them (#981).
///
/// Exposed so the retrieval-ablation driver can fuse the same lists itself and
/// the parity guard can compare its ranking against `search_core`'s. The two
/// construction calls are repeated rather than shared on purpose: if
/// `search_core`'s construction changes, the driver drifts away from it and the
/// parity check fails — which is exactly what that guard exists to catch.
pub(crate) fn hybrid_candidate_lists(
    store: &Store,
    home: &Path,
    fts_results: &[SearchResult],
    fts_query: &str,
    vec_hits: &[super::vector_search::ChunkHit],
) -> (Vec<FusionTuple>, Vec<FusionTuple>) {
    (
        results_to_tuples_for(store, home, fts_results, Some(fts_query)),
        chunk_hits_to_tuples(store, home, vec_hits),
    )
}

/// Convert SearchResults to RRF tuple format: (file_path, display_path, title,
/// body), narrowing each hit to its best matching chunk when a query is given
/// (#1000).
///
/// `search_fts` matches whole documents, so without this the lexical half of
/// hybrid search ranks files while the vector half ranks chunks, and RRF fuses
/// two lists describing different units. Passing the query narrows the body to
/// the passage that earned the hit, which is also what the snippet should be
/// cut from.
fn results_to_tuples_for(
    store: &Store,
    home: &Path,
    results: &[SearchResult],
    query: Option<&str>,
) -> Vec<(String, String, String, String)> {
    results
        .iter()
        .map(|r| {
            let file_path = resolve_path(home, &r.doc.collection_name, &r.doc.path);
            let full = store
                .get_document(&r.doc.collection_name, &r.doc.path)
                .ok()
                .flatten()
                .and_then(|d| d.body)
                .unwrap_or_default();
            let body = match query.and_then(|q| super::chunk_fts::best_chunk(&full, q)) {
                Some((_, chunk)) => chunk,
                None => full,
            };
            (
                file_path,
                r.doc.display_path.clone(),
                r.doc.title.clone(),
                body,
            )
        })
        .collect()
}

/// Resolve filesystem path for a search result based on its collection.
pub(crate) fn resolve_path(home: &Path, collection: &str, doc_path: &str) -> String {
    if collection == COLLECTION_EXTERNAL {
        // External documents are keyed by ABSOLUTE path (#1051): the stored
        // path IS the filesystem path. Rebuilding it as home/memory/<key>
        // would point every external hit at a nonexistent file, so pass it
        // through unchanged (mine map #3).
        //
        // (#89) When the absolute path sits under a configured [memory]
        // extra_paths root, emit it relative to that root instead — the
        // shared prefix is the same on every hit and drowns the informative
        // part. Paths outside every configured root pass through unchanged.
        for ep in extra_paths_config() {
            let root = ep.path().trim_end_matches('/');
            if let Some(rest) = doc_path
                .strip_prefix(root)
                .filter(|rest| rest.starts_with('/'))
            {
                return rest[1..].to_string();
            }
        }
        return doc_path.to_string();
    }
    let p = if collection == COLLECTION_BRAIN {
        home.join(doc_path)
    } else {
        home.join("memory").join(doc_path)
    };
    p.to_string_lossy().to_string()
}

/// English stopwords dropped before building an FTS5 expression (#1129).
///
/// A natural-language query is mostly function words. Quoted as
/// `"where" "is" "the"` they carry full BM25 weight and drown the content
/// terms, so the lexical leg ranks the wrong document first. Dropping them
/// leaves the AND of the surviving content terms, which is what the query
/// actually meant. One module-level table, so there is exactly one place to
/// extend it.
static FTS_STOPWORDS: &[&str] = &[
    "a", "an", "and", "are", "as", "at", "be", "by", "did", "do", "does", "for", "from", "how",
    "in", "is", "it", "its", "of", "on", "or", "that", "the", "their", "there", "this", "to",
    "was", "were", "what", "when", "where", "which", "who", "why", "with",
];

/// Shortest token kept in an FTS expression (#1129).
const FTS_MIN_TERM_LEN: usize = 2;

/// True when a quote-stripped token is a stopword or shorter than
/// [`FTS_MIN_TERM_LEN`]. Compared case-insensitively.
fn is_fts_noise(token: &str) -> bool {
    if token.chars().count() < FTS_MIN_TERM_LEN {
        return true;
    }
    let lower = token.to_lowercase();
    FTS_STOPWORDS.contains(&lower.as_str())
}

/// The content terms of a query: quote-stripped tokens that survive the
/// stopword and minimum-length filter, in query order. The one place the
/// filter is applied, so the AND and OR expressions can never disagree about
/// which terms count.
fn fts_content_terms(query: &str) -> Vec<String> {
    query
        .split_whitespace()
        .map(|w| w.chars().filter(|c| *c != '"').collect::<String>())
        .filter(|clean| !clean.is_empty() && !is_fts_noise(clean))
        .collect()
}

/// Quote each term for FTS5 and join with `sep` (an implicit-AND separator is
/// `" "`, the OR separator is `" OR "`). `None` when no content term survives.
fn fts_expression(terms: &[String], sep: &str) -> Option<String> {
    if terms.is_empty() {
        return None;
    }
    Some(
        terms
            .iter()
            .map(|t| format!("\"{t}\""))
            .collect::<Vec<_>>()
            .join(sep),
    )
}

/// The pre-#1129 expression: every whitespace token quoted, joined by implicit
/// AND. Kept as the fallback for an all-stopword query, so `what is it` keeps
/// returning results instead of becoming a silent no-result.
fn sanitize_fts_query_raw(query: &str) -> String {
    query
        .split_whitespace()
        .map(|w| {
            let clean: String = w.chars().filter(|c| *c != '"').collect();
            format!("\"{clean}\"")
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// Sanitize a search query for FTS5: strip stopwords, wrap each surviving
/// content word in double quotes to avoid syntax errors from special
/// characters, then join with spaces (implicit AND).
///
/// An all-stopword query falls back to the unfiltered expression (#1129):
/// stripping to nothing would otherwise trip `search_core`'s empty-query
/// early return and turn `what is it` into a silent no-result.
pub(crate) fn sanitize_fts_query(query: &str) -> String {
    fts_expression(&fts_content_terms(query), " ").unwrap_or_else(|| sanitize_fts_query_raw(query))
}

/// OR-joined variant over the content terms, or `None` when no content term
/// survives. The second half of the #1129 AND-then-OR fallback: when one
/// content term is absent from the corpus, AND returns nothing and the OR
/// expression still surfaces the documents the present terms match.
pub(crate) fn sanitize_fts_query_or(query: &str) -> Option<String> {
    fts_expression(&fts_content_terms(query), " OR ")
}

/// Run an FTS query, retrying once as `or_query` when the AND expression
/// returned no rows (#1129). `run` is the caller's own store access, so the
/// store lock and collection filter stay with the caller.
pub(crate) fn fts_with_or_fallback<T>(
    and_query: &str,
    or_query: Option<&str>,
    run: impl Fn(&str) -> Result<Vec<T>, String>,
) -> Result<Vec<T>, String> {
    let hits = run(and_query)?;
    if hits.is_empty()
        && let Some(or_q) = or_query
    {
        return run(or_q);
    }
    Ok(hits)
}

/// Byte offset of the first query term that occurs in `body`, or `0`.
///
/// The MATCH POLICY half of snippet extraction, kept separate from the window
/// arithmetic (#1180) because it is the part that differs between callers:
/// session search centres on the whole query and falls back to the earliest
/// single term, while this one skips FTS operator words.
pub(crate) fn first_match_pos(body: &str, query: &str) -> usize {
    let query_lower = query.to_lowercase();
    let body_lower = body.to_lowercase();

    // Skip FTS operator words: `"in-flight" OR "guard"` would otherwise match
    // the literal `or` that `sanitize_fts_query_or` joins terms with, and the
    // snippet would centre on an arbitrary "or" in the body (#1129).
    for word in query_lower.split_whitespace() {
        let clean: String = word.chars().filter(|c| *c != '"').collect();
        if !clean.is_empty()
            && clean != "or"
            && let Some(pos) = body_lower.find(&clean)
        {
            return pos;
        }
    }
    0
}

/// Extract a snippet from body text around the first query term match.
pub(crate) fn extract_snippet(body: &str, query: &str, max_len: usize) -> String {
    crate::utils::string::window_around(body, first_match_pos(body, query), max_len)
}

/// Budget for the brain snippet: one whole section, heading included (#1180).
///
/// Same 500 as `hints::SNIPPET_CHARS`, and for the same reason: the block cap
/// (900) is unchanged, so this is a quality change and not a budget change. The
/// section is chosen WHOLE and then capped, so the failure mode degrades to "a
/// shorter rule, cut at a line boundary and marked" rather than "a fragment of
/// one cut mid-word", which is what the 200-character window produced.
pub(crate) const BRAIN_SNIPPET_CHARS: usize = 500;

/// The snippet for one brain-file hit: the COMPLETE section that matched.
///
/// FTS has already decided this file is relevant, so the only remaining job is
/// which part of it to show. `brain_sections::find_sections_with` is exactly
/// that primitive — the same one `load_brain_file` uses when the model asks for
/// a file with a query — so the two surfaces quote a file the same way instead
/// of each having its own idea of what a relevant passage is.
///
/// `min_hits = 1` is the right bar here and `section_rank::Ranked` is the wrong
/// tool: the ranker is tuned for automatic per-turn recall against a whole file
/// (its floor is `RECALL_MIN_SCORE`, and it applies a heading boost), whereas
/// this path has already had FTS judge the file relevant. Scoring the passage
/// again would be a second opinion nobody asked for, and a stricter one than the
/// decision it is second-guessing.
///
/// A heading-less file is not special-cased: `split_sections` yields one section
/// spanning the whole body, so it is capped like any other and can never hand
/// back the entire document.
///
/// The one fallback is a document-level FTS match with NO section containing a
/// query term — a short token, or a term split across a section boundary. There
/// is no whole section to quote there, so it centres the shared window on the
/// first match instead of inventing one.
pub(crate) fn brain_snippet(body: &str, query: &str) -> String {
    if let Some(section) =
        crate::brain::brain_sections::find_sections_with(body, query, 1, BRAIN_SNIPPET_CHARS, 1)
            .sections
            .first()
    {
        let rendered = section.render();
        // A heading-less file is ONE section covering the whole body; it still
        // goes through the same line-boundary cap, so it can never hand back
        // the entire document.
        if !rendered.trim().is_empty() {
            return crate::utils::string::truncate_at_line(&rendered, BRAIN_SNIPPET_CHARS);
        }
    }
    // Degenerate case: FTS matched the document but no section contains a query
    // term (short tokens, or terms that only appear across section boundaries).
    // There is no whole section to quote, so this centres the shared window on
    // the first match rather than inventing a section that does not exist.
    crate::utils::string::window_around(body, first_match_pos(body, query), BRAIN_SNIPPET_CHARS)
}

// ---------------------------------------------------------------------------
// Reciprocal Rank Fusion
// ---------------------------------------------------------------------------

/// One fused hybrid-search hit.
pub struct RrfResult {
    pub file: String,
    pub display_path: String,
    pub title: String,
    pub body: String,
    pub score: f64,
}

/// Combine two ranked lists (FTS, vector) with Reciprocal Rank Fusion.
///
/// RRF score = sum(weight / (k + rank + 1)) across the lists a document
/// appears in; k=60 is the standard balance between top and lower ranks.
/// Position-aware bonuses protect top retrieval results from disagreement
/// between the two halves: rank 1-3 get 0.08, rank 4-10 get 0.04, rank
/// 11-20 get 0.01. These numbers are ranking behavior, not decoration —
/// they shipped with the first hybrid search and stayed.
pub fn hybrid_search_rrf(
    fts_results: Vec<(String, String, String, String)>,
    vec_results: Vec<(String, String, String, String)>,
    k: usize,
) -> Vec<RrfResult> {
    use std::collections::HashMap;

    let mut scores: HashMap<String, (f64, String, String, String, usize)> = HashMap::new();

    for results in [fts_results, vec_results] {
        for (rank, (file, display_path, title, body)) in results.iter().enumerate() {
            let rrf_score = 1.0 / (k + rank + 1) as f64;

            scores
                .entry(file.clone())
                .and_modify(|(score, _, _, _, best_rank)| {
                    *score += rrf_score;
                    *best_rank = (*best_rank).min(rank);
                })
                .or_insert((
                    rrf_score,
                    display_path.clone(),
                    title.clone(),
                    body.clone(),
                    rank,
                ));
        }
    }

    let mut results: Vec<RrfResult> = scores
        .into_iter()
        .map(|(file, (score, display_path, title, body, best_rank))| {
            let bonus = match best_rank {
                0..=2 => 0.08,   // Top 3: high protection
                3..=9 => 0.04,   // Rank 4-10: medium protection
                10..=19 => 0.01, // Rank 11-20: low protection
                _ => 0.0,
            };

            RrfResult {
                file,
                display_path,
                title,
                body,
                score: score + bonus,
            }
        })
        .collect();

    results.sort_by(|a, b| {
        b.score
            .partial_cmp(&a.score)
            .unwrap_or(std::cmp::Ordering::Equal)
    });

    results
}
