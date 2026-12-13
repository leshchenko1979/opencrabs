//! spawn_agent tool — creates a child agent with forked context.
//!
//! The host half of the spawn seam (#1111): input parsing, grant resolution,
//! the plan-gate strip, the child registry build and the engine construction.
//! The child's run loop lives in
//! [`subagent::spawn`](crate::brain::tools::subagent::spawn), which this module
//! hands a plain `ChildLaunch`.
//!
//! The engine is the one upward arrow the extraction keeps: it is a runtime
//! type the child loop drives, not a tool-framework type. It crosses the seam
//! behind the `ChildRunner` trait (#1118) — the runtime sees
//! `Arc<dyn ChildRunner>`, never the concrete engine name.

use super::{brain, build_child_registry_gated};
use crate::brain::agent::service::work_status::AgentGrant;
use crate::brain::tools::error::{Result, ToolError};
use crate::brain::tools::subagent::live_cap_refusal;
use crate::brain::tools::subagent::manager::SubAgentManager;
use crate::brain::tools::subagent::map_deprecated_agent_type;
use crate::brain::tools::subagent::provider_pair::{self, ProviderSource};
use crate::brain::tools::subagent::runner::ChildRunner;
use crate::brain::tools::subagent::spawn::{ChildLaunch, launch_child, live_cap};
use crate::brain::tools::subagent::worktree;
use crate::brain::tools::r#trait::{Tool, ToolCapability, ToolExecutionContext, ToolResult};
use async_trait::async_trait;
use serde_json::Value;
use std::sync::Arc;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

pub struct SpawnAgentTool {
    manager: Arc<SubAgentManager>,
    parent_registry: Arc<crate::brain::tools::ToolRegistry>,
}

impl SpawnAgentTool {
    pub fn new(
        manager: Arc<SubAgentManager>,
        parent_registry: Arc<crate::brain::tools::ToolRegistry>,
    ) -> Self {
        Self {
            manager,
            parent_registry,
        }
    }
}

#[async_trait]
impl Tool for SpawnAgentTool {
    fn name(&self) -> &str {
        "spawn_agent"
    }

    fn description(&self) -> &str {
        "Spawn a subagent (sub-agent / child agent) for work that would otherwise burn this \
         session's context: long-running or multi-source research, bulk file processing, or \
         code development across several files. It gets its own session, runs in the \
         background, and is resumable by id. Do NOT spawn for a single command, one file \
         read, or a one-line edit — delegating costs more than doing. Independent items can \
         run in parallel. Returns an agent_id. Reading it back: the completion \
         wake is the normal path — you are woken with its result. Mid-run, the child reports \
         via report_progress and you read it with status <id>; steer a running child \
         with tell <id>, and continue one that ended its turn with the same tell <id> — it \
         starts the child again with your text. status with a wait_secs is the EXCEPTION, for \
         a genuine precondition, never to wait for work you will be woken for. A child that \
         goes QUIET is watched too: when it has recorded no activity for ten minutes — no \
         tool call, no report_progress line — the daemon tells you in your own context, \
         unprompted, and says whether its run task is still executing — you will be told, so \
         do not poll it and do not spawn a replacement for work that is still running. \
         There is also a hard cap on how many children this session may have ALIVE at once \
         (`[agent] max_live_subagents`, default 8): a spawn past it is refused with the \
         current count, so cancel one you no longer need before spawning more. Finished \
         children (completed / failed / cancelled) hold no slot. \
         \n\nProvider and model resolution (highest priority first): \
         (1) the optional `provider` / `model` parameters on THIS call, \
         (2) the user's config.toml `[agent]` keys `subagent_provider` / `subagent_model`, \
         (3) the parent session's provider with that provider's default model. \
         Use the per-call params when a single skill orchestrates multiple steps that each \
         want a different model (for example: plan with one model, code with another, review \
         with a third). Use the config keys when every sub-agent in the session should share \
         the same routing. Use no override to let the child inherit the parent."
    }

    fn input_schema(&self) -> Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "prompt": {
                    "type": "string",
                    "description": "The task/instruction for the child agent to execute"
                },
                "label": {
                    "type": "string",
                    "description": "Short human-readable label for this sub-agent (e.g., 'refactor-auth', 'test-runner')"
                },
                "allow_nested": {
                    "type": "boolean",
                    "description": "Whether THIS CHILD may spawn further sub-agents or background tasks (#1195). Default true. Set false for pure workers: any spawn_agent call it makes is refused, and its long bash commands run attached instead of detached. Plan workers are always spawned with false."
                },
                "read_only": {
                    "type": "boolean",
                    "description": "Spawn this child with a read-restricted tool registry (#1173): file reads, glob/grep/ls and web research only — no writes, no bash, no spawning. Use for exploration, code review, and research children. Omit or false for a full-capability worker (still minus recursive/dangerous tools)."
                },
                "include_brain": {
                    "type": "boolean",
                    "description": "Whether to pre-inject workspace brain files (SOUL.md, USER.md, AGENTS.md) into the child agent (#145). Default false (lean execution — sub-agents query workspace files on demand via load_brain_file). Set true when delegating full co-worker tasks that need immediate ambient access to all workspace rules and personality."
                },
                "provider": {
                    "type": "string",
                    "description": "Optional provider override for THIS spawn (e.g., 'zhipu', 'openrouter', 'custom:my-provider'). Highest precedence — overrides config.agent.subagent_provider and parent inheritance. Use to route this single sub-agent differently from the global subagent config."
                },
                "model": {
                    "type": "string",
                    "description": "Optional model override for THIS spawn (model id as the chosen provider accepts it, e.g., 'glm-5', 'deepseek-coder'). Highest precedence — overrides config.agent.subagent_model. Pair with `provider` when the model lives on a provider other than the parent session's."
                },
                "plan_session": {
                    "type": "string",
                    "description": "Optional session UUID whose plan state this child RESOLVES (#908). When set, the child's plan tool reads that session's plan files (JSON, design .md, markers) instead of its own — the child's own session stays fresh. This is a state-routing key ONLY: on its own it grants no plan access, and a child spawned with just `plan_session` is refused by the plan tool entirely (it does the work and reports; the parent records the verdict). To actually hand the child the checklist, pass `delegate_plan: true` as well."
                },
                "delegate_plan": {
                    "type": "boolean",
                    "description": "Hand this child OWNERSHIP of the plan named by `plan_session` (#1182). Requires `plan_session` — without it the spawn is refused with a named error. A delegated child may `show_plan` (read the checklist and its statuses), `start` (claim a task) and `complete` (record a task's verdict, only for a task it started). It may NOT `init`, `add_tasks`, `add_task`, `approve`, `grant_autonomy`, `revoke_autonomy` or `discard` — those stay with the owning session, so no child can approve a design you never saw or shred the plan it was given. While the delegation is live the owning session cannot transition the plan (it is told who holds it); it reclaims control automatically once the child's heartbeat goes quiet for `[agent] plan_delegation_stale_secs` (default 900). Default false: a plain worker that reports and lets the parent tick the boxes."
                }
            },
            "required": ["prompt"]
        })
    }

    fn capabilities(&self) -> Vec<ToolCapability> {
        vec![ToolCapability::SystemModification]
    }

    fn requires_approval(&self) -> bool {
        true
    }

    async fn execute(&self, input: Value, context: &ToolExecutionContext) -> Result<ToolResult> {
        // Nesting enforcement (#1195): children spawned with allow_nested=false
        // are pure workers. Root / unmanaged sessions pass freely.
        if let Some(ref mgr) = context.subagent_manager
            && !mgr.nesting_allowed_for_session(context.session_id)
        {
            return Ok(ToolResult::error(
                "refused: this agent was spawned without nesting permissions \
                 (allow_nested=false) and may not spawn further sub-agents"
                    .to_string(),
            ));
        }
        let prompt = input
            .get("prompt")
            .and_then(|v| v.as_str())
            .ok_or_else(|| ToolError::InvalidInput("'prompt' is required".into()))?
            .to_string();

        let label = input
            .get("label")
            .and_then(|v| v.as_str())
            .unwrap_or("sub-agent")
            .to_string();

        // Resolve the child's capability grant (#1173). Explicit `read_only`
        // wins; a deprecated typed `agent_type` maps to its historical
        // effective grant (loudly); anything else defaults to full access.
        // Nesting grant (#1195): absent = true (backward compatible). A
        // non-boolean is a hard error, mirroring read_only above.
        let allow_nested = match input.get("allow_nested") {
            None | Some(serde_json::Value::Bool(_)) => input
                .get("allow_nested")
                .and_then(|v| v.as_bool())
                .unwrap_or(true),
            Some(_) => {
                return Ok(ToolResult::error(
                    "'allow_nested' must be a boolean (true = child may nest spawns/detach, false = pure worker)"
                        .to_string(),
                ));
            }
        };

        // A non-boolean `read_only` is a hard error, not a silent default —
        // the caller asked for a specific capability and must not get a
        // different one because of a type mistake.
        let explicit_read_only = match input.get("read_only") {
            Some(v) => Some(v.as_bool().ok_or_else(|| {
                ToolError::InvalidInput(
                    "'read_only' must be a boolean (true = restricted registry, false = full)"
                        .into(),
                )
            })?),
            None => None,
        };

        // Brain pre-injection flag (#145): absent = false (lean default).
        // Non-boolean is a hard error.
        let include_brain = match input.get("include_brain") {
            None | Some(serde_json::Value::Bool(_)) => input
                .get("include_brain")
                .and_then(|v| v.as_bool())
                .unwrap_or(false),
            Some(_) => {
                return Ok(ToolResult::error(
                    "'include_brain' must be a boolean (true = pre-inject workspace brain, false = lean)"
                        .to_string(),
                ));
            }
        };
        // The plan-review exception (#1075): a WRITE PRIVILEGE, read from the
        // TRUSTED execution context — never from `input`. The tool schema is
        // model-authored, so a privilege a model could request by emitting
        // `{"plan_review": true}` would be the very defect #1075 closed, with
        // the string swapped for a boolean. `context.plan_review_worker` is set
        // by code, in the one caller that legitimately mints this worker (the
        // plan card's Review button). A `plan_review` key in the model's tool
        // input is ignored by construction: nothing reads it.
        let plan_review = context.plan_review_worker;

        let deprecated_raw = input
            .get("agent_type")
            .and_then(|v| v.as_str())
            .map(str::to_string);
        let (read_only, deprecation_note) = match (explicit_read_only, deprecated_raw) {
            (Some(ro), _) => (ro, None),
            (None, Some(raw)) => {
                let grant = map_deprecated_agent_type(&raw).map_err(ToolError::InvalidInput)?;
                tracing::warn!(
                    "spawn_agent called with deprecated agent_type='{raw}'; \
                     mapped to read_only={grant}. Pass read_only explicitly (#1173)."
                );
                (
                    grant,
                    Some(format!(
                        "Deprecated agent_type '{raw}' resolved to read_only={grant}; pass read_only explicitly."
                    )),
                )
            }
            (None, None) => (false, None),
        };

        // Optional plan-state override (#908 option A): plan-driven
        // execution hands the child the PARENT's session id so the worker's
        // plan tool resolves the parent's checklist while the worker session
        // itself stays fresh. A malformed UUID is a hard error — silently
        // falling back to the child's own session would let the worker run
        // against an empty plan and report success on nothing.
        let plan_session_override = match input
            .get("plan_session")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(raw) => Some(uuid::Uuid::parse_str(raw).map_err(|e| {
                ToolError::InvalidInput(format!("'plan_session' must be a valid UUID: {e}"))
            })?),
            None => None,
        };

        // Whole-plan delegation (#1182): the child OWNS the plan it is handed,
        // so its `plan` tool may read and drive `start`/`complete` instead of
        // being refused outright. Only meaningful beside `plan_session` — the
        // override is what names WHICH plan — so the pairing is validated here
        // rather than silently ignored: a delegation with no plan to delegate
        // would otherwise look granted and behave like a plain worker.
        let delegate_plan = match input.get("delegate_plan") {
            None | Some(serde_json::Value::Bool(_)) => input
                .get("delegate_plan")
                .and_then(|v| v.as_bool())
                .unwrap_or(false),
            Some(_) => {
                return Ok(ToolResult::error(
                    "'delegate_plan' must be a boolean (true = this child owns the plan's \
                     checklist, false = plain worker)"
                        .to_string(),
                ));
            }
        };
        if delegate_plan && plan_session_override.is_none() {
            return Ok(ToolResult::error(
                "'delegate_plan' requires 'plan_session': there is no plan to delegate \
                 without a plan session id. Pass the owning session's UUID as \
                 'plan_session', or drop 'delegate_plan' to spawn a plain worker."
                    .to_string(),
            ));
        }

        // Live-child admission cap (#1084). Placed here — after every input
        // check above, and above session creation, the worktree cut and the
        // spawn task: a refusal must cost nothing, and this is the last moment
        // at which nothing has been created. Nothing below this line runs
        // unless a slot was granted, so a malformed call still gets its own
        // error rather than a cap refusal it cannot act on.
        //
        // Counted on `self.manager` — the SAME roster the child is inserted
        // into at the bottom of this function — and scoped to this session's
        // own children, because the remedies named in the refusal
        // (`status`, `cancel`) resolve ids through `resolve`, which refuses a
        // child whose parent is another session. A process-wide count would
        // refuse a parent for slots it cannot free.
        //
        // `try_admit_child` also RESERVES the slot, because a parallel tool
        // batch can run several spawns at once and each would otherwise read
        // the same live count and all admit. The guard is held for the rest of
        // this call and released by its `Drop` — on the success path AND on
        // every `?` exit below — so a failed spawn never eats a slot.
        //
        // Held as `let _admission` (not a bare `_`), so the guard lives to the
        // end of the function: the register-before-spawn change at the bottom
        // of this function (#1082) then merges without touching this block.
        // The reservation therefore outlives `insert` by the receipt-formatting
        // tail, which over-counts by one for a few microseconds — the safe
        // direction (a spurious refusal, never a spurious admission).
        let cap = live_cap();
        let _admission = match self.manager.try_admit_child(context.session_id, cap) {
            Ok(guard) => guard,
            Err(occupancy) => {
                return Ok(ToolResult::error(live_cap_refusal(cap, occupancy)));
            }
        };

        // We need a ServiceContext to create a session for the child
        let service_context = context
            .service_context
            .as_ref()
            .ok_or_else(|| ToolError::Execution("No service context available".into()))?
            .clone();

        // Create a new session for the child agent. It records the spawning
        // lane's own session id as its parent (#192), so a child uuid resolves
        // back to the lane that owns it in one query — instead of notifying a
        // black hole or being reconstructed from a status file a restart may
        // have replaced.
        // The child's frozen grant goes onto its own row, not just the
        // in-memory `SubAgent`: after a restart the row is the only durable
        // record of what the child was allowed, and "how many children ran with
        // the workspace brain" becomes one query instead of a string-match
        // against a child's first message.
        let session_service = crate::services::SessionService::new(service_context.clone());
        let child_session = session_service
            .create_child_session(
                Some(format!("subagent: {}", label)),
                None,
                None,
                None,
                context.session_id,
                // The DECLARED grant, not `effective_read_only`: the plan-gate
                // strip is re-derived on every registry build so a child whose
                // parent leaves Editing later regains write access (#1079).
                // Persisting the stripped value would freeze a temporary
                // restriction into the child's permanent record.
                crate::services::session::ChildGrant {
                    include_brain,
                    read_only,
                },
            )
            .await
            .map_err(|e| ToolError::Execution(format!("Failed to create child session: {}", e)))?;

        let child_session_id = child_session.id;
        let agent_id = SubAgentManager::generate_id();

        // Record the child→parent edge in the delivery router (#192), BEFORE
        // the child can run. A child session owns no channel, so anything
        // addressed to it must be redirected to the lane that spawned it —
        // otherwise the push parks forever and is re-offered at every boot
        // (measured: 5 pushes to one `subagent:` session, 49h). Registering
        // here covers a child spawned in THIS process; `seed_child_parents`
        // covers the ones a previous process left behind.
        crate::brain::agent::service::session_routes::register_child_parent(
            child_session_id,
            context.session_id,
        );

        // Record the delegation on the PLAN (#1182), before the child can run.
        // The stamp has to exist before the child's first `plan` call, or that
        // call sees "no delegation recorded" and refuses a child that was
        // legitimately granted the plan. Stamped through the shared store so
        // the write is serialised with every other plan mutation.
        if delegate_plan && let Some(plan_sid) = plan_session_override {
            let delegate_id = child_session_id;
            let stamped = crate::utils::plan_files::mutate_plan(plan_sid, move |plan| {
                let Some(current) = plan.as_mut() else {
                    return Err(
                        "cannot delegate: the plan session has no live plan to delegate"
                            .to_string(),
                    );
                };
                current.delegated_to = Some(crate::tui::plan::DelegatedExecutor::new(delegate_id));
                current.updated_at = chrono::Utc::now();
                Ok(())
            })
            .await;
            if let Err(e) = stamped {
                return Ok(ToolResult::error(format!(
                    "Could not record the plan delegation: {e}. The child was not started."
                )));
            }
            tracing::info!(
                "Plan {plan_sid}: delegated to child session {child_session_id} (agent {agent_id})"
            );
        }
        // Cut before the child is built so its working directory can point at
        // the new tree from the first turn.
        let worktree = worktree::create(&context.working_dir(), &agent_id);

        // Persist the INVARIANT half of a delegated child's brief (#1182).
        //
        // The spawn prompt below is a one-shot injection into the child's first
        // message, so the child's first compaction eats it — and with it the
        // rules, the working directory and the task text, none of which can be
        // re-derived from the plan file. Writing them beside the plan here is
        // what lets `decorate_compaction_summary` replay them verbatim into
        // every later summary.
        //
        // Best-effort: a failed write must not abort a spawn that is otherwise
        // sound. The cost of the failure is that this child's post-compaction
        // context is thinner than it should be, not that the work cannot start.
        if delegate_plan && let Some(plan_sid) = plan_session_override {
            let child_dir = worktree
                .as_ref()
                .map(|w| w.path.clone())
                .unwrap_or_else(|| context.working_dir());
            let md_path = crate::utils::plan_files::plan_md_path(plan_sid).await;
            let md_path = md_path.exists().then_some(md_path);
            let plan_title = crate::utils::plan_files::load_plan(plan_sid)
                .await
                .map(|p| p.title)
                .unwrap_or_default();
            let invariant = crate::brain::tools::plan_tool::build_delegation_invariant(
                &plan_title,
                md_path.as_deref(),
                &child_dir,
                &prompt,
            );
            if let Err(e) = crate::utils::plan_files::write_plan_brief(plan_sid, &invariant).await {
                tracing::warn!(
                    "Plan {plan_sid}: could not persist the delegated brief ({e}); this \
                     child's post-compaction context will lack its spawn rules"
                );
            }
        }

        // Create cancel token and input channel for the child
        let cancel_token = CancellationToken::new();
        let (input_tx, input_rx) = mpsc::unbounded_channel::<String>();
        // #1121: the receiver is shared between the child's parked branch and
        // the child engine's queue callback, which is what lets a `tell` reach
        // a child that is still MID-ROUND rather than only one that has already
        // parked. One receiver, one lock: neither side can consume a
        // message the other was meant to see.
        let input_rx = std::sync::Arc::new(tokio::sync::Mutex::new(input_rx));
        let rx_for_callback = input_rx.clone();
        let cb_session_id = child_session_id;

        // Per-call provider / model overrides, read from the tool
        // call's input. Precedence (issue #152): per-call > config >
        // parent inheritance. Empty strings are treated as unset so an
        // optional schema field passed as "" doesn't accidentally
        // resolve to an invalid provider name.
        let call_provider = input
            .get("provider")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let call_model = input
            .get("model")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);

        // Load config and extract model override before entering block scope
        let config = crate::config::Config::load()
            .map_err(|e| ToolError::Execution(format!("Config load failed: {}", e)))?;
        // Precedence: per-call > config > parent default, for provider and
        // model alike; the winning value is normalised so "custom:<name>"
        // or "<provider>/<model>" resolves to the provider it names (#1316).
        // When the model is None the child uses its provider's default.
        let child =
            provider_pair::child_pair(&config, call_provider.as_deref(), call_model.as_deref());
        let model_override = child.model.clone();
        let effective_provider_name = child.provider.clone();

        // Resolve the child's capability grant ONCE, before anything is built
        // (#1075, #1079). The registry and the persisted status file must
        // describe the SAME child: recording a grant derived from the caller's
        // `read_only` alone, while the registry had additionally been stripped
        // for an Editing parent, is precisely the drift that let the resume
        // path hand a stripped child its write tools back.
        let grant = if plan_review {
            AgentGrant::plan_review_worker(read_only, include_brain, allow_nested)
        } else {
            AgentGrant::new(read_only, include_brain, allow_nested)
        };

        // What the child will ACTUALLY be able to do: the caller's grant OR the
        // #649 Editing-parent strip. Needed out here for the two pieces of PROSE
        // that describe the child — the capability note it reads and the
        // `Access:` line its parent reads — because both must describe the
        // registry it really holds, not the grant it asked for (#1075).
        //
        // Deliberately NOT folded into `grant`: the strip is re-derived on
        // every registry build, so a child whose parent leaves Editing later
        // regains write access (#1079), and freezing it into the persisted
        // grant would lock it out for life. `build_child_registry_gated` makes
        // the same decision again for the registry itself — it stays the single
        // authority for what the child can DO; this value only decides what we
        // SAY about it.
        let effective_read_only = read_only
            || crate::brain::tools::plan_gate::editing_parent_strips(
                context.session_id,
                plan_review,
            )
            .await;

        // Build a minimal AgentService for the child
        let child_service = {
            // Use the resolved per-call/config provider if any,
            // otherwise inherit parent's. The fallback-on-failure
            // path keeps a typo in the override from breaking the
            // spawn entirely — same shape as the prior config-only
            // resolution.
            let provider = if let Some(ref provider_name) = effective_provider_name {
                match crate::brain::provider::create_provider_by_name(&config, provider_name).await
                {
                    Ok(p) => {
                        let source = match child.source {
                            ProviderSource::PerCall => "per-call",
                            ProviderSource::Config => "config",
                        };
                        tracing::info!("Sub-agent using {source} provider '{provider_name}'");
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
                    .map_err(|e| {
                        ToolError::Execution(format!("Failed to create provider: {}", e))
                    })?
            };

            // Build the child's tool registry through the ONE gated
            // constructor (#1075, #1079). It applies, in order: the base child
            // registry, the caller's `read_only` grant, and the #649
            // Editing-parent strip unless this child is the typed plan-review
            // worker. The grant passed here is the SAME value persisted below,
            // so a resume rebuilds what the child actually ran with.
            let child_registry = build_child_registry_gated(
                &self.parent_registry,
                &self.manager,
                // The child's own session is fresh and resolves to NoPlan, so
                // the PARENT's plan state is the one that governs it (#649).
                context.session_id,
                &grant,
                // Typed, from the grant — never `label == PLAN_REVIEW_LABEL`.
                grant.plan_review,
            )
            .await;

            // A private checkout for this child (#1151). A fan-out spawns
            // several at once against one tree, so they collide by
            // construction rather than by coincidence. `None` is a normal
            // outcome — outside a repository, or if git refuses — and means
            // the child works where it always did.
            let child_dir = worktree
                .as_ref()
                .map(|w| w.path.clone())
                .unwrap_or_else(|| context.working_dir());

            let system_brain = brain::child_system_brain(
                include_brain,
                &child_dir,
                model_override.as_deref(),
                effective_provider_name.as_deref(),
            );

            let mut agent =
                crate::brain::agent::AgentService::new(provider, service_context.clone(), &config)
                    .await
                    .with_tool_registry(child_registry)
                    .with_auto_approve_tools(true) // children auto-approve (parent already approved spawn)
                    .with_working_directory(child_dir)
                    // #129: a sub-agent is a headless session (owner ruling C)
                    // — backstop flag so interactive-only tools hard-error.
                    .with_headless(true)
                    // #1247: and it is a CHILD session, declared here because
                    // this is the one place a child's service is built. The
                    // turn loop reads this flag to decide the mid-run progress
                    // nudge (#1245); inferring it from `subagent_manager`
                    // answered "no" for every child, because that handle is
                    // only wired on root-side constructors.
                    .with_child_session(true)
                    // #1121: the child's tool loop drains the SAME steering
                    // channel the parked branch reads, so a `tell` is delivered
                    // between tool iterations instead of only after the child
                    // parks. Without this the sender had exactly one
                    // consumer, and it was unreachable mid-round.
                    .with_message_queue_callback(Some(std::sync::Arc::new(
                        move |session_id: uuid::Uuid| {
                            let rx = rx_for_callback.clone();
                            Box::pin(async move {
                                if session_id != cb_session_id {
                                    return None;
                                }
                                // try_lock, NEVER lock().await: this runs inside
                                // the child's tool loop and must not block
                                // (MessageQueueCallback contract). Losing the
                                // race just defers delivery by one iteration.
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
                    )))
                    .with_plan_session_override(plan_session_override)
                    // #1182: the child OWNS this plan's checklist. Stamped
                    // from the validated input above, never read back out of
                    // tool JSON by the plan tool itself.
                    .with_plan_delegate(delegate_plan.then_some(child_session_id));

            if let Some(brain) = system_brain {
                agent = agent.with_system_brain(brain);
            }

            Arc::new(agent)
        };

        // Typed preambles are gone (#1173, Proposal B): a restricted child
        // gets one factual capability line derived from its actual grant —
        // no role-play text that could drift from what the registry truly
        // allows. Full-access children receive just the task.
        // #145: stacked capability + lean context note via child_prompt.
        // #129 (owner ruling A): a sub-agent is a headless session — the
        // self-containedness preamble rides on EVERY spawned child prompt,
        // below the capability note and the context note, above the task.
        // `stack_child_prompt` owns that order for spawn AND resume, and
        // appends the task verbatim, so the task is byte-exact by
        // construction.
        let notes = brain::child_prompt(effective_read_only, include_brain, "");
        let full_prompt = brain::stack_child_prompt(&notes, &prompt);

        // #1185: the plan whose delegation this child must RELEASE when it
        // exits, gated exactly like the SET above — a delegation that was never
        // stamped has nothing to release, so a plain worker carries `None` and
        // the runtime's settle block does no plan I/O at all.
        let plan_session = plan_session_override.filter(|_| delegate_plan);

        // #1205: where the harness should OBSERVE this child's work. The tree
        // when one was cut, else the parent's directory — the child really
        // worked in both, so both are honest answers.
        //
        // Deliberately NOT `std::env::current_dir()`: the daemon's cwd on this
        // box is a peer lane's checkout, and stamping another lane's `head_sha`
        // on this child's record is a fabricated observation — worse than an
        // absent one, which every reader already handles.
        let evidence_cwd = Some(
            worktree
                .as_ref()
                .map(|w| w.path.clone())
                .unwrap_or_else(|| context.working_dir()),
        );

        // #965: what the PARENT is told about this child's filesystem. A parent
        // plans against a directory, and a child that got a private checkout is
        // not in the parent's — so the receipt names the branch and path, or
        // says outright that the child shares the parent's tree. Rendered from
        // the handle BEFORE it is moved into `ChildLaunch`, and from
        // `worktree::receipt_line`'s single definition rather than a second
        // `format!` that could name a tree git never made.
        let worktree_line = worktree::receipt_line(worktree.as_ref(), &context.working_dir());

        // Everything below this line is the RUNTIME's job (#1111): the durable
        // status record, roster registration before the task starts, the
        // prompt → wait → prompt loop, and the single settle on every exit.
        // The host half's part ends here, with the child built and its prompt
        // stacked; it hands the runtime the engine behind the `ChildRunner`
        // seam (#1118) plus plain values, so no tool type crosses the line.
        launch_child(
            self.manager.clone(),
            ChildLaunch {
                // Coercion at the literal: `Arc<AgentService>` →
                // `Arc<dyn ChildRunner>` (#1118). Unsized-coercion sites
                // need the target type visible, hence the annotation.
                child_service: child_service as Arc<dyn ChildRunner>,
                child_session_id,
                parent_session_id: context.session_id,
                label: label.clone(),
                task: prompt.clone(),
                full_prompt,
                grant,
                worktree,
                evidence_cwd,
                model_override,
                agent_id: agent_id.clone(),
                plan_session,
                cancel_token,
                input_tx,
                input_rx,
            },
        )
        .map_err(ToolError::Execution)?;

        Ok(ToolResult::success(format!(
            "Spawned sub-agent '{}' with id: {}\nSession: {}\nAccess: {}\nBrain: {}\n{}\n\
             Talk to it: `tell {}` steers a running child, answers one parked mid-round, \
             or starts a finished one again with your text; `status {}` reads its record \
             without waiting; it wakes you with its result when it finishes, so there is \
             nothing to wait for.\nPrompt: {}{}",
            label,
            agent_id,
            child_session_id,
            if effective_read_only {
                "read-only (#1173): reads/search/research only"
            } else {
                "full (minus recursive/dangerous tools)"
            },
            brain::brain_status_label(include_brain),
            worktree_line,
            agent_id,
            agent_id,
            prompt,
            deprecation_note
                .as_deref()
                .map(|n| format!("\nNote: {n}"))
                .unwrap_or_default()
        )))
    }
}
