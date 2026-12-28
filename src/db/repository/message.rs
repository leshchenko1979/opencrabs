//! Message Repository
//!
//! Database operations for messages.
//!
//! # Two kinds of "recent" — never one
//!
//! Reading the tail of a session means one of two different things, and
//! conflating them is how the compaction boundary predicate grew three copies:
//!
//! - [`CompactionWindow`] is an **AgentWindow**: what the agent's context
//!   assembly may see. It is BOUNDARY-ANCHORED — it starts at the newest
//!   restart marker — and [`MessageRepository::load_compaction_window`] is its
//!   only producer, so the window and the predicate that anchors it cannot
//!   disagree.
//! - [`MessageRepository::find_recent_by_session`],
//!   [`MessageRepository::get_last_message`],
//!   [`MessageRepository::get_last_assistant_message`] and
//!   [`MessageRepository::last_assistant_input_tokens`] are a **DbRecent**: the
//!   raw tail of the table, with no boundary and no compaction knowledge.
//!   Session search, the TUI and channel reply-context recovery read this;
//!   context assembly must not.
//!
//! Both order by `rowid` — insertion order — never by `sequence`.
//! `next_sequence_for_session` hands out `MAX(sequence) + 1` (it used to be
//! `count(*) + 1`), so a delete lets a later insert land on an earlier number
//! and a reader keyed on `sequence` then returns a stale row; a reader that
//! also carries a `LIMIT` drops a genuinely recent one instead of merely
//! reordering it.

use crate::brain::agent::compaction_boundary::MarkerKind;
use crate::brain::agent::stamp_repair::reconcile_done_next_stamp;
use crate::db::Pool;
use crate::db::database::interact_err;
use crate::db::models::Message;
use crate::db::retry::{write_retry_config, write_with_retry};
use anyhow::{Context, Result};
use rusqlite::params;
use uuid::Uuid;

/// The tail a session reload may see, plus what anchored it.
///
/// Returned by [`MessageRepository::load_compaction_window`] so every caller
/// reads the window and its provenance from ONE query instead of re-deriving
/// either (#987).
#[derive(Debug, Clone)]
pub struct CompactionWindow {
    /// Every row at or after the boundary, oldest-first — the whole session
    /// when it has never been compacted.
    pub messages: Vec<Message>,
    /// The session's total row count, so a caller can report how much the
    /// boundary skipped.
    pub total_rows: usize,
    /// The marker row the window starts at, `None` when the session has no
    /// boundary.
    pub boundary: Option<BoundaryMeta>,
}

impl CompactionWindow {
    /// Rows the boundary excluded from the window.
    pub fn excluded_rows(&self) -> usize {
        self.total_rows.saturating_sub(self.messages.len())
    }
}

/// The compaction marker row a window starts at.
#[derive(Debug, Clone, Copy)]
pub struct BoundaryMeta {
    /// The marker row's id, so a log or an issue can name the exact row.
    pub message_id: Uuid,
    /// Insertion-order key the tail predicate uses (`rowid`, never `sequence`).
    pub rowid: i64,
    /// Which banner the row carries — always
    /// [`MarkerKind::Restart`] today, since only a restart anchors a window.
    pub kind: MarkerKind,
}

/// Repository for message operations
#[derive(Clone)]
pub struct MessageRepository {
    pool: Pool,
}

/// The one definition of "which row anchors a reload": the largest `rowid`
/// among the `role` rows whose recorded `messages.kind` is a
/// [`MarkerKind::Restart`].
///
/// Both [`MessageRepository::load_compaction_window`] (which needs the tail
/// too) and [`MessageRepository::latest_boundary_rowid`] (which needs
/// the anchor alone) go through this, so the window and the bare anchor cannot
/// answer differently. The answer comes from the `kind` column alone (#1308):
/// a row that carries a banner carries the kind its writer recorded, so no
/// candidate's content is read — not even its head.
///
/// A NULL `kind` is not a candidate: `create_tool_result_row` is the one NULL
/// producer left, and a tool-result carrier is classified by its BLOCK SHAPE,
/// never by its flattened text — exactly as [`classify_row`] answers `None`
/// for it.
///
/// [`classify_row`]: crate::brain::agent::compaction_boundary::classify_row
/// [`BoundarySpec`]: crate::brain::agent::compaction_boundary::BoundarySpec
fn scan_boundary(
    conn: &rusqlite::Connection,
    sid: &str,
    role: &str,
) -> rusqlite::Result<Option<BoundaryMeta>> {
    use crate::brain::agent::compaction_boundary::MarkerKind;
    use crate::db::models::MessageKind;

    // Candidates: a recorded compaction kind. The kind column is the whole
    // answer — #1308 — so no content is projected and no banner is read: the
    // query touches the row's metadata, not a summary body.
    let mut stmt = conn.prepare_cached(
        "SELECT rowid, id, kind FROM messages \
         WHERE session_id = ?1 AND role = ?2 AND kind IN (?3, ?4, ?5) \
         ORDER BY rowid ASC",
    )?;
    let candidates = stmt.query_map(
        params![
            sid,
            role,
            MessageKind::CompactionRestart.as_str(),
            MessageKind::CompactionDelta.as_str(),
            MessageKind::CompactionSuspended.as_str(),
        ],
        |r| {
            let kind: Option<String> = r.get("kind")?;
            Ok((
                r.get::<_, i64>("rowid")?,
                crate::db::models::uuid_col(r, "id")?,
                kind.as_deref().and_then(MessageKind::from_str),
            ))
        },
    )?;

    // Last restart wins: `rposition` over an ascending walk, so a later row
    // always replaces an earlier one.
    let mut boundary: Option<BoundaryMeta> = None;
    for candidate in candidates {
        let (rowid, message_id, recorded) = candidate?;
        // The same rule `classify_row` applies in memory: the recorded kind is
        // the answer, and nothing else — the `WHERE` clause already narrowed
        // the set to the three compaction kinds, so this is a total
        // expression over what came back and no banner is read.
        let marker = recorded.and_then(MarkerKind::from_recorded_kind);
        if marker == Some(MarkerKind::Restart) {
            boundary = Some(BoundaryMeta {
                message_id,
                rowid,
                kind: MarkerKind::Restart,
            });
        }
    }
    Ok(boundary)
}

impl MessageRepository {
    /// Create a new message repository
    pub fn new(pool: Pool) -> Self {
        Self { pool }
    }

    /// Find message by ID
    pub async fn find_by_id(&self, id: Uuid) -> Result<Option<Message>> {
        let id_str = id.to_string();
        self.pool
            .get()
            .await
            .context("Failed to get connection")?
            .interact(move |conn| {
                conn.prepare_cached("SELECT * FROM messages WHERE id = ?1")?
                    .query_row(params![id_str], Message::from_row)
                    .optional()
            })
            .await
            .map_err(interact_err)?
            .context("Failed to find message")
    }

    /// Find all messages for a session
    pub async fn find_by_session(&self, session_id: Uuid) -> Result<Vec<Message>> {
        let sid = session_id.to_string();
        self.pool
            .get()
            .await
            .context("Failed to get connection")?
            .interact(move |conn| {
                let mut stmt = conn.prepare_cached(
                    "SELECT * FROM messages WHERE session_id = ?1 ORDER BY rowid ASC",
                )?;
                let rows = stmt.query_map(params![sid], Message::from_row)?;
                rows.collect::<std::result::Result<Vec<_>, _>>()
            })
            .await
            .map_err(interact_err)?
            .context("Failed to find messages by session")
    }

    /// Find the most recent `limit` messages for a session, oldest-first.
    ///
    /// Unlike [`find_by_session`], this pushes the LIMIT into SQL so reading
    /// the tail of a huge session costs `limit` rows instead of the whole
    /// history. The DESC scan is reversed in Rust to restore chronological
    /// order.
    ///
    /// "Most recent" is INSERTION order (`rowid`), not `sequence`: sequence
    /// numbers are reused after a delete, so a `sequence DESC` window can push
    /// a genuinely recent row out of the LIMIT entirely — not merely misorder
    /// it. This is a DbRecent (raw tail), not an AgentWindow; see the module
    /// docs.
    pub async fn find_recent_by_session(
        &self,
        session_id: Uuid,
        limit: usize,
    ) -> Result<Vec<Message>> {
        let sid = session_id.to_string();
        let limit = limit as i64;
        let mut messages = self
            .pool
            .get()
            .await
            .context("Failed to get connection")?
            .interact(move |conn| {
                let mut stmt = conn.prepare_cached(
                    "SELECT * FROM messages WHERE session_id = ?1 \
                     ORDER BY rowid DESC LIMIT ?2",
                )?;
                let rows = stmt.query_map(params![sid, limit], Message::from_row)?;
                rows.collect::<std::result::Result<Vec<_>, _>>()
            })
            .await
            .map_err(interact_err)?
            .context("Failed to find recent messages by session")?;
        messages.reverse();
        Ok(messages)
    }

    /// The newest restart marker's `rowid` for a session, `None` when the
    /// session has never been compacted (#1023).
    ///
    /// This is the boundary's IDENTITY, and it is the witness the idle-apply
    /// guard compares across a summariser's lifetime. `messages` is
    /// append-only by design, so a boundary that still sits on the same row
    /// proves the window the summariser read is untouched: every row it saw is
    /// still there, in the same order, and only rows APPENDED after spawn can
    /// differ — which the summary never described and does not need to.
    ///
    /// Deliberately lighter than [`Self::load_compaction_window`]: the spawn
    /// path runs this once per compaction and has no use for the tail, so it
    /// reads only the marker candidates' metadata. Same predicate, same query,
    /// same column — both go through [`scan_boundary`], so "which row
    /// anchors a reload" keeps exactly one definition.
    pub async fn latest_boundary_rowid(
        &self,
        session_id: Uuid,
        spec: &crate::brain::agent::compaction_boundary::BoundarySpec,
    ) -> Result<Option<i64>> {
        let sid = session_id.to_string();
        let role = spec.role.to_string();
        let boundary = self
            .pool
            .get()
            .await
            .context("Failed to get connection")?
            .interact(move |conn| -> rusqlite::Result<Option<BoundaryMeta>> {
                scan_boundary(conn, &sid, &role)
            })
            .await
            .map_err(interact_err)?
            .context("Failed to read the compaction boundary")?;
        Ok(boundary.map(|meta| meta.rowid))
    }

    /// Load a session's compaction window: the tail a reload may see, the
    /// session's total row count, and which row (if any) anchored the window.
    ///
    /// One implementation of the boundary rule (#987). The answer comes from
    /// the `messages.kind` column alone (#1308): a row that carries a banner
    /// carries the kind its writer recorded, so the `WHERE` clause and the
    /// in-memory trim cannot drift into two half-rules and no candidate's
    /// content is read. Reading the tail of a 15,000-message session still
    /// costs the tail, not the history (#854).
    ///
    /// The boundary is the newest row that RESTARTS history — the largest
    /// `rowid` among restart markers. Delta segments extend the window their
    /// restart opened and suspended rows summarised nothing at all, so neither
    /// anchors it; [`BoundarySpec`] documents the vocabulary.
    ///
    /// `rowid` is authoritative, not `sequence`: `MessageService::
    /// get_next_sequence` used to assign `count(*) + 1`, so deletes let a later
    /// insert reuse an earlier `sequence` and an `ORDER BY sequence DESC`
    /// boundary picked a stale marker while the tail predicate
    /// `sequence > boundary` dropped every newer row (`rowid` larger but
    /// `sequence` smaller). [`Self::find_by_session`] is `ORDER BY rowid ASC`,
    /// so the in-memory trim agrees with this query row for row.
    ///
    /// [`BoundarySpec`]: crate::brain::agent::compaction_boundary::BoundarySpec
    pub async fn load_compaction_window(
        &self,
        session_id: Uuid,
        spec: &crate::brain::agent::compaction_boundary::BoundarySpec,
    ) -> Result<CompactionWindow> {
        let sid = session_id.to_string();
        let role = spec.role.to_string();
        let (boundary, mut rows, total) = self
            .pool
            .get()
            .await
            .context("Failed to get connection")?
            // The closure's error type is pinned: two crates provide
            // `From<rusqlite::Error>` (the crate's own error and
            // `rusqlite_migration`), so an unannotated `Ok(..)` leaves `E`
            // ambiguous at the tail.
            .interact(
                move |conn| -> rusqlite::Result<(Option<BoundaryMeta>, Vec<Message>, usize)> {
                    let boundary = scan_boundary(conn, &sid, &role)?;

                    let total: i64 = conn
                        .prepare_cached("SELECT COUNT(*) FROM messages WHERE session_id = ?1")?
                        .query_row(params![sid], |r| r.get(0))?;

                    let rows = match boundary.as_ref() {
                        // No boundary: the whole session is the window.
                        None => {
                            let mut stmt = conn.prepare_cached(
                                "SELECT * FROM messages WHERE session_id = ?1 ORDER BY rowid ASC",
                            )?;
                            let rows = stmt.query_map(params![sid], Message::from_row)?;
                            rows.collect::<std::result::Result<Vec<_>, _>>()?
                        }
                        Some(meta) => {
                            let mut stmt = conn.prepare_cached(
                                "SELECT * FROM messages WHERE session_id = ?1 \
                                   AND rowid >= ?2 \
                                 ORDER BY rowid ASC",
                            )?;
                            let rows =
                                stmt.query_map(params![sid, meta.rowid], Message::from_row)?;
                            rows.collect::<std::result::Result<Vec<_>, _>>()?
                        }
                    };

                    Ok((boundary, rows, total as usize))
                },
            )
            .await
            .map_err(interact_err)?
            .context("Failed to load the compaction window")?;

        // #1311: a stored marker must not be resumable in the self-cancelling
        // shape the summariser used to write (`next: none — deliver the final
        // report`). #1295 put the repair on the WRITE path only, so every
        // marker already in the store was still read raw — and the incident it
        // was filed for is a RESUME of a two-day-old marker, which never passes
        // through an apply. Repaired here, at the one seam all three consumers
        // (the channel turn, the tool loop, the group-history dedup) read
        // through, so no consumer needs to know the rule.
        //
        // In memory only: the row on disk keeps its original bytes, so this is
        // idempotent across reloads and a repair that turns out to be wrong
        // cannot bake itself into the store.
        let repaired = Self::repair_loaded_marker_stamps(&mut rows);
        if repaired > 0 {
            tracing::info!(
                repaired_markers = repaired,
                tail_rows = rows.len(),
                "Compaction (#1311): repaired a self-cancelling next-stamp on a loaded marker"
            );
        }

        let window = CompactionWindow {
            messages: rows,
            total_rows: total,
            boundary,
        };

        // One line per load, so a reload's provenance is visible without
        // re-deriving it: which row anchored the window, and how much it
        // skipped. A session that has never been compacted logs at debug —
        // there is no boundary to report and this runs on every turn.
        match window.boundary {
            Some(meta) => tracing::info!(
                boundary_rowid = meta.rowid,
                boundary_message_id = %meta.message_id,
                marker_kind = meta.kind.as_str(),
                tail_rows = window.messages.len(),
                total_rows = window.total_rows,
                excluded_rows = window.excluded_rows(),
                "Compaction window loaded"
            ),
            None => tracing::debug!(
                marker_kind = "none",
                tail_rows = window.messages.len(),
                total_rows = window.total_rows,
                "Compaction window loaded"
            ),
        }

        Ok(window)
    }

    /// Repair the self-cancelling `next:` stamp on every MARKER row in a loaded
    /// window (#1311, #1295).
    ///
    /// Only a marker is touched, and the test is [`classify_row`]'s — the same
    /// column-driven predicate that decides what may anchor a reload — so a user
    /// message that happens to contain a `PROGRESS:` line is never rewritten.
    /// That matters: this pass runs on every load, and a repair that reached
    /// ordinary conversation would edit the user's own words.
    ///
    /// In memory only: the row on disk keeps its original bytes. The document is
    /// re-derived on every load, so a repair that turns out to be wrong cannot
    /// bake itself into the store, and the pass is idempotent by construction —
    /// the repaired line carries no `none —` prefix to match again.
    ///
    /// Returns how many rows changed, which is what the log line reports.
    fn repair_loaded_marker_stamps(rows: &mut [Message]) -> usize {
        use crate::brain::agent::compaction_boundary::classify_row;

        let mut repaired = 0usize;
        for row in rows.iter_mut() {
            if classify_row(row).is_none() {
                continue;
            }
            let fixed = reconcile_done_next_stamp(&row.content);
            if fixed != row.content {
                row.content = fixed;
                repaired += 1;
            }
        }
        repaired
    }

    /// Create a new message
    pub async fn create(&self, message: &Message) -> Result<()> {
        let m = message.clone();
        write_with_retry(&self.pool, &write_retry_config(), move |conn| {
            conn.execute(
                "INSERT INTO messages (id, session_id, role, content, sequence,
                                         created_at, token_count, cost, input_tokens,
                                         cache_creation_tokens, cache_read_tokens, thinking,
                                         duration_secs, resolved_model, kind)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15)",
                params![
                    m.id.to_string(),
                    m.session_id.to_string(),
                    m.role,
                    m.content,
                    m.sequence,
                    m.created_at.timestamp(),
                    m.token_count,
                    m.cost,
                    m.input_tokens,
                    m.cache_creation_tokens,
                    m.cache_read_tokens,
                    m.thinking,
                    m.duration_secs,
                    m.resolved_model,
                    m.kind,
                ],
            )?;

            // Touch session's updated_at so /sessions sorts by last interaction
            conn.execute(
                "UPDATE sessions SET updated_at = ?1 WHERE id = ?2",
                params![m.created_at.timestamp(), m.session_id.to_string()],
            )
        })
        .await
        .context("Failed to create message")?;

        tracing::debug!(
            "Created message: {} in session: {}",
            message.id,
            message.session_id
        );
        Ok(())
    }

    /// Update an existing message
    pub async fn update(&self, message: &Message) -> Result<()> {
        let m = message.clone();
        write_with_retry(&self.pool, &write_retry_config(), move |conn| {
            conn.execute(
                "UPDATE messages
                     SET content = ?1, token_count = ?2, cost = ?3, input_tokens = ?4,
                         cache_creation_tokens = ?5, cache_read_tokens = ?6, thinking = ?7,
                         duration_secs = ?8, resolved_model = ?9, kind = ?10
                     WHERE id = ?11",
                params![
                    m.content,
                    m.token_count,
                    m.cost,
                    m.input_tokens,
                    m.cache_creation_tokens,
                    m.cache_read_tokens,
                    m.thinking,
                    m.duration_secs,
                    m.resolved_model,
                    m.kind,
                    m.id.to_string()
                ],
            )
        })
        .await
        .context("Failed to update message")?;

        tracing::debug!("Updated message: {}", message.id);
        Ok(())
    }

    /// Fetch the server-reported `input_tokens` from the most recent
    /// assistant message in a session that has one set. Returns `None`
    /// when the session has no assistant responses yet (first turn, or
    /// a fresh session where every assistant row is still streaming).
    /// Used on session load as the authoritative "last known context
    /// size" — no need to tokenize raw content to guess.
    ///
    /// "Most recent" is insertion order (`rowid`), not `sequence`: a reused
    /// sequence after a delete would otherwise restore a stale context size.
    pub async fn last_assistant_input_tokens(&self, session_id: Uuid) -> Result<Option<i32>> {
        let sid = session_id.to_string();
        let tokens = self
            .pool
            .get()
            .await
            .context("Failed to get connection")?
            .interact(move |conn| {
                conn.query_row(
                    "SELECT input_tokens FROM messages \
                     WHERE session_id = ?1 AND role = 'assistant' \
                     AND input_tokens IS NOT NULL \
                     ORDER BY rowid DESC LIMIT 1",
                    params![sid],
                    |r| r.get::<_, Option<i32>>(0),
                )
                .optional()
            })
            .await
            .map_err(interact_err)?
            .context("Failed to query last assistant input_tokens")?;
        Ok(tokens.flatten())
    }

    /// Append content to an existing message (for real-time history persistence)
    pub async fn append_content(&self, id: Uuid, content_to_append: &str) -> Result<()> {
        let id_str = id.to_string();
        let content = content_to_append.to_string();
        write_with_retry(&self.pool, &write_retry_config(), move |conn| {
            conn.execute(
                "UPDATE messages SET content = content || ?1 WHERE id = ?2",
                params![content, id_str],
            )
        })
        .await
        .context("Failed to append to message")?;

        tracing::debug!("Appended content to message: {}", id);
        Ok(())
    }

    /// Overwrite a message's content in place.
    ///
    /// The turn-settle leak repair (#894) needs this and `append_content`
    /// cannot express it: the assistant row is built by appending every
    /// iteration, so its content is the concatenation of the whole turn, while
    /// the text the settle hook holds is only the LAST iteration. Repairing
    /// the row means rewriting what is already there, not adding to it.
    pub async fn set_content(&self, id: Uuid, content: &str) -> Result<()> {
        let id_str = id.to_string();
        let content = content.to_string();
        let len = content.len();
        write_with_retry(&self.pool, &write_retry_config(), move |conn| {
            conn.execute(
                "UPDATE messages SET content = ?1 WHERE id = ?2",
                params![content, id_str],
            )
        })
        .await
        .context("Failed to set message content")?;

        tracing::debug!("Set content ({} chars) on message: {}", len, id);
        Ok(())
    }

    /// Set the thinking/reasoning content on an existing message.
    /// Called once per iteration for non-CLI providers to persist reasoning
    /// that was collected during streaming into the `thinking` column.
    pub async fn set_thinking(&self, id: Uuid, thinking: &str) -> Result<()> {
        let id_str = id.to_string();
        let thinking_val = thinking.to_string();
        write_with_retry(&self.pool, &write_retry_config(), move |conn| {
            conn.execute(
                "UPDATE messages SET thinking = ?1 WHERE id = ?2",
                params![thinking_val, id_str],
            )
        })
        .await
        .context("Failed to set thinking on message")?;

        tracing::debug!("Set thinking ({} chars) on message: {}", thinking.len(), id);
        Ok(())
    }

    /// Append to existing thinking content (accumulates reasoning across
    /// multiple tool-loop iterations for non-CLI providers).
    pub async fn append_thinking(&self, id: Uuid, thinking_to_append: &str) -> Result<()> {
        let id_str = id.to_string();
        let thinking = thinking_to_append.to_string();
        write_with_retry(&self.pool, &write_retry_config(), move |conn| {
            // If thinking is NULL, just set it; otherwise concatenate with separator
            conn.execute(
                "UPDATE messages SET thinking = CASE \
                     WHEN thinking IS NULL THEN ?1 \
                     ELSE thinking || char(10) || char(10) || ?1 \
                     END \
                     WHERE id = ?2",
                params![thinking, id_str],
            )
        })
        .await
        .context("Failed to append thinking to message")?;

        tracing::debug!(
            "Appended thinking ({} chars) to message: {}",
            thinking_to_append.len(),
            id
        );
        Ok(())
    }

    /// Delete a message
    pub async fn delete(&self, id: Uuid) -> Result<()> {
        let id_str = id.to_string();
        self.pool
            .get()
            .await
            .context("Failed to get connection")?
            .interact(move |conn| {
                conn.execute("DELETE FROM messages WHERE id = ?1", params![id_str])
            })
            .await
            .map_err(interact_err)?
            .context("Failed to delete message")?;

        tracing::debug!("Deleted message: {}", id);
        Ok(())
    }

    /// List all messages for a session
    pub async fn list_by_session(&self, session_id: Uuid) -> Result<Vec<Message>> {
        self.find_by_session(session_id).await
    }

    /// Next `sequence` for a new row: one above the session's current max.
    pub async fn next_sequence_for_session(&self, session_id: Uuid) -> Result<i32> {
        let sid = session_id.to_string();
        self.pool
            .get()
            .await
            .context("Failed to get connection")?
            .interact(move |conn| {
                conn.query_row(
                    "SELECT COALESCE(MAX(sequence), 0) + 1 FROM messages WHERE session_id = ?1",
                    params![sid],
                    |r| r.get(0),
                )
            })
            .await
            .map_err(interact_err)?
            .context("Failed to compute next message sequence")
    }

    /// Remove a trailing unanswered user query and its empty assistant
    /// placeholder as a pair (#730).
    ///
    /// A turn persists the user row and an empty assistant placeholder up front,
    /// then streams content into the placeholder. If the turn is cancelled
    /// before the agent produces anything, the placeholder stays empty and the
    /// user query is left unanswered — and because the empty placeholder is now
    /// the trailing row, a naive "delete the last user row" cleanup misses it,
    /// so the query survives into the next turn's LLM context and duplicates on
    /// resend. This drops the pair from the tail so nothing lingers.
    ///
    /// Only the freshly-created trailing rows are touched: the last row is
    /// deleted iff it is an empty/whitespace-only assistant placeholder, and the
    /// row before it iff it is a user message. A trailing assistant row that
    /// actually holds a reply is left untouched, so a real answered turn is
    /// never disturbed. Returns the number of rows deleted (0, 1, or 2).
    pub async fn delete_trailing_unanswered_pair(&self, session_id: Uuid) -> Result<usize> {
        let mut deleted = 0;

        // Drop the empty assistant placeholder if it is the trailing row.
        if let Some(last) = self.get_last_message(session_id).await?
            && last.role == "assistant"
            && last.content.trim().is_empty()
        {
            self.delete(last.id).await?;
            deleted += 1;
        }

        // Now drop the unanswered user query if it is the (new) trailing row.
        if let Some(last) = self.get_last_message(session_id).await?
            && last.role == "user"
        {
            self.delete(last.id).await?;
            deleted += 1;
        }

        Ok(deleted)
    }

    /// Search messages by text content using SQL LIKE.
    /// `session_ids = None` searches all sessions; `Some(&[..])` restricts to the listed ids.
    /// Returns up to `limit` matches, most recent first. Case-insensitive.
    pub async fn search_by_content(
        &self,
        session_ids: Option<&[Uuid]>,
        query: &str,
        limit: usize,
    ) -> Result<Vec<Message>> {
        let phrase = format!("%{}%", escape_like(query));
        let cap = limit as i64;
        let id_strs: Option<Vec<String>> =
            session_ids.map(|ids| ids.iter().map(|i| i.to_string()).collect());

        self.pool
            .get()
            .await
            .context("Failed to get connection")?
            .interact(move |conn| contiguous_rows(conn, id_strs.as_deref(), phrase, cap))
            .await
            .map_err(interact_err)?
            .context("Failed to search messages by content")
    }

    /// Tokenized companion to `search_by_content` (#1626): every
    /// whitespace-separated token must appear somewhere in the content (AND
    /// of substring matches) instead of one contiguous substring. Fetches a
    /// recency-ordered pool sized by
    /// [`crate::relevance::episodic::tokenized_fetch_cap`] — wide enough that
    /// the target is usually IN the pool (#941 measured the pool as a binding
    /// constraint) — then re-ranks it through
    /// [`crate::relevance::episodic::rank`] — query-term proximity span first
    /// (#941), then total token hits, then a token's opening-position signal,
    /// then query-order adjacency, with SQL recency kept inside a full tie
    /// (#911).
    ///
    /// **This arm is no longer a fallback.** The shipped path is
    /// [`Self::search_by_content_union`], which runs this arm ALWAYS, merges
    /// it with the phrase arm, and ranks the union with the same function. A
    /// caller that stops at this method measures half of what ships, which is
    /// the #941 defect; it is kept because the single-arm shape is still the
    /// clearest way to exercise the tokenized SQL and its ranking in
    /// isolation.
    pub async fn search_by_content_tokenized(
        &self,
        session_ids: Option<&[Uuid]>,
        query: &str,
        limit: usize,
    ) -> Result<Vec<Message>> {
        // Dedup exact repeats; cap the arms so a pasted paragraph of a
        // query cannot build a 50-LIKE WHERE clause — 8 tokens already
        // pins hard. `query_tokens` is the shared tokenizer (#911); the
        // scorer below reads `terms`, the same tokens in the query's own
        // order, because adjacency is meaningless on a sorted list.
        let tokens = crate::relevance::episodic::query_tokens(query);
        let terms = crate::relevance::episodic::query_terms(query);
        if tokens.is_empty() {
            return Ok(Vec::new());
        }

        let fetch_cap = crate::relevance::episodic::tokenized_fetch_cap(limit);
        let patterns: Vec<String> = tokens
            .iter()
            .map(|t| format!("%{}%", escape_like(t)))
            .collect();
        let id_strs: Option<Vec<String>> =
            session_ids.map(|ids| ids.iter().map(|i| i.to_string()).collect());

        let rows = self
            .pool
            .get()
            .await
            .context("Failed to get connection")?
            .interact(move |conn| tokenized_rows(conn, id_strs.as_deref(), &patterns, fetch_cap))
            .await
            .map_err(interact_err)?
            .context("Failed to search messages by content (tokenized)")?;

        // ONE ranking rule, shared with the Track A harness (#911):
        // `relevance::episodic::rank` scores by query-term proximity span,
        // then by total token hits, then by the row's opening position, then
        // by query-order adjacency, and keeps the SQL recency order inside a
        // full tie. The harness calls the same function, so the eval leg
        // measures the ranker this path ships.
        Ok(
            crate::relevance::episodic::rank(rows, &terms, |m| m.content.as_str())
                .into_iter()
                .take(limit)
                .collect(),
        )
    }

    /// The shipped search: BOTH arms, ONE candidate pool, ONE ranker (#941).
    ///
    /// [`Self::search_by_content`] matches the query as a single contiguous
    /// phrase; [`Self::search_by_content_tokenized`] matches every query word
    /// somewhere. They used to run in sequence — the tokenized arm only when
    /// the phrase arm came back EMPTY — and that short-circuit was the #941
    /// defect: one unrelated message holding the phrase verbatim discarded the
    /// whole tokenized candidate set, including the row the query was actually
    /// about. On the replica slice 16 of 40 positives hit that short-circuit,
    /// and in those the tokenized arm holds the gold in its pool for 10 and in
    /// its own top 10 for 2 — two cases out of forty thrown away by the branch
    /// alone.
    ///
    /// So this method runs BOTH arms always, merges them into one pool
    /// ([`crate::relevance::episodic::merge_arms`]) and ranks that pool with
    /// [`crate::relevance::episodic::rank`] — the same single scorer the Track
    /// A harness calls, so the two cannot diverge (#911). Both arms fetch
    /// `tokenized_fetch_cap(limit)` rows newest-first: one pool rule, not two.
    ///
    /// The returned [`crate::relevance::episodic::Candidate`] keeps the arm
    /// that found each row, so a caller can label a token-only row honestly
    /// instead of claiming a contiguous match that does not exist.
    ///
    /// A single-token query is the one case where the two arms are the SAME
    /// query — an AND of one token is the same substring as the phrase — so
    /// the tokenized scan is skipped (it could only return rows the first scan
    /// already has) and the phrase arm's rows are ranked. Still one ranker;
    /// only the redundant scan is gone.
    pub async fn search_by_content_union(
        &self,
        session_ids: Option<&[Uuid]>,
        query: &str,
        limit: usize,
    ) -> Result<Vec<crate::relevance::episodic::Candidate<Message>>> {
        use crate::relevance::episodic::{
            merge_arms, query_terms, query_tokens, tokenized_fetch_cap,
        };

        let tokens = query_tokens(query);
        if tokens.is_empty() || limit == 0 {
            return Ok(Vec::new());
        }
        let terms = query_terms(query);
        let cap = tokenized_fetch_cap(limit);
        let phrase = format!("%{}%", escape_like(query));
        let patterns: Vec<String> = tokens
            .iter()
            .map(|t| format!("%{}%", escape_like(t)))
            .collect();
        let id_strs: Option<Vec<String>> =
            session_ids.map(|ids| ids.iter().map(|i| i.to_string()).collect());

        let (contiguous, tokenized) = self
            .pool
            .get()
            .await
            .context("Failed to get connection")?
            .interact(move |conn| {
                let contiguous = contiguous_rows(conn, id_strs.as_deref(), phrase, cap)?;
                // One token: the AND clause IS the phrase arm's substring, so a
                // second scan can only return rows the first one already has.
                let tokenized = if patterns.len() < 2 {
                    Vec::new()
                } else {
                    tokenized_rows(conn, id_strs.as_deref(), &patterns, cap)?
                };
                Ok::<(Vec<Message>, Vec<Message>), rusqlite::Error>((contiguous, tokenized))
            })
            .await
            .map_err(interact_err)?
            .context("Failed to search messages (phrase and tokenized union)")?;

        Ok(merge_arms(
            contiguous,
            tokenized,
            &terms,
            |m: &Message| m.id.to_string(),
            |m: &Message| m.content.as_str(),
        )
        .into_iter()
        .take(limit)
        .collect())
    }

    /// Is the `messages.content` FTS index built and usable (#855)?
    pub async fn messages_fts_ready(&self) -> Result<bool> {
        self.pool
            .get()
            .await
            .context("Failed to get connection")?
            .interact(|conn| crate::db::message_fts::messages_fts_built(conn))
            .await
            .map_err(interact_err)?
            .context("Failed to probe the messages FTS index")
    }

    /// `count(*)` on `messages`, used to decide whether an inline FTS build is
    /// affordable (#855).
    pub async fn total_message_count(&self) -> Result<i64> {
        self.pool
            .get()
            .await
            .context("Failed to get connection")?
            .interact(|conn| crate::db::message_fts::message_row_count(conn))
            .await
            .map_err(interact_err)?
            .context("Failed to count messages")
    }

    /// Build the `messages.content` FTS index inline, if this database is small
    /// enough for that to be cheap (#855).
    ///
    /// Returns `true` when the index is ready afterwards. `false` means the
    /// table is too large for an inline build and the maintenance sweep owns it
    /// — the caller must then refuse the unscoped search rather than fall back
    /// to a full scan, which is the 45-minute hang the issue is about.
    pub async fn build_messages_fts_if_small(&self) -> Result<bool> {
        self.pool
            .get()
            .await
            .context("Failed to get connection")?
            // The closure's return type is annotated rather than inferred:
            // `?` on a `rusqlite::Result` can convert into three different
            // error types here (`crate::error::Error`, `HookError`,
            // `rusqlite_migration::Error`), so without it `Ok(true)` is
            // ambiguous (#855 CI E0282/E0283).
            .interact(|conn| -> rusqlite::Result<bool> {
                crate::db::message_fts::ensure_messages_fts(conn)?;
                if crate::db::message_fts::messages_fts_built(conn)? {
                    return Ok(true);
                }
                let rows = crate::db::message_fts::message_row_count(conn)?;
                if !crate::db::message_fts::may_build_inline(rows) {
                    return Ok(false);
                }
                tracing::info!(
                    rows,
                    "Building the messages FTS index inline (#855): this database is \
                     small enough that the one-time rebuild fits in one tool call"
                );
                crate::db::message_fts::rebuild_messages_fts(conn)?;
                Ok(true)
            })
            .await
            .map_err(interact_err)?
            .context("Failed to build the messages FTS index")
    }

    /// Search EVERY session through the FTS5 index (#855).
    ///
    /// This is the `session='all'` path only. Scoped search keeps
    /// [`Self::search_by_content_union`] and its `LIKE` semantics, which are
    /// both fast (0.013 s measured) and truly substring-based; FTS5 matches
    /// tokens, so swapping the scoped path onto it would silently change what
    /// "found" means for the common case. Here the trade is the other way
    /// round: a token scan is the only thing that finishes on 144k rows, so the
    /// unscoped path accepts token semantics and says so in its output.
    ///
    /// Ranking is the same [`crate::relevance::episodic::rank`] the `LIKE`
    /// path uses, over an FTS5 `bm25`-ordered pool — so proximity still leads,
    /// and the pool is bounded by [`tokenized_fetch_cap`] like every other arm.
    ///
    /// A query whose tokens are all punctuation returns nothing: its expression
    /// is a quoted punctuation token, which FTS5 tokenizes to zero terms. That
    /// is honest — there is no word to look for — and it is why the caller's
    /// empty-result message explains the token semantics instead of implying
    /// the text is absent.
    pub async fn search_all_sessions_fts(
        &self,
        query: &str,
        limit: usize,
    ) -> Result<Vec<crate::relevance::episodic::Candidate<Message>>> {
        use crate::relevance::episodic::{query_terms, tokenized_fetch_cap};

        if limit == 0 {
            return Ok(Vec::new());
        }
        let Some(expression) = crate::db::message_fts::fts_match_expression(query) else {
            return Ok(Vec::new());
        };
        let terms = query_terms(query);
        let cap = tokenized_fetch_cap(limit);

        let rows = self
            .pool
            .get()
            .await
            .context("Failed to get connection")?
            .interact(move |conn| fts_rows(conn, &expression, cap))
            .await
            .map_err(interact_err)?
            .context("Failed to search messages through the FTS index")?;

        // Every row here came from the token index, so none of them is
        // guaranteed to hold the query verbatim — the caller's label must not
        // claim otherwise. `contiguous` is therefore computed from the content
        // itself rather than assumed from the arm.
        let needle = query.to_lowercase();
        Ok(
            crate::relevance::episodic::rank(rows, &terms, |m| m.content.as_str())
                .into_iter()
                .take(limit)
                .map(|row| {
                    let contiguous = row.content.to_lowercase().contains(&needle);
                    crate::relevance::episodic::Candidate { row, contiguous }
                })
                .collect(),
        )
    }

    /// Count messages in a session
    pub async fn count_by_session(&self, session_id: Uuid) -> Result<i64> {
        let sid = session_id.to_string();
        self.pool
            .get()
            .await
            .context("Failed to get connection")?
            .interact(move |conn| {
                conn.query_row(
                    "SELECT COUNT(*) FROM messages WHERE session_id = ?1",
                    params![sid],
                    |row| row.get(0),
                )
            })
            .await
            .map_err(interact_err)?
            .context("Failed to count messages")
    }

    /// Count all messages across all sessions
    /// Get the last message in a session
    ///
    /// Insertion order (`rowid`), not `sequence` — a reused sequence after a
    /// delete would otherwise return a stale row.
    pub async fn get_last_message(&self, session_id: Uuid) -> Result<Option<Message>> {
        let sid = session_id.to_string();
        self.pool
            .get()
            .await
            .context("Failed to get connection")?
            .interact(move |conn| {
                conn.prepare_cached(
                    "SELECT * FROM messages WHERE session_id = ?1 ORDER BY rowid DESC LIMIT 1",
                )?
                .query_row(params![sid], Message::from_row)
                .optional()
            })
            .await
            .map_err(interact_err)?
            .context("Failed to get last message")
    }

    /// Get the most recent assistant message in a session.
    ///
    /// Used to recover reply context in Telegram DMs: bot messages live in
    /// this `messages` table (not `channel_messages`), and rich messages
    /// (Bot API 10.1) arrive with empty `text()`/`caption()`, so the
    /// replied-to text must be recovered from here. The incoming user
    /// message is not yet persisted at recovery time, so the last assistant
    /// row is the message the user is replying to in the common case.
    ///
    /// "Most recent" is insertion order (`rowid`), not `sequence`: a reused
    /// sequence after a delete would otherwise hand the reply a stale message.
    pub async fn get_last_assistant_message(&self, session_id: Uuid) -> Result<Option<Message>> {
        let sid = session_id.to_string();
        self.pool
            .get()
            .await
            .context("Failed to get connection")?
            .interact(move |conn| {
                conn.prepare_cached(
                    "SELECT * FROM messages WHERE session_id = ?1 AND role = 'assistant' \
                     ORDER BY rowid DESC LIMIT 1",
                )?
                .query_row(params![sid], Message::from_row)
                .optional()
            })
            .await
            .map_err(interact_err)?
            .context("Failed to get last assistant message")
    }

    /// Delete all messages in a session
    pub async fn delete_by_session(&self, session_id: Uuid) -> Result<()> {
        let sid = session_id.to_string();
        self.pool
            .get()
            .await
            .context("Failed to get connection")?
            .interact(move |conn| {
                conn.execute("DELETE FROM messages WHERE session_id = ?1", params![sid])
            })
            .await
            .map_err(interact_err)?
            .context("Failed to delete session messages")?;

        tracing::debug!("Deleted all messages for session: {}", session_id);
        Ok(())
    }

    /// Prune messages older than `cutoff_unix` timestamp (#278).
    ///
    /// Also cleans up any associated child records (such as `attachments` or `tool_executions`
    /// referencing the deleted messages) to maintain database hygiene.
    /// Returns the number of pruned message rows.
    ///
    /// Goes through [`write_with_retry`] like every other write in this
    /// repository: a `DELETE` that meets a busy database is retried instead of
    /// failing the sweep outright, and the three statements share one
    /// transaction so a child cleanup can never outlive the rows it orphaned.
    /// `unchecked_transaction` takes `&Connection` — `write_with_retry`'s
    /// closure cannot take `&mut` without rebuilding the pool future on every
    /// attempt, which is the whole reason that helper exists.
    pub async fn prune_older_than(&self, cutoff_unix: i64) -> Result<usize> {
        let pruned = write_with_retry(
            &self.pool,
            &write_retry_config(),
            move |conn| -> rusqlite::Result<usize> {
                let tx = conn.unchecked_transaction()?;
                // Clean up any child rows referencing messages to be deleted (in case FK cascades aren't active)
                let _ = tx.execute(
                    "DELETE FROM attachments WHERE message_id IN (SELECT id FROM messages WHERE created_at < ?1)",
                    params![cutoff_unix],
                );
                let _ = tx.execute(
                    "DELETE FROM tool_executions WHERE message_id IN (SELECT id FROM messages WHERE created_at < ?1)",
                    params![cutoff_unix],
                );
                let count = tx.execute(
                    "DELETE FROM messages WHERE created_at < ?1",
                    params![cutoff_unix],
                )?;
                tx.commit()?;
                Ok(count)
            },
        )
        .await
        .context("Failed to prune expired messages")?;

        if pruned > 0 {
            tracing::info!("Pruned {pruned} message(s) older than timestamp {cutoff_unix}");
        }
        Ok(pruned)
    }
}

/// Extension trait for rusqlite to add `.optional()` to query results
trait OptionalExt<T> {
    fn optional(self) -> rusqlite::Result<Option<T>>;
}

impl<T> OptionalExt<T> for rusqlite::Result<T> {
    fn optional(self) -> rusqlite::Result<Option<T>> {
        match self {
            Ok(v) => Ok(Some(v)),
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
            Err(e) => Err(e),
        }
    }
}

/// Escape the `LIKE` metacharacters in `raw` so a query matches literally.
/// The FTS5 arm: rows whose content matches `expression`, best `bm25` first, at
/// most `cap` rows (#855).
///
/// `bm25` is FTS5's own relevance function and is the only ordering that makes
/// the bounded pool worth fetching: a plain `LIMIT` would return the OLDEST
/// matches, which on a chat log is the least useful slice.
///
/// The join is on `rowid` because the index is external-content — the index
/// holds no text, so every returned row is read back out of `messages`.
fn fts_rows(
    conn: &rusqlite::Connection,
    expression: &str,
    cap: i64,
) -> rusqlite::Result<Vec<Message>> {
    // The index table is NOT aliased: FTS5 resolves `MATCH` and `bm25()` against
    // the table's own name, and an alias makes both fail with "no such column"
    // (measured on SQLite 3.45.1).
    let sql = format!(
        "SELECT m.* FROM {fts} JOIN messages AS m ON m.rowid = {fts}.rowid \
         WHERE {fts} MATCH ?1 ORDER BY bm25({fts}) LIMIT ?2",
        fts = crate::db::message_fts::FTS_TABLE
    );
    let mut stmt = conn.prepare_cached(&sql)?;
    let rows = stmt.query_map(params![expression, cap], Message::from_row)?;
    rows.collect()
}

fn escape_like(raw: &str) -> String {
    raw.replace('%', "\\%").replace('_', "\\_")
}

/// The contiguous-phrase arm: rows whose content contains `phrase` (already
/// `%`-wrapped and escaped) verbatim, newest first, at most `cap` rows.
///
/// ONE SQL string for every caller in this file. The shipped search and the
/// union path must not grow two spellings of "contains the query" — a fetch
/// that drifts from the other is the #911 defect one layer down.
fn contiguous_rows(
    conn: &rusqlite::Connection,
    id_strs: Option<&[String]>,
    phrase: String,
    cap: i64,
) -> rusqlite::Result<Vec<Message>> {
    match id_strs {
        // An explicit but empty session filter selects nothing — this is NOT
        // the same as `None`, which means "no filter" and scans every session.
        Some([]) => Ok(Vec::new()),
        Some(ids) => {
            let placeholders = vec!["?"; ids.len()].join(",");
            let sql = format!(
                "SELECT * FROM messages \
                 WHERE session_id IN ({placeholders}) AND content LIKE ? ESCAPE '\\' \
                 COLLATE NOCASE \
                 ORDER BY created_at DESC LIMIT ?"
            );
            let mut stmt = conn.prepare(&sql)?;
            let mut params_vec: Vec<&dyn rusqlite::ToSql> = Vec::with_capacity(ids.len() + 2);
            for id in ids {
                params_vec.push(id);
            }
            params_vec.push(&phrase);
            params_vec.push(&cap);
            let rows = stmt.query_map(params_vec.as_slice(), Message::from_row)?;
            rows.collect()
        }
        None => {
            let mut stmt = conn.prepare_cached(
                "SELECT * FROM messages \
                 WHERE content LIKE ?1 ESCAPE '\\' COLLATE NOCASE \
                 ORDER BY created_at DESC LIMIT ?2",
            )?;
            let rows = stmt.query_map(params![phrase, cap], Message::from_row)?;
            rows.collect()
        }
    }
}

/// The tokenized arm: rows containing EVERY `patterns` entry (AND of substring
/// matches), newest first, at most `cap` rows — the recency pool the ranker
/// then reorders. Same one-SQL-string rule as [`contiguous_rows`].
fn tokenized_rows(
    conn: &rusqlite::Connection,
    id_strs: Option<&[String]>,
    patterns: &[String],
    cap: i64,
) -> rusqlite::Result<Vec<Message>> {
    if patterns.is_empty() {
        return Ok(Vec::new());
    }
    let like_arms = vec!["content LIKE ? ESCAPE '\\' COLLATE NOCASE"; patterns.len()].join(" AND ");
    match id_strs {
        // An explicit but empty session filter selects nothing — this is NOT
        // the same as `None`, which means "no filter" and scans every session.
        Some([]) => Ok(Vec::new()),
        Some(ids) => {
            let placeholders = vec!["?"; ids.len()].join(",");
            let sql = format!(
                "SELECT * FROM messages \
                 WHERE session_id IN ({placeholders}) AND {like_arms} \
                 ORDER BY created_at DESC LIMIT ?"
            );
            let mut stmt = conn.prepare(&sql)?;
            let mut params_vec: Vec<&dyn rusqlite::ToSql> =
                Vec::with_capacity(ids.len() + patterns.len() + 1);
            for id in ids {
                params_vec.push(id);
            }
            for p in patterns {
                params_vec.push(p);
            }
            params_vec.push(&cap);
            let rows = stmt.query_map(params_vec.as_slice(), Message::from_row)?;
            rows.collect()
        }
        None => {
            let sql = format!(
                "SELECT * FROM messages \
                 WHERE {like_arms} \
                 ORDER BY created_at DESC LIMIT ?"
            );
            let mut stmt = conn.prepare(&sql)?;
            let mut params_vec: Vec<&dyn rusqlite::ToSql> = Vec::with_capacity(patterns.len() + 1);
            for p in patterns {
                params_vec.push(p);
            }
            params_vec.push(&cap);
            let rows = stmt.query_map(params_vec.as_slice(), Message::from_row)?;
            rows.collect()
        }
    }
}
