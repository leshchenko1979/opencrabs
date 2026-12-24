//! CodeMode (#1127) — the security boundary, the fail-closed worker, the caps,
//! and the prompt paragraph.
//!
//! What these tests are FOR, in one sentence each:
//!
//! 1. **The whitelist is the boundary, in three tiers** — [`BOUND_TOOL_NAMES`] is
//!    the MAXIMUM set: the always-bound tools (constructed unit structs), the
//!    agent/task verbs, and the file writers (both resolved from the live
//!    registry, so a child never binds what its registry does not hold). The
//!    always-bound tier is asserted against a bare context, the full set against
//!    a real parent registry, so widening the boundary is always a visible,
//!    reviewed edit. The set of bound tools declaring `ExecuteShell` and the set
//!    declaring `SystemModification` are each asserted EXACTLY, and a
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
    ALWAYS_BOUND_TOOL_NAMES, BOUND_TOOL_NAMES, BoundTool, REGISTRY_BOUND_TOOL_NAMES, Restriction,
    bound_tools, check_kwarg_names, execute_bound, find, kwargs_to_input, preamble,
};
use crate::brain::tools::codemode::run::{
    DEFAULT_CODEMODE_TIMEOUT_SECS, MAX_CODEMODE_TIMEOUT_SECS, RunCodeTool,
    SANDBOX_BOUNDARIES_SENTENCE, clamp_timeout_secs, describe_pool_error, truncate_failure_output,
};
use crate::brain::tools::codemode::worker::{MONTY_BIN_ENV, WorkerSearch, resolve_monty_worker};
use crate::brain::tools::registry::ToolRegistry;
use crate::brain::tools::r#trait::{Tool, ToolExecutionContext, ToolResult};
use crate::cli::tool_setup::register_core_agent_tools;
use crate::config::Config;
use crate::db::Database;
use async_trait::async_trait;
use monty_pool::PoolError;
use monty_types::{CallArgs, ExcType, MontyException, MontyObject};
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

/// `BOUND_TOOL_NAMES` is exactly the union of its THREE tiers.
///
/// Keeps the maximum-set constant from drifting away from the lists that
/// actually drive binding. The tiers answer different questions — always-bound
/// is CONSTRUCTED (unit structs that cannot fail to build), the registry tiers
/// are RESOLVED (the real instances live in the live registry) — so the union
/// has to be checked against all three or a name could sit in a tier that
/// `bound_tools` never walks.
#[test]
fn the_maximum_set_is_the_union_of_its_three_tiers() {
    use crate::brain::tools::codemode::bindings::WRITER_BOUND_TOOL_NAMES;

    for name in ALWAYS_BOUND_TOOL_NAMES
        .iter()
        .chain(REGISTRY_BOUND_TOOL_NAMES)
        .chain(WRITER_BOUND_TOOL_NAMES)
    {
        assert!(
            BOUND_TOOL_NAMES.contains(name),
            "`{name}` is in a tier but not in BOUND_TOOL_NAMES"
        );
    }
    for name in BOUND_TOOL_NAMES {
        assert!(
            ALWAYS_BOUND_TOOL_NAMES.contains(name)
                || REGISTRY_BOUND_TOOL_NAMES.contains(name)
                || WRITER_BOUND_TOOL_NAMES.contains(name),
            "`{name}` is in BOUND_TOOL_NAMES but in none of the three tiers, so nothing would              ever bind it"
        );
    }
    // No name may sit in two tiers: the always-bound tier is constructed and the
    // other two are resolved, and a name in two would bind twice.
    let tiers: [(&str, &[&str]); 3] = [
        ("ALWAYS", ALWAYS_BOUND_TOOL_NAMES),
        ("REGISTRY", REGISTRY_BOUND_TOOL_NAMES),
        ("WRITER", WRITER_BOUND_TOOL_NAMES),
    ];
    for (i, (a_name, a)) in tiers.iter().enumerate() {
        for (b_name, b) in tiers.iter().skip(i + 1) {
            for name in a.iter() {
                assert!(
                    !b.contains(name),
                    "`{name}` is in both {a_name} and {b_name}; it would bind twice"
                );
            }
        }
    }

    // The counts, stated once so a widening is visible in the diff of this test.
    assert_eq!(ALWAYS_BOUND_TOOL_NAMES.len(), 8, "always-bound tier");
    assert_eq!(REGISTRY_BOUND_TOOL_NAMES.len(), 8, "registry tier");
    assert_eq!(WRITER_BOUND_TOOL_NAMES.len(), 3, "writer tier");
    assert_eq!(
        BOUND_TOOL_NAMES.len(),
        ALWAYS_BOUND_TOOL_NAMES.len()
            + REGISTRY_BOUND_TOOL_NAMES.len()
            + WRITER_BOUND_TOOL_NAMES.len(),
        "the maximum set must be exactly 8 + 8 + 3 = 19 names"
    );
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
    // is either a privileged surface or the tool itself (recursion).
    //
    // The three file writers are DELIBERATELY absent from this list now: they
    // are bound (WRITER_BOUND_TOOL_NAMES), each behind its own approval gate. If
    // they reappear here, the widening was reverted without reverting the
    // binding — the two must move together.
    for forbidden in [
        "bash",
        "write_opencrabs_file",
        "run_code",
        "cron_manage",
        "evolve",
        "config_manager",
        "telegram_send",
        "discord_send",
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
    //
    // `git_gh` is in this loop and MUST survive: it declares `read_only: true`
    // (the blocklist is what makes that true), so the strip keeps it. That is
    // also the reason losing run_code costs the child nothing — the child can
    // call `git_gh` directly for exactly the inspection a program would have
    // done.
    for name in ALWAYS_BOUND_TOOL_NAMES {
        assert!(
            child.has_tool(name),
            "`{name}` is read-only, so the strip must leave it — the child calls these directly \
             instead of through run_code"
        );
    }
    assert!(
        child.has_tool("git_gh"),
        "git_gh declares read_only: true, so a read-only child must KEEP it: losing run_code \
         costs the child nothing only if the inspection tool survives the strip"
    );

    // The mirror half: the writers are NOT read_only, so the strip removes them.
    // This is what keeps a write-frozen child from writing through a bound
    // writer — the strip and the binding agree, and this asserts it rather than
    // leaving it to be inferred.
    for name in crate::brain::tools::codemode::bindings::WRITER_BOUND_TOOL_NAMES {
        assert!(
            !child.has_tool(name),
            "`{name}` is a file writer and declares read_only: false, so the #649 strip must \
             remove it from a read-only child"
        );
    }
}

/// The EXACT capability sets across the bound set — no bound tool re-imports the
/// shell, and the set that reaches the SYSTEM is exactly the named verbs plus
/// the three writers.
///
/// The whitelist is a list of names; this asserts what each NAME can actually
/// do. A future edit that swaps `ReadTool` for `BashTool` under the same name
/// passes the name check and fails here.
///
/// `ExecuteShell` is no longer forbidden outright — `git_gh` declares it, because
/// it genuinely spawns a process. That is not the shell coming back: `bash` is
/// absent because it can run ANY command, while `git_gh` can run exactly two
/// binaries under a read-only blocklist. So the assertion is EXACT rather than
/// empty, and the exempt name is pinned: a second shell-capable tool is a
/// visible edit to this list, not a silent gain.
///
/// `SystemModification` is likewise exact: the agent verbs genuinely modify
/// session state, and the three writers genuinely modify files. Denying that
/// would be the dishonest declaration #1127 fixed.
#[tokio::test]
async fn no_bound_tool_reaches_the_shell_and_the_system_set_is_exact() {
    use crate::brain::tools::r#trait::ToolCapability;

    let (registry, _manager) = parent_registry().await;
    let context = parent_context(&registry);

    let mut shell: Vec<&str> = Vec::new();
    let mut system_modifiers: Vec<&str> = Vec::new();
    for bound in bound_tools(&context) {
        let caps = bound.tool.capabilities();
        if caps.contains(&ToolCapability::ExecuteShell) {
            shell.push(bound.name);
        }
        if caps.contains(&ToolCapability::SystemModification) {
            system_modifiers.push(bound.name);
        }
    }
    shell.sort_unstable();
    system_modifiers.sort_unstable();

    // `git_gh` is the ONE shell-capable bound tool, and the reason is structural:
    // it spawns exactly two binaries, under a blocklist that refuses every
    // mutating verb. Anything else appearing here is `bash` wearing a different
    // name, which is what this test exists to catch.
    assert_eq!(
        shell,
        vec!["git_gh"],
        "only `git_gh` may declare ExecuteShell among the bound tools: it spawns exactly `git` \
         and `gh` under a read-only blocklist, whereas `bash` runs any command and is absent for \
         that reason. A second entry here is a new shell surface inside run_code."
    );

    // The EXACT expected holder set. `spawn_agent` and `tell` create and restart
    // a child; `session_notify` pushes into another session's queue; `await`
    // records scheduling state on the session binding; the three writers modify
    // files.
    assert_eq!(
        system_modifiers,
        vec![
            "await",
            "edit_file",
            "hashline_edit",
            "session_notify",
            "spawn_agent",
            "tell",
            "write_file",
        ],
        "the set of bound tools declaring SystemModification changed. That is allowed, but it \
         must be a deliberate edit to this list: a new system modifier inside run_code widens \
         what a program can change and belongs in the commit that adds it."
    );
}

/// NO bound tool declares a plan or file write capability — the additive writer
/// set is EXACTLY the three writers.
///
/// `WriteFiles`/`PlanManagement` are what `plan_gate.rs` keys its session-`.md`
/// write check on, so a bound tool declaring either has a path into the plan
/// surface. The three writers ARE bound now (`WRITER_BOUND_TOOL_NAMES`), so this
/// test pins the set EXACTLY rather than asserting it is empty: the guard is no
/// longer "nothing bound writes files" but "only these three do, and each is
/// approval-gated".
///
/// The mutant this kills: a fourth writer bound silently, or a bound tool that
/// declares `PlanManagement` (which would reach plan state, not just a file).
#[tokio::test]
async fn no_bound_tool_declares_a_file_or_plan_write_capability() {
    use crate::brain::tools::codemode::bindings::WRITER_BOUND_TOOL_NAMES;
    use crate::brain::tools::r#trait::ToolCapability;

    let (registry, _manager) = parent_registry().await;
    let context = parent_context(&registry);

    let mut file_writers: Vec<&str> = Vec::new();
    let mut plan_writers: Vec<&str> = Vec::new();
    for bound in bound_tools(&context) {
        let caps = bound.tool.capabilities();
        if caps.contains(&ToolCapability::WriteFiles) {
            file_writers.push(bound.name);
        }
        if caps.contains(&ToolCapability::PlanManagement) {
            plan_writers.push(bound.name);
        }
    }
    file_writers.sort_unstable();

    assert_eq!(
        file_writers,
        {
            let mut expected = WRITER_BOUND_TOOL_NAMES.to_vec();
            expected.sort_unstable();
            expected
        },
        "the set of bound tools declaring WriteFiles must be EXACTLY the three writers. A new \
         one widens what a program can change and belongs in the commit that adds it; a missing \
         one means a writer stopped declaring its capability."
    );
    assert!(
        plan_writers.is_empty(),
        "bound tools declaring PlanManagement: {plan_writers:?}. No CodeMode program may reach \
         plan state — plan_gate.rs keys its session-`.md` write check on this capability."
    );

    // The writers are only safe BECAUSE each declares requires_approval, so
    // execute_bound refuses a bound call unless the run is already approved.
    // Pinned here: a writer that stopped requiring approval would be a silent
    // widening of the boundary, not just a hint change.
    for name in WRITER_BOUND_TOOL_NAMES {
        let bound = find(name, &context).expect("a parent session must bind every writer");
        assert!(
            bound.tool.requires_approval(),
            "`{name}` is bound, so it MUST declare requires_approval: that is the gate \
             execute_bound enforces, and without it a program could write a file unapproved"
        );
    }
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
/// prose half, and it is the half that reaches the MODEL. `brain_preamble()` said
/// "calls read-only tools directly" in both the third-call rule and the tool
/// list, which after the widening is the same false claim `read_only: true` was:
/// a model that reads it plans a program that only reads, and is then surprised
/// by a notify or a spawn. Two separate strings, so both are pinned.
#[test]
fn no_prompt_surface_still_calls_run_codes_bindings_read_only() {
    let preamble = crate::brain::prompt_builder::brain_preamble();
    let tool = RunCodeTool::new(DEFAULT_CODEMODE_TIMEOUT_SECS);
    let description = tool.description();
    for (surface, text) in [
        ("brain_preamble()", preamble),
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
/// `tools_md_regression_test.rs`, compares TOOLS.md against `brain_preamble()`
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
    // (g) THE INSPECTION TOOL, BY NAME. `git_gh` is always bound, so the
    // description must name it and its two arguments. A model that never sees
    // the name will hand-roll `bash` instead — which is the shell surface this
    // tool exists to avoid — or conclude it cannot look at a repo at all.
    assert!(
        description.contains("git_gh"),
        "the description must name `git_gh`, the always-bound inspection tool: {description}"
    );
    assert!(
        description.contains("git") && description.contains("gh"),
        "the description must name both binaries git_gh reaches: {description}"
    );
    // (h) THE WRITERS, BY NAME. They are bound (behind their own approval gate),
    // so a model that reads the description must be able to see that a program
    // can finish an edit rather than handing findings back for a second
    // round-trip. All three are named, not just "writers".
    for writer in ["write_file", "edit_file", "hashline_edit"] {
        assert!(
            description.contains(writer),
            "the description must name the bound writer `{writer}`: {description}"
        );
    }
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
    // `git_gh` shares the SAME gate: it is a CodeMode binding, and a host with
    // codemode off has no program to bind it into. Registering it anyway would
    // advertise a tool whose only reason to exist is unreachable.
    assert!(
        !registry.has_tool("git_gh"),
        "`git_gh` must NOT be registered when codemode_enabled is false — it exists to be \
         called from a run_code program, and there are none with the flag off"
    );
    assert!(
        !registry.has_tool("sqlite"),
        "`sqlite` must NOT be registered when codemode_enabled is false — same gate, same \
         reason: it is a CodeMode binding with no program to bind into"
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
    assert!(
        registry.has_tool("git_gh"),
        "`git_gh` must be registered when codemode_enabled is true: it is in \
         ALWAYS_BOUND_TOOL_NAMES, so a program is told it can call a function the registry \
         would not supply — an advertised-but-missing binding"
    );
    // `sqlite` shares the gate AND the reason. It is always-bound, so a parent
    // registry that does not hold it makes the preamble advertise a function
    // `a_read_only_child_loses_run_code` would then fail to find after the
    // read-only strip.
    assert!(
        registry.has_tool("sqlite"),
        "`sqlite` must be registered when codemode_enabled is true: it is in \
         ALWAYS_BOUND_TOOL_NAMES, so the preamble promises a function the registry does not \
         supply"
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
/// (c) `execute_code` is RETIRED (#1218): it is neither advertised in the
///     extended inventory nor a protected builtin, and both are pinned so a
///     re-introduction has to arrive with new code rather than a stray list
///     entry.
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
    // `git_gh` is core-when-configured, exactly like `run_code`: it is bound into
    // every program, so a `tool_search` round-trip to discover it would cost more
    // than the tool saves. And for the same reason it must NOT be in the extended
    // inventory — a core name there is the contradiction
    // `tool_inventory_names_are_extended_not_core` rejects.
    assert!(
        catalog::is_core("git_gh"),
        "git_gh must be CORE: it is always bound into run_code, so its schema has to ship when \
         it is registered"
    );
    assert!(
        !inventory.contains(&"git_gh"),
        "git_gh is core, so listing it in the extended inventory is a contradiction: {inventory:?}"
    );
    assert!(
        !inventory.contains(&"execute_code"),
        "(c) `execute_code` is retired (#1218) and must not be advertised in the extended \
         inventory: listing a tool the registry does not hold is the drift this test exists to \
         catch. Found: {inventory:?}"
    );

    // `sqlite` is the third member of the same block and is pinned the same way:
    // it is always bound into every program, so its schema has to ship when it is
    // registered, and it must NOT appear in the extended inventory — the
    // contradiction `tool_inventory_names_are_extended_not_core` rejects.
    assert!(
        catalog::is_core("sqlite"),
        "sqlite must be CORE: it is always bound into run_code (the sandbox has no `import \
         sqlite3`), so a `tool_search` round-trip to discover it would cost more than the tool \
         saves"
    );
    assert!(
        !inventory.contains(&"sqlite"),
        "sqlite is core, so listing it in the extended inventory is a contradiction: {inventory:?}"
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
        "(c) `execute_code` is retired (#1218), so protecting it would defend a tool that \
         cannot be called. Protection exists to stop the RSI stripping a WORKING tool over an \
         environmental failure (#236)."
    );
    assert!(
        catalog::is_protected_builtin("run_code"),
        "(c) the tool that superseded it must still be protected"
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

// ═══════════════════════════════════════════════════════════════════════════
// 9. The boundary failure text (#1276): name the exclusion, name the keyword
// ═══════════════════════════════════════════════════════════════════════════

/// The sentence the model is handed when it asks the sandbox for a capability
/// the sandbox does not have.
///
/// Three things are pinned because each one is load-bearing:
/// - **one sentence** — it rides on EVERY boundary failure and is billed every
///   time; a paragraph would be a permanent tax on the context;
/// - **the exclusions, named** — "no shell, no network, no filesystem" is what
///   tells the model its mental model was wrong, not merely that it erred;
/// - **the means, named** — a bound function for each (`bash`, `grep`, `sqlite`,
///   `http_request`), because "not available" without "use this instead" is the
///   message #1276 measured: accurate and unusable.
#[test]
fn the_boundary_sentence_names_both_the_exclusion_and_the_means() {
    let sentence = SANDBOX_BOUNDARIES_SENTENCE;
    assert_eq!(
        sentence.matches('.').count(),
        1,
        "the hint is ONE sentence: it rides on every boundary failure, so a paragraph would be \
         a permanent tax on the context: {sentence}"
    );
    assert!(
        sentence.ends_with('.'),
        "the sentence must be a complete sentence: {sentence}"
    );
    for exclusion in ["no shell", "no network", "no filesystem"] {
        assert!(
            sentence.contains(exclusion),
            "the exclusion `{exclusion}` must be named — that is what corrects the model's \
             mental model: {sentence}"
        );
    }
    for means in ["bash", "grep", "sqlite", "http_request"] {
        assert!(
            sentence.contains(means),
            "the bound function `{means}` must be named — 'not available' without 'use this \
             instead' is the unusable message #1276 measured: {sentence}"
        );
    }
}

/// A refused `import` gets the sentence, appended AFTER the verbatim traceback.
///
/// The order is the point: the traceback is what the model needs to find the
/// offending line, the sentence is what it needs to stop writing that line. A
/// hint that REPLACED the traceback would hide which of twelve lines imported
/// `subprocess`.
#[test]
fn a_refused_import_gets_the_boundary_sentence_after_its_traceback() {
    let exc = MontyException::new(
        ExcType::ModuleNotFoundError,
        Some("No module named 'subprocess'".to_string()),
    );
    let verbatim = exc.to_string();
    let text = describe_pool_error(&PoolError::Runtime(exc));

    assert!(
        text.starts_with(&verbatim),
        "the traceback must arrive VERBATIM and FIRST: {text}"
    );
    assert!(
        text.ends_with(SANDBOX_BOUNDARIES_SENTENCE),
        "the sentence is appended, not substituted: {text}"
    );
    assert!(
        text.contains("No module named 'subprocess'"),
        "the cause the sandbox reported must still be in there: {text}"
    );
}

/// The measured dominant NameError — `bash(...)` called as if it were a Python
/// function — gets the same sentence.
#[test]
fn a_bare_excluded_name_gets_the_boundary_sentence() {
    let exc = MontyException::new(
        ExcType::NameError,
        Some("name 'bash' is not defined".to_string()),
    );
    let verbatim = exc.to_string();
    let text = describe_pool_error(&PoolError::Runtime(exc));

    assert!(
        text.starts_with(&verbatim),
        "the traceback stays verbatim: {text}"
    );
    assert!(
        text.contains("name 'bash' is not defined"),
        "the sandbox's own words must survive: {text}"
    );
    assert!(
        text.ends_with(SANDBOX_BOUNDARIES_SENTENCE),
        "a bare `bash` is the sandbox boundary, not a typo, and must say so: {text}"
    );
}

/// An ordinary sandbox exception is left EXACTLY as the sandbox rendered it.
///
/// The negative control. Without it, a change that appended the sentence to
/// every `PoolError::Runtime` would pass both tests above while telling a model
/// whose program raised `ZeroDivisionError` that the sandbox has no shell — a
/// false diagnosis attached to every real bug.
#[test]
fn an_ordinary_sandbox_error_is_left_verbatim() {
    let exc = MontyException::new(
        ExcType::ZeroDivisionError,
        Some("division by zero".to_string()),
    );
    let verbatim = exc.to_string();
    let text = describe_pool_error(&PoolError::Runtime(exc));

    assert_eq!(
        text, verbatim,
        "an ordinary program bug must reach the model exactly as the sandbox \
         rendered it, undressed"
    );
}

/// A module the subset has not implemented is NOT the boundary, and gets no
/// sentence.
///
/// The allowlist is the whole reason the hint can be trusted: `monty` lacks
/// modules it may well gain, and telling a program that imported one of those
/// to "call a bound host function instead" would send it away from a correct
/// program. Only the modules the sandbox will NEVER have get the hint.
#[test]
fn an_unlisted_module_gets_no_boundary_sentence() {
    let exc = MontyException::new(
        ExcType::ModuleNotFoundError,
        Some("No module named 'fractions'".to_string()),
    );
    let verbatim = exc.to_string();
    let text = describe_pool_error(&PoolError::Runtime(exc));

    assert_eq!(
        text, verbatim,
        "an unimplemented module is a fact about the subset, not a boundary the model must \
         route around: {text}"
    );
}

/// The hint is gated on the exception TYPE as well as the text.
///
/// A `ValueError` whose message happens to quote `os.system` is the program
/// talking about the shell, not asking for it; appending the sentence there
/// would be a non-sequitur. The type gate is what keeps the text match from
/// firing on prose.
#[test]
fn a_non_boundary_exception_type_gets_no_sentence_even_when_the_text_matches() {
    let exc = MontyException::new(
        ExcType::ValueError,
        Some("string contains os.system, which is not allowed here".to_string()),
    );
    let verbatim = exc.to_string();
    let text = describe_pool_error(&PoolError::Runtime(exc));

    assert_eq!(
        text, verbatim,
        "a ValueError is a bug in the program, whatever its message quotes: {text}"
    );
}

/// The sentence survives the output cap.
///
/// `describe_pool_error` appends the sentence at the END of the traceback while
/// `truncate_tool_output` keeps the FIRST 8000 characters, so a traceback long
/// enough to hit the cap would drop exactly the part that says what to do
/// instead — the hint would evaporate on the program that needed it most.
#[test]
fn the_boundary_sentence_survives_the_output_cap() {
    let long = format!(
        "{}ModuleNotFoundError: No module named 'subprocess'\n\n{SANDBOX_BOUNDARIES_SENTENCE}",
        "x".repeat(20_000)
    );
    let rendered = truncate_failure_output(&long);

    assert!(
        rendered.ends_with(SANDBOX_BOUNDARIES_SENTENCE),
        "the cap must not cut the sentence off the end of the failure text"
    );
    assert_eq!(
        rendered.matches(SANDBOX_BOUNDARIES_SENTENCE).count(),
        1,
        "the sentence appears exactly once: the re-attach must not duplicate one the cap left \
         in place"
    );
}

/// A failure short enough to fit the cap passes through the truncator
/// unchanged — the re-attach is inert when the sentence already survived.
#[test]
fn a_short_failure_keeps_its_sentence_exactly_once() {
    let exc = MontyException::new(
        ExcType::ModuleNotFoundError,
        Some("No module named 'os'".to_string()),
    );
    let rendered = describe_pool_error(&PoolError::Runtime(exc));

    assert_eq!(
        truncate_failure_output(&rendered),
        rendered,
        "an unharmed render must come back byte-identical, not re-hinted"
    );
}

/// The truncator does not INVENT the sentence — it only re-attaches one the
/// render already carried.
///
/// The negative control for the re-attach: a long failure that was never
/// diagnosed as the boundary must stay without a hint, or the truncator would
/// become a second, ungated place that accuses the sandbox of a fault the
/// program made.
#[test]
fn an_unhinted_long_failure_gets_no_sentence_from_the_truncator() {
    let long = format!("ValueError: {}\n", "x".repeat(20_000));
    let rendered = truncate_failure_output(&long);

    assert!(
        !rendered.contains(SANDBOX_BOUNDARIES_SENTENCE),
        "only a failure that already carries the sentence may have it restored"
    );
    assert!(
        rendered.chars().count() < long.chars().count(),
        "the output is still capped: the hint must not lift the cap"
    );
}

/// An unknown keyword is refused BEFORE the tool runs, naming the key the
/// program wrote and the keys the tool accepts.
///
/// This is the #1276 mechanism: `grep(query="x")` reaches serde, serde drops the
/// unknown key silently (no `deny_unknown_fields`), and the tool then reports
/// the missing REQUIRED field instead — `missing field \`pattern\`` — which is
/// true about the wrong thing, and costs the model a round-trip to guess the
/// real name.
#[test]
fn an_unknown_keyword_is_refused_by_name_with_the_accepted_keys() {
    let bound = find("grep", &unapproved_context()).expect("grep is always bound");
    let input = json!({"pattern": "needle", "query": "haystack"});

    let message = check_kwarg_names(&bound, &input)
        .expect_err("`query` is not a grep parameter and must be refused, not dropped");
    assert!(
        message.contains("`query`"),
        "the offending key must be named: {message}"
    );
    assert!(
        message.contains("grep"),
        "the tool must be named: {message}"
    );
    assert!(
        message.contains("accepted keys:"),
        "the message must say what IS accepted: {message}"
    );
    assert!(
        message.contains("pattern"),
        "the accepted keys must be the tool's real ones: {message}"
    );
    assert!(
        !message.contains("properties"),
        "no schema dump — the fix is one line, not a JSON Schema: {message}"
    );
}

/// The accepted keys come from the tool's OWN schema, not from a list beside it.
///
/// A hardcoded list is the classic drift: it agrees with the schema on the day
/// it is written and lies afterwards, and the lie is invisible until a model
/// passes a real field and is told it does not exist. Driving the assertion off
/// `input_schema()` makes the two impossible to separate.
#[test]
fn the_accepted_keys_are_read_from_the_tools_own_schema() {
    let bound = find("grep", &unapproved_context()).expect("grep is always bound");
    let schema_keys: Vec<String> = bound
        .tool
        .input_schema()
        .get("properties")
        .and_then(serde_json::Value::as_object)
        .expect("grep declares properties")
        .keys()
        .cloned()
        .collect();

    let message = check_kwarg_names(&bound, &json!({"query": "x"}))
        .expect_err("`query` is not a grep parameter");
    for key in &schema_keys {
        assert!(
            message.contains(key.as_str()),
            "`{key}` is declared by grep's own schema, so the refusal must list it: {message}"
        );
    }
}

/// A call using only declared keys is not refused — the check must not cost a
/// working program anything.
#[test]
fn a_call_that_only_uses_declared_keywords_passes() {
    let bound = find("grep", &unapproved_context()).expect("grep is always bound");
    let input = json!({"pattern": "needle", "path": "src", "regex": true});

    assert_eq!(
        check_kwarg_names(&bound, &input),
        Ok(()),
        "every key here is in grep's schema, so the call must reach the tool untouched"
    );
}

/// `spawn_agent`'s deprecated `agent_type` alias is NOT refused.
///
/// `spawn.rs` still reads it (#1173) and maps it to its historical grant,
/// loudly and with a deprecation note, though the schema no longer advertises
/// it. Refusing it here would take a working call path and break it inside the
/// sandbox, with a message telling the caller to pass `prompt` — which it did.
#[tokio::test]
async fn the_deprecated_agent_type_alias_is_not_refused_for_spawn_agent() {
    let (registry, _manager) = parent_registry().await;
    let bound = find("spawn_agent", &parent_context(&registry))
        .expect("a parent session's registry holds spawn_agent");
    let input = json!({"prompt": "do the thing", "agent_type": "general"});

    assert_eq!(
        check_kwarg_names(&bound, &input),
        Ok(()),
        "the alias is read by the tool itself, so the keyword check must not veto it"
    );
}

/// A tool whose schema declares no `properties` object is passed through.
///
/// The check can only refuse what it can positively enumerate. A tool that
/// advertises no schema takes arbitrary keys, so refusing them would break a
/// call that works outside the sandbox — the one failure mode this check must
/// never introduce.
#[test]
fn a_schema_without_properties_is_passed_through() {
    let bound = BoundTool {
        name: "no_schema_tool",
        tool: Arc::new(SchemaLessTool),
        restriction: Restriction::None,
    };

    assert_eq!(
        check_kwarg_names(&bound, &json!({"anything": "at all"})),
        Ok(()),
        "no enumerable schema means no check — never a blanket refusal"
    );
}

/// A tool that advertises no parameter schema, for
/// [`a_schema_without_properties_is_passed_through`].
struct SchemaLessTool;

#[async_trait]
impl Tool for SchemaLessTool {
    fn name(&self) -> &str {
        "no_schema_tool"
    }

    fn description(&self) -> &str {
        "A tool whose input schema declares no properties object."
    }

    fn input_schema(&self) -> serde_json::Value {
        json!({"type": "object"})
    }

    fn capabilities(&self) -> Vec<crate::brain::tools::r#trait::ToolCapability> {
        vec![]
    }

    async fn execute(
        &self,
        _input: serde_json::Value,
        _context: &ToolExecutionContext,
    ) -> crate::brain::tools::error::Result<ToolResult> {
        Ok(ToolResult::success("ok".to_string()))
    }
}

/// Every keyword the tool itself declares is accepted — for a real tool, driven
/// off its own schema.
///
/// The guard that keeps the check safe in the other direction: it must never
/// refuse a call the tool can actually serve. Read from `input_schema()`, so a
/// field added to a tool cannot make this test quietly disagree with it.
#[test]
fn every_keyword_the_tool_declares_is_accepted() {
    let bound = find("read_file", &unapproved_context()).expect("read_file is always bound");
    let properties: Vec<String> = bound
        .tool
        .input_schema()
        .get("properties")
        .and_then(serde_json::Value::as_object)
        .expect("read_file declares properties")
        .keys()
        .cloned()
        .collect();
    assert!(!properties.is_empty(), "read_file declares parameters");

    let input = serde_json::Value::Object(
        properties
            .iter()
            .map(|key| (key.clone(), json!("x")))
            .collect(),
    );
    assert_eq!(
        check_kwarg_names(&bound, &input),
        Ok(()),
        "a call using only the tool's own declared keys must pass untouched"
    );
}

/// The `agent_type` exemption is ONE key, not a whole-tool bypass.
///
/// Without this, an implementation that special-cased `spawn_agent` outright
/// would still pass the alias test while silently stopping the check on the one
/// tool whose schema is the largest.
#[tokio::test]
async fn spawn_agent_still_refuses_a_real_unknown_key() {
    let (registry, _manager) = parent_registry().await;
    let bound = find("spawn_agent", &parent_context(&registry))
        .expect("a parent session's registry holds spawn_agent");
    let message = check_kwarg_names(&bound, &json!({"prompt": "x", "agent_typo": "general"}))
        .expect_err("`agent_typo` is unknown to both the schema and the tool");
    assert!(
        message.contains("`agent_typo`"),
        "the real typo must still be named: {message}"
    );
}

// ═══════════════════════════════════════════════════════════════════════════
// #1293 — the `edit_file` batch is reachable from the CodeMode surface
// ═══════════════════════════════════════════════════════════════════════════

/// The batch reaches the tool from a bound call, and the preamble advertises it.
///
/// Two halves, both asserted without needing a monty worker: the generated
/// signature (built from the tool's own `input_schema()`, `bindings.rs`) must
/// carry `edits=`, and the keyword-name check the drive loop runs BEFORE the
/// tool must accept `edits` — a key absent from the schema is refused as an
/// unknown keyword, which would make the feature unreachable from `run_code`
/// while the tool itself worked fine.
#[tokio::test]
async fn the_edit_file_batch_is_advertised_and_accepted_by_the_bound_surface() {
    let (registry, _manager) = parent_registry().await;
    let dir = std::env::temp_dir().join(format!("oc-codemode-1293-bind-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("temp dir");
    let file = dir.join("bound-batch.txt");
    std::fs::write(&file, "alpha\nbeta\ngamma\n").expect("seed");

    let mut context = parent_context(&registry);
    context.auto_approve = true;

    let bound = find("edit_file", &context).expect("a parent session binds edit_file");
    assert!(
        bound.tool.input_schema()["properties"]["edits"].is_object(),
        "edit_file's schema must declare `edits` — that is the ONLY source the \
         signature and the keyword check read: {}",
        bound.tool.input_schema()
    );

    // The EDIT_FILE line specifically: `hashline_edit`'s signature already
    // carries a required `edits=`, so a bare `contains("edits=")` would pass
    // even if edit_file never advertised it.
    let pre = preamble(&context);
    let edit_file_line = pre
        .lines()
        .find(|line| line.starts_with("  edit_file("))
        .unwrap_or_else(|| panic!("the preamble must carry an edit_file signature: {pre}"));
    assert!(
        edit_file_line.contains("edits="),
        "the generated edit_file signature must advertise `edits`: {edit_file_line}"
    );

    let input = json!({
        "path": file.display().to_string(),
        "edits": [
            {"old_text": "alpha", "new_text": "ALPHA"},
            {"old_text": "gamma", "new_text": "GAMMA"}
        ]
    });
    assert_eq!(
        check_kwarg_names(&bound, &input),
        Ok(()),
        "the drive loop refuses a key the schema omits, so `edits` must pass it"
    );

    let result = execute_bound(&bound, input, &context)
        .await
        .expect("an approved writer call must execute");
    assert!(result.success, "the batch must succeed: {:?}", result.error);
    assert_eq!(
        std::fs::read_to_string(&file).expect("read back"),
        "ALPHA\nbeta\nGAMMA\n",
        "both entries must have landed from ONE bound call"
    );
    std::fs::remove_dir_all(&dir).ok();
}

/// The monty PROGRAM leg: one interpreter, one call, two entries, both landed.
///
/// Skips rather than fails where no `monty` worker is installed — `ci-shared.yml`
/// installs none, so a hard failure here would be a report about the worker
/// inventory, not about the batch. The test above already covers the binding
/// path unconditionally; this one proves the whole program route when it can.
#[tokio::test]
async fn a_run_code_program_lands_a_two_entry_edit_file_batch() {
    if crate::brain::tools::codemode::worker::resolve_monty_worker_from_env().is_err() {
        eprintln!(
            "skipping a_run_code_program_lands_a_two_entry_edit_file_batch: no `monty` worker on \
             this host, so no program can run"
        );
        return;
    }

    let (registry, _manager) = parent_registry().await;
    let dir = std::env::temp_dir().join(format!("oc-codemode-1293-prog-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("temp dir");
    let file = dir.join("program-batch.txt");
    std::fs::write(&file, "alpha\nbeta\ngamma\n").expect("seed");

    let mut context = parent_context(&registry);
    context.auto_approve = true;
    context.working_directory = dir.clone();

    let program = format!(
        "edit_file(path=\"{}\", edits=[{{\"old_text\": \"alpha\", \"new_text\": \"ALPHA\"}}, \
         {{\"old_text\": \"gamma\", \"new_text\": \"GAMMA\"}}])\nprint(\"batch done\")",
        file.display()
    );
    let tool = RunCodeTool::new(DEFAULT_CODEMODE_TIMEOUT_SECS);
    let result = tool
        .execute(json!({"code": program}), &context)
        .await
        .expect("run_code must return a result, not panic");

    assert!(
        result.success,
        "the program must run: {}",
        result.error.unwrap_or_default()
    );
    assert!(
        result.output.contains("batch done"),
        "the program must run to completion, not just reach the bound call: {}",
        result.output
    );
    assert_eq!(
        std::fs::read_to_string(&file).expect("read back"),
        "ALPHA\nbeta\nGAMMA\n",
        "both entries of the batch must be on disk after ONE program call"
    );
    std::fs::remove_dir_all(&dir).ok();
}
