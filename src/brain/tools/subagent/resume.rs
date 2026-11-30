//! The RESUMED child's run loop — everything that happens after the caller has
//! been validated and the child's service has been rebuilt.
//!
//! # The seam (#1111)
//!
//! Resuming a child is two jobs, split the same way spawning is (see
//! [`super::spawn`]):
//!
//! * **Host** — parse the model's tool input, re-resolve the provider pair,
//!   rebuild the child's registry from its FROZEN grant, and construct the
//!   engine. All of that needs the tool framework, so it lives in
//!   `subagent_host::resume_run`.
//! * **Runtime (here)** — own the round's durable record, run the
//!   prompt → wait → prompt loop, and settle every exit exactly once.
//!
//! [`start_resume`] is the handoff: it takes a plain [`ResumeRun`] — the
//! child's engine behind the [`runner::ChildRunner`] seam and values, no tool
//! types — so this module never names the tool framework. The engine type is
//! the one upward arrow the extraction keeps, and it crosses the seam through
//! the trait (#1118), never as a concrete name.

use super::manager::SubAgentManager;
use super::runner::{ChildRunner, ChildTurn};
use crate::brain::agent::service::work_status::WorkStatus;
use std::sync::Arc;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

/// Where a resumed child should run (#1108).
///
/// Extracted from `execute` so the three cases are directly testable — driving
/// the whole tool needs a provider, a service context and a live session, none
/// of which a unit test can supply, and the directory choice would then be the
/// one line in the resume path nothing covered.
///
/// A recorded tree wins when it still exists. Otherwise the caller's directory
/// is used, and a recorded-but-missing tree is logged, because that case means
/// the child's workspace was deleted while it was stopped — the resumed child
/// will write into the parent's tree and the parent should be told.
///
/// Deliberately does NOT cut a new tree: `worktree::create` would abandon the
/// work the resume exists to continue.
pub(crate) fn resolve_child_dir(
    agent_id: &str,
    recorded: Option<&str>,
    fallback: std::path::PathBuf,
) -> std::path::PathBuf {
    match recorded {
        Some(path) if std::path::Path::new(path).is_dir() => {
            tracing::info!("Resumed sub-agent {agent_id} in its recorded worktree: {path}");
            std::path::PathBuf::from(path)
        }
        Some(path) => {
            tracing::warn!(
                "Resumed sub-agent {agent_id} recorded worktree '{path}' is missing or not a \
                 directory; falling back to the caller's directory '{}' — the child will write \
                 into the parent's tree",
                fallback.display()
            );
            fallback
        }
        None => fallback,
    }
}

/// Everything the resumed round needs that the HOST half resolved.
///
/// Deliberately plain: the child's engine behind the [`ChildRunner`] seam, the
/// identities, and the pieces the exit block settles with. No tool type
/// appears here — that is the whole point of the seam (#1111).
pub struct ResumeRun {
    /// The rebuilt child engine, holding the grant-restricted registry and
    /// handed over behind the runner seam (#1118).
    pub child_service: Arc<dyn ChildRunner>,
    /// The child's existing session — a resume continues it, never forks it.
    pub session_id: Uuid,
    /// The agent id, used for every roster and status call.
    pub agent_id: String,
    /// The spawning session. `None` for a legacy entry with no recorded parent,
    /// which settles its own terminal record instead of delivering.
    pub parent_session_id: Option<Uuid>,
    /// Human label for the delivered message. `None` exactly when
    /// `parent_session_id` is.
    pub label: Option<String>,
    /// Provider-specific model override for this round's turns.
    pub model_override: Option<String>,
    /// The full prompt actually delivered (preamble and channel already
    /// stacked). Echoed in the receipt, which is what the caller saw before
    /// the split too.
    pub full_prompt: String,
    /// Cancel token shared with the roster entry.
    pub cancel_token: CancellationToken,
    /// Receiver half of the steering channel, handed to the run loop. The
    /// sender is already installed on the roster entry by `prepare_resume`.
    ///
    /// Behind a lock for the same reason as `ChildLaunch::input_rx` (#1121):
    /// the parked branch below and the resumed engine's message-queue callback
    /// both drain it, and one receiver behind one lock is what keeps a message
    /// from being consumed twice or lost between them.
    pub input_rx: Arc<tokio::sync::Mutex<mpsc::UnboundedReceiver<String>>>,
}

/// Start the resumed round's run loop and install the join handle.
///
/// Infallible: the caller has already validated the agent and prepared the
/// roster entry, so nothing here can refuse. The status record is re-read
/// rather than created — a resume continues an agent that already has one, and
/// an agent whose file was swept legitimately runs without a disk mirror
/// (pre-#1080 behaviour, deliberately not "fixed" by inventing a record: a
/// fabricated file would make the child visible to every disk-based surface as
/// a spawned agent it is not).
pub fn start_resume(manager: Arc<SubAgentManager>, run: ResumeRun) {
    let ResumeRun {
        child_service,
        session_id,
        agent_id,
        parent_session_id,
        label,
        model_override,
        full_prompt,
        cancel_token,
        input_rx,
    } = run;

    // #1080: the resumed round OWNS its status record, exactly as the spawn
    // task owns its own. Before this, `resume_agent` wrote no `WorkStatus` at
    // all — `grep -c WorkStatus resume.rs` was 0 — so a resumed child kept the
    // PREVIOUS round's `state: Completed` and its `output_full`, and every
    // disk-based surface (`task_output`, `tasks_list`, `agent_progress`)
    // reported the last round's report as this round's result. That is a silent
    // wrong answer, not a crash, and it is the class this step removes.
    let mut resume_status = WorkStatus::read(&agent_id);
    if resume_status.is_none() {
        tracing::debug!(
            "Sub-agent {agent_id} resumed with no status record; the round will not \
             be mirrored to disk"
        );
    }

    let cancel_clone = cancel_token.clone();
    // The task gets its own handle; the one the caller passed in stays alive
    // for `set_join_handle` below.
    let task_manager = manager.clone();
    let agent_id_clone = agent_id.clone();
    // #1121: `input_rx` is an `Arc<Mutex<_>>` now, shared with the resumed
    // engine's queue callback; the task below moves the Arc, not the receiver.

    let handle = tokio::spawn(async move {
        tracing::info!("Sub-agent {} resuming: {}", agent_id_clone, full_prompt);

        // #1080: begin the NEW round on disk before the first turn. This is
        // what stops the previous round's `output_full` being read as this
        // round's result, and what puts the record back on the unfinished
        // schedule so a resume killed by a restart reads `Interrupted` rather
        // than a completion that predates it.
        if let Some(status) = resume_status.as_mut()
            && let Err(e) = status.begin_round()
        {
            tracing::warn!(
                "Sub-agent {} resumed but its status could not be marked running: {e}",
                agent_id_clone
            );
        }

        let mut current_prompt = full_prompt;
        let mut iteration: usize = 0;

        // Run prompt → wait for input → run again loop
        let final_output = loop {
            iteration += 1;
            let result = child_service
                .run_turn(ChildTurn {
                    session_id,
                    prompt: current_prompt,
                    model_override: model_override.clone(),
                    cancel: cancel_clone.clone(),
                })
                .await;

            match result {
                Ok(response) => {
                    task_manager.update_output(&agent_id_clone, response.content.clone());
                    // #1080: record the round on disk, the way spawn.rs does at
                    // its own round boundary. `reload` first, so a field another
                    // writer touched between rounds is not clobbered by this
                    // handle's copy.
                    if let Some(status) = resume_status.as_mut() {
                        status.reload();
                        let summary = if response.stop_reason_is_tool_use {
                            "tool call(s) completed".to_string()
                        } else {
                            response.content.chars().take(120).collect::<String>()
                        };
                        if let Err(e) = status.update_progress(iteration, None, Some(summary)) {
                            tracing::warn!("Sub-agent {} status write failed: {e}", agent_id_clone);
                        }
                    }
                    // Natural completion (#1184), same rule as spawn.rs: only a
                    // genuinely gated round keeps waiting; a finished answer
                    // completes the resumed run instead of re-parking it
                    // forever.
                    if !response.stop_reason_is_tool_use {
                        tracing::info!(
                            "Sub-agent {} resumed round complete naturally, delivering result",
                            agent_id_clone
                        );
                        break response.content;
                    }
                    // Genuinely gated: park for the next input round.
                    task_manager.mark_awaiting_input(&agent_id_clone);
                    if let Some(status) = resume_status.as_mut()
                        && let Err(e) = status.mark_awaiting_input()
                    {
                        tracing::warn!(
                            "Failed to write awaiting-input status for {}: {e}",
                            agent_id_clone
                        );
                    }
                    tracing::info!(
                        "Sub-agent {} round complete, waiting for input",
                        agent_id_clone
                    );

                    // The guard covers the whole select (#1121): the resumed
                    // engine's message-queue callback drains the SAME receiver
                    // mid-round, so the parked branch must not sit in `recv`
                    // alongside it.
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
                            // Flip back to Running so the in-memory state
                            // matches the round now in flight — same as
                            // spawn.rs (#1183). The file flips with it (#1080),
                            // or it keeps reading `AwaitingInput` while the
                            // round runs.
                            task_manager.mark_running_again(&agent_id_clone);
                            if let Some(status) = resume_status.as_mut()
                                && let Err(e) = status.mark_running()
                            {
                                tracing::warn!(
                                    "Failed to write running status for {}: {e}",
                                    agent_id_clone
                                );
                            }
                            tracing::info!("Sub-agent {} received follow-up input", agent_id_clone);
                            current_prompt = text;
                        }
                        None => break response.content,
                    }
                }
                Err(e) => {
                    // #924: a cancelled turn surfaces here as an error, but a
                    // stop is the parent's decision and must not be recorded as
                    // a fault. Before #1080 this arm marked every stopped resume
                    // `Failed` — and now that the arm writes to disk, doing so
                    // would have put that lie in the durable record as well.
                    if super::spawn::is_deliberate_stop(&cancel_clone) {
                        tracing::info!(
                            "Sub-agent {} stopped deliberately by its parent mid-round",
                            agent_id_clone
                        );
                        if let Some(status) = resume_status.as_mut()
                            && let Err(write_err) = status.mark_cancelled()
                        {
                            tracing::error!(
                                "Sub-agent {} was stopped but its cancelled status could \
                                 not be written, so it will keep reading as running: \
                                 {write_err}",
                                agent_id_clone
                            );
                        }
                        return;
                    }
                    tracing::error!("Sub-agent {} resumed and failed: {}", agent_id_clone, e);
                    // #1080: the failure reaches disk too. A dropped write here
                    // would leave the record reading `Running` for ever, which
                    // every liveness reader takes as "still working".
                    if let Some(status) = resume_status.as_mut()
                        && let Err(write_err) = status.mark_failed(e.to_string())
                    {
                        tracing::error!(
                            "Sub-agent {} failed and its failure status could not be \
                             written, so it will keep reading as running: {write_err}",
                            agent_id_clone
                        );
                    }
                    task_manager.mark_failed(&agent_id_clone, e.to_string());
                    return;
                }
            }
        };

        // #924/#1080: a deliberate stop ends the WORK, not the agent, and it
        // must not be recorded as a completion — the parent asked for it and is
        // not waiting on a report. The file records `Cancelled` (the same
        // terminal state `stop_agent` writes) and nothing is pushed. Without
        // this the resumed child's exit wrote `Completed` over the stop, both
        // in memory and now on disk.
        if super::spawn::is_deliberate_stop(&cancel_clone) {
            tracing::info!(
                "Sub-agent {} stopped deliberately by its parent",
                agent_id_clone
            );
            if let Some(status) = resume_status.as_mut()
                && let Err(write_err) = status.mark_cancelled()
            {
                tracing::error!(
                    "Sub-agent {} was stopped but its cancelled status could not be \
                     written, so it will keep reading as running: {write_err}",
                    agent_id_clone
                );
            }
            return;
        }

        match (parent_session_id, label) {
            (Some(parent), Some(label)) => {
                // `complete_and_deliver` owns the terminal write (#1080): it
                // persists `Completed` + this round's `output_full` before
                // pushing, so the disk-based surfaces read the same answer the
                // parent was just given. Deliberately NOT duplicated here — two
                // writers of one terminal record is how the two halves drift
                // apart.
                task_manager.complete_and_deliver(&agent_id_clone, final_output, parent, &label);
            }
            _ => {
                // Legacy entry with no recorded parent: nothing to deliver to,
                // so this branch bypasses `complete_and_deliver` and writes the
                // terminal record through the handle instead (#1080) —
                // otherwise the file keeps reading `Running` for a child that
                // finished.
                if let Some(status) = resume_status.as_mut()
                    && let Err(write_err) = status.mark_completed(final_output.clone())
                {
                    tracing::error!(
                        "Sub-agent {} completed but its status could not be written, so \
                         it will keep reading as running: {write_err}",
                        agent_id_clone
                    );
                }
                task_manager.mark_completed(&agent_id_clone, final_output);
            }
        }
    });

    manager.set_join_handle(&agent_id, handle);
}
