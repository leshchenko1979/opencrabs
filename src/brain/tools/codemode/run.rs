//! The `run_code` tool: one Python program, many dependent tool calls.
//!
//! The program runs in a `monty` subprocess sandbox. It cannot touch the
//! filesystem, the network or a subprocess of its own; every capability it has
//! is a host function from [`super::bindings`], executed by the real tool.
//!
//! The drive loop is the whole protocol, and it is small on purpose:
//!
//! ```text
//! feed(program) ──> TurnEvent
//!   FunctionCall ──> approval? ──> Tool::execute ──> resume(Return | Error)
//!   Complete(v)  ──> done, one ToolResult
//!   OsCall       ──> resume(NotHandled)          (no mounts: PermissionError)
//!   NameLookup   ──> resume_name_lookup(Undefined) (the sandbox raises NameError)
//! ```
//!
//! Three properties this file is responsible for:
//!
//! 1. **Fail closed.** No worker binary → CodeMode reports disabled. There is no
//!    in-process interpreter to fall back to (see [`super::worker`]).
//! 2. **Approvals are decided at the suspension point**, against the RUNTIME
//!    arguments, using the bound tool's own `requires_approval_for_input`. A
//!    call the sequential path would have gated is refused, never auto-approved.
//!    The decision itself lives in [`super::bindings::execute_bound`] so the
//!    narrowing gate and the approval gate cannot drift apart.
//! 3. **Capped and contained.** The sandbox is killed at the deadline and the
//!    daemon survives a runaway program, including `while True: pass`.

use super::bindings::{self, CallOutcome};
use super::worker;
use crate::brain::agent::service::tool_loop::truncate_tool_output;
use crate::brain::tools::error::{Result, ToolError};
use crate::brain::tools::r#trait::{
    Tool, ToolCapability, ToolExecutionContext, ToolHints, ToolResult,
};
use async_trait::async_trait;
use monty_pool::{Pool, PoolConfig, ReplConfig, ResumeValue, TurnEvent, on_print_sync};
use monty_types::{
    ExcType, MontyException, MontyObject, NameLookupResult, NamedValues, ResourceLimits,
};
use serde::Deserialize;
use serde_json::Value;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Default program wall-clock budget, in seconds (task 7).
pub const DEFAULT_CODEMODE_TIMEOUT_SECS: u64 = 60;

/// Hard ceiling on `[agent] codemode_timeout_secs` (task 7).
pub const MAX_CODEMODE_TIMEOUT_SECS: u64 = 300;

/// The fixed half of the tool description. The bound signatures are appended
/// from [`bindings::description_preamble`] at construction; this part states the
/// WHEN (a dependent chain) and the boundaries (what the sandbox cannot do
/// itself).
const RUN_CODE_LEAD: &str = "\
Run ONE Python program that calls our tools as ordinary functions. Each call starts \
from a CLEAN interpreter — variables, imports and open files from an earlier call do NOT exist, \
so rebuild state or pass it in as a literal. Use it when the ARGUMENTS of later calls depend on \
earlier RESULTS: loop over search hits, filter with conditionals, gather what survives. The \
sandbox itself cannot touch the filesystem, import third-party packages, spawn processes, or use \
`enum`/`logging` (Python subset only) — every capability it has is a bound host function, and the \
set includes agent verbs that DO write session state (`session_notify`, `spawn_agent`, `tell`, \
`await`) alongside read-only ones (`cancel`, `status`, `tasks_list`, `task_output`), and the \
three file writers (`write_file`, `edit_file`, `hashline_edit`) are bound too — each carries its \
own approval gate, so a writer call is refused unless the run is already approved. A program can \
act, not only read. Each bound function returns text; a call that fails raises a Python \
exception you can catch. Every bound call is a REAL tool execution with real cost, so loop over \
results rather than re-running the same search.";

/// Extra time the POOL's own per-turn backstop allows past our deadline, so our
/// deadline is the one that normally fires and we keep ownership of the worker
/// (`Checkout::terminate` can then return `Some(ExitStatus)` instead of the pool
/// having already discarded it).
const POOL_BACKSTOP_GRACE: Duration = Duration::from_secs(5);

/// Ceiling on host round-trips one program may make. A program that loops over
/// bound calls forever is bounded here even when each call returns instantly.
const MAX_BOUND_CALLS: usize = 100;

/// Explicit sandbox memory ceiling (task 7). Enforced by the worker's own
/// allocator; it caps the SANDBOX, not the daemon.
const SANDBOX_MEMORY_BYTES: usize = 256 * 1024 * 1024;

/// The one sentence that turns "that name does not exist here" into the next
/// move.
///
/// Both shapes it answers — a refused `import` and a bare excluded name such as
/// `bash` — arrive as a `PoolError::Runtime` and are rendered by
/// [`describe_pool_error`], so the sentence has ONE render site. It is a `const`
/// so the unit tests can pin the exact text rather than a paraphrase of it.
///
/// It is written to read correctly after EITHER cause. "An import is not
/// available here" would be the wrong diagnosis under `name 'bash' is not
/// defined`, which is the LARGER class (182 of 310 NameErrors) — the model did
/// not import anything, it called a function it assumed existed. Naming the
/// boundary once, then the means, covers both without guessing which happened.
pub(crate) const SANDBOX_BOUNDARIES_SENTENCE: &str = "The sandbox is a closed Python subset — no shell, \
no network, no filesystem — and every capability it has is a bound host function; call `bash`, \
`grep`, `sqlite`, `http_request` directly instead of importing.";

/// The modules the model reaches for that this sandbox refuses to import.
///
/// An allowlist of the measured shapes rather than any `ModuleNotFoundError`: a
/// program that imports a module the subset merely has not implemented yet gets
/// the traceback alone, which is the honest answer — the sentence below would
/// tell it to stop importing when importing is exactly what it should keep
/// doing. `glob` and `sqlite3` are here even though BOUND FUNCTIONS of those
/// names exist, because the `import` is what the program wrote and the `import`
/// is what failed.
const REFUSED_IMPORT_MODULES: &[&str] = &[
    "subprocess",
    "os",
    "socket",
    "shutil",
    "shlex",
    "glob",
    "urllib",
    "sqlite3",
];

/// The traceback markers of "the program asked for the shell it does not have".
///
/// `name 'bash' is not defined` is the measured dominant shape (182 of 310
/// NameErrors); the rest cover the same request written the other two ways — a
/// module name used bare, or an attribute on a module that never imported.
const EXCLUDED_SHELL_MARKERS: &[&str] = &[
    "name 'bash' is not defined",
    "name 'subprocess' is not defined",
    "name 'shlex' is not defined",
    "os.system",
    "subprocess.",
];

/// How long a checkout may wait for a free worker.
const CHECKOUT_TIMEOUT: Duration = Duration::from_secs(30);

/// Clamps a configured timeout into `1..=MAX_CODEMODE_TIMEOUT_SECS`.
///
/// `0` means "unset" and resolves to the default rather than an instant
/// timeout, which would make the tool useless instead of safe.
#[must_use]
pub fn clamp_timeout_secs(configured: u64) -> u64 {
    if configured == 0 {
        return DEFAULT_CODEMODE_TIMEOUT_SECS;
    }
    configured.min(MAX_CODEMODE_TIMEOUT_SECS)
}

#[derive(Debug, Deserialize)]
struct RunCodeInput {
    /// The Python program to run.
    code: String,
    /// Optional per-call override of the wall-clock budget, in seconds.
    #[serde(default)]
    timeout_secs: Option<u64>,
}

/// The `run_code` tool.
pub struct RunCodeTool {
    /// `[agent] codemode_timeout_secs`, already resolved by the caller.
    timeout_secs: u64,
    /// The advertised description: the fixed lead paragraph plus the bound
    /// signatures generated from each tool's own `input_schema()`.
    ///
    /// Built once at construction because [`Tool::description`] returns `&str`
    /// and because a per-turn rebuild would allocate on every prompt. The
    /// generated half is what stops the prompt from drifting away from the
    /// parameters the tools actually accept.
    description: String,
}

impl RunCodeTool {
    /// Builds the tool from the configured budget.
    ///
    /// The advertised signature block comes from
    /// [`bindings::description_preamble`], not [`bindings::preamble`]: a
    /// description is a `&str` fixed at construction and shared with every
    /// child registry, so it cannot be regenerated per execution context. See
    /// that function for how it stays honest on both a parent and a child.
    #[must_use]
    pub fn new(timeout_secs: u64) -> Self {
        Self {
            timeout_secs: clamp_timeout_secs(timeout_secs),
            description: format!(
                "{RUN_CODE_LEAD}\n\n{preamble}",
                preamble = bindings::description_preamble()
            ),
        }
    }

    /// The budget this instance will use for a call.
    fn budget(&self, override_secs: Option<u64>) -> Duration {
        Duration::from_secs(clamp_timeout_secs(
            override_secs.unwrap_or(self.timeout_secs),
        ))
    }
}

/// Why a program's run ended.
enum Ended {
    /// The program completed; this is the text the model receives.
    Complete(String),
    /// The program failed; this is the error text.
    Failed(String),
    /// The program (or a turn of it) hit the deadline.
    TimedOut,
}

/// Mutable state the drive loop accumulates for metrics (task 10).
#[derive(Default)]
struct DriveStats {
    /// Bound calls actually executed (approved and run).
    bound_calls: usize,
    /// Calls refused because approval was not granted.
    refused: usize,
    /// The Python subset refused the program itself — a construct monty does
    /// not implement (`enum`, `logging`, …) rather than a tool failing.
    subset_cliff: usize,
    /// Calls whose ARGUMENTS were wrong for the bound tool (positional args,
    /// an unsupported value type, a missing required parameter).
    bad_arguments: usize,
    /// Unbound names the program tried to call (`bash`, `write_file`, …).
    unbound: usize,
}

#[async_trait]
impl Tool for RunCodeTool {
    fn name(&self) -> &str {
        "run_code"
    }

    fn description(&self) -> &str {
        &self.description
    }

    fn input_schema(&self) -> Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "code": {
                    "type": "string",
                    "description": "The Python program to run in the sandbox. Call bound tools with keyword arguments; `print()` output and the final expression are returned."
                },
                "timeout_secs": {
                    "type": "integer",
                    "description": format!("Wall-clock budget in seconds (default {DEFAULT_CODEMODE_TIMEOUT_SECS}, max {MAX_CODEMODE_TIMEOUT_SECS})"),
                    "minimum": 1,
                    "maximum": MAX_CODEMODE_TIMEOUT_SECS
                }
            },
            "required": ["code"]
        })
    }

    fn capabilities(&self) -> Vec<ToolCapability> {
        vec![ToolCapability::ReadFiles, ToolCapability::Network]
    }

    fn hints(&self) -> ToolHints {
        // `read_only: false` — because writers ARE bound now. `write_file`,
        // `edit_file` and `hashline_edit` write files; `session_notify` pushes
        // into another session's queue, `spawn_agent` creates a child, `tell`
        // starts one again, and `await` records scheduling state. A program can
        // therefore change files and session state, so this is a mutator.
        //
        // The flag is load-bearing in the other direction from before:
        // `plan_gate.rs` exempts `read_only` tools from its session-`.md` write
        // check and lets them through an Editing window untouched. Claiming
        // `read_only: true` now would be the false claim that silently disables
        // that gate — which is exactly why the binding and this hint change
        // together, and why `run_code_is_not_read_only_and_agrees_with_its_bindings`
        // in `codemode_test.rs` fails if either side drifts.
        //
        // `destructive: false` is a HINT about the whole tool, and it stays
        // false deliberately: it is what keeps `classify::is_destructive_hints`
        // false, so `run_code` itself is not gated as a whole at the call site.
        // That is correct even though a bound writer CAN overwrite a file,
        // because the tool does not decide what runs — the per-call suspension
        // point does, and there each writer's OWN `requires_approval() == true`
        // is enforced (`execute_bound`). A writer call is refused without
        // approval; a read is not. Gating `run_code` wholesale here would refuse
        // the read-only programs this tool exists for.
        //
        // `open_world` because a bound GET reaches the network.
        ToolHints {
            read_only: false,
            destructive: false,
            idempotent: false,
            open_world: true,
        }
    }

    fn requires_approval(&self) -> bool {
        // The per-call gate inside the drive loop is where approval belongs:
        // the program builds its own arguments, so nothing can be decided
        // statically here. Each bound call applies its OWN tool's policy.
        false
    }

    fn validate_input(&self, input: &Value) -> Result<()> {
        let parsed: RunCodeInput = serde_json::from_value(input.clone())
            .map_err(|e| ToolError::InvalidInput(format!("run_code input invalid: {e}")))?;
        if parsed.code.trim().is_empty() {
            return Err(ToolError::InvalidInput(
                "run_code `code` is empty — pass the Python program to run".to_string(),
            ));
        }
        Ok(())
    }

    async fn execute(&self, input: Value, context: &ToolExecutionContext) -> Result<ToolResult> {
        let parsed: RunCodeInput = serde_json::from_value(input)?;
        let budget = self.budget(parsed.timeout_secs);

        // ── fail closed: no worker, no sandbox, no fallback ────────────────
        let worker_path = match worker::resolve_monty_worker_from_env() {
            Ok(path) => path,
            Err(not_found) => return Ok(ToolResult::error(not_found.message())),
        };

        let mut pool_config = PoolConfig::subprocess(worker_path);
        pool_config.request_timeout = Some(budget + POOL_BACKSTOP_GRACE);
        pool_config.checkout_timeout = Some(CHECKOUT_TIMEOUT);

        let pool = match Pool::new(pool_config).await {
            Ok(pool) => pool,
            Err(e) => {
                return Ok(ToolResult::error(format!(
                    "CodeMode could not start a `monty` sandbox worker: {e}. The tool is disabled \
                     until a working worker binary is available (set OPENCRABS_MONTY_BIN)."
                )));
            }
        };

        // Resource limits are enforced INSIDE the worker, so a runaway loop
        // raises a catchable TimeoutError in the sandbox rather than only being
        // killed from outside. `max_suspensions` bounds host round-trips.
        let repl = ReplConfig {
            limits: Some(ResourceLimits {
                max_feed_duration: Some(budget),
                max_turn_duration: Some(budget),
                max_memory: Some(SANDBOX_MEMORY_BYTES),
                max_suspensions: MAX_BOUND_CALLS,
                ..ResourceLimits::default()
            }),
            ..ReplConfig::default()
        };

        let mut session = match pool.checkout(&repl).await {
            Ok(session) => session,
            Err(e) => {
                return Ok(ToolResult::error(format!(
                    "CodeMode could not open a sandbox session: {e}"
                )));
            }
        };

        let started = Instant::now();
        let captured = Arc::new(Mutex::new(String::new()));
        // Owned here, not inside `drive`, so the counters survive a timeout or
        // a sandbox error — those are exactly the runs whose metrics matter.
        let mut stats = DriveStats::default();

        // Our own deadline is the one that fires first (the pool's is a
        // backstop). Dropping the turn future mid-flight is exactly the case
        // `Checkout::terminate` documents as supported, so the worker is still
        // ours to kill and reap.
        let outcome = tokio::time::timeout(
            budget,
            drive(
                &mut session,
                &parsed.code,
                context,
                &captured,
                budget,
                &mut stats,
            ),
        )
        .await;

        let ended = match outcome {
            Ok(Ok(ended)) => ended,
            Ok(Err(e)) => {
                // The subset cliff is counted HERE because this is the only
                // place the `PoolError` still exists: `describe_pool_error`
                // flattens it to a String for the model.
                if is_subset_cliff(&e) {
                    stats.subset_cliff += 1;
                }
                Ended::Failed(describe_pool_error(&e))
            }
            // The outer deadline. The worker may still be mid-turn, so it is
            // killed rather than returned to the pool.
            Err(_elapsed) => Ended::TimedOut,
        };

        let timed_out = matches!(ended, Ended::TimedOut);

        // Kill and reap on timeout; otherwise return the worker to the pool.
        // A completed program has already ended its turn, so `finish` is safe
        // and the worker is reused.
        let exit_status = if timed_out {
            session.terminate().await
        } else {
            let _ = session.finish().await;
            None
        };
        drop(pool);

        let wall = started.elapsed();
        let printed = match captured.lock() {
            Ok(guard) => guard.clone(),
            Err(_) => String::new(),
        };

        let (success, output, error) = match ended {
            Ended::Complete(value) => {
                let mut text = printed;
                if !value.is_empty() && value != "None" {
                    if !text.is_empty() && !text.ends_with('\n') {
                        text.push('\n');
                    }
                    text.push_str("=> ");
                    text.push_str(&value);
                }
                if text.is_empty() {
                    text = "(the program produced no output)".to_string();
                }
                (true, truncate_tool_output(&text), None)
            }
            Ended::Failed(message) => {
                let mut text = message;
                if !printed.is_empty() {
                    text.push_str("\n\n-- output before the error --\n");
                    text.push_str(&printed);
                }
                (false, String::new(), Some(truncate_failure_output(&text)))
            }
            Ended::TimedOut => {
                // A worker-side TimeoutError lands as `Failed`; this arm is the
                // outer deadline. `timed_out` was already set above, which is
                // where the kill decision was taken.
                let mut text = format!(
                    "run_code exceeded its {}s budget and was terminated.",
                    budget.as_secs()
                );
                if !printed.is_empty() {
                    text.push_str("\n\n-- output before termination --\n");
                    text.push_str(&printed);
                }
                (false, String::new(), Some(truncate_tool_output(&text)))
            }
        };

        // Task 10: one structured line, same shape as the rest of the repo's
        // `tracing` use. Fields are named for direct filtering
        // (`codemode.success=false`); the dashboard query is out of scope here.
        tracing::info!(
            target: "codemode",
            program_bytes = parsed.code.len(),
            program_lines = parsed.code.lines().count(),
            bound_calls = stats.bound_calls,
            calls_refused = stats.refused,
            calls_unbound = stats.unbound,
            subset_cliff_errors = stats.subset_cliff,
            bad_argument_calls = stats.bad_arguments,
            wall_ms = wall.as_millis() as u64,
            success,
            timed_out,
            worker_reaped = exit_status.is_some(),
            "codemode run_code finished"
        );

        let result = if success {
            ToolResult::success(output)
        } else {
            ToolResult::error(error.unwrap_or_else(|| "run_code failed".to_string()))
        };
        Ok(result.with_metadata(
            "codemode_bound_calls".to_string(),
            stats.bound_calls.to_string(),
        ))
    }
}

/// The drive loop. Returns the program's outcome; the metric counters
/// accumulate in `stats`, which the caller owns so a failed or timed-out run
/// still reports what it got to before it died.
async fn drive(
    session: &mut monty_pool::Checkout,
    code: &str,
    context: &ToolExecutionContext,
    captured: &Arc<Mutex<String>>,
    budget: Duration,
    stats: &mut DriveStats,
) -> std::result::Result<Ended, monty_pool::PoolError> {
    let deadline = Instant::now() + budget;

    // No mounts: every `OsCall` is answered `NotHandled`, so the sandbox raises
    // its own PermissionError for a filesystem attempt. There is nothing to
    // register and nothing to get wrong.
    let mut event = {
        let mut printer = printer_for(captured);
        session
            .feed(code, NamedValues::new(), Vec::new(), false, &mut printer)
            .await?
    };

    loop {
        if Instant::now() >= deadline {
            return Ok(Ended::TimedOut);
        }

        match event {
            TurnEvent::Complete(value) => {
                return Ok(Ended::Complete(value.py_repr()));
            }

            TurnEvent::FunctionCall {
                function_name,
                args,
                ..
            } => {
                // The ceiling is checked BEFORE the call is serviced, and it
                // counts every bound call — refused ones included — because the
                // resource being spent is the host round-trip, not the tool.
                // `max_suspensions` is the in-worker bound; this is the host's,
                // and it holds even when the sandbox catches the limit error.
                if stats.bound_calls >= MAX_BOUND_CALLS {
                    return Ok(Ended::Failed(format!(
                        "run_code made more than {MAX_BOUND_CALLS} bound tool calls; \
                         the program was stopped. Split it into smaller programs."
                    )));
                }
                let resume_value = resolve_call(&function_name, &args, context, stats).await;
                let mut printer = printer_for(captured);
                event = session.resume(resume_value, &mut printer).await?;
            }

            // No handler for OS operations, by design: the sandbox raises the
            // call's own no-handler default (PermissionError for filesystem).
            TurnEvent::OsCall { .. } => {
                let mut printer = printer_for(captured);
                event = session
                    .resume(ResumeValue::NotHandled, &mut printer)
                    .await?;
            }

            // A bare undefined NAME (not a call) — `bash` on its own line, or a
            // typo'd variable. `Undefined` makes the sandbox raise `NameError`,
            // which the program can catch.
            //
            // This MUST go through `resume_name_lookup`: a `NameLookup`
            // suspension is not a `Pending::Call`, so answering it with
            // `resume` fails with `PoolError::Protocol` and the worker is
            // discarded.
            //
            // Deliberately NOT counted as `unbound`: an unbound tool CALL
            // arrives as `FunctionCall` and is counted there. Counting here
            // would double-count a `bash(...)` call and mis-count a typo'd
            // variable, which is a different thing.
            TurnEvent::NameLookup { .. } => {
                let mut printer = printer_for(captured);
                event = session
                    .resume_name_lookup(NameLookupResult::Undefined, &mut printer)
                    .await?;
            }

            // Only reachable with streamed async calls, which this tool never
            // enables (no streamed-call handler is installed).
            TurnEvent::ResolveFutures { .. } => {
                return Ok(Ended::Failed(
                    "run_code received a futures suspension, which requires streamed async \
                     calls; this tool does not enable them."
                        .to_string(),
                ));
            }
        }
    }
}

/// Decides and executes one bound call, returning the value to resume with.
///
/// An unbound name is NOT counted against [`MAX_BOUND_CALLS`]: it costs a
/// suspension but no tool execution, and the worker's own `max_suspensions`
/// already bounds it. Every call that reaches a bound tool IS counted, whether
/// it then succeeds, is refused, or fails — the round-trip is the cost.
async fn resolve_call(
    name: &str,
    args: &monty_types::CallArgs,
    context: &ToolExecutionContext,
    stats: &mut DriveStats,
) -> ResumeValue {
    let Some(bound) = bindings::find(name, context) else {
        // Not bound for THIS context — by construction this covers every writer
        // (`bash`, `write_file`), `run_code` itself, and any agent verb this
        // session's registry does not hold (a child holds none of the
        // spawn/tell/cancel/status/notify verbs).
        stats.unbound += 1;
        return ResumeValue::NotFound;
    };

    stats.bound_calls += 1;

    // Keyword-only is a deliberate restriction: we do not know a tool's
    // parameter ORDER, and guessing it would silently swap `path` for
    // `pattern`. A positional call is refused as a `TypeError` naming the fix.
    let input = match bindings::kwargs_to_input(args) {
        Ok(input) => input,
        Err(message) => {
            stats.bad_arguments += 1;
            return ResumeValue::Error(typing_error(message));
        }
    };

    // A wrong keyword name is refused HERE, before the tool runs. Serde would
    // otherwise drop the key silently and the tool would report the missing
    // REQUIRED field instead — a true statement about the wrong thing, and one
    // that costs the program a round-trip to guess the real name.
    if let Err(message) = bindings::check_kwarg_names(&bound, &input) {
        stats.bad_arguments += 1;
        return ResumeValue::Error(typing_error(message));
    }

    // Both gates — the binding's narrowing and the tool's OWN approval policy
    // against the RUNTIME arguments — live in `execute_bound`, so there is one
    // implementation of "is this call allowed" rather than two that could drift.
    match bindings::execute_bound(&bound, input, context).await {
        Ok(result) => {
            let outcome = CallOutcome::from_result(result);
            match outcome.error {
                Some(message) => {
                    ResumeValue::Error(MontyException::new(ExcType::RuntimeError, Some(message)))
                }
                None => ResumeValue::Return(MontyObject::string(outcome.value)),
            }
        }
        // A refusal, from either gate (the binding's narrowing or the tool's
        // own approval policy). The message names which and how to fix it.
        Err(ToolError::PermissionDenied(message)) => {
            stats.refused += 1;
            ResumeValue::Error(MontyException::new(ExcType::PermissionError, Some(message)))
        }
        // The program passed the wrong arguments to a bound tool. That is a
        // `TypeError` in Python terms, and the message already names the
        // offending value, so the program can catch it and retry with the
        // right shape.
        Err(e @ ToolError::InvalidInput(_)) => {
            stats.bad_arguments += 1;
            ResumeValue::Error(typing_error(e.to_string()))
        }
        // Everything else is the tool failing on its own terms (a missing
        // file, a dead host, a 404). Raise it as a catchable `RuntimeError`
        // so one bad call in a loop does not end the program.
        Err(e) => ResumeValue::Error(MontyException::new(
            ExcType::RuntimeError,
            Some(e.to_string()),
        )),
    }
}

/// Whether a `PoolError` is the Python-subset cliff rather than a real fault.
///
/// `monty` implements a subset of Python: a construct it does not implement (an
/// `enum`, the `logging` module) raises `NotImplementedError` from the sandbox.
/// The distinction matters for the metric — a rising `subset_cliff_errors` means
/// the prompt should stop suggesting those constructs, not that the sandbox is
/// broken — and for the model, which should rewrite the program rather than
/// retry it unchanged.
fn is_subset_cliff(error: &monty_pool::PoolError) -> bool {
    matches!(
        error,
        monty_pool::PoolError::Runtime(exc) if exc.exc_type() == ExcType::NotImplementedError
    )
}

/// Whether a rendered sandbox exception is the sandbox BOUNDARY rather than a
/// bug in the program.
///
/// Two shapes, both measured in the issue: a refused `import`
/// (`ModuleNotFoundError`, 361 + 63 + 21 calls) and a bare excluded name such as
/// `bash` (`NameError`, 182 of 310). Both mean "you asked the sandbox for a
/// capability it does not have", and both need the same one-sentence answer.
///
/// The exception TYPE gates the match, so an unrelated failure whose message
/// happens to quote `os.system` gets no hint; the TEXT then has to name one of
/// the refused modules or shell markers, so an ordinary `ModuleNotFoundError`
/// for a module the subset has not implemented yet is left alone — telling that
/// program to stop importing would be wrong advice.
fn boundary_failure(exc: &MontyException, text: &str) -> bool {
    matches!(
        exc.exc_type(),
        ExcType::ModuleNotFoundError | ExcType::ImportError | ExcType::NameError
    ) && mentions_excluded_capability(text)
}

/// Appends the boundary sentence to a rendered failure, at most once.
///
/// Idempotent on purpose: [`describe_pool_error`] renders the sentence and then
/// [`truncate_failure_output`] re-attaches it if the cap cut it off, so the text
/// passes through two hands that both want it present.
fn with_boundary_hint(text: &str) -> String {
    if text.contains(SANDBOX_BOUNDARIES_SENTENCE) {
        text.to_string()
    } else {
        format!("{text}\n\n{SANDBOX_BOUNDARIES_SENTENCE}")
    }
}

/// Whether `text` names a module or shell the sandbox refuses to provide.
fn mentions_excluded_capability(text: &str) -> bool {
    REFUSED_IMPORT_MODULES
        .iter()
        .any(|module| text.contains(&format!("No module named '{module}'")))
        || EXCLUDED_SHELL_MARKERS
            .iter()
            .any(|marker| text.contains(marker))
}

/// Truncates a failed run's rendered text, re-attaching the boundary sentence
/// when the cap cut it off.
///
/// The sentence rides at the END of a [`describe_pool_error`] render while
/// [`truncate_tool_output`] keeps the FIRST `MAX_TOOL_OUTPUT_CHARS`, so a
/// traceback long enough to hit the cap would drop exactly the part that says
/// what to do instead — the silent loss this issue exists to remove. Making it
/// a property here, rather than a hope about traceback length, is what keeps the
/// fix from evaporating on the one program that needed it most.
pub(crate) fn truncate_failure_output(text: &str) -> String {
    let hinted = text.contains(SANDBOX_BOUNDARIES_SENTENCE);
    let mut rendered = truncate_tool_output(text);
    if hinted && !rendered.contains(SANDBOX_BOUNDARIES_SENTENCE) {
        rendered.push_str("\n\n");
        rendered.push_str(SANDBOX_BOUNDARIES_SENTENCE);
    }
    rendered
}

/// Renders a `PoolError` for the model.
///
/// `PoolError::Runtime` is the ORDINARY case: the program raised an uncaught
/// Python exception. That is the program's own traceback, and the model needs
/// it verbatim to fix the program — calling it a "sandbox error" would send it
/// looking for an infrastructure problem that does not exist. Every other
/// variant really is infrastructure, and says so.
pub(crate) fn describe_pool_error(error: &monty_pool::PoolError) -> String {
    match error {
        // `MontyException`'s `Display` is the CPython-format traceback, which is
        // exactly what the model needs to fix the program — do not reformat it.
        // The traceback stays verbatim; one sentence is APPENDED when the
        // failure is the sandbox boundary rather than a bug, so the model reads
        // what happened and then what to do instead.
        monty_pool::PoolError::Runtime(exc) => {
            let text = exc.to_string();
            if boundary_failure(exc, &text) {
                with_boundary_hint(&text)
            } else {
                text
            }
        }
        monty_pool::PoolError::Typing(message) => {
            format!("run_code was rejected by the sandbox's type checker:\n{message}")
        }
        monty_pool::PoolError::Timeout { timeout } => format!(
            "the `monty` sandbox worker exceeded the {timeout:?} pool deadline and was killed; \
             the program was too slow for its budget"
        ),
        other => format!(
            "the `monty` sandbox failed: {other}. This is an infrastructure failure, not a bug in \
             the program; retrying once is reasonable, and if it repeats the worker binary is \
             likely unusable."
        ),
    }
}

/// A `TypeError` carrying the argument-shape complaint.
fn typing_error(message: String) -> MontyException {
    MontyException::new(ExcType::TypeError, Some(message))
}

/// Builds a print sink that appends into the shared capture buffer.
///
/// One sink per turn: `OnPrint` borrows the closure, so it cannot outlive the
/// call it is passed to.
fn printer_for(
    captured: &Arc<Mutex<String>>,
) -> impl FnMut(monty_types::PrintStream, &str) -> monty_pool::PrintFuture + Send {
    let sink = captured.clone();
    on_print_sync(move |_stream, text| {
        if let Ok(mut buffer) = sink.lock() {
            buffer.push_str(text);
        }
    })
}
