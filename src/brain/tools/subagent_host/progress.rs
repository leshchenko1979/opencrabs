//! Sub-agent progress — the HOST half (#852).
//!
//! [`ReportProgressTool`] is what the CHILD calls to append a line to its own
//! ledger, visible to the parent while the work is still running. The parent's
//! read-back is [`render`], which the `status` tool
//! ([`super::status`](crate::brain::tools::subagent_host::status)) calls: the
//! separate parent-side reader was a verb of its own until the 2026-11-30
//! surface collapse, and `status` now reports the same ledger as part of the
//! child's record.
//!
//! Neither half is a state source (D3): `WorkStatus.state` still decides
//! liveness, and nothing here is read to answer "is this agent alive?".
//!
//! The liveness snapshot the render carries alongside the ledger is RUNTIME
//! data (`subagent::progress::snapshot_body` / `render_snapshot`), and it stays
//! in the runtime module so `child_watchdog` can use it without naming a tool
//! (#1111).

use crate::brain::tools::error::{Result, ToolError};
use crate::brain::tools::subagent::ledger::{self, LedgerEntry, LedgerKind};
use crate::brain::tools::subagent::progress::{elapsed_label, render_snapshot, snapshot_body};
use crate::brain::tools::subagent::spawn::push_attention;
use crate::brain::tools::subagent::{ResolvedAgent, SubAgentManager, SubAgentState};
use crate::brain::tools::r#trait::{
    Tool, ToolCapability, ToolExecutionContext, ToolHints, ToolResult,
};
use async_trait::async_trait;
use serde_json::Value;
use std::sync::Arc;

/// How many ledger entries one `status` report carries.
pub(crate) const DEFAULT_LIMIT: usize = 20;
/// Upper bound on one read. A parent that wants the whole history of a
/// long-lived agent is asking for a transcript, not a status check.
pub(crate) const MAX_LIMIT: usize = 200;

/// Human label for a ledger kind, padded so the text column lines up.
fn kind_label(kind: LedgerKind) -> &'static str {
    match kind {
        LedgerKind::Note => "note     ",
        LedgerKind::Decision => "decision ",
        LedgerKind::Blocker => "blocker  ",
        LedgerKind::Question => "question ",
    }
}

/// One word for the agent's state, as the parent should read it.
///
/// Delegates to [`SubAgentState::label`] (#1080). This module used to own a
/// copy of the match, and `tasks_list` and the child watchdog owned two more —
/// so a state added to the enum was silently rendered as something else by
/// every copy nobody updated. `Interrupted` is exactly that case: rendered
/// "failed" it tells a parent its work was destroyed, when the transcript is
/// usually intact and one `tell` away.
///
/// The failure REASON is appended here and not on the enum, because `label()`
/// is a `&'static str` shared with the tabular renderers where a per-agent
/// message does not fit.
fn state_label(state: &SubAgentState) -> String {
    match state {
        SubAgentState::Failed(why) => format!("failed: {why}"),
        other => other.label().to_string(),
    }
}

/// `HH:MM:SS` of an entry's own stamp. Falls back to the raw string rather
/// than dropping the entry: a ledger line with an odd timestamp is still a
/// fact the parent wants.
fn clock(ts: &str) -> String {
    chrono::DateTime::parse_from_rfc3339(ts)
        .map(|dt| dt.format("%H:%M:%S").to_string())
        .unwrap_or_else(|_| ts.to_string())
}

/// How much of the brief a `status` report prints (#960).
///
/// A brief is an arbitrary block of user text — one measured on this box ran to
/// several thousand words. The parent reading it back already wrote it, so the
/// header needs enough to recognise WHICH ask this child is on, not a full
/// re-read: printing it whole would balloon the report and burn the
/// parent's context re-ingesting a prompt it supplied.
const TASK_PREVIEW_CHARS: usize = 400;

/// Collapse a brief to one bounded, whitespace-normalised preview (#960).
///
/// Newlines matter in a prompt and are meaningless in a one-line header, so
/// they are folded rather than escaped: a caller scanning for its own wording
/// should not have to decode `\n`.
fn task_preview(task: &str) -> Option<String> {
    let flat = task.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.is_empty() {
        // Legacy records and detached commands carry no brief at all. `None`
        // means "say nothing", never an empty label.
        return None;
    }
    if flat.chars().count() <= TASK_PREVIEW_CHARS {
        return Some(flat);
    }
    let cut: String = flat.chars().take(TASK_PREVIEW_CHARS).collect();
    Some(format!("{cut}…"))
}

/// Render a resolved agent's header + its last `limit` entries.
///
/// The render is a WINDOW, and says so: when the ledger holds more than
/// `limit` entries, one line after the entries reports how many are not shown
/// and that this is a tail (#1359). When the history fits, nothing is added —
/// the render is then byte-identical to what it produced before #1359.
///
/// `pub(crate)` because the parent's `status` tool renders the same record;
/// this used to be the body of a reader tool of its own.
pub(crate) fn render(view: &ResolvedAgent, limit: usize) -> String {
    let limit = limit.clamp(1, MAX_LIMIT);
    let mut out = format!(
        "{} · {} · {} · {}\n",
        view.id,
        view.label,
        state_label(&view.state),
        elapsed_label(&view.spawned_at)
    );
    // #1080: a state whose label is not the whole truth gets its sentence on
    // its own line, ABOVE the ledger. A parent reading `interrupted` alone
    // concludes the work was destroyed and re-spawns it; the sentence is what
    // makes `tell` the obvious next move instead.
    if let Some(advice) = view.state.advice() {
        out.push_str(&format!("note: {advice}\n"));
    }
    // #960: what was this child ASKED. Absent for records written before the
    // field existed, so the line is omitted rather than shown empty.
    if let Some(task) = task_preview(&view.task) {
        out.push_str(&format!("asked: {task}\n"));
    }
    // #960: where the child is working. The branch and path were derived at
    // spawn and discarded, so a parent wanting to review work in progress had
    // to reconstruct the naming scheme from source.
    if let Some(branch) = view.worktree_branch.as_deref() {
        match view.worktree_path.as_deref() {
            Some(path) => out.push_str(&format!("worktree: {branch} at {path}\n")),
            None => out.push_str(&format!("worktree: {branch}\n")),
        }
    }
    let (entries, total) = ledger::read_page(&view.id, limit);
    if entries.is_empty() {
        // #960: an empty LEDGER is not an empty child. The progress snapshot is
        // written by the child's own loop, so it answers "is it alive right
        // now" for the majority of children that never write a ledger line —
        // measured on this box: 60 of 103 agents wrote exactly one entry and
        // went silent, which read as wedged when it was merely unreported.
        match render_snapshot(&view.id) {
            Some(snapshot) => out.push_str(&snapshot),
            // Genuinely nothing recorded: no ledger, no snapshot, or a snapshot
            // with no stamp to age. The bare string stays for this case so
            // existing readers keep their behaviour.
            None => out.push_str("no progress recorded yet"),
        }
        return out;
    }
    let shown = entries.len();
    for entry in entries {
        out.push_str(&format!(
            "{}  {}  {}\n",
            clock(&entry.ts),
            kind_label(entry.kind),
            entry.text
        ));
    }
    // #1359: the window is ANNOUNCED. `read_page` reports the total the ledger
    // holds alongside the tail it returned, and the sole production caller
    // (`status`) passes `DEFAULT_LIMIT` unconditionally — it has no `limit`
    // parameter in its schema. Without this line a child that wrote 200 entries
    // and one that wrote exactly 20 render the same shape: the last N lines,
    // ending cleanly, with no "of M". A parent reading that concludes the
    // history is complete — and in particular that a child went quiet at the
    // last line it can see, when there may be tens of entries after it. That is
    // precisely the input that produces "the child is wedged, re-spawn it", the
    // conclusion #1080 added an advice line to prevent.
    //
    // Wording is a WINDOW, not a truncation, and that is load-bearing: the
    // ledger is an append-only log and this is its tail, so nothing was lost
    // and there is nothing to recover. Calling it a truncation would send a
    // parent hunting for a backup of data that is intact on disk.
    //
    // Emitted ONLY when the total exceeds the window. A note on a complete
    // history is noise the model learns to ignore — and it would change the
    // bytes of every short-ledger render an existing reader has already seen.
    //
    // Its own line, never a ledger row: entries begin with an `HH:MM:SS` clock
    // column and this begins with `… (`, so it cannot be parsed as one more
    // record. Placed BEFORE the blank line that opens the #1066 snapshot block,
    // so that block keeps exactly the shape it had — one blank line, then the
    // liveness line — and the note cannot read as its preamble.
    if total > shown {
        let omitted = total - shown;
        // Singular/plural, because the omitted count is the number a parent
        // acts on and "1 older entries" reads like a bug in the report.
        let noun = if omitted == 1 { "entry" } else { "entries" };
        out.push_str(&format!(
            "… (window: showing the last {shown} of {total} entries — the {omitted} older \
             {noun} before this window are not shown; nothing was lost, this is a tail)\n"
        ));
    }
    // #1066: the ledger says what the child HAS done; the snapshot says whether
    // it is still doing anything. A child with one entry and a wedged loop reads
    // exactly like a child with one entry and a live one without this line, and
    // measured on this box that was 73 of 144 children — the ones #960 was
    // written for. Appended after a blank line so it can never be mistaken for
    // one more entry, and through `snapshot_body` rather than `render_snapshot`
    // so the "no ledger entries" prefix does not appear underneath the entries.
    //
    // `None` appends NOTHING: no status file, no snapshot or no stamp is a gap
    // in what was observed, and inventing a "no snapshot" line would dress that
    // gap up as a fact. The entries above already carry information.
    if let Some(body) = snapshot_body(&view.id) {
        out.push('\n');
        out.push_str(&body);
        out.push('\n');
    }
    out
}

/// Child-side tool: append one line to the caller's own progress ledger.
pub struct ReportProgressTool {
    manager: Arc<SubAgentManager>,
}

impl ReportProgressTool {
    pub fn new(manager: Arc<SubAgentManager>) -> Self {
        Self { manager }
    }
}

#[async_trait]
impl Tool for ReportProgressTool {
    fn name(&self) -> &str {
        "report_progress"
    }

    fn description(&self) -> &str {
        "Record one line of progress for yourself, visible to the parent that \
         spawned you while you are still working. Write one when a stage \
         lands, when you change approach (and why), and before you do \
         something expensive or irreversible — a gate dispatch, a push, a \
         build. If your last line is stale when you write your final message, \
         add one first: the silent tail of a long run is the part a parent \
         most needs and can least see. Keep each entry to one or two \
         sentences; this is a status line, not a report. A `blocker` or \
         `question` ALSO notifies the parent that you are stuck: record it, \
         then end your turn. The parent continues you with `tell`, which \
         picks up in this same context."
    }

    fn input_schema(&self) -> Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "kind": {
                    "type": "string",
                    "enum": ["note", "decision", "blocker", "question"],
                    "description": "note = what you are doing or found; decision = a choice and its reason; blocker = you cannot proceed until something changes; question = you need an answer to continue"
                },
                "text": {
                    "type": "string",
                    "description": "One or two sentences. Newlines are flattened and long text is truncated."
                }
            },
            "required": ["kind", "text"]
        })
    }

    fn capabilities(&self) -> Vec<ToolCapability> {
        vec![]
    }

    /// Read-only from the registry's point of view, and deliberately so: a
    /// `read_only` child has its mutating tools stripped by
    /// `restrict_registry_to_read_only`, and losing its only channel to the
    /// parent would be the worst possible restriction — a read-only child is
    /// exactly the one that cannot otherwise show what it found.
    fn hints(&self) -> ToolHints {
        ToolHints {
            read_only: true,
            destructive: false,
            idempotent: false,
            open_world: false,
        }
    }

    fn requires_approval(&self) -> bool {
        false
    }

    async fn execute(&self, input: Value, context: &ToolExecutionContext) -> Result<ToolResult> {
        let raw_kind = input
            .get("kind")
            .and_then(|v| v.as_str())
            .ok_or_else(|| ToolError::InvalidInput("'kind' is required".into()))?;
        let kind: LedgerKind = serde_json::from_value(Value::String(raw_kind.to_string()))
            .map_err(|_| {
                ToolError::InvalidInput(format!(
                    "'kind' must be one of note, decision, blocker, question \
                     (got '{raw_kind}')"
                ))
            })?;

        let text = input
            .get("text")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|t| !t.is_empty())
            .ok_or_else(|| ToolError::InvalidInput("'text' is required".into()))?;

        // A root session has no agent id, and inventing one would write a
        // ledger nothing ever reads. Refuse loudly instead: the model that
        // called this as a root has misunderstood where it is running.
        let Some(id) = self.manager.find_by_session(context.session_id) else {
            return Err(ToolError::InvalidInput(
                "report_progress is only available to a sub-agent session".into(),
            ));
        };

        ledger::append(&id, &LedgerEntry::new(kind, text));

        // #962: the ledger write was silent in the log, so a child that
        // reported progress and a child that never called this tool looked
        // identical from outside — the only difference was a file nobody
        // grepped. One line naming the kind, and (below) whether it woke the
        // parent, is what makes "did it report, and did it escalate"
        // answerable from the log alone.
        tracing::info!(
            agent_id = %id,
            kind = kind.as_str(),
            chars = text.chars().count(),
            "report_progress recorded"
        );

        // #859: a blocker or a question is the child saying it cannot move
        // without the parent, and until now the ledger was write-only from its
        // side — the parent found out when it next happened to look, which for
        // a parked child is never. Notify on the two kinds that mean "stuck",
        // never on note/decision: those are progress, and waking a parent for
        // progress is the noise that makes it stop reading.
        if matches!(kind, LedgerKind::Blocker | LedgerKind::Question)
            && let Some(parent) = self.manager.get_parent_session_id(&id)
            && self.manager.attention_allowed(&id)
        {
            let label = self.manager.get_label(&id).unwrap_or_else(|| id.clone());
            // `false`: this child is about to END its turn, so it completes
            // rather than parking — the parent must be pointed at
            // `tell`, which is the only verb that starts a completed agent
            // again (#984).
            push_attention(parent, &label, &id, kind.as_str(), text, false);
            // #962: the notify is the half that reaches the parent, and it can
            // be suppressed by the per-agent rate limit above. Naming whether
            // it fired keeps "the child escalated and nobody was told"
            // distinguishable from "the child never escalated".
            tracing::info!(
                agent_id = %id,
                kind = kind.as_str(),
                notify = "sent",
                "report_progress escalated to the parent"
            );
        }

        Ok(ToolResult::success(format!(
            "recorded ({}) on agent {id}",
            kind.as_str()
        )))
    }
}
