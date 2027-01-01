use crate::brain::tools::ToolError;
use crate::brain::tools::ToolExecutionContext;
use crate::brain::tools::ToolRegistry;
use crate::brain::tools::ToolResult;
use crate::brain::tools::r#trait::Tool;
use crate::brain::tools::{Result, ToolCapability};
use async_trait::async_trait;
use serde_json::Value;
use std::sync::Arc;
use tokio;
use uuid::Uuid;

/// Mock tool for testing
struct MockTool {
    name: String,
    requires_approval: bool,
}

#[async_trait]
impl Tool for MockTool {
    fn name(&self) -> &str {
        &self.name
    }

    fn description(&self) -> &str {
        "A mock tool for testing"
    }

    fn input_schema(&self) -> Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "message": {
                    "type": "string",
                    "description": "Test message"
                }
            },
            "required": ["message"]
        })
    }

    fn capabilities(&self) -> Vec<ToolCapability> {
        vec![ToolCapability::ReadFiles]
    }

    fn requires_approval(&self) -> bool {
        self.requires_approval
    }

    async fn execute(&self, _input: Value, _context: &ToolExecutionContext) -> Result<ToolResult> {
        Ok(ToolResult::success("Mock execution successful".to_string()))
    }
}

#[test]
fn test_registry_creation() {
    let registry = ToolRegistry::new();
    assert_eq!(registry.count(), 0);
}

#[test]
fn test_register_tool() {
    let registry = ToolRegistry::new();
    let tool = Arc::new(MockTool {
        name: "test_tool".to_string(),
        requires_approval: false,
    });

    registry.register(tool);
    assert_eq!(registry.count(), 1);
    assert!(registry.has_tool("test_tool"));
    assert!(!registry.has_tool("nonexistent"));
}

#[test]
fn test_list_tools() {
    let registry = ToolRegistry::new();

    registry.register(Arc::new(MockTool {
        name: "tool1".to_string(),
        requires_approval: false,
    }));
    registry.register(Arc::new(MockTool {
        name: "tool2".to_string(),
        requires_approval: false,
    }));

    let tools = registry.list_tools();
    assert_eq!(tools.len(), 2);
    assert!(tools.contains(&"tool1".to_string()));
    assert!(tools.contains(&"tool2".to_string()));
}

#[tokio::test]
async fn test_execute_tool() {
    let registry = ToolRegistry::new();
    let tool = Arc::new(MockTool {
        name: "test_tool".to_string(),
        requires_approval: false,
    });

    registry.register(tool);

    let session_id = Uuid::new_v4();
    let context = ToolExecutionContext::new(session_id);
    let input = serde_json::json!({ "message": "test" });

    let result = registry
        .execute("test_tool", input, &context)
        .await
        .unwrap();
    assert!(result.success);
    assert_eq!(result.output, "Mock execution successful");
}

#[tokio::test]
async fn test_execute_nonexistent_tool() {
    let registry = ToolRegistry::new();
    let session_id = Uuid::new_v4();
    let context = ToolExecutionContext::new(session_id);
    let input = serde_json::json!({});

    let result = registry.execute("nonexistent", input, &context).await;
    assert!(result.is_err());
    assert!(matches!(result.unwrap_err(), ToolError::NotFound(_)));
}

#[tokio::test]
async fn test_execute_requires_approval() {
    let registry = ToolRegistry::new();
    let tool = Arc::new(MockTool {
        name: "dangerous_tool".to_string(),
        requires_approval: true,
    });

    registry.register(tool);

    let session_id = Uuid::new_v4();
    let context = ToolExecutionContext::new(session_id); // auto_approve = false
    let input = serde_json::json!({ "message": "test" });

    let result = registry.execute("dangerous_tool", input, &context).await;
    assert!(result.is_err());
    assert!(matches!(
        result.unwrap_err(),
        ToolError::ApprovalRequired(_)
    ));
}

/// Mock tool whose input validation always fails — used to prove JIT
/// activation (#214) runs BEFORE validation, so a tool that fails its
/// first (blind) call is still discovered for the next turn.
struct ValidateFailTool;

#[async_trait]
impl Tool for ValidateFailTool {
    fn name(&self) -> &str {
        "extended_blind_tool"
    }
    fn description(&self) -> &str {
        "always fails validation"
    }
    fn input_schema(&self) -> Value {
        serde_json::json!({ "type": "object" })
    }
    fn capabilities(&self) -> Vec<ToolCapability> {
        vec![ToolCapability::ReadFiles]
    }
    fn validate_input(&self, _input: &Value) -> Result<()> {
        Err(ToolError::InvalidInput("missing required param".into()))
    }
    async fn execute(&self, _input: Value, _context: &ToolExecutionContext) -> Result<ToolResult> {
        Ok(ToolResult::success("unreachable".to_string()))
    }
}

#[tokio::test]
async fn test_execute_jit_activates_extended_tool_even_on_failure() {
    // #214: an EXTENDED tool called by name but never surfaced via
    // tool_search must be activated for the session so its schema rides the
    // NEXT request, and that activation has to happen even when this first
    // call fails on bad params, or the model stays stuck guessing blind.
    let registry = ToolRegistry::new();
    registry.register(Arc::new(ValidateFailTool));

    let session_id = Uuid::new_v4();
    let context = ToolExecutionContext::new(session_id);

    assert!(
        !registry
            .active_tools(session_id)
            .contains("extended_blind_tool")
    );

    let result = registry
        .execute("extended_blind_tool", serde_json::json!({}), &context)
        .await;

    // The call failed validation...
    assert!(matches!(result.unwrap_err(), ToolError::InvalidInput(_)));
    // ...yet the tool is now discovered for the next turn.
    assert!(
        registry
            .active_tools(session_id)
            .contains("extended_blind_tool"),
        "extended tool must be activated before validation, even on a failing call"
    );
}

#[tokio::test]
async fn test_execute_does_not_activate_core_tool() {
    // CORE tools are always in the prompt, so JIT activation must skip them
    // (no point bloating the per-session active set). A MockTool registered
    // under a core name (`bash`) must NOT be added to the active set.
    let registry = ToolRegistry::new();
    registry.register(Arc::new(MockTool {
        name: "bash".to_string(),
        requires_approval: false,
    }));

    let session_id = Uuid::new_v4();
    let context = ToolExecutionContext::new(session_id);

    let result = registry
        .execute("bash", serde_json::json!({ "message": "hi" }), &context)
        .await
        .unwrap();
    assert!(result.success);
    assert!(
        !registry.active_tools(session_id).contains("bash"),
        "core tools must never be added to the session active set"
    );
}

#[tokio::test]
async fn test_execute_with_auto_approve() {
    let registry = ToolRegistry::new();
    let tool = Arc::new(MockTool {
        name: "dangerous_tool".to_string(),
        requires_approval: true,
    });

    registry.register(tool);

    let session_id = Uuid::new_v4();
    let context = ToolExecutionContext::new(session_id).with_auto_approve(true);
    let input = serde_json::json!({ "message": "test" });

    let result = registry
        .execute("dangerous_tool", input, &context)
        .await
        .unwrap();
    assert!(result.success);
}

// --- option-surface turn end (#1352) ---

/// The turn-ending fact moved off the tool and onto the RESULT.
///
/// `Tool::halts_turn` was a static per-tool property, so the loop could not tell
/// a refused option set from a rendered one, and the halt it drove `break`ked
/// the per-tool `for` instead of the turn loop — the defect in #1352. The fact
/// the loop acts on now is `suggest_options`' own success result.
#[test]
fn only_a_stamped_result_renders_the_option_surface() {
    assert!(
        !ToolResult::success("plain".to_string()).renders_option_surface(),
        "an ordinary tool result must not end a turn"
    );
    // A refused option set (`ToolResult::error` from `sanitize_options`) never
    // reaches the stamping line, which is the guarantee the loop relies on.
    assert!(
        !ToolResult::error("too many options".to_string()).renders_option_surface(),
        "a refused option set renders nothing and must not end the turn"
    );
    assert!(
        ToolResult::success("surfaced".to_string())
            .with_metadata("option_surface".to_string(), "true".to_string())
            .renders_option_surface(),
        "the stamp `suggest_options` sets on its success path must be readable"
    );
}

// --- skill glob gate wiring (issue #150) ---

/// End-to-end config toggle: with a real SKILL.md (globs declared) in a
/// temp home's skills dir, `skill_glob_gate = true` blocks the first
/// matching call with a bounded NOTICE (#405 — the body does NOT ride the
/// rejection) and arms the identical retry (B1); `false` passes straight
/// through.
#[tokio::test]
async fn skill_gate_config_toggle_end_to_end() {
    use crate::config::profile::with_home_override_async;

    let tmp = tempfile::tempdir().expect("tmpdir");
    let skills_dir = tmp.path().join("skills").join("gate-probe");
    std::fs::create_dir_all(&skills_dir).expect("mkdir");
    std::fs::write(
        skills_dir.join("SKILL.md"),
        "---\nname: gate-probe\ndescription: probe\nglobs: **/gate-probe/**\n---\nGATE-PROBE-BODY\n",
    )
    .expect("write skill");

    with_home_override_async(tmp.path().to_path_buf(), async {
        crate::brain::skills::invalidate_globs_cache();
        let mut registry = ToolRegistry::new();
        registry.register(Arc::new(MockTool {
            name: "write_file".to_string(),
            requires_approval: false,
        }));

        let session = Uuid::new_v4();
        let context = ToolExecutionContext::new(session);
        let input = serde_json::json!({
            "path": format!("{}/gate-probe/inner/file.md", tmp.path().display()),
            "content": "x"
        });

        // Enabled (default): first call rejected with a bounded NOTICE.
        let blocked = registry
            .execute("write_file", input.clone(), &context)
            .await
            .expect("execute");
        let err_text = blocked.error.as_deref().unwrap_or(&blocked.output);
        assert!(
            err_text.contains("[SKILL GATE]"),
            "enabled gate must reject, got: {}",
            &err_text[..err_text.len().min(200)]
        );
        // #405: the notice names the skill and the route — and NOT the body.
        assert!(
            err_text.contains("gate-probe") && err_text.contains("load_brain_file 'gate-probe'"),
            "the notice must name the skill and its reload route, got: {}",
            &err_text[..err_text.len().min(200)]
        );
        assert!(
            !err_text.contains("GATE-PROBE-BODY"),
            "the skill body must NOT ride the rejection (#405), got: {}",
            &err_text[..err_text.len().min(200)]
        );
        // Identical retry passes (mark_seen armed it — B1).
        let retried = registry
            .execute("write_file", input.clone(), &context)
            .await
            .expect("execute");
        assert!(retried.success, "identical retry after the gate must pass");

        // Disabled: the SAME call (fresh session, never seen) passes.
        registry.set_skill_gate_enabled(false);
        let fresh = Uuid::new_v4();
        let ctx2 = ToolExecutionContext::new(fresh);
        let passed = registry
            .execute("write_file", input, &ctx2)
            .await
            .expect("execute");
        let ptxt = passed.error.as_deref().unwrap_or(&passed.output);
        assert!(
            !ptxt.contains("[SKILL GATE]"),
            "disabled gate must never emit a [SKILL GATE] rejection"
        );
    })
    .await;
}
