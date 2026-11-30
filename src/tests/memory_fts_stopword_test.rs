//! FTS query sanitiser: stopword stripping and the AND-then-OR fallback (#1129).
//!
//! The defect: every token was quoted and AND-joined, stopwords included, so a
//! natural-language query carried its function words at full BM25 weight and
//! the lexical leg ranked the wrong document first. These tests pin the three
//! behaviours that fix it — content-only AND, the all-stopword fallback, and
//! the OR retry when one content term is absent from the corpus.

use crate::memory::db::Store;
use crate::memory::search::*;

fn temp_store() -> (Store, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("memory.db")).unwrap();
    (store, dir)
}

fn insert(store: &Store, collection: &str, path: &str, body: &str) {
    let hash = Store::hash_content(body);
    store.insert_content(&hash, body, "now").unwrap();
    store
        .insert_document(collection, path, "", &hash, "now", "now")
        .unwrap();
}

/// The expression the FTS leg actually uses must carry no stopwords.
#[test]
fn sanitize_strips_stopwords() {
    assert_eq!(
        sanitize_fts_query("where is the in-flight guard"),
        "\"in-flight\" \"guard\""
    );
    // Case-insensitive: capitalised stopwords go too.
    assert_eq!(
        sanitize_fts_query("What Is The Retry Budget"),
        "\"Retry\" \"Budget\""
    );
    // Single-character tokens are dropped even when they are content.
    assert_eq!(sanitize_fts_query("a x rust"), "\"rust\"");
}

/// An all-stopword query keeps the pre-#1129 unfiltered expression rather than
/// collapsing to empty — `search_core` early-returns on an empty query, which
/// would turn `what is it` into a silent no-result.
#[test]
fn sanitize_all_stopwords_falls_back_to_unfiltered() {
    assert_eq!(sanitize_fts_query("what is it"), "\"what\" \"is\" \"it\"");
    // And the OR variant correctly reports that no content term survives.
    assert_eq!(sanitize_fts_query_or("what is it"), None);
}

/// An all-stopword query still returns rows through the store, not empty.
#[test]
fn all_stopword_query_still_returns_results() {
    let (store, _dir) = temp_store();
    insert(
        &store,
        "memory",
        "note.md",
        "what is it, the a of to in and for",
    );

    let q = sanitize_fts_query("what is it");
    assert!(!q.is_empty());
    let hits = store.search_fts(&q, 10, None).unwrap();
    assert_eq!(
        hits.len(),
        1,
        "all-stopword query must not become a no-result"
    );
    assert_eq!(hits[0].doc.path, "note.md");
}

/// A natural-language query whose content terms match exactly one document
/// ranks that document first — the measured defect (`where is the in-flight
/// guard` ranked the wrong file at rank 1 before the fix).
#[test]
fn natural_language_query_ranks_content_match_first() {
    let (store, _dir) = temp_store();
    // Distractor: heavy on the stopwords, matching none of the content terms.
    insert(
        &store,
        "memory",
        "distractor.md",
        "where is the this that which who when there their its",
    );
    // A document that carries the content terms but mentions them once.
    insert(
        &store,
        "memory",
        "passing.md",
        "alpha beta gamma delta epsilon zeta eta theta iota kappa lambda mu nu xi omicron pi rho sigma tau upsilon phi chi psi omega in-flight guard",
    );
    // The document the query actually asks for: the content terms are its
    // subject, so BM25 must put it ahead of the passing mention.
    insert(
        &store,
        "memory",
        "target.md",
        "in-flight guard in-flight guard in-flight guard",
    );

    let q = sanitize_fts_query("where is the in-flight guard");
    assert_eq!(q, "\"in-flight\" \"guard\"", "stopwords must not reach FTS");

    let hits = store.search_fts(&q, 10, None).unwrap();
    assert_eq!(
        hits.len(),
        2,
        "only documents carrying BOTH content terms qualify"
    );
    assert_eq!(
        hits[0].doc.path, "target.md",
        "the content-focused document must rank first"
    );
    // And the stopword-only distractor never qualifies at all.
    assert!(hits.iter().all(|h| h.doc.path != "distractor.md"));
}

/// When one content term is absent from the corpus the AND expression returns
/// nothing; the OR retry must surface the document the present term matches.
#[test]
fn and_then_or_fallback_fires_when_one_term_absent() {
    let (store, _dir) = temp_store();
    insert(
        &store,
        "memory",
        "present.md",
        "the in-flight guard is armed",
    );

    let query = "where is the in-flight zeppelin";
    let and_q = sanitize_fts_query(query);
    assert_eq!(and_q, "\"in-flight\" \"zeppelin\"");
    assert!(
        store.search_fts(&and_q, 10, None).unwrap().is_empty(),
        "AND over an absent term must match nothing"
    );

    let or_q = sanitize_fts_query_or(query).expect("two content terms survive");
    assert_eq!(or_q, "\"in-flight\" OR \"zeppelin\"");

    let hits = fts_with_or_fallback(&and_q, Some(or_q.as_str()), |q| {
        store.search_fts(q, 10, None)
    })
    .unwrap();
    assert_eq!(
        hits.len(),
        1,
        "OR retry must surface the present term's match"
    );
    assert_eq!(hits[0].doc.path, "present.md");
}

/// The fallback must NOT fire when AND already returns rows — precision is
/// kept, and a non-empty AND result is returned unchanged.
#[test]
fn or_fallback_does_not_fire_when_and_matches() {
    let (store, _dir) = temp_store();
    insert(&store, "memory", "a.md", "in-flight guard armed");
    insert(
        &store,
        "memory",
        "b.md",
        "in-flight only, nothing else here",
    );

    let and_q = sanitize_fts_query("where is the in-flight guard");
    let or_q = sanitize_fts_query_or("where is the in-flight guard");
    let hits =
        fts_with_or_fallback(&and_q, or_q.as_deref(), |q| store.search_fts(q, 10, None)).unwrap();

    assert_eq!(
        hits.len(),
        1,
        "AND precision must survive: b.md lacks 'guard'"
    );
    assert_eq!(hits[0].doc.path, "a.md");
}

/// With no content terms there is no OR expression, so the fallback is a no-op
/// and the caller's single unfiltered query stands.
#[test]
fn or_fallback_noop_without_content_terms() {
    let (store, _dir) = temp_store();
    insert(
        &store,
        "memory",
        "note.md",
        "what is it, the a of to in and for",
    );

    let and_q = sanitize_fts_query("what is it");
    assert_eq!(sanitize_fts_query_or("what is it"), None);

    let hits = fts_with_or_fallback(&and_q, None, |q| store.search_fts(q, 10, None)).unwrap();
    assert_eq!(hits.len(), 1);
}
