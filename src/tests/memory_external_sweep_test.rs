//! External-path freshness sweep (#1051).
//!
//! Moved out of `src/memory/external_sweep.rs`: tests live under
//! `src/tests/`, never inline beside the logic (#1076).

use crate::memory::COLLECTION_EXTERNAL;
use crate::memory::db::Store;
use crate::memory::external::ResolvedRoot;
use crate::memory::external_sweep::*;
use glob::Pattern;
use std::path::Path;

fn md_root(path: &Path) -> ResolvedRoot {
    root_with(path, "**/*.md")
}

/// A root with an explicit pattern — the shape a `{ path, pattern }` config
/// entry resolves to, so the source leg is off (#1144).
fn root_with(path: &Path, pattern: &str) -> ResolvedRoot {
    ResolvedRoot {
        root: path.to_path_buf(),
        pattern: Pattern::new(pattern).unwrap(),
        admits_source: false,
    }
}

/// Active document paths in the external collection, as the sweep left them.
fn indexed_paths(store: &Store) -> Vec<String> {
    let mut paths = store
        .get_active_document_paths(COLLECTION_EXTERNAL)
        .expect("active paths");
    paths.sort();
    paths
}

#[test]
fn cold_sweep_indexes_then_warm_sweep_reads_nothing() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let root = tmp.path().to_path_buf();
    std::fs::write(root.join("a.md"), "# a").unwrap();
    let store = Store::open(&tmp.path().join("mem.db")).expect("store");

    let roots = vec![md_root(&root)];
    let excludes = vec![];

    let (r1, dirs1) = sweep_external_with(&store, &roots, &excludes, None);
    assert_eq!(r1.indexed, 1, "cold pass indexes the one file");
    assert_eq!(r1.on_disk, 1);
    assert_eq!(r1.pruned, 0);
    assert_eq!(r1.rewalked, 0, "a cold pass has no prior state to re-walk");

    let (r2, _dirs2) = sweep_external_with(&store, &roots, &excludes, Some(&dirs1));
    assert_eq!(r2.reads, 0, "quiet tree reads nothing");
    assert_eq!(r2.indexed, 0, "quiet tree indexes nothing");
    assert_eq!(r2.pruned, 0);
    assert_eq!(r2.on_disk, 1);
    assert_eq!(
        r2.rewalked, 0,
        "an unchanged pattern set must not invalidate the skip (#1092 fast path)"
    );
}

#[test]
fn warm_sweep_discovers_additions_and_prunes_deletions() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let root = tmp.path().to_path_buf();
    std::fs::write(root.join("a.md"), "# a").unwrap();
    let store = Store::open(&tmp.path().join("mem.db")).expect("store");

    let roots = vec![md_root(&root)];
    let excludes = vec![];

    let (_r1, dirs1) = sweep_external_with(&store, &roots, &excludes, None);

    // Ensure the next directory mtime is strictly after the cold-pass snapshot (1s FS).
    std::thread::sleep(std::time::Duration::from_secs(1));
    // Add b.md and delete a.md — both bump the root dir's mtime.
    std::fs::write(root.join("b.md"), "# b").unwrap();
    std::fs::remove_file(root.join("a.md")).unwrap();

    let (r2, _dirs2) = sweep_external_with(&store, &roots, &excludes, Some(&dirs1));
    assert_eq!(r2.indexed, 1, "b.md discovered and indexed");
    assert_eq!(r2.pruned, 1, "deleted a.md pruned");
    assert_eq!(r2.on_disk, 1);
}

#[test]
fn removing_a_config_path_prunes_its_documents() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let root_a = tmp.path().join("a");
    let root_b = tmp.path().join("b");
    std::fs::create_dir_all(&root_a).unwrap();
    std::fs::create_dir_all(&root_b).unwrap();
    std::fs::write(root_a.join("x.md"), "# x").unwrap();
    std::fs::write(root_b.join("y.md"), "# y").unwrap();
    let store = Store::open(&tmp.path().join("mem.db")).expect("store");

    let excludes = vec![];
    let both = vec![md_root(&root_a), md_root(&root_b)];

    let (r1, dirs1) = sweep_external_with(&store, &both, &excludes, None);
    assert_eq!(r1.indexed, 2, "both roots indexed cold");

    // Config now only lists root_a: root_b's doc must be pruned.
    let only_a = vec![md_root(&root_a)];
    let (r2, _dirs2) = sweep_external_with(&store, &only_a, &excludes, Some(&dirs1));
    assert_eq!(r2.pruned, 1, "root_b doc pruned after config removal");
    assert_eq!(r2.on_disk, 1);
}

#[test]
fn excludes_are_respected_by_the_sweep() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let root = tmp.path().to_path_buf();
    std::fs::create_dir_all(root.join("node_modules")).unwrap();
    std::fs::write(root.join("keep.md"), "# keep").unwrap();
    std::fs::write(root.join("node_modules/skip.md"), "# skip").unwrap();
    let store = Store::open(&tmp.path().join("mem.db")).expect("store");

    let roots = vec![md_root(&root)];
    let excludes = vec![Pattern::new("node_modules").unwrap()];

    let (r1, _dirs) = sweep_external_with(&store, &roots, &excludes, None);
    assert_eq!(r1.indexed, 1, "only keep.md indexed");
    assert_eq!(r1.on_disk, 1);
}

/// #1092 — the regression this fix exists for.
///
/// Adding a SECOND pattern to an already-configured root must re-read the
/// directories the first pass skipped. Before the fix the new matches were
/// counted in `on_disk` and never read, so they were absent from the index
/// AND protected from pruning: the permanent-limbo trap the issue describes.
/// No file is added and no mtime is touched between the two passes.
#[test]
fn adding_a_pattern_reads_previously_skipped_files_in_an_unchanged_directory() {
    let tmp = tempfile::tempdir().expect("tempdir");
    // The store lives OUTSIDE the swept root: SQLite's own file churn must not
    // be able to bump the root dir's mtime and mask a missing re-walk.
    let root = tmp.path().join("root");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("a.md"), "# a").unwrap();
    std::fs::write(root.join("b.py"), "print('b')").unwrap();
    let store = Store::open(&tmp.path().join("mem.db")).expect("store");
    let excludes = vec![];

    // Pass 1 — only the markdown pattern is configured. b.py is invisible.
    let md_only = vec![md_root(&root)];
    let (r1, dirs1) = sweep_external_with(&store, &md_only, &excludes, None);
    assert_eq!(r1.indexed, 1, "cold pass indexes a.md only");
    assert_eq!(r1.on_disk, 1, "b.py does not match the md pattern");
    assert_eq!(indexed_paths(&store).len(), 1);

    // Pass 2 — the SAME directory, now with a second root carrying `**/*.py`.
    // Nothing on disk changed: no file added, no mtime touched.
    let both = vec![md_root(&root), root_with(&root, "**/*.py")];
    let (r2, dirs2) = sweep_external_with(&store, &both, &excludes, Some(&dirs1));

    assert_eq!(r2.on_disk, 2, "both files now match");
    assert_eq!(
        r2.indexed, 1,
        "b.py must be READ and indexed, not merely counted in on_disk"
    );
    assert_eq!(
        r2.rewalked, 1,
        "exactly the python root re-walked its one dir"
    );
    assert_eq!(r2.pruned, 0, "the markdown doc is still on disk");
    let indexed = indexed_paths(&store);
    assert_eq!(
        indexed.len(),
        2,
        "both documents are in the index: {indexed:?}"
    );
    assert!(
        indexed.iter().any(|p| p.ends_with("b.py")),
        "b.py is indexed, not just on_disk: {indexed:?}"
    );

    // Pass 3 — pattern set unchanged again: the fast path is restored, so the
    // fix does not degrade every subsequent pass into a full re-read.
    let (r3, _dirs3) = sweep_external_with(&store, &both, &excludes, Some(&dirs2));
    assert_eq!(r3.reads, 0, "settled tree reads nothing");
    assert_eq!(r3.indexed, 0);
    assert_eq!(r3.rewalked, 0, "fingerprint stable across passes");
    assert_eq!(r3.on_disk, 2);
}

/// The exclude set is the other half of the effective pattern set: widening it
/// changes membership exactly as an include pattern does, so it must
/// invalidate the same skip.
#[test]
fn changing_the_exclude_set_re_walks_an_unchanged_directory() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let root = tmp.path().join("root");
    std::fs::create_dir_all(root.join("vendor")).unwrap();
    std::fs::write(root.join("keep.md"), "# keep").unwrap();
    std::fs::write(root.join("vendor/lib.md"), "# lib").unwrap();
    let store = Store::open(&tmp.path().join("mem.db")).expect("store");
    let roots = vec![md_root(&root)];

    let (r1, dirs1) = sweep_external_with(&store, &roots, &[], None);
    assert_eq!(r1.indexed, 2, "both files indexed with no excludes");
    assert_eq!(r1.on_disk, 2);

    // Excluding `vendor` drops lib.md — the prune leg must see it fall out.
    let excludes = vec![Pattern::new("vendor").unwrap()];
    let (r2, _dirs2) = sweep_external_with(&store, &roots, &excludes, Some(&dirs1));
    assert_eq!(r2.on_disk, 1, "lib.md no longer matches");
    assert_eq!(r2.pruned, 1, "lib.md pruned after the exclude set changed");
    assert!(
        r2.rewalked > 0,
        "a changed exclude set invalidates the dir skip"
    );
}
