//! Turn a shell command into a label a human can read at a glance (#790, #791).
//!
//! Every long-running command the agent issues starts by entering the working
//! directory, so a label that keeps the `cd` keeps the one part that is
//! identical for every command and drops the part that identifies it. At the 28
//! characters the input-border indicator allows, that leaves a field showing
//! nothing but a path.
//!
//! Multi-line commands carry a second problem: a newline reaching a single-line
//! renderer is not drawn, so the tail of one line touches the head of the next
//! and produces a token that was never in the command (`opencrabs` + `echo` ->
//! `opencrabsecho`). That reads as a real command and is not one, which is
//! worse than truncation.
//!
//! Both are fixed here, once, so the TUI rows, the border indicator and the
//! channel summaries cannot drift apart.

/// A single-line, human-readable label for `command`.
///
/// Leading `cd <path>` segments and leading harness wrappers (`timeout`, `nice`,
/// `nohup`, `env`) are dropped, every remaining segment is kept, and segments
/// are joined with `"; "` so nothing can fuse across a break. Returns an empty
/// string for an empty command; callers supply their own placeholder.
pub fn command_label(command: &str) -> String {
    label_segments(command).join("; ")
}

/// `command_label`'s segments, before the join.
///
/// Split out because the channel cap ladder (#1135) has to shorten segment by
/// segment: joining first and re-splitting would have to guess which `; ` was
/// a separator and which one was inside a quoted argument.
fn label_segments(command: &str) -> Vec<String> {
    let segments = split_segments(command);
    if segments.is_empty() {
        return Vec::new();
    }

    // Strip only LEADING `cd`s and LEADING bare assignments. A `cd` in the
    // middle or at the end is doing something the reader needs to see, and
    // dropping it would misdescribe the command. Taking only the last segment
    // (the previous behaviour) silently discarded real work:
    // `cd /x && cargo build && cargo test` labelled as `cargo test` alone.
    //
    // A leading `VAR=value` is the same class of preamble as the `cd`: it says
    // where the run happened and who it ran as, never what it did. Left in, it
    // wins the label outright, because it comes first and the clip is 60
    // chars — a smoke command reading `SD=~/.opencrabs/profiles/ops/tmp/…;
    // SID=facd50af-…; grep …` labelled every row with its own setup and the
    // actual command never appeared (#808).
    let mut kept: Vec<&String> = segments
        .iter()
        .skip_while(|s| is_bare_cd(s) || is_pure_assignment(s))
        .collect();

    // A command that is nothing but `cd` still has to render as something.
    if kept.is_empty() {
        kept = segments.iter().collect();
    }

    // A harness wrapper is the same class of preamble as the `cd` and the
    // leading assignment, and it is worse: it comes first and it is short, so
    // it wins the label outright (`timeout 120 …`). It cannot be dropped by the
    // `skip_while` above because it is a PREFIX INSIDE one segment, not a
    // segment of its own — `timeout 120 python3 -c "…"` splits into a single
    // segment (#1201).
    kept.iter()
        .map(|s| collapse_whitespace(strip_wrapper_prefix(s.as_str())))
        .collect()
}

/// Drop a leading run of harness wrappers from ONE segment (#1201).
///
/// `timeout [opts] <duration>`, `nice [-n N]`, `nohup`, `env [NAME=value]…`,
/// repeated (`nohup nice -n 5 timeout 120 cmd`). These say how the command was
/// run, never what it did, so a label that keeps them spends its whole field on
/// the harness. Applied per segment, because the wrapper shares a segment with
/// the command it wraps.
///
/// Returns the segment UNCHANGED when stripping would leave it empty: a row
/// must never render blank, so a bare `timeout 120` still reads as itself.
fn strip_wrapper_prefix(segment: &str) -> &str {
    let mut rest = segment.trim_start();
    let mut stripped = false;
    while let Some(after) = strip_one_wrapper(rest) {
        if after.trim().is_empty() {
            // Nothing but wrappers: the row would go blank, so keep it whole.
            return segment;
        }
        let next = after.trim_start();
        if next == rest {
            // No progress (`nice` with a word it cannot classify as its own
            // argument). Stopping here is what keeps this loop bounded: it runs
            // on a display path, and a hang there is worse than a wrapper left
            // in the label.
            break;
        }
        rest = next;
        stripped = true;
    }
    if stripped { rest } else { segment }
}

/// Strip a single wrapper from the head of `rest`, or `None` when the head is
/// not a wrapper.
fn strip_one_wrapper(rest: &str) -> Option<&str> {
    let (word, after) = split_word(rest)?;
    match word {
        "timeout" => strip_timeout(after),
        "nice" => strip_nice(after),
        "nohup" => Some(after),
        // A flag we do not understand (`env -i cmd`) is left whole: the wrapper
        // may be the only word the row can still read.
        "env" if after.starts_with('-') => None,
        "env" => Some(strip_env_assignments(after)),
        _ => None,
    }
}

/// The first whitespace-delimited word of `s` and what follows it, both
/// trimmed. `None` only for an empty or all-whitespace head.
fn split_word(s: &str) -> Option<(&str, &str)> {
    let s = s.trim_start();
    if s.is_empty() {
        return None;
    }
    match s.find(char::is_whitespace) {
        Some(i) => Some((&s[..i], s[i..].trim_start())),
        None => Some((s, "")),
    }
}

/// `timeout [-k 5] [-s TERM] [--signal=TERM] <duration> …` — consume the
/// options, require a duration, and hand back the wrapped command.
///
/// The duration is required rather than optional: `timeout --help` and a bare
/// `timeout` are not wrappers around anything, and stripping them would delete
/// the command the row is about.
fn strip_timeout(rest: &str) -> Option<&str> {
    let mut rest = rest;
    while let Some((word, after)) = split_word(rest) {
        if !word.starts_with('-') || word == "-" {
            break;
        }
        // `-k 5` and `-s TERM` carry their value as the next word; the
        // `--signal=TERM` spelling carries it inside the flag.
        rest = if takes_value(word) {
            split_word(after)?.1
        } else {
            after
        };
    }
    let (duration, after) = split_word(rest)?;
    if !is_duration_token(duration) {
        return None;
    }
    Some(after)
}

/// Does this `timeout` flag consume the following word as its value?
fn takes_value(flag: &str) -> bool {
    matches!(flag, "-k" | "-s" | "--kill-after" | "--signal")
}

/// `120`, `90s`, `5m`, `2h`, `1.5` — a `timeout` duration, and nothing else.
///
/// Deliberately strict: `-50` and `2>&1` are not durations, and accepting them
/// would strip a flag or a redirect as if it were the harness's timeout.
fn is_duration_token(token: &str) -> bool {
    let body = token
        .strip_suffix('s')
        .or_else(|| token.strip_suffix('m'))
        .or_else(|| token.strip_suffix('h'))
        .unwrap_or(token);
    if body.is_empty() {
        return false;
    }
    let mut dots = 0;
    let mut digits = 0;
    for c in body.chars() {
        if c == '.' {
            dots += 1;
            if dots > 1 {
                return false;
            }
        } else if c.is_ascii_digit() {
            digits += 1;
        } else {
            return false;
        }
    }
    digits > 0
}

/// `nice [-n N] …` or `nice -N …` — consume the adjustment, keep the command.
///
/// An adjustment is optional, so bare `nice cmd` is a wrapper too. Any OTHER
/// flag (`nice --help`) is not: there the wrapper is the whole command, and
/// stripping it would leave the row describing nothing.
fn strip_nice(rest: &str) -> Option<&str> {
    let (word, after) = split_word(rest)?;
    if word == "-n" || word == "--adjustment" {
        // The value may itself be missing (`nice -n`): keep the empty tail and
        // let the caller's blank guard hand back the original segment.
        return Some(split_word(after).map_or(after, |(_, tail)| tail));
    }
    if is_nice_adjustment(word) {
        return Some(after);
    }
    if word.starts_with('-') {
        return None;
    }
    Some(rest)
}

/// `-5`, `-19` — the short form of `nice`'s adjustment.
fn is_nice_adjustment(word: &str) -> bool {
    word.len() > 1 && word.starts_with('-') && word[1..].chars().all(|c| c.is_ascii_digit())
}

/// `env NAME=value NAME=value …` — consume the assignments, keep the command.
///
/// Only well-formed single-word assignments are consumed, so `env A="two
/// words" cmd` is left whole rather than cut through the quoted value.
fn strip_env_assignments(rest: &str) -> &str {
    let mut rest = rest;
    while let Some((word, after)) = split_word(rest) {
        let Some((name, value)) = word.split_once('=') else {
            break;
        };
        let quoted = value.starts_with('"') || value.starts_with('\'');
        if !is_shell_name(name)
            || value.contains("$(")
            || value.contains('`')
            || (quoted && !(value.ends_with('"') || value.ends_with('\'')))
        {
            break;
        }
        rest = after;
    }
    rest
}

/// Total byte cap for a bash label rendered in a channel flow row (#1135).
///
/// Telegram wraps inside `<code>` without truncating, so this bound is about
/// scanability (~3 phone lines), not the message limit. By the time a label
/// reaches it, `command_label` has already dropped the `cd` preamble and the
/// ladder has compressed paths and stripped plumbing, so most commands fit
/// without losing a single argument.
pub const BASH_LABEL_CAP: usize = 240;

/// A bash label for a channel flow row: the TUI labeler's output, capped by a
/// ladder that loses information in a defined order instead of clipping the
/// middle (#1135).
///
/// The bug this replaces: the flow card middle-truncated the RAW command to 80
/// bytes, and `truncate_middle` keeps both ends — so the invariant `cd <path>`
/// survived at the head and the pipeline noise `| tail -40` at the tail, while
/// every argument that identified the work was deleted. Same labeler as the
/// TUI, then a cap that degrades in rungs:
///
/// * **R0** — compress paths, strip plumbing. What it removes never described
///   the work.
/// * **R1** — per segment, keep the command word(s) and the last argument.
/// * **R2** — keep the leading segments at R1 shape, count the rest.
/// * **R3** — `truncate_middle`, the total fallback, so this is never empty.
///
/// Every rung re-checks the cap, so it is a hard invariant rather than a final
/// clip: the ladder only ever descends.
pub fn bash_flow_label(command: &str, cap: usize) -> String {
    let segments = label_segments(command);
    if segments.is_empty() {
        return String::new();
    }

    // R0 — lossless in the sense that matters: the preamble is already gone and
    // plumbing never said what the call did.
    let stripped: Vec<String> = segments
        .iter()
        .filter_map(|s| strip_plumbing(s))
        .map(|s| compress_paths(&s))
        .collect();
    // A command that is nothing BUT delivery still has to render as something
    // (a blank row reads as broken). The fallback is the raw segments, and it
    // becomes `r0` rather than a one-off label so every later rung descends on
    // real text — building R1/R2 from an empty `stripped` would hand back "".
    let r0: Vec<String> = if stripped.is_empty() {
        segments.iter().map(|s| compress_paths(s)).collect()
    } else {
        stripped
    };
    let r0_label = r0.join("; ");
    if fits(&r0_label, cap) {
        return r0_label;
    }

    // R1 — drop each segment's middle arguments, keeping its last one.
    let r1: Vec<String> = r0.iter().map(|s| shorten_segment(s)).collect();
    let r1_label = r1.join("; ");
    if fits(&r1_label, cap) {
        return r1_label;
    }

    // R2 — as many leading segments as fit, plus a count of the rest.
    let mut kept: Vec<&str> = Vec::new();
    for (i, seg) in r1.iter().enumerate() {
        let remaining_after = r1.len() - i - 1;
        let tail = if remaining_after > 0 {
            format!(" +{} more", remaining_after)
        } else {
            String::new()
        };
        let mut candidate = kept.join("; ");
        if !candidate.is_empty() {
            candidate.push_str("; ");
        }
        candidate.push_str(seg);
        candidate.push_str(&tail);
        if fits(&candidate, cap) {
            kept.push(seg.as_str());
        } else {
            break;
        }
    }
    if !kept.is_empty() {
        let remaining = r1.len() - kept.len();
        let label = if remaining > 0 {
            format!("{} +{} more", kept.join("; "), remaining)
        } else {
            kept.join("; ")
        };
        if fits(&label, cap) {
            return label;
        }
    }

    // R3 — the total fallback: a single segment longer than the whole cap still
    // has to render as something.
    crate::utils::string::truncate_middle(&r1_label, cap)
}

/// The cap check every rung uses, so there is exactly one definition of "fits".
fn fits(label: &str, cap: usize) -> bool {
    label.len() <= cap
}

/// Total byte cap for a `run_code` label rendered in a channel flow row (#1181).
///
/// Same budget as `BASH_LABEL_CAP`, for the same reason: this is about
/// scanability in a phone-width card, not a message limit. A program's lines are
/// longer than a shell command's segments, so the ladder below is reached more
/// often here — which is exactly why it has to degrade by dropping whole
/// statements rather than by cutting through one.
pub const CODE_LABEL_CAP: usize = 240;

/// A `run_code` label for a channel flow row: the program's meaningful lines
/// joined with `"; "`, capped by the same descending ladder bash uses (#1135).
///
/// The bug this replaces: a program's only string field is its whole source, so
/// the generic hint path dumped raw Python into the row and middle-truncated it
/// to 80 bytes. `truncate_middle` keeps both ends, so a two-statement program
/// rendered its first statement's head and its second statement's tail with the
/// work between them deleted — text that was never in the program, in the one
/// place a reader looks to see what the call did.
///
/// Joining keeps every statement the budget allows. The ladder then degrades by
/// DROPPING trailing statements, never by shortening one: a half statement is
/// not code a reader can parse, and bash's per-segment rung (keep the command
/// word and the last argument) has no meaning for a statement.
///
/// * **R0** — every meaningful line, joined.
/// * **R1** — as many leading lines as fit, plus ` +N more`.
/// * **R2** — `truncate_middle` on the R0 label, the total fallback.
///
/// Returns an empty string when the program is nothing but scaffolding; callers
/// supply their own placeholder.
pub fn code_flow_label(code: &str, cap: usize) -> String {
    let segments = code_segments(code);
    if segments.is_empty() {
        return String::new();
    }

    // R0 — lossless in the sense that matters: the scaffolding is already gone
    // and every statement that survives said something the call did.
    let r0_label = segments.join("; ");
    if fits(&r0_label, cap) {
        return r0_label;
    }

    // R1 — as many leading statements as fit, plus a count of the rest. The
    // candidate is built WITH its tail before the fit is checked, so the
    // `+N more` suffix is paid for out of the cap rather than appended after
    // it and pushing the label back over.
    let mut kept: Vec<&str> = Vec::new();
    for (i, seg) in segments.iter().enumerate() {
        let remaining = segments.len() - i - 1;
        let mut candidate = kept.join("; ");
        if !candidate.is_empty() {
            candidate.push_str("; ");
        }
        candidate.push_str(seg);
        if remaining > 0 {
            candidate.push_str(&format!(" +{} more", remaining));
        }
        if fits(&candidate, cap) {
            kept.push(seg.as_str());
        } else {
            break;
        }
    }
    if !kept.is_empty() {
        let remaining = segments.len() - kept.len();
        let label = if remaining > 0 {
            format!("{} +{} more", kept.join("; "), remaining)
        } else {
            kept.join("; ")
        };
        if fits(&label, cap) {
            return label;
        }
    }

    // R2 — the first statement alone, truncated, plus a count of the rest. A
    // single statement longer than the whole cap has to be cut somewhere, but
    // cutting the JOINED label would keep the head of one statement and the tail
    // of another and splice them into text that was never in the program — the
    // exact defect this replaces.
    let tail = if segments.len() > 1 {
        format!(" +{} more", segments.len() - 1)
    } else {
        String::new()
    };
    let room = cap.saturating_sub(tail.len());
    format!(
        "{}{}",
        crate::utils::string::truncate_middle(&segments[0], room),
        tail
    )
}

/// A program's meaningful lines: blanks, comments and imports are scaffolding,
/// not the work.
///
/// A trailing `:` is dropped because the label is a JOINED chain, and
/// `for row in rows:; print(row)` renders a colon as punctuation directly
/// against a separator. The single-line form already stripped it for the same
/// reason, so the rule is unchanged — it now applies to every statement.
fn code_segments(code: &str) -> Vec<String> {
    code.lines()
        .filter_map(|line| {
            let t = line.trim();
            if t.is_empty()
                || t.starts_with('#')
                || t.starts_with("import ")
                || t.starts_with("from ")
            {
                None
            } else {
                Some(collapse_whitespace(t.trim_end_matches(':').trim()))
            }
        })
        .collect()
}

/// Display sugar for this box's layout: longest prefix first, so the skills
/// tree wins over its parent. A path that matches nothing is left alone.
const ROOT_PREFIXES: &[(&str, &str)] = &[
    ("~/.opencrabs/profiles/ops/skills/opencrabs-dev/tools", "T"),
    ("~/.opencrabs/profiles/ops", "ops"),
    ("~/opencrabs", "oc"),
    ("/tmp/af-", "af/"),
];

/// Compress known long roots to short tokens (`~/opencrabs` -> `oc`).
///
/// Token-boundary aware on BOTH sides: `~/opencrabs-dev` is not rewritten to
/// `oc-dev`, and `/tmp/after` is not rewritten at all, because `/tmp/af-` does
/// not prefix it. Without this, the longest paths in a command — the fleet's
/// own tool paths — would eat the entire cap before any argument appeared.
fn compress_paths(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut prev: Option<char> = None;
    let mut idx = 0usize;
    while idx < text.len() {
        let starts_token = match prev {
            None => true,
            Some(c) => {
                c.is_whitespace() || matches!(c, '"' | '\'' | '(' | '=' | ':' | ';' | '|' | '&')
            }
        };
        if starts_token {
            let mut matched = false;
            for (prefix, short) in ROOT_PREFIXES {
                if let Some(after) = text[idx..].strip_prefix(prefix)
                    && ends_token(after)
                {
                    out.push_str(short);
                    prev = short.chars().next_back();
                    idx += prefix.len();
                    matched = true;
                    break;
                }
            }
            if matched {
                continue;
            }
        }
        let ch = text[idx..].chars().next().expect("in-bounds char");
        out.push(ch);
        prev = Some(ch);
        idx += ch.len_utf8();
    }
    out
}

/// Is `after` a place where a path token may end? A prefix that continues into
/// a longer name (`~/opencrabs-dev`) must not be rewritten.
fn ends_token(after: &str) -> bool {
    match after.chars().next() {
        None => true,
        Some('/') => true,
        Some(c) => {
            c.is_whitespace()
                || matches!(
                    c,
                    '"' | '\'' | ';' | '|' | '&' | ')' | ']' | ',' | ':' | '='
                )
        }
    }
}

/// R1: keep a segment's command word(s) and its LAST MEANINGFUL argument.
///
/// Tail-biased on purpose: a filename or a flag identifies the work, the middle
/// arguments are usually a path already covered by the segment before.
///
/// The tail must be a word that actually says something (#1201). A quoted
/// payload ends in the closing quote, so taking `words.last()` verbatim put a
/// bare `'` where the identifying argument belonged: `timeout 120 ssh host
/// 'docker logs …'` shortened to `timeout 120 … '`, which names neither the
/// command nor an argument. Punctuation is never the part that identifies the
/// work, so the tail is the last word carrying a letter or a digit. When no
/// such word exists the `head … tail` shape has nothing to point at, and the
/// segment is head-truncated instead of being capped by a quote.
pub(crate) fn shorten_segment(segment: &str) -> String {
    let words: Vec<&str> = segment.split_whitespace().collect();
    if words.len() <= 3 {
        return segment.to_string();
    }
    let head = words[..2].join(" ");
    let tail = words[2..]
        .iter()
        .rev()
        .copied()
        .map(trim_tail_quote)
        .find(|w| w.chars().any(char::is_alphanumeric));
    match tail {
        Some(last) => {
            if words[..2].contains(&last) {
                // The tail repeats the head, so `head … tail` would show the
                // same token twice and still hide the middle.
                return segment.to_string();
            }
            format!("{} … {}", head, last)
        }
        // Only punctuation after the head: nothing to point the tail at.
        None => head_truncate(&words),
    }
}

/// Drop the closing QUOTE a quoted payload leaves on its last word (#1201).
///
/// `-50'` and `/srv"` carry the quote that closed the argument; a label's last
/// glyph should be part of the argument, not the syntax around it. Only quotes
/// are removed — never `)`, `]` or `>` — because a bracket or a redirect can be
/// part of the argument itself (`print(sys.argv)`, `2>&1`), and cutting one
/// would leave a tail that reads as broken.
fn trim_tail_quote(word: &str) -> &str {
    word.trim_end_matches(['\'', '"'])
}

/// Byte budget for a head-truncated segment: enough for a command word and one
/// or two arguments, which is what the cap ladder's rung is for.
const HEAD_TRUNCATE_BUDGET: usize = 60;

/// Keep a segment's leading words up to a byte budget, marking the cut with `…`.
///
/// The fallback for a segment whose every word past the head is punctuation
/// (#1201). `head … <quote>` would claim an argument exists and then show a
/// quote instead, which is worse than an honest cut, so the cut is shown for
/// what it is.
fn head_truncate(words: &[&str]) -> String {
    const MARK: &str = " …";
    // A trailing quote carries no information; dropping it first means the
    // marker is what ends the label, never a stray `'`.
    let mut end = words.len();
    while end > 1 && !words[end - 1].chars().any(char::is_alphanumeric) {
        end -= 1;
    }
    let mut kept: Vec<&str> = Vec::new();
    let mut len = 0usize;
    for &w in &words[..end] {
        let add = if kept.is_empty() {
            w.len()
        } else {
            w.len() + 1
        };
        // The marker is paid for out of the same budget, so the result is a
        // real truncation rather than the whole segment plus a dot.
        if !kept.is_empty() && len + add + MARK.len() > HEAD_TRUNCATE_BUDGET {
            break;
        }
        len += add;
        kept.push(w);
    }
    if kept.is_empty() {
        // A single word wider than the whole budget: hand it back whole and let
        // the ladder clip it, rather than cutting through the token here.
        return words[0].to_string();
    }
    format!("{}{}", kept.join(" "), MARK)
}

/// R0: remove the parts of a segment that describe delivery, not the work.
///
/// `None` means the segment was pure plumbing and carries no label content.
fn strip_plumbing(segment: &str) -> Option<String> {
    let mut s = segment.trim().to_string();
    if s.is_empty() || is_delivery_echo(&s) || s == "true" || s == ":" {
        return None;
    }

    loop {
        let mut changed = false;
        let trimmed = s.trim_end().to_string();
        for suffix in ["2>&1", "2>/dev/null", ">/dev/null", "&>/dev/null"] {
            if let Some(head) = trimmed.strip_suffix(suffix) {
                s = head.trim_end().to_string();
                changed = true;
                break;
            }
        }
        if changed {
            continue;
        }
        if let Some(pos) = trimmed.rfind('|')
            && is_head_or_tail(trimmed[pos + 1..].trim())
        {
            s = trimmed[..pos].trim_end().to_string();
            continue;
        }
        break;
    }

    if s.is_empty() || is_delivery_echo(&s) {
        return None;
    }
    Some(s)
}

/// `tail -40`, `head -n 20`, bare `tail` — a delivery pipe, never the work.
fn is_head_or_tail(spec: &str) -> bool {
    let mut it = spec.split_whitespace();
    let Some(cmd) = it.next() else {
        return false;
    };
    if cmd != "tail" && cmd != "head" {
        return false;
    }
    it.all(|w| {
        w == "-n"
            || (w.starts_with('-') && w.len() > 1 && w[1..].chars().all(|c| c.is_ascii_digit()))
    })
}

/// An `echo` that only narrates: the exit status, or a printed header.
///
/// Both are the same class as the `cd` preamble — they say where the run
/// happened or that it finished, never what it did — and both are already
/// delivered by the tool result, so a label repeating them spends its one line
/// on nothing. Observed on a real flow card: `cd /x && git push 2>&1 | tail -5
/// && git log --oneline -1; echo "RC=$?"` labelled as `echo "--- push ---"`,
/// because the header echo was the only segment left with any length to it.
///
/// Dropped HERE and not in `command_label`, deliberately: a TUI row has a wide
/// field and an operator scanning it may want the separator, while a flow row
/// has one line and needs the work. That divergence is the point of the two
/// functions.
fn is_delivery_echo(segment: &str) -> bool {
    let Some(rest) = segment.trim().strip_prefix("echo") else {
        return false;
    };
    let rest = rest.trim();
    if rest.is_empty() {
        return false;
    }
    is_exit_status_echo(rest) || is_label_echo(rest)
}

/// `echo "RC=$?"`, `echo RC_GATE=$?`, `echo exit=$?` — the exit status, which
/// the tool result already reports as data.
fn is_exit_status_echo(payload: &str) -> bool {
    if !payload.contains("$?") {
        return false;
    }
    // What is left once the status and its punctuation are gone: empty for a
    // bare `$?`, an identifier for the named spellings (`RC_GATE=$?`).
    let residue: String = payload
        .chars()
        .filter(|c| !c.is_whitespace() && !matches!(c, '"' | '\'' | '$' | '?' | '='))
        .collect();
    residue.is_empty() || is_shell_name(&residue)
}

/// An `echo` that prints text and does nothing else.
///
/// Kept when it WRITES — `strip_plumbing` has already removed the `/dev/null`
/// and `2>&1` suffixes, so any `>` still here points at a real file and the
/// echo is a file operation. Kept too when it substitutes (`$(…)`, backticks):
/// `echo "$(cat f)"` can be the only place a value appears. `echo "$VAR"` is
/// not kept, because printing a variable is still only narration.
fn is_label_echo(payload: &str) -> bool {
    let text = payload.trim();
    if text.is_empty() {
        return false;
    }
    if text.contains('>') {
        return false;
    }
    !text.contains("$(") && !text.contains('`')
}

/// Is this segment a bare directory change and nothing else?
///
/// Segments are already split on every separator, so everything after `cd ` is
/// the path, spaces and quotes included.
fn is_bare_cd(segment: &str) -> bool {
    segment
        .strip_prefix("cd ")
        .is_some_and(|rest| !rest.trim().is_empty())
}

/// Split on top-level `\n`, `;` and `&&`, ignoring separators inside quotes.
///
/// Quote tracking is what makes this safe to run on arbitrary commands: a
/// naive `split(';')` would cut `echo "a; b"` in half and invent a segment.
/// The scan itself lives in `shell_scan` because the background-task
/// classifier needs the same distinction between syntax and data.
fn split_segments(command: &str) -> Vec<String> {
    let scanned = crate::utils::shell_scan::scan(command);
    let is_syntax = |c: &crate::utils::shell_scan::ShellChar| !c.literal && !c.quote_mark;

    let mut segments = Vec::new();
    let mut current = String::new();
    let mut i = 0;
    while let Some(c) = scanned.get(i) {
        let double_amp = c.ch == '&'
            && is_syntax(c)
            && scanned
                .get(i + 1)
                .is_some_and(|n| n.ch == '&' && is_syntax(n));
        if double_amp {
            segments.push(std::mem::take(&mut current));
            i += 2;
            continue;
        }
        if is_syntax(c) && (c.ch == '\n' || c.ch == ';') {
            segments.push(std::mem::take(&mut current));
        } else {
            current.push(c.ch);
        }
        i += 1;
    }
    segments.push(current);

    segments
        .into_iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect()
}

/// Collapse runs of whitespace so a command formatted across columns reads as
/// one line. Any newline inside a segment is impossible (they are separators),
/// so this only tidies runs of spaces and tabs.
fn collapse_whitespace(segment: &str) -> String {
    segment.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Is this segment environment assignments and nothing else?
///
/// `FOO=bar` and `FOO="two words"` are pure setup, and so is a run of them
/// (`A=1 B=2`). `FOO=bar cargo test` assigns AND runs, so it is kept whole —
/// dropping it would lose the command. Anything that runs as part of the value
/// (`X=$(date)`, `` X=`date` ``) is work too, so it is kept: a substitution is a
/// command the reader may need to see, and a label that hides it describes a
/// different command.
fn is_pure_assignment(segment: &str) -> bool {
    let mut rest = segment.trim();
    loop {
        let Some((name, after_eq)) = rest.split_once('=') else {
            return false;
        };
        if !is_shell_name(name) {
            // `cargo test FOO=bar` — the assignment is an argument, not setup.
            return false;
        }
        match value_word_len(after_eq) {
            Some(consumed) => rest = after_eq[consumed..].trim_start(),
            None => return false,
        }
        if rest.is_empty() {
            // Consuming at least one `NAME=value` is what got us here, so this
            // is a pure assignment run. An empty segment never reaches the loop.
            return true;
        }
    }
}

/// `NAME` must be a valid shell identifier, else `=` belongs to something else.
fn is_shell_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// Length of the single shell word at the head of `rest`, or `None` when the
/// value runs a command (`$(..)`, backticks) or is malformed.
fn value_word_len(rest: &str) -> Option<usize> {
    if rest.contains("$(") || rest.contains('`') {
        return None;
    }
    let bytes = rest.as_bytes();
    let Some(&first) = bytes.first() else {
        return Some(0);
    };
    if first == b'"' || first == b'\'' {
        let mut i = 1;
        while i < bytes.len() {
            if bytes[i] == b'\\' && first == b'"' {
                i += 2;
                continue;
            }
            if bytes[i] == first {
                return Some(i + 1);
            }
            i += 1;
        }
        return None;
    }
    Some(rest.find(char::is_whitespace).unwrap_or(rest.len()))
}
