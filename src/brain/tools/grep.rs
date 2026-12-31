//! Grep Content Search Tool
//!
//! Search file contents for matching patterns.
//!
//! #1131 brought this tool to parity with `grep -rn` on four measured defects:
//!
//! * **dot-directories were skipped with no override** — `.github/workflows`
//!   returned a silent zero for a string that is plainly there. `include_hidden`
//!   (default `false`) now descends into dot-directories; `.git`, `target`,
//!   `node_modules` and friends stay pruned either way ([`super::PRUNED_TREES`]),
//!   and every such prune is COUNTED and reported (#1326).
//! * **unreadable/binary files vanished** — they are counted now, and the count
//!   rides in the summary, because a zero with 500 unreadable files in it is not
//!   a zero.
//! * **output was two lines per hit** (`path:LINE:` newline `> text`), which
//!   doubled the bytes and made the result unparseable by `cut`/`awk`. One line
//!   per hit now: `path:line:text`; context lines use `path-line-text`, the same
//!   shape `grep -C` prints.
//! * **results were unordered**, so `limit` truncation was non-deterministic.
//!   Hits are sorted by path then line before `limit` is applied.
//!
//! The reported total was also fabricated: the old loop returned as soon as
//! `matches.len()` reached `limit`, one iteration *after* incrementing the
//! counter, so `grep(limit=10)` printed "11 total" whatever the real count was
//! (limit=50 printed "51"). Counting now runs to the end of the scan, and the
//! summary says "at least N" whenever a bound (entry cap, timeout) stopped it.
//!
//! `file_pattern` is brace-aware (`*.{rs,md}`) via the shared
//! [`super::glob::expand_braces`] helper — no new dependency, no lock change.
//!
//! The walk keeps the bounds `glob.rs` gained after a 16-minute production
//! hang: symlinks are never followed, entries and wall-clock time are capped,
//! and every cap is reported rather than silently truncating.

use super::error::{Result, ToolError};
use super::glob::expand_braces;
use super::r#trait::{Tool, ToolCapability, ToolExecutionContext, ToolResult};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// Directories that are almost never useful to grep through. Applied at every
/// depth, with or without `include_hidden`. The list itself lives in
/// [`super::PRUNED_TREES`] so the three walkers cannot drift apart; every
/// prune it causes is COUNTED and reported (#1326) — a zero that never
/// entered `node_modules/` is not a proven absence.
use super::PRUNED_TREES;

/// Hard bound on directory entries visited. Mirrors `glob.rs`: a pathological
/// tree must not be able to hang the turn, and a truncated scan says so instead
/// of returning a confident zero.
pub(crate) const MAX_ENTRIES: usize = 500_000;

/// Hard bound on wall-clock time for the walk, same reasoning as
/// [`MAX_ENTRIES`].
pub(crate) const WALK_TIMEOUT: Duration = Duration::from_secs(30);

/// Files above this size are skipped and counted. Reading a multi-gigabyte
/// file whole is a hang, not a search; no source file is anywhere near this.
pub(crate) const MAX_FILE_BYTES: u64 = 64 * 1024 * 1024;

/// Cap on hits held in memory. The *count* keeps going past this, so the
/// reported total stays honest while memory stays bounded.
pub(crate) const MAX_COLLECTED_MATCHES: usize = 100_000;

/// Grep search tool
pub struct GrepTool;

#[derive(Debug, Deserialize, Serialize)]
struct GrepInput {
    /// Pattern to search for
    pattern: String,

    /// Path to search (file or directory)
    #[serde(default)]
    path: Option<String>,

    /// Use regex instead of literal string
    #[serde(default)]
    regex: bool,

    /// Case insensitive search
    #[serde(default)]
    case_insensitive: bool,

    /// Show line numbers
    #[serde(default = "default_true")]
    line_numbers: bool,

    /// Context lines to show before and after match
    #[serde(default)]
    context: Option<usize>,

    /// File pattern to filter (e.g., "*.rs")
    #[serde(default)]
    file_pattern: Option<String>,

    /// Maximum number of matches to return
    #[serde(default)]
    limit: Option<usize>,

    /// Descend into hidden (dot) files and directories
    #[serde(default)]
    include_hidden: bool,

    /// Descend into the build/vendor trees pruned by default (#1326)
    #[serde(default)]
    include_skipped_dirs: bool,
}

fn default_true() -> bool {
    true
}

/// The rendering knobs, copied out of [`GrepInput`] so the walk can run on a
/// blocking thread without borrowing the request.
#[derive(Debug, Clone, Copy)]
struct Opts {
    line_numbers: bool,
    context: Option<usize>,
    include_hidden: bool,
    include_skipped_dirs: bool,
}

/// One matching line, pre-rendered, plus the sort key that makes `limit`
/// truncation deterministic (#1131 A3).
struct Hit {
    path: PathBuf,
    line: usize,
    rendered: String,
}

/// Everything one scan learned, including what it could *not* read. Built on a
/// blocking thread, rendered on the async one.
#[derive(Default)]
struct Report {
    hits: Vec<Hit>,
    total_matches: usize,
    files_scanned: usize,
    files_binary: usize,
    files_unreadable: usize,
    dirs_unreadable: usize,
    /// Dot-entries and dot-directories the walk declined to enter because
    /// `include_hidden` was false. Reported because a zero that skipped
    /// `.github/workflows` is not a zero (#1131 A1).
    hidden_skipped: usize,
    /// Build/vendor trees the walk declined to enter (#1326). Counted, and the
    /// pruned names kept, because a zero that never looked inside
    /// `node_modules/` or `target/` is not a proven absence.
    skipdirs_skipped: usize,
    skipdirs_pruned: Vec<&'static str>,
    files_too_large: usize,
    entries: usize,
    stopped_entries: bool,
    stopped_time: bool,
    hits_capped: bool,
}

impl Report {
    /// True when the *count* is exact: neither bound stopped the walk. A
    /// dropped render (`hits_capped`) does not affect the count, only the body.
    fn count_is_exact(&self) -> bool {
        !self.stopped_entries && !self.stopped_time
    }
}

#[async_trait]
impl Tool for GrepTool {
    fn name(&self) -> &str {
        "grep"
    }

    fn description(&self) -> &str {
        "Search for patterns in file contents. Supports literal string or regex search, one line per \
         hit (`path:line:text`), and optional context lines. Hidden (dot) files and directories are \
         skipped unless `include_hidden` is true; `.git`, `target`, `node_modules` and similar \
         build/vendor trees are skipped unless `include_skipped_dirs` is true, and the result counts \
         and names what it pruned. Results are sorted by path then line. `a|b` is \
         matched as alternation even with `regex` off."
    }

    fn input_schema(&self) -> Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "pattern": {
                    "type": "string",
                    "description": "Pattern to search for (literal string or regex)"
                },
                "path": {
                    "type": "string",
                    "description": "File or directory to search (defaults to working directory)"
                },
                "regex": {
                    "type": "boolean",
                    "description": "Treat pattern as regex instead of literal string",
                    "default": false
                },
                "case_insensitive": {
                    "type": "boolean",
                    "description": "Case insensitive search",
                    "default": false
                },
                "line_numbers": {
                    "type": "boolean",
                    "description": "Show line numbers in results",
                    "default": true
                },
                "context": {
                    "type": "integer",
                    "description": "Number of context lines to show before and after each match (context lines print as 'path-line-text')",
                    "minimum": 0
                },
                "file_pattern": {
                    "type": "string",
                    "description": "File pattern to filter, matched against the file name and the path relative to 'path' (e.g. '*.rs', '*.{js,ts}')"
                },
                "limit": {
                    "type": "integer",
                    "description": "Maximum number of matches to return (default 200); the summary still reports the true total",
                    "minimum": 1
                },
                "include_hidden": {
                    "type": "boolean",
                    "description": "Descend into hidden (dot) directories and search hidden (dot) files. Off by default, so '.github/workflows' is invisible without it. '.git', 'target', 'node_modules' stay skipped unless include_skipped_dirs is true.",
                    "default": false
                },
                "include_skipped_dirs": {
                    "type": "boolean",
                    "description": "Search inside the build/vendor trees pruned by default (target/, node_modules/, .git/, dist/, build/, vendor/ and friends). Off by default; the result counts and names what was pruned whenever this is false.",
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
        false // Searching is safe
    }

    fn validate_input(&self, input: &Value) -> Result<()> {
        let input: GrepInput = serde_json::from_value(input.clone())
            .map_err(|e| ToolError::InvalidInput(format!("Invalid input: {}", e)))?;

        if input.pattern.trim().is_empty() {
            return Err(ToolError::InvalidInput(
                "Pattern cannot be empty".to_string(),
            ));
        }

        Ok(())
    }

    async fn execute(&self, input: Value, context: &ToolExecutionContext) -> Result<ToolResult> {
        let mut input: GrepInput = serde_json::from_value(input)?;

        // Default limit to prevent runaway output
        if input.limit.is_none() {
            input.limit = Some(200);
        }

        // Build regex pattern. `a|b` with `regex` off is switched to regex up
        // front, never retried after a miss (#1272): a literal search for
        // alternation is *known* to be empty — `|` is escaped, so it can only
        // ever match those three characters — and a second scan on every miss
        // would double the work for a result we could have predicted.
        let alternation = !input.regex && alternation_only(&input.pattern);
        let pattern_str = if input.regex || alternation {
            input.pattern.clone()
        } else {
            regex::escape(&input.pattern)
        };

        let regex = build_regex(&pattern_str, input.case_insensitive)?;

        // Resolve search path (tilde expansion + absolute/relative resolution).
        let search_path = if let Some(ref p) = input.path {
            super::error::resolve_tool_path(p, &context.working_dir())
        } else {
            context.working_dir()
        };

        if !search_path.exists() {
            return Ok(ToolResult::error(format!(
                "Path does not exist: {}",
                search_path.display()
            )));
        }

        // Compile the file filter once, brace-aware (#1131 B2).
        let mut file_patterns: Vec<glob::Pattern> = Vec::new();
        if let Some(ref raw) = input.file_pattern {
            for expanded in expand_braces(raw) {
                let compiled = glob::Pattern::new(&expanded).map_err(|e| {
                    ToolError::InvalidInput(format!("Invalid file pattern '{}': {}", expanded, e))
                })?;
                file_patterns.push(compiled);
            }
        }

        let opts = Opts {
            line_numbers: input.line_numbers,
            context: input.context,
            include_hidden: input.include_hidden,
            include_skipped_dirs: input.include_skipped_dirs,
        };

        // The walk is blocking — run it off the async executor, exactly as
        // `glob.rs` does after its 16-minute hang.
        let root = search_path.clone();
        let scan = tokio::task::spawn_blocking(move || {
            // ONE scan. The alternation case was already compiled as a regex
            // above, so there is nothing to re-run on a miss (#1272).
            scan_tree(root, &regex, &file_patterns, opts)
        });

        // Backstop: the inner loop checks the same deadline, so this only fires
        // if a single filesystem call blocks past it (a stuck network mount).
        let mut report =
            match tokio::time::timeout(WALK_TIMEOUT + Duration::from_secs(5), scan).await {
                Ok(Ok(report)) => report,
                Ok(Err(join)) => {
                    return Ok(ToolResult::error(format!(
                        "grep scan task failed: {}",
                        join
                    )));
                }
                Err(_) => {
                    return Ok(ToolResult::error(format!(
                        "grep timed out after {}s scanning '{}'. The tree is too large or a \
                     filesystem call is stuck — narrow `path` or pass a more specific \
                     `file_pattern`.",
                        WALK_TIMEOUT.as_secs(),
                        search_path.display()
                    )));
                }
            };

        Ok(ToolResult::success(render(&input, &mut report)))
    }
}

/// Compile `pattern` for matching, honouring case-insensitivity (#1272).
fn build_regex(pattern: &str, case_insensitive: bool) -> Result<regex::Regex> {
    let built = if case_insensitive {
        regex::RegexBuilder::new(pattern)
            .case_insensitive(true)
            .build()
    } else {
        regex::Regex::new(pattern)
    };
    built.map_err(|e| ToolError::InvalidInput(format!("Invalid pattern: {}", e)))
}

/// True when `pattern` uses `|` and no other regex metacharacter — the band
/// where a literal search is certainly a mistake and the regex reading is
/// unambiguous (#1272).
pub(crate) fn alternation_only(pattern: &str) -> bool {
    pattern.contains('|')
        && !pattern.chars().any(|c| {
            matches!(
                c,
                '\\' | '.' | '(' | ')' | '[' | ']' | '{' | '}' | '*' | '+' | '?' | '^' | '$'
            )
        })
}

/// Walk `root` and collect every matching line. Blocking on purpose: it is
/// driven from [`tokio::task::spawn_blocking`], so the async executor is never
/// held hostage by a slow tree.
fn scan_tree(
    root: PathBuf,
    regex: &regex::Regex,
    file_patterns: &[glob::Pattern],
    opts: Opts,
) -> Report {
    let mut report = Report::default();
    let deadline = Instant::now() + WALK_TIMEOUT;

    // A single file is searched directly — no walker, no pruning.
    if root.is_file() {
        report.entries = 1;
        scan_file(&root, &root, regex, file_patterns, opts, &mut report);
        return report;
    }

    let base = root.clone();
    let include_hidden = opts.include_hidden;
    let include_skipped_dirs = opts.include_skipped_dirs;

    // `filter_entry` is a pure predicate, so what it prunes is tallied through
    // a shared counter and folded into the report after the walk. It must be
    // `Send + Sync` because `WalkBuilder` requires that of its filter.
    let hidden_skipped = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    // Cloned into the filter closure, which must own what it captures; the
    // outer handle stays valid for the tally afterwards.
    let hidden_skipped_in_filter = std::sync::Arc::clone(&hidden_skipped);

    // One counter per pruned-tree name, so the notice can say WHICH trees the
    // walk declined rather than only how many (#1326).
    let skipdir_counts: std::sync::Arc<Vec<std::sync::atomic::AtomicUsize>> = std::sync::Arc::new(
        (0..PRUNED_TREES.len())
            .map(|_| std::sync::atomic::AtomicUsize::new(0))
            .collect(),
    );
    let skipdir_counts_in_filter = std::sync::Arc::clone(&skipdir_counts);

    let mut builder = ignore::WalkBuilder::new(&root);
    builder
        // NEVER follow symlinks: a loop otherwise never terminates.
        .follow_links(false)
        // Descend into dot-directories (the override for #1131 A1) and disable
        // every gitignore source, because a `.gitignore` (or the `*` one in
        // ~/.opencrabs) must not hide the very files we were asked to search.
        .hidden(false)
        .git_ignore(false)
        .git_global(false)
        .git_exclude(false)
        .ignore(false)
        .parents(false)
        // Prune build/vendor trees, and dot-directories when they were not
        // asked for. `filter_entry` prunes the whole subtree, so a skipped
        // directory costs one stat instead of a full descent.
        //
        // Pruned dot-directories are COUNTED: a zero that skipped
        // `.github/workflows` is the headline defect in #1131, and it must be
        // distinguishable from a genuine zero.
        .filter_entry(move |e| {
            if e.depth() == 0 {
                return true;
            }
            // `to_str()` is `Option<&str>`; a non-UTF-8 name simply is not one
            // of the names we prune on.
            let Some(name) = e.file_name().to_str() else {
                return true;
            };
            if !include_skipped_dirs && let Some(idx) = PRUNED_TREES.iter().position(|d| *d == name)
            {
                skipdir_counts_in_filter[idx].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                return false;
            }
            // Prune dot-DIRECTORIES here (the subtree is the expensive part)
            // and let dot-FILES fall through to the loop, which counts them
            // into the same tally.
            if !include_hidden && name.starts_with('.') && e.file_type().is_some_and(|t| t.is_dir())
            {
                hidden_skipped_in_filter.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                return false;
            }
            true
        });

    for dent in builder.build() {
        report.entries += 1;
        if report.entries > MAX_ENTRIES {
            report.stopped_entries = true;
            break;
        }
        if Instant::now() >= deadline {
            report.stopped_time = true;
            break;
        }

        let dent = match dent {
            Ok(d) => d,
            // An unreadable directory is a hole in the answer, so it is counted
            // rather than dropped (#1131 A2).
            Err(_) => {
                report.dirs_unreadable += 1;
                continue;
            }
        };

        // Depth 0 is the root itself, which the filter already admitted.
        if dent.depth() == 0 {
            continue;
        }

        let Some(file_type) = dent.file_type() else {
            continue;
        };
        if file_type.is_dir() {
            continue;
        }

        let path = dent.path();

        // `filter_entry` prunes dot-DIRECTORIES (counted there); dot-FILES are
        // filtered here so the one flag means the same thing in `grep`, `glob`
        // and `ls`. Both paths feed the same counter.
        if !include_hidden
            && path
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with('.'))
        {
            report.hidden_skipped += 1;
            continue;
        }

        if file_type.is_file() {
            scan_file(path, &base, regex, file_patterns, opts, &mut report);
        } else if file_type.is_symlink() && path.is_file() {
            // A symlink to a regular file is searched (the old
            // `path.is_file()` followed it); a symlink to a directory is not
            // descended into, because that is the loop.
            scan_file(path, &base, regex, file_patterns, opts, &mut report);
        }
    }

    report.hidden_skipped += hidden_skipped.load(std::sync::atomic::Ordering::Relaxed);

    // Fold the pruned-tree tally in exactly as the hidden tally is folded in:
    // a zero that never entered `node_modules/` or `target/` is not a proven
    // absence (#1326).
    let per_name: Vec<usize> = skipdir_counts
        .iter()
        .map(|c| c.load(std::sync::atomic::Ordering::Relaxed))
        .collect();
    let (skipped, names) = super::skipdir_tally(&per_name, PRUNED_TREES);
    report.skipdirs_skipped += skipped;
    report.skipdirs_pruned = names;

    report
}

/// Search one file, counting it in the report either way.
fn scan_file(
    path: &Path,
    root: &Path,
    regex: &regex::Regex,
    file_patterns: &[glob::Pattern],
    opts: Opts,
    report: &mut Report,
) {
    // File pattern filter: matched against the file name AND the path relative
    // to the search root, so both `*.rs` and `src/**/*.rs` work.
    if !file_patterns.is_empty() {
        let file_name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
        let rel = path.strip_prefix(root).unwrap_or(path);
        let matched = file_patterns
            .iter()
            .any(|pattern| pattern.matches(file_name) || pattern.matches_path(rel));
        if !matched {
            return;
        }
    }

    // A grep that reads a multi-gigabyte file whole is a hang wearing a
    // result. The cap is generous enough that no source file approaches it,
    // and a skipped file is counted rather than dropped.
    if let Ok(md) = std::fs::metadata(path)
        && md.len() > MAX_FILE_BYTES
    {
        report.files_too_large += 1;
        return;
    }

    // Read bytes first so an unreadable file and a binary file are counted
    // apart: they mean different things to whoever reads the summary.
    let bytes = match std::fs::read(path) {
        Ok(b) => b,
        Err(_) => {
            report.files_unreadable += 1;
            return;
        }
    };
    let content = match String::from_utf8(bytes) {
        Ok(c) => c,
        Err(_) => {
            report.files_binary += 1;
            return;
        }
    };
    report.files_scanned += 1;

    let lines: Vec<&str> = content.lines().collect();

    for (idx, line) in lines.iter().enumerate() {
        if !regex.is_match(line) {
            continue;
        }
        // Count every match, even past the render cap, so the total in the
        // summary is a real number rather than an artefact of `limit`.
        report.total_matches += 1;
        if report.hits.len() >= MAX_COLLECTED_MATCHES {
            report.hits_capped = true;
            continue;
        }
        report.hits.push(Hit {
            path: path.to_path_buf(),
            line: idx + 1,
            rendered: render_hit(path, &lines, idx, opts),
        });
    }
}

/// Body of the result: one line per hit, sorted, truncated to `limit`, with a
/// summary that never claims more certainty than the scan has.
fn render(input: &GrepInput, report: &mut Report) -> String {
    // Deterministic truncation (#1131 A3): readdir order must not decide which
    // matches survive `limit`.
    report
        .hits
        .sort_by(|a, b| a.path.cmp(&b.path).then(a.line.cmp(&b.line)));

    let limit = input.limit.unwrap_or(usize::MAX);
    let shown = report.hits.len().min(limit);
    let total = report.total_matches;
    let exact = report.count_is_exact();

    let mut out = if total == 0 {
        format!("No matches found for pattern: '{}'", input.pattern)
    } else {
        // With `context` each hit is a multi-line block; `--` between blocks is
        // what `grep -C` prints and keeps two adjacent blocks distinguishable.
        let separator = if input.context.is_some() {
            "\n--\n"
        } else {
            "\n"
        };
        report
            .hits
            .iter()
            .take(shown)
            .map(|hit| hit.rendered.as_str())
            .collect::<Vec<_>>()
            .join(separator)
    };

    // Summary. `total` is exact only when the scan completed; otherwise it is a
    // lower bound and says so — a fabricated exact count is worse than an
    // honest floor.
    if total == 0 {
        // A zero is exact only when the walk both completed AND looked
        // everywhere PRUNED_TREES allows. Neither holds when a bound stopped
        // the scan or a build/vendor tree was pruned (#1326), so the line
        // states a floor here exactly as its sibling branch below does.
        if exact {
            out.push_str(&format!(
                "\n\n(0 matches in {} file{})",
                report.files_scanned,
                plural(report.files_scanned)
            ));
        } else {
            out.push_str(&format!(
                "\n\n(0 matches in {} file{} scanned so far — the walk was stopped \
                 before it finished, so this is NOT a proven absence)",
                report.files_scanned,
                plural(report.files_scanned)
            ));
        }
    } else if shown < total || !exact {
        out.push_str(&format!(
            "\n\n({} shown of {}{} matches, sorted by path then line)",
            shown,
            if exact { "" } else { "at least " },
            total
        ));
    } else {
        out.push_str(&format!(
            "\n\n({} match{} in {} file{})",
            total,
            if total == 1 { "" } else { "es" },
            report.files_scanned,
            plural(report.files_scanned)
        ));
    }

    // Build/vendor trees the walk never entered (#1326). `target/` and
    // `vendor/` are exactly where a dependency's source lives, so a zero
    // produced by declining to look is not the same claim as a zero produced
    // by looking — the count and the pruned names are what tell them apart.
    //
    // Stated on the zero branch only: a match found elsewhere already proves
    // the walk reached the tree, and a notice on every successful search would
    // be noise the caller learns to ignore.
    if total == 0 && report.skipdirs_skipped > 0 {
        out.push_str(&super::skipped_dir_notice(
            report.skipdirs_skipped,
            &report.skipdirs_pruned,
        ));
    }

    // What the walk declined to look at. A zero that skipped `.github/workflows`
    // is the headline defect in #1131, so a caller must be able to tell it from
    // a real zero — and, with `include_hidden` off, that is one flag away.
    if report.hidden_skipped > 0 {
        out.push_str(&format!(
            "\n({} hidden entr{} skipped — pass `include_hidden: true` to search them)",
            report.hidden_skipped,
            if report.hidden_skipped == 1 {
                "y"
            } else {
                "ies"
            }
        ));
    }
    if report.files_too_large > 0 {
        out.push_str(&format!(
            "\n({} file{} larger than {} MiB skipped)",
            report.files_too_large,
            plural(report.files_too_large),
            MAX_FILE_BYTES / (1024 * 1024)
        ));
    }

    // What could not be read (#1131 A2). A zero with unread files in it is not
    // a clean zero, so this rides in the result rather than a log line.
    if report.files_binary > 0 || report.files_unreadable > 0 || report.dirs_unreadable > 0 {
        out.push_str(&format!(
            "\n(scanned {} files; skipped {} binary/non-UTF-8, {} unreadable files, \
             {} unreadable directories)",
            report.files_scanned,
            report.files_binary,
            report.files_unreadable,
            report.dirs_unreadable
        ));
    }

    // Bounds. Each one is loud: a truncated scan must never read as a complete
    // answer.
    if report.stopped_entries {
        out.push_str(&format!(
            "\n(stopped after {MAX_ENTRIES} entries — tree too large; pass a narrower `path`)"
        ));
    }
    if report.stopped_time {
        out.push_str(&format!(
            "\n(timed out after {}s — results are INCOMPLETE; pass a narrower `path` or a more \
             specific `file_pattern`)",
            WALK_TIMEOUT.as_secs()
        ));
    }
    if report.hits_capped {
        out.push_str(&format!(
            "\n(stopped rendering hits after {MAX_COLLECTED_MATCHES}; the match count above is \
             still exact)"
        ));
    }

    out
}

fn plural(n: usize) -> &'static str {
    if n == 1 { "" } else { "s" }
}

/// Render one hit as `path:line:text` (#1131 B1). With `context`, the match line
/// keeps `:` separators and its neighbours use `-`, which is exactly the shape
/// `grep -C` prints and what `cut`/`awk` already understand.
fn render_hit(path: &Path, lines: &[&str], idx: usize, opts: Opts) -> String {
    let p = path.display();
    let ctx = opts.context.unwrap_or(0);

    if ctx == 0 {
        return if opts.line_numbers {
            format!("{p}:{}:{}", idx + 1, lines[idx])
        } else {
            format!("{p}:{}", lines[idx])
        };
    }

    let start = idx.saturating_sub(ctx);
    let end = (idx + ctx + 1).min(lines.len());
    let mut out = String::new();

    // Enumerate the slice rather than ranging over indices: clippy's
    // `needless_range_loop` is right that this is clearer, and `-D warnings`
    // makes it a build error.
    for (i, line) in lines[start..end].iter().enumerate() {
        let offset = start + i;
        if i > 0 {
            out.push('\n');
        }
        let sep = if offset == idx { ':' } else { '-' };
        if opts.line_numbers {
            out.push_str(&format!("{p}{sep}{}{sep}{line}", offset + 1));
        } else {
            out.push_str(&format!("{p}{sep}{line}"));
        }
    }

    out
}
