use crate::brain::prompt_builder::{BrainLoader, RuntimeInfo};
use crate::brain::tools::error::collapse_home;
use std::path::Path;

pub const READ_ONLY_CAPABILITY_NOTE: &str = "[Capability note: This sub-agent runs with a read-restricted tool registry (#1173) — file reads, search, and web research only. Tools for shell execution, file writes, and further sub-agents are absent.]\n\n";

pub const LEAN_BRAIN_CONTEXT_NOTE: &str = "[Context note: This sub-agent runs without pre-injected workspace brain files (SOUL.md, USER.md, AGENTS.md). Call load_brain_file(name, query) to consult workspace conventions when relevant, or note missing guidelines if needed.]\n\n";

/// Builds the system brain string for a child agent if include_brain is true.
pub fn child_system_brain(
    include_brain: bool,
    child_dir: &Path,
    model: Option<&str>,
    provider: Option<&str>,
) -> Option<String> {
    if !include_brain {
        return None;
    }
    let runtime_info = RuntimeInfo {
        model: model.map(|s| s.to_string()),
        provider: provider.map(|s| s.to_string()),
        working_directory: Some(collapse_home(child_dir)),
    };
    let brain_path = BrainLoader::resolve_path();
    let loader = BrainLoader::new(brain_path);
    // A child NEVER holds `spawn_agent` — `build_child_registry` strips every
    // `ALWAYS_EXCLUDED` name unconditionally, and `spawn_agent` is the first
    // entry. So the parent-only delegation tail is off here by construction,
    // even for `include_brain: true`: telling a child how to spawn children is
    // the exact leak this gate exists to stop.
    Some(loader.build_core_brain(Some(&runtime_info), false))
}

/// Constructs the full prompt delivered to a child agent, stacking capability and context notes.
///
/// Notes only — the headless law and the answer channel are added by
/// [`stack_child_prompt`], which owns the ORDER. Pass `""` as `prompt` to get
/// just the notes, which is what both call sites want before stacking.
pub fn child_prompt(read_only: bool, include_brain: bool, prompt: &str) -> String {
    let mut prefix = String::new();
    if read_only {
        prefix.push_str(READ_ONLY_CAPABILITY_NOTE);
    }
    if !include_brain {
        prefix.push_str(LEAN_BRAIN_CONTEXT_NOTE);
    }
    format!("{}{}", prefix, prompt)
}

/// Stack a child's notes, the headless preamble and the answer channel onto
/// its task — the ONE ordering, in one place.
///
/// Two sites used to build this concatenation by hand and had already drifted:
/// `spawn.rs` stacked `notes + preamble + channel + task`, while `resume_run.rs`
/// built `preamble + channel + "\n\n" + task` and DROPPED the notes entirely —
/// so a read-only child resumed after a restart was never told its toolset was
/// restricted. One function means a change to the ordering lands in both or
/// neither. (Resume re-asserts only the read-only note, never the lean-context
/// one — see the call site for why.)
///
/// The task is appended LAST and unmodified, so it stays byte-exact by
/// construction rather than by subtracting the task's length from the stack:
/// there is no arithmetic left to get off by one.
pub fn stack_child_prompt(notes: &str, prompt: &str) -> String {
    format!(
        "{}{}{}{}",
        notes,
        crate::cli::tool_setup::HEADLESS_PREAMBLE.trim_start_matches('\n'),
        // #859: the preamble just told this child it cannot ask anyone
        // anything. It can — its parent is one `report_progress` away — and
        // without this line a blocked child guesses instead of parking.
        crate::cli::tool_setup::SUBAGENT_ANSWER_CHANNEL.trim_start_matches('\n'),
        prompt
    )
}

/// Human-readable label for spawn response reporting.
pub fn brain_status_label(include_brain: bool) -> &'static str {
    if include_brain {
        "core attached (SOUL/USER/AGENTS)"
    } else {
        "lean (none pre-injected; use load_brain_file)"
    }
}
