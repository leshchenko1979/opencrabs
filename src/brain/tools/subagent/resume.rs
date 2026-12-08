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
//! * **Runtime (here)** — re-read the round's durable record and hand over.
//!
//! [`start_resume`] is the handoff, and since #1204 it is ONLY the handoff: the
//! prompt → wait → prompt loop, the single exit block and the panic guard moved
//! to [`super::child_run`], where the spawn path drives the SAME code. This
//! module keeps what is genuinely the resume path's — the record re-read and
//! the join handle — and nothing else, so the two paths cannot drift apart
//! again.
//!
//! It takes a plain [`ResumeRun`] — the child's engine behind the
//! [`runner::ChildRunner`] seam and values, no tool types — so this module
//! never names the tool framework. The engine type is the one upward arrow the
//! extraction keeps, and it crosses the seam through the trait (#1118), never
//! as a concrete name.

use super::child_run::{ChildRunSpec, ChildStatus, spawn_child_run};
use super::manager::SubAgentManager;
use super::runner::ChildRunner;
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
/// identities, and the pieces the run loop settles with. No tool type appears
/// here — that is the whole point of the seam (#1111).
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
    /// the run loop's parked branch and the resumed engine's message-queue
    /// callback both drain it, and one receiver behind one lock is what keeps a
    /// message from being consumed twice or lost between them.
    pub input_rx: Arc<tokio::sync::Mutex<mpsc::UnboundedReceiver<String>>>,
    /// The plan session this child was delegated (#1182), or `None` for a plain
    /// worker (#1185).
    ///
    /// Threaded here for #1186: the resume path never released a delegation, so
    /// a resumed child that finished left its parent locked out of `plan
    /// start`/`complete` until the stale window expired. `release_delegation`
    /// is guarded by identity, so passing a session that holds no delegation to
    /// this child is a no-op rather than a mistake.
    pub plan_session: Option<Uuid>,
    /// The tree this resumed child runs in, rebuilt from its record (#1206).
    ///
    /// `None` — the value this field had before #1206 — makes the settle a
    /// no-op, so every resumed child's tree stayed on disk forever and nothing
    /// told the parent. Built by [`super::worktree::SubagentWorktree::from_record`]
    /// from the recorded branch, path and base, and passed ONLY when the child
    /// actually runs in that tree: `resolve_child_dir` falls back to the
    /// caller's directory when the recorded tree is gone, and in that case the
    /// child is not in its tree and there is nothing to settle.
    ///
    /// `pub(crate)` rather than `pub` because [`SubagentWorktree`] is
    /// crate-private: `ResumeRun` is re-exported on the module surface, so a
    /// `pub` field of a `pub(crate)` type would be `private_interfaces` at
    /// `-D warnings`. Both the adapter that fills it and the loop that consumes
    /// it are in this crate, so nothing is lost.
    ///
    /// [`SubagentWorktree`]: super::worktree::SubagentWorktree
    pub(crate) worktree: Option<super::worktree::SubagentWorktree>,
    /// Where the harness should OBSERVE this round's work (#1205):
    /// `resolve_child_dir`'s result — the tree when it survives, the caller's
    /// directory otherwise. Never `std::env::current_dir()`: the daemon's cwd
    /// is a peer lane's checkout, and stamping its `head_sha` on this child's
    /// record would be a fabricated observation.
    pub evidence_cwd: Option<std::path::PathBuf>,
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
        plan_session,
        worktree,
        evidence_cwd,
    } = run;

    // #1080: the resumed round OWNS its status record, exactly as the spawn
    // task owns its own. Before this, `resume_agent` wrote no `WorkStatus` at
    // all — `grep -c WorkStatus resume.rs` was 0 — so a resumed child kept the
    // PREVIOUS round's `state: Completed` and its `output_full`, and every
    // disk-based surface (`task_output`, `tasks_list`, `status`) reported the
    // last round's report as this round's result. That is a silent wrong
    // answer, not a crash, and it is the class this re-read removes.
    //
    // Deliberately NOT invented when absent: a resume continues an agent that
    // already has a record, and one whose file was swept legitimately runs
    // without a disk mirror. A fabricated file would make the child visible to
    // every disk-based surface as a spawned agent it is not.
    let status = ChildStatus::Resumed {
        // Boxed: see `ChildStatus::Resumed` — the record is ~500 bytes and
        // inlining it tripped `clippy::large_enum_variant`.
        record: WorkStatus::read(&agent_id).map(Box::new),
    };

    // ── Hand over to the ONE run loop (#1204) ─────────────────────────────
    //
    // Everything that used to be here — the turn loop, the inline
    // `TurnExit::classify` matches, the park branch and the terminal write —
    // now lives in [`child_run::spawn_child_run`], the same code the spawn path
    // drives. That is the whole point of #1204: this loop was the second copy,
    // so every safety net added to the first one went missing here — a resumed
    // child's tool calls never stamped its status (#1204), it never released
    // its plan delegation (#1186), it parked in silence (#859) and a panic left
    // it `Running` forever (#1090).
    //
    // What stays HERE is only what is genuinely the resume path's: the record
    // re-read above, and the handle installed below.
    let handle = spawn_child_run(
        manager.clone(),
        ChildRunSpec {
            child_service,
            child_session_id: session_id,
            agent_id: agent_id.clone(),
            label: label.clone().unwrap_or_default(),
            // The two are present together or absent together (#1109). A
            // legacy entry with no recorded parent settles its own terminal
            // record instead of delivering.
            parent: parent_session_id.zip(label),
            prompt: full_prompt,
            model_override,
            cancel_token,
            input_rx,
            status,
            // A resume never CUTS a tree, but since #1206 it settles the one
            // its spawn cut: the handle is rebuilt from the record by the
            // adapter, and `None` still means "the child is not in its tree".
            worktree,
            evidence_cwd,
            plan_session,
        },
    );

    manager.set_join_handle(&agent_id, handle);
}
