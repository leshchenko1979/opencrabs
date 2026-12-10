//! Tests for the Telegram mermaid-diagram render path (#1044).
//!
//! Pure, network-free coverage of the building blocks in
//! [`crate::channels::telegram::rich::mermaid`]: base64url encoding, fence
//! detection, the HTTP accept/reject decision, the failure-note builder, the
//! image/failure HTML shapes, and the block-resolution walk (exercised only
//! on non-mermaid blocks so no HTTP is performed). The config-gated entry
//! point `should_render_mermaid` is not unit-tested because it reads the live
//! `Config`, whose values in tests depend on the embedded example config.

use crate::channels::telegram::rich::api::{
    build_body_markdown_media_edit, build_body_markdown_media_target, multipart_scalar_fields,
};
use crate::channels::telegram::rich::ast::{Block, Inline, MermaidResult};
use crate::channels::telegram::rich::mermaid::{
    MediaEntry, MediaKind, MermaidStyle, PREVALIDATE_CONNECT_TIMEOUT_SECS,
    PREVALIDATE_TIMEOUT_SECS, base64url, cache_get, cache_put, classify_render_failure, error_note,
    failure_html, find_mermaid_fences, has_mermaid_fence, image_html, ink_url, ink_url_svg,
    is_diagram_capped, is_image_response, looks_like_mermaid_source, markdown_failure_block,
    markdown_failure_block_with_link, neutralize_orphan_photo_refs, neutralize_prose_media_html,
    replacement_for, resolve_blocks, resolve_markdown_media_reporting, svg_link_md,
    unresolved_media_refs, unresolved_media_refs_by,
};
use crate::channels::telegram::rich::normalize_rich_markdown_with_media;
use crate::channels::telegram::rich::{markdown_to_html_mermaid, markdown_to_html_mermaid_p};

/// The render style every test in this module threads through the mermaid
/// URL and cache builders. `auto`/`auto` resolves against the ACTIVE theme,
/// which is `crab-dark` until a test calls `theme::set` — so these tests stay
/// deterministic without touching the process-global config, and they pin the
/// defaults a stock install ships.
fn style() -> MermaidStyle {
    MermaidStyle::from_values("auto", "auto")
}

// ---------------------------------------------------------------------------
// base64url
// ---------------------------------------------------------------------------

#[test]
fn base64url_matches_rfc4648_url_safe_no_pad() {
    // No special chars, padding stripped.
    assert_eq!(base64url("hello world"), "aGVsbG8gd29ybGQ");
    // Standard '+' maps to '-'.
    assert_eq!(base64url("~~~"), "fn5-");
    // Standard '/' maps to '_' (and padding still stripped).
    assert_eq!(base64url("????"), "Pz8_Pw");
}

#[test]
fn base64url_output_never_contains_forbidden_chars() {
    for input in [
        "a",
        "ab",
        "abc",
        "mermaid graph TD; A-->B",
        "héllo wörld",
        "????~~~~",
    ] {
        let out = base64url(input);
        assert!(!out.contains('+'), "unexpected '+' in {out}");
        assert!(!out.contains('/'), "unexpected '/' in {out}");
        assert!(!out.contains('='), "unexpected '=' padding in {out}");
    }
}

#[test]
fn base64url_round_trips() {
    use base64::Engine as _;
    for input in ["graph TD; A-->B;", "flowchart LR\n  X --> Y", "ünïcode ✓"] {
        let encoded = base64url(input);
        let decoded = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(encoded.as_bytes())
            .expect("base64url must decode");
        assert_eq!(String::from_utf8(decoded).unwrap(), input);
    }
}

// ---------------------------------------------------------------------------
// has_mermaid_fence
// ---------------------------------------------------------------------------

#[test]
fn has_mermaid_fence_detects_tagged_fence() {
    assert!(has_mermaid_fence("```mermaid\ngraph TD;\n```"));
    assert!(has_mermaid_fence("before\n```mermaid\nA-->B\n```\nafter"));
}

#[test]
fn has_mermaid_fence_is_case_insensitive_and_tolerates_space() {
    assert!(has_mermaid_fence("```Mermaid\ngraph TD;\n```"));
    assert!(has_mermaid_fence("``` mermaid\ngraph TD;\n```"));
}

#[test]
fn has_mermaid_fence_rejects_other_or_missing_fences() {
    assert!(!has_mermaid_fence("```rust\nfn main() {}\n```"));
    assert!(!has_mermaid_fence("plain prose, no fences"));
    assert!(!has_mermaid_fence("I like mermaid diagrams"));
    assert!(!has_mermaid_fence("```\nuntagged fence\n```"));
}

// ---------------------------------------------------------------------------
// is_image_response
// ---------------------------------------------------------------------------

#[test]
fn is_image_response_accepts_2xx_image() {
    assert!(is_image_response(200, "image/jpeg"));
    assert!(is_image_response(200, "image/png"));
    assert!(is_image_response(200, "image/svg+xml"));
    assert!(is_image_response(200, "image/png; charset=binary"));
    assert!(is_image_response(204, "image/webp"));
}

#[test]
fn is_image_response_is_case_insensitive_on_content_type() {
    assert!(is_image_response(200, "IMAGE/PNG"));
    assert!(is_image_response(200, "Image/Jpeg"));
}

#[test]
fn is_image_response_rejects_non_2xx_or_non_image() {
    assert!(!is_image_response(400, "image/jpeg"));
    assert!(!is_image_response(500, "image/png"));
    assert!(!is_image_response(200, "text/plain"));
    assert!(!is_image_response(200, "text/html"));
    assert!(!is_image_response(200, ""));
    // 300 is outside the 2xx success range.
    assert!(!is_image_response(300, "image/png"));
}

// ---------------------------------------------------------------------------
// error_note
// ---------------------------------------------------------------------------

#[test]
fn error_note_returns_body_when_present() {
    assert_eq!(
        error_note(400, "Parse error on line 2: got 'LINK'"),
        "Parse error on line 2: got 'LINK'"
    );
}

#[test]
fn error_note_trims_whitespace() {
    assert_eq!(error_note(400, "   some error   "), "some error");
}

#[test]
fn error_note_falls_back_to_status_on_empty_body() {
    assert_eq!(error_note(500, ""), "diagram renderer returned HTTP 500");
    assert_eq!(error_note(400, "   "), "diagram renderer returned HTTP 400");
}

#[test]
fn error_note_caps_length() {
    let long = "x".repeat(1000);
    let note = error_note(400, &long);
    assert_eq!(note.chars().count(), 400);
}

// ---------------------------------------------------------------------------
// ---------------------------------------------------------------------------
// error_note — markup reduction (#636)
// ---------------------------------------------------------------------------

/// The real nginx/Cloudflare error page mermaid.ink's fronting proxy returns
/// when a render is throttled or the source is oversized: an HTML document
/// whose only useful field is its `<title>`. Captured from the live renderer
/// (400 bytes, `text/html`) and embedded verbatim.
const REAL_HTML_ERROR_BODY: &str = "<html>\r\n<head><title>503 Service Temporarily Unavailable</title></head>\r\n<body>\r\n<center><h1>503 Service Temporarily Unavailable</h1></center>\r\n<hr><center>nginx/1.30.5</center>\r\n<script type=\"module\" src=\"https://static.cloudflareinsights.com/beacon.min.js/v31edd6df95cf4e85bb4c19e7a9bdbcba1788362987495\" integrity=\"sha512-iIg7k2xntmwu6/uSb5tpc/hySgZc4eoL31yB29W6tJFo2akwjPWcEqnCEdJvGexCL0KEQwVYv5Bl";

#[test]
fn error_note_reduces_a_markup_body_to_its_title() {
    let note = error_note(503, REAL_HTML_ERROR_BODY);
    assert_eq!(note, "503 Service Temporarily Unavailable");
    // The whole point: no raw markup and no script URL reaches the user.
    assert!(!note.contains('<'), "raw markup reached the note: {note}");
    assert!(
        !note.contains("cloudflareinsights"),
        "a script URL reached the note: {note}"
    );
}

#[test]
fn error_note_markup_without_a_title_falls_back_to_the_status_line() {
    assert_eq!(
        error_note(502, "<html><body><p>Bad Gateway</p></body></html>"),
        "diagram renderer returned HTTP 502"
    );
}

#[test]
fn error_note_markup_with_a_blank_title_falls_back_to_the_status_line() {
    assert_eq!(
        error_note(504, "<html><head><title></title></head></html>"),
        "diagram renderer returned HTTP 504"
    );
    assert_eq!(
        error_note(504, "<html><head><title>   </title></head></html>"),
        "diagram renderer returned HTTP 504"
    );
}

#[test]
fn error_note_matches_the_title_tag_case_insensitively() {
    assert_eq!(
        error_note(
            503,
            "<HTML><HEAD><TITLE>Upstream boom</TITLE></HEAD></HTML>"
        ),
        "Upstream boom"
    );
    assert_eq!(
        error_note(503, "<html><head><TiTlE>Mixed case</tItLe></head></html>"),
        "Mixed case"
    );
}

#[test]
fn error_note_keeps_a_plain_text_body_verbatim() {
    // The falsifying input for a naive fix: a plain-text body carrying '<'
    // MID-string is not markup, and reducing it would destroy the diagnosis.
    assert_eq!(
        error_note(400, "Parse error: expected '<' but got '>' on line 4"),
        "Parse error: expected '<' but got '>' on line 4"
    );
    // Leading whitespace is trimmed before the markup test, so a plain body
    // that merely starts with a space still passes through as text.
    assert_eq!(
        error_note(400, "  Lexical error on line 1"),
        "Lexical error on line 1"
    );
}

#[test]
fn error_note_caps_a_markup_title_too() {
    let long_title = "T".repeat(1000);
    let body = format!("<html><head><title>{long_title}</title></head></html>");
    assert_eq!(error_note(503, &body).chars().count(), 400);
}

#[test]
fn error_note_handles_non_ascii_without_panicking() {
    // Multi-byte text INSIDE the title, and BEFORE it: the tag search runs on
    // bytes and `str::get` refuses an off-boundary slice instead of
    // panicking, so a Cyrillic or emoji body must degrade, never crash.
    assert_eq!(
        error_note(503, "<html><head><title>Ошибка</title></head></html>"),
        "Ошибка"
    );
    assert_eq!(
        error_note(
            503,
            "<html><body>ошибка</body><title>🔍 boom</title></html>"
        ),
        "🔍 boom"
    );
    // A body with no title at all still degrades to the status line.
    assert_eq!(
        error_note(503, "<html><body>ё</body></html>"),
        "diagram renderer returned HTTP 503"
    );
}

// image_html / failure_html
// ---------------------------------------------------------------------------

#[test]
fn image_html_wraps_url_in_figure() {
    assert_eq!(
        image_html("https://mermaid.ink/img/abc123"),
        "<figure><img src=\"https://mermaid.ink/img/abc123\"/></figure>"
    );
}

#[test]
fn image_html_escapes_url_entities() {
    assert_eq!(
        image_html("a&b<c>"),
        "<figure><img src=\"a&amp;b&lt;c&gt;\"/></figure>"
    );
}

#[test]
fn failure_html_contains_warning_error_and_source() {
    let html = failure_html("Parse error on line 2", "graph TD; A-->B");
    assert!(html.contains("<b>⚠️ Mermaid diagram could not be rendered</b>"));
    assert!(html.contains("<blockquote>Parse error on line 2</blockquote>"));
    assert!(html.contains("<pre><code>graph TD; A--&gt;B</code></pre>"));
}

#[test]
fn failure_html_escapes_error_and_source() {
    let html = failure_html("<script>alert(1)</script>", "a < b & c");
    assert!(html.contains("&lt;script&gt;alert(1)&lt;/script&gt;"));
    assert!(html.contains("a &lt; b &amp; c"));
    assert!(!html.contains("<script>"));
}

// ---------------------------------------------------------------------------
// resolve_blocks (non-mermaid only — no network)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn resolve_blocks_passes_through_non_mermaid() {
    let blocks = vec![
        Block::Paragraph(vec![Inline::Text("hello".into())]),
        Block::Code {
            lang: Some("rust".into()),
            text: "fn main() {}".into(),
        },
    ];
    let resolved = resolve_blocks(blocks.clone()).await;
    assert_eq!(resolved, blocks, "non-mermaid blocks must be untouched");
}

#[tokio::test]
async fn resolve_blocks_empty_input() {
    let resolved = resolve_blocks(Vec::new()).await;
    assert!(resolved.is_empty());
}

// ---------------------------------------------------------------------------
// markdown_to_html_mermaid (no mermaid fence — exercises the full
// parse -> resolve -> render pipeline without any network call)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn markdown_to_html_mermaid_renders_plain_markdown() {
    let html = markdown_to_html_mermaid("# Hi\n\nSome **bold** text.").await;
    assert_eq!(html, "<b>Hi</b>\n\nSome <b>bold</b> text.");
}

// ---------------------------------------------------------------------------
// find_mermaid_fences
// ---------------------------------------------------------------------------

#[test]
fn find_mermaid_fences_locates_single_fence_with_range_and_source() {
    let text = "before\n```mermaid\ngraph TD;\nA-->B\n```\nafter";
    let fences = find_mermaid_fences(text);
    assert_eq!(fences.len(), 1);
    let f = &fences[0];
    // start points at the opening fence line, end just past the closing one.
    assert_eq!(&text[f.start..f.end], "```mermaid\ngraph TD;\nA-->B\n```\n");
    assert_eq!(f.source, "graph TD;\nA-->B\n");
}

#[test]
fn find_mermaid_fences_locates_multiple_and_orders_them() {
    let text = "```mermaid\nA\n```\nmid\n```mermaid\nB\n```";
    let fences = find_mermaid_fences(text);
    assert_eq!(fences.len(), 2);
    assert_eq!(fences[0].source, "A\n");
    assert_eq!(fences[1].source, "B\n");
    assert!(fences[0].start < fences[1].start);
}

#[test]
fn find_mermaid_fences_ignores_non_mermaid_and_unclosed() {
    assert!(find_mermaid_fences("```rust\nfn main() {}\n```").is_empty());
    assert!(find_mermaid_fences("no fences").is_empty());
    // Unclosed fence: no closing ``` so nothing is captured.
    assert!(find_mermaid_fences("```mermaid\ngraph TD;\n").is_empty());
}

// ---------------------------------------------------------------------------
// replacement_for (pure, no network)
// ---------------------------------------------------------------------------

#[test]
fn replacement_for_image_emits_media_reference_and_entry() {
    let outcome = MermaidResult::Image("https://mermaid.ink/img/xyz".into());
    let (md, entry) = replacement_for(&outcome, 0, "graph TD;", &style());
    assert!(md.starts_with("![diagram](tg://photo?id=diag0)"));
    assert!(md.contains("[Open SVG vector](https://mermaid.ink/svg/"));
    let e = entry.expect("image outcome must carry a media entry");
    assert_eq!(e.id, "diag0");
    assert_eq!(e.url, Some("https://mermaid.ink/img/xyz".into()));
    assert!(e.bytes.is_none());
}

#[test]
fn replacement_for_image_uses_fence_index_in_id() {
    let outcome = MermaidResult::Image("u".into());
    let (md, entry) = replacement_for(&outcome, 3, "src", &style());
    assert!(md.starts_with("![diagram](tg://photo?id=diag3)"));
    assert_eq!(entry.unwrap().id, "diag3");
}

#[test]
fn replacement_for_image_bytes_carries_png_and_no_url() {
    let outcome = MermaidResult::ImageBytes(vec![0x89, b'P', b'N', b'G', 0, 0, 0, 0]);
    let (md, entry) = replacement_for(&outcome, 1, "graph TD;", &style());
    // Dimensions not parseable from dummy 8-byte slice -> not capped -> no link
    assert_eq!(md, "![diagram](tg://photo?id=diag1)");
    let e = entry.expect("bytes outcome must carry a media entry");
    assert_eq!(e.id, "diag1");
    assert!(e.url.is_none());
    assert_eq!(
        e.bytes.as_deref(),
        Some(&[0x89, b'P', b'N', b'G', 0, 0, 0, 0][..])
    );
}

#[test]
fn replacement_for_image_bytes_appends_svg_link_when_capped() {
    // Construct a minimal PNG IHDR with 1500x800 dimensions (w > STANDARD_VIEWPORT_MAX_WIDTH 1200)
    let mut png = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
    let len: u32 = 13;
    png.extend_from_slice(&len.to_be_bytes());
    png.extend_from_slice(b"IHDR");
    let width: u32 = 1500;
    let height: u32 = 800;
    png.extend_from_slice(&width.to_be_bytes());
    png.extend_from_slice(&height.to_be_bytes());
    png.extend_from_slice(&[8, 6, 0, 0, 0]); // 8-bit RGBA
    png.extend_from_slice(&[0, 0, 0, 0]); // dummy CRC

    let outcome = MermaidResult::ImageBytes(png);
    let (md, entry) = replacement_for(&outcome, 2, "flowchart TD\nA-->B", &style());
    assert!(md.starts_with("![diagram](tg://photo?id=diag2)"));
    assert!(md.contains("\n[Open SVG vector](https://mermaid.ink/svg/"));
    assert!(
        md.ends_with('\n'),
        "vector link replacement must end with newline for clean block separation"
    );
    assert!(entry.is_some());
}

#[test]
fn svg_link_md_is_padded_with_newlines() {
    let link = svg_link_md(&style(), "graph TD;\nA-->B;");
    assert!(link.starts_with('\n'), "svg link should start on new line");
    assert!(
        link.ends_with('\n'),
        "svg link must end with newline to prevent abutting subsequent table headers (#239)"
    );
}

#[test]
fn is_diagram_capped_checks_dimensions_and_aspect_ratio() {
    // Normal bounds
    assert!(!is_diagram_capped(800, 1000));
    assert!(!is_diagram_capped(1200, 1800));

    // Width capped (> 1200)
    assert!(is_diagram_capped(1201, 800));

    // Height capped (> 1800)
    assert!(is_diagram_capped(800, 1801));

    // Aspect ratio: too wide (w/h > 2.5)
    assert!(is_diagram_capped(1000, 300));

    // Aspect ratio: too tall (h/w > 3.0)
    assert!(is_diagram_capped(300, 1000));
}

#[test]
fn replacement_for_failed_emits_failure_block_and_no_entry() {
    let outcome = MermaidResult::Failed("diagram renderer timed out".into());
    let (md, entry) = replacement_for(&outcome, 0, "graph TD;", &style());
    assert!(
        entry.is_none(),
        "failed outcome must not carry a media entry"
    );
    // #1741: a Failed outcome is transient, so the block says the renderer
    // failed and the diagram was not the problem.
    assert!(md.contains("your diagram was NOT modified"));
    assert!(md.contains("diagram renderer timed out"));
    assert!(md.contains("graph TD;"));
}

#[test]
fn replacement_for_parse_error_matches_failed_block_shape() {
    // #37: a deterministic parse rejection degrades to the same legible
    // failure block as a transient failure — the regen nudge is a
    // loop-side concern, delivery treats both identically.
    let outcome = MermaidResult::ParseError("Parse error on line 2: X".into());
    let (md, entry) = replacement_for(&outcome, 0, "graph TD;", &style());
    assert!(
        entry.is_none(),
        "parse-error outcome must not carry a media entry"
    );
    assert!(md.contains("Mermaid diagram could not be rendered"));
    assert!(md.contains("Parse error on line 2: X"));
    assert!(md.contains("graph TD;"));
}

// ---------------------------------------------------------------------------
// classify_render_failure (#37)
// ---------------------------------------------------------------------------

#[test]
fn classify_render_failure_4xx_is_parse_error() {
    match classify_render_failure(400, "Parse error on line 3: syntax error") {
        MermaidResult::ParseError(note) => assert!(note.contains("Parse error on line 3")),
        other => panic!("expected ParseError, got {other:?}"),
    }
}

#[test]
fn classify_render_failure_transient_statuses_stay_failed() {
    // 408/429 are transient (timeout/rate limit) even though they are 4xx;
    // 5xx and anything odd is infra, not a model mistake.
    for status in [408u16, 429, 500, 502] {
        match classify_render_failure(status, "body") {
            MermaidResult::Failed(note) => assert!(note.contains("body")),
            other => panic!("status {status}: expected Failed, got {other:?}"),
        }
    }
}

#[test]
fn classify_render_failure_empty_body_names_status() {
    match classify_render_failure(400, "   ") {
        MermaidResult::ParseError(note) => assert!(note.contains("HTTP 400")),
        other => panic!("expected ParseError, got {other:?}"),
    }
}

// #658: a 414 is the front end refusing an over-long request line, not a
// verdict on the diagram. It must NOT be a ParseError — that class is cached
// and drives the regen nudge, which asks for a syntax fix that cannot help.
#[test]
fn classify_render_failure_414_is_not_a_parse_error() {
    let nginx = "<html><head><title>414 Request-URI Too Large</title></head>\
                 <body><center><h1>414 Request-URI Too Large</h1></center></body></html>";
    match classify_render_failure(414, nginx) {
        // The nginx page is discarded: the note is our own diagnosis.
        MermaidResult::Failed(note) => {
            assert!(note.contains("too large"), "note was: {note}");
            assert!(
                !note.contains("414"),
                "nginx status leaked into the note: {note}"
            );
            assert!(
                !note.contains("nginx"),
                "nginx body leaked into the note: {note}"
            );
        }
        other => panic!("expected Failed, got {other:?}"),
    }
}

// ---------------------------------------------------------------------------
// render cache (#37)
// ---------------------------------------------------------------------------

#[test]
fn render_cache_hit_returns_cached_outcome() {
    let source = "graph TD\n    CacheHitProbe --> A";
    let outcome = MermaidResult::ParseError("Parse error on line 2".into());
    cache_put(&style(), source, &outcome);
    assert_eq!(cache_get(&style(), source), Some(outcome));
}

#[test]
fn render_cache_miss_on_unknown_source() {
    assert_eq!(
        cache_get(&style(), "graph TD\n    NeverCachedProbe --> Z"),
        None
    );
}

#[test]
fn render_cache_never_stores_transient_failures() {
    let source = "graph TD\n    TransientProbe --> B";
    cache_put(
        &style(),
        source,
        &MermaidResult::Failed("diagram renderer timed out".into()),
    );
    assert_eq!(cache_get(&style(), source), None);
}

// #100: the raw-markdown fence finder keeps the fence body's trailing
// newline; the parser's Block::Code.text drops it. Both must share one
// cache key, or a fence moving between delivery surfaces re-pays the render.
#[test]
fn render_cache_key_ignores_trailing_newline() {
    let base = "graph TD\n    NewlineKeyProbe --> C";
    let with_newline = format!("{base}\n");
    let outcome = MermaidResult::ParseError("Parse error on line 1".into());
    cache_put(&style(), with_newline.as_str(), &outcome);
    assert_eq!(cache_get(&style(), base), Some(outcome));
}

// ---------------------------------------------------------------------------
// markdown_failure_block
// ---------------------------------------------------------------------------

#[test]
fn markdown_failure_block_contains_warning_error_and_source() {
    let md = markdown_failure_block("Parse error on line 2", "graph TD; A-->B");
    assert!(md.contains("> ⚠️ **Mermaid diagram could not be rendered**"));
    assert!(md.contains("Parse error on line 2"));
    assert!(md.contains("graph TD; A-->B"));
    assert!(md.contains("Source:"));
    assert!(
        !md.contains("mermaid.ink/svg/"),
        "the plain block carries no escape hatch. Got:\n{md}"
    );
}

#[test]
fn markdown_failure_block_with_link_appends_a_tappable_svg_hatch() {
    // #189 Leg 4: the transient-failure variant offers the vector render as a
    // markdown link, which `inline.rs` parses and `render_html.rs` emits as a
    // real <a href> anchor — tappable rather than raw text.
    let md = markdown_failure_block_with_link(
        "diagram renderer dropped the image",
        "flowchart TD",
        &style(),
    );
    // #1741: `markdown_failure_block_with_link` is the TRANSIENT variant, so
    // it carries the transport headline, not the parse-rejection one.
    assert!(md.contains("> ⚠️ **Renderer failure, not a syntax error"));
    // real <a href> anchor — tappable rather than raw text.
    let md = markdown_failure_block_with_link(
        "diagram renderer dropped the image",
        "flowchart TD",
        &style(),
    );
    assert!(md.contains("your diagram was NOT modified"));
    assert!(md.contains("diagram renderer dropped the image"));
    assert!(md.contains("flowchart TD"));
    assert!(
        md.contains("[Open SVG vector](https://mermaid.ink/svg/"),
        "the hatch must be a markdown link to the vector endpoint, and it must \\
         wear the same label as the capped-image hatch. Got:\n{md}"
    );
}

#[test]
fn replacement_for_failed_offers_the_hatch_but_parse_error_does_not() {
    // #189: the split is load-bearing. A Failed outcome lost its body AFTER
    // the `2xx + image/*` check, so the render likely exists server-side and
    // the link is worth offering. A ParseError is a deterministic rejection —
    // the renderer produced no diagram, so a link would be dead.
    let (failed_md, _) = replacement_for(
        &MermaidResult::Failed("diagram renderer dropped the image".into()),
        0,
        "flowchart TD",
        &style(),
    );
    assert!(
        failed_md.contains("[Open SVG vector](https://mermaid.ink/svg/"),
        "a transient failure must carry the hatch. Got:\n{failed_md}"
    );

    let (parse_md, _) = replacement_for(
        &MermaidResult::ParseError("Parse error on line 2".into()),
        0,
        "flowchart TD",
        &style(),
    );
    assert!(
        !parse_md.contains("mermaid.ink/svg/"),
        "a parse rejection must NOT carry the hatch. Got:\n{parse_md}"
    );
}

#[test]
fn prevalidate_budgets_split_connect_from_total() {
    // #189 Leg 3: the old single 10s budget covered connect + headers + the
    // full body, so a slow ~55-140KB stream could exhaust it and land on the
    // dropped-body branch indistinguishable from an unreachable host. The
    // connect budget must now be strictly smaller than the total, or the
    // split has no effect.
    //
    // Evaluated at compile time: these are consts, so a runtime assert both
    // trips `assertions_on_constants` and defers to run-time a contradiction
    // the compiler can already see (same idiom as question_common_test.rs).
    const {
        assert!(PREVALIDATE_CONNECT_TIMEOUT_SECS < PREVALIDATE_TIMEOUT_SECS);
        // The total must cover a slow body download, not just a handshake.
        assert!(PREVALIDATE_TIMEOUT_SECS >= 30);
    }
}

// ---------------------------------------------------------------------------
// build_body_markdown_media_target (JSON shape, matches validated prototype 1073)
// ---------------------------------------------------------------------------

#[test]
fn build_body_markdown_media_target_matches_prototype_shape() {
    let media = vec![MediaEntry {
        kind: MediaKind::Photo,
        id: "diag0".into(),
        url: Some("https://mermaid.ink/img/abc".into()),
        bytes: None,
        name: None,
    }];
    let body = build_body_markdown_media_target(-100, None, None, "text", &media, None);
    assert_eq!(body["chat_id"], -100);
    assert_eq!(body["rich_message"]["markdown"], "text");
    let arr = body["rich_message"]["media"]
        .as_array()
        .expect("media array");
    assert_eq!(arr.len(), 1);
    assert_eq!(arr[0]["id"], "diag0");
    assert_eq!(arr[0]["media"]["type"], "photo");
    assert_eq!(arr[0]["media"]["media"], "https://mermaid.ink/img/abc");
    assert!(body.get("message_thread_id").is_none());
}

#[test]
fn build_body_markdown_media_target_includes_thread_id_when_present() {
    use teloxide::types::{MessageId, ThreadId};
    let body = build_body_markdown_media_target(
        -100,
        Some(ThreadId(MessageId(249))),
        None,
        "m",
        &[],
        None,
    );
    assert_eq!(body["message_thread_id"], 249);
}

#[test]
fn build_body_markdown_media_target_bytes_entry_uses_attach_reference() {
    let media = vec![MediaEntry {
        kind: MediaKind::Photo,
        id: "diag1".into(),
        url: None,
        bytes: Some(vec![0x89, b'P']),
        name: None,
    }];
    let body = build_body_markdown_media_target(-100, None, None, "text", &media, None);
    let arr = body["rich_message"]["media"]
        .as_array()
        .expect("media array");
    assert_eq!(arr[0]["id"], "diag1");
    assert_eq!(arr[0]["media"]["type"], "photo");
    assert_eq!(arr[0]["media"]["media"], "attach://diag1");
}

/// #334 (H3): every body builder routes through the media-aware entry, so an
/// orphan reference can never reach Telegram inside a BUILT request body — not
/// merely inside the normalizer. The ref naming a live media entry survives; the
/// one with no entry is neutralised before the body is assembled.
#[test]
fn build_body_markdown_media_target_neutralises_orphan_refs() {
    let media = vec![MediaEntry {
        kind: MediaKind::Photo,
        id: "diag1".into(),
        url: None,
        bytes: Some(vec![0x89, b'P']),
        name: None,
    }];
    let raw = "kept ![d](tg://photo?id=diag1) dropped ![x](tg://photo?id=absent)";
    let body = build_body_markdown_media_target(-100, None, None, raw, &media, None);
    let md = body["rich_message"]["markdown"]
        .as_str()
        .expect("rich markdown");

    assert!(
        md.contains("tg://photo?id=diag1"),
        "a ref naming a live media entry must survive into the body: {md}"
    );
    assert!(
        !md.contains("tg://photo?id=absent"),
        "an orphan ref must not reach the wire: {md}"
    );
    assert!(
        md.contains("tg:photo?id=absent"),
        "the orphan ref must be neutralised in place: {md}"
    );
}

/// #800: a non-photo `tg://` reference rides LINK syntax, never markdown IMAGE
/// syntax. Telegram resolves `![alt](tg://…)` as a PHOTO embed: aimed at an entry
/// of any other kind it answers `RICH_MESSAGE_PHOTO_INVALID` and rejects the WHOLE
/// rich send, so the reply loses its text and every attachment in it. Measured live
/// with the identical media array — the `!` was the only variable between the 400
/// and the 200.
///
/// The shield is the last line before the wire, so it repairs the shape too: a
/// reference naming a LIVE entry that image syntax cannot render loses its `!` (the
/// link form Telegram accepts), and only a reference naming NOTHING is escaped.
/// #1921's own half survives — a reference is still judged against THIS request's
/// media array, never by scheme alone.
///
/// ADR-0001 §4.1/§4.2: the form follows the ENTRY's kind, and the two non-photo
/// kinds differ. A **video** entry renders in image syntax (§4.1: `PageBlockVideo`,
/// `video/mp4`, 46 848 B), so the video family's `![clip](tg://video?id=v0)` must
/// reach the wire intact — flattening it to a link is what cost message 96248 its
/// clip on 2026-11-14. A **document** entry has no image render at all (§4.2: the
/// embed drew nothing in the client, while the link was visible and opened), so an
/// image reference at a document entry is repaired by dropping the `!`.
#[test]
fn the_form_follows_the_entrys_kind() {
    let media = vec![MediaEntry {
        kind: MediaKind::Video,
        id: "v0".into(),
        url: None,
        bytes: Some(b"\x00\x00\x00\x18ftypmp42".to_vec()),
        name: None,
    }];

    // The shipped form: a LINK. It must reach the wire exactly as written.
    let body = build_body_markdown_media_target(
        -100,
        None,
        None,
        "kept [clip](tg://video?id=v0)",
        &media,
        None,
    );
    let md = body["rich_message"]["markdown"]
        .as_str()
        .expect("rich markdown");
    assert_eq!(
        md, "kept [clip](tg://video?id=v0)",
        "the link form is the one Telegram accepts and must pass through untouched"
    );

    // Image syntax aimed at that same live VIDEO entry is KEPT: it is the form §4.1
    // measured delivering a playable block. Demoting it here is what silently cost
    // the clip in message 96248 — the photo bound, the video did not.
    let body = build_body_markdown_media_target(
        -100,
        None,
        None,
        "kept ![clip](tg://video?id=v0)",
        &media,
        None,
    );
    let md = body["rich_message"]["markdown"]
        .as_str()
        .expect("rich markdown");
    assert_eq!(
        md, "kept ![clip](tg://video?id=v0)",
        "a live video entry keeps image syntax — §4.1 measured the block it renders"
    );

    // A DOCUMENT entry: §4.3's A/B (2026-11-15) measured the embed BINDING the
    // entry (`PageBlockDocument`, `documents:[1]`) while the link form returned
    // `documents:[]` — the entry silently discarded. So the embed is the form
    // that renders, and the shield keeps it.
    let doc_media = vec![MediaEntry {
        kind: MediaKind::Document,
        id: "doc0".into(),
        url: None,
        bytes: Some(b"%PDF-1.4".to_vec()),
        name: Some("d.pdf".into()),
    }];
    let body = build_body_markdown_media_target(
        -100,
        None,
        None,
        "![d.pdf](tg://document?id=doc0)",
        &doc_media,
        None,
    );
    let md = body["rich_message"]["markdown"]
        .as_str()
        .expect("rich markdown");
    assert_eq!(
        md, "![d.pdf](tg://document?id=doc0)",
        "a document embed is the form that binds (§4.3 A/B) — kept as written"
    );

    // CONTROL: the same syntax with a PHOTO entry keeps its inline render, so the
    // demotion is not a blanket flattening of every image reference.
    let photo_media = vec![MediaEntry {
        kind: MediaKind::Photo,
        id: "p0".into(),
        url: None,
        bytes: Some(vec![0x89, b'P']),
        name: None,
    }];
    let body = build_body_markdown_media_target(
        -100,
        None,
        None,
        "![p](tg://photo?id=p0)",
        &photo_media,
        None,
    );
    let md = body["rich_message"]["markdown"]
        .as_str()
        .expect("rich markdown");
    assert_eq!(
        md, "![p](tg://photo?id=p0)",
        "a photo entry keeps image syntax — the fix must not flatten photos"
    );

    // #1921 orphan half: a reference naming NOTHING is neutralised, never left live
    // for Telegram to reject the whole message over.
    let body = build_body_markdown_media_target(
        -100,
        None,
        None,
        "dropped [x](tg://video?id=absent)",
        &media,
        None,
    );
    let md = body["rich_message"]["markdown"]
        .as_str()
        .expect("rich markdown");
    assert!(
        !md.contains("tg://video?id=absent"),
        "an orphan reference must not reach the wire: {md}"
    );
    assert!(
        md.contains("tg:video?id=absent"),
        "the orphan reference must be neutralised in place: {md}"
    );
}

// ---------------------------------------------------------------------------
// build_body_markdown_media_edit (#98 — same media convention on the edit path)
// ---------------------------------------------------------------------------

#[test]
fn build_body_markdown_media_edit_carries_message_id_and_media() {
    let media = vec![MediaEntry {
        kind: MediaKind::Photo,
        id: "diag0".into(),
        url: Some("https://mermaid.ink/img/abc".into()),
        bytes: None,
        name: None,
    }];
    let body = build_body_markdown_media_edit(-100, 40827, "text", &media);
    assert_eq!(body["chat_id"], -100);
    assert_eq!(body["message_id"], 40827);
    assert_eq!(body["rich_message"]["markdown"], "text");
    let arr = body["rich_message"]["media"]
        .as_array()
        .expect("media array");
    assert_eq!(arr[0]["id"], "diag0");
    assert_eq!(arr[0]["media"]["type"], "photo");
    assert_eq!(arr[0]["media"]["media"], "https://mermaid.ink/img/abc");
    // No keyboard passed — the key must be absent, not null.
    assert!(body.get("reply_markup").is_none());
}

#[test]
fn build_body_markdown_media_edit_bytes_entry_uses_attach_reference() {
    let media = vec![MediaEntry {
        kind: MediaKind::Photo,
        id: "diag1".into(),
        url: None,
        bytes: Some(vec![0x89, b'P']),
        name: None,
    }];
    let body = build_body_markdown_media_edit(-100, 5, "text", &media);
    let arr = body["rich_message"]["media"]
        .as_array()
        .expect("media array");
    assert_eq!(arr[0]["media"]["media"], "attach://diag1");
}

// ---------------------------------------------------------------------------
// multipart_scalar_fields (#102 — edit multipart must carry message_id;
// send bodies carry none, so sends stay byte-identical)
// ---------------------------------------------------------------------------

#[test]
fn multipart_scalar_fields_carries_message_id_for_edits_only() {
    let edit_body = serde_json::json!({
        "chat_id": -100,
        "message_id": 40827,
        "rich_message": { "markdown": "text", "media": [] },
    });
    let edit_parts = multipart_scalar_fields(&edit_body);
    assert!(edit_parts.contains(&("message_id".to_string(), "40827".to_string())));
    assert!(edit_parts.contains(&("chat_id".to_string(), "-100".to_string())));
    assert!(edit_parts.iter().any(|(name, _)| name == "rich_message"));

    let send_body = serde_json::json!({
        "chat_id": -100,
        "rich_message": { "markdown": "text", "media": [] },
    });
    let send_parts = multipart_scalar_fields(&send_body);
    assert!(!send_parts.iter().any(|(name, _)| name == "message_id"));

    // #134 family: a keyboard riding the body becomes a form part — a
    // multipart edit that omits reply_markup would clear the card's
    // Approve/Discard buttons.
    let kb =
        serde_json::json!({ "inline_keyboard": [[{"text": "Approve", "callback_data": "y"}]] });
    let mut kb_body = edit_body.clone();
    kb_body["reply_markup"] = kb.clone();
    let kb_parts = multipart_scalar_fields(&kb_body);
    assert!(kb_parts.contains(&("reply_markup".to_string(), kb.to_string())));
}

// ---------------------------------------------------------------------------
// resolve_markdown_media_reporting (no mermaid fence — no network)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn resolve_markdown_media_reporting_passes_through_without_fences() {
    let text = "# Title\n\nSome **bold** text and a table:\n\n| a | b |\n|---|---|\n| 1 | 2 |";
    let (resolved, media, failures) = resolve_markdown_media_reporting(text).await;
    assert_eq!(resolved, text, "no-fence text must be byte-identical");
    assert!(media.is_empty());
    assert!(
        failures.is_empty(),
        "no fence means nothing degraded, so the report is empty"
    );
}

// ---------------------------------------------------------------------------
// untagged fences (bare ```) classified by content
// ---------------------------------------------------------------------------

#[test]
fn has_mermaid_fence_detects_untagged_mermaid_bodies() {
    assert!(has_mermaid_fence("```\ngraph TD\nA-->B\n```"));
    assert!(has_mermaid_fence("```\nflowchart LR\nA-->B\n```"));
    assert!(has_mermaid_fence("```\nsequenceDiagram\nA->>B: hi\n```"));
    // Blank and %%-comment lines are skipped before classification.
    assert!(has_mermaid_fence("```\n\n%%{init: {}}%%\ngitGraph\n```"));
}

#[test]
fn has_mermaid_fence_rejects_untagged_non_mermaid_bodies() {
    // Plain code.
    assert!(!has_mermaid_fence("```\nSELECT * FROM t;\n```"));
    // DOT notation: digraph, or graph without a mermaid direction word.
    assert!(!has_mermaid_fence("```\ndigraph G { a -> b }\n```"));
    assert!(!has_mermaid_fence("```\ngraph G {\n  a -- b\n}\n```"));
    assert!(!has_mermaid_fence("```\ngraph\n```"));
}

#[test]
fn find_mermaid_fences_locates_untagged_fences_with_ranges() {
    let text = "before\n```\ngraph TD\nA-->B\n```\nafter";
    let fences = find_mermaid_fences(text);
    assert_eq!(fences.len(), 1);
    let f = &fences[0];
    // start points at the opening fence line, end just past the closing one.
    assert_eq!(&text[f.start..f.end], "```\ngraph TD\nA-->B\n```\n");
    assert_eq!(f.source, "graph TD\nA-->B\n");
}

#[test]
fn find_mermaid_fences_mixes_tagged_and_untagged_in_order() {
    let text = "```mermaid\nA\n```\nmid\n```\nflowchart TD\nB\n```";
    let fences = find_mermaid_fences(text);
    assert_eq!(fences.len(), 2);
    assert_eq!(fences[0].source, "A\n");
    assert_eq!(fences[1].source, "flowchart TD\nB\n");
    assert!(fences[0].start < fences[1].start);
}

#[test]
fn find_mermaid_fences_ignores_untagged_non_mermaid_and_unclosed() {
    assert!(find_mermaid_fences("```\nprint('hi')\n```").is_empty());
    // Unclosed untagged fence: nothing captured, same as tagged.
    assert!(find_mermaid_fences("```\ngraph TD\n").is_empty());
}

#[test]
fn looks_like_mermaid_source_matches_known_openers() {
    assert!(looks_like_mermaid_source("graph BT\na-->b"));
    assert!(looks_like_mermaid_source("flowchart LR\na-->b"));
    assert!(looks_like_mermaid_source("stateDiagram-v2\n[*] --> s1"));
    assert!(looks_like_mermaid_source(
        "erDiagram\nUSER ||--o{ POST : has"
    ));
    assert!(looks_like_mermaid_source(
        "%% comment\nclassDiagram\nclass A"
    ));
    assert!(!looks_like_mermaid_source("let x = 1;"));
    assert!(!looks_like_mermaid_source(""));
}

/// A fence carrying an explicit non-mermaid info string is never
/// content-classified (#1208 review).
///
/// Content classification is for BARE fences: the doc contract says "untagged
/// fences, whose info string is empty", and `resolve_block` enforces exactly
/// that with `lang.is_none()`. The two line scanners tested the info string of
/// the CLOSING fence instead, which is bare on essentially every block, so any
/// tagged fence with diagram-shaped content classified as a diagram and the
/// three render paths disagreed with each other.
#[test]
fn test_tagged_non_mermaid_fence_is_never_content_classified() {
    use crate::channels::telegram::rich::mermaid::{find_mermaid_fences, has_mermaid_fence};

    for text in [
        "```dot\ngraph TD\n  A --> B\n```",
        "```text\nsequenceDiagram\n  A->>B: hi\n```",
        "```rust\n// pie\nlet x = 1;\n```",
    ] {
        assert!(
            !has_mermaid_fence(text),
            "explicit info string must suppress content classification: {text:?}"
        );
        assert!(
            find_mermaid_fences(text).is_empty(),
            "and the extractor must agree with the gate: {text:?}"
        );
    }
}

/// The bare-fence case the feature exists for still works, and both scanners
/// agree on it.
#[test]
fn test_bare_fence_with_diagram_body_is_still_classified() {
    use crate::channels::telegram::rich::mermaid::{find_mermaid_fences, has_mermaid_fence};

    let text = "```\ngraph TD\n  A --> B\n```";
    assert!(has_mermaid_fence(text));
    assert_eq!(find_mermaid_fences(text).len(), 1);

    // And an explicit mermaid tag is unaffected by any of this.
    let tagged = "```mermaid\ngraph TD\n  A --> B\n```";
    assert!(has_mermaid_fence(tagged));
    assert_eq!(find_mermaid_fences(tagged).len(), 1);
}

// ---------------------------------------------------------------------------
// natural-size PNG embed URLs (#1238): the request carries no width/scale
// overrides, so mermaid.ink returns the diagram at its intrinsic size — the
// dimension ladder keeps that size inside Telegram's photo box.

#[test]
fn ink_url_requests_natural_size_png() {
    let url = ink_url(&style(), "graph TD\n    A --> B");
    assert!(url.starts_with("https://mermaid.ink/img/"));
    assert!(
        url.ends_with("?type=png&bgColor=282d37"),
        "expected the opaque crab-dark surface and no size override: {url}"
    );
    assert!(!url.contains("scale=") && !url.contains("width="));
}

#[test]
fn ink_url_payload_is_base64url_without_padding() {
    // The payload segment must be exactly what base64url() produces:
    // URL-safe alphabet, no '=' padding (mermaid.ink 404s on standard b64).
    let url = ink_url(&style(), "pie\n    \"a\": 1");
    let payload = url
        .trim_start_matches("https://mermaid.ink/img/")
        .split('?')
        .next()
        .expect("payload before query string");
    assert!(!payload.contains('='), "padding leaked: {payload}");
    assert!(!payload.contains('+') && !payload.contains('/'));
}

// ---------------------------------------------------------------------------
// ink_url_svg (#134 family, owner directive 2026-09-10 03:56Z): the plain-
// HTML fallback hands the reader a vector link instead of discarding a
// successful render. Build-only URL — the browser does the fetch.
// ---------------------------------------------------------------------------

#[test]
fn ink_url_svg_points_at_the_dedicated_vector_endpoint() {
    let url = ink_url_svg(&style(), "graph TD\n    A --> B");
    assert!(
        url.starts_with("https://mermaid.ink/svg/"),
        "expected the /svg/ endpoint: {url}"
    );
    assert!(
        !url.contains("?type=svg"),
        "svg endpoint needs no param: {url}"
    );
}

#[test]
fn ink_url_svg_payload_matches_ink_url_payload() {
    // Same diagram → same base64url payload on both endpoints; only the
    // base differs.
    let src = "pie\n    \"a\": 1";
    let png_payload = ink_url(&style(), src)
        .trim_start_matches("https://mermaid.ink/img/")
        .split('?')
        .next()
        .unwrap()
        .to_string();
    let svg_url = ink_url_svg(&style(), src);
    let svg_payload = svg_url
        .trim_start_matches("https://mermaid.ink/svg/")
        .split('?')
        .next()
        .unwrap();
    assert_eq!(png_payload, svg_payload);
}

#[test]
fn photo_fits_matches_the_measured_photo_box() {
    use crate::channels::telegram::rich::mermaid::photo_fits;
    // Measured live (#1238): natural 1611×3727 accepted, prod-params
    // 3200×7404 refused; the box edge is 9600 combined px.
    assert!(photo_fits(1611, 3727));
    assert!(photo_fits(1200, 2776));
    assert!(photo_fits(800, 1851));
    assert!(!photo_fits(3200, 7404));
    assert!(photo_fits(4800, 4800)); // exactly 9600: fits
    assert!(!photo_fits(4800, 4801)); // 9601: busts
}

// ---------------------------------------------------------------------------
// is_no_media_found: the NO_MEDIA_FOUND classifier that gates the single
// rich-send retry (#tg-mermaid-delivery-hardening). Mirrors the api.rs error
// shape — "Telegram rich API error ({status}): {desc}".
// ---------------------------------------------------------------------------

#[test]
fn no_media_found_detects_renderer_fetch_failure() {
    use crate::channels::telegram::delivery::is_no_media_found;
    let e = anyhow::anyhow!(
        "Telegram rich API error (400): RICH_MESSAGE_PHOTO_NO_MEDIA_FOUND: media fetch failed"
    );
    assert!(is_no_media_found(&e));
}

#[test]
fn no_media_found_rejects_structural_and_unrelated_errors() {
    use crate::channels::telegram::delivery::is_no_media_found;
    let structural =
        anyhow::anyhow!("Telegram rich API error (400): RICH_MESSAGE_CONTENT_REQUIRED");
    assert!(!is_no_media_found(&structural));
    let unrelated = anyhow::anyhow!("network unreachable");
    assert!(!is_no_media_found(&unrelated));
}

#[test]
fn no_media_found_sees_through_anyhow_context_wraps() {
    use crate::channels::telegram::delivery::is_no_media_found;
    let inner = anyhow::anyhow!("Telegram rich API error (400): RICH_MESSAGE_PHOTO_NO_MEDIA_FOUND");
    let wrapped = inner.context("while delivering final response");
    assert!(is_no_media_found(&wrapped));
}

// ---------------------------------------------------------------------------
// png_dims (bytes-delivery oversize guard)
// ---------------------------------------------------------------------------

#[test]
fn png_dims_parses_ihdr() {
    use crate::channels::telegram::rich::mermaid::png_dims;

    let mut png = vec![0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a];
    png.extend_from_slice(&[0, 0, 0, 13]); // IHDR chunk length
    png.extend_from_slice(b"IHDR");
    png.extend_from_slice(&1611u32.to_be_bytes());
    png.extend_from_slice(&3727u32.to_be_bytes());
    assert_eq!(png_dims(&png), Some((1611, 3727)));
}

#[test]
fn png_dims_rejects_non_png_and_short_buffers() {
    use crate::channels::telegram::rich::mermaid::png_dims;

    assert_eq!(png_dims(b"not a png at all...."), None);
    assert_eq!(png_dims(&[0x89, b'P']), None);
    let mut hdr = vec![0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a];
    hdr.extend_from_slice(&[0, 0, 0, 13]);
    hdr.extend_from_slice(b"IDAT"); // wrong chunk type
    hdr.extend_from_slice(&[0u8; 16]);
    assert_eq!(png_dims(&hdr), None);
}

// ---------------------------------------------------------------------------
// #134 - prose media neutralisation
//
// Live Bot API probes, 2026-09-11: a LIVE `<img>` in a rich markdown body is a
// whole-message 400 (RICH_MESSAGE_PHOTO_INVALID); `<video>`/`<audio>` fail the
// same way with their own codes, and an escaped opener is inert. One unbalanced
// backtick in prose is enough to expose a tag that was "hidden" inside a code
// span, so an UNBALANCED span is not a fix — but a balanced one is, and there
// the escape only corrupts the text (#809).
// ---------------------------------------------------------------------------

#[test]
fn prose_media_tags_are_escaped_and_other_html_survives() {
    assert_eq!(
        neutralize_prose_media_html("no `<img>` here"),
        "no `<img>` here"
    );
    assert_eq!(
        neutralize_prose_media_html(r#"<IMG SRC="x">"#),
        r#"&lt;IMG SRC="x">"#
    );
    assert_eq!(neutralize_prose_media_html("</img>"), "&lt;/img>");
    assert_eq!(
        neutralize_prose_media_html(r#"<video src="v">"#),
        r#"&lt;video src="v">"#
    );
    assert_eq!(neutralize_prose_media_html("<audio>"), "&lt;audio>");
    // Not media - prose keeps its own markup and plain text.
    assert_eq!(neutralize_prose_media_html("<b>bold</b>"), "<b>bold</b>");
    assert_eq!(
        neutralize_prose_media_html("<iframe src=x>"),
        "<iframe src=x>"
    );
    assert_eq!(neutralize_prose_media_html("a < b"), "a < b");
    assert_eq!(neutralize_prose_media_html("images"), "images");
    assert_eq!(neutralize_prose_media_html(""), "");
}

/// #809: a tag inside a BALANCED code span or a CLOSED fence cannot go live on
/// the rich-markdown wire, and `&lt;` never decodes inside code — so escaping it
/// ships the escape as literal text. An unbalanced backtick (or an unterminated
/// fence) leaves the tag LIVE, so the escape must survive there.
#[test]
fn media_tags_inside_balanced_code_keep_their_opener() {
    assert_eq!(
        neutralize_prose_media_html("swaps `<img>` on keypress"),
        "swaps `<img>` on keypress"
    );
    // A balanced span shields its own tag only; a live one after it still escapes.
    assert_eq!(
        neutralize_prose_media_html("`<img>` then <img>"),
        "`<img>` then &lt;img>"
    );
    // A span opened by a double-backtick run closes on the same-length run.
    assert_eq!(
        neutralize_prose_media_html("``<video src=x>`` and `<audio>`"),
        "``<video src=x>`` and `<audio>`"
    );
    // Closed fences, both fence characters.
    assert_eq!(
        neutralize_prose_media_html("```html\n<img src=x>\n```"),
        "```html\n<img src=x>\n```"
    );
    assert_eq!(
        neutralize_prose_media_html("~~~\n<video>\n~~~"),
        "~~~\n<video>\n~~~"
    );
    // UNBALANCED backtick: the tag is live, so the escape stays.
    assert_eq!(neutralize_prose_media_html("a `b <img>"), "a `b &lt;img>");
    // UNTERMINATED fence: treated as live text, so the escape stays.
    assert_eq!(
        neutralize_prose_media_html("```\n<img src=x>"),
        "```\n&lt;img src=x>"
    );
}

#[test]
fn orphan_photo_refs_are_neutralised_but_resolved_ones_survive() {
    let media = vec![MediaEntry {
        kind: MediaKind::Photo,
        id: "diag0".to_string(),
        url: Some("https://example.invalid/d0.png".to_string()),
        bytes: None,
        name: None,
    }];
    assert_eq!(
        neutralize_orphan_photo_refs("![d](tg://photo?id=diag0)", &media),
        "![d](tg://photo?id=diag0)",
        "a ref with a matching media entry must keep resolving"
    );
    assert_eq!(
        neutralize_orphan_photo_refs("![x](tg://photo?id=N)", &media),
        "![x](tg:photo?id=N)",
        "an orphan ref must lose its scheme so it cannot be resolved"
    );
    assert_eq!(
        neutralize_orphan_photo_refs("![x](tg://photo?id=N)", &[]),
        "![x](tg:photo?id=N)"
    );
    assert_eq!(
        neutralize_orphan_photo_refs("nothing here", &media),
        "nothing here"
    );
}

/// #334 (H2) / #1921: the orphan neutralizer covers EVERY scheme in the register,
/// `attach://` included — it was previously only reached by the markdown image shield, so a
/// BARE prose `attach://X` in a rich body still took the whole message down.
///
/// The `tg://document` row has a stronger reason to stay than #801 gave it: #820 emits that
/// reference again (the document family inlines), so the row covers our own output as well as
/// a reference that ARRIVES in the body. The register's job is not to describe what we
/// generate — it is to defuse a reference Telegram would resolve but the media array cannot
/// satisfy, and prose can carry one as an example of the construct (see
/// `ORPHAN_MEDIA_SCHEMES` in `rich/mermaid.rs`). Dropping the row would leave that path able
/// to reject a whole message over a scheme Telegram still resolves, so it stays and this test
/// keeps covering it.
#[test]
fn attach_and_tg_refs_are_neutralised_by_media_presence() {
    let media = vec![MediaEntry {
        kind: MediaKind::Photo,
        id: "diag1".to_string(),
        url: None,
        bytes: Some(vec![1, 2, 3]),
        name: None,
    }];

    // Matching entry -> the reference keeps resolving.
    assert_eq!(
        neutralize_orphan_photo_refs("see attach://diag1 here", &media),
        "see attach://diag1 here",
        "an attach ref naming a live media entry must survive"
    );

    // Orphan -> the `//` its trigger requires is dropped, so it cannot be resolved.
    assert_eq!(
        neutralize_orphan_photo_refs("see attach://absent here", &media),
        "see attach:absent here",
        "an orphan attach ref must lose its scheme"
    );
    assert_eq!(
        neutralize_orphan_photo_refs("see attach://absent here", &[]),
        "see attach:absent here"
    );

    // Every scheme in the register behaves the same way.
    for (orphan, rewritten) in [
        ("tg://photo?id=N", "tg:photo?id=N"),
        ("tg://video?id=N", "tg:video?id=N"),
        ("tg://audio?id=N", "tg:audio?id=N"),
        ("tg://document?id=N", "tg:document?id=N"),
        ("attach://N", "attach:N"),
    ] {
        assert_eq!(
            neutralize_orphan_photo_refs(orphan, &media),
            rewritten,
            "{orphan} must be neutralised"
        );
        assert_eq!(
            neutralize_orphan_photo_refs(orphan, &media).as_str(),
            neutralize_orphan_photo_refs(&neutralize_orphan_photo_refs(orphan, &media), &media),
            "{orphan}: a second pass must be a no-op"
        );
    }
}

/// #334 (H6): BOTH orphan guards run from the shared rich entry, on the markdown
/// path too — not only on the plan card's HTML path. Both are idempotent: each
/// rewrite drops the `//` its trigger needs, and `&lt;` carries no `<`.
#[test]
fn orphan_guards_run_on_the_rich_markdown_path_and_are_idempotent() {
    // A prose `<img>` tag with no media entry: Telegram fails the WHOLE message
    // (RICH_MESSAGE_PHOTO_INVALID), so the shared entry must escape it.
    let prose_tag = r#"Look: <img src="https://example.invalid/x.png"> done"#;
    let once = normalize_rich_markdown_with_media(prose_tag, &[]);
    assert_eq!(
        once, r#"Look: &lt;img src="https://example.invalid/x.png"> done"#,
        "a model-authored prose media tag must be neutralised on the markdown rich path"
    );

    // A bare prose media reference with no matching entry: same class, same guard.
    let prose_ref = "Ref: tg://photo?id=absent and attach://absent";
    let ref_once = normalize_rich_markdown_with_media(prose_ref, &[]);
    assert_eq!(ref_once, "Ref: tg:photo?id=absent and attach:absent");

    // Idempotence: a second application is byte-identical for BOTH guards.
    for input in [prose_tag, prose_ref, "<video src=v> and tg://video?id=X"] {
        let first = normalize_rich_markdown_with_media(input, &[]);
        let second = normalize_rich_markdown_with_media(&first, &[]);
        assert_eq!(
            first, second,
            "a second pass over {input:?} must be a no-op"
        );
    }
}

/// #334 (H4): a rich 400 names the references it is about, so the class can be
/// proven closed rather than merely watched to stop. The extractor is the SAME
/// one the neutralizer uses, so log and rewrite can never disagree.
#[test]
fn rich_body_offenders_name_the_unresolved_refs() {
    let body = serde_json::json!({
        "rich_message": {
            "markdown": "Diag ![d](tg://photo?id=absent) and attach://gone",
            "media": [{"id": "diag1", "media": {"type": "photo"}}]
        }
    });
    let offenders = crate::channels::telegram::rich::api::rich_body_offenders(&body)
        .expect("two orphan refs must be named");
    assert_eq!(offenders, vec!["attach://gone", "tg://photo?id=absent"]);

    // A body whose refs ALL resolve reports nothing — an ordinary failure keeps
    // the metadata-only log shape, so body content never rides a 200.
    let clean = serde_json::json!({
        "rich_message": {
            "markdown": "Diag ![d](tg://photo?id=diag1)",
            "media": [{"id": "diag1", "media": {"type": "photo"}}]
        }
    });
    assert_eq!(
        crate::channels::telegram::rich::api::rich_body_offenders(&clean),
        None
    );

    // No text at all -> nothing to attribute.
    assert_eq!(
        crate::channels::telegram::rich::api::rich_body_offenders(&serde_json::json!({})),
        None
    );
}

/// #334 (H4): the two extractor forms — one over a `MediaEntry` slice, one over a
/// bare id set — are the SAME predicate, so the rewrite guard and the rejection
/// log can never disagree about what an orphan reference is. The live caller
/// (`rich_body_offenders`) holds ids from a request body and uses the `_by` form;
/// the media-slice form is its reference twin.
#[test]
fn unresolved_ref_extractors_agree_across_both_forms() {
    let media = vec![MediaEntry {
        kind: MediaKind::Photo,
        id: "diag1".to_string(),
        url: None,
        bytes: Some(vec![1, 2, 3]),
        name: None,
    }];
    let text = "a ![x](tg://photo?id=absent) b attach://gone c tg://photo?id=diag1";

    let by_media = unresolved_media_refs(text, &media);
    let by_ids = unresolved_media_refs_by(text, |id| id == "diag1");

    // Sorted + deduped, so a log line is stable run to run.
    assert_eq!(by_media, vec!["attach://gone", "tg://photo?id=absent"]);
    assert_eq!(by_media, by_ids, "both extractor forms must agree");

    // A resolving reference is never an offender; with no media at all, every
    // reference is one.
    assert!(unresolved_media_refs("![d](tg://photo?id=diag1)", &media).is_empty());
    assert_eq!(
        unresolved_media_refs("![d](tg://photo?id=diag1)", &[]),
        vec!["tg://photo?id=diag1"]
    );
}

/// #629 — the two HTML renderers differ exactly where the fallback needs them
/// to: the rich dialect does not treat a bare newline as a paragraph break.
///
/// `render_html` (bare) is correct for the CLASSIC `sendMessage` HTML dialect,
/// where a literal `\n` renders as a line break, and it is what the classic
/// path still uses. `render_html_p` wraps each block in its own `<p>` and is
/// what the rich dialect needs — the plan-card prose path already uses it.
#[tokio::test]
async fn only_the_p_renderer_wraps_blocks_for_the_rich_html_dialect() {
    let md = "First paragraph.\n\nSecond paragraph.";

    let classic = markdown_to_html_mermaid(md).await;
    assert!(
        !classic.contains("<p>"),
        "the bare renderer must not emit <p> tags: {classic}"
    );
    assert!(
        classic.contains("First paragraph.\n\nSecond"),
        "the bare renderer joins blocks with a bare newline, which the rich \
         dialect collapses: {classic}"
    );

    let rich = markdown_to_html_mermaid_p(md).await;
    assert!(
        rich.contains("<p>First paragraph.</p>"),
        "the _p renderer must give the first block its own <p>: {rich}"
    );
    assert!(
        rich.contains("<p>Second paragraph.</p>"),
        "the _p renderer must give the second block its own <p>: {rich}"
    );
}
