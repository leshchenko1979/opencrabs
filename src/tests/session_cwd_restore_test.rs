//! Restoring a session's persisted working directory (`/cd` in a channel).
//!
//! #1223: `restorable_cwd` no longer answers `Option<PathBuf>`. "Nothing to
//! restore" and "the path is gone" used to be the same value, and the caller
//! answered both by seeding from the process global — which is how a Telegram
//! topic came to resolve every relative path against `/root` while the DB
//! claimed its project directory. The stale case now names a base (the nearest
//! living ancestor) or says plainly that it has none.

use std::path::PathBuf;

use crate::brain::agent::service::session_cwd::{RestoredCwd, restorable_cwd};

#[test]
fn unset_or_blank_persisted_value_restores_nothing() {
    assert_eq!(
        restorable_cwd(None),
        RestoredCwd::Unusable { requested: None }
    );
    assert_eq!(
        restorable_cwd(Some("")),
        RestoredCwd::Unusable { requested: None }
    );
    assert_eq!(
        restorable_cwd(Some("   ")),
        RestoredCwd::Unusable { requested: None },
        "whitespace is blank, not a directory named '   '"
    );
}

#[test]
fn existing_directory_is_restored_verbatim() {
    let dir = std::env::temp_dir();
    let restored = restorable_cwd(Some(dir.to_string_lossy().as_ref()));
    assert_eq!(
        restored,
        RestoredCwd::Exact(dir.clone()),
        "an existing directory is restored as written, not canonicalized"
    );
    assert_eq!(restored.base(), Some(dir.as_path()));
    assert_eq!(
        restored.requested(),
        None,
        "an exact restore is not a degradation"
    );
    assert_eq!(restored.degradation_note(), None);
}

#[test]
fn collapsed_home_path_is_expanded() {
    let home = dirs::home_dir().expect("home dir");
    let restored = restorable_cwd(Some("~"));
    assert_eq!(
        restored,
        RestoredCwd::Exact(home),
        "the tilde must be expanded, not passed through as a literal directory name"
    );
}

/// The core of #1223: a vanished project directory must not silently become
/// the process global, and must not silently become nothing either. It becomes
/// the nearest directory that still exists, and it says so.
#[test]
fn stale_path_degrades_to_its_nearest_living_ancestor_and_says_so() {
    let requested = PathBuf::from("/tmp/oc1223-stale-session/projects/gone");
    let restored = restorable_cwd(Some(requested.to_string_lossy().as_ref()));

    assert_eq!(
        restored.base(),
        Some(std::path::Path::new("/tmp")),
        "the nearest existing ancestor is a far better base than the launch directory"
    );
    assert_eq!(
        restored.requested(),
        Some(requested.as_path()),
        "the caller must be able to name what was lost, not only what replaced it"
    );
    let note = restored
        .degradation_note()
        .expect("a degradation must be reportable");
    assert!(
        note.contains("/tmp/oc1223-stale-session/projects/gone") && note.contains("/tmp"),
        "the note must name both the lost path and the substitute: {note}"
    );
}

/// A filesystem root is never offered as an ancestor: it resolves *something*
/// for every relative path, which makes a wrong base look like a working one.
#[test]
fn a_path_with_no_usable_ancestor_is_reported_unusable() {
    let restored = restorable_cwd(Some("/nonexistent-repo/moved/away"));
    assert_eq!(restored.base(), None, "`/` must not be offered as a base");
    assert_eq!(
        restored.requested(),
        Some(std::path::Path::new("/nonexistent-repo/moved/away")),
        "the lost path is still named in the report"
    );
    assert!(
        restored
            .degradation_note()
            .is_some_and(|n| n.contains("/nonexistent-repo/moved/away")),
        "an unusable cwd must be reported, not swallowed"
    );
}
