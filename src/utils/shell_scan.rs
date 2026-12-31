//! One quote-aware pass over a shell command, shared by everything that has to
//! tell shell syntax from data (#722, #790).
//!
//! Two independent scanners had grown here. The label builder tracked quotes so
//! it would not cut `echo "a; b"` in half and invent a segment, and the
//! long-command classifier blanked quoted spans so a marker inside a `grep`
//! pattern could not read as a command. Same state machine twice, and only one
//! of the copies understood backslash escapes. Kept once so they cannot drift.

use std::collections::VecDeque;

/// One character of a command, tagged with what the shell would make of it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ShellChar {
    /// The character itself, never dropped, so a scan can be reassembled.
    pub ch: char,
    /// Data rather than syntax: inside quotes, or backslash-escaped. A
    /// separator that is literal separates nothing.
    pub literal: bool,
    /// A quote character opening or closing a span. Syntax, but it carries no
    /// meaning of its own, so a caller looking for commands skips it.
    pub quote_mark: bool,
}

/// Tag every character of `command` as syntax, quote mark, or literal data.
///
/// Single quotes protect everything including backslashes; double quotes
/// protect everything except a backslash escape, matching POSIX closely enough
/// for the two decisions taken on the result (where to split, what to ignore).
/// An unterminated quote simply runs to the end of the input, which is the
/// conservative reading: the tail counts as data.
pub fn scan(command: &str) -> Vec<ShellChar> {
    let mut out = Vec::with_capacity(command.len());
    let mut chars = command.chars();
    let mut quote: Option<char> = None;

    while let Some(ch) = chars.next() {
        let escapes = match quote {
            None => ch == '\\',
            // Inside single quotes a backslash is an ordinary character.
            Some(q) => ch == '\\' && q == '"',
        };
        if escapes {
            out.push(ShellChar {
                ch,
                literal: true,
                quote_mark: false,
            });
            if let Some(next) = chars.next() {
                out.push(ShellChar {
                    ch: next,
                    literal: true,
                    quote_mark: false,
                });
            }
            continue;
        }

        match quote {
            None if ch == '\'' || ch == '"' => {
                quote = Some(ch);
                out.push(ShellChar {
                    ch,
                    literal: false,
                    quote_mark: true,
                });
            }
            None => out.push(ShellChar {
                ch,
                literal: false,
                quote_mark: false,
            }),
            Some(q) if ch == q => {
                quote = None;
                out.push(ShellChar {
                    ch,
                    literal: false,
                    quote_mark: true,
                });
            }
            Some(_) => out.push(ShellChar {
                ch,
                literal: true,
                quote_mark: false,
            }),
        }
    }
    out
}

/// Replace every quoted span, its quote marks, and every escaped character with
/// a space, leaving only the characters the shell would read as syntax.
///
/// Positions outside quotes are preserved, so a caller can still ask what
/// precedes a match.
pub fn blank_quoted(command: &str) -> String {
    scan(command)
        .into_iter()
        .map(|c| if c.literal || c.quote_mark { ' ' } else { c.ch })
        .collect()
}

// ── Heredoc bodies (#1327, #1334) ──────────────────────────────────────
//
// Three modules had each grown their own answer to "where does a heredoc body
// start and end": the heavy-command guard, the long-command classifier, and
// the bash hard blocklist's root-scan arm. Three answers to one question is
// how a guard and the guard next door end up disagreeing about one input, so
// the pass lives here, next to the scanner all three already call.

/// One heredoc opened by a command line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Heredoc {
    /// The delimiter word, quote marks removed — exactly what a line must
    /// equal to close the body.
    pub delimiter: String,
    /// `<<-`: a closing line may carry leading tabs, which are stripped before
    /// the comparison.
    pub strip_tabs: bool,
    /// True when ANY part of the delimiter was quoted or backslash-escaped
    /// (`<<'EOF'`, `<<"EOF"`, `<<\EOF`, `<<E'O'F`). A quoted delimiter is the
    /// shell's own switch for "the body is heredoc text": no parameter
    /// expansion, no command substitution, no arithmetic. An unquoted one is
    /// expanded, so a `$(…)` or a backtick inside it RUNS. Measured on bash:
    /// `cat > f <<EOF` with body `$(echo x)` writes `x`, the same body under
    /// `<<'EOF'` writes `$(echo x)`. A guard must not treat those alike.
    pub quoted: bool,
}

/// Blank out the heredoc BODIES of a command, keeping every command line.
///
/// `cat > report.md <<'EOF' … EOF` writes text; the shell never runs a quoted
/// body. A classifier that works on segments of the command therefore read a
/// body that QUOTES a recursive grep — which is what a bug report about these
/// guards does — as if it were the walk itself, and refused it (#1327 in
/// `bash_guard`, #1334 in the root-scan arm). Each body line is replaced by an
/// empty line so the surrounding command lines keep their shape.
///
/// An UNQUOTED body is blanked too — it is still data, just expanded data —
/// and [`heredoc_sites`] reports the `quoted` flag so a caller can decide
/// whether the shell itself could turn the text into a command.
///
/// Bodies are recognised the way the shell reads them: `<<`, an optional `-`
/// (leading tabs stripped), then the delimiter word (quoted or bare). The body
/// runs from the line after the command to the line that IS the delimiter.
pub fn strip_heredoc_bodies(command: &str) -> String {
    strip_heredocs_where(command, |_| true)
}

/// Every heredoc one command line opens, left to right, with whether any part
/// of its delimiter was quoted.
///
/// Quote-aware through this module's own `scan`, so `echo "<<EOF"` and
/// `grep 'x' <<'EOF'` are told apart, `<<<` (a here-string) is not a heredoc at
/// all, and `$((1<<2))` — an arithmetic shift — opens nothing.
pub fn collect_heredocs(line: &str, out: &mut VecDeque<Heredoc>) {
    let scanned = scan(line);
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

        // The delimiter word: quotes are removed, a backslash escapes, and
        // either one marks the delimiter as quoted — the shell's own switch
        // for "no expansion in the body".
        let mut delimiter = String::new();
        let mut quoted = false;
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
                None if ch == '\'' || ch == '"' => {
                    quoted = true;
                    quote = Some(ch);
                }
                None if ch == '\\' => {
                    quoted = true;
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
            out.push_back(Heredoc {
                delimiter,
                strip_tabs,
                quoted,
            });
        }
        i = j.max(i + 2);
    }
}

/// Does the line close the heredoc's body?
///
/// The delimiter must be the WHOLE line, bar the leading tabs a `<<-` heredoc
/// strips. Shared by the blanking pass and the site scan so the two can never
/// disagree about where a body ends — a disagreement there is a guard and its
/// neighbour reading one command two ways.
fn closes_body(heredoc: &Heredoc, line: &str) -> bool {
    let candidate = if heredoc.strip_tabs {
        line.trim_start_matches('\t')
    } else {
        line
    };
    candidate == heredoc.delimiter.as_str()
}

/// A heredoc together with the command line that opened it and the body text.
///
/// Callers get the body as DATA so they can decide whether the shell would ever
/// run it (#1334): a quoted delimiter makes the body literal text, an unquoted
/// one expands `$(…)` and backticks inside it, and an interpreter reading the
/// heredoc runs the lot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HeredocSite {
    /// The heredoc itself: delimiter and how it was written.
    pub heredoc: Heredoc,
    /// The line that opened it, delimiter and all — where the consumer command
    /// word lives.
    pub open_line: String,
    /// The body, one entry per line, with no trailing newlines.
    pub body: Vec<String>,
}

impl HeredocSite {
    /// The body as one string, for whole-text tests such as `body_expands`.
    pub fn body_text(&self) -> String {
        self.body.join("\n")
    }
}

/// Every heredoc in `command`, with the line that opened it and its body.
///
/// Walks exactly the way [`strip_heredoc_bodies`] does, through the same
/// [`collect_heredocs`] and [`closes_body`], so the two views of one command
/// cannot drift apart.
pub fn heredoc_sites(command: &str) -> Vec<HeredocSite> {
    let mut sites: Vec<HeredocSite> = Vec::new();
    // Currently-open heredocs, each paired with the site it belongs to.
    let mut open: VecDeque<(Heredoc, usize)> = VecDeque::new();

    for line in command.split_inclusive('\n') {
        let (body, _newline) = match line.strip_suffix('\n') {
            Some(rest) => (rest, "\n"),
            None => (line, ""),
        };
        // Read what the open heredoc says about this line BEFORE touching the
        // queue, so the borrow ends with this expression.
        if let Some((closes, at)) = open.front().map(|(h, at)| (closes_body(h, body), *at)) {
            if closes {
                open.pop_front();
            } else if let Some(site) = sites.get_mut(at) {
                site.body.push(body.to_string());
            }
            continue;
        }
        let mut opened: VecDeque<Heredoc> = VecDeque::new();
        collect_heredocs(body, &mut opened);
        for heredoc in opened {
            sites.push(HeredocSite {
                heredoc: heredoc.clone(),
                open_line: body.to_string(),
                body: Vec::new(),
            });
            open.push_back((heredoc, sites.len() - 1));
        }
    }
    sites
}

/// Blank the bodies of the heredocs [`heredoc_sites`] reports for which
/// `blank_body` says the body is inert data, keeping everything else — the
/// command lines, and any body that still has to be classified.
///
/// This is the policy seam (#1327, #1334): the *mechanism* (where a body starts
/// and ends) lives here once, and each guard supplies only its own rule for
/// when a body may stop being read as a command. The heavy-command guard blanks
/// every body; the root-scan guard blanks a body only when the shell cannot turn
/// it into one.
pub fn strip_heredocs_where<F>(command: &str, blank_body: F) -> String
where
    F: Fn(&HeredocSite) -> bool,
{
    let sites = heredoc_sites(command);
    let mut next_site = 0usize;
    // Each body line is blanked or kept according to the site's own verdict.
    let mut pending: VecDeque<(Heredoc, bool)> = VecDeque::new();
    let mut out = String::with_capacity(command.len());

    for line in command.split_inclusive('\n') {
        let (body, newline) = match line.strip_suffix('\n') {
            Some(rest) => (rest, "\n"),
            None => (line, ""),
        };
        // Read the open heredoc's verdict BEFORE touching the queue, so the
        // borrow ends with this expression.
        if let Some((closes, blank)) = pending
            .front()
            .map(|(h, blank)| (closes_body(h, body), *blank))
        {
            if closes {
                pending.pop_front();
            }
            if blank {
                out.push_str(newline);
            } else {
                out.push_str(body);
                out.push_str(newline);
            }
            continue;
        }
        out.push_str(body);
        out.push_str(newline);

        let mut opened: VecDeque<Heredoc> = VecDeque::new();
        collect_heredocs(body, &mut opened);
        for heredoc in opened {
            // `heredoc_sites` walks the same lines in the same order, so the
            // nth heredoc seen here is the nth site.
            let blank = next_site < sites.len() && blank_body(&sites[next_site]);
            next_site += 1;
            pending.push_back((heredoc, blank));
        }
    }

    out
}

/// Does this heredoc body CONTAIN a shell expansion the shell would run?
///
/// An UNQUOTED delimiter makes the body's `$(…)`, `${…}` and backticks expand
/// before the text is handed to the consumer — measured on bash: `cat > f
/// <<EOF` with body `$(echo x)` writes `x`, while the same body under
/// `<<'EOF'` writes `$(echo x)`. That is the one way a heredoc BODY still
/// becomes a command, and it is why a body that expands can never be treated
/// as inert data.
///
/// Deliberately a plain substring test, not a quote-aware scan: inside a
/// heredoc body a quote is ordinary text, so `echo "$(date)"` in an unquoted
/// heredoc still expands. Reading the body with the quote scanner would call
/// that literal and open the hole this function closes.
pub fn body_expands(body: &str) -> bool {
    body.contains("$(") || body.contains("${") || body.contains('`')
}
