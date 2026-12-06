//! The retention sweep for OpenCrabs' throwaway files (#345).
//!
//! `logging::cleanup_old_temp_files` is the single startup purge for every
//! directory the product writes temp files into: the profile's `tmp/files`
//! (channel image uploads), the profile's `tmp/` root (loose scratch files left
//! beside those subdirectories), and the tool-output spill dir, where a tool
//! result that exceeds the inline budget is written. Before #345 only the first
//! was swept and the spill dir had no deletion path at all, so it grew without
//! bound — the host's OS sweep does not recurse into it.
//!
//! Every test drives the public entry point rather than a private helper, so
//! what is pinned is the behaviour callers get: the window decides what goes,
//! `0` disables the purge, subdirectories and symlinks are skipped rather than
//! followed, and a target that cannot be scanned warns instead of aborting.
//!
//! ## The spill leg is per-test now, not host-wide (#930)
//!
//! The spill dir used to be a compile-time absolute path
//! (`/tmp/opencrabs/tool_output`) shared by every profile on the host, and this
//! module serialised access to it with a `static` mutex. That lock could not
//! work: a `static` is PER PROCESS, while both runners this repo gates with
//! (`cargo nextest`, `forge test --fast`) run ONE TEST PER PROCESS. Two tests
//! therefore swept the same real directory concurrently, and a sibling's sweep
//! could unlink this test's aged spill file between its `write_aged` and its
//! count assertion — `aged_files_are_reaped_in_every_swept_dir` reading 2 where
//! it wanted 3. The guard's own doc comment named that symptom and prescribed
//! the lock as the remedy, which is what made it a defect rather than a flake:
//! a guard that cannot guard is worse than no guard, because the claim of
//! protection hides the race.
//!
//! `tool_loop::tool_output_dir()` removes the sharing instead of guarding it.
//! Under `cfg(test)` with a home override active it resolves to
//! `<home>/spill/tool_output`, so each test's spill dir is as private as its
//! `tmp/` legs — and the leg is still swept, still counted, and still the thing
//! this module exists to pin. Production is unchanged: it resolves to the fixed
//! `/tmp/opencrabs/tool_output` for every caller, including a cron job or a
//! spawned sub-agent running under a foreign profile's home override.

use crate::config::profile::with_home_override;
use crate::logging::cleanup_old_temp_files;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

/// The spill dir for THIS test, inside the test's own home.
///
/// The module used to treat the spill dir as a compile-time absolute path
/// (`tool_loop::TOOL_OUTPUT_DIR`, `/tmp/opencrabs/tool_output`) shared by every
/// profile and every test on the host, and to serialise access to it with a
/// `static` mutex. A `static` mutex is PER PROCESS: under a process-per-test
/// runner (`cargo nextest`, `forge test --fast`) it serialises nothing, so a
/// sibling test's `cleanup_old_temp_files` could unlink this test's aged spill
/// file between its `write_aged` and its count assertion — the exact
/// `the purge reports every file it removed, got 2` panic (#930).
///
/// `tool_loop::tool_output_dir()` removes the sharing instead of guarding it:
/// under `cfg(test)` with a home override active it resolves to
/// `<home>/spill/tool_output`, so each test's spill dir is as private as its
/// `tmp/` legs, and the leg is still swept and still counted. The lock is gone
/// with the sharing it could not protect; see the module doc.
fn spill_dir(home: &Path) -> PathBuf {
    home.join("spill").join("tool_output")
}

const DAY: u64 = 24 * 60 * 60;

fn days(n: u64) -> Duration {
    Duration::from_secs(n * DAY)
}

/// Write `name` into `dir` (created if needed), backdating its mtime by `age`.
fn write_aged(dir: &Path, name: &str, age: Duration) -> PathBuf {
    std::fs::create_dir_all(dir).expect("create dir");
    let path = dir.join(name);
    let file = std::fs::File::create(&path).expect("create file");
    let modified = SystemTime::now().checked_sub(age).expect("clock is sane");
    file.set_modified(modified).expect("backdate mtime");
    path
}

/// Assert the implementation agrees with [`spill_dir`], and return the path.
///
/// This is the guard that can actually guard. The deleted `SPILL_LOCK` was a
/// comment claiming protection that did not exist, so a silent drift between
/// where this test writes and where the sweep reads would have re-armed the
/// race with nothing noticing. Called INSIDE the home override, it fails loudly
/// instead — the spill leg is host-shared again, and the count assertions below
/// are coin flips again.
fn spill_dir_in_effect(home: &Path) -> PathBuf {
    let expected = spill_dir(home);
    let actual = crate::brain::agent::service::tool_loop::tool_output_dir();
    assert_eq!(
        actual, expected,
        "the test must write where the sweep reads: tool_output_dir() no longer \
         redirects under a home override, so the spill leg is host-shared again (#930)"
    );
    expected
}

#[test]
fn aged_files_are_reaped_in_every_swept_dir() {
    let home = tempfile::tempdir().expect("tempdir");
    let tmp = home.path().join("tmp");

    // The two home legs, written before the sweep as usual.
    let upload = write_aged(&tmp.join("files"), "tg_photo_345.jpg", days(1000));
    let scratch = write_aged(&tmp, "loose-345.bin", days(1000));

    // One aged file in each of the three roots the purge claims to cover, all
    // swept by a single call — the point of the change is that no root is left
    // without an owner.
    //
    // The spill file is written INSIDE the override, because that is what makes
    // the spill dir this test's own (#930): `spill_dir_in_effect` asserts the
    // implementation agrees, so a regression to the host-shared
    // `/tmp/opencrabs/tool_output` fails here with the reason rather than
    // somewhere downstream as a mystery count.
    let (spill, removed) = with_home_override(home.path().to_path_buf(), || {
        let spill = write_aged(
            &spill_dir_in_effect(home.path()),
            "aged-345.log",
            days(1000),
        );
        (spill, cleanup_old_temp_files(900, 900))
    });

    for path in [&spill, &upload, &scratch] {
        assert!(
            !path.exists(),
            "an aged file must be reaped from every swept dir, survived: {}",
            path.display()
        );
    }
    // Exact, and legitimately so: all three roots are inside this test's own
    // tempdir, so no other test can contribute a removal or steal one (#930).
    assert_eq!(
        removed, 3,
        "the purge reports every file it removed, got {removed}"
    );
}

#[test]
fn fresh_files_are_kept() {
    let home = tempfile::tempdir().expect("tempdir");
    let tmp = home.path().join("tmp");

    let upload = write_aged(&tmp.join("files"), "fresh-upload-345.jpg", days(0));
    let scratch = write_aged(&tmp, "fresh-loose-345.bin", days(0));

    let spill = with_home_override(home.path().to_path_buf(), || {
        let spill = write_aged(&spill_dir_in_effect(home.path()), "fresh-345.log", days(0));
        let _ = cleanup_old_temp_files(900, 900);
        spill
    });

    // Still no count assertion: the property under test is which files
    // SURVIVE, not how many went, and pinning a number here would re-couple
    // this test to how many legs the sweep happens to have.
    for path in [&spill, &upload, &scratch] {
        assert!(
            path.exists(),
            "a file written now must never be reaped, gone: {}",
            path.display()
        );
    }
}

#[test]
fn the_shipped_default_window_is_seven_days() {
    // The window is the only load-bearing number in the change: 7 days bounds
    // the spill dir, and it is what an unconfigured install gets. Pin it to the
    // config field so a later default edit cannot drift from this test.
    let window = u64::from(crate::config::AgentConfig::default().tool_output_retention_days());
    assert_eq!(window, 7, "the shipped retention window");

    let home = tempfile::tempdir().expect("tempdir");
    let tmp = home.path().join("tmp");
    let beyond = write_aged(&tmp, "beyond-345.bin", days(window + 1));
    let within = write_aged(&tmp, "within-345.bin", days(window - 1));

    with_home_override(home.path().to_path_buf(), || {
        cleanup_old_temp_files(window, window)
    });

    assert!(!beyond.exists(), "older than the window must go");
    assert!(within.exists(), "younger than the window must stay");
}

#[test]
fn a_zero_window_disables_the_purge() {
    // `age > max_age` is satisfied by every file that was not written this
    // instant, so a zero window would wipe the directories rather than spare
    // them. The guard is what makes `0` mean "off", and it is asserted here
    // because a config value of 0 must never delete a user's files.
    let home = tempfile::tempdir().expect("tempdir");
    let tmp = home.path().join("tmp");
    let upload = write_aged(&tmp.join("files"), "tg_photo_345.jpg", days(1000));
    let scratch = write_aged(&tmp, "loose-345.bin", days(1000));

    let removed = with_home_override(home.path().to_path_buf(), || cleanup_old_temp_files(0, 0));

    assert_eq!(removed, 0, "a disabled purge removes nothing");
    assert!(upload.exists(), "0 must not age out the uploads");
    assert!(scratch.exists(), "0 must not age out the scratch files");
}

#[test]
fn subdirectories_are_skipped_and_do_not_abort_the_sweep() {
    let home = tempfile::tempdir().expect("tempdir");
    let tmp = home.path().join("tmp");

    // An aged file in a subdirectory of each swept home dir, plus aged files
    // directly beside them. A subdirectory has its own owner and its own sweep
    // (`<home>/tmp/detached` is aged out by `work_status::cleanup_stale`), so
    // this purge must not reach inside it — and it must keep going: the
    // removable files are placed on both sides of a skipped entry, so a sweep
    // that stopped at the first non-file would leave the second one behind.
    let nested_upload = write_aged(&tmp.join("files").join("aged-sub"), "old.jpg", days(1000));
    let nested_scratch = write_aged(&tmp.join("some-sub"), "old.bin", days(1000));
    let before = write_aged(&tmp, "before-345.bin", days(1000));
    let after = write_aged(&tmp, "after-345.bin", days(1000));

    with_home_override(home.path().to_path_buf(), || {
        cleanup_old_temp_files(900, 900)
    });

    assert!(
        nested_upload.exists(),
        "a subdirectory's files are not this purge's to remove"
    );
    assert!(
        nested_scratch.exists(),
        "a subdirectory's files are not this purge's to remove"
    );
    assert!(
        tmp.join("files").join("aged-sub").is_dir(),
        "the subdirectory itself survives"
    );
    assert!(
        tmp.join("some-sub").is_dir(),
        "the subdirectory itself survives"
    );
    assert!(
        !before.exists(),
        "an aged file beside a skipped entry is still reaped"
    );
    assert!(!after.exists(), "the sweep continues past a skipped entry");
}

#[test]
fn symlinks_are_skipped_and_never_followed() {
    let home = tempfile::tempdir().expect("tempdir");
    let tmp = home.path().join("tmp");
    std::fs::create_dir_all(&tmp).expect("create tmp");

    // The link lives in a swept dir and points at an aged file OUTSIDE it. If
    // the sweep resolved the link, the target would be removed by a purge that
    // was never asked to look there.
    let target = write_aged(&home.path().join("outside"), "target-345.bin", days(1000));
    let link = tmp.join("link-345.bin");
    std::os::unix::fs::symlink(&target, &link).expect("symlink");

    with_home_override(home.path().to_path_buf(), || {
        cleanup_old_temp_files(900, 900)
    });

    assert!(
        link.symlink_metadata().is_ok(),
        "the link itself is skipped, not removed"
    );
    assert!(
        target.exists(),
        "a symlink must never be followed: its target was deleted"
    );
}

#[test]
fn a_sweep_target_that_cannot_be_scanned_is_not_fatal() {
    // `<home>/tmp` as a regular FILE: the root leg gets NotADirectory and the
    // `files` leg gets NotFound. A startup purge must warn and carry on — it
    // must not fail the boot, and it must not delete what it could not read.
    let home = tempfile::tempdir().expect("tempdir");
    let tmp = home.path().join("tmp");
    std::fs::write(&tmp, "not a directory").expect("write");

    // No count assertion: the property is that the unscannable target is left
    // alone, not how many other legs contributed.
    with_home_override(home.path().to_path_buf(), || {
        cleanup_old_temp_files(900, 900)
    });

    assert_eq!(
        std::fs::read_to_string(&tmp).expect("still readable"),
        "not a directory",
        "a target that could not be scanned must be left alone"
    );
}

#[test]
fn missing_directories_are_not_an_error() {
    // A fresh profile has no `tmp` tree at all. Nothing to sweep is the normal
    // first-boot case, not a failure.
    let home = tempfile::tempdir().expect("tempdir");

    with_home_override(home.path().to_path_buf(), || cleanup_old_temp_files(7, 7));

    assert!(
        !home.path().join("tmp").join("files").exists(),
        "the purge must not create what it sweeps"
    );
    // The spill leg is inside this home now (#930), so "must not create what it
    // sweeps" covers it too — asserted on the PARENT, because a leaf-only check
    // would pass while `spill/` was manufactured beside it.
    assert!(
        !home.path().join("spill").exists(),
        "the spill leg must not create its tree either: {}",
        home.path().join("spill").display()
    );
}

#[test]
fn a_failed_unlink_is_counted_out_but_does_not_abort_the_sweep() {
    // One entry cannot be removed — its parent is read-only — while a control
    // file in the next directory can. The sweep must report only what it
    // actually removed and must still reach the control: one failure may
    // neither inflate the count nor end the pass.
    //
    // Whether a read-only parent actually blocks the unlink depends on the uid
    // the tests run as (root ignores the mode), so the assertions compare the
    // reported count against the files that are genuinely gone rather than
    // assuming a fixed number. That makes the test say the same thing on both.
    use std::os::unix::fs::PermissionsExt;

    let home = tempfile::tempdir().expect("tempdir");
    let tmp = home.path().join("tmp");
    let uploads = tmp.join("files");

    let blocked = write_aged(&uploads, "blocked-345.bin", days(1000));
    let control = write_aged(&tmp, "control-345.bin", days(1000));

    std::fs::set_permissions(&uploads, std::fs::Permissions::from_mode(0o555)).expect("chmod");
    let removed = with_home_override(home.path().to_path_buf(), || {
        cleanup_old_temp_files(900, 900)
    });
    // Restored before asserting: a read-only directory left behind would break
    // the tempdir's own recursive cleanup.
    std::fs::set_permissions(&uploads, std::fs::Permissions::from_mode(0o755)).expect("chmod");

    assert!(
        !control.exists(),
        "a failure in one directory must not abort the sweep of the next"
    );
    let gone = [&blocked, &control]
        .iter()
        .filter(|path| !path.exists())
        .count();
    assert_eq!(removed, gone, "the count reports only what it removed");
}

/// #848: the `tmp/runs` leg has exactly one owner, and this is it.
///
/// `work_status::cleanup_stale` used to sweep captured streams as well, and
/// since both it and this purge run on every boot, every start paid the
/// `tmp/runs` scan twice. The duplicate was removed from `cleanup_stale`; this
/// test pins that the duty did not fall through the gap — an aged capture must
/// still be reaped by the purge that kept the leg.
#[test]
fn the_runs_leg_is_swept_by_its_single_owner() {
    // `work_status::runs_dir()` consults the thread-local test override BEFORE
    // the home, and the test runner reuses threads. A stale override leaked by
    // another test in this binary would point the sweep at an unrelated
    // directory, and this test would then pass or fail on scheduling order.
    crate::brain::agent::service::work_status::test_override::clear();

    let home = tempfile::tempdir().expect("tempdir");
    let runs = home.path().join("tmp").join("runs");
    let capture = write_aged(&runs, "owner-848.out", days(1000));

    let removed = with_home_override(home.path().to_path_buf(), || {
        cleanup_old_temp_files(900, 900)
    });

    assert!(
        !capture.exists(),
        "an aged capture must be swept by the purge that owns the leg: {}",
        capture.display()
    );
    // Exact: the home is this test's own, so the only removable entry in any
    // leg is the capture written above (#930).
    assert_eq!(
        removed, 1,
        "the purge reports the capture it removed, got {removed}"
    );
}
