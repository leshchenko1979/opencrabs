//! Resolver tests for the `monty` sandbox worker — the fail-closed contract and
//! the version pin assert (issue #1281).
//!
//! These originally lived as an inline `#[cfg(test)] mod tests` at the foot of
//! `src/brain/tools/codemode/worker.rs`; they moved here per the house rule in
//! CONTRIBUTING.md ("Every test goes under `src/tests/`") while the version
//! assert landed. The resolver takes a [`WorkerSearch`] struct and an injected
//! `--version` probe, so nothing here touches the host's real `PATH` or needs a
//! real `monty` binary.

use crate::brain::tools::codemode::worker::{
    MONTY_BIN_ENV, MONTY_PINNED_VERSION, VersionProbe, WorkerSearch, resolve_monty_worker,
    resolve_monty_worker_with_probe,
};
use std::path::{Path, PathBuf};

/// What the real `monty --version` prints for the pinned build.
///
/// `monty --version` prints `monty-runtime <version>`; the version is taken
/// from [`MONTY_PINNED_VERSION`] so a pin bump updates this automatically,
/// while `monty_pinned_version_matches_the_cargo_pin` below pins the const to
/// `Cargo.toml`.
fn pinned_output() -> String {
    format!("monty-runtime {MONTY_PINNED_VERSION}\n")
}

/// The previous worker's `--version`, used as the wrong-version candidate.
fn stale_output() -> String {
    "monty-runtime 1.7.0\n".to_string()
}

/// A probe that reports the pinned version for every path.
fn pinned_probe() -> impl Fn(&Path) -> Option<String> {
    |_| Some(pinned_output())
}

/// A probe whose every candidate reports `1.7.0` (the previous worker).
fn stale_probe() -> impl Fn(&Path) -> Option<String> {
    |_| Some(stale_output())
}

/// A probe whose `--version` invocation cannot run at all (spawn failure).
fn failing_probe() -> impl Fn(&Path) -> Option<String> {
    |_| None
}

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
        resolve_monty_worker_with_probe(&search, &pinned_probe()).expect("override resolves"),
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
        resolve_monty_worker_with_probe(&search, &pinned_probe()).expect("bundled resolves"),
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
        resolve_monty_worker_with_probe(&search, &pinned_probe()).expect("PATH resolves"),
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

    let err =
        resolve_monty_worker_with_probe(&search, &pinned_probe()).expect_err("must not resolve");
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

    let err = resolve_monty_worker_with_probe(&search, &pinned_probe())
        .expect_err("a bad override is not a fallback cue");
    assert!(
        err.override_rejected,
        "a rejected override must be flagged as such so the remedy reads correctly"
    );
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
            resolve_monty_worker_with_probe(&search, &pinned_probe()).is_err(),
            "a non-executable file must not be handed to monty_pool as the worker"
        );
    }
}

// ── issue #1281: the version pin assert ─────────────────────────────────

/// A matching version is accepted — today's happy path, unchanged.
#[test]
fn a_matching_version_candidate_is_accepted() {
    let root = scratch("version-match");
    let worker = fake_worker(&root.join("bin"), "monty");
    let probe = &pinned_probe();

    let search = WorkerSearch {
        env_override: Some(worker.display().to_string()),
        exe_dir: None,
        path_dirs: Vec::new(),
    };
    assert_eq!(
        resolve_monty_worker_with_probe(&search, probe).expect("pinned version resolves"),
        worker
    );
}

/// A wrong-version candidate is NOT authoritative: it is skipped and the
/// search continues to a later candidate that reports the pinned version.
#[test]
fn a_wrong_version_candidate_is_skipped_and_the_search_continues() {
    let root = scratch("version-skip");
    let stale_beside = fake_worker(&root.join("beside"), "monty");
    let pinned_on_path = fake_worker(&root.join("path"), "monty");

    // The stale worker sits in the EARLIER slot (beside the daemon); the
    // pinned one is on PATH. The stale one must lose.
    let probe: VersionProbe<'_> = &|path: &Path| {
        if path == stale_beside.as_path() {
            Some(stale_output())
        } else {
            Some(pinned_output())
        }
    };
    let search = WorkerSearch {
        env_override: None,
        exe_dir: Some(stale_beside.parent().unwrap().to_path_buf()),
        path_dirs: vec![pinned_on_path.parent().unwrap().to_path_buf()],
    };

    assert_eq!(
        resolve_monty_worker_with_probe(&search, probe).expect("the pinned worker still resolves"),
        pinned_on_path,
        "a stale worker beside the daemon must not stop the search"
    );
}

/// No candidate reports the pin → fail closed, and the `searched` list names
/// the version mismatch (both versions) so an operator can see why their
/// installed `monty` was not used.
#[test]
fn only_a_wrong_version_worker_fails_closed_naming_the_mismatch() {
    let root = scratch("version-only-stale");
    let stale = fake_worker(&root.join("path"), "monty");

    let search = WorkerSearch {
        env_override: None,
        exe_dir: None,
        path_dirs: vec![stale.parent().unwrap().to_path_buf()],
    };
    let err = resolve_monty_worker_with_probe(&search, &stale_probe())
        .expect_err("a stale worker must not resolve");

    let searched = err.searched.join(" | ");
    assert!(
        searched.contains("1.7.0") && searched.contains(MONTY_PINNED_VERSION),
        "searched must name BOTH the reported and the pinned version: {searched}"
    );
    let message = err.message();
    assert!(
        message.contains(MONTY_PINNED_VERSION),
        "the disabled message must name the pinned version: {message}"
    );
}

/// `OPENCRABS_MONTY_BIN` is authoritative: a set override naming the wrong
/// version is a HARD ERROR naming both versions, never a silent fall-through
/// to a worker the operator did not configure.
#[test]
fn a_wrong_version_override_is_a_hard_error_naming_both_versions() {
    let root = scratch("version-override");
    let stale_override = fake_worker(&root.join("explicit"), "monty");
    let pinned_on_path = fake_worker(&root.join("path"), "monty");

    let search = WorkerSearch {
        env_override: Some(stale_override.display().to_string()),
        exe_dir: None,
        path_dirs: vec![pinned_on_path.parent().unwrap().to_path_buf()],
    };
    let err = resolve_monty_worker_with_probe(&search, &stale_probe())
        .expect_err("a wrong-version override must not resolve");

    assert!(
        err.override_rejected,
        "a wrong-version override must be flagged rejected, not treated as a PATH miss"
    );
    let searched = err.searched.join(" | ");
    assert!(
        searched.contains("1.7.0"),
        "the reported version must be named: {searched}"
    );
    assert!(
        searched.contains(MONTY_PINNED_VERSION),
        "the pinned version must be named: {searched}"
    );
    assert!(
        !searched.contains(&pinned_on_path.display().to_string()),
        "the search must STOP at a rejected override rather than consult PATH: {searched}"
    );
}

/// A `--version` probe that cannot run (spawn failure / non-zero exit) is a
/// miss, never a panic — and it does not resolve a worker either.
#[test]
fn a_candidate_whose_version_probe_fails_is_a_miss() {
    let root = scratch("version-probe-fails");
    let broken = fake_worker(&root.join("path"), "monty");

    let search = WorkerSearch {
        env_override: None,
        exe_dir: None,
        path_dirs: vec![broken.parent().unwrap().to_path_buf()],
    };
    let err = resolve_monty_worker_with_probe(&search, &failing_probe())
        .expect_err("a worker whose version cannot be read must not resolve");
    assert!(
        err.searched.iter().any(|s| s.contains("--version")),
        "searched must say the version probe failed: {:?}",
        err.searched
    );
}

/// `MONTY_PINNED_VERSION` is the `monty-pool` pin in `Cargo.toml`, read from
/// the manifest at test time (the same shape as the fail-closed assertion).
#[test]
fn monty_pinned_version_matches_the_cargo_pin() {
    let manifest = std::fs::read_to_string("Cargo.toml").expect("Cargo.toml readable");
    let pin_of = |dep: &str| -> Option<String> {
        for line in manifest.lines() {
            let code = line.split('#').next().unwrap_or("").trim();
            let Some(rest) = code.strip_prefix(dep) else {
                continue;
            };
            let rest = rest.trim_start();
            if !rest.starts_with('=') {
                continue;
            }
            // `monty-pool = { version = "=1.8.0-beta.4", ... }`
            let start = rest.find('"')? + 1;
            let end = rest[start..].find('"')? + start;
            let spec = &rest[start..end];
            return Some(spec.trim_start_matches('=').to_string());
        }
        None
    };

    for dep in ["monty-pool", "monty-types", "monty-proto"] {
        let pin = pin_of(dep).unwrap_or_else(|| panic!("{dep} exact pin not found in Cargo.toml"));
        assert_eq!(
            MONTY_PINNED_VERSION, pin,
            "MONTY_PINNED_VERSION must equal the {dep} pin in Cargo.toml — a version bump must \
             update both, and now a half-done bump fails this test instead of shipping a worker \
             the resolver refuses"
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
        ("run.rs", include_str!("../brain/tools/codemode/run.rs")),
        (
            "bindings.rs",
            include_str!("../brain/tools/codemode/bindings.rs"),
        ),
        ("mod.rs", include_str!("../brain/tools/codemode/mod.rs")),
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

/// `resolve_monty_worker` (the live, real-probe entry point) still fails
/// closed on an empty search. Uses no fake binary, so this also pins that the
/// production signature is unchanged for `run.rs`.
#[test]
fn the_production_entry_point_still_fails_closed_on_an_empty_search() {
    let root = scratch("prod-entry");
    let search = WorkerSearch {
        env_override: None,
        exe_dir: Some(root.join("no-such-dir")),
        path_dirs: vec![root.join("also-empty")],
    };
    assert!(
        resolve_monty_worker(&search).is_err(),
        "with nothing on disk, resolution must fail closed"
    );
}
