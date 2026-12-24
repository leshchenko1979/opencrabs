//! Tool evidence: a tool result's full body is reachable after the turn (#1300).
//!
//! The persisted ledger entry keeps 2 000 chars of a result, so anything
//! longer used to be gone the moment the turn ended — its only copy was the
//! in-turn 16 KB preview rewrite, which fires far above the persistence cap
//! and whose path no ledger entry pointed at. These tests pin the three pieces
//! of the fix: the summary + spill pair, the spill file's bytes, and the `p`
//! key that carries the path in the ledger (and its absence when nothing
//! spilled, so an unspilled entry keeps the pre-#1300 shape).

use uuid::Uuid;

use crate::brain::agent::service::tool_loop::{
    LEDGER_OUTPUT_CAP_CHARS, TOOL_OUTPUT_DIR, ledger_entry_json, process_tool_results_capping,
    summarize_tool_output, tool_output_dir,
};
use crate::brain::provider::ContentBlock;
use crate::config::profile::with_home_override_async;

/// A body of plain ASCII lines, `lines` long, so the head/tail preview path
/// (which needs more than `PREVIEW_HEAD_LINES + PREVIEW_TAIL_LINES` lines) is
/// the one under test.
fn body_of(lines: usize, line_len: usize) -> String {
    (0..lines)
        .map(|i| format!("{:0width$}", i, width = line_len))
        .collect::<Vec<_>>()
        .join("\n")
}

/// (i) A body past the cap yields a summary of exactly the cap's length and a
/// spill path under the spill dir whose file holds the raw body.
#[tokio::test]
async fn a_long_body_is_cut_to_the_cap_and_spilled_in_full() {
    let home = tempfile::tempdir().expect("tempdir");
    with_home_override_async(home.path().to_path_buf(), async {
        let sid = Uuid::new_v4();
        let raw = body_of(120, 100); // 12 000 chars, over the 2 000 cap
        assert!(raw.chars().count() > LEDGER_OUTPUT_CAP_CHARS);

        let (summary, spill) = summarize_tool_output(sid, "call_long", &raw).await;

        assert_eq!(
            summary.chars().count(),
            LEDGER_OUTPUT_CAP_CHARS,
            "the persisted summary is exactly the persistence cap"
        );
        let path = spill.expect("a body past the cap spills");
        assert!(
            std::path::Path::new(&path).starts_with(tool_output_dir()),
            "the spill lands in the spill dir, got {path}"
        );
        let name = std::path::Path::new(&path)
            .file_name()
            .unwrap()
            .to_string_lossy()
            .to_string();
        let expected_prefix = format!("session_{sid}_");
        assert!(
            name.starts_with(expected_prefix.as_str()),
            "the filename keys on the session, got {name}"
        );
        assert_eq!(
            std::fs::read_to_string(&path).expect("spill file readable"),
            raw,
            "the spilled file is the RAW body, byte for byte"
        );
    })
    .await;
}

/// (ii) A body inside the cap spills nothing and creates no file.
#[tokio::test]
async fn a_short_body_spills_nothing() {
    let home = tempfile::tempdir().expect("tempdir");
    with_home_override_async(home.path().to_path_buf(), async {
        let sid = Uuid::new_v4();
        let raw = body_of(10, 100); // 1 000 chars, under the cap

        let (summary, spill) = summarize_tool_output(sid, "call_short", &raw).await;

        assert_eq!(summary, raw, "an under-cap body is kept verbatim");
        assert!(spill.is_none(), "an under-cap body writes nothing");
        let expected = tool_output_dir().join(format!("session_{sid}_call_short.log"));
        assert!(
            !expected.exists(),
            "no file may exist for an unspilled call: {}",
            expected.display()
        );
    })
    .await;
}

/// (iii) The 16 KB in-turn preview rewrite still leaves its head/tail preview,
/// still names the path in its notice, and the file it names is on disk.
#[tokio::test]
async fn the_inline_preview_still_names_a_file_that_exists() {
    let home = tempfile::tempdir().expect("tempdir");
    with_home_override_async(home.path().to_path_buf(), async {
        let sid = Uuid::new_v4();
        // 200 lines × 100 chars = 20 000 bytes, past the 16 000-byte trigger.
        let raw = body_of(200, 100);
        let mut blocks = vec![ContentBlock::ToolResult {
            tool_use_id: "call_preview".to_string(),
            content: raw.clone(),
            is_error: Some(false),
        }];

        process_tool_results_capping(sid, &mut blocks).await;

        let ContentBlock::ToolResult { content, .. } = &blocks[0] else {
            panic!("the block stays a ToolResult");
        };
        assert!(
            content.contains("lines omitted"),
            "the head/tail preview is still there: {content}"
        );
        let notice_at = content
            .find("Full output saved to: ")
            .expect("the notice names the spill path");
        let tail = &content[notice_at + "Full output saved to: ".len()..];
        let path = tail.lines().next().expect("path on its own line");
        assert_eq!(
            std::fs::read_to_string(path).expect("the named file exists"),
            raw,
            "the notice names a file holding the full body"
        );
    })
    .await;
}

/// (iv) `p` rides the ledger entry only when a spill happened, so an
/// unspilled entry stays byte-identical to the pre-#1300 shape.
#[test]
fn the_spill_path_is_an_optional_key_and_never_null() {
    let spilled = ledger_entry_json("bash: ls", true, "out", Some("/tmp/x"));
    assert_eq!(spilled["d"], "bash: ls");
    assert_eq!(spilled["s"], true);
    assert_eq!(spilled["o"], "out");
    assert_eq!(spilled["p"], "/tmp/x");

    let unspilled = ledger_entry_json("bash: ls", false, "out", None);
    assert!(
        unspilled.get("p").is_none(),
        "no p key at all when nothing spilled: {unspilled}"
    );
    assert!(!unspilled.to_string().contains("null"));
    // Byte-identical to the pre-#1300 entry the tool loop built inline, so an
    // unspilled ledger is the same bytes it always was.
    let pre_1300 = serde_json::json!({"d": "bash: ls", "s": false, "o": "out"});
    assert_eq!(unspilled.to_string(), pre_1300.to_string());
}

/// The spill dir the tests write into is the one `tool_output_dir()` resolves
/// to under a test home override, not the host-shared production path — the
/// same contract `temp_file_retention_test` pins for the sweep (#930).
#[test]
fn the_ledger_spill_dir_is_the_override_not_the_host_path() {
    let home = tempfile::tempdir().expect("tempdir");
    let resolved =
        crate::config::profile::with_home_override(home.path().to_path_buf(), || tool_output_dir());
    assert_eq!(resolved, home.path().join("spill").join("tool_output"));
    assert_ne!(resolved.display().to_string(), TOOL_OUTPUT_DIR);
}
