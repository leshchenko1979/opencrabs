//! Locating the `monty` sandbox worker binary — fail closed, never in-process.
//!
//! CodeMode drives a `monty subprocess` worker over framed stdio (see
//! `monty_pool`). The interpreter is deliberately NOT linked into this binary:
//! a sandbox crash (stack overflow, allocator abort) must kill a child, never
//! the daemon. So there is exactly one way to get a sandbox — find a worker
//! executable — and no fallback. If no worker can be found, CodeMode is
//! disabled and says so; it never silently degrades to running the program
//! in-process.
//!
//! Resolution order (first hit wins):
//!
//! 1. `OPENCRABS_MONTY_BIN` — an explicit operator override.
//! 2. `monty` sitting beside the daemon executable (a bundled worker).
//! 3. `monty` on `PATH`.
//! 4. Hard error naming the env var and the install route.
//!
//! Every candidate must be a regular file that is executable; a path that
//! exists but is not runnable is skipped rather than returned, because
//! handing `monty_pool` a non-executable fails later with a much worse error.

use std::path::{Path, PathBuf};

/// The env var an operator sets to point at a worker explicitly.
pub const MONTY_BIN_ENV: &str = "OPENCRABS_MONTY_BIN";

/// The worker's file name, both beside the daemon and on `PATH`.
pub const MONTY_BIN_NAME: &str = "monty";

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
    /// something unusable. The remedy differs: telling this operator to
    /// "install `monty` on PATH" would send them after a fix that cannot work,
    /// because a rejected override is fatal and PATH is never consulted.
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
                "{MONTY_BIN_ENV} is set but does not point at an executable file, so the search \
                 stopped there: a set override is authoritative, and silently running a different \
                 worker than the one you configured is the failure it exists to prevent. Fix the \
                 path, or unset it to search beside the daemon and on PATH."
            )
        } else {
            format!(
                "Set {MONTY_BIN_ENV} to a worker binary, or install `{MONTY_BIN_NAME}` on PATH."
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
/// `monty`. There is no other outcome — in particular, no in-process path.
pub fn resolve_monty_worker(search: &WorkerSearch) -> Result<PathBuf, WorkerNotFound> {
    let mut searched = Vec::new();

    // 1. Explicit override. A SET-but-unusable override is an error the
    //    operator must see, not a cue to silently try the next candidate: it
    //    means their configuration is wrong, and guessing past it hides that.
    if let Some(raw) = search.env_override.as_deref() {
        let candidate = PathBuf::from(raw);
        if is_executable_file(&candidate) {
            return Ok(candidate);
        }
        // RETURN the error here; do not fall through. Continuing the search
        // would hand the operator a DIFFERENT worker than the one they
        // configured, which is the exact failure this env var exists to
        // prevent — and it would do it silently. A set-but-unusable override is
        // a configuration error, so it is reported as one, naming the path.
        searched.push(format!("{MONTY_BIN_ENV}={raw} (not an executable file)"));
        return Err(WorkerNotFound {
            searched,
            override_rejected: true,
        });
    } else {
        searched.push(format!("{MONTY_BIN_ENV} (unset)"));
    }

    // 2. Beside the daemon — the slot a bundled worker would occupy. Nothing
    //    ships there today (the second-binary cost is deferred), but the slot
    //    is searched so a distribution that adds one needs no code change.
    match &search.exe_dir {
        Some(dir) => {
            let candidate = dir.join(MONTY_BIN_NAME);
            if is_executable_file(&candidate) {
                return Ok(candidate);
            }
            searched.push(format!("{} (not found)", candidate.display()));
        }
        None => searched.push("daemon directory (unresolvable)".to_string()),
    }

    // 3. PATH, in order.
    for dir in &search.path_dirs {
        let candidate = dir.join(MONTY_BIN_NAME);
        if is_executable_file(&candidate) {
            return Ok(candidate);
        }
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

/// Whether `path` is a regular file we could execute.
///
/// The execute-bit check is unix-only; elsewhere (Windows) a regular file with
/// a `.exe`-ish extension is all the platform gives us, so existence is the
/// test. Deliberately does not consult `PATHEXT` — `monty` is a POSIX-shaped
/// worker name and Windows support here is unverified.
fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Creates a throwaway executable file under the test's temp dir.
    fn fake_worker(dir: &Path, name: &str) -> PathBuf {
        std::fs::create_dir_all(dir).expect("temp dir");
        let path = dir.join(name);
        std::fs::write(&path, b"#!/bin/sh\nexit 0\n").expect("write fake worker");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).expect("chmod");
        }
        path
    }

    fn scratch(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "oc-codemode-worker-{tag}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("scratch dir");
        dir
    }

    // ── branch 1: OPENCRABS_MONTY_BIN wins over everything else ─────────────

    #[test]
    fn the_env_override_wins_over_bundled_and_path() {
        let root = scratch("env-wins");
        let override_bin = fake_worker(&root.join("explicit"), "monty");
        let bundled = fake_worker(&root.join("beside"), "monty");
        let on_path = fake_worker(&root.join("path"), "monty");

        let search = WorkerSearch {
            env_override: Some(override_bin.display().to_string()),
            exe_dir: Some(bundled.parent().unwrap().to_path_buf()),
            path_dirs: vec![on_path.parent().unwrap().to_path_buf()],
        };
        assert_eq!(
            resolve_monty_worker(&search).expect("override resolves"),
            override_bin,
            "an explicit OPENCRABS_MONTY_BIN must win over the bundled slot and PATH"
        );
    }

    // ── branch 2: a bundled worker beside the daemon ────────────────────────

    #[test]
    fn a_worker_beside_the_daemon_is_found_before_path() {
        let root = scratch("beside");
        let beside = fake_worker(&root.join("beside"), "monty");
        let on_path = fake_worker(&root.join("path"), "monty");

        let search = WorkerSearch {
            env_override: None,
            exe_dir: Some(beside.parent().unwrap().to_path_buf()),
            path_dirs: vec![on_path.parent().unwrap().to_path_buf()],
        };
        assert_eq!(
            resolve_monty_worker(&search).expect("bundled resolves"),
            beside,
            "the bundled slot is searched before PATH"
        );
    }

    // ── branch 3: PATH ──────────────────────────────────────────────────────

    #[test]
    fn a_worker_on_path_is_found_in_order() {
        let root = scratch("path");
        let second = fake_worker(&root.join("second"), "monty");
        let empty_first = root.join("empty-first");
        std::fs::create_dir_all(&empty_first).expect("dir");

        let search = WorkerSearch {
            env_override: None,
            exe_dir: None,
            // The first PATH entry holds no worker: the search must continue
            // rather than stop at the first directory.
            path_dirs: vec![empty_first, second.parent().unwrap().to_path_buf()],
        };
        assert_eq!(
            resolve_monty_worker(&search).expect("PATH resolves"),
            second,
            "a worker in a later PATH entry is still found"
        );
    }

    // ── branch 4: fail closed, and the error names the env var ──────────────

    #[test]
    fn no_worker_anywhere_fails_closed_naming_the_env_var() {
        let root = scratch("absent");
        let search = WorkerSearch {
            env_override: None,
            exe_dir: Some(root.join("no-such-dir")),
            path_dirs: vec![root.join("also-empty")],
        };

        let err = resolve_monty_worker(&search).expect_err("must not resolve a worker");
        let message = err.message();
        assert!(
            message.contains(MONTY_BIN_ENV),
            "the failure must name {MONTY_BIN_ENV} — it is the one actionable fix: {message}"
        );
        assert!(
            message.contains("disabled"),
            "the failure must read as CodeMode being disabled: {message}"
        );
        assert!(
            message.contains("never falls back to an in-process interpreter"),
            "the fail-closed contract must be stated, not implied: {message}"
        );
        assert!(
            !err.searched.is_empty(),
            "the operator needs to see where we looked"
        );
    }

    #[test]
    fn a_set_but_unusable_override_is_reported_not_skipped_silently() {
        let root = scratch("bad-override");
        let on_path = fake_worker(&root.join("path"), "monty");
        let search = WorkerSearch {
            env_override: Some(root.join("does-not-exist").display().to_string()),
            exe_dir: None,
            path_dirs: vec![on_path.parent().unwrap().to_path_buf()],
        };

        let err = resolve_monty_worker(&search).expect_err("a bad override is not a fallback cue");
        assert!(
            err.searched.iter().any(|s| s.contains(MONTY_BIN_ENV)),
            "the searched list must show the override was tried and why it failed: {:?}",
            err.searched
        );
    }

    #[test]
    fn a_non_executable_file_is_not_accepted_as_a_worker() {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let root = scratch("noexec");
            let path = root.join("monty");
            std::fs::write(&path, b"not a program").expect("write");
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).expect("chmod");

            let search = WorkerSearch {
                env_override: Some(path.display().to_string()),
                exe_dir: None,
                path_dirs: Vec::new(),
            };
            assert!(
                resolve_monty_worker(&search).is_err(),
                "a non-executable file must not be handed to monty_pool as the worker"
            );
        }
    }

    // ── the structural guarantee: there is no in-process interpreter ────────

    /// The fail-closed contract is only real if the alternative does not exist
    /// in the build at all. `monty-runtime` is the crate that provides the
    /// in-process interpreter, and it is deliberately NOT a dependency — so a
    /// future fallback would have to add it, and this test refuses that.
    #[test]
    fn no_in_process_interpreter_is_linked_into_the_daemon() {
        let manifest = std::fs::read_to_string("Cargo.toml").expect("Cargo.toml readable");
        // Dependency LINES only — the manifest names `monty-runtime` in a
        // comment explaining its absence, and a substring check would trip on
        // that explanation rather than on a real dependency.
        for line in manifest.lines() {
            let code = line.split('#').next().unwrap_or("").trim();
            assert!(
                !code.starts_with("monty-runtime"),
                "Cargo.toml must not DEPEND on monty-runtime: that is the in-process interpreter, \
                 and an in-process sandbox takes the daemon down with it on a stack overflow. The \
                 only supported route is a `monty` subprocess worker resolved by worker.rs. \
                 Offending line: {line}"
            );
        }
        // And no CodeMode module may reach for an in-process API. `worker.rs`
        // itself is deliberately NOT scanned: it names these strings in this
        // very assertion, so scanning it would always fail.
        for (file, source) in [
            ("run.rs", include_str!("run.rs")),
            ("bindings.rs", include_str!("bindings.rs")),
            ("mod.rs", include_str!("mod.rs")),
        ] {
            for forbidden in ["monty_runtime", "MontyRepl", "monty::run"] {
                assert!(
                    !source.contains(forbidden),
                    "codemode/{file} must not reference `{forbidden}` — no in-process fallback \
                     exists; the only route to a sandbox is the `monty` subprocess worker"
                );
            }
        }
    }
}
