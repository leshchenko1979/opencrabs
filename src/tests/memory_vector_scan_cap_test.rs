//! The vector scan decodes a bounded number of embeddings per query, and the
//! bound is distributed across documents rather than eaten by a few (#1130,
//! #1165).
//!
//! `search_chunks` used to select and decode the embedding blob of EVERY
//! embedded chunk in the store. On the live ops store that was 14,661 blobs per
//! query, decoded in a Rust loop inside `spawn_blocking` while holding the
//! `Store` mutex — the 86 s p90 in the issue.
//!
//! These tests seed a store larger than the cap and assert what defines the fix:
//!
//! 1. the decode count is bounded by [`MAX_DECODED_CHUNKS`] (the cap is real,
//!    not a comment),
//! 2. a working search still returns its results (the cap does not zero out
//!    retrieval),
//! 3. `skipped-too-large` placeholder rows are still excluded — a bounded scan
//!    must not loosen that guarantee,
//! 4. one huge document cannot consume the whole budget and starve the rest
//!    ([`MAX_CHUNKS_PER_DOC`], #1165), and
//! 5. the coverage/exclusion figures are derivable from the returned
//!    [`ChunkScan`](crate::memory::vector_search::ChunkScan) — asserted on
//!    fields, never on log text.
//!
//! The store is built from the schema `db.rs` writes rather than through the
//! embedding engine, which needs a ~300 MB model download and AVX. What is
//! under test is the scan, not llama.cpp.

use std::path::PathBuf;

use rusqlite::Connection;
use tempfile::TempDir;

use crate::memory::vector_search::{
    MAX_CHUNKS_PER_DOC, MAX_DECODED_CHUNKS, search_chunks, search_chunks_with_scan,
};

/// A document count that fits the fixed-width timestamps below (one per minute).
const DOCS: usize = 260;
/// Enough chunks per document that the STRIDED candidate pool comfortably
/// exceeds the cap: each document contributes `ceil(72 / 8) = 9` chunks, so
/// `260 * 9 = 2,340` candidates against a 2,000 budget. The budget must bind
/// (pool > cap) for `decoded < seeded` to prove the `LIMIT` is still applied —
/// with a pool under the cap the scan would return everything and the assertion
/// would pass even if the `LIMIT` were deleted.
const CHUNKS_PER_DOC: usize = 72;

/// The probe axis.
const ALONG: [f32; 3] = [1.0, 0.0, 0.0];
/// A vector orthogonal to the probe axis, so its cosine is 0.0.
const AWAY: [f32; 3] = [0.0, 1.0, 0.0];

/// Build a store with `DOCS` documents of `CHUNKS_PER_DOC` chunks each.
///
/// Document 0 is the OLDEST and document `DOCS - 1` the NEWEST, distinguished by
/// `modified_at` (fixed-width `%Y-%m-%dT%H:%M:%SZ`, exactly as
/// `utils::string::utc_timestamp()` writes it, so lexicographic order is
/// chronological). `match_doc` is the document whose chunk 0 carries a vector
/// pointing along the probe axis; every other chunk points away from it.
///
/// Returns the db path and the total number of vector rows seeded, so a test can
/// assert the scan decoded strictly fewer than the corpus holds.
fn store_with_corpus(dir: &TempDir, match_doc: usize) -> (PathBuf, usize) {
    let db = dir.path().join("memory.db");
    let conn = Connection::open(&db).expect("open");
    conn.execute_batch(
        "
        CREATE TABLE documents (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            collection TEXT NOT NULL, path TEXT NOT NULL, title TEXT NOT NULL,
            hash TEXT NOT NULL, created_at TEXT NOT NULL, modified_at TEXT NOT NULL,
            active INTEGER NOT NULL DEFAULT 1, UNIQUE(collection, path));
        CREATE TABLE content_vectors (
            hash TEXT NOT NULL, seq INTEGER NOT NULL DEFAULT 0, pos INTEGER NOT NULL DEFAULT 0,
            model TEXT NOT NULL, embedded_at TEXT NOT NULL, PRIMARY KEY (hash, seq));
        CREATE TABLE vectors_vec (hash_seq TEXT PRIMARY KEY, embedding BLOB NOT NULL);
        ",
    )
    .expect("schema");

    let along: Vec<u8> = ALONG.iter().flat_map(|f| f.to_le_bytes()).collect();
    let away: Vec<u8> = AWAY.iter().flat_map(|f| f.to_le_bytes()).collect();

    // One transaction: the fixture writes ~37k rows and an unbatched insert
    // commits per statement, which makes the suite slow enough to matter.
    conn.execute_batch("BEGIN").expect("begin");
    for doc in 0..DOCS {
        let hash = format!("h{doc:02}");
        let path = format!("doc-{doc:02}.md");
        // Fixed width `%H:%M:%S` derived from the document index, oldest first,
        // so lexicographic order is chronological at any `DOCS` (a per-minute
        // stamp would run past `:59` once `DOCS` exceeds 60).
        let modified_at = format!(
            "2026-01-01T{:02}:{:02}:{:02}Z",
            doc / 3600,
            (doc % 3600) / 60,
            doc % 60
        );
        conn.execute(
            "INSERT INTO documents (collection, path, title, hash, created_at, modified_at, active)
             VALUES ('memory', ?1, ?2, ?3, ?4, ?4, 1)",
            rusqlite::params![path, format!("Doc {doc:02}"), hash, modified_at],
        )
        .expect("insert document");

        for seq in 0..CHUNKS_PER_DOC {
            let blob: &[u8] = if doc == match_doc && seq == 0 {
                along.as_slice()
            } else {
                away.as_slice()
            };
            conn.execute(
                "INSERT INTO content_vectors (hash, seq, pos, model, embedded_at)
                 VALUES (?1, ?2, ?3, 'test-model', 'now')",
                rusqlite::params![hash, seq as i64, (seq * 100) as i64],
            )
            .expect("insert cv");
            conn.execute(
                "INSERT INTO vectors_vec (hash_seq, embedding) VALUES (?1, ?2)",
                rusqlite::params![format!("{hash}_{seq}"), blob],
            )
            .expect("insert vec");
        }
    }
    conn.execute_batch("COMMIT").expect("commit");

    (db, DOCS * CHUNKS_PER_DOC)
}

/// The cap: a query decodes at most `MAX_DECODED_CHUNKS` embeddings, however
/// large the corpus is.
///
/// This is the whole fix. Before it, `decoded` equalled the corpus (14,661 on
/// the live store); the assertion that it is strictly below the seeded total is
/// what would fail if the `LIMIT` were dropped from the SQL while the decode
/// count stayed correct.
#[test]
fn a_query_decodes_no_more_than_the_cap() {
    let dir = TempDir::new().unwrap();
    // The match lives in the newest document, which recency ordering puts
    // inside the budget.
    let (db, seeded) = store_with_corpus(&dir, DOCS - 1);
    assert!(
        seeded > MAX_DECODED_CHUNKS,
        "the fixture must exceed the cap or it proves nothing: {seeded} rows"
    );

    let scan = search_chunks_with_scan(&db, &[1.0, 0.0, 0.0], 10, None).expect("search");

    assert!(
        scan.decoded <= MAX_DECODED_CHUNKS,
        "decoded {} embeddings, cap is {MAX_DECODED_CHUNKS}",
        scan.decoded
    );
    assert!(
        scan.decoded < seeded,
        "the scan decoded the whole corpus ({}) despite the cap of {MAX_DECODED_CHUNKS}",
        seeded
    );
    assert!(
        scan.decoded > 0,
        "a corpus with vectors must decode something, or the cap silently \
         disabled the search"
    );
}

/// A capped scan still returns results — the cap bounds cost, it does not
/// break retrieval.
///
/// The match sits in the newest document precisely because that is what the
/// recency ordering is for: if the `ORDER BY` were dropped, the budget would be
/// an arbitrary slice of the corpus and this hit would be a coin flip.
#[test]
fn a_capped_scan_still_returns_results() {
    let dir = TempDir::new().unwrap();
    let (db, _seeded) = store_with_corpus(&dir, DOCS - 1);

    let hits = search_chunks(&db, &[1.0, 0.0, 0.0], 10, None).expect("search");

    assert!(
        !hits.is_empty(),
        "a working search must not be zeroed out by the cap"
    );
    assert!(
        hits.len() <= 10,
        "the caller's limit must still bound the result set: {hits:?}"
    );
    assert_eq!(
        hits[0].path,
        format!("doc-{:02}.md", DOCS - 1),
        "the newest document holds the only aligned chunk, so it must rank first: {:?}",
        hits[0]
    );
    assert!(hits[0].score > 0.9, "score was {}", hits[0].score);
}

/// Placeholder rows hold an empty vector and must never be scored, cap or no
/// cap.
///
/// The `cv.model <> 'skipped-too-large'` predicate filters these in SQL, so they
/// are not merely skipped after decoding — they are never read. Asserting
/// `decoded == 0` pins that: a future "optimisation" that dropped the predicate
/// would decode 3,600 empty blobs and return zero-length vectors as hits.
#[test]
fn placeholder_vectors_stay_excluded_under_the_cap() {
    let dir = TempDir::new().unwrap();
    let (db, _seeded) = store_with_corpus(&dir, DOCS - 1);
    {
        let conn = Connection::open(&db).unwrap();
        conn.execute("UPDATE content_vectors SET model = 'skipped-too-large'", [])
            .unwrap();
    }

    let scan = search_chunks_with_scan(&db, &[1.0, 0.0, 0.0], 10, None).expect("search");

    assert!(
        scan.hits.is_empty(),
        "a zero-vector placeholder must not occupy a result slot: {:?}",
        scan.hits
    );
    assert_eq!(
        scan.decoded, 0,
        "placeholder rows must be filtered in SQL, before the decode loop"
    );
}

// ---------------------------------------------------------------------------
// Per-document budget (#1165)
// ---------------------------------------------------------------------------

/// One document far larger than its share, NEWEST so recency ordering would
/// hand it the whole budget if the per-document cap were missing.
const HUGE_CHUNKS: usize = MAX_DECODED_CHUNKS;
/// Single-chunk documents, all older than the huge one.
const SMALL_DOCS: usize = 300;

/// A store holding one enormous document plus `SMALL_DOCS` single-chunk ones.
///
/// The huge document is the newest, which is the worst case: without a
/// per-document cap the recency `ORDER BY` fills the entire budget with its
/// chunks and the small documents are never reached at all.
///
/// Returns the db path and `(in_scope_chunks, in_scope_documents)`.
fn store_with_one_huge_document(dir: &TempDir) -> (PathBuf, usize, usize) {
    let db = dir.path().join("memory.db");
    let conn = Connection::open(&db).expect("open");
    conn.execute_batch(
        "
        CREATE TABLE documents (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            collection TEXT NOT NULL, path TEXT NOT NULL, title TEXT NOT NULL,
            hash TEXT NOT NULL, created_at TEXT NOT NULL, modified_at TEXT NOT NULL,
            active INTEGER NOT NULL DEFAULT 1, UNIQUE(collection, path));
        CREATE TABLE content_vectors (
            hash TEXT NOT NULL, seq INTEGER NOT NULL DEFAULT 0, pos INTEGER NOT NULL DEFAULT 0,
            model TEXT NOT NULL, embedded_at TEXT NOT NULL, PRIMARY KEY (hash, seq));
        CREATE TABLE vectors_vec (hash_seq TEXT PRIMARY KEY, embedding BLOB NOT NULL);
        ",
    )
    .expect("schema");

    let along: Vec<u8> = ALONG.iter().flat_map(|f| f.to_le_bytes()).collect();
    let away: Vec<u8> = AWAY.iter().flat_map(|f| f.to_le_bytes()).collect();

    let insert_doc = |path: &str, hash: &str, modified_at: &str, chunks: usize| {
        conn.execute(
            "INSERT INTO documents (collection, path, title, hash, created_at, modified_at, active)
             VALUES ('memory', ?1, ?1, ?2, ?3, ?3, 1)",
            rusqlite::params![path, hash, modified_at],
        )
        .expect("insert document");
        for seq in 0..chunks {
            // The huge document's first chunk points along the probe axis, so
            // "is it still searchable" is a positive score rather than a tie
            // broken by path. Every other chunk points away (cosine 0.0).
            let blob: &[u8] = if hash == "huge" && seq == 0 {
                along.as_slice()
            } else {
                away.as_slice()
            };
            conn.execute(
                "INSERT INTO content_vectors (hash, seq, pos, model, embedded_at)
                 VALUES (?1, ?2, ?3, 'test-model', 'now')",
                rusqlite::params![hash, seq as i64, (seq * 100) as i64],
            )
            .expect("insert cv");
            conn.execute(
                "INSERT INTO vectors_vec (hash_seq, embedding) VALUES (?1, ?2)",
                rusqlite::params![format!("{hash}_{seq}"), blob],
            )
            .expect("insert vec");
        }
    };

    // Small documents first (older), the huge one last (newest). One
    // transaction for the same reason as `store_with_corpus`.
    conn.execute_batch("BEGIN").expect("begin");
    for doc in 0..SMALL_DOCS {
        insert_doc(
            &format!("small-{doc:03}.md"),
            &format!("s{doc:03}"),
            &format!("2026-01-01T00:{:02}:{:02}Z", doc / 60, doc % 60),
            1,
        );
    }
    insert_doc("huge.md", "huge", "2026-06-01T00:00:00Z", HUGE_CHUNKS);
    conn.execute_batch("COMMIT").expect("commit");

    (db, SMALL_DOCS + HUGE_CHUNKS, SMALL_DOCS + 1)
}

/// A single huge document cannot consume the whole budget (#1165).
///
/// The huge document is the newest, so before this change the recency ordering
/// spent all 2,000 slots on it and `reached_documents` was 1 — every one of the
/// 300 small documents was invisible to the vector leg. Bounded per document it
/// contributes at most [`MAX_CHUNKS_PER_DOC`] chunks, which leaves room for all
/// of them.
#[test]
fn one_huge_document_cannot_starve_the_rest() {
    let dir = TempDir::new().unwrap();
    let (db, in_scope_chunks, in_scope_docs) = store_with_one_huge_document(&dir);

    let scan = search_chunks_with_scan(&db, &[1.0, 0.0, 0.0], 10, None).expect("search");

    // The huge document's share is capped, so the decode count is the small
    // documents plus at most one share of the huge one — NOT the whole budget.
    // Without the per-document cap this would be MAX_DECODED_CHUNKS (2,000) and
    // the small documents would contribute nothing.
    assert!(
        scan.decoded <= SMALL_DOCS + MAX_CHUNKS_PER_DOC,
        "the huge document must contribute at most {MAX_CHUNKS_PER_DOC} chunks, but \
         {} were decoded for {} small documents (uncapped it would take the whole \
         {MAX_DECODED_CHUNKS} budget)",
        scan.decoded,
        SMALL_DOCS
    );
    assert!(
        scan.decoded >= SMALL_DOCS,
        "every small document has a chunk inside the budget, so all {SMALL_DOCS} must \
         be decoded: {} were",
        scan.decoded
    );

    // The point of the fix: reachability, not just fairness. Every document fits
    // inside the budget once the huge one is bounded.
    assert_eq!(
        scan.reached_documents, in_scope_docs,
        "all {} documents fit in the budget once the huge one is bounded by \
         {MAX_CHUNKS_PER_DOC}; only {} were reached",
        in_scope_docs, scan.reached_documents
    );
    assert_eq!(
        scan.excluded_documents, 0,
        "nothing should be excluded here: {} in scope, {} reached",
        scan.in_scope_documents, scan.reached_documents
    );
    assert_eq!(
        scan.in_scope_chunks, in_scope_chunks,
        "in-scope chunk count must describe the corpus, not the window"
    );

    // The huge document is still searchable — bounding it must not drop it.
    assert!(
        scan.hits.iter().any(|h| h.path == "huge.md"),
        "the huge document must still be reachable: {:?}",
        scan.hits.iter().map(|h| &h.path).collect::<Vec<_>>()
    );
}

/// The per-document cap changes the SHAPE of the window, not its size: the
/// total decoded is still bounded by [`MAX_DECODED_CHUNKS`], and now spans far
/// more documents than the same budget did before (#1165).
///
/// Arithmetic for the fixture: 260 documents × 72 chunks. Each document strides
/// by `ceil(72 / 8) = 9`, keeping seq 0, 9, 18 … 63 — 8 chunks per document, so
/// 2,080 candidates against a 2,000 budget. The budget binds and exactly
/// `2000 / 8 = 250` documents fit.
#[test]
fn the_cap_bounds_total_decodes_while_spreading_across_documents() {
    let dir = TempDir::new().unwrap();
    let (db, seeded) = store_with_corpus(&dir, DOCS - 1);

    let scan = search_chunks_with_scan(&db, &[1.0, 0.0, 0.0], 10, None).expect("search");

    // (b) the total is still bounded — the #1130 property survives.
    assert!(
        scan.decoded <= MAX_DECODED_CHUNKS,
        "decoded {} embeddings, cap is {MAX_DECODED_CHUNKS}",
        scan.decoded
    );
    assert!(
        scan.decoded < seeded,
        "the scan decoded the whole corpus ({seeded}) despite the cap of {MAX_DECODED_CHUNKS}"
    );

    // The distribution: without the per-document share this fixture's window
    // would hold whole 72-chunk documents, i.e. 2000 / 72 ≈ 27 documents.
    let docs_inside_budget = MAX_DECODED_CHUNKS / 8;
    assert_eq!(
        scan.reached_documents, docs_inside_budget,
        "8 chunks per document over a {MAX_DECODED_CHUNKS} budget reaches exactly \
         {docs_inside_budget} documents"
    );
    assert!(
        scan.reached_documents > MAX_DECODED_CHUNKS / CHUNKS_PER_DOC,
        "the per-document share must reach strictly more documents than the \
         unchunked-budget baseline of {}: reached {}",
        MAX_DECODED_CHUNKS / CHUNKS_PER_DOC,
        scan.reached_documents
    );
}

/// The coverage figures are derivable from the returned struct, so the
/// exclusion is assertable without parsing log text (#1165).
#[test]
fn coverage_figures_are_self_consistent() {
    let dir = TempDir::new().unwrap();
    let (db, seeded) = store_with_corpus(&dir, DOCS - 1);

    let scan = search_chunks_with_scan(&db, &[1.0, 0.0, 0.0], 10, None).expect("search");

    // Scope describes the corpus, not the window.
    assert_eq!(
        scan.in_scope_chunks, seeded,
        "in_scope_chunks must count every chunk of every in-scope document"
    );
    assert_eq!(
        scan.in_scope_documents, DOCS,
        "in_scope_documents must count every in-scope document"
    );

    // The exclusion is the difference between the two — this is the figure the
    // issue asks to be reported, and the one that was missing entirely.
    assert_eq!(
        scan.reached_documents + scan.excluded_documents,
        scan.in_scope_documents,
        "reached + excluded must account for every in-scope document"
    );
    assert!(
        scan.excluded_documents > 0,
        "the fixture overflows the budget, so some documents MUST be reported \
         excluded — a zero here is the silent failure #1165 is about"
    );
    assert!(
        scan.reached_documents < scan.in_scope_documents,
        "the budget binds, so not every document can be reached"
    );

    // The boundary is reported as the oldest `modified_at` actually read.
    // Document 0 is oldest and the window covers the newest 250 of 260, so the
    // oldest reached is document 10.
    let oldest = scan
        .oldest_reached
        .as_deref()
        .expect("a non-empty window must report its oldest timestamp");
    assert_eq!(
        oldest,
        format!(
            "2026-01-01T{:02}:{:02}:{:02}Z",
            10 / 3600,
            (10 % 3600) / 60,
            10 % 60
        ),
        "oldest_reached must be the oldest modified_at inside the window"
    );
    // A real boundary, not the corpus head: document 0 exists and is OLDER than
    // the reported edge, which is what "excluded by the budget" means.
    assert!(
        oldest > "2026-01-01T00:00:00Z",
        "document 0 is outside the budget, so the reported edge must be newer \
         than it: {oldest}"
    );
}
