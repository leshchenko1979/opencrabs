//! #1108 — a resumed child runs in its OWN tree, not the caller's.
//!
//! `resume_agent` fetched the agent's resolved view at `resume.rs:112` and read
//! only `.is_none()` from it, discarding `worktree_path` — the private tree the
//! child was spawned into. It then ran the child in `context.working_dir()`,
//! the CALLER's directory. So a resume silently undid the isolation spawn had
//! paid for, and the work the resume exists to continue was no longer where the
//! child left it.
//!
//! The choice is a pure function so all three cases are testable: driving the
//! whole tool needs a provider, a service context and a live session, which
//! would leave this decision as the one line in the resume path nothing covers.

use crate::brain::tools::subagent::resolve_child_dir;
use std::path::PathBuf;

/// A recorded tree that still exists wins. This is the case the defect got
/// wrong every time: before the fix the caller's directory was used
/// unconditionally, so this assertion failed for every child that had a tree.
#[test]
fn a_recorded_worktree_that_still_exists_is_used() {
    let tree = tempfile::tempdir().expect("temp dir");
    let caller_dir = PathBuf::from("/tmp/somewhere-else");
    let recorded = tree.path().to_string_lossy().to_string();

    let resolved = resolve_child_dir("a1", Some(&recorded), caller_dir.clone());

    assert_eq!(
        resolved,
        tree.path(),
        "the child must run in its recorded worktree, not the caller's directory"
    );
    assert_ne!(resolved, caller_dir, "the caller's directory must not win");
}

/// A recorded tree that is gone falls back to the caller's directory — and
/// says so. Silence here would hide a deleted workspace: the parent would find
/// the child's output in its own tree with no explanation.
///
/// The warn is asserted from source rather than from a subscriber, because a
/// captured `tracing` event needs a per-test subscriber and the branch itself is
/// what must not silently regress.
#[test]
fn a_recorded_worktree_that_is_gone_falls_back_and_warns() {
    let caller_dir = PathBuf::from("/tmp/caller-tree");
    let missing = "/tmp/definitely-not-a-real-worktree-1108";

    let resolved = resolve_child_dir("a1", Some(missing), caller_dir.clone());

    assert_eq!(
        resolved, caller_dir,
        "a missing tree must degrade to the caller's directory, never panic or fail the resume"
    );

    // The branch must actually emit a warning. Asserted on the function's own
    // body rather than on a captured event: a subscriber needs per-test
    // isolation, and what must not regress is the branch itself.
    let src = std::fs::read_to_string(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/brain/tools/subagent/resume.rs"),
    )
    .expect("read resume.rs");
    let body_start = src
        .find("pub(super) fn resolve_child_dir")
        .expect("resolve_child_dir must exist");
    let body = &src[body_start..];
    let body = &body[..body.find("\n}\n").unwrap_or(body.len())];
    assert!(
        body.contains("tracing::warn!"),
        "the missing-tree branch must log a warning; a silent fallback hides a \
         deleted workspace"
    );
    assert!(
        body.contains("missing or not a"),
        "the warning must say WHY it fell back, not just that it did"
    );
}

/// A child that never had a tree resumes in the caller's directory with no
/// warning — the common case, and it must not become noisy.
#[test]
fn no_recorded_worktree_falls_back_silently() {
    let caller_dir = PathBuf::from("/tmp/caller-tree");

    let resolved = resolve_child_dir("a1", None, caller_dir.clone());

    assert_eq!(
        resolved, caller_dir,
        "a child with no tree simply runs where the caller is"
    );
}

/// A recorded path that exists but is a FILE, not a directory, is not a usable
/// workspace. `is_dir()` rather than `exists()` is the point: a stale record
/// pointing at a file must take the fallback, not hand the child a "working
/// directory" it cannot enter.
#[test]
fn a_recorded_path_that_is_a_file_falls_back() {
    let caller_dir = PathBuf::from("/tmp/caller-tree");
    let file = tempfile::NamedTempFile::new().expect("temp file");
    let recorded = file.path().to_string_lossy().to_string();

    let resolved = resolve_child_dir("a1", Some(&recorded), caller_dir.clone());

    assert_eq!(
        resolved, caller_dir,
        "a file is not a working directory — the fallback must engage"
    );
}
