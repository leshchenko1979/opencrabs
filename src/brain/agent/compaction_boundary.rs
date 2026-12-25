//! The compaction boundary — one predicate for "where does the reload window
//! start".
//!
//! Three readers ask that one question: the SQL loader
//! ([`MessageRepository::load_compaction_window`]), the in-memory trim
//! ([`AgentService::messages_from_last_compaction`]) and the delta-scope
//! helpers on [`AgentContext`]. They used to answer it in three places — the
//! SQL path passed a `marker_prefix` plus an `excluded_prefix` string, the
//! in-memory path re-derived the delta banner and did its own `rposition` —
//! and two implementations of one rule drift (#854, #987). The classification
//! lives here; every reader calls it.
//!
//! # What counts as a marker
//!
//! A marker is a `user` row whose content BEGINS with
//! [`COMPACTION_MARKER_PREFIX`]. Anchoring at the row start (never `contains`)
//! is #175: an assistant row echoing the banner, or a lane reading it out of a
//! log, is not a marker. Audit over four live DBs: 1813 `user` marker rows, all
//! 1813 starting with the prefix; 243 `assistant` rows containing it, none of
//! them a marker.
//!
//! # Which markers a reload may anchor on
//!
//! | kind | banner | reload boundary? |
//! |---|---|---|
//! | [`MarkerKind::Restart`] | `[CONTEXT COMPACTION — The conversation…` | **yes** |
//! | [`MarkerKind::DeltaSegment`] | `[CONTEXT COMPACTION — DELTA SEGMENT. …` | no |
//! | [`MarkerKind::Suspended`] | `[CONTEXT COMPACTION SUSPENDED — …` | no |
//!
//! A **delta segment** EXTENDS the window its restart opened (#1928). Anchoring
//! a reload on the newest segment instead of the restart makes every segment a
//! fresh boundary, so the loader keeps only the newest one.
//!
//! A **suspended** row is the loop guard / non-reducing brake
//! (`CompactionOutcome::LoopGuard`): the harness DECLINED to compact, so
//! nothing was summarised and the history above it is still live context.
//! Anchoring a reload there would silently drop everything before it — exactly
//! the loss the row's own text says did not happen.
//!
//! That last rule is a deliberate behaviour change against the pre-#987 loader,
//! which excluded only the delta banner and therefore treated a suspended row
//! as a fresh start.
//!
//! [`MessageRepository::load_compaction_window`]: crate::db::MessageRepository::load_compaction_window
//! [`AgentService::messages_from_last_compaction`]: crate::brain::agent::AgentService::messages_from_last_compaction
//! [`AgentContext`]: crate::brain::agent::context::AgentContext

use crate::brain::agent::context::{COMPACTION_MARKER_PREFIX, SEGMENT_SENTINEL};
use crate::brain::agent::service::notify_queue::{BUSY_LANE_WRAPPER, strip_busy_wrapper};
use crate::db::models::{Message, MessageKind};

/// The loop guard's marker banner. `CompactionOutcome::LoopGuard` and
/// `CompactionOutcome::NonReducingBrake` both open with it, and neither
/// summarised anything.
pub(crate) const SUSPENDED_MARKER_PREFIX: &str = "[CONTEXT COMPACTION SUSPENDED";

/// What separates a marker's banner from its body: `"[CONTEXT COMPACTION — "`.
///
/// Composed from the constants rather than written out, so the delta banner is
/// never spelled a second time.
const BANNER_SEPARATOR: &str = " — ";

/// The three kinds of compaction marker row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MarkerKind {
    /// A fresh start: history before this row was summarised away.
    Restart,
    /// A frozen segment appended to the window its restart opened.
    DeltaSegment,
    /// The harness declined to compact; nothing was summarised.
    Suspended,
}

impl MarkerKind {
    /// The wire name, used in the boundary log line.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Restart => "restart",
            Self::DeltaSegment => "delta_segment",
            Self::Suspended => "suspended",
        }
    }

    /// The recorded `messages.kind` value for this marker kind (#1308).
    ///
    /// The inverse of [`Self::from_recorded_kind`]: a writer stamps the row it
    /// persists with the marker kind it just built, so a reader never has to
    /// re-read a banner to learn which marker a row is.
    pub fn recorded_kind(self) -> MessageKind {
        match self {
            Self::Restart => MessageKind::CompactionRestart,
            Self::DeltaSegment => MessageKind::CompactionDelta,
            Self::Suspended => MessageKind::CompactionSuspended,
        }
    }

    /// The marker kind a recorded `MessageKind` declares, or `None` for any
    /// kind that is not a compaction marker.
    pub fn from_recorded_kind(kind: MessageKind) -> Option<Self> {
        match kind {
            MessageKind::CompactionRestart => Some(Self::Restart),
            MessageKind::CompactionDelta => Some(Self::DeltaSegment),
            MessageKind::CompactionSuspended => Some(Self::Suspended),
            MessageKind::Human | MessageKind::Agent | MessageKind::Scaffold | MessageKind::Push => {
                None
            }
        }
    }
}

/// Classify a row's content as a compaction marker, or `None` if it is not one.
///
/// Role is the caller's business — this looks only at the text, so the SQL path
/// (which filters on `role` in the query) and the in-memory path (which holds
/// typed messages) reach the same verdict from the same bytes.
///
/// Allocation-free on purpose: it runs once per marker row on every reload.
pub fn classify_user_marker(content: &str) -> Option<MarkerKind> {
    // Checked before the general prefix: the suspended banner is a SUPERSET of
    // `COMPACTION_MARKER_PREFIX`, so a plain prefix match would call it a
    // restart.
    if content.starts_with(SUSPENDED_MARKER_PREFIX) {
        return Some(MarkerKind::Suspended);
    }
    let rest = content.strip_prefix(COMPACTION_MARKER_PREFIX)?;
    match rest.strip_prefix(BANNER_SEPARATOR) {
        Some(body) if body.starts_with(SEGMENT_SENTINEL) => Some(MarkerKind::DeltaSegment),
        // Every other banner — the full-window summary, the truncated-history
        // notice, the RSI cycle seal, the cron boundary — dropped or froze the
        // history before it, so the reload starts here.
        _ => Some(MarkerKind::Restart),
    }
}

/// Classify a database row as a compaction marker, or `None` if it is not one.
///
/// Role lives here so every reader of a `messages` row asks the same question
/// of the same bytes: the SQL loader (which also filters on `role` in the query,
/// for the index), the in-memory trim and the LLM-row cleaner.
///
/// # A recorded kind answers the whole question (#1308)
///
/// The three compaction kinds are as fine-grained as [`MarkerKind`] itself, so
/// a recorded `CompactionRestart` / `CompactionDelta` / `CompactionSuspended`
/// row is answered from the column alone: the text is NEVER read, and a
/// compaction row whose content says something else (or is empty) still reads
/// as the marker its writer declared. Every other recorded kind is `None` — a
/// human or agent row is not string-scanned for a banner on every reload.
///
/// Only the `None` arm — a row that predates the column, or whose writer did
/// not know — falls back to [`classify_user_marker`] over the text.
pub fn classify_row(message: &Message) -> Option<MarkerKind> {
    if message.role != "user" {
        return None;
    }
    if let Some(kind) = message.kind_enum() {
        return MarkerKind::from_recorded_kind(kind);
    }
    // Pre-column row, or a writer that did not know: the text is all there is
    // to read.
    classify_user_marker(&message.content)
}

/// Whether this row is a boundary a reload may anchor on.
///
/// The in-memory twin of the SQL loader's verdict; `compaction_boundary_test`
/// pins the two to the same answer over one fixture.
pub fn is_reload_boundary(message: &Message) -> bool {
    classify_row(message) == Some(MarkerKind::Restart)
}

/// Classify a row written BEFORE the `messages.kind` column existed (#1305).
///
/// **THIS IS THE ONLY CONTENT SNIFF LEFT, AND IT EXISTS TO BE DELETED.**
/// Every row a compiled funnel writes carries `kind` (`Message::human`,
/// `::agent`, `::compaction_restart` / `::compaction_delta` /
/// `::compaction_suspended`, `::scaffold`, `::push`); this function serves the
/// rows that predate the column and nothing else. Once one release has cleared
/// the retention window of NULL rows, it goes away — which is why it lives
/// beside [`classify_row`] rather than behind a new abstraction.
///
/// # `None` is not "human"
///
/// The return is `Option` because its hardest caller is `user_row_text`
/// (`service/notify_queue.rs`), whose `None` arm means *write no row at all*:
/// a closed enum has no slot for that, and collapsing it into a variant would
/// invert the meaning. `None` here therefore means "this row is not in the
/// kind population" — the caller keeps whatever structural test it already
/// had (tool-result rows are classified by BLOCK SHAPE, not by row, because a
/// row carries only flattened text).
///
/// `Human` is a positive claim, never a default: a `user` row that is not a
/// marker, a `[System:` notice or a queued push is the human's own words, and
/// that is what makes the classifier safe to fall back on.
///
/// # The four readings
///
/// - `assistant` → `Agent` — the agent's delivered answer; role is enough,
///   an assistant row is never a marker or a notice.
/// - `system` → `Scaffold` — the four pre-existing `system` rows are
///   plan-discard markers, i.e. harness notices (they stayed `system` on
///   purpose; see `utils/plan_mode.rs`).
/// - a `user` row carrying the compaction banner → the `Compaction*` variant
///   the banner names (`CompactionRestart` / `CompactionDelta` /
///   `CompactionSuspended`). Read through [`classify_user_marker`], so this
///   cannot disagree with the boundary rule.
/// - a `user` row opening `[System:` / `[SYSTEM:` (after the busy-lane frame
///   is stripped) or a `[session-notify` header → `Scaffold` / `Push`.
///
/// The busy-lane frame is stripped FIRST: it sits in FRONT of the `[System:`
/// marker, so a framed push reads as a fresh user instruction without this.
/// A row that STARTS with the frame is itself a push, whatever follows it —
/// the frame is applied only when a push lands on a busy lane.
///
/// # What this cannot know
///
/// A human whose own text OPENS with the literal `[System:` / `[SYSTEM:` is
/// indistinguishable from a harness notice at the row level — one flattened
/// string, and the prefix is all there is to read. This classifier therefore
/// over-reaches on that one shape, which is a cost of the fallback and not of
/// the column: a writer knows what it wrote, so a row labelled at write time
/// carries the answer, and the sniff is only for rows that predate the column.
///
/// Anything else is the human's own text: `Some(Human)`.
pub fn kind_of_legacy(message: &Message) -> Option<MessageKind> {
    kind_of_legacy_parts(&message.role, &message.content)
}

/// The same reading as [`kind_of_legacy`], for a writer that holds a role and a
/// text but not a row yet — a provider message carries `Role` + blocks, and the
/// text it is about to persist is a flattened `String`.
///
/// Kept as the ONE implementation so a writer and a legacy reader can never
/// disagree about the same bytes: this is what makes the column a fact worth
/// recording rather than a second opinion.
pub fn kind_of_legacy_parts(role: &str, content: &str) -> Option<MessageKind> {
    match role {
        "assistant" => Some(MessageKind::Agent),
        "system" => Some(MessageKind::Scaffold),
        "user" => {
            // Order matters. The wrapper is a push frame, so it outranks
            // everything it could be framing; a compaction banner outranks
            // `[System:` because the banner itself starts with `[`.
            if content.starts_with(BUSY_LANE_WRAPPER) {
                return Some(MessageKind::Push);
            }
            let text = strip_busy_wrapper(content);
            if text.starts_with("[session-notify") {
                return Some(MessageKind::Push);
            }
            if let Some(marker) = classify_user_marker(text) {
                return Some(marker.recorded_kind());
            }
            if text.starts_with("[System:") || text.starts_with("[SYSTEM:") {
                return Some(MessageKind::Scaffold);
            }
            Some(MessageKind::Human)
        }
        // A role nobody writes. Not a kind this classifier can invent.
        _ => None,
    }
}

/// The kind of the turn's own `user` row, as the WRITER should record it.
///
/// Two facts the writer holds and a later reader does not:
///
/// - A `history_text` durable record (#1024) is harness chrome the push rule
///   persists INSTEAD of the `[System:` frame, so the stored text opens with
///   the record's own wording (`🤖 sub-agent finished: …`) and reads as plain
///   text. The frame is what the model saw, so the row is a `Push`.
/// - Otherwise the text IS what the reader will see, so the column records the
///   one classifier's reading of it rather than a second opinion.
///
/// `Human` is the fallback because the legacy classifier's `None` means "no
/// role I know", which cannot happen for a row this funnel wrote.
pub fn user_row_kind(persisted: &str, carries_durable_record: bool) -> MessageKind {
    if carries_durable_record {
        return MessageKind::Push;
    }
    kind_of_legacy_parts("user", persisted).unwrap_or(MessageKind::Human)
}

/// The kind this row declares, or what a legacy row was, or `None`.
///
/// The one entry point a reader should use: the recorded column first, the
/// legacy classifier only when the row predates it. `None` means the row is
/// outside the kind population (the caller keeps its structural test) — never
/// that it is the human speaking.
pub fn kind_or_legacy(message: &Message) -> Option<MessageKind> {
    message.kind_enum().or_else(|| kind_of_legacy(message))
}

/// Index of the row a rowid-ordered history should start at, if it has a
/// boundary at all.
///
/// `rows` must be in insertion order (`find_by_session` is `ORDER BY rowid
/// ASC`); `rposition` is then the newest boundary by insertion time, not by
/// `sequence`. `sequence` is not authoritative — `MessageService::
/// get_next_sequence` used to assign `count(*) + 1`, so a delete let a later
/// insert reuse an earlier number and an `ORDER BY sequence` boundary picked a
/// stale marker.
pub fn boundary_start_index(rows: &[Message]) -> Option<usize> {
    rows.iter().rposition(is_reload_boundary)
}

/// The marker vocabulary the SQL loader filters on.
///
/// SQL answers only the coarse question — "rows that might be a marker" — and
/// [`classify_user_marker`] decides the rest, so the boundary rule has exactly
/// one definition instead of a `WHERE` clause and a Rust predicate that have to
/// be kept in step by hand.
#[derive(Debug, Clone, Copy)]
pub struct BoundarySpec {
    /// Role a marker row must carry.
    pub role: &'static str,
    /// Prefix a candidate row's content must begin with.
    pub marker_prefix: &'static str,
}

impl BoundarySpec {
    /// The compaction vocabulary: `user` rows opening with
    /// [`COMPACTION_MARKER_PREFIX`].
    pub fn canonical() -> Self {
        Self {
            role: "user",
            marker_prefix: COMPACTION_MARKER_PREFIX,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(role: &str, content: &str) -> Message {
        Message {
            id: uuid::Uuid::new_v4(),
            session_id: uuid::Uuid::new_v4(),
            role: role.to_string(),
            content: content.to_string(),
            sequence: 0,
            created_at: chrono::Utc::now(),
            token_count: None,
            cost: None,
            input_tokens: None,
            cache_creation_tokens: None,
            cache_read_tokens: None,
            thinking: None,
            duration_secs: None,
            resolved_model: None,
            kind: None,
        }
    }

    /// The three banners are composed from the same constants the writers use,
    /// so this pins the classification against the real strings.
    #[test]
    fn classifies_every_banner_shape() {
        let restart = format!("{COMPACTION_MARKER_PREFIX} — The conversation was compacted.");
        let delta = format!("{COMPACTION_MARKER_PREFIX} — {SEGMENT_SENTINEL} only the tail");
        let suspended = format!("{SUSPENDED_MARKER_PREFIX} — Nothing was summarised.");

        assert_eq!(classify_user_marker(&restart), Some(MarkerKind::Restart));
        assert_eq!(classify_user_marker(&delta), Some(MarkerKind::DeltaSegment));
        assert_eq!(
            classify_user_marker(&suspended),
            Some(MarkerKind::Suspended)
        );

        // A body that merely QUOTES the sentinel is still a restart (#1928).
        let quoting = format!("{COMPACTION_MARKER_PREFIX} — recap: \"{SEGMENT_SENTINEL}\"");
        assert_eq!(classify_user_marker(&quoting), Some(MarkerKind::Restart));

        // Not a marker at all.
        assert_eq!(classify_user_marker("hello"), None);
        assert_eq!(classify_user_marker(&format!(" see {restart}")), None);
    }

    #[test]
    fn only_restart_rows_are_reload_boundaries() {
        let restart = format!("{COMPACTION_MARKER_PREFIX} — summary");
        let delta = format!("{COMPACTION_MARKER_PREFIX} — {SEGMENT_SENTINEL} segment");
        let suspended = format!("{SUSPENDED_MARKER_PREFIX} — guard");

        assert!(is_reload_boundary(&row("user", &restart)));
        assert!(!is_reload_boundary(&row("user", &delta)));
        assert!(!is_reload_boundary(&row("user", &suspended)));
        // An assistant echo is not a marker however exactly it quotes one (#175).
        assert!(!is_reload_boundary(&row("assistant", &restart)));
    }

    /// #1308: a recorded compaction kind answers the WHOLE question — the
    /// text is never read. Every other recorded kind short-circuits to `None`,
    /// so a human or agent row is no longer string-scanned for a banner on
    /// every reload.
    #[test]
    fn a_recorded_kind_short_circuits_the_banner_read() {
        let restart = format!("{COMPACTION_MARKER_PREFIX} — The conversation was compacted.");

        // A human row whose text LOOKS like a banner: the column wins, and the
        // row is not a marker.
        let mut human = row("user", &restart);
        human.kind = Some(MessageKind::Human.as_str().to_string());
        assert_eq!(classify_row(&human), None);
        assert!(!is_reload_boundary(&human));

        // Same for an agent row.
        let mut agent = row("user", &restart);
        agent.kind = Some(MessageKind::Agent.as_str().to_string());
        assert_eq!(classify_row(&agent), None);

        // A recorded compaction kind resolves from the column alone.
        let mut compaction = row("user", &restart);
        compaction.kind = Some(MessageKind::CompactionRestart.as_str().to_string());
        assert!(is_reload_boundary(&compaction));

        // A delta segment names its own kind even with a RESTART-shaped text:
        // the column decides, and the row is not a reload boundary.
        let mut delta = row("user", &restart);
        delta.kind = Some(MessageKind::CompactionDelta.as_str().to_string());
        assert_eq!(classify_row(&delta), Some(MarkerKind::DeltaSegment));
        assert!(!is_reload_boundary(&delta));

        // A suspended marker resolves to `Suspended` from the column too.
        let mut suspended = row("user", &restart);
        suspended.kind = Some(MessageKind::CompactionSuspended.as_str().to_string());
        assert_eq!(classify_row(&suspended), Some(MarkerKind::Suspended));
        assert!(!is_reload_boundary(&suspended));

        // A pre-column row (NULL kind) keeps the text path unchanged.
        let legacy = row("user", &restart);
        assert!(is_reload_boundary(&legacy));

        // An unreadable column value falls back rather than inventing a kind.
        let mut bogus = row("user", &restart);
        bogus.kind = Some("not-a-kind".to_string());
        assert!(is_reload_boundary(&bogus));
    }

    #[test]
    fn boundary_is_the_newest_restart_skipping_segments() {
        let restart = format!("{COMPACTION_MARKER_PREFIX} — first");
        let delta = format!("{COMPACTION_MARKER_PREFIX} — {SEGMENT_SENTINEL} segment");
        let rows = vec![
            row("user", "history"),
            row("user", &restart),
            row("user", &delta),
            row("assistant", "after segment"),
        ];
        assert_eq!(boundary_start_index(&rows), Some(1));

        // No restart anywhere: the whole history is the window.
        let no_restart = vec![row("user", "history"), row("user", &delta)];
        assert_eq!(boundary_start_index(&no_restart), None);
    }
}
