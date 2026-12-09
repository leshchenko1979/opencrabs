//! What the harness OBSERVED about a child's round (#1205, trimmed in #1207).
//!
//! # Why this is its own module
//!
//! [`ChildEvidence`] is gathered in ONE place, at ONE moment: at exit, from
//! git, in the child's own directory.
//!
//! It used to have a second half — a sink fed by the progress callback that
//! collected the paths handed to a write tool — and that half was a LIE by
//! omission. A sink only ever sees a write TOOL's arguments, so a child that
//! wrote with `bash` (`cat > f`, `tee`, `sed -i`, `cp`, `mv`, `dd`, a compiled
//! binary) or with `run_code` (arbitrary Python `open()`) wrote files the
//! harness never observed. Catching those by parsing command strings would be
//! a heuristic — the same class of guess that made a self-reported `tests_run`
//! unacceptable — so the sink is gone and the file list is derived from git,
//! which judges every write by its RESULT.
//!
//! The ONE run loop ([`super::child_run`]) calls [`collect`] once, so no
//! adapter has to know how the record is built.
//!
//! # Every field is an observation
//!
//! An absent value means the harness could not look, never that the answer was
//! "no". A `None` `head_sha` is not a child that committed nothing — it is a
//! child whose directory was not a repository. That distinction is why every
//! git leg is fail-soft all the way down: a missing `git`, a hung index lock, a
//! non-zero exit and a timeout all yield absent, and none of them can turn a
//! completed child into a failed one.

use crate::brain::agent::service::work_status::{ChildEvidence, CommitRef};
use std::collections::BTreeSet;
use std::path::Path;
use std::time::Duration;

/// How many paths [`ChildEvidence::git_changed_paths`] may carry.
///
/// A cap, not a target: the list is for "which files did this child touch", and
/// a child that touched more than this is better described by its report than
/// by a longer list. Hitting the cap sets [`ChildEvidence::truncated`] so a
/// reader never mistakes the list for the whole round.
const MAX_FILES: usize = 200;

/// How many commits [`ChildEvidence::commits`] may carry.
const MAX_COMMITS: usize = 100;

/// How long ONE `git` call may take before the field is left absent.
///
/// Bounded because this runs on a child's exit path: a hung git (a stale
/// `index.lock` is the common cause) must not be able to hold a finished child
/// open. Five seconds is long enough for `log` on any real repository and short
/// enough that nobody waits on it.
const GIT_TIMEOUT: Duration = Duration::from_secs(5);

/// Gather everything the harness can observe about a finished child (#1205).
///
/// `cwd` is the directory the child actually worked in, resolved by the adapter
/// that chose it. `None` — which is what a resume whose recorded tree was gone
/// reports — leaves every field absent. It is NEVER defaulted to
/// `std::env::current_dir()`: the daemon's cwd on this box is a peer lane's
/// checkout, and a fabricated `head_sha` is worse than an absent one.
///
/// `base_sha` is the worktree's cut point (#1206), read off the record. Without
/// it `commits` and the committed half of `git_changed_paths` stay empty rather
/// than describing every commit in the repository — a list of "all history"
/// would read as the child's work, which is the opposite of the truth. It is
/// the RANGE, not a fact about the round, so it does not land on the record.
pub(crate) async fn collect(cwd: Option<&Path>, base_sha: Option<String>) -> ChildEvidence {
    let mut evidence = ChildEvidence::default();

    let Some(cwd) = cwd else {
        return evidence;
    };

    if let Some(head) = git(cwd, &["rev-parse", "HEAD"]).await {
        let head = head.trim().to_string();
        if !head.is_empty() {
            evidence.head_sha = Some(head);
        }
    }

    let mut files: BTreeSet<String> = BTreeSet::new();
    let mut capped = false;

    // `status --porcelain` prints nothing at all for a clean tree, so an empty
    // body is the answer — and only a SUCCESSFUL call is allowed to say so: an
    // unreadable tree is not a clean one.
    //
    // `-uall` expands an untracked DIRECTORY into the files inside it: a record
    // that says `src/` says nothing about what the child wrote.
    let status = git(cwd, &["status", "--porcelain", "-z", "-uall"]).await;
    if let Some(status) = status.as_deref() {
        evidence.tree_clean = Some(status.is_empty());
        for path in porcelain_paths(status) {
            record_path(&mut files, &mut capped, path);
        }
    }

    if let Some(base) = base_sha {
        let range = format!("{base}..HEAD");
        // `%H` and `%s` joined by a NUL: a subject can contain almost any byte
        // a shell can pass, but not a NUL, so one split at the first NUL is
        // unambiguous and the subject needs no escaping.
        if let Some(list) = git(cwd, &["log", "--format=%H%x00%s", range.as_str()]).await {
            let mut commits: Vec<CommitRef> = list
                .lines()
                .filter_map(|line| line.split_once('\0'))
                .filter(|(sha, _)| !sha.trim().is_empty())
                .map(|(sha, subject)| CommitRef {
                    sha: sha.trim().to_string(),
                    subject: subject.trim().to_string(),
                })
                .collect();
            if commits.len() > MAX_COMMITS {
                commits.truncate(MAX_COMMITS);
                evidence.truncated = true;
            }
            evidence.commits = commits;
        }

        // `-z` for the same reason `status` takes it: without it git QUOTES a
        // non-ASCII path as `"\303\251"`, which would put a path that does not
        // exist on the record.
        if let Some(list) = git(cwd, &["diff", "--name-only", "-z", range.as_str()]).await {
            for path in list.split('\0').filter(|path| !path.is_empty()) {
                record_path(&mut files, &mut capped, path);
            }
        }
    }

    // A `BTreeSet` keeps the record deterministic — the same tree yields the
    // same list in the same order — and dedupes a file that both sources
    // report, which is the common case (committed in the range, edited again).
    evidence.git_changed_paths = files.into_iter().collect();
    evidence.truncated |= capped;

    evidence
}

/// Add one path, refusing to grow the set past [`MAX_FILES`].
///
/// A repeat is not an overflow: the same file can arrive from both sources, and
/// collapsing it is the point of the set.
fn record_path(set: &mut BTreeSet<String>, capped: &mut bool, path: &str) {
    if path.is_empty() {
        return;
    }
    if set.len() >= MAX_FILES && !set.contains(path) {
        *capped = true;
        return;
    }
    set.insert(path.to_string());
}

/// The paths `git status --porcelain -z` reported, the NEW path for a rename.
///
/// `-z` matters twice, and both are load-bearing:
///
/// * fields are NUL-separated and UNQUOTED, so a non-ASCII path arrives as
///   itself instead of as git's `"\303\251"` escape;
/// * a rename or copy is TWO fields — `R  new\0old\0` — where the second is the
///   ORIGINAL path. It must be consumed, or the old name would be recorded as a
///   change the child made and the new one counted twice.
fn porcelain_paths(out: &str) -> Vec<&str> {
    let mut fields = out.split('\0');
    let mut paths = Vec::new();
    while let Some(field) = fields.next() {
        // The shortest entry there can be is `XY SP c`.
        if field.len() < 4 {
            continue;
        }
        let (status, rest) = field.split_at(2);
        let path = rest.strip_prefix(' ').unwrap_or(rest);
        if status.starts_with('R') || status.starts_with('C') {
            // The next field is the ORIGINAL path of this rename or copy.
            fields.next();
        }
        if !path.is_empty() {
            paths.push(path);
        }
    }
    paths
}

/// One bounded `git` call in `dir`, as its stdout on success.
///
/// `None` on ANY of: the binary missing, a non-zero exit, a timeout, or output
/// that is not UTF-8. All of them mean "could not look", which is exactly what
/// an absent evidence field says — and none of them may propagate, because a
/// child that finished must not be reclassified as failed by a `git` problem.
async fn git(dir: &Path, args: &[&str]) -> Option<String> {
    // The `Command` is BOUND before `output()`: that method borrows it, and a
    // future holding a borrow of a statement temporary does not outlive the
    // statement. `kill_on_drop` is what makes the timeout real — without it the
    // future is dropped while the git process keeps running, and a hung git
    // would outlive the very bound meant to contain it.
    let mut cmd = tokio::process::Command::new("git");
    cmd.arg("-C").arg(dir).args(args).kill_on_drop(true);
    let call = cmd.output();
    let output = tokio::time::timeout(GIT_TIMEOUT, call).await.ok()?.ok()?;
    if !output.status.success() {
        return None;
    }
    String::from_utf8(output.stdout).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::process::Command;

    /// A throwaway repository, removed on `Drop`.
    ///
    /// Real git, not a fixture: every fact under test is read by shelling out,
    /// so a fake directory would prove the code compiles and nothing about
    /// where it looked. The identity is set IN THE REPO, so the box's global
    /// git config is not required to commit.
    struct TempRepo {
        dir: PathBuf,
    }

    impl Drop for TempRepo {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    impl TempRepo {
        fn new(tag: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "opencrabs-1207-evidence-{tag}-{}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).expect("repo dir");
            Self { dir }
        }

        fn git(&self, args: &[&str]) -> String {
            let out = Command::new("git")
                .args(args)
                .current_dir(&self.dir)
                .output()
                .expect("git runs");
            assert!(
                out.status.success(),
                "git {args:?} failed: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        }

        /// A repository with one commit holding `seed.txt`.
        fn with_commit(tag: &str) -> Self {
            let repo = Self::new(tag);
            repo.git(&["init", "-q"]);
            repo.git(&["config", "user.email", "test@example.invalid"]);
            repo.git(&["config", "user.name", "Test"]);
            repo.write("seed.txt", "original\n");
            repo.git(&["add", "-A"]);
            repo.git(&["commit", "-qm", "initial"]);
            repo
        }

        fn write(&self, name: &str, body: &str) {
            let path = self.dir.join(name);
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent).expect("parent dir");
            }
            std::fs::write(path, body).expect("write file");
        }

        fn head(&self) -> String {
            self.git(&["rev-parse", "HEAD"])
        }
    }

    #[tokio::test]
    async fn committed_changes_are_listed_from_the_range() {
        let repo = TempRepo::with_commit("range");
        let base = repo.head();
        repo.write("child.rs", "fn main() {}\n");
        repo.git(&["add", "-A"]);
        repo.git(&["commit", "-qm", "the child's work"]);

        let evidence = collect(Some(&repo.dir), Some(base)).await;
        assert_eq!(
            evidence.git_changed_paths,
            vec!["child.rs".to_string()],
            "the committed half comes from `git diff --name-only <base>..HEAD`"
        );
        assert_eq!(evidence.commits.len(), 1, "and so does the commit list");
        assert_eq!(
            evidence.commits[0].subject, "the child's work",
            "the subject rides along with the sha"
        );
        assert!(!evidence.truncated);
    }

    #[tokio::test]
    async fn untracked_files_in_the_working_tree_are_listed() {
        let repo = TempRepo::with_commit("untracked");
        // No `add`: the file exists only in the tree. This is the case the old
        // tool sink got wrong whenever the write did not go through a tool.
        repo.write("scratch/out.rs", "fn main() {}\n");

        let evidence = collect(Some(&repo.dir), None).await;
        assert_eq!(
            evidence.git_changed_paths,
            vec!["scratch/out.rs".to_string()],
            "`status -uall` expands the untracked directory into its file"
        );
        assert_eq!(evidence.tree_clean, Some(false));
    }

    #[tokio::test]
    async fn a_modified_tracked_file_is_listed() {
        let repo = TempRepo::with_commit("modified");
        repo.write("seed.txt", "edited\n");

        let evidence = collect(Some(&repo.dir), None).await;
        assert_eq!(evidence.git_changed_paths, vec!["seed.txt".to_string()]);
        assert_eq!(evidence.tree_clean, Some(false));
    }

    #[tokio::test]
    async fn a_directory_that_is_not_a_repo_yields_nothing() {
        let plain = TempRepo::new("plain");
        plain.write("orphan.txt", "not in any repo\n");

        let evidence = collect(Some(&plain.dir), None).await;
        assert!(
            evidence.git_changed_paths.is_empty(),
            "no repository means no observation — never a guess"
        );
        assert_eq!(evidence.head_sha, None);
        assert_eq!(evidence.tree_clean, None, "an unreadable tree is not clean");
        assert!(evidence.commits.is_empty());

        // And no directory at all is the same answer, with no fallback to the
        // process's own cwd.
        let none = collect(None, None).await;
        assert_eq!(none, ChildEvidence::default());
    }

    #[tokio::test]
    async fn a_non_ascii_path_is_recorded_unquoted() {
        let repo = TempRepo::with_commit("non-ascii");
        // Without `-z`, git prints this as "\303\251" — a path that does not
        // exist. This is the regression test for that quoting.
        repo.write("café.rs", "fn main() {}\n");

        let evidence = collect(Some(&repo.dir), None).await;
        assert_eq!(
            evidence.git_changed_paths,
            vec!["café.rs".to_string()],
            "a non-ASCII path must arrive as itself, not as git's octal escape"
        );
    }

    #[tokio::test]
    async fn a_rename_records_the_new_path_once() {
        let repo = TempRepo::with_commit("rename");
        repo.write("old.rs", "fn main() {}\n");
        repo.git(&["add", "-A"]);
        repo.git(&["commit", "-qm", "add old"]);
        repo.git(&["mv", "old.rs", "new.rs"]);

        let evidence = collect(Some(&repo.dir), None).await;
        assert_eq!(
            evidence.git_changed_paths,
            vec!["new.rs".to_string()],
            "the ORIGINAL path is the second field of an `R` entry, not an entry"
        );
    }

    /// The cap is real and is RECORDED, on the source that can grow without a
    /// commit: the working tree.
    #[tokio::test]
    async fn the_file_cap_holds_and_sets_truncated() {
        let repo = TempRepo::with_commit("cap");
        for i in 0..(MAX_FILES + 3) {
            repo.write(&format!("bulk/f{i}.rs"), "fn main() {}\n");
        }

        let evidence = collect(Some(&repo.dir), None).await;
        assert_eq!(
            evidence.git_changed_paths.len(),
            MAX_FILES,
            "capped, not dropped"
        );
        assert!(
            evidence.truncated,
            "a full-length list must say it is a PREFIX"
        );
    }
}
