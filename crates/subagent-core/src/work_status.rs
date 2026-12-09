//! Unified status files for detached work (#26 P1).
//!
#![allow(dead_code)]
// upstream rework (#1313-#1319) removed callers of the
// legacy/stale-status subset; kept intact for the forkwin port cycle to
// disposition (round-4/5 precedent: tag, don't delete).
//! One JSON status file per unit of detached work — both detached bash
//! commands (#1160) and spawned sub-agents (#1038) — at
//! `<opencrabs_home>/tmp/detached/<id>.json`. Before #26 this was two
//! copy-pasted modules (`service/detached_status.rs` for commands,
//! `tools/subagent/status.rs` for agents — the latter deleted by #1083, having
//! drifted into a second, unread copy of this layer with its own
//! `list_all`/writer/state enum); the pattern is now shared: spawn
//! writes the record, the worker updates state/progress, and the terminal
//! transition stamps a `finish`. The main orchestrator can `read_file` these
//! at any time for real-time visibility — no `session_search` needed.
//!
//! Naming (#991): a COMMAND record written by this build is
//! `<session_id>__<id>.json`, so one session's runs are a prefix glob
//! ([`list_session_runs`]) instead of a scan of the whole directory. Sub-agent
//! records keep `<id>.json`, and every record written before #991 keeps its
//! name — [`status_path`] resolves an id to whichever of the two exists, so
//! readers and writers that know only the id are unchanged.
//!
//! Files older than 7 days are cleaned up on startup (both kinds now age out
//! — command files previously had no sweep at all).
//!
//! Legacy compat: pre-#26 binaries wrote agent files to `tmp/subagents/` in
//! the old schema. [`migrate_legacy_dir`] moves them into the unified dir at
//! startup, converting the schema, so an agent in flight across the binary
//! swap is still reconciled and reported (#1038). Legacy COMMAND files
//! already live in `tmp/detached/` but carry the old `DetachedTaskStatus`
//! schema and do not parse here; that is harmless — command interruption
//! recovery reads the DB row (#763), never the file — and they age out via
//! the mtime sweep.

use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::RwLock;
use std::time::{Duration, SystemTime};

/// Base directory for all detached-work status files.
pub fn status_dir() -> PathBuf {
    if let Some(p) = test_override::get() {
        return p;
    }
    crate::host::host().home().join("tmp").join("detached")
}

/// Where pre-#26 binaries wrote sub-agent status files: always the
/// `subagents` sibling of [`status_dir`].
pub fn legacy_dir() -> PathBuf {
    status_dir().with_file_name("subagents")
}

pub mod test_override {
    use std::cell::RefCell;
    use std::path::PathBuf;
    thread_local! {
        static DIR: RefCell<Option<PathBuf>> = const { RefCell::new(None) };
    }
    pub fn set(p: PathBuf) {
        DIR.with(|d| *d.borrow_mut() = Some(p));
    }
    pub fn get() -> Option<PathBuf> {
        DIR.with(|d| d.borrow().clone())
    }
    /// Reset the override so the production path is visible again — used by
    /// tests that assert on the real dir layout. Thread-local overrides
    /// otherwise persist across the test-runner's reused threads.
    pub fn clear() {
        DIR.with(|d| *d.borrow_mut() = None);
    }
}

/// Ensure the status directory exists.
pub fn ensure_dir() -> std::io::Result<()> {
    let dir = status_dir();
    if !dir.exists() {
        fs::create_dir_all(&dir)?;
    }
    Ok(())
}

/// Legacy status-file name for a work item: `<id>.json` (#991).
///
/// Still the name of every record written before #991 — and of every SUB-AGENT
/// record, which #991 deliberately left alone.
fn legacy_status_path(id: &str) -> PathBuf {
    legacy_status_path_in(&status_dir(), id)
}

/// [`legacy_status_path`] against a caller-resolved directory.
fn legacy_status_path_in(dir: &Path, id: &str) -> PathBuf {
    dir.join(format!("{}.json", id))
}

/// Path to a specific work item's status file — the single resolver every
/// reader and writer goes through (#991).
///
/// Two names exist on disk, and a caller knows only the id:
///
/// 1. `<id>.json` — every record written before #991, and every sub-agent
///    record since. Returned whenever it exists, so a legacy run keeps reading
///    and keeps being REWRITTEN in place.
/// 2. `<session_id>__<id>.json` — a command record written by #991, named for
///    the session that started it so "which runs belonged to session X" is a
///    prefix glob ([`list_session_runs`]) rather than a parse of every file in
///    a directory that reaches ~16k entries on a long-lived host.
///
/// With neither on disk the legacy name is returned: it is the not-found
/// answer, and the name a first write would use if it were not told otherwise.
pub fn status_path(id: &str) -> PathBuf {
    status_path_in(&status_dir(), id)
}

/// [`status_path`] against a directory the caller resolved.
///
/// The sweep already holds the base it was handed; making it re-enter
/// [`status_dir`] (and through it the host) would let one leg read its status
/// records out of a different home than the captures it is sweeping — the same
/// double resolution [`sweep_stale_runs_in`] exists to remove.
fn status_path_in(dir: &Path, id: &str) -> PathBuf {
    existing_status_path_in(dir, id).unwrap_or_else(|| legacy_status_path_in(dir, id))
}

/// Path for a NEW command run's status file (#991): `<session_id>__<id>.json`.
///
/// The writer's side of the resolver, and the reason a command file never
/// exists twice. It resolves an EXISTING file first — legacy `<id>.json` or a
/// session-qualified name this id already has — and only a genuinely new run
/// gets the session-qualified name. A record created before #991 therefore
/// keeps its name and is updated in place, which is what lets an in-flight run
/// survive the binary swap.
///
/// Agents do not come here: `new_agent` keeps the `<id>.json` naming, because
/// sub-agent files are addressed by session already (`parent_session_id` in the
/// record, plus the boot-built index in [`install_agent_index`]).
pub fn status_path_for(session_id: &str, id: &str) -> PathBuf {
    existing_status_path(id)
        .unwrap_or_else(|| status_dir().join(format!("{session_id}__{id}.json")))
}

/// Whether a status-file NAME can belong to a sub-agent (#1081).
///
/// The boot reconcile pass visits only these, and it can because the two naming
/// schemes are disjoint by construction: an agent record is always `<id>.json`,
/// written through [`status_path`], which never produces a `__` — while a
/// session-qualified `<session>__<id>.json` exists only because a COMMAND
/// record asked for it in [`status_path_for`] (#991). A session id is a
/// hyphenated UUID, so it cannot contain the separator and the two cannot
/// collide.
///
/// Deliberately permissive in one direction. A `<id>.json` written before #991
/// may be a COMMAND, and is admitted here; that costs one parse and finds
/// `kind == Command`, which the caller already knows to leave alone. The
/// opposite mistake — skipping a name that might be an agent — would put the
/// bug back: an orphan nobody visits is an orphan nobody reports.
///
/// Why it is load-bearing: on a long-lived host the directory reaches ~18k
/// entries and ~99 % of them are session-qualified command records this pass can
/// never act on. Reading and parsing all of them was the 294 s boot #1081
/// measured; the pass now reads the few hundred that can answer its question.
pub fn is_agent_status_file_name(name: &str) -> bool {
    name.strip_suffix(".json")
        .is_some_and(|stem| !stem.contains("__"))
}

/// The file already on disk for `id`, under either naming scheme.
fn existing_status_path(id: &str) -> Option<PathBuf> {
    existing_status_path_in(&status_dir(), id)
}

/// [`existing_status_path`] against a caller-resolved directory.
///
/// The live directory is searched first and the ARCHIVE second, because a record
/// can be in exactly one of them and the live copy is the one every writer
/// touches. Without the second arm a record that the retention sweep moved would
/// report "no record for this id" — indistinguishable from one that was
/// destroyed, and the exact failure class #1142 fixed on the age side.
///
/// The archive walk is bounded by construction: it descends two levels
/// (`<kind>/<day>`) and stats only names that match `id` under either naming
/// scheme, so a lookup costs one `read_dir` per bucket rather than a parse per
/// record. Lookups on an archived id are rare by design — the record is terminal
/// and has already left the live set.
fn existing_status_path_in(dir: &Path, id: &str) -> Option<PathBuf> {
    let legacy = dir.join(format!("{}.json", id));
    if legacy.exists() {
        return Some(legacy);
    }
    if let Some(found) = session_named_path_in(dir, id) {
        return Some(found);
    }
    archived_status_path_in(dir, id)
}

/// The archived file for `id`, if the retention sweep has moved it out.
///
/// Two naming schemes, one live directory and now one archive, so this is the
/// same search [`existing_status_path_in`] performs with a second root. It is a
/// separate function rather than a loop over roots because the live path has a
/// stat-checked cache ([`SESSION_NAMES`]) that must not be polluted with archived
/// entries — a cached archive path would go on answering after
/// [`evict_archive`] destroyed the bucket.
fn archived_status_path_in(dir: &Path, id: &str) -> Option<PathBuf> {
    let archive = dir.join("archive");
    let Ok(kinds) = fs::read_dir(&archive) else {
        return None;
    };
    let legacy_name = format!("{}.json", id);
    let session_suffix = format!("__{}.json", id);

    for kind in kinds.flatten() {
        let kind_path = kind.path();
        if !kind_path.is_dir() {
            continue;
        }
        let Ok(days) = fs::read_dir(&kind_path) else {
            continue;
        };
        for day in days.flatten() {
            let day_path = day.path();
            if !day_path.is_dir() {
                continue;
            }
            let direct = day_path.join(&legacy_name);
            if direct.exists() {
                return Some(direct);
            }
            let Ok(names) = fs::read_dir(&day_path) else {
                continue;
            };
            for entry in names.flatten() {
                let name = entry.file_name();
                let Some(name) = name.to_str() else {
                    continue;
                };
                if name.ends_with(&session_suffix) {
                    let path = day_path.join(name);
                    if path.exists() {
                        return Some(path);
                    }
                }
            }
        }
    }
    None
}

/// Resolved session-qualified names for the CURRENT status dir (#991).
///
/// Keyed by directory exactly like [`AGENT_INDEX`], so a test that points
/// [`status_dir`] at a throwaway dir can never be answered out of another
/// test's snapshot. Only POSITIVE entries are cached and every hit is
/// stat-checked: a name that has since been swept falls through to a rebuild
/// instead of answering with a path that is gone, and a file created after the
/// last rebuild is found by the rebuild that a MISS triggers.
///
/// The index exists because the alternative is a `readdir` per lookup, and
/// lookups are not rare: `task_wait` re-reads the record on every `POLL_MS`
/// tick, so a live run would pay a walk of the whole status dir ten times a
/// second — the cost the sweeps in this module go to some length to avoid.
static SESSION_NAMES: RwLock<Option<(PathBuf, HashMap<String, PathBuf>)>> = RwLock::new(None);

/// The `<session>__<id>.json` file for `id`, if one exists, in `dir`.
///
/// The separator is `__` because a session id is a hyphenated UUID: `_` would
/// be legal inside neither half but `__` also cannot be produced by joining two
/// UUIDs accidentally, and — the part that matters to readers — it leaves the
/// stem's FIRST `.` as the extension boundary that `sweep_stale_runs` splits
/// captures on.
///
/// The cache is keyed on the directory, so a sweep pointed at its own base
/// cannot be answered out of another directory's snapshot — the same
/// isolation `status_dir`-keyed entries already relied on.
fn session_named_path_in(dir: &Path, id: &str) -> Option<PathBuf> {
    {
        let cache = SESSION_NAMES.read().unwrap_or_else(|e| e.into_inner());
        if let Some((cached_dir, names)) = cache.as_ref()
            && cached_dir == dir
            && let Some(path) = names.get(id)
            && path.exists()
        {
            return Some(path.clone());
        }
    }

    // Rebuild from ONE readdir: every `<session>__<id>.json` name in the dir,
    // keyed by the run id. Deterministic on the (never-observed) collision —
    // the lexicographically smaller path wins — so two hosts with the same
    // bytes answer the same way.
    let mut names: HashMap<String, PathBuf> = HashMap::new();
    if let Ok(entries) = fs::read_dir(dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            let Some(stem) = name.strip_suffix(".json") else {
                continue;
            };
            let Some((_session, run_id)) = stem.split_once("__") else {
                continue;
            };
            if run_id.is_empty() {
                continue;
            }
            let run_id = run_id.to_string();
            let prev = names.get(&run_id).cloned();
            if prev.as_ref().is_none_or(|p| path < *p) {
                names.insert(run_id, path);
            }
        }
    }
    let found = names.get(id).cloned();
    let mut cache = SESSION_NAMES.write().unwrap_or_else(|e| e.into_inner());
    *cache = Some((dir.to_path_buf(), names));
    found
}

/// Record a name this process just wrote, so the next resolve is a cache hit.
fn remember_session_name(id: &str, path: &Path) {
    let dir = status_dir();
    let mut cache = SESSION_NAMES.write().unwrap_or_else(|e| e.into_inner());
    // An index for another directory is not an index this write can extend:
    // replace it rather than let one dir's names answer for another's.
    if cache
        .as_ref()
        .is_none_or(|(cached_dir, _)| *cached_dir != dir)
    {
        *cache = Some((dir, HashMap::new()));
    }
    if let Some((_, names)) = cache.as_mut() {
        names.insert(id.to_string(), path.to_path_buf());
    }
}

/// Every COMMAND run recorded for `session_id` (#991).
///
/// The question the naming exists to answer, asked as a glob instead of a scan:
/// new command records are `<session_id>__<id>.json`, so the session's runs are
/// the directory entries carrying that prefix. Returns the run ids, sorted.
///
/// Legacy `<id>.json` records are NOT returned — their names carry no session,
/// and attributing them would mean parsing every file in the directory, which
/// is the cost this replaces. A caller that must see them (the `/tasks` disk
/// arm) keeps its bounded newest-first scan.
pub fn list_session_runs(session_id: &str) -> std::io::Result<Vec<String>> {
    let dir = status_dir();
    if !dir.exists() {
        return Ok(Vec::new());
    }
    let prefix = format!("{session_id}__");
    let mut ids = Vec::new();
    for entry in fs::read_dir(&dir)? {
        let entry = entry?;
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        if let Some(rest) = name.strip_prefix(&prefix)
            && let Some(id) = rest.strip_suffix(".json")
            && !id.is_empty()
        {
            ids.push(id.to_string());
        }
    }
    ids.sort();
    Ok(ids)
}

/// Path to a sub-agent's progress ledger: an append-only sibling of the status
/// file (#852).
///
/// The extension is load-bearing. [`cleanup_stale`] sweeps on
/// `extension() == "json"`, so a `.progress.jsonl` is invisible to it and
/// `scanned`/`removed` keep meaning *status files* — a ledger is deleted with
/// its record, never on its own schedule, because its lifetime IS the agent's.
pub fn progress_path(id: &str) -> PathBuf {
    status_dir().join(format!("{}.progress.jsonl", id))
}

/// Path to a run's captured stream (#692).
///
/// A sibling stem of the status file — same `id` — so every surface prints one
/// handle for the whole run, while the FILE lives in `tmp/runs/` beside its
/// peers rather than among the status JSON. Both streams exist from the moment
/// the child is spawned: a reader that hits `ENOENT` cannot tell "nothing
/// written yet" from "never existed", and the second reading is the one that
/// gets mistaken for a dead run.
///
/// Captured separately rather than merged. The in-memory capture has always
/// merged them (`CmdResult.output`), and merging into a file is lossier than
/// merging at read time: once interleaved, the writer cannot be taken back
/// apart. A reader wanting the historical merged view concatenates them, which
/// is exactly what `CmdResult` does.
pub fn command_output_path(id: &str, stderr: bool) -> PathBuf {
    let ext = if stderr { "err" } else { "out" };
    runs_dir().join(format!("{id}.{ext}"))
}

/// Marker file recording that a run's capture hit its cap (#692, D7).
///
/// A separate file rather than a line in the stream on purpose: the stream is
/// the RUN's bytes, and appending harness bookkeeping to it means a reader that
/// has already consumed the cap cannot tell which trailing bytes were the
/// program's. Written once, on the first over-cap write, and swept with the
/// captures it describes — same directory, same leg, same window.
///
/// Per-stream, not per-run: stdout and stderr cap independently, and a single
/// marker would report a truncated run as truncated on a stream that never
/// reached the limit.
pub fn truncation_marker_path(id: &str, stderr: bool) -> PathBuf {
    let ext = if stderr { "err" } else { "out" };
    runs_dir().join(format!("{id}.{ext}.cap"))
}

/// What a `.cap` marker says about one stream's capture (#917).
///
/// Until this existed the marker was written and read by nobody: `task_output`
/// reported a cut capture exactly as it reported one that simply ended, and the
/// only hint was a note appended INTO the capped bytes — prose a caller has to
/// pattern-match, and which a `tail_lines` read can drop entirely. The body's
/// format lives here, beside the path function that names the file, so the
/// writer (`background_tasks`) and the reader (`task_output`) cannot drift
/// apart.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TruncationMarker {
    /// The cap, in bytes, that the stream reached.
    pub cap: u64,
    /// When the cap was hit, RFC 3339 UTC. `None` for a marker written before
    /// the body carried an instant: it still reports the truncation, it just
    /// cannot date it.
    pub at: Option<String>,
}

impl TruncationMarker {
    /// The body as written to `<id>.<ext>.cap`.
    ///
    /// The instant sits INSIDE the existing sentence rather than on a second
    /// line so that a marker written by an older binary — which has no `at`
    /// clause — parses with the same reader: the instant is the only optional
    /// part of the format.
    pub fn body(&self) -> String {
        match &self.at {
            Some(at) => format!(
                "cap {} bytes reached at {at}; further bytes are not captured \
                 (the run itself keeps running)\n",
                self.cap
            ),
            None => format!(
                "cap {} bytes reached; further bytes are not captured \
                 (the run itself keeps running)\n",
                self.cap
            ),
        }
    }

    /// Parse a marker body.
    ///
    /// `None` means this is not a truncation record — an empty or foreign file
    /// must not be reported as a cut capture, because a false "truncated" is
    /// worse than no answer at all: it sends a reader looking for bytes that
    /// were never produced.
    pub fn parse(body: &str) -> Option<Self> {
        let rest = body.split_once("cap ")?.1;
        let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
        let cap = digits.parse().ok()?;
        let at = rest
            .split_once(" at ")
            .and_then(|(_, tail)| tail.split(';').next())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        Some(Self { cap, at })
    }
}

/// Directory holding captured run streams (#692).
///
/// Deliberately separate from [`status_dir`]: the status JSON is a few hundred
/// bytes of metadata, while streams grow with the run's output and need their
/// own retention. Keeping them together would put unbounded files under a
/// directory the sweeper was never told about — the exact shape of the 183-file
/// accumulation measured on #692.
pub fn runs_dir() -> PathBuf {
    if let Some(p) = test_override::get() {
        return p;
    }
    crate::host::host().home().join("tmp").join("runs")
}

/// Ensure the stream directory exists.
pub fn ensure_runs_dir() -> std::io::Result<()> {
    let dir = runs_dir();
    if !dir.exists() {
        fs::create_dir_all(&dir)?;
    }
    Ok(())
}

/// Map an empty path string to `None` (#692).
///
/// A record that names no file is honest; one that names `""` reads as a path
/// and fails at open time with an error indistinguishable from a missing run.
/// Agent records have no stream paths, and pre-#692 command records have none
/// either — both must be `None`, never an empty string.
fn recorded_path(p: String) -> Option<String> {
    if p.is_empty() { None } else { Some(p) }
}

// ── Status data types ────────────────────────────────────────────────

/// What produced one unit of detached work.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum WorkKind {
    /// A detached bash command (#1160). Never enters
    /// [`WorkState::AwaitingInput`].
    Command,
    /// A spawned sub-agent (#1038).
    Agent,
}

impl Default for WorkKind {
    /// A file without a `kind` field was written by pre-#26 sub-agent code —
    /// those are all agents.
    fn default() -> Self {
        WorkKind::Agent
    }
}

/// Shared state machine for both kinds of detached work (#26).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub enum WorkState {
    Pending,
    Running,
    /// Parked at a round boundary awaiting follow-up input (#1183): the
    /// round's work is done and its output is collectable, but the agent has
    /// not terminated. Written so a parked file stops reading `Running`,
    /// which misled every consumer into waiting on work that was already
    /// finished. Not terminal — [`Self::is_terminal`] is false. Agents only;
    /// commands never enter this state.
    AwaitingInput,
    Completed,
    Failed,
    /// Stopped by the parent through `stop_agent`. Terminal — nothing is
    /// executing this work any more — and unlike `Interrupted` the stop was
    /// deliberate and was recorded by the process that did it.
    Cancelled,
    /// The process that owned this work died before it reached a terminal
    /// state. Distinct from `Failed`: the work did not fail, it never
    /// finished, and nothing knows how far it got. Callers must not read it
    /// as either success or failure.
    Interrupted,
}

impl WorkState {
    /// Whether this state means the work is no longer doing anything.
    ///
    /// `Cancelled` MUST be here. The boot pass (`reconcile`) marks every
    /// non-terminal agent file `Interrupted` at startup, so a stop missing from
    /// this list is re-reported to its session as "interrupted by a restart" on
    /// the next start — a deliberate act rewritten as an accident.
    pub fn is_terminal(&self) -> bool {
        matches!(
            self,
            WorkState::Completed
                | WorkState::Failed
                | WorkState::Cancelled
                | WorkState::Interrupted
        )
    }

    /// The word a reader sees for this state.
    ///
    /// Lives on the enum rather than at each render site: `task_output` and
    /// `tasks_list` both name a run's state, and a second copy of this match
    /// would let the two tools describe the same run differently (#752).
    pub fn label(&self) -> &'static str {
        match self {
            WorkState::Pending => "pending",
            WorkState::Running => "running",
            WorkState::AwaitingInput => "awaiting input",
            WorkState::Completed => "completed",
            WorkState::Failed => "failed",
            // Deliberate, and recorded by the process that did it — the one
            // terminal state a reader must not mistake for a fault.
            WorkState::Cancelled => "cancelled (stopped by the parent)",
            // Not an error: the owning process died before the run reached a
            // terminal state, so how far it got is genuinely unknown. Reporting
            // it as "failed" would assert the command went wrong; reporting it
            // as "completed" would assert it went right. Neither is known.
            WorkState::Interrupted => {
                "interrupted (the process died mid-run; how far it got is unknown)"
            }
        }
    }
}

/// Snapshot of the latest tool-use event in a running sub-agent.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ProgressSnapshot {
    #[serde(default = "usize::default")]
    pub iteration: usize,
    #[serde(default = "usize::default")]
    pub tool_count: usize,
    #[serde(default)]
    pub last_tool: Option<String>,
    #[serde(default)]
    pub last_event: Option<String>,
    #[serde(default)]
    pub updated_at: Option<String>,
}

/// Why a detached command ended (#786).
///
/// An exit code alone cannot answer this. `137` is what a SIGKILL encodes, and
/// three materially different events produce it: the operator's lifetime
/// ceiling killed the run, the kernel OOM-killed it, or the command ran
/// `exit 137` itself. Before this the harness destroyed the discriminator at
/// the source — `background_tasks::exit_code` read
/// `status.signal()` and folded it into `128 + signal`, discarding the signal.
///
/// `Ordinary` is the `Default` so a status file written before this change
/// reads back exactly as it renders today: no migration is owed, and an old
/// record is never silently re-described as a kill.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RunCause {
    /// The process exited on its own, with or without success.
    #[default]
    Ordinary,
    /// A signal ended the direct child. `code` is the shell encoding
    /// (`128 + signal`).
    ///
    /// #966: the signal number alone left the reader to guess the SENDER, and
    /// the rendering it produced — `signal 15 (killed)` — reads like a crash
    /// whether a lane's own housekeeping kill, a restart, or something outside
    /// the harness sent it. `origin` carries who, as far as the writer knows.
    ///
    /// #977: the signal's target is the shell WRAPPER, so even a confirmed
    /// signal death says nothing about the work the wrapper ran. `group`
    /// carries whether the work's process group was still alive when the
    /// harness probed it. The two fields answer different questions and
    /// neither implies the other: `origin` says WHO the harness can
    /// substantiate as the sender, `group` says whether the WORK had ended
    /// when the harness looked — a surviving group can coexist with a known
    /// sender, and an empty group with an unknown one.
    Signalled {
        /// The signal number, kept rather than folded into the exit code.
        signal: i32,
        /// Who sent it, as far as the harness can tell.
        ///
        /// Defaulted so every pre-change record and every site that does not
        /// know reads as [`SignalOrigin::Unknown`] — a site that cannot
        /// distinguish must not acquire a claim (#966).
        #[serde(default)]
        origin: SignalOrigin,
        /// Whether the WORK had ended when the harness probed its process
        /// group (#977).
        ///
        /// The direct child a run's wait observed is a shell wrapper; its
        /// death on a signal says nothing about the work it wrapped. This
        /// field carries the probe's answer: [`GroupState::Survived`] when
        /// members were still in the group at probe time, [`GroupState::Exited`]
        /// when the group was empty, [`GroupState::Unknown`] when nobody
        /// probed. Defaulted so every pre-#977 record reads as `Unknown` — a
        /// record that never looked must not acquire the claim that the work
        /// ended.
        #[serde(default)]
        group: GroupState,
    },
    /// A lifetime ceiling SIGKILLed the group (#752).
    ///
    /// **No producer in this build (#1056).** The hard ceiling was deleted: a
    /// run that outlives its deadline now only REPORTS itself, and stopping it
    /// stays a decision made by the agent or the operator. The variant is kept
    /// because records written by an older build still carry it, and a stored
    /// record is history, not dead code — deleting the variant would fail their
    /// deserialization.
    ///
    /// Its text still describes what it always described — a stop rather than
    /// a failure, because the run did not fail. `describe` keeps the stored
    /// wording (`ceiling 3600s`); the completion body names who stopped it,
    /// and with the harness's own sender gone that is the operator's command.
    Ceiling {
        /// The ceiling that was exceeded, in seconds.
        limit_secs: u64,
    },
    /// The child was never awaited, so nothing ran and no code is the command's.
    NotAwaited,
}

/// Who sent the signal that ended a run (#966).
///
/// The complaint that filed #966 was that a lane's own housekeeping
/// `kill -TERM -- -<pgid>` reads as a crash, because `signal 15 (killed)` was
/// the one rendering for every sender. The approved design (#966) is the four
/// variants below. What each can be POPULATED with is a narrower question, and
/// the answer is stated per variant rather than implied — a variant nobody can
/// substantiate is still useful as a name for a future writer, but only as long
/// as no site pretends to know it today.
///
/// * [`Self_`](SignalOrigin::Self_) — no write site today. A lane's own kill is
///   a shell command the lane runs; the harness sees it as an ordinary signal
///   from outside this process and keeps no record of having watched the lane
///   issue one, so it cannot be told from an operator's kill or an OOM kill.
/// * [`Restart`](SignalOrigin::Restart) — stamped by the daemon's own shutdown
///   kill (#1173), `background_tasks::BackgroundTaskManager::drain_for_shutdown`.
///   The objection this variant used to carry — that a restart kills the writer
///   along with the group, so nothing in-process can stamp it — was true only
///   while the daemon had no shutdown path at all. It now has one: the drain
///   signals each run's `setsid` group, writes the terminal record through the
///   same `write_finish` path the completion uses, and only then exits. So the
///   record is written by the SENDER, before it goes, and the boot-time reader
///   (`restart_recovery::interrupted_message`) can name the cause instead of
///   inferring it. The claim is exact: the process going down sent this signal,
///   on purpose.
/// * [`External`](SignalOrigin::External) — stamped at `background_tasks::cmd_result_from`.
///   Substantiable there, and STRONGER since #1056: the harness used to have
///   exactly one sender to a detached run's process group, reached from the
///   ceiling arm — and that sender, along with the ceiling itself, no longer
///   exists. The one remaining in-process sender is the #1173 shutdown kill,
///   which stamps its own signal BEFORE it sends it, so the continuation that
///   later observes that death re-derives `Restart` rather than claiming
///   `External`. Every signal observed at `cmd_result_from` that is not one of
///   those therefore came from outside this process — exactly what the variant
///   claims, and no more.
/// * [`Unknown`](SignalOrigin::Unknown) — the `Default`, so an absent origin
///   (every record written before #966) and any site that cannot tell read as
///   it. It renders #786's string byte-for-byte: a record that does not say who
///   sent the signal must not acquire the claim on the way out.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SignalOrigin {
    /// Nobody recorded who sent it — every pre-#966 record, and any site that
    /// cannot tell.
    #[default]
    Unknown,
    /// The lane killed its own run as housekeeping. No write site today (see
    /// the type doc).
    #[serde(rename = "self")]
    Self_,
    /// A daemon restart took the process group down. Stamped by the shutdown
    /// kill (#1173) before it signals — see the type doc.
    Restart,
    /// A sender outside this process — the origin `cmd_result_from` stamps for
    /// a signal the harness did not send.
    External,
}

/// Whether the WORK inside a signalled run had ended when the harness probed
/// its process group (#977).
///
/// A detached run's direct child is a shell wrapper (`sh -c …`). The wait that
/// observed a signal death observed THE WRAPPER. The measurement that filed
/// #977: a notice read `signal 15 (killed)` and, in the same turn, `ps -g`
/// still listed the `grep` the wrapper had spawned — a terminal kill stamped
/// for work the harness had never looked at. This enum is the probe's answer,
/// stamped next to the signal:
///
/// * [`Unknown`](GroupState::Unknown) — nobody probed: every pre-#977 record,
///   and every platform that cannot tell.
/// * [`Exited`](GroupState::Exited) — probed, and the group was empty: the
///   work ended with the wrapper, so the kill reading was true.
/// * [`Survived`](GroupState::Survived) — probed, and members remained. The
///   `procs` count is `None` when the platform can tell the group is alive
///   but not how many members it has (the `kill(-pgid, 0)` platforms).
///
/// `origin` and `group` are different questions and neither implies the
/// other: `origin` says WHO sent the signal (a claim about the sender),
/// `group` says whether the work had ENDED when the harness looked (a claim
/// about the work). A surviving group can coexist with a fully attributed
/// sender, and an empty group with an unknown one.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GroupState {
    /// Nobody probed — every pre-#977 record, and any site or platform that
    /// cannot tell. Renders exactly as before this field existed, so no
    /// record acquires a claim on the way out.
    #[default]
    Unknown,
    /// The probe found no living member in the recorded group.
    Exited,
    /// The probe found the group still holding at least one **living**
    /// member. `procs` is the count when the platform reports one, `None` when
    /// it can only say the group is reachable (`kill(-pgid, 0)` succeeded or
    /// said EPERM).
    ///
    /// A ZOMBIE IS NOT A MEMBER (#1173). A process that has died and not yet
    /// been reaped keeps its pgrp in `/proc/<pid>/stat`, but its work is over —
    /// it is waiting for a parent, not running. Counting it would make a group
    /// whose every process has finished read as `Survived`, which is the
    /// opposite of what this variant is for: the shutdown kill reports
    /// `survived` as the number of groups it is about to exit behind, and the
    /// escalation arm aims a `SIGKILL` at what it finds here. Both are wrong
    /// if the dead are counted, and both are wrong on EVERY shutdown, because
    /// a signalled run's child is normally a zombie at probe time (the task
    /// that would reap it is on a runtime that is stopping).
    Survived {
        /// The process group the probe looked at — the run's recorded pid,
        /// which doubles as the pgid because the child was spawned under
        /// `setsid`.
        pgid: u32,
        /// Living members found, or `None` when the platform cannot count.
        procs: Option<u32>,
    },
}

impl RunCause {
    /// The one-line rendering both readers emit.
    ///
    /// `code` is passed rather than stored because `Ordinary` is the only arm
    /// that needs it, and a second copy of the code inside this enum could
    /// disagree with the recorded one.
    pub fn describe(&self, code: i32) -> String {
        match self {
            Self::Ordinary => format!("exit {code}"),
            // `Unknown` origin returns #786's exact wording. Every other
            // origin arm names the sender, which is the whole point of the
            // field (#966).
            //
            // #977: the group probe is matched FIRST, because it answers a
            // different question than the origin. A surviving group means the
            // wait only observed the wrapper, so no `killed` rendering may be
            // produced for it — not even the sender-attributed ones. `Unknown`
            // (nobody probed: every pre-#977 record) and `Exited` (probed,
            // group empty) keep the per-origin rendering byte for byte.
            Self::Signalled {
                signal,
                origin,
                group,
            } => match group {
                GroupState::Survived { pgid, procs } => match procs {
                    Some(count) => format!(
                        "signal {signal} — watcher stopped, work may still be running: \
                         {count} procs in group {pgid}"
                    ),
                    None => format!(
                        "signal {signal} — watcher stopped, work may still be running \
                         in group {pgid}"
                    ),
                },
                GroupState::Unknown | GroupState::Exited => match origin {
                    SignalOrigin::Unknown => format!("signal {signal} (killed)"),
                    SignalOrigin::Self_ => signalled_by(*signal, "self"),
                    SignalOrigin::Restart => signalled_by(*signal, "restart"),
                    SignalOrigin::External => signalled_by(*signal, "external process"),
                },
            },
            Self::Ceiling { limit_secs } => format!("ceiling {limit_secs}s"),
            Self::NotAwaited => "not awaited (nothing ran)".to_string(),
        }
    }
}

/// `signal 15 (SIGTERM) — signalled by restart`, or without the name when the
/// number is not one [`signal_name`] knows.
fn signalled_by(signal: i32, who: &str) -> String {
    match signal_name(signal) {
        Some(name) => format!("signal {signal} ({name}) — signalled by {who}"),
        None => format!("signal {signal} — signalled by {who}"),
    }
}

/// The conventional short name of a signal, for the arms that name a sender.
///
/// A table rather than `strsignal(3)`: the text is then identical on every
/// platform, cannot pick up a locale, and cannot differ between the binary that
/// wrote a status file and the one that reads it.
fn signal_name(signal: i32) -> Option<&'static str> {
    Some(match signal {
        1 => "SIGHUP",
        2 => "SIGINT",
        3 => "SIGQUIT",
        6 => "SIGABRT",
        9 => "SIGKILL",
        11 => "SIGSEGV",
        13 => "SIGPIPE",
        15 => "SIGTERM",
        _ => return None,
    })
}

/// Terminal outcome of one unit of detached work.
///
/// Commands fill the exit side (`success`/`code`/`elapsed_secs`/
/// `output_bytes`, #1160), agents the outcome side (`error`/
/// `output_full`, #147). `completed_at` is shared and is what the
/// stale sweep ages files out by.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkFinish {
    /// RFC3339 time of the terminal transition.
    pub completed_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub success: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<i32>,
    /// Why the run ended (#786). Absent in records written before the field
    /// existed, and absent for agents — both read as [`RunCause::Ordinary`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cause: Option<RunCause>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub elapsed_secs: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_bytes: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// The COMPLETE final output of a finished agent (#147). Replaces the
    /// 200-char `output_summary` stub — zero production code paths ever
    /// read the summary's content, so the full report replaces it as the
    /// only persisted record. `None` for commands and legacy files.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_full: Option<String>,
    /// What the harness OBSERVED, as opposed to what the child SAID (#1205).
    ///
    /// `output_full` is prose: a parent checking whether a child's work landed
    /// has to re-derive it from the tree, measured at ~40 tool calls on the
    /// child that built #1204 — whose report was fluent and wrong twice. Every
    /// fact this carries was already in the harness's hands at exit; it was
    /// simply thrown away. Absent for commands, for a child that produced no
    /// observations, and for records written before the field existed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evidence: Option<ChildEvidence>,
}

/// One commit in a child's range: the sha `git log` reported and the subject
/// line it printed beside it (#1207).
///
/// The subject is carried because it is what makes a list of shas legible in a
/// parent's transcript — a parent reading `commits` wants to know WHAT the child
/// did, and re-shelling into the tree to ask is the cost this record exists to
/// remove. Both fields are always present: a line without a subject is not a
/// commit observation and is dropped by the builder rather than defaulted.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommitRef {
    pub sha: String,
    pub subject: String,
}

/// What the harness observed about one child's run, in machine-readable form
/// (#1205, trimmed to four observations in #1207).
///
/// Every field is read from GIT in the child's own directory, once at exit: a
/// parent reads `head_sha`/`tree_clean`/`commits`/`git_changed_paths` off the
/// record instead of re-deriving them from the tree.
///
/// Git rather than a tool-call sink, deliberately. A sink only ever sees the
/// paths handed to a write tool, so a child that writes with `bash`
/// (`cat > f`, `tee`, `sed -i`, `cp`, `mv`, `dd`, a compiled binary) or with
/// `run_code` (arbitrary Python `open()`) writes files it never observes —
/// and catching those by parsing command strings is a heuristic, the same
/// class of guess that made a self-reported `tests_run` field unacceptable.
/// Git judges by the RESULT, so every write is covered however it was made.
///
/// Every field is optional or defaulted, and every one of them is an
/// OBSERVATION: an absent value means the harness could not look, never that
/// the answer was "no". A `None` `head_sha` is not a child that committed
/// nothing — it is a child whose directory was not a repository.
///
/// Both lists are capped, and `truncated` marks a capped one as a PREFIX of
/// what the child did rather than the whole of it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChildEvidence {
    /// `git rev-parse HEAD` in the child's directory. `None` when the directory
    /// is not a repository, or git could not be asked.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub head_sha: Option<String>,
    /// `git status --porcelain -z -uall` was empty. `None` when it could not
    /// be asked — an unreadable tree is not a clean one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tree_clean: Option<bool>,
    /// `git log <base>..HEAD` — each commit's sha paired with its subject line
    /// (`%s`), newest first. Empty when the base is unknown: a list of "every
    /// commit in the repository" would read as the child's work, which is the
    /// opposite of the truth.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub commits: Vec<CommitRef>,
    /// What git reports as differing in the child's own directory at exit —
    /// the union of `git diff --name-only <base>..HEAD` (committed changes) and
    /// `git status --porcelain -z -uall` (the working tree, untracked files
    /// included). Repo-relative paths, sorted and deduped.
    ///
    /// Empty when git cannot be asked, and the committed half is absent when
    /// `base` is unknown: no range means no way to tell the child's commits
    /// from history, and a list of all of it would read as the child's work.
    /// Ignored paths (`target/`, build artifacts) are excluded deliberately —
    /// they are not the child's work product, and listing them would bury the
    /// files that are.
    ///
    /// The instrument is the point of the name. A tool-level list would be a
    /// record of WRITE OPERATIONS, and it was a lie by omission: a child that
    /// writes through `bash` (`cat > f`, `tee`, `sed -i`, `cp`, `mv`, `dd`, a
    /// compiled binary) or `run_code` (arbitrary Python `open()`) never
    /// reaches a write tool, so those writes were invisible. Git sees the
    /// RESULT of every write, whatever made it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub git_changed_paths: Vec<String>,
    /// A cap was hit, so a list above is a PREFIX of what the child did. Set
    /// rather than silently truncating: a reader that sees a full-length list
    /// with this flag knows not to read it as the whole run.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub truncated: bool,
}

/// Exit information for a detached command (#1160). Bundled so
/// [`WorkStatus::finish_command`] stays under the clippy argument limit —
/// same shape as the pre-#26 `DetachedFinish`.
#[derive(Debug, Clone, Copy)]
pub struct CommandExit {
    pub success: bool,
    pub code: i32,
    /// Why the run ended (#786). Stamped by the arm that knows, never inferred
    /// from `code` at read time — `137` alone cannot tell a ceiling kill from
    /// an OOM kill from a command that exited `137`.
    pub cause: RunCause,
    pub elapsed_secs: f32,
    pub output_bytes: usize,
}

/// Where a command run's live artifacts are, plus its pid (#692).
///
/// Bundled rather than passed as three more arguments for the same reason
/// [`CommandExit`] is: it keeps the constructors under the clippy argument
/// limit. Everything here is known at spawn, before the child has produced a
/// byte — which is the point, because a reader that arrives mid-run must find
/// the paths already recorded rather than wait for the run to finish and
/// describe itself.
#[derive(Debug, Clone, Default)]
pub struct CommandPaths {
    /// Absolute path of the run's captured stdout stream.
    pub output_out: String,
    /// Absolute path of the run's captured stderr stream.
    pub output_err: String,
    /// The spawned shell's pid, when the platform gave us one.
    pub pid: Option<u32>,
}

impl CommandPaths {
    /// No recorded artifacts.
    ///
    /// The honest shape for a record created before #692, or for a caller with
    /// no streams to point at — an empty path would read as a path and fail at
    /// open time with an error indistinguishable from a missing run.
    pub fn none() -> Self {
        Self::default()
    }
}

fn finish_now() -> WorkFinish {
    WorkFinish {
        completed_at: now_rfc3339(),
        success: None,
        code: None,
        cause: None,
        elapsed_secs: None,
        output_bytes: None,
        error: None,
        output_full: None,
        evidence: None,
    }
}

/// What a sub-agent was permitted to do, recorded so the grant survives the
/// process (#852).
///
/// Before this, the grant lived only in the in-memory `SubAgent` and a
/// rehydrated agent therefore came back with whatever the rebuilding path
/// assumed. That is a privilege-widening bug in the making: a `read_only`
/// child restored as writable looks exactly like a normal resume. Recording
/// the flags at spawn is what makes rehydration safe.
///
/// Deliberately has NO `Default`: a zeroed value reads `allow_nested: false`,
/// so any legacy record deserialised through a default would silently strip
/// nesting from an agent that had it. Absence is expressed as
/// `Option<AgentGrant>` — see [`WorkStatus::grant`].
///
/// Every field added after #852 MUST carry `#[serde(default)]`, and the
/// default must be the NARROW reading, never the wide one: a record written
/// before the field existed is deserialised field-by-field, so a bare `bool`
/// would fail the whole file and a `true` default would hand an old child a
/// permission nobody granted it. "Absence must not read as widest
/// permissions" is the load-bearing rule here.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentGrant {
    pub read_only: bool,
    pub include_brain: bool,
    pub allow_nested: bool,
    /// This child is the plan-review worker (#155), the ONE child allowed to
    /// write while its parent is in Plan-mode Editing: rewriting the plan
    /// `.md` is its whole job.
    ///
    /// This used to be decided by comparing the spawn's `label` against
    /// `PLAN_REVIEW_LABEL` (#1075). A privilege must never be decided by a
    /// string the MODEL wrote — the label is free text the caller supplies and
    /// defaults to `"sub-agent"` — so the plan path now sets this typed field
    /// deliberately and every consumer reads the field, never the label.
    ///
    /// `#[serde(default)]` = `false`: a grant persisted before this field
    /// existed belongs to an ordinary child, which is exactly the narrow
    /// reading. Widening it would resurrect the very hole this closes.
    #[serde(default)]
    pub plan_review: bool,
}

impl AgentGrant {
    /// Construct a grant. `plan_review` defaults to `false` — the narrow
    /// reading — because every caller except the plan-review path wants an
    /// ordinary child; that one path calls [`Self::plan_review_worker`].
    pub fn new(read_only: bool, include_brain: bool, allow_nested: bool) -> Self {
        Self {
            read_only,
            include_brain,
            allow_nested,
            plan_review: false,
        }
    }

    /// The grant for the plan-review worker (#155): the single child that may
    /// write while its parent is Editing. Deliberately a NAMED constructor so
    /// the exception is one deliberate call, not a label comparison that any
    /// spawn could satisfy by guessing a string.
    pub fn plan_review_worker(read_only: bool, include_brain: bool, allow_nested: bool) -> Self {
        Self {
            plan_review: true,
            ..Self::new(read_only, include_brain, allow_nested)
        }
    }

    /// The pre-#852 grant, assumed for records written before the field
    /// existed. Widest of the three flags off, nesting on — i.e. exactly what
    /// `SubAgent::new` used to fall back to. `plan_review` stays `false`: a
    /// legacy record is not the plan-review worker, and reading it as one
    /// would grant write access during Editing to a child that never had it.
    pub fn legacy() -> Self {
        Self::new(false, false, true)
    }
}

/// Persisted status of one unit of detached work.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkStatus {
    pub id: String,
    #[serde(default)]
    pub kind: WorkKind,
    /// The session recorded at spawn. For agents this is what recovery
    /// routes the interruption report by (the pre-#26 `parent_session_id`
    /// value); for commands, the owning session.
    pub session_id: String,
    /// The session that spawned this agent (#110). `None` for legacy files
    /// written before the field existed and for detached commands. The
    /// boot-resume path uses it to deliver a revived agent's result to the
    /// session that is waiting on it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_session_id: Option<String>,
    pub label: String,
    /// The work itself: the shell command for [`WorkKind::Command`], the
    /// prompt for [`WorkKind::Agent`].
    pub task: String,
    /// RFC3339 time of spawn.
    pub spawned_at: String,
    pub state: WorkState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub progress: Option<ProgressSnapshot>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finish: Option<WorkFinish>,
    /// The permissions the agent was spawned with (#852). `None` for
    /// commands and for records written before the field existed — read it
    /// through [`Self::effective_grant`], never directly.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grant: Option<AgentGrant>,
    /// Absolute path of the run's captured stdout (#692). `None` for agents
    /// and for records written before the field existed.
    ///
    /// The path is what makes a live run reachable: before it, a detached
    /// command had a status file under a UUID the agent was never told, so
    /// nothing could read the output while it was still being produced.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_out: Option<String>,
    /// Absolute path of the run's captured stderr (#692). Same contract as
    /// [`Self::output_out`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_err: Option<String>,
    /// The spawned shell's pid (#692), so a reader can tell a live run from a
    /// dead one without a registry lookup — the registry is in-memory and does
    /// not survive a restart, the status file does.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
    /// Branch of the private worktree cut for this agent (#960), if one was
    /// cut. `None` for commands, for agents that ran in the parent's directory,
    /// and for records written before the field existed.
    ///
    /// A parent pays for a child's work and cannot otherwise review it while it
    /// is in progress: the branch and path were derived at spawn and then
    /// discarded, so the only way to find the tree was to guess the naming
    /// scheme.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree_branch: Option<String>,
    /// Absolute path of the worktree named by [`Self::worktree_branch`] (#960).
    /// Same contract.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree_path: Option<String>,
    /// The commit that worktree was cut from (#1206).
    ///
    /// The ONE field of a child's checkout that is not recoverable from the
    /// tree itself: `path` and `branch` come from `worktree::paths`, `repo`
    /// from `git rev-parse --git-common-dir`, but the cut point exists nowhere
    /// on disk once the spawn that read it has exited. Without it a resumed
    /// child's handle cannot answer "did this tree gain work?", and
    /// `has_work()`'s `_ => true` arm then reports every clean resumed tree as
    /// holding changes — a fabricated claim about a clean tree.
    ///
    /// Recorded at spawn from the SAME `SubagentWorktree` the child's working
    /// directory comes from, never from a second `rev-parse` (#960's
    /// discipline, one field further). `None` for commands, for agents that ran
    /// in the parent's directory, and for records written before the field
    /// existed — a legacy record keeps today's over-cautious behaviour rather
    /// than inventing a base.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree_base: Option<String>,
    /// The plan session this agent was DELEGATED (#1182/#1186), if any.
    ///
    /// Persisted because the delegation outlives the process that granted it:
    /// `delegated_to` lives in the plan JSON, so after a restart the lease is
    /// still live and the owner is still locked out of `plan start`/`complete`.
    /// A resumed child that finished therefore has to be able to RELEASE it,
    /// and this is the only place that remembers which plan it holds — the
    /// roster is in memory and does not survive the restart that makes the
    /// release necessary.
    ///
    /// A `String`, like [`Self::parent_session_id`]: the plan's session UUID,
    /// parsed by the reader. `None` for every non-delegated child.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan_session: Option<String>,
}

impl WorkStatus {
    /// Create a sub-agent status in `Pending` state and write the JSON file
    /// (#1038).
    pub fn new_agent(
        id: &str,
        label: &str,
        session_id: &str,
        prompt: &str,
        parent_session_id: Option<&str>,
        grant: Option<&AgentGrant>,
    ) -> std::io::Result<Self> {
        ensure_dir()?;
        let status = Self {
            id: id.to_string(),
            kind: WorkKind::Agent,
            session_id: session_id.to_string(),
            parent_session_id: parent_session_id.map(str::to_string),
            label: label.to_string(),
            task: prompt.to_string(),
            spawned_at: now_rfc3339(),
            state: WorkState::Pending,
            progress: None,
            finish: None,
            grant: grant.copied(),
            output_out: None,
            output_err: None,
            pid: None,
            worktree_branch: None,
            worktree_path: None,
            worktree_base: None,
            plan_session: None,
        };
        status.write()?;
        Ok(status)
    }

    /// Create a detached-command status in `Running` state and write the
    /// JSON file (#1160). A command goes straight to work — no Pending
    /// phase — and it never enters `AwaitingInput`.
    pub fn new_command(
        id: &str,
        session_id: &str,
        label: &str,
        command: &str,
        paths: CommandPaths,
    ) -> std::io::Result<Self> {
        ensure_dir()?;
        // The stream directory is created on the spawn path, not by the first
        // reader, so the recorded paths are valid from the instant they are
        // recorded. An absent file and an empty one are indistinguishable to a
        // reader, and only one of them means "this run never existed" (#692).
        ensure_runs_dir()?;
        let status = Self {
            id: id.to_string(),
            kind: WorkKind::Command,
            session_id: session_id.to_string(),
            label: label.to_string(),
            task: command.to_string(),
            spawned_at: now_rfc3339(),
            state: WorkState::Running,
            progress: None,
            finish: None,
            grant: None,
            output_out: recorded_path(paths.output_out),
            output_err: recorded_path(paths.output_err),
            pid: paths.pid,
            worktree_branch: None,
            worktree_path: None,
            worktree_base: None,
            parent_session_id: None,
            plan_session: None,
        };
        status.write()?;
        Ok(status)
    }

    /// Rewrite a command record with exit information (#1160). Falls back
    /// to a minimal fresh record if the spawn write never landed.
    pub fn finish_command(
        id: &str,
        session_id: &str,
        label: &str,
        command: &str,
        exit: CommandExit,
    ) -> std::io::Result<()> {
        let mut status = Self::read(id).unwrap_or_else(|| Self {
            id: id.to_string(),
            kind: WorkKind::Command,
            session_id: session_id.to_string(),
            label: label.to_string(),
            task: command.to_string(),
            spawned_at: now_rfc3339(),
            state: WorkState::Running,
            progress: None,
            finish: None,
            grant: None,
            // The spawn write may have failed (best-effort by design), and the
            // stream paths are not recoverable from the exit information. Left
            // `None` rather than guessed: a fabricated path that 404s is worse
            // than an explicit absence, because the reader cannot tell it apart
            // from a run whose files were swept (#692).
            output_out: None,
            output_err: None,
            pid: None,
            worktree_branch: None,
            worktree_path: None,
            worktree_base: None,
            parent_session_id: None,
            plan_session: None,
        });
        status.state = if exit.success {
            WorkState::Completed
        } else {
            WorkState::Failed
        };
        let mut finish = finish_now();
        finish.success = Some(exit.success);
        finish.code = Some(exit.code);
        // Stamped from the caller that KNEW, never re-derived from `code`:
        // `137` is produced by a ceiling kill, an OOM kill and a literal
        // `exit 137` alike (#786).
        finish.cause = Some(exit.cause);
        finish.elapsed_secs = Some(exit.elapsed_secs);
        finish.output_bytes = Some(exit.output_bytes);
        status.finish = Some(finish);
        status.write()
    }

    /// Transition to `Running`.
    pub fn mark_running(&mut self) -> std::io::Result<()> {
        self.state = WorkState::Running;
        self.write()
    }

    /// Start a NEW round on this record (#1080).
    ///
    /// A resume continues the same agent in the same session, but the previous
    /// round's terminal record is stale the moment the new round begins:
    /// `state: Completed` plus the previous round's `output_full` reads to every
    /// disk-based surface (`task_output`, `tasks_list`, `agent_progress`) as
    /// "this round produced that output". Measured on this box 2026-11-28, that
    /// is precisely what a parent was handed — the prior round's report
    /// presented as the answer to the new question, a silent wrong answer
    /// rather than a crash.
    ///
    /// So the state returns to `Running` and the `finish` stamp is CLEARED,
    /// `output_full` with it. Clearing the stamp is also what puts the record
    /// back on the unfinished retention schedule, so a resumed child killed by
    /// a restart reads `Interrupted` — the truth — instead of a completed round
    /// that ended before the resume ever happened.
    pub fn begin_round(&mut self) -> std::io::Result<()> {
        self.state = WorkState::Running;
        self.finish = None;
        self.write()
    }

    /// Record the private worktree cut for this agent (#960, #1206).
    ///
    /// Written at spawn, because the tree exists from the child's first turn
    /// and a parent may want to read it while the child is still working. The
    /// branch, path and base all come from the spawn site's one worktree cut,
    /// so this method stores them without re-deriving any of them — a second
    /// `rev-parse` could disagree with the tree the child actually got.
    ///
    /// `base` is `Option<&str>` rather than a `String` because a cut tree whose
    /// HEAD could not be read is a real (if rare) outcome, and recording a
    /// guessed base would be worse than recording none: the base is what
    /// decides keep-vs-remove on a resume (#1206), and a wrong one removes a
    /// tree that holds work.
    pub fn record_worktree(
        &mut self,
        branch: &str,
        path: &std::path::Path,
        base: Option<&str>,
    ) -> std::io::Result<()> {
        self.worktree_branch = Some(branch.to_string());
        self.worktree_path = Some(path.display().to_string());
        self.worktree_base = base.map(str::to_string);
        self.write()
    }

    /// Record the plan this agent was DELEGATED (#1186), so a resumed child can
    /// release the lease its original process granted.
    ///
    /// Written at spawn beside the worktree, for the same reason: the value is
    /// derived at the call site and the child outlives the process that knew
    /// it. Best-effort — a failed write costs the release, not the work.
    pub fn record_plan_session(&mut self, plan_session: &str) -> std::io::Result<()> {
        self.plan_session = Some(plan_session.to_string());
        self.write()
    }

    /// Park at a round boundary awaiting follow-up input (#1183). Mirrors
    /// `SubAgentManager::mark_awaiting_input`: before this the file kept
    /// reading `Running` with no finish while the agent sat idle, so audits
    /// kept waiting on work that was already finished
    /// (`state: "Running"` on a parked agent, #1183). No finish is stamped —
    /// this is not a terminal state, and flipping back via
    /// [`Self::mark_running`] when input arrives is a normal transition.
    pub fn mark_awaiting_input(&mut self) -> std::io::Result<()> {
        self.state = WorkState::AwaitingInput;
        self.write()
    }

    /// Update the progress snapshot after each tool-loop iteration or tool execution (#155).
    ///
    /// The read-modify-write is INTERNAL, and that is the point (#862 step 10).
    /// `tool_count` is owned by whoever last wrote it — the progress callback
    /// writes it through its own fresh read — so merging from the caller's
    /// stale copy would reset it to 0 at every round boundary. That requirement
    /// used to live only in a comment at each call site, and a caller who
    /// forgot it silently lost the count; re-reading here makes the merge
    /// impossible to get wrong, and leaves the handle matching the disk so the
    /// caller's next write starts from what is actually there.
    pub fn update_progress(
        &mut self,
        iteration: usize,
        last_tool: Option<String>,
        last_event: Option<String>,
    ) -> std::io::Result<()> {
        self.reload();
        let prev_tool_count = self.progress.as_ref().map(|p| p.tool_count).unwrap_or(0);
        self.progress = Some(ProgressSnapshot {
            iteration,
            tool_count: prev_tool_count,
            last_tool,
            last_event,
            updated_at: Some(now_rfc3339()),
        });
        self.write()
    }

    /// Update the progress snapshot with explicit tool execution count (#155).
    pub fn update_progress_tool_count(
        &mut self,
        iteration: usize,
        tool_count: usize,
        last_tool: Option<String>,
        last_event: Option<String>,
    ) -> std::io::Result<()> {
        self.progress = Some(ProgressSnapshot {
            iteration,
            tool_count,
            last_tool,
            last_event,
            updated_at: Some(now_rfc3339()),
        });
        self.write()
    }

    /// Mark the work completed with the COMPLETE final output (#147).
    pub fn mark_completed(&mut self, output_full: String) -> std::io::Result<()> {
        self.state = WorkState::Completed;
        let mut finish = finish_now();
        finish.output_full = Some(output_full);
        // #1205: the evidence was stamped BEFORE this transition, so it is
        // carried onto the new stamp rather than dropped by it.
        self.carry_evidence(&mut finish);
        self.finish = Some(finish);
        self.write()
    }

    /// Mark the work stopped by its parent through `stop_agent`.
    ///
    /// Deliberately writes no `output_full`: a stopped round's fragment is not
    /// a result, and storing it would let `task_output` hand a caller the very
    /// piece of work it just cancelled. No `error` either — nothing went
    /// wrong, so asserting a fault would be a second lie. The finish stamp is
    /// what puts the file on the terminal retention schedule instead of the
    /// unfinished one.
    pub fn mark_cancelled(&mut self) -> std::io::Result<()> {
        self.state = WorkState::Cancelled;
        let mut finish = finish_now();
        self.carry_evidence(&mut finish);
        self.finish = Some(finish);
        self.write()
    }

    /// Mark the work failed with an error message.
    pub fn mark_failed(&mut self, error: String) -> std::io::Result<()> {
        self.state = WorkState::Failed;
        let mut finish = finish_now();
        finish.error = Some(error);
        self.carry_evidence(&mut finish);
        self.finish = Some(finish);
        self.write()
    }

    /// Mark the work interrupted by a restart.
    ///
    /// A finish is stamped so [`cleanup_stale`] can age the file out on the
    /// same schedule as any other terminal state. Its `error` carries the
    /// reason rather than being left empty, so anything reading the file can
    /// tell a restart apart from a genuine failure. The wording is
    /// kind-aware but keeps the exact agent sentence from before #26.
    pub fn mark_interrupted(&mut self) -> std::io::Result<()> {
        self.state = WorkState::Interrupted;
        let subject = match self.kind {
            WorkKind::Command => "this command",
            WorkKind::Agent => "this agent",
        };
        let mut finish = finish_now();
        finish.error = Some(format!(
            "OpenCrabs restarted while {subject} was running, so it was killed before finishing"
        ));
        self.carry_evidence(&mut finish);
        self.finish = Some(finish);
        self.write()
    }

    /// Record what the harness observed on this round (#1205).
    ///
    /// Called BEFORE the terminal transition, so the field is durable whichever
    /// of the exit paths settles the record — including a path whose terminal
    /// write is SKIPPED because the record already reads `Completed`
    /// (`mark_completed_on_disk`'s idempotence guard). Stamping after the
    /// transition would silently lose the evidence on exactly that path.
    ///
    /// A record with no finish yet gets one: `evidence` lives inside
    /// `WorkFinish`, and inventing a whole terminal stamp here would be a lie
    /// about the state. `completed_at` on a non-terminal record is never read
    /// as an outcome — [`is_stale`] short-circuits a live agent before it looks
    /// at any finish, and every other reader keys off `state`.
    pub fn stamp_evidence(&mut self, evidence: ChildEvidence) -> std::io::Result<()> {
        self.finish.get_or_insert_with(finish_now).evidence = Some(evidence);
        self.write()
    }

    /// Carry evidence already stamped on this record onto a FRESH terminal
    /// stamp (#1205).
    ///
    /// Every terminal writer builds a new `WorkFinish` from [`finish_now`], so
    /// without this the evidence [`Self::stamp_evidence`] just made durable
    /// would be dropped by the very next write — the ordering in the run loop's
    /// exit block only works if the terminal writers preserve the field.
    fn carry_evidence(&mut self, finish: &mut WorkFinish) {
        if let Some(prev) = self.finish.take() {
            finish.evidence = prev.evidence;
        }
    }

    /// Read the persisted status for a work item, if the file exists.
    pub fn read(id: &str) -> Option<Self> {
        let path = status_path(id);
        if !path.exists() {
            return None;
        }
        let data = fs::read_to_string(&path).ok()?;
        serde_json::from_str(&data).ok()
    }

    /// The grant this record carries, falling back to [`AgentGrant::legacy`]
    /// for records written before #852 (#852).
    ///
    /// One reader, so "no grant recorded" can never be mistaken for "no
    /// permissions": the fallback is the pre-#852 behaviour, which is what such
    /// a record was actually produced under.
    pub fn effective_grant(&self) -> AgentGrant {
        self.grant.unwrap_or_else(AgentGrant::legacy)
    }

    /// Re-read this handle from disk, returning whether the file was there
    /// (#187 D2).
    ///
    /// A `WorkStatus` is a SNAPSHOT, not a live view: `read` is called once and
    /// every later write re-serialises whatever that copy held. That becomes a
    /// clobber as soon as a second writer updates the same file.
    ///
    /// `update_progress` therefore re-reads internally rather than trusting the
    /// caller to do it (#862 step 10): the merge that keeps another writer's
    /// `tool_count` belongs to the method that performs it, not to a comment at
    /// each call site. Use this directly only when a caller genuinely needs the
    /// fresh record before deciding what to write.
    ///
    /// A vanished file leaves the handle untouched: the caller is mid-write on
    /// a status the sweep may have aged out, and blanking the handle would turn
    /// a missing file into a wrong one.
    pub fn reload(&mut self) -> bool {
        match Self::read(&self.id) {
            Some(fresh) => {
                *self = fresh;
                true
            }
            None => false,
        }
    }

    /// Seconds since this work item spawned (#155). Drives the plan-review
    /// progress clock — the same wall-clock shape the flow chrome footer
    /// already uses, so the review note reads like a turn's own footer rather
    /// than inventing a second time format. `None` when `spawned_at` is
    /// unparseable or lies in the future, so a caller renders NO clock instead
    /// of a wrong one.
    pub fn elapsed_secs(&self) -> Option<u64> {
        let spawned = chrono::DateTime::parse_from_rfc3339(&self.spawned_at).ok()?;
        let secs = (chrono::Utc::now() - spawned.with_timezone(&chrono::Utc)).num_seconds();
        u64::try_from(secs).ok()
    }

    /// Persist status to disk. Uses atomic rename for crash safety.
    ///
    /// The NAME is chosen once per run (#991). A command's first write puts the
    /// session in the file name; every later write — including one that follows
    /// a legacy `<id>.json` an older binary wrote — lands on the path that
    /// already exists, so a run never ends up with two records. [`status_path_for`]
    /// is the only place that decides, and it decides by looking at the disk.
    fn write(&self) -> std::io::Result<()> {
        let path = match self.kind {
            WorkKind::Command => status_path_for(&self.session_id, &self.id),
            WorkKind::Agent => status_path(&self.id),
        };
        ensure_dir()?;
        let tmp = path.with_extension("json.tmp");
        let data = serde_json::to_string_pretty(self).map_err(std::io::Error::other)?;
        let mut f = fs::File::create(&tmp)?;
        f.write_all(data.as_bytes())?;
        f.sync_all()?;
        fs::rename(&tmp, &path)?;
        // Only a session-qualified name belongs in the index; a legacy path is
        // found by the resolver's direct hit before the index is ever consulted.
        if matches!(self.kind, WorkKind::Command) && path != legacy_status_path(&self.id) {
            remember_session_name(&self.id, &path);
        }
        Ok(())
    }

    /// List all known status files (by work id).
    pub fn list_all() -> std::io::Result<Vec<String>> {
        let dir = status_dir();
        if !dir.exists() {
            return Ok(Vec::new());
        }
        let mut ids = Vec::new();
        for entry in fs::read_dir(&dir)? {
            let entry = entry?;
            if let Some(name) = entry.file_name().to_str()
                && let Some(id) = name.strip_suffix(".json")
            {
                ids.push(id.to_string());
            }
        }
        ids.sort();
        Ok(ids)
    }
}

/// What an installed index holds: the status dir it describes, plus
/// `child session id` → `status-file id`.
type AgentIndex = (PathBuf, HashMap<String, String>);

/// Boot-built index of mid-flight sub-agent files (#848).
///
/// The directory is part of the value on purpose. An index may only answer for
/// the directory it was built from, so a test that points [`status_dir`] at a
/// throwaway dir can never be answered out of another test's snapshot: a
/// mismatch reads as "no index", which falls back to the walk. That is what
/// keeps a process-global map safe beside the thread-local test override.
static AGENT_INDEX: RwLock<Option<AgentIndex>> = RwLock::new(None);

/// Record the session→run map the boot pass built (#848).
///
/// Called once, by `reconcile_orphaned_agents`,
/// which has just read every agent file anyway — so the map costs nothing
/// there and saves the boot-resume path a second walk of the status dir. A
/// duplicated child session keeps the file the pass saw last; one session has
/// one sub-agent in practice.
///
/// **The map must be COMPLETE for the status dir, not merely the files the
/// caller touched.** A miss is final once an index describes the current dir,
/// so an index built from a subset silently reports "no such run" for every
/// session outside it.
///
/// The caller's obligation is therefore exact, and the earlier wording of this
/// comment got it wrong (#1158): the map must hold every record for which
/// [`WorkStatus::is_revivable_agent`] is true — NOT the set of records the
/// orphan pass interrupted. Those two sets are not the same. A record the
/// previous process stamped `Interrupted` on its way down (the shutdown drain
/// does exactly this) is already terminal, so the orphan pass never collects
/// it; it is nonetheless precisely what [`WorkStatus::find_agent_by_session`]
/// exists to return. An index built from the orphan list alone was empty on
/// every boot that followed a clean shutdown, and "a miss is final" turned that
/// into a missed revive.
pub fn install_agent_index(index: HashMap<String, String>) {
    let mut slot = AGENT_INDEX.write().unwrap_or_else(|e| e.into_inner());
    *slot = Some((status_dir(), index));
}

/// The indexed run id for `session_id`, when an index describes the CURRENT
/// status dir.
///
/// `None` means "no index answers here, walk instead"; `Some(None)` means the
/// index answered and does not know this session.
fn indexed_agent_id(session_id: &str) -> Option<Option<String>> {
    let slot = AGENT_INDEX.read().unwrap_or_else(|e| e.into_inner());
    match slot.as_ref() {
        Some((dir, index)) if *dir == status_dir() => Some(index.get(session_id).cloned()),
        _ => None,
    }
}

impl WorkStatus {
    /// Find a sub-agent status whose **child** session is `session_id` and
    /// whose outcome is not yet decided (#110).
    ///
    /// The boot-resume path uses this to recognize a revived sub-agent
    /// session: its result must go to the spawning session, not to the
    /// recorded channel. `Interrupted` files qualify on purpose — upstream
    /// reconciliation marks the file at boot, before the resumed session
    /// finishes — as do `Running`/`Pending`/`AwaitingInput`. `None` for
    /// unknown, outcome-terminal (`Completed`/`Failed`), or non-agent work —
    /// those keep the existing resume behavior.
    ///
    /// Consults [`install_agent_index`]'s boot-built map first, so a resumed
    /// session costs one file read instead of a walk of the whole status dir
    /// (~25k files on a long-lived host, #848). The walk survives as the
    /// no-index path: it is what answers before boot recovery has run, and in
    /// tests that point the status dir at a throwaway directory.
    ///
    /// A miss is FINAL while an index describes this dir — no walk. That is
    /// only sound if the index covers **every record this function could
    /// match**, and [#1158] measured a case where it did not: the index used to
    /// be built from the reconcile pass's *orphans* (`!state.is_terminal()`),
    /// which EXCLUDES `Interrupted`, while this lookup ACCEPTS `Interrupted` —
    /// the very state revive exists to find. A clean shutdown stamps
    /// `Interrupted` itself (`spawn.rs`'s drain), so the next boot's pass found
    /// nothing to interrupt, installed an empty index, and answered "no such
    /// run" for a record sitting on disk. The two predicates are now one
    /// ([`Self::is_revivable_agent`]) so they cannot drift apart again.
    ///
    /// A caller that runs after agents were created in this same process must
    /// re-install the index rather than read a miss as absence.
    pub fn find_agent_by_session(session_id: &str) -> Option<WorkStatus> {
        if let Some(indexed) = indexed_agent_id(session_id) {
            let status = Self::read(&indexed?)?;
            // Re-checked, never trusted: the file may have reached a terminal
            // state after the index was built.
            return (status.session_id == session_id && status.is_revivable_agent())
                .then_some(status);
        }
        let ids = Self::list_all().ok()?;
        ids.into_iter()
            .filter_map(|id| Self::read(&id))
            .find(|s| s.session_id == session_id && s.is_revivable_agent())
    }

    /// Whether this record is one [`Self::find_agent_by_session`] can return at
    /// all, ignoring which session is being asked about.
    ///
    /// This is the SINGLE definition of that set, and it has two callers that
    /// must agree: the lookup itself, and the boot index build in `reconcile`
    /// (#1158). They disagreed once — the index was built from the reconcile
    /// pass's orphans (`!state.is_terminal()`), while the lookup accepted
    /// `Interrupted`, which `is_terminal()` includes. On any boot after a clean
    /// shutdown the two sets were disjoint on exactly the state that matters,
    /// and the index's "a miss is final" rule turned that into a miss.
    ///
    /// `Interrupted` qualifies on purpose. It is terminal in the sense that
    /// nothing is executing the work any more, but it is NOT a decided
    /// outcome: it is the state a restart leaves behind and the state a revive
    /// picks up. `Completed`/`Failed`/`Cancelled` are decided, and a decided
    /// record must never be revived — that is why they are the exclusion,
    /// rather than [`WorkState::is_terminal`].
    pub fn is_revivable_agent(&self) -> bool {
        matches!(self.kind, WorkKind::Agent)
            && !matches!(
                self.state,
                WorkState::Completed | WorkState::Failed | WorkState::Cancelled
            )
    }

    /// Finalize the detached-COMMAND status files a restart left `Running`
    /// (#111 follow-up, Part D).
    ///
    /// `report_interrupted`
    /// accounts for a killed command through its DB row and notifies the
    /// owning session, but it never rewrites the status FILE — so every
    /// restart-killed command left a file reading `Running` forever, and
    /// every file reader (`tasks_list`, the waiter sweeps) saw work that no
    /// longer existed.
    ///
    /// `ids` is the index, and it is the reason this leg no longer reads the
    /// whole status dir (~25k files on a long-lived host, #848). A
    /// `background_tasks` row exists only while its command is believed to be
    /// running, so the rows that survive a boot ARE the commands the restart
    /// killed (`background_task`) — and the row id is
    /// the status-file id, because `background_tasks.rs` derives the file id
    /// from the same uuid it records.
    ///
    /// Two kinds of file are left alone by design: terminal files (nothing to
    /// fix), and a `Running` file whose row never landed. The spawn path logs
    /// that write failure as an error, and the 7-day status sweep bounds how
    /// long such a file can linger — the alternative is re-reading every file
    /// on every boot to catch a case the DB itself could not write.
    ///
    /// Deliberately emits NO notice: the DB-row path already reported the
    /// interruption, and a second notice would be a duplicate wake.
    /// Returns how many files were finalized.
    pub fn reconcile_stale_commands(ids: &[String]) -> usize {
        let mut finalized = 0usize;
        for id in ids {
            let Some(mut status) = Self::read(id) else {
                continue;
            };
            if status.kind == WorkKind::Command && status.state == WorkState::Running {
                match status.mark_interrupted() {
                    Ok(()) => finalized += 1,
                    Err(e) => tracing::warn!(
                        target: "background_task",
                        "Could not finalize stale command status '{id}': {e}"
                    ),
                }
            }
        }
        finalized
    }
}

// ── Legacy migration ─────────────────────────────────────────────────

/// On-disk schema of a pre-#26 sub-agent status file (`tmp/subagents/`).
#[derive(Deserialize)]
struct LegacySubagentStatus {
    id: String,
    label: String,
    parent_session_id: String,
    state: WorkState,
    prompt: String,
    started_at: String,
    #[serde(default)]
    progress: Option<ProgressSnapshot>,
    #[serde(default)]
    completed_at: Option<String>,
    #[serde(default)]
    error: Option<String>,
}

/// Move pre-#26 sub-agent status files from `legacy` into [`status_dir`],
/// converting them to the unified schema. Returns the number migrated.
///
/// Runs at startup before reconciliation, so an agent in flight across the
/// binary swap is still interrupted and reported (#1038): the dir changes
/// homes, the semantics must survive the upgrade.
pub fn migrate_legacy_dir(legacy: &Path) -> usize {
    let entries = match fs::read_dir(legacy) {
        Ok(entries) => entries,
        // No legacy dir = nothing to migrate — the common case.
        Err(_) => return 0,
    };
    let mut migrated = 0usize;
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().is_none_or(|e| e != "json") {
            continue;
        }
        let data = match fs::read_to_string(&path) {
            Ok(data) => data,
            Err(e) => {
                tracing::warn!(
                    target: "subagent",
                    "Could not read legacy sub-agent status file {}: {e}",
                    path.display()
                );
                continue;
            }
        };
        let old: LegacySubagentStatus = match serde_json::from_str(&data) {
            Ok(old) => old,
            Err(e) => {
                tracing::warn!(
                    target: "subagent",
                    "Could not parse legacy sub-agent status file {}: {e}",
                    path.display()
                );
                continue;
            }
        };
        if status_path(&old.id).exists() {
            // The unified dir already has a record for this id (written by
            // the new code): it is fresher by definition. Drop the duplicate.
            let _ = fs::remove_file(&path);
            continue;
        }
        let status = WorkStatus {
            id: old.id.clone(),
            kind: WorkKind::Agent,
            session_id: old.parent_session_id,
            parent_session_id: None,
            label: old.label,
            task: old.prompt,
            spawned_at: old.started_at,
            state: old.state,
            progress: old.progress,
            finish: old.completed_at.map(|completed_at| {
                let mut finish = WorkFinish {
                    completed_at,
                    success: None,
                    code: None,
                    elapsed_secs: None,
                    output_bytes: None,
                    error: None,
                    output_full: None,
                    // A legacy record predates #786 and never recorded why the
                    // run ended. `None` is "unknown", never "ordinary".
                    cause: None,
                    // A legacy record predates #1205: nothing observed it, so
                    // nothing is claimed about it.
                    evidence: None,
                };
                finish.error = old.error.clone();
                finish
            }),
            // A legacy record predates the persisted grant (#852). `None`
            // reads back as the pre-#852 behaviour via `effective_grant`, which
            // is exactly what this record was produced under.
            grant: None,
            // A legacy record is an AGENT's, and agents have neither capture
            // streams nor a process group (#692). `None`, not an empty string:
            // an empty path reads as a path and fails at open time with an
            // error indistinguishable from a swept run.
            output_out: None,
            output_err: None,
            pid: None,
            worktree_branch: None,
            worktree_path: None,
            worktree_base: None,
            plan_session: None,
        };
        match status.write() {
            Ok(()) => {
                let _ = fs::remove_file(&path);
                migrated += 1;
            }
            Err(e) => {
                // Leave the legacy file in place: a retry on the next boot
                // beats a silent loss of a possibly-stranded agent.
                tracing::warn!(
                    target: "subagent",
                    "Could not migrate legacy sub-agent status {} into the unified dir: {e}",
                    old.id
                );
            }
        }
    }
    if migrated > 0 {
        // Best effort: drop the legacy dir once it is empty.
        let _ = fs::remove_dir(legacy);
    }
    migrated
}

// ── Auto-cleanup ─────────────────────────────────────────────────────

/// The two retention windows the status sweep judges against (#849).
///
/// The split exists because the two kinds of record have different readers, not
/// because one is more valuable. A finished COMMAND's record is read at most
/// once — by the boot pass that finalizes it (#848) — and never again, so it
/// ages out on the short window. A sub-agent's record backs revived routing
/// ([`WorkStatus::find_agent_by_session`]) and is a rounding error in
/// population, so it keeps the long one.
///
/// A `None` age means "keep forever" and is expressed as a cutoff at
/// [`SystemTime::UNIX_EPOCH`]: nothing is older than the beginning of time, so
/// that kind is never swept. That is the same answer the row prunes give a `0`,
/// and it is the safe one — a zero is an operator saying "do not delete".
#[derive(Debug, Clone, Copy)]
pub struct StaleWindows {
    /// Files belonging to finished detached commands.
    pub command: SystemTime,
    /// Files belonging to sub-agents.
    pub agent: SystemTime,
}

impl StaleWindows {
    /// Build both cutoffs from two optional ages.
    pub fn from_ages(command_age: Option<Duration>, agent_age: Option<Duration>) -> Self {
        let now = SystemTime::now();
        let cutoff = |age: Option<Duration>| {
            age.and_then(|age| now.checked_sub(age))
                .unwrap_or(SystemTime::UNIX_EPOCH)
        };
        Self {
            command: cutoff(command_age),
            agent: cutoff(agent_age),
        }
    }

    /// One window for both kinds — the pre-#849 behaviour, and what a caller
    /// that is not about the split wants.
    pub fn uniform(age: Duration) -> Self {
        Self::from_ages(Some(age), Some(age))
    }

    /// The cutoff that applies to one kind of work.
    fn cutoff_for(&self, kind: &WorkKind) -> SystemTime {
        match kind {
            WorkKind::Command => self.command,
            WorkKind::Agent => self.agent,
        }
    }
}

/// The two staleness windows, resolved from the live config (#849, #1081).
///
/// `Config::current()` is an `Arc` clone of the in-memory mirror — zero disk IO
/// — so this is safe on the blocking pool the sweep runs on, and it picks up a
/// config the watcher refreshed since the process started.
///
/// A resolved `0` means "keep forever". [`StaleWindows::from_ages`] expresses
/// that as a cutoff at `UNIX_EPOCH`, which nothing is older than, so a zero is
/// an operator saying "do not delete" rather than "delete everything".
///
/// # Why it lives here and not at the call site (#1081)
///
/// Retention used to be resolved inside the boot reconcile pass, which was the
/// only caller. Now that the periodic maintenance sweep owns the sweep, a second
/// copy of this resolution would be a second place for the two windows to drift
/// — and the pair is load-bearing: a command record read once and an agent
/// record read on revival age out on deliberately different schedules.
pub fn stale_windows_from_config() -> StaleWindows {
    let command_age = retention_age(crate::host::host().command_retention_days());
    let agent_age = retention_age(crate::host::host().agent_retention_days());
    StaleWindows::from_ages(command_age, agent_age)
}

/// `days` as an age, or `None` for "keep forever" when it is zero.
fn retention_age(days: u32) -> Option<Duration> {
    match days {
        0 => None,
        days => Some(Duration::from_secs(u64::from(days) * 24 * 60 * 60)),
    }
}

/// How long a record survives in the archive AFTER it leaves the live set.
///
/// The two stages answer different questions, so they get different clocks. The
/// live window asks "is this still worth reading on every pass?" and is measured
/// in days; the archive horizon asks "might someone still ask what this run did?"
/// and is measured in weeks. Collapsing them would either keep the live directory
/// bloated or destroy history as soon as it stopped being hot.
///
/// Thirty days is chosen to outlive every question the archive is for — a
/// regression report, a "what happened to that child" after a weekend — while
/// still bounding the tree. It is a constant rather than config on purpose: a
/// knob nobody tunes is a knob that drifts from its documentation.
const ARCHIVE_GRACE_DAYS: u32 = 30;

/// The eviction horizon: each kind's live window extended by [`ARCHIVE_GRACE_DAYS`].
///
/// Resolved from the same config as [`stale_windows_from_config`], so a kind set
/// to "keep forever" (age `0`) stays un-evictable here too — the `None` age
/// propagates to a `UNIX_EPOCH` cutoff, which no bucket can precede.
pub fn archive_horizons_from_config() -> StaleWindows {
    let extend = |days: u32| {
        retention_age(days)
            .map(|age| age + Duration::from_secs(u64::from(ARCHIVE_GRACE_DAYS) * 24 * 60 * 60))
    };
    StaleWindows::from_ages(
        extend(crate::host::host().command_retention_days()),
        extend(crate::host::host().agent_retention_days()),
    )
}

/// The archive root: a subdirectory of the status directory.
///
/// It lives INSIDE [`status_dir`] on purpose. `status_dir` resolves through the
/// `test_override` seam, so a bucket written under it inherits that isolation
/// for free — a test that points the status dir at a scratch directory can
/// never drop a bucket into the real home.
///
/// Every reader that walks the status directory is already name-filtered: the
/// boot pass takes only [`is_agent_status_file_name`], and the sweep below takes
/// only `extension() == "json"`. A directory called `archive` satisfies neither,
/// so the buckets are invisible to both walks without one extra stat.
pub fn archive_dir() -> PathBuf {
    status_dir().join("archive")
}

/// One archive bucket: `<archive>/<kind>/<YYYY-MM-DD>/`.
///
/// The KIND is part of the path because the two kinds age out on different
/// windows (#849). A shared tree would have to re-derive each file's kind at
/// eviction time — exactly the per-file work this design exists to delete.
///
/// The DAY, not the month, is the unit. A command record's window is two days,
/// so a month bucket would hold roughly two weeks of already-expired records and
/// could not be destroyed until its youngest member aged out. A day bucket is
/// one `remove_dir_all` per kind per day: still O(days) rather than O(files),
/// which is the whole point.
fn archive_bucket(kind: WorkKind, day: &str) -> PathBuf {
    archive_dir()
        .join(match kind {
            WorkKind::Command => "command",
            WorkKind::Agent => "agent",
        })
        .join(day)
}

/// The `YYYY-MM-DD` a record belongs to: its own `completed_at` when that
/// parses, else the file's mtime, else today.
///
/// The record's OWN stamp wins over the clock because the two answer different
/// questions. A record swept today may have finished last week — its mtime is
/// the instant the sweep touched it, which would file every old record into
/// today's bucket and destroy the archive's only useful property, that a bucket
/// is a date. The mtime is the fallback for the one shape that has no stamp: a
/// terminal record that never finished, or a file that will not parse.
fn archive_day(status: Option<&WorkStatus>, path: &Path) -> String {
    if let Some(ts) = status
        .and_then(|s| s.finish.as_ref())
        .map(|f| f.completed_at.as_str())
        && let Ok(dt) = chrono::DateTime::parse_from_rfc3339(ts)
    {
        return dt.format("%Y-%m-%d").to_string();
    }
    let when = path
        .metadata()
        .and_then(|m| m.modified())
        .unwrap_or_else(|_| SystemTime::now());
    // Explicit seconds rather than a `SystemTime → DateTime` conversion: the
    // latter lives behind chrono's `std` feature, and this crate opts into
    // `serde` alone. `from_timestamp` is plain arithmetic on the same instant.
    let secs = when
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    match chrono::DateTime::from_timestamp(secs as i64, 0) {
        Some(dt) => dt.format("%Y-%m-%d").to_string(),
        None => "1970-01-01".to_string(),
    }
}

/// The instant a bucket's day began, when its name is a date.
///
/// Reading the age from the NAME rather than the directory mtime is what makes
/// eviction deterministic and testable: a fixture can create `2020-01-01/` and
/// assert it goes, with no clock sampled and no backdating (this crate has no
/// `filetime`). It is also the honest reading — a bucket's name IS its date, so
/// a mtime that disagrees with it is the thing to distrust.
fn bucket_start(day: &str) -> Option<SystemTime> {
    let date = chrono::NaiveDate::parse_from_str(day, "%Y-%m-%d").ok()?;
    let naive = date.and_hms_opt(0, 0, 0)?;
    let secs: u64 = naive.and_utc().timestamp().try_into().ok()?;
    Some(SystemTime::UNIX_EPOCH + Duration::from_secs(secs))
}

/// Move one aged-out record — and the progress ledger that belongs to it — into
/// its archive bucket.
///
/// A MOVE, not a delete. Retention that destroys on the first pass cannot answer
/// "what did that run actually do", and the archive is what lets the live sweep
/// stop walking history while keeping the bytes available. Destruction is a
/// separate, later decision: [`evict_archive`].
///
/// The ledger travels with the record: a `.jsonl` is invisible to every sweep in
/// this module (`extension() == "json"`), so one left behind would accumulate
/// forever. A rename that fails is not fatal — the record has already moved, and
/// a stranded ledger is a smaller fault than a record that never left the live
/// set and is re-examined on every pass.
fn archive_record(path: &Path, kind: WorkKind, day: &str) -> std::io::Result<()> {
    let bucket = archive_bucket(kind, day);
    fs::create_dir_all(&bucket)?;
    let Some(name) = path.file_name() else {
        return Ok(());
    };
    fs::rename(path, bucket.join(name))?;
    if let Some(stem) = path.file_stem().and_then(|s| s.to_str()) {
        let ledger = progress_path(stem);
        if let Ok(ledger_name) = ledger.strip_prefix(status_dir()) {
            let target = bucket.join(ledger_name);
            if ledger.exists() {
                let _ = fs::rename(&ledger, target);
            }
        }
    }
    Ok(())
}

/// Destroy whole archive buckets that have outlived `horizons`.
///
/// Returns `(buckets_removed, files_removed)`. The file count is taken from the
/// listing BEFORE the removal, so it reports what was actually there rather than
/// what the walk happened to see.
///
/// A bucket goes when the day it NAMES began before that kind's horizon — see
/// [`bucket_start`] for why the name and not the mtime. One `remove_dir_all` per
/// bucket replaces one parse per record: on the status directory that motivated
/// this leg (18,213 records, **752 s** to parse end to end) the archive turns
/// eviction into a walk of a few dozen directories.
///
/// `horizons` is a [`StaleWindows`] because the shape is the same one the live
/// sweep uses — two cutoffs, selected by kind — and reusing it keeps the per-kind
/// split in a single type rather than inventing a second, drift-prone pair.
pub fn evict_archive(horizons: StaleWindows) -> std::io::Result<(usize, usize)> {
    let root = archive_dir();
    if !root.exists() {
        return Ok((0, 0));
    }

    let mut buckets = 0usize;
    let mut files = 0usize;

    for kind_entry in fs::read_dir(&root)? {
        let kind_path = kind_entry?.path();
        if !kind_path.is_dir() {
            continue;
        }
        // The directory name is the kind; an unrecognised one is skipped rather
        // than guessed at, because guessing would pick a window to destroy under.
        let kind = match kind_path.file_name().and_then(|n| n.to_str()) {
            Some("command") => WorkKind::Command,
            Some("agent") => WorkKind::Agent,
            _ => continue,
        };
        let cutoff = horizons.cutoff_for(&kind);

        for day_entry in fs::read_dir(&kind_path)? {
            let day_path = day_entry?.path();
            if !day_path.is_dir() {
                continue;
            }
            let Some(day) = day_path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            // A bucket whose name will not parse is left alone: without a date
            // there is no age, and destroying on an unknown age is the one
            // direction that loses data.
            let Some(start) = bucket_start(day) else {
                continue;
            };
            if start >= cutoff {
                continue;
            }
            let count = fs::read_dir(&day_path).map(|it| it.count()).unwrap_or(0);
            fs::remove_dir_all(&day_path)?;
            buckets += 1;
            files += count;
        }
    }

    Ok((buckets, files))
}

/// Move status files that have aged out into the archive: a live AGENT record
/// never, a terminal one on the window its KIND gets, and a terminal record with
/// no finish (or no parse) on its mtime. A `Running` COMMAND keeps the mtime
/// bound — see [`is_stale`] for why the guard stops at agents.
///
/// This function decides only what LEAVES the live directory; it no longer
/// decides what is destroyed. Destruction is [`evict_archive`], which runs on a
/// longer horizon and costs one `remove_dir_all` per day bucket instead of a
/// parse per record.
///
/// Scope is the STATUS directory (`tmp/detached`) only. Captured streams in
/// `tmp/runs` belong to [`sweep_stale_runs`], whose single owner is
/// `logging::cleanup_old_temp_files` (#848) — see the note at the end of this
/// function for why the duplicate came out.
///
/// # Who calls this (#1081)
///
/// The periodic maintenance sweep
/// (`MaintenanceService`), not the boot
/// reconcile pass. Retention does not depend on the process having just
/// started, and boot used to be its only trigger — so a daemon that stayed up
/// grew `tmp/detached` without bound and every restart paid the whole backlog
/// (294 s over 16,913 files on the host that filed #1081) while competing with
/// the boot recovery that had just revived children in the same directory.
pub fn cleanup_stale(windows: StaleWindows) -> std::io::Result<(usize, usize)> {
    let dir = status_dir();
    if !dir.exists() {
        return Ok((0, 0));
    }

    let mut scanned = 0usize;
    let mut removed = 0usize;

    for entry in fs::read_dir(&dir)? {
        let entry = entry?;
        let path = entry.path();
        if path.extension().is_none_or(|e| e != "json") {
            continue;
        }
        scanned += 1;

        // One parse, one decision. This was the same predicate the boot pass
        // applied while it still swept (#858); since #1081 the boot pass only
        // reconciles, so this is now the sole caller — and still the only place
        // the decision is made.
        let parsed = match fs::read_to_string(&path) {
            Ok(data) => serde_json::from_str::<WorkStatus>(&data).ok(),
            Err(_) => None,
        };
        let should_archive = is_stale(parsed.as_ref(), &path, windows);

        if should_archive {
            // The same parse answers both questions: whether the record leaves
            // (its state, its finish, its kind) and where it lands (its own
            // `completed_at`). Re-reading here would be a second parse of the
            // very file this loop is trying to stop paying for.
            let kind = parsed.as_ref().map_or(WorkKind::Agent, |s| s.kind);
            let day = archive_day(parsed.as_ref(), &path);
            archive_record(&path, kind, &day)?;
            removed += 1;
        }
    }

    // Captured streams of finished runs (#692) live in `runs_dir()`, a SIBLING
    // of the status dir, so the loop above never sees them — and the temp purge
    // deliberately does not recurse into subdirectories. They are NOT swept
    // here (#848): this leg used to run in BOTH this function and
    // `logging::cleanup_old_temp_files`, and both run on every boot
    // (`subagent/reconcile.rs` for this one, `main.rs` for the purge), so the
    // duplicate bought a second `readdir` of `tmp/runs` plus a `stat` per
    // capture on every start. That directory is the largest population on the
    // box (~52k files, 25.81 s cold on `ops`), which made the copy the most
    // expensive avoidable thing in a boot.
    //
    // `logging::cleanup_old_temp_files` is the remaining owner, and it is the
    // right one: it runs on every surface AND on every CLI invocation, so no
    // surface loses the leg. The reason this function used to carry it — that
    // it was "the TUI's startup path", with `cleanup_stale` reached from
    // `cli/ui.rs` — was never true: nothing in `cli/ui.rs` calls this function.
    Ok((scanned, removed))
}

/// Sweep expired captures (and their cap markers) out of [`runs_dir`] (#692).
///
/// Returns `(scanned, removed)`, counting only what this leg saw.
///
/// The status record is the authority on liveness, and that is the whole reason
/// this cannot be a plain mtime sweep: a run writes CONTINUOUSLY, so unlinking
/// a stream under a run that has not finished would silently truncate output the
/// agent is still reading — and it would do so on the one file class where the
/// writer never reopens the file to notice. A missing or unreadable status
/// record counts as NOT live, or a stream whose record was already aged out
/// would be stranded forever.
///
/// Cap markers are swept by the same rule and in the same pass: they share the
/// captures' directory and their run's liveness, and a marker that outlived its
/// capture would report a truncation for a stream that no longer exists.
///
/// # Order of the two tests (#847)
///
/// The **mtime test runs first**, and the status record is consulted only for a
/// file that is already stale. The order is not an optimisation of convenience:
/// a file that is not stale is not removed whether its run is live or not, so
/// reading its record first was work whose result could never change the
/// outcome.
///
/// Measured on the `ops` profile: a boot on 2026-11-15 spent **161.76 s** between
/// the config-load line and the purge line with 50,115 captures in the
/// directory; a census of that directory at 17:11:51Z found 50,349 files, of
/// which only **68** were older than the 7-day window. All but those 68 reads
/// and serde parses were therefore discarded, on every boot, before the database
/// opened.
///
/// The record is also read **once per run**, not once per file: `<id>.out`,
/// `<id>.err` and their `.cap` markers all resolve to the same id, so the cache
/// collapses a run's reads into one — up to four files per run (two streams plus
/// two truncation markers), two on the measured tree.
pub fn sweep_stale_runs(windows: StaleWindows) -> std::io::Result<(usize, usize)> {
    sweep_stale_runs_in(runs_dir(), status_dir(), windows)
}

/// The same sweep against directories the CALLER resolved.
///
/// A caller that already resolved the profile home for its other legs must not
/// make this one resolve it a second time. Two resolutions are two chances to
/// disagree: `logging::cleanup_old_temp_files` reads the home through
/// `opencrabs_home()` (override-aware), while [`runs_dir`] reads it through
/// [`crate::host::host`] — and in a unit-test binary nothing installed a host,
/// so the purge swept `<home>/tmp/runs` while the capture under test was
/// written to `/tmp/opencrabs-no-host-installed/tmp/runs`. The test was right
/// and the seam was wrong: the leg that owns the directory passes it.
///
/// Both directories are passed, not derived from one another. A test override
/// points `runs_dir()` and `status_dir()` at the SAME bare path (both read the
/// one override slot), so deriving the status sibling from the runs parent
/// would send the liveness lookup somewhere the records are not.
///
/// Production is unaffected — both resolutions return the same paths there —
/// but the crate stops needing a global it was handed values for.
pub fn sweep_stale_runs_in(
    runs: PathBuf,
    detached: PathBuf,
    windows: StaleWindows,
) -> std::io::Result<(usize, usize)> {
    if !runs.exists() {
        return Ok((0, 0));
    }

    let mut scanned = 0usize;
    let mut removed = 0usize;

    // The cheap pre-filter (#847) uses the LATER of the two cutoffs, which is
    // the most permissive one: a later cutoff is a shorter age, so it admits
    // every file either window could take. A file it rejects is stale under
    // neither window and needs no status read. `max` also does the right thing
    // when one kind is "keep forever" — its cutoff is `UNIX_EPOCH`, the
    // earliest possible, so it cannot drag the gate down with it.
    let gate = windows.command.max(windows.agent);

    // The status record per run id, filled on demand (#847). Only runs with at
    // least one STALE file ever appear here, so a healthy tree leaves this empty
    // and the sweep costs one readdir plus one stat per file. The record is kept
    // whole rather than as a liveness bool since #849: the capture now follows
    // its record's KIND, so the sweep needs the kind as well as the finish.
    let mut status_by_run: HashMap<String, Option<WorkStatus>> = HashMap::new();

    for entry in fs::read_dir(&runs)? {
        let entry = entry?;
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        scanned += 1;

        // #847: the mtime test comes FIRST — see the doc block above.
        if !file_stale(&path, &gate) {
            continue;
        }

        // `<id>.out`, `<id>.err` and the markers `<id>.out.cap` / `<id>.err.cap`
        // all resolve to `<id>`: the stem is everything before the FIRST dot, so
        // a two-dot name still yields the run it belongs to. That is also why a
        // marker is written per stream rather than as one `<id>.cap` file —
        // `file_stem`-style derivation would collapse both streams onto one id
        // and the marker could not say which one truncated.
        let run_id = path
            .file_name()
            .and_then(|s| s.to_str())
            .map(|s| s.split('.').next().unwrap_or_default())
            .unwrap_or_default()
            .to_string();

        let status = status_by_run.entry(run_id.clone()).or_insert_with(|| {
            fs::read_to_string(status_path_in(&detached, &run_id))
                .ok()
                .and_then(|data| serde_json::from_str::<WorkStatus>(&data).ok())
        });

        // A run that has not finished is live, whatever its kind: unlinking a
        // stream under it would truncate output the agent is still reading.
        if status.as_ref().is_some_and(|s| s.finish.is_none()) {
            continue;
        }

        // The capture follows the KIND of its record (#849) — a finished
        // command's stream goes on the short window, a sub-agent's on the long
        // one. A record that is missing or unreadable cannot name a kind, so it
        // takes the long window: the same conservative answer `is_stale` gives
        // an unparsed file.
        let cutoff = match status.as_ref() {
            Some(status) => windows.cutoff_for(&status.kind),
            None => windows.agent,
        };
        if !file_stale(&path, &cutoff) {
            continue;
        }

        // #847: one unremovable capture must not abandon the rest of the leg.
        // Propagating here left every remaining capture unswept, and the caller
        // (`cleanup_old_temp_files`) logs a single warning and moves on — so the
        // next boot repeated the same work and failed on the same file. The
        // other three legs of that sweep already warn per file.
        match fs::remove_file(&path) {
            Ok(()) => removed += 1,
            Err(e) => tracing::warn!("Failed to remove stale run capture {}: {e}", path.display()),
        }
    }

    Ok((scanned, removed))
}

fn parse_completed_at(cutoff: &SystemTime, ts: &str) -> bool {
    // Naïve UTC parser — enough for RFC3339 without subseconds.
    let Ok(dt) = chrono::DateTime::parse_from_rfc3339(ts) else {
        return false; // can't parse — skip, let cleanup catch it later
    };
    let completed = SystemTime::UNIX_EPOCH
        .checked_add(Duration::from_secs(dt.timestamp() as u64))
        .unwrap_or(SystemTime::UNIX_EPOCH);
    completed < *cutoff
}

fn file_stale(path: &Path, cutoff: &SystemTime) -> bool {
    path.metadata()
        .and_then(|m| m.modified())
        .map(|mtime| mtime < *cutoff)
        .unwrap_or(true) // can't stat → delete to be safe
}

/// Is this status file old enough to sweep?
///
/// Four shapes, and they are not interchangeable (#858):
///
/// - **Parsed, a live AGENT** → never stale, whatever its age. A child parked
///   (`AwaitingInput`, #1183) is ALIVE and waiting for follow-up input; while it
///   waits it stops writing, so its mtime ages past any window while the child
///   does not. Judging it on mtime made the sweep delete the record of a live
///   child once the agent retention window elapsed. The same holds for a
///   long-running `Running` agent whose mtime lags its work. An agent record is
///   bounded instead by the boot reconcile, which stamps `Interrupted` on every
///   non-terminal agent record nothing wrote during the pass.
/// - **Parsed, terminal, with a finish** → judged on its `completed_at`. A run
///   that ended days ago ages out even when its mtime is fresh.
/// - **Parsed, terminal (or a live COMMAND), without a finish** → judged on its
///   mtime against the LONG window. A terminal state that never stamped an end
///   can only be dated by the file itself; and a `Running` command whose DB row
///   never landed is unreachable by [`WorkStatus::reconcile_stale_commands`], so
///   this sweep is its only bound.
/// - **Not parsed** (`status == None`: unreadable or corrupt) → judged on its
///   mtime. A half-written file is not immortal.
///
/// A finish whose `completed_at` cannot be parsed is **not** stale — the same
/// answer the pre-#858 inline predicate gave, since an unparseable timestamp
/// short-circuits the mtime test instead of falling through to it.
///
/// `path`'s mtime is read HERE, so a caller that rewrites the file first must
/// pass the status it parsed from the ORIGINAL bytes: [`WorkStatus::mark_interrupted`]
/// restamps the file, and an mtime read after that rewrite is the rewrite's.
/// Passing the post-interrupt status is safe for a different reason — its finish
/// now carries `completed_at = now`, so the first arm answers and the mtime is
/// never consulted.
///
/// # The window is chosen by KIND, not by caller (#849)
///
/// A finished record is judged on the cutoff its own kind gets: a detached
/// command on the short window, a sub-agent on the long one. The kind is read
/// from the parsed struct, so a caller cannot pass the wrong window for a file
/// it has already read — the one thing it could get wrong is which windows it
/// resolved, and that is [`StaleWindows`]' own contract.
///
/// The two mtime-judged shapes ignore the split and take the LONG window:
/// neither a terminal record with no finish nor an unreadable one can name a
/// kind, and the long window is the conservative answer for both.
///
/// # Why a live agent's state is read before any age
///
/// mtime measures the last WRITE, not the life of the work. A child parked at a
/// round boundary writes nothing until input arrives, so silence on disk is
/// exactly what a healthy parked child looks like — the sweep must not read it
/// as death. For an agent, the record itself says whether anything is still able
/// to write it, and only a terminal state says no.
///
/// That reasoning stops at agents. A COMMAND's liveness is not visible in the
/// file at all — a rowless `Running` command is indistinguishable on disk from a
/// live one — so the sweep must keep the only bound it has, and commands never
/// park.
pub fn is_stale(status: Option<&WorkStatus>, path: &Path, windows: StaleWindows) -> bool {
    match status {
        Some(status) => {
            // A live AGENT is never eviction-eligible, whatever its mtime says
            // (#1142). A child parked at a round boundary writes nothing while
            // it waits, so its age is evidence of idleness, not of death —
            // before this guard the agent retention window deleted the record of
            // a live child. This does not make an agent record immortal: the
            // boot reconcile stamps `Interrupted` on every non-terminal agent
            // record nothing wrote during its pass, so the next boot moves the
            // record to a terminal state and this sweep takes it from there.
            //
            // Commands are deliberately NOT covered. A command whose status file
            // landed but whose `background_tasks` row did not is unreachable by
            // [`WorkStatus::reconcile_stale_commands`] — that leg walks the DB
            // rows, not the directory — so this sweep is the ONLY bound on such
            // a file, as that function's doc states. Covering commands here
            // would make it immortal in the very directory #1081 spent 294 s
            // walking. Commands also never enter [`WorkState::AwaitingInput`],
            // so the parked-child case cannot arise for them.
            if status.kind == WorkKind::Agent && !status.state.is_terminal() {
                return false;
            }
            match status.finish.as_ref() {
                Some(finish) => {
                    parse_completed_at(&windows.cutoff_for(&status.kind), &finish.completed_at)
                }
                // Terminal, but never stamped an end: the file itself is the
                // only date available, so it is judged on mtime against the
                // LONG window (#849).
                None => file_stale(path, &windows.agent),
            }
        }
        // Unparsed: a corrupt file cannot name a kind or a state, and being
        // unreadable is not evidence of being disposable. Long window, as
        // before.
        None => file_stale(path, &windows.agent),
    }
}

fn now_rfc3339() -> String {
    chrono::Utc::now().to_rfc3339()
}

#[cfg(test)]
mod stale_sweep_tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// A private status directory for one test, installed through the same
    /// `test_override` seam the sweep itself resolves [`status_dir`] through, so
    /// a test never reads or deletes a real record.
    ///
    /// The name is process-unique and counter-suffixed: the override is
    /// thread-local and tests in one binary run concurrently on separate
    /// threads, so two tests must never share a directory. `Drop` resets the
    /// override even when an assertion panics, so a failing test cannot leave
    /// the next one on the same runner thread pointed at a deleted directory.
    struct Scratch {
        dir: PathBuf,
    }

    impl Scratch {
        fn new(tag: &str) -> Self {
            static NEXT: AtomicUsize = AtomicUsize::new(0);
            let dir = std::env::temp_dir().join(format!(
                "opencrabs-work-status-{tag}-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).expect("create the scratch status dir");
            test_override::set(dir.clone());
            Self { dir }
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            // Clear BEFORE removing: a later test on this runner thread must
            // never resolve a path inside a directory that is being deleted.
            test_override::clear();
            let _ = fs::remove_dir_all(&self.dir);
        }
    }

    /// Windows whose cutoffs sit one second AFTER `path`'s mtime, so a record
    /// written by this fixture is stale on mtime alone. Deterministic: no clock
    /// is sampled and nothing is backdated (this crate has no `filetime`).
    fn windows_that_match_on_mtime(path: &Path) -> StaleWindows {
        let mtime = path
            .metadata()
            .expect("the fixture record exists on disk")
            .modified()
            .expect("the fixture record is datable");
        let cutoff = mtime
            .checked_add(Duration::from_secs(1))
            .expect("mtime plus one second");
        StaleWindows {
            command: cutoff,
            agent: cutoff,
        }
    }

    /// #1183 — a parked child is ALIVE. It writes nothing while it waits for
    /// input, so its mtime goes stale exactly like a dead run's. The sweep must
    /// read the recorded STATE, not the clock, and keep the record: deleting it
    /// orphans a child that is still there to be resumed.
    ///
    /// Before the fix this record was judged on mtime, which is why the fixture
    /// asserts the mtime answer (`file_stale`) is `true` first — the window
    /// genuinely matched, so the `false` below can only come from the state.
    #[test]
    fn a_parked_child_is_never_eviction_eligible() {
        let _scratch = Scratch::new("parked");
        let mut parked =
            WorkStatus::new_agent("s-parked", "parked", "parent", "prompt", None, None)
                .expect("seed a pending agent record");
        parked.mark_awaiting_input().expect("park the record");
        assert_eq!(parked.state, WorkState::AwaitingInput);
        assert!(
            parked.finish.is_none(),
            "parking is not a terminal transition and stamps no finish"
        );

        let path = status_path("s-parked");
        let windows = windows_that_match_on_mtime(&path);
        assert!(
            file_stale(&path, &windows.agent),
            "fixture must present a stale mtime for the guard to be doing any work"
        );

        assert!(
            !is_stale(Some(&parked), &path, windows),
            "a live parked child must never be eviction-eligible, however old its mtime"
        );
    }

    /// The guard must not make records immortal. A terminal record whose
    /// `completed_at` is past the cutoff still ages out — and terminality alone
    /// is not an eviction: a record that finished INSIDE the window is kept, so
    /// the sweep still removes what it is for.
    #[test]
    fn a_terminal_record_past_the_window_is_evicted() {
        let _scratch = Scratch::new("terminal");
        let mut done = WorkStatus::new_agent("s-done", "done", "parent", "prompt", None, None)
            .expect("seed a pending agent record");
        done.mark_completed("ok".into())
            .expect("complete the record");
        done.finish
            .as_mut()
            .expect("completing stamps a finish")
            .completed_at = "2020-01-01T00:00:00Z".to_string();

        // An hour, not a second: `parse_completed_at` truncates to whole
        // seconds, so a one-second window would let a record stamped just
        // before a second boundary compare as older than the cutoff.
        let windows = StaleWindows::uniform(Duration::from_secs(3_600));
        assert!(
            is_stale(Some(&done), &status_path("s-done"), windows),
            "a terminal record finished past the cutoff must be evicted"
        );

        let mut fresh = WorkStatus::new_agent("s-fresh", "fresh", "parent", "prompt", None, None)
            .expect("seed a second pending agent record");
        fresh
            .mark_completed("ok".into())
            .expect("complete the record");
        assert!(
            !is_stale(Some(&fresh), &status_path("s-fresh"), windows),
            "a terminal record inside the window is kept — terminality alone does not evict"
        );
    }

    /// The guard must stop at agents. A `Running` COMMAND whose
    /// `background_tasks` row never landed is unreachable by
    /// [`WorkStatus::reconcile_stale_commands`] (that leg walks the DB rows, not
    /// the directory), so this sweep is the ONLY thing bounding it — the doc on
    /// that function says so in as many words. A blanket non-terminal guard
    /// would make such a file immortal in the directory #1081 spent 294 s
    /// walking, so the command arm is pinned here: a future "simplify the guard"
    /// edit that drops the `kind == Agent` test must fail this test.
    #[test]
    fn a_rowless_running_command_still_ages_out() {
        let _scratch = Scratch::new("rowless-command");
        let rowless = WorkStatus::new_command(
            "cmd-rowless",
            "sess-c",
            "rowless",
            "sleep 1",
            CommandPaths::none(),
        )
        .expect("seed a running command record");
        assert_eq!(rowless.state, WorkState::Running);
        assert_eq!(rowless.kind, WorkKind::Command);
        assert!(
            rowless.finish.is_none(),
            "a running command has not stamped a finish"
        );

        let path = status_path_for("sess-c", "cmd-rowless");
        assert!(path.exists(), "the command record must be on disk");

        // The SAME stale-mtime window that keeps the parked AGENT in the test
        // above. The only difference between the two records is the kind.
        let windows = windows_that_match_on_mtime(&path);
        assert!(
            is_stale(Some(&rowless), &path, windows),
            "a rowless Running command has no other bound — the mtime sweep must \
             still evict it"
        );
    }

    /// End-to-end through the REAL removal path (#1142). The tests above pin the
    /// predicate; this one pins the consequence, because `cleanup_stale` is what
    /// a daemon actually runs and a predicate that is right but unused would
    /// still delete a live child.
    ///
    /// Two records in one scratch directory, swept by one call: a parked child
    /// (alive, silent, arbitrarily old on mtime) must still be on disk
    /// afterwards, and a terminal record past the window must be gone. Same
    /// directory, same windows, same call — so the difference in outcome can
    /// only come from the guard.
    #[test]
    fn cleanup_keeps_a_live_child_and_removes_a_finished_one() {
        let _scratch = Scratch::new("e2e");

        let mut parked = WorkStatus::new_agent("s-live", "live", "parent", "prompt", None, None)
            .expect("seed the live child");
        parked.mark_awaiting_input().expect("park the live child");
        let live_path = status_path("s-live");
        assert!(live_path.exists(), "the live child's record is on disk");

        let mut done = WorkStatus::new_agent("s-dead", "dead", "parent", "prompt", None, None)
            .expect("seed the finished child");
        done.mark_completed("ok".into())
            .expect("complete the finished child");
        done.finish
            .as_mut()
            .expect("completing stamps a finish")
            .completed_at = "2020-01-01T00:00:00Z".to_string();
        let dead_path = status_path("s-dead");
        assert!(dead_path.exists(), "the finished child's record is on disk");

        // An hour: the parked record's mtime is NOW, so it is only kept if the
        // guard reads its state; the finished record's `completed_at` is 2020,
        // so it is only kept if the sweep is broken.
        let (scanned, removed) = cleanup_stale(StaleWindows::uniform(Duration::from_secs(3_600)))
            .expect("the sweep runs against the scratch dir");

        assert_eq!(scanned, 2, "the sweep saw both fixture records");
        assert_eq!(removed, 1, "exactly one record was eviction-eligible");
        assert!(
            live_path.exists(),
            "a live parked child SURVIVES the sweep — this is #1142"
        );

        // The finished record is no longer DELETED, it is MOVED. Two assertions,
        // because they answer different questions: the live directory must not
        // still hold it (that is what the sweep is for), and the archive must
        // (that is what makes the move a move rather than a delete).
        let live_copy = status_dir().join("s-dead.json");
        assert!(
            !live_copy.exists(),
            "a finished record past the window LEAVES the live directory"
        );
        let archived = archived_status_path_in(&status_dir(), "s-dead");
        assert!(
            archived.is_some(),
            "…and lands in the archive, dated by its own `completed_at` (2020-01-01)"
        );
        assert!(
            archived
                .as_ref()
                .is_some_and(|p| p.to_string_lossy().contains("agent/2020-01-01")),
            "the bucket is `<kind>/<YYYY-MM-DD>` from the record's own finish stamp, \
             not from the sweep's clock"
        );
        assert!(
            status_path("s-dead").exists(),
            "an archived record is still RESOLVABLE by id — otherwise `tell`/`status` \
             would report a moved record as one that never existed"
        );
    }

    /// The archive leg's whole purpose: eviction becomes a directory operation.
    ///
    /// A bucket whose DAY began before the horizon is destroyed whole; a recent
    /// one is untouched. The age is read from the bucket's NAME, so the fixture
    /// needs no clock and no backdating — which is also why the assertion is
    /// deterministic.
    #[test]
    fn evict_archive_destroys_old_buckets_and_keeps_recent_ones() {
        let _scratch = Scratch::new("evict");
        fs::create_dir_all(archive_dir()).expect("create the archive root");

        let old_day = archive_bucket(WorkKind::Agent, "2020-01-01");
        let recent_day = archive_bucket(WorkKind::Agent, "2099-01-01");
        for dir in [&old_day, &recent_day] {
            fs::create_dir_all(dir).expect("create the bucket");
            fs::write(dir.join("a.json"), "{}").expect("seed a record");
            fs::write(dir.join("b.json"), "{}").expect("seed a second record");
        }

        // An hour of grace: 2020 is far outside it, 2099 far inside.
        let (buckets, files) = evict_archive(StaleWindows::uniform(Duration::from_secs(3_600)))
            .expect("the eviction runs against the scratch dir");

        assert_eq!(buckets, 1, "exactly one bucket outlived the horizon");
        assert_eq!(files, 2, "and the count is what was really in it");
        assert!(
            !old_day.exists(),
            "a bucket past its horizon is destroyed whole"
        );
        assert!(
            recent_day.exists(),
            "a bucket inside its horizon is untouched — one remove_dir_all per \
             expired day, never a sweep of the live set"
        );
    }

    /// The per-kind split must survive the move. A command record's window is
    /// two days and an agent's is seven (#849), so the archive separates them by
    /// directory: eviction then picks a horizon per bucket instead of
    /// re-deriving each record's kind at destruction time.
    #[test]
    fn archive_buckets_are_split_by_kind_and_dated_by_the_record() {
        let _scratch = Scratch::new("buckets");

        let command_day = archive_bucket(WorkKind::Command, "2026-03-04");
        let agent_day = archive_bucket(WorkKind::Agent, "2026-03-04");
        assert_ne!(
            command_day, agent_day,
            "the same day under two kinds must be two buckets, or one horizon \
             would decide both"
        );
        assert!(
            command_day.to_string_lossy().contains("command/2026-03-04"),
            "the kind is a path component: {command_day:?}"
        );

        // A record with no finish stamp and an unparseable body falls back to the
        // file's mtime — it must still get a bucket, and today's is the only
        // honest answer for a file that is being moved right now.
        let mut done = WorkStatus::new_agent("s-dated", "dated", "parent", "p", None, None)
            .expect("seed a record");
        done.mark_completed("ok".into()).expect("complete it");
        done.finish
            .as_mut()
            .expect("a finish is stamped")
            .completed_at = "2021-07-09T12:00:00Z".to_string();
        let path = status_path("s-dated");
        assert_eq!(
            archive_day(Some(&done), &path),
            "2021-07-09",
            "the record's OWN `completed_at` dates the bucket, not the sweep's clock"
        );
    }

    /// The live-record guard must hold on BOTH legs, not just the sweep.
    ///
    /// A parked child is alive and silent (#1142). It must never be moved into
    /// the archive by the sweep, and — belt and braces — a bucket can only be
    /// created by a move, so asserting the live directory still holds it covers
    /// the archive side by construction.
    #[test]
    fn a_live_child_is_never_archived() {
        let _scratch = Scratch::new("live-archive");

        let mut parked = WorkStatus::new_agent("s-parked", "parked", "parent", "p", None, None)
            .expect("seed a parked child");
        parked.mark_awaiting_input().expect("park it");
        let path = status_path("s-parked");
        assert!(path.exists(), "the record is on disk");

        // A window that matches on mtime alone — the parked child writes nothing,
        // so this is exactly the shape that used to be deleted.
        let windows = windows_that_match_on_mtime(&path);
        let (_scanned, removed) = cleanup_stale(windows).expect("the sweep runs");

        assert_eq!(removed, 0, "a live child is never eviction-eligible");
        assert!(
            path.exists(),
            "…so it is still in the live directory, not moved into a bucket"
        );
        assert!(
            archived_status_path_in(&status_dir(), "s-parked").is_none(),
            "nothing was archived: the archive is fed only by the sweep"
        );
    }
}

#[cfg(test)]
mod run_cause_tests {
    use super::*;

    /// #786 — the whole point of the field: three endings that ALL record `137`
    /// must render as three different strings.
    ///
    /// Before this, a caller reading `task_output` saw `exit code: 137` for a
    /// run the harness killed at the operator's ceiling, a run the kernel
    /// OOM-killed, and a command that simply ran `exit 137`. The ceiling case is
    /// the one that matters most: the run did not fail, it was STOPPED.
    ///
    /// #1056: nothing in this build produces `Ceiling` any more — a run past
    /// its deadline is now reported, never stopped — so this is a rendering pin
    /// for a record an older build wrote, and it has to keep rendering as a
    /// stop rather than as a failure.
    #[test]
    fn ceiling_oom_and_literal_137_are_three_distinct_renderings() {
        let ceiling = RunCause::Ceiling { limit_secs: 3600 }.describe(137);
        let oom = RunCause::Signalled {
            signal: 9,
            origin: SignalOrigin::External,
            group: GroupState::Unknown,
        }
        .describe(137);
        let literal = RunCause::Ordinary.describe(137);

        assert_eq!(ceiling, "ceiling 3600s");
        assert_eq!(oom, "signal 9 (SIGKILL) — signalled by external process");
        assert_eq!(literal, "exit 137");

        // The assertion that would have caught the original defect.
        assert_ne!(
            ceiling, literal,
            "a ceiling kill must not render like a command that exited 137"
        );
        assert_ne!(ceiling, oom, "a ceiling kill is not an OOM kill");
        assert_ne!(oom, literal, "a signal is not an ordinary exit");
    }

    /// `Ordinary` needs the code, and only `Ordinary` does — so the code is
    /// passed at render time rather than duplicated inside the enum, where it
    /// could disagree with the recorded one.
    #[test]
    fn only_ordinary_renders_the_code() {
        assert_eq!(RunCause::Ordinary.describe(0), "exit 0");
        assert_eq!(RunCause::Ordinary.describe(7), "exit 7");
        // A non-zero code must not leak into the other arms' text.
        for cause in [
            RunCause::Signalled {
                signal: 15,
                origin: SignalOrigin::Unknown,
                group: GroupState::Unknown,
            },
            RunCause::Ceiling { limit_secs: 60 },
            RunCause::NotAwaited,
        ] {
            let rendered = cause.describe(143);
            assert!(
                !rendered.contains("143"),
                "{cause:?} must describe its own cause, not echo the code: {rendered}"
            );
        }
    }

    /// A status file written BEFORE #786 carries no `cause`. It must read back
    /// as `Ordinary` — i.e. render exactly as it does today — rather than fail
    /// to parse or be silently re-described as a kill.
    #[test]
    fn a_pre_change_record_reads_as_ordinary() {
        let legacy = r#"{
            "completed_at": "2026-10-01T00:00:00Z",
            "success": false,
            "code": 137
        }"#;
        let finish: WorkFinish = serde_json::from_str(legacy).expect("legacy record must parse");
        assert_eq!(
            finish.cause, None,
            "an absent cause stays absent — it is not invented"
        );
        assert_eq!(
            finish.cause.unwrap_or_default(),
            RunCause::Ordinary,
            "an old record renders as it did before the field existed"
        );
    }

    /// #966 — the plan's Done-when, literally. A signalled death used to render
    /// `signal 15 (killed)` for every sender, which reads like a crash and made
    /// a lane's own housekeeping `kill -TERM` look like a fault. Two origins,
    /// one signal, two strings — and the unknown arm keeps #786's wording
    /// byte-for-byte, because a record that does not say who sent the signal
    /// must not acquire the claim on the way out.
    #[test]
    fn a_signal_names_who_signalled_it() {
        let by_self = RunCause::Signalled {
            signal: 15,
            origin: SignalOrigin::Self_,
            group: GroupState::Unknown,
        }
        .describe(143);
        let by_restart = RunCause::Signalled {
            signal: 15,
            origin: SignalOrigin::Restart,
            group: GroupState::Unknown,
        }
        .describe(143);
        let by_external = RunCause::Signalled {
            signal: 15,
            origin: SignalOrigin::External,
            group: GroupState::Unknown,
        }
        .describe(143);
        let unknown = RunCause::Signalled {
            signal: 15,
            origin: SignalOrigin::Unknown,
            group: GroupState::Unknown,
        }
        .describe(143);

        assert_eq!(by_self, "signal 15 (SIGTERM) — signalled by self");
        assert_eq!(by_restart, "signal 15 (SIGTERM) — signalled by restart");
        assert_eq!(
            by_external, "signal 15 (SIGTERM) — signalled by external process",
            "the one origin the harness substantiates must say what it claims"
        );
        // The pre-#966 string, byte-for-byte.
        assert_eq!(unknown, "signal 15 (killed)");

        // The assertion the plan asks for, and the one the negative control
        // breaks: same signal, different origin, different text.
        assert_ne!(
            by_restart, by_self,
            "who sent the signal is the whole point of the field"
        );
        // No two origins may collapse into one rendering, or the field is
        // decoration for the arms that never get populated either.
        let all = [unknown, by_self, by_restart, by_external];
        for (i, a) in all.iter().enumerate() {
            for b in &all[i + 1..] {
                assert_ne!(a, b, "two origins render alike: {a}");
            }
        }
    }

    /// A signal number outside the naming table still names its sender; only
    /// the parenthetical name is dropped.
    #[test]
    fn an_unnamed_signal_still_names_its_sender() {
        let rendered = RunCause::Signalled {
            signal: 40,
            origin: SignalOrigin::External,
            group: GroupState::Unknown,
        }
        .describe(168);
        assert_eq!(rendered, "signal 40 — signalled by external process");
        assert!(
            !rendered.contains('('),
            "no invented signal name: {rendered}"
        );
    }

    /// A record written before #966 carries no `origin`, and #786's own
    /// shipped records look exactly like this. It must read back as `Unknown`
    /// — never as a harness kill, which would be a claim the record cannot
    /// support — and render exactly as it did before the field existed.
    #[test]
    fn a_pre_change_signal_record_reads_as_unknown_origin() {
        let legacy = r#"{"kind":"signalled","signal":9}"#;
        let cause: RunCause = serde_json::from_str(legacy).expect("legacy signalled record parses");
        assert_eq!(
            cause,
            RunCause::Signalled {
                signal: 9,
                origin: SignalOrigin::Unknown,
                group: GroupState::Unknown,
            },
            "an absent origin is Unknown, not a harness kill"
        );
        assert_eq!(
            cause.describe(137),
            "signal 9 (killed)",
            "a legacy record must render byte-for-byte as it always has"
        );
        assert_eq!(SignalOrigin::default(), SignalOrigin::Unknown);
    }

    /// #977 — the plan's Done-when, literally. The issue's measured case: the
    /// wait observed only the shell WRAPPER dying (`signal 15`, while `ps -g`
    /// still listed the grep the wrapper had spawned), so a record whose probe
    /// found living members must not render as a kill of the work. Same
    /// signal, three probe answers, three strings — and the surviving one is
    /// the only one allowed to say the work may still be running.
    #[test]
    fn a_surviving_group_is_not_rendered_as_a_kill() {
        let survived = RunCause::Signalled {
            signal: 15,
            origin: SignalOrigin::External,
            group: GroupState::Survived {
                pgid: 59099,
                procs: Some(3),
            },
        }
        .describe(143);
        let exited = RunCause::Signalled {
            signal: 15,
            origin: SignalOrigin::External,
            group: GroupState::Exited,
        }
        .describe(143);
        let unknown = RunCause::Signalled {
            signal: 15,
            origin: SignalOrigin::External,
            group: GroupState::Unknown,
        }
        .describe(143);

        assert_eq!(
            survived,
            "signal 15 — watcher stopped, work may still be running: 3 procs in group 59099",
            "a surviving group reports the wrapper's stop, not a kill of the work"
        );
        assert!(
            !survived.contains("killed"),
            "the word `killed` must not appear for a surviving group: {survived}"
        );
        assert!(survived.contains("watcher stopped, work may still be running"));
        // The negative controls — the assertions a probe-less build fails:
        // same signal, different probe answer, different text.
        assert_ne!(survived, exited, "a probed-empty group is a different fact");
        assert_ne!(
            survived, unknown,
            "an unprobed record must not read as a probe's answer"
        );

        // The count-less form, for the platforms that can say alive but not
        // how many: no count clause, and still no `killed`.
        let count_unknown = RunCause::Signalled {
            signal: 15,
            origin: SignalOrigin::External,
            group: GroupState::Survived {
                pgid: 59099,
                procs: None,
            },
        }
        .describe(143);
        assert_eq!(
            count_unknown,
            "signal 15 — watcher stopped, work may still be running in group 59099"
        );
        assert!(!count_unknown.contains("killed"));
    }

    /// A record written before #977 carries no `group`, and #966's shipped
    /// records look exactly like this. Nobody probed for it, so it must read
    /// as `Unknown` — never as `Exited`, which would claim a probe nobody
    /// took — and render exactly as it did before the field existed.
    #[test]
    fn a_pre_change_signalled_record_probes_nothing() {
        // The wire shape mirrors `a_pre_change_signal_record_reads_as_unknown_origin`:
        // `kind` tags the variant, `signal` is the only carried field.
        let legacy = r#"{"kind":"signalled","signal":15}"#;
        let cause: RunCause = serde_json::from_str(legacy).expect("legacy signalled record parses");
        assert_eq!(
            cause,
            RunCause::Signalled {
                signal: 15,
                origin: SignalOrigin::Unknown,
                group: GroupState::Unknown,
            },
            "an absent group is Unknown, not a probe result nobody took"
        );
        assert_eq!(
            cause.describe(143),
            "signal 15 (killed)",
            "a legacy record must render byte-for-byte as it always has"
        );
        assert_eq!(GroupState::default(), GroupState::Unknown);
    }

    /// The wire names are part of the status-file format: a reader on a later
    /// binary has to recognise what an earlier one wrote.
    #[test]
    fn signal_origin_wire_names_are_stable() {
        for (origin, wire) in [
            (SignalOrigin::Unknown, "\"unknown\""),
            (SignalOrigin::Self_, "\"self\""),
            (SignalOrigin::Restart, "\"restart\""),
            (SignalOrigin::External, "\"external\""),
        ] {
            assert_eq!(
                serde_json::to_string(&origin).expect("serialize origin"),
                wire,
                "{origin:?} changed its wire name"
            );
        }
    }

    /// The enum round-trips through the status file, so a reader on a later
    /// binary sees the cause the finishing binary stamped — for every origin,
    /// not only the two the harness populates today.
    #[test]
    fn every_cause_round_trips_through_serde() {
        for cause in [
            RunCause::Ordinary,
            RunCause::Signalled {
                signal: 9,
                origin: SignalOrigin::Unknown,
                group: GroupState::Unknown,
            },
            // #977: the probe's answer rides the record too, so a surviving
            // group must survive the file as well — a reader on a later binary
            // has to see what the finishing binary measured.
            RunCause::Signalled {
                signal: 15,
                origin: SignalOrigin::External,
                group: GroupState::Survived {
                    pgid: 59099,
                    procs: Some(3),
                },
            },
            RunCause::Signalled {
                signal: 15,
                origin: SignalOrigin::Self_,
                group: GroupState::Unknown,
            },
            RunCause::Signalled {
                signal: 15,
                origin: SignalOrigin::Restart,
                group: GroupState::Unknown,
            },
            RunCause::Signalled {
                signal: 15,
                origin: SignalOrigin::External,
                group: GroupState::Unknown,
            },
            RunCause::Ceiling { limit_secs: 3600 },
            RunCause::NotAwaited,
        ] {
            let json = serde_json::to_string(&cause).expect("serialize");
            let back: RunCause = serde_json::from_str(&json).expect("deserialize");
            assert_eq!(back, cause, "round-trip lost the cause: {json}");
        }
    }
}

#[cfg(test)]
mod truncation_marker_tests {
    use super::*;

    /// #917 — the marker body is now read by a consumer, so the format has two
    /// ends. A body written by THIS binary must round-trip, cap and instant
    /// both: a reader that lost the cap could not say how much was cut, and one
    /// that lost the instant could not say when.
    #[test]
    fn a_marker_body_round_trips_through_the_reader() {
        let marker = TruncationMarker {
            cap: 1_048_576,
            at: Some("2026-11-20T09:08:45Z".to_string()),
        };
        assert_eq!(TruncationMarker::parse(&marker.body()), Some(marker));
    }

    /// A marker written before the body carried an instant — which is every
    /// marker already on disk — still reports its truncation. It simply cannot
    /// date it, and saying so is better than refusing to read the file.
    #[test]
    fn a_body_without_an_instant_still_reports_the_cap() {
        let body = "cap 8192 bytes reached; further bytes are not captured \
                    (the run itself keeps running)\n";
        assert_eq!(
            TruncationMarker::parse(body),
            Some(TruncationMarker {
                cap: 8192,
                at: None
            })
        );
    }

    /// A file that is not a truncation record must read as "no marker", never
    /// as "truncated at 0 bytes": a false positive sends the caller hunting for
    /// bytes that were never produced.
    #[test]
    fn a_foreign_or_empty_body_is_not_a_truncation_record() {
        assert_eq!(TruncationMarker::parse(""), None);
        assert_eq!(TruncationMarker::parse("hello\n"), None);
        assert_eq!(TruncationMarker::parse("cap nope bytes\n"), None);
    }
}
