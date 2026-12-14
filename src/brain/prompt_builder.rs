//! Brain Loader & Prompt Builder
//!
//! Reads workspace markdown files and assembles the system brain dynamically
//! each turn, so edits to brain files take effect immediately.
//!
//! # Assembly order and cache regime
//!
//! This module builds the **system channel** of the request. The vocabulary for
//! the other three channels (tools, messages, request metadata), the pinned /
//! volatile split, and the full cache-regime table live in
//! `src/docs/reference/ONTOLOGY.md` §Request anatomy — the SSOT. This block
//! states only what the code below implements, in the order it implements it.
//!
//! `build_core_brain` — the ONE assembler, every surface:
//!
//! | # | Block | Source | Volatility |
//! |---|---|---|---|
//! | 1 | `prompts/brain.default.md` (+ its `capability-gated` section when spawn-capable) | `brain::preamble`, via `push_preamble` | pinned |
//! | 2 | `USER.md` | `CORE_BRAIN_FILES` | pinned |
//! | 3 | `SOUL.md` | injected after USER | pinned |
//! | 4 | `AGENTS.md` | `ALWAYS_LOADED_FILES` | pinned |
//! | 5 | project directives | scanned from the working directory | **volatile** |
//! | 6 | commands + skills index | the active registry | **volatile** |
//! | 7 | Runtime Info | provider/model, version, paths | **volatile** |
//!
//! Blocks 1–4 are the **pinned section**: they must not move for the life of a
//! session, because the provider cache is a prefix match and a byte moved at
//! position N re-bills everything after it. Blocks 5–7 are **volatile by
//! design** — the set is closed, and any fourth volatile append is a defect to
//! name rather than a discovery to make.
//!
//! `BrainCache` (`builder.rs:91`) is the **render cache**, not the provider's
//! prompt cache: it keys the rendered string on `(brain_files_mtime, cwd,
//! dir_mtime)` and returns it byte-identically when nothing changed. Do not
//! describe it with the provider cache's vocabulary, and do not describe either
//! with the word "static" — see the SSOT's pinned/volatile entry.

use std::path::{Path, PathBuf};

use crate::brain::channel_capabilities;
use crate::brain::preamble::{self, Preamble};

/// Core brain files — always injected (user context).
///
/// SOUL.md is intentionally excluded here — it is injected after the core
/// files and ahead of AGENTS.md, so the two static brain files ride together
/// in the provider's cached prefix (#890). See `build_core_brain`.
const CORE_BRAIN_FILES: &[(&str, &str)] = &[("USER.md", "user profile")];

/// Always-loaded brain files beyond USER.md (which is in CORE_BRAIN_FILES) and
/// SOUL.md (injected before AGENTS.md). AGENTS.md lives here because it owns
/// the enforced hard rules AND the brain-file ownership/routing model — those
/// MUST be in context on every turn and survive compaction. It is STATIC, so it
/// sits ahead of the volatile sections (project directives, skills index,
/// Runtime Info) and stays in the provider's cached prefix (#890).
const ALWAYS_LOADED_FILES: &[(&str, &str)] = &[("AGENTS.md", "workspace governance + hard rules")];

/// Contextual brain files — loaded on demand via the `load_brain_file` tool.
/// TOOLS.md and CODE.md moved here (2026-05) to slim core prompt; AGENTS.md
/// moved OUT (it's always-loaded now — see ALWAYS_LOADED_FILES).
pub(crate) const CONTEXTUAL_BRAIN_FILES: &[(&str, &str)] = &[
    ("CODE.md", "coding standards"),
    ("TOOLS.md", "tool notes & config"),
    ("SECURITY.md", "security policies"),
    ("MEMORY.md", "long-term memory"),
    ("BOOT.md", "startup config"),
    ("HEARTBEAT.md", "heartbeat config"),
    (
        "PROMPT-PLAYBOOKS.md",
        "narrow-trigger playbooks: vision, voice, motion, RSI",
    ),
];

/// The preamble's text lives in `prompts/brain.default.md` (#1246) and is
/// parsed by [`crate::brain::preamble`]. These names are re-exported here
/// because the guards in `src/tests/` import them from this module; production
/// reaches the text through [`Preamble`] instead, so the re-export itself is
/// unused outside `cfg(test)` — allowed rather than deleted, because the test
/// paths are the contract.
#[allow(unused_imports)]
pub(crate) use crate::brain::preamble::{
    PreambleSection, brain_preamble, parent_agent_preamble, preamble_sections,
};

/// Push the universal preamble, then the parent-only delegation tail when the
/// session holds `spawn_agent`.
///
/// One function so both builders assemble the preamble identically — the two
/// used to duplicate `push_str(<preamble>); push_str("\n\n")`, and a gate
/// added to one of them would silently leave the other ungated.
///
/// `preamble` is the profile-aware load ([`crate::brain::preamble::load`]), not
/// the compiled default, so a profile that overrides `prompts/brain.md` sees its
/// own bytes here. The gate is unchanged: the tail is appended only when the
/// session holds `spawn_agent`. So is the separator — each group is followed by
/// exactly `\n\n`, as it was when both groups were literals.
fn push_preamble(prompt: &mut String, can_spawn_agent: bool, preamble: &Preamble) {
    prompt.push_str(preamble.assembled());
    prompt.push_str("\n\n");
    if can_spawn_agent && let Some(tail) = preamble.parent_agent() {
        prompt.push_str(tail);
        prompt.push_str("\n\n");
    }
}

/// Loads brain workspace files and assembles the system brain.
#[derive(Clone)]
pub struct BrainLoader {
    workspace_path: PathBuf,
}

impl BrainLoader {
    /// Create a new BrainLoader with the given workspace path.
    pub fn new(workspace_path: PathBuf) -> Self {
        Self { workspace_path }
    }

    /// The root workspace path for brain files.
    pub fn workspace_path(&self) -> &Path {
        &self.workspace_path
    }

    /// Latest modification time across the brain markdown files at the
    /// workspace root (SOUL.md, USER.md, AGENTS.md, MEMORY.md, …) — the
    /// files that feed the system brain. Cheap: stats `*.md` dir entries,
    /// no content reads. Used to decide when the live system brain must be
    /// rebuilt so edits take effect on the next turn without a restart
    /// (#213). Returns `UNIX_EPOCH` when the dir can't be read.
    ///
    /// The preamble override at `prompts/brain.md` is stat'ed too (#1246): it
    /// is not a `*.md` entry at the workspace root, and it feeds the same
    /// prompt, so without this an edited override would sit unread until the
    /// process restarted — exactly the defect #213 fixed for `AGENTS.md`. A
    /// missing override contributes nothing, so a profile without one keeps
    /// the old value and the render cache stays warm.
    pub fn brain_files_mtime(&self) -> std::time::SystemTime {
        let mut latest = std::time::SystemTime::UNIX_EPOCH;
        if let Ok(entries) = std::fs::read_dir(&self.workspace_path) {
            for entry in entries.flatten() {
                let name = entry.file_name();
                if !name.to_string_lossy().to_lowercase().ends_with(".md") {
                    continue;
                }
                if let Ok(modified) = entry.metadata().and_then(|m| m.modified())
                    && modified > latest
                {
                    latest = modified;
                }
            }
        }
        let override_mtime =
            std::fs::metadata(self.workspace_path.join(preamble::OVERRIDE_FILE_REL))
                .and_then(|m| m.modified());
        if let Ok(modified) = override_mtime
            && modified > latest
        {
            latest = modified;
        }
        latest
    }

    /// Resolve the brain path: `~/.opencrabs/`
    ///
    /// Brain files (SOUL.md, AGENTS.md, etc.) live at the root of the
    /// OpenCrabs home directory for simplicity.
    pub fn resolve_path() -> PathBuf {
        crate::config::opencrabs_home()
    }

    /// Read a single markdown file from the workspace. Returns `None` if missing.
    ///
    /// Applies read-time empty-section stripping (issue #164 fix 4) so
    /// header stubs left behind by manual prunes or dedup passes never
    /// reach the system prompt. Disk stays authoritative — this is a
    /// view filter only. Honours `[brain] strip_empty_sections = false`
    /// in config for users who want the raw on-disk view.
    pub fn load_file(&self, name: &str) -> Option<String> {
        let path = self.workspace_path.join(name);
        let raw = std::fs::read_to_string(&path).ok()?;
        let strip_enabled = crate::config::Config::current().brain.strip_empty_sections;
        if !strip_enabled {
            return Some(raw);
        }
        let res = crate::brain::filter::strip_empty_sections(&raw);
        if !res.stripped_headers.is_empty() {
            tracing::debug!(
                "prompt_builder::load_file({}): stripped {} empty section(s)",
                name,
                res.stripped_headers.len()
            );
        }
        Some(res.content)
    }

    /// Build the system brain from workspace files + brain preamble.
    ///
    /// This is the ONLY assembler. There used to be a second, full-mode one,
    /// which additionally inlined SECURITY.md, BOOT.md and HEARTBEAT.md — reached
    /// only by headless one-shot CLI runs and by tests. The owner retired the
    /// core/non-core split on 2026-12-12: one assembler, and the retained brain is
    /// the brain preamble + `USER.md` + `SOUL.md` + `AGENTS.md` on every surface.
    /// The three files it drops reach every surface the same way now, through the
    /// on-demand index below and `load_brain_file`.
    ///
    /// SOUL.md and AGENTS.md are injected immediately after the core files and
    /// are STATIC, so they ride in the provider's cached prefix. Everything
    /// that can change on its own schedule — the project directive index, the
    /// commands & skills index, and Runtime Info (model / provider / cwd / UTC
    /// date) — follows them, with Runtime Info last (#890). That ordering means
    /// adding a skill or crossing UTC midnight rewrites only the tail instead of
    /// the ~33 KB of brain text plus the conversation.
    ///
    /// All other brain files (MEMORY.md, SECURITY.md, etc.) are listed in a
    /// "Available Context Files" index section so the agent knows they exist and can
    /// load them on demand via the `load_brain_file` tool — only when actually needed.
    ///
    /// Project directive files (AGENTS.md, CLAUDE.md, .cursorrules, etc.) in the
    /// working directory are also scanned and listed as "Project Directive Files"
    /// so the agent knows to read them when working in that project.
    ///
    /// This eliminates 10–20k token overhead from requests that don't need user profile,
    /// long-term memory, or policy files.
    pub fn build_core_brain(
        &self,
        runtime_info: Option<&RuntimeInfo>,
        can_spawn_agent: bool,
    ) -> String {
        let mut prompt = String::with_capacity(4096);

        // 1. Brain preamble — always present, plus the delegation tail when
        //    this session actually holds `spawn_agent` (see
        //    `parent_agent_preamble`). Loaded per workspace so a profile
        //    override at `<profile_home>/prompts/brain.md` is honoured.
        let preamble = preamble::load(&self.workspace_path);
        push_preamble(&mut prompt, can_spawn_agent, preamble);

        // 2. Core files only (USER.md; SOUL.md injected last)
        for (filename, label) in CORE_BRAIN_FILES {
            if let Some(content) = self.load_file(filename) {
                let trimmed = content.trim();
                if !trimmed.is_empty() {
                    prompt.push_str(&format!(
                        "--- {} ({}) ---\n{}\n\n",
                        filename, label, trimmed
                    ));
                }
            }
        }

        // 3. Memory index — list contextual files that exist on disk
        let available: Vec<(&str, &str)> = CONTEXTUAL_BRAIN_FILES
            .iter()
            .filter(|(name, _)| self.workspace_path.join(name).exists())
            .copied()
            .collect();

        // Discover user-created .md files not in the hardcoded list so the
        // agent knows the whole brain layout (any custom files the user added).
        let mut known: std::collections::HashSet<String> = CORE_BRAIN_FILES
            .iter()
            .chain(CONTEXTUAL_BRAIN_FILES.iter())
            .chain(ALWAYS_LOADED_FILES.iter())
            .map(|(n, _)| n.to_lowercase())
            .collect();
        // SOUL.md is always injected (at the end) but lives outside
        // CORE_BRAIN_FILES for ordering reasons — mark it known so the
        // directory scanner doesn't list it as user-created.
        known.insert("soul.md".to_string());
        let mut extras: Vec<String> = std::fs::read_dir(&self.workspace_path)
            .ok()
            .map(|entries| {
                entries
                    .filter_map(|e| e.ok())
                    .filter_map(|e| {
                        let name = e.file_name().to_string_lossy().to_string();
                        (name.ends_with(".md") && !known.contains(&name.to_lowercase()))
                            .then_some(name)
                    })
                    .collect()
            })
            .unwrap_or_default();
        extras.sort();

        if !available.is_empty() || !extras.is_empty() {
            // Anchor the brain dir path so the agent doesn't have to grep for it.
            // Render as ~/... (collapse_home) to keep the prompt cache-stable
            // across machines and avoid leaking the username.
            let brain_dir = crate::brain::tools::error::collapse_home(&self.workspace_path);
            prompt.push_str(&format!(
                "--- Available Context Files (in {}/) ---\n",
                brain_dir
            ));
            prompt.push_str(&format!(
                "Brain directory: {}/  (all files below live here)\n\
                 Load on demand with the `load_brain_file` tool when relevant — \
                 do NOT load unless the request actually needs that context. \
                 Use `write_opencrabs_file` to update or edit a brain file.\n\n",
                brain_dir
            ));
            for (name, desc) in &available {
                prompt.push_str(&format!("- **{}**: {}\n", name, desc));
            }
            for name in &extras {
                prompt.push_str(&format!("- **{}**: (user-created)\n", name));
            }
            // Guidance text: only mention files that actually exist on disk
            let has = |name: &str| available.iter().any(|(n, _)| *n == name);
            prompt.push_str("\nLoad proactively when:\n");
            if has("USER.md") {
                prompt.push_str("- User asks personal questions or preferences → load USER.md\n");
            }
            if has("MEMORY.md") {
                prompt.push_str(
                    "- Starting a project session or recalling past work → load MEMORY.md\n",
                );
            }
            if has("SECURITY.md") || has("CODE.md") {
                let files: Vec<&str> = ["SECURITY.md", "CODE.md"]
                    .iter()
                    .copied()
                    .filter(|n| has(n))
                    .collect();
                prompt.push_str(&format!(
                    "- Security policy / coding standards check → load {}\n",
                    files.join(", ")
                ));
            }
            if has("TOOLS.md") {
                prompt.push_str(
                    "- Tool routing and rules, skills and commands, server details, cron format, \
                     voice config, or per-skill notes → load TOOLS.md\n",
                );
            }
            if has("PROMPT-PLAYBOOKS.md") {
                prompt.push_str(
                    "- An attached image or video, a voice note, a motion-graphics render, or an \
                     RSI review → load PROMPT-PLAYBOOKS.md BEFORE answering\n",
                );
            }
            prompt.push('\n');

            // Memory persistence hint — tell the agent to proactively write learnings
            if has("MEMORY.md") {
                prompt.push_str(
                    "Write proactively to MEMORY.md (via `write_opencrabs_file`) when:\n\
                     - You discover a fact, pattern, or context that would be valuable across sessions\n\
                     - The user corrects you on something non-obvious that isn't already in MEMORY.md\n\
                     - You learn project-specific knowledge (integrations, team structure, workflows)\n\
                     - A self-heal event fires (phantom tool call, gaslighting strip) — record what \
                     triggered it and the correct behavior so you avoid it next time\n\
                     Do NOT write ephemeral task details or anything derivable from code/git. \
                     Load MEMORY.md first to avoid duplicates before writing.\n\n",
                );
            }
        }

        // 3.5 SOUL.md — personality, tone. STATIC, so it rides in the cached
        //     prefix. Under #890 the volatile sections (project directives,
        //     skills index, runtime info) all follow it.
        if let Some(content) = self.load_file("SOUL.md") {
            let trimmed = content.trim();
            if !trimmed.is_empty() {
                prompt.push_str(&format!("--- SOUL.md (personality) ---\n{}\n\n", trimmed));
            }
        }

        // 3.6 AGENTS.md — workspace governance + the enforced hard rules +
        //     brain-file ownership/routing model. Always-loaded and STATIC: it
        //     stays in the cached prefix, and after compaction the agent still
        //     reads the routing model because it is re-rendered every turn.
        for (filename, _label) in ALWAYS_LOADED_FILES {
            if let Some(content) = self.load_file(filename) {
                let trimmed = content.trim();
                if !trimmed.is_empty() {
                    prompt.push_str(&format!(
                        "--- {} (workspace governance + enforced hard rules) ---\n{}\n\n",
                        filename, trimmed
                    ));
                }
            }
        }

        // 3.7 Project directive files — scan the working directory for directive
        //     files (AGENTS.md, CLAUDE.md, .cursorrules, etc.) and list them so
        //     the agent knows to read them when working in this project. Closes
        //     gap #1 from the original directive-discovery issue. VOLATILE: it
        //     changes with the project, so it sits after the static brain.
        let wd = runtime_info.and_then(|info| info.working_directory.as_deref());
        self.push_project_directives(&mut prompt, wd);

        // 3.8 Available commands & skills — the always-on awareness layer for
        //     runtime-added slash commands / skills (see
        //     push_commands_and_skills). VOLATILE: adding one skill rewrites
        //     only this tail, not the ~33 KB of brain text above it.
        self.push_commands_and_skills(&mut prompt);

        // 4. Runtime info LAST (#890; #671). It carries the per-session
        //    model/provider and the UTC date, which
        //    rolls every midnight — last means that rollover costs the tail
        //    instead of everything after it.
        push_runtime_info(&mut prompt, runtime_info);

        prompt
    }

    /// Append a compact, render-time index of the user's available slash
    /// commands (`commands.toml`) and skills (`skills/<name>/SKILL.md`). Gated
    /// on existence — nothing is added when there are none.
    ///
    /// This is the always-on AWARENESS layer: in lazy-tools mode the agent
    /// otherwise can't know about commands/skills added at runtime — they're
    /// not tools (so `tool_search` won't surface them), and TOOLS.md is
    /// on-demand and lists only built-ins. The skill `description` is exactly
    /// what "the LLM reads to decide when to invoke", so it has to be here.
    fn push_commands_and_skills(&self, prompt: &mut String) {
        let commands =
            crate::brain::commands::CommandLoader::from_brain_path(&self.workspace_path).load();
        let skills = crate::brain::skills::load_all_skills();
        if commands.is_empty() && skills.is_empty() {
            return;
        }

        let clip = |s: &str, n: usize| -> String {
            let s = s.trim();
            if s.chars().count() <= n {
                s.to_string()
            } else {
                format!("{}…", s.chars().take(n).collect::<String>())
            }
        };

        prompt.push_str("--- Available Commands & Skills ---\n");
        if !commands.is_empty() {
            prompt.push_str("User slash commands — run with the `slash_command` tool:\n");
            for c in &commands {
                let desc = c.description.trim();
                if desc.is_empty() {
                    prompt.push_str(&format!("- {}\n", c.name));
                } else {
                    prompt.push_str(&format!("- {}: {}\n", c.name, clip(desc, 100)));
                }
            }
        }
        if !skills.is_empty() {
            prompt.push_str(
                "Skills — saved workflows triggered by `<slash>`. When a skill's description \
                 matches the task, run/offer it:\n",
            );
            for s in &skills {
                prompt.push_str(&format!(
                    "- {}: {}\n",
                    s.slash_name,
                    clip(&s.description, 120)
                ));
            }
        }
        prompt.push('\n');
    }

    /// Scan the working directory for project directive files and append a
    /// tiered "Project Directive Files" index to the prompt.
    ///
    /// Auto-discovers the directive / rule files of the major AI coding agents
    /// (Claude Code, Cursor, Windsurf, Cline, Gemini, GitHub Copilot, OpenCode,
    /// and the cross-tool AGENTS.md convention) in an arbitrary repo root and
    /// surfaces them as fetchable contextual files. `.cursor/rules`,
    /// `.claude/rules` and `.clinerules` directories are walked recursively and
    /// their frontmatter classifies each rule into always / conditional /
    /// on-demand tiers (see `crate::brain::directives`).
    ///
    /// Filenames-only index (not full content injection), so it's cheap and
    /// survives compaction since the preamble rebuilds every turn. The agent
    /// reads them on demand via `read_file`.
    ///
    /// `working_dir` arrives tilde-collapsed (`~/...`) per the `RuntimeInfo`
    /// contract, so it MUST be expanded before any filesystem op. Gated on
    /// existence: nothing is added when no directive files are found.
    fn push_project_directives(&self, prompt: &mut String, working_dir: Option<&str>) {
        let Some(wd) = working_dir else {
            return;
        };
        let root = crate::brain::tools::error::expand_tilde(wd);
        let files = crate::brain::directives::discover(&root);
        if files.is_empty() {
            return;
        }
        let display = crate::brain::tools::error::collapse_home(&root);
        prompt.push_str(&crate::brain::directives::render(&display, &files));
    }
}

/// Header that opens the Runtime Info block in a rendered brain.
///
/// The block is IN the system prompt and therefore inside whatever prefix the
/// provider caches — there is no second, uncached copy (#658's split was removed
/// for the reason `LLMRequest::with_system` states). One home, used by the
/// assembler and by the tests that locate the block, so a rename cannot drift.
pub const RUNTIME_INFO_HEADER: &str = "--- Runtime Info ---";

/// Strip the FOLLOW-UP SUGGESTIONS paragraph from a rendered brain (#129,
/// owner-approved 2026-09-08). Headless sessions have `suggest_options`
/// removed from the registry (and hard-error as a backstop), so the preamble
/// paragraph instructing the model to call it must not ride along. The
/// paragraph is one logical block in the brain preamble: its header line plus
/// the paragraph body, terminated by the next blank line. Brains without the
/// paragraph (already stripped, or custom templates) are returned unchanged.
pub fn strip_followup_suggestions(brain: &str) -> String {
    const HEADER: &str = "FOLLOW-UP SUGGESTIONS — optional, end of turn:";
    let Some(start) = brain.find(HEADER) else {
        return brain.to_string();
    };
    // End of paragraph = next blank line after the header line.
    let after_header = start + HEADER.len();
    let end = brain[after_header..]
        .find("\n\n")
        .map(|i| after_header + i)
        .unwrap_or(brain.len());
    let mut out = String::with_capacity(brain.len());
    out.push_str(brain[..start].trim_end());
    out.push_str("\n\n");
    out.push_str(brain[end..].trim_start());
    out
}

/// Marker line identifying the Telegram channel capabilities block (fork
/// #295, upstream #1773). Also the first line of
/// [`telegram_channel_capabilities`]; use [`has_telegram_channel_capabilities`]
/// to test a rendered brain for it.
pub const TELEGRAM_CHANNEL_CAPABILITIES_MARKER: &str = "--- TELEGRAM CHANNEL CAPABILITIES ---";

/// Marker line identifying the generic channel file-delivery block (#1773),
/// injected for channel-bound sessions whose channel has no renderer
/// capabilities block of its own yet.
pub const CHANNEL_FILE_DELIVERY_MARKER: &str = "--- CHANNEL FILE DELIVERY ---";

/// The Telegram channel capabilities preamble injected into the system brain
/// of a session bound to the Telegram channel (fork #295, upstream #1773).
///
/// Serves the compiled-in default (`prompts/channel_capabilities.default.md`,
/// #1258). The live injection site uses [`telegram_channel_capabilities_for`]
/// so a profile override is honoured.
pub fn telegram_channel_capabilities() -> String {
    telegram_block(channel_capabilities::compiled_default())
}

/// [`telegram_channel_capabilities`] with the profile override at
/// `<profile_home>/prompts/channel_capabilities.md` honoured (#1258), failing
/// open to the compiled-in default.
pub fn telegram_channel_capabilities_for(profile_home: &Path) -> String {
    telegram_block(channel_capabilities::load(profile_home))
}

/// Marker + Telegram body + the shared file-delivery body, in that order.
fn telegram_block(capabilities: &channel_capabilities::ChannelCapabilities) -> String {
    format!(
        "{TELEGRAM_CHANNEL_CAPABILITIES_MARKER}\n{}\n{}",
        capabilities.telegram_body(),
        capabilities.file_delivery_body()
    )
}

/// The generic channel file-delivery block for channel-bound sessions whose
/// channel does not (yet) carry renderer capability lines (#1773).
///
/// Serves the compiled-in default; [`channel_file_delivery_capabilities_for`]
/// is the profile-override-aware entry point.
pub fn channel_file_delivery_capabilities() -> String {
    file_delivery_block(channel_capabilities::compiled_default())
}

/// [`channel_file_delivery_capabilities`] with the profile override at
/// `<profile_home>/prompts/channel_capabilities.md` honoured (#1258).
pub fn channel_file_delivery_capabilities_for(profile_home: &Path) -> String {
    file_delivery_block(channel_capabilities::load(profile_home))
}

/// Marker + the shared file-delivery body.
fn file_delivery_block(capabilities: &channel_capabilities::ChannelCapabilities) -> String {
    format!(
        "{CHANNEL_FILE_DELIVERY_MARKER}\n{}",
        capabilities.file_delivery_body()
    )
}

/// True when `brain` already carries the Telegram capabilities block.
pub fn has_telegram_channel_capabilities(brain: &str) -> bool {
    brain.contains(TELEGRAM_CHANNEL_CAPABILITIES_MARKER)
}

/// True when `brain` already carries the generic file-delivery block.
pub fn has_channel_file_delivery(brain: &str) -> bool {
    brain.contains(CHANNEL_FILE_DELIVERY_MARKER)
}

/// Insert `block` into a rendered brain before the `--- Runtime Info ---`
/// section (or at the end if Runtime Info is not present). Idempotent per
/// `marker`: a brain already carrying it is returned unchanged.
fn insert_before_runtime_info(brain: &str, block: &str, marker: &str) -> String {
    if brain.contains(marker) {
        return brain.to_string();
    }
    const RUNTIME_INFO_HEADER: &str = "--- Runtime Info ---";
    if let Some(pos) = brain.find(RUNTIME_INFO_HEADER) {
        let mut out = String::with_capacity(brain.len() + block.len() + 2);
        out.push_str(brain[..pos].trim_end());
        out.push_str("\n\n");
        out.push_str(block);
        out.push_str("\n\n");
        out.push_str(&brain[pos..]);
        out
    } else {
        let mut out = String::with_capacity(brain.len() + block.len() + 2);
        let trimmed = brain.trim_end();
        out.push_str(trimmed);
        if !trimmed.is_empty() {
            out.push_str("\n\n");
        }
        out.push_str(block);
        out.push('\n');
        out
    }
}

/// Inject the Telegram channel capabilities block into a rendered brain
/// (fork #295, upstream #1773). Idempotent.
///
/// Serves the compiled-in default; [`inject_telegram_channel_capabilities_for`]
/// honours a profile override.
pub fn inject_telegram_channel_capabilities(brain: &str) -> String {
    insert_before_runtime_info(
        brain,
        &telegram_channel_capabilities(),
        TELEGRAM_CHANNEL_CAPABILITIES_MARKER,
    )
}

/// [`inject_telegram_channel_capabilities`] with the profile override at
/// `<profile_home>/prompts/channel_capabilities.md` honoured (#1258).
pub fn inject_telegram_channel_capabilities_for(brain: &str, profile_home: &Path) -> String {
    insert_before_runtime_info(
        brain,
        &telegram_channel_capabilities_for(profile_home),
        TELEGRAM_CHANNEL_CAPABILITIES_MARKER,
    )
}

/// Inject the generic channel file-delivery block into a rendered brain
/// (#1773). Idempotent.
///
/// Serves the compiled-in default; [`inject_channel_file_delivery_for`]
/// honours a profile override.
pub fn inject_channel_file_delivery(brain: &str) -> String {
    insert_before_runtime_info(
        brain,
        &channel_file_delivery_capabilities(),
        CHANNEL_FILE_DELIVERY_MARKER,
    )
}

/// [`inject_channel_file_delivery`] with the profile override at
/// `<profile_home>/prompts/channel_capabilities.md` honoured (#1258).
pub fn inject_channel_file_delivery_for(brain: &str, profile_home: &Path) -> String {
    insert_before_runtime_info(
        brain,
        &channel_file_delivery_capabilities_for(profile_home),
        CHANNEL_FILE_DELIVERY_MARKER,
    )
}

/// Per-session channel awareness (#1773): Telegram-bound sessions get the
/// renderer capabilities block (fork #295); any other channel-bound session
/// gets the file-delivery block; unbound (TUI, cron) sessions get neither.
/// `telegram_bound` should come from the Telegram ownership state,
/// `channel_bound` from the generic channel-ownership probe.
///
/// Serves the compiled-in default;
/// [`inject_channel_capabilities_for`] honours a profile override.
pub fn inject_channel_capabilities(
    brain: &str,
    telegram_bound: bool,
    channel_bound: bool,
) -> String {
    if telegram_bound {
        inject_telegram_channel_capabilities(brain)
    } else if channel_bound {
        inject_channel_file_delivery(brain)
    } else {
        brain.to_string()
    }
}

/// [`inject_channel_capabilities`] with the profile override at
/// `<profile_home>/prompts/channel_capabilities.md` honoured (#1258).
///
/// `profile_home` is `None` when no brain workspace is wired (a static
/// `default_system_brain` with no rebuild handle), in which case the
/// compiled-in default is served.
pub fn inject_channel_capabilities_for(
    brain: &str,
    telegram_bound: bool,
    channel_bound: bool,
    profile_home: Option<&Path>,
) -> String {
    let Some(profile_home) = profile_home else {
        return inject_channel_capabilities(brain, telegram_bound, channel_bound);
    };
    if telegram_bound {
        inject_telegram_channel_capabilities_for(brain, profile_home)
    } else if channel_bound {
        inject_channel_file_delivery_for(brain, profile_home)
    } else {
        brain.to_string()
    }
}

/// Runtime information injected into the system brain.
#[derive(Debug, Clone, Default)]
pub struct RuntimeInfo {
    pub model: Option<String>,
    pub provider: Option<String>,
    /// Pre-collapsed via `tools::error::collapse_home` so `$HOME` is
    /// rendered as `~/...` — saves tokens AND keeps the username out
    /// of every prompt's cache key. Callers MUST call `collapse_home`
    /// before stuffing a real path here.
    pub working_directory: Option<String>,
}

/// Rewrite the `Model:` and `Provider:` lines inside the `--- Runtime Info ---`
/// section of a rendered brain with the session's resolved values.
///
/// The brain is rendered from a `RuntimeInfo` snapshot frozen at startup, so
/// it carries the DEFAULT provider's name and model. A session that swapped
/// providers afterwards (per-session `/models` pick, channel provider sync,
/// sticky fallback) keeps sending that stale pair in its prompt, and the model
/// mis-reports what it is running on when asked. Every display surface already
/// resolves through `provider_model_for_session()`; this makes the prompt do
/// the same at injection time.
///
/// Only the Runtime Info section is touched: `Model:`/`Provider:` occurrences
/// elsewhere (brain files, memories) stay intact. No-op when the section or
/// the lines are absent (cron daemon path renders without runtime info).
pub fn override_runtime_model_provider(brain: &str, model: &str, provider: &str) -> String {
    const MARKER: &str = "--- Runtime Info ---";
    if !brain.contains(MARKER) {
        return brain.to_string();
    }
    let mut out = String::with_capacity(brain.len());
    let mut in_section = false;
    for line in brain.split_inclusive('\n') {
        let trimmed = line.trim_end();
        if trimmed == MARKER {
            in_section = true;
        } else if in_section && trimmed.starts_with("--- ") {
            in_section = false;
        }
        if in_section && trimmed.starts_with("Model: ") {
            out.push_str(&format!("Model: {}\n", model));
        } else if in_section && trimmed.starts_with("Provider: ") {
            out.push_str(&format!("Provider: {}\n", provider));
        } else {
            out.push_str(line);
        }
    }
    out
}

// `override_runtime_working_directory` used to live here (#703): it patched the
// `Working directory:` line inside `--- Runtime Info ---` to the session's own
// cwd, because the brain renders from one global cwd while the directory is
// per-session. That line is GONE — the live path is no longer rendered into the
// system prompt at all, since it moves on every `/cd` and the prompt sits inside
// the provider's cached prefix. A rewriter aimed at a line nobody writes is dead
// machinery, so it went with the line. The per-session value now rides the
// message tail (`AgentService::augment_user_message`) and every bash result
// header (`cwd=`), both re-stamped per turn.

/// Render the Runtime Info block: model / provider, the working-directory
/// MECHANISM (never its live value), the home anchor and expansion rule,
/// OpenCrabs version, OS, current date, known paths, and compiled features. Rendered by `build_core_brain` so every surface
/// can't drift and BOTH surface compiled features + known paths — the headless
/// the headless one-shot path used to omit them (#671).
///
/// Everything here is inside the system prompt, so the per-session values (model,
/// provider, date) sit in the cached prefix and moving any of them breaks the
/// provider's cache. That is a bounded cost — one break per session start, not
/// per turn — and it is why the date is day-granular (#153) and the time-of-day
/// lives in a message-tail marker instead.
///
/// The working directory used to be one of those values. It is not any more: a
/// `/cd` is a per-TURN event, so caching it bought a break on every move. Only
/// the mechanism is rendered here; the live path rides the message tail and the
/// bash result header, both re-stamped per turn.
fn push_runtime_info(prompt: &mut String, runtime_info: Option<&RuntimeInfo>) {
    let Some(info) = runtime_info else {
        return;
    };
    prompt.push_str(RUNTIME_INFO_HEADER);
    prompt.push('\n');
    if let Some(ref model) = info.model {
        prompt.push_str(&format!("Model: {}\n", model));
    }
    if let Some(ref provider) = info.provider {
        prompt.push_str(&format!("Provider: {}\n", provider));
    }
    // The live cwd is deliberately NOT rendered here. It is a per-session value
    // that moves on every `/cd`, and this block sits inside whatever prefix the
    // provider caches — so interpolating it bought one cache break per move and
    // told the model a fact that goes stale the moment the session moves. What
    // stays is the MECHANISM (static text, zero churn) plus the two anchors that
    // are machine-constant; the live value rides the message tail instead
    // (`augment_user_message`) and the bash result header, both of which are
    // re-stamped every turn and therefore always current.
    push_working_directory_mutability_rule(prompt);
    push_home_anchor_and_expansion_rule(prompt);
    // Compile-time version so the agent has ground truth for "what version are
    // you?" instead of hallucinating (#183).
    prompt.push_str(&format!(
        "OpenCrabs version: v{}\n",
        env!("CARGO_PKG_VERSION")
    ));
    prompt.push_str(&format!("OS: {}\n", std::env::consts::OS));
    // Date-only timestamp (YYYY-MM-DD (UTC)). The system prompt is sent as a
    // single string across all providers to keep tool-calling reliable (#693).
    // Placing second-granular time here would bust prefix caching on every turn.
    // Moving live time-of-day awareness to message-tail markers (#153) lets the
    // system prompt stay byte-stable for 24 hours.
    prompt.push_str(&format!(
        "Current date: {} (UTC)\n",
        chrono::Utc::now().format("%Y-%m-%d")
    ));
    push_known_paths(prompt);
    push_compiled_features(prompt);
    prompt.push('\n');
}

/// Tell the model that the working directory is a per-session value it can
/// move, not a fixed fact.
///
/// Before this line the prompt rendered `Working directory:` as a bare fact and
/// named no way to change it, so the model re-entered a project directory with
/// a leading `cd` on 62% of detached bash calls instead of moving the session
/// (#1244). Both mechanisms already existed and worked: `config_manager`
/// `set_working_directory` (per-session since #703) and bash's `working_dir`
/// argument. Naming them is a prompt string, not a new mechanism.
///
/// Static text on purpose — no per-session value is interpolated, so this adds
/// nothing to the cached-prefix churn. It is also the ONLY place the prompt
/// tells the model where to find the live value: the cwd itself is not rendered
/// here at all, because it moves on every `/cd` and this block is inside the
/// cached prefix.
fn push_working_directory_mutability_rule(prompt: &mut String) {
    prompt.push_str(
        "Working directory is per-session and mutable: `config_manager` \
         `set_working_directory` moves this session (every tool follows), and \
         `bash`'s `working_dir` argument scopes a single call. Each bash call is \
         a fresh shell, so a leading `cd` changes nothing for the next call — \
         prefer `working_dir` or `git -C <path>` over prefixing `cd`. The live \
         value is NOT in this block: read it from the `[Working directory: ...]` \
         marker on the newest user message, or from any bash result's `cwd=` \
         field, both of which are re-stamped every turn.\n",
    );
}

/// Append the home-anchor + tilde-expansion rule right after the
/// working-directory mechanism line.
///
/// The 2026-04-26 regression: collapsing `$HOME → ~` in the prompt
/// also stripped the literal username (e.g. `adolfousierstudio`) the
/// model used to parrot back when constructing absolute paths. With
/// nothing to copy from, the model started inventing one — typically
/// the user's first name from git config (`/Users/adolfo/...`),
/// breaking every shell command that needed an absolute path.
///
/// The fix is two short lines:
///
/// 1. Anchor `~` to the literal home so the model has ground truth if
///    it ever needs to expand it (defense in depth).
/// 2. Tell the model not to expand it itself — the shell handles `~`,
///    so passing `~/foo` to bash always works.
fn push_home_anchor_and_expansion_rule(prompt: &mut String) {
    if let Some(home) = dirs::home_dir().and_then(|p| p.to_str().map(String::from)) {
        prompt.push_str(&format!(
            "Home: {} (the '~' in paths above expands to this)\n",
            home
        ));
    }
    prompt.push_str(
        "Path expansion: when invoking shell tools (bash, etc.), pass `~/...` paths verbatim — \
         the shell expands `~` for you. Do NOT substitute `/Users/<name>/...` yourself; if you \
         need an absolute form, copy the `Home:` line above exactly.\n",
    );
}

/// List of OpenCrabs features compiled into this binary. Built at
/// runtime from `cfg!(feature = "...")` checks against every feature
/// declared in `Cargo.toml::[features]`. Used to teach the agent
/// what it already has — without this, newly-onboarded users get
/// told "let me implement local STT from scratch" when local-stt is
/// already a default feature with a working backend.
///
/// If you add a new feature to `Cargo.toml`, add it here too — the
/// `prompt_compiled_features_test::all_cargo_features_are_listed`
/// sentinel will fail otherwise.
pub(crate) fn compiled_features() -> Vec<&'static str> {
    let mut out = Vec::new();
    if cfg!(feature = "telegram") {
        out.push("telegram");
    }
    if cfg!(feature = "telegram-userbot") {
        out.push("telegram-userbot");
    }
    if cfg!(feature = "whatsapp") {
        out.push("whatsapp");
    }
    if cfg!(feature = "discord") {
        out.push("discord");
    }
    if cfg!(feature = "slack") {
        out.push("slack");
    }
    if cfg!(feature = "trello") {
        out.push("trello");
    }
    if cfg!(feature = "local-stt") {
        out.push("local-stt");
    }
    if cfg!(feature = "local-tts") {
        out.push("local-tts");
    }
    if cfg!(feature = "browser") {
        out.push("browser");
    }
    if cfg!(feature = "rtk") {
        out.push("rtk");
    }
    if cfg!(feature = "pdfium") {
        out.push("pdfium");
    }
    if cfg!(feature = "code-graph") {
        out.push("code-graph");
    }
    if cfg!(feature = "codemode") {
        out.push("codemode");
    }
    if cfg!(feature = "profiling") {
        out.push("profiling");
    }
    if cfg!(feature = "eval") {
        out.push("eval");
    }
    out
}

/// Append the "Built-in features" line that surfaces what's compiled
/// into this binary so the agent reaches for existing capabilities
/// instead of writing new ones from scratch (issue: new user asked
/// for "local STT/TTS implementation" and the agent started coding
/// when both are default features with working backends).
pub(crate) fn push_compiled_features(prompt: &mut String) {
    let features = compiled_features();
    if features.is_empty() {
        return;
    }
    prompt.push_str(&format!(
        "Built-in features compiled into this binary: {}\n\
         Before implementing any of these capabilities from scratch, USE the built-in. \
         If the user asks for a feature listed here, it already works — don't re-build it. \
         If a listed feature seems inactive (e.g. STT/TTS for a voice note), it is \
         UNCONFIGURED, not missing — configure it yourself (base_url, a local/offline model, \
         or enable the provider via `config_manager` / `/onboard` / `/models`); never write a \
         replacement. Only if they ask for a Cargo feature NOT in this list (e.g. `pdfium`) \
         tell them to rebuild with `--features <name>` instead of writing fresh code.\n",
        features.join(", ")
    ));
}

/// Append a "Known paths" section to the runtime info so when the
/// user says "check the logs" the agent knows EXACTLY where to look
/// instead of grepping random places in the working directory.
///
/// All paths are anchored under `~/.opencrabs/` (the same root the
/// home-anchor line teaches the agent to expand to). We list the
/// surfaces the agent reaches for repeatedly:
/// - logs (rotated daily; the agent always wants today's file)
/// - config & keys (when the user asks about settings)
/// - brain files (already enumerated elsewhere but listed here as
///   the canonical disk path)
/// - in-flight plans (per-session JSON the plan tool persists)
///
/// Keep this list short. Anything that's not a recurring user
/// question stays out; the goal is "next time you're told 'check
/// the logs' you don't grep .git/".
pub(crate) fn push_known_paths(prompt: &mut String) {
    // Anchor EVERY path on the active profile's home, not a hardcoded
    // `~/.opencrabs/`. Under `-p devops` the home is
    // `~/.opencrabs/profiles/devops/`, so config/keys/logs all live there —
    // telling the agent the default root made it edit the wrong profile's
    // config when asked to change settings.
    // Collapse to `~/…` so default renders `~/.opencrabs/` and a profile
    // renders `~/.opencrabs/profiles/<name>/` — readable and profile-correct.
    let home = crate::brain::tools::error::collapse_home(&crate::config::opencrabs_home());
    // Always state the profile — including the default. A missing statement
    // (the old `None => ""`) left the agent unable to answer "which profile am
    // I?" on the default instance.
    let profile_note = match crate::config::profile::active_profile() {
        Some(name) => format!(
            " (this instance runs under profile '{name}' — the paths below are \
             profile-scoped; do NOT touch the default ~/.opencrabs/ root)"
        ),
        None => " (this instance runs under the DEFAULT profile, ~/.opencrabs/)".to_string(),
    };
    prompt.push_str(&format!(
        "\nKnown paths{profile_note}:\n\
         - Logs: {home}/logs/opencrabs.YYYY-MM-DD (daily, today is the most relevant)\n\
         - Config: {home}/config.toml\n\
         - Keys: {home}/keys.toml\n\
         - Brain files: {home}/{{SOUL,USER,AGENTS,TOOLS,MEMORY,CODE}}.md\n\
         - Plans: {home}/agents/session/.opencrabs_plan_<session-id>.json\n\
         - Projects: {home}/projects/<slug>/files/ (persistent per-project artifacts)\n\
         - Channel attachments: {home}/channel_attachments/<platform>/ (files sent or \
         forwarded in a chat channel land here; best-effort store, aged files may be pruned)\n\
         Which PROFILE am I? The profile note above states it; manage profiles with \
         `opencrabs profile list` or relaunch with `-p <name>`. \
         What PROJECT is this session? The `[Working directory: …]` marker on each turn's \
         user message is the live value (and every bash result opens with `cwd=`) — confirm \
         with `pwd`; persistent project files live under \
         {home}/projects/. When the user asks about \"the project\", resolve it from the \
         working directory, not from memory. \
         When the user asks to check logs, read today's file at \
         {home}/logs/opencrabs.<today UTC date>. Do NOT grep the repo \
         working directory for log files — opencrabs never writes logs there. \
         When changing settings, prefer the `config_manager` tool (it writes the \
         correct profile's config.toml) over editing the file by path.\n",
    ));
}
