//! The correction injected when a turn claims work it never executed
//! (#796, #797).
//!
//! The previous wording stated what was missing: "your last response produced
//! ZERO tool_use blocks". That is accurate and argues against a position the
//! model does not hold. It is not withholding a call it knows it skipped; it
//! believes the work already happened, having simulated the call while
//! reasoning and lost the distinction between the simulation and a result.
//! Told it emitted no tool_use blocks, a model in that state reads a
//! formatting complaint and leaves the belief intact.
//!
//! So the correction states the mechanism instead: nothing executes inside
//! reasoning, and the only evidence a tool ran is a result present in the
//! conversation. That is checkable, and it is checkable by the model.
//!
//! Pure so the wording is testable without a provider.

/// The escape hatch every variant must carry.
///
/// Without it the nudge becomes a loop: a model that genuinely finished, and
/// said so, gets told to call tools, calls something pointless to comply, and
/// is nudged again. Real completion has to have an exit that is not a tool
/// call.
const FINISHED_ESCAPE: &str = " If the work is genuinely done and you have already reported it, \
     reply with a short confirmation and stop; do not run extra tool calls to re-verify it.";

/// The mechanism, stated once and shared by every variant.
const NO_EXECUTION_WHILE_REASONING: &str = "Tools execute only between turns; nothing runs inside your reasoning. If you saw that \
     output while thinking, you imagined it. The only evidence a tool ran is its result \
     present in this conversation.";

/// Correction naming the exact commands claimed but never run (#797).
///
/// This is the one correction that does not infer. Every other phantom check
/// reads wording for signals, and wording is arguable; the loop knows what it
/// executed, so "you claimed X ran and X did not run" is a matter of fact and
/// cannot be talked around. Quoting it turns a category into a citation.
pub fn uncalled_commands_nudge(commands: &[String]) -> String {
    let quoted = commands
        .iter()
        .map(|c| format!("`{c}`"))
        .collect::<Vec<_>>()
        .join(", ");
    let subject = if commands.len() == 1 {
        "output from"
    } else {
        "output from these commands:"
    };
    format!(
        "[System: You reported {subject} {quoted}. No such call ran this turn. \
         {NO_EXECUTION_WHILE_REASONING} Call the tool now through the structured tool-call API, \
         or retract the claim and tell the user it has not been run.{FINISHED_ESCAPE}]"
    )
}

/// Correction naming facts the turn asserted that exist nowhere in the
/// conversation's evidence (#1423).
///
/// A commit sha or a test tally has to have come from somewhere. When it is in
/// no tool result and no message, it was written rather than read, and quoting
/// it back is what makes the correction unarguable: the model cannot reword its
/// way past a token that does not exist (#797).
pub fn unbacked_facts_nudge(facts: &[String]) -> String {
    let quoted = facts
        .iter()
        .map(|f| format!("`{f}`"))
        .collect::<Vec<_>>()
        .join(", ");
    let subject = if facts.len() == 1 {
        "this fact:"
    } else {
        "these facts:"
    };
    format!(
        "[System: You reported {subject} {quoted}. None of it appears in any tool result or \
         message in this conversation, so it was written, not read. \
         {NO_EXECUTION_WHILE_REASONING} Run the tool that produces it through the structured \
         tool-call API, or retract the claim and say it has not been verified.{FINISHED_ESCAPE}]"
    )
}

/// Correction for a turn that produced no tool calls, when no specific
/// fabricated command was identified.
///
/// `local_model` selects wording for Qwen/Kimi/DeepSeek-class models, which
/// need two things the cloud variant does not. They read "STOP" as "wait for
/// further instruction" and reply with an acknowledgement instead of calling
/// anything, so the word is avoided. And they write `{"tool_call": {...}}` as
/// message text believing that IS the invocation, so the structured API is
/// named explicitly.
pub fn no_tool_calls_nudge(local_model: bool) -> String {
    let channel = if local_model {
        "Invoke it through the provider's structured tool-call API, the same channel the function \
         schemas were registered on. JSON or markdown written into your message is text and does \
         not execute."
    } else {
        "Call the tool through the structured tool-call API rather than describing it."
    };
    format!(
        "[System: Your last response claimed work but produced no tool calls, so nothing was \
         executed. {NO_EXECUTION_WHILE_REASONING} {channel} Pick the tool you need and call it \
         now.{FINISHED_ESCAPE}]"
    )
}

// ── Pre-compaction context-pressure warning (#909) ──
//
// Compaction is reactive today: Tier-1 fires at 65% and clips the conversation
// with no prior warning. The model never gets a chance to deliberately finish
// its current sub-task and persist critical state before the clip.
//
// These helpers define a warning band (55-64%) just below the trigger. When
// usage enters the band, a behavioural nudge is appended to the system brain
// telling the model to persist state to disk NOW. It is a nudge, not a number,
// because `context.token_count` is a tiktoken estimate for all providers at
// the point this runs - a precise percentage would repeat the units-confusion
// that caused #896, and the model can't trigger compaction anyway, so the only
// useful signal is the instruction itself.
//
// The nudge is transient: it rides on `system_brain`, which is rebuilt from
// disk every turn, so it never lands in the DB. A per-session throttle flag
// (held on AgentService) suppresses repeat warnings while usage lingers in the
// band and re-arms when it drops below the band floor.

/// Lower edge of the warning band (inclusive). Below this the throttle re-arms
/// so a fresh entry into the band warns again.
pub(crate) const PRESSURE_WARN_FLOOR: f64 = 55.0;

/// Upper edge of the warning band (exclusive). The warning band runs right up
/// to the Tier-1 trigger, so this IS that trigger — aliased from
/// `request_budget::COMPACTION_TARGET_PCT` rather than restating the number
/// (#1045), so the band cannot drift away from the gate it sits below.
pub(crate) const PRESSURE_WARN_CEILING: f64 = super::request_budget::COMPACTION_TARGET_PCT;

/// The behavioural nudge text appended to the system brain when usage is in the
/// warning band. Public to the crate so the wiring site and tests can reference
/// the exact wording.
pub fn context_pressure_warning() -> &'static str {
    "\n\n[SYSTEM WARNING - Context is filling up and auto-compaction will trigger soon. \
     Checkpoint critical state - active plan, key findings, partial work, decisions made - \
     before the clip. The plan is persisted: keep the checklist current and the plan tool \
     re-surfaces it in full after compaction. session_context stores facts, decisions and \
     variables that ride the continuation note. goal_manage holds a checkable objective that keeps \
     driving across turns. Or write it to disk (MEMORY.md, a project file). \
     Do NOT stop or change task; just checkpoint your state.]"
}

/// Whether the current usage percentage is inside the warning band.
/// Pure - testable without a provider or a full AgentService.
pub fn in_pressure_warning_band(usage_pct: f64) -> bool {
    (PRESSURE_WARN_FLOOR..PRESSURE_WARN_CEILING).contains(&usage_pct)
}

/// Decide whether to emit the pressure warning this turn.
///
/// Returns `Some(warning)` when usage is in the band AND the warning has not
/// already been emitted for this band entry, `None` otherwise. The caller owns
/// the `already_emitted` flag and must set it true on emit, false when usage
/// drops below the floor (so the next band entry warns again).
///
/// Pure - testable in isolation.
pub fn should_emit_pressure_warning(usage_pct: f64, already_emitted: bool) -> Option<&'static str> {
    if in_pressure_warning_band(usage_pct) && !already_emitted {
        Some(context_pressure_warning())
    } else {
        None
    }
} // ── Mermaid regen nudge (#37) ──

/// In-loop correction for a model whose mermaid fence failed the render
/// preflight with a deterministic parse error (#37). Quotes the renderer's
/// own error text — it names the offending line or token — and states the
/// regen budget so the model knows how many attempts remain. Same shape as
/// the other nudges: a `[System: …]` bracket the loop injects as a user
/// message after echoing the assistant's broken text.
// #326: the rules are channel-agnostic, so this nudge is no longer gated to
// the telegram feature — a telegram-less build keeps its self-healing regen.
pub(crate) fn mermaid_regen_nudge(errors: &[String], attempt: u32, max: u32) -> String {
    let quoted = errors.join("\n");
    let rules = crate::utils::mermaid::unified_mermaid_rules();
    format!(
        "[System: Your mermaid diagram failed to render — mermaid.ink returned:\n{quoted}\n\
         {rules}\n\
         Re-emit the COMPLETE corrected fence in your reply — keep everything else you wrote. \
         Regen attempt {attempt}/{max}.]"
    )
}

// ── Local image nudges (#286) ──
//
// Two ladders share one shape with the mermaid nudge above: an in-loop
// correction before the reply goes final, and a post-delivery correction when
// the channel itself refuses an image that was already extracted. They stay
// apart because the model's fix differs — a rejected candidate has a reference
// to repair, a refused delivery does not.

/// In-loop correction for a reply whose image references could not become
/// attachments (#286). Quotes each reference with the reason it was rejected
/// and names the directory a relative reference resolves against, so a model
/// that guessed a path corrects it instead of repeating it.
pub(crate) fn local_image_regen_nudge(
    failures: &[crate::utils::image::LocalImageFailure],
    base_dir: Option<&std::path::Path>,
    attempt: u32,
    max: u32,
) -> String {
    let listed = failures
        .iter()
        .map(|failure| format!("- {}", failure.describe()))
        .collect::<Vec<_>>()
        .join("\n");
    let base = match base_dir {
        Some(dir) => format!("A relative reference resolves against {}.", dir.display()),
        None => "There is no session working directory here, so use an absolute path.".to_string(),
    };
    format!(
        "[System: The images your reply referenced could not be attached:\n{listed}\n\
         {base} Fix the reference or drop it, then re-emit your COMPLETE reply — keep everything \
         else you wrote. Regen attempt {attempt}/{max}.]"
    )
}

/// Post-delivery correction for images that passed extraction but that the
/// channel refused to send (#286). The file exists and is a valid image, so
/// rewriting the reference cannot help: the model is asked to tell the user
/// plainly which picture is missing rather than let it vanish silently.
pub(crate) fn local_image_delivery_failure_nudge(
    failures: &[crate::utils::image::LocalImageFailure],
) -> String {
    let listed = failures
        .iter()
        .map(|failure| format!("- {}", failure.describe()))
        .collect::<Vec<_>>()
        .join("\n");
    format!(
        "[System: These images were extracted and validated, but the channel could not deliver \
         them:\n{listed}\n\
         The reference is not the problem, so do not re-emit it. Tell the user plainly which \
         image is missing and that the file itself is intact, then finish the reply.]"
    )
}

/// In-loop correction for a reply whose local-file links could not become
/// attachments (#1916). Mirrors [`local_image_regen_nudge`] — same carrier,
/// same ladder, file-worded — because the failure is the same KIND: a
/// deterministic preflight miss that is worth one repair round before the user
/// sees a dead link. Quotes each reference with its rejection reason and names
/// the directory a relative target resolves against, so a model that guessed a
/// path corrects it instead of repeating it.
pub(crate) fn local_file_regen_nudge(
    failures: &[crate::utils::image::LocalImageFailure],
    base_dir: Option<&std::path::Path>,
    attempt: u32,
    max: u32,
) -> String {
    let listed = failures
        .iter()
        .map(|failure| format!("- {}", failure.describe()))
        .collect::<Vec<_>>()
        .join("\n");
    let base = match base_dir {
        Some(dir) => format!("A relative reference resolves against {}.", dir.display()),
        None => "There is no session working directory here, so use an absolute path.".to_string(),
    };
    format!(
        "[System: The local files your reply linked could not be attached:\n{listed}\n\
         {base} Fix the link target or drop the link, then re-emit your COMPLETE reply — keep \
         everything else you wrote. Regen attempt {attempt}/{max}.]"
    )
}

/// Post-delivery correction for local files that passed extraction but that
/// the channel refused to send (#1916). The file exists and is readable, so
/// rewriting the link cannot help: the model is asked to tell the user plainly
/// which file is missing rather than let it vanish silently.
pub(crate) fn local_file_delivery_failure_nudge(
    failures: &[crate::utils::image::LocalImageFailure],
) -> String {
    let listed = failures
        .iter()
        .map(|failure| format!("- {}", failure.describe()))
        .collect::<Vec<_>>()
        .join("\n");
    format!(
        "[System: These local files were extracted and validated, but the channel could not \
         deliver them:\n{listed}\n\
         The link target is not the problem, so do not re-emit it. Tell the user plainly which \
         file is missing and that the file itself is intact, then finish the reply.]"
    )
}

/// Post-delivery correction for media entries the rich plane SACRIFICED
/// (#897): the retry ladder dropped them from a reply that still delivered, so
/// the message reached the user WITHOUT them.
///
/// Deliberately NOT [`local_file_delivery_failure_nudge`]. That one is worded
/// for a channel REFUSAL — "the link target is not the problem, so do not
/// re-emit it" — which reads as if the send itself failed. Here the reply
/// landed and one entry was dropped from it: the target was fine, the file
/// exists, and the channel chose to keep the message rather than the
/// attachment. The honest instruction is that the attachment could not be
/// included, and the model must not claim it was delivered.
pub(crate) fn sacrificed_media_nudge(
    failures: &[crate::utils::image::LocalImageFailure],
) -> String {
    let listed = failures
        .iter()
        .map(|failure| format!("- {}", failure.describe()))
        .collect::<Vec<_>>()
        .join("\n");
    format!(
        "[System: The channel dropped these attachments from the reply that was just \
         delivered:\n{listed}\n\
         The reply reached the user, but WITHOUT these entries — they are not in the message \
         the user can see, though the files themselves are intact. Tell the user plainly that \
         each one could not be attached. Do not claim it was delivered, and do not re-emit the \
         reference as if the attachment had worked.]"
    )
}

/// Correction for a reply Telegram REFUSED on the rich media plane that the
/// sender WITHHELD rather than repair by sacrifice (#1291).
///
/// Deliberately NOT [`sacrificed_media_nudge`]. That one is sent AFTER a reply
/// landed without its attachments; here NOTHING reached the user and the whole
/// reply is waiting for a correction. Every sentence below is load-bearing:
///
/// * the refusal came from the CHANNEL, not from anything the model wrote — our
///   own sender puts a document the model referenced as plain markdown into
///   `![…](tg://document?id=doc0)` embed syntax, which is the form Telegram's
///   rich API takes, so "your markdown was malformed" would send the model
///   hunting a bug that does not exist;
/// * Telegram names a family and never an entry, so the quoted candidates are
///   candidates, and which attachment is at fault is NOT known;
/// * the model decides the remedy. The three options are the ones that actually
///   change what is sent: drop the attachment from the reply, send it as its
///   own message, or change the diagram;
/// * a working `mermaid.ink/svg/` link the body already carried is a plain URL
///   and is NOT the thing Telegram refused — the model must keep it when the
///   diagram itself is what gets dropped.
///
/// `detail` is the sender's own diagnostic (`repairable_refusal_detail_of`): it
/// carries the channel's error, the family, the entries the reply carried and
/// the candidate entries, and it quotes no reply text.
pub(crate) fn rich_media_refusal_nudge(detail: &str) -> String {
    format!(
        "[System: Telegram (the CHANNEL) refused the reply you just wrote, so NOTHING \
         was shown to the user — the reply was withheld, not trimmed, and the user has \
         seen none of it. Your markdown was NOT the problem: our own sender rewrote \
         your attachments into the embed syntax the rich API takes \
         (`![…](tg://photo?id=diag0)`, `![…](tg://document?id=doc0)`), and Telegram \
         refused the media array it built from them.\n\
         Telegram's answer: {detail}\n\
         The entries above are CANDIDATES, not the confirmed offender — Telegram names a \
         media family and never an index, so which one it would not take is unknown.\n\
         Re-emit the reply with a remedy you choose: drop the attachment from the reply \
         (reference it by path instead), send it as its own separate message, or replace \
         the diagram. If a diagram was refused, KEEP the mermaid.ink SVG link the reply \
         already carries — it is a plain URL and reaches the user fine without any \
         embedded media. Do not re-emit the identical reply unchanged: the same refusal \
         will come back.]"
    )
}

/// Correction for a reply the sender WITHHELD because the CHANNEL refused one of
/// its attachments (#1344) — the attachment twin of [`rich_media_refusal_nudge`].
///
/// Deliberately NOT [`local_file_delivery_failure_nudge`] / [`local_image_delivery_failure_nudge`].
/// Those two are worded for a reply the reader HAS ALREADY SEEN ("tell the user
/// plainly which file is missing"), because until #1344 that is what happened: the
/// mutilated body went out first and the apology arrived in a separate synthetic
/// turn (measured 2026-12-31 08:01:47 UTC: `msg=40615` landed, 44 ms later the
/// re-entry was queued, 4.4 s later `msg=40616` was the bare correction bubble).
///
/// Here NOTHING reached the reader: the body was held back while the #1292
/// correction budget had room, so the instruction is to re-emit the reply, not to
/// apologise for one that is already on the screen. Every sentence is load-bearing:
///
/// * the reader has seen nothing, so the model must not write as if a turn closed;
/// * the attachment was extracted and VALIDATED before the send — the channel then
///   refused it — so rewriting the reference will not help and "fix your path" would
///   send the model hunting a bug that does not exist;
/// * the remedy is the model's to choose: drop the attachment and describe the file,
///   or drop the line that announced it — but the rest of the reply must survive
///   verbatim, because the reader genuinely lost none of it.
pub(crate) fn withheld_attachment_nudge(detail: &str) -> String {
    format!(
        "[System: The reply you just wrote was WITHHELD — NOTHING was shown to the user, \
         so the user has read none of it. Every attachment reference in it resolved and \
         passed validation; the CHANNEL then refused to deliver at least one of them. \
         This is not a markdown problem and not a bad path.\n\
         The channel's refusals:\n{detail}\n\
         Re-emit your COMPLETE reply with a remedy you choose: drop the attachment and \
         name the file in prose, or remove the line that announced it. Keep the rest of \
         what you wrote — the reader lost none of it, and the withheld reply was not \
         trimmed. Do not re-emit the identical reply unchanged: the same refusal will \
         come back.]"
    )
}

/// Post-delivery correction for a mermaid diagram that failed to RENDER at
/// send time (#982).
///
/// The preflight nudge ([`mermaid_regen_nudge`]) covers only what the loop can
/// predict before the reply goes final: a deterministic parse rejection. A
/// fence can still fail at delivery — a transient 4xx, a 429 cooldown
/// fallback, a renderer hiccup between the two calls — and there
/// `replacement_for` swaps in a failure block and returns. The reader sees a
/// ⚠️ block where the diagram should be; the model, until this nudge, was told
/// nothing and went on believing the diagram shipped.
///
/// So the wording leads with what the model cannot see (the diagram was NOT
/// delivered as an image), quotes the renderer's own note verbatim, and asks
/// for a corrected fence in the NEXT reply. It shares
/// [`crate::utils::mermaid::unified_mermaid_rules`] with the preflight nudge
/// rather than restating the syntax rules — two copies would drift.
///
/// `source_hint` names where the diagram appeared ("your reply", "a progress
/// update"), because a turn can carry several bubbles and the renderer note
/// alone does not say which one the reader is looking at.
pub(crate) fn mermaid_delivery_failure_nudge(errors: &[String], source_hint: &str) -> String {
    let quoted = errors.join("\n");
    let rules = crate::utils::mermaid::unified_mermaid_rules();
    format!(
        "[System: The mermaid diagram in {source_hint} was NOT delivered as an image. The \
         renderer rejected it while the reply was being sent, so the user sees a ⚠️ failure \
         block in the diagram's place — not the diagram:\n{quoted}\n\
         {rules}\n\
         The rest of the reply was delivered; only the diagram was not, so do NOT claim it was \
         shown. Re-emit a CORRECTED fence in your next reply — keep everything else as it was.]"
    )
}

/// Post-delivery correction for a mermaid diagram that failed to RENDER inside
/// a PLAN CARD (#1174).
///
/// Same reporting half as [`mermaid_delivery_failure_nudge`], different remedy:
/// a plan card is rendered from STORED plan state on a refresh cadence, so
/// re-emitting a fence in the next reply would fix nothing — the card would
/// re-render the same broken fence from the document. The correction is to
/// UPDATE THE PLAN DOCUMENT, whose fence the next card refresh resolves.
///
/// Shares [`crate::utils::mermaid::unified_mermaid_rules`] with the other
/// mermaid nudges rather than restating the syntax rules — two copies drift.
pub(crate) fn mermaid_plan_card_failure_nudge(errors: &[String]) -> String {
    let quoted = errors.join("\n");
    let rules = crate::utils::mermaid::unified_mermaid_rules();
    format!(
        "[System: The mermaid diagram in the plan card was NOT delivered as an image. The \
         renderer rejected it while the card was being refreshed, so the user sees a ⚠️ \
         failure block in the diagram's place — not the diagram:\n{quoted}\n\
         {rules}\n\
         The card is rendered from the stored plan document, so re-emitting the fence in a \
         reply will NOT fix it. Update the plan document's fence so the next card refresh \
         renders it — keep everything else in the document as it was.]"
    )
}

// ── Shared variation directive (#32) ──
//
// Born from the 2026-08-29 incident: a ship call recurred through the
// loop-guard ladder (nudge at 3-in-8, break at 4-in-8) and the turn broke
// silently. The reason the call failed sat in the first tool result — the
// work had already been done by a sibling lane — but no guard message made
// the model read it and act on it. The directive is that missing instruction,
// stated once so every loop-breaker that fires on a recurring call teaches
// the same lesson in the same words. Callers keep their own mechanism
// sentence and compose this around it; the shared part is the behavioural
// core (read the result, verify state, vary or report completion).

/// The behavioural core shared by every guard that fires on a recurring
/// call (#32): stop re-issuing, read the result already in hand, verify
/// current state, then vary the action or report completion.
///
/// Pure so the wording is testable without a provider.
pub fn variation_directive() -> &'static str {
    "Do not re-issue the same call. Read the reason in the result you already have: it often \
     says the work is already done or the input is wrong. Verify current state before acting \
     again, then take a genuinely different action — different flags, a different command, or \
     report completion if there is nothing left to do."
}

// ── Mid-turn delegation nudge (#920) ──
//
// Rule 26 tells a session to spawn a child once a turn passes ten tool calls.
// It is a PREDICTIVE rule: it asks the model to estimate the size of work it
// has not started yet. Measured over the 24h after the rule was last rewritten
// (`tool_executions` grouped by `message_id`), compliance collapses exactly at
// the band the rule names — 117 turns of 10-14 tool calls produced ZERO
// spawns, and 221 turns of 15-29 produced four. The instruction is loaded and
// readable; the failure is timing, not wording. A session cannot count its own
// tool calls, so the only moment it could obey is a moment it cannot perceive.
//
// So the harness says it instead, at the instant it becomes true. Same shape as
// the repeat correction and the intra-turn time marker beside it: one message
// injected after tool results, never a suppressed call and never a turn end.

/// Tool calls after which the first delegation nudge fires. Deliberately the
/// same number as rule 26's own `>= 10`, so the harness and the written law
/// cannot drift apart.
pub(crate) const DELEGATION_NUDGE_AT: usize = 10;

/// Tool calls after which the firmer nudge fires. A turn this long is holding
/// far more than one context should, whatever it is doing.
pub(crate) const DELEGATION_NUDGE_AGAIN_AT: usize = 25;

/// Which delegation nudge a turn has earned, as a tier: `0` none, `1` the
/// threshold nudge, `2` the firm one. Pure so the decision is testable without
/// driving a provider.
///
/// `already_fired` is the highest tier already emitted this turn, so each tier
/// fires once and a turn that keeps working is never re-nagged. A turn that has
/// already spawned has taken the advice — telling it again is noise on top of
/// work in progress, so it returns `already_fired` unchanged.
pub(crate) fn delegation_nudge_tier(
    tools_done: usize,
    spawned_this_turn: bool,
    already_fired: u8,
) -> u8 {
    if spawned_this_turn {
        return already_fired;
    }
    if tools_done >= DELEGATION_NUDGE_AGAIN_AT && already_fired < 2 {
        return 2;
    }
    if tools_done >= DELEGATION_NUDGE_AT && already_fired < 1 {
        return 1;
    }
    already_fired
}

/// The message itself. It names the count the model cannot see, and it keeps
/// the inline case legitimate: a deep task whose next step genuinely needs the
/// context already built is the one reading that must not be talked out of.
/// Without that clause the nudge becomes a blanket order to delegate, which is
/// the opposite failure — spawning children for one-line edits.
pub(crate) fn delegation_nudge(tools_done: usize, tier: u8) -> String {
    if tier >= 2 {
        format!(
            "[System: {tools_done} tool calls in this turn — well past what one context should \
             carry. If any remaining part of this work does not need the context you have built \
             (research, a bulk file pass, a separate code change), hand it to spawn_agent now \
             with a prompt carrying what the child needs, and let it run in the background while \
             you continue here.]"
        )
    } else {
        format!(
            "[System: {tools_done} tool calls in this turn. Before the next one, weigh the \
             remaining work: if it is independent of the context you have built (multi-source \
             research, a bulk file pass, a code change across several files), spawn_agent it and \
             keep this turn free. Stay inline when the next step genuinely needs what you have \
             already read, and do not spawn for a single command or one file.]"
        )
    }
}

// ── Mid-run progress nudge for sub-agents (#1245) ──
//
// `report_progress` is the only channel a child has to its parent while it is
// still working, and measured over seven days on the live box it is used 196
// times across 92 of 172 children — 2.13 calls per child over a whole life.
// That is one line near the start and then silence, and the silence covers
// exactly the stretch a parent wants to see. The prose half was already fixed
// (#984): the answer channel carries a cadence clause telling a child to add a
// line before its final message. That clause fires at the END of a run, the
// least useful moment, because the parent is about to receive the result
// anyway.
//
// Nothing nudged the child DURING the run. This does, on the same mechanism as
// the delegation nudge above: a count the model cannot observe itself, said
// out loud at the instant it becomes true. The counter is in-memory and reset
// by the child's own `report_progress`, so the nudge never asks twice for work
// it has already reported, and no ledger is read per iteration.

/// Completed tool calls, since the child's last `report_progress`, after which
/// the first progress nudge fires.
pub(crate) const PROGRESS_NUDGE_AT: usize = 15;

/// The same count at which the firmer nudge fires. A child this far past its
/// last report has gone quiet for a long stretch of real work.
pub(crate) const PROGRESS_NUDGE_AGAIN_AT: usize = 30;

/// Which progress nudge a child has earned, as a tier: `0` none, `1` the
/// threshold nudge, `2` the firm one. Pure so the decision is testable without
/// driving a provider or a live loop.
///
/// `already_fired` is the highest tier already emitted since the last report,
/// so each tier fires once and a child that keeps working is never re-nagged on
/// every iteration. It mirrors [`delegation_nudge_tier`] exactly, with the
/// reset expressed by the caller: a `report_progress` zeroes both the count and
/// this tier, so a child that has just spoken starts over at `0`.
pub(crate) fn progress_nudge_tier(tools_since_report: usize, already_fired: u8) -> u8 {
    if tools_since_report >= PROGRESS_NUDGE_AGAIN_AT && already_fired < 2 {
        return 2;
    }
    if tools_since_report >= PROGRESS_NUDGE_AT && already_fired < 1 {
        return 1;
    }
    already_fired
}

/// The turn-scoped state the child progress nudge carries, and the ONE place
/// its per-batch arithmetic lives (#1245, #1247).
///
/// Pure and `Copy`, so the loop mutates it in place and a test can replay a
/// whole run through the SAME code the loop runs. That matters more than it
/// looks: the acceptance criteria for this mechanism are stated as sequences
/// ("nudged at 15, again at 30"; "a report resets both counters"), and a test
/// that re-implemented the arithmetic would pass while the loop did something
/// else.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct ProgressNudgeState {
    /// Completed tool calls since the child's last `report_progress`.
    pub(crate) since_report: usize,
    /// Highest tier already emitted since that report.
    pub(crate) fired: u8,
}

impl ProgressNudgeState {
    /// Advance by one tool batch and answer the tier to emit.
    ///
    /// `batch_calls` is how many calls the batch contained; `reported` whether
    /// it contained a `report_progress` at all (name-only: a report that
    /// errored still counts as having spoken).
    ///
    /// A report zeroes BOTH counters for the whole batch — its own call is not
    /// unreported work — and answers `0`. Otherwise the batch's calls
    /// accumulate and the answer is the tier earned by THIS batch, already
    /// recorded in `fired` so it can never fire twice: `1` at
    /// [`PROGRESS_NUDGE_AT`], `2` at [`PROGRESS_NUDGE_AGAIN_AT`], `0` when this
    /// batch earned nothing new.
    pub(crate) fn advance(&mut self, batch_calls: usize, reported: bool) -> u8 {
        if reported {
            self.since_report = 0;
            self.fired = 0;
            return 0;
        }
        self.since_report = self.since_report.saturating_add(batch_calls);
        let tier = progress_nudge_tier(self.since_report, self.fired);
        if tier > self.fired {
            self.fired = tier;
            tier
        } else {
            0
        }
    }
}

/// The message itself. It names the count the child cannot see and what the
/// parent can and cannot observe, because the failure is not laziness — a child
/// mid-run believes its work is visible, and the ledger is the only part that
/// is.
///
/// Tier 2 carries the same escape hatch every other correction in this module
/// does: a child genuinely at the end of its work is not forced into a
/// pointless call to satisfy a counter.
pub(crate) fn progress_nudge(tools_since_report: usize, tier: u8) -> String {
    if tier >= 2 {
        format!(
            "[System: {tools_since_report} tool calls since your last report_progress. Your \
             parent can only see your ledger, not your work — from its side this run has been \
             silent for a long stretch, and a parent that cannot see progress cannot steer it. \
             Add one line now: what you have finished, and what you are doing next.{FINISHED_ESCAPE}]"
        )
    } else {
        format!(
            "[System: {tools_since_report} tool calls since your last report_progress. Your \
             parent can only see your ledger, not your work — one line now (what you finished, \
             what you are doing next) is the whole difference between a run it can steer and one \
             that arrives opaque at the end.]"
        )
    }
}
