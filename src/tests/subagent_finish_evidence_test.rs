//! What the harness OBSERVED about a child's round, on disk (#1205), and a
//! resumed child reclaiming its tree (#1206).
//!
//! # Why these drive the real loop
//!
//! The evidence is only worth anything if it is stamped by the ONE run loop
//! ([`run_child_run`]) on the path that actually runs — so these cases drive it
//! against a fake [`ChildRunner`], exactly as `subagent_child_run_loop_test`
//! does, and read the evidence back off the status record rather than off a
//! return value. A test that called the git collector directly would prove the
//! git calls work and nothing about whether a child's exit reaches them.
//!
//! The git facts need a real repository: a fake directory would prove the code
//! compiles, not that `rev-parse` was asked in the right place. Same reasoning
//! as `subagent_worktree_test`, whose `repo()` helper this mirrors.
//!
//! # Why the loop is awaited instead of spawned
//!
//! `tokio::spawn` does not inherit task-locals, so a spawned run would resolve
//! the LIVE profile home and write its status and worktree files into the
//! operator's real `~/.opencrabs/`. Awaiting [`run_child_run`] keeps every write
//! inside `with_home_override_async`.

use crate::brain::agent::service::shutdown;
use crate::brain::agent::service::work_status::test_override;
use crate::brain::agent::service::work_status::{WorkState, WorkStatus};
use crate::brain::agent::{ProgressCallback, ProgressEvent};
use crate::brain::tools::subagent::child_run::{ChildRunSpec, ChildStatus, run_child_run};
use crate::brain::tools::subagent::worktree;
use crate::brain::tools::subagent::{
    ChildRunner, ChildTurn, ChildTurnOutcome, SubAgent, SubAgentManager,
};
use crate::config::profile::with_home_override_async;
use serde_json::json;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

/// A throwaway home for one case. Removed first: libtest reuses threads, so a
/// record left by an earlier case would let an assertion pass on stale bytes.
fn temp_home(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "opencrabs-1205-evidence-{}-{}",
        tag,
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

/// Point the status records at the throwaway home, and put them back on the
/// production path on `Drop` — `test_override` is a THREAD-LOCAL and libtest
/// reuses threads, so a leaked override hands the next case on that thread a
/// directory this one deleted.
fn isolate(home: &Path) -> Isolated {
    test_override::set(home.join("detached"));
    Isolated
}

struct Isolated;

impl Drop for Isolated {
    fn drop(&mut self) {
        test_override::clear();
    }
}

/// A real repository with one commit: every git fact under test is read by
/// shelling out, so a fake directory would prove nothing.
fn repo(tag: &str) -> PathBuf {
    let dir =
        std::env::temp_dir().join(format!("opencrabs-1205-repo-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("repo dir");
    let run = |args: &[&str]| {
        let out = Command::new("git")
            .args(args)
            .current_dir(&dir)
            .output()
            .expect("git runs");
        assert!(
            out.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    };
    run(&["init", "-q"]);
    run(&["config", "user.email", "test@example.invalid"]);
    run(&["config", "user.name", "Test"]);
    std::fs::write(dir.join("shared.txt"), "original\n").expect("seed file");
    run(&["add", "-A"]);
    run(&["commit", "-qm", "initial"]);
    dir
}

fn head_of(dir: &Path) -> String {
    let out = Command::new("git")
        .args(["rev-parse", "HEAD"])
        .current_dir(dir)
        .output()
        .expect("git runs");
    assert!(out.status.success(), "rev-parse HEAD failed");
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

/// One tool call the fake child "made", as the events the loop observes.
///
/// Since #1207 the record is GIT-derived, so these events do NOT feed it. They
/// still matter twice over: `ToolStarted` is what #1145's liveness stamp reads,
/// and a `bash` call is exactly the case this correction is about — a command
/// that writes a file no write tool ever saw, which only git can catch.
enum Call {
    Ran(&'static str),
}

/// The child's engine, as far as the loop can tell: it emits the events it was
/// given through the progress callback, writes the files it was told to, then
/// returns one round of content.
struct FakeRunner {
    calls: Vec<Call>,
    /// Files the child REALLY writes. Since #1207 this is the only thing that
    /// can reach `git_changed_paths`: a path the child merely claimed is invisible
    /// to git, which is the whole point of deriving the list from git.
    writes: Vec<PathBuf>,
}

impl FakeRunner {
    fn new(calls: Vec<Call>) -> Self {
        Self {
            calls,
            writes: Vec::new(),
        }
    }

    fn writing(mut self, path: PathBuf) -> Self {
        self.writes.push(path);
        self
    }

    /// Write `n` real files under `dir`, for the cap case.
    fn bulk_writes(mut self, dir: PathBuf, n: usize) -> Self {
        for i in 0..n {
            self.writes.push(dir.join(format!("bulk/f{i}.rs")));
        }
        self
    }
}

#[async_trait::async_trait]
impl ChildRunner for FakeRunner {
    async fn run_turn_with_progress(
        &self,
        turn: ChildTurn,
        progress: ProgressCallback,
    ) -> crate::brain::agent::error::Result<ChildTurnOutcome> {
        let emit = |name: &str, input: serde_json::Value| {
            progress(
                turn.session_id,
                ProgressEvent::ToolStarted {
                    tool_name: name.to_string(),
                    tool_input: input.clone(),
                },
            );
            progress(
                turn.session_id,
                ProgressEvent::ToolCompleted {
                    tool_name: name.to_string(),
                    tool_input: input,
                    success: true,
                    summary: String::new(),
                    detached: None,
                },
            );
        };
        for Call::Ran(command) in &self.calls {
            emit("bash", json!({ "command": command }));
        }
        for path in &self.writes {
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent).expect("the child's parent dir");
            }
            std::fs::write(path, "written by the child\n").expect("the child writes");
        }
        Ok(ChildTurnOutcome {
            content: "done".to_string(),
            stop_reason_is_tool_use: false,
            failure: None,
        })
    }
}

/// One case's roster entry, identities and steering channel.
struct Rig {
    manager: Arc<SubAgentManager>,
    child_session: Uuid,
    parent_session: Uuid,
    agent_id: String,
    input_rx: Arc<tokio::sync::Mutex<mpsc::UnboundedReceiver<String>>>,
}

impl Rig {
    /// `watch` registers a waiter, which is what keeps the completion off the
    /// live delivery surface: a push travels `deliver_to_session` into the
    /// notify queue (a real DB). The push rule is pinned by
    /// `subagent_push_result_test`; it is not what these cases are about.
    fn new(agent_id: &str, watch: bool) -> Self {
        let child_session = Uuid::new_v4();
        let parent_session = Uuid::new_v4();
        let manager = Arc::new(SubAgentManager::new());
        manager.insert(SubAgent::new(
            agent_id.to_string(),
            "worker".to_string(),
            child_session,
            parent_session,
        ));
        if watch {
            assert!(manager.enter_wait(agent_id), "the entry was just inserted");
        }
        let (_input_tx, input_rx) = mpsc::unbounded_channel();
        Self {
            manager,
            child_session,
            parent_session,
            agent_id: agent_id.to_string(),
            input_rx: Arc::new(tokio::sync::Mutex::new(input_rx)),
        }
    }

    /// A spawn-path spec: `ChildStatus::Created` rebuilds the record the spawn
    /// adapter would have written.
    fn created(&self, runner: FakeRunner, evidence_cwd: Option<PathBuf>) -> ChildRunSpec {
        ChildRunSpec {
            child_service: Arc::new(runner),
            child_session_id: self.child_session,
            agent_id: self.agent_id.clone(),
            label: "worker".to_string(),
            parent: Some((self.parent_session, "worker".to_string())),
            prompt: "the task".to_string(),
            model_override: None,
            cancel_token: CancellationToken::new(),
            input_rx: self.input_rx.clone(),
            status: ChildStatus::Created {
                agent_id: self.agent_id.clone(),
                label: "worker".to_string(),
                child_session_id: self.child_session,
                parent_session_id: self.parent_session,
                prompt: "the task".to_string(),
                grant: None,
            },
            worktree: None,
            evidence_cwd,
            plan_session: None,
        }
    }

    /// A resume-path spec over a record this case has already written.
    fn resumed(
        &self,
        runner: FakeRunner,
        worktree: Option<worktree::SubagentWorktree>,
        evidence_cwd: Option<PathBuf>,
        cancel_token: CancellationToken,
    ) -> ChildRunSpec {
        let record = WorkStatus::read(&self.agent_id);
        assert!(record.is_some(), "the case seeds a record first");
        ChildRunSpec {
            child_service: Arc::new(runner),
            child_session_id: self.child_session,
            agent_id: self.agent_id.clone(),
            label: "worker".to_string(),
            parent: Some((self.parent_session, "worker".to_string())),
            prompt: "the follow-up".to_string(),
            model_override: None,
            cancel_token,
            input_rx: self.input_rx.clone(),
            status: ChildStatus::Resumed {
                record: record.map(Box::new),
            },
            worktree,
            evidence_cwd,
            plan_session: None,
        }
    }

    /// Write the record a resumed child starts from.
    fn seed(&self) -> WorkStatus {
        let session_sid = self.child_session.to_string();
        let parent_sid = self.parent_session.to_string();
        WorkStatus::new_agent(
            &self.agent_id,
            "worker",
            &session_sid,
            "the original task",
            Some(&parent_sid),
            None,
        )
        .expect("write the status record")
    }
}

fn evidence_of(agent_id: &str) -> crate::brain::agent::service::work_status::ChildEvidence {
    WorkStatus::read(agent_id)
        .expect("the record is still on disk")
        .finish
        .expect("a terminal record carries a finish stamp")
        .evidence
        .expect("the round stamped its evidence")
}

/// #1205 case 1: a spawn-path child that changes a file has that file on its
/// record, together with the git facts from its own directory.
///
/// #1207 is why the only tool call here is a SHELL command. The old tool-call
/// sink recorded nothing for `cat > out.rs`, because `bash` is not a write
/// tool — the file was written and the record said the child touched nothing.
/// Git judges the result, so the file is on the record whichever tool made it.
#[tokio::test]
async fn a_spawn_path_child_records_what_it_did_and_where_it_did_it() {
    let home = temp_home("spawn");
    with_home_override_async(home.clone(), async {
        let _iso = isolate(&home);
        let repo = repo("spawn");
        let agent_id = format!("spawned-{}", Uuid::new_v4());
        let rig = Rig::new(&agent_id, true);
        let target = repo.join("out.rs");

        run_child_run(
            rig.manager.clone(),
            rig.created(
                FakeRunner::new(vec![Call::Ran("cat > out.rs <<'EOF' ... EOF")])
                    .writing(target.clone()),
                Some(repo.clone()),
            ),
        )
        .await;

        let evidence = evidence_of(&agent_id);
        assert_eq!(
            evidence.git_changed_paths,
            vec!["out.rs".to_string()],
            "a file written by a SHELL command is on the record: git judges the \
             result, not the tool call that produced it"
        );
        assert_eq!(
            evidence.head_sha.as_deref(),
            Some(head_of(&repo).as_str()),
            "HEAD read in the child's OWN directory"
        );
        assert_eq!(
            evidence.tree_clean,
            Some(false),
            "the child really wrote a file, so the tree is not clean"
        );
    })
    .await;
}

/// #1205 case 2: a resume-path child whose handle was rebuilt from its record
/// gets a `commits[]` list — the leg #1205 alone could not have, because it
/// needs the base commit #1206 persists.
#[tokio::test]
async fn a_resumed_child_records_the_commits_its_base_defines() {
    let home = temp_home("resume-commits");
    with_home_override_async(home.clone(), async {
        let _iso = isolate(&home);
        let parent = repo("resume-commits");
        let agent_id = format!("resumed-{}", Uuid::new_v4());
        let rig = Rig::new(&agent_id, true);

        let tree = worktree::create(&parent, &agent_id)
            .into_tree()
            .expect("a tree in a real repo");
        let base = head_of(&tree.path);

        // The child commits its work, which is what makes `commits[]` non-empty
        // and what makes the tree worth keeping.
        std::fs::write(tree.path.join("child.rs"), "fn main() {}\n").expect("child writes");
        let run = |args: &[&str]| {
            assert!(
                Command::new("git")
                    .args(args)
                    .current_dir(&tree.path)
                    .output()
                    .expect("git runs")
                    .status
                    .success(),
                "git {args:?} failed in the child's tree"
            );
        };
        run(&["add", "-A"]);
        run(&["commit", "-qm", "the child's work"]);
        let committed = head_of(&tree.path);
        assert_ne!(committed, base, "the child moved HEAD");

        // The record the spawning process left, base included (#1206).
        let mut record = rig.seed();
        record
            .record_worktree(&tree.branch, &tree.path, Some(base.as_str()))
            .expect("record the tree");

        let handle = worktree::from_record(&agent_id, &tree.path, Some(base.as_str()))
            .expect("a handle rebuilt from the record");

        run_child_run(
            rig.manager.clone(),
            rig.resumed(
                FakeRunner::new(vec![]),
                Some(handle),
                Some(tree.path.clone()),
                CancellationToken::new(),
            ),
        )
        .await;

        let evidence = evidence_of(&agent_id);
        assert_eq!(
            evidence.commits,
            vec![crate::brain::agent::service::work_status::CommitRef {
                sha: committed.clone(),
                subject: "the child's work".to_string(),
            }],
            "git log <base>..HEAD is exactly the child's own work, subject included"
        );
        assert_eq!(evidence.head_sha.as_deref(), Some(committed.as_str()));
        assert_eq!(
            evidence.git_changed_paths,
            vec!["child.rs".to_string()],
            "the committed half of the file list comes from the same range"
        );
        assert_eq!(
            evidence.tree_clean,
            Some(true),
            "every change was committed, so nothing is left dirty"
        );

        // #1206: the tree held a commit, so the settle KEEPS it — and says so.
        assert!(tree.path.is_dir(), "a tree with work is never discarded");
    })
    .await;
}

/// #1205 case 3: a resume whose recorded tree is gone passes no directory, and
/// the record carries NO evidence at all.
///
/// This is the case that pins step 4's refusal to fall back to
/// `std::env::current_dir()`: the daemon's cwd on this box is a peer lane's
/// checkout, so a fallback would stamp another lane's `head_sha` on this child's
/// record — a fabricated observation, worse than an absent one.
///
/// #1207 sharpened the assertion rather than weakening it. With the tool sink
/// gone there is no second source, so "nowhere to look" now means the record
/// holds no evidence OBJECT: the run loop stamps nothing rather than an empty
/// `{}`. A fallback would be immediately visible as a `Some` carrying a
/// `head_sha` from this process's own checkout, so the absence is the proof.
#[tokio::test]
async fn a_resume_with_no_directory_stamps_no_evidence_at_all() {
    let home = temp_home("no-cwd");
    with_home_override_async(home.clone(), async {
        let _iso = isolate(&home);
        let agent_id = format!("resumed-{}", Uuid::new_v4());
        let rig = Rig::new(&agent_id, true);
        rig.seed();

        run_child_run(
            rig.manager.clone(),
            rig.resumed(
                FakeRunner::new(vec![Call::Ran("cat > src/half.rs <<'EOF' ... EOF")]),
                None,
                None,
                CancellationToken::new(),
            ),
        )
        .await;

        let after = WorkStatus::read(&agent_id).expect("the record is still on disk");
        assert_eq!(
            after.state,
            WorkState::Completed,
            "the round itself finished normally — only the observation is absent"
        );
        let finish = after
            .finish
            .expect("a terminal record carries a finish stamp");
        assert!(
            finish.evidence.is_none(),
            "nothing was observed and nowhere to look, so the record claims \
             nothing — NOT the daemon's own HEAD"
        );
    })
    .await;
}

/// #1206 case 4: `from_record` + `cleanup()` on a CLEAN resumed tree removes it.
///
/// The regression this pins: the resume adapter passed `worktree: None`, so the
/// settle was a no-op on every resumed exit and the tree stayed on disk forever
/// with nothing telling the parent.
#[tokio::test]
async fn a_clean_resumed_tree_is_reclaimed() {
    let home = temp_home("reclaim");
    with_home_override_async(home.clone(), async {
        let _iso = isolate(&home);
        let parent = repo("reclaim");
        let agent_id = format!("resumed-{}", Uuid::new_v4());
        let tree = worktree::create(&parent, &agent_id)
            .into_tree()
            .expect("a tree in a real repo");
        let base = head_of(&tree.path);

        let handle = worktree::from_record(&agent_id, &tree.path, Some(base.as_str()))
            .expect("a handle rebuilt from the record");
        assert_eq!(handle.branch, format!("subagent/{agent_id}"));
        assert_eq!(handle.path, tree.path);

        assert!(
            handle.cleanup(),
            "a tree that gained nothing is returned, exactly as on the spawn path"
        );
        assert!(!tree.path.exists(), "and it is really gone from disk");
        assert_eq!(
            handle.parent_notice(true),
            None,
            "a returned tree needs no mention"
        );
    })
    .await;
}

/// #1206 case 5: `from_record` with NO recorded base KEEPS the tree and says so.
///
/// A legacy record has no `worktree_base`, so `has_work()` answers `true`
/// through its `_ => true` arm. That is over-cautious on purpose: we genuinely
/// do not know, and removing a tree that holds work is the one outcome worse
/// than keeping an empty one. The NOTICE is what keeps the caution honest —
/// without it the parent would be told nothing at all.
#[tokio::test]
async fn a_legacy_tree_with_no_recorded_base_is_kept_and_reported() {
    let home = temp_home("legacy-base");
    with_home_override_async(home.clone(), async {
        let _iso = isolate(&home);
        let parent = repo("legacy-base");
        let agent_id = format!("resumed-{}", Uuid::new_v4());
        let tree = worktree::create(&parent, &agent_id)
            .into_tree()
            .expect("a tree in a real repo");

        // No base recorded — the pre-#1206 shape.
        let handle = worktree::from_record(&agent_id, &tree.path, None)
            .expect("the path and repo are still derivable");
        assert!(!handle.cleanup(), "an unknown base keeps the tree");
        assert!(tree.path.is_dir(), "and the work is still there");

        let notice = handle
            .parent_notice(false)
            .expect("a kept tree must be named to the parent");
        assert!(notice.contains(&format!("subagent/{agent_id}")));
        assert!(notice.contains("left changes there"));

        // Clean up after ourselves, since the settle deliberately did not.
        let _ = Command::new("git")
            .args(["worktree", "remove", "--force"])
            .arg(&tree.path)
            .current_dir(&parent)
            .output();
    })
    .await;
}

/// #1205 case 6: a STOPPED child carries evidence too.
///
/// A stop is a deliberate abandonment, not a failure — but the parent reading
/// the record afterwards still benefits from knowing what the child had done
/// before it was stopped.
#[tokio::test]
// The shutdown guard is a std `Mutex` held across the run on purpose: the flag
// it protects is process-global, so releasing it would let another case flip it
// mid-assertion. Same shape as `subagent_child_run_loop_test`.
#[allow(clippy::await_holding_lock)]
async fn a_stopped_child_stamps_evidence_and_pushes_nothing() {
    let _flag = shutdown::test_guard();
    shutdown::reset_for_test();

    let home = temp_home("stopped");
    with_home_override_async(home.clone(), async {
        let _iso = isolate(&home);
        let agent_id = format!("resumed-{}", Uuid::new_v4());
        let rig = Rig::new(&agent_id, true);
        rig.seed();
        // A real directory, because since #1207 the file list is git's report
        // and a directory git cannot be asked about yields nothing to assert.
        let dir = repo("stopped-child");

        let cancel = CancellationToken::new();
        cancel.cancel();

        run_child_run(
            rig.manager.clone(),
            rig.resumed(
                FakeRunner::new(vec![Call::Ran("cat > half.rs <<'EOF' ... EOF")])
                    .writing(dir.join("half.rs")),
                None,
                Some(dir.clone()),
                cancel,
            ),
        )
        .await;

        let after = WorkStatus::read(&agent_id).expect("the record is still on disk");
        assert_eq!(
            after.state,
            WorkState::Cancelled,
            "a stop stays a stop — the evidence does not reclassify it"
        );
        let evidence = evidence_of(&agent_id);
        assert_eq!(
            evidence.git_changed_paths,
            vec!["half.rs".to_string()],
            "git saw the file the child left behind, even though the round was abandoned"
        );
        assert_eq!(
            after.finish.as_ref().and_then(|f| f.output_full.as_deref()),
            None,
            "a stopped round's fragment is still not a result"
        );
    })
    .await;
}

/// #1205 case 7: a CUT-OFF child carries evidence and reads `Interrupted`.
///
/// Arguably the case where evidence matters most: the process died under the
/// child, so the record is the only account of what it had managed.
#[tokio::test]
// Same guard shape as the stop case above: the shutdown flag is one
// process-global `AtomicBool`, so the lock must outlive the run.
#[allow(clippy::await_holding_lock)]
async fn a_cut_off_child_stamps_evidence_and_records_interrupted() {
    let _flag = shutdown::test_guard();
    shutdown::reset_for_test();

    let home = temp_home("cutoff");
    with_home_override_async(home.clone(), async {
        let _iso = isolate(&home);
        let agent_id = format!("resumed-{}", Uuid::new_v4());
        let rig = Rig::new(&agent_id, true);
        rig.seed();
        let dir = repo("cutoff-child");

        // The drain's order: raise the flag BEFORE cancelling, or a cut is
        // indistinguishable from a deliberate stop (#481).
        shutdown::mark_shutting_down();
        let cancel = CancellationToken::new();
        cancel.cancel();

        run_child_run(
            rig.manager.clone(),
            rig.resumed(
                FakeRunner::new(vec![Call::Ran("cargo build")]).writing(dir.join("half.rs")),
                None,
                Some(dir.clone()),
                cancel,
            ),
        )
        .await;

        let after = WorkStatus::read(&agent_id).expect("the record is still on disk");
        assert_eq!(
            after.state,
            WorkState::Interrupted,
            "the state boot recovery revives, not a failure"
        );
        assert!(
            after
                .finish
                .as_ref()
                .is_some_and(|f| !f.completed_at.is_empty()),
            "a cut-off child still carries a finish stamp, which is what boot recovery reads"
        );
        assert_eq!(
            evidence_of(&agent_id).git_changed_paths,
            vec!["half.rs".to_string()],
            "the file the child left is on the record even though the process died"
        );

        shutdown::reset_for_test();
    })
    .await;
}

/// #1205 case 8: the caps hold, and hitting one is RECORDED.
///
/// A chatty child must not be able to grow its own record without bound, and a
/// reader must never mistake a capped list for the whole round — which is what
/// `truncated` is for.
///
/// Since #1207 the input is 250 files that really exist, not 250 tool events:
/// git reports what is there, so this is the cap on the list a parent would
/// actually have been handed.
#[tokio::test]
async fn a_chatty_child_is_capped_and_marked_truncated() {
    let home = temp_home("caps");
    with_home_override_async(home.clone(), async {
        let _iso = isolate(&home);
        let agent_id = format!("spawned-{}", Uuid::new_v4());
        let rig = Rig::new(&agent_id, true);

        let dir = repo("caps");

        run_child_run(
            rig.manager.clone(),
            rig.created(
                FakeRunner::new(vec![]).bulk_writes(dir.clone(), 250),
                Some(dir),
            ),
        )
        .await;

        let evidence = evidence_of(&agent_id);
        assert_eq!(
            evidence.git_changed_paths.len(),
            200,
            "the list is capped, not the round"
        );
        assert!(
            evidence.truncated,
            "a full-length list must say it is a PREFIX"
        );
    })
    .await;
}

/// #1205 case 9: a record written BEFORE the field existed parses, and reads
/// absent.
///
/// `evidence` and `worktree_base` both arrived with #1205/#1206. Every status
/// file already on disk lacks them, and a record that failed to parse would
/// make its child invisible to every disk-based surface — the failure mode
/// `#[serde(default)]` exists to prevent.
#[test]
fn a_legacy_record_without_the_new_keys_parses_and_reads_absent() {
    let home = temp_home("legacy-parse");
    let _iso = isolate(&home);

    let mut record = WorkStatus::new_agent(
        &format!("legacy-{}", Uuid::new_v4()),
        "worker",
        &Uuid::new_v4().to_string(),
        "the task",
        None,
        None,
    )
    .expect("write the record");
    record
        .mark_completed("the report".to_string())
        .expect("stamp");

    // The bytes an older binary would have written: the two new keys dropped.
    let raw = serde_json::to_string(&record).expect("serialize");
    let mut value: serde_json::Value = serde_json::from_str(&raw).expect("parse back");
    assert!(
        value.get("worktree_base").is_none(),
        "an unset field is not serialized at all, so old readers see no change"
    );
    if let Some(finish) = value.get_mut("finish").and_then(|f| f.as_object_mut()) {
        finish.remove("evidence");
    }

    let parsed: WorkStatus = serde_json::from_value(value).expect("a legacy record must parse");
    assert!(
        parsed.worktree_base.is_none(),
        "absent means unknown, never a guessed base"
    );
    assert!(
        parsed.finish.and_then(|f| f.evidence).is_none(),
        "absent means the harness claimed nothing"
    );
}
