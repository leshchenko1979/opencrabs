//! Glob Pattern Matching Tool
//!
//! Find files matching glob patterns.
//!
//! #1131 added brace expansion (`{a,b}`), which the schema had advertised since
//! the tool shipped and which `glob::Pattern` has never supported: it treats
//! `{` and `}` as literal characters, so `src/brain/tools/{grep,glob}.rs`
//! matched nothing at all. The expansion is done here, in
//! [`expand_braces`], rather than by switching to `globset` — `globset` is in
//! the tree only as a transitive dependency of `ignore`, and promoting it would
//! mean a `Cargo.lock` regeneration.
//!
//! It also added `respect_gitignore` (default `false`, so nothing changes for
//! existing callers). The walk deliberately ignores `.gitignore` by default: a
//! `*`-style ignore file in `~/.opencrabs` would hide the very files a
//! file-find was asked for.
//!
//! Dot-directories are now pruned under `include_hidden: false`, matching
//! `grep` and `ls`, and every withheld entry is COUNTED and reported
//! ("N hidden entries skipped — pass `include_hidden: true`"). Previously the
//! walk descended into dot-directories unconditionally while filtering dot
//! files silently, so the three tools disagreed about what "hidden" meant and
//! a short result could not be told from a complete one.

use super::error::{Result, ToolError};
use super::r#trait::{Tool, ToolCapability, ToolExecutionContext, ToolResult};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::PathBuf;

/// Glob pattern matching tool
pub struct GlobTool;

#[derive(Debug, Deserialize, Serialize)]
struct GlobInput {
    /// Glob pattern to match
    pattern: String,

    /// Base directory for search (defaults to working directory)
    #[serde(default)]
    base_dir: Option<String>,

    /// Maximum number of results to return
    #[serde(default)]
    limit: Option<usize>,

    /// Include hidden files
    #[serde(default)]
    include_hidden: bool,

    /// Descend into the build/vendor trees pruned by default (#1326)
    #[serde(default)]
    include_skipped_dirs: bool,

    /// Honour `.gitignore` / `.ignore` files while walking
    #[serde(default)]
    respect_gitignore: bool,
}

/// Expand `{a,b,c}` alternations into a list of plain glob patterns.
///
/// `*.{rs,md}` becomes `["*.rs", "*.md"]`; nested groups
/// (`src/{a,{b,c}}/*.rs`) expand recursively. A brace group with no top-level
/// comma is **not** an alternation — bash leaves `{a}` literal — so it is
/// returned unchanged. An unterminated `{` is also left alone: silently
/// rewriting a malformed pattern would hide the caller's mistake.
///
/// Returns at least one pattern, so callers can always iterate.
pub fn expand_braces(pattern: &str) -> Vec<String> {
    match find_brace_group(pattern) {
        None => vec![pattern.to_string()],
        Some((start, end, alternatives)) => {
            let prefix = &pattern[..start];
            let suffix = &pattern[end + 1..];
            let mut out = Vec::new();
            for alt in alternatives {
                let candidate = format!("{prefix}{alt}{suffix}");
                for expanded in expand_braces(&candidate) {
                    if !out.contains(&expanded) {
                        out.push(expanded);
                    }
                }
            }
            out
        }
    }
}

/// Locate the first brace group that is a real alternation.
///
/// Returns `(open_index, close_index, alternatives)`, where the indices span
/// `{` through `}` inclusive. `None` when there is no `{`, when a group is
/// unterminated, or when the first group has no top-level comma.
fn find_brace_group(pattern: &str) -> Option<(usize, usize, Vec<String>)> {
    let bytes = pattern.as_bytes();
    let mut open = None;
    let mut depth = 0usize;

    for (i, &b) in bytes.iter().enumerate() {
        match b {
            b'{' => {
                if open.is_none() {
                    open = Some(i);
                }
                depth += 1;
            }
            b'}' => {
                let Some(start) = open else { continue };
                depth -= 1;
                if depth == 0 {
                    let alternatives = split_top_level(&pattern[start + 1..i]);
                    // A single alternative with no comma is literal braces.
                    if alternatives.len() > 1 {
                        return Some((start, i, alternatives));
                    }
                    // Not an alternation: keep looking past this group.
                    open = None;
                }
            }
            _ => {}
        }
    }

    None
}

/// Split a brace body on commas that are not inside a nested brace group.
fn split_top_level(body: &str) -> Vec<String> {
    let mut parts = Vec::new();
    let mut depth = 0usize;
    let mut current = String::new();

    for ch in body.chars() {
        match ch {
            '{' => {
                depth += 1;
                current.push(ch);
            }
            '}' => {
                depth = depth.saturating_sub(1);
                current.push(ch);
            }
            ',' if depth == 0 => {
                parts.push(std::mem::take(&mut current));
            }
            _ => current.push(ch),
        }
    }
    parts.push(current);
    parts
}

#[async_trait]
impl Tool for GlobTool {
    fn name(&self) -> &str {
        "glob"
    }

    fn description(&self) -> &str {
        "Find files matching a glob pattern. Supports wildcards: * (any chars), ** (recursive \
         directories), ? (single char), [abc] (char class), and {a,b} alternation. When entries are \
         skipped — hidden dot-entries, or the build/vendor trees (`target/`, `node_modules/`, \
         `.git/`, …) pruned by default unless `include_skipped_dirs` is true — the result says how \
         many and names them."
    }

    fn input_schema(&self) -> Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "pattern": {
                    "type": "string",
                    "description": "Glob pattern (e.g., '**/*.rs', 'src/**/*.test.js', '*.{md,txt}')"
                },
                "base_dir": {
                    "type": "string",
                    "description": "Base directory for search (defaults to working directory)"
                },
                "limit": {
                    "type": "integer",
                    "description": "Maximum number of results to return",
                    "minimum": 1
                },
                "include_hidden": {
                    "type": "boolean",
                    "description": "Include hidden files (dot-files and dot-directories, both pruned when false)",
                    "default": false
                },
                "include_skipped_dirs": {
                    "type": "boolean",
                    "description": "Search inside the build/vendor trees pruned by default (target/, node_modules/, .git/, dist/, build/, vendor/ and friends). Off by default; the result counts and names what was pruned whenever this is false.",
                    "default": false
                },
                "respect_gitignore": {
                    "type": "boolean",
                    "description": "Honour .gitignore/.ignore files while walking. Off by default: an ignore file must not hide the files a find was asked for.",
                    "default": false
                }
            },
            "required": ["pattern"]
        })
    }

    fn capabilities(&self) -> Vec<ToolCapability> {
        vec![ToolCapability::ReadFiles]
    }

    fn requires_approval(&self) -> bool {
        false // Pattern matching is safe
    }

    fn validate_input(&self, input: &Value) -> Result<()> {
        let input: GlobInput = serde_json::from_value(input.clone())
            .map_err(|e| ToolError::InvalidInput(format!("Invalid input: {}", e)))?;

        if input.pattern.trim().is_empty() {
            return Err(ToolError::InvalidInput(
                "Pattern cannot be empty".to_string(),
            ));
        }

        Ok(())
    }

    async fn execute(&self, input: Value, context: &ToolExecutionContext) -> Result<ToolResult> {
        let input: GlobInput = serde_json::from_value(input)?;

        // Resolve base directory (tilde expansion + absolute/relative resolution).
        let base_dir = if let Some(ref dir) = input.base_dir {
            super::error::resolve_tool_path(dir, &context.working_dir())
        } else {
            context.working_dir()
        };

        if !base_dir.exists() {
            return Ok(ToolResult::error(format!(
                "Base directory does not exist: {}",
                base_dir.display()
            )));
        }

        // Compile the pattern(s) once and match each against every walked path,
        // rather than letting the `glob` crate drive the filesystem walk. The
        // crate's walk follows symlinks (a loop hangs forever), has no time or
        // entry bound, and runs synchronously on the async executor — a `**`
        // from a large home dir once hung for 16+ minutes in production.
        //
        // Brace alternation (#1131 C1) expands to N plain patterns matched
        // with OR semantics; a single pattern compiles to a one-element list.
        let patterns: Vec<glob::Pattern> = expand_braces(&input.pattern)
            .iter()
            .map(|p| {
                glob::Pattern::new(p)
                    .map_err(|e| ToolError::InvalidInput(format!("Invalid glob pattern: {}", e)))
            })
            .collect::<Result<Vec<_>>>()?;

        let include_hidden = input.include_hidden;
        let include_skipped_dirs = input.include_skipped_dirs;
        let respect_gitignore = input.respect_gitignore;
        let limit = input.limit;
        let base = base_dir.clone();

        // Hard bounds so a pathological tree can't hang the agent.
        const MAX_ENTRIES: usize = 500_000;
        const WALK_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

        // Pruned dot-directories are COUNTED, exactly as `grep` counts them.
        // The defect this closes is the silent zero: `.github/workflows` is
        // invisible by default, and without a tally a genuine "no files" is
        // indistinguishable from "everything worth finding was skipped". A
        // zero that skipped something must say so.
        let hidden_pruned = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let hidden_pruned_in_filter = std::sync::Arc::clone(&hidden_pruned);

        // Pruned build/vendor trees are COUNTED too (#1326), one counter per
        // name so the notice can say which trees were declined. `glob` used to
        // carry a stale four-name copy of the list `grep`/`ls` share, so the
        // three tools disagreed about what was searchable; it now reads the
        // same [`super::PRUNED_TREES`].
        let skipdir_counts: std::sync::Arc<Vec<std::sync::atomic::AtomicUsize>> =
            std::sync::Arc::new(
                (0..super::PRUNED_TREES.len())
                    .map(|_| std::sync::atomic::AtomicUsize::new(0))
                    .collect(),
            );
        let skipdir_counts_in_filter = std::sync::Arc::clone(&skipdir_counts);

        // The walk is blocking — run it off the async executor.
        let walk = tokio::task::spawn_blocking(move || {
            use ignore::WalkBuilder;
            let mut builder = WalkBuilder::new(&base);
            builder
                // NEVER follow symlinks — this is the loop that hung for minutes.
                .follow_links(false)
                // Descend into dot-directories; the prune below decides which,
                // so the depth-0 root stays reachable even when it is itself a
                // dot-directory (`base_dir: "~/.opencrabs"`).
                .hidden(false)
                // Gitignore handling is opt-in: a `.gitignore` (e.g. the `*` one
                // in ~/.opencrabs) must not hide the very files we seek.
                .git_ignore(respect_gitignore)
                .git_global(respect_gitignore)
                .git_exclude(respect_gitignore)
                .ignore(respect_gitignore)
                .parents(false)
                // Prune notorious heavyweight dirs that blow up walk time and are
                // never what a file-find wants — and, when they were not asked
                // for, prune dot-DIRECTORIES too. `filter_entry` prunes the whole
                // subtree, so a skipped directory costs one stat instead of a
                // full descent.
                //
                // Pruned dot-directories are COUNTED (into the same counter the
                // dot-FILE filter below feeds): a zero that skipped
                // `.github/workflows` must be distinguishable from a genuine
                // zero, which is the #1131 defect `grep` already fixed.
                .filter_entry(move |e| {
                    if e.depth() == 0 {
                        return true;
                    }
                    // `to_str()` is `Option<&str>`; a non-UTF-8 name simply is
                    // not one of the names we prune on.
                    let Some(name) = e.file_name().to_str() else {
                        return true;
                    };
                    if !include_skipped_dirs
                        && let Some(idx) = super::PRUNED_TREES.iter().position(|d| *d == name)
                    {
                        skipdir_counts_in_filter[idx]
                            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        return false;
                    }
                    // Prune dot-DIRECTORIES here (the subtree is the expensive
                    // part) and let dot-FILES fall through to the loop, which
                    // counts them into the same tally.
                    if !include_hidden
                        && name.starts_with('.')
                        && e.file_type().is_some_and(|t| t.is_dir())
                    {
                        hidden_pruned_in_filter.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        return false;
                    }
                    true
                });

            let mut matches: Vec<PathBuf> = Vec::new();
            let mut scanned = 0usize;
            let mut truncated = false;
            for dent in builder.build() {
                scanned += 1;
                if scanned > MAX_ENTRIES {
                    truncated = true;
                    break;
                }
                let dent = match dent {
                    Ok(d) => d,
                    Err(e) => {
                        tracing::warn!("glob: error reading entry: {}", e);
                        continue;
                    }
                };
                let path = dent.path();
                let rel = path.strip_prefix(&base).unwrap_or(path);
                if !patterns.iter().any(|p| p.matches_path(rel)) {
                    continue;
                }
                // Preserve the original "skip dot-FILES unless include_hidden"
                // behaviour (filters the final component only, not parent dirs).
                // A withheld dot-file is counted into the same tally as the
                // pruned dot-directories, so neither is silently dropped: the
                // count is "results withheld", which is exactly what a caller
                // needs in order to distrust a short answer.
                if !include_hidden
                    && path
                        .file_name()
                        .and_then(|n| n.to_str())
                        .map(|s| s.starts_with('.'))
                        .unwrap_or(false)
                {
                    hidden_pruned.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    continue;
                }
                matches.push(path.to_path_buf());
                if let Some(limit) = limit
                    && matches.len() >= limit
                {
                    break;
                }
            }
            (
                matches,
                truncated,
                hidden_pruned.load(std::sync::atomic::Ordering::Relaxed),
                skipdir_counts
                    .iter()
                    .map(|c| c.load(std::sync::atomic::Ordering::Relaxed))
                    .collect::<Vec<usize>>(),
            )
        });

        let walk_result = tokio::time::timeout(WALK_TIMEOUT, walk).await;
        let (mut matches, truncated, hidden_pruned, skipdir_per_name) = match walk_result {
            Ok(Ok(result)) => result,
            Ok(Err(e)) => {
                return Ok(ToolResult::error(format!("glob walk failed: {e}")));
            }
            Err(_) => {
                return Ok(ToolResult::error(format!(
                    "glob timed out after {}s scanning '{}'. The tree is too large — \
                     narrow the pattern or pass a more specific `base_dir`.",
                    WALK_TIMEOUT.as_secs(),
                    base_dir.display()
                )));
            }
        };

        // One tally per pruned-tree name, folded the same way `grep` does it.
        let (skipdirs_pruned, skipdirs_names) =
            super::skipdir_tally(&skipdir_per_name, super::PRUNED_TREES);

        if matches.is_empty() {
            // A zero that skipped something is not a clean zero (#1131, #1326):
            // say what was pruned, so the caller can tell "nothing there" from
            // "everything worth finding was hidden or never walked".
            let mut message = format!("No files found matching pattern: {}", input.pattern);
            if hidden_pruned > 0 {
                message.push_str(&super::hidden_skip_notice(hidden_pruned));
            }
            if skipdirs_pruned > 0 {
                message.push_str(&super::skipped_dir_notice(skipdirs_pruned, &skipdirs_names));
            }
            if truncated {
                message.push_str(&format!(
                    "\n(Stopped after scanning {MAX_ENTRIES} entries — the walk did not finish, \
                     so this zero is a lower bound, not a proven absence)"
                ));
            }
            return Ok(ToolResult::success(message));
        }

        // Sort matches for consistent output
        matches.sort();

        // Format output
        let mut output = format!(
            "Found {} files matching '{}':\n\n",
            matches.len(),
            input.pattern
        );

        for path in &matches {
            // Make path relative to base_dir for cleaner output
            let display_path = path
                .strip_prefix(&base_dir)
                .unwrap_or(path)
                .display()
                .to_string();
            output.push_str(&format!("  {}\n", display_path));
        }

        if let Some(limit) = input.limit
            && matches.len() >= limit
        {
            output.push_str(&format!("\n(Limited to {} results)", limit));
        }

        if truncated {
            output.push_str(&format!(
                "\n(Stopped after scanning {MAX_ENTRIES} entries — tree too large; \
                 narrow the pattern or pass a more specific base_dir)"
            ));
        }

        // What the walk declined to look at. The hidden tally is stated on
        // every result (a short answer must say it is short); the pruned-tree
        // notice only on a zero, where it is the whole evidence that the walk
        // did not look (#1326).
        if hidden_pruned > 0 {
            output.push_str(&super::hidden_skip_notice(hidden_pruned));
        }

        Ok(ToolResult::success(output))
    }
}
