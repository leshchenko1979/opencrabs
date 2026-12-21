//! Locating the `monty` sandbox worker binary — fail closed, never in-process.
//!
//! CodeMode drives a `monty subprocess` worker over framed stdio (see
//! `monty_pool`). The interpreter is deliberately NOT linked into this binary:
//! a sandbox crash (stack overflow, allocator abort) must kill a child, never
//! the daemon. So there is exactly one way to get a sandbox — find a worker
//! executable that reports the pinned version — and no fallback. If no worker
//! can be found, CodeMode is disabled and says so; it never silently degrades
//! to running the program in-process.
//!
//! Resolution order (first hit wins):
//!
//! 1. `OPENCRABS_MONTY_BIN` — an explicit operator override. Authoritative: a
//!    set override that is not a usable worker of the pinned version is a hard
//!    error, never a cue to search on.
//! 2. `monty` sitting beside the daemon executable (a bundled worker).
//! 3. `monty` on `PATH`.
//! 4. Hard error naming the env var and the install route.
//!
//! Every candidate must be a regular file that is executable AND whose
//! `--version` reports [`MONTY_PINNED_VERSION`] (issue #1281). A path that
//! exists but is not runnable, or is runnable but is a different version, is
//! skipped rather than returned: a stale worker beside the daemon or on `PATH`
//! must not be authoritative, and handing `monty_pool` the wrong build fails
//! later at spawn/decode with an error that names nothing about versions.

use std::path::{Path, PathBuf};

use crate::utils::bin_resolve::{
    CandidateSlot, candidate_paths, is_executable_file, probe_version_stdout, version_matches,
};

/// The env var an operator sets to point at a worker explicitly.
pub const MONTY_BIN_ENV: &str = "OPENCRABS_MONTY_BIN";

/// The worker's file name, both beside the daemon and on `PATH`.
pub const MONTY_BIN_NAME: &str = "monty";

/// The monty version this build is pinned to.
///
/// Taken from `monty_types::MONTY_VERSION` (the version the compiled-in monty
/// crate reports) rather than a second hand-written literal, so the pin cannot
/// drift from the dependency without a compile error. The
/// `monty_pinned_version_matches_the_cargo_pin` test binds it to the
/// `monty-pool` / `monty-types` / `monty-proto` `=1.8.0-beta.4` pins in
/// `Cargo.toml`.
pub const MONTY_PINNED_VERSION: &str = monty_types::MONTY_VERSION;

/// Reads a candidate's `--version` stdout, or `None` when the probe could not
/// run it. Injected into [`resolve_monty_worker_with_probe`] so a test can fake
/// the version without a real `monty` binary on the host.
pub type VersionProbe<'a> = &'a dyn Fn(&Path) -> Option<String>;

/// Why no worker could be found.
///
/// There is deliberately no third arm: the resolver cannot "succeed with
/// nothing", which is what makes an in-process fallback impossible to write
/// by accident.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkerNotFound {
    /// Human-readable account of every place that was searched, in order.
    pub searched: Vec<String>,
    /// Set when the search stopped early because [`MONTY_BIN_ENV`] was set to
    /// something unusable — not an executable file, or not the pinned version.
    /// The remedy differs: telling this operator to "install `monty` on PATH"
    /// would send them after a fix that cannot work, because a rejected
    /// override is fatal and PATH is never consulted.
    pub override_rejected: bool,
}

impl WorkerNotFound {
    /// The message CodeMode reports when it is disabled for want of a worker.
    ///
    /// Names the env var FIRST because that is the one actionable fix, and
    /// states the fail-closed contract so an operator reading a log does not
    /// wonder whether some other path quietly ran their program.
    pub fn message(&self) -> String {
        let remedy = if self.override_rejected {
            format!(
                "{MONTY_BIN_ENV} is set but does not point at an executable worker of the pinned \
                 version ({MONTY_PINNED_VERSION}), so the search stopped there: a set override \
                 is authoritative, and silently running a different worker than the one you \
                 configured is the failure it exists to prevent. Fix the path (or put the pinned \
                 worker there), or unset it to search beside the daemon and on PATH."
            )
        } else {
            format!(
                "Set {MONTY_BIN_ENV} to a worker binary, or install `{MONTY_BIN_NAME}` \
                 {MONTY_PINNED_VERSION} on PATH."
            )
        };
        format!(
            "CodeMode is disabled: no `{MONTY_BIN_NAME}` sandbox worker found. {remedy} Searched: \
             {}. CodeMode never falls back to an in-process interpreter — a sandbox crash must not \
             take the daemon with it.",
            self.searched.join("; ")
        )
    }
}

impl std::fmt::Display for WorkerNotFound {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message())
    }
}

impl std::error::Error for WorkerNotFound {}

/// The inputs the search needs, separated from the process environment so all
/// four branches are testable without mutating a real `PATH`.
#[derive(Debug, Clone, Default)]
pub struct WorkerSearch {
    /// Value of [`MONTY_BIN_ENV`], if set.
    pub env_override: Option<String>,
    /// Directory holding the running daemon executable, if it could be found.
    pub exe_dir: Option<PathBuf>,
    /// `PATH` entries, in order.
    pub path_dirs: Vec<PathBuf>,
}

impl WorkerSearch {
    /// Builds the search from the live process environment.
    pub fn from_env() -> Self {
        let exe_dir = std::env::current_exe()
            .ok()
            .and_then(|exe| exe.parent().map(Path::to_path_buf));
        let path_dirs = std::env::var_os("PATH")
            .map(|path| std::env::split_paths(&path).collect())
            .unwrap_or_default();
        Self {
            env_override: std::env::var(MONTY_BIN_ENV)
                .ok()
                .filter(|v| !v.trim().is_empty()),
            exe_dir,
            path_dirs,
        }
    }
}

/// Resolves the worker path, or explains every place that was searched.
///
/// # Errors
/// [`WorkerNotFound`] when none of the three locations holds an executable
/// `monty` reporting [`MONTY_PINNED_VERSION`]. There is no other outcome — in
/// particular, no in-process path.
pub fn resolve_monty_worker(search: &WorkerSearch) -> Result<PathBuf, WorkerNotFound> {
    resolve_monty_worker_with_probe(search, &probe_version_stdout)
}

/// [`resolve_monty_worker`] with the `--version` probe injected, so tests can
/// exercise every version arm without a real `monty` binary on the host.
///
/// # Errors
/// [`WorkerNotFound`] — see [`resolve_monty_worker`].
pub fn resolve_monty_worker_with_probe(
    search: &WorkerSearch,
    probe: VersionProbe<'_>,
) -> Result<PathBuf, WorkerNotFound> {
    let mut searched = Vec::new();

    // 1. Explicit override. A SET-but-unusable override is an error the
    //    operator must see, not a cue to silently try the next candidate: it
    //    means their configuration is wrong, and guessing past it hides that.
    if let Some(raw) = search.env_override.as_deref() {
        let candidate = PathBuf::from(raw);
        let rejection = if is_executable_file(&candidate) {
            version_verdict(&candidate, probe).err()
        } else {
            Some("not an executable file".to_string())
        };
        if let Some(reason) = rejection {
            // RETURN the error here; do not fall through. Continuing the search
            // would hand the operator a DIFFERENT worker than the one they
            // configured, which is the exact failure this env var exists to
            // prevent — and it would do it silently. A set-but-unusable override
            // is a configuration error, so it is reported as one, naming the
            // path and (for a version mismatch) both versions.
            searched.push(format!("{MONTY_BIN_ENV}={raw} ({reason})"));
            return Err(WorkerNotFound {
                searched,
                override_rejected: true,
            });
        }
        return Ok(candidate);
    }
    searched.push(format!("{MONTY_BIN_ENV} (unset)"));

    // 2 + 3. Beside the daemon, then PATH, in that order. The shared walk also
    //    yields `exe_dir/bin`, which monty has never searched, so that one slot
    //    is skipped here rather than altering this resolver's order. Nothing
    //    ships beside the daemon today (the second-binary cost is deferred), but
    //    the slot is searched so a distribution that adds one needs no code
    //    change.
    for candidate in candidate_paths(MONTY_BIN_NAME, search.exe_dir.as_deref(), &search.path_dirs) {
        if candidate.slot == CandidateSlot::ExeBin {
            continue;
        }
        if !is_executable_file(&candidate.path) {
            // The beside-daemon slot is named when it holds nothing (it is the
            // one an operator expects to be populated); PATH entries holding
            // nothing are summarized below instead of listed N times.
            if candidate.slot == CandidateSlot::BesideExe {
                searched.push(format!("{} (not found)", candidate.path.display()));
            }
            continue;
        }
        match version_verdict(&candidate.path, probe) {
            Ok(()) => return Ok(candidate.path),
            // A binary IS there and does not match the pin: always named,
            // because that is the answer to "why was my installed monty not
            // used?" — and the reason carries both versions.
            Err(reason) => searched.push(format!("{} ({reason})", candidate.path.display())),
        }
    }
    if search.exe_dir.is_none() {
        searched.push("daemon directory (unresolvable)".to_string());
    }
    if search.path_dirs.is_empty() {
        searched.push("PATH (empty or unset)".to_string());
    } else {
        searched.push(format!("{} PATH director(ies)", search.path_dirs.len()));
    }

    Err(WorkerNotFound {
        searched,
        override_rejected: false,
    })
}

/// Resolves against the live process environment.
///
/// # Errors
/// [`WorkerNotFound`] — see [`resolve_monty_worker`].
pub fn resolve_monty_worker_from_env() -> Result<PathBuf, WorkerNotFound> {
    resolve_monty_worker(&WorkerSearch::from_env())
}

/// `Ok(())` when `candidate`'s `--version` proves it is
/// [`MONTY_PINNED_VERSION`]; otherwise the reason it was rejected, naming BOTH
/// versions whenever one was reported.
fn version_verdict(candidate: &Path, probe: VersionProbe<'_>) -> Result<(), String> {
    match probe(candidate) {
        None => Err(format!(
            "`--version` failed to run; pinned {MONTY_PINNED_VERSION}"
        )),
        Some(output) if version_matches(&output, MONTY_PINNED_VERSION) => Ok(()),
        Some(output) => Err(format!(
            "reports `{}`, pinned {MONTY_PINNED_VERSION}",
            first_line(&output)
        )),
    }
}

/// The first non-empty line of a `--version` output, for an error message.
fn first_line(output: &str) -> &str {
    output
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("")
}
