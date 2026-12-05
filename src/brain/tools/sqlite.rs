//! `sqlite` — read-only SQL against a SQLite database, as a CodeMode binding.
//!
//! # Why a HOST binding, and not `import sqlite3`
//!
//! `run_code` programs execute inside `monty`, a Rust Python-SUBSET
//! interpreter. It carries no C-extension modules, so `import sqlite3` cannot be
//! made to work by configuration — it is structurally absent. The only route to
//! a database from inside a program is a host binding: a Rust [`Tool`] the model
//! calls as a Python function, exactly like [`git_gh`](super::git_gh). That is
//! the whole reason this tool exists, and it is why it is registered under the
//! same `[agent] codemode_enabled` gate as `run_code`: a host with no program to
//! bind it into has nothing to bind it into.
//!
//! # TWO independent read-only gates, deliberately
//!
//! One gate would be a single point of failure, so there are two, and neither is
//! load-bearing alone:
//!
//! 1. **The keyword gate** ([`check_statement`]) refuses the call *before a
//!    handle is opened*. It tokenises the statement — string literals, quoted
//!    identifiers and comments are stripped first, so a `'INSERT'` inside a
//!    literal is not mistaken for the verb — and requires the leading token to
//!    be `SELECT`, `WITH` or `EXPLAIN` while refusing a mutating keyword
//!    anywhere in the statement. That second half matters: `WITH x AS (SELECT 1)
//!    INSERT INTO t …` leads with an allowed token and still writes.
//! 2. **SQLite's own flag** ([`OpenFlags::SQLITE_OPEN_READ_ONLY`]). Even if a
//!    statement slipped past the tokeniser, the connection itself cannot write,
//!    cannot create the file, and refuses `PRAGMA` writes at the engine.
//!
//! The blocklist is the readable half — it produces a refusal that names what
//! the model must change — and the flag is the half that does not depend on our
//! parser being right. Removing either leaves the tool honest only by luck.
//!
//! # Why `requires_approval()` is `false` here, and `true` for `git_gh`
//!
//! `git_gh` spawns an external binary, so it inherits `bash.rs`'s stance that
//! executing a process always asks. This tool does not spawn anything: it opens
//! one file through a library, with `SQLITE_OPEN_READ_ONLY` set, and the two
//! gates above are what make that open a read. A prompt here would be a prompt
//! that can never change the outcome, and inside `run_code` it would be a prompt
//! the program cannot answer at all — the binding would simply be dead. So the
//! gate is the read-only flag, and `read_only: true` in the hints is honest
//! because of it.
//!
//! # The row cap is part of the contract
//!
//! A program loops over rows, so the result is JSON — not a text table. But a
//! bare `SELECT *` on a large table would blow the program's context, so the
//! response is an envelope carrying `truncated`, and `limit` is clamped to
//! [`MAX_ROWS`]. Truncation is STATED rather than silent: a program that reads
//! 200 rows and is not told there were 4,000 will quietly report a wrong count.

use super::error::{Result, ToolError};
use super::r#trait::{Tool, ToolCapability, ToolExecutionContext, ToolHints, ToolResult};
use async_trait::async_trait;
use rusqlite::types::Value as SqlValue;
use rusqlite::{Connection, OpenFlags};
use serde_json::Value;
use std::path::Path;
use std::time::Duration;
use tokio::time::timeout;

/// Wall-clock cap on one query. Separate from `[agent] codemode_timeout_secs`,
/// which budgets the whole `run_code` program: one pathological statement must
/// not consume the program's entire budget.
///
/// This is a real cap, not a walk-away. `rusqlite`'s `progress_handler` (the
/// crate's `hooks` feature, an empty flag with no extra dependency) is installed
/// on the connection, and returning `true` from it makes the ENGINE abort the
/// statement. A scan that overruns is stopped inside SQLite — the thread does
/// not keep running with its result discarded.
pub const SQLITE_TIMEOUT_SECS: u64 = 30;

/// Approximate number of SQLite VM instructions between two calls of the
/// interrupt check. Small enough that an overrun is noticed in milliseconds,
/// large enough that the check is not itself the cost of the query.
const INTERRUPT_CHECK_OPS: std::os::raw::c_int = 10_000;

/// Marker returned when the ENGINE aborted the statement because the deadline
/// passed. A sentinel rather than a typed error keeps `run_query`'s signature a
/// plain `Result<String, String>`; `execute` is the only reader and turns it
/// into the message the model sees.
pub(crate) const BUDGET_SENTINEL: &str = "\u{0}sqlite-budget-exceeded";

/// Turns a `rusqlite` error into a message, recognising the engine's own
/// interrupt so an overrun reads as a budget overrun rather than a syntax error.
fn engine_error(e: &rusqlite::Error, what: &str) -> String {
    match e {
        // The engine aborted the statement because the deadline passed. Report
        // the budget overrun, not the raw `SQLITE_INTERRUPT`.
        rusqlite::Error::SqliteFailure(err, _)
            if err.code == rusqlite::ErrorCode::OperationInterrupted =>
        {
            BUDGET_SENTINEL.to_string()
        }
        _ => format!("{what}: {e}"),
    }
}

/// Default number of rows returned when the caller does not ask.
pub const DEFAULT_ROWS: usize = 200;

/// Hard ceiling on rows, whatever the caller asks for.
pub const MAX_ROWS: usize = 1000;

/// The only statement-leading tokens this tool accepts.
const ALLOWED_LEADING: &[&str] = &["SELECT", "WITH", "EXPLAIN"];

/// Mutating keywords refused ANYWHERE in the statement, not just at the front.
///
/// `WITH … INSERT` leads with an allowed token and still writes, which is why
/// this is a scan of every token rather than a check of the first one.
///
/// One known false positive, accepted deliberately: `SELECT replace(name, 'a',
/// 'b') FROM t` is a read-only call to the `replace()` SCALAR FUNCTION, and the
/// token scan refuses it because the word is on this list. Distinguishing a
/// function call from the `REPLACE INTO` verb needs a real parser, and the
/// asymmetry is the right way round: a refused read is a retryable annoyance
/// (write the transformation in the program instead), while a missed write is
/// the thing this tool exists to prevent. The read-only open flag is what
/// catches it if a future gap lets one through.
const BLOCKED_KEYWORDS: &[&str] = &[
    "INSERT", "UPDATE", "DELETE", "DROP", "ALTER", "CREATE", "REPLACE", "ATTACH", "DETACH",
    "PRAGMA", "VACUUM", "REINDEX", "TRIGGER",
];

/// The `sqlite` tool. A unit struct, so `codemode::bindings` can construct it
/// fresh per context like the rest of the always-bound tier.
pub struct SqliteTool;

/// One validated call, with the path still unresolved (resolution needs the
/// execution context's working directory).
///
/// `pub(crate)` so the deadline test can build one via [`parse`] and call
/// [`run_query`] directly; the fields stay private.
pub(crate) struct Parsed {
    /// The path as the model wrote it — resolved in `execute`, reported verbatim
    /// in errors so the model sees its own string.
    raw_path: String,
    query: String,
    params: Vec<SqlValue>,
    limit: usize,
}

/// Parses and validates the raw input.
///
/// # Errors
/// [`ToolError::InvalidInput`] for a missing or empty `path`/`query`, a
/// non-array `params`, a parameter that is not a scalar, or a statement the
/// keyword gate refuses.
pub(crate) fn parse(input: &Value) -> Result<Parsed> {
    let obj = input
        .as_object()
        .ok_or_else(|| ToolError::InvalidInput("sqlite input must be a JSON object".into()))?;

    let raw_path = obj
        .get("path")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .ok_or_else(|| {
            ToolError::InvalidInput(
                "`path` is required and must be the database file to read, e.g. \"app.db\""
                    .to_string(),
            )
        })?
        .to_string();

    let query = obj
        .get("query")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|q| !q.is_empty())
        .ok_or_else(|| {
            ToolError::InvalidInput(
                "`query` is required and must be one SQL statement, e.g. \"SELECT * FROM t\""
                    .to_string(),
            )
        })?
        .to_string();

    let params = match obj.get("params") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(items)) => {
            let mut out = Vec::with_capacity(items.len());
            for (i, item) in items.iter().enumerate() {
                out.push(scalar_to_sql(i, item)?);
            }
            out
        }
        Some(_) => {
            return Err(ToolError::InvalidInput(
                "`params` must be an ARRAY of scalar values when present — they are BOUND to the \
                 statement's placeholders, never interpolated into its text"
                    .to_string(),
            ));
        }
    };

    let limit = match obj.get("limit") {
        None | Some(Value::Null) => DEFAULT_ROWS,
        Some(v) => {
            let n = v.as_u64().ok_or_else(|| {
                ToolError::InvalidInput(
                    "`limit` must be a non-negative integer when present".to_string(),
                )
            })?;
            (n as usize).clamp(1, MAX_ROWS)
        }
    };

    check_statement(&query)?;

    Ok(Parsed {
        raw_path,
        query,
        params,
        limit,
    })
}

/// One JSON parameter as a SQLite value.
///
/// Scalars only. A JSON object or array is refused rather than coerced, because
/// a silent coercion is how a program binds a `dict` where a string was meant
/// and gets a confusing engine error instead of a clear one. A JSON bool has no
/// SQLite type, so it binds as `1`/`0` — the same mapping SQLite's own type
/// system uses for booleans.
fn scalar_to_sql(index: usize, value: &Value) -> Result<SqlValue> {
    match value {
        Value::Null => Ok(SqlValue::Null),
        Value::Bool(b) => Ok(SqlValue::Integer(i64::from(*b))),
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                Ok(SqlValue::Integer(i))
            } else if let Some(f) = n.as_f64() {
                Ok(SqlValue::Real(f))
            } else {
                Err(ToolError::InvalidInput(format!(
                    "`params[{index}]` is a number SQLite cannot represent"
                )))
            }
        }
        Value::String(s) => Ok(SqlValue::Text(s.clone())),
        Value::Array(_) | Value::Object(_) => Err(ToolError::InvalidInput(format!(
            "`params[{index}]` is not a scalar — bind a string, number, bool or null"
        ))),
    }
}

/// The keyword gate: refuses anything that is not a read, BEFORE a handle is
/// opened.
///
/// # Errors
/// [`ToolError::InvalidInput`] naming the leading verb it found and the verbs it
/// allows, or naming the mutating keyword it refused, so the program can be
/// fixed from the message alone.
fn check_statement(query: &str) -> Result<()> {
    let tokens = tokens(query);
    let Some(first) = tokens.first() else {
        return Err(ToolError::InvalidInput(
            "`query` contains no SQL statement — pass e.g. \"SELECT * FROM t LIMIT 10\""
                .to_string(),
        ));
    };
    if !ALLOWED_LEADING.contains(&first.as_str()) {
        return Err(ToolError::InvalidInput(format!(
            "sqlite is read-only and only runs {}, so a statement starting with `{first}` is \
             refused. Reading is available here; writing is not, by design — this tool opens the \
             database with SQLITE_OPEN_READ_ONLY.",
            ALLOWED_LEADING.join(", ")
        )));
    }
    if let Some(blocked) = tokens
        .iter()
        .find(|t| BLOCKED_KEYWORDS.contains(&t.as_str()))
    {
        return Err(ToolError::InvalidInput(format!(
            "sqlite is read-only and refuses `{blocked}` anywhere in the statement. A `WITH … \
             {blocked}` form leads with an allowed verb and still writes, which is why the whole \
             statement is scanned and not just its first word. Only {} statements are available \
             here.",
            ALLOWED_LEADING.join("/")
        )));
    }
    Ok(())
}

/// The statement's word tokens, upper-cased, with literals and comments removed.
fn tokens(sql: &str) -> Vec<String> {
    strip_literals_and_comments(sql)
        .split(|c: char| !(c.is_alphanumeric() || c == '_'))
        .filter(|t| !t.is_empty())
        .map(str::to_ascii_uppercase)
        .collect()
}

/// Blanks out string literals, quoted identifiers and comments, keeping the
/// rest of the text (and its word boundaries) intact.
///
/// Without this, `SELECT * FROM t WHERE note = 'please INSERT nothing'` would be
/// refused for a keyword that is data, and `WHERE "drop" = 1` for an identifier.
/// Both are false positives a naive `contains` check produces, and both are
/// exactly what a program reading a log table would hit first.
fn strip_literals_and_comments(sql: &str) -> String {
    let chars: Vec<char> = sql.chars().collect();
    let mut out = String::with_capacity(sql.len());
    let mut i = 0;
    while i < chars.len() {
        match chars[i] {
            // Single-quoted string literal. A doubled '' is one escaped quote,
            // not the end of the literal.
            '\'' => {
                out.push(' ');
                i = skip_quoted(&chars, i + 1, '\'');
            }
            // Double-quoted identifier — same doubling rule.
            '"' => {
                out.push(' ');
                i = skip_quoted(&chars, i + 1, '"');
            }
            // Backtick-quoted identifier (the MySQL-compatible form SQLite
            // accepts, which also doubles to escape).
            '`' => {
                out.push(' ');
                i = skip_quoted(&chars, i + 1, '`');
            }
            // Bracket-quoted identifier; SQLite defines no escape inside these.
            '[' => {
                out.push(' ');
                i = skip_to(&chars, i + 1, ']');
            }
            // `-- … end of line`. The scan stops ON the newline and lets the
            // fallthrough arm emit it, which keeps the word boundary without
            // risking an off-by-one that would swallow the first character of
            // the next line — and with it the `I` of an `INSERT`.
            '-' if chars.get(i + 1) == Some(&'-') => {
                out.push(' ');
                i += 2;
                while i < chars.len() && chars[i] != '\n' {
                    i += 1;
                }
            }
            // `/* … */`
            '/' if chars.get(i + 1) == Some(&'*') => {
                out.push(' ');
                i = skip_block_comment(&chars, i + 2);
            }
            c => {
                out.push(c);
                i += 1;
            }
        }
    }
    out
}

/// Index just past the closing `quote`, treating a DOUBLED quote as an escape.
///
/// `'it''s an UPDATE'` is one literal containing a quote; a scanner that stops
/// at the first `'` would leave `s an UPDATE'` as bare text and refuse the
/// statement for a keyword that is data. Returns `chars.len()` when unterminated
/// — a malformed statement is the engine's error to report, not ours.
fn skip_quoted(chars: &[char], mut i: usize, quote: char) -> usize {
    while i < chars.len() {
        if chars[i] == quote {
            if chars.get(i + 1) == Some(&quote) {
                i += 2;
                continue;
            }
            return i + 1;
        }
        i += 1;
    }
    i
}

/// Index just past the closing `close`, with no escape rule.
fn skip_to(chars: &[char], mut i: usize, close: char) -> usize {
    while i < chars.len() && chars[i] != close {
        i += 1;
    }
    if i < chars.len() { i + 1 } else { i }
}

/// Index just past a `*/` terminator, scanning from just inside the `/*`.
///
/// `*` and `/` are two characters, so this cannot be `skip_to(…, '*')`: a
/// comment ending in `**/` would stop on the first `*` and leave the rest as
/// bare text, which is exactly the leak the stripper exists to prevent. Returns
/// `chars.len()` for an unterminated comment.
fn skip_block_comment(chars: &[char], mut i: usize) -> usize {
    let mut prev = '\0';
    while i < chars.len() {
        let inner = chars[i];
        i += 1;
        if prev == '*' && inner == '/' {
            return i;
        }
        prev = inner;
    }
    i
}

/// Runs the statement on a READ-ONLY handle and renders the envelope.
///
/// Synchronous by design: `rusqlite` is a blocking library, so `execute` hands
/// this to `spawn_blocking` rather than stalling the async runtime.
///
/// # Errors
/// A `String` describing the failure — open, prepare or step — with the path or
/// the SQLite message the model needs to act on.
pub(crate) fn run_query(
    parsed: Parsed,
    path: &Path,
    budget: Duration,
) -> std::result::Result<String, String> {
    // Gate two: the engine itself cannot write, cannot create the file, and
    // refuses a write PRAGMA. URI is enabled so a `file:…?mode=ro` form works;
    // NO_MUTEX is sound because this connection never leaves this one thread.
    let conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY
            | OpenFlags::SQLITE_OPEN_URI
            | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|e| format!("could not open `{}` read-only: {e}", path.display()))?;

    // The in-engine deadline. `progress_handler` fires every `num_ops` VM
    // instructions; returning `true` makes SQLite abort the statement itself,
    // so an overrun scan stops here rather than being abandoned mid-flight.
    // The interrupt surfaces as `SQLITE_INTERRUPT`, which is mapped to the
    // budget message below — no shared flag needed.
    let deadline = std::time::Instant::now() + budget;
    conn.progress_handler(
        INTERRUPT_CHECK_OPS,
        Some(move || std::time::Instant::now() >= deadline),
    )
    .map_err(|e| format!("could not install the query deadline: {e}"))?;

    let mut stmt = conn
        .prepare(&parsed.query)
        .map_err(|e| format!("the statement could not be prepared: {e}"))?;

    let columns: Vec<String> = stmt
        .column_names()
        .into_iter()
        .map(str::to_string)
        .collect();

    let limit = parsed.limit;
    let mut rows = stmt
        .query(rusqlite::params_from_iter(parsed.params))
        .map_err(|e| engine_error(&e, "the statement could not be executed"))?;

    let mut out: Vec<Value> = Vec::new();
    while out.len() < limit {
        let Some(row) = rows
            .next()
            .map_err(|e| engine_error(&e, "reading a row failed"))?
        else {
            break;
        };
        let mut obj = serde_json::Map::with_capacity(columns.len());
        for (i, name) in columns.iter().enumerate() {
            let value = row
                .get_ref(i)
                .map_err(|e| format!("column `{name}` could not be read: {e}"))?;
            obj.insert(name.clone(), value_ref_to_json(value));
        }
        out.push(Value::Object(obj));
    }

    // One row past the cap is fetched on purpose: seeing it is what PROVES
    // there is more, so `truncated` is observed rather than inferred from
    // `row_count == limit`, which is also true when the table holds exactly
    // `limit` rows.
    let truncated = if out.len() == limit {
        rows.next()
            .map_err(|e| engine_error(&e, "reading a row failed"))?
            .is_some()
    } else {
        false
    };

    let envelope = serde_json::json!({
        "columns": columns,
        "row_count": out.len(),
        "truncated": truncated,
        "limit": limit,
        "rows": out,
    });
    serde_json::to_string(&envelope)
        .map_err(|e| format!("the result could not be encoded as JSON: {e}"))
}

/// One SQLite cell as JSON.
///
/// `Text` is decoded lossily: a database holding non-UTF-8 bytes is not a reason
/// to fail a read, and the loss is visible in the value rather than silent. A
/// `Blob` has no JSON type, so it is tagged (`{"type":"blob","bytes":N,"hex":…}`)
/// rather than mangled into a string — a program can see what it got and decide.
/// A `REAL` that is NaN or infinite has no JSON number, so it becomes `null`.
fn value_ref_to_json(value: rusqlite::types::ValueRef<'_>) -> Value {
    use rusqlite::types::ValueRef;
    match value {
        ValueRef::Null => Value::Null,
        ValueRef::Integer(i) => Value::Number(i.into()),
        ValueRef::Real(f) => serde_json::Number::from_f64(f).map_or(Value::Null, Value::Number),
        ValueRef::Text(bytes) => Value::String(String::from_utf8_lossy(bytes).into_owned()),
        ValueRef::Blob(bytes) => {
            let mut hex = String::with_capacity(bytes.len() * 2);
            for b in bytes {
                hex.push_str(&format!("{b:02x}"));
            }
            serde_json::json!({ "type": "blob", "bytes": bytes.len(), "hex": hex })
        }
    }
}

#[async_trait]
impl Tool for SqliteTool {
    fn name(&self) -> &str {
        "sqlite"
    }

    fn description(&self) -> &str {
        "Read-only SQL against a SQLite database: pass `path` (the .db file) and `query` (one \
         SELECT/WITH/EXPLAIN statement), plus optional `params` bound to its placeholders and \
         optional `limit`. Returns JSON — {columns, row_count, truncated, limit, rows:[{col: val}]} \
         — so a program can loop over it. This is the ONLY way to reach a database from inside \
         run_code: the sandbox has no `import sqlite3`. Refuses anything that writes: the \
         statement's keywords are checked before the file is opened, and the connection itself is \
         opened with SQLITE_OPEN_READ_ONLY."
    }

    fn input_schema(&self) -> Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "path": {
                    "type": "string",
                    "description": "The SQLite database file to read. Relative paths resolve against the working directory; `~` is expanded."
                },
                "query": {
                    "type": "string",
                    "description": "One SQL statement. Must lead with SELECT, WITH or EXPLAIN. Use ? placeholders for parameters — never interpolate values into the text."
                },
                "params": {
                    "type": "array",
                    "items": {},
                    "description": "Optional values bound to the statement's ? placeholders, in order. Strings, numbers, bools and null only."
                },
                "limit": {
                    "type": "integer",
                    "description": format!(
                        "Maximum rows to return (default {DEFAULT_ROWS}, capped at {MAX_ROWS}). When the cap is hit, the result says `truncated: true`."
                    )
                }
            },
            "required": ["path", "query"]
        })
    }

    fn capabilities(&self) -> Vec<ToolCapability> {
        // ReadFiles only. NOT SystemModification: the statement gate and the
        // READ_ONLY open flag mean this tool cannot change the database, and
        // declaring a capability it cannot exercise would make plan_gate's
        // read-only reasoning a lie — the same rule git_gh follows for the shell.
        vec![ToolCapability::ReadFiles]
    }

    fn hints(&self) -> ToolHints {
        // read_only is honest BECAUSE of the two gates; the keyword-gate and
        // read-only-open tests are what keep that claim true. idempotent: two
        // SELECTs change nothing. open_world: false — it reads one local file
        // and reaches no network and no external entity.
        ToolHints {
            read_only: true,
            destructive: false,
            idempotent: true,
            open_world: false,
        }
    }

    fn requires_approval(&self) -> bool {
        // Deliberately false, and this is where it diverges from git_gh.
        // git_gh spawns an external binary, so it inherits bash's "executing a
        // process always asks" stance. This opens one file through a library
        // with SQLITE_OPEN_READ_ONLY and a keyword gate in front of it, so the
        // read is enforced by the two gates rather than by a prompt — and inside
        // run_code a prompt is one the program could never answer, which would
        // make the binding dead rather than safe.
        false
    }

    fn validate_input(&self, input: &Value) -> Result<()> {
        parse(input).map(|_| ())
    }

    async fn execute(&self, input: Value, context: &ToolExecutionContext) -> Result<ToolResult> {
        // Re-parse and re-check: `execute` must not trust that the caller ran
        // `validate_input`. A bound call from run_code goes through this tool's
        // own gate, but a direct caller may not.
        let parsed = parse(&input)?;

        let path =
            crate::brain::tools::error::resolve_tool_path(&parsed.raw_path, &context.working_dir());

        // A clean message beats the engine's "unable to open database file",
        // which is identical for a missing file and a directory.
        if !path.exists() {
            return Ok(ToolResult::error(format!(
                "no database file at {} — sqlite opens an existing file read-only and never \
                 creates one",
                path.display()
            )));
        }
        if path.is_dir() {
            return Ok(ToolResult::error(format!(
                "{} is a directory, not a SQLite database file",
                path.display()
            )));
        }

        let budget = Duration::from_secs(SQLITE_TIMEOUT_SECS);
        let work = tokio::task::spawn_blocking(move || run_query(parsed, &path, budget));

        match timeout(Duration::from_secs(SQLITE_TIMEOUT_SECS), work).await {
            // The blocking task ran to completion.
            Ok(Ok(Ok(text))) => Ok(ToolResult::success(text)),
            // The ENGINE stopped it on the deadline.
            Ok(Ok(Err(message))) if message == BUDGET_SENTINEL => Ok(ToolResult::error(format!(
                "the query exceeded its {SQLITE_TIMEOUT_SECS}s budget and was interrupted. \
                 Narrow it — add a WHERE clause or a lower `limit` — and retry."
            ))),
            // The task ran and the query failed.
            Ok(Ok(Err(message))) => Ok(ToolResult::error(message)),
            // The task panicked — report it as a tool failure, not a crash.
            Ok(Err(join)) => Ok(ToolResult::error(format!("the query task failed: {join}"))),
            // Backstop only: the engine interrupt above normally fires first and
            // stops the statement inside SQLite. This arm catches a thread that is
            // blocked somewhere the progress handler cannot run (a lock wait), and
            // is deliberately the same message so the model sees one story.
            Err(_) => Ok(ToolResult::error(format!(
                "the query exceeded its {SQLITE_TIMEOUT_SECS}s budget and was abandoned. Narrow \
                 it — add a WHERE clause or a lower `limit` — and retry."
            ))),
        }
    }
}
