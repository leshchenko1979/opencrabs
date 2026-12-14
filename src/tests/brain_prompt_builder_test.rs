//! Tests for `BrainLoader::build_core_brain()`.
//!
//! Verifies the lean-injection model: USER.md is baked into every request;
//! SOUL.md and AGENTS.md (static, owns the brain-file routing model) ride in
//! the cached prefix, and the volatile sections — project directives, skills
//! index, Runtime Info — follow them with Runtime Info last (#890);
//! other files are listed only as an index so the agent can retrieve them on demand via `load_brain_file`.

use crate::brain::prompt_builder::*;

use tempfile::TempDir;

// ── helpers ───────────────────────────────────────────────────────────────────

fn loader(dir: &TempDir) -> BrainLoader {
    BrainLoader::new(dir.path().to_path_buf())
}

fn write(dir: &TempDir, name: &str, content: &str) {
    std::fs::write(dir.path().join(name), content).unwrap();
}

// ── commands & skills awareness index ─────────────────────────────────────────

#[test]
fn core_brain_lists_user_commands_and_skills() {
    let dir = TempDir::new().unwrap();
    // A user-defined slash command in commands.toml (the runtime-added case).
    write(
        &dir,
        "commands.toml",
        "[[commands]]\nname = \"/deploy\"\ndescription = \"Build and ship to prod\"\nprompt = \"deploy now\"\n",
    );
    let brain = loader(&dir).build_core_brain(None, true);

    // In lazy-tools mode this index is the only way the agent learns a
    // runtime-added command/skill exists — it must be injected inline.
    assert!(
        brain.contains("Available Commands & Skills"),
        "commands/skills index header missing"
    );
    assert!(
        brain.contains("/deploy") && brain.contains("Build and ship to prod"),
        "user command + description must be listed: {brain}"
    );
    // The agent must run a command via the slash_command tool — say so.
    assert!(
        brain.contains("slash_command"),
        "index must tell the agent how to run a command"
    );
    // Built-in skills are always available (embedded) and must be surfaced too,
    // since their description is what the LLM reads to decide when to invoke.
    assert!(brain.contains("Skills —"), "skills section missing");
}

// ── core files are injected ───────────────────────────────────────────────────

#[test]
fn test_core_brain_contains_preamble() {
    let dir = TempDir::new().unwrap();
    let brain = loader(&dir).build_core_brain(None, true);
    assert!(
        brain.contains("You are OpenCrabs"),
        "preamble must always be present"
    );
}

#[test]
fn test_core_brain_forbids_tests_writing_the_live_config() {
    // The rule lives in the always-loaded preamble, not only in an on-demand
    // brain file: an agent writing a test must see it before it reaches for
    // the wizard's save without a home override.
    //
    // The sentinels are the rule's OPERATIVE text — the override it must use
    // and the guard that catches a leak. The old `#1399` pointer was incident
    // narrative and was removed from the preamble on owner order; asserting a
    // changelog reference here only re-pinned what that order deleted.
    let dir = TempDir::new().unwrap();
    let brain = loader(&dir).build_core_brain(None, true);
    assert!(
        brain.contains("TESTS NEVER WRITE THE LIVE CONFIG OR KEYS"),
        "the live-config test rule must be in the preamble"
    );
    assert!(
        brain.contains("with_home_override") && brain.contains("cfg(test)"),
        "the rule must name the override a test must use and the guard that catches a leak"
    );
}

#[test]
fn preamble_states_table_rendering_mechanics() {
    // #689: telling the agent to "use tables" is not enough — a weaker model
    // collapses them onto one line and Telegram renders raw pipes. The preamble
    // must spell out the mechanics: own line, header, `|---|` separator, each
    // row on its own line, no inline label. Sentinel so this guidance can't be
    // silently dropped in a future edit.
    let dir = TempDir::new().unwrap();
    let brain = loader(&dir).build_core_brain(None, true);
    assert!(
        brain.contains("WRITE TABLES SO THEY RENDER"),
        "preamble must state the table-rendering mechanics"
    );
    assert!(
        brain.contains("separator row") && brain.contains("own line"),
        "table mechanics must mention the separator row and own-line rows"
    );
}

#[test]
fn test_soul_md_is_injected_in_core() {
    let dir = TempDir::new().unwrap();
    write(&dir, "SOUL.md", "Be helpful and precise.");
    let brain = loader(&dir).build_core_brain(None, true);
    assert!(
        brain.contains("Be helpful and precise."),
        "SOUL.md must be injected in core brain"
    );
}

#[test]
fn test_user_md_is_injected_in_core() {
    let dir = TempDir::new().unwrap();
    write(&dir, "USER.md", "Name: Alice\nRole: Engineer");
    let brain = loader(&dir).build_core_brain(None, true);
    assert!(
        brain.contains("Name: Alice"),
        "USER.md must be injected in core brain"
    );
}

// ── contextual files are NOT injected inline ──────────────────────────────────

/// The whole point of the optimisation: contextual files must NOT be baked into
/// every request. The agent should retrieve them via `load_brain_file` only when
/// the request actually needs them.
#[test]
fn test_identity_md_not_injected_in_core_brain() {
    let dir = TempDir::new().unwrap();
    let brain = loader(&dir).build_core_brain(None, true);
    assert!(!brain.contains("I am OpenCrabs the crab."),);
}

#[test]
fn test_memory_md_not_injected_in_core_brain() {
    let dir = TempDir::new().unwrap();
    write(&dir, "MEMORY.md", "SECRET_PROJECT_NOTES: do not leak.");
    let brain = loader(&dir).build_core_brain(None, true);
    assert!(
        !brain.contains("SECRET_PROJECT_NOTES"),
        "MEMORY.md content must NOT be injected inline — only listed in the memory index"
    );
}

#[test]
fn test_agents_md_injected_in_core_brain() {
    // AGENTS.md is always-loaded (it owns the enforced hard rules) — its content
    // MUST be injected inline so the safety/permission gates are in context every
    // turn and survive compaction, not merely listed in the on-demand index.
    let dir = TempDir::new().unwrap();
    write(&dir, "AGENTS.md", "WORKSPACE_RULE: always commit");
    let brain = loader(&dir).build_core_brain(None, true);
    assert!(
        brain.contains("WORKSPACE_RULE"),
        "AGENTS.md content MUST be injected inline (always-loaded hard rules)"
    );
}

#[test]
fn test_tools_md_not_injected_in_core_brain() {
    // TOOLS.md moved back to contextual on 2026-05-03 (eb58c63f) to slim
    // the always-on prompt. Content must NOT be inline; only listed in the
    // index so the agent retrieves it via `load_brain_file` when relevant.
    let dir = TempDir::new().unwrap();
    write(&dir, "TOOLS.md", "TOOL_NOTE: use cargo test");
    let brain = loader(&dir).build_core_brain(None, true);
    assert!(
        !brain.contains("TOOL_NOTE"),
        "TOOLS.md content must NOT be injected inline (it is contextual)"
    );
    assert!(
        brain.contains("TOOLS.md"),
        "TOOLS.md must still be listed in the context-file index"
    );
}

#[test]
fn test_security_md_not_injected_in_core_brain() {
    let dir = TempDir::new().unwrap();
    write(&dir, "SECURITY.md", "POLICY: never expose keys");
    let brain = loader(&dir).build_core_brain(None, true);
    assert!(
        !brain.contains("POLICY: never expose keys"),
        "SECURITY.md content must NOT be injected inline"
    );
}

#[test]
fn test_code_md_not_injected_in_core_brain() {
    let dir = TempDir::new().unwrap();
    write(&dir, "CODE.md", "RULE: use snake_case");
    let brain = loader(&dir).build_core_brain(None, true);
    assert!(
        !brain.contains("RULE: use snake_case"),
        "CODE.md content must NOT be injected inline"
    );
}

// ── memory index is present when contextual files exist ──────────────────────

/// The memory index tells the agent WHAT is available to retrieve. Without it,
/// the agent would not know to call `load_brain_file`.
#[test]
fn test_memory_index_present_when_contextual_files_exist() {
    let dir = TempDir::new().unwrap();
    write(&dir, "MEMORY.md", "some notes");
    let brain = loader(&dir).build_core_brain(None, true);
    assert!(
        brain.contains("Available Context Files"),
        "memory index section must appear when contextual files exist"
    );
    assert!(
        brain.contains("load_brain_file"),
        "memory index must mention the load_brain_file tool"
    );
}

#[test]
fn test_memory_index_lists_existing_files_only() {
    let dir = TempDir::new().unwrap();
    // MEMORY.md does NOT exist
    let brain = loader(&dir).build_core_brain(None, true);
    // The dynamic "Available Context Files" index must not OFFER MEMORY.md as
    // loadable when it's absent. Match the index-entry format (`- **MEMORY.md**`)
    // rather than the bare name, since the preamble's brain-file ownership map
    // legitimately references file names regardless of which exist on disk.
    assert!(
        !brain.contains("- **MEMORY.md**"),
        "index must NOT list MEMORY.md as loadable (does not exist)"
    );
}

#[test]
fn test_memory_index_absent_when_no_contextual_files_exist() {
    let dir = TempDir::new().unwrap();
    // Only SOUL.md and USER.md — no contextual files
    write(&dir, "SOUL.md", "I am a crab.");
    write(&dir, "USER.md", "Name: Alice");
    let brain = loader(&dir).build_core_brain(None, true);
    assert!(
        !brain.contains("Available Context Files"),
        "memory index must be absent when no contextual files exist"
    );
}

// ── brain directory path is exposed ──────────────────────────────────────────

/// Regression guard: when TOOLS.md was always-on it carried the literal
/// `~/.opencrabs/` path inside its body, anchoring the agent to where brain
/// files live. After 2026-05-03 (eb58c63f) TOOLS.md became contextual and that
/// anchor disappeared, leaving the agent grep'ing the codebase to find paths.
/// The index header MUST now expose the brain dir path explicitly.
#[test]
fn test_memory_index_exposes_brain_directory_path() {
    let dir = TempDir::new().unwrap();
    write(&dir, "MEMORY.md", "notes");
    let brain = loader(&dir).build_core_brain(None, true);
    let dir_str = dir.path().display().to_string();
    assert!(
        brain.contains(&format!("Brain directory: {}/", dir_str))
            || brain.contains(&format!("(in {}/)", dir_str)),
        "context-file index must show the brain directory path so the agent \
         knows where the files live; brain was:\n{}",
        brain
    );
}

#[test]
fn test_memory_index_lists_user_created_md_files() {
    let dir = TempDir::new().unwrap();
    write(&dir, "MEMORY.md", "notes");
    write(&dir, "custom.md", "some user-created notes");
    let brain = loader(&dir).build_core_brain(None, true);
    assert!(
        brain.contains("custom.md"),
        "user-created .md files must be discoverable in the index"
    );
    assert!(
        !brain.contains("user notes about agentverse"),
        "user-created file CONTENT must NOT be inlined — only the name"
    );
}

// ── on-demand guidance is present ────────────────────────────────────────────

#[test]
fn test_load_guidance_tells_agent_when_to_retrieve() {
    let dir = TempDir::new().unwrap();
    write(&dir, "MEMORY.md", "notes");
    let brain = loader(&dir).build_core_brain(None, true);
    // Agent must know WHEN to call load_brain_file
    assert!(
        brain.contains("Load proactively when"),
        "brain must contain guidance on when to load contextual files"
    );
}

// ── runtime info ─────────────────────────────────────────────────────────────

#[test]
fn test_runtime_info_included_in_core_brain() {
    let dir = TempDir::new().unwrap();
    let info = RuntimeInfo {
        model: Some("claude-sonnet-4-6".to_string()),
        provider: Some("anthropic".to_string()),
        working_directory: Some("/home/user/project".to_string()),
    };
    let brain = loader(&dir).build_core_brain(Some(&info), true);
    assert!(brain.contains("claude-sonnet-4-6"));
    assert!(brain.contains("anthropic"));
    // The live cwd is deliberately NOT in the system prompt any more: it moves
    // on every `/cd` and the prompt sits inside the provider's cached prefix.
    // What renders is the mechanism plus a pointer to where the live value is.
    assert!(
        !brain.contains("/home/user/project"),
        "the live working directory must not be interpolated into the cached prefix"
    );
    assert!(
        brain.contains("Working directory is per-session and mutable"),
        "the mechanism line must still teach the model how to move the session"
    );
}

// ── SOUL.md position ─────────────────────────────────────────────────────────

/// AGENTS.md must still follow SOUL.md, but it is no longer the LAST section:
/// #890 moved the volatile sections (project directives, skills index, Runtime
/// Info) after the static brain, so a skills-index change or a UTC date roll no
/// longer invalidates SOUL + AGENTS in the provider's prefix cache.
#[test]
fn test_agents_md_follows_soul_md() {
    let dir = TempDir::new().unwrap();
    write(&dir, "SOUL.md", "PERSONALITY_MARKER_UNIQUE_12345");
    write(&dir, "AGENTS.md", "AGENTS_MARKER_UNIQUE_67890");
    write(&dir, "USER.md", "Name: Alice");
    let brain = loader(&dir).build_core_brain(None, true);
    let agents_pos = brain
        .find("AGENTS_MARKER_UNIQUE_67890")
        .expect("AGENTS.md must be in prompt");
    let soul_pos = brain
        .find("PERSONALITY_MARKER_UNIQUE_12345")
        .expect("SOUL.md must be in prompt");
    assert!(
        agents_pos > soul_pos,
        "AGENTS.md must come AFTER SOUL.md (AGENTS owns the brain-file routing model)"
    );
}

/// #890: the reorder is a pure PERMUTATION of the section set — nothing added,
/// nothing dropped — and Runtime Info is the FINAL section, so the UTC date
/// rollover invalidates only the tail instead of the ~33 KB of brain text that
/// used to follow it.
#[test]
fn volatile_sections_follow_the_static_brain_and_runtime_info_is_last() {
    let dir = TempDir::new().unwrap();
    let proj = dir.path().join("proj");
    std::fs::create_dir_all(&proj).unwrap();
    write(&dir, "USER.md", "Name: Alice");
    write(&dir, "SOUL.md", "PERSONALITY_MARKER_UNIQUE_12345");
    write(&dir, "AGENTS.md", "AGENTS_MARKER_UNIQUE_67890");
    write(
        &dir,
        "commands.toml",
        "[[commands]]\nname = \"/deploy\"\ndescription = \"Build and ship to prod\"\nprompt = \"deploy now\"\n",
    );
    std::fs::write(proj.join("CLAUDE.md"), "PROJECT_RULE_UNIQUE\n").unwrap();

    let info = RuntimeInfo {
        model: Some("test-model".to_string()),
        provider: Some("test-provider".to_string()),
        working_directory: Some(proj.to_string_lossy().to_string()),
    };
    let brain = loader(&dir).build_core_brain(Some(&info), true);

    // Every section header, in render order. A section header is a line that
    // opens with "--- " and closes with "---" (the preamble carries none).
    let headers: Vec<&str> = brain
        .lines()
        .filter(|l| l.starts_with("--- ") && l.trim_end().ends_with("---"))
        .collect();

    // The USER.md label comes from the surviving assembler's
    // `CORE_BRAIN_FILES` (`"user profile"`). The deleted `build_system_brain`
    // path labelled the same file `"user"` — the two paths had drifted, which
    // is part of why step 8 collapsed them into one (#1241).
    let expected = [
        "--- USER.md (user profile) ---",
        "--- SOUL.md (personality) ---",
        "--- AGENTS.md (workspace governance + enforced hard rules) ---",
        "--- Project Directive Files (in ",
        "--- Available Commands & Skills ---",
        "--- Runtime Info ---",
    ];
    assert_eq!(
        headers.len(),
        expected.len(),
        "section set changed — #890 must be a PERMUTATION, not an add/drop: {headers:#?}"
    );
    for (i, prefix) in expected.iter().enumerate() {
        assert!(
            headers[i].starts_with(prefix),
            "section {i} must be {prefix:?} (static brain first, volatile last), got {:?} — full order: {headers:#?}",
            headers[i]
        );
    }

    // Runtime Info is genuinely LAST: no section header follows it, and only
    // its own body (Known paths, compiled features) remains.
    let runtime_pos = brain
        .find(RUNTIME_INFO_HEADER)
        .expect("Runtime Info must be rendered");
    let after = &brain[runtime_pos + RUNTIME_INFO_HEADER.len()..];
    assert!(
        !after
            .lines()
            .any(|l| l.starts_with("--- ") && l.ends_with("---")),
        "Runtime Info must be the final section, found a header after it:\n{}",
        after.lines().take(8).collect::<Vec<_>>().join("\n")
    );
}

// ── skills section (issue #151) ───────────────────────────────────────────────

/// Skills descriptions must be injected into the system prompt so the LLM
/// can recommend or auto-dispatch them. Previously the `description` field
/// Skills are no longer injected into the system prompt.
/// TOOLS.md has a pointer to `/skills` for on-demand discovery.
#[test]
fn test_skills_section_absent_from_core_brain() {
    let dir = TempDir::new().unwrap();
    let brain = loader(&dir).build_core_brain(None, true);
    assert!(
        !brain.contains("--- Available Skills ---"),
        "skills section must NOT appear in core brain (moved to on-demand via TOOLS.md pointer)"
    );
}

// ── the single assembler: SECURITY/BOOT/HEARTBEAT are on-demand only ──────────

/// Owner ruling 2026-12-12 retired the core/non-core split: there is ONE
/// assembler, and the retained brain is preamble + USER + SOUL + AGENTS.
/// SECURITY.md, BOOT.md and HEARTBEAT.md used to be inlined by the full-mode
/// assembler, which only headless one-shot CLI runs and tests reached. They are
/// now contextual on every surface — listed in the index, loaded on demand.
#[test]
fn test_security_boot_heartbeat_are_never_inlined_but_stay_indexed() {
    let dir = TempDir::new().unwrap();
    write(&dir, "SOUL.md", "core soul");
    write(&dir, "USER.md", "Name: Alice");
    write(&dir, "AGENTS.md", "workspace rules");
    write(&dir, "SECURITY.md", "SECURITY_POLICY_TEXT");
    write(&dir, "BOOT.md", "BOOT_STARTUP_TEXT");
    write(&dir, "HEARTBEAT.md", "HEARTBEAT_TEXT");
    write(&dir, "MEMORY.md", "long term memory content");

    let brain = loader(&dir).build_core_brain(None, true);

    // The retained four ARE inline.
    assert!(
        brain.contains("You are OpenCrabs"),
        "preamble must be inline"
    );
    assert!(brain.contains("Name: Alice"), "USER.md must be inline");
    assert!(brain.contains("core soul"), "SOUL.md must be inline");
    assert!(
        brain.contains("workspace rules"),
        "AGENTS.md must be inline — it owns the enforced hard rules"
    );

    // The three the ruling drops are NOT, in any form.
    for (needle, file) in [
        ("SECURITY_POLICY_TEXT", "SECURITY.md"),
        ("BOOT_STARTUP_TEXT", "BOOT.md"),
        ("HEARTBEAT_TEXT", "HEARTBEAT.md"),
        ("long term memory content", "MEMORY.md"),
    ] {
        assert!(
            !brain.contains(needle),
            "{file} must NOT be inlined — it is contextual on every surface"
        );
    }

    // But each one is still discoverable: the index names the file so the
    // agent knows it exists and can `load_brain_file` it.
    for file in ["SECURITY.md", "BOOT.md", "HEARTBEAT.md", "MEMORY.md"] {
        assert!(
            brain.contains(file),
            "{file} must still be listed in the Available Context Files index"
        );
    }
}

// ── assembler regression tests (recovered from #248) ────────────────────────

#[test]
fn test_build_prompt_no_files() {
    let dir = TempDir::new().unwrap();
    let loader = BrainLoader::new(dir.path().to_path_buf());
    let prompt = loader.build_core_brain(None, true);

    // Should contain brain preamble even with no brain files
    assert!(prompt.contains("You are OpenCrabs"));
    // A second, independent anchor from a DIFFERENT preamble section: the old
    // one here was `CRITICAL RULE`, which lived in `finish_with_words` and went
    // with it in #1251.
    assert!(prompt.contains("TOOL CALL PROTOCOL"));
}

#[test]
fn test_build_prompt_with_soul() {
    let dir = TempDir::new().unwrap();
    std::fs::write(dir.path().join("SOUL.md"), "I am a helpful crab.").unwrap();

    let loader = BrainLoader::new(dir.path().to_path_buf());
    let prompt = loader.build_core_brain(None, true);

    assert!(prompt.contains("You are OpenCrabs"));
    assert!(prompt.contains("I am a helpful crab."));
    assert!(prompt.contains("SOUL.md"));
}

#[test]
fn test_build_prompt_with_runtime_info() {
    let dir = TempDir::new().unwrap();
    let loader = BrainLoader::new(dir.path().to_path_buf());
    let info = RuntimeInfo {
        model: Some("claude-sonnet-4-20250514".to_string()),
        provider: Some("anthropic".to_string()),
        working_directory: Some("/home/user/project".to_string()),
    };
    let prompt = loader.build_core_brain(Some(&info), true);

    assert!(prompt.contains("claude-sonnet-4-20250514"));
    assert!(prompt.contains("anthropic"));
    // The live cwd is deliberately NOT rendered: it moves on every `/cd` and
    // this block sits inside the provider's cached prefix, so interpolating it
    // bought one cache break per move. The MECHANISM stays; the value rides the
    // message tail and every bash result header (`prompt_cwd_out_of_prefix_test`).
    assert!(
        !prompt.contains("/home/user/project"),
        "the live cwd must not be interpolated into the cached prefix"
    );
    assert!(prompt.contains("Working directory is per-session and mutable"));
}

#[test]
fn test_skips_empty_files() {
    let dir = TempDir::new().unwrap();
    std::fs::write(dir.path().join("SOUL.md"), "  \n  ").unwrap();

    let loader = BrainLoader::new(dir.path().to_path_buf());
    let prompt = loader.build_core_brain(None, true);

    // Should NOT contain SOUL.md section header for empty content
    // (the filename may appear in brain_preamble() tool docs, so check for the section format)
    assert!(!prompt.contains("--- SOUL.md ("));
}

#[test]
fn test_override_runtime_model_provider_rewrites_only_runtime_info() {
    let brain = "--- MEMORY.md ---\nModel: keep-me\n\n--- Runtime Info ---\nModel: Qwen-Ambassador/Qwen3.7-Plus\nProvider: modelscope\nWorking directory: ~/x\n\n--- SOUL.md ---\nProvider: also-keep\n";
    let out = override_runtime_model_provider(brain, "claude-fable-5", "claude_cli");
    assert!(out.contains("Model: claude-fable-5\n"));
    assert!(out.contains("Provider: claude_cli\n"));
    assert!(!out.contains("Qwen3.7-Plus"));
    assert!(!out.contains("modelscope"));
    // Lines outside the Runtime Info section are untouched
    assert!(out.contains("Model: keep-me"));
    assert!(out.contains("Provider: also-keep"));
}

#[test]
fn test_override_runtime_model_provider_noop_without_section() {
    let brain = "--- SOUL.md ---\nModel: untouched\n";
    let out = override_runtime_model_provider(brain, "m", "p");
    assert_eq!(out, brain);
}

// `override_runtime_working_directory` was deleted along with the
// `Working directory:` line it rewrote: a rewriter aimed at a line nobody
// writes is dead machinery. The invariant it protected — one session's `cd`
// never leaking into another session's prompt — is now structural rather than
// textual, because no prompt carries a cwd at all. It is asserted where the
// value now lives: `runtime_info_home_anchor_test` (the prompt carries none)
// and `session_working_dir_isolation_test` (per-session handles stay isolated).

// ── Clarify-before-building instruction (#778) ───────────────────────────────
// The preamble had no instruction to gather context before implementing, so an
// ambiguous request got an invented interpretation and the user corrected an
// artifact instead of a premise.

#[test]
fn preamble_instructs_clarifying_before_implementation() {
    let brain = crate::brain::prompt_builder::brain_preamble();
    assert!(
        brain.contains("CLARIFY BEFORE YOU BUILD"),
        "the clarify instruction must survive preamble edits"
    );
    assert!(
        !brain.contains("follow_up_question"),
        "the removed question tool must not linger in prompt text"
    );
}

#[test]
fn the_clarify_instruction_carries_its_own_brakes() {
    // An agent that interviews before every small task is unusable, so the
    // exemptions are load-bearing, not decoration. Losing them in a future
    // edit would be worse than not having the instruction at all.
    let brain = crate::brain::prompt_builder::brain_preamble();
    let section = brain
        .split("CLARIFY BEFORE YOU BUILD")
        .nth(1)
        .expect("section present")
        .split("\n\n")
        .next()
        .expect("section body");

    assert!(
        section.contains("Do NOT interrogate"),
        "must keep the exemption for trivial requests"
    );
    assert!(
        section.contains("Never ask what you could answer yourself"),
        "must keep the discoverable-answer brake"
    );
    assert!(
        section.contains("state the assumption"),
        "must keep the do-not-block escape so questions never stall delivery"
    );
}

// ── #1176 G2: follow-up guidance must not restate numeric budgets ───────────

#[test]
fn followup_guidance_is_free_of_magic_numbers() {
    let preamble = crate::brain::prompt_builder::brain_preamble();
    let line = preamble
        .lines()
        .find(|l| l.starts_with("FOLLOW-UP SUGGESTIONS"))
        .expect("follow-up guidance paragraph must exist in the preamble");
    for token in ["1-4", "2-4", "~60"] {
        assert!(
            !line.contains(token),
            "guidance restates '{token}'; budgets live in code, not prose (#1176)"
        );
    }
    assert!(
        line.contains("suggest_options"),
        "guidance must keep naming the tool"
    );
    assert!(
        line.contains(r#"style=\"primary\""#),
        "guidance must instruct primary recommendation styling"
    );
    assert!(
        line.contains("N. <FirstWord>"),
        "guidance must mention folded button format"
    );
}

// ── #129: headless brains must not advertise suggest_options ────────────────

#[test]
fn strip_followup_suggestions_removes_the_paragraph() {
    let preamble = crate::brain::prompt_builder::brain_preamble();
    let stripped = crate::brain::prompt_builder::strip_followup_suggestions(preamble);
    assert!(
        !stripped.contains("FOLLOW-UP SUGGESTIONS"),
        "stripped brain must not contain the FOLLOW-UP SUGGESTIONS header"
    );
    assert!(
        !stripped.contains("suggest_options"),
        "stripped brain must not name suggest_options anywhere"
    );
    // Neighbouring paragraphs must survive untouched.
    assert!(
        stripped.contains("CLARIFY BEFORE YOU BUILD") && stripped.contains("PROJECT DIRECTIVES"),
        "paragraphs adjacent to the stripped block must survive"
    );
    // The stock preamble itself still carries the paragraph (interactive).
    assert!(preamble.contains("FOLLOW-UP SUGGESTIONS"));
}

#[test]
fn strip_followup_suggestions_is_idempotent_on_custom_brains() {
    let without = "You are OpenCrabs.\n\nFOLLOW-UP SUGGESTIONS is mentioned in prose but the real paragraph header is absent.\n\nMore text.";
    let out = crate::brain::prompt_builder::strip_followup_suggestions(without);
    assert_eq!(
        out, without,
        "brains without the exact header are unchanged"
    );
}

// ── the preamble teaches `run_code`, not `execute_code` ─────────────────────

/// The preamble teaches `run_code` — the tool that collapses a dependent chain
/// into one round-trip — and NOT `execute_code`, which was RETIRED in #1218:
/// the tool, its module, its registration and every name match are gone.
///
/// **The positive leg moved off the tool catalog, which no longer exists.** It
/// used to pin the `- run_code:` catalog bullet; the preamble shrink deleted
/// that catalog because the `tools` channel ships every schema in the same
/// request and a hand-maintained third copy goes stale on every tool change.
/// What still teaches `run_code` is the third-call rule, which names it as the
/// remedy for a dependent chain — so the leg pins THAT, in prose, and keeps
/// the two-sided shape: a negative leg alone would pass on a preamble that had
/// lost every mention of the tool.
///
/// The negative leg is a REGRESSION GUARD rather than a live distinction —
/// `execute_code` cannot be re-added without new code, so a preamble that names
/// it again would be advertising a tool the registry does not hold, which is
/// the drift this pair exists to catch.
#[test]
fn preamble_advertises_run_code_but_not_execute_code() {
    let preamble = crate::brain::prompt_builder::brain_preamble();

    assert!(
        preamble.contains("run_code` is for"),
        "run_code must stay taught — it is the tool the third-call rule names as the remedy \
         for a dependent chain"
    );
    assert!(
        !preamble.contains("execute_code"),
        "execute_code was retired in #1218, so the preamble must not advertise it: naming a \
         tool the registry does not hold costs the model a wasted turn."
    );
}

// ── capability-gated parent preamble ─────────────────────────────────────────
// The delegation tail is owed only to a session that holds `spawn_agent`, and
// the gate is read from the tool REGISTRY rather than guessed. A gate that
// leaked would tell a child to spawn — the one mistake that is not recoverable.

#[test]
fn parent_preamble_is_absent_without_the_capability() {
    let dir = TempDir::new().unwrap();
    let brain = loader(&dir).build_core_brain(None, false);
    assert!(
        !brain.contains("Sub-agents ride the same rails"),
        "a session without spawn_agent must not be told about the sub-agent roster"
    );
    assert!(
        !brain.contains("never a longer timeout"),
        "a session without spawn_agent must not be told to delegate long work"
    );
    // The universal LARGE FILES block still rides: a child writes files too.
    assert!(
        brain.contains("LARGE FILES ARE WRITTEN IN PARTS"),
        "the file-splitting block is universal and must survive the gate"
    );
}

#[test]
fn parent_preamble_is_present_with_the_capability() {
    let dir = TempDir::new().unwrap();
    let brain = loader(&dir).build_core_brain(None, true);
    assert!(
        brain.contains("Sub-agents ride the same rails"),
        "a session holding spawn_agent is owed the sub-agent roster"
    );
    assert!(
        brain.contains("never a longer timeout"),
        "a session holding spawn_agent is owed the delegation rule"
    );
    assert!(
        brain.contains("LARGE FILES ARE WRITTEN IN PARTS"),
        "the universal block is unaffected by the gate"
    );
}

#[test]
fn the_gated_tail_sits_after_the_universal_body() {
    // Assembly order is load-bearing for the provider prefix cache: the gate
    // may only APPEND, never reorder, or every turn with the flag on would
    // rewrite the cached prefix.
    let dir = TempDir::new().unwrap();
    let brain = loader(&dir).build_core_brain(None, true);
    let universal = brain
        .find("LARGE FILES ARE WRITTEN IN PARTS")
        .expect("universal block present");
    let gated = brain
        .find("Sub-agents ride the same rails")
        .expect("gated tail present");
    assert!(
        universal < gated,
        "the parent-only tail must follow the universal body"
    );
}
