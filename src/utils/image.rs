/// Extract `<<IMG:path>>` markers from text.
///
/// Returns `(cleaned_text, vec_of_paths)` — the text has all markers removed
/// and trimmed, the vec contains the file paths in order of appearance.
pub fn extract_img_markers(text: &str) -> (String, Vec<String>) {
    extract_markers_with_prefix(text, "<<IMG:")
}

/// Extract `<<VID:path>>` markers from text — mirror of `extract_img_markers`
/// for video attachments. Used by channel handlers to strip the marker from
/// bot replies before display (the agent shouldn't normally echo it back, but
/// strip defensively so a leaking marker never lands in front of the user).
pub fn extract_vid_markers(text: &str) -> (String, Vec<String>) {
    extract_markers_with_prefix(text, VID_PREFIX)
}

/// Extract `<<react:emoji>>` directive from text.
///
/// Returns `(cleaned_text, Option<emoji>)` — valid directives are removed
/// (text trimmed) and the first extracted emoji is returned. Multiple valid
/// directives are all stripped but only the first emoji is returned.
///
/// The LLM outputs `<<react:👍>>` to signal a reaction-only response
/// (or a reaction alongside text). Channel handlers use the returned
/// emoji to call `set_message_reaction` on the user's message.
///
/// Both ends of the marker are matched tolerantly. The opening prefix: some
/// models escape the angle brackets and emit `<\react:` or `<\\react:` instead
/// of `<<react:`, and some drop the `react:` tag entirely and just double-
/// bracket the emoji, `<<✅>>` (see `match_react_open`). The closing terminator:
/// `>>`, an XML-style `</react>`, or a bare `>` all close the directive (see
/// `find_react_close`) — models trained on Cursor/Cline-style harnesses close
/// directives with `</tag>`, and that leaked mangled markers as raw text when
/// only `>>` was accepted. All of these normalize to the same extraction, so
/// the reaction still fires and the mangled marker never leaks into the chat as
/// raw text.
///
/// Unlike the `<<IMG:path>>` extractor this is deliberately strict, because
/// the marker can legitimately appear in PROSE when the agent talks about
/// the feature itself (docs, code review, this codebase). Two guards:
/// * the payload must look like an actual emoji (non-empty, ≤ 8 chars, no
///   ASCII) — `<<react:emoji>>` or `<<react:hello>>` written in prose stays
///   in the text and produces no reaction (a word payload once fired a bogus
///   REACTION_INVALID Telegram call and mutated the final text, breaking
///   exact-match dedup against the already-sent intermediate: both copies
///   of the message landed in the chat);
/// * occurrences inside backtick code spans are never treated as directives.
///
/// The second guard is silent by design but no longer invisible (#1183): when
/// a valid marker is skipped because it sat in a code span and nothing else
/// fired, one `tracing::warn!` names the refused emoji. A missing reaction is
/// then a one-grep diagnosis (`react directive`) instead of an unexplained
/// absence. The verdict itself is unchanged — docs examples still stay text.
pub fn extract_react_marker(text: &str) -> (String, Option<String>) {
    extract_react_marker_inner(text, true)
}

/// Like [`extract_react_marker`] but ignores backtick code spans — a marker
/// inside `` `…` `` still fires and is stripped. Use ONLY where the marker is
/// known to be a genuine directive, not prose that might discuss the feature:
/// a reaction-notification turn's response, whose expected output IS a bare
/// `<<react:emoji>>`. Small models there wrap the marker in a code span and
/// narrate their reasoning, so the strict extractor misses it — leaving the
/// marker as visible `<code>` text and firing no reaction.
pub fn extract_react_marker_lenient(text: &str) -> (String, Option<String>) {
    extract_react_marker_inner(text, false)
}

/// Reaction-path-only companion of [`extract_react_marker_lenient`] (#1670).
///
/// Removes every remaining marker-shaped occurrence whose payload fails
/// [`is_reaction_emoji`] — the empty `<<react:>>` (a model that forgot its
/// emoji), word payloads, keyword-less `<<noise>>` brackets. Such a marker
/// survives extraction as visible text and used to be delivered as a bubble;
/// in a forum group that bubble landed in General, in front of a dormant
/// topic (#1670). A reaction turn's output is a directive or the model's
/// narration — never prose discussing the feature — so unlike the strict
/// extractor this strips regardless of code spans and has no prose guard.
/// Valid markers are LEFT (the extractor already consumed them; leaving them
/// keeps this function idempotent-safe if ever called first). Unterminated
/// openings (`<<react:` with no terminator) are LEFT: there is no close to
/// anchor a strip to, and eating the rest of the text would be a worse leak.
pub fn strip_invalid_react_markers(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    while i < text.len() {
        let ch = text[i..].chars().next().expect("i lies on a char boundary");
        if ch == '<'
            && let Some(open_len) = match_react_open(&text[i..])
            && let Some((rel_end, term_len)) = find_react_close(&text[i + open_len..])
        {
            let payload = text[i + open_len..i + open_len + rel_end].trim();
            if !is_reaction_emoji(payload) {
                i += open_len + rel_end + term_len; // debris: drop the marker
                // A code-wrapped marker (`<<react:>>` in backticks) would
                // strand its delimiters as "``" — a still-visible empty
                // bubble. Pop one adjacent backtick from each side so the
                // whole span disappears and the turn degrades to silence.
                if out.ends_with('`') && text[i..].starts_with('`') {
                    out.pop();
                    i += 1;
                }
                // Collapse the spaces that framed the marker: debris in
                // mid-sentence must leave one gap, not two. (The extractor
                // never cared because its narration is dropped wholesale;
                // a stripped marker keeps the narration alive.)
                if out.ends_with(' ') && text[i..].starts_with(' ') {
                    i += 1;
                }
                continue;
            }
        }
        out.push(ch);
        i += ch.len_utf8();
    }
    out.trim().to_string()
}

fn extract_react_marker_inner(
    text_arg: &str,
    respect_code_spans: bool,
) -> (String, Option<String>) {
    // Pass 1: the plain scanner. Fires on canonical turns and preserves all
    // code-span semantics; the ONLY path taken when the text has no backticks.
    let plain = scan_react_text(text_arg, respect_code_spans);
    if plain.emoji.is_some() || !text_arg.contains('`') {
        return (plain.text, plain.emoji);
    }
    // Pass 2 (#1182): strict found nothing and backticks are present — try
    // orphan-fence recovery. A full junk-prefixed directive means the text is
    // a mangled REACTION TURN; recovery captures its emoji and returns the
    // remaining body. Prose about the feature disqualifies itself (real words
    // sit before the marker), so docs examples stay text. Recovery runs AFTER
    // strict, never instead of it: an empty prefix is legal fence-junk, so a
    // recovery-first order would eat every well-formed marker that merely
    // carries a trailing code fence.
    match recover_orphan_fenced_directive(text_arg) {
        Some((cleaned, emoji)) => (cleaned.trim().to_string(), Some(emoji)),
        None => {
            // Nothing fired and the strict pass skipped a valid marker because
            // it sat inside a code span: that is the silent drop of #1183. The
            // verdict is correct (docs examples must stay text) but it used to
            // leave ZERO trace, so a missing reaction was undiagnosable. Say
            // which emoji was refused and why; one grep on `react directive`
            // now finds it. Only the strict pass can land here — the lenient
            // extractor scans with `respect_code_spans = false`, so it can
            // never record a suppression.
            if let Some(suppressed) = &plain.suppressed {
                tracing::warn!(
                    "{}",
                    suppressed_directive_warning(&suppressed.emoji, suppressed.reason)
                );
            }
            (plain.text, plain.emoji)
        }
    }
}

/// One pass of [`scan_react_text`]: the text left behind, the first emoji
/// extracted as a real directive, and the first valid marker the code-span
/// guard refused to fire.
///
/// The third field exists only for observability (#1183): a suppressed marker
/// is behaviourally identical to prose about the feature, so without it the
/// silent drop can neither be asserted from a test nor reported in a log.
#[derive(Debug)]
pub(crate) struct ScanResult {
    /// Text with every extracted directive removed, trimmed.
    pub(crate) text: String,
    /// First valid reaction emoji extracted, if any.
    pub(crate) emoji: Option<String>,
    /// First valid reaction emoji found inside a code span and therefore NOT
    /// fired. Always `None` when the scan ran with `respect_code_spans =
    /// false`, since that mode never skips a marker.
    pub(crate) suppressed: Option<SuppressedDirective>,
}

/// A valid reaction marker the code-span guard refused to fire (#1183).
#[derive(Debug)]
pub(crate) struct SuppressedDirective {
    /// The emoji payload that was left in the text instead of fired.
    pub(crate) emoji: String,
    /// Why it was refused. Carried here so the log line and the tests share
    /// one wording instead of each restating it.
    pub(crate) reason: &'static str,
}

/// The only reason a valid marker is ever skipped: it sat inside a backtick
/// code span, so it is quoted documentation rather than a directive.
pub(crate) const CODE_SPAN_REASON: &str = "backtick code span";

/// The one log line a suppressed directive produces (#1183).
///
/// Split out of the `warn!` call so the wording is a single greppable string a
/// test can assert on without installing a tracing subscriber: a human hunting
/// a missing reaction greps the daily log for `react directive` and the emoji
/// is right there in the line.
pub(crate) fn suppressed_directive_warning(emoji: &str, reason: &str) -> String {
    format!(
        "react directive <<react:{emoji}>> suppressed inside a {reason} — no reaction \
         fired; emit the marker bare (outside backticks) to react"
    )
}

/// Single left-to-right scan extracting the first reaction marker, honouring
/// the code-span guard when `respect_code_spans` is set. Shared by both
/// passes of [`extract_react_marker_inner`].
pub(crate) fn scan_react_text(text: &str, respect_code_spans: bool) -> ScanResult {
    let mut out = String::with_capacity(text.len());
    let mut emoji: Option<String> = None;
    let mut suppressed: Option<SuppressedDirective> = None;
    let mut in_code = false;
    let mut i = 0;

    while i < text.len() {
        let ch = text[i..].chars().next().expect("i lies on a char boundary");
        if ch == '`' {
            in_code = !in_code;
            out.push(ch);
            i += 1;
            continue;
        }
        if let Some(open_len) = match_react_open(&text[i..])
            && let Some((rel_end, term_len)) = find_react_close(&text[i + open_len..])
        {
            let payload = text[i + open_len..i + open_len + rel_end].trim();
            if is_reaction_emoji(payload) {
                if !respect_code_spans || !in_code {
                    if emoji.is_none() {
                        emoji = Some(payload.to_string());
                    }
                    i += open_len + rel_end + term_len; // past the terminator
                    continue;
                }
                // Inside a code span the marker stays as text — but remember
                // the first one so the caller can report the suppression.
                if suppressed.is_none() {
                    suppressed = Some(SuppressedDirective {
                        emoji: payload.to_string(),
                        reason: CODE_SPAN_REASON,
                    });
                }
            }
        }
        out.push(ch);
        i += ch.len_utf8();
    }

    ScanResult {
        text: out.trim().to_string(),
        emoji,
        suppressed,
    }
}

/// Recovery pass for reaction directives mangled by an orphan code fence (#1182).
///
/// Shape observed in production: the message OPENS with junk made only of
/// fence/lang tokens (`<`, backticks, `\`, `~`, whitespace, an ascii-alnum
/// language tag like `html`) and a valid directive sits inside that junk
/// region. That prefix shape cannot be legitimate prose about the feature
/// (real discussion puts the marker after words like "use" or ":"), so a full
/// match (open + terminator + emoji payload) found there means the text is a
/// mangled REACTION TURN: slice past the junk and drop the paired trailing
/// lone-fence line. Anything else returns borrowed and unchanged.
/// True when everything before the directive is orphan-fence debris: an
/// optional stray `<` or `\`, an opening ``` fence with an optional short
/// language tag, then only whitespace/backticks/angle-brackets. Any real
/// word (letters outside the lang-tag slot) disqualifies, so prose like
/// ``use `<<react:👍>>` to react`` keeps its code-span semantics (#1182).
fn is_fence_junk_prefix(prefix: &str) -> bool {
    let mut rest = prefix.trim_start_matches([' ', '\t', '\r', '\n']);
    if let Some(r) = rest.strip_prefix('<').or_else(|| rest.strip_prefix('\\')) {
        rest = r.trim_start_matches([' ', '\t', '\r', '\n']);
    }
    if let Some(r) = rest.strip_prefix("```") {
        rest = r;
        let tag_len = rest.chars().take_while(|c| c.is_alphanumeric()).count();
        if tag_len > 12 {
            return false;
        }
        rest = &rest[tag_len..];
    }
    rest.bytes()
        .all(|b| matches!(b, b'`' | b'<' | b'\\' | b' ' | b'\t' | b'\r' | b'\n'))
}

/// Recovery pass for reaction directives mangled by an orphan code fence (#1182).
///
/// Shape observed in production: the message OPENS with junk made only of
/// fence/lang tokens (`<`, backticks, `\`, whitespace, an ascii-alnum
/// language tag like `html`) and a valid directive sits inside that junk
/// region. That prefix shape cannot be legitimate prose about the feature
/// (real discussion puts the marker after words like "use" or ":"), so a full
/// match (open + terminator + emoji payload) found there means the text is a
/// mangled REACTION TURN. Returns the body after the directive with the paired
/// trailing lone-fence line dropped, plus the captured emoji; `None` when no
/// junk-prefixed directive exists.
fn recover_orphan_fenced_directive(text: &str) -> Option<(String, String)> {
    if !text.contains('`') {
        return None;
    }
    let scan_end = text
        .char_indices()
        .map(|(i, _)| i)
        .chain(std::iter::once(text.len()))
        .find(|&i| i >= 240)
        .unwrap_or(text.len());
    let mut found: Option<(usize, String)> = None;
    for (i, ch) in text[..scan_end].char_indices() {
        if ch != '<' {
            continue;
        }
        if !is_fence_junk_prefix(&text[..i]) {
            continue;
        }
        if let Some(open_len) = match_react_open(&text[i..])
            && let Some((rel_end, term_len)) = find_react_close(&text[i + open_len..])
            && is_reaction_emoji(text[i + open_len..i + open_len + rel_end].trim())
        {
            let emoji = text[i + open_len..i + open_len + rel_end]
                .trim()
                .to_string();
            found = Some((i + open_len + rel_end + term_len, emoji));
            break;
        }
    }
    let (after, emoji) = found?;
    let mut owned = text[after..].to_string();
    if let Some(pos) = owned.rfind('\n')
        && owned[pos + 1..].trim_start().starts_with("```")
    {
        owned.truncate(pos);
    }
    Some((owned, emoji))
}

/// Match a reaction-marker opening at the start of `s`, tolerating prefixes
/// mangled by models that escape the angle brackets. Accepts a leading `<`
/// followed by any run of `<` or `\` characters, then `react:`, so the
/// canonical `<<react:` as well as `<\react:`, `<\\react:`, and `<react:` all
/// match. Returns the byte length of the matched opening (through `react:`),
/// or `None` when `s` does not begin with a marker opening.
///
/// Also matches the keyword-LESS form `<<EMOJI>>`: some models drop the
/// `react:` tag entirely and just bracket the emoji. That form is accepted only
/// when the leading run has at least two `<` characters — a single-bracket
/// `<x>` is one char from HTML/emoticon noise (and one char from a bare-`>`
/// terminator), so it must stay prose. The payload is NOT validated here; the
/// caller's `is_reaction_emoji` guard still rejects word payloads, so
/// `<<hello>>` stays text and only a real `<<✅>>` fires.
///
/// All matched bytes are ASCII (`<`, `\`, `react:`), so the returned length
/// always lands on a char boundary.
fn match_react_open(s: &str) -> Option<usize> {
    let bytes = s.as_bytes();
    if bytes.first() != Some(&b'<') {
        return None;
    }
    let mut j = 1;
    let mut angle_brackets = 1usize; // bytes[0] is '<'
    while let Some(c) = bytes.get(j) {
        match c {
            b'<' => {
                angle_brackets += 1;
                j += 1;
            }
            b'\\' => j += 1,
            _ => break,
        }
    }
    const TAG: &str = "react:";
    if s[j..].starts_with(TAG) {
        // Canonical keyword form: `<<react:` (any bracket count).
        Some(j + TAG.len())
    } else if angle_brackets >= 2 {
        // Keyword-less `<<EMOJI>>` — payload validated by the caller.
        Some(j)
    } else {
        None
    }
}

/// Find the earliest reaction-marker terminator in `s`, tolerating the strict
/// `>>` close as well as the `</react>` (XML-style close tag) and bare `>`
/// variants that models emit when they mangle the directive. Returns
/// `(offset, term_len)` — the byte offset where the terminator starts and its
/// byte length — or `None` when none is present.
///
/// When more than one candidate starts at the SAME offset the longest wins, so
/// a canonical `>>` is never mis-read as a bare `>` (which would strand the
/// trailing bracket in the output). All terminators are ASCII, so both the
/// offset and `offset + term_len` land on char boundaries.
fn find_react_close(s: &str) -> Option<(usize, usize)> {
    const TERMS: [&str; 3] = [">>", "</react>", ">"];
    let mut best: Option<(usize, usize)> = None;
    for term in TERMS {
        if let Some(pos) = s.find(term) {
            let better = match best {
                Some((bpos, blen)) => pos < bpos || (pos == bpos && term.len() > blen),
                None => true,
            };
            if better {
                best = Some((pos, term.len()));
            }
        }
    }
    best
}

/// A plausible reaction emoji: non-empty, short (compound emoji with skin
/// tones / VS-16 / ZWJ stay under 8 chars), and containing no ASCII — which
/// rejects words and placeholders like "emoji" or "hello" that appear when
/// the marker is mentioned in prose rather than used as a directive.
fn is_reaction_emoji(payload: &str) -> bool {
    !payload.is_empty() && payload.chars().count() <= 8 && payload.chars().all(|c| !c.is_ascii())
}

/// Generic `<<PREFIX:path>>` marker extractor. Walks the text, removes every
/// `<<PREFIX:...>>` occurrence, and collects the inner paths in order. UTF-8
/// safe (works on byte indices that lie on char boundaries — `find`/`replace_range`
/// handle that correctly for the ASCII delimiters used here).
///
/// Two rules this shares with the streaming scanners, because a reply must be
/// read the same way whichever entry point reaches it:
///   * a marker inside a code span or fence is DOCUMENTATION, not a directive
///     (#464) — the guard the markdown reference form has always had;
///   * a token that does not close on its own payload is literal text (#731),
///     and the walk CONTINUES past it rather than stopping: a later marker in
///     the same message is still a marker.
fn extract_markers_with_prefix(text: &str, prefix: &str) -> (String, Vec<String>) {
    let mut out = text.to_string();
    let mut paths = Vec::new();

    let mut from = 0;
    while let Some(rel) = out[from..].find(prefix) {
        let start = from + rel;
        // Recomputed per pass because `replace_range` below shifts every offset
        // after the removal — a cached map would be silently stale.
        let regions = code_regions(&out);
        if regions.get(start).copied().unwrap_or(false) {
            from = start + prefix.len();
            continue;
        }
        match parse_marker_at(&out, start, prefix) {
            Some((end, path)) => {
                if !path.is_empty() {
                    paths.push(path);
                }
                out.replace_range(start..end, "");
                from = start;
            }
            None => from = start + prefix.len(),
        }
    }

    (out.trim().to_string(), paths)
}

// ── Local image extraction (#286) ─────────────────────────────────────────
//
// A channel reply can carry an image in two forms: the proprietary marker
// `<<IMG:path>>` and the standard markdown reference `![alt](path)`. Models
// emit the markdown form by default, and a chat platform cannot read a host
// path — so the reference must be recognized, resolved against the session
// working directory, validated, and handed to the channel as real media.
// This section is that ONE place: every channel calls
// [`extract_local_images`] instead of parsing the text itself.

use std::path::{Path, PathBuf};

/// The shape a resolved media reference presents to the media-array builder:
/// the id its rewritten `tg://` reference points at, and the path whose bytes
/// must be read for it.
///
/// Implemented by the three resolved-ref families ([`ResolvedImageRef`],
/// [`ResolvedVideoRef`], [`ResolvedFileRef`]) so the one read-and-push loop in
/// `channels::telegram::delivery::read_media_entries` can serve all six sites
/// that build a `MediaEntry` array. The trait carries ONLY what those sites
/// need from the entry — the id, the path, and (for documents) the part name —
/// never the entry itself, so the helper cannot accidentally clone a whole
/// resolved value into the array.
pub(crate) trait MediaSource {
    /// The id the rewritten reference points at: `tg://photo?id=<id>`,
    /// `tg://video?id=<id>` or `tg://document?id=<id>`.
    fn media_id(&self) -> &str;
    /// The absolute path whose bytes are uploaded for this entry.
    fn media_path(&self) -> &Path;
}

/// Marker prefix for the proprietary image form.
const IMG_PREFIX: &str = "<<IMG:";

/// Marker prefix for the proprietary video form (#465) — one home for the
/// literal, so the bare extractor above and the validated video scanner below
/// cannot drift apart on what a video marker is.
const VID_PREFIX: &str = "<<VID:";

/// The media-id prefix the image family gives a rewritten reference: the
/// `imgN` in `tg://photo?id=imgN`.
///
/// Named here rather than spelled at the call sites because the rich request's
/// `media` entries are matched to references BY ID (`rich/table.rs`), so this
/// prefix and [`VID_ID_PREFIX`] must never be able to produce the same id
/// inside one message — a collision would bind a reference to the wrong entry.
/// Two distinct literals in one place is the whole mitigation.
pub const IMG_ID_PREFIX: &str = "img";

/// The media-id prefix the video family gives a rewritten reference: the
/// `vidN` in `tg://video?id=vidN`. See [`IMG_ID_PREFIX`] for why the two live
/// side by side.
pub const VID_ID_PREFIX: &str = "vid";

/// The media-id prefix the document family gives a rewritten reference: the
/// `docN` in `tg://document?id=docN`. See [`IMG_ID_PREFIX`] for why the three
/// live side by side.
///
/// The prefix is load-bearing, not decorative: the media array matches a
/// reference to an entry BY ID inside one message, so a document sharing a
/// prefix with an image would let one family's entry answer the other's
/// reference — which the API rejects with `RICH_MESSAGE_DOCUMENT_INVALID` and
/// costs the whole message (ADR §4.1).
pub const DOC_ID_PREFIX: &str = "doc";

/// Why a local media candidate could not become an attachment.
///
/// One enum for every local-media family — images, video (#465) and files
/// (#1916). The reasons a video cannot be delivered are the ones listed here (a
/// missing path, a directory, an empty file, an unreadable file), so a second
/// near-identical enum would be a second home for the same question. The
/// variants that need a remote fetch arm or an image format gate —
/// `UnsupportedFormat`, `DownloadFailed`, `TooMany`, `BadUrl` — are emitted by
/// neither video nor the local-file family: there is no container gate on the
/// video path, no remote fetch arm to fail, and no format gate on a document.
/// `TooLarge` is shared: an image hits the per-image ceiling, a file the
/// `sendDocument` one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LocalImageFailureReason {
    /// No filesystem entry at the resolved path.
    NotFound,
    /// The path exists but is not a regular file (directory, socket, …).
    NotAFile,
    /// The file exists and is regular but holds zero bytes.
    Empty,
    /// The leading bytes match no supported image format.
    UnsupportedFormat,
    /// The file exists but could not be opened or read.
    Unreadable,
    /// A remote reference could not be fetched (connect error, timeout, or a
    /// non-success HTTP status).
    DownloadFailed,
    /// More bytes than the family's ceiling — a remote image past the per-image
    /// limit, or a local file past the `sendDocument` one.
    TooLarge,
    /// The reply referenced more remote images than the per-reply budget.
    TooMany,
    /// A remote reference is not a usable image URL (`data:` payload that is
    /// not base64, a base64 body that is not an image, an unparsable URL).
    BadUrl,
    /// The attachment was extracted and validated, but the channel refused to
    /// send it (API error, media-type rejection, platform size ceiling).
    /// Distinct from every other reason: the reference is not the problem.
    DeliveryFailed,
}

impl LocalImageFailureReason {
    /// Short human- and model-facing phrase used in nudges and notices.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::NotFound => "file not found",
            Self::NotAFile => "not a regular file",
            Self::Empty => "file is empty (0 bytes)",
            Self::UnsupportedFormat => "not a supported image format (png/jpeg/gif/webp/bmp)",
            Self::Unreadable => "file could not be read",
            Self::DownloadFailed => {
                "could not be downloaded (unreachable, timed out, or HTTP error)"
            }
            Self::TooLarge => "larger than the size limit",
            Self::TooMany => "too many remote images in one reply (per-reply limit reached)",
            Self::BadUrl => "not a usable image URL",
            Self::DeliveryFailed => "the channel could not deliver it",
        }
    }
}

/// One local image reference that was removed from the reply but could not be
/// delivered, with the reason the model needs in order to fix it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalImageFailure {
    /// The reference exactly as it appeared in the reply text.
    pub raw: String,
    /// The path the reference resolved to, when resolution succeeded.
    pub resolved: Option<PathBuf>,
    /// Why the candidate was rejected.
    pub reason: LocalImageFailureReason,
}

impl LocalImageFailure {
    /// `raw (reason)` — the phrase quoted back to the model in a nudge.
    pub fn describe(&self) -> String {
        format!("{} ({})", self.raw, self.reason.as_str())
    }
}

/// A resolved local image together with the markdown title that captioned it.
///
/// Path and caption live in ONE value on purpose: the title belongs to the
/// picture written above it, and two parallel vectors would let them desync the
/// first time a candidate is dropped from one and not the other.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalImage {
    /// Absolute path to the image on disk.
    pub path: PathBuf,
    /// The markdown title — `![alt](target "title")` — to ship as the media
    /// caption. `None` when the reference carried no title.
    pub caption: Option<String>,
}

/// Result of scanning a reply for image references.
#[derive(Debug, Clone, Default)]
pub struct LocalImageScan {
    /// Reply text with every local image reference removed. Remote targets and
    /// references inside code spans are left untouched.
    pub text: String,
    /// Resolved and validated local images, in order of appearance.
    pub attachments: Vec<LocalImage>,
    /// Remote image URLs awaiting a fetch, in order of appearance.
    pub remote: Vec<String>,
    /// Rejected local candidates, in order of appearance.
    pub failures: Vec<LocalImageFailure>,
}

/// Where an image reference points.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ImageTarget {
    /// A network URL (`http://`, `https://`, `data:`) — the delivery layer
    /// fetches it so it ships as a native attachment like a local file.
    Remote(String),
    /// A local path, resolved to an absolute one.
    Local(PathBuf),
    /// A relative path with no base directory to resolve it against.
    Unresolved,
    /// A Telegram media reference (`tg://photo?id=…`, `tg://video|audio?id=…`,
    /// `attach://…`) — resolved SERVER-side against the rich request's `media`
    /// array, never against the filesystem (#334). Classifying one as a local
    /// path joined it to the session cwd, so the in-loop regen nudge quoted a
    /// nonsense `<cwd>/tg://photo?id=…` back to the model as actionable advice.
    MediaRef(String),
}

/// Per-byte predicate: `regions[i]` is true when byte `i` of `text` sits
/// inside a code span or fenced block. A backtick toggles the state, so a
/// fenced block (three backticks) and an inline span (one) both open and
/// close with the same rule — one home for "is this inside code", shared by
/// the markdown image scanner and the reaction-marker scanner.
pub fn code_regions(text: &str) -> Vec<bool> {
    let mut regions = vec![false; text.len()];
    let mut in_code = false;
    for (i, byte) in text.bytes().enumerate() {
        regions[i] = in_code;
        if byte == b'`' {
            in_code = !in_code;
        }
    }
    regions
}

/// Classify an image reference target and resolve local paths to absolute
/// ones: `~/…` through the shared tilde expander, absolute paths as-is, and
/// relative paths joined to `base_dir` (the session working directory).
pub fn classify_image_target(raw: &str, base_dir: Option<&Path>) -> ImageTarget {
    let trimmed = raw.trim();
    if is_remote_url(trimmed) {
        return ImageTarget::Remote(trimmed.to_string());
    }
    if is_telegram_media_ref(trimmed) {
        return ImageTarget::MediaRef(trimmed.to_string());
    }
    // A `file://` URI names a local file (#1968). Without this arm the generic
    // path below would join the raw URI to `base_dir` and resolve to nothing,
    // because `file:` is neither remote nor a media ref.
    if let Some(path) = local_file_path_from_uri(trimmed) {
        return ImageTarget::Local(path);
    }
    let expanded = crate::brain::tools::error::expand_tilde(trimmed);
    if expanded.is_absolute() {
        return ImageTarget::Local(expanded);
    }
    match base_dir {
        Some(dir) => ImageTarget::Local(join_relative_target(&expanded, dir)),
        None => ImageTarget::Unresolved,
    }
}

/// True when the reference is a Telegram media reference rather than a path.
/// These are resolved by Telegram against the `media` array of the rich request
/// that carries them, so a caller must never join one to the session cwd (#334).
pub(crate) fn is_telegram_media_ref(raw: &str) -> bool {
    let lower = raw.to_ascii_lowercase();
    lower.starts_with("tg://") || lower.starts_with("attach://")
}

/// True when the reference is a fetchable network URL rather than a local path.
/// `mailto:` and `ftp://` are deliberately absent: neither can yield image
/// bytes, so a reference carrying one is left in the text as written.
pub(crate) fn is_remote_url(raw: &str) -> bool {
    const SCHEMES: [&str; 3] = ["http://", "https://", "data:"];
    let lower = raw.to_ascii_lowercase();
    SCHEMES.iter().any(|scheme| lower.starts_with(scheme))
}

/// Does this path's EXTENSION name a format the image family can deliver (#864)?
///
/// An extension test is admissible here and nowhere else. [`validate_local_image`]
/// judges by BYTES — a `.png` holding text is not an image — but bytes need a
/// file to open, and the case this answers is precisely a path that cannot be
/// opened. The question is narrower than "is this an image": it is WHICH FAMILY
/// OWNS REPORTING a reference that could not be delivered, and the name is the
/// only evidence a missing path offers.
///
/// The set mirrors [`is_supported_image`] exactly, because that is what this
/// family can actually deliver; a name outside it belongs to the file family,
/// which reports it under its own noun ("File not attached") rather than
/// announcing a markdown document as an image.
fn names_an_image_extension(path: &Path) -> bool {
    matches!(
        path.extension()
            .and_then(|ext| ext.to_str())
            .map(|ext| ext.to_ascii_lowercase())
            .as_deref(),
        Some("png" | "jpg" | "jpeg" | "gif" | "webp" | "bmp")
    )
}

/// Validate a resolved local image candidate: it must exist, be a regular
/// file, hold at least one byte, and start with a supported image signature.
pub fn validate_local_image(path: &Path) -> Result<(), LocalImageFailureReason> {
    let meta = match std::fs::metadata(path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Err(LocalImageFailureReason::NotFound);
        }
        Err(_) => return Err(LocalImageFailureReason::Unreadable),
    };
    if !meta.is_file() {
        return Err(LocalImageFailureReason::NotAFile);
    }
    if meta.len() == 0 {
        return Err(LocalImageFailureReason::Empty);
    }
    let mut head = [0u8; 12];
    let mut file = std::fs::File::open(path).map_err(|_| LocalImageFailureReason::Unreadable)?;
    let read = std::io::Read::read(&mut file, &mut head)
        .map_err(|_| LocalImageFailureReason::Unreadable)?;
    if is_supported_image(&head[..read]) {
        Ok(())
    } else {
        Err(LocalImageFailureReason::UnsupportedFormat)
    }
}

/// Magic-byte check for the formats chat platforms accept as native images.
/// Minimum header lengths are enforced so short text that happens to start
/// with the same two ASCII letters (`BMW …`) is not read as an image.
pub(crate) fn is_supported_image(head: &[u8]) -> bool {
    const SIGNATURES: [&[u8]; 4] = [b"\x89PNG\r\n\x1a\n", b"\xff\xd8\xff", b"GIF87a", b"GIF89a"];
    if SIGNATURES.iter().any(|sig| head.starts_with(sig)) {
        return true;
    }
    if head.len() >= 12 && head.starts_with(b"RIFF") && &head[8..12] == b"WEBP" {
        return true;
    }
    head.len() >= 14 && head.starts_with(b"BM")
}

/// The file extension for an image whose leading bytes are `head`, so a fetched
/// remote image lands on disk with a name channels and users recognise. Only
/// call with bytes [`is_supported_image`] has accepted.
pub(crate) fn image_extension(head: &[u8]) -> &'static str {
    if head.starts_with(b"\x89PNG") {
        "png"
    } else if head.starts_with(b"\xff\xd8\xff") {
        "jpg"
    } else if head.starts_with(b"GIF") {
        "gif"
    } else if head.len() >= 12 && head.starts_with(b"RIFF") && &head[8..12] == b"WEBP" {
        "webp"
    } else {
        "bmp"
    }
}

/// The longest payload a marker may carry. A marker names a FILE PATH, so the
/// bound is generous (`PATH_MAX` is 4096 on Linux) and exists only to stop a
/// runaway scan, never to police a name.
const MARKER_PAYLOAD_MAX: usize = 4096;

/// Parse a `<<PREFIX:path>>` marker starting at `start`, which must lie on a
/// char boundary and begin `prefix`. Returns `(end_byte_exclusive, raw_path)`
/// with the payload trimmed, or `None` when the marker does not CLOSE ON ITS
/// OWN PAYLOAD — see the two bounds below. The single marker-parsing rule: both
/// the streaming scanners and [`extract_markers_with_prefix`] go through it.
///
/// **The terminator is bounded (#731).** The payload is a path, so it is one
/// line and it cannot contain another marker opener. Both facts are checked
/// before the marker is accepted, and either one failing makes the token
/// LITERAL TEXT rather than a directive. Without this, the terminator was the
/// first `>>` anywhere later in the message, so a bare `<<VID:` token written
/// in prose paired with the next real marker's terminator and everything
/// between them was deleted from the delivered reply — measured 2026-10-01,
/// where a report was truncated mid-sentence and two false "not attached"
/// notices named the swallowed prose as a path.
///
/// A caller must therefore treat `None` as LOCAL to this occurrence and keep
/// scanning: a later marker in the same text is still a marker.
fn parse_marker_at(text: &str, start: usize, prefix: &str) -> Option<(usize, String)> {
    debug_assert!(text[start..].starts_with(prefix));
    let payload_start = start + prefix.len();
    // Search AFTER the prefix. The old form searched from `start` and needed a
    // `payload_start > payload_end` guard for the case where the `>>` it found
    // sat inside the prefix itself; starting at the payload removes both the
    // inverted range and that guard.
    let rel_end = text[payload_start..].find(">>")?;
    let payload_end = payload_start + rel_end;
    let payload = &text[payload_start..payload_end];
    if payload.len() > MARKER_PAYLOAD_MAX
        || payload.contains('\n')
        || payload.contains('\r')
        || payload.contains("<<")
    {
        return None;
    }
    Some((payload_end + 2, payload.trim().to_string()))
}

/// Parse a markdown reference starting at `start` (a char boundary where the
/// text begins with `[`). `bracket_len` is the length of the opening bracket —
/// 2 for an image (`![alt](target)`), 1 for a link (`[label](target)`); the two
/// forms differ in nothing else. Accepts the angle-bracket form `(<target>)`
/// that markdown requires when the path holds spaces, and an optional `"title"`
/// / `'title'` after the target. Returns
/// `(end_byte_exclusive, label, raw_target, title)`.
///
/// `base_dir` is only read by the #793 space repair (below); every other
/// decision here is independent of it.
///
/// **The space repair (#793).** CommonMark ends a bare target at the first
/// whitespace, so `[label](/root/x/Выписка земельный участок.pdf)` parses a
/// truncated target, fails the closing-`)` check and returns `None` — the
/// reference is then copied through verbatim and the file is dropped SILENTLY,
/// because a parse failure happens upstream of the candidacy whose rejection is
/// what reports a failure and drives the self-healing nudge. When the strict
/// form does not close on `)`, the target is re-read to the paren that actually
/// closes the reference and handed to the resolver when it is about a file at
/// all (`repaired_target_is_candidate`). The gate asks SHAPE, not existence: a
/// missing path must reach the resolver so it can be REJECTED, which is what
/// fires the "fix the link target" nudge. Prose such as `[note](see the docs)`
/// has no separator and stays literal, which is the false-failure case the gate
/// exists for.
///
/// The label is the `alt` text for an image and the link text for a link. It is
/// returned for both — inert on the image legs, and the caption carrier for a
/// document. The title is the caption carrier for an image
/// (`![alt](chart.png "Quarterly revenue")` renders "Quarterly revenue" as the
/// photo's caption), so it is captured in both forms rather than stepped over.
fn parse_markdown_ref(
    text: &str,
    start: usize,
    bracket_len: usize,
    base_dir: Option<&Path>,
) -> Option<(usize, String, String, Option<String>)> {
    let open = match bracket_len {
        2 => "![",
        1 => "[",
        _ => return None,
    };
    debug_assert!(text[start..].starts_with(open));
    // `\![alt](path)` and `\[label](path)` are escaped literal text, not references.
    if start > 0 && text[..start].ends_with('\\') {
        return None;
    }
    let label_end = text[start + bracket_len..].find(']')?;
    let paren = start + bracket_len + label_end + 1;
    if !text[paren..].starts_with('(') {
        return None;
    }
    let label = text[start + bracket_len..start + bracket_len + label_end].to_string();
    let cursor = skip_whitespace(text, paren + 1);
    let (target, mut after_target) = if text[cursor..].starts_with('<') {
        let close = text[cursor + 1..].find('>')?;
        let target = text[cursor + 1..cursor + 1 + close].to_string();
        (target, cursor + 1 + close + 1)
    } else {
        let mut end = cursor;
        while let Some(ch) = text[end..].chars().next() {
            if ch.is_whitespace() || ch == ')' {
                break;
            }
            end += ch.len_utf8();
        }
        // #793: a bare target cannot hold a space under CommonMark, so a path
        // that does stops this scan early and the `)` check below fails. The
        // reference is then copied through verbatim — upstream of the candidacy
        // whose rejection is what reports a failure and drives the self-healing
        // nudge, so a wrong path would get neither an attachment nor a
        // correction. Re-read the target up to the next `)` and hand it to the
        // resolver when it is about a file at all (see
        // `repaired_target_is_candidate`): an existing file attaches, and a
        // path-shaped miss is REJECTED, which is exactly what fires the "fix the
        // link target" regen nudge. The strict parse above stays authoritative
        // wherever it already succeeded.
        //
        // Any markdown TITLE must be peeled off the span first. A title carries
        // spaces of its own, so a greedy read folds the caption into the path —
        // and because the folded span still carries a separator it passes the
        // shape gate and reaches the resolver as a path that does not exist.
        // The reference then loses the attachment the STRICT parse already
        // handled correctly: `![alt](/tmp/x/chart.png "the chart")` delivered
        // nothing. A title is not part of the target.
        if !text[end..].starts_with(')')
            && let Some(close) = closing_paren_outside_quotes(text, cursor)
        {
            let (span, span_after) = split_trailing_title(text, cursor, close);
            if repaired_target_is_candidate(span, base_dir) {
                (span.to_string(), span_after)
            } else {
                (text[cursor..end].to_string(), end)
            }
        } else {
            (text[cursor..end].to_string(), end)
        }
    };
    after_target = skip_whitespace(text, after_target);
    // The title is the only caption carrier markdown offers, so it is captured
    // here instead of being stepped over.
    let mut title: Option<String> = None;
    if let Some(quote) = text[after_target..].chars().next()
        && (quote == '"' || quote == '\'')
    {
        let close = text[after_target + 1..].find(quote)?;
        let parsed = text[after_target + 1..after_target + 1 + close].trim();
        if !parsed.is_empty() {
            title = Some(parsed.to_string());
        }
        after_target = skip_whitespace(text, after_target + 1 + close + 1);
    }
    if !text[after_target..].starts_with(')') || target.trim().is_empty() {
        return None;
    }
    Some((after_target + 1, label, target, title))
}

/// Byte offset (relative to `cursor`) of the `)` that CLOSES a reference,
/// skipping any `)` that sits inside a quoted markdown title.
///
/// A title may legally contain `)`: `![alt](chart.png "revenue) 2026")` is
/// valid markdown and the reference closes on the paren AFTER the closing
/// quote. A greedy read to the FIRST `)` therefore stops inside the caption,
/// accepts a span whose title never closes, and parses a target no file can
/// match — the message then keeps ` 2026")` as dead text and the caption is
/// lost (`#793`, caught by the CI gate on `a3bdffa1c`:
/// `an_inexpressible_caption_is_dropped_rather_than_mangling_the_reference`).
///
/// A quote only OPENS a title when whitespace precedes it, the same rule
/// `split_trailing_title` peels by: that keeps an apostrophe inside a filename
/// (`/root/x/O'Brien report.pdf`) part of the path instead of swallowing the
/// rest of the reference. An unbalanced quote returns `None`, which declines
/// the repair and leaves the text literal — the safe direction.
fn closing_paren_outside_quotes(text: &str, cursor: usize) -> Option<usize> {
    let mut quote: Option<char> = None;
    let mut idx = cursor;
    let mut prev_whitespace = true;
    while let Some(ch) = text[idx..].chars().next() {
        match quote {
            Some(q) => {
                if ch == q {
                    quote = None;
                }
            }
            None => {
                if (ch == '"' || ch == '\'') && prev_whitespace {
                    quote = Some(ch);
                } else if ch == ')' {
                    return Some(idx - cursor);
                }
            }
        }
        prev_whitespace = ch.is_whitespace();
        idx += ch.len_utf8();
    }
    None
}

/// Peel a trailing markdown title off a greedy target span.
///
/// Returns the target and the byte index the title starts at. A title is the
/// caption carrier for an image and a decoration for a document, but it is
/// never part of the PATH — and it holds spaces of its own, so a greedy read to
/// the closing `)` would fold it into the target. That is not cosmetic: the
/// folded span still carries a separator, so it passes the shape gate and the
/// resolver rejects a path that no file can ever match, losing the attachment
/// the strict parse already delivered (#793 regression, ten legs across five
/// test files).
///
/// Only a quoted span PRECEDED BY WHITESPACE counts as a title, which is the
/// markdown rule; anything else stays part of the path, so a filename holding a
/// quote is not silently truncated.
fn split_trailing_title(text: &str, cursor: usize, close: usize) -> (&str, usize) {
    let span = &text[cursor..cursor + close];
    let trimmed = span.trim_end();
    let Some(quote) = trimmed.chars().last().filter(|c| *c == '"' || *c == '\'') else {
        return (span, cursor + close);
    };
    let body = &trimmed[..trimmed.len() - quote.len_utf8()];
    let Some(open) = body.rfind(quote) else {
        return (span, cursor + close);
    };
    let separated = body[..open]
        .chars()
        .last()
        .is_some_and(|c| c.is_whitespace());
    if !separated {
        return (span, cursor + close);
    }
    (span[..open].trim_end(), cursor + open)
}

/// Whether a space-bearing bare target is the resolver's business at all — the
/// gate on the #793 repair.
///
/// The question is deliberately NOT "does this file exist". An existence gate
/// answers a MISSING file exactly the way it answers prose, and that is the one
/// outcome the failure machinery is built to prevent: a model that wrote
/// `/root/mail/report final.pdf` when the file is really
/// `/root/mail/report-final.pdf` would get no attachment AND no correction,
/// because the reference never becomes a candidate, so nothing is rejected, so
/// the regen ladder that exists to say *"Fix the link target or drop the link,
/// then re-emit your COMPLETE reply"* ([`crate::brain::agent::service::nudge::
/// local_file_regen_nudge`], driven from the tool loop) never fires. A wrong
/// path must be able to speak.
///
/// So a span qualifies when it is either a real file or SHAPED like a path —
/// absolute, `~`-rooted (which expands to absolute), or carrying a directory
/// separator. Prose such as `[note](see the docs)` is neither and stays silent,
/// which is the case this gate exists for; shape, not existence, settles it.
///
/// Deliberately family-agnostic: the family's own resolver still decides whether
/// the file is DELIVERABLE (the image format gate, the document size ceiling) and
/// still owns the failure reason, so this answers only "is this span about a file
/// at all".
fn repaired_target_is_candidate(target: &str, base_dir: Option<&Path>) -> bool {
    let trimmed = target.trim();
    if trimmed.is_empty()
        || has_url_scheme(trimmed)
        || is_remote_url(trimmed)
        || is_telegram_media_ref(trimmed)
    {
        return false;
    }
    let expanded = crate::brain::tools::error::expand_tilde(trimmed);
    let absolute = expanded.is_absolute();
    let path = if absolute {
        expanded
    } else {
        match base_dir {
            Some(dir) => dir.join(expanded),
            None => return false,
        }
    };
    // A real file is always the family's business.
    if path.is_file() {
        return true;
    }
    // Nothing there — but a path-shaped span is a MISSING file, not prose. Hand
    // it over so the resolver rejects it with `NotFound` and the nudge can ask
    // for the correction (#793).
    absolute || trimmed.contains(std::path::MAIN_SEPARATOR)
}

/// Byte offset of the first non-whitespace char at or after `from`.
fn skip_whitespace(text: &str, from: usize) -> usize {
    let mut cursor = from;
    while let Some(ch) = text[cursor..].chars().next() {
        if !ch.is_whitespace() {
            break;
        }
        cursor += ch.len_utf8();
    }
    cursor
}

/// What a scan does with a REMOTE image reference (`http(s)://`, `data:`).
///
/// The two call-site families want opposite things, and getting it wrong is
/// silent: a delivery-bound scan must remove the reference because it is about
/// to ship the image itself, while a strip-only scan has no fetch step and
/// would delete the link outright.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RemoteRefs {
    /// Collect the URL and remove the reference from the text. The delivery
    /// layer fetches it and ships it as native media; leaving it in place would
    /// show the user the same picture twice.
    Fetch,
    /// Leave the reference in the text and collect nothing. Used by strip-only
    /// call sites, which have nothing to fetch with — deleting a link there
    /// would lose it, and recording it as "awaiting a fetch" would be a lie.
    KeepInText,
}

/// File one parsed image reference into the scan accumulators. Returns `true`
/// when the reference was consumed and must leave the reply text.
///
/// `strip_unresolved` separates the two forms: a marker (`<<IMG:…>>`) always
/// leaves the text, because the token IS the directive — leaving it would leak
/// machine syntax into the reply and there is no prose form to preserve; a
/// markdown reference whose relative target has no base directory to resolve
/// against stays verbatim, as it may be ordinary prose that merely looks like a
/// reference.
///
/// A marker's remote target always leaves the text whatever `remote` says — a
/// marker names an attachment by construction, never a hyperlink, so there is
/// no link to preserve.
///
/// `caption` is the markdown title the reference carried, bound to the image it
/// captions. A marker has no title form, so it always passes `None`.
///
/// `embed` says whether the author wrote EMBED syntax (`![alt](target)`) rather
/// than a link (`[label](target)`). It decides exactly one thing: whether a
/// REMOTE target is a fetch candidate. ADR §2 rule 6 makes the two forms
/// equivalent for LOCAL paths — the harness is the only thing that can attach
/// those, so the author's syntax never routes the file — but a remote URL stays
/// verbatim (ADR §3.2) unless the author asked for an image, because
/// `[#1](https://…)` is an ordinary hyperlink: fetching it returns HTML, fails
/// magic-byte validation, and reports a "could not be delivered" trailer over a
/// link that was never an image (#825, introduced when #820 widened this walk to
/// both markdown forms). Markers pass `true`: a marker names an attachment by
/// construction, never an ordinary hyperlink.
fn record_candidate(
    raw: String,
    caption: Option<String>,
    base_dir: Option<&Path>,
    strip_unresolved: bool,
    remote: RemoteRefs,
    embed: bool,
    scan: &mut LocalImageScan,
) -> bool {
    match classify_image_target(&raw, base_dir) {
        ImageTarget::Local(path) => {
            match validate_local_image(&path) {
                Ok(()) => scan.attachments.push(LocalImage { path, caption }),
                // ADR §3.1: a family's REJECTION is not a verdict that the
                // reference is detached — it hands the reference to the next
                // family, which under this ADR is the document one. Bytes that
                // are not an image are therefore not an image FAILURE when the
                // author wrote a markdown reference: the reference stays in the
                // text and the file family claims it.
                //
                // The machine form (`strip_unresolved`, i.e. a `<<IMG:…>>`
                // marker) is the exception: no other reader parses it, so a
                // marker that is not an image is a genuine failure and must be
                // reported rather than silently handed on.
                Err(LocalImageFailureReason::UnsupportedFormat) if !strip_unresolved => {
                    return false;
                }
                // The same hand-off, for a path that cannot be read at all
                // (#864). The bytes test above decides by CONTENT, which needs a
                // file to open — so a reference to a file that does not exist
                // never reaches it, and a missing `.md` was reported by the image
                // family as "Image not attached" over a markdown document
                // (measured 2026-11-17T04:04:51Z). The extension is admissible
                // evidence here and nowhere else, because the question this arm
                // answers is narrower than "is this an image": it is WHICH FAMILY
                // OWNS REPORTING the failure, and for a path that cannot be
                // opened the name is all there is. When the name is not one the
                // image family can deliver, the reference stays in the text and
                // the file family reports it under its own noun.
                Err(_) if !strip_unresolved && !names_an_image_extension(&path) => {
                    return false;
                }
                Err(reason) => scan.failures.push(LocalImageFailure {
                    raw,
                    resolved: Some(path),
                    reason,
                }),
            }
            true
        }
        ImageTarget::Remote(url) => {
            // ADR §3.2: a remote URL stays verbatim unless the author asked for
            // an image with EMBED syntax. A link-syntax target is an ordinary
            // hyperlink — prose, not an attachment request — so it is never a
            // fetch candidate and never becomes a failure notice (#825).
            if !embed {
                return false;
            }
            // Only a delivery scan has a fetch step, and `LocalImageScan::remote`
            // means "awaiting a fetch" — so a strip-only scan records nothing and
            // removal falls back to the marker/markdown distinction.
            if remote == RemoteRefs::Fetch {
                scan.remote.push(url);
                true
            } else {
                strip_unresolved
            }
        }
        ImageTarget::MediaRef(_) => {
            // Not a file and not fetchable by us: Telegram resolves it against the
            // `media` array of the rich request that carries it (#334). Recording it
            // as a local failure is what produced the cwd-joined nonsense nudge.
            // Nothing to attach, nothing to fetch — leave the text as written.
            strip_unresolved
        }
        ImageTarget::Unresolved => {
            if strip_unresolved {
                scan.failures.push(LocalImageFailure {
                    raw,
                    resolved: None,
                    reason: LocalImageFailureReason::NotFound,
                });
            }
            strip_unresolved
        }
    }
}

/// Scan a reply for image references in both forms and hand back the text
/// without them, the validated local attachments, the remote URLs awaiting a
/// fetch, and the rejected candidates.
///
/// `base_dir` is the session working directory: a relative path resolves
/// against it. With no base directory (a strip-only call site that has no
/// session handle) a relative markdown target stays verbatim in the text,
/// while `~`-prefixed and absolute targets still resolve and deliver.
///
/// Removal semantics: a validated image leaves the text and becomes an
/// attachment; a rejected local candidate leaves the text and becomes a
/// failure (dead markdown never reaches the user, and the failure is what
/// drives the self-healing nudge). Remote targets and anything inside a code
/// span are collected as [`LocalImageScan::remote`] rather than left as bare
/// markdown — the delivery layer fetches them so they ship as native media.
///
/// For a call site with no fetch step, use [`strip_image_references`]: it keeps
/// a remote reference in the text instead of deleting a link nobody will
/// replace.
pub fn extract_local_images(text: &str, base_dir: Option<&Path>) -> LocalImageScan {
    scan_image_references(text, base_dir, RemoteRefs::Fetch)
}

/// Strip-only variant of [`extract_local_images`] for call sites that sanitise
/// text without delivering anything (intermediate bubbles, command detection,
/// reaction prompts). Local markers and validated paths still leave the text —
/// the delivery path re-runs extraction on the final reply — but a remote
/// reference stays in place, because nothing downstream will fetch it.
pub fn strip_image_references(text: &str, base_dir: Option<&Path>) -> LocalImageScan {
    scan_image_references(text, base_dir, RemoteRefs::KeepInText)
}

/// One resolved image reference and the media id assigned to it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedImageRef {
    /// The id the rewritten reference points at: `tg://photo?id=<id>`.
    pub id: String,
    /// The validated image, path and caption bound in one value as everywhere
    /// else in this module.
    pub image: LocalImage,
}

impl MediaSource for ResolvedImageRef {
    fn media_id(&self) -> &str {
        &self.id
    }
    fn media_path(&self) -> &Path {
        &self.image.path
    }
}

/// A text prepared for the rich media plane, in both forms a mid-turn
/// intermediate needs.
///
/// Two buffers come out of ONE walk, so a reference is classified and
/// validated (stat + header read) exactly once per intermediate rather than
/// once per form — and the two forms cannot disagree about which references
/// were images, because they were decided by the same predicate on the same
/// pass.
#[derive(Debug, Clone, Default)]
pub struct LocalImageRewrite {
    /// Input with every resolvable local reference replaced IN PLACE by
    /// `![<alt>](tg://photo?id=<prefix><n>)`. Refs inside code spans, remote
    /// targets and Telegram media refs are left byte-identical. This is the
    /// form the rich send carries, with its `media` array.
    pub rich: String,
    /// Input with every resolvable local reference removed — the shape
    /// [`strip_image_references`] already produces, for the fold path and for
    /// the HTML fallback, which has no media array and would otherwise ship a
    /// `tg://` reference as dead visible markdown.
    pub stripped: String,
    /// Resolved images in order of appearance, with the id each got.
    pub entries: Vec<ResolvedImageRef>,
    /// Rejected candidates, in order of appearance.
    pub failures: Vec<LocalImageFailure>,
}

/// Walk state for [`rewrite_local_images`], holding the per-reference policy so
/// the walk itself stays a single readable loop.
struct Rewriter<'a> {
    base_dir: Option<&'a Path>,
    id_prefix: &'a str,
    already_delivered: &'a [PathBuf],
    out: LocalImageRewrite,
}

impl Rewriter<'_> {
    /// File one parsed reference. Returns `true` when the reference was
    /// consumed and must leave BOTH text buffers — the same split
    /// [`record_candidate`] draws for the scan, so a reference that stays
    /// verbatim in the scan's text stays verbatim in both of ours.
    ///
    /// `strip_unresolved` distinguishes the two reference forms exactly as
    /// [`record_candidate`] does: a marker is machine syntax and always leaves
    /// the text, while a markdown reference whose target cannot be resolved
    /// stays verbatim, because it may be ordinary prose that merely looks like
    /// a reference.
    fn file(
        &mut self,
        raw: &str,
        alt: &str,
        caption: Option<String>,
        strip_unresolved: bool,
    ) -> bool {
        match classify_image_target(raw, self.base_dir) {
            ImageTarget::Local(path) => match validate_local_image(&path) {
                Ok(()) => {
                    // Comparison is on the RESOLVED ABSOLUTE path, which is
                    // what classify_image_target returns, so two spellings of
                    // one file (`~/x.png` and `/root/x.png`) dedup correctly.
                    if self.already_delivered.contains(&path) {
                        // The picture is already in the chat. Consume the
                        // reference, record nothing, report no failure: a
                        // delivered picture is not a lost one, and a second
                        // bubble for a picture the reader has would be noise.
                        return true;
                    }
                    // The photo wall, and why it is a DECLINE rather than a
                    // failure (#823 L16): Telegram refuses a `sendPhoto` above
                    // 10 MiB, so emitting `tg://photo` for one buys a 400, a
                    // sacrificed entry and a dead `!` + link on screen.
                    // Returning `false` leaves the reference verbatim, and the
                    // FILE family — which walks this same text afterwards —
                    // claims it as a document, the one form that carries bytes
                    // this large. A file already delivered was consumed above,
                    // so this can never steal a dedup.
                    let oversize = std::fs::metadata(&path)
                        .map(|meta| meta.len() > TELEGRAM_PHOTO_MAX_BYTES)
                        .unwrap_or(false);
                    if oversize {
                        return false;
                    }
                    let id = format!("{}{}", self.id_prefix, self.out.entries.len());
                    let alt = if alt.trim().is_empty() { "image" } else { alt };
                    let title = rich_title(caption.as_deref());
                    self.out
                        .rich
                        .push_str(&format!("![{alt}](tg://photo?id={id}{title})"));
                    self.out.entries.push(ResolvedImageRef {
                        id,
                        image: LocalImage { path, caption },
                    });
                }
                // ADR §3.1: a rejection hands the reference to the next
                // family rather than detaching it. Bytes that are not an image
                // stay in the text so the document family can claim them; the
                // machine marker form keeps its failure, because no other
                // reader parses a `<<IMG:…>>` and a silent hand-on would lose
                // the model's own directive.
                Err(LocalImageFailureReason::UnsupportedFormat) if !strip_unresolved => {
                    return false;
                }
                Err(reason) => self.out.failures.push(LocalImageFailure {
                    raw: raw.to_string(),
                    resolved: Some(path),
                    reason,
                }),
            },
            // Remote targets and Telegram media refs have nothing to embed
            // here: the rich plane's media array is built from local bytes, and
            // deleting a link nothing downstream will fetch is the #286 loss
            // this call site must not reintroduce.
            ImageTarget::Remote(_) | ImageTarget::MediaRef(_) => return strip_unresolved,
            ImageTarget::Unresolved => {
                if strip_unresolved {
                    self.out.failures.push(LocalImageFailure {
                        raw: raw.to_string(),
                        resolved: None,
                        reason: LocalImageFailureReason::NotFound,
                    });
                }
                return strip_unresolved;
            }
        }
        true
    }
}

/// Render a local image's caption as the markdown title of its rewritten
/// reference — the only caption channel this plane offers.
///
/// The rich media array has no caption field (Telegram ignores one on
/// `InputRichMessageMedia`), so the caption rides the markdown title instead:
/// measured 2026-09-27, a `tg://photo` reference titled `"CAP"` renders with
/// `caption: CAP` and the same reference untitled renders with none at all.
///
/// Emitted only when the caption is expressible with the one delimiter measured
/// to work. The returned string INCLUDES its separating space, because markdown
/// requires `![alt](target "title")` — without it the title fuses into the
/// target, the media id stops resolving, and the orphan shield escapes the `!`
/// so the image renders as literal text.
///
/// A caption containing `)` (terminates the reference), `"` (no alternative
/// delimiter is measured to work, and a malformed reference can fail the whole
/// message) or `\` (escape interaction) is dropped, which is exactly today's
/// caption-less behaviour: the image still arrives, merely unnamed. Newlines
/// fold to spaces because the reference must stay on one line.
fn rich_title(caption: Option<&str>) -> String {
    let Some(caption) = caption else {
        return String::new();
    };
    let folded = caption.split_whitespace().collect::<Vec<_>>().join(" ");
    if folded.is_empty() || folded.contains([')', '"', '\\']) {
        return String::new();
    }
    format!(" \"{folded}\"")
}

/// Rewrite a mid-turn intermediate for the rich media plane (#502).
///
/// The sibling of [`scan_image_references`]: same walk, same `code_regions`
/// guard, same [`classify_image_target`] + [`validate_local_image`]
/// classification, so a reference is judged by exactly one rule set no matter
/// which consumer asks. What differs is the output — a reference that resolves
/// becomes an EMBEDDED picture in `rich` rather than leaving the text entirely,
/// which is the whole point: the promotion path already carries a media array
/// and already uploads bytes via multipart `attach://`, it was simply never
/// shown the image.
///
/// `base_dir` is the session working directory, and it is passed `Some` by the
/// intermediate call sites (#502). Absolute and `~`-prefixed targets behave
/// exactly as before; a RELATIVE target now resolves against that base, the
/// same base the final-response leg already uses. Two consequences, both
/// intended: a relative reference that resolves is delivered instead of
/// shipping as dead markdown, and one that does not resolve is recorded as a
/// [`LocalImageFailure`] so the honest notice can name it instead of removing
/// it in silence.
///
/// `already_delivered` is a snapshot of the paths this turn has already put in
/// the chat. It is a plain slice rather than turn state so this module stays
/// channel-agnostic.
pub fn rewrite_local_images(
    text: &str,
    base_dir: Option<&Path>,
    id_prefix: &str,
    already_delivered: &[PathBuf],
) -> LocalImageRewrite {
    let regions = code_regions(text);
    let mut rw = Rewriter {
        base_dir,
        id_prefix,
        already_delivered,
        out: LocalImageRewrite {
            rich: String::with_capacity(text.len()),
            stripped: String::with_capacity(text.len()),
            entries: Vec::new(),
            failures: Vec::new(),
        },
    };
    let mut i = 0;

    while i < text.len() {
        if !regions[i]
            && text[i..].starts_with(IMG_PREFIX)
            && let Some((end, raw)) = parse_marker_at(text, i, IMG_PREFIX)
        {
            if !raw.is_empty() {
                // A marker carries no alt and no title, exactly as the scan's
                // own call site passes `None` for the caption.
                rw.file(&raw, "", None, true);
            }
            i = end;
            continue;
        }
        // ADR §2 rule 6: BOTH forms are read. The kind of the bytes decides the
        // entry, the `!` decides only whether anything attaches on the wire, and
        // the harness always writes `!` back — so `[chart.png](p)` and
        // `![chart.png](p)` must end up identical. Reading only the embed form
        // let the author's syntax route the file.
        if !regions[i]
            && let Some(bracket_len) = markdown_ref_bracket_len(text, i)
            && let Some((end, label, raw, caption)) =
                parse_markdown_ref(text, i, bracket_len, base_dir)
            && rw.file(&raw, &label, caption, false)
        {
            i = end;
            continue;
        }
        // Not consumed: fall through and copy the reference verbatim,
        // one char at a time, exactly as the scan does.
        let ch = text[i..].chars().next().expect("i lies on a char boundary");
        rw.out.rich.push(ch);
        rw.out.stripped.push(ch);
        i += ch.len_utf8();
    }

    rw.out.rich = rw.out.rich.trim().to_string();
    rw.out.stripped = rw.out.stripped.trim().to_string();
    rw.out
}

fn scan_image_references(
    text: &str,
    base_dir: Option<&Path>,
    remote: RemoteRefs,
) -> LocalImageScan {
    let regions = code_regions(text);
    let mut scan = LocalImageScan {
        text: String::with_capacity(text.len()),
        ..LocalImageScan::default()
    };
    let mut i = 0;

    while i < text.len() {
        if !regions[i]
            && text[i..].starts_with(IMG_PREFIX)
            && let Some((end, raw)) = parse_marker_at(text, i, IMG_PREFIX)
        {
            if !raw.is_empty() {
                record_candidate(raw, None, base_dir, true, remote, true, &mut scan);
            }
            i = end;
            continue;
        }
        // ADR §2 rule 6: both markdown forms, so the author's syntax never
        // routes the file (see the rewriter's twin above). The form still
        // decides whether a REMOTE target is fetched (#825) — that distinction
        // is passed through as `embed`, not acted on here.
        if !regions[i]
            && let Some(bracket_len) = markdown_ref_bracket_len(text, i)
            && let Some((end, _label, raw, caption)) =
                parse_markdown_ref(text, i, bracket_len, base_dir)
            && record_candidate(
                raw,
                caption,
                base_dir,
                false,
                remote,
                bracket_len == 2,
                &mut scan,
            )
        {
            i = end;
            continue;
        }
        let ch = text[i..].chars().next().expect("i lies on a char boundary");
        scan.text.push(ch);
        i += ch.len_utf8();
    }

    scan.text = scan.text.trim().to_string();
    scan
}

/// The honest user-visible line for images that could not be delivered, used
/// when the self-healing nudge budget is exhausted. `None` when there is
/// nothing to report.
pub fn failure_notice(failures: &[LocalImageFailure]) -> Option<String> {
    media_failure_notice(failures, "Image", "an image")
}

/// [`failure_notice`] for the video family: the same shape, its own noun (#465).
///
/// A separate entry point rather than a caller-supplied noun because the
/// sentence names its family twice ("Image not attached — the reply referenced
/// an image …"), and a notice that says "Image" over a missing clip is a wrong
/// statement about what the reader is looking at. Both families share the
/// FAILURE SHAPE ([`LocalImageFailure`], one reason enum) — only the wording
/// differs, so the wording is where the split lives.
pub fn video_failure_notice(failures: &[LocalImageFailure]) -> Option<String> {
    media_failure_notice(failures, "Video", "a video")
}

fn media_failure_notice(
    failures: &[LocalImageFailure],
    noun: &str,
    article_noun: &str,
) -> Option<String> {
    if failures.is_empty() {
        return None;
    }
    let mut notice = format!(
        "⚠️ {noun} not attached — the reply referenced {article_noun} that could not be delivered:"
    );
    for failure in failures {
        notice.push_str("\n- ");
        notice.push_str(&failure.describe());
    }
    Some(notice)
}

/// Append [`failure_notice`] to a reply body, separated by a blank line.
///
/// Every channel's delivery site uses this shape, and the empty-body case is
/// why it lives here rather than being spelled out at each site: a reply whose
/// ONLY content was a broken image reference leaves an empty body, and
/// `format!("{body}\n\n{notice}")` would then deliver the notice as a
/// blank-line-prefixed message (or, worse, be skipped by a downstream
/// emptiness check and say nothing at all). An empty body becomes the notice.
pub fn append_failure_notice(body: &str, failures: &[LocalImageFailure]) -> String {
    append_media_notice(body, failure_notice(failures))
}

/// [`append_failure_notice`] for the video family (#465) — the same empty-body
/// rule, applied to [`video_failure_notice`].
pub fn append_video_failure_notice(body: &str, failures: &[LocalImageFailure]) -> String {
    append_media_notice(body, video_failure_notice(failures))
}

fn append_media_notice(body: &str, notice: Option<String>) -> String {
    match notice {
        None => body.to_string(),
        Some(notice) => {
            if body.trim().is_empty() {
                notice
            } else {
                format!("{}\n\n{notice}", body.trim_end())
            }
        }
    }
}

// ── Local video extraction (#465) ─────────────────────────────────────────
//
// The video family is the image family's sibling, deliberately. A reply can
// carry a video in the same two forms (`<<VID:path>>` and the markdown
// reference), it resolves against the same session working directory, and it
// feeds the same two consumers: a scan for the call sites that only sanitise
// text, and a validated rewrite for the rich media plane.
//
// Before #465 the marker had a parser and no delivery. `extract_vid_markers`
// returned bare paths that every caller discarded, and on Telegram the marker
// was not even stripped — `strip_image_references` reads only `<<IMG:` — so a
// `<<VID:…>>` in a reply shipped to the user as literal text while the video
// never arrived.
//
// Two rules are INHERITED from the image scanner rather than re-decided here,
// so one question keeps one home:
//   * BOTH forms have a code-span guard (#464) — a marker or a markdown
//     reference inside a fenced or backticked span stays byte-identical,
//     because it may be documentation rather than a live reference. The marker
//     form's old exemption was falsified by measurement: a reply documenting
//     the syntax had its own examples extracted as real attachments;
//   * a marker's payload is BOUNDED (#731) — one line, no nested opener — so a
//     bare token in prose cannot pair with the next `>>` anywhere later and
//     delete the text between them.
//
// One rule genuinely differs, and it is the family's declared non-goal: there
// is NO remote arm. A remote video would need a fetch step, a size policy and a
// container probe this plane does not have, so a remote target is left in the
// text as written — deleting a link nobody replaces is the #286 loss.

/// A resolved local video together with the markdown title that captioned it.
///
/// Path and caption travel as ONE value for the reason [`LocalImage`] states:
/// the title belongs to the video written above it, and parallel vectors would
/// desync the first time a candidate is dropped from one and not the other.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalVideo {
    /// Absolute path to the video on disk.
    pub path: PathBuf,
    /// The markdown title — `![alt](target "title")` — to ship as the media
    /// caption. `None` when the reference carried no title, and always `None`
    /// for the marker form, which has no title syntax.
    pub caption: Option<String>,
}

/// Result of scanning a reply for video references.
///
/// There is no `remote` field, unlike [`LocalImageScan`]: this plane has no
/// fetch step, so a remote video reference is left in the text rather than
/// recorded as awaited (the non-goal above).
#[derive(Debug, Clone, Default)]
pub struct LocalVideoScan {
    /// Reply text with every live local video reference removed. Remote targets
    /// and markdown references inside code spans are left untouched.
    pub text: String,
    /// Resolved and validated local videos, in order of appearance.
    pub attachments: Vec<LocalVideo>,
    /// Rejected local candidates, in order of appearance.
    pub failures: Vec<LocalImageFailure>,
}

/// One resolved video reference and the media id assigned to it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedVideoRef {
    /// The id the rewritten reference points at: `tg://video?id=<id>`.
    pub id: String,
    /// The validated video, path and caption bound in one value as everywhere
    /// else in this module.
    pub video: LocalVideo,
}

impl MediaSource for ResolvedVideoRef {
    fn media_id(&self) -> &str {
        &self.id
    }
    fn media_path(&self) -> &Path {
        &self.video.path
    }
}

/// A text prepared for the rich media plane's video half (#465).
///
/// The same two-buffer contract as [`LocalImageRewrite`], and for the same
/// reason: one walk decides each reference once, so `rich` and `stripped`
/// cannot disagree about which references were videos.
#[derive(Debug, Clone, Default)]
pub struct LocalVideoRewrite {
    /// Input with every resolvable local reference replaced IN PLACE by
    /// `![<alt>](tg://video?id=<prefix><n>)`. Refs inside code spans, remote
    /// targets and existing Telegram media refs are left byte-identical. The
    /// id prefix is passed by the caller (`vid` at the delivery site) so the
    /// video namespace cannot collide with the image one inside a single
    /// message's `media` array, where entries are matched to references BY ID.
    pub rich: String,
    /// Input with every resolvable local reference removed — the shape the
    /// strip path produces, for the fold path and for the HTML fallback, which
    /// has no media array and would otherwise ship a `tg://` reference as dead
    /// visible markdown.
    pub stripped: String,
    /// Resolved videos in order of appearance, with the id each got.
    pub entries: Vec<ResolvedVideoRef>,
    /// Rejected candidates, in order of appearance.
    pub failures: Vec<LocalImageFailure>,
}

/// How many leading bytes [`is_supported_video_head`] needs to classify a
/// container: enough to walk the box-aligned `ftyp` marker plus its major brand.
const VIDEO_HEAD_BYTES: usize = 64;

/// ISO base-media brands that carry AUDIO ONLY, so a file whose `ftyp` box
/// declares one of them is not a video and must not be claimed by the video
/// family (ADR §3.1: the bytes decide the family, and an `.m4a` is a document).
const AUDIO_ONLY_BRANDS: [&[u8; 4]; 3] = [b"M4A ", b"M4B ", b"M4P "];

/// Whether these leading bytes open a video container — a POSITIVE test.
///
/// The positive direction is the whole point. The previous test here asked "are
/// these bytes a supported image?" and answered the video family's claim from
/// the NEGATIVE, so every non-image file — a PDF, a `.md`, a zip — was claimed
/// by the video family and offered to Telegram as a `tg://video` entry, which is
/// a hard 400 for that media type (the video-side twin of #800). A family's
/// claim must rest on its own evidence, not on another family's refusal.
///
/// The container set is ADR §3.2's: MPEG-4 / QuickTime / 3GP (any `ftyp` brand
/// that is not audio-only), Matroska and WebM (EBML), AVI (RIFF), and FLV.
/// Playability is a SEPARATE question, asked later by `sniff_video_format` at
/// the send site — a container Telegram will not preview still belongs to the
/// video family here, because the family decides ownership, not the send arm.
fn is_supported_video_head(head: &[u8]) -> bool {
    // ISO base media: a box header (big-endian length, then type), the first of
    // which is `ftyp`. Some writers emit a leading `free`/`wide`/`skip` box
    // before it, so the walk steps over those and refuses on any other type —
    // searching for the bare bytes `ftyp` anywhere in the head would let a PDF
    // or a text file whose first 64 bytes happen to contain them claim the
    // video family, which is the same class of mistake as the negative test
    // this replaced.
    let mut off = 0usize;
    while off + 8 <= head.len() {
        let size =
            u32::from_be_bytes([head[off], head[off + 1], head[off + 2], head[off + 3]]) as usize;
        let box_type = &head[off + 4..off + 8];
        if box_type == b"ftyp" {
            return match head.get(off + 8..off + 12) {
                Some(brand) => !AUDIO_ONLY_BRANDS.iter().any(|b| b.as_slice() == brand),
                // A type box too short to carry a brand is not one we can claim.
                None => false,
            };
        }
        if box_type == b"free" || box_type == b"wide" || box_type == b"skip" {
            if size < 8 {
                return false;
            }
            off += size;
        } else {
            return false;
        }
    }
    // EBML — Matroska (`.mkv`) and WebM share the same magic.
    if head.starts_with(b"\x1a\x45\xdf\xa3") {
        return true;
    }
    // RIFF-AVI. A RIFF-WEBP is an IMAGE and is excluded by the fourcc.
    if head.len() >= 12 && head.starts_with(b"RIFF") && &head[8..12] == b"AVI " {
        return true;
    }
    // FLV.
    head.starts_with(b"FLV")
}

/// The markdown form's ownership test: ours only when the target resolves to a
/// file whose leading bytes open a video CONTAINER.
///
/// A markdown reference is read by every family, so exactly one must claim each
/// reference or one file is judged twice and delivered in the wrong plane. The
/// partition is by CONTENT, not by extension — an extension is a claim the bytes
/// may not honour — and each family answers it POSITIVELY: the video family
/// claims video bytes, the image family claims image bytes, and the document
/// family claims whatever neither took (ADR §3.1).
///
/// The unreadable/absent case answers `false` on purpose: a missing target must
/// stay out of this family, because a marker is the only form that is ours
/// whatever the bytes say (see [`record_video_candidate`]), and a markdown
/// reference with no readable bytes has no evidence for any family to claim it.
fn markdown_target_is_video(path: &Path) -> bool {
    match std::fs::File::open(path) {
        Ok(mut file) => {
            let mut head = [0u8; VIDEO_HEAD_BYTES];
            let read = std::io::Read::read(&mut file, &mut head).unwrap_or(0);
            is_supported_video_head(&head[..read])
        }
        Err(_) => false,
    }
}

/// Validate a resolved local video candidate: it must exist, be a regular file,
/// hold at least one byte, and be openable.
///
/// There is deliberately NO container gate here, where [`validate_local_image`]
/// has a format gate. A video's container decides WHICH send arm it takes — a
/// playable MPEG4 inside the ceiling goes as `sendVideo` and anything else as a
/// document (`telegram_video_media_kind`, D3) — never whether it can be
/// delivered at all. Rejecting an unplayable container here would delete a
/// referenced file from the reply and deliver nothing, which is the #286 loss;
/// the container is probed at the send site, where the arm is chosen.
pub fn validate_local_video(path: &Path) -> Result<(), LocalImageFailureReason> {
    let meta = match std::fs::metadata(path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Err(LocalImageFailureReason::NotFound);
        }
        Err(_) => return Err(LocalImageFailureReason::Unreadable),
    };
    if !meta.is_file() {
        return Err(LocalImageFailureReason::NotAFile);
    }
    if meta.len() == 0 {
        return Err(LocalImageFailureReason::Empty);
    }
    std::fs::File::open(path).map_err(|_| LocalImageFailureReason::Unreadable)?;
    Ok(())
}

/// File one parsed video reference into the scan accumulators. Returns `true`
/// when the reference was consumed and must leave the reply text.
///
/// `is_marker` carries the family's ownership split. A marker (`<<VID:…>>`) is
/// video machine syntax that no other reader parses, so it is always ours: it
/// leaves the text whether it resolves or not, and an unresolvable one is
/// reported rather than shipped as a bare directive. A markdown reference is
/// contested with the image family, so it is ours only when
/// [`markdown_target_is_video`] says so — otherwise it stays verbatim for that
/// family, or as the prose it may simply be.
fn record_video_candidate(
    raw: String,
    caption: Option<String>,
    base_dir: Option<&Path>,
    is_marker: bool,
    scan: &mut LocalVideoScan,
) -> bool {
    match classify_image_target(&raw, base_dir) {
        ImageTarget::Local(path) => {
            if !is_marker && !markdown_target_is_video(&path) {
                return false;
            }
            match validate_local_video(&path) {
                Ok(()) => scan.attachments.push(LocalVideo { path, caption }),
                Err(reason) => scan.failures.push(LocalImageFailure {
                    raw,
                    resolved: Some(path),
                    reason,
                }),
            }
            true
        }
        // No remote arm (#465 non-goal): leaving the target in the text keeps
        // the link the user would otherwise lose to a deletion nobody replaces.
        // A `tg://`/`attach://` ref is resolved by Telegram against the rich
        // request's media array (#334), never against the filesystem.
        ImageTarget::Remote(_) | ImageTarget::MediaRef(_) => false,
        ImageTarget::Unresolved => {
            // Markers only: a markdown reference with no base directory to
            // resolve against stays verbatim, because it may be prose.
            if is_marker {
                scan.failures.push(LocalImageFailure {
                    raw,
                    resolved: None,
                    reason: LocalImageFailureReason::NotFound,
                });
            }
            is_marker
        }
    }
}

/// Scan a reply for local video references and hand back the text without them,
/// the validated videos, and the rejected candidates.
///
/// Unlike the image family there is no strip-only twin: video has no remote
/// arm, so a scan that collects attachments and a scan that only sanitises text
/// are one operation. A strip-only call site uses `.text` and ignores
/// `attachments` — the delivery path re-runs extraction on the final reply,
/// exactly as [`strip_image_references`]'s own doc states.
///
/// `base_dir` is the session working directory. A relative target resolves
/// against it; with no base directory a relative markdown target stays verbatim
/// while `~`-prefixed, absolute and marked targets still resolve (#286).
pub fn extract_local_videos(text: &str, base_dir: Option<&Path>) -> LocalVideoScan {
    let regions = code_regions(text);
    let mut scan = LocalVideoScan {
        text: String::with_capacity(text.len()),
        ..LocalVideoScan::default()
    };
    let mut i = 0;

    while i < text.len() {
        if !regions[i]
            && text[i..].starts_with(VID_PREFIX)
            && let Some((end, raw)) = parse_marker_at(text, i, VID_PREFIX)
        {
            // An empty marker is dropped without a failure, matching the image
            // scanner: there is no path to report and nothing to deliver.
            if raw.is_empty() || record_video_candidate(raw, None, base_dir, true, &mut scan) {
                i = end;
                continue;
            }
        }
        // ADR §2 rule 6: both markdown forms. `markdown_target_is_video` still
        // decides ownership by BYTES, so a link to a `.pdf` declines here and
        // reaches the document family — the form never routes the file.
        if !regions[i]
            && let Some(bracket_len) = markdown_ref_bracket_len(text, i)
            && let Some((end, _label, raw, caption)) =
                parse_markdown_ref(text, i, bracket_len, base_dir)
            && record_video_candidate(raw, caption, base_dir, false, &mut scan)
        {
            i = end;
            continue;
        }
        let ch = text[i..].chars().next().expect("i lies on a char boundary");
        scan.text.push(ch);
        i += ch.len_utf8();
    }

    scan.text = scan.text.trim().to_string();
    scan
}

/// Walk state for [`rewrite_local_videos`], the video twin of [`Rewriter`],
/// holding the per-reference policy so the walk stays a single readable loop.
struct VideoRewriter<'a> {
    base_dir: Option<&'a Path>,
    id_prefix: &'a str,
    already_delivered: &'a [PathBuf],
    out: LocalVideoRewrite,
}

impl VideoRewriter<'_> {
    /// File one parsed reference. Returns `true` when it was consumed and must
    /// leave BOTH text buffers — the same split [`record_video_candidate`]
    /// draws for the scan, so a reference verbatim in one is verbatim in all.
    fn file(&mut self, raw: &str, alt: &str, caption: Option<String>, is_marker: bool) -> bool {
        let ImageTarget::Local(path) = classify_image_target(raw, self.base_dir) else {
            // Remote target (no fetch arm), Telegram media ref (resolved
            // server-side, #334) or an unresolvable relative target: all three
            // stay in the text as written.
            return false;
        };
        if !is_marker && !markdown_target_is_video(&path) {
            return false;
        }
        match validate_local_video(&path) {
            Ok(()) => {
                // Comparison is on the RESOLVED ABSOLUTE path, which is what
                // `classify_image_target` returns, so two spellings of one file
                // (`~/clip.mp4` and `/root/clip.mp4`) dedup correctly.
                if self.already_delivered.contains(&path) {
                    // The video is already in the chat. Consume the reference,
                    // record nothing, report no failure: a delivered video is
                    // not a lost one, and a second bubble for a video the
                    // reader has would be noise.
                    return true;
                }
                let id = format!("{}{}", self.id_prefix, self.out.entries.len());
                let alt = if alt.trim().is_empty() { "video" } else { alt };
                let title = rich_title(caption.as_deref());
                self.out
                    .rich
                    .push_str(&format!("![{alt}](tg://video?id={id}{title})"));
                self.out.entries.push(ResolvedVideoRef {
                    id,
                    video: LocalVideo { path, caption },
                });
            }
            Err(reason) => self.out.failures.push(LocalImageFailure {
                raw: raw.to_string(),
                resolved: Some(path),
                reason,
            }),
        }
        true
    }
}

/// Rewrite a reply for the rich media plane's video half (#465).
///
/// The sibling of [`rewrite_local_images`]: same walk, same `code_regions`
/// guard on the markdown form, same classification, so a reference is judged by
/// exactly one rule set no matter which family asks. What differs is the
/// NAMESPACE — a resolved video becomes `![alt](tg://video?id=<prefix><n>)`
/// rather than a `tg://photo?id=…` reference — because the rich request's media
/// entry carries its own type and a video reference must point at a video
/// entry. Reference and entry come out of ONE pass for the reason the orphan
/// shield makes load-bearing: `neutralize_orphan_photo_refs` defuses a
/// `tg://video?id=` whose id is absent from `media`, so a ref built by a
/// different pass than its entry would degrade the video to a dead reference
/// silently.
///
/// `already_delivered` is a snapshot of the paths this turn has already put in
/// the chat. It is a plain slice rather than turn state so this module stays
/// channel-agnostic.
pub fn rewrite_local_videos(
    text: &str,
    base_dir: Option<&Path>,
    id_prefix: &str,
    already_delivered: &[PathBuf],
) -> LocalVideoRewrite {
    let regions = code_regions(text);
    let mut rw = VideoRewriter {
        base_dir,
        id_prefix,
        already_delivered,
        out: LocalVideoRewrite {
            rich: String::with_capacity(text.len()),
            stripped: String::with_capacity(text.len()),
            entries: Vec::new(),
            failures: Vec::new(),
        },
    };
    let mut i = 0;

    while i < text.len() {
        // Advances only on a consumption: an empty marker is dropped without a
        // failure (the scan's policy above), and a reference `file` declines
        // stays verbatim in both buffers.
        if !regions[i]
            && text[i..].starts_with(VID_PREFIX)
            && let Some((end, raw)) = parse_marker_at(text, i, VID_PREFIX)
            && (raw.is_empty() || rw.file(&raw, "", None, true))
        {
            i = end;
            continue;
        }
        // ADR §2 rule 6: both markdown forms, matching the image rewriter.
        if !regions[i]
            && let Some(bracket_len) = markdown_ref_bracket_len(text, i)
            && let Some((end, label, raw, caption)) =
                parse_markdown_ref(text, i, bracket_len, base_dir)
            && rw.file(&raw, &label, caption, false)
        {
            i = end;
            continue;
        }
        // Not consumed: fall through and copy the reference verbatim, one
        // char at a time, exactly as the image rewriter does.
        let ch = text[i..].chars().next().expect("i lies on a char boundary");
        rw.out.rich.push(ch);
        rw.out.stripped.push(ch);
        i += ch.len_utf8();
    }

    rw.out.rich = rw.out.rich.trim().to_string();
    rw.out.stripped = rw.out.stripped.trim().to_string();
    rw.out
}

// ── Local file extraction (#1916) ─────────────────────────────────────────
//
// The file family is the image family's non-media sibling. A reply carries a
// markdown LINK to a file on disk (`[Q3 report](/root/reports/q3.pdf)`), and the
// reader is a channel user with no filesystem access — so the link is not a
// deliverable, the FILE is. Before #1916 a plain `[label](path)` link was parsed
// by the rich renderer as an inert link entity whose URL was the raw path:
// Telegram has no scheme to resolve, so the file never arrived and the link was
// dead.
//
// Two rules are INHERITED from the image scanner rather than re-decided:
//   * the MARKDOWN form is guarded by `code_regions` — a link inside a fenced or
//     backticked span stays byte-identical, because it may be documentation;
//   * a relative target with no base directory to resolve against stays
//     verbatim, because it may be ordinary prose that merely looks like a link.
//
// One rule genuinely differs, and it is the family's declared policy: a REJECTED
// candidate is left in the text byte-identical (never stripped), because a link
// carries its own label and a silent strip would delete the reader's only clue
// about what was referenced. The failure it records is what drives the
// self-healing nudge instead.
//
// #1918: a DELIVERED link is replaced by a visible `📎 <label>` marker
// rather than deleted. The prose keeps the file's NAME and, crucially, the
// POSITION it was referenced at, so the reader is told a document was lifted
// out here. The marker carries no URL, which is what makes it correct in EVERY
// chat kind: a real `t.me` message link exists only for groups and channels, so
// a DM has no form to offer and a URL-shaped placeholder would be dead there.

/// A resolved local file together with the markdown link label that named it.
///
/// Path and caption live in ONE value for the reason [`LocalImage`] states: the
/// label belongs to the link written around it, and two parallel vectors would
/// let them desync the first time a candidate is dropped from one and not the
/// other.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalFile {
    /// Absolute path to the file on disk.
    pub path: PathBuf,
    /// The caption the delivered DOCUMENT BUBBLE must carry — the authored
    /// markdown link text `[label](target)` (#1345).
    ///
    /// `None` in exactly two cases, both of them deliberate: the label was
    /// empty, or the reference was written in the `📎 <label>` MARKER shape
    /// (#2001) — the model printed the name above the bubble itself, so #780's
    /// rule (a caption would print the same string twice, one line apart)
    /// still holds. Where the reference is an authored link the caption is the
    /// only human-readable name the hand-over has, and dropping it strands it
    /// in a link whose target no chat client can open.
    pub caption: Option<String>,
    /// Byte range in [`LocalFileScan::text`] occupied by this file's visible
    /// `📎 <label>` marker (#1918). The scanner records it as it emits the
    /// marker, so a later pass rewrites exactly that span: a label that also
    /// occurs elsewhere in the reply can never be mis-targeted. `None` for a
    /// value that did not come from a scan — the sentinel is unrepresentable
    /// rather than a `(0, 0)` a reader must remember to test for (#1918 review
    /// f7).
    pub marker_span: Option<std::ops::Range<usize>>,
}

/// Result of scanning a reply for links to local files.
#[derive(Debug, Clone, Default)]
pub struct LocalFileScan {
    /// Reply text with every DELIVERED local-file link replaced by a visible
    /// `📎 <label>` marker (#1918). A remote link, a non-file scheme, a
    /// reference inside a code span and a REJECTED candidate are all left
    /// byte-identical (see the module note above).
    pub text: String,
    /// Resolved and validated local files, in order of appearance.
    pub attachments: Vec<LocalFile>,
    /// Rejected local candidates, in order of appearance.
    pub failures: Vec<LocalImageFailure>,
}

/// What a markdown link target resolves to for the file family, classification
/// and validation in ONE step.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Resolution {
    /// A local file that exists, is a regular non-empty file, is openable and
    /// fits the document size ceiling.
    Local(PathBuf),
    /// A local path that failed validation, with the resolved path and why.
    Rejected {
        path: PathBuf,
        reason: LocalImageFailureReason,
    },
    /// Not a filesystem candidate at all — a remote URL, a Telegram media ref, a
    /// `mailto:`/`tel:`-style scheme, an in-page `#anchor`, or a relative path
    /// with no base directory to resolve it against. Left as written.
    Skip,
}

/// Resolve AND validate one link target for the file family.
///
/// ONE policy for both the scan ([`record_file_candidate`]) and the rewrite
/// ([`FileRewriter::file`]). The two used to spell classify → validate out
/// separately and were kept in step by hand — an invariant documented only in
/// prose, and exactly the kind that silently breaks. `~/…` goes through the
/// shared tilde expander, an absolute path is taken as-is, and a relative path
/// is joined to `base_dir` (the session working directory).
fn resolve_file_target(target: &str, base_dir: Option<&Path>) -> Resolution {
    let trimmed = target.trim();
    // An in-page anchor (`#section`) is not a file.
    if trimmed.is_empty() || trimmed.starts_with('#') {
        return Resolution::Skip;
    }
    // A `file://` URI names a LOCAL file — the spelling a model reaches for when
    // it means "this file on the box". Unwrap it to its path so it takes the same
    // validate path a bare path does, instead of falling to the generic scheme
    // guard below, which would skip it SILENTLY: no attachment, no marker, no
    // failure notice (#1968).
    if let Some(path) = local_file_path_from_uri(trimmed) {
        return validate_local_path(path);
    }
    // A link Telegram resolves itself, or one it resolves against the rich
    // request's media array (#334), is never ours; neither is any other URI
    // scheme (`mailto:`, `ftp:`, `tel:`), which must not be joined to the cwd
    // and reported as a missing file.
    if is_remote_url(trimmed) || is_telegram_media_ref(trimmed) || has_url_scheme(trimmed) {
        return Resolution::Skip;
    }
    let expanded = crate::brain::tools::error::expand_tilde(trimmed);
    let path = if expanded.is_absolute() {
        expanded
    } else {
        match base_dir {
            Some(dir) => join_relative_target(&expanded, dir),
            // A relative target with no base directory may be ordinary prose
            // that merely looks like a link: leave it as written.
            None => return Resolution::Skip,
        }
    };
    validate_local_path(path)
}

/// Join a relative reference onto `dir`, recovering the two shapes where the
/// plain join duplicates a run of path components and so names a file that does
/// not exist (#863).
///
/// A model writes the tail of a path it was shown — `profiles/ops/projects/…` —
/// while `dir` already ENDS in that run, so `dir.join(…)` yields
/// `…/profiles/ops/profiles/ops/projects/…`. The file exists exactly once; the
/// doubled path exists nowhere, and the reply loses its attachment to a
/// "file not found" notice.
///
/// Two recoverable shapes, and each candidate is accepted ONLY when it names a
/// real file. That acceptance test is what keeps ordinary prose from being
/// rescued into some unrelated file — the failure mode of a repair that matches
/// on shape alone.
///
/// The plain join is returned when nothing is recovered, so a genuine miss keeps
/// naming the path the author wrote: #793 depends on a missing path still
/// reaching the resolver as a candidate, because the regen nudge can only fire
/// on a rejection.
///
/// ONE policy for both the file family ([`resolve_file_target`]) and the image
/// family ([`classify_image_target`]): the two used to spell the join out
/// separately, which is exactly the invariant that drifts. Resolving them the
/// same way also means the in-loop preflight nudge and delivery agree about
/// where a reference points.
fn join_relative_target(expanded: &Path, dir: &Path) -> PathBuf {
    let plain = dir.join(expanded);
    if plain.is_file() {
        return plain;
    }
    // A single-component reference names no deeper path, so there is nothing to
    // strip and no duplicate to collapse. This is also the prose guard: a bare
    // word that merely looks like a link stays exactly as written.
    let reference = components_of(expanded);
    let base = components_of(dir);
    if reference.len() < 2 || base.is_empty() {
        return plain;
    }
    // (1) A leading run of the reference that repeats the TAIL of `dir` — the
    // doubled-base shape this issue was filed for. Longest run first: stripping
    // the longest match is the least lossy reading of what the author meant.
    let longest = reference.len().saturating_sub(1).min(base.len());
    for run in (1..=longest).rev() {
        if base[base.len() - run..] != reference[..run] {
            continue;
        }
        let candidate = dir.join(reference[run..].iter().collect::<PathBuf>());
        if candidate.is_file() {
            return candidate;
        }
    }
    // (2) One duplicated run INSIDE the reference (`files/files/x.md`), which
    // arises when the author repeats a segment rather than echoing the base.
    for run in (1..=reference.len() / 2).rev() {
        for at in 0..=reference.len() - 2 * run {
            if reference[at..at + run] != reference[at + run..at + 2 * run] {
                continue;
            }
            let mut parts: Vec<std::ffi::OsString> = Vec::with_capacity(reference.len() - run);
            parts.extend_from_slice(&reference[..at + run]);
            parts.extend_from_slice(&reference[at + 2 * run..]);
            let candidate = dir.join(parts.into_iter().collect::<PathBuf>());
            if candidate.is_file() {
                return candidate;
            }
        }
    }
    plain
}

/// The path components of `path`, owned so two paths can be compared without
/// tying their borrows together.
fn components_of(path: &Path) -> Vec<std::ffi::OsString> {
    path.components()
        .map(|c| c.as_os_str().to_owned())
        .collect()
}

/// Validate an already-resolved local path into a [`Resolution`]. Shared by the
/// bare-path arm and the `file://` arm of [`resolve_file_target`] so the two
/// cannot drift apart.
fn validate_local_path(path: PathBuf) -> Resolution {
    match validate_local_file(&path) {
        Ok(()) => Resolution::Local(path),
        Err(reason) => Resolution::Rejected { path, reason },
    }
}

/// True when `raw` begins with a URI scheme (`mailto:`, `ftp:`, `tel:`, …).
/// `http(s)://`, `data:` and `tg://`/`attach://` are covered by the caller's
/// earlier checks; this catches every OTHER scheme so a `mailto:` link is left as
/// written rather than joined to the session cwd and reported as missing.
fn has_url_scheme(raw: &str) -> bool {
    let mut chars = raw.chars();
    match chars.next() {
        Some(first) if first.is_ascii_alphabetic() => {}
        _ => return false,
    }
    for ch in chars {
        if ch == ':' {
            return true;
        }
        if !(ch.is_ascii_alphanumeric() || ch == '+' || ch == '-' || ch == '.') {
            return false;
        }
    }
    false
}

/// Decode a `file://` URI into the local path it names, so a model that spells a
/// local file the URI way (`file:///root/x.md`) reaches the same resolver as a
/// bare path.
///
/// `file:` is an explicitly LOCAL scheme, but [`has_url_scheme`] treats it like
/// `mailto:`/`ftp:` and the file family's guard would skip it — silently, with no
/// attachment and no failure notice (the #1968 report: a model wrote
/// `[label](file:///root/…)` and the file never shipped). Telegram's
/// `sendDocument` has no URI form, so the spelling is unwrapped BEFORE the scheme
/// guard, never after it.
///
/// `url::Url` does the whole job — it is already a dependency, it enforces the
/// scheme, drops the authority (`file://localhost/…` and `file:///…` name the
/// same path) and percent-decodes `%20`. `None` for anything that is not a
/// `file:` URI, including a host that is neither empty nor `localhost`
/// (`file://server/share` is a UNC path this resolver cannot reach) and a
/// malformed escape.
pub(crate) fn local_file_path_from_uri(raw: &str) -> Option<PathBuf> {
    let url = url::Url::parse(raw).ok()?;
    if url.scheme() != "file" {
        return None;
    }
    if !matches!(url.host(), None | Some(url::Host::Domain("localhost"))) {
        return None;
    }
    url.to_file_path().ok()
}

/// Is this markdown/HTML link TARGET a path on this machine (#1345)?
///
/// The only question a reader can never act on: Telegram has no file system, so
/// an `<a href="/tmp/x.html">` is a link that opens nothing — it points at a
/// path that exists on the HOST and nowhere else. Measured 2026-12-31: a
/// hand-over document shipped as
/// `**[Открыть сводку](/tmp/annotate/svodka-problem-31-12.html)**` in `msg=40695`
/// and the anchor text never reached the bubble that carried the bytes.
///
/// Deliberately narrow: only things that can ONLY be local — a `file:` URI and
/// an absolute or `~`-rooted path. A relative target is ordinary prose far more
/// often than it is a path, and a remote URL is Telegram's to resolve.
pub(crate) fn is_local_path_target(target: &str) -> bool {
    let target = target.trim();
    if target.is_empty() {
        return false;
    }
    if local_file_path_from_uri(target).is_some() {
        return true;
    }
    // Any `file:` URI is local even where [`local_file_path_from_uri`] declines
    // it (a UNC host this resolver cannot reach) — the READER still cannot open
    // it, which is the only thing this predicate answers.
    if target.to_ascii_lowercase().starts_with("file:") {
        return true;
    }
    target.starts_with('/') || target == "~" || target.starts_with("~/")
}

/// Neutralise every markdown reference in `text` whose target is a local path,
/// leaving the label behind as plain words (#1345).
///
/// The last guard before a body reaches a chat client: a reference the file
/// walk never claimed — because it was malformed, already delivered, or simply
/// written where no walk ran — must not reach the reader as a link to
/// `/tmp/…`. The label is the words the author chose, passed through
/// [`file_marker_text`] so a dotted name (`report.html`) does not become a fake
/// domain link either (#1938).
///
/// Code spans are skipped: a path inside backticks is data the author is
/// showing, not a claim about a file.
pub(crate) fn neutralize_local_path_links(text: &str) -> String {
    let regions = code_regions(text);
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    while i < text.len() {
        if !regions[i]
            && let Some(bracket_len) = markdown_ref_bracket_len(text, i)
            && let Some((end, label, target, _title)) =
                parse_markdown_ref(text, i, bracket_len, None)
            && is_local_path_target(&target)
        {
            out.push_str(&file_marker_text(&label, &target));
            i = end;
            continue;
        }
        let ch = text[i..].chars().next().expect("i lies on a char boundary");
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

/// Telegram's `sendPhoto` ceiling in bytes (Bot API).
///
/// This is the wall the TOOL plane already respects: `telegram_media_kind`
/// (`channels::telegram::send`) splits on this same value and picks
/// `sendDocument` above it. It is DEFINED here because `utils::image` compiles
/// without the `telegram` feature and the rich rewriter needs the number;
/// `send.rs` re-exports it, so both planes split on one value rather than two
/// that can drift.
///
/// The rich rewriter did not respect it until #823 L16: it offered a 12 MiB PNG
/// as a photo, Telegram answered `400: file of size 12598410 bytes is too big
/// for a photo; the maximum size is 10485760 bytes`, the entry was sacrificed,
/// and the reader got a dead `!` + link (measured 2026-11-14).
pub const TELEGRAM_PHOTO_MAX_BYTES: u64 = 10 * 1024 * 1024;

/// Telegram's `sendDocument` ceiling. Documents carry far more than a photo's
/// 10 MiB (`TELEGRAM_PHOTO_MAX_BYTES`), so the file family gets its own wall: a
/// larger file is reported as a failure rather than handed to an API that will
/// reject it.
pub const TELEGRAM_DOCUMENT_MAX_BYTES: u64 = 50 * 1024 * 1024;

/// Validate a resolved local-file candidate: it must exist, be a regular file,
/// hold at least one byte, be openable, and fit the document size ceiling.
///
/// There is deliberately NO format gate here, where [`validate_local_image`] has
/// one: any bytes can ship as a document, and rejecting an unrecognised format
/// would delete a referenced file from the reply and deliver nothing — the #286
/// loss this family exists to avoid.
pub fn validate_local_file(path: &Path) -> Result<(), LocalImageFailureReason> {
    let meta = match std::fs::metadata(path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Err(LocalImageFailureReason::NotFound);
        }
        Err(_) => return Err(LocalImageFailureReason::Unreadable),
    };
    if !meta.is_file() {
        return Err(LocalImageFailureReason::NotAFile);
    }
    if meta.len() == 0 {
        return Err(LocalImageFailureReason::Empty);
    }
    if meta.len() > TELEGRAM_DOCUMENT_MAX_BYTES {
        return Err(LocalImageFailureReason::TooLarge);
    }
    std::fs::File::open(path).map_err(|_| LocalImageFailureReason::Unreadable)?;
    Ok(())
}

/// Whether the bytes at `path` belong to a family that walks BEFORE the file
/// family: a picture the image family sends, or a clip the video family sends.
///
/// The walk order is `VID → IMG → FILE` (ADR §3.1), so by the time a file
/// reference is considered, the two richer families have already had their
/// turn. A reference whose bytes are a picture or a clip is therefore either
/// already claimed (the text no longer carries it) or was left standing because
/// that family is not on this path — and in the second case the file family
/// must still decline it. Claiming it would hand the reader a `📎` marker where
/// a render was possible, which is the #286 loss in the opposite direction.
///
/// This is a BYTES test, never an extension test: `shot.png` holding MP4 bytes
/// is a clip, and `render.mp4` holding PNG bytes is a picture. The name is the
/// author's, the bytes are Telegram's.
///
/// A PICTURE IS ONLY AN EARLIER FAMILY'S WHILE IT FITS A PHOTO (#823 L16). Above
/// `TELEGRAM_PHOTO_MAX_BYTES` the image family declines the reference on
/// purpose, so owning it here would leave it answered by nobody: the image
/// family says "not mine", this says "already taken", and the reader gets a dead
/// reference. Claiming it ships it as a document instead.
fn bytes_owned_by_an_earlier_family(path: &Path) -> bool {
    let mut head = [0u8; VIDEO_HEAD_BYTES];
    let read = std::fs::File::open(path)
        .and_then(|mut file| std::io::Read::read(&mut file, &mut head))
        .unwrap_or(0);
    let head = &head[..read];
    if is_supported_video_head(head) {
        return true;
    }
    let fits_a_photo = std::fs::metadata(path)
        .map(|meta| meta.len() <= TELEGRAM_PHOTO_MAX_BYTES)
        .unwrap_or(false);
    is_supported_image(head) && fits_a_photo
}

/// File one parsed link into the scan accumulators. Returns `true` when the
/// reference was consumed and must leave the reply text — which happens ONLY for
/// a resolved, validated file. A rejected candidate or a non-file target returns
/// `false`, so the link is copied through byte-identical: a remote link Telegram
/// resolves itself, and a missing one is a nudge, never a silent strip.
fn record_file_candidate(
    raw: &str,
    label: &str,
    target: &str,
    base_dir: Option<&Path>,
    scan: &mut LocalFileScan,
) -> bool {
    match resolve_file_target(target, base_dir) {
        Resolution::Local(path) => {
            // A picture or a clip is an earlier family's to deliver, even when
            // this walk reaches it first (ADR §3.1). Declining is silent: this
            // is not a failure, it is a reference that belongs elsewhere.
            if bytes_owned_by_an_earlier_family(&path) {
                return false;
            }
            // #1345: the caption the delivered bubble carries. The authored
            // markdown label — and `None` for the `📎 <label>` MARKER shape,
            // where the model printed the marker itself and the name already
            // reads one line above the bubble (#780).
            let caption = bubble_caption(label, marker_prefix_pending(&scan.text));
            scan.attachments.push(LocalFile {
                path,
                caption,
                // The span is set by the caller that emits the marker; a
                // record built here has no position in `scan.text` yet.
                marker_span: None,
            });
            true
        }
        Resolution::Rejected { path, reason } => {
            scan.failures.push(LocalImageFailure {
                raw: raw.to_string(),
                resolved: Some(path),
                reason,
            });
            false
        }
        Resolution::Skip => false,
    }
}

/// Break a chat client's URL autolinker on a marker label (#1938).
///
/// A dotted token such as `1918-fix-state.md` or `config.io` is rendered by the
/// Telegram client as a bare domain link — the marker then wears a fake `t.me`
/// preview and hijacks the reader's tap. A zero-width space inserted after a
/// dot that precedes an alphanumeric is invisible in every plane (the classic
/// HTML renderer, the rich plane's `alt`, and the linked `[label](url)` form
/// `link_file_markers` splices) while it breaks the client's `name.tld` pattern.
///
/// A backslash escape is deliberately NOT used: the classic plane has no escape,
/// so `1918-fix-state\.md` would render with the backslash visible. The dot
/// itself stays visible, so the reader still sees the file's own name.
///
/// `pub(crate)` exists for this crate's tests alone — every production caller
/// lives in this module (`file_marker_text`) — so it is fork-internal API and
/// deliberately NOT part of the upstream port surface (#1918 review f9).
pub(crate) fn disarm_autolink(text: &str) -> String {
    /// U+200B ZERO WIDTH SPACE — no ink in any renderer.
    const ZWSP: char = '\u{200b}';
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len() + 8);
    for (i, &c) in chars.iter().enumerate() {
        out.push(c);
        if c == '.'
            && let Some(&next) = chars.get(i + 1)
            && next.is_ascii_alphanumeric()
        {
            out.push(ZWSP);
        }
    }
    out
}

/// The visible text left where a delivered file link was (#1918).
///
/// The link label is the natural marker — it is the words the author chose — and
/// an empty label falls back to the file's own name so the marker is never
/// blank. Deliberately NOT a URL: a `t.me` message link exists only for groups
/// and channels, so a DM or a basic group has no form to offer, while a marker
/// needs no link form at all.
///
/// The result is passed through [`disarm_autolink`] (#1938) so a dotted name
/// reads as a filename in both planes rather than as a domain link.
///
/// `pub(crate)` exists for this crate's tests alone — its one production caller
/// is [`push_file_marker`] — so it is fork-internal API and deliberately NOT
/// part of the upstream port surface (#1918 review f9).
pub(crate) fn file_marker_text(label: &str, target: &str) -> String {
    let trimmed = label.trim();
    let text = if !trimmed.is_empty() {
        trimmed.to_string()
    } else {
        std::path::Path::new(target)
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "file".to_string())
    };
    disarm_autolink(&text)
}

/// Consume a model-written `📎 ` run immediately before a reference (#2001).
///
/// The `📎 <label>` marker is the HARNESS's to write, and the channel
/// capability line tells the model the reference "is replaced in your reply by
/// a visible marker naming the file (📎 <label>)". A model that matches the
/// output it was told to expect therefore prefixes its own `📎 ` before
/// `[label](path)` — and both emission sites replace only the REFERENCE span,
/// copying that prefix through, so the reader gets the marker twice
/// (`📎 📎 <label>` on the text plane, `📎 [📎 <label>](tg://document?id=…)` on
/// the rich one). Dropping the model's prefix before emitting the harness one
/// makes the emit idempotent on both planes.
///
/// Only trailing whitespace and `📎` tokens are consumed, so ordinary prose
/// ending in a space is untouched, and the loop terminates because every
/// iteration strictly shortens the buffer. Trailing whitespace is dropped with
/// the token, so `text 📎 [x](p)` leaves `text ` — the marker lands exactly
/// where the model's was.
fn consume_marker_prefix(buf: &mut String) {
    loop {
        if !marker_prefix_pending(buf) {
            break;
        }
        // Hoisted so the immutable borrow ends before `truncate` takes `&mut`.
        let cut = buf.trim_end_matches([' ', '\t']).len() - '📎'.len_utf8();
        buf.truncate(cut);
    }
}

/// Whether a model-written `📎 ` run sits at the tail of `buf` (#2001).
///
/// The predicate [`consume_marker_prefix`] loops on, named once so a caller can
/// ask the question BEFORE the prefix is consumed — the question #1345 turns
/// on. A model that prints the `📎 <label>` marker itself is writing the shape
/// #780 established (the label then already reads in the body, one line above
/// the bubble, so the bubble takes no caption); an authored `[label](path)`
/// link is the opposite case, where the bubble's caption is the only place the
/// label can live. Ordinary prose ending in a space fails this, so only an
/// actual `📎` token counts.
fn marker_prefix_pending(buf: &str) -> bool {
    buf.trim_end_matches([' ', '\t']).ends_with('📎')
}

/// The caption the DOCUMENT BUBBLE carries for one resolved file (#1345).
///
/// The authored markdown link text, and `None` in exactly the two cases the
/// reader does not need it: an empty label, and the `📎 <label>` MARKER shape
/// the model wrote itself (#2001) — there the label already reads in the body
/// directly above the bubble, which is #780's duplicate-caption complaint.
/// Where the reference was an authored `[label](path)` link the caption is the
/// only human-readable name the hand-over has: dropping it strands the file
/// behind a link target no chat client can open.
fn bubble_caption(label: &str, marker_shaped: bool) -> Option<String> {
    if marker_shaped {
        return None;
    }
    let trimmed = label.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

/// Append the text-plane marker for a resolved file — `📎 <label>` — and return
/// the byte span it occupies in `out` (#1918). A `📎 ` the model wrote itself is
/// consumed first, so the marker is emitted once whichever side wrote it
/// (#2001). The single home of the marker's shape — and since #820 the marker is
/// what a document gets when the rich plane declines it (no rich path, a failed
/// send, an already-delivered file), not the shape of every document as #801
/// held. #823 removed the last carve-out: a `.md` is a document like any other.
fn push_file_marker(out: &mut String, label: &str, target: &str) -> std::ops::Range<usize> {
    consume_marker_prefix(out);
    let start = out.len();
    out.push_str("📎 ");
    out.push_str(&file_marker_text(label, target));
    start..out.len()
}

/// Scan a reply for markdown links to local files and hand back the text with
/// every DELIVERED link removed, the validated files, and the rejected
/// candidates.
///
/// `base_dir` is the session working directory: a relative target resolves
/// against it. With no base directory a relative link stays verbatim while
/// `~`-prefixed and absolute targets still resolve.
///
/// Marker semantics differ from the image family on purpose. A resolved file
/// leaves the text and becomes an attachment, and the link that named it is
/// replaced by a visible `📎 <label>` marker (#1918) — not deleted. The
/// marker keeps the file's name and the position it was referenced at, and it
/// carries no URL, so it is a valid rich-plane primitive in every chat kind. A
/// REJECTED candidate stays in the text byte-identical AND is reported as a
/// failure, because a link carries its own label and a silent strip would delete
/// the reader's only clue about what was referenced — the failure is what drives
/// the self-healing nudge.
pub fn extract_local_files(text: &str, base_dir: Option<&Path>) -> LocalFileScan {
    let regions = code_regions(text);
    let mut scan = LocalFileScan {
        text: String::with_capacity(text.len()),
        ..LocalFileScan::default()
    };
    let mut i = 0;

    while i < text.len() {
        if !regions[i]
            // Both markdown forms reach the floor, because both name the same
            // bytes: an `![label](path)` the rich plane declined (no rich path,
            // a failed send, the md toggle) must still get a bubble. The old
            // `!`-guard here existed only because the image family owned that
            // form exclusively — under the ADR the form is the harness's, not
            // the author's, so the floor reads both.
            && let Some(bracket_len) = markdown_ref_bracket_len(text, i)
            && let Some((end, label, target, _title)) =
                parse_markdown_ref(text, i, bracket_len, base_dir)
            && record_file_candidate(&text[i..end], &label, &target, base_dir, &mut scan)
        {
            // #1918: the reference becomes a visible marker, not a hole — the
            // label is the marker text, and an empty label falls back to the
            // file's own name so the reader always has something to anchor on.
            // No URL is emitted, so the marker renders in every chat kind.
            // #2001: a `📎 ` the model wrote itself is consumed first, so the
            // marker is not doubled. The emission itself has one home, shared
            // with the rich plane.
            let span = push_file_marker(&mut scan.text, &label, &target);
            // The attachment pushed by `record_file_candidate` is the one this
            // marker belongs to — the scan is single-threaded and in order.
            if let Some(record) = scan.attachments.last_mut() {
                record.marker_span = Some(span);
            }
            i = end;
            continue;
        }
        let ch = text[i..].chars().next().expect("i lies on a char boundary");
        scan.text.push(ch);
        i += ch.len_utf8();
    }

    // `trim()` strips leading whitespace, which shifts every recorded span left
    // by that many bytes. Rebase the spans BEFORE trimming so a `marker_span` is
    // always an index into the FINAL `scan.text`. Only the LEADING run matters:
    // a marker begins with `📎` and ends with a non-whitespace label, so every
    // span lies wholly inside `trim_start()..trim_end()`, and any trailing
    // whitespace sits after the last marker and never moves an index.
    let lead = scan.text.len() - scan.text.trim_start().len();
    if lead > 0 {
        for record in &mut scan.attachments {
            if let Some(span) = &mut record.marker_span {
                span.start -= lead;
                span.end -= lead;
            }
        }
    }
    scan.text = scan.text.trim().to_string();
    scan
}

/// A resolved local file together with the media-array id its rewritten
/// reference points at: `tg://document?id=<id>`.
///
/// The document family's producer record. It exists so the reference rewrite and
/// the media entry are one operation (ADR §3.3, §10 gap 5): the id in the body
/// and the id in the array are the same value from the same call, so they can
/// never disagree — a disagreement is a hard 400 that costs the whole message
/// (`RICH_MESSAGE_DOCUMENT_INVALID`).
///
/// #801 held that no walk should produce one of these, on a measurement that
/// turned out to be an artefact of LINK syntax. Re-measured 2026-10-29 in embed
/// syntax, documents inline (§4.1), so [`LocalFileRewrite::entries`] is a live
/// list again and the detached floor is suppressed per family by
/// `rich_owns_documents`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedFileRef {
    /// The id the rewritten reference points at.
    pub id: String,
    /// The validated file, path and caption bound in one value as everywhere
    /// else in this module.
    pub file: LocalFile,
}

impl MediaSource for ResolvedFileRef {
    fn media_id(&self) -> &str {
        &self.id
    }
    fn media_path(&self) -> &Path {
        &self.file.path
    }
}

/// A text prepared for the rich media plane's file half (#1918 → #820).
///
/// The document twin of [`rewrite_local_images`]. Every resolvable file becomes
/// an EMBED reference `![label](tg://document?id=docN)` in place, with a
/// [`ResolvedFileRef`] recorded so the rich request can carry the bytes — with
/// ONE deliberate exception that falls back to the plain `📎 <label>` marker and
/// records no entry: a file this turn already delivered, which needs no second
/// bubble. (#823 removed the other one: a `.md` was once held out by
/// `inline_markdown_documents`, and markdown is now a document like any other.)
///
/// A marker records no entry, so the rich plane does not claim that file and the
/// detached file floor ships it — the leg that carries the bytes when the rich
/// plane declines, fails or is switched off.
///
/// Rejected candidates are [`extract_local_files`]'s to report, for the same
/// reason a strip buffer would be wrong here: it walks the same references, so a
/// copy of that list would be a second home for one predicate.
#[derive(Debug, Clone, Default)]
pub struct LocalFileRewrite {
    /// Input with every resolvable local-file reference replaced IN PLACE by an
    /// EMBED reference `![alt](tg://document?id=docN)`. Links inside code
    /// spans, remote targets and existing Telegram media refs are left
    /// byte-identical; a file the rich plane declines gets the plain
    /// `📎 <label>` marker instead.
    ///
    /// #1918 wrote the reference in LINK syntax `[📎 <label>](tg://document?…)`
    /// and #801 retired the whole plane, reading that form as "documents never
    /// attach" (ADR §4.1). #820 re-measured with EMBED syntax and the API
    /// answered `PageBlockDocument`, so the plane came back. #827 then measured
    /// the CLIENT and found the two instruments disagree: the API accepts either
    /// form for a document, and only LINK renders — so the emit is link again,
    /// for a measured reason this time (ADR §4.2).
    pub rich: String,
    /// Resolved documents in order of appearance, with the id each got — the
    /// entries the rich plane turns into `attach://` parts. Empty only when
    /// every reference was refused or already delivered.
    pub entries: Vec<ResolvedFileRef>,
}

/// Which markdown reference form starts at `start`, as the `bracket_len`
/// [`parse_markdown_ref`] wants: `2` for an embed (`![alt](target)`), `1` for a
/// link (`[label](target)`), `None` when the byte opens neither.
///
/// One home for the form question, because both the document walk and the
/// floor scan now read both forms and must agree about where a reference begins.
fn markdown_ref_bracket_len(text: &str, start: usize) -> Option<usize> {
    // An ESCAPED opening bracket is literal text, not a reference: `\[alt](p)`
    // is how an author shows the construct, and rewriting it would put a file
    // on the wire that was only ever an example. The escape counts when the
    // backslash run before the bracket is ODD — `\\[x](p)` is a literal
    // backslash followed by a live reference.
    let bytes = text.as_bytes();
    let escaped = |pos: usize| {
        let mut backslashes = 0;
        let mut j = pos;
        while j > 0 && bytes[j - 1] == b'\\' {
            backslashes += 1;
            j -= 1;
        }
        backslashes % 2 == 1
    };
    if escaped(start) {
        return None;
    }
    // `\![alt](p)`: the `!` is escaped, so it renders as a literal `!` and the
    // `[alt](p)` that follows is the tail of the example the author suppressed.
    // Reading it as a standalone link would deliver the very file they escaped
    // — the escape is the author saying "not this one", and it outranks ADR §2
    // rule 6's both-forms rule.
    if start > 0 && bytes[start - 1] == b'!' && escaped(start - 1) {
        return None;
    }
    if text[start..].starts_with("![") {
        Some(2)
    } else if text[start..].starts_with('[') {
        Some(1)
    } else {
        None
    }
}

/// Walk state for [`rewrite_local_files`], holding the per-reference policy so
/// the walk itself stays a single readable loop. Its `file` is the document
/// family's PRODUCER: it emits the `[…](tg://document?id=docN)` reference and
/// pushes the matching entry in one call, so the two can never disagree.
struct FileRewriter<'a> {
    base_dir: Option<&'a Path>,
    already_delivered: &'a [PathBuf],
    rich: String,
    entries: Vec<ResolvedFileRef>,
}

/// The `alt` text of a document's rewritten reference — the label, made safe to
/// sit inside `[…](…)`.
///
/// A `]` closes the alt, `(`/`)` would let the target parse wrong, and a newline
/// ends the reference: any of them turns a working embed into a malformed one,
/// and a malformed reference fails the WHOLE message rather than one attachment
/// (ADR §4.1). An empty label falls back to the file's own name, which is the
/// same fallback the plain marker uses, so the reader always has an anchor.
fn document_alt(label: &str, path: &Path) -> String {
    let raw = if label.trim().is_empty() {
        path.file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| "file".to_string())
    } else {
        label.trim().to_string()
    };
    let cleaned: String = raw
        .chars()
        .map(|ch| match ch {
            ']' | '[' | '(' | ')' | '\\' | '\n' | '\r' => ' ',
            ch => ch,
        })
        .collect();
    let folded = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    if folded.is_empty() {
        "file".to_string()
    } else {
        folded
    }
}

/// The `title` half of a document's rewritten reference when the caption came
/// from the anchor's LABEL rather than from a title the author typed (#1345).
///
/// [`rich_title`] drops any caption holding `)`, `"` or `\`, and it is right to:
/// the title is delimited by quotes inside `![alt](target "title")`, so an
/// unescaped delimiter breaks the reference and a malformed reference fails the
/// WHOLE message rather than one attachment (ADR §4.1). For an AUTHORED title
/// that drop is the established, tested behaviour (see
/// `an_inexpressible_caption_is_dropped_rather_than_mangling_the_reference`).
///
/// Routing a LABEL through it is different: the label is not decoration, it is
/// the only name the reader was ever given for the file, and dropping it
/// silently reinstates #1345's empty caption for every label that happens to
/// carry a paren — `[Сводка (31.12)](/tmp/x.html)`. So the label gets the same
/// treatment [`document_alt`] gives the alt beside it: the dangerous characters
/// fold to spaces, the result is trimmed and folded onto one line, and the
/// guard `rich_title` applies then passes on a caption that still reads. The
/// guard itself is untouched.
fn label_title(caption: &str) -> Option<String> {
    let cleaned: String = caption
        .chars()
        .map(|ch| match ch {
            '"' | '(' | ')' | '\\' | '\n' | '\r' => ' ',
            ch => ch,
        })
        .collect();
    let folded = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    (!folded.is_empty()).then_some(folded)
}

impl FileRewriter<'_> {
    /// File one parsed reference. Returns `true` when the reference was consumed
    /// and must leave the buffer — which happens for a resolved, validated file,
    /// whether it becomes an inline document or the plain marker. A rejected
    /// candidate or a non-file target returns `false`, so the link is copied
    /// through byte-identical: a remote link Telegram resolves itself, and a
    /// missing one is a nudge, never a silent strip. This is
    /// [`record_file_candidate`]'s policy, kept identical so the scan and the
    /// rewrite never disagree about which links were files — and the scan is
    /// what reports the rejection, so returning `false` loses nothing.
    ///
    /// Two shapes come out of here, and the choice between them is the ADR's:
    ///
    /// - **inline** — `![label](tg://document?id=docN)`, in IMAGE syntax, with
    ///   the entry pushed in the SAME call so the reference and its bytes can
    ///   never disagree (ADR §3.3, §10 gap 5). This is the shape for every file,
    ///   whatever its extension — `.md` included (#823: a markdown file is a
    ///   document like any other, and the carve-out that held it out is gone).
    ///
    ///   IMAGE syntax, and that is MEASURED rather than argued (ADR §4.3,
    ///   2026-11-15): one `sendRichMessage` per form, both carrying a real
    ///   `attach://docN` part, so the markdown reference was the only variable.
    ///   The EMBED came back `PageBlockDocument` with `documents:[1]` — 73 B,
    ///   `text/markdown`; the LINK came back a bare `TextUrl` paragraph with
    ///   `documents:[]`, the entry discarded silently. Both answered HTTP 200,
    ///   which is why #827 read the LINK as the working form: it measured
    ///   hand-written `tg://document?id=doc0` references carrying NO entry
    ///   (msg 96084's shape) and attributed a dead reference to the syntax. The
    ///   owner's "the link is not clickable" is that dead reference, not a
    ///   client quirk.
    /// - **the plain `📎 <label>` marker** — for a file this turn already
    ///   delivered. The marker records no entry, so the rich plane does not
    ///   claim it and the detached file floor ships it.
    fn file(&mut self, label: &str, target: &str, caption: Option<String>) -> bool {
        match resolve_file_target(target, self.base_dir) {
            Resolution::Local(path) => {
                // The scan and the rewrite must agree on WHICH references are
                // this family's (see this method's doc), so the bytes-ownership
                // decline lives here too: a picture or a clip is an earlier
                // family's to deliver, and rewriting it to a marker would hand
                // the reader `📎` where a render was possible.
                if bytes_owned_by_an_earlier_family(&path) {
                    return false;
                }
                // Comparison is on the RESOLVED ABSOLUTE path, which is what
                // resolve_file_target returns, so two spellings of one file
                // dedup correctly — the same rule the image family uses.
                if self.already_delivered.contains(&path) {
                    // The document is already in the chat (a promoted
                    // intermediate sent it). Consume the reference, record
                    // nothing: a delivered document is not a lost one.
                    return true;
                }
                // ADR §2 rule 3: every file inlines as a `document`
                // entry, in the SAME message, whatever its extension. The id is
                // namespaced per family (`doc` / `img` / `vid`) because entries
                // are matched to references BY ID inside one message's media
                // array.
                //
                // #801 held the opposite — "no document can ever inline" — on
                // five multipart probes that all used LINK syntax, which
                // attaches nothing for ANY kind, its own photo probe included.
                // Re-measured 2026-10-29 (§4.1): the same entries deliver
                // `PageBlockDocument`, `text/markdown` 37 B and
                // `application/pdf` 200 B, in a DM and in a forum topic. The
                // API was never refusing documents; the markdown form was.
                //
                // #827 REVERSED (ADR §4.3, measured 2026-11-15): the FORM is
                // IMAGE syntax. A direct A/B, one form per message, both with a
                // real `attach://docN` part: the embed bound the entry
                // (`PageBlockDocument`, `documents:[1]`, 73 B) and the link
                // dropped it (`TextUrl`, `documents:[]`) — no error either way,
                // both HTTP 200. #827 had concluded LINK from hand-written
                // `tg://document?id=doc0` references that carried no media entry
                // at all, i.e. it measured a dead reference and blamed the
                // syntax. The owner's "the link is not clickable" is exactly
                // that. `is_valid_image_syntax_ref` now accepts a document
                // embed, so this survives the send-time shield.
                let id = format!("{}{}", DOC_ID_PREFIX, self.entries.len());
                let alt = document_alt(label, &path);
                // #1345: what a DETACHED bubble carries for this file — the
                // authored label, dropped only where the scan drops it too
                // (empty label, or the `📎 <label>` marker shape #2001 keeps
                // #780's no-caption rule for). Read BEFORE
                // `consume_marker_prefix` below erases the evidence.
                let out_caption = bubble_caption(label, marker_prefix_pending(&self.rich));
                // #1345: the INLINE `PageBlockDocument` takes its caption from
                // the SAME value, because the markdown title is the only
                // caption channel this plane has (§3.2) and the label is the
                // only name the reader was ever given. Measured 2026-12-31 on
                // the live thread: `[Открыть сводку](/tmp/x.html)` shipped the
                // document with an empty caption while the anchor words rode
                // the detached bubble's (or the dead link's) text.
                //
                // An authored markdown title still wins when the author wrote
                // one — that is deliberation, not a fallback, and it keeps the
                // image family's drop for a title it cannot express. With no
                // title (or one `rich_title` must drop) the caption is the
                // anchor LABEL, folded first so `rich_title`'s guard cannot
                // silently empty it again — a label like `Сводка (31.12)` would
                // otherwise reinstate the very defect this fixes (see
                // `label_title`).
                let authored = rich_title(caption.as_deref());
                let title = if authored.is_empty() {
                    rich_title(out_caption.as_deref().and_then(label_title).as_deref())
                } else {
                    authored
                };
                // #2001, both planes: a `📎 ` the model wrote itself must not
                // survive beside the emitted reference, exactly as it is
                // consumed before the plain marker. The reader gets one anchor
                // whichever form this file took.
                consume_marker_prefix(&mut self.rich);
                self.rich
                    .push_str(&format!("![{alt}](tg://document?id={id}{title})"));
                self.entries.push(ResolvedFileRef {
                    id,
                    file: LocalFile {
                        path,
                        caption: out_caption,
                        marker_span: None,
                    },
                });
                true
            }
            // A remote link, an in-page anchor or any other URI scheme has
            // nothing to embed here: the rich plane's media array is built from
            // local bytes, and deleting a link nothing downstream will fetch is
            // the #286 loss this call site must not reintroduce. A rejected
            // candidate is the SCAN's to report — it walks the same references,
            // so the rewriter stays silent and returns `false`.
            Resolution::Rejected { .. } | Resolution::Skip => false,
        }
    }
}

/// Scan a reply for markdown references to local files and hand back the rich
/// form with each resolvable reference rewritten in place — an inline document
/// embed where the ADR says inline, the plain `📎 <label>` marker where it does
/// not (ADR §2 rule 6, §5).
///
/// Both markdown forms are read: `[label](path)` and `![label](path)` name the
/// same bytes, so the form the author wrote must not decide the route. That was
/// §10 gap 3 — a `![d](x.pdf)` was claimed by the video family's negative test
/// and shipped as a `tg://video` entry, while `[d](x.pdf)` fell to a marker.
///
/// It obeys the same two rules the scan does: a reference inside a code span
/// stays byte-identical, and a relative target with no base directory stays
/// verbatim because it may be ordinary prose that merely looks like a link. A
/// rejected candidate is left byte-identical — the file family's declared
/// policy, since a link carries its own label and a silent strip would delete
/// the reader's only clue about what was referenced.
///
/// `entries` is the media array's document half: each element's `id` is the one
/// the rewritten reference points at, produced in the same call so the two can
/// never disagree. A marker records no entry, which is exactly how the detached
/// file floor learns it still owns those bytes.
pub fn rewrite_local_files(
    text: &str,
    base_dir: Option<&Path>,
    already_delivered: &[PathBuf],
) -> LocalFileRewrite {
    let regions = code_regions(text);
    let mut rw = FileRewriter {
        base_dir,
        already_delivered,
        rich: String::with_capacity(text.len()),
        entries: Vec::new(),
    };
    let mut i = 0;

    while i < text.len() {
        if !regions[i]
            // BOTH markdown forms are candidates here, because §2 rule 6 makes
            // the harness the author of the form: `[label](path)` and
            // `![label](path)` name the same bytes, so both must reach the same
            // claim. The `!` is not a routing signal — it is the only thing the
            // WIRE reads, which is why every claim is re-emitted as `![…]`.
            //
            // Before this, the file family read only the link form: a document
            // written as `![d](x.pdf)` was claimed by the video family's
            // negative test and shipped as a `tg://video` entry, and a document
            // written as `[d](x.pdf)` shipped as a marker — the same file
            // routed by syntax instead of by bytes (ADR §10 gap 3).
            && let Some(bracket_len) = markdown_ref_bracket_len(text, i)
            && let Some((end, label, target, title)) =
                parse_markdown_ref(text, i, bracket_len, base_dir)
            && rw.file(&label, &target, title)
        {
            i = end;
            continue;
        }
        let ch = text[i..].chars().next().expect("i lies on a char boundary");
        rw.rich.push(ch);
        i += ch.len_utf8();
    }

    LocalFileRewrite {
        rich: rw.rich.trim().to_string(),
        entries: rw.entries,
    }
}

/// The honest user-visible line for files that could not be delivered, used when
/// the self-healing nudge budget is exhausted. `None` when there is nothing to
/// report.
pub fn file_failure_notice(failures: &[LocalImageFailure]) -> Option<String> {
    media_failure_notice(failures, "File", "a file")
}

/// [`file_failure_notice`] appended to a reply body — the empty-body rule of
/// [`append_failure_notice`], applied to the file family.
pub fn append_file_failure_notice(body: &str, failures: &[LocalImageFailure]) -> String {
    append_media_notice(body, file_failure_notice(failures))
}
