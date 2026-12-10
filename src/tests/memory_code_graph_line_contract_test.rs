//! The line contract of the external code index's call graph (#489).
//!
//! `index_search` with `scope="files"` is the sanctioned answer path for
//! "who calls X", so a call edge's line is consumed as a citation by whatever
//! lane reads it. These tests pin that contract: an edge reports the **1-based**
//! line holding the **callee expression itself**, not the line where the call's
//! enclosing expression happens to start.
//!
//! Why the distinction is load-bearing for a method chain: tree-sitter starts a
//! chain's `call_expression` at the *receiver*, so every link of
//! `raw.trim().trim_matches(..).trim()` shares one start position. Reporting
//! that position puts every link on the receiver's line and collapses
//! same-name links into duplicate rows — the two symptoms #489 reports.

#![cfg(feature = "code-graph")]

use crate::memory::symbol_extractor::{CallEdge, SymbolExtractor};
use std::path::PathBuf;

/// A four-link method chain, mirroring the real defect at `context.rs:107`
/// (`trim`, `trim_matches`, `trim_matches`, `trim`). The first and last links
/// share a method name, so a chain-head line collapses three `trim` edges onto
/// a single line and the table gains two duplicate rows.
///
/// Line layout, 1-based — the assertions below depend on it:
/// ```text
/// 1  fn caller() {
/// 2      let raw = "  x  ";
/// 3      let out = raw
/// 4          .trim()
/// 5          .trim_matches('"')
/// 6          .trim_matches(' ')
/// 7          .trim();
/// 8      out
/// 9  }
/// ```
const CHAINED: &str = r#"fn caller() {
    let raw = "  x  ";
    let out = raw
        .trim()
        .trim_matches('"')
        .trim_matches(' ')
        .trim();
    out
}
"#;

/// Every call edge for one source body, as `(callee, line)` sorted for
/// comparison. Ordering is the extractor's walk order, which is not part of the
/// contract under test.
fn edges(source: &str) -> Vec<(String, usize)> {
    let mut extractor = SymbolExtractor::new().expect("extractor");
    let (_symbols, edges) = extractor
        .extract(&PathBuf::from("fixture.rs"), source)
        .expect("extract");
    let mut pairs: Vec<(String, usize)> = edges
        .into_iter()
        .map(|CallEdge { callee, line, .. }| (callee, line))
        .collect();
    pairs.sort();
    pairs
}

#[test]
fn chained_call_reports_the_line_holding_its_own_callee() {
    assert_eq!(
        edges(CHAINED),
        vec![
            ("trim".to_string(), 4),
            ("trim".to_string(), 7),
            ("trim_matches".to_string(), 5),
            ("trim_matches".to_string(), 6),
        ],
        "each link of the chain must report the 1-based line holding its own \
         callee expression: trim at 4 and 7, trim_matches at 5 and 6. A \
         chain-head report instead puts all four on line 3 and emits the \
         same-name links as duplicate rows"
    );
}

#[test]
fn plain_call_reports_the_line_holding_the_callee() {
    let source = "fn caller() {\n    callee();\n}\n\nfn callee() {}\n";
    assert_eq!(
        edges(source),
        vec![("callee".to_string(), 2)],
        "a plain call must report the 1-based line holding the callee"
    );
}

#[test]
fn sequential_calls_report_their_own_one_based_lines() {
    // The file's first line is the `fn caller()` signature, so these two
    // calls sit on lines 2 and 3.
    const SOURCE: &str = r#"fn caller() {
    first();
    second();
}

fn first() {}

fn second() {}
"#;
    assert_eq!(
        edges(SOURCE),
        vec![("first".to_string(), 2), ("second".to_string(), 3)],
        "the first line of the file is line 1, not line 0"
    );
}

// ---------------------------------------------------------------------------
// Calls written inside a macro invocation's argument list (#1216)
// ---------------------------------------------------------------------------
//
// tree-sitter-rust produces NO `call_expression` inside a macro invocation: the
// argument list is a `token_tree` of raw, unparsed tokens. Before #1216 the
// walk had no `macro_invocation` arm, so every call written inside `format!`,
// `assert_eq!`, `println!` or `vec!` was invisible and "who calls X" silently
// under-reported callers. The tests below pin the recovered edges, their exact
// 1-based lines, the surviving `current_function` context, and the one thing
// the recovery must NOT do: emit an edge for the synthetic `f(..)` wrapper.

/// A call inside a multi-line `format!`, in the exact shape of the two
/// production call sites the issue measures
/// (`src/channels/telegram/rich/mermaid.rs:657` and `:668`, both
/// `style.payload(source)` inside a multi-line `format!`).
///
/// Line layout, 1-based — the assertion below depends on it:
/// ```text
/// 1  fn ink_url_svg(style: &Style, source: &str) -> String {
/// 2      format!(
/// 3          "{}{}",
/// 4          BASE,
/// 5          style.payload(source)
/// 6      )
/// 7  }
/// ```
const FORMAT_MULTILINE: &str = r#"fn ink_url_svg(style: &Style, source: &str) -> String {
    format!(
        "{}{}",
        BASE,
        style.payload(source)
    )
}
"#;

/// `assert_eq!(callee("x"), "y")` — the shape of the three `base64url` call
/// sites the issue measures at `src/tests/telegram_mermaid_test.rs:43/45/47`.
///
/// Line layout, 1-based:
/// ```text
/// 1  fn caller() {
/// 2      assert_eq!(base64url("hello world"), "aGVsbG8gd29ybGQ");
/// 3  }
/// ```
const ASSERT_EQ_ONE_LINE: &str = r#"fn caller() {
    assert_eq!(base64url("hello world"), "aGVsbG8gd29ybGQ");
}
"#;

/// A call inside `vec![...]` — the square-bracket delimiter, so the
/// outer-delimiter strip must handle `[`/`]` and not only `(`/`)`.
///
/// Line layout, 1-based:
/// ```text
/// 1  fn collect() -> Vec<u32> {
/// 2      vec![
/// 3          first(),
/// 4          second(),
/// 5      ]
/// 6  }
/// ```
const VEC_BRACKETS: &str = r#"fn collect() -> Vec<u32> {
    vec![
        first(),
        second(),
    ]
}
"#;

#[test]
fn call_inside_multiline_format_reports_its_own_line() {
    assert_eq!(
        edges(FORMAT_MULTILINE),
        vec![("payload".to_string(), 5)],
        "a call inside a multi-line `format!` must report the 1-based line \
         holding its own callee — line 5 here, the line `style.payload(source)` \
         sits on. Before #1216 this edge was absent entirely: the macro's \
         argument list is a raw token_tree, so the walk never reached the call"
    );
}

#[test]
fn call_inside_assert_eq_reports_its_own_line() {
    assert_eq!(
        edges(ASSERT_EQ_ONE_LINE),
        vec![("base64url".to_string(), 2)],
        "a call inside `assert_eq!` must report its own line. This is the \
         shape of the three `base64url` call sites the issue measures at \
         telegram_mermaid_test.rs:43/45/47, all absent from the graph before \
         #1216 while the same function's non-macro calls resolved"
    );
}

#[test]
fn calls_inside_vec_brackets_report_their_own_lines() {
    assert_eq!(
        edges(VEC_BRACKETS),
        vec![("first".to_string(), 3), ("second".to_string(), 4)],
        "`vec![..]` delimits with brackets, not parentheses: the outer-delimiter \
         strip must handle `[`/`]`, and each element's call keeps its own line"
    );
}

#[test]
fn macro_call_keeps_the_enclosing_function_as_caller() {
    // The nested case: a macro inside a function body. The re-entered subtree
    // is walked with the SAME `current_function`, so the edge names the real
    // caller — never the macro name, and never nothing.
    const NESTED: &str = r#"fn outer() {
    let rendered = format!("{}", inner_call());
    rendered
}

fn inner_call() -> u32 {
    7
}
"#;
    assert_eq!(
        edges(NESTED),
        vec![("inner_call".to_string(), 2)],
        "a call inside a macro inside a function must name that function as \
         its caller, and sit on the macro's own line"
    );
}

#[test]
fn macro_wrapper_never_emits_an_edge_named_f() {
    // The synthetic `f(<body>)` call is scaffolding, not source. Walking the
    // synthetic `call_expression` itself — rather than only its `arguments`
    // children — would push an edge for a callee called `f` that nobody wrote,
    // and it would do so for every macro in the corpus.
    let sources = [FORMAT_MULTILINE, ASSERT_EQ_ONE_LINE, VEC_BRACKETS];
    for source in sources {
        let extracted = edges(source);
        assert!(
            !extracted.iter().any(|(callee, _)| callee.as_str() == "f"),
            "the synthetic `f(..)` wrapper must never reach the edge table, \
             got: {extracted:?}"
        );
    }
}

#[test]
fn macro_argument_that_is_not_a_call_list_recovers_nothing_and_invents_nothing() {
    // `matches!`'s second argument is a PATTERN, not an expression, and a
    // `macro_rules!`-shaped rule list is not an argument list at all. Both make
    // the synthetic re-parse recover with errors, so the arm must fail open —
    // the pre-#1216 behaviour — rather than mine token soup for callee names.
    const MATCHES: &str = r#"fn check(v: Option<u32>) -> bool {
    matches!(v, Some(x) if x > 0)
}
"#;
    let extracted = edges(MATCHES);
    assert!(
        extracted.is_empty(),
        "a `matches!` pattern argument must yield no edges, got: {extracted:?}"
    );
}

#[test]
fn calls_inside_a_nested_macro_report_the_outermost_line() {
    // A macro inside a macro's token tree re-enters the arm on the synthetic
    // subtree, so the two line offsets must COMPOSE. `outer!` opens on line 2;
    // `inner_call()` sits on line 3 of the file, which is line 1 of the
    // synthetic text handed to the nested `assert_eq!`'s own re-parse.
    const DOUBLY_NESTED: &str = r#"fn run() {
    outer!(
        assert_eq!(inner_call(), 1)
    );
}
"#;
    let extracted = edges(DOUBLY_NESTED);
    assert!(
        extracted.contains(&("inner_call".to_string(), 3)),
        "a call nested inside a macro inside a macro must still report the \
         file line it is written on (3), got: {extracted:?}"
    );
    assert!(
        !extracted.iter().any(|(callee, _)| callee.as_str() == "f"),
        "the nested re-entry must not leak the synthetic wrapper, got: {extracted:?}"
    );
}
