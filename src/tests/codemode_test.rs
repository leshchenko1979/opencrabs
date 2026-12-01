//! CodeMode (#1127) — the security boundary, the fail-closed worker, the caps,
//! and the prompt paragraph.
//!
//! What these tests are FOR, in one sentence each:
//!
//! 1. **The whitelist is the boundary, in two tiers** — [`BOUND_TOOL_NAMES`] is
//!    the MAXIMUM set (always-bound tools plus the agent/task verbs that bind
//!    only when the live registry holds them). The always-bound tier is asserted
//!    against a bare context, the full set against a real parent registry, so
//!    widening the boundary is always a visible, reviewed edit. No shell, the
//!    set of bound tools that modify system state is asserted EXACTLY, and a
//!    CHILD registry binds none of the spawn/tell/cancel/status/notify verbs
//!    while `run_code` itself IS present (the no-grandchildren guard). A
//!    READ-ONLY child loses `run_code` altogether, because its `read_only:
//!    false` hint is what the #649 strip keys on.
//! 2. **The narrowing actually narrows** — `http_request` is GET-only, and the
//!    refusal must name the fix.
//! 3. **Approval is refused, never granted** — a call the sequential path would
//!    have prompted for fails under a non-auto-approve context.
//! 4. **Argument marshalling is keyword-only** — positional calls are refused
//!    with the fix, and the value mapping is the obvious one.
//! 5. **Fail closed** — no worker binary means disabled, with the env var
//!    named, and no in-process fallback in the dependency graph.
//! 6. **Caps** — the timeout clamps into its range and the schema matches it.
//! 7. **The prompt paragraph** — the description says the things the model must
//!    know, and the generated preamble advertises exactly what is bound.
//! 8. **The tool is absent when the flag is off** — not registered at all.

use crate::brain::tools::codemode::bindings::{
    ALWAYS_BOUND_TOOL_NAMES, BOUND_TOOL_NAMES, REGISTRY_BOUND_TOOL_NAMES, Restriction, bound_tools,
    execute_bound, find, kwargs_to_input, preamble,
};
use crate::brain::tools::codemode::run::{
    DEFAULT_CODEMODE_TIMEOUT_SECS, MAX_CODEMODE_TIMEOUT_SECS, RunCodeTool, clamp_timeout_secs,
};
use crate::brain::tools::codemode::worker::{MONTY_BIN_ENV, WorkerSearch, resolve_monty_worker};
use crate::brain::tools::registry::ToolRegistry;
use crate::brain::tools::r#trait::{Tool, ToolExecutionContext};
use crate::cli::tool_setup::register_core_agent_tools;
use crate::config::Config;
use crate::db::Database;
use monty_types::{CallArgs, MontyObject};
use serde_json::json;
use std::sync::Arc;

/// A context that grants nothing. `auto_approve: false` is the DEFAULT and the
/// realistic case: a model-emitted `run_code` call does not imply the user
/// approved the tools it will reach for.
///
/// No registry is stamped, so this is also the shape a test or a cron turn has:
/// only the always-bound tier resolves.
fn unapproved_context() -> ToolExecutionContext {
    ToolExecutionContext::new(uuid::Uuid::new_v4())
}

/// A real parent-session registry, built by the SAME constructor the TUI and
/// the daemon use, so the names bound here are the names that actually ship.
///
/// `codemode_enabled` is turned ON for this registry. That is not a test
/// convenience: a session can only call `run_code` if it HOLDS `run_code`, so a
/// realistic parent has it registered. Leaving it off would also make the
/// no-grandchildren test pass for the wrong reason (`run_code` absent from the
/// child instead of present-and-narrowed).
///
/// Returns the manager alongside it because `build_child_registry` needs one to
/// rebind `tool_search` and to register `report_progress`.
async fn parent_registry() -> (
    Arc<ToolRegistry>,
    Arc<crate::brain::tools::subagent::SubAgentManager>,
) {
    let db = Database::connect_in_memory().await.expect("in-memory db");
    db.run_migrations().await.expect("migrations");
    let mut config = Config::default();
    config.agent.codemode_enabled = true;
    let registry = Arc::new(ToolRegistry::new());
    let manager = register_core_agent_tools(&registry, &db, &config, false);
    (registry, manager)
}

/// The execution context a normal (root) session has: the live registry stamped.
fn parent_context(registry: &Arc<ToolRegistry>) -> ToolExecutionContext {
    let mut context = ToolExecutionContext::new(uuid::Uuid::new_v4());
    context.parent_tool_registry = Some(registry.clone());
    context
}

fn bound_names(context: &ToolExecutionContext) -> Vec<&'static str> {
    bound_tools(context).iter().map(|b| b.name).collect()
}

// ═══════════════════════════════════════════════════════════════════════════
// 1. The whitelist is the boundary, in two tiers (and no grandchildren)
// ═══════════════════════════════════════════════════════════════════════════

/// The always-bound tier resolves against a BARE context, and is exactly
/// [`ALWAYS_BOUND_TOOL_NAMES`] — every declared name, and nothing else.
///
/// A context with no registry is what a test or a cron turn has, and it must
/// still bind a usable set. This is also the test that catches the silent trap
/// in `always_bound_tools()`: it is driven by the constant and SKIPS a name it
/// has no `match` arm for (correct at runtime — a missing arm must not panic),
/// so a name added to the constant without an arm would advertise a function
/// that resolves to nothing. The length check below fails on exactly that.
#[test]
fn always_bound_names_match_the_constructed_set() {
    let constructed = bound_tools(&unapproved_context());
    let bound: Vec<&str> = constructed.iter().map(|b| b.name).collect();

    assert_eq!(
        bound.len(),
        ALWAYS_BOUND_TOOL_NAMES.len(),
        "a context with no registry must bind exactly the always-bound tier, but bound {} of {} \
         — a declared name has no constructor arm in `always_bound_tools()`.\n\
         bound:    {bound:?}\n\
         declared: {ALWAYS_BOUND_TOOL_NAMES:?}",
        bound.len(),
        ALWAYS_BOUND_TOOL_NAMES.len()
    );
    for name in &bound {
        assert!(
            ALWAYS_BOUND_TOOL_NAMES.contains(name),
            "`{name}` is bound without a registry but is not in ALWAYS_BOUND_TOOL_NAMES"
        );
    }
    for name in ALWAYS_BOUND_TOOL_NAMES {
        assert!(
            bound.contains(name),
            "`{name}` is in ALWAYS_BOUND_TOOL_NAMES but a bare context did not bind it; a \
             program calling it would get NameError despite the prompt advertising it"
        );
        assert!(
            find(name, &unapproved_context()).is_some(),
            "`{name}` is declared always-bound but does not resolve through find() on a bare context"
        );
    }
}

/// A real parent-session registry binds the FULL maximum set, and nothing else.
///
/// This is the one-for-one check, and it is run against a registry built by the
/// constructor that actually ships, so the names asserted are the names a real
/// session holds.
#[tokio::test]
async fn a_parent_session_binds_the_whole_maximum_set() {
    let (registry, _manager) = parent_registry().await;
    let context = parent_context(&registry);
    let bound = bound_names(&context);
    let missing: Vec<&str> = REGISTRY_BOUND_TOOL_NAMES
        .iter()
        .copied()
        .filter(|n| !registry.has_tool(n))
        .collect();
    assert_eq!(
        bound.len(),
        BOUND_TOOL_NAMES.len(),
        "a parent session must bind every name in BOUND_TOOL_NAMES.\n\
         bound:    {bound:?}\n\
         declared: {BOUND_TOOL_NAMES:?}\n\
         missing from the registry: {missing:?}"
    );
    for name in &bound {
        assert!(
            BOUND_TOOL_NAMES.contains(name),
            "`{name}` is bound but not declared in BOUND_TOOL_NAMES; declare it there so the \
             boundary stays one visible list"
        );
    }
    for name in BOUND_TOOL_NAMES {
        assert!(
            bound.contains(name),
            "`{name}` is declared in BOUND_TOOL_NAMES but a parent session did not bind it; a \
             program calling it would get NameError despite the prompt advertising it"
        );
    }
}

/// `BOUND_TOOL_NAMES` is exactly the union of the two tiers.
///
/// Keeps the maximum-set constant from drifting away from the two lists that
/// actually drive binding.
#[test]
fn the_maximum_set_is_the_union_of_its_two_tiers() {
    for name in ALWAYS_BOUND_TOOL_NAMES
        .iter()
        .chain(REGISTRY_BOUND_TOOL_NAMES)
    {
        assert!(
            BOUND_TOOL_NAMES.contains(name),
            "`{name}` is in a tier but not in BOUND_TOOL_NAMES"
        );
    }
    for name in BOUND_TOOL_NAMES {
        assert!(
            ALWAYS_BOUND_TOOL_NAMES.contains(name) || REGISTRY_BOUND_TOOL_NAMES.contains(name),
            "`{name}` is in BOUND_TOOL_NAMES but in neither tier, so nothing would ever bind it"
        );
    }
    // No name may sit in both tiers: the always-bound tier is constructed and
    // the registry tier is resolved, and a name in both would bind twice.
    for name in REGISTRY_BOUND_TOOL_NAMES {
        assert!(
            !ALWAYS_BOUND_TOOL_NAMES.contains(name),
            "`{name}` is in both tiers"
        );
    }
}

/// Every bound name resolves through [`find`], and `find` is the only lookup.
///
/// `find` returning `None` is the entire "absent by construction" mechanism, so
/// it has to be correct for both directions: bound names resolve, everything
/// else does not.
#[tokio::test]
async fn find_resolves_the_bound_set_and_nothing_else() {
    let (registry, _manager) = parent_registry().await;
    let context = parent_context(&registry);

    for name in BOUND_TOOL_NAMES {
        assert!(
            find(name, &context).is_some(),
            "`{name}` is whitelisted and a parent session must resolve it through find()"
        );
    }
    // The other direction of the two-tier rule: a name that IS whitelisted still
    // does not resolve when the context holds no registry. This is the mechanism
    // that stops a child from spawning a grandchild, and asserting it here keeps
    // it a property of `find` rather than of the child-registry build.
    for registry_only in REGISTRY_BOUND_TOOL_NAMES {
        assert!(
            find(registry_only, &unapproved_context()).is_none(),
            "`{registry_only}` is registry-bound, so a context with NO registry must not resolve \
             it — otherwise the tier would be decorative and a child could reach the verbs its \
             own registry does not hold"
        );
    }
    // The names that MUST NOT resolve even in a full parent session. Each one
    // is either a writer, a privileged surface, or the tool itself (recursion).
    for forbidden in [
        "bash",
        "write_file",
        "edit_file",
        "write_opencrabs_file",
        "hashline_edit",
        "run_code",
        "cron_manage",
        "evolve",
        "config_manager",
        "telegram_send",
        "discord_send",
        "execute_code",
        "notebook_edit",
        "plan",
        "session_context",
        "plan_gate",
        "report_progress",
        "suggest_options",
        "tool_search",
    ] {
        assert!(
            find(forbidden, &context).is_none(),
            "`{forbidden}` must NOT be callable from a CodeMode program. If this is a deliberate \
             widening, edit BOUND_TOOL_NAMES and its doc comment in the same commit."
        );
    }
}

/// THE no-grandchildren guard: a CHILD registry binds none of the verbs that
/// would let a program spawn, steer or notify.
///
/// `run_code` itself IS copied into a child (it is not in `ALWAYS_EXCLUDED`), so
/// the guard cannot be "the child has no `run_code`". It is that the child's
/// `run_code` resolves nothing from `REGISTRY_BOUND_TOOL_NAMES` for the five
/// names `ALWAYS_EXCLUDED` strips — so a program in a child cannot spawn a
/// grandchild, steer a sibling, or push into another session's queue.
///
/// Built with the REAL `build_child_registry`, so this tests the shipped strip
/// rather than a hand-rolled imitation of it.
#[tokio::test]
async fn a_child_session_binds_none_of_the_spawn_steer_notify_verbs() {
    let (registry, manager) = parent_registry().await;
    let child = crate::brain::tools::subagent::build_child_registry(&registry, &manager);

    // Precondition: the child really does hold `run_code`, so the test is
    // exercising the registry guard rather than a missing tool.
    assert!(
        child.has_tool("run_code"),
        "CONTROL: run_code must be reachable by a child, otherwise this test would pass \
         for the wrong reason (the whole point is that run_code IS there and still binds \
         none of the verbs)"
    );

    let child_context = parent_context(&child);
    let bound = bound_names(&child_context);

    for verb in ["spawn_agent", "tell", "cancel", "status", "session_notify"] {
        assert!(
            !bound.contains(&verb),
            "a CHILD session's run_code must not bind `{verb}`: it is in ALWAYS_EXCLUDED, so \
             binding it would let a program spawn a grandchild or steer a sibling. bound: {bound:?}"
        );
        assert!(
            find(verb, &child_context).is_none(),
            "`{verb}` must not resolve through find() in a child context"
        );
    }

    // The monitoring trio is NOT excluded, so a child DOES bind it. That is
    // deliberate (each is scoped to the caller's own session) and pinned here so
    // the asymmetry is visible rather than accidental.
    for monitor in ["await", "tasks_list", "task_output"] {
        assert!(
            bound.contains(&monitor),
            "`{monitor}` is not in ALWAYS_EXCLUDED, so a child binds it — this is intended, \
             and pinning it keeps the asymmetry between the two groups visible. bound: {bound:?}"
        );
    }

    // The always-bound tier is still intact in a child.
    for name in ALWAYS_BOUND_TOOL_NAMES {
        assert!(
            bound.contains(name),
            "a child must still bind the always-bound tool `{name}`"
        );
    }
}

/// A READ-ONLY child loses `run_code` entirely.
///
/// The third consequence of the widening, and the one that is easiest to get
/// wrong: `run_code` now declares `read_only: false`, and
/// [`restrict_registry_to_read_only`] strips every tool whose hint is not
/// read-only. So a child spawned under an Editing parent — or with an explicit
/// read-only grant — does not hold `run_code` at all.
///
/// That is the CORRECT direction (a read-only child must not act), and it costs
/// the child nothing: every tool `run_code` would bind for it is itself
/// read-only, so the child can call those directly. Pinned here because the
/// strip is driven by a hint declared in `run.rs` and the consequence is
/// documented in `bindings.rs`; without this test the two could drift and a
/// read-only child would quietly regain an acting surface.
#[tokio::test]
async fn a_read_only_child_loses_run_code() {
    let (registry, manager) = parent_registry().await;
    let child = crate::brain::tools::subagent::build_child_registry(&registry, &manager);

    // CONTROL: the child holds `run_code` BEFORE the strip. Without this, the
    // assertion below would pass because the tool was never there.
    assert!(
        child.has_tool("run_code"),
        "CONTROL: run_code is not in ALWAYS_EXCLUDED, so a child must hold it before the \
         read-only strip — otherwise this test passes for the wrong reason"
    );

    crate::brain::tools::plan_gate::restrict_registry_to_read_only(&child);

    assert!(
        !child.has_tool("run_code"),
        "a read-only child must NOT hold run_code: run_code declares read_only: false because \
         it can notify, spawn and tell, and the read-only strip is what keeps a write-frozen \
         child from acting through a program"
    );
    // The strip is not indiscriminate: the read-only tools a child would use
    // directly survive it, which is why losing run_code costs it nothing.
    for name in ALWAYS_BOUND_TOOL_NAMES {
        assert!(
            child.has_tool(name),
            "`{name}` is read-only, so the strip must leave it — the child calls these directly \
             instead of through run_code"
        );
    }
}

/// No bound tool may reach the SHELL — and the set that reaches the SYSTEM is
/// exactly the named agent verbs.
///
/// The whitelist is a list of names; this asserts what each NAME can actually
/// do. A future edit that swaps `ReadTool` for `BashTool` under the same name
/// passes the name check and fails here.
///
/// `SystemModification` is no longer forbidden outright — `session_notify` and
/// `spawn_agent`/`tell` genuinely modify session state, and denying it would be
/// the dishonest declaration #1127 just fixed. What matters is that the set is
/// EXACT: a future widening to a writer is a visible edit to the list below, not
/// a silent capability gain.
#[tokio::test]
async fn no_bound_tool_reaches_the_shell_and_the_system_set_is_exact() {
    use crate::brain::tools::r#trait::ToolCapability;

    let (registry, _manager) = parent_registry().await;
    let context = parent_context(&registry);

    let mut system_modifiers: Vec<&str> = Vec::new();
    for bound in bound_tools(&context) {
        let caps = bound.tool.capabilities();
        assert!(
            !caps.contains(&ToolCapability::ExecuteShell),
            "`{}` is bound but declares ExecuteShell; `bash` is absent for exactly this reason \
             and no bound tool may re-import the shell",
            bound.name
        );
        if caps.contains(&ToolCapability::SystemModification) {
            system_modifiers.push(bound.name);
        }
    }
    system_modifiers.sort_unstable();

    // The EXACT expected holder set. `spawn_agent` and `tell` create and restart
    // a child; `session_notify` pushes into another session's queue; `await`
    // records scheduling state on the session binding.
    assert_eq!(
        system_modifiers,
        vec!["await", "session_notify", "spawn_agent", "tell"],
        "the set of bound tools declaring SystemModification changed. That is allowed, but it \
         must be a deliberate edit to this list: a new system modifier inside run_code widens \
         what a program can change and belongs in the commit that adds it."
    );
}

/// NO bound tool declares a plan or file write capability — the additive writer
/// set is EXACTLY empty.
///
/// `WriteFiles`/`PlanManagement` are what `plan_gate.rs` keys its session-`.md`
/// write check on, so a bound tool declaring either would give a program a path
/// into the plan surface. The agent verbs are `SystemModification` (session
/// state), not `WriteFiles`, and this test pins that separation: it fails the
/// moment a tool that can write a FILE is bound, which is the widening that
/// would actually matter.
#[tokio::test]
async fn no_bound_tool_declares_a_file_or_plan_write_capability() {
    use crate::brain::tools::r#trait::ToolCapability;

    let (registry, _manager) = parent_registry().await;
    let context = parent_context(&registry);

    let mut writers: Vec<&str> = Vec::new();
    for bound in bound_tools(&context) {
        let caps = bound.tool.capabilities();
        if caps.contains(&ToolCapability::WriteFiles)
            || caps.contains(&ToolCapability::PlanManagement)
        {
            writers.push(bound.name);
        }
    }
    writers.sort_unstable();
    assert!(
        writers.is_empty(),
        "bound tools declaring WriteFiles/PlanManagement: {writers:?}. No CodeMode program may \
         write files or plan state; adding one widens the boundary AND invalidates run_code's \
         hints, which plan_gate.rs trusts."
    );
}

/// `run_code` is NOT read_only, and its hint agrees with what is bound.
///
/// `plan_gate.rs` treats `read_only` as its SOLE signal, so a mutator that
/// claims `read_only: true` silently disables the gate — the exact defect
/// #1127 fixed on `session_notify`. Now that writers are bound, `run_code` must
/// declare `read_only: false`, and this test fails if either side drifts: if a
/// mutator is bound while the hint claims read-only, or the hint flips while
/// nothing bound writes.
#[tokio::test]
async fn run_code_is_not_read_only_and_agrees_with_its_bindings() {
    use crate::brain::tools::r#trait::ToolCapability;

    let tool = RunCodeTool::new(DEFAULT_CODEMODE_TIMEOUT_SECS);
    let hints = tool.hints();
    assert!(
        !hints.read_only,
        "run_code must NOT declare read_only: session_notify/spawn_agent/tell/await are bound \
         and write session state, so claiming read_only would disable plan_gate.rs's check"
    );
    assert!(
        !hints.destructive,
        "run_code is additive, not destructive — nothing reachable here removes workspace content"
    );
    assert!(
        hints.open_world,
        "run_code is open-world: a bound GET reaches the network"
    );

    // The agreement check. Any bound mutator (SystemModification, WriteFiles or
    // PlanManagement) makes `read_only: false` mandatory; if none is bound, the
    // hint and the bindings disagree in the other direction.
    let (registry, _manager) = parent_registry().await;
    let context = parent_context(&registry);
    let mutators: Vec<&str> = bound_tools(&context)
        .into_iter()
        .filter(|b| {
            let caps = b.tool.capabilities();
            caps.contains(&ToolCapability::SystemModification)
                || caps.contains(&ToolCapability::WriteFiles)
                || caps.contains(&ToolCapability::PlanManagement)
        })
        .map(|b| b.name)
        .collect();

    assert!(
        !mutators.is_empty(),
        "run_code declares read_only: false but no bound tool is a mutator — either the binding \
         lost its writers or the hint should be read_only again; the two must move together"
    );
}

/// No prompt surface still calls `run_code`'s bound set "read-only".
///
/// The hint above is the machine-readable half of the same claim; this is the
/// prose half, and it is the half that reaches the MODEL. `BRAIN_PREAMBLE` said
/// "calls read-only tools directly" in both the third-call rule and the tool
/// list, which after the widening is the same false claim `read_only: true` was:
/// a model that reads it plans a program that only reads, and is then surprised
/// by a notify or a spawn. Two separate strings, so both are pinned.
#[test]
fn no_prompt_surface_still_calls_run_codes_bindings_read_only() {
    let preamble = crate::brain::prompt_builder::BRAIN_PREAMBLE;
    let tool = RunCodeTool::new(DEFAULT_CODEMODE_TIMEOUT_SECS);
    let description = tool.description();
    for (surface, text) in [
        ("BRAIN_PREAMBLE", preamble),
        ("run_code description", description),
    ] {
        assert!(
            !text.contains("read-only tools"),
            "`{surface}` must not describe run_code's bound set as read-only: it now includes \
             agent verbs that write session state, and a model reading this plans a read-only \
             program. {text}"
        );
        // The positive leg: the agent verbs are named where the claim was made,
        // so the fix is a correction rather than a deletion.
        assert!(
            text.contains("agent verbs"),
            "`{surface}` must NAME the agent verbs now that it no longer says read-only, or the \
             model is left with no statement of what a program can do: {text}"
        );
    }
}

/// Every bound tool must be a real, registered, name-matching tool.
///
/// `BoundTool.name` is the Python-visible function name and must equal the
/// tool's own `name()`, because the preamble advertises one and the drive loop
/// executes the other.
#[tokio::test]
async fn bound_names_match_the_tools_own_names() {
    let (registry, _manager) = parent_registry().await;
    let context = parent_context(&registry);
    for bound in bound_tools(&context) {
        assert_eq!(
            bound.name,
            bound.tool.name(),
            "the bound name and the tool's own name() must match; a mismatch advertises a \
             function whose real identity is different"
        );
    }
}

// ═══════════════════════════════════════════════════════════════════════════
// 2. The narrowing: http_request is GET-only
// ═══════════════════════════════════════════════════════════════════════════

/// `http_request` accepts GET and refuses every mutating method, naming the fix.
#[test]
fn http_request_is_bound_get_only() {
    let get = json!({"method": "GET", "url": "https://example.com"});
    assert!(
        Restriction::GetOnly.check("http_request", &get).is_ok(),
        "a GET must pass the read-only narrowing"
    );
    // Lowercase is the same method; refusing it would be a confusing bug.
    let lower = json!({"method": "get", "url": "https://example.com"});
    assert!(
        Restriction::GetOnly.check("http_request", &lower).is_ok(),
        "method comparison must be case-insensitive"
    );

    for method in ["POST", "PUT", "PATCH", "DELETE"] {
        let input = json!({"method": method, "url": "https://example.com"});
        let err = Restriction::GetOnly
            .check("http_request", &input)
            .expect_err("a mutating method must be refused");
        let message = err.to_string();
        assert!(
            message.contains("GET"),
            "the refusal must name the allowed method so the program can be fixed: {message}"
        );
        assert!(
            message.contains(method),
            "the refusal must name what was actually passed: {message}"
        );
    }
}

/// A missing `method` is NOT treated as GET.
///
/// Defaulting an absent method to GET would let a program reach the tool with a
/// shape the schema rejects, and would quietly accept an argument the model
/// never wrote. Refuse it and say why.
#[test]
fn http_request_without_a_method_is_refused() {
    let input = json!({"url": "https://example.com"});
    assert!(
        Restriction::GetOnly.check("http_request", &input).is_err(),
        "an absent method must not be read as GET — the narrowing allows exactly one value"
    );
}

/// The unrestricted tools really are unrestricted (a sanity check that the
/// narrowing is per-tool, not accidental).
#[test]
fn unrestricted_tools_pass_any_arguments() {
    assert!(
        Restriction::None
            .check("read_file", &json!({"path": "/etc/hostname"}))
            .is_ok(),
        "Restriction::None must not reject anything"
    );
}

// ═══════════════════════════════════════════════════════════════════════════
// 3. Approval is refused at the suspension point, never granted
// ═══════════════════════════════════════════════════════════════════════════

/// A call the sequential path would have prompted for is REFUSED here.
///
/// `http_request` declares `requires_approval() == true` for itself, so under a
/// non-auto-approve context every call to it must fail — including a GET, which
/// passes the narrowing. This is the invariant the design calls "never
/// auto-approve a call the sequential path would have gated".
#[tokio::test]
async fn a_bound_call_needing_approval_is_refused_when_none_is_granted() {
    let bound = find("http_request", &unapproved_context()).expect("http_request is always bound");
    let input = json!({"method": "GET", "url": "https://example.com/never-called"});

    let err = execute_bound(&bound, input, &unapproved_context())
        .await
        .expect_err("a call needing approval must not execute without one");
    let message = err.to_string();
    assert!(
        message.contains("approval"),
        "the refusal must explain that approval was the blocker: {message}"
    );
    assert!(
        message.contains("run_code"),
        "the refusal must point the model at the working alternative (call the tool directly): \
         {message}"
    );
}

/// A tool that needs no approval runs normally under the same context.
///
/// The mirror of the test above: refusal must be a property of the TOOL's
/// policy, not of CodeMode refusing everything. Without this, a regression that
/// refused all calls would still pass the previous test.
#[tokio::test]
async fn a_bound_call_needing_no_approval_still_runs() {
    let dir = std::env::temp_dir().join(format!("oc-codemode-approve-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("temp dir");
    let file = dir.join("probe.txt");
    std::fs::write(&file, "hello from codemode\n").expect("write probe file");

    let bound = find("read_file", &unapproved_context()).expect("read_file is always bound");
    let input = json!({"path": file.display().to_string()});
    let context = unapproved_context().with_working_directory(dir.clone());

    let result = execute_bound(&bound, input, &context)
        .await
        .expect("read_file needs no approval, so it must execute");
    assert!(
        result.success,
        "reading an existing file must succeed: {:?}",
        result.error
    );
    assert!(
        result.output.contains("hello from codemode"),
        "the real tool's output must come back verbatim, got: {}",
        result.output
    );
}

/// The narrowing is checked BEFORE approval, so a POST is refused for being a
/// POST even when approval would also have refused it.
///
/// The order matters for the message the model reads: "only GET is allowed" is
/// actionable, "approval required" is not, when the real problem is the method.
#[tokio::test]
async fn the_narrowing_is_reported_before_the_approval_gate() {
    let bound = find("http_request", &unapproved_context()).expect("http_request is always bound");
    let input = json!({"method": "POST", "url": "https://example.com"});

    let err = execute_bound(&bound, input, &unapproved_context())
        .await
        .expect_err("a POST must be refused");
    let message = err.to_string();
    assert!(
        message.contains("GET"),
        "a POST must be refused for being a POST, not merely for lacking approval: {message}"
    );
}

// ═══════════════════════════════════════════════════════════════════════════
// 4. Argument marshalling: keyword-only, and honest about what it refuses
// ═══════════════════════════════════════════════════════════════════════════

/// Keyword arguments become the tool's JSON input, with the obvious mapping.
#[test]
fn kwargs_become_json_input() {
    let mut args = CallArgs::new();
    args.push_kwarg("path", MontyObject::string("/tmp/x"));
    args.push_kwarg("limit", MontyObject::int(5));
    args.push_kwarg("whole", MontyObject::bool(true));

    let input = kwargs_to_input(&args).expect("keyword arguments convert");
    assert_eq!(input["path"], json!("/tmp/x"));
    assert_eq!(input["limit"], json!(5));
    assert_eq!(input["whole"], json!(true));
}

/// Positional arguments are refused, because we cannot know a tool's parameter
/// order and guessing it would silently swap `path` for `pattern`.
#[test]
fn positional_arguments_are_refused_with_the_fix() {
    let mut args = CallArgs::new();
    args.push_arg(MontyObject::string("src"));

    let message = kwargs_to_input(&args).expect_err("positional arguments are refused");
    assert!(
        message.contains("keyword"),
        "the refusal must tell the program to use keyword arguments: {message}"
    );
}

/// Nested containers convert, so `tags=["a", "b"]` works.
#[test]
fn nested_containers_convert() {
    let mut args = CallArgs::new();
    args.push_kwarg(
        "tags",
        MontyObject::list([MontyObject::string("a"), MontyObject::string("b")]),
    );
    let input = kwargs_to_input(&args).expect("a list converts");
    assert_eq!(input["tags"], json!(["a", "b"]));
}

/// `None` converts to JSON null rather than failing.
#[test]
fn none_converts_to_null() {
    let mut args = CallArgs::new();
    args.push_kwarg("description", MontyObject::none());
    let input = kwargs_to_input(&args).expect("None converts");
    assert_eq!(input["description"], json!(null));
}

// ═══════════════════════════════════════════════════════════════════════════
// 5. Fail closed: no worker, no sandbox, no fallback
// ═══════════════════════════════════════════════════════════════════════════

/// With nothing anywhere, resolution fails and the message names the env var
/// and the fail-closed contract.
#[test]
fn no_worker_fails_closed_and_names_the_env_var() {
    let empty = std::env::temp_dir().join(format!("oc-codemode-empty-{}", std::process::id()));
    std::fs::create_dir_all(&empty).expect("temp dir");

    let search = WorkerSearch {
        env_override: None,
        exe_dir: Some(empty.join("no-daemon-here")),
        path_dirs: vec![empty.join("no-worker-here")],
    };
    let err = resolve_monty_worker(&search).expect_err("no worker must not resolve");
    let message = err.message();
    assert!(
        message.contains(MONTY_BIN_ENV),
        "the operator's one actionable fix must be named: {message}"
    );
    assert!(
        message.contains("disabled"),
        "the failure must read as CodeMode being disabled: {message}"
    );
    assert!(
        message.contains("never falls back"),
        "the fail-closed contract must be stated, not implied: {message}"
    );
}

/// The daemon's dependency graph must not contain the in-process interpreter.
///
/// `monty-runtime` is the crate that provides one. Linking it would make an
/// in-process fallback POSSIBLE, and a sandbox crash (stack overflow, allocator
/// abort) would then take the daemon down — the one outcome the design forbids.
#[test]
fn the_in_process_interpreter_is_not_a_dependency() {
    let manifest = std::fs::read_to_string("Cargo.toml").expect("Cargo.toml is readable");
    // Scan DEPENDENCY LINES only: the manifest deliberately mentions
    // `monty-runtime` in a comment explaining why it is absent, and a naive
    // substring check would fail on that explanation.
    for line in manifest.lines() {
        let code = line.split('#').next().unwrap_or("").trim();
        assert!(
            !code.starts_with("monty-runtime"),
            "Cargo.toml must not DEPEND on monty-runtime: it is the in-process interpreter, and \
             an in-process sandbox takes the daemon down with it. Resolve the `monty` worker at \
             runtime instead (worker.rs). Offending line: {line}"
        );
    }
}

/// The tool reports itself disabled (as a tool error, not a panic) when no
/// worker exists.
///
/// This is what the model sees on a host without `monty`: a clear, actionable
/// error, and the daemon still healthy.
#[tokio::test]
async fn execute_reports_disabled_when_no_worker_exists() {
    // Point the override at a path that cannot exist, and clear PATH's
    // usefulness by using a directory we know is empty. The resolver reads the
    // live environment, so the override is the deterministic lever.
    let tool = RunCodeTool::new(DEFAULT_CODEMODE_TIMEOUT_SECS);
    let context = unapproved_context();

    // If a worker IS installed on this host the test cannot exercise the
    // disabled path, and asserting otherwise would be a flaky lie. Say so and
    // stop rather than fail on a machine with `monty` present.
    if crate::brain::tools::codemode::worker::resolve_monty_worker_from_env().is_ok() {
        eprintln!(
            "skipping execute_reports_disabled_when_no_worker_exists: a `monty` worker is \
             installed on this host, so the disabled path is unreachable here"
        );
        return;
    }

    let result = tool
        .execute(json!({"code": "print('hi')"}), &context)
        .await
        .expect("the tool must return a result, not panic");
    assert!(
        !result.success,
        "with no worker the tool must report failure rather than appear to succeed"
    );
    let error = result.error.unwrap_or_default();
    assert!(
        error.contains(MONTY_BIN_ENV),
        "the error must name the env var that fixes it: {error}"
    );
}

// ═══════════════════════════════════════════════════════════════════════════
// 6. Caps: the timeout clamps, and the schema matches
// ═══════════════════════════════════════════════════════════════════════════

/// `0` means "unset" and resolves to the default; above the max clamps down.
#[test]
fn the_timeout_clamps_into_its_range() {
    assert_eq!(
        clamp_timeout_secs(0),
        DEFAULT_CODEMODE_TIMEOUT_SECS,
        "0 must resolve to the default, not an instant timeout"
    );
    assert_eq!(clamp_timeout_secs(30), 30, "an in-range value is untouched");
    assert_eq!(
        clamp_timeout_secs(MAX_CODEMODE_TIMEOUT_SECS + 1),
        MAX_CODEMODE_TIMEOUT_SECS,
        "above the ceiling must clamp down — the ceiling is a hard cap, not a suggestion"
    );
    assert_eq!(
        clamp_timeout_secs(u64::MAX),
        MAX_CODEMODE_TIMEOUT_SECS,
        "an absurd value must not overflow or escape the cap"
    );
}

/// The schema's declared bounds agree with the constants the code enforces.
///
/// Two sources of truth for the same limit is how a model ends up writing
/// `timeout_secs: 400` and getting a validation error from a bound it was told
/// did not exist.
#[test]
fn the_input_schema_matches_the_enforced_limits() {
    let tool = RunCodeTool::new(DEFAULT_CODEMODE_TIMEOUT_SECS);
    let schema = tool.input_schema();
    let timeout = &schema["properties"]["timeout_secs"];
    assert_eq!(
        timeout["maximum"].as_u64(),
        Some(MAX_CODEMODE_TIMEOUT_SECS),
        "the schema's maximum must be the enforced ceiling"
    );
    assert_eq!(
        schema["required"],
        json!(["code"]),
        "`code` is the only required parameter"
    );
}

/// Empty or whitespace-only programs are rejected before a worker is spawned.
#[test]
fn empty_programs_are_rejected_at_validation() {
    let tool = RunCodeTool::new(DEFAULT_CODEMODE_TIMEOUT_SECS);
    for bad in [json!({"code": ""}), json!({"code": "   \n\t "})] {
        assert!(
            tool.validate_input(&bad).is_err(),
            "an empty program must be rejected before it reaches a sandbox: {bad}"
        );
    }
    assert!(
        tool.validate_input(&json!({"code": "print(1)"})).is_ok(),
        "a real program must pass validation"
    );
}

// ═══════════════════════════════════════════════════════════════════════════
// 7. The prompt paragraph (task 9) — what the model must know
// ═══════════════════════════════════════════════════════════════════════════

/// The description must state the WHEN, the boundaries, and the cost.
///
/// No prompt-size budget test exists in this tree (the closest, in
/// `tools_md_regression_test.rs`, compares TOOLS.md against `BRAIN_PREAMBLE`
/// only), so this asserts the CONTENT the design requires instead of inventing
/// a budget: what it is for, what it cannot do, and that calls cost real work.
#[test]
fn the_description_teaches_what_the_model_must_know() {
    let tool = RunCodeTool::new(DEFAULT_CODEMODE_TIMEOUT_SECS);
    let description = tool.description();

    // (a) The WHEN: dependent chains, not parallelism.
    assert!(
        description.contains("depend"),
        "the description must say it is for calls whose arguments depend on earlier results \
         (that is what distinguishes it from the parallel path): {description}"
    );
    // (b) No filesystem, no third-party packages, no subprocess.
    for forbidden in ["filesystem", "third-party", "processes"] {
        assert!(
            description.contains(forbidden),
            "the description must state the sandbox boundary `{forbidden}`: {description}"
        );
    }
    // (c) The subset cliff, by name — the model must not write `enum`/`logging`.
    assert!(
        description.contains("enum") && description.contains("logging"),
        "the description must name the unsupported stdlib the model is most likely to reach for: \
         {description}"
    );
    // (d) Real cost: this is what stops a program re-running the same search.
    assert!(
        description.contains("REAL tool execution"),
        "the description must say each bound call is a real execution with real cost: \
         {description}"
    );
    // (f) THE WRITE HONESTY. The bound set now includes agent verbs, so the model
    // must not read `run_code` as a read-only sandbox: a program can notify,
    // spawn, steer or await, and a model that assumes otherwise will either
    // under-use the tool or be surprised by what it changed.
    assert!(
        description.contains("DO write"),
        "the description must say the agent verbs WRITE: the whole point of widening the \
         whitelist is that a program can act, not only read, and a model that reads this as a \
         read-only sandbox mis-plans. {description}"
    );
    // (e) NON-PERSISTENCE — the contract that cost 5 of 15 calls in the HQ
    // session (0117dd29): a program wrote `lines = open(...)` in one call and
    // read `lines[...]` in the next, and got `NameError`. Both surfaces must
    // state it, because the lead is what the model reads first and the sandbox
    // rules are what it re-reads when a name fails to resolve.
    assert!(
        description.contains("CLEAN interpreter"),
        "the description lead must state that each call starts a clean interpreter: {description}"
    );
    let pre = preamble(&unapproved_context());
    assert!(
        pre.contains("CLEAN interpreter"),
        "the generated sandbox rules must state non-persistence too, as an instruction: {pre}"
    );
    assert!(
        pre.contains("Rebuild state"),
        "the sandbox rules must say what to DO about non-persistence, not only that it exists: {pre}"
    );
}

/// Every bound signature is advertised, generated from the tool's own schema.
///
/// The preamble is generated rather than hand-written precisely so it cannot
/// drift; this asserts the generation happened and produced something usable —
/// and, since the preamble is now generated from a CONTEXT, that it advertises
/// exactly what that context binds and nothing it does not.
#[tokio::test]
async fn the_preamble_advertises_every_bound_function_with_its_parameters() {
    let (registry, _manager) = parent_registry().await;
    let context = parent_context(&registry);
    let text = preamble(&context);
    for bound in bound_tools(&context) {
        assert!(
            text.contains(bound.name),
            "the preamble must advertise `{}`: {text}",
            bound.name
        );
    }
    // The parameters come from each tool's own schema, so a required parameter
    // appears as `name=` and an optional one as `name=None`.
    assert!(
        text.contains("path="),
        "read_file's required `path` must appear as a keyword the model can fill: {text}"
    );
    assert!(
        text.contains("keyword arguments only"),
        "the preamble must state the keyword-only rule, or the model will write positional \
         calls that are refused: {text}"
    );

    // The mirror property: a bare context advertises only the always-bound tier,
    // never a registry verb it cannot resolve. An advertised-but-missing function
    // is the `NameError` failure mode this design exists to avoid.
    //
    // Matched against the signature line's own indentation (`"  name("`) rather
    // than the bare name, because a tool DESCRIPTION may legitimately contain
    // the word — `spawn_agent`'s mentions `status`, for instance.
    let bare = preamble(&unapproved_context());
    for verb in REGISTRY_BOUND_TOOL_NAMES {
        assert!(
            !bare.contains(&format!("  {verb}(")),
            "a context with no registry must not advertise `{verb}` as a callable signature: \
             {bare}"
        );
    }
}

/// The advertised description carries the generated preamble, so the model sees
/// the signatures in the tool description it is actually given.
#[test]
fn the_description_embeds_the_generated_preamble() {
    let tool = RunCodeTool::new(DEFAULT_CODEMODE_TIMEOUT_SECS);
    let description = tool.description();
    assert!(
        description.contains("Bound functions"),
        "the description must include the generated preamble header: {description}"
    );
    for name in BOUND_TOOL_NAMES {
        assert!(
            description.contains(name),
            "the description must advertise the bound function `{name}`: {description}"
        );
    }
}

// ═══════════════════════════════════════════════════════════════════════════
// 8. The kill switch: absent from the registry when the flag is off
// ═══════════════════════════════════════════════════════════════════════════

/// With `codemode_enabled` false (the DEFAULT) the tool is not registered.
///
/// Not "registered but disabled" — absent. An advertised-but-dead tool makes
/// the model burn a turn discovering it cannot run, and the flag is the whole
/// kill switch.
#[tokio::test]
async fn the_tool_is_absent_from_the_registry_when_the_flag_is_off() {
    let db = Database::connect_in_memory().await.expect("in-memory db");
    db.run_migrations().await.expect("migrations");

    let config = Config::default();
    assert!(
        !config.agent.codemode_enabled,
        "the default MUST be off — this is a flag-gated feature, not an opt-out"
    );

    let registry = Arc::new(ToolRegistry::new());
    let _manager = register_core_agent_tools(&registry, &db, &config, false);

    assert!(
        !registry.has_tool("run_code"),
        "`run_code` must NOT be registered when codemode_enabled is false"
    );
}

/// With `codemode_enabled` true the tool IS registered.
///
/// The other half of the kill switch: the flag has to actually turn it on, or
/// the feature ships unreachable.
#[tokio::test]
async fn the_tool_is_registered_when_the_flag_is_on() {
    let db = Database::connect_in_memory().await.expect("in-memory db");
    db.run_migrations().await.expect("migrations");

    let mut config = Config::default();
    config.agent.codemode_enabled = true;

    let registry = Arc::new(ToolRegistry::new());
    let _manager = register_core_agent_tools(&registry, &db, &config, false);

    assert!(
        registry.has_tool("run_code"),
        "`run_code` must be registered when codemode_enabled is true"
    );
}

/// The tool is a protected builtin, so `tool_manage` cannot unregister it and
/// a user-defined tool cannot shadow it.
#[test]
fn run_code_is_a_protected_builtin() {
    assert!(
        crate::brain::tools::catalog::is_protected_builtin("run_code"),
        "`run_code` must be protected: shadowing it with a user tool would let a `.toml` file \
         take over a sandbox entry point"
    );
}

/// The catalog agrees with the registry about CodeMode — four claims, one test.
///
/// A registered tool that no prompt mentions is a tool the model never calls; a
/// prompt that mentions a tool the registry does not hold is a lie that costs a
/// wasted turn. These four drifted apart exactly that way, so each is pinned
/// here rather than left to the next reader:
///
/// (a) `run_code` is in the core set, so its schema ships when it is registered.
/// (b) NEITHER prompt surface offers to find a spawn verb — the tool-access
///     directive and `tool_search`'s own description are two separate strings
///     that both said "spawning sub-agents" while `spawn_agent`/`tell`/`cancel`/
///     `status` were already core, so the round-trip they promised activated
///     nothing. Both are asserted, because fixing one and not the other is the
///     drift this test exists to catch.
/// (c) The extended inventory does NOT list `execute_code`: it is registered but
///     unadvertised, because `run_code` supersedes it for the chaining job.
/// (d) `execute_code` is NOT a protected builtin any more — protection exists to
///     stop the RSI stripping a working tool over an environmental failure
///     (#236), not to stop it recording "prefer run_code".
#[test]
fn the_catalog_agrees_with_the_registry_about_codemode() {
    use crate::brain::tools::catalog;

    assert!(
        catalog::is_core("run_code"),
        "(a) run_code must be CORE: when `codemode_enabled` registers it, its schema has to \
         ship — a `tool_search` round-trip to discover the tool whose whole value is cutting \
         round-trips would be self-defeating"
    );

    let directive = catalog::LAZY_TOOLS_PROMPT;
    assert!(
        directive.contains("run_code"),
        "(a) the core-set sentence must name run_code, or the model reads a list that omits a \
         tool it actually has: {directive}"
    );

    // (b) BOTH surfaces. The directive is what rides the system prompt; the
    // description is what the model reads at the moment it decides to search.
    // They are separate strings, so fixing one and not the other is exactly the
    // drift this half of the test exists to catch.
    let search_desc = {
        let empty = Arc::new(ToolRegistry::new());
        crate::brain::tools::tool_search::ToolSearchTool::new(&empty)
            .description()
            .to_string()
    };
    for (surface, text) in [
        ("LAZY_TOOLS_PROMPT", directive),
        ("tool_search", search_desc.as_str()),
    ] {
        assert!(
            !text.contains("spawning sub-agents"),
            "(b) `{surface}` must not offer to find a spawn verb: spawn_agent/tell/cancel/status \
             are CORE, so the round-trip it promises activates nothing: {text}"
        );
    }

    let inventory: Vec<&str> = catalog::EXTENDED_TOOL_INVENTORY
        .iter()
        .flat_map(|(_, names)| names.iter().copied())
        .collect();
    assert!(
        !inventory.contains(&"execute_code"),
        "(c) `execute_code` must not be advertised in the extended inventory: it is registered \
         but superseded by run_code for the chaining job, and advertising both leaves the model \
         a coin flip at the exact moment it is trying to stop hand-rolling a chain. Found: \
         {inventory:?}"
    );
    assert!(
        catalog::is_core("spawn_agent")
            && catalog::is_core("tell")
            && catalog::is_core("cancel")
            && catalog::is_core("status"),
        "(b) all four agent verbs must be CORE for the prose claim above to hold"
    );

    assert!(
        !catalog::is_protected_builtin("execute_code"),
        "(d) `execute_code` must not be a protected builtin: the preamble and the inventory now \
         name run_code alone, so \"prefer run_code; execute_code cannot chain\" is correct \
         guidance the RSI must be able to record"
    );
    assert!(
        catalog::is_protected_builtin("run_code"),
        "(d) the tool that replaced it must still be protected"
    );
}

/// The configured timeout flows from `[agent] codemode_timeout_secs` into the
/// tool, clamped.
#[test]
fn the_configured_timeout_reaches_the_tool() {
    let config = Config::default();
    assert_eq!(
        config.agent.codemode_timeout_secs, DEFAULT_CODEMODE_TIMEOUT_SECS,
        "the config default must agree with the tool's own default"
    );
    assert_eq!(
        clamp_timeout_secs(config.agent.codemode_timeout_secs),
        DEFAULT_CODEMODE_TIMEOUT_SECS,
        "an unmodified config must produce the default budget"
    );
}
