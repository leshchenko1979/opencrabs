//! Delivery of restart-recovery reports to the session that owns them (#1037).
//!
//! A report about work a previous process was doing must reach the surface
//! that started that work, not whichever surface happened to boot. Two things
//! stand in the way:
//!
//! - Recovery runs during startup, before any channel has called
//!   [`super::session_routes::register_session_route`], so the route map is
//!   empty at the moment the report is produced. Delivering immediately sends
//!   a channel session's report to the local surface, which is the bug #940
//!   fixed for the completion path and the restart path never got.
//! - A channel that never comes up in this run would strand the report
//!   forever if we simply waited for a route.
//!
//! So a report is parked when no route claims its session yet, delivered the
//! moment one does, and flushed to the local surface once the grace period
//! expires. Nothing is dropped on either branch.

use std::sync::Mutex;
use std::time::Duration;

use uuid::Uuid;

use super::types::{MessageEnqueueCallback, PushOrigin, QueuedUserMessage};

/// How long a parked report waits for its channel to register a route before
/// it is delivered locally instead. Long enough for channels to finish
/// connecting, short enough that a report is not lost to a user who is
/// looking at the local surface right now.
pub const ROUTE_GRACE: Duration = Duration::from_secs(30);

/// Reports whose session had no route when they were produced.
static PARKED: Mutex<Vec<(Uuid, QueuedUserMessage)>> = Mutex::new(Vec::new());

/// Sessions known to belong to a channel that has not claimed them yet.
///
/// Startup crash-recovery revives a session straight into a turn, bypassing
/// the ingress handlers where `claim_for_channel` lives, so the route map
/// says nothing about it while it runs. The fallbacks then treat it as
/// local: on a daemon that is a void, and under the TUI it is worse than a
/// void, because the answer is delivered to the wrong surface and looks
/// fine. Recovery knows which channel the session came from, so it records
/// that here and the fallbacks park instead of guessing (#1206).
static AWAITING_CHANNEL: Mutex<Option<std::collections::HashSet<Uuid>>> = Mutex::new(None);

/// Record that `session_id` belongs to a channel which has not claimed it.
///
/// Idempotent. Cleared by [`claim_session`] once the owning channel binds a
/// route, so this never outlives the gap it describes.
pub fn expect_channel_route(session_id: Uuid) {
    match AWAITING_CHANNEL.lock() {
        Ok(mut guard) => {
            guard
                .get_or_insert_with(std::collections::HashSet::new)
                .insert(session_id);
        }
        Err(e) => {
            // Without the mark this session's completions fall back to the
            // local surface, which is the mis-delivery this prevents.
            tracing::error!(
                target: "background_task",
                "Could not mark session {session_id} as channel-owned: {e}"
            );
        }
    }
}

/// Does `session_id` belong to a channel that has not claimed it yet?
///
/// While true, a completion for it must be parked rather than handed to
/// whichever surface happens to be executing.
pub fn awaits_channel_route(session_id: Uuid) -> bool {
    match AWAITING_CHANNEL.lock() {
        Ok(guard) => guard.as_ref().is_some_and(|s| s.contains(&session_id)),
        Err(e) => {
            tracing::error!(
                target: "background_task",
                "Could not read the channel-owned mark for session {session_id}: {e}"
            );
            false
        }
    }
}

/// Forget the channel-owned mark for `session_id`.
fn clear_channel_expectation(session_id: Uuid) {
    match AWAITING_CHANNEL.lock() {
        Ok(mut guard) => {
            if let Some(set) = guard.as_mut() {
                set.remove(&session_id);
            }
        }
        Err(e) => {
            // Only costs a redundant park on a session that now has a real
            // route, which the route itself takes precedence over.
            tracing::warn!(
                target: "background_task",
                "Could not clear the channel-owned mark for session {session_id}: {e}"
            );
        }
    }
}

/// Deliver `msg` to whoever owns `session_id`, parking it if nobody does yet.
///
/// Returns whether it went out immediately. A parked report is not lost: it
/// leaves on the next [`claim_session`] for that session, or on
/// [`flush_parked`] when the grace period ends.
///
/// CHILD REDIRECT (#192). This is the leg the notify queue's redelivery pass
/// offers parked rows through — it does NOT go through
/// `session_routes::deliver_to_session` — so a redirect written only into that
/// function would route new pushes correctly while every already-parked row
/// kept parking forever. That is exactly the measured defect: 5 pushes sat in
/// `notify_queue` for 49h addressed to a `subagent:` session, re-offered on
/// every boot, because a child owns no channel and nothing ever claims one.
/// Both legs now resolve the target through
/// [`super::session_routes::redirect_child_target`], the single place the rule
/// lives.
pub fn deliver_or_park(session_id: Uuid, mut msg: QueuedUserMessage) -> bool {
    // Frame the provenance before the route lookup so the recipient can tell
    // this was addressed to a child, reusing the #19 convention rather than
    // inventing a second one. Done only when a redirect actually happens.
    let original = session_id;
    let (session_id, hops) = super::session_routes::redirect_child_target(session_id);
    if hops > 0 {
        tracing::info!(
            target: "background_task",
            "Redirecting a parked push: its addressee {original} is a spawned child, so it \
             belongs to the lane that spawned it, session {session_id} ({hops} hop(s))"
        );
        msg.context_text = format!(
            "[redirected — originally for session {original}, which is a spawned child \
             session with no surface of its own] {}",
            msg.context_text
        );
    }
    if let Some(route) = super::session_routes::session_route(session_id) {
        route(session_id, msg);
        return true;
    }
    match PARKED.lock() {
        Ok(mut parked) => parked.push((session_id, msg)),
        Err(e) => {
            // The report is about to vanish, which is the exact failure this
            // module exists to prevent, so it is an error rather than a warn.
            tracing::error!(
                target: "background_task",
                "Could not park restart report for session {session_id}, it is lost: {e}"
            );
        }
    }
    false
}

/// Hand a newly routed session everything parked for it.
///
/// Called when a surface registers a route, so a channel that connects after
/// startup still receives what its session missed. Returns how many went out.
pub fn claim_session(session_id: Uuid, route: &MessageEnqueueCallback) -> usize {
    // The gap this mark describes is over: a real route now owns the session.
    clear_channel_expectation(session_id);
    let mine = match PARKED.lock() {
        Ok(mut parked) => {
            let mut mine = Vec::new();
            parked.retain(|(id, msg)| {
                if *id == session_id {
                    mine.push(msg.clone());
                    false
                } else {
                    true
                }
            });
            mine
        }
        Err(e) => {
            tracing::error!(
                target: "background_task",
                "Could not read parked restart reports for session {session_id}: {e}"
            );
            return 0;
        }
    };
    let count = mine.len();
    for msg in &mine {
        route(session_id, msg.clone());
    }
    if count > 0 {
        tracing::info!(
            target: "background_task",
            "Delivered {count} parked restart report(s) to session {session_id}"
        );
        // Delivery happened: any durable copies of these reports are now
        // redundant. Fire-and-forget — a failed clear costs a duplicate
        // after the next restart, never a lost report (#73).
        clear_persisted_tombstones(session_id);
        // notify_queue twin (#111): clear ONLY the rows matching what was
        // just delivered — a blanket clear-for-session here could eat a
        // never-delivered mid-turn row for the same session.
        //
        // Ordering (#439/#366, shape A): these clears run AFTER the routes
        // above, and `clear_on_delivery` now WAITS for the row in its own
        // window — because `route` is fire-and-forget and defers its
        // `persist` into a spawn, the delete would otherwise reach the pool
        // before the INSERT and the row would survive to mint one fresh
        // duplicate at the next boot.
        for msg in &mine {
            super::notify_queue::clear_on_delivery(session_id, msg);
        }
    }
    count
}

/// Deliver everything still parked to `local`, whatever session it belongs to.
///
/// The last resort: the owning channel never came up in this run, and holding
/// the report indefinitely would be the same silent loss as never producing
/// it. Returns how many were flushed.
pub fn flush_parked(local: &MessageEnqueueCallback) -> usize {
    let remaining = match PARKED.lock() {
        Ok(mut parked) => std::mem::take(&mut *parked),
        Err(e) => {
            tracing::error!(
                target: "background_task",
                "Could not flush parked restart reports: {e}"
            );
            return 0;
        }
    };
    let count = remaining.len();
    for (session_id, msg) in remaining {
        local(session_id, msg.clone());
        // Delivered locally: the durable copies are redundant now (#73).
        clear_persisted_tombstones(session_id);
        // notify_queue twin (#111) — content-exact clear of what just went
        // out; a stale row on clear failure is a duplicate, not a loss.
        super::notify_queue::clear_on_delivery(session_id, &msg);
    }
    if count > 0 {
        tracing::info!(
            target: "background_task",
            "No route claimed {count} restart report(s) within the grace period, delivered locally"
        );
    }
    count
}

/// Schedule [`flush_parked`] to run once the grace period is over.
pub fn schedule_flush(local: MessageEnqueueCallback) {
    tokio::spawn(async move {
        tokio::time::sleep(ROUTE_GRACE).await;
        flush_parked(&local);
    });
}

/// How many reports are waiting for a route. Exposed for tests and for a
/// surface that wants to say something is still pending.
pub fn parked_count() -> usize {
    PARKED.lock().map(|p| p.len()).unwrap_or(0)
}

/// The destination for a process that has no local surface of its own (#1206).
///
/// A headless daemon's only surfaces are its channels. It still builds the
/// TUI's enqueue callback and hands it out as the fallback for a session no
/// channel has claimed, so a completion for such a session was pushed into a
/// `TuiEvent` channel that nothing in a daemon ever drains, and the send
/// error was discarded. Nothing resumed, nothing logged.
///
/// Sessions revived by startup crash-recovery are exactly that case: they run
/// a turn without ever passing through an ingress handler, and
/// `claim_for_channel` is only reached from one, so they stay unclaimed until
/// their channel sees the next inbound message.
///
/// Parking keeps them until a channel claims the session, at which point
/// [`claim_session`] flushes them to the surface that actually owns it. This
/// is a fallback destination, never a route: a session a channel HAS claimed
/// still takes the fast path and never reaches here.
pub fn parking_route() -> MessageEnqueueCallback {
    std::sync::Arc::new(|session_id, msg: QueuedUserMessage| {
        // Worth one line each time: a parked message is not lost, but it is
        // also not delivered yet, and that difference is invisible otherwise.
        tracing::warn!(
            target: "background_task",
            "No surface claims session {session_id} and this process has no local one; \
             parking until its channel claims it: {}",
            msg.display_text
        );
        // Durable twin (#111): the in-memory park dies with the process, the
        // row survives it. Best-effort, fire-and-forget.
        super::notify_queue::persist(session_id, &msg);
        deliver_or_park(session_id, msg);
    })
}

#[cfg(test)]
pub(crate) fn clear_parked_for_test() {
    if let Ok(mut parked) = PARKED.lock() {
        parked.clear();
    }
    if let Ok(mut awaiting) = AWAITING_CHANNEL.lock()
        && let Some(set) = awaiting.as_mut()
    {
        set.clear();
    }
}

/// Serialize tests that touch the process-global parked queue or the
/// channel-owned set, and start each from a clean slate.
///
/// The lock lives beside the state it guards rather than in one suite,
/// because more than one suite exercises that state: a second suite with its
/// own lock does not serialize against the first, and the two interleave
/// their parks. Found exactly that way (#1206).
#[cfg(test)]
pub(crate) fn test_guard() -> std::sync::MutexGuard<'static, ()> {
    static TEST_LOCK: Mutex<()> = Mutex::new(());
    let guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    clear_parked_for_test();
    guard
}

/// Account for background tasks that were running when a previous process
/// died, then clear them.
///
/// Every surviving row belonged to a process that no longer exists, so there
/// is no in-memory handle left to wait on. The CHILD is a different question:
/// detached runs are `setsid()`ed and outlive the daemon by design, so each row
/// is reported into its session with whatever the surviving surfaces can
/// actually say about it — a measured interruption where a status file records
/// the run, and an explicitly unknown outcome where nothing does (#763, #913).
///
/// Returns the run ids it accounted for — which is also the index the status
/// FILE leg needs, since the row id and the file id are the same uuid
/// (#848). It is returned rather than re-read by the caller because this
/// function clears each row as it goes, so a later read would find nothing.
pub async fn report_interrupted() -> Vec<Uuid> {
    let Some(repo) = super::background_tasks::task_repo() else {
        return Vec::new();
    };
    let rows = match repo.all().await {
        Ok(rows) => rows,
        Err(e) => {
            tracing::error!(target: "background_task", "Failed to read background tasks: {e:#}");
            return Vec::new();
        }
    };
    if rows.is_empty() {
        return Vec::new();
    }
    let mut reported = Vec::with_capacity(rows.len());
    for row in rows {
        let row_id = row.id;
        tracing::warn!(
            target: "background_task",
            "Background task '{}' for session {} was interrupted by a restart",
            row.label,
            row.session_id
        );
        // By session, never by whoever booted. This path used to take the
        // caller's callback directly, so a channel session's interruption
        // landed on the local surface — the shape #940 fixed for completions
        // and left standing here. Startup runs before channels register, so
        // an unclaimed session parks rather than mis-delivers (#1037).
        deliver_or_park(row.session_id, interrupted_message(&row));
        reported.push(row_id);

        // Clear per row, only after it is accounted for. clear_all() used to
        // run regardless, so a row whose report never got produced was
        // dropped from the table anyway and its session never heard anything.
        if let Err(e) = repo.clear(row_id).await {
            // A surviving row re-reports the same interruption next start,
            // which is noisy but recoverable; the report itself already
            // landed, so this is not fatal.
            tracing::error!(
                target: "background_task",
                "Failed to clear background task '{}' after reporting it: {e:#}",
                row.label
            );
        }
    }
    reported
}

/// What happened to one interrupted boot row, so that clearing it is a
/// decision rather than a blanket wipe (#481).
///
/// Every arm of the boot loop has to account for the row it is holding. Naming
/// the outcome is what lets the log say *why* the row went, and what keeps the
/// `NotDispatched` case — a row nothing could be done with — from looking
/// exactly like a handed-off one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RowOutcome {
    /// The hand-off was attempted and returned: a system push was re-delivered,
    /// or a user turn was resumed. The row has been accounted for.
    HandedOff,
    /// Another row for the same session was already handled this boot, so this
    /// duplicate had no work of its own left to do.
    Superseded,
    /// No hand-off could be attempted: the row's `session_id` is not a UUID, so
    /// there is no session to deliver it to. Reported and LEFT IN PLACE — it is
    /// the only evidence that session was ever interrupted, and erasing a row no
    /// boot can resume would hide the one fact worth keeping.
    NotDispatched,
    /// A sub-agent row whose child was handed to the child-aware revive
    /// (#1150) and the row was cleared.
    ///
    /// Distinct from [`HandedOff`](Self::HandedOff) because the hand-off is to a
    /// DIFFERENT surface: the generic arm resumes a session on the main service,
    /// this one resumes a child on a service rebuilt from its recorded grant.
    /// One counter for both would hide which path a boot actually took.
    RevivedChild,
    /// A sub-agent row whose revive was ATTEMPTED and failed, so the row was
    /// cleared anyway.
    ///
    /// It exists because the failure arm used to report
    /// [`RevivedChild`](Self::RevivedChild), which made a failed revive
    /// indistinguishable from a successful one in the one line a boot leaves
    /// behind — measured on a live boot that logged `outcome="revived_child"`
    /// 400 µs after `could not revive a sub-agent row`. Reading that line alone
    /// was enough to call the feature working when nothing had been revived.
    ///
    /// The row is still cleared, and that is deliberate: the revive reports the
    /// interruption itself before returning (#1150), so the row is accounted
    /// for, and leaving it would replay the same doomed revive on every boot
    /// while keeping the reconcile pass holding the announcement it already
    /// made. Naming the outcome is what keeps "cleared because it worked" and
    /// "cleared because it could not work" apart.
    ReviveFailed,
}

/// The disposition a sub-agent revive's result earns (#1158).
///
/// The boot arm used to spell this mapping inline, and its `Err` arm returned
/// [`RowOutcome::RevivedChild`] — so a revive that had just failed was accounted
/// for as a success. The mapping lives here, in one place, so the arm and the
/// test that pins it cannot disagree: a boot's `outcome=` field is the only
/// statement it makes about what it did, and a wrong word there is
/// indistinguishable from a working feature.
///
/// `Err` earns [`RowOutcome::ReviveFailed`], and the row is still cleared. That
/// is not a contradiction: the revive reports the interruption itself before
/// returning (#1150), so the row is accounted for, and leaving it would replay
/// the same doomed revive on every boot while keeping the reconcile pass
/// holding the announcement it already made.
pub fn revive_outcome(result: Result<(), String>) -> RowOutcome {
    match result {
        Ok(()) => RowOutcome::RevivedChild,
        Err(_) => RowOutcome::ReviveFailed,
    }
}

impl RowOutcome {
    /// The stable spelling used in log lines and asserted by tests.
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::HandedOff => "handed_off",
            Self::Superseded => "superseded",
            Self::NotDispatched => "not_dispatched",
            Self::RevivedChild => "revived_child",
            Self::ReviveFailed => "revive_failed",
        }
    }
}

/// A value with its newlines escaped, for use as a structured log field.
///
/// `id`/`session_id`/`origin` are read straight out of the database, and a
/// `session_id` that does not parse as a UUID is precisely the row this module
/// now has to account for — so the value is not assumed well-formed. An
/// embedded newline would split the record and detach every field after it
/// onto an orphan line.
fn log_field(value: &str) -> String {
    value.replace('\n', "\\n").replace('\r', "\\r")
}

/// Clear ONE interrupted row, once its disposition is known (#481).
///
/// The boot path used to wipe the whole table before it had resumed anything,
/// so a row whose hand-off never produced a report was already gone: the work
/// disappeared with nothing left to resume and nothing said about it. Deleting
/// per row, after the arm has accounted for it, is the discipline the
/// background-task leg already applies ([`report_interrupted`]).
///
/// Takes the repository rather than holding one: the boot loop owns the
/// connection, and recovery must not open a second one.
///
/// Emits exactly ONE line per row, carrying the row's identity and its outcome,
/// so a boot's dispositions are readable afterwards from the log alone.
/// `NotDispatched` is the exception to the deleting: it reports and leaves the
/// row, and says so. No free-form text goes into the fields — the row's
/// `user_message` is the whole agent input and does not belong on this line.
///
/// Returns whether the row was cleared, so a caller can tell a disposal from a
/// report without re-querying the table.
pub async fn dispose_pending_row(
    repo: &crate::db::repository::pending_request::PendingRequestRepository,
    row: &crate::db::repository::pending_request::PendingRequest,
    outcome: RowOutcome,
) -> bool {
    if outcome == RowOutcome::NotDispatched {
        // The never-resumable arm: no hand-off was possible, so the row is the
        // only record that this session was interrupted. Reported, not erased.
        tracing::warn!(
            target: "restart_recovery",
            row_id = %log_field(&row.id),
            session_id = %log_field(&row.session_id),
            origin = %log_field(&row.origin),
            outcome = outcome.as_str(),
            "boot recovery could not dispatch this row — session_id is not a UUID; left in place"
        );
        return false;
    }

    match repo.delete_ids(vec![row.id.clone()]).await {
        Ok(()) => {
            tracing::info!(
                target: "restart_recovery",
                row_id = %log_field(&row.id),
                session_id = %log_field(&row.session_id),
                origin = %log_field(&row.origin),
                outcome = outcome.as_str(),
                "boot recovery accounted for an interrupted row"
            );
            true
        }
        Err(e) => {
            // The row stays for the next boot, which is the safe direction: the
            // hand-off already happened, so re-seeing it is noise, not loss.
            tracing::error!(
                target: "restart_recovery",
                row_id = %log_field(&row.id),
                session_id = %log_field(&row.session_id),
                origin = %log_field(&row.origin),
                outcome = outcome.as_str(),
                error = %e,
                "failed to clear an accounted-for interrupted row — it will be seen again next boot"
            );
            false
        }
    }
}

/// The continuation prompt a boot-resumed `user` turn is framed with (#481).
///
/// One home for the wording: both hand-off arms that resume a pending row frame
/// their wake with it, so the surface contract below cannot drift between them.
/// The boot classifier's `spawn_resumes` uses this const too, but the *bare*
/// const — its wake belongs to the classifier rather than to a pending row, and
/// its signature takes `&'static str`, so a per-session id cannot be threaded
/// through it.
///
/// **The wording is a contract, not copy.** *"Do not mention the restart or any
/// interruption"* must survive: a resumed turn that announces the restart shows
/// the user a restart notice on every swap.
pub(crate) const RESUME_CONTINUATION_BASE: &str = "[System: A restart just occurred while you were processing a request. Read the conversation \
context and continue where you left off naturally. Do not mention the restart or any \
interruption — just pick up seamlessly.]";

/// Frame a boot-resumed `user` turn: the base continuation, then the one fact the
/// agent cannot read off a transcript that looks complete (#481).
///
/// A turn killed mid-flight leaves a transcript whose last entry is frequently a
/// finished tool call, so nothing in it separates *"the work completed"* from
/// *"the process died between the work and the report"*. The appended clause
/// states that ambiguity and puts the check on the side-effecting steps, where
/// repeating one is expensive or destructive.
pub(crate) fn resumed_turn_prompt(session_id: Uuid) -> String {
    format!(
        "{} The previous attempt (session {}) was killed mid-turn and did NOT finish; part of the \
work may already have been completed. Before repeating a side-effecting step — a send, a write, \
an install, a commit — verify from the world whether it already landed.",
        RESUME_CONTINUATION_BASE,
        &session_id.simple().to_string()[..8],
    )
}

/// What survives a restart about one detached run, read from the surfaces that
/// actually recorded it (#913).
///
/// The DB row this report is built from carries `id, session_id, label,
/// command, started_at` — no pid, no capture path, no exit code — so the row
/// alone cannot say what happened to the run. The status FILE written at spawn
/// (`tmp/detached/<id>.json`) does: it carries `pid` and both capture paths,
/// and its `finish.code` once the child was reaped. That file exists precisely
/// so a reader can tell live from dead across a restart, and this is the reader.
struct RunEvidence {
    /// The spawned shell's pid, when a surface recorded one.
    pid: Option<u32>,
    /// Absolute path of the run's captured stdout, when one is recorded.
    output_out: Option<String>,
    /// Absolute path of the run's captured stderr, when one is recorded.
    output_err: Option<String>,
    /// The exit code the child was reaped with, when it finished before the
    /// restart — an exit status measured, not inferred.
    exit_code: Option<i32>,
    /// Why the run ended, from the status file's finish block (#1173).
    ///
    /// This is the field that lets boot say what actually happened instead of
    /// inferring it from a dead pid. A daemon stop now takes its detached runs
    /// down itself and stamps `Signalled { origin: Restart }` on the way out,
    /// so the next boot can name the restart as the cause rather than leaving
    /// the reader to guess between a crash, an OOM kill and an operator's
    /// `kill`. `None` is every record written before this field was read, and
    /// every record whose writer did not know.
    cause: Option<crate::brain::agent::service::work_status::RunCause>,
}

impl RunEvidence {
    /// Gather what the restart left behind for one run: the status file first,
    /// then the captures, which are deterministic from the run id alone.
    fn for_row(row: &crate::db::BackgroundTaskRow) -> Self {
        use super::work_status::{WorkStatus, command_output_path};

        let id = row.id.to_string();
        let status = WorkStatus::read(&id);
        let recorded = |p: Option<String>| p.filter(|p| !p.is_empty());
        // A derived path is evidence only when the file is really there: a
        // path that 404s cannot describe the run, and a fabricated one is
        // indistinguishable from a run whose captures were swept.
        let existing = |stderr: bool| {
            let path = command_output_path(&id, stderr);
            if path.exists() {
                Some(path.to_string_lossy().into_owned())
            } else {
                None
            }
        };

        Self {
            pid: status.as_ref().and_then(|s| s.pid),
            output_out: recorded(status.as_ref().and_then(|s| s.output_out.clone()))
                .or_else(|| existing(false)),
            output_err: recorded(status.as_ref().and_then(|s| s.output_err.clone()))
                .or_else(|| existing(true)),
            exit_code: status
                .as_ref()
                .and_then(|s| s.finish.as_ref())
                .and_then(|f| f.code),
            // #1173: the finish block's cause is what tells a restart kill from
            // an ordinary death. Read here rather than inferred later, so the
            // report and the file cannot disagree.
            cause: status
                .as_ref()
                .and_then(|s| s.finish.as_ref())
                .and_then(|f| f.cause),
        }
    }

    /// Whether anything here can describe the run at all.
    ///
    /// `false` means no pid, no exit code and no capture: nothing measured
    /// what became of the run, so the report must not claim it was killed or
    /// that it produced no result. A detached run is `setsid()`ed and outlives
    /// the daemon by design, so "the row survived a restart" says nothing
    /// about the child — a report built on it would be a claim of absence that
    /// the row cannot support (#913).
    fn is_empty(&self) -> bool {
        self.pid.is_none()
            && self.exit_code.is_none()
            && self.cause.is_none()
            && self.output_out.is_none()
            && self.output_err.is_none()
    }

    /// The capture that actually holds bytes, stdout first, as `(path, bytes)`.
    ///
    /// The one filesystem read this report makes, and it is a `stat` on the
    /// run's OWN capture — the artifact whose contents the report is about, not
    /// a guess about the process. A path is not a result: a recorded capture
    /// that is empty and one that already holds the deploy's output are the
    /// same `Option<String>` until somebody looks (#936).
    fn captured_output(&self) -> Option<(&str, u64)> {
        let candidates = [self.output_out.as_deref(), self.output_err.as_deref()];
        candidates.into_iter().flatten().find_map(|path| {
            let bytes = std::fs::metadata(path).ok()?.len();
            (bytes > 0).then_some((path, bytes))
        })
    }

    /// A recorded capture that exists and is measurably empty — a zero-byte
    /// file, which is the only shape in which "no result" is an observation.
    fn empty_capture(&self) -> Option<&str> {
        let candidates = [self.output_out.as_deref(), self.output_err.as_deref()];
        candidates
            .into_iter()
            .flatten()
            .find(|path| std::fs::metadata(*path).is_ok_and(|m| m.len() == 0))
    }

    /// What the run left in its capture, phrased as a clause the report states.
    ///
    /// `produced no result` survives only where the absence was MEASURED — a
    /// zero-byte capture. Where a capture holds bytes the report names the
    /// count and the path, because the bytes are the result and a reader told
    /// "no result" throws them away. Where no capture was recorded at all it
    /// says it does not know: an absent file is not an absent result, since a
    /// detached run writes its own captures and may still be writing them
    /// (#936).
    ///
    /// No WHEN is stated: the count is what the file holds at report time, and
    /// a detached run outlives the restart, so bytes present now may have been
    /// written after it. "produced N bytes before the restart" would be one
    /// more claim this path did not take (#936).
    fn result_clause(&self) -> String {
        if let Some((path, bytes)) = self.captured_output() {
            return format!("its capture at {path} holds {bytes} bytes; read them there");
        }
        match self.empty_capture() {
            Some(path) => format!("produced no result — its capture at {path} is empty"),
            None => {
                "no capture was recorded, so whether it produced output is not known".to_string()
            }
        }
    }
}

/// The subjects a shell command names, read from its text alone (#936).
///
/// A boot row records the pid of the *spawned shell* — the watcher — not of
/// whatever that shell was watching. Row `d594a148` ran `while kill -0
/// 2349610; do sleep 30; done` and carried `pid: 2366240`; 2349610 was the
/// chain that mattered, and no column in the row answered the only question a
/// lane had. It re-derived the answer by hand four times, then started a
/// second chain because it could not rule the first one out.
///
/// This names what the command references and stops there. A liveness probe
/// would answer "alive at the moment of writing" — and the lane reads the
/// report hours later, when that answer is a new fact rather than this one. So
/// the report states what was not checked and leaves the check to the reader.
///
/// **Pure string scan.** No `/proc`, no `ps`, no `systemctl`, no subprocess:
/// this runs on the boot path, where a probe would block a restart on the very
/// processes it is reporting about.
pub(crate) fn referenced_subjects(command: &str) -> Vec<String> {
    // Shell punctuation is stripped from the ends of each word so `2349610;`,
    // `"$pid"` and `$(pgrep -f foo)` yield their operands. Nothing is
    // expanded: a variable cannot be resolved without the shell.
    let words: Vec<String> = command
        .split_whitespace()
        .map(|w| {
            w.trim_matches(|c: char| {
                matches!(
                    c,
                    '\'' | '"' | '`' | '(' | ')' | ';' | '|' | '&' | '$' | '{' | '}' | '<' | '>'
                )
            })
            .to_string()
        })
        .filter(|w| !w.is_empty())
        .collect();

    let mut subjects: Vec<String> = Vec::new();
    let mut i = 0;
    while i < words.len() {
        match words[i].as_str() {
            // `kill -0 <pid>`: signal 0 IS a liveness check, so its operands
            // are exactly the pids a reader will want to re-check.
            "kill" => {
                let mut j = i + 1;
                let mut zero = false;
                while j < words.len() {
                    match words[j].as_str() {
                        "-0" | "-s0" | "--signal=0" => {
                            zero = true;
                            j += 1;
                        }
                        "-s" => {
                            if words.get(j + 1).is_some_and(|s| s.as_str() == "0") {
                                zero = true;
                                j += 2;
                            } else {
                                break;
                            }
                        }
                        w if w.starts_with('-') => j += 1,
                        _ => break,
                    }
                }
                if zero {
                    while j < words.len() && is_pid(&words[j]) {
                        note_subject(&mut subjects, format!("pid {}", words[j]));
                        j += 1;
                    }
                }
                i = j;
            }
            // `ps -p <pid>`, `ps -p<pid>` and `ps --pid=<pid>`.
            "ps" => {
                let mut j = i + 1;
                while j < words.len() {
                    let w = words[j].as_str();
                    if w == "-p" || w == "--pid" {
                        j += 1;
                        while j < words.len() && is_pid(&words[j]) {
                            note_subject(&mut subjects, format!("pid {}", words[j]));
                            j += 1;
                        }
                        continue;
                    }
                    if let Some(pid) = w.strip_prefix("--pid=")
                        && is_pid(pid)
                    {
                        note_subject(&mut subjects, format!("pid {pid}"));
                    } else if let Some(pid) = w.strip_prefix("-p")
                        && is_pid(pid)
                    {
                        note_subject(&mut subjects, format!("pid {pid}"));
                    } else if !w.starts_with('-') {
                        // A bare operand is a process name, not a `-p` subject.
                        break;
                    }
                    j += 1;
                }
                i = j;
            }
            // `pgrep ... <pattern>`: the pattern is the subject.
            "pgrep" => {
                let mut j = i + 1;
                while j < words.len() {
                    let w = words[j].as_str();
                    if w.starts_with('-') {
                        j += if PGREP_VALUE_FLAGS.contains(&w) { 2 } else { 1 };
                        continue;
                    }
                    note_subject(&mut subjects, format!("pattern {w}"));
                    break;
                }
                i = j;
            }
            w => {
                // `systemd-run ... --unit=<name>`, wherever it appears.
                if let Some(name) = w.strip_prefix("--unit=")
                    && !name.is_empty()
                {
                    note_subject(&mut subjects, format!("unit {name}"));
                } else if w == "--unit"
                    && let Some(name) = words.get(i + 1)
                {
                    note_subject(&mut subjects, format!("unit {name}"));
                }
                i += 1;
            }
        }
    }
    subjects
}

/// `pgrep` flags that consume the following word, so it is not the pattern.
const PGREP_VALUE_FLAGS: [&str; 8] = ["-u", "-U", "-g", "-G", "-P", "-t", "-d", "-F"];

/// Record `subject` once, in the order the command names it.
fn note_subject(subjects: &mut Vec<String>, subject: String) {
    if !subjects.contains(&subject) {
        subjects.push(subject);
    }
}

/// Whether `word` is a bare process id. A shell variable (`$PID`) is not:
/// resolving it would need the shell this scan deliberately does not run.
fn is_pid(word: &str) -> bool {
    !word.is_empty() && word.chars().all(|c| c.is_ascii_digit())
}

/// The pids among `subjects`, in the order they were named.
fn referenced_pids(subjects: &[String]) -> Vec<u32> {
    subjects
        .iter()
        .filter_map(|s| s.strip_prefix("pid ").and_then(|p| p.parse().ok()))
        .collect()
}

/// What the agent is told about a command a restart interrupted. Deliberately
/// states what is known and hands the decision back, rather than re-running
/// something expensive on the agent's behalf.
///
/// With evidence on disk this keeps the long-standing interruption report.
/// Without any — the row is all the restart left — it reports the outcome as
/// UNKNOWN and names what to check, because "was killed and produced no
/// result" is a measurement this path never took (#913).
///
/// What it will NOT say is that the work died. The recorded pid belongs to the
/// spawned shell, which is a watcher whenever the command itself watches a
/// process (`while kill -0 …`) or waits on a unit, and those outlive the row:
/// one lane was told "killed" about a `systemd-run --wait` gate that was still
/// active 55.7 minutes later and exited rc=1 106 minutes after the row buried
/// it, and another started a SECOND ship chain because it could not rule out
/// that the first was running (#936). So the report names the subjects the
/// command references, says their liveness was not checked, and states what
/// the capture measured — and claims nothing else.
pub(crate) fn interrupted_message(row: &crate::db::BackgroundTaskRow) -> QueuedUserMessage {
    let evidence = RunEvidence::for_row(row);
    if evidence.is_empty() {
        return unknown_outcome_message(row);
    }
    // #1173: when the shutdown kill recorded a restart signal, the cause is
    // KNOWN and the report says so in its first sentence. Everything below —
    // the referenced subjects, the watcher caveat, the capture clause — is the
    // "we cannot tell" wording for a run nothing observed the end of, and
    // printing it beside a recorded cause would bury the one fact the reader
    // needs under four paragraphs about uncertainty.
    if let Some(message) = restart_kill_message(row, &evidence) {
        return message;
    }
    let subjects = referenced_subjects(&row.command);
    let mut context_text = format!(
        "[BACKGROUND TASK INTERRUPTED] `{}` was in flight when OpenCrabs restarted. The command \
         was:\n\n```\n{}\n```",
        row.label, row.command
    );
    if !subjects.is_empty() {
        context_text.push_str(&format!(
            "\n\ncommand references: {} — liveness not checked",
            subjects.join(" · ")
        ));
    }
    if let Some(pid) = evidence.pid {
        let referenced = referenced_pids(&subjects);
        // The row's pid is the spawned shell's. Where the command names other
        // pids, that shell was watching them — and a reader who mistakes one
        // for the other acts on the wrong process (#936).
        if !referenced.is_empty() && !referenced.contains(&pid) {
            context_text.push_str(&format!("\n\nrow pid {pid} is the watcher, not the work"));
        }
    }
    context_text.push_str("\n\n");
    context_text.push_str(&evidence.result_clause());
    context_text.push_str(
        "\n\nNothing here says whether the work finished, and nothing above was checked for \
         liveness: the subjects named are what the command was watching or waiting on, and that \
         check is yours to make. Decide whether to run it again based on what you were doing; do \
         not assume it passed or failed, and do not re-run something that is still live.",
    );
    QueuedUserMessage {
        context_text,
        display_text: format!("⚠️ Background task interrupted by restart: {}", row.label),
        origin: PushOrigin::RecoveryNotice,
        bg_meta: None,
        history_text: None,
    }
}

/// The report for a run the shutdown kill took down on the way out (#1173).
///
/// `None` means the record does not say a restart signalled this run, and the
/// caller falls through to the liveness wording it has always used.
///
/// This is the arm #966 left open. `SignalOrigin::Restart` was an enum variant
/// with no write site, because a restart killed the writer along with the
/// group: nothing in-process survived to stamp it, and boot could say only that
/// the run was in flight. Now the drain writes the record before the process
/// exits, so boot reads a measured cause instead of inferring one — and the
/// message can name the signal and the output path instead of asking the reader
/// to go and check whether the work is still alive.
fn restart_kill_message(
    row: &crate::db::BackgroundTaskRow,
    evidence: &RunEvidence,
) -> Option<QueuedUserMessage> {
    use crate::brain::agent::service::work_status::{GroupState, RunCause, SignalOrigin};

    let RunCause::Signalled {
        signal,
        origin: SignalOrigin::Restart,
        group,
    } = evidence.cause?
    else {
        return None;
    };

    let output = evidence
        .output_out
        .as_deref()
        .or(evidence.output_err.as_deref())
        .unwrap_or("(no capture path was recorded)");
    // The signal name comes from the record's own number, so the text cannot
    // disagree with the file. `SIGTERM` is the normal case; `SIGKILL` means the
    // run ignored the request and was escalated.
    let name = match signal {
        15 => "SIGTERM",
        9 => "SIGKILL",
        _ => "a signal",
    };

    // The group probe is the difference between "we stopped it" and "we tried
    // and it may still be running" (#977). Saying the first when the second is
    // true is the lie this whole file exists to avoid.
    let (opening, alive_note) = match group {
        GroupState::Survived { pgid, procs } => {
            let members = match procs {
                Some(n) => format!("{n} process(es)"),
                None => "at least one process".to_string(),
            };
            (
                format!(
                    "was stopped by the daemon restart ({name}), but its process group {pgid} \
                     still held {members} when the daemon probed it"
                ),
                "\n\nSomething in that group outlived the kill. Check it before assuming the work \
                 ended — `ps -g <pgid>` or the stop command the run notice named.",
            )
        }
        GroupState::Exited | GroupState::Unknown => {
            (format!("was stopped by the daemon restart ({name})"), "")
        }
    };

    let context_text = format!(
        "[BACKGROUND TASK STOPPED BY RESTART] `{}` {opening}, output at {output}. The command \
         was:\n\n```\n{}\n```{alive_note}\n\nThis cause was RECORDED by the shutdown path, not \
         inferred: the run was still in this daemon's roster when it stopped, so the daemon \
         signalled it and wrote this terminal record before exiting. Its exit code {} encodes \
         that signal.",
        row.label,
        row.command,
        128 + signal
    );
    Some(QueuedUserMessage {
        context_text,
        display_text: format!(
            "⚠️ Background task stopped by the daemon restart ({name}): {}",
            row.label
        ),
        origin: PushOrigin::RecoveryNotice,
        bg_meta: None,
        history_text: None,
    })
}

/// The report for a run the restart left no evidence about (#913).
///
/// Detached runs are `setsid()`ed, so they survive the daemon's death and keep
/// writing their captures; the old wording asserted a kill and an empty result
/// that nothing had checked. Acting on it has already cost real work: a lane
/// was told "killed, no result" while `ps -p` showed the process alive and the
/// deploy it ran had already advanced. The honest report is the one that says
/// it does not know, names what is missing, and points at the checks that can
/// answer.
fn unknown_outcome_message(row: &crate::db::BackgroundTaskRow) -> QueuedUserMessage {
    let mut context_text = format!(
        "[BACKGROUND TASK OUTCOME UNKNOWN] `{}` was in flight when OpenCrabs restarted, and no \
         pid, no exit code and no captured output were recorded for it — so whether it is still \
         running, already finished, or died with the old process is NOT KNOWN. It was not \
         observed to be killed, and it did not necessarily produce nothing. The command \
         was:\n\n```\n{}\n```\n\nIt ran detached (`setsid`), which means it can outlive the \
         daemon and keep writing its output. Before you re-run it, check what the world \
         says:\n- `ps -p <pid>` / `pgrep -af` for the command above, to see whether it is still \
         alive;\n- `task_output` for this run, if the harness still lists it;\n- the effect the \
         command would have (a file, a deployed sha, a sent message), to see whether it already \
         landed.\n\nRe-running a run that is still live or already finished can duplicate a \
         side-effecting step.",
        row.label, row.command
    );
    // The row recorded nothing, so the command TEXT is the only place the
    // subjects can come from — and they are what the checks above need to be
    // pointed at (#936).
    let subjects = referenced_subjects(&row.command);
    if !subjects.is_empty() {
        context_text.push_str(&format!(
            "\n\ncommand references: {} — liveness not checked",
            subjects.join(" · ")
        ));
    }
    QueuedUserMessage {
        context_text,
        display_text: format!(
            "⚠️ Background task outcome unknown after restart: {}",
            row.label
        ),
        origin: PushOrigin::RecoveryNotice,
        bg_meta: None,
        history_text: None,
    }
}

/// Account for everything a previous process was doing, and arrange for the
/// reports to reach the right sessions.
///
/// Run once per process start by every surface: the TUI, the daemon, and the
/// headless commands. It used to live only in the TUI's startup, so a daemon
/// start left interrupted work unreported and its rows in the table until
/// somebody happened to open the TUI, at which point work from an arbitrarily
/// old process was announced as if it had just died.
///
/// `local` is the surface doing the booting, used only as the last-resort
/// destination once the grace period expires. `None` when the process has no
/// local surface at all (a headless daemon, whose only surfaces are its
/// channels): there is nothing to flush TO, so parked reports keep waiting
/// for a channel to claim their session instead of being handed to a
/// destination that would discard them (#1206).
///
/// # Which sessions wake, and why (#1150)
///
/// Five mechanisms answer that question here, and they answer **different**
/// questions. The body explains each leg as it runs; this is the map, because
/// a reader arriving at "how does boot know what to resume?" finds five
/// unrelated-looking blocks and no statement of what each one covers.
///
/// | Mechanism | Survives a kill as | Answers | Replays a turn? |
/// |---|---|---|---|
/// | `pending_requests` row | a row per in-flight turn | "was a turn literally mid-loop?" | **yes** |
/// | Boot classifier | `turn_open_at` + last sender + active goal/plan | "was it between turns with work owed?" | yes, via its own arm |
/// | Durable await record | `await_kind`/`await_ref`/`await_at` on the binding | "was it parked on something slower than the window?" | no — re-parks |
/// | `background_tasks` row | a row per detached command | "was a shell command running?" | **no** — reported only |
/// | Notify queue + tombstones | a parked push | "was a report produced but never claimed?" | no — re-delivers |
///
/// The first two are the only ones that re-run anything, and the difference
/// between them is the reason both exist: the journal catches a turn killed
/// *inside* the tool loop, while the classifier catches a session killed
/// *between* turns with an open goal or plan (#1224, #1227). A turn that
/// finished writing its reply is invisible to the journal and visible to the
/// classifier; a turn mid-tool-call is the reverse.
///
/// Nothing here is resumed blindly, because the restart records no result and
/// a resumed turn cannot be told apart from one that already did its work.
/// That is why a detached command is reported and never re-run — a shell
/// command is not replayable — and why the notify queue's job is delivery,
/// not execution.
///
/// ## Sub-agents are not a sixth mechanism
///
/// A child's turn is journalled like any other, so it is woken by the first
/// mechanism. What it lacks is a wake source of its own: the classifier walks
/// **telegram session bindings** (`recent_for_channel`), and a child on a
/// headless or TUI session has no binding, so it is invisible there. That is
/// not a gap to close by adding a mechanism — the journal already reaches the
/// child. What was wrong was what happened when it arrived: the row carried
/// `PendingOrigin::User`, so boot could not tell a child from a user turn and
/// resumed it on the main service, where the child's `read_only`,
/// `allow_nested` and private worktree do not exist (#1150, and #852's class
/// of defect reached by a route #852 never covered). The fix is an origin the
/// boot loop can branch on, and a child-aware arm that rebuilds the service
/// from the grant recorded at spawn.
pub async fn recover(local: Option<MessageEnqueueCallback>) -> usize {
    // Migrate pre-#26 sub-agent status files into the unified detached dir
    // before reconciliation, so sub-agents in flight across upgrades are preserved (#1038, #192).
    let legacy = super::work_status::legacy_dir();
    let migrated = super::work_status::migrate_legacy_dir(&legacy);
    if migrated > 0 {
        tracing::info!(
            target: "background_task",
            count = migrated,
            from = %legacy.display(),
            "Migrated legacy subagent status files to unified detached directory"
        );
    }

    // Sub-agents first: they die with the process but their status files do
    // not, so every file still mid-flight is an agent that no longer exists.
    //
    // DETACHED (#858). The pass walks the whole status directory — 30k files on
    // a long-lived host — and boot used to sit on it before the A2A listener
    // could bind, which left the listener dead for the whole window. It now runs
    // on the blocking pool and the reports it produces are delivered from the
    // same task: `deliver_or_park` parks and `persist_tombstone` makes the report
    // durable, which already covers a route that is not ready yet — exactly the
    // state boot is in. A panic inside the pass arrives as a `JoinError` and is
    // logged; boot never aborts on it.
    //
    // The count of sub-agent reports is therefore no longer part of this
    // function's return value: nothing downstream waits for it (the caller logs
    // it), so the task logs its own.
    let _reconcile = tokio::spawn(async move {
        let orphans = match tokio::task::spawn_blocking(
            crate::brain::tools::subagent::reconcile_orphaned_agents,
        )
        .await
        {
            Ok(orphans) => orphans,
            Err(e) => {
                tracing::error!(
                    target: "subagent",
                    "Status reconcile did not complete, so restart-killed sub-agents keep \
                     reading as live until the next boot: {e}"
                );
                return;
            }
        };

        let mut reported = 0usize;
        let mut held = 0usize;
        for mut orphan in orphans {
            // #1150: one killed child must produce ONE notification, and it
            // must describe what actually happened. Two legs act on this
            // orphan — this pass, which announces it, and the resume path,
            // which revives it and delivers the real outcome. They run
            // concurrently (this task is spawned, the resume walk runs after
            // `recover` returns), so which one fires first is the scheduler's
            // choice, not a design.
            //
            // The durable table settles it: a surviving `subagent` row means
            // that leg WILL act, so announcing here would give the parent a
            // false alarm followed by a correction. Hold, and let the revive
            // speak — it emits the real outcome on success and the
            // interrupted report on failure, which is the only place that
            // knows which of the two it is.
            //
            // This is a hold, not a drop, and it is bounded: the row is
            // purged after 24 h of inactivity by `get_interrupted`, and the
            // next boot's pass then finds no row and announces normally.
            if has_pending_subagent_row(&orphan.session_id).await {
                held += 1;
                tracing::info!(
                    target: "subagent",
                    "Sub-agent '{}' ({}) has a journalled turn, so its revive owns the report; \
                     not announcing it here",
                    orphan.label,
                    orphan.id
                );
                continue;
            }
            // One report path for both legs (#1150), so a parent cannot get
            // two differently-worded accounts of one death.
            if interrupted_report_target(&orphan).is_some() {
                report_interrupted_subagent(&orphan).await;
                reported += 1;
            } else {
                // Still finalize the file so it cannot zombie.
                orphan.mark_interrupted().ok();
            }
        }
        if reported > 0 || held > 0 {
            tracing::info!(
                target: "background_task",
                "Reported {reported} interrupted sub-agent(s) from a previous run, {held} held \
                 for the revive path to report, {} waiting for a session route",
                parked_count()
            );
        }
    });

    let mut reported = redeliver_persisted_tombstones().await;

    // Then detached commands, which keep their own table. The ids it returns
    // are the index the file leg below works from — handed over here because
    // `report_interrupted` clears each row as it accounts for it, so nothing
    // could re-read them afterwards.
    let interrupted_commands = report_interrupted().await;
    reported += interrupted_commands.len();
    // Their STATUS FILES are a separate surface: `report_interrupted` accounts
    // for the DB row but never rewrites the file, so a restart-killed command
    // left a forever-`Running` file that every reader saw as live work (#111
    // follow-up, Part D). Naming the files from the row ids keeps this leg off
    // the whole status dir, which is ~25k files on a long-lived host (#848).
    // No notice here — the row path already notified; this only makes the file
    // agree with reality.
    let interrupted_ids: Vec<String> = interrupted_commands
        .iter()
        .map(|id| id.to_string())
        .collect();
    let finalized = super::work_status::WorkStatus::reconcile_stale_commands(&interrupted_ids);
    if finalized > 0 {
        tracing::info!(
            target: "background_task",
            "Boot status reconcile: finalized={finalized} stale command status file(s)"
        );
    }

    // Seed the child→parent redirect map from the DATABASE before the notify
    // queue is drained (#192). The stale rows that motivate this fix were
    // written by a previous process, so nothing in memory knows those children
    // are children — without this seed the pass below re-parks every one of
    // them and the fix changes nothing. Deliberately before `redeliver_persisted`
    // and best-effort: a failed seed degrades to today's behaviour (park),
    // never to a lost or misrouted push.
    if let Some(pool) = crate::db::global_pool() {
        super::session_routes::seed_child_parents(pool).await;
    }

    // Finally the durable notify queue (#111): pushes parked in memory by a
    // process that died before their session claimed them. Re-offered AFTER
    // the crash-recovery reports so the death announcements go first.
    let report = super::notify_queue::redeliver_persisted().await;
    if report.delivered > 0 || report.parked > 0 {
        tracing::info!(
            target: "background_task",
            "Boot notify queue: delivered={} parked={}",
            report.delivered,
            report.parked
        );
    }

    // ...and keep doing it (#931). The pass above is the only thing that
    // enforces `MAX_ROW_AGE_SECS`, and it used to run exactly once per
    // process, so a daemon that stayed up for days reaped nothing: measured
    // live, rows 6.78h past the 72h ceiling on a host up 11.59h.
    //
    // The tick runs the WHOLE pass, never the bare age reap on its own. The
    // reap is correct only as the pass's tail, where every row it sees has
    // just been offered and re-parked; on a timer it would delete pushes for
    // perfectly live sessions after any long downtime — the one outcome this
    // module forbids. `run_periodic_pass` carries the single-flight guard so a
    // slow pass cannot overlap the next tick.
    let _periodic_notify_reap = tokio::spawn(async move {
        loop {
            // One full interval before the first tick: `recover` ran a pass
            // microseconds ago, so an immediate one would only repeat it.
            tokio::time::sleep(std::time::Duration::from_secs(
                super::notify_queue::NOTIFY_REAP_INTERVAL_SECS,
            ))
            .await;
            super::notify_queue::run_periodic_pass().await;
        }
    });

    if reported > 0 {
        tracing::info!(
            target: "background_task",
            "Recovered {reported} interrupted item(s) from a previous run, {} waiting for a \
             session route",
            parked_count()
        );
    }
    match local {
        Some(local) => schedule_flush(local),
        None => tracing::info!(
            target: "background_task",
            "No local surface to flush to; parked reports wait for a channel to claim their \
             session"
        ),
    }
    reported
}

/// The tombstone repository, when a pool exists.
///
/// Resolved per call through the global pool, same as the background-task
/// repo: recovery runs before sessions exist, so nothing threads a pool
/// here. `None` before the DB is initialized (early startup, tests), which
/// simply means durable parking is skipped and the report rides the
/// in-memory queue alone.
/// Announce ONE interrupted sub-agent to the session that spawned it.
///
/// The single reporting path for a child killed by a restart, so the two legs
/// that can own the announcement — the reconciliation pass and the revive's
/// failure branch — cannot word it differently or double it (#1150). They are
/// mutually exclusive by construction: the pass holds whenever a revive is
/// owed, and the revive reports only when it could not run.
///
/// Delivered to a live route when one exists, otherwise parked AND persisted,
/// the same discipline as the rest of this module: the failure direction is a
/// duplicate report, never a lost one.
pub(crate) async fn report_interrupted_subagent(status: &super::work_status::WorkStatus) {
    let Some(session_id) = interrupted_report_target(status) else {
        tracing::error!(
            target: "background_task",
            "Sub-agent '{}' has an unparseable parent session '{}', its interruption cannot be \
             reported",
            status.label,
            status.parent_session_id.as_deref().unwrap_or(&status.session_id),
        );
        return;
    };
    let msg = subagent_interrupted_message(status);
    if deliver_or_park(session_id, msg.clone()) {
        return;
    }
    // Parked in memory only — persist it so the restart that killed the agent
    // cannot also kill its report (#73).
    persist_tombstone(session_id, &msg).await;
}

/// Does this session still have a journalled `subagent` turn?
///
/// The durable predicate behind #1150's one-notification rule. Reads the same
/// table the resume path disposes of, so "a revive is owed" and "the revive
/// ran" cannot disagree about whether the child was accounted for.
///
/// `false` on any failure, deliberately: an unreadable table means the revive
/// leg is the one that will speak, and a spurious `true` would silence a
/// report that nothing else was going to send.
async fn has_pending_subagent_row(session_id: &str) -> bool {
    let Some(pool) = crate::db::global_pool() else {
        return false;
    };
    match crate::db::PendingRequestRepository::new(pool.clone())
        .has_origin(
            session_id,
            crate::brain::agent::service::PendingOrigin::SubAgent.as_db_str(),
        )
        .await
    {
        Ok(found) => found,
        Err(e) => {
            tracing::warn!(
                target: "background_task",
                "Could not tell whether session {session_id} has a journalled sub-agent turn, \
                 so its interruption is announced here: {e}"
            );
            false
        }
    }
}

fn tombstone_repo() -> Option<crate::db::PendingTombstoneRepository> {
    crate::db::global_pool().map(|p| crate::db::PendingTombstoneRepository::new(p.clone()))
}

/// Persist an undelivered tombstone report so no restart can lose it (#73).
///
/// Best-effort by design: a failure here is logged loudly but never blocks
/// startup, because a report that only lives in memory still beats a report
/// that panics the boot. The row is cleared the moment the report actually
/// reaches a surface (see [`clear_persisted_tombstones`]).
///
/// Carries the durable record, not only the tag (#1024). This store is NOT a
/// redundant copy of `notify_queue`: both callers below reach
/// [`deliver_or_park`] directly and never [`parking_route`], which is the only
/// writer of a `notify_queue` row. So on this path the tombstone is the ONLY
/// durable copy of the report, and without the column a restart would rebuild
/// it from the 34-char display tag — the exact loss #1024 exists to fix, one
/// layer down.
pub(crate) async fn persist_tombstone(session_id: Uuid, msg: &QueuedUserMessage) {
    let Some(repo) = tombstone_repo() else {
        return;
    };
    record_tombstone_row(&repo, session_id, msg).await;
}

/// The durable write itself, against a repo the caller already holds (#1141).
///
/// Split out so the shutdown path can report an honest `bool` and so a test can
/// drive the exact same SQL against an in-memory pool — `tombstone_repo()`
/// resolves the process-wide `global_pool()` `OnceLock`, which only a real
/// file-backed `Database::connect` sets.
///
/// Returns whether the row was written. A failure is logged loudly and is never
/// fatal: a report that only lives in memory still beats a report that panics
/// the boot.
pub(crate) async fn record_tombstone_row(
    repo: &crate::db::PendingTombstoneRepository,
    session_id: Uuid,
    msg: &QueuedUserMessage,
) -> bool {
    match repo
        .record(
            Uuid::new_v4(),
            session_id,
            &msg.context_text,
            &msg.display_text,
            msg.history_text.as_deref(),
        )
        .await
    {
        Ok(()) => true,
        Err(e) => {
            tracing::error!(
                target: "background_task",
                "Could not persist sub-agent tombstone for session {session_id}: it rides the \
                 in-memory queue alone and the next restart will lose it: {e:#}"
            );
            false
        }
    }
}

/// The durable row id for a shutdown-interruption report about `agent_id`
/// (#1141).
///
/// Derived from the child rather than random, because two writers can produce
/// the same report and must land on the SAME row: the child's own exit block
/// and the shutdown drain both queue, and they race at exactly the moment the
/// drain's bounded wait expires. A random id would give the parent two notices
/// for one dead child; a derived one makes the second write a no-op.
///
/// Agent ids are 8 lowercase hex characters (`SubAgentManager::generate_id`),
/// which is 4 bytes — so the first four bytes of the row id carry the child and
/// the remaining twelve carry a fixed marker that cannot collide with a random
/// v4 uuid (its version nibble would be `4`, this one is `e`). An id that does
/// not parse as 8 hex characters cannot come from a real agent, and falls back
/// to a random uuid: a report is worth more than its de-duplication.
pub(crate) fn shutdown_report_row_id(agent_id: &str) -> Uuid {
    const MARKER: [u8; 12] = [
        0xe1, 0x14, 0x1e, 0xee, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01,
    ];
    let bytes = agent_id.as_bytes();
    if bytes.len() != 8 {
        return Uuid::new_v4();
    }
    let mut head = [0u8; 4];
    for (i, pair) in bytes.chunks(2).enumerate() {
        let hex = std::str::from_utf8(pair).ok();
        let Some(byte) = hex.and_then(|h| u8::from_str_radix(h, 16).ok()) else {
            return Uuid::new_v4();
        };
        head[i] = byte;
    }
    let mut raw = [0u8; 16];
    raw[..4].copy_from_slice(&head);
    raw[4..].copy_from_slice(&MARKER);
    Uuid::from_bytes(raw)
}

/// Queue the report for a child the SHUTDOWN DRAIN just recorded `Interrupted`
/// (#1141).
///
/// This is the missing half of #1086. The shutdown drain stamps the record
/// `Interrupted` and, correctly, delivers nothing: the parent is exiting with
/// us, and a completion there would hand it a half-finished round. But
/// `Interrupted` is TERMINAL, and the boot reconcile that could have reported
/// the child selects only `!state.is_terminal()` records — so the one path that
/// knows about the interruption was also the one path that stayed silent, and
/// the parent was never told. Measured on this box: 55 restart notices in one
/// session, **zero** naming a sub-agent.
///
/// So the drain leaves a DURABLE row instead of a live push, exactly the way
/// [`persist_tombstone`] already covers an undeliverable report. Boot's
/// [`redeliver_persisted_tombstones`] delivers it the moment a route exists and
/// clears the row on delivery, which is the exactly-once contract this needs: a
/// restart loop re-offers the row every boot without ever re-notifying a parent
/// that has already been told.
///
/// The wording comes from [`subagent_interrupted_message`] — one source for the
/// notice text, so this path cannot drift from the boot-reconcile path that
/// produces the same message.
///
/// Returns whether a durable row was written. `false` means there is no
/// database pool (an early-failure shutdown) or no routable session, in which
/// case the caller logs it rather than claiming a report it did not make.
pub(crate) async fn queue_shutdown_interruption(
    status: &crate::brain::agent::service::work_status::WorkStatus,
) -> bool {
    let Some(repo) = tombstone_repo() else {
        tracing::error!(
            target: "background_task",
            "Sub-agent '{}' was cut off by shutdown but there is no database pool to queue its \
             interruption report in, so the parent will never be told about it",
            status.label,
        );
        return false;
    };
    queue_shutdown_interruption_to(&repo, status).await
}

/// The durable write for a shutdown-interruption report (#1141).
///
/// Uses [`shutdown_report_row_id`], so the two writers that can report the same
/// child — its own exit block and the drain — collapse onto one row instead of
/// producing two notices. See [`PendingTombstoneRepository::record_idempotent`].
async fn record_shutdown_report(
    repo: &crate::db::PendingTombstoneRepository,
    session_id: Uuid,
    status: &crate::brain::agent::service::work_status::WorkStatus,
    msg: &QueuedUserMessage,
) -> bool {
    match repo
        .record_idempotent(
            shutdown_report_row_id(&status.id),
            session_id,
            &msg.context_text,
            &msg.display_text,
            msg.history_text.as_deref(),
        )
        .await
    {
        // `false` here means the other writer already queued this child's report,
        // which is a success for the parent and a no-op for the caller's counter.
        Ok(inserted) => inserted,
        Err(e) => {
            tracing::error!(
                target: "background_task",
                "Could not queue the interruption report for sub-agent '{}' ({}): the parent \
                 will not be told it was cut off by the shutdown: {e:#}",
                status.label,
                status.id,
            );
            false
        }
    }
}

/// The queueing itself, against a repo the caller already holds (#1141).
///
/// Split from [`queue_shutdown_interruption`] for the same reason
/// [`record_tombstone_row`] is: the test needs the real SQL without the
/// process-wide pool.
pub(crate) async fn queue_shutdown_interruption_to(
    repo: &crate::db::PendingTombstoneRepository,
    status: &crate::brain::agent::service::work_status::WorkStatus,
) -> bool {
    let revive_owed = has_pending_subagent_row(&status.session_id).await;
    queue_shutdown_interruption_with(repo, status, revive_owed).await
}

/// The queueing decision with the revive question ANSWERED BY THE CALLER.
///
/// Split out so the hold can be pinned by a test: the predicate it needs
/// (`has_pending_subagent_row`) reads the process-wide pool, which a unit test
/// cannot install, and a hold that is only ever exercised by the boot path is a
/// hold nothing verifies. The production entry point resolves the predicate and
/// delegates here; the test states the answer directly.
pub(crate) async fn queue_shutdown_interruption_with(
    repo: &crate::db::PendingTombstoneRepository,
    status: &crate::brain::agent::service::work_status::WorkStatus,
    revive_owed: bool,
) -> bool {
    let Some(session_id) = interrupted_report_target(status) else {
        tracing::error!(
            target: "background_task",
            "Sub-agent '{}' was cut off by shutdown but neither its parent session '{}' nor its \
             own session id parses, so no interruption report can be queued for it",
            status.label,
            status.parent_session_id.as_deref().unwrap_or(&status.session_id),
        );
        return false;
    };
    // #1154: the SAME hold the boot reconcile pass applies (#1150), applied one
    // layer earlier. A child whose turn is journalled with a `subagent` origin
    // row WILL be revived at boot, and the revive reports the real outcome. If
    // this path also queues the interrupted notice, the parent gets two
    // notifications for one child — the first telling it the fate is unknown and
    // to decide whether to resume, for a child the boot arm has already revived.
    //
    // Measured on this box 2026-12-01 (`smoke-revive-v2`, b865c73b): queued at
    // 08:52:02, re-offered at 08:53:51 as "[SUB-AGENT INTERRUPTED] … NOT KNOWN",
    // then revived at 08:58:20 and completed at 09:03:26. Two reports, and the
    // first was false. The boot pass could not suppress it because by then the
    // row had already been redelivered from the tombstone table — the hold has
    // to be here, where the row is written.
    //
    // Bounded exactly like the boot-side hold: `get_interrupted` purges the row
    // after 24 h of inactivity, and the next boot then queues and announces
    // normally.
    if revive_owed {
        tracing::info!(
            target: "subagent",
            "Sub-agent '{}' ({}) has a journalled turn, so its revive owns the report; not \
             queueing an interruption notice at shutdown",
            status.label,
            status.id,
        );
        return false;
    }
    let msg = subagent_interrupted_message(status);
    let queued = record_shutdown_report(repo, session_id, status, &msg).await;
    if queued {
        tracing::warn!(
            target: "background_task",
            "Sub-agent '{}' ({}) was cut off by shutdown; its interruption report is queued for \
             session {session_id} and will be delivered on the next boot",
            status.label,
            status.id,
        );
    }
    queued
}

/// Deliver a boot-resumed sub-agent's outcome to the session that spawned it,
/// and finalize the status file either way (#110).
///
/// Boot-resume revives an interrupted child session, but the child has no
/// channel binding: the default surface route would drop the result where
/// nobody reads it. The status file carries the spawning session, so the
/// outcome goes there instead — the same delivery the live completion path
/// uses. If no live route exists the report is durably parked, so the
/// failure direction is a duplicate report, never a lost one.
///
/// Returns whether a status file was found and finalized (informational).
pub(crate) async fn deliver_revived_agent_outcome(
    status: &mut crate::brain::agent::service::work_status::WorkStatus,
    outcome: std::result::Result<&str, &str>,
) -> bool {
    use crate::brain::agent::service::session_routes::{Delivery, deliver_to_session};

    let Some(parent) = status
        .parent_session_id
        .as_deref()
        .and_then(|p| Uuid::parse_str(p).ok())
    else {
        // Legacy file without a parent: nothing to route to, but still
        // finalize so the file cannot zombie (upstream's fix — the pre-merge
        // version returned without stamping the terminal outcome).
        tracing::warn!(
            target: "background_task",
            "Revived sub-agent '{}' has no parent session recorded; finalizing status only",
            status.id
        );
        finalize_revived_status(status, outcome);
        return false;
    };

    let agent_id = status.id.clone();
    let label = status.label.clone();
    let msg = crate::brain::tools::subagent::completion_message(&label, &agent_id, outcome);
    let delivered = matches!(
        deliver_to_session(parent, msg.clone(), true),
        Delivery::Delivered
    );
    if !delivered {
        // Parked or unroutable: hand it to the park machinery now (upstream's
        // immediate-park semantics), then persist a tombstone so a later
        // restart cannot eat the report the same restart class produced
        // (#73 semantics). Worst case the report is delivered twice, never
        // zero times.
        deliver_or_park(parent, msg.clone());
        persist_tombstone(parent, &msg).await;
    }
    match outcome {
        Ok(output) => {
            // #147: full revived report persisted, not a 512-char tail.
            if let Err(e) = status.mark_completed(output.to_string()) {
                tracing::warn!(target: "background_task", "Could not finalize revived sub-agent status '{}': {e}", agent_id);
            }
        }
        Err(error) => {
            if let Err(e) = status.mark_failed(error.to_string()) {
                tracing::warn!(target: "background_task", "Could not finalize revived sub-agent status '{}': {e}", agent_id);
            }
        }
    }
    delivered
}

/// Re-offer every persisted tombstone from a previous process (#73).
///
/// Runs before the freshly reconciled reports are delivered, so older
/// deaths are announced first. A row whose report lands on a live route is
/// cleared; one that parks again keeps its row — memory is still not
/// durable, the DB row is, so the report keeps surviving restarts until it
/// is genuinely delivered.
async fn redeliver_persisted_tombstones() -> usize {
    let Some(repo) = tombstone_repo() else {
        return 0;
    };
    redeliver_tombstones_with(&repo).await
}

/// The redelivery pass itself, against a repo the caller already holds (#1141).
///
/// Split out for the same reason [`record_tombstone_row`] is: the regression
/// test that proves a shutdown-queued report is delivered EXACTLY once needs
/// the real delivery-and-clear SQL without the process-wide pool.
///
/// The exactly-once guarantee lives entirely in this function's shape: a row is
/// cleared the moment its report reaches a live route, and a report with no
/// route is re-parked (in memory only) while its row survives. So a boot loop
/// re-offers the same row every time, and a parent that has already been told
/// is never told again.
pub(crate) async fn redeliver_tombstones_with(
    repo: &crate::db::PendingTombstoneRepository,
) -> usize {
    let rows = match repo.all().await {
        Ok(rows) => rows,
        Err(e) => {
            tracing::error!(
                target: "background_task",
                "Could not read persisted sub-agent tombstones: {e:#}"
            );
            return 0;
        }
    };
    let mut count = 0usize;
    for row in rows {
        let msg = QueuedUserMessage {
            context_text: row.context_text.clone(),
            display_text: row.display_text.clone(),
            origin: PushOrigin::Recovery,
            bg_meta: None,
            // #1024: the row's own record, so a report that parked across a
            // restart reaches the parent with the child's work attached
            // instead of the display tag alone.
            history_text: row.history_text.clone(),
        };
        if deliver_or_park(row.session_id, msg)
            && let Err(e) = repo.clear(row.id).await
        {
            // Worst case the report is delivered twice, never zero times.
            tracing::error!(
                target: "background_task",
                "Delivered persisted tombstone {} but could not clear its row; it may be \
                 re-delivered after the next restart: {e:#}",
                row.id
            );
        }
        count += 1;
    }
    if count > 0 {
        tracing::info!(
            target: "background_task",
            "Re-offered {count} persisted sub-agent tombstone(s) from a previous run"
        );
    }
    count
}

/// Drop every persisted tombstone for a session whose reports just reached a
/// surface — the durable copies are redundant the moment delivery happens.
///
/// Best-effort and fire-and-forget: a failed clear costs a duplicate report
/// after the next restart, never a lost one. No-op outside a tokio runtime.
fn clear_persisted_tombstones(session_id: Uuid) {
    if tokio::runtime::Handle::try_current().is_err() {
        return;
    }
    if let Some(repo) = tombstone_repo() {
        tokio::spawn(async move {
            if let Err(e) = repo.clear_for_session(session_id).await {
                tracing::warn!(
                    target: "background_task",
                    "Could not clear persisted tombstones for session {session_id} after \
                     delivery: they may be re-delivered after the next restart: {e:#}"
                );
            }
        });
    }
}

/// What the parent agent is told about a sub-agent a restart interrupted.
///
/// #963: this used to assert BOTH halves of a verdict it never observed — that
/// the sub-agent was killed, and that it produced no result — the same two
/// claims #936 removed from the detached-command surface, left standing on its
/// sibling. The boot-time
/// reconciliation has observed ONE thing: the harness restarted. It did not
/// observe the sub-agent's death, and it cannot know whether the sub-agent ran,
/// how far it got, or whether its work is on disk. A sub-agent's work survives a
/// restart far more readily than a command's: its status file persists by
/// design, `tell` continues it across a restart (#852), and if it wrote
/// code that code sits in a worktree and branch nothing about the restart
/// removed. Telling the parent it "produced no result" pushes it toward
/// re-spawning work that is already there.
///
/// So the report states the observation, states what is unknown, names where the
/// work may be, and hands the decision back — the same shape as the
/// detached-command report, in the same vocabulary.
pub(crate) fn subagent_interrupted_message(
    status: &super::work_status::WorkStatus,
) -> QueuedUserMessage {
    let mut context_text = format!(
        "[SUB-AGENT INTERRUPTED] OpenCrabs restarted while the sub-agent `{}` (id {}) was \
         running, so this report comes from the boot-time reconciliation — not from the \
         sub-agent. Its task was:\n\n```\n{}\n```\n\n\
         Whether it ran, how far it got and whether it finished are NOT KNOWN: the restart \
         recorded no result for it, and nothing here was checked for liveness.",
        status.label, status.id, status.task
    );
    // Its own record is the first thing a reader can look at, and naming it
    // costs one path — the reader may never have been told the id's layout.
    let record = super::work_status::status_path(&status.id);
    if record.exists() {
        context_text.push_str(&format!(
            "\n\nIts status file is at {} — it carries the last progress the sub-agent reported \
             before the restart.",
            record.display()
        ));
    }
    if let Some(line) = subagent_capture_evidence(status) {
        context_text.push_str(&format!("\n\n{line}"));
    }
    // #1080: the CONTEXT is the thing a parent most needs to know survives.
    // The restart kills the process, not the child's session: its transcript
    // lives in `opencrabs.db` and `tell` continues from it, which is
    // why the state is `Interrupted` and not `Failed`. Measured on this box
    // 2026-11-28, 4.3 MB across 35 messages sat intact for children reported as
    // failures, and 4 of them were re-spawned for work already done.
    context_text.push_str(
        "\n\nIts context is preserved: the child's session transcript survives in the database, \
         so `tell` with this id CONTINUES it rather than restarting it — and if it wrote \
         code, the worktree and branch named when it was spawned hold that work. Decide whether \
         to resume it or to check what it produced, based on what you were doing; do not assume \
         it succeeded or failed, and do not re-run work that may already be done.",
    );
    QueuedUserMessage {
        context_text,
        // The headline is the decision, not the diagnosis: a parent reading
        // "interrupted by restart" alone concludes the work was destroyed.
        display_text: format!(
            "⚠️ Sub-agent interrupted by a restart — context preserved, `tell` continues it: {}",
            status.label
        ),
        origin: PushOrigin::RecoveryNotice,
        bg_meta: None,
        history_text: None,
    }
}

/// What a sub-agent's captures hold, measured from the FILES (#963).
///
/// `WorkStatus::output_out`/`output_err` are recorded PATHS, and a recorded path
/// is not a file: the capture may never have been created, or may have been
/// swept. `RunEvidence::is_empty()` answers whether a path was recorded, not
/// whether the file holds bytes, so this stats instead and says nothing about a
/// capture it could not open — a byte count about a file nobody read is a
/// measurement nobody took.
fn subagent_capture_evidence(status: &super::work_status::WorkStatus) -> Option<String> {
    let mut parts = Vec::new();
    for (name, recorded) in [
        ("stdout", status.output_out.as_deref()),
        ("stderr", status.output_err.as_deref()),
    ] {
        let Some(path) = recorded.filter(|p| !p.is_empty()) else {
            continue;
        };
        if let Ok(meta) = std::fs::metadata(path) {
            parts.push(format!("{name} {path} ({} bytes)", meta.len()));
        }
    }
    if parts.is_empty() {
        None
    } else {
        Some(format!(
            "Its captures, measured now: {} — read them there.",
            parts.join(", ")
        ))
    }
}

/// Route an interrupted sub-agent's report to the session that spawned it.
///
/// The status file carries `parent_session_id` since #110; older files (and
/// any agent spawned before the binding existed) fall back to `session_id`,
/// the pre-#26 routing value this field replaced. Returns the session to
/// report to, if either field parses as a UUID.
fn interrupted_report_target(status: &super::work_status::WorkStatus) -> Option<Uuid> {
    status
        .parent_session_id
        .as_deref()
        .and_then(|p| Uuid::parse_str(p).ok())
        .or_else(|| Uuid::parse_str(&status.session_id).ok())
}

/// Stamp the terminal outcome onto a revived agent's status file.
fn finalize_revived_status(
    status: &mut crate::brain::agent::service::work_status::WorkStatus,
    outcome: std::result::Result<&str, &str>,
) {
    match outcome {
        Ok(output) => {
            // #147: full revived report persisted, not a 512-char tail.
            if let Err(e) = status.mark_completed(output.to_string()) {
                tracing::warn!(
                    target: "background_task",
                    "Could not finalize revived sub-agent status '{}': {e}",
                    status.id
                );
            }
        }
        Err(error) => {
            if let Err(e) = status.mark_failed(error.to_string()) {
                tracing::warn!(
                    target: "background_task",
                    "Could not finalize revived sub-agent status '{}': {e}",
                    status.id
                );
            }
        }
    }
}
