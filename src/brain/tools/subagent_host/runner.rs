//! The host half of the runner seam (#1118): the `ChildRunner` implementation
//! for the engine the host builds.
//!
//! The runtime half declares the trait
//! ([`subagent::runner`](crate::brain::tools::subagent::runner)); the spawn and
//! resume tools here build the child's `AgentService` — provider, tool
//! registry and all — and implement the trait for it. That is the whole
//! inversion: the concrete engine type is named HERE, above the boundary, and
//! the run loops below see only `Arc<dyn ChildRunner>`.
//!
//! # Why the impl lives on the engine type itself
//!
//! A newtype around `AgentService` would be a second constructor-shaped thing
//! to keep in sync for zero behaviour. The trait's methods map one-to-one onto
//! methods the engine already has:
//!
//! * [`run_turn_with_progress`] IS `send_message_with_tools_and_callback` —
//!   the nine-argument path the spawn loop has always driven, with the
//!   `subagent` channel label, no approval override, and no chat/thread id;
//! * [`run_turn`] IS `send_message_with_tools_and_mode` — the four-argument
//!   path the resume loop has always driven.
//!
//! Two methods because the semantics differ (#1118): collapsing them would
//! hand the resume loop a progress callback it has never had. The turn outcome
//! is narrowed here too — the provider's `StopReason` is mapped to the
//! `stop_reason_is_tool_use` bool the runtime asked for, so the runtime never
//! names provider types.

use crate::brain::agent::AgentService;
use crate::brain::provider::types::StopReason;
use crate::brain::tools::subagent::runner::{ChildRunner, ChildTurn, ChildTurnOutcome};

#[async_trait::async_trait]
impl ChildRunner for AgentService {
    async fn run_turn_with_progress(
        &self,
        turn: ChildTurn,
        progress: Option<crate::brain::agent::ProgressCallback>,
    ) -> crate::brain::agent::error::Result<ChildTurnOutcome> {
        let response = self
            .send_message_with_tools_and_callback_tracked(
                turn.session_id,
                turn.prompt,
                turn.model_override,
                Some(turn.cancel),
                None,
                progress,
                // The spawn loop's channel label — identical to the pre-seam
                // call site, including the absent chat/thread ids.
                "subagent",
                None,
                None,
                // #1150: a child's turn is NOT a user turn. Naming the origin
                // is what lets boot revive it on a child service rebuilt from
                // the recorded grant instead of on the main registry, where a
                // `read_only` child would come back writable.
                crate::brain::agent::PendingOrigin::SubAgent,
            )
            .await?;
        Ok(ChildTurnOutcome {
            stop_reason_is_tool_use: response.stop_reason == Some(StopReason::ToolUse),
            content: response.content,
        })
    }

    async fn run_turn(
        &self,
        turn: ChildTurn,
    ) -> crate::brain::agent::error::Result<ChildTurnOutcome> {
        let response = self
            .send_message_with_tools_and_mode(
                turn.session_id,
                turn.prompt,
                turn.model_override,
                Some(turn.cancel),
            )
            .await?;
        Ok(ChildTurnOutcome {
            stop_reason_is_tool_use: response.stop_reason == Some(StopReason::ToolUse),
            content: response.content,
        })
    }
}
