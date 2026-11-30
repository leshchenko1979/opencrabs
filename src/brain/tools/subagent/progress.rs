//! Sub-agent progress SNAPSHOT (#960, #1056).
//!
//! The runtime half of the progress channel: one bounded liveness line derived
//! from the child's `WorkStatus` record, plus the ledger read that backs it.
//! `child_watchdog` uses [`snapshot_line`] to decide whether a quiet child is
//! working or wedged; nothing here is a state source (D3) — `WorkStatus.state`
//! still decides liveness, and nothing here is read to answer "is this agent
//! alive?".
//!
//! The two TOOLS built on this — `report_progress` (child writes a ledger line)
//! and `agent_progress` (parent reads the ledger back) — live one level up, in
//! [`subagent_host::progress`](super::super::subagent_host::progress), because
//! they implement the `Tool` trait and render model-facing text (#1111).
//! Before this split, a parent's only view was `WorkStatus.progress` — one
//! overwritten snapshot — so it could see what the agent was doing and never
//! what it had done; that full render moved with the reader tool.

use super::ledger;
use crate::brain::agent::service::work_status::{WorkState, WorkStatus};

/// How long ago the agent spawned, in the coarsest useful unit.
pub(crate) fn elapsed_label(spawned_at: &str) -> String {
    let Ok(start) = chrono::DateTime::parse_from_rfc3339(spawned_at) else {
        return "?".to_string();
    };
    let secs = (chrono::Utc::now() - start.with_timezone(&chrono::Utc))
        .num_seconds()
        .max(0);
    if secs < 60 {
        format!("{secs}s")
    } else if secs < 3600 {
        format!("{}m{:02}s", secs / 60, secs % 60)
    } else {
        format!("{}h{:02}m", secs / 3600, (secs % 3600) / 60)
    }
}

/// The bare liveness body: `last activity … ago · iteration … · N tool
/// call(s)`, plus the last tool and event when the child recorded them.
///
/// Deliberately free of any LEDGER commentary. What an absent ledger means is
/// the caller's business — `agent_progress` reads a populated ledger and a
/// snapshot side by side (#1066), while the empty-ledger path says the ledger is
/// empty because that is the only thing it has to say. Baking one caller's
/// framing into the shared text is what made #1066 a trap: the liveness line was
/// reachable only from the empty-ledger branch, so appending it anywhere else
/// would have printed "no ledger entries" directly under the entries.
pub(crate) fn snapshot_body(agent_id: &str) -> Option<String> {
    let status = WorkStatus::read(agent_id)?;
    let snap = status.progress?;
    // No stamp means no age, and an age is the whole point of a liveness line.
    let updated_at = snap.updated_at.as_deref()?;

    let mut out = format!(
        "last activity {} ago · iteration {} · {} tool call(s)",
        elapsed_label(updated_at),
        snap.iteration,
        snap.tool_count
    );
    if let Some(tool) = snap.last_tool.as_deref().filter(|t| !t.is_empty()) {
        out.push_str(&format!(" · last tool {tool}"));
    }
    if let Some(event) = snap.last_event.as_deref().filter(|e| !e.is_empty()) {
        out.push_str(&format!(" · {event}"));
    }
    Some(out)
}

/// Render the child's live progress snapshot AS THE WHOLE ANSWER, or `None` when
/// there is nothing to say (#960).
///
/// The `no ledger entries; ` prefix is true of every caller that is left: the
/// empty-ledger branch of the reader's `render`, which by definition has no
/// entry to show, and [`snapshot_line`], which returns earlier whenever the
/// ledger holds any text at all. The reader's non-empty branch uses
/// [`snapshot_body`] instead, precisely because the prefix would be a lie there.
///
/// `None` — never an empty string — for the truly-empty case: the status file
/// is gone, carries no snapshot, or the snapshot has no `updated_at` to age.
/// Keeping that distinction at the boundary is what lets the reader fall back to
/// the literal `no progress recorded yet` for records written before the
/// snapshot existed.
pub(crate) fn render_snapshot(agent_id: &str) -> Option<String> {
    let body = snapshot_body(agent_id)?;
    Some(format!("no ledger entries; {body}\n"))
}

/// One bounded line describing what a child is doing, for a reader that is not
/// `agent_progress` (#1056).
///
/// The silence notice needs the "is it working or wedged" signal without
/// dragging the whole progress render into a message. Ledger entries win when
/// there are any — they say WHAT the child did last — and the status snapshot
/// is the fallback for a child that has not written a ledger line yet.
pub(crate) fn snapshot_line(agent_id: &str) -> Option<String> {
    if let Some(last) = ledger::read(agent_id, 1).into_iter().next() {
        let text = last.text.trim();
        if !text.is_empty() {
            return Some(format!("last: {text}"));
        }
    }
    let snap = render_snapshot(agent_id)?;
    let first = snap.lines().next()?.trim();
    if first.is_empty() {
        None
    } else {
        Some(first.to_string())
    }
}

/// When a child last DID something, and what its own record says about it
/// (#1145).
///
/// The silence watchdog used to fingerprint `SubAgent::output`, which is
/// written only at a ROUND boundary (`update_output`) and on the terminal path.
/// A child doing ninety-eight tool calls inside one round therefore never moved
/// it, so the clock stayed at the child's birth and `quiet_for` reported the
/// child's AGE as its idle time — measured live as "quiet for 1h01m" about a
/// child whose newest file was three minutes old.
///
/// This is the signal that actually moves inside a round. Two sources, both
/// written by the child itself as it works:
///
/// - the **progress snapshot's `updated_at`**, restamped by the spawn loop's
///   progress callback on EVERY `ToolStarted` (`update_progress_tool_count`)
///   and again at each round boundary;
/// - the **newest ledger entry's `ts`**, appended by `report_progress` — and
///   the one per-call signal the RESUME loop leaves, since it carries no
///   progress callback at all.
///
/// The newest of the two wins, so a child is as active as its most recent
/// evidence. `at == None` means nothing has been recorded at all, which is the
/// truth for a brand-new child and the reason the watchdog falls back to
/// `spawned_at` there.
#[derive(Debug, Clone, Default)]
pub(crate) struct Activity {
    /// The newest instant the child demonstrably acted.
    pub at: Option<chrono::DateTime<chrono::Utc>>,
    /// Which signal produced [`Self::at`], named in the notice so a parent can
    /// see WHAT was measured instead of being told a duration on trust.
    pub source: Option<&'static str>,
    /// The state the child's OWN status record carries. Memory holds the state
    /// the run loop last wrote; the record is what survives the process, so a
    /// disagreement between the two is worth reporting rather than hiding.
    pub recorded_state: Option<WorkState>,
}

/// Gather [`Activity`] for one child (#1145).
///
/// Cheap by construction: one bounded tail read of the ledger (never the whole
/// file — see [`ledger::tail_last`]) and one small status read. Called once per
/// child per watchdog tick, so neither read may scale with history.
pub(crate) fn activity_of(agent_id: &str) -> Activity {
    let mut at: Option<chrono::DateTime<chrono::Utc>> = None;
    let mut source = None;

    if let Some(entry) = ledger::tail_last(agent_id)
        && let Ok(ts) = chrono::DateTime::parse_from_rfc3339(&entry.ts)
    {
        at = Some(ts.with_timezone(&chrono::Utc));
        source = Some("progress ledger");
    }

    let status = WorkStatus::read(agent_id);
    if let Some(ts) = status
        .as_ref()
        .and_then(|s| s.progress.as_ref())
        .and_then(|p| p.updated_at.as_deref())
        && let Ok(ts) = chrono::DateTime::parse_from_rfc3339(ts)
    {
        let ts = ts.with_timezone(&chrono::Utc);
        if at.is_none_or(|prev| ts > prev) {
            at = Some(ts);
            source = Some("tool-call snapshot");
        }
    }

    Activity {
        at,
        source,
        recorded_state: status.map(|s| s.state),
    }
}
