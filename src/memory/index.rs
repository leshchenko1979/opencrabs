//! Indexing — insert memory/brain files into the memory store and generate embeddings.

use super::db::Store;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use super::embedding::{backfill_embeddings, embed_content, embed_content_api};
use super::{COLLECTION_BRAIN, COLLECTION_MEMORY, embedding_api_configured};

/// Brain files loaded from the workspace root (`~/.opencrabs/`).
pub const BRAIN_FILES: &[&str] = &[
    "SOUL.md",
    "USER.md",
    "AGENTS.md",
    "TOOLS.md",
    "CODE.md",
    "SECURITY.md",
    "MEMORY.md",
    "BOOT.md",
    "HEARTBEAT.md",
];

/// Index a single `.md` file into the memory store under the right collection.
///
/// Skips re-indexing if the file's SHA-256 hash hasn't changed.
/// Generates an embedding when the engine is already initialized.
/// FTS-only index of one file: no embedding, no GPU.
///
/// The freshness check on the search path must not enter the embedding
/// backend. llama.cpp's Metal device asserts at process teardown when a
/// resource set is still outstanding, so every extra place that can be
/// embedding when the process exits is another way to abort on shutdown
/// (#1021). Embedding still happens where it always did — startup reindex and
/// the write path — which are bounded and not driven by user input.
///
/// FTS is what ranks a brain search, so refreshing it alone keeps the result
/// correct; a vector row that lags by one restart does not.
pub async fn index_file_fts_only(store: &'static Mutex<Store>, path: &Path) -> Result<(), String> {
    let body = tokio::fs::read_to_string(path)
        .await
        .map_err(|e| format!("Failed to read {}: {e}", path.display()))?;
    let path = path.to_path_buf();
    tokio::task::spawn_blocking(move || {
        let s = store
            .lock()
            .map_err(|e| format!("Store lock poisoned: {e}"))?;
        index_file_sync(&s, collection_for(&path), &path, &body)?;
        Ok::<(), String>(())
    })
    .await
    .map_err(|e| format!("spawn_blocking failed: {e}"))?
}

pub async fn index_file(store: &'static Mutex<Store>, path: &Path) -> Result<(), String> {
    let body = tokio::fs::read_to_string(path)
        .await
        .map_err(|e| format!("Failed to read {}: {e}", path.display()))?;

    let path = path.to_path_buf();
    let body_clone = body.clone();

    // Phase 1: synchronous FTS indexing (blocking)
    let indexed = tokio::task::spawn_blocking(move || {
        let indexed = {
            let s = store
                .lock()
                .map_err(|e| format!("Store lock poisoned: {e}"))?;
            // Brain files live in their own collection, and `search_brain`
            // only looks there. Filing one under COLLECTION_MEMORY created a
            // second row that the next reindex deactivated, while the brain
            // row it should have updated went untouched — so an incremental
            // index of a brain file silently did nothing for brain search
            // (#1018 follow-up).
            index_file_sync(&s, collection_for(&path), &path, &body)?
        };
        Ok::<bool, String>(indexed)
    })
    .await
    .map_err(|e| format!("spawn_blocking failed: {e}"))??;

    // Phase 2: embedding (async for API, blocking for local)
    //
    // #1062: detached, never awaited by the caller. This used to be awaited
    // inline, and write_opencrabs_file awaits index_file, so a slow or
    // blackholed embedding path held the write tool hostage even though
    // Phase 1 FTS (the searchable index) was already complete. The API
    // branch now also has per-call timeouts (embed_via_api), so this task
    // always terminates; anything it misses is caught by the backfill on
    // next reindex. Sequential per-chunk embedding stays sequential within
    // the task.
    if indexed {
        let store_ref = store;
        tokio::spawn(async move {
            if embedding_api_configured() {
                if let Err(e) = embed_content_api(store_ref, &body_clone).await {
                    tracing::warn!("API embedding skipped during index: {e}");
                }
            } else {
                let body_for_embed = body_clone;
                if let Err(e) =
                    tokio::task::spawn_blocking(move || embed_content(store_ref, &body_for_embed))
                        .await
                        .map_err(|e| format!("spawn_blocking failed: {e}"))
                        .and_then(|r| r)
                {
                    tracing::warn!("Embedding skipped during index: {e}");
                }
            }
        });
    }

    Ok(())
}

/// Which collection a path belongs to.
///
/// `reindex` has always split these — daily notes into `COLLECTION_MEMORY`,
/// brain files into `COLLECTION_BRAIN` — but `index_file`, the incremental
/// path, hardcoded memory. Brain files therefore landed in the wrong
/// collection, and `search_brain` never saw them.
pub(crate) fn collection_for(path: &Path) -> &'static str {
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
    if super::BRAIN_FILES.contains(&name) {
        COLLECTION_BRAIN
    } else {
        COLLECTION_MEMORY
    }
}

/// Is `key` a dated daily note — a bare `YYYY-MM-DD.md` basename (#869)?
///
/// Bare basename only, on purpose: archive keys are `archive/YYYY-MM.md` (retired
/// `MEMORY.md` sections, which stay indexed) and a note like
/// `2026-09-07-buttons-verdict-revision.md` is a hand-written note, not a daily
/// log. Shape is checked rather than the date parsed: the question is only
/// whether this is the auto-appended compaction-summary naming, so `9999-99-99.md`
/// counts and `2026-9-7.md` does not.
pub(crate) fn is_dated_daily_note(key: &str) -> bool {
    let Some(stem) = key.strip_suffix(".md") else {
        return false;
    };
    let b = stem.as_bytes();
    b.len() == 10
        && b[4] == b'-'
        && b[7] == b'-'
        && b[..4].iter().all(u8::is_ascii_digit)
        && b[5..7].iter().all(u8::is_ascii_digit)
        && b[8..].iter().all(u8::is_ascii_digit)
}

/// Synchronous inner implementation for indexing a single file into a given collection.
/// Returns `true` if new content was indexed, `false` if hash-skipped.
fn index_file_sync(
    store: &Store,
    collection: &str,
    path: &Path,
    body: &str,
) -> Result<bool, String> {
    let rel_path = path
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| path.to_string_lossy().to_string());
    index_file_sync_keyed(store, collection, &rel_path, body)
}

/// Index one document under an explicit key.
///
/// Brain/memory use the basename (their corpora are single flat dirs); the
/// external collection uses absolute canonical paths so identically-named
/// files in different directories never collide (#1051).
///
/// Returns `true` if content or graph was (re)indexed, `false` if the file was
/// skipped entirely.
pub(crate) fn index_file_sync_keyed(
    store: &Store,
    collection: &str,
    doc_key: &str,
    body: &str,
) -> Result<bool, String> {
    // The corpus parameter itself is feature-gated (its type lives in the
    // `code-graph`-gated `symbol_extractor` module), so the delegating call has
    // to be gated too rather than passing an unconditional `None`. Written as
    // block expressions rather than `return`s so the single surviving arm is
    // the function's tail expression (clippy `needless_return` runs with
    // `-D warnings` in CI).
    #[cfg(feature = "code-graph")]
    {
        index_file_sync_keyed_with_corpus(store, collection, doc_key, body, None)
    }
    #[cfg(not(feature = "code-graph"))]
    {
        index_file_sync_keyed_with_corpus(store, collection, doc_key, body)
    }
}

/// [`index_file_sync_keyed`], with the corpus bash's inter-file callee tier
/// resolves against (#1094).
///
/// The external walk and its sweep are the only callers that pass one: they
/// hold the whole file list, so `oc-ship` calling `oc-ledger` resolves even
/// when the callee has not been indexed yet. Every other caller passes `None`
/// (through the wrapper above) and bash edges resolve against the file's own
/// functions.
#[cfg_attr(not(feature = "code-graph"), allow(unused_variables))]
pub(crate) fn index_file_sync_keyed_with_corpus(
    store: &Store,
    collection: &str,
    doc_key: &str,
    body: &str,
    #[cfg(feature = "code-graph")] corpus: Option<&super::symbol_extractor::BashCorpus>,
) -> Result<bool, String> {
    // #869: dated daily notes are excluded from the index on request. Gated HERE,
    // at the chokepoint, so the post-compaction hook (`context.rs`) and
    // `write_opencrabs_file` cannot re-add one between reindexes. `reindex`'s own
    // walk also skips them — and does not push them into `memory_on_disk` — which
    // is what lets its prune leg deactivate the rows already stored.
    //
    // Clause ORDER is load-bearing: this is the hottest chokepoint in the index,
    // and `index_daily_notes()` parses config.toml off disk on every call. The
    // name-shape test is a few byte comparisons, so checking it FIRST means the
    // config read is paid only for an actual dated note rather than for every
    // file indexed.
    if is_dated_daily_note(doc_key)
        && collection == COLLECTION_MEMORY
        && !super::settings::index_daily_notes()
    {
        return Ok(false);
    }

    let hash = Store::hash_content(body);

    if let Ok(Some((_id, existing_hash, _title))) = store.find_active_document(collection, doc_key)
        && existing_hash == hash
    {
        // Content is unchanged, so the document and FTS rows need no work — but
        // the graph is versioned separately (#489). A stamp behind the current
        // semantics means the rows on disk were written by an older extractor,
        // and nothing else ever revisits an unchanged file, so re-extract the
        // graph alone and report the write.
        //
        // The re-extract's own outcome IS the answer: reporting `true`
        // unconditionally claimed a write that may not have happened, and on a
        // store without the graph tables it claimed it on every pass forever —
        // the missing stamp keeps this gate open, so nothing settles (#1074).
        #[cfg(feature = "code-graph")]
        if super::symbol_extractor::is_parseable_source(doc_key, body)
            && store.graph_semantics_version(doc_key)
                != Some(super::symbol_extractor::GRAPH_SEMANTICS_VERSION)
        {
            return Ok(super::symbol_extractor::extract_and_store_with_corpus(
                store, doc_key, body, corpus,
            ));
        }
        return Ok(false);
    }

    let now = crate::utils::string::utc_timestamp();
    let title = Store::extract_title(body);

    // Replace the document atomically. The old shape ran deactivate_document
    // then insert_document as two auto-commit statements, which left a window
    // in which no reader could see the path as a live document: FTS lost the
    // row (the DELETE trigger fires on active=0), the backfill selected it as
    // needing embedding, and gc_orphans — which used to key "orphan" on
    // active=0 — would have deleted every vector row the old content owned.
    // One transaction closes the window in-process; scoping gc_orphans to
    // "hash referenced by ANY document row" (db.rs) closes it cross-process.
    //
    // The deactivate leg is keyed on old_hash so a racing writer that already
    // swapped the row is left alone; the INSERT .. ON CONFLICT then updates
    // that writer's row instead of resurrecting ours.
    let replaced = match store.find_active_document(collection, doc_key) {
        Ok(Some((_id, existing_hash, _title))) if existing_hash != hash => Some(existing_hash),
        Ok(_) => None,
        Err(e) => return Err(format!("find_active_document: {e}")),
    };

    match replaced {
        Some(old_hash) => {
            // Content first: `documents.hash` carries a foreign key into
            // `content(hash)` and the transaction would fail the very first
            // time a document's bytes change to a hash with no `content` row
            // yet — the common case, since content is only inserted on the
            // None arm. `insert_content` is INSERT OR IGNORE, so on the
            // (rare) already-present hash this is a no-op, and on the
            // common one it is the row the FK needs.
            store
                .insert_content(&hash, body, &now)
                .map_err(|e| format!("Failed to insert content: {e}"))?;
            store
                .replace_document(collection, doc_key, &old_hash, &title, &hash, &now)
                .map_err(|e| format!("Failed to replace document: {e}"))?;
        }
        None => {
            // New document, or the row already holds this hash (the
            // unchanged-content early return above handles that case): plain
            // insert, same ON CONFLICT semantics as before.
            store
                .insert_content(&hash, body, &now)
                .map_err(|e| format!("Failed to insert content: {e}"))?;
            store
                .insert_document(collection, doc_key, &title, &hash, &now, &now)
                .map_err(|e| format!("Failed to insert document: {e}"))?;
        }
    }

    // Symbol-graph chokepoint: every indexing path funnels through here, so
    // extracting at this one spot covers the cold external walk, the periodic
    // sweep, and lazy refreshes alike (feature-gated; the gate is the shared
    // `is_parseable_source` predicate, so `.rs`, `.py`, `.md` and `.sh` can
    // never drift apart).
    //
    // One gate, several kinds of graph. A source file is dispatched by
    // `Language::for_source`, which takes the body as well as the path: half
    // the bash corpus is extensionless, so the shebang on line 1 is the only
    // way to recognise it (#1094). `.rs`/`.py` to a call-graph walk, `.md` to
    // the reference walk (#1074, heading symbols and `imports` rows, never a
    // call edge — prose calls nothing), bash to its closed-world walk. The
    // split lives in the dispatch table rather than in a second predicate
    // here, because a second predicate would have to be kept in step at both
    // call sites, which is exactly the drift `is_parseable_source` exists to
    // prevent.
    #[cfg(feature = "code-graph")]
    if super::symbol_extractor::is_parseable_source(doc_key, body) {
        super::symbol_extractor::extract_and_store_with_corpus(store, doc_key, body, corpus);
    }

    tracing::debug!("Indexed {collection} document: {doc_key}");
    Ok(true)
}

/// Collect archived memory files under `<memory_dir>/archive/*.md` (#1657).
///
/// Returns `(doc_key, path)` pairs where `doc_key` is `archive/<basename>`.
/// The prefix keeps archive keys distinct from the flat basename keys the
/// daily walk uses, so a top-level note and an archived month can never
/// collide (same reasoning as #1051's absolute external keys). Non-recursive
/// by design: the archive pass writes flat monthly files. Sorted for
/// deterministic logs and tests.
pub(crate) fn archive_memory_files(memory_dir: &Path) -> Vec<(String, PathBuf)> {
    let dir = memory_dir.join("archive");
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return Vec::new();
    };
    let mut files: Vec<(String, PathBuf)> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_file() && p.extension().and_then(|s| s.to_str()) == Some("md"))
        .filter_map(|p| {
            let name = p.file_name()?.to_string_lossy().to_string();
            Some((format!("archive/{name}"), p))
        })
        .collect();
    files.sort_by(|a, b| a.0.cmp(&b.0));
    files
}

/// Walk `~/.opencrabs/memory/*.md`, `memory/archive/*.md` (#1657) and
/// `~/.opencrabs/*.md` brain files, indexing all.
///
/// Also deactivates entries for files that no longer exist on disk.
/// After indexing, backfills embeddings for any documents missing them.
/// Returns the number of files indexed.
pub async fn reindex(store: &'static Mutex<Store>) -> Result<usize, String> {
    let home = crate::config::opencrabs_home();
    let dir = home.join("memory");
    let mut indexed = 0usize;
    let mut memory_on_disk: Vec<String> = Vec::new();
    let mut brain_on_disk: Vec<String> = Vec::new();

    // --- Index daily memory logs ---
    // #869: `index_daily_notes = false` skips dated notes entirely — no index call
    // AND no `memory_on_disk` push. The push is the load-bearing half: the prune
    // leg below deactivates every stored memory path absent from this list, so
    // skipping the push is what removes the rows already in the store. Pushing
    // them while declining to index would leave them active and stale.
    let daily_notes_indexed = super::settings::index_daily_notes();
    if dir.exists() {
        let entries =
            std::fs::read_dir(&dir).map_err(|e| format!("Failed to read memory dir: {e}"))?;

        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|s| s.to_str()) == Some("md") {
                let rel = path
                    .file_name()
                    .map(|n| n.to_string_lossy().to_string())
                    .unwrap_or_default();

                if !daily_notes_indexed && is_dated_daily_note(&rel) {
                    continue;
                }

                memory_on_disk.push(rel);

                if let Err(e) = index_file(store, &path).await {
                    tracing::warn!("Failed to index {}: {}", path.display(), e);
                } else {
                    indexed += 1;
                }
            }
        }
    }

    // --- Index archived memory (memory/archive/*.md, #1657) ---
    // The archive pass retires cold MEMORY.md sections into flat monthly
    // files under memory/archive/. Without this second walk they would be
    // invisible to memory_search and archiving would be deletion in
    // disguise. Keyed `archive/<name>` so they never collide with top-level
    // daily notes; prune below reconciles them via the same memory_on_disk
    // list. FTS-only here, embeddings ride the backfill like external paths.
    for (key, path) in archive_memory_files(&dir) {
        memory_on_disk.push(key.clone());
        let body = match tokio::fs::read_to_string(&path).await {
            Ok(b) => b,
            Err(e) => {
                tracing::warn!("Failed to read archive file {}: {e}", path.display());
                continue;
            }
        };
        let result: Result<bool, String> = tokio::task::spawn_blocking({
            let key = key.clone();
            move || {
                let store = store
                    .lock()
                    .map_err(|e| format!("Store lock poisoned: {e}"))?;
                index_file_sync_keyed(&store, COLLECTION_MEMORY, &key, &body)
            }
        })
        .await
        .map_err(|e| format!("spawn_blocking failed: {e}"))?;
        match result {
            Ok(_) => indexed += 1,
            Err(e) => tracing::warn!("Failed to index archive file {key}: {e}"),
        }
    }

    // --- Index brain workspace files ---
    for &name in BRAIN_FILES {
        let path = home.join(name);
        if path.exists() {
            let body = match tokio::fs::read_to_string(&path).await {
                Ok(b) if !b.trim().is_empty() => b,
                _ => continue,
            };
            brain_on_disk.push(name.to_string());

            let result: Result<bool, String> = tokio::task::spawn_blocking({
                let path = path.clone();
                move || {
                    let store = store
                        .lock()
                        .map_err(|e| format!("Store lock poisoned: {e}"))?;
                    index_file_sync(&store, COLLECTION_BRAIN, &path, &body)
                }
            })
            .await
            .map_err(|e| format!("spawn_blocking failed: {e}"))?;

            match result {
                Ok(_) => indexed += 1,
                Err(e) => tracing::warn!("Failed to index brain file {name}: {e}"),
            }
        }
    }

    // --- Prune deleted files from both collections ---
    let prune_result: Result<(), String> = tokio::task::spawn_blocking({
        move || {
            let store = store
                .lock()
                .map_err(|e| format!("Store lock poisoned: {e}"))?;

            if let Ok(db_paths) = store.get_active_document_paths(COLLECTION_MEMORY) {
                for db_path in &db_paths {
                    if !memory_on_disk.contains(db_path) {
                        let _ = store.deactivate_document(COLLECTION_MEMORY, db_path);
                        tracing::debug!("Pruned missing memory file: {}", db_path);
                    }
                }
            }

            if let Ok(db_paths) = store.get_active_document_paths(COLLECTION_BRAIN) {
                for db_path in &db_paths {
                    if !brain_on_disk.contains(db_path) {
                        let _ = store.deactivate_document(COLLECTION_BRAIN, db_path);
                        tracing::debug!("Pruned missing brain file: {}", db_path);
                    }
                }
            }

            Ok(())
        }
    })
    .await
    .map_err(|e| format!("spawn_blocking failed: {e}"))?;

    if let Err(e) = prune_result {
        tracing::warn!("Memory prune failed: {e}");
    }

    // --- Index external paths (#1051) ---
    // FTS-only here; embeddings ride the backfill below. The report carries
    // every problem (missing / unreadable / nested roots) so nothing is
    // silent. The periodic sweep reuses this same path, so extra_paths
    // config changes reconcile within one interval (Q15) and file deletion
    // is covered by the same prune.
    let external_report = match tokio::task::spawn_blocking({
        move || {
            let store = store
                .lock()
                .map_err(|e| format!("Store lock poisoned: {e}"))?;
            Ok::<_, String>(super::external::reindex_external(&store))
        }
    })
    .await
    {
        Ok(Ok(r)) => r,
        Ok(Err(e)) => {
            tracing::warn!("memory: external reindex failed: {e}");
            super::external::ExternalReport::default()
        }
        Err(e) => {
            tracing::warn!("memory: external reindex join failed: {e}");
            super::external::ExternalReport::default()
        }
    };
    external_report.log();
    indexed += external_report.indexed;

    // --- Backfill embeddings for documents missing them ---
    if embedding_api_configured() {
        // Network-bound, so it runs detached rather than holding the reindex.
        // Anything this pass misses is picked up by the periodic sweep (#1069).
        tokio::spawn(async move {
            super::embedding::run_api_backfill(store).await;
        });
    } else {
        // Local path: use GGUF engine (blocking)
        tokio::task::spawn_blocking(move || backfill_embeddings(store))
            .await
            .map_err(|e| format!("spawn_blocking failed: {e}"))?;
    }

    tracing::info!("Memory reindex complete: {} files", indexed);
    Ok(indexed)
}
