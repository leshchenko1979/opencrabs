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
        .map(|s| {
            // Two strips, in order: the harness wrapper sits BEFORE the verb
            // (`timeout 120 ssh …`, #1201), the option pairs sit AFTER it
            // (`ssh -o … mac`, `docker exec -e … container`, #1229). Neither
            // can see the other's shape, so both run.
            let unwrapped = strip_wrapper_prefix(s.as_str());
            collapse_whitespace(&strip_option_pairs(unwrapped))
        })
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

/// The option vocabulary of one verb whose head is a wall of flags.
///
/// Three lists rather than one because the spellings differ in HOW the value
/// travels: `-o Key=Value` carries it as the next word, `-v` carries nothing,
/// and `-p22` carries it inside the flag.
struct OptionFlags {
    /// Flags that consume the FOLLOWING word (`-o <val>`, `-e <val>`).
    value: &'static [&'static str],
    /// Flags that stand alone (`-v`, `-t`, `--rm`).
    bare: &'static [&'static str],
    /// The single letters of the bare flags, for the clustered spelling
    /// (`-it`, `-vt`) that these tools accept exactly like two flags.
    bare_letters: &'static str,
}

impl OptionFlags {
    /// Does this flag consume the next word as its value?
    fn takes_value(&self, word: &str) -> bool {
        self.value.contains(&word)
    }

    /// Is this word a complete flag on its own — bare, clustered, or one of the
    /// `value` flags with its value attached (`-p22`, `-oBatchMode=yes`)?
    fn is_bare(&self, word: &str) -> bool {
        self.bare.contains(&word)
            || is_bare_cluster(word, self.bare_letters)
            || self
                .value
                .iter()
                .any(|f| word.len() > f.len() && word.starts_with(f))
            // `--env=FOO=bar`, `--name=web`: the value is inside the word.
            || word.contains('=')
    }
}

/// `ssh`: `-o Key=Value` is the one that bites hardest — left in, the label
/// reads `ssh -o` and the host, the only part that says where the work ran,
/// never appears. `-v` is BARE: `ssh -v host` repeats the flag, it does not
/// take an argument.
const SSH_FLAGS: OptionFlags = OptionFlags {
    value: &["-o", "-p", "-i", "-l", "-F"],
    bare: &["-t", "-T", "-n", "-q", "-A", "-v", "-4", "-6"],
    bare_letters: "tTnqAv46",
};

/// `docker exec` / `docker run`: the pairs that stand between the subcommand and
/// the container name.
const DOCKER_EXEC_FLAGS: OptionFlags = OptionFlags {
    value: &[
        "-e",
        "--env",
        "-v",
        "--volume",
        "--name",
        "-w",
        "--workdir",
        "-u",
        "--user",
    ],
    bare: &["-i", "-t", "-d", "--rm"],
    bare_letters: "itd",
};

/// `docker logs`: the filters that stand between the subcommand and the
/// container name. `--tail 20` / `--since 2h` take a value; `-f` does not.
const DOCKER_LOGS_FLAGS: OptionFlags = OptionFlags {
    value: &["--tail", "--since", "-n"],
    bare: &["-f", "--follow", "--timestamps", "-t"],
    bare_letters: "",
};

/// Drop a leading run of OPTION PAIRS from a segment whose verb takes them,
/// so the host / container name becomes the first informative token (#1229).
///
/// The same class of preamble as `timeout` and `cd`: `-o ConnectTimeout=10`
/// says how the call was made, never what it did, but it comes first and it is
/// short, so it wins the label outright. `ssh -o … mac '…'` labelled `ssh -o`
/// and `docker exec -e VAR=val container …` labelled `docker exec` — the two
/// tokens that identify nothing.
///
/// Only the RUN of leading options is stripped, and the walk stops at the first
/// non-flag token, because that token is the host or the container — the thing
/// the label exists to show. A flag this function does not know stops the walk
/// too: an unclassified flag may be the last word the row can still read.
///
/// Returns the segment UNCHANGED when it is nothing but the verb and its
/// options (`ssh -o`, `docker exec -e FOO=bar`): a row must never render blank.
fn strip_option_pairs(segment: &str) -> String {
    let Some((verb, after)) = split_word(segment) else {
        return segment.to_string();
    };
    // `ssh` and the three `docker` subcommands whose head is an option wall in
    // front of a host / container. `docker ps -a` has no such pair to strip, so
    // anything else is returned untouched.
    let (prefix, mut rest, flags) = match verb {
        "ssh" => ("ssh", after, SSH_FLAGS),
        "docker" => match split_word(after) {
            Some(("exec", rest)) => ("docker exec", rest, DOCKER_EXEC_FLAGS),
            Some(("run", rest)) => ("docker run", rest, DOCKER_EXEC_FLAGS),
            Some(("logs", rest)) => ("docker logs", rest, DOCKER_LOGS_FLAGS),
            _ => return segment.to_string(),
        },
        _ => return segment.to_string(),
    };

    let mut stripped = false;
    loop {
        let before = rest.len();
        let Some((word, after)) = split_word(rest) else {
            break;
        };
        // The host / container name, or `--` ending the option list: never
        // strip past the first token that is not an option.
        if !word.starts_with('-') || word == "-" || word == "--" {
            break;
        }
        // A quoted payload with spaces inside (`-e "A=two words"`,
        // `-o ProxyCommand="ssh -W %h:%p bastion"`) is not one word, so the
        // whitespace split above has already cut through it. Consuming half of
        // it would rename the argument, so the segment is handed back whole —
        // the same guard `strip_env_assignments` applies to `env`.
        if has_unbalanced_quote(word) {
            return segment.to_string();
        }
        if flags.takes_value(word) {
            let Some((value, after_value)) = split_word(after) else {
                break;
            };
            if has_unbalanced_quote(value) {
                return segment.to_string();
            }
            rest = after_value;
        } else if flags.is_bare(word) {
            // A known bare flag, a clustered spelling of several (`-it`), or a
            // flag carrying its value INLINE (`--env=FOO=bar`, `--name=web`,
            // `-oBatchMode=yes`, `-p22`) — those are self-contained, so
            // consuming the one word is complete.
            rest = after;
        } else {
            break;
        }
        // No progress: the same guard `strip_wrapper_prefix` carries. This runs
        // on a display path, and a hang there is worse than an option left in
        // the label.
        if rest.len() >= before {
            break;
        }
        stripped = true;
    }

    let rest = rest.trim();
    if !stripped || rest.is_empty() {
        // Nothing but the verb and its options: keep the segment whole rather
        // than render a row that describes nothing.
        return segment.to_string();
    }
    format!("{prefix} {rest}")
}

/// Does this word open a quote it never closes?
///
/// One whitespace-delimited word with an odd number of quote marks is the tail
/// of a payload that contains spaces, so it is not a value this strip may
/// consume on its own. Both spellings matter: a value that BEGINS with the
/// quote (`'A=two words'` -> `'A=two`) and one that begins with a name
/// (`FOO="two words"` -> `FOO="two`).
fn has_unbalanced_quote(word: &str) -> bool {
    let mut quote: Option<char> = None;
    let mut escaped = false;
    for ch in word.chars() {
        if escaped {
            escaped = false;
            continue;
        }
        match quote {
            None if ch == '\'' || ch == '"' => quote = Some(ch),
            Some(q) if ch == q => quote = None,
            // Inside double quotes a backslash escapes the next character, so
            // `"a\"b"` is one balanced word.
            Some('"') if ch == '\\' => escaped = true,
            _ => {}
        }
    }
    quote.is_some()
}

/// Is this word a cluster of known bare single-letter flags (`-it`, `-dit`)?
///
/// `docker exec -it c sh` is one token for two flags, and a strip that only
/// knew the long spelling would stop at it and leave the container hidden.
fn is_bare_cluster(word: &str, letters: &str) -> bool {
    word.len() > 2
        && word.starts_with('-')
        && !word.starts_with("--")
        && word[1..].chars().all(|c| letters.contains(c))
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
    // R0 is where most rows FINISH, and a wrapped invocation's last word is
    // routinely the punctuation tail of its payload wearing the quotes that
    // closed the argument (#1232). Trimming here — not only inside
    // `head_truncate_with` — is what makes the row end on content when NOTHING
    // had to be cut: the reported 123-byte segment fits the cap whole, so no
    // rung below ever runs and the tail quote reached the row untouched.
    let r0: Vec<String> = r0
        .into_iter()
        .map(|s| trim_wrapped_punctuation_tail(&s))
        .collect();
    let r0_label = r0.join("; ");
    if fits(&r0_label, cap) {
        return r0_label;
    }

    // R2 comes BEFORE R1 for a multi-segment command (#1240).
    //
    // R1 shortens EVERY segment to `first two words … last word`. That is right
    // for one statement whose middle is a path already covered by its tail, and
    // wrong for a script: the middle of `git merge-base --is-ancestor "$s"
    // 16eb0abc0` IS the call. A ten-statement command therefore came back as ten
    // gutted fragments — `git merge-base … 16eb0abc0` — and the row named none
    // of the work. R2 already degrades the right way (keep leading statements
    // whole, count the rest), but it was built FROM R1 and inherited the
    // mutilation. Built from R0 it keeps readable statements instead.
    //
    // Measured on the reported 250 B command (cap 240): R2 from R0 renders 187 B
    // with four whole statements and `+2 more`; R1 renders every statement
    // shortened. Same cap, same rung count — only the source changes.
    let single = r0.len() == 1;
    if !single && let Some(label) = keep_leading_whole(&r0, cap) {
        return label;
    }

    // R1 — drop each segment's middle arguments, keeping its last one.
    //
    // The discriminator is PER SEGMENT, not "one segment or many" (#1229).
    // `shorten_segment` keeps the first two words and the last one, which is
    // right for `rsync src/ host:/backups/`: the middle arguments are usually a
    // path already covered. For a WRAPPED invocation the middle IS the command,
    // so the same rung renders `docker exec … -20` and `ssh apps … -5` — two
    // noise tokens with the whole invocation deleted, where the HEAD is the
    // informative half.
    //
    // Keying this on `r0.len() == 1` was wrong: a four-statement probe
    // (`echo …; ssh mac '…'; echo …; docker exec -i C python3 -c '…'`) is a
    // multi-segment command, so every wrapped statement took the tail-biased
    // rung and collapsed independently — the same defect, routed around by
    // having more than one statement. `is_wrapped_invocation` names the shape
    // that actually needs the head, so a wrapped statement is head-truncated
    // wherever it appears in the command.
    let r1: Vec<String> = r0
        .iter()
        .map(|s| {
            if single || is_wrapped_invocation(s) {
                let words: Vec<&str> = s.split_whitespace().collect();
                head_truncate_with(&words, WRAPPED_HEAD_BUDGET, false)
            } else {
                shorten_segment(s)
            }
        })
        .collect();
    let r1_label = r1.join("; ");
    if fits(&r1_label, cap) {
        return r1_label;
    }

    // R2 — as many leading segments as fit, plus a count of the rest. Reached
    // only for a ONE-segment command here (the multi-segment case returned
    // above from R0), where R1's head cut is still the wrong shape for the cap.
    if let Some(label) = keep_leading_whole(&r1, cap) {
        return label;
    }

    // R3 — the total fallback: a segment longer than the whole cap still has to
    // render as something. A WRAPPED invocation is cut at its HEAD here too
    // (#1229): `truncate_middle` is tail-biased, and for a wrapped command the
    // tail is whatever the script happened to end on — the same defect as R1,
    // one rung further down.
    if single {
        return head_clip(&r0[0], cap);
    }
    if r0.iter().any(|s| is_wrapped_invocation(s)) {
        return head_clip(&r1_label, cap);
    }
    crate::utils::string::truncate_middle(&r1_label, cap)
}

/// The cap check every rung uses, so there is exactly one definition of "fits".
fn fits(label: &str, cap: usize) -> bool {
    label.len() <= cap
}

/// Keep as many leading segments WHOLE as fit, and count the rest (#1240).
///
/// The degrade that reads: a reader can parse four complete statements and an
/// honest `+2 more`, where ten half-statements name nothing. `None` means not
/// even the first segment fits, so the caller falls through to a clipping rung
/// rather than returning a label the cap would reject.
fn keep_leading_whole(segments: &[String], cap: usize) -> Option<String> {
    let mut kept: Vec<&str> = Vec::new();
    for (i, seg) in segments.iter().enumerate() {
        let remaining_after = segments.len() - i - 1;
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
        if !fits(&candidate, cap) {
            break;
        }
        kept.push(seg.as_str());
    }
    if kept.is_empty() {
        return None;
    }
    let remaining = segments.len() - kept.len();
    let label = if remaining > 0 {
        format!("{} +{} more", kept.join("; "), remaining)
    } else {
        kept.join("; ")
    };
    fits(&label, cap).then_some(label)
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
/// Does this segment's HEAD name a wrapper whose payload FOLLOWS it (#1230)?
///
/// The shape that needs a head bias, named directly. `rsync src/ host:/dst` and
/// `cargo build --release` put the identifying argument LAST, which is what
/// `shorten_segment` is built for. `ssh host 'script'`, `docker exec C python3
/// -c '…'` and `bash -c '…'` put the host / container / interpreter FIRST and
/// the payload after it, so the same tail bias keeps two noise tokens and
/// deletes the work.
///
/// This is deliberately NOT `r0.len() == 1`: a wrapped statement inside a
/// multi-segment command has exactly the same defect, and keying the bias on the
/// segment COUNT let a four-statement probe route around the fix.
///
/// The option wall in front of the host is already gone by the time a segment
/// reaches this check (`strip_option_pairs` runs in `label_segments`), so `ssh`
/// here means `ssh <host> …`.
fn is_wrapped_invocation(segment: &str) -> bool {
    let Some((first, after)) = split_word(segment) else {
        return false;
    };
    // The subcommand of a two-word verb, when the verb takes one.
    let sub = split_word(after).map(|(w, _)| w);
    match first {
        // Harness wrappers. `strip_wrapper_prefix` normally removes these; it
        // keeps one whole when stripping would blank the segment, and that
        // survivor is still a wrapper head.
        "timeout" | "nice" | "nohup" | "env" | "sudo" => true,
        // Remote / container invocations: host or container first, payload
        // after it.
        "ssh" | "podman" => true,
        "kubectl" => matches!(sub, Some("exec") | Some("run") | Some("logs")),
        "docker" => matches!(sub, Some("exec") | Some("run") | Some("logs")),
        // A shell asked to run a payload: the `-c` string is the work, and it is
        // the widest thing in the segment.
        "bash" | "sh" | "zsh" | "dash" => {
            matches!(sub, Some("-c") | Some("-lc") | Some("-ic"))
        }
        _ => false,
    }
}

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

/// Is this word nothing but shell syntax, carrying no content of its own?
///
/// The tail loop in `head_truncate_with` uses this to decide whether a word can
/// be dropped entirely (#1232). It must be narrow: the previous test was "holds
/// no alphanumeric", which is true of `-----"'` — the closing dashes of a
/// payload — so a word carrying real content was discarded and the row ended
/// mid-payload. A word is droppable only when, once its closing quotes are
/// removed, nothing is left but separators and redirects.
fn is_tail_syntax(word: &str) -> bool {
    let trimmed = trim_tail_quote(word);
    trimmed
        .chars()
        .all(|c| matches!(c, ';' | '|' | '&' | '(' | ')' | '<' | '>' | '\\'))
}

/// Drop the closing quotes a wrapped payload leaves glued to a punctuation-only
/// last word (#1232).
///
/// R0 is where most rows FINISH, so a trim that lives only inside
/// `head_truncate_with` never runs for a payload that already fits the cap. The
/// reported command is exactly that: one 123-byte segment, well under the
/// 240-byte cap, returned verbatim — and it ended on the `'` that closed the
/// payload argument instead of on the payload's own closing dashes. The row must
/// end on content, with the syntax around it removed.
///
/// Narrow on three counts, each of which is a case that must NOT be trimmed:
///
/// * Only a WRAPPED invocation (`is_wrapped_invocation`), where the trailing
///   quote is the closer of the payload argument. `echo "hi"` legitimately ends
///   on `"` — that quote is content — so a non-wrapped segment is untouched.
/// * Only when the quote-stripped remainder is non-empty and carries no
///   alphanumeric: the `-----"'` shape. `pull'` and `-50'` are real argument
///   text wearing a closer, and R0's job is to keep the argument as written.
/// * Never when the word is nothing but quotes: a row must never render blank.
fn trim_wrapped_punctuation_tail(segment: &str) -> String {
    if !is_wrapped_invocation(segment) {
        return segment.to_string();
    }
    let Some((head, last)) = segment.rsplit_once(char::is_whitespace) else {
        // A single-word segment has no payload tail to close.
        return segment.to_string();
    };
    let trimmed = trim_tail_quote(last);
    // Nothing to remove, or nothing left once it is gone.
    if trimmed == last || trimmed.is_empty() {
        return segment.to_string();
    }
    // A word that still names something after the quotes come off is an
    // argument, not a payload's punctuation tail: leave it whole.
    if trimmed.chars().any(char::is_alphanumeric) {
        return segment.to_string();
    }
    format!("{} {}", head.trim_end(), trimmed)
}

/// Byte budget for a head-truncated segment: enough for a command word and one
/// or two arguments, which is what the cap ladder's rung is for.
const HEAD_TRUNCATE_BUDGET: usize = 60;

/// Byte budget for a head-truncated WRAPPED invocation (#1229, #1230).
///
/// A wrapped invocation has no tail worth keeping — `ssh host 'script'` and
/// `docker exec C python3 -c '…'` end on whatever the payload ended on — so the
/// whole label is its head, and the budget has to be big enough for a verb, a
/// host or container and the first words of the payload: the 257 B
/// `docker exec … python3 -c '…'` case is 187 B once its option pairs are
/// stripped, and 160 keeps all of that up to the point where the cut is honest.
/// Positional segments keep `shorten_segment`'s tail bias instead, where the
/// last argument is the identifying one.
const WRAPPED_HEAD_BUDGET: usize = 160;

/// Keep a segment's leading words up to a byte budget, marking the cut with `…`.
///
/// The fallback for a segment whose every word past the head is punctuation
/// (#1201). `head … <quote>` would claim an argument exists and then show a
/// quote instead, which is worse than an honest cut, so the cut is shown for
/// what it is.
fn head_truncate(words: &[&str]) -> String {
    head_truncate_with(words, HEAD_TRUNCATE_BUDGET, true)
}

/// `head_truncate` with the budget as a parameter (#1229).
///
/// Parameterised rather than duplicated: a single segment wants a much wider
/// head than R1's 60 bytes, but the "pay for the marker out of the budget" and
/// "never end on punctuation" rules are the same, and two copies of them would
/// drift.
///
/// `always_mark` is the one difference between the two callers. The #1201
/// caller is a fallback for a segment whose tail pointed at nothing, so the
/// marker is what tells the reader the label is not the whole command, and it
/// is always written. The single-segment rung passes `false`: there a label
/// that already shows every word must not claim it was cut.
///
/// With `always_mark == false` the walk also keeps the OPENING BYTES of a word
/// too wide for the remaining budget. A one-segment command's most identifying
/// word is often the long quoted payload itself, and dropping it whole would
/// leave `docker exec container python3 -c …` — the verb and the flag with the
/// script deleted, which is the very shape #1229 is about. The #1201 caller
/// keeps the strict whole-word walk: there the words are shell flags and a
/// partial one would read as a different flag.
fn head_truncate_with(words: &[&str], budget: usize, always_mark: bool) -> String {
    const MARK: &str = " …";
    // Shortest partial word worth showing; below this the slice is noise.
    const MIN_PARTIAL: usize = 8;
    // A trailing quote carries no information; dropping it first means the
    // marker is what ends the label, never a stray `'`.
    //
    // Drop only words that are nothing BUT syntax, and never a word whole
    // (#1232). A payload's last word is routinely `-----"'`: the closing dashes
    // of the payload, then the quote that closed the argument. The previous
    // test here was "carries no alphanumeric", which `-----"'` also fails, so
    // the word was discarded outright — the content went with it, and because
    // `kept.len()` then equalled the trimmed tail length, the label was
    // returned as if nothing had been dropped and the row ended mid-payload
    // with no marker.
    let mut trimmed: Vec<&str> = words.to_vec();
    while trimmed.len() > 1 {
        let last = trimmed[trimmed.len() - 1];
        if !is_tail_syntax(last) {
            // Keep the word minus the quote that closed it: `-----"'` -> `-----`.
            *trimmed.last_mut().expect("trimmed is non-empty") = trim_tail_quote(last);
            break;
        }
        trimmed.pop();
    }
    let end = trimmed.len();
    let mut kept: Vec<&str> = Vec::new();
    let mut partial: Option<&str> = None;
    let mut len = 0usize;
    for &w in &trimmed {
        let add = if kept.is_empty() {
            w.len()
        } else {
            w.len() + 1
        };
        // The marker is paid for out of the same budget, so the result is a
        // real truncation rather than the whole segment plus a dot.
        if !kept.is_empty() && len + add + MARK.len() > budget {
            if !always_mark {
                let room = budget.saturating_sub(len + 1 + MARK.len());
                if room >= MIN_PARTIAL {
                    partial = Some(crate::utils::string::truncate_str(w, room));
                }
            }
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
    if let Some(tail) = partial {
        return format!("{} {}{}", kept.join(" "), tail, MARK);
    }
    // For the single-segment caller, `kept.len() < end` is the only thing worth
    // marking: words were dropped. A trailing quote that was trimmed off is not
    // a cut, so a label that still shows every word must not claim one — and
    // `always_mark` keeps the #1201 fallback's marker unconditional.
    if kept.len() < end || always_mark {
        return format!("{}{}", kept.join(" "), MARK);
    }
    kept.join(" ")
}

/// Clip a single segment at the HEAD to `cap` bytes, marking the cut (#1229).
///
/// R3 for a one-segment command. `truncate_middle` is tail-biased, which is the
/// whole defect this issue is about one rung higher: the tail of a one-segment
/// command is whatever the script ended on. The head is the half that names the
/// work, so the cut goes there.
fn head_clip(segment: &str, cap: usize) -> String {
    const MARK: &str = "…";
    if segment.len() <= cap {
        return segment.to_string();
    }
    // A cap too small to hold the marker still has to respect the cap, so it
    // degrades to a plain byte cut — the same floor `truncate_middle` applies.
    if cap <= MARK.len() {
        return crate::utils::string::truncate_str(segment, cap).to_string();
    }
    let room = cap - MARK.len();
    format!(
        "{}{}",
        crate::utils::string::truncate_str(segment, room),
        MARK
    )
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
