//! `sqlite` — the read-only contract, the two gates, and the row cap.
//!
//! What these tests are FOR, in one sentence each:
//!
//! 1. **A read passes and returns rows** — a `SELECT` against a real file comes
//!    back as JSON keyed by column name, which is what a `run_code` program
//!    loops over.
//! 2. **The keyword gate refuses writes BEFORE any handle opens** — `INSERT`,
//!    `UPDATE`, `DELETE`, `DROP`, `ATTACH` and `PRAGMA` are each refused by
//!    `validate_input`, and the refusal names the keyword. No file is opened to
//!    reach that decision, which is why these tests need no fixture at all.
//! 3. **A keyword inside a string literal is NOT a write** — the false positive
//!    that a naive `contains` check produces, and the one a program reading a
//!    log table hits first.
//! 4. **`WITH … INSERT` is refused** — it LEADS with an allowed token and still
//!    writes, which is why the whole statement is scanned and not just its head.
//! 5. **Truncation is STATED** — a program told 200 rows when there were 4,000
//!    silently reports a wrong count.
//! 6. **Parameters are BOUND, never interpolated** — a value containing a quote
//!    arrives intact instead of breaking the statement.
//! 7. **The capability and approval declarations are honest** — `ReadFiles` and
//!    no `SystemModification`; `requires_approval() == false`, unlike `git_gh`,
//!    because this opens a file through a library rather than spawning a binary.
//!
//! The fixtures are built with `rusqlite` directly, so what the tool reads is a
//! database a DIFFERENT code path wrote — which is the whole point of a
//! read-only tool.

use crate::brain::tools::error::ToolError;
use crate::brain::tools::sqlite::{DEFAULT_ROWS, MAX_ROWS, SqliteTool};
use crate::brain::tools::r#trait::{Tool, ToolCapability, ToolExecutionContext};
use rusqlite::Connection;
use serde_json::{Value, json};
use std::time::Duration;
use tempfile::TempDir;

fn tool() -> SqliteTool {
    SqliteTool
}

/// A temp directory holding one database with three rows in `notes`.
///
/// Returns the directory too: dropping it deletes the file, so the caller must
/// hold it for the life of the test.
fn fixture() -> (TempDir, String) {
    let dir = tempfile::tempdir().expect("temp dir");
    let path = dir.path().join("test.db");
    let conn = Connection::open(&path).expect("create db");
    conn.execute_batch(
        "CREATE TABLE notes (id INTEGER PRIMARY KEY, body TEXT, score REAL);
         INSERT INTO notes (body, score) VALUES ('first', 1.5);
         INSERT INTO notes (body, score) VALUES ('second', 2.5);
         INSERT INTO notes (body, score) VALUES ('third', NULL);",
    )
    .expect("seed");
    let path_string = path.display().to_string();
    (dir, path_string)
}

/// A context whose working directory is the fixture's directory, so a bare
/// relative filename resolves the way a real session's would.
fn context_in(dir: &TempDir) -> ToolExecutionContext {
    let mut context = ToolExecutionContext::new(uuid::Uuid::new_v4());
    context.working_directory = dir.path().to_path_buf();
    context
}

/// The refusal, asserted to be `InvalidInput` (a model tool-use mistake, not a
/// tool failure) and to NAME the offending keyword so the program can be fixed
/// from the message alone.
fn assert_refused(query: &str, expected_fragment: &str) {
    let input = json!({ "path": "/nonexistent/never-opened.db", "query": query });
    // A `match` rather than `expect_err(&format!(…))`: the latter is
    // `clippy::expect_fun_call`, which `-D warnings` fails the lane on.
    let err = match tool().validate_input(&input) {
        Ok(()) => panic!("expected `{query}` to be refused, but it validated"),
        Err(err) => err,
    };
    assert!(
        matches!(err, ToolError::InvalidInput(_)),
        "a refused sqlite call must be InvalidInput, got {err:?} for `{query}`"
    );
    let message = err.to_string();
    assert!(
        message.contains(expected_fragment),
        "the refusal must name `{expected_fragment}`; got: {message}"
    );
}

/// Runs a query through the real `execute` path and parses the JSON envelope.
async fn run(path: &str, query: &str, params: Option<Value>, ctx: &ToolExecutionContext) -> Value {
    let mut input = json!({ "path": path, "query": query });
    if let Some(p) = params {
        input["params"] = p;
    }
    let result = tool().execute(input, ctx).await.expect("execute");
    assert!(
        result.success,
        "expected success, got error: {:?}",
        result.error
    );
    serde_json::from_str(&result.output).expect("result is a JSON envelope")
}

// ═══════════════════════════════════════════════════════════════════════════
// 1. A read passes, and comes back as JSON keyed by column name
// ═══════════════════════════════════════════════════════════════════════════

#[tokio::test]
async fn a_select_returns_rows_keyed_by_column_name() {
    let (dir, path) = fixture();
    let ctx = context_in(&dir);
    let envelope = run(
        &path,
        "SELECT id, body, score FROM notes ORDER BY id",
        None,
        &ctx,
    )
    .await;

    assert_eq!(
        envelope["row_count"], 3,
        "all three seeded rows must come back: {envelope}"
    );
    assert_eq!(
        envelope["truncated"], false,
        "three rows is under the cap, so nothing was cut: {envelope}"
    );
    assert_eq!(
        envelope["columns"],
        json!(["id", "body", "score"]),
        "columns are reported in statement order: {envelope}"
    );

    let rows = envelope["rows"].as_array().expect("rows array");
    assert_eq!(
        rows[0]["body"], "first",
        "each row is an object keyed by COLUMN NAME, not a positional array — that is what a \
         program indexes into: {envelope}"
    );
    assert_eq!(rows[0]["id"], 1, "an INTEGER column stays a JSON number");
    assert_eq!(
        rows[2]["score"],
        Value::Null,
        "a SQL NULL is JSON null, not the string \"NULL\": {envelope}"
    );
    assert_eq!(
        rows[1]["score"], 2.5,
        "a REAL column stays a JSON float: {envelope}"
    );
}

/// A relative `path` resolves against the working directory, like every other
/// file tool.
#[tokio::test]
async fn a_relative_path_resolves_against_the_working_directory() {
    let (dir, _abs) = fixture();
    let ctx = context_in(&dir);
    let envelope = run("test.db", "SELECT COUNT(*) AS n FROM notes", None, &ctx).await;
    assert_eq!(
        envelope["rows"][0]["n"], 3,
        "a bare filename must resolve against the context's working directory: {envelope}"
    );
}

// ═══════════════════════════════════════════════════════════════════════════
// 2. The keyword gate: every write is refused before a handle opens
// ═══════════════════════════════════════════════════════════════════════════

/// Each mutating verb is refused, and the refusal names it.
///
/// The path in these calls does NOT exist, which is the proof that the gate runs
/// BEFORE anything is opened: an implementation that opened first would report
/// "no database file" instead.
#[test]
fn every_mutating_verb_is_refused_before_the_file_is_opened() {
    for (query, keyword) in [
        ("INSERT INTO notes (body) VALUES ('x')", "INSERT"),
        ("UPDATE notes SET body = 'x'", "UPDATE"),
        ("DELETE FROM notes", "DELETE"),
        ("DROP TABLE notes", "DROP"),
        ("ALTER TABLE notes ADD COLUMN c TEXT", "ALTER"),
        ("CREATE TABLE t (id INTEGER)", "CREATE"),
        ("REPLACE INTO notes (id) VALUES (1)", "REPLACE"),
        ("ATTACH DATABASE 'other.db' AS other", "ATTACH"),
        ("DETACH DATABASE other", "DETACH"),
        ("PRAGMA journal_mode = WAL", "PRAGMA"),
        ("VACUUM", "VACUUM"),
        ("REINDEX", "REINDEX"),
    ] {
        assert_refused(query, keyword);
    }
}

/// `WITH … INSERT` LEADS with an allowed token and still writes.
///
/// This is the case a "check the first word only" implementation misses, and it
/// is why the gate scans every token rather than the head.
#[test]
fn a_cte_that_leads_with_with_and_writes_is_refused() {
    assert_refused(
        "WITH x AS (SELECT 1) INSERT INTO notes (id) VALUES (99)",
        "INSERT",
    );
    assert_refused("WITH x AS (SELECT 1) DELETE FROM notes", "DELETE");
}

/// `EXPLAIN` is allowed, but `EXPLAIN` of a write is not — the plan would still
/// be a plan to write, and the token scan catches it.
#[test]
fn explain_of_a_read_passes_and_explain_of_a_write_is_refused() {
    assert!(
        tool()
            .validate_input(&json!({
                "path": "x.db",
                "query": "EXPLAIN SELECT * FROM notes"
            }))
            .is_ok(),
        "EXPLAIN of a SELECT is a read and must pass"
    );
    assert_refused("EXPLAIN DELETE FROM notes", "DELETE");
}

/// A statement that does not lead with an allowed verb is refused, and the
/// refusal names what it found.
#[test]
fn a_statement_with_a_bad_leading_verb_is_refused() {
    let err = tool()
        .validate_input(&json!({ "path": "x.db", "query": "GRANT ALL ON notes TO bob" }))
        .expect_err("must be refused");
    let message = err.to_string();
    assert!(
        message.contains("GRANT"),
        "the refusal must name the leading verb it found: {message}"
    );
    assert!(
        message.contains("SELECT") && message.contains("WITH") && message.contains("EXPLAIN"),
        "the refusal must name what IS allowed, so the program can be fixed: {message}"
    );
}

// ═══════════════════════════════════════════════════════════════════════════
// 3. A keyword inside a literal or an identifier is DATA, not a verb
// ═══════════════════════════════════════════════════════════════════════════

/// The false positive a naive `contains` check produces.
///
/// A program reading a log table will hit this on its first realistic query, so
/// getting it wrong makes the tool useless rather than merely imperfect.
#[test]
fn a_blocked_keyword_inside_a_string_literal_is_not_refused() {
    for query in [
        "SELECT * FROM notes WHERE body = 'please INSERT nothing'",
        "SELECT * FROM notes WHERE body = 'DROP TABLE'",
        "SELECT 'DELETE FROM notes' AS s",
        // A doubled quote is an escaped quote, not the end of the literal.
        "SELECT * FROM notes WHERE body = 'it''s an UPDATE'",
    ] {
        assert!(
            tool()
                .validate_input(&json!({ "path": "x.db", "query": query }))
                .is_ok(),
            "`{query}` mentions a blocked word as DATA and must be allowed"
        );
    }
}

/// The same rule for quoted identifiers and comments.
#[test]
fn a_blocked_keyword_inside_an_identifier_or_comment_is_not_refused() {
    for query in [
        "SELECT \"drop\" FROM notes",
        "SELECT `insert` FROM notes",
        "SELECT [create] FROM notes",
        "SELECT * FROM notes -- this does not INSERT anything",
        "SELECT * FROM notes /* nor does this DELETE */",
    ] {
        assert!(
            tool()
                .validate_input(&json!({ "path": "x.db", "query": query }))
                .is_ok(),
            "`{query}` mentions a blocked word in an identifier or comment and must be allowed"
        );
    }
}

/// A comment ENDS where it ends, and the statement after it is still scanned.
///
/// Stripping a comment must not swallow the character that follows it. A `--`
/// scan that consumed the newline would eat the `I` of the `INSERT` on the next
/// line and turn it into `NSERT`, which is not on the blocklist — the gate would
/// wave through a write that the same gate refuses when written on one line. The
/// `/* … */` half is the same trap in two characters: stopping on the first `*`
/// of a `**/` terminator leaves `/ DROP TABLE …` as bare text and hides the
/// verb. Both are asserted as REFUSED, because a leak here is silent.
#[test]
fn a_write_after_a_comment_is_still_refused() {
    assert_refused(
        "SELECT 1 -- harmless\nINSERT INTO notes (id) VALUES (1)",
        "INSERT",
    );
    assert_refused("SELECT 1 /* a **/ DROP TABLE notes", "DROP");
}

// ═══════════════════════════════════════════════════════════════════════════
// 4. The row cap, and that it is STATED
// ═══════════════════════════════════════════════════════════════════════════

#[tokio::test]
async fn the_row_cap_truncates_and_says_so() {
    let dir = tempfile::tempdir().expect("temp dir");
    let path = dir.path().join("many.db");
    let conn = Connection::open(&path).expect("create db");
    conn.execute_batch("CREATE TABLE t (id INTEGER PRIMARY KEY);")
        .expect("schema");
    for i in 0..50i64 {
        conn.execute("INSERT INTO t (id) VALUES (?1)", [i])
            .expect("insert");
    }
    let path_string = path.display().to_string();
    let ctx = context_in(&dir);

    let envelope = run(&path_string, "SELECT id FROM t", Some(json!([])), &ctx).await;
    // No `limit` passed, so this is the DEFAULT cap. 50 rows is under it.
    assert_eq!(
        envelope["limit"].as_u64(),
        Some(DEFAULT_ROWS as u64),
        "the default cap is reported"
    );
    assert_eq!(
        envelope["row_count"], 50,
        "50 rows is under the default cap: {envelope}"
    );
    assert_eq!(envelope["truncated"], false);

    // Now ask for fewer than exist: the cut must be stated, not silent.
    let mut input = json!({ "path": &path_string, "query": "SELECT id FROM t", "limit": 5 });
    input["params"] = json!([]);
    let result = tool().execute(input, &ctx).await.expect("execute");
    assert!(
        result.success,
        "the capped read must succeed: {:?}",
        result.error
    );
    let capped: Value = serde_json::from_str(&result.output).expect("envelope");
    assert_eq!(capped["row_count"], 5, "the limit is honoured: {capped}");
    assert_eq!(
        capped["truncated"], true,
        "a program told 5 rows when there were 50 would report a wrong count, so truncation MUST \
         be stated: {capped}"
    );
}

/// `limit` is clamped into `1..=MAX_ROWS`, so a caller cannot ask for the whole
/// table by passing a huge number.
#[test]
fn limit_is_clamped_to_the_hard_ceiling() {
    // A limit above the ceiling still validates — it is clamped, not refused.
    assert!(
        tool()
            .validate_input(&json!({
                "path": "x.db",
                "query": "SELECT 1",
                "limit": MAX_ROWS * 10
            }))
            .is_ok(),
        "an over-large limit is clamped rather than refused"
    );
    assert!(
        tool()
            .validate_input(&json!({ "path": "x.db", "query": "SELECT 1", "limit": 0 }))
            .is_ok(),
        "a zero limit is clamped up to 1 rather than refused"
    );
    // A non-integer is a model mistake and is named as such.
    let err = tool()
        .validate_input(&json!({ "path": "x.db", "query": "SELECT 1", "limit": "ten" }))
        .expect_err("a non-integer limit must be refused");
    assert!(
        err.to_string().contains("limit"),
        "the refusal must name `limit`: {err}"
    );
}

// ═══════════════════════════════════════════════════════════════════════════
// 5. Parameters are BOUND, never interpolated
// ═══════════════════════════════════════════════════════════════════════════

/// The injection test: a value containing a quote arrives intact.
///
/// If parameters were interpolated into the statement text this would either
/// error or match the wrong rows; bound, it is simply a value.
#[tokio::test]
async fn a_bound_parameter_is_passed_through_and_not_interpolated() {
    let (dir, path) = fixture();
    let ctx = context_in(&dir);

    // Seed a row whose body contains a quote AND a SQL keyword.
    let hostile = "it's a 'DROP TABLE notes' attempt";
    {
        let conn = Connection::open(&path).expect("open for seed");
        conn.execute("INSERT INTO notes (body) VALUES (?1)", [hostile])
            .expect("seed hostile row");
    }

    let envelope = run(
        &path,
        "SELECT body FROM notes WHERE body = ?1",
        Some(json!([hostile])),
        &ctx,
    )
    .await;

    assert_eq!(
        envelope["row_count"], 1,
        "the bound value must match the row it was written as — interpolation would have broken \
         the statement or matched nothing: {envelope}"
    );
    assert_eq!(
        envelope["rows"][0]["body"], hostile,
        "the value comes back byte-for-byte: {envelope}"
    );
    // And the table is still there: nothing was executed as SQL.
    let count = run(&path, "SELECT COUNT(*) AS n FROM notes", None, &ctx).await;
    assert_eq!(
        count["rows"][0]["n"], 4,
        "the table must still hold all four rows — a leaked `DROP TABLE` would show here: {count}"
    );
}

/// A non-scalar parameter is refused rather than coerced.
#[test]
fn a_non_scalar_parameter_is_refused() {
    let err = tool()
        .validate_input(&json!({
            "path": "x.db",
            "query": "SELECT * FROM notes WHERE body = ?1",
            "params": [{"nested": "object"}]
        }))
        .expect_err("an object parameter must be refused");
    assert!(matches!(err, ToolError::InvalidInput(_)), "got {err:?}");
    assert!(
        err.to_string().contains("params[0]"),
        "the refusal must name the offending index: {err}"
    );

    let err = tool()
        .validate_input(&json!({ "path": "x.db", "query": "SELECT 1", "params": "not-an-array" }))
        .expect_err("a non-array params must be refused");
    assert!(
        err.to_string().contains("ARRAY"),
        "the refusal must say params is an array: {err}"
    );
}

/// A JSON bool has no SQLite type, so it binds as 1/0 — the engine's own
/// mapping — rather than being refused.
#[tokio::test]
async fn a_bool_parameter_binds_as_an_integer() {
    let (dir, path) = fixture();
    let ctx = context_in(&dir);
    let envelope = run(&path, "SELECT ?1 AS flag", Some(json!([true])), &ctx).await;
    assert_eq!(
        envelope["rows"][0]["flag"], 1,
        "a bool binds as 1, matching SQLite's own type system: {envelope}"
    );
}

// ═══════════════════════════════════════════════════════════════════════════
// 6. Failures are clean messages, never a panic
// ═══════════════════════════════════════════════════════════════════════════

#[tokio::test]
async fn a_missing_file_is_a_clean_error_not_a_panic() {
    let dir = tempfile::tempdir().expect("temp dir");
    let ctx = context_in(&dir);
    let result = tool()
        .execute(
            json!({ "path": "does-not-exist.db", "query": "SELECT 1" }),
            &ctx,
        )
        .await
        .expect("execute must not panic or error the tool itself");

    assert!(!result.success, "a missing file is a failure result");
    let message = result.error.unwrap_or_default();
    assert!(
        message.contains("no database file"),
        "the message must say the file is absent rather than echoing the engine's opaque \
         'unable to open database file': {message}"
    );
    assert!(
        message.contains("does-not-exist.db"),
        "the message must name the path the model gave: {message}"
    );
}

#[tokio::test]
async fn a_directory_path_is_a_clean_error() {
    let dir = tempfile::tempdir().expect("temp dir");
    let ctx = context_in(&dir);
    let result = tool()
        .execute(json!({ "path": ".", "query": "SELECT 1" }), &ctx)
        .await
        .expect("execute must not panic");
    assert!(!result.success);
    assert!(
        result.error.unwrap_or_default().contains("directory"),
        "a directory must be named as such, not reported as a corrupt database"
    );
}

/// A syntax error in the statement is reported with SQLite's own message, so the
/// model can fix the SQL.
#[tokio::test]
async fn a_malformed_statement_reports_the_engine_message() {
    let (dir, path) = fixture();
    let ctx = context_in(&dir);
    let result = tool()
        .execute(
            json!({ "path": &path, "query": "SELECT * FROM no_such_table" }),
            &ctx,
        )
        .await
        .expect("execute must not panic");
    assert!(!result.success);
    let message = result.error.unwrap_or_default();
    assert!(
        message.contains("no_such_table"),
        "the engine's message names the missing table; keep it: {message}"
    );
}

/// An empty or missing required field is refused with the fix named.
#[test]
fn required_fields_are_validated() {
    for input in [
        json!({ "query": "SELECT 1" }),
        json!({ "path": "x.db" }),
        json!({ "path": "   ", "query": "SELECT 1" }),
        json!({ "path": "x.db", "query": "  " }),
    ] {
        let err = match tool().validate_input(&input) {
            Ok(()) => panic!("`{input}` must be refused, but it validated"),
            Err(err) => err,
        };
        assert!(matches!(err, ToolError::InvalidInput(_)), "got {err:?}");
    }
}

// ═══════════════════════════════════════════════════════════════════════════
// 7. The declarations are honest
// ═══════════════════════════════════════════════════════════════════════════

/// `ReadFiles` only — and specifically NOT `SystemModification`.
///
/// A tool that cannot write must not claim it can: `plan_gate` reasons about
/// read-only from these flags, so an over-claim would make that reasoning a lie
/// in the permissive direction.
#[test]
fn capabilities_are_read_only_and_never_system_modification() {
    let caps = tool().capabilities();
    assert!(
        caps.contains(&ToolCapability::ReadFiles),
        "sqlite reads a file: {caps:?}"
    );
    assert!(
        !caps.contains(&ToolCapability::SystemModification),
        "sqlite cannot modify the system — the READ_ONLY open flag and the keyword gate are what \
         make that true: {caps:?}"
    );
    assert!(
        !caps.contains(&ToolCapability::WriteFiles),
        "sqlite never writes a file: {caps:?}"
    );
    assert!(
        !caps.contains(&ToolCapability::ExecuteShell),
        "sqlite spawns no process: {caps:?}"
    );
}

/// `requires_approval()` is `false`, and the hints agree — the divergence from
/// `git_gh`, pinned so a future "consistency" edit has to argue with a test.
#[test]
fn approval_is_not_required_and_the_hints_say_read_only() {
    assert!(
        !tool().requires_approval(),
        "sqlite opens a file read-only through a library rather than spawning a binary, so a \
         prompt could never change the outcome — and inside run_code it is a prompt the program \
         cannot answer, which would make the binding dead rather than safe"
    );
    let hints = tool().hints();
    assert!(hints.read_only, "the READ_ONLY flag is the guarantee");
    assert!(!hints.destructive, "a read is not destructive");
    assert!(hints.idempotent, "two SELECTs change nothing");
    assert!(
        !hints.open_world,
        "it reads one local file and reaches no network and no external entity"
    );
}

/// The schema is the contract the model reads, so the pieces that matter are
/// pinned: both required fields, and a `limit` that states its cap.
#[test]
fn the_schema_names_both_required_fields_and_the_limit() {
    let schema = tool().input_schema();
    let required: Vec<&str> = schema["required"]
        .as_array()
        .expect("required array")
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert!(
        required.contains(&"path") && required.contains(&"query"),
        "both `path` and `query` are required: {required:?}"
    );
    assert!(
        schema["properties"]["limit"].is_object(),
        "`limit` is advertised: {schema}"
    );
    assert_eq!(tool().name(), "sqlite");
}

// ═══════════════════════════════════════════════════════════════════════════
// The deadline is enforced INSIDE the engine, not by walking away
// ═══════════════════════════════════════════════════════════════════════════

/// The budget must stop the statement, not merely stop waiting for it.
///
/// This calls `run_query` directly, so the async `timeout` in `execute` is out
/// of the picture entirely: the only thing that can end this query is SQLite's
/// own `progress_handler`. Unbounded, the statement generates 50 million rows
/// and takes ~18s, so a regression here does not fail politely — it hangs until
/// the test harness kills it, which is the loudest possible signal.
#[test]
fn the_engine_interrupts_a_query_that_overruns_its_budget() {
    use crate::brain::tools::sqlite::{BUDGET_SENTINEL, parse, run_query};

    let (dir, path) = fixture();
    let input = json!({
        "path": path,
        "query": "WITH RECURSIVE c(x) AS (SELECT 1 UNION ALL SELECT x+1 FROM c WHERE x < 50000000) \
                  SELECT count(*) FROM c"
    });
    let parsed = parse(&input).expect("the recursive read validates");

    let started = std::time::Instant::now();
    let outcome = run_query(
        parsed,
        std::path::Path::new(&path),
        Duration::from_millis(100),
    );
    let elapsed = started.elapsed();

    assert_eq!(
        outcome,
        Err(BUDGET_SENTINEL.to_string()),
        "the overrun must be reported as the budget sentinel, not as a syntax error"
    );
    assert!(
        elapsed < Duration::from_secs(5),
        "the statement must be interrupted near its budget, not left to finish; took {elapsed:?}"
    );
    drop(dir);
}

/// A query that finishes inside its budget is untouched by the handler.
///
/// The complement of the test above: installing a deadline must not cost a
/// normal read its result. Without this, an interrupt that fired too eagerly
/// would still pass the overrun test.
#[test]
fn a_query_within_its_budget_still_returns_rows() {
    use crate::brain::tools::sqlite::{parse, run_query};

    let (dir, path) = fixture();
    let input = json!({ "path": path, "query": "SELECT id, body FROM notes ORDER BY id" });
    let parsed = parse(&input).expect("validates");

    let out = run_query(parsed, std::path::Path::new(&path), Duration::from_secs(30))
        .expect("a fast read must succeed");
    let envelope: Value = serde_json::from_str(&out).expect("JSON envelope");
    assert_eq!(
        envelope["row_count"], 3,
        "all three fixture rows: {envelope}"
    );
    drop(dir);
}
