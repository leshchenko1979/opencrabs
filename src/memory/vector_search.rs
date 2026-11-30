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
//! extension, so this is a linear scan — and the scan is bounded, see
//! [`MAX_DECODED_CHUNKS`] (#1130). The corpus outgrew the "hundreds to low
//! thousands of chunks" this module was written for, and decoding every blob
//! per query inside `spawn_blocking`, while the caller holds the `Store` mutex,
//! is what turned a 2.6 s median into an 86 s p90.

use std::collections::HashMap;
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

/// How many chunk embeddings a single vector query may decode (#1130).
///
/// The scan is linear — `vectors_vec` is a plain table, so there is no index to
/// narrow it — and this module originally decoded EVERY embedded chunk on every
/// query. That was the right trade at the scale it was written for ("hundreds
/// to low thousands of chunks"). The assumption expired at the measured corpus:
/// the live ops store held **14,661 `vectors_vec` rows over 2,439 active
/// documents** (measured 2026-11-30), so each query decoded ~14.6k blobs in a
/// Rust loop, inside `spawn_blocking`, while holding the `Store` mutex. That is
/// the cost behind the 86 s p90, and it is a lock-contention problem as much as
/// a CPU one: the same lock serves every concurrent memory read.
///
/// 2,000 is the budget from #1130 — it bounds a query at ~14% of that corpus.
/// The candidates are ordered newest-document-first *before* the limit is
/// applied (see [`search_chunks_with_scan`]), so what falls outside the budget
/// is the oldest content rather than an arbitrary slice.
///
/// Recall was NOT re-measured for this cap: no query set with ground truth was
/// available when it shipped, and the issue asks for that to be stated rather
/// than assumed.
pub const MAX_DECODED_CHUNKS: usize = 2_000;

/// Result of a bounded chunk scan: the ranked hits plus the instrumentation
/// #1130 asks for.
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
}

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

/// [`search_chunks`], with the decode count attached (#1130).
///
/// The scan decodes at most [`MAX_DECODED_CHUNKS`] embeddings, and only the
/// newest documents' chunks are candidates.
///
/// **A capped scan is not exhaustive, and that is the intended trade.** If the
/// chunks inside the budget all belong to a handful of documents,
/// dedupe-to-best-chunk collapses them to a handful of hits and older documents
/// never enter the scan — so fewer than `limit` results can come back while
/// more matches exist in the store. The budget is never allowed below `limit`
/// (see `budget` below), which removes the obvious starvation case, but it
/// cannot make a recency-ordered scan complete. Completing it is the ANN index
/// (#1130 option 3), which needs a schema migration; this is the option that
/// ships without one.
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
        });
    }

    let conn = Connection::open_with_flags(
        db_path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|e| format!("Failed to open memory store for vector search: {e}"))?;
    conn.busy_timeout(std::time::Duration::from_secs(30))
        .map_err(|e| format!("Failed to set busy timeout for vector search: {e}"))?;

    // One document yields at most one hit, so a budget below `limit` could not
    // fill the result set even when the corpus holds the matches. Floor the
    // budget at the caller's `limit`; it never shrinks the scan below what the
    // caller asked for.
    let budget = MAX_DECODED_CHUNKS.max(limit);

    // Bodies are deliberately not selected here. Joining document text onto the
    // scan would pull the whole corpus into memory to rank it.
    //
    // Two stages, on purpose. The inner query carries only narrow metadata
    // columns, so the ORDER BY sorts ~14.6k small rows; the outer join then
    // fetches blobs for the `budget` survivors alone. Selecting `v.embedding`
    // inside the inner query instead would put every blob through the sorter —
    // reading all of them, which is most of the cost this cap removes.
    //
    // The inner query no longer joins `vectors_vec`, so a `content_vectors` row
    // with no blob (an orphan the GC has not reached yet) spends budget and
    // yields no row. That only ever makes the scan decode FEWER than `budget`,
    // never more, so the bound holds; it is stated here because the old single
    // join filtered those rows before they could count.
    //
    // Ordering is by `documents.modified_at` descending: the recency column the
    // table actually carries, stamped by the index path on every insert and
    // replace with `utils::string::utc_timestamp()` (fixed width
    // `%Y-%m-%dT%H:%M:%SZ`), so lexicographic DESC is chronological. It is
    // INDEX-WRITE recency — when the row was last written — rather than the
    // file's own mtime, and that is the right notion for a budget: the content
    // indexed most recently is the content most likely to be asked about. The
    // trailing keys make the cut deterministic across identical queries;
    // without them, rows tying at the budget boundary could be chosen
    // differently per run.
    let sql = "
        SELECT c.collection, c.path, c.title, c.hash, c.seq, c.pos, v.embedding
        FROM (
            SELECT d.collection, d.path, d.title, d.hash, cv.seq, cv.pos
            FROM documents d
            JOIN content_vectors cv ON cv.hash = d.hash
            WHERE d.active = 1 AND cv.model <> ?1
              AND (?2 IS NULL OR d.collection = ?2)
            ORDER BY d.modified_at DESC, d.collection, d.path, cv.seq
            LIMIT ?3
        ) c
        JOIN vectors_vec v ON v.hash_seq = c.hash || '_' || c.seq
    ";

    let mut stmt = conn
        .prepare(sql)
        .map_err(|e| format!("Failed to prepare vector search: {e}"))?;

    let rows = stmt
        .query_map(
            rusqlite::params![SKIPPED_MODEL, collection, budget as i64],
            |row| {
                let embedding: Vec<u8> = row.get(6)?;
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, i64>(4)? as usize,
                    row.get::<_, i64>(5)? as usize,
                    embedding,
                ))
            },
        )
        .map_err(|e| format!("Vector search query failed: {e}"))?;

    // Keep only the strongest chunk per document as we go, so peak memory is
    // bounded by the document count rather than the chunk count.
    let mut best: HashMap<(String, String), ChunkHit> = HashMap::new();
    // Instrumentation (#1130): the number of blobs this query decoded. Bounded
    // by `budget` above, which is the point of the cap.
    let mut decoded: usize = 0;
    for row in rows {
        let (collection, path, title, hash, seq, pos, blob) =
            row.map_err(|e| format!("Vector row decode failed: {e}"))?;

        let embedding = decode_embedding(&blob);
        decoded += 1;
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

    // Instrumentation (#1130): one line per query, so the bound is observable
    // in a live log and not only in a test. Structured fields, the shape the
    // rest of the tree logs (`count = batch.messages.len()` in
    // `channels/whatsapp/agent.rs`), so nothing is formatted on a path that
    // holds the store lock.
    tracing::debug!(
        decoded,
        budget,
        hits = hits.len(),
        "memory vector scan decoded a bounded set of chunk embeddings"
    );

    Ok(ChunkScan { hits, decoded })
}
