use super::cache_impact::CacheEstimate;
use super::compaction::CompactionState;
use super::failure_window;
use super::types::*;
use crate::brain::provider::Provider;
use crate::brain::tools::ToolRegistry;
use crate::services::ServiceContext;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use uuid::Uuid;

/// Maximum number of recently-touched paths surfaced to the agent in
/// the system prompt for any one project. ~12 entries × ~30 tokens
/// each ≈ 400 tokens worst-case — small enough that the win on
/// cross-session continuity dominates the cost.
pub(super) const RECENT_PATHS_CAP: usize = 12;

/// A captured manual provider/model switch: `(epoch, provider, model)`.
/// Used to restore the user's pick after an in-flight turn took a fallback.
type ManualSwitchPin = (u64, Arc<dyn Provider>, String);

/// Live-rebuild handle for the system brain (#213).
///
/// The system brain was historically built once at startup and cached as a
/// static string, so edits to brain files (manual, `write_opencrabs_file`,
/// `self_improve`) were invisible until the process restarted. This handle
/// rebuilds the brain from disk on the next turn whenever a brain file's
/// mtime advances, and otherwise returns the byte-identical cached render so
/// the provider prompt cache stays warm when nothing changed.
///
/// Cheap to clone (it's an `Arc`), so a provider/model rebuild can carry the
/// same handle (and its warm cache) forward without re-reading disk.
#[derive(Clone)]
pub struct BrainRebuild {
    inner: Arc<BrainRebuildInner>,
}

/// #1106: what the compaction-time budget enforcement DID, for the
/// continuation notice. Reported from the applied outcome, never from the
/// manifest's intent (the #1099 defect: a card claimed `dropped: editor.md`
/// while the refusal had kept the file).
///
/// The enforcement carries NO streak constant: the budget is applied at EVERY
/// compaction, not after a run of them. A compaction is the one instant the
/// system prompt is rewritten anyway, so enforcing there costs nothing, while
/// deferring charged the window for every turn in between. `compaction_streak`
/// itself survives — it still feeds `compaction_loop_guard` (#226) — but it no
/// longer gates the budget.
pub(crate) struct RetainedSetEnforcement {
    /// Retained-set tokens measured BEFORE any shed, against `budget`.
    pub measured_before: usize,
    /// The token budget the set had to fit.
    pub budget: usize,
    /// The specs actually unregistered, in the order `shed_order` chose.
    pub shed: Vec<String>,
}

struct BrainRebuildInner {
    loader: crate::brain::prompt_builder::BrainLoader,
    runtime_info: Option<crate::brain::prompt_builder::RuntimeInfo>,
    /// Append `LAZY_TOOLS_PROMPT` after the brain, matching startup assembly.
    lazy_tools: bool,
    /// Headless surface (#129): the lazy-tools roster filters out the
    /// interactive-only pair (`suggest_options`, `session_notify`) so the
    /// prompt never advertises a tool the registry gate removed. Shared
    /// atomically so `set_headless` can flip it on an existing handle whose
    /// `Arc` is cloned elsewhere (channel factory sets headless after
    /// `with_brain_rebuild`) — every clone observes the flip.
    headless: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// Whether this session holds `spawn_agent`, and therefore whether the
    /// parent-only delegation tail of the preamble is owed to it. Read from
    /// the tool REGISTRY (`with_tool_registry`), never from a policy guess, so
    /// the law and the roster cannot disagree. Shared atomically for the same
    /// reason as `headless`: the registry is attached after
    /// `with_brain_rebuild`, so every clone of the handle must observe the
    /// flip. Initialised `false` — failing closed means a parent briefly
    /// missing delegation law (recoverable), never a child told to spawn
    /// (not recoverable).
    can_spawn_agent: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// Live working-directory handle shared with tool execution. `/cd` mutates
    /// it, so reading it each render lets the project-directive scan follow the
    /// current directory instead of the frozen startup path baked into
    /// `runtime_info`. `None` disables the follow (brain rebuild without a
    /// working-dir source, e.g. some tests).
    live_cwd: Option<Arc<std::sync::RwLock<std::path::PathBuf>>>,
    cache: std::sync::RwLock<BrainCache>,
}

struct BrainCache {
    mtime: std::time::SystemTime,
    /// The working directory this render was built for. A `/cd` changes it and
    /// forces a rebuild so the directive index follows the current project.
    cwd: Option<std::path::PathBuf>,
    /// Newest mtime across the directive files under `cwd`. Advances when a
    /// directive file is added/edited/removed, forcing a rebuild so the index
    /// never goes stale.
    dir_mtime: Option<std::time::SystemTime>,
    rendered: String,
}

impl BrainRebuild {
    /// Build a handle seeded with the brain already assembled at startup.
    /// The seed is returned verbatim until a brain file changes on disk, so
    /// no work happens and the prompt cache stays warm on the common path.
    pub fn new(
        loader: crate::brain::prompt_builder::BrainLoader,
        runtime_info: Option<crate::brain::prompt_builder::RuntimeInfo>,
        lazy_tools: bool,
        seed: String,
        live_cwd: Option<Arc<std::sync::RwLock<std::path::PathBuf>>>,
        headless: bool,
    ) -> Self {
        let mtime = loader.brain_files_mtime();
        let cwd = live_cwd
            .as_ref()
            .and_then(|h| h.read().ok().map(|p| p.clone()));
        let dir_mtime = cwd
            .as_deref()
            .and_then(crate::brain::directives::directives_mtime);
        Self {
            inner: Arc::new(BrainRebuildInner {
                loader,
                runtime_info,
                lazy_tools,
                headless: Arc::new(std::sync::atomic::AtomicBool::new(headless)),
                // The registry has not been attached yet at construction
                // (channels/factory.rs attaches it after
                // `with_brain_rebuild`), so a read here would gate nothing.
                // `with_tool_registry` resolves it from the registry instead.
                can_spawn_agent: Arc::new(std::sync::atomic::AtomicBool::new(false)),
                live_cwd,
                cache: std::sync::RwLock::new(BrainCache {
                    mtime,
                    cwd,
                    dir_mtime,
                    rendered: seed,
                }),
            }),
        }
    }

    /// Flip the headless roster filter (#129) on this handle. Called via
    /// `AgentService::with_headless` (the channel factory sets headless AFTER
    /// `with_brain_rebuild`, so the handle already exists and must be
    /// updated in place). Any cached render made under the OLD flag is
    /// invalidated so the next render rebuilds with the new roster.
    pub fn set_headless(&mut self, headless: bool) {
        self.inner
            .headless
            .store(headless, std::sync::atomic::Ordering::SeqCst);
        // A cached render made under the OLD flag is now wrong — drop it so
        // the next render rebuilds with the new roster instead of returning
        // the stale (full-roster) render verbatim on the warm path. No clone
        // fork: the atomic flag is shared, so every handle clone observes
        // the flip; only the cache needs clearing.
        let mut cache = self.inner.cache.write().expect("brain cache lock poisoned");
        cache.mtime = std::time::SystemTime::UNIX_EPOCH;
    }

    /// Flip the parent-preamble gate on this handle: `true` when this session
    /// holds `spawn_agent`, `false` when it does not. Called via
    /// `AgentService::with_tool_registry`, which is where the registry becomes
    /// known (the channel factory attaches it AFTER `with_brain_rebuild`, so a
    /// construction-time read would see no registry and gate nothing).
    ///
    /// Any cached render made under the OLD flag is invalidated so the next
    /// render rebuilds with the new tail instead of returning the stale render
    /// verbatim on the warm path — exactly the `set_headless` contract.
    pub fn set_can_spawn_agent(&mut self, can_spawn_agent: bool) {
        self.inner
            .can_spawn_agent
            .store(can_spawn_agent, std::sync::atomic::Ordering::SeqCst);
        // A cached render made under the OLD flag is now wrong — drop it so
        // the next render rebuilds with the new tail. No clone fork: the
        // atomic flag is shared, so every handle clone observes the flip;
        // only the cache needs clearing.
        let mut cache = self.inner.cache.write().expect("brain cache lock poisoned");
        cache.mtime = std::time::SystemTime::UNIX_EPOCH;
    }

    /// The system brain for this turn. Returns the cached render unless a
    /// brain file changed, the working directory changed (`/cd`), or a project
    /// directive file was added/edited/removed. In any of those cases it
    /// rebuilds from disk and updates the cache; otherwise it returns the
    /// byte-identical cached render so the provider prompt cache stays warm.
    pub fn render(&self) -> String {
        let i = &self.inner;
        let latest = i.loader.brain_files_mtime();
        let cwd = i
            .live_cwd
            .as_ref()
            .and_then(|h| h.read().ok().map(|p| p.clone()));
        let dir_mtime = cwd
            .as_deref()
            .and_then(crate::brain::directives::directives_mtime);
        {
            let cache = i.cache.read().expect("brain cache lock poisoned");
            if latest <= cache.mtime && cwd == cache.cwd && dir_mtime <= cache.dir_mtime {
                return cache.rendered.clone();
            }
        }
        let runtime_info = self.effective_runtime_info(cwd.as_deref());
        // Read the capability ONCE so both builders see the same value: the
        // delegation tail and the tool roster must not be able to disagree
        // within a single render.
        let can_spawn_agent = i.can_spawn_agent.load(std::sync::atomic::Ordering::SeqCst);
        let mut brain = i
            .loader
            .build_core_brain(runtime_info.as_ref(), can_spawn_agent);
        if i.lazy_tools {
            brain.push_str(&crate::brain::tools::catalog::tool_access_prompt(
                i.headless.load(std::sync::atomic::Ordering::SeqCst),
            ));
        }
        let mut cache = i.cache.write().expect("brain cache lock poisoned");
        *cache = BrainCache {
            mtime: latest,
            cwd,
            dir_mtime,
            rendered: brain.clone(),
        };
        brain
    }

    /// The frozen `runtime_info` with its `working_directory` overridden by the
    /// live cwd (tilde-collapsed for display and cache-key stability), so the
    /// directive scan and the "Working directory" line follow `/cd`. When no
    /// live cwd is available the frozen value is used unchanged.
    fn effective_runtime_info(
        &self,
        cwd: Option<&std::path::Path>,
    ) -> Option<crate::brain::prompt_builder::RuntimeInfo> {
        match (self.inner.runtime_info.clone(), cwd) {
            (Some(mut ri), Some(path)) => {
                ri.working_directory = Some(crate::brain::tools::error::collapse_home(path));
                Some(ri)
            }
            (other, _) => other,
        }
    }
}

/// A session's turn mutex handle (#1085). `Arc` so a caller can take an
/// OWNED guard (`lock_owned`) that is `'static` and therefore survives the
/// whole turn across every await, released by `Drop` on any exit path.
pub(crate) type SessionTurnLock = Arc<tokio::sync::Mutex<()>>;

/// Process-wide per-session turn mutexes (#1085).
///
/// The mutexes are keyed by session id and shared by EVERY `AgentService`
/// instance in the process, because several coexist over the same sessions
/// (see the `session_turns` field doc). A per-instance map would serialise
/// turns within one surface only — the TUI would still race a channel, and a
/// cron job would still race both.
///
/// Process-wide rather than per-service, following the `plan_files`
/// `session_locks` / `seen_skills` idiom so every service instance and every
/// consumer shares one lock per session. Per session, so unrelated chats never
/// wait on each other.
///
/// The map lock is taken only for the lookup/insert and never held across an
/// await; a poisoned map is recovered rather than panicking the daemon (the
/// same posture `plan_files::locks_for` takes).
pub(crate) fn session_turn_locks() -> &'static std::sync::Mutex<HashMap<Uuid, SessionTurnLock>> {
    static LOCKS: std::sync::OnceLock<std::sync::Mutex<HashMap<Uuid, SessionTurnLock>>> =
        std::sync::OnceLock::new();
    LOCKS.get_or_init(|| std::sync::Mutex::new(HashMap::new()))
}

/// The session's turn mutex, created on first use (#1085).
pub(crate) fn turn_lock_for(session_id: Uuid) -> SessionTurnLock {
    Arc::clone(
        session_turn_locks()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .entry(session_id)
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(()))),
    )
}

/// Agent Service for managing AI conversations
pub struct AgentService {
    /// Default LLM provider — used for brand-new sessions that haven't
    /// had an explicit provider choice yet, and for channels / callers
    /// that invoke the agent without a session_id.
    pub(super) provider: std::sync::RwLock<Arc<dyn Provider>>,

    /// Per-session provider isolation. Every session that has ever been
    /// seen (via `/models` pick, `load_session`, or first agent turn)
    /// gets its own `Arc<dyn Provider>` here. In-flight agent turns
    /// read their session's entry via `provider_for_session(id)` so a
    /// foreground pane-switch or model-pick on a DIFFERENT session
    /// can't yank the active provider out from under a background
    /// turn. Before this map, `self.provider` was a single shared
    /// pointer — opening `/sessions` during a 47s cargo-clippy on one
    /// pane silently rewrote the running turn's endpoint to whatever
    /// the other session had saved (2026-04-17 17:01 logs).
    pub(super) session_providers: std::sync::RwLock<HashMap<Uuid, Arc<dyn Provider>>>,

    /// Per-session model name overrides. `swap_provider_for_session`
    /// installs a fresh provider whose `default_model()` reflects the
    /// global config rather than the model the session actually wants
    /// (e.g. the user switched from `qwen-3.7-plus` to `qwen-3.7-max`
    /// in Telegram). The actual LLM request reads the right model from
    /// the session DB row via `tool_loop`, but every "current model"
    /// display surface goes through `provider_model_for_session()`,
    /// which used to surface the provider default instead. This map
    /// captures the per-session pick so the display stays in sync with
    /// what's actually being sent on the wire.
    pub(super) session_models: std::sync::RwLock<HashMap<Uuid, String>>,

    /// Captures a USER's manual provider/model switch so an in-flight turn's
    /// automatic fallback can't permanently overwrite it. Maps session →
    /// `(epoch, provider, model)`. A turn snapshots the epoch at start; if it
    /// changed by the time the turn finishes, the user switched mid-turn and
    /// `run_tool_loop_inner` RESTORES this pinned pair AFTER the turn
    /// completes. Crucially this happens off the completion path — the turn
    /// always runs to a full response first, so honoring the switch can never
    /// drop or contaminate the request (the 2026-06-08 regression came from
    /// suppressing the fallback's model-sync event mid-turn; this never does).
    pub(super) manual_switch: std::sync::RwLock<HashMap<Uuid, ManualSwitchPin>>,

    /// What a plan-mode provider override replaced, so the session can be put
    /// back when the plan ends (#792).
    ///
    /// Without this the override would be permanent. `ensure_session_provider_restored`
    /// early-returns whenever the session already has a `session_providers`
    /// entry, so a swap left in the map is never undone by the normal restore
    /// path: the session would silently keep running on the planning model
    /// long after the plan archived, with the footer showing it as if the user
    /// had chosen it. That is the #704/#705 silent-switch failure exactly.
    pub(super) plan_mode_swap:
        std::sync::RwLock<HashMap<Uuid, super::plan_mode_provider::PlanModeSwap>>,

    /// Per-session context window overrides. When a session's provider
    /// has a custom `configured_context_window()`, it's cached here so
    /// compaction and budget checks use the correct window even when
    /// the global provider changes (e.g. user switches models on another
    /// pane). Mirrors the `session_providers` pattern.
    pub(super) session_context_limits: std::sync::RwLock<HashMap<Uuid, u32>>,

    /// Per-session TURN guard (#1085) — the one map here that is not data
    /// isolation but mutual exclusion.
    ///
    /// Every other map in this struct isolates per-session DATA so a
    /// concurrent reader on another pane cannot see the wrong value. None of
    /// them serialises EXECUTION, so two turn loops could drive the same
    /// session at once and interleave their appends into its transcript.
    /// Measured live on 2026-11-28, session `330a0579-3b41-4e39-bd17-d1c814f5cdcf`:
    /// one loop logged `messages=3` at `09:36:39.441`, another logged
    /// `messages=55` at `09:36:41.186` — 1.7 s apart, two loops, one
    /// transcript. The user's conversation history was silently corrupted:
    /// each loop built context from a snapshot the other had already moved
    /// past, and both wrote assistant rows into the gap.
    ///
    /// The value is a `tokio::sync::Mutex`, NOT a `std::sync::Mutex`: a turn
    /// runs for minutes and awaits constantly (provider call, tool dispatch,
    /// DB writes), and a blocking mutex held across an await would stall a
    /// runtime worker thread — the classic async deadlock. Callers take an
    /// OWNED guard (`Arc` clone → `lock_owned`) so the guard is `'static` and
    /// a `Drop` releases it on every exit path: normal return, error return,
    /// cancellation and panic. `run_tool_loop_inner` has dozens of early
    /// returns, which is exactly why paired acquire/release calls were not an
    /// option.
    ///
    /// Entries are never removed, mirroring `session_providers` /
    /// `session_context_limits`: one `Arc` per session that has ever run a
    /// turn is a few dozen bytes, and a removal step would have to prove no
    /// other task is about to clone the same `Arc` — the race that makes
    /// cleanup here worse than the leak.
    ///
    /// This field is a CACHE, not the source of truth. The mutexes themselves
    /// live in [`session_turn_locks`], a process-wide table, because a process
    /// holds SEVERAL `AgentService` instances over the same sessions — the TUI
    /// builds its own, each channel builds its own through
    /// `ChannelFactory::create_agent_service_full`, and cron, A2A, RSI and
    /// sub-agents build more. A purely per-instance map would let a cron job
    /// and a Telegram turn on the same session (or the TUI and a channel)
    /// hold two different mutexes and interleave exactly as before. The cache
    /// exists so the common path does not take the global map lock on every
    /// turn; both resolve to the same `Arc` per session id.
    pub(super) session_turns: std::sync::RwLock<HashMap<Uuid, SessionTurnLock>>,

    /// Per-session counter of consecutive primary-provider failures
    /// that needed a successful fallback rescue. Used to delay the
    /// "stick the fallback as session's provider" decision until we
    /// have strong evidence the primary is genuinely broken — not
    /// just temporarily blipping. Resets to 0 on any primary success
    /// (which is the common case for transient outages where the
    /// primary recovers on the very next request).
    ///
    /// When `STICKY_FALLBACK_THRESHOLD` (4 — see the fallback-success
    /// commit site in `tool_loop.rs`) rescues land inside
    /// `failure_window::STICKY_FALLBACK_WINDOW`, the fallback gets
    /// persisted into `session_providers` and the per-session model
    /// override; before then the fallback rescues only this single
    /// request and the primary is restored for the next one.
    ///
    /// Timestamps rather than a running count so a rescue expires on its
    /// own instead of being wiped by the next primary success (#1667).
    pub(super) session_primary_failure_streak:
        std::sync::RwLock<HashMap<Uuid, Vec<std::time::Instant>>>,

    // #138 part 2: the active-skill set no longer lives here. It is now a
    // process-wide registry in `brain::tools::seen_skills`, persisted on the
    // `session_seen_skills.active` column — so a restart repopulates it and
    // every consumer (re-injection, inventory stamp) reads the same set.
    /// Per-session flag: has the pre-compaction context-pressure warning
    /// (#909) already been emitted for the current band entry? Set true when
    /// the warning fires (usage in 55-64% band), cleared when usage drops
    /// below 55% so a fresh entry into the band warns again. Keeps the
    /// transient nudge to once-per-entry instead of every turn.
    pub(super) session_pressure_warned: std::sync::RwLock<HashMap<Uuid, bool>>,
    // #1032: a per-session `session_turn_generation` counter used to sit here,
    // documented as the witness that let idle consolidation "discard stale
    // results when the turn advances". It was never compared against anything.
    // What actually invalidates a background summary is the compaction
    // BOUNDARY's identity — `PendingCompaction::spawn_boundary_rowid`, compared
    // against the current anchor in `resolve_pending_compaction` (#1023) — since
    // `messages` is append-only and only a new RESTART marker can replace the
    // window a summariser read.
    /// Observed wall-clock duration of each session's last SUCCESSFUL
    /// compaction (#29 E2). Feeds the `predicted` ETA hint on the next
    /// Per-session compaction trend and loop-guard state (#438 S1). Read by the
    /// compactor prompt, the shed, and the guard; reset by a committed tool
    /// result. Bounded by `remove_session_provider`, like its siblings.
    pub(super) session_compaction_state: std::sync::RwLock<HashMap<Uuid, CompactionState>>,

    /// `Compacting` event — grounded in what actually happened instead of a
    /// static guess. Written at CompactionSummary emit, read at Compacting
    /// emit; same per-session map pattern as `session_pressure_warned`.
    pub(super) last_compaction_elapsed: std::sync::RwLock<HashMap<Uuid, std::time::Duration>>,

    /// The cache-invalidation estimate for each session's NEXT provider
    /// response (#1025), written when a mutating action lands and TAKEN by the
    /// first usage report after it.
    ///
    /// This is what turns the estimate into a measurement: the `cache_outcome`
    /// record compares the two in one line, so a systematically wrong estimate
    /// is visible instead of being trusted forever. Taken (removed) on read,
    /// not merely read — a later response has a different prefix and comparing
    /// it against an older estimate would be arithmetic across two prompts.
    pub(super) pending_cache_estimate: std::sync::RwLock<HashMap<Uuid, CacheEstimate>>,

    /// Mirrors `[agent] background_compaction` from config.toml. Default true.
    pub(super) background_compaction: bool,
    /// Summariser tasks running against a snapshot of a session's context
    /// while that session keeps taking turns. At most one per session: a
    /// second would summarise a conversation the first is about to replace.
    ///
    /// Entries are taken OUT of the map to be awaited, never awaited under
    /// the lock. Nothing in here is ever cancelled to make room — see
    /// `super::compaction::PendingCompaction`.
    pub(super) pending_compactions:
        std::sync::Mutex<HashMap<Uuid, super::compaction::PendingCompaction>>,

    /// Weak back-reference for idle-compaction callbacks spawned from `Arc` (#1023).
    pub(super) self_weak: std::sync::Mutex<Option<std::sync::Weak<AgentService>>>,
    /// Progress sink captured at idle consolidation spawn for post-turn receipts (#1023).
    pub(super) idle_compaction_receipts:
        std::sync::Mutex<HashMap<Uuid, super::types::ProgressCallback>>,

    /// Per-session ring buffer of outgoing assistant texts (#957). The
    /// cross-turn announcement guard: near-identical turn-final texts that
    /// repeat within the ring nudge once, then abort. Lives here (not in
    /// the per-turn context) because the context is reloaded from the DB
    /// each turn while the loop spans turns. Restart re-arms the guard —
    /// same accepted semantics as #507's flags.
    pub(super) session_outgoing_text_ring:
        std::sync::RwLock<HashMap<Uuid, super::announcement_loop::OutgoingTextRing>>,

    /// Per-tool health annotations (#1706). Success rates from the feedback
    /// ledger, surfaced as description suffixes on the tool schemas the model
    /// sees, so routing decisions use recorded reality instead of stale
    /// marketing descriptions. The ledger is queried by a fire-and-forget
    /// task at most once per refresh interval; request-path reads only touch
    /// this cache (the schema-build path is sync and must not block on the
    /// DB). First process start serves an empty map for the milliseconds
    /// until the first refresh lands, which is the correct degradation: no
    /// data, no warnings.
    pub(super) tool_health_cache:
        std::sync::Arc<std::sync::RwLock<super::feedback::ToolHealthCache>>,

    /// Per-session tool-USE hint windows (#1170).
    ///
    /// The miss-path hints (#767) are unlimited: a tool call that fails gets
    /// guidance every time, because that is the moment it is needed. Guidance
    /// on a call that SUCCEEDED has no such claim, so it is windowed: one
    /// block per distinct tool, at most `MAX_TOOL_USE_HINTS` (3) tools per
    /// window, and the window restarts at every compaction. That bounds hint
    /// context at ≈2.7 KB per window regardless of session length.
    ///
    /// Keyed per session so two concurrent sessions never consume each
    /// other's slots. The window lives here rather than in the per-turn
    /// context because the context is reloaded from the DB each turn while
    /// the window must span turns up to the compaction boundary.
    ///
    /// The guard inside is synchronous and never held across an await — see
    /// `crate::brain::hints::ToolUseHintWindows`, which matches the
    /// `std::sync::RwLock<HashMap<..>>` convention of its siblings above.
    pub(super) tool_use_hint_windows: crate::brain::hints::ToolUseHintWindows,

    /// Service context for database operations
    pub(super) context: ServiceContext,

    /// Tool registry for executing tools
    pub(super) tool_registry: Arc<ToolRegistry>,

    /// Maximum tool execution iterations (0 = unlimited, relies on loop detection)
    pub(crate) max_tool_iterations: usize,

    /// System brain template — the brain assembled at startup. Used as the
    /// seed for `brain_rebuild` and by token-estimate floors; the live prompt
    /// sent each turn comes from `live_system_brain()`.
    pub(super) default_system_brain: Option<String>,

    /// When set, the system brain is rebuilt from disk on the next turn
    /// whenever a brain file changes, so edits take effect without a restart
    /// (#213). `None` → the static `default_system_brain` is used as-is.
    pub(super) brain_rebuild: Option<BrainRebuild>,

    /// Whether to auto-approve tool execution
    pub(super) auto_approve_tools: bool,
    /// Audit recording (#1705): when true, read-class tool calls persist a
    /// `turn_retrievals` row and turn finalization persists a
    /// `turn_outcomes` row for the /audit viewer. Resolved from
    /// `[features] audit_recording` once at construction (same policy as
    /// the other flattened flags) so the per-call gate is a bool check.
    pub(super) audit_recording: bool,
    /// Claude tasks started during the CURRENT turn, per session (#1776
    /// seam 3). Cleared at turn entry (run_tool_loop_inner); membership at
    /// notification time decides mid-turn-silent vs post-exit-survivor.
    pub(super) claude_turn_tasks: std::sync::Mutex<super::background_tasks::ClaudeTurnTasks>,

    /// Headless session (#129): no live user surface (CLI one-shot run, cron
    /// daemon execute, sub-agent spawn). Stamped into every
    /// ToolExecutionContext so interactive-only tools (session_notify,
    /// suggest_options) hard-error if invoked anyway — the belt-and-braces
    /// backstop behind the registry-level exclusion. Default `false`.
    pub(super) headless: bool,

    /// Whether this service is a SUB-AGENT session rather than a root (#1247).
    ///
    /// A DECLARED fact, stamped by the constructor that builds the child
    /// (`subagent_host/spawn.rs`, and `subagent_host/resume_run.rs` beside it),
    /// and read by the turn loop to decide the mid-run progress nudge.
    ///
    /// Deliberately not inferred from `subagent_manager`: that handle is only
    /// wired by ROOT-side constructors, so inside a child's own service it is
    /// `None` and every probe of it answered "not a child" — the #1247 defect,
    /// where the #1245 nudge was dead code behind a green suite. Also
    /// deliberately not a proxy for "may this session spawn" — that is what
    /// `ToolExecutionContext.subagent_manager` means to the plan and bash
    /// tools, and overloading one flag with both meanings is how the wrong
    /// predicate read as plausible.
    ///
    /// A plain `bool`, unlike `headless`: nothing toggles it at runtime (a
    /// session is a child for its whole life), so the `Arc<AtomicBool>` the
    /// headless flag needs for the factory's post-construction flip would be
    /// machinery with no writer. Default `false` — a root.
    pub(super) child_session: bool,

    /// When true, suppress the playful post-compaction narration.
    /// Mirrors `[agent] silent_compaction` from config.toml. Default
    /// is `false` — users have called out the post-compaction
    /// one-liners as a delight feature; corporate / customer-facing
    /// deployments can opt out by setting the flag.
    pub(super) silent_compaction: bool,

    /// Optional `provider/model` pin for the compaction summariser (#1007).
    pub(super) compaction_summariser_model: Option<String>,

    /// Continuation-document token budget for compaction (#1275), mirrored from
    /// `[agent] compaction_summary_max_tokens`. `None` = the shipped default
    /// (`COMPACTION_SUMMARY_MAX_TOKENS`), resolved at each use by
    /// `resolved_compaction_summary_max_tokens`.
    ///
    /// Copied at construction like its neighbours: the setting is read when the
    /// service is built, so it is a per-service value rather than a global.
    pub(super) compaction_summary_max_tokens: Option<u32>,

    /// When true, ship only CORE tool schemas + `tool_search` per request and
    /// let the agent activate extended tools on demand. Mirrors `[agent]
    /// lazy_tools`. Default false — see `AgentConfig::lazy_tools`.
    pub(super) lazy_tools: bool,

    /// Cap for concurrent tool execution within one turn (`[agent]
    /// max_concurrent`, clamped to at least 1). Copied at construction like
    /// its neighbors; config hot-reload rebuilds channel services.
    pub(super) max_concurrent: usize,

    /// Context window limit in tokens from config
    pub(super) context_limit: u32,

    /// Max output tokens for API calls from config
    pub(super) max_tokens: u32,

    /// Callback for requesting tool approval from user
    pub(super) approval_callback: Option<ApprovalCallback>,

    /// Deprecated stub kept for layout stability.
    /// discrete-choice question and block until they pick an option.
    /// Set by channel handlers during agent service construction
    /// (Telegram inline keyboard, Discord components, etc.); None on
    /// channels with no interactive surface.
    /// Callback for reporting progress during tool execution
    pub(super) progress_callback: Option<ProgressCallback>,

    /// Callback for checking queued user messages between tool iterations
    pub(super) message_queue_callback: Option<MessageQueueCallback>,

    /// Symmetric producer for the message queue (#722): lets a background-task
    /// watcher push a completion into a session's queue so the resume rides the
    /// same drain path. Set per-surface (TUI / channels).
    pub(super) message_enqueue_callback: Option<super::types::MessageEnqueueCallback>,

    /// Background-task manager (#722), created when an enqueue callback is wired.
    /// bash hands long commands here so they run detached and resume the session
    /// on completion. `None` on surfaces without the enqueue producer, in which
    /// case bash just runs inline as before.
    pub(super) background_manager:
        Option<std::sync::Arc<super::background_tasks::BackgroundTaskManager>>,

    /// Callback for requesting sudo password from user
    pub(super) sudo_callback: Option<SudoCallback>,

    /// Callback for requesting SSH password from user (for `ssh`, `scp`,
    /// `rsync` invocations whose key auth fails). Same shape as
    /// `sudo_callback` — wired by the TUI to a password dialog and by
    /// channels (future) to an approval card.
    pub(super) ssh_callback: Option<SshPasswordCallback>,

    /// Global working directory. Retained as the SEED for per-session handles
    /// and a fallback for callers without a session id; per-session isolation
    /// lives in `session_working_dirs` so a background session's `cd` cannot
    /// contaminate the foreground session's prompt or tools (#703).
    pub(super) working_directory: Arc<std::sync::RwLock<std::path::PathBuf>>,

    /// Per-session working directory isolation (#703). Every session that runs
    /// a turn gets its own `Arc<RwLock<PathBuf>>`, seeded from `working_directory`
    /// on first use. Tool execution, the Runtime Info prompt line, recent-paths,
    /// and the request cwd all resolve THIS session's handle — so two sessions in
    /// different directories can run concurrently without leaking each other's
    /// cwd. Mirrors the `session_providers` per-session pattern.
    pub(super) session_working_dirs:
        std::sync::RwLock<HashMap<Uuid, Arc<std::sync::RwLock<std::path::PathBuf>>>>,

    /// Sessions whose persisted `sessions.working_directory` has already been
    /// read back from the DB in THIS process (#1223).
    ///
    /// The restore used to be gated on `session_working_dir_unset`, i.e. "no
    /// handle yet". That reads as "the first turn", but a handle is created by
    /// the first `get_working_directory_for_session` call, and the tool loop
    /// reads this session's cwd to build the prompt and the Runtime Info line
    /// well before it reaches the restore. So by the time the guard ran it was
    /// always false and the restore never executed — the persisted directory
    /// was ignored for the whole life of every channel session.
    ///
    /// A separate marker is the fix: it records the decision (the DB has been
    /// consulted) rather than inferring it from a side effect (a handle exists),
    /// so a read anywhere in the turn cannot disarm the restore, and a later
    /// `/cd` in the same process still wins because the marker is claimed once.
    pub(super) session_cwd_restored: std::sync::RwLock<HashSet<Uuid>>,

    /// Brain path (~/.opencrabs/) for loading brain files
    pub(super) brain_path: Option<std::path::PathBuf>,

    /// Notification channel — fired after every `run_tool_loop` completion so
    /// the TUI can refresh when a remote channel (Telegram/WhatsApp/…) updates
    /// the shared session.
    pub(super) session_updated_tx:
        Option<tokio::sync::mpsc::UnboundedSender<super::types::ChannelSessionEvent>>,

    /// Fallback providers for rate-limit recovery, built from
    /// `[providers.fallback]`. When the primary provider hits a rate/account
    /// limit mid-stream, these are tried in order.
    ///
    /// Behind a lock since #1249: the chain used to be built once at
    /// construction and never touched again, so editing `fallback_chain` in
    /// config.toml had no effect until a full restart. The ConfigWatcher
    /// hot-swapped the PRIMARY provider and left this list frozen, which is how
    /// a provider deleted from the chain kept serving turns for hours. Read
    /// through [`AgentService::fallback_chain_snapshot`]; replace through
    /// [`AgentService::reload_fallback_providers`].
    pub(super) fallback_providers: std::sync::RwLock<Vec<Arc<dyn Provider>>>,

    /// Tracks spawned sub-agents. Shared with the subagent tools; stored here
    /// so compaction can inject running agent IDs into the post-compaction
    /// summary (#936). `None` when the agent was constructed without the
    /// manager (child agents, tests that don't need it).
    pub(super) subagent_manager: Option<Arc<crate::brain::tools::subagent::SubAgentManager>>,

    /// Channel-manager handle (#148): lets the tool loop derive the ambient
    /// `origin_target` from the session ownership maps. `None` on surfaces
    /// with no channel manager (cron, CLI one-shot, sub-agents, tests).
    pub(super) channel_manager: Option<Arc<crate::channels::ChannelManager>>,

    /// Plan-state session override (#908 option A). When set, this agent's
    /// tool contexts resolve plan state (plan JSON, design `.md`, pre-init
    /// and autonomy markers, plan-task goal) against the given session
    /// instead of the session the turn runs in. Spawned plan workers carry
    /// the parent's session id here so they operate on the parent's
    /// checklist while their own session stays fresh. `None` — the normal
    /// case — resolves against the session's own id.
    pub(super) plan_session_override: Option<Uuid>,

    /// This agent OWNS the plan its override resolves (#1182). `Some(child
    /// session id)` on a whole-plan delegation: the plan tool may read and
    /// drive `start`/`complete`. `None` keeps the historical rule that an
    /// override is a read-free bookkeeping key.
    pub(super) plan_delegate: Option<Uuid>,
}

/// How long a turn waits for a busy session before giving up (#1085).
///
/// The contention policy is QUEUE with a bounded wait — not reject. The
/// evidence for that choice:
///
/// * Telegram already serialises: `TelegramState::try_begin_turn` (see
///   `channels/telegram/state.rs`) atomically claims the session under one
///   lock and hands a mid-turn message to the running loop's queue instead of
///   starting a second turn. Rejecting here would therefore never fire for
///   Telegram's own inbound path, so it would buy nothing on the channel the
///   incident came from.
/// * Slack, Discord, WhatsApp, Trello, A2A, cron and the TUI background-resume
///   path have NO such gate: each inbound message spawns a task that calls
///   straight into `run_tool_loop`. Two quick messages on a Slack or Discord
///   session today fork two concurrent turns — the exact corruption. A
///   REJECT policy would turn those into user-visible errors on every
///   double-send, i.e. it would break legitimate traffic to fix a bug. Queue
///   keeps the work and makes it correct.
/// * A background completion (`send_push_turn`) or a boot recovery
///   (`resume_interrupted_turn`) can legitimately land while a turn is
///   running; both already have a "the session is busy, hand it to the live
///   turn" story (`BUSY_LANE_WRAPPER`), so waiting is consistent with the
///   existing design rather than fighting it.
///
/// The wait is bounded so a wedged turn cannot pin a caller forever. The
/// timeout surfaces as a named error naming the session and the elapsed wait,
/// rather than a silent hang — a caller that waits forever is indistinguishable
/// from a wedged process at the surface.
///
/// What the bound costs, stated honestly: a turn that times out never starts,
/// so its message is not appended. For a channel message that is a visible
/// error the user can resend; for a push that `deliver_to_session` already
/// routed (`notify_queue::clear_on_delivery` retires the durable row at route
/// time, BEFORE the turn runs), the push is lost. The bound is 15 minutes
/// against turns that normally run seconds-to-minutes, so reaching it means the
/// holding turn is genuinely wedged and a lost push is the lesser failure than
/// an unbounded queue of stuck callers.
const TURN_GUARD_WAIT: std::time::Duration = std::time::Duration::from_secs(15 * 60);

/// Exclusive right to drive one session's turn (#1085).
///
/// Holds the session's `tokio::sync::Mutex` guard, so dropping it — normal
/// return, `?`, cancellation, panic — releases the session for the next turn.
/// Deliberately neither `Clone` nor `Copy`: one turn, one guard. Deliberately
/// a `Drop` type rather than paired `acquire`/`release` calls, because
/// `run_tool_loop_inner` has dozens of early returns and a hand-rolled
/// release would be missed on at least one of them.
///
/// Not `Send`-conditional trickery: `OwnedMutexGuard` is `Send`, so the guard
/// rides the turn's future across awaits, which is precisely what makes the
/// transcript writes atomic with respect to another turn on the same session.
pub(crate) struct TurnGuard {
    /// Kept for the error/log narrative and to prove the guard belongs to the
    /// session it was taken for; the lock itself is the `_guard` field.
    pub(crate) session_id: Uuid,
    /// The held lock. Field order matters only for drop order, and the lock
    /// must be released after any bookkeeping this type grows later, so it
    /// stays last.
    _guard: tokio::sync::OwnedMutexGuard<()>,
}

impl Drop for TurnGuard {
    /// The release point. Every exit from a guarded turn — `return`, `?`,
    /// cancellation, panic — unwinds through here, which is why the guard is
    /// a `Drop` type and not paired acquire/release calls.
    fn drop(&mut self) {
        tracing::debug!(
            "Turn guard released: session {} is free for the next turn (#1085)",
            self.session_id
        );
    }
}

impl AgentService {
    /// Take the per-session turn guard (#1085), waiting if another turn holds
    /// it.
    ///
    /// Policy: QUEUE, bounded by [`TURN_GUARD_WAIT`]. See that constant for
    /// why queue rather than reject. The wait is also bounded by the caller's
    /// cancellation token: a `/stop` or a shutdown while this turn is still
    /// queued returns `Cancelled` immediately instead of sitting out the
    /// timeout.
    ///
    /// Returns `Err(AgentError::Internal)` naming the session on timeout. The
    /// message says a turn was in flight and how long we waited, because the
    /// alternative — hanging silently — is indistinguishable from a wedged
    /// process at the surface.
    ///
    /// Callers must take this at the OUTERMOST turn entry, never nested: the
    /// mutex is not re-entrant, so a second acquire on the same session from
    /// inside a running turn would deadlock until the bound expires.
    ///
    /// # Compaction cannot self-deadlock (the check this fix lives or dies on)
    ///
    /// Compaction is the obvious candidate for re-entering a turn on the same
    /// session, and it was read end to end before this guard was added:
    ///
    /// * In-turn compaction (`try_emergency_head_cuts` → `compact_head_chunk`
    ///   → `compute_compaction_summary`) calls the PROVIDER directly. It does
    ///   not go through `run_tool_loop`, `send_message_with_display` or any
    ///   other guarded entry, so it never tries to re-acquire.
    /// * Background/idle compaction runs on a spawned task
    ///   (`compaction.rs`, `tokio::spawn(summarise)`) and writes its result to
    ///   `pending_compactions`; the APPLY happens back inside the running turn
    ///   at `apply_held_idle_compaction_at_settle`, i.e. on the turn that
    ///   already holds the guard. Nothing on that path takes a second guard.
    /// * `on_idle_compaction_ready` also applies on a live task, but it only
    ///   touches the DB and in-memory compaction state — it starts no turn.
    ///
    /// So the whole compaction family is guard-free by construction, which is
    /// what makes a non-re-entrant mutex safe here.
    pub(crate) async fn acquire_turn_guard(
        &self,
        session_id: Uuid,
        cancel_token: Option<&tokio_util::sync::CancellationToken>,
    ) -> crate::brain::agent::error::Result<TurnGuard> {
        let handle = self.session_turn_handle(session_id);

        // Fast path: uncontended. `try_lock_owned` avoids building the
        // timeout/select machinery for the overwhelmingly common case, which
        // is every turn on an idle session.
        if let Ok(guard) = handle.clone().try_lock_owned() {
            return Ok(TurnGuard {
                session_id,
                _guard: guard,
            });
        }

        let waiting_since = std::time::Instant::now();
        tracing::info!(
            "Turn guard: session {session_id} is busy — queueing this turn behind the running \
             one (#1085)"
        );

        // Slow path: wait, bounded by BOTH the timeout and the caller's
        // cancellation token, so `/stop` or a shutdown while queued returns
        // immediately instead of sitting out the full bound.
        let acquire = handle.lock_owned();
        tokio::pin!(acquire);
        let acquired = match cancel_token {
            Some(token) => {
                tokio::select! {
                    guard = &mut acquire => Some(guard),
                    _ = token.cancelled() => None,
                    _ = tokio::time::sleep(TURN_GUARD_WAIT) => None,
                }
            }
            None => {
                tokio::select! {
                    guard = &mut acquire => Some(guard),
                    _ = tokio::time::sleep(TURN_GUARD_WAIT) => None,
                }
            }
        };

        let Some(guard) = acquired else {
            // Distinguish a cancellation from a timeout: the two need
            // different words, and the caller's own cancel path already knows
            // how to render `Cancelled`.
            if cancel_token.is_some_and(tokio_util::sync::CancellationToken::is_cancelled) {
                return Err(crate::brain::agent::error::AgentError::Cancelled);
            }
            return Err(crate::brain::agent::error::AgentError::Internal(format!(
                "session {session_id} is still running another turn after waiting {:?}; \
                 refusing to start a second concurrent turn (this would interleave the \
                 transcript — #1085). Try again when the running turn finishes.",
                waiting_since.elapsed()
            )));
        };

        tracing::info!(
            "Turn guard: session {session_id} acquired after waiting {:?} for the previous turn \
             (#1085)",
            waiting_since.elapsed()
        );
        Ok(TurnGuard {
            session_id,
            _guard: guard,
        })
    }
}

impl AgentService {
    /// Create a new agent service. Reads agent settings from the provided config.
    pub async fn new(
        provider: Arc<dyn Provider>,
        context: ServiceContext,
        config: &crate::config::Config,
    ) -> Self {
        // #138: hydrate BOTH skill registries (seen + active) from the DB
        // before the first surface can stamp — detached, so construction
        // never blocks (a no-pool test env just skips; see the hydrate fn).
        // Fired here because AgentService::new is the chokepoint every
        // surface (TUI, daemon, cron) constructs its service through;
        // hydrating once per process is sufficient (the registries are
        // process-wide and hydrate is once-only by flag).
        crate::brain::tools::seen_skills::hydrate_from_db();
        Self {
            provider: std::sync::RwLock::new(provider),
            session_providers: std::sync::RwLock::new(HashMap::new()),
            session_models: std::sync::RwLock::new(HashMap::new()),
            manual_switch: std::sync::RwLock::new(HashMap::new()),
            plan_mode_swap: std::sync::RwLock::new(HashMap::new()),
            session_context_limits: std::sync::RwLock::new(HashMap::new()),
            session_turns: std::sync::RwLock::new(HashMap::new()),
            session_primary_failure_streak: std::sync::RwLock::new(HashMap::new()),
            session_pressure_warned: std::sync::RwLock::new(HashMap::new()),
            session_compaction_state: std::sync::RwLock::new(HashMap::new()),
            last_compaction_elapsed: std::sync::RwLock::new(HashMap::new()),
            pending_cache_estimate: std::sync::RwLock::new(HashMap::new()),
            session_outgoing_text_ring: std::sync::RwLock::new(HashMap::new()),
            tool_health_cache: std::sync::Arc::new(std::sync::RwLock::new(
                super::feedback::ToolHealthCache::default(),
            )),
            tool_use_hint_windows: crate::brain::hints::ToolUseHintWindows::default(),
            context,
            tool_registry: {
                let mut registry = ToolRegistry::new();
                // Skill glob gate master switch (#150) — resolved from
                // config once at construction.
                registry.set_skill_gate_enabled(config.agent.skill_glob_gate);
                Arc::new(registry)
            },
            max_tool_iterations: 0, // 0 = unlimited (loop detection is the safety net)
            default_system_brain: None,
            brain_rebuild: None,
            // Resolved from config here, ONCE, so every surface inherits the
            // same answer. It used to default to false and be derived
            // independently at four call sites; the two CLI ones derived it
            // from a flag instead, so a config of `auto-always` was ignored on
            // any path that had no approval callback and every gated tool was
            // denied with "no approval mechanism configured" (#769).
            //
            // Resolving at construction rather than per tool call is
            // deliberate: the policy check that reads config hits the disk, and
            // the tool gate runs for every call.
            auto_approve_tools: crate::utils::approval::policy_auto_approves(
                &config.agent.approval_policy,
            ),
            audit_recording: config.features.audit_recording,
            claude_turn_tasks: std::sync::Mutex::default(),
            headless: false,
            // #1247: a root by default. Only the child constructors
            // (`subagent_host/spawn.rs`, `subagent_host/resume_run.rs`) flip
            // this, so "is this a child?" is a declared fact at the one place
            // a child is built rather than an inference from an optional
            // handle that is `None` exactly where it was being probed.
            child_session: false,
            silent_compaction: config.agent.silent_compaction,
            compaction_summariser_model: config.agent.compaction_summariser_model.clone(),
            compaction_summary_max_tokens: config.agent.compaction_summary_max_tokens,
            background_compaction: config.agent.background_compaction,
            pending_compactions: std::sync::Mutex::new(HashMap::new()),
            self_weak: std::sync::Mutex::new(None),
            idle_compaction_receipts: std::sync::Mutex::new(HashMap::new()),
            lazy_tools: config.agent.lazy_tools,
            max_concurrent: (config.agent.max_concurrent as usize).max(1),
            context_limit: config.agent.context_limit,
            max_tokens: config.agent.max_tokens,
            approval_callback: None,
            progress_callback: None,
            message_queue_callback: None,
            message_enqueue_callback: None,
            background_manager: None,
            sudo_callback: None,
            ssh_callback: None,
            session_working_dirs: std::sync::RwLock::new(HashMap::new()),
            session_cwd_restored: std::sync::RwLock::new(HashSet::new()),
            working_directory: Arc::new(std::sync::RwLock::new(crate::utils::cwd::launch_cwd())),
            brain_path: None,
            session_updated_tx: None,
            fallback_providers: std::sync::RwLock::new(
                Self::build_fallback_providers(config).await,
            ),
            subagent_manager: None,
            channel_manager: None,
            plan_session_override: None,
            plan_delegate: None,
        }
    }

    /// Create an agent service for tests.
    /// Only use in test code where no real user config exists.
    ///
    /// Pins `approval_policy` to a gating value rather than taking the default,
    /// which is `auto-always`. Now that the policy resolves into the tool gate
    /// (#769), inheriting that default would auto-approve every test service
    /// and silently stop the approval tests from reaching the machinery they
    /// exist to cover. Tests that want the grant ask for it explicitly with
    /// `with_auto_approve_tools(true)`, which is what they already did.
    pub async fn new_for_test(provider: Arc<dyn Provider>, context: ServiceContext) -> Self {
        let mut config = crate::config::Config::default();
        config.agent.approval_policy = "ask".to_string();
        Self::new(provider, context, &config).await
    }

    /// Test-only: replace the configured fallback chain after
    /// construction. `Config::default()` carries no fallbacks, so
    /// `new_for_test` produces an empty `fallback_providers` vec —
    /// fine for tests that don't care about cascade behaviour, but
    /// useless for tests that need to verify
    /// `swap_provider_for_session` wraps in a `FallbackProvider`.
    /// Marked `#[doc(hidden)]` because no production caller should
    /// mutate this field after construction.
    ///
    /// Takes `&self`, not `&mut self`: the chain lives behind a `RwLock`, so
    /// the write never needed exclusive access, and `&mut self` made this seam
    /// unusable on an `Arc<AgentService>`. `Arc` is the only shape production
    /// holds these in (every `ChannelFactory` build, every channel session, the
    /// A2A gateway, cron), so a `&mut self` seam could not reach the instances
    /// the #1700 regression test has to drive.
    #[doc(hidden)]
    pub fn set_fallback_providers_for_test(&self, providers: Vec<Arc<dyn Provider>>) {
        *self
            .fallback_providers
            .write()
            .expect("fallback_providers lock poisoned") = providers;
    }

    /// Snapshot of the configured fallback chain.
    ///
    /// Returns a clone (a `Vec` of `Arc`s, so cheap) rather than a guard on
    /// purpose: every caller walks the chain across `.await` points, and a
    /// live guard would both pin a stale list and make the future non-`Send`.
    pub fn fallback_chain_snapshot(&self) -> Vec<Arc<dyn Provider>> {
        self.fallback_providers
            .read()
            .expect("fallback_providers lock poisoned")
            .clone()
    }

    /// Rebuild the fallback chain from a freshly loaded config (#1249).
    ///
    /// Called by the ConfigWatcher next to `swap_provider`, so a
    /// `fallback_chain` edit takes effect on the running process the same way
    /// a primary-provider edit already did. Without this the two halves of the
    /// same config block reloaded at different speeds: the primary
    /// immediately, the chain never — a provider removed from the chain kept
    /// being handed live traffic until the next restart.
    ///
    /// Providers that fail to construct are skipped by
    /// `build_fallback_providers`, exactly as at startup. An empty result is
    /// applied as-is: clearing `fallback_chain` MUST clear the runtime chain,
    /// otherwise removal is unrepresentable.
    pub async fn reload_fallback_providers(&self, config: &crate::config::Config) {
        let rebuilt = Self::build_fallback_providers(config).await;
        let names: Vec<String> = rebuilt.iter().map(|p| p.name().to_string()).collect();
        match self.fallback_providers.write() {
            Ok(mut slot) => {
                let previous: Vec<String> = slot.iter().map(|p| p.name().to_string()).collect();
                *slot = rebuilt;
                if previous == names {
                    tracing::debug!(
                        "ConfigWatcher: fallback chain unchanged ([{}])",
                        names.join(", ")
                    );
                } else {
                    tracing::info!(
                        "ConfigWatcher: fallback chain reloaded — [{}] (was [{}])",
                        names.join(", "),
                        previous.join(", ")
                    );
                }
            }
            Err(e) => tracing::warn!(
                "ConfigWatcher: fallback chain NOT reloaded, lock poisoned: {e} — \
                 the running chain stays [{}]",
                names.join(", ")
            ),
        }
    }

    /// Get the service context
    pub fn context(&self) -> &ServiceContext {
        &self.context
    }

    /// Effective context-window budget. Returns the active provider's
    /// `configured_context_window()` when set (only custom OpenAI-compatible
    /// providers expose one, via `providers.<name>.context_window` in
    /// `config.toml`); otherwise the static `agent.context_limit`.
    ///
    /// Prefer `context_limit_for_session(session_id)` for session-scoped
    /// operations (compaction, budget checks) to avoid cross-session
    /// contamination when the global provider changes.
    pub fn context_limit(&self) -> u32 {
        self.provider()
            .configured_context_window()
            .unwrap_or(self.context_limit)
    }

    /// Whether audit recording (#1705) is enabled: the construction-time
    /// resolution of `[features] audit_recording`. Public because the
    /// /audit viewer lives outside this module (channels/commands.rs, TUI).
    pub fn audit_recording_enabled(&self) -> bool {
        self.audit_recording
    }

    /// Per-session context window budget. Mirrors `provider_for_session`:
    /// returns the cached override for this session if one exists (set by
    /// `swap_provider_for_session`), otherwise falls back to the global
    /// `context_limit()`. This ensures compaction and budget checks use
    /// the correct window even when the user switches models on another pane.
    pub fn context_limit_for_session(&self, session_id: Uuid) -> u32 {
        // Precedence, and why it is this order (#1045, #973):
        //
        //   1. the session cache — a window the user pinned via /models, or one
        //      learned from a served response (#1046). Never overridden.
        //   2. an explicit `providers.<name>.context_window` — the user's
        //      DECLARED budget, which outranks anything derived (#973).
        //   3. the MODEL-keyed window for this session's model (#1045). One
        //      provider entry can serve many families — a gateway combo route
        //      names a fan-out, not a model — so the provider-wide figure
        //      cannot know which model answered while the model id can.
        //   4. the static agent.context_limit.
        //
        // Do not "simplify" 2 and 3 into one lookup: the OpenAI-compatible
        // provider's `context_window(model)` already returns the configured
        // value first, so folding them would look equivalent — but the other
        // providers answer the two questions separately, and #973 is exactly
        // the bug where the explicit override lost to a derived guess.
        if let Ok(map) = self.session_context_limits.read()
            && let Some(&cw) = map.get(&session_id)
        {
            return cw;
        }
        let provider = self.provider_for_session(session_id);
        // Fall back to the session's ACTIVE provider's configured window before
        // the static agent.context_limit default (#609). session_context_limits
        // is only populated on a manual /models swap, so a session that just
        // uses the configured provider would otherwise compact against the 200K
        // default while the flow header shows the provider's real window (e.g.
        // Kimi K3 configured for 1M compacted at ~185K because the budget was
        // silently 200K). Honor the provider window for every session.
        if let Some(cw) = provider.configured_context_window() {
            return cw;
        }
        // Nothing explicit is configured, so ask the model (#1045). Before
        // this, a Claude model reached through a gateway matched no family arm
        // in that provider, fell through here, and was budgeted against the
        // agent default — a 200K budget for a 1M model.
        let model = self.provider_model_for_session(session_id);
        if let Some(cw) = provider.context_window(&model) {
            return cw;
        }
        self.context_limit()
    }

    /// Learn this session's context window from the model that actually
    /// served a response (#1046).
    ///
    /// The gap this closes: `context_limit_for_session` resolves a window
    /// from `configured_context_window()` (provider-wide) and otherwise falls
    /// to the static `agent.context_limit`. A model reached through a gateway
    /// combo route matches no family arm at all, so the budget silently became
    /// the agent default regardless of the model that answered. The response
    /// carries the served id, and `Provider::context_window_for_response`
    /// resolves a family from it.
    ///
    /// Explicit configuration always wins: a provider that declares
    /// `configured_context_window()` is never overridden by a derived value,
    /// and a session the user pinned via `/models` keeps its cached override.
    /// Returns the window it learned, or `None` when it learned nothing.
    pub fn learn_context_window_from_response(
        &self,
        session_id: Uuid,
        response: &crate::brain::provider::types::LLMResponse,
    ) -> Option<u32> {
        let provider = self.provider_for_session(session_id);
        if provider.configured_context_window().is_some() {
            return None;
        }
        let learned = provider.context_window_for_response(response)?;
        if learned == 0 || learned == self.context_limit_for_session(session_id) {
            return None;
        }
        self.session_context_limits
            .write()
            .expect("session_context_limits lock poisoned")
            .insert(session_id, learned);
        Some(learned)
    }

    /// Get max tokens from config
    pub fn max_tokens(&self) -> u32 {
        self.max_tokens
    }

    /// Output budget for a request in `session_id`.
    ///
    /// Context capacity is shared by input, hidden reasoning, and output. On a
    /// bounded route (notably 200K), blindly reserving the global 65,536-token
    /// cap leaves only ~134K for input and turns the 65% compaction boundary
    /// into a near-permanent state. Keep one provider-agnostic policy: reserve
    /// at most 20% of the active window, while preserving the configured cap on
    /// larger windows.
    pub(super) fn request_max_tokens_for_session(&self, session_id: Uuid) -> u32 {
        super::request_budget::bounded_output_tokens(
            self.max_tokens,
            self.context_limit_for_session(session_id),
        )
    }

    /// Get the tool registry
    pub fn tool_registry(&self) -> &Arc<ToolRegistry> {
        &self.tool_registry
    }

    /// Get the progress callback (for preserving across rebuilds)
    pub fn progress_callback(&self) -> &Option<ProgressCallback> {
        &self.progress_callback
    }

    /// Get the message queue callback (for preserving across rebuilds)
    pub fn message_queue_callback(&self) -> &Option<MessageQueueCallback> {
        &self.message_queue_callback
    }

    /// Get the sudo callback (for preserving across rebuilds)
    pub fn sudo_callback(&self) -> &Option<SudoCallback> {
        &self.sudo_callback
    }

    /// Get the SSH password callback (for preserving across rebuilds)
    pub fn ssh_callback(&self) -> &Option<SshPasswordCallback> {
        &self.ssh_callback
    }

    /// Get the working directory (for preserving across rebuilds)
    pub fn working_directory(&self) -> &Arc<std::sync::RwLock<std::path::PathBuf>> {
        &self.working_directory
    }

    /// Get the brain path (for preserving across rebuilds)
    pub fn brain_path(&self) -> &Option<std::path::PathBuf> {
        &self.brain_path
    }

    /// Set the default system brain
    pub fn with_system_brain(mut self, prompt: String) -> Self {
        self.default_system_brain = Some(prompt);
        self
    }

    /// Enable live brain rebuilding from disk (#213). Call AFTER
    /// `with_system_brain` — the already-assembled brain is used as the seed
    /// so the first turns return it verbatim (warm prompt cache) until a brain
    /// file actually changes on disk. `lazy_tools` re-appends the lazy-tools
    /// prompt to match the startup assembly.
    pub fn with_brain_rebuild(
        mut self,
        loader: crate::brain::prompt_builder::BrainLoader,
        runtime_info: Option<crate::brain::prompt_builder::RuntimeInfo>,
        lazy_tools: bool,
    ) -> Self {
        let seed = self.default_system_brain.clone().unwrap_or_default();
        // Share the live working-directory handle so the directive scan follows
        // `/cd`. Same Arc that tool execution and `set_working_directory` use,
        // so runtime mutations are visible on `render`.
        let live_cwd = Some(Arc::clone(&self.working_directory));
        // Headless propagates into the roster filter: a headless service's
        // rebuilt brain must not advertise the interactive-only pair (#129).
        let headless = self.headless;
        self.brain_rebuild = Some(BrainRebuild::new(
            loader,
            runtime_info,
            lazy_tools,
            seed,
            live_cwd,
            headless,
        ));
        self
    }

    /// Carry an existing live-brain handle forward across a service rebuild
    /// (e.g. a `/models` provider swap) so live rebuilding and its warm cache
    /// survive without re-reading disk.
    pub fn with_brain_rebuild_handle(mut self, handle: BrainRebuild) -> Self {
        self.brain_rebuild = Some(handle);
        self
    }

    /// The live-brain handle, if live rebuilding is enabled. Cloned cheaply
    /// (it's an `Arc`) so callers can carry it across a rebuild.
    pub fn brain_rebuild(&self) -> Option<BrainRebuild> {
        self.brain_rebuild.clone()
    }

    /// The root workspace path for brain files, if a brain rebuild handle is wired.
    pub fn brain_workspace_path(&self) -> Option<std::path::PathBuf> {
        self.brain_rebuild
            .as_ref()
            .map(|r| r.inner.loader.workspace_path().to_path_buf())
    }

    /// The system brain to send THIS turn. Rebuilds from disk when a brain
    /// file changed (#213); otherwise returns the cached/static brain. This is
    /// the single source of truth for the prompt — `default_system_brain` is
    /// only a seed and a token-estimate floor.
    pub(super) fn live_system_brain(&self) -> Option<String> {
        match &self.brain_rebuild {
            Some(rebuild) => Some(rebuild.render()),
            None => self.default_system_brain.clone(),
        }
    }

    /// [`live_system_brain`](Self::live_system_brain) with the Runtime Info
    /// block's `Model:`/`Provider:` lines resolved for THIS session. The brain
    /// renders from a `RuntimeInfo` frozen at startup (the default provider),
    /// so a session that swapped providers (per-session `/models` pick,
    /// channel provider sync, sticky fallback) would tell the model it runs
    /// on the startup default and it mis-reports itself when asked. Display
    /// surfaces already resolve via `provider_model_for_session()`; the prompt
    /// must resolve the same way at injection time.
    pub(super) fn live_system_brain_for_session(&self, session_id: Uuid) -> Option<String> {
        let brain = self.live_system_brain()?;
        let model = self.provider_model_for_session(session_id);
        let provider = self.provider_name_for_session(session_id);
        let brain = crate::brain::prompt_builder::override_runtime_model_provider(
            &brain, &model, &provider,
        );
        // The working directory is NOT patched into the brain any more: the live
        // path left the system prompt entirely (it moves on every `/cd`, and the
        // prompt is inside the provider's cached prefix). It reaches the model
        // through the message-tail `[Working directory: ...]` marker and the
        // `cwd=` field on every bash result instead — see
        // `AgentService::augment_user_message`.
        // Headless sessions (#129, owner-approved strip): the FOLLOW-UP
        // SUGGESTIONS paragraph tells the model it MUST call `suggest_options`
        // — a tool the registry gate removes from every headless surface.
        // Strip the paragraph so the prompt stops advertising an absent tool.
        let brain = if self.headless {
            crate::brain::prompt_builder::strip_followup_suggestions(&brain)
        } else {
            brain
        };

        // Inject channel capabilities per session (#1773, port of fork #295).
        // One process serves Telegram, Discord, Slack and cron alike, so the
        // check is per session: Telegram-bound sessions get the renderer
        // capabilities block, and every other session gets none. Channel
        // awareness rides the ownership state; no RuntimeInfo.channel field
        // exists.
        //
        // #1940: this is the ONLY injection site. `inject_channel_capabilities`
        // dispatches to `inject_telegram_channel_capabilities` when
        // `telegram_bound`, so the separate Telegram-only call that used to sit
        // above was dead work — and the `telegram_bound` probe it needed was a
        // byte-for-byte duplicate of this one, which any future gate change
        // would have had to keep in sync.
        //
        // #1260: the generic file-delivery block is gone, so the
        // `channel_bound` probe that used to route Discord/Slack/WhatsApp
        // sessions to it is gone too — a non-Telegram channel-bound session now
        // gets NO channel-capabilities block.
        #[cfg(feature = "telegram")]
        let telegram_bound = self.channel_manager.as_ref().is_some_and(|mgr| {
            !matches!(
                mgr.telegram().channel_ownership_of(session_id),
                super::session_routes::ChannelOwnership::Unknown
            )
        });
        #[cfg(not(feature = "telegram"))]
        let telegram_bound = false;
        // #1258: the capability block lives in
        // `prompts/channel_capabilities.default.md` and a profile may override
        // it at `<profile_home>/prompts/channel_capabilities.md`. The
        // workspace path is the profile home the brain files load from, so an
        // override is honoured here and reloaded on mtime by the loader.
        let profile_home = self.brain_workspace_path();
        let brain = crate::brain::prompt_builder::inject_channel_capabilities_for(
            &brain,
            telegram_bound,
            profile_home.as_deref(),
        );
        Some(brain)
    }

    /// Set maximum tool iterations
    pub fn with_max_tool_iterations(mut self, max: usize) -> Self {
        self.max_tool_iterations = max;
        self
    }

    /// Set the tool registry, and resolve the parent-preamble capability from
    /// it.
    ///
    /// The registry is attached AFTER `with_brain_rebuild` on every channel
    /// path (`channels/factory.rs`), so this is the only moment the capability
    /// is knowable: a construction-time read would see no registry and gate
    /// nothing, silently. The gate keys on `has_tool("spawn_agent")` — the same
    /// authority the model's roster uses — so the delegation law and the tool
    /// list cannot disagree. A handle with no registry yet stays `false`
    /// (closed), which is the safe direction.
    pub fn with_tool_registry(mut self, registry: Arc<ToolRegistry>) -> Self {
        if let Some(rebuild) = self.brain_rebuild.as_mut() {
            rebuild.set_can_spawn_agent(registry.has_tool("spawn_agent"));
        }
        self.tool_registry = registry;
        self
    }

    /// Set whether to auto-approve tool execution
    /// Whether tools run without an interactive approval, after folding the
    /// config policy together with any explicit caller grant.
    pub fn auto_approves_tools(&self) -> bool {
        self.auto_approve_tools
    }

    /// Grant auto-approval on top of whatever the config policy already allows.
    ///
    /// Widens, never narrows. The baseline comes from `approval_policy` in
    /// [`Self::new`], and a caller passing `false` means "I have nothing to add"
    /// rather than "revoke the policy" — `--auto-approve` absent on the CLI must
    /// not cancel a configured `auto-always` (#769). Callers that need approval
    /// back on change the policy, which is the setting that owns this.
    ///
    /// `true` still forces it on for callers with their own grant, such as
    /// subagents whose spawn the parent already approved.
    pub fn with_auto_approve_tools(mut self, auto_approve: bool) -> Self {
        self.auto_approve_tools |= auto_approve;
        self
    }

    /// Mark this service headless (#129): no live user surface. Stamped into
    /// every ToolExecutionContext so interactive-only tools hard-error on
    /// invocation — the backstop behind the registry-level exclusion at
    /// `register_core_agent_tools(headless = true)`. Also propagates into an
    /// existing live-brain handle so the rebuilt roster drops the
    /// interactive-only pair (the channel factory sets headless AFTER
    /// `with_brain_rebuild`, so the handle already exists here and is updated
    /// in place via `BrainRebuild::set_headless`).
    pub fn with_headless(mut self, headless: bool) -> Self {
        self.headless = headless;
        if let Some(rebuild) = self.brain_rebuild.as_mut() {
            rebuild.set_headless(headless);
        }
        self
    }

    /// Whether this service is headless (#129). Exposed for the factory's
    /// per-call override (#1215) and its regression tests, which must observe
    /// the flag the builder actually stamped rather than trust the argument.
    pub fn is_headless(&self) -> bool {
        self.headless
    }

    /// Mark this service as a SUB-AGENT session (#1247).
    ///
    /// Set by the child's own builder chain — `subagent_host/spawn.rs` and the
    /// resume path — and read by the turn loop to decide the progress nudge.
    /// Sibling of [`with_headless`](Self::with_headless), which is set at the
    /// same two sites, but a separate flag on purpose: `headless` also covers
    /// CLI one-shot runs, cron ticks and the RSI engine, none of which has a
    /// parent to report to, so it cannot answer "is there a parent watching?".
    pub fn with_child_session(mut self, child_session: bool) -> Self {
        self.child_session = child_session;
        self
    }

    /// Whether this service is a sub-agent session (#1247). Exposed so the
    /// wiring tests can observe the flag the builder actually stamped, the
    /// same way [`is_headless`](Self::is_headless) is.
    pub fn is_child_session(&self) -> bool {
        self.child_session
    }

    /// Set the approval callback for interactive tool approval
    pub fn with_approval_callback(mut self, callback: Option<ApprovalCallback>) -> Self {
        self.approval_callback = callback;
        self
    }

    /// Set the progress callback for reporting tool execution progress
    pub fn with_progress_callback(mut self, callback: Option<ProgressCallback>) -> Self {
        self.progress_callback = callback;
        self
    }

    /// Set the message queue callback for injecting user messages between tool iterations
    pub fn with_message_queue_callback(mut self, callback: Option<MessageQueueCallback>) -> Self {
        self.message_queue_callback = callback;
        self
    }

    /// Set the enqueue callback (#722): the surface's producer that pushes a
    /// `QueuedUserMessage` into a session's queue, used to resume a session when
    /// a background task finishes.
    pub fn with_message_enqueue_callback(
        mut self,
        callback: Option<super::types::MessageEnqueueCallback>,
    ) -> Self {
        // Spin up the background-task manager (fork #19: it no longer carries
        // its own enqueue route — delivery goes through the one gated route,
        // `deliver_to_session`, which resolves the session's registered route;
        // this callback is still kept on self for #940 claiming).
        self.background_manager = callback
            .clone()
            .map(|_cb| std::sync::Arc::new(super::background_tasks::BackgroundTaskManager::new()));
        // #1157: the turn-end digest reads detached runs through a process-wide
        // `Weak` list (D6), so every manager has to register itself where it is
        // minted. Done here rather than at `spawn_command` so a manager with a
        // run reserved before its first spawn is still visible.
        if let Some(manager) = &self.background_manager {
            super::child_watchdog::register_run_manager(manager);
        }
        self.message_enqueue_callback = callback;
        self
    }

    /// Carry an ALREADY-BUILT background manager and its enqueue route into a
    /// rebuilt service (#1504).
    ///
    /// Unlike [`Self::with_message_enqueue_callback`], this does NOT create a
    /// fresh manager: it reuses the existing `Arc`. A provider switch rebuilds
    /// the whole service (`rebuild_agent_service`), and that path used to drop
    /// the enqueue callback, so the rebuilt service had no background manager
    /// and long commands stopped detaching for every session after the switch.
    /// Reusing the same manager keeps detachment working AND keeps any in-flight
    /// detached task tracked by the one manager rather than orphaning it.
    pub fn with_existing_background_manager(
        mut self,
        manager: Option<std::sync::Arc<super::background_tasks::BackgroundTaskManager>>,
        enqueue: Option<super::types::MessageEnqueueCallback>,
    ) -> Self {
        self.background_manager = manager;
        // #1157: re-register, not re-create — `register_run_manager` is
        // idempotent by pointer identity, so a rebuilt service carrying the
        // SAME `Arc` does not append a second copy.
        if let Some(manager) = &self.background_manager {
            super::child_watchdog::register_run_manager(manager);
        }
        self.message_enqueue_callback = enqueue;
        self
    }

    /// The background-task manager, if an enqueue producer was wired (#722).
    pub fn background_manager(
        &self,
    ) -> Option<std::sync::Arc<super::background_tasks::BackgroundTaskManager>> {
        self.background_manager.clone()
    }

    /// This surface's enqueue producer, so a surface that owns a session can
    /// claim its background-task completions (#940). Without this the
    /// completion follows whichever service executed the command, which for a
    /// channel session driven from the TUI is the wrong one.
    pub fn message_enqueue_callback(&self) -> Option<super::types::MessageEnqueueCallback> {
        self.message_enqueue_callback.clone()
    }

    /// Push a message into `session_id`'s queue via the surface enqueue callback,
    /// if one is wired (#722). Returns `true` when enqueued. Used by the
    /// background-task watcher to resume a session on completion; the tool loop
    /// drains it at the next iteration boundary (or it starts a fresh turn).
    pub fn enqueue_session_message(
        &self,
        session_id: Uuid,
        message: super::types::QueuedUserMessage,
    ) -> bool {
        match self.message_enqueue_callback.as_ref() {
            Some(cb) => {
                cb(session_id, message);
                true
            }
            None => {
                tracing::warn!(
                    "enqueue_session_message: no enqueue callback wired for this surface; \
                     dropping resume for session {session_id}"
                );
                false
            }
        }
    }

    /// Set the sudo password callback for interactive sudo prompts
    pub fn with_sudo_callback(mut self, callback: Option<SudoCallback>) -> Self {
        self.sudo_callback = callback;
        self
    }

    /// Set the SSH password callback for interactive ssh/scp/rsync prompts
    pub fn with_ssh_callback(mut self, callback: Option<SshPasswordCallback>) -> Self {
        self.ssh_callback = callback;
        self
    }

    /// Wire the sub-agent manager so compaction can inject running agent IDs
    /// into the post-compaction summary (#936).
    pub fn with_subagent_manager(
        mut self,
        manager: Arc<crate::brain::tools::subagent::SubAgentManager>,
    ) -> Self {
        self.subagent_manager = Some(manager);
        self
    }

    /// Wire the channel manager so the tool loop can derive the ambient
    /// `origin_target` (#148) from the session ownership maps. `None` — the
    /// default on cron/CLI/sub-agent paths — leaves `origin_target` unset
    /// and "here" resolution refused.
    pub fn with_channel_manager(mut self, manager: Arc<crate::channels::ChannelManager>) -> Self {
        self.channel_manager = Some(manager);
        self
    }

    /// Clone the channel-manager handle, if wired (#148).
    pub fn channel_manager(&self) -> Option<Arc<crate::channels::ChannelManager>> {
        self.channel_manager.clone()
    }

    /// Clone the sub-agent manager handle (for carrying across service rebuilds).
    pub fn subagent_manager(&self) -> Option<Arc<crate::brain::tools::subagent::SubAgentManager>> {
        self.subagent_manager.clone()
    }

    /// Point this agent's plan state at another session (#908 option A).
    /// Plan-driven execution passes the parent's session id when spawning a
    /// task worker, so the worker's `plan` tool resolves the parent's
    /// checklist while the worker session itself stays fresh. `None` (the
    /// default) keeps plan state session-local.
    pub fn with_plan_session_override(mut self, plan_session: Option<Uuid>) -> Self {
        self.plan_session_override = plan_session;
        self
    }

    /// Stamp this agent as the OWNER of the plan it resolves (#1182).
    ///
    /// The other half of [`Self::with_plan_session_override`]: the override
    /// names WHICH plan, this names WHO may transition it. A spawned child
    /// carrying both reads the parent's checklist and drives `start` /
    /// `complete` on it; without this stamp the override stays a read-free
    /// bookkeeping key and the plan tool refuses the child outright (#1195).
    pub fn with_plan_delegate(mut self, delegate: Option<Uuid>) -> Self {
        self.plan_delegate = delegate;
        self
    }

    /// Set the working directory for tool execution
    pub fn with_working_directory(self, working_directory: std::path::PathBuf) -> Self {
        *self
            .working_directory
            .write()
            .expect("working_directory lock poisoned") = working_directory;
        self
    }

    /// Get the current working directory
    pub fn get_working_directory(&self) -> std::path::PathBuf {
        self.working_directory
            .read()
            .expect("working_directory lock poisoned")
            .clone()
    }

    /// Change the working directory at runtime (called from /cd or agent tools)
    pub fn set_working_directory(&self, path: std::path::PathBuf) {
        *self
            .working_directory
            .write()
            .expect("working_directory lock poisoned") = path;
    }

    /// Get a shared handle to the working directory (for tools that need to mutate it)
    pub fn shared_working_directory(&self) -> Arc<std::sync::RwLock<std::path::PathBuf>> {
        Arc::clone(&self.working_directory)
    }

    /// The per-session working-directory handle (#703), creating it lazily on
    /// first use seeded from the global `working_directory`. Every session gets
    /// its OWN `Arc`, so a `cd` in one session's tool loop mutates only that
    /// session's cwd — never the global, never another session's. Tool
    /// execution, the Runtime Info prompt line, and recent-paths all resolve
    /// through this so concurrent sessions in different directories stay
    /// isolated.
    pub fn working_dir_handle_for_session(
        &self,
        session_id: Uuid,
    ) -> Arc<std::sync::RwLock<std::path::PathBuf>> {
        if let Some(handle) = self
            .session_working_dirs
            .read()
            .expect("session_working_dirs lock poisoned")
            .get(&session_id)
        {
            return Arc::clone(handle);
        }
        let seed = self.get_working_directory();
        let mut map = self
            .session_working_dirs
            .write()
            .expect("session_working_dirs lock poisoned");
        // Re-check under the write lock: another turn may have inserted it
        // between our read miss and acquiring the write lock.
        Arc::clone(
            map.entry(session_id)
                .or_insert_with(|| Arc::new(std::sync::RwLock::new(seed))),
        )
    }

    /// The per-session TURN mutex handle (#1085), created lazily on first use.
    ///
    /// This is the execution-serialisation counterpart to the per-session data
    /// maps: every turn entry (`run_tool_loop`, and therefore the TUI, channel,
    /// resume, push, A2A, cron and sub-agent paths that funnel into it) takes
    /// this handle's guard for the WHOLE turn and holds it across context
    /// build, provider request, tool dispatch, transcript append and the
    /// terminal write. That span is the point: only a guard that outlives the
    /// provider call makes the transcript writes atomic with respect to each
    /// other. Guarding just the request would leave the appends — the actual
    /// corruption — unserialised.
    ///
    /// Returns `Arc<tokio::sync::Mutex<()>>` so the caller can `lock_owned()`
    /// and get a `'static` guard (see [`TurnGuard`]) that a `Drop`
    /// releases on every exit path.
    ///
    /// Never removed, matching the rest of this struct's per-session maps.
    pub(crate) fn session_turn_handle(&self, session_id: Uuid) -> SessionTurnLock {
        if let Some(handle) = self
            .session_turns
            .read()
            .expect("session_turns lock poisoned")
            .get(&session_id)
        {
            return Arc::clone(handle);
        }
        // Miss: resolve the PROCESS-WIDE lock (shared with every other
        // `AgentService` over this session) and cache it locally so the common
        // path stays a read of this struct's own map.
        let handle = turn_lock_for(session_id);
        self.session_turns
            .write()
            .expect("session_turns lock poisoned")
            .insert(session_id, Arc::clone(&handle));
        handle
    }

    /// Current working directory for a specific session (#703). Falls back to
    /// the global value for a session that has not run a turn yet.
    pub fn get_working_directory_for_session(&self, session_id: Uuid) -> std::path::PathBuf {
        self.working_dir_handle_for_session(session_id)
            .read()
            .expect("session working_directory lock poisoned")
            .clone()
    }

    /// Set a session's working directory (#703). Called from a session switch,
    /// `/cd`, or resume. Also updates the global so brand-new sessions seed from
    /// the most recent foreground directory, but background sessions are never
    /// affected because they hold their own handle.
    pub fn set_working_directory_for_session(&self, session_id: Uuid, path: std::path::PathBuf) {
        *self
            .working_dir_handle_for_session(session_id)
            .write()
            .expect("session working_directory lock poisoned") = path.clone();
        self.set_working_directory(path);
    }

    /// True when this session has no cwd handle yet, i.e. the next
    /// `working_dir_handle_for_session` call would seed it from the global
    /// directory.
    ///
    /// NOTE (#1223): this is NOT a valid "the restore has not run yet" test.
    /// Any read of the session cwd — building the prompt, rendering the
    /// Runtime Info line, a channel's pre-turn `progress_cwd` — creates the
    /// handle as a side effect, so this returns false long before the restore
    /// site is reached. The restore therefore gates on
    /// [`Self::claim_session_cwd_restore`], which records the decision instead
    /// of inferring it from a handle's existence.
    pub fn session_working_dir_unset(&self, session_id: Uuid) -> bool {
        !self
            .session_working_dirs
            .read()
            .expect("session_working_dirs lock poisoned")
            .contains_key(&session_id)
    }

    /// Claim this session's one chance, per process, to hydrate its cwd from
    /// the persisted `sessions.working_directory` (#1223).
    ///
    /// Returns `true` for the caller that wins the claim and `false` for every
    /// later call, so the DB is consulted exactly once per session per process
    /// no matter how many times a turn is entered or how early some other
    /// surface read the cwd.
    pub fn claim_session_cwd_restore(&self, session_id: Uuid) -> bool {
        self.session_cwd_restored
            .write()
            .expect("session_cwd_restored lock poisoned")
            .insert(session_id)
    }

    /// Set ONLY this session's working directory, leaving the global untouched.
    ///
    /// `set_working_directory_for_session` also moves the global so a new
    /// foreground session seeds from the last directory the operator picked.
    /// Restoring a background chat's persisted directory must not do that: a
    /// Telegram group waking up in its own repo would otherwise drag the TUI
    /// and every other chat along with it.
    ///
    /// Two callers (#1223): the restore at turn entry, which writes back the
    /// directory the session itself persisted, and any future per-session set
    /// that must not touch the global.
    pub fn set_session_only_working_directory(&self, session_id: Uuid, path: std::path::PathBuf) {
        *self
            .working_dir_handle_for_session(session_id)
            .write()
            .expect("session working_directory lock poisoned") = path;
    }

    /// Set the brain path (~/.opencrabs/)
    pub fn with_brain_path(mut self, brain_path: std::path::PathBuf) -> Self {
        self.brain_path = Some(brain_path);
        self
    }

    /// Set the session-updated notification sender.
    ///
    /// When set, `run_tool_loop` fires this after every completed agent response
    /// so the TUI can reload the session in real-time when a remote channel
    /// (Telegram, WhatsApp, Discord, Slack) processes a message.
    pub fn with_session_updated_tx(
        mut self,
        tx: tokio::sync::mpsc::UnboundedSender<super::types::ChannelSessionEvent>,
    ) -> Self {
        self.session_updated_tx = Some(tx);
        self
    }

    /// Get the session-updated sender (for preserving across agent rebuilds).
    pub fn session_updated_tx(
        &self,
    ) -> Option<tokio::sync::mpsc::UnboundedSender<super::types::ChannelSessionEvent>> {
        self.session_updated_tx.clone()
    }

    /// Get the provider name. When a sticky FallbackProvider has swapped to
    /// a fallback, this returns the *active* sub-provider's name so the
    /// footer/splash reflects what's actually serving requests.
    pub fn provider_name(&self) -> String {
        let p = self.provider.read().expect("provider lock poisoned");
        p.active_subprovider_name()
            .unwrap_or_else(|| p.name().to_string())
    }

    /// Get the system brain
    pub fn system_brain(&self) -> Option<&String> {
        self.default_system_brain.as_ref()
    }

    /// Local estimate of system_brain + tool schemas.
    /// Kept for the few internal call sites that still need a local
    /// floor estimate (e.g. when a provider reports zero input_tokens).
    /// NOT used for the ctx footer — see `base_context_tokens()`.
    ///
    /// The brain is counted family-blind (`cl100k_base`) because this method
    /// has no session to resolve a model from; the tool half goes through
    /// `actual_tool_schema_tokens`, which is family-aware since #1063.
    pub fn base_context_tokens_raw(&self) -> u32 {
        use crate::brain::tokenizer::count_tokens;
        let system_tokens = self
            .default_system_brain
            .as_deref()
            .map(count_tokens)
            .unwrap_or(0);
        let tool_tokens = self.actual_tool_schema_tokens();
        (system_tokens + tool_tokens) as u32
    }

    /// Baseline for the ctx-footer display BEFORE any API response has
    /// landed for this session. Returns 0 — opencrabs uses ONLY
    /// real-time data from the provider's `usage.input_tokens`. There
    /// is no local tokenizer estimate, no per-provider calibration
    /// ratio, no prediction. On `/new` the footer shows `0/max` until
    /// the first turn completes, then every subsequent footer shows the
    /// provider's actual reported value verbatim.
    ///
    /// For compaction / budget gates before the first provider report, use
    /// [`Self::tool_schema_tokens_for_session`].
    ///
    /// History note: 2026-05-24 a calibration system tried to predict
    /// this floor from a learned `real/local` ratio per provider; it
    /// shipped wrong (issue #119) and was ripped out the same week.
    /// Real data only, no guessing.
    pub fn base_context_tokens(&self) -> u32 {
        0
    }

    /// Tiktoken estimate of the tool schemas actually sent for this session
    /// (`tool_schemas_for_session`) — the static request overhead the budget
    /// gates add while `AgentContext::provider_token_anchor` is unset.
    ///
    /// The system brain is deliberately NOT part of this number: the tool loop
    /// already adds it to [`AgentContext::token_count`] at turn start, so
    /// counting it here as well made the gate's numerator charge the brain
    /// twice — 18,643 tokens / 9.32 pts of a 200,000-token window on the
    /// measured session (#1253). This function measures only the half that
    /// `token_count` does not carry.
    ///
    /// Counted at the session's own model (#1063): this is the static half of
    /// the same numerator [`AgentContext::token_count`] supplies, so the two
    /// must share one encoding or the gate measures a request in two
    /// vocabularies. `provider_model_for_session` is read once, up front.
    pub fn tool_schema_tokens_for_session(&self, session_id: uuid::Uuid) -> u32 {
        use crate::brain::tokenizer::count_tokens_for_model;
        let model = self.provider_model_for_session(session_id);
        let schemas = self.tool_schemas_for_session(session_id);
        if schemas.is_empty() {
            // Nothing is sent, so there is nothing to charge: the serialized
            // empty vec (`[]`) would otherwise bill one token for a request
            // that carries no tools field at all.
            return 0;
        }
        count_tokens_for_model(&serde_json::to_string(&schemas).unwrap_or_default(), &model) as u32
    }

    /// Get the default model for this provider. Mirrors `provider_name()`
    /// — returns the sticky-fallback active model when swapped.
    pub fn provider_model(&self) -> String {
        let p = self.provider.read().expect("provider lock poisoned");
        p.active_subprovider_model()
            .unwrap_or_else(|| p.default_model().to_string())
    }

    /// Get the list of supported models for this provider (hardcoded fallback)
    pub fn supported_models(&self) -> Vec<String> {
        self.provider
            .read()
            .expect("provider lock poisoned")
            .supported_models()
    }

    /// Fetch available models from the provider API (live)
    pub async fn fetch_models(&self) -> Vec<String> {
        let provider = self
            .provider
            .read()
            .expect("provider lock poisoned")
            .clone();
        provider.fetch_models().await
    }

    /// Get a clone of the underlying LLM provider
    pub fn provider(&self) -> Arc<dyn Provider> {
        self.provider
            .read()
            .expect("provider lock poisoned")
            .clone()
    }

    /// Swap the DEFAULT provider at runtime. Used during bootstrap and by
    /// callers without a session_id. Prefer `swap_provider_for_session` for
    /// anything session-scoped — this does NOT affect sessions that already
    /// have their own entry in `session_providers`.
    pub fn swap_provider(&self, new_provider: Arc<dyn Provider>) {
        *self.provider.write().expect("provider lock poisoned") = new_provider;
    }

    /// Look up the provider a specific session should use. Returns the
    /// session's dedicated entry if one exists; otherwise falls back to
    /// the global default. Read-path hot function — cheap Arc clone,
    /// no allocation beyond lock acquisition.
    pub fn provider_for_session(&self, session_id: Uuid) -> Arc<dyn Provider> {
        if let Ok(map) = self.session_providers.read()
            && let Some(p) = map.get(&session_id)
        {
            return p.clone();
        }
        self.provider
            .read()
            .expect("provider lock poisoned")
            .clone()
    }

    /// Restore a session's saved provider into `session_providers` before a
    /// turn runs, so the turn never falls back to the GLOBAL default (#704).
    ///
    /// After a restart the in-memory `session_providers` map is empty, so
    /// `provider_for_session` returns the global default for every session that
    /// hasn't been explicitly restored yet (resume path, channel turns, and any
    /// session not yet switched-to in the TUI). A turn on the wrong provider
    /// then trips `guard_cross_provider_model_leak`, which silently remaps the
    /// saved model to the wrong provider's default — a switch the user never
    /// made. Creating and registering the saved provider up front closes that
    /// gap for ALL entry points. No-op when the session already has an entry,
    /// has no saved provider, or its saved provider is already the global
    /// default (nothing to restore).
    /// Route this turn onto the provider/model its plan state calls for, and
    /// put the session back once the plan ends (#792).
    ///
    /// Called at turn start, after `ensure_session_provider_restored` so the
    /// session is on its OWN pair before any override is measured against it,
    /// and before the turn reads `provider_for_session`.
    ///
    /// Keying off plan state rather than the `/plan` and `/execute` commands is
    /// what makes this work everywhere at once: the TUI approval, the channel
    /// command, and the agent approving its own plan in prose all converge on
    /// `try_approve`, so all three route identically with no per-surface code.
    ///
    /// A no-op when the config sets no plan-mode keys, which is the default: no
    /// provider is built and no swap happens, so an install that has never
    /// heard of this feature behaves exactly as before.
    ///
    /// The one part that always runs is the #627 plan-store heal below: that is
    /// store hygiene, not provider routing, so it is deliberately not behind
    /// the config.
    pub(crate) async fn apply_plan_mode_provider(&self, session_id: Uuid) {
        // #627: a finished plan still reads `Active` on disk (`PlanStatus` has
        // no completed variant), and `plan init` is then refused with an
        // instruction the lane cannot obey ("Complete its remaining tasks").
        // The settle hook is the only other archiver, and it runs solely at the
        // tail of a turn that reaches it — so recover here, once per turn,
        // before the model runs and before the state read below.
        // Deliberately not inside `plan_mode_state`: ADR 0005 Decision 9 keeps a
        // finished plan live until the completing turn settles, and that read
        // sits on the flow-chrome render path.
        crate::utils::plan_files::heal_completed_active_plan(session_id).await;
        let state = crate::utils::plan_files::plan_mode_state(session_id).await;
        let config = match crate::config::Config::load() {
            Ok(c) => c,
            Err(e) => {
                tracing::warn!(
                    "Could not load config to resolve plan-mode provider for session {session_id}: {e}"
                );
                return;
            }
        };
        let desired = super::plan_mode_provider::normalized_override_for(state, &config);

        // Cheap: both are in-memory map reads.
        let current_provider = self.provider_for_session(session_id);
        let current_name = current_provider.name().to_string();
        let current_model = self.provider_model_for_session(session_id);

        let Some(over) = desired else {
            self.restore_from_plan_mode(session_id, &config, &current_name, &current_model)
                .await;
            return;
        };

        let target_name = over
            .provider
            .clone()
            .unwrap_or_else(|| current_name.clone());

        if target_name == current_name {
            // Same provider. Only a model change is left to make, and only if
            // one was configured — a provider-only override whose provider is
            // already active has nothing to do.
            let Some(target_model) = over.model.clone() else {
                return;
            };
            if target_model == current_model {
                return;
            }
            self.record_plan_mode_swap(
                session_id,
                &current_name,
                &current_model,
                &target_name,
                &target_model,
            );
            self.set_session_model(session_id, target_model.clone());
            tracing::info!(
                "Plan-mode routing ({state:?}) for session {session_id}: model {current_model} -> {target_model} on {current_name}"
            );
            return;
        }

        // A different provider: build it. Reached only when the session is not
        // already on the target, so this does not rebuild every turn.
        let provider =
            match crate::brain::provider::create_provider_by_name(&config, &target_name).await {
                Ok(p) => p,
                Err(e) => {
                    // A dead configured provider must not kill the turn (#469).
                    tracing::warn!(
                        "Plan-mode provider '{target_name}' failed to create ({e:#}) for session \
                         {session_id} — staying on '{current_name}'"
                    );
                    return;
                }
            };
        // Model and provider are set as one unit. Swapping the provider alone
        // would leave the previous model pinned against the new catalogue, and
        // `guard_cross_provider_model_leak` would substitute a default nobody
        // asked for.
        let target_model = over
            .model
            .clone()
            .unwrap_or_else(|| provider.default_model().to_string());
        self.record_plan_mode_swap(
            session_id,
            &current_name,
            &current_model,
            &target_name,
            &target_model,
        );
        self.swap_provider_for_session(session_id, provider, target_model.clone());
        tracing::info!(
            "Plan-mode routing ({state:?}) for session {session_id}: {current_name}/{current_model} \
             -> {target_name}/{target_model}"
        );
    }

    /// Remember what an override replaced, the first time it replaces it.
    ///
    /// Only the FIRST swap records. Moving from drafting to executing changes
    /// which override applies, and the pair worth keeping is the one the
    /// session had before any of it started: recording again would make the
    /// plan model the restore target, so finishing a plan would leave the
    /// session on the planning model instead of the user's own.
    fn record_plan_mode_swap(
        &self,
        session_id: Uuid,
        original_provider: &str,
        original_model: &str,
        applied_provider: &str,
        applied_model: &str,
    ) {
        if let Ok(mut map) = self.plan_mode_swap.write() {
            map.entry(session_id)
                .and_modify(|s| {
                    // Keep the original; update what is currently installed so
                    // the "did the user change this themselves" check stays
                    // accurate across a drafting -> executing transition.
                    s.applied_provider = applied_provider.to_string();
                    s.applied_model = applied_model.to_string();
                })
                .or_insert_with(|| super::plan_mode_provider::PlanModeSwap {
                    original_provider: original_provider.to_string(),
                    original_model: original_model.to_string(),
                    applied_provider: applied_provider.to_string(),
                    applied_model: applied_model.to_string(),
                });
        }
    }

    /// Put the session back on the pair it had before plan-mode routing.
    ///
    /// Runs on the first turn after the plan archives, which is the turn where
    /// the state resolves to no override at all.
    async fn restore_from_plan_mode(
        &self,
        session_id: Uuid,
        config: &crate::config::Config,
        current_name: &str,
        current_model: &str,
    ) {
        let Some(swap) = self
            .plan_mode_swap
            .write()
            .ok()
            .and_then(|mut m| m.remove(&session_id))
        else {
            return;
        };
        // If the pair is no longer the one the override installed, the user
        // switched deliberately while the plan was live. Their pick outranks a
        // stale restore target, so drop the record and leave them alone.
        if !swap.still_applied(current_name, current_model) {
            tracing::info!(
                "Plan-mode routing ended for session {session_id}: provider is now \
                 {current_name}/{current_model}, not the {}/{} that was installed — \
                 leaving the current pick in place",
                swap.applied_provider,
                swap.applied_model
            );
            return;
        }
        match crate::brain::provider::create_provider_by_name(config, &swap.original_provider).await
        {
            Ok(provider) => {
                self.swap_provider_for_session(session_id, provider, swap.original_model.clone());
                tracing::info!(
                    "Plan-mode routing ended for session {session_id}: restored {}/{}",
                    swap.original_provider,
                    swap.original_model
                );
            }
            Err(e) => {
                tracing::warn!(
                    "Plan-mode routing ended for session {session_id} but the original provider \
                     '{}' could not be rebuilt ({e:#}) — session stays on {current_name}",
                    swap.original_provider
                );
            }
        }
    }

    pub async fn ensure_session_provider_restored(
        &self,
        session_id: Uuid,
        saved_provider: Option<&str>,
        saved_model: Option<&str>,
    ) {
        let Some(saved) = saved_provider else {
            return;
        };
        if self
            .session_providers
            .read()
            .map(|m| m.contains_key(&session_id))
            .unwrap_or(false)
        {
            return;
        }
        if saved == self.provider_name() {
            return;
        }
        let config = match crate::config::Config::load() {
            Ok(c) => c,
            Err(e) => {
                tracing::warn!(
                    "Could not load config to restore provider '{saved}' for session {session_id}: {e}"
                );
                return;
            }
        };
        match crate::brain::provider::create_provider_by_name(&config, saved).await {
            Ok(provider) => {
                let model = saved_model
                    .map(str::to_string)
                    .unwrap_or_else(|| provider.default_model().to_string());
                self.swap_provider_for_session(session_id, provider, model);
                tracing::info!(
                    "Restored saved provider '{saved}' for session {session_id} before turn (#704)"
                );
            }
            Err(e) => {
                tracing::warn!(
                    "Could not restore saved provider '{saved}' for session {session_id}: {e} — \
                     turn will use the current provider"
                );
            }
        }
    }

    /// Assign a provider specifically to `session_id`. Subsequent agent
    /// turns for that session use this provider; other sessions and the
    /// global default are untouched. Called by `/models` dialog on model
    /// pick and by `load_session` when restoring a session's saved
    /// `provider_name`.
    ///
    /// Wraps the new provider in a `FallbackProvider` (using the
    /// AgentService's configured `fallback_providers`, filtered to
    /// exclude the new primary itself) when it isn't already a
    /// fallback chain. Without this wrapping, per-session swaps
    /// stripped FallbackProvider coverage entirely — a session that
    /// picked a custom provider via `/models` lost the transparent
    /// cascade that the global default sessions kept, and was left
    /// to rely on the in-tool_loop manual fallback paths as its only
    /// safety net. Logs 2026-06-02 02:33:25-29 captured the resulting
    /// regression: with the dialagram primary returning HTTP 530 and
    /// no FallbackProvider in front of it, every "Trying fallback
    /// X/Y..." iteration in the tool loop re-hit dialagram because
    /// the manual loop never swapped the session's provider before
    /// calling stream_complete. Wrapping at swap time restores the
    /// architectural invariant that every active provider in this
    /// service is a fallback chain.
    ///
    /// Also caches the provider's `configured_context_window()` into
    /// `session_context_limits` so compaction uses the correct budget
    /// even if the global provider changes later.
    ///
    /// **Provider+model are a pair.** The `model` is REQUIRED and set
    /// atomically with the provider — you cannot swap a provider without
    /// saying which model it pairs with. The caller always knows the pair:
    /// the user's pick (/models dialog, channel /models), the session's
    /// saved model (restore), or the fallback's remapped model
    /// (ProviderSwitched / sticky fallback). Pass `new_provider.default_model()`
    /// explicitly ONLY when there is genuinely no chosen model (e.g. a
    /// legacy session with an empty model column) — never let this function
    /// invent one. An earlier version silently reset the model to the new
    /// provider's default here, which clobbered the user's explicit pick on
    /// every swap — the footer showed "modelscope / GLM 5.1" right after the
    /// user switched to Qwen3.7-Max (2026-06-07).
    pub fn swap_provider_for_session(
        &self,
        session_id: Uuid,
        new_provider: Arc<dyn Provider>,
        model: impl Into<String>,
    ) {
        let model = model.into();
        let context_window = new_provider.configured_context_window();
        let stored: Arc<dyn Provider> = if new_provider.is_fallback_chain() {
            new_provider
        } else {
            // Exclude any fallback with the same name as the new
            // primary so a chain can't fall back to itself. Common
            // case: user picks "dialagram" as the active provider via
            // /models, and the configured fallback list also contains
            // "dialagram" — the duplicate would just retry the same
            // dead endpoint immediately on cascade.
            let new_name = new_provider.name().to_string();
            let chain: Vec<Arc<dyn Provider>> = self
                .fallback_chain_snapshot()
                .into_iter()
                .filter(|p| p.name() != new_name)
                .collect();
            if chain.is_empty() {
                // No fallbacks configured (or all of them collide with
                // the new primary). Store the raw provider — wrapping
                // it in an empty FallbackProvider would add a pointer
                // hop with no behavioural difference.
                new_provider
            } else {
                Arc::new(crate::brain::provider::FallbackProvider::new(
                    new_provider,
                    chain,
                ))
            }
        };

        self.session_providers
            .write()
            .expect("session_providers lock poisoned")
            .insert(session_id, stored);

        // Cache context window for this session
        if let Some(cw) = context_window {
            self.session_context_limits
                .write()
                .expect("session_context_limits lock poisoned")
                .insert(session_id, cw);
        }
        // Set the paired model atomically with the provider. The caller
        // supplied it (the user's pick / saved / remapped model) — this
        // function never invents a default.
        if let Ok(mut map) = self.session_models.write() {
            map.insert(session_id, model);
        }
    }

    /// Drop a session's provider entry (e.g. session deleted). Noop if
    /// no entry exists. Does NOT affect the global default or other
    /// sessions.
    pub fn remove_session_provider(&self, session_id: Uuid) {
        self.session_providers
            .write()
            .expect("session_providers lock poisoned")
            .remove(&session_id);
        self.session_context_limits
            .write()
            .expect("session_context_limits lock poisoned")
            .remove(&session_id);
        self.session_primary_failure_streak
            .write()
            .expect("session_primary_failure_streak lock poisoned")
            .remove(&session_id);
        // #1025: an estimate left behind by a session that ended must not be
        // compared against the next session's first response.
        self.pending_cache_estimate
            .write()
            .expect("pending_cache_estimate lock poisoned")
            .remove(&session_id);
        // #438 S1: the compaction trend is per-session too — a stale streak
        // would make the next session inherit a loop guard it never earned.
        self.session_compaction_state
            .write()
            .expect("session_compaction_state lock poisoned")
            .remove(&session_id);
        // #138 part 2: drop the session's ACTIVE skill set — memory and the
        // persisted flag — so a later restart cannot resurrect skills the
        // session no longer holds. The SEEN registry stays: a consumed skill
        // remains consumed for the stamp's inventory.
        crate::brain::tools::seen_skills::forget_session(session_id);
        // #1170: the tool-use hint window is per-session state too. `reset`
        // deliberately keeps its entry (a compacting session runs more turns),
        // so teardown is the only place it can be removed by session id. This
        // fn is reached only from tests today, so `claim` also clears the map
        // wholesale at `MAX_TOOL_USE_HINT_SESSIONS` as the real safety net.
        self.tool_use_hint_windows.forget(session_id);
    }

    /// Record one primary-provider failure that was rescued by a
    /// successful fallback. Returns how many rescues now sit inside
    /// `STICKY_FALLBACK_WINDOW`.
    ///
    /// Recorded only when the fallback ACTUALLY succeeded — failures
    /// where both primary and fallback errored out don't count, since
    /// no rescue happened and the situation is exceptional rather
    /// than evidence of a chronically broken primary.
    pub fn bump_primary_failure_streak(&self, session_id: Uuid) -> u32 {
        self.record_primary_failure_at(session_id, std::time::Instant::now())
    }

    /// `bump_primary_failure_streak` with the clock supplied, so the window
    /// expiry is exercisable without sleeping.
    pub fn record_primary_failure_at(&self, session_id: Uuid, at: std::time::Instant) -> u32 {
        let mut map = self
            .session_primary_failure_streak
            .write()
            .expect("session_primary_failure_streak lock poisoned");
        failure_window::record(
            map.entry(session_id).or_default(),
            at,
            failure_window::STICKY_FALLBACK_WINDOW,
        )
    }

    /// Read the current in-window count without recording. Used by the
    /// fallback commit site to decide between "rescue this request only"
    /// vs "stick the fallback permanently".
    pub fn peek_primary_failure_streak(&self, session_id: Uuid) -> u32 {
        self.peek_primary_failure_streak_at(session_id, std::time::Instant::now())
    }

    /// `peek_primary_failure_streak` with the clock supplied.
    pub fn peek_primary_failure_streak_at(&self, session_id: Uuid, at: std::time::Instant) -> u32 {
        self.session_primary_failure_streak
            .read()
            .expect("session_primary_failure_streak lock poisoned")
            .get(&session_id)
            .map(|failures| {
                failure_window::count(failures, at, failure_window::STICKY_FALLBACK_WINDOW)
            })
            .unwrap_or(0)
    }

    /// #438 S1: record that a compaction just completed for this session —
    /// raise the streak.
    ///
    /// **Scope limit (#805): this counts compactions, not truncation attempts,
    /// and its silence is not evidence that no loop is running.** The guard it
    /// feeds fires on a run of compactions that produced no work, so a session
    /// that keeps committing tool results between visits never accumulates a
    /// streak — `reset_compaction_streak` clears it on every committed tool
    /// result. A truncate-then-work loop (Tier 2 fires, the truncation frees
    /// nothing or too little, the turn works, repeat) is therefore entirely
    /// outside this guard's predicate: `359fe71b` logged 347 Tier 2 events in
    /// one day, 118 of them dropping zero tokens, and the streak never reached
    /// the threshold. Read the truncation report lines for that pathology; the
    /// absence of a streak here says only that compactions have been producing
    /// work.
    ///
    /// Crate-visible rather than module-private: the shed tests in
    /// `src/tests/compaction_shed_test.rs` raise the streak through this same
    /// entry point the compaction path uses, so the gate they exercise is the
    /// production one and not a test-only re-implementation.
    pub(crate) fn note_compaction_streak(&self, session_id: Uuid) {
        let mut map = self
            .session_compaction_state
            .write()
            .expect("session_compaction_state lock poisoned");
        let entry = map.entry(session_id).or_default();
        entry.compaction_streak = entry.compaction_streak.saturating_add(1);
    }

    /// #438 S1: a committed tool result is the evidence that the last
    /// compaction produced usable work — clear the streak so the loop guard
    /// (A3) only ever fires on a run of compactions that produced nothing.
    ///
    /// Crate-visible like [`Self::note_compaction_streak`]: this is the reset
    /// the tool loop performs after every committed tool result, and the tests
    /// in `src/tests/compaction_degradation_test.rs` exercise the production
    /// method rather than a re-implementation of it.
    pub(crate) fn reset_compaction_streak(&self, session_id: Uuid) {
        if let Ok(mut map) = self.session_compaction_state.write()
            && let Some(entry) = map.get_mut(&session_id)
        {
            entry.compaction_streak = 0;
        }
    }

    /// #833: record what a completed compaction cost and whether it bought
    /// anything.
    ///
    /// Two values, both read by the scope decision: the document size is the
    /// prior for what the next one will cost, and the streak is what escalates
    /// the scope when summarising stops paying.
    ///
    /// #1210: `counts_toward_brake` is false for a trigger that did not fire on
    /// a fill measurement (`/compact`), so a manual compaction still records its
    /// size but cannot arm the non-reducing brake on the automatic path. See
    /// `trigger_counts_toward_brakes`.
    pub(crate) fn note_compaction_reduction(
        &self,
        session_id: Uuid,
        summary_tokens: usize,
        reduced: bool,
        record_history: bool,
        counts_toward_brake: bool,
    ) {
        let mut map = self
            .session_compaction_state
            .write()
            .expect("session_compaction_state lock poisoned");
        let entry = map.entry(session_id).or_default();
        entry.last_summary_tokens = summary_tokens;
        if record_history && summary_tokens > 0 {
            use super::compaction::RECENT_SUMMARY_CAPACITY;
            if (entry.recent_summary_len as usize) < RECENT_SUMMARY_CAPACITY {
                let idx = entry.recent_summary_len as usize;
                entry.recent_summary_tokens[idx] = summary_tokens;
                entry.recent_summary_len += 1;
            } else {
                entry.recent_summary_tokens.copy_within(1.., 0);
                entry.recent_summary_tokens[RECENT_SUMMARY_CAPACITY - 1] = summary_tokens;
            }
        }
        if !counts_toward_brake {
            return;
        }
        if reduced {
            entry.non_reducing_streak = 0;
        } else {
            entry.non_reducing_streak = entry.non_reducing_streak.saturating_add(1);
        }
    }

    /// #833: clear the non-reducing run once the gate stops firing.
    ///
    /// The window came down by some means other than compaction, so the
    /// evidence that compaction was not working no longer describes this
    /// session. Resetting on the next success instead would leave a stale
    /// streak armed exactly until the problem returned.
    pub(crate) fn reset_compaction_non_reducing(&self, session_id: Uuid) {
        if let Ok(mut map) = self.session_compaction_state.write()
            && let Some(entry) = map.get_mut(&session_id)
        {
            entry.non_reducing_streak = 0;
        }
    }

    /// #1255: record that this session's floor refusal has been announced.
    ///
    /// The gate is re-entered on EVERY tool iteration, and the floor does not
    /// move between them, so without this the refusal would persist a
    /// `SUSPENDED` marker row and post a card line per iteration — six rows
    /// for the six-pass replay, except that a marker row COSTS window tokens,
    /// so the "refusal" would grow the fill it is reporting on.
    pub(crate) fn note_floor_refusal_announced(&self, session_id: Uuid) {
        let mut map = self
            .session_compaction_state
            .write()
            .expect("session_compaction_state lock poisoned");
        map.entry(session_id).or_default().floor_refusal_announced = true;
    }

    /// #1255: end a floor-refusal episode, so the next one is announced again.
    ///
    /// Called where the episode genuinely ends: the gate stopped firing (the
    /// window came down by some other means), or a real compaction pass landed
    /// and moved the arithmetic the refusal was quoting.
    pub(crate) fn reset_floor_refusal_announced(&self, session_id: Uuid) {
        if let Ok(mut map) = self.session_compaction_state.write()
            && let Some(entry) = map.get_mut(&session_id)
        {
            entry.floor_refusal_announced = false;
        }
    }

    /// #438 S1: read the session's compaction trend. Absent entry reads as the
    /// default (no compactions yet), so callers need no `Option` handling.
    pub(crate) fn compaction_state(&self, session_id: Uuid) -> CompactionState {
        self.session_compaction_state
            .read()
            .map(|map| map.get(&session_id).copied().unwrap_or_default())
            .unwrap_or_default()
    }

    /// Snapshot of every per-session provider binding. Used by
    /// `rebuild_agent_service` to carry session→provider pins across
    /// the rebuild so live sessions on other panes don't lose their
    /// provider when the user reconfigures via `/models`.
    pub fn session_provider_snapshot(&self) -> Vec<(Uuid, Arc<dyn Provider>)> {
        let map = self
            .session_providers
            .read()
            .expect("session_providers lock poisoned");
        map.iter().map(|(k, v)| (*k, v.clone())).collect()
    }

    /// Snapshot of every explicit per-session model pin. Used by
    /// `rebuild_agent_service` to carry the user's locked model choices
    /// across the rebuild. Only contains models a caller pinned via
    /// `set_session_model` — `swap_provider_for_session` never writes here,
    /// so this carries real picks, not invented defaults.
    pub fn session_model_snapshot(&self) -> Vec<(Uuid, String)> {
        let map = self
            .session_models
            .read()
            .expect("session_models lock poisoned");
        map.iter().map(|(k, v)| (*k, v.clone())).collect()
    }

    /// Provider name for a specific session, including sticky-fallback
    /// active sub-provider.
    pub fn provider_name_for_session(&self, session_id: Uuid) -> String {
        let p = self.provider_for_session(session_id);
        p.active_subprovider_name()
            .unwrap_or_else(|| p.name().to_string())
    }

    /// Default model for a specific session, including sticky-fallback
    /// active sub-model. Resolution order:
    /// 1. The per-session override in `session_models` (set by
    ///    `switch_model` and `sync_provider_for_session`). This is the
    ///    user's actual current pick.
    /// 2. The provider's active sub-model (sticky fallback in flight).
    /// 3. The provider's compiled-in `default_model()` (from config).
    pub fn provider_model_for_session(&self, session_id: Uuid) -> String {
        if let Ok(map) = self.session_models.read()
            && let Some(m) = map.get(&session_id)
        {
            return m.clone();
        }
        let p = self.provider_for_session(session_id);
        p.active_subprovider_model()
            .unwrap_or_else(|| p.default_model().to_string())
    }

    /// Derive the ambient conversation origin for a session (#148): which
    /// channel + chat (+ telegram topic) the session is currently bound to.
    ///
    /// Single derivation path for the tool-loop stamp — tools never reach
    /// the ownership maps themselves. Consults each channel's session map
    /// in turn and takes the FIRST binding found; a session is bound to at
    /// most one channel surface in practice, so priority order only matters
    /// for tests. `None` when no manager is wired or no map holds the
    /// session — "here" is then unresolvable and must be refused, never
    /// guessed.
    pub async fn origin_target_for_session(
        &self,
        session_id: Uuid,
    ) -> Option<Arc<crate::brain::tools::OriginTarget>> {
        use crate::brain::tools::OriginTarget;
        let mgr = self.channel_manager.as_ref()?;
        // Telegram first: the richest binding (chat + forum topic).
        #[cfg(feature = "telegram")]
        if let Some((chat_id, topic)) = mgr.telegram().session_binding(session_id).await {
            return Some(Arc::new(OriginTarget {
                channel: "telegram",
                chat_id: chat_id.to_string(),
                thread: topic,
            }));
        }
        #[cfg(feature = "discord")]
        if let Some(ch) = mgr.discord().session_channel(session_id).await {
            return Some(Arc::new(OriginTarget {
                channel: "discord",
                chat_id: ch.to_string(),
                thread: None,
            }));
        }
        #[cfg(feature = "slack")]
        if let Some(ch) = mgr.slack().session_channel(session_id).await {
            return Some(Arc::new(OriginTarget {
                channel: "slack",
                chat_id: ch,
                thread: None,
            }));
        }
        #[cfg(feature = "whatsapp")]
        if let Some(jid) = mgr.whatsapp().session_jid(session_id).await {
            return Some(Arc::new(OriginTarget {
                channel: "whatsapp",
                chat_id: jid,
                thread: None,
            }));
        }
        None
    }

    /// Install a per-session model override. Pair with
    /// `swap_provider_for_session` when restoring or switching a
    /// session's pick so display surfaces stay aligned with what the
    /// LLM call will actually use.
    pub fn set_session_model(&self, session_id: Uuid, model: String) {
        if let Ok(mut map) = self.session_models.write() {
            map.insert(session_id, model);
        }
    }

    /// Clear the per-session model override (e.g. when a session ends
    /// or is deleted).
    pub fn clear_session_model(&self, session_id: Uuid) {
        if let Ok(mut map) = self.session_models.write() {
            map.remove(&session_id);
        }
    }

    /// Record that the USER manually switched this session's provider/model.
    /// Call AFTER `swap_provider_for_session` in the /models dialog and
    /// channel /models paths. Captures the just-installed provider+model
    /// pair and bumps a per-session epoch. If a turn that started before
    /// this call later finishes having taken an automatic fallback, it
    /// restores this pair so the user's pick wins (see
    /// `restore_manual_switch_if_changed`).
    pub fn mark_manual_switch(&self, session_id: Uuid, model: String) {
        let provider = self.provider_for_session(session_id);
        let next = self.manual_switch_epoch(session_id).wrapping_add(1);
        if let Ok(mut map) = self.manual_switch.write() {
            map.insert(session_id, (next, provider, model));
        }
    }

    /// Current manual-switch epoch for a session (0 if never switched).
    pub fn manual_switch_epoch(&self, session_id: Uuid) -> u64 {
        self.manual_switch
            .read()
            .ok()
            .and_then(|m| m.get(&session_id).map(|(e, _, _)| *e))
            .unwrap_or(0)
    }

    /// If the user manually switched this session AFTER `since_epoch`,
    /// re-install their pinned provider+model pair (atomically, so the
    /// model can never desync from the provider) and return the model so
    /// the caller can persist it to the session DB row. Returns `None`
    /// when there was no mid-turn switch. Called once, AFTER a turn
    /// completes — never on the completion path — so it cannot affect
    /// whether the turn delivered a response.
    pub fn restore_manual_switch_if_changed(
        &self,
        session_id: Uuid,
        since_epoch: u64,
    ) -> Option<String> {
        let pin = {
            let map = self.manual_switch.read().ok()?;
            let (epoch, provider, model) = map.get(&session_id)?;
            if *epoch == since_epoch {
                return None;
            }
            (provider.clone(), model.clone())
        };
        let (provider, model) = pin;
        self.swap_provider_for_session(session_id, provider, model.clone());
        Some(model)
    }

    /// Record that a sticky-fallback fired for this session. Intentionally a
    /// no-op for persistence: a transient rescue must NOT mutate the user's
    /// chosen provider/model. Earlier this function wrote both
    /// `session_models[sid]` AND `sessions.model` in DB, which converted
    /// every successful fallback into a permanent per-session pin the user
    /// never asked for. Concrete failure mode on 2026-06-04: dialagram
    /// fallback fired earlier in the day, persist_sticky_pair pinned
    /// `qwen-3.7-max-thinking` into the session row; user later set up a new
    /// modelscope-qwen provider via /models; the next turn read the stale
    /// pin and shipped `qwen-3.7-max-thinking` to modelscope-qwen → 400
    /// "Invalid model id". The pin had survived a complete provider change.
    ///
    /// Modern resolution path: tool_loop reads from DB but the cross-
    /// provider leak guard at the request site substitutes the active
    /// provider's default when the pinned model isn't in its catalogue.
    /// Sticky-fallback display is handled per-request via the
    /// `SwapEvent`/`ProviderSwitched` event stream; the user sees the swap
    /// in the footer while the underlying session record stays anchored on
    /// whatever they explicitly picked.
    ///
    /// Kept as a function (rather than deleted) so the dozen+ call sites in
    /// tool_loop.rs don't need a structural change in the same commit, and
    /// so we have a single place to re-add per-session persistence later if
    /// we ever introduce an opt-in "let fallbacks become my new default"
    /// preference.
    pub(crate) fn persist_sticky_pair(
        &self,
        session_id: Uuid,
        provider_name: String,
        model: String,
    ) {
        tracing::debug!(
            "persist_sticky_pair[{}]: fallback to {}/{} — not persisting (transient rescue, \
             user's session pick stays authoritative; tool_loop guards against cross-provider leaks)",
            session_id,
            provider_name,
            model
        );
    }

    /// Get context window size for a given model.
    ///
    /// Asks the provider for THIS MODEL's window first (#1045), so a provider
    /// that serves several families answers with the right one — a gateway
    /// routing a 1M Claude model used to report the provider-wide figure, so
    /// the header showed a window the budget never used. Falls back to
    /// `context_limit()`, which honours custom OpenAI-compatible providers
    /// that declare a `providers.custom.<name>.context_window`. Without that
    /// fallback the TUI header reads the static `agent.context_limit`
    /// (typically 200k) while the actual budget enforcer uses the
    /// provider-configured window — producing a misleading "202k/200k" when
    /// the engine is still safely inside its real limit.
    pub fn context_window_for_model(&self, model: &str) -> u32 {
        self.provider()
            .context_window(model)
            .unwrap_or_else(|| self.context_limit())
    }

    /// Record that the agent just successfully accessed `raw_path`
    /// while operating under `working_directory`. Persists to the
    /// `recent_paths` table so a later session on the same project
    /// can re-anchor on real paths instead of guessing.
    ///
    /// Fire-and-forget: spawns a task and never blocks the tool loop.
    /// Both the working directory and the path are collapsed to
    /// `~/...` form before storage so the key is stable across
    /// machines and OS user names.
    pub fn record_recent_path(
        &self,
        working_directory: &std::path::Path,
        raw_path: &std::path::Path,
    ) {
        let wd_collapsed = crate::brain::tools::error::collapse_home(working_directory);
        let path_collapsed = crate::brain::tools::error::collapse_home(raw_path);
        if wd_collapsed.is_empty() || path_collapsed.is_empty() {
            return;
        }
        let pool = self.context.pool();
        tokio::spawn(async move {
            let repo = crate::db::repository::RecentPathsRepository::new(pool);
            if let Err(e) = repo.record(&wd_collapsed, &path_collapsed).await {
                tracing::debug!("recent_paths write failed: {e}");
            }
        });
    }

    /// Top recently-accessed paths under the given `working_directory`,
    /// most-recent first, capped at `RECENT_PATHS_CAP`. Returns an empty
    /// Vec when the project has no recorded paths yet (or on DB error).
    /// Stored & returned in `~/...` collapsed form.
    pub async fn recent_paths_for_dir(&self, working_directory: &std::path::Path) -> Vec<String> {
        let wd_collapsed = crate::brain::tools::error::collapse_home(working_directory);
        if wd_collapsed.is_empty() {
            return Vec::new();
        }
        let repo = crate::db::repository::RecentPathsRepository::new(self.context.pool());
        match repo.top_for_dir(&wd_collapsed, RECENT_PATHS_CAP).await {
            Ok(paths) => paths,
            Err(e) => {
                tracing::debug!("recent_paths read failed: {e}");
                Vec::new()
            }
        }
    }

    /// Build fallback providers from config for mid-stream rate limit recovery.
    async fn build_fallback_providers(config: &crate::config::Config) -> Vec<Arc<dyn Provider>> {
        if let Some(fallback) = &config.providers.fallback
            && fallback.enabled
        {
            let chain = crate::brain::provider::factory::fallback_chain(fallback);
            let mut providers = Vec::new();
            let mut skipped: Vec<String> = Vec::new();
            for name in &chain {
                match crate::brain::provider::factory::create_provider_by_name(config, name).await {
                    Ok(p) => {
                        tracing::info!("AgentService: fallback provider '{}' ready", name);
                        providers.push(p);
                    }
                    Err(e) => {
                        tracing::warn!("AgentService: fallback provider '{}' skipped: {}", name, e);
                        skipped.push(name.clone());
                    }
                }
            }
            // Summarise the chain result so operators see the totals in one
            // line instead of reconstructing them from per-provider logs (#260).
            tracing::info!(
                "AgentService: fallback chain built — {} ready, {} skipped (chain: [{}], skipped: [{}])",
                providers.len(),
                skipped.len(),
                chain.join(", "),
                skipped.join(", "),
            );
            providers
        } else {
            Vec::new()
        }
    }

    /// Check if any fallback providers are configured
    pub fn has_fallback_provider(&self) -> bool {
        !self
            .fallback_providers
            .read()
            .expect("fallback_providers lock poisoned")
            .is_empty()
    }

    /// Get the next fallback provider that isn't the currently active one.
    /// Walks the chain until it finds a different provider name.
    pub fn try_get_fallback_provider(&self) -> Option<Arc<dyn Provider>> {
        let active_name = self
            .provider
            .read()
            .ok()
            .map(|p| p.name().to_string())
            .unwrap_or_default();
        self.fallback_chain_snapshot()
            .into_iter()
            .find(|p| p.name() != active_name)
    }

    /// Record that a skill has been activated for a session. Called when
    /// `match_user_command` resolves a skill slash command. The full skill
    /// body is re-injected into the system brain on every turn so it
    /// survives context compaction (#219).
    ///
    /// PERMISSIVE by design (#856): this is the USER door — a person typing
    /// `/whatever` mid-compaction must not fail the turn — so a slug that
    /// resolves to no loaded skill is recorded anyway and only WARNed about.
    /// The MACHINE door is [`Self::register_manifest_active_skill`], which
    /// refuses what this one accepts.
    pub fn register_active_skill(&self, session_id: Uuid, skill_name: &str) {
        // #179 & #216: canonicalise through parse_skill_spec — handles bare
        // slug ("foo", "/foo") as well as in-skill files ("foo/bar.md", "/foo/bar.md").
        // This pair is the choke point for BOTH entry paths into the active set.
        let (slug, aux_file) = crate::brain::skills::parse_skill_spec(skill_name);
        // #856: the second door. A slug that resolves to nothing was accepted
        // silently here and then rendered by `format_context_inventory` as a
        // plausible row, which is how `coding` survived 27 manifests while
        // `coding-process` was the real skill. Deliberately PERMISSIVE — a
        // mid-flight compaction must never fail because the model typed a name
        // — but observable: the miss is logged with the spec that produced it,
        // so the next investigation does not have to reconstruct it from a
        // table. The registry is re-read per call on purpose: skills are plain
        // disk and a session may register one installed after boot.
        let resolved = crate::brain::skills::resolve_skill(&slug);
        if resolved.is_none() {
            tracing::warn!(
                slug = %slug,
                spec = %skill_name,
                aux = ?aux_file,
                "#856: register_active_skill called with a slug that resolves to no \
                 loaded skill — recorded anyway (permissive), but it can never inject a body"
            );
        }
        if let Some(file) = aux_file.as_ref() {
            let known = resolved
                .as_ref()
                .is_some_and(|s| s.auxiliary_files.iter().any(|a| &a.name == file));
            if !known {
                tracing::warn!(
                    slug = %slug,
                    file = %file,
                    spec = %skill_name,
                    "#856: registered auxiliary document does not exist on its skill"
                );
            }
        }
        // #138: slash invocation is skill consumption too — marking seen
        // (which persists to the DB) makes the compaction stamp's union
        // survive restarts for slash-invoked skills, not just read-loaded
        // ones.
        crate::brain::tools::seen_skills::mark_seen(session_id, &slug);
        // #138 part 2: the ACTIVE half is what drives re-injection, and it
        // now persists on the same row (the `active` column) instead of
        // dying with the process. Without this a restart re-injected nothing.
        crate::brain::tools::seen_skills::mark_active(session_id, &slug);

        if let Some(file) = aux_file {
            crate::brain::tools::seen_skills::mark_aux_seen(session_id, &slug, &file);
        }
    }

    /// The MACHINE door into the active set: one spec from a compaction
    /// manifest's `active_skills` (#1335).
    ///
    /// [`Self::register_active_skill`] stays permissive because a user typing
    /// `/whatever` mid-compaction must not break the turn (#856). A SUMMARISER
    /// is a different caller: nothing constrains what it writes into the
    /// manifest, so a tool name (`bash`, `edit_file`, `grep`, `gh`,
    /// `read_file`, `write_file`) typed into `active_skills` became a phantom
    /// active skill — `active_skills_for_session` returned it, the re-injection
    /// set and the compaction inventory stamp carried it, and it could never
    /// inject a body (measured on session `ea100785-f158-4b12-9379-9cd8053a39e8`,
    /// six rows stamped 2026-12-29 21:33:26). The same contamination is on
    /// record for the discard side (`channels/telegram/flow.rs`, session
    /// `2fbfb2f8`).
    ///
    /// So this door VALIDATES: a spec whose slug resolves to no loaded skill is
    /// refused — WARN naming the spec, and nothing reaches `mark_active` or the
    /// DB. Returns `true` when the spec was recorded.
    pub fn register_manifest_active_skill(&self, session_id: Uuid, spec: &str) -> bool {
        let (slug, aux_file) = crate::brain::skills::parse_skill_spec(spec);
        // Resolved against the SAME catalog the injection leg renders
        // (`load_trusted_skills_for_cwd`), not the global one: the manifest
        // inventory is built from what the session holds, and a session whose
        // cwd is inside a repository can legitimately hold a REPO-TIER skill
        // active. Resolving globally here would refuse that skill and drop a
        // body the session is entitled to. Going through the trust gate keeps
        // the gate's ruling authoritative in both directions: a withheld repo
        // skill cannot inject everywhere else, so it must not persist here
        // either.
        let catalog = crate::brain::skill_trust::load_trusted_skills_for_cwd(
            &self.get_working_directory_for_session(session_id),
        );
        let Some(resolved) = crate::brain::skills::find_in(&catalog, &slug).cloned() else {
            tracing::warn!(
                slug = %slug,
                spec = %spec,
                manifest = "active_skills",
                "#1335: refusing a compaction-manifest `active_skills` entry that resolves to \
                 no loaded skill — NOT recorded. A tool name here is a summariser artefact, not \
                 a skill, and recording it makes a phantom that can never inject a body"
            );
            return false;
        };
        // #856, the observable half: the skill resolves, but the auxiliary
        // document named beside it does not exist on it. Recorded anyway, as
        // the permissive door does — the slug is real and its body is worth
        // keeping; the WARN is what makes the bad spec findable.
        if let Some(file) = aux_file.as_ref() {
            let known = resolved.auxiliary_files.iter().any(|a| &a.name == file);
            if !known {
                tracing::warn!(
                    slug = %slug,
                    file = %file,
                    spec = %spec,
                    manifest = "active_skills",
                    "#856: registered auxiliary document does not exist on its skill"
                );
            }
        }
        crate::brain::tools::seen_skills::mark_seen(session_id, &slug);
        crate::brain::tools::seen_skills::mark_active(session_id, &slug);
        if let Some(file) = aux_file {
            crate::brain::tools::seen_skills::mark_aux_seen(session_id, &slug, &file);
        }
        true
    }

    /// Unregister an active skill for a session (discarded during compaction).
    ///
    /// Normalised the same way as [`Self::register_active_skill`], so a discard
    /// written in either spelling removes the single bare-keyed entry (#179).
    /// If an auxiliary file is specified (`foo/bar.md`), only that auxiliary
    /// file is discarded from `seen_aux` without deactivating the parent skill.
    pub fn unregister_active_skill(&self, session_id: Uuid, skill_name: &str) {
        let (slug, aux_file) = crate::brain::skills::parse_skill_spec(skill_name);
        if let Some(file) = aux_file {
            crate::brain::tools::seen_skills::unmark_aux_seen(session_id, &slug, &file);
        } else {
            crate::brain::tools::seen_skills::clear_aux_seen(session_id, &slug);
            crate::brain::tools::seen_skills::unmark_seen(session_id, &slug);
            crate::brain::tools::seen_skills::unmark_active(session_id, &slug);
        }
    }

    /// Get the set of active skill names for a session. Returns empty set
    /// if no skills have been activated.
    pub fn active_skills_for_session(&self, session_id: Uuid) -> HashSet<String> {
        crate::brain::tools::seen_skills::active_for_session(session_id)
    }

    /// #438 A5 — enforce the retained-set budget mechanically, once the model
    /// has shown it cannot.
    ///
    /// #1106: this is the ONE instant the retained set may change. The ACTIVE
    /// set IS the system prompt, so a mid-session change moves the prompt and
    /// misses the provider's prefix cache for the whole conversation; between
    /// compactions the set is therefore frozen and the render is a pure
    /// function of it. The compaction is where a rewrite costs nothing extra,
    /// so the budget is enforced here, unconditionally — the streak gate that
    /// used to defer it (#438 A5) is gone: deferring only ever charged the
    /// window for longer, and the model's own answer to the budget has already
    /// had its say in the manifest applied immediately before this call.
    ///
    /// The order comes from [`crate::brain::skills::shed_order`]: auxiliary
    /// documents first (a procedure for a finished task is the cheapest thing
    /// to lose), whole skills only after that, largest first, and never the
    /// last remaining entry. Applying it is sticky for the session — the
    /// dropped specs stop being active — and reversible: asking for the skill
    /// again re-registers it.
    ///
    /// Returns the dropped specs so the caller can report them.
    pub(super) fn enforce_retained_set_budget(
        &self,
        session_id: Uuid,
        max_tokens: usize,
    ) -> RetainedSetEnforcement {
        // #1314 step 6: the trust gate applies here too, so the shed measures
        // and drops against exactly the catalog the injection leg renders.
        let skills = crate::brain::skill_trust::load_trusted_skills_for_cwd(
            &self.get_working_directory_for_session(session_id),
        );
        self.shed_retained_set_detailed(session_id, max_tokens, &skills)
    }

    /// The shed's decision and application, with the skill list supplied.
    ///
    /// Split from [`Self::enforce_retained_set_budget`] so the behaviour is
    /// testable against synthetic skills; the production wrapper's only job is
    /// to read the real set off disk.
    ///
    /// The numbers it returns are measured BEFORE the shed, against the budget,
    /// so the continuation notice states what the apply DID — never what the
    /// manifest asked for. That distinction is the #1099 defect: a card claimed
    /// `dropped: editor.md` while the refusal above had kept the file, because
    /// it reported the manifest's intent rather than the applied outcome.
    pub(crate) fn shed_retained_set_detailed(
        &self,
        session_id: Uuid,
        max_tokens: usize,
        skills: &[crate::brain::skills::Skill],
    ) -> RetainedSetEnforcement {
        let budget = crate::brain::skills::configured_retained_set_budget_tokens(max_tokens);
        let active = self.active_skills_for_session(session_id);
        if active.is_empty() {
            return RetainedSetEnforcement {
                measured_before: 0,
                budget,
                shed: Vec::new(),
            };
        }
        let seen_aux = crate::brain::tools::seen_skills::aux_seen_for_session(session_id);
        let measured_before = crate::brain::skills::retained_set_tokens(&active, skills, &seen_aux);
        let shed = crate::brain::skills::shed_order(&active, skills, &seen_aux, budget);
        if shed.is_empty() {
            return RetainedSetEnforcement {
                measured_before,
                budget,
                shed,
            };
        }
        // Applying the order is what makes it sticky: the dropped specs stop
        // being active, so the next turn re-injects only what survived.
        for spec in &shed {
            self.unregister_active_skill(session_id, spec);
        }
        tracing::info!(
            "compaction shed (#1106): dropped {} retained-set entries over the {}-token budget \
             (measured {}): {:?}",
            shed.len(),
            budget,
            measured_before,
            shed,
        );
        RetainedSetEnforcement {
            measured_before,
            budget,
            shed,
        }
    }

    /// Register the `Arc` wrapper so detached idle-compaction tasks can upgrade (#1023).
    pub fn register_self_arc(self: &Arc<Self>) {
        if let Ok(mut slot) = self.self_weak.lock() {
            *slot = Some(Arc::downgrade(self));
        }
    }

    pub(super) fn register_idle_compaction_receipt(
        &self,
        session_id: Uuid,
        progress_callback: super::types::ProgressCallback,
    ) {
        if let Ok(mut map) = self.idle_compaction_receipts.lock() {
            map.insert(session_id, progress_callback);
        }
    }

    pub(super) fn take_idle_compaction_receipt(
        &self,
        session_id: Uuid,
    ) -> Option<super::types::ProgressCallback> {
        self.idle_compaction_receipts
            .lock()
            .ok()
            .and_then(|mut map| map.remove(&session_id))
    }
}
