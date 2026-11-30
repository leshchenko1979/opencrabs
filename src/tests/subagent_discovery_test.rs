//! Sentinel for `spawn_agent`'s reachability and its description (#861), plus
//! the #1137 promotion that finished the job.
//!
//! Context (2026-11-17): `spawn_agent` was an EXTENDED tool, so a session only
//! saw it after calling `tool_search` — and nothing told it to. Measured over
//! seven days: 77 spawns in 42,011 tool calls (0.18%), while hard rule 26 in
//! AGENTS.md instructs every session to delegate long-running work. The tool
//! existed, the rule existed, and the two never met.
//!
//! The fix was to promote it into `CORE_TOOLS`, which makes the schema ship in
//! every request and removes the search step entirely. These tests pin the
//! promotion and the invariants it must not break.
//!
//! NOTE the deliberate asymmetry, and why the assertion below looks inverted:
//! `ToolRegistry::search_tools` (`registry.rs`) filters out `catalog::is_core`
//! tools, because a core tool's schema already ships and there is nothing for
//! `tool_search` to activate. So after the promotion `search_tools("subagent")`
//! must NOT return `spawn_agent` — asserting the opposite would either fail or
//! force the core filter's removal, which would break the lazy-tools model that
//! keeps a "reply yes" turn from shipping ~95 schemas. The discovery win is
//! structural, not a better score.
//!
//! 2026-11-30, two changes on the same day:
//!  1. Surface collapse — the extended sibling used to be `wait_agent`; it is
//!     now `status` (the read, with an optional bounded wait).
//!  2. #1137 owner order — *"the agent tools need all to go to the core set
//!     since they are first class now."* `tell`/`cancel`/`status` joined
//!     `spawn_agent` in `CORE_TOOLS`, so the whole parent-side agent surface
//!     ships unconditionally. The asymmetry is now `spawn_agent` (core) vs
//!     `session_notify` (still extended, and a cross-SESSION tool rather than a
//!     sub-agent verb) — the extended control in these tests is that name.

use std::collections::HashSet;
use std::sync::Arc;

use crate::brain::tools::Tool;
use crate::brain::tools::ToolRegistry;
use crate::brain::tools::session::SessionNotifyTool;
use crate::brain::tools::subagent::{SpawnAgentTool, StatusTool, SubAgentManager};

/// A registry holding one core sub-agent tool and one still-extended tool, so
/// the two visibility paths can be told apart.
fn registry_with_subagent_tools() -> ToolRegistry {
    let manager = Arc::new(SubAgentManager::new());
    let reg = ToolRegistry::new();
    reg.register(Arc::new(SpawnAgentTool::new(
        manager.clone(),
        Arc::new(ToolRegistry::new()),
    )));
    reg.register(Arc::new(StatusTool::new(manager)));
    reg.register(Arc::new(SessionNotifyTool));
    reg
}

/// The point of #861, extended by #1137: a session sees the agent tools WITHOUT
/// having discovered them. `spawn_agent` and the verbs that act on a child all
/// ship; `session_notify` — a cross-session push, not a sub-agent verb — still
/// costs a `tool_search`. If the first half flips back, the 0.18% adoption rate
/// comes back with it.
#[test]
fn agent_tools_ship_without_activation_while_extended_tools_do_not() {
    let reg = registry_with_subagent_tools();
    let shipped: Vec<String> = reg
        .get_tool_definitions_filtered(&HashSet::new())
        .into_iter()
        .map(|t| t.name)
        .collect();

    for core in ["spawn_agent", "status"] {
        assert!(
            shipped.iter().any(|n| n == core),
            "{core} must be in the DEFAULT definitions (no tool_search needed) — \
             that is the fix for #861/#1137. Shipped set: {shipped:?}"
        );
    }
    assert!(
        !shipped.iter().any(|n| n == "session_notify"),
        "session_notify must stay EXTENDED: it pushes into another session's queue, \
         which a default turn does not need, so shipping its schema unconditionally \
         is pure cost. Shipped set: {shipped:?}"
    );
}

/// The control that keeps the test above honest. `search_tools` hides
/// `spawn_agent` because it is core — so prove the query path still works by
/// finding the extended tool with the same query family. Without this, a
/// broken `search_tools` would pass the previous test too.
#[test]
fn search_tools_still_reaches_extended_agent_tools_but_not_core_ones() {
    let reg = registry_with_subagent_tools();

    let found: Vec<String> = reg
        .search_tools("subagent", 10)
        .into_iter()
        .map(|(name, ..)| name)
        .collect();
    for core in ["spawn_agent", "tell", "cancel", "status"] {
        assert!(
            !found.iter().any(|n| n == core),
            "{core} is CORE now, and search_tools filters core tools out by design \
             (their schemas already ship). Returning it here would mean the filter \
             broke. Found: {found:?}"
        );
    }

    let control: Vec<String> = reg
        .search_tools("session", 10)
        .into_iter()
        .map(|(name, ..)| name)
        .collect();
    assert!(
        control.iter().any(|n| n == "session_notify"),
        "CONTROL: search_tools must still find an extended session-layer tool, \
         otherwise the assertions above pass for the wrong reason (a dead search \
         path). Found: {control:?}"
    );
}

/// The description is what the model reads when deciding to delegate. Pin the
/// trigger, the counter-trigger, and the order of the follow-ups.
#[test]
fn spawn_agent_description_names_trigger_counter_trigger_and_read_back_order() {
    let tool = SpawnAgentTool::new(
        Arc::new(SubAgentManager::new()),
        Arc::new(ToolRegistry::new()),
    );
    let desc = tool.description();

    for trigger in [
        "long-running",
        "research",
        "bulk",
        "code development",
        "parallel",
    ] {
        assert!(
            desc.contains(trigger),
            "spawn_agent's description must name `{trigger}` so the model can \
             recognise the work hard rule 26 sends to a sub-agent. \
             \nCurrent description: {desc}"
        );
    }

    assert!(
        desc.contains("Do NOT spawn"),
        "the description needs a COUNTER-trigger: without one, 'spawn a sub-agent' \
         reads as available for a single command or a one-line edit, where spawning \
         costs more than doing. \nCurrent description: {desc}"
    );

    // Hard rule 26 in one assertion: the completion wake is the normal read-back,
    // and `status` is the exception named last.
    let wake = desc
        .find("wake")
        .expect("description must name the completion wake");
    let status = desc
        .find("status")
        .expect("description must name status so the exception is explicit");
    assert!(
        wake < status,
        "the completion wake must be described BEFORE status: a child pushes its \
         result back and wakes the parent, so leading with status teaches sessions \
         to poll a turn they did not need to poll. \nCurrent description: {desc}"
    );
    // `report_progress` is the mid-run path the child writes to, and `status` is
    // the read of it, so the write is named first. `tell` is deliberately NOT in
    // this list: it is the steering verb, and the description introduces it as
    // the thing you reach for INSTEAD of re-reading the record.
    let progress = desc
        .find("report_progress")
        .expect("description must name `report_progress` — the child's mid-run path");
    assert!(
        progress < status,
        "`report_progress` must be listed before `status`: it is the mid-run path \
         and status is the read of it. \nCurrent description: {desc}"
    );
    // The retired verbs must not creep back into the text the model reads.
    for retired in [
        "wait_agent",
        "send_input",
        "resume_agent",
        "stop_agent",
        "agent_progress",
    ] {
        assert!(
            !desc.contains(retired),
            "`{retired}` is retired (2026-11-30 surface collapse) and must not appear \
             in spawn_agent's description: the model would try to call a tool that no \
             longer exists. \nCurrent description: {desc}"
        );
    }
}

/// `status` replaced `wait_agent` and the parent-side progress reader, and its
/// own description has to say what it is NOT, because the old name was an
/// instruction in itself: "wait for the agent" read as the obvious way to
/// collect a result, and sessions blocked turns they never needed to block.
#[test]
fn status_description_is_a_read_not_a_watcher() {
    let tool = StatusTool::new(Arc::new(SubAgentManager::new()));
    let desc = tool.description();

    assert!(
        desc.contains("This is a READ, not a watcher"),
        "status must state that it is a read, not a watcher: children wake the \
         parent on completion, so polling here only keeps the session out of the \
         conversation. \nCurrent description: {desc}"
    );
    assert!(
        desc.contains("without blocking"),
        "status must lead with the non-blocking read; the bounded wait is the \
         optional tail, not the headline. \nCurrent description: {desc}"
    );
    assert!(
        desc.contains("fresh turn"),
        "the description must name the completion path (a fresh turn) — that is \
         what makes the polling loop unnecessary rather than merely discouraged. \
         \nCurrent description: {desc}"
    );

    // The bounded wait still exists for a genuine precondition, and the schema
    // must advertise the same ceiling the implementation clamps to.
    let schema = tool.input_schema();
    let props = schema
        .get("properties")
        .and_then(|v| v.as_object())
        .expect("status schema must have properties");
    let wait = props
        .get("wait_secs")
        .and_then(|v| v.as_object())
        .expect("status must expose an optional `wait_secs` for a genuine precondition");
    assert_eq!(
        wait.get("maximum").and_then(|v| v.as_u64()),
        Some(600),
        "wait_secs must advertise the 600s ceiling that `MAX_WAIT_SECS` clamps to: \
         a schema maximum is advisory to a model, never a guarantee."
    );
    assert!(
        props.contains_key("agent_id"),
        "status must take an `agent_id` (id, unique id prefix, or label)"
    );
}

/// The parent registry's orchestration surface, pinned as a whole: four verbs,
/// not five. `spawn_agent` starts a child, `tell` reaches one in any state,
/// `cancel` ends it, `status` reads it. `report_progress` is CHILD-side only —
/// it is registered by `build_child_registry`, never on the parent, because a
/// parent writing progress reports to itself is a no-op that only spends
/// context. Anyone re-adding a fifth verb here has to say why in this test.
#[tokio::test]
async fn parent_registry_has_exactly_four_agent_tools() {
    use crate::cli::tool_setup::register_core_agent_tools;
    use crate::config::Config;
    use crate::db::Database;

    let db = Database::connect_in_memory().await.expect("in-memory db");
    db.run_migrations().await.expect("migrations");
    let config = Config::default();
    let reg = Arc::new(ToolRegistry::new());
    let _manager = register_core_agent_tools(&reg, &db, &config, false);

    // Every name that has ever been a sub-agent verb, retired ones included, so
    // the assertion fails loudly if one comes back rather than quietly ignoring
    // a name it does not know about.
    let mut present: Vec<&str> = [
        "spawn_agent",
        "tell",
        "cancel",
        "status",
        "report_progress",
        "send_input",
        "resume_agent",
        "wait_agent",
        "stop_agent",
        "agent_progress",
    ]
    .into_iter()
    .filter(|n| reg.has_tool(n))
    .collect();
    present.sort_unstable();
    assert_eq!(
        present,
        vec!["cancel", "spawn_agent", "status", "tell"],
        "the parent registry must hold exactly the four post-collapse verbs. \
         `report_progress` is CHILD-side only; `send_input`/`resume_agent` \
         collapsed into `tell`; `wait_agent`/`agent_progress` collapsed into \
         `status`; `stop_agent` is `cancel`."
    );
    assert!(
        !reg.has_tool("report_progress"),
        "report_progress must NOT be on the parent registry: it is the child's \
         channel back to its parent, registered by `build_child_registry`. A \
         parent holding it could only report progress to itself."
    );
}

/// Step 4(b) of #861: pin the promotion in the catalog itself, not just in the
/// registry it produces, and prove the headless roster still strips
/// `session_notify`. That assertion needs a control — `headless=false` must
/// still advertise it — otherwise an empty roster would pass for the wrong
/// reason.
///
/// `HEADLESS_UNADVERTISED` names two tools but only ONE of them is reachable
/// through this roster: `session_notify` is extended, `suggest_options` is CORE
/// (`catalog.rs:80`) and appears in no inventory group, so it is absent from
/// both rosters and asserting its presence on the interactive one is false by
/// construction. The first draft of this test did assert that and went red in
/// CI (11059 passed, 1 failed) — the roster is the wrong surface to observe a
/// core tool's headless filtering, and this test says so rather than leaving
/// the next reader to rediscover it.
#[test]
fn spawn_agent_is_core_and_the_headless_roster_still_strips_interactive_tools() {
    use crate::brain::tools::catalog;

    assert!(
        catalog::is_core("spawn_agent"),
        "spawn_agent must be CORE (#861): its schema ships in every request, which is \
         what removes the tool_search step a session had no reason to run."
    );
    for (category, names) in catalog::EXTENDED_TOOL_INVENTORY {
        assert!(
            !names.contains(&"spawn_agent"),
            "spawn_agent must NOT be advertised for tool_search in the {category:?} group: \
             its schema already ships, so advertising it promises a round-trip that does \
             nothing — the lie `tool_inventory_names_are_extended_not_core` refuses."
        );
    }

    let headless = catalog::tool_inventory_prompt(true);
    let interactive = catalog::tool_inventory_prompt(false);
    assert!(
        !headless.contains("session_notify"),
        "session_notify is unregistered on every headless surface (#129), so the \
         headless roster must not advertise it. Roster:\n{headless}"
    );
    assert!(
        interactive.contains("session_notify"),
        "CONTROL: session_notify must appear on an interactive roster, otherwise the \
         assertion above passes because the roster is empty rather than because it \
         filtered. Roster:\n{interactive}"
    );
    // `suggest_options` is the other half of HEADLESS_UNADVERTISED, but it is
    // CORE, so it is invisible here in BOTH directions — the roster is the wrong
    // surface for it. Pin the fact so nobody re-adds the assertion CI refuted.
    assert!(
        !interactive.contains("suggest_options") && !headless.contains("suggest_options"),
        "suggest_options is CORE (#129 filters it at the registry level, not the roster), \
         so it appears in neither roster. If this ever flips, the roster gained a core \
         name and `tool_inventory_names_are_extended_not_core` should be failing too."
    );
}
