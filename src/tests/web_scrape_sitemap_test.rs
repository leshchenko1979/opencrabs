//! Tests for sitemap XML parsing. Prove `<loc>` extraction pulls every page URL,
//! decodes the `&amp;` entities generators emit in query strings, resolves
//! relative locs against the sitemap's own URL, and that the sitemap sniffer
//! recognizes both `<urlset>` leaves and `<sitemapindex>` documents. These are
//! the pure, network-free halves of the crawler; the async walk that fetches
//! nested sitemaps is exercised end-to-end, not here.
//!
//! The last group covers the non-export listing body (#1358): a listing cut by
//! `MAX_INLINE_BYTES` must SAY it was cut, and one that fits must be unchanged.

use crate::brain::tools::web_scrape::sitemap::{extract_locs, looks_like_sitemap};
use crate::brain::tools::web_scrape::tool::{
    MAX_INLINE_BYTES, SITEMAP_TRUNCATION_MARKER, sitemap_listing,
};
use url::Url;

#[test]
fn extracts_all_page_locs() {
    let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
        <urlset xmlns="http://www.sitemaps.org/schemas/sitemap/0.9">
          <url><loc>https://example.com/a</loc></url>
          <url><loc>https://example.com/b</loc></url>
          <url><loc>https://example.com/c</loc></url>
        </urlset>"#;
    let locs = extract_locs(xml, None);
    assert_eq!(locs.len(), 3);
    assert!(locs.contains(&"https://example.com/a".to_string()));
    assert!(locs.contains(&"https://example.com/c".to_string()));
}

#[test]
fn decodes_amp_entities_in_query_strings() {
    // Sitemap generators escape `&` as `&amp;` inside URLs; the raw loc must be
    // decoded back to a real, fetchable URL.
    let xml = r#"<urlset><url><loc>https://example.com/p?a=1&amp;b=2</loc></url></urlset>"#;
    let locs = extract_locs(xml, None);
    assert_eq!(locs, vec!["https://example.com/p?a=1&b=2".to_string()]);
}

#[test]
fn resolves_relative_locs_against_base() {
    // Rare but legal: a loc expressed relative to the sitemap's own location.
    let base = Url::parse("https://example.com/sitemap.xml").unwrap();
    let xml = r#"<urlset><url><loc>/blog/post-1</loc></url></urlset>"#;
    let locs = extract_locs(xml, Some(&base));
    assert_eq!(locs, vec!["https://example.com/blog/post-1".to_string()]);
}

#[test]
fn drops_relative_locs_without_a_base() {
    // With no base to resolve against, an un-absolutizable loc is dropped rather
    // than handed back as a broken relative string.
    let xml = r#"<urlset><url><loc>/blog/post-1</loc></url></urlset>"#;
    let locs = extract_locs(xml, None);
    assert!(locs.is_empty());
}

#[test]
fn extracts_nested_sitemap_locs_from_index() {
    // A `<sitemapindex>` lists child sitemaps as `<loc>` too — same extraction.
    let xml = r#"<sitemapindex>
          <sitemap><loc>https://example.com/sitemap-posts.xml</loc></sitemap>
          <sitemap><loc>https://example.com/sitemap-pages.xml</loc></sitemap>
        </sitemapindex>"#;
    let locs = extract_locs(xml, None);
    assert_eq!(locs.len(), 2);
    assert!(locs.contains(&"https://example.com/sitemap-posts.xml".to_string()));
}

#[test]
fn recognizes_urlset_and_index_documents() {
    assert!(looks_like_sitemap(
        r#"<urlset xmlns="http://www.sitemaps.org/schemas/sitemap/0.9">"#
    ));
    assert!(looks_like_sitemap("<sitemapindex>"));
    assert!(!looks_like_sitemap(
        "<html><body>not a sitemap</body></html>"
    ));
}

// ── #1358: a listing the byte cap cut must announce that it is incomplete ──
//
// `truncate_utf8` returns a bare `&str` and appends nothing, so the sitemap
// arm's body went `Found 2 500 page URLs in …:` followed by a list that just
// STOPPED — at a byte boundary that lands mid-URL. The sibling scrape-body arm
// in the same file already computed `markdown.len() > body.len()` and appended
// `[truncated to N of M bytes]`; the sitemap arm was the one of the three
// `web_scrape` arms that cut silently. A reader scores the site from the URLs
// it can see ("this site has ~2 222 pages") with nothing to tell it the rest
// exists. The notice has to be IN the body: `build_tool_result_content(success,
// error, output)` takes no metadata, so the `url_count` metadata key sitting on
// the same call could never have reached the model — same class as #1356.

const SITEMAP: &str = "https://example.com/sitemap.xml";

/// `count` distinct 44-byte URLs, so the joined listing's size is predictable:
/// `count * 44 + count - 1` (the separators).
fn uniform_pages(count: usize) -> Vec<String> {
    (0..count)
        .map(|i| format!("https://example.com/section/page-{i:06}.html"))
        .collect()
}

/// `count` URLs of `url_len` bytes each (the last one `extra_on_last` bytes
/// longer), so a joined listing can be landed on an exact byte count — the only
/// way to test the cap's boundary without depending on the URL text.
fn fixed_width_pages(count: usize, url_len: usize, extra_on_last: usize) -> Vec<String> {
    let mut pages: Vec<String> = (0..count)
        .map(|i| {
            let base = format!("https://example.com/{i:04}/");
            format!("{base}{}", "q".repeat(url_len - base.len()))
        })
        .collect();
    if extra_on_last > 0 {
        pages[count - 1].push_str(&"q".repeat(extra_on_last));
    }
    pages
}

/// The pre-#1358 body, verbatim: header, blank line, then the capped listing.
/// `truncate_str` only cuts, it does not append, so this is exactly what the
/// old `format!` produced.
fn pre_fix_body(pages: &[String], sitemap_url: &str) -> String {
    let joined = pages.join("\n");
    let listing = crate::utils::string::truncate_str(&joined, MAX_INLINE_BYTES);
    format!(
        "Found {} page URLs in {sitemap_url}:\n\n{listing}",
        pages.len()
    )
}

#[test]
fn over_cap_listing_announces_incompleteness_in_the_body() {
    // 2 500 uniform URLs join to 112 499 bytes — 12 499 over the 100 000 cap,
    // so the cut lands mid-URL (the listing's last line is `https://ex`).
    let pages = uniform_pages(2500);
    let joined = pages.join("\n");
    assert_eq!(
        joined.len(),
        2500 * 44 + 2499,
        "fixture must be 112 499 bytes"
    );

    let body = sitemap_listing(&pages, SITEMAP);

    // The announcement is present, in the body, and it is the LAST thing there.
    let cut = body
        .rfind(SITEMAP_TRUNCATION_MARKER)
        .expect("a capped listing must announce the cut in the body");
    assert!(
        body.trim_end().ends_with(']'),
        "the announcement must close the body: {:?}",
        &body[body.len().saturating_sub(200)..]
    );

    // It states the byte counts, the URL counts, and that the list is short.
    // 2 222 URLs survive the cut (each block is 45 bytes: 44 + separator), so
    // 278 of the 2 500 the header promises are NOT in the list.
    let note = &body[cut..];
    assert!(
        note.contains("first 100000 of 112499 bytes"),
        "note: {note}"
    );
    assert!(
        note.contains("2222 of 2500 page URLs shown"),
        "note: {note}"
    );
    assert!(note.contains("278 not shown"), "note: {note}");
    assert!(
        note.contains("INCOMPLETE"),
        "the note must say the list is incomplete, not merely report numbers: {note}"
    );

    // Additive-only: everything ahead of the notice is the pre-fix body, byte
    // for byte. The fix appends an announcement, it does not reshape the list.
    assert_eq!(body[..cut].trim_end(), pre_fix_body(&pages, SITEMAP));

    // The header still promises 2 500 URLs while the payload shows 2 222 — the
    // exact contradiction the notice exists to resolve.
    assert!(body.starts_with(&format!(
        "Found 2500 page URLs in {SITEMAP}:\n\nhttps://example.com/section/page-000000.html"
    )));
    let payload = &body[format!("Found 2500 page URLs in {SITEMAP}:\n\n").len()..cut];
    assert_eq!(payload.trim_end().lines().count(), 2223);
    assert_eq!(
        payload.trim_end().lines().last(),
        Some("https://ex"),
        "the cap really does cut mid-URL — which is why the cut needs saying"
    );

    // And it offers no remedy that does not exist: `export` scrapes pages to
    // disk and never returns the URL list, and no flag raises the cap. A note
    // pointing at either would be a false instruction.
    assert!(
        !note.to_ascii_lowercase().contains("export")
            && !note.to_ascii_lowercase().contains("re-run"),
        "the note must not invent a remedy: {note}"
    );
}

#[test]
fn under_cap_listing_is_byte_identical_to_before() {
    // NEGATIVE CONTROL. 900 uniform URLs join to 40 499 bytes — comfortably
    // under the cap. A note here would be pure noise, and a note that fires on
    // every listing teaches the reader to skip the one that matters.
    let pages = uniform_pages(900);
    let joined = pages.join("\n");
    assert_eq!(joined.len(), 900 * 44 + 899, "fixture must be 40 499 bytes");

    let body = sitemap_listing(&pages, SITEMAP);

    assert_eq!(
        body,
        pre_fix_body(&pages, SITEMAP),
        "an under-cap listing must render exactly as it did before #1358"
    );
    assert!(
        !body.contains(SITEMAP_TRUNCATION_MARKER),
        "a complete listing must not claim truncation"
    );
    assert!(
        !body.contains("truncated"),
        "body must carry no truncation note"
    );
}

#[test]
fn listing_exactly_at_the_cap_is_not_announced() {
    // BOUNDARY. 1 000 URLs of 99 bytes plus one extra byte on the last join to
    // EXACTLY `MAX_INLINE_BYTES`. Nothing was dropped, so nothing is announced;
    // the discriminator is strict `>`, matching the sibling scrape-body arm.
    let at_cap = fixed_width_pages(1000, 99, 1);
    let joined = at_cap.join("\n");
    assert_eq!(
        joined.len(),
        MAX_INLINE_BYTES,
        "fixture must land exactly on the cap"
    );

    let body = sitemap_listing(&at_cap, SITEMAP);
    assert_eq!(body, pre_fix_body(&at_cap, SITEMAP));
    assert!(
        !body.contains(SITEMAP_TRUNCATION_MARKER),
        "a listing that fits exactly must stay silent"
    );

    // One byte over the cap and the announcement appears — this is the strict
    // `>` pinned from both sides.
    let over = fixed_width_pages(1000, 99, 2);
    assert_eq!(over.join("\n").len(), MAX_INLINE_BYTES + 1);
    let body = sitemap_listing(&over, SITEMAP);
    let cut = body
        .rfind(SITEMAP_TRUNCATION_MARKER)
        .expect("one byte over the cap must announce");
    let note = &body[cut..];
    assert!(
        note.contains("first 100000 of 100001 bytes"),
        "note: {note}"
    );
    // The 1 000th URL lost its final byte, so it is NOT shown — 999 whole URLs
    // survive, not 1 000.
    assert!(note.contains("999 of 1000 page URLs shown"), "note: {note}");
    assert!(note.contains("1 not shown"), "note: {note}");
}

#[test]
fn a_url_whose_last_byte_lands_at_the_cut_counts_as_shown() {
    // The shown-count is derived from the byte prefix, so a cut that lands on a
    // URL's LAST byte (the next byte being its separator) must count that URL
    // as shown — otherwise the note under-reports by one and tells the reader
    // a URL it can see is missing.
    let mut pages = fixed_width_pages(1000, 99, 1); // joins to exactly the cap
    assert_eq!(pages.join("\n").len(), MAX_INLINE_BYTES);
    pages.push("https://example.com/tail-url".to_string());
    let joined = pages.join("\n");
    assert_eq!(
        joined.as_bytes()[MAX_INLINE_BYTES],
        b'\n',
        "cut lands on a separator"
    );

    let body = sitemap_listing(&pages, SITEMAP);
    let cut = body
        .rfind(SITEMAP_TRUNCATION_MARKER)
        .expect("a 1 001st URL past the cap must announce");
    let note = &body[cut..];
    assert!(
        note.contains("1000 of 1001 page URLs shown"),
        "note: {note}"
    );
    assert!(note.contains("1 not shown"), "note: {note}");
    assert!(
        body[..cut].trim_end().ends_with("qqqq"),
        "the 1 000th URL is in the payload, so it must be counted as shown"
    );
}
