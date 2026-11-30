//! Tier-2 external sweep (#1051 / ADR-002).
//!
//! A periodic incremental walk over the configured external roots that
//! discovers additions, prunes deletions, and reconciles config changes —
//! without a filesystem watcher. Directory mtimes are the pruning signal:
//! adding or removing an entry bumps the parent directory's mtime, so a
//! subtree whose mtime is unchanged keeps its prior file list without a
//! single file read. Modified-file content that does not change the dir
//! mtime is tier-1's job at search time, not the sweep's.
//!
//! The fast path is keyed on the ROOT's identity — its canonical path PLUS a
//! fingerprint of its effective pattern set — never on mtime alone (#1092). A
//! config edit that adds a pattern changes WHICH files under an untouched
//! directory qualify, so an mtime-only gate counts the new matches in
//! `on_disk`, never reads them and never prunes them: a permanent limbo,
//! known to the sweep, absent from the index, never retried. The fingerprint
//! covers both inputs that decide membership — the root's include pattern and
//! the global exclude set.

use super::db::Store;
use super::external::{ResolvedRoot, excluded, resolve_roots};
use super::{COLLECTION_EXTERNAL, external_excludes};
use std::collections::hash_map::DefaultHasher;
use std::collections::{BTreeSet, HashMap};
use std::hash::{Hash, Hasher};
use std::path::PathBuf;
use std::sync::Mutex as StdMutex;
use std::time::SystemTime;

/// Identity of one configured root across passes: canonical path plus the
/// fingerprint of its effective pattern set. The path ALONE is not an identity
/// — two entries may name the SAME directory with DIFFERENT patterns (that is
/// exactly the #1092 shape: a second pattern added to an already-configured
/// root), and a path-only key would let one entry's stamps stand in for the
/// other's, hiding the very re-walk the fix owes.
pub(crate) type RootKey = (PathBuf, u64);

/// Per-root snapshot: every directory walked under that root, and the mtime it
/// had when the file list was taken.
pub(crate) type DirStamps = HashMap<PathBuf, SystemTime>;

/// Process-local sweep state. `None` = cold: the next sweep treats every
/// directory as changed (a full pass), which is exactly boot behaviour.
struct SweepState {
    roots: HashMap<RootKey, DirStamps>,
}

static SWEEP_STATE: StdMutex<Option<SweepState>> = StdMutex::new(None);

/// Outcome of one sweep pass.
#[derive(Debug, Default)]
pub(crate) struct SweepReport {
    /// Documents newly indexed (content hash changed or new).
    pub indexed: usize,
    /// Documents deactivated (deleted on disk or config path removed).
    pub pruned: usize,
    /// Matching files currently on disk across all roots.
    pub on_disk: usize,
    /// Files actually read this pass (only under changed dirs).
    pub reads: usize,
    /// Directories re-read because the root's pattern set moved while the
    /// directories themselves did not (#1092). Non-zero right after a config
    /// edit means matches the previous pattern set could not see are being
    /// picked up; it is 0 on every settled pass.
    pub rewalked: usize,
}

impl SweepReport {
    pub fn log(&self) {
        tracing::info!(
            "Memory external sweep: indexed={} pruned={} on_disk={} reads={} rewalked={}",
            self.indexed,
            self.pruned,
            self.on_disk,
            self.reads,
            self.rewalked
        );
    }
}

/// Fingerprint of the inputs that decide WHICH files qualify under a root: its
/// include pattern plus the global exclude set. Folded into `RootKey`, so a
/// config change that alters the match set re-reads directories whose mtimes
/// never moved (#1092).
fn pattern_fingerprint(root: &ResolvedRoot, excludes: &[glob::Pattern]) -> u64 {
    let mut h = DefaultHasher::new();
    root.pattern.as_str().hash(&mut h);
    // The admission flag is the OTHER half of what decides membership (#1144):
    // `"skills"` and `{ path = "skills", pattern = "**/*.md" }` share a pattern
    // string but not a file set, and a fingerprint that saw only the string
    // would let one entry's stamps stand in for the other's — the #1092 limbo.
    root.admits_source.hash(&mut h);
    // Length first, so two different exclude lists cannot hash alike by plain
    // concatenation (["ab", "c"] vs ["a", "bc"]).
    excludes.len().hash(&mut h);
    for e in excludes {
        e.as_str().hash(&mut h);
    }
    h.finish()
}

/// True when this root PATH was present in the previous snapshot under a
/// DIFFERENT fingerprint — i.e. a config edit moved its pattern set, as
/// opposed to a root that is simply new (whose directories are read because
/// they are new, not because something was missed).
fn repatterned(prior: Option<&HashMap<RootKey, DirStamps>>, key: &RootKey) -> bool {
    let Some(prior) = prior else {
        return false;
    };
    if prior.contains_key(key) {
        // Exact identity seen before: nothing moved.
        return false;
    }
    // Same path, different fingerprint: the pattern set moved.
    prior.keys().any(|(path, _)| path == &key.0)
}

/// Incremental sweep over one root. Walks every directory (metadata only),
/// reads files ONLY under directories whose mtime moved or whose root pattern
/// set differs from the recorded one, records on-disk keys, and indexes
/// changed files (FTS-only; embeddings ride the backfill).
#[allow(clippy::too_many_arguments)]
fn sweep_root(
    store: &Store,
    root: &ResolvedRoot,
    excludes: &[glob::Pattern],
    prior_dirs: Option<&DirStamps>,
    new_dirs: &mut DirStamps,
    on_disk: &mut BTreeSet<String>,
    report: &mut SweepReport,
    root_repatterned: bool,
) {
    let mut stack = vec![root.root.clone()];

    // Bash's inter-file callee tier needs the corpus of this root's files
    // (#1094). It is built LAZILY — only when a file is actually indexed — so a
    // settled pass that reads nothing pays nothing, and it is built from
    // `walk_root`'s metadata walk rather than from the store, so a callee is
    // known even when its own row has not been written yet.
    //
    // Without this the sweep would index a changed bash file with intra-file
    // resolution only, stamp it at the current `GRAPH_SEMANTICS_VERSION`, and
    // the stamp would then block every later revisit: that file's inter-file
    // edges would be missing for as long as its bytes stayed the same, i.e. the
    // one thing the stamp exists to prevent.
    #[cfg(feature = "code-graph")]
    let mut bash_corpus: Option<crate::memory::symbol_extractor::BashCorpus> = None;

    while let Some(dir) = stack.pop() {
        let mtime = std::fs::metadata(&dir).and_then(|m| m.modified()).ok();
        if let Some(t) = mtime {
            new_dirs.insert(dir.clone(), t);
        }
        // A dir is "changed" when its mtime moved, or when this root carries
        // no stamp for it under the CURRENT pattern set (a new dir, or one
        // last walked under a pattern set that could not see everything it
        // matches now). Otherwise it keeps its prior file list with zero file
        // reads.
        let dir_changed = match (mtime, prior_dirs.and_then(|p| p.get(&dir))) {
            (Some(now), Some(prev)) => now > *prev,
            (Some(_), None) => true,
            (None, _) => false,
        };
        if dir_changed && root_repatterned {
            report.rewalked += 1;
            tracing::debug!(
                "memory sweep: pattern set changed, re-walking {}",
                dir.display()
            );
        }
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_symlink() {
                continue;
            }
            let Ok(rel) = path.strip_prefix(&root.root) else {
                continue;
            };
            let rel_str = rel.to_string_lossy().replace('\\', "/");
            let name = entry.file_name().to_string_lossy().to_string();
            if path.is_dir() {
                if !excluded(&rel_str, &name, true, excludes) {
                    stack.push(path);
                }
            } else if path.is_file()
                && !excluded(&rel_str, &name, false, excludes)
                // #1094: never read a backup copy — same reason as the cold
                // walk in `external.rs`.
                && !super::types::is_backup_file(&rel_str)
                && super::external::root_admits(root, &path, &rel_str)
            {
                let doc_key = path.to_string_lossy().to_string();
                on_disk.insert(doc_key.clone());
                if dir_changed {
                    report.reads += 1;
                    match std::fs::read_to_string(&path) {
                        Ok(body) if !body.trim().is_empty() => {
                            #[cfg(feature = "code-graph")]
                            let result = {
                                let corpus = bash_corpus.get_or_insert_with(|| {
                                    let files = super::external::walk_root(root, excludes);
                                    let keys: Vec<String> = files
                                        .iter()
                                        .map(|p| p.to_string_lossy().to_string())
                                        .collect();
                                    crate::memory::symbol_extractor::BashCorpus::from_paths(
                                        keys.iter().map(String::as_str),
                                    )
                                });
                                super::index::index_file_sync_keyed_with_corpus(
                                    store,
                                    COLLECTION_EXTERNAL,
                                    &doc_key,
                                    &body,
                                    Some(&*corpus),
                                )
                            };
                            #[cfg(not(feature = "code-graph"))]
                            let result = super::index::index_file_sync_keyed(
                                store,
                                COLLECTION_EXTERNAL,
                                &doc_key,
                                &body,
                            );
                            match result {
                                Ok(true) => report.indexed += 1,
                                Ok(false) => {}
                                Err(e) => {
                                    tracing::warn!("memory sweep: index failed {doc_key}: {e}")
                                }
                            }
                        }
                        Ok(_) => {
                            on_disk.remove(&doc_key);
                        }
                        Err(e) => {
                            tracing::warn!("memory sweep: unreadable {doc_key}: {e}");
                            on_disk.remove(&doc_key);
                        }
                    }
                }
            }
        }
    }
}

/// Pure, testable sweep core. Runs over the given roots with an explicit
/// prior snapshot (`None` = cold/full pass) and returns the report plus the
/// fresh snapshot for the next pass. Touches no global state, so tests run
/// concurrently without clobbering each other.
pub(crate) fn sweep_external_with(
    store: &Store,
    roots: &[ResolvedRoot],
    excludes: &[glob::Pattern],
    prior_roots: Option<&HashMap<RootKey, DirStamps>>,
) -> (SweepReport, HashMap<RootKey, DirStamps>) {
    let mut new_roots: HashMap<RootKey, DirStamps> = HashMap::new();
    let mut on_disk = BTreeSet::new();
    let mut report = SweepReport::default();

    for root in roots {
        let key = (root.root.clone(), pattern_fingerprint(root, excludes));
        let root_repatterned = repatterned(prior_roots, &key);
        let prior_dirs = prior_roots.and_then(|p| p.get(&key));
        let mut new_dirs = DirStamps::new();
        sweep_root(
            store,
            root,
            excludes,
            prior_dirs,
            &mut new_dirs,
            &mut on_disk,
            &mut report,
            root_repatterned,
        );
        new_roots.insert(key, new_dirs);
    }

    // Prune anything indexed that is no longer on disk under a configured
    // root: deleted files, removed config paths, repointed root symlinks.
    if let Ok(db_paths) = store.get_active_document_paths(COLLECTION_EXTERNAL) {
        for db_path in &db_paths {
            if !on_disk.contains(db_path) {
                let _ = store.deactivate_document(COLLECTION_EXTERNAL, db_path);
                report.pruned += 1;
                tracing::debug!("memory sweep: pruned external document {db_path}");
            }
        }
    }

    report.on_disk = on_disk.len();
    (report, new_roots)
}

/// Config-driven sweep: resolves roots fresh from `[memory].extra_paths`
/// (live-read, so config changes reconcile within one interval — Q15),
/// manages the process-local snapshot, and returns the report.
pub(crate) fn sweep_external(store: &Store) -> SweepReport {
    let (roots, resolve_report) = resolve_roots();
    resolve_report.log();
    let excludes: Vec<glob::Pattern> = external_excludes()
        .iter()
        .filter_map(|s| glob::Pattern::new(s).ok())
        .collect();

    let prior = SWEEP_STATE.lock().unwrap_or_else(|e| e.into_inner()).take();
    let prior_roots = prior.map(|s| s.roots);

    let (report, new_roots) = sweep_external_with(store, &roots, &excludes, prior_roots.as_ref());

    {
        let mut g = SWEEP_STATE.lock().unwrap_or_else(|e| e.into_inner());
        *g = Some(SweepState { roots: new_roots });
    }

    report
}
