//! Pins for the #1319 compaction of `spawn_agent`.
//!
//! The description is re-injected into the system prompt on EVERY turn of EVERY
//! session, so its size is a continuous cost and the facts it states must be the
//! ones the reader cannot get anywhere else. #1319 made three changes that these
//! tests hold in place:
//!
//! 1. the `plan_session` parameter is GONE — a child's plan target is derived
//!    from the caller (`plan_session_override.unwrap_or(session_id)`), never
//!    typed by the model as another session's uuid;
//! 2. issue numbers are stripped from every model-facing string (they mean
//!    nothing to a model and rot in a schema);
//! 3. lifecycle mechanics moved to the spawn RESULT, which is history and can be
//!    compacted, while the cap is stated as a budget in the description.
//!
//! Each test names the mutant it kills.

use crate::brain::tools::Tool;
use crate::brain::tools::subagent::SpawnAgentTool;

fn tool() -> SpawnAgentTool {
    SpawnAgentTool::new(
        std::sync::Arc::new(crate::brain::tools::subagent::SubAgentManager::new()),
        std::sync::Arc::new(crate::brain::tools::ToolRegistry::new()),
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

/// The same, with ALL whitespace removed — for pins on an expression that
/// rustfmt legitimately wraps over several lines.
fn spawn_src_flat() -> String {
    spawn_src()
        .replace("\\\n", " ")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join("")
}

/// Kills the mutant that puts a session-routing field back in the schema.
///
/// `plan_session` asked the model to type another session's uuid. The plan a
/// child resolves is already known to the caller's context, so the field was
/// pure surface — and a surface that lets a model point a child at someone
/// else's plan is worse than noise. `delegate_plan` must survive beside it: the
/// delegation GRANT is legitimate, its target is what was derivable.
#[test]
fn spawn_agent_schema_exposes_no_plan_session() {
    let schema = tool().input_schema();
    let props = schema
        .get("properties")
        .and_then(|v| v.as_object())
        .expect("schema must have properties");

    assert!(
        !props.contains_key("plan_session"),
        "spawn_agent must NOT expose a `plan_session` property: the plan target \
         is derived from the caller's context (#1319). Model-typed session routing \
         is the same defect class as the per-call provider/model fields (#1274)"
    );
    assert!(
        props.contains_key("delegate_plan"),
        "the whole-plan delegation GRANT must stay in the schema — only its target \
         became derivable (#1319)"
    );

    // And the required list is unchanged: nothing about the removal may make a
    // previously valid call invalid.
    assert_eq!(
        schema.get("required").and_then(|v| v.as_array()).map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect::<Vec<_>>()
        }),
        Some(vec!["prompt".to_string()]),
        "`prompt` is still the only required input (#1319)"
    );
}

/// Kills the mutant that lets an issue number back into model-facing prose.
///
/// A schema is read by a model, not by us: `#1195` is four tokens of cost and
/// zero information where it lands. The numbers belong in the code comments,
/// which explain *why* to a human reader.
#[test]
fn spawn_agent_description_carries_no_issue_numbers() {
    fn first_issue_number(s: &str) -> Option<String> {
        // `windows(2)` rather than an index loop: the index loop trips
        // `clippy::needless_range_loop`, and the crate lints clippy with
        // `-D warnings`.
        let start = s
            .as_bytes()
            .windows(2)
            .position(|w| w[0] == b'#' && w[1].is_ascii_digit())?;
        Some(
            s[start..]
                .chars()
                .take_while(|c| *c == '#' || c.is_ascii_digit())
                .collect(),
        )
    }

    let tool = tool();
    let description = tool.description();
    assert!(
        first_issue_number(description).is_none(),
        "spawn_agent's description must carry no issue number, found {:?} (#1319)",
        first_issue_number(description)
    );

    let schema = tool.input_schema();
    let props = schema
        .get("properties")
        .and_then(|v| v.as_object())
        .expect("schema must have properties");
    for (name, spec) in props {
        let text = spec
            .get("description")
            .and_then(|v| v.as_str())
            .unwrap_or_default();
        assert!(
            first_issue_number(text).is_none(),
            "the schema description of `{name}` must carry no issue number, found {:?} (#1319)",
            first_issue_number(text)
        );
    }
    // The schema's own top-level description (if a future edit adds one) is not
    // exempt either.
    if let Some(top) = schema.get("description").and_then(|v| v.as_str()) {
        assert!(
            first_issue_number(top).is_none(),
            "the schema's own description must carry no issue number (#1319)"
        );
    }
}

/// Kills the mutant that states the cap as a fact ("there is a limit") instead
/// of a budget the reader can plan against — and the mutant that lets the
/// compacted description re-inflate back into the wall it replaced.
///
/// The two halves belong in one test because they pull against each other: the
/// cap rule has to stay legible while the text gets shorter, which is why it is
/// ONE clause (`[agent] max_live_subagents` + the slot rule) and not a paragraph.
#[test]
fn spawn_agent_description_states_the_cap_as_a_budget() {
    let tool = tool();
    let description = tool.description();

    assert!(
        description.contains("max_live_subagents"),
        "the description must name the config key that bounds the fan-out, or the \
         reader cannot tell what to lower: {description}"
    );
    assert!(
        description.contains("RUNNING") && description.contains("PARKED"),
        "the budget is only usable if the slot rule is stated: a RUNNING child (or \
         one parked waiting for its reply) holds a slot, a finished one does not. \
         Without it a reader cannot tell which children are consuming the budget: \
         {description}"
    );
    assert!(
        description.contains("this session's") || description.contains("THIS SESSION"),
        "the cap is PER PARENT session (the admission counter is scoped to the \
         parent), so the reader must be told whose children it counts: {description}"
    );

    // The compaction itself. 1,829 chars was the accreted wall (#1319); the
    // budget is 1,000 with headroom for a few words, and this is the tripwire
    // that catches a revert or a paragraph sneaking back in.
    assert!(
        description.chars().count() < 1_100,
        "spawn_agent's description is re-injected on every turn of every session; \
         #1319 compacted it from 1,829 chars. It is now {} chars: {}",
        description.chars().count(),
        description
    );
}

/// Kills the mutant that keeps the quiet-child prohibition only in the
/// description — the parent most likely to spawn a duplicate is exactly the one
/// whose context has already compacted the description away but kept the spawn
/// receipt as history.
///
/// Asserted as source shape because the receipt is a `format!` inside the tool
/// body: spawning a child for real to read its own ack would need a provider, a
/// session DB and a worktree.
#[test]
fn spawn_agent_result_carries_the_quiet_child_prohibition() {
    let src = spawn_src_squeezed();

    assert!(
        src.contains("is reported to you in your own context, unprompted"),
        "the receipt must say the quiet child is reported UNPROMPTED — a fact the \
         description gave up so it could be stated once, in history (#1319)"
    );
    assert!(
        src.contains("Do not poll it, and do not spawn a replacement"),
        "the receipt must carry the prohibition itself, not just the notice (#1319)"
    );
    assert!(
        src.contains("while its run task is still executing"),
        "the prohibition is CONDITIONAL: spawning a replacement while the run task \
         still executes is what creates a duplicate (#1319)"
    );
    assert!(
        src.contains("max_live_subagents` bounds THIS session's live children"),
        "the slot rule the description states as a budget must also land in the \
         receipt, where the parent reads it before deciding to spawn again (#1319)"
    );
    // The retired internal enum name never belongs in prose the parent reads.
    assert!(
        !src.contains("AwaitingInput"),
        "the receipt and description must use the words the parent sees (\"parked \
         mid-round\"), never the internal state name (#1319)"
    );
}

/// Kills the mutant that re-introduces a caller-typed plan target, and the one
/// that derives it from anything other than the caller's context.
///
/// The derivation is a single expression, so it is pinned as source: one line
/// to point at, and no chance of a second derivation site drifting from it.
#[test]
fn delegate_plan_resolves_the_plan_owner_from_the_context() {
    let src = spawn_src_squeezed();

    assert!(
        src.contains(
            "let plan_owner = context.plan_session_override.unwrap_or(context.session_id);"
        ),
        "the plan target must be DERIVED — the caller's own plan, or the owner's \
         when this session is itself a delegate — exactly as the plan tool \
         resolves it (#1319)"
    );
    assert!(
        !src.contains("get(\"plan_session\")"),
        "no site may read a `plan_session` input key: the field is removed from the \
         schema and from every internal spawn input (#1319)"
    );

    // Both delegation consumption sites (the stamp and the compaction brief) take
    // the derived owner and are gated by `delegate_plan` ALONE — the pair-gate
    // that demanded a caller-typed session id is gone.
    let gate = "if delegate_plan { let plan_sid = plan_owner;";
    assert_eq!(
        src.matches(gate).count(),
        2,
        "both delegation sites must gate on `delegate_plan` alone and consume \
         `plan_owner` (#1319)"
    );
    // The release-on-exit value is gated the same way. `then_some` is not
    // cosmetic: `Some(x).filter(|_| p)` is a clippy error in this crate, and the
    // boolean form is also what makes "only a delegation has something to
    // release" readable at the release site.
    assert!(
        src.contains("let plan_session = delegate_plan.then_some(plan_owner);"),
        "the delegation released on exit must be the derived owner, gated by the \
         same grant (#1319)"
    );
    // And the child inherits the caller's override, or the derived owner when a
    // delegation was granted — never a value read out of tool JSON.
    assert!(
        src.contains(".with_plan_session_override(child_plan_override)"),
        "the child's plan override must come from the context, not from input (#1319)"
    );
    let flat = spawn_src_flat();
    assert!(
        flat.contains(
            "letchild_plan_override=context.plan_session_override.or_else(||delegate_plan.then_some(plan_owner));"
        ),
        "the child's override must be the caller's own override UNCHANGED, and only \
         fall back to the derived owner behind a delegation grant — a plain child \
         keeps the fresh plan surface it always had (#1319)"
    );
}
