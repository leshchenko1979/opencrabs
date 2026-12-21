//! Tests for the shared binary-resolution primitives (`crate::utils::bin_resolve`,
//! issue #1281).
//!
//! What these are FOR, in one sentence each:
//!
//! 1. **The walk order is the contract** — `exe_dir/name`, `exe_dir/bin/name`,
//!    then each `PATH` entry, in that order, so a caller cannot silently
//!    reorder slots.
//! 2. **A non-executable file is not a candidate** — the regression pin for
//!    defect 2 of #1281 (rtk accepted `exists() && is_file()`).
//! 3. **The pin comparison is exact** — a longer version that CONTAINS the pin
//!    (`0.40.01` vs `0.40.0`) must not pass.

use crate::utils::bin_resolve::{
    CandidateSlot, candidate_paths, is_executable_file, probe_version_stdout, version_matches,
};
use std::path::{Path, PathBuf};

#[test]
fn candidate_walk_yields_exe_dir_then_bin_then_path_in_order() {
    let exe_dir = PathBuf::from("/opt/opencrabs");
    let path_dirs = vec![PathBuf::from("/usr/local/bin"), PathBuf::from("/usr/bin")];

    let got: Vec<(CandidateSlot, PathBuf)> = candidate_paths("monty", Some(&exe_dir), &path_dirs)
        .map(|c| (c.slot, c.path))
        .collect();

    assert_eq!(
        got,
        vec![
            (CandidateSlot::BesideExe, exe_dir.join("monty")),
            (CandidateSlot::ExeBin, exe_dir.join("bin").join("monty")),
            (
                CandidateSlot::Path,
                PathBuf::from("/usr/local/bin").join("monty")
            ),
            (CandidateSlot::Path, PathBuf::from("/usr/bin").join("monty")),
        ],
        "the walk must be exe_dir/name, exe_dir/bin/name, then each PATH entry in order"
    );
}

#[test]
fn candidate_walk_skips_the_exe_slots_when_the_exe_dir_is_unresolvable() {
    let path_dirs = vec![PathBuf::from("/a"), PathBuf::from("/b")];

    let got: Vec<PathBuf> = candidate_paths("rtk", None, &path_dirs)
        .map(|c| c.path)
        .collect();

    assert_eq!(
        got,
        vec![PathBuf::from("/a/rtk"), PathBuf::from("/b/rtk")],
        "an unresolvable exe_dir contributes no candidate; PATH order is preserved"
    );
}

#[test]
fn candidate_walk_keeps_an_empty_path_entry_verbatim() {
    // A trailing/empty PATH entry joins as just the binary name; the walk is
    // pure and does not interpret it, it only preserves what the caller gave.
    let got: Vec<PathBuf> = candidate_paths("rtk", None, &[PathBuf::from("")])
        .map(|c| c.path)
        .collect();
    assert_eq!(got, vec![PathBuf::from("rtk")]);
}

#[test]
fn a_non_executable_file_is_not_a_candidate() {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!(
            "oc-bin-resolve-noexec-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("scratch dir");
        let path = dir.join("rtk");
        std::fs::write(&path, b"#!/bin/sh\nexit 0\n").expect("write");

        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).expect("chmod 755");
        assert!(
            is_executable_file(&path),
            "a 0o755 regular file is a candidate"
        );

        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).expect("chmod 644");
        assert!(
            !is_executable_file(&path),
            "a 0o644 regular file must NOT be a candidate — the execute bit is the check"
        );
    }
}

#[test]
fn a_missing_path_or_a_directory_is_not_a_candidate() {
    assert!(!is_executable_file(Path::new(
        "/definitely/not/a/real/binary/rtk"
    )));
    let dir = std::env::temp_dir().join(format!("oc-bin-resolve-dir-{}", std::process::id()));
    let _ = std::fs::create_dir_all(&dir);
    assert!(
        !is_executable_file(&dir),
        "a directory is not a candidate even though it exists"
    );
}

#[test]
fn version_matches_an_exact_token_and_rejects_a_longer_one() {
    assert!(version_matches("rtk 0.40.0\n", "0.40.0"));
    assert!(version_matches(
        "monty-runtime 1.8.0-beta.4\n",
        "1.8.0-beta.4"
    ));
    assert!(version_matches(
        "rtk 0.40.0 (abc123 2026-01-01)\n",
        "0.40.0"
    ));
    assert!(
        !version_matches("rtk 0.40.01\n", "0.40.0"),
        "a version that merely CONTAINS the pin must not pass — no substring match"
    );
    assert!(
        !version_matches("rtk 0.40.0-beta.1\n", "0.40.0"),
        "a prerelease of the pinned version is a different version"
    );
    assert!(!version_matches("", "0.40.0"));
    assert!(!version_matches("rtk 0.40.0\n", ""));
}

#[test]
fn probe_version_stdout_is_none_for_a_path_that_cannot_be_spawned() {
    assert!(
        probe_version_stdout(Path::new("/definitely/not/a/real/binary/rtk")).is_none(),
        "a probe that cannot spawn must be None (a miss), never a panic"
    );
}
