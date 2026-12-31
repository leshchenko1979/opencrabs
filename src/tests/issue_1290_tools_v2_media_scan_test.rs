//! Regression for #1290: a synthesized partial response carried the persisted
//! `<!-- tools-v2: [...] -->` ledger verbatim into Telegram delivery. The
//! delivery media scans ran on `response.content` BEFORE `strip_llm_artifacts`
//! removed the comment, so every path and markdown link quoted inside tool
//! output was extracted as a reply attachment — seeding `file_failures` with
//! false candidates and re-exposing the raw JSON inside the "File not
//! attached" notice.
//!
//! The fix strips LLM artifacts at the SYNTHESIS point (tool_loop partial) and
//! at the DELIVERY scan boundary (Telegram final/reaction/outbox paths), so
//! the scans only ever see user-visible text. These tests pin that boundary:
//! the raw ledger would fail the scan, the stripped text produces zero
//! failures, the user-authored link survives and is still extracted, and no
//! `tools-v2` text reaches the wire.

use crate::utils::image::{extract_local_files, extract_local_images, extract_local_videos};
use crate::utils::sanitize::strip_llm_artifacts;

/// A tools-v2 ledger shaped like the one in the incident: tool output quoting
/// markdown links, bare paths and even a rustc-style ` --> ` arrow inside the
/// JSON string (which the balanced-JSON stripper must handle).
fn synthesized_partial(real_pdf: &str) -> String {
    format!(
        "Here is the report you asked for: [Q3 report]({real_pdf})\n\n\
         <!-- tools-v2: [{{\"d\":\"Read ~/redevest-ai/AGENTS.md\",\"s\":true,\
         \"o\":\"[AGENTS.md](/root/redevest-ai/AGENTS.md)\\n\
         [CLAUDE.md](CLAUDE.md)\\n\
         [skills](skills/CLAUDE.md)\\n\
         [saw](/tmp/src/foo.rs) --> src/foo.rs:10\\n\
         [missing](/tmp/does-not-exist.pdf)\"}}] -->"
    )
}

#[test]
fn raw_ledger_would_seed_false_file_failures() {
    let dir = tempfile::tempdir().expect("tempdir");
    let pdf = dir.path().join("q3.pdf");
    std::fs::write(&pdf, b"%PDF-1.7\n").expect("write fixture");
    let raw = synthesized_partial(&pdf.display().to_string());

    // Pre-fix behaviour: the scans read the ledger and report its quoted
    // references (the exact defect #1290 filed).
    let file_scan = extract_local_files(&raw, None);
    assert!(
        file_scan.failures.len() >= 2,
        "ledger JSON must be visible to the raw scan (regression proof): {:?}",
        file_scan.failures
    );
}

#[test]
fn stripping_before_the_scans_leaves_zero_failures_and_no_ledger() {
    let dir = tempfile::tempdir().expect("tempdir");
    let pdf = dir.path().join("q3.pdf");
    std::fs::write(&pdf, b"%PDF-1.7\n").expect("write fixture");
    let raw = synthesized_partial(&pdf.display().to_string());

    // The delivery boundary (#1290): strip once, before every media plane.
    let clean = strip_llm_artifacts(&raw);
    let video_scan = extract_local_videos(&clean, None);
    let image_scan = extract_local_images(&video_scan.text, None);
    let file_scan = extract_local_files(&image_scan.text, None);

    assert!(video_scan.failures.is_empty(), "{:?}", video_scan.failures);
    assert!(image_scan.failures.is_empty(), "{:?}", image_scan.failures);
    assert!(file_scan.failures.is_empty(), "{:?}", file_scan.failures);
    assert!(!file_scan.text.contains("tools-v2"), "{}", file_scan.text);
    assert!(!file_scan.text.contains("\"o\":"), "{}", file_scan.text);

    // The real, user-authored link is not a comment and must still resolve.
    assert_eq!(
        file_scan
            .attachments
            .iter()
            .map(|f| f.path.clone())
            .collect::<Vec<_>>(),
        vec![pdf.clone()]
    );
}

#[test]
fn partial_synthesis_strips_the_ledger_but_keeps_the_answer() {
    let dir = tempfile::tempdir().expect("tempdir");
    let pdf = dir.path().join("q3.pdf");
    std::fs::write(&pdf, b"%PDF-1.7\n").expect("write fixture");
    let raw = synthesized_partial(&pdf.display().to_string());

    // What tool_loop now hands to channels as the synthesized partial.
    let partial = strip_llm_artifacts(&raw);
    assert!(partial.contains("Here is the report you asked for"));
    assert!(partial.contains(&format!("[Q3 report]({})", pdf.display())));
    assert!(!partial.contains("tools-v2"));
    assert!(!partial.contains("AGENTS.md"));
    assert!(!partial.contains("CLAUDE.md"));
    assert!(!partial.contains("\"d\":"));

    // No failures means the notice is never appended — the serialized JSON can
    // never be re-published inside the warning.
    let notice = crate::utils::append_file_failure_notice(&partial, &[]);
    assert_eq!(notice, partial);
    assert!(!notice.contains("tools-v2"));
}

// ---------------------------------------------------------------------------
// Source-boundary guards: the behavioural tests above call the helpers
// directly, so they would still pass if a production call site dropped the
// pre-scan strip. These pin the call ORDER in the shipped sources.
// ---------------------------------------------------------------------------

const DELIVERY_SRC: &str = include_str!("../channels/telegram/delivery.rs");
const HANDLER_SRC: &str = include_str!("../channels/telegram/handler.rs");
const SEND_SRC: &str = include_str!("../channels/telegram/send.rs");
const TOOL_LOOP_SRC: &str = include_str!("../brain/agent/service/tool_loop.rs");

#[test]
fn delivery_strips_before_the_media_scans() {
    let strip = DELIVERY_SRC
        .find("response.content = crate::utils::sanitize::strip_llm_artifacts(&response.content);")
        .expect("delivery must strip response.content before scanning");
    let video = DELIVERY_SRC
        .find("extract_local_videos(&response.content")
        .expect("delivery video scan on response.content");
    let file = DELIVERY_SRC
        .find("extract_local_files(&image_scan.text")
        .expect("delivery file scan");
    assert!(strip < video, "strip must run BEFORE extract_local_videos");
    assert!(video < file);
    // Exactly ONE pre-scan strip (no redundant second pass).
    assert_eq!(
        DELIVERY_SRC
            .matches(
                "response.content = crate::utils::sanitize::strip_llm_artifacts(&response.content);"
            )
            .count(),
        1
    );
}

#[test]
fn handler_strips_before_its_media_scans() {
    let strip = HANDLER_SRC
        .find("let response_content = crate::utils::sanitize::strip_llm_artifacts(&response.content);")
        .expect("reaction path must strip before scanning");
    let video = HANDLER_SRC
        .find("extract_local_videos(&response_content")
        .expect("reaction path video scan must read the stripped text");
    assert!(strip < video);
    assert!(
        !HANDLER_SRC.contains("extract_local_videos(&response.content"),
        "reaction path must not scan the raw response.content"
    );
}

#[test]
fn outbox_strips_before_its_media_scans() {
    let strip = SEND_SRC
        .find("let scan_markdown = crate::utils::sanitize::strip_llm_artifacts(markdown);")
        .expect("outbox must strip before scanning");
    let video = SEND_SRC
        .find("extract_local_videos(&scan_markdown")
        .expect("outbox video scan must read the stripped text");
    assert!(strip < video);
}

#[test]
fn synthesized_partial_uses_the_stripped_text() {
    let strip = TOOL_LOOP_SRC
        .find("let partial_text = crate::utils::sanitize::strip_llm_artifacts(&accumulated_text);")
        .expect("synthesized partial must strip the accumulated ledger");
    let block = TOOL_LOOP_SRC
        .find("content: vec![ContentBlock::Text { text: partial_text }]")
        .expect("synthesized partial must ship the stripped text");
    assert!(strip < block);
    let between = &TOOL_LOOP_SRC[strip..block];
    assert!(
        !between.contains("accumulated_text.clone()"),
        "the synthesized ContentBlock must not carry the raw accumulated text"
    );
}

// ---------------------------------------------------------------------------
// Production wire path: a synthesized partial through `send_markdown_outbox`
// ---------------------------------------------------------------------------

/// A response shaped like a successful text send (same shape the other
/// Telegram wire tests pin — only the routing is under test).
const SEND_MESSAGE_OK: &str = r#"{"ok":true,"result":{"message_id":701,"date":1757166400,"chat":{"id":133526395,"type":"private"},"text":"ok"}}"#;

/// Minimal PNG magic bytes, so a fixture picture is genuinely an image to the
/// image family's content sniff.
const PNG_BYTES: &[u8] = b"\x89PNG\r\n\x1a\n\x00\x01\x02\x03\x04\x05\x06\x07";

fn wire_bot(server: &mockito::ServerGuard) -> teloxide::Bot {
    teloxide::Bot::with_client(
        "TESTTOKEN",
        reqwest_teloxide::Client::builder().build().unwrap(),
    )
    .set_api_url(server.url().parse().unwrap())
}

#[tokio::test]
async fn a_synthesized_partial_reaches_the_wire_without_the_ledger() {
    use crate::channels::telegram::send::send_markdown_outbox;
    use teloxide::types::ChatId;

    let _guard = crate::channels::telegram::governor::test_support::registry_guard().await;
    // The rich-arm verdict reads `Config::current()`; pin it the same way
    // `plain_outbox_image_test` does so parallel tests cannot flip the arm.
    let mut pinned: crate::config::Config =
        toml::from_str(include_str!("../../config.toml.example"))
            .expect("embedded config.toml.example must parse");
    pinned.channels.telegram.rich_messages = true;
    crate::config::Config::set_current(pinned);

    let dir = tempfile::tempdir().expect("tempdir");
    let pdf = dir.path().join("q3.pdf");
    std::fs::write(&pdf, b"%PDF-1.7\n").expect("write fixture");
    let ghost_png = dir.path().join("ghost.png");
    std::fs::write(&ghost_png, PNG_BYTES).expect("write fixture");

    // The partial exactly as tool_loop now hands it over: the user's real
    // link plus the persisted ledger, whose JSON quotes an embed and a tool
    // path that must NEVER be extracted, uploaded, or shown on the wire.
    let body = format!(
        "Here is the report you asked for: [Q3 report]({pdf})\n\n\
         <!-- tools-v2: [{{\"d\":\"Read notes.md\",\"s\":true,\"o\":\"see ![ghost]({ghost}) \
         and [AGENTS.md](/root/redevest-ai/AGENTS.md)\"}}] -->",
        pdf = pdf.display(),
        ghost = ghost_png.display(),
    );

    let mut server = mockito::Server::new_async().await;
    // Created FIRST so it wins if the body is dirty: a wire payload carrying
    // the ledger (or anything quoted inside it) hits this mock, whose
    // `expect(0)` fails — the assertion is on the HTTP REQUEST BODY itself,
    // not just on the outbox bookkeeping teloxide hands back.
    let dirty_body = server
        .mock("POST", "/botTESTTOKEN/SendMessage")
        .match_body(mockito::Matcher::Regex(
            "tools-v2|AGENTS\\.md|ghost\\.png".to_string(),
        ))
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(SEND_MESSAGE_OK)
        .expect(0)
        .create_async()
        .await;
    let text_mock = server
        .mock("POST", "/botTESTTOKEN/SendMessage")
        .match_body(mockito::Matcher::Regex("Q3 report".to_string()))
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(SEND_MESSAGE_OK)
        .expect(1)
        .create_async()
        .await;
    let no_photo = server
        .mock("POST", "/botTESTTOKEN/SendPhoto")
        .expect(0)
        .create_async()
        .await;

    let bot = wire_bot(&server);
    let outbox = send_markdown_outbox(&bot, ChatId(133_526_395), None, &body, "tool", "send", None)
        .await
        .expect("the partial must deliver");

    assert_eq!(
        outbox.sent.len(),
        1,
        "one text chunk and no attachment: {:?}",
        outbox.sent
    );
    let wire = &outbox.sent[0].1;
    assert!(!wire.contains("tools-v2"), "no ledger on the wire: {wire}");
    assert!(
        !wire.contains("AGENTS.md"),
        "no quoted tool path on the wire: {wire}"
    );
    assert!(
        !wire.contains("ghost.png"),
        "the ledger's embed is not delivery input: {wire}"
    );
    assert!(
        wire.contains("Q3 report"),
        "the real user-authored label survives: {wire}"
    );
    // #1345: the TARGET is a local path, so it must NOT ride the wire as a
    // link. This test used to pin `wire.contains("q3.pdf")` — the anchor
    // target surviving — which is the very thing the #1345 rule forbids:
    // Telegram has no file system, so `/tmp/…/q3.pdf` is a link the reader can
    // never open. What survives is the label the author wrote; the path was
    // never the user-visible part.
    assert!(
        !wire.contains("q3.pdf"),
        "no local path may be published as a link target: {wire}"
    );
    assert!(
        !wire.contains("File not attached") && !wire.contains("not attached"),
        "no false failure notice may ride the wire: {wire}"
    );

    text_mock.assert_async().await;
    dirty_body.assert_async().await;
    no_photo.assert_async().await;
}
