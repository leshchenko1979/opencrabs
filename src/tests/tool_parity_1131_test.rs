//! Parity tests for the native `grep`, `glob` and `ls` tools (#1131).
//!
//! Every test here pins a defect that was MEASURED on a purpose-built fixture,
//! not suspected:
//!
//! * `grep` reported `total` as literally `limit + 1` — `limit=10` printed
//!   "11 total" against a ground truth of 400 matches, because the loop
//!   returned one iteration after incrementing the counter. An agent read
//!   "51 total" and believed it had 12% of the picture while the number
//!   asserted completeness.
//! * `grep` emitted `path:LINE:` and the text on SEPARATE lines, which doubles
//!   the bytes (so 400 matches hit the 16 KB tool-output cap) and breaks any
//!   downstream `cut`/`awk`.
//! * `grep` skipped every dot-directory with no override, so a string that
//!   exists in `.github/workflows/*.yml` returned a silent zero.
//! * `grep` dropped unreadable/binary files with no count.
//! * `grep`/`glob` advertised `{a,b}` brace expansion that `glob::Pattern`
//!   has never supported.
//! * `ls --recursive` had no depth cap, entry cap or timeout.
//!
//! House rule (CONTRIBUTING.md): no inline `#[cfg(test)] mod tests` blocks —
//! every test lives here under `src/tests/` and is registered in `mod.rs`.
//!
//! No test touches the live config or home: each one builds a `tempfile`
//! fixture and passes an explicit `path`/`base_dir`, so nothing resolves
//! against `~/.opencrabs`.

use crate::brain::tools::glob::{GlobTool, expand_braces};
use crate::brain::tools::grep::GrepTool;
use crate::brain::tools::ls::LsTool;
use crate::brain::tools::{Tool, ToolExecutionContext};
use std::path::Path;
use tempfile::TempDir;
use uuid::Uuid;

fn ctx_in(dir: &Path) -> ToolExecutionContext {
    ToolExecutionContext::new(Uuid::new_v4()).with_working_directory(dir.to_path_buf())
}

/// A fixture with one ordinary file, one file inside a dot-directory, and a
/// file inside a pruned build tree.
fn fixture() -> TempDir {
    let tmp = tempfile::tempdir().expect("tempdir");
    let root = tmp.path();

    std::fs::create_dir_all(root.join("src")).expect("mkdir src");
    std::fs::write(root.join("src/plain.rs"), "let needle = 1;\n").expect("write plain");

    std::fs::create_dir_all(root.join(".github/workflows")).expect("mkdir .github/workflows");
    std::fs::write(
        root.join(".github/workflows/ci.yml"),
        "jobs:\n  build:\n    runs-on: ubuntu-latest\n",
    )
    .expect("write ci.yml");

    std::fs::create_dir_all(root.join("target/debug")).expect("mkdir target");
    std::fs::write(
        root.join("target/debug/needle.txt"),
        "needle in build output\n",
    )
    .expect("write target file");

    tmp
}

// ── grep: A1 — dot-directories are reachable ────────────────────────────────

#[tokio::test]
async fn grep_skips_dot_directories_by_default() {
    let tmp = fixture();
    let result = GrepTool
        .execute(
            serde_json::json!({ "pattern": "runs-on: ubuntu-latest", "path": tmp.path().to_str().unwrap() }),
            &ctx_in(tmp.path()),
        )
        .await
        .expect("grep executes");

    assert!(
        !result.output.contains("ci.yml"),
        "without include_hidden the dot-dir must stay out of the results: {}",
        result.output
    );
    // ...but the zero must EXPLAIN itself rather than reading as a clean zero.
    assert!(
        result.output.contains("include_hidden"),
        "a zero caused by hidden pruning must say so: {}",
        result.output
    );
}

#[tokio::test]
async fn grep_include_hidden_finds_dot_directory_content() {
    let tmp = fixture();
    let result = GrepTool
        .execute(
            serde_json::json!({
                "pattern": "runs-on: ubuntu-latest",
                "path": tmp.path().to_str().unwrap(),
                "include_hidden": true
            }),
            &ctx_in(tmp.path()),
        )
        .await
        .expect("grep executes");

    assert!(
        result.output.contains("ci.yml"),
        "include_hidden must descend into .github/workflows — this is the headline \
         defect in #1131: {}",
        result.output
    );
    assert!(
        result.output.contains("runs-on: ubuntu-latest"),
        "the matching text must be present: {}",
        result.output
    );
}

#[tokio::test]
async fn grep_prunes_build_dirs_even_with_include_hidden() {
    let tmp = fixture();
    let result = GrepTool
        .execute(
            serde_json::json!({
                "pattern": "needle",
                "path": tmp.path().to_str().unwrap(),
                "include_hidden": true
            }),
            &ctx_in(tmp.path()),
        )
        .await
        .expect("grep executes");

    assert!(
        !result.output.contains("target"),
        "`target` is a build tree and must stay pruned regardless of include_hidden: {}",
        result.output
    );
    assert!(
        result.output.contains("plain.rs"),
        "the real source file must still be found: {}",
        result.output
    );
}

// ── grep: P0 — the total is a count, not arithmetic on `limit` ──────────────

#[tokio::test]
async fn grep_total_is_a_real_count_not_limit_plus_one() {
    let tmp = tempfile::tempdir().expect("tempdir");
    // 400 matching lines, one file — the exact shape that reported "11 total".
    let body: String = (0..400).map(|i| format!("needle {i}\n")).collect();
    std::fs::write(tmp.path().join("many.txt"), body).expect("write");

    let result = GrepTool
        .execute(
            serde_json::json!({
                "pattern": "needle",
                "path": tmp.path().to_str().unwrap(),
                "limit": 10
            }),
            &ctx_in(tmp.path()),
        )
        .await
        .expect("grep executes");

    let out = &result.output;
    assert!(
        !out.contains("11 total"),
        "`limit + 1` is arithmetic, not a count — the old bug reported '11 total' \
         against a ground truth of 400: {out}"
    );
    assert!(
        out.contains("400"),
        "the true total must be reported (400 matches): {out}"
    );
    assert!(
        out.contains("10 shown"),
        "the summary must distinguish shown from total: {out}"
    );
    // And the body must actually honour the limit.
    let hit_lines = out
        .lines()
        .filter(|l| l.contains("many.txt:") && l.contains("needle"))
        .count();
    assert_eq!(
        hit_lines, 10,
        "limit=10 must render exactly 10 hit lines: {out}"
    );
}

#[tokio::test]
async fn grep_limit_50_reports_true_total() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let body: String = (0..400).map(|i| format!("needle {i}\n")).collect();
    std::fs::write(tmp.path().join("many.txt"), body).expect("write");

    let result = GrepTool
        .execute(
            serde_json::json!({
                "pattern": "needle",
                "path": tmp.path().to_str().unwrap(),
                "limit": 50
            }),
            &ctx_in(tmp.path()),
        )
        .await
        .expect("grep executes");

    assert!(
        !result.output.contains("51 total"),
        "the second measured instance of the same bug was '51 total': {}",
        result.output
    );
    assert!(result.output.contains("400"), "{}", result.output);
}

// ── grep: P1 — one line per hit ─────────────────────────────────────────────

#[tokio::test]
async fn grep_output_is_one_line_per_hit() {
    let tmp = tempfile::tempdir().expect("tempdir");
    std::fs::write(
        tmp.path().join("a.yml"),
        "x\n    runs-on: ubuntu-latest\ny\n",
    )
    .expect("write");

    let result = GrepTool
        .execute(
            serde_json::json!({ "pattern": "runs-on", "path": tmp.path().to_str().unwrap() }),
            &ctx_in(tmp.path()),
        )
        .await
        .expect("grep executes");

    let out = &result.output;
    assert!(
        !out.contains("\n> "),
        "the `> text` continuation line was the unparseable half of the old format: {out}"
    );

    // The hit line must carry path, line number and text on ONE line.
    let hit = out
        .lines()
        .find(|l| l.contains("runs-on"))
        .unwrap_or_else(|| panic!("no hit line in: {out}"));
    assert!(
        hit.contains("a.yml:2:") && hit.contains("runs-on: ubuntu-latest"),
        "expected `path:line:text` on one line, got {hit:?}"
    );
    assert!(
        !hit.trim_end().ends_with(':'),
        "a line ending in ':' is the old two-line shape: {hit:?}"
    );
}

#[tokio::test]
async fn grep_context_lines_use_grep_c_separators() {
    let tmp = tempfile::tempdir().expect("tempdir");
    std::fs::write(tmp.path().join("a.txt"), "before\nneedle\nafter\n").expect("write");

    let result = GrepTool
        .execute(
            serde_json::json!({
                "pattern": "needle",
                "path": tmp.path().to_str().unwrap(),
                "context": 1
            }),
            &ctx_in(tmp.path()),
        )
        .await
        .expect("grep executes");

    let out = &result.output;
    assert!(out.contains("a.txt-1-before"), "context before: {out}");
    assert!(out.contains("a.txt:2:needle"), "match uses ':': {out}");
    assert!(out.contains("a.txt-3-after"), "context after: {out}");
}

// ── grep: P3 — deterministic ordering ──────────────────────────────────────

#[tokio::test]
async fn grep_results_are_sorted_by_path_then_line() {
    let tmp = tempfile::tempdir().expect("tempdir");
    // Deliberately created in reverse alphabetical order, so readdir order
    // (which is creation order on many filesystems) is not the answer.
    for name in ["e.txt", "d.txt", "c.txt", "b.txt", "a.txt"] {
        std::fs::write(tmp.path().join(name), "needle\n").expect("write");
    }

    let result = GrepTool
        .execute(
            serde_json::json!({ "pattern": "needle", "path": tmp.path().to_str().unwrap() }),
            &ctx_in(tmp.path()),
        )
        .await
        .expect("grep executes");

    let paths: Vec<&str> = result
        .output
        .lines()
        .filter(|l| l.contains("needle") && l.contains(".txt:"))
        .filter_map(|l| l.split(':').next())
        .collect();

    let mut sorted = paths.clone();
    sorted.sort_unstable();
    assert_eq!(
        paths, sorted,
        "hits must be sorted by path, so `limit` truncation is deterministic"
    );
    assert_eq!(paths.len(), 5, "all five files must appear: {paths:?}");
}

#[tokio::test]
async fn grep_limit_truncation_is_stable_across_runs() {
    let tmp = tempfile::tempdir().expect("tempdir");
    for name in ["e.txt", "d.txt", "c.txt", "b.txt", "a.txt"] {
        std::fs::write(tmp.path().join(name), "needle\n").expect("write");
    }

    let mut previous: Option<String> = None;
    for _ in 0..3 {
        let result = GrepTool
            .execute(
                serde_json::json!({
                    "pattern": "needle",
                    "path": tmp.path().to_str().unwrap(),
                    "limit": 2
                }),
                &ctx_in(tmp.path()),
            )
            .await
            .expect("grep executes");

        let first = result
            .output
            .lines()
            .find(|l| l.contains("needle"))
            .map(str::to_string);
        let expected = format!("{}/a.txt:1:needle", tmp.path().display());
        assert_eq!(
            first.as_deref(),
            Some(expected.as_str()),
            "limit must always keep the FIRST hits in sorted order: {}",
            result.output
        );
        if let Some(prev) = &previous {
            assert_eq!(
                prev, &result.output,
                "the same query must return the same result"
            );
        }
        previous = Some(result.output);
    }
}

// ── grep: P2 — unreadable/binary files are counted ─────────────────────────

#[tokio::test]
async fn grep_reports_skipped_binary_files() {
    let tmp = tempfile::tempdir().expect("tempdir");
    std::fs::write(tmp.path().join("text.txt"), "needle\n").expect("write text");
    // Invalid UTF-8: the old code dropped this with `Err(_) => return Ok(())`.
    std::fs::write(tmp.path().join("blob.bin"), [0xff, 0xfe, 0x00, 0x01]).expect("write bin");

    let result = GrepTool
        .execute(
            serde_json::json!({ "pattern": "needle", "path": tmp.path().to_str().unwrap() }),
            &ctx_in(tmp.path()),
        )
        .await
        .expect("grep executes");

    assert!(
        result.output.contains("binary"),
        "a skipped binary file must be counted in the summary, not dropped silently: {}",
        result.output
    );
}

#[tokio::test]
async fn grep_zero_with_unreadable_files_is_not_a_clean_zero() {
    let tmp = tempfile::tempdir().expect("tempdir");
    std::fs::write(tmp.path().join("blob.bin"), [0xff, 0xfe, 0x00, 0x01]).expect("write bin");

    let result = GrepTool
        .execute(
            serde_json::json!({ "pattern": "definitely-not-here", "path": tmp.path().to_str().unwrap() }),
            &ctx_in(tmp.path()),
        )
        .await
        .expect("grep executes");

    assert!(
        result.output.contains("No matches found"),
        "{}",
        result.output
    );
    assert!(
        result.output.contains("binary"),
        "a zero taken over a file that could not be read must disclose that: {}",
        result.output
    );
}

// ── grep: B2 — file_pattern brace expansion ────────────────────────────────

#[tokio::test]
async fn grep_file_pattern_brace_expansion_matches() {
    let tmp = tempfile::tempdir().expect("tempdir");
    std::fs::write(tmp.path().join("a.rs"), "fn needle() {}\n").expect("write rs");
    std::fs::write(tmp.path().join("b.md"), "needle\n").expect("write md");
    std::fs::write(tmp.path().join("c.txt"), "needle\n").expect("write txt");

    let result = GrepTool
        .execute(
            serde_json::json!({
                "pattern": "needle",
                "path": tmp.path().to_str().unwrap(),
                "file_pattern": "*.{rs,md}"
            }),
            &ctx_in(tmp.path()),
        )
        .await
        .expect("grep executes");

    let out = &result.output;
    // `{{` / `}}` because these are format strings: a bare `{rs,md}` is a
    // format-spec parse error, which is exactly how this cost a gate run.
    assert!(out.contains("a.rs"), "*.{{rs,md}} must match a.rs: {out}");
    assert!(out.contains("b.md"), "*.{{rs,md}} must match b.md: {out}");
    assert!(
        !out.contains("c.txt"),
        "*.{{rs,md}} must NOT match c.txt: {out}"
    );
}

// ── glob: C1 — brace expansion ─────────────────────────────────────────────

#[test]
fn expand_braces_splits_a_simple_alternation() {
    let mut got = expand_braces("*.{rs,md}");
    got.sort();
    assert_eq!(got, vec!["*.md".to_string(), "*.rs".to_string()]);
}

#[test]
fn expand_braces_handles_three_alternatives_and_a_path_prefix() {
    let mut got = expand_braces("src/brain/tools/{grep,glob,ls}.rs");
    got.sort();
    assert_eq!(
        got,
        vec![
            "src/brain/tools/glob.rs".to_string(),
            "src/brain/tools/grep.rs".to_string(),
            "src/brain/tools/ls.rs".to_string(),
        ]
    );
}

#[test]
fn expand_braces_recurses_into_nested_groups() {
    let mut got = expand_braces("src/{a,{b,c}}/*.rs");
    got.sort();
    assert_eq!(
        got,
        vec![
            "src/a/*.rs".to_string(),
            "src/b/*.rs".to_string(),
            "src/c/*.rs".to_string(),
        ]
    );
}

#[test]
fn expand_braces_leaves_a_single_alternative_literal() {
    // Bash leaves `{a}` alone, and silently rewriting it would hide a caller's
    // typo rather than report it.
    assert_eq!(expand_braces("{a}"), vec!["{a}".to_string()]);
    assert_eq!(
        expand_braces("no-braces.rs"),
        vec!["no-braces.rs".to_string()]
    );
    // Unterminated group: left as written.
    assert_eq!(expand_braces("*.{rs"), vec!["*.{rs".to_string()]);
}

#[tokio::test]
async fn glob_finds_files_through_brace_alternation() {
    let tmp = tempfile::tempdir().expect("tempdir");
    std::fs::create_dir_all(tmp.path().join("src")).expect("mkdir");
    std::fs::write(tmp.path().join("src/grep.rs"), "x").expect("write");
    std::fs::write(tmp.path().join("src/glob.rs"), "x").expect("write");
    std::fs::write(tmp.path().join("src/other.rs"), "x").expect("write");

    let result = GlobTool
        .execute(
            serde_json::json!({
                "pattern": "src/{grep,glob}.rs",
                "base_dir": tmp.path().to_str().unwrap()
            }),
            &ctx_in(tmp.path()),
        )
        .await
        .expect("glob executes");

    let out = &result.output;
    assert!(
        out.contains("grep.rs"),
        "brace alternation must match grep.rs: {out}"
    );
    assert!(
        out.contains("glob.rs"),
        "brace alternation must match glob.rs: {out}"
    );
    assert!(
        !out.contains("other.rs"),
        "a brace alternation must not match everything: {out}"
    );
}

// ── ls: D1 — the recursive walk is bounded ────────────────────────────────

#[tokio::test]
async fn ls_recursive_stops_at_max_depth() {
    let tmp = tempfile::tempdir().expect("tempdir");
    std::fs::create_dir_all(tmp.path().join("l1/l2/l3/l4")).expect("mkdir");
    std::fs::write(tmp.path().join("l1/l2/l3/l4/deep.txt"), "x").expect("write");
    std::fs::write(tmp.path().join("l1/shallow.txt"), "x").expect("write");

    let result = LsTool
        .execute(
            serde_json::json!({
                "path": tmp.path().to_str().unwrap(),
                "recursive": true,
                "max_depth": 2
            }),
            &ctx_in(tmp.path()),
        )
        .await
        .expect("ls executes");

    let out = &result.output;
    assert!(
        out.contains("shallow.txt"),
        "depth 2 must include l1's files: {out}"
    );
    assert!(
        !out.contains("deep.txt"),
        "max_depth=2 must not descend to l1/l2/l3/l4: {out}"
    );
    assert!(
        out.contains("max_depth"),
        "a cut branch must be reported, not silently flattened: {out}"
    );
}

#[tokio::test]
async fn ls_recursive_default_depth_is_bounded() {
    let tmp = tempfile::tempdir().expect("tempdir");
    // Deeper than the default cap, so the walk must stop on its own.
    let mut deep = tmp.path().to_path_buf();
    for i in 0..(crate::brain::tools::ls::DEFAULT_MAX_DEPTH + 5) {
        deep = deep.join(format!("d{i}"));
    }
    std::fs::create_dir_all(&deep).expect("mkdir deep");

    let result = LsTool
        .execute(
            serde_json::json!({ "path": tmp.path().to_str().unwrap(), "recursive": true }),
            &ctx_in(tmp.path()),
        )
        .await
        .expect("ls executes");

    assert!(
        result.output.contains("max_depth"),
        "the default cap must bite and say so rather than walking forever: {}",
        result.output
    );
}

#[tokio::test]
async fn ls_recursive_prunes_build_trees() {
    let tmp = tempfile::tempdir().expect("tempdir");
    std::fs::create_dir_all(tmp.path().join("node_modules/pkg")).expect("mkdir");
    std::fs::write(tmp.path().join("node_modules/pkg/index.js"), "x").expect("write");
    std::fs::write(tmp.path().join("real.txt"), "x").expect("write");

    let result = LsTool
        .execute(
            serde_json::json!({ "path": tmp.path().to_str().unwrap(), "recursive": true }),
            &ctx_in(tmp.path()),
        )
        .await
        .expect("ls executes");

    assert!(result.output.contains("real.txt"), "{}", result.output);
    assert!(
        !result.output.contains("index.js"),
        "node_modules must be pruned from the recursive walk: {}",
        result.output
    );
}

// ── ls: D2 — hidden semantics match grep/glob ─────────────────────────────

#[tokio::test]
async fn ls_recursive_excludes_hidden_by_default() {
    let tmp = tempfile::tempdir().expect("tempdir");
    std::fs::create_dir_all(tmp.path().join(".hidden")).expect("mkdir");
    std::fs::write(tmp.path().join(".hidden/inside.txt"), "x").expect("write");
    std::fs::write(tmp.path().join(".dotfile"), "x").expect("write");
    std::fs::write(tmp.path().join("visible.txt"), "x").expect("write");

    let result = LsTool
        .execute(
            serde_json::json!({ "path": tmp.path().to_str().unwrap(), "recursive": true }),
            &ctx_in(tmp.path()),
        )
        .await
        .expect("ls executes");

    assert!(result.output.contains("visible.txt"), "{}", result.output);
    assert!(!result.output.contains(".dotfile"), "{}", result.output);
    assert!(!result.output.contains("inside.txt"), "{}", result.output);
}

#[tokio::test]
async fn ls_recursive_include_hidden_descends_into_dot_directories() {
    let tmp = tempfile::tempdir().expect("tempdir");
    std::fs::create_dir_all(tmp.path().join(".hidden")).expect("mkdir");
    std::fs::write(tmp.path().join(".hidden/inside.txt"), "x").expect("write");

    let result = LsTool
        .execute(
            serde_json::json!({
                "path": tmp.path().to_str().unwrap(),
                "recursive": true,
                "include_hidden": true
            }),
            &ctx_in(tmp.path()),
        )
        .await
        .expect("ls executes");

    assert!(
        result.output.contains("inside.txt"),
        "include_hidden must descend into dot-directories (D2: the old flag was \
         per-entry, so a dot-dir's contents were unreachable): {}",
        result.output
    );
}

#[tokio::test]
async fn ls_accepts_show_hidden_as_a_back_compat_alias() {
    let tmp = tempfile::tempdir().expect("tempdir");
    std::fs::write(tmp.path().join(".dotfile"), "x").expect("write");

    let result = LsTool
        .execute(
            serde_json::json!({ "path": tmp.path().to_str().unwrap(), "show_hidden": true }),
            &ctx_in(tmp.path()),
        )
        .await
        .expect("ls executes");

    assert!(
        result.output.contains(".dotfile"),
        "`show_hidden` must keep working as an alias for existing callers: {}",
        result.output
    );
}

// ── ls: the skip is counted, not silent ──────────────────────────────────

/// A directory holding one visible file plus a dot-dir and a dot-file.
fn hidden_fixture() -> TempDir {
    let tmp = tempfile::tempdir().expect("tempdir");
    let root = tmp.path();
    std::fs::create_dir_all(root.join(".hidden")).expect("mkdir .hidden");
    std::fs::write(root.join(".hidden/inside.txt"), "x").expect("write inside");
    std::fs::write(root.join(".dotfile"), "x").expect("write dotfile");
    std::fs::write(root.join("visible.txt"), "x").expect("write visible");
    tmp
}

#[tokio::test]
async fn ls_non_recursive_reports_hidden_skip() {
    let tmp = hidden_fixture();

    let result = LsTool
        .execute(
            serde_json::json!({ "path": tmp.path().to_str().unwrap() }),
            &ctx_in(tmp.path()),
        )
        .await
        .expect("ls executes");

    let out = result.output;
    assert!(out.contains("visible.txt"), "{out}");
    assert!(!out.contains(".dotfile"), "{out}");
    assert!(
        out.contains("hidden entr") && out.contains("include_hidden"),
        "a non-recursive ls that withheld dot-entries must say so (#1131), got: {out}"
    );
}

#[tokio::test]
async fn ls_recursive_reports_hidden_skip() {
    let tmp = hidden_fixture();

    let result = LsTool
        .execute(
            serde_json::json!({ "path": tmp.path().to_str().unwrap(), "recursive": true }),
            &ctx_in(tmp.path()),
        )
        .await
        .expect("ls executes");

    let out = result.output;
    assert!(!out.contains(".dotfile"), "{out}");
    assert!(
        out.contains("hidden entr") && out.contains("include_hidden"),
        "a recursive ls that withheld dot-entries must say so (#1131), got: {out}"
    );
}

#[tokio::test]
async fn ls_include_hidden_emits_no_skip_tally() {
    let tmp = hidden_fixture();

    let result = LsTool
        .execute(
            serde_json::json!({
                "path": tmp.path().to_str().unwrap(),
                "include_hidden": true
            }),
            &ctx_in(tmp.path()),
        )
        .await
        .expect("ls executes");

    let out = result.output;
    assert!(out.contains(".dotfile"), "{out}");
    assert!(
        !out.contains("hidden entr"),
        "nothing was skipped, so no tally may appear: {out}"
    );
}

// ── schema contracts ──────────────────────────────────────────────────────

#[test]
fn grep_schema_advertises_include_hidden() {
    let schema = GrepTool.input_schema();
    assert!(
        schema["properties"].get("include_hidden").is_some(),
        "grep must advertise include_hidden: {schema}"
    );
    assert_eq!(
        schema["properties"]["include_hidden"]["default"],
        serde_json::json!(false),
        "include_hidden must default to false"
    );
}

#[test]
fn ls_schema_advertises_max_depth() {
    let schema = LsTool.input_schema();
    assert!(
        schema["properties"].get("max_depth").is_some(),
        "ls must advertise max_depth: {schema}"
    );
}
