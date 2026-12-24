//! #1293: `edit_file` batch mode — `edits: [{old_text, new_text}]`.
//!
//! One call, several replacements, ONE round-trip. The batch is applied in
//! order against the same buffer (so entry N+1 sees entry N's output) and it is
//! all-or-nothing: the first entry that does not match aborts the call with
//! nothing written, naming the entry index. A partial batch reporting success is
//! the #593 failure class these tests exist to keep out.
//!
//! The single-pair path is additive-compatible and its receipt wording is
//! pinned here too, because widening the input shape must not change what an
//! existing caller sees.

use crate::brain::tools::edit::EditTool;
use crate::brain::tools::error::ToolError;
use crate::brain::tools::r#trait::{Tool, ToolExecutionContext};
use serde_json::json;
use tempfile::TempDir;
use uuid::Uuid;

fn context(dir: &TempDir) -> ToolExecutionContext {
    ToolExecutionContext::new(Uuid::new_v4()).with_working_directory(dir.path().to_path_buf())
}

fn fixture(content: &str) -> (TempDir, std::path::PathBuf) {
    let temp = TempDir::new().unwrap();
    let path = temp.path().join("doc.txt");
    std::fs::write(&path, content).unwrap();
    (temp, path)
}

/// The headline case: two replacements, one call, both on disk, one receipt.
#[tokio::test]
async fn batch_applies_every_entry_in_one_call() {
    let (temp, path) = fixture("alpha\nbeta\ngamma\n");
    let tool = EditTool;

    let result = tool
        .execute(
            json!({
                "path": path.to_str().unwrap(),
                "edits": [
                    {"old_text": "alpha", "new_text": "ALPHA"},
                    {"old_text": "gamma", "new_text": "GAMMA"}
                ]
            }),
            &context(&temp),
        )
        .await
        .unwrap();

    assert!(
        result.success,
        "a matching batch must succeed: {:?}",
        result.error
    );
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        "ALPHA\nbeta\nGAMMA\n",
        "both entries must be applied in one call"
    );
    assert!(
        result.output.contains("2 edits applied"),
        "the receipt must say how many edits landed: {}",
        result.output
    );
}

/// Entry N+1 is matched against the buffer entry N produced — the batch is a
/// sequence, not a set of independent edits against the original bytes.
#[tokio::test]
async fn a_later_entry_matches_what_an_earlier_entry_produced() {
    let (temp, path) = fixture("value = 1\n");
    let tool = EditTool;

    let result = tool
        .execute(
            json!({
                "path": path.to_str().unwrap(),
                "edits": [
                    {"old_text": "1", "new_text": "2"},
                    {"old_text": "value = 2", "new_text": "value = 3"}
                ]
            }),
            &context(&temp),
        )
        .await
        .unwrap();

    assert!(
        result.success,
        "sequential apply must succeed: {:?}",
        result.error
    );
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        "value = 3\n",
        "entry 1 must see entry 0's output, not the original file"
    );
}

/// ATOMIC FAILURE: entry 0 matches, entry 1 does not. The call fails, the error
/// names the failing index, and the file is byte-identical to what it was.
#[tokio::test]
async fn a_non_matching_entry_aborts_the_whole_batch() {
    let original = "first line\nsecond line\n";
    let (temp, path) = fixture(original);
    let tool = EditTool;

    let result = tool
        .execute(
            json!({
                "path": path.to_str().unwrap(),
                "edits": [
                    {"old_text": "first line", "new_text": "FIRST"},
                    {"old_text": "no such text anywhere", "new_text": "X"}
                ]
            }),
            &context(&temp),
        )
        .await
        .unwrap();

    assert!(!result.success, "a batch with a missing entry must fail");
    let err = result.error.unwrap_or_default();
    assert!(
        err.contains("edits[1]"),
        "the error must name the 0-based failing entry: {err}"
    );
    assert!(
        err.contains("0 edits were applied"),
        "the error must state that nothing was written: {err}"
    );
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        original,
        "a failing batch must leave the file byte-identical"
    );
}

/// An entry whose `old_text` is ambiguous is a failed entry, not a guess — and
/// the refusal names the entry, not just the text.
#[tokio::test]
async fn an_ambiguous_entry_is_refused_and_names_its_index() {
    let original = "unique line\ndup\ndup\n";
    let (temp, path) = fixture(original);
    let tool = EditTool;

    let result = tool
        .execute(
            json!({
                "path": path.to_str().unwrap(),
                "edits": [
                    {"old_text": "unique line", "new_text": "UNIQUE"},
                    {"old_text": "dup", "new_text": "unique"}
                ]
            }),
            &context(&temp),
        )
        .await
        .unwrap();

    assert!(!result.success, "an ambiguous entry must fail the batch");
    let err = result.error.unwrap_or_default();
    assert!(err.contains("edits[1]"), "must name the entry: {err}");
    assert!(
        err.contains("appears 2 times"),
        "must carry the matcher's diagnostic: {err}"
    );
    assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
}

/// The canonical Claude-style single pair still works, and its receipt does NOT
/// grow the batch wording — the batch is additive.
#[tokio::test]
async fn the_single_pair_receipt_is_unchanged() {
    let (temp, path) = fixture("one\ntwo\n");
    let tool = EditTool;

    let result = tool
        .execute(
            json!({
                "path": path.to_str().unwrap(),
                "old_text": "one",
                "new_text": "ONE"
            }),
            &context(&temp),
        )
        .await
        .unwrap();

    assert!(
        result.success,
        "single-pair edit must still work: {:?}",
        result.error
    );
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "ONE\ntwo\n");
    assert!(
        result.output.starts_with("Successfully edited ") && result.output.contains("Lines: 2 → 2"),
        "single-pair receipt must keep its wording: {}",
        result.output
    );
    assert!(
        !result.output.contains("edits applied"),
        "a single-pair call must not be described as a batch: {}",
        result.output
    );
}

/// The two shapes are mutually exclusive: a call carrying `edits` AND a
/// single-shape key is refused rather than guessed at.
#[tokio::test]
async fn edits_cannot_be_combined_with_the_single_shape() {
    let tool = EditTool;
    for bad in [
        json!({
            "path": "/tmp/x",
            "edits": [{"old_text": "a", "new_text": "b"}],
            "old_text": "c",
            "new_text": "d"
        }),
        json!({
            "path": "/tmp/x",
            "edits": [{"old_text": "a", "new_text": "b"}],
            "operation": "replace_lines",
            "start_line": 0,
            "end_line": 1
        }),
    ] {
        let err = tool
            .validate_input(&bad)
            .expect_err("a mixed call must be refused at validation");
        assert!(
            matches!(&err, ToolError::InvalidInput(_)),
            "must be an InvalidInput, got {err:?}"
        );
        let msg = err.to_string();
        assert!(
            msg.contains("cannot be combined"),
            "the refusal must say the shapes are exclusive: {msg}"
        );
    }
}

/// Every shape error names the entry it is about — a deserializer error over a
/// `Vec` cannot, which is why the batch is validated by hand.
#[test]
fn batch_shape_errors_name_the_offending_entry() {
    let tool = EditTool;

    let missing_old = tool
        .validate_input(&json!({
            "path": "/tmp/x",
            "edits": [
                {"old_text": "a", "new_text": "b"},
                {"new_text": "d"}
            ]
        }))
        .expect_err("an entry without old_text must be refused");
    assert!(
        missing_old
            .to_string()
            .contains("edits[1] is missing `old_text`"),
        "got: {missing_old}"
    );

    let missing_new = tool
        .validate_input(&json!({
            "path": "/tmp/x",
            "edits": [{"old_text": "a"}]
        }))
        .expect_err("an entry without new_text must be refused");
    assert!(
        missing_new
            .to_string()
            .contains("edits[0] is missing `new_text`"),
        "got: {missing_new}"
    );

    let empty = tool
        .validate_input(&json!({"path": "/tmp/x", "edits": []}))
        .expect_err("an empty batch must be refused");
    assert!(
        empty.to_string().contains("empty array"),
        "the message must say the array is empty: {empty}"
    );

    let not_an_array = tool
        .validate_input(&json!({
            "path": "/tmp/x",
            "edits": {"old_text": "a", "new_text": "b"}
        }))
        .expect_err("a non-array edits must be refused");
    assert!(
        not_an_array.to_string().contains("must be an array"),
        "got: {not_an_array}"
    );

    // The positive control: the valid batch passes validation.
    assert!(
        tool.validate_input(&json!({
            "path": "/tmp/x",
            "edits": [{"old_text": "a", "new_text": "b"}]
        }))
        .is_ok(),
        "a well-formed batch must validate"
    );
}

/// The schema advertises the batch shape, which is the ONLY place the CodeMode
/// surface learns it: `bound_tools`/`signature_line` generate the signature from
/// this value (#1293 requirement 4 — nothing hand-written). The proxy leg for
/// that propagation lives in `codemode_test.rs`.
#[test]
fn the_schema_advertises_the_batch_shape() {
    let tool = EditTool;
    let schema = tool.input_schema();
    let edits = &schema["properties"]["edits"];
    assert_eq!(edits["type"], json!("array"), "edits must be an array");
    assert_eq!(edits["minItems"], json!(1), "an empty batch is not valid");
    assert_eq!(
        edits["items"]["required"],
        json!(["old_text", "new_text"]),
        "each entry requires both keys"
    );
    assert_eq!(
        edits["items"]["properties"]["old_text"]["type"],
        json!("string")
    );
    assert_eq!(
        edits["items"]["properties"]["new_text"]["type"],
        json!("string")
    );
    assert!(
        schema["description"]
            .as_str()
            .unwrap_or_default()
            .contains("edits"),
        "the schema-level description must mention the batch shape"
    );
    assert!(
        tool.description().contains("edits"),
        "the tool description must mention batch mode: {}",
        tool.description()
    );
}
