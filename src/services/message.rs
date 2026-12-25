//! Message Service
//!
//! Provides business logic for message management operations.

use crate::db::{models::Message, models::MessageKind, repository::MessageRepository};
use crate::services::ServiceContext;
use anyhow::{Context, Result};
use chrono::Utc;
use uuid::Uuid;

/// Everything recorded on an assistant row once its turn ends.
///
/// Grouped rather than passed as six positional arguments: the list had grown
/// past the point where a caller could get the order right by reading the call
/// site, and `duration_secs` (#964) would have been the eighth.
#[derive(Debug, Clone, Default)]
pub struct MessageUsage {
    pub token_count: i64,
    pub cost: f64,
    /// Server-reported prompt tokens for the request that produced the row.
    pub input_tokens: Option<i64>,
    pub cache_creation_tokens: Option<i64>,
    pub cache_read_tokens: Option<i64>,
    /// Wall-clock seconds the turn took, from a monotonic clock (#964).
    pub duration_secs: Option<i64>,
    /// The model the backend actually served, when it reported one (#1046).
    /// `None` leaves the column untouched; it never replaces the session's
    /// requested model pair.
    pub resolved_model: Option<String>,
}

/// Service for managing messages
#[derive(Clone)]
pub struct MessageService {
    context: ServiceContext,
}

impl MessageService {
    /// Create a new message service
    pub fn new(context: ServiceContext) -> Self {
        Self { context }
    }

    /// Create a new message.
    ///
    /// The KIND is the argument and the `role` is derived from it
    /// ([`MessageKind::storage_role`]) — deliberately, not for brevity. `role`
    /// is an encoding constraint that every synthetic row has to satisfy
    /// (`user`, because a mid-array `system` row 400s on Anthropic and is
    /// dropped by Gemini) while `kind` is what the row IS. Two arguments would
    /// let a caller pass `kind = Human` on an `assistant` row, which is exactly
    /// the confusion the column exists to end.
    ///
    /// A new writer therefore cannot omit a kind: there is no default, and no
    /// `role`-only overload to fall back on.
    pub async fn create_message(
        &self,
        session_id: Uuid,
        kind: MessageKind,
        content: String,
    ) -> Result<Message> {
        self.create_message_as(session_id, Some(kind), kind.storage_role(), content)
            .await
    }

    /// A row from a writer that persists a text whose kind is KNOWN only as
    /// "what the legacy classifier says" — the re-persisted context tail
    /// (`compaction_persist::repersist_context_tail_after_marker`), which walks
    /// in-memory provider messages and therefore has the same bytes a reader
    /// would classify.
    ///
    /// The role is passed through unchanged rather than derived from the kind:
    /// that writer reproduces the tail's own roles, and `system` rows exist
    /// there. `kind` is still required — this is not a default, it is the
    /// classifier's answer recorded as the column value.
    pub async fn create_message_with_role(
        &self,
        session_id: Uuid,
        kind: MessageKind,
        role: &str,
        content: String,
    ) -> Result<Message> {
        self.create_message_as(session_id, Some(kind), role, content)
            .await
    }

    /// The escape hatch for the two writers that deliberately persist
    /// `role = "system"`: the plan-discard marker (`utils/plan_mode.rs`) and the
    /// `/attach` marker (`channels/commands.rs`). Both were `system` rows before
    /// the `kind` column existed and a reader selects on that role, so the
    /// storage role is preserved verbatim while the kind still has to be named.
    pub async fn create_system_scaffold(
        &self,
        session_id: Uuid,
        content: String,
    ) -> Result<Message> {
        self.create_message_as(session_id, Some(MessageKind::Scaffold), "system", content)
            .await
    }

    /// A row that is OUTSIDE the kind population: a tool-result carrier.
    ///
    /// It is `role = user` with the tool output as its text, so no row-level
    /// kind can describe it and the legacy classifier cannot see the block that
    /// would — the block lives in the provider message the writer read, not in
    /// the row. Its `kind` therefore stays NULL, which is exactly what a
    /// pre-column row reads, and every reader keeps the block-shape test it
    /// already had (#1305 design: the population boundary is stated, not
    /// implied).
    pub async fn create_tool_result_row(
        &self,
        session_id: Uuid,
        content: String,
    ) -> Result<Message> {
        self.create_message_as(session_id, None, "user", content)
            .await
    }

    async fn create_message_as(
        &self,
        session_id: Uuid,
        kind: Option<MessageKind>,
        role: &str,
        content: String,
    ) -> Result<Message> {
        let repo = MessageRepository::new(self.context.pool());

        // Get the next sequence number for this session
        let sequence = self.get_next_sequence(session_id).await?;

        let message = match kind {
            Some(kind) => Message::with_kind(session_id, role.to_string(), content, sequence, kind),
            // NULL `kind` is reserved for a row the population cannot describe
            // (see `create_tool_result_row`) — the same state a historical row
            // reads, so a reader has one fallback for both.
            None => Message::new(session_id, role.to_string(), content, sequence),
        };

        repo.create(&message)
            .await
            .context("Failed to create message")?;

        tracing::debug!(
            "Created new message: {} in session {} (seq: {})",
            message.id,
            session_id,
            sequence
        );
        Ok(message)
    }

    /// Get a message by ID
    pub async fn get_message(&self, id: Uuid) -> Result<Option<Message>> {
        let repo = MessageRepository::new(self.context.pool());
        repo.find_by_id(id).await.context("Failed to get message")
    }

    /// Get a message by ID, returning an error if not found
    pub async fn get_message_required(&self, id: Uuid) -> Result<Message> {
        self.get_message(id)
            .await?
            .ok_or_else(|| anyhow::anyhow!("Message not found: {}", id))
    }

    /// List all messages for a session
    pub async fn list_messages_for_session(&self, session_id: Uuid) -> Result<Vec<Message>> {
        let repo = MessageRepository::new(self.context.pool());
        repo.find_by_session(session_id)
            .await
            .context("Failed to list messages for session")
    }

    /// Update a message
    pub async fn update_message(&self, message: &Message) -> Result<()> {
        let repo = MessageRepository::new(self.context.pool());
        repo.update(message)
            .await
            .context("Failed to update message")?;

        tracing::debug!("Updated message: {}", message.id);
        Ok(())
    }

    /// Update message usage statistics.
    /// `input_tokens` is the server-reported prompt token count for the
    /// request that produced this assistant response. It overrides the
    /// prior value if any (always the latest server reading).
    pub async fn update_message_usage(&self, id: Uuid, usage: MessageUsage) -> Result<()> {
        let MessageUsage {
            token_count,
            cost,
            input_tokens,
            cache_creation_tokens,
            cache_read_tokens,
            duration_secs,
            resolved_model,
        } = usage;
        let mut message = self.get_message_required(id).await?;
        message.token_count = Some(token_count);
        message.cost = Some(cost);
        if duration_secs.is_some() {
            message.duration_secs = duration_secs;
        }
        if input_tokens.is_some() {
            message.input_tokens = input_tokens;
        }
        if cache_creation_tokens.is_some() {
            message.cache_creation_tokens = cache_creation_tokens;
        }
        if cache_read_tokens.is_some() {
            message.cache_read_tokens = cache_read_tokens;
        }
        if resolved_model.is_some() {
            message.resolved_model = resolved_model;
        }

        let repo = MessageRepository::new(self.context.pool());
        repo.update(&message)
            .await
            .context("Failed to update message usage")?;

        tracing::debug!(
            "Updated message usage: {} ({} output, {} input, {} cache_create, {} cache_read, ${:.4})",
            id,
            token_count,
            input_tokens
                .map(|t| t.to_string())
                .unwrap_or_else(|| "—".to_string()),
            cache_creation_tokens
                .map(|t| t.to_string())
                .unwrap_or_else(|| "—".to_string()),
            cache_read_tokens
                .map(|t| t.to_string())
                .unwrap_or_else(|| "—".to_string()),
            cost
        );
        Ok(())
    }

    /// Server-reported prompt tokens from the most recent assistant
    /// response in this session. Authoritative "last known context size"
    /// — no estimation, no mirror cache.
    pub async fn last_assistant_input_tokens(&self, session_id: Uuid) -> Result<Option<i32>> {
        let repo = MessageRepository::new(self.context.pool());
        repo.last_assistant_input_tokens(session_id)
            .await
            .context("Failed to read last assistant input_tokens")
    }

    /// Append content to an existing message (for real-time history persistence)
    pub async fn append_content(&self, id: Uuid, content_to_append: &str) -> Result<()> {
        let repo = MessageRepository::new(self.context.pool());
        repo.append_content(id, content_to_append)
            .await
            .context("Failed to append to message")?;
        Ok(())
    }

    /// Read one message by id (turn-settle leak repair, #894).
    pub async fn find_by_id(&self, id: Uuid) -> Result<Option<Message>> {
        let repo = MessageRepository::new(self.context.pool());
        repo.find_by_id(id)
            .await
            .context("Failed to read message by id")
    }

    /// Overwrite a message's content in place (turn-settle leak repair, #894).
    pub async fn set_content(&self, id: Uuid, content: &str) -> Result<()> {
        let repo = MessageRepository::new(self.context.pool());
        repo.set_content(id, content)
            .await
            .context("Failed to set message content")?;
        Ok(())
    }

    /// Set thinking/reasoning content on a message (non-CLI providers).
    pub async fn set_thinking(&self, id: Uuid, thinking: &str) -> Result<()> {
        let repo = MessageRepository::new(self.context.pool());
        repo.set_thinking(id, thinking)
            .await
            .context("Failed to set thinking")?;
        Ok(())
    }

    /// Append thinking to a message (non-CLI providers, multi-iteration).
    pub async fn append_thinking(&self, id: Uuid, thinking: &str) -> Result<()> {
        let repo = MessageRepository::new(self.context.pool());
        repo.append_thinking(id, thinking)
            .await
            .context("Failed to append thinking")?;
        Ok(())
    }

    /// Delete a message
    pub async fn delete_message(&self, id: Uuid) -> Result<()> {
        let repo = MessageRepository::new(self.context.pool());
        repo.delete(id).await.context("Failed to delete message")?;

        tracing::debug!("Deleted message: {}", id);
        Ok(())
    }

    /// Delete all messages for a session
    pub async fn delete_messages_for_session(&self, session_id: Uuid) -> Result<()> {
        let repo = MessageRepository::new(self.context.pool());
        repo.delete_by_session(session_id)
            .await
            .context("Failed to delete messages for session")?;

        tracing::info!("Deleted messages for session {}", session_id);
        Ok(())
    }

    /// Count messages in a session
    pub async fn count_messages_in_session(&self, session_id: Uuid) -> Result<i64> {
        let repo = MessageRepository::new(self.context.pool());
        repo.count_by_session(session_id)
            .await
            .context("Failed to count messages in session")
    }

    /// Get the next sequence number for a session
    async fn get_next_sequence(&self, session_id: Uuid) -> Result<i32> {
        let repo = MessageRepository::new(self.context.pool());
        repo.next_sequence_for_session(session_id)
            .await
            .context("Failed to get next message sequence")
    }

    /// Get the last message in a session
    pub async fn get_last_message(&self, session_id: Uuid) -> Result<Option<Message>> {
        let messages = self.list_messages_for_session(session_id).await?;
        Ok(messages.into_iter().last())
    }

    /// Get messages by role
    pub async fn get_messages_by_role(&self, session_id: Uuid, role: &str) -> Result<Vec<Message>> {
        let messages = self.list_messages_for_session(session_id).await?;
        Ok(messages.into_iter().filter(|m| m.role == role).collect())
    }

    /// Calculate total tokens for a session
    pub async fn calculate_total_tokens(&self, session_id: Uuid) -> Result<i64> {
        let messages = self.list_messages_for_session(session_id).await?;
        let total = messages.iter().filter_map(|m| m.token_count).sum();
        Ok(total)
    }

    /// Calculate total cost for a session
    pub async fn calculate_total_cost(&self, session_id: Uuid) -> Result<f64> {
        let messages = self.list_messages_for_session(session_id).await?;
        let total = messages.iter().filter_map(|m| m.cost).sum();
        Ok(total)
    }
}
