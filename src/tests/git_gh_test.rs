//! `git_gh` — the argv contract, the read-only blocklist, and the capability
//! declaration.
//!
//! What these tests are FOR, in one sentence each:
//!
//! 1. **Argv, never a shell line** — `args` must be an ARRAY of strings, and a
//!    single string is refused. This is the property that makes the tool safe
//!    to expose to a program: nothing is interpolated, globbed or re-parsed.
//! 2. **The blocklist actually blocks** — a sample of mutating `git` and `gh`
//!    verbs is refused, and the reads beside them pass. Both directions are
//!    asserted, because a blocklist that refuses everything is as useless as one
//!    that refuses nothing, and only the pair proves the boundary is WHERE it
//!    claims to be.
//! 3. **The conditional verbs are split correctly** — `git branch -a` (read)
//!    passes while `git branch new` (write) is refused, for all six conditional
//!    subcommands. These are the entries a blocklist alone cannot express.
//! 4. **`gh api` is method-aware** — GET/HEAD/OPTIONS pass, POST (explicit or
//!    implied by a field flag) is refused.
//! 5. **The capability declaration is honest** — `ExecuteShell` + `Network`, and
//!    deliberately NO `SystemModification`. A tool that cannot change the repo
//!    must not claim it can, or `plan_gate`'s read-only reasoning becomes a lie.
//! 6. **The blocklist is sorted and duplicate-free** — so a hand-added entry
//!    lands where a reader can see it.
//!
//! Almost nothing here spawns a process. Every refusal happens in
//! `validate_input`, before anything runs, so the blocklist tests need no `git`
//! or `gh` binary at all — which is what makes them reliable on a CI box that
//! has neither. The one `execute` test asserts that a blocked call errors
//! WITHOUT spawning.

use crate::brain::tools::error::ToolError;
use crate::brain::tools::git_gh::{GIT_GH_TIMEOUT_SECS, GitGhTool};
use crate::brain::tools::r#trait::{Tool, ToolCapability};
use serde_json::json;

fn tool() -> GitGhTool {
    GitGhTool
}

/// `validate_input` is the gate every refusal goes through.
fn validate(input: serde_json::Value) -> Result<(), ToolError> {
    tool().validate_input(&input)
}

/// Asserts a call is REFUSED as invalid input, and that the message names the
/// blocked verb so the model can see what to change.
fn assert_refused(input: serde_json::Value, expected_fragment: &str) {
    let err = validate(input.clone()).expect_err(&format!(
        "expected `{input}` to be refused, but it validated"
    ));
    assert!(
        matches!(err, ToolError::InvalidInput(_)),
        "a refused git_gh call must be InvalidInput (a model tool-use mistake, not a tool \
         failure), got {err:?} for {input}"
    );
    let message = err.to_string();
    assert!(
        message.contains(expected_fragment),
        "the refusal must name `{expected_fragment}` so the program can be fixed; got: {message}"
    );
}

/// Asserts a call is ACCEPTED. Never executes, so no binary is needed.
fn assert_accepted(input: serde_json::Value) {
    if let Err(e) = validate(input.clone()) {
        panic!("expected `{input}` to pass validation, got: {e}");
    }
}

// ═══════════════════════════════════════════════════════════════════════════
// 1. Argv, never a shell line
// ═══════════════════════════════════════════════════════════════════════════

/// The identity and schema: one tool, one binary per call, argv only.
#[test]
fn the_tool_is_named_git_gh_and_takes_a_binary_plus_argv() {
    assert_eq!(
        tool().name(),
        "git_gh",
        "the bound function name, the tool name and the catalog entry must all be `git_gh`"
    );

    let schema = tool().input_schema();
    let required: Vec<&str> = schema["required"]
        .as_array()
        .expect("the schema must declare `required`")
        .iter()
        .filter_map(|v| v.as_str())
        .collect();
    assert_eq!(
        required,
        vec!["tool", "args"],
        "`tool` and `args` are both mandatory: a call without either cannot express what to run"
    );

    // `tool` is an enum of exactly the two binaries. A third value would be a
    // way to reach a program this tool was never meant to spawn.
    let tool_enum: Vec<&str> = schema["properties"]["tool"]["enum"]
        .as_array()
        .expect("`tool` must be an enum, not a free string")
        .iter()
        .filter_map(|v| v.as_str())
        .collect();
    assert_eq!(
        tool_enum,
        vec!["git", "gh"],
        "the binary is an enum of exactly git and gh — nothing else is reachable"
    );

    // `args` is an ARRAY OF STRINGS. This is the whole no-shell property.
    assert_eq!(
        schema["properties"]["args"]["type"], "array",
        "`args` must be an array: a single command-line string would have to be parsed, and \
         parsing is where injection lives"
    );
    assert_eq!(
        schema["properties"]["args"]["items"]["type"], "string",
        "every argv element must be a string — the process receives them verbatim"
    );
}

/// A single string instead of an array is refused, and the message says why.
///
/// The mutant this kills: `args` accepted as `"log -n 5"`, which would then have
/// to be split — and every shell-splitting rule is a bug waiting to be a
/// vulnerability. The refusal must teach the shape rather than just reject.
#[test]
fn a_command_line_string_is_refused_in_favour_of_an_array() {
    let err = validate(json!({"tool": "git", "args": "log -n 5"}))
        .expect_err("a bare command-line string must be refused");
    let message = err.to_string();
    assert!(
        message.contains("ARRAY") || message.contains("array"),
        "the refusal must say `args` is an array, so the model fixes the shape instead of \
         retrying the same call: {message}"
    );
    // The positive control: the array form of the SAME call is accepted, so the
    // refusal is about the shape and not about `git log`.
    assert_accepted(json!({"tool": "git", "args": ["log", "-n", "5"]}));
}

/// Missing or malformed top-level fields are refused individually.
#[test]
fn the_input_shape_is_enforced_field_by_field() {
    // Not an object at all.
    assert!(matches!(
        validate(json!("git log")),
        Err(ToolError::InvalidInput(_))
    ));
    // No `tool`.
    assert!(matches!(
        validate(json!({"args": ["log"]})),
        Err(ToolError::InvalidInput(_))
    ));
    // No `args`.
    assert!(matches!(
        validate(json!({"tool": "git"})),
        Err(ToolError::InvalidInput(_))
    ));
    // Empty argv: a binary with no arguments is never a useful inspection and is
    // almost always a model mistake, so it is refused with the shape to use.
    let err =
        validate(json!({"tool": "git", "args": []})).expect_err("an empty argv must be refused");
    assert!(
        err.to_string().contains("empty"),
        "the refusal must say the argv is empty: {err}"
    );
}

/// A third binary is refused, and the message says only two are reachable.
#[test]
fn only_git_and_gh_are_reachable() {
    for other in ["bash", "sh", "curl", "python", "rm", "GIT"] {
        let err = validate(json!({"tool": other, "args": ["log"]}))
            .expect_err(&format!("`{other}` must not be a reachable binary"));
        let message = err.to_string();
        assert!(
            message.contains("git") && message.contains("gh"),
            "the refusal must name the two allowed binaries: {message}"
        );
    }
}

/// A non-string argv element is refused rather than coerced.
///
/// A number or a nested array would have to be stringified, and every silent
/// coercion is a chance to pass something the tool did not intend. Refusing
/// keeps the argv exactly what the program wrote.
#[test]
fn non_string_argv_elements_are_refused_not_coerced() {
    for bad in [
        json!({"tool": "git", "args": ["log", 5]}),
        json!({"tool": "git", "args": ["log", ["-n"]]}),
        json!({"tool": "git", "args": ["log", null]}),
    ] {
        let err = validate(bad.clone()).expect_err(&format!("{bad} must be refused"));
        assert!(
            err.to_string().contains("string"),
            "the refusal must say every element is a string: {err}"
        );
    }
}

/// A NUL byte cannot be a process argument, so it is refused with that reason.
#[test]
fn a_nul_byte_in_an_argument_is_refused() {
    let err = validate(json!({"tool": "git", "args": ["log\0--exec=evil"]}))
        .expect_err("a NUL byte must be refused");
    assert!(
        err.to_string().contains("NUL"),
        "the refusal must name the NUL byte as the problem: {err}"
    );
}

/// `cwd` must be a string when present, and is optional.
#[test]
fn cwd_is_optional_but_must_be_a_string() {
    assert_accepted(json!({"tool": "git", "args": ["status"]}));
    assert_accepted(json!({"tool": "git", "args": ["status"], "cwd": "/tmp"}));
    assert_accepted(json!({"tool": "git", "args": ["status"], "cwd": null}));
    assert!(matches!(
        validate(json!({"tool": "git", "args": ["status"], "cwd": 5})),
        Err(ToolError::InvalidInput(_))
    ));
}

// ═══════════════════════════════════════════════════════════════════════════
// 2. The blocklist blocks — both directions
// ═══════════════════════════════════════════════════════════════════════════

/// Mutating `git` subcommands are refused, and the read beside each one passes.
///
/// Each pair is chosen so the two share a verb family: refusing `git push` while
/// allowing `git log` proves the blocklist keys on the subcommand and not on
/// some coarser heuristic.
#[test]
fn mutating_git_subcommands_are_refused_and_reads_pass() {
    for (blocked, argv) in [
        ("git push", vec!["push", "origin", "main"]),
        ("git commit", vec!["commit", "-m", "x"]),
        ("git checkout", vec!["checkout", "main"]),
        ("git reset", vec!["reset", "--hard", "HEAD~1"]),
        ("git rebase", vec!["rebase", "-i", "HEAD~3"]),
        ("git stash", vec!["stash", "push"]),
        ("git tag", vec!["tag", "v1.0.0"]),
        ("git rm", vec!["rm", "file.txt"]),
        ("git clean", vec!["clean", "-fdx"]),
        ("git merge", vec!["merge", "feature"]),
        ("git revert", vec!["revert", "HEAD"]),
        (
            "git update-ref",
            vec!["update-ref", "refs/heads/main", "abc"],
        ),
        ("git filter-branch", vec!["filter-branch", "--all"]),
        ("git fetch", vec!["fetch", "origin"]),
        ("git pull", vec!["pull", "origin", "main"]),
        ("git clone", vec!["clone", "https://example.com/r.git"]),
        ("git init", vec!["init"]),
        ("git gc", vec!["gc", "--prune=now"]),
    ] {
        assert_refused(json!({"tool": "git", "args": argv}), blocked);
    }

    // The read counterparts, each one step away from a blocked verb.
    for argv in [
        vec!["log", "-n", "5"],
        vec!["diff", "HEAD~1"],
        vec!["show", "HEAD"],
        vec!["status", "--short"],
        vec!["blame", "src/lib.rs"],
        vec!["describe", "--tags"],
        vec!["rev-parse", "HEAD"],
        vec!["ls-files"],
        vec!["shortlog", "-sn"],
        vec!["cat-file", "-p", "HEAD"],
    ] {
        assert_accepted(json!({"tool": "git", "args": argv}));
    }
}

/// Mutating `gh` verbs are refused, and the reads beside them pass.
#[test]
fn mutating_gh_verbs_are_refused_and_reads_pass() {
    for (blocked, argv) in [
        ("gh pr merge", vec!["pr", "merge", "5"]),
        ("gh pr create", vec!["pr", "create", "--title", "x"]),
        ("gh pr close", vec!["pr", "close", "5"]),
        ("gh issue create", vec!["issue", "create", "--title", "x"]),
        ("gh issue close", vec!["issue", "close", "5"]),
        ("gh release create", vec!["release", "create", "v1"]),
        (
            "gh release upload",
            vec!["release", "upload", "v1", "f.zip"],
        ),
        ("gh repo delete", vec!["repo", "delete", "o/r"]),
        ("gh repo create", vec!["repo", "create", "r"]),
        ("gh secret set", vec!["secret", "set", "K"]),
        ("gh workflow run", vec!["workflow", "run", "ci.yml"]),
        ("gh auth login", vec!["auth", "login"]),
        // Printing a credential is exfiltration, not inspection.
        ("gh auth token", vec!["auth", "token"]),
        ("gh gist create", vec!["gist", "create", "f.txt"]),
        ("gh alias set", vec!["alias", "set", "x", "pr list"]),
    ] {
        assert_refused(json!({"tool": "gh", "args": argv}), blocked);
    }

    for argv in [
        vec!["pr", "view", "5"],
        vec!["pr", "list"],
        vec!["pr", "diff", "5"],
        vec!["pr", "checks", "5"],
        vec!["issue", "view", "5"],
        vec!["issue", "list"],
        vec!["repo", "view"],
        vec!["release", "list"],
        vec!["run", "list"],
        vec!["run", "view", "123"],
        vec!["search", "issues", "bug"],
        vec!["status"],
    ] {
        assert_accepted(json!({"tool": "gh", "args": argv}));
    }
}

/// `gh browse` is refused whatever follows it: it launches a browser.
#[test]
fn gh_browse_is_refused_as_a_group() {
    for argv in [
        vec!["browse"],
        vec!["browse", "src/lib.rs"],
        vec!["browse", "--no-browser"],
    ] {
        assert_refused(json!({"tool": "gh", "args": argv}), "gh browse");
    }
}

// ═══════════════════════════════════════════════════════════════════════════
// 3. The conditional verbs: read form passes, write form is refused
// ═══════════════════════════════════════════════════════════════════════════

/// `git branch`, `remote`, `reflog`, `submodule`, `worktree` and `config` are
/// split into their read and write forms.
///
/// A flat blocklist cannot express these: `git branch -a` is a read and `git
/// branch new` is a write, same subcommand. Each row below is (allowed argv,
/// refused argv) for one conditional verb.
#[test]
fn conditional_git_verbs_split_read_from_write() {
    let cases: Vec<(Vec<&str>, Vec<&str>)> = vec![
        // branch: listing is read; any positional creates/renames, and the
        // delete/move/copy/force/upstream flags write.
        (vec!["branch", "-a"], vec!["branch", "new-branch"]),
        (vec!["branch", "--list"], vec!["branch", "-d", "old"]),
        (vec!["branch", "-v"], vec!["branch", "-m", "a", "b"]),
        (vec!["branch"], vec!["branch", "-f", "main", "HEAD~1"]),
        // remote: `-v` lists; every mutating sub-subcommand writes.
        (vec!["remote", "-v"], vec!["remote", "add", "up", "url"]),
        (vec!["remote"], vec!["remote", "remove", "up"]),
        (
            vec!["remote", "show", "origin"],
            vec!["remote", "set-url", "origin", "u"],
        ),
        (
            vec!["remote", "show", "origin"],
            vec!["remote", "prune", "origin"],
        ),
        // reflog: listing is read; expire/delete/drop rewrite history.
        (vec!["reflog"], vec!["reflog", "expire", "--all"]),
        (vec!["reflog", "show"], vec!["reflog", "delete", "HEAD@{1}"]),
        // submodule: status is read; add/update/init/deinit write.
        (vec!["submodule", "status"], vec!["submodule", "add", "url"]),
        (
            vec!["submodule", "status"],
            vec!["submodule", "update", "--init"],
        ),
        (
            vec!["submodule", "status"],
            vec!["submodule", "deinit", "-f", "x"],
        ),
        // worktree: list is read; add/remove/move/prune/repair/lock write.
        (vec!["worktree", "list"], vec!["worktree", "add", "/tmp/wt"]),
        (
            vec!["worktree", "list"],
            vec!["worktree", "remove", "/tmp/wt"],
        ),
        (vec!["worktree", "list"], vec!["worktree", "prune"]),
        // config: only the explicit read verbs pass; `git config k v` writes.
        (
            vec!["config", "--get", "user.name"],
            vec!["config", "user.name", "bob"],
        ),
        (
            vec!["config", "--list"],
            vec!["config", "--unset", "user.name"],
        ),
        (vec!["config", "-l"], vec!["config", "alias.st", "status"]),
    ];

    for (allowed, refused) in cases {
        let allowed_json = json!({"tool": "git", "args": allowed});
        if let Err(e) = validate(allowed_json.clone()) {
            panic!(
                "`git {}` is a READ form and must pass, got: {e}",
                allowed.join(" ")
            );
        }
        let refused_json = json!({"tool": "git", "args": refused});
        assert!(
            matches!(
                validate(refused_json.clone()),
                Err(ToolError::InvalidInput(_))
            ),
            "`git {}` is a WRITE form and must be refused",
            refused.join(" ")
        );
    }
}

/// Global `git` options before the subcommand do not smuggle a blocked verb
/// past the check, and do not hide a read either.
///
/// `git -C /tmp push` must still be refused: the check skips global options (and
/// the value of the ones that take one) to FIND the subcommand, so an attacker
/// cannot prefix `-C .` to a mutating verb.
#[test]
fn global_git_options_do_not_hide_the_subcommand() {
    assert_refused(
        json!({"tool": "git", "args": ["-C", "/tmp", "push", "origin"]}),
        "git push",
    );
    assert_refused(
        json!({"tool": "git", "args": ["--git-dir", "/tmp/.git", "commit", "-m", "x"]}),
        "git commit",
    );
    assert_refused(
        json!({"tool": "git", "args": ["-c", "core.pager=less", "checkout", "main"]}),
        "git checkout",
    );
    // And the read form with a global option still passes.
    assert_accepted(json!({"tool": "git", "args": ["-C", "/tmp", "log", "-n", "1"]}));
}

// ═══════════════════════════════════════════════════════════════════════════
// 4. `gh api` is method-aware
// ═══════════════════════════════════════════════════════════════════════════

/// `gh api` passes for GET/HEAD/OPTIONS and is refused for anything else —
/// including when the mutating method is IMPLIED by a field flag.
///
/// `gh api -f title=x` sends a POST even with no `-X`, so refusing only on an
/// explicit `-X POST` would leave the obvious write wide open.
#[test]
fn gh_api_is_read_only_by_method() {
    // Reads, with and without an explicit method.
    assert_accepted(json!({"tool": "gh", "args": ["api", "/repos/o/r"]}));
    assert_accepted(json!({"tool": "gh", "args": ["api", "-X", "GET", "/repos/o/r"]}));
    assert_accepted(json!({"tool": "gh", "args": ["api", "--method", "GET", "/repos/o/r"]}));
    assert_accepted(json!({"tool": "gh", "args": ["api", "--method=GET", "/repos/o/r"]}));
    assert_accepted(json!({"tool": "gh", "args": ["api", "-X", "HEAD", "/repos/o/r"]}));
    assert_accepted(json!({"tool": "gh", "args": ["api", "-X", "OPTIONS", "/repos/o/r"]}));
    // Lowercase is the same method; refusing it would be a confusing bug.
    assert_accepted(json!({"tool": "gh", "args": ["api", "-X", "get", "/repos/o/r"]}));

    // Writes, each refused.
    for (fragment, argv) in [
        (
            "gh api -X POST",
            vec!["api", "-X", "POST", "/repos/o/r/issues"],
        ),
        (
            "gh api -X DELETE",
            vec!["api", "-X", "DELETE", "/repos/o/r"],
        ),
        (
            "gh api -X PATCH",
            vec!["api", "--method", "PATCH", "/repos/o/r"],
        ),
        ("gh api -X PUT", vec!["api", "--method=PUT", "/repos/o/r"]),
    ] {
        assert_refused(json!({"tool": "gh", "args": argv}), fragment);
    }

    // A field flag implies POST, so it is refused even with no `-X`.
    for argv in [
        vec!["api", "-f", "title=bug", "/repos/o/r/issues"],
        vec!["api", "--raw-field", "title=bug", "/repos/o/r/issues"],
        vec!["api", "-F", "body=@f.txt", "/repos/o/r/issues"],
        vec!["api", "--field", "title=bug", "/repos/o/r/issues"],
        vec!["api", "--input", "payload.json", "/repos/o/r/issues"],
    ] {
        assert!(matches!(
            validate(json!({"tool": "gh", "args": argv})),
            Err(ToolError::InvalidInput(_))
        ));
    }
}

// ═══════════════════════════════════════════════════════════════════════════
// 5. The capability and hint declaration is honest
// ═══════════════════════════════════════════════════════════════════════════

/// `ExecuteShell` + `Network`, and deliberately NOT `SystemModification`.
///
/// This is the declaration `plan_gate` reasons from. `bash` declares all three
/// because it can do all three; `git_gh` spawns a process and can reach the
/// network (`gh` is API-only, `git ls-remote` is a remote read), but with the
/// blocklist it cannot change the repo, index, tree or a remote — so claiming
/// `SystemModification` would be the exact dishonesty #1127 fixed.
#[test]
fn the_capabilities_are_shell_and_network_and_not_system_modification() {
    let caps = tool().capabilities();
    assert!(
        caps.contains(&ToolCapability::ExecuteShell),
        "git_gh spawns a process, so it must declare ExecuteShell — understating a capability \
         is how a gate lets a shell through: {caps:?}"
    );
    assert!(
        caps.contains(&ToolCapability::Network),
        "`gh` is API-only and `git ls-remote` is a remote read, so Network must be declared: \
         {caps:?}"
    );
    assert!(
        !caps.contains(&ToolCapability::SystemModification),
        "git_gh must NOT declare SystemModification: the blocklist means it cannot change the \
         repo, index, tree or a remote, and a capability the tool cannot exercise makes \
         plan_gate's read-only reasoning a lie: {caps:?}"
    );
    // Not a file writer either: it never opens a file, it only reads through the
    // binaries' stdout.
    assert!(
        !caps.contains(&ToolCapability::WriteFiles),
        "git_gh writes no files itself: {caps:?}"
    );
    assert!(
        !caps.contains(&ToolCapability::PlanManagement),
        "git_gh has no plan surface: {caps:?}"
    );
    assert_eq!(
        caps.len(),
        2,
        "exactly two capabilities, so a future addition is a visible edit: {caps:?}"
    );
}

/// The hints: read-only and idempotent, not destructive, open-world.
///
/// `read_only: true` is honest BECAUSE the blocklist is what makes it true, and
/// the blocklist tests above are what keep it true. `plan_gate` keys its strip on
/// this hint, so a wrong value here silently disables a gate.
#[test]
fn the_hints_claim_read_only_because_the_blocklist_makes_it_true() {
    let hints = tool().hints();
    assert!(
        hints.read_only,
        "git_gh is read-only: the blocklist refuses every mutating verb, so a read_only hint \
         agrees with the behaviour"
    );
    assert!(
        !hints.destructive,
        "git_gh removes nothing — a destructive hint would be wrong in the other direction"
    );
    assert!(
        hints.idempotent,
        "two `git log` calls change nothing, so the same arguments have no extra effect"
    );
    assert!(
        hints.open_world,
        "a `gh` call reaches the GitHub API, which is an open world of external entities"
    );
}

/// Approval is required, matching `bash`'s stance that executing an external
/// binary always asks.
///
/// This is also what makes the ALWAYS-BOUND placement safe: `execute_bound`
/// refuses a `git_gh` call unless the run is already approved, so binding it in
/// every context does not mean granting it in every context.
#[test]
fn executing_an_external_binary_requires_approval() {
    assert!(
        tool().requires_approval(),
        "git_gh spawns an external binary, so it must require approval exactly as bash does"
    );
}

/// The description teaches the model the contract: argv, read-only, and where
/// mutating verbs live instead.
#[test]
fn the_description_states_the_argv_contract_and_the_blocklist() {
    let tool = tool();
    let description = tool.description();
    for needle in ["tool", "args", "git", "gh", "read-only", "approval"] {
        assert!(
            description.contains(needle),
            "the description must mention `{needle}` so the model can call the tool correctly \
             on the first try: {description}"
        );
    }
    // The model must be told where a mutating verb GOES, or it will retry the
    // same blocked call with different words.
    assert!(
        description.contains("bash"),
        "the description must point mutating verbs at `bash`, where the owner's approval flow \
         applies to the exact command: {description}"
    );
}

// ═══════════════════════════════════════════════════════════════════════════
// 6. `execute` re-checks, and the timeout is its own budget
// ═══════════════════════════════════════════════════════════════════════════

/// `execute` refuses a blocked call WITHOUT spawning anything.
///
/// `execute` must not trust that the caller ran `validate_input`: a direct
/// caller, or a bound call that skipped the schema, still has to hit the gate.
/// The assertion is that it returns `InvalidInput` — which can only come from
/// the check, because a spawned `git push` would return a `ToolResult`, not an
/// error. That is what makes this test safe on a box with no `git`.
#[tokio::test]
async fn execute_re_checks_the_blocklist_before_spawning() {
    use crate::brain::tools::r#trait::ToolExecutionContext;

    let context = ToolExecutionContext::new(uuid::Uuid::new_v4());
    let err = tool()
        .execute(
            json!({"tool": "git", "args": ["push", "origin", "main"]}),
            &context,
        )
        .await
        .expect_err("execute must refuse a blocked call even if validate_input was skipped");
    assert!(
        matches!(err, ToolError::InvalidInput(_)),
        "the refusal must come from the blocklist check (InvalidInput), not from a spawned \
         process: {err:?}"
    );
    assert!(
        err.to_string().contains("git push"),
        "the refusal must name the blocked verb: {err}"
    );
}

/// The timeout is a per-invocation budget, distinct from the program's.
///
/// A `git log` that hangs must not eat the whole `run_code` budget, so this tool
/// carries its own cap. Pinned as a constant so a change is a visible edit.
#[test]
fn the_timeout_is_its_own_per_invocation_budget() {
    assert_eq!(
        GIT_GH_TIMEOUT_SECS, 30,
        "one git/gh invocation is capped at 30s; this is separate from \
         `[agent] codemode_timeout_secs`, which budgets the whole program"
    );
    assert!(
        GIT_GH_TIMEOUT_SECS > 0,
        "a zero timeout would make every call fail immediately"
    );
}
