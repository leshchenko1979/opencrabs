//! Streaming progress-event state machine for the Telegram handler
//! (#1086 seam 3). Owns the placeholder-edit lifecycle driven by agent
//! progress events; extracted verbatim from `handle_message`.

use std::sync::Arc;

use teloxide::Bot;
use teloxide::types::{ChatAction, ChatId, ThreadId};

use super::flow::{
    COMPACTING_HEADER_TEXT, CompactionBreakdown, DisplayItem, StreamingState, ToolMsg,
    compacting_flow_line, compaction_breakdown, detach_flow_for_followup, echoes_as_system_line,
    queued_preview,
};
use super::handler::tool_context;
use super::send::fire_chat_action;
use crate::brain::agent::{ProgressCallback, ProgressEvent};
use crate::config::Config;

#[allow(clippy::too_many_arguments)]
pub(crate) fn build_progress_cb(
    streaming: &Arc<std::sync::Mutex<StreamingState>>,
    bot: &Bot,
    chat_id: ChatId,
    thread_id: Option<ThreadId>,
    ctx_max: u32,
    // #1140: the delivery context the idle-consolidation notice needs when it
    // arrives after the turn ended. Both call sites already hold them — the
    // Telegram state and the session working directory the intermediate
    // pipeline resolves relative references against.
    tg: &Arc<super::state::TelegramState>,
    cwd: &std::path::Path,
) -> ProgressCallback {
    let st = streaming.clone();
    let bot_typing = bot.clone();
    let chat_typing = chat_id;
    let tg_deliver = tg.clone();
    let cwd_deliver = cwd.to_path_buf();
    Arc::new(move |sid, event| {
        match event {
            // Auto-compaction produces zero streaming chunks for 10-60s.
            // The 4s typing pinger upstream stays alive, but fire an
            // immediate refresh on entry so the indicator visibly resets
            // the moment compaction starts (#29). The start line also lands
            // in the flow body so the silent window has a visible
            // explanation — a fill level, not a progress bar.
            ProgressEvent::Compacting {
                usage_pct,
                predicted,
            } => {
                let bot = bot_typing.clone();
                let chat = chat_typing;
                tokio::spawn(async move {
                    fire_chat_action(
                        &bot,
                        chat,
                        thread_id,
                        ChatAction::Typing,
                        "compacting typing refresh",
                    )
                    .await;
                });
                if let Ok(mut s) = st.lock() {
                    // The whole compaction surface is opt-in chrome (#1686),
                    // header pin included. Leaving the pin ungated was
                    // justified by a staleness worry that does not exist:
                    // tick_flow_header advances flow_status from
                    // turn_started_at outside the `compacting` branch, so the
                    // clock keeps counting through the silent window and the
                    // header keeps its last real preview. With the flag off
                    // the pin is never set, so a compaction leaves no trace on
                    // the block at all. The CompactionSummary arm's lift stays
                    // unconditional, so a flag flip mid-window cannot strand
                    // a pin.
                    if Config::current().agent.compaction_notice {
                        s.compacting = true;
                        s.header_preview = Some(COMPACTING_HEADER_TEXT.to_string());
                        s.display_queue
                            .push(DisplayItem::Intermediate(compacting_flow_line(
                                usage_pct, predicted,
                            )));
                    }
                }
            }
            // Live ctx meter (#135): TokenCount fires after every API
            // response, tool execution and compaction merge. The running
            // card's footer already has a ctx slot — feed it, so the meter
            // moves during the turn instead of appearing only at settle.
            ProgressEvent::TokenCount(tokens) => {
                if let Ok(mut s) = st.lock() {
                    s.sections.ctx = Some(crate::utils::format_ctx_footer(
                        u32::try_from(tokens).unwrap_or(u32::MAX),
                        ctx_max,
                        None,
                    ));
                    s.dirty = true;
                }
            }
            ProgressEvent::ReasoningChunk { text } => {
                if let Ok(mut s) = st.lock() {
                    s.thinking.push_str(&text);
                    s.dirty = true;
                }
            }
            ProgressEvent::StreamingChunk { text } => {
                if let Ok(mut s) = st.lock() {
                    if !s.thinking.is_empty() {
                        s.thinking.clear();
                    }
                    s.response.push_str(&text);
                    s.dirty = true;
                    s.processing = false; // first real text = stop rolling messages
                }
            }
            ProgressEvent::ToolStarted {
                tool_name,
                tool_input,
            } => {
                if let Ok(mut s) = st.lock() {
                    s.thinking.clear();
                    if s.tools_started_at.is_none() {
                        s.tools_started_at = Some(std::time::Instant::now());
                    }
                    let ctx = tool_context(&tool_name, &tool_input);
                    let raw_ctx = crate::utils::tool_status_source(&tool_name, &tool_input);
                    let idx = s.tool_msgs.len();
                    s.tool_msgs.push(ToolMsg {
                        msg_id: None,
                        name: tool_name,
                        context: ctx,
                        raw_context: raw_ctx,
                        completed: None,
                        handed_over: None,
                        dirty: true,
                    });
                    s.display_queue.push(DisplayItem::NewTool(idx));
                }
            }
            ProgressEvent::ToolCompleted {
                tool_name,
                success,
                detached,
                ..
            } => {
                if let Ok(mut s) = st.lock() {
                    s.tool_round_count += 1;
                    // #811: no announcement line. The detach shows as an icon
                    // swap on the row itself (`⏏️ <label>`), set just below —
                    // #808's `⏏️ handed over: …` sentence was rejected by the
                    // owner as prose the user has to read.
                    if let Some(tool) = s
                        .tool_msgs
                        .iter_mut()
                        .rev()
                        .find(|t| t.name == tool_name && t.completed.is_none())
                    {
                        tool.completed = Some(success);
                        // #808 cue 2: the row must stop reading as finished
                        // while its command still runs. Same row the arm above
                        // already marks complete — the heuristic is
                        // last-uncompleted-by-name, so a parallel batch of
                        // same-named calls can mark the wrong one; cosmetic,
                        // and the liveness prune clears it either way.
                        tool.handed_over = detached.as_ref().map(|d| d.run_id.clone());
                        tool.dirty = true;
                    }
                    // No recreate here (#299): a completion only edits the
                    // open group block in place — nothing new lands below
                    // the placeholder. The re-post happens where a message
                    // is actually SENT (fresh group in append_tool_group,
                    // and the IntermediateText arm below).
                }
            }
            ProgressEvent::QueuedUserMessage { text, origin } => {
                detach_flow_for_followup(&st);
                // #811: a background-task completion is announced by its OWN
                // ack line — `✅ label 🕒 2m 5s`, folded into this very card by
                // `fold_bg_ack_into_flow_card` — so this echo stated the same
                // event a second time, in 30 truncated characters. The owner
                // read it as `📥 in: task "🔧 background task finished: gh…"`
                // and called it redundant. Every other origin keeps the line:
                // for a user follow-up or a cross-session notify the tag IS
                // the news.
                if echoes_as_system_line(&origin)
                    && let Ok(mut s) = st.lock()
                {
                    // #554: skip the session_notify transport envelope and
                    // truncate char-safely — the roll quotes the body, not a
                    // machine header carrying a raw session uuid.
                    let preview = queued_preview(&text, &origin);
                    s.display_queue.push(DisplayItem::System(format!(
                        "📥 in: {} \"{}\"",
                        origin.tag(),
                        preview
                    )));
                }
            }
            ProgressEvent::IntermediateText { text, reasoning: _ } => {
                if let Ok(mut s) = st.lock() {
                    s.thinking.clear();
                    // Clear accumulated streaming response — it's now captured
                    // as an intermediate message. Without this, text from
                    // consecutive tool rounds gets concatenated without spacing.
                    s.response.clear();
                    // Delete the streaming message so stale text doesn't linger
                    if s.msg_id.is_some() {
                        s.recreate = true;
                    }
                    // Never push reasoning as a standalone intermediate — it
                    // belongs in the streaming response's 💭 thinking block.
                    // Using reasoning as a fallback here causes duplicate
                    // messages on Telegram (reasoning intermediate + final
                    // response that doesn't contain the reasoning text, so
                    // dedup can't strip it).
                    if !text.is_empty() {
                        s.display_queue.push(DisplayItem::Intermediate(text));
                    }
                }
            }
            ProgressEvent::SelfHealingAlert { message } => {
                if let Ok(mut s) = st.lock() {
                    s.display_queue
                        .push(DisplayItem::System(format!("🔧 {}", message)));
                }
            }
            ProgressEvent::RetryAttempt {
                attempt,
                max,
                reason,
            } => {
                if let Ok(mut s) = st.lock() {
                    s.display_queue.push(DisplayItem::System(format!(
                        "🔄 retry: {}/{} ({})",
                        attempt, max, reason
                    )));
                }
            }
            ProgressEvent::ProviderSwitched {
                from_name,
                to_name,
                to_model,
                ..
            } => {
                if let Ok(mut s) = st.lock() {
                    let text = if !from_name.is_empty() {
                        format!("🔀 fallback: {} → {}/{}", from_name, to_name, to_model)
                    } else {
                        format!("🔀 fallback: {}/{}", to_name, to_model)
                    };
                    s.display_queue.push(DisplayItem::System(text));
                }
            }
            // Passive recall fired this turn (#928): one chrome line naming
            // WHAT was injected. It arrives rendered by the brain layer, so it
            // is pushed as SYSTEM — folded into the roll by
            // `append_system_to_flow`, never eligible to be reclaimed as the
            // answer (#1253).
            ProgressEvent::RecallLine { line } => {
                if let Ok(mut s) = st.lock() {
                    s.display_queue.push(DisplayItem::System(line));
                }
            }
            // Compaction was REFUSED because the request's true floor is above
            // the gate (#1255). Deliberately NOT behind `compaction_notice`:
            // that flag gates the compaction CHROME (the ⏳ start line, the 🧹
            // breakdown card) because it is noise a user never asked for. This
            // row is not progress — it is the one line that says why the
            // window will not come down, and a lane that renders six silent
            // passes is exactly the report that filed #1255.
            ProgressEvent::CompactionFloor {
                floor_pct,
                largest_term,
                largest_tokens,
                gate_pct,
                // `floor_tokens` is the sum of the three terms, which the
                // marker row and the tracing line already carry; the card
                // prints the LARGEST term because that is the actionable one.
                floor_tokens: _,
            } => {
                let line = crate::channels::telegram::flow::compaction_floor_line(
                    floor_pct,
                    &largest_term,
                    largest_tokens,
                    gate_pct,
                );
                if let Ok(mut s) = st.lock() {
                    s.display_queue.push(DisplayItem::System(line));
                }
            }
            // Optional follow-up suggestions (#597): post tap-to-send
            // buttons under the response. Non-blocking — spawned like the
            // other async arms; a tap injects the suggestion as a new turn.
            ProgressEvent::SuggestedOptions(options) => {
                // Buffer the options and render AFTER the final delivery so the
                // buttons are always the last thing in the chat, and the stash
                // is set fresh at turn end (#724 / #723). Only the latest set
                // is kept if the tool fires more than once.
                if let Ok(mut s) = st.lock() {
                    s.pending_suggestions = Some(options);
                }
            }
            // Compaction finished — the ✅ line is the definitive "silent
            // window over" signal (#29). Arrival means success: a failed
            // compaction never emits this event, so no false receipts.
            ProgressEvent::IdleCompactionSummary {
                before_pct,
                // #1208: the raw pair and the anchored `after_pct` are no
                // longer rendered — the receipt prints the budget basis.
                before_budget_tokens,
                after_budget_tokens,
                after_budget_pct,
                segments_before,
                segments_after,
                elapsed,
                cache_hint,
                ..
            } => {
                let notice = if Config::current().agent.compaction_notice {
                    Some(crate::channels::telegram::flow::idle_compaction_notice(
                        before_pct,
                        after_budget_pct,
                        before_budget_tokens,
                        after_budget_tokens,
                        segments_before,
                        segments_after,
                        ctx_max,
                        elapsed,
                        cache_hint.as_deref(),
                    ))
                } else {
                    None
                };
                if let Some(text) = notice {
                    // Idle merge never sets the compacting pin (#1016) — the
                    // notice is the whole surface. #1140: WHERE it lands depends
                    // on whether a live turn still exists to drain it, which is
                    // what `queue_or_deliver_idle_notice` decides.
                    queue_or_deliver_idle_notice(
                        &st,
                        &bot_typing,
                        chat_typing,
                        thread_id,
                        &tg_deliver,
                        cwd_deliver.as_path(),
                        sid,
                        text,
                    );
                }
            }
            ProgressEvent::CompactionSummary {
                before_pct,
                before_budget_tokens,
                after_budget_tokens,
                after_budget_pct,
                elapsed,
                summary,
                truncated,
                scope,
                input_tokens,
                tool_sizes,
                retained_documents,
                document_refusals,
                cache_hint,
                ..
            } => {
                // #824: assemble the breakdown BEFORE taking the lock — it
                // scans the skill registry and tokenizes each body, and the
                // state mutex guards rendering, not disk work. `None` when the
                // notice is off, so the flag costs nothing when disabled.
                let notice = if Config::current().agent.compaction_notice {
                    Some(compaction_breakdown(&CompactionBreakdown {
                        before_budget_tokens,
                        after_budget_tokens,
                        before_pct,
                        after_budget_pct,
                        ctx_max,
                        elapsed,
                        tool_sizes: &tool_sizes,
                        summary: &summary,
                        truncated,
                        scope,
                        input_tokens,
                        documents: &retained_documents,
                        document_refusals: &document_refusals,
                        cache_hint: cache_hint.as_deref(),
                    }))
                } else {
                    None
                };
                if let Ok(mut s) = st.lock() {
                    // Lift the header pin FIRST so the next tick recomputes
                    // from live data; the ✅ line leads the body until newer
                    // activity arrives (#29).
                    s.compacting = false;
                    s.header_preview = None;
                    // Lifting the pin stays unconditional while setting it is
                    // gated (#1686): set-gated / lift-ungated means a flag flip
                    // inside the compaction window can never strand a pin that
                    // nothing will clear. The lift is what lets the next tick
                    // recompute the header from live data.
                    if let Some(text) = notice {
                        s.display_queue.push(DisplayItem::Intermediate(text));
                    }
                }
            }
            _ => {}
        }
    })
}

/// Which route an idle-consolidation notice takes (#1140).
///
/// The card is a STANDALONE notice — it never belongs to a turn's flow body —
/// so it needs no ordering against turn content. That is what makes direct
/// delivery safe here, and it is the same shape the `bg-resume` arm
/// (`resume.rs`) already uses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum IdleNoticeRoute {
    /// A live turn still owns a `stream_loop` that drains `display_queue`:
    /// enqueue exactly as before, so the notice folds into the running block.
    Queue,
    /// No drainer is left — the turn ended (or the state was never live).
    /// Deliver now through the shared intermediate pipeline.
    Deliver,
}

/// The `turn_live` discriminator as a pure decision (#1140), so both arms are
/// assertable without a bot.
pub(crate) fn idle_notice_route(turn_live: bool) -> IdleNoticeRoute {
    if turn_live {
        IdleNoticeRoute::Queue
    } else {
        IdleNoticeRoute::Deliver
    }
}

/// Route one idle-consolidation notice (#1140).
///
/// `idle_post_turn` consolidation is spawned at the END of a turn and applies
/// 30 s – 3 min later, so this event routinely reaches a `StreamingState` whose
/// `stream_loop` has already `break`-ed on `edit_cancel` and whose terminal take
/// has already emptied `display_queue`. Pushing into that queue is a silent
/// loss — nothing will ever drain it (measured: 3 of 6 notices never arrived).
///
/// The decision and the enqueue happen in ONE lock acquisition. The terminal
/// take clears `turn_live` inside the guard that takes the queue, so the two
/// can never interleave: either the take already ran (we read `false` and
/// deliver) or it has not (our item is in the queue it takes).
#[allow(clippy::too_many_arguments)]
pub(crate) fn queue_or_deliver_idle_notice(
    st: &Arc<std::sync::Mutex<StreamingState>>,
    bot: &Bot,
    chat: ChatId,
    thread_id: Option<ThreadId>,
    tg: &Arc<super::state::TelegramState>,
    cwd: &std::path::Path,
    session_id: uuid::Uuid,
    text: String,
) {
    let for_delivery: Option<String> = match st.lock() {
        Ok(mut s) => match idle_notice_route(s.turn_live) {
            IdleNoticeRoute::Queue => {
                s.display_queue.push(DisplayItem::Intermediate(text));
                None
            }
            IdleNoticeRoute::Deliver => Some(text),
        },
        // A poisoned lock means the queue's owner is gone: treat it as a dead
        // turn and deliver, because queueing would be the loss this fixes.
        Err(_) => Some(text),
    };
    let Some(text) = for_delivery else {
        return;
    };
    tracing::info!(
        "Telegram: idle-consolidation notice for session {} delivered directly — no live turn \
         to drain the display queue (#1140)",
        session_id
    );
    let st = st.clone();
    let bot = bot.clone();
    let tg = tg.clone();
    let cwd = cwd.to_path_buf();
    tokio::spawn(async move {
        // The SAME shared drain the turn tail uses (#470/#502), so the card
        // takes the identical fold/promote/dedup path instead of a bespoke
        // send: a promoted bubble, sanitized and scoped exactly like a live
        // intermediate.
        super::delivery::drain_remaining_display(
            session_id,
            &bot,
            chat,
            thread_id,
            &st,
            tg.as_ref(),
            cwd.as_path(),
            vec![DisplayItem::Intermediate(text)],
            None,
        )
        .await;
    });
}
