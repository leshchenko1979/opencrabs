//! #1326: `grep`, `glob` and `ls` prune the build/vendor trees (`target`,
//! `node_modules`, `vendor`, …) at every depth with no counter and no notice,
//! so a search that never walked one of them returned a confident zero that is
//! byte-identical to a proven absence.
//!
//! Each test here builds a fixture where the needle lives INSIDE a pruned tree
//! and checks the zero is attributable — a prune count and the tree it came
//! from ride in the output — plus a control where the needle is outside and
//! the result is clean, with no notice.

use crate::brain::tools::glob::GlobTool;
use crate::brain::tools::grep::GrepTool;
use crate::brain::tools::ls::LsTool;
use crate::brain::tools::{Tool, ToolExecutionContext};
use std::path::Path;
use tempfile::TempDir;
use uuid::Uuid;

fn ctx_in(dir: &Path) -> ToolExecutionContext {
    ToolExecutionContext::new(Uuid::new_v4()).with_working_directory(dir.to_path_buf())
}

/// One needle inside `node_modules/deep/`, one inside `plain/`.
fn fixture() -> TempDir {
    let tmp = tempfile::tempdir().expect("tempdir");
    let root = tmp.path();
    std::fs::create_dir_all(root.join("node_modules/deep")).expect("mkdir nm");
    std::fs::write(root.join("node_modules/deep/x.txt"), "needle_skipdir\n").expect("write nm");
    std::fs::create_dir_all(root.join("plain")).expect("mkdir plain");
    std::fs::write(root.join("plain/y.txt"), "needle_plain here\n").expect("write plain");
    tmp
}

// ── grep ──────────────────────────────────────────────────────────────────

#[tokio::test]
async fn grep_zero_after_pruned_tree_is_attributable() {
    let tmp = fixture();
    let result = GrepTool
        .execute(
            serde_json::json!({
                "pattern": "needle_skipdir",
                "path": tmp.path().to_str().unwrap()
            }),
            &ctx_in(tmp.path()),
        )
        .await
        .expect("grep executes");

    let out = result.output;
    assert!(
        out.contains("No matches found"),
        "the needle is inside a pruned tree, so the hit list is empty: {out}"
    );
    assert!(
        out.contains("1 entry pruned under") && out.contains("node_modules/"),
        "a zero taken over a pruned tree must name the prune and its count: {out}"
    );
    assert!(
        out.contains("include_skipped_dirs"),
        "the notice must name the flag that lifts the prune: {out}"
    );
}

#[tokio::test]
async fn grep_hit_outside_pruned_tree_has_no_prune_notice() {
    let tmp = fixture();
    let result = GrepTool
        .execute(
            serde_json::json!({
                "pattern": "needle_plain",
                "path": tmp.path().to_str().unwrap()
            }),
            &ctx_in(tmp.path()),
        )
        .await
        .expect("grep executes");

    let out = result.output;
    assert!(
        out.contains("plain/y.txt"),
        "control must find the hit: {out}"
    );
    assert!(
        !out.contains("pruned under"),
        "a search that found its hit must not carry a prune notice: {out}"
    );
}

#[tokio::test]
async fn grep_include_skipped_dirs_searches_the_pruned_tree() {
    let tmp = fixture();
    let result = GrepTool
        .execute(
            serde_json::json!({
                "pattern": "needle_skipdir",
                "path": tmp.path().to_str().unwrap(),
                "include_skipped_dirs": true
            }),
            &ctx_in(tmp.path()),
        )
        .await
        .expect("grep executes");

    let out = result.output;
    assert!(
        out.contains("node_modules/deep/x.txt"),
        "include_skipped_dirs must descend into the pruned tree: {out}"
    );
    assert!(
        !out.contains("pruned under"),
        "nothing was pruned, so no prune notice may appear: {out}"
    );
}

#[tokio::test]
async fn grep_include_hidden_does_not_lift_the_pruned_tree() {
    // `include_hidden` must not double as the prune override: the hide hatch is
    // separate (#1326 keeps the bound, only ends its silence).
    let tmp = fixture();
    let result = GrepTool
        .execute(
            serde_json::json!({
                "pattern": "needle_skipdir",
                "path": tmp.path().to_str().unwrap(),
                "include_hidden": true
            }),
            &ctx_in(tmp.path()),
        )
        .await
        .expect("grep executes");

    let out = result.output;
    assert!(!out.contains("node_modules/deep/x.txt"), "{out}");
    assert!(
        out.contains("pruned under") && out.contains("node_modules/"),
        "the prune must still be reported under include_hidden: {out}"
    );
}

// ── glob ──────────────────────────────────────────────────────────────────

#[tokio::test]
async fn glob_zero_after_pruned_tree_is_attributable() {
    let tmp = fixture();
    let result = GlobTool
        .execute(
            serde_json::json!({
                "pattern": "**/x.txt",
                "base_dir": tmp.path().to_str().unwrap()
            }),
            &ctx_in(tmp.path()),
        )
        .await
        .expect("glob executes");

    let out = result.output;
    assert!(out.contains("No files found"), "{out}");
    assert!(
        out.contains("1 entry pruned under") && out.contains("node_modules/"),
        "a glob zero over a pruned tree must name the prune and its count: {out}"
    );
    assert!(out.contains("include_skipped_dirs"), "{out}");
}

#[tokio::test]
async fn glob_include_skipped_dirs_finds_the_pruned_tree() {
    let tmp = fixture();
    let result = GlobTool
        .execute(
            serde_json::json!({
                "pattern": "**/x.txt",
                "base_dir": tmp.path().to_str().unwrap(),
                "include_skipped_dirs": true
            }),
            &ctx_in(tmp.path()),
        )
        .await
        .expect("glob executes");

    let out = result.output;
    assert!(out.contains("node_modules/deep/x.txt"), "{out}");
    assert!(!out.contains("pruned under"), "{out}");
}

#[tokio::test]
async fn glob_hit_outside_pruned_tree_has_no_prune_notice() {
    let tmp = fixture();
    let result = GlobTool
        .execute(
            serde_json::json!({
                "pattern": "**/y.txt",
                "base_dir": tmp.path().to_str().unwrap()
            }),
            &ctx_in(tmp.path()),
        )
        .await
        .expect("glob executes");

    let out = result.output;
    assert!(out.contains("plain/y.txt"), "{out}");
    assert!(
        !out.contains("pruned under"),
        "a successful glob must not carry a prune notice: {out}"
    );
}

// ── ls ────────────────────────────────────────────────────────────────────

#[tokio::test]
async fn ls_recursive_prune_is_counted_and_named() {
    let tmp = fixture();
    let result = LsTool
        .execute(
            serde_json::json!({
                "path": tmp.path().to_str().unwrap(),
                "recursive": true
            }),
            &ctx_in(tmp.path()),
        )
        .await
        .expect("ls executes");

    let out = result.output;
    // `ls` renders a tree (`plain/` then an indented `y.txt`), never a joined
    // path, so the assertion is on the tree shape rather than `plain/y.txt`.
    assert!(out.contains("plain/") && out.contains("y.txt"), "{out}");
    assert!(
        !out.contains("node_modules/deep"),
        "tree stays pruned: {out}"
    );
    assert!(
        out.contains("1 entry pruned under") && out.contains("node_modules/"),
        "a recursive listing that withheld node_modules must name it and count it: {out}"
    );
}

#[tokio::test]
async fn ls_include_skipped_dirs_descends_into_the_pruned_tree() {
    let tmp = fixture();
    let result = LsTool
        .execute(
            serde_json::json!({
                "path": tmp.path().to_str().unwrap(),
                "recursive": true,
                "include_skipped_dirs": true
            }),
            &ctx_in(tmp.path()),
        )
        .await
        .expect("ls executes");

    let out = result.output;
    assert!(out.contains("node_modules/deep"), "{out}");
    assert!(
        !out.contains("pruned under"),
        "nothing was pruned, so no prune notice may appear: {out}"
    );
}

#[tokio::test]
async fn ls_clean_tree_has_no_prune_notice() {
    let tmp = tempfile::tempdir().expect("tempdir");
    std::fs::create_dir_all(tmp.path().join("src")).expect("mkdir src");
    std::fs::write(tmp.path().join("src/main.rs"), "fn main() {}\n").expect("write");

    let result = LsTool
        .execute(
            serde_json::json!({
                "path": tmp.path().to_str().unwrap(),
                "recursive": true
            }),
            &ctx_in(tmp.path()),
        )
        .await
        .expect("ls executes");

    let out = result.output;
    assert!(out.contains("main.rs"), "{out}");
    assert!(
        !out.contains("pruned under"),
        "no pruned tree, no notice: {out}"
    );
}

// ── schema contracts ──────────────────────────────────────────────────────

#[test]
fn all_three_tools_advertise_include_skipped_dirs() {
    for (name, schema) in [
        ("grep", GrepTool.input_schema()),
        ("glob", GlobTool.input_schema()),
        ("ls", LsTool.input_schema()),
    ] {
        assert!(
            schema["properties"].get("include_skipped_dirs").is_some(),
            "{name} must advertise include_skipped_dirs: {schema}"
        );
        assert_eq!(
            schema["properties"]["include_skipped_dirs"]["default"],
            serde_json::json!(false),
            "{name}'s include_skipped_dirs must default to false"
        );
    }
}
