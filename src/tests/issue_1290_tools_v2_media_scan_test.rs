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
