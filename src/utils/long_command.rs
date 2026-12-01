//! Which shell commands are long enough to run detached (#722).
//!
//! A command is detached when it *starts* one of the known long tasks. It is
//! deliberately not enough for the text to contain one: a heredoc writing a
//! report that names a build step, a `grep` for the phrase, or an interpreter
//! script whose body inserts one into a source file all finish in
//! milliseconds. Detaching those buys nothing and costs a full turn, because
//! the tool returns immediately and the completion arrives as an injected
//! message that starts another one. Detaching a file-writing heredoc is worse
//! than useless: the turn ends before the write has landed.
//!
//! Anything ambiguous stays inline. That is the pre-#722 behaviour and the
//! safe direction to fail in: an inline command that turns out to be long only
//! risks the 600s cap, while a wrongly detached one costs a turn every time.

use crate::utils::shell_scan;

/// Command prefixes that mark a genuinely long-running task.
const KNOWN_LONG_MARKERS: &[&str] = &[
    "cargo test",
    "cargo build",
    "cargo run",
    "cargo clippy",
    "npm test",
    "npm run build",
    "pnpm test",
    "pnpm build",
    "yarn test",
    "yarn build",
    "npx remotion render",
    "remotion render",
    "gh run watch",
    "gh pr checks --watch",
];

/// What bash should do with a command, and why.
///
/// The `why` exists for the log line: when a command that looks long runs
/// inline anyway, the reason has to be visible without a rebuild. Working out
/// which of these two cases had fired cost a full log archaeology session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Detach {
    /// `marker` starts a command here: run it detached.
    Yes { marker: &'static str },
    /// `marker` starts a command, wrapped in a `timeout` whose cap is at least
    /// the caller's inline deadline — long enough that detaching up front beats
    /// churning the turn toward the deadline. Run it detached.
    Wrapped { marker: &'static str },
    /// `marker` starts a command, wrapped in a `timeout` that caps the run
    /// BELOW the deadline: it finishes inside the window on its own, so
    /// detaching would spend a turn to save nothing. Run inline.
    WrappedShort { marker: &'static str, cap: u64 },
    /// `marker` appears, but only as data. Run inline.
    Mentioned { marker: &'static str },
    /// No marker at all. Run inline.
    No,
}

/// Decide how `command` should run, and record why.
///
/// `inline_deadline_secs` is the caller's own deadline — how long the run may
/// hold the turn before it is handed over. It is a parameter rather than a
/// constant because it is what a `timeout` wrapper's cap is measured against
/// (#1149): a wrapper that caps the run below it finishes inline on its own.
pub fn classify(command: &str, inline_deadline_secs: u64) -> Detach {
    let shell = shell_scan::blank_quoted(&strip_heredoc_bodies(command)).to_lowercase();
    let lower = command.to_lowercase();
    let mut mentioned = None;
    // A short-capped wrapper must not hide a bare long command elsewhere in the
    // same line (`timeout 5 cargo test; cargo build`), so it is remembered and
    // only returned once no unwrapped marker turned up.
    let mut wrapped_short = None;

    for marker in KNOWN_LONG_MARKERS {
        match command_position(&shell, marker) {
            Some(Wrapper::Bare) => return Detach::Yes { marker },
            Some(Wrapper::Timeout(cap)) if cap >= inline_deadline_secs => {
                return Detach::Wrapped { marker };
            }
            Some(Wrapper::Timeout(cap)) => {
                wrapped_short.get_or_insert((*marker, cap));
            }
            None => {}
        }
        if mentioned.is_none() && lower.contains(marker) {
            mentioned = Some(*marker);
        }
    }
    if let Some((marker, cap)) = wrapped_short {
        return Detach::WrappedShort { marker, cap };
    }
    match mentioned {
        Some(marker) => Detach::Mentioned { marker },
        None => Detach::No,
    }
}

/// Is `command` a known long-running task that should run in the background?
pub fn is_known_long(command: &str, inline_deadline_secs: u64) -> bool {
    matches!(
        classify(command, inline_deadline_secs),
        Detach::Yes { .. } | Detach::Wrapped { .. }
    )
}

/// How a command position was reached.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Wrapper {
    /// Directly after a command boundary, or at the head of the line.
    Bare,
    /// Behind a `timeout` wrapper whose cap is `cap` seconds.
    Timeout(u64),
}

/// Where `marker` sits inside `shell`, if it starts a command at all.
fn command_position(shell: &str, marker: &str) -> Option<Wrapper> {
    shell
        .match_indices(marker)
        .find_map(|(at, _)| position_kind(&shell[..at]))
}

/// Drop heredoc bodies, keeping the line that opens them. A body is data
/// written to a file or fed to an interpreter, never a command this shell runs.
fn strip_heredoc_bodies(command: &str) -> String {
    let mut out: Vec<&str> = Vec::new();
    let mut lines = command.lines();
    while let Some(line) = lines.next() {
        out.push(line);
        let Some(delim) = heredoc_delimiter(line) else {
            continue;
        };
        for body in lines.by_ref() {
            if body.trim() == delim {
                break;
            }
        }
    }
    out.join("\n")
}

/// The delimiter word of the first heredoc opened on `line`, if any. Handles
/// `<<EOF`, `<<-EOF`, `<<'EOF'` and `<<"EOF"`; `<<<` is a here-string, not one.
fn heredoc_delimiter(line: &str) -> Option<String> {
    let bytes = line.as_bytes();
    let mut i = 0;
    while i + 1 < bytes.len() {
        if bytes[i] != b'<' || bytes[i + 1] != b'<' {
            i += 1;
            continue;
        }
        if bytes.get(i + 2) == Some(&b'<') {
            i += 3;
            continue;
        }
        let mut j = i + 2;
        if bytes.get(j) == Some(&b'-') {
            j += 1;
        }
        while matches!(bytes.get(j), Some(&b' ') | Some(&b'\t')) {
            j += 1;
        }
        let quote = match bytes.get(j) {
            Some(&b'\'') => Some(b'\''),
            Some(&b'"') => Some(b'"'),
            _ => None,
        };
        if quote.is_some() {
            j += 1;
        }
        let start = j;
        while let Some(&c) = bytes.get(j) {
            match quote {
                Some(q) if c == q => break,
                Some(_) => j += 1,
                None if c.is_ascii_alphanumeric() || c == b'_' => j += 1,
                None => break,
            }
        }
        if j > start {
            return Some(line[start..j].to_string());
        }
        i = j.max(i + 2);
    }
    None
}

/// How the text preceding a marker ends: a command boundary, and whether a
/// `timeout` wrapper sits between that boundary and the marker.
///
/// A wrapper is transparent here (#1149): `timeout 1800 cargo test` starts
/// `cargo test`, and that is the shape a caller reaches for *because* the run
/// is long. It is parsed rather than matched, because its duration sits between
/// it and the command — which is why `time` (no argument) already worked and
/// `timeout` did not.
fn position_kind(prefix: &str) -> Option<Wrapper> {
    let trimmed = prefix.trim_end_matches([' ', '\t']);
    let Some(last) = trimmed.chars().last() else {
        // Head of the line.
        return Some(Wrapper::Bare);
    };
    if SEGMENT_BREAKS.contains(&last) {
        return Some(Wrapper::Bare);
    }
    let last_word = trimmed.rsplit([' ', '\t', '\n']).next().unwrap_or_default();
    if matches!(
        last_word,
        "do" | "then" | "else" | "time" | "exec" | "nohup"
    ) {
        return Some(Wrapper::Bare);
    }
    timeout_wrapper_cap_at(trimmed).map(Wrapper::Timeout)
}

/// Characters that end a command segment, so what follows them starts a
/// command in its own right.
const SEGMENT_BREAKS: [char; 8] = [';', '&', '|', '(', '{', '\n', '`', ')'];

/// When `prefix` ends with a complete `timeout [OPTIONS] DURATION` that itself
/// sits at a command boundary, the wrapper's cap in seconds.
///
/// This is the PREFIX form: `prefix` stops where the wrapped command begins, so
/// the duration is the last word. See [`parse_timeout_head`].
fn timeout_wrapper_cap_at(prefix: &str) -> Option<u64> {
    let start = prefix
        .char_indices()
        .rfind(|(_, c)| SEGMENT_BREAKS.contains(c))
        .map(|(i, c)| i + c.len_utf8())
        .unwrap_or(0);
    parse_timeout_head(&prefix[start..], DurationIs::Last)
}

/// Whether the duration must end the text it is parsed from.
#[derive(Clone, Copy, PartialEq, Eq)]
enum DurationIs {
    /// The text stops at the wrapped command, so nothing may follow the
    /// duration (`timeout 1800 ` read as a prefix before `cargo test`).
    Last,
    /// The wrapped command follows the duration (`timeout 1800 cargo test`
    /// read as a whole command line).
    FollowedByCommand,
}

/// Parse `timeout [OPTIONS] DURATION …` from `text`, which must begin with the
/// wrapper once any argument-less prefixes are skipped.
///
/// The two callers need opposite rules about what may follow the duration, and
/// conflating them is what made `timeout_wrapper_cap` return `None` for every
/// real command while `classify` worked: a prefix ends AT the wrapped command,
/// a whole command line continues past it.
fn parse_timeout_head(text: &str, duration_is: DurationIs) -> Option<u64> {
    let words: Vec<&str> = text.split_whitespace().collect();
    // Skip wrappers that take no argument of their own, so a nested form
    // (`time timeout 1800 cargo test`, `nohup timeout …`) still reads.
    let mut head = 0;
    while matches!(
        words.get(head).copied(),
        Some("time") | Some("exec") | Some("nohup") | Some("do") | Some("then") | Some("else")
    ) {
        head += 1;
    }
    if words.get(head).copied() != Some("timeout") {
        return None;
    }
    // Flags that take a separate value, so the word after one is theirs rather
    // than a duration: `timeout -k 5 1800 cargo test`.
    let mut value_owed = false;
    for (i, word) in words.iter().enumerate().skip(head + 1) {
        if value_owed {
            value_owed = false;
            continue;
        }
        if matches!(*word, "-k" | "--kill-after" | "-s" | "--signal") {
            value_owed = true;
            continue;
        }
        if word.starts_with('-') {
            continue;
        }
        // The first bare word is the DURATION. In prefix form it has to be the
        // last word too, or the text is not a wrapper ending at a command.
        if duration_is == DurationIs::Last && i + 1 != words.len() {
            return None;
        }
        return parse_duration_secs(word);
    }
    None
}

/// Does `command` invoke `timeout(1)` at the head of any command segment?
///
/// Used for reporting: GNU `timeout` exits **124** when its own cap fired, so a
/// 124 on a command that runs `timeout` is almost always the wrapper killing the
/// run rather than the command failing. Without this the two are
/// indistinguishable to the caller, which is how a wrapper kill reads as a
/// failed ship (#1149).
pub fn has_timeout_wrapper(command: &str) -> bool {
    let shell = shell_scan::blank_quoted(&strip_heredoc_bodies(command)).to_lowercase();
    shell
        .split(|c: char| SEGMENT_BREAKS.contains(&c))
        .any(|segment| segment.split_whitespace().next() == Some("timeout"))
}

/// The `timeout` wrapper's cap in seconds when `command` starts with one.
///
/// `None` means no wrapper at the head of the command, or a duration that could
/// not be read — both callers treat that as "no opinion" and keep the
/// pre-existing behaviour.
pub fn timeout_wrapper_cap(command: &str) -> Option<u64> {
    // Lowercased like `classify` and `has_timeout_wrapper`, so the three agree
    // on what the wrapper is called.
    let shell = shell_scan::blank_quoted(&strip_heredoc_bodies(command)).to_lowercase();
    // Head-anchored on the whole command: a wrapper after `&&` caps only that
    // segment, not the run, so it must not be found by skipping ahead.
    parse_timeout_head(shell.trim_start(), DurationIs::FollowedByCommand)
}

/// `1800` · `1.5` · `30m` · `2h` · `1d` · `infinity` → whole seconds, rounded
/// UP so a fractional cap is never read as shorter than it is.
fn parse_duration_secs(word: &str) -> Option<u64> {
    let word = word.trim();
    if word == "infinity" {
        return Some(u64::MAX);
    }
    let (digits, scale) = match word.chars().last()? {
        's' => (&word[..word.len() - 1], 1.0_f64),
        'm' => (&word[..word.len() - 1], 60.0),
        'h' => (&word[..word.len() - 1], 3600.0),
        'd' => (&word[..word.len() - 1], 86_400.0),
        _ => (word, 1.0),
    };
    if digits.is_empty() || !digits.chars().all(|c| c.is_ascii_digit() || c == '.') {
        return None;
    }
    let value: f64 = digits.parse().ok()?;
    if !value.is_finite() || value < 0.0 {
        return None;
    }
    Some((value * scale).ceil() as u64)
}
