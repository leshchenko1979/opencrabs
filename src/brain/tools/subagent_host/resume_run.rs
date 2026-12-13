//! Resume a finished child — the runtime half of `tell`.
//!
//! This used to be the `resume_agent` tool. That verb was retired in the
//! 2026-11-30 surface collapse: `tell` starts a finished child again with the
//! caller's text, so there is no separate verb and no state for a parent to
//! inspect first.
//!
//! The host half of the resume seam (#1111): provider resolution, the
//! frozen-grant registry rebuild and the engine construction. The round itself
//! runs in [`subagent::resume`](crate::brain::tools::subagent::resume), which
//! this module hands a plain `ResumeRun`.
//!
//! The engine crosses the seam behind the `ChildRunner` trait (#1118) — the
//! runtime sees `Arc<dyn ChildRunner>`, never the concrete engine name.

use super::{brain, build_child_registry_gated};
use crate::brain::agent::service::work_status::AgentGrant;
use crate::brain::tools::error::{Result, ToolError};
use crate::brain::tools::subagent::manager::{SubAgentManager, SubAgentState};
use crate::brain::tools::subagent::provider_pair::{self, ProviderSource};
use crate::brain::tools::subagent::resume::{ResumeRun, resolve_child_dir, start_resume};
use crate::brain::tools::subagent::runner::ChildRunner;
use crate::brain::tools::r#trait::{ToolExecutionContext, ToolResult};
use std::sync::Arc;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

/// Normalise an optional per-call override: trim, and treat an empty string as
/// absent. The retired tool parsed these out of its JSON input; now they are
/// plain parameters, and this is the whole of that parsing.
fn norm(s: Option<&str>) -> Option<String> {
    s.map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

/// Start the child `agent_id` again with `prompt` as its new prompt.
///
/// The child continues in the same session, preserving its prior context. This
/// is the path for a child whose TURN HAS ENDED — state Completed, Failed,
/// Cancelled or Interrupted. That includes a child that reported a `blocker` or
/// a `question`: reporting one ends its turn, so it is resumable, NOT gone.
pub(crate) async fn resume_child(
    manager: &Arc<SubAgentManager>,
    parent_registry: &Arc<crate::brain::tools::ToolRegistry>,
    agent_id: &str,
    prompt: &str,
    provider: Option<&str>,
    model: Option<&str>,
    context: &ToolExecutionContext,
) -> Result<ToolResult> {
    // #852: an agent that outlived the process is absent from the map but
    // present on disk, so resolve BEFORE the state gate. Rehydration restores
    // the agent's frozen grant from its status file, which is what keeps this
    // from widening a read-only child on resume (#1173); the state it lands in
    // is `Interrupted`, resumable by the gate below. Scoped to the caller's own
    // children — a stranger's id still misses.
    // #1108: the resolved view is kept, not discarded. It carries the child's
    // recorded `worktree_path`, which is where the resumed child must run — see
    // `child_dir` below.
    let Some(resolved) = manager.resolve(agent_id, context.session_id) else {
        return Ok(ToolResult::error(format!(
            "no agent {agent_id} belongs to this session (after a restart an \
             agent is reachable only by its full id)"
        )));
    };

    // Check agent exists and is in a resumable state
    match manager.get_state(agent_id) {
        None => {
            return Ok(ToolResult::error(format!(
                "No sub-agent found with id: {}",
                agent_id
            )));
        }
        Some(SubAgentState::Running) | Some(SubAgentState::AwaitingInput) => {
            return Ok(ToolResult::error(format!(
                "Sub-agent {} is still running and cannot be started again.",
                agent_id
            )));
        }
        // #924: a stopped agent is resumable. The stop ended its work, not its
        // identity — session, transcript and grant all survive.
        //
        // #1080: `Interrupted` is resumable for the same reason, and the gate
        // now says so through `is_resumable` rather than repeating the list. It
        // used to be accepted only because the disk projection collapsed it
        // into `Failed(_)`; when that projection was corrected a second copy of
        // this list would have started refusing exactly the child whose work
        // survived the restart.
        Some(state) if state.is_resumable() => {}
        Some(state) => {
            return Ok(ToolResult::error(format!(
                "Sub-agent {} is in state {} and cannot be resumed.",
                agent_id,
                state.label()
            )));
        }
    }

    let session_id = manager.get_session_id(agent_id).ok_or_else(|| {
        ToolError::Execution(format!("No session found for sub-agent {}", agent_id))
    })?;

    let service_context = context
        .service_context
        .as_ref()
        .ok_or_else(|| ToolError::Execution("No service context available".into()))?
        .clone();

    // Create new cancel token and input channel
    let cancel_token = CancellationToken::new();
    let (input_tx, input_rx) = mpsc::unbounded_channel::<String>();
    // #1121: same sharing as spawn — the resumed child's parked branch and its
    // engine's queue callback drain this one receiver behind one lock, so a
    // message reaches a resumed child MID-ROUND too, not only once it has
    // parked again.
    let input_rx = std::sync::Arc::new(tokio::sync::Mutex::new(input_rx));
    let rx_for_callback = input_rx.clone();
    let cb_session_id = session_id;

    // Prepare the agent for resumption
    let agent_id_str = agent_id.to_string();
    if !manager.prepare_resume(&agent_id_str, cancel_token.clone(), input_tx) {
        return Ok(ToolResult::error(format!(
            "Failed to prepare sub-agent {} for resumption",
            agent_id
        )));
    }

    // Per-call provider / model overrides (issue #152). Same precedence as
    // spawn_agent: per-call > config > parent.
    let call_provider = norm(provider);
    let call_model = norm(model);

    // Build a new AgentService for the resumed run
    let config = crate::config::Config::load()
        .map_err(|e| ToolError::Execution(format!("Config load failed: {}", e)))?;
    // Per-call > config, normalised the same way spawn resolves it (#1316).
    let child = provider_pair::child_pair(&config, call_provider.as_deref(), call_model.as_deref());
    let subagent_model = child.model.clone();
    let effective_provider_name = child.provider.clone();

    // #1108: resume used to run the child in the CALLER's directory, discarding
    // the private worktree it was spawned into — so a resumed child wrote into
    // the parent's tree, and the work it was resumed to continue was no longer
    // where it left it.
    //
    // Three cases, and the third is the one that matters:
    //   * a recorded path that is still a directory -> use it;
    //   * a recorded path that is gone          -> fall back, but LOUDLY;
    //   * no path recorded                      -> fall back silently.
    //
    // Never `worktree::create` here. That cuts a FRESH tree, which would abandon
    // exactly the work the resume exists to continue. The module's stated
    // invariant is that worktree failure degrades to the parent's directory
    // (`worktree.rs:14-16`), so the fallback is correct — but a silent fallback
    // would hide a deleted tree, hence the `warn`.
    let child_dir = resolve_child_dir(
        agent_id,
        resolved.worktree_path.as_deref(),
        context.working_dir(),
    );

    // #1206: rebuild the handle for the tree this resume CONTINUES, so the
    // exit block settles it exactly as a spawn exit does. Before this the
    // resume adapter passed `worktree: None`, which made the settle a no-op on
    // every resumed child: the tree stayed on disk forever and the parent was
    // told nothing.
    //
    // `from_record`, never `create` — `create` cuts a FRESH tree, which would
    // abandon exactly the work the resume exists to continue.
    //
    // ONLY when the child actually runs in the recorded tree. `resolve_child_dir`
    // falls back to the caller's directory when the recorded tree is gone, and
    // in that case the child is not in its tree and there is nothing to settle;
    // settling a stale registration would be a removal of something this run
    // never used.
    //
    // The BASE is the one field the tree cannot answer for itself, so it comes
    // off the record. A legacy record has none, which `from_record` turns into
    // `has_work() == true` — over-cautious on purpose (see its doc): we do not
    // know, so we keep the tree and say so.
    let recorded_base = crate::brain::agent::service::work_status::WorkStatus::read(agent_id)
        .and_then(|status| status.worktree_base);
    let worktree = match resolved.worktree_path.as_deref() {
        Some(recorded) if std::path::Path::new(recorded) == child_dir.as_path() => {
            crate::brain::tools::subagent::worktree::from_record(
                agent_id,
                &child_dir,
                recorded_base.as_deref(),
            )
        }
        _ => None,
    };

    // #1186: the plan this child was delegated, restored from its durable
    // record (#1080 keeps it across the restart that makes the resume
    // necessary).
    //
    // Two things were lost with it. `resume_child` never set
    // `with_plan_session_override`, so the child's plan tool resolved its OWN
    // — empty — plan and refused every verb: a delegated child came back with
    // no plan access at all. And its exit released no delegation, so the owner
    // stayed locked out of `plan start`/`complete` until the stale window
    // expired. The value is read HERE because the engine below needs it.
    let plan_session = manager.get_plan_session(agent_id);

    let child_service = {
        let provider = if let Some(ref provider_name) = effective_provider_name {
            match crate::brain::provider::create_provider_by_name(&config, provider_name).await {
                Ok(p) => {
                    let source = match child.source {
                        ProviderSource::PerCall => "per-call",
                        ProviderSource::Config => "config",
                    };
                    tracing::info!("Resumed sub-agent using {source} provider '{provider_name}'");
                    p
                }
                Err(e) => {
                    tracing::warn!(
                        "Sub-agent provider '{}' failed: {e}, falling back to parent",
                        provider_name
                    );
                    crate::brain::provider::create_provider(&config)
                        .await
                        .map_err(|e| {
                            ToolError::Execution(format!("Failed to create provider: {}", e))
                        })?
                }
            }
        } else {
            crate::brain::provider::create_provider(&config)
                .await
                .map_err(|e| ToolError::Execution(format!("Failed to create provider: {}", e)))?
        };

        // Rebuild the child's registry from its FROZEN grant (#1173, fixes F2):
        // resume used to hand back a full General registry regardless of how the
        // child was originally spawned, silently widening an explore-style child
        // into full write access.
        //
        // #1079: the grant alone is NOT enough. The spawn path additionally
        // strips a child whose PARENT is in Plan-mode Editing (#649), and that
        // strip was never recorded — so a resume of such a child restored
        // write+bash. We re-derive it here against the child's recorded PARENT
        // session, which is the session whose plan state governs it (the child's
        // own session is fresh and resolves to NoPlan). Re-deriving rather than
        // freezing the decision is deliberate: if the parent has LEFT Editing
        // since the spawn, the child legitimately regains write access, and a
        // frozen `read_only: true` would have locked it out for life.
        //
        // The plan-review exception comes from the persisted typed flag (#1075),
        // never from the child's label — the label is free text the model wrote.
        let plan_review = manager.get_plan_review(agent_id).unwrap_or(false);
        let grant = if plan_review {
            AgentGrant::plan_review_worker(
                manager.get_read_only(agent_id).unwrap_or(false),
                manager.get_include_brain(agent_id).unwrap_or(false),
                manager.get_allow_nested(agent_id).unwrap_or(true),
            )
        } else {
            AgentGrant::new(
                manager.get_read_only(agent_id).unwrap_or(false),
                manager.get_include_brain(agent_id).unwrap_or(false),
                manager.get_allow_nested(agent_id).unwrap_or(true),
            )
        };
        let governing_session = manager
            .get_parent_session_id(agent_id)
            // A child always records its parent; the caller's own session is
            // the correct fallback because `resolve` above only ever admits a
            // caller into its OWN children.
            .unwrap_or(context.session_id);
        let child_registry = build_child_registry_gated(
            parent_registry,
            manager,
            governing_session,
            &grant,
            plan_review,
        )
        .await;
        if grant.read_only {
            tracing::info!(
                "Resumed sub-agent {agent_id} holds a read-only grant: \
                 registry rebuilt restricted (#1173)"
            );
        }

        let include_brain = manager.get_include_brain(agent_id).unwrap_or(false);
        let system_brain = brain::child_system_brain(
            include_brain,
            &child_dir,
            subagent_model.as_deref(),
            effective_provider_name.as_deref(),
        );

        let mut builder =
            crate::brain::agent::AgentService::new(provider, service_context, &config)
                .await
                .with_tool_registry(child_registry)
                .with_auto_approve_tools(true)
                // #1186: the SAME plan the spawn path pointed the child at.
                // Without this a resumed delegated child's plan tool resolved
                // its own fresh session, found no plan, and refused.
                .with_plan_session_override(plan_session)
                // #1108: the child's own tree, not the caller's.
                .with_working_directory(child_dir.clone())
                // #129: a resumed child is still headless (owner ruling C).
                .with_headless(true)
                // #1247: and still a CHILD session — a resumed child runs the
                // same turn loop and owes its parent the same mid-run progress
                // nudge (#1245). Without this the flag would be set on the
                // spawn path only, and every `tell`-resumed child would go
                // silent past the threshold again.
                .with_child_session(true)
                // #1121: the resumed child's tool loop drains the same steering
                // channel the parked branch reads, so a message lands between tool
                // iterations rather than waiting for the child to park.
                .with_message_queue_callback(Some(std::sync::Arc::new(
                    move |session_id: uuid::Uuid| {
                        let rx = rx_for_callback.clone();
                        Box::pin(async move {
                            if session_id != cb_session_id {
                                return None;
                            }
                            // try_lock, NEVER lock().await: this runs inside the
                            // child's tool loop and must not block
                            // (MessageQueueCallback contract). Losing the race just
                            // defers delivery by one iteration.
                            let mut guard = rx.try_lock().ok()?;
                            let text = guard.try_recv().ok()?;
                            Some(crate::brain::agent::QueuedUserMessage {
                                context_text: text.clone(),
                                display_text: text,
                                origin: crate::brain::agent::PushOrigin::Ingress,
                                bg_meta: None,
                                history_text: None,
                            })
                        })
                    },
                )));

        if let Some(brain) = system_brain {
            builder = builder.with_system_brain(brain);
        }

        Arc::new(builder)
    };

    // #129: a resumed child is still a headless session — re-assert the
    // final-message law on every resume (the original spawn's preamble was
    // consumed by the first run's context). #859: same answer channel too — a
    // resumed child is just as able to park for an answer as a fresh one.
    //
    // The READ-ONLY capability note is re-asserted as well, because this path
    // used to DROP it: a restricted child resumed after a restart was handed a
    // prompt whose only mention of its toolset was the absence of tools, which
    // reads as a broken registry rather than a grant.
    //
    // Stacked HERE, below `resolve` and below the grant read, and that ordering
    // is the whole point: a child that outlived the process is rehydrated BY
    // `resolve`, so reading its grant any earlier returns `None` and silently
    // drops the note — the very bug this block exists to fix.
    //
    // The LEAN-BRAIN note is deliberately NOT re-asserted. The child's own
    // context already carries whichever note its first turn received, and
    // inventing the opposite on resume could contradict it — a resumed
    // `include_brain: true` child would be told it has no brain files while
    // holding them. `include_brain` is therefore passed as `true` here: it only
    // suppresses the lean note, and the real value is applied to the brain
    // itself by `child_system_brain` above.
    //
    // The read-only grant is re-read from the manager rather than carried out of
    // the block above: `grant` is scoped to it, and the value is identical — it
    // was built from this very call. Resolve has already run either way, which is
    // the ordering that matters.
    let notes = brain::child_prompt(manager.get_read_only(agent_id).unwrap_or(false), true, "");
    let full_prompt = brain::stack_child_prompt(&notes, prompt);

    // Delivery identity (#1197): on natural completion the parent must be woken
    // even though nobody registered a waiter for this resume.
    let parent_of_child = manager.get_parent_session_id(agent_id);
    let child_label = manager.get_label(agent_id);

    // Everything the runtime needs, and nothing it must not know about: the
    // round owns the loop, the status record and every settle.
    start_resume(
        manager.clone(),
        ResumeRun {
            // Coercion at the literal: `Arc<AgentService>` → `Arc<dyn
            // ChildRunner>` (#1118). Unsized-coercion sites need the target
            // type visible, hence the annotation.
            child_service: child_service as Arc<dyn ChildRunner>,
            session_id,
            agent_id: agent_id_str,
            parent_session_id: parent_of_child,
            label: child_label,
            model_override: subagent_model,
            full_prompt,
            cancel_token,
            input_rx,
            plan_session,
            // #1206: `Some` when the child runs in the tree its spawn cut, so
            // a clean resumed tree is returned on exit; `None` when it is not,
            // which keeps the settle a no-op rather than removing a tree this
            // round never used.
            worktree,
            // #1205: `resolve_child_dir`'s own answer — the tree when it
            // survives, the caller's directory otherwise. Never
            // `std::env::current_dir()`: the daemon's cwd is a peer lane's
            // checkout, and stamping its `head_sha` here would be a fabricated
            // observation.
            evidence_cwd: Some(child_dir),
        },
    );

    Ok(ToolResult::success(format!(
        "Resumed sub-agent {} with new prompt:\n{}",
        agent_id, prompt
    )))
}
