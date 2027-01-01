//! Tool trait definition

use super::error::Result;
use async_trait::async_trait;
use serde_json::Value;
use std::collections::HashMap;
use std::sync::Arc;
use uuid::Uuid;

/// The channel surface a conversation originated from (#148). The ambient
/// "where am I?" answer for tools that target sessions or channels: the tool
/// loop stamps it per execution from the session ownership maps, mirroring
/// `session_provider` (#1318). `None` on surfaces with no live user binding
/// (cron turns, CLI one-shots, sub-agents, TUI-internal tools).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OriginTarget {
    /// Channel authority that owns the id semantics: `telegram`, `discord`,
    /// `slack`, or `whatsapp`.
    pub channel: &'static str,
    /// Platform chat/channel id (Telegram chat id incl. the `-100…` form,
    /// Discord snowflake, Slack `C…`, WhatsApp JID).
    pub chat_id: String,
    /// Forum topic / thread scoping. Telegram only: `Some(1)` is the General
    /// topic SESSION-SCOPING key (#1220) and must never reach the wire as a
    /// `message_thread_id` (#1319) — `delivery_thread_id` maps it to absent.
    pub thread: Option<i32>,
}

impl OriginTarget {
    /// Concrete legacy deliver_to form (`telegram:<chat>` or
    /// `telegram:<chat>:<thread>`), as stored in cron job rows. General
    /// topics bake WITHOUT the `:1` — the General topic key never becomes a
    /// wire address.
    pub fn deliver_to(&self) -> String {
        match self.thread {
            Some(t) if t != crate::channels::telegram::session_resolve::GENERAL_TOPIC_ID => {
                format!("{}:{}:{}", self.channel, self.chat_id, t)
            }
            _ => format!("{}:{}", self.channel, self.chat_id),
        }
    }
}

/// Execution context for tools
#[derive(Clone)]
pub struct ToolExecutionContext {
    /// Session ID
    pub session_id: Uuid,

    /// Working directory
    pub working_directory: std::path::PathBuf,

    /// Environment variables
    pub env_vars: HashMap<String, String>,

    /// Whether auto-approve is enabled
    pub auto_approve: bool,

    /// Maximum execution timeout in seconds
    pub timeout_secs: u64,

    /// Callback for requesting sudo password from the user (set by TUI)
    pub sudo_callback: Option<crate::brain::agent::SudoCallback>,

    /// Callback for requesting an SSH password from the user (set by TUI).
    /// Wired to the same dialog plumbing as `sudo_callback` but with a
    /// different prompt label so the user knows it's an SSH server.
    pub ssh_callback: Option<crate::brain::agent::SshPasswordCallback>,

    /// Shared working directory handle — tools can mutate this to change the
    /// working directory at runtime (e.g. config_manager set_working_directory).
    pub shared_working_directory: Option<Arc<std::sync::RwLock<std::path::PathBuf>>>,

    /// Service context — tools use this to create SessionService for /usage stats.
    pub service_context: Option<crate::services::ServiceContext>,

    /// Non-blocking progress-event sink. Tools that surface fire-and-forget
    /// UI signals (e.g. `suggest_options`) emit a `ProgressEvent` through
    /// this without awaiting the user. None on surfaces that wire no progress
    /// bridge. Distinct from `question_callback`, which blocks for an answer.
    pub progress_callback: Option<crate::brain::agent::ProgressCallback>,

    /// Background-task manager (#722). When present, bash hands a known-long
    /// command here to run detached and resume the session on completion. `None`
    /// on surfaces without the enqueue producer, where bash runs inline.
    pub background_manager:
        Option<Arc<crate::brain::agent::service::background_tasks::BackgroundTaskManager>>,

    /// Plan-state session override (#908 option A). When set, plan state —
    /// the plan JSON, design `.md`, pre-init and autonomy markers, and the
    /// plan-task goal — resolves against THIS session id instead of
    /// `session_id`. Spawned plan workers carry the parent's session id here
    /// so their `plan` tool operates on the parent's checklist while the
    /// child's own session stays fresh. `None` (the default everywhere except
    /// plan-driven spawns) resolves against the session's own id.
    pub plan_session_override: Option<Uuid>,

    /// This session OWNS the plan it is working on (#1182) — the other half
    /// of [`Self::plan_session_override`].
    ///
    /// `Some(child_session_id)` means a whole-plan delegation was granted at
    /// spawn: this session may READ the plan and drive `start`/`complete`,
    /// and the owning session is locked out of those transitions until the
    /// delegation ends. `None` (every session except a delegated spawn)
    /// keeps the historical behaviour where an override is a read-free
    /// bookkeeping key and the parent owns every transition.
    ///
    /// Deliberately code-set, never model-set: like
    /// [`Self::plan_review_worker`], this is a privilege, so it is stamped by
    /// the spawn host from a validated input, not read from tool JSON by any
    /// tool.
    pub plan_delegate: Option<Uuid>,

    /// Sub-agent manager (#908). When present, tools may spawn child
    /// sessions directly — plan `start` uses this for isolated task
    /// execution. `None` on surfaces without sub-agent support.
    pub subagent_manager: Option<Arc<crate::brain::tools::subagent::SubAgentManager>>,

    /// The session's live tool registry (#908). Handed to spawned children
    /// so their registries inherit the parent's tools (filtered per agent
    /// type). `None` where no registry is wired.
    /// Config key of the provider this session is running on, when known.
    ///
    /// Vision resolution tries the CURRENT provider first (#1318), and a tool
    /// has no handle on `AgentService` to ask. Stamped per execution by the
    /// tool loop, which has both. `None` for surfaces that build a context
    /// without a live provider (cron, tests), where resolution simply starts
    /// at the configured chain instead.
    pub session_provider: Option<String>,

    /// Ambient conversation origin (#148): the channel, chat id, and thread
    /// this session's turn is bound to, so targeting tools can resolve
    /// "here" without the model ever reciting a chat id. Derived by the
    /// tool loop from the session ownership maps — the SAME single stamping
    /// site that sets `session_provider` below. `None` on surfaces without
    /// a live channel binding (cron execute, CLI one-shot, sub-agents, TUI
    /// internal tools); tools must refuse `here` resolution rather than
    /// guess.
    pub origin_target: Option<Arc<OriginTarget>>,

    /// Live resolution world for `oc://` target URLs (#148): the surface's
    /// ChannelManager, wired per-execution beside `origin_target` (same
    /// stamping site). Gives targeting tools the reverse ownership maps so
    /// `oc://telegram/<chat>` / `here` resolve against live bindings. `None`
    /// on surfaces without a channel manager (cron execute, CLI one-shot,
    /// tests) — those must refuse URL/`here` targets rather than guess.
    pub world: Option<Arc<dyn crate::channels::target_resolver::TargetResolution + Send + Sync>>,

    pub parent_tool_registry: Option<Arc<crate::brain::tools::ToolRegistry>>,

    /// This spawn IS the plan-review worker (#155, #1075).
    ///
    /// A WRITE PRIVILEGE, so it is deliberately NOT a `spawn_agent` input
    /// parameter: the tool's JSON schema is authored by the MODEL, and a
    /// privilege a model can request by emitting `{"plan_review": true}` is
    /// the very defect #1075 closed — it only changes the string it hangs on
    /// from `label` to a boolean. Set by CODE, on the execution context, by
    /// the one caller that legitimately mints this worker (the Telegram plan
    /// card's Review button), exactly like [`Self::plan_session_override`]
    /// above. A model-authored `plan_review` key in the tool input is ignored.
    pub plan_review_worker: bool,

    /// Headless session (#129): the enclosing agent runs on a surface with no
    /// live user (CLI one-shot run, cron execute, sub-agent). Interactive-only
    /// tools read this to hard-error instead of parking a verdict no one will
    /// ever see. `false` by default (interactive).
    pub headless: bool,
}

impl std::fmt::Debug for ToolExecutionContext {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ToolExecutionContext")
            .field("session_id", &self.session_id)
            .field("working_directory", &self.working_directory)
            .field("auto_approve", &self.auto_approve)
            .field("timeout_secs", &self.timeout_secs)
            .field("sudo_callback", &self.sudo_callback.is_some())
            .field("ssh_callback", &self.ssh_callback.is_some())
            .finish()
    }
}

impl ToolExecutionContext {
    /// Create a new execution context
    pub fn new(session_id: Uuid) -> Self {
        Self {
            session_id,
            working_directory: crate::utils::cwd::launch_cwd(),
            env_vars: HashMap::new(),
            auto_approve: false,
            timeout_secs: 120,
            sudo_callback: None,
            ssh_callback: None,
            shared_working_directory: None,
            service_context: None,
            progress_callback: None,
            background_manager: None,
            plan_session_override: None,
            plan_delegate: None,
            subagent_manager: None,
            session_provider: None,
            origin_target: None,
            world: None,
            parent_tool_registry: None,
            plan_review_worker: false,
            headless: false,
        }
    }

    /// Set working directory
    pub fn with_working_directory(mut self, dir: std::path::PathBuf) -> Self {
        self.working_directory = dir;
        self
    }

    /// Set auto-approve
    pub fn with_auto_approve(mut self, auto_approve: bool) -> Self {
        self.auto_approve = auto_approve;
        self
    }

    /// Mark the session UNATTENDED — no live user on any surface (#510).
    ///
    /// Set by the surfaces that have no channel binding to a human: cron
    /// execute (`src/cron/scheduler.rs`), one-shot `opencrabs run`
    /// (`src/cli/commands.rs`) and sub-agents (`spawn.rs`). The plan tool
    /// keys its approval behaviour on this: an unattended session can never
    /// press Approve, so it must not be left waiting for one.
    pub fn with_headless(mut self, headless: bool) -> Self {
        self.headless = headless;
        self
    }

    /// Set timeout
    pub fn with_timeout(mut self, timeout_secs: u64) -> Self {
        self.timeout_secs = timeout_secs;
        self
    }

    /// Get the effective working directory.
    ///
    /// Reads from the shared lock if available (so `/cd` changes are visible
    /// to tools in the same iteration), falling back to the plain field.
    pub fn working_dir(&self) -> std::path::PathBuf {
        if let Some(ref shared) = self.shared_working_directory {
            shared
                .read()
                .ok()
                .map(|g| (*g).clone())
                .unwrap_or_else(|| self.working_directory.clone())
        } else {
            self.working_directory.clone()
        }
    }
}

/// Tool result
#[derive(Debug, Clone)]
pub struct ToolResult {
    /// Whether the execution was successful
    pub success: bool,

    /// Output from the tool
    pub output: String,

    /// Error message if unsuccessful
    pub error: Option<String>,

    /// Additional metadata
    pub metadata: HashMap<String, String>,

    /// Optional images to include alongside the text result.
    /// Each entry is (media_type, base64_data) — e.g. ("image/png", "<base64>").
    /// These are sent as ContentBlock::Image blocks following the ToolResult.
    pub images: Vec<(String, String)>,
}

impl ToolResult {
    /// Create a successful result
    pub fn success(output: String) -> Self {
        Self {
            success: true,
            output,
            error: None,
            metadata: HashMap::new(),
            images: Vec::new(),
        }
    }

    /// Create an error result
    pub fn error(error: String) -> Self {
        Self {
            success: false,
            output: String::new(),
            error: Some(error),
            metadata: HashMap::new(),
            images: Vec::new(),
        }
    }

    /// Attach images to the result (sent as ContentBlock::Image alongside the tool result).
    pub fn with_images(mut self, images: Vec<(String, String)>) -> Self {
        self.images = images;
        self
    }

    /// Add a metadata entry.
    ///
    /// # `metadata` is NEVER rendered into model-visible content (#1356)
    ///
    /// What the model receives is built by
    /// `build_tool_result_content(success, error, output)` — it takes no
    /// `metadata` parameter, and none of its call sites pass one. A value
    /// written here is therefore invisible to the model on every path, in
    /// every mode. `metadata` is BOOKKEEPING for the loop's control signals
    /// and for diagnostics, not a message channel.
    ///
    /// The only keys production code READS are those five control signals,
    /// through the accessors on this type:
    /// `compact_requested` ([`Self::requests_compaction`]),
    /// `end_turn` ([`Self::requests_turn_end`]),
    /// `exit_code` ([`Self::exit_code`]),
    /// `run_id` ([`Self::exec_row_id`]) and
    /// `detach_cause` ([`Self::detached_handover`]).
    /// Every other key seen in the tree (`path`, `bytes`, `total_lines`,
    /// `chars`, `pages_rendered`, `sitemap_url`, …) is descriptive and is
    /// only ever read by tests.
    ///
    /// So: **a message the model must see belongs in `output`**, appended to
    /// the body the tool already built. A warning parked in `metadata` is a
    /// warning nobody reads — `read_file` did exactly that with its
    /// truncation notice, and the model read a cut body as end-of-file
    /// (#1356). A non-control key here is free to keep for structure or for
    /// tests; just never rely on it reaching the model.
    pub fn with_metadata(mut self, key: String, value: String) -> Self {
        self.metadata.insert(key, value);
        self
    }

    /// Whether this result asks the loop to compact the context (#955).
    ///
    /// `slash_command`'s `/compact` arm is the only producer. A tool handler
    /// runs mid-loop holding no `&mut AgentContext`, so it cannot compact
    /// itself — it can only ASK. The loop reads this at the tool-result
    /// boundary, where the message list is a complete `tool_use`/
    /// `tool_result` pair, and performs a real manual compaction there.
    ///
    /// Anything other than an explicit `"true"` means no request, so a
    /// malformed or absent value can never force an unexpected compaction.
    pub fn requests_compaction(&self) -> bool {
        matches!(
            self.metadata.get("compact_requested").map(String::as_str),
            Some("true")
        )
    }

    /// Whether this result asks the loop to END THE TURN (#1139).
    ///
    /// `await`'s park path is the only producer. Like
    /// [`Self::requests_compaction`], a tool handler runs mid-loop holding no
    /// `&mut AgentContext`, so it cannot end the turn itself — it can only ASK,
    /// and the loop reads this at the tool-result boundary.
    ///
    /// This is deliberately NOT a static whole-tool property: `await` must end
    /// the turn when it PARKS and keep the turn alive when it BLOCKS, and only
    /// the result knows which path it took. A park has already persisted its own
    /// output, so a further iteration would be a call spent saying nothing.
    ///
    /// Anything other than an explicit `"true"` means no request, so a
    /// malformed or absent value can never end a turn unexpectedly.
    pub fn requests_turn_end(&self) -> bool {
        matches!(
            self.metadata.get("end_turn").map(String::as_str),
            Some("true")
        )
    }

    /// Whether this result RENDERED an option surface — the interactive
    /// follow-up buttons under the reply (#1352).
    ///
    /// `suggest_options` is the only producer, and it stamps this only on the
    /// path that really fired `ProgressEvent::SuggestedOptions`: a refused set
    /// (duplicate first words, more than the option cap, a headless surface)
    /// returns `ToolResult::error` and renders nothing, so the turn must keep
    /// running for the model to say something the user can act on.
    ///
    /// The loop reads this for two separate purposes that used to be one
    /// confused flag: the turn ENDS on this iteration, and the #541 phantom
    /// exemption knows a surface was on screen so a following text-only
    /// iteration is a sign-off rather than narration.
    ///
    /// Success-gated on purpose: this is the post-#1352 form of the old
    /// `halts_turn(name) && result.success` pair. A result that reports failure
    /// can never end a turn, whatever metadata it carries.
    pub fn renders_option_surface(&self) -> bool {
        self.success
            && matches!(
                self.metadata.get("option_surface").map(String::as_str),
                Some("true")
            )
    }

    /// The process exit code this result carries, when the tool ran one (#763).
    ///
    /// `bash` — and any tool that spawns a process — records the code under the
    /// `exit_code` metadata key. `None` means no process ran: either the tool
    /// is not a process runner, or it failed before spawning one. The execution
    /// record's call sites use this to keep the PROCESS outcome (`exit_code`)
    /// apart from the TOOL outcome (`status`), so an intentional `rc != 0` is
    /// no longer written as a tool failure.
    pub fn exit_code(&self) -> Option<i32> {
        self.metadata.get("exit_code").and_then(|v| v.parse().ok())
    }

    /// The id this call's `tool_executions` row is keyed by (#787).
    ///
    /// A tool that handed its work to the background manager stamps the run id
    /// into `metadata`, and the row takes that id — which is what lets the
    /// completion write the run's REAL outcome back onto the row that described
    /// its spawn. Every other tool gets a fresh id, exactly as before.
    pub fn exec_row_id(&self) -> String {
        self.metadata
            .get("run_id")
            .cloned()
            .unwrap_or_else(|| uuid::Uuid::new_v4().to_string())
    }

    /// The detach facts, when this call really left the turn (#808).
    ///
    /// `run_id` alone is NOT the signal: it says a run exists, not that the
    /// work left this turn — a tool may stamp one and still return inline. The
    /// explicit `detach_cause` key is the signal, so both facts must be present
    /// for this to return `Some`.
    ///
    /// The key's VALUE is only a validity check (#812). #808 also carried the
    /// cause as an enum, because the channel layer announced a detach in words
    /// and the two arms read differently; #811 deleted those words, so both
    /// causes now render the same `⏏️` row and nothing consumes the
    /// distinction. The key itself stays — it is what separates "a run exists"
    /// from "the work left this turn".
    pub fn detached_handover(&self) -> Option<DetachedHandover> {
        match self.metadata.get("detach_cause")?.as_str() {
            "handover" | "spawn" => {}
            _ => return None,
        }
        Some(DetachedHandover {
            run_id: self.metadata.get("run_id")?.clone(),
        })
    }
}

/// What the channel layer needs in order to state that a run left the turn (#808).
///
/// `run_id` is the whole payload: it is what the liveness prune keys on, and
/// what a completion writes back onto the row that described the spawn. The
/// cause and the lifetime ceiling that #808 carried here were only ever read by
/// the announcement sentence #811 deleted (#812).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DetachedHandover {
    pub run_id: String,
}

/// Tool capability flags
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolCapability {
    /// Can read files
    ReadFiles,
    /// Can write files
    WriteFiles,
    /// Can execute shell commands
    ExecuteShell,
    /// Can access network
    Network,
    /// Can modify system state
    SystemModification,
    /// Can manage plans and tasks
    PlanManagement,
}

/// MCP-style behavioral risk annotations for a tool.
///
/// Mirrors the Model Context Protocol's tool annotations: four orthogonal
/// axes describing a tool's behavior, not a flat capability taxonomy.
/// Defaults are deliberately pessimistic (assume the worst until a tool
/// declares otherwise), matching MCP: an unannotated tool is treated as
/// environment-modifying, destructive, non-idempotent, and open-world.
///
/// These hints are the source of truth for the risk decisions in
/// `classify.rs`. Because our tools are first-party (we author them), the
/// hints are trusted contracts the gate and approval policy can enforce,
/// not merely advisory UX hints as in MCP's untrusted-server model.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ToolHints {
    /// Tool does not modify its environment. Default: `false`.
    pub read_only: bool,
    /// If it modifies, may perform destructive (vs additive) updates.
    /// Only meaningful when `read_only == false`. Default: `true`.
    pub destructive: bool,
    /// Safe to call repeatedly with the same args (no extra effect).
    /// Only meaningful when `read_only == false`. Default: `false`.
    pub idempotent: bool,
    /// Interacts with an open world of external entities vs a closed
    /// domain. Default: `true`.
    pub open_world: bool,
}

impl Default for ToolHints {
    fn default() -> Self {
        // Pessimistic / fail-safe defaults, matching MCP.
        Self {
            read_only: false,
            destructive: true,
            idempotent: false,
            open_world: true,
        }
    }
}

impl ToolHints {
    /// Bridge: derive hints from a legacy [`ToolCapability`] set.
    ///
    /// Used by the default [`Tool::hints`] implementation so existing
    /// tools keep their current behavior while migrating to explicit
    /// hints. The destructive trio maps to `!read_only && destructive`;
    /// `Network` maps to `open_world`.
    pub fn from_capabilities(capabilities: &[ToolCapability]) -> Self {
        let destructive = super::classify::is_destructive(capabilities);
        Self {
            read_only: !destructive,
            destructive,
            idempotent: false,
            open_world: capabilities.contains(&ToolCapability::Network),
        }
    }
}

/// Tool trait - defines an executable tool
#[async_trait]
pub trait Tool: Send + Sync {
    /// Get the tool name
    fn name(&self) -> &str;

    /// Get the tool description
    fn description(&self) -> &str;

    /// Get the input schema (JSON Schema format)
    fn input_schema(&self) -> Value;

    /// Get the tool's capabilities
    fn capabilities(&self) -> Vec<ToolCapability>;

    /// Get the tool's MCP-style behavioral risk hints.
    ///
    /// Defaults to deriving from [`Tool::capabilities`]; override per-tool
    /// for precision (e.g. mark a channel send as `destructive` +
    /// `open_world`, or a pure read as `read_only` + `idempotent`).
    fn hints(&self) -> ToolHints {
        ToolHints::from_capabilities(&self.capabilities())
    }

    /// Check if the tool requires approval before execution
    fn requires_approval(&self) -> bool {
        super::classify::is_destructive_hints(&self.hints())
    }

    /// Check if this specific invocation requires approval.
    /// Override for tools where only certain operations need approval (e.g. plan finalize).
    fn requires_approval_for_input(&self, _input: &Value) -> bool {
        self.requires_approval()
    }

    /// Execute the tool with given input
    async fn execute(&self, input: Value, context: &ToolExecutionContext) -> Result<ToolResult>;

    /// Validate input before execution
    fn validate_input(&self, _input: &Value) -> Result<()> {
        // Default implementation - no validation
        Ok(())
    }

    /// The single path this invocation will write, resolved against the
    /// working directory. `None` for tools that write nothing.
    ///
    /// One per-tool source of truth for "which file does this touch". The
    /// batch scheduler and the recent-path bookkeeping both ask the tool
    /// itself instead of keeping a central name table, which drifts as tools
    /// are added and then silently reports "writes nothing" for a writer it
    /// does not know (#593).
    fn write_target(
        &self,
        _input: &Value,
        _working_directory: &std::path::Path,
    ) -> Option<std::path::PathBuf> {
        None
    }
}

/// Resolve the `path` argument shared by the file-writing tools.
///
/// `edit_file`, `write_file`, `hashline_edit` and `write_opencrabs_file` all
/// address their target through the same `path` key, so the extraction lives
/// here once. A tool whose input names its target differently overrides
/// [`Tool::write_target`] itself rather than bending this helper.
pub(crate) fn write_target_from_path_arg(
    input: &Value,
    working_directory: &std::path::Path,
) -> Option<std::path::PathBuf> {
    input
        .get("path")
        .and_then(|v| v.as_str())
        .filter(|p| !p.trim().is_empty())
        .map(|p| super::error::resolve_tool_path(p, working_directory))
}

#[cfg(test)]
mod exec_row_id_tests {
    use super::*;

    /// #787 — a tool that handed its work to the background manager stamps the
    /// run id, and the `tool_executions` row takes it. That shared id is the
    /// only thing linking a row to the run whose outcome it should describe.
    #[test]
    fn a_detached_result_keys_its_row_by_the_run_id() {
        let mut result = ToolResult::success("Started in the background: make".to_string());
        result
            .metadata
            .insert("run_id".to_string(), "3f2b".to_string());
        assert_eq!(result.exec_row_id(), "3f2b");
    }

    /// Every other tool keeps a fresh id per call — the row's historical shape.
    #[test]
    fn an_ordinary_result_gets_a_fresh_id_per_call() {
        let result = ToolResult::success("ok".to_string());
        let a = result.exec_row_id();
        let b = result.exec_row_id();
        assert!(!a.is_empty(), "a row id is always minted");
        assert_ne!(a, b, "two calls must not share a row");
    }
}
