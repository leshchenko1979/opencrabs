//! Regression tests for the glob tool's bounded walk.
//!
//! A `**/*BRAIN*CONSTITUTION*` glob once ran for 16+ minutes in production: the
//! old implementation drove the walk with the `glob` crate, which follows
//! symlinks (a loop never terminates), has no time/entry bound, and ran on the
//! async executor. The rewrite walks with a bounded, symlink-safe walker.

use crate::brain::tools::glob::GlobTool;
use crate::brain::tools::{Tool, ToolExecutionContext};
use uuid::Uuid;

fn ctx_in(dir: &std::path::Path) -> ToolExecutionContext {
    ToolExecutionContext::new(Uuid::new_v4()).with_working_directory(dir.to_path_buf())
}

#[cfg(unix)]
#[tokio::test]
async fn hidden_dir_needs_include_hidden_and_says_so() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let root = tmp.path();

    // Target lives under a HIDDEN dir (mirrors ~/.opencrabs/projects/...).
    let nested = root.join(".opencrabs/projects");
    std::fs::create_dir_all(&nested).expect("mkdir");
    std::fs::write(nested.join("BRAIN_CONSTITUTION.md"), b"# constitution").expect("write");

    // A symlink loop that would hang a symlink-following walk forever.
    std::os::unix::fs::symlink(root, root.join("loop")).expect("symlink");

    // Default (`include_hidden: false`): the dot-dir is pruned like `grep`
    // prunes it, so the target is NOT found — but the zero is not silent, it
    // names what it skipped and how to search it.
    let hidden = GlobTool
        .execute(
            serde_json::json!({ "pattern": "**/*BRAIN*CONSTITUTION*" }),
            &ctx_in(root),
        )
        .await
        .expect("glob executes");

    let hidden_out = hidden.output;
    assert!(
        !hidden_out.contains("BRAIN_CONSTITUTION.md"),
        "the dot-dir must be pruned by default, got: {hidden_out}"
    );
    assert!(
        hidden_out.contains("hidden entr") && hidden_out.contains("include_hidden"),
        "a pruned dot-dir must be reported, not silently skipped (#1131), got: {hidden_out}"
    );

    // Opting in finds it, and the walk still survives the symlink loop.
    let found = GlobTool
        .execute(
            serde_json::json!({
                "pattern": "**/*BRAIN*CONSTITUTION*",
                "include_hidden": true
            }),
            &ctx_in(root),
        )
        .await
        .expect("glob executes");

    let found_out = found.output;
    assert!(
        found_out.contains("BRAIN_CONSTITUTION.md"),
        "include_hidden must reach the target under a hidden (.opencrabs) dir, \
         and the walk must survive the symlink loop — got: {found_out}"
    );
    assert!(
        !found_out.contains("hidden entr"),
        "nothing was skipped, so no tally may appear: {found_out}"
    );
}

#[tokio::test]
async fn prunes_node_modules() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let root = tmp.path();

    std::fs::create_dir_all(root.join("src")).expect("mkdir src");
    std::fs::write(root.join("src/Target.md"), b"x").expect("write real");
    std::fs::create_dir_all(root.join("node_modules/pkg")).expect("mkdir nm");
    std::fs::write(root.join("node_modules/pkg/Target.md"), b"x").expect("write nm");

    let result = GlobTool
        .execute(
            serde_json::json!({ "pattern": "**/Target.md" }),
            &ctx_in(root),
        )
        .await
        .expect("glob executes");

    let out = result.output;
    assert!(out.contains("Target.md"), "must find the real file: {out}");
    assert!(
        !out.contains("node_modules"),
        "node_modules must be pruned from the walk, got: {out}"
    );
}

#[tokio::test]
async fn missing_file_returns_quickly_not_a_hang() {
    // The original 16-minute hang happened when the pattern matched nothing and
    // the walk traversed the whole tree. With the bounded walker this returns a
    // clean "no files found" without scanning forever.
    let tmp = tempfile::tempdir().expect("tempdir");
    std::fs::create_dir_all(tmp.path().join("a/b/c")).expect("mkdir");

    let result = GlobTool
        .execute(
            serde_json::json!({ "pattern": "**/*DEFINITELY_NOT_THERE*" }),
            &ctx_in(tmp.path()),
        )
        .await
        .expect("glob executes");

    assert!(
        result.output.contains("No files found"),
        "missing target must report no matches, got: {}",
        result.output
    );
}

/// A tree whose only match lives under a dot-directory.
fn fixture_with_dot_dir() -> tempfile::TempDir {
    let tmp = tempfile::tempdir().expect("tempdir");
    let root = tmp.path();
    std::fs::create_dir_all(root.join(".github/workflows")).expect("mkdir .github/workflows");
    std::fs::write(root.join(".github/workflows/ci.yml"), b"jobs: {}\n").expect("write ci.yml");
    std::fs::create_dir_all(root.join("src")).expect("mkdir src");
    std::fs::write(root.join("src/main.rs"), b"fn main() {}\n").expect("write main.rs");
    tmp
}

#[tokio::test]
async fn default_prune_of_dot_dir_reports_the_skip() {
    let tmp = fixture_with_dot_dir();

    let result = GlobTool
        .execute(
            serde_json::json!({ "pattern": "**/*.yml" }),
            &ctx_in(tmp.path()),
        )
        .await
        .expect("glob executes");

    let out = result.output;
    assert!(
        !out.contains("ci.yml"),
        "a dot-dir match must be pruned by default: {out}"
    );
    assert!(
        out.contains("hidden entr") && out.contains("include_hidden"),
        "the pruned dot-dir must be reported instead of a silent zero: {out}"
    );
}

#[tokio::test]
async fn include_hidden_finds_the_dot_dir_target() {
    let tmp = fixture_with_dot_dir();

    let result = GlobTool
        .execute(
            serde_json::json!({ "pattern": "**/*.yml", "include_hidden": true }),
            &ctx_in(tmp.path()),
        )
        .await
        .expect("glob executes");

    let out = result.output;
    assert!(out.contains("ci.yml"), "include_hidden must find it: {out}");
    assert!(
        !out.contains("hidden entr"),
        "nothing was skipped, so no tally may appear: {out}"
    );
}

#[tokio::test]
async fn no_dot_dirs_means_no_skip_tally() {
    // The tally must not fire when nothing was skipped: a false positive is as
    // misleading as the silent zero it replaces.
    let tmp = tempfile::tempdir().expect("tempdir");
    std::fs::create_dir_all(tmp.path().join("src")).expect("mkdir src");
    std::fs::write(tmp.path().join("src/main.rs"), b"fn main() {}\n").expect("write");

    let result = GlobTool
        .execute(
            serde_json::json!({ "pattern": "**/*.rs" }),
            &ctx_in(tmp.path()),
        )
        .await
        .expect("glob executes");

    let out = result.output;
    assert!(out.contains("main.rs"), "must still find the file: {out}");
    assert!(
        !out.contains("hidden entr"),
        "no dot-dirs were skipped, so no tally may appear: {out}"
    );
}
