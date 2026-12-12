//! Scaffolding: the synthetic user-role messages the tool loop injects into
//! its own context mid-turn.
//!
//! A turn's message stream carries two kinds of thing that both arrive as a
//! `user` message — the human's dialogue, and the loop talking to itself: a
//! wall-clock marker, a continuation prompt, a correction when the model
//! narrated instead of executing, a notice that the provider rotated. Before
//! this type the two were indistinguishable at the call site
//! (`context.add_message(Message::user(..))`), so nothing could count them and
//! nothing told a reader which one it was looking at.
//!
//! **The kind is consumed, not decorative.** Every injection logs one `debug`
//! line on the `scaffolding` target carrying its kind and its byte count, which
//! makes the set countable and budgetable from a log instead of by grepping for
//! `[System:` prefixes that legitimate dialogue also carries. That log line is
//! the reason [`ScaffoldingKind`] exists — a kind nothing read would be a
//! rename wearing a type's clothes.
//!
//! **Not a second injection path.** Scaffolding is context-only: it is built
//! here and handed to [`AgentContext::add_scaffolding`], which is
//! `add_message` under a name that says what is being added. The one scaffold
//! that is also *persisted* — the compaction continuation prompt — is written
//! by its caller, which owns that `persist` decision; this type only builds the
//! message.

use crate::brain::agent::context::AgentContext;
use crate::brain::provider::Message;

/// Which reason the loop spoke.
///
/// One variant per *reason*, not per wording: a new wording of an existing
/// reason belongs in the existing variant, and a new reason earns a variant.
/// Every variant here is constructed by at least one call site — an unused one
/// would be a policy the loop does not actually have.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ScaffoldingKind {
    /// Wall-clock notice injected between tool rounds (#153).
    TimeMarker,
    /// The loop re-driving work it has not finished: a compaction
    /// continuation, a plan hold, a goal continuation, a truncation recovery.
    Continuation,
    /// A correction: the model narrated without executing, repeated itself, or
    /// returned output the loop had to reject.
    Nudge,
    /// A state change the model must know about — provider rotation, a sticky
    /// fallback, a mid-turn rule observation.
    Notice,
}

impl ScaffoldingKind {
    /// Stable log label.
    ///
    /// Never the `Debug` form: that renames itself with the variant, and a log
    /// field is a query key that outlives a rename.
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            ScaffoldingKind::TimeMarker => "time_marker",
            ScaffoldingKind::Continuation => "continuation",
            ScaffoldingKind::Nudge => "nudge",
            ScaffoldingKind::Notice => "notice",
        }
    }
}

/// One mid-turn injection, named by its kind.
#[derive(Debug, Clone)]
pub(crate) struct Scaffolding {
    kind: ScaffoldingKind,
    text: String,
}

impl Scaffolding {
    fn new(kind: ScaffoldingKind, text: impl Into<String>) -> Self {
        Self {
            kind,
            text: text.into(),
        }
    }

    /// A correction the loop issues mid-turn.
    pub(crate) fn nudge(text: impl Into<String>) -> Self {
        Self::new(ScaffoldingKind::Nudge, text)
    }

    /// A state change the model must be told about.
    pub(crate) fn notice(text: impl Into<String>) -> Self {
        Self::new(ScaffoldingKind::Notice, text)
    }

    /// The loop re-driving work it has not finished.
    pub(crate) fn continuation(text: impl Into<String>) -> Self {
        Self::new(ScaffoldingKind::Continuation, text)
    }

    /// A wall-clock marker between tool rounds.
    pub(crate) fn time_marker(text: impl Into<String>) -> Self {
        Self::new(ScaffoldingKind::TimeMarker, text)
    }

    /// The message the model sees, and the one log line that makes the set
    /// countable by kind and by bytes.
    pub(crate) fn into_message(self) -> Message {
        tracing::debug!(
            target: "scaffolding",
            kind = self.kind.as_str(),
            bytes = self.text.len(),
            "mid-turn scaffolding injected"
        );
        Message::user(self.text)
    }
}

impl AgentContext {
    /// Add a scaffold to the live turn's context.
    pub(crate) fn add_scaffolding(&mut self, scaffold: Scaffolding) {
        self.add_message(scaffold.into_message());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::brain::provider::{ContentBlock, Role};

    /// The single text block a scaffold always produces.
    fn text_of(m: &Message) -> &str {
        match m.content.first() {
            Some(ContentBlock::Text { text }) => text.as_str(),
            other => panic!("expected one text block, got {other:?}"),
        }
    }

    #[test]
    fn a_scaffold_reaches_the_model_verbatim() {
        let s = Scaffolding::notice("[System: provider rotated]");
        assert_eq!(text_of(&s.into_message()), "[System: provider rotated]");
    }

    #[test]
    fn a_scaffold_is_a_user_message() {
        let m = Scaffolding::nudge("pick a tool").into_message();
        assert_eq!(m.role, Role::User);
    }

    #[test]
    fn every_kind_carries_a_distinct_log_label() {
        let labels = [
            ScaffoldingKind::TimeMarker.as_str(),
            ScaffoldingKind::Continuation.as_str(),
            ScaffoldingKind::Nudge.as_str(),
            ScaffoldingKind::Notice.as_str(),
        ];
        let mut seen = labels.to_vec();
        seen.sort_unstable();
        seen.dedup();
        assert_eq!(seen.len(), labels.len(), "log labels must be distinct");
    }
}
