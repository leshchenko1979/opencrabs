//! Skill loader — embedded built-in skills with user-directory overlay.
//!
//! Skills are workflow templates: a `name`, a `description` (read by the
//! LLM to decide when to invoke), and a `body` (the actual instructions).
//! Format follows the de-facto `SKILL.md` convention used by Claude Code,
//! Anthropic managed agents, and OpenClaw — YAML frontmatter at the top
//! of the file, followed by the prompt body.
//!
//! Layout:
//!
//! ```text
//! ~/.agents/skills/                ← shared tier, cross-client (#1314)
//! ~/.opencrabs/skills/             ← user profile tier
//! └── <skill-name>/
//!     └── SKILL.md                 ← user-owned, overrides any built-in of the same name
//! ```
//!
//! The repo ships a curated set of built-ins under
//! `src/docs/reference/templates/skills/<name>/SKILL.md`, embedded at
//! compile time via `include_str!`. The user directory at
//! `~/.opencrabs/skills/` is purely user-owned (per `TOOLS.md`); writes
//! never come from the binary.
//!
//! The shared tier at `~/.agents/skills/` is the de-facto cross-harness
//! location (eight harnesses already read it) and resolves against the REAL
//! home directory, not the profile — see [`shared_skills_dir`]. It is the
//! weakest on-disk scope: a built-in of the same name is replaced by a shared
//! copy, and a project or profile copy replaces the shared one.
//!
//! ## Resolution order
//!
//! Last writer wins, in this order (#1314):
//!
//! 1. embedded built-in
//! 2. shared tier — `~/.agents/skills/<name>/SKILL.md`
//! 3. project overlay — `<profile>/projects/*/skills/<name>/SKILL.md`
//! 4. repo tier — `<repo>/.agents/skills/<name>/SKILL.md`, read ONLY by the
//!    cwd-aware [`load_all_skills_for_cwd`]; the nearest ancestor of the cwd
//!    wins over a farther one
//! 5. user profile overlay — `<profile>/skills/<name>/SKILL.md`
//!
//! A broken skill in any on-disk tier is skipped with a warning rather than
//! aborting the load, so one bad file cannot brick the catalog.
//!
//! ## Frontmatter
//!
//! ```markdown
//! ---
//! name: security-audit
//! description: Comprehensive security and CVE audit. Triggers on ...
//! ---
//!
//! Body of the skill...
//! ```
//!
//! Only `name` and `description` are recognised today. Other keys are
//! preserved for forward-compat but ignored.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

/// Compile-time table of built-in skills shipped with the binary.
///
/// To add a new built-in, drop a `SKILL.md` under
/// `src/docs/reference/templates/skills/<name>/` and add a line here.
const BUILTIN_SKILLS: &[(&str, &str)] = &[
    (
        "cost-estimate",
        include_str!("../docs/reference/templates/skills/cost-estimate/SKILL.md"),
    ),
    (
        "security-audit",
        include_str!("../docs/reference/templates/skills/security-audit/SKILL.md"),
    ),
    (
        "repo-audit",
        include_str!("../docs/reference/templates/skills/repo-audit/SKILL.md"),
    ),
    (
        "browser-cdp",
        include_str!("../docs/reference/templates/skills/browser-cdp/SKILL.md"),
    ),
    (
        "a2a-gateway",
        include_str!("../docs/reference/templates/skills/a2a-gateway/SKILL.md"),
    ),
    (
        "dynamic-tools",
        include_str!("../docs/reference/templates/skills/dynamic-tools/SKILL.md"),
    ),
    (
        "github",
        include_str!("../docs/reference/templates/skills/github/SKILL.md"),
    ),
    (
        "multi-agent",
        include_str!("../docs/reference/templates/skills/multi-agent/SKILL.md"),
    ),
];

/// The built-in table, exposed for tests (#990). Asserting through
/// `load_all_skills` cannot do this job: it merges built-ins with the user's
/// own `~/.opencrabs/skills/`, so a missing built-in is masked on any machine
/// that happens to carry a user copy of the same name.
pub const BUILTIN_SKILLS_FOR_TEST: &[(&str, &str)] = BUILTIN_SKILLS;

/// Where this skill came from. Used by the TUI to badge each tier differently
/// in the `/skills` dialog, and by callers that care whether a skill is
/// compiled in, shared across harnesses, or local to one profile.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SkillSource {
    /// Compiled into the binary (`BUILTIN_SKILLS`).
    Builtin,
    /// Cross-client shared tier: `~/.agents/skills/<name>/` (#1314).
    /// Resolved against the real home directory, so every profile sees the
    /// same copy.
    Shared,
    /// A profile-local overlay: `<profile>/skills/` or
    /// `<profile>/projects/*/skills/`.
    User,
    /// Repo tier: `<repo>/.agents/skills/<name>/`, read only for a cwd by
    /// [`load_all_skills_for_cwd`] (#1314 step 5). It is its own variant
    /// because the trust gate (step 6) must decide allow/ask/deny PER
    /// REPOSITORY: folding this into `User` erased which checkout a skill came
    /// from, and the badge could not tell a checked-out repository's skill
    /// from the operator's own overlay.
    Repo,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuxiliaryFile {
    pub name: String,
    pub body: String,
}

#[derive(Debug, Clone)]
pub struct Skill {
    /// Slug used to invoke the skill (`/security-audit` → `"security-audit"`).
    pub name: String,
    /// Precomputed `/<name>` form, for autocomplete display and sort
    /// comparisons against built-in / user-command names that already
    /// carry the leading slash.
    pub slash_name: String,
    /// One-line summary the LLM reads to decide when to invoke.
    pub description: String,
    /// Prompt body (everything after the closing `---`, trimmed).
    pub body: String,
    /// Cursor-style glob paths. When non-empty, the skill gate rejects
    /// tool calls touching a matching path until the skill body has been
    /// loaded (seen) in the current session context. Opt-in: no `globs`
    /// key → empty vec → invisible to the gate.
    pub globs: Vec<String>,
    /// `review_gate: true` in frontmatter: slash invocation of this skill
    /// is the user reaching for the brake on purpose. The agent must
    /// present the skill's output and wait for explicit user approval
    /// before any side effects, tool auto-approve notwithstanding.
    /// Natural-language requests that never touch the slash keep the
    /// usual flow — the gate lives on the slash, not the skill's topic.
    pub review_gate: bool,
    /// `user-invocable: true` in frontmatter: this skill is offered as a
    /// Telegram command-menu entry.
    ///
    /// Key name and polarity follow **Claude Code**, which spells the same
    /// concept `user-invocable` (`false` there: loads and stays available to
    /// the model, but is not offered to the user). The **default differs on
    /// purpose**: Claude Code lists an undeclared skill, OpenCrabs does not,
    /// because here the menu is a payload budget rather than a listing
    /// (#1332) — every entry costs bytes against Telegram's ~7.8 KB
    /// `setMyCommands` cap, tail entries are dropped when the budget is
    /// exceeded, and descriptions truncate at 32 chars, so an un-curated list
    /// hides most of what it claims to show.
    ///
    /// Membership changes nothing else: an undeclared skill is still loaded,
    /// still resolvable as a slash, and still invoked by the agent from its
    /// description. It is absent from the menu *only*.
    pub user_invocable: bool,
    pub source: SkillSource,
    /// The directory name the skill was found under, which is NOT always
    /// [`Self::name`]: four real skills on the box declare a different
    /// frontmatter `name` than the directory they live in (#1314 step 5).
    /// Resolution accepts either spelling — see [`Skill::answers_to`] — so a
    /// slash typed from the file tree and a slash typed from the catalogue
    /// both land on this skill.
    pub dir_name: String,
    /// The skill's own directory on disk — `<scope>/<dir>`, the canonical
    /// origin of the loaded copy (#1314 step 5). Empty for a built-in, which
    /// has no on-disk directory. This is what makes a `Skill` answer "which
    /// repository did this come from": two repositories' `docx` skills differ
    /// here and nowhere else, and the trust gate (step 6) keys on it.
    pub origin: PathBuf,
    /// Auxiliary markdown documents of the skill: the `.md` files directly in
    /// the skill directory (e.g. `editor.md`, `fleet-directives.md`, `triage.md`)
    /// plus ONE level into `scripts/`, `references/`, `reference/` and `assets/`
    /// (#1314), excluding `SKILL.md`, `README.md`, `CHANGELOG.md`, dotfiles and
    /// every other subdirectory. A subdirectory document's [`AuxiliaryFile::name`]
    /// is its slash-joined relative path (`references/foo.md`).
    pub auxiliary_files: Vec<AuxiliaryFile>,
}

/// Hard reminder prepended to a skill's body when it declares
/// `review_gate: true`. The gate is a property of the skill as invoked
/// via its slash: output first, side effects only after the user's
/// explicit approval — even under tool auto-approve (yolo).
pub const REVIEW_GATE_REMINDER: &str = "[SKILL REVIEW GATE] This skill declares `review_gate: true`. \
     Present its output (draft, plan, summary) to the user and WAIT for their explicit \
     approval before any side effects — sending, publishing, pushing, deploying, or writing \
     outside the workspace — even if tool auto-approve is on. The user typed the slash \
     because they want to review first; if they had wanted end-to-end execution they would \
     have asked in plain words.";

impl Skill {
    /// Parse a `SKILL.md` blob into a `Skill`. Returns `Err` if the
    /// frontmatter is missing required fields.
    pub fn parse(name: &str, raw: &str, source: SkillSource) -> Result<Self, String> {
        // Normalise CRLF → LF and strip BOM so the line-walking logic
        // below has a single shape to handle.
        let raw = raw.strip_prefix('\u{FEFF}').unwrap_or(raw);
        let normalised = raw.replace("\r\n", "\n");
        let (frontmatter, body) = split_frontmatter(&normalised)
            .ok_or_else(|| format!("skill '{name}': missing or malformed frontmatter"))?;

        let mut fm_name: Option<String> = None;
        let mut fm_description: Option<String> = None;
        let mut fm_review_gate = false;
        let mut fm_user_invocable = false;
        let mut fm_globs: Vec<String> = Vec::new();

        // Open-key state: a top-level `key:` with no inline value opens a
        // block list or block scalar; subsequent indented lines belong to it.
        // `open_key`: ("globs", is_scalar: false) or ("description", is_scalar: true, is_folded: bool).
        enum OpenBlock {
            List(String),
            Scalar {
                key: String,
                folded: bool,
                lines: Vec<String>,
            },
        }
        let mut open_block: Option<OpenBlock> = None;

        for line in frontmatter.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                if let Some(OpenBlock::Scalar { ref mut lines, .. }) = open_block {
                    lines.push(String::new());
                }
                continue;
            }
            if trimmed.starts_with('#') {
                continue;
            }

            let indent = line.len() - line.trim_start().len();

            // Indented line under an open block list.
            if indent > 0 && trimmed.starts_with('-') {
                if let Some(OpenBlock::List(ref k)) = open_block
                    && k == "globs"
                {
                    let item = trimmed[1..].trim().trim_matches('"').trim_matches('\'');
                    if !item.is_empty() {
                        fm_globs.push(item.to_string());
                    }
                }
                continue;
            }

            // Indented line under an open block scalar (e.g. `description: >` or `description: |`).
            if indent > 0 {
                if let Some(OpenBlock::Scalar { ref mut lines, .. }) = open_block {
                    lines.push(line.trim().to_string());
                    continue;
                }
                // Indented non-list line belonging to a nested block (e.g. metadata:).
                // Close any open block key.
                open_block = None;
                continue;
            }

            // Top-level line (indent == 0) — flush any open block scalar first.
            if let Some(OpenBlock::Scalar { key, folded, lines }) = open_block.take() {
                let joined = if folded {
                    // Folded style (>): lines joined with spaces, empty lines create paragraph breaks
                    let mut paragraphs: Vec<String> = Vec::new();
                    let mut cur_para: Vec<String> = Vec::new();
                    for l in lines {
                        if l.is_empty() {
                            if !cur_para.is_empty() {
                                paragraphs.push(cur_para.join(" "));
                                cur_para.clear();
                            }
                        } else {
                            cur_para.push(l);
                        }
                    }
                    if !cur_para.is_empty() {
                        paragraphs.push(cur_para.join(" "));
                    }
                    paragraphs.join("\n\n")
                } else {
                    // Literal style (|): lines joined with newlines
                    lines.join("\n")
                };
                if key == "description" {
                    fm_description = Some(joined.trim().to_string());
                }
            }
            open_block = None;

            let Some((key, value)) = trimmed.split_once(':') else {
                continue;
            };
            let key = key.trim();
            let value = value.trim();

            match key {
                "name" => {
                    let value = value.trim_matches('"').trim_matches('\'');
                    fm_name = Some(value.to_string());
                }
                "description" => {
                    let val_trimmed = value.trim_matches('"').trim_matches('\'').trim();
                    if val_trimmed == ">" || val_trimmed == ">-" {
                        open_block = Some(OpenBlock::Scalar {
                            key: key.to_string(),
                            folded: true,
                            lines: Vec::new(),
                        });
                    } else if val_trimmed == "|" || val_trimmed == "|-" {
                        open_block = Some(OpenBlock::Scalar {
                            key: key.to_string(),
                            folded: false,
                            lines: Vec::new(),
                        });
                    } else {
                        fm_description = Some(val_trimmed.to_string());
                    }
                }
                "review_gate" => {
                    let value = value.trim_matches('"').trim_matches('\'');
                    fm_review_gate = matches!(
                        value.to_ascii_lowercase().as_str(),
                        "true" | "yes" | "1" | "on"
                    );
                }
                // Claude Code's spelling, and Claude Code's polarity: absent
                // or `false` means "do not offer this to the user". Accept the
                // underscore form too, since frontmatter authors write both.
                "user-invocable" | "user_invocable" => {
                    let value = value.trim_matches('"').trim_matches('\'');
                    fm_user_invocable = matches!(
                        value.to_ascii_lowercase().as_str(),
                        "true" | "yes" | "1" | "on"
                    );
                }
                "globs" => {
                    let value = value.trim_matches('"').trim_matches('\'');
                    if value.is_empty() {
                        // Block list form: `globs:` with items on the
                        // following indented lines.
                        open_block = Some(OpenBlock::List(key.to_string()));
                    } else if let Some(inner) =
                        value.strip_prefix('[').and_then(|s| s.strip_suffix(']'))
                    {
                        // Inline flow form: `globs: [a, b]`.
                        for part in inner.split(',') {
                            let item = part.trim().trim_matches('"').trim_matches('\'');
                            if !item.is_empty() {
                                fm_globs.push(item.to_string());
                            }
                        }
                    } else {
                        // Cursor comma-separated string form: `globs: a, b`.
                        for part in value.split(',') {
                            let item = part.trim().trim_matches('"').trim_matches('\'');
                            if !item.is_empty() {
                                fm_globs.push(item.to_string());
                            }
                        }
                    }
                }
                _ => {} // unknown keys (incl. nested metadata blocks) ignored
            }
        }

        // Flush any trailing open block scalar at end of frontmatter
        if let Some(OpenBlock::Scalar { key, folded, lines }) = open_block.take() {
            let joined = if folded {
                let mut paragraphs: Vec<String> = Vec::new();
                let mut cur_para: Vec<String> = Vec::new();
                for l in lines {
                    if l.is_empty() {
                        if !cur_para.is_empty() {
                            paragraphs.push(cur_para.join(" "));
                            cur_para.clear();
                        }
                    } else {
                        cur_para.push(l);
                    }
                }
                if !cur_para.is_empty() {
                    paragraphs.push(cur_para.join(" "));
                }
                paragraphs.join("\n\n")
            } else {
                lines.join("\n")
            };
            if key == "description" {
                fm_description = Some(joined.trim().to_string());
            }
        }

        let resolved_name = fm_name.unwrap_or_else(|| name.to_string());
        let description = fm_description
            .ok_or_else(|| format!("skill '{name}': frontmatter missing 'description'"))?;
        let slash_name = format!("/{resolved_name}");

        Ok(Self {
            name: resolved_name,
            slash_name,
            description,
            body: body.trim().to_string(),
            globs: fm_globs,
            review_gate: fm_review_gate,
            user_invocable: fm_user_invocable,
            source,
            // Both are filled by the loader for an on-disk skill. A built-in
            // has no directory, so its directory name is the embedded table's
            // slug and its origin stays empty.
            dir_name: name.to_string(),
            origin: PathBuf::new(),
            auxiliary_files: Vec::new(),
        })
    }

    /// The prompt dispatched on slash invocation: the skill body with
    /// [`REVIEW_GATE_REMINDER`] prepended when the skill declares
    /// `review_gate: true`, and with the #406 size warning appended when the
    /// body exceeds [`SKILL_LINE_WARN_THRESHOLD`]. Unflagged, within-budget
    /// skills return the body unchanged.
    ///
    /// #406/#520: the warning hangs off THIS method rather than off any single
    /// caller, because every skill-body injection path already converges here —
    /// the turn-start and post-compaction manifest ([`active_skill_bodies`]),
    /// both resolution branches of `tools/load_brain_file.rs`, the `/`-skill
    /// channel path (`channels/commands.rs`), and the TUI paths. Wiring the
    /// sites one by one means a new caller silently ships unwarned; wired here
    /// it cannot. (The glob gate is no longer a caller: since #405 its block
    /// message is a bounded notice and the body never rides it.)
    ///
    /// Measured on the skill's OWN body, so the count matches the file an
    /// operator would actually split (`wc -l`): the review-gate reminder is
    /// harness decoration and is never part of the skill's size. The warning is
    /// APPENDED, so the reminder keeps the first line of the injected text.
    ///
    /// Warn, never gate — an oversized body is still returned in full.
    pub fn prompt_body(&self) -> String {
        let base = if self.review_gate {
            format!("{REVIEW_GATE_REMINDER}\n\n---\n\n{}", self.body)
        } else {
            self.body.clone()
        };
        match skill_size_warning(&self.name, &self.body) {
            Some(warning) => format!("{base}\n\n{warning}"),
            None => base,
        }
    }
}

/// Split a `SKILL.md` blob into (frontmatter, body).
///
/// Caller is expected to have normalised line endings to `\n` and stripped
/// any BOM. The opening fence must be the very first line (`---\n`);
/// the closing fence is the next standalone `---` line. Returns `None`
/// if either fence is missing.
pub(crate) fn split_frontmatter(raw: &str) -> Option<(&str, &str)> {
    let after_open = raw.strip_prefix("---\n")?;

    // Closing fence: a line that is exactly "---". Find its byte offset
    // by walking lines and tracking position — `len() + 1` is correct
    // here because we operate on LF-only input.
    let close_idx = after_open
        .lines()
        .scan(0usize, |acc, line| {
            let start = *acc;
            *acc += line.len() + 1;
            Some((start, line))
        })
        .find(|(_, line)| line.trim() == "---")
        .map(|(idx, _)| idx)?;

    let frontmatter = &after_open[..close_idx];
    // Skip past "---\n" to the body (or end-of-string for an empty body).
    let body_start = (close_idx + 4).min(after_open.len());
    let body = &after_open[body_start..];
    Some((frontmatter, body))
}

/// Membership rule for a skill directory's auxiliary documents — the ONE
/// definition of "an aux file".
///
/// [`discover_aux_files`] (which loads their bodies) and [`skill_body_mtime`]
/// (which watches their mtimes) both call it, so the loaded set and the watched
/// set cannot drift apart. A second hand-maintained list is exactly the failure
/// class #1236 fixed.
///
/// Rules:
/// - Must have `.md` extension.
/// - Excludes `SKILL.md`, `README.md`, `CHANGELOG.md` (case-sensitive exact match).
/// - Excludes hidden/dotfiles (starting with `.`).
///
/// #1314: this predicate is applied to the FILE NAME at every depth the walk
/// reaches — the walk recurses, the membership rule does NOT change. See
/// [`aux_walk`] for why a `.py` under `scripts/` is still not an aux file.
fn is_aux_file_name(file_name: &str) -> bool {
    !file_name.starts_with('.')
        && file_name.ends_with(".md")
        && !matches!(file_name, "SKILL.md" | "README.md" | "CHANGELOG.md")
}

/// The standard skill subdirectory names — the ONLY subdirectories the
/// auxiliary walk descends into, and only ONE level deep (#1314).
///
/// The three names the Agent Skills standard's layout diagram uses (`scripts`,
/// `references`, `assets`) plus `reference` (singular), accepted as a synonym:
/// real skills on disk carry it — the `impeccable` skill holds 49 `.md`
/// documents under `reference/` — and an extra match arm avoids renaming a
/// skill to a spelling Anthropic itself does not keep.
///
/// Defined ONCE, here: the failure #1236 fixed was a second hand-maintained
/// list drifting from the first. [`aux_walk`] is the single walker that
/// [`discover_aux_files`] and [`skill_body_mtime`] both call.
const STANDARD_AUX_SUBDIRS: &[&str] = &["scripts", "references", "reference", "assets"];

/// Is `name` one of the standard skill subdirectories ([`STANDARD_AUX_SUBDIRS`])?
fn is_standard_aux_subdir(name: &str) -> bool {
    STANDARD_AUX_SUBDIRS.contains(&name)
}

/// Every auxiliary document under `dir`, as `(relative name, path)` — the ONE
/// walk, shared by [`discover_aux_files`] (which loads the bodies) and
/// [`skill_body_mtime`] (which watches the mtimes), so the loaded set and the
/// watched set are the same set by construction. #1236 did this for the
/// membership predicate; this does it for the directory walk.
///
/// Rules:
/// - The `.md` files directly in `dir`, plus the `.md` files directly inside
///   ONE level of a standard subdirectory ([`STANDARD_AUX_SUBDIRS`]).
/// - Exactly ONE level: nothing inside a subdirectory of a subdirectory is
///   reached (`references/deep/nested.md` is out). A full walk would descend
///   into `.git/` or a `tools/` tree — `ai-antispam` carries both — and pull
///   objects and histories into the skill body.
/// - Membership is [`is_aux_file_name`], applied unchanged to the FILE NAME.
///   The walk recurses, the predicate does not. So `references/` and
///   `reference/` become readable (84 `.md` documents in the shipped corpus)
///   while `scripts/` and `assets/` are walked but contribute nothing today:
///   no `.md` lives there. A `.py`/`.js` is NOT an aux file by design — an aux
///   body is injected into the system prompt as markdown prose, so a script
///   would arrive as text, not as something runnable.
/// - Any other subdirectory (`reviews/`, `tools/`, `.git/`) is never entered.
/// - The name is the slash-joined RELATIVE path — `editor.md` at the top level,
///   `references/foo.md` one level down — because two subdirectories can hold
///   files of the same name and every consumer (seen-aux, the renderer's
///   lookup, the injection inventory) keys on this name.
/// - Sorted by that name, so the result is a pure function of the directory.
fn aux_walk(dir: &Path) -> Vec<(String, PathBuf)> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };

    let mut found: Vec<(String, PathBuf)> = Vec::new();

    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };

        if path.is_file() {
            // Shared membership rule — the SAME predicate `skill_body_mtime`
            // watches (#1236): dotfiles, non-`.md`, and the three excluded
            // names are all skipped by one definition.
            if is_aux_file_name(name) {
                found.push((name.to_string(), path));
            }
            continue;
        }

        // A directory: descend exactly one level, and only into a standard name.
        if !is_standard_aux_subdir(name) {
            continue;
        }
        let Ok(sub_entries) = std::fs::read_dir(&path) else {
            continue;
        };
        for sub_entry in sub_entries.flatten() {
            let sub_path = sub_entry.path();
            // Files only — no second descent, ever.
            if !sub_path.is_file() {
                continue;
            }
            let Some(sub_name) = sub_path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if is_aux_file_name(sub_name) {
                found.push((format!("{name}/{sub_name}"), sub_path));
            }
        }
    }

    found.sort_by(|a, b| a.0.cmp(&b.0));
    found
}

/// Discover the auxiliary `.md` files of a skill directory — the exact set
/// [`aux_walk`] yields, with their bodies loaded.
///
/// Rules:
/// - Top-level files plus ONE level into `scripts/`, `references/`,
///   `reference/` and `assets/`; no deeper, and no other subdirectory (#1314).
/// - Membership is `is_aux_file_name` — the same predicate `skill_body_mtime`
///   watches, so the loaded set and the watched set agree by construction.
/// - `name` is the slash-joined relative path (`editor.md`, `references/foo.md`).
/// - Sorted by name.
/// - Unreadable files log a warning and are skipped.
pub fn discover_aux_files(dir: &Path) -> Vec<AuxiliaryFile> {
    let mut aux_files = Vec::new();

    for (name, path) in aux_walk(dir) {
        match std::fs::read_to_string(&path) {
            Ok(body) => {
                aux_files.push(AuxiliaryFile {
                    name,
                    body: body.trim().to_string(),
                });
            }
            Err(e) => {
                tracing::warn!(
                    "skills: failed to read auxiliary file '{}' at {}: {e}",
                    name,
                    path.display()
                );
            }
        }
    }

    aux_files
}

/// User skills directory: `<profile>/skills/`.
pub(crate) fn user_skills_dir() -> PathBuf {
    crate::config::opencrabs_home().join("skills")
}

/// Shared skills directory: `~/.agents/skills/` — the cross-client Agent
/// Skills location (#1314).
///
/// Resolved against the REAL home directory (`dirs::home_dir()`, the same
/// idiom [`crate::config::profile::base_opencrabs_dir`] uses for the
/// profile-agnostic `~/.opencrabs/`), NEVER `opencrabs_home()`: the directory
/// must resolve identically under every profile, because the shared tier is
/// what profiles have in common, not a profile's own overlay. A
/// `~/.opencrabs/profiles/<name>/` prefix must never appear in it.
pub(crate) fn shared_skills_dir() -> PathBuf {
    let home = dirs::home_dir().unwrap_or_else(|| PathBuf::from("."));
    home.join(".agents").join("skills")
}

/// Render a skill index as a markdown heading block.
///
/// This is the corpus the section ranker (`brain::section_rank::Ranked`)
/// consumes, and the block the runtime selector ranks every turn (#901). It
/// lives here, beside `load_all_skills`, rather than in `eval::skills_track`,
/// because `crate::eval` is compiled only under `test` or the `eval` feature —
/// a runtime caller there does not build in the shipped feature set.
pub fn index_markdown<'a, I>(entries: I) -> String
where
    I: IntoIterator<Item = (&'a str, &'a str)>,
{
    let mut out = String::new();
    for (slug, description) in entries {
        out.push_str("## ");
        out.push_str(slug);
        out.push('\n');
        out.push_str(description.trim());
        out.push_str("\n\n");
    }
    out
}

/// Load every available skill (built-ins + shared + project + user overlays).
///
/// Resolution order (last writer wins, #1314 D3):
/// 1. Built-in skills shipped with the binary
/// 2. Shared tier from `~/.agents/skills/` — cross-client, resolved against the
///    REAL home directory so every profile sees the same copy
/// 3. Project-specific skills from `<profile>/projects/*/skills/`
/// 4. Repo tier from `<repo>/.agents/skills/` — none here: this zero-arg form
///    has no cwd to walk up from, so it passes no repo roots
/// 5. User profile overlay from `<profile>/skills/`
///
/// Skills with broken frontmatter are skipped with a warning rather than
/// aborting the load.
///
/// This is the thin path-resolving caller: the work lives in
/// [`load_skills_from_scopes`], which takes its scope directories as
/// parameters so tests can drive it against tempdirs instead of the live
/// machine's `~/.opencrabs/skills/`.
pub fn load_all_skills() -> Vec<Skill> {
    load_skills_from_scopes(
        &shared_skills_dir(),
        &crate::services::ProjectService::projects_dir(),
        &user_skills_dir(),
        &[],
    )
}

/// The skills that OPT IN to a Telegram command-menu slot (`user-invocable:
/// true`) — the set the menu builder publishes and the catalog alert counts
/// (#1332).
///
/// Membership changes nothing else about a skill: an undeclared one is still
/// loaded, still resolvable as a slash, and still invoked by the agent from
/// its description. It costs no menu bytes, which is the whole point — see
/// [`Skill::user_invocable`] for why OpenCrabs defaults to not listing.
pub fn menu_skills() -> Vec<Skill> {
    load_all_skills()
        .into_iter()
        .filter(|skill| skill.user_invocable)
        .collect()
}

/// Load every available skill for a session working in `cwd` — the same
/// catalog as [`load_all_skills`] plus the **repo tier** (#1314 step 4): every
/// `<ancestor>/.agents/skills/` between `cwd` and the filesystem root.
///
/// The repo tier is cwd-scoped on purpose. Its roots come from the directory
/// the session is actually running in, so a chat pointed at one repository
/// must never see another repository's skills. A caller that has no cwd to
/// offer (the ACP catalog, a channel command matcher, a TUI list) keeps using
/// [`load_all_skills`].
///
/// The home directory is never a repo root — see [`repo_skills_dirs`].
pub fn load_all_skills_for_cwd(cwd: &Path) -> Vec<Skill> {
    load_skills_from_scopes(
        &shared_skills_dir(),
        &crate::services::ProjectService::projects_dir(),
        &user_skills_dir(),
        &repo_skills_dirs(cwd),
    )
}

/// The repo-tier skill directories governing `cwd`: every
/// `<ancestor>/.agents/skills/` that exists, **nearest ancestor FIRST**.
///
/// Walks `cwd` and its ancestors upward, stopping at the filesystem root. The
/// walk stops BEFORE it would test the user's home directory
/// (`dirs::home_dir()`): home's own `.agents/skills` IS [`shared_skills_dir`],
/// and counting it as a repo scope would load the cross-client tier a second
/// time at a higher precedence — the shared tier shadowing itself. The same
/// exclusion is re-checked on canonical paths, so a symlinked home (or a cwd
/// reached through one) cannot smuggle the shared tier back in.
///
/// A cwd that does not exist, or a tree with no `.agents/skills` anywhere,
/// yields an empty Vec: the missing-tier case, never an error and never a
/// panic.
pub(crate) fn repo_skills_dirs(cwd: &Path) -> Vec<PathBuf> {
    repo_skills_dirs_within(cwd, dirs::home_dir().as_deref(), &shared_skills_dir())
}

/// The walk behind [`repo_skills_dirs`], with the home directory and the
/// shared tier supplied as parameters so tests can drive it against tempdirs.
///
/// `home` is `None` when the platform reports no home directory; in that case
/// nothing can be recognised as the shared tier by path, and the canonical
/// comparison against `shared` still holds.
pub(crate) fn repo_skills_dirs_within(
    cwd: &Path,
    home: Option<&Path>,
    shared: &Path,
) -> Vec<PathBuf> {
    let shared_canon = std::fs::canonicalize(shared).ok();

    let mut dirs: Vec<PathBuf> = Vec::new();
    for ancestor in cwd.ancestors() {
        // A relative path ends its ancestor chain with the empty path; joining
        // onto it would test `.agents/skills` against the process cwd, which
        // is a match nobody asked for.
        if ancestor.as_os_str().is_empty() {
            continue;
        }
        // Never let home's own `.agents/skills` count as a repo scope — it is
        // the shared tier, and nothing above home is a project tree either.
        if home == Some(ancestor) {
            break;
        }
        let candidate = ancestor.join(".agents").join("skills");
        if !candidate.is_dir() {
            continue;
        }
        // Canonical double-check: a candidate that resolves onto the shared
        // tier IS the shared tier (symlinked home, symlinked cwd).
        if let (Ok(canon), Some(shared)) =
            (std::fs::canonicalize(&candidate), shared_canon.as_ref())
            && canon == *shared
        {
            continue;
        }
        dirs.push(candidate);
    }
    dirs
}

/// Merge the built-in table with four on-disk scopes, in precedence order.
///
/// `shared` is the cross-client `~/.agents/skills/`, `projects_dir` holds one
/// `<project>/skills/` tree per project, `user` is `<profile>/skills/`, and
/// `repo_roots` are the repo-tier `<repo>/.agents/skills/` directories a cwd
/// yielded (see [`repo_skills_dirs`]), nearest first. A scope directory that
/// does not exist contributes nothing — every read is a `read_dir` whose
/// failure is simply the empty case, so a missing shared or repo directory
/// behaves exactly like an empty one (#1314 step 3 ships verified EMPTY).
pub(crate) fn load_skills_from_scopes(
    shared: &Path,
    projects_dir: &Path,
    user: &Path,
    repo_roots: &[PathBuf],
) -> Vec<Skill> {
    // Shadow map: one entry per bare name for the tiers that DO shadow each
    // other by name (built-in, shared, project, user). Last writer wins, which
    // is the D3 precedence order the loader has always had.
    let mut by_name: BTreeMap<String, Skill> = BTreeMap::new();
    // Repo tier: identity-keyed, because two checked-out repositories are
    // PEERS, not a precedence relation (#1314 step 5). Keying these by bare
    // name — as the pre-step-5 loader did — let the far repo's copy be
    // silently destroyed by the near one, and an eleven-name collision count
    // was measured on the real box. Both copies survive here, appended in the
    // order `repo_roots` hands over (nearest first), so [`find_in`] takes the
    // nearest as the bare-slug answer and `<repo-dir-name>/<slug>` reaches
    // the far one.
    let mut repo_entries: Vec<Skill> = Vec::new();

    // 1. Built-ins
    for (name, raw) in BUILTIN_SKILLS {
        match Skill::parse(name, raw, SkillSource::Builtin) {
            Ok(skill) => {
                by_name.insert(skill.name.clone(), skill);
            }
            Err(e) => {
                tracing::error!("skills: built-in '{name}' failed to parse: {e}");
            }
        }
    }

    // 2. Shared tier: ~/.agents/skills/<name>/SKILL.md — above built-ins, below
    //    every profile-owned scope, so a profile can always shadow a shared
    //    skill and a shared skill can never be shadowed by a built-in.
    for skill in load_scope_dir(shared, SkillSource::Shared, "shared") {
        by_name.insert(skill.name.clone(), skill);
    }

    // 3. Project-specific skills: <profile>/projects/*/skills/<name>/SKILL.md
    if let Ok(projects) = std::fs::read_dir(projects_dir) {
        for project_entry in projects.flatten() {
            let skills_dir = project_entry.path().join("skills");
            if !skills_dir.is_dir() {
                continue;
            }
            for skill in load_scope_dir(&skills_dir, SkillSource::User, "project") {
                by_name.insert(skill.name.clone(), skill);
            }
        }
    }

    // 4. Repo tier: <repo>/.agents/skills/<name>/SKILL.md, walked in the order
    //    `repo_roots` hands over — NEAREST ancestor FIRST (#1314 step 4). The
    //    order is what makes a bare slug pick the repository governing the
    //    session: [`find_in`] takes the first repo candidate, and a farther
    //    copy of the same name is reached by its qualified address instead.
    //
    //    The tier sits above the project tier and BELOW the user profile
    //    overlay: a repo must never shadow the operator's own profile overlay —
    //    that hole is closed by the trust gate in step 6, and the load
    //    precedence here must not pre-empt it by letting a checked-out
    //    repository outrank the profile the operator owns.
    //
    //    A repo skill drops every lower-tier copy of its name from `by_name`
    //    (repo outranks built-in/shared/project) but NOT a sibling repo's copy:
    //    two checkouts are peers, so that one stays in `repo_entries`.
    for repo_root in repo_roots {
        for skill in load_scope_dir(repo_root, SkillSource::Repo, "repo") {
            by_name.remove(&skill.name);
            // Same canonical dir loads only once even if the walk yielded the
            // directory twice; a distinct repo dir is a distinct identity and
            // is appended beside its peer.
            if !repo_entries.iter().any(|s| s.origin == skill.origin) {
                repo_entries.push(skill);
            }
        }
    }

    // 5. User profile overlay: <profile>/skills/<name>/SKILL.md
    //    Highest precedence, so it shadows BOTH the name-keyed tiers and any
    //    repo copy of the same name (#1314 D3: user > repo).
    for skill in load_scope_dir(user, SkillSource::User, "user") {
        repo_entries.retain(|r| r.name != skill.name);
        by_name.insert(skill.name.clone(), skill);
    }

    by_name.into_values().chain(repo_entries).collect()
}

/// Read one skill scope: every `<dir>/<name>/SKILL.md`, returned with `source`
/// and its [`Skill::origin`] set. `tier` names the scope in the warn/error text
/// only. The caller decides the merge key: the name-shadowed tiers insert by
/// bare name, the repo tier keeps every distinct origin (#1314 step 5).
///
/// The ONE per-directory loop: the shared, project and user tiers all walk this
/// shape so they cannot drift in what they accept, how they read, or what they
/// do with a broken file. A missing or unreadable scope directory is the empty
/// case, never an error. A malformed skill is skipped with a `tracing::warn!`
/// and the rest of the scope still loads — a cross-client directory is read by
/// other harnesses too, so one bad `SKILL.md` there must not brick the catalog.
fn load_scope_dir(scope_dir: &Path, source: SkillSource, tier: &str) -> Vec<Skill> {
    let mut loaded: Vec<Skill> = Vec::new();
    let Ok(entries) = std::fs::read_dir(scope_dir) else {
        return loaded;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let skill_path = path.join("SKILL.md");
        if !skill_path.exists() {
            continue;
        }
        let raw = match std::fs::read_to_string(&skill_path) {
            Ok(s) => s,
            Err(e) => {
                tracing::warn!(
                    "skills: failed to read {tier} skill '{name}' at {}: {e}",
                    skill_path.display()
                );
                continue;
            }
        };
        match Skill::parse(name, &raw, source) {
            Ok(mut skill) => {
                skill.auxiliary_files = discover_aux_files(&path);
                // Both identity halves are recorded here, in the ONE place a
                // skill is read off disk: the directory it lives in and the
                // name its frontmatter declares. They disagree for four real
                // skills on the box (`ai-antispam` → `ai-antispam-factory`,
                // …), and the pre-step-5 loader kept only the frontmatter
                // spelling while `resolve_skill_dir` searched the directory
                // spelling — two legs that could not resolve the same slug
                // (#1314 step 5).
                skill.dir_name = name.to_string();
                skill.origin = path;
                loaded.push(skill);
            }
            Err(e) => {
                tracing::warn!("skills: {tier} skill '{name}' has bad frontmatter: {e}");
            }
        }
    }
    loaded
}

impl Skill {
    /// Is this skill the one `key` selects?
    ///
    /// `key` is an ACTIVATION KEY off the session's active set, not a display
    /// name (#1314 step 5): it may be a bare slug, the directory spelling, or
    /// a qualified `<repo-dir-name>/<slug>`. The skill gate asked
    /// `active.contains(&skill.name)`, so a session that activated
    /// `miidas-template/docx` was told the body was absent and blocked the tool
    /// call — a gate that refuses a skill the operator has already loaded.
    pub fn selected_by(&self, key: &str) -> bool {
        let key = normalize_skill_slug(key);
        self.answers_to(&key) || self.qualified_name().as_deref() == Some(key.as_str())
    }

    /// Does this skill answer to `slug`?
    ///
    /// Both halves of its identity answer: the frontmatter `name` it is listed
    /// under, and the directory name it was found in (#1314 step 5). They
    /// disagree for four real skills — `ai-antispam` → `ai-antispam-factory`,
    /// `kostja94-marketing-skills` → `marketing-seo-skills`, `miidas` →
    /// `miidas-factory`, `inferhub` → `inferhub-watch-hq` — and before this
    /// method the catalogue could only be reached by the frontmatter spelling
    /// while [`resolve_skill_dir`] could only be reached by the directory
    /// spelling. A slug that misses here would be a slash the user typed from
    /// the directory tree that resolved to nothing.
    pub fn answers_to(&self, slug: &str) -> bool {
        self.name == slug || self.dir_name == slug
    }

    /// The qualified address of this copy: `<repo-dir-name>/<slug>` (#1314
    /// step 5). This is how the far copy of a name two repositories both
    /// carry is named — a bare slug can only ever pick the nearest one, so
    /// without a qualified form the second copy would be present in the
    /// catalog and unreachable.
    pub fn qualified_name(&self) -> Option<String> {
        self.qualified_name_of(&self.name)
    }

    /// The same address for an ARBITRARY slug spelling (#1318).
    ///
    /// The directory spelling needs a qualified form too: `read_file` marks
    /// the skill registries on the DIRECTORY name, so a repo copy read off
    /// disk must be able to record the key its own gate will look for.
    pub fn qualified_name_of(&self, slug: &str) -> Option<String> {
        // Only a repo copy has a repository to qualify it by: the origin is
        // `<repo>/.agents/skills/<dir>`, so the repo directory is three
        // parents up. A shared/profile copy is owned by no checkout and has
        // no second copy to disambiguate from, so it has no qualified form.
        if self.source != SkillSource::Repo {
            return None;
        }
        let repo_dir = self.origin.parent()?.parent()?.parent()?.file_name()?;
        Some(format!("{}/{slug}", repo_dir.to_string_lossy()))
    }

    /// The keys this copy is recorded under in the session skill registries
    /// (#1318).
    ///
    /// A REPO copy is keyed by its qualified address and nothing else: two
    /// checkouts shipping the same skill name are two skills, so a bare key
    /// would let seeing repo A's copy satisfy repo B's glob — the defect this
    /// keying closes. Every other tier is name-shadowed (exactly one copy
    /// exists), so its key stays bare, with the directory spelling beside the
    /// frontmatter one because the two writers disagree (`load_brain_file`
    /// marks `name`, `read_file` marks `dir_name`) for four real skills.
    pub fn registry_keys(&self) -> Vec<String> {
        let mut keys: Vec<String> = Vec::new();
        if self.source == SkillSource::Repo {
            for slug in [self.name.clone(), self.dir_name.clone()] {
                if let Some(qualified) = self.qualified_name_of(&slug)
                    && !keys.contains(&qualified)
                {
                    keys.push(qualified);
                }
            }
            return keys;
        }
        keys.push(self.name.clone());
        if self.dir_name != self.name {
            keys.push(self.dir_name.clone());
        }
        keys
    }

    /// The ONE key this copy is written under — the first of
    /// [`Self::registry_keys`], and what the gate names in a refusal so the
    /// retry arms the same key the next check reads.
    pub fn registry_key(&self) -> String {
        self.registry_keys()
            .into_iter()
            .next()
            .unwrap_or_else(|| self.name.clone())
    }
}

/// The catalog lookup: a bare slug or a qualified `<repo-dir-name>/<slug>`.
///
/// Bare resolution keeps the D3 precedence the loader already encodes — the
/// name-shadowed tiers and the repo copies arrive in precedence order, so the
/// FIRST match is the winner (user > repo > project > shared > built-in).
/// Among repo candidates the loader appends nearest-FIRST (the `repo_roots`
/// order), so a bare slug picks the repository governing the session and a
/// farther copy is reachable only by its qualified name.
///
/// A qualified slug is matched against [`Skill::qualified_name`] exactly, so
/// `miidas-template/docx` selects that repository's `docx` and nothing else.
pub fn find_in<'a>(skills: &'a [Skill], slug: &str) -> Option<&'a Skill> {
    let slug = normalize_skill_slug(slug);
    if let Some(qualified) = skills
        .iter()
        .find(|s| s.qualified_name().as_deref() == Some(slug.as_str()))
    {
        return Some(qualified);
    }
    // A name-shadowed tier (built-in, shared, project, user) holds exactly one
    // entry per name, and it outranks every repo copy — the loader drops the
    // lower tier's copy as it goes.
    if let Some(shadowed) = skills
        .iter()
        .find(|s| s.source != SkillSource::Repo && s.answers_to(&slug))
    {
        return Some(shadowed);
    }
    // Among repo copies the loader appends nearest-FIRST, so a bare slug picks
    // the repository governing the session and a farther copy must be reached
    // by its qualified address.
    skills
        .iter()
        .find(|s| s.source == SkillSource::Repo && s.answers_to(&slug))
}

/// Look up a single skill by slug, applying the same resolution rules as
/// `load_all_skills` (user overlay wins). Accepts the frontmatter name or the
/// directory name (#1314 step 5).
pub fn resolve_skill(name: &str) -> Option<Skill> {
    let skills = load_all_skills();
    find_in(&skills, name).cloned()
}

/// Locate the on-disk directory for a skill (#1236).
/// Precedence mirrors [`load_all_skills`]: user profile overlay, then project
/// overlay, then the shared tier (`~/.agents/skills/`). Built-in skills return
/// `None` (they are compiled into the binary).
///
/// The two lookup legs are the single source of truth for skill resolution:
/// [`resolve_skill_path`] and [`skill_body_mtime`] both build on this, so a
/// skill file and its sibling auxiliary documents can never resolve to
/// different trees.
///
/// The shared leg (#1314) is what keeps this function in agreement with a
/// loader that now reads the shared tier: without it, a shared skill would
/// report "compiled in, no file on disk" from the glob gate and would never be
/// watched by [`skill_body_mtime`].
pub fn resolve_skill_dir(slug: &str) -> Option<PathBuf> {
    let slug = normalize_skill_slug(slug);

    // 1. User profile overlay: <profile>/skills/<name>/
    if let Some(dir) = skill_dir_in_scope(&user_skills_dir(), &slug) {
        return Some(dir);
    }

    // 2. Project-specific skills: <profile>/projects/*/skills/<name>/
    let projects_dir = crate::services::ProjectService::projects_dir();
    if let Ok(projects) = std::fs::read_dir(&projects_dir) {
        for project_entry in projects.flatten() {
            if let Some(dir) = skill_dir_in_scope(&project_entry.path().join("skills"), &slug) {
                return Some(dir);
            }
        }
    }

    // 3. Shared tier: ~/.agents/skills/<name>/ — last, so both profile-owned
    //    scopes shadow it exactly as they shadow a built-in.
    skill_dir_in_scope(&shared_skills_dir(), &slug)
}

/// The directory of the skill a slug names inside ONE scope directory, or
/// `None` when that scope has no such skill.
///
/// Two spellings are accepted, and this is the leg that used to disagree with
/// the loader (#1314 step 5): a directory-name match is tried first, then a
/// frontmatter-name match over the scope's other directories. The loader keys
/// the catalog by frontmatter `name`, so a skill whose directory is spelled
/// `ai-antispam` while its frontmatter says `ai-antispam-factory` was
/// reachable from the catalog by ONE spelling and from this function by the
/// OTHER — a slash typed from the file tree resolved to the catalog entry
/// whose on-disk path then did not exist. The two legs now share one
/// acceptance rule, [`Skill::answers_to`], so both spellings resolve on both.
///
/// The directory-name check comes first so the common case (they agree) costs
/// one `is_file` and no frontmatter read; the scan only ever runs on a miss.
pub(crate) fn skill_dir_in_scope(scope: &Path, slug: &str) -> Option<PathBuf> {
    let direct = scope.join(slug);
    if direct.join("SKILL.md").is_file() {
        return Some(direct);
    }
    let entries = std::fs::read_dir(scope).ok()?;
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let skill_path = path.join("SKILL.md");
        let Ok(raw) = std::fs::read_to_string(&skill_path) else {
            continue;
        };
        let Some(dir_name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        // Parsing is the SAME parser the catalog uses, so a skill this leg
        // accepts is a skill that leg can list too — never a silhouette.
        if let Ok(skill) = Skill::parse(dir_name, &raw, SkillSource::User)
            && skill.answers_to(slug)
        {
            return Some(path);
        }
    }
    None
}

/// Locate the on-disk file path for a skill (#210).
/// Precedence matches [`resolve_skill_dir`]: user overlay, project overlay,
/// shared tier. Built-in skills return `None` (they are compiled in).
pub fn resolve_skill_path(slug: &str) -> Option<PathBuf> {
    resolve_skill_dir(slug).map(|dir| dir.join("SKILL.md"))
}

/// Newest `mtime` (unix epoch seconds) across a skill's WHOLE on-disk body
/// (#1236): `SKILL.md` plus every document [`discover_aux_files`] would load —
/// the top-level `.md` files and the one-level walk into the standard
/// subdirectories ([`STANDARD_AUX_SUBDIRS`]), as decided by the shared
/// [`is_aux_file_name`] predicate.
///
/// Watching only `SKILL.md` made `editor.md`, `fleet-directives.md`, every
/// `reference-*.md` and the rest invisible to the turn-start drift hint — 20 of
/// the 21 top-level `.md` files in the `opencrabs-dev` skill produced no notice.
/// The two legs agree by construction: one predicate, one walker ([`aux_walk`]),
/// two callers. #1314 recursed the walk into `scripts/`, `references/`,
/// `reference/` and `assets/`; both legs moved together, or the drift hint
/// would have gone blind to exactly the files the aux API now serves.
///
/// Every other subdirectory (`reviews/`, `tools/`, `.git/`), plus anything
/// below the one-level bound, `README.md`, `CHANGELOG.md` and dotfiles are
/// excluded, so a write to any of them does not move the watched value.
/// Returns `None` for built-in or missing skills.
pub fn skill_body_mtime(slug: &str) -> Option<u64> {
    let dir = resolve_skill_dir(slug)?;

    let mut newest: Option<u64> = file_mtime_secs(&dir.join("SKILL.md"));

    for (_name, path) in aux_walk(&dir) {
        // `Option<u64>` orders `None` below every `Some`, so this keeps the
        // newest readable timestamp and leaves the value untouched on error.
        newest = newest.max(file_mtime_secs(&path));
    }

    newest
}

/// `mtime` of `path` as whole unix epoch seconds, or `None` if unreadable.
fn file_mtime_secs(path: &Path) -> Option<u64> {
    let metadata = std::fs::metadata(path).ok()?;
    let modified = metadata.modified().ok()?;
    let duration = modified.duration_since(std::time::UNIX_EPOCH).ok()?;
    Some(duration.as_secs())
}

/// Parse a skill specification into its parent skill slug and optional
/// auxiliary file name (e.g. `opencrabs-dev/editor.md` -> (`"opencrabs-dev"`, `Some("editor.md")`)).
///
/// Handles leading slash on the slug (`/foo` or `/foo/bar.md`), trims whitespace,
/// and normalizes the slug with [`normalize_skill_slug`].
///
/// The cases are pinned by `test_parse_skill_spec` in
/// `src/tests/compaction_manifest_tests.rs`.
pub fn parse_skill_spec(raw: &str) -> (String, Option<String>) {
    let trimmed = raw.trim();
    let without_leading_slash = trimmed.strip_prefix('/').unwrap_or(trimmed);
    if let Some((slug, file)) = without_leading_slash.split_once('/') {
        let clean_slug = normalize_skill_slug(slug);
        let clean_file = file.trim();
        if clean_file.is_empty() {
            (clean_slug, None)
        } else {
            (clean_slug, Some(clean_file.to_string()))
        }
    } else {
        (normalize_skill_slug(without_leading_slash), None)
    }
}

/// Canonicalise a skill reference to its bare slug (#179).
///
/// The leading `/` is the **invocation sigil** — a presentation prefix on the
/// slash-command surface only, never part of a skill's identity. A skill is
/// identified by [`Skill::name`] (the Agent Skills standard's `name` field,
/// which forbids a slash); `slash_name` is *derived* from it for display.
///
/// Every ingestion boundary normalises through here, so the in-memory
/// `active_skills` set and the `session_seen_skills` table stay single-keyed.
/// Before this existed the slash-command path wrote `/foo` while the manifest
/// and brain-file paths wrote `foo` — the same skill under two keys, so a
/// discard of one form left the other behind.
///
/// Deliberately minimal: trim, then strip **at most one** leading slash. No
/// lowercasing — slugs are already lowercase by the standard, and folding case
/// would silently merge two distinct skills.
///
/// The cases are pinned by `src/tests/compaction_skill_slug_test.rs`.
pub fn normalize_skill_slug(raw: &str) -> String {
    let trimmed = raw.trim();
    trimmed.strip_prefix('/').unwrap_or(trimmed).to_string()
}

/// #406: the line count above which a loaded skill body is called out in the
/// injected prompt as degrading focus and compaction frequency.
///
/// A LINE count — never bytes or tokens. The unit is named in the constant so
/// it cannot drift into a different unit later; the sibling trap is on record
/// (a 32 000-**token** provider limit encoded as 32 000 **characters**).
pub const SKILL_LINE_WARN_THRESHOLD: usize = 500;

/// #406: the size warning for one injected section, or `None` when the body is
/// within [`SKILL_LINE_WARN_THRESHOLD`].
///
/// Warn, never gate: an oversized skill still loads — the operator must be able
/// to reach for a large skill deliberately. The warning is returned as text so
/// the caller places it INSIDE the injected section, where it survives
/// compaction and the model reads it, not merely a log the model never sees.
fn skill_size_warning(label: &str, body: &str) -> Option<String> {
    let threshold = SKILL_LINE_WARN_THRESHOLD;
    let lines = body.lines().count();
    if lines <= threshold {
        return None;
    }
    Some(format!(
        "⚠️ SKILL SIZE WARNING — {label} is {lines} lines (threshold {threshold}).\n\
         Large skills hurt agent focus and make context compaction more frequent.\n\
         Consider splitting this skill before loading it."
    ))
}

/// #1254: the token ceiling on ONE auxiliary document's contribution to the
/// system-prompt re-injection.
///
/// 4 000 tokens is 1/8 of the 30 000-token retained-set budget at a 200 000
/// token window (`RETAINED_SET_BUDGET_RATIO = 0.15`). The render path caps each
/// auxiliary body at this many tokens, truncated on a line boundary with an
/// elision marker that names the file, the retained range and the total, so the
/// model can `read_file` the remainder with an offset instead of assuming it
/// saw everything.
///
/// The registered set is NOT changed by this cap: the whole-file read path and
/// the shed order still see the full body. The cap bounds the RENDER, which is
/// already a pure function of the set, so it costs no prefix-cache miss.
pub const AUX_BODY_MAX_TOKENS: usize = 4_000;

/// The largest number of leading lines of `body` whose token count fits within
/// `max_tokens`, never exceeding the body's own line count.
///
/// Truncation is on a LINE boundary so the retained text is a prefix of whole
/// lines the model can resume from with `read_file(start_line=kept)`.
fn aux_lines_within_tokens(body: &str, max_tokens: usize) -> usize {
    let lines: Vec<&str> = body.lines().collect();
    let total = lines.len();
    if total == 0 || max_tokens == 0 {
        return 0;
    }
    if crate::brain::tokenizer::count_tokens(body) <= max_tokens {
        return total;
    }
    let mut lo = 0usize;
    let mut hi = total;
    while lo < hi {
        let mid = lo + (hi - lo).div_ceil(2);
        let prefix = lines[..mid].join("\n");
        if crate::brain::tokenizer::count_tokens(&prefix) <= max_tokens {
            lo = mid;
        } else {
            hi = mid - 1;
        }
    }
    lo
}

/// The explicit elision marker for a truncated auxiliary body.
///
/// Names the file, the retained range and the total, and gives the exact
/// 0-indexed `start_line` a `read_file` call needs to fetch the remainder.
fn aux_elision_marker(file: &str, kept: usize, total: usize, reason: &str) -> String {
    let remaining = total.saturating_sub(kept);
    let retained = if kept == 0 {
        format!("no lines of {total} retained")
    } else {
        format!("retained lines 1-{kept} of {total}")
    };
    format!(
        "[auxiliary elided: {file} — {retained} ({reason}); read the remainder with \
         read_file(start_line={kept}, line_count={remaining}) — start_line is 0-indexed]"
    )
}

/// The one-line index entry rendered when the aggregate auxiliary budget is
/// exhausted: the file is NAMED rather than silently vanishing.
fn aux_elided_index_entry(name: &str, lines: usize) -> String {
    format!("\n\n--- Active Auxiliary (elided): {name}, {lines} lines ---")
}

/// Render one auxiliary entry: its header, `kept` leading lines of its body
/// (all of them when `kept == total`), the elision marker when truncated, and
/// the #406 size warning — which is kept as-is (a signal, not the mechanism).
fn render_aux_entry(
    aux: &AuxiliaryFile,
    kept: usize,
    total: usize,
    reason: Option<&str>,
) -> String {
    let mut out = format!("\n\n--- Active Auxiliary: {} ---\n", aux.name);
    if kept >= total {
        out.push_str(&aux.body);
    } else {
        let lines: Vec<&str> = aux.body.lines().collect();
        out.push_str(&lines[..kept.min(lines.len())].join("\n"));
        out.push_str("\n\n");
        out.push_str(&aux_elision_marker(
            &aux.name,
            kept,
            total,
            reason.unwrap_or("render cap"),
        ));
    }
    if let Some(warning) = skill_size_warning(&aux.name, &aux.body) {
        out.push_str("\n\n");
        out.push_str(&warning);
    }
    out
}

/// #947: what one injection pass actually put into the system prompt.
///
/// The section's SIZE and its COVERAGE are carried out of the renderer
/// instead of being re-derived by the caller. The matching rule
/// (`active_skills.contains(&skill.name)`) lives in exactly one place, so a
/// log line built from a second copy of it cannot silently disagree with what
/// was rendered — and a disagreement of that shape is the failure class this
/// issue is about.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct SkillInjection {
    /// The rendered system-brain fragment; empty when nothing resolved.
    pub section: String,
    /// Sorted slugs whose bodies ARE in `section`.
    pub injected: Vec<String>,
    /// Sorted active slugs that resolved to no skill — the phantom class of
    /// #856. State says "active", the renderer has no body to inject, and
    /// before this existed nothing observable said so.
    pub unresolved: Vec<String>,
}

/// Render the system-brain fragment that re-injects the bodies of a session's
/// active skills, so a skill survives compaction (#219), together with what
/// the pass actually covered.
///
/// #179: the match is on the IDENTITY field [`Skill::name`] — the canonical
/// bare slug — never on [`Skill::slash_name`], which carries the invocation
/// sigil. The compaction manifest and every non-slash-command ingestion path
/// key the active set by bare slug, so matching on `slash_name` silently
/// injected NOTHING for a skill registered in the documented `- <skill-slug>`
/// form: the manifest said "active", the matcher disagreed, and the failure
/// was invisible. Extracted from the tool loop so that exact failure mode is
/// directly testable.
///
/// #1254: the AUXILIARY re-injection is BOUNDED here, at render time:
/// - per file: an auxiliary body contributes at most [`AUX_BODY_MAX_TOKENS`]
///   tokens, truncated on a line boundary with an explicit elision marker;
/// - aggregate: the whole auxiliary block contributes at most
///   `configured_retained_set_budget_tokens(max_tokens)` minus the cost of the
///   whole-skill bodies, floored at zero. Once exhausted, remaining files
///   render as a one-line index entry rather than vanishing.
///
/// The outcome depends only on `(active set, aux set, max_tokens)`: active
/// skills and each skill's auxiliary list are sorted before rendering, so
/// `HashMap` iteration order cannot decide which file gets the last token.
pub fn active_skill_injection(
    active_skills: &std::collections::HashSet<String>,
    skills: &[Skill],
    seen_aux: &std::collections::HashMap<String, Vec<String>>,
    max_tokens: usize,
) -> SkillInjection {
    let budget = configured_retained_set_budget_tokens(max_tokens);
    active_skill_injection_with_budget(active_skills, skills, seen_aux, budget)
}

/// The bounded render against an EXPLICIT retained-set budget, in tokens.
///
/// Split out so the cap is directly testable without depending on the
/// operator's `[agent] injection_budget_ratio`: the production entry point
/// [`active_skill_injection`] derives this number from `max_tokens`, and this
/// function is the same renderer with the derivation supplied by the caller.
///
/// The budget is the WHOLE retained set (whole-skill bodies plus the auxiliary
/// block), not an auxiliary-only allowance: the skill bodies are charged first
/// and the auxiliary block spends what is left, which is what makes the two
/// shares of one envelope rather than two independent caps.
pub fn active_skill_injection_with_budget(
    active_skills: &std::collections::HashSet<String>,
    skills: &[Skill],
    seen_aux: &std::collections::HashMap<String, Vec<String>>,
    budget_tokens: usize,
) -> SkillInjection {
    render_skill_injection(active_skills, skills, seen_aux, Some(budget_tokens))
}

/// The shared renderer. `aux_budget` is `None` for the UNBOUNDED measurement
/// the shed order reads (it must see the registered set's true cost), and
/// `Some(tokens)` for the bounded request-path render.
fn render_skill_injection(
    active_skills: &std::collections::HashSet<String>,
    skills: &[Skill],
    seen_aux: &std::collections::HashMap<String, Vec<String>>,
    aux_budget: Option<usize>,
) -> SkillInjection {
    // Render order is sorted by canonical slug, so the section is a pure
    // function of the active SET rather than of the caller's slice order.
    //
    // The selection RESOLVES each active key to ONE skill (#1314 step 5), not
    // `active.contains(&skill.name)`: the catalog now legitimately holds two
    // copies of a name when two repositories both ship it, and a name-keyed
    // filter would inject BOTH bodies for one activation. `find_in` picks the
    // single winner, and a qualified key (`<repo-dir-name>/<slug>`) picks
    // exactly the far copy.
    let mut active_skills_sorted: Vec<&Skill> = Vec::new();
    for slug in active_skills {
        if let Some(skill) = find_in(skills, slug)
            && !active_skills_sorted
                .iter()
                .any(|s| s.origin == skill.origin && s.name == skill.name)
        {
            active_skills_sorted.push(skill);
        }
    }
    active_skills_sorted.sort_by(|a, b| {
        a.name
            .cmp(&b.name)
            .then_with(|| a.qualified_name().cmp(&b.qualified_name()))
    });

    let mut injected: Vec<String> = Vec::new();
    let mut skill_only = String::new();
    for skill in &active_skills_sorted {
        injected.push(skill.name.clone());
        // `prompt_body()` now carries BOTH the review-gate reminder for
        // flagged skills AND the #406 size warning: #520 moved the warning
        // onto the method so every injection path inherits it. Emitting it
        // again here would double it on this path.
        let body = skill.prompt_body();
        skill_only.push_str(&format!(
            "\n\n--- Active Skill: {} ---\n{}",
            skill.slash_name, body
        ));
    }

    // Each skill's auxiliary list is sorted (and deduplicated) before the
    // aggregate cap is applied, so the outcome does not depend on `HashMap`
    // iteration order or on the order `mark_aux_seen` happened to record.
    let mut aux_lists: Vec<Vec<&AuxiliaryFile>> = Vec::new();
    for skill in active_skills_sorted.iter().copied() {
        let mut files: Vec<&String> = seen_aux
            .get(&skill.name)
            .map(|files| files.iter().collect())
            .unwrap_or_default();
        files.sort();
        files.dedup();
        let entries: Vec<&AuxiliaryFile> = files
            .into_iter()
            .filter_map(|file_name| skill.auxiliary_files.iter().find(|a| &a.name == file_name))
            .collect();
        aux_lists.push(entries);
    }

    let mut section = skill_only;

    // #1254: the one-line index entries an exhausted budget leaves behind are
    // PAID FOR UP FRONT. Without this reservation the bound would be soft by
    // exactly the cost of the entries that replace the elided bodies — a file
    // that could not be afforded would push the section over the very budget
    // that refused it. Naming a file is the irreducible cost of never going
    // silent, so it is charged before any body competes for the remainder.
    // `None` for the measurement pass: it renders verbatim and has no budget
    // to reserve against, so it must not pay for the count either.
    let index_reserve: usize = aux_budget
        .map(|_| {
            aux_lists
                .iter()
                .flatten()
                .map(|aux| {
                    crate::brain::tokenizer::count_tokens(&aux_elided_index_entry(
                        &aux.name,
                        aux.body.lines().count(),
                    ))
                })
                .sum()
        })
        .unwrap_or(0);

    // Remaining aggregate budget for the auxiliary block, measured from the
    // ACTUAL section bytes so the bound is a measured bound, not a sum of
    // estimates. `None` means the unbounded measurement pass.
    let mut remaining: Option<usize> = aux_budget.map(|budget| {
        budget
            .saturating_sub(index_reserve)
            .saturating_sub(crate::brain::tokenizer::count_tokens(&section))
    });

    for auxes in &aux_lists {
        for aux in auxes.iter().copied() {
            let total = aux.body.lines().count();
            let Some(budget) = aux_budget else {
                // Measurement pass: render verbatim (pre-#1254 shape).
                section.push_str(&render_aux_entry(aux, total, total, None));
                continue;
            };
            // What the BODIES may spend: the configured budget less the
            // already-committed index reserve.
            let body_budget = budget.saturating_sub(index_reserve);
            let rem = remaining.unwrap_or(0);
            if rem == 0 {
                // Exhausted: a one-line index entry, never silence. Already
                // paid for out of `index_reserve`.
                section.push_str(&aux_elided_index_entry(&aux.name, total));
                // Re-measure rather than trust the reserve arithmetic: the
                // section is what is actually charged, so it is what decides
                // how much the next file may spend.
                remaining = Some(
                    body_budget.saturating_sub(crate::brain::tokenizer::count_tokens(&section)),
                );
                continue;
            }
            // Per-file cap first, bounded by what the aggregate budget has left.
            let per_file_cap = AUX_BODY_MAX_TOKENS.min(rem);
            let kept_by_cap = aux_lines_within_tokens(&aux.body, per_file_cap);
            // Why a truncation happened: the tighter of the two bounds.
            let reason_for = |kept: usize| -> Option<String> {
                if kept >= total {
                    return None;
                }
                if kept == kept_by_cap && per_file_cap == AUX_BODY_MAX_TOKENS {
                    Some(format!("per-file cap {AUX_BODY_MAX_TOKENS} tokens"))
                } else {
                    Some(format!("aggregate retained-set budget {budget} tokens"))
                }
            };

            let reason = reason_for(kept_by_cap);
            let candidate = render_aux_entry(aux, kept_by_cap, total, reason.as_deref());
            let trial = format!("{section}{candidate}");
            let trial_tokens = crate::brain::tokenizer::count_tokens(&trial);
            if trial_tokens <= body_budget {
                section = trial;
                remaining = Some(body_budget.saturating_sub(trial_tokens));
                continue;
            }

            // The aggregate budget cannot pay for the per-file-capped entry.
            // Binary-search the largest line prefix whose ENTIRE entry (header
            // + body + marker + warning) fits in the budget.
            let mut lo = 0usize;
            let mut hi = kept_by_cap;
            let mut best: Option<(String, usize)> = None;
            while lo <= hi {
                let mid = lo.midpoint(hi);
                let mid_reason = reason_for(mid);
                let entry = render_aux_entry(aux, mid, total, mid_reason.as_deref());
                let trial = format!("{section}{entry}");
                let tokens = crate::brain::tokenizer::count_tokens(&trial);
                if tokens <= body_budget {
                    best = Some((trial, tokens));
                    lo = mid + 1;
                } else if mid == 0 {
                    break;
                } else {
                    hi = mid - 1;
                }
            }
            match best {
                Some((trial, tokens)) => {
                    section = trial;
                    remaining = Some(body_budget.saturating_sub(tokens));
                }
                None => {
                    // Not even a zero-line entry fits: name it in the index,
                    // which `index_reserve` has already paid for.
                    section.push_str(&aux_elided_index_entry(&aux.name, total));
                    remaining = Some(0);
                }
            }
        }
    }

    injected.sort();
    // A slug is unresolved when it resolves to NO skill — asked of the
    // resolver, not of `injected`, because a qualified key (or a directory
    // spelling) resolves to a skill whose `name` is spelled differently
    // (#1314 step 5). Comparing spellings would manufacture phantoms.
    let mut unresolved: Vec<String> = active_skills
        .iter()
        .filter(|slug| find_in(skills, slug.as_str()).is_none())
        .cloned()
        .collect();
    unresolved.sort();
    SkillInjection {
        section,
        injected,
        unresolved,
    }
}

/// The rendered section alone — the shape every pre-#947 caller wants.
///
/// Kept as a wrapper rather than a second implementation: the matching rule
/// must not be duplicated, because a caller that re-derived it could disagree
/// with the renderer while looking correct.
pub fn active_skill_bodies(
    active_skills: &std::collections::HashSet<String>,
    skills: &[Skill],
    seen_aux: &std::collections::HashMap<String, Vec<String>>,
    max_tokens: usize,
) -> String {
    active_skill_injection(active_skills, skills, seen_aux, max_tokens).section
}

/// #438 A6: the share of the model's window the RETAINED set (`active_skills`
/// plus the auxiliary documents they carry) is allowed to occupy after a
/// compaction.
///
/// Stated as a RATIO, never as a flat token count: a flat number is wrong on
/// every window, which is the char/token unit trap one level up. The compactor
/// prompt (A6) and the mechanical enforcement (A5) both read this constant, so
/// the number the model is given and the number the harness enforces are the
/// same number.
///
/// #1106: this is now the ONLY skill budget. It used to have a sibling — a 5 %
/// cap on what a compaction may persist, against this 15 % cap on what a single
/// request carries. The per-turn cap is gone (a check at the start of every
/// turn is a prefix-cache bust), so the distinction it drew no longer exists:
/// the set is frozen between compactions and measured only at the compaction,
/// where one number says everything. 15 % of a 200 000-token window is 30 000
/// tokens.
pub const RETAINED_SET_BUDGET_RATIO: f64 = 0.15;

/// The token budget the retained set must fit at a GIVEN ratio, derived from
/// the window. Pure arithmetic — no config, no IO — so the derivation is
/// directly testable and a test never depends on the operator's config.toml.
pub fn retained_set_budget_tokens_for(max_tokens: usize, ratio: f64) -> usize {
    ((max_tokens as f64) * ratio).round() as usize
}

/// The token budget at the SHIPPED ratio ([`RETAINED_SET_BUDGET_RATIO`]).
///
/// Pure: no config read, so tests and any caller that wants the default
/// arithmetic get a deterministic answer. Production call sites use
/// [`configured_retained_set_budget_tokens`] instead, which honours the
/// operator's `[agent] injection_budget_ratio`.
pub fn retained_set_budget_tokens(max_tokens: usize) -> usize {
    retained_set_budget_tokens_for(max_tokens, RETAINED_SET_BUDGET_RATIO)
}

/// The token budget the retained set must fit, at the operator's configured
/// ratio.
///
/// #1106: reads `[agent] injection_budget_ratio` with
/// [`RETAINED_SET_BUDGET_RATIO`] as the fallback. A ratio outside `(0, 1]` —
/// including the `0` a half-written config would produce — falls back rather
/// than being honoured: a zero budget would strip every skill body at every
/// compaction, which reads as "skills are broken" and not as "the config is
/// wrong". A misconfiguration must degrade to the shipped default, never to
/// the destructive end of the range.
pub fn configured_retained_set_budget_tokens(max_tokens: usize) -> usize {
    retained_set_budget_tokens_for(max_tokens, configured_retained_set_budget_ratio())
}

/// The ratio the operator's config resolves to, after validation.
///
/// Exposed so the compactor prompt can state the SAME percentage the
/// enforcement applies (#1106): a prompt telling the model "keep it under 15 %"
/// while the harness enforces something else is the disagreement the design
/// exists to remove.
pub fn configured_retained_set_budget_ratio() -> f64 {
    resolve_ratio(
        crate::config::Config::current()
            .agent
            .injection_budget_ratio,
    )
}

/// Validate a configured ratio, falling back to [`RETAINED_SET_BUDGET_RATIO`].
///
/// `(0, 1]` is the valid range: above zero because a zero budget sheds
/// everything, at most one because a budget larger than the whole window can
/// never bind.
fn resolve_ratio(configured: f64) -> f64 {
    if configured > 0.0 && configured <= 1.0 && configured.is_finite() {
        configured
    } else {
        tracing::warn!(
            configured,
            fallback = RETAINED_SET_BUDGET_RATIO,
            "#1106: [agent] injection_budget_ratio outside (0, 1]; using the shipped default"
        );
        RETAINED_SET_BUDGET_RATIO
    }
}

/// #951: the floor under the RETAINED DOCUMENT budget, as a share of the
/// window.
///
/// Documents are rendered inside the retained set's LEFTOVER, after skills are
/// charged against the envelope, and in any session carrying a real skill tree
/// the skills alone exceed that envelope — `saturating_sub` clamps the leftover
/// to zero and every document body is refused on its first chunk. The path
/// still prints, so the failure reads as a scope bug rather than as starvation.
///
/// A floor rather than a second independent envelope: the single-envelope
/// invariant of #438 exists to stop SKILLS growing without bound, and a floor
/// cannot grow at all — it is derived from the window and nothing else, so the
/// retained set still has one bound and the model is still given one number.
/// At 10 % a large `AGENTS.md` fits whole inside the token cost of
/// `MAX_DOC_BODY_BYTES`, which the 5 % leftover never allowed.
pub const RETAINED_DOC_BUDGET_FLOOR_RATIO: f64 = 0.10;

/// The floor under the token budget documents may occupy, derived from the
/// window. See [`RETAINED_DOC_BUDGET_FLOOR_RATIO`] for why the floor exists.
pub fn retained_doc_budget_floor(max_tokens: usize) -> usize {
    ((max_tokens as f64) * RETAINED_DOC_BUDGET_FLOOR_RATIO).round() as usize
}

/// The token cost of the retained set: exactly what [`active_skill_bodies`]
/// would re-inject on the next turn, measured with the same tokenizer the
/// request path uses.
///
/// Measuring the RENDERED block rather than summing raw file sizes keeps the
/// number honest — `prompt_body()` adds the review-gate reminder, and the
/// window pays for that too.
///
/// #1254: this is the UNBOUNDED measurement — the registered set's true cost,
/// not the capped request-path render. The shed order must see what was
/// registered or it would stop shedding while the set is still over budget;
/// the render-time cap is a separate bound that applies to the request path.
pub fn retained_set_tokens(
    active_skills: &std::collections::HashSet<String>,
    skills: &[Skill],
    seen_aux: &std::collections::HashMap<String, Vec<String>>,
) -> usize {
    crate::brain::tokenizer::count_tokens(
        &render_skill_injection(active_skills, skills, seen_aux, None).section,
    )
}

/// #438 A5: which entries to drop, in order, to bring the retained set back
/// inside `budget_tokens`.
///
/// The shed order is the one the prompt states to the model (A6): auxiliary
/// documents first — the cheapest thing to lose, a procedure for a finished
/// task — and whole skills only after that, most expensive first inside each
/// tier so the fewest entries are sacrificed.
///
/// Two invariants the caller can rely on:
/// - the LAST remaining entry is never returned, so a shed can never empty the
///   set and blind the next turn;
/// - the loop stops as soon as the MEASURED total is inside budget, so the
///   answer is not a sum of estimates.
///
/// Pure: no session, no disk, no logging. The caller applies the result and
/// owns the receipt.
pub fn shed_order(
    active_skills: &std::collections::HashSet<String>,
    skills: &[Skill],
    seen_aux: &std::collections::HashMap<String, Vec<String>>,
    budget_tokens: usize,
) -> Vec<String> {
    let mut active = active_skills.clone();
    let mut aux_map = seen_aux.clone();
    let mut order: Vec<String> = Vec::new();

    while retained_set_tokens(&active, skills, &aux_map) > budget_tokens {
        // (cost, spec, is_aux) — cost only orders the tier, the stopping
        // condition is the measured total above.
        // (cost, display spec, is_aux, the ACTIVE key that selected the skill,
        // the skill's name — the aux_map key). Carrying the active key instead
        // of re-deriving it from the display spec is what keeps a qualified
        // activation (`<repo-dir-name>/<slug>`, #1314 step 5) shedtable: its
        // spec contains a `/` that has nothing to do with the aux-file
        // separator.
        let mut candidates: Vec<(usize, String, bool, String, String)> = Vec::new();
        // Sorted keys: `active` is a HashSet, and `max_by_key` breaks a tie by
        // iteration order, so an unsorted walk would make the shed order
        // depend on hash seeding.
        let mut active_keys: Vec<&String> = active.iter().collect();
        active_keys.sort();
        let mut seen_skills: Vec<(std::path::PathBuf, String)> = Vec::new();
        for active_key in active_keys {
            // Resolve, don't name-match: two repositories' `docx` are two
            // skills, and the active key selects exactly one of them.
            let Some(skill) = find_in(skills, active_key) else {
                continue;
            };
            // Two active keys that resolve to the SAME copy (a bare slug and
            // its qualified twin) must not offer that copy twice.
            if seen_skills
                .iter()
                .any(|(o, n)| o == &skill.origin && n == &skill.name)
            {
                continue;
            }
            seen_skills.push((skill.origin.clone(), skill.name.clone()));
            if let Some(files) = aux_map.get(&skill.name) {
                for file_name in files {
                    if let Some(aux) = skill.auxiliary_files.iter().find(|a| &a.name == file_name) {
                        candidates.push((
                            crate::brain::tokenizer::count_tokens(&aux.body),
                            format!("{}/{}", skill.name, file_name),
                            true,
                            active_key.clone(),
                            skill.name.clone(),
                        ));
                    }
                }
            }
            candidates.push((
                crate::brain::tokenizer::count_tokens(&skill.prompt_body()),
                skill.name.clone(),
                false,
                active_key.clone(),
                skill.name.clone(),
            ));
        }
        // The last entry stays: an emptied set blinds the next turn.
        if candidates.len() <= 1 {
            break;
        }
        let idx = candidates
            .iter()
            .enumerate()
            .max_by_key(|(_, (cost, _, is_aux, _, _))| (*is_aux, *cost))
            .map(|(i, _)| i)
            .expect("candidates is non-empty");
        let (_, spec, is_aux, active_key, owner) = candidates.remove(idx);
        if is_aux {
            if let Some((_, file)) = spec.split_once('/')
                && let Some(files) = aux_map.get_mut(&owner)
            {
                files.retain(|f| f != file);
            }
        } else {
            active.remove(&active_key);
            aux_map.remove(&owner);
        }
        order.push(spec);
    }

    order
}

/// `(profile home, session cwd)` → the globs-bearing skills last read for
/// that pair, with the instant it was read.
///
/// BOTH halves of the key are load-bearing (#1318): the home picks the
/// profile/shared tiers, and the **cwd picks the repo tier**
/// ([`repo_skills_dirs`]), so a working set built for one repository's tree is
/// a stale answer for the next one. The zero-arg form has no cwd to offer and
/// keys on `None`, which is a distinct entry rather than a shared one.
type GlobsCacheKey = (PathBuf, Option<PathBuf>);
type GlobsCache =
    std::sync::Mutex<std::collections::HashMap<GlobsCacheKey, (std::time::Instant, Vec<Skill>)>>;
static GLOBS_CACHE: OnceLock<GlobsCache> = OnceLock::new();

/// Clear the globs cache (for tests or explicit reload).
pub fn invalidate_globs_cache() {
    if let Some(cache) = GLOBS_CACHE.get()
        && let Ok(mut guard) = cache.lock()
    {
        guard.clear();
    }
}

/// The cache behind both globs lookups. Expired entries are pruned on every
/// call, so the map stays bounded by the cwds IN FLIGHT rather than by every
/// cwd this process ever ran in.
fn globs_cached(cwd: Option<&Path>, load: impl FnOnce() -> Vec<Skill>) -> Vec<Skill> {
    static TTL: std::time::Duration = std::time::Duration::from_secs(60);
    let cache = GLOBS_CACHE.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()));
    let key: GlobsCacheKey = (crate::config::opencrabs_home(), cwd.map(Path::to_path_buf));
    {
        let mut guard = cache.lock().expect("skills_with_globs cache poisoned");
        guard.retain(|_, (at, _)| at.elapsed() < TTL);
        if let Some((_, skills)) = guard.get(&key) {
            return skills.clone();
        }
    }
    // The scan runs with the lock RELEASED: it is filesystem work over the
    // skills trees, and the gate calls this on every tool call from every
    // session, so holding the one map lock across it would serialize them.
    let fresh: Vec<Skill> = load().into_iter().filter(|s| !s.globs.is_empty()).collect();
    cache
        .lock()
        .expect("skills_with_globs cache poisoned")
        .insert(key, (std::time::Instant::now(), fresh.clone()));
    fresh
}

/// The skills that declare `globs` — the skill-gate's working set (#150).
/// Cached for 60s: the gate runs on EVERY tool call, and re-scanning the
/// skills tree per call would dominate it. A freshly added globs skill
/// becomes visible within a minute or on restart; failure to read the
/// cache source is fail-open (empty vec → gate passes everything).
///
/// **This zero-arg form has no cwd, so it cannot see the repo tier**
/// (#1318). A caller that HAS a cwd — the skill gate does — must use
/// [`skills_with_globs_for_cwd`]; this one stays for the callers that do not.
pub fn skills_with_globs() -> Vec<Skill> {
    globs_cached(None, load_all_skills)
}

/// The globs-bearing skills governing a session working in `cwd` (#1318): the
/// zero-arg working set PLUS the repo tier, and trust-gated.
///
/// Two differences from [`skills_with_globs`], and both are the point:
///
/// 1. the catalog is [`load_all_skills_for_cwd`], so a skill checked in at
///    `<repo>/.agents/skills/<name>/` can actually gate its topic — before
///    this, a repo-tier `globs:` declaration could never fire;
/// 2. it goes through the TRUST GATE ([`crate::brain::skill_trust::load_trusted_skills_for_cwd`]),
///    so that widening the gate's working set does not become a way for an
///    ungranted repository to enforce skills on the operator. A withheld repo
///    skill is not absent from the gate's set — it is absent from the
///    enforcement decision, which is the same treatment it gets in the
///    catalog the injection path reads.
///
/// Cached per `(home, cwd)` for 60s, for the same reason as the zero-arg form:
/// the gate calls this on every tool call.
pub fn skills_with_globs_for_cwd(cwd: &Path) -> Vec<Skill> {
    globs_cached(Some(cwd), || {
        crate::brain::skill_trust::load_trusted_skills_for_cwd(cwd)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_skill_spec_extracts_slug_and_aux() {
        assert_eq!(
            parse_skill_spec("opencrabs-dev"),
            ("opencrabs-dev".to_string(), None)
        );
        assert_eq!(
            parse_skill_spec("/opencrabs-dev"),
            ("opencrabs-dev".to_string(), None)
        );
        assert_eq!(
            parse_skill_spec("  /opencrabs-dev  "),
            ("opencrabs-dev".to_string(), None)
        );
        assert_eq!(
            parse_skill_spec("opencrabs-dev/editor.md"),
            ("opencrabs-dev".to_string(), Some("editor.md".to_string()))
        );
        assert_eq!(
            parse_skill_spec("/opencrabs-dev/editor.md"),
            ("opencrabs-dev".to_string(), Some("editor.md".to_string()))
        );
        assert_eq!(
            parse_skill_spec("  /opencrabs-dev/fleet-directives.md  "),
            (
                "opencrabs-dev".to_string(),
                Some("fleet-directives.md".to_string())
            )
        );
        assert_eq!(
            parse_skill_spec("opencrabs-dev/"),
            ("opencrabs-dev".to_string(), None)
        );
        assert_eq!(parse_skill_spec(""), ("".to_string(), None));
    }

    #[test]
    fn normalize_skill_slug_strips_at_most_one_sigil() {
        // The bare slug is already canonical — the documented manifest spelling.
        assert_eq!(normalize_skill_slug("opencrabs-dev"), "opencrabs-dev");
        // The slash-command spelling normalises onto the same key.
        assert_eq!(normalize_skill_slug("/opencrabs-dev"), "opencrabs-dev");
        // Surrounding whitespace from a YAML list item is trimmed.
        assert_eq!(normalize_skill_slug("  /opencrabs-dev  "), "opencrabs-dev");
        assert_eq!(normalize_skill_slug("  opencrabs-dev  "), "opencrabs-dev");
        // Exactly ONE slash is stripped: `//x` is not a sigil plus a slug.
        // (This is also why normalisation is not idempotent for `//x` —
        // the second pass strips the slash that survived the first.)
        assert_eq!(normalize_skill_slug("//x"), "/x");
        assert_eq!(normalize_skill_slug(&normalize_skill_slug("//x")), "x");
        // Empty and sigil-only input stay empty — no panic, no invented slug.
        assert_eq!(normalize_skill_slug(""), "");
        assert_eq!(normalize_skill_slug("   "), "");
        assert_eq!(normalize_skill_slug("/"), "");
    }

    #[test]
    fn normalize_skill_slug_does_not_fold_case() {
        // Folding case would silently merge two distinct skills.
        assert_eq!(normalize_skill_slug("/OpenCrabs-Dev"), "OpenCrabs-Dev");
    }

    #[test]
    fn normalize_skill_slug_is_idempotent_for_real_slugs() {
        // A well-formed reference normalises to a fixed point: applying it
        // twice equals applying it once. `//x` is excluded on purpose — it is
        // not a well-formed reference, and the single-strip rule is pinned in
        // the test above instead.
        for raw in ["opencrabs-dev", "/opencrabs-dev", "  /x  ", "x", ""] {
            let once = normalize_skill_slug(raw);
            assert_eq!(
                normalize_skill_slug(&once),
                once,
                "not idempotent for {raw:?}"
            );
        }
    }

    #[test]
    fn test_discover_aux_files_exclusions_and_sorting() {
        let temp = tempfile::tempdir().expect("tempdir failed");
        let dir = temp.path();

        // 1. Regular auxiliary files
        std::fs::write(dir.join("editor.md"), "editor procedure").unwrap();
        std::fs::write(dir.join("triage.md"), "triage procedure").unwrap();
        std::fs::write(dir.join("fleet-directives.md"), "fleet directives").unwrap();

        // 2. Excluded files
        std::fs::write(dir.join("SKILL.md"), "main skill definition").unwrap();
        std::fs::write(dir.join("README.md"), "readme").unwrap();
        std::fs::write(dir.join("CHANGELOG.md"), "changelog").unwrap();
        std::fs::write(dir.join(".hidden.md"), "hidden").unwrap();
        std::fs::write(dir.join("oc-deploy"), "binary/tool script").unwrap();

        // 3. A NON-standard subdirectory — not recursed into (#1314 walks only
        // `scripts/`, `references/`, `reference/` and `assets/`).
        let sub = dir.join("reviews");
        std::fs::create_dir(&sub).unwrap();
        std::fs::write(sub.join("reviewer-a.md"), "reviewer a").unwrap();

        // 3b. A `.git` tree is not a standard skill subdirectory (#1314): its
        // config and any markdown inside it must stay out of the aux set.
        let git = dir.join(".git");
        std::fs::create_dir(&git).unwrap();
        std::fs::write(git.join("config"), "[core]").unwrap();
        std::fs::write(git.join("notes.md"), "git notes").unwrap();

        let aux = discover_aux_files(dir);
        let names: Vec<String> = aux.into_iter().map(|a| a.name).collect();
        assert_eq!(
            names,
            vec![
                "editor.md".to_string(),
                "fleet-directives.md".to_string(),
                "triage.md".to_string(),
            ]
        );
        assert!(
            !names.iter().any(|n| n.contains(".git")),
            "a `.git` tree must contribute nothing to the aux set: {names:?}"
        );
    }

    /// #1314: the walk reaches ONE level into `references/`, `reference/`,
    /// `scripts/` and `assets/`, and the emitted `name` is the slash-joined
    /// RELATIVE path. `resources/` is a real name skills use; kept out.
    #[test]
    fn discover_aux_files_walks_one_level_into_standard_subdirs() {
        let temp = tempfile::tempdir().expect("tempdir failed");
        let dir = temp.path();

        // Top-level: the regression guard — its name stays BARE.
        std::fs::write(dir.join("editor.md"), "editor procedure").unwrap();

        // The two reference spellings (plural canonical, singular the D4
        // synonym `impeccable` uses) both become readable.
        let plural = dir.join("references");
        std::fs::create_dir(&plural).unwrap();
        std::fs::write(plural.join("foo.md"), "plural reference body").unwrap();

        let singular = dir.join("reference");
        std::fs::create_dir(&singular).unwrap();
        std::fs::write(singular.join("bar.md"), "singular reference body").unwrap();

        // `scripts/` and `assets/` are walked but hold no `.md`: a `.py`/`.js`
        // is NOT an aux file — an aux body is injected into the system prompt
        // as markdown, so a script would arrive as prose.
        let scripts = dir.join("scripts");
        std::fs::create_dir(&scripts).unwrap();
        std::fs::write(scripts.join("z.py"), "print('hi')").unwrap();
        let assets = dir.join("assets");
        std::fs::create_dir(&assets).unwrap();
        std::fs::write(assets.join("style.css"), "body {}").unwrap();

        let aux = discover_aux_files(dir);
        let names: Vec<String> = aux.iter().map(|a| a.name.clone()).collect();
        assert_eq!(
            names,
            vec![
                "editor.md".to_string(),
                "reference/bar.md".to_string(),
                "references/foo.md".to_string(),
            ],
            "the one-level walk must emit the relative path, and must NOT turn \
             .py / .css into aux files"
        );

        // The positive statement of D10: `scripts/z.py` is walked PAST, not
        // harvested. `is_aux_file_name` stays `.md`-only — an aux body is
        // injected into the system prompt as markdown prose, so Python source
        // would arrive as text, not as something runnable.
        assert!(
            !names
                .iter()
                .any(|n| n.contains("z.py") || n.contains("scripts")),
            "scripts/z.py must contribute NO aux entry: {names:?}"
        );

        for a in &aux {
            match a.name.as_str() {
                "editor.md" => assert_eq!(a.body, "editor procedure"),
                "reference/bar.md" => assert_eq!(a.body, "singular reference body"),
                "references/foo.md" => assert_eq!(a.body, "plural reference body"),
                other => panic!("unexpected aux file {other}"),
            }
        }
    }

    /// #1314: the walk is bounded at ONE level and gated on the standard
    /// subdirectory names. Depth 2 inside a standard subdir is out, and so is
    /// any non-standard subdir at depth 1.
    #[test]
    fn discover_aux_files_does_not_walk_below_one_level_or_off_name() {
        let temp = tempfile::tempdir().expect("tempdir failed");
        let dir = temp.path();

        // Depth 2 inside a standard subdirectory: out.
        let deep = dir.join("references").join("deep");
        std::fs::create_dir_all(&deep).unwrap();
        std::fs::write(deep.join("nested.md"), "too deep").unwrap();
        // Depth 1 inside a standard subdirectory: in (the positive control that
        // makes the depth assertion mean something).
        std::fs::write(dir.join("references").join("shallow.md"), "shallow").unwrap();

        // Non-standard names at depth 1: out.
        let reviews = dir.join("reviews");
        std::fs::create_dir(&reviews).unwrap();
        std::fs::write(reviews.join("reviewer-a.md"), "reviewer a").unwrap();
        let tools = dir.join("tools");
        std::fs::create_dir(&tools).unwrap();
        std::fs::write(tools.join("tool.md"), "tool doc").unwrap();
        let resources = dir.join("resources");
        std::fs::create_dir(&resources).unwrap();
        std::fs::write(resources.join("res.md"), "resource").unwrap();

        // `.git`: never entered.
        let git = dir.join(".git");
        std::fs::create_dir(&git).unwrap();
        std::fs::write(git.join("config"), "[core]").unwrap();
        std::fs::write(git.join("notes.md"), "git notes").unwrap();

        let names: Vec<String> = discover_aux_files(dir)
            .into_iter()
            .map(|a| a.name)
            .collect();
        assert_eq!(
            names,
            vec!["references/shallow.md".to_string()],
            "only the one-level, standard-name file may be discovered"
        );
        for forbidden in ["nested", "reviewer-a", "tool.md", "res.md", ".git"] {
            assert!(
                !names.iter().any(|n| n.contains(forbidden)),
                "{forbidden} must not be discovered: {names:?}"
            );
        }
    }

    #[test]
    fn resolve_skill_path_and_mtime_nonexistent() {
        assert_eq!(
            resolve_skill_path("definitely-nonexistent-skill-slug-xyz"),
            None
        );
        assert_eq!(
            resolve_skill_dir("definitely-nonexistent-skill-slug-xyz"),
            None
        );
        assert_eq!(
            skill_body_mtime("definitely-nonexistent-skill-slug-xyz"),
            None
        );
    }

    /// Pin a file's mtime to an exact instant. `skill_body_mtime` returns whole
    /// seconds, so two files written in the same wall-clock second compare equal
    /// — the assertions below would then pass for the wrong reason. Explicit
    /// mtimes are what make the aux-only case actually discriminating.
    fn set_mtime(path: &Path, secs: u64) {
        let when = std::time::UNIX_EPOCH + std::time::Duration::from_secs(secs);
        std::fs::OpenOptions::new()
            .write(true)
            .open(path)
            .expect("open for set_modified")
            .set_modified(when)
            .expect("set_modified");
    }

    #[test]
    fn skill_body_mtime_follows_aux_file_changes() {
        let temp = tempfile::tempdir().expect("tempdir failed");
        let home = temp.path().to_path_buf();

        crate::config::profile::with_home_override(home.clone(), || {
            let dir = home.join("skills").join("aux-watch-probe");
            std::fs::create_dir_all(&dir).unwrap();
            let skill = dir.join("SKILL.md");
            let aux = dir.join("editor.md");
            std::fs::write(
                &skill,
                "---\nname: aux-watch-probe\ndescription: probe\n---\nbody",
            )
            .unwrap();
            std::fs::write(&aux, "editor procedure").unwrap();

            // SKILL.md older, the auxiliary document newer — the #1236 shape:
            // only the aux file was rewritten, and the old single-file watch
            // saw nothing.
            set_mtime(&skill, 1_600_000_000);
            set_mtime(&aux, 1_700_000_000);

            assert_eq!(
                skill_body_mtime("aux-watch-probe"),
                Some(1_700_000_000),
                "an aux-only change must move the watched mtime"
            );
            // Negative control: the value is NOT SKILL.md's stale timestamp.
            assert_ne!(
                skill_body_mtime("aux-watch-probe"),
                Some(1_600_000_000),
                "watching must not report SKILL.md's older mtime"
            );
            // `resolve_skill_path` keeps its old behaviour byte-for-byte: it
            // still names SKILL.md, whose own mtime is the older one.
            let skill_path = resolve_skill_path("aux-watch-probe").expect("skill path");
            assert_eq!(skill_path, skill);
            assert_eq!(file_mtime_secs(&skill_path), Some(1_600_000_000));
        });
    }

    #[test]
    fn skill_body_mtime_ignores_excluded_entries() {
        let temp = tempfile::tempdir().expect("tempdir failed");
        let home = temp.path().to_path_buf();

        crate::config::profile::with_home_override(home.clone(), || {
            let dir = home.join("skills").join("aux-watch-exclusions");
            std::fs::create_dir_all(&dir).unwrap();
            let skill = dir.join("SKILL.md");
            let aux = dir.join("editor.md");
            std::fs::write(
                &skill,
                "---\nname: aux-watch-exclusions\ndescription: probe\n---\nbody",
            )
            .unwrap();
            std::fs::write(&aux, "editor procedure").unwrap();
            set_mtime(&skill, 1_600_000_000);
            set_mtime(&aux, 1_600_000_000);

            let baseline = skill_body_mtime("aux-watch-exclusions");
            assert_eq!(baseline, Some(1_600_000_000));

            // Every entry below is EXCLUDED from the watched body: a nested
            // subdirectory document, README.md, CHANGELOG.md, a dotfile, and a
            // non-`.md` top-level file. All carry a NEWER mtime; none may move
            // the value.
            let sub = dir.join("reviews");
            std::fs::create_dir_all(&sub).unwrap();
            let nested = sub.join("reviewer-a.md");
            std::fs::write(&nested, "reviewer a").unwrap();
            set_mtime(&nested, 1_700_000_000);

            for (name, body) in [
                ("README.md", "readme"),
                ("CHANGELOG.md", "changelog"),
                (".hidden.md", "hidden"),
                ("oc-deploy", "binary/tool script"),
            ] {
                let path = dir.join(name);
                std::fs::write(&path, body).unwrap();
                set_mtime(&path, 1_700_000_000);
            }

            assert_eq!(
                skill_body_mtime("aux-watch-exclusions"),
                baseline,
                "excluded entries (subdir, README.md, CHANGELOG.md, dotfile, non-md) \
                 must not move the watched mtime"
            );
        });
    }

    /// #1314: the mtime leg walks the SAME one-level standard subdirectories as
    /// `discover_aux_files` — one predicate, ONE walker, two callers — so the
    /// drift hint (#1236) sees a `references/x.md` rewrite instead of going
    /// blind to the documents the aux API now serves. Explicit `mtime`s, never
    /// wall-clock spacing: whole-second granularity would make same-second
    /// writes compare equal and pass for the wrong reason.
    #[test]
    fn skill_body_mtime_follows_a_standard_subdir_document() {
        let temp = tempfile::tempdir().expect("tempdir failed");
        let home = temp.path().to_path_buf();

        crate::config::profile::with_home_override(home.clone(), || {
            let dir = home.join("skills").join("aux-watch-subdir");
            std::fs::create_dir_all(&dir).unwrap();
            let skill = dir.join("SKILL.md");
            std::fs::write(
                &skill,
                "---\nname: aux-watch-subdir\ndescription: probe\n---\nbody",
            )
            .unwrap();
            set_mtime(&skill, 1_600_000_000);

            // The watched set: a depth-1 document in a standard subdirectory.
            let references = dir.join("references");
            std::fs::create_dir(&references).unwrap();
            let doc = references.join("x.md");
            std::fs::write(&doc, "reference body").unwrap();
            set_mtime(&doc, 1_700_000_000);

            // Discriminators, both NEWER than the watched document: a depth-2
            // file and a non-standard subdirectory. Neither may move the value.
            let deep = references.join("deep");
            std::fs::create_dir(&deep).unwrap();
            let nested = deep.join("nested.md");
            std::fs::write(&nested, "too deep").unwrap();
            set_mtime(&nested, 1_800_000_000);
            let reviews = dir.join("reviews");
            std::fs::create_dir(&reviews).unwrap();
            let review = reviews.join("reviewer-a.md");
            std::fs::write(&review, "reviewer a").unwrap();
            set_mtime(&review, 1_800_000_000);

            assert_eq!(
                skill_body_mtime("aux-watch-subdir"),
                Some(1_700_000_000),
                "a references/x.md mtime must move the watched value, while a \
                 depth-2 file and a non-standard subdir must not"
            );
        });
    }
}
