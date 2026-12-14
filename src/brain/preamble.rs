//! Profile-scoped brain preamble text (#1246).
//!
//! The always-loaded preamble — the behavioural law every turn carries — used
//! to be ~30 KB of `concat!`-ed raw strings in `prompt_builder.rs`, with the
//! 1.7 KB delegation tail as a second literal beside it. Editing one word meant
//! editing Rust, recompiling and shipping a binary, so no profile could tune its
//! own preamble without forking the binary. This module moves that text into a
//! file:
//!
//! - the checked-in default, `prompts/brain.default.md`, is `include_str!`-ed
//!   into the binary ([`DEFAULT_PREAMBLE_MD`]);
//! - a profile may override it at `<profile_home>/prompts/brain.md`, reloaded
//!   on mtime so an edit lands on the next turn without a restart.
//!
//! # Format
//!
//! Markdown with HTML-comment markers, because the body is 30 KB of prose that
//! contains ``` fences and needs no escaping here — unlike TOML, whose escaping
//! assumptions were exactly the bug in #1243:
//!
//! ```text
//! <!-- section: <name> -->
//! <body, no leading or trailing newline>
//! <!-- /section -->
//! ```
//!
//! Bodies are taken verbatim: exactly the one newline after the opening marker
//! and the one before the closing marker are stripped, and nothing else. Plain
//! sections assemble in document order joined by exactly `\n\n`; the single
//! section marked `capability-gated` is NOT part of that assembly and is served
//! separately through [`Preamble::parent_agent`]. The gate is the tool
//! registry — see [`parent_agent_preamble`] for why.
//!
//! Anything outside a section marker (a file header comment, blank lines) is
//! ignored, so a file may carry provenance prose above its first section.
//!
//! # Fail open, never panic
//!
//! A session that cannot build its prompt ends; a session that runs with a
//! stale preamble is merely suboptimal. So every failure to load an override —
//! missing file, unreadable file, no sections, duplicate section name, unclosed
//! marker, a second capability-gated section, an unknown marker attribute —
//! logs a `tracing::warn!` naming the failure and the path, and serves the
//! compiled-in default. There is deliberately no last-known-good cache: the
//! default IS the known-good copy, and it ships in the binary.
//!
//! The one panic left is [`compiled_default`] on the checked-in file itself.
//! That is not a runtime condition but a build-time defect, pinned by
//! `src/tests/preamble_parse_test.rs` — the test fails first, in CI, not in a
//! user's session.

use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::SystemTime;

/// The checked-in default preamble, compiled into the binary.
///
/// Path: this file lives at `src/brain/preamble.rs`, so `../` → `src/brain`,
/// `../../` → the repo root, then `prompts/`.
pub(crate) const DEFAULT_PREAMBLE_MD: &str = include_str!("../../prompts/brain.default.md");

/// Where a profile override lives, relative to the profile home. Also stat'ed
/// by `BrainLoader::brain_files_mtime`, so editing it invalidates the render
/// cache exactly like editing `AGENTS.md` does.
pub(crate) const OVERRIDE_FILE_REL: &str = "prompts/brain.md";

/// Opens a section. An optional attribute list follows the name.
const OPEN_PREFIX: &str = "<!-- section:";
/// Closes the opening marker itself (not the section).
const OPEN_SUFFIX: &str = "-->";
/// Closes a section. Carries no attributes.
const CLOSE_MARKER: &str = "<!-- /section -->";
/// The one attribute a marker may carry: the section is served only to a
/// session that holds `spawn_agent`, and is excluded from the assembled body.
const GATED_ATTR: &str = "capability-gated";

/// One named section of the system preamble.
///
/// The preamble used to be a single 37,505-byte literal with zero headings, so a
/// paragraph could not be measured, attributed to an incident, or removed on its
/// own — every change was a diff against one opaque blob. It is now a table of
/// named sections in `prompts/brain.default.md`; the assembled preamble is the
/// same bytes joined from them.
///
/// Two groups share this shape: the plain sections, which every session gets,
/// and the one `capability-gated` section, which only a session holding
/// `spawn_agent` gets. The group is a property of the marker, not of the
/// struct, so a caller that wants the gate reads [`Preamble::parent_agent`]
/// rather than filtering this table.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) struct PreambleSection {
    /// Stable identifier. Tests address sections by this name.
    pub name: &'static str,
    /// The section's exact text, including its own internal newlines. Sections
    /// are joined by exactly one blank line, which is how the literal was laid
    /// out before the split.
    pub body: &'static str,
}

/// Why a preamble text was refused.
///
/// Every variant is a REFUSAL of an override, never of the compiled default:
/// [`load`] turns each of these into a warning plus the default.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PreambleError {
    /// No `<!-- section: … -->` marker anywhere in the text.
    NoSections,
    /// Two sections carry the same name.
    DuplicateSection { name: String },
    /// An opening marker with no matching `<!-- /section -->`.
    UnclosedSection { name: String },
    /// A `<!-- /section -->` with no opening marker above it.
    StrayClose,
    /// A second `capability-gated` section — the gate has exactly one tail.
    MultipleGated { name: String },
    /// A marker carried an attribute other than `capability-gated`.
    UnknownAttribute { attribute: String },
    /// The same attribute twice on one marker.
    DuplicateAttribute { attribute: String },
    /// An opening marker with no name, or one that never closes with `-->`.
    MalformedMarker,
}

impl std::fmt::Display for PreambleError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NoSections => write!(f, "the preamble declares no sections"),
            Self::DuplicateSection { name } => write!(f, "section {name:?} is declared twice"),
            Self::UnclosedSection { name } => {
                write!(f, "section {name:?} opens but never closes")
            }
            Self::StrayClose => write!(
                f,
                "a `<!-- /section -->` closes a section that never opened"
            ),
            Self::MultipleGated { name } => write!(
                f,
                "section {name:?} is a second `{GATED_ATTR}` section; the gate carries exactly one"
            ),
            Self::UnknownAttribute { attribute } => {
                write!(f, "unknown section attribute {attribute:?}")
            }
            Self::DuplicateAttribute { attribute } => {
                write!(f, "section attribute {attribute:?} is repeated")
            }
            Self::MalformedMarker => write!(f, "a `{OPEN_PREFIX}` marker is malformed"),
        }
    }
}

impl std::error::Error for PreambleError {}

/// A parsed preamble: its named sections, the assembled plain body, and the
/// capability-gated tail if one is present.
///
/// Section names and bodies are leaked, so the accessors can hand out
/// `&'static` values. That is bounded by the number of accepted parses — one
/// per compiled default and one per observed override edit — and it is what
/// lets [`brain_preamble`] keep the `&'static str` type its callers already
/// have.
pub(crate) struct Preamble {
    /// The PLAIN sections, in document order. The `capability-gated` tail is
    /// deliberately not here: [`preamble_sections`] must keep returning exactly
    /// the table that assembles into [`brain_preamble`], or the join guard in
    /// `src/tests/preamble_sections_test.rs` would compare the section count
    /// against an assembly of a different count and fail on a correct file.
    pub sections: Vec<PreambleSection>,
    /// The plain sections joined with exactly `\n\n`, no trailing newline.
    assembled: String,
    /// The body of the single `capability-gated` section, if any.
    parent_agent: Option<&'static str>,
}

impl Preamble {
    /// Parse the marker format described in the module docs.
    ///
    /// Bodies are taken verbatim between their markers. Refuses a text with no
    /// sections, a duplicate name, an unclosed (or stray-closing) marker, more
    /// than one `capability-gated` section, and any unknown marker attribute —
    /// each of which would otherwise assemble a plausible prompt out of the
    /// wrong bytes.
    pub(crate) fn parse(text: &str) -> Result<Self, PreambleError> {
        // `split('\n')` (not `lines()`) so a CRLF file keeps its `\r` bytes in
        // the body; the boundary newlines the format strips are exactly the two
        // the split consumes.
        let lines: Vec<&str> = text.split('\n').collect();

        let mut parsed: Vec<(String, String, bool)> = Vec::new();
        let mut open: Option<(String, bool, usize)> = None;

        for (idx, &raw) in lines.iter().enumerate() {
            // Trimmed for MARKER matching only; bodies keep their bytes.
            let line = raw.strip_suffix('\r').unwrap_or(raw).trim();

            if let Some(rest) = line.strip_prefix(OPEN_PREFIX) {
                if let Some((name, _, _)) = open.as_ref() {
                    return Err(PreambleError::UnclosedSection { name: name.clone() });
                }
                let rest = rest
                    .strip_suffix(OPEN_SUFFIX)
                    .ok_or(PreambleError::MalformedMarker)?;
                let mut words = rest.split_whitespace();
                let name = words
                    .next()
                    .ok_or(PreambleError::MalformedMarker)?
                    .to_string();

                let mut gated = false;
                for attribute in words {
                    if attribute != GATED_ATTR {
                        return Err(PreambleError::UnknownAttribute {
                            attribute: attribute.to_string(),
                        });
                    }
                    if gated {
                        return Err(PreambleError::DuplicateAttribute {
                            attribute: attribute.to_string(),
                        });
                    }
                    gated = true;
                }

                if parsed.iter().any(|(seen, _, _)| *seen == name) {
                    return Err(PreambleError::DuplicateSection { name });
                }
                if gated && parsed.iter().any(|(_, _, is_gated)| *is_gated) {
                    return Err(PreambleError::MultipleGated { name });
                }

                open = Some((name, gated, idx));
            } else if line == CLOSE_MARKER {
                let Some((name, gated, start)) = open.take() else {
                    return Err(PreambleError::StrayClose);
                };
                let body = lines[start + 1..idx].join("\n");
                parsed.push((name, body, gated));
            }
        }

        if let Some((name, _, _)) = open {
            return Err(PreambleError::UnclosedSection { name });
        }
        if parsed.is_empty() {
            return Err(PreambleError::NoSections);
        }

        let mut sections: Vec<PreambleSection> = Vec::with_capacity(parsed.len());
        let mut bodies: Vec<&'static str> = Vec::with_capacity(parsed.len());
        let mut parent_agent: Option<&'static str> = None;
        for (name, body, gated) in parsed {
            let name: &'static str = Box::leak(name.into_boxed_str());
            let body: &'static str = Box::leak(body.into_boxed_str());
            if gated {
                parent_agent = Some(body);
            } else {
                sections.push(PreambleSection { name, body });
                bodies.push(body);
            }
        }

        Ok(Self {
            sections,
            assembled: bodies.join("\n\n"),
            parent_agent,
        })
    }

    /// The plain sections joined with exactly `\n\n`, no trailing newline.
    ///
    /// Borrowed, not cloned: this is the whole ~30 KB body and it is read on
    /// every prompt build, so a `String` return would copy it once per turn.
    pub(crate) fn assembled(&self) -> &str {
        &self.assembled
    }

    /// The body of the single `capability-gated` section, if the text carried
    /// one. `None` means the text has no delegation tail, so a spawn-capable
    /// session gets no tail from it.
    pub(crate) fn parent_agent(&self) -> Option<&str> {
        self.parent_agent
    }
}

/// The compiled-in default, parsed once.
///
/// Panics only if the checked-in `prompts/brain.default.md` is malformed — a
/// build-time defect pinned by this module's own tests, not a runtime
/// condition. Every *file* path fails open through [`load`] instead.
pub(crate) fn compiled_default() -> &'static Preamble {
    static DEFAULT: OnceLock<Preamble> = OnceLock::new();
    DEFAULT.get_or_init(|| match Preamble::parse(DEFAULT_PREAMBLE_MD) {
        Ok(preamble) => preamble,
        Err(e) => panic!("compiled-in brain preamble `prompts/brain.default.md` is invalid: {e}"),
    })
}

/// Where an accepted override came from, so a reload can tell whether the file
/// on disk is still the one already parsed.
struct Cached {
    path: PathBuf,
    mtime: SystemTime,
    preamble: &'static Preamble,
}

/// The single accepted override. Keyed on (path, mtime): a different profile or
/// an edited file both miss and re-parse, and an unchanged one costs a `stat`.
static CACHE: Mutex<Option<Cached>> = Mutex::new(None);

/// Load the preamble for `profile_home`, failing open to the compiled default.
///
/// Reads `<profile_home>/prompts/brain.md`. Any failure — missing, unreadable,
/// unparsable, no sections — is logged with the path and the reason, and the
/// compiled-in default is served.
///
/// An accepted override is cached against its (path, mtime), so an edit is
/// observed on the NEXT call without a restart, while an unchanged file costs
/// one `stat` per call and no parse.
pub(crate) fn load(profile_home: &Path) -> &'static Preamble {
    let path = profile_home.join(OVERRIDE_FILE_REL);

    let mtime = match std::fs::metadata(&path).and_then(|m| m.modified()) {
        Ok(mtime) => mtime,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            tracing::warn!(
                path = %path.display(),
                "brain preamble: override NOT FOUND — serving the compiled-in default"
            );
            return compiled_default();
        }
        Err(e) => {
            tracing::warn!(
                path = %path.display(),
                error = %e,
                "brain preamble: override UNREADABLE — serving the compiled-in default"
            );
            return compiled_default();
        }
    };

    {
        let cache = CACHE.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(cached) = cache.as_ref()
            && cached.path == path
            && cached.mtime == mtime
        {
            return cached.preamble;
        }
    }

    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(e) => {
            tracing::warn!(
                path = %path.display(),
                error = %e,
                "brain preamble: override UNREADABLE — serving the compiled-in default"
            );
            return compiled_default();
        }
    };

    match Preamble::parse(&text) {
        Ok(preamble) => {
            if preamble.parent_agent.is_none() {
                tracing::warn!(
                    path = %path.display(),
                    "brain preamble: override carries no `{GATED_ATTR}` section — a session \
                     holding `spawn_agent` will get no delegation tail from it"
                );
            }
            let leaked: &'static Preamble = Box::leak(Box::new(preamble));
            tracing::info!(
                path = %path.display(),
                sections = leaked.sections.len(),
                "brain preamble: loaded profile override"
            );
            let mut cache = CACHE.lock().unwrap_or_else(|p| p.into_inner());
            *cache = Some(Cached {
                path,
                mtime,
                preamble: leaked,
            });
            leaked
        }
        Err(reason) => {
            tracing::warn!(
                path = %path.display(),
                reason = %reason,
                "brain preamble: override REJECTED — serving the compiled-in default"
            );
            // Drop any entry for this path: the file no longer holds those
            // bytes, and an mtime that moves BACKWARDS (a restore, a copy with
            // `--preserve`) would otherwise hit the stale entry and serve them.
            let mut cache = CACHE.lock().unwrap_or_else(|p| p.into_inner());
            if cache.as_ref().is_some_and(|cached| cached.path == path) {
                *cache = None;
            }
            compiled_default()
        }
    }
}

/// The assembled compiled-in preamble — the bytes every session receives, minus
/// the capability-gated tail.
///
/// This is the compiled default, not the profile override: [`load`] is the
/// override-aware entry point, used by `push_preamble`. The guards in
/// `src/tests/` assert against this one, so a guard can never be satisfied by a
/// local override.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn brain_preamble() -> &'static str {
    compiled_default().assembled()
}

/// The compiled default's named PLAIN sections, in assembly order — exactly
/// the table that assembles into [`brain_preamble`]. The capability-gated tail
/// is not in it; read that through [`parent_agent_preamble`].
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn preamble_sections() -> &'static [PreambleSection] {
    &compiled_default().sections
}

/// The compiled default's capability-gated tail: emitted ONLY for a session
/// that holds `spawn_agent`.
///
/// # Why the gate is the tool registry
///
/// Measured on this box (2026-12-04): the delegation law below reached **every**
/// session, while the tool it describes reaches **no child at all**.
/// `build_child_registry` skips every `ALWAYS_EXCLUDED` name unconditionally
/// (`subagent_host/agent_type.rs`), and `spawn_agent` is the first entry
/// (`subagent/agent_type.rs`). `allow_nested` (#1195) is a separate
/// execute-time refusal (`subagent_host/spawn.rs`), never a re-registration, so
/// a child's registry cannot grow the tool back. Gating on
/// `has_tool("spawn_agent")` therefore cannot mis-fire for a child: it is
/// `false` there by construction, because the flag is read from the registry
/// rather than from a policy guess. A nested-enabled child holds no
/// `spawn_agent`, so it cannot delegate and is never shown the delegation law —
/// correct while it cannot delegate. If `spawn_agent` is ever re-registered for
/// nested children, the registry read picks it up with no second change.
///
/// # Why AGENTS.md rule 26 is deliberately NOT gated this way
///
/// Rule 26 (~3.5 KB, about a tenth of AGENTS.md) is never wrong for a child:
/// children are overwhelmingly lean — measured 2026-12-04, 404 of 416 surviving
/// child sessions never see AGENTS.md at all — and the few that do
/// (`include_brain: true`) still hold no `spawn_agent`. Those counts are a dated
/// snapshot of a live store that grows and prunes; the durable half is
/// structural, not statistical: a child's registry cannot hold the tool. The
/// premise that a nested child "sees a law it cannot use" is
/// wrong for the prompt — the prompt is already correct — and the real defect
/// was a stale comment on `ALWAYS_EXCLUDED`, corrected in that file. A
/// marker-stripping loader for the brain file would also silently eat content
/// whenever a marker were unbalanced: a larger blast radius than the bytes it
/// would save.
///
/// The `LARGE FILES ARE WRITTEN IN PARTS` block stays in the universal body
/// (a child writes files too). Only the sub-agent paragraphs and the "long work
/// is delegated" sentence are gated, and they live in the one section marked
/// `capability-gated` in `prompts/brain.default.md`.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn parent_agent_preamble() -> &'static str {
    compiled_default()
        .parent_agent()
        .expect("compiled-in brain preamble carries a `capability-gated` section")
}
