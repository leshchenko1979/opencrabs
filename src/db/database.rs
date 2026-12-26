//! Database connection management, pool configuration, and extension traits.

use anyhow::{Context, Result};
use deadpool_sqlite::{Config, Hook, InteractError, Pool as DeadPool, Runtime};
use rusqlite_migration::{M, Migrations};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

/// Global pool handle set once on startup. Used by components that can't
/// otherwise receive a pool via dependency injection (e.g. CLI providers
/// that need to persist streaming progress directly to the DB without
/// waiting for tool_loop to batch-write at end of iteration).
static GLOBAL_POOL: OnceLock<Pool> = OnceLock::new();

/// Set once at startup when the integrity check finds corruption (#1779).
static DB_INTEGRITY_FAILED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Get the global DB pool if it has been set. Returns `None` before the
/// first `Database::connect` call (e.g. in unit tests).
pub fn global_pool() -> Option<&'static Pool> {
    GLOBAL_POOL.get()
}

/// Returns true (once) if the last startup integrity check detected corruption.
pub fn db_integrity_failed() -> bool {
    DB_INTEGRITY_FAILED.swap(false, std::sync::atomic::Ordering::Relaxed)
}

/// Non-consuming read of the same flag (#1779 defect 4).
///
/// `db_integrity_failed()` SWAPS, so the first reader wins and every later
/// reader sees `false`. The startup path in `cmd_chat_inner` runs before the TUI
/// is built, so a consuming read there would silence the banner for the one user
/// actually looking at a screen. Logging surfaces (daemon startup, `doctor`)
/// peek; the TUI banner keeps the consuming read.
pub fn db_integrity_failed_now() -> bool {
    DB_INTEGRITY_FAILED.load(std::sync::atomic::Ordering::Relaxed)
}

/// Type alias for database pool
pub type Pool = DeadPool;

/// Map deadpool InteractError to anyhow
pub fn interact_err(e: InteractError) -> anyhow::Error {
    anyhow::anyhow!("Database interact error: {}", e)
}

/// Build the full ordered migration list.
///
/// Extracted from [`Database::run_migrations`] so tests can prepare a
/// database at a specific version (e.g. `to_version(32)`) before exercising
/// the migration runner. Order and content are the migration contract:
/// never reorder or edit applied entries, only append new ones.
/// Every migration, oldest first. Adding one is adding its `include_str!`
/// here and nothing else: [`Database::MIGRATION_COUNT`] is this list's
/// length, so the count cannot drift from the list (#1354, after #1292).
pub(crate) const MIGRATION_SQL: &[&str] = &[
    include_str!("../migrations/20251028000001_initial_schema.sql"),
    include_str!("../migrations/20251028000002_modernize_schema.sql"),
    include_str!("../migrations/20251111000001_add_plans.sql"),
    include_str!("../migrations/20251113000001_add_plan_enhancements.sql"),
    include_str!("../migrations/20260224000001_add_a2a_tasks.sql"),
    include_str!("../migrations/20260226000001_add_session_provider.sql"),
    include_str!("../migrations/20260305000001_add_channel_messages.sql"),
    include_str!("../migrations/20260305000002_add_cron_jobs.sql"),
    include_str!("../migrations/20260306000001_add_usage_ledger.sql"),
    include_str!("../migrations/20260307000001_add_session_working_dir.sql"),
    include_str!("../migrations/20260308000001_add_pending_requests.sql"),
    include_str!("../migrations/20260330000001_pending_requests_channel_chat_id.sql"),
    include_str!("../migrations/20260402000001_add_cron_job_runs.sql"),
    include_str!("../migrations/20260412000001_add_feedback_ledger.sql"),
    include_str!("../migrations/20260415000001_add_tool_executions.sql"),
    include_str!("../migrations/20260415000002_add_session_category.sql"),
    include_str!("../migrations/20260415000003_fix_tool_executions_schema.sql"),
    include_str!("../migrations/20260416000001_add_message_input_tokens.sql"),
    include_str!("../migrations/20260421000001_add_message_thinking.sql"),
    include_str!("../migrations/20260426000001_add_recent_paths.sql"),
    include_str!("../migrations/20260507000001_add_cron_deliver_api_key.sql"),
    include_str!("../migrations/20260517000001_cron_jobs_text_recast.sql"),
    include_str!("../migrations/20260522000001_add_auto_title_attempted.sql"),
    include_str!("../migrations/20260529000001_add_channel_thread_id.sql"),
    include_str!("../migrations/20260606000001_add_message_cache_tokens.sql"),
    include_str!("../migrations/20260608000001_add_cron_job_profile.sql"),
    include_str!("../migrations/20260614000001_add_projects_and_file_size.sql"),
    include_str!("../migrations/20260626000001_add_goal_state.sql"),
    include_str!("../migrations/20260706000001_add_usage_ledger_provider.sql"),
    include_str!("../migrations/20260713000001_drop_orphaned_plans_tables.sql"),
    include_str!("../migrations/20260725000001_add_background_tasks.sql"),
    include_str!("../migrations/20260726000001_add_plan_cards.sql"),
    include_str!("../migrations/20260731000001_add_analytics_events.sql"),
    include_str!("../migrations/20260808000001_add_message_duration.sql"),
    include_str!("../migrations/20260822000001_add_a2a_context_sessions.sql"),
    include_str!("../migrations/20260826000001_add_session_bindings.sql"),
    include_str!("../migrations/20260828000001_pending_requests_origin.sql"),
    include_str!("../migrations/20260902000001_add_pending_followups.sql"),
    include_str!("../migrations/20260904000000_add_pending_followups_host_markdown.sql"),
    include_str!("../migrations/20260904120000_add_channel_messages_ship_plane.sql"),
    // FORK (#73): durable parked-tombstone store — death reports survive
    // restart storms instead of dying in the in-memory PARKED queue.
    include_str!("../migrations/20260905000000_add_pending_tombstones.sql"),
    // FORK (#111): durable notify queue — parked session_notify /
    // background-task pushes survive restarts and re-offer at boot.
    // Kept in filename order per the list invariant; databases already
    // stamped past this index are repaired by `heal_notify_queue` after
    // `to_latest` (#1401).
    include_str!("../migrations/20260906000001_add_notify_queue.sql"),
    // FORK (#138): durable seen-skills store — the post-compaction skill
    // inventory stamp (#125/#131) survives daemon restarts: every
    // mark_seen writes a row, boot hydrates the in-memory registry back.
    include_str!("../migrations/20260908000000_add_session_seen_skills.sql"),
    // Upstream (#1462-class): pending-requests thread id — slots AFTER the
    // fork's 20260908000000 (no version collision); prod DBs already past
    // this index are covered by the heal pass below.
    include_str!("../migrations/20260908000001_pending_requests_thread_id.sql"),
    // FORK (#150): skill glob gate — per-row compaction epoch on
    // session_seen_skills. NULL (pre-feature rows) == epoch 0.
    include_str!("../migrations/20260910000000_add_session_seen_skills_epoch.sql"),
    // #1510: projects.repo_remote, the adoption-only second identity. Appended
    // here in chronological filename order (index 45). Databases already stamped
    // past index 45 are repaired by `heal_project_repo_remote` after `to_latest` (#1401).
    include_str!("../migrations/20260912000001_add_project_repo_remote.sql"),
    // FORK (#180): boot classifier origin signal — records whether a session
    // binding was last refreshed by a text message or a button tap, so a
    // tap-initiated turn killed before its PROCESSING row is still a
    // candidate for recovery. NULL (pre-feature rows) == text semantics.
    include_str!("../migrations/20260912160000_session_bindings_last_origin.sql"),
    // FORK (#138 part 2): the active-skill flag. The re-injection driver and
    // the inventory stamp both read the ACTIVE set, which used to live only
    // in memory (`AgentService::active_skills`) and was born EMPTY after any
    // restart. Persisted here so boot hydrates it alongside the seen set.
    include_str!("../migrations/20260912210000_add_session_seen_skills_active.sql"),
    // FORK (#200): track whether a button-tap turn is actively in-flight
    // so boot classifier does not spuriously resume completed turns.
    include_str!("../migrations/20260913000001_session_bindings_turn_open_at.sql"),
    // #1529: WhatsApp newsletter poll cursors — watermark per-channel
    include_str!("../migrations/20260914000001_add_whatsapp_newsletter_cursors.sql"),
    // Trigger-gated cron execution: the probe command, its condition and the
    // goal-dispatch flag. ALTER TABLE ADD COLUMN, so appended last per the
    // list invariant above.
    include_str!("../migrations/20260915000001_add_cron_trigger_pipeline.sql"),
    // FORK (#299): evidence-backed goal judge — declared criteria + the
    // consecutive-Uncertain counter that parks a non-converging goal.
    include_str!("../migrations/20260918000001_add_goal_criteria.sql"),
    // FORK (#299): the judge's last per-criterion evaluation, so `status` can
    // report it without re-invoking the model.
    include_str!("../migrations/20260918000002_add_goal_criterion_evaluations.sql"),
    // FORK (#344): the durable await record — what a lane is waiting on when
    // it ends its turn on an EXTERNAL completion (a CI run, a peer lane, the
    // owner gate). Read by an OR-path beside the WAKE_RECENT_SECS freshness
    // gate, so a stale binding carrying a wait is still classified. NULL
    // `await_at` (pre-feature rows) == not awaiting.
    include_str!("../migrations/20260919000001_session_bindings_await.sql"),
    // #1648: L1 exact-decision-reuse ring — versioned decision cache table.
    // Idempotent CREATE + index, so no heal pass needed for stamp drift
    // (same rationale as the #1529 entry above); nothing reads or writes it
    // until the [decisions] tooling lands (PR2). Appended last per the list
    // invariant.
    include_str!("../migrations/20260921000001_add_decision_cache.sql"),
    // #1648 PR2: per-tier counters behind the release-day keep-or-cut call
    // (shadow would-hits, live reuses). Idempotent CREATE, so no heal pass;
    // appended last per the list invariant.
    include_str!("../migrations/20260921000002_add_decision_stats.sql"),
    // #1721: stable chat identity on sessions (column + backfill + dedup +
    // unique index). Column add is idempotent-safe; the dedup must run
    // before the unique index or duplicated keys fail the migration.
    include_str!("../migrations/20260925220000_add_session_channel_chat_key.sql"),
    // #1705: audit-trail READ + OUTCOME columns — turn_retrievals (one row
    // per read-class retrieval) and turn_outcomes (mechanical per-turn
    // verdict). Idempotent CREATE + indexes; both stay empty until
    // [features] audit_recording = true, and nothing reads them except the
    // /audit viewer. Appended last per the list invariant.
    include_str!("../migrations/20260926000001_add_audit_turn_retrievals.sql"),
    // FORK (#544): the one-shot retirement flag. A cron job with
    // `run_once = 1` is disabled by the same dispatch-time schedule advance
    // that moves every job's `next_run_at`, so a spent one-shot reads
    // `enabled = 0` instead of parking armed until the same date next year.
    include_str!("../migrations/20260927000001_add_cron_run_once.sql"),
    // FORK (#763): the process exit code as its own column. `status` folded the
    // code into success/error, so an intentional `rc != 0` read as a tool
    // failure (25,013 of 30,933 error rows on the ops DB were `bash`,
    // 6.0137 % of all bash rows). Nullable; pre-feature rows stay NULL and are
    // deliberately NOT back-classified. Appended after the then-newest entry
    // per the list invariant, and covered by `heal_tool_executions_exit_code`
    // after `to_latest` so a database stamped past this index still gains the
    // column (#1401 class).
    include_str!("../migrations/20261002000001_add_tool_executions_exit_code.sql"),
    // Restore the `tool_executions(message_id)` index that
    // `20260415000003_fix_tool_executions_schema.sql` dropped: that migration
    // rebuilds the table (`DROP TABLE` + bare `CREATE TABLE`) and never
    // re-creates the indexes declared with it, so every database that ran it
    // lost the index for good. Appended last per the list invariant; without
    // it the retention prune's `WHERE message_id IN (...)` DELETE is a full
    // table scan inside the write-lock-holding transaction.
    //
    // Dated `…000002` rather than `…000001`: upstream's newest migration is
    // `20261009000001_pending_requests_channel_message_id.sql`, absent here, so
    // the `…000001` slot is already spoken for on the tracker this will be
    // merged with — one unique timestamp per migration, per the tree's own
    // convention (`20260921000001` / `20260921000002`).
    include_str!("../migrations/20261009000002_recreate_tool_executions_message_id_index.sql"),
    // Index `messages(created_at)` for the retention prune (#278). The prune's
    // `DELETE FROM messages WHERE created_at < ?` had no supporting index, so it
    // full-scanned a table holding ~78 % of the database's bytes inside the
    // write-lock-holding transaction. Appended last per the list invariant; no
    // `MIGRATION_EFFECTS` declaration is owed (that window is contiguous and
    // ends far below this entry).
    include_str!("../migrations/20261010000001_add_messages_created_at_index.sql"),
    // #916: `tool_executions(session_id)` and `tool_executions(created_at)`.
    // The table was indexed on `message_id` only, so every per-session and
    // per-time read — including the per-session self-read the harness asks
    // every lane to perform — was a full scan of a 1.1 GB table. Both indexes
    // existed only as hand-built stopgaps on the live profile, so a rebuilt
    // store started bare; `IF NOT EXISTS` makes this a no-op where they are
    // already present and creates them everywhere else. Appended last per the
    // list invariant; no `MIGRATION_EFFECTS` declaration is owed (that window
    // is contiguous and ends far below this entry).
    include_str!("../migrations/20261120000001_add_tool_executions_session_created_indexes.sql"),
    // #964: the background-task row carries its own OUTCOME (status, exit_code,
    // completed_at, both capture paths) instead of leaving it only in the
    // per-run status JSON — and the completion path now UPDATES the row rather
    // than deleting it, so the record that names the run can say how it ended.
    // Five nullable columns, no backfill: a pre-migration row renders `unknown`,
    // never `success`. Appended last per the list invariant; no
    // `MIGRATION_EFFECTS` declaration is owed (that window is contiguous and
    // ends far below this entry).
    include_str!("../migrations/20261122000001_add_background_task_outcome.sql"),
    // #969: `cron_jobs.deliver_mode` splits a cron job's send permission from
    // harness auto-delivery. `always` is the DEFAULT so every pre-existing row
    // keeps posting exactly as it did. Appended last per the list invariant; no
    // `MIGRATION_EFFECTS` declaration is owed — that window is the contiguous
    // replay-crash set ending at HEAD 59, and the contiguity test forbids
    // declaring anything above it. A database stamped past this index gains the
    // column from `heal_cron_deliver_mode` after `to_latest` (#1401 class).
    include_str!("../migrations/20261123000001_add_cron_deliver_mode.sql"),
    // HEAD 66 — `20261125000001_add_notify_queue_history_text.sql` (#1024).
    // Carries a parked push's durable history record across a restart; without
    // it a sub-agent completion that parks degrades back to the display tag.
    // Appended last per the list invariant; no `MIGRATION_EFFECTS` declaration
    // is owed (same reasoning as the entry above), and a database stamped past
    // this index gains the column from `heal_notify_queue_history_text`.
    include_str!("../migrations/20261125000001_add_notify_queue_history_text.sql"),
    // HEAD 67 — `20261126000001_add_pending_tombstones_history_text.sql`
    // (#1024). `pending_tombstones` is the OTHER durable parking store, and it
    // is not a redundant twin: `persist_tombstone`'s callers reach
    // `deliver_or_park` directly, never `parking_route`, so no `notify_queue`
    // row exists on that path and this column is the only durable copy of a
    // boot-produced report. Appended last per the list invariant; a database
    // stamped past this index gains the column from
    // `heal_pending_tombstones_history_text`.
    include_str!("../migrations/20261126000001_add_pending_tombstones_history_text.sql"),
    // `messages.resolved_model` (#1046) is deliberately NOT an entry here: a
    // new index raises `MIGRATION_COUNT` and re-arms the pre-migration
    // `VACUUM INTO` on every profile (155 s / 637 MB default, ~331 s /
    // 1.31 GB ops, behind a 90 s cap — #1034). The column arrives from
    // `heal_messages_resolved_model` instead, the same trade
    // `sessions.parent_session_id` makes.
];

pub(crate) fn build_migrations() -> Migrations<'static> {
    Migrations::new(MIGRATION_SQL.iter().copied().map(M::up).collect())
}

/// Heal a database that partially carries migration 33's artifacts (#937).
///
/// If any of the three `tool_executions` columns added by migration 33
/// already exist, add whichever are missing and make sure the analytics
/// tables and indexes exist, then return `true` so the caller stamps
/// `user_version` to 33. When nothing pre-exists returns `false` and the
/// normal migration runs as-is.
///
/// The schema below mirrors `src/migrations/20260731000001_add_analytics_events.sql`,
/// which stays the source of truth — keep both in sync.
pub(crate) fn heal_analytics_migration_33(conn: &rusqlite::Connection) -> rusqlite::Result<bool> {
    let cols: std::collections::HashSet<String> = conn
        .prepare("PRAGMA table_info(tool_executions)")?
        .query_map([], |r| r.get::<_, String>(1))?
        .filter_map(Result::ok)
        .collect();

    let pre_existing = ["provider", "model", "duration_ms"]
        .iter()
        .any(|c| cols.contains(*c));
    if !pre_existing {
        return Ok(false);
    }

    if !cols.contains("provider") {
        conn.execute_batch("ALTER TABLE tool_executions ADD COLUMN provider TEXT;")?;
    }
    if !cols.contains("model") {
        conn.execute_batch("ALTER TABLE tool_executions ADD COLUMN model TEXT;")?;
    }
    if !cols.contains("duration_ms") {
        conn.execute_batch("ALTER TABLE tool_executions ADD COLUMN duration_ms INTEGER;")?;
    }

    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS phantom_events (
            id TEXT PRIMARY KEY,
            session_id TEXT NOT NULL DEFAULT '',
            provider TEXT,
            model TEXT,
            detected_at INTEGER NOT NULL DEFAULT (strftime('%s', 'now')),
            resolved INTEGER NOT NULL DEFAULT 0,
            retry_count INTEGER NOT NULL DEFAULT 0,
            tools_after_retry INTEGER NOT NULL DEFAULT 0
        );
        CREATE INDEX IF NOT EXISTS idx_phantom_events_detected_at ON phantom_events(detected_at);
        CREATE INDEX IF NOT EXISTS idx_phantom_events_session ON phantom_events(session_id);
        CREATE TABLE IF NOT EXISTS streaming_recoveries (
            id TEXT PRIMARY KEY,
            session_id TEXT NOT NULL DEFAULT '',
            provider TEXT,
            model TEXT,
            recovered_at INTEGER NOT NULL DEFAULT (strftime('%s', 'now')),
            tool_count INTEGER NOT NULL DEFAULT 1
        );
        CREATE INDEX IF NOT EXISTS idx_streaming_recoveries_at ON streaming_recoveries(recovered_at);
        CREATE TABLE IF NOT EXISTS brain_verify_events (
            id TEXT PRIMARY KEY,
            file_name TEXT NOT NULL,
            event_type TEXT NOT NULL DEFAULT 'pass',
            violations TEXT,
            created_at INTEGER NOT NULL DEFAULT (strftime('%s', 'now'))
        );
        CREATE INDEX IF NOT EXISTS idx_brain_verify_events_at ON brain_verify_events(created_at);",
    )?;

    tracing::info!(
        "Healed partial migration 33 state in tool_executions — analytics schema completed, advancing to version 33"
    );
    Ok(true)
}

/// Database connection manager
pub struct Database {
    pub(crate) pool: Pool,
    /// The file the pool is backed by, or `None` for an in-memory database.
    ///
    /// Kept next to the pool rather than read off a connection because the
    /// pre-migration integrity check must reach the image *without* borrowing a
    /// pooled connection (#1779 defect 2): on a torn image `post_create` fails
    /// and the pool never yields one.
    pub(crate) db_path: Option<String>,
}

/// Apply the `-wal` cap to a connection that is NOT from the pool (#1062).
///
/// `PRAGMA journal_size_limit` is PER-CONNECTION, and reading it back from a
/// fresh connection returns `-1` regardless of what any other connection
/// carries, so this cannot be a global setting: every connection that writes
/// the file must apply it or that connection keeps the WAL ratchet alive on
/// its own writes. [`apply_pragmas`] is the pooled path; the memory store
/// builds its own `rusqlite::Connection` in `Store::open` and in
/// `clear_skipped_placeholders`, and both call this.
///
/// One value, one application: [`WAL_JOURNAL_SIZE_LIMIT`] is the single home
/// for the number, so the pooled cap and the memory-store cap cannot drift.
///
/// # Errors
///
/// Returns the `rusqlite` error from the pragma itself; callers map it into
/// their own error type.
pub(crate) fn apply_wal_journal_size_limit(
    conn: &rusqlite::Connection,
) -> std::result::Result<(), rusqlite::Error> {
    // The pragma takes no bind parameter; the value is a const, so there is no
    // injection surface.
    conn.execute_batch(&format!(
        "PRAGMA journal_size_limit = {WAL_JOURNAL_SIZE_LIMIT};"
    ))
}

/// Apply PRAGMA settings to a rusqlite connection.
///
/// WAL mode, busy timeout, synchronous NORMAL, 64 MB page cache, and
/// `journal_size_limit = 64 MiB` — the cap that bounds the `-wal` sidecar
/// (#354). The cap lives here, in the pool's `post_create` hook, so every
/// pooled connection carries it from creation: it is per-connection, and a
/// connection without it keeps the WAL ratchet alive on its own writes.
fn apply_pragmas(conn: &rusqlite::Connection) -> std::result::Result<(), rusqlite::Error> {
    conn.execute_batch(
        "PRAGMA journal_mode = WAL;
         PRAGMA busy_timeout = 30000;
         PRAGMA synchronous = NORMAL;
         PRAGMA cache_size = -65536;",
    )?;
    // Per-connection, so it MUST be applied here rather than in the maintenance
    // sweep: a connection without it keeps the ratchet. Shared with the
    // non-pooled writers (#1062) so the cap has one home and one pattern.
    apply_wal_journal_size_limit(conn)
}

/// PRAGMA settings for in-memory test databases.
///
/// WAL is a no-op (no file to journal to) but with `cache=shared` it triggers
/// spurious `database table is locked` (SQLITE_LOCKED, code 262) failures
/// under concurrent writers in release mode — the auto_title_e2e_test reliably
/// fell over here. MEMORY journal is the right mode for `:memory:` and shared
/// in-memory URIs; foreign keys stay on so FK violations still surface.
fn apply_pragmas_in_memory(
    conn: &rusqlite::Connection,
) -> std::result::Result<(), rusqlite::Error> {
    conn.execute_batch(
        "PRAGMA journal_mode = MEMORY;
         PRAGMA busy_timeout = 30000;
         PRAGMA synchronous = OFF;
         PRAGMA foreign_keys = ON;",
    )
}

/// Hard ceiling on the `-wal` sidecar, enforced by SQLite at the next
/// checkpoint that completes (#354).
///
/// `PRAGMA journal_size_limit` is PER-CONNECTION: a connection that does not
/// carry it keeps the ratchet alive, so it is applied in `apply_pragmas` for
/// every pooled connection. It truncates the file at the checkpoint RESET
/// that follows a completed checkpoint, i.e. on the next write — a bare
/// `wal_checkpoint(PASSIVE)` leaves the file unchanged.
///
/// A pinned reader suspends the cap: the WAL grows by the bytes written
/// while the pin holds and is reclaimed at the first checkpoint to complete
/// after it clears.
pub const WAL_JOURNAL_SIZE_LIMIT: u64 = 64 * 1024 * 1024;

/// Alias of [`WAL_JOURNAL_SIZE_LIMIT`]: the "big enough to bother" threshold
/// for a best-effort `TRUNCATE` and the "never grow past this" cap are the
/// same number, so they cannot drift apart.
///
/// A `PASSIVE` checkpoint resets the WAL write position but never shrinks the
/// file, so its size stays at the all-time high-water mark; a `VACUUM` pushes
/// every page through the WAL and raises that mark to roughly the database
/// size. The `TRUNCATE` below the cap is therefore attempted only once the
/// sidecar has actually grown past this threshold.
pub const WAL_TRUNCATE_MIN_BYTES: u64 = WAL_JOURNAL_SIZE_LIMIT;

/// Freelist level above which the maintenance sweep SKIPS the bulk memory GC
/// (#522).
///
/// `gc_orphans` is a bulk `DELETE`, so it can add GiB to the freelist in one
/// sweep while the bounded reclaim removes 16 MiB — the holes then outlive the
/// budget that was meant to pay for them. This cap gates the DELETE side only:
/// once the freelist is already this large, more holes are not what the file
/// needs. 65 536 pages at a 4 KiB page size is 256 MiB.
///
/// The reclaim side is unaffected — a sweep over the cap still runs its
/// bounded reclaim, so the file keeps shrinking while the GC stands down.
pub const MEMORY_GC_FREELIST_CAP: i64 = 65_536;

/// Every tunable value the maintenance sweep reads (#321 Part A3).
///
/// These were literals at the call sites (`1024`, [`WAL_TRUNCATE_MIN_BYTES`]),
/// so the sweep's cost could only be changed by editing the sweep itself. They
/// now live in one place, which is also what makes the per-sweep budget a value
/// rather than a constant buried in the maintenance path.
#[derive(Debug, Clone, Copy)]
pub struct MaintenanceKnobs {
    /// Free pages required before a reclaim is attempted at all.
    pub min_freelist_pages: i64,
    /// Freelist level above which the bulk memory GC is skipped (#522).
    ///
    /// See [`MEMORY_GC_FREELIST_CAP`] for why the *delete* side needs a ceiling
    /// of its own. Injected as `0` / `i64::MAX` in tests to pin both arms.
    pub memory_gc_freelist_cap: i64,
    /// Size (bytes) the `-wal` sidecar must exceed before a `TRUNCATE`
    /// checkpoint is attempted (#298).
    pub wal_truncate_min_bytes: u64,
    /// Pages reclaimed per sweep by the bounded reclaim (#321 Part A2).
    ///
    /// This is the bound on the write-lock hold: the monolithic `VACUUM;` held
    /// it for 119.8 s on `opencrabs.db` because its cost is proportional to the
    /// whole file, while a bounded reclaim's cost is proportional to this
    /// number. At the 4096-page default with a 4096-byte page size that is
    /// 16 MiB per sweep, and the sweep runs once every 24 h
    /// (`MaintenanceService::spawn_periodic` in `src/cli/ui.rs`), so the
    /// default capacity is 16 MiB/day. Measured 2026-09-23 on the healed
    /// `memory.db`: 123 786 pages (483.5 MiB) holding 1 133 free pages
    /// (4.43 MiB, 0.92 % of pages), against a measured churn of 3.44 GiB/day —
    /// 3 522.6 MiB/day against a 16 MiB/day budget, a ~220x shortfall. The
    /// budget is a floor on growth, never a fix for the writers that punch the
    /// holes (#522).
    pub reclaim_pages_per_sweep: i64,
}

impl Default for MaintenanceKnobs {
    fn default() -> Self {
        Self {
            min_freelist_pages: 1024,
            memory_gc_freelist_cap: MEMORY_GC_FREELIST_CAP,
            wal_truncate_min_bytes: WAL_TRUNCATE_MIN_BYTES,
            reclaim_pages_per_sweep: 4096,
        }
    }
}

/// True when `conn` is journaling in WAL mode, i.e. a `-wal` sidecar exists.
fn is_wal_mode(conn: &rusqlite::Connection) -> bool {
    conn.query_row("PRAGMA journal_mode;", [], |row| row.get::<_, String>(0))
        .map(|mode| mode.eq_ignore_ascii_case("wal"))
        .unwrap_or(false)
}

/// Size in bytes of the `-wal` sidecar for `conn`, or 0 when there is none.
fn wal_size_bytes(conn: &rusqlite::Connection) -> u64 {
    if !is_wal_mode(conn) {
        return 0;
    }
    conn.path()
        .map(|p| PathBuf::from(format!("{p}-wal")))
        .and_then(|p| std::fs::metadata(p).ok())
        .map(|m| m.len())
        .unwrap_or(0)
}

/// Consecutive sweeps whose `TRUNCATE` checkpoint was blocked (#354 step 4b).
///
/// A checkpoint that stays blocked is a long-lived reader pinning a snapshot,
/// which SQLite's own documentation classes as an application defect rather
/// than a tuning problem: the cap bounds the file, it does not free the frames.
/// Reset on any completed checkpoint; escalate so the cause cannot hide behind
/// a healthy-looking sidecar.
static WAL_TRUNCATE_BLOCKED_STREAK: std::sync::atomic::AtomicU32 =
    std::sync::atomic::AtomicU32::new(0);

/// Consecutive blocked `TRUNCATE` attempts observed by this process (#354).
///
/// Test-only: production reads the streak through the log line, which is the
/// whole point of counting it.
#[cfg(test)]
pub(crate) fn wal_truncate_blocked_streak() -> u32 {
    WAL_TRUNCATE_BLOCKED_STREAK.load(std::sync::atomic::Ordering::Relaxed)
}

/// Final maintenance step: shrink the `-wal` sidecar when it has grown past
/// `min_bytes`, returning whether it was truncated (#298).
///
/// `TRUNCATE` waits the full busy timeout and *then* fails when a reader is
/// pinned to an older snapshot, so waiting longer does not help: the cap set in
/// [`apply_pragmas`] is what bounds the file, and this is a best-effort
/// immediate reclaim beneath it. The attempt runs on a 2 s timeout so a doomed
/// checkpoint cannot stall the sweep's other legs.
fn truncate_wal_if_large(conn: &rusqlite::Connection, db_name: &str, min_bytes: u64) -> bool {
    let before = wal_size_bytes(conn);

    if before < min_bytes {
        // Report the cap the LIVE connection carries, not the one the code
        // intended: `journal_size_limit` is per-connection, so a `-1` here is
        // the signal that this connection escaped `apply_pragmas` (#354).
        let journal_limit: i64 = conn
            .query_row("PRAGMA journal_size_limit;", [], |row| row.get(0))
            .unwrap_or(-1);
        tracing::debug!(
            wal_bytes = before,
            min_bytes,
            journal_size_limit = journal_limit,
            db = db_name,
            "Skipping WAL truncate: sidecar below reclamation threshold"
        );
        return false;
    }

    // Yield fast: once the cap exists a doomed TRUNCATE buys nothing, and
    // waiting the full 30 s only delays the sweep's other legs.
    let _ = conn.execute_batch("PRAGMA busy_timeout = 2000;");
    let checkpoint = conn.query_row("PRAGMA wal_checkpoint(TRUNCATE);", [], |row| {
        Ok((
            row.get::<_, i64>(0)?,
            row.get::<_, i64>(1)?,
            row.get::<_, i64>(2)?,
        ))
    });
    // Unconditional: it must cover the `Err` arm too, and it must run before
    // the `match` so no arm can return with a 2 s timeout left on a pooled
    // connection.
    let _ = conn.execute_batch("PRAGMA busy_timeout = 30000;");

    match checkpoint {
        Ok((0, log_pages, checkpointed)) => {
            WAL_TRUNCATE_BLOCKED_STREAK.store(0, std::sync::atomic::Ordering::Relaxed);
            tracing::info!(
                db = db_name,
                wal_bytes_before = before,
                wal_bytes_after = wal_size_bytes(conn),
                log_pages,
                checkpointed,
                "WAL truncated after maintenance (#298)"
            );
            true
        }
        // A blocked TRUNCATE is a ROW (`busy=1`), never an `Err` — do not fold
        // this arm into the error arm below.
        Ok((busy, log_pages, checkpointed)) => {
            let streak =
                WAL_TRUNCATE_BLOCKED_STREAK.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
            if streak >= 3 {
                tracing::warn!(
                    db = db_name,
                    wal_bytes = before,
                    busy,
                    log_pages,
                    checkpointed,
                    streak,
                    "checkpoint starvation: {streak} consecutive sweeps blocked; a long-lived read transaction is pinning the WAL (see #354)"
                );
            } else {
                tracing::warn!(
                    db = db_name,
                    wal_bytes = before,
                    busy,
                    log_pages,
                    checkpointed,
                    "WAL TRUNCATE checkpoint blocked by an active reader; deferring to the next maintenance cycle (#298)"
                );
            }
            false
        }
        Err(e) if is_busy_or_locked(&e) => {
            let streak =
                WAL_TRUNCATE_BLOCKED_STREAK.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
            tracing::warn!(
                db = db_name,
                wal_bytes = before,
                error = %e,
                streak,
                "WAL TRUNCATE checkpoint hit lock contention; yielding gracefully until the next maintenance cycle (#298)"
            );
            false
        }
        Err(e) => {
            tracing::debug!(
                db = db_name,
                error = %e,
                "WAL TRUNCATE checkpoint failed"
            );
            false
        }
    }
}

/// One-time conversion of a file database to incremental auto-vacuum (#321 Part A1).
///
/// `auto_vacuum` defaults to `NONE` (0), under which the only way to hand free
/// pages back to the filesystem is a full `VACUUM` — whose write-lock hold is
/// proportional to the whole file (measured: 119.8 s on `opencrabs.db`). Under
/// `INCREMENTAL` (2) the same reclaim is available in bounded chunks via
/// `PRAGMA incremental_vacuum(N)`, which is what makes a sweep's hold
/// proportional to N instead of to the database size.
///
/// The pragma alone is a NO-OP on a database that already has tables — a probe
/// read `0` straight back after setting it — so it must be followed by a
/// `VACUUM` for the conversion to take effect. That `VACUUM` is the last
/// unbounded hold in this path, which is why the conversion is attempted on
/// every sweep until it succeeds: it happens once in the life of the file and
/// every later sweep is bounded.
///
/// It cannot live in a migration: `rusqlite_migration` runs inside a
/// transaction and `VACUUM` is rejected there ("cannot VACUUM from within a
/// transaction").
///
/// Returns `true` when this call performed the conversion.
fn ensure_incremental_autovacuum(
    conn: &rusqlite::Connection,
    db_name: &str,
) -> rusqlite::Result<bool> {
    // An in-memory database has no file to return pages to, and `auto_vacuum`
    // is documented to have no effect on one — nothing to convert.
    if !conn.path().is_some_and(|p| !p.is_empty()) {
        return Ok(false);
    }

    let before: i64 = conn
        .query_row("PRAGMA auto_vacuum;", [], |row| row.get(0))
        .unwrap_or(0);

    if before == 2 {
        return Ok(false);
    }

    // Yield fast if the conversion meets contention: a failure here is retried
    // on the next sweep, so a fast fail beats a 30 s stall (#273 behaviour).
    let _ = conn.execute_batch("PRAGMA busy_timeout = 2000;");
    let converted = conn.execute_batch("PRAGMA auto_vacuum = INCREMENTAL; VACUUM;");
    let _ = conn.execute_batch("PRAGMA busy_timeout = 30000;");

    match converted {
        Ok(()) => {
            let after: i64 = conn
                .query_row("PRAGMA auto_vacuum;", [], |row| row.get(0))
                .unwrap_or(0);
            tracing::info!(
                db = db_name,
                auto_vacuum_before = before,
                auto_vacuum_after = after,
                "Converted database to incremental auto-vacuum (#321)"
            );
            Ok(true)
        }
        Err(e) if is_busy_or_locked(&e) => {
            tracing::warn!(
                db = db_name,
                error = %e,
                "auto-vacuum conversion met lock or busy contention; yielding until the next maintenance cycle (#273)"
            );
            Ok(false)
        }
        Err(e) => Err(e),
    }
}

/// Drain a bounded `PRAGMA incremental_vacuum(N)` to completion.
///
/// `Connection::execute_batch` steps each statement exactly ONCE
/// (rusqlite 0.38.0, `src/lib.rs:546`), and `PRAGMA incremental_vacuum(N)`
/// frees one page per step — so executing it once reclaims a single page
/// whatever `N` is. The budget test caught exactly that: with a 100-page
/// budget the freelist went 602 -> 601.
///
/// `Statement::step` is `pub(super)` (rusqlite 0.38.0, `src/statement.rs:862`)
/// and cannot be called from here, so the statement is drained through `Rows`,
/// whose `advance` steps until the statement reports done
/// (rusqlite 0.38.0, `src/row.rs:215`).
///
/// The error is returned unchanged, so the `#273` busy/locked yield still
/// applies to a reclaim that meets contention.
fn reclaim_incremental_vacuum(conn: &rusqlite::Connection, pages: i64) -> rusqlite::Result<()> {
    let mut stmt = conn.prepare(&format!("PRAGMA incremental_vacuum({pages});"))?;
    let mut rows = stmt.query([])?;
    let mut steps: i64 = 0;
    while rows.next()?.is_some() {
        steps += 1;
    }
    tracing::debug!(
        pages_budget = pages,
        steps,
        "incremental_vacuum drained to completion (#321)"
    );
    Ok(())
}

/// Bounded reclaim, guarded by the freelist threshold (#273, #321 Part A2/A4).
///
/// Reclaims `knobs.reclaim_pages_per_sweep` pages per sweep instead of running
/// a monolithic `VACUUM;`, whose write-lock hold is proportional to the whole
/// file (measured: 119.8 s on `opencrabs.db`) and therefore far past the 30 s
/// writer `busy_timeout`. The bounded hold is proportional to the budget, which
/// is what keeps it inside the timeout. It still takes a write lock, so it can
/// still meet contention and yields via the #273 path below.
///
/// Catches `SQLITE_BUSY` (code 5) / `SQLITE_LOCKED` (code 6) to yield
/// gracefully to high-priority foreground queries.
fn vacuum_if_fragmented(
    conn: &rusqlite::Connection,
    db_name: &str,
    knobs: MaintenanceKnobs,
) -> rusqlite::Result<bool> {
    let freelist_count: i64 = conn
        .query_row("PRAGMA freelist_count;", [], |row| row.get(0))
        .unwrap_or(0);

    if freelist_count < knobs.min_freelist_pages {
        tracing::debug!(
            freelist_count,
            min_freelist_pages = knobs.min_freelist_pages,
            db = db_name,
            "Skipping reclaim: free page count below reclamation threshold"
        );
        return Ok(false);
    }

    tracing::info!(
        freelist_count,
        db = db_name,
        pages_budget = knobs.reclaim_pages_per_sweep,
        "Freelist threshold met; attempting bounded reclaim"
    );

    // Temporary short busy timeout during the reclaim to yield fast on contention
    let _ = conn.execute_batch("PRAGMA busy_timeout = 2000;");

    // ALWAYS an explicit N. A bare `PRAGMA incremental_vacuum;` reclaims the
    // ENTIRE freelist and would re-introduce the unbounded hold this exists to
    // bound — the hold is proportional to N, not to the size of the file.
    //
    // Draining matters as much as the `N`: the statement frees one page per
    // step, so a single step reclaims one page whatever `N` is (see
    // `reclaim_incremental_vacuum`).
    let pages = knobs.reclaim_pages_per_sweep;
    let reclaim_res = reclaim_incremental_vacuum(conn, pages);

    // Restore standard 30s busy timeout
    let _ = conn.execute_batch("PRAGMA busy_timeout = 30000;");

    match reclaim_res {
        Ok(()) => {
            let freelist_after: i64 = conn
                .query_row("PRAGMA freelist_count;", [], |row| row.get(0))
                .unwrap_or(0);
            let reclaimed_pages = freelist_count.saturating_sub(freelist_after);
            tracing::info!(
                db = db_name,
                reclaimed_pages,
                freelist_before = freelist_count,
                freelist_after,
                pages_budget = knobs.reclaim_pages_per_sweep,
                "Bounded incremental reclaim completed (#321)"
            );
            Ok(true)
        }
        Err(e) => {
            if is_busy_or_locked(&e) {
                tracing::warn!(
                    db = db_name,
                    error = %e,
                    "Reclaim encountered database lock or busy contention; yielding gracefully until next maintenance cycle (#273)"
                );
                Ok(false)
            } else {
                Err(e)
            }
        }
    }
}

/// Execute safe maintenance on a SQLite connection (#273, #298).
///
/// Steps:
/// 1. Run `PRAGMA optimize;` to update SQLite query planner index statistics.
/// 2. Run `PRAGMA wal_checkpoint(PASSIVE);` to checkpoint WAL pages without blocking active readers/writers.
/// 3. Convert the file to incremental auto-vacuum if it is not already (#321 Part A1).
///    This is the ONLY rowid-renumbering `VACUUM` in the sweep, and it is a
///    one-time event: `PRAGMA auto_vacuum = 2` early-returns once converted.
/// 4. Inspect `PRAGMA freelist_count`: if free pages >= `knobs.min_freelist_pages`,
///    reclaim up to `knobs.reclaim_pages_per_sweep` pages. The reclaim is
///    `PRAGMA incremental_vacuum`, which frees pages without moving any row, so
///    it cannot renumber a rowid (see the return value below).
/// 5. If the `-wal` sidecar exceeds `knobs.wal_truncate_min_bytes`, run
///    `PRAGMA wal_checkpoint(TRUNCATE);` to return the reclaimed space to disk (#298).
/// 6. Catches `SQLITE_BUSY` (code 5) / `SQLITE_LOCKED` on vacuum to yield gracefully to high-priority queries.
///
/// The `-wal` sidecar is capped at [`WAL_JOURNAL_SIZE_LIMIT`] on every pooled
/// connection (see `apply_pragmas`), so step 5 is a best-effort *immediate*
/// reclaim beneath that cap rather than the mechanism that bounds the file: it
/// wins only when no reader holds a snapshot below the current frame (#354).
///
/// Returns whether a rowid-renumbering `VACUUM` was performed.
///
/// `true` means exactly one thing: step 3 converted the file to incremental
/// auto-vacuum, i.e. a full `VACUUM` ran and every rowid in the file may have
/// moved (#1120). The bounded reclaim in step 4 is `PRAGMA incremental_vacuum`,
/// which frees pages from the freelist WITHOUT relocating a single row, so it
/// never renumbers a rowid — and `VACUUM INTO` (the migration snapshot) writes
/// a different file and never touches this one. Consumers that hold rowid
/// references — the external-content `messages_fts` index above all — must read
/// this flag, not "did the sweep touch the database", because only this one
/// operation invalidates them.
///
/// Measured 2026-11-29: the sweep previously treated this as "did we reclaim
/// anything", so the FTS `integrity-check` ran on every sweep once the freelist
/// crossed 1024 pages — an O(all content) WRITE transaction whose hold reached
/// 8m15s on `ops` (5.4x the 91.75 s writer retry budget), losing a Telegram
/// message to `database is locked`.
pub fn execute_safe_maintenance(
    conn: &rusqlite::Connection,
    db_name: &str,
    knobs: MaintenanceKnobs,
) -> rusqlite::Result<bool> {
    // 1. Optimize query planner statistics
    if let Err(e) = conn.execute_batch("PRAGMA optimize;") {
        tracing::debug!("PRAGMA optimize on {db_name} failed: {e}");
    }

    // 2. Passive WAL checkpoint (does not block readers or writers)
    if let Err(e) = conn.execute_batch("PRAGMA wal_checkpoint(PASSIVE);") {
        tracing::debug!("PRAGMA wal_checkpoint(PASSIVE) on {db_name} failed: {e}");
    }

    // 3. One-time conversion to incremental auto-vacuum, so the reclaim
    //    below is bounded instead of proportional to the whole file.
    //
    //    `renumbered` is the return value of the whole function and it means
    //    "a full `VACUUM` ran, so rowids may have moved" (#1120). Only this
    //    conversion can do that, and only once per database — `auto_vacuum = 2`
    //    early-returns on every later sweep.
    let renumbered = ensure_incremental_autovacuum(conn, db_name)?;

    // 4. Conditional reclaim. `PRAGMA incremental_vacuum` frees freelist pages
    //    without relocating a row, so its result is deliberately NOT the return
    //    value: a reclaim is not a renumbering, and reporting it as one made the
    //    FTS verify leg pay an O(all content) write on every sweep (#1120).
    let _reclaimed = vacuum_if_fragmented(conn, db_name, knobs)?;

    // 5. Reclaim the WAL sidecar. Runs on every sweep regardless of whether
    //    VACUUM ran: a WAL can reach its high-water mark without one, and the
    //    VACUUM path is the case that pushes it to the database size (#298).
    truncate_wal_if_large(conn, db_name, knobs.wal_truncate_min_bytes);

    Ok(renumbered)
}

/// Helper to check if a rusqlite error is SQLITE_BUSY or SQLITE_LOCKED.
fn is_busy_or_locked(err: &rusqlite::Error) -> bool {
    match err {
        rusqlite::Error::SqliteFailure(err_code, _) => {
            // SQLITE_BUSY (code 5) or SQLITE_LOCKED (code 6)
            err_code.extended_code == 5
                || err_code.extended_code == 6
                || err_code.extended_code == 261 // SQLITE_BUSY_RECOVERY
                || err_code.extended_code == 517 // SQLITE_BUSY_SNAPSHOT
                || err_code.extended_code == 262 // SQLITE_LOCKED_SHAREDCACHE
        }
        _ => {
            let msg = err.to_string();
            msg.contains("database is locked")
                || msg.contains("database table is locked")
                || msg.contains("busy")
        }
    }
}

impl Database {
    /// Create a Database instance wrapping an existing connection pool.
    pub fn new_with_pool(pool: Pool) -> Self {
        Self {
            pool,
            db_path: None,
        }
    }

    /// Connect to a SQLite database file.
    ///
    /// Pool is tuned for concurrent access:
    /// - WAL journal mode: readers never block on writers (eliminates the
    ///   "slow statement" timeouts seen under heavy TUI load)
    /// - 16 connections: enough headroom for TUI + all channel handlers
    /// - 30 s busy_timeout: graceful queuing instead of fast-fail on contention
    /// - synchronous = NORMAL: safe with WAL, ~3× faster writes than FULL
    pub async fn connect<P: AsRef<Path>>(path: P) -> Result<Self> {
        let path = path.as_ref();

        // Create parent directory if it doesn't exist
        if let Some(parent) = path.parent()
            && !parent.exists()
        {
            tracing::debug!("Creating database directory: {:?}", parent);
            std::fs::create_dir_all(parent)
                .with_context(|| format!("Failed to create database directory: {:?}", parent))?;
        }

        // #1034 ask #4: a `-wal`/`-shm` pair left inconsistent by a process
        // killed mid-snapshot wedges EVERY operation with `file is not a
        // database (26)` even though the database itself is intact — measured
        // on the family profile 2026-11-26T15:06:42Z, ten minutes of failures
        // that only a restart cleared. Reconciling here costs two `stat`s and
        // is the one place every pool open passes through.
        match crate::db::migration_snapshot::reconcile_wal_sidecars(path) {
            Ok(0) => {}
            Ok(n) => tracing::warn!(
                "Reconciled {n} stale SQLite sidecar file(s) before opening the pool: {}",
                path.display()
            ),
            // A reconcile that cannot run is not a reason to refuse to open:
            // the pool may well work, and the failure it guards against is one
            // a restart also clears.
            Err(e) => tracing::warn!(
                "Could not reconcile the SQLite sidecars for {}: {e}",
                path.display()
            ),
        }

        let path_str = path.to_string_lossy().into_owned();

        let pool = Config::new(&path_str)
            .builder(Runtime::Tokio1)
            .context("Failed to build pool config")?
            .max_size(16)
            .post_create(Hook::async_fn(|conn, _| {
                Box::pin(async move {
                    conn.interact(|conn| apply_pragmas(conn))
                        .await
                        .map_err(|e| deadpool_sqlite::HookError::Message(e.to_string().into()))?
                        .map_err(|e| deadpool_sqlite::HookError::Message(e.to_string().into()))?;
                    Ok(())
                })
            }))
            .build()
            .context("Failed to create connection pool")?;

        tracing::info!(
            "Connected to database: {} (WAL, pool=16, busy_timeout=30s, journal_size_limit={})",
            path_str,
            WAL_JOURNAL_SIZE_LIMIT
        );
        // Publish pool globally so components without DI access (e.g. qwen-cli
        // provider streaming persistence) can still write to the DB. Safe to
        // ignore the error — only the first connect wins.
        let _ = GLOBAL_POOL.set(pool.clone());
        Ok(Self {
            pool,
            db_path: Some(path_str),
        })
    }

    /// Connect to an in-memory database (for testing)
    ///
    /// Pool is capped to `max_size = 1` — a single serialized connection.
    /// This is critical for correctness, not just isolation: SQLite's
    /// in-memory `cache=shared` mode handles cross-connection locking
    /// erratically (release-mode regularly hit `SQLITE_LOCKED` code 262
    /// with WAL pragma, and `MEMORY` journal mode shifted the symptom
    /// without removing it). With one connection there is no
    /// cross-connection lock contention, every interact() runs
    /// sequentially, and tests behave identically in debug and release.
    ///
    /// Each call still uses a unique URI so parallel tests never see
    /// each other's data.
    pub async fn connect_in_memory() -> Result<Self> {
        let id = uuid::Uuid::new_v4().simple().to_string();
        let uri = format!("file:mem_{}?mode=memory&cache=shared", id);
        let pool = Config::new(uri)
            .builder(Runtime::Tokio1)
            .context("Failed to build pool config")?
            .max_size(1)
            .post_create(Hook::async_fn(|conn, _| {
                Box::pin(async move {
                    conn.interact(|conn| apply_pragmas_in_memory(conn))
                        .await
                        .map_err(|e| deadpool_sqlite::HookError::Message(e.to_string().into()))?
                        .map_err(|e| deadpool_sqlite::HookError::Message(e.to_string().into()))?;
                    Ok(())
                })
            }))
            .build()
            .context("Failed to create in-memory pool")?;

        tracing::debug!("Connected to in-memory database");
        Ok(Self {
            pool,
            db_path: None,
        })
    }

    /// Get a reference to the connection pool
    pub fn pool(&self) -> &Pool {
        &self.pool
    }

    /// Check if the database connection is still valid
    pub fn is_connected(&self) -> bool {
        self.pool.status().size > 0 || self.pool.status().max_size > 0
    }

    /// Run safe database maintenance (optimize, passive checkpoint, conditional vacuum, WAL truncate).
    ///
    /// Unlike a raw `VACUUM;`, this:
    /// 1. Runs `PRAGMA optimize;` to update SQLite query planner statistics.
    /// 2. Runs `PRAGMA wal_checkpoint(PASSIVE);` without blocking active readers/writers.
    /// 3. Checks `PRAGMA freelist_count`: only reclaims if unused pages >= threshold.
    /// 4. Runs `PRAGMA wal_checkpoint(TRUNCATE);` when the `-wal` sidecar has grown
    ///    past [`WAL_TRUNCATE_MIN_BYTES`], returning the space to disk (#298).
    /// 5. Catches `SQLITE_BUSY` (code 5) / `SQLITE_LOCKED` on the reclaim to yield
    ///    gracefully to high-priority foreground queries (#273).
    ///
    /// The sidecar is capped at [`WAL_JOURNAL_SIZE_LIMIT`] on every pooled
    /// connection, so step 4 is a best-effort immediate reclaim beneath that
    /// cap, not the mechanism that bounds the file (#354).
    ///
    /// Returns whether a rowid-renumbering `VACUUM` ran — i.e. whether this
    /// sweep performed the one-time incremental auto-vacuum conversion (#1120).
    /// A bounded reclaim is not a renumbering and reads `false`.
    pub async fn vacuum_database(&self) -> Result<bool> {
        let conn = self
            .pool
            .get()
            .await
            .context("Failed to get connection for vacuum")?;
        let renumbered = conn
            .interact(|conn| {
                execute_safe_maintenance(conn, "opencrabs.db", MaintenanceKnobs::default())
            })
            .await
            .map_err(|e| anyhow::anyhow!("vacuum_database interact error: {e}"))??;
        Ok(renumbered)
    }

    /// Total number of migrations, derived from `MIGRATION_SQL` so it can
    /// never lag behind the list.
    pub const MIGRATION_COUNT: usize = MIGRATION_SQL.len();

    /// Run database migrations
    pub async fn run_migrations(&self) -> Result<()> {
        let migrations = build_migrations();

        // #1779: snapshot the image BEFORE any migration can write to it.
        //
        // Deliberately a separate `interact` with its own anyhow error, not a
        // step inside the migration closure below: that closure's error type is
        // `rusqlite_migration::Error`, so a snapshot refusal returned from there
        // would be wrapped in "Failed to run database migrations", the exact
        // misleading receipt that made the rpi5 corruption unreadable for two
        // days. Here the message the operator reads is the one that explains the
        // restore path.
        //
        // `snapshot_dir()` is resolved on THIS task and moved into the closure:
        // `interact` runs its closure on a `spawn_blocking` thread (deadpool-sync
        // 0.2.0 `Scope::interact`), where the task-local profile-home override is
        // not set, so resolving it inside would silently write snapshots into the
        // default profile's home no matter which profile is starting.
        let snapshot_dir = crate::db::migration_snapshot::snapshot_dir();

        // #714: the snapshot and the preflight exist to protect a write. A
        // database already at the latest migration, with every heal's
        // precondition satisfied, has nothing to protect. `VACUUM INTO` of
        // that image is what filled the disk. The probe is a read.
        let migration_count = Self::MIGRATION_COUNT as i64;
        let needs_snapshot = match self.pool.get().await {
            Ok(conn) => conn
                .interact(move |conn| {
                    crate::db::migration_snapshot::needs_pre_migration_snapshot(
                        conn,
                        migration_count,
                    )
                })
                .await
                .map_err(interact_err)??,
            // #725: the pool cannot open the image at all — deadpool's
            // `post_create` hook fails on a torn file — so the probe cannot
            // answer. `true` is the safe direction and the only one that keeps
            // the refusal legible: it runs the preflight, which opens the file
            // directly and reports the corruption WITH the restore path.
            // Propagating the pool error here instead is what produced the
            // "`post_create` hook failed: database disk image is malformed"
            // receipt on exactly the image shape #1779 defect 2 exists to make
            // readable — and it did so before the preflight ever ran, because
            // this probe was inserted ahead of it.
            Err(_) => true,
        };

        // #1779 defect 2: this used to be the check *after* the migrations, so
        // on a corrupt image it never ran and the operator died on the
        // migration error with no restore path. It goes first, ahead of the
        // snapshot guard, because on the rpi5 shape `VACUUM INTO` fails too
        // (verified: SQLITE_CORRUPT while stepping), so snapshotting a torn
        // image buys nothing and only spends a write attempt.
        //
        // Skipped when there is no file to check (in-memory database), which is
        // every test that uses `connect_in_memory`. Also skipped when nothing
        // will write (#714): the preflight exists to protect a write.
        if needs_snapshot {
            if let Some(path) = self.db_path.as_deref() {
                // #835: the depth is an operator choice. `header` (the default)
                // reads 101 bytes, `full` restores the page walk, `off` leaves
                // `VACUUM INTO` as the only probe. A full scan of the 3.7 GiB
                // ops image costs ~33 min, and it ran on every boot that needed
                // a snapshot.
                let mode = crate::config::Config::current().database.preflight;
                crate::db::migration_snapshot::integrity_preflight(path, &snapshot_dir, mode)?;
            }

            self.pool
                .get()
                .await
                .context("Failed to get connection for pre-migration snapshot")?
                .interact(move |conn| crate::db::migration_snapshot::guard(conn, &snapshot_dir))
                .await
                .map_err(interact_err)??;
        }

        self.pool
            .get()
            .await
            .context("Failed to get connection for migrations")?
            .interact(
                move |conn| -> std::result::Result<(), rusqlite_migration::Error> {
                    // Detect databases previously managed by sqlx: if the _sqlx_migrations
                    // table exists but rusqlite_migration hasn't run yet (user_version == 0),
                    // stamp the current version so we don't re-run already-applied migrations.
                    let user_version: i64 =
                        conn.pragma_query_value(None, "user_version", |r| r.get(0))?;
                    let has_sqlx: bool = conn
                        .prepare(
                            "SELECT COUNT(*) FROM sqlite_master \
                         WHERE type='table' AND name='_sqlx_migrations'",
                        )?
                        .query_row([], |r| r.get::<_, i64>(0))
                        .map(|c| c > 0)?;

                    if has_sqlx && user_version == 0 {
                        tracing::info!(
                            "Detected sqlx-managed database — stamping migration version to {}",
                            Self::MIGRATION_COUNT
                        );
                        conn.pragma_update(None, "user_version", Self::MIGRATION_COUNT as i64)?;
                    }

                    // Defensive heal for migration 33 (add_analytics_events), #937:
                    // databases that already carry some of migration 33's artifacts
                    // (e.g. a provider column added by an intermediate build) would
                    // crash the migration's ALTER TABLE with "duplicate column name".
                    // Only fires when migration 33 is the NEXT migration to run
                    // (user_version == 32) so it can never skip migrations 1-32.
                    // Heals the schema to the full migration-33 state and stamps
                    // user_version so to_latest skips it; when nothing pre-exists
                    // the normal migration runs untouched.
                    if user_version == 32 && heal_analytics_migration_33(conn)? {
                        conn.pragma_update(None, "user_version", 33i64)?;
                    }

                    // A migration that ALREADY ran under an older list order
                    // must be stamped past BEFORE to_latest, not healed after:
                    // replaying its ALTER fails the whole startup, so there is
                    // no "after" (#1401). The same pass also fills any migration
                    // the stamp skips OVER — the direction no guard ever
                    // covered, where a too-high stamp leaves the schema short in
                    // silence (#724).
                    //
                    // The stamp is re-read because `heal_analytics_migration_33`
                    // above may have just moved it, and both passes are bounded
                    // by the value they start from.
                    let user_version: i64 =
                        conn.pragma_query_value(None, "user_version", |r| r.get(0))?;
                    crate::db::migration_heal::reconcile_before_migrations(conn, user_version)?;

                    migrations.to_latest(conn)?;

                    // Schema-checked heals run AFTER the stamp-driven pass: a
                    // migration that two branches appended at the same index can
                    // be skipped with the stamp already past it (#1401), and only
                    // the schema itself can say so.
                    crate::db::migration_heal::heal_pending_requests_origin(conn)?;
                    crate::db::migration_heal::heal_notify_queue(conn)?;
                    crate::db::migration_heal::heal_project_repo_remote(conn)?;
                    crate::db::migration_heal::heal_session_seen_skills_loaded_mtime(conn)?;
                    crate::db::migration_heal::heal_tool_executions_exit_code(conn)?;
                    crate::db::migration_heal::heal_cron_deliver_mode(conn)?;
                    crate::db::migration_heal::heal_notify_queue_history_text(conn)?;
                    crate::db::migration_heal::heal_pending_tombstones_history_text(conn)?;
                    crate::db::migration_heal::heal_messages_resolved_model(conn)?;
                    crate::db::migration_heal::heal_messages_kind(conn)?;
                    // #1308 step 4: the one-time `messages.kind` backfill.
                    // Immediately after the column heal, so a database that
                    // just gained the column is backfilled on the same boot:
                    // every post-column row was labelled at write time, so the
                    // rows this stamps are exactly the pre-column ones whose
                    // readers still fall back to the content sniff.
                    //
                    // Measured on a copy of the ops profile (1.45 GB, 28,856
                    // rows to stamp, `VACUUM INTO` copy, SQLite 3.45.1):
                    // 30.7 s for the chunked Rust loop against 29.7 s for a
                    // single `CASE` UPDATE — so it stays on the boot path
                    // rather than moving to the maintenance sweep, and the
                    // faithful mirror of `kind_of_legacy_parts` is affordable.
                    //
                    // Non-fatal: a profile whose disk hiccups mid-pass leaves
                    // the remaining `kind IS NULL` rows for the next boot,
                    // since the pass is idempotent and records itself only on
                    // a clean finish. Boot must not die over a label a reader
                    // can still derive.
                    match crate::db::migration_heal::heal_messages_kind_backfill(conn) {
                        Ok(_) => {}
                        Err(e) => tracing::warn!(
                            "Could not backfill messages.kind (#1308): {e}. Rows still carrying \
                             a NULL kind keep falling back to the legacy classifier, and the \
                             next boot will resume the pass."
                        ),
                    }
                    // #1308 step 4, the second half: the rows the backfill cannot
                    // see. `kind = 'compaction'` is the pre-granular spelling —
                    // ONE value for all three marker kinds, deliberately absent
                    // from `MessageKind::from_str`, so those rows fall through
                    // to the text sniff exactly like a NULL row does. Folding
                    // them to their granular kind leaves no live population the
                    // sniff is read for, which is what lets it be deleted.
                    //
                    // Non-fatal for the same reason as the backfill above: the
                    // pass is idempotent, records itself only on a clean finish,
                    // and a reader can still derive the marker from the banner.
                    match crate::db::migration_heal::heal_messages_kind_granular(conn) {
                        Ok(_) => {}
                        Err(e) => tracing::warn!(
                            "Could not fold the pre-granular `compaction` messages.kind rows \
                             (#1308): {e}. Rows still carrying the coarse value keep falling \
                             back to the legacy classifier, and the next boot will resume the \
                             pass."
                        ),
                    }
                    crate::db::migration_heal::heal_pending_followups_stale_at(conn)?;
                    crate::db::migration_heal::heal_usage_ledger_resolved_model(conn)?;
                    // #1097: the mirror image — drop what the reverted
                    // usage_ledger create-index heal created. A DROP touches no
                    // rows, so it is deliberately absent from
                    // `heals_would_write` and needs no snapshot (#1034).
                    crate::db::migration_heal::heal_drop_usage_ledger_indexes(conn)?;
                    crate::db::migration_heal::heal_feedback_ledger_type_created_index(conn)?;
                    crate::db::migration_heal::heal_sessions_parent_session_id(conn)?;
                    crate::db::migration_heal::heal_sessions_subagent_grant(conn)?;
                    // #855: the FTS5 index over `messages.content`. Created
                    // UNBUILT — the rebuild is O(all message text) (minutes on
                    // the 144k-row ops profile) and belongs in the maintenance
                    // sweep, not on the boot path. Deliberately NOT a
                    // `MIGRATION_SQL` entry: a new index re-arms the
                    // pre-migration `VACUUM INTO` on every profile (#1034).
                    //
                    // Non-fatal on purpose, unlike the heals above. FTS5 is a
                    // build-config property of the bundled SQLite, and a profile
                    // whose build lacks it can still run everything else — the
                    // `all` scope reports that the index is unavailable and the
                    // scoped path is untouched. Failing the whole boot over a
                    // search index would be disproportionate.
                    if let Err(e) = crate::db::message_fts::ensure_messages_fts(conn) {
                        tracing::warn!(
                            "Could not create the messages FTS index (#855); cross-session \
                             search will report it unavailable: {e}"
                        );
                    }
                    Ok(())
                },
            )
            .await
            .map_err(interact_err)?
            .context("Failed to run database migrations")?;

        tracing::info!("Database migrations completed");

        // #459/#677: no `PRAGMA integrity_check` here.
        //
        // The scan reads every page, so its cost is O(database size): measured
        // 93-149 s on the live ops database (2026-09-25) and 189-223 s per
        // daemon boot (2026-09-28). Placed here it is paid by EVERY database
        // open -- every cold CLI verb (`cron list`, `doctor`, `agent`, `run`)
        // and the daemon's own start -- and none of those foreground callers
        // can act on the verdict.
        //
        // The 2026-09-29 sync (d1e4b98ea) re-imported upstream's copy of this
        // block over #459's removal, restoring the O(database size) scan on the
        // open path. It is removed again here, and pinned by
        // `run_migrations_does_not_scan_on_every_open` in
        // `src/tests/db_pre_migration_snapshot_test.rs` so the next sync fails
        // loudly instead of silently re-adding it.
        //
        // The capability is retained, not deleted: `Database::run_integrity_check()`
        // (below) returns the verdict as a value, and the #1779 preflight still
        // runs, gated on a pending write, ahead of the migrations above.

        Ok(())
    }

    /// Run a full `PRAGMA integrity_check` and return the verdict (#459).
    ///
    /// The check reads every page, so its cost is O(database size) — measured
    /// at 93–149 s per call on the live ops database (2026-09-25). It is
    /// deliberately NOT part of `run_migrations()`: whether a process can act
    /// on the verdict is the CALLER's decision, so the scan belongs on the one
    /// surface that can deliver it, never on every open.
    ///
    /// * `Ok(None)` — clean pass.
    /// * `Ok(Some(detail))` — a corruption finding **or** an inconclusive
    ///   check, carrying SQLite's own message.
    /// * `Err(e)` — the check could not be attempted at all (pool/interact
    ///   failure). That is no evidence of corruption.
    pub async fn run_integrity_check(&self) -> Result<Option<String>> {
        let result = self
            .pool
            .get()
            .await
            .context("Failed to get connection for integrity check")?
            .interact(|conn| -> rusqlite::Result<String> {
                // A pragma that dies mid-scan is itself a corruption signal, so
                // it becomes the detail rather than an error: `?` here would
                // downgrade a real finding to a log line.
                match conn.pragma_query_value(None, "integrity_check", |r| r.get::<_, String>(0)) {
                    Ok(s) => Ok(s),
                    Err(e) => Ok(format!("integrity_check could not complete: {e}")),
                }
            })
            .await
            .map_err(interact_err)?
            .context("Failed to run integrity check")?;

        if result == "ok" {
            tracing::debug!("Database integrity check passed");
            Ok(None)
        } else {
            tracing::error!(
                "Database integrity check FAILED — data may be corrupted. \
                 Consider backing up and recreating the database."
            );
            Ok(Some(result))
        }
    }

    /// Close the database connection pool
    pub fn close(&self) {
        self.pool.close();
        tracing::info!("Database connection closed");
    }

    /// Get the current database user_version (migration level).
    ///
    /// This is used by the evolve tool to check if the current binary
    /// can handle the database before swapping.
    pub async fn get_user_version(&self) -> Result<i64> {
        let version = self
            .pool
            .get()
            .await
            .context("Failed to get connection for user_version")?
            .interact(|conn| conn.pragma_query_value(None, "user_version", |r| r.get(0)))
            .await
            .map_err(interact_err)?
            .context("Failed to read user_version")?;
        Ok(version)
    }
}

/// Extension trait for Pool convenience methods
pub trait PoolExt {
    fn is_connected(&self) -> bool;
}

impl PoolExt for Pool {
    fn is_connected(&self) -> bool {
        self.status().size > 0 || self.status().max_size > 0
    }
}
