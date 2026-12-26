//! Database Models
//!
//! Data structures representing database entities.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

// ─── Row helpers ─────────────────────────────────────────────────────────────

/// Read a column declared `TEXT` but tolerate the row's storage class being
/// `BLOB`. SQLite's flexible typing accepts byte-buffer inserts into TEXT
/// columns, and an earlier sqlx-era binding for `cron_jobs.prompt` produced
/// exactly this glitch: 4 of 7 rows lived as BLOB and broke the strict
/// `String::column_result` decode used by `row.get::<String, _>` —
/// `CronJobRepository::list_all` failed, Mission Control's schedule panel
/// silently empties out (2026-05-17). Migration `20260517...` heals the
/// stored rows; this helper covers any future row that slips through with
/// the wrong storage class without bringing down whole list queries.
pub fn text_or_blob_col(row: &rusqlite::Row, col: &str) -> rusqlite::Result<String> {
    use rusqlite::types::ValueRef;
    match row.get_ref(col)? {
        ValueRef::Text(bytes) | ValueRef::Blob(bytes) => {
            String::from_utf8(bytes.to_vec()).map_err(|e| {
                rusqlite::Error::FromSqlConversionFailure(
                    0,
                    rusqlite::types::Type::Text,
                    Box::new(e),
                )
            })
        }
        ValueRef::Null => Err(rusqlite::Error::InvalidColumnType(
            0,
            col.to_string(),
            rusqlite::types::Type::Null,
        )),
        _ => Err(rusqlite::Error::InvalidColumnType(
            0,
            col.to_string(),
            rusqlite::types::Type::Text,
        )),
    }
}

/// Parse a UUID string column from a rusqlite row.
pub fn uuid_col(row: &rusqlite::Row, col: &str) -> rusqlite::Result<Uuid> {
    let s: String = row.get(col)?;
    Uuid::parse_str(&s).map_err(|e| {
        rusqlite::Error::FromSqlConversionFailure(0, rusqlite::types::Type::Text, Box::new(e))
    })
}

/// Parse a Unix-timestamp column into `DateTime<Utc>`.
pub fn timestamp_col(row: &rusqlite::Row, col: &str) -> rusqlite::Result<DateTime<Utc>> {
    let ts: i64 = row.get(col)?;
    DateTime::from_timestamp(ts, 0).ok_or_else(|| {
        rusqlite::Error::FromSqlConversionFailure(
            0,
            rusqlite::types::Type::Integer,
            format!("Invalid timestamp for {col}").into(),
        )
    })
}

/// Parse an optional Unix-timestamp column.
pub fn opt_timestamp_col(
    row: &rusqlite::Row,
    col: &str,
) -> rusqlite::Result<Option<DateTime<Utc>>> {
    let ts: Option<i64> = row.get(col)?;
    Ok(ts.and_then(|t| DateTime::from_timestamp(t, 0)))
}

/// Parse an RFC-3339 string column into `DateTime<Utc>`.
pub fn rfc3339_col(row: &rusqlite::Row, col: &str) -> rusqlite::Result<DateTime<Utc>> {
    let s: String = row.get(col)?;
    DateTime::parse_from_rfc3339(&s)
        .map(|d| d.with_timezone(&Utc))
        .map_err(|e| {
            rusqlite::Error::FromSqlConversionFailure(0, rusqlite::types::Type::Text, Box::new(e))
        })
}

/// Parse an optional RFC-3339 string column.
pub fn opt_rfc3339_col(row: &rusqlite::Row, col: &str) -> rusqlite::Result<Option<DateTime<Utc>>> {
    let s: Option<String> = row.get(col)?;
    Ok(s.and_then(|v| {
        DateTime::parse_from_rfc3339(&v)
            .ok()
            .map(|d| d.with_timezone(&Utc))
    }))
}

// ─── Project ─────────────────────────────────────────────────────────────────

/// Project model — groups related sessions
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Project {
    pub id: Uuid,
    pub name: String,
    pub description: Option<String>,
    /// Normalized origin remote (`host/owner/repo`), adopted from a session
    /// whose checkout proved it (#1510). The identity stronger than the name:
    /// basename matching conflates unrelated checkouts that share a name.
    pub repo_remote: Option<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

impl Project {
    pub fn from_row(row: &rusqlite::Row) -> rusqlite::Result<Self> {
        Ok(Project {
            id: uuid_col(row, "id")?,
            name: row.get("name")?,
            description: row.get("description")?,
            // `unwrap_or` rather than `?`: heal tests build partial schemas
            // via `to_version(N)` and a project row read from a pre-#1510
            // schema has no remote for it to be, exactly like a NULL.
            repo_remote: row.get("repo_remote").unwrap_or(None),
            created_at: timestamp_col(row, "created_at")?,
            updated_at: timestamp_col(row, "updated_at")?,
        })
    }

    /// Create a new project
    pub fn new(name: String, description: Option<String>) -> Self {
        let now = Utc::now();
        Self {
            id: Uuid::new_v4(),
            name,
            description,
            repo_remote: None,
            created_at: now,
            updated_at: now,
        }
    }
}

// ─── Session ─────────────────────────────────────────────────────────────────

/// Session model
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Session {
    pub id: Uuid,
    pub title: Option<String>,
    pub model: Option<String>,
    pub provider_name: Option<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    pub archived_at: Option<DateTime<Utc>>,
    pub token_count: i64,
    pub total_cost: f64,
    pub working_directory: Option<String>,
    pub auto_title_attempted: bool,
    pub project_id: Option<Uuid>,
    /// Stable channel identity `[chat:<id>]` extracted from the title
    /// (#1721). NULL for TUI/local sessions; unique across live rows.
    pub channel_chat_key: Option<String>,
    /// The session that spawned this one as a sub-agent (#192). NULL for a
    /// top-level session. Lets a child uuid resolve back to its lane.
    pub parent_session_id: Option<Uuid>,
    /// The child's frozen `include_brain` grant, when this row IS a spawned
    /// child. `None` for every non-child row AND for children spawned before
    /// the column existed — the two are indistinguishable, which is why the
    /// heal adds a nullable column rather than backfilling a guess.
    ///
    /// Recorded at spawn so "how many children ran with the workspace brain" is
    /// one query instead of a string-match against a child's first message.
    pub include_brain: Option<bool>,
    /// The child's frozen `read_only` grant. Same shape and same reason as
    /// [`Self::include_brain`].
    pub read_only: Option<bool>,
}

impl Session {
    pub fn from_row(row: &rusqlite::Row) -> rusqlite::Result<Self> {
        Ok(Session {
            id: uuid_col(row, "id")?,
            title: row.get("title")?,
            model: row.get("model")?,
            provider_name: row.get("provider_name")?,
            created_at: timestamp_col(row, "created_at")?,
            updated_at: timestamp_col(row, "updated_at")?,
            archived_at: opt_timestamp_col(row, "archived_at")?,
            token_count: row.get("token_count")?,
            total_cost: row.get("total_cost")?,
            working_directory: row.get("working_directory")?,
            auto_title_attempted: row.get::<_, i32>("auto_title_attempted").unwrap_or(0) != 0,
            project_id: row
                .get::<_, Option<String>>("project_id")
                .ok()
                .flatten()
                .and_then(|s| Uuid::parse_str(&s).ok()),
            channel_chat_key: row.get("channel_chat_key")?,
            parent_session_id: row
                .get::<_, Option<String>>("parent_session_id")
                .ok()
                .flatten()
                .and_then(|s| Uuid::parse_str(&s).ok()),
            include_brain: row
                .get::<_, Option<i64>>("include_brain")
                .ok()
                .flatten()
                .map(|v| v != 0),
            read_only: row
                .get::<_, Option<i64>>("read_only")
                .ok()
                .flatten()
                .map(|v| v != 0),
        })
    }

    /// Create a new session
    pub fn new(
        title: Option<String>,
        model: Option<String>,
        provider_name: Option<String>,
    ) -> Self {
        let now = Utc::now();
        Self {
            id: Uuid::new_v4(),
            title,
            model,
            provider_name,
            created_at: now,
            updated_at: now,
            archived_at: None,
            token_count: 0,
            total_cost: 0.0,
            working_directory: None,
            auto_title_attempted: false,
            project_id: None,
            channel_chat_key: None,
            parent_session_id: None,
            include_brain: None,
            read_only: None,
        }
    }

    /// Check if the session is archived
    pub fn is_archived(&self) -> bool {
        self.archived_at.is_some()
    }
}

// ─── MessageKind ─────────────────────────────────────────────────────────────

/// What a `messages` row *is*, beyond its `role` (#1305).
///
/// `role` says how the encoder must carry the row — a mid-array `system` row
/// 400s on Anthropic and is dropped by Gemini, so every synthetic row has to
/// stay `user`. It cannot say whether the human typed it. This can.
///
/// Seven variants, and no more: no `Author`, no `Envelope`, no nested payload.
/// The storage form is [`Self::as_str`], the `messages.kind` column text; the
/// column is nullable and historical rows read `NULL`, which is why the legacy
/// classifier exists as a fallback rather than as a second source of truth.
///
/// The three `Compaction*` variants are the three kinds of compaction marker
/// ([`MarkerKind`]: restart, delta segment, suspended), so a recorded
/// compaction kind answers WHICH marker the row is without reading its text
/// (#1308). One `Compaction` value could not: a reader had to fall back to the
/// banner bytes to tell a restart from a delta segment or a declined pass.
///
/// [`MarkerKind`]: crate::brain::agent::compaction_boundary::MarkerKind
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MessageKind {
    /// The human speaking, including voice/photo frames.
    Human,
    /// The agent's own final answer.
    Agent,
    /// A compaction marker that RESTARTS the window: the full-window summary,
    /// the hard truncation, the consolidation, and every full-window writer
    /// (RSI cycle seal, cron boundary). A reload may anchor here.
    CompactionRestart,
    /// A compaction DELTA SEGMENT: a frozen block appended to the window an
    /// earlier restart opened. A reload must NOT anchor here — it extends.
    CompactionDelta,
    /// A compaction the harness DECLINED to perform (loop guard, non-reducing
    /// brake, floor above the gate). Nothing was summarised, so the history
    /// above it is still live context and a reload must not anchor here.
    CompactionSuspended,
    /// Harness notice, nudge, continuation, time marker.
    Scaffold,
    /// Queued cross-session push.
    Push,
}

impl MessageKind {
    /// Stable lowercase storage text — the `messages.kind` column value.
    pub fn as_str(self) -> &'static str {
        match self {
            MessageKind::Human => "human",
            MessageKind::Agent => "agent",
            MessageKind::CompactionRestart => "compaction_restart",
            MessageKind::CompactionDelta => "compaction_delta",
            MessageKind::CompactionSuspended => "compaction_suspended",
            MessageKind::Scaffold => "scaffold",
            MessageKind::Push => "push",
        }
    }

    /// Inverse of [`Self::as_str`]. `None` for a `NULL` or unrecognised value.
    ///
    /// `from_str` and not a `FromStr` impl: the only caller is
    /// `Option::and_then` on a nullable column, where an unreadable value is a
    /// `None` rather than an error to propagate.
    ///
    /// `None` is the whole answer since #1308 step 4: a reader that meets a
    /// `NULL` (or unreadable) value classifies the row as nothing at all, never
    /// as text to sniff — `classify_row` returns `None`, and the SQL boundary
    /// scan does not select the row.
    ///
    /// The pre-#1308 `"compaction"` value is deliberately NOT here: one value
    /// covered all three marker kinds, so no answer it could give is the right
    /// one. `heal_messages_kind_granular` rewrites those rows to the granular
    /// kind `kind_of_legacy_parts` reads from their text, so no reader has to
    /// resolve the coarse value.
    #[allow(clippy::should_implement_trait)]
    pub fn from_str(s: &str) -> Option<Self> {
        match s {
            "human" => Some(MessageKind::Human),
            "agent" => Some(MessageKind::Agent),
            "compaction_restart" => Some(MessageKind::CompactionRestart),
            "compaction_delta" => Some(MessageKind::CompactionDelta),
            "compaction_suspended" => Some(MessageKind::CompactionSuspended),
            "scaffold" => Some(MessageKind::Scaffold),
            "push" => Some(MessageKind::Push),
            _ => None,
        }
    }

    /// The one convenience predicate. Consumers test the variant they care
    /// about; this is the only predicate added, so a caller cannot quietly
    /// invent a sixth reading of the column.
    pub fn is_human(self) -> bool {
        matches!(self, MessageKind::Human)
    }

    /// The `messages.role` this kind is stored under.
    ///
    /// Derived, never passed in: `role` is an ENCODING constraint (a
    /// mid-array `system` row 400s on Anthropic and is dropped by Gemini, so
    /// every synthetic row has to be `user`) and `kind` is what the row IS.
    /// Letting a writer supply both would let them contradict each other —
    /// `kind = Human` on an `assistant` row — which is the hole this column
    /// exists to close. The two writers that deliberately keep `role =
    /// "system"` go through `MessageService::create_system_scaffold`.
    pub fn storage_role(self) -> &'static str {
        match self {
            MessageKind::Human
            | MessageKind::CompactionRestart
            | MessageKind::CompactionDelta
            | MessageKind::CompactionSuspended
            | MessageKind::Scaffold
            | MessageKind::Push => "user",
            MessageKind::Agent => "assistant",
        }
    }
}

impl std::fmt::Display for MessageKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

// ─── Message ─────────────────────────────────────────────────────────────────

/// Message model
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Message {
    pub id: Uuid,
    pub session_id: Uuid,
    pub role: String,
    pub content: String,
    pub sequence: i32,
    pub created_at: DateTime<Utc>,
    /// Output tokens (completion) reported by the provider. For assistant
    /// messages this is `usage.completion_tokens` / `output_tokens`.
    pub token_count: Option<i64>,
    pub cost: Option<f64>,
    /// Server-reported prompt token count for the request that produced
    /// this assistant message (`usage.prompt_tokens` / `input_tokens`).
    /// Populated only on assistant rows; always `None` for user rows.
    /// Used as the authoritative "last known context size" on session load
    /// — no more tokenizing raw message content to estimate.
    pub input_tokens: Option<i64>,
    /// Tokens written to the provider's prompt cache (cache creation).
    /// Populated only on assistant rows; always `None` for user rows.
    pub cache_creation_tokens: Option<i64>,
    /// Tokens served from the provider's prompt cache (cache hits).
    /// Populated only on assistant rows; always `None` for user rows.
    pub cache_read_tokens: Option<i64>,
    /// Reasoning/thinking content for non-CLI providers (dialagram, custom
    /// OpenAI-compatible). Persisted separately from `content` so it
    /// survives restart and can be reconstructed as Ctrl+O expandable
    /// thinking blocks in the TUI. CLI providers store reasoning inline
    /// inside `content` as `<!-- reasoning -->` markers instead.
    pub thinking: Option<String>,
    /// Wall-clock seconds the turn took, measured from a monotonic clock and
    /// stamped at turn end (#964). Populated only on assistant rows.
    ///
    /// Stored rather than re-derived: the assistant row is created at turn
    /// START and updated in place, so its `created_at` matches the triggering
    /// user message and any timestamp subtraction collapses to zero.
    pub duration_secs: Option<i64>,
    /// The model identifier the backend actually served for this assistant
    /// message, when it reported one. `None` for historical rows and for
    /// user rows. Never replaces the session's requested model pair.
    pub resolved_model: Option<String>,
    /// What this row *is*, beyond its `role` (#1305) — the storage text of a
    /// [`MessageKind`] (`"human"`, `"compaction_restart"`, ...).
    ///
    /// `None` on every row written before the column existed, and on any row
    /// whose writer did not know: a reader resolves that with the legacy
    /// classifier, never by guessing `Human`. The column is a fact the writer
    /// records, not a derivation — `role` alone cannot express it, because
    /// every synthetic row has to be stored as `user`.
    pub kind: Option<String>,
}

impl Message {
    pub fn from_row(row: &rusqlite::Row) -> rusqlite::Result<Self> {
        Ok(Message {
            id: uuid_col(row, "id")?,
            session_id: uuid_col(row, "session_id")?,
            role: row.get("role")?,
            content: row.get("content")?,
            sequence: row.get("sequence")?,
            created_at: timestamp_col(row, "created_at")?,
            token_count: row.get("token_count")?,
            cost: row.get("cost")?,
            input_tokens: row.get("input_tokens").ok(),
            cache_creation_tokens: row.get("cache_creation_tokens").ok(),
            cache_read_tokens: row.get("cache_read_tokens").ok(),
            thinking: row.get("thinking").ok().flatten(),
            // `.ok()` so rows from before the column existed still load.
            duration_secs: row.get("duration_secs").ok().flatten(),
            resolved_model: row.get("resolved_model").ok().flatten(),
            // `.ok()` for the same reason as `duration_secs`: a row from a
            // schema that predates the column still loads, as `None`.
            kind: row.get("kind").ok().flatten(),
        })
    }

    /// Create a new message
    pub fn new(session_id: Uuid, role: String, content: String, sequence: i32) -> Self {
        Self {
            id: Uuid::new_v4(),
            session_id,
            role,
            content,
            sequence,
            created_at: Utc::now(),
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

    /// A row of `kind`, with the column text recorded.
    ///
    /// The kind is a REQUIRED argument on purpose: a constructor that
    /// defaulted it would let a new synthetic row ship unlabelled, which
    /// is the state the column exists to end. Use [`Self::new`] only for a
    /// genuinely unclassified row (a tool-result carrier, or a test fixture) —
    /// its `kind` stays `None`, and a reader classifies it as NO marker rather
    /// than falling back to a text sniff (#1308 step 4).
    pub fn with_kind(
        session_id: Uuid,
        role: String,
        content: String,
        sequence: i32,
        kind: MessageKind,
    ) -> Self {
        let mut msg = Self::new(session_id, role, content, sequence);
        msg.kind = Some(kind.as_str().to_string());
        msg
    }

    /// A row of `kind` whose `role` is DERIVED from it — the form the write
    /// funnel uses, so a writer cannot pair a kind with a contradictory role.
    ///
    /// `role` is an encoding constraint (a mid-array `system` row 400s on
    /// Anthropic and is dropped by Gemini, so every synthetic row has to be
    /// `user`) and `kind` is what the row IS. A writer that supplied both could
    /// contradict itself — `kind = Human` on an `assistant` row — which is the
    /// hole this column exists to close.
    pub fn of_kind(session_id: Uuid, content: String, sequence: i32, kind: MessageKind) -> Self {
        Self::with_kind(
            session_id,
            kind.storage_role().to_string(),
            content,
            sequence,
            kind,
        )
    }

    /// The human speaking.
    pub fn human(session_id: Uuid, content: String, sequence: i32) -> Self {
        Self::of_kind(session_id, content, sequence, MessageKind::Human)
    }

    /// The agent's own final answer. The row is created at turn start and
    /// updated in place, so `content` is empty here.
    pub fn agent(session_id: Uuid, sequence: i32) -> Self {
        Self::of_kind(session_id, String::new(), sequence, MessageKind::Agent)
    }

    /// A compaction marker that restarts the window (full-window summary,
    /// hard truncation, consolidation, /clear, RSI seal, cron boundary).
    /// Always stored as `user` — a mid-array `system` row is rejected by
    /// Anthropic and dropped by Gemini.
    pub fn compaction_restart(session_id: Uuid, content: String, sequence: i32) -> Self {
        Self::of_kind(
            session_id,
            content,
            sequence,
            MessageKind::CompactionRestart,
        )
    }

    /// A compaction delta segment: a frozen block appended to the window an
    /// earlier restart opened. Always `user`, same reason.
    pub fn compaction_delta(session_id: Uuid, content: String, sequence: i32) -> Self {
        Self::of_kind(session_id, content, sequence, MessageKind::CompactionDelta)
    }

    /// A compaction the harness declined to perform — nothing was summarised.
    /// Always `user`, same reason.
    pub fn compaction_suspended(session_id: Uuid, content: String, sequence: i32) -> Self {
        Self::of_kind(
            session_id,
            content,
            sequence,
            MessageKind::CompactionSuspended,
        )
    }

    /// A harness notice, nudge, continuation or time marker. Always `user`
    /// for the same encoding reason as [`Self::compaction_restart`].
    pub fn scaffold(session_id: Uuid, content: String, sequence: i32) -> Self {
        Self::of_kind(session_id, content, sequence, MessageKind::Scaffold)
    }

    /// A queued cross-session push. Always `user`, same reason.
    pub fn push(session_id: Uuid, content: String, sequence: i32) -> Self {
        Self::of_kind(session_id, content, sequence, MessageKind::Push)
    }

    /// The kind this row declares, if it declares one and the text is one we
    /// know. `None` means "no recorded kind" — never "human", and never "read
    /// the banner": nothing sniffs the text any more (#1308 step 4).
    pub fn kind_enum(&self) -> Option<MessageKind> {
        self.kind.as_deref().and_then(MessageKind::from_str)
    }
}

// ─── File ────────────────────────────────────────────────────────────────────

/// File model
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct File {
    pub id: Uuid,
    pub session_id: Uuid,
    pub path: std::path::PathBuf,
    pub content: Option<String>,
    pub size: Option<i64>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

impl File {
    pub fn from_row(row: &rusqlite::Row) -> rusqlite::Result<Self> {
        Ok(File {
            id: uuid_col(row, "id")?,
            session_id: uuid_col(row, "session_id")?,
            path: std::path::PathBuf::from(row.get::<_, String>("path")?),
            content: row.get("content")?,
            size: row.get("size").ok(),
            created_at: timestamp_col(row, "created_at")?,
            updated_at: timestamp_col(row, "updated_at")?,
        })
    }

    /// Create a new file record
    pub fn new(session_id: Uuid, path: std::path::PathBuf, content: Option<String>) -> Self {
        let now = Utc::now();
        Self {
            id: Uuid::new_v4(),
            session_id,
            path,
            content,
            size: None,
            created_at: now,
            updated_at: now,
        }
    }
}

// ─── Attachment ──────────────────────────────────────────────────────────────

/// Attachment model
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Attachment {
    pub id: Uuid,
    pub message_id: Uuid,
    #[serde(rename = "type")]
    pub attachment_type: String,
    pub mime_type: Option<String>,
    pub path: Option<std::path::PathBuf>,
    pub size_bytes: Option<i64>,
    pub created_at: DateTime<Utc>,
}

impl Attachment {
    pub fn from_row(row: &rusqlite::Row) -> rusqlite::Result<Self> {
        Ok(Attachment {
            id: uuid_col(row, "id")?,
            message_id: uuid_col(row, "message_id")?,
            attachment_type: row.get("attachment_type")?,
            mime_type: row.get("mime_type")?,
            path: row
                .get::<_, Option<String>>("path")?
                .map(std::path::PathBuf::from),
            size_bytes: row.get("size_bytes")?,
            created_at: timestamp_col(row, "created_at")?,
        })
    }
}

// ─── ToolExecution ───────────────────────────────────────────────────────────

/// Tool execution model
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolExecution {
    pub id: Uuid,
    pub message_id: Uuid,
    pub tool_name: String,
    /// JSON
    pub arguments: String,
    /// JSON
    pub result: Option<String>,
    /// The tool-level outcome, derived by
    /// [`tool_outcome_status`](crate::db::repository::tool_outcome_status):
    /// `"success"` (ran clean, or no process and the tool succeeded),
    /// `"nonzero"` (ran and returned a non-zero code, #938), or `"error"` (no
    /// process outcome and the tool failed). Rows written before the #938
    /// cutover may still read `"success"` beside a non-zero `exit_code` — they
    /// are append-only and deliberately not backfilled.
    pub status: String,
    pub approved_at: Option<DateTime<Utc>>,
    pub executed_at: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
}

impl ToolExecution {
    pub fn from_row(row: &rusqlite::Row) -> rusqlite::Result<Self> {
        Ok(ToolExecution {
            id: uuid_col(row, "id")?,
            message_id: uuid_col(row, "message_id")?,
            tool_name: row.get("tool_name")?,
            arguments: row.get("arguments")?,
            result: row.get("result")?,
            status: row.get("status")?,
            approved_at: opt_timestamp_col(row, "approved_at")?,
            executed_at: opt_timestamp_col(row, "executed_at")?,
            created_at: timestamp_col(row, "created_at")?,
        })
    }
}

// ─── ChannelMessage ──────────────────────────────────────────────────────────

/// Sender id the bot's OWN outgoing rows carry (via `send::record_outgoing`
/// and the channel delivery paths). The #33 boot classifier keys on this:
/// last topic message from anything else = interrupted turn; from this id =
/// the bot already replied, log only.
pub const BOT_SENDER_ID: &str = "bot:opencrabs";

/// Ship-plane marker for a bot bubble delivered on the rich-MARKDOWN plane
/// (#908): `sendRichMessage` with `rich_message.markdown`. It is the only
/// plane whose stored content is the exact body a re-edit can re-send, which
/// is what makes the row a legal cross-turn glue target (#91). Written by the
/// Telegram delivery path at send time; read by
/// `ChannelMessageRepository::last_bot_rich_md`. Both sides bind this constant
/// so the literal cannot drift out of the lookup.
pub const SHIP_PLANE_RICH_MD: &str = "rich-md";

/// Channel message model — passive capture of messages from channel platforms
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChannelMessage {
    pub id: Uuid,
    pub channel: String,
    pub channel_chat_id: String,
    pub channel_chat_name: Option<String>,
    pub sender_id: String,
    pub sender_name: String,
    pub content: String,
    pub message_type: String,
    pub platform_message_id: Option<String>,
    pub created_at: DateTime<Utc>,
    pub thread_id: Option<String>,
    pub topic_name: Option<String>,
    /// Plane the bot shipped this message on (#91): Some("rich-md") marks a
    /// rich-markdown bubble — the only glue target whose stored content is
    /// the exact shipped body a re-edit can re-send. NULL = classic or a
    /// row written before the marker existed.
    pub ship_plane: Option<String>,
}

impl ChannelMessage {
    pub fn from_row(row: &rusqlite::Row) -> rusqlite::Result<Self> {
        Ok(ChannelMessage {
            id: uuid_col(row, "id")?,
            channel: row.get("channel")?,
            channel_chat_id: row.get("channel_chat_id")?,
            channel_chat_name: row.get("channel_chat_name")?,
            sender_id: row.get("sender_id")?,
            sender_name: row.get("sender_name")?,
            content: row.get("content")?,
            message_type: row.get("message_type")?,
            platform_message_id: row.get("platform_message_id")?,
            created_at: timestamp_col(row, "created_at")?,
            thread_id: row.get("thread_id").unwrap_or(None),
            topic_name: row.get("topic_name").unwrap_or(None),
            ship_plane: row.get("ship_plane").unwrap_or(None),
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub fn new(
        channel: String,
        channel_chat_id: String,
        channel_chat_name: Option<String>,
        sender_id: String,
        sender_name: String,
        content: String,
        message_type: String,
        platform_message_id: Option<String>,
    ) -> Self {
        Self {
            id: Uuid::new_v4(),
            channel,
            channel_chat_id,
            channel_chat_name,
            sender_id,
            sender_name,
            content,
            message_type,
            platform_message_id,
            created_at: Utc::now(),
            thread_id: None,
            topic_name: None,
            ship_plane: None,
        }
    }

    /// Set thread/topic context for forum-aware messages (e.g. Telegram topics)
    pub fn with_thread(mut self, thread_id: Option<String>, topic_name: Option<String>) -> Self {
        self.thread_id = thread_id;
        self.topic_name = topic_name;
        self
    }

    /// Mark the plane this bot message shipped on (#91). Only rich-markdown
    /// sends carry a marker today — it is what makes the row a legal
    /// cross-turn glue target.
    pub fn with_ship_plane(mut self, ship_plane: Option<String>) -> Self {
        self.ship_plane = ship_plane;
        self
    }
}

// ─── CronJob ─────────────────────────────────────────────────────────────────

/// Cron job model — a scheduled isolated session
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CronJob {
    pub id: Uuid,
    pub name: String,
    pub cron_expr: String,
    pub timezone: String,
    pub prompt: String,
    pub provider: Option<String>,
    pub model: Option<String>,
    pub thinking: String,
    pub auto_approve: bool,
    pub deliver_to: Option<String>,
    pub deliver_api_key: Option<String>,
    pub enabled: bool,
    pub last_run_at: Option<DateTime<Utc>>,
    pub next_run_at: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    /// Profile this job was created in. `None` = legacy job created before
    /// profile stamping (scheduler runs it anywhere). Newly created jobs store
    /// the active profile name, or the literal `"default"` for the base
    /// profile, so the scheduler refuses to run them under another profile's
    /// brain/config/tools (#182).
    pub profile_name: Option<String>,
    /// Optional shell command to run as a pre-flight probe.
    pub trigger_cmd: Option<String>,
    /// Condition for the trigger to fire: "non_empty" (default), "exit_non_zero", "always".
    pub trigger_on: Option<String>,
    /// If true and deliver_to resolves to a session, sets the active goal in that session.
    pub set_goal: bool,
    /// Template for formatting goal/notification from trigger output.
    pub goal_template: Option<String>,
    /// One-shot retirement flag (#544): when true, the dispatch-time schedule
    /// advance (the same UPDATE that moves `next_run_at`) also sets
    /// `enabled = 0`, so a spent one-shot reads disabled instead of staying
    /// armed until the same date next year.
    pub run_once: bool,
    /// Whether the harness posts this job's turn output to `deliver_to` (#969).
    ///
    /// Two values, and they mean different things from "may this turn send?":
    ///
    /// - `"always"` (default) — the scheduler posts the turn's final text (and
    ///   an agent error) to every `deliver_to` target, wrapped in the
    ///   `⏰ **Cron: <name>**` envelope.
    /// - `"silent"` — the scheduler posts NOTHING on its own. The turn still
    ///   holds the `deliver_to` send permission (a `silent` job may call
    ///   `telegram_send` itself), so `silent` is not the same as a job with no
    ///   `deliver_to`: it splits send permission from harness auto-delivery
    ///   instead of removing both.
    ///
    /// Every pre-#969 row and every caller that does not set it reads
    /// `"always"`, so behaviour is unchanged by default.
    pub deliver_mode: String,
}

impl CronJob {
    pub fn from_row(row: &rusqlite::Row) -> rusqlite::Result<Self> {
        Ok(CronJob {
            id: uuid_col(row, "id")?,
            name: text_or_blob_col(row, "name")?,
            cron_expr: text_or_blob_col(row, "cron_expr")?,
            timezone: text_or_blob_col(row, "timezone")?,
            // `prompt` was the column that surfaced the bug — earlier
            // sqlx-era inserts stored it as BLOB on 4 of 7 rows.
            // `text_or_blob_col` handles either storage class; covers
            // the other free-form TEXT columns defensively.
            prompt: text_or_blob_col(row, "prompt")?,
            provider: row.get("provider")?,
            model: row.get("model")?,
            thinking: text_or_blob_col(row, "thinking")?,
            auto_approve: row.get::<_, i32>("auto_approve")? != 0,
            deliver_to: row.get("deliver_to")?,
            deliver_api_key: row.get("deliver_api_key")?,
            enabled: row.get::<_, i32>("enabled")? != 0,
            last_run_at: opt_rfc3339_col(row, "last_run_at")?,
            next_run_at: opt_rfc3339_col(row, "next_run_at")?,
            created_at: rfc3339_col(row, "created_at")?,
            updated_at: rfc3339_col(row, "updated_at")?,
            profile_name: row.get("profile_name")?,
            trigger_cmd: row.get("trigger_cmd").unwrap_or(None),
            trigger_on: row.get("trigger_on").unwrap_or(None),
            set_goal: row
                .get::<_, Option<i32>>("set_goal")
                .unwrap_or(None)
                .unwrap_or(0)
                != 0,
            goal_template: row.get("goal_template").unwrap_or(None),
            run_once: row
                .get::<_, Option<i32>>("run_once")
                .unwrap_or(None)
                .unwrap_or(0)
                != 0,
            // #969 — same defensive shape as `run_once` / `set_goal` above: a
            // row read before the heal has added the column must not hard-fail
            // the whole list query, and an absent value means `always`.
            deliver_mode: row
                .get::<_, Option<String>>("deliver_mode")
                .unwrap_or(None)
                .unwrap_or_else(|| "always".to_string()),
        })
    }

    /// Whether the harness posts this job's turn output itself (#969).
    ///
    /// The ONE predicate the three scheduler delivery arms share. A `silent`
    /// job keeps its `deliver_to` send scope — it simply does not get the
    /// envelope-wrapped auto-post on top of whatever it chose to send.
    ///
    /// It also selects the delivery envelope's arm (#1042): the turn is told
    /// what will actually happen to its output, so a `silent` job reads "the
    /// harness posts nothing, send it yourself" instead of the auto-delivery
    /// promise it cannot keep.
    pub fn delivers_result(&self) -> bool {
        self.deliver_mode != "silent"
    }

    #[allow(clippy::too_many_arguments)]
    pub fn new(
        name: String,
        cron_expr: String,
        timezone: String,
        prompt: String,
        provider: Option<String>,
        model: Option<String>,
        thinking: String,
        auto_approve: bool,
        deliver_to: Option<String>,
        deliver_api_key: Option<String>,
    ) -> Self {
        Self::new_with_trigger(
            name,
            cron_expr,
            timezone,
            prompt,
            provider,
            model,
            thinking,
            auto_approve,
            deliver_to,
            deliver_api_key,
            None,
            None,
            false,
            None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn new_with_trigger(
        name: String,
        cron_expr: String,
        timezone: String,
        prompt: String,
        provider: Option<String>,
        model: Option<String>,
        thinking: String,
        auto_approve: bool,
        deliver_to: Option<String>,
        deliver_api_key: Option<String>,
        trigger_cmd: Option<String>,
        trigger_on: Option<String>,
        set_goal: bool,
        goal_template: Option<String>,
    ) -> Self {
        let now = Utc::now();
        Self {
            id: Uuid::new_v4(),
            name,
            cron_expr,
            timezone,
            prompt,
            provider,
            model,
            thinking,
            auto_approve,
            deliver_to,
            deliver_api_key,
            enabled: true,
            last_run_at: None,
            next_run_at: None,
            created_at: now,
            updated_at: now,
            // Stamp the profile this job is born into. The base profile is
            // stored as the literal "default" (not None) so the scheduler can
            // enforce the match. Only legacy pre-stamping rows stay NULL.
            // current_profile_name() reads the task-local profile, so a job
            // created while running inside a foreign profile's scope is
            // attributed to that profile, not the process global.
            profile_name: Some(crate::config::profile::current_profile_name()),
            trigger_cmd,
            trigger_on: trigger_on.or_else(|| Some("non_empty".to_string())),
            set_goal,
            goal_template,
            // run_once is set by the caller after construction, the same way
            // cron_manage sets next_run_at (#544), so this ctor keeps its arity.
            run_once: false,
            // #969: like run_once, not a constructor param — callers that want
            // a silent job set it after construction. `always` is the default so
            // every existing caller keeps posting exactly as it did.
            deliver_mode: "always".to_string(),
        }
    }
}

// ─── CronJobRun ──────────────────────────────────────────────────────────────

/// A single execution record for a cron job.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CronJobRun {
    pub id: Uuid,
    pub job_id: Uuid,
    pub job_name: String,
    pub status: String, // "running", "success", "error", "interrupted"
    pub content: Option<String>,
    pub error: Option<String>,
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub cost: f64,
    pub provider: Option<String>,
    pub model: Option<String>,
    pub started_at: DateTime<Utc>,
    pub completed_at: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
}

impl CronJobRun {
    pub fn from_row(row: &rusqlite::Row) -> rusqlite::Result<Self> {
        Ok(CronJobRun {
            id: uuid_col(row, "id")?,
            job_id: uuid_col(row, "job_id")?,
            job_name: row.get("job_name")?,
            status: row.get("status")?,
            content: row.get("content")?,
            error: row.get("error")?,
            input_tokens: row.get("input_tokens")?,
            output_tokens: row.get("output_tokens")?,
            cost: row.get("cost")?,
            provider: row.get("provider")?,
            model: row.get("model")?,
            started_at: rfc3339_col(row, "started_at")?,
            completed_at: opt_rfc3339_col(row, "completed_at")?,
            created_at: rfc3339_col(row, "created_at")?,
        })
    }

    pub fn new_running(
        job_id: Uuid,
        job_name: String,
        provider: Option<String>,
        model: Option<String>,
    ) -> Self {
        let now = Utc::now();
        Self {
            id: Uuid::new_v4(),
            job_id,
            job_name,
            status: "running".to_string(),
            content: None,
            error: None,
            input_tokens: 0,
            output_tokens: 0,
            cost: 0.0,
            provider,
            model,
            started_at: now,
            completed_at: None,
            created_at: now,
        }
    }
}

// ─── FeedbackEntry ──────────────────────────────────────────────────────────

/// Feedback ledger entry — append-only observations for recursive self-improvement.
///
/// Records tool outcomes, user corrections, provider errors, and performance
/// signals. Consumed by the feedback_analyze and self_improve tools.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FeedbackEntry {
    pub id: i64,
    pub session_id: String,
    pub event_type: String,
    pub dimension: String,
    pub value: f64,
    pub metadata: Option<String>,
    pub created_at: DateTime<Utc>,
}

impl FeedbackEntry {
    pub fn from_row(row: &rusqlite::Row) -> rusqlite::Result<Self> {
        Ok(FeedbackEntry {
            id: row.get("id")?,
            session_id: row.get("session_id")?,
            event_type: row.get("event_type")?,
            dimension: row.get("dimension")?,
            value: row.get("value")?,
            metadata: row.get("metadata")?,
            created_at: rfc3339_col(row, "created_at")?,
        })
    }
}

// ─── GoalState ─────────────────────────────────────────────────────────────

/// Goal state model — tracks an autonomous goal per session.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GoalState {
    pub id: Uuid,
    pub session_id: Uuid,
    pub goal_text: String,
    /// "active", "paused", "completed", "failed"
    pub state: String,
    pub turns_used: i32,
    pub max_turns: i32,
    pub consecutive_parse_failures: i32,
    /// Consecutive `UNCERTAIN` verdicts (#299). At
    /// `MAX_CONSECUTIVE_UNCERTAIN` the goal parks as `paused` naming the
    /// exhausted evidence budget, instead of burning the whole turn budget.
    pub consecutive_uncertain: i32,
    /// JSON array of the goal's declared, checkable criteria (#299).
    /// `None`/empty means no criteria were declared, which caps the aggregate
    /// verdict at `UNCERTAIN` — with nothing to prove, "done" is never
    /// `VERIFIED`.
    pub criteria: Option<String>,
    /// JSON array of the judge's most recent per-criterion evaluations
    /// (#299), as `{id, criterion, status, evidence}` entries. Written on
    /// every verdict so `goal_manage status` can report each criterion's
    /// outcome without re-invoking the model.
    pub criterion_evaluations: Option<String>,
    pub judge_verdict: Option<String>,
    pub judge_reason: Option<String>,
    pub channel: Option<String>,
    pub channel_chat_id: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

impl GoalState {
    pub fn from_row(row: &rusqlite::Row) -> rusqlite::Result<Self> {
        Ok(GoalState {
            id: uuid_col(row, "id")?,
            session_id: uuid_col(row, "session_id")?,
            goal_text: row.get("goal_text")?,
            state: row.get("state")?,
            turns_used: row.get("turns_used")?,
            max_turns: row.get("max_turns")?,
            consecutive_parse_failures: row.get("consecutive_parse_failures")?,
            consecutive_uncertain: row.get("consecutive_uncertain")?,
            criteria: row.get("criteria")?,
            criterion_evaluations: row.get("criterion_evaluations")?,
            judge_verdict: row.get("judge_verdict")?,
            judge_reason: row.get("judge_reason")?,
            channel: row.get("channel")?,
            channel_chat_id: row.get("channel_chat_id")?,
            created_at: row.get("created_at")?,
            updated_at: row.get("updated_at")?,
        })
    }

    pub fn new(
        session_id: Uuid,
        goal_text: String,
        channel: Option<String>,
        channel_chat_id: Option<String>,
        max_turns: Option<u32>,
    ) -> Self {
        let now = Utc::now().to_rfc3339();
        Self {
            id: Uuid::new_v4(),
            session_id,
            goal_text,
            state: "active".to_string(),
            turns_used: 0,
            max_turns: max_turns.unwrap_or(20) as i32,
            consecutive_parse_failures: 0,
            consecutive_uncertain: 0,
            criteria: None,
            criterion_evaluations: None,
            judge_verdict: None,
            judge_reason: None,
            channel,
            channel_chat_id,
            created_at: now.clone(),
            updated_at: now,
        }
    }
}
