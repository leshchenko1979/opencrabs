//! Logging and Debug System
//!
//! Provides configurable logging with conditional file output for debug mode.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use tracing::Level;
use tracing_subscriber::fmt::time::FormatTime;
use tracing_subscriber::{EnvFilter, Layer, layer::SubscriberExt, util::SubscriberInitExt};

/// Runtime gate for debug file logging (#678). The file layer is always
/// attached to the subscriber but only writes while this is `true`; the
/// per-event filter (`debug_logs_enabled`) reads it, so flipping it turns file
/// logging on/off live without re-initializing the subscriber (which tracing
/// forbids). Seeded from the launch-time `--debug` state and re-applied on
/// every config hot-reload.
static DEBUG_LOGS_ENABLED: AtomicBool = AtomicBool::new(false);

/// Whether `--debug`/`-d` was passed on the command line. The flag always wins:
/// a config edit that sets `debug_logs = false` must never silence an operator
/// who explicitly launched with `-d`. Effective state is `forced || config`.
static DEBUG_FORCED_BY_FLAG: AtomicBool = AtomicBool::new(false);

/// Resolve the effective debug-logging state: the `--debug` flag OR the config
/// `agent.debug_logs` toggle. Pure so it can be unit-tested without touching the
/// process-global subscriber state.
pub fn effective_debug_logs(forced_by_flag: bool, config_enabled: bool) -> bool {
    forced_by_flag || config_enabled
}

/// Whether debug file logging is currently on. Read per-event by the file
/// layer's gate filter.
pub fn debug_logs_enabled() -> bool {
    DEBUG_LOGS_ENABLED.load(Ordering::Relaxed)
}

/// Flip the runtime gate, logging the transition only when it actually changes
/// so a no-op reload stays quiet.
fn set_debug_logs(enabled: bool) {
    let previous = DEBUG_LOGS_ENABLED.swap(enabled, Ordering::Relaxed);
    if previous != enabled {
        tracing::info!(
            "🔧 debug_logs {} via config",
            if enabled { "ENABLED" } else { "DISABLED" }
        );
    }
}

/// Apply the effective debug-logging state from the launch-time flag and the
/// config toggle, recording the flag so later hot-reloads keep honoring it.
/// Called once at startup after config loads.
pub fn apply_debug_logs(forced_by_flag: bool, config_enabled: bool) {
    DEBUG_FORCED_BY_FLAG.store(forced_by_flag, Ordering::Relaxed);
    set_debug_logs(effective_debug_logs(forced_by_flag, config_enabled));
}

/// Re-apply the effective state from a hot-reloaded config, preserving the
/// launch-time `--debug` flag. Called from the config-watcher callback.
pub fn apply_debug_logs_from_config(config_enabled: bool) {
    let forced = DEBUG_FORCED_BY_FLAG.load(Ordering::Relaxed);
    set_debug_logs(effective_debug_logs(forced, config_enabled));
}

/// Local-time formatter using chrono — matches the system timezone.
struct LocalTime;

impl FormatTime for LocalTime {
    fn format_time(&self, w: &mut tracing_subscriber::fmt::format::Writer<'_>) -> std::fmt::Result {
        let now = chrono::Local::now();
        write!(w, "{}", now.format("%Y-%m-%dT%H:%M:%S%.6f%:z"))
    }
}

/// Filename prefix for rolling daily log files. The rolling appender writes
/// `<prefix>.YYYY-MM-DD` (e.g. `opencrabs.2026-06-10`) — NO `.log` extension.
/// Single source of truth shared by the writer config and the readers
/// (`logs status` / `logs view` / cleanup), so they can't drift on the name.
pub const DEFAULT_LOG_PREFIX: &str = "opencrabs";

/// Logging configuration
#[derive(Debug, Clone)]
pub struct LogConfig {
    /// Enable debug mode (creates log files)
    pub debug_mode: bool,

    /// Log directory path (default: .opencrabs/logs)
    pub log_dir: PathBuf,

    /// Minimum log level (default: INFO, DEBUG mode: DEBUG)
    pub log_level: Level,

    /// Enable console output (for non-TUI modes)
    pub console_output: bool,

    /// Log file name prefix
    pub log_prefix: String,

    /// Maximum log file age in days (for rotation)
    pub max_age_days: u64,
}

impl Default for LogConfig {
    fn default() -> Self {
        Self {
            debug_mode: false,
            log_dir: crate::config::opencrabs_home().join("logs"),
            log_level: Level::INFO,
            console_output: false,
            log_prefix: DEFAULT_LOG_PREFIX.to_string(),
            max_age_days: 7,
        }
    }
}

impl LogConfig {
    /// Create a new log configuration
    pub fn new() -> Self {
        Self::default()
    }

    /// Enable debug mode (creates log files with DEBUG level)
    pub fn with_debug_mode(mut self, enabled: bool) -> Self {
        self.debug_mode = enabled;
        if enabled {
            self.log_level = Level::DEBUG;
        }
        self
    }

    /// Set custom log directory
    pub fn with_log_dir(mut self, dir: PathBuf) -> Self {
        self.log_dir = dir;
        self
    }

    /// Set log level
    pub fn with_log_level(mut self, level: Level) -> Self {
        self.log_level = level;
        self
    }

    /// Enable console output
    pub fn with_console_output(mut self, enabled: bool) -> Self {
        self.console_output = enabled;
        self
    }

    /// Set log file prefix
    pub fn with_log_prefix(mut self, prefix: String) -> Self {
        self.log_prefix = prefix;
        self
    }
}

/// Result of logger initialization. Held by `main` for the whole program.
///
/// File logging is synchronous (no `tracing_appender::non_blocking` worker), so
/// there is no background flush-on-drop guard to keep alive — every event is
/// written on the calling thread. This stays as a marker type so the
/// `init_logging` API and `main`'s `let _guard = …` contract are unchanged.
pub struct LoggerGuard;

impl LoggerGuard {
    fn empty() -> Self {
        Self
    }
}

/// A synchronous, self-healing daily rolling file writer for tracing (#190).
///
/// Wraps `tracing_appender::rolling::daily` (reused for correct UTC date
/// handling and rotation) but deliberately avoids `tracing_appender::non_blocking`:
///
///   * The non-blocking worker thread swallows IO errors (`worker.rs`:
///     `Err(_) => {}`) while still draining the channel, so after a single
///     write failure every later line is dropped silently and the file freezes
///     with the process alive and no error surfaced. It also drops events when
///     its bounded buffer fills under load.
///   * Writing on the calling thread surfaces write errors to
///     tracing-subscriber's stderr fallback instead of vanishing.
///   * On a write error the inner appender is rebuilt, so the next event
///     reopens the file — recovering from an fd closed out-of-band (logrotate,
///     external close) instead of staying frozen until restart. The rolling
///     appender alone only reopens on date rollover.
///
/// Debug file logging is opt-in (`-d`), so the synchronous IO cost is an
/// acceptable trade for a log that is actually reliable.
pub(crate) struct ResilientFileWriter {
    default_log_dir: PathBuf,
    prefix: String,
    // Built lazily on the first actual write, NOT at construction. The file
    // layer is always attached but runtime-gated by `debug_logs_enabled()`
    // (#678): when the gate is off, no event reaches `make_writer`, so a
    // disabled process never creates an empty log directory or file.
    // Dynamic per-profile appenders are keyed by target log directory (#184).
    appenders: std::sync::Mutex<HashMap<PathBuf, tracing_appender::rolling::RollingFileAppender>>,
}

impl ResilientFileWriter {
    pub(crate) fn new(default_log_dir: PathBuf, prefix: String) -> Self {
        Self {
            default_log_dir,
            prefix,
            appenders: std::sync::Mutex::new(HashMap::new()),
        }
    }

    /// Test-only: create a writer with a temporary directory (#1077).
    #[cfg(test)]
    pub(crate) fn new_for_test() -> Self {
        let temp_dir =
            std::env::temp_dir().join(format!("opencrabs_log_test_{}", std::process::id()));
        Self::new(temp_dir, "test".to_string())
    }

    /// Test-only: acquire the inner mutex to simulate a blocked write (#1077).
    #[cfg(test)]
    pub(crate) fn appender_lock_for_test(
        &self,
    ) -> Result<
        std::sync::MutexGuard<'_, HashMap<PathBuf, tracing_appender::rolling::RollingFileAppender>>,
        std::sync::TryLockError<()>,
    > {
        self.appenders
            .lock()
            .map_err(|_| std::sync::TryLockError::WouldBlock)
    }

    /// Create the log directory (+ a `.gitignore` covering all runtime files)
    /// and open the daily rolling appender. Called on the first write and on
    /// self-heal after a write failure.
    fn build(log_dir: &PathBuf, prefix: &str) -> tracing_appender::rolling::RollingFileAppender {
        // Best-effort dir + gitignore. Failures here surface as write errors
        // below (which self-heal), so ignore the Result rather than panic.
        if std::fs::create_dir_all(log_dir).is_ok() {
            let gitignore_path = log_dir
                .parent()
                .unwrap_or(log_dir.as_path())
                .join(".gitignore");
            if !gitignore_path.exists() {
                std::fs::write(
                    &gitignore_path,
                    "# Ignore all OpenCrabs runtime files\n*\n!.gitignore\n",
                )
                .ok();
            }
        }
        tracing_appender::rolling::daily(log_dir, prefix)
    }
}

impl<'a> tracing_subscriber::fmt::writer::MakeWriter<'a> for ResilientFileWriter {
    type Writer = ResilientFileGuard<'a>;
    fn make_writer(&'a self) -> Self::Writer {
        // Resolve target directory in calling task context: task-local profile override
        // takes precedence over the process default log directory (#184).
        let target_log_dir = crate::config::profile::profile_home_override()
            .map(|h| h.join("logs"))
            .unwrap_or_else(|| self.default_log_dir.clone());

        // Block on the lock rather than skipping the event.
        //
        // This used `try_lock` and dropped the event on `WouldBlock`, on the
        // reasoning that a held lock meant a thread stuck on a slow write.
        // `WouldBlock` only means some other thread holds it right now, which
        // in an agent logging from tool execution, streaming, channels and the
        // TUI at once is the normal case. The guard fired constantly and threw
        // log lines away under ordinary load (#1115).
        //
        // Appender writes are fast and every other consumer of this mutex
        // already blocks on it, so blocking here is both correct and what the
        // rest of the code assumes.
        //
        // Poisoning recovery below is the part that fixes #1077: a panic while
        // holding the lock must not silence logging for the rest of the run.
        let appenders = match self.appenders.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        ResilientFileGuard {
            parent: self,
            target_log_dir,
            appenders: Some(appenders),
        }
    }
}

pub(crate) struct ResilientFileGuard<'a> {
    parent: &'a ResilientFileWriter,
    target_log_dir: PathBuf,
    appenders: Option<
        std::sync::MutexGuard<'a, HashMap<PathBuf, tracing_appender::rolling::RollingFileAppender>>,
    >,
}

impl std::io::Write for ResilientFileGuard<'_> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        // If the guard is None (mutex contention), discard the write (#1077).
        let guard = match self.appenders.as_mut() {
            Some(g) => g,
            None => return Ok(buf.len()), // pretend success to avoid error spam
        };
        let target_dir = &self.target_log_dir;
        let prefix = &self.parent.prefix;
        let appender = guard
            .entry(target_dir.clone())
            .or_insert_with(|| ResilientFileWriter::build(target_dir, prefix));

        let result = appender.write(buf);
        if result.is_err() {
            // Self-heal: rebuild the appender so the next event reopens the file
            // instead of every subsequent write hitting the same dead handle.
            let new_appender = ResilientFileWriter::build(target_dir, prefix);
            guard.insert(target_dir.clone(), new_appender);
        }
        result
    }

    fn flush(&mut self) -> std::io::Result<()> {
        if let Some(guard) = self.appenders.as_mut()
            && let Some(appender) = guard.get_mut(&self.target_log_dir)
        {
            return appender.flush();
        }
        Ok(())
    }
}

/// A `MakeWriter` that redacts secrets from every event before they reach the
/// wrapped writer.
///
/// The bot token leaks through the *default* behaviour of formatting a
/// `reqwest` error, so it can be reintroduced by any future log line on a
/// Telegram call (#1322). Redacting per call site would mean remembering at
/// more than a hundred of them. This sits at the one place every event has to
/// pass through instead, so a new call site is covered the day it is written.
pub(crate) struct ScrubbingWriter<W>(pub(crate) W);

impl<'a, W: tracing_subscriber::fmt::MakeWriter<'a>> tracing_subscriber::fmt::MakeWriter<'a>
    for ScrubbingWriter<W>
{
    type Writer = ScrubbingGuard<W::Writer>;

    fn make_writer(&'a self) -> Self::Writer {
        ScrubbingGuard(self.0.make_writer())
    }

    fn make_writer_for(&'a self, meta: &tracing::Metadata<'_>) -> Self::Writer {
        ScrubbingGuard(self.0.make_writer_for(meta))
    }
}

/// The per-event writer produced by [`ScrubbingWriter`].
pub(crate) struct ScrubbingGuard<W>(pub(crate) W);

impl<W: std::io::Write> std::io::Write for ScrubbingGuard<W> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        // Non-UTF8 output is not something this formatter produces; pass it
        // through untouched rather than lose the event to a lossy conversion.
        let Ok(text) = std::str::from_utf8(buf) else {
            return self.0.write(buf);
        };
        match super::redact::scrub(text) {
            // Nothing to redact: the overwhelming majority of lines, written
            // through unchanged so the fast path costs one substring check.
            std::borrow::Cow::Borrowed(_) => self.0.write(buf),
            // Redacted output is shorter than the input, so report the input
            // length: the caller's bytes were all accepted, and reporting the
            // short count would make `write_all` re-send the tail and
            // duplicate part of the line.
            std::borrow::Cow::Owned(clean) => {
                self.0.write_all(clean.as_bytes())?;
                Ok(buf.len())
            }
        }
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.0.flush()
    }
}

/// Initialize the logging system.
///
/// Returns a guard that must be kept alive for the duration of the program.
///
/// # Behavior (#678)
/// A single subscriber is installed once (tracing forbids re-init), carrying two
/// layers whose on/off state is controlled at runtime rather than baked in:
/// - **File layer** — daily rolling files in `~/.opencrabs/logs/`, gated per
///   event by [`debug_logs_enabled`]. The gate is seeded here from
///   `config.debug_mode` (the effective `--debug` state) and can later be
///   flipped by config hot-reload via [`apply_debug_logs_from_config`]. While
///   the gate is off, no event reaches the (lazy) writer, so no log files are
///   created — matching the old "no `-d`, no files" behavior.
/// - **Console layer** — minimal warnings, to stderr for non-TUI callers or to
///   `sink` for the TUI (avoids corrupting the terminal UI).
pub fn init_logging(config: LogConfig) -> Result<LoggerGuard, Box<dyn std::error::Error>> {
    use tracing_subscriber::filter::filter_fn;
    use tracing_subscriber::fmt::writer::BoxMakeWriter;

    // Seed the runtime gate + the forced-by-flag marker from the launch-time
    // debug mode. run() re-applies the config toggle on top once config loads.
    DEBUG_LOGS_ENABLED.store(config.debug_mode, Ordering::Relaxed);
    DEBUG_FORCED_BY_FLAG.store(config.debug_mode, Ordering::Relaxed);

    // File layer: DEBUG detail plus the third-party noise directives. Level is
    // fixed at DEBUG (not `config.log_level`) so the file captures full detail
    // whenever the gate is ON, including when a hot-reload enables it from a
    // process that launched without `-d`.
    let file_env = EnvFilter::from_default_env()
        .add_directive(Level::DEBUG.into())
        .add_directive("rusqlite=warn".parse()?)
        .add_directive("hyper=warn".parse()?)
        .add_directive("h2=warn".parse()?)
        .add_directive("reqwest=warn".parse()?)
        .add_directive("tower=warn".parse()?)
        .add_directive("slack_morphism=warn".parse()?)
        // whatsapp-rust logs TODO stubs for unimplemented upstream handlers — suppress
        .add_directive("whatsapp_rust::client=error".parse()?)
        .add_directive("whatsapp_rust=warn".parse()?)
        // whatsapp-rust also emits under CUSTOM targets that the module
        // directives above never match: "Client/Keepalive" pings every ~30s
        // and "UnifiedSession" time-offset/append chatter (thousands of
        // lines a day between them, #400).
        .add_directive("Client=warn".parse()?)
        .add_directive("UnifiedSession=warn".parse()?);

    // Self-healing synchronous daily rolling writer — see `ResilientFileWriter`
    // for the #190 rationale; now lazy so a disabled gate creates no files.
    let file_appender = ResilientFileWriter::new(config.log_dir.clone(), config.log_prefix.clone());
    let file_layer = tracing_subscriber::fmt::layer()
        .with_writer(ScrubbingWriter(file_appender))
        .with_timer(LocalTime)
        .with_ansi(false) // No colors in log files
        .with_target(true)
        .with_thread_ids(true)
        .with_line_number(true)
        .with_file(true)
        .with_filter(file_env)
        // Runtime on/off gate. Re-evaluated per event so config hot-reload takes
        // effect immediately; keep it as the outer filter so `make_writer` (and
        // thus lazy file creation) never fires while debug logging is off.
        .with_filter(filter_fn(|_meta| debug_logs_enabled()));

    // Console layer: minimal, WARN + opencrabs=info. stderr for non-TUI, sink
    // for the TUI so log lines never corrupt the on-screen interface.
    let console_env = EnvFilter::from_default_env()
        .add_directive(Level::WARN.into())
        .add_directive("opencrabs=info".parse()?);
    let console_writer: BoxMakeWriter = if config.console_output {
        BoxMakeWriter::new(std::io::stderr)
    } else {
        BoxMakeWriter::new(std::io::sink)
    };
    let console_layer = tracing_subscriber::fmt::layer()
        .with_writer(ScrubbingWriter(console_writer))
        .with_timer(LocalTime)
        .with_ansi(config.console_output)
        .with_target(false)
        .compact()
        .with_filter(console_env);

    tracing_subscriber::registry()
        .with(file_layer)
        .with(console_layer)
        .init();

    if debug_logs_enabled() {
        tracing::info!("🚀 OpenCrabs debug logging enabled");
        tracing::info!("📁 Log directory: {}", config.log_dir.display());
    }

    Ok(LoggerGuard::empty())
}

/// Convenience function to setup logging from CLI args
pub fn setup_from_cli(debug: bool) -> Result<LoggerGuard, Box<dyn std::error::Error>> {
    let config = LogConfig::new().with_debug_mode(debug);
    init_logging(config)
}

/// Resolve the directory where debug log files live — the same path the writer
/// uses (`DEBUG_LOGS_LOCATION` override, else `~/.opencrabs/logs`). Readers MUST
/// resolve this rather than a CWD-relative path, or a daemon (whose working dir
/// isn't home) reports an empty directory (#190 secondary).
pub fn log_dir() -> PathBuf {
    if let Ok(dir) = std::env::var("DEBUG_LOGS_LOCATION") {
        PathBuf::from(dir)
    } else {
        crate::config::opencrabs_home().join("logs")
    }
}

/// Whether a directory entry filename is one of our rolling daily log files
/// (`<prefix>.YYYY-MM-DD`). The files carry NO `.log` extension, so the old
/// `extension == "log"` checks matched zero files — making `logs status` report
/// 0, `logs view` find nothing, and `cleanup_old_logs` never prune (#190).
pub fn is_log_file(file_name: &str) -> bool {
    file_name
        .strip_prefix(DEFAULT_LOG_PREFIX)
        .is_some_and(|rest| rest.starts_with('.'))
}

/// Get the path to the current (most recent) log file, if any exist.
pub fn get_log_path() -> Option<PathBuf> {
    let dir = log_dir();
    if !dir.exists() {
        return None;
    }
    std::fs::read_dir(&dir)
        .ok()?
        .filter_map(|entry| entry.ok())
        .filter(|entry| entry.file_name().to_str().is_some_and(is_log_file))
        .max_by_key(|entry| entry.metadata().ok()?.modified().ok())
        .map(|entry| entry.path())
}

/// Clean up old log files based on max age
pub fn cleanup_old_logs(max_age_days: u64) -> Result<usize, Box<dyn std::error::Error>> {
    let dir = log_dir();
    if !dir.exists() {
        return Ok(0);
    }

    let max_age = std::time::Duration::from_secs(max_age_days * 24 * 60 * 60);
    let now = std::time::SystemTime::now();
    let mut removed = 0;

    for entry in std::fs::read_dir(&dir)? {
        let entry = entry?;
        let path = entry.path();

        if entry.file_name().to_str().is_some_and(is_log_file)
            && let Ok(metadata) = entry.metadata()
            && let Ok(modified) = metadata.modified()
            && let Ok(age) = now.duration_since(modified)
            && age > max_age
            && std::fs::remove_file(&path).is_ok()
        {
            removed += 1;
        }
    }

    Ok(removed)
}

/// Remove the regular files in `dir` whose mtime is older than `max_age`.
///
/// Directories and symlinks are skipped, never recursed into: a subdirectory
/// may have its own owner and its own sweep (`<home>/tmp/detached` is aged out
/// by `work_status::cleanup_stale`), and this purge must not reach inside it.
/// `file_type()` is lstat-based, so a symlink is skipped rather than followed
/// to a target outside the directory.
///
/// A missing directory is normal (nothing to do); any other scan failure is
/// warned about. A failed unlink is warned about and the sweep continues — one
/// unremovable file must neither abort the purge nor vanish silently.
fn sweep_aged_files(dir: &std::path::Path, max_age: std::time::Duration) -> usize {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return 0,
        Err(e) => {
            tracing::warn!("Failed to scan {} for aged temp files: {e}", dir.display());
            return 0;
        }
    };

    let now = std::time::SystemTime::now();
    let mut removed = 0;

    for entry in entries.flatten() {
        if !entry.file_type().is_ok_and(|kind| kind.is_file()) {
            continue;
        }

        let aged = entry
            .metadata()
            .and_then(|metadata| metadata.modified())
            .ok()
            .and_then(|modified| now.duration_since(modified).ok())
            .is_some_and(|age| age > max_age);
        if !aged {
            continue;
        }

        let path = entry.path();
        match std::fs::remove_file(&path) {
            Ok(()) => removed += 1,
            Err(e) => tracing::warn!("Failed to remove aged temp file {}: {e}", path.display()),
        }
    }

    removed
}

/// The `<home>/tmp` subdirectories that HAVE their own sweep leg, and so must
/// never be reported as leaks: `files` and the loose files in `tmp/` itself are
/// aged out by `sweep_aged_files`, `runs` and `detached` by
/// `work_status::sweep_stale_runs_in`. Anything else under `tmp/` is swept by
/// nobody — `sweep_aged_files` skips directories rather than recursing — and is
/// what `warn_unswept_tmp_subdirs` exists to make visible (#1194).
const SWEPT_TMP_SUBDIRS: [&str; 3] = ["files", "runs", "detached"];

/// Whether `name` is a subdirectory of `<home>/tmp` that no sweep leg owns.
///
/// Pure, so the decision can be pinned without a filesystem or a subscriber.
/// A non-UTF-8 name cannot equal any of [`SWEPT_TMP_SUBDIRS`] and is therefore
/// reported: an unnameable directory is exactly the kind of thing that would
/// otherwise sit there forever, and a false report here costs one log line.
pub(crate) fn is_unswept_tmp_subdir(name: &std::ffi::OsStr) -> bool {
    name.to_str()
        .is_none_or(|name| !SWEPT_TMP_SUBDIRS.contains(&name))
}

/// The most recent mtime reachable in ONE level of `dir`: the directory's own
/// mtime, or the newest mtime among its direct children, whichever is later.
///
/// The directory's own mtime moves only when an entry is created, removed or
/// renamed inside it — not when an existing file's contents change — so it
/// understates the age of a directory something is still appending to. The
/// newest direct child is therefore the better liveness signal, and this is a
/// liveness question: a directory that looks dead is what we report.
///
/// One `readdir` plus one `symlink_metadata` per direct child, and nothing
/// deeper: this must never become the recursion the sweep deliberately avoids.
/// `symlink_metadata` is lstat, so a symlink is measured rather than followed
/// to a target outside `tmp/`. A child whose mtime cannot be read is skipped; a
/// directory whose mtime cannot be read at all yields `None` (reported as
/// unknown age rather than guessed).
pub(crate) fn newest_activity(dir: &std::path::Path) -> Option<std::time::SystemTime> {
    let mut newest = std::fs::symlink_metadata(dir)
        .and_then(|meta| meta.modified())
        .ok();

    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            let Ok(modified) =
                std::fs::symlink_metadata(entry.path()).and_then(|meta| meta.modified())
            else {
                continue;
            };
            if newest.is_none_or(|current| modified > current) {
                newest = Some(modified);
            }
        }
    }

    newest
}

/// `age` in the coarsest unit that still says something useful.
fn describe_age(age: std::time::Duration) -> String {
    let secs = age.as_secs();
    if secs >= 86_400 {
        format!("{:.1} days", secs as f64 / 86_400.0)
    } else if secs >= 3_600 {
        format!("{:.1} hours", secs as f64 / 3_600.0)
    } else {
        format!("{secs}s")
    }
}

/// Warn, once per directory, about every subdirectory of `<home>/tmp` that no
/// sweep leg owns (#1194).
///
/// The set of `tmp/` subdirectories is open-ended: any tool, probe or lane that
/// writes `<home>/tmp/<anything>/` creates a directory that
/// `sweep_aged_files` skips forever, because it does not recurse. Measured on
/// ops at `3a4b4999`: `tmp/mmap-probe` (1.5 GB) survived ~12 maintenance sweeps
/// over three days and `tmp/probe858` survived 18 days, with nothing in the log
/// to say so.
///
/// Log only — no deletion, no recursion, no rename. The remedy (an explicit
/// leg, or moving the writer out of `tmp/`) needs a human decision about
/// liveness, which is why the three known names are exempt and everything else
/// is merely reported.
pub(crate) fn warn_unswept_tmp_subdirs(home_tmp: &std::path::Path) {
    let entries = match std::fs::read_dir(home_tmp) {
        Ok(entries) => entries,
        // No `tmp/` yet is normal, not a leak.
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return,
        Err(e) => {
            tracing::warn!(
                "Failed to scan {} for unswept temp subdirectories: {e}",
                home_tmp.display()
            );
            return;
        }
    };

    let now = std::time::SystemTime::now();

    for entry in entries.flatten() {
        // `is_dir` is lstat-based, so a symlink to a directory is not reported
        // as one: this pass only ever describes real subdirectories.
        if !entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            continue;
        }
        if !is_unswept_tmp_subdir(&entry.file_name()) {
            continue;
        }

        let path = entry.path();
        // `unknown age` rather than a guess: a directory whose mtimes cannot be
        // read is still worth reporting, and inventing an age would misstate how
        // long the leak has been there.
        let age =
            match newest_activity(&path).and_then(|modified| now.duration_since(modified).ok()) {
                Some(age) => describe_age(age),
                None => "unknown age".to_string(),
            };
        tracing::warn!(
            "Unswept temp directory {} (newest activity {age} ago): no sweep leg reclaims it — \
             add an explicit one, or move its writer out of tmp/",
            path.display()
        );
    }
}

/// Clean up orphaned temp files older than `max_age_days`, across every
/// directory OpenCrabs writes throwaway files into:
///
/// - `<home>/tmp/files` — channel image uploads (Telegram, WhatsApp, Slack,
///   Trello) saved via `process_file_with_vision`. This single purge replaces
///   the per-channel cleanup spawns.
/// - `<home>/tmp` — loose scratch files written beside those subdirectories,
///   which a `files/`-only read left behind forever.
/// - the tool-output spill dir — tool results spilled to disk when a result
///   exceeds the inline budget. Production resolves it to a fixed absolute path,
///   `/tmp/opencrabs/tool_output`, shared by every profile on the host, hence
///   swept by path rather than by home; a test build under a home override
///   resolves it to that home's own spill dir instead
///   (`tool_loop::tool_output_dir`, #930). Either way the leg is swept and
///   counted, so the retention tests can assert an exact count without racing a
///   sibling process's sweep of a host-shared directory.
/// - `<home>/tmp/runs` — captured run streams and their `.cap` markers (#692).
///   Reached through `work_status::sweep_stale_runs`, NOT through a bare
///   `sweep_aged_files` call, because a run writes continuously and a plain
///   mtime sweep would unlink the stream of a still-running child. This
///   function is that leg's **single owner** (#848): it runs on every surface
///   and on every CLI invocation, while `work_status::cleanup_stale` — the
///   boot status sweep called from `subagent/reconcile.rs` — now sweeps only
///   the status directory. Both used to sweep runs, and since both run on
///   every boot the duplicate cost a second `readdir` of `tmp/runs` plus a
///   `stat` per capture for nothing.
///
/// `<home>/tmp/detached` is deliberately absent: it already has its own
/// startup sweep (the merged boot pass in `subagent/reconcile.rs`). Subdirectories
/// are never recursed into, so sweeping `<home>/tmp` cannot double-count them;
/// the two directories that DO have their own owner are listed above explicitly,
/// for exactly that reason.
///
/// # Unswept subdirectories are reported, not deleted (#1194)
///
/// Because directories are skipped rather than recursed, the set of `tmp/`
/// subdirectories is open-ended and anything outside the three known names is
/// immortal. `warn_unswept_tmp_subdirs` closes the observability half: it reads
/// `<home>/tmp` once per call, and warns about each subdirectory
/// that is not `files`, `runs` or `detached`, naming it and its newest activity.
/// Nothing is deleted and nothing is recursed into — the three known names need
/// liveness-aware legs, not mtime sweeps, and an unknown directory may too. The
/// point is that a leak appears in the log on the first sweep instead of
/// surviving indefinitely (`tmp/mmap-probe`, 1.5 GB, went unreported across ~12
/// sweeps), leaving the remedy — an explicit leg, or moving the writer out of
/// `tmp/` — to whoever reads the line. This report is the one thing here that
/// runs even when `max_age_days` is `0`: it reads only.
///
/// # Two windows (#849)
///
/// `max_age_days` governs everything above EXCEPT a finished detached command's
/// run captures, which age out on `command_run_days` — the command population is
/// ~58k captures on a 7-day window and half of them are past two days, read once
/// by the boot pass and never again. `work_status::sweep_stale_runs` picks the
/// window per run from its status record's kind; the sub-agent arm keeps
/// `max_age_days`. Both are resolved by the caller, so this function never reads
/// config.
///
/// A window of `0` disables the purge. It cannot fall out of the comparison on
/// its own: the test is `age > max_age`, which a zero window satisfies for
/// every file that was not written this instant — so `0` would wipe the whole
/// directory rather than spare it. The guard lives here rather than at the
/// call site so the meaning of `0` is a property of the sweep, and every
/// caller gets it. `command_run_days == 0` means "keep finished commands
/// forever", which the runs leg expresses as a cutoff at `UNIX_EPOCH`.
/// `0` silences the deletion, not the leak report: that report deletes nothing,
/// so it sits outside the zero-window branch — an operator who disabled the
/// purge is the one most likely to have a directory growing unswept.
///
/// Infallible by design: a startup purge must never be the reason startup
/// fails, and every individual failure is warned about rather than swallowed.
pub fn cleanup_old_temp_files(max_age_days: u64, command_run_days: u64) -> usize {
    // Profile-aware: purge the active profile's tmp tree (where save_to_temp
    // writes), not the default root — otherwise a profile's temp files never
    // get cleaned.
    let home_tmp = crate::config::opencrabs_home().join("tmp");

    let removed = if max_age_days == 0 {
        0
    } else {
        sweep_temp_legs(&home_tmp, max_age_days, command_run_days)
    };

    // The leak report runs AFTER the legs and OUTSIDE the zero-window branch: it
    // deletes nothing, so `0` ("delete nothing") must not silence it, and the
    // operator who disabled the purge is the one most likely to have a directory
    // growing unswept.
    warn_unswept_tmp_subdirs(&home_tmp);

    removed
}

/// Run the deletion legs of the temp purge over `home_tmp`; `max_age_days` is
/// guaranteed non-zero by the caller (see [`cleanup_old_temp_files`]).
fn sweep_temp_legs(home_tmp: &std::path::Path, max_age_days: u64, command_run_days: u64) -> usize {
    let max_age = std::time::Duration::from_secs(max_age_days * 24 * 60 * 60);

    let mut removed = sweep_aged_files(&home_tmp.join("files"), max_age);
    removed += sweep_aged_files(home_tmp, max_age);
    // `tool_output_dir()`, not the constant: production resolves to the fixed
    // `/tmp/opencrabs/tool_output`, while a test build under a home override
    // resolves to that home's own spill dir (#930) — which is what lets the
    // retention tests assert an exact count instead of racing a sibling's sweep
    // of the host-shared directory.
    removed += sweep_aged_files(
        &crate::brain::agent::service::tool_loop::tool_output_dir(),
        max_age,
    );

    // The runs leg is delegated, not reimplemented: its rule includes a
    // liveness check that a bare mtime sweep cannot express (see the doc block).
    // A failure here is warned about like any other sweep failure rather than
    // propagated — an unreadable runs directory must not cost the other three
    // legs, and this function is documented as infallible.
    //
    // Two windows, not one (#849). A capture belongs to a run, and the run's
    // KIND decides how long it is kept: a finished detached command's streams
    // are dead weight after `command_run_days`, while a sub-agent's are kept on
    // the generic `max_age`. The caller resolves both, so this function never
    // re-reads config to answer a question it was handed.
    let windows = crate::brain::agent::service::work_status::StaleWindows::from_ages(
        retention_age(command_run_days),
        Some(max_age),
    );
    match crate::brain::agent::service::work_status::sweep_stale_runs_in(
        home_tmp.join("runs"),
        home_tmp.join("detached"),
        windows,
    ) {
        Ok((_scanned, runs_removed)) => removed += runs_removed,
        Err(e) => tracing::warn!("Failed to sweep run captures for aged temp files: {e}"),
    }

    removed
}

/// `days` as an age, or `None` for "keep forever" when it is zero.
///
/// The same convention the row prunes use, and the one `sweep_stale_runs`
/// expresses as a cutoff at `UNIX_EPOCH`: a zero is an operator saying "do not
/// delete", never "delete everything".
fn retention_age(days: u64) -> Option<std::time::Duration> {
    match days {
        0 => None,
        days => Some(std::time::Duration::from_secs(days * 24 * 60 * 60)),
    }
}
