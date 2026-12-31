//! Heavy-command guard for the `bash` tool (#1127).
//!
//! A `grep -r`, a name-based `find` or an `ls -R` walks the whole tree with no
//! bound. On this box that is measured, not theoretical: `find /root -name
//! "*.journal"` took 15m47s, a `grep -c` over two 300 MB logs hit the 120s
//! timeout, `grep -rn src/ --include=*.rs` took 90s, and `/proc/pressure/io`
//! read `avg10=92%` while they ran. The native `grep` and `glob` tools already
//! carry the same job under a 30s walk cap, a 500k entry cap and
//! `target/`, `node_modules/`, `.git/` pruning; `bash` carries none of that.
//!
//! So: classify the command, refuse it ONCE with a pointer at the native tool,
//! and obey a byte-for-byte repeat. The model may know something the classifier
//! does not — a `find -mtime` the glob tool cannot express, a tree the prunes
//! would hide — and refusing twice would just burn turns.
//!
//! # ⚠ DO NOT record a refusal into `record_bash_outcome` / `record_bash_block`
//!
//! `check_recent_failure` runs EARLIER in `execute()` and refuses with "you
//! already ran this and it failed". If this guard recorded its own refusal as a
//! failure, the model's second attempt would be swallowed by that earlier guard
//! and the OBEY path below could never run. The feature would look like it
//! works — the first refusal is real, the hint is real — and be dead on
//! arrival. This module therefore keeps its own state and touches nothing in
//! `bash.rs`'s retry-loop state.

use std::collections::{HashMap, VecDeque};
use std::sync::{OnceLock, RwLock};
use std::time::{Duration, Instant};
use uuid::Uuid;

/// How long a hinted command stays in the window. The point of the entry is
/// the model's NEXT attempt, seconds later; a repeat an hour later is a new
/// decision and gets a fresh hint.
pub(crate) const HEAVY_BASH_TTL: Duration = Duration::from_secs(600);

/// Attempts remembered per session. Enough to hold a handful of distinct heavy
/// commands without growing without bound.
pub(crate) const HEAVY_BASH_WINDOW: usize = 8;

/// Why a command is considered heavy. Pure classification, no state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum HeavyKind {
    /// `grep -r` / `egrep` / `fgrep` walking a directory tree.
    RecursiveGrep,
    /// `find` with only name/type filters — expressible as a glob.
    FindByName,
    /// `ls -R` / `ls --recursive`.
    LsRecursive,
    /// `rg` / `fd` / `fdfind` / `ag` / `ack` — not installed on this box.
    MissingFastCli,
}

/// One hinted attempt: the exact bytes and when they were first hinted.
#[derive(Debug)]
struct HeavyAttempt {
    command: String,
    first_seen: Instant,
}

fn heavy_bash_state() -> &'static RwLock<HashMap<Uuid, VecDeque<HeavyAttempt>>> {
    static STATE: OnceLock<RwLock<HashMap<Uuid, VecDeque<HeavyAttempt>>>> = OnceLock::new();
    STATE.get_or_init(|| RwLock::new(HashMap::new()))
}

/// Returns `Some(hint)` to REFUSE the call, `None` to ALLOW it.
///
/// First sighting of a heavy command is refused with a hint; an exact repeat
/// within `HEAVY_BASH_TTL` is obeyed.
pub(crate) fn check_heavy_bash(session_id: Uuid, command: &str) -> Option<String> {
    check_heavy_bash_at(session_id, command, Instant::now())
}

/// Injectable-clock variant of [`check_heavy_bash`], mirroring
/// `record_bash_outcome_at` — production passes `Instant::now()`, tests pass a
/// stale instant instead of sleeping.
pub(crate) fn check_heavy_bash_at(session_id: Uuid, command: &str, now: Instant) -> Option<String> {
    // Kill switch: the guard must be removable from a shell without a rebuild.
    if std::env::var("OC_BASH_GUARD").ok().as_deref() == Some("0") {
        return None;
    }

    let kind = classify_heavy(command)?;
    let normalized = command.trim();

    let Ok(mut state) = heavy_bash_state().write() else {
        return None;
    };
    let buf = state.entry(session_id).or_default();

    let repeated = buf.iter().any(|attempt| {
        attempt.command == normalized
            && now.saturating_duration_since(attempt.first_seen) < HEAVY_BASH_TTL
    });
    if repeated {
        tracing::info!(
            target: "bash_guard",
            "obeying repeated heavy command after hint: {normalized}"
        );
        return None;
    }

    buf.retain(|attempt| now.saturating_duration_since(attempt.first_seen) < HEAVY_BASH_TTL);
    buf.push_back(HeavyAttempt {
        command: normalized.to_string(),
        first_seen: now,
    });
    while buf.len() > HEAVY_BASH_WINDOW {
        buf.pop_front();
    }

    Some(hint(kind, normalized))
}

/// Drop every session's window. Tests only — the map is process-wide.
#[cfg(test)]
pub(crate) fn clear_heavy_bash_state() {
    if let Ok(mut state) = heavy_bash_state().write() {
        state.clear();
    }
}

// ── Classification ───────────────────────────────────────────────────

/// `find` predicates the glob tool cannot express: an mtime/size/perm filter,
/// or an action that does work per hit. A name-only `find` is a glob; these
/// are not, so they pass through untouched.
const FIND_UNEXPRESSIBLE: [&str; 8] = [
    "-mtime", "-mmin", "-size", "-exec", "-delete", "-perm", "-printf", "-cmin",
];

/// Does this `find` argument narrow the search in a way `glob` cannot express?
///
/// `-newer` is matched by prefix because it has eleven `-newerXY` spellings
/// (`-newermt`, `-newerat`, …) and all of them are time filters.
fn is_unexpressible_find_filter(token: &str) -> bool {
    token.starts_with("-newer") || FIND_UNEXPRESSIBLE.contains(&token)
}

/// Pure: classify a command string. Returns `None` when it is not heavy.
///
/// Every pipeline/list segment is classified separately: `cd /tmp && grep -rn
/// foo .` is as heavy as the grep alone. A segment whose command word is not a
/// walker (or a `grep` reading stdin — `gh pr view 1 | grep foo` is everywhere
/// on this box) contributes nothing.
pub(crate) fn classify_heavy(command: &str) -> Option<HeavyKind> {
    // A heredoc BODY is data the shell never executes (#1327): a
    // `cat > notes.md <<'EOF'` whose text quotes a recursive grep is a WRITE,
    // and refusing it blocks the lane from even filing a report about this
    // guard. Blank the bodies before segmenting, so the command line on either
    // side of the heredoc still classifies.
    let command = strip_heredoc_bodies(command);
    for segment in split_segments(&command) {
        let tokens = tokenize(&segment);
        let Some(index) = command_index(&tokens) else {
            continue;
        };
        let word = basename(&tokens[index]);
        let args = &tokens[index + 1..];
        match word {
            "grep" | "egrep" | "fgrep" => {
                if args.iter().any(|t| is_recursive_grep_flag(t)) {
                    return Some(HeavyKind::RecursiveGrep);
                }
            }
            "find" => {
                let searches_by_name = args
                    .iter()
                    .any(|t| matches!(t.as_str(), "-name" | "-iname" | "-type"));
                let filtered = args.iter().any(|t| is_unexpressible_find_filter(t));
                // A shallow `-maxdepth` is the bound this guard exists to
                // supply, already supplied: `find . -maxdepth 1 -type f` is
                // `ls` with extra words. A deep one (`-maxdepth 40`) is the
                // unbounded walk again, so only 1-3 counts as bounded.
                let bounded = args.windows(2).any(|pair| {
                    pair[0].as_str() == "-maxdepth"
                        && pair[1].parse::<u32>().is_ok_and(|depth| depth <= 3)
                });
                if searches_by_name && !filtered && !bounded {
                    return Some(HeavyKind::FindByName);
                }
            }
            "ls" => {
                if args
                    .iter()
                    .any(|t| t == "--recursive" || cluster_has_flag(t, &['R'], &LS_VALUE_OPTIONS))
                {
                    return Some(HeavyKind::LsRecursive);
                }
            }
            "rg" | "fd" | "fdfind" | "ag" | "ack" => return Some(HeavyKind::MissingFastCli),
            _ => {}
        }
    }
    None
}

/// Split on top-level `|`, `;`, `&` and newlines, ignoring separators inside
/// quotes or behind a backslash.
///
/// The character scan is the shared `crate::utils::shell_scan` pass, the same
/// one `command_label` and the long-command classifier use — a second
/// quote-tracking state machine here would drift from theirs.
fn split_segments(command: &str) -> Vec<String> {
    let mut segments = Vec::new();
    let mut current = String::new();
    for c in crate::utils::shell_scan::scan(command) {
        let is_syntax = !c.literal && !c.quote_mark;
        if is_syntax && matches!(c.ch, '|' | ';' | '&' | '\n') {
            segments.push(std::mem::take(&mut current));
        } else {
            current.push(c.ch);
        }
    }
    segments.push(current);

    segments
        .into_iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect()
}

/// Whitespace-split one segment, keeping quoted spans (and backslash-escaped
/// characters) inside a single token and dropping the quote marks themselves.
fn tokenize(segment: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut started = false;
    for c in crate::utils::shell_scan::scan(segment) {
        if !c.literal && !c.quote_mark && c.ch.is_whitespace() {
            if started {
                tokens.push(std::mem::take(&mut current));
                started = false;
            }
            continue;
        }
        if c.quote_mark {
            continue;
        }
        current.push(c.ch);
        started = true;
    }
    if started {
        tokens.push(current);
    }
    tokens
}

/// Index of the token that is the command word: leading `FOO=bar` assignments
/// and wrappers (`sudo`, `timeout 30`, `nice -n 5`, `env`, `nohup`, `time`,
/// `command`, `builtin`) are skipped, along with each wrapper's own flags.
fn command_index(tokens: &[String]) -> Option<usize> {
    let mut i = 0;
    while i < tokens.len() {
        if is_env_assignment(&tokens[i]) {
            i += 1;
            continue;
        }
        match tokens[i].as_str() {
            "sudo" => {
                i += 1;
                // sudo's own options, so `sudo -u root grep ...` still finds grep.
                while let Some(token) = tokens.get(i) {
                    if token.as_str() == "--" || !token.starts_with('-') {
                        break;
                    }
                    let takes_value = matches!(
                        token.as_str(),
                        "-u" | "-g" | "-p" | "-C" | "-U" | "-t" | "-r"
                    );
                    i += if takes_value { 2 } else { 1 };
                }
            }
            "nice" => {
                i += 1;
                if tokens.get(i).is_some_and(|t| t.as_str() == "-n") {
                    i += 2;
                } else if tokens.get(i).is_some_and(|t| t.starts_with('-')) {
                    i += 1;
                }
            }
            "timeout" => {
                i += 1;
                // `timeout -s TERM 30 cmd`: the flags come before the duration,
                // and `-s`/`-k` carry a value of their own.
                while let Some(token) = tokens.get(i) {
                    if !token.starts_with('-') {
                        break;
                    }
                    let takes_value =
                        matches!(token.as_str(), "-s" | "-k" | "--signal" | "--kill-after");
                    i += if takes_value { 2 } else { 1 };
                }
                if tokens.get(i).is_some_and(|t| is_duration(t)) {
                    i += 1;
                }
            }
            "env" => {
                i += 1;
                // `env -i FOO=bar cmd`, `env -u NAME cmd`.
                while let Some(token) = tokens.get(i) {
                    if !token.starts_with('-') {
                        break;
                    }
                    i += if token.as_str() == "-u" { 2 } else { 1 };
                }
            }
            // Shell builtins and job-control prefixes that only pass the command
            // through. `time` here is the keyword form, not /usr/bin/time.
            "nohup" | "time" | "command" | "builtin" => i += 1,
            _ => return Some(i),
        }
    }
    None
}

/// `/usr/bin/grep` → `grep`.
fn basename(word: &str) -> &str {
    word.rsplit('/').next().unwrap_or(word)
}

/// `FOO=bar` — pure setup, not the command word.
fn is_env_assignment(token: &str) -> bool {
    let Some((name, _)) = token.split_once('=') else {
        return false;
    };
    !name.is_empty()
        && name
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// A single-dash flag token (`-r`, `-rn`, `-laR`); long options are excluded.
fn is_short_flag(token: &str) -> bool {
    token.starts_with('-') && !token.starts_with("--") && token.len() > 1
}

/// Short `grep` options that take a VALUE. Every letter after one of these in
/// the same cluster is that option's argument, not a flag: `grep -er x file`
/// is the one-character pattern `r`, not a recursive grep (#1327).
const GREP_VALUE_OPTIONS: [char; 8] = ['e', 'f', 'm', 'A', 'B', 'C', 'd', 'D'];

/// Short `ls` options that take a VALUE (`-I PATTERN`, `-w COLS`, `-T COLS`).
const LS_VALUE_OPTIONS: [char; 3] = ['I', 'w', 'T'];

/// Does this short-flag cluster carry one of `targets` as a flag, before any
/// value-taking option swallows the rest of the cluster?
///
/// The cluster is read left to right: the first target found is a flag, and a
/// value-taking letter before it ends the scan — `-eR` is `-e R`, `-Re` is
/// recursive. A long option is never a cluster.
fn cluster_has_flag(token: &str, targets: &[char], value_options: &[char]) -> bool {
    if !is_short_flag(token) {
        return false;
    }
    for ch in token.chars().skip(1) {
        if targets.contains(&ch) {
            return true;
        }
        if value_options.contains(&ch) {
            return false;
        }
    }
    false
}

/// `--recursive`, or a short-flag cluster carrying `r`/`R` before any option
/// that takes a value (`-r`, `-R`, `-rn`, `-rni`, `-Rl`). A `grep` with no
/// recursive flag reads stdin or one file and must not classify.
fn is_recursive_grep_flag(token: &str) -> bool {
    token == "--recursive"
        || token == "--dereference-recursive"
        || cluster_has_flag(token, &['r', 'R'], &GREP_VALUE_OPTIONS)
}

/// Blank out the heredoc BODIES of a command, keeping every command line.
///
/// `cat > report.md <<'EOF' … EOF` writes text; the shell never runs the body.
/// The classifier works on segments of the command, so a body that QUOTES a
/// recursive grep — which is what a bug report about this guard does — was
/// refused as if it were the walk itself (#1327). Each body line is replaced
/// by an empty line so the surrounding command lines keep their shape.
///
/// Bodies are recognised the way the shell reads them: `<<`, an optional `-`
/// (leading tabs stripped), then the delimiter word (quoted or bare). The body
/// runs from the line after the command to the line that IS the delimiter.
fn strip_heredoc_bodies(command: &str) -> String {
    let mut out = String::with_capacity(command.len());
    let mut pending: VecDeque<(String, bool)> = VecDeque::new();

    for line in command.split_inclusive('\n') {
        let (body, newline) = match line.strip_suffix('\n') {
            Some(rest) => (rest, "\n"),
            None => (line, ""),
        };
        if !pending.is_empty() {
            // Inside a body every line is data: blank it, and close the body on
            // the delimiter line.
            let closes = pending.front().is_some_and(|(delimiter, strip_tabs)| {
                let candidate = if *strip_tabs {
                    body.trim_start_matches('\t')
                } else {
                    body
                };
                candidate == delimiter.as_str()
            });
            if closes {
                pending.pop_front();
            }
            out.push_str(newline);
            continue;
        }
        out.push_str(body);
        out.push_str(newline);
        collect_heredoc_delimiters(body, &mut pending);
    }

    out
}

/// Push the heredoc delimiters one command line opens, left to right.
///
/// Quote-aware through the shared `shell_scan` pass, so `echo "<<EOF"` and
/// `grep 'x' <<'EOF'` are told apart, and `<<<` (a here-string) is not a
/// heredoc at all.
fn collect_heredoc_delimiters(line: &str, out: &mut VecDeque<(String, bool)>) {
    let scanned = crate::utils::shell_scan::scan(line);
    let chars: Vec<char> = scanned.iter().map(|c| c.ch).collect();
    let mut i = 0;
    while i < chars.len() {
        let tag = scanned[i];
        if tag.literal || tag.quote_mark || tag.ch != '<' {
            i += 1;
            continue;
        }
        // `<` at the very end of the line has no `<<` to follow it.
        let opens_heredoc = chars.get(i + 1) == Some(&'<') && !scanned[i + 1].literal;
        if !opens_heredoc {
            i += 1;
            continue;
        }
        // `<<<` is a here-string, not a heredoc.
        if chars.get(i + 2) == Some(&'<') {
            i += 3;
            continue;
        }

        let mut j = i + 2;
        let strip_tabs = chars.get(j) == Some(&'-');
        if strip_tabs {
            j += 1;
        }
        while chars.get(j).is_some_and(|c| c.is_whitespace()) {
            j += 1;
        }

        // The delimiter word: quotes are removed, a backslash escapes.
        let mut delimiter = String::new();
        let mut quote: Option<char> = None;
        // Only a word that ENDS the command (or is followed by whitespace or a
        // redirection) is a heredoc delimiter. `$((1<<2))` parses `2` as a
        // "delimiter" and then ends on `)` — that is an arithmetic shift, not
        // a heredoc, and treating it as one would blank the rest of the command.
        let mut terminated = false;
        while j < chars.len() {
            let ch = chars[j];
            match quote {
                Some(q) if ch == q => quote = None,
                Some(_) => delimiter.push(ch),
                None if ch == '\'' || ch == '"' => quote = Some(ch),
                None if ch == '\\' => {
                    j += 1;
                    if let Some(next) = chars.get(j) {
                        delimiter.push(*next);
                    }
                }
                None if ch.is_whitespace() || matches!(ch, ';' | '|' | '&' | '>' | '<') => {
                    terminated = true;
                    break;
                }
                None if matches!(ch, '(' | ')') => break,
                None => delimiter.push(ch),
            }
            j += 1;
        }
        if j >= chars.len() {
            terminated = true;
        }

        if terminated && !delimiter.is_empty() {
            out.push_back((delimiter, strip_tabs));
        }
        i = j.max(i + 2);
    }
}

/// `30`, `30s`, `1m` — the duration `timeout` takes before the wrapped command.
fn is_duration(token: &str) -> bool {
    !token.is_empty()
        && token
            .chars()
            .all(|c| c.is_ascii_digit() || matches!(c, 's' | 'm' | 'h' | 'd'))
}

// ── Hint ─────────────────────────────────────────────────────────────

/// The native replacement for `kind`, with concrete argument names.
fn native_replacement(kind: HeavyKind) -> &'static str {
    match kind {
        HeavyKind::RecursiveGrep => {
            "grep(pattern=\"<pattern>\", path=\"<dir>\", file_pattern=\"*.rs\")"
        }
        HeavyKind::FindByName => "glob(pattern=\"**/*.journal\", base_dir=\"<dir>\")",
        HeavyKind::LsRecursive => "glob(pattern=\"**/*\", base_dir=\"<dir>\")",
        HeavyKind::MissingFastCli => {
            "grep(pattern=..., path=...) or glob(pattern=..., base_dir=...) \
             (`rg`/`fd`/`ag`/`ack` are not installed on this box)"
        }
    }
}

/// What the model reads instead of a stalled turn. Kept under ~1200 chars.
///
/// ORDERED BY COST TO THE READER (#1327): the repeat sentence needs no new
/// information, so it goes FIRST — a lane that reads only paragraph one must
/// already have the cheapest way past the refusal. The alternatives that
/// require REWRITING the command follow it. Before this the sentence sat third,
/// behind two rewrites, and read as "if you insist" — a lane stopped at the
/// wall and cost a round trip.
///
/// Assembled line by line rather than as one multi-line literal: a `\`-continued
/// string keeps the indent spaces before the backslash, which would spray runs
/// of blanks through text the model is meant to read.
fn hint(kind: HeavyKind, command: &str) -> String {
    let shown: String = command.chars().take(200).collect();
    let mut out = String::new();

    out.push_str("Refused: `");
    out.push_str(&shown);
    out.push_str("` walks the tree unbounded. ");
    out.push_str("**Already bounded? If so, repeat this exact command and it will run** — ");
    out.push_str("the guard refuses a walk once and obeys a byte-for-byte repeat.\n\n");

    out.push_str("Otherwise use the native tool instead: ");
    out.push_str(native_replacement(kind));
    out.push_str("\nIt is bounded (30s walk cap, 500k entries) and prunes ");
    out.push_str("target/, node_modules/, .git/. `file_pattern` is optional — omit it ");
    out.push_str("to scan every file (extensionless `oc-*` tools included).\n\n");

    out.push_str("If the hits feed a follow-up read, run_code keeps it to one ");
    out.push_str("round-trip instead of several:\n");
    out.push_str("run_code(code=\"hits = grep(pattern='...', path='...')\n");
    out.push_str("for line in hits.splitlines()[:20]:\n");
    out.push_str("    print(read_file(path=line.split(':')[0]))\")\n\n");

    out.push_str("Why refusing: an unbounded walk can stall the turn for minutes ");
    out.push_str("(measured: a bare `find /root -name \"*.journal\"` took 15m47s ");
    out.push_str("while `/proc/pressure/io` sat at avg10=92%).");
    out
}
