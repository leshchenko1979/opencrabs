//! Where a background-task completion is delivered (#940, #1036).
//!
//! Delivery is keyed by SESSION, never by whichever surface happened to run
//! the command. Every surface builds its own manager from its own enqueue
//! callback, so routing by the executing service sent a channel-bound session
//! driven from the TUI back to the TUI, and the channel that asked for the
//! work never heard the answer.
//!
//! Split out of the task manager because none of it knows anything about
//! tasks: it is a session-to-callback registry that spawning, sub-agents and
//! restart recovery all consult. Keeping it next to spawning meant three
//! unrelated concerns shared one file and one set of locks to reason about.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use uuid::Uuid;

use super::types::{MessageEnqueueCallback, MessageQueueCallback, QueuedUserMessage};

/// Where a session's background-task completion must be delivered, keyed by
/// session rather than by whichever surface happened to run the command.
///
/// Every surface builds its own `BackgroundTaskManager` from its own enqueue
/// callback, so the completion used to follow the *executing* service. A
/// channel-bound session driven from the TUI therefore reported back to the
/// TUI, and the channel that started the work never heard the answer (#940).
/// A channel registers its session here when it binds one; the manager
/// consults this first and only falls back to its own callback when nothing
/// claims the session (a genuinely TUI-local or CLI-local session).
static SESSION_ROUTES: Mutex<Option<HashMap<Uuid, MessageEnqueueCallback>>> = Mutex::new(None);

/// Bind `session_id`'s background-task completions to `enqueue`.
///
/// Idempotent: re-binding the same session replaces the route, which is what
/// a reconnect or a bot restart needs.
pub fn register_session_route(session_id: Uuid, enqueue: MessageEnqueueCallback) {
    match SESSION_ROUTES.lock() {
        Ok(mut guard) => {
            guard
                .get_or_insert_with(HashMap::new)
                .insert(session_id, enqueue.clone());
            // Startup recovery runs before any channel connects, so this
            // session may already have reports waiting for someone to claim
            // it. Hand them over now that there is somewhere to send them
            // (#1037). Done after the insert so the route is live first.
            super::restart_recovery::claim_session(session_id, &enqueue);
        }
        Err(e) => {
            // Worth saying out loud: without the route this session's next
            // background completion silently goes to the wrong surface.
            tracing::error!(
                target: "background_task",
                "Could not register resume route for session {session_id}: {e}"
            );
        }
    }
}

/// Who should receive `session_id`'s completion: the surface that claimed the
/// session, falling back to `executing` when nothing did.
///
/// The whole fix in one line — pick by session, never by who ran the command —
/// so it is a pure function and directly testable. Test-only since fork #19:
/// production delivery now flows through [`deliver_to_session`], but the
/// pre-#19 routing suites still exercise these semantics directly (#22).
#[cfg(test)]
pub fn resolve_route(
    session_id: Uuid,
    executing: &MessageEnqueueCallback,
) -> MessageEnqueueCallback {
    if let Some(route) = session_route(session_id) {
        return route;
    }
    // A session recovery revived from a channel is NOT local, however it
    // looks from here: it simply has not been claimed yet, because recovery
    // bypasses the ingress handlers where claiming happens. Falling back to
    // the executing surface delivered its completion into a daemon's unread
    // TuiEvent channel, and under the TUI into the wrong window entirely
    // (#1206). Park it for the channel that owns it instead.
    if super::restart_recovery::awaits_channel_route(session_id) {
        return super::restart_recovery::parking_route();
    }
    executing.clone()
}

/// The surface this process booted on, used when no channel claims a session.
///
/// `spawn_command` carries the executing service's callback on the manager, so
/// it always has a fallback. A sub-agent has no such handle — it is reached
/// from a tool with no service context — so the local surface is registered
/// once at startup and resolved on demand instead (#1036).
#[derive(Clone)]
enum LocalRouteDestination {
    Interactive(MessageEnqueueCallback),
    Parking(MessageEnqueueCallback),
}

static LOCAL_ROUTE: Mutex<Option<LocalRouteDestination>> = Mutex::new(None);

/// Test-only reset for the process-global [`LOCAL_ROUTE`].
///
/// The routing tests register a route and never clear it, and every
/// `src/tests/*_test.rs` shares one test binary, so a test asserting a
/// `Delivery::NoRoute` verdict would race them and flake on test order (#437).
///
/// Callers must hold the route-table test lock — `test_guard()` in
/// `restart_recovery` — rather than a lock of their own: it is the single
/// domain every route-touching suite already takes, and it also clears the
/// channel-owned set, so a suite with its own lock would neither serialize
/// against it nor start from a clean owner (#1206).
#[cfg(test)]
pub fn clear_local_route() {
    *LOCAL_ROUTE.lock().unwrap_or_else(|e| e.into_inner()) = None;
}

/// Record the booting surface as the fallback destination. Called once per
/// process start; re-registering replaces it.
pub fn register_local_route(enqueue: MessageEnqueueCallback) {
    match LOCAL_ROUTE.lock() {
        Ok(mut guard) => *guard = Some(LocalRouteDestination::Interactive(enqueue)),
        Err(e) => {
            // Without it, a sub-agent finishing on a session no channel owns
            // has nowhere to report and its output is dropped.
            tracing::error!(
                target: "background_task",
                "Could not register the local delivery route: {e}"
            );
        }
    }
}

/// Record that the booting surface has no interactive event loop and falls back
/// to parking for channel-owned sessions (#88).
pub fn register_headless_parking_route(enqueue: MessageEnqueueCallback) {
    match LOCAL_ROUTE.lock() {
        Ok(mut guard) => *guard = Some(LocalRouteDestination::Parking(enqueue)),
        Err(e) => {
            tracing::error!(
                target: "background_task",
                "Could not register the headless parking route: {e}"
            );
        }
    }
}

/// Is `session_id` mid-turn right now?
///
/// Channels that expose turn state (telegram's #501/#845 gate) register a
/// probe beside their delivery route; surfaces without one simply don't,
/// which the gate below reads as "unknown" and fails open — a headless
/// session must stay notifyable. The probe captures an `Arc` of the channel
/// state, so it stays valid across route re-binds and reconnects.
pub type TurnProbe = Arc<dyn Fn() -> bool + Send + Sync>;

/// Per-session in-flight probes, keyed like [`SESSION_ROUTES`].
static TURN_PROBES: Mutex<Option<HashMap<Uuid, TurnProbe>>> = Mutex::new(None);

/// Register (or replace) the in-flight probe for `session_id`.
pub fn register_turn_probe(session_id: Uuid, probe: TurnProbe) {
    match TURN_PROBES.lock() {
        Ok(mut guard) => {
            guard
                .get_or_insert_with(HashMap::new)
                .insert(session_id, probe);
        }
        Err(e) => {
            tracing::error!(
                target: "background_task",
                "Could not register the in-flight probe for session {session_id}: {e}"
            );
        }
    }
}

/// The session's in-flight probe, if its channel registered one.
pub(crate) fn turn_probe(session_id: Uuid) -> Option<TurnProbe> {
    match TURN_PROBES.lock() {
        Ok(guard) => guard.as_ref()?.get(&session_id).cloned(),
        Err(e) => {
            tracing::error!(
                target: "background_task",
                "Could not read the in-flight probe for session {session_id}: {e}"
            );
            None
        }
    }
}

/// True while ANY registered session is mid-turn (#522 AFK gate).
///
/// Probes are CLONED out under the registry lock and CALLED after it is
/// released: each probe takes its own channel's lock (telegram's
/// `active_turns`), so calling one while holding `TURN_PROBES` would order the
/// two locks against each other.
///
/// A poisoned registry reads as BUSY, not idle: a spurious "busy" costs at most
/// one `max_delay` deferral of a housekeeping tick, whereas a spurious "idle"
/// stalls a live turn on a 16 s Store-mutex hold.
pub(crate) fn any_turn_in_flight() -> bool {
    let probes: Vec<TurnProbe> = match TURN_PROBES.lock() {
        Ok(guard) => guard
            .as_ref()
            .map(|m| m.values().cloned().collect())
            .unwrap_or_default(),
        Err(e) => {
            tracing::error!(target: "background_task", "Could not read turn probes: {e}");
            return true;
        }
    };
    probes.into_iter().any(|p| p())
}

/// Instant of the last observed fleet activity: an in-flight turn OR any
/// inbound message (#522 owner refinement). `None` until seeded or noted.
///
/// One clock for the whole process, deliberately: the reclaim tick needs a
/// "is anyone using this daemon right now" answer, and per-chat granularity
/// would buy nothing a housekeeping tick can spend. The cost is that traffic in
/// ANY chat the bot can see defers the reclaim for every chat, bounded by
/// `MEMORY_RECLAIM_MAX_DELAY`.
static LAST_ACTIVITY: Mutex<Option<Instant>> = Mutex::new(None);

/// Note fleet activity — resets the AFK clock.
///
/// Two writers: the reclaim ticker (a turn is in flight) and every inbound
/// channel message. The channel writer is what makes a group message from
/// another member — one that starts no turn — count as activity.
pub fn note_activity() {
    if let Ok(mut guard) = LAST_ACTIVITY.lock() {
        *guard = Some(Instant::now());
    }
}

/// Last activity instant, or `None` when the clock was never seeded or the lock
/// is unreadable. A caller reads `None` as "just active", i.e. it DEFERS — the
/// same fail-BUSY policy as [`any_turn_in_flight`].
pub fn last_activity() -> Option<Instant> {
    LAST_ACTIVITY.lock().ok().and_then(|g| *g)
}

/// Does the session still own the channel it was bound to?
///
/// A channel session can be REPLACED on its chat/topic — the idle-timeout
/// reset archives the old session and creates a successor for the same
/// topic — while its delivery route stays registered (routes are keyed by
/// session UUID and never evicted). Without a gate, any push then wakes the
/// replaced session and it posts into a conversation a different session now
/// owns (fork #17). Channels that track ownership register a probe beside
/// their delivery route; surfaces without one simply don't, which the gate
/// below reads as "unknown" and fails open — same posture as the in-flight
/// probe: the gate must never make a surface unnotifyable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChannelOwnership {
    /// The session's bound chat/topic still resolves back to it.
    Owned,
    /// A DIFFERENT session now occupies the bound chat/topic.
    Occupied { occupant: Uuid },
    /// No binding recorded (or the channel does not track ownership).
    Unknown,
}

pub type ChannelOwnerProbe = Arc<dyn Fn() -> ChannelOwnership + Send + Sync>;

/// Per-session channel-ownership probes, keyed like [`SESSION_ROUTES`].
static CHANNEL_OWNER_PROBES: Mutex<Option<HashMap<Uuid, ChannelOwnerProbe>>> = Mutex::new(None);

/// Register (or replace) the channel-ownership probe for `session_id`.
pub fn register_channel_owner_probe(session_id: Uuid, probe: ChannelOwnerProbe) {
    match CHANNEL_OWNER_PROBES.lock() {
        Ok(mut guard) => {
            guard
                .get_or_insert_with(HashMap::new)
                .insert(session_id, probe);
        }
        Err(e) => {
            tracing::error!(
                target: "background_task",
                "Could not register the channel-ownership probe for session {session_id}: {e}"
            );
        }
    }
}

/// The session's channel-ownership probe, if its channel registered one.
fn channel_owner_probe(session_id: Uuid) -> Option<ChannelOwnerProbe> {
    match CHANNEL_OWNER_PROBES.lock() {
        Ok(guard) => guard.as_ref()?.get(&session_id).cloned(),
        Err(e) => {
            tracing::error!(
                target: "background_task",
                "Could not read the channel-ownership probe for session {session_id}: {e}"
            );
            None
        }
    }
}

/// True when any channel registered an ownership probe for `session_id` and
/// that probe no longer reads `Unknown` (#1773, per-session channel
/// awareness for the capabilities preamble). A failed probe read counts as
/// NOT bound: a missing capabilities block is cosmetic, a false one is not.
pub(super) fn session_is_channel_bound(session_id: Uuid) -> bool {
    match channel_owner_probe(session_id) {
        Some(probe) => !matches!(probe(), ChannelOwnership::Unknown),
        None => false,
    }
}

/// What happened to a message handed to [`deliver_to_session`].
///
/// A bare bool used to be enough, because the only two outcomes were "went
/// out" and "nothing could take it". Parking added a third (#1206), and it
/// reads as failure to a bool caller even though the message is safe and
/// will leave on the next claim. `session_notify` reported exactly that as
/// "no live route for this session", which is the opposite of what happened.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Delivery {
    /// Handed to the surface that owns the session, or to the local one.
    Delivered,
    /// Held for a channel that has not claimed the session yet. Not lost.
    Parked,
    /// Nothing can receive it at this instant. Since #1056 it is PERSISTED as
    /// a durable twin rather than dropped, so it leaves when a route appears;
    /// the verdict still reports the immediate outcome honestly, which is what
    /// a caller logging it needs to know.
    NoRoute,
    /// The target is mid-turn and the caller did not ask to interrupt
    /// (fork #13). Nothing was delivered; the sender retries when the
    /// target goes idle, or resends with `interrupt` set. When the
    /// refusal follows a redirect (fork #19), `redirected_to` names the
    /// occupant that is mid-turn — the message WOULD have gone there, and
    /// will once it goes idle or `interrupt` is set.
    RefusedInFlight { redirected_to: Option<Uuid> },
    /// The target no longer owns its channel — a different session now
    /// occupies the chat/topic it was bound to (fork #17). Instead of
    /// refusing, the message was REDIRECTED to the occupant `to`, with a
    /// provenance frame so the successor does not adopt a dead session's
    /// task as its own (fork #19).
    Redirected { to: Uuid },
}

/// Deliver `msg` to whoever owns `session_id`, falling back to the booting
/// surface, parking it when a channel owns the session but has not claimed it.
///
/// `interrupt` is the failsafe valve (fork #13): a push into a streaming turn
/// arrives in the receiver's context as a bare user message — receivers
/// task-switch or skim past it. Unless the sender explicitly asked to
/// interrupt, delivery is refused while the target is mid-turn. Unknown turn
/// state (no probe registered) delivers: the gate must never make a surface
/// unnotifyable.
///
/// The channel-ownership gate runs OUTERMOST (fork #17): it guards WHO owns
/// the conversation, not the target's turn state, so `interrupt` does not
/// override it. Unknown ownership (no probe, or no binding recorded) fails
/// open, same posture as the turn gate.
///
/// Occupied no longer REFUSES (fork #19): the replaced session's message is
/// nobody's fault, and retrying a session that no longer owns its channel
/// never fixes it. Instead the message is REDIRECTED to the occupant — the
/// session that owns the channel now — with a provenance frame prefixed to
/// its context text so the successor does not mistake it for its own task.
/// The redirect follows the occupant chain up to a hop cap (cycle insurance:
/// an occupant can itself be replaced mid-flight) and parks past the cap —
/// held, never dropped. The original `interrupt` flag is then honored
/// against the FINAL target: a redirect landing on a mid-turn occupant is
/// still gated by the sender's original intent.
pub fn deliver_to_session(session_id: Uuid, msg: QueuedUserMessage, interrupt: bool) -> Delivery {
    // Channel-ownership gate, outermost (fork #17). Occupied → redirect to
    // the occupant (fork #19), with provenance framing once per chain and a
    // hop cap so a replacing chain (A replaced B replaced C…) cannot loop.
    const REDIRECT_HOP_CAP: usize = 3;
    let mut target = session_id;
    let mut hops: usize = 0;
    let mut msg = msg;
    loop {
        if let Some(probe) = channel_owner_probe(target)
            && let ChannelOwnership::Occupied { occupant } = probe()
        {
            if hops >= REDIRECT_HOP_CAP {
                // Cycle insurance exhausted: park rather than loop. The
                // message is safe and leaves when a channel claims it.
                tracing::warn!(
                    target: "background_task",
                    "Redirect cap hit for session {session_id}: its channel-owner chain \
                     (ending at session {occupant}) did not stabilise after {hops} hops; \
                     parking instead of delivering"
                );
                super::restart_recovery::parking_route()(target, msg);
                return Delivery::Parked;
            }
            hops += 1;
            tracing::info!(
                target: "background_task",
                "Redirecting delivery for session {target}: its channel is occupied by \
                 session {occupant} (hop {hops}); delivering to the new owner"
            );
            if hops == 1 {
                // Provenance framing (#19): the successor must know this
                // message was written for the session that lost the
                // channel, not for itself. Framed once, against the ORIGINAL
                // target, so a multi-hop chain does not stack frames.
                msg.context_text = format!(
                    "[redirected — originally for session {session_id}, which no longer \
                     owns this channel] {}",
                    msg.context_text
                );
            }
            target = occupant;
            continue;
        }
        break;
    }
    // Mid-turn gate (fork #13), honored against the FINAL target: a redirect
    // can land on an occupant that is mid-turn, and the sender's original
    // `interrupt` flag travels with the message. Refuse with the redirect
    // context attached so the sender hears where the message WOULD have gone.
    if !interrupt && turn_probe(target).is_some_and(|probe| probe()) {
        tracing::info!(
            target: "background_task",
            "Refusing delivery to session {target}: mid-turn and interrupt not set"
        );
        return Delivery::RefusedInFlight {
            redirected_to: (hops > 0).then_some(target),
        };
    }
    if let Some(route) = session_route(target) {
        // Retire the durable twin at the delivery chokepoint itself (#111
        // follow-up, Part A): every successful route clears its own row,
        // instead of relying on each consume site to remember.
        //
        // ORDER IS THE FIX (#439/#366, shape A): the delivery is issued first,
        // the delete follows it. `route` takes `msg` by value, so the clear
        // reads a clone — cheap against a row that would otherwise outlive its
        // own delivery and be re-pushed at every boot.
        route(target, msg.clone());
        super::notify_queue::clear_on_delivery(target, &msg);
        return if hops > 0 {
            Delivery::Redirected { to: target }
        } else {
            Delivery::Delivered
        };
    }
    // Same reasoning as `resolve_route`: an unclaimed session that recovery
    // knows came from a channel must wait for that channel, not be handed to
    // whatever this process booted on (#1206).
    if super::restart_recovery::awaits_channel_route(target) {
        super::restart_recovery::parking_route()(target, msg);
        return Delivery::Parked;
    }
    let local = match LOCAL_ROUTE.lock() {
        Ok(guard) => guard.clone(),
        Err(e) => {
            tracing::error!(
                target: "background_task",
                "Could not read the local delivery route for session {target}: {e}"
            );
            None
        }
    };
    match local {
        Some(LocalRouteDestination::Interactive(route)) => {
            // Same chokepoint rule as the `session_route` arm above (#111
            // follow-up, Part A): a local delivery retires its durable twin —
            // and the same order binds (#439/#366, shape A): issue the
            // delivery, then clear the row that delivery replaces.
            route(target, msg.clone());
            super::notify_queue::clear_on_delivery(target, &msg);
            if hops > 0 {
                Delivery::Redirected { to: target }
            } else {
                Delivery::Delivered
            }
        }
        Some(LocalRouteDestination::Parking(route)) => {
            // In headless mode, falling back to parking route means the session
            // is not actively being processed by a local interactive UI.
            // Awaiting channel sessions park honestly (#88).
            route(target, msg);
            Delivery::Parked
        }
        None => {
            // #1056: nothing can receive this now, but "no route" is not the
            // same as "nobody wants it". A session whose channel has not been
            // claimed yet (or whose claiming surface died with the process)
            // has no route at this instant and will have one later — so the
            // message is persisted as the durable twin of a park rather than
            // dropped. Persisted under `target`, not the function's
            // `session_id`: the redirect chain above may have moved the
            // message to an occupant, and filing the row against the original
            // id would leave it waiting on a session that is not its
            // addressee. `notify_queue`'s hourly retry drains it once the
            // route exists.
            super::notify_queue::persist(target, &msg);
            tracing::error!(
                target: "background_task",
                "Nothing can receive a message for session {target}; persisted for retry: {}",
                msg.display_text
            );
            Delivery::NoRoute
        }
    }
}

/// The surface that owns `session_id`'s completions, if one claimed it.
pub fn session_route(session_id: Uuid) -> Option<MessageEnqueueCallback> {
    match SESSION_ROUTES.lock() {
        Ok(guard) => guard.as_ref()?.get(&session_id).cloned(),
        Err(e) => {
            tracing::error!(
                target: "background_task",
                "Could not read resume route for session {session_id}: {e}"
            );
            None
        }
    }
}

/// Claim `session_id`'s background-task completions for a channel.
///
/// Every channel handler did this inline, with four copies of the same
/// rationale comment above four copies of the same `if let`. `enqueue` is
/// `None` on a surface with no enqueue callback wired, which is simply nothing
/// to claim with. Idempotent, so calling it on every inbound message is free.
pub fn claim_for_channel(session_id: Uuid, enqueue: Option<MessageEnqueueCallback>) {
    if let Some(enqueue) = enqueue {
        register_session_route(session_id, enqueue);
    }
}

/// A surface's direct per-session queue drain: take EVERYTHING queued for the
/// session and return it as one joined message, or `None` when nothing waits.
///
/// Same contract as [`MessageQueueCallback`](super::types::MessageQueueCallback)
/// minus the async wrapper. A drain takes the whole stack because the tool loop
/// calls its callback once per round-end (#1837), so a one-item pop would turn a
/// burst into N injections.
pub type QueueDrain = Arc<dyn Fn(Uuid) -> Option<QueuedUserMessage> + Send + Sync>;

/// Registered drains, keyed by surface name so a re-registration (a channel
/// restart, a reconnect) REPLACES rather than accumulates.
static QUEUE_DRAINS: Mutex<Vec<(&'static str, QueueDrain)>> = Mutex::new(Vec::new());

/// Register (or replace) `name`'s per-session drain.
///
/// The drain side of [`SESSION_ROUTES`]: that table decides where a completion
/// is DELIVERED, this one decides where a mid-turn message is COLLECTED FROM.
/// Both exist because a session's traffic is a property of the SESSION, never of
/// whichever surface's agent happens to be running the turn.
pub fn register_queue_drain(name: &'static str, drain: QueueDrain) {
    match QUEUE_DRAINS.lock() {
        Ok(mut drains) => {
            if let Some(slot) = drains.iter_mut().find(|(n, _)| *n == name) {
                slot.1 = drain;
            } else {
                drains.push((name, drain));
            }
        }
        Err(e) => {
            // Without the registration this surface's queued messages are
            // invisible to a turn running on any other surface's agent — the
            // whole of #1134.
            tracing::error!("Could not register the {name} queue drain: {e}");
        }
    }
}

/// Drain every surface EXCEPT `own` for `session_id` (#1134).
///
/// A surface's queue callback drains its own map first, then asks here, so a
/// turn running on the WRONG surface's agent for a session still reaches that
/// session's queue. Boot recovery is the measured instance: it resumes every
/// interrupted turn on the TUI agent, so a resumed Telegram turn consulted the
/// TUI map and found nothing while the inbound message sat in
/// `TelegramState::pending_reactions` until turn end (93 min, 2026-11-30).
///
/// `own` is the caller's registered name and is SKIPPED, which is what keeps a
/// callback from re-entering itself. Each registered drain is a direct map
/// operation, never a composed callback, so consulting the table cannot recurse.
///
/// Drains are cloned out under the registry lock and called after it is
/// released: each takes its own surface's queue lock, so calling one while
/// holding `QUEUE_DRAINS` would order two unrelated locks against each other.
///
/// The first surface holding anything wins for this round; the tool loop calls
/// the callback again at the next round-end, so a second surface's backlog is
/// injected then rather than lost.
pub fn drain_other_surfaces(session_id: Uuid, own: &'static str) -> Option<QueuedUserMessage> {
    let drains: Vec<(&'static str, QueueDrain)> = match QUEUE_DRAINS.lock() {
        Ok(drains) => drains
            .iter()
            .filter(|(name, _)| *name != own)
            .map(|(name, drain)| (*name, drain.clone()))
            .collect(),
        Err(e) => {
            tracing::error!("Could not read the queue drains: {e}");
            return None;
        }
    };
    drains.into_iter().find_map(|(_, drain)| drain(session_id))
}

/// Held for the duration of a test that consults [`QUEUE_DRAINS`] (#1134).
///
/// Both guards are held, not just the drain lock: `drain_reaction` calls
/// `notify_queue::clear_on_delivery`, which reaches the parked-queue state
/// `restart_recovery::test_guard` serializes — and the suites that register a
/// telegram drain take THAT lock, so holding it here is what makes this suite
/// mutually exclusive with them. Acquisition order is always parked → drains
/// and nothing takes them the other way, so the pair cannot deadlock.
#[cfg(test)]
pub(crate) struct QueueDrainTestGuard {
    _drains: std::sync::MutexGuard<'static, ()>,
    _parked: std::sync::MutexGuard<'static, ()>,
}

/// Serialize tests that touch [`QUEUE_DRAINS`], and start each from an EMPTY
/// table (#1134).
///
/// The table is keyed by surface NAME, so a sibling suite's `"telegram"`
/// registration would otherwise answer this suite's fall-through query with a
/// foreign, empty queue — and the failure lands in whichever test happened to
/// be running. Same shape #1206 fixed for the parked queue: the lock lives
/// beside the state it guards. Production never calls this.
#[cfg(test)]
pub(crate) fn queue_drain_test_guard() -> QueueDrainTestGuard {
    static TEST_LOCK: Mutex<()> = Mutex::new(());
    let parked = super::restart_recovery::test_guard();
    let drains = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    if let Ok(mut registered) = QUEUE_DRAINS.lock() {
        registered.clear();
    }
    QueueDrainTestGuard {
        _drains: drains,
        _parked: parked,
    }
}

/// The TUI's name in [`QUEUE_DRAINS`]: a TUI turn drains its own map directly
/// and skips itself here, and any other surface's turn drains it by this name.
pub const TUI_SURFACE: &str = "tui";

/// The TUI's mid-turn queue callback, made surface-aware (#1134).
///
/// Drains the caller's own `App::queued_messages` entry FIRST — unchanged
/// behaviour for every TUI turn, and the regression this must not touch — then
/// falls through to [`drain_other_surfaces`]. That fall-through is the fix: a
/// turn running on the TUI agent for a CHANNEL-bound session (boot recovery
/// resumes every interrupted turn there, `src/cli/ui.rs`) finds the channel's
/// queued messages instead of an empty TUI map.
///
/// The two halves are joined SEPARATELY by `QueuedUserMessage::join`: collapsing
/// a synthetic entry's full context into its display text published a
/// background task's whole `[System: ...]` block into the transcript (#765).
pub fn tui_queue_callback(
    queued_messages: Arc<Mutex<HashMap<Uuid, Vec<QueuedUserMessage>>>>,
) -> MessageQueueCallback {
    // Register the map as a drain source first, so a turn running on ANOTHER
    // surface's agent for a TUI-owned session reaches it (the mirror of the
    // fix above). Registering here rather than at the boot site means the two
    // cannot be wired apart.
    let for_other_surfaces = queued_messages.clone();
    register_queue_drain(
        TUI_SURFACE,
        Arc::new(move |session_id| drain_tui_queue(&for_other_surfaces, session_id)),
    );
    Arc::new(move |session_id| {
        let queued_messages = queued_messages.clone();
        Box::pin(async move {
            drain_tui_queue(&queued_messages, session_id)
                .or_else(|| drain_other_surfaces(session_id, TUI_SURFACE))
        })
    })
}

/// Take everything `session_id` has queued in the TUI map, as one joined
/// message. `None` when nothing (or nothing non-empty) is waiting.
fn drain_tui_queue(
    queued_messages: &Mutex<HashMap<Uuid, Vec<QueuedUserMessage>>>,
    session_id: Uuid,
) -> Option<QueuedUserMessage> {
    let mut map = queued_messages.lock().ok()?;
    let entry = map.get_mut(&session_id)?;
    if entry.is_empty() {
        map.remove(&session_id);
        return None;
    }
    let drained = std::mem::take(entry);
    map.remove(&session_id);
    QueuedUserMessage::join(&drained)
}
