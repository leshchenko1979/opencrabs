//! Per-session working-directory restore.
//!
//! `sessions.working_directory` persists whatever `/cd` last selected, but the
//! in-memory per-session handle (#703) is seeded lazily from the *global*
//! working directory — the one the process was launched in. Nothing ever read
//! the persisted column back for a channel session, so every Telegram/Discord/
//! Slack chat silently reverted to the launch directory on restart while the
//! DB still claimed the directory the user had picked.
//!
//! This module owns the one decision that restore needs: given the persisted
//! string, which directory should the session's handle be hydrated with, and
//! did that answer come from the persisted path or from a degraded fallback?
//! Keeping it pure means the tilde handling, the ancestor walk and the stale
//! case are testable without a database or a running agent.
//!
//! #1223: `None` used to be the only way to say "nothing to restore", and the
//! caller answered it by seeding from the process global — a directory chosen
//! by whoever launched the daemon, with no relationship to the session. That
//! silent substitution is the bug this module now refuses to make. A stale path
//! no longer collapses to `None` alone: [`restorable_cwd`] names the exact
//! directory, the nearest EXISTING ancestor it fell back to, or states plainly
//! that it has nothing usable — so the caller can log it and the model can be
//! told, instead of every relative path quietly resolving somewhere else.

use std::path::{Path, PathBuf};

/// What a persisted `sessions.working_directory` resolved to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RestoredCwd {
    /// The persisted path is a directory today. Restore it as written.
    Exact(PathBuf),
    /// The persisted path is gone, but an ancestor of it still exists and is a
    /// usable base. `resolved` is that ancestor; `requested` is what the
    /// session actually asked for, carried so the degradation can be NAMED
    /// rather than silently substituted.
    Degraded {
        /// The path as persisted (tilde-expanded), which no longer exists.
        requested: PathBuf,
        /// The nearest existing ancestor, which does.
        resolved: PathBuf,
    },
    /// Nothing usable: the column was blank, or the path is gone and every
    /// ancestor up to the filesystem root is gone too. Carries the persisted
    /// path (when there was one) so the caller's log can say what was lost
    /// instead of reporting a bare "no cwd".
    Unusable { requested: Option<PathBuf> },
}

impl RestoredCwd {
    /// The directory to hydrate the session handle with, or `None` when this
    /// session has nothing to restore.
    pub fn base(&self) -> Option<&Path> {
        match self {
            Self::Exact(dir) => Some(dir),
            Self::Degraded { resolved, .. } => Some(resolved),
            Self::Unusable { .. } => None,
        }
    }

    /// The path the session asked for, when it could not be honoured verbatim.
    pub fn requested(&self) -> Option<&Path> {
        match self {
            Self::Exact(_) => None,
            Self::Degraded { requested, .. } => Some(requested),
            Self::Unusable { requested } => requested.as_deref(),
        }
    }

    /// A one-line statement of the degradation, for the log and for the model.
    /// `None` when the persisted directory was restored exactly.
    pub fn degradation_note(&self) -> Option<String> {
        match self {
            Self::Exact(_) => None,
            Self::Degraded {
                requested,
                resolved,
            } => Some(format!(
                "the session's working directory {} no longer exists; resolving relative \
                 paths against the nearest existing ancestor {} instead",
                requested.display(),
                resolved.display()
            )),
            Self::Unusable {
                requested: Some(req),
            } => Some(format!(
                "the session's working directory {} no longer exists and no ancestor of it \
                 is usable",
                req.display()
            )),
            Self::Unusable { requested: None } => None,
        }
    }
}

/// Resolve a persisted `sessions.working_directory` into a directory to
/// restore.
///
/// Never returns "the process global" and never invents a base: the answer is
/// the persisted path, the nearest living ancestor of it, or an explicit
/// [`RestoredCwd::Unusable`]. Paths are stored in `~/...` collapsed form, so
/// the tilde is expanded here.
pub fn restorable_cwd(persisted: Option<&str>) -> RestoredCwd {
    let Some(raw) = persisted.map(str::trim).filter(|s| !s.is_empty()) else {
        return RestoredCwd::Unusable { requested: None };
    };
    let expanded = crate::brain::tools::error::expand_tilde(raw);
    if expanded.is_dir() {
        return RestoredCwd::Exact(expanded);
    }
    match nearest_usable_ancestor(&expanded) {
        Some(resolved) => RestoredCwd::Degraded {
            requested: expanded,
            resolved,
        },
        None => RestoredCwd::Unusable {
            requested: Some(expanded),
        },
    }
}

/// The nearest ancestor of `path` that exists and is a directory.
///
/// Deliberately NOT a filesystem root: `/` (or `C:\`) resolves *something* for
/// every relative path, which makes a wrong base look like a working one — the
/// same disease in a different directory. Walking up from the persisted path
/// keeps the answer inside the tree the session was actually working in, which
/// is what makes it a better base than `/root` for a session whose project
/// directory was deleted or moved.
fn nearest_usable_ancestor(path: &Path) -> Option<PathBuf> {
    let mut cursor = path.parent()?;
    loop {
        // A bare root has no parent, and refusing it here is the point: `/`
        // resolves *something* for every relative path, which makes a wrong
        // base look like a working one. This also terminates the walk.
        cursor.parent()?;
        if cursor.is_dir() {
            return Some(cursor.to_path_buf());
        }
        cursor = cursor.parent()?;
    }
}
