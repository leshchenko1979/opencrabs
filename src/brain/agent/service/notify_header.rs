//! The `[session-notify …]` mechanical header (#1203, #1301): ONE module
//! owns both construction and parsing of the wire shape every notify
//! consumer shares (the `session_notify` tool, the A2A `session/notify`
//! handler, the telegram echo).
//!
//! THREE LINES, then a blank line and the message (lines 2 and 3 optional):
//!
//! ```text
//! [session-notify from=<addr>]
//! [session-notify-ctx reply=<token> name=<display name>]
//! [session-notify-reply: <sentence>]
//!
//! <message>
//! ```
//!
//! * Line 1 is the ADDRESS (the reply target, never rendered to a chat
//!   user). It keeps every pre-#1301 value: a bare session uuid, a
//!   `cli:<label>` tag, or a profile-scoped session URL. It must never
//!   carry `name=` or `reply=` — the CLI label contains a space and line
//!   1's bracket parser is strict, so a shape change there would drop the
//!   whole echo.
//! * Line 2 is optional, emitted iff `reply != no` OR a display name is
//!   known. `reply=` comes FIRST as one whitespace token; `name=` is LAST
//!   as the remainder to the closing `]`, so spaces and colons are free.
//! * Line 3 is emitted only when `reply != no` and carries the sentence
//!   the recipient must obey.
//!
//! `reply` vocabulary: `no` (default) | `sender` | `owner`. `no` emits no
//! instruction line and no reply token.
//!
//! All three lines are scaffolding: the parser strips every leading
//! `[session-notify` line from the visible body so the operator never sees
//! the address or the sentence.

use crate::channels::target_resolver;

/// The CLI lane's prefix inside the mechanical header (#23): the CLI verb
/// runs as a separate process with no sender session, so it stamps
/// `cli:<label>` instead of an address.
pub(crate) const CLI_SENDER_PREFIX: &str = "cli:";

/// Default sender label for CLI notifications (#23) — overridable via the
/// `sender` JSON-RPC param / the `--sender` CLI flag (owner amendment
/// 2026-08-28).
pub(crate) const DEFAULT_CLI_SENDER_LABEL: &str = "CLI tooling";

/// Opening of the optional context line (line 2).
const CTX_OPEN: &str = "[session-notify-ctx ";

/// Opening of the optional reply-instruction line (line 3).
const REPLY_OPEN: &str = "[session-notify-reply:";

/// Max chars of a display name — it rides line 2 and the receipt card.
pub(crate) const NAME_MAX_CHARS: usize = 64;

/// Who owes a reply to a notify (#1301).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum Reply {
    /// Nobody was asked (default): no reply token, no instruction line.
    #[default]
    No,
    /// The recipient answers the sender session — via `session_notify` to
    /// the `from=` address, never in its own channel.
    Sender,
    /// The recipient answers the human owner in its own channel/topic.
    Owner,
}

impl Reply {
    /// Parse a wire token (`no | sender | owner`). `None` for anything else,
    /// so the caller can refuse with the vocabulary.
    pub(crate) fn parse(token: &str) -> Option<Reply> {
        match token.trim() {
            "no" => Some(Reply::No),
            "sender" => Some(Reply::Sender),
            "owner" => Some(Reply::Owner),
            _ => None,
        }
    }

    /// The wire token when one is written: `None` for `No` (it emits no
    /// token — the ctx line omits `reply=` entirely).
    pub(crate) fn token(&self) -> Option<&'static str> {
        match self {
            Reply::No => None,
            Reply::Sender => Some("sender"),
            Reply::Owner => Some("owner"),
        }
    }

    /// The sentence line 3 carries when a reply is owed.
    pub(crate) fn instruction(&self) -> Option<&'static str> {
        match self {
            Reply::No => None,
            Reply::Sender => {
                Some("answer via session_notify to the from= address — not in your channel")
            }
            Reply::Owner => Some("answer the owner in your own channel/topic — not the sender"),
        }
    }

    /// The vocabulary in the refusal text: `no | sender | owner`.
    pub(crate) const VOCABULARY: &'static str = "no | sender | owner";
}

/// A parsed notify header (#1301): the address, the sender's display name
/// (if any) and the reply obligation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct NotifyHeader {
    /// Line 1's `from=` value: a session uuid, `cli:<label>`, or a
    /// profile-scoped session URL.
    pub addr: String,
    /// Line 2's `name=` — the sender's DISPLAY name, separate from the
    /// address. `None` when absent or empty.
    pub name: Option<String>,
    /// Line 2's `reply=` obligation, default [`Reply::No`].
    pub reply: Reply,
}

/// Sanitize a display name: strip `]`, `\n`, `\r`, truncate to
/// [`NAME_MAX_CHARS`]; empty or whitespace-only becomes `None`.
pub(crate) fn sanitize_name(raw: &str) -> Option<String> {
    let cleaned: String = raw
        .chars()
        .filter(|c| *c != ']' && *c != '\n' && *c != '\r')
        .take(NAME_MAX_CHARS)
        .collect();
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

/// Build the full mechanical context text (#1301): header lines, a blank
/// separator, then the message. ONE builder so the tool and the A2A handler
/// cannot drift on the wire shape.
pub(crate) fn notify_frame(addr: &str, name: Option<&str>, reply: Reply, message: &str) -> String {
    let name = name.and_then(sanitize_name);
    let mut out = format!("[session-notify from={addr}]");
    let reply_token = reply.token();
    if reply_token.is_some() || name.is_some() {
        out.push_str("\n[session-notify-ctx");
        if let Some(token) = reply_token {
            out.push_str(" reply=");
            out.push_str(token);
        }
        if let Some(n) = &name {
            out.push_str(" name=");
            out.push_str(n);
        }
        out.push(']');
    }
    if let Some(instruction) = reply.instruction() {
        out.push_str("\n[session-notify-reply: ");
        out.push_str(instruction);
        out.push(']');
    }
    out.push_str("\n\n");
    out.push_str(message);
    out
}

/// Is `addr` a well-formed line-1 value? A `cli:<label>` with a non-empty
/// label, a bare session uuid, or any target URL that names a session.
fn valid_addr(addr: &str) -> bool {
    if let Some(label) = addr.strip_prefix(CLI_SENDER_PREFIX) {
        return !label.trim().is_empty();
    }
    if uuid::Uuid::parse_str(addr).is_ok() {
        return true;
    }
    target_resolver::is_target_url(addr) && target_resolver::session_address(addr).is_some()
}

/// Parse the three-line notify header off a push's context text (#1301).
///
/// Returns `(Some(header), rest)` with every leading `[session-notify` line
/// consumed and `rest` trimmed of the blank separator — exactly what an echo
/// surface renders. A missing or malformed LINE 1 returns `(None, whole
/// text)`, byte-identical to the pre-#1301 behaviour (a malformed header
/// drops the whole echo).
///
/// Line 2 is tolerated: an unknown reply token or a missing `]` falls back
/// to the LEGACY reading (address only, no name, `Reply::No`) while the
/// scaffolding line is still consumed — `[session-notify-ctx` never leaks
/// into the visible body. Line 3 is consumed through its first `]`; a
/// malformed line 3 stops the parse there and consumes nothing.
pub(crate) fn parse_notify_header(text: &str) -> (Option<NotifyHeader>, &str) {
    let trimmed = text.trim_start();
    let Some(after_open) = trimmed.strip_prefix("[session-notify from=") else {
        return (None, trimmed);
    };
    let Some(close) = after_open.find(']') else {
        return (None, trimmed);
    };
    let addr = &after_open[..close];
    if !valid_addr(addr) {
        return (None, trimmed);
    }
    let mut rest = after_open[close + 1..].trim_start();
    let mut name: Option<String> = None;
    let mut reply = Reply::No;

    // Optional line 2: `[session-notify-ctx reply=<token> name=<name>]`.
    if let Some(after_ctx) = rest.strip_prefix(CTX_OPEN) {
        match after_ctx.find(']') {
            Some(end) => {
                let content = after_ctx[..end].trim();
                if let Some((parsed_reply, parsed_name)) = parse_ctx(content) {
                    reply = parsed_reply;
                    name = parsed_name;
                }
                // Whatever the content, the scaffolding line is consumed.
                rest = after_ctx[end + 1..].trim_start();
            }
            None => {
                // Unterminated ctx line: consume that line only (it is
                // scaffolding by its prefix), keep the legacy reading.
                rest = match after_ctx.split_once('\n') {
                    Some((_, tail)) => tail.trim_start(),
                    None => "",
                };
            }
        }
    }

    // Optional line 3: `[session-notify-reply: <sentence>]`.
    if let Some(after_reply) = rest.strip_prefix(REPLY_OPEN)
        && let Some(end) = after_reply.find(']')
    {
        rest = after_reply[end + 1..].trim_start();
    }

    (
        Some(NotifyHeader {
            addr: addr.to_string(),
            name,
            reply,
        }),
        rest,
    )
}

/// Parse the inside of the ctx line: an optional leading `reply=<token>`
/// whitespace token, then an optional `name=<remainder>`. `None` when the
/// reply token is unrecognised (the caller falls back to the legacy reading).
fn parse_ctx(content: &str) -> Option<(Reply, Option<String>)> {
    let mut rest = content.trim();
    let mut reply = Reply::No;
    if let Some(after) = rest.strip_prefix("reply=") {
        let (token, tail) = match after.find(char::is_whitespace) {
            Some(idx) => (&after[..idx], after[idx..].trim_start()),
            None => (after, ""),
        };
        reply = Reply::parse(token)?;
        rest = tail;
    }
    let name = rest.strip_prefix("name=").and_then(sanitize_name);
    Some((reply, name))
}
