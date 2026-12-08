//! The child agent RUN LOOP — everything a spawned sub-agent does after the
//! caller has been validated and the child's service has been built.
//!
//! # The seam (#1111)
//!
//! Spawning a child is two jobs with a hard line between them:
//!
//! * **Host** — parse the model's tool input, decide the grant, apply the
//!   plan-gate strip, build the child's tool registry and its engine.
//!   All of that needs the tool framework, so it lives one level up, in
//!   `subagent_host::spawn`.
//! * **Runtime (here)** — cut the durable status record, register the child in
//!   the roster BEFORE the task starts (#1082), run the prompt → wait → prompt
//!   loop, and settle every exit exactly once (#924, #1086, #1090).
//!
//! [`launch_child`] is the handoff. It takes a plain [`ChildLaunch`] — the
//! child's engine behind the [`runner::ChildRunner`] seam and values, no tool
//! types — so this module never names the tool framework. The engine type is
//! the one upward arrow the extraction keeps, and it crosses the seam through
//! the trait (#1118), never as a concrete name.
//!
//! Sub-agent progress is streamed to `~/.opencrabs/tmp/detached/<agent_id>.json`
//! so the main orchestrator can track status without session_search.

use super::manager::{SubAgent, SubAgentManager};
use super::record;
use super::runner::{ChildRunner, ChildTurn};
use super::worktree::SubagentWorktree;
use crate::brain::agent::error::AgentError;
use crate::brain::agent::service::work_status::{AgentGrant, WorkStatus};
use crate::utils::plan_files::release_delegation;
use futures::FutureExt;
use std::sync::Arc;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

/// How much of a sub-agent's output the pushed message carries. Enough to act
/// on, short of pasting a long transcript into the parent's context.
const PUSHED_OUTPUT_LIMIT: usize = 4000;

/// How much of a long report the DURABLE history record carries (#1024).
///
/// Split into head and tail on purpose: `truncate_output` keeps only the last
/// 4,000 chars, so a 36k review already loses its opening before it reaches the
/// transcript — the framing and the headline finding are exactly what a reader
/// needs first. The middle of a long report is its least valuable part.
const HISTORY_HEAD_CHARS: usize = 1500;
const HISTORY_TAIL_CHARS: usize = 2500;

/// Build the message a finished sub-agent injects into the session that
/// spawned it. Pure, so the framing is testable without spawning anything.
///
/// `outcome` is the output on success or the error on failure.
///
/// Public through the module's re-export (`subagent::completion_message`) so
/// boot recovery can rebuild the same message a live push would have sent
/// (#1109); the module itself stays crate-private.
pub fn completion_message(
    label: &str,
    agent_id: &str,
    outcome: std::result::Result<&str, &str>,
) -> crate::brain::agent::QueuedUserMessage {
    let (context_text, display_text, history_text) = match outcome {
        Ok(output) => {
            let full_report_hint = if output.chars().count() > PUSHED_OUTPUT_LIMIT {
                let path = crate::brain::agent::service::work_status::status_path(agent_id);
                format!(
                    "Preview truncated - the FULL untruncated report is persisted in {} \
                     (field output_full).\n",
                    path.display()
                )
            } else {
                String::new()
            };
            (
                format!(
                    "[System: the sub-agent you spawned has finished.\n\
                     Agent: {label} (id {agent_id})\n\
                     Status: completed\n\
                     Output:\n{}\n\n\
                     {full_report_hint}\
                     Report the result to the user and continue anything that was waiting on it. \
                     Do not re-spawn the agent — this IS its result.]",
                    truncate_output(output)
                ),
                format!("🤖 sub-agent finished: {label}"),
                durable_record(label, agent_id, "completed", &history_excerpt(output)),
            )
        }
        Err(error) => (
            format!(
                "[System: the sub-agent you spawned has failed.\n\
                 Agent: {label} (id {agent_id})\n\
                 Status: failed\n\
                 Error: {error}\n\n\
                 Report the failure to the user and decide what to do about it. Do not assume the \
                 work was completed.]"
            ),
            format!("🤖 sub-agent failed: {label}"),
            // A failure's reason is exactly what a later turn needs to avoid
            // re-running the same doomed work, so it is durable too.
            durable_record(label, agent_id, "failed", &history_excerpt(error)),
        ),
    };
    crate::brain::agent::QueuedUserMessage {
        context_text,
        display_text,
        origin: crate::brain::agent::PushOrigin::SubAgent,
        bg_meta: None,
        history_text: Some(history_text),
    }
}

/// Bound a report into the head+tail excerpt the durable record carries
/// (#1024). Pure, so the bound is testable without spawning anything.
///
/// A report short enough to fit the two windows is carried whole, with no
/// marker: a `…(truncated)` note on an untruncated text is its own small lie.
pub(crate) fn history_excerpt(output: &str) -> String {
    let total = output.chars().count();
    if total <= HISTORY_HEAD_CHARS + HISTORY_TAIL_CHARS {
        return output.to_string();
    }
    let head: String = output.chars().take(HISTORY_HEAD_CHARS).collect();
    let tail: String = output.chars().skip(total - HISTORY_TAIL_CHARS).collect();
    format!(
        "{head}\n…(truncated {omitted} chars)…\n{tail}",
        omitted = total - HISTORY_HEAD_CHARS - HISTORY_TAIL_CHARS
    )
}

/// The durable record a finished sub-agent leaves in the parent's transcript
/// (#1024).
///
/// `completion_message` builds two strings and history used to keep only the
/// tag, so a compaction erased the result from the parent's view while it sat
/// intact on disk — and the parent then reported the work as failed. This is
/// what persists instead: enough to act on, plus where the rest lives and how
/// long that pointer stays valid, so a reader who finds the path gone knows
/// why rather than concluding nothing was ever produced.
fn durable_record(label: &str, agent_id: &str, state: &str, detail: &str) -> String {
    let path = crate::brain::agent::service::work_status::status_path(agent_id);
    let days = crate::config::Config::current()
        .agent
        .tool_output_retention_days();
    // A pointer that expires in silence is the same lie one layer down, so the
    // window is printed rather than implied.
    let retention = if days == 0 {
        "kept until removed by hand".to_string()
    } else {
        format!("retained {days} day(s)")
    };
    let tag = if state == "failed" {
        "🤖 sub-agent failed"
    } else {
        "🤖 sub-agent finished"
    };
    format!(
        "{tag}: {label}\n\
         agent id: {agent_id}\n\
         status: {state}\n\
         full report: {} (field finish.output_full), {retention}\n\
         {detail}",
        path.display()
    )
}

/// Keep the tail of a long output: the conclusion matters more than the
/// opening, same as the detached-command completion path.
fn truncate_output(output: &str) -> String {
    if output.chars().count() <= PUSHED_OUTPUT_LIMIT {
        return output.to_string();
    }
    let skip = output.chars().count() - PUSHED_OUTPUT_LIMIT;
    let tail: String = output.chars().skip(skip).collect();
    format!("…(truncated)\n{tail}")
}

/// Deliver a finished sub-agent's outcome to the session that spawned it.
pub(crate) fn push_result(
    parent_session_id: uuid::Uuid,
    label: &str,
    agent_id: &str,
    outcome: std::result::Result<&str, &str>,
) {
    use crate::brain::agent::service::session_routes::{Delivery, deliver_to_session};

    let msg = completion_message(label, agent_id, outcome);
    // interrupt=true (fork #13): a sub-agent completion is the parent's own
    // awaited work — it must reach the parent even mid-turn, exactly as
    // before the gate existed.
    match deliver_to_session(parent_session_id, msg, true) {
        Delivery::Delivered => {
            tracing::info!(
                "Sub-agent {agent_id} reported its result to session {parent_session_id}"
            );
        }
        Delivery::Parked => {
            // Not lost: it leaves when the owning channel claims the session.
            tracing::info!(
                "Sub-agent {agent_id}'s result is parked for session {parent_session_id} until \
                 its channel claims it"
            );
        }
        Delivery::NoRoute => {
            // The parent is waiting on this either way, so say so rather than
            // returning quietly.
            tracing::warn!(
                "Sub-agent {agent_id}'s result had nowhere to go for session \
                 {parent_session_id}; the parent will not hear about it"
            );
        }
        Delivery::RefusedInFlight { redirected_to } => {
            // Unreachable by construction: interrupt=true is passed above and
            // the fork #13 gate refuses only when interrupt is unset. Arm kept
            // explicit so a future call-site change cannot drop the outcome
            // silently (port seam: upstream's match has no catch-all).
            tracing::warn!(
                "Sub-agent {agent_id}'s result was refused by the interrupt gate \
                 for session {parent_session_id} (redirected to {redirected_to:?}); the \
                 parent will not hear about it"
            );
        }
        Delivery::Redirected { to } => {
            // The parent was replaced on its channel while the sub-agent ran
            // (fork #17), so the result was REDIRECTED to the session that
            // owns the channel now (fork #19) — delivered, not dropped.
            tracing::info!(
                "Sub-agent {agent_id}'s result was redirected from session \
                 {parent_session_id} to session {to}, which now owns its channel"
            );
        }
    }
}

/// Build the message a sub-agent injects when it cannot proceed without its
/// parent (#859). Pure, so the framing is testable without spawning anything.
///
/// Deliberately shaped NOT to read like `completion_message`: a parent that
/// mistakes a blocker for a result will report half-finished work to the user.
/// The closing line therefore says what is due and — just as importantly —
/// that nothing is due this second, so a parent mid-turn can finish its
/// thought instead of dropping everything.
/// `parked` says which of the two situations this is, because the WORDING
/// differs — a parked child will wait, a finished turn will not (#984). The
/// verb does not differ any more: `tell` reaches both, so the message names it
/// either way and never sends a parent at a tool that refuses.
pub(crate) fn attention_message(
    label: &str,
    agent_id: &str,
    kind: &str,
    text: &str,
    parked: bool,
) -> crate::brain::agent::QueuedUserMessage {
    let what = match kind {
        "question" => "has a question it cannot answer on its own",
        "blocker" => "is blocked and cannot continue",
        _ => "wants your attention",
    };
    let display = match kind {
        "question" => format!("❓ sub-agent asked: {label}"),
        "blocker" => format!("⛔ sub-agent blocked: {label}"),
        _ => format!("🔔 sub-agent needs you: {label}"),
    };
    let next_move = if parked {
        format!(
            "Nothing is blocked on you reading this now — it is parked, not finished, and will \
             wait. When you get to it, answer with `tell {agent_id}` (it resumes from where it \
             stopped) or read its record with `status {agent_id}`. Do not report its work as \
             done: it has not finished."
        )
    } else {
        format!(
            "Nothing is blocked on you reading this now. It ended its turn to tell you, so it \
             is no longer running: continue it with `tell {agent_id}` (same context, no \
             re-brief) or read its record with `status {agent_id}`. Do not report its work as \
             done: it has not finished."
        )
    };
    let context_text = format!(
        "[System: the sub-agent you spawned needs your input.\n\
         Agent: {label} (id {agent_id})\n\
         Status: {kind} — {what}\n\
         It said:\n{text}\n\n\
         {next_move}]"
    );
    crate::brain::agent::QueuedUserMessage {
        context_text,
        display_text: display,
        origin: crate::brain::agent::PushOrigin::SubAgent,
        bg_meta: None,
        // #1024: an attention message is not a result — the child has not
        // finished, so the display tag IS the honest durable record. The
        // parent's next move is named in `context_text` either way.
        history_text: None,
    }
}

/// Tell a parent that its sub-agent cannot proceed without it (#859).
///
/// `interrupt = true` matches [`push_result`] and `session_notify` (#393), and
/// it is the load-bearing choice here. The fork #13 mid-turn gate refuses a
/// non-interrupt push while the target is mid-turn — and a parent that spawned
/// a child and kept working is mid-turn in the normal case, so the gate would
/// swallow exactly the message this exists to deliver, leaving the child
/// parked in silence. The message is framed as a `[System: …]` block that says
/// outright nothing is due this second, which is what keeps an interrupt from
/// derailing the turn it lands in.
pub(crate) fn push_attention(
    parent_session_id: uuid::Uuid,
    label: &str,
    agent_id: &str,
    kind: &str,
    text: &str,
    parked: bool,
) {
    use crate::brain::agent::service::session_routes::{Delivery, deliver_to_session};

    let msg = attention_message(label, agent_id, kind, text, parked);
    match deliver_to_session(parent_session_id, msg, true) {
        Delivery::Delivered => tracing::info!(
            "Sub-agent {agent_id} reported a {kind}; session {parent_session_id} was told"
        ),
        Delivery::Parked => tracing::info!(
            "Sub-agent {agent_id}'s {kind} is parked for session {parent_session_id} until its \
             channel claims it"
        ),
        Delivery::NoRoute => tracing::warn!(
            "Sub-agent {agent_id} reported a {kind} but session {parent_session_id} has no \
             route; its ledger entry is the only record"
        ),
        Delivery::RefusedInFlight { redirected_to } => tracing::warn!(
            "Sub-agent {agent_id}'s {kind} was refused by the interrupt gate for session \
             {parent_session_id} (redirected to {redirected_to:?}); the parent will not hear \
             about it"
        ),
        Delivery::Redirected { to } => tracing::info!(
            "Sub-agent {agent_id}'s {kind} was redirected from session {parent_session_id} to \
             session {to}, which now owns its channel"
        ),
    }
}

/// Whether a cancelled token means the PARENT stopped this child, as opposed to
/// the daemon going down under it (#924).
///
/// A `CancellationToken` cannot tell the two apart on its own: the stop path
/// cancels the token and so does the shutdown path, and from inside the child
/// they look identical. `shutdown::is_shutting_down()` is the only thing that
/// separates them, and getting it wrong is expensive in both directions —
/// reporting a stop as a failure tells the parent its own decision crashed,
/// while reporting a shutdown as a deliberate stop marks `Cancelled` a child
/// that was really interrupted mid-work, which is precisely the state
/// `reconcile` exists to record.
pub(crate) fn is_deliberate_stop(token: &CancellationToken) -> bool {
    // A read of the ONE classifier (#1164), never a second spelling of the
    // same three-way question: `resume.rs` used to answer it on its own and
    // got the shutdown case wrong, which is how a cut-off child came to be
    // recorded `Failed`.
    matches!(
        super::exit::TurnExit::classify(token),
        super::exit::TurnExit::Stopped
    )
}

/// The live-child cap for this spawn (#1084): `[agent] max_live_subagents`,
/// clamped to at least 1 exactly as `[agent] max_concurrent` is at its own
/// read site (`(config.agent.max_concurrent as usize).max(1)`).
///
/// Read through `Config::current()` — the process-wide mirror the config
/// watcher refreshes, so a `max_live_subagents` edit applies without a restart
/// and the check costs an `Arc` clone instead of a parse. `0` therefore means
/// ONE, not "unlimited": a silent lockout of all spawning is a worse failure
/// than a floor, and "unlimited" is the defect this key exists to close.
pub(crate) fn live_cap() -> usize {
    (crate::config::Config::current().agent.max_live_subagents as usize).max(1)
}

/// The refusal a parent gets when it is at its live-child cap (#1084).
///
/// `live` is the occupancy the admission check measured: children in a live
/// state plus any spawn already admitted in the same parallel batch and not yet
/// registered. That is what is holding the slots, so it is what the message
/// reports — understating it would read as a cap that fires for no reason.
///
/// Pure, so the three things the message must carry — the cap, the CURRENT
/// live count, and the verbs that free a slot — are testable without a
/// manager, a session or a provider. It names the next verb the caller should
/// use, matching the house style for a refusal that has an obvious remedy
/// (`cancel`'s "already finished — nothing to cancel", and this file's own
/// "refused: … nesting permissions").
///
/// It says "No child was created" on purpose: a refusal must cost nothing, and
/// the caller has to be able to trust that.
pub fn live_cap_refusal(cap: usize, live: usize) -> String {
    format!(
        "refused: this session already has {live} live sub-agent(s), at the \
         [agent] max_live_subagents cap of {cap}. No child was created, no session and no \
         worktree. Free a slot first: `cancel <id>` ends a child you no longer need — a \
         child that is Completed, Failed or Cancelled holds no slot, only Running and \
         AwaitingInput do. \
         Then spawn again, or do this piece of the work yourself."
    )
}

/// The failure text a PANICKED child records (#1090).
///
/// Pure, so the wording — which is the whole of what the parent reads about a
/// panic — is testable without spawning anything. It names the transcript
/// because that is what survives a panic: the child's session and its messages
/// outlive the task, so the parent can read exactly how far the work got
/// instead of only learning that something broke.
pub(crate) fn panic_failure_message(detail: &str) -> String {
    let detail = detail.trim();
    if detail.is_empty() {
        "the child panicked mid-run; its transcript is preserved in the session store — read \
         it with status before deciding whether to continue it with tell"
            .to_string()
    } else {
        format!(
            "the child panicked mid-run: {detail}; its transcript is preserved in the session \
             store — read it with status before deciding whether to continue it with tell"
        )
    }
}

/// The readable part of a panic payload (#1090).
///
/// A panic payload is `&'static str` for a literal `panic!("…")` and `String`
/// for a formatted one — which covers every `expect`/`unwrap` message in this
/// file, including the `.expect("status file")` inside the child body. Anything
/// else yields the empty string so the caller falls back to the generic
/// wording: a `{:?}` dump of an opaque payload would be noise in the parent's
/// context, not information.
pub(crate) fn panic_payload_detail(payload: &(dyn std::any::Any + Send)) -> String {
    if let Some(s) = payload.downcast_ref::<&'static str>() {
        (*s).to_string()
    } else if let Some(s) = payload.downcast_ref::<String>() {
        s.clone()
    } else {
        String::new()
    }
}

/// Settle a child whose task PANICKED, so it stops reading `Running` forever
/// (#1090).
///
/// A panic unwinds past the exit block that writes the terminal record, so
/// before this BOTH the in-memory roster entry and the durable `WorkStatus`
/// file stayed `Running`: `status` waited to its deadline, `tasks_list`
/// listed a child that could never move, and `tell` refused it because
/// its precondition is a terminal state. The child was unreachable by every
/// verb its parent had, and the parent was never told.
///
/// The two surfaces are settled INDEPENDENTLY, because they can disagree: the
/// exit block writes the status file and the roster as separate steps, so a
/// panic between them leaves one terminal and the other `Running`. Each is
/// therefore gated on its own "still unfinished" check — the same discipline
/// the shutdown drain applies when it marks an in-flight child `Interrupted`
/// (#1086), and the same one `mark_completed`/`mark_failed` apply to the
/// roster. Overwriting a terminal record would replace a true outcome with a
/// false one, and for an unwatched child would push a second, contradictory
/// result to the parent.
///
/// Returns whether anything was settled — the seam the tests pin.
///
/// `parent_session_id` is an `Option` because the resume path can legitimately
/// have no parent recorded (#1080: a legacy entry predating the field). Such a
/// child still settles its own durable record and roster — the whole point of
/// the guard — but has nobody to push to, so the push is skipped rather than
/// addressed to a fabricated session.
pub(crate) fn settle_panicked_child(
    manager: &SubAgentManager,
    agent_id: &str,
    label: &str,
    parent_session_id: Option<uuid::Uuid>,
    cancelled: bool,
    payload: &(dyn std::any::Any + Send),
) -> bool {
    if cancelled {
        // A stop is not a failure (#924), even when the child panics on its
        // way out: record the outcome the parent asked for, not a fault it did
        // not cause. Nothing is pushed — the exit block's own rule.
        return settle_cancelled_panic(agent_id);
    }
    let message = panic_failure_message(&panic_payload_detail(payload));
    tracing::error!(
        target: "subagent",
        "Sub-agent {agent_id} panicked mid-run; recording it so it stops reading as Running: \
         {message}"
    );

    let mut settled = false;

    // 1. The DURABLE record, only when it is not already terminal. This is
    //    what every disk-based surface reads (`task_output`, `tasks_list`,
    //    `status`). The gate and the write both live in the single writer
    //    module (#862 step 10); its `bool` is what `settled` reports.
    if record::mark_failed_on_disk_if_unfinished(agent_id, &message) {
        settled = true;
    }

    // 2. The roster, then 3. the parent. `mark_failed_if_unfinished` does the
    //    terminal check and the transition under ONE lock, so a completion
    //    racing this cannot be clobbered in between.
    if let Some(should_push) = manager.mark_failed_if_unfinished(agent_id, message.clone()) {
        settled = true;
        if should_push && let Some(parent_session_id) = parent_session_id {
            push_result(parent_session_id, label, agent_id, Err(&message));
        }
    }

    settled
}

/// The `Cancelled` half of [`settle_panicked_child`]: a child the parent
/// stopped, which then panicked on its way out. Settles the file only — the
/// roster was already moved by `manager.cancel()`, and a stop pushes nothing.
fn settle_cancelled_panic(agent_id: &str) -> bool {
    // Disk only, and only when unfinished: the roster was already moved by
    // `manager.cancel()`, and this helper is called without a manager handle.
    // The write lives in the single writer module (#862 step 10).
    record::mark_cancelled_on_disk_if_unfinished(agent_id)
}

/// Everything the child's run loop needs that the HOST half resolved.
///
/// Deliberately plain: the child's engine behind the [`ChildRunner`] seam, the
/// identities, the resolved grant, and the pieces the exit block settles with.
/// No tool type appears here — that is the whole point of the seam (#1111).
pub struct ChildLaunch {
    /// The child's engine, built by the host half with its own tool registry
    /// and handed over behind the runner seam (#1118).
    pub child_service: Arc<dyn ChildRunner>,
    /// The child's own session id.
    pub child_session_id: uuid::Uuid,
    /// The spawning session — the delivery target for results and attention.
    pub parent_session_id: uuid::Uuid,
    /// Human label, used in pushes and the status record.
    pub label: String,
    /// The caller's own words (not the preamble-stacked prompt).
    pub task: String,
    /// The full prompt actually delivered to the child.
    pub full_prompt: String,
    /// The resolved capability grant, persisted with the status record.
    pub grant: AgentGrant,
    /// The child's private checkout, if one was cut.
    pub worktree: Option<SubagentWorktree>,
    /// Provider-specific model override for the child's turns.
    pub model_override: Option<String>,
    /// The agent id the host half already minted and returned to the caller.
    pub agent_id: String,
    /// The plan session this child was delegated (#1182), or `None` for a plain
    /// worker (#1185).
    ///
    /// The run loop needs it to RELEASE the delegation when the child exits.
    /// The lease used to end only when the owner's stale reclaim fired, so a
    /// child that finished in seconds left its parent locked out of `plan
    /// start`/`complete` for the whole stale window. A plain `Option<Uuid>`:
    /// no tool type crosses the seam (#1118).
    pub plan_session: Option<uuid::Uuid>,
    /// Cancel token shared with the roster entry.
    pub cancel_token: CancellationToken,
    /// The input channel the roster entry will expose.
    pub input_tx: mpsc::UnboundedSender<String>,
    /// Receiver half, handed to the run loop.
    ///
    /// Behind a lock because TWO places drain it (#1121): the parked branch
    /// below, and the child engine's message-queue callback, which is what
    /// lets `tell` reach a child that is still mid-round. One receiver,
    /// one lock, so a message is never consumed by both or lost between them.
    pub input_rx: Arc<tokio::sync::Mutex<mpsc::UnboundedReceiver<String>>>,
}

/// Register the child, start its run loop, and install the join handle.
///
/// Returns `Err` only when the durable status record cannot be created — the
/// one step here that can fail. Everything after it is infallible, so a failed
/// call leaves no phantom `Running` entry behind: nothing has been registered
/// yet.
pub fn launch_child(manager: Arc<SubAgentManager>, launch: ChildLaunch) -> Result<(), String> {
    let ChildLaunch {
        child_service,
        child_session_id,
        parent_session_id,
        label,
        task,
        full_prompt,
        grant,
        worktree,
        model_override,
        agent_id,
        plan_session,
        cancel_token,
        input_tx,
        input_rx,
    } = launch;

    let parent_session_for_status = parent_session_id.to_string();
    // The grant is recorded HERE, not only in the in-memory agent (#852):
    // a resumed agent is rebuilt from this file, so a grant that lived
    // only in the map would come back as whatever the rebuild assumed —
    // and a read-only child restored writable is indistinguishable from a
    // normal resume. `grant` was resolved once, by the host half, above the
    // registry build, so the two can never disagree (#1079).
    let mut status = WorkStatus::new_agent(
        &agent_id,
        &label,
        &child_session_id.to_string(),
        &full_prompt,
        Some(&parent_session_for_status),
        Some(&grant),
    )
    .map_err(|e| format!("Failed to create status file: {e}"))?;
    // #960: record the tree the child was actually given. The branch and
    // path were derived at spawn and thrown away, so the only way a parent
    // could find a child's work in progress was to guess the naming scheme.
    // Written from the SAME `SubagentWorktree` the child's working
    // directory comes from, never from a second format string.
    if let Some(tree) = worktree.as_ref()
        && let Err(e) = status.record_worktree(&tree.branch, &tree.path)
    {
        tracing::warn!("Failed to record worktree on status: {e}");
    }

    // Spawn background task with input loop
    let cancel_clone = cancel_token.clone();
    // The task gets its own handle; the one the caller passed in stays alive
    // for `set_join_handle` below. Cloning from the parameter instead of
    // shadowing it is what keeps that tail legal.
    let task_manager = manager.clone();
    let agent_id_clone = agent_id.clone();
    let worktree_for_cleanup = worktree.clone();
    let prompt_clone = full_prompt;
    let label_clone = label.clone();
    // #1121: `input_rx` is an `Arc<Mutex<_>>` now — shared with the child
    // engine's queue callback — so the binding above needs no `mut`, and the
    // task below moves the Arc (not the receiver) into its closure.
    // `parent_session_id` was captured above the status-file write (#110).

    // Register BEFORE the task is spawned (#1082). Under a multi-threaded
    // runtime the task can start — and fail — before control returns here,
    // and `insert` used to run ~296 lines after `tokio::spawn`, so a child
    // that failed in that window was never registered: `mark_failed` found
    // no entry, returned `false` (so no push reached the parent), and the
    // insert that followed then re-added the agent as `Running` forever.
    // `status` and `tasks_list` all read this map, so
    // such a child was both unreachable and silent.
    //
    // Every field below is ALREADY known at this point — the grant flags
    // are resolved above, the cancel token and input sender were built with
    // them, and the worktree was cut before the child was built — so the
    // early record carries the REAL values and lacks only the handle. That
    // is why this is one early insert rather than a dummy placeholder
    // patched afterwards: nothing needs filling in later except
    // `join_handle`. The only statements between here and the returned
    // `Ok(...)` are infallible, so no early return can leave a phantom
    // `Running` entry behind.
    manager.insert(SubAgent {
        // The CALLER's grant, not the Editing-parent strip (#1079). The
        // strip is re-derived from plan state on every registry build, so a
        // child whose parent has left Editing since spawn legitimately
        // regains write access; freezing it here would lock the child out
        // for life. `plan_review` rides along so the re-derivation knows
        // about the one typed exception.
        read_only: grant.read_only,
        include_brain: grant.include_brain,
        allow_nested: grant.allow_nested,
        plan_review: grant.plan_review,
        cancel_token,
        join_handle: None,
        input_tx: Some(input_tx),
        // #960: the caller's own words, not the preamble-stacked copy —
        // a parent reading this back is checking the result against the
        // ask, and the preambles are our text, not theirs.
        task,
        // #960: same values the status file carries, so a live read and a
        // rehydrated read answer identically.
        worktree_branch: worktree.as_ref().map(|w| w.branch.clone()),
        worktree_path: worktree.as_ref().map(|w| w.path.display().to_string()),
        ..SubAgent::new(
            agent_id.clone(),
            label.clone(),
            child_session_id,
            parent_session_id,
        )
    });

    // Guard state for #1090, cloned BEFORE the body takes the originals.
    // The body's exit block is the only place a child settles, and a panic
    // anywhere inside unwinds straight past it, so something has to settle
    // the child after the unwind. Cloning here is cheaper than threading
    // the values back out of a body that may never return.
    let guard_manager = manager.clone();
    let guard_agent_id = agent_id_clone.clone();
    let guard_label = label_clone.clone();
    let guard_cancel = cancel_clone.clone();
    // #1185: the plan this child may hold, so the PANIC guard below can release
    // it too. A child that panics never reaches the exit block's release, and
    // leaving the owner locked out for the stale window after a crash is the
    // same defect by another route.
    let guard_plan_session = plan_session;

    let handle = tokio::spawn(async move {
        // Catch an unwind around the WHOLE body (#1090). `catch_unwind` on
        // a future is the least machinery that fits: it needs no second
        // task, no supervisor and no `take_join_handle` (whose only
        // production caller is the shutdown drain), and it keeps the
        // terminal write inside the same task that owns the child. The
        // alternative — a supervisor awaiting the `JoinHandle` and
        // inspecting `JoinError::is_panic()` — would mean a second owner
        // for a handle the manager already stores, so the two would race
        // for it.
        //
        // `AssertUnwindSafe` is sound here because the guard does not
        // trust any captured state after a panic: it re-reads the status
        // file and takes the manager lock afresh, and every value it uses
        // (`manager`, `agent_id`, `label`, `parent_session_id`,
        // `cancel_token`) is an independent clone made above.
        let outcome = std::panic::AssertUnwindSafe(async move {
        tracing::info!("Sub-agent {} starting: {}", agent_id_clone, prompt_clone);

        // Transition to Running state.
        let mut status = WorkStatus::read(&agent_id_clone).unwrap_or_else(|| {
            WorkStatus::new_agent(
                &agent_id_clone,
                &label_clone,
                &child_session_id.to_string(),
                &prompt_clone,
                Some(&parent_session_for_status),
                Some(&grant),
            )
            .expect("status file")
        });
        // The record is already `Pending` (freshly written above) or was read
        // back from disk; `record::mark_running` re-reads it, skips a terminal
        // record, and moves the roster too — a no-op there, since the early
        // `manager.insert` already put the entry in `Running`.
        record::mark_running(&task_manager, &agent_id_clone);

        let mut current_prompt = prompt_clone;
        let mut iteration: usize = 0;
        let total_tool_count = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));

        // Run prompt → wait for input → run again loop.
        //
        // The loop yields an OUTCOME rather than a bare string (#924): a
        // child can now end because it finished, because it failed, or
        // because its parent stopped it, and those three must not be
        // collapsed into one exit path. Collapsing them is exactly the bug
        // — a cancelled child fell through to `mark_completed` and pushed
        // a "finished" result to the parent that had just stopped it.
        let outcome: std::result::Result<String, AgentError> = loop {
            iteration += 1;
            let agent_id_for_progress = agent_id_clone.clone();
            let tool_count_counter = total_tool_count.clone();
            let progress_cb = std::sync::Arc::new(
                move |_sid: uuid::Uuid, event: crate::brain::agent::ProgressEvent| {
                    if let crate::brain::agent::ProgressEvent::ToolStarted { tool_name, .. } =
                        event
                        && let Some(mut st) = WorkStatus::read(&agent_id_for_progress)
                    {
                        let count = tool_count_counter
                            .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
                            + 1;
                        let _ = st.update_progress_tool_count(
                            iteration,
                            count,
                            Some(tool_name),
                            None,
                        );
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
                    Some(progress_cb),
                )
                .await;

            match result {
                Ok(response) => {
                    // Extract a short summary of what the agent did this turn.
                    let summary = if response.stop_reason_is_tool_use {
                        "tool call(s) completed".to_string()
                    } else {
                        response.content.chars().take(120).collect::<String>()
                    };

                    // The reload that #187 D2 needed here now happens inside
                    // `update_progress` itself: the merge is the callee's job,
                    // so no call site can forget it (#862 step 10).
                    status
                        .update_progress(iteration, None, Some(summary))
                        .unwrap_or_else(|e| tracing::warn!("status write failed: {e}"));

                    task_manager.update_output(&agent_id_clone, response.content.clone());
                    // Natural completion (#1184): the internal tool loop
                    // only returns with a pending tool call when the round
                    // is genuinely gated (approval prompt or iteration
                    // cap). Any other stop reason means the model finished
                    // its answer — completing here delivers the result to
                    // the parent instead of parking the agent as
                    // phantom-"Running" forever. Interactive follow-ups
                    // remain available via `tell`, which starts
                    // Completed agents.
                    if !response.stop_reason_is_tool_use {
                        tracing::info!(
                            "Sub-agent {} round {} complete naturally, delivering result",
                            agent_id_clone,
                            iteration
                        );
                        break Ok(response.content);
                    }
                    // Genuinely gated (pending approval / cap): park so
                    // status can observe round-boundary progress and
                    // the parent can nudge with input. The status file
                    // parks too (#1183): a parked agent reading
                    // `state: "Running"` with `completed_at: null` misled
                    // every consumer into waiting on finished work.
                    record::mark_awaiting_input(&task_manager, &agent_id_clone);
                    tracing::info!(
                        "Sub-agent {} round {} complete, waiting for input",
                        agent_id_clone,
                        iteration
                    );

                    // #859: the child is now parked, and before this it
                    // parked in total silence — nothing told the parent,
                    // so an agent waiting on an approval or a decision
                    // looked identical to one still working, and the
                    // parent either waited forever or reported its work
                    // unfinished. Throttled like every other attention
                    // push: a child that re-parks each round has one
                    // question, not one per round.
                    if task_manager.attention_allowed(&agent_id_clone) {
                        push_attention(
                            parent_session_id,
                            &label_clone,
                            &agent_id_clone,
                            "question",
                            &response.content.chars().take(600).collect::<String>(),
                            true,
                        );
                    }

                    // Wait for follow-up input or shutdown.
                    //
                    // The lock is held for the whole select (#1121): the child
                    // engine's message-queue callback drains the SAME receiver
                    // between tool iterations, so the two must not be inside
                    // `recv` at once. Holding the guard across the select also
                    // means a message can never be swallowed by a cancel that
                    // fires at the same moment — either the recv arm wins and
                    // the guard drops with the message, or the cancel arm wins
                    // and the guard drops with nothing taken.
                    let next = {
                        let mut rx = input_rx.lock().await;
                        tokio::select! {
                            msg = rx.recv() => msg,
                            _ = cancel_clone.cancelled() => {
                                tracing::info!("Sub-agent {} cancelled while waiting for input", agent_id_clone);
                                None
                            }
                        }
                    };

                    match next {
                        Some(text) => {
                            record::mark_running(&task_manager, &agent_id_clone);
                            tracing::info!(
                                "Sub-agent {} received follow-up input",
                                agent_id_clone
                            );
                            current_prompt = text;
                        }
                        // The select's cancel arm fires on a deliberate
                        // stop AND on daemon shutdown; `is_deliberate_stop`
                        // is what tells them apart at the exit block.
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
                            break Ok(response.content);
                        }
                    }
                }
                Err(e) => {
                    // The reporting moves to the exit block, which every
                    // outcome now shares. `break` rather than `return` is
                    // what lets it run at all: the old `return` here
                    // skipped the worktree settle below, so a failed
                    // child's isolation tree was never cleaned up (#924).
                    tracing::error!("Sub-agent {} failed: {}", agent_id_clone, e);
                    break Err(e);
                }
            }
        };

        // Every exit settles here, in ONE block (#924). Before this, the
        // cancelled path fell through to `mark_completed` and pushed a
        // "finished" result to the parent that had just stopped it, and the
        // failure path `return`ed early, skipping the worktree settle
        // entirely.
        // THREE ways a round can end, and the classifier is the only place
        // that decides which (#1164). Both arms of `outcome` are covered and
        // they have to be: the parked branch breaks `Ok` (the round's content,
        // so the parent can read it) and the tool-loop branch breaks
        // `Err(Cancelled)`. Only the second looks like a cancellation, and
        // recording the first as `Completed` marks a cut-off child finished AND
        // pushes its half-finished round to a parent that is itself going down.
        //
        // The token check is what keeps a genuine completion safe: a child that
        // finished its round naturally during a shutdown has an uncancelled
        // token, so its `Completed` record and its result both stand.
        //
        // `spawn.rs` had all three arms before #1164; `resume.rs` had two and
        // is now driven by the same classifier, so the two loops cannot
        // disagree about what a shutdown kill leaves on disk.
        let exit = super::exit::TurnExit::classify(&cancel_clone);

        // #1185: the delegation dies with the CHILD, not with the stale window.
        //
        // A delegation is a lease on the owner's checklist for as long as the
        // child is working. It was SET at spawn and — before this — cleared
        // only by the owner's stale reclaim, so a child that finished in eight
        // seconds kept its parent locked out of `plan start`/`complete` for the
        // full `[agent] plan_delegation_stale_secs` window (900s default).
        //
        // ONE release here, above the `match`, rather than four copies in the
        // arms: every exit below this line — completed, failed, stopped, cut
        // off — means the child is no longer working, and in all of them the
        // owner must get the plan back. `release_delegation` itself is guarded
        // by identity (it clears only a delegation still naming THIS child) and
        // skips `last_reclaim`, so a clean finish is not recorded as a reclaim.
        if let Some(plan_sid) = plan_session {
            let reason = match exit {
                super::exit::TurnExit::Stopped => "stopped by its parent",
                super::exit::TurnExit::CutOff => "cut off by daemon shutdown",
                super::exit::TurnExit::NotCancelled => match &outcome {
                    Ok(_) => "completed",
                    Err(_) => "failed",
                },
            };
            release_delegation(plan_sid, child_session_id, reason).await;
        }

        // Return the tree, unless the child left work in it. A tree with
        // a commit or an uncommitted edit survives: discarding a child's
        // work silently would be worse than the collisions the isolation
        // exists to prevent. Settle this BEFORE reporting, so a kept tree
        // is named in the result the parent reads rather than only in the
        // log, where nobody would find it.
        let settle_worktree = |outcome: String| -> String {
            match &worktree_for_cleanup {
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
            super::exit::TurnExit::Stopped => {
                // A stop is the parent's decision, not a failure. Record it as
                // `Cancelled` and push NOTHING: the parent asked for this and
                // is not waiting on a report, so a completion here would be a
                // message about work it deliberately abandoned. `status`
                // waiters are already released by `manager.cancel()`, which
                // the stop path called before this.
                tracing::info!(
                    "Sub-agent {} stopped deliberately by its parent",
                    agent_id_clone
                );
                record::mark_cancelled(&task_manager, &agent_id_clone);
                // The tree still settles: a stop is not a licence to throw away
                // uncommitted work, so a dirty tree survives. The notice is
                // logged rather than pushed, because silence is the point.
                let notice = settle_worktree(String::new());
                if !notice.is_empty() {
                    tracing::info!(
                        "Sub-agent {} stopped; worktree {}",
                        agent_id_clone,
                        notice.trim()
                    );
                }
            }
            super::exit::TurnExit::CutOff => {
                // The process is going down under this child (#1086). Record
                // the truth — `Interrupted`, the state boot recovery writes for
                // exactly this situation — and deliver NOTHING: the parent is
                // exiting with us, and a completion here would hand it a
                // half-finished round as though the child had chosen to stop.
                //
                // This arm is reached on EITHER shape of `outcome`, which is
                // why the classification is taken from the token rather than
                // from the result: the parked path breaks `Ok` on a cancel, and
                // matching on the outcome first would mark a cut-off child
                // `Completed`.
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
                // shared with the resume loop (#1164). Two copies of this
                // sequence is two chances to write the wrong state, and the
                // state is what the next boot's revive reads.
                record::mark_interrupted_and_report(
                    &task_manager,
                    &agent_id_clone,
                    Some(&status),
                )
                .await;
            }

            super::exit::TurnExit::NotCancelled => {
                match outcome {
                    Ok(output) => {
                        let output = settle_worktree(output);
                        // #147: persist the COMPLETE output — the 200-char stub
                        // lost every full report to restarts/compaction, and
                        // nothing in production ever read the summary's content.
                        // `complete_and_deliver` owns BOTH the roster transition
                        // and the disk terminal write (via
                        // `record::mark_completed_on_disk`), plus the push decision
                        // — one writer, no pair to keep in step here.
                        task_manager.complete_and_deliver(
                            &agent_id_clone,
                            output,
                            parent_session_id,
                            &label_clone,
                        );
                    }
                    Err(e) => {
                        // A dropped write here loses the record of a failure
                        // that already happened, and leaves the file reading
                        // `Running` forever. Proceed either way, but say so.
                        if record::mark_failed(&task_manager, &agent_id_clone, e.to_string()) {
                            push_result(
                                parent_session_id,
                                &label_clone,
                                &agent_id_clone,
                                Err(&e.to_string()),
                            );
                        }
                    }
                }
            }
        }
        })
        // The unwind guard (#1090). `catch_unwind` on the future is the
        // least machinery that fits: no second task, no supervisor, and
        // no second owner for the `JoinHandle` the manager already holds.
        // `AssertUnwindSafe` is sound because nothing captured is trusted
        // after a panic — the guard re-reads the status file and takes the
        // manager lock afresh, and the only values it touches are clones
        // made outside the body.
        .catch_unwind()
        .await;

        if let Err(payload) = outcome {
            // The body's exit block never ran, so the child is still
            // `Running` everywhere and nothing will ever move it. Settle
            // it, then tell the parent — a silent wedge is the defect.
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
                Some(parent_session_id),
                is_deliberate_stop(&guard_cancel),
                payload.as_ref(),
            );
            // #1185: the exit block's release was skipped with it. Same guarded
            // helper, so a delegation already reclaimed — or held by somebody
            // else — is left alone.
            if let Some(plan_sid) = guard_plan_session {
                release_delegation(plan_sid, child_session_id, "panicked").await;
            }
        }
    });

    // Install the handle on the entry registered before the spawn (#1082).
    // The entry already exists, so the task may already have run and
    // marked this agent terminal by the time control reaches here;
    // `set_join_handle` only fills the handle slot and leaves the state
    // alone, so a fast failure is not overwritten back to `Running`.
    manager.set_join_handle(&agent_id, handle);

    Ok(())
}
