//! Durable parking for undelivered pushes (#111).
//!
//! Every chokepoint that parks a push in memory (`PARKED` for
//! restart-recovery reports, `pending_reactions` for Telegram mid-turn
//! follow-ups) is wiped by a process kill. The `notify_queue` table is the
//! durable twin: each in-memory park also writes one row, and each consume
//! site clears the matching rows on delivery — the same posture the
//! tombstone persistence (#73) established.
//!
//! Best-effort by design, both directions:
//! - A failed persist costs a loud error log, the push rides the in-memory
//!   queue alone (exactly the pre-#111 behavior).
//! - A failed clear costs a stale row that boot redelivery replays — a
//!   DUPLICATE after restart, never a lost message.
//!
//! `None` before the DB is initialized (early startup, tests) simply means
//! durable parking is skipped, mirroring [`super::restart_recovery`]'s
//! tombstone posture. Entry points are runtime-agnostic: outside a live
//! tokio runtime (sync tests, pre-boot) the work is skipped with a debug
//! log rather than panicking — a sync context cannot await the DB anyway,
//! and the in-memory queue still holds the push.

use super::types::QueuedUserMessage;
use crate::db::NotifyQueueRepository;
use std::sync::atomic::{AtomicBool, Ordering};
use uuid::Uuid;

/// One day, the unit the reap ceiling is expressed in. Age is a schema-free
/// stand-in for a redelivery count, which would have needed a new column —
/// and the shipped table is deliberately unchanged.
const STALE_ROW_SECS: i64 = 24 * 60 * 60;

/// How long a row may survive in `notify_queue` before it is reaped.
///
/// Three days of passes is long past the point where a route is coming back:
/// each pass re-offers the row, so a row this old has been declined by every
/// pass since it was parked. Only [`reap_stale_after_redelivery`] reads it,
/// and only after the current pass has made its own offer.
pub(crate) const MAX_ROW_AGE_SECS: i64 = 3 * STALE_ROW_SECS; // 72h (259,200s)

/// How often the whole redelivery pass runs on a live process (#931).
///
/// The ceiling above is enforced by exactly one place — the reap at the end of
/// [`redeliver_persisted`] — and until #931 that pass ran once per boot. A
/// daemon that stayed up for days therefore never reaped anything: measured
/// live, rows 6.78h past the 72h ceiling on a host whose daemon had been up
/// 11.59h, with `NRestarts=0`. This is the cadence that closes the gap.
///
/// The constant lives HERE, beside [`MAX_ROW_AGE_SECS`], so the ceiling and
/// the cadence that enforces it are read together and cannot drift apart.
/// Hourly because age is expressed in hours; a tighter period only buys
/// wakeups.
pub(crate) const NOTIFY_REAP_INTERVAL_SECS: u64 = 3600;

/// Set while a periodic redelivery pass is in flight (#931).
///
/// Two overlapping passes are a duplicate-delivery path, not merely wasted
/// work: both read the same rows, both offer them, and both `clear_batch`
/// ids the other may already have delivered. A spawned tick makes overlap
/// reachable whenever one pass outlives the interval, so the tick that loses
/// the race skips instead.
static PERIODIC_PASS_RUNNING: AtomicBool = AtomicBool::new(false);

/// RAII single-flight permit: dropping it releases the flag.
///
/// A manual `store(false)` at the end of the pass would strand the guard on
/// every early `return` and on a panic — turning one transient overlap into a
/// permanently dead ticker, which looks exactly like the bug #931 fixes. `Drop`
/// runs on all of those paths.
pub(crate) struct PassGuard<'a> {
    flag: &'a AtomicBool,
}

impl Drop for PassGuard<'_> {
    fn drop(&mut self) {
        self.flag.store(false, Ordering::Release);
    }
}

/// Take the single-flight permit, or `None` when a pass already holds it.
///
/// The flag is a parameter rather than a bare static so the guard is testable
/// in isolation; production passes [`PERIODIC_PASS_RUNNING`].
pub(crate) fn try_enter_pass(flag: &AtomicBool) -> Option<PassGuard<'_>> {
    if flag.swap(true, Ordering::AcqRel) {
        return None;
    }
    Some(PassGuard { flag })
}

/// The busy-lane framing prepended to a push that lands while its target is
/// mid-turn (fork #13). It lives here, beside the durable-queue text
/// normalisation it has to survive, because the two are one contract.
pub(crate) const BUSY_LANE_WRAPPER: &str =
    "[queued while you were working — re-anchor to your current task after reading this]\n\n";

/// The text a durable row must carry for a push (#439/#366).
///
/// The row holds the push's OWN text: the busy-lane framing is presentation
/// applied when the push is handed to a turn, never part of the push's
/// identity. Two measured reasons (2026-09-30):
///
/// 1. The framing was re-applied on every re-offer, so the stored text grew by
///    one wrapper per boot — two live rows read `wrappers=2`.
/// 2. `clear_matching` is content-exact, so a clear issued with the
///    pre-framing text could never match a framed row. The row then survived
///    the very delivery that should have retired it, and the next boot
///    re-delivered it: one duplicate per boot, forever.
pub(crate) fn durable_context_text(context_text: &str) -> String {
    strip_busy_wrapper(context_text).to_string()
}

/// Strip every leading busy-lane framing wrapper.
///
/// Repeated, not single-pass: rows written before the framing was excluded
/// from the durable text can carry two or more, and leaving one behind would
/// defeat the content-exact match this exists to restore.
pub(crate) fn strip_busy_wrapper(text: &str) -> &str {
    let mut rest = text;
    while let Some(stripped) = rest.strip_prefix(BUSY_LANE_WRAPPER) {
        rest = stripped;
    }
    rest
}

/// What the `user` row of a turn must contain, or `None` when the turn is
/// internal chrome that must write no row at all.
///
/// Three inputs decide it, and getting any one wrong loses a report (#1024)
/// or pollutes chat history with raw scaffolding (#1027):
///
/// - **The wrapper is not intent.** `[System:` is tested on the stripped form,
///   because the busy-lane framing sits in FRONT of the marker and made an
///   internal push read as a fresh user instruction.
/// - **A plain user turn persists its display text.** Unchanged behaviour, and
///   the #722 guarantee: what the user typed, never the LLM-augmented frame.
/// - **A continuation persists only a durable record.** A push carrying one
///   (a finished sub-agent's report, #1024) IS the history — it is what a
///   later turn reads — so it is written. A continuation without one is
///   internal chrome and writes nothing, exactly as before.
pub(crate) fn user_row_text<'a>(
    user_message: &'a str,
    display_text_override: Option<&'a str>,
    history_text_override: Option<&'a str>,
) -> Option<&'a str> {
    if !strip_busy_wrapper(user_message).starts_with("[System:") {
        return Some(display_text_override.unwrap_or(user_message));
    }
    history_text_override
}

/// Prepend the busy-lane framing, normalising to EXACTLY one.
///
/// The postcondition is "at most once", so input that already carries the
/// framing must come back with ONE wrapper, not with its original count. A
/// plain `starts_with` guard is not enough: it passes 0 and 1 through
/// correctly but leaves two or more untouched, and rows written before the
/// framing was excluded from the durable text do carry two or more (measured
/// live 2026-09-30: `wrappers=2`). A push re-offered at boot, or an item
/// re-queued after a lost turn race, must neither keep nor accumulate a
/// second one.
pub(crate) fn wrap_busy_once(context_text: &str) -> String {
    format!("{BUSY_LANE_WRAPPER}{}", strip_busy_wrapper(context_text))
}

fn repo() -> Option<NotifyQueueRepository> {
    crate::db::global_pool().map(|p| NotifyQueueRepository::new(p.clone()))
}

/// Seconds since the Unix epoch, saturating to 0 on a clock that predates it.
fn now_unix() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Runtime-agnostic fire-and-forget: run the future on the tokio runtime
/// when one is live, log-and-drop when none is (sync tests, pre-boot).
fn spawn_if_runtime<F>(future: F, what: &'static str)
where
    F: std::future::Future<Output = ()> + Send + 'static,
{
    match tokio::runtime::Handle::try_current() {
        Ok(handle) => {
            handle.spawn(future);
        }
        Err(_) => {
            tracing::debug!(
                target: "background_task",
                "No tokio runtime live: skipping {what} (durable parking unavailable)"
            );
        }
    }
}

/// Persist an undelivered push so a restart cannot lose it (#111).
///
/// Called at the chokepoints that park a push in memory. Best-effort: a
/// failure is logged loudly and the push rides the in-memory queue alone.
pub(crate) fn persist(session_id: Uuid, msg: &QueuedUserMessage) {
    let Some(repo) = repo() else {
        return;
    };
    // The row carries the push's OWN text, never the busy-lane framing: see
    // `durable_context_text`. Without this the framing stacks once per boot and
    // the content-exact clear can never match the row it must retire.
    let (context_text, display_text) = (
        durable_context_text(&msg.context_text),
        msg.display_text.clone(),
    );
    let (origin, bg_meta) = (msg.origin, msg.bg_meta.clone());
    // #1024: the row must carry the durable record, not just the tag, or a
    // sub-agent completion that parks across a restart loses its report.
    let history_text = msg.history_text.clone();
    spawn_if_runtime(
        async move {
            if let Err(e) = repo
                .record(
                    Uuid::new_v4(),
                    session_id,
                    &context_text,
                    &display_text,
                    origin,
                    bg_meta.as_ref(),
                    history_text.as_deref(),
                )
                .await
            {
                tracing::error!(
                    target: "background_task",
                    "Could not persist undelivered push for session {session_id}: it rides \
                     the in-memory queue alone and the next restart will lose it: {e:#}"
                );
            }
        },
        "notify_queue persist",
    );
}

/// Re-offer every persisted push from a previous process (#111).
///
/// Runs from [`super::restart_recovery::recover`] alongside the tombstone
/// redelivery, and then once per [`NOTIFY_REAP_INTERVAL_SECS`] for as long as
/// the process lives (#931). The second cadence matters because the age reap
/// at the end of the pass is the ONLY enforcement of [`MAX_ROW_AGE_SECS`]: a
/// boot-only pass left the ceiling unenforced for the whole uptime of a
/// long-lived daemon.
///
/// Rows whose session no longer exists are reaped first (Part B — nothing can
/// ever claim them), then each surviving row's push is offered to its
/// session: one that lands on a live route is cleared, one that parks again
/// keeps its row and keeps surviving restarts until the park is genuinely
/// delivered (the consume sites clear it).
///
/// Returns a [`PassReport`] that keeps the two outcomes APART (#1138). The
/// pre-#1138 pass returned one `usize` incremented once per row regardless of
/// the offer's answer, so a queue that delivered nothing reported
/// `redelivered=202` — a churning table reading as full health.
pub(crate) async fn redeliver_persisted() -> PassReport {
    match repo() {
        Some(repo) => redeliver_pass_with(&repo, super::restart_recovery::deliver_or_park).await,
        None => PassReport::default(),
    }
}

/// What one redelivery pass actually did (#1138).
///
/// `delivered` counts rows the offer ACCEPTED (a live route took them and the
/// pass cleared them). `parked` counts rows the offer DECLINED, i.e. no route
/// could take the push this pass and the row survives for the next one.
///
/// CAVEAT that must travel with `delivered` until defect 2 lands: "accepted"
/// is the route EXISTING and being handed the message, not a consumer having
/// drained it. `deliver_or_park` returns `true` on route existence, so a route
/// that enqueues into a queue nobody polls still reads as delivered here. The
/// counter stops lying about the PARKED class (the measured churn: sub-agent
/// sessions with no route at all, mislabelled delivered); it does not yet
/// prove consumption. See `restart_recovery::deliver_or_park`.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PassReport {
    /// Rows the offer accepted and the pass cleared (a route took them).
    pub delivered: usize,
    /// Rows the offer declined and the pass left for the next tick.
    pub parked: usize,
}

/// The redelivery pass itself, against an explicit repository and offer.
///
/// Split out of [`redeliver_persisted`] for two load-bearing reasons.
/// `redeliver_persisted` resolves its pool through the process-global
/// `global_pool()` `OnceLock`, which only a real `Database::connect` sets, so
/// nothing can drive the pass from a test. And the ordering contract — "the
/// reap runs only after every row has been offered" — can be proven only by
/// watching the offers happen, which a repository-level assertion cannot do.
/// `offer` is [`super::restart_recovery::deliver_or_park`] in production and
/// returns `true` when the push reached a live route.
pub(crate) async fn redeliver_pass_with<F>(repo: &NotifyQueueRepository, offer: F) -> PassReport
where
    F: Fn(Uuid, QueuedUserMessage) -> bool,
{
    // Reap rows whose session no longer exists FIRST (#111 follow-up, Part B):
    // no channel can ever claim them, so no consume site can ever clear them,
    // and re-offering them would only re-park a push nobody can receive.
    match repo.clear_dead_sessions().await {
        Ok(reaped) if !reaped.is_empty() => {
            tracing::info!(
                target: "background_task",
                "Notify queue: reaped={} row(s) whose session no longer exists",
                reaped.len()
            );
            for row in reaped {
                let age_h = now_unix().saturating_sub(row.created_at) / 3600;
                let preview: String = row
                    .context_text
                    .replace(['\n', '\r'], " ")
                    .trim()
                    .chars()
                    .take(120)
                    .collect();
                tracing::error!(
                    target: "background_task",
                    "Notify queue reaper: dropped dead-session push {} for session {} (age {}h, origin={:?}): {}",
                    row.id,
                    row.session_id,
                    age_h,
                    row.origin,
                    preview
                );
            }
        }
        Ok(_) => {}
        Err(e) => tracing::warn!(
            target: "background_task",
            "Could not reap notify-queue rows for dead sessions: {e:#}"
        ),
    }

    let rows = match repo.all().await {
        Ok(rows) => rows,
        Err(e) => {
            tracing::error!(
                target: "background_task",
                "Could not read persisted notify-queue rows: {e:#}"
            );
            return PassReport::default();
        }
    };
    let mut report = PassReport::default();
    let mut delivered_ids = Vec::new();
    for row in rows {
        // Origin and bg_meta are preserved: the echo rendering and the
        // receipt path depend on them, and the row IS the message.
        let msg = QueuedUserMessage {
            context_text: row.context_text.clone(),
            display_text: row.display_text.clone(),
            origin: row.origin,
            bg_meta: row.bg_meta.clone(),
            // #1024: the record the sender wrote, not the tag it degraded to.
            history_text: row.history_text.clone(),
        };
        if offer(row.session_id, msg) {
            delivered_ids.push(row.id);
            report.delivered += 1;
        } else {
            // Parked again (#111 follow-up, Part C): a row that keeps
            // surviving boots has no clear path. Log it as a defect rather
            // than re-offering it silently forever.
            //
            // This is the class #1138 measured: sub-agent sessions with no
            // route at all. Before #1138 the counter incremented HERE as well,
            // so 200 such rows reported `redelivered=202` — a queue delivering
            // nothing, reading as full health.
            report.parked += 1;
            let age_secs = now_unix().saturating_sub(row.created_at);
            if age_secs > STALE_ROW_SECS {
                tracing::warn!(
                    target: "background_task",
                    "Persisted push {} for session {} has survived {}h with no clear path \
                     (parked again by the redelivery pass); it keeps being re-offered until its \
                     session claims a route or it is reaped",
                    row.id,
                    row.session_id,
                    age_secs / 3600
                );
            }
        }
    }

    if let Err(e) = repo.clear_batch(&delivered_ids).await {
        // Worst case the pushes are delivered twice, never zero times.
        tracing::error!(
            target: "background_task",
            "Delivered {} persisted push(es) but could not batch clear their rows; they may be \
             re-delivered after the next restart: {e:#}",
            delivered_ids.len()
        );
    }

    // Only NOW reap by age (#182). A row is "unclaimed" because the pass
    // above just offered it and `deliver_or_park` re-parked it; anything a
    // live route could take was delivered and cleared moments ago. Reaping
    // before the offer would delete pushes for perfectly live sessions after
    // any long downtime (a sleeping laptop, a machine off over a holiday),
    // which is the one outcome this module's contract forbids.
    reap_stale_after_redelivery(repo).await;

    report
}

/// One periodic tick: run the WHOLE redelivery pass (#931).
///
/// Deliberately NOT a call to [`reap_stale_after_redelivery`]. That function is
/// correct only as the tail of [`redeliver_persisted`], where every row it sees
/// has just been offered and re-parked; driven from a timer it would delete
/// pushes for perfectly live sessions after any long downtime — a sleeping
/// laptop, a machine off over a holiday — the one outcome this module's
/// contract forbids. So the tick runs the pass, and the pass keeps its order.
///
/// Single-flight: a pass that outlives [`NOTIFY_REAP_INTERVAL_SECS`] would
/// otherwise overlap the next tick, and two concurrent passes deliver the same
/// rows twice. The losing tick skips and logs.
pub(crate) async fn run_periodic_pass() {
    let Some(_gate) = try_enter_pass(&PERIODIC_PASS_RUNNING) else {
        tracing::warn!(
            target: "background_task",
            "Notify queue: skipped a periodic redelivery pass, the previous one is still \
             running (two concurrent passes would deliver the same rows twice)"
        );
        return;
    };
    let report = redeliver_persisted().await;
    // Log when EITHER outcome is non-zero: a pass of all-parked rows is the
    // churn signature #1138 exists to make visible, and the old `> 0` on a
    // single combined count logged it as healthy redelivery.
    if report.delivered > 0 || report.parked > 0 {
        tracing::info!(
            target: "background_task",
            "Notify queue: periodic redelivery pass delivered={} parked={}",
            report.delivered,
            report.parked
        );
    }
}

/// Drop rows that survived the redelivery pass and are past the ceiling age.
///
/// Called at the END of [`redeliver_persisted`] so every row it sees has
/// already been offered to a live route and re-parked. Sessions that still
/// exist but have no channel route (headless/cron sessions, archived worker
/// topics) park pushes forever; past [`MAX_ROW_AGE_SECS`] the row is dropped
/// so the table does not grow without bound. Each drop is logged loudly: this
/// is the one place in the module where a push is genuinely lost, so it never
/// happens quietly.
async fn reap_stale_after_redelivery(repo: &NotifyQueueRepository) {
    let now = now_unix();
    let cutoff = now.saturating_sub(MAX_ROW_AGE_SECS);
    let max_age_hours = MAX_ROW_AGE_SECS / 3600;
    match repo.reap_stale_unclaimed(cutoff).await {
        Ok(reaped) if !reaped.is_empty() => {
            tracing::info!(
                target: "background_task",
                "Notify queue: reaped {} stale unclaimed push(es) older than {}h",
                reaped.len(),
                max_age_hours
            );
            for row in reaped {
                let age_h = now.saturating_sub(row.created_at) / 3600;
                let clean_text = row.context_text.replace(['\n', '\r'], " ");
                let preview: String = clean_text.trim().chars().take(120).collect();
                tracing::error!(
                    target: "background_task",
                    "Notify queue reaper: dropped undeliverable push {} for unclaimed session {} (age {}h > {}h, origin={:?}): {}",
                    row.id,
                    row.session_id,
                    age_h,
                    max_age_hours,
                    row.origin,
                    preview
                );
            }
        }
        Ok(_) => {}
        Err(e) => tracing::warn!(
            target: "background_task",
            "Could not reap stale unclaimed notify-queue rows: {e:#}"
        ),
    }
}

/// How long a post-delivery clear keeps looking for the row it must retire
/// (#439/#366, shape A).
///
/// The ordering half of the fix, and it exists because `route` CANNOT be
/// awaited: [`MessageEnqueueCallback`](super::types::MessageEnqueueCallback)
/// is `Arc<dyn Fn(Uuid, QueuedUserMessage)>` returning `()`, and
/// `build_enqueue_callback` defers the whole delivery — including its
/// `enqueue_item` → `persist` INSERT — into a `tokio::spawn` whose first act
/// is a bounded transport wait. So a clear issued at the hand-off reaches the
/// pool BEFORE the write it is retiring, which is the measured loop: one fresh
/// row per boot, one duplicate per boot, forever.
///
/// The clear therefore WAITS for its row rather than racing it, for a window
/// derived from the very budget that defers the write.
///
/// The route spends up to `CONNECT_GRACE` (which IS `ROUTE_GRACE` by
/// construction, so the two cannot drift) waiting for its transport BEFORE it
/// reaches the streaming branch that persists. A pre-fix measurement put the
/// twin 20-40 s after a boot for exactly that reason: a window shorter than
/// the grace expires before the row it is chasing exists, which is why this
/// is derived rather than fixed.
const CLEAR_MATCH_MARGIN: std::time::Duration = std::time::Duration::from_secs(5);
const CLEAR_MATCH_WINDOW: std::time::Duration = std::time::Duration::from_secs(
    super::restart_recovery::ROUTE_GRACE.as_secs() + CLEAR_MATCH_MARGIN.as_secs(),
);
/// Poll interval, matched to the transport-readiness poll so a wake follows
/// its connect on the cadence it already did.
const CLEAR_MATCH_STEP: std::time::Duration = std::time::Duration::from_millis(250);

/// Clear the durable twin of a push that was just delivered.
///
/// Ordering (shape A): the delete must not run before the write that replaces
/// it, so this re-reads for [`CLEAR_MATCH_WINDOW`] and retires EVERY matching
/// row it sees — the original row at the first attempt, and the deferred
/// INSERT of the delivering route when it lands a moment later. Stopping at
/// the first success would leave exactly that second row behind.
///
/// Match is WRAPPER-BLIND (see [`strip_busy_wrapper`]) so a row written before
/// the #439 normalisation — still carrying the busy-lane framing — is retired
/// rather than left immortal until the age reaper. Content-exact otherwise:
/// any OTHER undelivered push for the same session survives.
///
/// A clear that retires nothing is LOUD (M4): a chokepoint that returns a
/// silent success cannot corroborate its own failure. The two shapes are kept
/// apart in the log — a session with no rows left is benign (another consume
/// site already retired it); a session whose rows exist and none match is the
/// defect signal.
pub(crate) fn clear_on_delivery(session_id: Uuid, msg: &QueuedUserMessage) {
    let Some(repo) = repo() else {
        return;
    };
    // The row carries the push's OWN text (#439), and the in-memory item may
    // carry the busy-lane framing: normalise to the identity `persist` wrote.
    let context_text = durable_context_text(&msg.context_text);
    let display_text = msg.display_text.clone();
    spawn_if_runtime(
        async move {
            let retired = match retire_rows_until(
                &repo,
                session_id,
                &context_text,
                &display_text,
                CLEAR_MATCH_WINDOW,
                CLEAR_MATCH_STEP,
            )
            .await
            {
                Ok(n) => n,
                Err(e) => {
                    tracing::warn!(
                        target: "background_task",
                        "Could not clear delivered push from the durable notify queue for \
                         session {session_id}: next boot may redeliver it (a duplicate, \
                         never a loss): {e:#}"
                    );
                    return;
                }
            };
            if retired > 0 {
                return;
            }
            // Nothing retired: benign if the session has no rows at all
            // (a sibling consume site already took it), a defect if rows are
            // there and this push's key matched none of them.
            match repo.all().await {
                Ok(rows) if !rows.iter().any(|r| r.session_id == session_id) => {
                    tracing::debug!(
                        target: "background_task",
                        "Delivered push for session {session_id} had no durable row (already \
                         retired by a sibling consume site)"
                    );
                }
                Ok(rows) => {
                    let count = rows.iter().filter(|r| r.session_id == session_id).count();
                    tracing::warn!(
                        target: "background_task",
                        "Delivered push for session {session_id} matched NO durable row after \
                         {:?}, yet {count} row(s) are held for that session — the clear key does \
                         not match what was persisted; those rows survive to the next boot \
                         redelivery (a duplicate, never a loss)",
                        CLEAR_MATCH_WINDOW
                    );
                }
                Err(e) => tracing::warn!(
                    target: "background_task",
                    "Delivered push for session {session_id} retired no durable row and the \
                     queue could not be read to say why: {e:#}"
                ),
            }
        },
        "notify_queue clear",
    );
}

/// Retire this push's durable rows, WAITING for the delivering route's write.
///
/// The ordering half of shape A (#439/#366), split out from
/// [`clear_on_delivery`] so the contract is testable against an in-memory pool
/// rather than the process-global one. It keeps reading for the whole `window`
/// and retires every match it sees: the row that was already there, and the
/// deferred INSERT of the delivery that replaced it. A single pass that
/// stopped at the first success would leave exactly that second row behind,
/// which is the row that minted the next boot's duplicate.
pub(crate) async fn retire_rows_until(
    repo: &NotifyQueueRepository,
    session_id: Uuid,
    context_text: &str,
    display_text: &str,
    window: std::time::Duration,
    step: std::time::Duration,
) -> anyhow::Result<usize> {
    let deadline = tokio::time::Instant::now() + window;
    let mut retired = 0usize;
    loop {
        retired += clear_matching_rows(repo, session_id, context_text, display_text).await?;
        if tokio::time::Instant::now() >= deadline {
            return Ok(retired);
        }
        tokio::time::sleep(step).await;
    }
}

/// Retire every row of this session whose identity is this push's own.
///
/// Read-then-delete rather than one exact-content `DELETE`: the match has to
/// be wrapper-blind (a pre-#439 row still carries the framing, and stripping
/// is not expressible in SQL), and a per-row delete keeps the blast radius to
/// the rows that actually match. The table is small by construction — its own
/// 72h reap exists to keep it so.
async fn clear_matching_rows(
    repo: &NotifyQueueRepository,
    session_id: Uuid,
    context_text: &str,
    display_text: &str,
) -> anyhow::Result<usize> {
    let mut retired = 0usize;
    for row in repo.all().await? {
        if row.session_id != session_id || row.display_text != display_text {
            continue;
        }
        if strip_busy_wrapper(&row.context_text) != context_text {
            continue;
        }
        repo.clear(row.id).await?;
        retired += 1;
    }
    Ok(retired)
}
