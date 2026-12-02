//! Durable pending follow-up suggestion tracking (#1226 item 3).
//!
//! Telegram suggestion keyboards (`suggest_options`) are backed by a
//! token-keyed in-memory stash: the callback data carries the token, the tap
//! handler resolves it to the option list. That map is process-local, so a
//! restart between render and tap orphaned every live keyboard — buttons
//! stayed rendered but taps could only produce the unknown-token warn.
//!
//! One row per armed keyboard. Mirrors the plan-card store pattern (#809):
//! written on arm (and on merge-host attach), deleted on tap/drop/clear,
//! hydrated into the map at boot. Storage failures are logged and swallowed —
//! the in-memory behaviour stays authoritative and a missing row can only
//! degrade back to today's stale-tap strip, never break a turn.

use anyhow::{Context, Result};
use deadpool_sqlite::Pool;
use rusqlite::params;

use crate::db::database::interact_err;

/// The merged-host bubble a keyboard can ride on, as stored.
/// Mirrors `crate::channels::telegram::state::MergedHost` over the wire.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FollowupHost {
    pub message_id: i64,
    pub html: String,
    pub rich: bool,
    /// Merged markdown payload for markdown-plane hosts (#79 piece 4):
    /// when set, every edit of this bubble rides `edit_rich_markdown`
    /// (server-side render keeps tables intact); the `html` copy is then
    /// a fallback/strip source only. `None` = html-plane host.
    pub markdown: Option<String>,
}

/// One armed suggestion keyboard, as stored.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingFollowup {
    pub token: String,
    pub session_id: String,
    pub options: Vec<String>,
    pub host: Option<FollowupHost>,
}

#[derive(Clone)]
pub struct PendingFollowupRepository {
    pool: Pool,
}

impl PendingFollowupRepository {
    pub fn new(pool: Pool) -> Self {
        Self { pool }
    }

    /// Every armed keyboard, for boot hydration.
    ///
    /// #1175: `stale_at IS NULL` is load-bearing. A cleared keyboard's row is
    /// KEPT so its host shape survives a restart, and hydrating one of those
    /// back into the live map would resurrect buttons that inject a suggestion
    /// the user already moved past. Stale rows hydrate through
    /// [`Self::load_all_stale`] instead.
    pub async fn load_all(&self) -> Result<Vec<PendingFollowup>> {
        self.pool
            .get()
            .await
            .context("Failed to get connection")?
            .interact(move |conn| -> Result<Vec<PendingFollowup>> {
                let mut stmt = conn.prepare(
                    "SELECT token, session_id, options_json, host_message_id, host_html, \
                     host_rich, host_markdown FROM pending_followups \
                     WHERE stale_at IS NULL",
                )?;
                let rows = stmt
                    .query_map([], |row| {
                        let options_json: String = row.get(2)?;
                        Ok((
                            row.get::<_, String>(0)?,
                            row.get::<_, String>(1)?,
                            options_json,
                            row.get::<_, Option<i64>>(3)?,
                            row.get::<_, Option<String>>(4)?,
                            row.get::<_, i64>(5)? != 0,
                            row.get::<_, Option<String>>(6)?,
                        ))
                    })?
                    .collect::<std::result::Result<Vec<_>, _>>()?;
                rows.into_iter()
                    .map(
                        |(token, session_id, options_json, mid, html, rich, markdown)| {
                            let options = serde_json::from_str(&options_json)
                                .with_context(|| format!("decode options for token {token}"))?;
                            Ok(PendingFollowup {
                                token,
                                session_id,
                                options,
                                host: mid.map(|message_id| FollowupHost {
                                    message_id,
                                    html: html.unwrap_or_default(),
                                    rich,
                                    markdown,
                                }),
                            })
                        },
                    )
                    .collect()
            })
            .await
            .map_err(interact_err)?
            .context("Failed to read pending followups")
    }

    /// Track (or re-track) one armed keyboard. Upsert: the merge-host attach
    /// re-saves the same token with the host columns filled.
    pub async fn save(&self, entry: &PendingFollowup) -> Result<()> {
        let options_json =
            serde_json::to_string(&entry.options).context("encode followup options")?;
        let (mid, html, rich, markdown) = match &entry.host {
            Some(h) => (
                Some(h.message_id),
                Some(h.html.clone()),
                h.rich,
                h.markdown.clone(),
            ),
            None => (None, None, false, None),
        };
        let token = entry.token.clone();
        let session_id = entry.session_id.clone();
        self.pool
            .get()
            .await
            .context("Failed to get connection")?
            .interact(move |conn| {
                conn.execute(
                    "INSERT INTO pending_followups \
                       (token, session_id, options_json, host_message_id, host_html, \
                        host_rich, host_markdown, updated_at) \
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, strftime('%s','now')) \
                     ON CONFLICT(token) DO UPDATE SET \
                       session_id = excluded.session_id, \
                       options_json = excluded.options_json, \
                       host_message_id = excluded.host_message_id, \
                       host_html = excluded.host_html, \
                       host_rich = excluded.host_rich, \
                       host_markdown = excluded.host_markdown, \
                       stale_at = NULL, \
                       updated_at = excluded.updated_at",
                    params![token, session_id, options_json, mid, html, rich, markdown],
                )
            })
            .await
            .map_err(interact_err)?
            .context("Failed to write pending followup")?;
        Ok(())
    }

    /// Forget one keyboard (tapped or dropped).
    pub async fn delete(&self, token: &str) -> Result<()> {
        let token = token.to_string();
        self.pool
            .get()
            .await
            .context("Failed to get connection")?
            .interact(move |conn| {
                conn.execute(
                    "DELETE FROM pending_followups WHERE token = ?1",
                    params![token],
                )
            })
            .await
            .map_err(interact_err)?
            .context("Failed to delete pending followup")?;
        Ok(())
    }

    /// Retire every keyboard belonging to a session (the user sent their own
    /// message; all buttons for that session are stale).
    ///
    /// #1175: a host-bearing row is MARKED stale, not deleted. Deleting it was
    /// the second half of the zombie bug — `clear_pending_followups` rescued
    /// the host shape into an in-memory deque and then destroyed the only
    /// durable copy in the same call, so after a restart the strip had nothing
    /// to match the bubble against. A row whose merge never landed has no host
    /// and therefore nothing to strip later, so it is deleted outright.
    pub async fn retire_session(&self, session_id: &str, cap: usize) -> Result<()> {
        let sid = session_id.to_string();
        self.pool
            .get()
            .await
            .context("Failed to get connection")?
            .interact(move |conn| -> Result<()> {
                conn.execute(
                    "UPDATE pending_followups SET stale_at = strftime('%s','now'), \
                     updated_at = strftime('%s','now') \
                     WHERE session_id = ?1 AND host_message_id IS NOT NULL",
                    params![&sid],
                )?;
                conn.execute(
                    "DELETE FROM pending_followups WHERE session_id = ?1 AND host_message_id IS NULL",
                    params![&sid],
                )?;
                // Bound the stale set the same way the in-memory deque is
                // bounded (STALE_HOST_CAP): a long-lived process that clears
                // thousands of keyboards must not grow the table without limit.
                conn.execute(
                    "DELETE FROM pending_followups WHERE stale_at IS NOT NULL AND token NOT IN (\
                       SELECT token FROM pending_followups WHERE stale_at IS NOT NULL \
                       ORDER BY updated_at DESC, token DESC LIMIT ?1)",
                    params![cap as i64],
                )?;
                Ok(())
            })
            .await
            .map_err(interact_err)?
            .context("Failed to retire session pending followups")?;
        Ok(())
    }

    /// The host shape of one STALE row, if the dead bubble's keyboard is still
    /// waiting to be stripped (#1175). `None` for an unknown token or one that
    /// is still armed — an armed keyboard's shape is read from the live map.
    pub async fn load_stale(&self, token: &str) -> Result<Option<FollowupHost>> {
        let token = token.to_string();
        self.pool
            .get()
            .await
            .context("Failed to get connection")?
            .interact(move |conn| -> Result<Option<FollowupHost>> {
                let mut stmt = conn.prepare(
                    "SELECT host_message_id, host_html, host_rich, host_markdown \
                     FROM pending_followups WHERE token = ?1 AND stale_at IS NOT NULL",
                )?;
                let mut rows = stmt.query(params![token])?;
                let Some(row) = rows.next()? else {
                    return Ok(None);
                };
                let mid: Option<i64> = row.get(0)?;
                let Some(message_id) = mid else {
                    return Ok(None);
                };
                Ok(Some(FollowupHost {
                    message_id,
                    html: row.get::<_, Option<String>>(1)?.unwrap_or_default(),
                    rich: row.get::<_, i64>(2)? != 0,
                    markdown: row.get(3)?,
                }))
            })
            .await
            .map_err(interact_err)?
            .context("Failed to read stale followup host")
    }

    /// Every stale host record, for boot hydration of the strip cache (#1175).
    pub async fn load_all_stale(&self) -> Result<Vec<(String, FollowupHost)>> {
        self.pool
            .get()
            .await
            .context("Failed to get connection")?
            .interact(move |conn| -> Result<Vec<(String, FollowupHost)>> {
                let mut stmt = conn.prepare(
                    "SELECT token, host_message_id, host_html, host_rich, host_markdown \
                     FROM pending_followups WHERE stale_at IS NOT NULL \
                     ORDER BY updated_at DESC, token DESC",
                )?;
                let rows = stmt
                    .query_map([], |row| {
                        Ok((
                            row.get::<_, String>(0)?,
                            row.get::<_, Option<i64>>(1)?,
                            row.get::<_, Option<String>>(2)?,
                            row.get::<_, i64>(3)?,
                            row.get::<_, Option<String>>(4)?,
                        ))
                    })?
                    .collect::<std::result::Result<Vec<_>, _>>()?;
                Ok(rows
                    .into_iter()
                    .filter_map(|(token, mid, html, rich, markdown)| {
                        mid.map(|message_id| {
                            (
                                token,
                                FollowupHost {
                                    message_id,
                                    html: html.unwrap_or_default(),
                                    rich: rich != 0,
                                    markdown,
                                },
                            )
                        })
                    })
                    .collect())
            })
            .await
            .map_err(interact_err)?
            .context("Failed to read stale followup hosts")
    }
}
