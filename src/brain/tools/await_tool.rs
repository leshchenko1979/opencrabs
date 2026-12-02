//! Await Tool (#1139) — ONE wait verb, three substrates.
//!
//! This replaces the retired `task_wait` and `await_external` tools, which were
//! the same verb on two substrates under two names. `task_wait`'s own docstring conceded it: *"the
//! difference is the substrate rather than the verb."* A third substrate — a
//! child agent — was split across a separate bounded-read tool and nothing at all.
//!
//! The 2×3 matrix this tool serves:
//!
//! | subject | peek (no block) | block in-turn | park durably | wake mechanism |
//! |---|---|---|---|---|
//! | detached run | `task_output` | **`await`** | **`await`** | real push (exit) |
//! | child agent | `status` (no `wait_secs`) | `status` (`wait_secs`) | **`await`** | real push (`mark_completed`) |
//! | `recheck_on_timeout` | — | — | **`await`** | clock only — no news |
//!
//! The subject names the WAKE CONTRACT, not the dependency (#1179). Two of the
//! three have a real completion push; `recheck_on_timeout` has none, and says so
//! in its own name, because the sweep selects on `await_at` age and never
//! dereferences `ref`.
//!
//! `await` owns run-block and all three park cells. `status` keeps child peek
//! (call it without `wait_secs`) and child block (call it with `wait_secs`): a
//! second blocking read for the same subject is exactly the duplication this
//! merge exists to delete.
//!
//! The names here follow the **2026-11-30 surface collapse** (`tell`, `cancel`,
//! `status`), which retired `wait_agent`, `send_input`, `resume_agent`,
//! `stop_agent` and `agent_progress`. That is deliberate: the model must never be
//! pointed at a tool the registry no longer holds.
//!
//! **There is no `mode` parameter, and that is deliberate.** The tool picks
//! block-or-park from state it can observe. A caller choosing `block` while
//! believing it is restart-safe is the one way this merge could mislead, and
//! the caller cannot be trusted with that word: it does not know how long the
//! wait will actually run.
//!
//! ## Two orderings, opposite on purpose
//!
//! - **Block** registers its waiter BEFORE its first state check, so a child
//!   finishing in that window sees the waiter and skips its push
//!   (`status`'s in-turn wait).
//! - **Park** writes its record BEFORE its state read, because the record and
//!   the child state live in two stores under two locks — atomicity is not
//!   available, so order is the whole remedy. Check-then-park strands a lane:
//!   state says Running, the child completes in the window, the record is
//!   written against a finished child, and no wake ever comes. Park-then-check
//!   degrades to a duplicate wake, which is survivable.
//!
//! `await` registers NO waiter on any path: `status`'s waiter guard suppresses a
//! sub-agent's completion push (#1036) and is keyed on a `SubAgentManager` agent
//! id. `await` blocks only on `subject: run` — a detached command, which has no
//! sub-agent push to suppress — and its child path is park, whose entire
//! mechanism IS the push. Suppressing it there would be the coma the park
//! exists to avoid.

use super::error::Result;
use super::r#trait::{Tool, ToolCapability, ToolExecutionContext, ToolHints, ToolResult};
use crate::brain::agent::service::background_tasks::scan_stream_from;
use crate::brain::agent::service::work_status::WorkStatus;
use crate::db::SessionBindingRepository;
use async_trait::async_trait;
use regex::Regex;
use serde_json::Value;
use std::path::PathBuf;

/// Poll interval.
const POLL_MS: u64 = 250;

/// Hard ceiling on `wait_secs`.
///
/// The schema advertises it, and the value is clamped anyway: a schema
/// `maximum` is advisory to a model, never a guarantee, and an unclamped
/// `wait_secs: 86400` would hold the parent's turn for a day. This is the same
/// bound the retired `task_wait` carried, kept here now that `await` owns the
/// only `wait_secs` in the surface.
const MAX_WAIT_SECS: u64 = 600;

/// How many matched lines the report carries before summarising.
const SHOW_MATCHES: usize = 20;

/// The `await_kind` values written to the binding (#344, #1179).
///
/// **Derived from `subject`, never supplied by the caller.** The caller used to
/// pass a `kind`, which let it name a dependency (`peer_lane`, `owner_gate`) as
/// though the name described when it would be woken. It never did: the sweep
/// selects on `await_at` age alone and merely logs this string, so a peer that
/// replies in four minutes and a peer that never replies both wake at the
/// staleness threshold. A caller-chosen name for the *dependency* therefore
/// promised a notification that does not exist.
///
/// So the caller now names the *wake contract* instead, via `subject`, and this
/// list is the derived record of it. Kept as a closed set because the value is
/// written into the boot log and the sweep's log line, where free text would be
/// unreadable at exactly the moment someone is working out why a lane went
/// quiet.
///
/// `local_run` and `child_agent` are the two substrates with a REAL completion
/// push (process exit; `mark_completed`). `recheck_on_timeout` is the one with
/// none — woken once after staleness, carrying no news about the dependency.
///
/// `ci_run` was REMOVED (#1176). Nothing ever dereferenced it: a lane that
/// parked on a CI run was woken when `stale_secs` elapsed, not when the run
/// finished. The honest recipe is a detached `gh run watch <id> --exit-status`
/// awaited as `subject='run'`, which has a real completion push and carries the
/// output.
pub const AWAIT_KINDS: &[&str] = &["local_run", "child_agent", "recheck_on_timeout"];

/// Which of a run's captures to watch.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Stream {
    Both,
    Out,
    Err,
}

impl Stream {
    fn parse(v: Option<&str>) -> Self {
        match v {
            None | Some("both") => Self::Both,
            Some("out") | Some("stdout") => Self::Out,
            Some("err") | Some("stderr") => Self::Err,
            Some(_) => Self::Both,
        }
    }

    fn accepts(v: &str) -> bool {
        matches!(v, "both" | "out" | "stdout" | "err" | "stderr")
    }
}

/// ONE wait verb, three substrates.
pub struct AwaitTool {
    repo: SessionBindingRepository,
}

impl AwaitTool {
    pub fn new(repo: SessionBindingRepository) -> Self {
        Self { repo }
    }
}

/// A run's capture paths, resolved from whichever record still holds them.
struct RunPaths {
    out: Option<PathBuf>,
    err: Option<PathBuf>,
    label: String,
}

/// Why a blocking wait returned.
#[derive(Clone, Debug)]
enum Outcome {
    /// Lines matched, in the order they appeared.
    Matched(Vec<String>),
    /// The run recorded a terminal state.
    Finished,
    /// The bound expired with the run still live.
    TimedOut,
}

use Outcome::Finished;
use Outcome::Matched;
use Outcome::TimedOut;

#[async_trait]
impl Tool for AwaitTool {
    fn name(&self) -> &str {
        "await"
    }

    fn description(&self) -> &str {
        "Wait for something, on any of three substrates — one verb, no mode to pick. \
         subject='run' (default) waits on a detached shell run: give 'wait_secs' to block \
         inside this turn ('pattern' as a regex returns the moment a complete output line \
         matches), or omit it to PARK the turn and be woken when the run finishes. \
         subject='child' parks on a sub-agent and wakes on its completion — \
         for a non-blocking read or a short bounded wait on a child, use 'status' instead, \
         which owns child blocking. subject='recheck_on_timeout' parks on something NO \
         TOOL OF YOURS OBSERVES: a peer lane, the owner's approval, a CI run, anything \
         with no completion signal you can subscribe to. Read its name literally — \
         NOTHING OBSERVES IT, so no completion will ever reach you. You are woken ONCE, \
         after roughly an hour of staleness, purely so you can re-check it YOURSELF. \
         The wake carries NO NEWS: it does not mean the thing happened, and it does not \
         mean it failed. If the dependency has a real finish signal, wrap it in a \
         detached run (e.g. 'gh run watch <id> --exit-status') and await subject='run' \
         instead — that wakes the moment it finishes and carries the output. \
         The timeout is NOT settable per call. \
         PARKING IS DURABLE: the record lives on your session binding, so a daemon restart \
         resumes you and the periodic sweep re-checks you if the completion never arrives. \
         Call action='clear' once the completion lands (or you abandon the wait) so a stale \
         record does not wake you later. A subject that has ALREADY finished returns its \
         result immediately instead of parking."
    }

    fn input_schema(&self) -> Value {
        await_schema()
    }

    fn capabilities(&self) -> Vec<ToolCapability> {
        vec![
            ToolCapability::ReadFiles,
            ToolCapability::SystemModification,
        ]
    }

    fn hints(&self) -> ToolHints {
        // Records session-local scheduling state, so it is not read-only — but
        // it is additive rather than destructive, and re-declaring a wait is
        // exactly the intended way to switch from one subject to the next, so
        // it is idempotent. Nothing external is touched, so it is not
        // open-world. This keeps it off the approval gate, which matters: a
        // tool a lane must call every time it parks cannot cost an approval
        // round-trip.
        ToolHints {
            read_only: false,
            destructive: false,
            idempotent: true,
            open_world: false,
        }
    }

    async fn execute(&self, input: Value, context: &ToolExecutionContext) -> Result<ToolResult> {
        let action = input
            .get("action")
            .and_then(|v| v.as_str())
            .unwrap_or_default();

        match action {
            "set" => self.set(&input, context).await,
            "clear" => self.clear(context).await,
            other => Ok(ToolResult::error(format!(
                "Unknown action '{other}'. Valid: set, clear."
            ))),
        }
    }
}

/// The schema, as a free function so it is testable without a database handle.
fn await_schema() -> Value {
    serde_json::json!({
        "type": "object",
        "properties": {
            "action": {
                "type": "string",
                "enum": ["set", "clear"],
                "description": "'set' waits (or parks) on the named subject; 'clear' removes this session's await record once the completion landed or the wait was abandoned. Required."
            },
            "subject": {
                "type": "string",
                "enum": ["run", "child", "recheck_on_timeout"],
                "description": "How you will be WOKEN — read the name, not the dependency. 'run' (default) = a detached shell run you started; real completion push on process exit. 'child' = a sub-agent you spawned; real completion push when it finishes. 'recheck_on_timeout' = NOTHING OBSERVES IT: no completion will ever reach you. You are woken once, after roughly an hour of staleness, only so you can re-check it yourself. The wake carries no news — it does not mean it happened and it does not mean it failed. Use it for a peer lane, the owner's approval, a CI run, or anything with no completion signal you can subscribe to. If the thing has a real finish signal, wrap it in a detached run and await subject='run' instead."
            },
            "ref": {
                "type": "string",
                "description": "The thing you await: a run id, a child agent id, a lane name, an issue number. Strongly preferred — it is written into the boot and sweep logs so the wait is identifiable without guessing."
            },
            "wait_secs": {
                "type": "number",
                "minimum": 0,
                "maximum": MAX_WAIT_SECS,
                "description": "Block inside THIS turn for up to this many seconds, capped at MAX_WAIT_SECS. Only valid for subject='run'. 0 returns immediately with current state. OMIT IT TO PARK — the turn ends and you will be woken on completion, which is the right choice for anything that may outlive this turn."
            },
            "pattern": {
                "type": "string",
                "description": "Rust regex; returns as soon as a complete line of the watched stream matches. Only valid for subject='run' with wait_secs."
            },
            "stream": {
                "type": "string",
                "enum": ["both", "stdout", "stderr"],
                "description": "Which capture to match against. Default 'both'. Only valid for subject='run' with wait_secs."
            }
        },
        "required": ["action"]
    })
}

impl AwaitTool {
    /// `action: set` — the only path that waits, blocks or parks.
    async fn set(&self, input: &Value, context: &ToolExecutionContext) -> Result<ToolResult> {
        let subject = input
            .get("subject")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .unwrap_or("run");

        // Refuse an unknown subject BEFORE touching any store: a typo must not
        // leave a record behind.
        if !matches!(subject, "run" | "child" | "recheck_on_timeout") {
            return Ok(ToolResult::error(format!(
                "Unknown subject '{subject}'. Valid: run, child, recheck_on_timeout. \
                 There is no 'external' any more (#1179): the caller names the WAKE \
                 CONTRACT, not the dependency, because nothing dereferences the \
                 dependency. Use 'recheck_on_timeout' for anything no tool of yours \
                 observes."
            )));
        }

        let reference = input
            .get("ref")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty());

        // `wait_secs` and the run-only shaping fields are refused where they
        // would mean nothing. A `stream` on a park shapes a return value the
        // caller never receives; a `wait_secs` on a child duplicates `status`.
        let wait_secs = input.get("wait_secs").and_then(Value::as_u64);
        if subject == "child" && wait_secs.is_some() {
            return Ok(ToolResult::error(
                "subject='child' does not take 'wait_secs' — 'status' already owns child \
                 blocking, and two blocking reads for one subject is the duplication this \
                 tool exists to remove. Use status(agent_id, wait_secs) for a bounded wait, \
                 or await(subject='child') with no wait_secs to park until the child finishes."
                    .into(),
            ));
        }
        if subject != "run" && input.get("pattern").is_some() {
            return Ok(ToolResult::error(
                "'pattern' applies only to subject='run'. A park returns nothing to match."
                    .to_string(),
            ));
        }
        // `recheck_on_timeout` names a TIMEOUT, so a caller will reach for
        // `wait_secs` to control it. It is not settable per call, and silently
        // ignoring the field would let a lane believe it had shaped a wait it
        // never touched. Refuse it rather than drop it (#1179).
        if subject == "recheck_on_timeout" {
            if input.get("wait_secs").is_some() {
                return Ok(ToolResult::error(
                    "subject='recheck_on_timeout' does not take 'wait_secs' — the staleness \
                     interval is a process setting (await_stale_secs), not a per-call knob. \
                     Naming a timeout does not make it yours to set. Drop 'wait_secs'; you \
                     will be woken once after roughly an hour, and what you do then is \
                     re-check the dependency yourself."
                        .into(),
                ));
            }
            if input.get("stream").is_some() {
                return Ok(ToolResult::error(
                    "subject='recheck_on_timeout' does not take 'stream' — nothing is \
                     captured, so there is no capture to read. 'stream' applies only to \
                     subject='run' with 'wait_secs'."
                        .into(),
                ));
            }
        }

        // ── The blocking path: run + wait_secs, only ──
        if subject == "run" && wait_secs.is_some() {
            return self
                .block_on_run(input, context, wait_secs.unwrap_or(0))
                .await;
        }

        // ── The park path: everything else ──
        self.park(subject, reference, context).await
    }

    /// `action: clear` — retire this session's record.
    async fn clear(&self, context: &ToolExecutionContext) -> Result<ToolResult> {
        let session_id = context.session_id.to_string();
        match self.repo.clear_await(&session_id).await {
            Ok(0) => Ok(ToolResult::success(
                "No await record to clear — this session had none (either it never declared \
                 one, or it has no binding row at all). Nothing was waiting on the record."
                    .into(),
            )),
            Ok(_) => Ok(ToolResult::success(
                "Await record cleared. You will no longer be resumed for this wait.".into(),
            )),
            Err(e) => Ok(ToolResult::error(format!(
                "Failed to clear the await record: {e}"
            ))),
        }
    }

    /// Block inside this turn on a detached run.
    ///
    /// Registers NO waiter: a run has no sub-agent completion push to suppress
    /// (#1036 is about children), so the waiter guard has nothing to do here.
    async fn block_on_run(
        &self,
        input: &Value,
        context: &ToolExecutionContext,
        requested: u64,
    ) -> Result<ToolResult> {
        let Some(run_id) = input
            .get("ref")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            return Ok(ToolResult::error(
                "subject='run' needs 'ref' — the run id shown by tasks_list or in the \
                 handover message."
                    .into(),
            ));
        };

        // Clamp through the ONE shared bound rather than a second literal.
        let timeout_secs = if requested == 0 {
            0
        } else {
            requested.min(MAX_WAIT_SECS)
        };

        // A bad regex is reported as a bad regex. Falling back to "no pattern"
        // would make the tool silently wait for completion instead, and the
        // caller would read that as "the pattern never matched".
        let pattern = match input.get("pattern").and_then(Value::as_str) {
            None => None,
            Some(p) => match Regex::new(p) {
                Ok(re) => Some(re),
                Err(e) => {
                    return Ok(ToolResult::error(format!(
                        "Invalid regex in 'pattern': {e}"
                    )));
                }
            },
        };

        let stream_raw = input
            .get("stream")
            .and_then(Value::as_str)
            .unwrap_or("both");
        if !Stream::accepts(stream_raw) {
            return Ok(ToolResult::error(format!(
                "Unknown 'stream' {stream_raw:?}; expected one of both, stdout, stderr."
            )));
        }
        let stream = Stream::parse(Some(stream_raw));

        let Some(paths) = resolve_run(context, run_id) else {
            return Ok(ToolResult::error(format!(
                "No run {run_id} in this session, and no status record for it either. \
                 Detached runs are addressable only by the session that started them; \
                 tasks_list shows what is live. If you meant to park rather than block, \
                 omit 'wait_secs'."
            )));
        };

        let deadline = tokio::time::Instant::now() + tokio::time::Duration::from_secs(timeout_secs);
        let (mut out_off, mut err_off) = (0u64, 0u64);
        let mut last_tail = String::new();
        let mut skipped: u64 = 0;

        loop {
            // The scans run before the terminal check on purpose: a run that
            // exits with the caller's pattern on its last line owes a MATCHED
            // answer, because "the line I asked for appeared" is the stronger
            // fact. FINISHED is reported when no *new* line matched.
            let status = WorkStatus::read(run_id);
            let terminal = status.as_ref().is_some_and(|s| s.state.is_terminal());

            if matches!(stream, Stream::Both | Stream::Out)
                && let Some(p) = &paths.out
            {
                let scan = scan_stream_from(p, out_off, pattern.as_ref()).await;
                // A stream that exists and cannot be READ is not a quiet run.
                // Reporting it as "no output yet" would be a zero from a broken
                // instrument, which is the conflation this field exists to end.
                if let Some(e) = scan.io_error {
                    return Ok(ToolResult::error(format!(
                        "Cannot read run {run_id}'s stdout: {e}"
                    )));
                }
                out_off = scan.next_offset;
                skipped += scan.skipped_bytes;
                if !scan.tail.is_empty() {
                    last_tail = scan.tail;
                }
                if !scan.matches.is_empty() {
                    return Ok(report(
                        Matched(scan.matches),
                        &paths,
                        run_id,
                        status.as_ref(),
                        &last_tail,
                        skipped,
                    ));
                }
            }
            if matches!(stream, Stream::Both | Stream::Err)
                && let Some(p) = &paths.err
            {
                let scan = scan_stream_from(p, err_off, pattern.as_ref()).await;
                if let Some(e) = scan.io_error {
                    return Ok(ToolResult::error(format!(
                        "Cannot read run {run_id}'s stderr: {e}"
                    )));
                }
                err_off = scan.next_offset;
                skipped += scan.skipped_bytes;
                if !scan.tail.is_empty() {
                    last_tail = scan.tail;
                }
                if !scan.matches.is_empty() {
                    return Ok(report(
                        Matched(scan.matches),
                        &paths,
                        run_id,
                        status.as_ref(),
                        &last_tail,
                        skipped,
                    ));
                }
            }

            if terminal {
                return Ok(report(
                    Finished,
                    &paths,
                    run_id,
                    status.as_ref(),
                    &last_tail,
                    skipped,
                ));
            }
            if tokio::time::Instant::now() >= deadline {
                return Ok(report(
                    TimedOut,
                    &paths,
                    run_id,
                    status.as_ref(),
                    &last_tail,
                    skipped,
                ));
            }
            tokio::time::sleep(tokio::time::Duration::from_millis(POLL_MS)).await;
        }
    }

    /// Park the turn on a subject that has not finished.
    ///
    /// ORDER IS THE REMEDY (see the module doc): the record is written FIRST,
    /// the state read SECOND. The two live in different stores under different
    /// locks, so atomicity is unavailable and the order is all there is.
    async fn park(
        &self,
        subject: &str,
        reference: Option<&str>,
        context: &ToolExecutionContext,
    ) -> Result<ToolResult> {
        let session_id = context.session_id.to_string();

        // For a child, an id that resolves to nothing must NEVER park: a record
        // naming a subject that does not exist is a coma with a legitimate
        // looking receipt (Guard 2).
        if subject == "child" {
            let Some(agent_id) = reference else {
                return Ok(ToolResult::error(
                    "subject='child' needs 'ref' — the agent id returned by spawn_agent.".into(),
                ));
            };
            if !child_resolves(context, agent_id) {
                return Ok(ToolResult::error(format!(
                    "No child agent '{agent_id}' resolves — neither in the live roster nor in \
                     a status record. Parking on an id that resolves to nothing would mint a \
                     wake that can never fire. Check the id, or use tasks_list."
                )));
            }
        }

        // Derived, never supplied: the caller names the wake contract via
        // `subject` and this is its stored record. A caller-chosen `kind` used to
        // let a lane name a dependency as though the name predicted the wake.
        let kind = match subject {
            "child" => "child_agent",
            "run" => "local_run",
            _ => "recheck_on_timeout",
        };
        if !AWAIT_KINDS.contains(&kind) {
            return Ok(ToolResult::error(format!(
                "Unknown kind '{kind}'. Valid: {}.",
                AWAIT_KINDS.join(", ")
            )));
        }

        // ── PARK RECORD FIRST ──
        match self.repo.set_await(&session_id, kind, reference).await {
            // The UPDATE is keyed on `session_id`, so zero rows means there was
            // no binding to write to — a CLI one-shot, a cron turn, a sub-agent.
            // Reporting success there would be the precise lie #344 exists to
            // remove: the lane would believe it is parked while nothing can ever
            // wake it.
            Ok(0) => {
                return Ok(ToolResult::error(
                    "Await NOT recorded: this session has no binding row, so nothing would \
                     ever wake it. A restart or the periodic sweep resumes a lane by its \
                     session binding, and this session has none (a CLI one-shot, a cron turn \
                     and a sub-agent have no topic to be resumed into). Do not end your turn \
                     expecting to be resumed — report the dependency to whoever is waiting \
                     on you instead."
                        .into(),
                ));
            }
            Ok(_) => {}
            Err(e) => {
                return Ok(ToolResult::error(format!(
                    "Failed to record the await: {e}"
                )));
            }
        }

        // ── STATE READ SECOND ──
        // Whatever this finds, the record is already written, so the worst case
        // is a duplicate wake — never a silent lane.
        let already_done = match subject {
            "child" => reference.and_then(|id| child_state_line(context, id)),
            "run" => reference.and_then(|id| {
                WorkStatus::read(id).map(|s| {
                    format!(
                        "state {}",
                        if s.state.is_terminal() {
                            format!("{:?} (finished)", s.state).to_lowercase()
                        } else {
                            format!("{:?}", s.state).to_lowercase()
                        }
                    )
                })
            }),
            _ => None,
        };

        let what = match reference {
            Some(r) => format!("{kind} '{r}'"),
            None => kind.to_string(),
        };
        let detail = match already_done {
            Some(line) => format!(
                "\n\nNOTE: it already looks done ({line}). The record is written and the \
                 completion will wake you, but if the result is already available you can \
                 call action='clear' and continue instead of ending the turn."
            ),
            None => String::new(),
        };

        // The loop reads this at the tool-result boundary and ends the turn —
        // after persisting this very output, so the note is in the transcript
        // and the model gets no further iteration to spend on saying nothing.
        Ok(ToolResult::success(format!(
            "⏳ Parked on {what}. This is durable: it survives a daemon restart, where the \
             boot classifier resumes you, and the periodic sweep re-checks you if the \
             completion never arrives. Your turn is ending now — you will be woken on \
             completion. Call action='clear' as soon as it lands (or you abandon the wait), \
             so a stale record does not wake you later.{detail}"
        ))
        .with_metadata("end_turn".to_string(), "true".to_string()))
    }
}

/// Render the three outcomes in one shape, so a caller can branch on the header.
///
/// `tail` is the last bytes the scan saw, which is what a caller decides from
/// when nothing matched — without it a `STILL RUNNING` answer reports nothing.
fn report(
    outcome: Outcome,
    paths: &RunPaths,
    run_id: &str,
    status: Option<&WorkStatus>,
    tail: &str,
    skipped: u64,
) -> ToolResult {
    let state_word = status
        .map(|s| format!("{:?}", s.state).to_lowercase())
        .unwrap_or_else(|| "unknown".to_string());
    let finish = status.and_then(|s| s.finish.as_ref());
    let code = finish
        .and_then(|f| f.code)
        .map(|c| c.to_string())
        .unwrap_or_else(|| "none recorded".to_string());
    // WHY it ended (#786) — `137` is a ceiling kill, an OOM kill and a literal
    // `exit 137` alike, so the code alone never answered this.
    let cause = finish
        .and_then(|f| f.cause)
        .map(|c| c.describe(finish.and_then(|f| f.code).unwrap_or(-1)))
        .unwrap_or_else(|| "not recorded".to_string());

    let mut out = match &outcome {
        Matched(lines) => format!(
            "MATCHED run {run_id} ({label}) — {n} line(s) matched, showing {shown}.\n",
            label = paths.label,
            n = lines.len(),
            shown = lines.len().min(SHOW_MATCHES)
        ),
        Finished => format!(
            "FINISHED run {run_id} ({}) — state {state_word}, recorded exit code {code}, \
             end {cause}.\n",
            paths.label
        ),
        TimedOut => format!(
            "STILL RUNNING run {run_id} ({}) after the wait expired — state {state_word}. \
             It is live and addressable: wait again, or read its capture. If you would \
             rather stop spending this turn on it, call await again with the same 'ref' and \
             NO 'wait_secs' to park and be woken on completion.\n",
            paths.label
        ),
    };

    if let Matched(lines) = &outcome {
        out.push_str("Matched lines:\n");
        for line in lines.iter().take(SHOW_MATCHES) {
            out.push_str(&format!("  {line}\n"));
        }
        if lines.len() > SHOW_MATCHES {
            out.push_str(&format!("  ... {} more\n", lines.len() - SHOW_MATCHES));
        }
    } else if !tail.trim().is_empty() {
        // No match to show, so show where the run got to.
        out.push_str(&format!("Tail:\n{tail}\n"));
    }

    if skipped > 0 {
        out.push_str(&format!(
            "NOTE: {skipped} byte(s) of output were passed over unscanned between polls \
             (the run outpaced the scan cap), so a match inside them was not seen.\n"
        ));
    }

    out.push_str(&format_paths(paths));
    ToolResult::success(out)
}

fn format_paths(paths: &RunPaths) -> String {
    let mut s = String::new();
    if let Some(p) = &paths.out {
        s.push_str(&format!("stdout capture: {}\n", p.display()));
    }
    if let Some(p) = &paths.err {
        s.push_str(&format!("stderr capture: {}\n", p.display()));
    }
    s
}

/// Resolve a run's capture paths from the live registry, else its status file.
///
/// Both, in that order, because a run that finished *during* the wait has left
/// the registry but keeps its record on disk — and that is the common case for a
/// caller waiting on a short command, not a corner.
fn resolve_run(context: &ToolExecutionContext, run_id: &str) -> Option<RunPaths> {
    if let Some(mgr) = context.background_manager.as_ref()
        && let Some(h) = mgr
            .handles_for(context.session_id)
            .into_iter()
            .find(|h| h.id == run_id)
    {
        return Some(RunPaths {
            out: Some(h.output_out.clone()),
            err: Some(h.output_err.clone()),
            label: h.label.clone(),
        });
    }
    let status = WorkStatus::read(run_id)?;
    Some(RunPaths {
        out: status
            .output_out
            .filter(|p| !p.is_empty())
            .map(PathBuf::from),
        err: status
            .output_err
            .filter(|p| !p.is_empty())
            .map(PathBuf::from),
        label: status.label,
    })
}

/// Whether a child id resolves at all — roster OR status file (Guard 2).
///
/// The status-file fallback matters: `resolve_agent_id` rehydrates a disk-only
/// child, so "absent from the roster" is NOT "gone".
fn child_resolves(context: &ToolExecutionContext, agent_id: &str) -> bool {
    if let Some(mgr) = context.subagent_manager.as_ref()
        && mgr.get_state(agent_id).is_some()
    {
        return true;
    }
    WorkStatus::read(agent_id).is_some()
}

/// A one-line description of a child's current state, for the post-park note.
fn child_state_line(context: &ToolExecutionContext, agent_id: &str) -> Option<String> {
    if let Some(mgr) = context.subagent_manager.as_ref()
        && let Some(state) = mgr.get_state(agent_id)
    {
        return Some(format!("state {:?}", state).to_lowercase());
    }
    WorkStatus::read(agent_id).map(|s| format!("status-file state {:?}", s.state).to_lowercase())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_schema_has_no_mode_parameter() {
        // The whole design: the tool picks the path from state it can observe.
        // A `mode` field would let a caller pick `block` while believing it is
        // restart-safe, which is the one way this merge could mislead.
        let schema = await_schema();
        assert!(
            schema["properties"].get("mode").is_none(),
            "the schema must carry no `mode` — path selection is the tool's job"
        );
        assert_eq!(schema["required"], serde_json::json!(["action"]));
    }

    #[test]
    fn the_subject_enum_names_the_wake_contract_not_the_dependency() {
        // #1179: the caller names HOW IT WILL BE WOKEN. There is no `kind`
        // field any more, because a caller-chosen word for the *dependency*
        // (`peer_lane`, `owner_gate`) promised a notification the sweep does
        // not deliver — it selects on `await_at` age and never dereferences
        // `ref`. A dependency name is unfixable; a contract name is the fix.
        let schema = await_schema();
        assert!(
            schema["properties"].get("kind").is_none(),
            "`kind` must be gone — the subject names the contract"
        );
        assert_eq!(
            schema["properties"]["subject"]["enum"],
            serde_json::json!(["run", "child", "recheck_on_timeout"]),
            "the three subjects are the two real completion pushes plus the clock"
        );

        // The name alone cannot carry the contract — a caller reads the
        // description, and a model that parks believing "recheck" means
        // "someone will tell me" is the exact lie #1179 removes. Pin the three
        // facts the description must state, because prose drifts silently and
        // this is the only place a future edit gets caught.
        let described = schema["properties"]["subject"]["description"]
            .as_str()
            .expect("subject must carry a description");
        assert!(
            described.contains("NOTHING OBSERVES IT"),
            "the description must say outright that nothing watches the dependency"
        );
        assert!(
            described.contains("no news"),
            "the description must say the wake carries no news, or a lane reads \
             the wake as a completion"
        );
        assert!(
            described.contains("re-check"),
            "the description must name re-checking as the caller's own job"
        );

        // The stored vocabulary is derived from `subject`, so the two substrates
        // with a real push are still recorded under their #1139 names.
        for (subject, kind) in [
            ("run", "local_run"),
            ("child", "child_agent"),
            ("recheck_on_timeout", "recheck_on_timeout"),
        ] {
            assert!(
                AWAIT_KINDS.contains(&kind),
                "subject {subject:?} writes await_kind {kind:?}, which must be in AWAIT_KINDS"
            );
        }
        assert!(
            !AWAIT_KINDS.contains(&"peer_lane") && !AWAIT_KINDS.contains(&"owner_gate"),
            "the dependency names are gone: they described a notifier that does not exist"
        );
    }

    #[test]
    fn the_stream_vocabulary_is_the_shared_one() {
        let schema = await_schema();
        assert_eq!(
            schema["properties"]["stream"]["enum"],
            serde_json::json!(["both", "stdout", "stderr"])
        );
        for alias in ["both", "stdout", "stderr", "out", "err"] {
            assert!(Stream::accepts(alias), "alias {alias:?} must still parse");
        }
        assert!(!Stream::accepts("stdin"));
    }

    #[test]
    fn the_declared_bound_matches_the_shared_constant() {
        let schema = await_schema();
        assert_eq!(
            schema["properties"]["wait_secs"]["maximum"],
            serde_json::json!(MAX_WAIT_SECS),
            "the advertised ceiling must be the shared bound, not a second literal"
        );
    }
}
