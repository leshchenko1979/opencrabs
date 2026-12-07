//! Background maintenance service (#241).
//!
//! Coordinates periodic database and memory maintenance:
//! - Sub-agent session TTL expiration and plan file pruning
//! - Memory store GC: orphan vector embeddings, unreferenced content chunks, stale symbols/call_edges
//! - Periodic SQLite `VACUUM` on `memory.db` and `opencrabs.db`

use anyhow::{Context, Result};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use crate::db::MaintenanceKnobs;
use crate::services::context::ServiceContext;
use crate::services::session::SessionService;
use crate::utils::scope::PriorityClass;

/// Set while a maintenance sweep is running, so concurrent ticks skip.
static RUNNING_MAINTENANCE: AtomicBool = AtomicBool::new(false);

/// Spawned-once guard for the memory reclaim ticker (#522).
static MEMORY_RECLAIM_SPAWNED: AtomicBool = AtomicBool::new(false);

/// Set when the startup sub-agent catch-up has pruned for this boot, so the
/// first 24 h sweep does not repeat the same prune (#842).
///
/// `subagent_session_ttl_days` had TWO schedulers pruning the same table — a
/// startup catch-up in `cli::ui` and the sweep. Under restart churn only the
/// startup leg ever ran, so the sweep's copy was dead weight; under a
/// long-lived daemon both ran and the same row set was enumerated twice a day.
/// The startup leg still exists (a daemon that never survives 24 h would
/// otherwise never prune at all), but it now records that it ran, and the
/// sweep's first cycle after a boot hands the work back to it.
static SUBAGENT_CATCHUP_DONE: AtomicBool = AtomicBool::new(false);

/// Record that the startup sub-agent catch-up pruned for this boot (#842).
pub(crate) fn note_subagent_catchup_done() {
    SUBAGENT_CATCHUP_DONE.store(true, Ordering::Release);
}

/// Consume the catch-up flag: `true` exactly once after a startup catch-up.
///
/// Swapping rather than reading is what makes the handover one-shot — the
/// first sweep after a boot skips its copy, every later sweep owns the prune
/// again.
pub(crate) fn take_subagent_catchup() -> bool {
    SUBAGENT_CATCHUP_DONE.swap(false, Ordering::AcqRel)
}

/// When the reclaim first became due and was deferred, so the starvation cap
/// has a start point. `None` while nothing is owed (#522).
static RECLAIM_DEBT_SINCE: Mutex<Option<Instant>> = Mutex::new(None);

/// How often the memory reclaim ticker wakes (#522).
pub const MEMORY_RECLAIM_TICK: Duration = Duration::from_secs(300);

/// Post-boot warmup before the first 24 h sweep (#273).
///
/// Startup and the first tool calls must not compete with housekeeping, so the
/// sweep waits 30 min before its first attempt.
pub const SWEEP_WARMUP: Duration = Duration::from_secs(1800);

/// Delay before the detached startup sub-agent prune may begin (#1203).
///
/// The prune is spawned off the boot thread (#1200), but spawning it is not the
/// same as letting it run: the boot path is itself writing (restart recovery,
/// `pending_requests`), and WAL admits one writer. Started at once, the prune's
/// 11 DELETEs per session across N sessions held the write lock long enough
/// that the boot path burned its whole 30 s `busy_timeout` and failed with
/// `database is locked` — which **disables restart recovery for that run**, so
/// interrupted turns from the previous run are not resumed. Measured on `ops`
/// 2026-12-07 across 7 boots: 0 occurrences in the 3 boots before the detach,
/// 4 boots of `Failed to purge` after, and `restart recovery DISABLED` in 3 of
/// them, the last 30.5 s after its prune warn (exactly the timeout).
///
/// The wait is generous because it costs nothing: this leg is the CATCH-UP
/// sweep for a daemon that never survives 24 h (#842), and its flag is not
/// consumed until [`SWEEP_WARMUP`] (1800 s), so 180 s still finishes first by
/// an order of magnitude. A slow profile needs it: `default` took 2m47s to
/// reach Telegram on a cold disk.
pub const SUBAGENT_PRUNE_WARMUP: Duration = Duration::from_secs(180);

/// How often the 24 h sweep wakes once it has run (#844).
///
/// This was a bare `86400` at the spawn call site in `cli::ui`, i.e. the
/// sweep's own period lived outside the module that owns the sweep. It belongs
/// beside the other timings so [`MaintenanceTiming`] can enforce the ordering
/// between them.
pub const SWEEP_INTERVAL: Duration = Duration::from_secs(86_400);

/// Extra delay the reclaim ticker adds to [`SWEEP_WARMUP`] before its first
/// tick (#840).
///
/// Both loops are spawned from the same bootstrap, so equal warmups make their
/// first wake simultaneous BY CONSTRUCTION — measured on `ops`: 32 µs apart,
/// the ticker took the shared single-flight permit first, and the sweep
/// skipped. Offsetting the ticker past the sweep is the structural fix; it
/// also decides the winner deterministically rather than by a race:
///
/// - the SWEEP goes first, because losing costs it a whole sweep (every prune,
///   both vacuums and the memory GC live inside it), while the ticker's loss
///   costs one 300 s tick that it retries on its own interval;
/// - the ticker still lands inside the sweep's first window often enough to be
///   deferred once, which is harmless — `reclaim_once` re-arms its own debt and
///   the next tick picks it up.
pub const RECLAIM_WARMUP_OFFSET: Duration = Duration::from_secs(150);

/// How long the fleet must be quiet before a reclaim tick may run (#522).
pub const MEMORY_RECLAIM_QUIET_FOR: Duration = Duration::from_secs(60);

/// Hard cap on how long a reclaim may be deferred by continuous activity
/// (#522). Past this the batch runs anyway, so a chat that is never quiet
/// cannot starve the reclaim — the arm that makes the gate safe to ship.
pub const MEMORY_RECLAIM_MAX_DELAY: Duration = Duration::from_secs(1800);

/// How soon the 24 h sweep retries after it lost the single-flight permit
/// (#838).
///
/// #840 removed the STRUCTURAL collision — the two loops no longer wake
/// together, because the ticker's warmup is [`SWEEP_WARMUP`] +
/// [`RECLAIM_WARMUP_OFFSET`] while the sweep's is [`SWEEP_WARMUP`]. This retry
/// is the safety net for the residual case: a tick that fires while a long
/// sweep (vacuums, memory GC) is still holding the permit.
///
/// Waiting the full interval after a skip would cost a whole day of
/// housekeeping — measured on `ops`, 32 µs apart, no sweep for that
/// incarnation — so a contended start retries on this short interval instead.
///
/// MUST stay strictly BELOW [`MEMORY_RECLAIM_TICK`]. A retry equal to the tick
/// is phase-locked to it: the sweep wakes exactly when the ticker does, loses
/// the same race, and retries into the same collision forever — measured on
/// `ops` at 300 s, losing at 05:11:42 and 05:16:42 (425 µs and 960 µs behind).
/// Retrying faster than the ticker guarantees attempts that land BETWEEN
/// ticks, where the permit is free. A test in
/// `src/tests/memory_maintenance_test.rs` pins the inequality.
pub const MAINTENANCE_CONTENDED_RETRY: Duration = Duration::from_secs(60);

/// How a sweep attempt ended, as far as the 24 h loop cares (#843).
///
/// The loop's only decision is how long to wait next, and these are the three
/// outcomes that change the answer. Without this split a failed run and a
/// completed run were indistinguishable — the error arm fell through to the
/// full interval and the retention knobs silently stopped working for a day.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SweepOutcome {
    /// The sweep ran to completion.
    Ran,
    /// The permit was held, so nothing ran (#838).
    Skipped,
    /// The sweep ran (or tried to) and at least one leg failed (#843).
    Failed,
}

/// How many consecutive failures retry on the short interval before the loop
/// gives up and waits the full one (#843).
///
/// A persistently broken sweep — a locked DB, a full disk, a failing vacuum —
/// must not hot-loop against the very database it is failing on. After this
/// many consecutive short retries the loop returns to the configured interval
/// and tries again there, which still surfaces the failure on every attempt.
pub const MAX_CONSECUTIVE_FAILURE_RETRIES: u32 = 3;

/// Every timing value the maintenance scheduler depends on, in ONE place, with
/// the ordering between them enforced by construction (#844).
///
/// The values were previously five independent constants, and nothing checked
/// how they related. That gap is not hypothetical: #838 was exactly an ordering
/// violation — a contended retry equal to the reclaim tick made the sweep
/// phase-locked to the ticker, so every retry re-collided with the wake that
/// had just starved it and housekeeping was lost for a whole incarnation.
/// #840 was the same class one step earlier: equal warmups made both loops
/// reach the shared permit in the same microsecond.
///
/// So the constructor does not merely store the numbers, it refuses an
/// arrangement that cannot work:
///
/// - `contended_retry < reclaim_tick` — a retry at or above the tick is
///   phase-locked to it and re-collides forever (#838);
/// - `reclaim_tick < sweep_interval` — the ticker must tick several times per
///   sweep period, or "retry sooner" has nothing sooner to retry into;
/// - `reclaim_warmup_offset > 0` — the ticker must NOT share the sweep's first
///   wake instant (#840).
///
/// Panics rather than returns an error: these are compile-time-shaped facts
/// about constants, and a violation is a coding error that must never reach a
/// running daemon.
#[derive(Debug, Clone, Copy)]
pub struct MaintenanceTiming {
    contended_retry: Duration,
    reclaim_tick: Duration,
    sweep_interval: Duration,
    sweep_warmup: Duration,
    reclaim_warmup_offset: Duration,
}

impl MaintenanceTiming {
    /// Build a timing set, asserting the ordering that makes it workable.
    ///
    /// # Panics
    ///
    /// If `contended_retry >= reclaim_tick` (#838), if
    /// `reclaim_tick >= sweep_interval`, or if `reclaim_warmup_offset` is zero
    /// (#840).
    pub fn new(
        contended_retry: Duration,
        reclaim_tick: Duration,
        sweep_interval: Duration,
        sweep_warmup: Duration,
        reclaim_warmup_offset: Duration,
    ) -> Self {
        assert!(
            contended_retry < reclaim_tick,
            "#838: contended retry ({contended_retry:?}) must be strictly shorter than \
             the reclaim tick ({reclaim_tick:?}), or the sweep is phase-locked to the \
             ticker and re-collides with the wake that starved it"
        );
        assert!(
            reclaim_tick < sweep_interval,
            "the reclaim tick ({reclaim_tick:?}) must be shorter than the sweep \
             interval ({sweep_interval:?}), or a contended retry has no free window \
             to land in"
        );
        assert!(
            !reclaim_warmup_offset.is_zero(),
            "#840: a zero warmup offset restores the simultaneous first wake that let \
             the ticker take the shared permit every boot"
        );
        Self {
            contended_retry,
            reclaim_tick,
            sweep_interval,
            sweep_warmup,
            reclaim_warmup_offset,
        }
    }

    /// How soon a sweep retries after losing the permit or failing (#838, #843).
    pub fn contended_retry(&self) -> Duration {
        self.contended_retry
    }

    /// The memory reclaim ticker's period (#522).
    pub fn reclaim_tick(&self) -> Duration {
        self.reclaim_tick
    }

    /// The sweep's period once it has run (#844).
    pub fn sweep_interval(&self) -> Duration {
        self.sweep_interval
    }

    /// Post-boot wait before the sweep's first attempt (#273).
    pub fn sweep_warmup(&self) -> Duration {
        self.sweep_warmup
    }

    /// Post-boot wait before the reclaim ticker's first tick (#840).
    ///
    /// Always strictly longer than [`Self::sweep_warmup`], so the sweep reaches
    /// the permit first by construction rather than by luck.
    pub fn reclaim_warmup(&self) -> Duration {
        self.sweep_warmup + self.reclaim_warmup_offset
    }
}

impl Default for MaintenanceTiming {
    fn default() -> Self {
        Self::new(
            MAINTENANCE_CONTENDED_RETRY,
            MEMORY_RECLAIM_TICK,
            SWEEP_INTERVAL,
            SWEEP_WARMUP,
            RECLAIM_WARMUP_OFFSET,
        )
    }
}

/// Delay before the next 24 h sweep attempt (#838, #843).
///
/// A run that never happened (permit held by the reclaim ticker) must not cost
/// the full interval; neither must a run that failed. `consecutive_failures`
/// is the count ALREADY retried, so a broken sweep escalates back to the
/// configured interval instead of spinning.
///
/// Pure, so every branch is pinable without a clock or a process-global flag.
pub fn next_sweep_delay(
    outcome: SweepOutcome,
    consecutive_failures: u32,
    timing: &MaintenanceTiming,
) -> Duration {
    match outcome {
        SweepOutcome::Ran => timing.sweep_interval(),
        SweepOutcome::Skipped => timing.contended_retry(),
        SweepOutcome::Failed if consecutive_failures < MAX_CONSECUTIVE_FAILURE_RETRIES => {
            timing.contended_retry()
        }
        SweepOutcome::Failed => timing.sweep_interval(),
    }
}

/// Summary report of a maintenance run.
#[derive(Debug, Clone, Default)]
pub struct MaintenanceReport {
    /// `true` when the sweep never ran because another maintenance run held
    /// the single-flight permit (#838). The caller must retry on a short
    /// interval rather than the full one, and it must be able to tell this
    /// apart from a real sweep that simply found nothing to prune.
    pub skipped: bool,
    /// How many legs of the sweep failed (#843).
    ///
    /// The legs are best-effort — one failing prune must not cost the others —
    /// but a sweep whose legs ALL failed is not the same event as a sweep that
    /// found nothing, and before this counter existed the loop could not tell
    /// them apart and slept a full day on a broken sweep.
    pub failed_legs: usize,
    /// Number of expired sub-agent sessions pruned.
    pub subagents_pruned: usize,
    /// Number of expired messages pruned (#278).
    pub messages_pruned: usize,
    /// Number of `feedback_ledger` rows pruned (#836).
    pub feedback_ledger_pruned: usize,
    /// Number of `feedback_ledger` `tool_success` rows pruned (#1077).
    ///
    /// A field of its own, never folded into [`Self::feedback_ledger_pruned`]:
    /// the two windows are independently configured, so the log has to say
    /// which leg removed what. `0` means either the leg is disabled (its window
    /// is unset) or the uniform leg had already taken the rows.
    pub feedback_ledger_success_pruned: usize,
    /// Number of `usage_ledger` rows pruned (#1076).
    pub usage_ledger_pruned: usize,
    /// Number of aged-out detached-work status files removed (#1081).
    ///
    /// Counted here rather than logged from the sweep itself so "the leg ran
    /// and found nothing" stays distinguishable from "the leg never ran" — the
    /// distinction #838 added for the prune legs, applied to the one leg that
    /// moves files rather than rows.
    pub status_files_removed: usize,
    /// Number of inbound channel attachment files removed by the retention leg
    /// (#1196).
    ///
    /// `0` means either the window is unset (the default — keep forever) or
    /// nothing in the store was old enough. The leg is the only deleter of
    /// `<home>/channel_attachments/`, a store that had no prune at all before
    /// this counter existed: 47 MB / 328 files on the `ops` profile, the oldest
    /// 133 days.
    pub channel_attachments_pruned: usize,
    /// Number of `session_context` store files removed (#1193).
    ///
    /// Both arms land here: orphaned stores (no `sessions` row) and archived
    /// stores past the dedicated window. `status_files_removed`'s pattern — the
    /// count lives in the report so "the leg ran and found nothing" stays
    /// distinguishable from "the leg never ran".
    pub context_stores_pruned: usize,
    /// Number of `session_context` store files the leg deliberately left in
    /// place (#1193).
    ///
    /// Reported beside [`Self::context_stores_pruned`] because the interesting
    /// number is the RATIO: a leg that deletes nothing on a host with 83 stores
    /// is a different event from a leg that found no stores at all, and only
    /// this pair tells them apart. Counts every store that was neither orphaned
    /// nor past the archived window — i.e. live sessions, plus archived
    /// sessions still inside their window.
    pub context_stores_kept: usize,
    /// Memory GC report (if memory store is available).
    pub memory_gc: Option<crate::memory::MemoryGcReport>,
    /// Whether the bulk memory GC was skipped because the freelist was already
    /// at or above `memory_gc_freelist_cap` (#522).
    pub memory_gc_skipped: bool,
    /// Whether the `messages.content` FTS index was built or repaired this
    /// sweep (#855).
    ///
    /// Reported separately from `rowids_renumbered` because the two interact:
    /// a `VACUUM` is the one operation that can renumber the rowids an
    /// external-content FTS5 index points at, so the leg runs the FTS5
    /// `integrity-check` after a sweep that renumbered and rebuilds on
    /// disagreement.
    pub messages_fts_rebuilt: bool,
    /// Whether a rowid-renumbering `VACUUM` ran on `opencrabs.db` this sweep.
    ///
    /// `true` means exactly one thing: the one-time conversion to incremental
    /// auto-vacuum performed a full `VACUUM`, so every rowid in the file may
    /// have moved (#1120). It is `false` for a bounded reclaim — `PRAGMA
    /// incremental_vacuum` frees freelist pages without relocating a row — and
    /// `false` on every sweep after the conversion, which early-returns once
    /// `auto_vacuum == 2`. Only this flag gates the FTS `integrity-check`.
    pub rowids_renumbered: bool,
    /// Whether a rowid-renumbering `VACUUM` ran on `memory.db` this sweep.
    ///
    /// Same meaning as [`Self::rowids_renumbered`], and for the same reason:
    /// the two legs call the same `execute_safe_maintenance` (#1120). A bounded
    /// reclaim on `memory.db` reads `false`. Nothing gates on this — `memory.db`
    /// has no rowid-referencing index — so it is informational.
    pub memory_vacuumed: bool,
}

impl MaintenanceReport {
    /// How this attempt ended, for the loop's retry decision (#843).
    ///
    /// A skip outranks a failure: a skipped run did no work at all, so nothing
    /// failed — `failed_legs` is necessarily zero on that path, and reading it
    /// first would be dead code.
    pub fn outcome(&self) -> SweepOutcome {
        if self.skipped {
            SweepOutcome::Skipped
        } else if self.failed_legs > 0 {
            SweepOutcome::Failed
        } else {
            SweepOutcome::Ran
        }
    }
}

/// Service managing periodic database & memory maintenance sweeps.
pub struct MaintenanceService {
    context: ServiceContext,
}

/// Run one retention leg and report what it removed, plus whether it failed.
///
/// The three prunes share one shape — a count on success, a warning on failure,
/// and a sweep that carries on either way — so they share this helper instead of
/// three copies of the same `match` (#841). A prune is best-effort by design: a
/// failing leg must not cost the others, and the failure is logged rather than
/// propagated because the sweep's caller has no repair to attempt.
///
/// The `bool` is what makes a failure VISIBLE to the loop (#843): a sweep whose
/// legs all failed must not look like a sweep that found nothing, or it sleeps
/// the full interval and the retention knobs stay broken for a day.
///
/// `what` names the leg in the warning, so the log still says WHICH prune failed
/// even though the code no longer repeats the message three times.
async fn prune_leg<F>(what: &str, leg: F) -> (usize, bool)
where
    F: std::future::Future<Output = Result<usize>>,
{
    match leg.await {
        Ok(pruned) => (pruned, true),
        Err(e) => {
            tracing::warn!("Maintenance: failed to prune {what}: {e:#}");
            (0, false)
        }
    }
}

/// Delete channel attachments older than `retention_days` from `base` (#1196).
///
/// `base` is the store root — `<home>/channel_attachments/` in production,
/// a tempdir in tests — so the leg is testable without redirecting `$HOME`.
/// Layout is `<base>/<platform>/<file>`, one level of platform subdirectories
/// and no deeper: the writers put every attachment in a platform dir
/// ([`crate::channels::persist_channel_attachment_in`]), and a deeper walk
/// would let this leg reach into a store that is not its own.
///
/// **Age is the file's own mtime, never its name.** The names carry a unix
/// millisecond prefix plus a sender-supplied filename, and a Telegram file id
/// carries no date at all, so parsing a name would either be wrong or be a
/// second, drifting clock.
///
/// **`retention_days == 0` returns `Ok(0)`** before touching the filesystem.
/// That guard is the whole safety story: this store had no deleter before this
/// leg, so an upgrade that defaulted to any window would delete a user's files
/// on the first sweep. `0` is the default and it means keep forever.
///
/// Best-effort per entry, like every other leg: an unreadable entry or a failed
/// `remove_file` is warned about and the walk continues, so one bad file cannot
/// cost the rest of the sweep. Only a failure to READ the root itself is
/// propagated — that is the one error that says the leg did not run at all, and
/// `prune_leg` turns it into a counted `failed_legs`. A missing root is not a
/// failure: nothing has been sent in a chat channel yet, so there is nothing to
/// prune.
pub(crate) fn prune_channel_attachments_in(
    base: &std::path::Path,
    retention_days: u32,
) -> Result<usize> {
    if retention_days == 0 {
        return Ok(0);
    }

    let max_age = Duration::from_secs(
        u64::from(retention_days) * crate::services::prune::SECS_PER_DAY.unsigned_abs(),
    );
    let platforms = match std::fs::read_dir(base) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(0),
        Err(e) => {
            return Err(e).with_context(|| {
                format!("Failed to scan {} for aged attachments", base.display())
            });
        }
    };

    let now = std::time::SystemTime::now();
    let mut removed = 0usize;

    for platform in platforms.flatten() {
        if !platform.file_type().is_ok_and(|kind| kind.is_dir()) {
            continue;
        }
        let files = match std::fs::read_dir(platform.path()) {
            Ok(files) => files,
            // A platform dir that vanished mid-walk (another sweep, a manual
            // `rm -rf`) is not an error worth failing the leg over.
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => {
                tracing::warn!(
                    "channel_attachments: scan {} failed: {e}",
                    platform.path().display()
                );
                continue;
            }
        };

        for file in files.flatten() {
            // lstat-based, so a symlink is skipped rather than followed to a
            // target outside the store.
            if !file.file_type().is_ok_and(|kind| kind.is_file()) {
                continue;
            }
            // A metadata or mtime read that fails skips THIS file and keeps the
            // walk going (#1196 requirement: one unreadable file must not cost
            // the leg).
            let aged = file
                .metadata()
                .and_then(|metadata| metadata.modified())
                .ok()
                .and_then(|modified| now.duration_since(modified).ok())
                .is_some_and(|age| age > max_age);
            if !aged {
                continue;
            }

            let path = file.path();
            match std::fs::remove_file(&path) {
                Ok(()) => removed += 1,
                Err(e) => {
                    tracing::warn!("channel_attachments: remove {} failed: {e}", path.display())
                }
            }
        }
    }

    Ok(removed)
}

impl MaintenanceService {
    pub fn new(context: ServiceContext) -> Self {
        Self { context }
    }

    /// Prune `feedback_ledger` rows older than `retention_days` (#836).
    ///
    /// `retention_days == 0` disables pruning and returns `Ok(0)`, matching
    /// `SessionService::prune_expired_messages` — so an upgrade never deletes
    /// ledger history by itself.
    ///
    /// `feedback_ledger.created_at` is TEXT ISO8601 (`%Y-%m-%dT%H:%M:%SZ`), so
    /// the cutoff comes from [`crate::services::prune::iso_day_cutoff`] — the
    /// one place that states which representation a column needs — and the
    /// DELETE's range walks `idx_feedback_ledger_created` instead of scanning
    /// the table.
    pub(crate) async fn prune_expired_feedback_ledger(&self, retention_days: u32) -> Result<usize> {
        if retention_days == 0 {
            return Ok(0);
        }
        let cutoff = crate::services::prune::iso_day_cutoff(retention_days);
        let repo = crate::db::repository::feedback_ledger::FeedbackLedgerRepository::new(
            self.context.pool(),
        );
        repo.prune_older_than(cutoff)
            .await
            .context("Failed to prune expired feedback ledger")
    }

    /// Build or repair the `messages.content` FTS index (#855).
    ///
    /// `true` when this sweep did real work — an unbuilt index was built, or a
    /// built one disagreed with the content table and was rebuilt. The
    /// verification half is what makes a `VACUUM`-renumbered rowid a
    /// self-repairing event instead of a silent wrong answer: FTS5's own
    /// `integrity-check` re-reads every document through `content_rowid`, so a
    /// rowid pointing at the wrong row fails it.
    ///
    /// `verify` is the sweep's `rowids_renumbered` flag: the check runs only
    /// when a full `VACUUM` actually ran (#1120). A bounded `incremental_vacuum`
    /// reclaim cannot renumber a rowid, so a reclaiming sweep passes `false` and
    /// pays nothing for an O(all content) write transaction.
    ///
    /// Runs on the sweep's own thread at the configured housekeeping priority,
    /// which is the point: this is the only place in the process allowed to
    /// spend O(all message text) on maintenance.
    async fn ensure_messages_fts(&self, verify: bool) -> Result<bool> {
        let pool = self.context.pool();
        pool.get()
            .await
            .context("Failed to get connection for the messages FTS leg")?
            .interact(move |conn| {
                crate::db::message_fts::ensure_and_verify_messages_fts(conn, verify)
            })
            .await
            .map_err(crate::db::interact_err)?
            .context("Failed to build or verify the messages FTS index")
    }

    /// Prune `feedback_ledger` `tool_success` rows older than `retention_days`
    /// (#1077).
    ///
    /// `retention_days == 0` disables this leg and returns `Ok(0)` — the
    /// uniform [`Self::prune_expired_feedback_ledger`] window still applies, so
    /// an upgrade that sets no new key changes no retention at all.
    ///
    /// `tool_success` is 87 % of the ledger and nothing reads a success row past
    /// a 7-day horizon: the RSI aggregate uses a 7-day window
    /// (`src/brain/rsi.rs:1452`), and the only detail read of `tool_success`
    /// (`by_event_type("tool_success", 2000)`, `rsi.rs:1596`) filters its rows
    /// to that same `window_since` (`rsi.rs:1605`). Every other event type is
    /// the RSI signal and stays on the uniform window — this leg deletes only
    /// `event_type = 'tool_success'`.
    ///
    /// `created_at` is TEXT ISO8601, so the cutoff comes from
    /// [`crate::services::prune::iso_day_cutoff`].
    pub(crate) async fn prune_expired_feedback_ledger_success(
        &self,
        retention_days: u32,
    ) -> Result<usize> {
        if retention_days == 0 {
            return Ok(0);
        }
        let cutoff = crate::services::prune::iso_day_cutoff(retention_days);
        let repo = crate::db::repository::feedback_ledger::FeedbackLedgerRepository::new(
            self.context.pool(),
        );
        repo.prune_success_older_than(cutoff)
            .await
            .context("Failed to prune expired feedback tool_success rows")
    }

    /// Prune `usage_ledger` rows older than `retention_days` (#1076).
    ///
    /// `retention_days == 0` disables pruning and returns `Ok(0)` — the
    /// historical behaviour, because this ledger is the cost source of truth.
    /// Retention here is opt-in and defaults OFF.
    ///
    /// `usage_ledger.created_at` is **INTEGER unix seconds**, so the cutoff is
    /// [`crate::services::prune::day_cutoff`] (an `i64`) — the ISO8601 text
    /// helper belongs to `feedback_ledger` and would match nothing here.
    pub(crate) async fn prune_expired_usage_ledger(&self, retention_days: u32) -> Result<usize> {
        if retention_days == 0 {
            return Ok(0);
        }
        let cutoff = crate::services::prune::day_cutoff(retention_days);
        let repo =
            crate::db::repository::usage_ledger::UsageLedgerRepository::new(self.context.pool());
        repo.prune_older_than(cutoff)
            .await
            .context("Failed to prune expired usage ledger")
    }

    /// Age out `session_context` store files (#1193). Returns
    /// `(removed, kept)`.
    ///
    /// `session_context` writes one JSON store per session at
    /// `<home>/agents/session/context_<uuid>.json` and nothing ever deleted
    /// one. Three arms, and the split is the whole safety argument:
    ///
    /// - **orphan** — the filename carries the session uuid, so a store is
    ///   matched against `sessions` WITHOUT parsing a single JSON file. A store
    ///   whose id has no row can never be read again: the path is derived from
    ///   the session id, and `unarchive_session` cannot resurrect a row that
    ///   does not exist. Deleted unconditionally — no horizon.
    /// - **archived** — `sessions.archived_at` is set.
    ///   `SessionService::unarchive_session` is a supported product path, so an
    ///   archived session can legitimately come back and its store must survive
    ///   the whole window: an eager delete would destroy data the product
    ///   supports recovering. `archived_at` is one clock, `archived_days` the
    ///   second — the same two-clock shape as the detached-status legs
    ///   (`1f` / `1b`).
    /// - **live** — never touched, whatever the window says.
    ///
    /// `archived_days == 0` disables the ARCHIVED arm only, not the leg. An
    /// orphan is unreachable by construction, so `0` (keep archived forever) is
    /// the default and an upgrade deletes nothing but the already-dead.
    ///
    /// One statement, joined in memory: the population is small (83 files /
    /// 466,906 B measured on `ops`), and a per-file query would be 83 round
    /// trips for an answer the filename already contains.
    ///
    /// A missing store directory is `Ok((0, 0))`, not an error: a profile that
    /// never used `session_context` has nothing to sweep, and `store_dir()`
    /// deliberately does not create it.
    pub(crate) async fn prune_context_stores(&self, archived_days: u32) -> Result<(usize, usize)> {
        let dir = crate::brain::tools::context::store_dir();
        let rows = self
            .context
            .pool()
            .get()
            .await
            .context("Failed to get connection for the context store sweep")?
            .interact(|conn| {
                let mut stmt = conn.prepare("SELECT id, archived_at FROM sessions")?;
                stmt.query_map([], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, Option<i64>>(1)?))
                })?
                .collect::<std::result::Result<Vec<_>, _>>()
            })
            .await
            .map_err(crate::db::interact_err)?
            .context("Failed to list sessions for the context store sweep")?;

        let sessions: std::collections::HashMap<String, Option<i64>> = rows.into_iter().collect();

        let entries = match std::fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok((0, 0)),
            Err(e) => {
                return Err(e).with_context(|| format!("Failed to read {}", dir.display()));
            }
        };

        // `archived_at` is INTEGER unix seconds, so the cutoff is the INTEGER
        // helper — the ISO8601 one belongs to `feedback_ledger`.
        let cutoff = crate::services::prune::day_cutoff(archived_days);
        let mut removed = 0usize;
        let mut kept = 0usize;

        for entry in entries {
            let entry = match entry {
                Ok(entry) => entry,
                Err(e) => {
                    tracing::warn!(
                        "Maintenance: skipping unreadable entry in {}: {e}",
                        dir.display()
                    );
                    continue;
                }
            };
            // A directory is not a store; the `archive/` sibling lives here too.
            if entry.file_type().is_ok_and(|t| t.is_dir()) {
                continue;
            }
            let name = entry.file_name();
            let Some(name) = name.to_str() else { continue };
            let Some(session_id) = name
                .strip_prefix("context_")
                .and_then(|rest| rest.strip_suffix(".json"))
            else {
                continue;
            };

            let doomed = match sessions.get(session_id) {
                // Orphan: nothing can address this store again.
                None => true,
                // Live session.
                Some(None) => false,
                // Archived: only past the dedicated window, and never when the
                // window is `0` (keep forever).
                Some(Some(archived_at)) => archived_days > 0 && *archived_at < cutoff,
            };

            if !doomed {
                kept += 1;
                continue;
            }

            match std::fs::remove_file(entry.path()) {
                Ok(()) => removed += 1,
                // Not fatal: the file stays and the next sweep retries. Say so
                // rather than dropping it silently.
                Err(e) => tracing::warn!(
                    "Maintenance: failed to remove context store {}: {e}",
                    entry.path().display()
                ),
            }
        }

        if removed > 0 || kept > 0 {
            tracing::debug!(
                removed,
                kept,
                archived_days,
                "Maintenance: context store sweep"
            );
        }
        Ok((removed, kept))
    }

    /// Run one complete maintenance cycle across databases, with the default
    /// knobs.
    pub async fn run_maintenance(&self) -> Result<MaintenanceReport> {
        self.run_maintenance_with(MaintenanceKnobs::default()).await
    }

    /// Run one complete maintenance cycle across databases (#522).
    ///
    /// Takes the knobs rather than reading them inside, so the memory freelist
    /// gate and the reclaim budget are always the same numbers.
    pub async fn run_maintenance_with(&self, knobs: MaintenanceKnobs) -> Result<MaintenanceReport> {
        // A permit, not a bare try_enter/leave pair: an unwind inside the body
        // would otherwise leave the flag set for the process lifetime and
        // silently disable every later sweep (#522).
        let Some(_permit) = enter_maintenance() else {
            tracing::debug!("Maintenance sweep: already in flight, skipping");
            // #838: flag the skip. Returning a bare default made "the sweep was
            // starved" indistinguishable from "the sweep ran and found nothing",
            // so the 24 h loop could not tell that a whole day was lost.
            return Ok(MaintenanceReport {
                skipped: true,
                ..Default::default()
            });
        };

        self.run_maintenance_inner(knobs).await
    }

    /// The sweep body. `pub(crate)` so a test can drive it with injected knobs
    /// without contending for the process-global single-flight flag.
    pub(crate) async fn run_maintenance_inner(
        &self,
        knobs: MaintenanceKnobs,
    ) -> Result<MaintenanceReport> {
        let mut report = MaintenanceReport::default();
        let config = crate::config::Config::load().unwrap_or_default();

        // 1. Prune expired sub-agent sessions (#842)
        //
        // The startup catch-up in `cli::ui` already pruned this table for this
        // boot. Taking the flag hands the prune back to the sweep from the NEXT
        // cycle on, instead of enumerating the same rows twice in one day.
        let session_svc = SessionService::new(self.context.clone());
        if take_subagent_catchup() {
            tracing::debug!(
                "Maintenance: subagent catch-up already ran this boot; sweep owns the prune next cycle"
            );
        } else {
            let ttl_days = config.agent.subagent_session_ttl_days();
            let (pruned, ok) = prune_leg(
                "subagent sessions",
                session_svc.prune_expired_subagent_sessions(ttl_days),
            )
            .await;
            report.subagents_pruned = pruned;
            report.failed_legs += usize::from(!ok);
        }

        // 1b. Prune expired messages (#278)
        let (pruned, ok) = prune_leg(
            "expired messages",
            session_svc.prune_expired_messages(config.agent.message_retention_days()),
        )
        .await;
        report.messages_pruned = pruned;
        report.failed_legs += usize::from(!ok);

        // 1c. Prune the feedback ledger (#836)
        //
        // `feedback_ledger` is append-only and had NO pruning path, so a busy
        // profile grew it past 1M rows / 3.75 GiB and every `feedback_analyze`,
        // RSI digest and `self_improve` call aggregated over the whole table —
        // `tool_%` is 90 % of the rows, so no index makes those scans selective.
        let (pruned, ok) = prune_leg(
            "feedback ledger",
            self.prune_expired_feedback_ledger(config.agent.feedback_ledger_retention_days()),
        )
        .await;
        report.feedback_ledger_pruned = pruned;
        report.failed_legs += usize::from(!ok);

        // 1d. Prune old `feedback_ledger` `tool_success` rows (#1077)
        //
        // The uniform window above keeps the table pinned at steady state
        // (~1.1M rows on the ops profile): `tool_success` is 87 % of it and
        // arrives at the same rate the 90-day edge removes rows. Bounding that
        // ONE event type on a short window is the only lever on the table's
        // size, and it is safe because nothing reads a success row past the
        // RSI's 7-day window (`src/brain/rsi.rs:1452`, `:1596`, `:1605`).
        //
        // The uniform leg runs FIRST, so a `tool_success` row older than both
        // windows is counted there and this leg's count is what its own tighter
        // window caught. The two counts are reported separately — the windows
        // are configured independently, so the log must say which leg removed
        // what.
        let (pruned, ok) = prune_leg(
            "feedback ledger tool_success rows",
            self.prune_expired_feedback_ledger_success(
                config.agent.feedback_ledger_success_retention_days(),
            ),
        )
        .await;
        report.feedback_ledger_success_pruned = pruned;
        report.failed_legs += usize::from(!ok);

        // 1e. Prune the usage ledger (#1076)
        //
        // The ledger is the cost source of truth, so its retention is opt-in
        // and defaults OFF (`0` = keep forever). When it is set, the DELETE is
        // a full scan of a table small enough (41,174 rows / 3.7 MB) to sit
        // entirely in the page cache; no index is kept for it — measured zero
        // warm read gain against a 1.97x write tax.
        let (pruned, ok) = prune_leg(
            "usage ledger",
            self.prune_expired_usage_ledger(config.agent.usage_ledger_retention_days()),
        )
        .await;
        report.usage_ledger_pruned = pruned;
        report.failed_legs += usize::from(!ok);

        // 1f. Age out detached-work status records (#1081)
        //
        // This leg used to run inside the boot reconcile pass, which made boot
        // the ONLY retention trigger in the process: a daemon that stayed up
        // never swept, and every restart paid for the whole backlog detached
        // from boot — 294 s over 16,913 files on the host that filed #1081,
        // racing the boot recovery that had just revived children in the same
        // directory. Retention is not a boot decision, so it belongs on the
        // sweep that already exists.
        //
        // The windows are the same ones the boot pass resolved, from the same
        // config, through `stale_windows_from_config` — one owner, so the two
        // schedules cannot drift.
        //
        // A file is deleted only if it was already stale when the walk read it:
        // a run that writes while the sweep passes must not lose its record.
        // `cleanup_stale` makes that decision per file from the bytes it read.
        //
        // Deliberately NOT `spawn_blocking`: the whole sweep runs on its own
        // housekeeping thread with a current-thread runtime
        // (`spawn_housekeeping`), so blocking that thread is what it exists
        // for. A `spawn_blocking` hop would also drop the task-local profile
        // override, and `cleanup_stale` resolves the status directory through
        // `opencrabs_home()` — the trap `profile::spawn_in_profile` documents.
        let (removed, ok) = prune_leg("detached status files", async {
            crate::brain::agent::service::work_status::cleanup_stale(
                crate::brain::agent::service::work_status::stale_windows_from_config(),
            )
            .map(|(_scanned, removed)| removed)
            .map_err(anyhow::Error::from)
        })
        .await;
        report.status_files_removed = removed;
        report.failed_legs += usize::from(!ok);

        // 1b. Evict whole archive buckets past their horizon.
        //
        // Two stages, two clocks: the leg above MOVES aged-out records into
        // `tmp/detached/archive/<kind>/<YYYY-MM-DD>/`, and this one destroys a
        // bucket whose day began before that kind's horizon. One `remove_dir_all`
        // per bucket replaces one parse per record — on the host that motivated
        // this (18,213 live records, **752 s** to parse end to end) the live leg
        // now walks a few hundred files and this leg walks a few dozen
        // directories.
        //
        // It runs on the same housekeeping thread and the same resolved config as
        // the live leg, so the two cannot disagree about which kind ages out on
        // which window.
        let (evicted_files, evict_ok) = prune_leg("archived status buckets", async {
            crate::brain::agent::service::work_status::evict_archive(
                crate::brain::agent::service::work_status::archive_horizons_from_config(),
            )
            .map(|(_buckets, files)| files)
            .map_err(anyhow::Error::from)
        })
        .await;
        report.status_files_removed += evicted_files;
        report.failed_legs += usize::from(!evict_ok);

        // 1g. Prune aged channel attachments (#1196)
        //
        // Every file sent or forwarded in a chat channel lands in
        // `<home>/channel_attachments/<platform>/` (`crate::channels::persist_channel_attachment`)
        // and nothing ever removed one: measured on the `ops` profile at
        // 3a4b4999, **47 MB / 328 files**, the oldest **133 days**. Ten legs ran
        // around it and none looked at this directory, so the only thing that
        // bounded it was nothing at all.
        //
        // This is the one retention surface where a window buys real disk back:
        // the attachment BYTES live here, not in the database, so bounding the
        // metadata-heavy stores does nothing for it.
        //
        // `0` (the default) keeps them forever, so an upgrade deletes nothing —
        // the same contract every sibling window keeps, and the one that matters
        // most here because this store had no deleter at all before the leg.
        //
        // Deliberately NOT `spawn_blocking`, for the same reason as the status
        // leg above: the sweep runs on its own housekeeping thread with a
        // current-thread runtime, and this walk is one `read_dir` per platform
        // subdirectory.
        let (removed, ok) = prune_leg("channel attachments", async {
            prune_channel_attachments_in(
                &crate::channels::channel_attachments_dir(),
                config.agent.channel_attachment_retention_days(),
            )
        })
        .await;
        report.channel_attachments_pruned = removed;
        report.failed_legs += usize::from(!ok);

        // 1h. Age out `session_context` stores (#1193)
        //
        // `session_context` writes one JSON store per session at
        // `<home>/agents/session/context_<uuid>.json` and nothing ever deleted
        // one — measured on `ops` at `3a4b4999`: 83 files / 466,906 B, oldest
        // 198 days, of which 20 belonged to sessions that could never read them
        // again (8 with no `sessions` row at all, 12 archived).
        //
        // Three arms, and the split is the whole point:
        //
        // - ORPHAN (no `sessions` row with that id) — deleted unconditionally.
        //   The store path is derived from the session id, so nothing can ever
        //   address the file again; no horizon can add anything.
        // - ARCHIVED — deleted only once `archived_at` is older than the
        //   dedicated window. `SessionService::unarchive_session` exists, so an
        //   archived session can legitimately come back and must find its store
        //   intact: an eager delete would destroy data the product supports
        //   recovering. Two clocks, the same shape as `1f` / `1b`.
        // - LIVE — never touched, whatever the window says.
        //
        // The filename carries the session uuid, so the leg reads the id from
        // the path and asks the DB once for the whole `(id, archived_at)` set.
        // Parsing the stores themselves would be 83 JSON reads for information
        // the path already holds.
        //
        // Like `1f`, NOT `spawn_blocking`: the sweep already runs on its own
        // housekeeping thread, and `opencrabs_home()` inside the leg resolves
        // through the task-local profile override, which a blocking hop drops.
        let mut context_stores_kept = 0usize;
        let archived_days = config.agent.context_store_archived_retention_days();
        let (removed, ok) = prune_leg("context store files", async {
            let (removed, kept) = self.prune_context_stores(archived_days).await?;
            context_stores_kept = kept;
            Ok(removed)
        })
        .await;
        report.context_stores_pruned = removed;
        report.context_stores_kept = context_stores_kept;
        report.failed_legs += usize::from(!ok);

        // 2. Memory Store GC & Vacuum
        //
        // Two separate lock acquisitions on purpose: merging them would hold the
        // Store lock across both steps and lengthen the longest hold on the 24 h
        // path, which is the opposite of the goal (#522).
        if let Ok(store_mutex) = crate::memory::get_store() {
            let gc_res = {
                let store = store_mutex
                    .lock()
                    .map_err(|e| anyhow::anyhow!("Store lock poisoned: {e}"))?;
                let freelist = store.freelist_count();
                if freelist >= knobs.memory_gc_freelist_cap {
                    // gc_orphans is a bulk DELETE: it can add GiB of freelist in
                    // one sweep while the bounded reclaim removes 16 MiB. Once
                    // the freelist is already this large, more holes are not
                    // what the file needs — so skip the GC, keep the reclaim.
                    report.memory_gc_skipped = true;
                    tracing::warn!(
                        freelist = freelist,
                        cap = knobs.memory_gc_freelist_cap,
                        "Memory GC skipped: freelist over cap (#522); reclaim still runs"
                    );
                    None
                } else {
                    Some(
                        store
                            .gc_orphans()
                            .map_err(|e| anyhow::anyhow!("gc_orphans error: {e}"))?,
                    )
                }
            };

            if let Some(gc_report) = gc_res {
                report.memory_gc = Some(gc_report);
            }

            let vac_res = {
                let store = store_mutex
                    .lock()
                    .map_err(|e| anyhow::anyhow!("Store lock poisoned: {e}"))?;
                store
                    .vacuum_memory_with(knobs)
                    .map_err(|e| anyhow::anyhow!("vacuum_memory error: {e}"))
            };

            match vac_res {
                Ok(vacuumed) => report.memory_vacuumed = vacuumed,
                Err(e) => {
                    tracing::warn!("Maintenance: memory vacuum failed: {e:#}");
                    report.failed_legs += 1;
                }
            }
        }

        // 3. Database Vacuum
        //
        //    The bool is `rowids_renumbered`, NOT "did the sweep reclaim
        //    anything": only the one-time auto-vacuum conversion runs a full
        //    `VACUUM` that can move rowids (#1120).
        let db = crate::db::Database::new_with_pool(self.context.pool());
        match db.vacuum_database().await {
            Ok(renumbered) => report.rowids_renumbered = renumbered,
            Err(e) => {
                tracing::warn!("Maintenance: database vacuum failed: {e:#}");
                report.failed_legs += 1;
            }
        }

        // 4. The `messages.content` FTS index (#855).
        //
        // Here, and NOT on the boot path, because building it is O(all message
        // text): 3.4 s on the `family` profile's 3,520 rows / 49 MB, 6.1 s on a
        // 45,000-row / 106 MB synthetic table, and minutes on the `ops`
        // profile's 144k rows / 1.26 GiB. A daemon that boots ten times a day
        // must not pay that ten times, and a tool call must not pay it at all.
        //
        // Runs AFTER the vacuum on purpose: if the vacuum renumbered rowids, the
        // `integrity-check` inside this leg is what notices, and it rebuilds in
        // the same sweep rather than leaving the index silently mis-pointed.
        //
        // The check is gated on a RENUMBERING `VACUUM` (#1120). A bounded
        // `incremental_vacuum` reclaim frees freelist pages without relocating a
        // row, so it cannot invalidate a rowid and a reclaiming sweep pays
        // nothing: the check is an O(all content) WRITE transaction whose hold
        // reached 8m15s on `ops`, 5.4x the 91.75 s writer retry budget.
        match self.ensure_messages_fts(report.rowids_renumbered).await {
            Ok(rebuilt) => report.messages_fts_rebuilt = rebuilt,
            Err(e) => {
                tracing::warn!("Maintenance: messages FTS leg failed: {e:#}");
                report.failed_legs += 1;
            }
        }

        tracing::info!(
            subagents_pruned = report.subagents_pruned,
            messages_pruned = report.messages_pruned,
            feedback_ledger_pruned = report.feedback_ledger_pruned,
            messages_fts_rebuilt = report.messages_fts_rebuilt,
            feedback_ledger_success_pruned = report.feedback_ledger_success_pruned,
            usage_ledger_pruned = report.usage_ledger_pruned,
            status_files_removed = report.status_files_removed,
            channel_attachments_pruned = report.channel_attachments_pruned,
            context_stores_pruned = report.context_stores_pruned,
            context_stores_kept = report.context_stores_kept,
            rowids_renumbered = report.rowids_renumbered,
            memory_vacuumed = report.memory_vacuumed,
            memory_gc_skipped = report.memory_gc_skipped,
            failed_legs = report.failed_legs,
            "Maintenance sweep completed"
        );

        Ok(report)
    }

    /// Spawn periodic background maintenance task.
    pub fn spawn_periodic(context: ServiceContext, timing: MaintenanceTiming) {
        let class = crate::config::Config::current()
            .agent
            .maintenance
            .priority_class();
        spawn_housekeeping("maintenance-sweep", class, move || async move {
            // One line, at the start of the loop's own thread: a class that
            // silently resolved to `interactive` is invisible in every other
            // way, and this is the only place that can say what the sweep is
            // actually running at.
            tracing::info!(
                "maintenance priority: nice={} ioprio={}",
                class.nice(),
                class
            );
            let svc = MaintenanceService::new(context);
            // Initial post-boot warmup delay (30 mins) so startup and tool execution are not bottlenecked (#273)
            tokio::time::sleep(timing.sweep_warmup()).await;

            // Consecutive failed runs ALREADY retried on the short interval
            // (#843). Only a run that gets through resets it: a skip means no
            // work happened, so it must not buy a broken sweep more retries.
            let mut consecutive_failures: u32 = 0;

            loop {
                let outcome = match svc.run_maintenance().await {
                    Ok(report) => report.outcome(),
                    Err(e) => {
                        // #843: a run that errored out did NOT succeed, so it
                        // must not fall through to the full interval — that
                        // silently disabled every retention knob for a day.
                        tracing::warn!("Periodic maintenance run encountered error: {e:#}");
                        SweepOutcome::Failed
                    }
                };

                match outcome {
                    SweepOutcome::Ran => consecutive_failures = 0,
                    SweepOutcome::Skipped => {
                        // #838/#840: a permit held by the reclaim ticker means
                        // the sweep never ran, so nothing inside it happened.
                        // The warmups are offset now (#840) so this should be
                        // rare, but a tick that lands inside a long sweep still
                        // contends. Retry soon instead of losing a day.
                        tracing::info!(
                            retry_secs = timing.contended_retry().as_secs(),
                            "Maintenance sweep skipped (permit held) — retrying on the short interval"
                        );
                    }
                    SweepOutcome::Failed => {
                        consecutive_failures = consecutive_failures.saturating_add(1);
                        // Bounded (#843): after MAX_CONSECUTIVE_FAILURE_RETRIES
                        // the loop goes back to the configured interval, so a
                        // persistently broken sweep cannot hammer the database
                        // it is failing on.
                        tracing::warn!(
                            consecutive_failures = consecutive_failures,
                            retry_secs =
                                next_sweep_delay(outcome, consecutive_failures, &timing).as_secs(),
                            "Maintenance sweep failed — retrying"
                        );
                    }
                }

                tokio::time::sleep(next_sweep_delay(outcome, consecutive_failures, &timing)).await;
            }
        });
    }

    /// Spawn the memory-only reclaim ticker (#522).
    ///
    /// ONE bounded #321 batch per tick, skipped while the fleet is active. The
    /// 24 h sweep keeps owning the message prune, the main-DB reclaim and the
    /// memory GC; this exists because the holes the memory store accumulates
    /// outrun a 16 MiB/day budget by ~220x, so they must drain while the daemon
    /// stays up.
    ///
    /// No `ServiceContext`: the tick needs only the store. Spawned-once, like
    /// [`crate::memory::freshness::spawn_external_sweep`].
    pub fn spawn_memory_reclaim(timing: MaintenanceTiming) {
        if MEMORY_RECLAIM_SPAWNED.swap(true, Ordering::AcqRel) {
            return;
        }
        let class = crate::config::Config::current()
            .agent
            .maintenance
            .priority_class();
        spawn_housekeeping("maintenance-reclaim", class, move || async move {
            // Seed the clock, so a silent daemon does not have to wait for its
            // first message before the quiet window can ever elapse.
            crate::brain::agent::service::session_routes::note_activity();
            // Same post-boot warmup as the 24 h sweep, OFFSET past it (#840):
            // startup and the first tool calls must not compete with
            // housekeeping (#273), and the ticker must not collide with the
            // sweep's first wake — see `RECLAIM_WARMUP_OFFSET`.
            tokio::time::sleep(timing.reclaim_warmup()).await;

            loop {
                reclaim_once().await;
                tokio::time::sleep(timing.reclaim_tick()).await;
            }
        });
    }
}

/// Run an infinite housekeeping loop on an OS thread of its own, at `class`.
///
/// Two reasons this is a thread and not a `tokio::spawn`:
///
/// 1. **The class has to belong to the thread that does the work.** `nice` and
///    `ioprio` are per-thread on Linux, and a spawned task inherits whichever
///    worker thread it happens to land on. A task that lowered its own priority
///    would drag that shared worker down for whatever ran next on it, and a task
///    that never lowered it would silently run the sweep at the daemon's own
///    class — the exact failure the class exists to prevent.
/// 2. **The blocking legs must not occupy a shared worker.** The 50k-file prune,
///    the `VACUUM` and the WAL truncate each hold a thread for the length of a
///    syscall. On the shared runtime that is the same starvation the class is
///    meant to relieve, only moved to the worker pool.
///
/// A current-thread runtime is enough for both bodies: each is one `await`-
/// plus-`sleep` loop with nothing to schedule in parallel. It also keeps the
/// future off the `Send` bound, which is what lets the sweep keep taking its
/// `ServiceContext` by value.
///
/// The class is read from the LIVE config by the caller, never captured at boot:
/// the watcher swaps `Config::current()`'s `Arc`, so an operator's edit applies
/// to the next daemon start without a code change.
fn spawn_housekeeping<F, Fut>(name: &'static str, class: PriorityClass, body: F)
where
    F: FnOnce() -> Fut + Send + 'static,
    Fut: std::future::Future<Output = ()>,
{
    let spawned = std::thread::Builder::new()
        .name(name.to_string())
        .spawn(move || {
            // Before `block_on`, so it covers every poll of the loop, and on
            // THIS thread, because both syscalls are per-thread.
            class.apply_to_current_thread();
            let runtime = match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(runtime) => runtime,
                Err(e) => {
                    // Housekeeping that cannot get a runtime is not a reason to
                    // take the daemon down; say so and let the thread end.
                    tracing::error!("{name}: could not build a housekeeping runtime: {e:#}");
                    return;
                }
            };
            runtime.block_on(body());
        });
    if let Err(e) = spawned {
        tracing::error!("{name}: could not spawn the housekeeping thread: {e:#}");
    }
}

pub(crate) fn try_enter() -> bool {
    RUNNING_MAINTENANCE
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_ok()
}

pub(crate) fn leave() {
    RUNNING_MAINTENANCE.store(false, Ordering::Release);
}

/// RAII single-flight permit for the maintenance sweep (#522).
///
/// The flag is process-global, so a bare `try_enter()` / `leave()` pair leaks
/// it for the process lifetime if the sweep body unwinds — silently disabling
/// the 24 h sweep AND the memory reclaim ticker together, with nothing to
/// notice. Dropping the permit releases it on every exit path.
pub(crate) struct MaintenancePermit;

impl Drop for MaintenancePermit {
    fn drop(&mut self) {
        leave();
    }
}

/// Take the maintenance single-flight permit, or `None` when a sweep is
/// already running.
pub(crate) fn enter_maintenance() -> Option<MaintenancePermit> {
    try_enter().then_some(MaintenancePermit)
}

/// Should a reclaim run now? Pure, so the window math is pinable without a
/// clock and without touching a process-global flag (#522).
///
/// `idle_for` is time since the last fleet activity — a turn in flight OR any
/// inbound message; `debt_for` is time since the reclaim first became due and
/// was deferred.
pub(crate) fn reclaim_is_due(mid_turn: bool, idle_for: Duration, debt_for: Duration) -> bool {
    crate::brain::agent::service::quiet_delivery::is_due(
        mid_turn,
        idle_for,
        debt_for,
        MEMORY_RECLAIM_QUIET_FOR,
        MEMORY_RECLAIM_MAX_DELAY,
    )
}

/// Record the first deferred tick, so the starvation cap has a start point.
fn arm_debt(now: Instant) {
    if let Ok(mut guard) = RECLAIM_DEBT_SINCE.lock()
        && guard.is_none()
    {
        *guard = Some(now);
    }
}

/// Nothing owed any more: drop the starvation start point.
fn clear_debt() {
    if let Ok(mut guard) = RECLAIM_DEBT_SINCE.lock() {
        *guard = None;
    }
}

/// One reclaim tick: decide, then run at most ONE bounded `#321` batch.
///
/// Panic-free by construction — every fallible call is matched and logged. A
/// panic here would kill the spawned loop silently and take the growth-stop
/// with it, and there is no supervisor to notice.
async fn reclaim_once() {
    let now = Instant::now();

    // The SHARED single-flight with the 24 h sweep: the two must never overlap,
    // and the permit releases on every exit path.
    let Some(_permit) = enter_maintenance() else {
        tracing::debug!("Memory reclaim: 24 h sweep in flight, skipping tick");
        return;
    };

    // The ticker's own writer of the activity clock. Its other writer is the
    // channel (telegram handler), so `idle_for` below measures quiet across
    // BOTH signals: a turn in flight, or any inbound message.
    let mid_turn = crate::brain::agent::service::session_routes::any_turn_in_flight();
    if mid_turn {
        crate::brain::agent::service::session_routes::note_activity();
    }
    let idle_for = crate::brain::agent::service::session_routes::last_activity()
        .map_or(Duration::ZERO, |t| now.duration_since(t));
    let debt_for = RECLAIM_DEBT_SINCE
        .lock()
        .ok()
        .and_then(|g| *g)
        .map_or(Duration::ZERO, |t| now.duration_since(t));
    let due = reclaim_is_due(mid_turn, idle_for, debt_for);

    // ONE decision line per tick: the gate's whole safety argument is these
    // four numbers, and a clock reset by inbound traffic is otherwise
    // unobservable. ~288 lines/day against a daemon log that has run 54 137
    // lines in an hour, so the instrument is far cheaper than the blindness.
    tracing::info!(
        mid_turn = mid_turn,
        idle_for_ms = idle_for.as_millis() as u64,
        debt_for_ms = debt_for.as_millis() as u64,
        due = due,
        "Memory reclaim tick"
    );

    if !due {
        arm_debt(now);
        return;
    }

    let store = match crate::memory::get_store() {
        Ok(s) => s,
        Err(e) => {
            tracing::warn!("Memory reclaim: store unavailable: {e}");
            return;
        }
    };

    // `spawn_blocking` is mandatory: a `std::sync::Mutex` guard cannot be held
    // across `.await`.
    let res = tokio::task::spawn_blocking(move || {
        let Ok(guard) = store.try_lock() else {
            // A walk or a search holds it: skip this tick, never pile on.
            return Err("store busy".to_string());
        };
        if guard.freelist_count() < MaintenanceKnobs::default().min_freelist_pages {
            return Ok(false); // nothing owed; cheap no-op tick
        }
        guard.vacuum_memory()
    })
    .await;

    match res {
        Ok(Ok(_)) => clear_debt(),
        Ok(Err(e)) => tracing::warn!("Memory reclaim skipped: {e}"),
        Err(e) => tracing::warn!("Memory reclaim join failed: {e}"),
    }
}
