//! Shared primitives for resolving an external helper binary (issue #1281).
//!
//! Two modules resolve a binary by hand: `brain/tools/codemode/worker.rs` (the
//! `monty` sandbox worker) and `rtk/rewrite.rs` (the `rtk` output filter). They
//! carried two copies of the same candidate walk, and neither compared the
//! resolved binary against its pinned version — so a stale binary on a host was
//! used silently.
//!
//! This module holds ONLY the primitives they share:
//!
//! - [`candidate_paths`] — the walk: `exe_dir/name`, `exe_dir/bin/name`, then
//!   each `PATH` entry, in order. Pure: no filesystem access, no env.
//! - [`is_executable_file`] — a regular file carrying an execute bit (unix),
//!   else `is_file()`. A file that exists but cannot be run is not a candidate.
//! - [`version_matches`] — the pin comparison, so both callers compare the same
//!   way and a different version that merely CONTAINS the pin (`0.40.01` vs
//!   `0.40.0`) cannot pass.
//! - [`probe_version_stdout`] — run `<candidate> --version` and hand back its
//!   stdout, or `None` when it could not be spawned or exited non-zero (a miss,
//!   never a panic). Its async twin, `probe_version_stdout_async`, is compiled
//!   only under the `rtk` feature — the one resolver that cannot block on a
//!   process spawn.
//!
//! The POLICY deliberately does NOT live here. The two resolvers keep opposite
//! contracts, and both are pinned by tests:
//!
//! - monty fails CLOSED (`WorkerNotFound`), and its operator override is
//!   authoritative: a set `OPENCRABS_MONTY_BIN` naming the wrong version is a
//!   hard error, not a cue to search on.
//! - rtk fails OPEN (`None` → the bash command runs unrewritten), so a
//!   wrong-version binary is simply a miss, which makes the auto-download arm
//!   reachable again.
//!
//! A single generic resolver would have to pick one return type and would
//! regress one of those two contracts.

use std::path::{Path, PathBuf};

/// Which slot of the walk a candidate came from.
///
/// Carried so a caller can keep its own order without duplicating the walk:
/// monty has never searched `exe_dir/bin` and skips that slot, while rtk
/// searches all three.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CandidateSlot {
    /// `exe_dir/name` — beside the running executable.
    BesideExe,
    /// `exe_dir/bin/name` — a bundled `bin/` subdirectory.
    ExeBin,
    /// One `PATH` entry joined with the binary name.
    Path,
}

/// One place a binary of this name could live.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Candidate {
    /// Which slot of the walk produced this path.
    pub(crate) slot: CandidateSlot,
    /// The full path that is tested.
    pub(crate) path: PathBuf,
}

/// The candidate walk, in order: `exe_dir/name`, `exe_dir/bin/name`, then each
/// `PATH` entry joined with `name`.
///
/// Pure: every input is a parameter, so the order is asserted in a test without
/// a real `PATH` or a real binary. An unresolvable `exe_dir` (`None`) and an
/// empty `path_dirs` each contribute no candidate.
pub(crate) fn candidate_paths(
    name: &str,
    exe_dir: Option<&Path>,
    path_dirs: &[PathBuf],
) -> impl Iterator<Item = Candidate> {
    let mut out = Vec::with_capacity(path_dirs.len() + 2);
    if let Some(dir) = exe_dir {
        out.push(Candidate {
            slot: CandidateSlot::BesideExe,
            path: dir.join(name),
        });
        out.push(Candidate {
            slot: CandidateSlot::ExeBin,
            path: dir.join("bin").join(name),
        });
    }
    for dir in path_dirs {
        out.push(Candidate {
            slot: CandidateSlot::Path,
            path: dir.join(name),
        });
    }
    out.into_iter()
}

/// Whether `path` is a regular file we could execute.
///
/// The execute-bit check is unix-only; elsewhere (Windows) a regular file is
/// the most the platform gives us, so existence is the test. Deliberately does
/// not consult `PATHEXT` — both callers join a name they already know.
#[cfg(unix)]
pub(crate) fn is_executable_file(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    meta.is_file() && meta.permissions().mode() & 0o111 != 0
}

/// [`is_executable_file`] on a platform without an execute bit: a regular file
/// is the most the platform offers, so existence as a file is the test.
#[cfg(not(unix))]
pub(crate) fn is_executable_file(path: &Path) -> bool {
    std::fs::metadata(path).is_ok_and(|meta| meta.is_file())
}

/// Whether a `--version` output names exactly the pinned version.
///
/// Matched as a whole token, never as a substring: `rtk 0.40.01` must not pass
/// a `0.40.0` pin. A token ends at whitespace, `(`/`)` or `,`, which covers the
/// shapes both binaries print (`monty-runtime 1.8.0-beta.4`, `rtk 0.40.0`).
pub(crate) fn version_matches(version_output: &str, pinned: &str) -> bool {
    if pinned.is_empty() {
        return false;
    }
    version_output
        .split(|c: char| c.is_whitespace() || c == '(' || c == ')' || c == ',')
        .any(|token| token == pinned)
}

/// Runs `<path> --version` and returns its stdout, or `None` when the process
/// could not be spawned or exited non-zero.
///
/// Every caller treats `None` as a miss: a candidate whose version cannot be
/// read is a candidate that has not proven it is the pinned build. Never
/// panics on a spawn error.
pub(crate) fn probe_version_stdout(path: &Path) -> Option<String> {
    let output = std::process::Command::new(path)
        .arg("--version")
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// The async twin of [`probe_version_stdout`], for the rtk resolver — which
/// must never block a tokio worker thread on a process spawn (#125).
#[cfg(feature = "rtk")]
pub(crate) async fn probe_version_stdout_async(path: &Path) -> Option<String> {
    let output = tokio::process::Command::new(path)
        .arg("--version")
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
        .await
        .ok()?;
    if !output.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&output.stdout).into_owned())
}
