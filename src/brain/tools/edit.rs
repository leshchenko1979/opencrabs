//! Edit File Tool
//!
//! Intelligently modify portions of files (find/replace, line-based edits).

use super::error::{Result, ToolError, validate_file_path};
use super::r#trait::{Tool, ToolCapability, ToolExecutionContext, ToolResult};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::fs;

/// Edit file tool
pub struct EditTool;

#[derive(Debug, Deserialize, Serialize)]
#[serde(tag = "operation")]
enum EditOperation {
    /// Replace old_text with new_text
    #[serde(rename = "replace")]
    Replace { old_text: String, new_text: String },

    /// Replace text at specific line range
    #[serde(rename = "replace_lines")]
    ReplaceLines {
        start_line: usize,
        end_line: usize,
        new_text: String,
    },

    /// Insert text at specific line
    #[serde(rename = "insert_line")]
    InsertLine { line: usize, text: String },

    /// Delete lines
    #[serde(rename = "delete_lines")]
    DeleteLines { start_line: usize, end_line: usize },

    /// Regex replace
    #[serde(rename = "regex_replace")]
    RegexReplace {
        pattern: String,
        replacement: String,
    },
}

#[derive(Debug, Deserialize, Serialize)]
struct EditInput {
    /// Path to the file to edit
    path: String,

    /// Edit operation to perform
    #[serde(flatten)]
    operation: EditOperation,
}

/// What one call asked for, once the two accepted shapes have been told apart
/// (#1293).
enum EditPlan {
    Single(EditInput),
    Batch(BatchPlan),
}

/// The `edits` batch shape: a file, and the replacements to apply to it in order.
#[derive(Debug)]
struct BatchPlan {
    path: String,
    edits: Vec<BatchEdit>,
}

/// One `edits` entry — the two keys the issue requires, no aliases (#1293).
#[derive(Debug)]
struct BatchEdit {
    old_text: String,
    new_text: String,
}

/// The keys that only ever belong to the single-operation shape.
///
/// `edits` describes the WHOLE call, so a call carrying any of these is refused
/// rather than guessed at: silently preferring one shape would apply an edit the
/// caller did not describe.
const SINGLE_SHAPE_KEYS: &[&str] = &[
    "operation",
    "old_text",
    "new_text",
    "old_string",
    "new_string",
    "start_line",
    "end_line",
    "line",
    "text",
    "pattern",
    "replacement",
];

/// Apply one `old_text` → `new_text` replacement to `content`.
///
/// Exact substring first — refusing an ambiguous match (a repeated `old_text`
/// is a guess, and a wrong guess edits the wrong line) — then the fuzzy
/// line-sequence matcher in [`super::fuzzy`], which tolerates whitespace,
/// indentation and Unicode punctuation differences.
fn replace_once(
    content: &str,
    old_text: &str,
    new_text: &str,
) -> std::result::Result<String, String> {
    if content.contains(old_text) {
        let count = content.matches(old_text).count();
        if count > 1 {
            return Err(format!(
                "old_text appears {count} times as exact substring. \
                 Include more context to make a unique match."
            ));
        }
        return Ok(content.replacen(old_text, new_text, 1));
    }
    super::fuzzy::fuzzy_replace_once(content, old_text, new_text)
}

/// Apply a batch of `(old_text, new_text)` pairs to `content`, sequentially —
/// each entry sees the result of the entries before it (#1293).
///
/// ALL-OR-NOTHING: the first entry that does not match returns `Err` and the
/// caller writes nothing, so a batch that reports success has applied every
/// entry and a batch that fails has changed nothing on disk (the #593 failure
/// class: a partial batch reporting success). The error names the 0-based entry
/// index, how many entries matched before it, and the matcher's own diagnostic.
///
/// Returns the final buffer AND the buffer as each entry left it
/// (`snapshots[i]` is what entry `i` produced; `snapshots.len() == edits.len()`).
/// The snapshots are what makes a batch receipt honest (#1296): diffing only
/// the original against the final buffer collapses a chain into its net effect,
/// so `[alpha→ALPHA-ONE, ALPHA-ONE→ALPHA-CHAINED]` reads as one single-slice
/// change and nothing in the receipt shows the chain ran.
fn apply_batch(
    content: &str,
    edits: &[BatchEdit],
) -> std::result::Result<(String, Vec<String>), String> {
    let mut current = content.to_string();
    let mut snapshots = Vec::with_capacity(edits.len());
    for (i, edit) in edits.iter().enumerate() {
        current = match replace_once(&current, &edit.old_text, &edit.new_text) {
            Ok(next) => next,
            Err(msg) => {
                return Err(format!(
                    "edits[{i}] did not match — 0 edits were applied ({i} of {} entries matched \
                     before it). {msg}",
                    edits.len()
                ));
            }
        };
        snapshots.push(current.clone());
    }
    Ok((current, snapshots))
}

impl EditTool {
    /// Resolve the `edits` batch shape (#1293), or `None` when the call carries
    /// no `edits` key and must take the single-operation path unchanged.
    ///
    /// Validated here rather than left to serde so the message can name the
    /// offending ENTRY (`edits[3] is missing `old_text``) — a deserializer error
    /// over a `Vec` cannot say which element it rejected.
    fn batch_plan(value: &Value) -> Result<Option<BatchPlan>> {
        let Some(obj) = value.as_object() else {
            return Ok(None);
        };
        let Some(raw_edits) = obj.get("edits") else {
            return Ok(None);
        };

        let conflicting: Vec<String> = SINGLE_SHAPE_KEYS
            .iter()
            .filter(|key| obj.contains_key(**key))
            .map(|key| format!("`{key}`"))
            .collect();
        if !conflicting.is_empty() {
            return Err(ToolError::InvalidInput(format!(
                "`edits` takes the whole call and cannot be combined with {} — pass either the \
                 `edits` batch or one single edit, not both",
                conflicting.join(", ")
            )));
        }

        let Some(items) = raw_edits.as_array() else {
            return Err(ToolError::InvalidInput(
                "`edits` must be an array of {old_text, new_text} objects".to_string(),
            ));
        };
        if items.is_empty() {
            return Err(ToolError::InvalidInput(
                "`edits` is an empty array — pass at least one {old_text, new_text} entry, or \
                 use `old_text`/`new_text` for a single edit"
                    .to_string(),
            ));
        }

        let mut edits = Vec::with_capacity(items.len());
        for (i, item) in items.iter().enumerate() {
            let Some(entry) = item.as_object() else {
                return Err(ToolError::InvalidInput(format!(
                    "edits[{i}] must be an object with `old_text` and `new_text`"
                )));
            };
            let old_text = match entry.get("old_text") {
                Some(Value::String(s)) => s.clone(),
                Some(_) => {
                    return Err(ToolError::InvalidInput(format!(
                        "edits[{i}].old_text must be a string"
                    )));
                }
                None => {
                    return Err(ToolError::InvalidInput(format!(
                        "edits[{i}] is missing `old_text`"
                    )));
                }
            };
            let new_text = match entry.get("new_text") {
                Some(Value::String(s)) => s.clone(),
                Some(_) => {
                    return Err(ToolError::InvalidInput(format!(
                        "edits[{i}].new_text must be a string"
                    )));
                }
                None => {
                    return Err(ToolError::InvalidInput(format!(
                        "edits[{i}] is missing `new_text`"
                    )));
                }
            };
            if old_text.is_empty() {
                return Err(ToolError::InvalidInput(format!(
                    "edits[{i}].old_text is empty — there is nothing to match"
                )));
            }
            edits.push(BatchEdit { old_text, new_text });
        }

        let Some(path) = obj.get("path").and_then(Value::as_str) else {
            return Err(ToolError::InvalidInput(
                "`path` is required — pass the file to edit".to_string(),
            ));
        };

        Ok(Some(BatchPlan {
            path: path.to_string(),
            edits,
        }))
    }

    /// Decide which of the two accepted shapes this call carries (#1293), and
    /// validate it.
    ///
    /// The `edits` key is checked FIRST, on the RAW input, because everything
    /// else — the Claude-style `{path, old_text, new_text}` inference, the
    /// `old_string`/`new_string` aliases — belongs to the single shape. A call
    /// carrying both is refused by [`Self::batch_plan`] rather than guessed at.
    fn plan(input: Value) -> Result<EditPlan> {
        if let Some(batch) = Self::batch_plan(&input)? {
            return Ok(EditPlan::Batch(batch));
        }
        let normalized = Self::normalize_input(input);
        let parsed: EditInput = serde_json::from_value(normalized)
            .map_err(|e| ToolError::InvalidInput(format!("Invalid input: {}", e)))?;
        Ok(EditPlan::Single(parsed))
    }

    /// Normalize the incoming JSON so the model can call us with the
    /// Claude-style `{path, old_text, new_text}` shape without the
    /// explicit `operation` tag. Also accepts legacy aliases
    /// (`old_string`/`new_string`).
    fn normalize_input(mut value: Value) -> Value {
        let Some(obj) = value.as_object_mut() else {
            return value;
        };

        // Accept `old_string`/`new_string` aliases (Anthropic Edit tool).
        if !obj.contains_key("old_text")
            && let Some(v) = obj.remove("old_string")
        {
            obj.insert("old_text".to_string(), v);
        }
        if !obj.contains_key("new_text")
            && let Some(v) = obj.remove("new_string")
        {
            obj.insert("new_text".to_string(), v);
        }

        // Infer `operation` when the model omitted it.
        if !obj.contains_key("operation") {
            let inferred = if obj.contains_key("old_text") && obj.contains_key("new_text") {
                Some("replace")
            } else if obj.contains_key("start_line")
                && obj.contains_key("end_line")
                && obj.contains_key("new_text")
            {
                Some("replace_lines")
            } else if obj.contains_key("line") && obj.contains_key("text") {
                Some("insert_line")
            } else if obj.contains_key("start_line") && obj.contains_key("end_line") {
                Some("delete_lines")
            } else if obj.contains_key("pattern") && obj.contains_key("replacement") {
                Some("regex_replace")
            } else {
                None
            };
            if let Some(op) = inferred {
                obj.insert("operation".to_string(), Value::String(op.to_string()));
            }
        }

        value
    }
}

#[async_trait]
impl Tool for EditTool {
    fn name(&self) -> &str {
        "edit_file"
    }

    /// The one path this invocation writes, resolved against the working
    /// directory (#593). The batch scheduler asks the tool instead of
    /// consulting a central name table.
    fn write_target(
        &self,
        input: &Value,
        working_directory: &std::path::Path,
    ) -> Option<std::path::PathBuf> {
        crate::brain::tools::r#trait::write_target_from_path_arg(input, working_directory)
    }

    fn description(&self) -> &str {
        "Edit a file intelligently using various operations: replace text, replace lines, insert lines, delete lines, or regex replace. Several replacements to the same file can be applied in ONE call through `edits` — all or nothing."
    }

    fn input_schema(&self) -> Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "path": {
                    "type": "string",
                    "description": "Path to the file to edit"
                },
                "operation": {
                    "type": "string",
                    "description": "Type of edit operation",
                    "enum": ["replace", "replace_lines", "insert_line", "delete_lines", "regex_replace"]
                },
                "old_text": {
                    "type": "string",
                    "description": "Text to find and replace (for 'replace' operation)"
                },
                "new_text": {
                    "type": "string",
                    "description": "Replacement text (for 'replace' and 'replace_lines' operations)"
                },
                "start_line": {
                    "type": "integer",
                    "description": "Starting line number (0-indexed, for line operations)",
                    "minimum": 0
                },
                "end_line": {
                    "type": "integer",
                    "description": "Ending line number (0-indexed, inclusive, for line operations)",
                    "minimum": 0
                },
                "line": {
                    "type": "integer",
                    "description": "Line number to insert at (0-indexed, for 'insert_line')",
                    "minimum": 0
                },
                "text": {
                    "type": "string",
                    "description": "Text to insert (for 'insert_line')"
                },
                "pattern": {
                    "type": "string",
                    "description": "Regex pattern to match (for 'regex_replace')"
                },
                "replacement": {
                    "type": "string",
                    "description": "Replacement text (for 'regex_replace')"
                },
                "edits": {
                    "type": "array",
                    "description": "Batch of replacements applied IN ORDER to one file, all or nothing: an entry that does not match aborts the call with nothing written. An alternative to old_text/new_text — do not combine the two shapes.",
                    "items": {
                        "type": "object",
                        "properties": {
                            "old_text": {
                                "type": "string",
                                "description": "Text to find (exact, then fuzzy line-sequence fallback)"
                            },
                            "new_text": {
                                "type": "string",
                                "description": "Replacement text"
                            }
                        },
                        "required": ["old_text", "new_text"]
                    },
                    "minItems": 1
                },
            },
            "required": ["path"],
            "description": "If 'operation' is omitted but 'old_text' and 'new_text' are provided, 'replace' is inferred (Claude-style Edit shape). Alternatively pass `edits: [{old_text, new_text}]` to apply several replacements in one call; `edits` takes the whole call and is mutually exclusive with old_text/new_text/operation/start_line/end_line/line/text/pattern/replacement."
        })
    }

    fn capabilities(&self) -> Vec<ToolCapability> {
        vec![
            ToolCapability::ReadFiles,
            ToolCapability::WriteFiles,
            ToolCapability::SystemModification,
        ]
    }

    fn requires_approval(&self) -> bool {
        true // Editing files requires approval
    }

    fn validate_input(&self, input: &Value) -> Result<()> {
        Self::plan(input.clone()).map(|_| ())
    }

    async fn execute(&self, input: Value, context: &ToolExecutionContext) -> Result<ToolResult> {
        let plan = Self::plan(input)?;
        let path_arg = match &plan {
            EditPlan::Single(parsed) => parsed.path.as_str(),
            EditPlan::Batch(batch) => batch.path.as_str(),
        };

        // Validate path: safety check, existence, and file type
        let path = match validate_file_path(path_arg, &context.working_dir()) {
            Ok(p) => p,
            Err(msg) => return Ok(ToolResult::error(msg)),
        };

        // Brain-file guardrail (issue #91): protected brain files
        // (SOUL.md, MEMORY.md, USER.md, etc.) must go through
        // `write_opencrabs_file`, which enforces append-only,
        // dedup-aware shrink, and `.bak` snapshots. Generic edit_file
        // does none of those, so reject the call before mutating
        // anything and tell the agent to switch tools.
        if super::brain_file_safety::is_protected_path(&path) {
            return Ok(ToolResult::error(format!(
                "Refusing to edit protected brain file '{}' with generic edit_file. \
                 Use the `write_opencrabs_file` tool instead. It enforces append-only \
                 writes, dedup-aware shrinking, and saves a `.bak` snapshot before every \
                 change.",
                path.display()
            )));
        }

        // One writer at a time on this path (#1153), held across the whole
        // read-modify-write rather than the write alone (#593). The result is
        // computed from the bytes read below, so a lock taken after that read
        // leaves the two writers' reads racing: both see the same original and
        // the later write replaces the file, dropping the earlier edit while
        // both report success. The guard stays advisory — a contended write
        // proceeds rather than failing — but the hold is one read and one
        // write of a single file, far shorter than the wait, so a competing
        // edit of the same path serialises in practice.
        let write_lock = super::path_lock::acquire(&path);
        let contended = write_lock.as_ref().is_some_and(|l| !l.is_held());

        // Read file content
        let content = fs::read_to_string(&path).await.map_err(ToolError::Io)?;

        // Apply the operation(s). A batch runs against the SAME buffer in order,
        // so entry N+1 sees entry N's output, and a single failing entry aborts
        // before anything is written — no partial file (#1293, #593).
        // (final buffer, receipt diff, batch note). A batch's diff is built
        // from the per-entry snapshots, not from original vs final (#1296).
        let (new_content, diff, batch_note) = match plan {
            EditPlan::Batch(batch) => match apply_batch(&content, &batch.edits) {
                Ok((new_content, snapshots)) => {
                    let diff = build_batch_diff(&content, &snapshots);
                    // A batch reports how many edits it applied, so one call's
                    // receipt says what it did; a single-pair call keeps the
                    // exact wording it always had (#1293).
                    let note = format!("{} edits applied. ", batch.edits.len());
                    (new_content, diff, Some(note))
                }
                Err(msg) => return Ok(ToolResult::error(msg)),
            },
            EditPlan::Single(parsed) => {
                let new_content = match parsed.operation {
                    EditOperation::Replace { old_text, new_text } => {
                        // Exact substring first, then the fuzzy line-sequence
                        // matcher — the same [`replace_once`] the batch path
                        // uses, so the two shapes cannot drift apart.
                        match replace_once(&content, &old_text, &new_text) {
                            Ok(next) => next,
                            Err(msg) => return Ok(ToolResult::error(msg)),
                        }
                    }

                    EditOperation::ReplaceLines {
                        start_line,
                        end_line,
                        new_text,
                    } => {
                        let lines: Vec<&str> = content.lines().collect();
                        if start_line >= lines.len() || end_line >= lines.len() {
                            return Ok(ToolResult::error(format!(
                                "Line range {}-{} out of bounds (file has {} lines)",
                                start_line,
                                end_line,
                                lines.len()
                            )));
                        }
                        if start_line > end_line {
                            return Ok(ToolResult::error(
                                "start_line must be <= end_line".to_string(),
                            ));
                        }

                        let mut new_lines = Vec::new();
                        new_lines.extend_from_slice(&lines[..start_line]);
                        new_lines.push(&new_text);
                        if end_line + 1 < lines.len() {
                            new_lines.extend_from_slice(&lines[end_line + 1..]);
                        }
                        new_lines.join("\n")
                    }

                    EditOperation::InsertLine { line, text } => {
                        let lines: Vec<&str> = content.lines().collect();
                        if line > lines.len() {
                            return Ok(ToolResult::error(format!(
                                "Line {} out of bounds (file has {} lines)",
                                line,
                                lines.len()
                            )));
                        }

                        let mut new_lines = Vec::new();
                        new_lines.extend_from_slice(&lines[..line]);
                        new_lines.push(&text);
                        new_lines.extend_from_slice(&lines[line..]);
                        new_lines.join("\n")
                    }

                    EditOperation::DeleteLines {
                        start_line,
                        end_line,
                    } => {
                        let lines: Vec<&str> = content.lines().collect();
                        if start_line >= lines.len() || end_line >= lines.len() {
                            return Ok(ToolResult::error(format!(
                                "Line range {}-{} out of bounds (file has {} lines)",
                                start_line,
                                end_line,
                                lines.len()
                            )));
                        }
                        if start_line > end_line {
                            return Ok(ToolResult::error(
                                "start_line must be <= end_line".to_string(),
                            ));
                        }

                        let mut new_lines = Vec::new();
                        new_lines.extend_from_slice(&lines[..start_line]);
                        if end_line + 1 < lines.len() {
                            new_lines.extend_from_slice(&lines[end_line + 1..]);
                        }
                        new_lines.join("\n")
                    }

                    EditOperation::RegexReplace {
                        pattern,
                        replacement,
                    } => {
                        let regex = regex::Regex::new(&pattern).map_err(|e| {
                            ToolError::InvalidInput(format!("Invalid regex: {}", e))
                        })?;

                        if !regex.is_match(&content) {
                            return Ok(ToolResult::error(format!(
                                "Pattern not found in file: '{}'",
                                pattern
                            )));
                        }

                        regex
                            .replace_all(&content, replacement.as_str())
                            .to_string()
                    }
                };
                let diff = build_edit_diff(&content, &new_content);
                (new_content, diff, None)
            }
        };

        // Never let a raw edit corrupt the OpenCrabs config.toml/keys.toml (#713):
        // a broken write there takes down all API keys and the bot token. Deny it,
        // tell the agent why, and leave the file untouched.
        if let Err(msg) = crate::config::guard::deny_if_would_break(&path, &new_content) {
            return Err(ToolError::InvalidInput(msg));
        }

        // Write modified content. The path lock was taken above, before the
        // read, and is still held here (#593). The pre-image outcome is kept so
        // a snapshot skipped under the home is reported, not silent (#539).
        let pre_image = super::fs_util::atomic_write_file(&path, new_content.as_bytes()).await?;
        drop(write_lock);

        // Track file in session (fire and forget, path-only)
        if let Some(ref sc) = context.service_context {
            let fs = crate::services::FileService::new(sc.clone());
            let _ = fs
                .get_or_create_file(context.session_id, path.clone(), None)
                .await;
        }

        let lines_before = content.lines().count();
        let lines_after = new_content.lines().count();

        let mut output = format!(
            "Successfully edited {}. {}Lines: {} → {}\n",
            path.display(),
            batch_note.unwrap_or_default(),
            lines_before,
            lines_after
        );
        output.push_str(&diff);
        // An overlapping write is reported, not swallowed: the file may hold
        // neither writer's intent, and only the caller can decide what to do.
        if contended {
            output.push_str(&super::path_lock::contention_notice(&path));
        }
        // A pre-image that was due and skipped is reported on the same terms
        // (#539): the absence of a revert path must not pass silently.
        if let Some(note) = pre_image.note() {
            output.push_str(&note);
        }

        Ok(ToolResult::success(output))
    }
}

/// The most diff BODY lines a receipt carries before it truncates (#1296):
/// `- `, `+ ` and context lines count, `@@` hunk headers do not. A receipt at
/// the cap that is a complete patch is replayable; one that was cut off is
/// marked with [`DIFF_TRUNCATED_MARKER`] and is NOT.
const MAX_DIFF_LINES: usize = 40;

/// Context lines echoed around each change group. A `-`/`+`-only diff with no
/// context and no position is NOT replayable — you cannot tell where the
/// unchanged lines belong — so the receipt is a real unified diff: `@@` hunk
/// headers plus this much context (#1296).
const DIFF_CONTEXT: usize = 3;

/// Cell cap on the LCS table, so a pathological pair cannot allocate its way
/// out of memory: 1M cells of `u32` is 4 MiB. Past the cap the table is not
/// built and the middle renders as one whole-block `-` group then one
/// whole-block `+` group — coarser, but still a correct, replayable patch.
const MAX_LCS_CELLS: usize = 1_000_000;

/// Closes a receipt whose diff did not fit [`MAX_DIFF_LINES`].
///
/// It says the receipt is a PATCH and this one is cut off, so what is above it
/// is NOT replayable — a replay test can skip those cases explicitly instead
/// of reading a partial receipt as the whole change (#1296). The marker it
/// replaced said only `... (diff truncated)`, which reads as a cosmetic note
/// on a complete diff.
pub(crate) const DIFF_TRUNCATED_MARKER: &str = "... (diff truncated — not replayable)";

/// One line of the edit script.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DiffOp<'a> {
    Equal(&'a str),
    Delete(&'a str),
    Insert(&'a str),
}

/// Accumulates receipt lines under the [`MAX_DIFF_LINES`] body budget, and
/// guarantees that running out of budget always ends the receipt with
/// [`DIFF_TRUNCATED_MARKER`]: a partial receipt must never look complete.
struct DiffWriter {
    out: String,
    /// Body lines left. `0` does not yet mean truncated — it may be an exact
    /// fit — so truncation is recorded separately, when something was dropped.
    left: usize,
    truncated: bool,
}

impl DiffWriter {
    fn new(max_body_lines: usize) -> Self {
        Self {
            out: String::new(),
            left: max_body_lines,
            truncated: false,
        }
    }

    /// Record that the rest of the diff was dropped, exactly once.
    fn mark_truncated(&mut self) {
        if !self.truncated {
            self.truncated = true;
            self.out.push_str(DIFF_TRUNCATED_MARKER);
            self.out.push('\n');
        }
    }

    /// Emit a whole line that is NOT diff body (a `@@` header, or a batch's
    /// `edits[i]:` label). Refused once the budget is spent, since nothing may
    /// be emitted under a header that carries no body.
    fn push_line(&mut self, line: &str) -> bool {
        if self.truncated || self.left == 0 {
            return false;
        }
        self.out.push_str(line);
        self.out.push('\n');
        true
    }

    /// Spend one body line on `prefix` + `body`. Returns false (marking the
    /// receipt truncated) when the budget is gone.
    fn push_body(&mut self, prefix: &str, body: &str) -> bool {
        if self.truncated || self.left == 0 {
            self.mark_truncated();
            return false;
        }
        self.left -= 1;
        self.out.push_str(prefix);
        self.out.push_str(body);
        self.out.push('\n');
        true
    }

    /// A batch label is a heading, not body: it is budgeted like a header so a
    /// long batch of no-change entries cannot grow the receipt without bound.
    fn push_heading(&mut self, line: &str) -> bool {
        if self.truncated || self.left == 0 {
            return false;
        }
        self.left -= 1;
        self.out.push_str(line);
        self.out.push('\n');
        true
    }

    fn is_exhausted(&self) -> bool {
        self.left == 0
    }

    fn finish(self) -> String {
        self.out
    }
}

/// Build a unified diff between `old` and `new`, as a receipt fragment.
///
/// The output is a patch: applying the `@@` hunks to `old` reproduces `new`
/// exactly. That is the whole point (#1296) — the renderer this replaced was a
/// "how far ahead does the other line appear" heuristic, not an LCS, so on a
/// reordering it emitted `+ b` / `- b` for the same line and never named the
/// line that actually moved, and its output did not replay (600/600 invalid on
/// adjacent swaps, 38.3% over 8,000 random pairs).
///
/// Capped at [`MAX_DIFF_LINES`] body lines. When the diff does not fit, the
/// receipt is cut off and ends with [`DIFF_TRUNCATED_MARKER`] — it is then
/// explicitly NOT a replayable patch.
pub(crate) fn build_edit_diff(old: &str, new: &str) -> String {
    let old_lines: Vec<&str> = old.lines().collect();
    let new_lines: Vec<&str> = new.lines().collect();
    let mut writer = DiffWriter::new(MAX_DIFF_LINES);
    render_ops(&diff_ops(&old_lines, &new_lines), &mut writer);
    writer.finish()
}

/// Build the diff body of a batch receipt: one labelled block per entry, each
/// showing that entry's OWN effect, under one shared [`MAX_DIFF_LINES`] budget
/// (#1296).
///
/// `snapshots[i]` is the buffer after entry `i` was applied, so entry `i`'s
/// before-image is `i == 0 ? content : snapshots[i - 1]`. Diffing only
/// `content` against the final buffer would hide a chain:
/// `[alpha→ALPHA-ONE, ALPHA-ONE→ALPHA-CHAINED]` renders as a single `- alpha` /
/// `+ ALPHA-CHAINED` with no trace of the intermediate, which is the same diff
/// a one-entry batch would print.
///
/// Entries past the cap are omitted, and the marker says the receipt is cut
/// off and is not replayable.
pub(crate) fn build_batch_diff(content: &str, snapshots: &[String]) -> String {
    let mut writer = DiffWriter::new(MAX_DIFF_LINES);
    let mut before: &str = content;

    for (i, after) in snapshots.iter().enumerate() {
        let before_lines: Vec<&str> = before.lines().collect();
        let after_lines: Vec<&str> = after.lines().collect();
        let ops = diff_ops(&before_lines, &after_lines);
        let changed = ops.iter().any(|op| !matches!(op, DiffOp::Equal(_)));
        before = after;

        let mut label = format!("edits[{i}]:");
        if !changed {
            // The entry matched, but the buffer came out byte-equal (e.g.
            // `old_text == new_text`). Say so rather than heading an empty
            // block, which would read as an entry that was dropped.
            label.push_str(" (no change)");
        }
        if !writer.push_heading(&label) {
            writer.mark_truncated();
            break;
        }
        if changed {
            render_ops(&ops, &mut writer);
        }
    }

    writer.finish()
}

/// Render an edit script as unified hunks: one `@@ -start,len +start,len @@`
/// header per change group, `- ` / `+ ` for changed lines and two leading
/// spaces for context. Stops at the writer's budget, which marks the cut.
fn render_ops(ops: &[DiffOp<'_>], writer: &mut DiffWriter) {
    // Where the next line sits in old/new BEFORE each op, so a hunk header is
    // computed from the script alone rather than tracked while walking.
    let mut old_at = vec![0usize; ops.len() + 1];
    let mut new_at = vec![0usize; ops.len() + 1];
    for (i, op) in ops.iter().enumerate() {
        old_at[i + 1] = old_at[i] + usize::from(!matches!(op, DiffOp::Insert(_)));
        new_at[i + 1] = new_at[i] + usize::from(!matches!(op, DiffOp::Delete(_)));
    }

    let changed: Vec<usize> = ops
        .iter()
        .enumerate()
        .filter(|(_, op)| !matches!(op, DiffOp::Equal(_)))
        .map(|(i, _)| i)
        .collect();
    if changed.is_empty() {
        return;
    }

    // Merge changes whose context would touch or overlap, so a hunk per
    // changed line does not burn the cap on a scattered edit.
    let mut groups: Vec<(usize, usize)> = Vec::new();
    for idx in changed {
        match groups.last_mut() {
            Some(last) if idx <= last.1 + 1 + 2 * DIFF_CONTEXT => last.1 = idx,
            _ => groups.push((idx, idx)),
        }
    }

    for (first, last) in groups {
        if writer.is_exhausted() {
            writer.mark_truncated();
            return;
        }
        let start = first.saturating_sub(DIFF_CONTEXT);
        let end = (last + 1 + DIFF_CONTEXT).min(ops.len());
        let old_len = old_at[end] - old_at[start];
        let new_len = new_at[end] - new_at[start];
        // Unified-diff convention: a zero-length range names the line BEFORE
        // the insertion point, and an insertion at the top of the file is
        // `-0,0`.
        let old_start = if old_len == 0 {
            old_at[start]
        } else {
            old_at[start] + 1
        };
        let new_start = if new_len == 0 {
            new_at[start]
        } else {
            new_at[start] + 1
        };

        if !writer.push_line(&format!(
            "@@ -{old_start},{old_len} +{new_start},{new_len} @@"
        )) {
            writer.mark_truncated();
            return;
        }
        for op in &ops[start..end] {
            let (prefix, line) = match op {
                DiffOp::Equal(line) => ("  ", line),
                DiffOp::Delete(line) => ("- ", line),
                DiffOp::Insert(line) => ("+ ", line),
            };
            if !writer.push_body(prefix, line) {
                return;
            }
        }
    }
}

/// The edit script from `old` to `new`: trim the common prefix and suffix, run
/// a real LCS over what is left, and keep the matching prefix/suffix as context.
fn diff_ops<'a>(old: &[&'a str], new: &[&'a str]) -> Vec<DiffOp<'a>> {
    let mut prefix = 0;
    while prefix < old.len() && prefix < new.len() && old[prefix] == new[prefix] {
        prefix += 1;
    }
    let mut suffix = 0;
    while suffix < old.len() - prefix
        && suffix < new.len() - prefix
        && old[old.len() - 1 - suffix] == new[new.len() - 1 - suffix]
    {
        suffix += 1;
    }

    let old_mid = &old[prefix..old.len() - suffix];
    let new_mid = &new[prefix..new.len() - suffix];

    let mut ops = Vec::with_capacity(old.len() + new.len() - prefix - suffix);
    ops.extend(old[..prefix].iter().copied().map(DiffOp::Equal));
    ops.extend(lcs_ops(old_mid, new_mid));
    ops.extend(old[old.len() - suffix..].iter().copied().map(DiffOp::Equal));
    ops
}

/// LCS edit script for two middles.
///
/// Dynamic programming over the full table (`dp[i][j]` = LCS length of
/// `old[i..]` against `new[j..]`, filled from the end). Above
/// [`MAX_LCS_CELLS`] the table is not allocated: the result is one whole-block
/// delete group then one whole-block insert group, which is coarse but still a
/// correct, replayable patch — the alternative is emitting garbage.
fn lcs_ops<'a>(old: &[&'a str], new: &[&'a str]) -> Vec<DiffOp<'a>> {
    let whole_block = || -> Vec<DiffOp<'a>> {
        old.iter()
            .copied()
            .map(DiffOp::Delete)
            .chain(new.iter().copied().map(DiffOp::Insert))
            .collect()
    };

    if old.is_empty() {
        return new.iter().copied().map(DiffOp::Insert).collect();
    }
    if new.is_empty() {
        return old.iter().copied().map(DiffOp::Delete).collect();
    }

    let width = new.len() + 1;
    let cells = match (old.len() + 1).checked_mul(width) {
        Some(cells) if cells <= MAX_LCS_CELLS => cells,
        _ => return whole_block(),
    };

    let mut dp = vec![0u32; cells];
    for (i, old_line) in old.iter().enumerate().rev() {
        for (j, new_line) in new.iter().enumerate().rev() {
            dp[i * width + j] = if old_line == new_line {
                dp[(i + 1) * width + j + 1] + 1
            } else {
                dp[(i + 1) * width + j].max(dp[i * width + j + 1])
            };
        }
    }

    let mut ops = Vec::with_capacity(old.len() + new.len());
    let (mut i, mut j) = (0usize, 0usize);
    while i < old.len() && j < new.len() {
        if old[i] == new[j] {
            ops.push(DiffOp::Equal(old[i]));
            i += 1;
            j += 1;
        } else if dp[(i + 1) * width + j] >= dp[i * width + j + 1] {
            ops.push(DiffOp::Delete(old[i]));
            i += 1;
        } else {
            ops.push(DiffOp::Insert(new[j]));
            j += 1;
        }
    }
    ops.extend(old[i..].iter().copied().map(DiffOp::Delete));
    ops.extend(new[j..].iter().copied().map(DiffOp::Insert));
    ops
}
