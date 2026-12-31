//! List Directory Tool
//!
//! List contents of directories for exploration.
//!
//! #1131 gave the recursive walk the same bounds `glob.rs` gained after a
//! 16-minute production hang: `list_recursive` had no depth cap, no entry cap
//! and no timeout, so `ls(recursive=true)` on a large tree could hang a turn
//! with no way to bound it.
//!
//! Also fixed here:
//!
//! * `max_depth` — "list two levels" is now expressible without a full walk.
//! * `include_hidden` replaces `show_hidden` as the *path* semantic (the old
//!   name is still accepted as an alias, so existing callers keep working).
//!   Dot-directories are descended into under the same flag that reveals dot
//!   entries, which they previously were not: `show_hidden` only filtered
//!   per-entry, so `ls(recursive=true, show_hidden=true)` still skipped every
//!   dot-directory's contents.
//! * Build/vendor trees (`target`, `node_modules`, `.git`, …) are pruned from
//!   the recursive walk at every depth, matching `grep` and `glob` — and each
//!   prune is counted and reported (#1326), so a listing that withheld
//!   `node_modules/` is never mistaken for an empty directory.
//! * Withheld dot-entries are counted, and the listing reports them
//!   ("N hidden entries skipped — pass `include_hidden: true`"), so an empty or
//!   short listing is never mistaken for a complete one — the silent-zero
//!   defect `grep` fixed in #1131.

use super::error::{Result, ToolError, resolve_tool_path};
use super::r#trait::{Tool, ToolCapability, ToolExecutionContext, ToolResult};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use tokio::fs;

/// Directories pruned from the recursive walk. The list lives in
/// [`super::PRUNED_TREES`] so `ls`, `grep` and `glob` cannot drift apart, and
/// every prune it causes is COUNTED and reported (#1326). A recursive `ls`
/// over `node_modules` or `target` is never what the caller wanted, and it is
/// what makes the walk unbounded — but a listing that withheld a tree must say
/// so, because otherwise an empty listing reads as an empty directory.
use super::PRUNED_TREES;

/// Hard bound on entries rendered by a recursive walk.
pub(crate) const MAX_ENTRIES: usize = 20_000;

/// Hard bound on wall-clock time for a recursive walk.
pub(crate) const WALK_TIMEOUT: Duration = Duration::from_secs(15);

/// Default depth cap for a recursive walk when the caller does not set one.
/// Deep enough for any real tree, shallow enough that a runaway descent stops.
pub(crate) const DEFAULT_MAX_DEPTH: usize = 20;

/// List directory tool
pub struct LsTool;

#[derive(Debug, Deserialize, Serialize)]
struct LsInput {
    /// Path to list (defaults to current working directory)
    #[serde(default)]
    path: Option<String>,

    /// Include hidden files and descend into hidden directories
    #[serde(default, alias = "show_hidden")]
    include_hidden: bool,

    /// Show detailed information (size, modified time)
    #[serde(default)]
    detailed: bool,

    /// Recursive listing
    #[serde(default)]
    recursive: bool,

    /// Descend into the build/vendor trees pruned by default (#1326)
    #[serde(default)]
    include_skipped_dirs: bool,

    /// Maximum recursion depth (only meaningful with `recursive`)
    #[serde(default)]
    max_depth: Option<usize>,
}

/// Bounds and counters for one recursive walk, so a truncated listing can say
/// what it dropped instead of quietly returning a partial tree.
struct Walk {
    entries: usize,
    deadline: Instant,
    hit_entry_cap: bool,
    hit_timeout: bool,
    hit_depth_cap: bool,
    /// Dot-entries withheld because `include_hidden` was false. Counted so a
    /// short (or empty) listing can say what it declined to show — the silent
    /// zero `grep` already fixed in #1131.
    hidden_skipped: usize,
    /// Build/vendor trees the walk declined to descend into (#1326), counted
    /// per name so the notice can say which trees were withheld.
    skipdirs_pruned: Vec<usize>,
}

impl Walk {
    fn new() -> Self {
        Self {
            entries: 0,
            deadline: Instant::now() + WALK_TIMEOUT,
            hit_entry_cap: false,
            hit_timeout: false,
            hit_depth_cap: false,
            hidden_skipped: 0,
            skipdirs_pruned: vec![0usize; PRUNED_TREES.len()],
        }
    }

    /// True when this entry pushes the walk past one of its hard bounds.
    fn exhausted(&mut self) -> bool {
        self.entries += 1;
        if self.entries > MAX_ENTRIES {
            self.hit_entry_cap = true;
            return true;
        }
        if Instant::now() >= self.deadline {
            self.hit_timeout = true;
            return true;
        }
        false
    }
}

#[async_trait]
impl Tool for LsTool {
    fn name(&self) -> &str {
        "ls"
    }

    fn description(&self) -> &str {
        "List contents of a directory. Shows files and subdirectories with optional details. \
         Recursive listings are bounded (max_depth, entry cap, timeout) and prune build/vendor \
         trees such as target and node_modules unless `include_skipped_dirs` is true — a pruned \
         tree is counted and named in the result."
    }

    fn input_schema(&self) -> Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "path": {
                    "type": "string",
                    "description": "Directory path to list (defaults to current working directory)"
                },
                "include_hidden": {
                    "type": "boolean",
                    "description": "Include hidden (dot) files and descend into hidden (dot) directories",
                    "default": false
                },
                "show_hidden": {
                    "type": "boolean",
                    "description": "Deprecated alias for `include_hidden`",
                    "default": false
                },
                "detailed": {
                    "type": "boolean",
                    "description": "Show detailed information (size, modified time)",
                    "default": false
                },
                "recursive": {
                    "type": "boolean",
                    "description": "List subdirectories recursively",
                    "default": false
                },
                "max_depth": {
                    "type": "integer",
                    "description": "Maximum recursion depth (default 20). Only meaningful with `recursive`.",
                    "minimum": 0
                },
                "include_skipped_dirs": {
                    "type": "boolean",
                    "description": "Descend into the build/vendor trees pruned by default (target/, node_modules/, .git/, dist/, build/, vendor/ and friends). Off by default; the listing counts and names what was pruned whenever this is false.",
                    "default": false
                }
            }
        })
    }

    fn capabilities(&self) -> Vec<ToolCapability> {
        vec![ToolCapability::ReadFiles]
    }

    fn requires_approval(&self) -> bool {
        false // Listing directories is safe
    }

    fn validate_input(&self, input: &Value) -> Result<()> {
        let _: LsInput = serde_json::from_value(input.clone())
            .map_err(|e| ToolError::InvalidInput(format!("Invalid input: {}", e)))?;
        Ok(())
    }

    async fn execute(&self, input: Value, context: &ToolExecutionContext) -> Result<ToolResult> {
        let input: LsInput = serde_json::from_value(input)?;

        // Resolve path (expands leading `~`, absolutes pass through,
        // relatives join to the session working directory).
        let path = if let Some(ref p) = input.path {
            resolve_tool_path(p, &context.working_dir())
        } else {
            context.working_dir()
        };

        // Check if path exists
        if !path.exists() {
            return Ok(ToolResult::error(format!(
                "Path does not exist: {}",
                path.display()
            )));
        }

        // Check if it's a directory
        if !path.is_dir() {
            return Ok(ToolResult::error(format!(
                "Path is not a directory: {}",
                path.display()
            )));
        }

        let mut output = String::new();

        if input.recursive {
            let max_depth = input.max_depth.unwrap_or(DEFAULT_MAX_DEPTH);
            let mut walk = Walk::new();
            Self::list_recursive(&path, &input, &mut output, 0, max_depth, &mut walk).await?;

            // A bounded listing must never read as a complete one.
            if walk.hit_depth_cap {
                output.push_str(&format!(
                    "\n(not descended below depth {max_depth} — pass a larger `max_depth` to go \
                     deeper)"
                ));
            }
            if walk.hit_entry_cap {
                output.push_str(&format!(
                    "\n(stopped after {MAX_ENTRIES} entries — tree too large; pass a narrower \
                     `path` or a smaller `max_depth`)"
                ));
            }
            if walk.hit_timeout {
                output.push_str(&format!(
                    "\n(timed out after {}s — listing is INCOMPLETE; pass a narrower `path` or a \
                     smaller `max_depth`)",
                    WALK_TIMEOUT.as_secs()
                ));
            }
            // A listing that withheld dot-entries is not a complete listing, so
            // it says so in the same words `grep` and `glob` use.
            if walk.hidden_skipped > 0 {
                output.push_str(&super::hidden_skip_notice(walk.hidden_skipped));
            }
            // Same for the build/vendor trees the walk declined to descend into
            // (#1326): an empty or short recursive listing that skipped
            // `node_modules/` is not an empty directory.
            let (pruned, names) = super::skipdir_tally(&walk.skipdirs_pruned, PRUNED_TREES);
            if pruned > 0 {
                output.push_str(&super::skipped_dir_notice(pruned, &names));
            }
        } else {
            let mut hidden_skipped = 0usize;
            self.list_directory(&path, &input, &mut output, &mut hidden_skipped)
                .await?;
            if hidden_skipped > 0 {
                output.push_str(&super::hidden_skip_notice(hidden_skipped));
            }
        }

        Ok(ToolResult::success(output))
    }
}

impl LsTool {
    async fn list_directory(
        &self,
        path: &Path,
        input: &LsInput,
        output: &mut String,
        hidden_skipped: &mut usize,
    ) -> Result<()> {
        let mut read_dir = fs::read_dir(path).await.map_err(ToolError::Io)?;

        let mut entries = Vec::new();
        while let Some(entry) = read_dir.next_entry().await.map_err(ToolError::Io)? {
            entries.push(entry);
        }

        // Sort entries
        entries.sort_by_key(|entry| entry.file_name().into_string().unwrap_or_default());

        let mut dirs = Vec::new();
        let mut files = Vec::new();

        for entry in entries {
            let file_name = entry.file_name().into_string().unwrap_or_default();

            // Skip hidden entries if not requested — and count them, so an
            // empty or short listing is distinguishable from a filtered one.
            if !input.include_hidden && file_name.starts_with('.') {
                *hidden_skipped += 1;
                continue;
            }

            let metadata = entry.metadata().await.map_err(ToolError::Io)?;
            let is_dir = metadata.is_dir();

            let entry_info = if input.detailed {
                let size = metadata.len();
                let modified = metadata
                    .modified()
                    .ok()
                    .and_then(|t| {
                        t.duration_since(std::time::UNIX_EPOCH)
                            .ok()
                            .map(|d| d.as_secs())
                    })
                    .unwrap_or(0);

                let modified_time = chrono::DateTime::from_timestamp(modified as i64, 0)
                    .map(|dt| dt.format("%Y-%m-%d %H:%M:%S").to_string())
                    .unwrap_or_else(|| "unknown".to_string());

                if is_dir {
                    format!("{:>10}  {}  {}/", "<DIR>", modified_time, file_name)
                } else {
                    format!("{:>10}  {}  {}", size, modified_time, file_name)
                }
            } else if is_dir {
                format!("{}/", file_name)
            } else {
                file_name.clone()
            };

            if is_dir {
                dirs.push(entry_info);
            } else {
                files.push(entry_info);
            }
        }

        // Output directories first, then files
        for dir in dirs {
            output.push_str(&dir);
            output.push('\n');
        }
        for file in files {
            output.push_str(&file);
            output.push('\n');
        }

        Ok(())
    }

    fn list_recursive<'a>(
        path: &'a PathBuf,
        input: &'a LsInput,
        output: &'a mut String,
        depth: usize,
        max_depth: usize,
        walk: &'a mut Walk,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<()>> + Send + 'a>> {
        Box::pin(async move {
            let indent = "  ".repeat(depth);

            if depth > 0 {
                output.push_str(&format!("{}{}:\n", indent, path.display()));
            }

            // An unreadable subdirectory is a hole in the listing, not a
            // reason to fail the whole call.
            let mut read_dir = match fs::read_dir(path).await {
                Ok(rd) => rd,
                Err(e) => {
                    if depth == 0 {
                        return Err(ToolError::Io(e));
                    }
                    output.push_str(&format!("{}<unreadable: {}>\n", indent, e));
                    return Ok(());
                }
            };

            let mut entries = Vec::new();
            while let Some(entry) = read_dir.next_entry().await.map_err(ToolError::Io)? {
                entries.push(entry);
            }

            entries.sort_by_key(|entry| entry.file_name().into_string().unwrap_or_default());

            for entry in entries {
                let file_name = entry.file_name().into_string().unwrap_or_default();

                // Same flag governs both the entry and the descent, so a hidden
                // directory's contents are no longer unreachable (#1131 D2).
                // Withheld entries are counted for the same reason `grep` counts
                // them: a silent skip is indistinguishable from an empty tree.
                if !input.include_hidden && file_name.starts_with('.') {
                    walk.hidden_skipped += 1;
                    continue;
                }

                let metadata = match entry.metadata().await {
                    Ok(m) => m,
                    Err(e) => {
                        output.push_str(&format!("{}<unreadable: {}>\n", indent, e));
                        continue;
                    }
                };
                let is_dir = metadata.is_dir();

                // `depth + 1` is the depth of THIS entry; render it only while
                // it is within the cap. Siblings share the depth, so the first
                // one past the cap ends the loop for this directory.
                if depth + 1 > max_depth {
                    walk.hit_depth_cap = true;
                    return Ok(());
                }
                if walk.exhausted() {
                    return Ok(());
                }

                if is_dir {
                    if !input.include_skipped_dirs
                        && let Some(idx) =
                            PRUNED_TREES.iter().position(|d| *d == file_name.as_str())
                    {
                        walk.skipdirs_pruned[idx] += 1;
                        continue;
                    }
                    output.push_str(&format!("{}{}/\n", indent, file_name));
                    // Only descend when the children would still be inside the
                    // cap, so no header is printed for a directory whose
                    // contents are never shown.
                    if depth + 2 <= max_depth {
                        let subdir = entry.path();
                        Self::list_recursive(&subdir, input, output, depth + 1, max_depth, walk)
                            .await?;
                        // A bound hit deeper in the tree stops the whole walk,
                        // not just that subtree.
                        if walk.hit_entry_cap || walk.hit_timeout {
                            return Ok(());
                        }
                    } else {
                        // Declined to descend: say so, because a caller reading
                        // a flat tree cannot tell a leaf from a cut branch.
                        walk.hit_depth_cap = true;
                    }
                } else {
                    output.push_str(&format!("{}{}\n", indent, file_name));
                }
            }

            Ok(())
        })
    }
}
