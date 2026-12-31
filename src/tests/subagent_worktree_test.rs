//! A sub-agent works in its own checkout, or in the parent's, never in a
//! half-isolated state.
//!
//! Children inherited the parent's directory, so a fan-out collided by
//! construction: several spawned at once wrote the same bytes with no
//! arbitration (#1151).

use std::process::Command;

use tempfile::TempDir;

use crate::brain::tools::subagent::worktree::create;

/// A real repository with one commit, since every operation here shells out to
/// git and a fake directory would prove nothing.
fn repo() -> TempDir {
    let dir = TempDir::new().expect("tempdir");
    let run = |args: &[&str]| {
        Command::new("git")
            .args(args)
            .current_dir(dir.path())
            .output()
            .expect("git runs");
    };
    run(&["init", "-q"]);
    run(&["config", "user.email", "test@example.invalid"]);
    run(&["config", "user.name", "Test"]);
    std::fs::write(dir.path().join("shared.txt"), "original\n").unwrap();
    run(&["add", "-A"]);
    run(&["commit", "-qm", "initial"]);
    dir
}

/// Run `f` with the profile home pointed at a throwaway directory.
///
/// Every test here needs it, because `create()` does not derive the worktree
/// path from the parent repo it is handed — it takes it from the profile home:
///
/// ```text
/// worktree_root() -> resolve_profile_home().join("worktrees")
/// ```
///
/// So passing an isolated `TempDir` as the parent *reads* as isolation and is
/// not: the checkout still landed in the developer's real
/// `~/.opencrabs/worktrees/`. Two of these tests keep their tree deliberately,
/// which means the leak was the assertion succeeding, and the leftovers then
/// failed the NEXT run by sending `create()` down its stale-path branch (#1535).
///
/// The override is task-local, so unlike pointing `$HOME` at a tempdir it stays
/// correct under a parallel run (#912).
fn in_isolated_home<T>(f: impl FnOnce() -> T) -> T {
    let home = TempDir::new().expect("tempdir");
    crate::config::profile::with_home_override(home.path().to_path_buf(), f)
}

#[test]
fn a_child_gets_a_checkout_of_its_own() {
    in_isolated_home(|| {
        let parent = repo();
        let wt = create(parent.path(), "aaaa1111")
            .into_tree()
            .expect("worktree in a real repo");

        assert!(wt.path.is_dir(), "the child has somewhere to work");
        assert_ne!(wt.path, parent.path(), "and it is not the parent's tree");
        assert!(
            wt.path.join("shared.txt").is_file(),
            "with the repo's files"
        );
        assert_eq!(wt.branch, "subagent/aaaa1111");

        wt.cleanup();
    });
}

#[test]
fn two_children_editing_one_file_do_not_clobber_each_other() {
    in_isolated_home(|| {
        // The reported failure, reproduced: this is what sharing the parent's tree
        // could not do.
        let parent = repo();
        let a = create(parent.path(), "aaaa2222")
            .into_tree()
            .expect("first child");
        let b = create(parent.path(), "bbbb2222")
            .into_tree()
            .expect("second child");

        std::fs::write(a.path.join("shared.txt"), "written by A\n").unwrap();
        std::fs::write(b.path.join("shared.txt"), "written by B\n").unwrap();

        assert_eq!(
            std::fs::read_to_string(a.path.join("shared.txt")).unwrap(),
            "written by A\n"
        );
        assert_eq!(
            std::fs::read_to_string(b.path.join("shared.txt")).unwrap(),
            "written by B\n"
        );
        assert_eq!(
            std::fs::read_to_string(parent.path().join("shared.txt")).unwrap(),
            "original\n",
            "and the parent's tree is untouched by either"
        );

        a.cleanup();
        b.cleanup();
    });
}

#[test]
fn an_untouched_tree_is_returned() {
    in_isolated_home(|| {
        let parent = repo();
        let wt = create(parent.path(), "cccc3333")
            .into_tree()
            .expect("worktree");
        let path = wt.path.clone();

        assert!(wt.cleanup(), "nothing was done in it, so it goes away");
        assert!(!path.is_dir(), "no orphan left behind");
    });
}

#[test]
fn a_tree_holding_uncommitted_work_is_kept() {
    in_isolated_home(|| {
        // Silently discarding a child's work would be worse than the collisions
        // this exists to prevent.
        let parent = repo();
        let wt = create(parent.path(), "dddd4444")
            .into_tree()
            .expect("worktree");
        std::fs::write(wt.path.join("shared.txt"), "unsaved work\n").unwrap();

        assert!(wt.has_work());
        assert!(!wt.cleanup(), "kept rather than removed");
        assert!(wt.path.is_dir(), "and the work is still on disk");
    });
}

#[test]
fn a_tree_holding_a_commit_is_kept() {
    in_isolated_home(|| {
        let parent = repo();
        let wt = create(parent.path(), "eeee5555")
            .into_tree()
            .expect("worktree");
        std::fs::write(wt.path.join("new.txt"), "committed work\n").unwrap();
        for args in [
            vec!["config", "user.email", "test@example.invalid"],
            vec!["config", "user.name", "Test"],
            vec!["add", "-A"],
            vec!["commit", "-qm", "child work"],
        ] {
            Command::new("git")
                .args(&args)
                .current_dir(&wt.path)
                .output()
                .expect("git runs");
        }

        assert!(wt.has_work(), "a commit counts as work");
        assert!(!wt.cleanup());
    });
}

#[test]
fn outside_a_repository_the_child_shares_the_parent_directory() {
    in_isolated_home(|| {
        // Not a failure: it is the behaviour that exists today, and a child that
        // cannot get its own tree must still run.
        let plain = TempDir::new().unwrap();
        let cut = create(plain.path(), "ffff6666");
        assert!(
            cut.tree().is_none(),
            "a directory outside any repository yields no checkout"
        );
    });
}

#[test]
fn a_kept_tree_is_named_in_what_the_parent_reads() {
    in_isolated_home(|| {
        // Isolation without this turns clobbering into stranded work: the child's
        // changes are real, they are not on the parent's branch, and nothing in
        // the result would say so.
        let parent = repo();
        let wt = create(parent.path(), "9999aaaa")
            .into_tree()
            .expect("worktree");
        std::fs::write(wt.path.join("shared.txt"), "child work\n").unwrap();

        let removed = wt.cleanup();
        assert!(!removed, "a tree holding work is kept");

        let notice = wt.parent_notice(removed).expect("the parent is told");
        assert!(
            notice.contains("subagent/9999aaaa"),
            "names the branch: {notice}"
        );
        assert!(notice.contains("git merge"), "and how to land it: {notice}");
    });
}

#[test]
fn a_returned_tree_is_not_mentioned_at_all() {
    in_isolated_home(|| {
        // Most children change nothing. Reporting a branch for every one of them
        // would bury the cases that matter.
        let parent = repo();
        let wt = create(parent.path(), "8888bbbb")
            .into_tree()
            .expect("worktree");

        let removed = wt.cleanup();
        assert!(removed);
        assert!(wt.parent_notice(removed).is_none());
    });
}

/// #965: the `Worktree:` line a parent reads back in the spawn result.
///
/// The defect was SILENCE, not a wrong value. A parent plans a fan-out against
/// a filesystem, and a child that got a private checkout is not in the parent's
/// directory — so the receipt has to name the tree, or say outright that there
/// is none and the child shares the parent's. Both arms are asserted, because
/// `None` is the case that must be STATED rather than omitted.
mod spawn_receipt {
    use super::{TempDir, create, in_isolated_home, repo};
    use crate::brain::tools::subagent::worktree::{NoTree, TreeCut, paths, receipt_line};

    /// The `Some` arm: branch AND path, read off the handle `create` returned.
    #[test]
    fn a_child_with_a_checkout_is_named_by_branch_and_path() {
        in_isolated_home(|| {
            let parent = repo();
            let wt = create(parent.path(), "5555dddd")
                .into_tree()
                .expect("worktree in a real repo");

            let line = receipt_line(&TreeCut::Cut(wt.clone()), parent.path());

            assert!(
                line.starts_with("Worktree: "),
                "the line must lead with its label, got: {line}"
            );
            assert!(
                line.contains(&wt.branch),
                "the branch must be named so the parent can merge it: {line}"
            );
            assert!(
                line.contains(&wt.path.display().to_string()),
                "the path must be named so the parent can open it: {line}"
            );
            assert_eq!(
                line,
                format!("Worktree: {} at {}", wt.branch, wt.path.display()),
                "exactly branch-at-path, so a parent can read it without parsing prose"
            );

            // One definition of both values (`paths`). A second `format!` that
            // drifted would fail here rather than quietly naming a tree git
            // never made.
            let (branch, path) = paths("5555dddd");
            assert_eq!(wt.branch, branch, "the branch has ONE definition");
            assert_eq!(wt.path, path, "the path has ONE definition");

            wt.cleanup();
        });
    }

    /// The `None` arm: the parent's directory, NAMED, plus the hazard.
    ///
    /// A silent omission is the whole defect, so the assertion is on the
    /// content of the sentence — not merely that a line exists.
    #[test]
    fn a_child_sharing_the_parent_tree_says_so_and_names_the_directory() {
        let parent = std::path::Path::new("/srv/project");

        let line = receipt_line(
            &TreeCut::None(NoTree::NotARepo {
                dir: parent.to_path_buf(),
            }),
            parent,
        );

        assert!(
            line.starts_with("Worktree: none"),
            "the absence must be stated, not omitted, got: {line}"
        );
        assert!(
            line.contains("/srv/project"),
            "the shared directory must be NAMED — it is where the child works: {line}"
        );
        assert!(
            line.contains("do not run two children on the same files"),
            "and the parallelisation hazard must be spelled out: {line}"
        );
    }

    /// `None` is not hypothetical: it is exactly what a spawn outside a
    /// repository produces. Driven through `create`, so the arm a real non-repo
    /// spawn takes is the arm under test.
    #[test]
    fn a_non_repo_spawn_receipt_names_the_shared_directory() {
        let dir = TempDir::new().expect("tempdir");

        let tree = create(dir.path(), "9999eeee");

        assert!(
            tree.tree().is_none(),
            "a directory that is not a repository yields no checkout"
        );
        let line = receipt_line(&tree, dir.path());
        assert!(
            line.contains(&dir.path().display().to_string()),
            "with no tree the receipt still names where the child works: {line}"
        );
    }

    /// The line is WIRED INTO the receipt, between `Brain:` and `Talk to it:`,
    /// and the two fields `plan_card` parses stay first and second.
    ///
    /// Pinned as source because the format string is inline in the tool body —
    /// the same technique `subagent_comm_harmony_test` uses for the ack. The
    /// order matters twice: `plan_card.rs` splits on `with id: ` to find the
    /// child id, so the ack must lead and `Session:` follow it; and #965 asks
    /// for the worktree beside `Brain:`.
    #[test]
    fn the_receipt_places_the_worktree_line_after_brain_and_before_the_verbs() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("src/brain/tools/subagent_host/spawn.rs");
        let src = std::fs::read_to_string(&path)
            .unwrap_or_else(|e| panic!("read {}: {e}", path.display()));

        assert!(
            src.contains(
                r#""Spawned sub-agent '{}' with id: {}\nSession: {}\nAccess: {}\nBrain: {}\n{}\n"#
            ),
            "the receipt must keep the ack and `Session:` first and second, and \
             interpolate the worktree line immediately after `Brain:` (#965, #155)"
        );
        assert!(
            src.contains("worktree_line,"),
            "the new slot must be fed from `worktree::receipt_line`, not a second \
             format string that could drift (#965)"
        );
        let brain = src.find("Brain: {}\\n{}").expect("the Brain slot");
        let talk = src.find("Talk to it:").expect("the verbs sentence");
        assert!(
            brain < talk,
            "the worktree line must render above `Talk to it:` (#965)"
        );
    }
}

/// The isolation `in_isolated_home` provides, asserted rather than assumed.
///
/// Nothing in the eight tests above would notice losing it: they hand `create()`
/// an isolated parent repo and check the returned path, and every one of those
/// assertions passes just as well when the checkout is sitting in the
/// developer's real `~/.opencrabs/worktrees/`. That is how five fixture
/// directories ended up there (#1535) — the leak was silent because the tests
/// only ever ask about the tree, never about where it is.
#[test]
fn a_worktree_lands_under_the_overridden_home_and_not_the_real_one() {
    let home = TempDir::new().expect("tempdir");
    let parent = repo();
    let live = crate::config::profile::base_opencrabs_dir();

    let path = crate::config::profile::with_home_override(home.path().to_path_buf(), || {
        let wt = create(parent.path(), "7777cccc")
            .into_tree()
            .expect("worktree in a real repo");
        let path = wt.path.clone();
        wt.cleanup();
        path
    });

    assert!(
        path.starts_with(home.path()),
        "the override must redirect the worktree root, got {}",
        path.display()
    );
    assert!(
        !path.starts_with(&live),
        "a test must never write into the real profile home: {}",
        path.display()
    );
}

/// #1333: the receipt names the CAUSE and the REMEDY, one arm per cause.
///
/// Before this, five distinct failures rendered the same sentence — "not a git
/// repo, or git refused" — so a parent could not tell "you are in the wrong
/// directory" (fixable in one command) from "git is missing" (fixable another
/// way) from "the worktrees root is unwritable". The five arms below pin the
/// distinguishing text, and the collapse test pins that none of them silently
/// regresses to the lumped sentence.
mod receipt_names_the_cause {
    use super::{TempDir, create, in_isolated_home, repo};
    use crate::brain::tools::subagent::worktree::{
        NoTree, RepoProbe, TreeCut, create_with_git, is_git_repo, receipt_line,
    };
    use std::path::Path;

    /// What the old lumped sentence said — the string no cause may collapse to.
    const GENERIC: &str = "no private checkout — not a git repo, or git refused";

    /// Every arm carries the same three guarantees: the `Worktree: none`
    /// prefix, the NAMED shared directory, and the parallelisation hazard
    /// (#965) that no cause may drop on its way to being more specific.
    fn assert_common_guarantees(line: &str, shared_dir: &Path) {
        assert!(
            line.starts_with("Worktree: none"),
            "every no-tree arm still starts `Worktree: none`: {line}"
        );
        assert!(
            line.contains(&shared_dir.display().to_string()),
            "every no-tree arm still names the shared directory: {line}"
        );
        assert!(
            line.contains("do not run two children on the same files"),
            "every no-tree arm still carries the hazard (#965): {line}"
        );
        // ~300 chars is the target; 340 is the ceiling a tempdir-length path
        // still has to fit under. A receipt nobody can read is not worth
        // printing, and a receipt that swamps the context is worse.
        assert!(
            line.chars().count() <= 340,
            "one line, ~300 chars max, got {}: {line}",
            line.chars().count()
        );
    }

    /// Every `NoTree` cause, built directly, with the text it must carry.
    ///
    /// The parent dirs vary in length on purpose: the 300-char ceiling is a
    /// real constraint, and a single short fixture would hide a long arm.
    fn all_causes() -> Vec<NoTree> {
        vec![
            NoTree::NotARepo {
                dir: Path::new("/srv/project").to_path_buf(),
            },
            NoTree::GitUnavailable {
                err: "No such file or directory (os error 2)".to_string(),
            },
            NoTree::RootUnwritable {
                root: Path::new("/root/.opencrabs/profiles/ops/worktrees").to_path_buf(),
                err: "Permission denied (os error 13)".to_string(),
            },
            NoTree::GitRefused {
                stderr: "fatal: '/tmp/wt/aaaa' already exists".to_string(),
            },
            NoTree::GitVanished {
                err: "No such file or directory (os error 2)".to_string(),
            },
        ]
    }

    /// The five causes say FIVE DIFFERENT THINGS, and each names the one remedy
    /// that would change the outcome.
    #[test]
    fn each_cause_names_itself_and_its_remedy() {
        let shared = Path::new("/srv/project");
        let line = |cause: NoTree| receipt_line(&TreeCut::None(cause), shared);

        // 1. Not a repository — and the remedy is about the DIRECTORY.
        let not_a_repo = line(NoTree::NotARepo {
            dir: shared.to_path_buf(),
        });
        assert_common_guarantees(&not_a_repo, shared);
        assert!(
            not_a_repo.contains("/srv/project is not inside a git repository"),
            "names the directory that is not a repo: {not_a_repo}"
        );
        assert!(
            not_a_repo.contains("`pwd`"),
            "tells the reader to check where the session actually is: {not_a_repo}"
        );
        assert!(
            not_a_repo.contains("set_working_directory") && not_a_repo.contains("/cd <path>"),
            "and names both ways to move the session: {not_a_repo}"
        );
        assert!(
            !not_a_repo.contains("git init"),
            "the remedy is NEVER to create a repository (owner ruling, #1333): {not_a_repo}"
        );

        // 2. git could not be RUN — a different defect with a different remedy.
        let unavailable = line(NoTree::GitUnavailable {
            err: "No such file or directory (os error 2)".to_string(),
        });
        assert_common_guarantees(&unavailable, shared);
        assert!(
            unavailable.contains("git could not be run"),
            "says git could not be run: {unavailable}"
        );
        assert!(
            unavailable.contains("install git") && unavailable.contains("PATH"),
            "and the remedy is install git / fix PATH: {unavailable}"
        );

        // 3. The worktrees root cannot be created — path, io error, permissions.
        let unwritable = line(NoTree::RootUnwritable {
            root: Path::new("/root/.opencrabs/profiles/ops/worktrees").to_path_buf(),
            err: "Permission denied (os error 13)".to_string(),
        });
        assert_common_guarantees(&unwritable, shared);
        assert!(
            unwritable.contains("/root/.opencrabs/profiles/ops/worktrees"),
            "names the worktrees root: {unwritable}"
        );
        assert!(
            unwritable.contains("Permission denied (os error 13)"),
            "and the io error: {unwritable}"
        );
        assert!(
            unwritable.contains("permissions"),
            "and points at permissions on that directory: {unwritable}"
        );

        // 4. git refused — its own stderr, VERBATIM, is the remedy.
        let refused = line(NoTree::GitRefused {
            stderr: "fatal: '/tmp/wt/aaaa' already exists".to_string(),
        });
        assert_common_guarantees(&refused, shared);
        assert!(
            refused.contains("fatal: '/tmp/wt/aaaa' already exists"),
            "git's stderr must reach the parent verbatim — it used to reach only the \
             daemon log: {refused}"
        );

        // 5. git vanished mid-cut — the io error.
        let vanished = line(NoTree::GitVanished {
            err: "No such file or directory (os error 2)".to_string(),
        });
        assert_common_guarantees(&vanished, shared);
        assert!(
            vanished.contains("No such file or directory (os error 2)"),
            "the io error must be named: {vanished}"
        );
        assert!(
            vanished.contains("reinstall git") || vanished.contains("PATH"),
            "and the remedy is about git on PATH: {vanished}"
        );

        // The fixed fixtures are all under the ~300-char target.
        for cause in all_causes() {
            let line = receipt_line(&TreeCut::None(cause), shared);
            assert!(
                line.chars().count() <= 300,
                "target is ~300 chars per cause, got {}: {line}",
                line.chars().count()
            );
        }

        // All five are DISTINCT: no pair of causes renders the same sentence.
        let rendered: Vec<String> = all_causes()
            .into_iter()
            .map(|c| receipt_line(&TreeCut::None(c), shared))
            .collect();
        for (i, a) in rendered.iter().enumerate() {
            for (j, b) in rendered.iter().enumerate() {
                if i != j {
                    assert_ne!(a, b, "causes {i} and {j} render identically: {a}");
                }
            }
        }
    }

    /// NO cause collapses back to the lumped sentence #1333 exists to kill, and
    /// the missing-git arm NEVER claims the directory is not a repository — the
    /// misdiagnosis.
    #[test]
    fn no_cause_collapses_to_the_generic_sentence_and_missing_git_is_not_a_non_repo() {
        let shared = Path::new("/srv/project");
        for cause in all_causes() {
            let line = receipt_line(&TreeCut::None(cause), shared);
            // Split the two clauses at the hazard so the assertion is about
            // the CAUSE clause, which is where the lumping lived.
            let cause_clause = line
                .split(" — the child shares")
                .next()
                .expect("the line has a cause clause");
            assert!(
                !line.contains(GENERIC),
                "this cause still renders the old lumped sentence: {line}"
            );
            assert!(
                !cause_clause.contains("or git refused"),
                "the cause clause must not leave the reader guessing between causes: {line}"
            );
        }

        // The missing-git arm must not read as NotARepo. This is the defect.
        let unavailable = receipt_line(
            &TreeCut::None(NoTree::GitUnavailable {
                err: "No such file or directory (os error 2)".to_string(),
            }),
            shared,
        );
        assert!(
            !unavailable.contains("not a git repo"),
            "a missing git binary must NOT be reported as `not a git repo`: {unavailable}"
        );
        assert!(
            !unavailable.contains("not inside a git repository"),
            "nor as `not inside a git repository`: {unavailable}"
        );

        let not_a_repo = receipt_line(
            &TreeCut::None(NoTree::NotARepo {
                dir: shared.to_path_buf(),
            }),
            shared,
        );
        assert_ne!(
            unavailable, not_a_repo,
            "the two causes are different defects and must render differently"
        );
    }

    /// The predicate itself separates "git RAN and said no" from "git could not
    /// be ASKED" — the one-line change (`unwrap_or(false)`) that made the
    /// misdiagnosis possible.
    ///
    /// Driven by naming a program that cannot exist, so the test needs no
    /// broken git and does not touch `PATH` for any sibling test.
    #[test]
    fn the_probe_separates_git_saying_no_from_git_not_running() {
        let not_a_repo = TempDir::new().expect("tempdir");

        // git runs and says no.
        match is_git_repo(not_a_repo.path(), "git") {
            RepoProbe::NotARepo => {}
            other => panic!("a plain directory must probe as NotARepo, got {other:?}"),
        }

        // git cannot be run at all.
        match is_git_repo(not_a_repo.path(), "/nonexistent/oc-1333/no-such-git-binary") {
            RepoProbe::Unavailable(err) => {
                assert!(
                    !err.is_empty(),
                    "the io error must be carried so the receipt can name it"
                );
            }
            other => panic!("a missing git binary must probe as Unavailable, got {other:?}"),
        }

        // And a real repo is InsideWorkTree, so the probe is not merely
        // distinguishing two flavours of "no".
        let real = repo();
        match is_git_repo(real.path(), "git") {
            RepoProbe::InsideWorkTree => {}
            other => panic!("a real repository must probe as InsideWorkTree, got {other:?}"),
        }
    }

    /// `create` drives the same predicate, so the missing-git arm is reachable
    /// end-to-end rather than only as a constructed value: pointing the git
    /// program at a nonexistent binary must yield `GitUnavailable`, and NEVER
    /// `NotARepo` — even though the directory is a real repository.
    #[test]
    fn a_missing_git_binary_yields_git_unavailable_not_not_a_repo() {
        in_isolated_home(|| {
            let parent = repo();

            let cut = create_with_git(parent.path(), "1333aaaa", "/nonexistent/oc-1333/git");

            match &cut {
                TreeCut::None(NoTree::GitUnavailable { .. }) => {}
                other => panic!(
                    "a missing git binary must be GitUnavailable — NOT a non-repo \
                     misdiagnosis, got {other:?}"
                ),
            }

            // And the receipt it renders says so, without claiming the
            // directory is not a repository.
            let line = receipt_line(&cut, parent.path());
            assert_common_guarantees(&line, parent.path());
            assert!(line.contains("git could not be run"), "{line}");
            assert!(!line.contains("not inside a git repository"), "{line}");
        });
    }

    /// A directory outside any repository yields the NotARepo cause, driven
    /// through `create`, and the receipt names the directory and the remedy to
    /// move the session into an EXISTING repo.
    #[test]
    fn a_non_repo_spawn_yields_not_a_repo_with_the_move_the_session_remedy() {
        in_isolated_home(|| {
            let dir = TempDir::new().expect("tempdir");

            let cut = create(dir.path(), "1333bbbb");

            match &cut {
                TreeCut::None(NoTree::NotARepo { dir: named }) => {
                    assert_eq!(named, dir.path(), "the cause names the directory probed");
                }
                other => panic!("expected NotARepo for a plain directory, got {other:?}"),
            }

            let line = receipt_line(&cut, dir.path());
            assert_common_guarantees(&line, dir.path());
            assert!(
                line.contains("not inside a git repository"),
                "the cause must be stated: {line}"
            );
            assert!(line.contains("/cd <path>"), "and the remedy named: {line}");
        });
    }
}
