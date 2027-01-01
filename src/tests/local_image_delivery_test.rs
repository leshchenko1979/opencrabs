//! Delivery-layer tests for image references (#286).
//!
//! The extraction/fetch layer has its own battery (`image_util_test.rs`); this
//! file covers the pieces the CHANNEL delivery sites depend on:
//!
//! - `telegram_media_kind` — the photo/document routing decision, which is a
//!   property of the byte length and not of the file.
//! - `failure_notice` — the text appended to a reply whose image could not be
//!   attached, so a missing picture is never silent.
//! - `strip_image_references` — the strip-only variant: a remote link SURVIVES
//!   in the text (nothing at that call site would fetch it), while a local
//!   marker/path still leaves.

use crate::utils::image::{
    LocalImageFailure, LocalImageFailureReason, LocalImageScan, append_failure_notice,
    extract_local_images, failure_notice, strip_image_references,
};
use std::path::{Path, PathBuf};

/// Minimal byte string that passes the magic-byte sniff for PNG.
const PNG_BYTES: &[u8] = b"\x89PNG\r\n\x1a\n\x00\x01\x02\x03\x04\x05\x06\x07";

const REMOTE_PNG: &str = "https://example.invalid/chart.png";

fn write_fixture(dir: &Path, name: &str, bytes: &[u8]) -> PathBuf {
    let path = dir.join(name);
    std::fs::write(&path, bytes).expect("write fixture");
    path
}

/// The resolved paths of a scan, in order — what the assertions below compare
/// on. Captions ride alongside each path in [`LocalImageScan::attachments`].
fn resolved_paths(scan: &LocalImageScan) -> Vec<PathBuf> {
    scan.attachments.iter().map(|a| a.path.clone()).collect()
}

// ---------------------------------------------------------------------------
// telegram_media_kind — the 10 MB photo ceiling
// ---------------------------------------------------------------------------

#[cfg(feature = "telegram")]
mod telegram_media_kind {
    use crate::channels::telegram::send::{
        TELEGRAM_PHOTO_MAX_BYTES, TelegramMediaKind, telegram_media_kind,
    };

    #[test]
    fn photo_ceiling_is_ten_megabytes() {
        assert_eq!(TELEGRAM_PHOTO_MAX_BYTES, 10 * 1024 * 1024);
    }

    #[test]
    fn a_small_image_is_a_photo() {
        assert_eq!(telegram_media_kind(1024), TelegramMediaKind::Photo);
    }

    #[test]
    fn exactly_the_ceiling_is_still_a_photo() {
        // `sendPhoto` accepts the ceiling itself; only MORE than it is refused.
        assert_eq!(
            telegram_media_kind(TELEGRAM_PHOTO_MAX_BYTES),
            TelegramMediaKind::Photo
        );
    }

    #[test]
    fn one_byte_over_the_ceiling_is_a_document() {
        assert_eq!(
            telegram_media_kind(TELEGRAM_PHOTO_MAX_BYTES + 1),
            TelegramMediaKind::Document
        );
    }

    #[test]
    fn a_large_image_is_a_document() {
        assert_eq!(
            telegram_media_kind(50 * 1024 * 1024),
            TelegramMediaKind::Document
        );
    }

    #[test]
    fn an_empty_file_is_a_photo() {
        // Degenerate but well-defined: the routing is a size test, and a
        // zero-length payload is under the ceiling.
        assert_eq!(telegram_media_kind(0), TelegramMediaKind::Photo);
    }
}

// ---------------------------------------------------------------------------
// failure_notice — the appended "image not attached" text
// ---------------------------------------------------------------------------

#[test]
fn no_failures_produces_no_notice() {
    assert_eq!(failure_notice(&[]), None);
}

#[test]
fn one_failure_names_the_reference_and_the_reason() {
    let failures = vec![LocalImageFailure {
        raw: "chart.png".to_string(),
        resolved: Some(PathBuf::from("/tmp/chart.png")),
        reason: LocalImageFailureReason::NotFound,
    }];
    let notice = failure_notice(&failures).expect("a notice for one failure");
    assert!(
        notice.contains("chart.png"),
        "the notice must quote the reference: {notice}"
    );
    assert!(
        notice.contains("file not found"),
        "the notice must carry the reason: {notice}"
    );
}

#[test]
fn every_failure_gets_its_own_bullet() {
    let failures = vec![
        LocalImageFailure {
            raw: "a.png".to_string(),
            resolved: None,
            reason: LocalImageFailureReason::NotFound,
        },
        LocalImageFailure {
            raw: "b.png".to_string(),
            resolved: None,
            reason: LocalImageFailureReason::Empty,
        },
        LocalImageFailure {
            raw: "c.png".to_string(),
            resolved: None,
            reason: LocalImageFailureReason::UnsupportedFormat,
        },
    ];
    let notice = failure_notice(&failures).expect("a notice");
    assert_eq!(notice.matches("\n- ").count(), 3, "one bullet per failure");
    for raw in ["a.png", "b.png", "c.png"] {
        assert!(notice.contains(raw), "missing {raw} in: {notice}");
    }
}

#[test]
fn a_delivery_failure_is_not_reported_as_a_reference_problem() {
    let failures = vec![LocalImageFailure {
        raw: "chart.png".to_string(),
        resolved: Some(PathBuf::from("/tmp/chart.png")),
        reason: LocalImageFailureReason::DeliveryFailed,
    }];
    let notice = failure_notice(&failures).expect("a notice");
    assert!(
        notice.contains("the channel could not deliver it"),
        "the DeliveryFailed wording must differ from a validation reason: {notice}"
    );
}

#[test]
fn appending_a_notice_keeps_the_body_and_adds_a_blank_line() {
    let body = "Here is the answer.";
    let failures = vec![LocalImageFailure {
        raw: "missing.png".to_string(),
        resolved: None,
        reason: LocalImageFailureReason::NotFound,
    }];
    let combined = append_failure_notice(body, &failures);
    assert!(combined.starts_with("Here is the answer.\n\n"));
    assert!(combined.contains("missing.png"));
}

#[test]
fn appending_without_failures_returns_the_body_untouched() {
    // The pass-through case: a site that always appends must not gain a
    // trailing newline when every image was delivered.
    assert_eq!(append_failure_notice("answer", &[]), "answer");
}

#[test]
fn an_empty_body_becomes_the_notice_alone() {
    // The reason the helper exists: a reply whose ONLY content was a broken
    // image reference must not deliver a blank-line-prefixed notice, and must
    // not be skipped by a downstream emptiness check.
    let failures = vec![LocalImageFailure {
        raw: "missing.png".to_string(),
        resolved: None,
        reason: LocalImageFailureReason::NotFound,
    }];
    let combined = append_failure_notice("   ", &failures);
    assert!(
        combined.starts_with("⚠️"),
        "an empty body must yield the notice itself: {combined}"
    );
    assert!(!combined.starts_with('\n'));
}

// ---------------------------------------------------------------------------
// #502 — the notice a PROMOTED intermediate bubble carries
// ---------------------------------------------------------------------------

/// The exact line a promoted bubble shows when a resolved entry could not be
/// read back (the file vanished between validation and the send). The wording
/// is load-bearing: it is what the owner reads in the chat, and step 8 of the
/// #502 plan pins it verbatim.
#[test]
fn a_promoted_bubble_names_an_unreadable_entry_with_the_real_wording() {
    let failures = vec![LocalImageFailure {
        raw: "/tmp/probe-502.png".to_string(),
        resolved: Some(PathBuf::from("/tmp/probe-502.png")),
        reason: LocalImageFailureReason::Unreadable,
    }];
    let notice = failure_notice(&failures).expect("a notice");

    assert_eq!(
        notice,
        "⚠️ Image not attached — the reply referenced an image that could not be delivered:\n- /tmp/probe-502.png (file could not be read)"
    );
}

/// A promoted bubble whose picture DID land still reports the one that did not:
/// the notice rides the prose the model wrote, rather than replacing it.
#[test]
fn a_partly_delivered_promoted_bubble_keeps_its_prose_and_appends_the_notice() {
    let body = "Here is the chart I promised.";
    let failures = vec![LocalImageFailure {
        raw: "/tmp/gone.png".to_string(),
        resolved: Some(PathBuf::from("/tmp/gone.png")),
        reason: LocalImageFailureReason::Unreadable,
    }];

    let combined = append_failure_notice(body, &failures);
    assert!(combined.starts_with(body));
    assert!(combined.contains("- /tmp/gone.png (file could not be read)"));
}

/// The dedup key is the NOTICE-FREE stripped body (#502): if the notice were
/// part of the recorded text, the same intermediate would stop matching its own
/// final response and the user would read the answer twice.
#[test]
fn the_dedup_record_is_the_notice_free_body() {
    let stripped = "Here is the chart I promised.";
    let failures = vec![LocalImageFailure {
        raw: "/tmp/gone.png".to_string(),
        resolved: None,
        reason: LocalImageFailureReason::NotFound,
    }];

    let delivered_body = append_failure_notice(stripped, &failures);
    assert_ne!(
        delivered_body, stripped,
        "the user-visible body does carry the notice"
    );
    assert_eq!(
        append_failure_notice(stripped, &[]),
        stripped,
        "the value recorded for dedup is the notice-free body"
    );
}

// ---------------------------------------------------------------------------
// strip_image_references — remote link survives, local reference does not
// ---------------------------------------------------------------------------

#[test]
fn strip_only_keeps_a_remote_link_in_the_text() {
    let text = format!("see ![chart]({REMOTE_PNG}) for details");
    let scan = strip_image_references(&text, None);
    assert_eq!(
        scan.text, text,
        "a strip-only site must not delete a link nothing would fetch"
    );
    assert!(scan.attachments.is_empty());
    assert!(
        scan.remote.is_empty(),
        "strip-only mode does not collect remote targets for fetching"
    );
}

#[test]
fn strip_only_still_removes_a_local_marker() {
    let scan = strip_image_references("before <<IMG:/tmp/nowhere.png>> after", None);
    assert_eq!(scan.text, "before  after");
}

#[test]
fn extract_collects_a_remote_link_instead_of_leaving_it() {
    let text = format!("see ![chart]({REMOTE_PNG}) for details");
    let scan = extract_local_images(&text, None);
    assert_eq!(
        scan.text, "see  for details",
        "the delivery path owns the remote reference"
    );
    assert_eq!(scan.remote, vec![REMOTE_PNG.to_string()]);
}

#[test]
fn strip_only_removes_a_validated_local_path() {
    let dir = tempfile::tempdir().expect("tempdir");
    let png = write_fixture(dir.path(), "chart.png", PNG_BYTES);
    let scan = strip_image_references(&format!("x ![chart]({}) y", png.display()), None);
    assert_eq!(scan.text, "x  y");
    assert_eq!(resolved_paths(&scan), vec![png]);
}

#[test]
fn strip_only_reports_a_missing_local_file_as_a_failure() {
    let dir = tempfile::tempdir().expect("tempdir");
    let missing = dir.path().join("gone.png");
    let scan = strip_image_references(
        &format!("x ![chart]({}) y", missing.display()),
        Some(dir.path()),
    );
    assert_eq!(scan.text, "x  y", "dead markdown never reaches the user");
    assert_eq!(scan.failures.len(), 1);
    assert_eq!(scan.failures[0].reason, LocalImageFailureReason::NotFound);
}

#[test]
fn strip_only_still_removes_a_remote_marker() {
    // A `<<IMG:…>>` marker is the directive itself, not a link — even a remote
    // target leaves the text in strip-only mode, or the raw token leaks.
    let scan = strip_image_references(&format!("x <<IMG:{REMOTE_PNG}>> y"), None);
    assert_eq!(scan.text, "x  y");
    assert!(scan.remote.is_empty());
    assert!(scan.attachments.is_empty());
}

#[test]
fn a_remote_link_inside_a_code_span_is_left_alone() {
    let text = format!("`![chart]({REMOTE_PNG})`");
    for scan in [
        strip_image_references(&text, None),
        extract_local_images(&text, None),
    ] {
        assert_eq!(scan.text, text, "code spans are not delivery input");
        assert!(scan.remote.is_empty());
        assert!(scan.attachments.is_empty());
    }
}

// ---------------------------------------------------------------------------
// Post-delivery re-entry latch (#286)
// ---------------------------------------------------------------------------
//
// The correction turn the delivery site queues runs a full tool loop and
// delivers through the SAME path, so a failure in that turn would re-arm the
// re-entry and chain synthetic turns forever. These pin the bound: one
// re-entry per user exchange, re-armed by the user's next message.

#[cfg(feature = "telegram")]
mod reentry_latch {
    use crate::channels::telegram::TelegramState;
    use std::sync::Arc;
    use uuid::Uuid;

    #[test]
    fn the_latch_admits_exactly_one_reentry_per_exchange() {
        let state = Arc::new(TelegramState::new());
        let sid = Uuid::new_v4();

        assert!(
            state.try_spend_image_reentry(sid),
            "the first delivery failure must buy a correction turn"
        );
        for _ in 0..3 {
            assert!(
                !state.try_spend_image_reentry(sid),
                "a second failure inside the same exchange must not re-arm the \
                 re-entry — the correction turn would chain forever"
            );
        }
    }

    #[test]
    fn clearing_the_latch_re_arms_it_for_the_next_exchange() {
        let state = Arc::new(TelegramState::new());
        let sid = Uuid::new_v4();

        assert!(state.try_spend_image_reentry(sid));
        assert!(!state.try_spend_image_reentry(sid));

        // The user's next message ends the exchange: a genuine failure in the
        // turn it triggers deserves its own correction turn.
        state.clear_image_reentry(sid);
        assert!(
            state.try_spend_image_reentry(sid),
            "a later exchange must heal too, not be starved by an earlier failure"
        );
    }

    #[test]
    fn the_latch_is_per_session() {
        let state = Arc::new(TelegramState::new());
        let spent = Uuid::new_v4();
        let fresh = Uuid::new_v4();

        assert!(state.try_spend_image_reentry(spent));
        assert!(
            state.try_spend_image_reentry(fresh),
            "one session's spent re-entry must not silence another's"
        );
    }
}

// ---------------------------------------------------------------------------
// Local-file links (#1916) — the non-media sibling of the image family
// ---------------------------------------------------------------------------
//
// A `[label](path)` link is what the model writes when it means "the file is
// here". The reader is a channel user with NO filesystem access, so the link is
// not the deliverable — the FILE is. Before #1916 the link rendered as an inert
// entity whose URL was the raw path: Telegram had no scheme to resolve, so the
// file never arrived and the link was dead.
//
// These pin the scanner the delivery sites call. The marker policy is the one
// place the file family deliberately differs from the image family: a resolved
// file leaves the text, but the link that named it is replaced by a visible
// `📎 <label>` marker (#1918) rather than deleted, so the reader keeps the
// file's name and the position it was referenced at. A REJECTED candidate stays
// byte-identical and is reported, because a link carries its own label and a
// silent strip would delete the reader's only clue about what was referenced.

mod local_file_links {
    use crate::utils::image::{
        ImageTarget, LocalFileScan, LocalImageFailure, LocalImageFailureReason,
        TELEGRAM_DOCUMENT_MAX_BYTES, append_file_failure_notice, classify_image_target,
        extract_local_files, extract_local_images, file_failure_notice, is_local_path_target,
        neutralize_local_path_links, validate_local_file,
    };
    use std::path::{Path, PathBuf};

    const PDF_BYTES: &[u8] = b"%PDF-1.7\n1 0 obj\n<<>>\nendobj\n";

    fn write_file(dir: &Path, name: &str, bytes: &[u8]) -> PathBuf {
        let path = dir.join(name);
        std::fs::write(&path, bytes).expect("write fixture");
        path
    }

    fn paths(scan: &LocalFileScan) -> Vec<PathBuf> {
        scan.attachments.iter().map(|f| f.path.clone()).collect()
    }

    fn failure(raw: &str) -> LocalImageFailure {
        LocalImageFailure {
            raw: raw.to_string(),
            resolved: None,
            reason: LocalImageFailureReason::NotFound,
        }
    }

    // -----------------------------------------------------------------------
    // Resolution and the marker
    // -----------------------------------------------------------------------

    #[test]
    fn a_local_file_link_resolves_and_leaves_the_text() {
        let dir = tempfile::tempdir().expect("tempdir");
        let pdf = write_file(dir.path(), "q3.pdf", PDF_BYTES);
        let scan = extract_local_files(
            &format!("before [Q3 report]({}) after", pdf.display()),
            None,
        );
        assert_eq!(
            scan.text, "before 📎 Q3 report after",
            "the reference leaves a visible marker where the link was"
        );
        assert_eq!(paths(&scan), vec![pdf]);
        assert_eq!(scan.attachments[0].caption.as_deref(), Some("Q3 report"));
        assert!(scan.failures.is_empty());
    }

    #[test]
    fn an_empty_label_yields_no_caption() {
        let dir = tempfile::tempdir().expect("tempdir");
        let pdf = write_file(dir.path(), "q3.pdf", PDF_BYTES);
        let scan = extract_local_files(&format!("[]({})", pdf.display()), None);
        assert_eq!(paths(&scan), vec![pdf]);
        assert_eq!(
            scan.attachments[0].caption, None,
            "an empty label is not a caption"
        );
        assert_eq!(
            scan.text, "📎 q3.\u{200b}pdf",
            "an empty label still leaves a marker — it falls back to the file name, \
             disarmed of the autolinker (#1938) so the name is not read as a domain"
        );
    }

    #[test]
    fn two_files_attach_in_order_of_appearance() {
        let dir = tempfile::tempdir().expect("tempdir");
        let a = write_file(dir.path(), "a.pdf", PDF_BYTES);
        let b = write_file(dir.path(), "b.pdf", PDF_BYTES);
        let scan = extract_local_files(
            &format!("[A]({}) then [B]({})", a.display(), b.display()),
            None,
        );
        assert_eq!(paths(&scan), vec![a, b]);
        assert_eq!(scan.text, "📎 A then 📎 B");
    }

    #[test]
    fn an_angle_bracket_target_holds_spaces() {
        let dir = tempfile::tempdir().expect("tempdir");
        let pdf = write_file(dir.path(), "Q3 final.pdf", PDF_BYTES);
        let scan = extract_local_files(&format!("x [Q3](<{}>) y", pdf.display()), None);
        assert_eq!(scan.text, "x 📎 Q3 y");
        assert_eq!(paths(&scan), vec![pdf]);
    }

    #[test]
    fn a_space_bearing_bare_path_is_recovered_when_the_file_exists() {
        // #793: CommonMark ends a bare target at the first whitespace, so a real
        // path holding a space stopped the parse early, failed the `)` check and
        // was copied through verbatim. The file was then dropped SILENTLY —
        // upstream of the candidacy whose rejection is what reports a failure
        // and drives the self-healing nudge — so nothing anywhere said a file
        // was lost. Measured receipt: a reply carrying this shape shipped the
        // markdown document beside it and left the 189 276-byte PDF as a dead
        // `/root/...` string in the body.
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::create_dir(dir.path().join("mail")).expect("mkdir");
        let pdf = write_file(
            &dir.path().join("mail"),
            "Онлайн-выписка земельный участок_11_41_43.pdf",
            PDF_BYTES,
        );
        let scan = extract_local_files(&format!("see [Выписка]({}) here", pdf.display()), None);
        assert_eq!(scan.text, "see 📎 Выписка here");
        assert_eq!(paths(&scan), vec![pdf]);
        assert!(scan.failures.is_empty(), "recovered, not rejected");
    }

    #[test]
    fn a_bracketed_phrase_with_no_file_behind_it_stays_literal() {
        // NEGATIVE CONTROL for the repair's SHAPE gate. `[note](see the docs)`
        // fails the strict parse for the same reason a space-bearing path does,
        // so without a gate it would be "recovered" as a path and reported as a
        // missing attachment — a false failure line, and a wasted regen attempt,
        // in place of the prose the reader was meant to see. It has neither an
        // absolute root nor a separator, so it is not a path reference and the
        // repair declines.
        let text = "a [note](see the docs) mid-sentence";
        let scan = extract_local_files(text, None);
        assert_eq!(scan.text, text, "no file behind the target, no repair");
        assert!(scan.attachments.is_empty());
        assert!(scan.failures.is_empty(), "prose is not a failed attachment");
    }

    #[test]
    fn a_relative_space_bearing_path_resolves_against_the_base_dir() {
        // The repair resolves the recovered target the same way every other
        // target is resolved, so a RELATIVE space-bearing path reaches the file
        // it names rather than a literal string joined to nothing.
        let dir = tempfile::tempdir().expect("tempdir");
        let pdf = write_file(dir.path(), "Q3 final report.pdf", PDF_BYTES);
        let scan = extract_local_files("[report](Q3 final report.pdf)", Some(dir.path()));
        assert_eq!(scan.text, "📎 report");
        assert_eq!(paths(&scan), vec![pdf]);
        assert!(scan.failures.is_empty());
    }

    #[test]
    fn a_space_bearing_path_that_does_not_exist_is_reported_for_the_nudge() {
        // The first cut of #793 gated the repair on the file EXISTING, which
        // answered a WRONG path exactly the way it answered prose: silence. That
        // disabled the one mechanism built for this case. The regen ladder
        // (`nudge::local_file_regen_nudge`, driven from the tool loop) tells the
        // model "Fix the link target or drop the link, then re-emit your COMPLETE
        // reply", and it can only fire on a REJECTED candidate — so a missing
        // path must reach the resolver as a candidate. It is shaped like one.
        let text = "[Gone](/nonexistent/Q3 final report.pdf)";
        let scan = extract_local_files(text, None);
        assert_eq!(
            scan.text, text,
            "a rejected candidate keeps its clue in the text"
        );
        assert!(scan.attachments.is_empty());
        assert_eq!(scan.failures.len(), 1, "reported, so the nudge can fire");
        assert_eq!(scan.failures[0].reason, LocalImageFailureReason::NotFound);
    }

    #[test]
    fn a_relative_space_bearing_miss_is_reported_too() {
        // The relative half: the span carries a separator, so it is a path
        // reference rather than prose. Joining it to the session cwd and finding
        // nothing is a MISSING FILE — the model gets told to fix the target,
        // which is the whole point of reporting instead of swallowing.
        let dir = tempfile::tempdir().expect("tempdir");
        let scan = extract_local_files("[Gone](mail/Q3 final report.pdf)", Some(dir.path()));
        assert_eq!(scan.failures.len(), 1);
        assert_eq!(scan.failures[0].reason, LocalImageFailureReason::NotFound);
        assert!(scan.attachments.is_empty());
    }

    #[test]
    fn a_title_after_a_space_bearing_target_is_not_folded_into_the_path() {
        // #793 REGRESSION CONTROL. The repair reads the target greedily up to the
        // closing `)`, so a markdown title — which carries spaces of its own —
        // was folded into the path. The folded span still carried a separator, so
        // it passed the shape gate and reached the resolver as a path that no
        // file can match: the attachment the STRICT parse already delivered was
        // lost. Ten legs across five test files went red on exactly this.
        //
        // Both halves are asserted here because either one alone is satisfiable
        // by a wrong fix: the file must ATTACH, and the title must still be the
        // caption rather than path debris.
        let dir = tempfile::tempdir().expect("tempdir");
        let pdf = write_file(dir.path(), "Q3 final report.pdf", PDF_BYTES);
        let scan =
            extract_local_files(&format!("[report]({} \"Q3 numbers\")", pdf.display()), None);
        assert_eq!(scan.text, "📎 report");
        assert_eq!(paths(&scan), vec![pdf], "the title is not part of the path");
        assert!(scan.failures.is_empty());
    }

    #[test]
    fn a_title_holding_a_closing_paren_does_not_truncate_the_reference() {
        // #793 REGRESSION CONTROL, second mutant. The repair used to stop at the
        // FIRST `)`, and a title may legally contain one: `"revenue) 2026"`. The
        // span then ended inside the caption, its title never closed, and the
        // parse produced a target no file can match — the message kept ` 2026")`
        // as dead text and lost the caption. Caught by the CI gate on
        // `a3bdffa1c` (`an_inexpressible_caption_is_dropped_rather_than_mangling_
        // the_reference`). The closing paren is the one AFTER the quote.
        //
        // Kills the mutant: reverting to `text[cursor..].find(')')` makes the
        // path assertion below fail, because the target then ends mid-caption.
        let dir = tempfile::tempdir().expect("tempdir");
        let pdf = write_file(dir.path(), "Q3 final report.pdf", PDF_BYTES);
        let scan = extract_local_files(
            &format!("[report]({} \"revenue) 2026\")", pdf.display()),
            None,
        );
        assert_eq!(scan.text, "📎 report");
        assert_eq!(
            paths(&scan),
            vec![pdf],
            "a `)` inside the title is not the closing paren"
        );
        assert!(scan.failures.is_empty());
    }

    #[test]
    fn a_file_uri_target_resolves_to_the_local_file() {
        // #1968: a model spelled the local file as a `file://` URI. Before this
        // the scheme guard skipped `file:` and the document was dropped
        // SILENTLY — no attachment, no marker, no failure notice — while the
        // prose still claimed the write-up was attached.
        let dir = tempfile::tempdir().expect("tempdir");
        let pdf = write_file(dir.path(), "q3.pdf", PDF_BYTES);
        let uri = format!("file://{}", pdf.display());
        let scan = extract_local_files(&format!("see [Q3 report]({uri}) here"), None);
        assert_eq!(scan.text, "see 📎 Q3 report here");
        assert_eq!(paths(&scan), vec![pdf]);
        assert!(scan.failures.is_empty());
    }

    #[test]
    fn a_percent_encoded_file_uri_is_decoded() {
        // `url::Url` decodes `%20` for us, so a URI naming a path with a space
        // reaches the file it names rather than a literal `%20` that is not there.
        let dir = tempfile::tempdir().expect("tempdir");
        let pdf = write_file(dir.path(), "Q3 final.pdf", PDF_BYTES);
        let uri = format!("file://{}", dir.path().join("Q3%20final.pdf").display());
        let scan = extract_local_files(&format!("[Q3]({uri})"), None);
        assert_eq!(paths(&scan), vec![pdf]);
        assert!(scan.failures.is_empty());
    }

    #[test]
    fn a_missing_file_uri_is_reported_not_skipped() {
        // The point of the fix: a `file://` that does NOT resolve must be a
        // reported failure, not the silent drop the generic scheme guard gave.
        let scan = extract_local_files("[Q3](file:///nonexistent/definitely/x.pdf)", None);
        assert_eq!(scan.failures.len(), 1);
        assert!(paths(&scan).is_empty());
    }

    #[test]
    fn a_title_after_the_target_is_ignored_and_the_label_captions() {
        let dir = tempfile::tempdir().expect("tempdir");
        let pdf = write_file(dir.path(), "q3.pdf", PDF_BYTES);
        let scan = extract_local_files(
            &format!("x [Q3 report]({} \"quarterly\") y", pdf.display()),
            None,
        );
        assert_eq!(scan.text, "x 📎 Q3 report y");
        assert_eq!(scan.attachments[0].caption.as_deref(), Some("Q3 report"));
    }

    #[test]
    fn a_relative_target_resolves_against_the_base_dir() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::create_dir(dir.path().join("reports")).expect("mkdir");
        let pdf = write_file(&dir.path().join("reports"), "q3.pdf", PDF_BYTES);
        let scan = extract_local_files("see [report](reports/q3.pdf) here", Some(dir.path()));
        assert_eq!(scan.text, "see 📎 report here");
        assert_eq!(paths(&scan), vec![pdf]);
        assert_eq!(scan.attachments[0].caption.as_deref(), Some("report"));
    }

    #[test]
    fn the_marker_shape_a_model_wrote_itself_takes_no_caption() {
        // #1345 acceptance 3 — the half of #780 that must NOT move. A model that
        // writes the `📎 <label>` marker itself is writing the shape #780 was
        // about: the label already reads in the body one line above the bubble,
        // so a caption would say the same string twice in two type sizes.
        //
        // The pair is asserted together, because either half alone is passable
        // by a wrong fix: an authored `[Q3 report](path)` MUST keep its caption
        // (the label is nowhere else once the link is replaced), and the marker
        // shape MUST drop it.
        let dir = tempfile::tempdir().expect("tempdir");
        let pdf = write_file(dir.path(), "q3.pdf", PDF_BYTES);
        let authored = extract_local_files(&format!("[Q3 report]({})", pdf.display()), None);
        assert_eq!(
            authored.attachments[0].caption.as_deref(),
            Some("Q3 report"),
            "an authored link's words are the bubble's caption"
        );
        let marked = extract_local_files(&format!("📎 [Q3 report]({})", pdf.display()), None);
        assert_eq!(
            marked.attachments[0].caption.as_deref(),
            None,
            "the model-written marker shape keeps #780: the label is already in the body"
        );
        // The model's own `📎` is still consumed (#2001), so the emitted marker
        // is not doubled — the caption rule must not smuggle it back.
        assert_eq!(marked.text, "📎 Q3 report");
    }

    #[test]
    fn a_local_path_link_becomes_its_own_label_in_prose() {
        // #1345 acceptance 2, the prose guard. The reference below is what the
        // live defect shipped (measured 2026-12-31, `msg=40695`): a hand-over
        // body carrying `[Открыть сводку](/tmp/annotate/svodka-problem-31-12.html)`.
        // Nothing was claimed by the file walk — the file was already delivered
        // on another leg — so the neutraliser is what stops the path reaching the
        // reader as a link he cannot open.
        let out = neutralize_local_path_links(
            "**[Открыть сводку](/tmp/annotate/svodka-problem-31-12.html)**",
        );
        assert!(
            !out.contains("/tmp/annotate"),
            "no local path may survive as a link target. Got:\n{out}"
        );
        assert!(out.contains("Открыть сводку"), "the label stays: {out}");
        // A remote link is Telegram's to resolve, and a RELATIVE target is
        // prose far more often than a file — both must pass through untouched,
        // or the guard would eat every `[x](docs/y.md)` the model ever wrote.
        // The distinction is the whole point of `is_local_path_target`'s narrow
        // shape: it answers "can the READER open this", so `https://` is
        // Telegram's and `docs/y.md` is neither.
        for keep in [
            "[docs](https://example.com/a.pdf)",
            "[x](docs/y.md)",
            "[x](mailto:me@example.com)",
        ] {
            assert_eq!(
                neutralize_local_path_links(keep),
                keep,
                "`{keep}` is not a local file, so it must not be rewritten"
            );
        }
        // `file://`, `~/` and a bare absolute path are all local.
        assert!(!neutralize_local_path_links("[a](file:///tmp/x.pdf)").contains("file://"));
        assert!(!neutralize_local_path_links("[a](~/x.pdf)").contains("~/x.pdf"));
        assert!(!neutralize_local_path_links("[x](/rel/path)").contains("/rel/path"));
        // A path inside backticks is something the author is SHOWING.
        let code = "run `[a](/tmp/x.pdf)` to see it";
        assert_eq!(
            neutralize_local_path_links(code),
            code,
            "a code span is data, not a link"
        );
    }

    #[test]
    fn a_local_path_target_is_recognised_and_a_remote_one_is_not() {
        for local in ["/tmp/x.pdf", "file:///tmp/x.pdf", "~/x.pdf"] {
            assert!(is_local_path_target(local), "`{local}` is local");
        }
        for remote in [
            "https://example.com/x.pdf",
            "http://example.com/x.pdf",
            "tg://document?id=doc0",
            "docs/x.md",
            "",
        ] {
            assert!(
                !is_local_path_target(remote),
                "`{remote}` must not be treated as a local path"
            );
        }
    }

    #[test]
    fn a_media_bearing_body_loses_its_raw_file_path() {
        // #1918: the rich body is rebuilt from the model's reply, so delivery
        // runs THIS pass over that buffer too. A body that owns a photo must
        // not ship a dead local path beside it.
        let dir = tempfile::tempdir().expect("tempdir");
        let pdf = write_file(dir.path(), "q3.pdf", PDF_BYTES);
        let png = write_file(dir.path(), "chart.png", super::PNG_BYTES);
        let rich = format!(
            "![chart]({})\n\nsee [Q3 report]({}) for the numbers",
            png.display(),
            pdf.display()
        );
        let body = extract_local_files(&rich, None).text;
        assert!(
            !body.contains(&format!("]({})", pdf.display())),
            "no raw local path may survive into the rich body: {body}"
        );
        assert!(body.contains("📎 Q3 report"), "{body}");
        assert!(
            body.contains(&format!("![chart]({})", png.display())),
            "the image family's reference is untouched: {body}"
        );
    }

    // -----------------------------------------------------------------------
    // The marker's span — where it sits, so a later pass can target it
    // -----------------------------------------------------------------------

    #[test]
    fn each_marker_span_slices_back_to_its_own_marker() {
        // #1918: the scanner records WHERE each `📎 <label>` marker sits, so the
        // rich-plane rewrite can target exactly that span rather than a label
        // that may occur again in the prose. Two delivered links and one
        // REJECTED candidate pin the alignment: the rejected link leaves no
        // marker and so records no span.
        let dir = tempfile::tempdir().expect("tempdir");
        let a = write_file(dir.path(), "q3.pdf", PDF_BYTES);
        let b = write_file(dir.path(), "q4.pdf", PDF_BYTES);
        let missing = dir.path().join("gone.pdf");
        let scan = extract_local_files(
            &format!(
                "first [Q3 report]({}) then [Q4 report]({}) and [Gone]({})",
                a.display(),
                b.display(),
                missing.display()
            ),
            Some(dir.path()),
        );

        assert_eq!(paths(&scan), vec![a, b], "only the two live files attach");
        assert_eq!(scan.failures.len(), 1, "the missing file is reported");
        assert_eq!(
            scan.attachments.len(),
            2,
            "one span per DELIVERED marker, none for the rejected candidate"
        );

        let markers: Vec<&str> = scan
            .attachments
            .iter()
            .map(|f| {
                let span = f.marker_span.clone().expect("a scanned marker has a span");
                &scan.text[span]
            })
            .collect();
        assert_eq!(
            markers,
            vec!["📎 Q3 report", "📎 Q4 report"],
            "each span is exactly its own marker; whole text: {:?}",
            scan.text
        );
    }

    #[test]
    fn a_marker_span_survives_the_leading_trim() {
        // The final `trim()` shifts every index left by the leading whitespace
        // it drops, so the recorded spans must be rebased. A body that OPENS
        // with whitespace is the only shape that exercises that rebase: without
        // it the sliced span is off by the trimmed run.
        let dir = tempfile::tempdir().expect("tempdir");
        let pdf = write_file(dir.path(), "q3.pdf", PDF_BYTES);
        let scan = extract_local_files(
            &format!("\n\n  leading space [Q3 report]({})", pdf.display()),
            Some(dir.path()),
        );

        assert_eq!(
            scan.text, "leading space 📎 Q3 report",
            "the leading run is trimmed off the shipped text"
        );
        let span = scan.attachments[0]
            .marker_span
            .clone()
            .expect("a scanned marker has a span");
        assert_eq!(
            &scan.text[span.clone()],
            "📎 Q3 report",
            "the span is rebased onto the TRIMMED text (raw span {span:?})"
        );
    }

    #[test]
    fn a_model_written_marker_prefix_is_not_doubled() {
        // #2001: the capability line tells the model the reference becomes a
        // `📎 <label>` marker, so a model may prefix that marker itself. The
        // harness consumes the model's own `📎 ` before emitting its own, so
        // the reader sees exactly ONE marker rather than `📎 📎 <label>`.
        let dir = tempfile::tempdir().expect("tempdir");
        let pdf = write_file(dir.path(), "q3.pdf", PDF_BYTES);
        let scan = extract_local_files(
            &format!("before 📎 [Q3 report]({}) after", pdf.display()),
            None,
        );
        assert_eq!(
            scan.text, "before 📎 Q3 report after",
            "the model's own 📎 is consumed, not doubled"
        );
        assert_eq!(scan.text.matches('📎').count(), 1, "exactly one marker");
        assert_eq!(paths(&scan), vec![pdf]);
    }

    // -----------------------------------------------------------------------
    // What the family must LEAVE ALONE
    // -----------------------------------------------------------------------

    #[test]
    fn a_relative_target_without_a_base_dir_stays_literal() {
        let text = "see [report](reports/q3.pdf) here";
        let scan = extract_local_files(text, None);
        assert_eq!(scan.text, text, "no base directory to resolve against");
        assert!(scan.attachments.is_empty());
        assert!(scan.failures.is_empty());
    }

    #[test]
    fn a_remote_link_is_left_alone() {
        let text = "see [the site](https://example.com/a) for details";
        let scan = extract_local_files(text, None);
        assert_eq!(scan.text, text, "Telegram resolves a real URL itself");
        assert!(scan.attachments.is_empty());
        assert!(scan.failures.is_empty(), "a URL is not a missing file");
    }

    #[test]
    fn a_clip_reference_is_not_claimed_by_the_file_family() {
        // #820: the decline is a BYTES test covering both earlier families, so
        // a clip must be left standing exactly as a picture is. Without this
        // leg, a decline that only knew `is_supported_image` would pass every
        // other test here while turning a `.mp4` into a `📎` marker.
        const MP4_BYTES: &[u8] = b"\x00\x00\x00\x18ftypisom\x00\x00\x02\x00isomiso2";
        let dir = tempfile::tempdir().expect("tempdir");
        let clip = write_file(dir.path(), "render.mp4", MP4_BYTES);
        let text = format!("x ![clip]({}) y", clip.display());
        let scan = extract_local_files(&text, None);
        assert_eq!(scan.text, text, "the video family owns `![…](clip.mp4)`");
        assert!(scan.attachments.is_empty());
        assert!(
            scan.failures.is_empty(),
            "and a clip is not a broken file either"
        );
    }

    #[test]
    fn an_image_reference_is_not_claimed_by_the_file_family() {
        let dir = tempfile::tempdir().expect("tempdir");
        let png = write_file(dir.path(), "chart.png", super::PNG_BYTES);
        let text = format!("x ![chart]({}) y", png.display());
        let scan = extract_local_files(&text, None);
        assert_eq!(scan.text, text, "the image family owns `![…](…)`");
        assert!(scan.attachments.is_empty());
        assert!(scan.failures.is_empty());
    }

    #[test]
    fn a_link_inside_a_code_span_is_left_alone() {
        let dir = tempfile::tempdir().expect("tempdir");
        let pdf = write_file(dir.path(), "q3.pdf", PDF_BYTES);
        let text = format!("`[Q3 report]({})`", pdf.display());
        let scan = extract_local_files(&text, None);
        assert_eq!(
            scan.text, text,
            "a code span is documentation, not a deliverable"
        );
        assert!(scan.attachments.is_empty());
        assert!(scan.failures.is_empty());
    }

    #[test]
    fn a_link_inside_a_code_fence_is_left_alone() {
        let dir = tempfile::tempdir().expect("tempdir");
        let pdf = write_file(dir.path(), "q3.pdf", PDF_BYTES);
        let text = format!("```\n[Q3 report]({})\n```", pdf.display());
        let scan = extract_local_files(&text, None);
        assert_eq!(scan.text, text);
        assert!(scan.attachments.is_empty());
    }

    #[test]
    fn an_escaped_link_stays_literal() {
        let dir = tempfile::tempdir().expect("tempdir");
        let pdf = write_file(dir.path(), "q3.pdf", PDF_BYTES);
        let text = format!("\\[Q3 report]({})", pdf.display());
        let scan = extract_local_files(&text, None);
        assert_eq!(scan.text, text);
        assert!(scan.attachments.is_empty());
    }

    #[test]
    fn a_non_file_scheme_or_anchor_is_left_alone() {
        for text in [
            "mail [me](mailto:a@b.c)",
            "call [me](tel:+1234)",
            "see [anchor](#section)",
            "see [nothing]()",
        ] {
            let scan = extract_local_files(text, None);
            assert_eq!(scan.text, text, "{text} must survive byte-identical");
            assert!(scan.attachments.is_empty(), "{text}");
            assert!(scan.failures.is_empty(), "{text}");
        }
    }

    #[test]
    fn prose_that_merely_looks_like_a_link_is_untouched() {
        for text in ["see [1] and [2] for details", "a [b] c", "[standalone]"] {
            let scan = extract_local_files(text, None);
            assert_eq!(scan.text, text);
            assert!(scan.attachments.is_empty());
            assert!(scan.failures.is_empty());
        }
    }

    // -----------------------------------------------------------------------
    // Rejections — reported AND left in the text
    // -----------------------------------------------------------------------

    #[test]
    fn a_missing_file_is_reported_and_the_link_survives() {
        let dir = tempfile::tempdir().expect("tempdir");
        let missing = dir.path().join("gone.pdf");
        let raw = format!("[Q3 report]({})", missing.display());
        let text = format!("x {raw} y");
        let scan = extract_local_files(&text, Some(dir.path()));
        assert_eq!(
            scan.text, text,
            "a rejected link keeps its label — it is the reader's only clue"
        );
        assert!(scan.attachments.is_empty());
        assert_eq!(scan.failures.len(), 1);
        assert_eq!(scan.failures[0].reason, LocalImageFailureReason::NotFound);
        assert_eq!(scan.failures[0].raw, raw);
        assert_eq!(
            scan.failures[0].resolved.as_deref(),
            Some(missing.as_path())
        );
    }

    #[test]
    fn a_directory_is_not_a_regular_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        let sub = dir.path().join("reports");
        std::fs::create_dir(&sub).expect("mkdir");
        let scan = extract_local_files(&format!("[x]({})", sub.display()), None);
        assert!(scan.attachments.is_empty());
        assert_eq!(scan.failures[0].reason, LocalImageFailureReason::NotAFile);
    }

    #[test]
    fn an_empty_file_is_reported_as_empty() {
        let dir = tempfile::tempdir().expect("tempdir");
        let empty = write_file(dir.path(), "empty.pdf", b"");
        let scan = extract_local_files(&format!("[x]({})", empty.display()), None);
        assert!(scan.attachments.is_empty());
        assert_eq!(scan.failures[0].reason, LocalImageFailureReason::Empty);
    }

    #[test]
    fn a_file_past_the_document_ceiling_is_reported_as_too_large() {
        let dir = tempfile::tempdir().expect("tempdir");
        let big = dir.path().join("big.pdf");
        // A sparse file: `set_len` costs no disk and no time, where writing
        // 50 MiB of fixture bytes would.
        std::fs::File::create(&big)
            .expect("create")
            .set_len(TELEGRAM_DOCUMENT_MAX_BYTES + 1)
            .expect("set_len");
        let scan = extract_local_files(&format!("[x]({})", big.display()), None);
        assert!(scan.attachments.is_empty());
        assert_eq!(scan.failures[0].reason, LocalImageFailureReason::TooLarge);
    }

    #[test]
    fn validate_accepts_a_readable_non_empty_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        let pdf = write_file(dir.path(), "q3.pdf", PDF_BYTES);
        assert!(validate_local_file(&pdf).is_ok());
    }

    // -----------------------------------------------------------------------
    // The notice — the honest line when the nudge budget is spent
    // -----------------------------------------------------------------------

    #[test]
    fn no_failures_produces_no_file_notice() {
        assert!(file_failure_notice(&[]).is_none());
    }

    #[test]
    fn a_file_notice_names_the_reference_and_the_reason() {
        let notice =
            file_failure_notice(&[failure("[Q3 report](/root/reports/q3.pdf)")]).expect("notice");
        assert!(notice.contains("File not attached"), "{notice}");
        assert!(notice.contains("a file"), "{notice}");
        assert!(
            notice.contains("[Q3 report](/root/reports/q3.pdf)"),
            "{notice}"
        );
        assert!(notice.contains("file not found"), "{notice}");
    }

    #[test]
    fn appending_a_file_notice_keeps_the_body_and_adds_a_blank_line() {
        let body = append_file_failure_notice("hello", &[failure("[x](/nope)")]);
        assert!(body.starts_with("hello\n\n⚠️ File not attached"), "{body}");
    }

    #[test]
    fn an_empty_body_becomes_the_file_notice_alone() {
        let body = append_file_failure_notice("   ", &[failure("[x](/nope)")]);
        assert!(body.starts_with("⚠️ File not attached"), "{body}");
    }

    #[test]
    fn appending_without_failures_returns_the_body_untouched() {
        assert_eq!(append_file_failure_notice("hello", &[]), "hello");
    }

    // -----------------------------------------------------------------------
    // #863 — a reference that repeats a run of the base dir still resolves
    // -----------------------------------------------------------------------

    #[test]
    fn a_doubled_base_dir_reference_still_resolves() {
        // THE FILED CASE. A model writes the tail of a path it was shown —
        // `profiles/ops/projects/…` — while the base dir already ENDS in that
        // run, so the plain join produced
        // `…/profiles/ops/profiles/ops/projects/…`: a path that exists nowhere,
        // reported as a missing file although the real one is right there.
        let dir = tempfile::tempdir().expect("tempdir");
        let base = dir.path().join("profiles").join("ops");
        std::fs::create_dir_all(base.join("projects/pageplate/files")).expect("fixture tree");
        let md = write_file(
            &base.join("projects/pageplate/files"),
            "lightweight-alternatives.md",
            b"# report\n",
        );

        let scan = extract_local_files(
            "[report](profiles/ops/projects/pageplate/files/lightweight-alternatives.md)",
            Some(&base),
        );

        assert_eq!(
            paths(&scan),
            vec![md],
            "the doubled base resolves to the one file that exists"
        );
        assert!(
            scan.failures.is_empty(),
            "a resolved reference must not be reported as missing: {:?}",
            scan.failures
        );
    }

    #[test]
    fn a_duplicated_run_inside_the_reference_still_resolves() {
        // The other shape: the author repeats a segment rather than echoing the
        // base (`files/files/x.md`). Same repair, one duplicated run collapsed.
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::create_dir_all(dir.path().join("files")).expect("fixture tree");
        let pdf = write_file(&dir.path().join("files"), "q3.pdf", PDF_BYTES);

        let scan = extract_local_files("[Q3](files/files/q3.pdf)", Some(dir.path()));

        assert_eq!(paths(&scan), vec![pdf]);
        assert!(scan.failures.is_empty(), "{:?}", scan.failures);
    }

    #[test]
    fn a_reference_that_already_resolves_is_left_alone() {
        // The recovery is a FALLBACK, not a rewrite: a reference the plain join
        // already resolves must reach exactly the path it named. Without this,
        // a repair that always stripped a leading run would move a working
        // reference onto some other file.
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::create_dir_all(dir.path().join("files")).expect("fixture tree");
        let inside = write_file(&dir.path().join("files"), "q3.pdf", PDF_BYTES);
        let outside = write_file(dir.path(), "q3.pdf", PDF_BYTES);

        let scan = extract_local_files("[Q3](files/q3.pdf)", Some(dir.path()));

        assert_eq!(
            paths(&scan),
            vec![inside],
            "the path as written wins over any de-duplicated reading"
        );
        assert_ne!(paths(&scan), vec![outside]);
    }

    #[test]
    fn a_reference_with_nothing_behind_it_is_still_reported_as_written() {
        // THE PROSE / MISS GUARD. Every recovery candidate is accepted only when
        // it names a real file, so a reference with nothing behind it keeps the
        // exact path the author wrote — which is what the regen nudge quotes
        // back to the model (#793), and what stops ordinary prose being rescued
        // into an unrelated file.
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::create_dir_all(dir.path().join("profiles/ops")).expect("fixture tree");
        let base = dir.path().join("profiles").join("ops");

        let scan = extract_local_files(
            "[gone](profiles/ops/projects/nowhere/report.md)",
            Some(&base),
        );

        assert!(scan.attachments.is_empty());
        assert_eq!(scan.failures.len(), 1, "reported, so the nudge can fire");
        assert_eq!(scan.failures[0].reason, LocalImageFailureReason::NotFound);
        assert!(
            scan.text
                .contains("profiles/ops/projects/nowhere/report.md"),
            "the reference keeps its clue in the text: {}",
            scan.text
        );
    }

    #[test]
    fn the_image_family_resolves_the_doubled_base_the_same_way() {
        // ONE policy, two call sites. `classify_image_target` used to spell the
        // join out itself; resolving the families differently is how the
        // in-loop preflight and delivery end up disagreeing about where a
        // reference points. The doubled-base recovery must therefore hold on the
        // image side too.
        let dir = tempfile::tempdir().expect("tempdir");
        let base = dir.path().join("profiles").join("ops");
        std::fs::create_dir_all(base.join("projects/shots")).expect("fixture tree");
        let png = write_file(
            &base.join("projects/shots"),
            "shot.png",
            b"\x89PNG\r\n\x1a\n",
        );

        let target = classify_image_target("profiles/ops/projects/shots/shot.png", Some(&base));

        assert_eq!(target, ImageTarget::Local(png));
    }

    // -----------------------------------------------------------------------
    // #864 — a missing document is the FILE family's to report, not the image's
    // -----------------------------------------------------------------------

    #[test]
    fn a_missing_document_is_reported_as_a_file_not_an_image() {
        // THE FILED CASE. A reply referenced a `.md` that was not on disk, and
        // the notice read "Image not attached — the reply referenced an image
        // that could not be delivered" over a markdown document.
        //
        // The hand-off used to fire ONLY on `UnsupportedFormat`, which is a
        // BYTES verdict (`validate_local_image` sniffs magic bytes). A file that
        // is not there has no bytes, so it never reached that arm and fell to the
        // image family's catch-all. The extension is admissible evidence for ONE
        // question — which family owns REPORTING the reference — and never for
        // what the file contains or whether it exists: the bytes test still rules
        // everything that can actually be opened.
        let dir = tempfile::tempdir().expect("tempdir");
        let missing = format!("[report]({})", dir.path().join("gone.md").display());

        let images = extract_local_images(&missing, Some(dir.path()));
        assert!(
            images.failures.is_empty(),
            "a document is not the image family's to report: {:?}",
            images.failures
        );

        let files = extract_local_files(&missing, Some(dir.path()));
        let notice =
            file_failure_notice(&files.failures).expect("the file family reports the miss");
        assert!(notice.contains("File not attached"), "{notice}");
        assert!(!notice.contains("Image not attached"), "{notice}");
        assert!(notice.contains("gone.md"), "{notice}");
    }
}

// ---------------------------------------------------------------------------
// The rich plane's document walk (#1918 → #801 → #820)
// ---------------------------------------------------------------------------

/// `rewrite_local_files` — the document twin of `rewrite_local_images`. Every
/// resolvable document becomes an EMBED reference `!![label](tg://document?id=docN)`
/// in place, with a matching entry in [`LocalFileRewrite::entries`], so the rich
/// request carries the bytes and the reference is answered by them.
///
/// #801 held the opposite — that a document can never inline — and this module
/// used to assert it. That conclusion came from five multipart `sendRichMessage`
/// probes written in LINK syntax, which delivered nothing, its own photo control
/// included, while every probe still returned `ok:true`. Re-measured 2026-10-29
/// (ADR §4.1) the entries DO deliver: `PageBlockDocument`, `text/markdown` 37 B
/// and `application/pdf` 200 B, in a DM and in a forum topic. The API was never
/// refusing documents.
///
/// #827 settled the FORM in the client, and #827's conclusion was REVERSED by
/// the direct A/B (ADR §4.3, 2026-11-15). One `sendRichMessage` per form, both
/// carrying a real `attach://docN` part: the EMBED bound the entry
/// (`PageBlockDocument`, `documents:[1]`, 73 B `text/markdown`) and the LINK
/// returned a bare `TextUrl` paragraph with `documents:[]` — the entry silently
/// discarded, no error either way, both HTTP 200. #827 had measured hand-written
/// `tg://document?id=doc0` references carrying NO media entry at all and
/// attributed the dead reference to the syntax; the owner's "the link is not
/// clickable" is exactly that dead reference. So these legs assert EMBED
/// syntax — the form that actually binds — and
/// `shield_unresolvable_markdown_images`, which accepts a document scheme once
/// the entry is live, no longer demotes it at send time.
///
/// So these legs now assert the reference AND its entry. A leg that expects a
/// `📎` marker for an ordinary file is asserting the #801 defect; one that
/// expects no entry is asserting a claim the API honours the opposite of. On
/// this plane there is NO marker at all: a file this turn already delivered is
/// consumed silently, and the marker survives only on the text plane, for a file
/// the rich plane declines. There is no file the walk refuses: #823 deleted the
/// last exception, the `.md` held out by `inline_markdown_documents`, once the
/// owner observed an inlined markdown file opening correctly in the client.
mod local_file_rewrite {
    use crate::utils::image::{
        TELEGRAM_PHOTO_MAX_BYTES, rewrite_local_files, rewrite_local_images,
    };
    use std::path::{Path, PathBuf};

    const PDF_BYTES: &[u8] = b"%PDF-1.7\n1 0 obj\n<<>>\nendobj\n";
    const PNG_BYTES: &[u8] = b"\x89PNG\r\n\x1a\n\x00\x01\x02\x03\x04\x05\x06\x07";
    const PY_BYTES: &[u8] = b"print('deck')\n";
    const MD_BYTES: &[u8] = b"# state\n";

    fn write_file(dir: &Path, name: &str, bytes: &[u8]) -> PathBuf {
        let path = dir.join(name);
        std::fs::write(&path, bytes).expect("write fixture");
        path
    }

    /// #823 L16: the photo wall is not the rewriter's to ignore.
    ///
    /// Measured 2026-11-14: a 12 MiB PNG was emitted as `tg://photo?id=img0` and
    /// Telegram answered `400: file of size 12598410 bytes is too big for a
    /// photo; the maximum size is 10485760 bytes` — the entry was sacrificed and
    /// the reader got a dead `!` + link. The TOOL plane already split on this
    /// wall (`telegram_media_kind`); the rich rewriter now does too, by DECLINING
    /// the reference so the FILE family ships it as a document.
    ///
    /// Both halves are asserted, because either alone is a regression: an image
    /// family that still claims it emits a doomed photo, and a file family that
    /// still calls it "already taken" leaves the reference answered by nobody.
    #[test]
    fn an_oversize_picture_is_declined_by_the_image_family_and_ships_as_a_document() {
        let dir = tempfile::tempdir().expect("tempdir");
        let big = dir.path().join("huge.png");
        // Sparse: a real image head (so the bytes ARE a picture) and a length one
        // byte past the photo wall, with no 10 MiB of fixture written to disk.
        let mut file = std::fs::File::create(&big).expect("create");
        std::io::Write::write_all(&mut file, PNG_BYTES).expect("write head");
        file.set_len(TELEGRAM_PHOTO_MAX_BYTES + 1).expect("set_len");
        drop(file);
        assert!(
            crate::utils::image::validate_local_image(&big).is_ok(),
            "the fixture must PASS image validation, or this leg proves the wrong branch"
        );

        let text = format!("![huge]({})", big.display());

        // The image family declines: no photo entry, reference left verbatim.
        let img = rewrite_local_images(&text, Some(dir.path()), "img", &[]);
        assert!(
            img.entries.is_empty(),
            "an oversize picture is never a photo entry"
        );
        assert!(
            !img.rich.contains("tg://photo"),
            "no photo reference is emitted: {:?}",
            img.rich
        );
        assert_eq!(img.rich, text, "the reference is handed on, not deleted");

        // The file family claims it on that same text: EMBED syntax, one entry.
        let fw = rewrite_local_files(&img.rich, Some(dir.path()), &[]);
        assert_eq!(
            fw.rich, "![huge](tg://document?id=doc0 \"huge\")",
            "#1345: the inline document's caption is the label the reader was given"
        );
        assert_eq!(fw.entries.len(), 1, "the document entry carries the bytes");
        assert!(
            !fw.rich.contains('📎'),
            "a deliverable file is not degraded to the refused marker: {:?}",
            fw.rich
        );
    }

    #[test]
    fn a_local_file_link_becomes_an_inline_document_in_place() {
        let dir = tempfile::tempdir().expect("tempdir");
        let pdf = write_file(dir.path(), "q3-report.pdf", PDF_BYTES);
        let rw = rewrite_local_files(
            &format!("before [Q3 report]({}) after", pdf.display()),
            Some(dir.path()),
            &[],
        );
        assert_eq!(
            rw.rich, "before ![Q3 report](tg://document?id=doc0 \"Q3 report\") after",
            "the reference is replaced AT its position by the link, never stripped — \
             and #1345: its caption is the anchor's words, which are the only name \
             the reader was ever given"
        );
        assert_eq!(
            rw.entries.len(),
            1,
            "the entry is what carries the bytes and suppresses the detached floor"
        );
        assert_eq!(rw.entries[0].id, "doc0");
        assert_eq!(rw.entries[0].file.path, pdf);
    }

    #[test]
    fn a_space_bearing_path_still_inlines() {
        // #793, rewrite half: the rich plane walks the same references through
        // the same parser, so a path with spaces must resolve here too —
        // otherwise the scan would ship the document while the rich body kept a
        // dead raw path.
        let dir = tempfile::tempdir().expect("tempdir");
        let pdf = write_file(dir.path(), "Q3 final.pdf", PDF_BYTES);
        let rw = rewrite_local_files(
            &format!("see [Q3]({}) here", pdf.display()),
            Some(dir.path()),
            &[],
        );
        assert_eq!(rw.rich, "see ![Q3](tg://document?id=doc0 \"Q3\") here");
        assert_eq!(rw.entries.len(), 1);
    }

    #[test]
    fn every_file_in_the_reply_gets_its_own_reference_and_entry() {
        // Kills the mutant that inlines only the FIRST file: a reply carrying
        // two documents must leave two references with DISTINCT ids, or the
        // second reference answers an id the array already spent — a hard 400
        // (`RICH_MESSAGE_DOCUMENT_INVALID`) that costs the whole message.
        let dir = tempfile::tempdir().expect("tempdir");
        let q3 = write_file(dir.path(), "q3.pdf", PDF_BYTES);
        let q4 = write_file(dir.path(), "q4.pdf", PDF_BYTES);
        let rw = rewrite_local_files(
            &format!("[Q3]({}) and [Q4]({})", q3.display(), q4.display()),
            Some(dir.path()),
            &[],
        );
        assert_eq!(
            rw.rich,
            "![Q3](tg://document?id=doc0 \"Q3\") and \
             ![Q4](tg://document?id=doc1 \"Q4\")"
        );
        assert_eq!(rw.entries.len(), 2);
        assert_eq!(rw.entries[0].id, "doc0");
        assert_eq!(rw.entries[1].id, "doc1");
        assert_ne!(
            rw.entries[0].file.path, rw.entries[1].file.path,
            "the two entries are two different files"
        );
    }

    #[test]
    fn every_document_kind_emits_a_reference_and_an_entry() {
        // The #801 guard, inverted: the defect was a document that could NOT
        // inline, so no DOCUMENT kind may be left on the marker floor. A mutant
        // that detaches any one of them reintroduces the dead end for that kind.
        //
        // The picture in the fixture is deliberate and is NOT expected to
        // inline HERE: this walk is the document family, and a `.png` belongs to
        // the image family, which runs before it (ADR §3.1, VID → IMG → FILE).
        // The file family must DECLINE those bytes and leave the reference
        // untouched for the earlier walk — the alternative, claiming them,
        // ships a document bubble beside the picture's marker. That ownership
        // boundary is the assertion below, and it is the bug this leg caught:
        // the first draft of this test demanded a document entry for the PNG.
        let dir = tempfile::tempdir().expect("tempdir");
        let md = write_file(dir.path(), "state.md", MD_BYTES);
        let pdf = write_file(dir.path(), "q3.pdf", PDF_BYTES);
        let png = write_file(dir.path(), "slide.png", PNG_BYTES);
        let py = write_file(dir.path(), "ogre_deck.py", PY_BYTES);
        let text = [&md, &pdf, &png, &py]
            .iter()
            .map(|p| format!("[{}]({})", p.display(), p.display()))
            .collect::<Vec<_>>()
            .join(" ");
        let rw = rewrite_local_files(&text, Some(dir.path()), &[]);
        assert_eq!(
            rw.rich.matches("tg://document?id=").count(),
            3,
            "one document reference for each of the three DOCUMENT kinds: {:?}",
            rw.rich
        );
        assert_eq!(
            rw.entries.len(),
            3,
            "one entry per document kind: {:?}",
            rw.rich
        );
        assert_eq!(
            rw.entries
                .iter()
                .map(|e| e.file.path.as_path())
                .collect::<Vec<_>>(),
            vec![md.as_path(), pdf.as_path(), py.as_path()],
            "the picture is not one of the document family's entries"
        );
        assert!(
            rw.rich
                .contains(&format!("[{}]({})", png.display(), png.display())),
            "the picture's reference is left EXACTLY as written, for the image \
             walk to claim: {:?}",
            rw.rich
        );
        assert!(
            !rw.rich.contains('📎'),
            "no document is left on the marker floor: {:?}",
            rw.rich
        );
    }

    #[test]
    fn an_empty_label_falls_back_to_the_files_own_name_in_the_alt() {
        let dir = tempfile::tempdir().expect("tempdir");
        let pdf = write_file(dir.path(), "q3-report.pdf", PDF_BYTES);
        let rw = rewrite_local_files(&format!("[]({})", pdf.display()), Some(dir.path()), &[]);
        assert_eq!(
            rw.rich, "![q3-report.pdf](tg://document?id=doc0)",
            "the reader always has something to anchor on — the file's own name"
        );
        assert_eq!(rw.entries.len(), 1);
    }

    #[test]
    fn a_label_that_would_break_the_reference_is_sanitised() {
        // `(` and `)` in an alt would let the target parse wrong, and a
        // malformed reference fails the WHOLE message rather than one
        // attachment (ADR §4.1) — so the producer folds them out. A `]` cannot
        // reach the alt at all: `parse_markdown_ref` ends the label at the FIRST
        // `]`, so a label carrying one never parses as a reference in the first
        // place and passes through verbatim, which is why parens are the shape
        // this leg tests.
        let dir = tempfile::tempdir().expect("tempdir");
        let pdf = write_file(dir.path(), "q3.pdf", PDF_BYTES);
        let rw = rewrite_local_files(
            &format!("[Q3 (final) report]({})", pdf.display()),
            Some(dir.path()),
            &[],
        );
        assert_eq!(
            rw.rich, "![Q3 final report](tg://document?id=doc0 \"Q3 final report\")",
            "parens are folded out of the alt and the runs they leave collapse — \
             and #1345: the CAPTION is folded the same way rather than dropped, \
             because `rich_title` refuses a caption carrying `)` and would have \
             silently emptied it back to the defect this issue is about"
        );
        assert_eq!(rw.entries.len(), 1);
        assert_eq!(
            rw.entries[0].file.caption.as_deref(),
            Some("Q3 (final) report"),
            "the detached floor keeps the label as written: only the reference's \
             own syntax needs the folding"
        );
    }

    #[test]
    fn markdown_inlines_like_any_other_document() {
        // #1968 detached markdown on the narrow ground that Android will not
        // open an inlined `.md`; #801 widened it to every document; #820 made
        // markdown an OPT-IN exception. #823 deleted that exception: the owner
        // opened an inlined `.md` in the client, so the capability premise it
        // rested on is dead and there is nothing left to opt into. A mutant that
        // reinstates a markdown-only branch leaves every markdown file wrong.
        let dir = tempfile::tempdir().expect("tempdir");
        let md = write_file(dir.path(), "state.md", MD_BYTES);
        let rw = rewrite_local_files(
            &format!("before [state]({}) after", md.display()),
            Some(dir.path()),
            &[],
        );
        assert_eq!(
            rw.rich, "before ![state](tg://document?id=doc0 \"state\") after",
            "markdown is not special: no toggle, no branch, no exception"
        );
        assert_eq!(rw.entries.len(), 1);
    }

    #[test]
    fn an_already_delivered_file_leaves_neither_marker_nor_entry() {
        // The REWRITER consumes a reference whose bytes are already in the chat
        // and writes NOTHING back: a second anchor would point at a file the
        // reader already has above them, and the floor's `delivered` filter is
        // what keeps it from shipping twice. #1938's disarm lives on the plane
        // that still writes a marker — the SCAN, for a file the rich plane
        // declines (`an_empty_label_yields_no_caption` pins `📎 q3.\u{200b}pdf`)
        // — never here.
        //
        // #823 briefly asserted the opposite in this very test: that an
        // already-delivered file emits a disarmed marker. It does not, and never
        // did (the branch dates from 2026-10-08); the module's PDF twin
        // (`an_already_delivered_file_is_consumed_without_a_second_reference`)
        // and the code both say consumed-and-silent. The dotted label is kept
        // here because a `.md` name is exactly the shape #1938 was about, so a
        // mutant that starts emitting a marker on this plane must fail a test
        // that names it.
        let dir = tempfile::tempdir().expect("tempdir");
        let md = write_file(dir.path(), "1918-fix-state.md", MD_BYTES);
        let rw = rewrite_local_files(
            &format!("before [1918-fix-state.md]({}) after", md.display()),
            Some(dir.path()),
            std::slice::from_ref(&md),
        );
        assert_eq!(rw.rich, "before  after", "the reference is consumed");
        assert!(
            !rw.rich.contains('📎'),
            "no marker for bytes already in the chat: {:?}",
            rw.rich
        );
        assert!(rw.entries.is_empty());
    }

    #[test]
    fn a_link_inside_a_code_span_is_left_byte_identical() {
        let dir = tempfile::tempdir().expect("tempdir");
        let pdf = write_file(dir.path(), "q3.pdf", PDF_BYTES);
        let text = format!("`[Q3]({})`", pdf.display());
        let rw = rewrite_local_files(&text, Some(dir.path()), &[]);
        assert_eq!(rw.rich, text, "a code span is documentation, not a link");
        assert!(rw.entries.is_empty());
    }

    #[test]
    fn a_missing_file_stays_byte_identical_and_is_not_recorded() {
        // A rejected candidate is left as written and is NOT an entry: the
        // reference must survive so the reader still sees what was named. The
        // failure is the SCAN's to report — one predicate, one home.
        let text = "before [Q3 report](/definitely/not/here-q3.pdf) after";
        let rw = rewrite_local_files(text, None, &[]);
        assert_eq!(rw.rich, text);
        assert!(rw.entries.is_empty());
    }

    #[test]
    fn a_relative_target_without_a_base_dir_stays_literal() {
        // It may be ordinary prose that merely looks like a link, so with no
        // working directory to resolve against it is left alone.
        let text = "see [report](reports/q3.pdf) here";
        let rw = rewrite_local_files(text, None, &[]);
        assert_eq!(rw.rich, text);
        assert!(rw.entries.is_empty());
    }

    #[test]
    fn a_remote_link_stays_byte_identical() {
        let text = "see [the site](https://example.com/a) for details";
        let rw = rewrite_local_files(text, None, &[]);
        assert_eq!(rw.rich, text);
        assert!(rw.entries.is_empty());
    }

    #[test]
    fn an_already_delivered_file_is_consumed_without_a_second_reference() {
        // The document is already in the chat (a promoted intermediate sent it).
        // The reference is CONSUMED — nothing is left to answer — and no marker
        // is written either: a second anchor would tell the reader about a file
        // that is already above them.
        let dir = tempfile::tempdir().expect("tempdir");
        let pdf = write_file(dir.path(), "q3.pdf", PDF_BYTES);
        let rw = rewrite_local_files(
            &format!("before [Q3]({}) after", pdf.display()),
            Some(dir.path()),
            std::slice::from_ref(&pdf),
        );
        assert_eq!(rw.rich, "before  after");
        assert!(rw.entries.is_empty());
    }

    #[test]
    fn a_model_written_marker_prefix_is_not_doubled_before_the_reference() {
        // #2001, rich plane: a model's own `📎 ` before the reference must not
        // survive beside the emitted anchor, or the reader gets `📎 📎 <label>`.
        let dir = tempfile::tempdir().expect("tempdir");
        let pdf = write_file(dir.path(), "q3.pdf", PDF_BYTES);
        let rw = rewrite_local_files(
            &format!("before 📎 [Q3 report]({}) after", pdf.display()),
            Some(dir.path()),
            &[],
        );
        assert_eq!(
            rw.rich, "before ![Q3 report](tg://document?id=doc0) after",
            "the model's own 📎 is consumed, not left beside the reference"
        );
        // #1345 acceptance 3: the `📎 <label>` MARKER shape stays untitled. The
        // label already reads in the body one line above the document, so a
        // caption would say the same string twice — that is #780's rule, and it
        // is the one shape the new title must NOT reach.
        assert!(
            !rw.rich.contains('"'),
            "the marker shape takes no title: {:?}",
            rw.rich
        );
        assert_eq!(
            rw.entries[0].file.caption, None,
            "and no caption on the entry either — the rich plane and the detached \
             floor agree, because they read one value"
        );
        assert_eq!(rw.rich.matches('📎').count(), 0);
    }

    #[test]
    fn an_embed_reference_is_read_by_the_file_family_too() {
        // ADR §2 rule 6 / §10 gap 3: the FORM the author wrote must not decide
        // the route. Before this, the file walk read only `[label](path)` and
        // skipped `![label](path)` on a `!` guard, so a PDF written in embed
        // syntax was claimed by the video family and shipped as a `tg://video`
        // entry — a hard 400 for that media type.
        let dir = tempfile::tempdir().expect("tempdir");
        let pdf = write_file(dir.path(), "q3.pdf", PDF_BYTES);
        let rw = rewrite_local_files(
            &format!("![Q3 report]({})", pdf.display()),
            Some(dir.path()),
            &[],
        );
        assert_eq!(
            rw.rich, "![Q3 report](tg://document?id=doc0 \"Q3 report\")",
            "an embed-syntax document is claimed, not passed through as an image ref"
        );
        assert_eq!(rw.entries.len(), 1);
    }

    #[test]
    fn leading_whitespace_is_trimmed_off_the_rich_body() {
        let dir = tempfile::tempdir().expect("tempdir");
        let pdf = write_file(dir.path(), "q3.pdf", PDF_BYTES);
        let rw = rewrite_local_files(
            &format!("\n\n  before [Q3]({})", pdf.display()),
            Some(dir.path()),
            &[],
        );
        assert_eq!(rw.rich, "before ![Q3](tg://document?id=doc0 \"Q3\")");
    }
}
