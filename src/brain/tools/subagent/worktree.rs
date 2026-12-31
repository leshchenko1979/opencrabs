//! A private working tree per sub-agent.
//!
//! Children inherit the parent's directory, so a fan-out collides by
//! construction: spawn three to work on one codebase and all three write the
//! same bytes with no arbitration (#1151).
//!
//! A `git worktree` gives each child its own checkout of the same repository.
//! The cost is the source, not the build: `.git` is shared, and on this
//! codebase a checkout is ~20MB against a 39GB `target/`. That build cache is
//! the whole expense, so it is cloned copy-on-write where the filesystem
//! supports it (APFS `cp -c`, measured at 0 bytes and 0.00s for 200MB) and
//! otherwise left absent rather than duplicated.
//!
//! Nothing here is load-bearing for correctness: every failure degrades to the
//! parent's directory, which is exactly the behaviour that exists today. A
//! child that cannot get its own tree still runs.

use std::path::{Path, PathBuf};
use std::process::Command;

/// A checkout owned by one sub-agent, removed when the agent is done unless it
/// produced work worth keeping.
#[derive(Debug, Clone)]
pub(crate) struct SubagentWorktree {
    /// Where the child works.
    pub(crate) path: PathBuf,
    /// The branch created for it, `subagent/<short-id>`.
    pub(crate) branch: String,
    /// The repository it was cut from, needed to prune it later.
    repo: PathBuf,
    /// The commit the tree started at. A child has produced something exactly
    /// when HEAD has moved off this, which is answerable without a remote:
    /// asking git for commits "not on a remote" calls every commit work in a
    /// repository that has no remote, so every tree looked worth keeping and
    /// none was ever returned.
    ///
    /// `pub(crate)` because the spawn adapter records it on the status file
    /// (#1206) and must read it from THIS handle rather than run a second
    /// `rev-parse` — two reads of the same tree are two chances to disagree.
    pub(crate) base_commit: Option<String>,
}

/// What asking git whether `dir` is a work tree ANSWERED.
///
/// Three answers, not two, because "git ran and said no" and "git could not be
/// asked" are different defects with different remedies, and reporting the
/// second as the first is a misdiagnosis (#1333): a missing `git` binary used
/// to read as "not a git repository", which sends the reader looking at their
/// directory when the fix is to install git.
#[derive(Debug)]
pub(crate) enum RepoProbe {
    /// git ran and said yes.
    InsideWorkTree,
    /// git RAN, and said no.
    NotARepo,
    /// git could not be run at all, so nothing was asked.
    Unavailable(String),
}

/// Is `dir` inside a git repository? A worktree cannot be cut otherwise, and
/// asking git is cheaper than guessing from a `.git` entry that may be a file.
///
/// The answer is a [`RepoProbe`] rather than a bool: a bool collapses "git said
/// no" into "git could not be asked", which is the misdiagnosis #1333 fixes.
///
/// `git` names the program, so a test can drive the "git could not be run" arm
/// deterministically — by pointing it at a program that does not exist rather
/// than corrupting `PATH` for a parallel run.
pub(crate) fn is_git_repo(dir: &Path, git: &str) -> RepoProbe {
    match Command::new(git)
        .args(["rev-parse", "--is-inside-work-tree"])
        .current_dir(dir)
        .output()
    {
        // green and `true`: the one case a worktree can be cut.
        Ok(o) if o.status.success() && o.stdout.starts_with(b"true") => RepoProbe::InsideWorkTree,
        // git RAN. It looked and said no — the answer is about the directory,
        // so the remedy is about the directory.
        Ok(_) => RepoProbe::NotARepo,
        // git could not be run. Nothing was asked, so nothing about the
        // directory is known.
        Err(e) => RepoProbe::Unavailable(e.to_string()),
    }
}

/// Where a child's tree lives: beside the repository, not inside it, so it can
/// never be picked up by the parent's own globs, builds or `git add`.
fn worktree_root() -> PathBuf {
    crate::config::profile::resolve_profile_home().join("worktrees")
}

/// Copy `target/` into the new tree without spending the disk.
///
/// `cp -c` asks APFS for a clone: the copy shares blocks until one side writes,
/// so a child starts with a warm build cache for effectively nothing. On a
/// filesystem without clonefile the command fails and the child simply builds
/// from cold, which is slow but correct. It is never worth duplicating 39GB to
/// avoid that.
fn clone_build_cache(from: &Path, to: &Path) {
    let src = from.join("target");
    if !src.is_dir() {
        return;
    }
    match Command::new("cp")
        .arg("-c")
        .arg("-R")
        .arg(&src)
        .arg(to.join("target"))
        .output()
    {
        Ok(out) if out.status.success() => {
            tracing::debug!(
                "sub-agent worktree: cloned build cache into {}",
                to.display()
            );
        }
        Ok(out) => {
            // Expected on any non-APFS filesystem. The child builds cold.
            tracing::debug!(
                "sub-agent worktree: no clonefile support, starting without a build cache: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        Err(e) => tracing::debug!("sub-agent worktree: could not clone build cache: {e}"),
    }
}

/// Where `agent_id`'s tree lives and what its branch is called (#960).
///
/// The ONE definition of both. `create` builds the tree here and the spawn path
/// records the same values on the status file, so a parent reading a child's
/// worktree can never be handed a path that differs from the one git made — two
/// format strings would drift the moment either changed.
pub(crate) fn paths(agent_id: &str) -> (String, PathBuf) {
    (
        format!("subagent/{agent_id}"),
        worktree_root().join(agent_id),
    )
}

/// Why no private checkout exists — the five causes `create` used to discard
/// into a log line (#1333).
///
/// Each carries what the receipt needs to print its OWN cause and the ONE
/// remedy that would change the outcome. The shared directory is NOT here:
/// that is the caller's, and every arm states it.
#[derive(Debug, Clone)]
pub(crate) enum NoTree {
    /// git ran and said this directory is not inside a work tree.
    NotARepo { dir: PathBuf },
    /// git could not be run at all, so nothing was asked.
    GitUnavailable { err: String },
    /// `<profile>/worktrees` could not be created.
    RootUnwritable { root: PathBuf, err: String },
    /// `git worktree add` ran and refused; this is its stderr, verbatim.
    GitRefused { stderr: String },
    /// git ran the first probe, then could not be invoked for the cut.
    GitVanished { err: String },
}

/// The outcome of asking for a private checkout: the tree, or the reason there
/// is none.
///
/// A bare `Option` was the whole defect (#1333): five distinct causes rendered
/// as one sentence, so a reader could not tell "you are in the wrong
/// directory" from "git is missing" from "git refused, here is its stderr".
#[derive(Debug)]
pub(crate) enum TreeCut {
    /// A private checkout was cut for the child.
    Cut(SubagentWorktree),
    /// No checkout: the child shares the parent's directory. The cause is named
    /// so the receipt can say why and what would change it.
    None(NoTree),
}

impl TreeCut {
    /// The handle, if a tree was cut.
    pub(crate) fn tree(&self) -> Option<&SubagentWorktree> {
        match self {
            TreeCut::Cut(w) => Some(w),
            TreeCut::None(_) => None,
        }
    }

    /// Consume the outcome for its handle, if there is one.
    pub(crate) fn into_tree(self) -> Option<SubagentWorktree> {
        match self {
            TreeCut::Cut(w) => Some(w),
            TreeCut::None(_) => None,
        }
    }
}

impl NoTree {
    /// The cause, followed by the ONE remedy that would change the outcome.
    ///
    /// Kept to a clause per line: this enters the parent's context on every
    /// spawn, so it has to be readable without parsing prose.
    fn why(&self) -> String {
        match self {
            NoTree::NotARepo { dir } => format!(
                "{} is not inside a git repository — check where the session is (`pwd`), \
                 then move to an existing repo: `config_manager` \
                 `set_working_directory` (absolute) or `/cd <path>`",
                dir.display()
            ),
            NoTree::GitUnavailable { err } => {
                format!("git could not be run ({err}) — install git, or fix PATH")
            }
            NoTree::RootUnwritable { root, err } => format!(
                "the worktrees root {} could not be created ({err}) — fix permissions \
                 on that directory",
                root.display()
            ),
            // git's own words, because git's stderr IS the remedy.
            NoTree::GitRefused { stderr } => {
                let said = stderr.trim();
                format!(
                    "git refused to cut the tree and said: {}",
                    if said.is_empty() { "(nothing)" } else { said }
                )
            }
            NoTree::GitVanished { err } => {
                format!("git vanished mid-cut ({err}) — reinstall git, or fix PATH")
            }
        }
    }
}

/// The spawn receipt's `Worktree:` line (#965, #1333).
///
/// A parent plans a fan-out against a FILESYSTEM, and a child that got a
/// private checkout is not in the parent's directory — so the receipt has to
/// name the tree the child works in, or the parent plans against files its
/// child will never touch.
///
/// It equally has to name the absence. `None` is a normal outcome (outside a
/// repository, or when git refuses), not an omission: a parent that reads
/// silence cannot tell "isolated" from "unstated", and parallelising two
/// children into the one shared directory is exactly the collision the
/// checkout exists to prevent.
///
/// Both values are read off the HANDLE, which `create` built from [`paths`] —
/// the one definition. A second `format!("subagent/{agent_id}")` here would
/// name a branch git never made the moment either definition changed.
///
/// The absence is now a CAUSE ([`NoTree`]), not a bare `None` (#1333): the line
/// says why no tree exists and names the one remedy that would change it,
/// while keeping every guarantee the old line made — it starts `Worktree:
/// none`, it names the shared directory, and it carries the hazard sentence.
pub(crate) fn receipt_line(cut: &TreeCut, parent_dir: &Path) -> String {
    match cut {
        TreeCut::Cut(w) => format!("Worktree: {} at {}", w.branch, w.path.display()),
        TreeCut::None(why) => format!(
            "Worktree: none — {} — the child shares {} with you, so do not run two \
             children on the same files here",
            why.why(),
            parent_dir.display()
        ),
    }
}

/// Cut a private tree for `agent_id`, or report the cause there is none.
///
/// No tree is a normal outcome, not a failure: outside a repository, or when
/// git refuses, the child runs where it always did. What changed in #1333 is
/// that the caller is TOLD WHICH, because the five causes have five different
/// remedies and a bare `None` rendered them all as one sentence.
pub(crate) fn create(parent_dir: &Path, agent_id: &str) -> TreeCut {
    create_with_git(parent_dir, agent_id, "git")
}

/// [`create`], with the git program named so a test can reproduce the
/// "git could not be run" arm without corrupting `PATH` for a parallel run.
pub(crate) fn create_with_git(parent_dir: &Path, agent_id: &str, git: &str) -> TreeCut {
    match is_git_repo(parent_dir, git) {
        RepoProbe::InsideWorkTree => {}
        RepoProbe::NotARepo => {
            return TreeCut::None(NoTree::NotARepo {
                dir: parent_dir.to_path_buf(),
            });
        }
        RepoProbe::Unavailable(err) => return TreeCut::None(NoTree::GitUnavailable { err }),
    }

    let (branch, path) = paths(agent_id);

    if let Err(e) = std::fs::create_dir_all(worktree_root()) {
        tracing::warn!("sub-agent worktree: cannot create root: {e}");
        return TreeCut::None(NoTree::RootUnwritable {
            root: worktree_root(),
            err: e.to_string(),
        });
    }

    // A path left by a previous run makes `git worktree add` refuse outright.
    // That happens after a crash, and it would take the isolation down for
    // every later child while the stale directory sat there. Clear the
    // registration and the directory before asking for a new one; a tree that
    // held work was kept under a branch, which survives this.
    if path.exists() {
        tracing::info!(
            "sub-agent worktree: clearing a stale tree at {}",
            path.display()
        );
        let _ = Command::new("git")
            .args(["worktree", "remove", "--force"])
            .arg(&path)
            .current_dir(parent_dir)
            .output();
        let _ = std::fs::remove_dir_all(&path);
        let _ = Command::new("git")
            .args(["worktree", "prune"])
            .current_dir(parent_dir)
            .output();
    }

    let out = Command::new(git)
        .args(["worktree", "add", "--detach"])
        .arg(&path)
        .current_dir(parent_dir)
        .output();

    match out {
        Ok(o) if o.status.success() => {}
        Ok(o) => {
            let stderr = String::from_utf8_lossy(&o.stderr).trim().to_string();
            tracing::warn!(
                "sub-agent worktree: git refused, child will share the parent tree: {stderr}"
            );
            return TreeCut::None(NoTree::GitRefused { stderr });
        }
        Err(e) => {
            tracing::warn!("sub-agent worktree: could not run git: {e}");
            return TreeCut::None(NoTree::GitVanished { err: e.to_string() });
        }
    }

    // Branch inside the new tree so the parent's HEAD is untouched.
    let _ = Command::new("git")
        .args(["switch", "-c", &branch])
        .current_dir(&path)
        .output();

    clone_build_cache(parent_dir, &path);

    let base_commit = head_commit(&path);

    tracing::info!(
        "sub-agent worktree: {} on branch {}",
        path.display(),
        branch
    );
    TreeCut::Cut(SubagentWorktree {
        path,
        branch,
        repo: parent_dir.to_path_buf(),
        base_commit,
    })
}

/// The commit a tree currently sits on, if it can be read.
fn head_commit(dir: &Path) -> Option<String> {
    let out = Command::new("git")
        .args(["rev-parse", "HEAD"])
        .current_dir(dir)
        .output()
        .ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// The repository root a tree was cut from, read back from the tree itself.
///
/// `--git-common-dir` is the one query that answers this for a worktree: it
/// points at the SHARED `.git` of the repository the tree belongs to (a
/// worktree's own `.git` is a file naming that directory), so its parent is the
/// repository root.
///
/// Deliberately NOT `--path-format=absolute`: that flag needs git ≥ 2.31, and
/// this must work on whatever git the host has. A relative answer is resolved
/// against `dir` here instead — the only directory the answer can be relative
/// to, since git was asked with `current_dir(dir)`.
///
/// `None` when git cannot be asked or refuses, which degrades to "no handle"
/// rather than to a wrong repository — a wrong `repo` is what would make
/// `cleanup()` prune the wrong registration.
fn repo_root(dir: &Path) -> Option<PathBuf> {
    let out = Command::new("git")
        .args(["rev-parse", "--git-common-dir"])
        .current_dir(dir)
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let common = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if common.is_empty() {
        return None;
    }
    let common = PathBuf::from(common);
    let common = if common.is_absolute() {
        common
    } else {
        dir.join(common)
    };
    common.parent().map(Path::to_path_buf)
}

/// Rebuild a handle for a tree this process did not cut (#1206).
///
/// A resumed child runs in the tree its spawn cut, but `create()` is the only
/// other constructor and it cuts a FRESH tree — which would abandon exactly the
/// work the resume exists to continue. So the handle is derived from the
/// record: `branch` from [`paths`] (the one definition), `repo` from the tree's
/// own `--git-common-dir`, and `base_commit` from the persisted
/// [`WorkStatus::worktree_base`] — the only field of the four that the tree
/// cannot answer.
///
/// Returns `None` when the path is not a directory or the repository cannot be
/// read. That degrades to today's behaviour (the settle is a no-op) rather than
/// to a wrong removal: an unreadable tree is not an empty one.
///
/// **`recorded_base` is deliberately not guessed.** With `None`, `has_work()`
/// answers `true` through its `_ => true` arm, so a LEGACY record keeps its
/// tree and the parent is told there may be changes. That is over-cautious on
/// purpose: we genuinely do not know, and removing a tree that holds work is
/// the one outcome worse than keeping an empty one.
pub(crate) fn from_record(
    agent_id: &str,
    recorded_path: &Path,
    recorded_base: Option<&str>,
) -> Option<SubagentWorktree> {
    if !recorded_path.is_dir() {
        return None;
    }
    let repo = repo_root(recorded_path)?;
    let (branch, _) = paths(agent_id);
    tracing::info!(
        "sub-agent worktree: rebuilt handle for {} on branch {branch} (repo {})",
        recorded_path.display(),
        repo.display()
    );
    Some(SubagentWorktree {
        path: recorded_path.to_path_buf(),
        branch,
        repo,
        base_commit: recorded_base.map(str::to_string),
    })
}

impl SubagentWorktree {
    /// Does this tree hold anything worth keeping?
    ///
    /// Either a commit the branch carries, or an uncommitted edit. Both mean
    /// the tree must survive: discarding a child's work silently is the one
    /// outcome worse than the collisions this exists to prevent.
    pub(crate) fn has_work(&self) -> bool {
        let dirty = Command::new("git")
            .args(["status", "--porcelain"])
            .current_dir(&self.path)
            .output()
            .map(|o| !o.stdout.is_empty())
            .unwrap_or(true);
        if dirty {
            return true;
        }
        // Committed work is HEAD having moved off the commit the tree was cut
        // from. When the base could not be read, assume work rather than risk
        // removing a tree that holds some.
        match (&self.base_commit, head_commit(&self.path)) {
            (Some(base), Some(head)) => &head != base,
            _ => true,
        }
    }

    /// What the parent should be told about this tree, if anything.
    ///
    /// A tree that was returned needs no mention. One that was kept does: the
    /// work is real, it is not on the parent's branch, and nothing else in the
    /// result would say so. Leaving that to a log line is how isolation turns
    /// a clobbering problem into a stranded-work problem.
    pub(crate) fn parent_notice(&self, removed: bool) -> Option<String> {
        (!removed).then(|| {
            format!(
                "\n\n---\nThis agent worked in its own checkout and left changes there.\n\
                 Branch: `{}`\nPath: `{}`\n\
                 Review with `git -C {} status`, and land it with \
                 `git merge {}` from the main tree when you want it.",
                self.branch,
                self.path.display(),
                self.path.display(),
                self.branch,
            )
        })
    }

    /// Remove the tree when the child left nothing behind.
    ///
    /// A tree holding work is kept, and its branch named in the log so it can
    /// be found later. Returns whether the tree was removed.
    pub(crate) fn cleanup(&self) -> bool {
        if self.has_work() {
            tracing::info!(
                "sub-agent worktree kept: {} has work on branch {}",
                self.path.display(),
                self.branch
            );
            return false;
        }
        let removed = Command::new("git")
            .args(["worktree", "remove", "--force"])
            .arg(&self.path)
            .current_dir(&self.repo)
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false);
        if !removed {
            tracing::warn!(
                "sub-agent worktree: could not remove {}, leaving it for `git worktree prune`",
                self.path.display()
            );
        }
        removed
    }
}
