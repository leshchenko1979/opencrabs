//! Repair a schema that the version stamp says is complete but is not (#1401).
//!
//! `rusqlite_migration` applies migrations by list INDEX. When two branches
//! each append "migration N" and the merge re-sorts the list by date, any
//! database that was stamped N by the first branch's build skips the other
//! branch's migration forever: the stamp says done, so `to_latest` never
//! looks at it. That is how `pending_requests.origin` (migration 37) went
//! missing on a database stamped 38, and with it every restart-recovery row
//! for three days: the INSERT failed on every turn and boot found nothing to
//! resume.
//!
//! A heal is idempotent and checks the schema, not the stamp. It runs after
//! `to_latest` on every boot, so a healed database stays healed and a
//! correct one is untouched.
//!
//! # The reconciliation pass and the post-pass heals
//!
//! [`reconcile_before_migrations`] runs BEFORE `to_latest`; the heals at
//! the foot of this module (`heal_pending_requests_origin`, `heal_notify_queue`,
//! `heal_project_repo_remote`, `heal_session_seen_skills_loaded_mtime`,
//! `heal_tool_executions_exit_code`, `heal_cron_deliver_mode`,
//! `heal_notify_queue_history_text`, `heal_pending_tombstones_history_text`,
//! `heal_sessions_parent_session_id`, `heal_messages_resolved_model`,
//! `heal_messages_kind`, `heal_messages_kind_backfill`,
//! `heal_messages_kind_granular`,
//! `heal_usage_ledger_resolved_model`,
//! `heal_drop_usage_ledger_indexes`,
//! `heal_feedback_ledger_type_created_index`) still run AFTER it, from
//! `Database::run_migrations`. They are kept because their
//! migrations are NOT all declared above, and a reader who deletes one as
//! "covered by the table" would remove the only cover its migration has:
//!
//! - `heal_notify_queue` (migration 42, `notify_queue`) — **overlapped.**
//!   [`MIGRATION_EFFECTS`] declares the table and its index, so on a boot that
//!   runs the pass the heal is already a no-op. It stays for the callers that
//!   reach it with the stamp at latest and an undeclared fault, and because the
//!   migration's earlier filename date is what made it skippable in the first
//!   place (#111).
//! - `heal_project_repo_remote` (migration 46, `projects.repo_remote`) —
//!   **overlapped for the column, NOT for the index.** The heal early-outs when
//!   the COLUMN is present, so a database carrying `repo_remote` without
//!   `idx_projects_repo_remote` is one it cannot repair; the declaration is
//!   per object and does repair it, but only on a boot whose stamp disagrees
//!   with the schema. The gap is real and is left as it is here: closing it
//!   means changing a heal that is the sole cover for its own migration on the
//!   boots the pass does not touch.
//! - `heal_session_seen_skills_loaded_mtime` (migration 48) — **overlapped.**
//!   The declaration carries both of that migration's columns, which is what
//!   retired the active-migration guard (#724).
//! - `heal_pending_requests_origin` (migration 37, `pending_requests.origin`) —
//!   **NOT overlapped, and must not be.** The migration is below the declared
//!   window, so nothing above covers it; this heal is its only repair (#1401).
//! - `heal_tool_executions_exit_code` (migration 60, `tool_executions.exit_code`)
//!   — **NOT overlapped, and must not be.** The migration is appended LAST, above
//!   the declared window, and the window's contiguity test forbids declaring it
//!   there. Appending is exactly the shape the re-sort punishes: an upstream
//!   merge that inserts an earlier filename below this one shifts its index, and
//!   a database stamped against the pre-merge list then skips it in silence —
//!   the #1401 class in the direction `to_latest` cannot see. This heal is its
//!   only repair.
//! - `heal_cron_deliver_mode` (migration 65, `cron_jobs.deliver_mode`, #969) —
//!   **NOT overlapped, and must not be.** Same shape as the exit-code heal: the
//!   migration is appended LAST, above the declared window, and the window's
//!   contiguity test forbids declaring it there. A database stamped past this
//!   index by a pre-merge list would otherwise skip the column in silence. This
//!   heal is its only repair.
//! - `heal_notify_queue_history_text` (migration 66, `notify_queue.history_text`,
//!   #1024) — **NOT overlapped, and must not be.** Same shape as the two heals
//!   above: appended LAST, above the declared window, contiguity forbids
//!   declaring it. It is the only repair for a database stamped past this index,
//!   and the column is what keeps a PARKED sub-agent completion from degrading
//!   back to its display tag across a restart.
//! - `heal_pending_tombstones_history_text` (migration 67,
//!   `pending_tombstones.history_text`, #1024) — **NOT overlapped, and must
//!   not be.** The same column on the OTHER durable parking store. It is not
//!   a redundant twin: `persist_tombstone`'s callers reach `deliver_or_park`
//!   directly and never `parking_route`, so no `notify_queue` row exists on
//!   that path and this column is the only durable copy of a report produced
//!   by the boot reconciliation.
//! - `heal_sessions_parent_session_id` (`sessions.parent_session_id`, #192) —
//!   **the column's ONLY source, so there is no migration to overlap.** It is
//!   deliberately NOT backed by a `MIGRATION_SQL` entry: a new index raises
//!   `MIGRATION_COUNT`, which re-arms the pre-migration snapshot on every
//!   profile whose stamp sits below it (#1034 — 155 s of `VACUUM INTO` for
//!   default's 637 MB, ~331 s for ops' 1.31 GB, behind a 90 s CLI cap). The
//!   column lands here instead, at the cost of a `PRAGMA table_info` on a
//!   healthy boot, exactly as `heal_cron_deliver_mode`'s neighbours do. It is
//!   also the only repair for a database stamped past the list length with the
//!   column absent, and the column is what lets a child session be resolved
//!   back to the lane that spawned it.
//! - `heal_messages_resolved_model` (`messages.resolved_model`, #1046) —
//!   **the column's ONLY source, so there is no migration to overlap.** Same
//!   trade as the `parent_session_id` heal above and for the same reason: a new
//!   `MIGRATION_SQL` index re-arms the pre-migration snapshot on every profile
//!   (#1034). The column holds the model id the backend actually served, which
//!   the binary discarded at two sites; `messages.model` keeps the REQUESTED id
//!   because that is the next turn's routing key.
//! - `heal_messages_kind` (`messages.kind`, #1305) — **the column's ONLY
//!   source, so there is no migration to overlap.** The same trade again: a new
//!   `MIGRATION_SQL` index re-arms the pre-migration snapshot (#1034). The
//!   column records what a row IS beyond its `role` — the human speaking, the
//!   agent's answer, a compaction carrier, a harness notice, or a queued push —
//!   which `role` cannot express because every synthetic row has to be stored
//!   as `user` for the encoder. NULL means "written before the column"; a
//!   reader resolves that with the legacy classifier, never by assuming human.
//! - `heal_messages_kind_backfill` (`messages.kind`, #1308 step 4) — **the
//!   one-time write-down of what every reader already computes.** A row that
//!   predates the column reads as its legacy classifier's answer on every
//!   reload; this heal moves that computation from read time to write time,
//!   once, so the sniff it stands in for can be deleted. Behaviour-neutral by
//!   construction: the value stamped IS `kind_of_legacy_parts(role, content)`.
//!   Guarded by a per-database state file so it never re-scans, and
//!   deliberately absent from [`heals_would_write`] — a data backfill in the
//!   post-migration pass arms no snapshot, and a "some row is NULL" predicate
//!   there would re-arm a full `VACUUM INTO` on every pre-backfill boot
//!   (#1034).
//! - `heal_messages_kind_granular` (`messages.kind`, #1308 step 4) — **the
//!   one-time fold of the pre-granular `compaction` spelling.** Before #1308
//!   the column carried ONE value for every compaction marker
//!   (`kind = 'compaction'`), and that value is deliberately absent from
//!   `MessageKind::from_str`, so those rows fall through to the same text sniff
//!   a `kind IS NULL` row does — and the backfill above cannot see them. This
//!   pass rewrites each `compaction` row to the granular kind
//!   `kind_of_legacy_parts(role, content)` answers for its text, so the sniff
//!   has no live population left to serve. A row the classifier cannot name
//!   keeps its coarse value rather than being nulled. State file
//!   `-kind-granular-done` (distinct from the backfill's, so each pass can run
//!   on a profile the other finished), and likewise deliberately absent from
//!   [`heals_would_write`] (#1034).
//! - `heal_usage_ledger_resolved_model` (`usage_ledger.resolved_model`, #1046) —
//!   **the column's ONLY source, so there is no migration to overlap.** Same
//!   trade again. The ledger's `model` column holds the normalised REQUESTED id
//!   so `/usage` aggregates cleanly, which means a gateway combo route bills to
//!   the route name; this column keeps the model that actually served the row.
//! - `heal_feedback_ledger_type_created_index`
//!   (`feedback_ledger(event_type, created_at)`, #1077) — **the index's ONLY
//!   source, so there is no migration to overlap.** The per-type retention leg
//!   added by #1077 deletes `event_type = 'tool_success'` rows on their own,
//!   shorter window; without this index that `DELETE` scans the very table it
//!   exists to shrink. Same trade as the heal above (#1034).
//! - `heal_drop_usage_ledger_indexes` (#1097) — **the mirror image, and the
//!   only heal here that DROPS.** The three `usage_ledger` indexes were created
//!   by an intermediate build's now-removed create-index heal; the #1076 revert
//!   removed the creation path and never the indexes, and a create-if-absent
//!   heal cannot un-create anything, so they survive forever without this. Not
//!   in [`heals_would_write`]: a `DROP INDEX` touches no rows (#1034).

/// The schema object a migration's effect creates.
///
/// Declared per OBJECT rather than per migration, because a single migration's
/// objects can land in different states: `20260908000000_add_session_seen_skills`
/// creates a table and an index, and a database can carry the table without the
/// index. A per-object declaration lets the reconciliation pass apply exactly
/// the object that is missing instead of replaying a batch that would fail on
/// the object already there.
///
/// The variant carries only the object's NAME — the migration file stays the
/// single source of truth for its definition.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Effect {
    /// A column added by `ALTER TABLE <table> ADD COLUMN <column> ...`.
    Column(&'static str, &'static str),
    /// A table created by `CREATE TABLE`.
    Table(&'static str),
    /// An index created by `CREATE INDEX`.
    Index(&'static str),
}

/// The declared effect of each migration whose replay the boot must reconcile,
/// keyed by a marker that appears in **exactly one** migration's SQL.
///
/// `rusqlite_migration` applies by list INDEX, so `user_version` is a
/// list-relative position and not a migration identity. Inserting a migration
/// with an earlier filename shifts every later index, and a database stamped by
/// the old list then maps its count onto a DIFFERENT migration. This table is
/// what lets the boot ask "is this migration's effect actually present?" rather
/// than trusting the stamp, in both directions.
///
/// Resolution goes through [`migration_index_1based`], so no index is written
/// by hand here (#715): the marker is the identity, the position is derived.
///
/// Two rules bind every row:
///
/// - **Never declare an object a later migration DROPs.** `plans` and
///   `plan_tasks` are dropped by `20260713000001_drop_orphaned_plans_tables.sql`,
///   so they are correctly absent from a database past index 30 — declaring
///   either would make the fill-below pass resurrect a table the list
///   deliberately removes. A module test enforces this.
/// - **Declare only what can be checked.** A migration whose effect is not a
///   table, index or column (a DROP, a data backfill, a rename with no residue)
///   has nothing to verify and is deliberately left out. The declared set must
///   therefore have NO HOLES across the window where the old and new lists
///   disagree: the stamp advances past an undeclared migration without
///   applying it, and `to_latest` never revisits anything below the stamp, so
///   a hole is a migration that would be skipped in silence. A module test
///   asserts that contiguity.
///
/// Coverage is the measured victim set from #724 — the replay-crash set
/// (present above a v0.5.3 stamp, so `to_latest` would replay the `ALTER`),
/// the silent-gap set (absent below a too-high stamp, so the stamp claims them
/// done while the object is missing), the window's hole-closers (checkable
/// migrations between the two, declared so the stamp can advance across them
/// without skipping), and the two migrations the hand-written guards covered.
///
/// #774 extended the window from HEAD 51 to HEAD 59. The #1401 class was alive
/// one band higher than #724 covered: a database stamped 55 by the PRE-re-sort
/// list carries `cron_jobs.run_once` (55 then) while the four migrations the
/// re-sort inserted below it are absent, so replay died on `duplicate column
/// name: run_once` and 55–58 were skipped in silence. Declaring 52–59 lets pass
/// 1 advance the stamp past the present `run_once` and pass 2 fill the gaps
/// beneath it. The span is kept CONTIGUOUS for the same reason as before: an
/// undeclared migration inside it is stepped over and never applied.
pub(crate) const MIGRATION_EFFECTS: &[(&str, Effect)] = &[
    // --- Replay-crash set: the effect is PRESENT above a v0.5.3 stamp, so the
    //     walk must stamp past the migration instead of letting `to_latest`
    //     replay an `ALTER TABLE ... ADD COLUMN` that already ran. ---
    //
    // HEAD 46 — `20260912000001_add_project_repo_remote.sql`. A uv=45 database
    // dies here: `duplicate column name: repo_remote`.
    (
        "ALTER TABLE projects ADD COLUMN repo_remote TEXT;",
        Effect::Column("projects", "repo_remote"),
    ),
    (
        "CREATE INDEX IF NOT EXISTS idx_projects_repo_remote",
        Effect::Index("idx_projects_repo_remote"),
    ),
    // HEAD 51 — `20260915000001_add_cron_trigger_pipeline.sql`. A database
    // hand-stamped 47-50 dies here: `duplicate column name: trigger_cmd`.
    (
        "ALTER TABLE cron_jobs ADD COLUMN trigger_cmd TEXT;",
        Effect::Column("cron_jobs", "trigger_cmd"),
    ),
    (
        "ALTER TABLE cron_jobs ADD COLUMN trigger_on TEXT DEFAULT 'non_empty';",
        Effect::Column("cron_jobs", "trigger_on"),
    ),
    (
        "ALTER TABLE cron_jobs ADD COLUMN set_goal INTEGER NOT NULL DEFAULT 0;",
        Effect::Column("cron_jobs", "set_goal"),
    ),
    (
        "ALTER TABLE cron_jobs ADD COLUMN goal_template TEXT;",
        Effect::Column("cron_jobs", "goal_template"),
    ),
    // --- Silent-gap set: the effect is ABSENT below a too-high stamp, so the
    //     fill-below pass must apply it although `user_version` claims it done.
    //     Without this half the fix would trade a loud failure for a quiet one. ---
    //
    // HEAD 40 — `20260904120000_add_channel_messages_ship_plane.sql`.
    (
        "ALTER TABLE channel_messages ADD COLUMN ship_plane TEXT;",
        Effect::Column("channel_messages", "ship_plane"),
    ),
    // HEAD 41 — `20260905000000_add_pending_tombstones.sql`.
    (
        "CREATE TABLE IF NOT EXISTS pending_tombstones",
        Effect::Table("pending_tombstones"),
    ),
    (
        "CREATE INDEX IF NOT EXISTS idx_pending_tombstones_session",
        Effect::Index("idx_pending_tombstones_session"),
    ),
    // HEAD 42 — `20260906000001_add_notify_queue.sql` (#111). The post-pass
    // `heal_notify_queue` also covers this migration; see the module doc note
    // on overlapping cover.
    (
        "CREATE TABLE IF NOT EXISTS notify_queue",
        Effect::Table("notify_queue"),
    ),
    (
        "CREATE INDEX IF NOT EXISTS idx_notify_queue_session",
        Effect::Index("idx_notify_queue_session"),
    ),
    // HEAD 43 — `20260908000000_add_session_seen_skills.sql` (#138). The
    // measured victim carries the TABLE but not the index: the batch was never
    // fully applied, which is why the declaration is per object.
    (
        "CREATE TABLE IF NOT EXISTS session_seen_skills",
        Effect::Table("session_seen_skills"),
    ),
    (
        "CREATE INDEX IF NOT EXISTS idx_session_seen_skills_session",
        Effect::Index("idx_session_seen_skills_session"),
    ),
    // HEAD 45 — `20260910000000_add_session_seen_skills_epoch.sql` (#150).
    (
        "ALTER TABLE session_seen_skills ADD COLUMN epoch INTEGER NULL;",
        Effect::Column("session_seen_skills", "epoch"),
    ),
    // HEAD 47 — `20260912160000_session_bindings_last_origin.sql` (#180).
    (
        "ALTER TABLE session_bindings ADD COLUMN last_origin TEXT;",
        Effect::Column("session_bindings", "last_origin"),
    ),
    // HEAD 48 — `20260912210000_add_session_seen_skills_active.sql` (#138
    // part 2, #210). This migration adds TWO columns, and the measured victim
    // carries `loaded_mtime` without `active` — the partial case the per-object
    // declaration exists for. The retired active-migration guard used to
    // pre-add `loaded_mtime`; the declaration carries that duty now.
    (
        "ALTER TABLE session_seen_skills ADD COLUMN active INTEGER NOT NULL DEFAULT 0;",
        Effect::Column("session_seen_skills", "active"),
    ),
    (
        "ALTER TABLE session_seen_skills ADD COLUMN loaded_mtime INTEGER;",
        Effect::Column("session_seen_skills", "loaded_mtime"),
    ),
    // HEAD 49 — `20260913000001_session_bindings_turn_open_at.sql` (#200).
    (
        "ALTER TABLE session_bindings ADD COLUMN turn_open_at INTEGER;",
        Effect::Column("session_bindings", "turn_open_at"),
    ),
    // HEAD 50 — `20260914000001_add_whatsapp_newsletter_cursors.sql`. Not a
    // victim: it is here so the declared set has no hole. The re-sort put
    // hazards at 46 and 51 with unapplied migrations between them, and the
    // stamp must cross the whole span — an undeclared migration inside it
    // would be stepped over and never applied by anyone.
    (
        "CREATE TABLE IF NOT EXISTS whatsapp_newsletter_cursors",
        Effect::Table("whatsapp_newsletter_cursors"),
    ),
    // --- The two migrations the hand-written guards covered. ---
    //
    // HEAD 44 — `20260908000001_pending_requests_thread_id.sql` (#1401): the
    // first instance of the class, guarded until #724 by a hand-written guard
    // that this table replaced.
    (
        "ALTER TABLE pending_requests ADD COLUMN channel_thread_id TEXT;",
        Effect::Column("pending_requests", "channel_thread_id"),
    ),
    // --- The 52–59 band: the far side of the same re-sort (#774). ---
    //
    // The window above stopped at HEAD 51, which left the #1401 class alive one
    // band higher. On the PRE-re-sort list `run_once` sat at index 55, so a
    // database stamped 55 by that build carries the one-shot flag while
    // `decision_cache` (55), `decision_stats` (56), `sessions.channel_chat_key`
    // (57) and the audit pair (58) — all inserted BELOW it when the list was
    // re-sorted by filename — are absent. A window ending at 51 cannot see any
    // of them: pass 1 finds no declared migration above the stamp, so the stamp
    // stays at 55, `to_latest` replays `ALTER TABLE cron_jobs ADD COLUMN
    // run_once` and startup dies on `duplicate column name: run_once`, while
    // 55–58 are never applied. Declaring the band lets pass 1 advance the stamp
    // past the present `run_once` and pass 2 fill the four absent migrations
    // below it. Every object here is also a hole-closer: an undeclared
    // migration inside the span would be stepped over in silence.
    //
    // HEAD 52 — `20260918000001_add_goal_criteria.sql` (#299). Two columns;
    // the judge's declared criteria and the consecutive-Uncertain counter that
    // parks a non-converging goal.
    (
        "ALTER TABLE goal_state ADD COLUMN criteria TEXT;",
        Effect::Column("goal_state", "criteria"),
    ),
    (
        "ALTER TABLE goal_state ADD COLUMN consecutive_uncertain INTEGER NOT NULL DEFAULT 0;",
        Effect::Column("goal_state", "consecutive_uncertain"),
    ),
    // HEAD 53 — `20260918000002_add_goal_criterion_evaluations.sql` (#299).
    (
        "ALTER TABLE goal_state ADD COLUMN criterion_evaluations TEXT;",
        Effect::Column("goal_state", "criterion_evaluations"),
    ),
    // HEAD 54 — `20260919000001_session_bindings_await.sql` (#344). The durable
    // await record: what a lane is waiting on when it ends its turn on an
    // EXTERNAL completion. Three columns, so the per-object declaration is what
    // lets a partly-applied migration be completed.
    (
        "ALTER TABLE session_bindings ADD COLUMN await_kind TEXT;",
        Effect::Column("session_bindings", "await_kind"),
    ),
    (
        "ALTER TABLE session_bindings ADD COLUMN await_ref TEXT;",
        Effect::Column("session_bindings", "await_ref"),
    ),
    (
        "ALTER TABLE session_bindings ADD COLUMN await_at INTEGER;",
        Effect::Column("session_bindings", "await_at"),
    ),
    // HEAD 55 — `20260921000001_add_decision_cache.sql` (#1648).
    (
        "CREATE TABLE IF NOT EXISTS decision_cache",
        Effect::Table("decision_cache"),
    ),
    (
        "CREATE INDEX IF NOT EXISTS idx_decision_cache_tier",
        Effect::Index("idx_decision_cache_tier"),
    ),
    // HEAD 56 — `20260921000002_add_decision_stats.sql` (#1648 PR2).
    (
        "CREATE TABLE IF NOT EXISTS decision_stats",
        Effect::Table("decision_stats"),
    ),
    // HEAD 57 — `20260925220000_add_session_channel_chat_key.sql` (#1721). The
    // migration also backfills and dedups before creating its UNIQUE index; only
    // the column and the index are declared, because those are the objects whose
    // presence is checkable. On a database where the column is absent (this
    // victim) the whole migration is applied, so the backfill still runs.
    (
        "ALTER TABLE sessions ADD COLUMN channel_chat_key TEXT;",
        Effect::Column("sessions", "channel_chat_key"),
    ),
    (
        "CREATE UNIQUE INDEX IF NOT EXISTS idx_sessions_channel_chat_key",
        Effect::Index("idx_sessions_channel_chat_key"),
    ),
    // HEAD 58 — `20260926000001_add_audit_turn_retrievals.sql` (#1705). Two
    // tables and their indexes, declared per object.
    (
        "CREATE TABLE IF NOT EXISTS turn_retrievals",
        Effect::Table("turn_retrievals"),
    ),
    (
        "CREATE INDEX IF NOT EXISTS idx_turn_retrievals_session",
        Effect::Index("idx_turn_retrievals_session"),
    ),
    (
        "CREATE TABLE IF NOT EXISTS turn_outcomes",
        Effect::Table("turn_outcomes"),
    ),
    (
        "CREATE INDEX IF NOT EXISTS idx_turn_outcomes_session",
        Effect::Index("idx_turn_outcomes_session"),
    ),
    // HEAD 59 — `20260927000001_add_cron_run_once.sql` (#544). The far-side
    // replay hazard: PRESENT on the victim, which is why the stamp must advance
    // past it rather than let `to_latest` replay the `ADD COLUMN`.
    (
        "ALTER TABLE cron_jobs ADD COLUMN run_once INTEGER NOT NULL DEFAULT 0;",
        Effect::Column("cron_jobs", "run_once"),
    ),
];

/// Does `table` carry a column named `column`?
pub(crate) fn has_column(
    conn: &rusqlite::Connection,
    table: &str,
    column: &str,
) -> rusqlite::Result<bool> {
    let cols: Vec<String> = conn
        .prepare(&format!("PRAGMA table_info({table})"))?
        .query_map([], |r| r.get::<_, String>(1))?
        .filter_map(Result::ok)
        .collect();
    Ok(cols.iter().any(|c| c == column))
}

/// Does a trigger with this name exist?
///
/// [`has_table`] cannot answer for a trigger, and the #855 heal probes each of
/// its three sync triggers separately so a database interrupted mid-heal gets
/// only the ones it is missing.
pub(crate) fn has_trigger(conn: &rusqlite::Connection, trigger: &str) -> rusqlite::Result<bool> {
    conn.query_row(
        "SELECT COUNT(*) FROM sqlite_master WHERE type = 'trigger' AND name = ?1",
        [trigger],
        |r| r.get::<_, i64>(0),
    )
    .map(|n| n > 0)
}

/// Does a table with this name exist?
///
/// `pub(crate)` rather than private because [`super::message_fts`] uses the
/// same probe for the index it owns (#855), and a second copy of this query
/// would be a second place for the `type='table'` filter to drift.
pub(crate) fn has_table(conn: &rusqlite::Connection, table: &str) -> rusqlite::Result<bool> {
    conn.query_row(
        "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = ?1",
        [table],
        |r| r.get::<_, i64>(0),
    )
    .map(|n| n > 0)
}

/// Create `notify_queue` when its migration was skipped.
///
/// The #111 migration carries an earlier filename date than
/// `20260908000001_pending_requests_thread_id.sql`, so merging it in name
/// order places it at an index that databases stamped by the newer build have
/// already passed — `to_latest` never looks at it and the durable notify queue
/// silently does not exist. Mirrors
/// `src/migrations/20260906000001_add_notify_queue.sql`, which stays the source
/// of truth. Returns `true` when it changed the schema.
pub(crate) fn heal_notify_queue(conn: &rusqlite::Connection) -> rusqlite::Result<bool> {
    if has_table(conn, "notify_queue")? {
        return Ok(false);
    }
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS notify_queue (
            id           TEXT PRIMARY KEY NOT NULL,
            session_id   TEXT NOT NULL,
            context_text TEXT NOT NULL,
            display_text TEXT NOT NULL,
            origin       TEXT NOT NULL,
            bg_meta      TEXT,
            created_at   INTEGER NOT NULL
        );
        CREATE INDEX IF NOT EXISTS idx_notify_queue_session ON notify_queue(session_id);",
    )?;
    tracing::warn!(
        "Healed notify_queue: the #111 table was missing although the schema was stamped past \
         its migration index (#1401). Parked pushes could not survive a restart until now."
    );
    Ok(true)
}

/// 1-based position of the migration whose SQL contains `marker`.
///
/// The index is load-bearing for `to_latest`. A hand-kept integer goes stale
/// when the fork inserts a migration earlier in filename order (#715): the
/// constant said 41 while `pending_requests_thread_id` sits at 44.
fn migration_index_1based(marker: &str) -> i64 {
    let pos = super::database::MIGRATION_SQL
        .iter()
        .position(|sql| sql.contains(marker))
        .expect("migration marker missing from MIGRATION_SQL");
    pos as i64 + 1
}

/// 0-based position of the migration whose SQL contains `marker`.
fn migration_index_0based(marker: &str) -> usize {
    (migration_index_1based(marker) - 1) as usize
}

/// Does an index with this name exist?
pub(crate) fn has_index(conn: &rusqlite::Connection, index: &str) -> rusqlite::Result<bool> {
    conn.query_row(
        "SELECT COUNT(*) FROM sqlite_master WHERE type = 'index' AND name = ?1",
        [index],
        |r| r.get::<_, i64>(0),
    )
    .map(|n| n > 0)
}

/// Is the declared effect already present in the schema?
fn effect_present(conn: &rusqlite::Connection, effect: Effect) -> rusqlite::Result<bool> {
    match effect {
        Effect::Column(table, column) => has_column(conn, table, column),
        Effect::Table(table) => has_table(conn, table),
        Effect::Index(index) => has_index(conn, index),
    }
}

/// `MIGRATION_EFFECTS` resolved to `(0-based index, effect)`.
///
/// Resolved once per pass rather than per lookup: [`migration_index_1based`]
/// scans the whole list, and the walk and fill-below passes ask per migration.
fn resolved_effects() -> Vec<(usize, Effect)> {
    MIGRATION_EFFECTS
        .iter()
        .map(|(marker, effect)| (migration_index_0based(marker), *effect))
        .collect()
}

/// The declared effects of the migration at 0-based `index`.
fn effects_at(declared: &[(usize, Effect)], index: usize) -> Vec<Effect> {
    declared
        .iter()
        .filter(|(i, _)| *i == index)
        .map(|(_, effect)| *effect)
        .collect()
}

/// Split a migration's SQL into individual statements, dropping comment lines.
///
/// A declaration names an OBJECT, not its DDL — the migration file stays the
/// single source of truth — so applying one missing object means finding the
/// statement that creates it. Comments are stripped line-wise BEFORE the split,
/// because a comment may contain a semicolon.
fn statements(sql: &str) -> Vec<String> {
    sql.lines()
        .filter(|line| !line.trim_start().starts_with("--"))
        .collect::<Vec<_>>()
        .join("\n")
        .split(';')
        .map(str::trim)
        .filter(|stmt| !stmt.is_empty())
        .map(str::to_string)
        .collect()
}

/// The statement in `sql` that creates `effect`, if the migration carries one.
fn statement_for(sql: &str, effect: Effect) -> Option<String> {
    statements(sql).into_iter().find(|stmt| match effect {
        Effect::Column(_, column) => stmt.contains(&format!("ADD COLUMN {column}")),
        Effect::Table(table) => {
            stmt.contains(&format!("TABLE IF NOT EXISTS {table}"))
                || stmt.contains(&format!("TABLE {table}"))
        }
        Effect::Index(index) => {
            stmt.contains(&format!("INDEX IF NOT EXISTS {index}"))
                || stmt.contains(&format!("INDEX {index}"))
        }
    })
}

/// Apply ONE declared object of the migration at 0-based `index`.
///
/// This is the partially-applied case: some of the migration's objects are
/// already present, so replaying the batch whole would fail on the object that
/// is there. The declaration is per object precisely so the missing one can be
/// applied alone.
fn apply_effect(conn: &rusqlite::Connection, index: usize, effect: Effect) -> rusqlite::Result<()> {
    let sql = crate::db::database::MIGRATION_SQL[index];
    match statement_for(sql, effect) {
        Some(stmt) => conn.execute_batch(&stmt),
        None => {
            // A declaration the migration cannot satisfy is a defect in this
            // module, not a schema state: fail loudly rather than leave the
            // silent shortfall this whole pass exists to prevent. The module
            // test asserts every declared effect has a matching statement.
            tracing::error!(
                "Migration reconciliation: no statement in migration {} creates {effect:?} — \
                 MIGRATION_EFFECTS and the migration file disagree (#724).",
                index + 1
            );
            Err(rusqlite::Error::InvalidQuery)
        }
    }
}

/// One step the reconciliation would take, in the order it would take it.
///
/// The pass is computed as a list before it is executed so the #714
/// pre-migration snapshot predicate can ask whether it would write without
/// performing it ([`reconciliation_would_write`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReconAction {
    /// Move `user_version` to this position in the migration list — the count
    /// of migrations the schema is now reconciled to.
    Stamp(i64),
    /// Apply one declared object of the migration at this 0-based index,
    /// because the rest of that migration is already present.
    ApplyEffect { index: usize, effect: Effect },
    /// Apply the migration at this 0-based index whole — none of its declared
    /// objects is present, so it is being applied for the first time.
    ApplyMigration { index: usize },
}

/// Compute the reconciliation WITHOUT touching the database.
///
/// Two passes, both driven by the schema rather than by the stamp:
///
/// 1. **Locate the stamp.** The stamp must end ABOVE every declared migration
///    at or above it that is already (partly) applied, because `to_latest`
///    re-runs everything from the stamp onward and SQLite rejects a duplicate
///    column or table. The scan does not stop at the first absent migration —
///    the re-sort interleaves applied and unapplied ones, so stopping early
///    only moves the crash along.
/// 2. **Fill below.** Every declared migration under the final stamp that is
///    not fully applied is applied — whole when none of its objects is
///    present, object-by-object when some are. This is what makes the advance
///    in pass 1 safe, and it is the half no guard ever covered: a too-HIGH
///    stamp passes `to_latest` by and leaves the schema short, silently. It is
///    also the generalisation of what the retired active-migration guard did
///    for `loaded_mtime`.
///
/// The safety property of the guards it replaces is preserved: no migration is
/// ever SKIPPED. The stamp may move past a migration whose effect is absent,
/// but only because pass 2 applies it first — after both passes, every
/// migration below the stamp is applied and every declared migration at or
/// above it is wholly absent.
fn reconciliation_actions(
    conn: &rusqlite::Connection,
    user_version: i64,
) -> rusqlite::Result<Vec<ReconAction>> {
    let total = crate::db::database::MIGRATION_SQL.len() as i64;
    let declared = resolved_effects();
    let mut actions = Vec::new();
    // Where the walk begins. `start` keeps the original stamp so the final
    // `Stamp` action can tell whether anything moved at all; pass 1 advances
    // `stamp` from here, and pass 2 fills the declared gaps left under it.
    let start = user_version.clamp(0, total);
    let mut stamp = start;

    // Pass 1 — how far the stamp has to move.
    //
    // `to_latest` re-runs every migration from the stamp onward, so a DECLARED
    // migration at or above the stamp that is already (partly) applied is a
    // replay hazard: SQLite rejects the duplicate column or table and startup
    // dies. The stamp must therefore end up ABOVE the last such migration.
    //
    // The scan must NOT stop at the first ABSENT migration, because the re-sort
    // interleaves applied and unapplied ones — measured on the #724 fixture
    // (ARM A, uv=45): applied at 45 and 50, unapplied at 46, 47 and 48.
    // Stopping at 46 would only move the crash from the first hazard to the
    // next, since `to_latest` would then replay 50.
    //
    // Only DECLARED migrations are visible here. An undeclared one cannot be
    // checked, so it can be neither advanced past nor applied below — which is
    // why the declared set must have no holes across the window where the old
    // and new lists disagree. `declared_effects_cover_the_whole_window` asserts
    // that contiguity, and pass 2 relies on it.
    for index in start as usize..total as usize {
        let effects = effects_at(&declared, index);
        let mut applied = false;
        for effect in effects {
            if effect_present(conn, effect)? {
                applied = true;
                break;
            }
        }
        if applied {
            stamp = index as i64 + 1;
        }
    }

    // Pass 2 — fill below.
    //
    // Every declared migration under the final stamp that is not fully applied
    // is applied here, and this is what makes pass 1's advance SAFE: the stamp
    // may step over a migration whose objects are absent (because a LATER one
    // is present), but only on the strength of applying it now. It is also the
    // half no guard ever covered — a too-HIGH stamp passes `to_latest` by and
    // leaves the schema short, silently.
    //
    // A migration with NONE of its objects present is applied whole; one with
    // SOME present gets only its missing objects, so the batch cannot fail on
    // an object that is already there.
    for index in 0..stamp as usize {
        let effects = effects_at(&declared, index);
        if effects.is_empty() {
            continue;
        }
        let mut missing = Vec::new();
        for effect in effects.iter().copied() {
            if !effect_present(conn, effect)? {
                missing.push(effect);
            }
        }
        if missing.is_empty() {
            continue;
        }
        if missing.len() == effects.len() {
            // Nothing of it is present: run the migration as written.
            actions.push(ReconAction::ApplyMigration { index });
        } else {
            // Partially applied: apply only the objects that are missing, so
            // the batch cannot fail on an object that is already there.
            for effect in missing {
                actions.push(ReconAction::ApplyEffect { index, effect });
            }
        }
    }

    // The stamp moves LAST, after the fills it authorises: an interrupted pass
    // then leaves the old stamp, and the next boot re-derives the whole
    // reconciliation from the schema rather than trusting a stamp whose work
    // did not finish.
    if stamp != start {
        actions.push(ReconAction::Stamp(stamp));
    }

    Ok(actions)
}

/// Reconcile the version stamp against the schema, BEFORE `to_latest` (#724).
///
/// `rusqlite_migration` applies migrations by list INDEX, so `user_version` is
/// a list-relative position and not a migration identity. Inserting a migration
/// with an earlier filename shifts every later index, and a database stamped by
/// the old list then maps its count onto a DIFFERENT migration. Two directions,
/// two symptoms:
///
/// - the stamp lands **below** a migration whose effect is present, so
///   `to_latest` replays an `ALTER TABLE ... ADD COLUMN` that already ran and
///   SQLite rejects the duplicate column — the whole startup dies, not one
///   migration. Measured twice before this: `pending_requests.channel_thread_id`
///   (#1401) and `session_seen_skills.active` (#209, #212).
/// - the stamp lands **above** a migration whose effect is absent, so
///   `to_latest` never looks at it and the schema stays short — silently.
///   Measured at v0.5.3 → HEAD (#724): seven fork-only migrations sorted below
///   the v0.5.3 tail, leaving `channel_messages.ship_plane`, the
///   `pending_tombstones` table and three indexes unapplied behind a stamp that
///   claimed them done.
///
/// It runs before `to_latest` because the crash it prevents happens inside it —
/// there is no "after" to heal from. The writes are not wrapped in an explicit
/// transaction: `to_latest` opens its own, and a pass interrupted part-way is
/// repaired by the next boot, which is schema-checked and idempotent.
///
/// Returns `true` when it wrote.
pub(crate) fn reconcile_before_migrations(
    conn: &rusqlite::Connection,
    user_version: i64,
) -> rusqlite::Result<bool> {
    let actions = reconciliation_actions(conn, user_version)?;
    if actions.is_empty() {
        return Ok(false);
    }
    for action in &actions {
        match *action {
            ReconAction::Stamp(stamp) => {
                conn.pragma_update(None, "user_version", stamp)?;
                tracing::warn!(
                    "Migration reconciliation: stamped user_version to {stamp} — the migration \
                     at that position had already run under an older list order (#724)."
                );
            }
            ReconAction::ApplyEffect { index, effect } => {
                apply_effect(conn, index, effect)?;
                tracing::warn!(
                    "Migration reconciliation: applied {effect:?} from migration {} — the version \
                     stamp disagreed with the schema (#724).",
                    index + 1
                );
            }
            ReconAction::ApplyMigration { index } => {
                conn.execute_batch(crate::db::database::MIGRATION_SQL[index])?;
                tracing::warn!(
                    "Migration reconciliation: applied migration {} in full — it sits below the \
                     version stamp but its effect was absent (#724).",
                    index + 1
                );
            }
        }
    }
    Ok(true)
}

/// Would [`reconcile_before_migrations`] write on this connection (#714)?
pub(crate) fn reconciliation_would_write(
    conn: &rusqlite::Connection,
    user_version: i64,
) -> rusqlite::Result<bool> {
    Ok(!reconciliation_actions(conn, user_version)?.is_empty())
}

/// True when a heal below would write on this connection (#714).
///
/// The predicates are the same early-outs as the heal functions. A database
/// whose `user_version` already equals the list length can still need a
/// pre-write snapshot when one of these is true.
pub(crate) fn heals_would_write(
    conn: &rusqlite::Connection,
    user_version: i64,
) -> rusqlite::Result<bool> {
    // The reconciliation pass runs before `to_latest` and rewrites the schema
    // whenever the stamp disagrees with it, so it is a writer here too (#724).
    if reconciliation_would_write(conn, user_version)? {
        return Ok(true);
    }
    if has_table(conn, "pending_requests")? && !has_column(conn, "pending_requests", "origin")? {
        return Ok(true);
    }
    if !has_table(conn, "notify_queue")? {
        return Ok(true);
    }
    if has_table(conn, "projects")? && !has_column(conn, "projects", "repo_remote")? {
        return Ok(true);
    }
    if has_table(conn, "session_seen_skills")?
        && !has_column(conn, "session_seen_skills", "loaded_mtime")?
    {
        return Ok(true);
    }
    if has_table(conn, "tool_executions")? && !has_column(conn, "tool_executions", "exit_code")? {
        return Ok(true);
    }
    // #969 — parity with `heal_cron_deliver_mode`: a boot that will add the
    // column is a boot that rewrites the schema, so it is worth a snapshot.
    if has_table(conn, "cron_jobs")? && !has_column(conn, "cron_jobs", "deliver_mode")? {
        return Ok(true);
    }
    // #192 — parity with `heal_sessions_parent_session_id`, and the case the
    // parity rule exists for: the #1401 shape (a stamp at the full count while
    // the column is absent) is EXACTLY the database that heal exists for, so it
    // must be snapshotted before the heal writes rather than after. Without
    // this line the one database the heal targets is the one database that gets
    // altered with no backup.
    if has_table(conn, "sessions")? && !has_column(conn, "sessions", "parent_session_id")? {
        return Ok(true);
    }
    // #1305 — `messages.kind` is a heal-only column, so the same shape applies:
    // the databases the heal exists for are exactly the ones this predicate
    // names, and they get their pre-write snapshot.
    if has_table(conn, "messages")? && !has_column(conn, "messages", "kind")? {
        return Ok(true);
    }
    // NOT asked about `messages_fts` (#855), and that is a decision rather than
    // an omission. The predicate decides whether to spend a pre-migration
    // `VACUUM INTO`, which is 331 s / 1.31 GB on the ops profile (#1034) — and
    // the #855 heal would answer "yes" on EVERY existing profile, because none
    // of them has the index yet. That would re-arm the exact cost #1034 exists
    // to avoid, on a heal that needs no protection: it creates an EMPTY virtual
    // table and three triggers and touches no data, so a crash mid-way loses
    // nothing (each object is probed separately and recreated idempotently).
    //
    // Nor `heal_drop_usage_ledger_indexes` (#1097), for the same reason in the
    // other direction: a `DROP INDEX` rewrites no rows, so a snapshot would
    // protect nothing a re-run of the heal cannot simply redo.
    Ok(false)
}

/// Add `pending_requests.origin` when migration 37 was skipped.
///
/// Mirrors `src/migrations/20260828000001_pending_requests_origin.sql`, which
/// stays the source of truth. Returns `true` when it changed the schema.
pub(crate) fn heal_pending_requests_origin(conn: &rusqlite::Connection) -> rusqlite::Result<bool> {
    if !has_table(conn, "pending_requests")? || has_column(conn, "pending_requests", "origin")? {
        return Ok(false);
    }
    conn.execute_batch(
        "ALTER TABLE pending_requests ADD COLUMN origin TEXT NOT NULL DEFAULT 'user';",
    )?;
    tracing::warn!(
        "Healed pending_requests: the origin column of migration 37 was missing although the \
         schema was stamped past it (#1401). Restart recovery could not record turns until now."
    );
    Ok(true)
}

/// Add `projects.repo_remote` and its index when migration 46 was skipped on upstream builds.
///
/// The number was written as 48 when this heal landed (cc961a081, 2026-09-13) and
/// has been wrong since: `20260912000001_add_project_repo_remote.sql` sat at
/// 1-based 46 both then and at HEAD. Corrected here because the module doc above
/// names the same migration by its real position, and two numbers for one
/// migration is how the next reader ends up at the wrong file.
///
/// Mirrors `src/migrations/20260912000001_add_project_repo_remote.sql`.
pub(crate) fn heal_project_repo_remote(conn: &rusqlite::Connection) -> rusqlite::Result<bool> {
    if !has_table(conn, "projects")? || has_column(conn, "projects", "repo_remote")? {
        return Ok(false);
    }
    conn.execute_batch(
        "ALTER TABLE projects ADD COLUMN repo_remote TEXT; \
         CREATE INDEX IF NOT EXISTS idx_projects_repo_remote ON projects(repo_remote);",
    )?;
    tracing::warn!(
        "Healed projects: repo_remote was missing although the schema was stamped past it (#1401, #209)."
    );
    Ok(true)
}

/// Add `session_seen_skills.loaded_mtime` when migration was skipped or partially applied (#210).
pub(crate) fn heal_session_seen_skills_loaded_mtime(
    conn: &rusqlite::Connection,
) -> rusqlite::Result<bool> {
    if !has_table(conn, "session_seen_skills")?
        || has_column(conn, "session_seen_skills", "loaded_mtime")?
    {
        return Ok(false);
    }
    conn.execute_batch("ALTER TABLE session_seen_skills ADD COLUMN loaded_mtime INTEGER;")?;
    tracing::warn!("Healed session_seen_skills: added missing loaded_mtime column (#210).");
    Ok(true)
}

/// Add `tool_executions.exit_code` when migration 60 was skipped (#763).
///
/// Mirrors `src/migrations/20261002000001_add_tool_executions_exit_code.sql`,
/// which stays the source of truth. The migration sits near the list's tail,
/// so an upstream merge that inserts an earlier filename below it shifts its
/// index, and a database stamped against the pre-merge list then never runs it
/// — the #1401 class, in the direction `to_latest` cannot see. This heal is the
/// column's only repair.
pub(crate) fn heal_tool_executions_exit_code(
    conn: &rusqlite::Connection,
) -> rusqlite::Result<bool> {
    if !has_table(conn, "tool_executions")? || has_column(conn, "tool_executions", "exit_code")? {
        return Ok(false);
    }
    conn.execute_batch("ALTER TABLE tool_executions ADD COLUMN exit_code INTEGER;")?;
    tracing::warn!(
        "Healed tool_executions: the exit_code column of migration 60 was missing although the \
         schema was stamped past it (#763)."
    );
    Ok(true)
}

/// Add `cron_jobs.deliver_mode` if the stamp skipped it (#969).
///
/// `always` is the DEFAULT so every pre-existing row keeps posting exactly as
/// it did; a healed database is byte-identical to one that ran the migration.
pub(crate) fn heal_cron_deliver_mode(conn: &rusqlite::Connection) -> rusqlite::Result<bool> {
    if !has_table(conn, "cron_jobs")? || has_column(conn, "cron_jobs", "deliver_mode")? {
        return Ok(false);
    }
    conn.execute_batch(
        "ALTER TABLE cron_jobs ADD COLUMN deliver_mode TEXT NOT NULL DEFAULT 'always';",
    )?;
    tracing::warn!(
        "Healed cron_jobs: the deliver_mode column of migration 65 was missing although the \
         schema was stamped past it (#969)."
    );
    Ok(true)
}

/// Create `notify_queue.history_text` when its migration was skipped (#1024).
///
/// Same shape as [`heal_cron_deliver_mode`]: the migration is appended LAST,
/// above the declared window, so the window's contiguity test forbids declaring
/// it there and a database stamped past this index would skip the column in
/// silence. This heal is its only repair. The table itself is older, so a
/// missing `notify_queue` is [`heal_notify_queue`]'s job, not this one's.
pub(crate) fn heal_notify_queue_history_text(
    conn: &rusqlite::Connection,
) -> rusqlite::Result<bool> {
    if !has_table(conn, "notify_queue")? || has_column(conn, "notify_queue", "history_text")? {
        return Ok(false);
    }
    conn.execute_batch("ALTER TABLE notify_queue ADD COLUMN history_text TEXT;")?;
    tracing::warn!(
        "Healed notify_queue: the history_text column of migration 66 was missing although the \
         schema was stamped past it (#1024). A parked sub-agent completion would have degraded \
         to its display tag across the restart."
    );
    Ok(true)
}

/// Create `pending_tombstones.history_text` when its migration was skipped
/// (#1024).
///
/// Same shape as [`heal_notify_queue_history_text`]: the migration is appended
/// LAST, above the declared window, so the window's contiguity test forbids
/// declaring it there and a database stamped past this index would skip the
/// column in silence. This heal is its only repair. The table itself is older,
/// so a missing `pending_tombstones` is not this function's job.
pub(crate) fn heal_pending_tombstones_history_text(
    conn: &rusqlite::Connection,
) -> rusqlite::Result<bool> {
    if !has_table(conn, "pending_tombstones")?
        || has_column(conn, "pending_tombstones", "history_text")?
    {
        return Ok(false);
    }
    conn.execute_batch("ALTER TABLE pending_tombstones ADD COLUMN history_text TEXT;")?;
    tracing::warn!(
        "Healed pending_tombstones: the history_text column of migration 67 was missing \
         although the schema was stamped past it (#1024). A sub-agent report parked by the \
         boot reconciliation would have degraded to its display tag across the restart."
    );
    Ok(true)
}

/// Create `messages.resolved_model` when it is absent (#1046).
///
/// Supplied by a heal rather than a migration entry, for the reason
/// [`heal_sessions_parent_session_id`] spells out: a new `MIGRATION_SQL` index
/// raises `MIGRATION_COUNT` and re-arms the pre-migration `VACUUM INTO` on
/// every profile (#1034). Every backend response carries the model it actually
/// served and the binary discarded it at two sites; `messages.model` keeps the
/// REQUESTED id on purpose, because that is the next turn's routing key, so
/// the served value needs a column of its own.
///
/// Historical rows read NULL — there is no backfill because the value was
/// never captured before this heal existed. The table itself is older, so a
/// missing `messages` is not this function's job.
pub(crate) fn heal_messages_resolved_model(conn: &rusqlite::Connection) -> rusqlite::Result<bool> {
    if !has_table(conn, "messages")? || has_column(conn, "messages", "resolved_model")? {
        return Ok(false);
    }
    conn.execute_batch("ALTER TABLE messages ADD COLUMN resolved_model TEXT;")?;
    tracing::info!(
        "Added messages.resolved_model (#1046): the served model id now has its own column \
         beside the requested one."
    );
    Ok(true)
}

/// Add `messages.kind` when it is absent (#1305).
///
/// Supplied by a heal rather than a migration entry, for the reason
/// [`heal_sessions_parent_session_id`] spells out: a new `MIGRATION_SQL` index
/// raises `MIGRATION_COUNT` and re-arms the pre-migration `VACUUM INTO` on
/// every profile (#1034).
///
/// The column says what a row IS beyond its `role`: `role` has to stay `user`
/// for every synthetic row because a mid-array `system` row 400s on Anthropic
/// and is dropped by Gemini, so `role` cannot tell a human turn from a nudge.
/// `kind` can, and it is a fact the writer records — not a derivation, and not
/// something a reader infers from the content's first bytes.
///
/// Historical rows read NULL and there is no backfill: the label was never
/// recorded, and guessing it at heal time would bake one build's content sniff
/// permanently into the table. A reader that meets NULL falls back to the
/// legacy classifier, which is a deletion target once every row is labelled.
///
/// The table itself is older, so a missing `messages` is not this function's
/// job.
pub(crate) fn heal_messages_kind(conn: &rusqlite::Connection) -> rusqlite::Result<bool> {
    if !has_table(conn, "messages")? || has_column(conn, "messages", "kind")? {
        return Ok(false);
    }
    conn.execute_batch("ALTER TABLE messages ADD COLUMN kind TEXT;")?;
    tracing::info!("Added messages.kind (#1305): a row now records what it is beyond its role.");
    Ok(true)
}

/// Suffix of the per-database state file that records a clean (`kind`) backfill
/// pass (#1308, step 4).
///
/// Appended to the database path through
/// [`crate::db::migration_snapshot::sidecar_path`], so it sits beside
/// `opencrabs.db` the way SQLite's own `-wal` does. Its presence — the file is
/// EMPTY — is the only thing it asserts: the one-time pass ran to completion
/// against this database and must never scan again.
pub(crate) const KIND_BACKFILL_DONE_SUFFIX: &str = "-kind-backfill-done";

/// How many rows [`heal_messages_kind_backfill`] classifies per write
/// transaction.
///
/// 5,000 rows is ~80 MB of `content` on the measured ops profile (1.26 GiB over
/// 79,596 rows), so one chunk bounds the write set of a 1.45 GB database while
/// a 28,856-row pass is still 6 transactions rather than 28,856.
const KIND_BACKFILL_CHUNK_ROWS: usize = 5_000;

/// One-time backfill of `messages.kind` for the rows that predate the column
/// (#1308, step 4).
///
/// # Why this is not a guess
///
/// [`crate::brain::agent::compaction_boundary::kind_of_legacy_parts`] is a pure
/// function of `(role, content)`, and it is what every reader runs today for a
/// `kind IS NULL` row. This pass calls that very function and stores its
/// answer, so the column can never disagree with the fallback it replaces: the
/// backfill is behaviour-neutral by construction. It is also the sniff's last
/// live caller, which is why the deletion (step 4) is gated on this having run
/// on a profile.
///
/// # Why a row loop and not one `UPDATE`
///
/// The classifier's arms are load-bearing in a way a `CASE` re-typed in SQL
/// would not keep: the busy-lane frame outranks everything it frames, the
/// suspended banner outranks the general compaction prefix, `[session-notify`
/// outranks the `human` default, and the frame strip REPEATS (rows written
/// before the framing was excluded from the durable text can carry two or
/// more). Re-deriving that order in a second dialect buys nothing and risks a
/// silent divergence on exactly the rows nobody looks at. Measured on a copy of
/// the 1.45 GB ops database: 30.7 s for this loop against 29.7 s for the single
/// statement — both well inside the 60 s boot budget, so the faithful mirror
/// wins.
///
/// # Idempotence, and the state file
///
/// The `UPDATE` carries `WHERE kind IS NULL`, so an interrupted pass resumes
/// where it stopped and a re-run stamps nothing twice. A COMPLETED pass writes
/// the empty [`KIND_BACKFILL_DONE_SUFFIX`] state file beside the database, and
/// every later boot early-outs on it — which is also the only thing keeping a
/// tool-result carrier (whose `kind` is deliberately `NULL`, because the block
/// that decides that lives in the provider message and not in the row) from
/// being labelled by a later scan.
///
/// # What it is NOT in
///
/// Deliberately absent from [`heals_would_write`]: that probe arms the
/// pre-migration `VACUUM INTO`, which the #1034 measurement put at 331 s for a
/// 1.31 GB profile. Adding a "some row is NULL" predicate there would arm it on
/// every pre-backfill boot while protecting nothing a re-run of this pass cannot
/// redo — the pass rewrites data the old binary reads identically.
///
/// Returns `true` when it stamped at least one row.
pub(crate) fn heal_messages_kind_backfill(conn: &rusqlite::Connection) -> rusqlite::Result<bool> {
    if !has_table(conn, "messages")? || !has_column(conn, "messages", "kind")? {
        return Ok(false);
    }

    // No backing file (a `:memory:` database) means no place to record that the
    // one-time pass happened, so it is not a pass at all: a database that only
    // ever exists for one test has no pre-column history to reconcile.
    let db_file = match crate::db::migration_snapshot::backing_file(conn) {
        Ok(Some(file)) => file,
        Ok(None) => return Ok(false),
        Err(e) => {
            tracing::debug!(
                "Skipping the messages.kind backfill: could not resolve the database file: {e}"
            );
            return Ok(false);
        }
    };
    let state = crate::db::migration_snapshot::sidecar_path(
        std::path::Path::new(&db_file),
        KIND_BACKFILL_DONE_SUFFIX,
    );
    if state.exists() {
        return Ok(false);
    }

    let mut last_rowid: i64 = 0;
    let mut stamped: u64 = 0;

    loop {
        let batch: Vec<(i64, String, String)> = {
            let mut stmt = conn.prepare(
                "SELECT rowid, role, content FROM messages \
                  WHERE kind IS NULL AND rowid > ?1 ORDER BY rowid LIMIT ?2",
            )?;
            let rows = stmt.query_map(
                rusqlite::params![last_rowid, KIND_BACKFILL_CHUNK_ROWS as i64],
                |r| {
                    Ok((
                        r.get::<_, i64>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                    ))
                },
            )?;
            rows.collect::<rusqlite::Result<Vec<_>>>()?
        };
        if batch.is_empty() {
            break;
        }
        let short = batch.len() < KIND_BACKFILL_CHUNK_ROWS;
        last_rowid = batch[batch.len() - 1].0;

        // One transaction per chunk, so a killed boot leaves a prefix stamped
        // and the next boot resumes at the first `kind IS NULL` row. A `?`
        // inside the block drops the transaction, which rolls the chunk back.
        let tx = conn.unchecked_transaction()?;
        let written = {
            let mut update = tx.prepare_cached(
                "UPDATE messages SET kind = ?1 WHERE rowid = ?2 AND kind IS NULL",
            )?;
            let mut n = 0u64;
            for (rowid, role, content) in &batch {
                // A role the classifier cannot name stamps NOTHING: `None` here
                // means "outside the kind population", never "human".
                let Some(kind) =
                    crate::brain::agent::compaction_boundary::kind_of_legacy_parts(role, content)
                else {
                    continue;
                };
                n += update.execute(rusqlite::params![kind.as_str(), rowid])? as u64;
            }
            n
        };
        tx.commit()?;
        stamped += written;

        if short {
            break;
        }
    }

    // Only a CLEAN pass records itself, so a run interrupted mid-way re-scans
    // what is left instead of being taken for complete.
    if let Err(e) = std::fs::write(&state, b"") {
        tracing::warn!(
            "Stamped {stamped} messages.kind row(s) but could not record the one-time pass at \
             {}: {e}. The next boot will scan again for `kind IS NULL` rows.",
            state.display()
        );
    }
    if stamped > 0 {
        tracing::info!(
            "Backfilled messages.kind on {stamped} pre-column row(s) (#1308): each row now \
             carries the answer the legacy classifier gave it, so the sniff is no longer read \
             for it."
        );
    }
    Ok(stamped > 0)
}

/// Suffix of the per-database state file that records a clean `compaction`
/// folding pass (#1308, step 4).
///
/// Appended to the database path through
/// [`crate::db::migration_snapshot::sidecar_path`], so it sits beside
/// `opencrabs.db` the way SQLite's own `-wal` does — and it is a SEPARATE file
/// from [`KIND_BACKFILL_DONE_SUFFIX`]: the backfill reconciles rows that have
/// no kind at all, this pass reconciles rows that have a kind the current
/// vocabulary no longer spells, and each must be able to run on a profile the
/// other has already finished. Its presence — the file is EMPTY — is the only
/// thing it asserts: the one-time pass ran to completion against this database
/// and must never scan again.
pub(crate) const KIND_GRANULAR_DONE_SUFFIX: &str = "-kind-granular-done";

/// How many rows [`heal_messages_kind_granular`] classifies per write
/// transaction. Same bound and same reasoning as [`KIND_BACKFILL_CHUNK_ROWS`]:
/// one chunk bounds the write set of a multi-GB profile, and the population
/// here is tiny (66 rows on the ops profile), so this cap is a ceiling and not
/// a plan.
const KIND_GRANULAR_CHUNK_ROWS: usize = 5_000;

/// One-time fold of the pre-#1308 coarse `compaction` kind into the granular
/// `compaction_*` spelling (#1308, step 4).
///
/// # The rows this exists for
///
/// Before #1308 the column carried ONE value for every compaction marker:
/// `compaction`. That value is deliberately absent from
/// [`crate::db::models::MessageKind::from_str`] — one value covered all three
/// marker kinds, so no answer it could give is the right one — which means
/// those rows fall through to the text sniff exactly like a `NULL` row does.
/// [`heal_messages_kind_backfill`] cannot see them (its predicate is `kind IS
/// NULL`), so the sniff would keep a live population after the backfill and
/// the deletion of the sniff would change how these rows read. This pass
/// removes that population: it rewrites each `compaction` row to the granular
/// spelling the classifier answers for its text.
///
/// # The classifier is the oracle, not an assumption
///
/// The measured population is all `user` rows opening
/// `[CONTEXT COMPACTION — Cron job execution boundary]`, which
/// [`crate::brain::agent::compaction_boundary::kind_of_legacy_parts`] calls
/// `compaction_restart`. That is a fact about today's rows, not a rule this
/// pass may assume: a row whose text says it is a delta segment, or a
/// suspended pass, gets THAT answer. And a row the classifier cannot name — a
/// role it knows nothing about — is left EXACTLY as it was (`compaction`),
/// never nulled: nulling it would demote it from "a marker of unknown shape"
/// to "a tool-result carrier", which is a different, wrong claim.
///
/// # Idempotence, and the state file
///
/// The `UPDATE` carries `WHERE kind = 'compaction'`, so a re-run of a chunk
/// that already landed touches nothing, an interrupted pass resumes at the
/// first coarse row, and a row folded to a granular value is never revisited.
/// A COMPLETED pass writes the empty [`KIND_GRANULAR_DONE_SUFFIX`] state file
/// beside the database and every later boot early-outs on it.
///
/// # What it is NOT in
///
/// Deliberately absent from [`heals_would_write`] for the same reason as the
/// backfill: that probe arms the pre-migration `VACUUM INTO`, measured at 331 s
/// for a 1.31 GB profile (#1034). A data heal in the post-migration pass needs
/// no snapshot — the old binary reads a `compaction` row and a
/// `compaction_restart` row identically, through the sniff this pass exists to
/// retire.
///
/// Returns `true` when it folded at least one row.
pub(crate) fn heal_messages_kind_granular(conn: &rusqlite::Connection) -> rusqlite::Result<bool> {
    if !has_table(conn, "messages")? || !has_column(conn, "messages", "kind")? {
        return Ok(false);
    }

    // As in the backfill: a database with no backing file has nowhere to put
    // the state file, so it is not a pass — a `:memory:` database has no
    // history to reconcile.
    let db_file = match crate::db::migration_snapshot::backing_file(conn) {
        Ok(Some(file)) => file,
        Ok(None) => return Ok(false),
        Err(e) => {
            tracing::debug!(
                "Skipping the messages.kind `compaction` fold: could not resolve the database \
                 file: {e}"
            );
            return Ok(false);
        }
    };
    let state = crate::db::migration_snapshot::sidecar_path(
        std::path::Path::new(&db_file),
        KIND_GRANULAR_DONE_SUFFIX,
    );
    if state.exists() {
        return Ok(false);
    }

    let mut last_rowid: i64 = 0;
    let mut folded: u64 = 0;

    loop {
        let batch: Vec<(i64, String, String)> = {
            let mut stmt = conn.prepare(
                "SELECT rowid, role, content FROM messages \
                  WHERE kind = 'compaction' AND rowid > ?1 ORDER BY rowid LIMIT ?2",
            )?;
            let rows = stmt.query_map(
                rusqlite::params![last_rowid, KIND_GRANULAR_CHUNK_ROWS as i64],
                |r| {
                    Ok((
                        r.get::<_, i64>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                    ))
                },
            )?;
            rows.collect::<rusqlite::Result<Vec<_>>>()?
        };
        if batch.is_empty() {
            break;
        }
        let short = batch.len() < KIND_GRANULAR_CHUNK_ROWS;
        last_rowid = batch[batch.len() - 1].0;

        // One transaction per chunk, as in the backfill: a killed boot leaves a
        // prefix folded, and the next boot resumes at the first remaining
        // coarse row.
        let tx = conn.unchecked_transaction()?;
        let written = {
            let mut update = tx.prepare_cached(
                "UPDATE messages SET kind = ?1 WHERE rowid = ?2 AND kind = 'compaction'",
            )?;
            let mut n = 0u64;
            for (rowid, role, content) in &batch {
                // A row the classifier cannot name KEEPS its coarse value: it
                // is still a compaction marker as far as anyone knows, and a
                // NULL would reclassify it as a tool-result carrier.
                let Some(kind) =
                    crate::brain::agent::compaction_boundary::kind_of_legacy_parts(role, content)
                else {
                    continue;
                };
                n += update.execute(rusqlite::params![kind.as_str(), rowid])? as u64;
            }
            n
        };
        tx.commit()?;
        folded += written;

        if short {
            break;
        }
    }

    // Only a CLEAN pass records itself, so an interrupted run re-scans what is
    // left instead of being taken for complete.
    if let Err(e) = std::fs::write(&state, b"") {
        tracing::warn!(
            "Folded {folded} coarse `compaction` messages.kind row(s) but could not record the \
             one-time pass at {}: {e}. The next boot will scan again for `kind = \
             'compaction'` rows.",
            state.display()
        );
    }
    if folded > 0 {
        tracing::info!(
            "Folded {folded} pre-granular `compaction` messages.kind row(s) into the granular \
             spelling (#1308): each row now carries the answer the legacy classifier gave its \
             text, so no reader has to sniff it."
        );
    }
    Ok(folded > 0)
}

/// Suffix of the per-database state file that records a clean granular-fold
/// pass over the pre-granular `compaction` kind (#1308, step 4).
///
/// A SEPARATE file from [`KIND_BACKFILL_DONE_SUFFIX`] on purpose: the two
/// passes answer different questions (a row with no kind at all vs a row with a
/// kind the current vocabulary no longer spells), and each must be able to run
/// against a database the other already finished. Written empty through
/// [`crate::db::migration_snapshot::sidecar_path`], so its presence alone
/// records that the pass ran to completion and must never scan again.
pub(crate) const KIND_GRANULAR_DONE_SUFFIX: &str = "-kind-granular-done";

/// How many rows [`heal_messages_kind_granular`] classifies per write
/// transaction. Same bound as [`KIND_BACKFILL_CHUNK_ROWS`]; the population here
/// is tiny (66 rows on the ops profile), so this is a ceiling, not a plan.
const KIND_GRANULAR_CHUNK_ROWS: usize = 5_000;

/// One-time fold of the pre-granular `kind = 'compaction'` rows into the
/// granular `compaction_restart` / `compaction_delta` /
/// `compaction_suspended` spelling (#1308, step 4).
///
/// # Why these rows are a separate population
///
/// Before #1308 the column could only say that a row was *some* compaction
/// marker: one value, `compaction`. That value is deliberately absent from
/// [`crate::db::models::MessageKind::from_str`] — one value covered all three
/// marker kinds, so no answer it could give is the right one — which means a
/// coarse row falls through to the text sniff exactly like a `kind IS NULL`
/// row. [`heal_messages_kind_backfill`] cannot see it (its predicate is
/// `kind IS NULL`), so without this pass the sniff keeps a live caller-derived
/// population forever and deleting it would silently change how those rows
/// read.
///
/// # The classifier answers; nothing is assumed
///
/// Every row is classified by the SAME oracle the backfill uses
/// ([`crate::brain::agent::compaction_boundary::kind_of_legacy_parts`]), so the
/// two can never disagree. Today's 66 measured rows are all `user` rows opening
/// `[CONTEXT COMPACTION — Cron job execution boundary]`, which that classifier
/// calls `compaction_restart` — but that is a fact about today's data, not a
/// rule this pass encodes: a coarse row whose text is a delta segment or a
/// suspended pass is folded to THAT kind.
///
/// A row the classifier cannot name (a role nobody writes) is left exactly as
/// it is — still `compaction`. It is NOT nulled: `NULL` means "a tool-result
/// carrier or a row outside the kind population", which is a different claim,
/// and making it would lose the one thing the row does assert.
///
/// # Idempotence, and the state file
///
/// The `UPDATE` carries `WHERE kind = 'compaction'`, so a resumed pass picks up
/// at the first row still carrying the coarse value and a re-run of a chunk
/// that already landed touches nothing. A COMPLETED pass writes the empty
/// [`KIND_GRANULAR_DONE_SUFFIX`] state file beside the database; every later
/// boot early-outs on it.
///
/// # What it is NOT in
///
/// Deliberately absent from [`heals_would_write`], for the same reason as the
/// backfill: that probe arms the pre-migration `VACUUM INTO` (#1034 — 331 s on a
/// 1.31 GB profile). A wrong label here is one a re-run of this pass repairs,
/// and the old binary reads a `compaction_restart` row and a `compaction` row
/// identically (it retains its own coarse reading), so no snapshot is owed.
///
/// Returns `true` when it folded at least one row.
pub(crate) fn heal_messages_kind_granular(conn: &rusqlite::Connection) -> rusqlite::Result<bool> {
    if !has_table(conn, "messages")? || !has_column(conn, "messages", "kind")? {
        return Ok(false);
    }

    // No backing file (`:memory:`) means nowhere to record that the one-time
    // pass happened, so it is not a pass at all — same reasoning as the
    // backfill.
    let db_file = match crate::db::migration_snapshot::backing_file(conn) {
        Ok(Some(file)) => file,
        Ok(None) => return Ok(false),
        Err(e) => {
            tracing::debug!(
                "Skipping the pre-granular `compaction` fold: could not resolve the database \
                 file: {e}"
            );
            return Ok(false);
        }
    };
    let state = crate::db::migration_snapshot::sidecar_path(
        std::path::Path::new(&db_file),
        KIND_GRANULAR_DONE_SUFFIX,
    );
    if state.exists() {
        return Ok(false);
    }

    let mut last_rowid: i64 = 0;
    let mut folded: u64 = 0;

    loop {
        let batch: Vec<(i64, String, String)> = {
            let mut stmt = conn.prepare(
                "SELECT rowid, role, content FROM messages \
                  WHERE kind = 'compaction' AND rowid > ?1 ORDER BY rowid LIMIT ?2",
            )?;
            let rows = stmt.query_map(
                rusqlite::params![last_rowid, KIND_GRANULAR_CHUNK_ROWS as i64],
                |r| {
                    Ok((
                        r.get::<_, i64>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                    ))
                },
            )?;
            rows.collect::<rusqlite::Result<Vec<_>>>()?
        };
        if batch.is_empty() {
            break;
        }
        let short = batch.len() < KIND_GRANULAR_CHUNK_ROWS;
        last_rowid = batch[batch.len() - 1].0;

        // One transaction per chunk, so a killed boot leaves a prefix folded
        // and the next boot resumes at the first coarse row. A `?` inside the
        // block drops the transaction, which rolls the chunk back.
        let tx = conn.unchecked_transaction()?;
        let written = {
            let mut update = tx.prepare_cached(
                "UPDATE messages SET kind = ?1 WHERE rowid = ?2 AND kind = 'compaction'",
            )?;
            let mut n = 0u64;
            for (rowid, role, content) in &batch {
                // A row the classifier cannot name stays `compaction`: the
                // coarse value still says "this is a compaction marker whose
                // shape was never recorded", where NULL would say "not in the
                // kind population at all".
                let Some(kind) =
                    crate::brain::agent::compaction_boundary::kind_of_legacy_parts(role, content)
                else {
                    continue;
                };
                n += update.execute(rusqlite::params![kind.as_str(), rowid])? as u64;
            }
            n
        };
        tx.commit()?;
        folded += written;

        if short {
            break;
        }
    }

    // Only a CLEAN pass records itself.
    if let Err(e) = std::fs::write(&state, b"") {
        tracing::warn!(
            "Folded {folded} pre-granular `compaction` messages.kind row(s) but could not \
             record the one-time pass at {}: {e}. The next boot will scan again for what is \
             left.",
            state.display()
        );
    }
    if folded > 0 {
        tracing::info!(
            "Folded {folded} pre-granular `compaction` messages.kind row(s) into the granular \
             kinds (#1308): each row now carries the answer the legacy classifier gave its text, \
             so no reader has to sniff it."
        );
    }
    Ok(folded > 0)
}

/// Create `pending_followups.stale_at` when it is absent (#1175).
///
/// `NULL` = the keyboard is still ARMED (hydrated back into the live map at
/// boot). Non-NULL = the token was cleared by a #597 wipe but its merged-host
/// bubble still renders buttons inside the body; the row is kept so the stale
/// strip can find the host shape after a restart. Before this column the
/// rescued shape lived only in the process-local `stale_hosts` deque (cap 32),
/// so a restart blinded the strip and the bubble answered every tap with
/// `message is not modified` — the zombie.
///
/// Supplied by a heal rather than a `MIGRATION_SQL` entry for the same reason
/// as [`heal_messages_resolved_model`]: a new index re-arms the pre-migration
/// `VACUUM INTO` on every profile (#1034). Historical rows read NULL, which is
/// correct — a pre-existing row is either armed or already deleted.
pub(crate) fn heal_pending_followups_stale_at(
    conn: &rusqlite::Connection,
) -> rusqlite::Result<bool> {
    if !has_table(conn, "pending_followups")? || has_column(conn, "pending_followups", "stale_at")?
    {
        return Ok(false);
    }
    conn.execute_batch("ALTER TABLE pending_followups ADD COLUMN stale_at INTEGER;")?;
    tracing::info!(
        "Added pending_followups.stale_at (#1175): a cleared keyboard's host shape now \
         survives a restart, so the stale strip can still find the bubble."
    );
    Ok(true)
}

/// Create `usage_ledger.resolved_model` when it is absent (#1046).
///
/// The ledger's `model` column holds the REQUESTED id (normalised for `/usage`
/// aggregation), so a gateway combo route bills to the route name rather than
/// to the model that answered. This column keeps the served id beside it.
///
/// Supplied by a heal for the same reason as [`heal_messages_resolved_model`]:
/// a new `MIGRATION_SQL` index re-arms the pre-migration `VACUUM INTO` on
/// every profile (#1034). Historical rows read NULL — the value was never
/// captured before this column existed, so there is nothing to backfill.
/// The table itself is older, so a missing `usage_ledger` is not this
/// function's job.
pub(crate) fn heal_usage_ledger_resolved_model(
    conn: &rusqlite::Connection,
) -> rusqlite::Result<bool> {
    if !has_table(conn, "usage_ledger")? || has_column(conn, "usage_ledger", "resolved_model")? {
        return Ok(false);
    }
    conn.execute_batch("ALTER TABLE usage_ledger ADD COLUMN resolved_model TEXT;")?;
    tracing::info!(
        "Added usage_ledger.resolved_model (#1046): the ledger can now name the model that \
         actually served a row, not only the one that was requested."
    );
    Ok(true)
}

/// Create `sessions.parent_session_id` when it is absent (#192).
///
/// This heal is the column's **only** source — there is deliberately no
/// `MIGRATION_SQL` entry for it. A new migration index raises
/// `MIGRATION_COUNT`, and `needs_pre_migration_snapshot` then returns `true`
/// for every profile stamped below it, re-arming a full `VACUUM INTO` on each
/// boot (#1034: 155 s for default's 637 MB, ~331 s for ops' 1.31 GB, behind a
/// 90 s CLI cap). A heal costs one `PRAGMA table_info` on a healthy boot and
/// `ALTER`s only the database that lacks the column, so the column arrives
/// with no new index and no snapshot obligation. `heal_cron_deliver_mode` and
/// the two `history_text` heals already carry their columns this way.
///
/// The table itself is older, so a missing `sessions` is not this function's
/// job.
pub(crate) fn heal_sessions_parent_session_id(
    conn: &rusqlite::Connection,
) -> rusqlite::Result<bool> {
    if !has_table(conn, "sessions")? || has_column(conn, "sessions", "parent_session_id")? {
        return Ok(false);
    }
    conn.execute_batch("ALTER TABLE sessions ADD COLUMN parent_session_id TEXT;")?;
    tracing::warn!(
        "Healed sessions: the parent_session_id column was missing although the schema was \
         stamped past it (#192). A child session would have been indistinguishable from a \
         lane that spawned nothing."
    );
    Ok(true)
}

/// Add `sessions.include_brain` and `sessions.read_only` when they are absent.
///
/// A spawned child's grant is frozen on the in-memory `SubAgent`
/// (`subagent/manager.rs`) and was never written to disk, so "how many children
/// ran with the workspace brain" could only be answered by string-matching a
/// child's first message for the capability note — a reconstruction, not a
/// query. These two nullable columns make it one `SELECT`.
///
/// Supplied by a heal rather than a `MIGRATION_SQL` entry, for the reason
/// recorded on [`heal_sessions_parent_session_id`]: a new migration index
/// re-arms the pre-migration `VACUUM INTO` snapshot on every profile (#1034),
/// and an `ALTER TABLE ... ADD COLUMN` on a nullable column touches no rows, so
/// a crash mid-way costs nothing a re-run cannot redo.
///
/// Deliberately NOT asked about in [`heals_would_write`]: every existing profile
/// lacks both columns, so the predicate would answer "yes" everywhere and
/// re-arm the very snapshot this heal avoids needing. Same reasoning as the
/// #855 FTS heal.
pub(crate) fn heal_sessions_subagent_grant(conn: &rusqlite::Connection) -> rusqlite::Result<bool> {
    if !has_table(conn, "sessions")? {
        return Ok(false);
    }
    let mut changed = false;
    if !has_column(conn, "sessions", "include_brain")? {
        conn.execute_batch("ALTER TABLE sessions ADD COLUMN include_brain INTEGER;")?;
        changed = true;
    }
    if !has_column(conn, "sessions", "read_only")? {
        conn.execute_batch("ALTER TABLE sessions ADD COLUMN read_only INTEGER;")?;
        changed = true;
    }
    if changed {
        tracing::warn!(
            "Healed sessions: the sub-agent grant columns (include_brain, read_only) were \
             missing. Child grants are now recorded on the child's own row instead of being \
             reconstructable only from its first message."
        );
    }
    Ok(changed)
}

/// Create `feedback_ledger(event_type, created_at)` when it is absent (#1077).
///
/// The per-type retention leg added by #1077 deletes `event_type =
/// 'tool_success'` rows on a window of their own, separate from the uniform
/// `feedback_ledger` window. `tool_success` is the overwhelming majority of the
/// table, so without this index that `DELETE` scans the table it exists to
/// shrink — and the table's whole problem is its size.
///
/// Supplied by a heal rather than a migration entry: a new `MIGRATION_SQL`
/// index raises `MIGRATION_COUNT`, which re-arms the pre-migration `VACUUM INTO`
/// on every profile stamped below the new count (#1034: ~331 s for the ops
/// profile's 1.31 GB behind a 90 s CLI cap). An index is additive and preserves
/// every row, so it buys nothing a snapshot would protect. Also deliberately not
/// in [`heals_would_write`], for the same additive-index reason.
///
/// The table itself is older, so a missing `feedback_ledger` is not this
/// function's job.
pub(crate) fn heal_feedback_ledger_type_created_index(
    conn: &rusqlite::Connection,
) -> rusqlite::Result<bool> {
    if !has_table(conn, "feedback_ledger")? || has_index(conn, "idx_feedback_ledger_type_created")?
    {
        return Ok(false);
    }
    conn.execute_batch(
        "CREATE INDEX IF NOT EXISTS idx_feedback_ledger_type_created \
         ON feedback_ledger(event_type, created_at);",
    )?;
    tracing::info!(
        "Created feedback_ledger(event_type, created_at) (#1077): the per-type retention leg \
         can now delete its own rows as a range walk instead of a table scan."
    );
    Ok(true)
}

/// Drop the three `usage_ledger` indexes a reverted heal left behind (#1097).
///
/// This is the mirror image of every heal above, and it exists because they are
/// create-if-absent BY CONSTRUCTION: removing one is a no-op on any database
/// where it already ran. The intermediate build between `2bd49a860` (which
/// added a create-index heal for these three) and `53b1d9570` (the #1076
/// revert) created `idx_usage_ledger_created`, `idx_usage_ledger_session` and
/// the covering `idx_usage_ledger_provider`; the revert deleted only the
/// creation path and never emitted a `DROP INDEX`, so the indexes survive in
/// every live database that ran that window — measured on 2 of 9 profiles,
/// absent on the other 7.
///
/// The owner's #1076 ruling: on 41,174 rows / 3.7 MB the table fits inside the
/// 64 MB page cache, so these indexes bought zero warm read gain against a
/// 1.97x insert cost. The `(provider, cost, token_count)` one is a COVERING
/// index, the most expensive of the three to maintain.
///
/// Deliberately NOT in [`heals_would_write`]: a `DROP INDEX` touches no rows,
/// so the pre-migration `VACUUM INTO` would protect nothing while costing 331 s
/// / 1.31 GB on the ops profile behind a 90 s CLI cap (#1034) — the same
/// reasoning as the #855 clause there. No `VACUUM` either: the freelist pages
/// the drops leave behind are acceptable.
///
/// Returns `true` only when at least one of the three indexes was present.
pub(crate) fn heal_drop_usage_ledger_indexes(
    conn: &rusqlite::Connection,
) -> rusqlite::Result<bool> {
    if !has_table(conn, "usage_ledger")? {
        return Ok(false);
    }
    let any_present = has_index(conn, "idx_usage_ledger_created")?
        || has_index(conn, "idx_usage_ledger_session")?
        || has_index(conn, "idx_usage_ledger_provider")?;
    if !any_present {
        return Ok(false);
    }
    conn.execute_batch(
        "DROP INDEX IF EXISTS idx_usage_ledger_created; \
         DROP INDEX IF EXISTS idx_usage_ledger_session; \
         DROP INDEX IF EXISTS idx_usage_ledger_provider;",
    )?;
    tracing::info!(
        "Dropped the orphaned usage_ledger indexes (#1097): an intermediate build's heal created \
         them and the #1076 revert removed only the creation path, never the indexes themselves."
    );
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn declared_effects_resolve_to_the_measured_indices() {
        // The indices below are the #724 MEASUREMENT — a 59-migration fork
        // list. They stay literal on purpose: they are the arithmetic this
        // design was built against, and deriving them from `MIGRATION_SQL` is
        // what makes a re-sort surface HERE instead of as a wrong stamp at
        // boot. A failure means the list moved under the design, which is the
        // event the design exists to survive.
        let index_of = migration_index_1based;
        assert_eq!(
            index_of("ALTER TABLE pending_requests ADD COLUMN channel_thread_id TEXT;"),
            44
        );
        assert_eq!(
            index_of("ALTER TABLE projects ADD COLUMN repo_remote TEXT;"),
            46
        );
        assert_eq!(
            index_of(
                "ALTER TABLE session_seen_skills ADD COLUMN active INTEGER NOT NULL DEFAULT 0;"
            ),
            48
        );
        assert_eq!(
            index_of("ALTER TABLE cron_jobs ADD COLUMN trigger_cmd TEXT;"),
            51
        );
        // The two shifts a v0.5.3 stamp is measured against: `repo_remote` sat
        // at 42 then, `cron_trigger_pipeline` at 45. If either fires, the shift
        // table in the issue's measured evidence is stale.
        assert_ne!(
            index_of("ALTER TABLE projects ADD COLUMN repo_remote TEXT;"),
            42
        );
        assert_ne!(
            index_of("ALTER TABLE cron_jobs ADD COLUMN trigger_cmd TEXT;"),
            45
        );
    }

    /// The declaration table is only trustworthy if every row resolves, no row
    /// is ambiguous, and no declared object is dropped later in the list.
    ///
    /// A marker that matches an EARLIER migration would silently point the
    /// reconciliation at the wrong index, which is the very failure the table
    /// exists to prevent — so uniqueness is asserted, not assumed.
    #[test]
    fn declared_effects_resolve_and_are_never_dropped_later() {
        // Resolve every marker, asserting it matches exactly one migration.
        let mut declared: Vec<(usize, &str, Effect)> = Vec::new();
        for (marker, effect) in MIGRATION_EFFECTS {
            let hits: Vec<usize> = crate::db::database::MIGRATION_SQL
                .iter()
                .enumerate()
                .filter(|(_, sql)| sql.contains(marker))
                .map(|(i, _)| i)
                .collect();
            assert_eq!(
                hits.len(),
                1,
                "declared marker {marker:?} must appear in exactly one migration, found at \
                 1-based indices {:?}",
                hits.iter().map(|i| i + 1).collect::<Vec<_>>()
            );
            declared.push((hits[0], *marker, *effect));
        }

        // No declared object name is listed twice (a copy-paste guard: two rows
        // for the same object would make the second a silent no-op).
        let mut tables: Vec<&str> = Vec::new();
        let mut indexes: Vec<&str> = Vec::new();
        for (_, _, effect) in &declared {
            match *effect {
                Effect::Table(t) => tables.push(t),
                Effect::Index(i) => indexes.push(i),
                Effect::Column(_, _) => {}
            }
        }
        for (kind, names) in [("table", &mut tables), ("index", &mut indexes)] {
            let before = names.len();
            names.sort_unstable();
            names.dedup();
            assert_eq!(
                names.len(),
                before,
                "a {kind} is declared more than once in MIGRATION_EFFECTS"
            );
        }

        // No declared object is dropped by a LATER migration: the fill-below
        // pass would resurrect it. `plans` / `plan_tasks` are dropped at index
        // 30, which is exactly why nothing below it may be declared.
        for (idx, marker, effect) in &declared {
            let later = crate::db::database::MIGRATION_SQL[*idx + 1..].join("\n");
            match *effect {
                Effect::Table(t) => assert!(
                    !later.contains(&format!("DROP TABLE IF EXISTS {t}"))
                        && !later.contains(&format!("DROP TABLE {t}")),
                    "declared table {t:?} (marker {marker:?}) is dropped by a later migration"
                ),
                Effect::Index(i) => assert!(
                    !later.contains(&format!("DROP INDEX IF EXISTS {i}"))
                        && !later.contains(&format!("DROP INDEX {i}")),
                    "declared index {i:?} (marker {marker:?}) is dropped by a later migration"
                ),
                Effect::Column(_, c) => assert!(
                    !later.contains(&format!("DROP COLUMN {c}")),
                    "declared column {c:?} (marker {marker:?}) is dropped by a later migration"
                ),
            }
        }

        // Every declared effect must have a statement in its OWN migration that
        // creates it: `apply_effect` applies a missing object by extracting that
        // statement, and a declaration the migration cannot satisfy is a defect
        // in this module rather than a schema state — so it is asserted here
        // instead of discovered as a failed boot.
        for (idx, marker, effect) in &declared {
            assert!(
                statement_for(crate::db::database::MIGRATION_SQL[*idx], *effect).is_some(),
                "no statement in migration {} creates {effect:?} (marker {marker:?})",
                idx + 1
            );
        }
    }

    /// The declared set must have NO HOLES across the window it spans.
    ///
    /// Pass 1 advances the stamp past every DECLARED migration that is already
    /// applied; pass 2 then fills every declared migration left below the final
    /// stamp. A declared migration is therefore either applied below the stamp
    /// or wholly absent above it. An UNDECLARED migration inside that span is
    /// neither: the stamp steps over it and `to_latest` never revisits anything
    /// below the stamp, so it is skipped in silence — the exact failure class
    /// #724 exists to remove, reintroduced by the fix itself.
    ///
    /// Asserted statically: the declared indices form ONE contiguous run, and
    /// that run BRIDGES the replay hazards. A span that stopped short of the
    /// second hazard could not legally cross from the first to it, and the
    /// crash would merely move along instead of going away.
    #[test]
    fn declared_effects_cover_the_whole_window() {
        let mut indices: Vec<usize> = resolved_effects().iter().map(|(i, _)| *i).collect();
        indices.sort_unstable();
        indices.dedup();
        assert!(!indices.is_empty(), "the declared set is empty");

        for pair in indices.windows(2) {
            assert_eq!(
                pair[1],
                pair[0] + 1,
                "hole in the declared set: 0-based index {} (migration {}) is undeclared, so \
                 the stamp would step over it and `to_latest` would never apply it",
                pair[0] + 1,
                pair[0] + 2
            );
        }

        // The span has to contain every hazard and every hole-closer the walk
        // must cross, or the stamp cannot reach the far side of the re-sort.
        // The last entry is the far-side replay hazard #774 added: it is
        // PRESENT on the victim, so a span that stopped short of it would leave
        // the stamp below it and let `to_latest` replay the `ADD COLUMN`.
        let last = *indices.last().expect("non-empty, asserted above");
        let span = indices[0]..=last;
        for marker in [
            "ALTER TABLE projects ADD COLUMN repo_remote TEXT;",
            "ALTER TABLE cron_jobs ADD COLUMN trigger_cmd TEXT;",
            "CREATE TABLE IF NOT EXISTS whatsapp_newsletter_cursors",
            "ALTER TABLE cron_jobs ADD COLUMN run_once INTEGER NOT NULL DEFAULT 0;",
        ] {
            let idx = migration_index_0based(marker);
            assert!(
                span.contains(&idx),
                "0-based index {idx} of {marker:?} is outside the declared span {span:?}: the \
                 walk cannot cross the hazard it is declared for"
            );
        }
    }
}
