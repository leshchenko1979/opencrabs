//! `git_gh` — read-only inspection through the `git` and `gh` CLIs.
//!
//! # Why one tool with a `tool` field, and no shell
//!
//! The model needs `git log`, `git diff`, `gh pr view` and friends *as data*
//! (argv it can loop over), not as a shell line it has to quote. This tool takes
//! `tool` (`"git"` or `"gh"`) plus `args` (a JSON array of strings) and spawns
//! exactly that binary with `.args(&args)` — never a shell, so nothing is
//! interpolated, globbed or re-parsed. A program in `run_code` can therefore
//! inspect a repo without the whole host surface `bash` would hand it.
//!
//! # The blocklist is the security posture
//!
//! This tool is for READ-only inspection. `validate_input` refuses a mutating
//! subcommand outright, before anything spawns, and the refusal says mutating
//! verbs go through `bash` where the owner's full approval flow applies. That
//! covers `git push`/`commit`/`checkout`/`reset`/…, `gh pr merge`/`issue
//! create`/…, and `gh api` with a mutating method or field (which implies POST).
//! Reads — `git log`, `git diff`, `git show`, `git status`, `gh issue view`,
//! `gh issue list`, `gh pr view`, `gh api … GET` — all pass.
//!
//! # Capabilities: `ExecuteShell` + `Network`, and NOT `SystemModification`
//!
//! `bash.rs` declares `ExecuteShell, SystemModification, Network` because it can
//! do all three. This tool invokes a process (`ExecuteShell`) and both binaries
//! can reach the network (`Network`: `gh` is API-only, `git ls-remote` is a
//! remote read). It does NOT declare `SystemModification`: with the blocklist in
//! place it cannot change the repo, the index, the working tree or any remote —
//! and declaring a capability the tool cannot exercise would make `plan_gate`'s
//! read-only reasoning a lie. The hints below say the same thing: `read_only:
//! true` is HONEST here because the blocklist is what makes it true, and the
//! blocklist tests are what keep it true.
//!
//! `requires_approval()` is nevertheless `true`, matching `bash.rs`'s stance that
//! executing an external binary always asks. The read-only hint is not an
//! approval bypass: the per-invocation gate is the owner's, decided by the
//! harness, not by the tool.

use super::error::{Result, ToolError};
use super::r#trait::{Tool, ToolCapability, ToolExecutionContext, ToolHints, ToolResult};
use crate::brain::agent::service::tool_loop::truncate_tool_output;
use async_trait::async_trait;
use serde_json::Value;
use std::collections::HashMap;
use std::time::Duration;
use tokio::process::Command;
use tokio::time::timeout;

/// Wall-clock cap on one `git`/`gh` invocation. Separate from
/// `[agent] codemode_timeout_secs`, which budgets the whole `run_code` program.
pub const GIT_GH_TIMEOUT_SECS: u64 = 30;

/// The only two binaries this tool will ever spawn.
const GIT: &str = "git";
const GH: &str = "gh";

/// `git` subcommands refused unconditionally: each writes the repository, the
/// index, the working tree, a file, or a remote.
const GIT_BLOCKED: &[&str] = &[
    "add",
    "am",
    "apply",
    "archive",
    "bisect",
    "bundle",
    "checkout",
    "cherry-pick",
    "clean",
    "clone",
    "commit",
    "daemon",
    "difftool",
    "fetch",
    "filter-branch",
    "filter-repo",
    "format-patch",
    "gc",
    "http-backend",
    "init",
    "maintenance",
    "merge",
    "mergetool",
    "mv",
    "notes",
    "prune",
    "pull",
    "push",
    "quiltimport",
    "rebase",
    "receive-pack",
    "reflog-delete",
    "replace",
    "repack",
    "request-pull",
    "reset",
    "restore",
    "revert",
    "rm",
    "send-email",
    "sparse-checkout",
    "stash",
    "switch",
    "symbolic-ref",
    "tag",
    "update-ref",
    "upload-pack",
];

/// `git` subcommands that are read-only in their listing form and mutating
/// otherwise. Each is refused unless it carries only its read form (see
/// [`git_conditional_reason`]).
const GIT_CONDITIONAL: &[&str] = &[
    "branch",
    "config",
    "remote",
    "reflog",
    "submodule",
    "worktree",
];

/// `gh` group/action pairs refused: each creates, edits, closes, merges,
/// deletes, or otherwise writes something.
///
/// Kept SORTED by `(group, action)` with no duplicate pairs, which is not
/// cosmetic: a sorted table is one where a missing entry is visible (the reader
/// sees the gap in the run of similar verbs) and a duplicated one is not, and
/// `git_gh_test.rs` asserts both properties so a hand-added entry lands in the
/// right place instead of at the bottom.
const GH_BLOCKED_PAIRS: &[(&str, &str)] = &[
    ("alias", "delete"),
    ("alias", "set"),
    ("auth", "login"),
    ("auth", "logout"),
    ("auth", "refresh"),
    ("auth", "setup-git"),
    ("auth", "switch"),
    // Printing a credential into program output is exfiltration, not inspection.
    ("auth", "token"),
    ("cache", "delete"),
    ("codespace", "cp"),
    ("codespace", "create"),
    ("codespace", "delete"),
    ("codespace", "rebuild"),
    ("codespace", "ssh"),
    ("codespace", "stop"),
    ("config", "clear-cache"),
    ("config", "set"),
    ("extension", "create"),
    ("extension", "exec"),
    ("extension", "install"),
    ("extension", "remove"),
    ("extension", "upgrade"),
    ("gist", "clone"),
    ("gist", "create"),
    ("gist", "delete"),
    ("gist", "edit"),
    ("gist", "rename"),
    ("issue", "close"),
    ("issue", "comment"),
    ("issue", "create"),
    ("issue", "delete"),
    ("issue", "develop"),
    ("issue", "edit"),
    ("issue", "lock"),
    ("issue", "pin"),
    ("issue", "reopen"),
    ("issue", "transfer"),
    ("issue", "unlock"),
    ("issue", "unpin"),
    ("label", "clone"),
    ("label", "create"),
    ("label", "delete"),
    ("label", "edit"),
    ("pr", "checkout"),
    ("pr", "close"),
    ("pr", "comment"),
    ("pr", "create"),
    ("pr", "edit"),
    ("pr", "lock"),
    ("pr", "merge"),
    ("pr", "ready"),
    ("pr", "reopen"),
    ("pr", "revert"),
    ("pr", "review"),
    ("pr", "unlock"),
    ("pr", "update-branch"),
    ("project", "close"),
    ("project", "copy"),
    ("project", "create"),
    ("project", "delete"),
    ("project", "edit"),
    ("project", "field-create"),
    ("project", "field-delete"),
    ("project", "item-add"),
    ("project", "item-archive"),
    ("project", "item-create"),
    ("project", "item-delete"),
    ("project", "item-edit"),
    ("project", "reopen"),
    ("release", "create"),
    ("release", "delete"),
    ("release", "download"),
    ("release", "edit"),
    ("release", "upload"),
    ("repo", "archive"),
    ("repo", "clone"),
    ("repo", "create"),
    ("repo", "delete"),
    ("repo", "deploy-key"),
    ("repo", "edit"),
    ("repo", "fork"),
    ("repo", "rename"),
    ("repo", "set-default"),
    ("repo", "sync"),
    ("repo", "unarchive"),
    ("ruleset", "create"),
    ("ruleset", "delete"),
    ("ruleset", "edit"),
    ("run", "cancel"),
    ("run", "delete"),
    ("run", "download"),
    ("run", "rerun"),
    ("secret", "delete"),
    ("secret", "remove"),
    ("secret", "set"),
    ("ssh-key", "add"),
    ("ssh-key", "delete"),
    ("variable", "delete"),
    ("variable", "set"),
    ("workflow", "delete"),
    ("workflow", "disable"),
    ("workflow", "enable"),
    ("workflow", "run"),
];

/// `gh` groups refused whatever the action: `browse` launches a browser, which
/// is a side effect this read-only tool must not have.
const GH_BLOCKED_GROUPS: &[&str] = &["browse"];

/// `gh api` methods that are read-only. Anything else is refused, and so is a
/// field/input flag (gh defaults to POST when fields are present).
const GH_API_READ_METHODS: &[&str] = &["GET", "HEAD", "OPTIONS"];

/// The `git_gh` tool. A unit struct, so `codemode::bindings` can construct it
/// fresh per context like the always-bound six.
pub struct GitGhTool;

/// Which binary one call invokes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Binary {
    Git,
    Gh,
}

impl Binary {
    fn as_str(self) -> &'static str {
        match self {
            Self::Git => GIT,
            Self::Gh => GH,
        }
    }
}

/// One validated call: the binary, its argv, and an optional cwd override.
struct Parsed {
    binary: Binary,
    args: Vec<String>,
    cwd: Option<String>,
}

/// Parses and validates the raw input into a [`Parsed`] call.
///
/// # Errors
/// [`ToolError::InvalidInput`] for a bad `tool`, a non-array or empty `args`, a
/// non-string element, a NUL byte, or a bad `cwd`.
fn parse(input: &Value) -> Result<Parsed> {
    let obj = input
        .as_object()
        .ok_or_else(|| ToolError::InvalidInput("git_gh input must be a JSON object".into()))?;

    let tool = obj.get("tool").and_then(Value::as_str).ok_or_else(|| {
        ToolError::InvalidInput(
            "`tool` is required and must be \"git\" or \"gh\" — this tool invokes ONE binary"
                .to_string(),
        )
    })?;
    let binary = match tool {
        GIT => Binary::Git,
        GH => Binary::Gh,
        other => {
            return Err(ToolError::InvalidInput(format!(
                "`tool` must be \"git\" or \"gh\", got {other:?}. This tool spawns exactly one of \
                 those two binaries; nothing else is reachable."
            )));
        }
    };

    let raw_args = obj.get("args").and_then(Value::as_array).ok_or_else(|| {
        ToolError::InvalidInput(
            "`args` is required and must be an ARRAY of strings (an argv vector, not a shell \
             command line)"
                .to_string(),
        )
    })?;
    if raw_args.is_empty() {
        return Err(ToolError::InvalidInput(
            "`args` is empty — pass the arguments as a non-empty array, e.g. [\"log\", \"-n\", \
             \"5\"]"
                .to_string(),
        ));
    }
    let mut args = Vec::with_capacity(raw_args.len());
    for (i, element) in raw_args.iter().enumerate() {
        let s = element.as_str().ok_or_else(|| {
            ToolError::InvalidInput(format!(
                "`args[{i}]` is not a string — every element must be a string. This tool takes an \
                 argv array and never a shell line, so it cannot accept numbers, nulls or nested \
                 arrays."
            ))
        })?;
        if s.contains('\0') {
            return Err(ToolError::InvalidInput(format!(
                "`args[{i}]` contains a NUL byte, which cannot be passed as a process argument"
            )));
        }
        args.push(s.to_string());
    }

    let cwd = match obj.get("cwd") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => Some(s.clone()),
        Some(_) => {
            return Err(ToolError::InvalidInput(
                "`cwd` must be a string path when present".to_string(),
            ));
        }
    };

    Ok(Parsed { binary, args, cwd })
}

/// Refuses a mutating subcommand. `Ok(())` means the call is read-only.
///
/// # Errors
/// [`ToolError::InvalidInput`] naming the blocked verb and pointing at `bash`.
fn check_blocked(binary: Binary, args: &[String]) -> Result<()> {
    let reason = match binary {
        Binary::Git => git_blocked_reason(args),
        Binary::Gh => gh_blocked_reason(args),
    };
    match reason {
        None => Ok(()),
        Some(why) => Err(ToolError::InvalidInput(format!(
            "git_gh is read-only and refuses `{why}`. Mutating git/gh verbs are not available \
             here — run them through `bash`, where the owner's approval flow applies to the exact \
             command."
        ))),
    }
}

/// The `git` subcommand, skipping global options (and the values of the ones
/// that take a separate argument, like `-C <dir>`).
fn git_subcommand(args: &[String]) -> Option<&str> {
    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        if a.starts_with('-') {
            if matches!(
                a,
                "-C" | "-c"
                    | "--git-dir"
                    | "--work-tree"
                    | "--namespace"
                    | "--exec-path"
                    | "--config-env"
            ) {
                i += 2;
            } else {
                i += 1;
            }
            continue;
        }
        return Some(a);
    }
    None
}

/// The tokens after the `git` subcommand.
fn git_rest(args: &[String]) -> &[String] {
    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        if a.starts_with('-') {
            i += if matches!(
                a,
                "-C" | "-c"
                    | "--git-dir"
                    | "--work-tree"
                    | "--namespace"
                    | "--exec-path"
                    | "--config-env"
            ) {
                2
            } else {
                1
            };
            continue;
        }
        return &args[i + 1..];
    }
    &[]
}

fn git_blocked_reason(args: &[String]) -> Option<String> {
    let sub = git_subcommand(args)?;
    if GIT_BLOCKED.contains(&sub) {
        return Some(format!("git {sub}"));
    }
    if GIT_CONDITIONAL.contains(&sub) {
        return git_conditional_reason(sub, git_rest(args))
            .map(|detail| format!("git {sub}{detail}"));
    }
    None
}

/// Whether a conditional `git` subcommand is in a MUTATING form.
///
/// `branch`, `remote`, `reflog`, `submodule`, `worktree` and `config` all have a
/// read form (`git branch -a`, `git remote -v`, `git config --get x`). Anything
/// that could create, move, delete, rename or rewrite is refused.
fn git_conditional_reason(sub: &str, rest: &[String]) -> Option<String> {
    let has = |needle: &str| rest.iter().any(|a| a == needle);
    match sub {
        "branch" => {
            // Any positional argument creates or renames a branch; the delete /
            // move / copy / force / upstream flags also write.
            let mutating_flag = [
                "-d",
                "-D",
                "--delete",
                "-m",
                "-M",
                "--move",
                "-c",
                "-C",
                "--copy",
                "-f",
                "--force",
                "-u",
                "--set-upstream-to",
                "--unset-upstream",
                "--edit-description",
                "-t",
                "--track",
            ]
            .iter()
            .any(|f| has(f));
            let positional = rest.iter().any(|a| !a.starts_with('-'));
            (mutating_flag || positional).then(|| " (branch mutation)".to_string())
        }
        "remote" => {
            let first = rest
                .iter()
                .find(|a| !a.starts_with('-'))
                .map(String::as_str);
            matches!(
                first,
                Some(
                    "add"
                        | "remove"
                        | "rm"
                        | "set-url"
                        | "set-head"
                        | "prune"
                        | "update"
                        | "rename"
                        | "set-branches"
                )
            )
            .then(|| " (remote mutation)".to_string())
        }
        "reflog" => {
            let first = rest
                .iter()
                .find(|a| !a.starts_with('-'))
                .map(String::as_str);
            matches!(first, Some("expire" | "delete" | "drop"))
                .then(|| " (reflog rewrite)".to_string())
        }
        "submodule" => {
            let first = rest
                .iter()
                .find(|a| !a.starts_with('-'))
                .map(String::as_str);
            matches!(
                first,
                Some("add" | "update" | "init" | "deinit" | "set-url" | "sync" | "foreach")
            )
            .then(|| " (submodule mutation)".to_string())
        }
        "worktree" => {
            let first = rest
                .iter()
                .find(|a| !a.starts_with('-'))
                .map(String::as_str);
            matches!(
                first,
                Some("add" | "remove" | "move" | "prune" | "repair" | "lock" | "unlock")
            )
            .then(|| " (worktree mutation)".to_string())
        }
        "config" => {
            // Only the explicit read verbs are allowed; `git config k v` writes.
            let read = ["--get", "--get-all", "--get-regexp", "--list", "-l"]
                .iter()
                .any(|f| has(f));
            (!read).then(|| " (config write)".to_string())
        }
        _ => None,
    }
}

/// The `gh` argument words, skipping flags and the values of flags that take a
/// separate argument (`-R owner/repo`, `-X POST`, `-f k=v`, …).
fn gh_words(args: &[String]) -> Vec<&str> {
    let mut words = Vec::new();
    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        if a.starts_with('-') {
            let takes_value = matches!(
                a,
                "-R" | "--repo"
                    | "-X"
                    | "--method"
                    | "-H"
                    | "--header"
                    | "-f"
                    | "--raw-field"
                    | "-F"
                    | "--field"
                    | "-q"
                    | "--jq"
                    | "-t"
                    | "--template"
                    | "-p"
                    | "--preview"
                    | "--hostname"
                    | "--input"
                    | "-L"
                    | "--limit"
                    | "--state"
                    | "--label"
                    | "--assignee"
                    | "--author"
                    | "--search"
                    | "--base"
                    | "--head"
                    | "--title"
                    | "--body"
            );
            i += if takes_value { 2 } else { 1 };
            continue;
        }
        words.push(a);
        i += 1;
    }
    words
}

/// The value of `-X`/`--method` (including the `--method=DELETE` form), if any.
fn gh_api_method(args: &[String]) -> Option<String> {
    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        if a == "-X" || a == "--method" {
            return args.get(i + 1).cloned();
        }
        if let Some(v) = a
            .strip_prefix("--method=")
            .or_else(|| a.strip_prefix("-X="))
        {
            return Some(v.to_string());
        }
        i += 1;
    }
    None
}

fn gh_blocked_reason(args: &[String]) -> Option<String> {
    let words = gh_words(args);
    let group = *words.first()?;
    if GH_BLOCKED_GROUPS.contains(&group) {
        return Some(format!("gh {group}"));
    }
    if group == "api" {
        return gh_api_blocked_reason(args);
    }
    let action = words.get(1).copied().unwrap_or("");
    if action.is_empty() {
        return None;
    }
    GH_BLOCKED_PAIRS
        .iter()
        .find(|(g, a)| *g == group && *a == action)
        .map(|(g, a)| format!("gh {g} {a}"))
}

/// `gh api` is read-only only for GET/HEAD/OPTIONS with no field/input flag.
fn gh_api_blocked_reason(args: &[String]) -> Option<String> {
    if let Some(method) = gh_api_method(args) {
        let upper = method.to_ascii_uppercase();
        if !GH_API_READ_METHODS.contains(&upper.as_str()) {
            return Some(format!("gh api -X {method}"));
        }
    }
    // A field or input flag makes `gh api` POST by default even with no -X.
    let writes = args.iter().any(|a| {
        matches!(
            a.as_str(),
            "-f" | "--raw-field" | "-F" | "--field" | "--input" | "-X=POST" | "--method=POST"
        ) || a.starts_with("--method=POST")
            || a.starts_with("-X=POST")
    });
    writes.then(|| "gh api with a mutating field/method".to_string())
}

#[async_trait]
impl Tool for GitGhTool {
    fn name(&self) -> &str {
        "git_gh"
    }

    fn description(&self) -> &str {
        "Read-only git/gh inspection: pass `tool` (\"git\" or \"gh\") and `args` (an array of \
         strings). Invokes exactly that binary with the argv, never a shell. Refuses mutating \
         subcommands (push, commit, checkout, pr merge, issue create, gh api POST, …) — those go \
         through `bash` with the owner's approval flow. Reads pass: git log/diff/show/status, \
         gh pr view, gh issue list, gh api GET. A read-only call still requires approval."
    }

    fn input_schema(&self) -> Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "tool": {
                    "type": "string",
                    "enum": ["git", "gh"],
                    "description": "Which binary to invoke. Exactly one; nothing else is reachable."
                },
                "args": {
                    "type": "array",
                    "items": { "type": "string" },
                    "description": "The argv vector for the binary, e.g. [\"log\", \"-n\", \"5\"]. Never a shell command line; each element is passed verbatim as one argument."
                },
                "cwd": {
                    "type": "string",
                    "description": "Optional: working directory (defaults to the session's repo/working directory)."
                }
            },
            "required": ["tool", "args"]
        })
    }

    fn capabilities(&self) -> Vec<ToolCapability> {
        // ExecuteShell: it spawns a process. Network: `gh` is API-only and
        // `git ls-remote` is a remote read. NOT SystemModification: the
        // blocklist means it cannot change the repo, index, tree or a remote.
        vec![ToolCapability::ExecuteShell, ToolCapability::Network]
    }

    fn hints(&self) -> ToolHints {
        // read_only is honest BECAUSE the blocklist refuses every mutating verb;
        // the blocklist tests are what keep this claim true. idempotent: two
        // `git log` calls change nothing. open_world: a `gh` call reaches the API.
        ToolHints {
            read_only: true,
            destructive: false,
            idempotent: true,
            open_world: true,
        }
    }

    fn requires_approval(&self) -> bool {
        true // Executing an external binary always requires approval (cf. bash.rs)
    }

    fn validate_input(&self, input: &Value) -> Result<()> {
        let parsed = parse(input)?;
        check_blocked(parsed.binary, &parsed.args)
    }

    async fn execute(&self, input: Value, context: &ToolExecutionContext) -> Result<ToolResult> {
        // Re-parse and re-check: `execute` must not trust that the caller ran
        // `validate_input` (a bound call from run_code goes through the tool's
        // own gate, but a direct caller may not).
        let parsed = parse(&input)?;
        check_blocked(parsed.binary, &parsed.args)?;

        let cwd = match parsed.cwd.as_deref() {
            Some(raw) => crate::brain::tools::error::resolve_tool_path(raw, &context.working_dir()),
            None => context.working_dir(),
        };
        if !cwd.is_dir() {
            return Ok(ToolResult::error(format!(
                "working directory does not exist or is not a directory: {}",
                cwd.display()
            )));
        }

        let mut cmd = Command::new(parsed.binary.as_str());
        // Reap the child if the timeout future is dropped (cf. bash.rs #1046).
        cmd.kill_on_drop(true)
            .args(&parsed.args)
            .current_dir(&cwd)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        // Same pager/credential-prompt normalisation bash uses: a `git log` must
        // never block on a pager, and a `gh` credential prompt would hang.
        crate::brain::tools::bash::apply_context_env(&mut cmd, context);

        let output = match timeout(Duration::from_secs(GIT_GH_TIMEOUT_SECS), cmd.output()).await {
            Ok(Ok(output)) => output,
            Ok(Err(e)) => {
                return Ok(ToolResult::error(format!(
                    "could not run `{}`: {e} — is it installed and on PATH?",
                    parsed.binary.as_str()
                )));
            }
            Err(_) => return Err(ToolError::Timeout(GIT_GH_TIMEOUT_SECS)),
        };

        let stdout = String::from_utf8_lossy(&output.stdout).to_string();
        let stderr = String::from_utf8_lossy(&output.stderr).to_string();
        let exit_code = output.status.code().unwrap_or(-1);

        let mut text = String::new();
        if !stdout.is_empty() {
            text.push_str(&stdout);
        }
        if !stderr.is_empty() {
            if !text.is_empty() {
                text.push_str("\n\n");
            }
            text.push_str(&stderr);
        }
        if text.is_empty() {
            text = "(no output)".to_string();
        }
        text.push_str(&format!("\n\n· exit={exit_code}"));
        let text = truncate_tool_output(&text);

        let result = if exit_code == 0 {
            ToolResult::success(text)
        } else {
            ToolResult {
                success: false,
                output: text,
                error: Some(format!(
                    "`{}` exited with code {exit_code}",
                    parsed.binary.as_str()
                )),
                metadata: HashMap::new(),
                images: Vec::new(),
            }
        };
        Ok(result.with_metadata("exit_code".to_string(), exit_code.to_string()))
    }
}
