//! Per-line clamp and output-byte budget for `read_file` (#986).
//!
//! Without these, a minified one-line bundle or a large default read lands in
//! context whole. Every clamp and every budget stop must announce itself and
//! name the exact resume offset, per the Command Code read_file audit
//! (surfaced by adi805).

use crate::brain::tools::read::{ReadTool, TRUNCATION_NOTICE_FENCE};
use crate::brain::tools::{Tool, ToolExecutionContext};
use std::io::{BufWriter, Write};
use uuid::Uuid;

async fn read(json: serde_json::Value) -> crate::brain::tools::ToolResult {
    let tool = ReadTool;
    let ctx = ToolExecutionContext::new(Uuid::new_v4());
    tool.execute(json, &ctx).await.unwrap()
}

/// The FILE PAYLOAD of a body, without the tool-owned trailing notice (#1356).
///
/// The 128 KB budget bounds file bytes; the notice is prose ABOUT the read and
/// is appended after the payload, so the budget invariant is asserted on what
/// remains once the notice is cut.
fn payload(output: &str) -> &str {
    let cut = output.find(TRUNCATION_NOTICE_FENCE).unwrap_or(output.len());
    output[..cut].trim_end()
}

#[tokio::test]
async fn long_line_is_clamped_with_original_length_announced() {
    let mut f = tempfile::Builder::new().suffix(".js").tempfile().unwrap();
    let long_line = "x".repeat(5_000);
    writeln!(f, "short line\n{long_line}\ntail").unwrap();
    f.flush().unwrap();

    let result = read(serde_json::json!({ "path": f.path().to_str().unwrap() })).await;
    assert!(result.success);
    assert!(
        result
            .output
            .contains("[line truncated: 5000 chars total, showing first 2000]"),
        "clamped line must announce its original length; got: {}",
        &result.output[..result.output.len().min(300)]
    );
    // The tail line survives: clamping is per-line, not whole-file.
    assert!(result.output.contains("tail"));
}

#[tokio::test]
async fn default_read_stops_at_output_budget_with_resume_offset() {
    // ~200 KB of short lines, under the 10 MB large-file threshold, no range:
    // exercises the whole-file budget path.
    let mut f = tempfile::Builder::new().suffix(".log").tempfile().unwrap();
    let total = 4_000usize;
    {
        // Buffered: one writeln! per line straight at the file is one write
        // syscall per line (#1534).
        let mut w = BufWriter::new(f.as_file_mut());
        for i in 0..total {
            writeln!(w, "log entry {i:0>40}").unwrap();
        }
        w.flush().unwrap();
    }

    let result = read(serde_json::json!({ "path": f.path().to_str().unwrap() })).await;
    assert!(result.success);
    let warning = result
        .metadata
        .get("warning")
        .expect("budget-truncated read must carry a warning");
    assert!(
        warning.contains("128 KB output budget"),
        "warning: {warning}"
    );
    assert!(warning.contains("4000 total lines"), "warning: {warning}");
    assert!(
        payload(&result.output).len() <= 128 * 1024,
        "budget must bound emitted bytes"
    );
    let resume = warning
        .split("start_line=")
        .nth(1)
        .and_then(|s| s.split(' ').next())
        .and_then(|s| s.parse::<usize>().ok())
        .expect("warning must carry a numeric resume offset");
    let emitted = payload(&result.output).lines().count();
    assert_eq!(
        resume, emitted,
        "resume offset must equal the first unread line"
    );
    assert!(emitted < total, "budget must stop before the file ends");
}

#[tokio::test]
async fn explicit_range_bypasses_budget_but_never_the_clamp() {
    // Same ~200 KB file, read with an explicit range: the budget must not
    // fire, while the per-line clamp still applies.
    let mut f = tempfile::Builder::new().suffix(".log").tempfile().unwrap();
    let total = 4_000usize;
    {
        let mut w = BufWriter::new(f.as_file_mut());
        for i in 0..total {
            writeln!(w, "log entry {i:0>40}").unwrap();
        }
        writeln!(w, "{}", "y".repeat(5_000)).unwrap(); // one long line at the end
        w.flush().unwrap();
    }

    let result = read(serde_json::json!({
        "path": f.path().to_str().unwrap(),
        "start_line": 0,
        "line_count": 4001
    }))
    .await;
    assert!(result.success);
    let warning = result
        .metadata
        .get("warning")
        .map(String::as_str)
        .unwrap_or("");
    assert!(
        !warning.contains("output budget"),
        "explicit range must bypass the budget: {warning}"
    );
    assert!(
        warning.contains("exceeded 2000 chars"),
        "clamp must still announce: {warning}"
    );
    assert!(result.output.contains("[line truncated: 5000 chars total"));
}

#[tokio::test]
async fn buffered_budget_path_counts_the_rejected_line() {
    // Over the 10 MB large-file threshold, no range: exercises the BUFFERED
    // budget path (read_with_buffer), unlike the whole-file budget path the
    // test above covers. The line that overflows the budget is consumed by
    // the reader before the break; it must still be counted in the total.
    // Regression for the observed "File has 100004 total lines" under-report.
    let mut f = tempfile::Builder::new().suffix(".log").tempfile().unwrap();
    let total = 100_005usize;
    {
        let mut w = BufWriter::new(f.as_file_mut());
        for i in 0..total {
            writeln!(w, "line {i:0>100}").unwrap();
        }
        w.flush().unwrap();
    }

    let result = read(serde_json::json!({ "path": f.path().to_str().unwrap() })).await;
    assert!(result.success);
    let warning = result
        .metadata
        .get("warning")
        .expect("buffered budget truncation must carry a warning");
    assert!(
        warning.contains("128 KB output budget"),
        "warning: {warning}"
    );
    assert!(
        warning.contains("100005 total lines"),
        "the consumed-but-rejected line must be counted: {warning}"
    );
}

// ── #1356: the truncation note must reach the MODEL, not just metadata ──
//
// `metadata["warning"]` is never rendered into the content handed to the
// model: `build_tool_result_content(success, error, output)` takes no
// metadata parameter and no call site passes one. So a note parked there is
// a note nobody reads, and a read cut at the 128 KB budget came back as a
// body that simply STOPPED — indistinguishable from end-of-file. (A model
// concluded `tokio` was absent from a Cargo.lock it had seen 48% of.)
//
// The metadata key is KEPT (the tests above assert it and must keep passing
// untouched); the note is ADDITIONALLY appended to the body.

/// A ~400 KB file of 200 lines, each 1 997 chars — under the 2 000-char
/// per-line clamp, so no clamp note muddies the truncation announcement, and
/// under the 10 MB large-file threshold, so the whole-file budget path runs.
fn budget_fixture() -> (tempfile::NamedTempFile, Vec<String>) {
    let mut f = tempfile::Builder::new().suffix(".log").tempfile().unwrap();
    let lines: Vec<String> = (0..200)
        .map(|i| format!("row {i:0>4} {}", "h".repeat(1988)))
        .collect();
    {
        let mut w = BufWriter::new(f.as_file_mut());
        for line in &lines {
            writeln!(w, "{line}").unwrap();
        }
        w.flush().unwrap();
    }
    (f, lines)
}

#[tokio::test]
async fn budget_truncation_is_announced_in_the_body_not_only_in_metadata() {
    let (f, lines) = budget_fixture();

    let result = read(serde_json::json!({ "path": f.path().to_str().unwrap() })).await;
    assert!(result.success);

    // The compatibility control: the metadata key is still there.
    let warning = result
        .metadata
        .get("warning")
        .expect("budget-truncated read must still carry the warning metadata");
    assert!(
        warning.contains("128 KB output budget"),
        "warning: {warning}"
    );

    // ...and now the SAME text is in the body, where the model can see it.
    assert!(
        result.output.contains(TRUNCATION_NOTICE_FENCE),
        "the truncated body must carry the NOT-END-OF-FILE fence: tail was {:?}",
        &result.output[result.output.len().saturating_sub(400)..]
    );
    assert!(
        result.output.contains(warning.as_str()),
        "the body must carry the same resume note as the metadata: {warning}"
    );
    assert!(
        result.output.trim_end().ends_with(TRUNCATION_NOTICE_FENCE),
        "the announcement must be the LAST thing in the body, so a reader \
         skimming the tail cannot miss it"
    );
    // The fence is the last line; the payload before it is the file's.
    let body_payload = payload(&result.output);
    assert!(
        body_payload.ends_with(&lines[body_payload.lines().count() - 1]),
        "the payload must be intact ahead of the notice"
    );
    assert!(
        !body_payload.contains(TRUNCATION_NOTICE_FENCE),
        "the notice must not bleed into the file payload"
    );

    // `bytes` is documented as the FILE PAYLOAD — it excludes the notice.
    let bytes: usize = result
        .metadata
        .get("bytes")
        .expect("bytes metadata")
        .parse()
        .unwrap();
    assert_eq!(
        bytes,
        body_payload.len(),
        "`bytes` must measure the payload, not the tool's own notice"
    );
}

#[tokio::test]
async fn a_small_file_read_announces_nothing() {
    // CONTROL: a file that ends where the read ends must NOT carry the
    // announcement — otherwise the fence becomes noise and stops meaning
    // "there is more here".
    let mut f = tempfile::Builder::new().suffix(".txt").tempfile().unwrap();
    writeln!(f, "alpha\nbeta\ngamma").unwrap();
    f.flush().unwrap();

    let result = read(serde_json::json!({ "path": f.path().to_str().unwrap() })).await;
    assert!(result.success);
    assert_eq!(result.output, "alpha\nbeta\ngamma");
    assert!(
        !result.output.contains(TRUNCATION_NOTICE_FENCE),
        "a complete read must not claim truncation: {:?}",
        result.output
    );
    assert!(
        !result.metadata.contains_key("warning"),
        "a complete read must carry no warning: {:?}",
        result.metadata
    );
}

#[tokio::test]
async fn max_lines_truncation_is_announced_in_the_body_too() {
    // The other cap: 100 005 lines with an explicit start_line (budget
    // bypassed) truncates at MAX_LINES. Both caps funnel through the same
    // `warning`, so one append site must cover both — this proves it.
    let mut f = tempfile::Builder::new().suffix(".log").tempfile().unwrap();
    let total = 100_005usize;
    {
        let mut w = BufWriter::new(f.as_file_mut());
        for i in 0..total {
            writeln!(w, "line {i:0>100}").unwrap();
        }
        w.flush().unwrap();
    }
    let path = f.path().to_str().unwrap().to_string();

    let tool = ReadTool;
    let ctx = ToolExecutionContext::new(Uuid::new_v4());
    let result = tool
        .execute(serde_json::json!({ "path": path, "start_line": 0 }), &ctx)
        .await
        .unwrap();
    assert!(result.success);

    let warning = result
        .metadata
        .get("warning")
        .expect("MAX_LINES truncation must still carry the warning metadata");
    assert!(
        warning.contains("Output truncated at 100000 lines"),
        "warning: {warning}"
    );
    assert!(
        result.output.contains(TRUNCATION_NOTICE_FENCE),
        "the MAX_LINES-truncated body must carry the fence: tail was {:?}",
        &result.output[result.output.len().saturating_sub(400)..]
    );
    assert!(
        result.output.contains(warning.as_str()),
        "the MAX_LINES resume note must be in the body: {warning}"
    );
}

#[tokio::test]
async fn a_truncated_hashline_read_is_announced_and_stays_editable() {
    // Hashline renders `HASH|content` rows that `hashline_edit` parses, so the
    // announcement appended to a hashline body must NOT be parseable as one.
    use crate::brain::tools::hashline::HashlineEditTool;
    use crate::brain::tools::hashline::hash::{HASH_ALPHABET, HASH_LEN, hash_line};

    let (f, lines) = budget_fixture();
    let path = f.path().to_str().unwrap().to_string();

    let tool = ReadTool;
    let ctx = ToolExecutionContext::new(Uuid::new_v4()).with_auto_approve(true);
    let result = tool
        .execute(serde_json::json!({ "path": path, "hashline": true }), &ctx)
        .await
        .unwrap();
    assert!(result.success, "hashline budget read must succeed");

    // 1. The body announces the truncation in hashline mode too.
    assert!(
        result.output.contains(TRUNCATION_NOTICE_FENCE),
        "a hashline-truncated body must carry the fence: tail was {:?}",
        &result.output[result.output.len().saturating_sub(500)..]
    );

    // 2. Nothing in the announcement can parse as a hash row.
    //
    // `hashline_edit` accepts a tag only when the text before the first `|`
    // is `COLLISION` or exactly HASH_LEN hash-alphabet chars; `HashRef::parse`
    // requires the pre-pipe text to be HASH_LEN long. The notice is pipe-free,
    // so it satisfies neither.
    let notice = &result.output[result.output.find(TRUNCATION_NOTICE_FENCE).unwrap()..];
    assert!(
        !notice.contains('|'),
        "the announcement must carry no `|`, or it could shadow a hash row: {notice:?}"
    );
    for row in notice.lines() {
        let tag = row.split('|').next().unwrap_or(row);
        // The same predicate `hashline_edit::strip_one_hashline_prefix` and
        // `HashRef::parse` use to decide "this is one of our tags".
        let parses_as_tag =
            tag.len() == HASH_LEN && tag.bytes().all(|b| HASH_ALPHABET.contains(&b));
        assert!(
            !parses_as_tag,
            "notice line {row:?} would parse as a hash tag"
        );
    }

    // 3. A real line's hash still resolves — the announcement did not break
    //    the render the edit tool reads.
    let target_hash = hash_line(&lines[0]);
    let edited = HashlineEditTool
        .execute(
            serde_json::json!({
                "path": path,
                "edits": [{ "op": "replace", "pos": target_hash, "lines": "replaced row zero" }]
            }),
            &ctx,
        )
        .await
        .unwrap();
    assert!(
        edited.success,
        "a hash taken from the truncated hashline render must still edit: {:?}",
        edited.error
    );
    let after = std::fs::read_to_string(&path).unwrap();
    assert!(after.contains("replaced row zero"), "the edit must land");
    assert!(
        after.contains(&lines[1]),
        "the line after the edited one must survive"
    );
}
