//! The ONE child run loop, driven through the RESUMED path (#1204).
//!
//! #1204 merged the spawn loop and the resume loop into
//! [`child_run`](crate::brain::tools::subagent::child_run). The merge is only
//! worth anything if the resumed path really INHERITS what the spawn path had,
//! so these cases drive the real loop against a fake [`ChildRunner`] and assert
//! what the resume path was missing:
//!
//! * **the delegation release** (#1186) — a resumed child that finishes must
//!   hand its owner's checklist back instead of leaving the parent locked out
//!   of `plan start`/`complete` for the whole stale window;
//! * **the progress stamp** (#1204/#1145) — a resumed child's tool calls must
//!   move its status record, or #1145's silence watchdog reports the child's
//!   AGE as idle time while it is working;
//! * **the shared exit block** (#1164/#924) — a failed round settles `Failed`,
//!   a stopped round `Cancelled`, and neither drifts into the other.
//!
//! # Why the loop is awaited instead of spawned
//!
//! `spawn_child_run` is `tokio::spawn(run_child_run(..))`, and `tokio::spawn`
//! does NOT inherit task-locals — so a test that awaited the spawned task would
//! resolve the LIVE profile home and write its plan and status files into the
//! operator's real `~/.opencrabs/`. Awaiting [`run_child_run`] keeps every write
//! inside `with_home_override_async`, and it is the same code the task runs: the
//! spawn adds a hop, not a behaviour.
//!
//! A fake engine means no provider, no session store and no registry — the same
//! seam `subagent_panic_settle_test` uses for the panic guard, and the same
//! split `subagent_push_result_test` uses for the push rule.

use crate::brain::agent::error::AgentError;
use crate::brain::agent::service::shutdown;
use crate::brain::agent::service::work_status::test_override;
use crate::brain::agent::service::work_status::{WorkState, WorkStatus};
use crate::brain::agent::{ProgressCallback, ProgressEvent};
use crate::brain::tools::subagent::child_run::{ChildRunSpec, ChildStatus, run_child_run};
use crate::brain::tools::subagent::{
    ChildRunner, ChildTurn, ChildTurnOutcome, SubAgent, SubAgentManager, SubAgentState,
};
use crate::config::profile::with_home_override_async;
use crate::tui::plan::{DelegatedExecutor, PlanDocument};
use crate::utils::plan_files::{load_plan, save_plan};
use serde_json::json;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

/// A throwaway home for one case.
///
/// Removed first: the test runner reuses threads, so a plan or status file left
/// by an earlier case would let an assertion pass against stale bytes.
fn temp_home(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "opencrabs-1204-child-run-{}-{}",
        tag,
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

/// Point the status records at the throwaway home.
///
/// Two stores, two mechanisms: plan files follow the profile-home task-local
/// (set by `with_home_override_async`), status records follow `test_override`'s
/// thread-local. A case that set only one would write the other into the live
/// home. Both are safe here because the loop is awaited inline — no `tokio::spawn`
/// and no thread migration, which is exactly why `run_child_run` exists.
///
/// The returned guard is not decoration. `test_override` is a THREAD-LOCAL and
/// libtest reuses threads, so a case that only ever `set` hands the next case on
/// that thread a directory this one deleted — and a case asserting on the
/// PRODUCTION layout would then read a temp dir instead. `Drop` rather than a
/// trailing call, so a panicking assertion cannot leak the override either.
fn isolate(home: &Path) -> Isolated {
    test_override::set(home.join("detached"));
    Isolated
}

/// Puts the status records back on the production path when the case ends.
struct Isolated;

impl Drop for Isolated {
    fn drop(&mut self) {
        test_override::clear();
    }
}

/// One scripted round: what the fake engine returns for one turn.
///
/// `failure` is the engine's own verdict (#1340) — `Some` means the round ended
/// in failure even though it returned `Ok`, which is exactly the shape the real
/// engine now reports and what the run loop must classify rather than infer
/// from an empty string.
#[derive(Clone)]
struct Round {
    content: String,
    stop_reason_is_tool_use: bool,
    failure: Option<String>,
}

/// The child's engine, as far as the loop can tell.
///
/// It emits the events it was given through the progress callback, then returns
/// the next scripted round — the things the loop actually reads. A script longer
/// than one round is what a park-and-continue case needs: the loop runs a round,
/// parks for input, and runs the next one with the text it received.
struct FakeRunner {
    /// One entry per round: the content, whether that round ended on a pending
    /// tool call (the park trigger), and the engine's failure record. The LAST
    /// entry repeats, so a case that only cares about one round writes one.
    rounds: Vec<Round>,
    /// Tools reported through the progress callback, on the FIRST round.
    tools: Vec<&'static str>,
    /// Make the first round fail instead of returning.
    fail: bool,
    calls: std::sync::atomic::AtomicUsize,
}

impl FakeRunner {
    fn one(content: &str) -> Self {
        Self::script(vec![(content.to_string(), false)])
    }

    fn script(rounds: Vec<(String, bool)>) -> Self {
        Self {
            rounds: rounds
                .into_iter()
                .map(|(content, stop_reason_is_tool_use)| Round {
                    content,
                    stop_reason_is_tool_use,
                    failure: None,
                })
                .collect(),
            tools: Vec::new(),
            fail: false,
            calls: std::sync::atomic::AtomicUsize::new(0),
        }
    }

    /// Stamp the engine's failure record on one scripted round (#1340).
    fn with_failure(mut self, round: usize, reason: &str) -> Self {
        self.rounds[round].failure = Some(reason.to_string());
        self
    }

    fn with_tools(mut self, tools: Vec<&'static str>) -> Self {
        self.tools = tools;
        self
    }

    fn failing() -> Self {
        Self {
            rounds: Vec::new(),
            tools: Vec::new(),
            fail: true,
            calls: std::sync::atomic::AtomicUsize::new(0),
        }
    }
}

#[async_trait::async_trait]
impl ChildRunner for FakeRunner {
    async fn run_turn_with_progress(
        &self,
        turn: ChildTurn,
        progress: ProgressCallback,
    ) -> crate::brain::agent::error::Result<ChildTurnOutcome> {
        let call = self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        if call == 0 {
            for tool in &self.tools {
                progress(
                    turn.session_id,
                    ProgressEvent::ToolStarted {
                        tool_name: (*tool).to_string(),
                        tool_input: json!({}),
                    },
                );
            }
        }
        if self.fail {
            return Err(AgentError::Internal("the fake engine broke".to_string()));
        }
        let round = self
            .rounds
            .get(call)
            .or_else(|| self.rounds.last())
            .cloned()
            .expect("a scripted runner has at least one round");
        Ok(ChildTurnOutcome {
            content: round.content,
            stop_reason_is_tool_use: round.stop_reason_is_tool_use,
            failure: round.failure,
        })
    }
}

/// One case's roster entry, identities and steering channel.
struct Rig {
    manager: Arc<SubAgentManager>,
    child_session: Uuid,
    parent_session: Uuid,
    agent_id: String,
    /// The steering channel's sending half. Kept because a closed channel is a
    /// different exit ("finish with what I have"), and the park case uses it to
    /// deliver the follow-up a `tell` would.
    input_tx: mpsc::UnboundedSender<String>,
    input_rx: Arc<tokio::sync::Mutex<mpsc::UnboundedReceiver<String>>>,
}

impl Rig {
    /// A roster entry for the child, plus the channel the loop would drain.
    ///
    /// `watch` registers a waiter, which is what keeps the completion off the
    /// live delivery surface: `mark_completed`/`mark_failed` push only when
    /// nobody is collecting, and the push travels `deliver_to_session` into the
    /// notify queue (a real DB). The push rule itself is pinned by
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
        let (input_tx, input_rx) = mpsc::unbounded_channel();
        Self {
            manager,
            child_session,
            parent_session,
            agent_id: agent_id.to_string(),
            input_tx,
            input_rx: Arc::new(tokio::sync::Mutex::new(input_rx)),
        }
    }

    fn spec(
        &self,
        runner: FakeRunner,
        status: ChildStatus,
        plan_session: Option<Uuid>,
        cancel_token: CancellationToken,
    ) -> ChildRunSpec {
        ChildRunSpec {
            child_service: Arc::new(runner),
            child_session_id: self.child_session,
            agent_id: self.agent_id.clone(),
            label: "worker".to_string(),
            // The realistic resumed shape: a child spawned by a parent has one,
            // and the waiter registered above keeps the delivery leg quiet.
            parent: Some((self.parent_session, "worker".to_string())),
            prompt: "the follow-up".to_string(),
            model_override: None,
            cancel_token,
            input_rx: self.input_rx.clone(),
            status,
            // A resume never cuts a tree, so there is nothing to settle.
            worktree: None,
            // #1205: no directory to observe, so the git leg stays absent.
            // These cases are about the roster, the delegation and the exit
            // classification — never about what the tree looked like.
            evidence_cwd: None,
            plan_session,
        }
    }

    /// The roster's state for this child, read back through the same surface
    /// `status` uses.
    fn state(&self) -> SubAgentState {
        self.manager
            .list()
            .into_iter()
            .find(|(id, _, _)| *id == self.agent_id)
            .map(|(_, _, state)| state)
            .expect("the child is on the roster")
    }
}

/// The record a restart leaves behind: a PREVIOUS round, completed with its own
/// output. `begin_round` is what clears it, and the round under test is what
/// must not leave it reading as this round's answer.
fn previous_round(rig: &Rig) -> WorkStatus {
    // Bound before the call so the `&str` borrows outlive the argument list:
    // `new_agent` takes `Option<&str>`, and an inline `&x.to_string()` puts a
    // temporary where a borrowed slice is expected.
    let session_sid = rig.child_session.to_string();
    let parent_sid = rig.parent_session.to_string();
    let mut record = WorkStatus::new_agent(
        &rig.agent_id,
        "worker",
        &session_sid,
        "the original task",
        Some(&parent_sid),
        None,
    )
    .expect("write the status record");
    record
        .mark_completed("the PREVIOUS round".to_string())
        .expect("stamp the previous round");
    record
}

/// #1186: a resumed child that finishes hands the delegation back.
///
/// `release_delegation` used to be called by the spawn loop only, so a child
/// resumed after a restart kept its owner out of `plan start`/`complete` until
/// the stale window (`[agent] plan_delegation_stale_secs`, 900s by default)
/// expired — for a child that finished in seconds.
///
/// The record is `None` deliberately: a resume whose status file was swept
/// still holds a live delegation, so the release must not depend on the disk
/// mirror existing.
#[tokio::test]
async fn a_resumed_child_releases_the_delegation_it_held() {
    let home = temp_home("delegation");
    with_home_override_async(home.clone(), async {
        let _iso = isolate(&home);
        let plan_sid = Uuid::new_v4();
        let agent_id = format!("resumed-{}", Uuid::new_v4());
        let rig = Rig::new(&agent_id, true);

        // The lease exactly as the spawning process left it: the plan names this
        // child as its delegate, so the owner is locked out until it is freed.
        let mut plan = PlanDocument::new(plan_sid, "the plan".to_string());
        plan.delegated_to = Some(DelegatedExecutor::new(rig.child_session));
        save_plan(&plan).await.expect("seed the plan file");

        run_child_run(
            rig.manager.clone(),
            rig.spec(
                FakeRunner::one("done"),
                ChildStatus::Resumed { record: None },
                Some(plan_sid),
                CancellationToken::new(),
            ),
        )
        .await;

        let after = load_plan(plan_sid).await.expect("the plan file survives");
        assert!(
            after.delegated_to.is_none(),
            "the resumed child finished, so its owner's checklist must be free again — \
             the plan still names a delegate"
        );
        assert!(
            matches!(rig.state(), SubAgentState::Completed),
            "the same exit block that released the delegation must also settle the child"
        );
    })
    .await;
}

/// #1204/#1145: a resumed child's tool calls reach its status record.
///
/// Before the merge the resume loop passed no progress callback at all, so
/// `progress.tool_count` never moved and `updated_at` stayed at the round's
/// start. #1145's silence watchdog then counted the child's AGE as idle time
/// (measured: 126 tool calls, three "quiet for 20m" notices, while the child was
/// writing files the whole time). One callback, inherited by construction,
/// closes it.
#[tokio::test]
async fn the_progress_callback_reaches_the_status_record_on_the_resumed_path() {
    let home = temp_home("progress");
    with_home_override_async(home.clone(), async {
        let _iso = isolate(&home);
        let agent_id = format!("resumed-{}", Uuid::new_v4());
        let rig = Rig::new(&agent_id, true);
        let record = previous_round(&rig);

        run_child_run(
            rig.manager.clone(),
            rig.spec(
                FakeRunner::one("the answer").with_tools(vec!["read", "bash"]),
                ChildStatus::Resumed {
                    record: Some(Box::new(record)),
                },
                None,
                CancellationToken::new(),
            ),
        )
        .await;

        let after = WorkStatus::read(&agent_id).expect("the record is still on disk");
        let progress = after
            .progress
            .as_ref()
            .expect("the tool events must have stamped a progress snapshot");
        assert_eq!(
            progress.tool_count, 2,
            "both ToolStarted events must reach the record — this is the stamp #1145's \
             watchdog reads instead of the child's age"
        );
        assert_eq!(
            after.state,
            WorkState::Completed,
            "a round that ended naturally must be terminal"
        );
        assert_eq!(
            after.finish.as_ref().and_then(|f| f.output_full.as_deref()),
            Some("the answer"),
            "#147: this round's output must be persisted, not the previous round's"
        );
    })
    .await;
}

/// A FAILED resumed round settles `Failed` instead of leaving the record
/// `Running`.
///
/// Before the merge the resume loop `return`ed from its failure arm, so the
/// worktree settle was skipped (#924) and the terminal state came from a second,
/// drifting copy of the exit block.
#[tokio::test]
async fn a_failed_resumed_round_settles_its_record() {
    let home = temp_home("failed");
    with_home_override_async(home.clone(), async {
        let _iso = isolate(&home);
        let agent_id = format!("resumed-{}", Uuid::new_v4());
        let rig = Rig::new(&agent_id, true);
        let record = previous_round(&rig);

        run_child_run(
            rig.manager.clone(),
            rig.spec(
                FakeRunner::failing(),
                ChildStatus::Resumed {
                    record: Some(Box::new(record)),
                },
                None,
                CancellationToken::new(),
            ),
        )
        .await;

        let after = WorkStatus::read(&agent_id).expect("the record is still on disk");
        assert_eq!(
            after.state,
            WorkState::Failed,
            "a round that errored must not keep reading as running"
        );
        assert!(
            after.finish.is_some(),
            "the failure stamp is what moves the record off the unfinished retention schedule"
        );
        assert!(
            matches!(rig.state(), SubAgentState::Failed(_)),
            "both stores are settled by the one exit block"
        );
    })
    .await;
}

/// A cancelled round is a STOP, not a completion (#1164/#924).
///
/// The parked branch breaks `Ok` on a cancel, so an exit block that matched on
/// the outcome first would record a cut-off child `Completed` and hand its
/// half-finished round to the parent as a result. The classifier reads the
/// TOKEN, which is why this case only has to fire it.
///
/// The shutdown flag is reset under its own guard: it is one process-global
/// `AtomicBool`, and a leaked `true` would turn this stop into a `CutOff` — a
/// different arm, and a false failure.
#[tokio::test]
// The shutdown guard is a std `Mutex` held across the run on purpose: the flag
// it protects is process-global, so releasing it would let another case flip it
// mid-assertion. Same shape as `a2a_notify_handler_test`.
#[allow(clippy::await_holding_lock)]
async fn a_cancelled_resumed_round_is_recorded_as_a_stop() {
    let _flag = shutdown::test_guard();
    shutdown::reset_for_test();

    let home = temp_home("stop");
    with_home_override_async(home.clone(), async {
        let _iso = isolate(&home);
        let agent_id = format!("resumed-{}", Uuid::new_v4());
        let rig = Rig::new(&agent_id, true);
        let record = previous_round(&rig);

        let cancel = CancellationToken::new();
        cancel.cancel();

        run_child_run(
            rig.manager.clone(),
            rig.spec(
                FakeRunner::one("half a round"),
                ChildStatus::Resumed {
                    record: Some(Box::new(record)),
                },
                None,
                cancel,
            ),
        )
        .await;

        let after = WorkStatus::read(&agent_id).expect("the record is still on disk");
        assert_eq!(
            after.state,
            WorkState::Cancelled,
            "a stop is the parent's decision — neither a failure nor a completion"
        );
        assert_eq!(
            after.finish.as_ref().and_then(|f| f.output_full.as_deref()),
            None,
            "a stopped round's fragment is not a result; storing it would hand the parent \
             the very work it just abandoned"
        );
        assert!(
            matches!(rig.state(), SubAgentState::Cancelled),
            "the roster must agree with the record"
        );
    })
    .await;
}

/// A gated round PARKS and tells the parent, then continues on the follow-up
/// input (#859/#1184).
///
/// This is the case the merge most directly buys: the spawn loop pushed an
/// attention notice when a child parked, and the resume loop did not — a
/// resumed child waiting on an approval looked exactly like one still working.
/// One loop means one park site, and the push rides it.
///
/// The route is registered on the PARENT session because that is where the
/// notice goes: a child has no surface of its own, so `push_attention` delivers
/// to the lane that spawned it. Capturing it there is the only way to see it
/// without a channel.
#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn a_gated_round_parks_and_notifies_its_parent() {
    let _routes = crate::brain::agent::service::restart_recovery::test_guard();

    let home = temp_home("park");
    with_home_override_async(home.clone(), async {
        let _iso = isolate(&home);
        let agent_id = format!("resumed-{}", Uuid::new_v4());
        let rig = Rig::new(&agent_id, true);

        // Capture what reaches the parent. The callback is the same one a
        // channel would register, so this asserts on the real delivery path.
        let seen: Arc<std::sync::Mutex<Vec<String>>> = Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = seen.clone();
        crate::brain::agent::service::session_routes::register_session_route(
            rig.parent_session,
            Arc::new(
                move |_sid: Uuid, msg: crate::brain::agent::QueuedUserMessage| {
                    // `context_text`, not `display_text`: the agent id is what this
                    // case looks for, and the one-line display form carries only
                    // the label ("worker" — shared by every child in the suite).
                    sink.lock().expect("capture lock").push(msg.context_text);
                },
            ),
        );

        // Round one ends on a pending tool call → park. Round two answers.
        let runner = FakeRunner::script(vec![
            ("waiting on the approval".to_string(), true),
            ("finished after the nudge".to_string(), false),
        ]);

        // The follow-up arrives while the loop is parked. Sent from a task so
        // the loop is already waiting for it: the receiver is drained only in
        // the parked branch, and a message queued earlier would still be there,
        // but sending concurrently is what a real `tell` looks like.
        let tx = rig.input_tx.clone();
        let nudge = tokio::spawn(async move {
            // Give the loop time to reach the park before the message lands.
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            let _ = tx.send("carry on".to_string());
        });

        run_child_run(
            rig.manager.clone(),
            rig.spec(
                runner,
                ChildStatus::Resumed {
                    record: Some(Box::new(previous_round(&rig))),
                },
                None,
                CancellationToken::new(),
            ),
        )
        .await;
        nudge.await.expect("the nudge task finishes");

        let delivered = seen.lock().expect("capture lock").clone();
        assert!(
            delivered.iter().any(|text| text.contains(&agent_id)),
            "#859: a parked child must tell its parent it is waiting, got {delivered:?}"
        );
        let after = WorkStatus::read(&agent_id).expect("the record is still on disk");
        assert_eq!(
            after.state,
            WorkState::Completed,
            "the follow-up round finished, so the record must be terminal"
        );
        assert_eq!(
            after.finish.as_ref().and_then(|f| f.output_full.as_deref()),
            Some("finished after the nudge"),
            "the SECOND round's output is this round's answer"
        );
    })
    .await;
}

/// A shutdown cut is recorded `Interrupted`, not `Failed` or `Completed`
/// (#1086/#1164).
///
/// The resume loop used to send a shutdown cut down its "genuine failure" arm,
/// which wrote a terminal `Failed` over a child that was merely cut off — and
/// `WorkStatus::is_revivable_agent` excludes `Failed`, so the next boot found no
/// record to revive and the child's work was stranded. The classifier reads the
/// shutdown FLAG to tell the two apart, so this case raises it.
///
/// The durable interruption report behind the same arm needs a DB pool and logs
/// rather than failing without one, which is why this asserts the STATE and not
/// the report (`subagent_interrupt_notice_test` covers the report).
#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn a_shutdown_cut_is_recorded_as_interrupted() {
    let _flag = shutdown::test_guard();
    shutdown::reset_for_test();

    let home = temp_home("cutoff");
    with_home_override_async(home.clone(), async {
        let _iso = isolate(&home);
        let agent_id = format!("resumed-{}", Uuid::new_v4());
        let rig = Rig::new(&agent_id, true);
        let record = previous_round(&rig);

        // The drain's order, exactly: raise the flag BEFORE cancelling, or the
        // cut is indistinguishable from a deliberate stop (#481).
        shutdown::mark_shutting_down();
        let cancel = CancellationToken::new();
        cancel.cancel();

        run_child_run(
            rig.manager.clone(),
            rig.spec(
                FakeRunner::one("the round was cut off"),
                ChildStatus::Resumed {
                    record: Some(Box::new(record)),
                },
                None,
                cancel,
            ),
        )
        .await;

        let after = WorkStatus::read(&agent_id).expect("the record is still on disk");
        assert_eq!(
            after.state,
            WorkState::Interrupted,
            "a cut-off child is not a failure and not a completion — it is the state boot \
             recovery revives"
        );
        assert_eq!(
            after.finish.as_ref().and_then(|f| f.output_full.as_deref()),
            None,
            "a cut-off round's fragment is not a result"
        );
        shutdown::reset_for_test();
    })
    .await;
}

// ────────────────────────── #1340: an empty report ──────────────────────────
//
// A child whose provider refused to answer was recorded `Completed` with
// `output_full=""` and its parent was told the work was done: the run loop broke
// `Ok(response.content)` with no emptiness check, and the engine had already
// returned `Ok` after spending five empty-answer nudges and a fallback that came
// back 402 insufficient credits. The four cases below pin the classification
// that replaced it — retry once, then FAIL LOUDLY — and the invariants it must
// not break.

/// The engine's failure record reaches the parent's wake as a reason.
///
/// This is the incident itself: every recovery inside the round is spent, the
/// engine says so on `failure`, and the child must end `Failed` with that reason
/// instead of `Completed` with an empty report.
#[tokio::test]
async fn an_empty_round_with_an_engine_failure_fails_the_child_with_the_reason() {
    let home = temp_home("empty-fails");
    with_home_override_async(home.clone(), async {
        let _iso = isolate(&home);
        let agent_id = format!("resumed-{}", Uuid::new_v4());
        let rig = Rig::new(&agent_id, true);

        // One round, empty, with the engine's own reason attached. The retry
        // repeats the same round (the script's last entry repeats), so the
        // single-retry budget is spent and the child must fail.
        let runner = FakeRunner::script(vec![(String::new(), false)]).with_failure(
            0,
            "the model produced no answer after 5 empty-answer nudges and no fallback \
             recovered: fallback 'openrouter/glm-5.1' failed: API error (402) insufficient credits",
        );

        run_child_run(
            rig.manager.clone(),
            rig.spec(
                runner,
                ChildStatus::Resumed {
                    record: Some(Box::new(previous_round(&rig))),
                },
                None,
                CancellationToken::new(),
            ),
        )
        .await;

        let after = WorkStatus::read(&agent_id).expect("the record is still on disk");
        assert_eq!(
            after.state,
            WorkState::Failed,
            "a round that ended because the engine failed must not read as Completed — \
             that is the #1340 bug"
        );
        let finish = after
            .finish
            .as_ref()
            .expect("a terminal record has a finish");
        assert!(
            finish.output_full.is_none(),
            "a failed child has no report to persist; writing \"\" as one is the lie"
        );
        let error = finish
            .error
            .as_deref()
            .expect("the failure carries a reason the parent can act on");
        assert!(
            error.contains("no report"),
            "the reason must say what went wrong, got {error:?}"
        );
        assert!(
            error.contains("402") || error.contains("insufficient credits"),
            "the engine's own reason must survive into the parent's wake, got {error:?}"
        );
        assert!(
            matches!(rig.state(), SubAgentState::Failed(ref why) if why.contains("no report")),
            "the roster must agree with the record, and carry the reason too — \
             got {:?}",
            rig.state()
        );
    })
    .await;
}

/// An empty round is retried once, and a real answer on the retry completes.
///
/// The retry is the whole point of not failing on the first empty round: the
/// engine may have burned its budget on a provider that has since recovered.
#[tokio::test]
async fn an_empty_round_is_retried_once_and_a_real_report_completes() {
    let home = temp_home("empty-retry");
    with_home_override_async(home.clone(), async {
        let _iso = isolate(&home);
        let agent_id = format!("resumed-{}", Uuid::new_v4());
        let rig = Rig::new(&agent_id, true);

        // Round one: empty with a failure record. Round two: the answer.
        let runner = FakeRunner::script(vec![
            (String::new(), false),
            ("the report, on the retry".to_string(), false),
        ])
        .with_failure(0, "the turn produced no visible answer");

        run_child_run(
            rig.manager.clone(),
            rig.spec(
                runner,
                ChildStatus::Resumed {
                    record: Some(Box::new(previous_round(&rig))),
                },
                None,
                CancellationToken::new(),
            ),
        )
        .await;

        let after = WorkStatus::read(&agent_id).expect("the record is still on disk");
        assert_eq!(
            after.state,
            WorkState::Completed,
            "the retry produced a real report, so the child completed"
        );
        assert_eq!(
            after.finish.as_ref().and_then(|f| f.output_full.as_deref()),
            Some("the report, on the retry"),
            "the retry's report is this round's answer"
        );
        assert!(
            matches!(rig.state(), SubAgentState::Completed),
            "the roster must agree with the record"
        );
    })
    .await;
}

/// A gated empty round PARKS: a pending tool call is not a missing report.
///
/// The classification must not turn #1184 into a failure. A round that ended on
/// a pending tool call has empty content BY CONSTRUCTION — its product is the
/// call, not prose — and must park exactly as before.
#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn a_gated_empty_round_parks_instead_of_failing() {
    // The park path pushes an attention notice to the parent's session, and a
    // parent with no route parks that notice in the process-global queue — the
    // same shared state the sibling park case above serializes on.
    let _routes = crate::brain::agent::service::restart_recovery::test_guard();

    let home = temp_home("gated-empty");
    with_home_override_async(home.clone(), async {
        let _iso = isolate(&home);
        let agent_id = format!("resumed-{}", Uuid::new_v4());
        let rig = Rig::new(&agent_id, true);

        // The parent's route: an attention notice for this child must reach it
        // rather than sit in the parked queue the guard exists to protect.
        crate::brain::agent::service::session_routes::register_session_route(
            rig.parent_session,
            Arc::new(|_sid: Uuid, _msg: crate::brain::agent::QueuedUserMessage| {}),
        );

        // Round one is GATED and empty (approval prompt pending). Round two,
        // after the follow-up, answers.
        let runner = FakeRunner::script(vec![
            (String::new(), true),
            ("answered after the park".to_string(), false),
        ]);

        let tx = rig.input_tx.clone();
        let nudge = tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            let _ = tx.send("approved, carry on".to_string());
        });

        run_child_run(
            rig.manager.clone(),
            rig.spec(
                runner,
                ChildStatus::Resumed {
                    record: Some(Box::new(previous_round(&rig))),
                },
                None,
                CancellationToken::new(),
            ),
        )
        .await;
        nudge.await.expect("the nudge task finishes");

        let after = WorkStatus::read(&agent_id).expect("the record is still on disk");
        assert_eq!(
            after.state,
            WorkState::Completed,
            "the parked round resumed and finished — it must never have failed"
        );
        assert_eq!(
            after.finish.as_ref().and_then(|f| f.output_full.as_deref()),
            Some("answered after the park")
        );
    })
    .await;
}

/// A short but real answer is a report — it completes, it does not fail.
///
/// The classification keys on emptiness, not on length: a one-word answer is a
/// delivered answer, and a length threshold would have turned honest terse
/// reports into failures.
#[tokio::test]
async fn a_short_non_empty_report_completes() {
    let home = temp_home("short-report");
    with_home_override_async(home.clone(), async {
        let _iso = isolate(&home);
        let agent_id = format!("resumed-{}", Uuid::new_v4());
        let rig = Rig::new(&agent_id, true);

        run_child_run(
            rig.manager.clone(),
            rig.spec(
                FakeRunner::one("ok"),
                ChildStatus::Resumed {
                    record: Some(Box::new(previous_round(&rig))),
                },
                None,
                CancellationToken::new(),
            ),
        )
        .await;

        let after = WorkStatus::read(&agent_id).expect("the record is still on disk");
        assert_eq!(
            after.state,
            WorkState::Completed,
            "a non-empty answer is a report, however short"
        );
        assert_eq!(
            after.finish.as_ref().and_then(|f| f.output_full.as_deref()),
            Some("ok")
        );
    })
    .await;
}
