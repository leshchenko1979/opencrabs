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
pub(crate) fn shebang_is_shell(source: &str) -> bool {
    let first = source.lines().next().unwrap_or("");
    // `contains("/sh")` covers `#!/bin/sh`; the trailing ` sh` arm covers the
    // equally common `#!/usr/bin/env sh`, which no `/`-prefixed test can see.
    first.starts_with("#!")
        && (first.contains("bash") || first.contains("/sh") || first.trim_end().ends_with(" sh"))
}

/// How much of a file the shebang peek reads. A shebang is one short line; 256
/// bytes covers every real one with room to spare, and the cap is what keeps a
/// multi-gigabyte extensionless binary from being read to look for a line that
/// is not there.
pub(crate) const SHEBANG_PEEK_BYTES: u64 = 256;

/// Does the file at `path` start with a `bash`/`sh` shebang?
///
/// Reads at most [`SHEBANG_PEEK_BYTES`] and applies [`shebang_is_shell`] to the
/// head, so this is the same rule the graph selector applies to a body — never
/// a second opinion about what a shell script is.
pub(crate) fn file_has_shell_shebang(path: &std::path::Path) -> bool {
    use std::io::Read;
    let Ok(file) = std::fs::File::open(path) else {
        return false;
    };
    let mut head = Vec::new();
    if file
        .take(SHEBANG_PEEK_BYTES)
        .read_to_end(&mut head)
        .is_err()
    {
        return false;
    }
    // Lossy on purpose: a first line that is not UTF-8 cannot carry a valid
    // shebang, and the replacement characters make `shebang_is_shell` refuse it.
    shebang_is_shell(&String::from_utf8_lossy(&head))
}

/// Is this a shell script that carries no suffix at all?
///
/// The one file class no glob can name (#1144): `**/*.sh` misses
/// `tools/state/oc-ledger` entirely, and the only pattern that reaches it,
/// `**/*`, also reaches every binary, lock file and build artefact beside it.
/// So the external walk admits this class by asking the SAME question the
/// graph's selector asks of a body — a `bash`/`sh` shebang on the first line —
/// and asks it with a bounded peek.
///
/// Ungated on purpose. The walk runs whether or not `code-graph` is compiled
/// in, and a config whose meaning changed with a build feature would be a trap;
/// a build without the graph simply indexes these files as text.
pub(crate) fn is_extensionless_shell_script(path: &std::path::Path) -> bool {
    path.extension().is_none() && file_has_shell_shebang(path)
}
