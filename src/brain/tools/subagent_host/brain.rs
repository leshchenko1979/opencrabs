use crate::brain::prompt_builder::{BrainLoader, RuntimeInfo};
use crate::brain::tools::error::collapse_home;
use std::path::Path;
use uuid::Uuid;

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

/// Who a child IS, as ids — the block appended right after the answer channel
/// (#1299).
///
/// A child was never told its own session uuid, so when asked for one it padded
/// the only id it had ever seen — the 8-char agent id — into a 36-char
/// v4-shaped uuid and stamped a phantom `Session-Id` trailer.
///
/// The commit-actor line is LEARNED THE HARD WAY: `oc-commit` gate 2c exits rc 6
/// (`child-actor-refused`) when the actor is a child session, and the refusal
/// names `OC_ACTOR=<lane-uuid>` as the remedy. So the LANE (parent session) is
/// the commit actor, NEVER the child's own uuid. The child's own uuid is still
/// named, but for what it actually is: the routing id / `$OPENCRABS_SESSION_ID`.
///
/// `parent` is `Option`: an orphan whose parent edge the record no longer
/// carries omits the lane line rather than printing an empty uuid the model
/// would copy into a trailer.
///
/// One owner for this prose: `stack_child_prompt` calls it, so spawn and resume
/// share ONE ordering and ONE rendering — never a second hand-rolled format.
pub fn child_identity_block(
    child_session_id: Uuid,
    parent: Option<Uuid>,
    agent_id: &str,
) -> String {
    // ONE `format!` rather than three `push_str(&format!(..))` calls: nothing
    // to allocate twice, and the orphan case is a visibly empty middle line
    // instead of a branch around a write.
    let lane_line = match parent {
        Some(lane) => format!(
            "- Your commit actor is your PARENT LANE: `{lane}` — pass it as `OC_ACTOR` / put it in \
             the `Session-Id` trailer. Your own session uuid is refused there (oc-commit rc 6).\n"
        ),
        None => String::new(),
    };
    format!(
        "\n\n## Your identity\n\n\
         - Your own session id: `{child_session_id}` — the daemon routes on it, the \
         `sessions`/`messages` rows are keyed by it, and `$OPENCRABS_SESSION_ID` inside bash equals \
         it. It is NOT your commit actor.\n{lane_line}\
         - Your agent id is `{agent_id}` (8 chars) — a handle for `tell`/`status`/`cancel`, and it is \
         NOT a session id. Never pad, truncate or \"complete\" it into a uuid.\n"
    )
}

/// Stack a child's notes, the headless preamble, the answer channel and its
/// identity onto its task — the ONE ordering, in one place.
///
/// Two sites used to build this concatenation by hand and had already drifted:
/// `spawn.rs` stacked `notes + preamble + channel + task`, while `resume_run.rs`
/// built `preamble + channel + "\n\n" + task` and DROPPED the notes entirely —
/// so a read-only child resumed after a restart was never told its toolset was
/// restricted. One function means a change to the ordering lands in both or
/// neither. (Resume re-asserts only the read-only note, never the lean-context
/// one — see the call site for why.)
///
/// The identity block sits after the answer channel and before the task: the
/// channel explains who the child may talk to, the identity says who it is
/// (#1299), and the task is appended LAST, unmodified.
///
/// The task is appended LAST and unmodified, so it stays byte-exact by
/// construction rather than by subtracting the task's length from the stack:
/// there is no arithmetic left to get off by one.
pub fn stack_child_prompt(
    notes: &str,
    child_session_id: Uuid,
    parent_session_id: Option<Uuid>,
    agent_id: &str,
    prompt: &str,
) -> String {
    format!(
        "{}{}{}{}{}",
        notes,
        crate::cli::tool_setup::HEADLESS_PREAMBLE.trim_start_matches('\n'),
        // #859: the preamble just told this child it cannot ask anyone
        // anything. It can — its parent is one `report_progress` away — and
        // without this line a blocked child guesses instead of parking.
        crate::cli::tool_setup::SUBAGENT_ANSWER_CHANNEL.trim_start_matches('\n'),
        // #1299: and the ids it was never given — its own session uuid, the
        // parent LANE that is its commit actor, and what the 8-char agent id
        // is NOT.
        child_identity_block(child_session_id, parent_session_id, agent_id)
            .trim_start_matches('\n'),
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
