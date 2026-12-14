//! Profile-scoped channel capabilities text (#1258).
//!
//! The two channel capability blocks — the Telegram renderer facts plus the
//! #1773 file-delivery directive, and the generic file-delivery block — used
//! to be raw `&str` consts in `prompt_builder.rs`, the same shape the brain
//! preamble had before #1246: tuning one line meant editing Rust, recompiling
//! and shipping a binary. This module detaches them into a file:
//!
//! - the checked-in default, `prompts/channel_capabilities.default.md`, is
//!   `include_str!`-ed into the binary ([`DEFAULT_CHANNEL_CAPABILITIES_MD`]);
//! - a profile may override it at `<profile_home>/prompts/channel_capabilities.md`,
//!   reloaded on mtime so an edit lands on the next turn without a restart.
//!
//! # Format
//!
//! The same marker format as `prompts/brain.default.md` (#1246), parsed by the
//! same [`crate::brain::preamble::Preamble::parse`]:
//!
//! ```text
//! <!-- section: <name> -->
//! <body, no leading or trailing newline>
//! <!-- /section -->
//! ```
//!
//! Two sections are required: `telegram_capabilities` and
//! `channel_file_delivery`. Bodies are taken verbatim — exactly the one newline
//! after the opening marker and the one before the closing marker are stripped
//! — and assembled by the caller (`prompt_builder`) with the marker lines.
//! Anything outside a section marker is ignored.
//!
//! # Fail open, never panic
//!
//! Every failure to load an override — missing file, unreadable file, no
//! sections, duplicate section name, unclosed marker, a required section
//! absent — logs a `tracing::warn!` naming the failure and the path, and
//! serves the compiled-in default. There is no last-known-good cache: the
//! default IS the known-good copy, and it ships in the binary.
//!
//! The one panic left is [`compiled_default`] on the checked-in file itself.
//! That is not a runtime condition but a build-time defect, pinned by
//! `src/tests/channel_capabilities_file_test.rs` — the test fails first,
//! in CI, not in a user's session.
//!
//! # One warn per (path, state), not per call
//!
//! Unlike `brain::preamble::load` (called only when the live brain rebuilds),
//! this loader is called on EVERY prompt build: channel capabilities are
//! injected per session, outside the render cache (`live_system_brain_for_session`,
//! #1940). A profile with no override is the common case, so warning on every
//! call would spam the log once per turn. A small dedup record therefore keeps
//! the last warned (path, mtime, reason) and suppresses a repeat warning for
//! the same state, while the accepted-override cache stays exactly the
//! preamble's: written ONLY on a successful parse, so a missing or rejected
//! file never occupies it.

use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::SystemTime;

use crate::brain::preamble::{Preamble, PreambleError};

/// The checked-in default channel capabilities, compiled into the binary.
///
/// Path: this file lives at `src/brain/channel_capabilities.rs`, so `../` →
/// `src/brain`, `../../` → the repo root, then `prompts/`.
pub(crate) const DEFAULT_CHANNEL_CAPABILITIES_MD: &str =
    include_str!("../../prompts/channel_capabilities.default.md");

/// Where a profile override lives, relative to the profile home.
pub(crate) const OVERRIDE_FILE_REL: &str = "prompts/channel_capabilities.md";

/// The Telegram renderer capabilities section (the old
/// `TELEGRAM_CHANNEL_CAPABILITIES_BODY`).
pub(crate) const TELEGRAM_SECTION: &str = "telegram_capabilities";

/// The shared file-delivery directive section (the old
/// `CHANNEL_FILE_DELIVERY_BODY`).
pub(crate) const FILE_DELIVERY_SECTION: &str = "channel_file_delivery";

/// Why a channel capabilities text was refused.
///
/// Every variant is a REFUSAL of an override, never of the compiled default:
/// [`load`] turns each of these into a warning plus the default.
#[derive(Debug)]
pub(crate) enum ChannelCapabilitiesError {
    /// The marker format itself was rejected (see [`PreambleError`]).
    Parse(PreambleError),
    /// A required section is absent.
    MissingSection(&'static str),
}

impl From<PreambleError> for ChannelCapabilitiesError {
    fn from(error: PreambleError) -> Self {
        Self::Parse(error)
    }
}

impl std::fmt::Display for ChannelCapabilitiesError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Parse(error) => write!(f, "{error}"),
            Self::MissingSection(name) => {
                write!(f, "required section {name:?} is missing")
            }
        }
    }
}

impl std::error::Error for ChannelCapabilitiesError {}

/// The two channel capability bodies, in the order the blocks assemble them.
///
/// Both are `&'static str` for the same reason `Preamble` leaks its section
/// bodies: the callers build a `String` block from them on every prompt build,
/// and the accepted parses are bounded — one per compiled default and one per
/// observed override edit.
pub(crate) struct ChannelCapabilities {
    telegram: &'static str,
    file_delivery: &'static str,
}

impl ChannelCapabilities {
    /// The Telegram renderer capabilities body (everything after the marker
    /// line, without the shared file-delivery directive).
    pub(crate) fn telegram_body(&self) -> &'static str {
        self.telegram
    }

    /// The shared #1773 file-delivery directive body.
    pub(crate) fn file_delivery_body(&self) -> &'static str {
        self.file_delivery
    }

    fn from_preamble(preamble: &Preamble) -> Result<Self, ChannelCapabilitiesError> {
        let find = |name: &'static str| -> Result<&'static str, ChannelCapabilitiesError> {
            preamble
                .sections
                .iter()
                .find(|section| section.name == name)
                .map(|section| section.body)
                .ok_or(ChannelCapabilitiesError::MissingSection(name))
        };
        Ok(Self {
            telegram: find(TELEGRAM_SECTION)?,
            file_delivery: find(FILE_DELIVERY_SECTION)?,
        })
    }
}

/// Parse a channel capabilities text in the marker format.
///
/// Refuses everything [`Preamble::parse`] refuses (no sections, duplicate
/// name, unclosed or stray marker, unknown marker attribute) and additionally
/// a text that lacks either required section — the assembled blocks need both
/// bodies, so a partial override would otherwise silently drop half a block.
pub(crate) fn parse(text: &str) -> Result<ChannelCapabilities, ChannelCapabilitiesError> {
    let preamble = Preamble::parse(text)?;
    ChannelCapabilities::from_preamble(&preamble)
}

/// The compiled-in default, parsed once.
///
/// Panics only if the checked-in `prompts/channel_capabilities.default.md` is
/// malformed — a build-time defect pinned by the tests in `src/tests/`, not a
/// runtime condition. Every *file* path fails open through [`load`] instead.
pub(crate) fn compiled_default() -> &'static ChannelCapabilities {
    static DEFAULT: OnceLock<ChannelCapabilities> = OnceLock::new();
    DEFAULT.get_or_init(|| match parse(DEFAULT_CHANNEL_CAPABILITIES_MD) {
        Ok(capabilities) => capabilities,
        Err(e) => panic!(
            "compiled-in channel capabilities `prompts/channel_capabilities.default.md` is invalid: {e}"
        ),
    })
}

/// The single accepted override. Keyed on (path, mtime): a different profile or
/// an edited file both miss and re-parse, and an unchanged one costs a `stat`.
/// Only a SUCCESSFUL parse writes this — a missing or rejected file never
/// occupies the slot, exactly as in `brain::preamble`.
struct Cached {
    path: PathBuf,
    mtime: SystemTime,
    capabilities: &'static ChannelCapabilities,
}

static CACHE: Mutex<Option<Cached>> = Mutex::new(None);

/// The last (path, mtime, reason) this loader warned about, so a missing or
/// rejected override warns on the transition rather than once per prompt build
/// (see the module docs). Never read for the returned value.
static LAST_WARN: Mutex<Option<(PathBuf, Option<SystemTime>, &'static str)>> = Mutex::new(None);

/// True when `(path, mtime, kind)` differs from the last warned state, and
/// records it as the new one.
fn should_warn(path: &Path, mtime: Option<SystemTime>, kind: &'static str) -> bool {
    let mut last = LAST_WARN.lock().unwrap_or_else(|p| p.into_inner());
    let state = (path.to_path_buf(), mtime, kind);
    if last.as_ref() == Some(&state) {
        return false;
    }
    *last = Some(state);
    true
}

/// Load the channel capabilities for `profile_home`, failing open to the
/// compiled default.
///
/// Reads `<profile_home>/prompts/channel_capabilities.md`. Any failure —
/// missing, unreadable, unparsable, a required section absent — is logged with
/// the path and the reason, and the compiled-in default is served.
///
/// An accepted override is cached against its (path, mtime), so an edit is
/// observed on the NEXT call without a restart, while an unchanged file costs
/// one `stat` per call and no parse. A missing or rejected file never
/// occupies that cache slot; the warning is deduplicated separately so it
/// fires on the transition rather than once per turn (see the module docs).
pub(crate) fn load(profile_home: &Path) -> &'static ChannelCapabilities {
    let path = profile_home.join(OVERRIDE_FILE_REL);
    let default = compiled_default();

    let mtime = match std::fs::metadata(&path).and_then(|m| m.modified()) {
        Ok(mtime) => Some(mtime),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => {
            if should_warn(&path, None, "unreadable") {
                tracing::warn!(
                    path = %path.display(),
                    error = %e,
                    "channel capabilities: override UNREADABLE — serving the compiled-in default"
                );
            }
            return default;
        }
    };

    {
        let cache = CACHE.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(cached) = cache.as_ref()
            && cached.path == path
            && Some(cached.mtime) == mtime
        {
            return cached.capabilities;
        }
    }

    let Some(mtime) = mtime else {
        if should_warn(&path, None, "missing") {
            tracing::warn!(
                path = %path.display(),
                "channel capabilities: override NOT FOUND — serving the compiled-in default"
            );
        }
        return default;
    };

    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(e) => {
            if should_warn(&path, Some(mtime), "unreadable") {
                tracing::warn!(
                    path = %path.display(),
                    error = %e,
                    "channel capabilities: override UNREADABLE — serving the compiled-in default"
                );
            }
            return default;
        }
    };

    match parse(&text) {
        Ok(capabilities) => {
            let leaked: &'static ChannelCapabilities = Box::leak(Box::new(capabilities));
            tracing::info!(
                path = %path.display(),
                "channel capabilities: loaded profile override"
            );
            let mut cache = CACHE.lock().unwrap_or_else(|p| p.into_inner());
            *cache = Some(Cached {
                path,
                mtime,
                capabilities: leaked,
            });
            leaked
        }
        Err(reason) => {
            if should_warn(&path, Some(mtime), "rejected") {
                tracing::warn!(
                    path = %path.display(),
                    reason = %reason,
                    "channel capabilities: override REJECTED — serving the compiled-in default"
                );
            }
            // Drop any entry for this path: the file no longer holds those
            // bytes, and an mtime that moves BACKWARDS (a restore, a copy with
            // `--preserve`) would otherwise hit the stale entry and serve them.
            let mut cache = CACHE.lock().unwrap_or_else(|p| p.into_inner());
            if cache.as_ref().is_some_and(|cached| cached.path == path) {
                *cache = None;
            }
            default
        }
    }
}
