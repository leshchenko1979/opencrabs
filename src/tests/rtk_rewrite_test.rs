//! Tests for `src/rtk/rewrite.rs` — moved out of an inline `#[cfg(test)]
//! mod tests` block so the project keeps every test under `src/tests/`.

use crate::rtk::rewrite::{
    RTK_VERSION, RtkVersionProbe, first_command_token, is_rtk_supported, resolve_rtk_candidate,
};
use crate::rtk::{is_rtk_available, rewrite_command};
use crate::utils::bin_resolve::CandidateSlot;
use futures::future::BoxFuture;
use std::path::{Path, PathBuf};

#[test]
fn test_first_command_token_simple() {
    assert_eq!(first_command_token("git status"), "git");
    assert_eq!(first_command_token("cargo build"), "cargo");
    assert_eq!(first_command_token("echo hello"), "echo");
}

#[test]
fn test_first_command_token_with_env() {
    assert_eq!(first_command_token("FOO=bar git status"), "git");
    assert_eq!(first_command_token("PATH=/usr/bin cargo test"), "cargo");
}

#[test]
fn test_rtk_supported() {
    assert!(is_rtk_supported("git"));
    assert!(is_rtk_supported("cargo"));
    assert!(is_rtk_supported("npm"));
    assert!(is_rtk_supported("docker"));
    assert!(!is_rtk_supported("echo"));
    assert!(!is_rtk_supported("cat"));
    assert!(!is_rtk_supported("rm"));
}

#[test]
fn test_rtk_blocklist() {
    assert!(!is_rtk_supported("sudo"));
    assert!(!is_rtk_supported("ssh"));
    assert!(!is_rtk_supported("vim"));
    assert!(!is_rtk_supported("rtk"));
}

#[test]
fn test_rtk_supported_with_path() {
    assert!(is_rtk_supported("/usr/bin/git"));
    assert!(is_rtk_supported("/usr/local/bin/cargo"));
}

#[tokio::test]
async fn test_rewrite_git_status() {
    if !is_rtk_available().await {
        return;
    }
    let result = rewrite_command("git status").await;
    assert!(result.is_some());
    let r = result.unwrap();
    assert!(r.was_rewritten);
    assert_eq!(r.rewritten_command, "rtk git status");
}

#[tokio::test]
async fn test_rewrite_echo_not_supported() {
    let result = rewrite_command("echo hello").await;
    assert!(result.is_none());
}

#[tokio::test]
async fn test_rewrite_already_rtk() {
    let result = rewrite_command("rtk git status").await;
    assert!(result.is_none());
}

#[tokio::test]
async fn test_rewrite_sudo_blocked() {
    let result = rewrite_command("sudo git pull").await;
    assert!(result.is_none());
}

#[tokio::test]
async fn test_rewrite_chained_command() {
    if !is_rtk_available().await {
        return;
    }
    let result = rewrite_command("git status && echo done").await;
    assert!(result.is_some());
    let r = result.unwrap();
    assert_eq!(r.rewritten_command, "rtk git status && echo done");
}

#[tokio::test]
async fn test_rewrite_empty_command() {
    let result = rewrite_command("").await;
    assert!(result.is_none());
}

#[tokio::test]
async fn test_rewrite_cargo_test() {
    if !is_rtk_available().await {
        return;
    }
    let result = rewrite_command("cargo test --release").await;
    assert!(result.is_some());
    let r = result.unwrap();
    assert_eq!(r.rewritten_command, "rtk cargo test --release");
}

#[tokio::test]
async fn test_rewrite_npm_install() {
    if !is_rtk_available().await {
        return;
    }
    let result = rewrite_command("npm install express").await;
    assert!(result.is_some());
    let r = result.unwrap();
    assert_eq!(r.rewritten_command, "rtk npm install express");
}

#[tokio::test]
async fn test_rewrite_env_prefix() {
    if !is_rtk_available().await {
        return;
    }
    let result = rewrite_command("RUST_LOG=debug cargo build").await;
    assert!(result.is_some());
    let r = result.unwrap();
    assert_eq!(r.rewritten_command, "rtk RUST_LOG=debug cargo build");
}

// ─── No-block regression test (issue #125) ──────────────────────────
//
// Pin the async contract: `is_rtk_available` and `rewrite_command` must
// not block any tokio worker. The original sync `std::process::Command`
// implementation deadlocked the runtime when called from a single-worker
// scheduler under concurrent load — that was the Telegram-daemon-hang
// pattern in issue #125. This test runs both call paths concurrently on
// a `current_thread` flavour runtime; a regression that re-introduces a
// sync `which`/`std::process::Command` call would hang the test instead
// of returning, and the configured 5-second timeout would fail it.

#[test]
fn concurrent_rtk_calls_never_block_single_worker_runtime() {
    use std::time::Duration;
    use tokio::time::timeout;

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("current_thread runtime");

    rt.block_on(async {
        let mut handles = Vec::new();
        for _ in 0..32 {
            handles.push(tokio::spawn(async {
                let _ = is_rtk_available().await;
                let _ = rewrite_command("git status").await;
                let _ = rewrite_command("echo hello").await;
                let _ = rewrite_command("RUST_LOG=debug cargo build").await;
            }));
        }

        let joined = futures::future::join_all(handles);
        timeout(Duration::from_secs(5), joined).await.expect(
            "RTK calls hung a single-worker runtime — sync std::process::Command \
             was likely reintroduced (issue #125 regression)",
        );
    });
}

// ─── Version pin assert + shared walk (issue #1281) ─────────────────
//
// The rtk resolver used to take the FIRST hit from `exists() && is_file()`
// without ever asking its version, so a stale binary on PATH was used silently
// and `download_and_install_rtk` was unreachable while one sat there. These
// tests drive `resolve_rtk_candidate` with an injected `--version` probe, so
// nothing here needs a real `rtk` binary on the host.

/// A throwaway executable file under the test's temp dir.
fn fake_rtk(dir: &Path) -> PathBuf {
    std::fs::create_dir_all(dir).expect("temp dir");
    let path = dir.join("rtk");
    std::fs::write(&path, b"#!/bin/sh\nexit 0\n").expect("write fake rtk");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).expect("chmod");
    }
    path
}

fn rtk_scratch(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "oc-rtk-resolve-{tag}-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("scratch dir");
    dir
}

/// The `rtk --version` line the pinned release prints.
fn pinned_rtk_output() -> String {
    format!("rtk {RTK_VERSION}\n")
}

/// A probe reporting one fixed `--version` output for every candidate.
///
/// The `+ Send + Sync` bound is required for the opaque return type to coerce
/// into [`RtkVersionProbe`] (which is `Send + Sync` because the resolver runs
/// on tokio); without it the coercion is a type error even though the closure
/// itself satisfies both.
fn fixed_probe(
    output: Option<String>,
) -> impl Fn(PathBuf) -> BoxFuture<'static, Option<String>> + Send + Sync {
    move |_: PathBuf| {
        let out = output.clone();
        Box::pin(async move { out })
    }
}

/// A matching-version candidate is accepted and keeps its slot.
#[tokio::test]
async fn rtk_matching_version_candidate_is_accepted() {
    let root = rtk_scratch("match");
    let bundled = fake_rtk(&root.join("exe"));
    let probe = fixed_probe(Some(pinned_rtk_output()));
    let probe: &RtkVersionProbe = &probe;

    let found = resolve_rtk_candidate("rtk", Some(&root.join("exe")), &[], probe)
        .await
        .expect("the pinned version must resolve");
    assert_eq!(found.path, bundled);
    assert_eq!(found.slot, CandidateSlot::BesideExe);
}

/// A stale candidate is SKIPPED — the search continues to a later slot holding
/// the pinned version, so a stale binary beside the daemon or earlier on PATH
/// is not authoritative.
#[tokio::test]
async fn rtk_wrong_version_candidate_is_skipped_and_search_continues() {
    let root = rtk_scratch("stale-skip");
    let stale_beside = fake_rtk(&root.join("exe"));
    let pinned_on_path = fake_rtk(&root.join("path"));
    let pinned = pinned_rtk_output();
    let stale = stale_beside.clone();
    let probe = move |path: PathBuf| -> BoxFuture<'static, Option<String>> {
        // Cloned per call: a closure that hands a captured value to an inner
        // `async move` would otherwise be `FnOnce`, and a probe is called once
        // per candidate.
        let stale = stale.clone();
        let pinned = pinned.clone();
        Box::pin(async move {
            if path == stale {
                Some("rtk 0.1.0\n".to_string())
            } else {
                Some(pinned)
            }
        })
    };
    let probe: &RtkVersionProbe = &probe;

    let found = resolve_rtk_candidate("rtk", Some(&root.join("exe")), &[root.join("path")], probe)
        .await
        .expect("the pinned candidate later in the walk must still resolve");
    assert_eq!(found.path, pinned_on_path);
    assert_eq!(found.slot, CandidateSlot::Path);
}

/// Every candidate is the wrong version → `None`, which is what reaches the
/// `download_and_install_rtk` arm instead of using a stale binary.
#[tokio::test]
async fn rtk_only_wrong_version_candidates_return_none() {
    let root = rtk_scratch("all-stale");
    let _stale = fake_rtk(&root.join("exe"));
    let probe = fixed_probe(Some("rtk 0.1.0\n".to_string()));
    let probe: &RtkVersionProbe = &probe;

    let found =
        resolve_rtk_candidate("rtk", Some(&root.join("exe")), &[root.join("path")], probe).await;
    assert!(
        found.is_none(),
        "a host with only a stale rtk must resolve to None so the auto-download arm runs"
    );
}

/// A `--version` probe that fails to run (`None`) counts as a miss, never a
/// panic, and does not resolve a candidate.
#[tokio::test]
async fn rtk_candidate_whose_version_probe_fails_is_a_miss() {
    let root = rtk_scratch("probe-fails");
    let _candidate = fake_rtk(&root.join("exe"));
    let probe = fixed_probe(None);
    let probe: &RtkVersionProbe = &probe;

    let found = resolve_rtk_candidate("rtk", Some(&root.join("exe")), &[], probe).await;
    assert!(
        found.is_none(),
        "a failed --version probe must be a miss, not a hit"
    );
}

/// A non-executable `rtk` file is NOT a candidate (defect 2 regression pin):
/// previously `exists() && is_file()` accepted a file with no execute bit and
/// the bash call then died at exec.
#[tokio::test]
async fn rtk_non_executable_file_is_not_accepted_as_a_candidate() {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let root = rtk_scratch("noexec");
        let path = root.join("rtk");
        std::fs::write(&path, b"#!/bin/sh\nexit 0\n").expect("write");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).expect("chmod");

        // The probe WOULD report the pinned version; only the execute-bit check
        // can make this a miss, so the assertion cannot pass for the wrong
        // reason.
        let probe = fixed_probe(Some(pinned_rtk_output()));
        let probe: &RtkVersionProbe = &probe;

        let found = resolve_rtk_candidate("rtk", Some(&root), &[], probe).await;
        assert!(
            found.is_none(),
            "a non-executable rtk file must not be accepted even when its --version would match"
        );
    }
}

/// The rtk walk probes exe_dir/rtk, then exe_dir/bin/rtk, then each PATH entry,
/// in order — the order the shared iterator pins.
#[tokio::test]
async fn rtk_walk_probes_exe_then_bin_then_path_in_order() {
    let root = rtk_scratch("order");
    let exe_dir = root.join("exe");
    let bin_dir = exe_dir.join("bin");
    let path_dir = root.join("path");
    // All three slots hold an executable file, so every slot is probed.
    let _beside = fake_rtk(&exe_dir);
    let _in_bin = fake_rtk(&bin_dir);
    let _on_path = fake_rtk(&path_dir);

    let seen: std::sync::Arc<std::sync::Mutex<Vec<PathBuf>>> =
        std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let seen_in = seen.clone();
    let probe = move |path: PathBuf| -> BoxFuture<'static, Option<String>> {
        let seen = seen_in.clone();
        Box::pin(async move {
            seen.lock().expect("mutex").push(path);
            // Report the wrong version everywhere so the walk visits every
            // slot and we can read the order off the recorded probes.
            Some("rtk 0.0.0\n".to_string())
        })
    };
    let probe: &RtkVersionProbe = &probe;

    let found = resolve_rtk_candidate(
        "rtk",
        Some(&exe_dir),
        std::slice::from_ref(&path_dir),
        probe,
    )
    .await;
    assert!(found.is_none(), "no candidate matches, so nothing resolves");
    let order = seen.lock().expect("mutex").clone();
    assert_eq!(
        order,
        vec![
            exe_dir.join("rtk"),
            bin_dir.join("rtk"),
            path_dir.join("rtk"),
        ],
        "the walk must probe exe_dir/rtk, exe_dir/bin/rtk, then PATH dirs, in order"
    );
}
