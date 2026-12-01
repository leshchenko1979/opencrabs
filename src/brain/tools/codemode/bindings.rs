//! The tool whitelist a CodeMode program may call.
//!
//! # Why a whitelist, and why this one
//!
//! A CodeMode program is untrusted code. Every capability it has is a host
//! function we chose to expose, so the set is the security boundary.
//!
//! The boundary has two tiers, and the difference is WHERE the instance comes
//! from rather than what it does:
//!
//! - **Always bound** ([`ALWAYS_BOUND_TOOL_NAMES`]): six read-only or
//!   structured tools built from unit structs with no dependencies. They bind in
//!   every context, including the ones with no live tool registry (tests, cron
//!   turns), so a program always has *something* to call.
//! - **Bound when the session holds them** ([`REGISTRY_BOUND_TOOL_NAMES`]): the
//!   agent and task verbs — `session_notify`, `await`, `tasks_list`,
//!   `task_output`, `spawn_agent`, `tell`, `cancel`, `status`. They are resolved
//!   from the live registry in [`ToolExecutionContext::parent_tool_registry`],
//!   never constructed here, because they need wiring this module cannot supply
//!   (`AwaitTool` holds a `SessionBindingRepository`, the sub-agent verbs hold a
//!   `SubAgentManager`).
//!
//! # The no-grandchildren guard
//!
//! Resolving from the live registry is also the security property, and it is
//! the ONLY one needed: `spawn_agent`, `tell`, `cancel`, `status` and
//! `session_notify` are all in
//! [`ALWAYS_EXCLUDED`](crate::brain::tools::subagent::agent_type::ALWAYS_EXCLUDED),
//! which strips them from every CHILD registry
//! ([`build_child_registry`](crate::brain::tools::subagent_host::build_child_registry)).
//! `run_code` itself is NOT excluded, so a child does hold it — but that child's
//! registry resolves none of those five names, so its `run_code` binds none of
//! them and a program cannot spawn a grandchild. A tool the context does not
//! hold is not bound, full stop, whatever the reason it is missing.
//!
//! `await`, `tasks_list` and `task_output` are NOT in `ALWAYS_EXCLUDED`, so a
//! child does bind those three. That is deliberate and harmless: all three are
//! monitoring surfaces scoped to the caller's own session, so a child reading
//! its own detached runs and its own children sees nothing it does not already
//! own.
//!
//! `bash` is deliberately absent. Binding `bash` re-imports the entire host
//! surface the sandbox exists to remove, and the model already has `bash` as a
//! first-class tool outside CodeMode — inside a program it buys nothing and
//! costs the whole sandbox. `write_file`, `edit_file` and the other writers are
//! absent for the same reason, and `run_code` itself is never bound (no
//! recursion).
//!
//! One bound tool is narrowed further, because its unrestricted form is not
//! read-only:
//! - `http_request` is **GET only** — POST/PUT/PATCH/DELETE mutate remote state.
//!
//! # Three consequences worth stating plainly
//!
//! `http_request` also declares `requires_approval() == true` for itself, so a
//! GET inside a program is refused unless the run is already approved
//! (`ToolExecutionContext::auto_approve`). `spawn_agent` and `tell` do the same,
//! for the same reason. That is the intended outcome — the alternative is a
//! prompt the model cannot answer from inside a program — and the refusal text
//! tells the model to call the tool directly, where a prompt is possible.
//!
//! `await`'s PARK path ends the caller's turn by returning a result carrying
//! `end_turn` metadata. A bound call discards metadata (the program receives
//! text), so only `await`'s blocking form — `subject='run'` with `wait_secs` —
//! is meaningful inside a program. A program that parks gets the receipt text
//! and keeps running; the record is still written, so nothing is lost, but the
//! turn does not end here. Prefer calling `await` directly.
//!
//! A READ-ONLY child loses `run_code` entirely. `run_code` now declares
//! `read_only: false` (it can notify, spawn, tell and await), and
//! [`restrict_registry_to_read_only`](crate::brain::tools::plan_gate::restrict_registry_to_read_only)
//! strips every tool whose hint is not `read_only` — so a child spawned under an
//! Editing parent, or with an explicit read-only grant, does not hold `run_code`
//! at all. That is the correct direction (a read-only child must not act), and
//! it costs nothing the child could otherwise do: every tool `run_code` would
//! bind for it is itself read-only, and the child can call those directly.

use crate::brain::tools::error::ToolError;
use crate::brain::tools::r#trait::{Tool, ToolExecutionContext, ToolResult};
use serde_json::Value;
use std::sync::Arc;

/// The MAXIMUM set of tool names a CodeMode program may call.
///
/// This is the superset, not the actual bound set. [`bound_tools`] always binds
/// [`ALWAYS_BOUND_TOOL_NAMES`] and binds a [`REGISTRY_BOUND_TOOL_NAMES`] entry
/// only when the execution context's live registry resolves it — so the real
/// bound set is a SUBSET of this list, and it is empty-of-the-second-tier in
/// contexts with no registry stamped (tests, cron turns).
///
/// Keep this list the union of the two tiers: it is what tests and docs reason
/// about, and widening the boundary stays a visible, reviewed edit here rather
/// than an accident elsewhere.
pub const BOUND_TOOL_NAMES: &[&str] = &[
    // ── always bound ───────────────────────────────────────────────────────
    "read_file",
    "ls",
    "glob",
    "grep",
    "memory_search",
    "http_request",
    // ── bound when the live registry holds them ────────────────────────────
    "session_notify",
    "await",
    "tasks_list",
    "task_output",
    "spawn_agent",
    "tell",
    "cancel",
    "status",
];

/// The tools bound in EVERY context, registry or not.
///
/// All six are unit structs with no dependencies, so binding them cannot fail
/// and cannot drag in state a test or a cron turn does not have.
pub const ALWAYS_BOUND_TOOL_NAMES: &[&str] = &[
    "read_file",
    "ls",
    "glob",
    "grep",
    "memory_search",
    "http_request",
];

/// The agent and task verbs, bound only when the live registry resolves them.
///
/// Five of the eight (`session_notify`, `spawn_agent`, `tell`, `cancel`,
/// `status`) are in
/// [`ALWAYS_EXCLUDED`](crate::brain::tools::subagent::agent_type::ALWAYS_EXCLUDED),
/// so they never bind in a child — which is what stops a program from spawning
/// grandchildren. `await`, `tasks_list` and `task_output` are not excluded and
/// are harmless for a child: each is scoped to the caller's own session.
pub const REGISTRY_BOUND_TOOL_NAMES: &[&str] = &[
    "session_notify",
    "await",
    "tasks_list",
    "task_output",
    "spawn_agent",
    "tell",
    "cancel",
    "status",
];

/// A narrowing applied on top of a tool's own behaviour.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Restriction {
    /// No extra narrowing: the tool runs exactly as it does outside CodeMode.
    ///
    /// NOT a read-only claim — several tools bound with `None` modify session
    /// state (`session_notify`, `spawn_agent`, `tell`, `await`). What keeps a
    /// program from writing FILES is the whitelist itself, not this variant.
    None,
    /// `http_request`: only `method = "GET"` is allowed.
    GetOnly,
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

/// Builds the bound registry for THIS execution context.
///
/// Two tiers (see the module docs): the six always-bound tools are constructed
/// fresh (unit structs, free), and each registry-bound name is RESOLVED from
/// [`ToolExecutionContext::parent_tool_registry`] rather than constructed —
/// which both supplies the wiring these tools need and enforces
/// `ALWAYS_EXCLUDED` for free, because a child's registry has those names
/// stripped.
///
/// A registry-bound name the context does not resolve is skipped entirely: it
/// is not bound, and [`preamble`] does not advertise it. That is the whole
/// no-grandchildren guard.
#[must_use]
pub fn bound_tools(context: &ToolExecutionContext) -> Vec<BoundTool> {
    let mut bound = always_bound_tools();

    // Resolve from the LIVE registry rather than constructing a fresh instance.
    // This buys two things at once: the tool arrives fully wired (`AwaitTool`
    // holds a `SessionBindingRepository`, the sub-agent verbs hold a
    // `SubAgentManager`), and `ALWAYS_EXCLUDED` is honoured for free — a child's
    // registry has these names stripped, so a child's `run_code` binds nothing
    // it does not already hold and cannot spawn grandchildren.
    if let Some(registry) = context.parent_tool_registry.as_ref() {
        for &name in REGISTRY_BOUND_TOOL_NAMES {
            let Some(tool) = registry.get(name) else {
                continue;
            };
            bound.push(BoundTool {
                name,
                tool,
                restriction: Restriction::None,
            });
        }
    }

    bound
}

/// The six tools bound in every context, registry or not.
///
/// Driven by [`ALWAYS_BOUND_TOOL_NAMES`] so the list and the constructed set
/// cannot drift: a name added to the constant without a constructor arm is
/// silently skipped here, and `always_bound_names_match_the_constructed_set`
/// in `codemode_test.rs` fails on it.
#[must_use]
fn always_bound_tools() -> Vec<BoundTool> {
    use crate::brain::tools::{
        glob::GlobTool, grep::GrepTool, http::HttpClientTool, ls::LsTool,
        memory_search::MemorySearchTool, read::ReadTool,
    };

    ALWAYS_BOUND_TOOL_NAMES
        .iter()
        .filter_map(|&name| {
            // The tool and its narrowing are matched separately, and the tool
            // match carries an explicit `Arc<dyn Tool>` annotation: that is what
            // makes each arm coerce from its concrete type, rather than relying
            // on tuple-element coercion (which is not a coercion site).
            let tool: Arc<dyn Tool> = match name {
                "read_file" => Arc::new(ReadTool),
                "ls" => Arc::new(LsTool),
                "glob" => Arc::new(GlobTool),
                "grep" => Arc::new(GrepTool),
                "memory_search" => Arc::new(MemorySearchTool),
                "http_request" => Arc::new(HttpClientTool),
                // A declared name with no arm here is SKIPPED, not a panic: a
                // test or cron turn must still get the tools that do resolve.
                // `always_bound_names_match_the_constructed_set` fails on the
                // resulting length mismatch, so the skip cannot go unnoticed.
                _ => return None,
            };
            let restriction = match name {
                "http_request" => Restriction::GetOnly,
                _ => Restriction::None,
            };
            Some(BoundTool {
                name,
                tool,
                restriction,
            })
        })
        .collect()
}

/// Looks a bound tool up by the name the sandbox called, for this context.
///
/// `None` is the security model: an unbound name — `bash`, `write_file`,
/// `spawn_agent` in a child, `run_code` — is not in the table, so the drive loop
/// answers `NotFound` and the sandbox raises `NameError`.
#[must_use]
pub fn find(name: &str, context: &ToolExecutionContext) -> Option<BoundTool> {
    bound_tools(context).into_iter().find(|b| b.name == name)
}

/// The preamble the model sees: bound signatures plus the Monty subset rules.
///
/// Signatures are generated from each tool's own `input_schema()`, so the
/// preamble cannot drift from what the tool actually accepts. Keyword-only is
/// stated because the drive loop rejects positional arguments (we do not know a
/// tool's parameter order, and guessing would silently swap arguments).
///
/// Generated from `context` so it advertises exactly what [`bound_tools`] would
/// bind here: a registry-bound name this session does not hold is absent from
/// the preamble too, never advertised-but-missing.
#[must_use]
pub fn preamble(context: &ToolExecutionContext) -> String {
    let mut out =
        String::from("Bound functions (keyword arguments only — call `name(param=value)`):\n");
    for bound in bound_tools(context) {
        out.push_str(&signature_line(&bound));
    }
    out.push_str(
        "\nSandbox rules:\n\
         - A Python subset only: no third-party packages, no filesystem, no network, no subprocess.\n\
         - Not supported: `enum`, `logging`, and other stdlib modules outside the subset.\n\
         - Each call starts a CLEAN interpreter: variables, imports and open files from an earlier\n\
           call do NOT exist. Rebuild state, or pass it in as a literal — do not assume a name you\n\
           bound last call still resolves.\n\
         - Each bound call is a REAL tool execution with real cost — loop over results, do not \
         re-run the same search.\n\
         - A bound call that fails raises a Python exception you can catch and handle.\n",
    );
    out
}

/// The signature block baked into `run_code`'s static `description()`.
///
/// [`preamble`] needs an execution context, and `Tool::description` has none: it
/// returns `&str` from a field built at construction, and
/// `build_child_registry` copies the same `Arc<dyn Tool>` into every child, so
/// one string is shared by the parent and all its children. A per-context
/// signature list therefore cannot live in the description.
///
/// What the description CAN say honestly is both tiers at once: the six
/// always-bound signatures in full, then the agent and task verbs named as
/// conditional. That is the truth on every surface — a parent holds them and a
/// child does not — and it never promises a function that will raise
/// `NameError`. The verbs are named without parameters because seven of the
/// eight are CORE tools whose schemas already ship in the same request, so the
/// model can read their parameters there; `session_notify` is the exception
/// (extended, and absent from headless surfaces entirely), which is exactly why
/// it is listed as conditional rather than as a signature.
#[must_use]
pub fn description_preamble() -> String {
    let mut out =
        String::from("Bound functions (keyword arguments only — call `name(param=value)`):\n");
    for bound in always_bound_tools() {
        out.push_str(&signature_line(&bound));
    }
    out.push_str(&format!(
        "\nAlso bound when THIS session holds them (a parent session does; a sub-agent \
         session holds none of the spawn/tell/cancel/status/notify verbs and only its own \
         run/task records): {}.\n",
        REGISTRY_BOUND_TOOL_NAMES.join(", ")
    ));
    out.push_str(
        "\nSandbox rules:\n\
         - A Python subset only: no third-party packages, no filesystem, no network, no subprocess.\n\
         - Not supported: `enum`, `logging`, and other stdlib modules outside the subset.\n\
         - Each call starts a CLEAN interpreter: variables, imports and open files from an earlier\n\
           call do NOT exist. Rebuild state, or pass it in as a literal — do not assume a name you\n\
           bound last call still resolves.\n\
         - Each bound call is a REAL tool execution with real cost — loop over results, do not \
         re-run the same search.\n\
         - A bound call that fails raises a Python exception you can catch and handle.\n",
    );
    out
}

/// One advertised signature, generated from the tool's own schema.
fn signature_line(bound: &BoundTool) -> String {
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
    format!(
        "  {}({}) -> str\n    {}\n",
        bound.name,
        params.join(", "),
        bound.tool.description()
    )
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
