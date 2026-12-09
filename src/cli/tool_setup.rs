//! Shared agent tool-registry construction.
//!
//! The interactive startup (TUI + channels) and the headless multi-profile
//! cron daemon both need an `AgentService` backed by the same core tools.
//! Keeping the registration in ONE place is what stops the daemon from running
//! cron jobs against an empty registry ("No tools registered" →
//! "Tool not found: bash") and keeps the two entry points from drifting.

use std::sync::Arc;

use crate::brain::tools::registry::ToolRegistry;
use crate::config::Config;
use crate::db::Database;

/// Register the dependency-light CORE agent tools: file ops, shell, search,
/// workflow, memory/brain, session/channel/cron/a2a/config/slash/rename,
/// follow-up, tool discovery, the config-dependent tools, sub-agent
/// orchestration, and RSI. These need only the DB pool + config (managers are
/// created inline and used nowhere else), so both entry points can share one
/// registry definition.
///
/// Browser, channel-send, media, and evolve tools are registered
/// separately by the interactive path — they need managers the daemon lacks.
///
/// `headless` gates the two tools that are meaningless without a live user
/// surface (#129, owner-ruled design in fork issue body, 2026-09-07):
/// - `session_notify` (parks the notification until a turn-end that never
///   comes on a one-shot run; sub-agents report via the harness's
///   final-message relay instead)
/// - `suggest_options` (renders nowhere headless — no TUI, no channel
///   handler to consume the option message)
///
/// Excluding them here is the PRIMARY gate; the tool-level context guard
/// (`ToolExecutionContext.headless` → hard `ToolError`) is the
/// belt-and-braces backstop, so a registration leak fails loudly instead
/// of silently parking a verdict. Interactive callers pass `false`.
pub(crate) fn register_core_agent_tools(
    tool_registry: &Arc<ToolRegistry>,
    db: &Database,
    config: &Config,
    headless: bool,
) -> Arc<crate::brain::tools::subagent::SubAgentManager> {
    use crate::brain::tools::{
        bash::BashTool, code_exec::CodeExecTool, config_tool::ConfigTool, context::ContextTool,
        doc_gen::GenerateDocumentTool, doc_parser::DocParserTool, edit::EditTool, glob::GlobTool,
        grep::GrepTool, http::HttpClientTool, index_search::IndexSearchTool,
        load_brain_file::LoadBrainFileTool, ls::LsTool, notebook::NotebookEditTool,
        pdf_to_images::PdfToImagesTool, plan_tool::PlanTool, read::ReadTool,
        rename_session::RenameSessionTool, session_search::SessionSearchTool,
        slash_command::SlashCommandTool, suggest_options::SuggestOptionsTool,
        web_search::WebSearchTool, write::WriteTool, write_opencrabs_file::WriteOpenCrabsFileTool,
    };
    // Phase 1: Essential file operations
    tool_registry.register(Arc::new(ReadTool));
    tool_registry.register(Arc::new(WriteTool));
    tool_registry.register(Arc::new(EditTool));
    tool_registry.register(Arc::new(crate::brain::tools::hashline::HashlineEditTool));
    tool_registry.register(Arc::new(BashTool));
    tool_registry.register(Arc::new(LsTool));
    tool_registry.register(Arc::new(GlobTool));
    tool_registry.register(Arc::new(GrepTool));
    // Phase 2: Advanced features
    tool_registry.register(Arc::new(WebSearchTool::default()));
    // Still REGISTERED but no longer ADVERTISED (#1127): `execute_code` is
    // absent from `EXTENDED_TOOL_INVENTORY` and from `is_protected_builtin`,
    // so no prompt surface offers it and no RSI pass has to defend it. It
    // stays in the registry because a direct call still works — removing the
    // registration would be a capability change, which is not what the
    // advertising fix was for. `run_code` supersedes it for the chaining job:
    // `execute_code` runs one throwaway snippet in a fresh interpreter, cannot
    // call tools, and returns nothing chainable.
    tool_registry.register(Arc::new(CodeExecTool));
    // CodeMode (#1127): one Python program chaining our tools, so a dependent
    // chain costs one round-trip instead of N. The bound set is the read-only
    // six plus, when the session holds them, the agent/task verbs — see
    // `codemode::bindings`; a program can act, not only read. Two gates, and
    // they answer different questions:
    //   * compile time — the whole module is behind `--features codemode`, so a
    //     build without it carries no monty tree and has no `RunCodeTool` at all;
    //   * run time — `[agent] codemode_enabled`, because a tool that is
    //     advertised but dead (no `monty` worker on this host) is a
    //     phantom-call magnet. The flag defaults to false for that reason.
    #[cfg(feature = "codemode")]
    if config.agent.codemode_enabled {
        tool_registry.register(Arc::new(crate::brain::tools::codemode::RunCodeTool::new(
            config.agent.codemode_timeout_secs,
        )));
        // Read-only git/gh inspection, bound into `run_code` so a program can
        // read a repo or a PR without the whole shell surface. Registered under
        // the SAME gate as `run_code`: it is a CodeMode binding, and its whole
        // value is being callable from a program without a `tool_search` round
        // trip. A host with codemode off has no program to bind it into.
        tool_registry.register(Arc::new(crate::brain::tools::git_gh::GitGhTool));
        // Read-only SQL over a SQLite database, for the same reason and under
        // the same gate. This one is not a convenience: the sandbox has no
        // `import sqlite3` (monty carries no C-extension modules), so without
        // this binding a program has no route to a database at all. It must be
        // REGISTERED — not merely constructible — because the always-bound tier
        // is resolved by name in a real session, and `a_read_only_child_loses_
        // run_code` asserts a child keeps every always-bound tool it declares.
        tool_registry.register(Arc::new(crate::brain::tools::sqlite::SqliteTool));
    }
    tool_registry.register(Arc::new(NotebookEditTool));
    tool_registry.register(Arc::new(DocParserTool));
    tool_registry.register(Arc::new(GenerateDocumentTool));
    tool_registry.register(Arc::new(PdfToImagesTool));
    // Phase 3: Workflow & integration
    // task_manager is deprecated in favor of the plan tool (mode=checklist)
    // and no longer registered, so it leaves the model-facing catalog and
    // tool_search. The TaskTool code stays in place (brain::tools::task) for
    // reference and any out-of-band callers.
    tool_registry.register(Arc::new(ContextTool));
    tool_registry.register(Arc::new(HttpClientTool));
    tool_registry.register(Arc::new(PlanTool));
    // Hybrid index search (built-in FTS5 + vectors + symbol graph, always
    // available). Canonical name `index_search`; the registry still resolves
    // the one-release legacy alias `memory_search` to it (#1214).
    tool_registry.register(Arc::new(IndexSearchTool));
    // On-demand brain file loader — agent fetches USER.md, MEMORY.md etc. only when needed
    tool_registry.register(Arc::new(LoadBrainFileTool));
    // OpenCrabs file writer — agent can edit/append/overwrite any file in ~/.opencrabs/
    tool_registry.register(Arc::new(WriteOpenCrabsFileTool));
    // Session search — hybrid QMD search across all session message history
    tool_registry.register(Arc::new(SessionSearchTool::new(db.pool().clone())));
    // Mission control report — shareable analytics/activity/inbox/schedule the agent can send to a chat
    tool_registry.register(Arc::new(
        crate::brain::tools::mission_control_report::MissionControlReportTool::new(
            db.pool().clone(),
        ),
    ));
    // Channel search — search passively captured channel messages (Telegram groups, etc.)
    tool_registry.register(Arc::new(
        crate::brain::tools::channel_search::ChannelSearchTool::new(
            crate::db::ChannelMessageRepository::new(db.pool().clone()),
        ),
    ));
    // Cron job management — agent can create/list/delete/enable/disable scheduled jobs
    tool_registry.register(Arc::new(
        crate::brain::tools::cron_manage::CronManageTool::new(crate::db::CronJobRepository::new(
            db.pool().clone(),
        )),
    ));
    // Goal management — agent can set/manage its own autonomous session goal,
    // so it can drive multi-turn test/review/fix cycles instead of waiting for
    // the human to type /goal. The post-turn judge already activates on any
    // active goal row, tool-set or slash-set alike.
    tool_registry.register(Arc::new(crate::brain::tools::goal_manage::GoalManageTool));
    // Await — ONE wait verb over three substrates (#1078, merging #344's
    // `await_external` and #692's blocking wait). The park path writes a durable
    // record on the session binding, which both the boot classifier's
    // `awaiting` bucket and the periodic sweep read, so neither a daemon
    // restart nor a completion that never arrives can leave a lane silently
    // comatose. It needs the session-binding repository because the record IS
    // the binding row; the block path needs nothing but the run's captures.
    tool_registry.register(Arc::new(crate::brain::tools::await_tool::AwaitTool::new(
        crate::db::SessionBindingRepository::new(db.pool().clone()),
    )));
    // A2A send — agent can communicate with remote A2A agents
    tool_registry.register(Arc::new(crate::brain::tools::a2a_send::A2aSendTool::new()));
    tool_registry.register(Arc::new(
        crate::brain::tools::profile_list::ProfileListTool::new(),
    ));
    // Tasks list — one roster of sub-agents + detached commands (#1160)
    tool_registry.register(Arc::new(
        crate::brain::tools::tasks_list::TasksListTool::new(),
    ));
    // Task output — read a detached run's capture mid-run or after it finishes (#692)
    tool_registry.register(Arc::new(
        crate::brain::tools::task_output::TaskOutputTool::new(),
    ));
    // Config management (read/write config.toml, commands.toml)
    tool_registry.register(Arc::new(ConfigTool));
    // L1 decision-reuse ring (#1648) — shadow by default; the release-day
    // keep-or-cut evaluation runs on its persisted counters.
    tool_registry.register(Arc::new(
        crate::brain::tools::decide_cached::DecideCachedTool::new(db.pool().clone()),
    ));
    // Slash command invocation (agent can call any slash command)
    tool_registry.register(Arc::new(SlashCommandTool));
    // Session rename — agent can update the current session's title
    tool_registry.register(Arc::new(RenameSessionTool));
    // #129: interactive-surface-only tools. On headless paths (CLI one-shot
    // run, cron daemon execute, sub-agent spawn) neither tool can reach a
    // user: session_notify parks until a turn-end relay that never fires on
    // a one-shot process, and suggest_options renders nowhere. Skipped at
    // registration; the ToolExecutionContext.headless guard backstops.
    if !headless {
        // Follow-up question — agent asks the user a multi-choice question
        // mid-task and blocks until they click an option button.
        tool_registry.register(Arc::new(SuggestOptionsTool));
    }
    // Tool discovery — lets the agent activate extended tools on demand
    // (lazy-tools mode). Holds the registry Arc so it can search all tools;
    // harmless when lazy_tools is off (just one more always-available tool).
    tool_registry.register(Arc::new(
        crate::brain::tools::tool_search::ToolSearchTool::new(tool_registry),
    ));
    // Tools whose availability depends on config / keys (EXA, Brave, image
    // generation, vision/video). Shared with the config watcher so a key added
    // to keys.toml is picked up at runtime with no restart, in the daemon too.
    super::ui::register_config_dependent_tools(tool_registry, config);

    // Phase 5: Multi-agent orchestration. Three verbs, not five: `tell`
    // reaches a child in any state (a finished one is started again), so there
    // is no separate send/resume pair and no state for a parent to inspect
    // before choosing. `status` is the read, `cancel` the stop.
    let subagent_manager = Arc::new(crate::brain::tools::subagent::SubAgentManager::new());
    tool_registry.register(Arc::new(
        crate::brain::tools::subagent_host::SpawnAgentTool::new(
            subagent_manager.clone(),
            tool_registry.clone(),
        ),
    ));
    tool_registry.register(Arc::new(crate::brain::tools::subagent_host::TellTool::new(
        subagent_manager.clone(),
        tool_registry.clone(),
    )));
    tool_registry.register(Arc::new(
        crate::brain::tools::subagent_host::CancelTool::new(subagent_manager.clone()),
    ));
    tool_registry.register(Arc::new(
        crate::brain::tools::subagent_host::StatusTool::new(subagent_manager.clone()),
    ));
    // Cross-session push (issue #1203): needs no manager — deliver_to_session
    // is a free function on the in-process session-route registry.
    // #129: interactive-only — parked notifications die with the process on
    // headless paths (owner ruling C: sub-agents report via the harness's
    // final-message relay, proven live-fire 2026-09-07). Gated with
    // suggest_options above; the context guard backstops both.
    if !headless {
        tool_registry.register(Arc::new(crate::brain::tools::session::SessionNotifyTool));
    }

    tracing::info!("Registered 4 sub-agent tools");

    // Recursive Self-Improvement tools
    tool_registry.register(Arc::new(
        crate::brain::tools::feedback_record::FeedbackRecordTool,
    ));
    tool_registry.register(Arc::new(
        crate::brain::tools::feedback_analyze::FeedbackAnalyzeTool,
    ));
    tool_registry.register(Arc::new(crate::brain::tools::self_improve::SelfImproveTool));
    tracing::info!("Registered 3 recursive self-improvement tools");

    // #1056: the silence watchdog starts here because this is the ONE place a
    // manager is built. #1155 changed what that means: this call REGISTERS the
    // manager in a process-wide roster and starts the loop only once, so the
    // tick sees the children of every manager this process holds — not just the
    // ones this call spawned. A manager built later registers too and joins the
    // same roster. Guarded internally on `Handle::try_current()`, so a test that
    // calls this function starts nothing.
    crate::brain::agent::service::child_watchdog::spawn(subagent_manager.clone());

    subagent_manager
}

/// Register the headless-safe RUNTIME tools that depend only on config + the
/// registry itself (never on live TUI or channel state): user-defined dynamic
/// tools from `tools.toml`, the dynamic-tool manager, and browser automation.
///
/// Every entry point that runs an agent calls this on top of
/// [`register_core_agent_tools`] so the tool set is identical across the TUI,
/// the multi-profile cron daemon, and the one-shot/headless CLI paths. Without
/// it, a cron job under a secondary profile (or a `run`/agent CLI invocation)
/// could not use the user's own `tools.toml` tools or the browser.
///
/// Deliberately EXCLUDED here (and registered only by the interactive path):
/// - **Channel send/connect tools** (`telegram_send`, `*_connect`, ...): they
///   hold live in-process channel state (`TelegramState` etc.) that only exists
///   once a bot is connected, which the daemon never does. Registering them
///   would yield dead tools that always answer "not connected". Cron jobs reach
///   channels through the job's config-based `deliver_to` path instead, which
///   builds its own client from the API key and needs no live state.
/// - **evolve**: binary self-update is owned by the primary daemon;
///   letting concurrent secondary profiles self-update would race on one binary.
pub(crate) fn register_runtime_tools(tool_registry: &Arc<ToolRegistry>, config: &Config) {
    // User-defined dynamic tools from the profile-aware ~/.opencrabs/tools.toml.
    let tools_toml_path = crate::brain::tools::dynamic::DynamicToolLoader::default_path()
        .unwrap_or_else(|| std::path::PathBuf::from("tools.toml"));
    let dynamic_count =
        crate::brain::tools::dynamic::DynamicToolLoader::load(&tools_toml_path, tool_registry);
    if dynamic_count > 0 {
        tracing::info!("Loaded {dynamic_count} dynamic tool(s) from tools.toml");
    }
    // tool_manage — agent can add/remove/reload dynamic tools at runtime.
    tool_registry.register(Arc::new(
        crate::brain::tools::tool_manage::ToolManageTool::new(
            tool_registry.clone(),
            tools_toml_path,
        ),
    ));

    // Browser automation (headless Chrome via CDP). Config-only construction and
    // lazy launch, so it is safe to register everywhere — chrome is spawned on
    // first use, not here.
    #[cfg(feature = "browser")]
    {
        let browser_manager = Arc::new(crate::brain::tools::browser::BrowserManager::new(
            config.browser.clone(),
        ));
        tool_registry.register(Arc::new(
            crate::brain::tools::browser::BrowserNavigateTool::new(browser_manager.clone()),
        ));
        tool_registry.register(Arc::new(
            crate::brain::tools::browser::BrowserScreenshotTool::new(browser_manager.clone()),
        ));
        tool_registry.register(Arc::new(
            crate::brain::tools::browser::BrowserClickTool::new(browser_manager.clone()),
        ));
        tool_registry.register(Arc::new(
            crate::brain::tools::browser::BrowserTypeTool::new(browser_manager.clone()),
        ));
        tool_registry.register(Arc::new(
            crate::brain::tools::browser::BrowserEvalTool::new(browser_manager.clone()),
        ));
        tool_registry.register(Arc::new(
            crate::brain::tools::browser::BrowserContentTool::new(browser_manager.clone()),
        ));
        tool_registry.register(Arc::new(
            crate::brain::tools::browser::BrowserWaitTool::new(browser_manager.clone()),
        ));
        tool_registry.register(Arc::new(
            crate::brain::tools::browser::BrowserFindTool::new(browser_manager.clone()),
        ));
        tool_registry.register(Arc::new(crate::brain::tools::browser::BrowserActTool::new(
            browser_manager.clone(),
        )));
        // web_scrape escalates JS-only pages to a headless render, so it takes a
        // clone of the browser manager here (kept out of CORE_TOOLS, surfaced via
        // tool_search). Registered before BrowserCloseTool consumes the manager.
        tool_registry.register(Arc::new(
            crate::brain::tools::web_scrape::WebScrapeTool::default()
                .with_browser(browser_manager.clone()),
        ));
        tool_registry.register(Arc::new(
            crate::brain::tools::browser::BrowserCloseTool::new(browser_manager),
        ));
        tracing::info!("Browser automation tools registered (10 tools)");
    }
    #[cfg(not(feature = "browser"))]
    {
        let _ = config;
        // No browser to escalate JS shells; web_scrape still serves static pages.
        tool_registry.register(Arc::new(
            crate::brain::tools::web_scrape::WebScrapeTool::default(),
        ));
    }
}

/// Headless-only preamble (#129, owner-ruled design): appended to the system
/// brain on headless paths ONLY (CLI one-shot `run`, cron daemon execute,
/// sub-agent spawn). The user cannot see a headless session's intermediate
/// messages — only the final one — so the agent must make that final message
/// self-contained instead of narrating progress nobody receives.
///
/// Deliberately NOT in AGENTS.md: that file is always-loaded on every surface
/// (TUI, channels), where the directive is wrong — there, intermediate
/// messages ARE visible and narrating progress is correct behaviour. A
/// brain-only rule cannot be headless-scoped; this preamble can.
pub const HEADLESS_PREAMBLE: &str = "\n\n## Headless session\n\nYou are running HEADLESS: the user cannot see your intermediate messages, tool calls, or progress updates — they receive ONLY your final message. That final message must be SELF-CONTAINED: state what was done with the concrete specifics (commit shas, file paths, test results, numbers), anything that failed and why, and what is needed next. Do not ask the user questions mid-task; make the reasonable assumption, state it, finish. Do not use `session_notify` or `suggest_options` — neither can reach a user from here. If you cannot complete the task, your final message is the only report: say what blocked you with the evidence.\n";

/// Appended to a SUB-AGENT's prompt, right after [`HEADLESS_PREAMBLE`] (#859).
///
/// The preamble above says a headless run cannot ask anyone anything, which is
/// true of a plain headless CLI run and false of a sub-agent: a child has a
/// ledger its parent reads, and a child that reports a blocker and ends its
/// turn is continued with `tell` — the same verb that reaches one parked
/// mid-round, so the child has no state to reason about. Kept out of the
/// preamble itself because that constant also rides `cli::commands` and
/// `cli::ui`, which have no parent at all — pointing those at
/// `report_progress` would hand them a tool that refuses them.
pub const SUBAGENT_ANSWER_CHANNEL: &str = "\n\n## Talking to the parent that spawned you\n\nYou DO have a channel back to the parent, and it is not your final message. Two uses, one rule each.\n\n**Routine progress — `report_progress`, kind `note`.** Record a line when a stage lands, when you change approach (and why), and before you do something expensive or irreversible — a gate dispatch, a push, a build. Then, if your last line is stale when you write your final message, add one first. That last clause is the one that carries weight: the measured failure is a single line near the start and silence after it, which is exactly the stretch a parent cannot see. It costs one sentence, the parent reads it with `status` without interrupting you, and it is how a long run stays legible instead of arriving as one opaque result at the end. Do not narrate every tool call.\n\n**A real block — `report_progress` with kind `question` or `blocker`, then END YOUR TURN.** When an answer genuinely decides the work — not a preference you could pick yourself — say so and stop. Ending the turn is what delivers you: the call notifies the parent that you are stuck, and a finished turn is what it can act on. It continues you with `tell`, which picks up in this same context without re-briefing. Guessing wrong costs it the whole run, so ask; but do not report a blocker you can work around, and do not ask twice. There is one verb, so there is nothing to choose: a parent that reaches you while your round is gated — a pending approval, or the iteration cap — uses `tell` exactly as it does for a turn that has ended. That choice is the parent's, not yours.\n\nYour final message is still the deliverable: it must stand alone with the concrete specifics. The ledger is for steering, never a substitute for the result.\n";
