//! `status` — read a sub-agent's record, optionally waiting a bounded time.
//!
//! This replaces the retired `wait_agent` verb and the retired parent-side
//! progress reader (2026-11-30 surface collapse). Both were reads of the same
//! record; the wait was a one-shot blocking collect whose name read as "watch
//! the child", which is the watcher loop the daemon already does for the
//! parent. `status` says what it is: a READ, with an optional bounded wait for
//! a caller that has a genuine precondition.

use super::progress::{DEFAULT_LIMIT, render};
use super::resolve::{resolve_agent_id, unknown_agent_message};
use crate::brain::agent::service::work_status::WorkStatus;
use crate::brain::tools::error::{Result, ToolError};
use crate::brain::tools::subagent::spawn::evidence_detail;
use crate::brain::tools::subagent::{SubAgentManager, SubAgentState};
use crate::brain::tools::r#trait::{Tool, ToolCapability, ToolExecutionContext, ToolResult};
use async_trait::async_trait;
use serde_json::Value;
use std::sync::Arc;

/// How much of the child's output one report carries. A caller that wants the
/// whole transcript is asking for a transcript, not a status check.
const OUTPUT_PREVIEW_CHARS: usize = 1200;

/// Hard ceiling on `wait_secs`, matching the retired `task_wait` bound
/// (`MAX_WAIT_SECS`). The schema advertises it, and the value is clamped
/// anyway: a schema `maximum` is advisory to a model, never a guarantee, and
/// an unclamped `wait_secs: 86400` would hold the parent's turn for a day on a
/// child that is going to wake it on completion regardless.
pub(crate) const MAX_WAIT_SECS: u64 = 600;

/// Truncate on a char boundary, appending `…` when anything was cut.
fn preview(text: &str, limit: usize) -> String {
    if text.len() <= limit {
        return text.to_string();
    }
    let mut end = limit;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &text[..end])
}

/// Tool that reports a sub-agent's record without blocking.
pub struct StatusTool {
    manager: Arc<SubAgentManager>,
}

impl StatusTool {
    pub fn new(manager: Arc<SubAgentManager>) -> Self {
        Self { manager }
    }
}

#[async_trait]
impl Tool for StatusTool {
    fn name(&self) -> &str {
        "status"
    }

    fn description(&self) -> &str {
        "Report a sub-agent's record — state, output so far, what the harness \
         observed at exit (head commit, tree state, commits, changed paths), \
         worktree path and branch — without blocking. An optional `wait_secs` \
         blocks up to that long for the child to reach a round boundary or a \
         terminal state; omit it and the record is read immediately. This is a \
         READ, not a watcher: a quiet child is reported to you unprompted, and \
         its completion arrives as a fresh turn, so polling this in a loop is \
         the hand-rolled watcher you do not need."
    }

    fn input_schema(&self) -> Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "agent_id": {
                    "type": "string",
                    "description": "The sub-agent's id, or a unique id prefix, or its label"
                },
                "wait_secs": {
                    "type": "integer",
                    "description": "Optional. Block up to this many seconds for a round boundary or terminal state. Omit to read the record immediately. Values above 600 are clamped — the child wakes you when it finishes, so a long wait buys nothing a read does not.",
                    "default": 0,
                    "minimum": 0,
                    "maximum": 600
                }
            },
            "required": ["agent_id"]
        })
    }

    fn capabilities(&self) -> Vec<ToolCapability> {
        vec![ToolCapability::ReadFiles]
    }

    fn requires_approval(&self) -> bool {
        false
    }

    async fn execute(&self, input: Value, context: &ToolExecutionContext) -> Result<ToolResult> {
        let raw_agent_id = input
            .get("agent_id")
            .and_then(|v| v.as_str())
            .ok_or_else(|| ToolError::InvalidInput("'agent_id' is required".into()))?;

        // Clamp, do not just advertise: a schema `maximum` is advisory to a
        // model, and the bound is what stops a pathological `wait_secs` from
        // holding this turn open. `status` is a read that may wait a little;
        // it is not a watcher.
        let wait_secs = input
            .get("wait_secs")
            .and_then(|v| v.as_u64())
            .unwrap_or(0)
            .min(MAX_WAIT_SECS);

        // Same generous resolver as `tell`: exact id, unique id prefix, or
        // unique label, scoped to the caller's own children (#191).
        //
        // A non-resolving id is an ANSWER here, not a failure (#965). This is
        // the branch the measurement actually landed on: 33 of 245 `status`
        // calls in 7 days were recorded `error`, and a `status` call on a
        // nonexistent id was one of them at 11:47:33 on 2026-12-12. The
        // message is `unknown_agent_message`, which exists to be READ and acted
        // on — it lists the caller's own active ids and labels so the next call
        // can self-correct. Recording that as a tool error made the error rate
        // on this tool meaningless and hid real failures inside it.
        //
        // `tell` keeps its own `error` for the same text: there, the caller
        // asked for an ACTION that cannot be performed, which is a refusal.
        // `status` only asked a question.
        let agent_id = match resolve_agent_id(&self.manager, raw_agent_id, context.session_id) {
            Some(id) => id,
            None => {
                return Ok(ToolResult::success(unknown_agent_message(
                    &self.manager,
                    raw_agent_id,
                    context.session_id,
                )));
            }
        };

        // A bounded wait, and only while the child is actually executing.
        // 250ms is cheap (a read-lock plus a clone). Nothing is registered as a
        // waiter: this read must not suppress the child's own completion push.
        let mut timed_out = false;
        if wait_secs > 0
            && matches!(
                self.manager.get_state(&agent_id),
                Some(SubAgentState::Running)
            )
        {
            let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(wait_secs);
            let mut ticker = tokio::time::interval(std::time::Duration::from_millis(250));
            ticker.tick().await; // burn first immediate tick
            loop {
                if tokio::time::Instant::now() >= deadline {
                    timed_out = true;
                    break;
                }
                ticker.tick().await;
                match self.manager.get_state(&agent_id) {
                    Some(SubAgentState::Running) => continue,
                    _ => break,
                }
            }
        }

        // The id resolved (so it names something the caller spawned, now or
        // before a restart) but no record can be produced behind it. That is an
        // ANSWER, not a tool failure (#965): the caller asked a question and got
        // the true reply. Binning it as `error` is why `status` read as a
        // 13.5%-failing tool (33 of 245 calls over 7 days) when it was in fact
        // answering.
        //
        // Only the informational arms moved. A genuine failure — malformed
        // arguments, an unreadable store — still returns `error`.
        let Some(view) = self.manager.resolve(&agent_id, context.session_id) else {
            return Ok(ToolResult::success(format!(
                "No record for agent {agent_id} in this session. The id resolved to a \
                 child you spawned, but there is no live entry and no readable status \
                 record behind it — after a restart an agent is reachable only by its \
                 full id, and a finished child's record is swept once its retention \
                 window (7 days by default) has passed. Nothing failed: there is simply \
                 nothing to report. Spawn a new child if the work still needs doing."
            )));
        };

        // The ledger render: state, brief, worktree, the child's recorded
        // progress and its liveness snapshot.
        let mut out = render(&view, DEFAULT_LIMIT);

        out.push_str(&format!("spawned: {}\n", view.spawned_at));

        // #1211: what the harness OBSERVED, read off the record the run loop
        // stamped at exit. `ResolvedAgent` carries no finish field on purpose —
        // it is the copyable half of a LIVE agent, and evidence is a terminal
        // observation — so this reads the record directly, exactly as the
        // terminal wake's `durable_record` does. One renderer (`evidence_detail`)
        // for both surfaces, so they cannot drift.
        //
        // Gated on the record being TERMINAL rather than on a finish being
        // present: `stamp_evidence` writes into the finish stamp a few
        // instructions BEFORE the terminal transition, so a read landing in that
        // window would see evidence on a record that still says `Running`. A
        // running child must render byte-identically to before this change, and
        // the state is what the record itself says about whether the observation
        // is final.
        if let Some(status) = WorkStatus::read(&agent_id)
            && status.state.is_terminal()
            && let Some(evidence) = status.finish.as_ref().and_then(|f| f.evidence.as_ref())
        {
            // Absent evidence appends NOTHING (`evidence_detail` is empty for
            // it), so every pre-#1211 output stays byte-identical.
            out.push_str(&evidence_detail(evidence));
        }

        let output = self.manager.get_output(&agent_id).unwrap_or_default();
        if output.trim().is_empty() {
            out.push_str("\nOutput so far: none yet.\n");
        } else {
            out.push_str(&format!(
                "\nOutput so far:\n{}\n",
                preview(&output, OUTPUT_PREVIEW_CHARS)
            ));
        }

        // The honest sentence per state. A caller that reads only the state
        // word re-spawns work that is still on disk; these lines are what point
        // it at `tell` instead.
        match &view.state {
            SubAgentState::Completed => {
                out.push_str("\nIt completed — `tell` starts it again with a new message.\n");
            }
            SubAgentState::Interrupted => {
                out.push_str(
                    "\nIt was interrupted by a restart, not by a failure. Its context is \
                     preserved: `tell` continues it from where it stopped. Check its \
                     transcript and worktree before re-spawning the work.\n",
                );
            }
            SubAgentState::Failed(err) => {
                out.push_str(&format!(
                    "\nIt failed: {err}. `tell` starts it again with a new message.\n"
                ));
            }
            SubAgentState::Cancelled => {
                out.push_str("\nIt was cancelled — `tell` can continue it with a new message.\n");
            }
            SubAgentState::AwaitingInput => {
                out.push_str("\nIt finished a round and is parked — `tell` answers it.\n");
            }
            SubAgentState::Running => {
                if timed_out {
                    out.push_str(&format!(
                        "\nStill running after {wait_secs}s. It wakes you when it finishes, so \
                         there is nothing to poll; `tell` steers it and `cancel` ends it.\n"
                    ));
                } else {
                    out.push_str("\nStill running.\n");
                }
            }
        }

        Ok(ToolResult::success(out))
    }
}

// ---------------------------------------------------------------------------
// Production-side blocking collect
// ---------------------------------------------------------------------------

/// A registered waiter, released on drop.
///
/// `status` never takes one: a model-facing read must not suppress the child's
/// own completion push, or a bounded wait becomes a leaked-waiter coma. But
/// production code that spawns a child and renders its result INLINE — the
/// Telegram plan-review path — must suppress that push, or the findings arrive
/// twice: once as the value it collected and once as a message injected into
/// the session (#1036).
pub(crate) struct WaitGuard<'a> {
    manager: &'a SubAgentManager,
    agent_id: String,
    registered: bool,
}

impl<'a> WaitGuard<'a> {
    pub(crate) fn enter(manager: &'a SubAgentManager, agent_id: &str) -> Self {
        Self {
            manager,
            agent_id: agent_id.to_string(),
            registered: manager.enter_wait(agent_id),
        }
    }
}

impl Drop for WaitGuard<'_> {
    fn drop(&mut self) {
        if self.registered {
            self.manager.leave_wait(&self.agent_id);
        }
    }
}

/// A child has settled when it is anything but `Running`, or when it has
/// vanished from the roster (nothing left to wait for).
fn is_settled(manager: &SubAgentManager, agent_id: &str) -> bool {
    !matches!(manager.get_state(agent_id), Some(SubAgentState::Running))
}

/// Block until a child settles, or `timeout_secs` elapses, while holding a
/// registered waiter for the duration.
///
/// This is NOT `status`. No model reaches it, so it carries no schema and no
/// `MAX_WAIT_SECS` clamp — its caller is production code with a genuine
/// precondition and a known child id, not a model guessing at a verb. It exists
/// because the inline-collect callers need the suppression `status` refuses to
/// take.
pub(crate) async fn wait_until_settled(
    manager: &SubAgentManager,
    agent_id: &str,
    timeout_secs: u64,
) {
    // Register BEFORE the first state check. A child that finishes between here
    // and the check must see this waiter and skip its push — the same ordering
    // the retired `wait_agent` used, and the reason its guard existed.
    let _guard = WaitGuard::enter(manager, agent_id);

    if is_settled(manager, agent_id) {
        return;
    }

    let deadline =
        tokio::time::Instant::now() + std::time::Duration::from_secs(timeout_secs.max(1));
    let mut ticker = tokio::time::interval(std::time::Duration::from_millis(250));
    ticker.tick().await; // burn first immediate tick
    loop {
        if is_settled(manager, agent_id) {
            return;
        }
        if tokio::time::Instant::now() >= deadline {
            return;
        }
        ticker.tick().await;
    }
}
