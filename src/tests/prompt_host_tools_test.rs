//! Tests for the Runtime Info "Host tools" line — the probed `PATH` fact that
//! stops an agent from reaching for a coreutils fallback (or writing a Python
//! script) when ripgrep and jq are sitting right there.
//!
//! The line it replaced listed this binary's compiled Cargo features. That
//! enumeration told the agent nothing about the machine it was standing on,
//! which is the question an agent actually has when it decides between `rg` and
//! `grep -r`. Feature presence is answered by the tool registry itself.
//!
//! The self-awareness directive those tests guarded is NOT gone — it moved into
//! `prompts/brain.default.md`, and the assertions that pin it live below,
//! unchanged.

use crate::brain::prompt_builder::{HOST_TOOL_CANDIDATES, host_tools, push_host_tools};

// ── The candidate list ────────────────────────────────────────────

/// A fixed list, and a sane one: no duplicates (a duplicate would print twice),
/// nothing empty, and — the part that matters — no POSIX basics.
///
/// `awk`/`sed`/`grep`/`find`/`xargs` are the tools an agent already assumes,
/// and the bash tool's own description owns the bash-vs-sh question. Listing
/// them as "host tools" would make the line noise on every host.
#[test]
fn candidate_list_is_fixed_unique_and_excludes_posix_basics() {
    let mut seen = std::collections::BTreeSet::new();
    for name in HOST_TOOL_CANDIDATES {
        assert!(!name.trim().is_empty(), "candidate names must not be blank");
        assert!(
            seen.insert(*name),
            "duplicate candidate `{name}` — it would be listed twice"
        );
    }
    assert!(
        !HOST_TOOL_CANDIDATES.is_empty(),
        "an empty candidate list means the line can never render anything"
    );
    for posix in ["bash", "sh", "awk", "sed", "grep", "find", "xargs"] {
        assert!(
            !HOST_TOOL_CANDIDATES.contains(&posix),
            "`{posix}` is a POSIX basic the line explicitly assumes present; \
             listing it as a host tool would be noise on every host"
        );
    }
}

/// The probe only ever reports names from the candidate list — never a
/// directory scan. This is what keeps the line's content identical across turns
/// (and therefore inside the provider's cached prompt prefix).
#[test]
fn probe_reports_only_candidates() {
    for name in host_tools() {
        assert!(
            HOST_TOOL_CANDIDATES.contains(name),
            "probe reported `{name}`, which is not in the candidate list — \
             the line must be derived from the fixed list, never a PATH scan"
        );
    }
}

// ── The rendered line ─────────────────────────────────────────────

/// The tools line names exactly the probed set, in candidate order, and
/// nothing else. Asserted on the line itself rather than `contains`, because
/// the instruction sentence below it legitimately names `awk`/`grep`/`find`.
#[test]
fn rendered_line_lists_exactly_the_probed_tools() {
    let mut s = String::new();
    push_host_tools(&mut s);
    let found = host_tools();
    if found.is_empty() {
        assert!(
            s.is_empty(),
            "a probe that found nothing must emit nothing, not an empty \
             claim; got: {s}"
        );
        return;
    }
    let tools_line = s
        .lines()
        .next()
        .expect("a non-empty render starts with the tools line");
    assert_eq!(
        tools_line,
        format!("Host tools: {}", found.join(", ")),
        "the tools line must list exactly the probed tools, in candidate order"
    );
}

/// No unprobed tool is ever named on the tools line. An absence the probe did
/// not measure is not a fact, and printing one would make every later
/// `command -v` check look redundant while being the only thing that ever
/// verified it.
#[test]
fn rendered_line_never_names_an_unprobed_tool() {
    let mut s = String::new();
    push_host_tools(&mut s);
    if s.is_empty() {
        return;
    }
    let found = host_tools();
    let tools_line = s.lines().next().unwrap_or_default();
    let listed: Vec<&str> = tools_line
        .strip_prefix("Host tools: ")
        .unwrap_or_default()
        .split(", ")
        .filter(|n| !n.is_empty())
        .collect();
    for name in &listed {
        assert!(
            found.contains(name),
            "`{name}` was printed but the probe did not resolve it"
        );
    }
}

/// The licence the owner asked for, in words: prefer a listed tool over a
/// coreutils fallback, and check before assuming anything else.
#[test]
fn rendered_line_licenses_going_beyond_coreutils() {
    let mut s = String::new();
    push_host_tools(&mut s);
    if s.is_empty() {
        return;
    }
    assert!(
        s.contains("coreutils fallback"),
        "the line must say a listed tool beats a coreutils fallback; got: {s}"
    );
    assert!(
        s.contains("command -v"),
        "the line must tell the agent how to check a tool that is NOT named; \
         got: {s}"
    );
}

/// The previous line carried a paragraph asserting what the binary could do; the
/// replacement is a fact about the host and two short instructions. Keeping the
/// old capability paragraph here would be the same confusion in a new place.
#[test]
fn rendered_line_carries_no_capability_boilerplate() {
    let mut s = String::new();
    push_host_tools(&mut s);
    let lower = s.to_lowercase();
    assert!(
        !lower.contains("built-in features"),
        "the removed compiled-features line must not survive in the \
         replacement; got: {s}"
    );
    assert!(
        !lower.contains("--features"),
        "the replacement must not discuss a Cargo rebuild — it lists host \
         binaries, and that sentence belonged to the removed line; got: {s}"
    );
}

// ── The self-awareness directive (moved to prompts/brain.default.md) ──

#[test]
fn brain_preamble_has_self_awareness_directive() {
    use crate::brain::prompt_builder::brain_preamble;
    assert!(
        brain_preamble().contains("SELF-AWARENESS"),
        "preamble must include the SELF-AWARENESS section header so \
         the agent treats the check-first rule as load-bearing, not \
         buried prose"
    );
}

#[test]
fn brain_preamble_tells_agent_to_check_tool_list_first() {
    use crate::brain::prompt_builder::brain_preamble;
    let lower = brain_preamble().to_lowercase();
    assert!(
        lower.contains("check your tool list") || lower.contains("check what you already have"),
        "preamble must explicitly tell the agent to check available \
         tools before proposing new implementations"
    );
}

/// The preamble must not point at a Runtime Info line that no longer exists.
///
/// It used to instruct the agent to read "the 'Built-in features compiled into
/// this binary' line in Runtime Info below". That line is gone, so the
/// directive was rewritten to assert the same rule without naming a dead
/// pointer — and this test pins the rewrite, so a future edit cannot quietly
/// reintroduce the dangling reference.
#[test]
fn brain_preamble_does_not_cite_the_removed_features_line() {
    use crate::brain::prompt_builder::brain_preamble;
    assert!(
        !brain_preamble().contains("Built-in features"),
        "the preamble must not cite the removed compiled-features line; \
         the built-in check is now 'what this binary already ships'"
    );
    assert!(
        brain_preamble().contains("already ships"),
        "the rewritten directive must still assert the use-the-built-in rule"
    );
}

#[test]
fn brain_preamble_names_concrete_capabilities_users_might_ask_to_reimplement() {
    use crate::brain::prompt_builder::brain_preamble;
    let lower = brain_preamble().to_lowercase();
    assert!(
        lower.contains("stt"),
        "STT must be named as a check-first example"
    );
    assert!(
        lower.contains("tts"),
        "TTS must be named as a check-first example"
    );
}

#[test]
fn preamble_teaches_configure_not_reimplement() {
    use crate::brain::prompt_builder::brain_preamble;
    let lower = brain_preamble().to_lowercase();
    assert!(
        lower.contains("unconfigured"),
        "preamble must name the compiled-but-UNCONFIGURED state so the agent \
         configures instead of reimplementing"
    );
    assert!(
        lower.contains("config_manager")
            || lower.contains("/onboard")
            || lower.contains("base_url"),
        "preamble must point the agent at its own configuration tooling \
         (config_manager / /onboard / base_url)"
    );
}

#[test]
fn the_playbook_stays_reachable_from_the_always_loaded_surface() {
    let builder = include_str!("../brain/prompt_builder.rs");
    assert!(
        builder.contains("PROMPT-PLAYBOOKS.md"),
        "prompt_builder must still register PROMPT-PLAYBOOKS.md — otherwise \
         load_brain_file cannot find it"
    );
    assert!(
        builder.contains("RSI review → load PROMPT-PLAYBOOKS.md BEFORE answering"),
        "the 'Load proactively when:' block must name the playbook AND its \
         triggers, or the relocated playbooks are unreachable from the \
         always-loaded surface now that the preamble index is gone (#1251)"
    );
}

#[test]
fn playbook_carries_the_vision_fallback_recovery_recipe() {
    let playbook = include_str!("../docs/reference/templates/PROMPT-PLAYBOOKS.md");
    let lower = playbook.to_lowercase();
    assert!(
        lower.contains("ffmpeg"),
        "playbook must name ffmpeg for video frame extraction"
    );
    assert!(
        lower.contains("analyze_image") && lower.contains("analyze_video"),
        "playbook must reference both media tools it stands in for"
    );
    assert!(
        lower.contains("filename"),
        "playbook must forbid describing media from its filename"
    );
}

#[test]
fn playbook_names_local_stt_and_forbids_a_homegrown_transcriber() {
    let playbook = include_str!("../docs/reference/templates/PROMPT-PLAYBOOKS.md");
    let lower = playbook.to_lowercase();
    assert!(
        lower.contains("local-stt"),
        "playbook must name the compiled local-stt backend as the offline default"
    );
    assert!(
        lower.contains("transcri"), // transcribe / transcription / transcriber
        "playbook must forbid building a transcription service"
    );
}
