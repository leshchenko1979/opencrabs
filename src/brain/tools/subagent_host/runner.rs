//! The host half of the runner seam (#1118): the `ChildRunner` implementation
//! for the engine the host builds.
//!
//! The runtime half declares the trait
//! ([`subagent::runner`](crate::brain::tools::subagent::runner)); the spawn and
//! resume tools here build the child's `AgentService` — provider, tool
//! registry and all — and implement the trait for it. That is the whole
//! inversion: the concrete engine type is named HERE, above the boundary, and
//! the run loop below sees only `Arc<dyn ChildRunner>`.
//!
//! # Why the impl lives on the engine type itself
//!
//! A newtype around `AgentService` would be a second constructor-shaped thing
//! to keep in sync for zero behaviour. The trait's one method maps onto a
//! method the engine already has:
//! [`ChildRunner::run_turn_with_progress`] IS
//! `send_message_with_tools_and_callback_tracked` — the ten-argument path the
//! spawn loop has always driven, with the `subagent` channel label, no approval
//! override, no chat/thread id, and the child's own `PendingOrigin`.
//!
//! It used to have a twin. #1118 declared a second, progress-less method for
//! the resume loop, on the reasoning that the resume loop had never carried a
//! callback and should not gain one by accident. #1145 measured what that
//! preserved: a resumed child's tool calls never reached its status record, so
//! the silence watchdog counted its AGE as idle time and reported a working
//! child as quiet. #1204 merged the two loops and deleted the twin — the
//! callback is now a required argument, and BOTH paths ride this one method.
//!
//! The turn outcome is narrowed here too — the provider's `StopReason` is
//! mapped to the `stop_reason_is_tool_use` bool the runtime asked for, so the
//! runtime never names provider types.

use crate::brain::agent::AgentService;
use crate::brain::provider::types::StopReason;
use crate::brain::tools::subagent::runner::{ChildRunner, ChildTurn, ChildTurnOutcome};

#[async_trait::async_trait]
impl ChildRunner for AgentService {
    async fn run_turn_with_progress(
        &self,
        turn: ChildTurn,
        progress: crate::brain::agent::ProgressCallback,
    ) -> crate::brain::agent::error::Result<ChildTurnOutcome> {
        // The SAME tracked entry point both entry paths use. It is named
        // `_tracked` because the older `send_message_with_tools_and_mode` shim
        // hardcodes `PendingOrigin::User` and channel `"tui"` — a child's turn
        // journalled as a user turn is what let a second restart replay it on
        // the MAIN service, where a `read_only` child comes back writable
        // (#1150 spawn path, #1160 resume path).
        let response = self
            .send_message_with_tools_and_callback_tracked(
                turn.session_id,
                turn.prompt,
                turn.model_override,
                Some(turn.cancel),
                None,
                Some(progress),
                // A child's channel label, identical on both paths.
                "subagent",
                None,
                None,
                // #1150: a child's turn is NOT a user turn. Naming the origin
                // is what lets boot revive it on a child service rebuilt from
                // the recorded grant instead of on the main registry, where a
                // `read_only` child would come back writable.
                crate::brain::agent::PendingOrigin::SubAgent,
                // #1305: a child's turn prompt is harness-delivered, never the
                // human — the row is Scaffold, not left to the text classifier.
                Some(crate::db::models::MessageKind::Scaffold),
            )
            .await?;
        Ok(ChildTurnOutcome {
            stop_reason_is_tool_use: response.stop_reason == Some(StopReason::ToolUse),
            content: response.content,
            // #1340: mapped, not inferred. The engine is the only party that
            // knows whether this turn failed while returning `Ok`; the run loop
            // classifies on the engine's record rather than on an empty string.
            failure: response.failure,
        })
    }
}
