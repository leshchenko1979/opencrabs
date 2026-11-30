//! The read-only tool whitelist a CodeMode program may call.
//!
//! # Why a whitelist, and why this one
//!
//! A CodeMode program is untrusted code. Every capability it has is a host
//! function we chose to expose, so the set is the security boundary. The owner
//! ruling on #1127 is explicit: **read-only / structured tools only**.
//!
//! `bash` is deliberately absent even though the design doc's step 4 listed it.
//! Binding `bash` re-imports the entire host surface the sandbox exists to
//! remove, and the model already has `bash` as a first-class tool outside
//! CodeMode — inside a program it buys nothing and costs the whole sandbox.
//!
//! Writers, `spawn_agent`, channel sends and `run_code` itself (no recursion)
//! are absent **by construction**: they are not in [`BOUND_TOOL_NAMES`], so the
//! drive loop's lookup returns `NotFound` and the sandbox raises `NameError`.
//! There is no runtime check to get wrong — a name that is not in the table
//! cannot be called, and there is no path that consults the wider registry.
//!
//! Two bound tools are narrowed further, because their unrestricted form is not
//! read-only:
//! - `http_request` is **GET only** — POST/PUT/PATCH/DELETE mutate remote state.
//! - `plan` is **`show_plan` only** — every other operation changes plan state.
//!
//! `session_context` is bound unrestricted: it is the session's own scratch
//! memory, additive by nature, and the owner ruling names it as allowed.
//!
//! One consequence worth stating plainly: `http_request` also declares
//! `requires_approval() == true` for itself, so a GET inside a program is
//! refused unless the run is already approved (`ToolExecutionContext::auto_approve`).
//! That is the intended outcome — the alternative is a prompt the model cannot
//! answer from inside a program — and the refusal text tells the model to call
//! the tool directly, where a prompt is possible.

use crate::brain::tools::error::ToolError;
use crate::brain::tools::r#trait::{Tool, ToolExecutionContext, ToolResult};
use serde_json::Value;
use std::sync::Arc;

/// The exact set of tool names a CodeMode program may call.
///
/// This constant IS the whitelist. Tests assert the bound registry matches it
/// one-for-one, so widening the boundary is always a visible, reviewed edit
/// here rather than an accident elsewhere.
pub const BOUND_TOOL_NAMES: &[&str] = &[
    "read_file",
    "ls",
    "glob",
    "grep",
    "memory_search",
    "http_request",
    "session_context",
    "plan",
];

/// A narrowing applied on top of a tool's own behaviour.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Restriction {
    /// The tool is read-only as bound.
    None,
    /// `http_request`: only `method = "GET"` is allowed.
    GetOnly,
    /// `plan`: only `operation = "show_plan"` is allowed.
    ShowPlanOnly,
}

impl Restriction {
    /// Checks one call's arguments against this narrowing.
    ///
    /// # Errors
    /// [`ToolError::PermissionDenied`] naming the restriction and the allowed
    /// value, so the sandbox's exception text tells the model how to fix the
    /// program rather than only that it failed.
    pub fn check(&self, tool: &str, input: &Value) -> Result<(), ToolError> {
        match self {
            Self::None => Ok(()),
            Self::GetOnly => {
                let method = input.get("method").and_then(Value::as_str).unwrap_or("");
                if method.eq_ignore_ascii_case("GET") {
                    Ok(())
                } else {
                    Err(ToolError::PermissionDenied(format!(
                        "`{tool}` is bound read-only in CodeMode: only method=\"GET\" is allowed \
                         (got {method:?}). Mutating HTTP methods are not available inside run_code."
                    )))
                }
            }
            Self::ShowPlanOnly => {
                let operation = input.get("operation").and_then(Value::as_str).unwrap_or("");
                if operation == "show_plan" {
                    Ok(())
                } else {
                    Err(ToolError::PermissionDenied(format!(
                        "`{tool}` is bound read-only in CodeMode: only operation=\"show_plan\" is \
                         allowed (got {operation:?}). Every other plan operation changes state."
                    )))
                }
            }
        }
    }
}

/// One whitelisted tool: the real tool, its narrowing, and how it is advertised.
pub struct BoundTool {
    /// The Python-visible function name (identical to the tool name).
    pub name: &'static str,
    /// The real tool. Approval is decided from ITS own
    /// `requires_approval_for_input`, never from a table here.
    pub tool: Arc<dyn Tool>,
    /// The narrowing applied before the tool is executed.
    pub restriction: Restriction,
}

/// Builds the bound registry.
///
/// Fresh instances each call: every tool in the set is a unit struct with no
/// shared state, so construction is free and there is nothing to keep in sync.
#[must_use]
pub fn bound_tools() -> Vec<BoundTool> {
    use crate::brain::tools::{
        context::ContextTool, glob::GlobTool, grep::GrepTool, http::HttpClientTool, ls::LsTool,
        memory_search::MemorySearchTool, plan_tool::PlanTool, read::ReadTool,
    };

    vec![
        BoundTool {
            name: "read_file",
            tool: Arc::new(ReadTool),
            restriction: Restriction::None,
        },
        BoundTool {
            name: "ls",
            tool: Arc::new(LsTool),
            restriction: Restriction::None,
        },
        BoundTool {
            name: "glob",
            tool: Arc::new(GlobTool),
            restriction: Restriction::None,
        },
        BoundTool {
            name: "grep",
            tool: Arc::new(GrepTool),
            restriction: Restriction::None,
        },
        BoundTool {
            name: "memory_search",
            tool: Arc::new(MemorySearchTool),
            restriction: Restriction::None,
        },
        BoundTool {
            name: "http_request",
            tool: Arc::new(HttpClientTool),
            restriction: Restriction::GetOnly,
        },
        BoundTool {
            name: "session_context",
            tool: Arc::new(ContextTool),
            restriction: Restriction::None,
        },
        BoundTool {
            name: "plan",
            tool: Arc::new(PlanTool),
            restriction: Restriction::ShowPlanOnly,
        },
    ]
}

/// Looks a bound tool up by the name the sandbox called.
///
/// `None` is the whole security model: an unbound name — `bash`, `write_file`,
/// `spawn_agent`, `run_code` — simply is not here, so the drive loop answers
/// `NotFound` and the sandbox raises `NameError`.
#[must_use]
pub fn find(name: &str) -> Option<BoundTool> {
    bound_tools().into_iter().find(|b| b.name == name)
}

/// The preamble the model sees: bound signatures plus the Monty subset rules.
///
/// Signatures are generated from each tool's own `input_schema()`, so the
/// preamble cannot drift from what the tool actually accepts. Keyword-only is
/// stated because the drive loop rejects positional arguments (we do not know a
/// tool's parameter order, and guessing would silently swap arguments).
#[must_use]
pub fn preamble() -> String {
    let mut out =
        String::from("Bound functions (keyword arguments only — call `name(param=value)`):\n");
    for bound in bound_tools() {
        let schema = bound.tool.input_schema();
        let required: Vec<&str> = schema
            .get("required")
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();
        let params: Vec<String> = schema
            .get("properties")
            .and_then(Value::as_object)
            .map(|props| {
                props
                    .keys()
                    .map(|k| {
                        if required.contains(&k.as_str()) {
                            format!("{k}=")
                        } else {
                            format!("{k}=None")
                        }
                    })
                    .collect()
            })
            .unwrap_or_default();
        out.push_str(&format!(
            "  {}({}) -> str\n    {}\n",
            bound.name,
            params.join(", "),
            bound.tool.description()
        ));
    }
    out.push_str(
        "\nSandbox rules:\n\
         - A Python subset only: no third-party packages, no filesystem, no network, no subprocess.\n\
         - Not supported: `enum`, `logging`, and other stdlib modules outside the subset.\n\
         - Each bound call is a REAL tool execution with real cost — loop over results, do not \
         re-run the same search.\n\
         - A bound call that fails raises a Python exception you can catch and handle.\n",
    );
    out
}

/// Converts a suspension's keyword arguments into a tool input object.
///
/// # Errors
/// A `String` describing what the program did wrong; the drive loop turns it
/// into a Python `TypeError` inside the sandbox so the program can handle it.
pub fn kwargs_to_input(args: &monty_types::CallArgs) -> Result<Value, String> {
    let positional = args.args().len();
    if positional > 0 {
        return Err(format!(
            "bound tools take keyword arguments only, but {positional} positional argument(s) \
             were passed; call `name(param=value)`"
        ));
    }
    let mut map = serde_json::Map::new();
    for (key, value) in args.kwargs() {
        let key = key
            .as_str()
            .ok_or_else(|| "keyword argument names must be strings".to_string())?;
        map.insert(key.to_string(), object_ref_to_json(&value)?);
    }
    Ok(Value::Object(map))
}

/// Converts one sandbox value into JSON for the tool's `execute`.
///
/// The mapping is the obvious one: `None`→null, bool, int, float, str,
/// list/tuple→array, dict→object. Anything else is refused rather than coerced,
/// because a silent coercion is how a program passes a `set` where a list was
/// meant and gets a confusing tool error instead of a clear one.
pub fn object_ref_to_json(value: &monty_types::ObjectRef<'_>) -> Result<Value, String> {
    if let Some(b) = value.as_bool() {
        return Ok(Value::Bool(b));
    }
    if let Some(i) = value.as_int() {
        return Ok(Value::Number(i.into()));
    }
    if let Some(f) = value.as_float() {
        return serde_json::Number::from_f64(f)
            .map(Value::Number)
            .ok_or_else(|| format!("float {f} has no JSON representation"));
    }
    if let Some(s) = value.as_str() {
        return Ok(Value::String(s.to_string()));
    }
    if let Some(items) = value.items() {
        let arr: Result<Vec<Value>, String> = items.iter().map(object_ref_to_json).collect();
        return Ok(Value::Array(arr?));
    }
    if let Some(pairs) = value.pairs() {
        let mut map = serde_json::Map::new();
        for (k, v) in pairs {
            let key = k
                .as_str()
                .ok_or_else(|| "dict keys passed to a bound tool must be strings".to_string())?;
            map.insert(key.to_string(), object_ref_to_json(&v)?);
        }
        return Ok(Value::Object(map));
    }
    // `None` has no typed accessor that distinguishes it from "not that type",
    // so it is recognised last, by repr, after every typed read has failed.
    if value.py_repr() == "None" {
        return Ok(Value::Null);
    }
    Err(format!(
        "unsupported argument value {} — pass a str, int, float, bool, list, tuple, dict or None",
        value.py_repr()
    ))
}

/// The result of one bound call, already split for the sandbox.
pub struct CallOutcome {
    /// The text the program receives as the call's return value.
    pub value: String,
    /// `Some` when the tool failed; the drive loop raises it as a Python
    /// exception so the program can `try`/`except` around a failing call.
    pub error: Option<String>,
}

impl CallOutcome {
    /// Splits a `ToolResult` into the sandbox's return value / exception.
    pub fn from_result(result: ToolResult) -> Self {
        if result.success {
            Self {
                value: result.output,
                error: None,
            }
        } else {
            Self {
                value: String::new(),
                error: Some(
                    result
                        .error
                        .unwrap_or_else(|| "tool reported failure without a message".to_string()),
                ),
            }
        }
    }
}

/// Decides and executes one bound call.
///
/// Two gates, in this order, and the order is the point:
///
/// 1. **The narrowing** ([`Restriction`]) — a `POST` is refused for being a
///    `POST`, not for lacking approval, so the model's exception text names the
///    thing it must change.
/// 2. **The tool's own approval policy**, evaluated against the RUNTIME
///    arguments, and only satisfied by an already-approved run
///    ([`ToolExecutionContext::auto_approve`]). A call the sequential path would
///    have prompted for is refused here — never auto-approved, and never
///    silently downgraded to a different tool.
///
/// # Errors
/// [`ToolError::PermissionDenied`] from either gate (the message names which),
/// or the tool's own error.
pub async fn execute_bound(
    bound: &BoundTool,
    input: Value,
    context: &ToolExecutionContext,
) -> Result<ToolResult, ToolError> {
    bound.restriction.check(bound.name, &input)?;
    if bound.tool.requires_approval_for_input(&input) && !context.auto_approve {
        return Err(ToolError::PermissionDenied(format!(
            "`{}` needs user approval for these arguments, and this CodeMode run has no approval \
             granted. Call it directly as a tool instead of from `run_code`.",
            bound.name
        )));
    }
    bound.tool.execute(input, context).await
}
