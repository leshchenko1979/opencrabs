//! Background task manager (#722).
//!
//! Runs a genuinely long command detached (so it doesn't churn the bash 600s
//! cap) and, on completion, enqueues a synthetic `QueuedUserMessage` into the
//! originating session via the surface enqueue callback. The tool loop drains
//! that at the next iteration boundary — injected mid-turn if the agent is still
//! working, or starting a fresh turn if it went idle.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use regex::Regex;
use uuid::Uuid;

use super::types::{BgTaskMeta, PushOrigin, QueuedUserMessage};

/// Marks a roster row that mirrors an EXTERNAL task (#1776 seam 2).
///
/// A mirrored row has no process behind it: it carries an empty pid and empty
/// stream paths, so it must never reach the code that signals a run or reads
/// its capture files. Prefixing its synthetic id — which is a fresh uuid and
/// therefore can never collide with a real run's `Uuid::new_v4().to_string()`
/// — is what lets the registry tell the two kinds apart in one map instead of
/// keeping a second, parallel store for shadows.
const MIRROR_ID_PREFIX: &str = "mirror:";

/// Result of a finished background command.
#[derive(Debug, Clone)]
pub struct CmdResult {
    pub success: bool,
    pub code: i32,
    /// Why the run ended (#786). Carried rather than re-derived at render time:
    /// an OOM kill, a stop from outside and a literal `exit 137` all record
    /// `137`.
    pub cause: RunCause,
    pub output: String,
}

/// Everything a completion hook learns about a finished command: the result
/// plus the wall-clock runtime the generic receipt carries (#15).
pub struct HookContext {
    pub result: CmdResult,
    pub elapsed_secs: f32,
}

/// Post-completion action run INSTEAD of the generic session delivery
/// (#1748). The detached rebuild uses it to exec-restart into the fresh
/// binary: an in-memory enqueue would be orphaned the moment exec()
/// replaces the process, so the hook delivers its own outcome text through
/// the routes it needs (session route, channel targets).
pub type CompletionHook = Box<
    dyn FnOnce(HookContext) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>>
        + Send,
>;

/// One in-flight background command.
#[derive(Debug, Clone)]
pub struct RunningTask {
    /// Short label for the command, e.g. `cargo test`.
    pub label: String,
    /// When it was spawned, for the elapsed time a surface displays.
    pub started: std::time::Instant,
    /// Stable run id (#692) — the handle `tasks_list`, `task_output` and
    /// `await` all address the run by.
    pub id: String,
}

/// A live run's addressable state (#692) — the missing primitive.
///
/// `spawn_command` used to generate a `task_id`, write a status file under it,
/// and then drop that id into the closure. The process existed and had an
/// identity on disk, but the manager could neither name it nor signal it, so a
/// run could not be listed with its output, polled while it was still
/// producing, or cancelled. Every gap in the parity ask traces back to this
/// struct's absence — one omission, three symptoms.
#[derive(Debug, Clone)]
pub struct RunHandle {
    /// Stable id; also the status-file stem and the output-file stem, so a
    /// reader addresses the whole run by one string.
    pub id: String,
    pub session_id: Uuid,
    pub label: String,
    pub command: String,
    pub cwd: PathBuf,
    pub started: std::time::Instant,
    /// Whether this run has actually LEFT the caller's turn (#877).
    ///
    /// Set only at a [`Handover::Detached`] arm — or on a mirrored external row,
    /// which never runs inside the turn at all — and never at reservation.
    /// Every bash call is reserved before the grace wait (`reserve_run` →
    /// `started_run`), so a run's presence in the roster says "registered", not
    /// "detached". Counting the roster made the footer claim `1 ⏏️` for a
    /// command still running inline, while no roll row could carry the icon
    /// because `ToolMsg::handed_over` is set only after the grace expires.
    ///
    /// Deliberately NOT named `handed_over`: the flow's `ToolMsg` already owns
    /// that name for an `Option<String>` run id, and a `bool` under the same
    /// name on a different type is exactly the confusion this field exists to
    /// end.
    pub detached: bool,
    /// The spawned shell's pid. `detach_session_pre_exec` calls `setsid()`, so
    /// this pid IS a process-group id: the group form of a signal reaches the
    /// whole tree, including children that re-parent away mid-sweep — the case
    /// `kill_process_tree` documents missing and that was measured on #692,
    /// where the sweep ran, found nothing, and the command outlived the turn.
    pub pid: Option<u32>,
    /// Live capture of the run's stdout.
    pub output_out: PathBuf,
    /// Live capture of the run's stderr. Same lifetime and addressing as
    /// [`Self::output_out`].
    pub output_err: PathBuf,
}

/// How long a wake suppresses the next one, when the caller does not say (#692).
///
/// A minute is long enough that a line repeating hundreds of times in a burst
/// wakes once, and short enough that a genuinely new occurrence later in the
/// run still wakes. The debounce is measured from the wake that FIRED, not
/// from the last match, so a run that keeps matching does not postpone the
/// wake indefinitely.
pub const DEFAULT_WAKE_DEBOUNCE_SECS: u64 = 60;

/// A pattern that wakes the session while a run is still going (#692).
///
/// A detached run could previously only report its COMPLETION, so an agent
/// waiting on "server listening", "migration done" or the first `error` line
/// was blind until exit — the run was survivable but not steerable.
///
/// The three parts are each load-bearing:
/// - `pattern` is the trigger.
/// - `reason` is what the agent reads when it wakes. Without it the agent has
///   to re-derive why it cared about this run, which is work it already did
///   when it set the watch.
/// - `debounce_secs` stops one chatty matcher queueing a wake per line: a
///   build that prints the same warning 400 times is one event, not 400.
#[derive(Debug, Clone)]
pub struct WakeSpec {
    pub pattern: Regex,
    pub reason: String,
    pub debounce_secs: u64,
}

/// What to run, and how to watch it (#692).
///
/// One value rather than a loose list. These five fields are what both entry
/// points take, what the reservation records, and what the wake watcher needs;
/// passing them individually took `run_or_detach` to clippy's argument ceiling
/// the moment `wake` joined it. They are also a single concept — the request —
/// so bundling them says what the code means rather than merely silencing a
/// lint.
pub struct RunRequest {
    pub session_id: Uuid,
    pub cwd: PathBuf,
    pub label: String,
    pub command: String,
    /// Set by the owner's `wake_on_output` (#692): wake the session on a line
    /// matching this pattern instead of waiting for the run to exit.
    pub wake: Option<WakeSpec>,
}

impl RunRequest {
    /// A request with no watch on it (#692).
    ///
    /// The shape every caller had before `wake_on_output` existed. Test-only
    /// (like [`super::session_routes::resolve_route`]): production callers go
    /// through the struct literal in the bash tool, because each of them has a
    /// `wake` to pass and a constructor with a fixed `None` would only obscure
    /// that. Gated rather than merely unused, so the clippy leg — which compiles
    /// without `cfg(test)` and denies warnings — does not see a dead function.
    #[cfg(test)]
    pub fn new(session_id: Uuid, cwd: PathBuf, label: String, command: String) -> Self {
        Self {
            session_id,
            cwd,
            label,
            command,
            wake: None,
        }
    }
}

/// A run's identity, decided before any async work happens (#692).
///
/// Split out of [`BackgroundTaskManager::run_or_detach`] so a fire-and-forget
/// caller can reserve on its own thread. The roster row has to exist the moment
/// such a call returns: its callers read the roster synchronously afterwards
/// (`build_goal_evidence`, `tasks_list`), and a reservation made inside the
/// spawned task is invisible to that read until the task is first polled.
struct Reservation {
    run_uuid: Uuid,
    id: String,
    output_out: PathBuf,
    output_err: PathBuf,
    started: std::time::Instant,
    /// The run's descriptive identity, owned here rather than passed beside the
    /// reservation (#692).
    ///
    /// These four are already exactly what `reserve_run` takes and what
    /// `started_run` records: the reservation *is* the run, so carrying them in
    /// one value keeps both spawn paths from restating the same list. It also
    /// keeps `run_reserved` inside clippy's argument ceiling — passing them
    /// again took it to eight.
    session_id: Uuid,
    cwd: PathBuf,
    label: String,
    command: String,
    /// The owner's `wake_on_output` (#692), when the caller set one.
    ///
    /// Carried on the reservation rather than passed beside it: the watcher
    /// starts from the same value the spawn does, and a second parameter would
    /// take `run_reserved` back over clippy's argument ceiling.
    wake: Option<WakeSpec>,
    /// Whether the caller armed `kill_on_drop` on the command it built (#776).
    ///
    /// Carried because a wrapper REBUILDS the command: tokio's own flag lives
    /// beside the inner `std::process::Command` and survives the rewrite, but
    /// nothing can read it back, so the only way to re-assert the caller's
    /// choice is to have recorded it. The two spawn arms differ here and the
    /// difference is load-bearing — the bash tool sets it so a dropped future
    /// reaps the shell (#1046), while the detached arm never sets it, because a
    /// job that is *supposed* to outlive the turn must not be killed by the
    /// same flag.
    kill_on_drop: bool,
}

/// Manages background commands and resumes their sessions on completion.
pub struct BackgroundTaskManager {
    /// Live runs, keyed by run id (#692).
    ///
    /// One map rather than a vec per session: the run id is the handle every
    /// surface and tool addresses, and the session is an attribute of a run
    /// rather than its key. The previous shape could not tell two runs of the
    /// same command apart either — `mark_finished` removed the oldest entry
    /// whose *label* matched, so a second `cargo test` cleared the first one's
    /// running badge and left a phantom on the roster.
    ///
    /// Holds the whole handle, not just a count, because a surface has to be
    /// able to say WHAT is running and for how long: a detached task takes the
    /// turn idle, so without this the TUI has nothing at all to draw while a
    /// long build runs and the wait looks like a hang (#762).
    runs: Mutex<HashMap<String, RunHandle>>,

    /// Signals this process sent to a run's group on the shutdown path
    /// (#1173), keyed by run id.
    ///
    /// A second map rather than a field on [`RunHandle`] for one reason: the
    /// roster is read by surfaces that clone whole handles out (`handles_for`,
    /// `all_handles`), and a kill marker has no meaning to them. It is also
    /// taken and released on its own, so the drain's snapshot lock is still
    /// exactly one lock.
    shutdown_signals: Mutex<HashMap<String, i32>>,
}

use super::work_status::{
    CommandExit, CommandPaths, GroupState, RunCause, SignalOrigin, TruncationMarker, WorkStatus,
};

impl BackgroundTaskManager {
    pub fn new() -> Self {
        Self {
            runs: Mutex::new(HashMap::new()),
            shutdown_signals: Mutex::new(HashMap::new()),
        }
    }

    /// How many background tasks are currently running for `session_id`.
    pub fn running_for(&self, session_id: Uuid) -> usize {
        self.runs
            .lock()
            .map(|m| m.values().filter(|r| r.session_id == session_id).count())
            .unwrap_or(0)
    }

    /// What is running for `session_id`, oldest first, for surfaces that show
    /// progress. Returns owned data so the caller never holds the lock.
    ///
    /// Sorted on the clock rather than on insertion: the map is unordered, and
    /// a surface that drew the roster in hash order would shuffle the rows of
    /// a running build between renders.
    pub fn running_tasks(&self, session_id: Uuid) -> Vec<RunningTask> {
        let mut tasks: Vec<RunningTask> = self
            .runs
            .lock()
            .map(|m| {
                m.values()
                    .filter(|r| r.session_id == session_id)
                    .map(|r| RunningTask {
                        label: r.label.clone(),
                        started: r.started,
                        id: r.id.clone(),
                    })
                    .collect()
            })
            .unwrap_or_default();
        tasks.sort_by_key(|t| t.started);
        tasks
    }

    /// How many runs for `session_id` have actually LEFT the turn (#877).
    ///
    /// The footer's `N ⏏️` segment and the roll's `⏏️` icon both mean "this work
    /// is out of the turn". [`Self::running_tasks`] answers a different
    /// question — "what is registered" — and every bash call is registered for
    /// its whole execution (`reserve_run` before the grace wait), so counting
    /// that roster made a command still running inline claim a detached task
    /// while no row could carry the icon.
    ///
    /// Mirrored external rows are included: a claude-cli background task IS out
    /// of the turn, and the roll gains a `⏏️ <label>` line for it from
    /// [`Self::mirror_labels_for`], so a counted run always has a row.
    pub fn detached_count_for(&self, session_id: Uuid) -> usize {
        self.runs
            .lock()
            .map(|m| {
                m.values()
                    .filter(|r| r.session_id == session_id && r.detached)
                    .count()
            })
            .unwrap_or(0)
    }

    /// Labels of the live mirrored external rows for `session_id`, oldest
    /// first (#877).
    ///
    /// A mirror is a shadow with no run id and no pid, so [`Self::handles_for`]
    /// cannot carry it to the roll and it owns no tool row. The flow renders
    /// one `⏏️ <label>` line per entry here — that is what makes a counted run
    /// always have something to point at, and the line disappears on its own
    /// when [`Self::mirror_finished`] drops the row.
    pub fn mirror_labels_for(&self, session_id: Uuid) -> Vec<String> {
        let mut rows: Vec<(std::time::Instant, String)> = self
            .runs
            .lock()
            .map(|m| {
                m.values()
                    .filter(|r| r.session_id == session_id && r.id.starts_with(MIRROR_ID_PREFIX))
                    .map(|r| (r.started, r.label.clone()))
                    .collect()
            })
            .unwrap_or_default();
        rows.sort_by_key(|(started, _)| *started);
        rows.into_iter().map(|(_, label)| label).collect()
    }

    /// Register a run and return its id (#692).
    ///
    /// This is the point at which a spawned process becomes addressable. The
    /// id is returned rather than kept private so the caller that owns the
    /// turn can hand it back to the agent in the same result.
    pub fn started_run(&self, handle: RunHandle) -> String {
        let id = handle.id.clone();
        if let Ok(mut m) = self.runs.lock() {
            m.insert(id.clone(), handle);
        }
        id
    }

    /// Drop a finished run from the roster. Keyed by id, never by label.
    pub fn finish_run(&self, id: &str) {
        if let Ok(mut m) = self.runs.lock() {
            m.remove(id);
        }
        // The shutdown marker is per-run state with the same lifetime as the
        // roster entry it describes, so it goes with it — otherwise a daemon
        // that lives for weeks accumulates one entry per run it ever killed.
        //
        // Clearing it here is safe because the continuation does not depend on
        // it: `restart_signal_from_record` reads the same claim back off the
        // status file the drain wrote (#1173), so a continuation that wakes
        // after this point still derives `Restart` rather than `External`.
        // Taken under its OWN lock, never nested inside the roster's: two locks
        // in a fixed order is a deadlock waiting for a third caller.
        if let Ok(mut signals) = self.shutdown_signals.lock() {
            signals.remove(id);
        }
    }

    /// Record the signal this process sent to a run's group on the shutdown
    /// path (#1173).
    ///
    /// The drain writes the run's terminal record itself, because the process
    /// may exit before the continuation task is polled again. But the
    /// continuation is a second writer of the same record: when it does run it
    /// derives the cause from the exit status, and a SIGTERM it did not send
    /// reads there as [`SignalOrigin::External`]. Left alone, the two writers
    /// would disagree — the drain saying "the restart did this", the
    /// continuation saying "something outside did this" — and whichever wrote
    /// last would win. So the drain stamps the signal here first, and
    /// `continue_detached` re-derives the SAME cause from it: two writers that
    /// agree by construction rather than by timing.
    fn mark_shutdown_signal(&self, id: &str, signal: i32) {
        if let Ok(mut m) = self.shutdown_signals.lock() {
            m.insert(id.to_string(), signal);
        }
    }

    /// The signal the shutdown kill sent to `id`'s group, if it sent one.
    ///
    /// Live state only: set by the drain before it signals, cleared with the
    /// roster entry. [`Self::restart_signal`] is the reader the continuation
    /// uses, because it also consults the record the drain already wrote.
    fn shutdown_signal(&self, id: &str) -> Option<i32> {
        self.shutdown_signals.lock().ok()?.get(id).copied()
    }

    /// The signal a daemon restart sent to `id`'s group, from either surface
    /// the shutdown kill writes (#1173).
    ///
    /// Two sources, in this order, because the two can be seen in either
    /// order:
    ///
    /// * the live marker, set before the signal goes out — present whenever the
    ///   continuation runs while the drain is still holding the run;
    /// * the status file the drain wrote, whose `finish.cause` already says
    ///   `Signalled { origin: Restart }` — present whenever the drain finished
    ///   first, which is the common case, since the drain is what woke this
    ///   task by killing its child.
    ///
    /// Without the second source the continuation would see a SIGTERM it did
    /// not send, derive [`SignalOrigin::External`], and overwrite the drain's
    /// honest record with a wrong one. This is the read that stops that.
    fn restart_signal(&self, id: &str) -> Option<i32> {
        if let Some(signal) = self.shutdown_signal(id) {
            return Some(signal);
        }
        let finish = WorkStatus::read(id)?.finish?;
        match finish.cause {
            Some(RunCause::Signalled {
                signal,
                origin: SignalOrigin::Restart,
                ..
            }) => Some(signal),
            _ => None,
        }
    }

    /// Take this daemon's detached runs down with it, bounded by ONE absolute
    /// deadline (#1173).
    ///
    /// A detached run is spawned under `setsid` inside its own transient scope,
    /// which makes it a SIBLING unit, not a child: stopping this unit signals
    /// its own cgroup and leaves the scope alone whatever its `KillMode` says
    /// (the installed unit measured `KillMode=process`, which would not reach a
    /// child either). And the in-memory roster that could address the run dies
    /// with the process, so nothing reaps it from this side either. Every restart therefore orphaned its
    /// runs — still burning the slice's budget, still unwatchable, reaped by
    /// nobody. This is the reaper, and its authority is the roster: a run still
    /// in the roster is a run this process owns.
    ///
    /// Nothing here matches a NAME or a SLICE. A slice-wide sweep on a shared
    /// box kills peer lanes; the only handles used are the run ids and the
    /// `setsid` pgid recorded beside each one.
    ///
    /// The shape, and why each part is the way it is:
    ///
    /// 1. **One lock, then drop it.** The roster is copied out under a single
    ///    acquisition and the lock is released BEFORE any probe, signal or
    ///    sleep. A drain that held the map while signalling would block every
    ///    surface read for the length of the grace window.
    /// 2. **Decide purely, then act.** [`kill_plan`] maps the snapshot to
    ///    steps with no I/O at all, so the decision (unsignalled / already
    ///    exited / SIGTERM) is testable without spawning anything.
    /// 3. **One absolute deadline, computed at entry.** The wait is a shared
    ///    poll loop, never a per-run sleep: N runs must not multiply the grace,
    ///    because the whole thing has to fit inside the unit's
    ///    `TimeoutStopUSec`.
    /// 4. **SIGKILL the survivors, then probe once more.** SIGTERM is a
    ///    request; a group that traps or ignores it still has to die before the
    ///    process exits.
    /// 5. **A terminal record per touched run, through [`write_finish`].**
    ///    That is the one path that writes the status file AND the
    ///    `tool_executions` row, so the two cannot disagree. The cause is
    ///    [`RunCause::Signalled`] with [`SignalOrigin::Restart`] — the signal
    ///    is ours, on purpose, because the daemon is going down — and `group`
    ///    is the POST-kill probe, which is the only honest answer to "did the
    ///    work end".
    ///
    /// Free and silent when the roster is empty: one lock acquisition and a
    /// return, no timer, no log line. A restart with nothing detached is the
    /// common case and must not look like an event.
    pub async fn drain_for_shutdown(&self, grace: std::time::Duration) -> KillOutcome {
        // Step 1: ONE lock, copy, drop.
        let targets: Vec<RunHandle> = match self.runs.lock() {
            Ok(m) => m
                .values()
                // A mirrored external row (#1776) is a label-only shadow with
                // no pid: there is nothing to signal, and counting it as
                // "unsignalled" would report a failure that never existed.
                .filter(|r| !r.id.starts_with(MIRROR_ID_PREFIX))
                .cloned()
                .collect(),
            Err(_) => Vec::new(),
        };
        if targets.is_empty() {
            return KillOutcome::default();
        }

        // Computed ONCE, at entry, before a single signal goes out.
        let deadline = std::time::Instant::now() + grace;
        let mut outcome = KillOutcome {
            live: targets.len(),
            ..KillOutcome::default()
        };

        // Step 2: probe, then decide. The probe is the same one the record
        // path uses, so "already exited" here means exactly what it means
        // there.
        let probed: Vec<(String, Option<u32>, GroupState)> = targets
            .iter()
            .map(|r| (r.id.clone(), r.pid, probe_group(r.pid)))
            .collect();
        let plan = kill_plan(&probed);

        // Step 3: SIGTERM, and mark the run first so the continuation — the
        // other writer of this run's record — derives the same cause.
        let mut signalled: Vec<(String, u32)> = Vec::new();
        for step in &plan {
            match step {
                KillStep::Unsignalled { .. } => outcome.unsignalled += 1,
                KillStep::AlreadyExited { .. } => outcome.already_exited += 1,
                KillStep::Terminate { id, pgid } => {
                    self.mark_shutdown_signal(id, SIGTERM);
                    if signal_group(*pgid, SIGTERM) {
                        signalled.push((id.clone(), *pgid));
                    } else {
                        // The group went away between the probe and the
                        // signal: it is already gone, which is the outcome
                        // this step wanted. Not an error.
                        outcome.already_exited += 1;
                    }
                }
                // Escalation steps are never planned in the first pass; the
                // arm exists so a future change to `kill_plan` cannot silently
                // SIGKILL something here.
                KillStep::Kill { .. } => {}
            }
        }

        // Step 3b: wait for the whole set against the ONE deadline, re-probing
        // every 25 ms. A per-run sleep would let ten runs take ten graces.
        if !signalled.is_empty() {
            while std::time::Instant::now() < deadline {
                let alive = signalled
                    .iter()
                    .any(|(_, pgid)| !matches!(probe_group(Some(*pgid)), GroupState::Exited));
                if !alive {
                    break;
                }
                tokio::time::sleep(SHUTDOWN_POLL).await;
            }
        }

        // Step 4: anything still standing gets SIGKILL, then one final probe.
        //
        // The Kill steps come from the SAME plan (a group that was `Survived`
        // at entry is planned for escalation), but they are honoured only
        // against a FRESH probe: a group that exited during the grace window
        // must not be sent a SIGKILL, and the plan cannot know that on its own.
        let mut killed: Vec<String> = Vec::new();
        for step in &plan {
            let KillStep::Kill { id, pgid } = step else {
                continue;
            };
            if !signalled.iter().any(|(sid, _)| sid == id) {
                continue;
            }
            if matches!(probe_group(Some(*pgid)), GroupState::Exited) {
                continue;
            }
            self.mark_shutdown_signal(id, SIGKILL);
            signal_group(*pgid, SIGKILL);
            killed.push(id.clone());
        }
        if !killed.is_empty() {
            // A SIGKILL is not instantaneous on a group: give the kernel one
            // poll interval to reap before the record states the outcome.
            tokio::time::sleep(SHUTDOWN_POLL).await;
        }

        // Step 5: one terminal record per run this drain actually signalled,
        // and its roster entry dropped. A run that was never signalled keeps
        // its own record: claiming a signal nobody sent is the lie #966 and
        // #977 exist to prevent.
        for run in &targets {
            let Some(pgid) = run.pid.filter(|p| *p != 0) else {
                continue;
            };
            if !signalled.iter().any(|(id, _)| *id == run.id) {
                continue;
            }
            let signal = if killed.contains(&run.id) {
                SIGKILL
            } else {
                SIGTERM
            };
            let group = probe_group(Some(pgid));
            match group {
                GroupState::Survived { .. } => outcome.survived += 1,
                GroupState::Exited | GroupState::Unknown => {
                    if killed.contains(&run.id) {
                        outcome.killed += 1;
                    } else {
                        outcome.terminated += 1;
                    }
                }
            }
            let result = CmdResult {
                // A signalled run did not succeed, and its `code` is the
                // shell encoding of the signal rather than any code the
                // command produced.
                success: false,
                code: 128 + signal,
                cause: RunCause::Signalled {
                    signal,
                    origin: SignalOrigin::Restart,
                    group,
                },
                output: capture_snapshot(&run.id),
            };
            write_finish(
                &run.id,
                &run.session_id,
                &run.label,
                &run.command,
                run.started.elapsed().as_secs_f32(),
                &result,
            );
            self.finish_run(&run.id);
        }

        // One line, and only when there was something to say. The counts are
        // the whole report: a survived group is the one number an operator
        // must see, because it means the process is about to exit with work
        // still alive.
        tracing::warn!(
            target: "background_task",
            "Shutdown kill: {} run(s) on the roster, {} terminated, {} SIGKILLed, {} still \
             alive after the {:?} grace, {} with no recorded pid, {} already gone",
            outcome.live,
            outcome.terminated,
            outcome.killed,
            outcome.survived,
            grace,
            outcome.unsignalled,
            outcome.already_exited
        );
        outcome
    }

    /// Record the pid on a run reserved before it had one (#692).
    ///
    /// A reserved-but-unspawned run answers [`Self::cancel`] with "no recorded
    /// pid yet" rather than with a false success — the window is microseconds,
    /// but a cancel that reported killing nothing would be worse than one that
    /// refused.
    pub fn set_pid(&self, id: &str, pid: Option<u32>) {
        if let Ok(mut m) = self.runs.lock()
            && let Some(handle) = m.get_mut(id)
        {
            handle.pid = pid;
        }
    }

    /// Mark a live run as having left the caller's turn (#877).
    ///
    /// Called at the [`Handover::Detached`] arms — the instant the run outlives
    /// the grace window, or the "detach now" form was used — and never at
    /// reservation. It mutates the ROSTER entry, not a copy: the only
    /// `RunHandle` clones in the tree are read-time snapshots taken by
    /// [`Self::handle`] / [`Self::handles_for`], and no caller holds one across
    /// the handover, so the flag cannot be set on a clone that nobody reads.
    pub(crate) fn mark_detached(&self, id: &str) {
        if let Ok(mut m) = self.runs.lock()
            && let Some(handle) = m.get_mut(id)
        {
            handle.detached = true;
        }
    }

    /// A live run's handle, cloned out so the caller never holds the lock.
    pub fn handle(&self, id: &str) -> Option<RunHandle> {
        self.runs.lock().ok()?.get(id).cloned()
    }

    /// Every live run for `session_id`, oldest first (#692).
    ///
    /// Scoped to the caller's own session for the same reason `tasks_list` is
    /// (#191): the manager is process-global, so an unfiltered read reports
    /// other sessions' work as this caller's.
    ///
    /// A mirrored external row (#1776) is deliberately absent. It is a
    /// label-only shadow with no run id, no pid and no stream paths, and every
    /// consumer of this method reads those fields — `tasks_list` prints a pgid
    /// and two capture paths per row, `await` and `task_output` address a
    /// run by id. Its visibility lives in [`Self::running_for`] and
    /// [`Self::running_tasks`] instead.
    pub fn handles_for(&self, session_id: Uuid) -> Vec<RunHandle> {
        let mut out: Vec<RunHandle> = self
            .runs
            .lock()
            .map(|m| {
                m.values()
                    .filter(|r| r.session_id == session_id && !r.id.starts_with(MIRROR_ID_PREFIX))
                    .cloned()
                    .collect()
            })
            .unwrap_or_default();
        out.sort_by_key(|r| r.started);
        out
    }

    /// Every live run this manager holds, across every session (#1157).
    ///
    /// The turn-end digest in `child_watchdog` needs the whole population, not
    /// one session's slice: the sessions that OWE a digest are the union of the
    /// child roster's parents and the sessions holding a live run, so the run
    /// side has to be enumerable before any session id is known.
    ///
    /// Mirrored rows are excluded for the same reason [`Self::handles_for`]
    /// excludes them: a shadow has no pid and no capture paths, and the digest
    /// renders both.
    pub(crate) fn all_handles(&self) -> Vec<RunHandle> {
        let mut out: Vec<RunHandle> = self
            .runs
            .lock()
            .map(|m| {
                m.values()
                    .filter(|r| !r.id.starts_with(MIRROR_ID_PREFIX))
                    .cloned()
                    .collect()
            })
            .unwrap_or_default();
        out.sort_by_key(|r| r.started);
        out
    }

    /// Register a shadow row for an external task (#1776 seam 2).
    ///
    /// A mirrored row is a run id that addresses no process: the id is prefixed
    /// [`MIRROR_ID_PREFIX`] — never a uuid, so it can never collide with a real
    /// run's `Uuid::new_v4().to_string()` — and its pid and stream paths are
    /// empty. That is exactly why the mirror lands here rather than on the
    /// roster [`Self::handles_for`] reads: a handle with no pid and no capture
    /// files would advertise a stop signal and an output path that do not exist.
    fn mark_started(&self, session_id: Uuid, label: &str) {
        let id = format!("{MIRROR_ID_PREFIX}{}", Uuid::new_v4());
        if let Ok(mut m) = self.runs.lock() {
            m.insert(
                id.clone(),
                RunHandle {
                    id,
                    session_id,
                    label: label.to_string(),
                    command: String::new(),
                    cwd: PathBuf::new(),
                    started: std::time::Instant::now(),
                    // A mirrored external task never runs inside the turn: it
                    // is background work by definition, so it is detached from
                    // the moment it is seen (#877).
                    detached: true,
                    pid: None,
                    output_out: PathBuf::new(),
                    output_err: PathBuf::new(),
                },
            );
        }
    }

    /// Drop a mirrored external task row (#1776 seam 2).
    ///
    /// Removes the OLDEST shadow row carrying `label`: two mirrored tasks with
    /// the same label are indistinguishable here, and dropping the oldest keeps
    /// the elapsed time shown for the survivor honest. Only prefixed rows
    /// qualify, so a mirror finish can never evict a real, running command that
    /// happens to share a label. No-op when nothing matches: a
    /// `task_notification` may name a task we never saw started (mid-session
    /// attach, log replay) — that is not an error, there is just nothing to
    /// clean up.
    fn mark_finished(&self, session_id: Uuid, label: &str) {
        if let Ok(mut m) = self.runs.lock() {
            let victim = m
                .values()
                .filter(|r| {
                    r.session_id == session_id
                        && r.id.starts_with(MIRROR_ID_PREFIX)
                        && r.label == label
                })
                .min_by_key(|r| r.started)
                .map(|r| r.id.clone());
            if let Some(id) = victim {
                m.remove(&id);
            }
        }
    }

    /// Mirror an EXTERNAL task's lifecycle into the tracker (#1776 seam 2):
    /// a claude-cli background task never runs as our spawned process, but
    /// surfaces still need to show it as in-flight work for the session —
    /// a backgrounded CLI task takes the turn idle and, without a row here,
    /// the wait looks like a hang (#762 is the same disease, spawned flavor).
    /// `label` is the mirror's identity: [`Self::mirror_finished`] removes
    /// the oldest row carrying it, exactly like [`Self::mark_finished`].
    pub fn mirror_started(&self, session_id: Uuid, label: &str) {
        self.mark_started(session_id, label);
    }

    /// Remove a mirrored external task row (see [`Self::mirror_started`]).
    ///
    /// No-op when nothing matches: a `task_notification` may name a task we
    /// never saw started (mid-session attach, log replay) — that is not an
    /// error, there is just nothing to clean up.
    pub fn mirror_finished(&self, session_id: Uuid, label: &str) {
        self.mark_finished(session_id, label);
    }

    /// Spawn `command` (via `sh -c`) in `cwd`, detached; on completion enqueue a
    /// system message into `session_id` summarizing the result. Returns
    /// immediately — the caller's turn is free to end.
    ///
    /// This is the "detach now" form: the caller has already decided the run
    /// outlives its turn (explicit `background: true`, or the long-command
    /// classifier). The grace handover is [`Self::run_or_detach`].
    pub fn spawn_command(self: std::sync::Arc<Self>, req: RunRequest) -> String {
        self.spawn_inner(req, None)
    }

    /// Spawn like [`Self::spawn_command`], but hand the outcome to `hook`
    /// instead of the generic session delivery (#1748). Identical lifecycle:
    /// timer, status file, DB accounting; only the completion route differs.
    ///
    /// A hook does not opt the run out of the grace handover: the bash tool
    /// passes `Some(grace)` on its own path, and the detached rebuild — whose
    /// hook must not be handed an in-memory enqueue that exec() would orphan —
    /// reaches this through the `None`-grace branch.
    pub fn spawn_command_with_hook(
        self: std::sync::Arc<Self>,
        req: RunRequest,
        hook: CompletionHook,
    ) -> String {
        self.spawn_inner(req, Some(hook))
    }

    /// Spawn `req` detached, reserving its roster row on the CALLER's thread.
    ///
    /// The reservation is taken HERE, before the spawn, so the roster row and
    /// the run's status file exist the moment the public call returns. Every
    /// such caller reads the roster synchronously afterwards —
    /// `build_goal_evidence` does, and so does `tasks_list` — and a reservation
    /// taken inside the spawned task is invisible to that read until the task
    /// is first polled, so the run would exist but be unaddressable. The base
    /// registered on the caller's thread for exactly this reason; the rewrite
    /// that routed this through `run_or_detach` moved the registration behind
    /// the spawn and broke a passing test (#692 gate 36516212395).
    fn spawn_inner(
        self: std::sync::Arc<Self>,
        req: RunRequest,
        hook: Option<CompletionHook>,
    ) -> String {
        let RunRequest {
            session_id,
            cwd,
            label,
            command,
            wake,
        } = req;
        let cmd = build_command(&cwd, &command, session_id);
        // `build_command` never arms `kill_on_drop`: this arm exists to let a
        // job outlive the turn, so the flag that reaps a dropped child is
        // exactly the wrong default here.
        let reserved = self.reserve_run(session_id, &label, &command, &cwd, wake, false);
        // The hook is MOVED into `run_reserved` below, so this side has to
        // remember whether one existed BEFORE the move: a hooked run reports
        // itself from inside `run_reserved` (both the inline and the detached
        // arm), and delivering here as well would send the outcome twice.
        let has_hook = hook.is_some();
        // The reservation is MOVED into the spawned task below, so its id is
        // taken here: the inline arm of that task has to name the run it is
        // reporting (#752), and by then the reservation is gone.
        let run_id = reserved.id.clone();
        // The spawned task names the run when it delivers the outcome, so it
        // takes its own copy: the caller gets the original back (#787).
        let delivery_id = run_id.clone();
        // The inline arm reports the run too, and a completion states its
        // capture files' byte counts (#935) — so the paths are taken here, for
        // the same reason as the id: the reservation is about to be MOVED into
        // the task below and would otherwise be gone by the time it reports.
        let delivery_out = reserved.output_out.clone();
        let delivery_err = reserved.output_err.clone();
        let this = std::sync::Arc::clone(&self);
        tokio::spawn(async move {
            match this
                .run_reserved(reserved, cmd, Some(std::time::Duration::ZERO), hook)
                .await
            {
                // A command that somehow finished within the zero-length window
                // would otherwise have its completion dropped on the floor: the
                // caller here is a detached task with nobody to hand a result
                // to. Deliver it down the same path the handover uses, so the
                // contract ("returns immediately, reports on completion") holds
                // for every duration, including zero.
                Ok(Handover::Inline(output)) => {
                    // A hooked run has already reported itself from inside
                    // `run_reserved` — the hook owns the outcome there. Only an
                    // unhooked one needs the generic delivery; without it the
                    // caller here, a detached task with nobody to hand a result
                    // to, would drop the completion on the floor.
                    if !has_hook {
                        deliver_completion(
                            &delivery_id,
                            session_id,
                            &label,
                            &command,
                            // `pgid` is `None` here (#977): the `Inline` variant
                            // does not carry the run's pid, so nothing was
                            // probed and the record keeps `GroupState::Unknown`.
                            &cmd_result_from(&output, None),
                            &delivery_out,
                            &delivery_err,
                            0.0,
                        );
                    }
                }
                Ok(Handover::Detached { .. }) => {}
                Err(e) => tracing::error!(
                    target: "background_task",
                    "Could not start detached run: {e:#}"
                ),
            }
        });
        // Returned so the caller can name the run it just started (#787): the
        // tool result carries this id, and `tool_loop` uses it as the
        // `tool_executions` row id, which is what lets the completion write the
        // run's REAL outcome back onto that row.
        run_id
    }

    /// Spawn `cmd`, hold the caller's turn for at most `grace`, and hand the run
    /// to the background manager if it outlives that window (#692).
    ///
    /// The whole correctness of this handover rests on ONE property: the
    /// `Child` is owned in a scope that outlives the caller's turn. Every spawn
    /// site in the bash tool sets `kill_on_drop(true)` (#1046), so a handoff
    /// that merely *stopped waiting* would kill the command at the grace
    /// boundary and then write a status file claiming it had been detached —
    /// re-shipping the very defect (#692) this change exists to remove. The
    /// child is therefore never dropped while it is still wanted: the inline
    /// arm consumes it by waiting, and the detached arm MOVES it into the
    /// continuation task.
    ///
    /// `grace = None` never reaches here — it is the caller's signal that it
    /// keeps today's kill-at-deadline behaviour.
    pub async fn run_or_detach(
        self: std::sync::Arc<Self>,
        req: RunRequest,
        cmd: tokio::process::Command,
        grace: Option<std::time::Duration>,
        kill_on_drop: bool,
    ) -> std::io::Result<Handover> {
        let RunRequest {
            session_id,
            cwd,
            label,
            command,
            wake,
        } = req;
        let reserved = self.reserve_run(session_id, &label, &command, &cwd, wake, kill_on_drop);
        self.run_reserved(reserved, cmd, grace, None).await
    }

    /// Take a run's id, stream paths and roster row on the CALLER's thread,
    /// before any await (#692).
    ///
    /// The roster is the answer to "what is running?", and a caller that fires a
    /// detached command reads it as soon as the call returns. Reserving inside
    /// the spawned task would make that read report nothing until the task is
    /// first polled, so the run would exist but be unaddressable — which is the
    /// complaint this change exists to end, reproduced in our own plumbing.
    ///
    /// The pid is absent until the child exists; [`Self::set_pid`] fills it.
    fn reserve_run(
        &self,
        session_id: Uuid,
        label: &str,
        command: &str,
        cwd: &std::path::Path,
        wake: Option<WakeSpec>,
        kill_on_drop: bool,
    ) -> Reservation {
        let run_uuid = Uuid::new_v4();
        let id = run_uuid.to_string();
        let output_out = crate::brain::agent::service::work_status::command_output_path(&id, false);
        let output_err = crate::brain::agent::service::work_status::command_output_path(&id, true);
        let started = std::time::Instant::now();
        self.started_run(RunHandle {
            id: id.clone(),
            session_id,
            label: label.to_string(),
            command: command.to_string(),
            cwd: cwd.to_path_buf(),
            started,
            detached: false,
            pid: None,
            output_out: output_out.clone(),
            output_err: output_err.clone(),
        });
        Reservation {
            run_uuid,
            id,
            output_out,
            output_err,
            started,
            session_id,
            cwd: cwd.to_path_buf(),
            label: label.to_string(),
            command: command.to_string(),
            wake,
            kill_on_drop,
        }
    }

    /// Spawn and supervise an already-reserved run — the body of
    /// [`Self::run_or_detach`], whose doc owns the correctness argument,
    /// including why the `Child` is moved here and never dropped.
    async fn run_reserved(
        self: std::sync::Arc<Self>,
        reserved: Reservation,
        mut cmd: tokio::process::Command,
        grace: Option<std::time::Duration>,
        hook: Option<CompletionHook>,
    ) -> std::io::Result<Handover> {
        let Reservation {
            run_uuid,
            id,
            output_out,
            output_err,
            started,
            session_id,
            cwd,
            label,
            command,
            wake,
            kill_on_drop,
        } = reserved;

        // Each fallible step below un-registers the reservation on failure: a
        // row left behind by a command that never spawned would be listed as
        // running forever, which is a worse lie than the one reserve_run fixes.
        if let Err(e) = crate::brain::agent::service::work_status::ensure_runs_dir() {
            self.finish_run(&id);
            return Err(e);
        }

        // Streams are created AT SPAWN, never by the first reader: an absent
        // file and an empty one are indistinguishable to a reader, and only one
        // of them means "this run never existed" (#692).
        let out_file = match tokio::fs::File::create(&output_out).await {
            Ok(f) => f,
            Err(e) => {
                self.finish_run(&id);
                return Err(e);
            }
        };
        let err_file = match tokio::fs::File::create(&output_err).await {
            Ok(f) => f,
            Err(e) => {
                self.finish_run(&id);
                return Err(e);
            }
        };

        // #776: the run gets its own cgroup BEFORE anything is installed on it.
        // Order is load-bearing in both directions — the wrapper must exist
        // first, because the pty and the `pre_exec` closures attach to the
        // process that will actually run, and after `--scope` that is the
        // payload rather than a supervisor; and `wrap` rebuilds the command, so
        // the terminal detachment `build_command`/the bash tool applied is
        // re-applied here instead of being inherited.
        // Read from the LIVE config at spawn time, never captured at boot: the
        // watcher swaps `Config::current()`'s `Arc`, so an operator's edit moves
        // the next run's cap with no restart.
        let live = crate::config::Config::current();
        let scope_spec = crate::utils::scope::spec_from_config(&live.agent.background);
        let wrapped = crate::utils::scope::wrap(&mut cmd, &scope_spec);
        // The CPU/IO class is installed on the child itself, so it needs no
        // wrapper and survives the `scope = false` kill switch — that switch
        // exists to revert a broken wrapper, not to hand detached jobs their
        // full priority back. It must still come AFTER `wrap`, which rebuilds
        // the command and would discard a `pre_exec` closure installed on the
        // old one, and BEFORE the detachment closure, which is the ordering the
        // acceptance pins; both run in the child between fork and exec, in the
        // order they were added.
        // `cmd` is a tokio Command here; the priority spec installs a
        // `pre_exec` closure, which lives on the std Command inside it.
        scope_spec.priority.apply_to_command(cmd.as_std_mut());
        if wrapped {
            crate::brain::tools::bash::detach_session_pre_exec(&mut cmd);
            // Re-asserted from the reservation, never defaulted: a wrapper that
            // armed this on its own would kill the detached job it had just
            // been asked to hand over.
            cmd.kill_on_drop(kill_on_drop);
        }

        // A pty per stream, installed BEFORE the spawn (see `stream_over_pty`).
        let masters = stream_over_pty(&mut cmd);

        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(e) => {
                self.finish_run(&id);
                return Err(e);
            }
        };
        let pid = child.id();
        let cap = run_output_cap_bytes();
        // The masters and the pipes are two ways to fill the SAME two files, so
        // everything downstream — the inline `collect_capture`, `task_output`,
        // `await`'s scanner — is indifferent to which one this run got.
        // Each reader also carries its own cap MARKER path: per-stream, because
        // the two streams cap independently (#692 D7).
        let (out_reader, err_reader) = match masters {
            #[cfg(unix)]
            Some((mo, me)) => (
                spawn_stream_reader(
                    Some(mo),
                    out_file,
                    cap,
                    crate::brain::agent::service::work_status::truncation_marker_path(&id, false),
                ),
                spawn_stream_reader(
                    Some(me),
                    err_file,
                    cap,
                    crate::brain::agent::service::work_status::truncation_marker_path(&id, true),
                ),
            ),
            _ => (
                spawn_stream_reader(
                    child.stdout.take(),
                    out_file,
                    cap,
                    crate::brain::agent::service::work_status::truncation_marker_path(&id, false),
                ),
                spawn_stream_reader(
                    child.stderr.take(),
                    err_file,
                    cap,
                    crate::brain::agent::service::work_status::truncation_marker_path(&id, true),
                ),
            ),
        };

        // The pid lands on the row that was reserved before this task ever ran,
        // so the run has been addressable — by id, label, session and both
        // stream paths — since the caller's call returned.
        self.set_pid(&id, pid);
        if let Err(e) = WorkStatus::new_command(
            &id,
            &session_id.to_string(),
            &label,
            &command,
            CommandPaths {
                output_out: output_out.display().to_string(),
                output_err: output_err.display().to_string(),
                pid,
            },
        ) {
            tracing::warn!(
                target: "background_task",
                "Could not write run status for {id}: {e}"
            );
        }
        tracing::info!(
            target: "background_task",
            "Run '{label}' started for session {session_id} (id={id}, pid={pid:?}, cwd={})",
            cwd.display()
        );

        // Persist BEFORE waiting: a restart mid-command must find a row to
        // report as interrupted, otherwise the session waits forever on a
        // resume that can no longer come (#763).
        if let Some(repo) = task_repo()
            && let Err(e) = repo
                .record(
                    run_uuid,
                    session_id,
                    &label,
                    &command,
                    &cwd.to_string_lossy(),
                )
                .await
        {
            // Not fatal: the command still runs and still resumes the session
            // in this process. Only restart accounting is lost.
            tracing::error!(
                target: "background_task",
                "Failed to persist run '{label}': {e:#}"
            );
        }

        // A `None` grace means the caller never wanted a handover. Reached only
        // if a future caller passes it, and answered with the detached form
        // rather than by silently killing the child we already spawned.
        let Some(grace) = grace else {
            let this = std::sync::Arc::clone(&self);
            // `id.clone()`: the handle is returned to the caller AND handed to
            // the continuation, so both need it. The paths are re-derived there
            // from the id rather than passed, which keeps one construction site
            // for a run's layout.
            let task_id = id.clone();
            tokio::spawn(async move {
                continue_detached(
                    this, task_id, session_id, label, command, started, child, out_reader,
                    err_reader, wake, hook,
                )
                .await;
            });
            // The run is out of the turn from here: flip the roster flag so the
            // footer's count means what the roll's icon means (#877). Done
            // BEFORE the return, so a caller that reads the roster the instant
            // the handover lands already sees it.
            self.mark_detached(&id);
            return Ok(Handover::Detached {
                id,
                pid,
                output_out,
                output_err,
            });
        };

        match tokio::time::timeout(grace, child.wait()).await {
            Ok(Ok(status)) => {
                // Finished inside the window: the turn keeps its result and
                // nothing is handed over.
                let stdout = collect_capture(out_reader, &output_out).await;
                let stderr = collect_capture(err_reader, &output_err).await;
                let output = std::process::Output {
                    status,
                    stdout,
                    stderr,
                };
                let result = cmd_result_from(&output, pid);
                let elapsed_secs = started.elapsed().as_secs_f32();
                write_finish(&id, &session_id, &label, &command, elapsed_secs, &result);
                self.finish_run(&id);
                clear_row(run_uuid, &label).await;
                if let Some(hook) = hook {
                    // A hook owns the outcome (#1748): the rebuild's hook
                    // exec-replaces the process, so the generic enqueue must
                    // never fire beside it. `spawn_inner` sees the returned
                    // `Inline` output but skips its own delivery when a hook
                    // was passed.
                    hook(HookContext {
                        result,
                        elapsed_secs,
                    })
                    .await;
                }
                Ok(Handover::Inline(output))
            }
            Ok(Err(e)) => {
                // The child was reaped but could not be awaited. Drop the
                // roster entry so a dead run is not listed as live.
                self.finish_run(&id);
                Err(e)
            }
            Err(_elapsed) => {
                // Outlived the window. The child MOVES into the continuation —
                // never dropped here, or `kill_on_drop` fires (see the doc
                // comment above).
                let this = std::sync::Arc::clone(&self);
                let task_id = id.clone();
                tokio::spawn(async move {
                    continue_detached(
                        this, task_id, session_id, label, command, started, child, out_reader,
                        err_reader, wake, hook,
                    )
                    .await;
                });
                // Same flag, same reason as the `grace: None` arm above (#877).
                self.mark_detached(&id);
                Ok(Handover::Detached {
                    id,
                    pid,
                    output_out,
                    output_err,
                })
            }
        }
    }
}

/// What happened to a run the manager was asked to supervise (#692).
#[derive(Debug)]
pub enum Handover {
    /// Finished inside the grace window — the caller keeps the result and
    /// nothing was handed over.
    ///
    /// Carries a `std::process::Output` rather than a [`CmdResult`] so the bash
    /// tool can hand it to the same downstream it uses for every other path
    /// (byte-exact stdout/stderr, exit status) instead of re-deriving a
    /// string form and losing the separation. The manager's own consumers use
    /// [`CmdResult`] and convert where they need it.
    Inline(std::process::Output),
    /// Outlived the window; the run continues in the background.
    Detached {
        /// The run's handle for `tasks_list` / `task_output` / `await`.
        id: String,
        /// The run's process-GROUP id, when the platform gave us one.
        ///
        /// Carried so the handover message can name the number the agent
        /// signals. There is no cancel tool (owner directive 2026-09-29): the
        /// group is a pid, and signalling a pid is what `kill` already does, so
        /// the harness reports the number instead of wrapping it.
        pid: Option<u32>,
        /// Live stdout capture.
        output_out: PathBuf,
        /// Live stderr capture.
        output_err: PathBuf,
    },
}

/// Per-stream capture cap (#692), read from config.
///
/// `0` means "no cap", which is a legitimate operator choice on a box with
/// room — so it is honoured rather than treated as a mistake.
fn run_output_cap_bytes() -> u64 {
    crate::config::Config::current().agent.run_output_cap_bytes
}

/// Build the detached-run command: platform shell, session env, no controlling
/// TTY, piped stdio.
///
/// `detach_session_pre_exec`'s `setsid()` is why a run's recorded pid doubles
/// as a process-group id, which is in turn why the pgid the handover reports is
/// a stop handle that reaches a descendant re-parented to init.
fn build_command(
    cwd: &std::path::Path,
    command: &str,
    session_id: Uuid,
) -> tokio::process::Command {
    use crate::utils::shell::PushShellCommand;
    use tokio::process::Command;
    let (shell, shell_arg) = crate::utils::shell::shell_pair();
    let mut cmd = Command::new(shell);
    // #910: without this a detached pipeline reports its LAST element's status,
    // so a `… | tail -5` whose real work failed woke the session with
    // "exit 0 (success)". The suffix makes the shell exit with the
    // pipeline-aware status (leftmost non-zero, SIGPIPE excluded); the
    // per-element list is not captured here because nothing on this path reads
    // it — only the status the wake message quotes.
    let exec_text = crate::brain::tools::bash::shell_command_text(command);
    cmd.push_shell_command(shell_arg, &exec_text)
        .current_dir(cwd)
        .env("OPENCRABS_SESSION_ID", session_id.to_string())
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    // The SAME terminal detachment the inline path applies, and load-bearing
    // for cancellation rather than cosmetic: `setsid()` makes the child a
    // session and process-group leader, so the pid recorded on the run is a
    // PGID and one `killpg` reaches the whole tree — including a grandchild
    // that re-parented to init. Without it the recorded pid signals only the
    // shell, which is exactly the miss `kill_process_tree` documents.
    crate::brain::tools::bash::detach_session_pre_exec(&mut cmd);
    cmd
}

/// The two pty masters for one run — `()` where the platform has no pty here.
#[cfg(unix)]
type PtyMasters = (crate::utils::pty::PtyMaster, crate::utils::pty::PtyMaster);
#[cfg(not(unix))]
type PtyMasters = ();

/// Give `cmd` one pty per stream, so the child line-buffers and each line is
/// readable while it runs (#692).
///
/// `None` means "this run stays on the pipes it already had", which is a
/// **degraded** stream rather than a failed command: what a pty buys is
/// liveness, and a run that cannot allocate one must still run and still be
/// captured — just in one burst at exit, as before this feature.
///
/// Must be called BEFORE the spawn. A child's stdio cannot be switched from a
/// pipe to a terminal once the child exists, so a pty installed after the fact
/// would be a pty the command never sees.
#[cfg(unix)]
fn stream_over_pty(cmd: &mut tokio::process::Command) -> Option<PtyMasters> {
    match crate::utils::pty::install_pty(cmd) {
        Ok(pair) => Some(pair),
        Err(e) => {
            tracing::warn!(
                target: "background_task",
                "pty unavailable ({e}); this run streams over pipes, so its output is not live mid-run"
            );
            None
        }
    }
}

#[cfg(not(unix))]
fn stream_over_pty(_cmd: &mut tokio::process::Command) -> Option<PtyMasters> {
    None
}

/// Copy a child's stream to `file` until EOF, honouring `cap`.
///
/// Two rules make this a live capture rather than a buffered one:
///
/// 1. The reader drains CONTINUOUSLY. A reader that stopped at the cap would
///    block the child the moment the pipe filled, turning a size limit into a
///    hang — so past the cap the bytes are read and discarded, and the fact
///    is recorded in the file rather than dropped in silence.
/// 2. Nothing is buffered in memory. The file is the store, so a reader
///    (`task_output`) sees bytes at the moment they are produced instead of
///    whenever the process happens to exit.
fn spawn_stream_reader<R>(
    reader: Option<R>,
    mut file: tokio::fs::File,
    cap: u64,
    marker: std::path::PathBuf,
) -> tokio::task::JoinHandle<()>
where
    R: tokio::io::AsyncRead + Unpin + Send + 'static,
{
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    tokio::spawn(async move {
        let Some(mut reader) = reader else { return };
        let mut buf = vec![0u8; 8192];
        let mut written: u64 = 0;
        let mut truncated = false;
        loop {
            match reader.read(&mut buf).await {
                Ok(0) => break,
                Ok(n) => {
                    let within = cap == 0 || written < cap;
                    if within {
                        if file.write_all(&buf[..n]).await.is_err() {
                            break;
                        }
                        written += n as u64;
                    } else if !truncated {
                        truncated = true;
                        // Two records, one act: the note is IN the stream so a
                        // reader looking at the run's own bytes sees where they
                        // stop, and the marker is a FILE so `task_output` can
                        // report truncation without reading to the cap to find
                        // out. Written once — `truncated` latches — so the file
                        // does not grow with every over-cap write.
                        let note = format!(
                            "\n[output truncated: cap {cap} bytes reached; the run is still \
                             draining, further bytes are not captured]\n"
                        );
                        let _ = file.write_all(note.as_bytes()).await;
                        // The stream this describes is in the marker's own name
                        // (`<id>.out.cap` / `<id>.err.cap`), so the body does not
                        // repeat it: a self-referential path would be the only
                        // thing on the line that a reader did not already know.
                        // The instant is stamped because a record that cannot
                        // date itself cannot say how long a run had been going
                        // when it was cut (#917).
                        let body = TruncationMarker {
                            cap,
                            at: Some(crate::utils::string::utc_timestamp()),
                        }
                        .body();
                        let _ = tokio::fs::write(&marker, body.as_bytes()).await;
                    }
                }
                Err(_) => break,
            }
        }
        let _ = file.flush().await;
    })
}

/// Read a run's capture once its process is gone.
///
/// Bounded on purpose. `Child::wait()` returning means the process exited, but
/// a grandchild that inherited the pipe keeps it open — so waiting on the
/// reader unbounded would hang the caller's turn on exactly the runaway
/// process this feature exists to make visible. The reader is aborted and the
/// file is read instead, which is why the file (not the task's return value) is
/// the store.
async fn collect_capture(
    mut handle: tokio::task::JoinHandle<()>,
    path: &std::path::Path,
) -> Vec<u8> {
    // 500 ms is a flush deadline, not a read deadline: `Child::wait()` returning
    // means the child exited, and the reader then drains whatever is left and
    // hits EOF. A reader still running after that is a grandchild holding the
    // pipe open — the runaway this feature exists to expose — so it is aborted
    // and the file is read directly. The file is the store; the task is only a
    // copier, which is why aborting it cannot lose bytes already written.
    if tokio::time::timeout(std::time::Duration::from_millis(500), &mut handle)
        .await
        .is_err()
    {
        handle.abort();
    }
    tokio::fs::read(path).await.unwrap_or_default()
}

/// Largest chunk one poll of a run's stream reads (#692).
///
/// A safety valve, not a normal path: at a 250 ms poll this is 4 MB/s of
/// sustained output. Reaching it means bytes between polls are passed over, and
/// a match inside them is lost — so the skip is *reported* (`StreamScan::
/// skipped_bytes`) rather than absorbed silently.
const SCAN_CHUNK_CAP: u64 = 1 << 20;

/// How many trailing characters a scan keeps for reporting.
const TAIL_CHARS: usize = 2000;

/// What one incremental scan of a run's stream produced (#692).
#[derive(Default)]
pub(crate) struct StreamScan {
    /// Offset to hand to the next scan: every COMPLETE line has been consumed.
    pub next_offset: u64,
    /// Complete lines matching the caller's pattern, in file order.
    pub matches: Vec<String>,
    /// Tail of the scanned bytes, partial line included, for a status report.
    pub tail: String,
    /// Bytes passed over unscanned because the chunk cap bit.
    pub skipped_bytes: u64,
    /// Why the stream could not be read, when it could not.
    ///
    /// An ABSENT stream is not an error: a run that has not written yet is the
    /// normal case, and the status file tells the two apart. A stream that
    /// exists and cannot be read is a different fact, and rendering it as "no
    /// output yet" is a silent zero — a caller cannot tell it from a quiet run.
    pub io_error: Option<String>,
}

/// Scan a run's stream file for complete lines added since `offset` (#692).
///
/// Incremental on purpose: the stream is append-only, so rescanning from zero
/// every poll would re-read megabytes of a long build to find the same lines it
/// saw last time. `matcher` is `None` for a caller that only wants the tail.
///
/// A line is matched only once it is COMPLETE — terminated by a newline. The
/// trailing partial line stays unconsumed so the next poll sees it whole, which
/// is what makes "a line matched" mean a line and not a fragment of one.
///
/// An ABSENT stream yields an empty scan: a run that has not written yet is the
/// normal case, and the status file tells the two apart. A stream that exists
/// but cannot be READ is reported in `StreamScan::io_error` instead, because
/// "no output yet" and "I could not read the output" are different answers and
/// only one of them means the run is quiet.
pub(crate) async fn scan_stream_from(
    path: &std::path::Path,
    offset: u64,
    matcher: Option<&Regex>,
) -> StreamScan {
    use tokio::io::{AsyncReadExt, AsyncSeekExt};

    let mut scan = StreamScan {
        next_offset: offset,
        ..Default::default()
    };
    let meta = match tokio::fs::metadata(path).await {
        Ok(meta) => meta,
        // Absent is the normal case: nothing has been written yet.
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return scan,
        Err(e) => {
            scan.io_error = Some(format!("stat {}: {e}", path.display()));
            return scan;
        }
    };
    let size = meta.len();
    if size <= offset {
        return scan;
    }
    let mut start = offset;
    if size - offset > SCAN_CHUNK_CAP {
        scan.skipped_bytes = size - offset - SCAN_CHUNK_CAP;
        start = size - SCAN_CHUNK_CAP;
    }
    let len = (size - start) as usize;

    let mut file = match tokio::fs::File::open(path).await {
        Ok(file) => file,
        // The stream can be swept between the stat and the open: that is still
        // the normal "nothing written yet" case, not a read failure.
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return scan,
        Err(e) => {
            scan.io_error = Some(format!("open {}: {e}", path.display()));
            return scan;
        }
    };
    if let Err(e) = file.seek(std::io::SeekFrom::Start(start)).await {
        scan.io_error = Some(format!("seek {}: {e}", path.display()));
        return scan;
    }
    let mut buf = Vec::with_capacity(len.min(SCAN_CHUNK_CAP as usize));
    if let Err(e) = file.take(len as u64).read_to_end(&mut buf).await {
        scan.io_error = Some(format!("read {}: {e}", path.display()));
        return scan;
    }

    let text = String::from_utf8_lossy(&buf);
    scan.tail = tail_chars(&text, TAIL_CHARS);
    // Consume up to and including the last newline; leave any remainder for the
    // next poll so a match is always on a whole line.
    if let Some(idx) = text.rfind('\n') {
        scan.next_offset = start + (idx + 1) as u64;
        if let Some(re) = matcher {
            scan.matches = text[..idx + 1]
                .lines()
                .filter(|line| re.is_match(line))
                .map(str::to_string)
                .collect();
        }
    }
    scan
}

/// The last `n` characters of `s`, on a char boundary.
fn tail_chars(s: &str, n: usize) -> String {
    let total = s.chars().count();
    if total <= n {
        return s.to_string();
    }
    s.chars().skip(total - n).collect()
}

/// The [`CmdResult`] view of a captured run (#692).
///
/// stderr is kept separate on disk because interleaving is lossy and cannot be
/// undone; a consumer wanting the historical merged shape concatenates at read
/// time, which is what this does.
///
/// **This is the only place a [`RunCause::Signalled`] is constructed** (#966),
/// and it is where both attribution fields are stamped. A signal reaching this
/// function came from outside this process, and that is substantiable rather
/// than assumed:
///
/// * the harness has no sender to a detached run's process group at all any
///   more (#1056: the lifetime ceiling that used to signal it is gone, and its
///   deadline now only reports the run);
/// * the other way this process can end a child, tokio's `kill_on_drop`, drops
///   the `Child` with the future, so nobody is left to await it and no cause is
///   recorded at all.
///
/// So `External` here claims exactly what is known: not us. It does NOT claim
/// the sender was the operator, the kernel, or the lane itself — the harness
/// cannot tell those apart (#966).
///
/// `pgid` (#977): the recorded pid of the run, which doubles as the process
/// group because the child was spawned under `setsid`. It is probed
/// ([`probe_group`]) the moment a signal death is observed, so the record
/// carries whether the WORK — not just the shell wrapper — was still alive.
/// A site with no recorded pid passes `None` and the record keeps
/// [`GroupState::Unknown`]: a caller that never looked must not acquire the
/// probe's claim.
///
/// `pub(crate)` so the #964 test can drive a REAL process through the same
/// derivation the completion path uses, rather than hand-writing the result it
/// then asserts on.
pub(crate) fn cmd_result_from(output: &std::process::Output, pgid: Option<u32>) -> CmdResult {
    // A process that exited on its own is `Ordinary` even when it failed: the
    // command's own code IS the cause. Only a signal is a different event, and
    // it is the one `exit_code` used to discard.
    let cause = match exit_signal(&output.status) {
        Some(signal) => RunCause::Signalled {
            signal,
            origin: SignalOrigin::External,
            // The wait observed the wrapper's death; this probe is what says
            // whether the work shared it (#977).
            group: probe_group(pgid),
        },
        None => RunCause::Ordinary,
    };
    CmdResult {
        success: output.status.success(),
        code: exit_code(&output.status),
        cause,
        output: join_streams(&output.stdout, &output.stderr),
    }
}

/// Whether the process group behind a signalled run still held living members
/// when the harness looked (#977).
///
/// A signalled run's direct child is a shell wrapper, and the wait that
/// observed the signal observed THE WRAPPER. By the time this runs the
/// wrapper has already been reaped, so what remains in its group is exactly
/// the question the record has to answer: did the work end with it?
///
/// **This probe is not race-free.** The leader is reaped BEFORE this runs —
/// the wait returned first — so in the microseconds between that reaping and
/// the `/proc` scan (or the `kill(0)`) the kernel may have handed the pgid to
/// an unrelated new process group. A recycled group is indistinguishable from
/// a surviving one, and this function would then report members that are not
/// this run's work. That is the honest bound on the answer: strong evidence
/// that the work survived, never a proof.
///
/// `Some(0)` reads as `None`: pid 0 would name the HARNESS's own group, not
/// the run's, and probing it would report our own process as surviving work.
///
/// `pub(crate)` so the #977 tests can drive it directly — the probe is the
/// claim the rendering rests on, and a probe nobody can exercise is a claim
/// nobody can check.
pub(crate) fn probe_group(pgid: Option<u32>) -> GroupState {
    let Some(pgid) = pgid.filter(|p| *p != 0) else {
        // No pid was recorded (or it was 0, which is ours, not the run's), so
        // nothing was probed. `Unknown`, not `Exited` — an absent probe must
        // not read as a measurement that found nothing.
        return GroupState::Unknown;
    };
    probe_group_on(pgid)
}

/// Linux: walk `/proc` and count the living members of the group.
///
/// Every numeric entry is a pid; its `/proc/<pid>/stat` pgrp field says which
/// group it belongs to. Unreadable entries (a process that exited between the
/// `read_dir` and the read) are skipped — a vanished process is not evidence
/// about the group either way, and the ones that remain are counted.
#[cfg(target_os = "linux")]
fn probe_group_on(pgid: u32) -> GroupState {
    let Ok(entries) = std::fs::read_dir("/proc") else {
        // `/proc` itself is unreadable: this box cannot probe, which is
        // `Unknown` — "nobody could look" — and never `Exited`, which would
        // claim a measurement nobody took.
        return GroupState::Unknown;
    };
    let mut members = 0u32;
    for entry in entries.flatten() {
        // Non-numeric names (net, self, thread-self, ...) are not pids.
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        let Ok(pid) = name.parse::<u32>() else {
            continue;
        };
        let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
            continue;
        };
        // comm (field 2) may contain spaces AND parentheses, so the fields
        // after it are located by splitting after the LAST ')' — a naive
        // whitespace split reads a comm like "cat (x y)" as garbage fields.
        let Some((_, after_comm)) = stat.rsplit_once(')') else {
            continue;
        };
        // After the last ')': state, ppid, pgrp, ... — state is index 0,
        // pgrp is index 2.
        let mut fields = after_comm.split_whitespace();
        let state = fields.next().unwrap_or("");
        let Some(pgrp) = fields.nth(1).and_then(|field| field.parse::<u32>().ok()) else {
            continue;
        };
        // A ZOMBIE IS NOT A LIVING MEMBER (#1173). Its work has ENDED; it is
        // only waiting for a parent to reap it, and `/proc/<pid>/stat` still
        // reports the group it died in. Counting it makes a group whose every
        // process has finished read as `Survived`, which on the shutdown path
        // means the drain's one log line tells an operator "still alive" about
        // work that is already over — and the SIGKILL escalation is aimed at a
        // process that cannot receive it. `Z` is the ordinary zombie; `X`/`x`
        // are the transient dead states. The doc on `GroupState::Survived`
        // promises "at least one member" and `procs` promises "LIVING members
        // found", so this is the contract the field already claimed.
        if matches!(state, "Z" | "X" | "x") {
            continue;
        }
        if pgrp == pgid {
            members += 1;
        }
    }
    if members == 0 {
        GroupState::Exited
    } else {
        GroupState::Survived {
            pgid,
            procs: Some(members),
        }
    }
}

/// Unix but not Linux: `kill(-pgid, 0)` — a zero signal probes reachability
/// without sending anything. `ESRCH` means no such group; any other answer
/// (success, or `EPERM` for a group we may not signal) means the group exists.
/// This platform cannot count members, so `procs` stays `None`.
#[cfg(all(unix, not(target_os = "linux")))]
fn probe_group_on(pgid: u32) -> GroupState {
    // SAFETY: kill(2) with signal 0 — a permission probe, not a signal. The
    // negative pid names the process group.
    let rc = unsafe { libc::kill(-(pgid as libc::pid_t), 0) };
    if rc == -1 && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH) {
        GroupState::Exited
    } else {
        GroupState::Survived { pgid, procs: None }
    }
}

/// No `/proc` and no POSIX group signals: the platform cannot probe at all,
/// so every answer is `Unknown`.
#[cfg(not(unix))]
fn probe_group_on(_pgid: u32) -> GroupState {
    GroupState::Unknown
}

// ── #1173: the shutdown kill ────────────────────────────────────────────────

/// `SIGTERM`, spelled once so the record and the signal cannot disagree.
#[cfg(unix)]
const SIGTERM: i32 = libc::SIGTERM;
#[cfg(not(unix))]
const SIGTERM: i32 = 15;

/// `SIGKILL`, the escalation for a group that ignores SIGTERM.
#[cfg(unix)]
const SIGKILL: i32 = libc::SIGKILL;
#[cfg(not(unix))]
const SIGKILL: i32 = 9;

/// How often the shutdown kill re-probes while waiting for a group to go.
///
/// 25 ms is short enough that a run which exits promptly is recorded as
/// terminated rather than waited out, and long enough that a hundred runs cost
/// 40 `/proc` scans a second rather than thousands.
const SHUTDOWN_POLL: std::time::Duration = std::time::Duration::from_millis(25);

/// One run as the drain saw it: its id, the pid recorded for it, and what the
/// probe said about its group.
///
/// The probe result is carried IN rather than taken by [`kill_plan`], which is
/// what makes the planner pure: it decides from a snapshot and touches no
/// process, so its cases run without spawning anything.
pub(crate) type ProbedRun = (String, Option<u32>, GroupState);

/// One step the shutdown kill will take for one run (#1173).
///
/// The three kinds are the whole decision, and keeping them distinct is the
/// point: "we never had a pid" is not "it was already gone", and neither is
/// "we signalled it".
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KillStep {
    /// No usable pid was recorded, so nothing can be signalled. The run is
    /// counted, never claimed as killed — an absent handle must not read as a
    /// successful one.
    Unsignalled {
        /// The run this step is about.
        id: String,
    },
    /// The probe found the group already empty: the work ended on its own, and
    /// a signal would be a fiction. Nothing is sent.
    AlreadyExited {
        /// The run this step is about.
        id: String,
    },
    /// Send `SIGTERM` to the process group. The recorded pid IS the pgid —
    /// the child was spawned under `setsid` — so the group form reaches the
    /// whole tree, including a descendant that re-parented to init.
    Terminate {
        /// The run this step is about.
        id: String,
        /// The process group to signal.
        pgid: u32,
    },
    /// Escalate to `SIGKILL`: the group was still standing when the grace
    /// expired. Planned up front beside its [`KillStep::Terminate`] so the
    /// escalation is visible in the plan, and honoured at runtime only against
    /// a FRESH probe — a group that exited during the grace is never killed.
    Kill {
        /// The run this step is about.
        id: String,
        /// The process group to signal.
        pgid: u32,
    },
}

/// Decide what the shutdown kill will do, from a roster snapshot (#1173).
///
/// Pure: no I/O, no clock, no process. That is what lets the three cases —
/// no pid, already exited, SIGTERM-ignoring — be pinned without spawning
/// anything, which matters because the runtime path needs a real process tree
/// to exercise and the decision is where the mistakes live.
///
/// A surviving group is planned TWICE, `Terminate` then `Kill`, in that order:
/// the first pass asks, the second (honoured only if a re-probe still finds
/// the group) insists.
pub(crate) fn kill_plan(runs: &[ProbedRun]) -> Vec<KillStep> {
    let mut plan = Vec::with_capacity(runs.len() * 2);
    for (id, pid, state) in runs {
        let Some(pgid) = pid.filter(|p| *p != 0) else {
            plan.push(KillStep::Unsignalled { id: id.clone() });
            continue;
        };
        match state {
            GroupState::Exited => plan.push(KillStep::AlreadyExited { id: id.clone() }),
            // `Unknown` is NOT `Exited`: the platform could not look, so the
            // group may well be alive. Signalling it is the safe direction —
            // a SIGTERM to a group that is already gone is a no-op, and the
            // alternative leaves work running that we own.
            GroupState::Survived { .. } | GroupState::Unknown => {
                plan.push(KillStep::Terminate {
                    id: id.clone(),
                    pgid,
                });
                plan.push(KillStep::Kill {
                    id: id.clone(),
                    pgid,
                });
            }
        }
    }
    plan
}

/// What the shutdown kill found and did (#1173).
///
/// Every field is exact, and `survived` is the one an operator must see: it
/// counts groups still holding members AFTER the escalation, i.e. work this
/// process is about to exit behind.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct KillOutcome {
    /// Runs on the roster when the kill began.
    pub live: usize,
    /// Groups that ended after `SIGTERM`.
    pub terminated: usize,
    /// Groups that needed `SIGKILL`.
    pub killed: usize,
    /// Groups still holding members after the escalation.
    pub survived: usize,
    /// Runs with no recorded pid, which could not be signalled at all.
    pub unsignalled: usize,
    /// Runs whose group had already gone when it was probed.
    pub already_exited: usize,
}

/// Send `signal` to a process group, reporting whether it was delivered.
///
/// `false` means the group no longer exists (`ESRCH`) — the outcome the caller
/// wanted anyway, and never an error. Any other failure (`EPERM` on a group we
/// may not signal, most likely) is also `false`: the group is still there, and
/// the caller's final probe will say so, which is the honest record.
#[cfg(unix)]
fn signal_group(pgid: u32, signal: i32) -> bool {
    // SAFETY: kill(2) with a negative pid names the process group; it touches
    // no memory this program owns.
    unsafe { libc::kill(-(pgid as libc::pid_t), signal) == 0 }
}

/// No POSIX process groups on this platform: nothing can be signalled, so the
/// kill reports every group as undelivered and the record keeps the truth that
/// no signal was sent.
#[cfg(not(unix))]
fn signal_group(_pgid: u32, _signal: i32) -> bool {
    false
}

/// What a run's captures hold right now, for the terminal record (#1173).
///
/// The record's `output_bytes` is the only size the completion path reports,
/// and the drain writes that record before the process exits — so it reads the
/// files rather than reporting `0`, which would claim the run produced nothing
/// when it may have produced megabytes. A missing file reads as empty: the run
/// was signalled before it wrote anything, which is a real state.
fn capture_snapshot(id: &str) -> String {
    use crate::brain::agent::service::work_status::command_output_path;
    let mut out = String::new();
    for stderr in [false, true] {
        if let Ok(bytes) = std::fs::read(command_output_path(id, stderr)) {
            if bytes.is_empty() {
                continue;
            }
            if !out.is_empty() {
                out.push('\n');
            }
            out.push_str(&String::from_utf8_lossy(&bytes));
        }
    }
    out
}

/// Join a run's two captures into one body: stdout first, stderr appended only
/// when it carries anything.
///
/// One caller, [`cmd_result_from`], so the merged shape a completion reports
/// is decided here and nowhere else. (The ceiling kill that used to share this
/// path is gone — #1056: a run past its deadline is reported, never stopped.)
fn join_streams(stdout: &[u8], stderr: &[u8]) -> String {
    let mut combined = String::from_utf8_lossy(stdout).into_owned();
    let err = String::from_utf8_lossy(stderr);
    if !err.trim().is_empty() {
        if !combined.is_empty() {
            combined.push('\n');
        }
        combined.push_str(&err);
    }
    combined
}

/// The exit code to record for a finished process (#692).
///
/// `ExitStatus::code()` is `None` for a process killed by a signal, and
/// reporting `-1` there would read as an ordinary error — indistinguishable
/// from the command failing on its own. A cancelled run is a different event
/// from a failing one, so it is encoded the way every shell encodes it:
/// `128 + signal`. SIGTERM therefore records `143`, SIGKILL `137`.
fn exit_code(status: &std::process::ExitStatus) -> i32 {
    if let Some(code) = status.code() {
        return code;
    }
    if let Some(signal) = exit_signal(status) {
        return 128 + signal;
    }
    -1
}

/// The signal that ended a process, when one did (#786).
///
/// Split out of [`exit_code`], which reads this and then folds it into
/// `128 + signal` — a lossy encoding that made a stopped run, an OOM kill and
/// a literal `exit 137` indistinguishable. The signal is the discriminator, so
/// it is now kept.
#[cfg(unix)]
fn exit_signal(status: &std::process::ExitStatus) -> Option<i32> {
    use std::os::unix::process::ExitStatusExt as _;
    status.signal()
}

#[cfg(not(unix))]
fn exit_signal(_status: &std::process::ExitStatus) -> Option<i32> {
    None
}

/// Write a run's terminal status, best-effort.
fn write_finish(
    id: &str,
    session_id: &Uuid,
    label: &str,
    command: &str,
    elapsed_secs: f32,
    result: &CmdResult,
) {
    if let Err(e) = WorkStatus::finish_command(
        id,
        &session_id.to_string(),
        label,
        command,
        CommandExit {
            success: result.success,
            code: result.code,
            cause: result.cause,
            elapsed_secs,
            output_bytes: result.output.len(),
        },
    ) {
        tracing::warn!(
            target: "background_task",
            "Could not write run status for {id}: {e}"
        );
    }
    // #787: the same transition, written to the DB row as well. This is the one
    // place every terminal transition passes through, so the row cannot be left
    // describing the spawn.
    write_outcome_row(id, result);
    // #964: the run's own `background_tasks` row is stamped beside this, not
    // here — only a HANDED-OVER run keeps that row, and the caller that knows
    // it was handed over (`continue_detached`) is the one that writes it.
}

/// Write a detached run's REAL outcome onto its `tool_executions` row (#787).
///
/// The row is inserted when the tool call returns — i.e. when the run was only
/// SPAWNED — with no exit code and `status = 'success'` (the spawn did succeed).
/// Without this writeback every detached run stays recorded as a successful
/// `bash` call forever, whatever it went on to do: a build that failed, a run
/// something signalled from outside, and one that finished cleanly all looked
/// identical.
///
/// The insert is itself spawned and can land AFTER this point — a `true`
/// command finishes in milliseconds — so a zero-row UPDATE is retried rather
/// than read as absent. Nothing is inserted here: the completion site knows
/// none of the row's NOT NULL columns (`message_id`, `arguments`,
/// `created_at`), and inventing them would be a worse record than none.
fn write_outcome_row(id: &str, result: &CmdResult) {
    let Some(pool) = crate::db::global_pool().cloned() else {
        return;
    };
    let repo = crate::db::repository::ToolExecutionRepository::new(pool);
    let id = id.to_string();
    let exit_code = Some(result.code);
    let status = crate::db::repository::tool_outcome_status(result.success, exit_code).to_string();
    tokio::spawn(async move {
        // 200 ms, 400 ms, then 800 ms x4 — ~3.8 s in total: far longer than the
        // insert needs, short enough to stay inside a turn.
        for attempt in 0..6u32 {
            match repo.update_outcome(&id, exit_code, &status).await {
                Ok(n) if n > 0 => return,
                Ok(_) => {}
                Err(e) => {
                    tracing::error!(
                        target: "background_task",
                        "Failed to record run '{id}' outcome: {e:#}"
                    );
                    return;
                }
            }
            tokio::time::sleep(std::time::Duration::from_millis(
                200 * 2u64.pow(attempt.min(2)),
            ))
            .await;
        }
        tracing::warn!(
            target: "background_task",
            "Run '{id}' finished but no tool_executions row accepted its outcome — \
             the status file remains the record"
        );
    });
}

/// The outcome a completed detached run records on its `background_tasks` row
/// (#964).
///
/// Pure derivation, so the mapping from a run's result to the row's five
/// columns can be pinned without a database: the row's `exit_code` is the
/// COMMAND's own code, and it is `NULL` whenever `code` carries a harness
/// number instead — a signalled death, a stop recorded as a `Ceiling` by an
/// older build, or a child that was never awaited. Recording `137` there as an
/// exit code would be the #938 lie in a new column.
///
/// Both capture paths are derived from the run id through the same resolver
/// every writer persists through, so the row locates the output even when the
/// status JSON is gone.
///
/// #977: within `Signalled` the group probe decides the word. A surviving
/// group means the wait only reaped the shell wrapper and the work may still
/// be running, so the row reads `stopped` — a terminal `killed` on it would
/// claim an ending nobody observed. A probed-empty group (or an unprobed
/// `Unknown`) keeps `killed`, which is what those records always meant.
pub(crate) fn task_outcome_record(
    id: &str,
    result: &CmdResult,
) -> crate::db::BackgroundTaskOutcome {
    use crate::brain::agent::service::work_status::RunCause;

    let exit_code = match result.cause {
        RunCause::Ordinary => Some(result.code as i64),
        _ => None,
    };
    // #966: a signalled death and a recorded `Ceiling` stop are NOT the command
    // failing — something stopped it. Recording them as `failed` would put the
    // exact misreading #966 exists to remove into a durable column, so they get
    // their own label. `NotAwaited` keeps `failed`: nothing ran, and the row
    // must not read as a completed success.
    //
    // #1056: nothing in this build produces `Ceiling` — the deadline only
    // reports a run — but a row stored by an older build still carries it, so
    // the arm stays and keeps its word.
    //
    // #977 splits the signalled arm on the group probe: members still in the
    // group at probe time mean the work did NOT end with the wrapper.
    let status = match result.cause {
        RunCause::Ceiling { .. } => "killed",
        RunCause::Signalled {
            group: GroupState::Survived { .. },
            ..
        } => "stopped",
        RunCause::Signalled { .. } => "killed",
        RunCause::Ordinary | RunCause::NotAwaited => {
            if result.success {
                "success"
            } else {
                "failed"
            }
        }
    };
    crate::db::BackgroundTaskOutcome {
        status: Some(status.to_string()),
        exit_code,
        // Stamped by the store (`strftime('%s','now')`) at the write, so a
        // caller with a skewed clock cannot backdate the transition.
        completed_at: None,
        stdout_path: Some(
            crate::brain::agent::service::work_status::command_output_path(id, false)
                .display()
                .to_string(),
        ),
        stderr_path: Some(
            crate::brain::agent::service::work_status::command_output_path(id, true)
                .display()
                .to_string(),
        ),
    }
}

/// Stamp a finished detached run's outcome onto its row and KEEP the row
/// (#964).
///
/// Replaces the DELETE the detached completion path used to do. The row is the
/// one record that names the run; deleting it at the moment it acquired an
/// answer left only the status JSON, whose file name a reader had to already
/// know. A zero-row update is warned about but never fatal: the status file is
/// still a record, and a completion must not fail because bookkeeping lost a
/// race with a startup clear.
///
/// Only the DETACHED path keeps its row. An inline run (finished inside its
/// grace window) was never a background task in the durable sense — it is
/// already recorded in `tool_executions`, and keeping a row for every bash call
/// would turn this restart-accounting table into an execution log.
async fn finish_task_row(id: &str, label: &str, result: &CmdResult) {
    let Some(repo) = task_repo() else {
        return;
    };
    let Ok(run_uuid) = Uuid::parse_str(id) else {
        tracing::warn!(
            target: "background_task",
            "Run '{label}' finished with an id that is not a uuid; its row keeps no outcome: {id}"
        );
        return;
    };
    match repo.finish(run_uuid, task_outcome_record(id, result)).await {
        Ok(0) => tracing::warn!(
            target: "background_task",
            "Run '{label}' finished but its background_tasks row was already gone; \
             the status file remains the record"
        ),
        Ok(_) => {}
        Err(e) => tracing::error!(
            target: "background_task",
            "Failed to record background run '{label}' outcome on its row: {e:#}"
        ),
    }
}

/// Drop an INLINE run's restart-accounting row, loud on failure.
///
/// The row existed so a crash mid-call could be reported at the next boot; the
/// call finished inside its grace window, so there is nothing left to account
/// for. Unlike the detached path (#964) this row is not kept: an inline run is
/// already recorded in `tool_executions`, and one row per bash call would turn
/// this restart-accounting table into an execution log.
async fn clear_row(run_uuid: Uuid, label: &str) {
    if let Some(repo) = task_repo()
        && let Err(e) = repo.clear(run_uuid).await
    {
        // A stale row makes the NEXT startup report a phantom interruption, so
        // this must be visible even though the command itself succeeded.
        tracing::error!(
            target: "background_task",
            "Failed to clear background run '{label}' after completion: {e:#}"
        );
    }
}

/// How often the wake watcher polls a detached run's streams (#692).
///
/// 250 ms is the same cadence `await` polls at, so a wake and a wait
/// watching the same run see a line at the same moment. Faster would burn CPU
/// re-statting a file that a build writes in bursts; slower would let a
/// prompt-worthy line sit unread long enough for the agent to have moved on.
const WAKE_POLL_INTERVAL: std::time::Duration = std::time::Duration::from_millis(250);

/// Watch a detached run's streams and wake its session on a matching line (#692).
///
/// Reads the stream FILES the capture readers are filling, never the child's
/// pipes: the watcher therefore holds no handle on the process and can be
/// aborted at any instant without disturbing it. It loops until its caller
/// aborts it — the run's own exit is the only stop signal that matters, and a
/// wake arriving after the completion would be noise the completion already
/// covers.
async fn watch_for_wake(id: String, session_id: Uuid, label: String, spec: WakeSpec) {
    let out_path = crate::brain::agent::service::work_status::command_output_path(&id, false);
    let err_path = crate::brain::agent::service::work_status::command_output_path(&id, true);
    let mut out_offset = 0u64;
    let mut err_offset = 0u64;
    // Measured from the wake that FIRED, not from the last match (#692): a run
    // that keeps matching must not postpone its own wake indefinitely, which is
    // what resetting on every match would do.
    let mut last_wake: Option<std::time::Instant> = None;
    let debounce = std::time::Duration::from_secs(spec.debounce_secs);
    loop {
        tokio::time::sleep(WAKE_POLL_INTERVAL).await;
        for (path, offset, is_err) in [
            (&out_path, &mut out_offset, false),
            (&err_path, &mut err_offset, true),
        ] {
            let scan = scan_stream_from(path, *offset, Some(&spec.pattern)).await;
            *offset = scan.next_offset;
            if scan.matches.is_empty() {
                continue;
            }
            let now = std::time::Instant::now();
            let within_debounce = last_wake
                .map(|fired| now.duration_since(fired) < debounce)
                .unwrap_or(false);
            if within_debounce {
                tracing::debug!(
                    target: "background_task",
                    "Wake for run {id} suppressed: {} matching line(s) inside the {}s \
                     debounce window since the last wake",
                    scan.matches.len(),
                    spec.debounce_secs
                );
                continue;
            }
            last_wake = Some(now);
            deliver_wake(session_id, &label, &id, &spec.reason, &scan.matches, is_err);
        }
    }
}

/// Deliver a `wake_on_output` match into the run's originating session (#692).
///
/// Same route as a completion, for the same reasons: one gated `deliver_to_session`
/// (fork #19) resolving the owner by SESSION, `interrupt=true` because this is
/// the origin's own awaited work (fork #13) — the agent asked to be told, so
/// parking it behind a turn boundary would defeat the request. The debounce in
/// [`watch_for_wake`], not this gate, is what bounds the rate.
fn deliver_wake(
    session_id: Uuid,
    label: &str,
    id: &str,
    reason: &str,
    matched: &[String],
    is_err: bool,
) {
    let msg = wake_message(label, id, reason, matched, is_err);
    match super::session_routes::deliver_to_session(session_id, msg, true) {
        super::session_routes::Delivery::Redirected { to } => tracing::info!(
            target: "background_task",
            "Wake for run {id} was redirected to session {to}, which now owns its channel"
        ),
        super::session_routes::Delivery::Parked => tracing::info!(
            target: "background_task",
            "Wake for run {id} is parked until its channel claims the session"
        ),
        super::session_routes::Delivery::NoRoute => tracing::warn!(
            target: "background_task",
            "Wake for run {id} had nowhere to go; the session will not hear about it"
        ),
        super::session_routes::Delivery::RefusedInFlight { .. } => tracing::warn!(
            target: "background_task",
            "Wake for run {id} was refused by the mid-turn gate despite interrupt=true"
        ),
        // Went out. Nothing to say, exactly as in `deliver_completion`.
        super::session_routes::Delivery::Delivered => {}
    }
}

/// The message a `wake_on_output` match delivers into its session (#692).
///
/// It must NOT read like a completion. The run is still going, and an agent
/// that mistook this for a result would stop watching the thing it asked to be
/// told about — so the text says so outright, and names the two verbs that
/// continue watching it.
pub(crate) fn wake_message(
    label: &str,
    id: &str,
    reason: &str,
    matched: &[String],
    is_err: bool,
) -> QueuedUserMessage {
    let stream = if is_err { "stderr" } else { "stdout" };
    // Bounded: a pattern matching a chatty line yields hundreds of matches in
    // one poll, and the point of the wake is to say "this happened", not to
    // reproduce the run's output.
    let shown = tail_lines(&matched.join("\n"), 10);
    let context = format!(
        "[System: the background task you started printed a line you asked to be told about.\n\
         Task: {label}\n\
         Run: {id}\n\
         Why you asked: {reason}\n\
         Matched on {stream}:\n{shown}\n\n\
         The task is STILL RUNNING — this is not its result. Read more with \
         task_output (run {id}), or wait on it with await. Do not re-run the command.]"
    );
    let display = format!("👀 {label}: output matched");
    let mut msg = QueuedUserMessage::system(context, display);
    // No `bg_meta`: the receipt card renders a FINISHED run (exit code, final
    // tail), and this run has neither. `BackgroundTask` + no meta is the shape
    // the echo already handles — it titles the bubble from `display_text`,
    // which is why that line names the event rather than the task.
    msg.origin = PushOrigin::BackgroundTask;
    msg
}

/// Deliver a run's completion into its originating session.
///
/// The ONE gated route (fork #19): the same `deliver_to_session` that sub-agent
/// completions and the `session_notify` tool use, so channel ownership,
/// mid-turn and redirect decisions live in exactly one place instead of being
/// re-derived per surface. Resolves the owner by SESSION, never by whichever
/// service executed the command — a channel session driven from the TUI runs on
/// the TUI's service, and a direct resolve would answer into the TUI and leave
/// the channel that asked waiting on a reply that never comes (#940).
///
/// `interrupt=true`: a completion is the origin's own awaited work, exactly like
/// a sub-agent's; it must reach it even mid-turn (fork #13).
///
/// `out`/`err` are the run's two capture files (#935). They travel as
/// parameters rather than on `CmdResult` because they are properties of the RUN,
/// not of its outcome: the same result can be rendered from a live run's files
/// or from a hook that has none. Passing them keeps the fabrication out — a
/// result with invented paths would state byte counts nobody measured.
#[allow(clippy::too_many_arguments)]
fn deliver_completion(
    id: &str,
    session_id: Uuid,
    label: &str,
    command: &str,
    result: &CmdResult,
    out: &Path,
    err: &Path,
    elapsed_secs: f32,
) {
    let msg = completion_message(id, label, command, result, out, err, elapsed_secs);
    match super::session_routes::deliver_to_session(session_id, msg, true) {
        super::session_routes::Delivery::Redirected { to } => {
            tracing::info!(
                target: "background_task",
                "Run '{label}' completion for session {session_id} was redirected to \
                 session {to}, which now owns its channel"
            );
        }
        super::session_routes::Delivery::Parked => {
            tracing::info!(
                target: "background_task",
                "Run '{label}' completion for session {session_id} is parked until its \
                 channel claims the session"
            );
        }
        super::session_routes::Delivery::NoRoute => {
            tracing::warn!(
                target: "background_task",
                "Run '{label}' completion for session {session_id} had nowhere to go; the \
                 session will not hear about it"
            );
        }
        super::session_routes::Delivery::RefusedInFlight { .. } => {
            // Unreachable by construction: interrupt=true is passed above, so
            // the fork #13 gate cannot refuse. Kept explicit so a future change
            // to the flag cannot drop the outcome silently (port seam:
            // upstream's match has no catch-all).
            tracing::warn!(
                target: "background_task",
                "Run '{label}' completion for session {session_id} was refused by the \
                 mid-turn gate despite interrupt=true"
            );
        }
        super::session_routes::Delivery::Delivered => {}
    }
}

/// Await a handed-over run, then report it (#692).
///
/// Owns the `Child` for the whole run, which is what keeps `kill_on_drop` from
/// firing the moment the caller's turn ends.
#[allow(clippy::too_many_arguments)]
async fn continue_detached(
    this: std::sync::Arc<BackgroundTaskManager>,
    id: String,
    session_id: Uuid,
    label: String,
    command: String,
    started: std::time::Instant,
    mut child: tokio::process::Child,
    out_reader: tokio::task::JoinHandle<()>,
    err_reader: tokio::task::JoinHandle<()>,
    wake: Option<WakeSpec>,
    hook: Option<CompletionHook>,
) {
    let out_path = crate::brain::agent::service::work_status::command_output_path(&id, false);
    let err_path = crate::brain::agent::service::work_status::command_output_path(&id, true);
    // The wake watcher (#692) reads the same stream FILES the readers above are
    // filling, so it holds nothing the process owns and can be aborted without
    // disturbing the run. Started here rather than inside `run_reserved` because
    // a run that finishes inside its grace window never reaches this function:
    // it has already reported itself, and a watch on it would be a watch on a
    // run that no longer exists.
    let wake_task = wake.map(|spec| {
        let wake_id = id.clone();
        let wake_label = label.clone();
        tokio::spawn(async move { watch_for_wake(wake_id, session_id, wake_label, spec).await })
    });
    // The deadline (#1056) SPEAKS — it does not kill. Armed here, where both
    // the `Child` and its pgid are in hand: at `agent.run_notice_secs` it tells
    // the session the run is still going, names the exact stop command, and
    // leaves the run untouched. Aborted at the end of this function when the
    // run finishes first, so a run that completes inside the deadline is
    // silent. A command that is still writing output is working, and its own
    // capture file is the progress surface the agent already has.
    let pid = child.id();
    let notice_task = arm_run_notice(
        id.clone(),
        label.clone(),
        session_id,
        started,
        pid,
        out_path.clone(),
        err_path.clone(),
    );
    let result = match child.wait().await {
        Ok(status) => {
            let stdout = collect_capture(out_reader, &out_path).await;
            let stderr = collect_capture(err_reader, &err_path).await;
            let mut result = cmd_result_from(
                &std::process::Output {
                    status,
                    stdout,
                    stderr,
                },
                // The pid doubles as the pgid (`setsid` spawn), so the probe
                // has a real group to look at (#977).
                pid,
            );
            // #1173: this run's record has TWO writers. The shutdown kill
            // stamps the terminal record itself, because this task may never be
            // polled again before the process exits — and when it IS polled, the
            // wait sees a SIGTERM this process sent and would derive
            // `External` from it, which is the opposite claim. So the claim is
            // read back (live marker first, then the record the drain already
            // wrote) and the cause re-derived from it: two writers that agree,
            // instead of two that race.
            if let Some(signal) = this.restart_signal(&id) {
                result.cause = RunCause::Signalled {
                    signal,
                    origin: SignalOrigin::Restart,
                    group: probe_group(pid),
                };
                result.code = 128 + signal;
                result.success = false;
            }
            result
        }
        Err(e) => {
            // Distinct from a command that ran and failed: nothing executed at
            // all, so the exit code below is not one the command produced.
            tracing::error!(
                target: "background_task",
                "Detached run '{label}' could not be awaited: {e}"
            );
            CmdResult {
                success: false,
                code: -1,
                // Nothing ran, so this code is the harness's, not the
                // command's — the caller must be able to tell that apart from a
                // command that genuinely failed (#786).
                cause: RunCause::NotAwaited,
                output: format!("failed to await: {e}"),
            }
        }
    };
    // The deadline notice dies the moment the process does — here, before any
    // reporting work runs. Aborting at the END of this function instead would
    // leave a window: `finish_task_row` is an await, so a run finishing a
    // millisecond inside its deadline could still have the notice fire while
    // the completion was being written, and the session would be told "still
    // running" about a run whose result it had already been handed. A notice
    // that already fired is unaffected: abort on a finished task is a no-op.
    if let Some(task) = notice_task {
        task.abort();
    }
    // Capture ONCE: the log line, the status file and the receipt payload (#15)
    // must all report the same runtime.
    let elapsed_secs = started.elapsed().as_secs_f32();
    tracing::info!(
        target: "background_task",
        "Run '{label}' for session {session_id} finished (success={}, exit={}, elapsed={:.1}s)",
        result.success,
        result.code,
        elapsed_secs
    );
    write_finish(&id, &session_id, &label, &command, elapsed_secs, &result);
    // #964: the row SURVIVES this run — stamped with its outcome and both
    // capture paths instead of being deleted. The status JSON above and this
    // row are written from the same `result`, so they cannot disagree.
    finish_task_row(&id, &label, &result).await;
    // Clear the indicator BEFORE delivering, not after: the work is over the
    // moment the process exits, so a badge that outlived it would show the
    // agent reporting a finished task as still running.
    this.finish_run(&id);
    if let Some(hook) = hook {
        // A hook replaces the generic delivery entirely (#1748): the rebuild
        // exec-replaces the process on success, so an in-memory enqueue would
        // be orphaned mid-flight. The hook delivers its own outcome text
        // through the routes it needs.
        //
        // No early return: the wake watcher below must still be stopped, or a
        // finished run would leave a watcher observing a terminal stream.
        hook(HookContext {
            result,
            elapsed_secs,
        })
        .await;
    } else {
        // `out_path`/`err_path` are this run's real capture files — the same
        // two the readers above have been filling, so the byte counts the
        // completion states (#935) are measured on the bytes this run wrote.
        deliver_completion(
            &id,
            session_id,
            &label,
            &command,
            &result,
            &out_path,
            &err_path,
            elapsed_secs,
        );
    }
    // The run is over, so its watcher has nothing left to report. Aborted
    // rather than left to observe a terminal stream: a wake that arrived after
    // this completion would tell the agent to keep watching work that is
    // already finished, which is worse than no wake at all.
    if let Some(task) = wake_task {
        task.abort();
    }
}

/// The background-task repository, when a pool exists.
///
/// Resolved per call through the global pool rather than threaded through the
/// manager, because `spawn_command` is reached from the bash tool which has no
/// pool in its context. `None` before the DB is initialized (early startup,
/// tests), which simply means restart accounting is skipped.
pub(super) fn task_repo() -> Option<crate::db::BackgroundTaskRepository> {
    crate::db::global_pool().map(|p| crate::db::BackgroundTaskRepository::new(p.clone()))
}

/// A short human label for a command (first meaningful token sequence), for the
/// "running in the background" acknowledgement and the completion tag.
pub(crate) fn short_label(command: &str) -> String {
    let after_cd = crate::utils::command_label::command_label(command);
    let label: String = after_cd.chars().take(60).collect();
    if after_cd.chars().count() > 60 {
        format!("{label}…")
    } else {
        label
    }
}

/// The mirror row's label for a claude-cli background task (#1776 seam 2):
/// the source tag plus the CLI's own task id, so a surface can tell a
/// mirrored CLI task from a spawned command at a glance and the removal
/// side can key on the identical string.
pub(crate) fn claude_task_label(task_id: &str) -> String {
    format!("claude-cli {task_id}")
}

/// Per-turn marker set for claude-cli background tasks (#1776 seam 3):
/// `(session_id, task_id)` pairs started during the CURRENT turn. Cleared at
/// `run_tool_loop_inner` entry, so a notification for a task absent from the
/// set is a post-exit survivor and must be delivered synthetically, while a
/// task present stays silent (claude sees those natively mid-turn).
pub(crate) type ClaudeTurnTasks = std::collections::HashSet<(Uuid, String)>;

/// The seam-3 discriminator (#1776): a notification whose task was NOT
/// started during this turn is a post-exit survivor — the turn (and its
/// claude process) that spawned the task already ended, so nobody but this
/// synthetic delivery will carry the result to the user.
pub(crate) fn claude_needs_survival_delivery(
    turn_started: &ClaudeTurnTasks,
    session_id: Uuid,
    task_id: &str,
) -> bool {
    !turn_started.contains(&(session_id, task_id.to_string()))
}

/// The synthetic completion message for a post-exit claude task
/// notification (#1776 seam 3). Mechanical context only: the summary text is
/// the CLI's own, never model-judged. No `BgTaskMeta`: there is no
/// `CmdResult` for a task we never spawned, and a fabricated duration would
/// lie on the receipt card — the echo falls back to the display line.
pub(crate) fn claude_completion_message(
    task_id: &str,
    status: &str,
    summary: Option<&str>,
) -> QueuedUserMessage {
    let label = claude_task_label(task_id);
    let context = format!(
        "[System: a background claude task reported completion after the turn \
         that started it already ended.\n\
         Task: {label}\n\
         Status: {status}\n\
         Summary: {}\n\n\
         Deliver this result to the user and continue anything that was \
         waiting on it. Do not re-run the task.]",
        summary.unwrap_or("(no summary provided)"),
    );
    // #811: same headline shape as the command path. The claude path has no
    // duration to carry (the status arrives with no elapsed), so the icon and
    // the label are the whole line.
    let icon = if status == "completed" {
        "\u{2705}"
    } else {
        "\u{274c}"
    };
    let display = format!("{icon} {label}");
    let mut msg = QueuedUserMessage::system(context, display);
    // #1221: marks this delivery for the Telegram collapsible echo bubble.
    msg.origin = PushOrigin::BackgroundTask;
    msg
}

/// Keep only the last `n` lines of `text`.
pub(crate) fn tail_lines(text: &str, n: usize) -> String {
    let lines: Vec<&str> = text.lines().collect();
    let start = lines.len().saturating_sub(n);
    lines[start..].join("\n")
}

/// The message a detached run sends its session when it outlives the deadline
/// (#1056).
///
/// This REPLACES the hard ceiling. A run that reaches `agent.run_notice_secs`
/// is not killed — the session is told the run is still going, given the
/// evidence (elapsed, both capture paths, the tail) and handed the exact
/// command that would stop it. Stopping a run stays a decision made by the
/// agent or the operator; the old design made it a timer, so a legitimate
/// four-hour build died at the hour mark with nobody asked.
///
/// Pure on purpose: the text IS the contract — the pgid, the capture paths and
/// the literal stop command are what make the notice actionable rather than an
/// alarm — so it is testable without a session route.
///
/// `capture_line` is called with an empty command: this surface does not claim
/// pipeline-stage attribution, and a wrong stage note would be a measurement
/// nobody took.
pub(crate) fn run_notice_message(
    id: &str,
    label: &str,
    elapsed_secs: f32,
    pid: Option<u32>,
    out: &Path,
    err: &Path,
    tail: &str,
) -> QueuedUserMessage {
    // A run whose pid could not be read still gets a notice: "still running,
    // and here is where its output is" is useful without a pgid. The stop
    // command then names a placeholder rather than a number nobody has.
    let pgid = pid.map(|p| p.to_string());
    let stop = match &pgid {
        Some(p) => format!("kill -TERM -- -{p}"),
        None => "kill -TERM -- -<pgid> (pgid unknown — `tasks_list` carries it)".to_string(),
    };
    let elapsed = format_elapsed(elapsed_secs);
    let capture = capture_line(out, err, true, "");

    let mut body = format!(
        "Detached run {id} [{label}] has been running for {elapsed}. \
         NOTHING WAS KILLED — it is still running, and it will report its own \
         completion as usual.\n\
         \n\
         {capture}\n"
    );
    if !tail.trim().is_empty() {
        body.push_str(&format!("\nLast 20 lines so far:\n{tail}\n"));
    }
    body.push_str(&format!(
        "\nIf it should stop, the command is `{stop}`. Stop it only if the work is not \
         worth waiting for: a run that is still writing output is working, and \
         `task_output` is its live progress surface — this notice is a deadline, not a \
         hang detector.\n"
    ));

    let mut msg = QueuedUserMessage::system(
        format!("[System: run notice] {body}"),
        format!("\u{23f1}\u{fe0f} {id} [{label}] still running for {elapsed}"),
    );
    // #1221: the same collapsible echo bubble a completion uses.
    msg.origin = PushOrigin::BackgroundTask;
    msg
}

/// Arm the deadline notice for one detached run (#1056).
///
/// Returns the task so the caller can abort it the moment the run finishes: a
/// run that completes inside its deadline must produce NO notice, which is the
/// whole difference between "you have not heard from it" and "it is over".
/// `run_notice_secs == 0` arms nothing at all rather than arming a task that
/// wakes to do nothing.
fn arm_run_notice(
    id: String,
    label: String,
    session_id: Uuid,
    started: std::time::Instant,
    pid: Option<u32>,
    out_path: PathBuf,
    err_path: PathBuf,
) -> Option<tokio::task::JoinHandle<()>> {
    let delay = notice_deadline(crate::config::Config::current().agent.run_notice_secs)?;
    Some(arm_run_notice_for(
        id, label, session_id, started, pid, out_path, err_path, delay,
    ))
}

/// The deadline for one notice, or `None` when the knob is off (#1056).
///
/// Pure and separate from [`arm_run_notice`] because the off switch is the one
/// branch that must not be tested by mutating the process-wide config mirror:
/// every other test in the binary reads it, and `0` there would disarm the
/// notice for all of them. The `?` above is the whole production meaning —
/// `0` arms nothing, rather than arming a task that sleeps zero and then wakes
/// to report a run the moment it starts.
pub(crate) fn notice_deadline(secs: u64) -> Option<std::time::Duration> {
    if secs == 0 {
        return None;
    }
    Some(std::time::Duration::from_secs(secs))
}

/// The notice task itself, with the deadline as a parameter (#1056).
///
/// Split out from [`arm_run_notice`] for one reason: the tests below must fire
/// the deadline in milliseconds without mutating the process-wide config
/// mirror, which every other test in the binary reads. The production entry
/// point is still the one above — it is the only caller that reads the knob.
#[allow(clippy::too_many_arguments)]
pub(crate) fn arm_run_notice_for(
    id: String,
    label: String,
    session_id: Uuid,
    started: std::time::Instant,
    pid: Option<u32>,
    out_path: PathBuf,
    err_path: PathBuf,
    delay: std::time::Duration,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        tokio::time::sleep(delay).await;
        // Elapsed is measured at FIRE time, not at arm time: the notice says
        // how long the run has actually been going.
        let elapsed_secs = started.elapsed().as_secs_f32();
        // stdout first, stderr as the fallback: a command that writes its
        // progress to stderr and nothing to stdout would otherwise send a
        // notice with an empty tail, which reads as "produced nothing".
        let out_tail = std::fs::read_to_string(&out_path)
            .map(|s| tail_lines(&s, 20))
            .unwrap_or_default();
        let tail = if out_tail.trim().is_empty() {
            std::fs::read_to_string(&err_path)
                .map(|s| tail_lines(&s, 20))
                .unwrap_or_default()
        } else {
            out_tail
        };
        let msg = run_notice_message(&id, &label, elapsed_secs, pid, &out_path, &err_path, &tail);
        match super::session_routes::deliver_to_session(session_id, msg, true) {
            super::session_routes::Delivery::Delivered => {
                tracing::info!(
                    target: "background_task",
                    "Run '{label}' passed its notice deadline and the session was told"
                );
            }
            // Parked and NoRoute are both durable now (#1056 step 9): the
            // message leaves when a channel claims the session, or when the
            // route exists. Nothing to retry here.
            other => {
                tracing::info!(
                    target: "background_task",
                    "Run '{label}' notice was not delivered immediately ({other:?}); it is \
                     persisted and will leave when the session has a route"
                );
            }
        }
    })
}

/// One line stating what a run actually left in its two capture files (#935).
///
/// The tail alone cannot answer the question a lane asks when a notice looks
/// blank: "did it produce nothing, or has it simply not written yet?" An empty
/// tail renders as nothing at all, so three genuinely different states — a
/// silent command, output still sitting in the child's libc buffer (Python
/// block-buffers to a file, so a print can be invisible for minutes), and a run
/// that died before flushing — are one indistinguishable absence. Byte counts
/// discriminate them; the two paths let a lane look for itself.
///
/// The counts are read from the FILES at render time, never carried from an
/// earlier read: the earlier read is exactly what may have raced the flush.
///
/// A capture path that does not exist renders `capture missing`, never `0
/// bytes`. Absent and empty are different facts and telling them apart is the
/// whole point of this line — so the no-output sentence is claimed only when
/// BOTH files exist and both are empty. "0 bytes" about a file that is not
/// there would be a measurement nobody took.
///
/// #959: `live` says which surface is asking, because the same measurement
/// means two different things depending on it. `completion_message` renders
/// AFTER the run has ended, so an empty pair there is a verdict — the run
/// produced nothing, full stop. `handover_notice` renders WHILE the run is
/// still going (bash hands a run to the background manager at the inline
/// ceiling and returns this notice immediately), so an empty pair there is a
/// snapshot of a process that has not printed yet. Saying "no output on either
/// stream" on that surface reads as a post-mortem, and a lane that believes it
/// abandons a run that is still working: measured on 2026-11-22, run
/// `5f045946` was handed over at 0 bytes and finished with 242,401 bytes at
/// 333 s, and the lane that misread it spent 340 s to get one answer.
///
/// #959 (second half): `command` is what decides whether the byte count is the
/// stream's total or one capping stage's output — see `terminal_stage`.
pub(crate) fn capture_line(out: &Path, err: &Path, live: bool, command: &str) -> String {
    let out_len = capture_len(out);
    let err_len = capture_len(err);
    let captures = format!(
        "captures: {} {}",
        capture_ref(out, out_len),
        capture_ref(err, err_len)
    );
    match (out_len, err_len) {
        (Some(0), Some(0)) if live => {
            format!("no output yet (0 bytes so far) \u{00b7} {captures}")
        }
        (Some(0), Some(0)) => {
            format!("no output on either stream (0 bytes) \u{00b7} {captures}")
        }
        _ => {
            let capped = capped_stream_note(command, out_len, err_len);
            format!(
                "output: {} bytes stdout \u{00b7} {} bytes stderr \u{00b7} {captures}{capped}",
                out_len.unwrap_or(0),
                err_len.unwrap_or(0)
            )
        }
    }
}

/// The pipeline stage that capped a capture, when the command ends in one
/// (#959).
///
/// A run reported `19 bytes` while the command itself streamed 1,671 bytes
/// across 40 filenames: the byte count was the LAST stage's output, not the
/// stream's total, and nothing in the line said so. Naming the stage turns a
/// number that reads as "the command produced 19 bytes" into the fact it is.
///
/// Deliberately bounded: pure string work over a fixed vocabulary of stages
/// that truncate their input. A `|` inside a quoted argument can fool it, which
/// costs a clause on a line that would not otherwise have one — never a claim
/// about a run that was not capped by one of these.
fn terminal_stage(command: &str) -> Option<&'static str> {
    const STAGES: [&str; 9] = [
        "head", "tail", "grep", "wc", "sort", "uniq", "cut", "awk", "sed",
    ];
    // No pipe, no pipeline: a bare `head -20 file` already says what it is.
    if !command.contains('|') {
        return None;
    }
    let last = command.rsplit('|').next()?;
    // The pipeline ends where the next command begins.
    let last = last
        .split(';')
        .next()
        .unwrap_or(last)
        .split("&&")
        .next()
        .unwrap_or(last);
    let word = last.split_whitespace().next()?;
    let bare = word.rsplit('/').next().unwrap_or(word);
    STAGES.iter().copied().find(|stage| *stage == bare)
}

/// The clause appended to a non-empty capture line, or nothing (#959).
fn capped_stream_note(command: &str, out_len: Option<u64>, err_len: Option<u64>) -> String {
    if out_len.unwrap_or(0) == 0 && err_len.unwrap_or(0) == 0 {
        return String::new();
    }
    match terminal_stage(command) {
        Some(stage) => format!(
            " (pipeline ends in `{stage}`: this is that stage's output, not the full stream)"
        ),
        None => String::new(),
    }
}

/// Byte count of one capture file, or `None` when there is no file to count
/// (#935).
fn capture_len(path: &Path) -> Option<u64> {
    std::fs::metadata(path).map(|m| m.len()).ok()
}

/// The capture's path, or the words that say it is not there (#935).
fn capture_ref(path: &Path, len: Option<u64>) -> String {
    match len {
        Some(_) => path.display().to_string(),
        None => "capture missing".to_string(),
    }
}

/// Build the resume message from a finished background command (#722). Pure so
/// the framing is unit-testable without spawning anything. `elapsed_secs` is
/// the detached command's wall-clock runtime; it rides along in the typed
/// `BgTaskMeta` payload (#15) so the receipt card renders a duration without
/// parsing the context text.
///
/// `id` is the run's address, and it belongs in the CONTEXT TEXT (#752). A
/// completion used to name the task, the command and the status but never the
/// run, so a lane whose context had been compacted since the handover had to
/// call `tasks_list` merely to learn WHICH run had just reported — and with two
/// runs of the same command in flight the label does not tell them apart
/// either. It stays out of `BgTaskMeta`: that payload is consumed by the
/// channel echo, which renders a card rather than an addressable handle, and
/// widening it would ripple through the six test files that build it.
///
/// `out`/`err` are the run's two capture files, and the body STATES what they
/// hold (#935): a completion with an empty tail used to render as a header with
/// nothing under it, so a lane could not tell a silent command from one whose
/// output was still buffered, or from a run that died before flushing. The byte
/// counts come from the files at render time and both paths are named, so the
/// answer is in the message instead of in a guess.
pub(crate) fn completion_message(
    id: &str,
    label: &str,
    command: &str,
    result: &CmdResult,
    out: &Path,
    err: &Path,
    elapsed_secs: f32,
) -> QueuedUserMessage {
    // #786 — the wake message is the FIRST surface a lane reads, and it used to
    // report every non-zero code as `exit N (failure)`. A run that was stopped
    // from outside did not fail: naming the cause here is what stops a lane
    // debugging a command that never got the chance to fail.
    let cause = result.cause;
    let status = match cause {
        RunCause::Ordinary if result.success => "exit 0 (success)".to_string(),
        RunCause::Ordinary => format!("exit {} (failure)", result.code),
        // #1056: nothing in this build produces `Ceiling` any more — the
        // lifetime deadline only reports a run now — but a record stored by an
        // older build still carries it, so the arm stays exhaustive and its
        // text describes a stop the OPERATOR performed.
        RunCause::Ceiling { .. } => format!(
            "{} — the run was stopped from outside (the operator's stop command), \
             so the command did not fail",
            cause.describe(result.code)
        ),
        _ => cause.describe(result.code),
    };
    let tail = tail_lines(&result.output, 50);
    // #935: the tail is EVIDENCE, not a statement. An empty one used to render
    // as `Output (last 50 lines):` followed by nothing, which made "produced
    // nothing", "not flushed yet" and "died before flushing" one blank. The
    // capture line states the byte counts and both paths on every completion;
    // the tail is appended only when it has something to say.
    let capture = capture_line(out, err, false, command);
    let tail_block = if tail.trim().is_empty() {
        String::new()
    } else {
        format!("Last 50 lines of output:\n{tail}\n")
    };
    let context = format!(
        "[System: the background task you started has finished.\n\
         Task: {label}\n\
         Run id: {id}\n\
         Command: {command}\n\
         Status: {status}\n\
         {capture}\n\
         {tail_block}\n\
         Report the result to the user and continue anything that was waiting on it. \
         Do not re-run the command — this IS its result.]"
    );
    // #811: the display line is a HEADLINE, not a sentence. It used to read
    // `🔧 background task finished: <label>` — an outcome WORD plus a label,
    // and the surfaces it fed repeated both beside a duration. The owner
    // called the resulting echo redundant: icon, label and duration are the
    // three facts worth carrying, and they fit in one line.
    let icon = if result.success {
        "\u{2705}"
    } else {
        "\u{274c}"
    };
    let duration = format_elapsed(elapsed_secs);
    let display = format!("{icon} {label} \u{1f552} {duration}");
    let mut msg = QueuedUserMessage::system(context, display);
    // #1221: marks this delivery for the Telegram collapsible echo bubble.
    msg.origin = PushOrigin::BackgroundTask;
    // #15: typed receipt payload — the echo renders the card from this,
    // never from the `[System: ...]` context text.
    msg.bg_meta = Some(BgTaskMeta {
        success: result.success,
        label: label.to_string(),
        elapsed_secs,
        tail,
        // #808 cue 9: the human-facing card carried the icon and nothing
        // else, so a run stopped from outside and a command that ran `exit 137`
        // itself were the same bubble. The cause is already known here (#786) —
        // passing it through costs nothing and the card renders it on the
        // body's first line, leaving the P3f summary byte-identical.
        exit_code: Some(result.code),
        cause: Some(result.cause),
    });
    msg
}

/// Human duration for the receipt card (#15): `42s`, `3m 5s`, `1h 12m`.
/// Rounds to whole seconds; sub-second tasks show `0s`.
pub(crate) fn format_elapsed(secs: f32) -> String {
    let total = secs.max(0.0).round() as u64;
    if total < 60 {
        format!("{total}s")
    } else if total < 3600 {
        format!("{}m {}s", total / 60, total % 60)
    } else {
        format!("{}h {}m", total / 3600, (total % 3600) / 60)
    }
}
