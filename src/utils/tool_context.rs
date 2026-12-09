//! Tool context hint extraction for channel display.
//!
//! Extracts a short, meaningful description from a tool's input parameters
//! so channels can show what each tool call is doing (e.g. "grep (`pattern`)").

use super::sanitize::redact_tool_input;
use super::string::{tilde_home, truncate_middle};

/// Extract a short, meaningful context hint from a tool's input for channel display.
/// Runs the input through the secret sanitizer first so no API keys or tokens
/// can leak into the streaming indicator via command or url fields.
/// Returns a formatted string like ` ("hint")` or empty string if no hint found.
pub fn tool_context_hint(name: &str, input: &serde_json::Value) -> String {
    let safe = redact_tool_input(input);
    // Bash gets the TUI's labeler plus its own cap ladder (#1135): the raw
    // command middle-truncated to 80 bytes kept `cd <path>` at the head and
    // `| tail -40` at the tail and deleted every argument that named the work.
    // `command_label` already drops the preamble, so the two surfaces cannot
    // drift. Non-bash hints keep the 80-byte middle truncation below, which is
    // right for a path or a pattern — the bash arm is the only one that has a
    // labeler to own its own cap.
    if name == "bash" {
        return safe
            .get("command")
            .and_then(|v| v.as_str())
            .map(|cmd| {
                let tilde = tilde_home(cmd);
                super::command_label::bash_flow_label(&tilde, super::command_label::BASH_LABEL_CAP)
            })
            .unwrap_or_default();
    }
    // `run_code` returns early for the same reason bash does: the shared tail
    // below middle-truncates every hint to 80 bytes, which would undo the
    // ladder's work. A program's only string field is its whole source, so the
    // generic fallback dumped raw Python into the row and cut it mid-statement;
    // it now renders as a joined statement list under its own cap (#1156).
    if name == "run_code" {
        return safe
            .get("code")
            .and_then(|v| v.as_str())
            .map(|code| {
                let label = super::command_label::code_flow_label(
                    code,
                    super::command_label::CODE_LABEL_CAP,
                );
                if label.is_empty() {
                    format!("{} line(s)", code.lines().count())
                } else {
                    label
                }
            })
            .unwrap_or_default();
    }
    let hint: Option<String> = match name {
        "read" | "read_file" | "write" | "write_file" | "edit" | "edit_file" => safe
            .get("path")
            .or_else(|| safe.get("file_path"))
            .and_then(|v| v.as_str())
            .map(String::from),
        "glob" => safe
            .get("pattern")
            .and_then(|v| v.as_str())
            .map(String::from),
        "grep" => safe
            .get("pattern")
            .and_then(|v| v.as_str())
            .map(String::from),
        "ls" => safe.get("path").and_then(|v| v.as_str()).map(String::from),
        "http_request" | "web_fetch" => safe.get("url").and_then(|v| v.as_str()).map(String::from),
        "brave_search" | "exa_search" | "web_search" | "index_search" | "memory_search" => {
            safe.get("query").and_then(|v| v.as_str()).map(String::from)
        }
        "session_search" => {
            if let Some(q) = safe
                .get("query")
                .and_then(|v| v.as_str())
                .filter(|s| !s.trim().is_empty())
            {
                Some(q.trim().to_string())
            } else if let Some(title) = safe
                .get("title_contains")
                .and_then(|v| v.as_str())
                .filter(|s| !s.trim().is_empty())
            {
                Some(format!("title: {}", title.trim()))
            } else if let Some(op) = safe
                .get("operation")
                .and_then(|v| v.as_str())
                .filter(|s| !s.trim().is_empty())
            {
                if let Some(status) = safe
                    .get("status")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.trim().is_empty() && *s != "all")
                {
                    Some(format!("{} ({})", op.trim(), status.trim()))
                } else {
                    Some(op.trim().to_string())
                }
            } else {
                None
            }
        }
        "session_notify" => {
            let action = safe
                .get("action")
                .and_then(|v| v.as_str())
                .unwrap_or("send");
            if action == "status" {
                let id = safe
                    .get("notify_id")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .trim();
                if id.is_empty() {
                    Some("status".to_string())
                } else {
                    Some(format!("status {}", id))
                }
            } else {
                let msg = safe
                    .get("message")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .trim();
                if !msg.is_empty() {
                    let first_line = msg
                        .lines()
                        .find(|l| !l.trim().is_empty())
                        .unwrap_or(msg)
                        .trim();
                    Some(first_line.to_string())
                } else {
                    safe.get("target_session")
                        .and_then(|v| v.as_str())
                        .filter(|s| !s.trim().is_empty())
                        .map(|target| format!("to {}", target.trim()))
                }
            }
        }
        "telegram_send" | "discord_send" | "slack_send" | "trello_send" => safe
            .get("action")
            .and_then(|v| v.as_str())
            .map(String::from),
        "agent" | "Agent" => safe
            .get("description")
            .and_then(|v| v.as_str())
            .map(String::from),
        "cron_manage" => {
            let action = safe.get("action").and_then(|v| v.as_str()).unwrap_or("?");
            let name = safe.get("name").and_then(|v| v.as_str());
            match (action, name) {
                ("list", _) => Some("list jobs".to_string()),
                (act, Some(n)) => Some(format!("{} '{}'", act, n)),
                (act, None) => Some(act.to_string()),
            }
        }
        "plan" => {
            let op = safe
                .get("operation")
                .and_then(|v| v.as_str())
                .unwrap_or("?");
            let title = safe
                .get("title")
                .or_else(|| safe.get("name"))
                .and_then(|v| v.as_str());
            match title {
                Some(t) => Some(format!("{}: {}", op, t)),
                None => Some(op.to_string()),
            }
        }
        "task_manager" => {
            let op = safe
                .get("operation")
                .and_then(|v| v.as_str())
                .unwrap_or("?");
            let title = safe.get("title").and_then(|v| v.as_str());
            match title {
                Some(t) => Some(format!("{}: {}", op, t)),
                None => Some(op.to_string()),
            }
        }
        "lsp" => safe
            .get("operation")
            .and_then(|v| v.as_str())
            .map(String::from),
        // Fallback: build "action: detail" from common field patterns
        _ => safe.as_object().and_then(|m| {
            let action = m
                .get("action")
                .or_else(|| m.get("operation"))
                .and_then(|v| v.as_str());
            let detail_keys = [
                "name",
                "prompt",
                "query",
                "path",
                "file_path",
                "pattern",
                "description",
                "title",
                "url",
                "command",
                "id",
                "job_id",
            ];
            let detail = detail_keys
                .iter()
                .find_map(|k| m.get(*k).and_then(|v| v.as_str()));

            match (action, detail) {
                (Some(act), Some(det)) => Some(format!("{}: {}", act, det)),
                (None, Some(det)) => Some(det.to_string()),
                (Some(act), None) => {
                    // Action-only — find any other string field
                    let other = m
                        .iter()
                        .find(|(k, v)| *k != "action" && *k != "operation" && v.is_string())
                        .and_then(|(_, v)| v.as_str());
                    match other {
                        Some(o) => Some(format!("{}: {}", act, o)),
                        None => Some(act.to_string()),
                    }
                }
                (None, None) => m.values().find_map(|v| match v {
                    serde_json::Value::String(s) if !s.is_empty() => Some(s.clone()),
                    serde_json::Value::Number(n) => Some(n.to_string()),
                    _ => None,
                }),
            }
        }),
    };
    match hint {
        Some(h) if !h.is_empty() => {
            // Collapse $HOME → ~ first so the truncation budget is spent on
            // meaningful suffix instead of the user's home prefix. Then
            // middle-truncate so filenames / final args survive (much more
            // informative than the leading directory components that the
            // old tail-truncation kept).
            let tilde = tilde_home(&h);
            let truncated = truncate_middle(&tilde, 80);
            truncated.to_string()
        }
        _ => String::new(),
    }
}

/// Raw, untruncated status source for a tool call: the redacted bash `command`,
/// verbatim. This is the input the flow's `#`-comment status extractor reads
/// (#482/#488) — it must NOT be decorated or truncated like `tool_context_hint`.
/// The display hint wraps the command as `` (`…`) `` and middle-truncates to 80
/// bytes, which drops a first-line `#` comment (the wrapper prefix hides the
/// leading `#`) and can elide comments mid-command; feeding that to the
/// extractor was the #488 bug. Empty for non-bash tools (the extractor only
/// runs on bash lines).
pub fn tool_status_source(name: &str, input: &serde_json::Value) -> String {
    if name != "bash" {
        return String::new();
    }
    redact_tool_input(input)
        .get("command")
        .and_then(|v| v.as_str())
        .map(String::from)
        .unwrap_or_default()
}
