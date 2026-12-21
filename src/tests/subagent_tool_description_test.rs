//! Sentinel: every sub-agent spawn/resume tool description must
//! mention `subagent_provider` / `subagent_model` so the LLM (and
//! anyone reading the tool schema) knows how to control the child
//! agent's provider and model.
//!
//! #1274 removed the per-call `provider` / `model` properties from both
//! schemas: routing is operator config only. The negative assertions at the
//! bottom pin their absence, and the config-key mentions remain the control.
//!
//! Context (issue #152, 2026-06-02): a user reported that
//! `spawn_agent` had "no way to specify which model a sub-agent
//! should use — it always inherits the parent session's model." The
//! claim was wrong on its face — `config.agent.subagent_provider`
//! and `config.agent.subagent_model` are read by spawn.rs:120-130 and
//! resume.rs:130-134 to override the parent's provider for every spawned
//! child. But none of the tool descriptions said so, so the LLM (which
//! only sees the tool schema, never the README) genuinely had no way to
//! answer "how do I run sub-agents on a different model?" from its prompt
//! context alone.
//!
//! These tests pin the config-mention in each tool description so a
//! future trim of the description text can't silently re-open the
//! gap and re-trigger the same misunderstanding.

use crate::brain::tools::Tool;
use crate::brain::tools::subagent::SpawnAgentTool;

#[test]
fn spawn_agent_description_mentions_subagent_provider_config() {
    let tool = SpawnAgentTool::new(
        std::sync::Arc::new(crate::brain::tools::subagent::SubAgentManager::new()),
        std::sync::Arc::new(crate::brain::tools::ToolRegistry::new()),
    );
    let desc = tool.description();
    assert!(
        desc.contains("subagent_provider"),
        "spawn_agent description must name `subagent_provider` so the LLM knows the \
         config key to point users at. Without this, the model concludes there's no \
         way to control child-agent provider selection (issue #152). \
         \nCurrent description: {desc}"
    );
    assert!(
        desc.contains("subagent_model"),
        "spawn_agent description must also name `subagent_model` so the model key \
         is discoverable from the same schema."
    );
}

#[test]
fn tell_description_mentions_subagent_provider_config() {
    use crate::brain::tools::subagent::TellTool;
    let tool = TellTool::new(
        std::sync::Arc::new(crate::brain::tools::subagent::SubAgentManager::new()),
        std::sync::Arc::new(crate::brain::tools::ToolRegistry::new()),
    );
    let desc = tool.description();
    assert!(
        desc.contains("subagent_provider") && desc.contains("subagent_model"),
        "tell description must name both config keys so the LLM knows \
         a restarted child follows the same routing rule as spawn. \nCurrent description: {desc}"
    );
}

#[test]
fn spawn_agent_schema_exposes_no_per_call_provider_or_model() {
    // #1274: the per-call routing fields are gone. Routing is operator config
    // only (`[agent] subagent_provider` / `subagent_model`), so a model must
    // not be able to pick a route mid-turn from the tool schema.
    let tool = SpawnAgentTool::new(
        std::sync::Arc::new(crate::brain::tools::subagent::SubAgentManager::new()),
        std::sync::Arc::new(crate::brain::tools::ToolRegistry::new()),
    );
    let schema = tool.input_schema();
    let props = schema
        .get("properties")
        .and_then(|v| v.as_object())
        .expect("schema must have properties");
    assert!(
        !props.contains_key("provider"),
        "spawn_agent must NOT expose a per-call `provider` property (#1274)"
    );
    assert!(
        !props.contains_key("model"),
        "spawn_agent must NOT expose a per-call `model` property (#1274)"
    );
}

#[test]
fn tell_schema_exposes_no_per_call_provider_or_model() {
    // #1274: same rule for `tell` — a restarted child follows the same
    // config-only routing as a fresh spawn.
    use crate::brain::tools::subagent::TellTool;
    let tool = TellTool::new(
        std::sync::Arc::new(crate::brain::tools::subagent::SubAgentManager::new()),
        std::sync::Arc::new(crate::brain::tools::ToolRegistry::new()),
    );
    let schema = tool.input_schema();
    let props = schema
        .get("properties")
        .and_then(|v| v.as_object())
        .expect("schema must have properties");
    assert!(
        !props.contains_key("provider"),
        "tell must NOT expose a per-call `provider` property (#1274)"
    );
    assert!(
        !props.contains_key("model"),
        "tell must NOT expose a per-call `model` property (#1274)"
    );
    // The config keys stay documented in the description as the control.
    let desc = tool.description();
    assert!(
        desc.contains("subagent_provider") && desc.contains("subagent_model"),
        "tell description must still name the config keys: {desc}"
    );
}

#[test]
fn descriptions_never_claim_parent_provider_inheritance() {
    // #1274: the no-override path calls `create_provider(&config)`, which reads
    // `[agent] default_provider` — it never consults the parent session's live
    // pair. Both descriptions used to say "inherits the parent's provider",
    // which is false: a `/models` switch or a sticky provider fallback in the
    // parent does not reach a child. Pin the corrected wording.
    use crate::brain::tools::subagent::TellTool;
    let spawn = SpawnAgentTool::new(
        std::sync::Arc::new(crate::brain::tools::subagent::SubAgentManager::new()),
        std::sync::Arc::new(crate::brain::tools::ToolRegistry::new()),
    );
    let tell = TellTool::new(
        std::sync::Arc::new(crate::brain::tools::subagent::SubAgentManager::new()),
        std::sync::Arc::new(crate::brain::tools::ToolRegistry::new()),
    );
    for (name, desc) in [
        ("spawn_agent", spawn.description()),
        ("tell", tell.description()),
    ] {
        assert!(
            !desc.contains("inherits the parent") && !desc.contains("parent session's provider"),
            "{name} must not claim parent-provider inheritance (#1274): the unset-key path \
             resolves `[agent] default_provider`. \nCurrent description: {desc}"
        );
        assert!(
            desc.contains("default_provider"),
            "{name} must name `default_provider` as the fallback so the reader learns which \
             provider actually applies. \nCurrent description: {desc}"
        );
    }
}

#[test]
fn spawn_agent_schema_exposes_include_brain_param() {
    let tool = SpawnAgentTool::new(
        std::sync::Arc::new(crate::brain::tools::subagent::SubAgentManager::new()),
        std::sync::Arc::new(crate::brain::tools::ToolRegistry::new()),
    );
    let schema = tool.input_schema();
    let props = schema
        .get("properties")
        .and_then(|v| v.as_object())
        .expect("schema must have properties");
    assert!(
        props.contains_key("include_brain"),
        "spawn_agent must expose optional `include_brain` parameter (#145)"
    );
}

#[test]
fn readme_documents_subagent_provider_and_model_keys() {
    // Bundled at compile time so the test is hermetic and a doc tidy-up
    // that drops the section can't slip past CI.
    const README: &str = include_str!("../../README.md");
    assert!(
        README.contains("subagent_provider"),
        "README must document `subagent_provider` so users searching the docs \
         find the config key. Issue #152 came from a user who didn't know it existed."
    );
    assert!(
        README.contains("subagent_model"),
        "README must document `subagent_model` alongside subagent_provider."
    );
}
