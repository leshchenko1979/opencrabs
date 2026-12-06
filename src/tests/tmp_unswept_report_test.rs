//! The unswept-`tmp/` report (#1194).
//!
//! `cleanup_old_temp_files` skips directories rather than recursing — right for
//! `tmp/runs` and `tmp/detached`, which need liveness-aware legs — but that made
//! the set of `tmp/` subdirectories open-ended: anything outside `files`, `runs`
//! and `detached` was swept by nobody and reported by nobody. Measured on ops at
//! `3a4b4999`: `tmp/mmap-probe` (1.5 GB) survived ~12 sweeps over three days and
//! `tmp/probe858` survived 18 days, with nothing in the log to say so.
//!
//! The fix is observability only. These tests pin the properties that make it
//! safe and useful: a known-name directory is silent, an unknown one produces
//! exactly ONE warning naming it, a plain file at the top of `tmp/` is not
//! mistaken for a directory, the age quoted is the newest activity inside it
//! rather than the directory's own (create-only) mtime, and the report still
//! runs when the purge window is `0`. Nothing is ever deleted, so nothing here
//! asserts a removal — the age assertions are about what the warning SAYS, not
//! about what the sweep does.
//!
//! Output is captured by installing a `tracing` subscriber for the duration of
//! the call (`tracing::subscriber::with_default`, thread-scoped, so no other
//! test and no global default is disturbed) and reading what it wrote.

use crate::logging::logger::{is_unswept_tmp_subdir, newest_activity, warn_unswept_tmp_subdirs};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

/// A writer that appends everything `tracing` formats into one shared buffer.
///
/// `fmt` rather than a custom `Layer` because the assertion is about the RENDERED
/// line an operator would read in the log — the message text and the directory
/// name in it — not about field values.
#[derive(Clone, Default)]
struct Captured(Arc<Mutex<Vec<u8>>>);

impl Captured {
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.0.lock().expect("capture buffer")).to_string()
    }
}

impl std::io::Write for Captured {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0
            .lock()
            .expect("capture buffer")
            .extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Captured {
    type Writer = Captured;

    fn make_writer(&'a self) -> Self::Writer {
        self.clone()
    }
}

/// Run `f` with every WARN-and-above event captured, and return what was logged.
///
/// The subscriber is thread-scoped and installed for the call only, so this
/// neither needs nor disturbs the process-global default the binary installs at
/// boot. The target filter is left wide open on purpose: the assertion is about
/// THIS module's message, and a narrower filter would let a differently-tagged
/// event slip through the count.
fn capture_warnings(f: impl FnOnce()) -> String {
    let buffer = Captured::default();
    let subscriber = tracing_subscriber::fmt()
        .with_writer(buffer.clone())
        .with_max_level(tracing::Level::WARN)
        .with_ansi(false)
        .finish();
    tracing::subscriber::with_default(subscriber, f);
    buffer.text()
}

/// Lines that are the unswept-directory report, and nothing else.
fn unswept_lines(log: &str) -> Vec<&str> {
    log.lines()
        .filter(|line| line.contains("Unswept temp directory"))
        .collect()
}

/// Create `dir` holding one file and backdate BOTH to `age` ago, then return the
/// directory. Both, because the report's age is the newest activity it can see —
/// the directory's own mtime or any direct child's — and creating the child just
/// moved the directory's mtime to now, which would mask the age under test.
fn aged_dir(dir: &Path, age: Duration) -> std::path::PathBuf {
    std::fs::create_dir_all(dir).expect("create dir");
    let file = std::fs::File::create(dir.join("marker.bin")).expect("create marker");
    let modified = SystemTime::now().checked_sub(age).expect("clock is sane");
    file.set_modified(modified).expect("backdate child mtime");
    std::fs::File::open(dir)
        .expect("open dir")
        .set_modified(modified)
        .expect("backdate dir mtime");
    dir.to_path_buf()
}

#[test]
fn known_names_are_silent() {
    let home = tempfile::tempdir().expect("tempdir");
    let tmp = home.path().join("tmp");
    // The three names that DO have a leg. A warning for any of them would be a
    // false positive on a healthy profile — the noisiest possible failure, since
    // every profile has all three.
    for known in ["files", "runs", "detached"] {
        aged_dir(&tmp.join(known), Duration::from_secs(60 * 60));
    }

    let log = capture_warnings(|| warn_unswept_tmp_subdirs(&tmp));

    assert_eq!(
        unswept_lines(&log),
        Vec::<&str>::new(),
        "a swept subdirectory must produce no report, got:\n{log}"
    );
}

#[test]
fn an_unknown_directory_produces_exactly_one_warning_naming_it() {
    let home = tempfile::tempdir().expect("tempdir");
    let tmp = home.path().join("tmp");
    // The measured shape of the leak: a probe directory three days old beside
    // the three known ones.
    aged_dir(&tmp.join("mmap-probe"), Duration::from_secs(3 * 86_400));
    for known in ["files", "runs", "detached"] {
        aged_dir(&tmp.join(known), Duration::from_secs(60));
    }

    let log = capture_warnings(|| warn_unswept_tmp_subdirs(&tmp));

    let lines = unswept_lines(&log);
    assert_eq!(
        lines.len(),
        1,
        "exactly one report per unswept directory, got {lines:#?} in:\n{log}"
    );
    assert!(
        lines[0].contains("mmap-probe"),
        "the report must name the directory: {}",
        lines[0]
    );
    // The age is the newest activity inside it (the marker written 3 days ago),
    // not "unknown": a report an operator cannot act on is barely a report.
    assert!(
        lines[0].contains("3.0 days"),
        "the report must state the directory's age: {}",
        lines[0]
    );
}

#[test]
fn a_plain_file_at_the_top_of_tmp_is_not_a_directory() {
    let home = tempfile::tempdir().expect("tempdir");
    let tmp = home.path().join("tmp");
    std::fs::create_dir_all(&tmp).expect("create tmp");
    // Loose scratch files live here by design (`sweep_aged_files` ages them out
    // on the generic window), so reporting one as an unswept directory would be
    // a permanent false positive on every profile.
    std::fs::write(tmp.join("loose-scratch.bin"), b"x").expect("write loose file");

    let log = capture_warnings(|| warn_unswept_tmp_subdirs(&tmp));

    assert_eq!(
        unswept_lines(&log),
        Vec::<&str>::new(),
        "a regular file is not an unswept directory, got:\n{log}"
    );
}

#[test]
fn a_missing_tmp_is_not_a_leak() {
    let home = tempfile::tempdir().expect("tempdir");
    // A profile that has written no temp file yet has no `tmp/` at all. That is
    // normal, and must not be reported as a scan failure either.
    let log = capture_warnings(|| warn_unswept_tmp_subdirs(&home.path().join("tmp")));

    assert!(
        unswept_lines(&log).is_empty(),
        "no tmp/ means nothing to report, got:\n{log}"
    );
    assert!(
        !log.contains("Failed to scan"),
        "a missing tmp/ is normal, not a failure:\n{log}"
    );
}

#[test]
fn the_decision_is_a_pure_name_test() {
    // The loop is trivial; the decision is the part worth pinning, and it must
    // not depend on a filesystem, a subscriber or a clock.
    for known in ["files", "runs", "detached"] {
        assert!(
            !is_unswept_tmp_subdir(std::ffi::OsStr::new(known)),
            "{known} has a leg and must be exempt"
        );
    }
    for unknown in ["mmap-probe", "probe858", "files2", "Files", "runs-old", ""] {
        assert!(
            is_unswept_tmp_subdir(std::ffi::OsStr::new(unknown)),
            "{unknown:?} has no leg and must be reported"
        );
    }
}

#[test]
fn age_comes_from_the_newest_entry_not_the_directory_mtime() {
    let home = tempfile::tempdir().expect("tempdir");
    let dir = home.path().join("appended-to");
    // A directory whose own mtime is a day old but which has a file written a
    // minute ago: something is still writing there, and the report must say so.
    // The directory's own mtime only moves on create/remove/rename, so relying
    // on it would call a live writer dead.
    std::fs::create_dir_all(&dir).expect("create dir");
    let fresh = std::fs::File::create(dir.join("still-writing.log")).expect("create child");
    fresh
        .set_modified(SystemTime::now() - Duration::from_secs(60))
        .expect("backdate child");
    // The directory is backdated LAST, after the child was created: creating it
    // moved the directory's own mtime to now, and the state under test is the
    // one a live appender leaves behind — a day-old directory mtime over a
    // file written a minute ago.
    std::fs::File::open(&dir)
        .expect("open dir")
        .set_modified(SystemTime::now() - Duration::from_secs(86_400))
        .expect("backdate dir mtime");

    let newest = newest_activity(&dir).expect("some activity is readable");
    let age = SystemTime::now()
        .duration_since(newest)
        .expect("newest activity is in the past");
    assert!(
        age < Duration::from_secs(600),
        "the newest CHILD must win over the directory's own mtime, got age {age:?}"
    );
}

#[test]
fn the_sweep_entry_point_emits_the_report() {
    // The wiring test: `cleanup_old_temp_files` is what `main.rs` calls on every
    // boot, so the report is only real if it comes out of THAT function.
    //
    // The window is deliberately huge (100_000 days): the purge stays ENABLED,
    // so the real code path runs and emits, while `age > max_age` is false for
    // every file in existence. Under this override the spill leg resolves to
    // this tempdir's own spill dir (#930), which does not exist and so
    // contributes nothing either way; a realistic window here would still buy
    // no extra coverage, because this test is about the REPORT, not the sweep.
    let home = tempfile::tempdir().expect("tempdir");
    let tmp = home.path().join("tmp");
    aged_dir(&tmp.join("probe858"), Duration::from_secs(18 * 86_400));
    aged_dir(&tmp.join("files"), Duration::from_secs(60));

    let log = capture_warnings(|| {
        crate::config::profile::with_home_override(home.path().to_path_buf(), || {
            crate::logging::cleanup_old_temp_files(100_000, 100_000);
        })
    });

    let lines = unswept_lines(&log);
    assert_eq!(
        lines.len(),
        1,
        "the boot purge must emit exactly one report, got {lines:#?} in:\n{log}"
    );
    assert!(
        lines[0].contains("probe858"),
        "the report must name the leaked directory: {}",
        lines[0]
    );
    assert!(
        tmp.join("probe858").join("marker.bin").exists(),
        "the report is warn-only: nothing under an unswept directory may be deleted"
    );
}

#[test]
fn a_zero_window_still_reports() {
    // `0` means "delete nothing", not "say nothing": an operator who disabled
    // the purge is the one most likely to have a directory growing, so the
    // report must survive the guard. This is the one behaviour that is not a
    // plain consequence of "warn about unknown dirs", and it is why the report
    // sits OUTSIDE the `max_age_days == 0` branch rather than inside the legs.
    let home = tempfile::tempdir().expect("tempdir");
    let tmp = home.path().join("tmp");
    aged_dir(&tmp.join("mmap-probe"), Duration::from_secs(3 * 86_400));

    let log = capture_warnings(|| {
        crate::config::profile::with_home_override(home.path().to_path_buf(), || {
            let removed = crate::logging::cleanup_old_temp_files(0, 0);
            assert_eq!(removed, 0, "a zero window deletes nothing");
        })
    });

    let lines = unswept_lines(&log);
    assert_eq!(
        lines.len(),
        1,
        "a disabled purge must still report a leak, got {lines:#?} in:\n{log}"
    );
    assert!(
        lines[0].contains("mmap-probe"),
        "the report must name the leaked directory: {}",
        lines[0]
    );
}
