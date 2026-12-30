//! Input validation for the whole-plan delegation key on `spawn_agent`
//! (#1182), after the plan target became DERIVED (#1319).
//!
//! `delegate_plan` is a GRANT: it is what turns a child's plan tool from a
//! refusal into a checklist pen. It used to be half of a PAIR, with
//! `plan_session` naming WHICH plan the grant applied to — so both keys were
//! validated as input, before anything was created.
//!
//! `plan_session` is gone (#1319). The plan is derived from the caller
//! (`context.plan_session_override.unwrap_or(context.session_id)`), exactly as
//! the plan tool itself resolves it, so there is nothing left to pair and no
//! routing error to raise: a delegation with no live plan now fails LATER, at
//! the delegation stamp, on the existing "cannot delegate: the plan session has
//! no live plan to delegate". What survives as input validation is the TYPE of
//! the boolean — a caller that asked for a grant must not silently receive a
//! plain worker because it spelled the value wrong.
//!
//! The two behavioural tests below run on a context with no service context
//! wired, so a call that passes input validation stops at the next requirement.
//! That is the point: reaching it proves the removed refusal did not fire.

use crate::brain::tools::Tool;
use crate::brain::tools::ToolRegistry;
use crate::brain::tools::subagent::SpawnAgentTool;
use crate::brain::tools::subagent::SubAgentManager;
use crate::brain::tools::r#trait::ToolExecutionContext;
use std::sync::Arc;

fn tool() -> SpawnAgentTool {
    SpawnAgentTool::new(
        Arc::new(SubAgentManager::new()),
        Arc::new(ToolRegistry::new()),
    )
}

/// The refusal text, from whichever half of `ToolResult` carries it.
fn refusal(result: &crate::brain::tools::ToolResult) -> String {
    format!(
        "{}|{}",
        result.output,
        result.error.clone().unwrap_or_default()
    )
}

fn spawn_src() -> String {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("src/brain/tools/subagent_host/spawn.rs");
    std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()))
}

/// `spawn.rs` with Rust's line-continuations and every run of whitespace
/// collapsed, so a source pin survives re-indentation and rustfmt re-wrapping.
fn spawn_src_squeezed() -> String {
    spawn_src()
        .replace("\\\n", " ")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// `delegate_plan: true` with no `plan_session` is no longer refused at the
/// input step — the refusal that named the missing key is deleted with the key
/// (#1319), and the real failure is left to `mutate_plan`, which is the only
/// place that can know whether a live plan exists.
///
/// Asserted behaviourally: the call must reach the service-context requirement.
/// An input-validation refusal here would mean a pairing check survived, and a
/// delegation that merely LOOKED granted would be back.
#[tokio::test]
async fn delegate_plan_no_longer_demands_a_plan_session_key() {
    let ctx = ToolExecutionContext::new(uuid::Uuid::new_v4());
    let out = tool()
        .execute(
            serde_json::json!({ "prompt": "drive the plan", "delegate_plan": true }),
            &ctx,
        )
        .await;

    let blob = match out {
        Ok(result) => {
            assert!(
                !result.success,
                "a delegation with no plan to delegate must still fail: {result:?}"
            );
            refusal(&result)
        }
        Err(e) => e.to_string(),
    };
    assert!(
        !blob.contains("plan_session"),
        "the key is gone, so no refusal may name it: {blob}"
    );
    assert!(
        blob.contains("service context"),
        "the call must get past input validation to the next requirement; an \
         input-validation refusal would mean a pairing check survived: {blob}"
    );
}

/// A non-boolean `delegate_plan` is a hard error, not a default. The caller
/// asked for a specific grant; a type mistake must not hand it a different one.
#[tokio::test]
async fn a_non_boolean_delegate_plan_is_refused() {
    let ctx = ToolExecutionContext::new(uuid::Uuid::new_v4());
    let result = tool()
        .execute(
            serde_json::json!({
                "prompt": "drive the plan",
                "delegate_plan": "yes please"
            }),
            &ctx,
        )
        .await
        .expect("a validation refusal is a ToolResult, not a ToolError");

    assert!(!result.success, "a string is not a delegation grant");
    let blob = refusal(&result);
    assert!(
        blob.contains("must be a boolean"),
        "the refusal must say what type was expected: {blob}"
    );
}

/// A stray `plan_session` is INERT (#1319): the key was removed from the schema
/// and from every consumption site, so nothing parses it. A caller that still
/// sends one — including a malformed one — must neither be honoured nor get a
/// UUID error that would imply the field still routes something.
#[tokio::test]
async fn a_stray_plan_session_key_is_ignored() {
    let squeezed = spawn_src_squeezed();
    assert!(
        !squeezed.contains("get(\"plan_session\")"),
        "no consumption site may read a `plan_session` input key again: the plan \
         target is derived from the caller's context (#1319)"
    );

    let ctx = ToolExecutionContext::new(uuid::Uuid::new_v4());
    let out = tool()
        .execute(
            serde_json::json!({
                "prompt": "drive the plan",
                "plan_session": "not-a-uuid",
                "delegate_plan": true
            }),
            &ctx,
        )
        .await;

    let blob = match out {
        Ok(result) => {
            assert!(
                !result.success,
                "a delegation with no live plan must fail: {result:?}"
            );
            refusal(&result)
        }
        Err(e) => e.to_string(),
    };
    assert!(
        !blob.contains("must be a valid UUID"),
        "the stray key must not be parsed as a UUID any more: {blob}"
    );
    assert!(
        blob.contains("service context"),
        "the stray key must not affect validation at all — the call must reach \
         the next requirement unchanged: {blob}"
    );
}

/// The one refusal that DOES remain for a delegation with nothing to delegate
/// is the plan-store's own, and it names the condition rather than a key the
/// model can no longer pass.
#[test]
fn the_remaining_delegation_refusal_names_the_missing_plan() {
    let src = spawn_src_squeezed();
    assert!(
        src.contains("cannot delegate: the plan session has no live plan to delegate"),
        "the delegation stamp must still refuse when no live plan exists (#1319)"
    );
    // And it is the ONLY gate on the stamp: `delegate_plan` alone decides it,
    // so the delegation now works off the derived owner with nothing typed.
    // Both consumption sites are pinned, and the old pair-gate must be gone.
    assert!(
        !src.contains("let Some(plan_sid) = plan_session_override"),
        "the delegation sites must no longer require a caller-typed plan session \
         id alongside the grant (#1319)"
    );
    let gate = "if delegate_plan { let plan_sid = plan_owner;";
    assert_eq!(
        src.matches(gate).count(),
        2,
        "both delegation consumption sites (the stamp and the compaction brief) \
         must gate on `delegate_plan` alone and take the derived `plan_owner`"
    );
}
