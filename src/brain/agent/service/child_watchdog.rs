//! Silence watchdog for child runs (#1056).
//!
//! A child that FINISHES always wakes its parent: `deliver_to_session(.., true)`
//! starts a new turn even hours later, even across a restart. The hole is the
//! child that NEVER finishes — no completion is ever generated, nothing is
//! delivered, and the parent's turn is long gone. The parent then hand-rolls a
//! `status` polling loop: the same bug with extra steps and a burned context.
//!
//! Nothing here terminates anything. The watchdog's only act is a NOTICE:
//! `cancel` stays a decision for the parent, and the notice names the one verb
//! that reaches the child — `tell` — plus what state it is in.
//!
//! Two facts shape the whole design:
//!
//! 1. **A child cannot report its own silence.** `report_progress` wakes a
//!    parent only for `Blocker | Question`; a wedged child emits nothing at all.
//!    So the observer has to be a daemon tick delivering on its own behalf.
//! 2. **There is no nudge primitive for a `Running` child.** `get_input_tx`'s
//!    channel is drained at exactly one place — the `AwaitingInput` park — so a
//!    message written while the child is `Running` sits unread. That is why the
//!    ladder has no nudge rung at all.
//!
//! The population comes from MEMORY, not from status files: a spawn writes no
//! `WorkStatus` record, so a file-keyed sweep would report a clean population
//! while a live child hung silently. Files stay the BOOT source — they answer
//! "what died while the process was down", which memory cannot. Memory answers
//! "what is quiet while it is up".
//!
//! # Why there is ONE loop and it reads EVERY manager (#1155)
//!
//! This module used to keep a single process-global `STATE` map and spawn one
//! loop per `SubAgentManager`. Both halves were wrong together, and the pair
//! produced silence rather than noise:
//!
//! * `register_core_agent_tools` mints a FRESH, empty manager on every call, so
//!   a multi-profile daemon held several — five were emitting passes on
//!   2026-12-01.
//! * `resolved_all()` reads that manager's own map and nothing else, so each
//!   loop could only ever see the children ITS manager happened to spawn.
//! * `pass` ended with `retain(|id| seen.contains(id))`, where `seen` was that
//!   one loop's roster — so every loop erased the other loops' entries once a
//!   minute, destroying their `last_notice_at` and `orphan_warned` too.
//!
//! Measured symptom: child `8e945f95` sat `Running` and silent for 16 minutes
//! with zero `status` calls and was never noticed once, while a sibling child
//! was noticed within 88 seconds. The loop was alive the whole time — the
//! roster it looked at simply did not contain the child.
//!
//! So: the managers are REGISTERED in a process-wide list
//! ([`register_manager`]), the roster is the UNION across all of them
//! ([`roster`]), and `STATE` belongs to the single loop rather than to the
//! process. That also makes the loop idempotent — a second [`spawn`] returns
//! instead of starting a competing ticker — and makes `pass` take its state as
//! a parameter, so two profiles cannot corrupt each other's bookkeeping.
//!
//! # What the clock measures (#1145)
//!
//! The silence interval means **time since the child last DID something**, and
//! it is driven by the child's own records, not by `SubAgent::output`. That
//! field is written only at a ROUND boundary (`update_output`) and on the
//! terminal path, so a child doing ninety-eight tool calls inside one round
//! never moved it: the fingerprint stayed constant, the clock stayed seeded at
//! `spawned_at`, and `quiet_for` reported the child's AGE as its idle time.
//! Measured live 2026-11-30 — "quiet for 1h01m" about a child whose newest file
//! was three minutes old.
//!
//! Two triggers, in order of how much they know:
//!
//! 1. **The child's activity record** ([`activity_of`]): the newest of its
//!    progress snapshot's `updated_at` — restamped on EVERY tool call by the
//!    spawn loop's progress callback — and its newest progress-ledger entry,
//!    which is the only per-call signal the resume loop leaves. This carries
//!    the EVENT instant, so the clock is the moment of the last tool call, not
//!    the moment of the tick that noticed it.
//! 2. **The round boundary** (`SubAgent::output`): kept as a second trigger,
//!    never the only one. It carries no event time, so the clock restarts at
//!    the observation.
//!
//! A child that has recorded nothing at all falls back to `spawned_at`, which
//! is the right answer there: nothing has been recorded because nothing has
//! happened yet.
//!
//! # What the notice may not claim (#1145)
//!
//! The state word comes from the roster, and a roster entry can outlive the
//! child it describes — the notice used to say "it is running after 1h21m
//! alive, not finished" about a child that had been dead for 81 minutes. The
//! notice therefore states what was MEASURED (which signal produced the newest
//! activity instant, and whether the run task has ended) and attributes the
//! state word to the roster instead of asserting it.
//!
//! It also states ONE duration. An earlier draft printed the quiet interval
//! beside a second, independently derived "last activity N ago", and the two
//! disagreed by construction — the quiet interval is the max over all evidence,
//! so it is the shorter of the two. Two true numbers about different clocks
//! still read as a contradiction, so the source is named without a duration.

use std::collections::HashMap;
use std::collections::HashSet;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::Weak;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use chrono::{DateTime, Utc};

use crate::brain::tools::subagent::ResolvedAgent;
use crate::brain::tools::subagent::SubAgentManager;
use crate::brain::tools::subagent::SubAgentState;
use crate::brain::tools::subagent::activity_of;

use super::session_routes::{Delivery, deliver_to_session};

/// How often the watchdog looks. An implementation detail, deliberately NOT a
/// config key: the three policy knobs are `child_silence_secs`,
/// `child_repeat_secs` and `run_notice_secs`, and `child_silence_secs = 0` is
/// the off switch. 60 s keeps the first notice within a minute of the
/// threshold, and the REPEAT cadence — not this — is what sets how often a
/// parent is told.
const TICK: Duration = Duration::from_secs(60);

/// Per-child bookkeeping, keyed by child id. Lives in [`State`] below, which
/// the LOOP owns — never a process global (#1155).
#[derive(Debug, Default, Clone)]
struct WatchState {
    /// Fingerprint of the child's last observed ROUND output, so a round
    /// boundary is still a trigger (#1145 keeps it as the second one, never the
    /// only one).
    output_fingerprint: u64,
    /// The instant the child last showed a sign of life. Seeded from the
    /// child's own spawn instant, so a child that never records anything at all
    /// — wedged inside its FIRST provider call, the commonest hang there is —
    /// is still measured from birth rather than from the watchdog's first look.
    quiet_since: DateTime<Utc>,
    /// When the parent was last told about this child, so the repeat cadence is
    /// measured from the last notice rather than from the first.
    last_notice_at: Option<DateTime<Utc>>,
    /// Set once for an orphan (a child whose parent session no longer exists).
    /// It is warned about ONCE and then never noticed again: there is nobody to
    /// tell, and repeating the warning would be noise about a condition the
    /// operator already read.
    orphan_warned: bool,
}

/// The watchdog's whole state, owned by the ONE loop (#1155).
///
/// This was a process-global `static Mutex<Option<HashMap<..>>>` until #1155,
/// and that was the defect: `spawn` runs once per `SubAgentManager` while the
/// map was shared by all of them, so each loop's end-of-pass prune erased the
/// other loops' entries — including `last_notice_at`, which re-opened the repeat
/// gate. As a value owned by the single loop there is no lock, no poisoning
/// posture, and no cross-loop pruning.
#[derive(Debug, Default)]
pub(crate) struct State {
    children: HashMap<String, WatchState>,
}

/// Every live `SubAgentManager` in this process (#1155).
///
/// `Weak`, so a manager dropped with a finished one-shot run leaves no strong
/// reference behind; dead entries are swept on every read. A child lives in the
/// manager that spawned it, so the UNION of `resolved_all()` across these is the
/// process-wide roster — which is the entire point: one loop must see children
/// it did not itself spawn.
static MANAGERS: Mutex<Vec<Weak<SubAgentManager>>> = Mutex::new(Vec::new());

/// Guards the single loop (#1155).
///
/// `spawn` is called once per manager and `register_core_agent_tools` mints a
/// manager per call, so without this a multi-profile daemon starts several
/// competing tickers over the same children and delivers each notice once per
/// loop. Set before the runtime probe and cleared again if there is no runtime,
/// so a no-runtime caller cannot consume the only chance to start the loop.
static LOOP_STARTED: AtomicBool = AtomicBool::new(false);

/// Register `manager` for the process-wide roster, sweeping dead entries.
fn register_manager(manager: &Arc<SubAgentManager>) {
    let mut guard = MANAGERS.lock().unwrap_or_else(|e| e.into_inner());
    guard.retain(|w| w.strong_count() > 0);
    let weak = Arc::downgrade(manager);
    if !guard.iter().any(|w| w.ptr_eq(&weak)) {
        guard.push(weak);
    }
}

/// The live managers, with dead entries dropped. One lock, no I/O.
fn live_managers() -> Vec<Arc<SubAgentManager>> {
    let mut guard = MANAGERS.lock().unwrap_or_else(|e| e.into_inner());
    guard.retain(|w| w.strong_count() > 0);
    guard.iter().filter_map(Weak::upgrade).collect()
}

/// The process-wide roster: every child across every live manager, each paired
/// with the manager that OWNS it (#1155).
///
/// The pairing is load-bearing. `task_finished`, `waiter_count` and
/// `get_output` read a live handle that only the owning manager holds, so a
/// child handed to the pass without its owner would render as "this process
/// holds no handle for it" — the exact wrong answer for a child that is running
/// perfectly well in another profile.
fn roster(managers: &[Arc<SubAgentManager>]) -> Vec<(Arc<SubAgentManager>, ResolvedAgent)> {
    let mut out: Vec<(Arc<SubAgentManager>, ResolvedAgent)> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for manager in managers {
        for agent in manager.resolved_all() {
            // A child lives in exactly one manager; the guard only covers a
            // duplicate registration of the same manager.
            if seen.insert(agent.id.clone()) {
                out.push((manager.clone(), agent));
            }
        }
    }
    out
}

/// Fingerprint a child's ROUND output. `None` (no round has returned yet)
/// hashes as the empty string rather than being skipped: "still nothing" IS a
/// stable observation, and the spawn-instant seed is what gives it an age.
///
/// This is the SECOND trigger (#1145). It used to be the only one, which is the
/// defect: `output` is assigned at a round boundary and on the terminal path,
/// so inside a long round it never moves and the clock never restarted.
fn fingerprint_of(output: Option<&str>) -> u64 {
    let mut hasher = DefaultHasher::new();
    output.unwrap_or("").hash(&mut hasher);
    hasher.finish()
}

/// Why a child is not selectable right now.
#[derive(Debug, PartialEq, Eq)]
enum Skip {
    /// It ended its turn. Terminal states are the completion path's business.
    Terminal,
    /// Parked at a round boundary having already pushed attention (#859). The
    /// parent is already at fault for not answering; re-waking the child would
    /// be noise on top of a message already sent.
    AwaitingInput,
    /// Somebody is blocked in `status` on it, so it is going to answer.
    Awaited,
}

fn skip_reason(state: &SubAgentState, waiters: Option<usize>) -> Option<Skip> {
    match state {
        SubAgentState::Running => {
            if waiters.unwrap_or(0) > 0 {
                Some(Skip::Awaited)
            } else {
                None
            }
        }
        SubAgentState::AwaitingInput => Some(Skip::AwaitingInput),
        // `Interrupted` belongs with the terminal states here (#1080): nothing
        // is executing that child, so there is no silence to chase. It is NOT
        // terminal for a restart, which is a different question and is
        // answered by `next_verb` below.
        SubAgentState::Completed
        | SubAgentState::Failed(_)
        | SubAgentState::Cancelled
        | SubAgentState::Interrupted => Some(Skip::Terminal),
    }
}

/// The next move for a child, given its state. One verb now covers every
/// state — `tell` reaches a running child mid-round and starts a finished one
/// again — so this table exists only to keep the notice's WORDING honest about
/// whether the child is being steered or continued, never to pick a verb.
fn next_verb(state: &SubAgentState) -> &'static str {
    match state {
        SubAgentState::Running | SubAgentState::AwaitingInput => "tell",
        // #1080: an interrupted child is CONTINUED, not re-spawned. Its
        // session and transcript survived the restart, so `tell` picks up
        // where it stopped — the same verb a completed child takes.
        SubAgentState::Completed
        | SubAgentState::Failed(_)
        | SubAgentState::Cancelled
        | SubAgentState::Interrupted => "tell",
    }
}

/// One pass over the roster.
///
/// `now` is injectable so the ladder's timing can be tested without sleeping.
/// Every error inside is logged and swallowed: one unreadable child must never
/// stop the pass for the others.
pub(crate) fn pass(
    state: &mut State,
    managers: &[Arc<SubAgentManager>],
    now: DateTime<Utc>,
    silence: u64,
    repeat: u64,
) {
    if silence == 0 {
        return;
    }

    let roster = roster(managers);
    // Built ONCE per pass, not per child: it is the same list for every notice
    // this tick produces, and cloning it inside the loop was O(n^2) on a
    // process-wide roster.
    let agents: Vec<ResolvedAgent> = roster.iter().map(|(_, a)| a.clone()).collect();
    let mut seen: Vec<String> = Vec::with_capacity(roster.len());

    // Iterate by REFERENCE: the roster is borrowed again below to name this
    // child's live siblings, and moving it here would end that borrow. Each
    // entry carries its OWNER, because the liveness reads below
    // (`task_finished`, `waiter_count`, `get_output`) go through a live handle
    // that only the spawning manager holds (#1155).
    for (owner, agent) in &roster {
        seen.push(agent.id.clone());

        if let Some(skip) = skip_reason(&agent.state, owner.waiter_count(&agent.id)) {
            // A terminal or awaited child leaves the map entirely, so a later
            // respawn of the same id starts clean.
            if matches!(skip, Skip::Terminal) {
                state.children.remove(&agent.id);
            }
            continue;
        }

        // #1145: what the child has RECORDED doing, which moves inside a round.
        let activity = activity_of(&agent.id);
        // Clamped to `now`: a stamp from a skewed or future-dated clock must not
        // push `quiet_for` negative and silently suppress a notice.
        let recorded_at = activity.at.map(|at| at.min(now));

        // The birth stamp, with the recorded activity as the fallback when the
        // record's own stamp is unreadable: measuring an undateable child from
        // `now` would buy it a whole fresh silence window at every restart.
        let spawned_at = DateTime::parse_from_rfc3339(&agent.spawned_at)
            .map(|d| d.with_timezone(&Utc))
            .unwrap_or_else(|_| recorded_at.unwrap_or(now));

        let fp = fingerprint_of(owner.get_output(&agent.id).as_deref());

        let entry = state
            .children
            .entry(agent.id.clone())
            .or_insert_with(|| WatchState {
                output_fingerprint: fp,
                // Seed from the child's OWN birth, not from this observation.
                quiet_since: spawned_at,
                last_notice_at: None,
                orphan_warned: false,
            });
        // Monotonic, and for a reason: every source here is EVIDENCE, and
        // evidence can only move the clock forward. A status file rewritten
        // by a later writer, or a ledger re-read after the sweep, must not
        // resurrect a silence the parent was already told about.
        if let Some(at) = recorded_at
            && at > entry.quiet_since
        {
            entry.quiet_since = at;
        }
        if entry.output_fingerprint != fp {
            // A round boundary. It carries no event instant, so the clock
            // restarts at this observation — the second trigger, and never
            // the only one.
            entry.output_fingerprint = fp;
            if now > entry.quiet_since {
                entry.quiet_since = now;
            }
        }
        let quiet_since = entry.quiet_since;
        let last_notice = entry.last_notice_at;

        let quiet_for = (now - quiet_since).num_seconds().max(0) as u64;
        if quiet_for < silence {
            continue;
        }

        // Repeat gate: `repeat == 0` means one notice, never a second.
        if let Some(last) = last_notice {
            if repeat == 0 {
                continue;
            }
            if ((now - last).num_seconds().max(0) as u64) < repeat {
                continue;
            }
        }

        let quiet = quiet_label(quiet_for);
        let msg = silence_message(agent, &quiet, &activity, &agents, now, owner);

        match deliver_to_session(agent.parent_session_id, msg, true) {
            Delivery::Delivered => {
                if let Some(e) = state.children.get_mut(&agent.id) {
                    e.last_notice_at = Some(now);
                }
                tracing::info!(
                    "child watchdog: told session {} about quiet child {} ({})",
                    agent.parent_session_id,
                    agent.id,
                    quiet
                );
            }
            Delivery::Parked => {
                // Durable: the parking route persisted a notify_queue row, so
                // this leaves when the channel claims the session. Record the
                // notice anyway — otherwise the next tick re-parks a duplicate.
                if let Some(e) = state.children.get_mut(&agent.id) {
                    e.last_notice_at = Some(now);
                }
                tracing::info!(
                    "child watchdog: notice for {} parked for session {}",
                    agent.id,
                    agent.parent_session_id
                );
            }
            Delivery::NoRoute => {
                // Nobody to tell. The child keeps running (nothing here kills),
                // and repeating the attempt every tick would be noise about a
                // condition that cannot change.
                let entry = state.children.entry(agent.id.clone()).or_default();
                let first = !entry.orphan_warned;
                entry.orphan_warned = true;
                if first {
                    tracing::warn!(
                        "child watchdog: child {} ({}) has no route to its parent session {} \
                         after {quiet} of silence; it keeps running and will not be \
                         noticed again",
                        agent.id,
                        agent.label,
                        agent.parent_session_id
                    );
                }
            }
            other => {
                tracing::debug!(
                    "child watchdog: notice for {} not delivered ({other:?})",
                    agent.id
                );
            }
        }
    }

    // Prune anything that left the roster, so the map cannot grow without
    // bound across a long-lived daemon. SAFE because the roster is the union
    // across every live manager (#1155): a per-manager roster here is what let
    // one loop erase another loop's entries every minute.
    let seen: HashSet<&str> = seen.iter().map(|s| s.as_str()).collect();
    state.children.retain(|id, _| seen.contains(id.as_str()));
}

/// Human-scale quiet duration, in the same units the progress renderer uses.
fn quiet_label(secs: u64) -> String {
    if secs < 60 {
        format!("{secs}s")
    } else if secs < 3600 {
        format!("{}m{:02}s", secs / 60, secs % 60)
    } else {
        format!("{}h{:02}m", secs / 3600, (secs % 3600) / 60)
    }
}

/// The message a parent receives when one of its children goes quiet.
///
/// A THIRD message class beside #859's `blocker` and `question` — and it speaks
/// in the same voice, because all three are the daemon telling a parent that a
/// child needs it. What it must NOT do is describe a child that has ended its
/// turn: this one is still `Running`, so the notice must say it is being
/// STEERED, not continued.
fn silence_message(
    agent: &crate::brain::tools::subagent::ResolvedAgent,
    quiet_label: &str,
    activity: &crate::brain::tools::subagent::Activity,
    roster: &[crate::brain::tools::subagent::ResolvedAgent],
    now: DateTime<Utc>,
    manager: &SubAgentManager,
) -> crate::brain::agent::service::types::QueuedUserMessage {
    let verb = next_verb(&agent.state);
    let state = state_word(&agent.state);
    let alive = alive_for(&agent.spawned_at, now);
    let doing = crate::brain::tools::subagent::snapshot_line(&agent.id)
        .unwrap_or_else(|| "no progress recorded yet".to_string());

    // #1145: say what was MEASURED, and name the source. The old wording
    // asserted "it is {state} ... not finished" on the strength of a roster
    // entry alone — and that entry outlives the child, which is how a child
    // dead for 81 minutes was reported as running.
    // ONE duration, not two. Printing "nothing new for 10m12s" beside "last
    // activity 28s ago" is what made the notice read as self-contradictory even
    // when both numbers were true of different clocks (#1145): the interval is
    // the conservative max over all evidence, so it can only ever be the
    // SHORTER of the two. The source is named without a second duration, which
    // keeps the provenance and loses the contradiction.
    let evidence = match (activity.source, activity.at) {
        (Some(source), Some(_)) => format!("The newest evidence is from its {source}."),
        _ => "It has recorded no activity at all since it spawned.".to_string(),
    };

    // The one liveness fact this process can actually establish. `None` means
    // the roster has no handle for it (a rehydrated entry), which is NOT
    // evidence of life and must not be rendered as such.
    let task = match manager.task_finished(&agent.id) {
        Some(true) => "its run task has ENDED, so nothing is executing it — the \
                       state it reports is stale"
            .to_string(),
        Some(false) => "its run task is still executing".to_string(),
        None => "this process holds no handle for it, so its liveness is NOT \
                 established"
            .to_string(),
    };

    let mut body = format!(
        "Sub-agent {id} [{label}] has recorded no activity for {quiet_label}. \
         {evidence} Its own record says {state}, {alive} after spawning; {task}. \
         Nothing was stopped.\n\
         \n\
         What it is doing: {doing}\n",
        id = agent.id,
        label = agent.label,
    );

    // The brief, when there is one — a parent woken out of a long turn has no
    // memory of what this child was asked, and the cheapest wrong move is to
    // spawn a replacement for work that is still running.
    if !agent.task.trim().is_empty() {
        body.push_str(&format!("Asked to: {}\n", task_preview(&agent.task)));
    }

    // The roster, for the same reason one step further out. A parent woken out
    // of a STOPPED turn does not know what else it has running, so "child X is
    // quiet" reads as "X is the only work I have and it is stuck" — and the
    // cheapest response is to spawn a replacement, which runs the work twice.
    // Naming the siblings makes that duplicate visible before it is created.
    let mut live: Vec<String> = roster
        .iter()
        .filter(|a| a.id != agent.id && a.parent_session_id == agent.parent_session_id)
        .filter(|a| {
            !matches!(
                a.state,
                SubAgentState::Completed
                    | SubAgentState::Failed(_)
                    | SubAgentState::Cancelled
                    | SubAgentState::Interrupted
            )
        })
        .map(|a| format!("{} [{}] {}", a.id, a.label, state_word(&a.state)))
        .collect();
    live.sort();
    if live.is_empty() {
        body.push_str("No other children of this session are live.\n");
    } else {
        body.push_str(&format!(
            "Your other live children — do NOT spawn replacements for these: {}\n",
            live.join("; ")
        ));
    }

    // Wording follows the MEASURED task state where there is one (#1145): a
    // child whose task has ended is not "mid-run" whatever its roster entry
    // says. The steer sentence used to be picked from the verb, and the verb
    // used to be picked from the roster — which is how the notice told a parent
    // to steer a child that no longer existed.
    //
    // The verb is ONE now (#1137): `tell` steers a live child and starts a
    // finished one again, so the sentence never names a second verb — it says
    // which of the two things `tell` will actually do for this child.
    let steer = match manager.task_finished(&agent.id) {
        Some(true) => {
            "the message STARTS IT AGAIN with your text as its next prompt rather than \
             reaching a live round"
        }
        Some(false) => "the message reaches it at its next tool iteration",
        None => "read its record before choosing what to send",
    };
    body.push_str(&format!(
        "\nWhat to do: `{verb}` — {steer}\n\
         Do not poll it: this notice repeats while it stays quiet, and a completion \
         wakes you on its own.\n"
    ));

    crate::brain::agent::service::types::QueuedUserMessage::system(
        format!("[System: child watchdog] {body}"),
        format!("🔍 {} [{}] quiet for {quiet_label}", agent.id, agent.label),
    )
}

/// One word for a child's state, matching the progress renderer's vocabulary.
fn state_word(state: &SubAgentState) -> &'static str {
    state.label()
}

/// How long the child has been alive, from its own spawn instant.
///
/// `now` is the pass's own clock rather than `Utc::now()`: a notice that mixes
/// two instants can state an elapsed time that contradicts its own quiet
/// duration, and the injected clock is what makes the text testable.
fn alive_for(spawned_at: &str, now: DateTime<Utc>) -> String {
    let Ok(start) = DateTime::parse_from_rfc3339(spawned_at) else {
        return "?".to_string();
    };
    let secs = (now - start.with_timezone(&Utc)).num_seconds().max(0) as u64;
    quiet_label(secs)
}

/// Bounded one-line preview of the child's brief (#960's rule, restated here so
/// the notice does not re-ingest a prompt the parent already wrote).
fn task_preview(task: &str) -> String {
    const LIMIT: usize = 200;
    let flat = task.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() <= LIMIT {
        return flat;
    }
    let cut: String = flat.chars().take(LIMIT).collect();
    format!("{cut}…")
}

/// Spawn the watchdog loop for `manager` (#1056).
///
/// Called once, from the single place a `SubAgentManager` is built, so the tick
/// watches exactly the children its own process holds. A multi-profile daemon
/// builds one manager per profile, and `deliver_to_session` routes by session
/// id process-wide, so the notice still lands in the right session.
///
/// The loop is SEQUENTIAL: each pass is awaited before the next sleep, so it
/// cannot overlap itself and no flight guard is needed. The `await` on the
/// `JoinHandle` also turns a panic inside `pass` into a logged `JoinError`
/// instead of a silently dead loop.
pub(crate) fn spawn(manager: Arc<SubAgentManager>) {
    // #1155: every manager joins ONE process-wide roster, and every call
    // registers — including the ones that arrive after the loop is already
    // running, because `register_core_agent_tools` mints a fresh manager per
    // call and a late manager's children would otherwise be invisible.
    register_manager(&manager);

    // One loop per process. `spawn` is called once per manager, so without this
    // a multi-profile daemon would run several tickers over the same children
    // and deliver every notice once per loop.
    if LOOP_STARTED.swap(true, Ordering::SeqCst) {
        return;
    }
    let Ok(handle) = tokio::runtime::Handle::try_current() else {
        // No runtime (a test, or a sync entry point): start nothing, and give
        // the flag back so the first real caller can still start the loop.
        LOOP_STARTED.store(false, Ordering::SeqCst);
        return;
    };

    handle.spawn(async move {
        // The state belongs to THIS loop, not to the process (#1155).
        let mut state = State::default();
        loop {
            tokio::time::sleep(TICK).await;

            // Read per tick, never snapshot at spawn: an edit then takes effect
            // within one period instead of at the next restart, and a spawned
            // task reads the same process-global config every other consumer
            // does.
            let cfg = crate::config::Config::current();
            let silence = cfg.agent.child_silence_secs;
            let repeat = cfg.agent.child_repeat_secs;

            // Re-read the manager list every tick: a one-shot run's manager
            // drops when it ends, and a later session's manager appears.
            let managers = live_managers();
            let now = Utc::now();
            let st = std::mem::take(&mut state);
            match tokio::task::spawn_blocking(move || {
                let mut st = st;
                pass(&mut st, &managers, now, silence, repeat);
                st
            })
            .await
            {
                Ok(st) => state = st,
                Err(e) => tracing::error!("child watchdog pass panicked: {e}"),
            }
        }
    });
}

/// Test-side view of [`State`]: the same ergonomics the old process-global
/// helper gave, but over a state the caller OWNS (#1155).
#[cfg(test)]
fn with_state<T>(st: &mut State, f: impl FnOnce(&mut HashMap<String, WatchState>) -> T) -> T {
    f(&mut st.children)
}

#[cfg(test)]
mod tests {
    use super::*;
    // Imported HERE, not at module scope: the watchdog body builds no agents
    // and mints no uuids, so a module-level import would be dead code in a
    // `-D warnings` build.
    use crate::brain::tools::subagent::SubAgent;
    use uuid::Uuid;

    #[test]
    fn fingerprint_is_stable_for_none_and_moves_with_output() {
        assert_eq!(fingerprint_of(None), fingerprint_of(None));
        assert_eq!(fingerprint_of(Some("")), fingerprint_of(None));
        assert_ne!(fingerprint_of(Some("a")), fingerprint_of(None));
    }

    #[test]
    fn skip_reason_covers_the_four_cases() {
        // Running with no waiter: selectable.
        assert_eq!(skip_reason(&SubAgentState::Running, Some(0)), None);
        assert_eq!(skip_reason(&SubAgentState::Running, None), None);
        // Running with a waiter: someone is already going to be answered.
        assert_eq!(
            skip_reason(&SubAgentState::Running, Some(1)),
            Some(Skip::Awaited)
        );
        // Parked: it already pushed attention (#859).
        assert_eq!(
            skip_reason(&SubAgentState::AwaitingInput, Some(0)),
            Some(Skip::AwaitingInput)
        );
        // Terminal: the completion path owns it.
        assert_eq!(
            skip_reason(&SubAgentState::Completed, None),
            Some(Skip::Terminal)
        );
        // #1080: an interrupted child has no silence to chase — nothing is
        // executing it. Waking a parent about it would be the same noise the
        // Completed arm avoids.
        assert_eq!(
            skip_reason(&SubAgentState::Interrupted, None),
            Some(Skip::Terminal)
        );
    }

    #[test]
    fn next_verb_is_tell_for_every_state() {
        // One verb covers every state after the 2026-11-30 surface collapse:
        // `tell` steers a live child and starts a finished one again, so the
        // notice can never point a parent at a tool that refuses.
        assert_eq!(next_verb(&SubAgentState::Running), "tell");
        assert_eq!(next_verb(&SubAgentState::AwaitingInput), "tell");
        assert_eq!(next_verb(&SubAgentState::Completed), "tell");
        assert_eq!(next_verb(&SubAgentState::Failed("boom".into())), "tell");
        assert_eq!(next_verb(&SubAgentState::Cancelled), "tell");
        // #1080: the verb for an interrupted child is the one that CONTINUES
        // it, and it is the same one — the refusal that read as "the child is
        // gone" is what made parents re-spawn intact work.
        assert_eq!(next_verb(&SubAgentState::Interrupted), "tell");
    }

    #[test]
    fn quiet_label_is_human_scale() {
        assert_eq!(quiet_label(45), "45s");
        assert_eq!(quiet_label(600), "10m00s");
        assert_eq!(quiet_label(3900), "1h05m");
    }

    #[test]
    fn task_preview_is_bounded_and_flattened() {
        let long = "a".repeat(500);
        let p = task_preview(&long);
        assert_eq!(p.chars().count(), 201); // 200 + the ellipsis
        assert_eq!(task_preview("one\ntwo"), "one two");
    }

    #[test]
    fn silence_disabled_does_nothing() {
        // silence == 0 is the off switch: the pass returns before it reads the
        // roster, so state left by a previous run is untouched.
        let mut st = State::default();
        with_state(&mut st, |s| {
            s.insert(
                "kept".to_string(),
                WatchState {
                    output_fingerprint: 0,
                    quiet_since: Utc::now(),
                    last_notice_at: None,
                    orphan_warned: false,
                },
            );
        });
        let m = Arc::new(SubAgentManager::new());
        pass(&mut st, std::slice::from_ref(&m), Utc::now(), 0, 600);
        // Assert on THIS id, not on the map's length: a length assertion would
        // depend on every other key the pass happened to write.
        let kept = with_state(&mut st, |s| s.contains_key("kept"));
        assert!(kept, "a disabled watchdog must not prune");
        with_state(&mut st, |s| s.remove("kept"));
    }

    // ---------------------------------------------------------------------
    // #1155 — the roster is the UNION across managers, not one manager's map
    // ---------------------------------------------------------------------

    /// THE REGRESSION (#1155).
    ///
    /// A child lives in the manager that spawned it, and a multi-profile daemon
    /// holds several managers. The pass used to read ONE manager's roster and
    /// then prune every id absent from it, so a child spawned by a different
    /// profile was invisible to the watchdog — and, worse, each loop erased the
    /// other loops' bookkeeping once a minute.
    ///
    /// Measured live 2026-12-01: child `8e945f95` sat `Running` and silent for
    /// 16 minutes, had no `status` waiter, and was never noticed, while a
    /// sibling child was noticed within 88 seconds.
    ///
    /// This asserts the union directly: a child inserted into the SECOND
    /// manager is tracked by a pass handed both.
    #[test]
    fn a_child_in_another_manager_is_still_on_the_roster() {
        let mine = Arc::new(SubAgentManager::new());
        let theirs = Arc::new(SubAgentManager::new());
        let mut st = State::default();

        // Spawned by a manager that is NOT the one the loop was started for.
        let mut elsewhere =
            SubAgent::new("elsewhere", "other profile", Uuid::new_v4(), Uuid::new_v4());
        elsewhere.spawned_at = Utc::now() - chrono::Duration::seconds(3600);
        theirs.insert(elsewhere);

        // Threshold above the child's age so the pass records the seed without
        // attempting a delivery it has no route for.
        pass(
            &mut st,
            &[mine.clone(), theirs.clone()],
            Utc::now(),
            7200,
            600,
        );

        let tracked = with_state(&mut st, |s| s.contains_key("elsewhere"));
        assert!(
            tracked,
            "a child spawned by ANOTHER manager must still be tracked — that is \
             the whole of #1155"
        );
    }

    /// And the prune drops only children that NO manager on the roster holds.
    ///
    /// The old prune ran `retain(|id| seen.contains(id))` where `seen` was ONE
    /// manager's roster, so a loop watching an empty manager wiped every other
    /// loop's entries every 60 seconds — taking `last_notice_at` with them,
    /// which re-opened the repeat gate and made a child eligible for a fresh
    /// notice on every tick.
    ///
    /// The prune is still roster-driven, which is correct BECAUSE the roster is
    /// now the union of every registered manager: a child held by a sibling is
    /// always in `seen`. What must go is a child that no manager holds at all,
    /// so the map cannot grow without bound as children finish.
    #[test]
    fn the_prune_drops_only_children_no_manager_holds() {
        let mine = Arc::new(SubAgentManager::new());
        let theirs = Arc::new(SubAgentManager::new());
        let mut st = State::default();

        let mut sibling = SubAgent::new("kept", "other profile", Uuid::new_v4(), Uuid::new_v4());
        sibling.spawned_at = Utc::now() - chrono::Duration::seconds(3600);
        theirs.insert(sibling);

        // A stale entry for a child NO manager holds — the shape a finished
        // child leaves behind once its manager has already dropped it.
        st.children.insert(
            "doomed".to_string(),
            WatchState {
                quiet_since: Utc::now() - chrono::Duration::seconds(3600),
                ..Default::default()
            },
        );

        // The pass is handed the UNION, which is what the loop always does: it
        // reads every registered manager, never just its own.
        pass(
            &mut st,
            &[mine.clone(), theirs.clone()],
            Utc::now(),
            7200,
            600,
        );

        assert!(
            with_state(&mut st, |s| s.contains_key("kept")),
            "a sibling manager's child must survive the prune — that is #1155"
        );
        assert!(
            !with_state(&mut st, |s| s.contains_key("doomed")),
            "a child no manager holds must be pruned, or the map grows forever"
        );
    }

    /// The selection rule, end to end: a child born moments ago is NOT
    /// noticed, and no delivery is attempted for it. This is the half of the
    /// ladder that must never fire early — a watchdog that reports a child two
    /// seconds into its first provider call is worse than no watchdog, because
    /// it teaches the parent to ignore the notice.
    #[test]
    fn a_fresh_child_is_not_noticed() {
        let m = Arc::new(SubAgentManager::new());
        let mut st = State::default();
        let parent = Uuid::new_v4();
        m.insert(SubAgent::new(
            "fresh",
            "just started",
            Uuid::new_v4(),
            parent,
        ));

        pass(&mut st, std::slice::from_ref(&m), Utc::now(), 600, 600);

        let noticed = with_state(&mut st, |s| {
            s.get("fresh")
                .map(|e| e.last_notice_at.is_some())
                .unwrap_or(false)
        });
        assert!(
            !noticed,
            "a child inside its first silence window is not reported"
        );
        with_state(&mut st, |s| s.clear());
    }

    /// The clock is seeded from the child's OWN birth, not from the watchdog's
    /// first look at it. A child that was already old when this process first
    /// saw it — a rehydrated entry, or a tick that starts late — must be
    /// measured from `spawned_at`, or every restart buys a hung child another
    /// full silence window.
    #[test]
    fn the_clock_seeds_from_the_childs_own_birth() {
        let m = Arc::new(SubAgentManager::new());
        let mut st = State::default();
        let parent = Uuid::new_v4();
        let mut old = SubAgent::new("old", "wedged long ago", Uuid::new_v4(), parent);
        old.spawned_at = Utc::now() - chrono::Duration::seconds(3600);
        m.insert(old);

        let now = Utc::now();
        // `silence` is set ABOVE the child's age on purpose: this test asserts
        // the SEED, and a threshold it does not cross keeps the pass from
        // attempting a delivery it has no route for.
        pass(&mut st, std::slice::from_ref(&m), now, 7200, 600);

        let quiet_at = with_state(&mut st, |s| s.get("old").map(|e| e.quiet_since));
        let quiet_at = quiet_at.expect("the child is tracked");
        let age = (now - quiet_at).num_seconds();
        assert!(
            age >= 3600,
            "the seed is the child's birth, not this observation: age {age}s"
        );
        with_state(&mut st, |s| s.clear());
    }

    // ---------------------------------------------------------------------
    // #1145 — the clock measures ACTIVITY, not age
    // ---------------------------------------------------------------------

    /// Per-test status dir, so a test that writes a ledger never touches the
    /// real profile home. `test_override` is thread-local and the runner reuses
    /// threads, so the tag must be unique per test, not per file.
    fn isolate(tag: &str) {
        let dir = std::env::temp_dir().join(format!(
            "opencrabs-1145-watchdog-{}-{}",
            tag,
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        crate::brain::agent::service::work_status::test_override::set(dir.join("detached"));
    }

    /// Append a ledger line stamped at `at`, so a test can drive the clock with
    /// an injected timeline instead of sleeping.
    fn append_at(id: &str, at: DateTime<Utc>, text: &str) {
        crate::brain::tools::subagent::ledger::append(
            id,
            &crate::brain::tools::subagent::ledger::LedgerEntry {
                ts: at.to_rfc3339(),
                kind: crate::brain::tools::subagent::ledger::LedgerKind::Note,
                text: text.to_string(),
            },
        );
    }

    /// THE REGRESSION (#1145).
    ///
    /// A child that works for an hour inside ONE round writes no round output,
    /// so the old clock — which hashed `agent.output` — never moved and reported
    /// the child's AGE as its idle time. Measured live: "quiet for 1h01m" about
    /// a child whose newest file was three minutes old.
    ///
    /// Here the child is an hour old and records activity three times. Each
    /// append must RESTART the clock, so `quiet_for` stays at the gap since that
    /// append while the child's age keeps growing.
    #[test]
    fn the_clock_restarts_at_each_recorded_activity_instead_of_at_birth() {
        isolate("clock_restarts");
        let m = Arc::new(SubAgentManager::new());
        let mut st = State::default();
        let born = Utc::now() - chrono::Duration::seconds(3600);
        let mut child = SubAgent::new("busy", "working", Uuid::new_v4(), Uuid::new_v4());
        child.spawned_at = born;
        m.insert(child);

        // Nothing recorded yet: counting from birth is CORRECT here, and it is
        // the one case the old behaviour got right.
        pass(
            &mut st,
            std::slice::from_ref(&m),
            born + chrono::Duration::seconds(30),
            7200,
            600,
        );
        let seeded =
            with_state(&mut st, |s| s.get("busy").map(|e| e.quiet_since)).expect("tracked");
        assert_eq!(
            (born + chrono::Duration::seconds(30) - seeded).num_seconds(),
            30,
            "with nothing recorded, the clock is the child's own birth"
        );

        for step in 1..=3u32 {
            let at = born + chrono::Duration::seconds(i64::from(step) * 900);
            append_at("busy", at, &format!("step {step}"));
            let tick = at + chrono::Duration::seconds(30);
            pass(&mut st, std::slice::from_ref(&m), tick, 7200, 600);

            let quiet_since =
                with_state(&mut st, |s| s.get("busy").map(|e| e.quiet_since)).expect("tracked");
            let quiet_for = (tick - quiet_since).num_seconds();
            let age = (tick - born).num_seconds();
            assert!(
                quiet_for <= 30,
                "step {step}: the clock must restart at the append, got quiet_for \
                 {quiet_for}s while the child is {age}s old — counting from birth \
                 is exactly the #1145 defect"
            );
            assert!(
                age >= 900,
                "step {step}: the fixture must age the child, or the assertion \
                 above proves nothing (age {age}s)"
            );
        }
        with_state(&mut st, |s| s.clear());
    }

    /// The ledger is the ONLY per-call signal a resumed child leaves — the
    /// resume loop carries no progress callback — so it must drive the clock
    /// alone, with no status snapshot to help it (#1145).
    #[test]
    fn a_ledger_entry_alone_restarts_the_clock() {
        isolate("ledger_only");
        let m = Arc::new(SubAgentManager::new());
        let mut st = State::default();
        let born = Utc::now() - chrono::Duration::seconds(7200);
        let mut child = SubAgent::new("resumed", "worker", Uuid::new_v4(), Uuid::new_v4());
        child.spawned_at = born;
        m.insert(child);

        let at = born + chrono::Duration::seconds(7100);
        append_at("resumed", at, "still working");
        let tick = at + chrono::Duration::seconds(20);
        pass(&mut st, std::slice::from_ref(&m), tick, 7200, 600);

        let quiet_since =
            with_state(&mut st, |s| s.get("resumed").map(|e| e.quiet_since)).expect("tracked");
        assert_eq!(
            (tick - quiet_since).num_seconds(),
            20,
            "a ledger append alone must restart the clock"
        );
        with_state(&mut st, |s| s.clear());
    }

    /// Evidence moves the clock FORWARD only. A rewound stamp — an older ledger
    /// line, a status file rewritten by a later writer — must not resurrect a
    /// silence the parent has already been told about.
    #[test]
    fn an_older_stamp_never_moves_the_clock_backwards() {
        isolate("monotonic");
        let m = Arc::new(SubAgentManager::new());
        let mut st = State::default();
        let born = Utc::now() - chrono::Duration::seconds(3600);
        let mut child = SubAgent::new("mono", "worker", Uuid::new_v4(), Uuid::new_v4());
        child.spawned_at = born;
        m.insert(child);

        let recent = born + chrono::Duration::seconds(3000);
        append_at("mono", recent, "recent");
        let tick = recent + chrono::Duration::seconds(10);
        pass(&mut st, std::slice::from_ref(&m), tick, 7200, 600);
        let after_recent =
            with_state(&mut st, |s| s.get("mono").map(|e| e.quiet_since)).expect("tracked");
        assert_eq!((tick - after_recent).num_seconds(), 10);

        // A later tick that observes an EARLIER instant (the tail re-read after a
        // sweep, say) must not pull the clock back.
        pass(
            &mut st,
            std::slice::from_ref(&m),
            tick + chrono::Duration::seconds(1),
            7200,
            600,
        );
        let after_second =
            with_state(&mut st, |s| s.get("mono").map(|e| e.quiet_since)).expect("tracked");
        assert!(
            after_second >= after_recent,
            "the clock must be monotonic: {after_second} < {after_recent}"
        );
        with_state(&mut st, |s| s.clear());
    }

    /// #1145, second face: the notice must not claim liveness it never checked.
    ///
    /// A roster entry outlives the task it describes, which is how a child dead
    /// for 81 minutes was reported as "running after 1h21m alive, not finished".
    /// With no task handle in this process, the notice must SAY so.
    #[test]
    fn a_child_with_no_task_handle_is_not_reported_as_running() {
        isolate("no_handle");
        let m = Arc::new(SubAgentManager::new());
        let mut st = State::default();
        let mut child = SubAgent::new("nohandle", "rehydrated", Uuid::new_v4(), Uuid::new_v4());
        child.spawned_at = Utc::now() - chrono::Duration::seconds(5000);
        m.insert(child);

        let roster = m.resolved_all();
        let agent = roster.iter().find(|a| a.id == "nohandle").expect("roster");
        assert_eq!(
            m.task_finished("nohandle"),
            None,
            "no handle was installed, so liveness is unknown"
        );

        let msg = silence_message(
            agent,
            "1h23m",
            &activity_of("nohandle"),
            &roster,
            Utc::now(),
            &m,
        );
        assert!(
            msg.context_text.contains("liveness is NOT established"),
            "an unprobed child must say so, got:\n{}",
            msg.context_text
        );
        assert!(
            !msg.context_text.contains("not finished"),
            "and must not assert the very thing it did not measure:\n{}",
            msg.context_text
        );
        with_state(&mut st, |s| s.clear());
    }

    /// The notice states ONE duration (#1145, third face).
    ///
    /// Measured live: "no new output for 10m17s" in one breath and "last
    /// activity 0s ago" in the next. Both were true of their own clock — the
    /// interval counts from the watchdog's high-water mark, the second from the
    /// newest record — and together they read as a message that does not know
    /// what it is saying. A parent cannot act on a contradiction, so there must
    /// be exactly one duration in the body and the provenance must be prose
    /// without a number.
    #[test]
    fn the_notice_carries_one_duration_not_two() {
        isolate("one_duration");
        let m = Arc::new(SubAgentManager::new());
        let mut child = SubAgent::new("onedur", "worker", Uuid::new_v4(), Uuid::new_v4());
        let born = Utc::now() - chrono::Duration::seconds(5000);
        child.spawned_at = born;
        m.insert(child);

        // Activity 40s ago, while the child is 5000s old: the two clocks the old
        // wording rendered side by side, disagreeing by two orders of magnitude.
        let at = born + chrono::Duration::seconds(4960);
        append_at("onedur", at, "still working");

        let roster = m.resolved_all();
        let agent = roster.iter().find(|a| a.id == "onedur").expect("roster");
        // A quiet label that cannot collide with the age label (5000 s renders
        // "1h23m"), or the count below would be measuring the wrong thing.
        let msg = silence_message(
            agent,
            "2h05m",
            &activity_of("onedur"),
            &roster,
            Utc::now(),
            &m,
        );

        let body = &msg.context_text;
        assert_eq!(
            body.matches("2h05m").count(),
            1,
            "the quiet interval must appear exactly once:\n{body}"
        );
        // And the evidence clause names its source WITHOUT a second duration.
        assert!(
            body.contains("The newest evidence is from its progress ledger."),
            "the source must be named as prose, with no duration of its own:\n{body}"
        );
        assert!(
            !body.contains("40s ago"),
            "a second, independently derived duration is the contradiction:\n{body}"
        );
        assert!(
            !body.contains("ago, from its"),
            "the old two-duration phrasing must be gone:\n{body}"
        );
        // No lock and no cleanup: `State` is local to each test now (#1155), so
        // there is no shared map to clear and nothing to race a sibling over.
    }

    /// And when the process CAN tell, it tells: a finished task is reported as
    /// ENDED, and the steer sentence stops promising a mid-round reach it cannot
    /// make — `tell` starts such a child again instead (#1137, #1145).
    /// No test lock: `silence_message` reads only the manager and the isolated
    /// disk dir, and `State` is local (#1155) so there is no shared map.
    #[tokio::test]
    async fn a_child_whose_task_ended_is_reported_as_ended() {
        isolate("task_ended");
        let m = Arc::new(SubAgentManager::new());
        let mut child = SubAgent::new("ended", "gone", Uuid::new_v4(), Uuid::new_v4());
        child.spawned_at = Utc::now() - chrono::Duration::seconds(5000);
        m.insert(child);

        let handle = tokio::spawn(async {});
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        m.set_join_handle("ended", handle);
        assert_eq!(
            m.task_finished("ended"),
            Some(true),
            "fixture precondition: the task has finished"
        );

        let roster = m.resolved_all();
        let agent = roster.iter().find(|a| a.id == "ended").expect("roster");
        let msg = silence_message(
            agent,
            "1h23m",
            &activity_of("ended"),
            &roster,
            Utc::now(),
            &m,
        );
        assert!(
            msg.context_text.contains("has ENDED"),
            "a finished task must be reported as ended, got:\n{}",
            msg.context_text
        );
        assert!(
            !msg.context_text.contains("still executing"),
            "and must not be described as still executing:\n{}",
            msg.context_text
        );
    }

    #[test]
    fn state_prunes_when_the_child_leaves_the_roster() {
        // An empty roster must clear the map rather than leaving stale ids.
        let mut st = State::default();
        with_state(&mut st, |s| {
            s.insert(
                "gone".to_string(),
                WatchState {
                    output_fingerprint: 0,
                    quiet_since: Utc::now(),
                    last_notice_at: None,
                    orphan_warned: false,
                },
            );
        });
        let m = Arc::new(SubAgentManager::new());
        pass(&mut st, std::slice::from_ref(&m), Utc::now(), 600, 600);
        // Assert on THIS id rather than the map's length: `State` is per-loop
        // (#1155) but a length assertion would still depend on every other key
        // the pass happened to write.
        let pruned = !with_state(&mut st, |s| s.contains_key("gone"));
        assert!(pruned, "a child that left the roster must be pruned");
    }
}
