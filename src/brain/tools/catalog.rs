//! Tool tiering for lazy schema loading.
//!
//! Every agent turn used to ship ALL ~95 registered tool schemas (~20k tokens)
//! to the provider, even for a "reply yes" turn — they're counted in
//! `input_tokens` on every request. This module splits tools into a small
//! always-injected CORE set and an EXTENDED set the agent pulls on demand via
//! the `tool_search` tool (mirroring how contextual brain files are loaded via
//! `load_brain_file`).
//!
//! When `[agent] lazy_tools` is on, a request carries: CORE ∪ `tool_search` ∪
//! whatever EXTENDED tools the session has activated via `tool_search`. When
//! off, behaviour is unchanged (all tools every request).

/// The discovery tool's name — always injected alongside the core set so the
/// agent can always reach for additional tools.
pub const TOOL_SEARCH_NAME: &str = "tool_search";

/// System-prompt note appended when `lazy_tools` is on. Tells the model it has
/// a core set and must call `tool_search` for anything else, so it doesn't
/// assume a capability is missing and give up. Shared across the TUI and CLI
/// entry points so the guidance stays in one place.
pub const LAZY_TOOLS_PROMPT: &str = "\n\n--- Tool Access ---\n\
    You have a CORE set of tools always available (file read/write/edit, bash, ls/glob/grep, \
    web/exa/memory search, task/context/plan, http, the brain-file loader, config, session, \
    and code-mode `run_code` when it is enabled). \
    You do NOT see every tool by default. For anything else — browsing or clicking web pages, \
    sending channel messages (Telegram/Discord/Slack/WhatsApp), \
    generating or analyzing images/video, creating real documents (Excel with live \
    formulas, Word, PDF, PowerPoint via generate_document), parsing documents, cron jobs, \
    self-improvement/evolve — call \
    `tool_search` FIRST with a short description of what you need. It returns the exact tool's \
    schema and makes it callable for the rest of the session. NEVER say you can't do something \
    before searching for the tool.\n";

/// Fundamental tools injected on EVERY request. Chosen to cover almost any
/// task without a discovery round-trip: file I/O, shell, the common searches,
/// core workflow/orchestration, the brain-file loader, and config/session
/// basics. Everything else is reached through `tool_search`.
///
/// Vision tools (`analyze_image`, `analyze_video`) are included here so they're
/// always available when configured. They're only registered by
/// `register_config_dependent_tools` when a vision backend exists, so they
/// won't appear in the active set if vision isn't configured.
pub const CORE_TOOLS: &[&str] = &[
    // File I/O + shell — the bread and butter
    "read_file",
    "write_file",
    "edit_file",
    "hashline_edit",
    "bash",
    "ls",
    "glob",
    "grep",
    // Search — hit constantly
    "web_search",
    "exa_search",
    "memory_search",
    // Workflow / orchestration
    "session_context",
    "plan",
    "http_request",
    // #861: delegation is core, not discovery-gated. Every one of the eleven
    // harnesses surveyed in `subagent-patterns-2026-11-16.md` ships its spawn
    // primitive unconditionally and scopes delegation by which tools the CHILD
    // gets instead — none hides it behind lazy discovery. Our roster named
    // `spawn_agent` in a nine-name comma list with no trigger, so a session had
    // to already know what it was for in order to decide to search for it: the
    // measured baseline was 77 spawns in 42,011 tool calls over 7 days (0.18%),
    // with 0.00% on the two days before #852 existed. Cost is ~1,000 tokens per
    // session (3,061-byte schema + ~1,000-char description), an owner-approved
    // trade 2026-11-17. It leaves `EXTENDED_TOOL_INVENTORY` in the same edit:
    // a core schema already ships, so advertising it for `tool_search` is a lie
    // `tool_inventory_names_are_extended_not_core` refuses.
    "spawn_agent",
    // Loaders + system basics
    "load_brain_file",
    "write_opencrabs_file",
    "config_manager",
    "slash_command",
    "rename_session",
    "suggest_options",
    // Vision — always available when configured (only registered if vision backend exists)
    "analyze_image",
    "analyze_video",
    // CodeMode (#1127) — same "core when configured" shape as the vision pair:
    // registered ONLY when `[agent] codemode_enabled` is true, so an unset flag
    // ships no schema at all. Listed here rather than in the extended inventory
    // because, when it IS registered, its schema must always ship — a
    // `tool_search` round-trip to discover a tool whose whole value is cutting
    // round-trips would be self-defeating.
    "run_code",
    // Read-only git/gh inspection (#1127) — the same "core when configured"
    // shape as `run_code` and the vision pair: registered only under
    // `codemode_enabled`, so an unset flag ships no schema. Its reason to exist
    // is being callable from inside a `run_code` program, and a tool the model
    // cannot see is one it will never reach for. Deliberately absent from
    // `EXTENDED_TOOL_INVENTORY`: a core name appearing in the extended
    // inventory is a contradiction the inventory test rejects.
    "git_gh",
    // Read-only SQL over a SQLite database — the third member of the CODEMODE
    // block (`run_code`, `git_gh`, `sqlite`), the three registered only under
    // `codemode_enabled`. It is here for the strongest reason of the three:
    // monty carries no C-extension modules, so `import sqlite3` is structurally
    // impossible and this binding is the ONLY route to a database from inside a
    // program. A tool that is the sole route to a capability must never cost a
    // `tool_search` round-trip to discover. Absent from
    // `EXTENDED_TOOL_INVENTORY` for the same reason as its two neighbours: a
    // core name in the extended inventory is the contradiction
    // `tool_inventory_names_are_extended_not_core` rejects.
    "sqlite",
    // #852: a sub-agent's only channel back to its parent. Core because the
    // child registry gets it from `build_child_registry` with no `tool_search`
    // round-trip available in a headless one-shot turn; a name that is not in
    // this list ships no schema, so a child would hold a tool it can never
    // call. Root sessions are unaffected — nothing registers it there.
    "report_progress",
    // 2026-11-30 owner order (#1137): "the agent tools need all to go to the
    // core set since they are first class now." #861 promoted `spawn_agent`
    // alone and measured why (77 spawns in 42,011 calls, 0.18%, while it was
    // extended); the verbs that ACT on a spawned child had the identical
    // problem — a session could delegate, then had to `tool_search` before it
    // could steer, stop or read the child it had just created. `report_progress`
    // above is the child-side half of the surface; these three are the
    // parent-side half.
    //
    // Children are unaffected: `build_child_registry` copies by name and skips
    // `ALWAYS_EXCLUDED`, which lists all three, so no child ever receives one.
    // Core status here governs only whether a PARENT's request ships the
    // schema (`registry.rs` `get_tool_definitions_filtered`).
    "tell",
    "cancel",
    "status",
    // #1148 (owner order 2026-11-30): the one wait verb over three substrates
    // (#1139). Core for the same reason #861 promoted `spawn_agent`, plus one
    // specific to this tool: its park path ENDS THE TURN, so the model gets
    // exactly one chance to call it correctly. A `tool_search` round-trip
    // before the single call that matters is pure cost, and a session that
    // never learns the name reports waiting as a missing capability. ~1.1 KB
    // per session, the same owner-approved trade as #861.
    "await",
    // 2026-12-03 owner order: "Task list and session notify must be in the core
    // tool set." Both were extended, so a session had to `tool_search` before
    // it could read the roster of what it had already spawned (`tasks_list`) or
    // push a message into another session's queue (`session_notify`) — the same
    // shape #861 and #1137 fixed for the spawn/steer verbs, one surface over.
    //
    // `tasks_list` is registered on every path (`tool_setup.rs`), so core status
    // makes it ship in every request, headless included: a cron session listing
    // its detached runs needs no live user.
    //
    // `session_notify` keeps its #129 interactive-only registration gate — it is
    // NOT registered headless, and `get_tool_definitions_filtered` only ships
    // REGISTERED tools, so core status here cannot leak it onto a headless
    // surface. Children still never see it (`ALWAYS_EXCLUDED`).
    "tasks_list",
    "session_notify",
    // The discovery tool itself
    TOOL_SEARCH_NAME,
];

/// True when `name` is part of the always-injected core set (or the discovery
/// tool). Core tools are never gated behind `tool_search`.
pub fn is_core(name: &str) -> bool {
    CORE_TOOLS.contains(&name)
}

/// Built-in EXTENDED tools, grouped for the flat inventory injected into the
/// system prompt (#448). These are real, registered tool names whose SCHEMAS
/// are withheld until `tool_search` activates them — but the model never sees
/// even the names otherwise, so it would claim a capability is missing instead
/// of searching for it (#449). Listing names-only (no schemas) is a low-token
/// nudge: the model can see the tool exists and which name to activate.
///
/// Built-ins only. Dynamic `tools.toml` tools and skills vary per install and
/// are surfaced separately (the "Available Commands & Skills" index), so the
/// rendered block points at those rather than hardcoding them here.
///
/// The names are ground truth (each tool's `name()`), kept adjacent to
/// `CORE_TOOLS` and `is_protected_builtin` so the three move together. When you
/// add a new built-in extended tool, add its name to the right group here so
/// the model keeps seeing it. `tool_inventory_names_are_extended_not_core`
/// (test) fails if any listed name is a core tool or a duplicate, catching the
/// most common drift; a fully registry-backed coverage check would need the DB,
/// so this stays a curated list guarded against the cheap mistakes.
pub const EXTENDED_TOOL_INVENTORY: &[(&str, &[&str])] = &[
    (
        "channels",
        &[
            "telegram_send",
            "telegram_connect",
            "discord_send",
            "discord_connect",
            "slack_send",
            "slack_connect",
            "whatsapp_send",
            "whatsapp_connect",
            "trello_send",
            "trello_connect",
            "cowork_connect",
        ],
    ),
    (
        "browser",
        &[
            "browser_navigate",
            "browser_click",
            "browser_type",
            "browser_eval",
            "browser_content",
            "browser_screenshot",
            "browser_wait",
            "browser_find",
            "browser_close",
        ],
    ),
    // 2026-12-03 (owner order): the `agents` group is GONE. `spawn_agent`
    // (#861), `tell`/`cancel`/`status` (#1137) and now `session_notify` are all
    // CORE_TOOLS, so the group had no members left. An empty group is not just
    // dead weight: `tool_inventory_names_are_extended_not_core` asserts every
    // group is non-empty, so keeping the key would have been a compile-clean
    // test failure. The `agents` CATEGORY still exists in `tool_category` for
    // any future `session_notify*` name; a synthetic name pins that arm.
    ("media", &["generate_image"]),
    (
        "documents",
        &["generate_document", "parse_document", "pdf_to_images"],
    ),
    (
        "system",
        &[
            "self_improve",
            "evolve",
            "tool_manage",
            "feedback_analyze",
            "feedback_record",
        ],
    ),
    (
        "utility",
        &[
            "cron_manage",
            "goal_manage",
            // `await` is deliberately ABSENT: #1148 promoted it to CORE_TOOLS
            // (owner order 2026-11-30), so its schema always ships and listing
            // it here would advertise a tool_search round-trip that does
            // nothing. `tool_inventory_names_are_extended_not_core` refuses a
            // core name in this list, so the two cannot drift apart.
            "session_search",
            "channel_search",
            "brave_search",
            "mission_control_report",
            "decide_cached",
            "a2a_send",
            "profile_list",
            // `tasks_list` is deliberately ABSENT: the 2026-12-03 owner order
            // ("Task list and session notify must be in the core tool set")
            // promoted it to CORE_TOOLS. `task_output` stays — it reads one
            // task's captured output and is still a `tool_search` away.
            "task_output",
            "notebook_edit",
            "web_scrape",
        ],
    ),
];

/// Interactive-surface-only tool names (#129): unregistered on every headless
/// path by `register_core_agent_tools(headless = true)` (and `ALWAYS_EXCLUDED`
/// for sub-agents), so the headless roster must not advertise them either.
/// Kept adjacent to the registry gate in `cli/tool_setup.rs` — when you gate a
/// tool there, add its name here so the prompt stops promising it.
///
/// `suggest_options` is the only entry the roster filter could ever observe,
/// and even it cannot: it is CORE, so it appears in no inventory group and no
/// roster lists it in either mode. The entry is retained as documentation of
/// the registry gate, not because this filter will hit it.
///
/// `session_notify` is CORE as of the 2026-12-03 owner order ("Task list and
/// session notify must be in the core tool set"), so it too is in no inventory
/// group and the roster lists it in NEITHER mode. Its headless exclusion is
/// enforced by the REGISTRATION gate in `tool_setup.rs` — it is simply not
/// registered headless — not by this roster filter. The name is kept here so
/// the #129 pair stays documented together beside the gate it mirrors.
const HEADLESS_UNADVERTISED: &[&str] = &["suggest_options", "session_notify"];

/// Render the flat tool inventory block (#448): the built-in extended tool
/// names grouped by area, names only. Appended after `LAZY_TOOLS_PROMPT` so the
/// model has a concrete roster to `tool_search` against instead of guessing a
/// tool is absent.
///
/// `headless` (#129, owner-ruled catalog strip, v0.4.98 ruling a) filters the
/// roster to tools the headless surface can actually register. Both names in
/// `HEADLESS_UNADVERTISED` are CORE now, so neither is in an inventory group
/// and the filter is effectively inert: the roster lists neither name in
/// either mode. The real headless gate is registration in `tool_setup.rs`.
/// The filter stays because it costs nothing and is the correct guard if an
/// interactive-only tool ever returns to the inventory.
pub fn tool_inventory_prompt(headless: bool) -> String {
    let mut out = String::from(
        "\nAVAILABLE EXTENDED TOOLS — you have these too, their schemas just aren't loaded yet. \
         Pick the name and `tool_search` it to activate; NEVER claim one of these is missing \
         without searching first:\n",
    );
    for (category, names) in EXTENDED_TOOL_INVENTORY {
        let names: Vec<&&str> = names
            .iter()
            .filter(|n| !(headless && HEADLESS_UNADVERTISED.contains(&**n)))
            .collect();
        if names.is_empty() {
            continue;
        }
        out.push_str("  ");
        out.push_str(category);
        out.push_str(": ");
        out.push_str(&names.iter().map(|n| **n).collect::<Vec<&str>>().join(", "));
        out.push('\n');
    }
    out.push_str(
        "Plus any project dynamic tools (tools.toml) and skills listed under \
         \"Available Commands & Skills\". Names only here — `tool_search` returns the schema.\n",
    );
    out
}

/// The full tool-access system-prompt section: the `LAZY_TOOLS_PROMPT` guidance
/// followed by the flat inventory (#448/#449). Single source for every prompt
/// assembly site (TUI startup, CLI, and the live brain rebuild) so the guidance
/// and the roster never drift apart.
///
/// `headless` filters the roster (see [`tool_inventory_prompt`]); interactive
/// surfaces pass `false` and get the full roster verbatim.
pub fn tool_access_prompt(headless: bool) -> String {
    format!("{LAZY_TOOLS_PROMPT}{}", tool_inventory_prompt(headless))
}

/// Built-in tools the RSI must never tell the agent to avoid/ban/stop using.
///
/// Banning a built-in removes capability rather than fixing anything, and these
/// tools' "failures" are environmental or recoverable (a channel needing a live
/// bot, a stale-hash retry, a declined prompt), not defects (#236). This is the
/// core set plus the proactive channel, browser, and runtime built-ins that are
/// registered outside `CORE_TOOLS`. Dynamic (`tools.toml`) tools are
/// intentionally absent — those the user defines and can legitimately disable.
pub fn is_protected_builtin(name: &str) -> bool {
    is_core(name)
        || matches!(
            name,
            "telegram_send"
                | "whatsapp_send"
                | "discord_send"
                | "slack_send"
                | "trello_send"
                | "telegram_connect"
                | "whatsapp_connect"
                | "discord_connect"
                | "slack_connect"
                | "trello_connect"
                | "cowork_connect"
                | "cron_manage"
                | "goal_manage"
                | "session_search"
                | "channel_search"
                | "mission_control_report"
                | "a2a_send"
                | "profile_list"
                | "tasks_list"
                | "task_output"
                | "tool_manage"
                // `execute_code` is deliberately NOT here any more. It was
                // protected while it was a first-class advertised tool, but it
                // has been superseded: the preamble and the extended inventory
                // both name `run_code` alone, because `execute_code` runs a
                // throwaway snippet in a fresh interpreter, cannot call tools,
                // cannot see the repo, and returns nothing chainable. Protection
                // exists so the RSI cannot strip a working tool over an
                // environmental failure (#236) — it was never meant to stop the
                // RSI from recording "prefer run_code; execute_code cannot
                // chain", which is now the correct guidance.
                | "run_code"
                | "notebook_edit"
                | "parse_document"
                | "pdf_to_images"
                | "browser_navigate"
                | "browser_click"
                | "browser_type"
                | "browser_eval"
                | "browser_content"
                | "browser_screenshot"
                | "browser_wait"
                | "browser_find"
                | "browser_close"
        )
}

/// Coarse category for an EXTENDED tool, derived from its name. Used to group
/// `tool_search` results and to catalog the extended set in TOOLS.md. Returns
/// `"core"` for core tools.
pub fn tool_category(name: &str) -> &'static str {
    if is_core(name) {
        return "core";
    }
    match name {
        n if n.starts_with("browser_") => "browser",
        n if n.starts_with("telegram_")
            || n.starts_with("whatsapp_")
            || n.starts_with("discord_")
            || n.starts_with("slack_")
            || n.starts_with("trello_") =>
        {
            "channels"
        }
        n if n.starts_with("spawn_agent")
            || n.starts_with("tell")
            || n.starts_with("cancel")
            || n.starts_with("status")
            || n.starts_with("session_notify") =>
        {
            "agents"
        }
        n if n.starts_with("analyze_image")
            || n.starts_with("analyze_video")
            || n.starts_with("generate_image")
            || n.starts_with("provider_vision") =>
        {
            "media"
        }
        n if n.starts_with("feedback_")
            || n == "self_improve"
            || n == "evolve"
            || n == "tool_manage" =>
        {
            "system"
        }
        n if n == "generate_document" || n == "parse_document" || n == "pdf_to_images" => {
            "documents"
        }
        n if n == "cron_manage"
            || n == "goal_manage"
            || n == "decide_cached"
            || n == "session_search"
            || n == "channel_search"
            || n == "a2a_send"
            || n == "profile_list"
            || n == "tasks_list"
            || n == "task_output" =>
        {
            "utility"
        }
        "web_scrape" => "web",
        _ => "other",
    }
}
