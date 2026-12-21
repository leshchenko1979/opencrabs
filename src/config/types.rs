//! Configuration types, defaults, loading, and validation.

use super::provider_registry::ProviderRegistryConfig;
use crate::utils::scope::PriorityClass;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Outcome of the FIRST `Config::load()` in the process, kept so the TUI can
/// tell the user at startup that it is running on recovered values.
///
/// Written once and only ever read, never consumed: the previous consume-once
/// flags were stolen by whichever thread called the accessor first, so a
/// concurrent reader silently cleared the signal out from under the startup
/// notification (#912). Everything that needs the outcome of a SPECIFIC load
/// takes it from `Config::load_with_status()` instead.
pub(crate) static FIRST_LOAD_STATUS: std::sync::OnceLock<ConfigLoadStatus> =
    std::sync::OnceLock::new();

/// User-facing config warnings collected during load: unknown top-level keys
/// (possible typos) and the legacy channel layout, each rendered as a
/// self-describing sentence so one list can carry both (#341).
static CONFIG_TYPO_WARNINGS: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

/// Mutex protecting read-modify-write cycles on config.toml / keys.toml.
/// Without this, concurrent `write_key` calls can race: one reads while
/// another is mid-write, gets a partial/empty file, parses it as empty,
/// and overwrites the real config with an empty table.
pub static CONFIG_FILE_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Main configuration structure
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Config {
    /// provider registry integration configuration
    #[serde(default)]
    pub provider_registry: ProviderRegistryConfig,

    /// Database configuration
    #[serde(default)]
    pub database: DatabaseConfig,

    /// Logging configuration
    #[serde(default)]
    pub logging: LoggingConfig,

    /// Debug options
    #[serde(default)]
    pub debug: DebugConfig,

    /// LLM provider configurations
    #[serde(default)]
    pub providers: ProviderConfigs,

    /// Messaging channel integrations
    #[serde(default)]
    pub channels: ChannelsConfig,

    /// Agent behaviour configuration
    #[serde(default)]
    pub agent: AgentConfig,

    /// Daemon mode configuration (systemd / launchd service)
    #[serde(default)]
    pub daemon: DaemonConfig,

    /// A2A (Agent-to-Agent) protocol gateway configuration
    #[serde(default, alias = "gateway")]
    pub a2a: A2aConfig,

    /// Image generation and vision configuration
    #[serde(default)]
    pub image: ImageConfig,

    /// Cron job defaults
    #[serde(default)]
    pub cron: CronConfig,

    /// Memory / embedding configuration
    #[serde(default)]
    pub memory: MemoryConfig,

    /// Tiered decision cache (#1648): per-tier reuse rings with a
    /// release-day keep-or-cut evaluation. Empty section = feature fully
    /// off, every code path behaves exactly like before this existed.
    #[serde(default)]
    pub decisions: DecisionsConfig,

    /// Brain-file behaviour: read-time empty-section stripping and other
    /// per-file knobs. Optional — defaults preserve historical behaviour
    /// where strip-on-load was off.
    #[serde(default)]
    pub brain: BrainConfig,

    /// Browser configuration for browser_navigate and browser_click tools.
    /// When `cdp_endpoint` is set, connects to an existing Chromium instance
    /// instead of spawning a new one. Useful for sharing a single browser
    /// across multiple profiles to save memory.
    #[serde(default)]
    pub browser: BrowserConfig,

    /// Self-repair configuration for `/doctor --fix` and the startup sweep
    #[serde(default)]
    pub doctor: DoctorConfig,

    /// TUI (terminal UI) configuration: theme, display preferences.
    /// Optional — defaults preserve current (crab-dark) rendering.
    #[serde(default)]
    pub tui: TuiConfig,

    /// Retry tuning for provider requests (#346). An absent section — or an
    /// absent key inside it — falls back to the built-in defaults, i.e.
    /// exactly the pre-#346 behaviour.
    #[serde(default)]
    pub retry: RetrySection,
    /// Runtime feature flags (#1705): opt-in capabilities that default
    /// OFF so per-use cost and storage only appear when the operator
    /// asks for them. Empty section = everything off.
    #[serde(default)]
    pub features: FeaturesConfig,
}

/// Global retry tuning for provider requests (#346).
///
/// Every field is optional. Resolution order for a given provider is
/// per-provider `retry_*` override → this section → the built-in family
/// preset → [`crate::utils::retry::RetryConfig::default`], so an existing
/// `config.toml` keeps its behaviour byte-for-byte.
///
/// ```toml
/// [retry]
/// max_attempts       = 4
/// initial_delay_secs = 1.0
/// max_delay_secs     = 30.0
/// backoff_multiplier = 2.0
/// jitter             = 0.1
/// ```
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RetrySection {
    /// Maximum in-place retry attempts. `0` disables retries entirely.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_attempts: Option<u32>,
    /// Seconds to wait before the first retry.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub initial_delay_secs: Option<f64>,
    /// Ceiling for the exponential backoff, in seconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_delay_secs: Option<f64>,
    /// Backoff multiplier (2.0 = classic doubling).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backoff_multiplier: Option<f64>,
    /// Random jitter fraction applied to each delay (0.0 = none).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub jitter: Option<f64>,
}

/// Opt-in runtime feature flags (#1705).
///
/// ```toml
/// [features]
/// audit_recording = true   # write turn_retrievals + turn_outcomes for /audit
/// ```
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct FeaturesConfig {
    /// Audit recording (#1705): persist one `turn_retrievals` row per
    /// read-class tool call (read/search/list) and one `turn_outcomes` row
    /// per turn with the mechanically-observed verdict. Default off: with
    /// the flag unset the tables stay empty and `/audit` renders the
    /// pre-existing ACTION data only. Resolved once at agent construction
    /// (same policy as `[agent] lazy_tools`), so a change needs a restart
    /// or config reload.
    #[serde(default)]
    pub audit_recording: bool,
}

/// TUI (terminal UI) configuration.
///
/// ```toml
/// [tui]
/// theme = "dracula"   # any built-in or user preset; omit for crab-dark default
/// ```
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TuiConfig {
    /// Active theme name. Case-insensitive lookup against built-in presets
    /// (crab-dark, dracula, alucard, monokai, solarized-light, solarized-dark,
    /// catppuccin-mocha, catppuccin-latte) and user presets under
    /// `~/.opencrabs/themes/*.toml`. `None` / empty = crab-dark default.
    #[serde(default)]
    pub theme: Option<String>,
}

/// Custom deserializer for `[brain.caps]` that accepts both:
///
/// - Quoted keys: `"AGENTS.md" = 600` (already a string key → usize)
/// - Unquoted dotted keys: `AGENTS.md = 600` (TOML 1.0 treats as nested table
///   `{AGENTS: {md: 600}}` which this deserializer flattens back)
fn deser_caps_compat<'de, D>(d: D) -> std::result::Result<BTreeMap<String, usize>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    use serde::Deserialize as _;

    let value: toml::Value = toml::Value::deserialize(d)?;
    let mut result = BTreeMap::new();
    if let Some(table) = value.as_table() {
        flatten_caps_table(table, String::new(), &mut result);
    }
    Ok(result)
}

/// Recursively walk a TOML table, reconstructing dotted keys from nested tables.
fn flatten_caps_table(
    table: &toml::map::Map<String, toml::Value>,
    prefix: String,
    out: &mut BTreeMap<String, usize>,
) {
    for (key, value) in table {
        let full_key = if prefix.is_empty() {
            key.clone()
        } else {
            format!("{}.{}", prefix, key)
        };
        if let Some(n) = value.as_integer() {
            out.insert(full_key, n as usize);
        } else if let Some(sub_table) = value.as_table() {
            flatten_caps_table(sub_table, full_key, out);
        }
    }
}

/// Brain-file behaviour configuration. Issue #164 added read-time stripping
/// of empty header stubs (`## Header` with no body) so the LLM never sees
/// dead sections, plus a per-file line cap so `sync_templates` cannot
/// silently grow a file past the user's budget.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BrainConfig {
    /// Strip header stubs from brain-file reads. Default true. Writes are
    /// never affected — disk stays authoritative; only the loaded view is
    /// filtered.
    #[serde(default = "default_strip_empty_sections")]
    pub strip_empty_sections: bool,

    /// Per-file line caps for `sync_templates`. When a merged file would
    /// exceed its cap, the sync BAILS instead of writing — the user sees
    /// a warning naming the file, the current and upstream line counts,
    /// and the top-3 largest new sections that would have been added.
    /// Empty map means no cap configured beyond `default_brain_file_cap`.
    /// Issue #164 fix 2.
    #[serde(default, deserialize_with = "deser_caps_compat")]
    pub caps: std::collections::BTreeMap<String, usize>,

    /// Fallback cap applied to any brain file not explicitly listed in
    /// `caps`. Default 500 lines per the issue's recommended budget.
    #[serde(default = "default_brain_file_cap")]
    pub default_cap: usize,
}

/// `[doctor]` — self-repair switches for `/doctor --fix` and the startup
/// sweep (#1114).
#[derive(Debug, Clone, Copy, serde::Serialize, serde::Deserialize)]
pub struct DoctorConfig {
    /// Run the repair sweep automatically at startup (stuck cron rows,
    /// stale pre-init plan markers, loose brain/log permissions). Set false
    /// to restrict repairs to explicit `/doctor --fix` invocations.
    #[serde(default = "default_true")]
    pub auto_fix: bool,
}

impl Default for DoctorConfig {
    fn default() -> Self {
        Self { auto_fix: true }
    }
}

fn default_true() -> bool {
    true
}

fn default_auto() -> String {
    "auto".to_string()
}

fn default_strip_empty_sections() -> bool {
    true
}

fn default_brain_file_cap() -> usize {
    500
}

impl Default for BrainConfig {
    fn default() -> Self {
        Self {
            strip_empty_sections: default_strip_empty_sections(),
            caps: std::collections::BTreeMap::new(),
            default_cap: default_brain_file_cap(),
        }
    }
}

impl BrainConfig {
    /// Resolve the line cap for a specific filename. Looks up `caps` first,
    /// falls back to `default_cap`. Filenames are matched exactly (case
    /// sensitive) so `TOOLS.md` and `tools.md` are distinct entries.
    pub fn cap_for(&self, filename: &str) -> usize {
        self.caps.get(filename).copied().unwrap_or(self.default_cap)
    }
}

/// Browser configuration for browser_navigate and browser_click tools.
///
/// When `cdp_endpoint` is set, the browser manager connects to an existing
/// Chromium instance via Chrome DevTools Protocol instead of spawning a new
/// one. This allows multiple profiles to share a single browser, saving
/// significant memory (each Chromium instance uses ~250-300MB).
///
/// Example in config.toml:
/// ```toml
/// [browser]
/// cdp_endpoint = "http://localhost:9222"
/// ```
///
/// To start a standalone Chromium with CDP enabled:
/// ```bash
/// chromium --remote-debugging-port=9222 --headless --no-sandbox
/// ```
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct BrowserConfig {
    /// CDP endpoint for an existing Chromium instance with remote debugging
    /// enabled. When set, the browser manager connects to this endpoint instead
    /// of spawning a new browser, so multiple profiles can share one Chromium.
    ///
    /// Prefer the `http://host:port` form — the manager queries `/json/version`
    /// to discover the real devtools websocket URL. A bare `ws://host:port` is
    /// also accepted (normalized to `http://` internally); a full
    /// `ws://host:port/devtools/browser/<id>` URL is used as-is.
    ///
    /// Example: "http://localhost:9222"
    #[serde(default)]
    pub cdp_endpoint: Option<String>,
}

/// Daemon mode configuration (systemd / launchd service).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DaemonConfig {
    /// Health check HTTP port. When set, `opencrabs daemon` binds a tiny HTTP
    /// server on `0.0.0.0:<port>` that responds to `GET /health` with 200 OK.
    /// Useful for systemd watchdog, uptime monitors, and external health probes.
    #[serde(default)]
    pub health_port: Option<u16>,

    /// Whether this daemon adopts and runs cron schedulers for secondary profiles (#184).
    /// Defaults to true. When false, or when running with an explicit `-p <name>` flag,
    /// foreign profiles are not adopted.
    #[serde(default = "default_true")]
    pub adopt_profiles: bool,

    /// How long a graceful shutdown may spend draining live sub-agents before
    /// it records them interrupted and exits (#1086).
    ///
    /// A `systemctl --user restart` sends `SIGTERM`; the daemon answers it by
    /// cancelling every live child, waiting for their tasks, and only then
    /// releasing its profile locks. The wait is bounded because a child can be
    /// wedged inside a tool call — a socket that never answers, a subprocess
    /// that never exits — and a shutdown that waits for that is a shutdown that
    /// never happens. Whatever has not settled by this deadline gets an
    /// `Interrupted` status record written for it, which is what boot recovery
    /// would otherwise have to guess.
    ///
    /// Eight seconds is comfortably inside systemd's default
    /// `TimeoutStopSec=90`, so a restart still looks prompt to the operator.
    #[serde(default = "default_shutdown_drain_secs")]
    pub shutdown_drain_secs: u64,

    /// How long the shutdown kill may spend taking detached runs down before
    /// it SIGKILLs whatever is left (#1173).
    ///
    /// A detached run is spawned under `setsid` inside its own transient scope
    /// (`systemd-run --user --scope --slice=oc-tasks.slice`), which makes it a
    /// **sibling unit** rather than a child: stopping this unit signals its own
    /// cgroup, so nothing in systemd ever reaps a run once the daemon exits. Without this the runs
    /// accumulate — measured at 46 tasks / 640 MB across two weeks of
    /// restarts — and each one is unwatchable, because the roster that could
    /// address it dies with the process.
    ///
    /// Five seconds is a grace for a process to close its own sockets and
    /// files, not a budget for finishing work: a run still alive at the
    /// deadline gets `SIGKILL`. It is deliberately SHORT and separate from
    /// [`Self::shutdown_drain_secs`] because the two bound different things —
    /// a sub-agent may be mid-tool-call and worth waiting for, while a detached
    /// run has already been told to stop and has no reason to linger.
    ///
    /// Both budgets are spent inside the unit's `TimeoutStopUSec=1min 30s`;
    /// `shutdown_budget_fits_stop_timeout` pins the sum so a raised default
    /// cannot silently outlive the stop timeout and get SIGKILLed by systemd
    /// mid-shutdown.
    #[serde(default = "default_shutdown_kill_secs")]
    pub shutdown_kill_secs: u64,

    /// Whether a daemon stop takes its detached runs down with it (#1173).
    ///
    /// `true` is the default because a run still in the roster is a run this
    /// process owns, and leaving it behind orphans it: no reaper, no watcher,
    /// and its slice budget spent forever. `false` is for the operator who
    /// deliberately wants a job to survive the restart.
    ///
    /// The escape for a job that must outlive a restart is NOT this flag — it
    /// is to arm the job as its own `systemd-run` scope or unit, so it never
    /// enters this roster at all. Everything the harness ships that must
    /// survive (the ship chain, the swap handoff, the evolve restart timer)
    /// already does exactly that.
    #[serde(default = "default_true")]
    pub kill_detached_on_shutdown: bool,
}

/// Default for [`DaemonConfig::shutdown_drain_secs`] (#1086).
fn default_shutdown_drain_secs() -> u64 {
    8
}

/// Default for [`DaemonConfig::shutdown_kill_secs`] (#1173).
fn default_shutdown_kill_secs() -> u64 {
    5
}

impl Default for DaemonConfig {
    fn default() -> Self {
        Self {
            health_port: None,
            adopt_profiles: true,
            shutdown_drain_secs: default_shutdown_drain_secs(),
            shutdown_kill_secs: default_shutdown_kill_secs(),
            kill_detached_on_shutdown: true,
        }
    }
}

/// A2A (Agent-to-Agent) protocol gateway configuration.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct A2aConfig {
    /// Whether the A2A gateway is enabled (default: false)
    #[serde(default)]
    pub enabled: bool,

    /// Bind address (default: "127.0.0.1")
    #[serde(default = "default_a2a_bind")]
    pub bind: String,

    /// Gateway port (default: 18790)
    #[serde(default = "default_a2a_port")]
    pub port: u16,

    /// Allowed CORS origins — must be set explicitly, no cross-origin requests allowed by default
    #[serde(default)]
    pub allowed_origins: Vec<String>,

    /// Optional externally-reachable URL for this profile's gateway (public
    /// IP, tailscale hostname, relay). The target declares how it is reachable
    /// once; every caller inherits it via `profile_list` / the agent card.
    /// Absent → callers fall back to `http://{bind}:{port}` (same-box use).
    #[serde(default)]
    pub advertise_url: Option<String>,

    /// Optional API key for authenticating incoming A2A requests (Bearer token).
    /// If set, all JSON-RPC requests must include `Authorization: Bearer <key>`.
    /// If unset, no authentication is required (suitable for loopback-only use).
    #[serde(default)]
    pub api_key: Option<String>,
}

fn default_a2a_bind() -> String {
    "127.0.0.1".to_string()
}

fn default_a2a_port() -> u16 {
    18790
}

impl Default for A2aConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            bind: default_a2a_bind(),
            port: default_a2a_port(),
            allowed_origins: vec![],
            advertise_url: None,
            api_key: None,
        }
    }
}

/// Messaging channel integrations configuration
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ChannelsConfig {
    #[serde(default)]
    pub telegram: TelegramConfig,
    #[serde(default)]
    pub discord: DiscordConfig,
    #[serde(default)]
    pub whatsapp: WhatsAppConfig,
    #[serde(default)]
    pub slack: SlackConfig,
    #[serde(default)]
    pub trello: TrelloConfig,
    #[serde(default)]
    pub signal: SignalConfig,
    #[serde(default)]
    pub google_chat: GoogleChatConfig,
    #[serde(default)]
    pub imessage: IMessageConfig,
}

/// When the bot should respond to messages in group channels.
/// DMs always get a response regardless of this setting.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum RespondTo {
    /// Respond to all messages from allowed users
    All,
    /// Only respond to direct messages, ignore group channels entirely
    DmOnly,
    /// Only respond when @mentioned (or replied-to on Telegram)
    #[default]
    Mention,
    /// Auto-switch: respond to all when ≤1 active sender, switch to
    /// mention-only when a second unique sender is detected (#244).
    /// Once switched, stays mention-only until manually reset.
    Auto,
}

/// Deserialize `allowed_users` from either a TOML integer array (legacy) or string array.
fn deser_users_compat<'de, D>(d: D) -> Result<Vec<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    use serde::Deserialize;
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum NumOrStr {
        Int(i64),
        Str(String),
    }
    Vec::<NumOrStr>::deserialize(d).map(|v| {
        v.into_iter()
            .map(|x| match x {
                NumOrStr::Int(n) => n.to_string(),
                NumOrStr::Str(s) => s,
            })
            .collect()
    })
}

/// Deserialize an optional free-text value from whatever scalar TOML holds.
///
/// A group title that happens to read as a number or a bool (`2026`, `true`)
/// is a perfectly ordinary group name, and a hand-edited config will carry it
/// unquoted. Without this, one such line fails the whole config load over a
/// field that is pure display metadata.
fn deser_opt_text_compat<'de, D>(d: D) -> Result<Option<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    use serde::Deserialize;
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Scalar {
        Str(String),
        Int(i64),
        Float(f64),
        Bool(bool),
    }
    Ok(Option::<Scalar>::deserialize(d)?.map(|s| match s {
        Scalar::Str(s) => s,
        Scalar::Int(n) => n.to_string(),
        Scalar::Float(f) => f.to_string(),
        Scalar::Bool(b) => b.to_string(),
    }))
}

/// Telegram userbot configuration — the receive-only MTProto user session.
///
/// This plane logs in as the user's account and receives updates from chats the
/// Bot API cannot see. Text from `allowed_chats` is passively stored for
/// explicit retrieval; it never invokes the agent or writes to Telegram.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TelegramUserbotConfig {
    #[serde(default)]
    pub enabled: bool,
    /// Telegram app api_id (my.telegram.org → API development tools).
    pub api_id: Option<i64>,
    /// Telegram app api_hash — a secret; belongs in keys.toml.
    pub api_hash: Option<String>,
    /// Login phone in international format (e.g. +2547…).
    pub phone: Option<String>,
    /// Local session path. Default: <opencrabs home>/telegram_userbot.session
    pub session_path: Option<String>,
    /// Chat IDs whose inbound text may be passively stored. Empty = dry mode.
    #[serde(default)]
    pub allowed_chats: Vec<String>,
}

/// Telegram channel configuration
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TelegramConfig {
    #[serde(default)]
    pub userbot: TelegramUserbotConfig,
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub token: Option<String>,
    /// Allowlisted Telegram user IDs (numeric). Accepts int or string arrays.
    #[serde(default, deserialize_with = "deser_users_compat")]
    pub allowed_users: Vec<String>,
    /// Restrict bot to specific channel IDs. Empty = all channels. DMs always pass.
    #[serde(default)]
    pub allowed_channels: Vec<String>,
    /// When the bot should respond: "all", "dm_only", or "mention" (default)
    #[serde(default)]
    pub respond_to: RespondTo,
    /// Idle session timeout in hours for non-owner sessions.
    #[serde(default)]
    pub session_idle_hours: Option<f64>,
    /// Send structured replies and flow blocks as native Telegram rich
    /// messages (Bot API 10.1: tables, headings, lists, math, collapsible
    /// details). On by default (#425). Older clients and Telegram Web show
    /// rich messages as a "not supported" placeholder, so users on outdated
    /// clients can disable it in the onboard dialog or via
    /// `/onboard:channels telegram richtext off`; the universal HTML
    /// rendering (which works on every client) is used instead.
    #[serde(default = "default_true")]
    pub rich_messages: bool,
    /// Render ```mermaid code fences as inline diagram images inside rich
    /// messages (#1044). Diagrams are rendered by mermaid.ink over HTTP and
    /// embedded as `<img>` in the Telegram rich-HTML message; a diagram the
    /// renderer rejects degrades to a legible failure block instead of
    /// breaking the message. Note: the diagram source is sent to mermaid.ink
    /// (a third party) for rendering. Requires `rich_messages`. Disable to
    /// keep mermaid fences as plain code blocks.
    #[serde(default = "default_true")]
    pub mermaid_render: bool,
    /// Mermaid diagram glyph palette. `auto` (default) follows the ACTIVE TUI
    /// theme: a `surface_code` relative luminance below 0.5 selects `dark`,
    /// otherwise `default`. Any other value is passed through as a mermaid
    /// theme name (`forest`, `neutral`, `base`, ...); an unrecognized value
    /// normalizes to the `auto` result and logs a warning.
    ///
    /// The Telegram Bot API exposes NO client dark/light preference — no field
    /// on `User`, `Chat` or `Message` reports the active theme — so following
    /// the CLIENT is impossible from the bot side; this follows the SERVER's
    /// active theme instead. Requires `mermaid_render`.
    #[serde(default = "default_auto")]
    pub mermaid_theme: String,
    /// Mermaid diagram background — the parameter that removes the
    /// transparency which composited diagrams onto white in a dark client
    /// (#318). `auto` (default) uses the active TUI theme's `surface_code` as
    /// 6-hex (`#282d37` for crab-dark); `none` restores the pre-#318
    /// transparent look; any other value must be a 6-hex colour (`#RRGGBB` or
    /// `RRGGBB`). An unrecognized value normalizes to the `auto` result and
    /// logs a warning. Requires `mermaid_render`.
    #[serde(default = "default_auto")]
    pub mermaid_bg: String,
    /// Silently ignore /start commands from non-allowed users in group chats.
    /// When true (default), the bot does NOT reply with user ID in groups.
    /// Users who need their ID can DM the bot instead.
    #[serde(default = "default_true")]
    pub silence_group_start: bool,
    /// Bot owner user IDs. Owners can access gated commands, see hidden files
    /// in /cd, and manage profiles. When unset, defaults to the first entry
    /// in `allowed_users`. Accepts int or string arrays.
    #[serde(default, deserialize_with = "deser_users_compat")]
    pub bot_owner: Vec<String>,
    /// Seconds between passes of the periodic await sweep (#344) — the runtime
    /// backstop for a lane parked on an external completion that never
    /// arrives. `0` disables the sweep entirely.
    ///
    /// Re-resolved on every tick, so editing this takes effect within one
    /// period instead of at the next restart (same contract as the memory
    /// backfill sweep).
    ///
    /// Default: 300 (five minutes).
    #[serde(default = "default_await_sweep_interval_secs")]
    pub await_sweep_interval_secs: u64,
    /// How long a declared wait may stand before the sweep calls it stale and
    /// wakes the lane anyway (#344) — the run that died, the peer lane that
    /// never answered, the owner decision that is not coming.
    ///
    /// Must be comfortably LONGER than a healthy external completion, or the
    /// sweep pre-empts waits that were about to resolve on their own. A lane
    /// woken early is not damaged — it re-checks the dependency and re-parks —
    /// but it burns a turn, so this is a patience knob, not a safety knob.
    ///
    /// Default: 3600 (one hour).
    #[serde(default = "default_await_stale_secs")]
    pub await_stale_secs: i64,
    /// Proactive per-peer flood governors (#1211), `[channels.telegram.
    /// rate_limiter]`. Three independent token buckets keyed by forum chat id
    /// — typing (~1 call / 3 s, burst 8, concurrent sessions coalesced per
    /// topic), edits (18/min by default with a priority drop ladder clock → brain
    /// preview → intermediary → status; settle renders and plan-card refreshes
    /// queue latest-wins and are never dropped) and sends (~1/s under an
    /// ~18/min ceiling) — keep a busy multi-topic deployment under Telegram's
    /// documented per-peer budgets BEFORE the API answers 429, instead of only
    /// sleeping after (`rate_limit::wait_out`). Enforcement is forums-only:
    /// a chat counts as governed once any call is observed carrying a topic
    /// id, and DMs (positive chat ids) are never touched. Defaults mirror the
    /// documented bot regime; tuning down is safe, tuning up invites back the
    /// flood windows this exists to prevent.
    #[serde(default)]
    pub rate_limiter: RateLimiterConfig,
    /// Per-group access control and behavior overrides, keyed by chat id:
    /// `[channels.telegram.groups.<chat_id>]`. A user listed under a group's
    /// `allowed_users` may interact in THAT group only and is still refused in
    /// DMs unless they are also a global admin (`allowed_users`) or the owner.
    /// Set a group's `open = true` to let ANY member of that group interact
    /// there without being individually listed (DMs and other groups stay
    /// locked).
    #[serde(default)]
    pub groups: std::collections::HashMap<String, TelegramGroupConfig>,
}

impl Default for TelegramConfig {
    fn default() -> Self {
        Self {
            userbot: TelegramUserbotConfig::default(),
            enabled: false,
            token: None,
            allowed_users: Vec::new(),
            allowed_channels: Vec::new(),
            respond_to: RespondTo::default(),
            session_idle_hours: None,
            rich_messages: true,
            mermaid_render: true,
            mermaid_theme: default_auto(),
            mermaid_bg: default_auto(),
            silence_group_start: true,
            bot_owner: Vec::new(),
            await_sweep_interval_secs: default_await_sweep_interval_secs(),
            await_stale_secs: default_await_stale_secs(),
            rate_limiter: RateLimiterConfig::default(),
            groups: std::collections::HashMap::new(),
        }
    }
}

/// Five minutes between await-sweep passes (#344). Fast enough that a lane
/// whose dependency died is recovered inside the same working session, slow
/// enough that the timer is invisible in the log.
fn default_await_sweep_interval_secs() -> u64 {
    300
}

/// One hour of patience before the await sweep treats a wait as stale (#344).
/// Chosen to sit well clear of a normal CI run or peer-lane round trip, so the
/// sweep only fires on a dependency that is genuinely not coming back.
fn default_await_stale_secs() -> i64 {
    3600
}

/// Per-group access control + behaviour override for one Telegram group.
/// Lives under `[channels.telegram.groups.<chat_id>]`.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct TelegramGroupConfig {
    /// The group's human-readable title, recorded from Telegram so config is
    /// readable by a person or an agent inspecting it (#984). Sections are
    /// keyed by chat id, which on its own says nothing about which group it is.
    ///
    /// Display metadata ONLY. Access control keys off the chat id and never
    /// reads this: a group title is set by whoever administers the group, so
    /// it is untrusted text. Refreshed when the observed title changes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[serde(deserialize_with = "deser_opt_text_compat")]
    pub name: Option<String>,
    /// Users allowed to interact ONLY within this group. They are NOT granted
    /// DM access (that needs the global `allowed_users` or owner). Accepts int
    /// or string arrays, same as `allowed_users`.
    #[serde(default, deserialize_with = "deser_users_compat")]
    pub allowed_users: Vec<String>,
    /// Per-group respond mode. Overrides the channel-level `respond_to` for
    /// this group when set; `None` falls back to the global value.
    #[serde(default)]
    pub respond_to: Option<RespondTo>,
    /// Opt-in open mode for THIS group: when true, any member of this group
    /// passes the ACL without being listed in `allowed_users`. DMs and every
    /// other group stay locked (a member here is still refused in DMs and in
    /// other groups unless separately allowed). Lets a trusted group serve all
    /// its members while keeping secure-by-default everywhere else. Default:
    /// false.
    #[serde(default)]
    pub open: bool,
    /// Quiet mode for THIS group (#679): the room treats its scrollback as an
    /// archive to be scanned, so the bot stops narrating its work there. Two
    /// effects, both scoped to this group — mid-turn intermediates fold into
    /// the collapsed processing log instead of opening extra bubbles, and the
    /// PREVIOUS turn's answer is folded in place when the next turn starts.
    /// Net: at most one open bot message per topic. `false` (the default)
    /// keeps today's behaviour everywhere, DMs included.
    #[serde(default)]
    pub quiet: bool,
}

/// Proactive flood-governor knobs (#1211), `[channels.telegram.rate_limiter]`.
///
/// Defaults are the documented Telegram bot regime per peer: ~20 typing
/// actions / 5 s + 40 / 30 s, edits observed safe at ~20/min (this box
/// measured 18/min sustained tripping flood control after 15-18 min), sends
/// under ~20/min. The governors read these live on every gate evaluation.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RateLimiterConfig {
    /// Master switch. Default true — enforcement only ever engages for FORUM
    /// peers (a chat seen carrying a topic id); DMs are untouched either way,
    /// so opting out is only needed to restore fully reactive behavior.
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// G1 typing: minimum spacing between `sendChatAction` calls, keyed on the
    /// CHAT — `governor.rs` buckets one peer per chat id and a thread id only
    /// sets `forum_seen` — so the sustained ceiling is exactly `60 / interval`
    /// per chat per minute. 3 s is therefore 20/min: Telegram's documented
    /// per-group ceiling, with no headroom. Default: 3.
    #[serde(default = "default_typing_min_interval_secs")]
    pub typing_min_interval_secs: u64,
    /// G1 typing: burst capacity of the bucket (refreshes allowed before
    /// pacing bites). Default: 8.
    #[serde(default = "default_typing_burst")]
    pub typing_burst: u32,
    /// G1 typing: longest a refresh may be HELD waiting for a token before it
    /// is dropped instead. The indicator expires after ~5 s, so holding past
    /// this serves nobody. Default: 30.
    #[serde(default = "default_typing_max_hold_secs")]
    pub typing_max_hold_secs: u64,
    /// G2 edits: steady-state `editMessageText` budget per forum peer per
    /// minute (sized safely below Telegram's ~20/min group limit). Default: 18.
    #[serde(default = "default_edits_per_minute")]
    pub edits_per_minute: u32,
    /// G2 edits: burst capacity of the edit bucket. Default: 10.
    #[serde(default = "default_edit_burst")]
    pub edit_burst: u32,
    /// G3 sends: minimum spacing between full messages sent to one chat, in
    /// milliseconds. Default: 1000 (~1/s).
    #[serde(default = "default_send_min_interval_millis")]
    pub send_min_interval_millis: u64,
    /// G3 sends: per-group ceiling on full messages per minute, under the
    /// official ~20/min group limit. Default: 18.
    #[serde(default = "default_sends_ceiling_per_minute")]
    pub sends_ceiling_per_minute: u32,
    /// G3 sends: burst capacity of the send pacer. Default: 5.
    #[serde(default = "default_sends_burst")]
    pub sends_burst: u32,
    /// G4 rich: steady-state budget per forum peer per minute for the rich
    /// message endpoint (`sendRichMessage` / its edit sibling), sized safely
    /// below Telegram's ~20/min group limit. Default: 18.
    #[serde(default = "default_rich_per_minute")]
    pub rich_per_minute: u32,
    /// G4 rich: burst capacity of the rich bucket. Default: 10.
    #[serde(default = "default_rich_burst")]
    pub rich_burst: u32,
    /// Cross-surface per-chat spacing floor: the minimum elapsed time between
    /// two admissions to the SAME forum peer, in milliseconds, applied across
    /// all four gates (typing, edits, sends, rich) and charged before any
    /// bucket. Telegram states the per-chat rule in per-SECOND terms ("avoid
    /// sending more than one message per second" per chat), which no per-minute
    /// bucket can express; measured refusals separate on this axis and not on
    /// the per-minute one. Cosmetic chrome drops when armed, finals defer, taps
    /// pass through. Default: 1000. **0 disables the floor** and restores the
    /// pre-floor behaviour exactly.
    #[serde(default = "default_spacing_floor_ms")]
    pub spacing_floor_ms: u64,
    /// Spacing of the telemetry summary INFO line (one line per active forum:
    /// admissions, ladder drops per class, finals stats, throttled ms).
    /// Default: 300.
    #[serde(default = "default_summary_log_secs")]
    pub summary_log_secs: u64,
}

impl Default for RateLimiterConfig {
    /// Default-ON: the whole point of #1211 is that the safe regime is the
    /// default regime; opting out is the explicit act.
    fn default() -> Self {
        Self {
            enabled: true,
            typing_min_interval_secs: default_typing_min_interval_secs(),
            typing_burst: default_typing_burst(),
            typing_max_hold_secs: default_typing_max_hold_secs(),
            edits_per_minute: default_edits_per_minute(),
            edit_burst: default_edit_burst(),
            send_min_interval_millis: default_send_min_interval_millis(),
            sends_ceiling_per_minute: default_sends_ceiling_per_minute(),
            sends_burst: default_sends_burst(),
            rich_per_minute: default_rich_per_minute(),
            rich_burst: default_rich_burst(),
            spacing_floor_ms: default_spacing_floor_ms(),
            summary_log_secs: default_summary_log_secs(),
        }
    }
}

impl RateLimiterConfig {
    // The 13 knobs above are the ONLY declaration site for their names and
    // defaults (#635 task 7). These accessors derive the units the governors
    // consume - `Duration`, per-second token rates - and apply the clamps that
    // keep a zero from dividing or a sub-tick interval from spinning, so the
    // governor reads the config instead of mirroring it.

    /// G1 typing: refill spacing (one `sendChatAction` per this much wall
    /// time), floored at 1 s so the refill rate can never divide by zero.
    pub(crate) fn typing_interval(&self) -> Duration {
        Duration::from_secs(self.typing_min_interval_secs.max(1))
    }

    /// G1 typing: burst capacity, floored at 1 (an empty bucket never admits).
    pub(crate) fn typing_burst_cap(&self) -> u32 {
        self.typing_burst.max(1)
    }

    /// G1 typing: longest hold before a refresh is dropped.
    pub(crate) fn typing_max_hold(&self) -> Duration {
        Duration::from_secs(self.typing_max_hold_secs)
    }

    /// G2 edits: refill rate in tokens (edits) per second.
    pub(crate) fn edit_rate_per_sec(&self) -> f64 {
        (self.edits_per_minute.max(1) as f64) / 60.0
    }

    /// G2 edits: burst capacity, floored at 1.
    pub(crate) fn edit_burst_cap(&self) -> u32 {
        self.edit_burst.max(1)
    }

    /// G3 sends: minimum spacing between sends, floored at 50 ms.
    pub(crate) fn send_interval(&self) -> Duration {
        Duration::from_millis(self.send_min_interval_millis.max(50))
    }

    /// G3 sends: per-minute ceiling, floored at 1 (a zero ceiling would make
    /// the minute bucket refuse everything).
    pub(crate) fn send_minute_ceiling(&self) -> u32 {
        self.sends_ceiling_per_minute.max(1)
    }

    /// G3 sends: burst capacity, floored at 1.
    pub(crate) fn send_burst_cap(&self) -> u32 {
        self.sends_burst.max(1)
    }

    /// G4 rich: refill rate in tokens (rich calls) per second.
    pub(crate) fn rich_rate_per_sec(&self) -> f64 {
        (self.rich_per_minute.max(1) as f64) / 60.0
    }

    /// G4 rich: burst capacity, floored at 1.
    pub(crate) fn rich_burst_cap(&self) -> u32 {
        self.rich_burst.max(1)
    }

    /// Cross-surface per-chat spacing floor. `Duration::ZERO` disables it (#676).
    pub(crate) fn spacing_floor(&self) -> Duration {
        Duration::from_millis(self.spacing_floor_ms)
    }

    /// Spacing of the telemetry summary INFO line, floored at 30 s.
    pub(crate) fn summary_log_period(&self) -> Duration {
        Duration::from_secs(self.summary_log_secs.max(30))
    }
}

fn default_typing_min_interval_secs() -> u64 {
    3
}

fn default_typing_burst() -> u32 {
    8
}

fn default_typing_max_hold_secs() -> u64 {
    30
}

fn default_edits_per_minute() -> u32 {
    18
}

fn default_edit_burst() -> u32 {
    10
}

fn default_send_min_interval_millis() -> u64 {
    1000
}

fn default_sends_ceiling_per_minute() -> u32 {
    18
}

fn default_sends_burst() -> u32 {
    5
}

fn default_rich_per_minute() -> u32 {
    18
}

fn default_rich_burst() -> u32 {
    10
}

fn default_spacing_floor_ms() -> u64 {
    1000
}

fn default_summary_log_secs() -> u64 {
    300
}

impl TelegramConfig {
    /// Check if a user ID is a bot owner.
    ///
    /// Uses `bot_owner` if configured, otherwise falls back to the first entry
    /// in `allowed_users`. With BOTH empty the channel is unconfigured and
    /// nobody is an owner, which is what `config::owner::is_owner` implements;
    /// this comment previously claimed the opposite ("everyone is treated as
    /// owner") and that stale claim misled a caller into assuming an open
    /// channel grants ownership.
    pub fn is_owner(&self, user_id: &str) -> bool {
        crate::config::owner::is_owner(&self.allowed_users, &self.bot_owner, user_id)
    }

    /// Whether a message we are NOT going to answer is still worth keeping.
    ///
    /// Passive capture exists so the bot holds context in a chat it belongs
    /// to. It ran for every undirected message regardless of whether the chat
    /// was ever authorised, so a group nobody approved still had its members'
    /// messages and media written to the database and disk (#1043). "Not
    /// addressed to us" and "not ours at all" are different things and only
    /// the first should retain anything.
    ///
    /// A chat qualifies when it has its own `[channels.telegram.groups.<id>]`
    /// entry, which is what the owner adding the bot creates, or when the
    /// sender is someone we already answer anywhere (allowlisted or owner) —
    /// their message is ours to keep even in a chat with no entry yet.
    pub fn retains_history(&self, chat_id: &str, sender_id: &str) -> bool {
        self.groups.contains_key(chat_id)
            || Self::id_in(&self.allowed_users, sender_id)
            || self.is_owner(sender_id)
    }

    /// Whether any list in `list` matches `uid` (ignoring a leading '+').
    /// Is `user_id` already on `chat_id`'s roster?
    ///
    /// Lets the caller skip a registration attempt that would reload config
    /// only to discover the user is already listed (#840).
    pub fn group_has_user(&self, chat_id: &str, user_id: &str) -> bool {
        self.groups
            .get(chat_id)
            .is_some_and(|g| Self::id_in(&g.allowed_users, user_id.trim_start_matches('+')))
    }

    fn id_in(list: &[String], uid: &str) -> bool {
        list.iter().any(|u| u.trim_start_matches('+') == uid)
    }

    /// A global admin (`allowed_users`) or the owner (`bot_owner`). These may
    /// act in any chat, DMs included.
    fn is_admin_or_owner(&self, uid: &str) -> bool {
        Self::id_in(&self.allowed_users, uid) || Self::id_in(&self.bot_owner, uid)
    }

    /// Per-chat access control.
    ///
    /// Tiers:
    /// - `bot_owner` + `allowed_users` (admins): allowed anywhere, DMs included.
    /// - `groups.<chat_id>.open = true`: any member of THAT group is allowed in
    ///   THAT group only; refused in DMs.
    /// - `groups.<chat_id>.allowed_users`: allowed in THAT group only; refused
    ///   in DMs. This closes the "move the bot into a private chat to escape
    ///   group oversight" bypass.
    ///
    /// When neither `allowed_users` nor `bot_owner` is configured the bot is
    /// unconfigured and denies access (secure by default); configuring either
    /// list activates the strict ACL.
    pub fn user_allowed(&self, user_id: &str, chat_id: &str, is_dm: bool) -> bool {
        let uid = user_id.trim_start_matches('+');
        if self.allowed_users.is_empty() && self.bot_owner.is_empty() {
            return false;
        }
        if self.is_admin_or_owner(uid) {
            return true;
        }
        if is_dm {
            return false;
        }
        self.groups
            .get(chat_id)
            .is_some_and(|g| g.open || Self::id_in(&g.allowed_users, uid))
    }

    /// Respond mode for a chat: the group's override if set, else the global.
    pub fn respond_to_for(&self, chat_id: &str) -> RespondTo {
        self.groups
            .get(chat_id)
            .and_then(|g| g.respond_to)
            .unwrap_or(self.respond_to)
    }

    /// Whether quiet mode is on for a chat (#679). Scoped to the GROUP, not to
    /// a topic: the noise problem is the room's scrollback, and every topic in
    /// a forum shares it. An unknown chat — every DM included — is never quiet,
    /// so the default path is unchanged by construction.
    pub fn is_quiet_for(&self, chat_id: &str) -> bool {
        self.groups.get(chat_id).is_some_and(|g| g.quiet)
    }
}

/// Discord channel configuration
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct DiscordConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub token: Option<String>,
    /// Allowlisted Discord user IDs (numeric). Accepts int or string arrays.
    #[serde(default, deserialize_with = "deser_users_compat")]
    pub allowed_users: Vec<String>,
    /// Restrict bot to specific channel IDs. Empty = all channels.
    #[serde(default)]
    pub allowed_channels: Vec<String>,

    /// Role IDs granted access in guilds, in addition to `allowed_users`.
    /// A member carrying ANY of these roles may use the bot (#387).
    #[serde(default)]
    pub allowed_roles: Vec<String>,

    /// Hours before interactive components (select menus, form buttons)
    /// expire; stale clicks answer "expired" instead of firing (#386).
    /// Default 24.
    #[serde(default = "default_component_ttl_hours")]
    pub component_ttl_hours: f64,
    /// When the bot should respond: "all", "dm_only", or "mention" (default)
    #[serde(default)]
    pub respond_to: RespondTo,
    /// Idle session timeout in hours for non-owner sessions.
    #[serde(default)]
    pub session_idle_hours: Option<f64>,
    /// Bot owner user IDs. When unset, defaults to the first entry in
    /// `allowed_users`. Accepts int or string arrays.
    #[serde(default, deserialize_with = "deser_users_compat")]
    pub bot_owner: Vec<String>,
    /// Fold intermediate narration (the text a model writes between tool
    /// calls) into the turn's tool-group bubble as dim subtext lines instead
    /// of posting each as a separate message — one editable "work log" per
    /// turn (agent-disco-style live trace). Default: false.
    #[serde(default)]
    pub trace_narration: bool,
    /// Post answers longer than this many characters as a short teaser in
    /// the channel plus an anchored thread carrying the full body. 0
    /// disables. Discord's own message cap is 2000, so 1800 is a sensible
    /// threshold. Default: 0 (disabled).
    #[serde(default)]
    pub auto_thread_min_chars: usize,
    /// Treat messages starting with `!` as thread requests: strip the `!`,
    /// anchor a thread to the message, and route the whole turn (tool
    /// bubble, trace notes, answer) into it. No-op in DMs (no threads).
    /// Default: false.
    #[serde(default)]
    pub bang_new_thread: bool,
}

impl DiscordConfig {
    /// Check if a user ID is a bot owner. See [`crate::config::owner::is_owner`].
    pub fn is_owner(&self, user_id: &str) -> bool {
        crate::config::owner::is_owner(&self.allowed_users, &self.bot_owner, user_id)
    }
}

/// Slack channel configuration
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct SlackConfig {
    #[serde(default)]
    pub enabled: bool,
    /// Bot token (xoxb-...)
    #[serde(default)]
    pub token: Option<String>,
    /// App-level token for Socket Mode (xapp-...)
    #[serde(default)]
    pub app_token: Option<String>,
    /// Allowlisted Slack user IDs (U12345678). Accepts int or string arrays.
    #[serde(default, deserialize_with = "deser_users_compat")]
    pub allowed_users: Vec<String>,
    /// Restrict bot to specific channel IDs. Empty = all channels.
    #[serde(default)]
    pub allowed_channels: Vec<String>,
    /// When the bot should respond: "all", "dm_only", or "mention" (default)
    #[serde(default)]
    pub respond_to: RespondTo,
    /// Idle session timeout in hours for non-owner sessions.
    #[serde(default)]
    pub session_idle_hours: Option<f64>,
    /// Bot owner user IDs. When unset, defaults to the first entry in
    /// `allowed_users`. Accepts int or string arrays.
    #[serde(default, deserialize_with = "deser_users_compat")]
    pub bot_owner: Vec<String>,
}

impl SlackConfig {
    /// Check if a user ID is a bot owner. See [`crate::config::owner::is_owner`].
    pub fn is_owner(&self, user_id: &str) -> bool {
        crate::config::owner::is_owner(&self.allowed_users, &self.bot_owner, user_id)
    }
}

/// WhatsApp channel configuration
/// Who the WhatsApp bot answers. The paired account's own self-chat and any
/// `bot_owner` (operator) number are ALWAYS allowed regardless of policy.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum WaResponsePolicy {
    /// Legacy/auto: open when `allowed_phones` is empty, otherwise owner +
    /// allow-listed contacts. Preserves the historical behaviour.
    #[default]
    Auto,
    /// Only the paired account's self-chat and `bot_owner` operators.
    OwnerOnly,
    /// Owner/operator plus the contacts in `allowed_phones`.
    Allowlist,
    /// Every incoming DM (a business serving any customer).
    Open,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct WhatsAppConfig {
    #[serde(default)]
    pub enabled: bool,
    /// Allowlisted phone numbers (E.164 format: "+15551234567").
    /// Empty = accept messages from everyone (not recommended for business numbers).
    #[serde(default)]
    pub allowed_phones: Vec<String>,
    /// Idle session timeout in hours for non-owner sessions.
    #[serde(default)]
    pub session_idle_hours: Option<f64>,
    /// Bot owner phone numbers. When unset, defaults to the first entry in
    /// `allowed_phones`. Accepts int or string arrays.
    #[serde(default, deserialize_with = "deser_users_compat")]
    pub bot_owner: Vec<String>,
    /// Who the bot responds to: `auto` (legacy), `owner_only`, `allowlist`, or
    /// `open`. The paired account's self-chat and `bot_owner` are always
    /// allowed. Lets a number paired to serve other people's DMs choose to
    /// answer everyone (`open`) or a fixed contact list (`allowlist`).
    #[serde(default)]
    pub response_policy: WaResponsePolicy,
    /// Outbound send budget (#1407): token-bucket pacing plus a rolling
    /// 24h cap with a FIFO queue. Defaults sit in the sane-automation
    /// band; `0` disables either knob. See [`WaRateLimitConfig`].
    #[serde(default)]
    pub rate_limit: WaRateLimitConfig,
    /// `[channels.whatsapp.broadcast]` - opt-in rails for the newsletter,
    /// status and label surfaces (#1485). Empty allowlist = nobody, on
    /// purpose: an unconfigured install must not be one tool call away from
    /// messaging arbitrary numbers.
    #[serde(default)]
    pub broadcast: WaBroadcastConfig,
    /// Send tool-approval prompts as native-flow interactive buttons (#1411)
    /// instead of plain text. Default false, and deliberately so: this
    /// channel already shipped buttons once (`ButtonsMessage`) and removed
    /// them in 2f15f1d1 because modern clients silently never rendered them.
    /// `NativeFlowMessage` is a different path that may well work, but an
    /// approval prompt that does not render is a safety-critical message the
    /// owner cannot answer, so it is opt-in until a real phone has shown the
    /// card. Test it first with `whatsapp_send` action `send_buttons`.
    #[serde(default)]
    pub interactive_buttons: bool,
    /// Channel-wide disappearing-message TTL in seconds (#1487). Unset or
    /// `0` means messages do not expire, which is the WhatsApp default.
    /// Common values: 86400 (24h), 604800 (7d), 7776000 (90d, the maximum).
    /// A `whatsapp_send` call may override it per message.
    #[serde(default)]
    pub ephemeral_ttl: Option<u32>,
    /// #1525: chats whose recovered history frames are captured into
    /// `channel_messages` (message_type `imported`) instead of waking the
    /// agent. Exact normalized chat id strings (the `Display` of the source
    /// JID, as the live capture stores them), per-chat opt-in; an empty list
    /// means the feature is entirely off. The request fires on connect and
    /// is bounded (10k messages / 90 days) by `channels::whatsapp::history`.
    #[serde(default)]
    pub history_import_chats: Vec<String>,
    /// #1529: WhatsApp newsletter/channel JIDs to poll every 15 minutes and
    /// surface to the owner as one digest message per tick. Per-channel
    /// opt-in; empty = the poller never starts. Posts are never injected as
    /// inbound agent turns (#1542's anti-pattern) — owner-facing summary
    /// plus a stored `newsletter` row in `channel_messages` only.
    #[serde(default)]
    pub newsletters: Vec<String>,
}

impl WhatsAppConfig {
    /// Check if a phone number is a bot owner. See
    /// [`crate::config::owner::is_owner`]. Owners are resolved against
    /// `allowed_phones` (WhatsApp's allow list).
    pub fn is_owner(&self, user_id: &str) -> bool {
        crate::config::owner::is_owner(&self.allowed_phones, &self.bot_owner, user_id)
    }
}

/// `[channels.whatsapp.broadcast]` - rails for the broadcast surfaces (#1485).
///
/// Newsletter posts and status updates are the highest-signal spam pattern
/// Meta watches, and on this channel the phone number IS the bot: there is no
/// token to rotate if it gets banned. So the rails are config, not a
/// convention the caller is trusted to follow.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct WaBroadcastConfig {
    /// Numbers (E.164 or any formatting) that may receive a status update.
    /// EMPTY MEANS NOBODY, which is the opposite of the usual convention and
    /// is deliberate: broadcast has to be switched on by a human.
    pub allowed_targets: Vec<String>,
    /// Minimum seconds between two broadcast sends. `0` or unset falls back
    /// to the 5s default rather than disabling pacing - turning the rail off
    /// is not a knob this offers, because a config typo must not become a
    /// mass-send.
    pub min_delay_seconds: Option<u64>,
}

/// `[channels.whatsapp.rate_limit]` - outbound send budget (#1407).
///
/// Defaults sit in the sane-automation band from the issue (30-60
/// msgs/hr stays under Meta's heuristics; 500+/hr draws blocks):
/// 30/min burst-bucketed pacing plus an 800-per-rolling-24h hard cap.
/// `0` disables either knob. Over-budget sends pace or queue - never
/// drop. Owner-bound messages bypass the budget entirely.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct WaRateLimitConfig {
    /// Token-bucket rate: sustained sends per minute (also the burst
    /// capacity). Over-budget sends sleep for refill, never dropped.
    /// `0` = no per-minute pacing.
    pub messages_per_minute: u32,
    /// Rolling 24h hard cap. On saturation further sends queue (FIFO,
    /// flushed by the drainer as the window slides) and the owner is
    /// alerted exactly once per episode. `0` = no daily cap.
    pub daily_cap: u32,
}

impl Default for WaRateLimitConfig {
    fn default() -> Self {
        Self {
            messages_per_minute: 30,
            daily_cap: 800,
        }
    }
}

/// Trello channel configuration
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct TrelloConfig {
    #[serde(default)]
    pub enabled: bool,
    /// Trello API Token
    #[serde(default)]
    pub token: Option<String>,
    /// Trello API Key (stored as app_token for keys.toml symmetry)
    #[serde(default)]
    pub app_token: Option<String>,
    /// Allowlisted Trello member IDs. Empty = respond to all members.
    #[serde(default, deserialize_with = "deser_users_compat")]
    pub allowed_users: Vec<String>,
    /// Board IDs to monitor for @mentions.
    /// Accepts the old `allowed_channels` key as an alias for migration compatibility.
    #[serde(default, alias = "allowed_channels")]
    pub board_ids: Vec<String>,
    /// Optional polling interval in seconds. Absent or 0 = no polling (tool-only mode).
    #[serde(default)]
    pub poll_interval_secs: Option<u64>,
    /// Idle session timeout in hours for non-owner sessions.
    #[serde(default)]
    pub session_idle_hours: Option<f64>,
    /// Bot owner member IDs. When unset, defaults to the first entry in
    /// `allowed_users`. Accepts int or string arrays.
    #[serde(default, deserialize_with = "deser_users_compat")]
    pub bot_owner: Vec<String>,
}

impl TrelloConfig {
    /// Check if a member ID is a bot owner. See [`crate::config::owner::is_owner`].
    pub fn is_owner(&self, user_id: &str) -> bool {
        crate::config::owner::is_owner(&self.allowed_users, &self.bot_owner, user_id)
    }
}

/// Signal channel configuration (placeholder — not yet implemented)
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct SignalConfig {
    #[serde(default)]
    pub enabled: bool,
    /// Allowlisted phone numbers (E.164 format)
    #[serde(default)]
    pub allowed_phones: Vec<String>,
    /// Idle session timeout in hours.
    #[serde(default)]
    pub session_idle_hours: Option<f64>,
}

/// Google Chat channel configuration (placeholder — not yet implemented)
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct GoogleChatConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub token: Option<String>,
    /// Allowlisted user IDs. Accepts int or string arrays.
    #[serde(default, deserialize_with = "deser_users_compat")]
    pub allowed_users: Vec<String>,
    /// Idle session timeout in hours.
    #[serde(default)]
    pub session_idle_hours: Option<f64>,
}

/// iMessage channel configuration (placeholder — not yet implemented)
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct IMessageConfig {
    #[serde(default)]
    pub enabled: bool,
    /// Allowlisted phone numbers (E.164 format)
    #[serde(default)]
    pub allowed_phones: Vec<String>,
    /// Idle session timeout in hours.
    #[serde(default)]
    pub session_idle_hours: Option<f64>,
}

/// STT mode: API (Groq Whisper) or Local (whisper.cpp)
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum SttMode {
    #[default]
    Api,
    Local,
}

/// TTS mode: API (OpenAI) or Local (Piper)
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum TtsMode {
    #[default]
    Api,
    Local,
}

/// Runtime voice configuration — assembled from providers.stt / providers.tts.
/// NOT serialized to config file.
#[derive(Debug, Clone)]
pub struct VoiceConfig {
    pub stt_enabled: bool,
    pub stt_mode: SttMode,
    pub local_stt_model: String,
    pub stt_base_url: Option<String>,
    pub stt_model: Option<String>,
    pub stt_api_key: Option<String>,
    pub tts_enabled: bool,
    pub tts_mode: TtsMode,
    pub tts_voice: String,
    pub tts_model: String,
    pub tts_base_url: Option<String>,
    pub tts_api_key: Option<String>,
    pub local_tts_voice: String,
    pub stt_provider: Option<ProviderConfig>,
    pub tts_provider: Option<ProviderConfig>,
    pub voicebox_stt_enabled: bool,
    pub voicebox_stt_base_url: String,
    pub voicebox_tts_enabled: bool,
    pub voicebox_tts_base_url: String,
    pub voicebox_tts_profile_id: String,
    pub voicebox_tts_engine: String,
    /// User-defined STT fallback order. Empty means "use the default
    /// priority: voicebox → openai-compatible → groq → local". When the
    /// active provider fails (5xx, liveness probe error, unreachable),
    /// the dispatcher walks this list in order and tries each one that
    /// has the credentials/config it needs. Mirrors the
    /// completion-side `fallback_providers` chain so the user can
    /// codify "if my local voicebox is down, try Groq, then OpenAI".
    /// Values: `"voicebox"`, `"openai_compatible"`, `"groq"`, `"local"`.
    pub stt_fallback_chain: Vec<String>,
    /// User-defined TTS fallback order. Empty means "use the default
    /// priority: voicebox → openai-compatible → openai → local". Same
    /// semantics as `stt_fallback_chain` but for synthesis.
    /// Values: `"voicebox"`, `"openai_compatible"`, `"openai"`, `"local"`.
    pub tts_fallback_chain: Vec<String>,
}

fn default_local_stt_model() -> String {
    "local-tiny".to_string()
}
fn default_tts_voice() -> String {
    "echo".to_string()
}
fn default_tts_model() -> String {
    "gpt-4o-mini-tts".to_string()
}
fn default_local_tts_voice() -> String {
    "ryan".to_string()
}

impl Default for VoiceConfig {
    fn default() -> Self {
        Self {
            stt_enabled: false,
            stt_mode: SttMode::default(),
            local_stt_model: default_local_stt_model(),
            stt_base_url: None,
            stt_model: None,
            stt_api_key: None,
            tts_enabled: false,
            tts_mode: TtsMode::default(),
            tts_voice: default_tts_voice(),
            tts_model: default_tts_model(),
            tts_base_url: None,
            tts_api_key: None,
            local_tts_voice: default_local_tts_voice(),
            stt_provider: None,
            tts_provider: None,
            voicebox_stt_enabled: false,
            voicebox_stt_base_url: default_voicebox_url(),
            voicebox_tts_enabled: false,
            voicebox_tts_base_url: default_voicebox_url(),
            voicebox_tts_profile_id: String::new(),
            voicebox_tts_engine: String::new(),
            stt_fallback_chain: Vec::new(),
            tts_fallback_chain: Vec::new(),
        }
    }
}

/// Image generation and vision configuration
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ImageConfig {
    #[serde(default)]
    pub generation: ImageGenerationConfig,
    #[serde(default)]
    pub vision: ImageVisionConfig,
}

/// Image generation configuration
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ImageGenerationConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "default_image_model")]
    pub model: String,
    /// Loaded from keys.toml at runtime, never serialized to config.toml
    #[serde(skip, default)]
    pub api_key: Option<String>,
}

impl Default for ImageGenerationConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            model: default_image_model(),
            api_key: None,
        }
    }
}

/// Image vision configuration
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ImageVisionConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "default_image_model")]
    pub model: String,
    /// Loaded from keys.toml at runtime, never serialized to config.toml
    #[serde(skip, default)]
    pub api_key: Option<String>,
}

impl Default for ImageVisionConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            model: default_image_model(),
            api_key: None,
        }
    }
}

pub fn default_image_model() -> String {
    "gemini-3.1-flash-image-preview".to_string()
}

/// One home for the maintenance sweep's retention windows (#844).
///
/// Resolved by the [`AgentConfig`] accessors, which fold in the deprecated
/// flat keys so an existing config keeps its exact behaviour.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
pub struct RetentionConfig {
    /// Fallback applied to the ROW prunes that name no key of their own.
    ///
    /// `0` (the default) means "no fallback": every row prune keeps its own
    /// historical default (subagent 7, messages 0, ledger 0, usage ledger 0),
    /// which is exactly what an untouched config already did. A positive value
    /// replaces those defaults for each row prune the operator did not name
    /// explicitly.
    ///
    /// Never applied to [`Self::tool_output_files`] — that purge runs at
    /// startup and deletes files rather than rows — nor to
    /// [`Self::feedback_ledger_success`], which refines a window that already
    /// has its own fallback. It IS applied to [`Self::context_store_archived`]
    /// (#1193), exactly as it is to the row prunes: that key's own default of
    /// `0` is what keeps an untouched config at keep-forever, and an operator
    /// who set a generic window gets the same bound on archived context stores.
    #[serde(default)]
    pub default_days: u32,

    /// Days a spawned sub-agent's session is kept (historical default: 7).
    ///
    /// Every `spawn_agent` creates a session of its own and nothing revisits
    /// them, so they accumulate with their messages, tool rows and plan files
    /// (#931). `0` keeps them forever.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subagent_sessions: Option<u32>,

    /// Days of historical session messages retained (#278).
    /// Historical default: `0` — retain forever, so upgrading never deletes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub messages: Option<u32>,

    /// Days of `feedback_ledger` rows retained (#836).
    ///
    /// The ledger is append-only by design — every tool outcome, provider error
    /// and compaction writes a row — and `tool_%` is 90 % of it, so no index
    /// makes those scans selective; only retention bounds them.
    /// Historical default: `0` — retain forever.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub feedback_ledger: Option<u32>,

    /// Days a `feedback_ledger` `event_type = 'tool_success'` row is retained
    /// (#1077), INDEPENDENT of the uniform [`Self::feedback_ledger`] window.
    ///
    /// `tool_success` is 87 % of the ledger, and it is the row that says
    /// "nothing happened": the RSI loop reads failures, corrections and provider
    /// errors, and computes success RATES from those. So this key bounds only
    /// the rows nothing reads past a short horizon, and leaves every other
    /// event type on the uniform window.
    ///
    /// Unset or `0` means **disabled** — the uniform window still applies and
    /// the prune leg does nothing, so an upgrade changes no retention at all.
    /// Deliberately not cascaded from [`Self::default_days`]: this is a narrower
    /// refinement of a window that already has its own fallback, and inheriting
    /// `default_days` here would silently shorten success history for an
    /// operator who only meant to set the generic fallback.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub feedback_ledger_success: Option<u32>,

    /// Days of `usage_ledger` rows retained (#1076).
    ///
    /// The ledger is the cost source of truth, so this is opt-in and the
    /// historical default is `0` — retain forever. Nothing pruned it before
    /// this key existed, which is why a live profile carried 90-day-old rows
    /// the other tables had already dropped.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage_ledger: Option<u32>,

    /// Days throwaway FILES survive the startup purge (#345): the profile's
    /// `tmp/` tree and the tool-output spill dir.
    ///
    /// Deliberately outside the [`Self::default_days`] cascade — a different
    /// trigger (startup, not the sweep) and a different unit (files, not rows).
    /// Historical default: `7`; `0` disables the purge.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_output_files: Option<u32>,

    /// Days a FINISHED detached command's status file and captured streams are
    /// kept (#849).
    ///
    /// Separate from [`Self::tool_output_files`] because the two populations
    /// have different readers. A sub-agent's record backs revived routing
    /// ([`crate::brain::agent::service::work_status::WorkStatus::find_agent_by_session`])
    /// and is a rounding error in count; a finished command's record is read at
    /// most once, by the boot pass that finalizes it (#848), and nothing reads
    /// it again. The population is what makes this worth a key of its own: a
    /// host spawning ~4,900 commands/day held **30,112** status files and
    /// **58,455** captures on a 7-day window, of which **51.3 %** and **50.0 %**
    /// were already older than 2 days (measured 2026-11-16).
    ///
    /// `0` keeps finished commands forever.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command_runs: Option<u32>,

    /// Days an inbound channel attachment FILE is kept (#1196).
    ///
    /// Every file sent or forwarded in a chat channel is written to
    /// `<home>/channel_attachments/<platform>/` (`crate::channels::persist_channel_attachment`)
    /// and nothing ever deleted one: measured on the `ops` profile at 3a4b4999,
    /// **47 MB / 328 files**, the oldest **133 days** old. This is the one
    /// retention surface where a window buys real disk back — the bytes live on
    /// the filesystem, not in the database, so the sweeps that bound the
    /// metadata-heavy stores do nothing for it.
    ///
    /// Age is each file's own **mtime**, never its name: the store is keyed by a
    /// unix-millisecond prefix plus a sanitized sender filename, and a Telegram
    /// file id carries no date at all.
    ///
    /// `0` (the default) keeps them forever, so an upgrade deletes nothing —
    /// the same contract every sibling window keeps.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub channel_attachments: Option<u32>,

    /// Days an ARCHIVED session's `session_context` store survives (#1193).
    ///
    /// `session_context` writes one JSON store per session
    /// (`<home>/agents/session/context_<uuid>.json`) and nothing deleted one:
    /// measured on `ops` at `3a4b4999`, 83 files / 466,906 B, of which 20
    /// belonged to sessions that could never read them again.
    ///
    /// This window governs only the ARCHIVED arm. An orphaned store — one whose
    /// session id has no `sessions` row at all — needs no window and is deleted
    /// unconditionally: the store path is derived from the session id, so
    /// nothing can ever address it again. A LIVE session's store is never
    /// touched, whatever this says.
    ///
    /// The archived arm cannot be eager for a reason the product states: an
    /// archived session can be restored (`SessionService::unarchive_session`),
    /// and its store must survive that. So `archived_at` is one clock and this
    /// window is the second — the same two-clock shape as the detached-status
    /// legs (`1f` / `1b`).
    ///
    /// Historical default: `0` — keep archived stores forever, so an upgrade
    /// deletes nothing that is not already unreachable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_store_archived: Option<u32>,
}

/// Per-run cgroup scoping for detached jobs (#776).
///
/// Every detached bash job used to land in the daemon's own cgroup, sharing its
/// `MemoryMax`, `MemoryHigh` and `TasksMax` with every other lane — so the
/// cgroup-local OOM killer had the daemon itself in its candidate set. With
/// this section enabled each run gets a transient scope of its own, inside a
/// slice whose cap bounds their sum, and a run that exceeds its budget dies
/// alone.
///
/// ```toml
/// [agent.background]
/// scope             = true   # the kill switch
/// scope_memory_max  = "1G"   # per run
/// scope_swap_max    = "0"    # a run that swaps outlived its budget
/// scope_tasks_max   = 16     # per run, not per host
/// slice_memory_max  = "2G"   # the pool: bounds the SUM of live runs
/// priority          = "idle"   # how hard a run fights for CPU/IO
/// ```
///
/// **Sizing is a pair, not a list.** `scope_memory_max` caps ONE run;
/// `slice_memory_max` caps ALL of them together, and the per-run caps are
/// entitlements rather than reservations — N lanes at 1G each can still exhaust
/// the host without the pool. Keep the pool at or below what the host can spare
/// beside the daemon's own cap, and never below `scope_memory_max`, or a single
/// run cannot start.
///
/// Sizes accept `1G`, `512M`, `1.5G`, a plain byte count, `infinity`, or an
/// empty string for "no cap". Percentages are refused: a percentage resolves
/// against whatever cgroup the scope lands in, so the cap would move with the
/// pool — a budget that silently rescales is not a bound.
///
/// **`priority` is the third lever, and the only one that costs nothing to
/// hold.** Memory and task caps bound a run's worst case; priority decides who
/// wins while the host is busy. Accepted values are `interactive`,
/// `background`, `idle`, and `none` (or an empty string) to leave the process
/// default untouched. Only `CPUWeight` can ride on the `systemd-run` argv:
/// `--scope` refuses `-p Nice=19` outright with "Unknown assignment", and the
/// io controller is not delegated to user slices, so `nice` and the io class
/// are installed by a `pre_exec` hook on the child itself. See
/// [`crate::utils::scope::PriorityClass`].
///
/// Every field carries a `#[serde(default = "…")]`, and [`Default`] is written
/// by hand to the same values. That pairing is what stops a partial section
/// zeroing the fields it does not mention: without the per-field defaults,
/// `[agent.background]\nscope = false` would deserialise `scope_tasks_max` as
/// `0`, and a run with a zero task budget cannot start at all.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BackgroundConfig {
    /// Master switch for per-run cgroup scoping.
    ///
    /// `false` returns every spawn to a bare, unwrapped command — the one-line
    /// revert, because the blast radius of a broken wrapper is every detached
    /// job on the host at once.
    #[serde(default = "default_background_scope")]
    pub scope: bool,

    /// `MemoryMax` for ONE detached run.
    #[serde(default = "default_scope_memory_max")]
    pub scope_memory_max: String,

    /// `MemorySwapMax` for ONE detached run. `"0"` forbids swap.
    #[serde(default = "default_scope_swap_max")]
    pub scope_swap_max: String,

    /// `TasksMax` for ONE detached run, so a fork bomb stays its own problem.
    #[serde(default = "default_scope_tasks_max")]
    pub scope_tasks_max: u64,

    /// `MemoryMax` for the SLICE every scope is placed in — the pool that
    /// bounds the sum of all live runs.
    #[serde(default = "default_slice_memory_max")]
    pub slice_memory_max: String,

    /// How hard a detached run fights for CPU and block IO.
    ///
    /// `"idle"` (the default) is nice 19 with the idle io class: a detached job
    /// yields to everything, which is what "background" is supposed to mean.
    /// `"background"` is the gentler middle — nice 10, `CPUWeight=50`, still
    /// fully scheduled but behind the daemon that spawned it — for work someone
    /// is waiting on. `"none"` opts out and leaves the process default alone, so
    /// the key can be reverted on its own without disabling the scope wrapper.
    #[serde(default = "default_background_priority")]
    pub priority: String,
}

impl Default for BackgroundConfig {
    fn default() -> Self {
        Self {
            scope: default_background_scope(),
            scope_memory_max: default_scope_memory_max(),
            scope_swap_max: default_scope_swap_max(),
            scope_tasks_max: default_scope_tasks_max(),
            slice_memory_max: default_slice_memory_max(),
            priority: default_background_priority(),
        }
    }
}

fn default_background_scope() -> bool {
    true
}

fn default_scope_memory_max() -> String {
    "1G".to_string()
}

fn default_scope_swap_max() -> String {
    "0".to_string()
}

fn default_scope_tasks_max() -> u64 {
    16
}

fn default_slice_memory_max() -> String {
    "2G".to_string()
}

fn default_background_priority() -> String {
    "idle".to_string()
}

fn default_maintenance_priority() -> String {
    "idle".to_string()
}

/// How hard the maintenance sweep fights for CPU and block IO.
///
/// The sweep prunes rows, vacuums and purges files on a timer, so nothing waits
/// for it: `"idle"` (the default) is the honest setting. It is a section of its
/// own rather than a key under `[agent.background]` because the sweep is not a
/// detached job — it runs inside the daemon process, so it cannot use the scope
/// wrapper and takes its priority from a thread-level path instead.
///
/// ```toml
/// [agent.maintenance]
/// priority = "idle"   # interactive | background | idle | none
/// ```
///
/// The accepted values are the same four as `[agent.background].priority`, and
/// the two keys are independent on purpose: a run that should stay snappy may
/// still leave the sweep at `idle`, and an operator debugging a slow sweep may
/// lift it to `interactive` without loosening the cap on background jobs.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MaintenanceConfig {
    /// `interactive`, `background`, `idle`, or `none` to leave it alone.
    ///
    /// An unrecognised value warns once and falls back to `idle`: a typo must
    /// not silently hand the sweep full interactive priority.
    #[serde(default = "default_maintenance_priority")]
    pub priority: String,
}

impl Default for MaintenanceConfig {
    fn default() -> Self {
        Self {
            priority: default_maintenance_priority(),
        }
    }
}

impl BackgroundConfig {
    /// Resolved class for a detached run — see [`Self::priority`].
    ///
    /// Lives on the SECTION, not on [`AgentConfig`], because the scope layer
    /// receives a `&BackgroundConfig` and has no path back to the whole config.
    pub fn priority_class(&self) -> PriorityClass {
        static WARNED: std::sync::Once = std::sync::Once::new();
        resolve_priority(&self.priority, PriorityClass::Idle, &WARNED)
    }
}

impl MaintenanceConfig {
    /// Resolved class for the sweep — see [`Self::priority`].
    pub fn priority_class(&self) -> PriorityClass {
        static WARNED: std::sync::Once = std::sync::Once::new();
        resolve_priority(&self.priority, PriorityClass::Idle, &WARNED)
    }
}

impl AgentConfig {
    /// Resolved priority for detached background jobs.
    pub fn background_priority(&self) -> PriorityClass {
        self.background.priority_class()
    }

    /// Resolved priority for the maintenance sweep.
    pub fn maintenance_priority(&self) -> PriorityClass {
        self.maintenance.priority_class()
    }
}

/// Resolve one `priority` value, warning ONCE per section for a bad value.
///
/// `""` and `"none"` are the explicit opt-out: they return
/// [`PriorityClass::Interactive`], which every applier treats as "leave the
/// process default alone". An unrecognised value falls back to the section's
/// `fallback` instead of to interactive, because a typo must not silently
/// restore full priority — the point of the key is that background work yields.
fn resolve_priority(
    raw: &str,
    fallback: PriorityClass,
    warned: &'static std::sync::Once,
) -> PriorityClass {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("none") {
        return PriorityClass::Interactive;
    }
    match PriorityClass::parse(trimmed) {
        Some(class) => class,
        None => {
            warned.call_once(|| {
                tracing::warn!(
                    "unrecognised priority {:?} (want interactive, background, idle or none); \
                     using {fallback}",
                    trimmed
                );
            });
            fallback
        }
    }
}

impl RetentionConfig {
    /// Historical default for [`Self::subagent_sessions`].
    pub const DEFAULT_SUBAGENT_SESSIONS_DAYS: u32 = 7;
    /// Historical default for [`Self::messages`].
    pub const DEFAULT_MESSAGES_DAYS: u32 = 0;
    /// Historical default for [`Self::feedback_ledger`].
    pub const DEFAULT_FEEDBACK_LEDGER_DAYS: u32 = 0;
    /// Historical default for [`Self::feedback_ledger_success`] (#1077):
    /// `0` = disabled, so the uniform window alone applies and an upgrade
    /// changes nothing.
    pub const DEFAULT_FEEDBACK_LEDGER_SUCCESS_DAYS: u32 = 0;
    /// Historical default for [`Self::usage_ledger`] (#1076): `0` = retain
    /// forever, so an upgrade never deletes cost history.
    pub const DEFAULT_USAGE_LEDGER_DAYS: u32 = 0;
    /// Historical default for [`Self::tool_output_files`].
    pub const DEFAULT_TOOL_OUTPUT_FILES_DAYS: u32 = 7;
    /// Historical default for [`Self::command_runs`].
    pub const DEFAULT_COMMAND_RUNS_DAYS: u32 = 2;
    /// Historical default for [`Self::channel_attachments`] (#1196): `0` =
    /// keep forever, so an upgrade never deletes a user's files.
    ///
    /// This one is the constraint the whole leg is built around. Nothing ever
    /// pruned `channel_attachments/` before this key existed, so any non-zero
    /// default would delete files on the first sweep after an upgrade — a
    /// silent data loss with no way to restore what was removed.
    pub const DEFAULT_CHANNEL_ATTACHMENTS_DAYS: u32 = 0;
    /// Historical default for [`Self::context_store_archived`] (#1193): `0` =
    /// keep archived stores forever, so an upgrade deletes nothing.
    pub const DEFAULT_CONTEXT_STORE_ARCHIVED_DAYS: u32 = 0;

    /// Resolve one ROW prune: the specific key, then the deprecated flat key,
    /// then `default_days` (only when non-zero), then the historical default.
    ///
    /// Specific beats generic on both sides of the split, so a legacy key
    /// already on disk is never silently overridden by a later
    /// `default_days = N`.
    fn resolve_row(&self, specific: Option<u32>, legacy: Option<u32>, historical: u32) -> u32 {
        specific
            .or(legacy)
            .or((self.default_days > 0).then_some(self.default_days))
            .unwrap_or(historical)
    }

    /// Resolve the FILE purge: the specific key, then the deprecated flat key,
    /// then the historical default. `default_days` is never consulted.
    fn resolve_files(&self, specific: Option<u32>, legacy: Option<u32>) -> u32 {
        specific
            .or(legacy)
            .unwrap_or(Self::DEFAULT_TOOL_OUTPUT_FILES_DAYS)
    }

    /// Resolve the finished-COMMAND file retention (#849): the specific key,
    /// then the historical default.
    ///
    /// `default_days` is never consulted, for the same reason
    /// [`Self::resolve_files`] ignores it: a different trigger and a different
    /// unit. There is deliberately no legacy flat key — this surface is new, so
    /// any value on disk came from this key and nothing else can shadow it.
    fn resolve_command_files(&self, specific: Option<u32>) -> u32 {
        specific.unwrap_or(Self::DEFAULT_COMMAND_RUNS_DAYS)
    }
}

/// Agent behaviour configuration
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentConfig {
    /// Approval policy: "ask", "auto-session", "auto-always"
    #[serde(default = "default_approval_policy")]
    pub approval_policy: String,

    /// Maximum concurrent tool calls
    #[serde(default = "default_max_concurrent")]
    pub max_concurrent: u32,

    /// Maximum number of LIVE sub-agents one parent session may have at once
    /// (#1084). A spawn beyond this is refused at admission with the count and
    /// the remedy, before a session, worktree or task is created.
    ///
    /// This is NOT `max_concurrent`: that bounds parallel tool calls inside a
    /// single assistant response, while this bounds how many child agents can
    /// be alive at all. Only `Running | AwaitingInput` children count — a
    /// `Completed`, `Failed` or `Cancelled` child frees its slot the moment it
    /// lands in a terminal state, so a parent that collects its results is
    /// never blocked by history.
    ///
    /// Default: 8. The incident this closes (#1084) was a lane that spawned 13
    /// children for 7 jobs because nothing counted.
    #[serde(default = "default_max_live_subagents")]
    pub max_live_subagents: u32,

    /// Context window limit in tokens (default: 200000)
    #[serde(default = "default_context_limit")]
    pub context_limit: u32,

    /// Max output tokens for API calls (default: 65536)
    #[serde(default = "default_max_tokens")]
    pub max_tokens: u32,

    /// Share of the context window the RETAINED set (active skill bodies plus
    /// the auxiliary documents they carry) may occupy after a compaction
    /// (default: 0.15 — 15 %, i.e. 30 000 tokens of a 200 000-token window).
    ///
    /// Enforced once per compaction, unconditionally: the ACTIVE set IS the
    /// system prompt, so it is only ever changed at the one instant the prompt
    /// is rewritten anyway. Between compactions the set is frozen and the
    /// prompt is byte-identical turn to turn, which is what keeps the
    /// provider's prefix cache warm (#1106). `0` is not a valid value — it
    /// would strip every body at every compaction — so it falls back to the
    /// default; see `skills::retained_set_budget_tokens`.
    #[serde(default = "default_injection_budget_ratio")]
    pub injection_budget_ratio: f64,

    /// Default provider for spawned sub-agents (e.g., "openrouter", "anthropic", "custom:lmstudio").
    /// If unset, sub-agents inherit the parent session's active provider.
    #[serde(default)]
    pub subagent_provider: Option<String>,

    /// Default model for spawned sub-agents (e.g., "claude-sonnet-4-6").
    /// Only used when subagent_provider is set.
    #[serde(default)]
    pub subagent_model: Option<String>,

    /// Seconds a child may go without producing new output before the
    /// watchdog tells its parent (#1056). `0` disables the watchdog entirely.
    ///
    /// A child that FINISHES always wakes its parent; the hole this closes is
    /// the child that never finishes — no completion is ever generated, and the
    /// parent's turn is long gone by the time anyone notices. Nothing is
    /// terminated: the watchdog's only verb is *tell*.
    ///
    /// Measured against a COARSE clock: a sub-agent's output only moves at a
    /// round boundary, so a child inside one long provider call or one 20-minute
    /// build reads as quiet while healthy. The wrong side of that signal costs
    /// one message and no action.
    ///
    /// Default: 600 (ten minutes).
    #[serde(default = "default_child_silence_secs")]
    pub child_silence_secs: u64,
    /// Seconds between REPEATED notices for a child that stays quiet (#1056).
    /// `0` means one notice only, never a repeat.
    ///
    /// The owner asked for nudges *"like every 10 mins"*, read literally: the
    /// first notice lands at `child_silence_secs` and every repeat at this
    /// cadence. This is the one knob for backing off.
    ///
    /// Default: 600 (ten minutes).
    #[serde(default = "default_child_repeat_secs")]
    pub child_repeat_secs: u64,
    /// Seconds a DETACHED COMMAND run may run before its session is told
    /// (#1056). `0` disables the notice.
    ///
    /// This replaces the old hard ceiling: no timer kills a run any more. At
    /// the deadline the session receives the run id, elapsed time, capture
    /// paths, output tail, pgid and the exact `kill -TERM -- -<pgid>` to use —
    /// stopping a run stays a decision made by the agent or the operator.
    ///
    /// Default: 3600 (one hour) — longer than any build, test run or CI wait
    /// this harness drives, so a healthy long run is not reported.
    #[serde(default = "default_run_notice_secs")]
    pub run_notice_secs: u64,

    /// Per-stream cap, in bytes, on a detached run's captured output (#692).
    /// Past it the stream is still drained — a stopped reader blocks the child
    /// on a full pipe — but no longer written, and the excess is reported as a
    /// truncation rather than dropped silently.
    #[serde(default = "default_run_output_cap_bytes")]
    pub run_output_cap_bytes: u64,

    /// Provider to use while a plan is being drafted, between `/plan` and
    /// approval (#792). Unset means planning runs on whatever the session is
    /// already using, which is the default and a true no-op.
    #[serde(default)]
    pub plan_provider: Option<String>,

    /// Model to use while a plan is being drafted. With `plan_provider` set,
    /// unset means that provider's default; on its own it swaps the model and
    /// keeps the current provider.
    #[serde(default)]
    pub plan_model: Option<String>,

    /// Provider to use while an approved plan executes, from approval until
    /// the plan is 100% complete (#793). Unset means execution runs on
    /// whatever the session is already using.
    #[serde(default)]
    pub execute_provider: Option<String>,

    /// Model to use while an approved plan executes. With `execute_provider`
    /// set, unset means that provider's default; on its own it swaps the model
    /// and keeps the current provider.
    #[serde(default)]
    pub execute_model: Option<String>,

    /// Route plan-task `start` through isolated execution (#908 option A):
    /// each started task runs in a freshly spawned child session that gets
    /// ONLY the task brief plus the parent's plan file threaded via
    /// `plan_session_override`. Default FALSE since Aug 26: inline execution
    /// is the default; the Aug 24-25 auto-isolation window showed per-item
    /// subagents demand operational maturity (conflict-free scopes, verdict
    /// discipline) before being safe as a silent default. Opt in per call
    /// (`isolated: true`) or here for genuine Ralph fan-out. An explicit
    /// `isolated` on plan start overrides this flag either way.
    #[serde(default = "default_plan_isolated_execution")]
    pub plan_isolated_execution: bool,
    /// Auto-start the next plan task when `complete` succeeds (#1195).
    /// Default FALSE: `complete` is a pure state transition - it marks the
    /// task done and reports the next eligible row as a hint, but never
    /// starts anything. Set true to restore the legacy cascade where
    /// completing a task immediately marks+surfaces the next one. Only
    /// an explicit `plan start` launches an isolated worker either way;
    /// this flag governs whether that launch may happen implicitly.
    #[serde(default = "default_plan_auto_start")]
    pub plan_auto_start: bool,

    /// Gate plan approval on an explicit human signal (#20). Default TRUE:
    /// `approval_policy = "auto-always"` does NOT satisfy the plan approval
    /// gate — plans stay Editing until the user Approves (plan-card button,
    /// `/execute`, reaction consent) or the agent approves under a
    /// user-granted in-session autonomy (`plan grant_autonomy`). Set FALSE
    /// only if you deliberately want the legacy auto-activation, where
    /// yolo / cron / run / a2a sessions go Active with no human approve.
    #[serde(default = "default_plan_require_approval")]
    pub plan_require_approval: bool,

    /// Whether isolated plan-task workers may themselves spawn sub-agents or
    /// background tasks (#1195). Default false: a plan worker executes one
    /// item solo - nested spawns orphan grandchildren and race the parent's
    /// disk verdict.
    #[serde(default)]
    pub plan_worker_allow_nested: bool,

    /// #1195 drift guard: when false (default), isolated plan workers are
    /// spawned READ-ONLY (#1173 grant) - they verify and report; mutations
    /// stay with the parent session. Set true only for write-isolation runs.
    #[serde(default)]
    pub plan_worker_allow_write: bool,

    /// How long a whole-plan delegation may go QUIET before the plan's owner
    /// may reclaim it (#1182). Measured from the delegate's last successful
    /// `start`/`complete` heartbeat, not from the spawn, so a working child is
    /// never reclaimed out from under itself.
    ///
    /// Default 900s (15 min). The window is a judgement call: too short
    /// reclaims a child that is thinking, too long wedges the plan behind a
    /// child that died. `0` disables reclaim entirely (the owner stays locked
    /// out until the delegate finishes or the plan is discarded).
    #[serde(default = "default_plan_delegation_stale_secs")]
    pub plan_delegation_stale_secs: u64,

    /// Register the `run_code` tool (#1127): one Python program that chains our
    /// READ-ONLY tools as ordinary functions, so a dependent chain
    /// (`grep` → `read` → `grep`) costs one provider round-trip instead of N.
    ///
    /// Default FALSE, and when false the tool is **not registered at all** —
    /// an advertised-but-dead tool is a phantom-call magnet, and the model
    /// would burn a turn discovering it cannot run.
    ///
    /// Enabling it requires a `monty` sandbox worker: set `OPENCRABS_MONTY_BIN`
    /// or put `monty` on `PATH`. Without one the tool reports itself disabled
    /// with the exact remedy; it never falls back to an in-process interpreter,
    /// because a sandbox crash must not take the daemon with it.
    #[serde(default = "default_codemode_enabled")]
    pub codemode_enabled: bool,

    /// Wall-clock budget, in seconds, for one `run_code` program (#1127).
    ///
    /// Default 60, hard max 300 (`0` resolves to the default). The sandbox is
    /// killed at the deadline and the daemon survives — a `while True: pass`
    /// program costs this many seconds and nothing else.
    #[serde(default = "default_codemode_timeout_secs")]
    pub codemode_timeout_secs: u64,

    /// Auto-install new releases on startup without prompting (default: true).
    /// When false, the user is shown an update prompt dialog instead.
    #[serde(default = "default_auto_update")]
    pub auto_update: bool,

    /// Allow an auto-update / `/evolve` binary swap while running as root
    /// (default: true). Kept true so an existing root daemon keeps updating and
    /// a forgotten flag never silently breaks updates (OC-03). A
    /// security-conscious operator can set this false to refuse root swaps; the
    /// TUI then explains what to do. The checksum verification (SHA256SUMS) is
    /// the real integrity gate and applies regardless of this flag.
    #[serde(default = "default_evolve_allow_root")]
    pub evolve_allow_root: bool,

    /// Deprecated flat key — use `[agent.retention].subagent_sessions` (#844).
    ///
    /// Kept on the wire under its original name so an existing config keeps
    /// its exact behaviour; [`AgentConfig::subagent_session_ttl_days`] resolves
    /// the cascade. New configs should use the section.
    #[serde(
        default,
        rename = "subagent_session_ttl_days",
        skip_serializing_if = "Option::is_none"
    )]
    pub legacy_subagent_session_ttl_days: Option<u32>,

    /// Deprecated flat key — use `[agent.retention].messages` (#844).
    #[serde(
        default,
        rename = "message_retention_days",
        skip_serializing_if = "Option::is_none"
    )]
    pub legacy_message_retention_days: Option<u32>,

    /// Deprecated flat key — use `[agent.retention].feedback_ledger` (#844).
    #[serde(
        default,
        rename = "feedback_ledger_retention_days",
        skip_serializing_if = "Option::is_none"
    )]
    pub legacy_feedback_ledger_retention_days: Option<u32>,

    /// Deprecated flat key — use `[agent.retention].tool_output_files` (#844).
    #[serde(
        default,
        rename = "tool_output_retention_days",
        skip_serializing_if = "Option::is_none"
    )]
    pub legacy_tool_output_retention_days: Option<u32>,

    /// Retention windows for the maintenance sweep (#844).
    ///
    /// These four operator-tunable switches used to sit flat in `[agent]` among
    /// 44 unrelated fields, where the value that caused a one-day retention
    /// outage (#838) was one of them. They now have one home:
    ///
    /// ```toml
    /// [agent.retention]
    /// default_days      = 0   # fallback for the ROW prunes
    /// subagent_sessions = 7
    /// # messages and feedback_ledger inherit default_days
    /// ```
    ///
    /// The four deprecated flat keys above are still honoured, so upgrading
    /// changes nothing. Resolution is per key, in this order: the specific
    /// `[agent.retention]` key, then the legacy flat key, then `default_days`
    /// (only when non-zero), then the historical default.
    ///
    /// `default_days` is deliberately a fallback and not a replacement: the
    /// defaults differ (7 / 0 / 0), so one merged value would start pruning
    /// messages for a profile sitting at `subagent = 7, messages = 0`.
    /// `tool_output_files` never inherits it either — that purge runs at
    /// startup and deletes FILES, not rows.
    #[serde(default)]
    pub retention: RetentionConfig,

    /// Per-run cgroup scoping for detached jobs (#776) — see
    /// [`BackgroundConfig`] for the sizing rules and the kill switch.
    #[serde(default)]
    pub background: BackgroundConfig,

    /// Priority of the maintenance sweep — see [`MaintenanceConfig`].
    #[serde(default)]
    pub maintenance: MaintenanceConfig,

    /// Override provider for autonomous RSI self-improvement cycles (e.g. "zhipu", "minimax").
    /// RSI runs on its own provider chain so it never competes with chat or sub-agents for quota.
    /// When set, RSI jobs use this provider instead of the session's active one.
    #[serde(default)]
    pub self_improvement_provider: Option<String>,

    /// Master switch for the RSI autonomous engine (hourly self-improvement
    /// cycles with auto-approved tools). `None` (key absent) resolves by run
    /// mode: ON for the interactive TUI, OFF for headless daemons, because an
    /// unattended daemon burning provider quota and appending to brain files
    /// every hour is a bug, not a feature (#1063). Explicit `true`/`false`
    /// always wins, so a daemon operator who wants RSI opts in knowingly:
    /// ```toml
    /// [agent]
    /// rsi_enabled = true
    /// ```
    /// Re-checked every cycle from the live config mirror, so flipping it
    /// takes effect on the next cycle without a restart.
    #[serde(default)]
    pub rsi_enabled: Option<bool>,

    /// Override model for RSI self-improvement cycles. Only used when self_improvement_provider is set.
    /// Prefer cheap, fast models for autonomous analysis — results are deterministic.
    #[serde(default)]
    pub self_improvement_model: Option<String>,

    /// Ordered chain of provider names used for LIVE evaluations (the offline
    /// eval harness ignores this). Each name must match a configured provider;
    /// each judge uses that provider's own `default_model`. The chain serves as
    /// both a judge panel (independent verdicts, majority vote) and a resilience
    /// chain (a failing provider falls through to the next). Empty = live evals
    /// off. Example: `eval_providers = ["anthropic", "openrouter", "zhipu"]`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub eval_providers: Vec<String>,

    /// Default provider for main chat sessions. When set, new sessions use this
    /// provider instead of inheriting from the most recent session or falling back
    /// to the config priority list. When changed at runtime, existing sessions
    /// pick up the new default on next resume (via sync_provider_for_session).
    ///
    /// Example in config.toml:
    /// ```toml
    /// [agent]
    /// default_provider = "xiaomi"
    /// default_model = "mimo-v2.5-pro"
    /// ```
    #[serde(default)]
    pub default_provider: Option<String>,

    /// Default model for main chat sessions. Only used when default_provider is set.
    /// Matches the semantics of CronConfig's default_provider/default_model pair.
    #[serde(default)]
    pub default_model: Option<String>,

    /// Suppress the agent's playful post-compaction narration. Default
    /// `false` (= keep the personality moments). When true, the
    /// compaction-recovery prompts switch to a silent-continuation
    /// variant that tells the model to resume without acknowledging
    /// the compaction at all.
    ///
    /// Why default fun: users have specifically called out post-
    /// compaction one-liners as something they enjoy and forward to
    /// friends — emergent character per-language (e.g. Russian мат in
    /// frustration moments) generates the "this thing has personality"
    /// signal that's hard to fake. The flag exists for formal /
    /// corporate / customer-facing deployments where dropping mid-
    /// session profanity would be inappropriate.
    #[serde(default)]
    pub silent_compaction: bool,

    /// Pin the compaction summariser to a fixed `provider/model` pair (e.g.
    /// `cb/deepseek-v4.1-flash`). Unset = session provider and session model
    /// (including combo `auto` routing). Use when the session model is a
    /// thinking default that burns the summariser allowance (#1007).
    #[serde(default)]
    pub compaction_summariser_model: Option<String>,

    /// Continuation-document token budget for compaction (#1275).
    ///
    /// The size the document *should* be, and the value the post-generation
    /// trim guard enforces. Unset = the shipped default (6 000). It was a
    /// compile-time constant with no config path, which is the symptom this
    /// issue is about: measured 2026-12-21, every summariser cut that day
    /// landed 71-95 tokens ABOVE the then-3 000 wall, so a document whose
    /// natural length is ~3 100 tokens could never finish at any number of
    /// re-asks. Raising the budget is now a config edit, not a rebuild.
    ///
    /// Values below 1 000 are refused and fall back to the default with a
    /// WARN — a budget that small trims the document to nothing, and a
    /// misconfiguration must degrade to the shipped default rather than to the
    /// destructive end of the range.
    #[serde(default)]
    pub compaction_summary_max_tokens: Option<u32>,

    /// Render the `⏳ Compacting` / `✅ Compacted` progress pair in chat.
    /// Default `false` (= the hint only, no pair).
    ///
    /// Distinct from `silent_compaction`, which governs the model's
    /// post-compaction narration and deliberately stays `false` so the
    /// personality survives. This flag governs channel chrome: the two flow
    /// lines carrying percentages and elapsed time.
    ///
    /// Off does not mean blind. The anti-staleness header pin
    /// (`StreamingState::compacting`) is NOT gated here. No streaming chunks
    /// arrive for 10-60s while a background summariser runs, so without the pin
    /// the flow header would hold a stale "Working on…" preview for the whole
    /// silent window. The pin carries a bare "⏳ Compacting context…" with no
    /// numbers, which is exactly the hint.
    ///
    /// Telegram is the only surface that renders the pair: Discord's
    /// `Compacting` arm pings the native typing indicator with no text, and the
    /// TUI drops both events.
    #[serde(default)]
    pub compaction_notice: bool,

    /// Run auto-compaction in the background. **On by default.** The
    /// summariser call is spawned on a snapshot of the conversation and the
    /// turn keeps going; the summary is swapped in on a later budget check.
    /// Compaction becomes something the session reports afterwards instead of
    /// a minute the user spends watching nothing happen.
    ///
    /// The turn that follows a spawn always waits for the summary before it
    /// answers, so a reply is never computed against a context that is about
    /// to be replaced, and a context crossing the 80% ceiling waits too. The
    /// in-flight summary is never cancelled to make room: discarding it is
    /// what left a truncated context with no marker and looped two sessions
    /// on reload (2026-05-05).
    ///
    /// Set `background_compaction = false` to make every compaction block the
    /// turn that triggered it. `/compact` is always synchronous and visible:
    /// the user asked for it.
    #[serde(default = "default_background_compaction")]
    pub background_compaction: bool,

    /// Skill glob gate master switch (issue #150). **On by default.**
    /// When a skill declares `globs:` frontmatter, tool calls touching a
    /// matching path are rejected until the skill body is loaded in the
    /// current session context (fresh sessions AND post-compaction).
    /// Per-skill opt-out: delete the skill's `globs` key.
    #[serde(default = "default_skill_glob_gate")]
    pub skill_glob_gate: bool,

    /// Lazy tool-schema loading. **On by default.** A request ships only the
    /// CORE tool schemas (~4k tokens) plus `tool_search`, instead of all ~95
    /// (~20k counted in every request's input); the agent calls `tool_search`
    /// to discover and activate extended tools on demand. Set
    /// `lazy_tools = false` to restore the old behaviour (all tool schemas in
    /// every request).
    #[serde(default = "default_lazy_tools")]
    pub lazy_tools: bool,

    /// Redact sensitive data (API keys, tokens, passwords, IPs) from tool
    /// outputs and display. **On by default** for safety. Set to `false`
    /// during sysadmin/devops work where seeing IPs, tokens, and passwords
    /// is necessary. When false, the agent will still warn about secrets
    /// in logs but won't redact them from display.
    #[serde(default = "default_redact_sensitive_data")]
    pub redact_sensitive_data: bool,

    /// Per-scope redaction override for GROUP/channel chats (#677). `None`
    /// follows `redact_sensitive_data` (the global default). Set via
    /// `/redact group on|off`. Redaction matters most here — others can see it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub redact_group: Option<bool>,

    /// Per-scope redaction override for DIRECT messages (#677). `None` resolves
    /// to OFF — a DM is owner-private, so secrets are SHOWN by default. Set via
    /// `/redact dm on|off`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub redact_dm: Option<bool>,

    /// Enable debug file logging from config, on top of the `--debug` CLI flag
    /// (#678). Lets non-technical users (or the agent, on request) turn detailed
    /// file logs on/off by editing config.toml; the change hot-reloads without a
    /// restart. Always serialized as `false` so it is discoverable and flippable.
    /// Effective state is `--debug || debug_logs` — the flag always wins.
    #[serde(default = "default_debug_logs")]
    pub debug_logs: bool,

    /// Thinking-loop guard ceiling in seconds (#890), the global tier. If the
    /// model streams this long without emitting a single tool call, the guard
    /// fires. Catches the failure mode where a reasoning model loops internally
    /// (thinking tokens flowing) but never acts. Default: 600 (10 min). Set to
    /// 0 to disable.
    ///
    /// Two qualifiers as of #1690:
    ///
    /// * A provider may name its own ceiling via
    ///   `[providers.<name>] thinking_loop_timeout_secs`, which wins here. Long
    ///   reasoning runs are a property of the model, not of the agent, so one
    ///   slow provider must not inherit — or impose — this number globally.
    /// * The guard no longer discards a delivering stream. It kills only a
    ///   stream that has produced NO output at all; a stream that is writing
    ///   text but not calling tools stands the clock down and finishes, because
    ///   replaying a turn to lose a complete answer is the worse bug. The
    ///   killed stream is what triggers multi-language phantom enforcement in
    ///   the retry.
    #[serde(default = "default_thinking_loop_timeout_secs")]
    pub thinking_loop_timeout_secs: u64,

    /// Global non-streaming request ceiling, in seconds (#1688).
    ///
    /// The fallback for `[providers.<name>].timeout_secs`: a provider that
    /// names no ceiling of its own inherits this one, and if neither is set the
    /// family's compiled 300s default applies. Resolution lives in
    /// `config::timeout`.
    ///
    /// Like the per-provider key, this has NO effect on streaming. Streams run
    /// on a client built without a total timeout, so a healthy long turn is
    /// never cut by a wall clock (#1687). The only stream timer here is
    /// `stream_idle_timeout_secs`.
    ///
    /// ```toml
    /// [agent]
    /// timeout_secs = 120
    /// ```
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_secs: Option<u64>,

    /// Global inter-chunk streaming inactivity timeout, in seconds (#1688).
    ///
    /// The fallback for `[providers.<name>].stream_idle_timeout_secs`. Silence
    /// on a stream for longer than this is treated as a dead connection.
    ///
    /// There is deliberately no compiled floor for this flag: the default is
    /// picked at stream time (3600s for local and CLI targets, 20s for remote),
    /// so leaving it unset defers to that runtime choice instead of overriding
    /// it.
    ///
    /// ```toml
    /// [agent]
    /// stream_idle_timeout_secs = 45
    /// ```
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stream_idle_timeout_secs: Option<u64>,

    /// Interval in seconds for injecting mid-turn time notices in long-running
    /// tool execution loops (#153). Default: 900 (15 min). Set to 0 to disable.
    #[serde(default = "default_time_marker_interval_secs")]
    pub time_marker_interval_secs: u64,

    /// Maximum turns allowed for a session goal before auto-pausing (#190).
    /// Default None (resolving to DEFAULT_MAX_TURNS=20).
    /// Can be set in config.toml:
    /// ```toml
    /// [agent]
    /// goal_max_turns = 30
    /// ```
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub goal_max_turns: Option<u32>,
}

impl AgentConfig {
    /// Resolve whether to redact for the current scope (#677). DMs are
    /// owner-private and default to NOT redacting; group/channel chats default
    /// to the global `redact_sensitive_data`. An explicit per-scope override
    /// (set via `/redact`) always wins.
    pub fn redact_for(&self, is_dm: bool) -> bool {
        if is_dm {
            self.redact_dm.unwrap_or(false)
        } else {
            self.redact_group.unwrap_or(self.redact_sensitive_data)
        }
    }

    /// Days to keep a spawned sub-agent's session before it is pruned (#931).
    ///
    /// Resolves `[agent.retention].subagent_sessions` -> the deprecated
    /// `subagent_session_ttl_days` -> `[agent.retention].default_days` -> 7.
    /// `0` disables the prune and keeps them forever.
    pub fn subagent_session_ttl_days(&self) -> u32 {
        self.retention.resolve_row(
            self.retention.subagent_sessions,
            self.legacy_subagent_session_ttl_days,
            RetentionConfig::DEFAULT_SUBAGENT_SESSIONS_DAYS,
        )
    }

    /// Days of historical session messages to retain (#278).
    ///
    /// Resolves `[agent.retention].messages` -> the deprecated
    /// `message_retention_days` -> `[agent.retention].default_days` -> 0.
    /// `0` disables the prune.
    pub fn message_retention_days(&self) -> u32 {
        self.retention.resolve_row(
            self.retention.messages,
            self.legacy_message_retention_days,
            RetentionConfig::DEFAULT_MESSAGES_DAYS,
        )
    }

    /// Days of `feedback_ledger` rows to retain (#836).
    ///
    /// Resolves `[agent.retention].feedback_ledger` -> the deprecated
    /// `feedback_ledger_retention_days` -> `[agent.retention].default_days`
    /// -> 0. `0` disables the prune.
    pub fn feedback_ledger_retention_days(&self) -> u32 {
        self.retention.resolve_row(
            self.retention.feedback_ledger,
            self.legacy_feedback_ledger_retention_days,
            RetentionConfig::DEFAULT_FEEDBACK_LEDGER_DAYS,
        )
    }

    /// Days a `feedback_ledger` `tool_success` row is retained (#1077).
    ///
    /// Resolves `[agent.retention].feedback_ledger_success` alone, to `0` when
    /// unset — `0` means DISABLED, and the uniform
    /// [`Self::feedback_ledger_retention_days`] window still applies, so an
    /// upgrade changes nothing.
    ///
    /// [`RetentionConfig::default_days`] is deliberately NOT consulted: this is
    /// a narrower refinement of a window that already has its own fallback, and
    /// cascading it would surprise an operator who set only the generic key.
    /// There is no legacy flat key either — this surface is new, so any value
    /// on disk came from this key.
    pub fn feedback_ledger_success_retention_days(&self) -> u32 {
        self.retention
            .feedback_ledger_success
            .unwrap_or(RetentionConfig::DEFAULT_FEEDBACK_LEDGER_SUCCESS_DAYS)
    }

    /// Days of `usage_ledger` rows to retain (#1076).
    ///
    /// Resolves `[agent.retention].usage_ledger` -> `[agent.retention].default_days`
    /// -> 0. `0` disables the prune and keeps cost history forever, which is the
    /// historical behaviour. There is no legacy flat key: this surface is new,
    /// so nothing else can shadow the value.
    pub fn usage_ledger_retention_days(&self) -> u32 {
        self.retention.resolve_row(
            self.retention.usage_ledger,
            None,
            RetentionConfig::DEFAULT_USAGE_LEDGER_DAYS,
        )
    }

    /// Days throwaway files survive the startup purge (#345).
    ///
    /// Resolves `[agent.retention].tool_output_files` -> the deprecated
    /// `tool_output_retention_days` -> 7. `[agent.retention].default_days` is
    /// NOT consulted: this purge runs at startup and deletes files, not rows.
    /// `0` disables the purge.
    pub fn tool_output_retention_days(&self) -> u32 {
        self.retention.resolve_files(
            self.retention.tool_output_files,
            self.legacy_tool_output_retention_days,
        )
    }

    /// Days a FINISHED detached command's status file and captured streams are
    /// kept (#849).
    ///
    /// Resolves `[agent.retention].command_runs` -> 2. Deliberately independent
    /// of [`Self::tool_output_retention_days`] and of
    /// `[agent.retention].default_days`: those govern the generic `tmp/` purge,
    /// and a finished command's record has its own reader profile (see
    /// [`RetentionConfig::command_runs`]). `0` keeps them forever.
    pub fn command_run_retention_days(&self) -> u32 {
        self.retention
            .resolve_command_files(self.retention.command_runs)
    }

    /// Days an inbound channel attachment file is kept (#1196).
    ///
    /// Resolves `[agent.retention].channel_attachments` ->
    /// `[agent.retention].default_days` -> `0`. `0` keeps them forever, which
    /// is both the historical behaviour and the only safe default: this store
    /// had no prune at all, so any other default would delete files the first
    /// time an upgraded binary swept.
    ///
    /// It follows the ROW cascade rather than the file-purge one on purpose:
    /// unlike [`Self::tool_output_retention_days`], this leg runs on the 24 h
    /// sweep (not at startup) and is the operator's one lever on the store's
    /// size, so an explicit `default_days` — which is itself opt-in, `0` by
    /// default — is meant to reach it.
    pub fn channel_attachment_retention_days(&self) -> u32 {
        self.retention.resolve_row(
            self.retention.channel_attachments,
            None,
            RetentionConfig::DEFAULT_CHANNEL_ATTACHMENTS_DAYS,
        )
    }

    /// Days an ARCHIVED session's `session_context` store is kept (#1193).
    ///
    /// Resolves `[agent.retention].context_store_archived` ->
    /// `[agent.retention].default_days` (only when non-zero) -> 0, the same
    /// cascade [`Self::message_retention_days`] and
    /// [`Self::feedback_ledger_retention_days`] use. There is no legacy flat
    /// key: this surface is new, so any value on disk came from this key and
    /// nothing else can shadow it.
    ///
    /// `0` keeps archived stores forever, so an upgrade deletes nothing. The
    /// leg's OTHER arm — a store whose session id has no `sessions` row at all —
    /// is unconditional and does not consult this: nothing can ever address such
    /// a store again, so it needs no horizon.
    pub fn context_store_archived_retention_days(&self) -> u32 {
        self.retention.resolve_row(
            self.retention.context_store_archived,
            None,
            RetentionConfig::DEFAULT_CONTEXT_STORE_ARCHIVED_DAYS,
        )
    }
}

fn default_background_compaction() -> bool {
    true
}

fn default_skill_glob_gate() -> bool {
    true
}

fn default_lazy_tools() -> bool {
    true
}

fn default_redact_sensitive_data() -> bool {
    true
}

fn default_debug_logs() -> bool {
    false
}

fn default_thinking_loop_timeout_secs() -> u64 {
    600
}

fn default_time_marker_interval_secs() -> u64 {
    crate::brain::agent::service::tool_loop::DEFAULT_TIME_MARKER_INTERVAL_SECS
}

fn default_approval_policy() -> String {
    "auto-always".to_string()
}

/// Default silence threshold before the child watchdog tells a parent (#1056).
///
/// Ten minutes: long enough that a child inside one slow provider call or one
/// long build is not reported, short enough that a wedged child is surfaced
/// while the operator still remembers spawning it. `0` disables the watchdog.
fn default_child_silence_secs() -> u64 {
    600
}

/// Default cadence for REPEATED silence notices (#1056).
///
/// Ten minutes, matching the first threshold: the owner asked for nudges
/// "like every 10 mins", and reading that as a 600 s first notice followed by
/// a 1800 s repeat would report three times slower than asked. `0` means one
/// notice only.
fn default_child_repeat_secs() -> u64 {
    600
}

/// Default deadline before a DETACHED COMMAND run's session is told (#1056).
///
/// One hour: longer than any build, test run or CI wait this harness drives, so
/// a healthy long run is never reported. This replaces the old hard ceiling —
/// no timer kills a run any more; the notice carries the pgid and the exact
/// `kill -TERM -- -<pgid>` for the agent or operator to use.
fn default_run_notice_secs() -> u64 {
    3600
}

/// Per-stream cap on a detached run's captured output (#692).
///
/// The stream keeps being DRAINED past the cap — a reader that stops reading
/// blocks the child on a full pipe — but stops being written, and the excess is
/// recorded as a truncation rather than silently dropped.
///
/// 8 MiB, not the 32 MiB first proposed: measured 2026-09-28 the box had 15 GB
/// free at 75 % used, and 32 MiB x 2 streams x ~230 runs would fill it. Real
/// detached runs measured median 86 B and max 15.5 KB, so this is ~540x the
/// observed maximum — but `cargo test --all-features` legitimately reaches a few
/// MB, and truncating THAT is the one case that hurts, because those logs are
/// read to find the failures.
fn default_run_output_cap_bytes() -> u64 {
    8_388_608
}

fn default_component_ttl_hours() -> f64 {
    24.0
}

fn default_max_concurrent() -> u32 {
    4
}

/// Default live-sub-agent cap (#1084).
///
/// 8, not the 4 that `max_concurrent` uses: those two numbers answer different
/// questions. Four children alive at once is a legitimate fan-out shape for one
/// lane, and a cap that low would refuse work that is healthy. Eight is above
/// every honest fan-out seen on this box (the worst incident was 13 for 7 jobs,
/// i.e. nearly double the work) while still bounding a runaway.
fn default_max_live_subagents() -> u32 {
    8
}

fn default_context_limit() -> u32 {
    200_000
}

fn default_max_tokens() -> u32 {
    65536
}

fn default_injection_budget_ratio() -> f64 {
    0.15
}

fn default_evolve_allow_root() -> bool {
    true
}

fn default_auto_update() -> bool {
    true
}

fn default_plan_isolated_execution() -> bool {
    // Default FALSE since #1195 follow-up (Aug 26): the Aug 24-25 incident
    // showed hidden per-item workers carry more operational risk than value
    // by default (drift, duplicate work, poisoned checklists). Inline remains
    // the default; isolation stays one explicit `isolated:true` (or this key)
    // away for genuine Ralph fan-out.
    false
}

fn default_plan_auto_start() -> bool {
    false
}

fn default_plan_delegation_stale_secs() -> u64 {
    // 15 minutes (#1182). Long enough that a delegate reading a large plan or
    // running a test suite is never reclaimed mid-thought; short enough that a
    // child which died does not wedge the plan for the rest of the day.
    900
}

fn default_plan_require_approval() -> bool {
    // #20: the plan approval gate is never satisfied by the tool
    // auto-approve policy unless the operator explicitly opts out.
    true
}

fn default_codemode_enabled() -> bool {
    // #1127: off by default. It ships behind a flag, is measured for a week,
    // and only then is the default considered for a flip.
    false
}

fn default_codemode_timeout_secs() -> u64 {
    // Keep in step with `brain::tools::codemode::run::DEFAULT_CODEMODE_TIMEOUT_SECS`;
    // the tool clamps to the hard max regardless of what lands here.
    60
}

impl Default for AgentConfig {
    fn default() -> Self {
        Self {
            approval_policy: default_approval_policy(),
            max_concurrent: default_max_concurrent(),
            max_live_subagents: default_max_live_subagents(),
            context_limit: default_context_limit(),
            max_tokens: default_max_tokens(),
            injection_budget_ratio: default_injection_budget_ratio(),
            subagent_provider: None,
            subagent_model: None,
            child_silence_secs: default_child_silence_secs(),
            child_repeat_secs: default_child_repeat_secs(),
            run_notice_secs: default_run_notice_secs(),
            run_output_cap_bytes: default_run_output_cap_bytes(),
            plan_provider: None,
            plan_model: None,
            execute_provider: None,
            execute_model: None,
            plan_isolated_execution: default_plan_isolated_execution(),
            plan_auto_start: default_plan_auto_start(),
            plan_require_approval: default_plan_require_approval(),
            plan_worker_allow_nested: false,
            plan_worker_allow_write: false,
            plan_delegation_stale_secs: default_plan_delegation_stale_secs(),
            codemode_enabled: default_codemode_enabled(),
            codemode_timeout_secs: default_codemode_timeout_secs(),
            auto_update: default_auto_update(),
            evolve_allow_root: default_evolve_allow_root(),
            legacy_subagent_session_ttl_days: None,
            legacy_message_retention_days: None,
            legacy_feedback_ledger_retention_days: None,
            legacy_tool_output_retention_days: None,
            retention: RetentionConfig::default(),
            self_improvement_provider: None,
            rsi_enabled: None,
            self_improvement_model: None,
            eval_providers: Vec::new(),
            default_provider: None,
            default_model: None,
            silent_compaction: false,
            compaction_summariser_model: None,
            compaction_summary_max_tokens: None,
            compaction_notice: false,
            background_compaction: default_background_compaction(),
            skill_glob_gate: default_skill_glob_gate(),
            lazy_tools: default_lazy_tools(),
            redact_sensitive_data: default_redact_sensitive_data(),
            redact_group: None,
            redact_dm: None,
            debug_logs: default_debug_logs(),
            thinking_loop_timeout_secs: default_thinking_loop_timeout_secs(),
            timeout_secs: None,
            stream_idle_timeout_secs: None,
            time_marker_interval_secs: default_time_marker_interval_secs(),
            goal_max_turns: None,
            background: BackgroundConfig::default(),
            maintenance: MaintenanceConfig::default(),
        }
    }
}

/// Cron job default settings.
///
/// When a cron job has no `provider` or `model` set, these defaults are used
/// instead of the system's active provider. Useful for routing cron jobs to
/// cheaper providers while keeping the interactive session on a premium one.
///
/// Example in config.toml:
/// ```toml
/// [cron]
/// default_provider = "minimax"
/// default_model = "MiniMax-M2.7"
/// max_concurrent_turns = 2
/// ```
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CronConfig {
    /// Default provider for cron jobs without an explicit provider
    #[serde(default)]
    pub default_provider: Option<String>,

    /// Default model for cron jobs without an explicit model
    #[serde(default)]
    pub default_model: Option<String>,

    /// Maximum number of cron turns admitted concurrently.
    #[serde(default = "default_cron_max_concurrent_turns")]
    pub max_concurrent_turns: u32,
}

const fn default_cron_max_concurrent_turns() -> u32 {
    2
}

impl Default for CronConfig {
    fn default() -> Self {
        Self {
            default_provider: None,
            default_model: None,
            max_concurrent_turns: default_cron_max_concurrent_turns(),
        }
    }
}

/// One tier of the decision pyramid (#1648). A tier is a decision-shaped
/// question the operator has declared worth caching: same canonical input
/// + same policy version must give the same answer.
///
/// ```toml
/// [decisions.tiers.triage]
/// policy_version = "p1"        # REQUIRED — bump when the decision semantics change
/// mode = "shadow"              # shadow (default) | live | off
/// ttl_hours = 168              # optional; older rows miss and are swept (PR3)
/// margin_floor = 0.2           # optional, default 0.0; sub-floor margins never cached
/// similarity = false           # L2 reuse, not implemented — true is a load error
/// ```
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DecisionTierConfig {
    /// Semantic version of THIS tier's decision policy. Missing or empty is
    /// a named load error: without it, a policy change silently reuses
    /// stale decisions, which is the one failure the ring must never allow.
    #[serde(default)]
    pub policy_version: String,

    /// Reuse posture for this tier.
    #[serde(default)]
    pub mode: DecisionMode,

    /// Rows older than this miss (and will be pruned by the PR3 sweeper).
    /// `None` = no expiry on reads; keep one set so pruning has a bound.
    #[serde(default)]
    pub ttl_hours: Option<i64>,

    /// Write gate: a reported margin below this is never cached. Default
    /// 0.0 caches everything measurable; a real deployment should raise it
    /// (e.g. 0.2) so borderline decisions stay live.
    #[serde(default)]
    pub margin_floor: f64,

    /// Similarity (L2) reuse. Unimplemented; `true` is rejected at load so
    /// an operator never believes a fuzzy ring is on.
    #[serde(default)]
    pub similarity: bool,
}

impl Default for DecisionTierConfig {
    fn default() -> Self {
        Self {
            policy_version: String::new(),
            mode: DecisionMode::default(),
            ttl_hours: None,
            margin_floor: 0.0,
            similarity: false,
        }
    }
}

/// How a tier uses its cache. Default is `Shadow`: keys computed, would-hits
/// counted, the model still always asked — the release-day evaluation is
/// built on shadow evidence, and promotion to `Live` is a per-deployment
/// operator decision, never a code default (#1648 kill rule).
#[derive(Debug, Clone, Copy, Serialize, Deserialize, Default, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum DecisionMode {
    #[default]
    Shadow,
    Live,
    Off,
}

/// The `[decisions]` section: a map of named tiers. No global knobs in
/// v1 — a tier with no config entry does not exist, and asking for it is
/// a named error, never an implicit default.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct DecisionsConfig {
    /// Named tiers: `[decisions.tiers.<name>]`.
    #[serde(default)]
    pub tiers: std::collections::BTreeMap<String, DecisionTierConfig>,
}

/// OpenAI-compatible embedding provider configuration.
///
/// When set, embeddings are generated via an HTTP API call instead of the
/// local GGUF model (embeddinggemma-300M). This eliminates the ~300MB model
/// download and ~2.9GB RAM overhead of llama.cpp.
///
/// Supports any OpenAI-compatible `/v1/embeddings` endpoint:
/// OpenAI, Ollama, LM Studio, localai, etc.
///
/// Example in config.toml:
/// ```toml
/// [memory.embedding]
/// url = "https://api.openai.com/v1"
/// model = "text-embedding-3-small"
/// # api_key loaded from keys.toml: [providers.memory_embedding] api_key = "sk-..."
/// # dimensions = 1536   # auto-detected from first API response if unset
/// ```
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct EmbeddingConfig {
    /// OpenAI-compatible API base URL (e.g. "https://api.openai.com/v1").
    /// The `/embeddings` path is appended automatically.
    #[serde(default)]
    pub url: Option<String>,

    /// Embedding model name (e.g. "text-embedding-3-small", "nomic-embed-text").
    #[serde(default)]
    pub model: Option<String>,

    /// API key for the embedding endpoint.
    /// Also loaded from keys.toml under `[providers.memory_embedding]`.
    #[serde(default)]
    pub api_key: Option<String>,

    /// Embedding vector dimensions.
    /// Auto-detected from the first API response if unset.
    /// Local GGUF model always produces 768-dim vectors.
    #[serde(default)]
    pub dimensions: Option<usize>,
}

/// Memory / embedding configuration.
///
/// Controls whether vector embeddings are enabled for semantic memory search.
/// When disabled, only FTS5 (keyword) search is used.
///
/// Automatically set to `vector_enabled = false` when running on a VPS or
/// system with < 2GB RAM.
///
/// When `vector_enabled = true`, embeddings can be generated either:
/// - **Locally**: via embeddinggemma-300M GGUF model (default, no config needed)
/// - **Via API**: by configuring `[memory.embedding]` with an OpenAI-compatible endpoint
///
/// Example in config.toml:
/// ```toml
/// [memory]
/// vector_enabled = true
///
/// [memory.embedding]
/// url = "https://api.openai.com/v1"
/// model = "text-embedding-3-small"
/// ```
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MemoryConfig {
    /// Whether vector embeddings are enabled (default: true on desktop, false on VPS)
    #[serde(default = "default_vector_enabled")]
    pub vector_enabled: bool,

    /// Whether the dated daily notes (`memory/YYYY-MM-DD.md`) are indexed (#869).
    ///
    /// Those files are auto-appended compaction summaries, and they dominate the
    /// store: measured on the ops profile, 146 of them held 230.8 MB of a 249 MB
    /// database. With this off, `reindex` skips the dated walk — no index call
    /// **and no `memory_on_disk` push**, so its prune leg deactivates the rows
    /// already stored — and the indexing chokepoint refuses a dated
    /// `COLLECTION_MEMORY` key, so the post-compaction hook cannot re-add one
    /// between reindexes.
    ///
    /// The files stay on disk: this is an index-scope change, not a deletion.
    /// One gate covers both indexes, because embeddings are generated from
    /// stored documents and an unindexed note is never embedded.
    ///
    /// Deliberately does NOT cover `memory/archive/YYYY-MM.md` (retired
    /// `MEMORY.md` sections, not daily notes) or non-dated notes in `memory/`.
    ///
    /// Default true, so an existing install keeps indexing until it opts out.
    #[serde(default = "default_index_daily_notes")]
    pub index_daily_notes: bool,

    /// OpenAI-compatible embedding provider. When set, embeddings are generated
    /// via API instead of the local GGUF model. Eliminates ~300MB download + ~2.9GB RAM.
    #[serde(default)]
    pub embedding: Option<EmbeddingConfig>,

    /// External filesystem paths indexed into the `external` collection (#1051).
    /// Entries are bare path strings or `{ path, pattern }` tables. Relative
    /// paths resolve against the OpenCrabs home, not the session cwd, so the
    /// index stays stable across `/cd` and profile switches.
    #[serde(default)]
    pub extra_paths: Vec<ExtraPath>,

    /// Glob patterns excluded from external indexing (#1051), global for all
    /// extra paths. Defaults cover VCS/build dirs and common secret files;
    /// the session gate is the real security boundary, this is defense in
    /// depth.
    #[serde(default = "default_external_excludes")]
    pub exclude: Vec<String>,

    /// Allow `scope="files"` results in shared/group sessions (#1051).
    /// Default-deny: external content inherits index_search's exposure
    /// surface, so it stays main/owner-session-only unless opted in.
    #[serde(default)]
    pub external_allowed_in_shared: bool,

    /// Seconds between external-path freshness sweeps (#1051). The sweep
    /// discovers added/removed files and reconciles config changes; modified
    /// files are caught lazily at search time regardless.
    #[serde(default = "default_sweep_interval_secs")]
    pub sweep_interval_secs: u64,

    /// How often to sweep for documents that still have no embedding, in
    /// seconds. `0` disables the sweep. Default 300.
    ///
    /// Embedding used to happen only at startup and on write. A backfill that
    /// failed (a bad key, an endpoint that was down) left the vector table at
    /// zero until someone restarted the process, and nothing said so: search
    /// silently degraded to keyword-only FTS (#1069). The sweep re-reads
    /// config.toml on every tick, so a key fixed mid-session takes effect
    /// without a restart.
    #[serde(default = "default_backfill_interval_secs")]
    pub backfill_interval_secs: u64,

    /// Minimum length-normalized BM25 score a MEMORY.md section (or a skill /
    /// directive section) must reach before it rides along with a turn (#912).
    ///
    /// This is **corpus calibration**, not a product decision, which is why it
    /// lives here and not in the binary. The score is BM25 divided by query
    /// length with the IDF scale removed, so the SAME number admits a different
    /// fraction of every corpus it meets: at `0.38` the 13-section MEMORY.md
    /// recalls 1.000 with FPR 0.167, while the 304-section reference corpus
    /// starves 46 of 59 positives into an empty ranking (#912; re-measured
    /// 2026-12-12 — it read 304 sections and 60 positives before). One compiled
    /// number cannot serve both, and the exact digit is not a truth worth
    /// freezing: on the memory pair every value from 0.38 to ~0.45 scores
    /// identically, so it is a plateau rather than a point.
    ///
    /// `None` means "use the compiled default" (`RECALL_MIN_SCORE` in
    /// `brain::memory_recall`), so an existing install is unchanged.
    /// Out-of-range values are clamped rather than honoured: a typo of `0.0`
    /// would put unfiltered recall on every turn, and `5.0` would silence
    /// recall entirely — both fail silently, so neither is left to the user.
    ///
    /// ```toml
    /// [memory]
    /// recall_min_score = 0.2
    /// ```
    #[serde(default)]
    pub recall_min_score: Option<f64>,
}

/// One external index path (#1051): a bare string or `{ path, pattern }`.
/// Untagged so both forms parse from the same TOML array.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ExtraPath {
    /// Bare path: indexed with the default corpus — the markdown documents
    /// `**/*.md` names, PLUS any extensionless `bash`/`sh` script. See
    /// [`Self::admits_source`] for why that second leg exists and what it
    /// deliberately does not widen to.
    Simple(String),
    /// Path with an explicit glob, matched against root-relative paths. The
    /// glob is the whole contract here: nothing outside it is admitted, which
    /// is what makes `{ path = "src", pattern = "**/*.rs" }` mean exactly one
    /// thing.
    WithPattern {
        path: String,
        #[serde(default = "default_extra_pattern")]
        pattern: String,
    },
}

impl ExtraPath {
    /// The configured path, either form.
    pub fn path(&self) -> &str {
        match self {
            ExtraPath::Simple(p) | ExtraPath::WithPattern { path: p, .. } => p,
        }
    }

    /// The glob pattern for this entry.
    ///
    /// For a bare entry this is [`DEFAULT_EXTRA_PATTERN`], and that string is
    /// the DOCUMENT leg of the corpus, not the whole of it: the source leg is
    /// [`Self::admits_source`], because "markdown OR extensionless script"
    /// cannot be written as one glob — the `glob` crate has no alternation, and
    /// `**/*` would also admit every binary and lock file in the tree.
    pub fn pattern(&self) -> &str {
        match self {
            ExtraPath::Simple(_) => DEFAULT_EXTRA_PATTERN,
            ExtraPath::WithPattern { pattern, .. } => pattern,
        }
    }

    /// Does this entry also admit the extensionless scripts no glob can name?
    ///
    /// Only a bare entry does (#1144). A bare entry has no glob of its own, so
    /// its corpus is the directory's default one; an entry that carries an
    /// explicit pattern has said what it wants and gets exactly that.
    ///
    /// The added set is one class of file: a shell script with NO SUFFIX whose
    /// first line is a `bash`/`sh` shebang. That is the class this fixes. The
    /// fleet's tooling is extensionless — `tools/state/oc-ledger`,
    /// `tools/ship/oc-ship` — and `Language::for_source` recognises those by
    /// their shebang, a check that can never fire for a file a glob refused to
    /// yield. Before this, the three live roots admitted `.md`, `.py` and
    /// `.rs` and nothing else, so the bash graph #1094 built covered the empty
    /// set on a default install: present, correct, and inert.
    ///
    /// What this deliberately does NOT do:
    ///
    /// - It does not widen to `**/*`. That would index every binary, lock file
    ///   and build artefact under the root — a worse defect than the one it
    ///   fixes, and one the user cannot see.
    /// - It does not add suffixed source (`.rs`, `.py`, `.sh`). Those are
    ///   already reachable by an explicit pattern, and adding them would make a
    ///   bare entry pointed at a docs directory silently index a source tree.
    ///   The live `{ path = "skills", pattern = "**/*.py" }` entry is therefore
    ///   still doing real work and stays as it is.
    /// - It does not touch an EXPLICIT pattern. `{ path = "src", pattern =
    ///   "**/*.rs" }` still means exactly one thing.
    ///
    /// The shebang test is `memory::types::is_extensionless_shell_script` — the
    /// same `bash`/`sh` rule the graph selector applies to a body — so a
    /// `Makefile` or `Dockerfile` is not admitted, and an admitted file still
    /// only becomes SYMBOLS if `is_parseable_source` accepts it at the indexing
    /// chokepoint.
    pub fn admits_source(&self) -> bool {
        matches!(self, ExtraPath::Simple(_))
    }
}

/// The glob a bare extra path carries, and the one a `{ path }` table without a
/// `pattern` falls back to.
///
/// This is the DOCUMENT leg only. A bare entry's corpus is this pattern plus
/// [`ExtraPath::admits_source`] — extensionless shell scripts, and nothing
/// else — which is why the string itself stays the honest, narrow `**/*.md`
/// rather than being widened to `**/*` (#1144).
const DEFAULT_EXTRA_PATTERN: &str = "**/*.md";

fn default_extra_pattern() -> String {
    DEFAULT_EXTRA_PATTERN.to_string()
}

const fn default_sweep_interval_secs() -> u64 {
    300
}

fn default_external_excludes() -> Vec<String> {
    vec![
        ".git".to_string(),
        "node_modules".to_string(),
        "target".to_string(),
        "dist".to_string(),
        "build".to_string(),
        "vendor".to_string(),
        "__pycache__".to_string(),
        ".env*".to_string(),
        "*.key".to_string(),
        "*.pem".to_string(),
        ".ssh/**".to_string(),
        "*credential*".to_string(),
    ]
}

const fn default_vector_enabled() -> bool {
    true
}

/// Dated daily notes are indexed unless the install opts out (#869).
const fn default_index_daily_notes() -> bool {
    true
}

const fn default_backfill_interval_secs() -> u64 {
    300
}

impl Default for MemoryConfig {
    fn default() -> Self {
        Self {
            vector_enabled: default_vector_enabled(),
            index_daily_notes: default_index_daily_notes(),
            embedding: None,
            extra_paths: Vec::new(),
            exclude: default_external_excludes(),
            external_allowed_in_shared: false,
            sweep_interval_secs: default_sweep_interval_secs(),
            backfill_interval_secs: default_backfill_interval_secs(),
            recall_min_score: None,
        }
    }
}

impl MemoryConfig {
    /// Detect whether we're running on a VPS/cloud instance.
    ///
    /// Heuristics:
    /// - `/proc/1/cgroup` contains "container" or cloud provider strings
    /// - `/sys/class/dmi/id/product_name` contains cloud vendor names
    /// - Total system RAM is below 2GB
    /// - No display server detected (no DISPLAY/WAYLAND_DISPLAY env vars)
    fn is_vps() -> bool {
        #[cfg(target_os = "linux")]
        {
            // Check /sys/class/dmi/id/product_name for cloud vendor strings
            if let Ok(product) = std::fs::read_to_string("/sys/class/dmi/id/product_name") {
                let product = product.to_lowercase();
                let cloud_vendors = [
                    "droplet",
                    "digitalocean",
                    "ec2",
                    "amazon",
                    "gce",
                    "google compute",
                    "kvm",
                    "vultr",
                    "linode",
                    "akamai",
                    "azure",
                    "hyper-v",
                    "oracle",
                    "oci",
                ];
                for vendor in &cloud_vendors {
                    if product.contains(vendor) {
                        return true;
                    }
                }
            }
            // Check for container environment
            if let Ok(cgroup) = std::fs::read_to_string("/proc/1/cgroup")
                && (cgroup.contains("docker")
                    || cgroup.contains("containerd")
                    || cgroup.contains("kubepods"))
            {
                return true;
            }

            // Check system RAM — if less than 2GB, likely a small VPS
            if let Ok(meminfo) = std::fs::read_to_string("/proc/meminfo") {
                for line in meminfo.lines() {
                    if line.starts_with("MemTotal:") {
                        // MemTotal is in kB
                        if let Some(kb_str) = line.split_whitespace().nth(1)
                            && let Ok(kb) = kb_str.parse::<u64>()
                            && {
                                let gb = kb / 1_048_576; // kB to GB
                                gb < 2
                            }
                        {
                            return true;
                        }
                        break;
                    }
                }
            }

            // No display server — likely headless server
            let has_display =
                std::env::var("DISPLAY").is_ok() || std::env::var("WAYLAND_DISPLAY").is_ok();
            if !has_display {
                return true;
            }
        }

        #[cfg(not(target_os = "linux"))]
        {
            // Non-Linux (macOS, Windows) — assume desktop, not VPS
        }

        false
    }

    /// Auto-apply VPS defaults if detected and config doesn't already have [memory] section.
    /// Returns true if config was modified.
    pub fn auto_apply_vps_defaults() -> bool {
        if !Self::is_vps() {
            return false;
        }

        // Check if [memory] section already exists in config.toml
        let config_path = opencrabs_home().join("config.toml");
        if let Ok(content) = std::fs::read_to_string(&config_path) {
            // If user already has a [memory] section, don't override
            if content.contains("[memory]") {
                return false;
            }
        }

        // Append [memory] section to config.toml
        tracing::info!(
            "VPS/cloud detected — disabling vector embeddings for memory search (FTS-only mode)"
        );

        let append = "\n# Auto-configured: VPS/cloud detected\n\
                      # Local vector embeddings disabled to save RAM (~2.9GB).\n\
                      # FTS5 keyword search still works. WIP: OpenAI-compatible\n\
                      # embedding through API coming soon.\n\
                      [memory]\n\
                      vector_enabled = false\n";

        let _ = std::fs::OpenOptions::new()
            .append(true)
            .open(&config_path)
            .and_then(|mut f| std::io::Write::write_all(&mut f, append.as_bytes()));

        true
    }
}

/// Debug configuration options
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct DebugConfig {
    /// Enable LSP debug logging
    #[serde(default)]
    pub debug_lsp: bool,

    /// Enable profiling
    #[serde(default)]
    pub profiling: bool,
}

/// LLM Provider configurations
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ProviderConfigs {
    /// Anthropic configuration
    #[serde(default)]
    pub anthropic: Option<ProviderConfig>,

    /// OpenAI configuration (official API)
    #[serde(default)]
    pub openai: Option<ProviderConfig>,

    /// OpenRouter configuration
    #[serde(default)]
    pub openrouter: Option<ProviderConfig>,

    /// Minimax configuration
    #[serde(default)]
    pub minimax: Option<ProviderConfig>,

    /// z.ai (GLM) configuration (supports API and Coding endpoints).
    /// Legacy section name `zhipu` still loads via the serde alias (#1448).
    #[serde(default, alias = "zhipu")]
    pub zai: Option<ProviderConfig>,

    /// Moonshot AI (Kimi) configuration. Supports the API plan and the Coding
    /// (token) plan via `endpoint_type`:
    ///
    /// - `"api"` (default) → `https://api.moonshot.ai/v1` pay-per-token
    /// - `"coding"` → `https://api.kimi.com/coding/v1` (Kimi Code token plan:
    ///   k3, kimi-for-coding, kimi-for-coding-highspeed)
    #[serde(default)]
    pub moonshot: Option<ProviderConfig>,

    /// Xiaomi MiMo configuration. OpenAI-compatible and keyed: the user
    /// supplies an API key from platform.xiaomimimo.com.
    ///
    /// Absent from the TOML means absent, exactly as for every other provider.
    /// It once defaulted to a populated, enabled section, from the window when
    /// MiMo shipped as the keyless default provider. That window closed and the
    /// default outlived it, so every config that did not name xiaomi parsed as
    /// though it had enabled one, and any whole-file rewrite then wrote that
    /// section to disk over providers the user had actually chosen. The picker
    /// never needed it: `load_default_models` reads each provider's catalogue
    /// from the embedded `config.toml.example`, where xiaomi ships disabled.
    #[serde(default)]
    pub xiaomi: Option<ProviderConfig>,

    /// Named custom OpenAI-compatible providers (e.g. [providers.custom.ollama])
    #[serde(default, deserialize_with = "deserialize_custom_providers")]
    pub custom: Option<BTreeMap<String, ProviderConfig>>,

    /// GitHub Copilot configuration (uses OAuth device flow token)
    #[serde(default)]
    pub github: Option<ProviderConfig>,

    /// Google Gemini configuration
    #[serde(default)]
    pub gemini: Option<ProviderConfig>,

    /// Claude CLI (Max subscription) — direct subprocess, no proxy needed
    #[serde(default)]
    pub claude_cli: Option<ProviderConfig>,

    /// OpenCode CLI — direct subprocess, access to opencode's free models
    #[serde(default)]
    pub opencode_cli: Option<ProviderConfig>,

    /// Codex CLI (ChatGPT/Codex subscription) — direct subprocess, no API key needed
    #[serde(default)]
    pub codex_cli: Option<ProviderConfig>,
    /// Command Code CLI (`command-code`) subprocess provider — no API key needed
    #[serde(default)]
    pub command_code_cli: Option<ProviderConfig>,

    /// Codex OAuth — native device-code flow, stores tokens in ~/.opencrabs/auth/codex.json
    #[serde(default)]
    pub codex: Option<ProviderConfig>,

    /// OpenCode API — native provider for Go and Zen plans (opencode.ai)
    #[serde(default)]
    pub opencode: Option<ProviderConfig>,

    /// Qwen (DashScope OpenAI-compatible) — standard API-key provider.
    #[serde(default)]
    pub qwen: Option<ProviderConfig>,

    /// Ollama — local or cloud (api.ollama.com). Auto-detects local models via /api/tags.
    #[serde(default)]
    pub ollama: Option<ProviderConfig>,

    /// AWS Bedrock configuration
    #[serde(default)]
    pub bedrock: Option<ProviderConfig>,

    /// VertexAI configuration
    #[serde(default)]
    pub vertex: Option<ProviderConfig>,

    /// STT (Speech-to-Text) provider configurations
    #[serde(default)]
    pub stt: Option<SttProviders>,

    /// TTS (Text-to-Speech) provider configurations
    #[serde(default)]
    pub tts: Option<TtsProviders>,

    /// Web search provider configurations
    #[serde(default)]
    pub web_search: Option<WebSearchProviders>,

    /// Image provider configurations (e.g. [providers.image.gemini])
    #[serde(default)]
    pub image: Option<ImageProviders>,

    /// Fallback provider configuration (under [providers.fallback] in config)
    #[serde(default)]
    pub fallback: Option<FallbackProviderConfig>,
}

impl ProviderConfigs {
    /// Get the first enabled custom provider that is actually usable.
    ///
    /// `enabled` alone is not enough. Built-in providers are already required
    /// to carry a key before they can be selected, but custom ones were picked
    /// on the flag by itself, so a provider that was merely present outranked
    /// the one the user configured (#917). The map is a `BTreeMap`, so "first"
    /// means alphabetically first, and a shipped example named early in the
    /// alphabet won every time.
    ///
    /// A custom provider is only a candidate once it has a base URL, since
    /// there is nowhere to send a request without one.
    pub fn active_custom(&self) -> Option<(&str, &ProviderConfig)> {
        self.custom
            .as_ref()?
            .iter()
            .find(|(_, cfg)| cfg.enabled && Self::custom_is_configured(cfg))
            .map(|(name, cfg)| (name.as_str(), cfg))
    }

    /// Whether a custom provider carries enough to be used at all.
    ///
    /// Deliberately minimal: a base URL is the one field without which no
    /// request can be made. Demanding more here would silently drop working
    /// local setups, which need no key.
    fn custom_is_configured(cfg: &ProviderConfig) -> bool {
        cfg.base_url.as_ref().is_some_and(|u| !u.trim().is_empty())
    }

    /// Get a specific custom provider by name (case-insensitive, normalized)
    pub fn custom_by_name(&self, name: &str) -> Option<&ProviderConfig> {
        let normalized = normalize_toml_key(name);
        self.custom.as_ref()?.get(&normalized)
    }

    /// Single source of truth for built-in provider iteration. Both
    /// `active_provider_and_model` (factory routing) and
    /// `resolve_provider_from_config` (display) walk this list, so adding a
    /// new provider field above only needs ONE new entry here — no more
    /// hardcoded if-else ladders silently omitting providers (the bug that
    /// hid `opencode`, `ollama`, `bedrock`, `vertex` from the TUI display
    /// for months).
    ///
    /// Tuple shape: `(session_id, display_name, requires_api_key, &Option<ProviderConfig>)`.
    /// `requires_api_key=false` for CLI providers where `enabled=true`
    /// alone activates them (claude-cli, opencode-cli, codex-cli, codex
    /// OAuth — the latter stores tokens in `~/.opencrabs/auth/`).
    ///
    /// Priority order matches what `factory::create_provider` would pick:
    /// CLI providers first (free, no key), then API providers, with custom
    /// providers handled separately by the caller via `active_custom()`.
    pub(crate) fn provider_registry(
        &self,
    ) -> [(&'static str, &'static str, bool, Option<&ProviderConfig>); 19] {
        [
            // Xiaomi MiMo — keyed (requires_api_key = true): the user supplies
            // an API key from platform.xiaomimimo.com. An enabled-but-keyless
            // section is correctly skipped here so it never becomes a broken
            // default.
            ("xiaomi", "Xiaomi", true, self.xiaomi.as_ref()),
            // CLI providers — enabled flag alone is enough
            ("claude-cli", "Claude CLI", false, self.claude_cli.as_ref()),
            (
                "opencode-cli",
                "OpenCode CLI",
                false,
                self.opencode_cli.as_ref(),
            ),
            ("codex-cli", "Codex CLI", false, self.codex_cli.as_ref()),
            (
                "command-code-cli",
                "Command Code CLI",
                false,
                self.command_code_cli.as_ref(),
            ),
            ("codex", "Codex OAuth", false, self.codex.as_ref()),
            // OpenCode API — OAuth-backed but registered as a regular provider
            ("opencode", "OpenCode", false, self.opencode.as_ref()),
            // API providers — require api_key in addition to enabled
            ("qwen", "Qwen", true, self.qwen.as_ref()),
            ("minimax", "Minimax", true, self.minimax.as_ref()),
            ("zai", "z.ai", true, self.zai.as_ref()),
            ("moonshot", "Moonshot AI", true, self.moonshot.as_ref()),
            ("openrouter", "OpenRouter", true, self.openrouter.as_ref()),
            ("anthropic", "Anthropic", true, self.anthropic.as_ref()),
            ("openai", "OpenAI", true, self.openai.as_ref()),
            ("github", "GitHub Copilot", true, self.github.as_ref()),
            ("gemini", "Google Gemini", true, self.gemini.as_ref()),
            ("ollama", "Ollama", false, self.ollama.as_ref()),
            ("bedrock", "AWS Bedrock", true, self.bedrock.as_ref()),
            ("vertex", "Google Vertex", true, self.vertex.as_ref()),
        ]
    }

    /// Return `(provider_name, default_model)` for the currently active provider,
    /// using the same priority order as `factory::create_provider`.
    ///
    /// Walks `provider_registry()` in priority order and returns the first
    /// entry that is enabled and (if `requires_api_key`) has an API key.
    /// Falls through to the first active custom provider, otherwise
    /// `("none", "none")`.
    /// Has the user actually DECLARED this provider — is there a section for
    /// it in their config?
    ///
    /// Deliberately different from `factory::is_known_provider_name`, which
    /// answers "does this software support such a provider". That is too broad
    /// for deciding whether `<x>/<model>` is a provider prefix: `anthropic` is
    /// both a provider id and an OpenRouter vendor, so the registry answer
    /// routes a valid OpenRouter model id at a provider the user may never
    /// have set up (#939).
    ///
    /// Declared, not enabled: naming a provider explicitly is how a user points
    /// at one that is not currently active, so requiring `enabled` would break
    /// the case the prefix exists for.
    pub fn is_declared(&self, name: &str) -> bool {
        let bare = crate::config::strip_custom_prefix(name).map_or(name, |(_, rest)| rest);
        if self
            .custom
            .as_ref()
            .is_some_and(|m| m.contains_key(bare) || m.contains_key(&normalize_toml_key(bare)))
        {
            return true;
        }
        // Resolve aliases (`claude_cli` -> `claude-cli`) before consulting the
        // registry, which is the single source of truth for what exists.
        let Some(canonical) = crate::utils::providers::find_provider_meta(name).map(|m| m.id)
        else {
            return false;
        };
        self.provider_registry()
            .iter()
            .any(|(id, _, _, cfg)| *id == canonical && cfg.is_some())
    }

    /// Whether the named provider is configured, enabled and has the
    /// credentials to run (#977). Alias resolution mirrors `is_declared`;
    /// health additionally demands `enabled` and a real API key where one
    /// is required. `create_provider_by_name` remains the final arbiter —
    /// this is the cheap pre-filter for resolution ladders.
    pub fn is_healthy(&self, name: &str) -> bool {
        // Custom providers: the factory refuses them without a real key
        // ("requests will fail authentication"), so keyless ≠ healthy.
        let bare = crate::config::strip_custom_prefix(name).map_or(name, |(_, rest)| rest);
        if let Some(customs) = self.custom.as_ref()
            && let Some(cfg) = customs
                .get(bare)
                .or_else(|| customs.get(&normalize_toml_key(bare)))
        {
            return cfg.enabled
                && cfg
                    .api_key
                    .as_deref()
                    .is_some_and(crate::config::stored_key::is_real_key);
        }
        // Known providers: same alias ladder as `is_declared`, plus
        // enabled + key.
        let Some(canonical) = crate::utils::providers::find_provider_meta(name).map(|m| m.id)
        else {
            return false;
        };
        self.provider_registry()
            .iter()
            .any(|(id, _, requires_key, cfg)| {
                *id == canonical
                    && cfg.is_some_and(|c| c.enabled && (!requires_key || c.api_key.is_some()))
            })
    }

    pub fn active_provider_and_model(&self) -> (String, String) {
        for (id, _display, requires_api_key, cfg) in self.provider_registry() {
            if let Some(c) = cfg
                && c.enabled
                && (!requires_api_key || c.api_key.is_some())
            {
                let model = c
                    .default_model
                    .clone()
                    .unwrap_or_else(|| "(default)".to_string());
                return (id.to_string(), model);
            }
        }
        if let Some((name, cfg)) = self.active_custom() {
            let model = cfg
                .default_model
                .clone()
                .unwrap_or_else(|| "(default)".to_string());
            return (format!("custom:{}", name), model);
        }
        ("none".to_string(), "none".to_string())
    }
}

/// Custom deserializer that handles both old flat format `[providers.custom]`
/// and new named map format `[providers.custom.<name>]`.
fn deserialize_custom_providers<'de, D>(
    deserializer: D,
) -> std::result::Result<Option<BTreeMap<String, ProviderConfig>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    use serde::de;

    let value: Option<toml::Value> = Option::deserialize(deserializer)?;
    let Some(value) = value else {
        return Ok(None);
    };

    // Check if there are nested tables (named providers like [providers.custom.nvidia])
    // alongside top-level keys (flat format like [providers.custom] with enabled/api_key).
    // If both exist, extract the flat keys as "default" and parse named tables separately.
    let table = match value.as_table() {
        Some(t) => t,
        None => return Ok(None),
    };

    let flat_keys = ["enabled", "api_key", "base_url", "default_model", "models"];
    let has_flat = flat_keys.iter().any(|k| table.contains_key(*k));
    let has_named = table.values().any(|v| v.is_table());

    if has_flat && has_named {
        // Mixed: flat "default" provider + named providers in same section
        let mut map = BTreeMap::new();
        let mut flat_table = toml::map::Map::new();
        for key in &flat_keys {
            if let Some(v) = table.get(*key) {
                flat_table.insert(key.to_string(), v.clone());
            }
        }
        let default_cfg: ProviderConfig = toml::Value::Table(flat_table)
            .try_into()
            .map_err(de::Error::custom)?;
        map.insert("default".to_string(), default_cfg);
        for (name, val) in table {
            if flat_keys.contains(&name.as_str()) {
                continue;
            }
            if val.is_table() {
                let cfg: ProviderConfig = val.clone().try_into().map_err(de::Error::custom)?;
                map.insert(normalize_toml_key(name), cfg);
            }
        }
        Ok(Some(map))
    } else if has_flat {
        // Pure flat format — wrap as "default"
        let config: ProviderConfig = toml::Value::Table(table.clone())
            .try_into()
            .map_err(de::Error::custom)?;
        let mut map = BTreeMap::new();
        map.insert("default".to_string(), config);
        Ok(Some(map))
    } else {
        // Pure named map format — normalize keys on load
        let raw: BTreeMap<String, ProviderConfig> = toml::Value::Table(table.clone())
            .try_into()
            .map_err(de::Error::custom)?;
        let map: BTreeMap<String, ProviderConfig> = raw
            .into_iter()
            .map(|(k, v)| (normalize_toml_key(&k), v))
            .collect();
        Ok(if map.is_empty() { None } else { Some(map) })
    }
}

/// Fallback provider configuration
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct FallbackProviderConfig {
    /// Enable fallback
    #[serde(default)]
    pub enabled: bool,

    /// Legacy: single fallback provider type (backwards compat)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,

    /// Ordered list of fallback provider names — tried in sequence on failure.
    /// Each name must match a configured provider (e.g. "anthropic", "openrouter").
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub providers: Vec<String>,

    /// Ordered list of provider names to check for `vision_model` before
    /// falling back to the default REGISTRATIONS scan.  Each name must
    /// match a configured provider (e.g. "minimax", "anthropic").
    /// Empty = no override, scan all providers as before.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub vision: Vec<String>,

    /// Ordered list of provider names to try for `generate_image`,
    /// mirroring the `vision` chain but resolved over each provider's
    /// `generation_model` (#1672). The session's current provider is always
    /// tried first; this chain extends the roll, it does not replace it.
    /// Global `[image.generation]` Gemini stays the last resort.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub generation: Vec<String>,
}

/// STT (Speech-to-Text) provider configurations
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct SttProviders {
    /// Groq STT configuration ([providers.stt.groq])
    #[serde(default)]
    pub groq: Option<ProviderConfig>,

    /// Local whisper.cpp STT configuration ([providers.stt.local])
    #[serde(default)]
    pub local: Option<LocalSttConfig>,

    /// OpenAI-compatible STT configuration ([providers.stt.openai_compatible])
    #[serde(default)]
    pub openai_compatible: Option<OpenaiCompatibleSttConfig>,

    /// Voicebox STT configuration ([providers.stt.voicebox])
    #[serde(default)]
    pub voicebox: Option<VoiceboxSttConfig>,

    /// User-defined STT fallback order. Empty/None means "use the default
    /// priority". Each value names a provider: `"voicebox"`,
    /// `"openai_compatible"`, `"groq"`, or `"local"`. When the active
    /// provider fails the dispatcher walks this list in order and tries
    /// each entry that has the credentials/config it needs.
    ///
    /// Mirrors the completion-side `fallback_providers` chain — use it
    /// to codify "if my local voicebox is down, try Groq, then OpenAI"
    /// without having to manually swap providers in the TUI on every
    /// outage.
    #[serde(default)]
    pub fallback_chain: Option<Vec<String>>,
}

/// OpenAI-compatible STT configuration
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct OpenaiCompatibleSttConfig {
    #[serde(default)]
    pub enabled: bool,
    /// Base URL (e.g. "http://localhost:11434" or "https://api.groq.com/openai")
    #[serde(default)]
    pub base_url: Option<String>,
    /// Model name (e.g. "whisper-large-v3-turbo")
    #[serde(default)]
    pub model: Option<String>,
    /// API key
    #[serde(default)]
    pub api_key: Option<String>,
}

/// Voicebox STT configuration
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VoiceboxSttConfig {
    #[serde(default)]
    pub enabled: bool,
    /// Base URL (e.g. "http://localhost:8000")
    #[serde(default = "default_voicebox_url")]
    pub base_url: String,
}

impl Default for VoiceboxSttConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            base_url: default_voicebox_url(),
        }
    }
}

fn default_voicebox_url() -> String {
    "http://localhost:8000".to_string()
}

/// Local STT (whisper.cpp) configuration
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LocalSttConfig {
    /// Whether local STT is enabled
    #[serde(default)]
    pub enabled: bool,

    /// Model preset (e.g. "local-tiny", "local-base", "local-small", "local-medium")
    #[serde(default = "default_local_stt_model")]
    pub model: String,
}

impl Default for LocalSttConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            model: default_local_stt_model(),
        }
    }
}

/// TTS (Text-to-Speech) provider configurations
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct TtsProviders {
    /// OpenAI TTS configuration ([providers.tts.openai])
    #[serde(default)]
    pub openai: Option<ProviderConfig>,

    /// Local Piper TTS configuration ([providers.tts.local])
    #[serde(default)]
    pub local: Option<LocalTtsConfig>,

    /// OpenAI-compatible TTS configuration ([providers.tts.openai_compatible])
    #[serde(default)]
    pub openai_compatible: Option<OpenaiCompatibleTtsConfig>,

    /// Voicebox TTS configuration ([providers.tts.voicebox])
    #[serde(default)]
    pub voicebox: Option<VoiceboxTtsConfig>,

    /// User-defined TTS fallback order. Empty/None means "use the default
    /// priority". Each value names a provider: `"voicebox"`,
    /// `"openai_compatible"`, `"openai"`, or `"local"`. When the active
    /// provider fails the dispatcher walks this list in order and tries
    /// each entry that has the credentials/config it needs.
    ///
    /// Mirrors the STT-side `fallback_chain` so the user can codify
    /// "if my local voicebox is down, try OpenAI TTS, then Piper" in
    /// one place.
    #[serde(default)]
    pub fallback_chain: Option<Vec<String>>,
}

/// OpenAI-compatible TTS configuration
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct OpenaiCompatibleTtsConfig {
    #[serde(default)]
    pub enabled: bool,
    /// Base URL (e.g. "http://localhost:11434")
    #[serde(default)]
    pub base_url: Option<String>,
    /// Model name (e.g. "gpt-4o-mini-tts")
    #[serde(default)]
    pub model: Option<String>,
    /// Voice name (e.g. "echo")
    #[serde(default)]
    pub voice: Option<String>,
    /// API key
    #[serde(default)]
    pub api_key: Option<String>,
}

/// Voicebox TTS configuration
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VoiceboxTtsConfig {
    #[serde(default)]
    pub enabled: bool,
    /// Base URL (e.g. "http://localhost:8000")
    #[serde(default = "default_voicebox_url")]
    pub base_url: String,
    /// Voice profile ID for synthesis
    #[serde(default)]
    pub profile_id: String,
    /// TTS engine (e.g. "kokoro", "qwen", "qwen_custom_voice")
    #[serde(default)]
    pub engine: String,
}

impl Default for VoiceboxTtsConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            base_url: default_voicebox_url(),
            profile_id: String::new(),
            engine: String::new(),
        }
    }
}

/// Local TTS (Piper) configuration
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LocalTtsConfig {
    /// Whether local TTS is enabled
    #[serde(default)]
    pub enabled: bool,

    /// Piper voice name (default: "ryan")
    #[serde(default = "default_local_tts_voice")]
    pub voice: String,
}

impl Default for LocalTtsConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            voice: default_local_tts_voice(),
        }
    }
}

/// Web Search provider configurations
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct WebSearchProviders {
    /// EXA search configuration
    #[serde(default)]
    pub exa: Option<ProviderConfig>,

    /// Brave search configuration
    #[serde(default)]
    pub brave: Option<ProviderConfig>,

    /// Serper (Google SERP) search configuration (#1731)
    #[serde(default)]
    pub serper: Option<ProviderConfig>,
}

/// Image provider configurations (e.g. Gemini for generation/vision)
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ImageProviders {
    /// Google Gemini image configuration
    #[serde(default)]
    pub gemini: Option<ProviderConfig>,
}

/// Individual provider configuration
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ProviderConfig {
    /// Provider enabled
    #[serde(default = "default_enabled")]
    pub enabled: bool,

    /// API key (will be loaded from env or secrets)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub api_key: Option<String>,

    /// API base URL override
    #[serde(skip_serializing_if = "Option::is_none")]
    pub base_url: Option<String>,

    /// Default model to use
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default_model: Option<String>,

    /// Available models for this provider (can be updated at runtime)
    #[serde(default)]
    pub models: Vec<String>,
    /// When true on the ACTIVE default provider's section, a config reload
    /// pushes this section's default pair to every non-archived session,
    /// overriding their stored pairs (#466). Absent or false keeps the
    /// post-#379 isolation: defaults apply to new sessions only.
    #[serde(default)]
    pub force_default: bool,

    /// Vision-capable model to use when the default model doesn't support images.
    /// When set and images are present, the provider swaps to this model for that
    /// request only (e.g. `vision_model = "MiniMax-Text-01"` for MiniMax M2.7).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub vision_model: Option<String>,

    /// Image-generation model override for this provider.
    ///
    /// Wins over the global `image.generation.model` when the active
    /// session's provider has it set. Lets users point `generate_image`
    /// at an alternative without leaving the TUI — e.g.
    /// `generation_model = "imagen-4.0-generate-001"` on the Gemini
    /// provider, or `generation_model = "black-forest-labs/flux-1.1-pro"`
    /// on an OpenRouter / OpenAI-compatible provider that exposes the
    /// `/v1/images/generations` endpoint.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub generation_model: Option<String>,

    /// Context window size in tokens for this provider's model.
    /// Used by auto-compaction to know when to summarize history.
    /// Essential for custom/local providers whose models aren't recognized by name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_window: Option<u32>,

    /// Endpoint type for providers with multiple API modes (e.g. zhipu: "api" or "coding")
    #[serde(skip_serializing_if = "Option::is_none")]
    pub endpoint_type: Option<String>,

    /// Kimi Code subscription-plan tier (`moderato`, `allegretto`, `allegro`,
    /// `vivace`). Only meaningful for a provider pointed at the Kimi Coding
    /// endpoint. When set and `context_window` is unset, the tier derives the
    /// auto-compaction context window (256K on moderato, up to 1M on
    /// allegretto and above); an explicit `context_window` always wins.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub plan: Option<String>,

    /// Reasoning control, resolved per family: Kimi (`max` on K3, `on`/`off`
    /// on K2.x), qwen rungs, DeepSeek / GLM-5.3+ `low | high | max` (a rung
    /// from another family is mapped and logged, see `glm_reasoning`).
    /// Applied only when the active model accepts it; otherwise a no-op.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<String>,

    /// TTS voice name (e.g. "echo") — only used by TTS providers
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub voice: Option<String>,

    /// TTS model override (e.g. "gpt-4o-mini-tts") — only used by TTS providers
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,

    /// Thinking-mode switch for reasoning-capable models.
    ///
    /// Two different pathways honour this flag:
    /// - **DashScope Qwen** (`[providers.qwen]`) — inserted at the top
    ///   level of the request body so the gateway enables Qwen3's hybrid
    ///   reasoning mode. Unset / false keeps the model in fast mode.
    /// - **Local providers** (custom providers whose `base_url` points at
    ///   `localhost`, `*.local`, or an RFC1918 private IP — i.e. a
    ///   self-hosted llama.cpp / MLX / LM Studio / Ollama server) —
    ///   wrapped into `chat_template_kwargs: {"enable_thinking": X}`,
    ///   matching what `llama-server --jinja --chat-template-kwargs`
    ///   does. For local providers the default is `true` (Unsloth's
    ///   default behaviour — letting Qwen/Kimi/DeepSeek templates render
    ///   `<tool_call>` tags correctly); set `enable_thinking = false` in
    ///   the custom provider config to force non-thinking fast mode.
    ///
    /// Cloud providers that aren't Qwen ignore this flag entirely.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enable_thinking: Option<bool>,

    /// OpenRouter response caching — add `X-OpenRouter-Cache: true` header
    /// to eligible requests. Cached identical requests return in milliseconds
    /// with zero tokens billed. Only effective for OpenRouter endpoints.
    /// Default: false (opt-in).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_enabled: Option<bool>,

    /// Cache TTL in seconds for OpenRouter response caching (1-86400).
    /// Default: 300 (5 minutes). Only used when cache_enabled is true.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_ttl: Option<u32>,

    /// Non-streaming request ceiling, in seconds, for this provider. Covers
    /// calls that buffer a whole body: title generation, compaction, `/models`,
    /// the TUI dialogs. Overrides the default 300s.
    ///
    /// It has NO effect on streaming. Streams run on a client built without a
    /// total timeout, so a healthy long turn is never cut by a wall clock
    /// (#1687); the only stream timer is `stream_idle_timeout_secs`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_secs: Option<u64>,

    /// Inter-chunk streaming inactivity timeout in seconds.
    /// Overrides the default 20s idle timeout for remote streams (or 3600s for local/CLI).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stream_idle_timeout_secs: Option<u64>,

    // ---- retry overrides (#346) -------------------------------------------
    // Each key left unset falls through to the global `[retry]` section,
    // then to the built-in family preset / default.
    /// Maximum in-place retry attempts for this provider. `0` disables
    /// retries entirely. Overrides `[retry].max_attempts`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_max_attempts: Option<u32>,

    /// Seconds before the first retry. Overrides `[retry].initial_delay_secs`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_initial_delay_secs: Option<f64>,

    /// Ceiling for the exponential backoff, in seconds.
    /// Overrides `[retry].max_delay_secs`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_max_delay_secs: Option<f64>,

    /// Backoff multiplier. Overrides `[retry].backoff_multiplier`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_backoff_multiplier: Option<f64>,

    /// Jitter fraction. Overrides `[retry].jitter`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_jitter: Option<f64>,

    /// Aggregator opt-in (#346). When true, a HARD quota / billing 429 —
    /// normally non-retryable so the request rolls straight to the fallback
    /// chain (#952) — gets a small BOUNDED number of in-place attempts
    /// first.
    ///
    /// Set this only on a provider that fronts several upstream accounts
    /// (an aggregator / relay): the cap behind the 429 belongs to ONE
    /// upstream key, and the same request may be served by another seconds
    /// later. On a direct provider the cap is terminal and retrying only
    /// burns the budget against a wall. Default false = #952 behaviour.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_quota_exhausted: Option<bool>,

    /// Thinking-loop guard ceiling in seconds, for this provider. Overrides
    /// `[agent] thinking_loop_timeout_secs` (default 600).
    ///
    /// Unlike the two transport clocks above, `0` here is a VALUE, not a typo:
    /// it disables the guard for this provider. The guard is a prompt to the
    /// model ("you narrated work without calling a tool"), not a verdict on the
    /// connection, and a provider that legitimately needs longer to reach its
    /// first tool call is silenced by setting this to `0` rather than by
    /// guessing a bigger number (#1690).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking_loop_timeout_secs: Option<u64>,
}

fn default_enabled() -> bool {
    true
}

/// How much of the image the pre-migration integrity check reads (#835).
///
/// The check runs on the startup path, ahead of `VACUUM INTO`, and its only job
/// is to make a torn image refuse *legibly* before anything writes. A full
/// `PRAGMA integrity_check` walks every page: on the ops image (3.7 GiB,
/// 975,813 pages) that is roughly 33 minutes per boot, and it is a second read
/// of a file `VACUUM INTO` reads anyway.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PreflightMode {
    /// Validate the SQLite header only: O(1), a 101-byte read. `VACUUM INTO`
    /// stays the full-page probe, and corruption it finds is reported as the
    /// integrity refusal rather than as a snapshot failure.
    #[default]
    Header,
    /// Header validation plus a full `PRAGMA integrity_check` page walk.
    /// Forensic use: costs one complete read of the database on every boot
    /// that needs a snapshot.
    Full,
    /// Skip the preflight entirely. `VACUUM INTO` still probes every page
    /// before any migration writes.
    Off,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DatabaseConfig {
    /// Path to SQLite database file
    #[serde(default = "default_db_path")]
    pub path: PathBuf,

    /// How thoroughly to check the image before a pre-migration snapshot
    /// (#835). `header` is the default and the fast path, `full` restores the
    /// old `PRAGMA integrity_check` behaviour, `off` skips the check.
    #[serde(default)]
    pub preflight: PreflightMode,
}

impl Default for DatabaseConfig {
    fn default() -> Self {
        Self {
            path: default_db_path(),
            preflight: PreflightMode::default(),
        }
    }
}

fn default_db_path() -> PathBuf {
    opencrabs_home().join("opencrabs.db")
}

/// Expand leading `~` or `~/` in a path to the actual home directory.
fn expand_tilde(p: &Path) -> PathBuf {
    if let Ok(rest) = p.strip_prefix("~") {
        dirs::home_dir()
            .unwrap_or_else(|| PathBuf::from("."))
            .join(rest)
    } else {
        p.to_path_buf()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LoggingConfig {
    /// Log level (trace, debug, info, warn, error)
    #[serde(default = "default_log_level")]
    pub level: String,

    /// Log to file
    #[serde(default)]
    pub file: Option<PathBuf>,
}

impl Default for LoggingConfig {
    fn default() -> Self {
        Self {
            level: default_log_level(),
            file: None,
        }
    }
}

fn default_log_level() -> String {
    "info".to_string()
}

impl Default for Config {
    fn default() -> Self {
        Self {
            provider_registry: ProviderRegistryConfig::default(),
            database: DatabaseConfig::default(),
            logging: LoggingConfig {
                level: default_log_level(),
                file: None,
            },
            debug: DebugConfig::default(),
            tui: TuiConfig::default(),
            providers: ProviderConfigs::default(),
            channels: ChannelsConfig::default(),
            agent: AgentConfig::default(),
            daemon: DaemonConfig::default(),
            a2a: A2aConfig::default(),
            image: ImageConfig::default(),
            cron: CronConfig::default(),
            memory: MemoryConfig::default(),
            decisions: DecisionsConfig::default(),
            brain: BrainConfig::default(),
            browser: BrowserConfig::default(),
            doctor: DoctorConfig::default(),
            retry: RetrySection::default(),
            features: FeaturesConfig::default(),
        }
    }
}

pub(crate) mod io;
pub use io::*;
// Private keys helpers used by the loader submodule (sibling of `io`).
pub(crate) use io::{load_keys_from_file, merge_channel_keys};
mod loader;
pub use loader::*;
mod voice_port;
