//! The ONE child run loop (#1204) — the body both entry paths drive.
//!
//! # Why this file exists
//!
//! `spawn.rs` and `resume.rs` were the same loop written twice: run a turn → if
//! the round ended on a tool call, park and wait for input → run again → settle
//! exactly once on exit. Every safety net added since #924 went into ONE copy,
//! and the divergence was measured rather than argued:
//!
//! * **#1204** — `update_progress_tool_count` had exactly one production
//!   caller, the spawn loop, so a RESUMED child's tool calls never stamped its
//!   status record. #1145's silence watchdog then reported the child's AGE as
//!   idle time (measured 2026-12-08: child `5b8e6584` ran 126 tool calls and
//!   drew `quiet for 10m04s`, `20m01s`, `20m08s` while writing files).
//! * **#1186** — a resumed delegated child never released its plan delegation,
//!   so its parent stayed locked out of `plan start`/`complete` for the whole
//!   `[agent] plan_delegation_stale_secs` window after the child finished.
//! * **#859** — a resumed child that PARKED pushed no attention notice, so it
//!   looked identical to one still working.
//! * **#1090** — a resumed child that PANICKED had no `catch_unwind` guard, so
//!   it read `Running` on every surface forever.
//!
//! The root cause was structural: two copies of a ~500-line state machine, so
//! every future fix was a coin flip on whether the second copy got it. #1118
//! chose that split deliberately ("Declare both") to keep an inversion
//! behaviour-preserving; #1145 then turned the preserved behaviour into a
//! measured defect, which is why "Declare both" is superseded (#1204).
//!
//! # What each entry path keeps
//!
//! Both `launch_child` and `start_resume` are now thin ADAPTERS that do only
//! what is genuinely theirs:
//!
//! * spawn — create the durable status record, record the worktree,
//!   `manager.insert` BEFORE the task starts (#1082), then hand over and
//!   `set_join_handle`;
//! * resume — re-read the status record and never create one (#1080), then hand
//!   over and `set_join_handle`.
//!
//! Everything else — the loop, the single exit block, the panic guard, the
//! per-tool progress stamp, the delegation release, the worktree settle and the
//! attention push — lives here, once, so a resumed child inherits all of it by
//! construction.
//!
//! Two behaviour changes are INTENTIONAL and named as fixes, not side effects:
//! a resumed child now pushes a FAILURE to its parent (it used to report
//! nothing) and now pushes an attention notice when it parks. Both are the
//! spawn path's long-standing behaviour, and both close a silence.

use super::evidence;
use super::exit::TurnExit;
use super::manager::SubAgentManager;
use super::record;
use super::runner::{ChildRunner, ChildTurn};
use super::spawn::{panic_payload_detail, push_attention, push_result, settle_panicked_child};
use super::worktree::SubagentWorktree;
use crate::brain::agent::error::AgentError;
use crate::brain::agent::service::work_status::{AgentGrant, WorkStatus};
use crate::utils::plan_files::release_delegation;
use futures::FutureExt;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

/// Everything the run loop needs that the HOST half resolved.
///
/// Deliberately plain: the child's engine behind the [`ChildRunner`] seam
/// (#1118), the identities, and the pieces the exit block settles with. No tool
/// type appears here — that is the whole point of the seam (#1111).
pub(crate) struct ChildRunSpec {
    /// The child's engine, built by the host half with its own tool registry.
    pub child_service: Arc<dyn ChildRunner>,
    /// The child's own session id — continued, never forked.
    pub child_session_id: Uuid,
    /// The agent id every roster and status call is keyed by.
    pub agent_id: String,
    /// The agent's human label, used in log lines and a rebuilt status record.
    pub label: String,
    /// Who to deliver to, and the label that delivery carries.
    ///
    /// One `Option<(Uuid, String)>` rather than a `Uuid` plus an optional
    /// label: the two are present or absent TOGETHER, and a legacy resumed
    /// entry with no recorded parent has neither. `None` settles its own
    /// terminal record instead of delivering.
    pub parent: Option<(Uuid, String)>,
    /// The prompt actually delivered this round.
    pub prompt: String,
    /// Provider-specific model override for the child's turns.
    pub model_override: Option<String>,
    /// Cancel token shared with the roster entry.
    pub cancel_token: CancellationToken,
    /// Receiver half of the steering channel, behind a lock because TWO places
    /// drain it (#1121): the parked branch below, and the child engine's
    /// message-queue callback, which is what lets `tell` reach a child that is
    /// still mid-round. One receiver, one lock, so a message is never consumed
    /// by both or lost between them.
    pub input_rx: Arc<tokio::sync::Mutex<mpsc::UnboundedReceiver<String>>>,
    /// How this run's durable record starts — created by the spawn adapter, or
    /// re-read by the resume one (#1080).
    pub status: ChildStatus,
    /// The child's private checkout, if one was cut. `None` makes the settle a
    /// no-op — which is what a resumed child had before #1206, when the resume
    /// adapter passed `None` and every resumed tree stayed forever. It now
    /// carries a handle rebuilt from the record, so the settle runs on BOTH
    /// paths.
    pub worktree: Option<SubagentWorktree>,
    /// The directory the harness should OBSERVE for finish evidence (#1205) —
    /// where the child actually worked, resolved by the adapter that chose it.
    ///
    /// `None` is a real answer and must never be replaced by
    /// `std::env::current_dir()`: the daemon's cwd on this box is a peer lane's
    /// checkout, so a fallback there would stamp another lane's `head_sha` on
    /// this child's record. A fabricated observation is worse than an absent
    /// one, and an absent one is what every reader already handles.
    pub evidence_cwd: Option<std::path::PathBuf>,
    /// The plan session this child was delegated (#1182), or `None` for a plain
    /// worker (#1185).
    ///
    /// The loop needs it to RELEASE the delegation when the child exits: the
    /// lease used to end only when the owner's stale reclaim fired, so a child
    /// that finished in seconds left its parent locked out for the whole stale
    /// window.
    pub plan_session: Option<Uuid>,
}

/// How this run's durable record starts — the one place the two entry paths
/// differ, resolved by [`ChildStatus::begin`].
///
/// The spawn adapter has already WRITTEN a `Pending` record; the resume adapter
/// has RE-READ one and may legitimately have found nothing (#1080: a fabricated
/// file would make the child visible to every disk-based surface as a spawned
/// agent it is not).
pub(crate) enum ChildStatus {
    /// The spawn path's record, freshly written. Carries what a rebuild needs if
    /// the record cannot be re-read — the same `expect("status file")` the
    /// spawn loop always had.
    Created {
        agent_id: String,
        label: String,
        child_session_id: Uuid,
        parent_session_id: Uuid,
        prompt: String,
        grant: Option<AgentGrant>,
    },
    /// The resume path's record, as re-read from disk. `None` means the file was
    /// swept, and the round runs without a disk mirror.
    ///
    /// BOXED because a `WorkStatus` is ~500 bytes and inlining it made this
    /// enum 504 bytes against the `Created` variant's 108 — clippy's
    /// `large_enum_variant` at `-D warnings`, and correctly so: the spec is
    /// moved once per run, but the type should not be a foot-gun for whoever
    /// next puts one in a `Vec`. The indirection costs one allocation on the
    /// resume path only.
    Resumed { record: Option<Box<WorkStatus>> },
}

impl ChildStatus {
    /// Open the round: transition the record, and hand back the run's own
    /// handle on it.
    ///
    /// This is divergence 4 of the merge — `mark_running` on the spawn side,
    /// `begin_round` on the resume side — and it is dispatched here so the loop
    /// itself never asks which path it is on.
    ///
    /// * **Created** — `record::mark_running` moves both stores. The record is
    ///   then re-read so the handle matches the disk; the fallback rebuild
    ///   exists because a `Pending` write can be swept between the adapter and
    ///   this point, and a run without its record should still run.
    /// * **Resumed** — `begin_round` (#1080) clears the previous round's
    ///   `Completed` + `output_full` and puts the record back on the unfinished
    ///   retention schedule, so a resume killed by a restart reads `Interrupted`
    ///   rather than a completion that predates it.
    ///
    /// Consumes the enum and returns the run's own handle on the record — the
    /// dispatch is done after this point, and the loop never asks which path it
    /// is on. `None` means there is no disk mirror for this run.
    fn begin(self, manager: &SubAgentManager) -> Option<WorkStatus> {
        match self {
            Self::Created {
                agent_id,
                label,
                child_session_id,
                parent_session_id,
                prompt,
                grant,
            } => {
                record::mark_running(manager, &agent_id);
                // Bound before the call: `new_agent` takes `Option<&str>`, and
                // `Some(&x.to_string())` would be an `Option<&String>`.
                let parent_sid = parent_session_id.to_string();
                let session_sid = child_session_id.to_string();
                Some(WorkStatus::read(&agent_id).unwrap_or_else(|| {
                    WorkStatus::new_agent(
                        &agent_id,
                        &label,
                        &session_sid,
                        &prompt,
                        Some(&parent_sid),
                        grant.as_ref(),
                    )
                    .expect("status file")
                }))
            }
            Self::Resumed { record } => {
                // Unboxed once, here: every write below wants the value, not
                // the indirection, and `begin` runs once per run.
                let mut record = record.map(|boxed| *boxed);
                match record.as_mut() {
                    Some(status) => {
                        if let Err(e) = status.begin_round() {
                            tracing::warn!(
                                "Sub-agent {} resumed but its status could not be marked running: {e}",
                                status.id
                            );
                        }
                    }
                    None => tracing::debug!(
                        "Sub-agent resumed with no status record; the round will not be \
                         mirrored to disk"
                    ),
                }
                record
            }
        }
    }
}

/// The prompt the one empty-round retry hands the child (#1340).
///
/// A whole new round, not another nudge: the engine already spent five nudges
/// and its fallback chain inside the failed round, so this is the run loop's
/// own last attempt and it asks for exactly the thing that was missing. The
/// child's session still holds its work — this says what to do with it.
const EMPTY_ROUND_RETRY_PROMPT: &str = "[System: Your last turn ended with no visible answer, so there is no report for your \
     parent to read. Write it now as plain text — what you found, what you changed, what is \
     still open. If something still has to be run, call the tool first; otherwise answer. \
     Do not reply with nothing.]";

/// The error an empty round becomes once its retry is spent (#1340).
///
/// Carries the engine's OWN reason when there is one, so the parent's wake reads
/// `Provider error: ...` and can act on it instead of wondering why the child
/// stopped. An empty answer with no recorded failure still fails — emptiness is
/// never a report — but says so in those words rather than inventing a cause.
///
/// `ProviderError::Internal` on purpose: the failure is ours (a turn that spent
/// every recovery it owns), and it must not be classified as a transient
/// provider hiccup by any consumer that retries on `is_retryable`.
fn empty_round_error(failure: Option<&str>) -> AgentError {
    let reason = failure.unwrap_or("the turn ended with no visible answer");
    AgentError::Provider(crate::brain::provider::ProviderError::Internal(format!(
        "the sub-agent produced no report: {reason}"
    )))
}

/// Record one round boundary on the disk record (divergence 17).
///
/// A no-op when no record is held, which is exactly the pre-#1080 resume
/// behaviour rather than a new failure. `update_progress` re-reads before
/// merging, so a field another writer touched between rounds survives this
/// handle's copy (#862 step 10).
fn record_round(held: &mut Option<WorkStatus>, iteration: usize, summary: String) {
    let Some(status) = held.as_mut() else {
        return;
    };
    if let Err(e) = status.update_progress(iteration, None, Some(summary)) {
        tracing::warn!("Sub-agent {} status write failed: {e}", status.id);
    }
}

/// Start the child's run loop and return the task that owns it.
///
/// The caller owns the roster entry and the join handle: `manager.insert` runs
/// BEFORE this call (#1082) and `set_join_handle` after it, because under a
/// multi-threaded runtime the task can start — and finish — before control
/// returns to the caller.
///
/// The whole body is wrapped in `catch_unwind` (#1090): the exit block is the
/// only place a child settles, and a panic anywhere inside unwinds straight
/// past it, leaving the child `Running` on every surface forever. `catch_unwind`
/// on the future is the least machinery that fits — no second task, no
/// supervisor, and no second owner for the `JoinHandle` the manager already
/// stores.
pub(crate) fn spawn_child_run(manager: Arc<SubAgentManager>, spec: ChildRunSpec) -> JoinHandle<()> {
    tokio::spawn(run_child_run(manager, spec))
}

/// The child's run loop, as a future the caller can await.
///
/// Split out of [`spawn_child_run`] so the loop can be driven directly: the
/// task hop `tokio::spawn` adds is exactly what a test cannot cross — a
/// `tokio` task-local (the profile-home override) does not follow a spawned
/// task, so a test that awaited a spawn would write its plan files into the
/// LIVE home. Awaiting this instead keeps every write inside the override.
/// Production is unchanged: `spawn_child_run` is the same task, same owner.
pub(crate) async fn run_child_run(manager: Arc<SubAgentManager>, spec: ChildRunSpec) {
    let ChildRunSpec {
        child_service,
        child_session_id,
        agent_id,
        label,
        parent,
        prompt,
        model_override,
        cancel_token,
        input_rx,
        status,
        worktree,
        evidence_cwd,
        plan_session,
    } = spec;

    // Guard state for #1090, cloned BEFORE the body takes the originals. The
    // body's exit block is the only place a child settles, and a panic anywhere
    // inside unwinds straight past it, so something has to settle the child
    // after the unwind. Cloning here is cheaper than threading the values back
    // out of a body that may never return.
    let guard_manager = manager.clone();
    let guard_agent_id = agent_id.clone();
    let guard_label = label.clone();
    let guard_cancel = cancel_token.clone();
    // #1185: the plan this child may hold, so the PANIC guard below can release
    // it too. A child that panics never reaches the exit block's release, and
    // leaving the owner locked out for the stale window after a crash is the
    // same defect by another route.
    let guard_plan_session = plan_session;
    let guard_parent = parent.clone();

    let task_manager = manager;
    let agent_id_clone = agent_id;
    let cancel_clone = cancel_token;
    let prompt_clone = prompt;

    // `AssertUnwindSafe` is sound here because the guard does not trust any
    // captured state after a panic: it re-reads the status file and takes
    // the manager lock afresh, and every value it uses is an independent
    // clone made above.
    let outcome = std::panic::AssertUnwindSafe(async move {
        tracing::info!("Sub-agent {} starting: {}", agent_id_clone, prompt_clone);

        // Divergence 4 + 2: one dispatch, two paths (see `ChildStatus`).
        let mut held = status.begin(&task_manager);
        let mut current_prompt = prompt_clone;
        let mut iteration: usize = 0;
        let total_tool_count = Arc::new(AtomicUsize::new(0));

        // Run prompt → wait for input → run again. `break Err(Cancelled)` on
        // a cancel is what lets the exit block classify a shutdown kill
        // instead of recording it `Completed` (#1164).
        //
        // #1340: how many times an EMPTY final round has been retried. The cap
        // is one retry (two attempts in total): the engine already spent five
        // empty-answer nudges and its whole fallback chain inside the round, so
        // a second round is a genuinely fresh try rather than the sixth nudge,
        // and a provider that refuses twice in a row is not going to answer on
        // the seventh. Bounded, so a broken provider cannot spin the child.
        const EMPTY_ROUND_MAX_RETRIES: usize = 1;
        let mut empty_round_retries: usize = 0;
        let outcome: std::result::Result<String, AgentError> = loop {
            iteration += 1;
            // The per-tool progress stamp (#1204). ONE owner, built on
            // every path — before #1204 the resume loop had no callback at
            // all, so its tool calls never moved `updated_at` and #1145's
            // watchdog reported the child's AGE as idle time.
            let agent_id_for_progress = agent_id_clone.clone();
            let tool_count_counter = total_tool_count.clone();
            let progress_cb: crate::brain::agent::ProgressCallback = Arc::new(
                move |_sid: Uuid, event: crate::brain::agent::ProgressEvent| {
                    if let crate::brain::agent::ProgressEvent::ToolStarted { tool_name, .. } = event
                        && let Some(mut st) = WorkStatus::read(&agent_id_for_progress)
                    {
                        let count = tool_count_counter.fetch_add(1, Ordering::Relaxed) + 1;
                        let _ =
                            st.update_progress_tool_count(iteration, count, Some(tool_name), None);
                    }
                },
            );

            let result = child_service
                .run_turn_with_progress(
                    ChildTurn {
                        session_id: child_session_id,
                        prompt: current_prompt,
                        model_override: model_override.clone(),
                        cancel: cancel_clone.clone(),
                    },
                    progress_cb,
                )
                .await;

            match result {
                Ok(response) => {
                    // #1340: an empty round is not an answer. Classified before
                    // anything records it as this round's output, so a broken
                    // turn never leaves `""` as the child's report.
                    //
                    // The three shapes, and why each verdict is what it is:
                    //
                    // * `stop_reason_is_tool_use` → GATED (approval prompt or
                    //   iteration cap). Empty content is EXPECTED here: the
                    //   round's product is the pending call, not prose. Parks,
                    //   never fails — #1184's invariant.
                    // * no visible content AND the engine records a FAILURE →
                    //   the turn ended because it failed (nudges spent, every
                    //   fallback errored / empty). Retry ONCE with a fresh round,
                    //   then fail the child with the engine's reason. Recording
                    //   it `Completed` is the #1340 bug: a child that did 15 tool
                    //   calls and answered nothing read `state=Completed,
                    //   output_full=""` and its parent was told the work was done.
                    // * no visible content and NO failure record → the engine
                    //   thinks it finished but said nothing (a bare
                    //   reasoning-only close the nudges did not catch). Same
                    //   treatment: one retry, then fail with an explicit reason
                    //   — emptiness alone is never a usable report, and it is
                    //   never allowed to complete either.
                    //
                    // A non-empty answer completes whatever the engine said: the
                    // report exists, so the parent has something to act on.
                    let empty_content = response.content.trim().is_empty();
                    if !response.stop_reason_is_tool_use && empty_content {
                        let reason = response
                            .failure
                            .clone()
                            .unwrap_or_else(|| "the turn ended with no visible answer".to_string());
                        // A cancel is not a failure and must not be recorded as
                        // one: the exit block classifies a shutdown cut as
                        // `Interrupted` (#1086) and a parent stop as `Cancelled`,
                        // and both judge on the token, not on this branch.
                        // Breaking `Err(Cancelled)` here keeps that the only
                        // story the exit block has to read — and keeps a
                        // cancelled round from spending the retry budget.
                        if cancel_clone.is_cancelled() {
                            break Err(AgentError::Cancelled);
                        }
                        if empty_round_retries < EMPTY_ROUND_MAX_RETRIES {
                            empty_round_retries += 1;
                            tracing::warn!(
                                "Sub-agent {} round {} produced no report ({}); retrying the \
                                 round once ({}/{})",
                                agent_id_clone,
                                iteration,
                                reason,
                                empty_round_retries,
                                EMPTY_ROUND_MAX_RETRIES,
                            );
                            record_round(
                                &mut held,
                                iteration,
                                "no report — retrying the round".to_string(),
                            );
                            current_prompt = EMPTY_ROUND_RETRY_PROMPT.to_string();
                            continue;
                        }
                        tracing::error!(
                            "Sub-agent {} round {} produced no report and will be recorded \
                             FAILED: {}",
                            agent_id_clone,
                            iteration,
                            reason,
                        );
                        record_round(
                            &mut held,
                            iteration,
                            format!("no report — failing: {reason}"),
                        );
                        break Err(empty_round_error(response.failure.as_deref()));
                    }

                    // Extract a short summary of what the agent did this
                    // turn. The reload that #187 D2 needed happens inside
                    // `update_progress` itself, so no call site can forget
                    // the merge (#862 step 10).
                    let summary = if response.stop_reason_is_tool_use {
                        "tool call(s) completed".to_string()
                    } else {
                        response.content.chars().take(120).collect::<String>()
                    };
                    record_round(&mut held, iteration, summary);

                    task_manager.update_output(&agent_id_clone, response.content.clone());
                    // Natural completion (#1184): the internal tool loop only
                    // returns with a pending tool call when the round is
                    // genuinely gated (approval prompt or iteration cap). Any
                    // other stop reason means the model finished its answer —
                    // completing here delivers the result to the parent
                    // instead of parking the agent as phantom-"Running"
                    // forever. Interactive follow-ups remain available via
                    // `tell`, which starts Completed agents.
                    if !response.stop_reason_is_tool_use {
                        tracing::info!(
                            "Sub-agent {} round {} complete naturally, delivering result",
                            agent_id_clone,
                            iteration
                        );
                        break Ok(response.content);
                    }
                    // Genuinely gated (pending approval / cap): park so
                    // status can observe round-boundary progress and the
                    // parent can nudge with input. The status file parks too
                    // (#1183): a parked agent reading `state: "Running"` with
                    // `completed_at: null` misled every consumer into waiting
                    // on finished work.
                    record::mark_awaiting_input(&task_manager, &agent_id_clone);
                    tracing::info!(
                        "Sub-agent {} round {} complete, waiting for input",
                        agent_id_clone,
                        iteration
                    );

                    // #859: a child that parks must not do it in silence.
                    // Before this, nothing told the parent, so an agent
                    // waiting on an approval or a decision looked identical
                    // to one still working. Throttled like every other
                    // attention push: a child that re-parks each round has
                    // ONE question, not one per round.
                    //
                    // On the resume path this push is new (#1204): the
                    // spawn loop always had it, and the silence it closes is
                    // the same one.
                    if let Some((parent_sid, parent_label)) = parent.as_ref()
                        && task_manager.attention_allowed(&agent_id_clone)
                    {
                        push_attention(
                            *parent_sid,
                            parent_label,
                            &agent_id_clone,
                            "question",
                            &response.content.chars().take(600).collect::<String>(),
                            true,
                        );
                    }

                    // Wait for follow-up input or shutdown.
                    //
                    // The lock is held for the whole select (#1121): the
                    // child engine's message-queue callback drains the SAME
                    // receiver between tool iterations, so the two must not
                    // be inside `recv` at once. Holding the guard across the
                    // select also means a message can never be swallowed by
                    // a cancel that fires at the same moment — either the
                    // recv arm wins and the guard drops with the message, or
                    // the cancel arm wins and the guard drops with nothing
                    // taken.
                    let next = {
                        let mut rx = input_rx.lock().await;
                        tokio::select! {
                            msg = rx.recv() => msg,
                            _ = cancel_clone.cancelled() => {
                                tracing::info!(
                                    "Sub-agent {} cancelled while waiting for input",
                                    agent_id_clone
                                );
                                None
                            }
                        }
                    };

                    match next {
                        Some(text) => {
                            record::mark_running(&task_manager, &agent_id_clone);
                            tracing::info!("Sub-agent {} received follow-up input", agent_id_clone);
                            current_prompt = text;
                        }
                        // The select's cancel arm fires on a deliberate stop
                        // AND on daemon shutdown; `TurnExit::classify` is
                        // what tells them apart at the exit block.
                        //
                        // `None` is ALSO what a closed input channel gives,
                        // and that case is a real "finish with what I have".
                        // So the two are separated here rather than at the
                        // exit block: a cancel becomes `Err(Cancelled)`,
                        // which the exit block records as `Interrupted` when
                        // the process is going down (#1086) and as a stop
                        // when the parent asked for it. Breaking `Ok` for a
                        // shutdown cancel — what this used to do — marked a
                        // cut-off child `Completed` and pushed its
                        // half-finished round to the parent as a result.
                        None => {
                            if cancel_clone.is_cancelled() {
                                break Err(AgentError::Cancelled);
                            }
                            // #1340: "finish with what I have" only means
                            // something when there IS something. A round that
                            // parked on a pending tool call carries no report,
                            // and a closed channel means no follow-up can ever
                            // arrive — so completing it would hand the parent
                            // an empty result for work that never finished,
                            // the very shape this issue is about. With a real
                            // message in hand the finish stands unchanged.
                            if response.content.trim().is_empty() {
                                tracing::error!(
                                    "Sub-agent {} parked on an unfinished round and its input \
                                     channel closed with no report to deliver",
                                    agent_id_clone
                                );
                                record_round(
                                    &mut held,
                                    iteration,
                                    "no report — channel closed before the round finished"
                                        .to_string(),
                                );
                                break Err(empty_round_error(response.failure.as_deref()));
                            }
                            break Ok(response.content);
                        }
                    }
                }
                Err(e) => {
                    // The reporting moves to the exit block, which every
                    // outcome now shares. `break` rather than `return` is
                    // what lets it run at all: a `return` here would skip the
                    // worktree settle, so a failed child's isolation tree
                    // was never cleaned up (#924).
                    tracing::error!("Sub-agent {} failed: {}", agent_id_clone, e);
                    break Err(e);
                }
            }
        };

        // ── The exit block ───────────────────────────────────────────────
        //
        // Every exit settles here, in ONE block (#924), for BOTH entry
        // paths (#1204). Before this, the cancelled path fell through to
        // `mark_completed` and pushed a "finished" result to the parent that
        // had just stopped it, and the failure path `return`ed early,
        // skipping the worktree settle entirely.
        //
        // THREE ways a round can end, and the classifier is the only place
        // that decides which (#1164). Both arms of `outcome` are covered and
        // they have to be: the parked branch breaks `Ok` (the round's
        // content, so the parent can read it) and the tool-loop branch
        // breaks `Err(Cancelled)`. Only the second looks like a
        // cancellation, and recording the first as `Completed` marks a
        // cut-off child finished AND pushes its half-finished round to a
        // parent that is itself going down.
        //
        // The token check is what keeps a genuine completion safe: a child
        // that finished its round naturally during a shutdown has an
        // uncancelled token, so its `Completed` record and its result both
        // stand.
        let exit = TurnExit::classify(&cancel_clone);

        // #1185: the delegation dies with the CHILD, not with the stale
        // window.
        //
        // A delegation is a lease on the owner's checklist for as long as
        // the child is working. It was SET at spawn and — before this —
        // cleared only by the owner's stale reclaim, so a child that
        // finished in eight seconds kept its parent locked out of `plan
        // start`/`complete` for the full `[agent]
        // plan_delegation_stale_secs` window (900s default). The resume
        // path never released at all (#1186).
        //
        // ONE release here, above the `match`, rather than four copies in
        // the arms: every exit below this line — completed, failed, stopped,
        // cut off — means the child is no longer working, and in all of them
        // the owner must get the plan back. `release_delegation` itself is
        // guarded by identity (it clears only a delegation still naming THIS
        // child) and skips `last_reclaim`, so a clean finish is not recorded
        // as a reclaim.
        if let Some(plan_sid) = plan_session {
            let reason = match exit {
                TurnExit::Stopped => "stopped by its parent",
                TurnExit::CutOff => "cut off by daemon shutdown",
                TurnExit::NotCancelled => match &outcome {
                    Ok(_) => "completed",
                    Err(_) => "failed",
                },
            };
            release_delegation(plan_sid, child_session_id, reason).await;
        }

        // ── #1205: what the harness OBSERVED, gathered and stamped BEFORE
        // anything settles ────────────────────────────────────────────────
        //
        // Placed HERE, above the `match`, for three reasons that are all
        // ordering constraints rather than style:
        //
        // 1. BEFORE `settle_worktree`. The settle REMOVES the tree, so the git
        //    leg run afterwards would be describing a directory that no longer
        //    exists — every field absent, and the record would silently claim
        //    the harness could not look when in fact it looked too late.
        // 2. BEFORE every terminal transition. `mark_completed_on_disk` SKIPS a
        //    record that already reads `Completed`, so an evidence stamp folded
        //    into the terminal write would be lost on exactly the path where
        //    the round had already settled. Stamping first keeps that guard
        //    intact instead of special-casing it.
        // 3. ONCE, outside the four arms. Evidence is equally true of a child
        //    that died mid-way — arguably more so — so `Stopped` and `CutOff`
        //    get it too, and no arm can be added later that quietly omits it.
        //
        // The base comes off the RECORD (#1206), not off a second `git`
        // question: it is the worktree's cut point, and it is the one fact the
        // tree cannot answer about itself.
        let base_sha = held
            .as_ref()
            .and_then(|status| status.worktree_base.clone());
        // #1207: GIT-DERIVED, with no tool-call sink. A sink only ever saw the
        // paths handed to a write tool, so a child writing through `bash` or
        // `run_code` produced a file list that was a lie by omission; git
        // judges by the result, whichever tool made it.
        let evidence = evidence::collect(evidence_cwd.as_deref(), base_sha).await;
        // Nothing observed and nowhere to look is not an observation: stamping
        // an all-default record would make `evidence: {}` mean "the harness
        // looked and saw nothing", which is a different claim from "there was
        // nothing to see". Absent is the honest shape (see `WorkFinish`).
        if evidence != crate::brain::agent::service::work_status::ChildEvidence::default() {
            record::stamp_evidence(&agent_id_clone, evidence);
        }

        // Return the tree, unless the child left work in it. A tree with a
        // commit or an uncommitted edit survives: discarding a child's work
        // silently would be worse than the collisions the isolation exists
        // to prevent. Settle this BEFORE reporting, so a kept tree is named
        // in the result the parent reads rather than only in the log, where
        // nobody would find it.
        //
        // `None` is a no-op, and since #1206 it means something narrower than
        // it used to: NOT "a resumed child never cut a tree" (it did — the
        // spawn that preceded the resume) but "this run is not in a tree it
        // owns", which is what the resume adapter passes when the recorded
        // tree is gone and the child fell back to the caller's directory.
        let settle_worktree = |outcome: String| -> String {
            match &worktree {
                Some(wt) => {
                    let removed = wt.cleanup();
                    match wt.parent_notice(removed) {
                        Some(note) => format!("{outcome}{note}"),
                        None => outcome,
                    }
                }
                None => outcome,
            }
        };

        match exit {
            TurnExit::Stopped => {
                // A stop is the parent's decision, not a failure. Record it
                // as `Cancelled` and push NOTHING: the parent asked for this
                // and is not waiting on a report, so a completion here would
                // be a message about work it deliberately abandoned.
                // `status` waiters are already released by
                // `manager.cancel()`, which the stop path called before this.
                tracing::info!(
                    "Sub-agent {} stopped deliberately by its parent",
                    agent_id_clone
                );
                record::mark_cancelled(&task_manager, &agent_id_clone);
                // The tree still settles: a stop is not a licence to throw
                // away uncommitted work, so a dirty tree survives. The
                // notice is logged rather than pushed, because silence is
                // the point.
                let notice = settle_worktree(String::new());
                if !notice.is_empty() {
                    tracing::info!(
                        "Sub-agent {} stopped; worktree {}",
                        agent_id_clone,
                        notice.trim()
                    );
                }
            }
            TurnExit::CutOff => {
                // The process is going down under this child (#1086).
                // Record the truth — `Interrupted`, the state boot recovery
                // writes for exactly this situation — and deliver NOTHING:
                // the parent is exiting with us, and a completion here would
                // hand it a half-finished round as though the child had
                // chosen to stop.
                //
                // This arm is reached on EITHER shape of `outcome`, which is
                // why the classification is taken from the token rather than
                // from the result: the parked path breaks `Ok` on a cancel,
                // and matching on the outcome first would mark a cut-off
                // child `Completed`.
                tracing::info!(
                    "Sub-agent {} was cut off by daemon shutdown; recorded interrupted",
                    agent_id_clone
                );
                // The tree still settles, on the same terms as a stop: a
                // shutdown is not a licence to throw away uncommitted work.
                let notice = settle_worktree(String::new());
                if !notice.is_empty() {
                    tracing::info!(
                        "Sub-agent {} interrupted by shutdown; worktree {}",
                        agent_id_clone,
                        notice.trim()
                    );
                }
                // Both stores plus the durable report (#1141), in ONE place
                // shared by both entry paths (#1164). The record is passed
                // when one is held, so the report can fall back to it if the
                // post-write re-read fails.
                record::mark_interrupted_and_report(&task_manager, &agent_id_clone, held.as_ref())
                    .await;
            }
            TurnExit::NotCancelled => match outcome {
                Ok(output) => {
                    let output = settle_worktree(output);
                    // #147: persist the COMPLETE output — the 200-char stub
                    // lost every full report to restarts/compaction.
                    // `complete_and_deliver` owns BOTH the roster transition
                    // and the disk terminal write (via
                    // `record::mark_completed_on_disk`), plus the push
                    // decision — one writer, no pair to keep in step here.
                    //
                    // A legacy resumed entry with no recorded parent has
                    // nobody to deliver to, so it settles both stores
                    // through the single writer instead (#1080) — otherwise
                    // the file keeps reading `Running` for a child that
                    // finished.
                    match parent.as_ref() {
                        Some((parent_sid, parent_label)) => {
                            task_manager.complete_and_deliver(
                                &agent_id_clone,
                                output,
                                *parent_sid,
                                parent_label,
                            );
                        }
                        None => {
                            record::mark_completed(&task_manager, &agent_id_clone, output);
                        }
                    }
                }
                Err(e) => {
                    // A dropped write here loses the record of a failure that
                    // already happened, and leaves the file reading `Running`
                    // forever. Proceed either way, but say so.
                    if record::mark_failed(&task_manager, &agent_id_clone, e.to_string()) {
                        // The failure push is new on the resume path
                        // (#1204): it used to report nothing, which is the
                        // silence this merge closes.
                        if let Some((parent_sid, parent_label)) = parent.as_ref() {
                            push_result(
                                *parent_sid,
                                parent_label,
                                &agent_id_clone,
                                Err(&e.to_string()),
                            );
                        }
                    }
                }
            },
        }
    })
    .catch_unwind()
    .await;

    if let Err(payload) = outcome {
        // The body's exit block never ran, so the child is still `Running`
        // everywhere and nothing will ever move it. Settle it, then tell the
        // parent — a silent wedge is the defect.
        let detail = panic_payload_detail(payload.as_ref());
        tracing::error!(
            "Sub-agent {} panicked and its exit block was skipped; settling it: {}",
            guard_agent_id,
            detail
        );
        settle_panicked_child(
            &guard_manager,
            &guard_agent_id,
            &guard_label,
            guard_parent.map(|(sid, _)| sid),
            TurnExit::is_deliberate_stop(&guard_cancel),
            payload.as_ref(),
        );
        // #1185: the exit block's release was skipped with it. Same guarded
        // helper, so a delegation already reclaimed — or held by somebody
        // else — is left alone.
        if let Some(plan_sid) = guard_plan_session {
            release_delegation(plan_sid, child_session_id, "panicked").await;
        }
    }
}
