//! What the harness OBSERVED about a child's round (#1205).
//!
//! # Why this is its own module
//!
//! [`ChildEvidence`] has two halves that are gathered at completely different
//! moments and by different means:
//!
//! * **from the event stream** — every [`ProgressEvent`] the child's engine
//!   already emits, accumulated as it arrives;
//! * **from git** — three bounded calls in the child's own directory, made
//!   once at exit.
//!
//! Both used to be thrown away. The event stream was in hand and only
//! `ToolStarted` was ever read (for the #1204 progress stamp); the git facts
//! were never asked for at all. The point of this module is that the ONE run
//! loop ([`super::child_run`]) can hand its callback a sink and call
//! [`EvidenceBuilder::finish`] once, without either half leaking into an
//! adapter.
//!
//! # Every field is an observation
//!
//! An absent value means the harness could not look, never that the answer was
//! "no". A `None` `head_sha` is not a child that committed nothing — it is a
//! child whose directory was not a repository. That distinction is why the git
//! leg is fail-soft all the way down: a missing `git`, a hung index lock, a
//! non-zero exit and a timeout all yield absent, and none of them can turn a
//! completed child into a failed one.
//!
//! # Why the exit code is usually absent
//!
//! [`CommandRun::exit_code`] is `Option` because `ProgressEvent::ToolCompleted`
//! carries `success` and not the code. Deriving one from the other would be a
//! fabrication in both directions: `grep` exits 1 on "no line matched" and the
//! harness counts that as SUCCESS (#663), and a command killed by a signal has
//! no code at all. What the record can state without guessing is WHICH command
//! ran — that is what a parent re-deriving the round by hand has to establish
//! first — so that is what it states.

use crate::brain::agent::ProgressEvent;
use crate::brain::agent::service::work_status::{ChildEvidence, CommandRun, ToolTally};
use std::collections::HashSet;
use std::path::Path;
use std::time::Duration;

/// How many paths [`ChildEvidence::files_written`] may carry.
///
/// A cap, not a target: the list is for "which files did this child touch", and
/// a child that touched more than this is better described by its report than
/// by a longer list. Hitting the cap sets [`ChildEvidence::truncated`] so a
/// reader never mistakes the list for the whole round.
const MAX_FILES: usize = 200;

/// How many entries [`ChildEvidence::commands`] may carry. Deduped before it is
/// counted, so a child that ran `git status` forty times costs one slot.
const MAX_COMMANDS: usize = 100;

/// How many commits [`ChildEvidence::commits`] may carry.
const MAX_COMMITS: usize = 100;

/// How long ONE `git` call may take before the field is left absent.
///
/// Bounded because this runs on a child's exit path: a hung git (a stale
/// `index.lock` is the common cause) must not be able to hold a finished child
/// open. Five seconds is long enough for `rev-list` on any real repository and
/// short enough that nobody waits on it.
const GIT_TIMEOUT: Duration = Duration::from_secs(5);

/// Tool names whose `path` input means "this file was written" (#1205).
///
/// `apply_patch` is named by the design and kept even though this codebase has
/// no such tool: the list is about what a WRITE looks like, and a future tool
/// joining it should not have to remember to come back here. An absent name
/// costs nothing — the loop simply never matches it.
const WRITE_TOOLS: &[&str] = &["write_file", "edit_file", "hashline_edit", "apply_patch"];

/// The shell tool whose `command` input is worth recording verbatim.
const SHELL_TOOL: &str = "bash";

/// Accumulates the event-stream half of [`ChildEvidence`] while a child runs.
///
/// One per round, shared behind a lock with the progress callback — the same
/// callback #1204 installed, which is why nothing new is emitted to gather
/// this.
#[derive(Debug, Default)]
pub(crate) struct EvidenceBuilder {
    files_written: Vec<String>,
    commands: Vec<CommandRun>,
    /// First-seen membership for [`Self::files_written`], so a dedupe does not
    /// turn an O(n²) scan of a 200-entry list into the hot path of every event.
    seen_files: HashSet<String>,
    tools: ToolTally,
    truncated: bool,
}

impl EvidenceBuilder {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// Fold one progress event into the tally.
    ///
    /// Synchronous and cheap by contract: this runs inside the child's progress
    /// callback, which is on the hot path of every tool call.
    pub(crate) fn observe(&mut self, event: &ProgressEvent) {
        match event {
            ProgressEvent::ToolStarted { .. } => {
                self.tools.started = self.tools.started.saturating_add(1);
            }
            ProgressEvent::ToolCompleted {
                tool_name,
                tool_input,
                success,
                ..
            } => {
                self.tools.completed = self.tools.completed.saturating_add(1);
                if !success {
                    self.tools.failed = self.tools.failed.saturating_add(1);
                }
                let name = tool_name.to_lowercase();
                if WRITE_TOOLS.contains(&name.as_str())
                    && let Some(path) = tool_input.get("path").and_then(|v| v.as_str())
                {
                    self.push_file(path);
                } else if name == SHELL_TOOL
                    && let Some(command) = tool_input.get("command").and_then(|v| v.as_str())
                {
                    self.push_command(command);
                }
            }
            // Every other event is streaming, thinking or compaction chatter —
            // none of it is an observation about the work.
            _ => {}
        }
    }

    /// Record a written path, first-seen order, deduped, capped.
    fn push_file(&mut self, path: &str) {
        let path = path.trim();
        if path.is_empty() || !self.seen_files.insert(path.to_string()) {
            return;
        }
        if self.files_written.len() >= MAX_FILES {
            // The path is still remembered as seen, so a repeat cannot slip in
            // behind the cap and reorder what the list claims.
            self.truncated = true;
            return;
        }
        self.files_written.push(path.to_string());
    }

    /// Record a shell command, first-seen order, deduped, capped.
    ///
    /// A repeat keeps its FIRST position — a reader wants the order the child
    /// first reached for things — and its exit code is not touched, because
    /// the event stream carries no code to update it with (see the module doc).
    fn push_command(&mut self, command: &str) {
        let command = command.trim();
        if command.is_empty() || self.commands.iter().any(|c| c.command == command) {
            return;
        }
        if self.commands.len() >= MAX_COMMANDS {
            self.truncated = true;
            return;
        }
        self.commands.push(CommandRun {
            command: command.to_string(),
            exit_code: None,
        });
    }

    /// Finish the record: attach the event half and add the git half.
    ///
    /// `cwd` is the directory the child actually worked in, resolved by the
    /// adapter that chose it. `None` — which is what a resume whose recorded
    /// tree was gone reports — leaves every git field absent. It is NEVER
    /// defaulted to `std::env::current_dir()`: the daemon's cwd on this box is
    /// a peer lane's checkout, and a fabricated `head_sha` is worse than an
    /// absent one.
    ///
    /// `base_sha` is the worktree's cut point (#1206), read off the record.
    /// Without it `commits` stays empty rather than listing every commit in the
    /// repository — a list of "all history" would read as the child's work,
    /// which is the opposite of the truth.
    pub(crate) async fn finish(
        self,
        cwd: Option<&Path>,
        base_sha: Option<String>,
    ) -> ChildEvidence {
        let mut evidence = ChildEvidence {
            base_sha,
            files_written: self.files_written,
            commands: self.commands,
            tools: self.tools,
            truncated: self.truncated,
            ..ChildEvidence::default()
        };

        let Some(cwd) = cwd else {
            return evidence;
        };

        if let Some(head) = git(cwd, &["rev-parse", "HEAD"]).await {
            let head = head.trim().to_string();
            if !head.is_empty() {
                evidence.head_sha = Some(head);
            }
        }

        // `status --porcelain` prints nothing at all for a clean tree, so an
        // empty body is the answer — and only a SUCCESSFUL call is allowed to
        // say so. An unreadable tree is not a clean one.
        if let Some(status) = git(cwd, &["status", "--porcelain"]).await {
            evidence.tree_clean = Some(status.trim().is_empty());
        }

        if let Some(base) = evidence.base_sha.clone() {
            let range = format!("{base}..HEAD");
            if let Some(list) = git(cwd, &["rev-list", &range]).await {
                let mut commits: Vec<String> = list
                    .lines()
                    .map(str::trim)
                    .filter(|line| !line.is_empty())
                    .map(str::to_string)
                    .collect();
                if commits.len() > MAX_COMMITS {
                    commits.truncate(MAX_COMMITS);
                    evidence.truncated = true;
                }
                evidence.commits = commits;
            }
        }

        evidence
    }
}

/// One bounded `git` call in `dir`, as its stdout on success.
///
/// `None` on ANY of: the binary missing, a non-zero exit, a timeout, or output
/// that is not UTF-8. All of them mean "could not look", which is exactly what
/// an absent evidence field says — and none of them may propagate, because a
/// child that finished must not be reclassified as failed by a `git` problem.
///
async fn git(dir: &Path, args: &[&str]) -> Option<String> {
    // The `Command` is BOUND before `output()`: that method borrows it, and a
    // future holding a borrow of a statement temporary does not outlive the
    // statement. `kill_on_drop` is what makes the timeout real — without it the
    // future is dropped while the git process keeps running, and a hung git
    // would outlive the very bound meant to contain it.
    let mut cmd = tokio::process::Command::new("git");
    cmd.arg("-C").arg(dir).args(args).kill_on_drop(true);
    let call = cmd.output();
    let output = tokio::time::timeout(GIT_TIMEOUT, call).await.ok()?.ok()?;
    if !output.status.success() {
        return None;
    }
    String::from_utf8(output.stdout).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn completed(name: &str, input: serde_json::Value, success: bool) -> ProgressEvent {
        ProgressEvent::ToolCompleted {
            tool_name: name.to_string(),
            tool_input: input,
            success,
            summary: String::new(),
            detached: None,
        }
    }

    fn started(name: &str) -> ProgressEvent {
        ProgressEvent::ToolStarted {
            tool_name: name.to_string(),
            tool_input: serde_json::Value::Null,
        }
    }

    #[tokio::test]
    async fn tool_calls_are_tallied_and_files_and_commands_recorded() {
        let mut builder = EvidenceBuilder::new();
        builder.observe(&started("write_file"));
        builder.observe(&completed("write_file", json!({"path": "src/a.rs"}), true));
        builder.observe(&started("bash"));
        builder.observe(&completed("bash", json!({"command": "cargo test"}), false));

        let evidence = builder.finish(None, None).await;
        assert_eq!(evidence.tools.started, 2);
        assert_eq!(evidence.tools.completed, 2);
        assert_eq!(evidence.tools.failed, 1);
        assert_eq!(evidence.files_written, vec!["src/a.rs".to_string()]);
        assert_eq!(evidence.commands.len(), 1);
        assert_eq!(evidence.commands[0].command, "cargo test");
        // The stream carries no code, and nothing is invented (#1205).
        assert_eq!(evidence.commands[0].exit_code, None);
        // No cwd means no git leg at all.
        assert_eq!(evidence.head_sha, None);
        assert_eq!(evidence.tree_clean, None);
    }

    #[tokio::test]
    async fn repeats_are_deduped_and_caps_set_truncated() {
        let mut builder = EvidenceBuilder::new();
        for _ in 0..5 {
            builder.observe(&completed("write_file", json!({"path": "src/a.rs"}), true));
        }
        assert_eq!(builder.finish(None, None).await.files_written.len(), 1);

        let mut builder = EvidenceBuilder::new();
        for i in 0..(MAX_FILES + 3) {
            builder.observe(&completed(
                "write_file",
                json!({"path": format!("src/f{i}.rs")}),
                true,
            ));
        }
        let evidence = builder.finish(None, None).await;
        assert_eq!(evidence.files_written.len(), MAX_FILES);
        assert!(evidence.truncated);
    }

    #[tokio::test]
    async fn command_cap_truncates_and_dedupes() {
        let mut builder = EvidenceBuilder::new();
        for _ in 0..4 {
            builder.observe(&completed("bash", json!({"command": "git status"}), true));
        }
        for i in 0..(MAX_COMMANDS + 2) {
            builder.observe(&completed(
                "bash",
                json!({"command": format!("echo {i}")}),
                true,
            ));
        }
        let evidence = builder.finish(None, None).await;
        assert_eq!(evidence.commands.len(), MAX_COMMANDS);
        assert_eq!(evidence.commands[0].command, "git status");
        assert!(evidence.truncated);
    }

    #[tokio::test]
    async fn non_writer_and_non_shell_tools_record_no_paths() {
        let mut builder = EvidenceBuilder::new();
        builder.observe(&completed("read_file", json!({"path": "src/a.rs"}), true));
        builder.observe(&completed("grep", json!({"pattern": "x"}), true));
        let evidence = builder.finish(None, None).await;
        assert!(evidence.files_written.is_empty());
        assert!(evidence.commands.is_empty());
        assert_eq!(evidence.tools.completed, 2);
    }
}
