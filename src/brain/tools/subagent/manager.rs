//! SubAgentManager — tracks all spawned child agents.
//!
//! Shared across the 5 subagent tools via `Arc<SubAgentManager>`.
//! Each child agent has its own session, cancel token, output channel,
//! and input channel for mid-execution messaging.

use crate::brain::agent::service::work_status::{WorkKind, WorkState, WorkStatus};
use std::collections::HashMap;
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

/// Minimum gap between two "your child needs you" notifies for one agent
/// (#859). A child that reports three blockers in a row has one problem, not
/// three, and every notify lands in the parent's context as a message it has
/// to read past to find the one that mattered. The ledger entry is never
/// throttled — only the wake.
const ATTENTION_FLOOR: Duration = Duration::from_secs(30);

/// How many FINISHED children of one session the compaction block names
/// (#1233). A finished child is absent from the live roster, so without a row
/// its id survives nowhere once the spawn call has been summarised away — that
/// is the lane that reconstructed its child's outcome from `git log`. The list
/// is capped because the block rides the compaction document, which is
/// budget-enforced (#934), and a long-lived session accumulates terminal
/// children for the life of the process.
const FINISHED_CHILDREN_SHOWN: usize = 3;

/// State of a spawned sub-agent.
///
/// `AwaitingInput` is the "round complete, paused for follow-up" state.
/// Without it, a bounded read couldn't distinguish "still working" from
/// "done with this round, output ready" — both looked like `Running`,
/// so `handle.await` always timed out (sub-agent task only terminates
/// on input channel close or cancel, never on round boundary).
#[derive(Debug, Clone, PartialEq)]
pub enum SubAgentState {
    Running,
    AwaitingInput,
    Completed,
    Failed(String),
    Cancelled,
    /// The process that owned this child died before the child reached a
    /// terminal state — the restart case (#1080).
    ///
    /// Deliberately NOT [`Self::Failed`]. `WorkState` has carried this
    /// distinction since #26, and the projection into this enum used to
    /// collapse it: the one state whose meaning is "I do not know how far it
    /// got, and its transcript is probably intact" was handed to the parent as
    /// the one that means "it broke". Measured on this box 2026-11-28: 7
    /// children were reported `Failed("interrupted by restart")` with an empty
    /// output while 4.3 MB across 35 messages sat in `opencrabs.db`, and 4 were
    /// re-spawned for work that had already been done.
    ///
    /// Not terminal for resume purposes: the child's session, transcript and
    /// grant all survive, so `tell` continues it exactly as it
    /// continues a `Completed` child.
    Interrupted,
}

impl SubAgentState {
    /// Whether this state means the child is no longer doing anything.
    ///
    /// Every terminal state is here, including `Interrupted`: nothing is
    /// executing that child any more. It is NOT "failed" — see [`Self::label`]
    /// — and it is still resumable; the two questions are different.
    pub fn is_terminal(&self) -> bool {
        matches!(
            self,
            Self::Completed | Self::Failed(_) | Self::Cancelled | Self::Interrupted
        )
    }

    /// Whether `tell` accepts this state.
    ///
    /// One predicate instead of a match repeated at the gate and at
    /// [`SubAgentManager::prepare_resume`] (#1080): two copies of this list is
    /// how a state gets accepted by one and refused by the other, and the
    /// refusal reads to the parent as "the child is gone".
    pub fn is_resumable(&self) -> bool {
        matches!(
            self,
            Self::Completed | Self::Failed(_) | Self::Cancelled | Self::Interrupted
        )
    }

    /// The word a reader sees for this state (#1080).
    ///
    /// Lives on the enum for the same reason [`WorkState::label`] does: the
    /// progress renderer, `tasks_list` and the child watchdog each used to
    /// carry their own copy of this match, so a state added to one was silently
    /// rendered as a lie by the others. `Interrupted` is where that mattered —
    /// rendered as "failed" it tells a parent its work was destroyed when the
    /// transcript is usually intact and one `tell` away.
    ///
    /// For `Interrupted` the word is the whole sentence on purpose: unlike
    /// every other state it is not a verdict but a gap in knowledge, and a
    /// reader who sees only the word must not be able to read it as a fault.
    pub fn label(&self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::AwaitingInput => "awaiting input",
            Self::Completed => "completed",
            Self::Failed(_) => "failed",
            Self::Cancelled => "cancelled",
            Self::Interrupted => "interrupted by a restart; context preserved — tell continues it",
        }
    }

    /// The sentence a reader needs to act correctly on this state (#1080).
    ///
    /// `None` for every state whose label is already the whole truth. For
    /// `Interrupted` the label carries it too, and this returns the same
    /// sentence so the ROW-rendering callers can put it on its own line where
    /// a table column has no room for it.
    pub fn advice(&self) -> Option<&'static str> {
        match self {
            Self::Interrupted => {
                Some("interrupted by a restart; context preserved — tell continues it")
            }
            _ => None,
        }
    }
}

/// A spawned child agent.
pub struct SubAgent {
    /// Unique identifier for this child
    pub(crate) id: String,

    /// Human-readable label (from the prompt summary)
    pub(crate) label: String,

    /// The brief this child was given (#960). Empty until the spawn path
    /// overrides it — `SubAgent::new` cannot know it, because the prompt is
    /// assembled at the call site.
    ///
    /// Carried on the AGENT and not only on the view so the rehydrate path can
    /// restore it from `WorkStatus.task` (#960): a parent that lost its context
    /// to compaction is exactly the caller that needs to read back what it
    /// asked for, and `status` is the only surface it has.
    pub(crate) task: String,

    /// Branch of the private worktree cut for this child (#960). `None` when
    /// no tree was cut — outside a repository, or a read-only agent that keeps
    /// the parent's directory.
    ///
    /// The values are derived at spawn and were previously discarded, so a
    /// parent that wanted to review a child's work in progress had to
    /// reconstruct the naming scheme from source.
    pub(crate) worktree_branch: Option<String>,
    /// Absolute path of the tree named by [`Self::worktree_branch`] (#960).
    pub(crate) worktree_path: Option<String>,

    /// Session ID the child operates on
    pub(crate) session_id: Uuid,

    /// Session that spawned this child (#1183). The manager is process-global
    /// (one instance wired into every channel agent), so without this field a
    /// per-session surface — the Telegram settle card — cannot tell which
    /// children belong to the chat that just settled. Drives
    /// [`SubAgentManager::alive_counts_for`]. Not the child's session: that
    /// one is fresh per agent and nothing is listening on it.
    pub(crate) parent_session_id: Uuid,

    /// Whether this child was spawned with a read-restricted tool registry.
    ///
    /// Frozen for the agent's lifetime (#1173): resume must rebuild the same
    /// restriction, never widen it. External code should query via the
    /// manager's `get_read_only` instead of reaching through the lock.
    pub(crate) read_only: bool,

    /// Whether this child was spawned with workspace brain files pre-injected (#145).
    ///
    /// Frozen for the agent's lifetime: resume re-attaches system brain when true.
    pub(crate) include_brain: bool,

    /// Whether this child may spawn further sub-agents or background tasks
    /// (#1195). Frozen for the agent's lifetime like [`SubAgent::read_only`]:
    /// enforcement live-queries the manager by the caller's session id, so
    /// resumes inherit the restriction without rebuilding anything. Plan
    /// workers are spawned with this false (worker purity); root sessions
    /// are never registered here and are always unrestricted.
    pub(crate) allow_nested: bool,

    /// The plan session this child was DELEGATED (#1182), or `None` for a
    /// plain worker (#1185).
    ///
    /// Frozen for the agent's lifetime and restored on rehydrate, because the
    /// lease it names lives in the PLAN file and therefore outlives the process
    /// that granted it (#1186): a resumed child that finishes must still be able
    /// to release its owner's checklist. Held as a `Uuid`, not the persisted
    /// `String`, since nothing downstream wants the text.
    pub(crate) plan_session: Option<Uuid>,

    /// Whether this child is the plan-review worker (#155), the single child
    /// exempt from the #649 Editing-parent read-only strip because rewriting
    /// the plan `.md` is its job.
    ///
    /// A TYPED fact, not a label comparison (#1075): the spawn's `label` is
    /// free text the model writes, so deciding a write privilege from it let
    /// any caller mint the exception by guessing a string. Set deliberately at
    /// spawn, persisted on the grant (#1079), restored on rehydrate, and read
    /// by every registry build.
    pub(crate) plan_review: bool,

    /// Current state
    pub(crate) state: SubAgentState,

    /// Cancel token — fire to terminate the child
    pub(crate) cancel_token: CancellationToken,

    /// Join handle for the background task (None after awaited)
    pub(crate) join_handle: Option<JoinHandle<()>>,

    /// Send follow-up input to the running child
    pub(crate) input_tx: Option<mpsc::UnboundedSender<String>>,

    /// Final output collected from the child (set on completion)
    pub(crate) output: Option<String>,

    /// Timestamp when spawned
    pub(crate) spawned_at: chrono::DateTime<chrono::Utc>,

    /// How many bounded `status` reads are currently blocked on this agent.
    ///
    /// Decides whether a finished agent pushes its result into the parent
    /// session. A waiter already receives the output as its own tool result,
    /// so pushing as well would deliver it twice; with no waiter there is
    /// nothing to receive it and the output would otherwise be dropped
    /// (#1036). Read and written only under the manager's write lock, so the
    /// terminal transition and the decision cannot interleave.
    pub(crate) waiters: usize,
}

impl SubAgent {
    /// Canonical construction: identity plus fresh running state (#1197
    /// review DRY). Per-spawn variation (`read_only`, `allow_nested`,
    /// handles, tokens) is overridden at the call site via struct-update
    /// syntax, so adding a field means touching this one place instead of
    /// once per construction site - the failure mode that turned every
    /// flag addition into a repo-wide fixture sweep.
    pub fn new(
        id: impl Into<String>,
        label: impl Into<String>,
        session_id: Uuid,
        parent_session_id: Uuid,
    ) -> Self {
        Self {
            id: id.into(),
            label: label.into(),
            task: String::new(),
            worktree_branch: None,
            worktree_path: None,
            session_id,
            parent_session_id,
            read_only: false,
            include_brain: false,
            allow_nested: true,
            plan_session: None,
            // The narrow default: an ordinary child, NOT the plan-review
            // worker. Only `spawn_agent` with `plan_review: true` widens this,
            // and the field rides the persisted grant (#1075, #1079).
            plan_review: false,
            state: SubAgentState::Running,
            cancel_token: CancellationToken::new(),
            join_handle: None,
            input_tx: None,
            output: None,
            spawned_at: chrono::Utc::now(),
            waiters: 0,
        }
    }
}

/// A read-only view of an agent, live or rehydrated from disk (#852).
///
/// [`SubAgent`] owns a `JoinHandle`, an input channel and a cancel token, so it
/// is neither `Clone` nor a sensible thing to hand out from under the lock.
/// This is the copyable half: what a reader needs to answer "which agent is
/// this, and what is it doing".
#[derive(Debug, Clone)]
pub struct ResolvedAgent {
    pub id: String,
    pub label: String,
    /// The brief this child was given (#960). A parent reading back a child it
    /// spawned before a compaction has no other way to check the result against
    /// the ask.
    pub task: String,
    /// Branch of the private worktree cut for this child (#960), so a parent
    /// can review work in progress instead of guessing the naming scheme.
    pub worktree_branch: Option<String>,
    /// Absolute path of the tree named by [`Self::worktree_branch`] (#960).
    pub worktree_path: Option<String>,
    pub session_id: Uuid,
    pub parent_session_id: Uuid,
    pub read_only: bool,
    pub include_brain: bool,
    pub allow_nested: bool,
    /// Whether this agent is the plan-review worker (#155, #1075). Read from
    /// the persisted grant so a rehydrated worker keeps its one exception and
    /// every other child keeps its strip.
    pub plan_review: bool,
    pub state: SubAgentState,
    /// RFC3339, as recorded at spawn — a rehydrated agent keeps its original
    /// time rather than claiming to have just started.
    pub spawned_at: String,
}

impl ResolvedAgent {
    fn from_subagent(agent: &SubAgent) -> Self {
        Self {
            id: agent.id.clone(),
            label: agent.label.clone(),
            task: agent.task.clone(),
            worktree_branch: agent.worktree_branch.clone(),
            worktree_path: agent.worktree_path.clone(),
            session_id: agent.session_id,
            parent_session_id: agent.parent_session_id,
            read_only: agent.read_only,
            include_brain: agent.include_brain,
            allow_nested: agent.allow_nested,
            plan_review: agent.plan_review,
            state: agent.state.clone(),
            // Full precision, not `SecondsFormat::Secs`: this field is the
            // instant an agent started, and truncating it would hand every
            // reader a DIFFERENT moment than the record holds. Display
            // formatting belongs to the renderer (`elapsed_label`), which
            // only needs the instant to be true.
            spawned_at: agent.spawned_at.to_rfc3339(),
        }
    }
}

/// What a shutdown drain found and did (#1086).
///
/// Every field is exact: `live` is the roster at the instant the tokens were
/// cancelled, `settled` counts tasks whose `JoinHandle` completed inside the
/// deadline, and `interrupted` counts records THIS drain had to write because
/// the child had not written a terminal one itself.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct DrainOutcome {
    /// Live children found when the drain began.
    pub live: usize,
    /// Children whose task completed inside the deadline.
    pub settled: usize,
    /// Children that had no terminal record of their own, recorded as
    /// `Interrupted` by the drain.
    pub interrupted: usize,
    /// Children whose interruption report was handed to the durable queue
    /// (#1141). This is the count the PARENT will be told about on the next
    /// boot, and it is deliberately separate from `interrupted`: a child that
    /// wrote its own `Interrupted` during the bounded wait counts here but not
    /// there, because there was nothing left for the drain to correct.
    pub reported: usize,
}

/// Move a child's status record to `Interrupted`, unless it already reached a
/// terminal state (#1086).
///
/// The terminal check is what keeps this honest in both directions. A child
/// that finished its turn — or failed, or was stopped — during the drain wrote
/// its own record, and overwriting that with "the process went down under it"
/// would replace a true outcome with a false one. A child that is still
/// `Pending`/`Running`/`AwaitingInput` has no outcome to preserve, and
/// `Interrupted` is exactly what boot recovery would have written for it a few
/// seconds later, from a process that could only guess.
///
/// The write itself lives in [`super::record::mark_interrupted_on_disk`] — the
/// single writer module (#862 step 10), which carries this same terminal gate
/// and hands back the record it stamped.
///
/// Returns the stamped record when one was written, so the caller can queue the
/// report it implies (#1141). `None` means the child already had a terminal
/// record of its own — nothing to correct, and nothing for this function to
/// say about it. The drain needs the RECORD rather than a bare `bool`: the
/// report it queues is keyed by the child's id and carries the child's label,
/// so it must be built from the record the drain itself settled — a second
/// `WorkStatus::read` at the call site would reopen the window the writer just
/// closed, and could report a child that settled in between.
fn record_interrupted_if_unfinished(id: &str) -> Option<WorkStatus> {
    super::record::mark_interrupted_on_disk(id)
}

/// Manages all sub-agents for a parent agent instance.
pub struct SubAgentManager {
    agents: RwLock<HashMap<String, SubAgent>>,
    /// Last attention notify per agent id (#859). Transport state, not
    /// identity: deliberately absent from [`SubAgent`], so a rehydrated agent
    /// starts with a clean slate instead of inheriting a throttle window from
    /// a process that no longer exists.
    attention: Mutex<HashMap<String, Instant>>,
    /// Slots RESERVED by spawns that have passed admission but not yet
    /// inserted their child, keyed by parent session (#1084).
    ///
    /// Without this, the live-child cap would leak. One assistant response can
    /// carry a dozen `spawn_agent` calls and up to `[agent] max_concurrent` of
    /// them run at once (parallel_tools.rs); each would read the same live
    /// count, all see room, and all admit — so a cap of 8 would admit up to
    /// `8 + max_concurrent - 1` children. The reservation is counted in the
    /// same critical section that reads the live count, so concurrent spawns
    /// see each other and the number the refusal prints is the number that
    /// holds. Released when the child is inserted, or by the guard's `Drop` on
    /// any earlier return.
    pending_admissions: Arc<Mutex<HashMap<Uuid, usize>>>,
}

/// One reserved admission slot (#1084).
///
/// Returned by [`SubAgentManager::try_admit_child`] and held by the spawn path
/// until its child is registered — or dropped by ANY early return, which is the
/// point: there are several `?` exits between admission and insert (session
/// creation, config load, provider build, status file), and a leaked
/// reservation would ratchet the cap down for the rest of the process.
///
/// It owns an `Arc` to the reservation table rather than borrowing the manager,
/// so it is `Send + 'static` and can be held across the `await` points the
/// spawn path has between admission and registration.
#[must_use = "dropping the guard immediately releases the slot it reserved"]
pub struct AdmissionGuard {
    pending: Arc<Mutex<HashMap<Uuid, usize>>>,
    parent_session_id: Uuid,
}

impl Drop for AdmissionGuard {
    fn drop(&mut self) {
        let mut pending = self.pending.lock().expect("subagent manager lock poisoned");
        let remaining = {
            let n = pending.entry(self.parent_session_id).or_insert(0);
            *n = n.saturating_sub(1);
            *n
        };
        if remaining == 0 {
            pending.remove(&self.parent_session_id);
        }
    }
}

impl SubAgentManager {
    /// Create a new empty manager.
    pub fn new() -> Self {
        Self {
            agents: RwLock::new(HashMap::new()),
            attention: Mutex::new(HashMap::new()),
            pending_admissions: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    /// Atomically admit one spawn for `parent_session_id` under `cap` (#1084).
    ///
    /// `Ok(guard)` means a slot is reserved for this spawn; `Err(occupancy)`
    /// means the parent is at its cap, and `occupancy` is the number to print
    /// (live children plus spawns already admitted but not yet registered, so
    /// the refusal never understates what is holding the slots). The live
    /// count and the reservation count are read and updated under one lock, so
    /// two spawns in the same parallel tool batch cannot both take the last
    /// slot.
    ///
    /// Only [`SubAgentState::Running`] and [`SubAgentState::AwaitingInput`]
    /// count as live ([`Self::live_count_for`]); a child in `Completed`,
    /// `Failed` or `Cancelled` holds nothing, so its slot is free the instant
    /// it lands there.
    ///
    /// Crate-visible on purpose (#1109): [`AdmissionGuard`] is NOT part of the
    /// module's exported surface, and a `pub` method on a re-exported type
    /// returning a `pub(crate)`-effective type is a `private_interfaces` error
    /// under `-D warnings`. Only the spawn path and the live-cap tests call it,
    /// both inside this crate.
    pub(crate) fn try_admit_child(
        &self,
        parent_session_id: Uuid,
        cap: usize,
    ) -> std::result::Result<AdmissionGuard, usize> {
        // Lock order is pending -> agents, everywhere. Nothing takes the agents
        // lock and then this one, so the pair cannot deadlock.
        let mut pending = self
            .pending_admissions
            .lock()
            .expect("subagent manager lock poisoned");
        let reserved = pending.get(&parent_session_id).copied().unwrap_or(0);
        let occupancy = self.live_count_for(parent_session_id) + reserved;
        if occupancy >= cap {
            return Err(occupancy);
        }
        *pending.entry(parent_session_id).or_insert(0) += 1;
        Ok(AdmissionGuard {
            pending: self.pending_admissions.clone(),
            parent_session_id,
        })
    }

    /// Whether an attention notify for `id` may be sent now, recording the
    /// instant when it may (#859).
    ///
    /// `false` means one already went out inside [`ATTENTION_FLOOR`]. Nothing
    /// is lost by throttling: the entry that triggered this is in the ledger
    /// already, which is what the parent reads — only the wake is rationed.
    pub fn attention_allowed(&self, id: &str) -> bool {
        let mut last = self
            .attention
            .lock()
            .expect("subagent attention lock poisoned");
        let now = Instant::now();
        // `copied()` on purpose: the guard borrows `last`, and holding that
        // borrow across the `insert` below is a borrowck error the compiler
        // reports three lines away from the cause.
        if let Some(previous) = last.get(id).copied()
            && now.duration_since(previous) < ATTENTION_FLOOR
        {
            return false;
        }
        last.insert(id.to_string(), now);
        true
    }

    /// Generate a short agent ID (first 8 chars of a UUID).
    pub fn generate_id() -> String {
        Uuid::new_v4().to_string()[..8].to_string()
    }

    /// Register a new sub-agent.
    pub fn insert(&self, agent: SubAgent) {
        let id = agent.id.clone();
        self.agents
            .write()
            .expect("subagent manager lock poisoned")
            .insert(id, agent);
    }

    /// Get a clone of the agent's state.
    pub fn get_state(&self, id: &str) -> Option<SubAgentState> {
        self.agents
            .read()
            .expect("subagent manager lock poisoned")
            .get(id)
            .map(|a| a.state.clone())
    }

    /// Get the agent's read-only grant (#1173).
    ///
    /// `None` = no such agent; `Some(true)` = restricted for life, including
    /// every resume; `Some(false)` = full (minus always-excluded) registry.
    pub fn get_read_only(&self, id: &str) -> Option<bool> {
        self.agents
            .read()
            .expect("subagent manager lock poisoned")
            .get(id)
            .map(|a| a.read_only)
    }

    /// Whether the agent was spawned with workspace brain files pre-injected (#145).
    pub fn get_include_brain(&self, id: &str) -> Option<bool> {
        self.agents
            .read()
            .expect("subagent manager lock poisoned")
            .get(id)
            .map(|a| a.include_brain)
    }

    /// Whether the agent may spawn further sub-agents or background tasks
    /// (#1195). Same contract as [`Self::get_read_only`]: frozen for life, so a
    /// resume rebuilds the same nesting grant instead of assuming the widest.
    pub fn get_allow_nested(&self, id: &str) -> Option<bool> {
        self.agents
            .read()
            .expect("subagent manager lock poisoned")
            .get(id)
            .map(|a| a.allow_nested)
    }

    /// The plan session this agent was delegated (#1182), if any.
    ///
    /// Read by the resume host half (#1186) to rebuild the child's plan
    /// override — without it a resumed delegated child silently lost plan
    /// access, and its exit released nothing.
    pub fn get_plan_session(&self, id: &str) -> Option<Uuid> {
        self.agents
            .read()
            .expect("subagent manager lock poisoned")
            .get(id)
            .and_then(|a| a.plan_session)
    }

    /// Whether the agent is the plan-review worker (#155, #1075).
    ///
    /// The single typed read for the Editing-parent write exception. Callers
    /// must use this rather than comparing the agent's label — the label is
    /// model-authored text and a privilege must not hang on it.
    pub fn get_plan_review(&self, id: &str) -> Option<bool> {
        self.agents
            .read()
            .expect("subagent manager lock poisoned")
            .get(id)
            .map(|a| a.plan_review)
    }

    /// May the agent operating on `session_id` spawn further sub-agents or
    /// background tasks? (#1195) Unregistered sessions (roots, main chats)
    /// are always unrestricted; registered children answer from their frozen
    /// `allow_nested` grant.
    pub fn nesting_allowed_for_session(&self, session_id: Uuid) -> bool {
        self.agents
            .read()
            .expect("subagent manager lock poisoned")
            .values()
            .find(|a| a.session_id == session_id)
            .map(|a| a.allow_nested)
            .unwrap_or(true)
    }

    /// Which agent, if any, is running on `session_id`? (#852)
    ///
    /// The reverse of [`Self::get_session_id`], and the lookup a child needs to
    /// name itself: a sub-agent knows its own session id and nothing else, so
    /// this is what turns "I am this session" into "I am this agent's ledger".
    /// Unregistered sessions (roots, main chats) return `None`.
    pub fn find_by_session(&self, session_id: Uuid) -> Option<String> {
        self.agents
            .read()
            .expect("subagent manager lock poisoned")
            .values()
            .find(|a| a.session_id == session_id)
            .map(|a| a.id.clone())
    }

    /// Resolve an agent id for `caller_parent_session_id`, rehydrating from
    /// disk if the map no longer holds it (#852).
    ///
    /// Before this, an agent that outlived the process was unreachable: the
    /// map is in memory, so `resume_agent` answered "no sub-agent found" for an
    /// agent whose status file was sitting on disk the whole time.
    ///
    /// Scoped, like every other per-session surface here: a caller only ever
    /// sees its own children, so a rehydrated agent cannot become another
    /// chat's agent (#191). Lazy — nothing calls this at boot, so a restart
    /// revives nothing that nobody asks for.
    ///
    /// Idempotent: the presence check is repeated under the write lock, because
    /// a peer may have rehydrated the same id between this call's read and its
    /// write.
    pub fn resolve(&self, id: &str, caller_parent_session_id: Uuid) -> Option<ResolvedAgent> {
        {
            let agents = self.agents.read().expect("subagent manager lock poisoned");
            if let Some(agent) = agents.get(id) {
                if agent.parent_session_id != caller_parent_session_id {
                    return None;
                }
                return Some(ResolvedAgent::from_subagent(agent));
            }
        }

        let status = WorkStatus::read(id)?;
        // A detached command carries no grant and no parent session; it is not
        // an agent and must never be rehydrated as one.
        if status.kind != WorkKind::Agent {
            return None;
        }
        // A legacy record with no recorded parent is REFUSED, not adopted: the
        // caller would otherwise gain authority over an agent it never spawned.
        let parent_session_id: Uuid = status.parent_session_id.as_deref()?.parse().ok()?;
        if parent_session_id != caller_parent_session_id {
            return None;
        }
        let session_id: Uuid = status.session_id.parse().ok()?;

        // Never `Running`: nothing is executing this agent any more, and
        // `alive_counts_for` would report a dead agent as working.
        //
        // Matched by reference: `WorkState` is not `Copy`, and moving it out
        // would leave `status` partially moved for the `effective_grant()` and
        // `label` reads below.
        let state = match &status.state {
            WorkState::Completed => SubAgentState::Completed,
            // #924: a stopped agent rehydrates as STOPPED, not failed. The
            // distinction is the whole point of the state — `tell`
            // accepts both, but a caller reading the state would otherwise be
            // told its own deliberate stop was a crash.
            WorkState::Cancelled => SubAgentState::Cancelled,
            // #1080: the seventh `WorkState` finally reaches this enum. This
            // arm used to read `Interrupted => Failed("interrupted by
            // restart")`, which is the projection that made parents duplicate
            // work: `Interrupted` means "the process died, how far it got is
            // unknown", and rendering it as `Failed` asserts the work broke.
            // The transcript usually survived — 4.3 MB of it, on the box that
            // filed the issue — and `tell` continues it.
            WorkState::Interrupted => SubAgentState::Interrupted,
            _ => SubAgentState::Failed("stale after restart".into()),
        };

        let grant = status.effective_grant();
        let mut agent = SubAgent::new(
            id.to_string(),
            status.label.clone(),
            session_id,
            parent_session_id,
        );
        agent.read_only = grant.read_only;
        // #960: the brief lives on disk in `WorkStatus.task`, and this branch is
        // the ONLY way a parent recovers it — the live copy died with the
        // process that spawned the child.
        agent.task = status.task.clone();
        // #960: the tree outlives the process that cut it, so a rehydrated
        // child can still be reviewed where it worked.
        agent.worktree_branch = status.worktree_branch.clone();
        agent.worktree_path = status.worktree_path.clone();
        agent.include_brain = grant.include_brain;
        agent.allow_nested = grant.allow_nested;
        // #1075/#1079: the plan-review exception rides the persisted grant, so
        // a worker rehydrated after a restart keeps the one write its job
        // needs — and every other child stays stripped. Absent from an older
        // record, `serde(default)` reads `false` (the narrow reading).
        agent.plan_review = grant.plan_review;
        // #1186: the delegation is recorded on the PLAN, so it survives the
        // restart that killed this process — and so does the owner's lockout.
        // Restoring it is what lets the resumed child release it on exit
        // instead of leaving the owner blocked for the whole stale window.
        agent.plan_session = status
            .plan_session
            .as_deref()
            .and_then(|s| Uuid::parse_str(s).ok());
        agent.state = state;
        agent.spawned_at = chrono::DateTime::parse_from_rfc3339(&status.spawned_at)
            .map(|dt| dt.with_timezone(&chrono::Utc))
            .unwrap_or_else(|_| chrono::Utc::now());

        let mut agents = self.agents.write().expect("subagent manager lock poisoned");
        // The view is taken from the entry the MAP ends up holding: if a peer
        // rehydrated this id between the read above and this write, the map's
        // copy is the live one and returning ours would describe an agent
        // nobody is tracking.
        let stored = agents.entry(id.to_string()).or_insert(agent);
        Some(ResolvedAgent::from_subagent(stored))
    }

    /// Get the agent's output if completed.
    pub fn get_output(&self, id: &str) -> Option<String> {
        self.agents
            .read()
            .expect("subagent manager lock poisoned")
            .get(id)
            .and_then(|a| a.output.clone())
    }

    /// Get the input sender for a running agent.
    pub fn get_input_tx(&self, id: &str) -> Option<mpsc::UnboundedSender<String>> {
        self.agents
            .read()
            .expect("subagent manager lock poisoned")
            .get(id)
            .and_then(|a| a.input_tx.clone())
    }

    /// Cancel a running or paused agent.
    pub fn cancel(&self, id: &str) -> bool {
        let mut agents = self.agents.write().expect("subagent manager lock poisoned");
        if let Some(agent) = agents.get_mut(id)
            && matches!(
                agent.state,
                SubAgentState::Running | SubAgentState::AwaitingInput
            )
        {
            agent.cancel_token.cancel();
            agent.state = SubAgentState::Cancelled;
            agent.input_tx = None;
            return true;
        }
        false
    }

    /// Take the join handle (for awaiting completion).
    ///
    /// Test-only (#1109). It has never had a production caller — the shutdown
    /// drain collects handles in its own single pass — and while `manager` was
    /// a `pub mod` the `pub` was enough to keep `dead_code` quiet. Now that the
    /// module is crate-private and only tests reach it, leaving it ungated
    /// would warn under the clippy leg's `-D warnings`.
    #[cfg(test)]
    pub fn take_join_handle(&self, id: &str) -> Option<JoinHandle<()>> {
        let mut agents = self.agents.write().expect("subagent manager lock poisoned");
        agents.get_mut(id).and_then(|a| a.join_handle.take())
    }

    /// Cancel every live child, wait a bounded time for their tasks, and leave
    /// each one with a terminal status record (#1086).
    ///
    /// This is the shutdown path the daemon never had. Before it, `SIGTERM`
    /// killed the process mid-tool: no child was cancelled, no `JoinHandle` was
    /// collected (`take_join_handle` had no production caller at all), and the
    /// status file of every live child stayed `Running`, so the next boot's
    /// reconcile had to guess what happened to work that was in fact cut off
    /// cleanly by an orderly stop.
    ///
    /// The sequence is fixed and each step depends on the one before:
    ///
    /// 1. **Cancel** every live child's token, under one write lock, and take
    ///    its handle in the same pass. One lock is what makes this
    ///    single-collector: a `status` read cannot take the same handle, and a
    ///    child that finishes concurrently cannot be counted twice.
    /// 2. **Wait**, against an ABSOLUTE deadline. A tool call can be wedged on
    ///    a socket, a subprocess or a lock, so shutdown must not hang; and the
    ///    deadline is absolute rather than per-child so N children cannot
    ///    multiply it.
    /// 3. **Record**: every child the drain touched gets one status read, and
    ///    any record still non-terminal is moved to `Interrupted` — the same
    ///    terminal state boot recovery writes, through the same
    ///    [`WorkStatus`] path the child's own exit block uses. A child that
    ///    settled cleanly wrote its own terminal record already and is left
    ///    alone, so a completion that raced the deadline is never overwritten
    ///    with a kill.
    ///
    /// The caller must raise
    /// [`shutdown::mark_shutting_down`](crate::brain::agent::service::shutdown::mark_shutting_down)
    /// BEFORE calling this: the child's exit block reads that flag to tell a
    /// shutdown kill from a deliberate stop, and the tool loop reads it to keep
    /// recovery rows it would otherwise delete as abandoned (#481).
    ///
    /// Idempotent and free when nothing is live — the common case returns
    /// without sleeping, logging, or touching the filesystem.
    pub async fn drain_for_shutdown(&self, deadline: Duration) -> DrainOutcome {
        // Step 1: cancel + collect, in one pass under one lock.
        let mut drained: Vec<(String, Option<JoinHandle<()>>)> = {
            let mut agents = self.agents.write().expect("subagent manager lock poisoned");
            let mut out = Vec::new();
            for agent in agents.values_mut() {
                if !matches!(
                    agent.state,
                    SubAgentState::Running | SubAgentState::AwaitingInput
                ) {
                    continue;
                }
                agent.cancel_token.cancel();
                agent.input_tx = None;
                // Same transition `cancel()` makes, so anything reading the
                // roster while the drain runs sees a cancelled child rather
                // than a live one the process is about to abandon.
                agent.state = SubAgentState::Cancelled;
                out.push((agent.id.clone(), agent.join_handle.take()));
            }
            out
        };

        // The common case — a daemon with no live children — returns here,
        // before the deadline is even computed. It must be SILENT as well as
        // instant: one lock acquisition and one return, no timer, no log line,
        // no disk. A shutdown that logs "0 live child(ren)" on every ordinary
        // restart is noise the operator learns to ignore, and the log is worth
        // reading precisely on the restarts where the count is not zero.
        if drained.is_empty() {
            return DrainOutcome::default();
        }

        let mut outcome = DrainOutcome {
            live: drained.len(),
            ..DrainOutcome::default()
        };

        // Step 2: bounded wait. Sequential against one absolute instant: a
        // wedged child consumes whatever budget is left and the loop stops, so
        // the total never exceeds `deadline` however many children there are.
        let deadline_at = tokio::time::Instant::now() + deadline;
        for (_, handle) in drained.iter_mut() {
            let Some(handle) = handle.take() else {
                // No handle to await: already collected by a `status` read, or
                // never installed. Nothing observable to wait on; the record
                // pass below still settles it.
                continue;
            };
            match tokio::time::timeout_at(deadline_at, handle).await {
                Ok(_) => outcome.settled += 1,
                // Out of budget: the rest stay unobserved and are recorded
                // below. Dropping the remaining handles detaches those tasks,
                // which is exactly what the process exit does to them anyway.
                Err(_) => break,
            }
        }

        // Step 3: one record per touched child, terminal states respected.
        //
        // #1141: stamping the record is only half the job. `Interrupted` is
        // TERMINAL, so the boot reconcile that reports interrupted children
        // (`reconcile.rs`'s `!state.is_terminal()` predicate) will never select
        // this record — the process that stamped it is also the only one that
        // could have told the parent, and it is exiting. So a durable
        // interruption report is queued here for boot's
        // `redeliver_persisted_tombstones` to deliver. Without it the parent is
        // told nothing and its watchdog later reports the dead child as still
        // running.
        //
        // EXACTLY ONCE, and the split is structural rather than a de-duplicating
        // check. Two writers can produce the record:
        //
        // * the child's own exit block, when it settled inside the bounded wait
        //   above (`spawn.rs`'s `interrupted_by_shutdown` branch) — that branch
        //   queues its own report, and `record_interrupted_if_unfinished` then
        //   answers `None` here because the record is already terminal;
        // * this drain, for a child whose task was dropped before it got that
        //   far — the only case in which the `Some` arm below runs.
        //
        // The two sets are disjoint because `mark_interrupted` is idempotent and
        // first-writer-wins: whoever writes it, the other sees a terminal record.
        // So this loop queues only for children it stamped ITSELF, and no child
        // is reported twice.
        for (id, _) in &drained {
            let Some(status) = record_interrupted_if_unfinished(id) else {
                continue;
            };
            outcome.interrupted += 1;
            if crate::brain::agent::service::restart_recovery::queue_shutdown_interruption(&status)
                .await
            {
                outcome.reported += 1;
            }
        }

        tracing::warn!(
            target: "subagent",
            "Shutdown drain: {} live child(ren), {} settled within {:?}, {} recorded interrupted, \
             {} interruption report(s) queued for the next boot",
            outcome.live,
            outcome.settled,
            deadline,
            outcome.interrupted,
            outcome.reported
        );
        outcome
    }

    /// Update output for a running agent without changing state.
    pub fn update_output(&self, id: &str, output: String) {
        let mut agents = self.agents.write().expect("subagent manager lock poisoned");
        if let Some(agent) = agents.get_mut(id) {
            agent.output = Some(output);
        }
    }

    /// Mark the agent as paused, waiting for a follow-up input. Pairs with
    /// `mark_running_again` when input arrives. Only transitions from
    /// `Running`; no-op if the agent already terminated.
    pub fn mark_awaiting_input(&self, id: &str) {
        let mut agents = self.agents.write().expect("subagent manager lock poisoned");
        if let Some(agent) = agents.get_mut(id)
            && agent.state == SubAgentState::Running
        {
            agent.state = SubAgentState::AwaitingInput;
        }
    }

    /// Flip back to Running when follow-up input has been consumed.
    pub fn mark_running_again(&self, id: &str) {
        let mut agents = self.agents.write().expect("subagent manager lock poisoned");
        if let Some(agent) = agents.get_mut(id)
            && agent.state == SubAgentState::AwaitingInput
        {
            agent.state = SubAgentState::Running;
        }
    }

    /// Register a blocking wait on `id`.
    ///
    /// The `status` TOOL deliberately does not register one: a model-facing
    /// read must not suppress the child's own completion push, so a completion
    /// caught inline is also delivered (one duplicate, never a leaked-waiter
    /// coma). The production caller is `wait_until_settled`
    /// (`subagent_host/status.rs`) via `WaitGuard` — the inline-collect path
    /// that spawns a child and renders its result in-turn, where a second copy
    /// arriving as an injected message is the bug (#1036). It is not `await`:
    /// `await` blocks on runs, never on a child.
    ///
    /// Paired with [`Self::leave_wait`]. Taken before the first state check so
    /// an agent finishing during the wait still sees the waiter and skips the
    /// push. Returns false when no such agent exists, so the caller does not
    /// leave a decrement outstanding.
    pub fn enter_wait(&self, id: &str) -> bool {
        let mut agents = self.agents.write().expect("subagent manager lock poisoned");
        match agents.get_mut(id) {
            Some(agent) => {
                agent.waiters += 1;
                true
            }
            None => false,
        }
    }

    /// Release a wait registered by [`Self::enter_wait`].
    pub fn leave_wait(&self, id: &str) {
        let mut agents = self.agents.write().expect("subagent manager lock poisoned");
        if let Some(agent) = agents.get_mut(id) {
            agent.waiters = agent.waiters.saturating_sub(1);
        }
    }

    /// Update agent state and output after completion.
    ///
    /// Returns whether the result should be pushed into the parent session:
    /// true when nobody is waiting on this agent, since then no tool result
    /// will ever carry the output and it would simply be dropped. The check
    /// happens under the same write lock as the transition, so a `status` read
    /// arriving concurrently either registers first (and we do not push) or
    /// arrives after and reads the finished state directly.
    pub fn mark_completed(&self, id: &str, output: String) -> bool {
        let mut agents = self.agents.write().expect("subagent manager lock poisoned");
        match agents.get_mut(id) {
            Some(agent) => {
                agent.state = SubAgentState::Completed;
                agent.output = Some(output);
                agent.input_tx = None;
                agent.waiters == 0
            }
            None => false,
        }
    }

    /// Mark the child completed AND deliver its final output to the spawning
    /// session in one step - the single completion path for every spawner
    /// (#1197 review DRY). Delivery fires only when nobody is collecting via
    /// `status` ([`Self::mark_completed`]'s bool): a waiter reads the
    /// result inline, and pushing anyway would duplicate it in the parent
    /// chat. Returns whether the result was delivered.
    ///
    /// #1080: the terminal state reaches DISK here too. Before this the
    /// transition existed only in the in-memory map, so a child that finished
    /// after a resume read `Interrupted` to every disk-based surface
    /// (`task_output`, `tasks_list`, `status`) while it had in fact
    /// succeeded — the parent's transcript said one thing and the record it
    /// could re-read said another. The disk half is
    /// `super::record::mark_completed_on_disk`, the same writer every other
    /// transition uses (#862 step 10); it skips a record already reading
    /// `Completed` and never invents one that does not exist, so a legacy
    /// spawner with no handle of its own is covered without being overwritten.
    pub fn complete_and_deliver(
        &self,
        id: &str,
        output: String,
        parent_session_id: uuid::Uuid,
        label: &str,
    ) -> bool {
        let should_push = self.mark_completed(id, output.clone());
        // The disk half, through the single writer module (#862 step 10). The
        // roster half is `mark_completed` above, whose `bool` is the whole
        // reason this method does not call `record::mark_completed`: that
        // would take the roster lock a second time and discard the should-push
        // decision this caller must return.
        super::record::mark_completed_on_disk(id, &output);
        if should_push {
            super::spawn::push_result(parent_session_id, label, id, Ok(&output));
        }
        should_push
    }

    /// Update agent state after failure. Returns whether to push, on the same
    /// terms as [`Self::mark_completed`]: a failure nobody is waiting on is
    /// still a result the parent needs.
    pub fn mark_failed(&self, id: &str, error: String) -> bool {
        let mut agents = self.agents.write().expect("subagent manager lock poisoned");
        match agents.get_mut(id) {
            Some(agent) => {
                agent.state = SubAgentState::Failed(error);
                agent.input_tx = None;
                agent.waiters == 0
            }
            None => false,
        }
    }

    /// Mark a child failed ONLY if it has not already reached a terminal state
    /// (#1090). Returns whether the failure should be pushed to the parent, or
    /// `None` when nothing was changed (no such entry, or already terminal).
    ///
    /// This is the roster half of the panic guard: a child that unwound past
    /// its own exit block must be settled, but a child that REACHED the exit
    /// block and settled must not have a true outcome replaced by "it
    /// panicked". The check and the transition happen under one write lock, so
    /// a completion racing this cannot be clobbered in between.
    ///
    /// The lock is taken POISON-TOLERANT, deliberately unlike every other
    /// accessor here. The only caller runs after a panic, and the most likely
    /// place for that panic to have happened is inside a section holding this
    /// very lock — where `.expect()` would poison-panic the guard too and leave
    /// the child `Running` forever, which is the bug being fixed. The map's
    /// contents are plain data, so a poisoned guard is still safe to read and
    /// the entry being touched is the one this call is about to overwrite.
    pub fn mark_failed_if_unfinished(&self, id: &str, error: String) -> Option<bool> {
        let mut agents = match self.agents.write() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        match agents.get_mut(id) {
            Some(agent) if !agent.state.is_terminal() => {
                agent.state = SubAgentState::Failed(error);
                agent.input_tx = None;
                Some(agent.waiters == 0)
            }
            _ => None,
        }
    }

    /// Re-register a completed, failed or stopped agent for resumption (new
    /// handle/token/channels).
    ///
    /// `Cancelled` is resumable (#924): a stop ends the WORK, not the agent.
    /// Its session, transcript and grant all survive, so refusing to continue
    /// one would strand exactly the context a parent is most likely to want
    /// back — it stopped the child because the direction was wrong, not
    /// because the child was worthless.
    ///
    /// `Interrupted` is resumable for the same reason and by the same evidence
    /// (#1080): the restart ended the process, and the child's session and
    /// transcript outlive it. This used to accept it only by accident, because
    /// the projection from `WorkState::Interrupted` landed in `Failed(_)`.
    /// Now that the state is its own variant, the acceptance has to be stated.
    pub fn prepare_resume(
        &self,
        id: &str,
        cancel_token: CancellationToken,
        input_tx: mpsc::UnboundedSender<String>,
    ) -> bool {
        let mut agents = self.agents.write().expect("subagent manager lock poisoned");
        if let Some(agent) = agents.get_mut(id)
            && agent.state.is_resumable()
        {
            agent.state = SubAgentState::Running;
            agent.cancel_token = cancel_token;
            agent.input_tx = Some(input_tx);
            agent.output = None;
            return true;
        }
        false
    }

    /// Set the join handle after spawning a resume task.
    pub fn set_join_handle(&self, id: &str, handle: JoinHandle<()>) {
        let mut agents = self.agents.write().expect("subagent manager lock poisoned");
        if let Some(agent) = agents.get_mut(id) {
            agent.join_handle = Some(handle);
        }
    }

    /// List all agents with their states.
    pub fn list(&self) -> Vec<(String, String, SubAgentState)> {
        self.agents
            .read()
            .expect("subagent manager lock poisoned")
            .values()
            .map(|a| (a.id.clone(), a.label.clone(), a.state.clone()))
            .collect()
    }

    /// List agents belonging to one parent session (#191).
    ///
    /// Mirrors [`Self::alive_counts_for`] for the same reason: the manager is
    /// process-global (one instance wired into every channel agent), so an
    /// unfiltered [`Self::list`] reports another chat's fan-out as this chat's
    /// in-flight work. A surface that frames those rows as *the caller's*
    /// sub-agents then makes a lane adopt — or, worse, silently suppress —
    /// work that is not its own.
    ///
    /// Unlike `alive_counts_for`, terminal agents ARE included: a caller
    /// asking what it spawned wants its finished children too.
    pub fn list_for_parent(&self, parent_session_id: Uuid) -> Vec<(String, String, SubAgentState)> {
        self.agents
            .read()
            .expect("subagent manager lock poisoned")
            .values()
            .filter(|a| a.parent_session_id == parent_session_id)
            .map(|a| (a.id.clone(), a.label.clone(), a.state.clone()))
            .collect()
    }

    /// Every agent on the roster, as a copyable view (#1056).
    ///
    /// [`Self::list`] returns a 3-tuple with no `spawned_at` and no
    /// `parent_session_id`, so a liveness reader built on it would have no
    /// clock to compare and no session to deliver to. [`Self::resolve`] carries
    /// both but refuses an id whose parent differs from the caller's, which a
    /// process-wide sweep cannot satisfy per child. This is the read that
    /// answers "what is on this roster" without a caller identity — one lock,
    /// every entry, the same view `resolve` hands out.
    pub fn resolved_all(&self) -> Vec<ResolvedAgent> {
        self.agents
            .read()
            .expect("subagent manager lock poisoned")
            .values()
            .map(ResolvedAgent::from_subagent)
            .collect()
    }

    /// Whether the child's RUN TASK has ended — the only liveness fact this
    /// process can actually establish (#1145).
    ///
    /// `None` when the roster holds no task handle for the id (a rehydrated
    /// entry, or one whose handle was already collected), `Some(true)` when the
    /// handle reports finished, `Some(false)` while it is still executing.
    ///
    /// This is what lets the silence notice stop asserting "it is running" on
    /// the strength of a roster entry alone: an entry outlives the task it
    /// describes, and on 2026-11-30 that produced a notice claiming a child
    /// dead for 81 minutes was still running. `None` is NOT evidence of life and
    /// the caller must not render it as such.
    ///
    /// `is_finished` is non-destructive, so this is safe on a timer.
    pub fn task_finished(&self, id: &str) -> Option<bool> {
        self.agents
            .read()
            .expect("subagent manager lock poisoned")
            .get(id)
            .and_then(|a| a.join_handle.as_ref())
            .map(|h| h.is_finished())
    }

    /// How many callers are blocked in a bounded `status` read on `id` (#1056).
    ///
    /// Deliberately NOT a field on [`ResolvedAgent`]: that view is also built
    /// from a rehydrated file record, which has no waiters, so a field there
    /// would report a confident `0` for an agent that has one. `None` for an
    /// unknown id, so a caller can tell "nobody waits" from "no such agent".
    pub fn waiter_count(&self, id: &str) -> Option<usize> {
        self.agents
            .read()
            .expect("subagent manager lock poisoned")
            .get(id)
            .map(|a| a.waiters)
    }

    /// Alive-agent counts for one parent session (#1183): `(working,
    /// awaiting)` — children mid-round (`Running`) vs parked at a round
    /// boundary with output ready to collect (`AwaitingInput`). Terminal
    /// agents never count, and neither do children spawned by OTHER sessions:
    /// the settle card is per-chat while the manager is process-global, so an
    /// unfiltered count would report another chat's fan-out as this chat's
    /// pending work.
    pub fn alive_counts_for(&self, parent_session_id: Uuid) -> (usize, usize) {
        self.agents
            .read()
            .expect("subagent manager lock poisoned")
            .values()
            .filter(|a| a.parent_session_id == parent_session_id)
            .fold((0, 0), |(working, awaiting), a| match a.state {
                SubAgentState::Running => (working + 1, awaiting),
                SubAgentState::AwaitingInput => (working, awaiting + 1),
                _ => (working, awaiting),
            })
    }

    /// How many children of one parent session are LIVE right now (#1084).
    ///
    /// The admission counter behind `[agent] max_live_subagents`. It is
    /// [`Self::alive_counts_for`] summed, on purpose: that reader already
    /// encodes the two facts a cap must not get wrong — only `Running` and
    /// `AwaitingInput` are alive, so a `Completed` / `Failed` / `Cancelled`
    /// child frees its slot the instant it lands there, and only THIS parent's
    /// children are counted.
    ///
    /// Scoped per parent rather than process-wide for the same reason the
    /// refusal can only be honest per parent: the two verbs that free a slot,
    /// `status` and `cancel`, resolve ids through
    /// [`Self::resolve`], which refuses an id whose parent differs. A
    /// process-wide count would refuse a parent for slots it cannot free.
    pub fn live_count_for(&self, parent_session_id: Uuid) -> usize {
        let (working, awaiting) = self.alive_counts_for(parent_session_id);
        working + awaiting
    }

    /// Check if an agent exists.
    pub fn exists(&self, id: &str) -> bool {
        self.agents
            .read()
            .expect("subagent manager lock poisoned")
            .contains_key(id)
    }

    /// Get the session_id for a sub-agent (needed for resume).
    pub fn get_session_id(&self, id: &str) -> Option<Uuid> {
        self.agents
            .read()
            .expect("subagent manager lock poisoned")
            .get(id)
            .map(|a| a.session_id)
    }

    /// Get the label for a sub-agent (needed for result delivery on paths
    /// other than spawn — #1197).
    pub fn get_label(&self, id: &str) -> Option<String> {
        self.agents
            .read()
            .expect("subagent manager lock poisoned")
            .get(id)
            .map(|a| a.label.clone())
    }

    /// Get the parent session for a sub-agent (needed for result delivery
    /// on resume completion — #1197).
    pub fn get_parent_session_id(&self, id: &str) -> Option<Uuid> {
        self.agents
            .read()
            .expect("subagent manager lock poisoned")
            .get(id)
            .map(|a| a.parent_session_id)
    }

    /// Format running/paused sub-agents as a compaction preamble block.
    ///
    /// Scoped to `parent_session_id` (#1233). The manager is process-global —
    /// one instance wired into every channel agent — so an unscoped read here
    /// handed every lane on the box every OTHER lane's children, under an
    /// instruction not to duplicate work it never started. `parent_session_id`
    /// (#1183) is the filter that makes the block true for its reader.
    ///
    /// Returns `None` when this session has no children worth reporting. The
    /// block is appended to the compaction summary so the post-compaction agent
    /// can still call `status`, `tell`, and `cancel` on them (#936).
    ///
    /// Two sections, two questions (#1233): live children, and children that
    /// finished before this compaction. The second exists because "finished
    /// while I was compacted" and "never existed" used to read identically —
    /// the roster listed only `Running | AwaitingInput`, so a lane whose child
    /// completed just before compaction found no row at all and reconstructed
    /// the outcome from `git log`. Terminal agents are never removed from the
    /// roster, so the record is still here to report.
    pub fn format_running_for_compaction(&self, parent_session_id: Uuid) -> Option<String> {
        // Split live from finished under ONE lock, using `is_terminal()` rather
        // than a local match on the two live variants: the old code carried its
        // own copy of that predicate and its `_ => continue` arm would silently
        // drop any non-terminal state added to the enum later — the exact defect
        // `SubAgentState::label` exists to prevent (#1080).
        let (active, mut finished): (Vec<_>, Vec<_>) = {
            let agents = self.agents.read().expect("subagent manager lock poisoned");
            let mut active = Vec::new();
            let mut finished = Vec::new();
            for a in agents
                .values()
                .filter(|a| a.parent_session_id == parent_session_id)
            {
                let row = (a.id.clone(), a.label.clone(), a.state.clone());
                if a.state.is_terminal() {
                    finished.push((a.spawned_at, row));
                } else {
                    active.push(row);
                }
            }
            (active, finished)
        };
        if active.is_empty() && finished.is_empty() {
            return None;
        }

        let mut block = String::new();
        if !active.is_empty() {
            block.push_str(
                "## Running Sub-Agents\n\n\
                 These are YOURS — spawned by this session, and still alive when \
                 compaction fired. Use the IDs with `tell` (reach a child in any \
                 state), `cancel` (end its work) or `status` (read its record). \
                 Do NOT spawn duplicates of them.\n\n\
                 This is a snapshot of the children alive at the moment of \
                 compaction, NOT an inventory of everything you have spawned: a \
                 child that finished BEFORE this compaction is in the section \
                 below (or absent if it aged out), and one that finishes LATER \
                 leaves no row here — read it with `status <id>`.\n\n\
                 | Agent ID | Label | State |\n\
                 |----------|-------|-------|\n",
            );
            for (id, label, state) in &active {
                block.push_str(&format!("| `{id}` | {label} | {} |\n", state.label()));
            }
        }

        if !finished.is_empty() {
            // Most recent first, bounded: a long-lived session accumulates
            // terminal children for the life of the process, and a compaction
            // document has a budget to respect.
            finished.sort_by_key(|(finished_at, _)| std::cmp::Reverse(*finished_at));
            let shown = finished.len().min(FINISHED_CHILDREN_SHOWN);
            if !active.is_empty() {
                block.push('\n');
            }
            block.push_str(&format!(
                "## Finished Sub-Agents\n\n\
                 Children of this session that had already finished when \
                 compaction fired — most recent {shown}. A finished child is NOT \
                 gone: `tell` continues it in its own context, and `status` reads \
                 its record and output. Their reports are not repeated here.\n\n\
                 | Agent ID | Label | Outcome |\n\
                 |----------|-------|---------|\n",
            ));
            for (_, (id, label, state)) in finished.iter().take(shown) {
                block.push_str(&format!("| `{id}` | {label} | {} |\n", state.label()));
            }
        }

        Some(block)
    }
}

impl Default for SubAgentManager {
    fn default() -> Self {
        Self::new()
    }
}
