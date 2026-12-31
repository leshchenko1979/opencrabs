//! Skill glob gate (issue #150) — the registry-level sibling of
//! `plan_gate`.
//!
//! Cursor-style opt-in enforcement for skills: a `SKILL.md` that declares
//! a `globs:` frontmatter field guards its own topic. When the agent
//! attempts a tool call that references a path matching one of those
//! globs, and the skill body is NOT loaded in the current session
//! context — fresh sessions AND post-compaction (owner decision
//! 2026-09-10) — the call is rejected with a bounded NOTICE
//! (`gate_block_message`), not the body (#405). The notice names the
//! matched path, the skill, its globs and the route to the complete text.
//! The body itself used to ride the rejection verbatim: 23–47 KB per
//! trigger, and it arrived truncated at the harness cap
//! (`DEFAULT_MAX_INLINE_TOOL_BYTES`) anyway. The gate's job is to say a
//! relevant skill EXISTS and how to get it — the body answers a second
//! question the caller has not yet asked. The identical retry succeeds
//! either way: the retry is armed before the rejection returns.
//!
//! **A headless surface fails open (#405).** The remedy above — "read
//! this, then re-issue" — needs an interactive turn. A headless session
//! (cron, CLI one-shot, sub-agent) has none, so the refusal there is
//! terminal: an `ai-antispam` cron job's first `bash` call was refused on
//! a path mention, the script never ran, and the job self-disabled —
//! an outcome indistinguishable from a job that chose not to act. Where
//! no human can undo the damage, the gate does not block.
//!
//! Laws (design v2, decisions 6–9):
//! - **Fail-open:** any gate-internal error (pattern compile failure,
//!   malformed globs, missing skill file, registry error) → `Pass`. The
//!   gate must never dead-end an agent.
//! - **Opt-in:** no `globs` key → the skill is invisible to the gate.
//! - **Exempt recovery tools** must never be gated, or a blocked agent
//!   cannot self-serve (`load_brain_file`, `read_file`, `slash_command`,
//!   `session_search`, `tool_search`, `write_opencrabs_file`).
//! - **Headless fails open:** a session with no live user surface (cron,
//!   CLI one-shot, sub-agent) is never blocked — the remedy needs an
//!   interactive turn, and a headless session has none.
//! - **Cursor match table:** `*` matches one path segment (never `/`),
//!   `**` matches recursively — `require_literal_separator: true`.
//!   Globs match against the normalized ABSOLUTE path; skill authors
//!   use `**/` prefixes (e.g. `**/skills/opencrabs-dev/**`).
//! - **Pattern resolution** ([`compile_pattern`]): `~` expands to home;
//!   a wildcard-led pattern (`**/x`) is unanchored and matched verbatim;
//!   any other relative pattern anchors at the session cwd. A glob is
//!   never blanket-prefixed with `cwd` — that silently disarms every
//!   documented `**/…` form.
//! - **Cheap + deterministic:** fast-exit when disabled / no loaded
//!   skill declares globs / tool is exempt.

use std::path::Path;

use serde_json::Value;
use uuid::Uuid;

use super::seen_skills;
use crate::brain::agent::service::tool_loop::DEFAULT_MAX_INLINE_TOOL_BYTES;

/// Tools the gate never touches — recovery paths a blocked agent must
/// keep available to read the skill body and re-arm itself.
pub(crate) const EXEMPT_TOOLS: &[&str] = &[
    "load_brain_file",
    "read_file",
    "slash_command",
    "session_search",
    "tool_search",
    "write_opencrabs_file",
];

/// Input keys harvested as candidate paths (decision 6). `grep`'s
/// `pattern` is excluded (regex, not a path); the `glob` tool's
/// `pattern` is excluded (a glob pattern string is not a path — finding
/// 24). Bash commands are harvested separately as path-like tokens.
const PATH_KEYS: &[&str] = &["path", "file_path", "filePath"];

/// Tools whose `pattern`-like keys are NOT harvested even when named in
/// [`PATH_KEYS`]-adjacent forms. (Kept explicit for the doc contract.)
const PATTERN_ONLY_TOOLS: &[&str] = &["grep", "glob"];

/// Tools whose payload is a PROGRAM rather than a set of named arguments.
///
/// `run_code` takes `code` (Python source) plus `timeout_secs`, so not one of
/// its input keys can carry a path and [`PATH_KEYS`] harvests nothing from it.
/// Before #1217 that made the gate blind to the only tool whose payload is a
/// program: an entire glob-scoped workflow could run through `run_code` and
/// never trigger the notice (584 calls in 24h on the ops profile — not a
/// dormant route). Harvesting scans the `code` string lexically instead;
/// see [`harvest_program_candidates`].
const PROGRAM_TOOLS: &[&str] = &["run_code"];

/// Keyword arguments INSIDE a program that carry a real filesystem path — the
/// bound-tool call forms a CodeMode program can actually reach:
/// `read_file(path=...)`, `ls(path=...)`, `grep(path=...)`,
/// `write_file`/`edit_file`/`hashline_edit`/`sqlite(path=...)`, and
/// `glob(base_dir=...)` — glob's real search root.
///
/// `pattern` is deliberately ABSENT: it is regex/glob text, never a path — the
/// same exclusion [`PATTERN_ONLY_TOOLS`] makes for the direct tools. `glob`'s
/// `pattern=` therefore stays unharvested while its `base_dir=` does not.
const PROGRAM_PATH_KEYWORDS: &[&str] = &["path", "file_path", "filePath", "base_dir"];

/// Keyword arguments INSIDE a program that are known NOT to be paths, so a
/// literal bound to one is skipped even by the bare-literal rule: a glob
/// pattern contains `/` (`"**/*.rs"`) and so may a regex, yet neither is a
/// filesystem path. This is what keeps `glob(pattern=…)` and
/// `grep(pattern=…, file_pattern=…)` consistent with the direct-tool
/// contract ([`PATTERN_ONLY_TOOLS`]) while rule 2 stays leaky elsewhere.
const PROGRAM_NON_PATH_KEYWORDS: &[&str] = &["pattern", "file_pattern", "regex"];

/// The gate's verdict on one tool call.
#[derive(Debug, Clone, PartialEq)]
pub enum GateVerdict {
    /// The call proceeds (also the verdict for every fail-open path).
    Pass,
    /// The call is blocked: the notice names the skill, its globs and the
    /// route to its body. The body itself does NOT ride the rejection
    /// (#405) — it cost 23–47 KB per trigger and arrived truncated at the
    /// harness cap anyway.
    Block {
        /// Display name of the skill — the frontmatter `name`, what the
        /// notice and the log line call it.
        skill: String,
        /// The key `registry.rs` must record so the identical retry passes
        /// (#1318). For a name-shadowed tier this is the bare name; for a repo
        /// copy it is the qualified `<repo-dir-name>/<slug>`, which is the one
        /// key the seen leg above will accept — marking the bare name there
        /// would leave the retry blocked forever.
        seen_key: String,
        /// The matched copy's `SKILL.md`, when the loader found one on disk —
        /// the copy's OWN origin, resolved here where the catalog is in hand.
        /// `registry.rs` used to re-resolve it from the display name, which
        /// for a repo copy can only miss (or, worse, name a same-named copy in
        /// another tier) — the same two-legs-disagree trap #1314 closed.
        source_path: Option<std::path::PathBuf>,
        matched_path: String,
        globs: Vec<String>,
    },
}

/// The gate's rejection text (#405): a bounded NOTICE carrying the matched
/// path, the skill, its globs, an honest statement of why the body is not
/// appended, and a durable route to the complete body.
///
/// `source_path` is resolved by the CALLER and passed in — `None` for a
/// `Skill` parsed without a path, which has no file on disk — so this
/// formatter is pure
/// and testable without touching a live home. `load_brain_file` (with the
/// slug) is named in both arms: it is the one route that works for every
/// skill, and it marks the skill seen exactly like the gate's own
/// `mark_seen`.
///
/// The body is deliberately absent. Appending it cost 23–47 KB per trigger
/// (measured, #405) and `DEFAULT_MAX_INLINE_TOOL_BYTES` truncated it
/// anyway. This function's output must stay well under that cap — a
/// regression test pins the bound.
pub(crate) fn gate_block_message(
    skill: &str,
    matched_path: &str,
    globs: &[String],
    source_path: Option<&Path>,
) -> String {
    let route = match source_path {
        Some(path) => format!(
            "Read the complete body with read_file on '{}', or reload it with \
             load_brain_file '{}' — both are exempt from this gate, and \
             load_brain_file also takes query= for a section-filtered reload.",
            path.display(),
            skill
        ),
        None => format!(
            "Reload the complete body with load_brain_file '{}' (exempt from \
             this gate; it also takes query= for a section-filtered reload). This \
             skill is compiled in, so there is no file on disk to read.",
            skill
        ),
    };
    format!(
        "[SKILL GATE] This call touches '{}', which matches skill '{}' (globs: {}), and \
         that skill is not loaded in this session context. The skill body is NOT \
         appended here: it costs tens of KB per trigger, and tool output is capped at \
         {} bytes, so a full body would arrive as a head/tail preview anyway. {} \
         Re-issue the identical call once you have read it.",
        matched_path,
        skill,
        globs.join(", "),
        DEFAULT_MAX_INLINE_TOOL_BYTES,
        route
    )
}

/// Gate entry point. `enabled` is the `[agent] skill_glob_gate` master
/// switch; `cwd` is the session's working directory for resolving
/// relative candidate paths; `headless` marks a surface with no live user
/// (cron, CLI one-shot, sub-agent) where a refusal is terminal (#405).
pub fn check(
    session_id: Uuid,
    tool_name: &str,
    input: &Value,
    cwd: &std::path::Path,
    enabled: bool,
    headless: bool,
) -> GateVerdict {
    // Headless fails open (#405): the remedy ("read this, then re-issue")
    // needs an interactive turn, and a headless surface has none — so a
    // block there is a dead end no human can undo.
    if !enabled || headless || EXEMPT_TOOLS.contains(&tool_name) {
        return GateVerdict::Pass;
    }
    // Fast-exit: no loaded skill declares globs (decision 12 — zero cost).
    //
    // #1318: the working set is the CWD-SCOPED one, so a skill checked in at
    // `<repo>/.agents/skills/` can gate its topic. The zero-arg form carries
    // no repo tier (`load_all_skills` passes `&[]` repo roots) and could never
    // see one. It goes through the trust gate, so a withheld repo skill stays
    // withheld here exactly as it is in the catalog the injection path reads.
    let skills = crate::brain::skills::skills_with_globs_for_cwd(cwd);
    if skills.is_empty() {
        return GateVerdict::Pass;
    }
    // #947: ACTIVE is now a second reason a body is in context. Compaction
    // promotes the read set to ACTIVE and bumps the seen epoch, which makes
    // `seen_since_compaction` false for exactly the skills whose bodies are
    // being re-injected every turn — so a gate reading the epoch alone would
    // block on a skill that is present in the prompt. Read the set once, not
    // once per candidate.
    let active = seen_skills::active_for_session(session_id);
    let candidates = harvest_candidates(tool_name, input, cwd);
    if candidates.is_empty() {
        return GateVerdict::Pass;
    }

    for skill in &skills {
        for glob_str in &skill.globs {
            let pattern = match compile_pattern(glob_str, cwd) {
                Ok(p) => p,
                Err(e) => {
                    // Malformed glob: warn once per (slug, glob) per
                    // process and skip — fail-open (decision 9).
                    warn_malformed_glob(&skill.name, glob_str, &e.to_string());
                    continue;
                }
            };
            let options = glob::MatchOptions {
                case_sensitive: false,
                require_literal_separator: true, // Cursor `*` = one segment (B5)
                require_literal_leading_dot: false,
            };
            for candidate in &candidates {
                if pattern.matches_path_with(candidate, options) {
                    // #947: either registry entry means the body is available —
                    // SEEN since the last marker, or ACTIVE (promoted at the
                    // marker, re-injected every turn thereafter).
                    //
                    // #1314 step 5: the active set holds ACTIVATION KEYS, which
                    // may be a qualified `<repo-dir-name>/<slug>`; ask the skill
                    // which keys select it, so a qualified activation is not
                    // read as "body absent" and blocked.
                    //
                    // #1318: the SEEN leg asks for the keys THIS COPY can have
                    // been recorded under. A repo copy's keys are qualified, so
                    // repo A's `docx` no longer pre-satisfies repo B's — which
                    // a bare-name check did, because both copies are called
                    // `docx`. The asymmetry with the ACTIVE leg is deliberate:
                    // a bare activation injects the nearest copy, so it really
                    // does answer for this one; a bare READ only ever recorded
                    // the copy that was actually read.
                    if seen_skills::seen_since_compaction_any(session_id, &skill.registry_keys())
                        || active.iter().any(|key| skill.selected_by(key))
                    {
                        return GateVerdict::Pass;
                    }
                    return GateVerdict::Block {
                        skill: skill.name.clone(),
                        seen_key: skill.registry_key(),
                        // A `Skill` parsed without a path has an empty origin
                        // (no file on disk) — `gate_block_message` says so.
                        source_path: (!skill.origin.as_os_str().is_empty())
                            .then(|| skill.origin.join("SKILL.md")),
                        matched_path: candidate.display().to_string(),
                        globs: skill.globs.clone(),
                    };
                }
            }
        }
    }
    GateVerdict::Pass
}

/// Warn-once set for malformed globs (decision 9).
fn warn_malformed_glob(slug: &str, glob_str: &str, err: &str) {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNT: AtomicU64 = AtomicU64::new(0);
    // Warn at most 8 times per process per signature to bound log noise
    // without adding a second map.
    if COUNT.fetch_add(1, Ordering::Relaxed) < 8 {
        tracing::warn!(
            "skill_gate: skill '{slug}' has malformed glob '{glob_str}' ({err}) — skipping (fail-open)"
        );
    }
}

/// Harvest candidate absolute paths from the tool input (decision 6).
pub(crate) fn harvest_candidates(
    tool_name: &str,
    input: &Value,
    cwd: &std::path::Path,
) -> Vec<std::path::PathBuf> {
    let mut out: Vec<String> = Vec::new();
    let obj = match input.as_object() {
        Some(o) => o,
        None => return Vec::new(),
    };

    if !PATTERN_ONLY_TOOLS.contains(&tool_name) {
        for key in PATH_KEYS {
            if let Some(Value::String(s)) = obj.get(*key) {
                out.push(s.clone());
            }
        }
    } else {
        // grep/glob: the `pattern` key is regex/glob text — never a path —
        // but their `path` argument IS a real search root and must still be
        // harvested, otherwise a gated skill under a grep'd directory never
        // fires. Only `pattern` is excluded (finding 24's actual scope).
        if let Some(Value::String(p)) = obj.get("path") {
            out.push(p.clone());
        }
    }

    // Bash: extract path-like tokens — words containing `/` or tilde
    // prefixes. Leaky by design (fail-open): we prefer deterministic-cheap
    // over exhaustive.
    if tool_name == "bash"
        && let Some(Value::String(cmd)) = obj.get("command")
    {
        for token in cmd.split_whitespace() {
            let tok = token.trim_matches(|c| c == '"' || c == '\'' || c == ';' || c == ',');
            if tok.contains('/') || tok.starts_with('~') {
                out.push(tok.to_string());
            }
        }
    }

    // Program payloads (#1217): `run_code` carries Python source in `code`,
    // so no input key is a path and the loop above harvests nothing. Scan
    // the source lexically instead — see `harvest_program_candidates`.
    if PROGRAM_TOOLS.contains(&tool_name)
        && let Some(Value::String(code)) = obj.get("code")
    {
        out.extend(harvest_program_candidates(code));
    }

    out.into_iter()
        .map(|raw| {
            let expanded = super::error::expand_tilde(&raw);
            let joined = if expanded.is_absolute() {
                expanded
            } else {
                cwd.join(expanded)
            };
            normalize(&joined)
        })
        .collect()
}

/// Harvest candidate paths from a `run_code` program body (#1217).
///
/// Lexical, not an AST — the same trade the bash branch makes, for the same
/// reason: deterministic and cheap beats exhaustive, and the gate fails open.
/// Two rules:
///
/// 1. **Keyword-argument forms.** A string literal immediately preceded by
///    `=` and one of [`PROGRAM_PATH_KEYWORDS`] is a candidate — that is the
///    bound-tool call shape a program actually writes: `read_file(path=…)`,
///    `ls(path=…)`, `grep(pattern=…, path=…)`, `write_file`/`edit_file`/
///    `hashline_edit`/`sqlite(path=…)`, and `glob(pattern=…, base_dir=…)`.
///    `pattern=` is never harvested: it is regex/glob text, not a path.
/// 2. **Bare string literals** containing `/` or starting with `~`, mirroring
///    the bash token heuristic — this is what catches a path handed to
///    `open()`, an f-string-free join, or a shell-out argument.
///
/// Over-approximation is deliberate: a false positive costs one
/// refused-and-retried call, a false negative costs the gate entirely.
/// Output is deduplicated and capped at [`MAX_PROGRAM_CANDIDATES`].
fn harvest_program_candidates(code: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let bytes = code.as_bytes();
    let mut i = 0usize;

    while i < bytes.len() {
        let b = bytes[i];
        // Comment: `#` runs to end of line. We only reach this outside a
        // string literal, so it cannot eat a `#` inside one.
        if b == b'#' {
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if b == b'"' || b == b'\'' {
            let (literal, next) = read_string_literal(bytes, i);
            let keyword = preceding_keyword(bytes, i);
            let is_path_keyword = keyword
                .as_deref()
                .is_some_and(|kw| PROGRAM_PATH_KEYWORDS.contains(&kw));
            // A literal bound to `pattern=`/`regex=`/`file_pattern=` is text,
            // not a path, even when it contains `/` — the same exclusion the
            // direct grep/glob branch makes.
            let is_non_path_keyword = keyword
                .as_deref()
                .is_some_and(|kw| PROGRAM_NON_PATH_KEYWORDS.contains(&kw));
            let looks_like_path =
                !is_non_path_keyword && (literal.contains('/') || literal.starts_with('~'));
            if (is_path_keyword || looks_like_path)
                && !literal.is_empty()
                && !out.contains(&literal)
            {
                out.push(literal);
                if out.len() >= MAX_PROGRAM_CANDIDATES {
                    return out;
                }
            }
            i = next;
            continue;
        }
        i += 1;
    }
    out
}

/// Upper bound on candidates harvested from one program. A pathological
/// program must not turn the gate into a directory walk of its own; the
/// first 64 path-like literals are ample to trip any real skill glob.
const MAX_PROGRAM_CANDIDATES: usize = 64;

/// Decode the Python string literal starting at `start` (a quote byte).
///
/// Returns the literal's contents (escapes preserved verbatim — a path is
/// matched lexically, so `\\` staying `\\` costs at most a false negative on
/// a Windows path) and the index just past the closing quote. A single-quoted
/// literal that hits a newline or EOF without closing is truncated there:
/// Python would reject it anyway, and the gate must never loop.
fn read_string_literal(bytes: &[u8], start: usize) -> (String, usize) {
    let quote = bytes[start];
    // Triple-quoted form: `"""…"""` / `'''…'''`.
    if bytes.len() > start + 2 && bytes[start + 1] == quote && bytes[start + 2] == quote {
        let body = start + 3;
        let mut j = body;
        while j < bytes.len() {
            if bytes[j] == b'\\' {
                j += 2;
                continue;
            }
            if bytes[j] == quote
                && bytes.len() > j + 2
                && bytes[j + 1] == quote
                && bytes[j + 2] == quote
            {
                return (String::from_utf8_lossy(&bytes[body..j]).into_owned(), j + 3);
            }
            j += 1;
        }
        return (
            String::from_utf8_lossy(&bytes[body..]).into_owned(),
            bytes.len(),
        );
    }

    let body = start + 1;
    let mut j = body;
    while j < bytes.len() {
        match bytes[j] {
            b'\\' => j += 2,
            b'\n' => break,
            c if c == quote => {
                return (String::from_utf8_lossy(&bytes[body..j]).into_owned(), j + 1);
            }
            _ => j += 1,
        }
    }
    (
        String::from_utf8_lossy(&bytes[body..j.min(bytes.len())]).into_owned(),
        j.min(bytes.len()),
    )
}

/// The identifier immediately preceding `quote_at` in a `name = "…"` shape,
/// if any. Bounded look-back (skips whitespace, one `=`, whitespace, then
/// reads an identifier backwards) so it stays O(1) per literal.
fn preceding_keyword(bytes: &[u8], quote_at: usize) -> Option<String> {
    let mut k = quote_at;
    // Skip an optional string prefix (`f`, `r`, `b`, `rb`, …) — up to 2 chars
    // that are letters and directly abut the quote.
    let mut prefix = 0;
    while prefix < 2 && k > 0 && bytes[k - 1].is_ascii_alphabetic() {
        k -= 1;
        prefix += 1;
    }
    while k > 0 && (bytes[k - 1] == b' ' || bytes[k - 1] == b'\t') {
        k -= 1;
    }
    if k == 0 || bytes[k - 1] != b'=' {
        return None;
    }
    k -= 1;
    // `==` / `!=` / `<=` are comparisons, not keyword arguments.
    if k > 0 && matches!(bytes[k - 1], b'=' | b'!' | b'<' | b'>') {
        return None;
    }
    while k > 0 && (bytes[k - 1] == b' ' || bytes[k - 1] == b'\t') {
        k -= 1;
    }
    let end = k;
    while k > 0 && (bytes[k - 1].is_ascii_alphanumeric() || bytes[k - 1] == b'_') {
        k -= 1;
    }
    if k == end {
        return None;
    }
    std::str::from_utf8(&bytes[k..end]).ok().map(str::to_string)
}

/// Compile a frontmatter glob into a matcher.
///
/// A glob is not a path, so the resolution is deliberately narrow — and the
/// narrowness is load-bearing:
///
/// 1. a leading `~` expands to the home directory (`~/repo/**`). Without
///    this the natural Cursor-style form compiles with a literal `~` and can
///    never match an absolute candidate path: the gate would be silently
///    inert for exactly the skills that opt in.
/// 2. a pattern that is absolute, or whose first component starts with a
///    wildcard (`**/x`, `*/x`, `[ab]/x`), is used VERBATIM. `**/…` is an
///    *unanchored* "match anywhere" pattern (`**/test` matches
///    `/one/two/test`); prefixing it with `cwd` pins it to a prefix it can
///    never satisfy and disarms the gate for every such skill.
/// 3. any other relative pattern (`src/**`) anchors at the tool's `cwd`,
///    mirroring how relative candidate paths are resolved — so a
///    root-relative author intent still matches, instead of failing open.
/// 4. the result is normalized (`.` / `..` / duplicate separators).
pub(crate) fn compile_pattern(
    glob_str: &str,
    cwd: &std::path::Path,
) -> Result<glob::Pattern, glob::PatternError> {
    let expanded = super::error::expand_tilde(glob_str);
    let anchored = if expanded.is_absolute() || is_wildcard_led(glob_str) {
        expanded
    } else {
        cwd.join(expanded)
    };
    glob::Pattern::new(&normalize(&anchored).to_string_lossy())
}

/// Whether a glob's first path component starts with a wildcard — i.e. the
/// pattern is anchored nowhere and must match at any depth.
fn is_wildcard_led(glob_str: &str) -> bool {
    matches!(glob_str.as_bytes().first(), Some(b'*' | b'?' | b'['))
}
/// Normalize a path for matching: resolve `.` / `..` lexically, strip
/// redundant separators. No filesystem access — purely string-level so
/// the gate cannot fail on missing paths.
fn normalize(path: &std::path::Path) -> std::path::PathBuf {
    let mut out = std::path::PathBuf::new();
    for comp in path.components() {
        match comp {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}
