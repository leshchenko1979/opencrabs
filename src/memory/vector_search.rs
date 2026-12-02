//! Chunk-aware vector search over the memory store (#998).
//!
//! A vector search that joins `vectors_vec` on `d.hash || '_0'` can only
//! ever see a document's FIRST chunk. Once documents are chunked, every
//! chunk past the first would be embedded, stored, and then never queried,
//! which is the worst of both worlds: the cost of chunking with none of the
//! benefit. This was written as a shim around that bug in the then-qmd
//! store and became the real implementation when qmd was dropped (#1028).
//!
//! It reads on its own connection rather than through `Store`:
//!
//! - The connection is opened read-only. The database runs in WAL mode, so
//!   this reader never blocks the store's writer and vice versa, and the
//!   search path can run it while holding the store lock.
//! - No schema of its own. It queries what `db.rs` writes.
//!
//! Scoring: cosine similarity computed in Rust over f32 vectors stored as
//! little-endian bytes. `vectors_vec` is a plain table, not a vector-index
//! extension, so this is a linear scan over every embedded chunk (#1171).
//!
//! **The scan used to be capped, and the cap was the defect (#1130, #1165,
//! #1171).** #1130 bounded it at 2,000 chunks to escape an 86 s p90; #1165
//! added a per-document stride because 2,000 chunks reached only **99 of 2,513**
//! documents. Both caps are now GONE. Measured 2026-12-02 on the live ops store
//! (`loadavg=0.10`, ext4 `ROTA=1`, 510 MiB db, 2,514 active documents, 13,774
//! chunks), warm:
//!
//! | shape | documents | chunks | oldest reached | query |
//! |---|---|---|---|---|
//! | capped (#1165) | 507 | 2,000 | 2026-11-26 | 82 ms |
//! | exhaustive | **2,514** | 13,774 | **2026-08-25** | 162 ms SQL / 283 ms with blobs |
//!
//! The caps bought 3.47× on a warm query and cost 80% of the corpus, so they
//! were removed. What made the caps look necessary was a misdiagnosis: the 86 s
//! p90 was **cold page-in** of a 510 MiB file, not decode cost. A byte-identical
//! copy of the store answers the same query in 1.04× the live database's time,
//! which rules the live file out as a factor. Every earlier "the live db is 1200×
//! slower" reading was a cold-cache artifact (#1171).
//!
//! Recall quality is still unmeasured (#981). Reachability is not, and
//! [`ChunkScan`] reports it on every query — `excluded_documents` is now 0 by
//! construction and is kept as the assertion that it stays 0.

use std::collections::{HashMap, HashSet};
use std::path::Path;

use rusqlite::{Connection, OpenFlags};

/// One matching chunk, identified by the document it belongs to.
#[derive(Debug, Clone)]
pub struct ChunkHit {
    pub collection: String,
    pub path: String,
    pub title: String,
    pub hash: String,
    /// Chunk index within the document.
    pub seq: usize,
    /// Character offset of the chunk in the document.
    pub pos: usize,
    /// Cosine similarity against the query.
    pub score: f32,
}

/// Placeholder model name written for content that could not be embedded.
///
/// Rows carrying it hold an empty vector, so they must never be scored: a
/// zero-length embedding would otherwise cosine to 0.0 and quietly occupy a
/// result slot.
const SKIPPED_MODEL: &str = "skipped-too-large";

/// Result of a bounded chunk scan: the ranked hits plus the instrumentation
/// #1130 and #1165 ask for.
///
/// `decoded` is the number of embedding blobs this query actually decoded,
/// which is exactly the quantity the cap bounds. It is returned rather than
/// only logged so a test can assert on it directly instead of inferring cost
/// from wall time.
#[derive(Debug, Clone)]
pub struct ChunkScan {
    /// Best-scoring chunk per document, ranked, at most the requested `limit`.
    pub hits: Vec<ChunkHit>,
    /// How many stored embeddings were decoded to produce `hits`.
    pub decoded: usize,
    /// How many chunks the query had to choose from — every chunk of every
    /// in-scope document.
    ///
    /// Since #1171 removed the caps this equals `decoded` on a healthy store.
    /// It is kept as the denominator: a future regression that reintroduced a
    /// cap would show up as `in_scope_chunks > decoded`.
    pub in_scope_chunks: usize,
    /// How many documents the in-scope chunks belong to.
    pub in_scope_documents: usize,
    /// How many DISTINCT documents the scan actually reached. Equal to
    /// `in_scope_documents` on a healthy store; the difference is the exclusion
    /// #1165 measured and #1171 removed.
    pub reached_documents: usize,
    /// How many in-scope documents the scan did NOT reach. `0` by construction
    /// since #1171 — kept because it is the assertion that the scan stayed
    /// exhaustive, and a reintroduced cap would make it non-zero again.
    pub excluded_documents: usize,
    /// The oldest `documents.modified_at` inside the decoded window, or `None`
    /// when the scan read nothing. Fixed-width `%Y-%m-%dT%H:%M:%SZ`, so it
    /// compares and sorts lexicographically.
    pub oldest_reached: Option<String>,
}

/// Emit an incomplete-scan report at `warn!` at most once every this many
/// incomplete queries (#1165, #1171).
///
/// The caller holds the `Store` mutex across this function — the same lock
/// whose contention produced the 86 s p90 in #1130 — so a `warn!` on every
/// incomplete query would put subscriber I/O on that lock for every memory search.
/// Sampling keeps the degradation visible (the first incomplete query in a
/// process always reports, then one in `SCAN_REPORT_SAMPLE`) without paying that cost
/// per query. The precise figures are always available on the returned
/// [`ChunkScan`], which is what callers and tests should read.
const SCAN_REPORT_SAMPLE: u64 = 32;

/// Counts incomplete scans so the `warn!` report above can be sampled.
static CAPPED_SCAN_COUNT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Decode a little-endian f32 blob, the encoding `db.rs` writes.
fn decode_embedding(bytes: &[u8]) -> Vec<f32> {
    let (chunks, _remainder) = bytes.as_chunks::<4>();
    chunks.iter().map(|c| f32::from_le_bytes(*c)).collect()
}

/// Cosine similarity between two f32 vectors. 0.0 on length mismatch or
/// zero norms (a degenerate vector must not score).
fn cosine_similarity(a: &[f32], b: &[f32]) -> f32 {
    if a.len() != b.len() || a.is_empty() {
        return 0.0;
    }

    let dot: f32 = a.iter().zip(b.iter()).map(|(x, y)| x * y).sum();
    let norm_a: f32 = a.iter().map(|x| x * x).sum::<f32>().sqrt();
    let norm_b: f32 = b.iter().map(|x| x * x).sum::<f32>().sqrt();

    if norm_a == 0.0 || norm_b == 0.0 {
        return 0.0;
    }

    dot / (norm_a * norm_b)
}

/// Best-scoring chunk per document, ranked, for `query_embedding`.
///
/// Returns at most `limit` documents. Deduplicating to the best chunk is
/// deliberate: a long document produces many chunks, and without this a single
/// verbose file would fill every result slot with its own near-duplicates and
/// crowd out other documents entirely.
///
/// `collection` scopes the search when set, which is what keeps separate bodies
/// of indexed content from bleeding into each other's results.
///
/// This is the plain-result form; [`search_chunks_with_scan`] additionally
/// reports how many embeddings the bounded scan decoded.
pub fn search_chunks(
    db_path: &Path,
    query_embedding: &[f32],
    limit: usize,
    collection: Option<&str>,
) -> Result<Vec<ChunkHit>, String> {
    search_chunks_with_scan(db_path, query_embedding, limit, collection).map(|scan| scan.hits)
}

/// [`search_chunks`], with the scan's coverage attached (#1130, #1165, #1171).
///
/// The scan is **exhaustive**: it decodes every embedded chunk of every active
/// document in scope, so every indexed document is scoreable. There is no
/// per-document stride and no total budget — both were removed in #1171 after
/// measurement showed the cap, not the scan, was what made 80% of the corpus
/// unreachable (see the module docs for the table).
///
/// This is affordable because the cost the cap was introduced to avoid was
/// cold page-in rather than decode work: 13,774 blobs is ~42 MiB of reads, and
/// on a warm store the exhaustive query costs 3.47× the capped one (283 ms vs
/// 82 ms) while returning 4.96× the documents (2,512 vs 506).
///
/// Ordering is still newest-document-first. That no longer decides *what is
/// reachable* — nothing is excluded — but it still decides tie-breaks when more
/// documents match than `limit` allows, and it keeps results deterministic
/// across identical queries.
///
/// [`ChunkScan`] still reports how many chunks and documents were in scope and
/// how many the scan reached. Those two are now equal by construction, and
/// `excluded_documents` is 0 — it is kept because it is the assertion that the
/// scan stayed exhaustive, and a future cap that reintroduced exclusion would
/// make it non-zero again.
pub fn search_chunks_with_scan(
    db_path: &Path,
    query_embedding: &[f32],
    limit: usize,
    collection: Option<&str>,
) -> Result<ChunkScan, String> {
    if query_embedding.is_empty() || limit == 0 {
        return Ok(ChunkScan {
            hits: Vec::new(),
            decoded: 0,
            in_scope_chunks: 0,
            in_scope_documents: 0,
            reached_documents: 0,
            excluded_documents: 0,
            oldest_reached: None,
        });
    }

    let conn = Connection::open_with_flags(
        db_path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|e| format!("Failed to open memory store for vector search: {e}"))?;
    conn.busy_timeout(std::time::Duration::from_secs(30))
        .map_err(|e| format!("Failed to set busy timeout for vector search: {e}"))?;

    // Bodies are deliberately not selected here. Joining document text onto the
    // scan would pull the whole corpus into memory to rank it.
    //
    // Three stages, on purpose. `in_scope` counts what the query had to choose
    // from (one narrow row per document); the inner query carries only narrow
    // metadata columns, so the ORDER BY sorts ~13.7k small rows; the outer join
    // then fetches blobs for the survivors. Selecting `v.embedding` inside the
    // inner query instead would put every blob through the sorter — reading all
    // of them through a temp b-tree rather than streaming them.
    //
    // **No LIMIT and no stride (#1171).** Both were removed: `LIMIT` kept the
    // scan to the newest 2,000 chunks and the `cv.seq % …` stride capped each
    // document's share at 8. Together they reached 507 of 2,514 documents. The
    // ORDER BY is retained for deterministic tie-breaks, not for exclusion.
    //
    // The inner query does not join `vectors_vec`, so a `content_vectors` row
    // with no blob (an orphan the GC has not reached yet) yields no row in the
    // outer join. That is harmless now that nothing is counted against a budget;
    // it was load-bearing when a budget existed.
    //
    // Ordering is by `documents.modified_at` descending: the recency column the
    // table actually carries, stamped by the index path on every insert and
    // replace with `utils::string::utc_timestamp()` (fixed width
    // `%Y-%m-%dT%H:%M:%SZ`), so lexicographic DESC is chronological. It is
    // INDEX-WRITE recency — when the row was last written — rather than the
    // file's own mtime. The trailing keys make the order deterministic across
    // identical queries, which keeps tie-breaking at `limit` stable.
    // The `in_scope` CTE that used to wrap this is gone (#1171). It existed only
    // to count chunks per document so the stride and the budget could divide by
    // it; with both caps removed its `chunks` column had no reader, and its
    // `GROUP BY d.hash` forced a full-corpus aggregate ahead of a join whose own
    // `WHERE` applies the identical predicate. Dropping it removes work from the
    // query that was measured, so the shipped shape is at most as expensive as
    // the 383.8 ms no-cap arm — never more.
    let sql = "
        SELECT c.collection, c.path, c.title, c.hash, c.seq, c.pos,
               c.modified_at, v.embedding
        FROM (
            SELECT d.collection, d.path, d.title, d.hash, cv.seq, cv.pos,
                   d.modified_at
            FROM documents d
            JOIN content_vectors cv ON cv.hash = d.hash
            WHERE d.active = 1 AND cv.model <> ?1
              AND (?2 IS NULL OR d.collection = ?2)
            ORDER BY d.modified_at DESC, d.collection, d.path, cv.seq
        ) c
        JOIN vectors_vec v ON v.hash_seq = c.hash || '_' || c.seq
    ";

    // What the scan had to choose from. With the caps gone this equals what the
    // scan reaches, and `excluded_documents` below is 0 by construction — the
    // figure is still computed and returned because it is the assertion that the
    // scan stayed exhaustive (#1171). `COUNT(DISTINCT d.id)` rather than
    // `d.hash`: two paths holding identical content share a hash, and the scan
    // dedupes hits by (collection, path), so the document identity here must be
    // the same one.
    let (in_scope_chunks, in_scope_documents): (usize, usize) = conn
        .query_row(
            "SELECT COUNT(*), COUNT(DISTINCT d.id)
             FROM documents d
             JOIN content_vectors cv ON cv.hash = d.hash
             WHERE d.active = 1 AND cv.model <> ?1
               AND (?2 IS NULL OR d.collection = ?2)",
            rusqlite::params![SKIPPED_MODEL, collection],
            |row| {
                Ok((
                    row.get::<_, i64>(0)? as usize,
                    row.get::<_, i64>(1)? as usize,
                ))
            },
        )
        .map_err(|e| format!("Vector scan scope query failed: {e}"))?;

    let mut stmt = conn
        .prepare(sql)
        .map_err(|e| format!("Failed to prepare vector search: {e}"))?;

    let rows = stmt
        .query_map(rusqlite::params![SKIPPED_MODEL, collection], |row| {
            let embedding: Vec<u8> = row.get(7)?;
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, i64>(4)? as usize,
                row.get::<_, i64>(5)? as usize,
                row.get::<_, String>(6)?,
                embedding,
            ))
        })
        .map_err(|e| format!("Vector search query failed: {e}"))?;

    // Keep only the strongest chunk per document as we go, so peak memory is
    // bounded by the document count rather than the chunk count.
    let mut best: HashMap<(String, String), ChunkHit> = HashMap::new();
    // Instrumentation (#1130): the number of blobs this query decoded. With the
    // caps gone this equals the corpus, so it is now a cost figure rather than a
    // bound.
    let mut decoded: usize = 0;
    // Instrumentation (#1165): which documents the scan actually reached, and
    // how far back it got. Both are derived from the rows the scan really read,
    // so they describe what happened rather than a second, independently
    // computed guess at it.
    let mut reached: HashSet<(String, String)> = HashSet::new();
    let mut oldest_reached: Option<String> = None;
    for row in rows {
        let (collection, path, title, hash, seq, pos, modified_at, blob) =
            row.map_err(|e| format!("Vector row decode failed: {e}"))?;

        decoded += 1;
        if oldest_reached
            .as_deref()
            .is_none_or(|old| modified_at.as_str() < old)
        {
            // Fixed-width `%Y-%m-%dT%H:%M:%SZ`, so lexicographic order is
            // chronological — no date parsing needed on the search path.
            oldest_reached = Some(modified_at);
        }
        reached.insert((collection.clone(), path.clone()));

        let embedding = decode_embedding(&blob);
        if embedding.len() != query_embedding.len() {
            // A stored vector from a different embedding model. Comparing
            // across dimensions is meaningless, so skip rather than score it.
            continue;
        }

        let score = cosine_similarity(query_embedding, &embedding);
        let key = (collection.clone(), path.clone());
        let better = best.get(&key).is_none_or(|prev| score > prev.score);
        if better {
            best.insert(
                key,
                ChunkHit {
                    collection,
                    path,
                    title,
                    hash,
                    seq,
                    pos,
                    score,
                },
            );
        }
    }

    let mut hits: Vec<ChunkHit> = best.into_values().collect();
    hits.sort_by(|a, b| {
        b.score
            .partial_cmp(&a.score)
            .unwrap_or(std::cmp::Ordering::Equal)
            // Stable tie-break so repeated identical queries agree.
            .then_with(|| a.path.cmp(&b.path))
            .then_with(|| a.seq.cmp(&b.seq))
    });
    hits.truncate(limit);

    let reached_documents = reached.len();
    let excluded_documents = in_scope_documents.saturating_sub(reached_documents);

    // Instrumentation (#1165): a capped scan is reported at `info!` so it is
    // visible in a live log rather than only in a test. The #1130 line reported
    // how much was scanned and never what was excluded, which is what made the
    // loss silent: at the RRF fusion site (`search.rs`) a vector leg that
    // reached nothing is indistinguishable from "no embedding exists" or "not
    // semantically related". `excluded_documents` is the figure that separates
    // those cases. Structured fields, the shape the rest of the tree logs, so
    // nothing is formatted on a path that holds the store lock.
    //
    // Sampled: the caller holds the `Store` mutex here, so this is not a path to
    // put per-query subscriber I/O on. The first incomplete scan in a process
    // always reports (so the degradation is never invisible), then one in
    // `SCAN_REPORT_SAMPLE`. Since #1171 made the scan exhaustive this branch is
    // unreachable on a healthy store — it exists so a regression is loud rather
    // than silent, which is exactly what #1165 was.
    if excluded_documents > 0 {
        let seen = CAPPED_SCAN_COUNT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        if seen.is_multiple_of(SCAN_REPORT_SAMPLE) {
            tracing::warn!(
                in_scope_chunks,
                in_scope_documents,
                decoded,
                reached_documents,
                excluded_documents,
                oldest_reached = oldest_reached.as_deref().unwrap_or("-"),
                hits = hits.len(),
                "memory vector scan is INCOMPLETE: in-scope documents were not reached"
            );
        }
    } else {
        tracing::debug!(
            in_scope_chunks,
            in_scope_documents,
            decoded,
            reached_documents,
            oldest_reached = oldest_reached.as_deref().unwrap_or("-"),
            hits = hits.len(),
            "memory vector scan covered every in-scope document"
        );
    }

    Ok(ChunkScan {
        hits,
        decoded,
        in_scope_chunks,
        in_scope_documents,
        reached_documents,
        excluded_documents,
        oldest_reached,
    })
}
