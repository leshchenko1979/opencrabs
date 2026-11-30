//! Generous id resolution shared by the parent-side verbs (`tell`, `status`).
//!
//! Every failure observed on the 2026-04-17 logs was the model passing the
//! wrong string for an agent id: truncated UUID prefixes, role labels
//! ("clippy") instead of ids, or stale ids from earlier turns. Rather than
//! returning a terminal "no sub-agent found" error, resolve harder:
//!
//!   1. exact id match
//!   2. unique UUID prefix (≥4 chars) match
//!   3. unique label match (case-insensitive)
//!
//! If none work, [`unknown_agent_message`] lists every active agent's id AND
//! label so the model can self-correct instead of guessing again.
//!
//! Both the resolver and that listing are scoped to the caller's own children
//! (#191) — an unscoped listing handed the model another session's ids, which
//! its next call would then resolve.
//!
//! `pub(crate)` so the integration tests can exercise the resolver directly
//! without spinning up a full agent runtime.

use crate::brain::tools::subagent::SubAgentManager;
use uuid::Uuid;

/// Map a caller-provided id string to a real active agent id.
///
/// Returns None if nothing matches or the match is ambiguous.
pub(crate) fn resolve_agent_id(
    manager: &SubAgentManager,
    raw: &str,
    parent_session_id: Uuid,
) -> Option<String> {
    let active = manager.list_for_parent(parent_session_id);

    // Exact match — checked against the scoped snapshot rather than `exists()`,
    // so a foreign id cannot take this path.
    if active.iter().any(|(id, _, _)| id == raw) {
        return Some(raw.to_string());
    }

    // Prefix match — only accept ≥4 chars to avoid accidental ambiguity on
    // short strings.
    if raw.len() >= 4 {
        let prefix_hits: Vec<&(String, String, _)> = active
            .iter()
            .filter(|(id, _, _)| id.starts_with(raw))
            .collect();
        if prefix_hits.len() == 1 {
            return Some(prefix_hits[0].0.clone());
        }
    }

    // Label match (exact, case-insensitive).
    let label_hits: Vec<&(String, String, _)> = active
        .iter()
        .filter(|(_, label, _)| label.eq_ignore_ascii_case(raw))
        .collect();
    if label_hits.len() == 1 {
        return Some(label_hits[0].0.clone());
    }

    // Disk fallback — the roster above is IN-MEMORY ONLY, and a child that
    // exists solely as a status file is exactly what a restart leaves behind.
    // `manager.resolve()` rehydrates from that file (and refuses a foreign or
    // legacy-record child), so it is the authority for this case. Without this
    // arm a restarted child is unreachable by id through every model-facing
    // verb, which is a regression from the retired `resume_agent`: it called
    // `manager.resolve()` FIRST.
    //
    // Only an EXACT id is accepted here. The generous prefix/label matching
    // above is safe because it runs against a scoped snapshot; rehydrating a
    // file by a guessed prefix would let a near-miss pick a record the caller
    // never meant, and the file layer has no equivalent of "ambiguous".
    if manager.resolve(raw, parent_session_id).is_some() {
        return Some(raw.to_string());
    }

    None
}

/// True when `raw` has the shape of an agent id: exactly the 8 lowercase hex
/// characters `Uuid::new_v4().to_string()[..8]` mints (`manager.rs:502`).
///
/// Deliberately strict. A label is arbitrary prose and a typo'd id is usually
/// too short or too long, so requiring BOTH the length and the alphabet keeps
/// the age-out hint off a caller who merely mistyped a label — a false hint
/// sends it hunting a retention window that was never the problem.
fn looks_like_agent_id(raw: &str) -> bool {
    raw.len() == 8
        && raw
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

/// The clause appended to a no-match message when the caller passed something
/// id-shaped: the record is gone, and age is the likeliest reason.
///
/// Without this the refusal reads identically whether the child never existed
/// or existed and was swept, and the model's next move differs sharply between
/// the two — re-spawn, versus give up on a child whose transcript is still on
/// disk. Retention (`cleanup_stale`) deletes on age alone, so a terminal record
/// disappears on a schedule the caller cannot see from here.
const AGED_OUT_HINT: &str = "\n\nThis looks like an agent id. Ids that no longer resolve are usually \
     records aged out by retention: a finished child's status record is kept for \
     the retention window (7 days by default) and then swept. If that child has \
     been idle longer than that, its id cannot be resolved again — spawn a new \
     one.";

/// Format a helpful error when no agent matches. Lists the caller's own active
/// agents so the caller can self-correct on the next turn instead of guessing
/// another string into the void.
///
/// Scoped to the caller (#191) for the same reason as [`resolve_agent_id`]: an
/// unscoped listing leaked every session's ids into this message, and the
/// model's next call then resolved one of them.
pub(crate) fn unknown_agent_message(
    manager: &SubAgentManager,
    raw: &str,
    parent_session_id: Uuid,
) -> String {
    let active = manager.list_for_parent(parent_session_id);
    if active.is_empty() {
        return format!(
            "No sub-agent found with id or label '{}'. \
             You have no active sub-agents — spawn one first with spawn_agent.{}",
            raw,
            if looks_like_agent_id(raw) {
                AGED_OUT_HINT
            } else {
                ""
            }
        );
    }
    let mut listing = String::new();
    for (id, label, state) in &active {
        listing.push_str(&format!(
            "  - {} (label: {}, state: {:?})\n",
            id, label, state
        ));
    }
    format!(
        "No sub-agent matched '{}'. {} agent{} active:\n{}\n\
         Call tell or status with the full id from the list above, or the agent's label.{}",
        raw,
        active.len(),
        if active.len() == 1 { "" } else { "s" },
        listing.trim_end(),
        if looks_like_agent_id(raw) {
            AGED_OUT_HINT
        } else {
            ""
        }
    )
}
