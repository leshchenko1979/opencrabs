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
//!
//! The budget alone was not enough (#1165). Ordered purely by recency, 2,000
//! chunks on the live ops store reached **99 of 2,513** active documents — 3.9%
//! of the corpus — because chunk counts are concentrated: one archive alone
//! (`memory/archive/MEMORY-pre-2026-11-19.md`) took 316 chunks, 15.8% of the
//! budget, and the top six documents took ~42%. [`MAX_CHUNKS_PER_DOC`] bounds
//! each document's share, so the SAME 2,000 chunks now reach **510 documents**
//! and the oldest `modified_at` inside the window moves from 2026-11-30T12:32:18Z
//! back to 2026-11-26T16:29:47Z (measured 2026-12-02 against
//! `~/.opencrabs/profiles/ops/memory/memory.db`). Recall quality is still
//! unmeasured (#981); reachability is not, and [`ChunkScan`] reports it per
//! query at `info!`.
//!
//! **Measured coverage of the bounded window (#1165).** The budget alone was
//! not enough: ordered purely by recency, 2,000 chunks on the live ops store
//! reached **99 of 2,513** active documents (3.9%), because a handful of large
//! documents consumed most of the budget — `memory/archive/MEMORY-pre-2026-11-19.md`
//! alone took 316 chunks. [`MAX_CHUNKS_PER_DOC`] gives each document a bounded
//! share of the window, so the same 2,000 chunks now reach **509 documents**
//! (20.3%) and the oldest `modified_at` inside the window moves from
//! 2026-11-30T12:32:18Z back to 2026-11-26T16:29:47Z (measured 2026-12-02
//! against `~/.opencrabs/profiles/ops/memory/memory.db`). Recall quality is
//! still unmeasured — see #981 — but *reachability* is not, and it is reported
//! per query by [`ChunkScan`] at `info!`.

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
/// than assumed. What *was* measured afterwards is reachability — see
/// [`MAX_CHUNKS_PER_DOC`] and the module docs.
pub const MAX_DECODED_CHUNKS: usize = 2_000;

/// How many chunk embeddings of ONE document may enter the scan (#1165).
///
/// [`MAX_DECODED_CHUNKS`] alone bounded the total but not the distribution:
/// ordered purely by recency, a single large document could take hundreds of
/// slots and evict hundreds of small ones. Measured on the live ops store,
/// 2,000 chunks reached only **99 of 2,513** active documents (3.9%);
/// `memory/archive/MEMORY-pre-2026-11-19.md` alone took 316 chunks (15.8% of
/// the budget) and the top 6 documents took ~42%.
///
/// A document's share is `ceil(chunks / MAX_CHUNKS_PER_DOC)`: chunks are
/// STRIDED, not truncated, so a 316-chunk document contributes ~8 evenly
/// spaced chunks covering its whole span rather than its first 8. That keeps
/// the total budget unchanged (the same number of blobs is decoded, so the
/// perf property from #1130 survives) while spreading it across the corpus:
/// the same 2,000 chunks reach 509 documents instead of 99, and the window
/// reaches back four more days.
///
/// Striding rather than truncating matters for recall as well as fairness: the
/// head of a long document is not more representative of it than its middle,
/// and a truncated document would silently become searchable only by its
/// opening paragraphs.
pub const MAX_CHUNKS_PER_DOC: usize = 8;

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
    /// How many chunks the query had to choose from before the cap — i.e. every
    /// chunk of every in-scope document, whatever the per-document share.
    ///
    /// `in_scope - decoded` is the number of chunks the budget excluded, and
    /// this is the figure a reader needs to tell "the vector leg was capped"
    /// from "there was nothing to find" (#1165).
    pub in_scope_chunks: usize,
    /// How many documents the in-scope chunks belong to.
    pub in_scope_documents: usize,
    /// How many DISTINCT documents the decoded window actually reached. The
    /// difference `in_scope_documents - reached_documents` is the exclusion
    /// this issue is about; a cap that silently dropped most of the corpus
    /// shows up here as a small numerator over a large denominator.
    pub reached_documents: usize,
    /// How many in-scope documents the budget excluded — the number a reader
    /// needs to tell "the vector leg was capped" from "there was nothing to
    /// find". Precomputed so callers and logs agree on one figure.
    pub excluded_documents: usize,
    /// The oldest `documents.modified_at` inside the decoded window, or `None`
    /// when the scan read nothing. Fixed-width `%Y-%m-%dT%H:%M:%SZ`, so it
    /// compares and sorts lexicographically.
    pub oldest_reached: Option<String>,
}

/// Emit a capped-scan report at `info!` at most once every this many capped
/// queries (#1165).
///
/// The caller holds the `Store` mutex across this function — the same lock
/// whose contention produced the 86 s p90 in #1130 — so an `info!` on every
/// capped query would put subscriber I/O on that lock for every memory search.
/// Sampling keeps the degradation visible (the first capped query in a process
/// always reports, then one in `SCAN_REPORT_SAMPLE`) without paying that cost
/// per query. The precise figures are always available on the returned
/// [`ChunkScan`], which is what callers and tests should read.
const SCAN_REPORT_SAMPLE: u64 = 32;

/// Counts capped scans so the `info!` report above can be sampled.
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

/// [`search_chunks`], with the window's coverage attached (#1130, #1165).
///
/// The scan decodes at most [`MAX_DECODED_CHUNKS`] embeddings, and each
/// document contributes at most [`MAX_CHUNKS_PER_DOC`] of them (strided across
/// its chunks, not truncated to its head).
///
/// **A capped scan is not exhaustive, and that is the intended trade.** The
/// chunks inside the budget are the newest documents' — bounded per document so
/// one large file cannot evict the rest — and dedupe-to-best-chunk then
/// collapses them to one hit per document, so fewer than `limit` results can
/// come back while more matches exist in the store. The budget is never allowed
/// below `limit` (see `budget` below), which removes the obvious starvation
/// case, but it cannot make a recency-ordered scan complete. Completing it is
/// the ANN index (#1130 option 3), which needs a schema migration; this is the
/// option that ships without one.
///
/// What this function does guarantee is that the exclusion is *visible*: the
/// returned [`ChunkScan`] carries how many chunks and documents were in scope,
/// how many documents the window reached, and how far back it reached, and a
/// capped scan logs those figures at `info!` (#1165). A caller can therefore
/// tell "the vector leg was capped" from "nothing was there".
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

    // One document yields at most one hit, so a budget below `limit` could not
    // fill the result set even when the corpus holds the matches. Floor the
    // budget at the caller's `limit`; it never shrinks the scan below what the
    // caller asked for.
    let budget = MAX_DECODED_CHUNKS.max(limit);

    // Bodies are deliberately not selected here. Joining document text onto the
    // scan would pull the whole corpus into memory to rank it.
    //
    // Three stages, on purpose. `in_scope` counts what the query had to choose
    // from (one narrow row per document); the inner query carries only narrow
    // metadata columns, so the ORDER BY sorts ~13.7k small rows; the outer join
    // then fetches blobs for the `budget` survivors alone. Selecting
    // `v.embedding` inside the inner query instead would put every blob through
    // the sorter — reading all of them, which is most of the cost #1130 removed.
    //
    // The per-document share (#1165) is applied as a STRIDE over `cv.seq`:
    // a document with `n` chunks keeps every `ceil(n / MAX_CHUNKS_PER_DOC)`-th
    // chunk, so a 316-chunk document contributes 8 chunks spread across its
    // whole span instead of 316 chunks of its opening. Striding rather than
    // truncating matters twice over: it keeps the document's tail reachable,
    // and it keeps the total decode count identical, so the #1130 perf property
    // survives untouched. `MAX(1, …)` keeps the step at 1 for documents under
    // the share, where it is a no-op.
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
        WITH in_scope AS (
            SELECT d.hash AS hash, COUNT(*) AS chunks
            FROM documents d
            JOIN content_vectors cv ON cv.hash = d.hash
            WHERE d.active = 1 AND cv.model <> ?1
              AND (?2 IS NULL OR d.collection = ?2)
            GROUP BY d.hash
        )
        SELECT c.collection, c.path, c.title, c.hash, c.seq, c.pos,
               c.modified_at, v.embedding
        FROM (
            SELECT d.collection, d.path, d.title, d.hash, cv.seq, cv.pos,
                   d.modified_at
            FROM documents d
            JOIN content_vectors cv ON cv.hash = d.hash
            JOIN in_scope s ON s.hash = d.hash
            WHERE d.active = 1 AND cv.model <> ?1
              AND (?2 IS NULL OR d.collection = ?2)
              AND (cv.seq % MAX(1, (s.chunks + ?4 - 1) / ?4)) = 0
            ORDER BY d.modified_at DESC, d.collection, d.path, cv.seq
            LIMIT ?3
        ) c
        JOIN vectors_vec v ON v.hash_seq = c.hash || '_' || c.seq
    ";

    // What the cap had to choose from, measured independently of the window so
    // the two figures cannot drift apart (#1165). `COUNT(DISTINCT d.id)` rather
    // than `d.hash`: two paths holding identical content share a hash, and the
    // scan dedupes hits by (collection, path), so the document identity here
    // must be the same one.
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
        .query_map(
            rusqlite::params![
                SKIPPED_MODEL,
                collection,
                budget as i64,
                MAX_CHUNKS_PER_DOC as i64
            ],
            |row| {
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
            },
        )
        .map_err(|e| format!("Vector search query failed: {e}"))?;

    // Keep only the strongest chunk per document as we go, so peak memory is
    // bounded by the document count rather than the chunk count.
    let mut best: HashMap<(String, String), ChunkHit> = HashMap::new();
    // Instrumentation (#1130): the number of blobs this query decoded. Bounded
    // by `budget` above, which is the point of the cap.
    let mut decoded: usize = 0;
    // Instrumentation (#1165): which documents the decoded window actually
    // reached, and how far back it got. Both are derived from the rows the
    // scan really read, so they describe the window that was used rather than
    // a second, independently-computed guess at it.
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
    // put per-query subscriber I/O on. The first capped scan in a process always
    // reports (so the degradation is never invisible), then one in
    // `SCAN_REPORT_SAMPLE`.
    if excluded_documents > 0 {
        let seen = CAPPED_SCAN_COUNT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        if seen % SCAN_REPORT_SAMPLE == 0 {
            tracing::info!(
                in_scope_chunks,
                in_scope_documents,
                decoded,
                budget,
                reached_documents,
                excluded_documents,
                oldest_reached = oldest_reached.as_deref().unwrap_or("-"),
                hits = hits.len(),
                "memory vector scan capped: documents outside the budget are unreachable"
            );
        }
    } else {
        tracing::debug!(
            in_scope_chunks,
            in_scope_documents,
            decoded,
            budget,
            reached_documents,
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
