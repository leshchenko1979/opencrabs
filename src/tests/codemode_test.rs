//! CodeMode (#1127) — the security boundary, the fail-closed worker, the caps,
//! and the prompt paragraph.
//!
//! What these tests are FOR, in one sentence each:
//!
//! 1. **The whitelist is the security model** — [`BOUND_TOOL_NAMES`] is the
//!    whole boundary, so it must match the registry one-for-one. A tool that
//!    appears in one and not the other is either dead (advertised, uncallable)
//!    or, far worse, callable but unreviewed.
//! 2. **No writer, no `bash`, no `spawn_agent`, no recursion** — asserted as
//!    absence, because absence is what the design relies on. There is no
//!    runtime check to get wrong; a name that is not in the table cannot be
//!    called.
//! 3. **The narrowing actually narrows** — `http_request` is GET-only and
//!    `plan` is `show_plan`-only, and both refusals must name the fix.
//! 4. **Approval is refused, never granted** — a call the sequential path would
//!    have prompted for fails under a non-auto-approve context.
//! 5. **Fail closed** — no worker binary means disabled, with the env var
//!    named, and no in-process fallback in the dependency graph.
//! 6. **The tool is absent when the flag is off** — not registered at all.
//! 7. **Caps and the prompt paragraph** — the timeout clamps, and the
//!    description says the four things the model must know.

use crate::brain::tools::codemode::bindings::{
    BOUND_TOOL_NAMES, Restriction, bound_tools, execute_bound, find, kwargs_to_input, preamble,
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
fn unapproved_context() -> ToolExecutionContext {
    ToolExecutionContext::new(uuid::Uuid::new_v4())
}

// ═══════════════════════════════════════════════════════════════════════════
// 1. The whitelist IS the boundary — registry and constant must agree
// ═══════════════════════════════════════════════════════════════════════════

/// The bound registry and [`BOUND_TOOL_NAMES`] must be the same set.
///
/// This is the test that makes widening the boundary a visible, reviewed edit:
/// adding a `BoundTool` without listing its name here fails, and listing a name
/// without binding it fails too (which would advertise a function that raises
/// `NameError` — the phantom-call failure mode this whole design avoids).
#[test]
fn the_bound_registry_matches_the_whitelist_exactly() {
    let bound: Vec<&str> = bound_tools().iter().map(|b| b.name).collect();
    assert_eq!(
        bound.len(),
        BOUND_TOOL_NAMES.len(),
        "bound_tools() has {} entries but BOUND_TOOL_NAMES has {} — they must be the same set.\n\
         bound:    {bound:?}\n\
         declared: {BOUND_TOOL_NAMES:?}",
        bound.len(),
        BOUND_TOOL_NAMES.len()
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
            "`{name}` is declared in BOUND_TOOL_NAMES but not bound; a program calling it would \
             get NameError despite the prompt advertising it"
        );
    }
}

/// Every bound name resolves through [`find`], and `find` is the only lookup.
///
/// `find` returning `None` is the entire "absent by construction" mechanism, so
/// it has to be correct for both directions: known names resolve, everything
/// else does not.
#[test]
fn find_resolves_exactly_the_whitelist_and_nothing_else() {
    for name in BOUND_TOOL_NAMES {
        assert!(
            find(name).is_some(),
            "`{name}` is whitelisted and must resolve through find()"
        );
    }
    // The names that MUST NOT resolve. Each one is either a writer, a
    // privileged surface, or the tool itself (recursion).
    for forbidden in [
        "bash",
        "write_file",
        "edit_file",
        "write_opencrabs_file",
        "hashline_edit",
        "spawn_agent",
        "run_code",
        "cron_manage",
        "evolve",
        "config_manager",
        "telegram_send",
        "discord_send",
        "execute_code",
        "notebook_edit",
        "plan_gate",
        "task_output",
    ] {
        assert!(
            find(forbidden).is_none(),
            "`{forbidden}` must NOT be callable from a CodeMode program. If this is a deliberate \
             widening, edit BOUND_TOOL_NAMES and its doc comment in the same commit."
        );
    }
}

/// No bound tool may declare a capability that reaches the shell or the system.
///
/// The whitelist is a list of names; this asserts what each NAME can actually
/// do. A future edit that swaps `ReadTool` for `BashTool` under the same name
/// passes the name check and fails here.
///
/// `WriteFiles` and `PlanManagement` are NOT in the forbidden set, and that is
/// a deliberate, documented concession rather than an oversight: exactly two
/// bound tools declare them — `session_context` persists the session's own
/// scratch store, and `plan` is narrowed to `show_plan` by
/// [`Restriction::ShowPlanOnly`]. Both are additive to session state and never
/// touch workspace content. The next test pins that concession to those two
/// names so it cannot quietly grow.
#[test]
fn no_bound_tool_reaches_the_shell_or_the_system() {
    use crate::brain::tools::r#trait::ToolCapability;
    for bound in bound_tools() {
        let caps = bound.tool.capabilities();
        for forbidden in [
            ToolCapability::ExecuteShell,
            ToolCapability::SystemModification,
        ] {
            assert!(
                !caps.contains(&forbidden),
                "`{}` is bound but declares {forbidden:?}; no CodeMode program may reach the \
                 shell or system state, and `bash` is absent for exactly this reason",
                bound.name
            );
        }
    }
}

/// The two additive writers are exactly `session_context` and `plan`, and each
/// is accounted for.
///
/// This is the guard on the concession above. It fails if a THIRD bound tool
/// starts declaring `WriteFiles`/`PlanManagement`, which is the moment someone
/// must justify it in review — and it fails if `plan`'s narrowing is ever
/// dropped, which would turn a read-only binding into a plan-mutating one.
#[test]
fn only_the_two_known_tools_declare_additive_write_capabilities() {
    use crate::brain::tools::r#trait::ToolCapability;

    let mut additive: Vec<&str> = Vec::new();
    for bound in bound_tools() {
        let caps = bound.tool.capabilities();
        if caps.contains(&ToolCapability::WriteFiles)
            || caps.contains(&ToolCapability::PlanManagement)
        {
            additive.push(bound.name);
        }
    }
    additive.sort_unstable();
    assert_eq!(
        additive,
        vec!["plan", "session_context"],
        "the set of bound tools declaring WriteFiles/PlanManagement changed. Each new entry is a \
         widening of the CodeMode boundary and must be justified in BOUND_TOOL_NAMES' doc comment \
         and narrowed if possible."
    );

    // The plan binding MUST carry its narrowing; an unrestricted plan tool in a
    // program can finalize, discard and complete plans.
    let plan = find("plan").expect("plan is bound");
    assert_eq!(
        plan.restriction,
        Restriction::ShowPlanOnly,
        "`plan` must stay narrowed to show_plan; without the narrowing a program can mutate plan \
         state, which is not read-only"
    );
}

/// `run_code`'s own hints must not claim `read_only`, because two bound tools
/// write additively.
///
/// `plan_gate.rs` exempts `read_only` tools from its session-`.md` write check,
/// so a false claim here would silently disable a safety gate.
#[test]
fn run_code_does_not_claim_to_be_read_only() {
    let tool = RunCodeTool::new(DEFAULT_CODEMODE_TIMEOUT_SECS);
    let hints = tool.hints();
    assert!(
        !hints.read_only,
        "run_code must not declare read_only: `session_context` persists session state and `plan` \
         is the plan tool. `plan_gate.rs` trusts this flag to skip its write check."
    );
    assert!(
        !hints.destructive,
        "run_code is additive, not destructive — nothing reachable here removes workspace content"
    );
}

/// Every bound tool must be a real, registered, name-matching tool.
///
/// `BoundTool.name` is the Python-visible function name and must equal the
/// tool's own `name()`, because the preamble advertises one and the drive loop
/// executes the other.
#[test]
fn bound_names_match_the_tools_own_names() {
    for bound in bound_tools() {
        assert_eq!(
            bound.name,
            bound.tool.name(),
            "the bound name and the tool's own name() must match; a mismatch advertises a \
             function whose real identity is different"
        );
    }
}

// ═══════════════════════════════════════════════════════════════════════════
// 2. The narrowing: http_request is GET-only, plan is show_plan-only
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

/// `plan` is bound to `show_plan` and refuses every state-changing operation.
#[test]
fn plan_is_bound_show_plan_only() {
    let show = json!({"operation": "show_plan"});
    assert!(
        Restriction::ShowPlanOnly.check("plan", &show).is_ok(),
        "show_plan is the one read-only plan operation"
    );

    // Every other operation in the tool's own enum changes state.
    for operation in [
        "init",
        "add_tasks",
        "add_task",
        "start",
        "complete",
        "discard",
    ] {
        let input = json!({"operation": operation});
        let err = Restriction::ShowPlanOnly
            .check("plan", &input)
            .expect_err("a state-changing plan operation must be refused");
        let message = err.to_string();
        assert!(
            message.contains("show_plan"),
            "the refusal must name the allowed operation: {message}"
        );
    }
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
    let bound = find("http_request").expect("http_request is whitelisted");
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

    let bound = find("read_file").expect("read_file is whitelisted");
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
    let bound = find("http_request").expect("http_request is whitelisted");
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
// 7. The prompt paragraph (task 9) — the four things the model must know
// ═══════════════════════════════════════════════════════════════════════════

/// The description must state the WHEN, the boundaries, and the cost.
///
/// No prompt-size budget test exists in this tree (the closest, in
/// `tools_md_regression_test.rs`, compares TOOLS.md against `BRAIN_PREAMBLE`
/// only), so this asserts the CONTENT the design requires instead of inventing
/// a budget: what it is for, what it cannot do, and that calls cost real work.
#[test]
fn the_description_teaches_the_four_required_things() {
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
}

/// Every bound signature is advertised, generated from the tool's own schema.
///
/// The preamble is generated rather than hand-written precisely so it cannot
/// drift; this asserts the generation happened and produced something usable.
#[test]
fn the_preamble_advertises_every_bound_function_with_its_parameters() {
    let text = preamble();
    for bound in bound_tools() {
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
