//! The SPAWN adapter (#1111): everything a spawned child's path does before and
//! after the run loop.
//!
//! Spawning is two jobs with a hard line between them:
//!
//! * **Host** — parse the model's tool input, decide the grant, apply the
//!   plan-gate strip, build the child's registry and engine. Needs the tool
//!   framework, so it lives one level up, in `subagent_host::spawn`.
//! * **Runtime (here)** — cut the durable status record, register the child in
//!   the roster BEFORE the task starts (#1082), and hand over.
//!
//! Since #1204 [`launch_child`] is ONLY the handoff: the prompt → wait → prompt
//! loop, the single exit block and the panic guard live in [`super::child_run`],
//! where the resume path drives the same code. What stays here is what is
//! genuinely the spawn path's — the record, the worktree, the early insert —
//! plus the message-building helpers both halves share.
//!
//! It takes a plain [`ChildLaunch`] — the child's engine behind the
//! [`runner::ChildRunner`] seam and values, no tool types — so this module never
//! names the tool framework (#1118).
//!
//! Sub-agent progress is streamed to `~/.opencrabs/tmp/detached/<agent_id>.json`
//! so the main orchestrator can track status without session_search.

use super::child_run::{ChildRunSpec, ChildStatus, spawn_child_run};
use super::manager::{SubAgent, SubAgentManager};
use super::record;
use super::runner::ChildRunner;
use super::worktree::SubagentWorktree;
use crate::brain::agent::service::work_status::{AgentGrant, WorkStatus};
use std::sync::Arc;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

/// How much of a long report an excerpt carries (#1024), head and tail.
///
/// Split into head and tail on purpose: a tail-only bound keeps the conclusion
/// and throws away the opening, and a 36k review's opening is the framing and
/// the headline finding — exactly what a reader needs first. The middle of a
/// long report is its least valuable part.
///
/// ONE budget for both surfaces that carry a report — the live push's
/// `context_text` and the durable record's `history_text` (#1237). They used to
/// bound the same output with two different algorithms and two different
/// markers, so the message a parent acted on kept only the tail while the record
/// that survived a compaction kept both ends.
const HISTORY_HEAD_CHARS: usize = 1500;
const HISTORY_TAIL_CHARS: usize = 2500;

/// The whole excerpt budget, in chars. Spelled once so the push's
/// `full_report_hint` fires on exactly the outputs [`history_excerpt`] bounds.
const EXCERPT_CHARS: usize = HISTORY_HEAD_CHARS + HISTORY_TAIL_CHARS;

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
            let full_report_hint = if output.chars().count() > EXCERPT_CHARS {
                let path = crate::brain::agent::service::work_status::status_path(agent_id);
                format!(
                    "Preview truncated - the FULL untruncated report is persisted in {} \
                     (field output_full).\n",
                    path.display()
                )
            } else {
                String::new()
            };
            // ONE excerpt for both surfaces (#1237). The live push used to
            // truncate tail-only while the durable record kept head and tail, so
            // the message a parent acted on dropped the framing and the headline
            // finding, and its marker carried no count. Same budget either way,
            // so this costs nothing and keeps the opening.
            let excerpt = history_excerpt(output);
            (
                format!(
                    "[System: the sub-agent you spawned has finished.\n\
                     Agent: {label} (id {agent_id})\n\
                     Status: completed\n\
                     Output:\n{excerpt}\n\n\
                     {full_report_hint}\
                     Report the result to the user and continue anything that was waiting on it. \
                     Do not re-spawn the agent — this IS its result.]"
                ),
                format!("🤖 sub-agent finished: {label}"),
                durable_record(label, agent_id, "completed", &excerpt),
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
    // #1205: the harness's own account of the round, read back off the record
    // the run loop stamped moments ago. It rides HERE — the durable record the
    // parent's transcript keeps — rather than only in the live push, because
    // the live push is what a compaction erases and this line is exactly what a
    // later turn needs to avoid re-deriving the work by hand.
    //
    // #1238: the DETAIL renderer, not the summary. This record is the copy a
    // parent reads after a compaction, and it is not one `status` call away from
    // anything — a summary of counts would send it back to the tree, so it gets
    // each commit's full sha with its subject and the changed paths, the same
    // block `status` prints. `evidence_detail` is built ON `evidence_line`, so
    // the summary line it starts with cannot drift from the wake's.
    //
    // Absent evidence appends NOTHING (`evidence_detail` is empty for it), so
    // every existing push-shape assertion keeps passing byte for byte (the
    // design's own requirement).
    let evidence = crate::brain::agent::service::work_status::WorkStatus::read(agent_id)
        .and_then(|status| status.finish)
        .and_then(|finish| finish.evidence)
        .map(|evidence| evidence_detail(&evidence))
        .unwrap_or_default();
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
         {evidence}{detail}",
        path.display()
    )
}

/// Eight characters of a sha — the shortest length git itself documents as
/// unambiguous for `git show`; the full sha stays on the record.
///
/// One helper rather than a copy at each render site: the wake's summary line
/// and `status`'s detail block must name the same commit the same way, or a
/// parent comparing the two surfaces reads a mismatch that is not there.
pub(crate) fn short_sha(sha: &str) -> String {
    sha.chars().take(8).collect()
}

/// One line describing what the harness OBSERVED (#1205), or an empty string
/// when there is nothing to say.
///
/// Empty rather than "nothing observed": the two would render differently in
/// every parent's transcript, and an absent observation must add no text at all
/// (the design's byte-identical requirement). Pure, so the shape is testable
/// without a run.
///
/// Every part is conditional on being KNOWN. `tree clean` is printed only when
/// `tree_clean` is `Some` — a tree git could not be asked about must not be
/// described as clean, which is the same lie one layer up from the record's own
/// `None`.
pub(crate) fn evidence_line(
    evidence: &crate::brain::agent::service::work_status::ChildEvidence,
) -> String {
    let mut parts: Vec<String> = Vec::new();
    if let Some(head) = evidence.head_sha.as_deref() {
        parts.push(format!("head {}", short_sha(head)));
    }
    if let Some(clean) = evidence.tree_clean {
        parts.push(if clean {
            "tree clean".to_string()
        } else {
            "tree dirty".to_string()
        });
    }
    if !evidence.commits.is_empty() {
        parts.push(format!("{} commit(s)", evidence.commits.len()));
    }
    if !evidence.git_changed_paths.is_empty() {
        parts.push(format!(
            "{} path(s) changed",
            evidence.git_changed_paths.len()
        ));
    }
    if parts.is_empty() {
        return String::new();
    }
    let truncated = if evidence.truncated {
        " (lists truncated)"
    } else {
        ""
    };
    format!("evidence: {}{truncated}\n", parts.join(" \u{00b7} "))
}

/// The same observation, as the `status` tool renders it (#1211), or an empty
/// string when there is nothing to say.
///
/// [`evidence_line`] is the one-line SUMMARY the terminal wake carries, and its
/// counts are all that wake needs: it is telling a parent that the child
/// finished, and the record is one `status` call away. A parent reading `status`
/// has already made that call, so the counts alone would send it straight back
/// to the tree — it gets the facts themselves: each commit's sha with its
/// subject, and the paths.
///
/// Built ON `evidence_line` rather than beside it, so the two surfaces cannot
/// drift on the summary (the `evidence: ` prefix, the `·` separator, the
/// conditional-on-known rule, the truncation marker). Only the detail below the
/// summary is `status`'s own.
///
/// Empty for absent evidence, exactly like `evidence_line`: an absent
/// observation must add no text at all, which is what keeps every pre-#1211
/// `status` output byte-identical.
///
/// # Unobserved fields are NAMED here (#1238)
///
/// `evidence_line` prints a clause only when it is `Some`, so a field git could
/// not be asked about and a field that was never looked at render identically —
/// `evidence: head 3e4beeaf · 1 commit(s)` says nothing about the tree either
/// way, and a parent cannot tell whether it was clean or simply not observed,
/// so it cannot tell what was NOT verified. This block therefore names the two
/// `Option` fields when they are `None`: `tree: not observed` and
/// `head: not observed`.
///
/// The two LISTS get no such clause. An empty `commits` or `git_changed_paths`
/// is genuinely ambiguous in the record — no base to compute a range from,
/// nothing committed, or git unaskable — so labelling it "not observed" would
/// be a guess dressed as an observation, which is the class of claim the
/// record's `None`-means-could-not-look rule exists to prevent.
///
/// `evidence_line` is deliberately untouched: the wake's first line and
/// `status`'s first line must stay identical, and only the detail block is
/// where a reader has asked for the facts.
pub(crate) fn evidence_detail(
    evidence: &crate::brain::agent::service::work_status::ChildEvidence,
) -> String {
    let summary = evidence_line(evidence);
    if summary.is_empty() {
        return summary;
    }
    let mut out = summary;
    // What was NOT observed, before the facts. Unreachable for an all-absent
    // evidence object — that returned above — so this can never turn "nothing
    // to say" into text, and absent evidence still appends NOTHING.
    if evidence.head_sha.is_none() {
        out.push_str("  head: not observed\n");
    }
    if evidence.tree_clean.is_none() {
        out.push_str("  tree: not observed\n");
    }
    // The FULL sha, not the summary's eight characters: this is the surface a
    // parent reaches for when it wants to `git show` the commit, and the record
    // holds the whole thing.
    for commit in &evidence.commits {
        out.push_str(&format!("  commit {} {}\n", commit.sha, commit.subject));
    }
    if !evidence.git_changed_paths.is_empty() {
        // One line, joined: a path list is scanned, not read, and a per-line
        // form would put up to 200 lines between the evidence and the output
        // the parent actually came for.
        out.push_str(&format!(
            "  changed: {}\n",
            evidence.git_changed_paths.join(", ")
        ));
    }
    out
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
/// before this BOTH the roster entry and the durable `WorkStatus` stayed
/// `Running`: `status` waited to its deadline, `tasks_list` listed a child that
/// could never move, `tell` refused it, and the parent was never told.
///
/// The two surfaces settle INDEPENDENTLY, because they can disagree: the exit
/// block writes them as separate steps, so a panic between them leaves one
/// terminal and the other `Running`. Each is gated on its own "still
/// unfinished" check, as the shutdown drain and `mark_completed`/`mark_failed`
/// are — overwriting a terminal record would replace a true outcome with a
/// false one, and push a second, contradictory result.
///
/// `parent_session_id` is an `Option` because the resume path can legitimately
/// have no parent recorded (#1080). Such a child still settles its record and
/// roster, but has nobody to push to.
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
    /// Where the harness should OBSERVE this child's work (#1205): the tree
    /// when one was cut, else the parent's directory — the child really did
    /// work in both.
    ///
    /// Resolved by the HOST half, which is the only place that knows the
    /// directory the child was given. Never `std::env::current_dir()`.
    pub evidence_cwd: Option<std::path::PathBuf>,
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
    /// Behind a lock because TWO places drain it (#1121): the run loop's parked
    /// branch, and the child engine's message-queue callback, which is what
    /// lets `tell` reach a child that is still mid-round. One receiver, one
    /// lock, so a message is never consumed by both or lost between them.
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
        evidence_cwd,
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
        && let Err(e) =
            status.record_worktree(&tree.branch, &tree.path, tree.base_commit.as_deref())
    {
        tracing::warn!("Failed to record worktree on status: {e}");
    }

    // #1186: record the delegated plan on the durable record, so a child that
    // outlives this process can still release its owner's checklist on exit.
    // Best-effort, like the worktree record above: a failed write costs the
    // release, not the work.
    if let Some(plan_sid) = plan_session
        && let Err(e) = status.record_plan_session(&plan_sid.to_string())
    {
        tracing::warn!("Failed to record the plan delegation on status: {e}");
    }

    // The run loop needs its own token: `manager.insert` below moves the
    // original into the roster entry, and the loop's clone must survive that
    // (they are the SAME token, so a cancel reaches both).
    let cancel_token_for_run = cancel_token.clone();
    // The rebuild values `ChildStatus::Created` carries. Taken before the
    // moves below so a record swept between here and the loop can be rebuilt
    // with exactly what this function wrote.
    let prompt_for_status = full_prompt.clone();

    // Register BEFORE the task is spawned (#1082). Under a multi-threaded
    // runtime the task can start — and fail — before control returns here, and
    // `insert` used to run hundreds of lines after `tokio::spawn`: a child that
    // failed in that window was never registered, so `mark_failed` found no
    // entry and pushed nothing, and the later insert re-added it as `Running`
    // forever. Every field below is already known here — grant, tokens and
    // worktree all predate the child — so the early record carries the REAL
    // values and lacks only the handle, and nothing between it and `Ok(...)`
    // can fail.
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
        // #1186: the roster carries it too, so the resume host half can
        // rebuild the child's plan override without a disk read.
        plan_session,
        ..SubAgent::new(
            agent_id.clone(),
            label.clone(),
            child_session_id,
            parent_session_id,
        )
    });

    // ── Hand over to the ONE run loop (#1204) ─────────────────────────────
    //
    // The turn loop, the progress closure, the exit block, the delegation
    // release and the `catch_unwind` guard all live in `child_run`, shared with
    // the resume path — so a safety net added once reaches a RESUMED child too,
    // which is the whole point of #1204 and what four regressions (#1204,
    // #1186, #859, #1090) paid for.
    let handle = spawn_child_run(
        manager.clone(),
        ChildRunSpec {
            child_service,
            child_session_id,
            agent_id: agent_id.clone(),
            label: label.clone(),
            // Present together or not at all (#1109): a spawned child always
            // has a parent to deliver to, so this is `Some`.
            parent: Some((parent_session_id, label.clone())),
            prompt: full_prompt,
            model_override,
            cancel_token: cancel_token_for_run,
            input_rx,
            // The record written above. `ChildStatus::begin` marks it running
            // and hands the loop its own handle; the rebuild values are the
            // same ones this function just wrote, so a record swept between
            // here and there still produces a real one.
            status: ChildStatus::Created {
                agent_id: agent_id.clone(),
                label,
                child_session_id,
                parent_session_id,
                prompt: prompt_for_status,
                grant: Some(grant),
            },
            worktree,
            evidence_cwd,
            plan_session,
        },
    );

    // Install the handle on the entry registered before the spawn (#1082).
    // The entry already exists, so the task may already have run and marked
    // this agent terminal by now; `set_join_handle` fills only the handle slot,
    // so a fast failure is not overwritten back to `Running`.
    manager.set_join_handle(&agent_id, handle);

    Ok(())
}
