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

/// Does `source` start with a shebang naming a bash/POSIX shell?
///
/// Reads the FIRST LINE only — one bounded line, never the whole file — and
/// matches the same predicate the corpus count in #1094 was measured with
/// (`^#!.*(bash|/sh)`): `#!/usr/bin/env bash`, `#!/bin/bash`, `#!/bin/sh`,
/// `#!/usr/bin/env -S bash -e` all qualify; `#!/usr/bin/env python3` and
/// `#!/bin/zsh` do not.
///
/// It lives here, ungated, rather than beside [`Language::for_source`] where it
/// was written, because TWO layers now ask the question and only one of them is
/// feature-gated (#1144): the graph selector decides whether a file becomes
/// SYMBOLS, and the external walk decides whether a bare root ADMITS the file
/// at all. Two copies of this predicate would drift, and the drift would be
/// silent — the exact shape of the defect it fixes, where the walk and the
/// extractor disagreed about which files exist.
///
/// [`Language::for_source`]: crate::memory::symbol_extractor::Language::for_source
// Only the graph selector reads this, and that module is feature-gated; without
// `code-graph` the predicate is still compiled (the walk's own copy is gated
// too, so the two can never disagree) but has no caller.
#[cfg_attr(not(feature = "code-graph"), allow(dead_code))]
pub(crate) fn shebang_is_shell(source: &str) -> bool {
    let first = source.lines().next().unwrap_or("");
    // `contains("/sh")` covers `#!/bin/sh`; the trailing ` sh` arm covers the
    // equally common `#!/usr/bin/env sh`, which no `/`-prefixed test can see.
    first.starts_with("#!")
        && (first.contains("bash") || first.contains("/sh") || first.trim_end().ends_with(" sh"))
}
