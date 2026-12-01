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
//! * [`run_turn`] IS the SAME tracked call with `progress: None` — the resume
//!   loop has never carried a progress callback, and that is the only thing
//!   that distinguishes the two.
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
        // The SAME tracked entry point the spawn path uses, with exactly one
        // difference: no progress callback (#1118 — the resume loop has never
        // had one, and this method exists so it never gains one by accident).
        //
        // #1150 named the origin on the SPAWN path only. This is the resume
        // path, and it went through `send_message_with_tools_and_mode`, which
        // hardcodes `Some(PendingOrigin::User)` and channel `"tui"`. So a child
        // that boot had already revived wrote its next turn's row as a USER
        // turn: measured live 2026-12-01, `ce7ba327|subagent` became
        // `ce7ba327|user` the moment the revive started running. A second
        // restart in that window would then replay the row on the MAIN service
        // with the generic continuation prompt — the `read_only` child coming
        // back writable, which is the class #1150 exists to close.
        //
        // The channel label moves with it. That is NOT a routing change: boot
        // branches on `origin` before it reads any channel (`src/cli/ui.rs`,
        // the `req.origin == "subagent"` arm), and the row's channel column has
        // no other production reader — `get_interrupted_for_channel` is
        // test-only and `find_latest_for_session` has no caller outside tests.
        // It makes a revived child's row identical to a spawned one's instead
        // of claiming a TUI origin the child never had.
        let response = self
            .send_message_with_tools_and_callback_tracked(
                turn.session_id,
                turn.prompt,
                turn.model_override,
                Some(turn.cancel),
                None,
                // Deliberately `None`, and the one thing that separates this
                // from `run_turn_with_progress`.
                None,
                "subagent",
                None,
                None,
                crate::brain::agent::PendingOrigin::SubAgent,
            )
            .await?;
        Ok(ChildTurnOutcome {
            stop_reason_is_tool_use: response.stop_reason == Some(StopReason::ToolUse),
            content: response.content,
        })
    }
}
