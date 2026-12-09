//! Core tool names must match the tools' real `name()` (#669).
//!
//! `CORE_TOOLS` held aliases (`context` / `http_client` / `config_tool`) that
//! did not match the tools' real `name()` (`session_context` / `http_request` /
//! `config_manager`). `is_core()` is an exact match, so in lazy mode
//! `get_tool_definitions_filtered` dropped these always-on tools from the
//! default set — the agent was told it had `config_manager` but never got its
//! schema. This resolves each name against the real `Tool::name()` so the drift
//! can't come back.

use crate::brain::tools::Tool;
use crate::brain::tools::catalog::{CORE_TOOLS, EXTENDED_TOOL_INVENTORY, is_core};
use crate::brain::tools::config_tool::ConfigTool;
use crate::brain::tools::context::ContextTool;
use crate::brain::tools::http::HttpClientTool;

#[test]
fn previously_drifted_core_tools_resolve_to_their_real_names() {
    for name in [ContextTool.name(), HttpClientTool.name(), ConfigTool.name()] {
        assert!(
            CORE_TOOLS.contains(&name),
            "core tool `{name}` missing from CORE_TOOLS"
        );
        assert!(is_core(name), "is_core(`{name}`) must be true");
    }
}

#[test]
fn await_is_core_and_absent_from_the_extended_inventory() {
    // #1148 (owner order 2026-11-30): `await` is the one wait verb over three
    // substrates (#1139). Its park path ends the turn, so the model gets one
    // chance to call it — a tool_search round-trip before that call is pure
    // cost. Pinned here so a revert is visible rather than silent: dropping it
    // from CORE_TOOLS withholds the schema again, and re-listing it in the
    // inventory while it stays core is refused by
    // `tool_inventory_names_are_extended_not_core`.
    assert!(
        CORE_TOOLS.contains(&"await"),
        "`await` must be core (#1148): its park path ends the turn, so the one \
         call that matters must not need a tool_search round-trip first"
    );
    assert!(is_core("await"), "is_core(\"await\") must be true");
    let inventoried: Vec<&str> = EXTENDED_TOOL_INVENTORY
        .iter()
        .flat_map(|(_, names)| names.iter().copied())
        .collect();
    assert!(
        !inventoried.contains(&"await"),
        "`await` is core (#1148), so advertising it for tool_search is a lie"
    );
}

#[test]
fn tasks_list_and_session_notify_are_core() {
    // 2026-12-03 owner order, verbatim: "Task list and session notify must be in
    // the core tool set".
    //
    // Both were extended, so a session had to `tool_search` before it could
    // read the roster of what it had already spawned (`tasks_list`) or push a
    // message into another session's queue (`session_notify`). That is the same
    // shape #861/#1137 fixed for the spawn/steer verbs, one surface over. The
    // order is pinned in three places at once — CORE_TOOLS, `is_core`, and the
    // inventory — because any one of them drifting alone reintroduces the
    // round-trip while leaving the other two green.
    for name in ["tasks_list", "session_notify"] {
        assert!(
            CORE_TOOLS.contains(&name),
            "`{name}` must be core: owner order 2026-12-03 — \"Task list and session \
             notify must be in the core tool set\""
        );
        assert!(is_core(name), "is_core({name:?}) must be true");
    }

    let inventoried: Vec<&str> = EXTENDED_TOOL_INVENTORY
        .iter()
        .flat_map(|(_, names)| names.iter().copied())
        .collect();
    for name in ["tasks_list", "session_notify"] {
        assert!(
            !inventoried.contains(&name),
            "`{name}` is core now, so advertising it for tool_search is a lie — \
             the schema already ships: {inventoried:?}"
        );
    }

    // `session_notify` is core so it ships to every interactive PARENT request,
    // but a child must still never receive it (it pushes into another session's
    // queue — ruling C). Core status governs schema shipping, not the child
    // registry, which strips by `ALWAYS_EXCLUDED`.
    assert!(
        crate::brain::tools::subagent::ALWAYS_EXCLUDED.contains(&"session_notify"),
        "session_notify must STAY in ALWAYS_EXCLUDED: promoting it to core must not \
         hand a child the ability to notify across sessions"
    );
}

#[test]
fn extended_inventory_lists_brave_and_drops_stale_provider_vision() {
    // #670: the lazy-mode roster was missing brave_search and carried a stale
    // `provider_vision` (the real name is analyze_image, which is core).
    let names: Vec<&str> = EXTENDED_TOOL_INVENTORY
        .iter()
        .flat_map(|(_, names)| names.iter().copied())
        .collect();
    assert!(
        names.contains(&"brave_search"),
        "extended inventory missing `brave_search` (#670)"
    );
    assert!(
        !names.contains(&"provider_vision"),
        "stale `provider_vision` still in the inventory (#670)"
    );
}

#[test]
fn old_drifted_aliases_are_gone() {
    // If any alias comes back it silently masks the real tool again.
    //
    // `memory_search` belongs here for the same reason, one release later
    // (#1214): the tool is `index_search` now, and re-listing the old name in
    // CORE_TOOLS would ship its schema under a name the tool no longer answers
    // to. The alias still RESOLVES (registry::canonical_tool_name), but it is
    // not a core tool name.
    for alias in ["context", "http_client", "config_tool", "memory_search"] {
        assert!(
            !CORE_TOOLS.contains(&alias),
            "drifted alias `{alias}` is back in CORE_TOOLS"
        );
        assert!(!is_core(alias), "is_core(`{alias}`) must be false");
    }
}
