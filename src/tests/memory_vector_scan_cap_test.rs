//! The vector scan is EXHAUSTIVE: it decodes every embedded chunk of every
//! active, in-scope document, so every indexed document is scoreable (#1171).
//!
//! History. #1130 bounded the scan at 2,000 decoded chunks to escape an 86 s p90
//! that later measurement showed to be cold page-in rather than decode cost.
//! #1165 then measured that the bound reached only 99 of 2,513 live documents and
//! added a per-document stride of 8 chunks to spread it. #1171 removed both
//! caps: the cap, not the scan, was what made ~80% of the corpus unreachable.
//!
//! These tests assert what defines that removal:
//!
//! 1. `decoded == seeded` — the scan decodes EVERY stored vector, not a bounded
//!    subset. This is the headline assertion, and it fails if any `LIMIT`
//!    returns to the SQL,
//! 2. `excluded_documents == 0` and `reached_documents == in_scope_documents` —
//!    no document is left unreachable,
//! 3. a small document that the old cap would have starved is found even beside
//!    one huge neighbour — the #1171 regression test,
//! 4. `skipped-too-large` placeholder rows are still excluded from scoring and
//!    from the in-scope count — that guarantee did not change, and
//! 5. retrieval still ranks a known match first, and `hits.len() <= limit` still
//!    holds.
//!
//! The store is built from the schema `db.rs` writes rather than through the
//! embedding engine, which needs a ~300 MB model download and AVX. What is
//! under test is the scan, not llama.cpp.

use std::path::PathBuf;

use rusqlite::Connection;
use tempfile::TempDir;

use crate::memory::vector_search::{search_chunks, search_chunks_with_scan};

/// The #1130 decode budget, removed in #1171. Kept here as a fixture floor: the
/// corpus must exceed it, or `decoded == seeded` would also hold under a
/// reintroduced cap and prove nothing.
const OLD_CAP: usize = 2_000;

/// A document count that fits the fixed-width timestamps below (one per second).
const DOCS: usize = 260;
/// Chunks per document: `260 * 12 = 3,120` seeded vectors, comfortably past the
/// removed [`OLD_CAP`], so a bounded scan would report `decoded < seeded`.
const CHUNKS_PER_DOC: usize = 12;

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
/// assert the scan decoded exactly that many.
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

    // One transaction: the fixture writes thousands of rows and an unbatched
    // insert commits per statement, which makes the suite slow enough to matter.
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

// ---------------------------------------------------------------------------
// The scan is exhaustive (#1171)
// ---------------------------------------------------------------------------

/// The headline assertion: the scan decodes EVERY seeded vector.
///
/// This replaces the old `decoded <= 2,000` cap test. The fixture holds
/// [`DOCS`] x [`CHUNKS_PER_DOC`] = 3,120 vectors, deliberately more than the
/// removed 2,000 budget, so `decoded == seeded` can only hold while the `LIMIT`
/// is absent from the SQL. A reintroduced cap shows up here as a short count.
#[test]
fn every_seeded_vector_is_decoded() {
    let dir = TempDir::new().unwrap();
    let (db, seeded) = store_with_corpus(&dir, DOCS - 1);
    assert!(
        seeded > OLD_CAP,
        "the fixture must exceed the removed {OLD_CAP}-chunk budget or this \
         proves nothing: {seeded} rows"
    );

    let scan = search_chunks_with_scan(&db, &[1.0, 0.0, 0.0], 10, None).expect("search");

    assert_eq!(
        scan.decoded, seeded,
        "an exhaustive scan decodes every stored vector; decoded {} of {seeded}",
        scan.decoded
    );
    assert_eq!(
        scan.in_scope_chunks, seeded,
        "in_scope_chunks must count every chunk of every in-scope document: {} vs {seeded}",
        scan.in_scope_chunks
    );
    assert!(
        scan.decoded > OLD_CAP,
        "decoded {} is at or under the removed {OLD_CAP} budget, which means a \
         cap is back",
        scan.decoded
    );
}

/// No document is left unreachable: `excluded_documents` is 0 and
/// `reached_documents` accounts for every in-scope document.
///
/// Under #1130, without the per-document stride, this fixture's 3,120 chunks
/// overflowed the 2,000 budget and the scan reported a positive exclusion. #1171
/// makes the two figures equal by construction; the assertion that remains is
/// that they stay equal.
#[test]
fn no_document_is_left_unreachable() {
    let dir = TempDir::new().unwrap();
    let (db, seeded) = store_with_corpus(&dir, DOCS - 1);

    let scan = search_chunks_with_scan(&db, &[1.0, 0.0, 0.0], 10, None).expect("search");

    assert_eq!(
        scan.in_scope_documents, DOCS,
        "in_scope_documents must count every in-scope document: {} vs {DOCS}",
        scan.in_scope_documents
    );
    assert_eq!(
        scan.excluded_documents, 0,
        "an exhaustive scan excludes nothing; {} of {} documents were excluded",
        scan.excluded_documents, scan.in_scope_documents
    );
    assert_eq!(
        scan.reached_documents, scan.in_scope_documents,
        "every in-scope document must be reached: {} of {}",
        scan.reached_documents, scan.in_scope_documents
    );
    assert_eq!(
        scan.reached_documents + scan.excluded_documents,
        scan.in_scope_documents,
        "reached + excluded must still account for every in-scope document"
    );

    // The scan reaches the whole corpus, so the oldest timestamp it read is the
    // oldest document in the store — document 0's fixture stamp.
    let oldest = scan
        .oldest_reached
        .as_deref()
        .expect("a non-empty scan must report its oldest timestamp");
    assert_eq!(
        oldest, "2026-01-01T00:00:00Z",
        "the exhaustive scan must read back to the oldest document: {oldest}"
    );
    assert_eq!(
        scan.in_scope_chunks, seeded,
        "the scan must be in scope of every seeded chunk: {} vs {seeded}",
        scan.in_scope_chunks
    );
}

// ---------------------------------------------------------------------------
// Regression for #1171: the cap starved small documents
// ---------------------------------------------------------------------------

/// A huge document far larger than any fair share. Under the removed rules it
/// kept 8 chunks, strided by `ceil(200 / 8) = 25`, so it was not itself the
/// whole budget — the starvation came from the small documents below
/// outnumbering what the budget could hold.
const HUGE_CHUNKS: usize = 200;
/// Single-chunk documents, all older than the huge one. Chosen so the strided
/// candidate pool (`2,400 + 8 = 2,408`) overflows the removed 2,000 budget by
/// ~400 documents — the live store's shape (2,513 documents over 13,774 chunks),
/// scaled down to a test-sized fixture.
const SMALL_DOCS: usize = 2_400;

/// A store holding one enormous document plus `SMALL_DOCS` single-chunk ones,
/// with the probe vector matching the OLDEST small document.
///
/// The huge document is the newest, which is the worst case for a
/// recency-ordered window: under #1165 the pool was 2,408 candidates against a
/// 2,000 budget, and the newest-first `ORDER BY` filled it with the huge
/// document plus the newest ~1,992 small ones. The ~408 oldest small documents —
/// including `small-0000.md`, the only one holding an aligned vector — fell
/// outside the window and were unreachable. Exhaustively they are all scored.
///
/// Returns the db path and `(seeded_chunks, in_scope_documents)`.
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
            // Only the oldest small document's single chunk points along the
            // probe axis. Every other chunk — including all of the huge
            // document's — points away (cosine 0.0), so a hit on
            // `small-0000.md` can only come from reaching that document at all.
            let blob: &[u8] = if hash == "s0000" && seq == 0 {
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
            &format!("small-{doc:04}.md"),
            &format!("s{doc:04}"),
            &format!(
                "2026-01-01T{:02}:{:02}:{:02}Z",
                doc / 3600,
                (doc % 3600) / 60,
                doc % 60
            ),
            1,
        );
    }
    insert_doc("huge.md", "huge", "2026-06-01T00:00:00Z", HUGE_CHUNKS);
    conn.execute_batch("COMMIT").expect("commit");

    (db, SMALL_DOCS + HUGE_CHUNKS, SMALL_DOCS + 1)
}

/// The #1171 regression: a small document the old cap would have starved is
/// found, and nothing is excluded.
///
/// The probe matches the OLDEST small document, which a recency-ordered window
/// reached last — and, at this corpus size, not at all. Under #1165 the window
/// held the newest 2,000 of 2,408 candidates, so `small-0000.md` was outside it
/// and the query returned no hit for it. Now every document is scored and it
/// ranks first, because it is the only one with a non-zero cosine.
#[test]
fn a_small_document_is_found_beside_a_huge_neighbour() {
    let dir = TempDir::new().unwrap();
    let (db, seeded, in_scope_docs) = store_with_one_huge_document(&dir);
    assert!(
        seeded > OLD_CAP,
        "the fixture must overflow the removed {OLD_CAP}-chunk budget or it \
         cannot show starvation: {seeded} rows"
    );

    let scan = search_chunks_with_scan(&db, &[1.0, 0.0, 0.0], 10, None).expect("search");

    // Exhaustive: the whole corpus is decoded and in scope, however lopsided it
    // is. This is what makes the starved document reachable.
    assert_eq!(
        scan.decoded, seeded,
        "the scan must decode all {seeded} chunks beside a {HUGE_CHUNKS}-chunk \
         document; it decoded {}",
        scan.decoded
    );
    assert_eq!(
        scan.in_scope_chunks, seeded,
        "in_scope_chunks must describe the corpus: {} vs {seeded}",
        scan.in_scope_chunks
    );
    assert_eq!(
        scan.in_scope_documents, in_scope_docs,
        "in_scope_documents must count the huge document and all {SMALL_DOCS} \
         small ones: {} vs {in_scope_docs}",
        scan.in_scope_documents
    );
    assert_eq!(
        scan.excluded_documents, 0,
        "no document may be excluded beside a huge neighbour: {} excluded",
        scan.excluded_documents
    );
    assert_eq!(
        scan.reached_documents, in_scope_docs,
        "all {in_scope_docs} documents must be reached; only {} were",
        scan.reached_documents
    );

    // The actual regression assertion: the starved document is scored, and it
    // wins, because it holds the only aligned chunk.
    let found = scan.hits.iter().find(|h| h.path == "small-0000.md");
    assert!(
        found.is_some(),
        "the oldest small document holds the only aligned chunk and must be \
         found; hits were {:?}",
        scan.hits.iter().map(|h| &h.path).collect::<Vec<_>>()
    );
    let hit = found.expect("just asserted to be present");
    assert!(
        hit.score > 0.9,
        "the aligned chunk must score near 1.0, got {}",
        hit.score
    );
    assert_eq!(
        scan.hits[0].path, "small-0000.md",
        "the only positive-scoring document must rank first: {:?}",
        scan.hits[0].path
    );
}

// ---------------------------------------------------------------------------
// Placeholder rows are still excluded (#1130 guarantee, unchanged by #1171)
// ---------------------------------------------------------------------------

/// `skipped-too-large` placeholders are never scored and never counted.
///
/// The `cv.model <> 'skipped-too-large'` predicate filters these in SQL, so they
/// are not merely skipped after decoding — they are never read. Asserting both
/// `decoded == 0` and `in_scope_chunks == 0` pins both halves of that: a future
/// "optimisation" that dropped the predicate from either query would decode
/// every empty blob, return zero-length vectors as hits, and report a scope
/// count that disagrees with what was decoded.
#[test]
fn placeholder_vectors_are_never_scored_or_counted() {
    let dir = TempDir::new().unwrap();
    let (db, seeded) = store_with_corpus(&dir, DOCS - 1);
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
        "placeholder rows must be filtered in SQL, before the decode loop; \
         {} of {seeded} were decoded",
        scan.decoded
    );
    assert_eq!(
        scan.in_scope_chunks, 0,
        "placeholder rows must not be counted in in_scope_chunks: {} of {seeded} rows",
        scan.in_scope_chunks
    );
    assert_eq!(
        scan.in_scope_documents, 0,
        "a store of nothing but placeholders has no in-scope documents: {}",
        scan.in_scope_documents
    );
    assert_eq!(
        scan.reached_documents, 0,
        "nothing in scope means nothing reached: {}",
        scan.reached_documents
    );
    assert!(
        scan.oldest_reached.is_none(),
        "a scan that read no row must report no oldest timestamp: {:?}",
        scan.oldest_reached
    );
}

/// Placeholders are excluded per ROW, not per store: marking one document's
/// chunks leaves the rest of the corpus scanned in full, with the counts short
/// by exactly that document.
///
/// This is the case the all-placeholder test cannot show, and the one that
/// matters — the predicate must not degrade into "skip the whole store".
#[test]
fn placeholder_chunks_are_excluded_per_row() {
    let dir = TempDir::new().unwrap();
    // The aligned chunk sits in the newest document, which is NOT the one
    // marked, so retrieval must still work around the exclusion.
    let (db, seeded) = store_with_corpus(&dir, DOCS - 1);
    {
        let conn = Connection::open(&db).unwrap();
        // `h00` is document 0, the oldest — so the drop is visible in
        // `oldest_reached` as well as in the counts.
        conn.execute(
            "UPDATE content_vectors SET model = 'skipped-too-large' WHERE hash = 'h00'",
            [],
        )
        .unwrap();
    }

    let scan = search_chunks_with_scan(&db, &[1.0, 0.0, 0.0], 10, None).expect("search");

    let expected_chunks = seeded - CHUNKS_PER_DOC;
    assert_eq!(
        scan.in_scope_chunks, expected_chunks,
        "the {} placeholder chunks must not be counted in scope: {} vs {expected_chunks}",
        CHUNKS_PER_DOC, scan.in_scope_chunks
    );
    assert_eq!(
        scan.decoded, expected_chunks,
        "every non-placeholder chunk must still be decoded: {} vs {expected_chunks}",
        scan.decoded
    );
    assert_eq!(
        scan.in_scope_documents,
        DOCS - 1,
        "a document of nothing but placeholders is not in scope: {} vs {}",
        scan.in_scope_documents,
        DOCS - 1
    );
    assert!(
        !scan.hits.iter().any(|h| h.path == "doc-00.md"),
        "the placeholder-only document must not appear in the results: {:?}",
        scan.hits.iter().map(|h| &h.path).collect::<Vec<_>>()
    );
    assert_eq!(
        scan.hits[0].path,
        format!("doc-{:02}.md", DOCS - 1),
        "the aligned chunk in the newest document must still rank first: {:?}",
        scan.hits[0].path
    );
    // Document 0 is out of scope, so the oldest row actually read is document 1.
    assert_eq!(
        scan.oldest_reached.as_deref(),
        Some("2026-01-01T00:00:01Z"),
        "oldest_reached must describe the rows actually read, not the corpus: {:?}",
        scan.oldest_reached
    );
}

// ---------------------------------------------------------------------------
// Retrieval is unchanged (#1130 guarantee, unchanged by #1171)
// ---------------------------------------------------------------------------

/// A known match still ranks first, and `hits.truncate(limit)` still bounds the
/// result set.
///
/// Every document in the corpus produces a candidate, so the result set is
/// exactly `limit` long — removing the caps changed how much is scanned, not how
/// much is returned.
#[test]
fn retrieval_ranks_the_known_match_first() {
    let dir = TempDir::new().unwrap();
    let (db, _seeded) = store_with_corpus(&dir, DOCS - 1);

    let limit = 5;
    let hits = search_chunks(&db, &[1.0, 0.0, 0.0], limit, None).expect("search");

    assert_eq!(
        hits.len(),
        limit,
        "the corpus holds {DOCS} scoreable documents, so the limit must be \
         filled: {} hits",
        hits.len()
    );
    assert!(
        hits.len() <= limit,
        "the caller's limit must bound the result set: {} hits",
        hits.len()
    );
    assert_eq!(
        hits[0].path,
        format!("doc-{:02}.md", DOCS - 1),
        "the newest document holds the only aligned chunk, so it must rank \
         first: {:?}",
        hits[0].path
    );
    assert!(hits[0].score > 0.9, "score was {}", hits[0].score);
    // Every other document is orthogonal to the probe, so nothing else scores.
    assert!(
        hits[1..].iter().all(|h| h.score <= 0.001),
        "only the aligned document may score above zero: {:?}",
        hits.iter()
            .map(|h| (h.path.as_str(), h.score))
            .collect::<Vec<_>>()
    );
}
