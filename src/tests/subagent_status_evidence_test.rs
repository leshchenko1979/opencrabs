//! `status` renders the record's observed evidence (#1211).
//!
//! # Why these drive the real run loop
//!
//! The claim under test is "the four observations #1205/#1207 put on the
//! record reach a parent through the `status` TOOL, not only through the
//! terminal wake". A test that stamped a `ChildEvidence` by hand would prove
//! the renderer works and nothing about whether a real child's exit reaches it
//! — the same reasoning `subagent_finish_evidence_test` records for the record
//! side. So the finished-child cases drive [`run_child_run`] against a fake
//! [`ChildRunner`] in a real git repository and then read the record back
//! through `StatusTool`.
//!
//! # The two byte-identical requirements
//!
//! #1205 required that absent evidence add no text at all, and #1211 extends
//! that to a running child (evidence is written only at terminal exit). Both
//! are pinned here as ABSENCE plus an exact comparison, not just "does not
//! contain the word evidence": the running case reads the same child twice,
//! before and after an evidence stamp lands on a non-terminal record, and
//! compares everything from `spawned:` to the end of the report byte for byte.

use crate::brain::agent::service::work_status::test_override;
use crate::brain::agent::service::work_status::{ChildEvidence, WorkState, WorkStatus};
use crate::brain::agent::{ProgressCallback, ProgressEvent};
use crate::brain::tools::subagent::child_run::{ChildRunSpec, ChildStatus, run_child_run};
use crate::brain::tools::subagent::spawn::evidence_detail;
use crate::brain::tools::subagent::worktree;
use crate::brain::tools::subagent::{
    ChildRunner, ChildTurn, ChildTurnOutcome, StatusTool, SubAgent, SubAgentManager,
};
use crate::brain::tools::r#trait::{Tool, ToolExecutionContext};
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
        "opencrabs-1211-status-{}-{}",
        tag,
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

/// Point the status records at the throwaway home, and put them back on the
/// production path on `Drop` — `test_override` is a THREAD-LOCAL and libtest
/// reuses threads.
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
        std::env::temp_dir().join(format!("opencrabs-1211-repo-{tag}-{}", std::process::id()));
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

/// The child's engine, as far as the loop can tell: it emits one event per
/// call, writes the files it was told to, then returns one round of content.
struct FakeRunner {
    writes: Vec<PathBuf>,
}

impl FakeRunner {
    fn new() -> Self {
        Self { writes: Vec::new() }
    }

    fn writing(mut self, path: PathBuf) -> Self {
        self.writes.push(path);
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
        let input = json!({ "command": "cat > out.rs <<'EOF' ... EOF" });
        progress(
            turn.session_id,
            ProgressEvent::ToolStarted {
                tool_name: "bash".to_string(),
                tool_input: input.clone(),
            },
        );
        progress(
            turn.session_id,
            ProgressEvent::ToolCompleted {
                tool_name: "bash".to_string(),
                tool_input: input,
                success: true,
                summary: String::new(),
                detached: None,
            },
        );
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
    /// notify queue (a real DB), and this file is about the READ.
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
    /// adapter would have written. `evidence_cwd` is where the harness looks;
    /// `None` is "nowhere to look", which stamps no evidence at all.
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

    /// A resume-path spec over a record this case has already written. Only
    /// this path carries a `worktree_base`, and the base is what makes
    /// `commits` (and the committed half of `git_changed_paths`) non-empty.
    fn resumed(
        &self,
        runner: FakeRunner,
        worktree: Option<worktree::SubagentWorktree>,
        evidence_cwd: Option<PathBuf>,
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
            cancel_token: CancellationToken::new(),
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

    /// Read the child's record through the TOOL, as a parent would.
    async fn status_output(&self) -> String {
        let tool = StatusTool::new(self.manager.clone());
        let ctx = ToolExecutionContext::new(self.parent_session);
        let result = tool
            .execute(json!({ "agent_id": self.agent_id }), &ctx)
            .await
            .expect("status reads a record");
        assert!(
            result.success,
            "reading a record is a successful read: {:?}",
            result.error
        );
        result.output
    }
}

/// Everything `status` appends after the ledger render — i.e. from `spawned:`
/// on. The evidence block is inserted in exactly this region, so comparing the
/// region is what "byte-identical output" means for this change, and it keeps
/// the elapsed-time header (which ticks) out of the comparison.
fn tail_from_spawned(out: &str) -> &str {
    let at = out
        .find("spawned: ")
        .expect("status always reports spawned_at");
    &out[at..]
}

/// #1211 acceptance 1: a finished child that committed AND left a dirty tree
/// renders all four observations through `status`.
///
/// This is the case the issue was filed from — a live `status` on a completed
/// child that carried `head … · tree dirty · 1 path(s) changed` on its record
/// and printed none of it. The record side is pinned by
/// `subagent_finish_evidence_test`; this pins the READ.
#[tokio::test]
async fn status_renders_the_observations_of_a_committed_and_dirty_child() {
    let home = temp_home("committed");
    with_home_override_async(home.clone(), async {
        let _iso = isolate(&home);
        let parent = repo("committed");
        let agent_id = format!("resumed-{}", Uuid::new_v4());
        let rig = Rig::new(&agent_id, true);

        let tree = worktree::create(&parent, &agent_id)
            .into_tree()
            .expect("a tree in a real repo");
        let base = head_of(&tree.path);

        // The child commits, which is what makes `commits[]` non-empty.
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

        let mut record = rig.seed();
        record
            .record_worktree(&tree.branch, &tree.path, Some(base.as_str()))
            .expect("record the tree");
        let handle = worktree::from_record(&agent_id, &tree.path, Some(base.as_str()))
            .expect("a handle rebuilt from the record");

        // ...and leaves one file UNCOMMITTED, so the tree is dirty on top of
        // the commit. Both facts must reach the parent.
        run_child_run(
            rig.manager.clone(),
            rig.resumed(
                FakeRunner::new().writing(tree.path.join("dirty.txt")),
                Some(handle),
                Some(tree.path.clone()),
            ),
        )
        .await;

        let out = rig.status_output().await;

        assert!(
            out.contains(&format!("head {}", &committed[..8])),
            "status must name the head commit (8 chars, as the wake does):\n{out}"
        );
        assert!(
            out.contains("tree dirty"),
            "the tree really had an uncommitted file, and the report must say \
             so rather than leaving the parent to re-check:\n{out}"
        );
        assert!(
            out.contains("1 commit(s)"),
            "the summary count is the wake's own line, reused:\n{out}"
        );
        assert!(
            out.contains(&format!("commit {committed} the child's work")),
            "status carries each commit's FULL sha and its subject — the wake's \
             count alone would send a parent back to the tree:\n{out}"
        );
        assert!(
            out.contains("changed: child.rs, dirty.txt"),
            "the changed paths are named, committed and uncommitted alike:\n{out}"
        );
        assert!(
            !out.contains("lists truncated"),
            "nothing was capped here, and a spurious marker would make the list \
             read as a prefix:\n{out}"
        );
    })
    .await;
}

/// #1211 acceptance 4: the dirty-tree, no-commit case — the leg
/// `git_changed_paths` exists for, since a `bash` write leaves no commit
/// behind. Nothing to list under `commits`, but the path and the tree state
/// must still be there.
#[tokio::test]
async fn status_renders_a_dirty_tree_that_never_committed() {
    let home = temp_home("dirty");
    with_home_override_async(home.clone(), async {
        let _iso = isolate(&home);
        let dir = repo("dirty");
        let agent_id = format!("spawned-{}", Uuid::new_v4());
        let rig = Rig::new(&agent_id, true);

        run_child_run(
            rig.manager.clone(),
            rig.created(
                FakeRunner::new().writing(dir.join("out.rs")),
                Some(dir.clone()),
            ),
        )
        .await;

        let out = rig.status_output().await;

        assert!(
            out.contains("tree dirty"),
            "an uncommitted write is exactly what the tree flag is for:\n{out}"
        );
        assert!(
            out.contains("changed: out.rs"),
            "the path is the whole point: git judges the RESULT, so a `bash` \
             write is on the record with no commit to point at:\n{out}"
        );
        assert!(
            !out.contains("commit(s)"),
            "the child committed nothing, and inventing a count of zero would \
             read as an observation:\n{out}"
        );
        assert!(
            !out.contains("  commit "),
            "there is no commit to name:\n{out}"
        );
    })
    .await;
}

/// #1211 acceptance 2: a record with no evidence renders exactly what it did
/// before this change — no wording, no placeholder, nothing.
///
/// The child here finishes normally with `evidence_cwd: None` (nowhere to
/// look), which is the shape `subagent_finish_evidence_test` pins on the record
/// side: no evidence OBJECT, not an empty one.
#[tokio::test]
async fn status_appends_nothing_when_the_record_carries_no_evidence() {
    let home = temp_home("no-evidence");
    with_home_override_async(home.clone(), async {
        let _iso = isolate(&home);
        let agent_id = format!("spawned-{}", Uuid::new_v4());
        let rig = Rig::new(&agent_id, true);

        run_child_run(rig.manager.clone(), rig.created(FakeRunner::new(), None)).await;

        let record = WorkStatus::read(&agent_id).expect("the record is still on disk");
        assert_eq!(record.state, WorkState::Completed);
        assert!(
            record
                .finish
                .as_ref()
                .and_then(|f| f.evidence.as_ref())
                .is_none(),
            "the premise: this record carries no evidence at all"
        );

        let out = rig.status_output().await;

        // The renderer's own contract, stated directly: absent evidence is the
        // empty string, so `push_str` cannot change a byte of the report.
        assert_eq!(
            evidence_detail(&ChildEvidence::default()),
            "",
            "absent evidence must render as NOTHING — an `evidence: none` line \
             would dress a gap up as a fact"
        );
        for wording in ["evidence", "head ", "tree clean", "tree dirty", "changed:"] {
            assert!(
                !out.contains(wording),
                "no evidence on the record must add no wording (`{wording}`), \
                 got:\n{out}"
            );
        }
        assert!(
            out.contains("Output so far:\ndone"),
            "and the rest of the report is the report it always was — the \
             child's round content, unchanged:\n{out}"
        );
    })
    .await;
}

/// #1211 acceptance 3: a RUNNING child renders exactly what it did before this
/// change, even if an evidence stamp has already landed on its record.
///
/// Evidence is written only at terminal exit, so the mid-run case has nothing
/// to render by design. But `stamp_evidence` writes the field a few
/// instructions BEFORE the terminal transition, so a `status` read can land on
/// a record that carries evidence and still says `Running`. Rendering that
/// would describe a round that has not ended. The report is compared byte for
/// byte from `spawned:` to the end, before and after the stamp.
#[tokio::test]
async fn status_does_not_render_evidence_for_a_running_child() {
    let home = temp_home("running");
    with_home_override_async(home.clone(), async {
        let _iso = isolate(&home);
        let agent_id = format!("running-{}", Uuid::new_v4());
        // No waiter: this child never finishes, so nothing is pushed anywhere.
        let rig = Rig::new(&agent_id, false);
        // The record a live spawn leaves behind: written, still Running.
        let mut record = rig.seed();
        record.mark_running().expect("mark running");

        let before = rig.status_output().await;
        assert!(
            before.contains("Still running"),
            "the premise: this child reads as running:\n{before}"
        );
        let tail_before = tail_from_spawned(&before).to_string();

        // The window under test: evidence on the record, state NOT terminal.
        record
            .stamp_evidence(ChildEvidence {
                head_sha: Some("0123456789abcdef0123456789abcdef01234567".to_string()),
                tree_clean: Some(false),
                ..ChildEvidence::default()
            })
            .expect("stamp evidence");
        let after = WorkStatus::read(&agent_id).expect("the record is still on disk");
        assert_eq!(
            after.state,
            WorkState::Running,
            "the premise: stamping evidence does not settle the record"
        );
        assert!(
            after
                .finish
                .as_ref()
                .and_then(|f| f.evidence.as_ref())
                .is_some(),
            "the premise: the evidence really is on the record now"
        );

        let after = rig.status_output().await;
        assert_eq!(
            tail_from_spawned(&after),
            tail_before,
            "a running child's report must be byte-identical: evidence is an \
             observation of a FINISHED round, and half a round's tree is not \
             the round"
        );
        assert!(
            !after.contains("evidence"),
            "nothing of the stamp may leak into a live child's report:\n{after}"
        );
    })
    .await;
}

// ── #1238: the detail block, and what was NOT observed ───────────────────────

/// The wake's durable record carries the DETAIL, not the terse summary (#1238).
///
/// The bug this pins: `durable_record` rendered `evidence_line` — eight-char
/// shas and counts — while `status` rendered `evidence_detail`, so the copy a
/// parent keeps after a compaction named no commit and no path. The record is
/// not one `status` call away from anything, so a summary there is a dead end.
///
/// Driven through the real run loop in a real repository, like the `status`
/// cases above: a hand-stamped `ChildEvidence` would prove the renderer works
/// and nothing about whether a finished child's record reaches it.
#[tokio::test]
async fn the_durable_record_carries_full_shas_subjects_and_paths() {
    let home = temp_home("durable-detail");
    with_home_override_async(home.clone(), async {
        let _iso = isolate(&home);
        let parent = repo("durable-detail");
        let agent_id = format!("resumed-{}", Uuid::new_v4());
        let rig = Rig::new(&agent_id, true);

        let tree = worktree::create(&parent, &agent_id)
            .into_tree()
            .expect("a tree in a real repo");
        let base = head_of(&tree.path);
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

        let mut record = rig.seed();
        record
            .record_worktree(&tree.branch, &tree.path, Some(base.as_str()))
            .expect("record the tree");
        let handle = worktree::from_record(&agent_id, &tree.path, Some(base.as_str()))
            .expect("a handle rebuilt from the record");

        run_child_run(
            rig.manager.clone(),
            rig.resumed(
                FakeRunner::new().writing(tree.path.join("dirty.txt")),
                Some(handle),
                Some(tree.path.clone()),
            ),
        )
        .await;

        let msg =
            crate::brain::tools::subagent::completion_message("worker", &agent_id, Ok("done"));
        let history = msg.history_text.as_deref().expect("a durable record");

        // The summary line is still there, and unchanged: it is `evidence_line`'s
        // own shape, which the wake and `status` must keep identical.
        assert!(
            history.contains(&format!("evidence: head {} · ", &committed[..8])),
            "the summary rides at the top of the detail:\n{history}"
        );
        // ...and BELOW it, the facts the summary cannot carry.
        assert!(
            history.contains(&format!("  commit {committed} the child's work")),
            "the record must name the commit by its FULL sha with its subject — \
             eight characters and a count send a parent back to the tree:\n{history}"
        );
        assert!(
            history.contains("  changed: child.rs, dirty.txt"),
            "and the paths it touched, committed and uncommitted alike:\n{history}"
        );
        assert!(
            !history.contains("not observed"),
            "both Option fields were observed here, so no not-observed clause:\n{history}"
        );
    })
    .await;
}

/// A finished child with no evidence on its record appends NOTHING to the
/// durable record — the #1205/#1211 byte-identical requirement, on the wake's
/// own surface (#1238).
///
/// `durable_record` now renders `evidence_detail`, so this pins that the change
/// of renderer did not turn "no observation" into text.
#[tokio::test]
async fn the_durable_record_appends_nothing_when_there_is_no_evidence() {
    let home = temp_home("durable-none");
    with_home_override_async(home.clone(), async {
        let _iso = isolate(&home);
        let agent_id = format!("spawned-{}", Uuid::new_v4());
        let rig = Rig::new(&agent_id, true);

        run_child_run(rig.manager.clone(), rig.created(FakeRunner::new(), None)).await;
        let record = WorkStatus::read(&agent_id).expect("the record is still on disk");
        assert!(
            record
                .finish
                .as_ref()
                .and_then(|f| f.evidence.as_ref())
                .is_none(),
            "the premise: this record carries no evidence at all"
        );

        let msg =
            crate::brain::tools::subagent::completion_message("worker", &agent_id, Ok("done"));
        let history = msg.history_text.as_deref().expect("a durable record");
        for wording in ["evidence", "not observed", "changed:", "  commit "] {
            assert!(
                !history.contains(wording),
                "no evidence on the record must add no wording (`{wording}`), \
                 got:\n{history}"
            );
        }
        assert!(
            history.contains("🤖 sub-agent finished: worker"),
            "the rest of the record is the record it always was:\n{history}"
        );
    })
    .await;
}

/// An unobserved field is NAMED in the detail block (#1238), so a parent can
/// tell "the tree was clean" from "git was never asked".
///
/// The bug this pins: `evidence_line` prints a clause only for a `Some`, so
/// `tree_clean: None` and a tree that was never looked at rendered identically
/// and the reader had no way to see what was NOT verified.
#[test]
fn evidence_detail_names_the_fields_that_were_not_observed() {
    let sha = "0123456789abcdef0123456789abcdef01234567";

    // Git could not be asked about the tree: the summary cannot say either way,
    // so the detail must say it could not.
    let unobserved = ChildEvidence {
        head_sha: Some(sha.to_string()),
        tree_clean: None,
        ..ChildEvidence::default()
    };
    let detail = evidence_detail(&unobserved);
    assert!(
        detail.contains("tree: not observed"),
        "an unobserved tree must be named, or clean and unasked read the same:\n{detail}"
    );
    assert!(
        !detail.contains("tree clean"),
        "and it must never be described as clean:\n{detail}"
    );

    // Observed: the summary's own clause, and NO not-observed line.
    let observed = ChildEvidence {
        head_sha: Some(sha.to_string()),
        tree_clean: Some(true),
        ..ChildEvidence::default()
    };
    let detail = evidence_detail(&observed);
    assert!(
        detail.contains("tree clean"),
        "an observed clean tree renders as the summary says:\n{detail}"
    );
    assert!(
        !detail.contains("not observed"),
        "nothing was unobserved here:\n{detail}"
    );

    // The head field, the same way round.
    let no_head = ChildEvidence {
        tree_clean: Some(false),
        ..ChildEvidence::default()
    };
    let detail = evidence_detail(&no_head);
    assert!(
        detail.contains("head: not observed"),
        "a sha git could not read must be named too:\n{detail}"
    );
    assert!(
        detail.contains("tree dirty"),
        "and the field that WAS observed keeps its summary clause:\n{detail}"
    );

    // The summary itself is untouched: the wake's first line and `status`'s
    // first line are the same line, so a not-observed clause must not reach it.
    let line = crate::brain::tools::subagent::spawn::evidence_line(&unobserved);
    assert_eq!(
        line,
        format!("evidence: head {}\n", &sha[..8]),
        "evidence_line's summary shape is unchanged (#1238)"
    );
    assert!(
        !line.contains("not observed"),
        "the terse summary stays terse"
    );
}

/// Absent evidence renders as the empty string, so `push_str` cannot change a
/// byte — the constraint `status_appends_nothing_when_the_record_carries_no_evidence`
/// pins on the `status` side, stated directly for the detail renderer (#1238).
#[test]
fn evidence_detail_of_absent_evidence_is_empty() {
    assert_eq!(
        evidence_detail(&ChildEvidence::default()),
        "",
        "an `evidence: none` line, or a lone `tree: not observed`, would dress a \
         gap up as a fact"
    );
}
