//! Telegram processing-log flow: the collapsed, edited-in-place block that
//! folds tool calls and intermediate narration into one growing message.
//!
//! Moved VERBATIM out of handler.rs (#471 phase 1, pure decomposition —
//! only visibility widened to pub(crate) so the handler glob re-export
//! keeps every existing call site and test import stable). Covers the
//! streaming state types, the three renderers (classic HTML, rich details,
//! rich markdown), and the flow operations (open/refresh/append/restick/
//! freeze/fold).

use crate::brain::agent::service::ToolSize;
use crate::config::Config;
use std::sync::Arc;
use teloxide::prelude::*;
use teloxide::types::{MessageId, ParseMode};

use super::handler::{escape_html, format_inline, send_html_or_plain};
use super::state::TelegramState;

/// Individual tool call — each gets its own Telegram message.
pub(crate) struct ToolMsg {
    pub(crate) msg_id: Option<MessageId>,
    pub(crate) name: String,
    pub(crate) context: String,
    /// Raw, untruncated status source (the redacted bash command) for the
    /// flow's `#`-comment status extractor (#488). `context` is the decorated,
    /// middle-truncated display hint — wrong input for extraction because the
    /// wrapper hides a first-line `#` and truncation drops comments. Empty for
    /// non-bash tools.
    pub(crate) raw_context: String,
    /// None = running, Some(true) = success, Some(false) = failed
    pub(crate) completed: Option<bool>,
    /// #808 cue 2: the run id while this call's work is OUT of the turn.
    ///
    /// `completed` cannot express this. The completion event arrives at the
    /// deadline — the instant the tool hands back its handle — so a
    /// handed-over call carries `Some(true)` while its command is still
    /// running, and the row is then indistinguishable from a finished one.
    ///
    /// Cleared by LIVENESS (`prune_handed_over`), never by a push: a run that
    /// ends while the daemon is down folds no notification at all, and asking
    /// the manager which ids are live heals that case for free.
    pub(crate) handed_over: Option<String>,
    pub(crate) dirty: bool,
}

/// Per-message streaming state shared between the progress callback and the edit loop.
/// Each tool call gets its own message above; response streams in a separate message below.
/// Ordered display event — preserves chronological ordering of tools and intermediate texts.
#[derive(Clone)]
pub(crate) enum DisplayItem {
    /// New tool at this index in tool_msgs (needs send_message)
    NewTool(usize),
    /// Intermediate text between tool rounds, authored by the MODEL.
    Intermediate(String),
    /// Chrome authored HERE, not by the model: self-healing alerts, retry
    /// counters, provider switches. Renders identically to `Intermediate`
    /// and is kept apart only so it can never be mistaken for the turn's
    /// answer (#1253).
    System(String),
}

/// Unified runtime flow event for tool roll event ingestion.
#[allow(dead_code)]
#[derive(Clone, Debug, PartialEq)]
pub enum FlowEvent {
    /// Tool execution event with associated tool class and completion status
    Tool {
        name: String,
        context: String,
        completed: Option<bool>,
    },
    /// Background detached task lifecycle event (spawned / finished)
    BackgroundTask { action: String, details: String },
    /// Subagent lifecycle event (spawned / finished)
    Subagent { action: String, details: String },
    /// Context compaction event (started / finished)
    Compaction { details: String },
    /// Inbound notification received
    Notification { source: String, summary: String },
    /// Mid-turn queued user message injected
    QueuedInput { summary: String },
    /// System resilience / fallback / retry event
    SystemAlert { icon: &'static str, message: String },
    /// Model intermediate narration text
    Narration(String),
}

impl FlowEvent {
    /// Formats the event into a single display line with its class/status icon.
    #[allow(dead_code)]
    pub fn render_line(&self) -> String {
        match self {
            FlowEvent::Tool {
                name,
                context,
                completed,
            } => {
                let icon = tool_entry_icon(name, *completed);
                if context.is_empty() {
                    format!("{icon} {name}")
                } else {
                    format!("{icon} {name} {context}")
                }
            }
            FlowEvent::BackgroundTask { action, details } => {
                format!("⏏️ task {action}: {details}")
            }
            FlowEvent::Subagent { action, details } => {
                format!("🤖 subagent {action}: {details}")
            }
            FlowEvent::Compaction { details } => details.to_string(),
            FlowEvent::Notification { source, summary } => {
                format!("✉️ notify from {source}: {summary}")
            }
            FlowEvent::QueuedInput { summary } => {
                format!("📥 queued input: {summary}")
            }
            FlowEvent::SystemAlert { icon, message } => {
                format!("{icon} {message}")
            }
            FlowEvent::Narration(text) => text.clone(),
        }
    }
}

/// Clean tool entry formatting: strips redundant binary tool names for single-purpose
/// tools while retaining sub-command verbs for multi-purpose tools (e.g. `📋 show_plan`).
///
/// `handed_over` (#811) REPLACES the class icon with `⏏️`: a call whose work has
/// left the turn is stated by the icon alone. #808 stated it twice — the class
/// icon plus a trailing `⏏️` marker, and a whole sentence in the roll
/// (`⏏️ handed over: …`) — and the owner rejected both on sight: one row, one
/// icon, no prose. The flag is cleared by the liveness prune
/// ([`prune_handed_over`]), so the row reverts to its class icon on reap.
pub(crate) fn clean_tool_entry(
    name: &str,
    completed: Option<bool>,
    context: &str,
    handed_over: bool,
) -> (String, String) {
    let icon = if handed_over {
        "\u{23cf}\u{fe0f}"
    } else {
        tool_entry_icon(name, completed)
    };
    match name {
        "read_file"
        | "read_opencrabs_file"
        | "write_file"
        | "edit_file"
        | "hashline_edit"
        | "write_opencrabs_file"
        | "notebook_edit"
        | "grep"
        | "glob"
        | "ls"
        | "index_search"
        | "memory_search"
        | "exa_search"
        | "web_search"
        | "brave_search"
        | "channel_search"
        | "session_search"
        | "grep_docs"
        | "bash"
        | "run_code"
        | "http_request"
        | "web_scrape"
        | "browser_navigate"
        | "browser_click"
        | "browser_type"
        | "browser_eval"
        | "browser_content"
        | "browser_screenshot"
        | "browser_wait"
        | "browser_find"
        | "browser_close"
        | "pg_query"
        | "n8n_api"
        | "cron_manage"
        | "suggest_options"
        | "session_notify" => {
            let ctx = context.trim();
            if ctx.is_empty() {
                // If there is no argument context (e.g. `ls` with default cwd), keep tool name so it doesn't render as a bare icon.
                (format!("{icon} {name}"), String::new())
            } else {
                (icon.to_string(), ctx.to_string())
            }
        }
        _ => {
            // For multi-action tools like plan, config_manager, session_context, session_notify, etc.
            // keep tool name or action context
            (format!("{icon} {name}"), context.trim().to_string())
        }
    }
}

/// One entry in the in-place processing log (the growing `<blockquote
/// expandable>` message). Tool entries reference `tool_msgs` by index so a
/// status flip (⚙️ → ✅/❌) re-renders live; text entries hold the already
/// sanitized intermediate text (escaped at render time). Interleaving both in
/// one ordered flow lets tool calls and intermediate text share a single
/// collapsed block instead of each landing as a separate message.
#[derive(Clone, Debug)]
pub(crate) enum FlowEntry {
    /// A tool call at this index in `tool_msgs`.
    Tool(usize),
    /// Sanitized intermediate text authored by the MODEL (plain; escaped
    /// when rendered).
    Text(String),
    /// System chrome: self-healing alerts, retry counters, provider
    /// switches. Rendered exactly like `Text`, but never reclaimed as the
    /// turn's answer (#1253) — it is scaffolding, not a completion.
    System(String),
}

/// Snapshot of a goal sighted active this turn, along with its turn budget.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct RetainedGoal {
    pub(crate) text: String,
    pub(crate) turns_used: u32,
    pub(crate) max_turns: Option<u32>,
}

/// One intermediate bubble already delivered to Telegram: the text it carried
/// and the message ids it occupies (one id per 4096-char chunk on the HTML
/// plane).
///
/// The two travel together because the supersession cleanup must delete ONLY
/// the bubbles whose content the rich fallback re-sends — a text-only vector
/// cannot say which ids to spare, and the ids alone cannot say which text they
/// carry (#620).
pub(crate) struct SentBubble {
    /// The STRIPPED text form — the shape the HTML plane rendered and the
    /// final-response dedup compares against.
    pub(crate) text: String,
    /// Ids this bubble occupies. EMPTY for a bubble that carried media: it
    /// holds the only copy of that picture, so it is never burial evidence
    /// (#617) and never enters the cleanup's delete set.
    pub(crate) ids: Vec<MessageId>,
    /// The documents this bubble delivered, as `(path, bubble id)` (#1939).
    ///
    /// A document is not always carried by the bubble that named it: on the
    /// rich plane it rides the bubble's media array (so that bubble IS its
    /// address), while on the HTML plane it ships as its own bubble from the
    /// file floor. Either way the final leg's rich fallback needs an address to
    /// point the `📎` marker at, and its OWN `delivered` list is empty whenever
    /// the rich plane owns documents — so the address travels with the bubble
    /// that delivered them. The id is an `i32` because that is the shape
    /// `file_message_link` takes; the URL is built at the delivery site from the
    /// CHAT ID, which is what decides whether a message link exists at all
    /// (#771).
    pub(crate) delivered_files: Vec<(std::path::PathBuf, i32)>,
}

pub(crate) struct StreamingState {
    /// Whether this session's chat is a DM (owner-private). Drives scope-aware
    /// redaction: secrets show in DMs, scrub in group/channel chats (#677).
    pub(crate) is_dm: bool,
    /// Buffered `suggest_options` options (#724). The tool fires its event
    /// mid-turn, but the buttons must be the LAST thing in the chat, so we stash
    /// the options here and render them once, after the final delivery. Only the
    /// latest set is kept if the tool fires more than once.
    pub(crate) pending_suggestions:
        Option<Vec<crate::brain::tools::suggest_options::SuggestionItem>>,
    /// Trailing text reclaimed from the flow AFTER the option-surface Tool
    /// entry (#31): the model's post-halt sign-off iteration. Stashed by the
    /// options-pending reclaim in `deliver_final_response`, rendered by
    /// `render_suggestions` — rich: paragraph after the in-body button rows;
    /// classic: its own bubble. Keep-never-discard: the ack must neither leak
    /// into the answer bubble nor vanish with the flow block.
    pub(crate) pending_trailer: Option<String>,
    /// Response/thinking message (always at bottom)
    pub(crate) msg_id: Option<MessageId>,
    /// Reasoning/thinking text — streamed live, cleared before tool calls or response
    pub(crate) thinking: String,
    /// Each tool call = its own individual message
    pub(crate) tool_msgs: Vec<ToolMsg>,
    /// Ordered queue of new display items (tools + intermediates in chronological order)
    pub(crate) display_queue: Vec<DisplayItem>,
    /// Whether a live turn still owns a `stream_loop` that drains
    /// `display_queue` (#1140). `true` at construction, cleared in the SAME
    /// lock guard that takes the queue at turn end — the instant the last
    /// continuous drainer stops.
    ///
    /// It exists because a `ProgressEvent` can arrive AFTER the turn ended:
    /// `idle_post_turn` consolidation is spawned at the end of a turn and
    /// applies 30 s – 3 min later, so its `IdleCompactionSummary` reaches a
    /// callback bound to a `StreamingState` whose `stream_loop` has already
    /// `break`-ed and whose terminal take has already run. Pushing into
    /// `display_queue` there is a silent loss — nothing will ever drain it.
    /// The flag is the discriminator between "a live turn will drain my
    /// queue" and "nobody will", and the notice arm uses it to deliver
    /// directly instead of queueing into a dead queue.
    pub(crate) turn_live: bool,
    /// Message ID of the open processing-log message. Tool calls and
    /// intermediate text are appended to this one message (edited in place) so
    /// the whole procedural trace of a turn collapses into a single growing
    /// `<blockquote expandable>` block instead of one message per event. Set
    /// when the first entry lands; stays open for the rest of the turn so the
    /// final response is the only clean message at the bottom.
    pub(crate) open_group_msg_id: Option<MessageId>,
    /// Consecutive transport failures on the open block's rich edit (#1323).
    /// A dropped socket is temporary, so the edit is retried on the next tick
    /// rather than downgrading the block to HTML for the rest of its life.
    /// Counted so an endpoint that is genuinely unreachable still reaches HTML
    /// instead of spinning; reset by the first edit that lands.
    pub(crate) rich_transport_failures: u8,
    /// Ordered entries in the open processing-log message (tool calls +
    /// intermediate text, in chronological order). Rendered together into the
    /// `open_group_msg_id` message on every append/status change.
    pub(crate) flow_entries: Vec<FlowEntry>,
    /// Live duration shown in the open block's header while the turn runs
    /// ("45s"), rendered as the trailing duration segment after the status
    /// message and count (#509). The block is the SINGLE progress surface
    /// (#360): no standalone status ticker exists while a block is open.
    /// HTML-safe (escaped at build time). None once the final response lands.
    pub(crate) flow_status: Option<String>,
    /// True when the open flow block lives on the rich API (#420 path A):
    /// edits must ride edit_rich_html; false = classic HTML blockquote.
    pub(crate) flow_rich: bool,
    /// Response text from streaming chunks — own message at bottom
    pub(crate) response: String,
    /// The bubble the FINAL response landed in (id + exact HTML), captured on
    /// the classic HTML delivery path so `suggest_options` can merge its
    /// keyboard onto the answer instead of posting a separate "Suggested
    /// next" message. Table-free rich deliveries capture their markdown;
    /// voice stays None. None = suggestions fall back to standalone.
    pub(crate) final_bubble: Option<super::state::MergeBubble>,
    /// The latest delivered final answer, RETAINED past the suggestion path's
    /// `take()` so quiet mode can fold the previous turn's answer in place when
    /// the next turn starts (#679). `final_bubble` cannot serve that purpose:
    /// the suggestion merge consumes it. Same plane-tagged shape, and `None`
    /// whenever no foldable answer landed (voice, suppressed delivery, or a
    /// turn with no answer at all).
    pub(crate) published_answer: Option<super::state::MergeBubble>,
    pub(crate) dirty: bool,
    /// When true, the edit loop deletes the response message and creates a fresh one
    /// at the bottom of the chat (so it appears below tool/approval messages).
    pub(crate) recreate: bool,
    /// Pre-activity header preview (thinking excerpt / Working-on line),
    /// shown in the flow header while no flow entry yields an activity
    /// preview of its own. The flow message is the ONLY status surface: the
    /// legacy pre-block status bubble is gone, so early-turn status rides
    /// here from the first activity tick.
    pub(crate) header_preview: Option<String>,
    /// Auto-compaction in flight (#29): while set, `tick_flow_header` pins
    /// the header to `COMPACTING_HEADER_TEXT` regardless of the computed
    /// preview — no streaming chunks arrive during the silent window, so
    /// the ordinary preview would go stale. Cleared by the CompactionSummary
    /// arm; the next tick recomputes from live data.
    pub(crate) compacting: bool,
    /// Always-visible flow sections (plan title, checklist progress, active
    /// goal, ctx footer). Rolled by the edit loop from live data; ctx is set
    /// once at final delivery.
    pub(crate) sections: super::flow_chrome::FlowSections,
    /// Last active goal text sighted this turn (ADR 0005 Decision 10): the
    /// engine deletes the goal row when a plan task completes, so the chrome
    /// retains the text here and keeps the Goal section until settle. Per-turn
    /// state — a fresh StreamingState next turn drops any retained goal.
    /// Last active goal snapshot sighted this turn (ADR 0005 Decision 10): the
    /// engine deletes the goal row when a plan task completes, so the chrome
    /// retains the text and turn counters here and keeps the Goal section until settle. Per-turn
    /// state — a fresh StreamingState next turn drops any retained goal.
    pub(crate) retained_goal: Option<RetainedGoal>,
    /// Number of tool rounds completed (for display)
    pub(crate) tool_round_count: usize,
    /// When tool execution started (for elapsed time)
    pub(crate) tools_started_at: Option<std::time::Instant>,
    /// Instant the turn started (first user message), set once at construction
    /// and never reset — the wall-clock anchor for the header duration (#480),
    /// both live and settled. Distinct from `tools_started_at`, which is
    /// cleared on settle and re-armed per tool phase.
    pub(crate) turn_started_at: std::time::Instant,
    /// Terminal outcome once the turn ends, driving the settled block header
    /// (`✅ Finished (N tool calls, 45s)` / `❌ Failed` / `⏱ Timed out`, #480).
    /// `None` while the turn is live.
    pub(crate) flow_outcome: Option<FlowOutcome>,
    /// Background-task count (#1144), from `agent.background_manager()`
    /// `.detached_count_for(session_id)` (#877 — runs that actually LEFT the
    /// turn, not every registered one): `None` when no manager is wired,
    /// `Some(n)` otherwise. Drives BOTH remaining detached cues — the
    /// settled-header override ("Waiting for N background task(s)" instead of
    /// "✅ Finished") and the `N ⏏️` telemetry segment. #810 removed the sibling
    /// label field that used to feed a `🔧 … running` footer segment; the count
    /// is the whole surface now, and [`Self::mirror_tasks`] supplies the row
    /// for the mirrored half of it.
    pub(crate) bg_count: Option<usize>,
    /// Labels of this session's live MIRRORED external tasks (#877), oldest
    /// first, stamped from `background_manager().mirror_labels_for(session_id)`
    /// beside [`Self::bg_count`] — live tick, settle and resume.
    ///
    /// A claude-cli background task is counted by `bg_count` but owns no tool
    /// row and no run id, so without this the footer could say `1 ⏏️` with an
    /// empty roll. `flow_lines` renders one `⏏️ <label>` line per entry, and
    /// because the list is read from the SAME manager rows the count reads, a
    /// counted run can never lack a row: the line appears and disappears with
    /// the mirror itself.
    pub(crate) mirror_tasks: Vec<String>,
    /// Alive sub-agent counts (#1183), from the session-scoped read of the
    /// (process-global) sub-agent manager: `working` vs `awaiting` collection.
    /// Stamped on every activity tick while the turn is live (#585) and again
    /// at settle beside [`Self::bg_count`], so the telemetry segment and the
    /// waiting header both see a real count — sub-agents live outside
    /// `BackgroundTaskManager`, which the pre-#1183 header read exclusively.
    pub(crate) subagent_counts: SubagentCounts,
    /// Count of pending queued reactions / user messages mid-turn (#232).
    pub(crate) queued_count: usize,
    /// `sent_bubbles` — the intermediate bubbles already delivered this turn,
    /// each pairing the text it carried with the message ids it occupies
    /// (#620).
    ///
    /// The pairing is STRUCTURAL, not incidental: the supersession cleanup in
    /// `delivery.rs` deletes only the bubbles whose content the rich fallback
    /// re-sends, and neither half of the former two-vector shape could answer
    /// that question — a text-only vector cannot say which ids to spare, and
    /// the ids alone cannot say which text they carry (the HTML plane pushes
    /// ONE text against N chunk ids).
    ///
    /// A bubble that carried media keeps its text and gets `ids: vec![]` — the
    /// #617 guard: it holds the only copy of that picture, so it is never
    /// burial evidence and never enters the delete set.
    pub(crate) sent_bubbles: Vec<SentBubble>,
    /// Absolute paths of local images already delivered this turn by the
    /// promotion path (#502). The final media leg skips them so the same
    /// picture is never shipped twice; the promotion path skips them too, so
    /// a second intermediate naming the same file folds instead of opening a
    /// second bubble for a picture the reader already has.
    pub(crate) delivered_image_paths: Vec<std::path::PathBuf>,
    /// Message IDs of every voice note delivered to Telegram via `send_voice`
    /// (TTS responses to voice-input turns). This field exists purely as a
    /// load-bearing invariant: voice-reply IDs live here and MUST NEVER be
    /// iterated for deletion by any cleanup, cancellation, or rebuild path. If a
    /// future contributor adds a bulk cleanup over message IDs they have to
    /// consciously skip this field. The user's TTS voice note is the most
    /// expensive artefact to reproduce — it's a real synthesis call, not a
    /// cheap text render — so losing it to a sweep that "looked reasonable
    /// at the time" is a regression we've deliberately made hard to introduce.
    pub(crate) voice_msg_ids: Vec<MessageId>,
    /// Last plan keyboard actually applied to the open flow message via
    /// editMessageReplyMarkup (rich path only; the HTML edit path re-sends
    /// the markup inline on every edit).
    pub(crate) applied_plan_kb: super::flow_chrome::PlanKb,
    /// True from start until first response text arrives — enables rolling messages for CLI providers
    /// where tools complete instantly (ToolStarted+ToolCompleted back-to-back)
    pub(crate) processing: bool,
    /// True when the session's provider runs tools inside the CLI
    /// (`cli_handles_tools()`), i.e. claude-cli. CLI turns fold the whole model
    /// turn as intermediate narration into the block, so folded entries are
    /// capped to protect the 30K rich-block budget. API providers keep their
    /// answer in `response.content` and only fold brief interstitial narration,
    /// so they skip the per-entry cap and show full reasoning; the block-level
    /// 30K freeze still guards a pathological turn (#532 / upstream #531).
    pub(crate) is_cli: bool,
    /// Quiet mode for the turn's chat (#679): the tool roll stays collapsed on
    /// every edit, same as pre-#1021 behaviour.
    pub(crate) quiet_mode: bool,
}

/// A resolved line in the processing-log flow, ready to render. Tool lines
/// carry the status label (icon + name) and context; text lines carry the
/// sanitized intermediate text; system lines carry harness narration
/// (compaction banners, lifecycle chrome, resume notes). All are HTML-escaped
/// at render time.
pub(crate) enum FlowLine {
    Tool {
        label: String,
        /// Decorated display hint (`` (`cmd`) ``, middle-truncated).
        context: String,
        /// Raw command for `#`-comment status extraction (#488); empty for
        /// non-bash tools.
        raw_context: String,
    },
    Text(String),
    /// System/harness narration — compaction banners, turn-lifecycle chrome,
    /// resume notes — that belongs in the body log but must NEVER be promoted
    /// to the collapsed header preview or the latest intermediary thought
    /// (#444). Renders identically to `Text`; only the header selectors care.
    System(String),
}

/// Render resolved flow lines into final Telegram HTML. A lone tool line with
/// no other content stays a plain one-liner (mirrors #296); anything else
/// collapses into a single `<blockquote expandable>` block (Bot API 7.3+) that
/// renders with a tap-to-expand arrow in groups, DMs, and all official clients
/// with no rich-API dependency. Tool calls and intermediate text share the same
/// block so only the final response stays clean at the bottom (#300). Output is
/// final HTML — send via `send_html_or_plain`, never through
/// `markdown_to_telegram_html` (it would double-process the HTML).
/// Plain-text preview of the latest activity for the collapsed block header
/// (#405). Telegram's collapsed expandable blockquote shows the header plus the
/// first content line, and entries render chronologically — so without this a
/// long turn pins its FIRST narration line on screen forever while only the
/// header counters tick.
///
/// Priority chain: (1, #481 amended) the most recent HUMAN-READABLE
/// intermediary text, returned WHOLE — all paragraphs, newlines preserved, NOT
/// truncated — after skipping entries that are JSON, code blocks, or raw
/// output; (2, #482) line-start `#` comments from the most recent bash command
/// when there is no narration; (3) the most recent tool label + context. Each
/// renderer escapes/styles the returned text.
pub(crate) fn latest_activity_preview(lines: &[FlowLine]) -> Option<String> {
    for line in lines.iter().rev() {
        match line {
            FlowLine::Tool {
                label,
                raw_context,
                context,
            } => {
                // If it's a bash tool with line-start `#` comments, prefer those comments
                if let Some(comments) = is_bash_tool(label)
                    .then(|| extract_status_from_text(raw_context))
                    .flatten()
                {
                    return Some(comments);
                }
                return Some(if context.is_empty() {
                    label.clone()
                } else {
                    format!("{label} {context}")
                });
            }
            FlowLine::Text(t) => {
                if let Some(text) = human_readable_preview(t) {
                    return Some(text);
                }
            }
            // System/harness chrome (compaction banners, turn lifecycle) is not
            // a thought: skip it and keep scanning backward for real content
            // (#444).
            FlowLine::System(_) => {}
        }
    }
    None
}

/// Extract the latest human-readable intermediary thought / prose entry preceding
/// active or recent tool calls (#291).
pub(crate) fn latest_intermediary_thought(lines: &[FlowLine]) -> Option<String> {
    lines.iter().rev().find_map(|line| match line {
        FlowLine::Text(t) => human_readable_preview(t),
        // Provenance-explicit (#444): system chrome is never a thought, and
        // tool lines never carry thought text. Matching each variant by name
        // (instead of a `_` catch-all) keeps a future variant from being
        // silently classified as narration.
        FlowLine::System(_) => None,
        FlowLine::Tool { .. } => None,
    })
}

/// A flow tool line is a bash call when its name (the last word of the
/// `{icon} {name}` label) is `bash`.
fn is_bash_tool(label: &str) -> bool {
    label.split_whitespace().last() == Some("bash")
}

/// Extract line-start `#` comments from a bash command as status text (#482).
/// A comment is a line whose first non-whitespace char is `#` — no shell-aware
/// parsing of inline `#` (amendment). The `#` and any `---`/`===` decoration
/// are stripped, so `# --- Setup environment ---` yields `Setup environment`.
/// Multiple comments join by newlines, untruncated (amendment). Shebang lines
/// (`#!`) are ignored. `None` when the command has no line-start comments.
pub(crate) fn extract_status_from_text(command: &str) -> Option<String> {
    let comments: Vec<String> = command
        .lines()
        .map(str::trim)
        .filter(|l| l.starts_with('#') && !l.starts_with("#!"))
        .map(|l| {
            l.trim_start_matches('#')
                .trim()
                .trim_matches(|c: char| c == '-' || c == '=' || c.is_whitespace())
                .to_string()
        })
        .filter(|l| !l.is_empty())
        .collect();
    (!comments.is_empty()).then(|| comments.join("\n"))
}

/// Return an intermediary text entry as a preview when it is human-readable
/// narration, else `None` so the caller skips backward to an earlier entry
/// (#481). Skips JSON (starts with `{`/`[`), code blocks (starts with a triple
/// backtick), and raw output (a single token with no internal whitespace — a
/// bare number or path). Human-readable text is returned WHOLE: trimmed, inline
/// markdown markers (`*`/`` ` ``/`_`) stripped so the preview never shows raw
/// source, newlines preserved, no truncation (amendment: whole intermediary
/// text as the status source).
fn human_readable_preview(text: &str) -> Option<String> {
    let trimmed = text.trim();
    // Raw output: one bare token, no internal whitespace, that reads as a path
    // or number (has a `/` or no letters at all) — e.g. `src/foo.rs` or `12345`.
    // A one-word sentence like `Done.` keeps its letters and is NOT raw.
    let looks_raw = !trimmed.chars().any(char::is_whitespace)
        && (trimmed.contains('/') || !trimmed.chars().any(char::is_alphabetic));
    if trimmed.is_empty()
        || trimmed.starts_with('{')
        || trimmed.starts_with('[')
        || trimmed.starts_with("```")
        || looks_raw
    {
        return None;
    }
    let cleaned: String = trimmed
        .chars()
        .filter(|c| !matches!(c, '*' | '`' | '_'))
        .collect();
    let cleaned = cleaned.trim();
    (!cleaned.is_empty()).then(|| cleaned.to_string())
}

/// Longest folded narration entry kept in the collapsed flow block (#489).
/// The block is a PROGRESS view, not the full transcript: capping each
/// folded `Text` entry keeps the block compact so far more tool rounds fit
/// before the 30K rich size freeze. Matters most for Claude CLI, whose
/// answer streams as intermediate text folded into the block (API keeps it
/// in response.content). Display-only: the renderers read `flow_entries`
/// without mutating them, so `take_folded_final` still reclaims the FULL
/// final answer.
const FOLDED_NARRATION_CAP: usize = 300;

/// Per-entry cap for API providers. Their answer lives in `response.content`,
/// not folded text, so only brief interstitial narration folds into the block;
/// skipping the tight CLI cap keeps that reasoning readable. `usize::MAX` means
/// "no per-entry truncation" — the block-level 30K rich freeze remains the
/// guard against a pathological many-round turn (#532 / upstream #531).
const API_NARRATION_CAP: usize = usize::MAX;

/// The folded-narration cap for a turn: the tight [`FOLDED_NARRATION_CAP`] for
/// CLI providers (whose whole turn folds into the block and would fill the 30K
/// budget), or [`API_NARRATION_CAP`] (uncapped) for API providers.
fn narration_cap_for(is_cli: bool) -> usize {
    if is_cli {
        FOLDED_NARRATION_CAP
    } else {
        API_NARRATION_CAP
    }
}

/// Truncate a folded narration entry to `cap` chars on a char boundary,
/// appending an ellipsis when cut. Short entries (and any entry when
/// `cap == usize::MAX`) pass through unchanged.
fn cap_narration(text: &str, cap: usize) -> String {
    if text.chars().count() <= cap {
        return text.to_string();
    }
    let capped: String = text.chars().take(cap).collect();
    format!("{capped}…")
}

// Channel code renders through the `_chrome` variants; these no-chrome
// wrappers stay as the test entry points pinning the renderer contract.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn render_flow_html(lines: &[FlowLine], live_status: Option<&str>) -> String {
    render_flow_html_with(lines, &FlowHeader::Live(live_status))
}

#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn render_flow_html_with(lines: &[FlowLine], header: &FlowHeader) -> String {
    render_flow_html_chrome(
        lines,
        header,
        None,
        &super::flow_chrome::FlowSections::default(),
        0,
    )
}

pub(crate) fn render_flow_html_chrome(
    lines: &[FlowLine],
    header: &FlowHeader,
    fallback_status: Option<&str>,
    sections: &super::flow_chrome::FlowSections,
    elapsed_secs: u64,
) -> String {
    render_flow_html_chrome_pref(
        lines,
        header,
        fallback_status,
        sections,
        FOLDED_NARRATION_CAP,
        elapsed_secs,
        false,
        None,
        false,
    )
}

/// Decompose the renderer's header / sections / activity into the merged-footer
/// inputs (ADR 0005 Decision 12), shared by the classic and rich paths so the
/// footer join can never drift between surfaces.
#[allow(clippy::too_many_arguments)] // one primitive per footer input; the
// decomposition IS the point (ADR 0005 Decision 12)
fn footer_parts<'a>(
    header: &'a FlowHeader,
    fallback_status: Option<&'a str>,
    sections: &'a super::flow_chrome::FlowSections,
    compacting: bool,
    thought: Option<&'a str>,
    activity: Option<&'a str>,
    tool_count: usize,
    has_log: bool,
    elapsed_secs: u64,
) -> super::flow_chrome::FooterParts<'a> {
    let outcome = match header {
        FlowHeader::Settled { icon, verb, .. } => Some((*icon, *verb)),
        FlowHeader::Live(_) => None,
    };
    let has_goal = sections.goal.is_some();
    super::flow_chrome::FooterParts {
        outcome,
        compacting,
        plan_mode: sections.plan_mode,
        working_on: fallback_status,
        thought,
        activity,
        tool_count,
        has_log,
        ctx: sections.ctx.as_deref(),
        elapsed_secs,
        has_goal,
    }
}

/// Build the flow-message body entries (tool + intermediate-text lines) shared
/// by the classic and rich renderers, plus the tool count.
/// Implements consecutive repetition deduplication with leading `N ×` format (#251).
fn flow_body_entries(lines: &[FlowLine], narration_cap: usize) -> (Vec<String>, usize) {
    let mut out: Vec<String> = Vec::new();
    let mut tool_count = 0usize;

    // Deduplicate consecutive identical lines with `N ×`
    struct Run {
        rendered: String,
        count: usize,
        is_tool: bool,
    }

    let mut runs: Vec<Run> = Vec::new();

    for line in lines {
        match line {
            FlowLine::Tool { label, context, .. } => {
                tool_count += 1;
                let ctx = context.trim();
                let rendered = if ctx.is_empty() {
                    format!("<b>{}</b>", escape_html(label))
                } else {
                    format!(
                        "<b>{}</b> <code>{}</code>",
                        escape_html(label),
                        escape_html(ctx)
                    )
                };

                let matched_last = match runs.last_mut() {
                    Some(last) if last.rendered == rendered => {
                        last.count += 1;
                        true
                    }
                    _ => false,
                };
                if !matched_last {
                    runs.push(Run {
                        rendered,
                        count: 1,
                        is_tool: true,
                    });
                }
            }
            // `System` renders byte-identically to `Text` in the body log: the
            // provenance split exists only for the header selectors (#444), so
            // the two variants share one render arm rather than duplicating it.
            FlowLine::Text(text) | FlowLine::System(text) => {
                let text = text.trim();
                if !text.is_empty() {
                    let rendered = format_inline(&escape_html(&cap_narration(text, narration_cap)));
                    runs.push(Run {
                        rendered,
                        count: 1,
                        is_tool: false,
                    });
                }
            }
        }
    }

    for run in runs {
        if run.count > 1 && run.is_tool {
            // Apply `N ×` right after the leading icon tag or bold tag
            // e.g. "<b>📄</b> <code>foo.rs</code>" -> "<b>📄 3 ×</b> <code>foo.rs</code>"
            if let Some(pos) = run.rendered.find("</b>") {
                let (prefix, suffix) = run.rendered.split_at(pos);
                out.push(format!(
                    "{prefix} {} ×</b>{suffix}",
                    run.count,
                    suffix = &suffix[4..]
                ));
            } else {
                out.push(format!("{} × {}", run.count, run.rendered));
            }
        } else {
            out.push(run.rendered);
        }
    }

    (out, tool_count)
}

/// Classic HTML flow message (ADR 0005): an uncollapsed shell, never one outer
/// expandable. The always-visible plan chrome (title / progress / goal) leads;
/// the processing log, when it has entries, sits in its own
/// `<blockquote expandable>` (full body, no summary line above it — Decision
/// 11/12); the merged footer is the plain final line (Decision 3).
/// `elapsed_secs` drives the footer clock (Decision 13).
#[allow(clippy::too_many_arguments)] // chrome-pref signature keeps render knobs explicit (#29 adds compacting)
pub(crate) fn render_flow_html_chrome_pref(
    lines: &[FlowLine],
    header: &FlowHeader,
    fallback_status: Option<&str>,
    sections: &super::flow_chrome::FlowSections,
    narration_cap: usize,
    elapsed_secs: u64,
    compacting: bool,
    telemetry: Option<&super::flow_chrome::TelemetryMetrics>,
    quiet_mode: bool,
) -> String {
    let (out, tool_count) = flow_body_entries(lines, narration_cap);
    let has_log = !out.is_empty();
    // Dedupe (#29): during the silent window the newest log line IS the ⏳
    // body entry while the pinned header_preview carries the dedicated
    // compacting state — rendering both doubles the compaction text in the
    // footer (the owner-sighted live-fire bug). Suppress the activity-derived
    // segment while the flag is set; the pinned constant stays the sole
    // compaction string, and the #1052 split moves the gear onto the count.
    let activity = if compacting {
        None
    } else {
        latest_activity_preview(lines)
    };
    let thought = if compacting {
        None
    } else {
        latest_intermediary_thought(lines)
    };
    let parts = footer_parts(
        header,
        fallback_status,
        sections,
        compacting,
        thought.as_deref(),
        activity.as_deref(),
        tool_count,
        has_log,
        elapsed_secs,
    );
    let telem_line =
        super::flow_chrome::standalone_telemetry_line(&parts, telemetry, HeaderMarkup::Html);
    let summary_hdr = super::flow_chrome::summary_header(&parts, HeaderMarkup::Html);

    // Always-visible plan chrome in the locked vertical order (title, prose
    // expandables, ☐/☑ checklist rows, goal — ADR 0005 Decision 3), assembled
    // for the classic Bot API HTML dialect (blank lines stand in for the rich
    // <hr> boundaries — Decision 13). Settled renders swap a completed goal's
    // icon to ✅ (Decision 10).
    let chrome = sections.chrome_classic(matches!(header, FlowHeader::Settled { .. }));

    let assemble = |roll_open: bool| -> String {
        let mut msg = String::new();
        if !chrome.is_empty() {
            msg.push_str(&chrome);
        }
        if has_log {
            if !msg.is_empty() {
                msg.push_str("\n\n");
            }
            let body = out.join("\n\n");
            let log_block = format_tool_roll_classic_block(roll_open, &summary_hdr, &body);
            msg.push_str(&format!("{telem_line}\n{log_block}"));
        } else {
            if !msg.is_empty() {
                msg.push_str("\n\n");
            }
            msg.push_str(&telem_line);
        }
        msg
    };

    let roll_open = tool_roll_wants_expanded(header, quiet_mode);
    let msg = assemble(roll_open);
    if roll_open && msg.chars().count() > HTML_FLOW_CHAR_FREEZE {
        assemble(false)
    } else {
        msg
    }
}

/// Render resolved flow lines as a `<details><summary>` collapsible for the
/// rich API's HTML input mode (#420 path A): the server parses it into a
/// native RichBlockDetails (summary/blocks/is_open), giving collapse parity
/// with the classic `<blockquote expandable>` PLUS the 32K rich limit, so
/// long tool chains stop splitting into multiple blocks. The summary carries
/// the live header (#360) and the latest-activity preview (#405); the
/// chronological log is the collapsed body. A lone tool line stays a plain
/// one-liner (mirrors #296, same as the HTML renderer).
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn render_flow_details(lines: &[FlowLine], live_status: Option<&str>) -> String {
    render_flow_details_with(lines, &FlowHeader::Live(live_status))
}

#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn render_flow_details_with(lines: &[FlowLine], header: &FlowHeader) -> String {
    render_flow_details_chrome(
        lines,
        header,
        None,
        &super::flow_chrome::FlowSections::default(),
        0,
    )
}

pub(crate) fn render_flow_details_chrome(
    lines: &[FlowLine],
    header: &FlowHeader,
    fallback_status: Option<&str>,
    sections: &super::flow_chrome::FlowSections,
    elapsed_secs: u64,
) -> String {
    render_flow_details_chrome_pref(
        lines,
        header,
        fallback_status,
        sections,
        FOLDED_NARRATION_CAP,
        elapsed_secs,
        false,
        None,
        false,
    )
}

/// Rich `<details>` flow message (#420 path A) reshaped for ADR 0005: an
/// uncollapsed shell, never one outer expandable. Always-visible plan chrome
/// leads as a `<p>` block; a `<p>&nbsp;</p>` spacer precedes the footer when
/// chrome is present (Decision 13); the merged footer is a `<sub>` line, and
/// when the log has entries that `<sub>` becomes the processing-log `<summary>`
/// with the full entry list as the collapsed body (Decision 12). `elapsed_secs`
/// drives the footer clock.
#[allow(clippy::too_many_arguments)] // same as html chrome-pref (#29 adds compacting)
pub(crate) fn render_flow_details_chrome_pref(
    lines: &[FlowLine],
    header: &FlowHeader,
    fallback_status: Option<&str>,
    sections: &super::flow_chrome::FlowSections,
    narration_cap: usize,
    elapsed_secs: u64,
    compacting: bool,
    telemetry: Option<&super::flow_chrome::TelemetryMetrics>,
    quiet_mode: bool,
) -> String {
    let (out, tool_count) = flow_body_entries(lines, narration_cap);
    let has_log = !out.is_empty();
    // Dedupe (#29): same suppression as the classic renderer — the footer
    // join must never drift between surfaces (ADR 0005 Decision 12), so the
    // compacting flag kills the activity segment here too.
    let activity = if compacting {
        None
    } else {
        latest_activity_preview(lines)
    };
    let thought = if compacting {
        None
    } else {
        latest_intermediary_thought(lines)
    };
    let parts = footer_parts(
        header,
        fallback_status,
        sections,
        compacting,
        thought.as_deref(),
        activity.as_deref(),
        tool_count,
        has_log,
        elapsed_secs,
    );
    let telem_line =
        super::flow_chrome::standalone_telemetry_line(&parts, telemetry, HeaderMarkup::Html);
    let summary_hdr = super::flow_chrome::summary_header(&parts, HeaderMarkup::Html);

    let chrome = sections.chrome_rich(matches!(header, FlowHeader::Settled { .. }));

    let assemble = |roll_open: bool| -> String {
        let mut msg = String::new();
        if !chrome.is_empty() {
            // Always-visible plan chrome in the locked vertical order: title flush
            // against the per-heading prose <details>, <hr> boundaries, ☐/☑
            // checklist rows, goal (ADR 0005 Decision 3/12/13); a kept spacer
            // follows before the footer.
            msg.push_str(&chrome);
            msg.push_str("<p>&nbsp;</p>");
        }
        if has_log {
            // Top: Telemetry line (Option A)
            // Below: Collapsible details with activity summary header
            msg.push_str(&super::rich::paragraph_html(&telem_line));
            let body: String = out.iter().map(|e| super::rich::paragraph_html(e)).collect();
            msg.push_str(&format!(
                "{}<summary><sub>{summary_hdr}</sub></summary>{body}</details>",
                details_opener_tag(roll_open)
            ));
        } else {
            // No log yet: a plain <sub> footer line.
            msg.push_str(&format!("<sub>{telem_line}</sub>"));
        }
        msg
    };

    let roll_open = tool_roll_wants_expanded(header, quiet_mode);
    let msg = assemble(roll_open);
    if roll_open && msg.chars().count() > RICH_FLOW_CHAR_FREEZE {
        assemble(false)
    } else {
        msg
    }
}

/// Render resolved flow lines into markdown for the rich API
/// (`sendRichMessage`). The rich API supports 32K chars (vs 4096 for HTML),
/// so long tool chains fit in a single message without splitting (#393).
/// Output is markdown — send via `send_rich_markdown` / `edit_rich_markdown`.
/// Falls back to `render_flow_html` on rich API failure.
// Channel-unused since the #421 revert (the rich flow path shipped with no
// collapse); kept because #420 reuses this renderer once RichBlockDetails
// serialization lands, and its tests pin the markdown contract meanwhile.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn render_flow_rich(
    lines: &[FlowLine],
    live_status: Option<&str>,
    compacting: bool,
) -> String {
    let mut out: Vec<String> = Vec::new();
    let mut tool_count = 0usize;
    for line in lines {
        match line {
            FlowLine::Tool { label, context, .. } => {
                tool_count += 1;
                let ctx = context.trim();
                if ctx.is_empty() {
                    out.push(format!("**{label}**"));
                } else {
                    out.push(format!("**{label}** `{ctx}`"));
                }
            }
            // `System` shares the `Text` render arm: the body log shows chrome
            // exactly as it shows narration — only the header selectors tell
            // them apart (#444).
            FlowLine::Text(text) | FlowLine::System(text) => {
                let text = text.trim();
                if !text.is_empty() {
                    out.push(text.to_string());
                }
            }
        }
    }
    if out.is_empty() {
        // Header-only render: the markdown path allows empty entries too so
        // the three renderers agree on the header-only contract.
        return flow_header_text(
            tool_count,
            &FlowHeader::Live(live_status),
            None,
            HeaderMarkup::Markdown,
        );
    }
    if out.len() == 1 && tool_count == 1 {
        // Lone tool line stays plain (#296); the live status rides on it so
        // the single surface still shows progress from the first call (#360).
        return match live_status {
            Some(st) => format!("{} • {}", out.remove(0), st),
            None => out.remove(0),
        };
    }
    // Same latest-activity preview as the HTML renderer (#405), leading the
    // header status-first (#509); this markdown path is always live. Raw text,
    // no escaping — the markdown dialect keeps narration verbatim. Dedupe
    // (#29): while the compacting flag is set the newest line is the ⏳ body
    // entry — suppress it here too so the three renderers never drift.
    let status_msg = if compacting {
        None
    } else {
        latest_activity_preview(lines)
    };
    let header = flow_header_text(
        tool_count,
        &FlowHeader::Live(live_status),
        status_msg.as_deref(),
        HeaderMarkup::Markdown,
    );
    format!("{header}\n\n{}", out.join("\n\n"))
}

/// Wall-clock duration for the flow-block header (#480): precise seconds under
/// a minute (`45s`), then `X min Ys` (`1 min 30s`, `5 min 0s`). Used for both
/// the live header and the settled outcome header, anchored at turn start.
/// Replaces `humanize_elapsed_coarse`: the block is the design, so a manually
/// expanded block collapsing on a header edit is a client-side (Desktop)
/// behavior we can't detect, and precise progress time is worth more.
pub(crate) fn humanize_duration(secs: u64) -> String {
    if secs < 60 {
        format!("{secs}s")
    } else {
        format!("{} min {}s", secs / 60, secs % 60)
    }
}

/// Header text pinned for the whole silent window (#29). No percentage on
/// purpose: compaction progress is unknowable (one summarizer call), so a
/// number here would read as a fake progress bar. The START line carries the
/// fill level instead — that IS knowable.
pub(crate) const COMPACTING_HEADER_TEXT: &str = "⏳ Compacting context…";

/// Flow-block body line posted when auto-compaction starts (#29). The
/// percentage is the context FILL LEVEL at trigger time — a "how full was
/// it" fact, never a progress indicator. The ETA hint, when present, is the
/// duration the session's PREVIOUS compaction actually took (E2) — grounded
/// in observation, never a static guess: the old `≈10–60s` constant was
/// retired because it was never right (observed live range 10s → 29 min),
/// so a session with no compaction history renders no parenthetical at all.
pub(crate) fn compacting_flow_line(
    usage_pct: f64,
    _predicted: Option<std::time::Duration>,
) -> String {
    format!("⏳ compact: {:.0}% 🧠", usage_pct)
}

/// Flow-block body line for a compaction REFUSED on the true floor (#1255).
///
/// The refusal is not progress, so it renders no fill arrow: it renders the
/// ARITHMETIC that made a pass pointless — the floor as a percentage of the
/// window, the largest irreducible term behind it, and the gate the floor is
/// above. Without this row a lane that declines to compact looks identical to
/// one that simply had nothing to do, which is how six measured passes of
/// session `40427d4f` rendered six "⏳ compact: N%" lines and never once said
/// why the fill would not move.
///
/// `largest_term` is named by the brain (`CompactionFloor::largest_term`), not
/// chosen here: the term with the biggest token count is the one an operator
/// can act on, and the choice must be the same on every surface.
///
/// The token count is printed in full rather than through
/// `format_token_count`: this row exists to reconcile against a gate, and
/// "35K" cannot be checked against the numbers in the log.
pub(crate) fn compaction_floor_line(
    floor_pct: f64,
    largest_term: &str,
    largest_tokens: usize,
    gate_pct: f64,
) -> String {
    format!(
        "⛔ compact refused: floor {:.1}% — {} {} tok; the gate needs {:.0}%",
        floor_pct, largest_term, largest_tokens, gate_pct,
    )
}

/// Flow-block body line posted when compaction finishes (#29).
pub(crate) fn compacted_flow_line(
    before_pct: f64,
    after_pct: f64,
    _elapsed: std::time::Duration,
) -> String {
    format!("🧹 compact: {:.0}% → {:.0}% 🧠", before_pct, after_pct)
}

/// Headline for idle post-turn consolidation (#1016) — not the 65% gate card.
pub(crate) fn idle_compacted_flow_line(
    before_pct: f64,
    after_pct: f64,
    segments_before: usize,
    segments_after: usize,
    elapsed: std::time::Duration,
) -> String {
    format!(
        "🧹 idle merge: {:.0}% → {:.0}% · segments {segments_before} → {segments_after} · {}",
        before_pct,
        after_pct,
        format_breakdown_elapsed(elapsed),
    )
}

/// Idle consolidation receipt (#1016): visually distinct from `compaction_breakdown`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn idle_compaction_notice(
    before_pct: f64,
    after_budget_pct: f64,
    before_budget_tokens: usize,
    after_budget_tokens: usize,
    segments_before: usize,
    segments_after: usize,
    ctx_max: u32,
    elapsed: std::time::Duration,
    cache_hint: Option<&str>,
) -> String {
    let tok = |n: usize| crate::utils::format_token_count(n.min(u32::MAX as usize) as u32);
    let mut lines = vec![
        idle_compacted_flow_line(
            before_pct,
            after_budget_pct,
            segments_before,
            segments_after,
            elapsed,
        ),
        "   **idle consolidation**".to_string(),
        String::new(),
        "| metric | value |".to_string(),
        "|---|---|".to_string(),
        // #1208: the same one-basis rule as `compaction_breakdown` — a budget
        // `before_pct` paired with an anchored after-value invents a drop of
        // `static_overhead/window` on a consolidation that freed nothing.
        format!(
            "| fill | {:.0}% → {:.0}% of {} |",
            before_pct,
            after_budget_pct,
            tok(ctx_max as usize),
        ),
        format!(
            "| tokens | {} → {} ({}) |",
            tok(before_budget_tokens),
            tok(after_budget_tokens),
            format_breakdown_delta(before_budget_tokens, after_budget_tokens),
        ),
        format!("| segments | {segments_before} → {segments_after} |",),
        format!("| took | {} |", format_breakdown_elapsed(elapsed)),
    ];
    if let Some(hint) = cache_hint {
        lines.push(String::new());
        lines.push(hint.to_string());
    }
    lines.join("\n")
}

/// Everything the post-compaction breakdown card renders (#824).
///
/// The card rides the flow block's EXISTING `<blockquote expandable>`, so it
/// folds with the turn's log and costs no extra message. It must never be a
/// second blockquote: the Bot API states that `blockquote` and
/// `expandable_blockquote` entities "can't be nested", and a nested one
/// renders flat.
pub(crate) struct CompactionBreakdown<'a> {
    /// Budget-basis numerators of `before_pct` / `after_budget_pct` (#1208) —
    /// what the `tokens` row renders.
    ///
    /// The `fill` row beside it is a BUDGET percentage (`budget_usage_pct`,
    /// #1030), so the token row must be the budget numerator or the two rows
    /// describe different quantities. That mismatch is the defect: a pass that
    /// freed budget could print `98K → 100K (+1K)` above a `69% → 50%` fill,
    /// one card reporting growth for a compaction that freed 38K of effective
    /// context. The raw local estimate (`token_count`) stays on the EVENT for
    /// diagnostics; no row reads it.
    pub(crate) before_budget_tokens: usize,
    pub(crate) after_budget_tokens: usize,
    /// Before fill — the budget percentage the gate itself measures.
    pub(crate) before_pct: f64,
    /// After fill on the SAME budget basis (#1208), captured with the overhead
    /// in force after the apply.
    ///
    /// The event's own `after_pct` is deliberately NOT used here: it is the
    /// ANCHORED basis (`context_usage_pct()`), because `compaction_reduced`
    /// reads it and re-basing it would move the non-reducing brake. A card
    /// that pairs a budget `before_pct` with an anchored `after_pct` invents a
    /// drop of `static_overhead/window` whenever the session was un-anchored at
    /// the gate — a phantom saving on a compaction that freed nothing.
    pub(crate) after_budget_pct: f64,
    /// Which scope the summariser was pointed at, and the token size of that
    /// input (#833 follow-up).
    ///
    /// The card's percentages are only readable beside these: a
    /// `DeltaSinceMarker` pass leaves the frozen segments untouched, so its
    /// before/after describe the same window minus one delta and the fill can
    /// legitimately climb — while a `SegmentConsolidation` rewrites the
    /// segments and the fill drops. Without the scope the two look identical
    /// and a losing pass reads like a winning one (#438).
    ///
    /// A LABEL (`"full"` / `"delta"` / `"consolidate"`), because the event that
    /// carries it is public while `CompactionScope` is `pub(crate)` — see
    /// `ProgressEvent::CompactionSummary::scope` (gate run 43740608570).
    pub(crate) scope: &'static str,
    pub(crate) input_tokens: usize,
    pub(crate) ctx_max: u32,
    pub(crate) elapsed: std::time::Duration,
    /// Per-tool schema cost the next request carries (#824 event field).
    ///
    /// Summed into a single TOTAL row (owner order 2026-11-15): the ranked list
    /// of six names plus a `+18` tail answered nothing a reader acted on, so
    /// only the count, the KB and the share survive.
    pub(crate) tool_sizes: &'a [ToolSize],
    /// The continuation document, whose `context-manifest` fence declares the
    /// kept and dropped sets.
    ///
    /// Empty when `truncated` is set (#994): there is no document, and the row
    /// must say so instead of printing a parts count for nothing.
    pub(crate) summary: &'a str,
    /// #994: the summariser's document was CUT at its output limit, so this
    /// compaction produced no summary at all — only the marker row that says so.
    pub(crate) truncated: bool,
    /// The `.md` documents this compaction's manifest resolved and measured
    /// (#846), newest-read first. Empty when the manifest named none — and
    /// then the card renders byte-identical to the pre-#846 shape.
    pub(crate) documents: &'a [crate::brain::tools::retained_docs::DocEntry],
    /// Paths the manifest named that resolution refused, each carrying its
    /// reason. Non-empty with an empty `documents` is the case that must NOT
    /// render as "no documents": the model asked for two and got none.
    pub(crate) document_refusals: &'a [String],
    /// `cache: ~42k of 68k re-read (62%)` (#1025) — the prompt-cache cost of
    /// this compaction, already rendered by `cache_impact::format_hint`.
    /// `None` when the estimate was not taken (a caller that predates #1025).
    pub(crate) cache_hint: Option<&'a str>,
}

/// One manifest entry resolved against the skill registry.
struct BreakdownEntry {
    label: String,
    /// `None` when the name matches no skill and no aux file — a tool name or
    /// a stale slug. Measured, never assumed.
    tokens: Option<usize>,
    /// The document's own byte length: the card's KB column.
    bytes: Option<usize>,
    /// Line count — skills and their auxiliary documents carry LOC; a tool
    /// schema does not (its line count would be an accident of JSON layout).
    lines: Option<usize>,
}

impl BreakdownEntry {
    /// Weigh one resolved document with the request path's own tokenizer, and
    /// record its byte size and line count beside it.
    fn measured(label: &str, body: &str) -> Self {
        Self {
            label: label.to_string(),
            tokens: Some(crate::brain::tokenizer::count_tokens(body)),
            bytes: Some(body.len()),
            lines: Some(body.lines().count()),
        }
    }

    /// A name that resolves to nothing measurable (a tool name in
    /// `discard_skills`, or a slug this box no longer carries).
    fn unresolved(label: &str) -> Self {
        Self {
            label: label.to_string(),
            tokens: None,
            bytes: None,
            lines: None,
        }
    }
}

/// Resolve manifest names against the registry, weighing each with the same
/// tokenizer and the same body the request path injects.
///
/// A bare slug is measured through `prompt_body()`, so the number matches what
/// `retained_set_tokens` weighs (review-gate reminder and size warning
/// included). `skill/aux.md` resolves to that auxiliary document's body.
fn resolve_breakdown_entries(
    names: &[String],
    skills: &[crate::brain::skills::Skill],
) -> Vec<BreakdownEntry> {
    names
        .iter()
        .filter_map(|raw| {
            let name = raw.trim();
            if name.is_empty() {
                return None;
            }
            // `skill/aux.md` — an auxiliary document of a loaded skill.
            // Resolved through one chain (no nested `if let`: edition 2024
            // clippy collapses those into let-chains, and the gate is -D).
            let aux = name.split_once('/').and_then(|(slug, file)| {
                skills
                    .iter()
                    .find(|s| s.name == slug)
                    .and_then(|s| s.auxiliary_files.iter().find(|a| a.name == file))
            });
            if let Some(aux) = aux {
                return Some(BreakdownEntry::measured(name, &aux.body));
            }
            let body = skills
                .iter()
                .find(|s| s.name == name)
                .map(|s| s.prompt_body());
            Some(match body {
                Some(body) => BreakdownEntry::measured(name, &body),
                None => BreakdownEntry::unresolved(name),
            })
        })
        .collect()
}

/// `21s` / `1m 42s`: the silent window's measured duration.
///
/// Whole seconds are TRUNCATED, never rounded: a 21.5 s window must not read
/// as 22 s, because the number is presented as a measurement.
fn format_breakdown_elapsed(d: std::time::Duration) -> String {
    let secs = d.as_secs();
    if secs >= 60 {
        format!("{}m {:02}s", secs / 60, secs % 60)
    } else {
        format!("{secs}s")
    }
}

/// `-24K, -18.7%`: signed, so a compaction that GREW the context reads as
/// growth instead of as an unsigned lie.
fn format_breakdown_delta(before: usize, after: usize) -> String {
    let delta = after as i64 - before as i64;
    let sign = if delta < 0 { '-' } else { '+' };
    let pct = if before > 0 {
        (delta as f64 / before as f64) * 100.0
    } else {
        0.0
    };
    format!(
        "{sign}{}, {sign}{:.1}%",
        crate::utils::format_token_count(delta.unsigned_abs().min(u32::MAX as u64) as u32),
        pct.abs()
    )
}

/// `57.0KB` — the card's size column.
///
/// One decimal, so a 0.4 KB tool schema and a 57 KB skill are legible on the
/// same scale. Bytes, not tokens: the token columns are already on the card
/// (`tokens`, `fill`) and the owner asked for a size beside each name.
fn format_breakdown_kb(bytes: usize) -> String {
    format!("{:.1}KB", bytes as f64 / 1024.0)
}

/// `7.2%` — this entry's share of the context window.
///
/// Same denominator the `fill` row prints (`ctx_max`), so a percentage here
/// and a percentage there mean the same thing. `—` when the ceiling is
/// unknown: an unmeasurable share is stated, never invented as 0%.
fn format_breakdown_share(tokens: usize, ctx_max: u32) -> String {
    if ctx_max == 0 {
        return "—".to_string();
    }
    format!("{:.1}%", (tokens as f64 / ctx_max as f64) * 100.0)
}

/// Table row plus a name-only row beneath it for one manifest list.
///
/// Every entry carries KB, share-of-window and (for a document) LOC, because a
/// bare name says nothing about what the window is paying for. The head states
/// the group's own totals in the same units, so the rows reconcile with it.
fn breakdown_group(
    label: &str,
    entries: &[BreakdownEntry],
    ctx_max: u32,
    unmeasured: &str,
    lines: &mut Vec<String>,
) {
    if entries.is_empty() {
        return;
    }
    let resolved = entries.iter().filter(|e| e.tokens.is_some()).count();
    let total_tokens: usize = entries.iter().filter_map(|e| e.tokens).sum();
    let total_bytes: usize = entries.iter().filter_map(|e| e.bytes).sum();
    let noun = if entries.len() == 1 {
        "entry"
    } else {
        "entries"
    };
    // `discard_skills` carries TOOL names in practice (measured on session
    // 2fbfb2f8: five tool names, all inert at `unregister_active_skill`), so
    // the row states how many entries actually resolve rather than calling
    // every one a skill.
    let head = if resolved == 0 {
        // The phrase is the CALLER's: a `discard_skills` name that matches no
        // skill and a retained document the probe could not weigh are both
        // "unmeasured", and only the skill case is a statement about skills.
        format!("{} {noun} · {unmeasured}", entries.len())
    } else if resolved == entries.len() {
        format!(
            "{} {noun} · {} · {}",
            entries.len(),
            format_breakdown_kb(total_bytes),
            format_breakdown_share(total_tokens, ctx_max),
        )
    } else {
        format!(
            "{} {noun} · {resolved} resolve · {} · {}",
            entries.len(),
            format_breakdown_kb(total_bytes),
            format_breakdown_share(total_tokens, ctx_max),
        )
    };
    lines.push(format!("| {label} | {head} |"));

    const MAX_NAMES: usize = 8;
    let mut detail = String::new();
    for (i, e) in entries.iter().take(MAX_NAMES).enumerate() {
        if i > 0 {
            detail.push_str(" · ");
        }
        // A backtick span is mandatory, not decoration: bare `editor.md` /
        // `context.rs` auto-link, because `.md` (Moldova) and `.rs` (Serbia)
        // are real ccTLDs. Measured live: eight `url` entities on one card
        // before the wrapper. Backticks, NOT `<code>`: the flow body escapes
        // the whole line before `format_inline` runs, so an HTML tag emitted
        // here would render as literal text — the markdown span is the only
        // form that survives that pipeline. The label is emitted RAW: the
        // renderer's own `escape_html` already covers it once.
        detail.push_str(&format!("`{}`", e.label));
        if let (Some(tokens), Some(bytes)) = (e.tokens, e.bytes) {
            detail.push_str(&format!(
                " {} · {}",
                format_breakdown_kb(bytes),
                format_breakdown_share(tokens, ctx_max),
            ));
        }
        if let Some(n) = e.lines {
            detail.push_str(&format!(" · {n} LOC"));
        }
    }
    if entries.len() > MAX_NAMES {
        detail.push_str(&format!(" · +{}", entries.len() - MAX_NAMES));
    }
    // An EMPTY first cell: these names belong to the row above, and the rich
    // plane renders such a row as the value alone rather than a bare
    // `<b></b>:` (see `render_key_value`).
    lines.push(format!("|  | {detail} |"));
}

/// The documents group (#846): what the retained `.md` set costs the window.
///
/// Sourced from the event's resolved entries rather than from the
/// `retained_docs` registry, because the card is emitted BEFORE registration
/// runs — see `CompactionBreakdown::documents`.
///
/// A refused path is printed even when nothing was accepted. The manifest is
/// model output, so "the model named a `/tmp` log and an unread path" and "the
/// model named nothing" are different states, and only one of them is fine.
fn breakdown_documents(
    documents: &[crate::brain::tools::retained_docs::DocEntry],
    refusals: &[String],
    ctx_max: u32,
    lines: &mut Vec<String>,
) {
    if documents.is_empty() && refusals.is_empty() {
        return;
    }
    if !documents.is_empty() {
        let entries: Vec<BreakdownEntry> = documents
            .iter()
            .map(|d| BreakdownEntry {
                label: d.path.display().to_string(),
                // A document the probe could not weigh carries NO token
                // figure, not a zero: `TooLarge` records `tokens: 0` as
                // "unknown", and printing it would render a 300 KB file as
                // costing nothing of the window.
                tokens: match d.status {
                    crate::brain::tools::retained_docs::DocStatus::Ok => Some(d.tokens),
                    _ => None,
                },
                bytes: d.bytes.map(|b| b as usize),
                lines: d.lines,
            })
            .collect();
        breakdown_group("docs", &entries, ctx_max, "none measurable", lines);
    }
    if refusals.is_empty() {
        return;
    }
    // The reasons are long (`not registered: <path> (not read in this
    // process)`), so the row states the count and the DISTINCT causes: a
    // per-path dump would triple the card's height to say one thing. Since
    // #952 the cause is the actual failed predicate — the longest being a
    // skill body (`a skill body — skills are retained by slug, not as
    // documents`) — and it is still the trailing parenthesised phrase, so the
    // extraction below is unchanged.
    let mut causes: Vec<&str> = Vec::new();
    for reason in refusals {
        let cause = reason
            .rsplit_once('(')
            .map_or(reason.as_str(), |(_, rest)| rest.trim_end_matches(')'));
        if !causes.contains(&cause) {
            causes.push(cause);
        }
    }
    let head = if documents.is_empty() {
        format!("0 of {} retained · {}", refusals.len(), causes.join(" · "))
    } else {
        format!("{} not retained · {}", refusals.len(), causes.join(" · "))
    };
    lines.push(format!("| refused | {head} |"));
}

/// The tools rows: the measured schema set, largest first.
///
/// Sourced from the event's per-tool measurements rather than the manifest's
/// `required_tools`, because those are two different sets: the manifest names
/// what the next turn *needs*, the event measures what the request *carries*.
/// The card describes the window's cost, so it prints the measured set and
/// orders it by cost — the row worth acting on leads.
fn breakdown_tools(tool_sizes: &[ToolSize], ctx_max: u32, lines: &mut Vec<String>) {
    let total_tokens: usize = tool_sizes.iter().map(|t| t.tokens).sum();
    let total_bytes: usize = tool_sizes.iter().map(|t| t.bytes).sum();
    lines.push(format!(
        "| tools | {} · {} · {} |",
        tool_sizes.len(),
        format_breakdown_kb(total_bytes),
        format_breakdown_share(total_tokens, ctx_max),
    ));
    // TOTAL ONLY (owner order 2026-11-15): a ranked list of up to six tool
    // names, then `+18`, answered nothing — the reader wants what the tool set
    // COSTS, not which schema outranks which. The per-tool measurements are
    // still carried on the event; only the rendering is gone.
}

/// How many parts the continuation document ARRIVED with (owner order
/// 2026-11-15).
///
/// The summariser writes against the numbered prompt in `service/context.rs`,
/// but this counts the DELIVERED string: a section the model omitted is simply
/// absent here, and any non-blank text before the first `## ` heading counts as
/// its own `preamble` part, so no bytes escape the accounting. Only the count
/// survives — the per-part rows were collapsed into the total.
fn summary_part_count(summary: &str) -> usize {
    let mut sections = 0usize;
    let mut preamble = false;
    for line in summary.lines() {
        if line.starts_with("## ") {
            sections += 1;
        } else if sections == 0 && !line.trim().is_empty() {
            preamble = true;
        }
    }
    sections + usize::from(preamble)
}

/// The card's label for a compaction that produced NO summary (#994).
///
/// Owner-visible wording: a cut summariser is not a short summary, and the card
/// says so in the same place it would otherwise print a parts count.
pub(crate) const TRUNCATED_SUMMARY_CARD_LABEL: &str = "no summary (truncated)";

/// The marker reference printed beside that label (#994).
///
/// Names the outcome/marker class the compaction persisted, so the reader can
/// match the card to the marker row in the window without a log hunt.
pub(crate) const TRUNCATED_SUMMARY_MARKER_REF: &str = "TruncatedSummary";

/// WHICH compaction ran, and the trade it made (owner order 2026-11-15).
///
/// The percentages above cannot be read without it. A `DeltaSinceMarker` pass
/// leaves the frozen segments standing and replaces only the tail, so
/// `65% → 67%` is a delta that failed to pay for the document it wrote — not a
/// consolidation that did nothing. Naming the scope is what makes `fill` mean
/// something, and `payoff` (`input ÷ document`) is the one number that says
/// whether the pass was worth running at all: below 1.0 it was net additive,
/// which is the #438 loop in a single figure.
fn breakdown_scope_row(scope: &str, input_tokens: usize, summary: &str) -> String {
    let tok = |n: usize| crate::utils::format_token_count(n.min(u32::MAX as usize) as u32);
    let doc_tokens = crate::brain::tokenizer::count_tokens(summary);
    // An unmeasured document prints `—` rather than a division by zero dressed
    // up as a ratio.
    let payoff = if doc_tokens == 0 {
        "—".to_string()
    } else {
        format!("{:.1}:1", input_tokens as f64 / doc_tokens as f64)
    };
    format!(
        "| scope | {} {} in · doc {} · {} payoff |",
        scope,
        tok(input_tokens),
        tok(doc_tokens),
        payoff,
    )
}

/// The continuation document's own TOTAL (#824 follow-up; narrowed 2026-11-15).
///
/// The summary is the largest single thing a compaction leaves in the window,
/// and the card described the whole window without ever naming it. The part
/// COUNT stays — it is the one fact the old per-part list carried, and `4 parts`
/// is cheaper than four rows that itemise sections the reader never acts on.
fn breakdown_summary(summary: &str, ctx_max: u32, truncated: bool, lines: &mut Vec<String>) {
    // #994: the outcome class, not a count. A cut document has no parts to
    // count — printing `0 parts` would be a measurement of nothing, and the old
    // shape printed a parts count for whatever fragment arrived, which is how a
    // truncated fragment came to look like a summary on this very card.
    if truncated {
        lines.push(format!(
            "| summary | {TRUNCATED_SUMMARY_CARD_LABEL} · marker {TRUNCATED_SUMMARY_MARKER_REF} |"
        ));
        return;
    }
    if summary.is_empty() {
        return;
    }
    let part_count = summary_part_count(summary);
    let total_tokens = crate::brain::tokenizer::count_tokens(summary);
    let noun = if part_count == 1 { "part" } else { "parts" };
    lines.push(format!(
        "| summary | {} · {} · {} {noun} |",
        format_breakdown_kb(summary.len()),
        format_breakdown_share(total_tokens, ctx_max),
        part_count,
    ));
}

/// The post-compaction breakdown card (#824): the headline, a labelled
/// section header, and one GFM table of what the compaction actually did.
///
/// The headline and the `**post-compaction context**` span sit ABOVE the table
/// and outside it — they are the card's title, not a metric, and the headline
/// is also what `is_compaction_card` matches to keep the card out of a
/// collapsed `<details>`, so it must stay the first line.
///
/// Rows are sourced from data that already exists — the event's token counts,
/// percentages, duration and per-tool schema measurements, plus the
/// continuation document's own `context-manifest` fence — so nothing here is
/// estimated. Each kept/dropped entry states its KB, its share of the window
/// and (for a document) its LOC, because a bare name does not say what the
/// window is paying for.
///
/// The `**post-compaction context**` header is emitted as a markdown span, the
/// same form the entry names use: the flow body escapes the whole line and
/// only then runs `format_inline`, so an HTML tag would render literally while
/// a span survives.
pub(crate) fn compaction_breakdown(b: &CompactionBreakdown<'_>) -> String {
    let tok = |n: usize| crate::utils::format_token_count(n.min(u32::MAX as usize) as u32);
    let mut lines: Vec<String> = Vec::with_capacity(12);
    lines.push(compacted_flow_line(
        b.before_pct,
        b.after_budget_pct,
        b.elapsed,
    ));
    lines.push("   **post-compaction context**".to_string());
    // The blank line is load-bearing, not decoration: a GFM table must begin
    // its own block, so the header row has to be separated from the span above
    // it by an empty line or the whole card degrades to pipe text.
    lines.push(String::new());
    lines.push("| metric | value |".to_string());
    lines.push("|---|---|".to_string());
    // #1208: BOTH rows are on the budget basis — the numerators every budget
    // gate reads (`budget_token_count` / `budget_usage_pct`, #1030). Rendering
    // the raw estimate here while the fill row printed a budget percentage is
    // what let one card report `98K → 100K (+1K)` above `69% → 50%` for a pass
    // that freed budget: two bases on one card, and a delta whose sign
    // contradicted the fill's. The raw pair stays on the event for diagnostics.
    lines.push(format!(
        "| tokens | {} → {}   ({}) |",
        tok(b.before_budget_tokens),
        tok(b.after_budget_tokens),
        format_breakdown_delta(b.before_budget_tokens, b.after_budget_tokens),
    ));
    lines.push(format!(
        "| fill | {:.0}% → {:.0}% of {} |",
        b.before_pct,
        b.after_budget_pct,
        tok(b.ctx_max as usize),
    ));
    lines.push(format!(
        "| took | {} |",
        format_breakdown_elapsed(b.elapsed)
    ));
    // #833 follow-up: WHICH compaction ran, what it read, what it wrote back.
    // The fill percentages above are ambiguous without it — a delta pass leaves
    // the frozen segments standing, so `65% → 67%` is a delta that failed to
    // pay for its own document, not a consolidation that did nothing.
    lines.push(breakdown_scope_row(b.scope, b.input_tokens, b.summary));

    // The continuation document's TOTAL only (#833 follow-up). The per-part
    // rows itemised sections the reader never acts on; the owner asked for the
    // total alone.
    breakdown_summary(b.summary, b.ctx_max, b.truncated, &mut lines);

    let manifest = crate::brain::agent::service::context::parse_context_manifest(b.summary);
    if let Some(m) = manifest.as_ref() {
        let skills = crate::brain::skills::load_all_skills();
        let kept = resolve_breakdown_entries(&m.active_skills, &skills);
        let dropped = resolve_breakdown_entries(&m.discard_skills, &skills);
        // ONE table on both planes — the #853 reversal, and why it is safe.
        // #853 banned tables here because a pipe table sent the card onto the
        // rich markdown plane and the rows arrived as `: : :` with the
        // separator gone. Both premises of that ban have since been retired:
        // (1) the `: : :` cells were FABRICATED placeholders, not a table
        // artefact — `BreakdownEntry::unresolved` printed `:` for a missing
        // count and `resolve_breakdown_entries` matches on the exact skill
        // name, so a phantom slug (`coding`, `bash`, `miidas`) printed one;
        // #856 removed that fabrication, and unresolved entries now state an
        // em dash instead of being charged to the footer. (2) The one
        // remaining rich-plane defect is a single branch in the renderer,
        // `render_key_value` emitting `<b></b>: value` for an empty first
        // cell, fixed there rather than worked around for ever by avoiding
        // tables. So the card is ONE GFM table, rendered on the rich plane as
        // `metric: value` rows — the header is dropped there by design,
        // because column 1 IS the label, and a `|  | names |` continuation
        // row renders as the value alone. A table narrow enough to fit a
        // phone (grid width <= NARROW_TABLE_WIDTH) is drawn as an aligned
        // `<pre>` grid instead, header and separator included; either way no
        // cell is ever fabricated.
        breakdown_group(
            "kept",
            &kept,
            b.ctx_max,
            "none resolve to a skill",
            &mut lines,
        );
        breakdown_group(
            "dropped",
            &dropped,
            b.ctx_max,
            "none resolve to a skill",
            &mut lines,
        );
    }

    // #846: the documents the window now carries, beside the skills it keeps.
    // Same columns as every other group — the card's whole claim is that a
    // name never appears without what it costs.
    breakdown_documents(b.documents, b.document_refusals, b.ctx_max, &mut lines);

    // The tools row stands even without a manifest: the schema cost is
    // measured at emit, and it is the row that says how much of the window the
    // tool set alone occupies. TOTAL ONLY — see `breakdown_tools`.
    breakdown_tools(b.tool_sizes, b.ctx_max, &mut lines);
    // #1025: the cache subline closes the card. It sits OUTSIDE the table on
    // purpose — it is an estimate of what the NEXT request re-reads, not a
    // measurement of this window, and a row among the measured rows would
    // borrow their authority.
    if let Some(hint) = b.cache_hint {
        lines.push(String::new());
        lines.push(hint.to_string());
    }
    lines.join("\n")
}

/// Terminal state of a turn, shown in the settled flow-block header (#480).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum FlowOutcome {
    Finished,
    Failed,
    TimedOut,
}

impl FlowOutcome {
    /// Icon and verb for the settled header, e.g. `("✅", "Finished")`.
    pub(crate) fn icon_verb(self) -> (&'static str, &'static str) {
        match self {
            FlowOutcome::Finished => ("✅", "Finished"),
            FlowOutcome::Failed => ("❌", "Failed"),
            FlowOutcome::TimedOut => ("⏱️", "Timed out"),
        }
    }
}

/// Alive sub-agent counts captured at settle (#1183): `working` counts
/// children mid-round (`Running`), `awaiting` counts children parked at a
/// round boundary whose output is ready to collect (`AwaitingInput`). The
/// settle card distinguishes the two because they need different things from
/// the user: working agents just need time, parked ones need a
/// `status`/`tell`/`cancel` decision.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct SubagentCounts {
    pub(crate) working: usize,
    pub(crate) awaiting: usize,
}

impl SubagentCounts {
    /// Total alive agents, working or parked.
    pub(crate) fn total(self) -> usize {
        self.working + self.awaiting
    }

    /// True when no alive agents belong to this session's settle.
    pub(crate) fn is_empty(self) -> bool {
        self.total() == 0
    }
}

/// The sub-agent share of the waiting verb (#1183): "N working agents",
/// "N agents awaiting collection", or the split form when both exist. Pure so
/// the header grammar is pinnable without live managers.
pub(crate) fn subagent_waiting_phrase(agents: SubagentCounts) -> String {
    let n = agents.total();
    let noun = if n == 1 { "agent" } else { "agents" };
    match (agents.working, agents.awaiting) {
        (working, 0) => format!("{working} working {noun}"),
        (0, awaiting) => format!("{awaiting} {noun} awaiting collection"),
        (working, awaiting) => {
            format!("{n} {noun} ({working} working, {awaiting} awaiting collection)")
        }
    }
}

/// Settled header icon+verb, overridden to a waiting state when the turn
/// finished with background work still alive (#1144, #1183). A settled card
/// that ends with detached shell tasks reads "✅ Finished" up top and "N tasks
/// running" in the footer — the exact split #1144 fixed — and #1183 extended
/// the same override to sub-agents, which live in a separate registry the
/// background-task count never read: a turn ending with two agents mid-work
/// still said "Finished". The verb folds both registries, e.g. "Waiting for
/// 1 background task + 2 working agents". The icon is a static ref; the verb
/// is an owned [`String`] because it carries the counts, so callers pass
/// `verb.as_str()` into [`FlowHeader::Settled`].
pub(crate) fn settled_icon_verb(
    bg_count: Option<usize>,
    agents: SubagentCounts,
    outcome: FlowOutcome,
) -> (&'static str, String) {
    if outcome == FlowOutcome::Finished {
        let bg = bg_count.unwrap_or(0);
        if bg > 0 || !agents.is_empty() {
            let mut parts: Vec<String> = Vec::new();
            if bg > 0 {
                parts.push(if bg == 1 {
                    "1 background task".to_string()
                } else {
                    format!("{bg} background tasks")
                });
            }
            if !agents.is_empty() {
                parts.push(subagent_waiting_phrase(agents));
            }
            return ("⏳", format!("Waiting for {}", parts.join(" + ")));
        }
    }
    let (icon, verb) = outcome.icon_verb();
    (icon, verb.to_string())
}

/// How the block header renders: live during a turn, or settled to a terminal
/// outcome at the end (#480). The shared [`flow_header_text`] turns this plus
/// the tool count into the header string every renderer wraps.
pub(crate) enum FlowHeader<'a> {
    /// Turn in progress; the payload is the elapsed duration. With a status
    /// message the header reads `⚙️ {status} • N tool calls • {duration}` (#509);
    /// with neither status nor duration it is the plain `N tool calls` /
    /// `Processing log`.
    Live(Option<&'a str>),
    /// Turn settled: `{icon} {verb} (N tool calls, {duration})`, dropping the
    /// `N tool calls` clause when no tools ran.
    Settled {
        icon: &'a str,
        verb: &'a str,
        duration: &'a str,
    },
}

/// Proactive freeze thresholds — kept in sync with [`refresh_flow_html`] and
/// [`refresh_flow_rich_details`].
const HTML_FLOW_CHAR_FREEZE: usize = 4000;
const RICH_FLOW_CHAR_FREEZE: usize = 30000;

/// Whether the processing-log tool roll should render expanded on this edit
/// (#1021). Quiet mode and settled turns keep the legacy collapsed primitive.
fn tool_roll_wants_expanded(header: &FlowHeader, quiet_mode: bool) -> bool {
    !quiet_mode && matches!(header, FlowHeader::Live(_))
}

fn blockquote_expandable_tag(expanded: bool) -> &'static str {
    if expanded {
        "<blockquote expandable open>"
    } else {
        "<blockquote expandable>"
    }
}

fn details_opener_tag(expanded: bool) -> &'static str {
    if expanded {
        "<details open>"
    } else {
        "<details>"
    }
}

/// Classic HTML tool-roll block only — plan-chrome expandables are untouched.
fn format_tool_roll_classic_block(roll_open: bool, summary_hdr: &str, body: &str) -> String {
    format!(
        "{}<b>{summary_hdr}</b>\n\n{body}</blockquote>",
        blockquote_expandable_tag(roll_open)
    )
}

/// Inline-markup dialect for the header: the classic/rich-details HTML paths
/// want `<b>`/`<i>`, the rich-markdown path wants `**`/`_`. Kept here so the
/// bold/italic emphasis is applied inside the shared builder and the three
/// renderers can never disagree on where the emphasis falls.
#[derive(Clone, Copy)]
pub(crate) enum HeaderMarkup {
    Html,
    Markdown,
}

impl HeaderMarkup {
    pub(crate) fn bold(self, s: &str) -> String {
        match self {
            HeaderMarkup::Html => format!("<b>{s}</b>"),
            HeaderMarkup::Markdown => format!("**{s}**"),
        }
    }

    pub(crate) fn italic(self, s: &str) -> String {
        match self {
            HeaderMarkup::Html => format!("<i>{s}</i>"),
            HeaderMarkup::Markdown => format!("_{s}_"),
        }
    }
}

/// Strip leading tool status glyphs (running pick `⛏`/`⚙️`, completed check `✅`/`✓`/`✔`,
/// or failed cross `❌`/`✗`/`✖` and variation selectors) and any following whitespace
/// from a status message, so live headers/footers do not render bare tool completion
/// icons or double tools on unsettled turns. Text starting with genuine status icons
/// like `⏳` (compaction) is preserved.
pub(crate) fn strip_leading_tool_status_icons(s: &str) -> &str {
    s.trim_start_matches([
        '⛏', '⚙', '✅', '❌', '✓', '✔', '✗', '✖', '\u{fe0f}', '\u{fe0e}',
    ])
    .trim_start()
}

/// Strip a leading running-gear (`⚙️`, base `⚙` plus its optional variation
/// selector) and any following whitespace from a status message, so the live
/// header's own gear is never doubled when the status is the bare-tool fallback
/// (#509 follow-up). Text that does not start with a gear is returned unchanged.
fn strip_leading_gear(s: &str) -> &str {
    strip_leading_tool_status_icons(s)
}

/// True when `s` starts with an icon glyph (emoji / symbol / dingbat) rather
/// than a word character. The standing `⚙️` chrome prefix is dropped before
/// such text — the gear never fronts another icon (#29 fix round, owner
/// directive). Detection is deliberately simple: a non-ASCII first char that
/// is not alphanumeric reads as an icon — covers ⏳ ✅ ❌ ⚙ ⏱ ❕ and friends
/// while Latin, Cyrillic, and CJK text keeps the gear.
pub(crate) fn starts_with_icon(s: &str) -> bool {
    match s.chars().next() {
        Some(c) => !c.is_ascii() && !c.is_alphanumeric(),
        None => false,
    }
}

/// Strip a leading self-echo from a notify body's first line: a sender (or a
/// hand-typed probe) that pastes its own "📨 notify from …:" header into the
/// payload would otherwise render the phrase twice — the envelope already
/// carries the label (Alexey 2026-09-05, r4 smoke duplication). Strips the
/// header-shaped prefix up to the first ':'; a matching line with no ':' is
/// left alone (can't tell header from prose).
///
/// Moved here from `resume` (#554) so the envelope shape has ONE home shared
/// by its two consumers — `build_notify_roll_line` and `queued_preview`.
/// `flow` is the lower-level module; importing a text predicate out of
/// `resume` would invert the layering.
pub(crate) fn strip_leading_notify_echo(first: &str) -> &str {
    let Some(rest) = first.strip_prefix("📨 notify from") else {
        return first;
    };
    match rest.find(':') {
        Some(idx) => rest[idx + 1..].trim_start(),
        None => first,
    }
}

/// #554: cap for the flow roll's queued-push preview (chars, not bytes).
pub(crate) const QUEUED_PREVIEW_MAX: usize = 30;

/// Whether a queued push also earns the `📥 in: <tag> "<preview>"` line.
///
/// #811: a background-task completion is announced by its OWN ack line
/// (`✅ label 🕒 2m 5s`, folded into the card), so echoing the same event again
/// under a 30-character truncation — `📥 in: task "🔧 background task
/// finished: gh…"` — was the line the owner called redundant and uninformative.
/// Every other origin keeps it: for a user follow-up or a cross-session notify
/// the tag IS the news.
///
/// ONE home (#812): the two call sites (`progress.rs` live turn, `resume.rs`
/// resumed turn) each carried their own copy of this predicate inline, where
/// no test could reach it.
pub(crate) fn echoes_as_system_line(origin: &crate::brain::agent::PushOrigin) -> bool {
    *origin != crate::brain::agent::PushOrigin::BackgroundTask
}

/// The first readable line of a queued push, for the flow roll's
/// `📥 in: <tag> "<preview>"` line.
///
/// #811: this preview is NOT rendered for a `BackgroundTask` push — that
/// origin carries its own ack line (`✅ label 🕒 2m 5s`), and previewing the
/// producer's display text under it produced `📥 in: task "✅ grep…"`, the
/// same fact twice in 30 characters. The call sites gate on the origin, not
/// here, so this function stays a pure shaper.
///
/// A cross-session `session_notify` prepends a machine transport envelope —
/// `📨 notify from <short-id>:\n<message>` (built at `subagent/notify.rs:266`)
/// — and quoting that line tells the user nothing while printing a raw
/// session-uuid prefix on an owner-facing surface, which the standing naming
/// law forbids. So the envelope is skipped for that ONE origin, which is the
/// only arm that produces it; the skip is gated on the origin and never on
/// text shape alone. The body's first non-empty line is then previewed.
///
/// Char-safe: the two inline copies this replaces tested `len()` in BYTES but
/// sliced at char index [`QUEUED_PREVIEW_MAX`], so a 30-char Cyrillic preview
/// (60 bytes) took the truncation arm, found nothing at the mixed index, and
/// emitted the string UNCHANGED with `…` appended. `truncate_chars` counts
/// characters, so the cut lands correctly in every script.
pub(crate) fn queued_preview(text: &str, origin: &crate::brain::agent::PushOrigin) -> String {
    let mut lines = text.lines().map(str::trim).filter(|l| !l.is_empty());
    let first = lines.next().unwrap_or("");
    let first = match origin {
        crate::brain::agent::PushOrigin::SessionNotify => {
            let stripped = strip_leading_notify_echo(first);
            if stripped.is_empty() {
                // The envelope's header line carries no payload — the body is
                // the next readable line.
                lines.next().unwrap_or("")
            } else {
                stripped
            }
        }
        _ => first,
    };
    if first.chars().count() > QUEUED_PREVIEW_MAX {
        format!(
            "{}…",
            crate::utils::string::truncate_chars(first, QUEUED_PREVIEW_MAX)
        )
    } else {
        first.to_string()
    }
}

/// Build the fully-styled header shared by all three renderers so the classic
/// HTML, rich-details, and rich-markdown headers can never drift (#480, #509).
/// The live header leads with the status message (bold), then the tool-call
/// count, then the duration (both italic), `•`-separated: `⚙️ status • count •
/// duration`. `status_msg` is the activity preview the renderer already escapes
/// for its own dialect; the `Live` payload carries the duration. The
/// plain-count (nothing running yet) and settled headers stay fully bold.
pub(crate) fn flow_header_text(
    tool_count: usize,
    header: &FlowHeader,
    status_msg: Option<&str>,
    markup: HeaderMarkup,
) -> String {
    let base = if tool_count > 0 {
        format!("{tool_count} tool calls")
    } else {
        "Processing log".to_string()
    };
    match header {
        FlowHeader::Live(duration) => {
            // No status message and no elapsed duration → the just-started case:
            // the plain bold count / "Processing log", no gear (#509).
            if status_msg.is_none() && duration.is_none() {
                return markup.bold(&base);
            }
            // Ordered live header: status message FIRST (bold), then the count,
            // then the duration (both italic), all `•`-separated (#509).
            let mut segs: Vec<String> = Vec::new();
            let mut icon_led = false;
            if let Some(status) = status_msg {
                // The header already prints one live gear; strip a leading
                // running-gear from the status message so the bare-tool fallback
                // ("⚙️ bash …") does not render a double gear (#509 follow-up).
                // Settled ✅/❌ tool icons are left alone: they read as the tool's
                // own outcome, not a duplicate of the header gear.
                let status = strip_leading_gear(status);
                icon_led = starts_with_icon(status);
                segs.push(markup.bold(status));
            }
            segs.push(markup.italic(&base));
            if let Some(dur) = duration {
                segs.push(markup.italic(dur));
            }
            // The standing icon is dropped when the status already leads with
            // an icon (#29 fix round, owner directive) — the pinned
            // `⏳ Compacting context…` header and icon-led tool activity render
            // bare, never `⛏ ⏳ …`.
            if icon_led {
                segs.join(" • ")
            } else {
                format!("⛏️ {}", segs.join(" • "))
            }
        }
        FlowHeader::Settled {
            icon,
            verb,
            duration,
        } => {
            let text = if tool_count > 0 {
                format!("{icon} {verb} ({tool_count} tool calls, {duration})")
            } else {
                format!("{icon} {verb} ({duration})")
            };
            markup.bold(&text)
        }
    }
}

/// Status glyph for a tool call: running, succeeded, or failed.
#[allow(dead_code)]
pub(crate) fn tool_status_icon(completed: Option<bool>) -> &'static str {
    match completed {
        None => "⛏",
        Some(true) => "✅",
        Some(false) => "❌",
    }
}

/// Tool functional class for class-only icon representation in the tool roll.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ToolClass {
    FileRead,
    FileEdit,
    Search,
    Shell,
    /// A sandboxed program (`run_code`) rather than a shell command: it runs a
    /// Python subset that calls our own tools, so reusing `Shell`'s 💻 would
    /// conflate two different kinds of work on the same roll.
    Code,
    Plan,
    Comms,
    Config,
    Brain,
    Web,
    Cron,
    Agent,
    Suggest,
    Other,
}

impl ToolClass {
    pub(crate) fn from_tool_name(name: &str) -> Self {
        match name {
            "read_file" | "read_opencrabs_file" => ToolClass::FileRead,
            "write_file"
            | "edit_file"
            | "hashline_edit"
            | "write_opencrabs_file"
            | "notebook_edit" => ToolClass::FileEdit,
            "grep" | "glob" | "ls" | "grep_docs" => ToolClass::Search,
            "index_search" | "memory_search" | "session_search" | "channel_search"
            | "load_brain_file" | "feedback_record" | "feedback_analyze" | "self_improve" => {
                ToolClass::Brain
            }
            "web_search" | "exa_search" | "brave_search" | "http_request" | "web_scrape"
            | "browser_navigate" | "browser_click" | "browser_type" | "browser_eval"
            | "browser_content" | "browser_screenshot" | "browser_wait" | "browser_find"
            | "browser_close" | "pg_query" | "n8n_api" => ToolClass::Web,
            "bash" => ToolClass::Shell,
            "run_code" => ToolClass::Code,
            "plan" | "goal_manage" | "session_context" | "tasks_list" => ToolClass::Plan,
            "session_notify" | "telegram_send" | "a2a_send" | "discord_send" | "slack_send"
            | "whatsapp_send" | "tg_send_message" | "tg_send_to_phone" => ToolClass::Comms,
            "config_manager" | "tool_manage" | "tool_search" | "profile_list" | "slash_command" => {
                ToolClass::Config
            }
            "cron_manage" => ToolClass::Cron,
            "spawn_agent" | "tell" | "cancel" | "status" => ToolClass::Agent,
            "suggest_options" => ToolClass::Suggest,
            _ => ToolClass::Other,
        }
    }

    /// Single class icon representing the tool when successful / running.
    pub(crate) fn class_icon(self) -> &'static str {
        match self {
            ToolClass::FileRead => "📄",
            ToolClass::FileEdit => "📝",
            ToolClass::Search => "🔍",
            ToolClass::Shell => "💻",
            ToolClass::Code => "🧩",
            ToolClass::Plan => "📋",
            ToolClass::Comms => "✉️",
            ToolClass::Config => "⚙️",
            ToolClass::Brain => "🧠",
            ToolClass::Web => "🌐",
            ToolClass::Cron => "⏰",
            ToolClass::Agent => "🤖",
            ToolClass::Suggest => "💡",
            ToolClass::Other => "⛏️",
        }
    }
}

/// Resolved icon for a tool entry: class icon on running/success, cross on failure.
pub(crate) fn tool_entry_icon(tool_name: &str, completed: Option<bool>) -> &'static str {
    match completed {
        Some(false) => "❌",
        _ => ToolClass::from_tool_name(tool_name).class_icon(),
    }
}

/// #808 cue 2, clearing side: drop the marker from every row whose run is no
/// longer live.
///
/// Liveness, not notification. A finished run normally pushes a completion a
/// push-driven clear could hook, but a run that ends while the daemon is down
/// folds no push at all — its marker would outlive the run forever. Asking
/// the manager which ids are live settles both cases with one rule, and a run
/// that vanished without a word is simply not live.
///
/// Returns how many rows it cleared, so a tick can skip a re-render when
/// nothing changed.
pub(crate) fn prune_handed_over(s: &mut StreamingState, live: &[String]) -> usize {
    let mut cleared = 0;
    for tool in s.tool_msgs.iter_mut() {
        if let Some(id) = &tool.handed_over
            && !live.iter().any(|l| l == id)
        {
            tool.handed_over = None;
            tool.dirty = true;
            cleared += 1;
        }
    }
    cleared
}

/// Resolve the open processing-log flow (tool calls + intermediate text, in
/// order) into renderable lines.
pub(crate) fn flow_lines(s: &StreamingState) -> Vec<FlowLine> {
    let mut lines: Vec<FlowLine> = s
        .flow_entries
        .iter()
        .filter_map(|entry| match entry {
            FlowEntry::Tool(idx) => s.tool_msgs.get(*idx).map(|t| {
                // #811: the detach is an ICON SWAP, not a suffix. `⏏️ <label>`
                // while the run is out of the turn; the class icon returns when
                // the liveness prune clears the flag. No second marker, no
                // sentence — the owner reads one icon per row.
                let (label, context) =
                    clean_tool_entry(&t.name, t.completed, &t.context, t.handed_over.is_some());
                FlowLine::Tool {
                    label,
                    context,
                    raw_context: t.raw_context.clone(),
                }
            }),
            FlowEntry::Text(text) => Some(FlowLine::Text(text.clone())),
            FlowEntry::System(text) => Some(FlowLine::System(text.clone())),
        })
        .collect();
    // #877: a mirrored external task is counted by the footer but owns no tool
    // row — it is a shadow with no run id, so there is no row for the icon to
    // swap on. One `⏏️ <label>` line per live mirror is the row the count
    // points at. `System` on purpose: it is harness chrome about work outside
    // the turn, not a tool call, so it must not inflate the `N ⛏️` count or
    // become the collapsed header's activity preview (#444).
    for label in &s.mirror_tasks {
        lines.push(FlowLine::System(format!("\u{23cf}\u{fe0f} {label}")));
    }
    lines
}

/// Resolve the flow into final Telegram HTML. Live turn → the plain live
/// header; a settled turn → the terminal outcome header with wall-clock
/// duration from turn start (#480).
pub(crate) fn render_flow(s: &StreamingState) -> String {
    let narration_cap = narration_cap_for(s.is_cli);
    let elapsed = s.turn_started_at.elapsed().as_secs();
    let lines = flow_lines(s);
    let (_, tool_count) = flow_body_entries(&lines, narration_cap);
    let telem = super::flow_chrome::TelemetryMetrics {
        tool_count,
        elapsed_secs: elapsed,
        detached_tasks: s.bg_count.unwrap_or(0),
        subagents: s.subagent_counts.total(),
        queued_messages: s.queued_count,
    };
    match s.flow_outcome {
        Some(outcome) => {
            let (icon, verb) = settled_icon_verb(s.bg_count, s.subagent_counts, outcome);
            let duration = humanize_duration(elapsed);
            render_flow_html_chrome_pref(
                &lines,
                &FlowHeader::Settled {
                    icon,
                    verb: verb.as_str(),
                    duration: &duration,
                },
                None,
                &s.sections,
                narration_cap,
                elapsed,
                false, // settled renders drop the activity segment regardless
                Some(&telem),
                s.quiet_mode,
            )
        }
        None => render_flow_html_chrome_pref(
            &lines,
            &FlowHeader::Live(s.flow_status.as_deref()),
            s.header_preview.as_deref(),
            &s.sections,
            narration_cap,
            elapsed,
            s.compacting,
            Some(&telem),
            s.quiet_mode,
        ),
    }
}

/// Resolve the flow into the rich-API details HTML (#420 path A), with the same
/// live/settled header split as [`render_flow`].
pub(crate) fn render_flow_details_state(s: &StreamingState) -> String {
    let narration_cap = narration_cap_for(s.is_cli);
    let elapsed = s.turn_started_at.elapsed().as_secs();
    let lines = flow_lines(s);
    let (_, tool_count) = flow_body_entries(&lines, narration_cap);
    let telem = super::flow_chrome::TelemetryMetrics {
        tool_count,
        elapsed_secs: elapsed,
        detached_tasks: s.bg_count.unwrap_or(0),
        subagents: s.subagent_counts.total(),
        queued_messages: s.queued_count,
    };
    match s.flow_outcome {
        Some(outcome) => {
            let (icon, verb) = settled_icon_verb(s.bg_count, s.subagent_counts, outcome);
            let duration = humanize_duration(elapsed);
            render_flow_details_chrome_pref(
                &lines,
                &FlowHeader::Settled {
                    icon,
                    verb: verb.as_str(),
                    duration: &duration,
                },
                None,
                &s.sections,
                narration_cap,
                elapsed,
                false, // settled renders drop the activity segment regardless
                Some(&telem),
                s.quiet_mode,
            )
        }
        None => render_flow_details_chrome_pref(
            &lines,
            &FlowHeader::Live(s.flow_status.as_deref()),
            s.header_preview.as_deref(),
            &s.sections,
            narration_cap,
            elapsed,
            s.compacting,
            Some(&telem),
            s.quiet_mode,
        ),
    }
}

/// Re-render the open processing-log flow and edit its message in place. Used
/// after appending an entry and after a tool status flip (⚙️ → ✅/❌). A no-op
/// edit ("message is not modified") and transient errors are ignored: the
/// message already shows the correct content and the next tick retries.
/// Edits ride the surface the block was opened on: rich details (#420 path
/// A) with classic-HTML fallback, or the classic HTML path directly.
pub(crate) async fn refresh_flow(
    bot: &Bot,
    chat: ChatId,
    streaming: &Arc<std::sync::Mutex<StreamingState>>,
    class: super::governor::EditClass,
) {
    let (mid, rich) = {
        let s = streaming.lock().unwrap_or_else(|e| e.into_inner());
        match s.open_group_msg_id {
            Some(mid) => (mid, s.flow_rich),
            None => return,
        }
    };
    if rich {
        refresh_flow_rich_details(bot, chat, mid, streaming, class).await;
    } else {
        refresh_flow_html(bot, chat, mid, streaming, class).await;
    }
}

/// How many consecutive transport failures a rich block absorbs before giving
/// up and downgrading to HTML (#1323).
///
/// The edit loop ticks about every 1.5s, so this is a couple of seconds of
/// unreachability. Long enough to ride out the socket-exhaustion blips that
/// produced the measured downgrades, short enough that a genuinely dead
/// endpoint still delivers something promptly.
pub(crate) const MAX_RICH_TRANSPORT_RETRIES: u8 = 3;

/// How a failed rich-details edit should be recovered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RichEditError {
    /// Telegram reports the content is unchanged — nothing to do.
    NotModified,
    /// A 429 rate limit — skip and retry rich next tick (never fall back to
    /// HTML, whose smaller limit would split the block; #580).
    RateLimited,
    /// The request never reached Telegram: a dropped connection, a socket the
    /// OS would not allocate, DNS failing. Temporary, like a 429, and for the
    /// same reason must not fall back — but bounded, so an endpoint that is
    /// genuinely unreachable still ends up delivering something (#1323).
    Transport,
    /// Any other failure — fall back to the HTML edit path.
    Fallback,
}

/// Classify a rich-edit error string into a recovery action. Kept pure so the
/// rate-limit-vs-fallback decision is unit-testable without a live Bot API.
pub(crate) fn classify_rich_edit_error(msg: &str) -> RichEditError {
    if msg.contains("message is not modified") {
        RichEditError::NotModified
    } else if msg.contains("429") || msg.contains("Too Many Requests") {
        RichEditError::RateLimited
    } else if is_transport_failure(msg) {
        RichEditError::Transport
    } else {
        RichEditError::Fallback
    }
}

/// Whether a failure happened below HTTP: the request never reached Telegram,
/// so no response exists and the content was never judged.
///
/// `reqwest` raises "error sending request for url (…)" for the whole class,
/// which is why that phrase carries the decision. The others are the shapes
/// seen when a connection is established and then lost mid-flight.
///
/// This is deliberately a small allowlist rather than "anything not
/// recognised". A malformed-content error is a permanent property of the
/// message and must keep falling back to HTML; treating the unknown as
/// transient would turn every real content bug into a retry loop.
pub(crate) fn is_transport_failure(msg: &str) -> bool {
    let m = msg.to_ascii_lowercase();
    m.contains("error sending request")
        || m.contains("connection closed")
        || m.contains("connection reset")
        || m.contains("connection refused")
        || m.contains("broken pipe")
        || m.contains("dns error")
        || m.contains("operation timed out")
}

/// Rich-details edit path (#420 path A). 32K char limit, 30K freeze
/// threshold. A not-modified response is a no-op; a 429 is retried on the rich
/// path next tick; any other failure falls back to the classic HTML edit so the
/// block never silently stops updating.
///
/// G2 flood governor (#1211): `class` places this edit on the priority drop
/// ladder. Chrome classes are dropped (counted, self-healing on the next
/// full-state render) when the per-forum edit bucket is empty; the `Final`
/// class queues the payload latest-wins instead of dropping it, and the
/// governor's drainer lands it on refill.
pub(crate) async fn refresh_flow_rich_details(
    bot: &Bot,
    chat: ChatId,
    mid: MessageId,
    streaming: &Arc<std::sync::Mutex<StreamingState>>,
    class: super::governor::EditClass,
) {
    let details = {
        let s = streaming.lock().unwrap_or_else(|e| e.into_inner());
        render_flow_details_state(&s)
    };
    if details.is_empty() {
        return;
    }
    if details.chars().count() > 30000 {
        freeze_flow_block_and_strip_kb(bot, chat, streaming, mid, "rich size limit reached").await;
        return;
    }
    if !super::governor::edit_admission(
        bot,
        chat,
        mid,
        class,
        super::governor::EditPayload::rich_html(details.clone()),
    )
    .await
    {
        return;
    }
    match super::rich::api::edit_rich_html(
        bot.api_url().as_str(),
        bot.token(),
        chat.0,
        mid.0,
        &details,
        None,
        "turn",
        "-",
        class,
    )
    .await
    {
        // The plan Approve/Discard keyboard now rides the persistent plan card,
        // not the flow block (#580), so the flow block carries no reply_markup.
        Ok(_) => {
            // The block is reachable again; forget the transport streak so a
            // later blip gets its own full budget.
            streaming
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .rich_transport_failures = 0;
        }
        Err(e) => match classify_rich_edit_error(&e.to_string()) {
            RichEditError::NotModified => {}
            // A transient 429 must NOT fall back to HTML. The rich API holds 32K
            // chars; the HTML path caps at 4096, so a large block that fits rich
            // gets frozen and split into a second message on the smaller HTML
            // limit — that is what split a long plan-execution block into "…23
            // tool calls" + a separate "Finished" block (#580). Skip this tick
            // instead: the ~1.5s edit loop retries the rich edit, and once the
            // rate limit clears the block updates whole, never splitting.
            RichEditError::RateLimited => {
                tracing::warn!(
                    "Telegram: rich details edit rate-limited for mid={:?} — skipping this tick, \
                     will retry rich (not HTML, to avoid a size-split)",
                    mid
                );
            }
            // The request never reached Telegram, so the content was never
            // judged: nothing about the message is known to be wrong. Treat it
            // like a 429 and retry rich on the next tick, because downgrading
            // a block permanently over a briefly unavailable socket is the
            // same bad trade #580 rejected for rate limits. Bounded, so an
            // endpoint that is genuinely unreachable still delivers through
            // HTML rather than retrying forever.
            RichEditError::Transport => {
                let streak = {
                    let mut s = streaming.lock().unwrap_or_else(|e| e.into_inner());
                    s.rich_transport_failures = s.rich_transport_failures.saturating_add(1);
                    s.rich_transport_failures
                };
                if streak <= MAX_RICH_TRANSPORT_RETRIES {
                    tracing::warn!(
                        "Telegram: rich details edit hit a transport failure for mid={:?}                          (attempt {}/{}) — retrying rich next tick, not downgrading",
                        mid,
                        streak,
                        MAX_RICH_TRANSPORT_RETRIES
                    );
                } else {
                    tracing::warn!(
                        "Telegram: rich details edit transport failures exhausted for mid={:?}                          after {} attempts — falling back to HTML",
                        mid,
                        MAX_RICH_TRANSPORT_RETRIES
                    );
                    refresh_flow_html(bot, chat, mid, streaming, class).await;
                }
            }
            // Non-rate-limit errors (malformed content, etc.) fall back to HTML,
            // which is the right recovery there.
            RichEditError::Fallback => {
                tracing::warn!(
                    "Telegram: rich details edit failed for mid={:?}: {} — falling back to HTML",
                    mid,
                    e
                );
                refresh_flow_html(bot, chat, mid, streaming, class).await;
            }
        },
    }
}

/// HTML edit path for the processing-log flow. 4096-char limit.
///
/// G2 flood governor (#1211): same ladder contract as the rich path above —
/// `class` decides whether an empty per-forum edit bucket drops (chrome,
/// self-healing) or queues (finals, latest-wins).
pub(crate) async fn refresh_flow_html(
    bot: &Bot,
    chat: ChatId,
    mid: MessageId,
    streaming: &Arc<std::sync::Mutex<StreamingState>>,
    class: super::governor::EditClass,
) {
    let html = {
        let s = streaming.lock().unwrap_or_else(|e| e.into_inner());
        render_flow(&s)
    };
    if html.is_empty() {
        return;
    }
    // Proactive freeze: past Telegram's 4096-char edit limit the edit can
    // only fail. Keep the message as last rendered and start a new block.
    if html.chars().count() > 4000 {
        freeze_flow_block_and_strip_kb(bot, chat, streaming, mid, "size limit reached").await;
        return;
    }
    // The plan Approve/Discard keyboard now rides the persistent plan card, not
    // the flow block (#580), so no reply_markup is attached here.
    if !super::governor::edit_admission(
        bot,
        chat,
        mid,
        class,
        super::governor::EditPayload::classic_html(html.clone()),
    )
    .await
    {
        return;
    }
    let req = bot
        .edit_message_text(chat, mid, html)
        .parse_mode(ParseMode::Html);
    match req.await {
        Ok(_) => {}
        // Transient rate limit: wait it out and retry once with fresh
        // content. Deleting here used to wipe a fully rendered report off
        // the screen over a 9-second throttle (#356).
        Err(teloxide::RequestError::RetryAfter(secs)) => {
            let outcome = super::rate_limit::wait_out(
                "refresh_flow",
                secs.duration(),
                &format!(" for mid={mid:?}, then retrying"),
                Some(chat.0),
            )
            .await;
            if matches!(outcome, super::rate_limit::WaitOutcome::Deferred) {
                return;
            }
            let retry_html = {
                let s = streaming.lock().unwrap_or_else(|e| e.into_inner());
                if s.open_group_msg_id != Some(mid) {
                    return; // block closed/replaced while waiting
                }
                render_flow(&s)
            };
            if let Err(e) = bot
                .edit_message_text(chat, mid, retry_html)
                .parse_mode(ParseMode::Html)
                .await
            {
                tracing::warn!(
                    "Telegram: refresh_flow retry failed for mid={:?}: {} — keeping message, next tick retries",
                    mid,
                    e
                );
            }
        }
        Err(e) => {
            let msg = e.to_string();
            if msg.contains("message is not modified") {
                // Content already correct — nothing to do.
            } else if msg.contains("MESSAGE_TOO_LONG") {
                freeze_flow_block_and_strip_kb(bot, chat, streaming, mid, "MESSAGE_TOO_LONG").await;
            } else if msg.contains("message to edit not found") {
                // Genuinely gone (deleted externally) — forget the id.
                tracing::warn!(
                    "Telegram: refresh_flow target mid={:?} no longer exists — starting a new block",
                    mid
                );
                let mut s = streaming.lock().unwrap_or_else(|e| e.into_inner());
                if s.open_group_msg_id == Some(mid) {
                    s.open_group_msg_id = None;
                    s.flow_entries.clear();
                }
            } else {
                // Parse error or anything else: NEVER delete displayed
                // content over a failed update — the message still shows the
                // last successful render and the next tick retries (#356).
                tracing::warn!(
                    "Telegram: refresh_flow edit failed for mid={:?}: {} — keeping message",
                    mid,
                    e
                );
            }
        }
    }
}

/// A mid-turn user follow-up landed (queued-message injection). Since #475 the
/// open processing-log block is NOT closed or frozen and its entries are NOT
/// dropped: the block stays open with its content visible above the follow-up,
/// and only the response placeholder is marked for re-post. #451's restick then
/// relocates the SAME block below the newest message on the next tool round, so
/// the chat keeps flowing bottom-down with one block per turn (#404, #475).
pub(crate) fn detach_flow_for_followup(streaming: &Arc<std::sync::Mutex<StreamingState>>) {
    // The block is NOT closed here (#475). The original #404 freeze existed
    // to make the next round appear below the user's follow-up, but in a
    // busy group every incoming message froze the block and shredded one
    // turn into a dozen fragments. #451's restick achieves the ordering the
    // freeze was for — the SAME block relocates below the newest message on
    // the next round — so grouping survives: one block per turn, always at
    // the bottom. Only the response placeholder re-posts.
    let mut s = streaming.lock().unwrap_or_else(|e| e.into_inner());
    if s.open_group_msg_id.is_some() {
        tracing::info!(
            "Telegram: mid-turn follow-up — flow block stays open; restick moves it \
             below on the next round (#475)"
        );
    }
    if s.msg_id.is_some() {
        s.recreate = true;
    }
}

pub(crate) fn freeze_flow_block(
    streaming: &Arc<std::sync::Mutex<StreamingState>>,
    mid: MessageId,
    reason: &str,
) {
    tracing::info!(
        "Telegram: freezing processing-log block mid={:?} ({reason}) — content stays visible, next entries start a new block",
        mid
    );
    let mut s = streaming.lock().unwrap_or_else(|e| e.into_inner());
    if s.open_group_msg_id == Some(mid) {
        s.open_group_msg_id = None;
        s.flow_entries.clear();
    }
}

/// Freeze the current flow block AND strip any plan keyboard from the sealed
/// prior message, so only the next live flow message can own Approve/Discard
/// (ADR 0005 Decision 6). [`freeze_flow_block`] is sync with no bot handle, so
/// the keyboard strip lives here where `bot`/`chat` are in scope. No-op strip
/// when the message never carried a plan keyboard (the common non-plan freeze).
async fn freeze_flow_block_and_strip_kb(
    bot: &Bot,
    chat: ChatId,
    streaming: &Arc<std::sync::Mutex<StreamingState>>,
    mid: MessageId,
    reason: &str,
) {
    let had_kb = {
        let s = streaming.lock().unwrap_or_else(|e| e.into_inner());
        s.sections.plan_kb != super::flow_chrome::PlanKb::None
            || s.applied_plan_kb != super::flow_chrome::PlanKb::None
    };
    freeze_flow_block(streaming, mid, reason);
    if had_kb {
        // Omitting reply_markup clears the inline keyboard on the sealed message.
        if let Err(e) = bot.edit_message_reply_markup(chat, mid).await {
            tracing::debug!("Failed to strip plan keyboard from frozen flow {mid}: {e}");
        }
        let mut s = streaming.lock().unwrap_or_else(|e| e.into_inner());
        s.applied_plan_kb = super::flow_chrome::PlanKb::None;
    }
}

/// Send the open processing-log message for the first time and record its id.
/// A newly landed message re-posts the streaming placeholder next tick so the
/// response stays at the bottom (the only flow-driven recreate; subsequent
/// entries merely edit this message in place — #299).
/// When `rich_messages` is enabled, sends via the rich API (32K limit) with
/// HTML fallback (#393).
pub(crate) async fn open_flow(
    bot: &Bot,
    chat: ChatId,
    thread_id: Option<teloxide::types::ThreadId>,
    streaming: &Arc<std::sync::Mutex<StreamingState>>,
) {
    // Already open: edit in place, never post a second block.
    //
    // This function's contract is "send the open processing-log message for
    // the FIRST time", and nothing enforced it. append_tool_group guarded at
    // its call site, but the chrome tick calls open_flow directly on every
    // activity update, so a long turn posted a new block per tick. Once plan
    // title, prose and checklist moved to the card, the only content left was
    // the elapsed time, so the chat filled with timer-only bubbles seconds
    // apart. Guarding here covers every caller instead of relying on each one
    // to remember.
    let already_open = {
        let s = streaming.lock().unwrap_or_else(|e| e.into_inner());
        s.open_group_msg_id.is_some()
    };
    if already_open {
        refresh_flow(bot, chat, streaming, super::governor::EditClass::Status).await;
        return;
    }

    // Rich-first WITH collapse parity (#420 path A): the flow renders as a
    // <details><summary> collapsible through the rich API's HTML input mode
    // (native RichBlockDetails, 32K limit — no block splitting). Any rich
    // failure falls back to the classic HTML <blockquote expandable> path,
    // which stays the proven baseline (#421: the markdown-input rich path
    // shipped flat, with no collapse at all, and was reverted).
    if Config::current().channels.telegram.rich_messages {
        let details = {
            let s = streaming.lock().unwrap_or_else(|e| e.into_inner());
            render_flow_details_state(&s)
        };
        if !details.is_empty() {
            // G3 send pacing (#1211): opening the flow posts a new message.
            super::governor::pace_send(chat).await;
            match super::rich::api::send_rich_html_id(
                bot.api_url().as_str(),
                bot.token(),
                chat.0,
                thread_id,
                &details,
                None,
                "turn",
                "-",
            )
            .await
            {
                Ok(mid) => {
                    let mut s = streaming.lock().unwrap_or_else(|e| e.into_inner());
                    s.open_group_msg_id = Some(MessageId(mid));
                    s.flow_rich = true;
                    if s.msg_id.is_some() {
                        s.recreate = true;
                    }
                    return;
                }
                Err(e) => {
                    tracing::warn!(
                        "Telegram: rich details flow open failed: {e} — falling back to HTML"
                    );
                }
            }
        }
    }
    let html = {
        let s = streaming.lock().unwrap_or_else(|e| e.into_inner());
        render_flow(&s)
    };
    if html.is_empty() {
        return;
    }
    if let Ok(mid) = send_html_or_plain(bot, chat, thread_id, &html, "turn", None).await {
        let mut s = streaming.lock().unwrap_or_else(|e| e.into_inner());
        s.open_group_msg_id = Some(mid);
        s.flow_rich = false;
        if s.msg_id.is_some() {
            s.recreate = true;
        }
    }
}

/// Append buffered tool calls to the open processing-log flow, editing that one
/// message in place (or opening it if none is live yet) so consecutive tool
/// calls collapse into a single growing block.
pub(crate) async fn append_tool_group(
    bot: &Bot,
    chat: ChatId,
    thread_id: Option<teloxide::types::ThreadId>,
    streaming: &Arc<std::sync::Mutex<StreamingState>>,
    buffer: &[usize],
) {
    if buffer.is_empty() {
        return;
    }
    let open = {
        let mut s = streaming.lock().unwrap_or_else(|e| e.into_inner());
        for &idx in buffer {
            s.flow_entries.push(FlowEntry::Tool(idx));
        }
        s.open_group_msg_id
    };
    if open.is_some() {
        // Tag the tools with the open message so status flips find them.
        {
            let mut s = streaming.lock().unwrap_or_else(|e| e.into_inner());
            let mid = s.open_group_msg_id;
            for &idx in buffer {
                if let Some(tool) = s.tool_msgs.get_mut(idx) {
                    tool.msg_id = mid;
                }
            }
        }
        refresh_flow(
            bot,
            chat,
            streaming,
            super::governor::EditClass::Intermediary,
        )
        .await;
    } else {
        open_flow(bot, chat, thread_id, streaming).await;
        let mid = streaming
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .open_group_msg_id;
        let mut s = streaming.lock().unwrap_or_else(|e| e.into_inner());
        for &idx in buffer {
            if let Some(tool) = s.tool_msgs.get_mut(idx) {
                tool.msg_id = mid;
            }
        }
    }
}

/// Stable key for a line that is *progress on one condition* rather than a new
/// event (#982).
///
/// Repeated progress used to stack: five `nudge 1/5 .. 5/5` lines and one line
/// per fallback attempt, nine messages for two facts. Everything else in this
/// block already rewrites itself, a tool row flips its icon and the footer
/// rewrites ctx and tok/s, so these were the exception. Lines sharing a key
/// supersede each other; ordinary narration returns `None` and always appends.
pub(crate) fn progress_key(text: &str) -> Option<&'static str> {
    let t = text.trim_start_matches(|c: char| !c.is_alphanumeric());
    if t.starts_with("Model reasoned without answering") {
        Some("empty-answer-nudge")
    } else if t.starts_with("Trying fallback") || t.starts_with("fallback:") {
        Some("fallback-attempt")
    } else if t.starts_with("Retry ") || t.starts_with("retry:") {
        Some("provider-retry")
    } else if t.starts_with("guard:") {
        Some("self-heal-guard")
    } else if t.starts_with("compact:") {
        Some("compaction")
    } else if t.starts_with("Mermaid render failed") {
        // The regen-nudge counter (#37): 1/3 → 2/3 → 3/3 supersedes in
        // place like the empty-answer nudge counter.
        Some("mermaid-regen")
    } else {
        None
    }
}

/// Append sanitized MODEL text to the open processing-log flow, editing that
/// one message in place (or opening it if none is live yet). The text is
/// folded into the collapsed block instead of landing as its own message, so
/// only the final response stays clean at the bottom. Empty text (e.g. a
/// react-only intermediate) is ignored.
pub(crate) async fn append_intermediate_to_flow(
    bot: &Bot,
    chat: ChatId,
    thread_id: Option<teloxide::types::ThreadId>,
    streaming: &Arc<std::sync::Mutex<StreamingState>>,
    text: &str,
) {
    append_to_flow(bot, chat, thread_id, streaming, text, false).await;
}

/// Fold SYSTEM chrome into the same block: self-healing alerts, retry
/// counters, provider switches.
///
/// Renders identically to narration, differs only in provenance. Chrome is
/// authored here, so it is not a candidate answer and must never be
/// reclaimed as one (#1253): a react-only completion behind a provider
/// switch used to ship "🔧 Switched to …" as the reply, and swallow the
/// reaction with it, because the empty final looked non-empty once the
/// banner had been promoted.
pub(crate) async fn append_system_to_flow(
    bot: &Bot,
    chat: ChatId,
    thread_id: Option<teloxide::types::ThreadId>,
    streaming: &Arc<std::sync::Mutex<StreamingState>>,
    text: &str,
) {
    append_to_flow(bot, chat, thread_id, streaming, text, true).await;
}

async fn append_to_flow(
    bot: &Bot,
    chat: ChatId,
    thread_id: Option<teloxide::types::ThreadId>,
    streaming: &Arc<std::sync::Mutex<StreamingState>>,
    text: &str,
    system: bool,
) {
    if text.trim().is_empty() {
        return;
    }
    let open = {
        let mut s = streaming.lock().unwrap_or_else(|e| e.into_inner());
        push_or_supersede(&mut s.flow_entries, text, system);
        s.open_group_msg_id
    };
    if open.is_some() {
        refresh_flow(
            bot,
            chat,
            streaming,
            super::governor::EditClass::Intermediary,
        )
        .await;
    } else {
        open_flow(bot, chat, thread_id, streaming).await;
    }
}

/// Append `text`, or overwrite the previous line when it is progress on the
/// same condition, so a counter advances in place instead of stacking (#982).
///
/// Only ever the IMMEDIATELY preceding entry: anything in between means the
/// context moved on and the new line is genuinely new. Supersession is
/// same-kind only, so chrome never overwrites narration or vice versa.
pub(crate) fn push_or_supersede(entries: &mut Vec<FlowEntry>, text: &str, system: bool) {
    let key = progress_key(text);
    let superseded = key.is_some_and(|k| match entries.last_mut() {
        Some(FlowEntry::System(prev)) if system && progress_key(prev) == Some(k) => {
            *prev = text.to_string();
            true
        }
        Some(FlowEntry::Text(prev)) if !system && progress_key(prev) == Some(k) => {
            *prev = text.to_string();
            true
        }
        _ => false,
    });
    if !superseded {
        entries.push(if system {
            FlowEntry::System(text.to_string())
        } else {
            FlowEntry::Text(text.to_string())
        });
    }
}

/// Re-stick the open processing-log block to the bottom of the chat when newer
/// chatter has buried it (#451). Called only on a new round (tools/intermediate
/// appended this tick), never on plain status ticks, so an idle chat sees no
/// churn. If a message with a higher id than the block landed, re-post the
/// block's current full content as a fresh message at the bottom on the SAME
/// surface (rich details or classic HTML), retag its tool entries to the new
/// message, then delete the old copy. On any re-send failure the old block is
/// kept untouched: relocation must never lose the block. `newest_incoming` is
/// the highest NON-STICKY message id recorded for this chat (#1150) — sticky
/// reposts never feed it, so one restick can't manufacture evidence against
/// the plan card. Draws the shared sticky-action budget before any API call
/// (#1150); returns whether the block actually relocated, so the caller can
/// coordinate the plan-card order under the same budget draw.
pub(crate) async fn restick_flow_if_buried(
    bot: &Bot,
    chat: ChatId,
    thread_id: Option<teloxide::types::ThreadId>,
    streaming: &Arc<std::sync::Mutex<StreamingState>>,
    tg: &TelegramState,
    newest_incoming: Option<i32>,
) -> bool {
    let (old_mid, rich) = {
        let s = streaming.lock().unwrap_or_else(|e| e.into_inner());
        match s.open_group_msg_id {
            Some(mid) => (mid, s.flow_rich),
            None => return false,
        }
    };
    // Buried only if a chat message with a higher id than the block landed.
    match newest_incoming {
        Some(newest) if newest > old_mid.0 => {}
        _ => return false,
    }
    // Flood-control budget (#1150): a restick is a create+delete pair, and the
    // plan-card move that follows is another — one shared gate bounds the
    // burst instead of two independent timers (#814).
    if !tg.claim_sticky_action(chat.0, TelegramState::STICKY_STACK_MIN_INTERVAL) {
        return false;
    }

    // Re-post the current full flow at the bottom on the same surface.
    let new_mid: Option<MessageId> = if rich {
        let details = {
            let s = streaming.lock().unwrap_or_else(|e| e.into_inner());
            render_flow_details_state(&s)
        };
        if details.is_empty() {
            return false;
        }
        match super::rich::api::send_rich_html_id(
            bot.api_url().as_str(),
            bot.token(),
            chat.0,
            thread_id,
            &details,
            None,
            "turn",
            "-",
        )
        .await
        {
            Ok(mid) => Some(MessageId(mid)),
            Err(e) => {
                tracing::warn!(
                    "Telegram: restick rich re-post failed: {e} — keeping buried block in place"
                );
                None
            }
        }
    } else {
        let html = {
            let s = streaming.lock().unwrap_or_else(|e| e.into_inner());
            render_flow(&s)
        };
        if html.is_empty() {
            return false;
        }
        match send_html_or_plain(bot, chat, thread_id, &html, "turn", None).await {
            Ok(mid) => Some(mid),
            Err(e) => {
                tracing::warn!(
                    "Telegram: restick HTML re-post failed: {e} — keeping buried block in place"
                );
                None
            }
        }
    };
    let Some(new_mid) = new_mid else {
        return false;
    };

    // Swap the block id to the relocated message BEFORE deleting the old copy,
    // so a concurrent refresh edits the new message. Decide under the lock and
    // release it before any await (the guard is not Send). If something else
    // moved or closed the block while we were sending, our just-sent copy is a
    // stray duplicate: delete it instead of the old block.
    let relocated = {
        let mut s = streaming.lock().unwrap_or_else(|e| e.into_inner());
        if s.open_group_msg_id == Some(old_mid) {
            s.open_group_msg_id = Some(new_mid);
            for t in s.tool_msgs.iter_mut() {
                if t.msg_id == Some(old_mid) {
                    t.msg_id = Some(new_mid);
                }
            }
            true
        } else {
            false
        }
    };
    if relocated {
        // #721 E1: one line per request — the two arms are mutually
        // exclusive, so each carries its own target id.
        super::telemetry::log_request(
            "system",
            "flow restick old block",
            "-",
            "delete",
            "deleteMessage",
            chat.0,
            None,
            Some(i64::from(old_mid.0)),
        );
        if let Err(e) = bot.delete_message(chat, old_mid).await {
            tracing::warn!("Telegram: restick could not delete old block mid={old_mid:?}: {e}");
        }
    } else {
        super::telemetry::log_request(
            "system",
            "flow restick stray duplicate",
            "-",
            "delete",
            "deleteMessage",
            chat.0,
            None,
            Some(i64::from(new_mid.0)),
        );
        if let Err(e) = bot.delete_message(chat, new_mid).await {
            tracing::warn!("Telegram: restick could not delete stray duplicate: {e}");
        }
    }
    // The plan Approve/Discard keyboard rides the persistent plan card, not the
    // flow block (#580), so a relocated block re-posts bare — nothing to
    // re-attach here.
    relocated
}

/// Pull the trailing folded intermediate out of the collapsed processing-log
/// block so it can be delivered as its own message below.
///
/// For CLI providers the final assistant answer is emitted mid-stream as an
/// `IntermediateText` event (and cleared from the returned `response.content`),
/// so #300's fold buries it inside the expandable block and the completion
/// never lands as a separate bubble. Mid-turn narration is always followed by
/// more tool calls, so a `Text` entry sitting LAST in the flow is always the
/// final answer, never interstitial text. This pops it, re-renders the block
/// without it (header-only when it empties), and returns the text.
/// Returns `None` when the flow ended on a tool call — then the answer is in
/// `response.content` and the normal delivery path handles it.
///
/// `options_pending`: the turn ends on a `suggest_options` surface (#1226 K).
/// The substantive answer then sits in the Text run BEFORE the trailing Tool
/// entry — the halted turn never moves it into `response.content`, so the
/// stock "flow ended on a tool -> answer is in content" invariant breaks.
/// The popper lifts the trailing Tool run aside, reclaims that Text run, and
/// restores the Tool run on top: only the answer text leaves the block, the
/// tool history stays.
///
/// #31: a text-only iteration AFTER the halt leaves its sign-off run as a
/// Text entry past the Tool — the popper returns BOTH runs as
/// `(host, trailer)` and nothing is discarded. The host is the answer, the
/// trailer rides after the buttons; when both are `None` the entries are
/// untouched.
pub(crate) async fn take_folded_final(
    bot: &Bot,
    chat: ChatId,
    streaming: &Arc<std::sync::Mutex<StreamingState>>,
    options_pending: bool,
) -> (Option<String>, Option<String>) {
    let (host, trailer, none_kind): (Option<String>, Option<String>, Option<&'static str>) = {
        let mut s = streaming.lock().unwrap_or_else(|e| e.into_inner());
        let (host, trailer) = pop_trailing_folded_texts(&mut s.flow_entries, options_pending);
        // #1226: a None here used to be silent, which made the K failure mode
        // (answer stranded in the collapsed flow) undiagnosable from logs.
        // Name what the flow ended on.
        let kind = (host.is_none() && trailer.is_none()).then(|| match s.flow_entries.last() {
            Some(FlowEntry::Tool(_)) => "Tool",
            Some(FlowEntry::Text(_)) => "Text",
            Some(FlowEntry::System(_)) => "System",
            None => "empty",
        });
        (host, trailer, kind)
    };
    if let Some(kind) = none_kind {
        tracing::info!(
            "Telegram: take_folded_final reclaimed nothing (flow ended on {kind}, \
             options_pending={options_pending}) (#1226)"
        );
    }
    if host.is_some() || trailer.is_some() {
        // Re-render the block without the promoted runs. An emptied block is
        // NOT deleted anymore: the flow message is the turn's chrome surface
        // (header, sections, ctx) and settles header-only at turn end, same as a
        // no-tool long turn.
        refresh_flow(bot, chat, streaming, super::governor::EditClass::Final).await;
    }
    (host, trailer)
}

/// Pop the trailing folded `Text` runs, split into host and trailer runs
/// (#478, #31). Mid-turn narration is always followed by more tool calls, so
/// the trailing text run after the last tool IS the final answer — and
/// since #475 keeps ONE block across queued follow-ups, that answer can
/// be multi-part. Popping only the last entry left earlier parts
/// imprisoned in the block.
///
/// `System` chrome inside that run stays where it is (#1253). The run is
/// the final answer only when the model wrote it; a self-healing banner or
/// a provider-switch line is ours, and promoting it to the final bubble
/// ships scaffolding as the reply. That is exactly what a react-only turn
/// behind a provider switch produced: the banner became the answer, and
/// because the answer then read as non-empty, the react-only path never
/// ran and the reaction was never sent either.
///
/// `options_pending` (#1226 K): the turn halted on a `suggest_options`
/// call, so a Tool entry sits LAST and the answer is the Text run
/// immediately BEFORE it. Lift the trailing Tool run aside, pop that Text
/// run, then restore the Tool run in its original order — the block keeps
/// its tool history; only the answer text is reclaimed. When no Text run
/// precedes the tools nothing is popped and the entries are untouched.
///
/// #31: when the model's text-only iteration FOLLOWED the halt, its
/// sign-off run sits AFTER the Tool entry as the trailer. That run is
/// popped FIRST, then the K lift runs — the return is `(host, trailer)`
/// and nothing is discarded. `trailer` is always `None` without
/// `options_pending` (the stock pop never looks past a Tool entry).
pub(crate) fn pop_trailing_folded_texts(
    entries: &mut Vec<FlowEntry>,
    options_pending: bool,
) -> (Option<String>, Option<String>) {
    if !options_pending {
        // The candidate run is everything after the last tool call.
        let run_start = entries
            .iter()
            .rposition(|e| matches!(e, FlowEntry::Tool(_)))
            .map_or(0, |i| i + 1);
        let mut parts: Vec<String> = Vec::new();
        let mut chrome: Vec<FlowEntry> = Vec::new();
        for entry in entries.drain(run_start..) {
            match entry {
                FlowEntry::Text(t) => parts.push(t),
                other => chrome.push(other),
            }
        }
        entries.extend(chrome);
        if parts.is_empty() {
            return (None, None);
        }
        return (Some(parts.join("\n\n")), None);
    }

    // #31: the post-halt trailer run sits AFTER the trailing Tool entry —
    // pop it first, then run the K lift for the host run.
    let join = |mut parts: Vec<String>| {
        parts.reverse();
        parts.join("\n\n")
    };
    let mut trailer_parts: Vec<String> = Vec::new();
    while matches!(entries.last(), Some(FlowEntry::Text(_))) {
        match entries.pop() {
            Some(FlowEntry::Text(t)) => trailer_parts.push(t),
            other => {
                if let Some(e) = other {
                    entries.push(e);
                }
                break;
            }
        }
    }
    let mut aside: Vec<FlowEntry> = Vec::new();
    while matches!(entries.last(), Some(FlowEntry::Tool(_))) {
        if let Some(e) = entries.pop() {
            aside.push(e);
        }
    }
    let mut host_parts: Vec<String> = Vec::new();
    while matches!(entries.last(), Some(FlowEntry::Text(_))) {
        match entries.pop() {
            Some(FlowEntry::Text(t)) => host_parts.push(t),
            other => {
                if let Some(e) = other {
                    entries.push(e);
                }
                break;
            }
        }
    }
    let had_trailing_tools = !aside.is_empty();
    while let Some(e) = aside.pop() {
        entries.push(e);
    }

    if !had_trailing_tools {
        // No Tool entry trailed the run — the gate's precondition (flow ends
        // on the suggest Tool) does not hold, so the popped run is just the
        // stock trailing answer. Return it as the host, never as a trailer.
        let host = (!trailer_parts.is_empty()).then(|| join(trailer_parts));
        return (host, None);
    }
    let host = (!host_parts.is_empty()).then(|| join(host_parts));
    let trailer = (!trailer_parts.is_empty()).then(|| join(trailer_parts));
    (host, trailer)
}

/// The last model-authored folded text, looking past any system chrome
/// appended after it and stopping at the last tool call (#1253).
///
/// The duplicate check at delivery asks what the MODEL left in the block; a
/// banner landing after the answer must not hide it and make the answer
/// render twice.
pub(crate) fn last_folded_text(entries: &[FlowEntry]) -> Option<&String> {
    for entry in entries.iter().rev() {
        match entry {
            FlowEntry::Text(t) => return Some(t),
            FlowEntry::System(_) => continue,
            FlowEntry::Tool(_) => return None,
        }
    }
    None
}

/// Whether a folded intermediate is a duplicate of the final answer.
///
/// Streaming can fold only a truncated head of the final response into the
/// block (a mid-sentence prefix), so an exact match misses it: the copy left in
/// the block is usually a PREFIX of the delivered completion, not equal to it.
/// That gap is why an answer returned in `response.content` (API providers)
/// rendered both inside the collapsed block and as the completion below, while
/// the CLI path (answer reclaimed from the block) did not. Treat a substantial
/// prefix overlap in either direction as a duplicate, with a length guard so a
/// short distinct narration line that merely shares an opening is not mistaken
/// for the answer.
pub(crate) fn folded_duplicates_final(folded: &str, final_text: &str) -> bool {
    let norm_folded: String = folded.split_whitespace().collect::<Vec<_>>().join(" ");
    let norm_final: String = final_text.split_whitespace().collect::<Vec<_>>().join(" ");
    if norm_folded.is_empty() || norm_final.is_empty() {
        return false;
    }
    // Exact equality is a duplicate at ANY length — identical strings carry
    // zero false-positive risk. A short final answer folded verbatim used to
    // slip under the prefix length guard below and render twice: once inside
    // the collapsed block and once as the completion (#316).
    if norm_folded == norm_final {
        return true;
    }
    let overlap = norm_folded.len().min(norm_final.len());
    overlap >= 20 && (norm_final.starts_with(&norm_folded) || norm_folded.starts_with(&norm_final))
}

/// A post-halt run larger than this is not a sign-off — it is a substantive
/// answer misfiled by position (#58). Counted in chars, not bytes.
pub(crate) const MAX_TRAILER_CHARS: usize = 600;

/// #58 cap+reroute decision, split out pure so the threshold matrix is
/// unit-testable without a loaded config (`should_render_mermaid` reads
/// `Config::current()`). A mermaid fence in the trailer would ship as raw
/// fence text — the fence→PNG conversion only runs on the final-answer
/// send — and an oversized trailer is a second answer, not a sign-off.
pub(crate) fn trailer_promotes_to_answer(has_mermaid: bool, char_count: usize) -> bool {
    has_mermaid || char_count > MAX_TRAILER_CHARS
}

/// Settle the options-pending reclaim into `(final text, trailer)` (#31).
///
/// `content` is the response.content text — with an option-surface halt the
/// trailing text-only iteration usually leaks its sign-off ack here. `host`
/// is the reclaimed answer run (before the trailing Tool), `trailer` the
/// reclaimed post-halt run (after it). Pure so the #31 arbitration is unit-
/// testable without a Bot or a session.
///
/// Rules, per the owner-approved design:
/// - The host WINS the content slot. The old prepend (`host\n\ncontent`)
///   shipped the ack inside the answer bubble; the answer must not stay
///   imprisoned in the flow block and the ack must not ride inside it.
/// - The trailer survives unless it duplicates the final text (provider
///   double-copy observed inferhub-side in smoke v4/S4) — no double-send.
/// - Keep-never-discard: when the popper found no trailer run but content
///   carries a non-duplicate leftover (the ack never folded into the flow),
///   the content text BECOMES the trailer instead of vanishing.
/// - #58 cap+reroute (owner-approved Option A): a trailer carrying a
///   mermaid fence or exceeding [`MAX_TRAILER_CHARS`] is substantive answer
///   text misfiled by position, NOT a sign-off. It is promoted to the
///   answer slot — the normal final-answer send renders its fence to PNG
///   for free — and the host it displaces demotes to the trailer (nothing
///   dies). Live miss 2026-09-01 04:21Z: a 2668-byte design answer rode
///   after the buttons, its fence shipped as raw text, the pre-rendered
///   PNG died in the render cache (#58).
pub(crate) fn settle_options_reclaim(
    content: String,
    host: Option<String>,
    trailer: Option<String>,
) -> (String, Option<String>) {
    let text = match &host {
        Some(h) => h.clone(),
        None => content.clone(),
    };
    let trailer = match trailer {
        Some(t) if folded_duplicates_final(&t, &text) => None,
        Some(t) => Some(t),
        None => match host {
            Some(_) if !content.trim().is_empty() && !folded_duplicates_final(&content, &text) => {
                Some(content)
            }
            _ => None,
        },
    };
    // #58 cap+reroute (owner-approved Option A): reject a misfiled trailer —
    // promote it to the answer, demote the displaced host to the trailer.
    if let Some(t) = trailer.as_ref().filter(|t| {
        trailer_promotes_to_answer(
            super::rich::mermaid::should_render_mermaid(t),
            t.chars().count(),
        )
    }) {
        let demoted = if text.trim().is_empty() {
            None
        } else {
            Some(text)
        };
        // #92 demoted-host guard: re-run the promotion guard on the demoted
        // host. A fence-bearing (or oversized) displaced host riding the
        // trailer slot would ship its fence raw — the fence→PNG conversion
        // runs only on the final-answer send (#92). Concatenate it into the
        // answer slot (owner-approved fix shape) so BOTH texts ride the
        // render path; the promoted trailer keeps the answer head (#58
        // priority stands), the trailer slot dies with nothing left to ride.
        if let Some(d) = demoted.as_ref().filter(|d| {
            trailer_promotes_to_answer(
                super::rich::mermaid::should_render_mermaid(d),
                d.chars().count(),
            )
        }) {
            return (format!("{t}\n\n{d}"), None);
        }
        return (t.clone(), demoted);
    }
    (text, trailer)
}
