//! Repaint a session's plan card when its plan changes anywhere (#1182).
//!
//! Before this, the card was refreshed only from the turn loop of the session
//! that owned it (`refresh_plan_card` at settle, and the mid-turn restick). That
//! is correct while the owner is the only writer, and it silently stops being
//! correct the moment a delegated sub-agent owns the checklist: the child
//! mutates the PARENT's plan from its own turn, in its own task, and nothing in
//! the parent's turn loop ever runs — so the user watches a card that is frozen
//! at the state it had when the child started, while the plan underneath it
//! moves.
//!
//! The plan store already publishes every save as a channel-agnostic
//! [`PlanChanged`](crate::utils::plan_files::PlanChanged) event. This module is
//! the Telegram subscriber: one process-wide task, started at boot beside the
//! await sweep, that turns an event into a card refresh for the session the
//! event names.
//!
//! Two properties keep it cheap and safe:
//!
//! - **Only tracked cards are refreshed.** A session with no card in the map or
//!   the durable store has nothing on screen, and `refresh_plan_card` would
//!   POST one — inventing a card for a conversation that never showed a plan.
//!   [`TelegramState::plan_card`] rehydrates from the store, so a card posted by
//!   a previous process still counts as tracked.
//! - **The existing gates still apply.** `refresh_plan_card` checks the
//!   per-session flood backoff and compares the rendered signature, so a refresh
//!   that would not change the card costs zero API calls. A burst of saves
//!   therefore collapses into one edit without this module needing a debounce of
//!   its own.

use std::sync::Arc;
use std::sync::Weak;

use crate::brain::agent::AgentService;
use crate::channels::telegram::TelegramState;
use crate::utils::plan_files::{PlanChangeKind, PlanChanged, subscribe_plan_changes};

/// Start the plan-card watcher for this process.
///
/// `agent` is a weak handle on purpose: the watcher outlives no service, and a
/// strong handle here would keep the whole agent (and its session map) alive
/// across a service swap. A missing upgrade is a no-op — the next event after
/// the swap resolves a fresh agent, and a card that misses one repaint is
/// repainted at the successor's next settle.
pub(crate) fn spawn(state: Arc<TelegramState>, agent: Weak<AgentService>) {
    let mut rx = subscribe_plan_changes();
    tokio::spawn(async move {
        loop {
            match rx.recv().await {
                Ok(first) => {
                    // Collapse a burst into one refresh per session. A single
                    // `plan start` can save more than once (InProgress before a
                    // spawn, then the verdict), and a fan-out saves once per
                    // child; refreshing per event would spend an API call per
                    // save to land the same final card.
                    let mut events = vec![first];
                    while let Ok(next) = rx.try_recv() {
                        events.push(next);
                    }
                    for event in dedupe_sessions(&events) {
                        apply(&state, &agent, event).await;
                    }
                }
                // The consumer fell behind and lost events. That is not an
                // error to report — it means "your view is stale", and the
                // recovery is one repaint, which is what the loop does next
                // time it is handed anything. The plan file is the truth.
                Err(tokio::sync::broadcast::error::RecvError::Lagged(skipped)) => {
                    tracing::debug!(
                        "Telegram plan watcher: lagged {skipped} plan change(s); \
                         the next event repaints from the file"
                    );
                }
                Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                    tracing::debug!("Telegram plan watcher: plan change channel closed");
                    return;
                }
            }
        }
    });
}

/// Turn one plan change into a card action for the session it names.
async fn apply(state: &Arc<TelegramState>, agent: &Weak<AgentService>, event: PlanChanged) {
    let session = event.session;
    // Nothing tracked ⇒ nothing on screen. Checked BEFORE resolving a bot or a
    // chat, so the common case of a plan changing in a session with no card
    // costs two map lookups and no network.
    if state.plan_card(session).await.is_none() {
        return;
    }
    let Some(chat_id) = state.session_chat(session).await else {
        return;
    };
    let chat = teloxide::types::ChatId(chat_id);
    let Some(bot) = state.bot().await else {
        return;
    };
    if matches!(event.kind, PlanChangeKind::Removed) {
        // A removed plan is a card that should disappear. The owner's own turn
        // removes it at settle; this covers the case where the removal happened
        // somewhere the owner's turn loop never sees (a delegated child
        // finishing the last row and the plan retiring).
        crate::channels::telegram::plan_card::remove_plan_card(&bot, chat, state, session).await;
        return;
    }
    let Some(agent) = agent.upgrade() else {
        return;
    };
    let thread_id =
        crate::channels::telegram::send::session_push_thread(state, session, chat_id).await;
    // The keyboard belongs to the plan state, not to this event: the same
    // resolution the flow chrome uses, so a card repainted by the watcher
    // carries exactly the buttons the owner's own settle would have given it.
    let (_, plan_kb) = crate::channels::telegram::flow_chrome::load_plan_state_section(
        session, /* turn_active = */ false,
    )
    .await;
    crate::channels::telegram::plan_card::refresh_plan_card(
        &bot, chat, thread_id, state, &agent, session, plan_kb,
    )
    .await;
}

/// Collapse a burst of events to one action per session.
///
/// Two rules, both about landing the FINAL state rather than replaying history:
/// first arrival fixes the position (so a session's card is touched once), and
/// the LAST event for that session decides the kind. Last-wins matters because a
/// burst can end in a removal — a delegated child finishing the last row retires
/// the plan, so the same session publishes `Saved` then `Removed`. Repainting on
/// the first event would resurrect a card that the plan file no longer backs.
///
/// Split out from [`apply`] so the collapsing rule is testable without a bot, a
/// chat, or a plan.
pub(crate) fn dedupe_sessions(events: &[PlanChanged]) -> Vec<PlanChanged> {
    let mut out: Vec<PlanChanged> = Vec::new();
    for e in events {
        match out.iter_mut().find(|prev| prev.session == e.session) {
            Some(prev) => *prev = *e,
            None => out.push(*e),
        }
    }
    out
}
