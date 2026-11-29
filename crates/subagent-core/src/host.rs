//! Everything the sub-agent runtime needs from its host, and nothing more.
//!
//! The runtime half of the sub-agent system is 4,012 lines that depend on the
//! binary at exactly **five** kinds of site: where its home directory is, how
//! long records are retained, how many children may live at once, whether the
//! process is shutting down, and how a result is delivered to a session. Each
//! one used to be a direct `crate::` reach, which is what made the module
//! impossible to compile outside the binary.
//!
//! Inverting them through one trait is the whole point of the crate: the
//! runtime names `Host`, never `Config::current()`, never `deliver_to_session`.
//!
//! ## Why a global install rather than a parameter
//!
//! Threading `Arc<dyn Host>` through 4,000 lines would touch every signature
//! in the module and make the extraction a rewrite rather than a move. The
//! binary already has a process-wide configuration mirror — `Config::current()`
//! — and the runtime already reads it that way, from anywhere, without a
//! parameter. `install_host` mirrors that pattern exactly: one `OnceLock`, set
//! once at boot, read by the same call sites that used to reach for the
//! binary's globals. The dependency direction flips; the call shapes do not.
//!
//! ## Failure mode
//!
//! `host()` panics if nothing installed one. That is deliberate and matches
//! the binary's own behaviour: every caller of these capabilities runs inside
//! a process that has already booted. A silent fallback would be worse — it
//! would let a test pass against a home directory nobody chose.

use std::path::PathBuf;
use std::sync::{Arc, OnceLock};

/// Where the host says the runtime should keep its files.
///
/// The binary resolves this through its profile machinery; a test harness
/// points it at a temp dir. The runtime only ever appends its own known
/// subpaths (`tmp/detached`, `tmp/runs`, `worktrees`) to it.
pub type HomeDir = PathBuf;

/// A message the runtime wants delivered to a session.
///
/// The runtime builds these; only the host knows how to route one (the binary
/// resolves channel ownership, redirects to an occupant, and frames
/// provenance). Kept as opaque payload here so the runtime can produce a
/// receipt without naming the binary's `QueuedUserMessage` builder chain.
#[derive(Debug, Clone)]
pub struct Delivery {
    /// The session the runtime wants to reach.
    pub session_id: String,
    /// Whether the delivery should interrupt the target's turn.
    pub interrupt: bool,
    /// Full text injected into the target's LLM context for the turn.
    pub context_text: String,
    /// What persists to the DB and shows in session history.
    pub display_text: String,
    /// What persists when it must be richer than `display_text` (#1024).
    ///
    /// A sub-agent's completion report is context-only: the model sees it for
    /// one turn and history keeps the bare tag, so any compaction erases the
    /// result from the parent's view while it sits intact on disk. This carries
    /// the bounded, self-describing record instead. `None` = persist
    /// `display_text`.
    pub history_text: Option<String>,
}

/// What happened to a [`Delivery`].
///
/// Mirrors the host's own four-way verdict rather than collapsing to a bool:
/// "parked for a channel that has not claimed the session yet" and "nowhere to
/// go" are different outcomes with different log lines and different meanings
/// to the parent waiting on the result. A bool would make them
/// indistinguishable and silently drop the warning.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeliveryOutcome {
    /// Handed to the surface that owns the session, or to the local one.
    Delivered,
    /// Held for a channel that has not claimed the session yet. Not lost.
    Parked,
    /// Nothing can receive it at this instant. Persisted as a durable twin, but
    /// the immediate verdict is that it did not land.
    NoRoute,
    /// The target is mid-turn and the caller did not ask to interrupt.
    ///
    /// `redirected_to` names the occupant that is mid-turn when the refusal
    /// followed a channel redirect — the message WOULD have gone there.
    RefusedInFlight { redirected_to: Option<String> },
    /// The target no longer owns its channel; a different session now occupies
    /// it, so the message was REDIRECTED there and **was** delivered.
    ///
    /// Kept distinct from [`Self::Delivered`] because the intended recipient
    /// never got it: a caller that logged this as a plain delivery would hide
    /// the fact that the parent was replaced mid-run.
    Redirected { to: String },
}

/// The capabilities the runtime needs from its host.
///
/// Deliberately small: each method is a site class the runtime actually
/// reaches, measured across the whole module. Adding one means the runtime
/// gained a new dependency on the binary, which is a boundary regression to
/// argue about rather than a method to append quietly.
pub trait Host: Send + Sync {
    /// Base directory for runtime files. The runtime appends its own subpaths.
    fn home(&self) -> HomeDir;

    /// Retention for detached **command** records, in days. `0` = keep forever.
    ///
    /// Separate from [`Self::agent_retention_days`] on purpose: the two windows
    /// are load-bearing and deliberately different — a command record read once
    /// and an agent record read on revival age out on their own schedules, and
    /// collapsing them into one number is the drift `stale_windows_from_config`
    /// exists to prevent.
    fn command_retention_days(&self) -> u32;

    /// Retention for **agent** records, in days. `0` = keep forever.
    fn agent_retention_days(&self) -> u32;

    /// Upper bound on simultaneously live children.
    fn max_live_children(&self) -> usize;

    /// Whether the process is on its way down. Read at a round boundary to
    /// distinguish a child cancelled by shutdown from one cancelled by its
    /// parent — the two are otherwise identical in state.
    fn is_shutting_down(&self) -> bool;

    /// Deliver a message to a session, reporting which of the four outcomes
    /// occurred.
    fn deliver(&self, delivery: Delivery) -> DeliveryOutcome;
}

static HOST: OnceLock<Arc<dyn Host>> = OnceLock::new();

/// Install the process-wide host. Call once, at boot, before any sub-agent
/// work begins.
///
/// Returns `Err` if a host was already installed, carrying the value that is
/// already live: a second install is a boot-ordering bug, and silently
/// ignoring it would hide which one actually took effect.
pub fn install_host(host: Arc<dyn Host>) -> Result<(), Arc<dyn Host>> {
    HOST.set(host)
}

/// Fallback used when no host was installed.
///
/// Deliberately **not** the live home directory. A test that forgets to install
/// a host must not rewrite the user's real records — that is the failure mode
/// where a leaking test disables someone's voice settings and leaves no
/// fingerprint (#1399). Pointing at a process-scoped temp dir makes an
/// uninstalled host harmless instead of destructive, while the `error!` below
/// makes it loud enough to find.
struct FallbackHost;

impl Host for FallbackHost {
    fn home(&self) -> HomeDir {
        std::env::temp_dir().join("opencrabs-no-host-installed")
    }
    fn command_retention_days(&self) -> u32 {
        7
    }
    fn agent_retention_days(&self) -> u32 {
        7
    }
    fn max_live_children(&self) -> usize {
        1
    }
    fn is_shutting_down(&self) -> bool {
        false
    }
    fn deliver(&self, _delivery: Delivery) -> DeliveryOutcome {
        DeliveryOutcome::NoRoute
    }
}

/// The installed host, or a safe fallback that writes only to a temp dir.
///
/// Every runtime entry point runs inside a booted process, so a real boot
/// always installs first. When nothing did — a unit test, a standalone harness,
/// or a genuine boot-ordering bug — this returns [`FallbackHost`] and logs an
/// error rather than panicking: a panic inside a spawned task surfaces as an
/// opaque join error, whereas an `error!` line names the defect.
pub fn host() -> &'static Arc<dyn Host> {
    // The fallback lives in its OWN slot and never populates `HOST`: a boot
    // that installs a real host AFTER a first read must still take effect.
    // Caching the fallback into `HOST` would make that install fail and leave
    // the process on temp-dir records for its whole life.
    static FALLBACK: OnceLock<Arc<dyn Host>> = OnceLock::new();

    if let Some(installed) = HOST.get() {
        return installed;
    }
    FALLBACK.get_or_init(|| {
        tracing::error!(
            "subagent_core::install_host was never called — falling back to a temp-dir host. \
             Runtime records are NOT in the profile home. This is a boot-ordering bug."
        );
        Arc::new(FallbackHost)
    })
}

/// Whether a host has been installed. For tests that need to decide whether
/// they may call [`host`].
pub fn is_installed() -> bool {
    HOST.get().is_some()
}
