//! Revive a sub-agent whose turn a restart killed (#1150).
//!
//! The pending-request journal is the only boot mechanism that replays a TURN,
//! and a child's turn writes a row like any other — but a child is not a
//! session. Resuming that row through the generic path runs it on the MAIN
//! service, whose registry carries no grant and whose working directory is the
//! parent's: a `read_only` child comes back writable, in the wrong tree, which
//! is #852's class of defect reached by a route #852 never covered.
//!
//! This module is the child-aware arm. It deliberately does NOT rebuild the
//! child's engine itself: [`resume_child`] already does exactly that — frozen
//! grant, recorded worktree, the parent delivery — because `tell` had to solve
//! the same problem for a finished child. The one thing boot has that a `tell`
//! caller does not is the ROW, and the one thing it lacks is a caller's
//! [`ToolExecutionContext`]. So this is the adapter between those two shapes,
//! and nothing else.
//!
//! # Why the prompt is not the caller's text
//!
//! A `tell` passes the parent's message through. Boot has no message: the row
//! records that a turn was in flight, not what it was asked. The continuation
//! prompt says that plainly and warns against repeating a side-effecting step,
//! which is the same wording the session path uses — the child's own `task` is
//! already in its context from the first run, so re-sending it would be a
//! second, stale copy of the brief.

use std::sync::Arc;

use crate::brain::tools::ToolRegistry;
use crate::brain::tools::subagent::manager::SubAgentManager;
use crate::brain::tools::subagent::resume::resolve_child_dir;
use crate::brain::tools::r#trait::ToolExecutionContext;
use crate::services::ServiceContext;

use super::resume_run::resume_child;

/// Resume `agent_id` on a child service rebuilt from its recorded grant.
///
/// Returns `Err` with the reason a caller can report; the row is the caller's
/// to dispose of, so nothing here touches the journal.
///
/// The two session ids are both load-bearing and are NOT interchangeable:
///
/// * `child_session` — the session the row named, which is the child's own;
///   the resume continues it rather than forking.
/// * the parent — recorded on the child's status file. It is the GOVERNING
///   session for the plan gate (#649) and the delivery target, and it is
///   deliberately re-read from disk rather than taken from the caller: a row's
///   session is the child, so the caller has no parent to offer.
pub(crate) async fn revive_subagent_row(
    manager: &Arc<SubAgentManager>,
    parent_registry: &Arc<ToolRegistry>,
    service_context: &ServiceContext,
    child_session: uuid::Uuid,
    working_directory: std::path::PathBuf,
) -> Result<(), String> {
    // The row names the child's SESSION; the resume machinery is keyed by agent
    // ID. This is the reverse lookup, and it is the only link between them.
    //
    // Read from DISK, not the roster. At boot the roster is empty by
    // construction — it is in memory and the previous process died — so
    // `find_by_session` would answer `None` for every child this path exists to
    // revive. `find_agent_by_session` is the same reverse lookup over the
    // persisted records, and it excludes exactly the terminal states that must
    // not be revived, leaving `Interrupted` (what reconcile stamped) visible.
    let Some(status) = crate::brain::agent::service::work_status::WorkStatus::find_agent_by_session(
        &child_session.to_string(),
    ) else {
        return Err(format!(
            "no sub-agent record for session {child_session} — it is missing, \
             already terminal, or not an agent"
        ));
    };
    let agent_id = status.id.clone();

    // The recorded parent, read off the same record. `resume_child` scopes its
    // own resolve to the caller's session, so passing the right one here is what
    // keeps a revived child inside its own family (#191).
    let Some(parent_session) = status
        .parent_session_id
        .as_deref()
        .and_then(|p| p.parse::<uuid::Uuid>().ok())
    else {
        return Err(format!(
            "sub-agent {agent_id} has no recorded parent session; refusing to \
             revive it under an unknown owner"
        ));
    };

    // The child's own tree when it still exists, else the caller's directory —
    // the same three-case rule a `tell` resume applies (#1108), shared rather
    // than re-implemented so the two paths cannot drift.
    let child_dir = resolve_child_dir(
        &agent_id,
        status.worktree_path.as_deref(),
        working_directory,
    );
    // Kept for the failure path, which reports on the child's behalf (#1150).
    let reportable = status.clone();

    let mut context = ToolExecutionContext::new(parent_session).with_working_directory(child_dir);
    // Assigned to the field rather than through a builder: there is no
    // `with_service_context`, and `resume_child` needs this to build the
    // child's engine at all — it errors out when the field is `None`.
    context.service_context = Some(service_context.clone());

    let prompt = crate::brain::agent::service::restart_recovery::resumed_turn_prompt(child_session);

    // The revive is what SPEAKS for this child (#1150). The reconcile pass
    // holds its announcement whenever a row survives, precisely so the parent
    // hears one report from the leg that knows the outcome. That makes this
    // function's failure path load-bearing: if it returns an error without
    // reporting, the hold silences the only message the parent was going to
    // get.
    //
    // `resume_child` answers with `Ok(ToolResult { success: false })` for a
    // refusal — a child in a non-resumable state, an id that no longer
    // resolves — so the outcome is read from the flag, not from whether the
    // call returned. Treating a refusal as success is how a dead child would
    // be reported as revived.
    let outcome = match resume_child(
        manager,
        parent_registry,
        &agent_id,
        &prompt,
        None,
        None,
        &context,
    )
    .await
    {
        Ok(result) if result.success => return Ok(()),
        Ok(result) => result
            .error
            .or_else(|| (!result.output.is_empty()).then_some(result.output))
            .unwrap_or_else(|| "the child refused the resume".to_string()),
        Err(e) => format!("revive of sub-agent {agent_id} failed: {e}"),
    };

    // Report before returning the error. The interrupted text is the honest
    // one here: nothing was revived, so the child is still in the state the
    // restart left it in, and `tell` continues it. Sending the interruption
    // report on this path is exactly what the reconcile pass would have sent
    // had it not held — so the parent gets one message either way.
    crate::brain::agent::service::restart_recovery::report_interrupted_subagent(&reportable).await;

    Err(outcome)
}
