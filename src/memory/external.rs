//! External index paths (#1051) — user-configured directories outside
//! `~/.opencrabs`, indexed into the `external` collection.
//!
//! Design decisions are grilled in issue #1051 and its ADRs; the ones that
//! shape this file:
//!
//! - Documents are keyed by ABSOLUTE CANONICAL PATH. Brain/memory key by
//!   basename because their corpora are single flat dirs; external trees are
//!   not, and two `CLAUDE.md` files must not collide.
//! - The configured root is canonicalized (symlink resolved); symlinks
//!   INSIDE the tree are skipped entirely — no cycles, no escapes, no
//!   duplicate documents via aliased paths (Q8).
//! - No filesystem watcher. Discovery of added/removed files rides the
//!   periodic freshness sweep; this module just walks and reconciles (ADR-002).
//! - Nothing here is silent: missing roots, unreadable roots and skipped
//!   nested paths all surface in the returned report so callers can warn
//!   (OpenClaw lesson #1 via #1051).

use super::db::Store;
use super::{COLLECTION_EXTERNAL, external_excludes, extra_paths_config};
use crate::config::ExtraPath;
use std::path::{Path, PathBuf};

/// One configured extra path after resolution.
#[derive(Debug)]
pub(crate) struct ResolvedRoot {
    /// Canonical absolute path of the root (its own symlink resolved).
    pub root: PathBuf,
    /// Include glob, matched against root-relative paths.
    pub pattern: glob::Pattern,
    /// Admit the files the indexer can parse, on top of `pattern` matches
    /// (#1144). Set for a BARE config entry; `false` for an entry that carries
    /// an explicit pattern, where the glob is the whole contract.
    ///
    /// This is a flag rather than a wider `pattern` because the two facts do
    /// not fit in one glob: `glob` has no alternation, so "markdown OR the
    /// parseable set" cannot be written as a single pattern, and `**/*` would
    /// admit every binary and lock file in the tree — a worse defect than the
    /// one this fixes. See `ExtraPath::admits_source`.
    pub admits_source: bool,
}

/// Does `root` admit the file at `path`, whose root-relative form is `rel`?
///
/// The ONE admission predicate, called by both walkers — the cold walk in this
/// module and the incremental sweep — so the two cannot drift on which files a
/// root covers. That drift is exactly what #1144 was: both walkers agreed with
/// each other and disagreed with the extractor, so the bash graph covered an
/// empty set.
///
/// Two legs, and the second exists only for a bare entry:
///
/// 1. the configured glob (a bare entry's `**/*.md`);
/// 2. the files the code graph can parse (see `admits_parseable_source`).
///
/// Leg 2 is why a bare `skills` root now reaches `tools/state/oc-ledger`: the
/// file has no suffix, so no glob names it, and the extractor recognises it by
/// its shebang. Leg 2 is deliberately NOT a widening to `**/*`: it is decided
/// by metadata (suffix) and, for the suffixless case only, one bounded peek at
/// the first line, so lock files, JSON, images and binaries are never admitted
/// — they would otherwise flood the text index, which is a worse defect than
/// the one this fixes.
///
/// A file admitted here still only becomes SYMBOLS if `is_parseable_source`
/// accepts its body at the indexing chokepoint, so the two predicates stay in
/// the order they were designed for: reachability, then parseability.
///
pub(crate) fn root_admits(root: &ResolvedRoot, path: &Path, rel: &str) -> bool {
    if root.pattern.matches(rel) {
        return true;
    }
    if !root.admits_source {
        return false;
    }
    // A hidden name is configuration, not source: `.gitignore` and friends
    // carry no suffix either, and a bare entry must not drag them in.
    if path
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.starts_with('.'))
    {
        return false;
    }
    admits_parseable_source(path)
}

/// The graph's own answer to "can this file be parsed?", or `false` when the
/// graph is not compiled in.
///
/// Without `code-graph` there is no extractor to reach, so a bare entry keeps
/// its pre-#1144 meaning exactly: the `**/*.md` glob and nothing else. That
/// keeps the feature honest rather than admitting files nothing will read.
#[cfg(feature = "code-graph")]
fn admits_parseable_source(path: &Path) -> bool {
    super::symbol_extractor::file_is_graph_source(path)
}

#[cfg(not(feature = "code-graph"))]
fn admits_parseable_source(_path: &Path) -> bool {
    false
}

/// What happened during resolve + walk + prune. Callers turn this into
/// warnings/status — never into silence (Q6).
#[derive(Debug, Default)]
pub(crate) struct ExternalReport {
    /// Documents newly indexed or re-indexed this pass.
    pub indexed: usize,
    /// Configured paths that do not exist.
    pub missing_roots: Vec<String>,
    /// Configured paths that exist but could not be canonicalized/read.
    pub unreadable_roots: Vec<String>,
    /// Configured paths nested inside another configured path (skipped).
    pub skipped_nested: Vec<String>,
    /// Invalid glob patterns (skipped with the default instead).
    pub bad_patterns: Vec<String>,
    /// Documents pruned because they fell out of the configured roots.
    pub pruned: usize,
    /// Total matching files on disk across all roots.
    pub on_disk: usize,
}

impl ExternalReport {
    /// Log every problem in the report. Warn for problems, info for counts.
    pub fn log(&self) {
        for p in &self.missing_roots {
            tracing::warn!("memory: extra path does not exist, not indexed: {p}");
        }
        for p in &self.unreadable_roots {
            tracing::warn!("memory: extra path unreadable, not indexed: {p}");
        }
        for p in &self.skipped_nested {
            tracing::warn!("memory: extra path nested inside another extra path, skipped: {p}");
        }
        for p in &self.bad_patterns {
            tracing::warn!("memory: invalid glob pattern in extra path, using **/*.md: {p}");
        }
        if self.indexed > 0 || self.pruned > 0 || self.on_disk > 0 {
            tracing::info!(
                "memory: external paths — {} on disk, {} indexed, {} pruned",
                self.on_disk,
                self.indexed,
                self.pruned
            );
        }
    }
}

/// Expand `~/` against the OpenCrabs home and resolve relative paths against
/// it too (NOT the session cwd — that moves with `/cd` and profiles; the
/// index must stay stable).
pub(crate) fn expand_path(raw: &str) -> PathBuf {
    let home = crate::config::opencrabs_home();
    if let Some(rest) = raw.strip_prefix("~/") {
        return home.join(rest);
    }
    let p = PathBuf::from(raw);
    if p.is_absolute() { p } else { home.join(p) }
}

/// Resolve all configured extra paths into canonical roots.
///
/// Nested roots are detected AFTER canonicalization and the nested one is
/// skipped with a warning — indexing `/a` and `/a/b` would double-index
/// everything under `/a/b`.
pub(crate) fn resolve_roots() -> (Vec<ResolvedRoot>, ExternalReport) {
    resolve_roots_from(&extra_paths_config())
}

/// Resolve an EXPLICIT entry list. [`resolve_roots`] is this over the live
/// config; the split exists so a test can configure a bare root without
/// writing the process's `config.toml` (#1144) — the alternative was a test
/// that depends on the machine it runs on.
pub(crate) fn resolve_roots_from(entries: &[ExtraPath]) -> (Vec<ResolvedRoot>, ExternalReport) {
    let mut report = ExternalReport::default();
    let mut resolved: Vec<(String, ResolvedRoot)> = Vec::new();

    for entry in entries {
        let raw = entry.path().to_string();
        let expanded = expand_path(&raw);
        let root = match std::fs::canonicalize(&expanded) {
            Ok(r) if r.is_dir() => r,
            Ok(_) => {
                // Exists but is a file, not a directory.
                report.missing_roots.push(raw);
                continue;
            }
            Err(_) => {
                if expanded.exists() {
                    report.unreadable_roots.push(raw);
                } else {
                    report.missing_roots.push(raw);
                }
                continue;
            }
        };

        let pattern = match glob::Pattern::new(entry.pattern()) {
            Ok(p) => p,
            Err(_) => {
                report.bad_patterns.push(raw.clone());
                glob::Pattern::new("**/*.md").expect("static pattern is valid")
            }
        };

        resolved.push((
            raw,
            ResolvedRoot {
                root,
                pattern,
                admits_source: entry.admits_source(),
            },
        ));
    }

    // Nested-path detection: skip any root whose canonical path is inside an
    // earlier root. Order of appearance wins, matching config order.
    let mut kept: Vec<ResolvedRoot> = Vec::new();
    for (raw, cand) in resolved {
        let nested = kept
            .iter()
            .any(|k| cand.root.starts_with(&k.root) && cand.root != k.root);
        if nested {
            report.skipped_nested.push(raw);
        } else {
            kept.push(cand);
        }
    }

    (kept, report)
}

/// Does an exclude pattern cover this entry? For directories we also test a
/// synthetic child so subtree patterns like `.ssh/**` exclude the dir itself.
pub(crate) fn excluded(rel: &str, name: &str, is_dir: bool, excludes: &[glob::Pattern]) -> bool {
    excludes.iter().any(|p| {
        if p.matches(name) || p.matches(rel) {
            return true;
        }
        is_dir && p.matches(&format!("{rel}/x"))
    })
}

/// Recursive walk of one root. Returns absolute paths of matching files.
///
/// Symlinks inside the tree are skipped (Q8): the root itself was already
/// canonicalized by the caller. Walking is iterative with an explicit stack,
/// no recursion depth limits to worry about.
///
/// `.bak` files are skipped here as well as at the grammar selector (#1094): a
/// backup copy is byte-identical to a live script, so it would index a second
/// copy of every symbol in the file it backs up. Excluding it at the walk means
/// it never reaches `index_file_sync_keyed` at all, so it can never be stored,
/// pruned, or counted as `on_disk`.
pub(crate) fn walk_root(root: &ResolvedRoot, excludes: &[glob::Pattern]) -> Vec<PathBuf> {
    let mut files = Vec::new();
    let mut stack = vec![root.root.clone()];

    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            // Symlinks inside the tree are skipped entirely — cycles, escapes
            // and duplicate-via-alias all die here (Q8).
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
                && !super::types::is_backup_file(&name)
                && !excluded(&rel_str, &name, false, excludes)
                && root_admits(root, &path, &rel_str)
            {
                files.push(path);
            }
        }
    }

    files.sort();
    files
}

/// Walk all resolved roots, index matching files into COLLECTION_EXTERNAL
/// keyed by absolute path, and prune documents that fell out of the current
/// root set (deleted files AND removed config paths in one motion — this is
/// also how extra_paths config changes reconcile, Q15).
///
/// FTS only: embeddings ride the existing backfill, so search works
/// immediately and vectors come online incrementally (Q12).
pub(crate) fn reindex_external(store: &Store) -> ExternalReport {
    let (roots, mut report) = resolve_roots();
    let excludes: Vec<glob::Pattern> = external_excludes()
        .iter()
        .filter_map(|s| glob::Pattern::new(s).ok())
        .collect();

    let mut on_disk: Vec<String> = Vec::new();

    // Symbol extraction happens inside `index_file_sync_keyed` (the single
    // indexing chokepoint), so both this cold walk and the periodic sweep
    // populate the graph from one place.
    //
    // The walk is TWO passes over one file list (#1094). Bash's inter-file
    // callee tier needs the corpus of every file in scope BEFORE the first file
    // is indexed — `tools/ship/oc-ship` calling `oc-ledger` resolves only if
    // `oc-ledger` is already known — and a corpus grown as the walk proceeds
    // would make the edge depend on path order, minting it for some callers and
    // not others. Collecting the paths first costs one extra `read_dir` pass and
    // buys order independence.
    let mut files: Vec<PathBuf> = Vec::new();
    for root in &roots {
        files.extend(walk_root(root, &excludes));
    }

    // The on-disk corpus, built from the walk's own list (not from the already
    // indexed rows, which lag by one pass).
    #[cfg(feature = "code-graph")]
    let corpus = {
        let keys: Vec<String> = files
            .iter()
            .map(|p| p.to_string_lossy().to_string())
            .collect();
        crate::memory::symbol_extractor::BashCorpus::from_paths(keys.iter().map(String::as_str))
    };

    for path in files {
        let key = path.to_string_lossy().to_string();
        on_disk.push(key.clone());
        match std::fs::read_to_string(&path) {
            Ok(body) if !body.trim().is_empty() => {
                #[cfg(feature = "code-graph")]
                let result = super::index::index_file_sync_keyed_with_corpus(
                    store,
                    COLLECTION_EXTERNAL,
                    &key,
                    &body,
                    Some(&corpus),
                );
                #[cfg(not(feature = "code-graph"))]
                let result =
                    super::index::index_file_sync_keyed(store, COLLECTION_EXTERNAL, &key, &body);
                match result {
                    Ok(true) => {
                        report.indexed += 1;
                    }
                    Ok(false) => {}
                    Err(e) => {
                        tracing::warn!("memory: failed to index external file {key}: {e}")
                    }
                }
            }
            Ok(_) => {
                // Empty file: drop it from the on-disk set so a stale
                // index entry gets pruned instead of preserved.
                on_disk.pop();
            }
            Err(e) => {
                tracing::warn!("memory: unreadable external file {key}: {e}");
                on_disk.pop();
            }
        }
    }

    // Prune anything in the external collection that is no longer on disk
    // under a configured root.
    if let Ok(db_paths) = store.get_active_document_paths(COLLECTION_EXTERNAL) {
        for db_path in &db_paths {
            if !on_disk.contains(db_path) {
                let _ = store.deactivate_document(COLLECTION_EXTERNAL, db_path);
                report.pruned += 1;
                tracing::debug!("memory: pruned external document {db_path}");
            }
        }
    }

    report.on_disk = on_disk.len();
    report
}
