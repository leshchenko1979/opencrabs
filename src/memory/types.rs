//! Shared types and collection names for the memory index.

/// A single search result from the memory index.
#[derive(Debug, Clone)]
pub struct MemoryResult {
    pub path: String,
    pub snippet: String,
    pub rank: f64,
    /// Source corpus (COLLECTION_*), shown as a `[tag]` when scope=all merges
    /// corpora (#89). Empty when the source collection is unknown (the
    /// collection-wide `search()` used by a2a debate context).
    pub corpus: &'static str,
}

/// Collection name for daily compaction logs.
pub(crate) const COLLECTION_MEMORY: &str = "memory";
/// Collection name for workspace brain files (SOUL.md, MEMORY.md, etc.).
pub(crate) const COLLECTION_BRAIN: &str = "brain";
/// Collection name for user-configured external paths (#1051). Keyed by
/// absolute canonical path — unlike brain/memory, which key by basename.
pub(crate) const COLLECTION_EXTERNAL: &str = "external";

/// Is this path a backup copy that the index must never read?
///
/// Backup siblings are byte-for-byte copies of a live file: the skill tree
/// carries `oc-ship.2026-11-28T093740.bak` beside `oc-ship`, and a `.bak` of a
/// script keeps the original's `#!/usr/bin/env bash` on line 1. Shebang
/// sniffing (#1094) would happily index those, minting a second copy of every
/// symbol in the file they back up — all attributed to a path that is not
/// source. So the predicate is checked before any grammar decision, and the
/// external walk skips these entries outright: never parsed, never indexed.
///
/// Matches the `.bak` suffix only. A timestamped `.bak` (`x.2026-11-28T09.bak`)
/// still ends in `.bak`, so one suffix test covers both spellings.
pub(crate) fn is_backup_file(path: &str) -> bool {
    path.rsplit(['/', '\\'])
        .next()
        .is_some_and(|name| name.len() > 4 && name.ends_with(".bak"))
}
