//! #826 AC-3: one refused media entry must not cost the whole media plane.
//!
//! Measured 2026-11-12 on this box, a reply carrying six documents and two
//! pictures was refused with `400 IMAGE_PROCESS_FAILED`, the sender downgraded
//! the WHOLE reply to the HTML dialect, and the reader got a second bubble in
//! which every document was a detached `📎` and both pictures were gone.
//!
//! Two facts from that log drive the fix and these tests:
//!
//! * the refusal is about ONE entry, and Telegram names a family, never an
//!   index — so the repair has to try entries rather than read an index out of
//!   the error;
//! * the identical retry is a HEDGE, and was mis-described here as a measured
//!   flake until 2026-11-13: the send that succeeded 0.9 s after the refusal
//!   was the HTML dialect (`len=2588`, no media array), not the refused body
//!   (`len=2176`) re-sent, so that gap measured the fallback. Nothing has
//!   measured `IMAGE_PROCESS_FAILED` as transient, and the one case blamed on
//!   it was a truncated PNG Telegram was right to refuse (#829, withdrawn).
//!   The retry is kept as cheap insurance and the tests pin the ORDER of the
//!   legs, not a flake theory.
//!
//! The classifier and the sacrifice order are pure, so they are pinned directly;
//! the ladder itself is pinned against a scripted HTTP server that answers a
//! refusal first and records every request body it is given.

use crate::channels::telegram::rich::api::{
    RICH_MEDIA_REFUSAL_REPAIRABLE, SacrificedEntry, is_media_entry_rejection,
    is_repairable_refusal, repairable_refusal_detail, repairable_refusal_detail_of,
    sacrifice_order, send_rich_with_media_target_id, unactionable_family, withheld_refusal,
    withheld_refusal_detail,
};
use crate::channels::telegram::rich::mermaid::{MediaEntry, MediaKind};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

const PNG_BYTES: &[u8] = b"\x89PNG\r\n\x1a\n\x00\x01\x02\x03\x04\x05\x06\x07";
const PDF_BYTES: &[u8] = b"%PDF-1.4\n1 0 obj\n<<>>\nendobj\ntrailer\n<<>>\n%%EOF\n";

fn photo(id: &str) -> MediaEntry {
    MediaEntry {
        id: id.to_string(),
        url: None,
        bytes: Some(PNG_BYTES.to_vec()),
        kind: MediaKind::Photo,
        name: None,
    }
}

fn document(id: &str, name: &str) -> MediaEntry {
    MediaEntry {
        id: id.to_string(),
        url: None,
        bytes: Some(PDF_BYTES.to_vec()),
        kind: MediaKind::Document,
        name: Some(name.to_string()),
    }
}

/// A refusal that names a media entry, and the three that do not.
#[test]
fn only_a_media_entry_rejection_is_repairable_by_the_array() {
    for err in [
        "Telegram rich API error (400 Bad Request): Bad Request: IMAGE_PROCESS_FAILED",
        "Telegram rich API error (400 Bad Request): Bad Request: RICH_MESSAGE_PHOTO_INVALID",
        "Telegram rich API error (400 Bad Request): Bad Request: RICH_MESSAGE_PHOTO_NO_MEDIA_FOUND",
        "Telegram rich API error (400 Bad Request): Bad Request: RICH_MESSAGE_VIDEO_INVALID",
        "Telegram rich API error (400 Bad Request): Bad Request: RICH_MESSAGE_DOCUMENT_INVALID",
    ] {
        assert!(
            is_media_entry_rejection(err),
            "a refusal that names an entry must be repairable: {err}"
        );
    }
    for err in [
        "Telegram rich API error (400 Bad Request): Bad Request: RICH_MESSAGE_CONTENT_REQUIRED",
        "Telegram rich API error (400 Bad Request): Bad Request: can't parse entities",
        "Telegram rich API error (401 Unauthorized): Unauthorized",
    ] {
        assert!(
            !is_media_entry_rejection(err),
            "a refusal about the message body is not repaired by dropping media: {err}"
        );
    }
}

/// The first entry sacrificed is one of the family the error names.
#[test]
fn the_sacrificed_entry_comes_from_the_family_the_error_names() {
    let media = vec![
        document("doc0", "a.pdf"),
        photo("img0"),
        document("doc1", "b.pdf"),
    ];

    let order = sacrifice_order(&media, "Bad Request: IMAGE_PROCESS_FAILED");
    assert_eq!(
        order.first().copied(),
        Some(1),
        "a refused picture must be sacrificed before the documents travelling \
         beside it: {order:?}"
    );

    let order = sacrifice_order(&media, "Bad Request: RICH_MESSAGE_DOCUMENT_INVALID");
    assert_eq!(
        order.first().copied(),
        Some(0),
        "a document rejection must sacrifice a document first: {order:?}"
    );

    // Every index appears exactly once, so a retry can never silently skip an
    // entry that the next attempt would have needed.
    let mut sorted = order.clone();
    sorted.sort_unstable();
    assert_eq!(sorted, vec![0, 1, 2], "the order must be a permutation");
}

// ── the ladder, against a scripted server ────────────────────────────────

/// Serve `statuses.len()` requests in order, capturing each full request
/// (head + body, body bounded by `Content-Length`) and replying with the
/// scripted status. `message_id` is handed out on a success.
async fn serve_script(listener: TcpListener, statuses: Vec<(u16, &'static str)>) -> Vec<Vec<u8>> {
    let mut captured: Vec<Vec<u8>> = Vec::new();
    for (index, (status, description)) in statuses.iter().enumerate() {
        let (mut sock, _) = listener.accept().await.expect("accept");
        let mut buf: Vec<u8> = Vec::new();
        let mut chunk = [0u8; 8192];
        // Read until the head is complete AND the declared body has arrived.
        let request = loop {
            let read = tokio::time::timeout(Duration::from_secs(10), sock.read(&mut chunk)).await;
            let read = match read {
                Ok(Ok(n)) => n,
                Ok(Err(_)) | Err(_) => break buf.clone(),
            };
            if read == 0 {
                break buf.clone();
            }
            buf.extend_from_slice(&chunk[..read]);
            if let Some(head_end) = find_head_end(&buf) {
                let declared = declared_content_length(&buf[..head_end]);
                if buf.len() >= head_end + declared {
                    break buf.clone();
                }
            }
        };
        captured.push(request);

        let body = if *status == 200 {
            format!(r#"{{"ok":true,"result":{{"message_id":{}}}}}"#, 900 + index)
        } else {
            format!(r#"{{"ok":false,"error_code":{status},"description":"{description}"}}"#)
        };
        let resp = format!(
            "HTTP/1.1 {status} {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            if *status == 200 { "OK" } else { "Bad Request" },
            body.len()
        );
        sock.write_all(resp.as_bytes()).await.expect("write");
        sock.flush().await.ok();
    }
    captured
}

fn find_head_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n").map(|p| p + 4)
}

fn declared_content_length(head: &[u8]) -> usize {
    let text = String::from_utf8_lossy(head).to_ascii_lowercase();
    for line in text.split("\r\n") {
        if let Some(rest) = line.strip_prefix("content-length:")
            && let Ok(n) = rest.trim().parse::<usize>()
        {
            return n;
        }
    }
    0
}

/// The identical retry: a refusal that clears on its own costs nothing at all.
#[tokio::test]
async fn a_refused_body_is_retried_identically_before_anything_is_dropped() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let port = listener.local_addr().unwrap().port();
    let server = tokio::spawn(serve_script(
        listener,
        vec![(400, "Bad Request: IMAGE_PROCESS_FAILED"), (200, "")],
    ));

    let media = vec![document("doc0", "a.pdf"), photo("img0")];
    let (id, sacrificed, _receipt, _notes) = send_rich_with_media_target_id(
        &format!("http://127.0.0.1:{port}"),
        "TOKEN",
        4242,
        None,
        None,
        "![a.pdf](tg://document?id=doc0) and ![p](tg://photo?id=img0)",
        &media,
        "test",
        "-",
        // #1291: the ladder's own coverage. `true` keeps the sacrifice repair;
        // `false` is the withhold path, pinned separately below.
        true,
    )
    .await
    .expect("the identical retry must land the same body");

    let captured = tokio::time::timeout(Duration::from_secs(30), server)
        .await
        .expect("the scripted server must see every request")
        .expect("server task");
    assert_eq!(captured.len(), 2, "one refusal, one retry");
    assert!(id > 0, "the retry's own message id is returned");
    // #897 AC-3: the hedge path sacrifices nothing, so it must report nothing
    // — an empty list is what keeps a clean send from firing a false nudge.
    assert!(
        sacrificed.is_empty(),
        "a send that dropped no entry must report no sacrifice: {sacrificed:?}"
    );
    // Nothing was sacrificed: both entries still ride the second request.
    let second = String::from_utf8_lossy(&captured[1]);
    assert!(
        second.contains("attach://doc0") && second.contains("attach://img0"),
        "the identical retry must carry the SAME media array, not a reduced one"
    );
}

/// The sacrifice leg: a structural refusal costs one entry, never the plane.
///
/// The script refuses ONCE and then accepts, which is the measured shape this
/// whole issue is about: one entry is the problem, and the message is fine
/// without it. Refusing twice is a different question — two entries are then
/// implicated and the ladder spends its second sacrifice — so pinning the
/// happy repair here keeps the assertion about the entry that was actually
/// named.
#[tokio::test]
async fn a_document_rejection_costs_one_document_and_not_the_whole_message() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let port = listener.local_addr().unwrap().port();
    let server = tokio::spawn(serve_script(
        listener,
        vec![
            (400, "Bad Request: RICH_MESSAGE_DOCUMENT_INVALID"),
            (200, ""),
        ],
    ));

    let media = vec![
        document("doc0", "a.pdf"),
        document("doc1", "b.pdf"),
        photo("img0"),
    ];
    let (id, sacrificed, _receipt, _notes) = send_rich_with_media_target_id(
        &format!("http://127.0.0.1:{port}"),
        "TOKEN",
        4242,
        None,
        None,
        "![a.pdf](tg://document?id=doc0) ![b.pdf](tg://document?id=doc1) ![p](tg://photo?id=img0)",
        &media,
        "test",
        "-",
        // #1291: the ladder's own coverage — see the note in the retry test.
        true,
    )
    .await
    .expect("a refusal about ONE entry must not sink the message");

    let captured = tokio::time::timeout(Duration::from_secs(30), server)
        .await
        .expect("the scripted server must see every request")
        .expect("server task");
    assert_eq!(captured.len(), 2, "one refusal, one sacrifice");
    assert!(id > 0);
    // #897 AC-1: the entry the ladder dropped must come back with the id,
    // named exactly as the retry log names it. Before #897 this list died at
    // the `tracing::warn!` and the caller saw a plain success.
    assert_eq!(
        sacrificed,
        vec![SacrificedEntry {
            id: "doc0".to_string(),
            name: Some("a.pdf".to_string()),
            kind: MediaKind::Document,
        }],
        "the sacrificed document must be reported with its id, name and family"
    );

    let second = String::from_utf8_lossy(&captured[1]);
    assert!(
        !second.contains("attach://doc0"),
        "the sacrificed document must not ride the retry: {second}"
    );
    assert!(
        second.contains("attach://doc1") && second.contains("attach://img0"),
        "every entry that was NOT implicated must still ride the retry"
    );
    assert!(
        second.contains("tg:document?id=doc0"),
        "the dead reference must be neutralised, or the retry 400s on it (§3.3, #334)"
    );
    assert!(
        second.contains("![b.pdf](tg://document?id=doc1)"),
        "the surviving document's own reference must be left byte-identical"
    );
}

// ── #896: a family the message does not carry is unactionable ────────────

/// The gate itself: the named family must be PRESENT for a sacrifice to test it.
///
/// Measured 2026-11-18T20:41:26.873754Z, chat `-1003936827469` thread `36841`: a
/// document-only reply was refused `RICH_MESSAGE_PHOTO_INVALID`, the ladder
/// sacrificed `doc0 (passive-recall-precision.md)`, and the retry landed
/// `msg=100166` at `len=2828` against the refused `len=2829` — one byte lighter,
/// i.e. the document reference was the only thing removed. The reader got a dead
/// `📄` where the attachment should have been, and Telegram had never named a
/// document at all.
#[test]
fn a_family_the_message_does_not_carry_is_unactionable() {
    let docs_only = vec![document("doc0", "a.pdf"), document("doc1", "b.pdf")];

    assert_eq!(
        unactionable_family(&docs_only, "Bad Request: RICH_MESSAGE_PHOTO_INVALID"),
        Some(MediaKind::Photo),
        "a PHOTO_ refusal on a message with no photo entry names a family that is \
         not here — there is nothing to sacrifice and nothing to learn"
    );
    assert_eq!(
        sacrifice_order(&docs_only, "Bad Request: RICH_MESSAGE_PHOTO_INVALID"),
        Vec::<usize>::new(),
        "an unactionable family must yield an EMPTY order, not a list of innocent \
         documents to burn"
    );

    // The gate must not fire when the named family IS present — that is the
    // #826 repair, and narrowing must not undo it.
    let with_photo = vec![document("doc0", "a.pdf"), photo("img0")];
    assert_eq!(
        unactionable_family(&with_photo, "Bad Request: RICH_MESSAGE_PHOTO_INVALID"),
        None,
        "a photo refusal on a message that HAS a photo is actionable"
    );
    assert_eq!(
        sacrifice_order(&with_photo, "Bad Request: RICH_MESSAGE_PHOTO_INVALID").first(),
        Some(&1),
        "and the photo must still be sacrificed before the document"
    );
}

/// AC-1 + AC-2 (#896): the measured scenario must sacrifice ZERO documents and
/// must not produce a lighter-but-"successful" retry.
///
/// One request is scripted — the refusal. If the ladder sacrifices anything it
/// makes a second request; if it falls through to the HTML dialect the fallback
/// also makes a second request, so the discriminator is not the count but the
/// BODY: a sacrifice retry re-sends the rich markdown with `attach://` parts
/// (minus the burned entry), while the fallback carries no media array at all.
#[tokio::test]
async fn a_photo_refusal_on_a_document_only_reply_sacrifices_nothing() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let port = listener.local_addr().unwrap().port();
    let server = tokio::spawn(serve_script(
        listener,
        vec![(400, "Bad Request: RICH_MESSAGE_PHOTO_INVALID"), (200, "")],
    ));

    let media = vec![document("doc0", "a.pdf"), document("doc1", "b.pdf")];
    let (id, sacrificed, _receipt, _notes) = send_rich_with_media_target_id(
        &format!("http://127.0.0.1:{port}"),
        "TOKEN",
        4242,
        None,
        None,
        "![a.pdf](tg://document?id=doc0) ![b.pdf](tg://document?id=doc1)",
        &media,
        "test",
        "-",
        // #1291: `true` keeps the pre-#1291 rule pinned here — a family the
        // message does not carry falls back to HTML instead of burning an
        // innocent document. The withhold path (`false`) is covered separately.
        true,
    )
    .await
    .expect("the reply must still land — a refusal it cannot repair falls back, it does not fail");

    let captured = tokio::time::timeout(Duration::from_secs(30), server)
        .await
        .expect("the scripted server must see every request")
        .expect("server task");

    assert!(id > 0, "the reply still landed");
    assert_eq!(
        sacrificed,
        Vec::<SacrificedEntry>::new(),
        "AC-1: a PHOTO_ refusal with no photo entry must sacrifice ZERO documents"
    );
    assert!(
        captured.len() >= 2,
        "the refusal and the fallback must both be visible: {}",
        captured.len()
    );
    let second = String::from_utf8_lossy(&captured[1]);
    assert!(
        !second.contains("attach://"),
        "AC-2: the second request must be the HTML fallback, never a retry that \
         drops only a document reference — that retry is the len N → len N-1 shape: {second}"
    );
    assert!(
        !second.to_ascii_lowercase().contains("\"media\""),
        "AC-2: the fallback carries no media array at all — nothing was sacrificed, \
         so no rich retry with a burned entry may exist: {second}"
    );
}

// ── #1291: a refusal the caller WITHHOLDS instead of repairing ────────────
//
// Measured: a reply carrying a mermaid diagram (`diag0`) and a document
// (`doc0`) was refused `400 RICH_MESSAGE_PHOTO_INVALID`; the ladder dropped
// `diag0`, retried, dropped `doc0`, and sent what was left. The reader got a
// mutilated body and the model was told nothing at all.
//
// The model-first rule replaces that. A turn-delivery caller passes
// `allow_sacrifice = false`; the send makes exactly ONE request, sends NOTHING
// in any dialect, and returns a marked error carrying Telegram's own answer so
// the caller can withhold the reply and let the model decide what to repair.
// These tests pin that contract, the diagnostic's shape, the nudge's wording,
// and the bound the correction latch puts on the loop.

/// The read loop `serve_script` uses, extracted so the watcher below shares it.
async fn read_request(sock: &mut tokio::net::TcpStream) -> Vec<u8> {
    let mut buf: Vec<u8> = Vec::new();
    let mut chunk = [0u8; 8192];
    loop {
        let read = tokio::time::timeout(Duration::from_secs(10), sock.read(&mut chunk)).await;
        let read = match read {
            Ok(Ok(n)) => n,
            Ok(Err(_)) | Err(_) => return buf,
        };
        if read == 0 {
            return buf;
        }
        buf.extend_from_slice(&chunk[..read]);
        if let Some(head_end) = find_head_end(&buf) {
            let declared = declared_content_length(&buf[..head_end]);
            if buf.len() >= head_end + declared {
                return buf;
            }
        }
    }
}

/// Serve the scripted answers, then keep listening for a SHORT quiet window and
/// record any request that arrives after the script ran out.
///
/// `serve_script` cannot express "there was no second request": a fixed script
/// ends and a stream that never sends anything looks identical to one that ends
/// early. The extra vector is what makes "exactly one request" assertable.
///
/// The loop is driven by ARRIVALS, not by the script length: a fixed-count
/// accept loop would block forever on a caller that correctly sent fewer
/// requests than the script offered, which is exactly the behaviour the
/// assertions below are checking. Whatever comes past the script is answered
/// anyway (200) so the sender cannot hang — it lands in `extra`, where the
/// caller's assertion fails loudly.
async fn serve_script_then_watch(
    listener: TcpListener,
    script: Vec<(u16, &'static str)>,
    quiet: Duration,
) -> (Vec<Vec<u8>>, Vec<Vec<u8>>) {
    let mut captured: Vec<Vec<u8>> = Vec::new();
    let mut extra: Vec<Vec<u8>> = Vec::new();
    loop {
        let accepted = tokio::time::timeout(quiet, listener.accept()).await;
        let Ok(Ok((mut sock, _))) = accepted else {
            break;
        };
        let request = read_request(&mut sock).await;
        let (status, description, index) = match script.get(captured.len()) {
            Some((status, description)) => {
                let index = captured.len();
                captured.push(request);
                (*status, *description, index)
            }
            None => {
                let index = script.len() + extra.len();
                extra.push(request);
                (200, "", index)
            }
        };
        let body = if status == 200 {
            format!(r#"{{"ok":true,"result":{{"message_id":{}}}}}"#, 900 + index)
        } else {
            format!(r#"{{"ok":false,"error_code":{status},"description":"{description}"}}"#)
        };
        let resp = format!(
            "HTTP/1.1 {status} {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            if status == 200 { "OK" } else { "Bad Request" },
            body.len()
        );
        sock.write_all(resp.as_bytes()).await.expect("write");
        sock.flush().await.ok();
    }
    (captured, extra)
}

/// AC-1 (#1291): the first refusal of a reply the caller chose not to trim
/// sends exactly ONE request and NOTHING to the reader.
///
/// The second scripted answer is (200) on purpose: if a sacrifice retry, the
/// identical hedge or the HTML dialect fallback ran, it would find a working
/// server and land — so the assertions below would fail loudly rather than on a
/// connection error that looks the same as a clean hold.
#[tokio::test]
async fn a_withheld_refusal_makes_exactly_one_request_and_sends_nothing() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let port = listener.local_addr().unwrap().port();
    let server = tokio::spawn(serve_script_then_watch(
        listener,
        vec![(400, "Bad Request: RICH_MESSAGE_PHOTO_INVALID"), (200, "")],
        Duration::from_millis(700),
    ));

    let media = vec![photo("diag0"), document("doc0", "q3-report.pdf")];
    let body = "Here is the flow\n\n![flow](tg://photo?id=diag0)\n\n\
                ![q3-report.pdf](tg://document?id=doc0)\n\n\
                [SVG view](https://mermaid.ink/svg/abc123?type=png)";
    let outcome = send_rich_with_media_target_id(
        &format!("http://127.0.0.1:{port}"),
        "TOKEN",
        4242,
        None,
        None,
        body,
        &media,
        "test",
        "-",
        // #1291: the turn-delivery path withholds instead of sacrificing.
        false,
    )
    .await;

    let (captured, extra) = tokio::time::timeout(Duration::from_secs(30), server)
        .await
        .expect("the scripted server must finish")
        .expect("server task");

    assert_eq!(
        captured.len(),
        1,
        "a withheld refusal makes exactly one request"
    );
    assert!(
        extra.is_empty(),
        "NOTHING may follow a withheld refusal — no identical retry, no sacrifice, \
         no HTML fallback — but {} request(s) arrived after it: {}",
        extra.len(),
        extra
            .iter()
            .map(|r| String::from_utf8_lossy(r).to_string())
            .collect::<Vec<_>>()
            .join(" || ")
    );

    let err = outcome.expect_err("a withheld refusal is an error, not a landed send");
    let rendered = format!("{err:#}");
    assert!(
        is_repairable_refusal(&rendered),
        "the error must carry the #1291 marker so the caller withholds: {rendered}"
    );
    let detail = repairable_refusal_detail_of(&rendered)
        .expect("the marker must yield a detail for the model");
    assert!(
        detail.contains("RICH_MESSAGE_PHOTO_INVALID"),
        "the detail must quote Telegram's own error: {detail}"
    );
}

/// The empty-array refusal (#1291 review): `RICH_MESSAGE_PHOTO_NO_MEDIA_FOUND`
/// happens PRECISELY when the media array is empty — the body still carries a
/// `tg://photo?id=…` reference nothing can answer. That leg used to bypass the
/// repair policy entirely (`is_media_entry_rejection && !media.is_empty()`), so
/// the refusal escaped into the HTML dialect. It must withhold on one request.
#[tokio::test]
async fn a_withheld_refusal_on_an_empty_array_makes_exactly_one_request() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let port = listener.local_addr().unwrap().port();
    let server = tokio::spawn(serve_script_then_watch(
        listener,
        vec![
            (400, "Bad Request: RICH_MESSAGE_PHOTO_NO_MEDIA_FOUND"),
            (200, ""),
        ],
        Duration::from_millis(700),
    ));

    // No media array at all, but the body still references a photo.
    let outcome = send_rich_with_media_target_id(
        &format!("http://127.0.0.1:{port}"),
        "TOKEN",
        4242,
        None,
        None,
        "Here is the flow\n\n![flow](tg://photo?id=ghost0)\n\n[SVG view](https://mermaid.ink/svg/abc123)",
        &[],
        "test",
        "-",
        false,
    )
    .await;

    let (captured, extra) = tokio::time::timeout(Duration::from_secs(30), server)
        .await
        .expect("the scripted server must finish")
        .expect("server task");
    assert_eq!(
        captured.len(),
        1,
        "an empty-array refusal must make exactly one request"
    );
    assert!(
        extra.is_empty(),
        "NO HTML dialect fallback may follow an empty-array refusal, but {} request(s) arrived",
        extra.len()
    );

    let err = outcome.expect_err("an empty-array refusal must withhold, not land");
    let detail = withheld_refusal_detail(&err)
        .expect("an empty-array media refusal must be a TYPED withheld refusal");
    assert!(
        detail.contains("RICH_MESSAGE_PHOTO_NO_MEDIA_FOUND"),
        "the detail must quote Telegram's error: {detail}"
    );
    assert!(
        detail.contains("https://mermaid.ink/svg/abc123"),
        "the working SVG link must survive into the correction context: {detail}"
    );
}

/// #1291 review: a `NO_MEDIA_FOUND` refusal must NOT trigger delivery's own
/// renderer-flake companion retry. The diagnostic QUOTES Telegram's error, so
/// the same string sits inside it — `is_no_media_found` has to see the refusal
/// first, or a withheld reply would be sent TWICE before the model sees it.
#[test]
fn a_withheld_refusal_is_never_a_no_media_found_flake() {
    use crate::channels::telegram::delivery::is_no_media_found;

    let media = vec![photo("diag0")];
    let refusal = withheld_refusal(
        &media,
        "![flow](tg://photo?id=diag0)",
        "Telegram rich API error (400): Bad Request: RICH_MESSAGE_PHOTO_NO_MEDIA_FOUND",
    );
    let err: anyhow::Error = refusal.into();
    assert!(
        withheld_refusal_detail(&err).is_some(),
        "the error must be recognisable as a withheld refusal"
    );
    assert!(
        !is_no_media_found(&err),
        "a withheld refusal must never be mistaken for a renderer flake"
    );

    // The same failure WITHOUT the marker is still the flake it always was.
    let plain = anyhow::anyhow!(
        "Telegram rich API error (400): Bad Request: RICH_MESSAGE_PHOTO_NO_MEDIA_FOUND"
    );
    assert!(
        is_no_media_found(&plain),
        "an ordinary NO_MEDIA_FOUND failure keeps its companion retry"
    );
}

/// #1291 review: the LOG line gets a classification, never the detail. The
/// detail quotes the part NAME (user content) and the SVG link (which encodes
/// the diagram's text), so a log line that printed it would leak both.
#[test]
fn the_refusal_log_summary_carries_a_classification_and_no_part_names() {
    let media = vec![photo("diag0"), document("doc0", "quarterly-secret.pdf")];
    let refusal = withheld_refusal(
        &media,
        "![flow](tg://photo?id=diag0) ![q3](tg://document?id=doc0) \
         [SVG view](https://mermaid.ink/svg/SECRETSVGPAYLOAD?type=png)",
        "Telegram rich API error (400): Bad Request: RICH_MESSAGE_PHOTO_INVALID",
    );
    let summary = refusal.summary();
    assert!(
        summary.contains("family=photo"),
        "the summary names the family: {summary}"
    );
    assert!(
        summary.contains("entries=2"),
        "the summary counts the carried entries: {summary}"
    );
    for banned in [
        "quarterly-secret.pdf",
        "doc0",
        "diag0",
        "SECRETSVGPAYLOAD",
        "mermaid.ink",
    ] {
        assert!(
            !summary.contains(banned),
            "the LOG summary must not carry {banned:?}: {summary}"
        );
    }
    assert!(
        refusal.detail().contains("quarterly-secret.pdf"),
        "the MODEL detail still names the attachment"
    );
}

/// The `IMAGE_PROCESS_FAILED` hedge is a repair, so a withholding caller must
/// not spend it either — one refusal, one request.
#[tokio::test]
async fn a_withheld_refusal_never_spends_the_identical_retry_hedge() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let port = listener.local_addr().unwrap().port();
    let server = tokio::spawn(serve_script_then_watch(
        listener,
        vec![(400, "Bad Request: IMAGE_PROCESS_FAILED"), (200, "")],
        Duration::from_millis(700),
    ));

    let media = vec![photo("img0")];
    let outcome = send_rich_with_media_target_id(
        &format!("http://127.0.0.1:{port}"),
        "TOKEN",
        4242,
        None,
        None,
        "![p](tg://photo?id=img0)",
        &media,
        "test",
        "-",
        false,
    )
    .await;

    let (captured, extra) = tokio::time::timeout(Duration::from_secs(30), server)
        .await
        .expect("the scripted server must finish")
        .expect("server task");
    assert_eq!(captured.len(), 1, "one refusal, one request");
    assert!(
        extra.is_empty(),
        "the IMAGE_PROCESS_FAILED hedge must not fire for a withholding caller"
    );
    let err = outcome.expect_err("a withheld refusal must stay an error");
    assert!(
        withheld_refusal_detail(&err).is_some(),
        "and it must stay a TYPED withheld refusal: {err:#}"
    );
}

/// AC-2 + AC-3 (#1291): the diagnostic the model receives.
///
/// It names the entries the reply carried AND the candidates the ladder WOULD
/// have dropped, most likely first — but calls them CANDIDATES, because
/// Telegram names a family and never an index. It keeps the working
/// `mermaid.ink/svg/` link, and it quotes NO reply prose: a refusal diagnostic
/// is a system message and must never smuggle the reader's content into one.
#[test]
fn the_refusal_diagnostic_names_candidates_keeps_the_svg_link_and_quotes_no_prose() {
    let media = vec![photo("diag0"), document("doc0", "q3-report.pdf")];
    let order = sacrifice_order(&media, "Bad Request: RICH_MESSAGE_DOCUMENT_INVALID");
    let body = "SECRET-REPLY-PROSE \
                ![flow](tg://photo?id=diag0) \
                ![q3-report.pdf](tg://document?id=doc0) \
                [SVG view](https://mermaid.ink/svg/abc123?type=png)";
    let detail = repairable_refusal_detail(
        &media,
        body,
        "Bad Request: RICH_MESSAGE_DOCUMENT_INVALID",
        &order,
    );

    assert!(
        detail.contains("candidate") || detail.contains("Candidate"),
        "the diagnostic must call the entries candidates: {detail}"
    );
    assert!(
        detail.contains("NOT known") || detail.contains("not known"),
        "the diagnostic must say the offender is NOT confirmed: {detail}"
    );
    assert!(
        detail.contains("doc0") && detail.contains("q3-report.pdf"),
        "the candidate document must be named by id and part name: {detail}"
    );
    assert!(
        detail.contains("https://mermaid.ink/svg/abc123"),
        "the working SVG link must travel into the correction context: {detail}"
    );
    assert!(
        detail.contains("NOTHING was sent"),
        "the diagnostic must say nothing reached the reader: {detail}"
    );
    assert!(
        !detail.contains("SECRET-REPLY-PROSE"),
        "no reply prose may ride the diagnostic: {detail}"
    );
}

/// A marked error carries the detail; an unmarked one is an ordinary failure.
/// A caller distinguishes "withhold" from "fall back" on this one call.
#[test]
fn only_a_marked_error_is_a_withheld_refusal() {
    for plain in [
        "Telegram rich API error (500 Internal Server Error): upstream died",
        "Telegram rich API error (400 Bad Request): can't parse entities",
        "connection reset by peer",
    ] {
        assert!(
            repairable_refusal_detail_of(plain).is_none(),
            "an unmarked error must keep its existing fallback: {plain}"
        );
        assert!(!is_repairable_refusal(plain), "unmarked: {plain}");
    }

    let marked = format!("{RICH_MEDIA_REFUSAL_REPAIRABLE}Telegram refused the rich message: x");
    assert!(is_repairable_refusal(&marked));
    assert_eq!(
        repairable_refusal_detail_of(&marked),
        Some("Telegram refused the rich message: x".to_string()),
        "the marker must be stripped from the detail the model reads"
    );
}

/// The correction nudge: the CHANNEL refused (not the model's markdown), the
/// reader saw nothing, the entries are candidates, the SVG link must be kept,
/// and an identical re-emit is forbidden.
#[test]
fn the_correction_nudge_blames_the_channel_and_keeps_the_svg_link() {
    let nudge = crate::brain::agent::service::nudge::rich_media_refusal_nudge(
        "Telegram refused the rich message: Bad Request: RICH_MESSAGE_PHOTO_INVALID. \
         Refusal family: photo. Attachments the reply carried: [diag0, doc0 (q3-report.pdf)]. \
         Working SVG link(s) the body already carries: [https://mermaid.ink/svg/abc123].",
    );
    assert!(
        nudge.contains("CHANNEL"),
        "the model must be told the CHANNEL refused: {nudge}"
    );
    assert!(
        nudge.contains("NOT the problem"),
        "the nudge must clear the model's markdown of blame: {nudge}"
    );
    assert!(
        nudge.contains("NOTHING was shown") || nudge.contains("NOTHING was sent"),
        "the model must know the reader saw nothing: {nudge}"
    );
    assert!(
        nudge.contains("CANDIDATES"),
        "the nudge must call the entries candidates: {nudge}"
    );
    assert!(
        nudge.contains("mermaid.ink"),
        "the nudge must tell the model to keep the working SVG link: {nudge}"
    );
    assert!(
        nudge.contains("Do not re-emit the identical reply"),
        "the nudge must forbid the identical retry that would refuse again: {nudge}"
    );
    assert!(
        nudge.contains("RICH_MESSAGE_PHOTO_INVALID"),
        "the nudge must quote Telegram's answer verbatim: {nudge}"
    );
}

/// #1292: the retry budget is SPENT after [`TELEGRAM_MEDIA_CORRECTION_BUDGET`]
/// refusals in one exchange — and the last refusal no longer withholds into
/// silence: it answers [`WithholdOutcome::BudgetExhausted`], which is the
/// signal the delivery arms use to send the reply DEGRADED.
///
/// The scripted server answers (400) to every leg: a retry, a sacrifice or an
/// HTML fallback inside the api call would find the same refusal, and
/// `captured.len()` measures the hold rather than a transport error.
#[tokio::test]
async fn a_withheld_refusal_queues_corrections_until_the_budget_is_spent() {
    use crate::channels::telegram::TelegramState;
    use crate::channels::telegram::delivery::WithholdOutcome;
    use crate::channels::telegram::delivery::withhold_refused_rich_reply;
    use crate::channels::telegram::state::TELEGRAM_MEDIA_CORRECTION_BUDGET;
    use std::sync::Arc;

    let state = Arc::new(TelegramState::new());
    let sid = uuid::Uuid::new_v4();
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let port = listener.local_addr().unwrap().port();
    let legs = TELEGRAM_MEDIA_CORRECTION_BUDGET as usize + 1;
    let server = tokio::spawn(serve_script_then_watch(
        listener,
        vec![(400, "Bad Request: RICH_MESSAGE_PHOTO_INVALID"); legs],
        Duration::from_millis(700),
    ));

    let media = vec![photo("diag0")];
    let mut queued_outcomes = 0;
    let mut exhausted = 0;
    for _ in 0..legs {
        let outcome = send_rich_with_media_target_id(
            &format!("http://127.0.0.1:{port}"),
            "TOKEN",
            4242,
            None,
            None,
            "Here is the flow\n\n![flow](tg://photo?id=diag0)",
            &media,
            "test",
            "-",
            false,
        )
        .await;
        let err = outcome.expect_err("every refusal in this exchange must withhold");
        let detail = withheld_refusal_detail(&err)
            .unwrap_or_else(|| panic!("each leg must be a TYPED withheld refusal"));
        match withhold_refused_rich_reply(&state, sid, &detail) {
            WithholdOutcome::CorrectionQueued => queued_outcomes += 1,
            WithholdOutcome::BudgetExhausted => exhausted += 1,
        }
    }

    let (captured, extra) = tokio::time::timeout(Duration::from_secs(30), server)
        .await
        .expect("the scripted server must finish")
        .expect("server task");
    assert_eq!(
        captured.len(),
        legs,
        "one request per refusal — no retry, no sacrifice, no HTML fallback"
    );
    assert!(
        extra.is_empty(),
        "an exhausted budget must not open a fallback leg inside the api call: {} late request(s)",
        extra.len()
    );
    assert_eq!(
        queued_outcomes, TELEGRAM_MEDIA_CORRECTION_BUDGET as usize,
        "the budget buys MORE THAN ONE correction per exchange (#1292)"
    );
    assert_eq!(
        exhausted, 1,
        "and the first refusal past the budget is the one that must DEGRADE"
    );
    assert_eq!(
        state.drain_queued_items(sid).len(),
        TELEGRAM_MEDIA_CORRECTION_BUDGET as usize,
        "exactly the budget's worth of corrections was queued"
    );
}

// ── the correction budget: N corrections per exchange, then DEGRADE ────────

mod correction_latch {
    use crate::channels::telegram::TelegramState;
    use crate::channels::telegram::delivery::{WithholdOutcome, withhold_refused_rich_reply};
    use crate::channels::telegram::state::{QueuedOrigin, TELEGRAM_MEDIA_CORRECTION_BUDGET};
    use std::sync::Arc;
    use uuid::Uuid;

    /// #1292: the bound is the budget — the first
    /// [`TELEGRAM_MEDIA_CORRECTION_BUDGET`] withheld refusals in one exchange
    /// each buy a correction turn, and the next one answers
    /// `BudgetExhausted` (the caller DEGRADES instead of withholding into
    /// silence). The correction turn delivers through this same path, so an
    /// unbounded budget would chain synthetic turns forever.
    #[test]
    fn a_withheld_refusal_queues_the_budget_then_answers_degrade() {
        let state = Arc::new(TelegramState::new());
        let sid = Uuid::new_v4();

        for attempt in 0..TELEGRAM_MEDIA_CORRECTION_BUDGET {
            assert_eq!(
                withhold_refused_rich_reply(&state, sid, "Telegram refused the rich message: x"),
                WithholdOutcome::CorrectionQueued,
                "refusal {attempt} is still inside the budget and must queue a correction"
            );
        }
        for _ in 0..3 {
            assert_eq!(
                withhold_refused_rich_reply(&state, sid, "Telegram refused the rich message: x"),
                WithholdOutcome::BudgetExhausted,
                "past the budget every refusal must signal DEGRADE, never silence"
            );
        }

        let queued = state.drain_queued_items(sid);
        assert_eq!(
            queued.len(),
            TELEGRAM_MEDIA_CORRECTION_BUDGET as usize,
            "exactly the budget's worth of corrections may be queued"
        );
        assert_eq!(
            queued[0].origin,
            QueuedOrigin::DetachedWork,
            "the correction must ride the detached-work rail so the resumed turn \
             runs a full tool loop"
        );
        assert!(
            queued[0]
                .msg
                .context_text
                .contains("Telegram refused the rich message"),
            "the model reads the channel's diagnostic: {}",
            queued[0].msg.context_text
        );
    }

    /// The queued entry's display label reaches session history and push chrome,
    /// so it must NOT announce the refusal — the reader is meant to see only the
    /// corrected reply.
    #[test]
    fn the_queued_correction_does_not_announce_the_refusal_in_the_chat() {
        let state = Arc::new(TelegramState::new());
        let sid = Uuid::new_v4();
        assert_eq!(
            withhold_refused_rich_reply(&state, sid, "detail"),
            WithholdOutcome::CorrectionQueued
        );

        let queued = state.drain_queued_items(sid);
        let label = &queued[0].msg.display_text;
        let lower = label.to_lowercase();
        for banned in [
            "refused", "refusal", "withheld", "error", "rejected", "failed", "telegram",
        ] {
            assert!(
                !lower.contains(banned),
                "the queued display label must stay neutral (contains {banned:?}): {label}"
            );
        }
        assert!(
            !label.trim().is_empty(),
            "the label must still read as honest progress, not be empty"
        );
    }

    /// The budget re-arms on the user's next message (handler.rs), so a later
    /// exchange is never starved by an earlier refusal.
    #[test]
    fn the_users_next_message_re_arms_the_correction_budget() {
        let state = Arc::new(TelegramState::new());
        let sid = Uuid::new_v4();

        for _ in 0..TELEGRAM_MEDIA_CORRECTION_BUDGET {
            assert_eq!(
                withhold_refused_rich_reply(&state, sid, "detail"),
                WithholdOutcome::CorrectionQueued
            );
        }
        assert_eq!(
            withhold_refused_rich_reply(&state, sid, "detail"),
            WithholdOutcome::BudgetExhausted
        );

        state.clear_image_reentry(sid);
        assert_eq!(
            withhold_refused_rich_reply(&state, sid, "detail"),
            WithholdOutcome::CorrectionQueued,
            "a fresh exchange must be able to buy its own correction"
        );
    }

    /// #1292: the budget is PER EXCHANGE — one session spending its budget
    /// must not starve another.
    #[test]
    fn the_budget_is_scoped_per_session() {
        let state = Arc::new(TelegramState::new());
        let (a, b) = (Uuid::new_v4(), Uuid::new_v4());

        for _ in 0..TELEGRAM_MEDIA_CORRECTION_BUDGET {
            assert_eq!(
                withhold_refused_rich_reply(&state, a, "detail"),
                WithholdOutcome::CorrectionQueued
            );
        }
        assert_eq!(
            withhold_refused_rich_reply(&state, a, "detail"),
            WithholdOutcome::BudgetExhausted
        );
        assert_eq!(
            withhold_refused_rich_reply(&state, b, "detail"),
            WithholdOutcome::CorrectionQueued,
            "another session's exchange keeps its own budget"
        );
    }
}

// ── #1292: the DEGRADED body that replaces the exhausted silence ───────────

mod degraded_body {
    use crate::channels::telegram::rich::mermaid::svg_link_md;
    use crate::channels::telegram::rich::mermaid::{
        MediaEntry, MediaKind, degrade_media_refs, degraded_media_note,
    };

    fn photo(id: &str) -> MediaEntry {
        MediaEntry {
            id: id.to_string(),
            url: None,
            bytes: None,
            kind: MediaKind::Photo,
            name: None,
        }
    }

    fn document(id: &str, name: &str) -> MediaEntry {
        MediaEntry {
            id: id.to_string(),
            url: None,
            bytes: None,
            kind: MediaKind::Document,
            name: Some(name.to_string()),
        }
    }

    /// The note names the media FAMILY the reader lost and the part name when
    /// there is one — a note that said only "attachment" would be the same
    /// silence in prose form.
    #[test]
    fn the_note_names_the_family_and_the_part() {
        let doc = document("doc0", "q3-report.pdf");
        assert_eq!(
            degraded_media_note(Some(&doc), "doc0"),
            "⚠️ File not attached — the channel could not deliver it: q3-report.pdf"
        );
        let clip = MediaEntry {
            id: "vid0".to_string(),
            url: None,
            bytes: None,
            kind: MediaKind::Video,
            name: None,
        };
        assert_eq!(
            degraded_media_note(Some(&clip), "vid0"),
            "⚠️ Video not attached — the channel could not deliver it: vid0"
        );
        // A mermaid render's own id means nothing to a reader, and the SVG
        // hatch link beside it survives, so the note names the DIAGRAM.
        let diag = photo("diag0");
        assert_eq!(
            degraded_media_note(Some(&diag), "diag0"),
            "⚠️ Diagram not attached — the channel could not deliver it: the rendered diagram"
        );
        // A reference with no entry in the array still degrades — leaving it
        // behind would be the very reference the array cannot answer.
        assert_eq!(
            degraded_media_note(None, "img7"),
            "⚠️ Attachment not attached — the channel could not deliver it: img7"
        );
    }

    /// The degraded body carries NO managed reference at all (that is what makes
    /// it deliverable with an empty media array) and keeps the prose intact.
    #[test]
    fn every_managed_reference_is_replaced_but_the_prose_survives() {
        let media = vec![photo("diag0"), document("doc0", "q3-report.pdf")];
        let body = "Here is the flow:\n\n\
                    ![flow](tg://photo?id=diag0)\n\n\
                    The steps are sequenced by the queue.\n\n\
                    See ![report](tg://document?id=doc0)\n";
        let degraded = degrade_media_refs(body, &media);

        for prefix in [
            "tg://photo",
            "tg://document",
            "tg://video",
            "tg://audio",
            "attach://",
        ] {
            assert!(
                !degraded.contains(prefix),
                "no managed reference may survive the degrade ({prefix}): {degraded}"
            );
        }
        assert!(
            degraded.contains("Here is the flow:"),
            "the prose must survive byte-intact: {degraded}"
        );
        assert!(
            degraded.contains("The steps are sequenced by the queue."),
            "a table or paragraph between the attachments must survive: {degraded}"
        );
        assert!(
            degraded.contains("⚠️ Diagram not attached"),
            "the diagram's note must take the embed's place: {degraded}"
        );
        assert!(
            degraded
                .contains("⚠️ File not attached — the channel could not deliver it: q3-report.pdf"),
            "the document's note must name the part: {degraded}"
        );
        // The `![alt](…)` scaffolding must not be left dangling around a note.
        assert!(
            !degraded.contains("![flow]") && !degraded.contains("![report]"),
            "the whole embed span is replaced, not half of it: {degraded}"
        );
    }

    /// The OWNER-visible promise of #1292: the reply the reader receives keeps
    /// every working `mermaid.ink/svg/…` link. It is a plain markdown LINK, not
    /// an embed, so the degrade must leave it byte-intact.
    #[test]
    fn the_working_svg_link_survives_the_degrade() {
        let style =
            crate::channels::telegram::rich::mermaid::MermaidStyle::from_values("auto", "auto");
        let source = "graph TD\n  A[one] --> B[two]";
        let link = svg_link_md(&style, source);
        assert!(
            link.contains("https://mermaid.ink/svg/"),
            "the fixture must carry the real hatch link: {link}"
        );
        let body = format!("![diagram](tg://photo?id=diag0){link}after the diagram");
        let degraded = degrade_media_refs(&body, &[photo("diag0")]);

        assert!(
            degraded.contains("https://mermaid.ink/svg/"),
            "the working SVG link must survive the degrade: {degraded}"
        );
        assert!(
            degraded.contains("after the diagram"),
            "and the prose after it: {degraded}"
        );
        assert!(
            !degraded.contains("tg://photo"),
            "while the refused embed goes: {degraded}"
        );
    }

    /// A bare `attach://<id>` reference (the bytes path's form) is degraded too,
    /// and re-running the rewrite is a no-op — the note it wrote carries no
    /// prefix the scan would match again.
    #[test]
    fn the_bytes_path_reference_degrades_and_the_rewrite_is_idempotent() {
        let media = vec![photo("img0")];
        let body = "Attached: ![pic](attach://img0) done.";
        let once = degrade_media_refs(body, &media);
        assert!(
            !once.contains("attach://"),
            "the attach:// reference must be replaced: {once}"
        );
        assert!(
            once.contains("⚠️ Image not attached — the channel could not deliver it: img0"),
            "with the honest note in its place: {once}"
        );
        assert_eq!(
            degrade_media_refs(&once, &media),
            once,
            "a second pass must be a no-op, or a retried degrade would nest notes"
        );
    }

    /// Text with no managed reference is returned unchanged — the degrade is not
    /// a rewriter of ordinary replies.
    #[test]
    fn an_ordinary_reply_is_untouched() {
        let body = "Plain answer, a [link](https://example.com) and a `tg://` mention in code.";
        assert_eq!(
            degrade_media_refs(body, &[]),
            body,
            "nothing managed means nothing rewritten"
        );
    }
}
