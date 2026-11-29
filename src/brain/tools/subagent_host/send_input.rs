//! send_input tool — sends follow-up input to a running child agent.

use crate::brain::tools::error::{Result, ToolError};
use crate::brain::tools::subagent::{SubAgentManager, SubAgentState};
use crate::brain::tools::r#trait::{Tool, ToolCapability, ToolExecutionContext, ToolResult};
use async_trait::async_trait;
use serde_json::Value;
use std::sync::Arc;

/// Tool that sends input to a running sub-agent.
pub struct SendInputTool {
    manager: Arc<SubAgentManager>,
}

impl SendInputTool {
    pub fn new(manager: Arc<SubAgentManager>) -> Self {
        Self { manager }
    }
}

#[async_trait]
impl Tool for SendInputTool {
    fn name(&self) -> &str {
        "send_input"
    }

    fn description(&self) -> &str {
        "Send follow-up input to a sub-agent, or answer one that parked on a \
         question. This is how you steer a running child AND how you reply to a \
         `question` or `blocker` it recorded with report_progress — the child \
         resumes in its own context, so you never re-explain what it already \
         knows. A running agent processes the message at its next iteration; a \
         parked one is waiting for exactly this call. For an agent that has \
         already finished, use resume_agent instead."
    }

    fn input_schema(&self) -> Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "agent_id": {
                    "type": "string",
                    "description": "The ID of the running sub-agent"
                },
                "text": {
                    "type": "string",
                    "description": "The input/instruction to send to the sub-agent"
                }
            },
            "required": ["agent_id", "text"]
        })
    }

    fn capabilities(&self) -> Vec<ToolCapability> {
        vec![]
    }

    fn requires_approval(&self) -> bool {
        false
    }

    async fn execute(&self, input: Value, context: &ToolExecutionContext) -> Result<ToolResult> {
        let agent_id = input
            .get("agent_id")
            .and_then(|v| v.as_str())
            .ok_or_else(|| ToolError::InvalidInput("'agent_id' is required".into()))?;

        let text = input
            .get("text")
            .and_then(|v| v.as_str())
            .ok_or_else(|| ToolError::InvalidInput("'text' is required".into()))?;

        // #1107: ownership gate, BEFORE the state match — the same one
        // `resume_agent` applies (`resume.rs:112`) and the one every other
        // per-session verb already applies through `resolve` (`wait_agent`,
        // `stop_agent`, `agent_progress`). Without it any session holding a
        // child's id could inject text into it: the id is the only capability
        // `send_input` ever checked, and ids travel — they are echoed into
        // parent receipts, plan cards and transcripts.
        //
        // Deliberately ahead of the state match, for the reason resume puts it
        // there: a stranger's id must miss *whatever* the child's state is, or
        // the refusal leaks that the id exists and what it is doing. The
        // caller's own `Interrupted` child stays reachable, because `resolve`
        // rehydrates it from its status file.
        //
        // One message for both "no such id" and "not yours", matching
        // `resume.rs`: distinguishing them would answer the question the gate
        // exists to refuse.
        if self.manager.resolve(agent_id, context.session_id).is_none() {
            return Ok(ToolResult::error(format!(
                "no agent {agent_id} belongs to this session (after a restart an \
                 agent is reachable only by its full id)"
            )));
        }

        // Check agent exists and is running
        match self.manager.get_state(agent_id) {
            None => {
                return Ok(ToolResult::error(format!(
                    "No sub-agent found with id: {}",
                    agent_id
                )));
            }
            // AwaitingInput is the intended target — the sub-agent paused
            // at a round boundary and is literally waiting for this call.
            // Running also accepts (a mid-round message queues up).
            Some(SubAgentState::Running) | Some(SubAgentState::AwaitingInput) => {}
            Some(state) => {
                // #1080: an interrupted child is resumable, and the refusal is
                // the one place a parent learns that. Point it at the verb that
                // works instead of leaving "cannot receive input" as the whole
                // answer, which reads as "this child is gone".
                let hint = match &state {
                    SubAgentState::Completed => {
                        " It already completed its work — use resume_agent to continue it."
                    }
                    SubAgentState::Interrupted => {
                        " It was interrupted by a restart, not by a failure — its context is \
                          preserved, so use resume_agent to continue it."
                    }
                    _ => "",
                };
                return Ok(ToolResult::error(format!(
                    "Sub-agent {} is in state {} and cannot receive input.{}",
                    agent_id,
                    state.label(),
                    hint
                )));
            }
        }

        // Send via the input channel
        if let Some(tx) = self.manager.get_input_tx(agent_id) {
            tx.send(text.to_string()).map_err(|_| {
                ToolError::Execution(format!(
                    "Failed to send input to sub-agent {} — channel closed",
                    agent_id
                ))
            })?;

            Ok(ToolResult::success(format!(
                "Input sent to sub-agent {}:\n{}",
                agent_id, text
            )))
        } else {
            Ok(ToolResult::error(format!(
                "Sub-agent {} has no input channel (may have finished)",
                agent_id
            )))
        }
    }
}
