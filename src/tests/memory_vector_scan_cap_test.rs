//! The vector scan decodes a bounded number of embeddings per query (#1130).
//!
//! `search_chunks` used to select and decode the embedding blob of EVERY
//! embedded chunk in the store. On the live ops store that was 14,661 blobs per
//! query, decoded in a Rust loop inside `spawn_blocking` while holding the
//! `Store` mutex — the 86 s p90 in the issue.
//!
//! These tests seed a store larger than the cap and assert three things that
//! together define the fix:
//!
//! 1. the decode count is bounded by [`MAX_DECODED_CHUNKS`] (the cap is real,
//!    not a comment),
//! 2. a working search still returns its results (the cap does not zero out
//!    retrieval), and
//! 3. `skipped-too-large` placeholder rows are still excluded — a bounded scan
//!    must not loosen that guarantee.
//!
//! The store is built from the schema `db.rs` writes rather than through the
//! embedding engine, which needs a ~300 MB model download and AVX. What is
//! under test is the scan, not llama.cpp.

use std::path::PathBuf;

use rusqlite::Connection;
use tempfile::TempDir;

use crate::memory::vector_search::{MAX_DECODED_CHUNKS, search_chunks, search_chunks_with_scan};

/// A document count that fits the fixed-width timestamps below (one per minute).
const DOCS: usize = 30;
/// Enough chunks per document that `DOCS * CHUNKS_PER_DOC` comfortably exceeds
/// the cap: 30 * 120 = 3,600 against a 2,000 budget.
const CHUNKS_PER_DOC: usize = 120;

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

    for doc in 0..DOCS {
        let hash = format!("h{doc:02}");
        let path = format!("doc-{doc:02}.md");
        // Fixed width, one distinct minute per document, oldest first.
        let modified_at = format!("2026-01-01T00:{doc:02}:00Z");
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
