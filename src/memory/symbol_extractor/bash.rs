//! The bash node-kind walk (`.sh`, `.bash`, and extensionless shebang scripts,
//! #1094).
//!
//! Grammar names verified against `tree-sitter-bash` 0.23.3's
//! `src/node-types.json` and `grammar.js`, and by parsing real fleet tools with
//! that same grammar version — not guessed:
//!
//! - `function_definition` (fields `name`, `body`) → [`SymbolKind::Function`].
//!   One arm covers both spellings: `foo() { … }` and `function foo { … }` are
//!   the same node kind.
//! - `command` (field `name`) whose name is `source` or `.` → an
//!   [`SymbolKind::Import`] naming the sourced path, into the same `imports`
//!   table a Rust `use` and a Python `import` write (no schema change).
//! - `command` whose name resolves in the closed world → a caller → callee
//!   edge.
//!
//! # Closed-world callee resolution — both tiers
//!
//! Bash has no reliable static call graph. A bare word at the start of a line is
//! syntactically a call, so `echo`, `grep`, `cd`, `sed` and `[` all look like
//! calls — thousands of them per corpus, and minting edges for them produces a
//! graph in which `echo` is the most-called symbol, i.e. a graph that answers
//! nothing. So an edge is minted ONLY when the command resolves against
//! something that exists, in two tiers:
//!
//! 1. **Intra-file** — the command names a function defined in this same file.
//!    [`collect_defined_functions`] gathers those names BEFORE the edge walk,
//!    because bash calls a function above its definition all the time and a
//!    single pass would drop those edges.
//! 2. **Inter-file** — the command's basename names a file in the corpus
//!    ([`BashCorpus`]): `tools/state/oc-ledger`, `"$OC_TOOLS_DIR/state/
//!    oc-ledger"` and `"${TMPDIR:-/tmp}/oc-ledger"` all resolve to `oc-ledger`.
//!    This is the highest-value edge class in the whole graph — "which tools
//!    invoke `oc-ledger`" is today answered by hand-grepping.
//!
//! Everything else — every external command, every computed name — is dropped.
//! A dropped edge is cheap; a noisy graph is worthless.
//!
//! The corpus is an explicit parameter rather than a store lookup because the
//! COLD external walk indexes files in path order: when `tools/ship/oc-ship` is
//! indexed, `tools/state/oc-ledger` may not have a document row yet, and a
//! store-derived corpus would miss that edge on the one pass that ever sees the
//! file's unchanged bytes. [`BashCorpus::from_paths`] is built from the walk's
//! own file list, so it is the on-disk corpus, not the already-indexed one.
//!
//! # Honest limit
//!
//! `eval`, `$()`, a variable used as a command, aliases, subshells and `PATH`
//! lookup are the language's core idiom and none are statically resolvable.
//! Any "who calls X" answer for bash is a **lower bound**.
//!
//! # Line conventions
//!
//! Inherited from the Rust and Python walks, because all four languages write
//! one table: **symbols report 0-based tree-sitter rows, call edges report the
//! 1-based line holding the command word.**

use std::collections::HashSet;

use tree_sitter::Node;

use super::types::node_text;
use super::{CallEdge, Symbol, SymbolKind};

/// The basenames of every file in scope, for the inter-file tier of
/// closed-world resolution.
///
/// Matching is by BASENAME, not full path: `tools/state/oc-ledger` and
/// `"$OC_TOOLS_DIR/state/oc-ledger"` are the same target, and a script does not
/// know which absolute prefix the indexer used.
#[derive(Debug, Default, Clone)]
pub(crate) struct BashCorpus {
    names: HashSet<String>,
}

impl BashCorpus {
    /// Build a corpus from the paths of every file the walk is about to index.
    pub(crate) fn from_paths<'a>(paths: impl IntoIterator<Item = &'a str>) -> Self {
        let names = paths
            .into_iter()
            .filter_map(basename)
            .map(str::to_string)
            .collect();
        Self { names }
    }

    /// Does the corpus contain a file named `name`?
    pub(crate) fn contains(&self, name: &str) -> bool {
        self.names.contains(name)
    }
}

/// Walk one bash syntax tree, appending symbols, imports and call edges.
///
/// `corpus` supplies the inter-file tier; `None` restricts resolution to
/// functions defined in this file, which is the correct behaviour for a
/// single-file caller (the chokepoint has no walk to build a corpus from).
pub(crate) fn extract(
    root: Node<'_>,
    source: &str,
    file_path: &str,
    symbols: &mut Vec<Symbol>,
    call_edges: &mut Vec<CallEdge>,
    corpus: Option<&BashCorpus>,
) {
    // The intra-file world, built first: a call may sit above its definition.
    let defined = collect_defined_functions(root, source);
    walk(
        root, source, file_path,
        // No enclosing function at the root: a command there has no caller to
        // attribute, the same rule the Rust and Python walks apply outside a
        // function body.
        None, &defined, corpus, symbols, call_edges,
    );
}

/// Every function name defined in this file, nested definitions included.
///
/// A `def` inside a `def` is still a name this file can call, so the whole tree
/// is walked rather than only the top level. Iterative: a deeply nested script
/// must not blow the stack, and the walk's order does not matter.
fn collect_defined_functions(root: Node<'_>, source: &str) -> HashSet<String> {
    let mut defined = HashSet::new();
    let mut stack = vec![root];
    while let Some(node) = stack.pop() {
        if node.kind() == "function_definition"
            && let Some(name_node) = node.child_by_field_name("name")
        {
            let name = node_text(name_node, source);
            if !name.is_empty() {
                defined.insert(name.to_string());
            }
        }
        for child in node.children(&mut node.walk()) {
            stack.push(child);
        }
    }
    defined
}

#[allow(clippy::too_many_arguments)]
fn walk(
    node: Node<'_>,
    source: &str,
    file_path: &str,
    current_function: Option<&str>,
    defined: &HashSet<String>,
    corpus: Option<&BashCorpus>,
    symbols: &mut Vec<Symbol>,
    call_edges: &mut Vec<CallEdge>,
) {
    match node.kind() {
        "function_definition" => {
            let Some(name_node) = node.child_by_field_name("name") else {
                return;
            };
            let name = node_text(name_node, source).to_string();
            if name.is_empty() {
                return;
            }
            symbols.push(Symbol {
                name: name.clone(),
                kind: SymbolKind::Function,
                file_path: file_path.to_string(),
                start_line: node.start_position().row,
                end_line: node.end_position().row,
            });

            // The body is walked with this function as the caller. A function
            // defined inside another is its own scope, so this name — not the
            // outer one — is what its body's calls are attributed to.
            for child in node.children(&mut node.walk()) {
                walk(
                    child,
                    source,
                    file_path,
                    Some(&name),
                    defined,
                    corpus,
                    symbols,
                    call_edges,
                );
            }
        }
        "command" => {
            let name_node = node.child_by_field_name("name");
            let command = name_node.map(|n| node_text(n, source)).unwrap_or("");
            // The comparison key: last path segment, quoting removed. The
            // grammar hands back raw text, which for real fleet tools is often
            // a quoted expansion (`"$OC_TOOLS_DIR/state/oc-ledger"`).
            let base = command_basename(command);

            if base == "source" || base == "." {
                // `source lib/x.sh` / `. ./x.sh` — an include, not a call.
                // Written as an Import symbol so the chokepoint routes it to
                // the `imports` table, exactly like `use` and `import`.
                if let Some(target) = include_target(node, source) {
                    symbols.push(Symbol {
                        name: target,
                        kind: SymbolKind::Import,
                        file_path: file_path.to_string(),
                        // 0-based, the Rust `use_declaration` arm's convention
                        // for a row that `insert_import` stores.
                        start_line: node.start_position().row,
                        end_line: node.end_position().row,
                    });
                }
            } else if let (Some(caller), Some(name_node)) = (current_function, name_node)
                && resolves(base, defined, corpus)
            {
                // Closed world, both tiers: a function this file defines, or a
                // file the corpus knows. `echo`, `grep`, `cd`, `[` and every
                // other external command fall straight through — that is the
                // entire point.
                call_edges.push(CallEdge {
                    caller: caller.to_string(),
                    callee: base.to_string(),
                    file_path: file_path.to_string(),
                    line: callee_line(name_node),
                });
            }

            // Recurse regardless: arguments hold `command_substitution`
            // (`$(foo)`) and process substitutions, and each `command` inside
            // them is its own call site — the #1325 rule the Rust and Python
            // arms document.
            for child in node.children(&mut node.walk()) {
                walk(
                    child,
                    source,
                    file_path,
                    current_function,
                    defined,
                    corpus,
                    symbols,
                    call_edges,
                );
            }
        }
        _ => {
            for child in node.children(&mut node.walk()) {
                walk(
                    child,
                    source,
                    file_path,
                    current_function,
                    defined,
                    corpus,
                    symbols,
                    call_edges,
                );
            }
        }
    }
}

/// Closed-world resolution across both tiers.
fn resolves(base: &str, defined: &HashSet<String>, corpus: Option<&BashCorpus>) -> bool {
    if base.is_empty() {
        return false;
    }
    defined.contains(base) || corpus.is_some_and(|c| c.contains(base))
}

/// The command word reduced to a bare name.
///
/// The grammar hands back the raw text of the `name` field, which for real
/// fleet tools is frequently a quoted expansion:
/// `"$OC_TOOLS_DIR/state/oc-ledger"`, `"${TMPDIR:-/tmp}/oc-ledger"`,
/// `tools/state/oc-ledger`. All three denote the same tool, so the comparison
/// key is the last path segment with surrounding quotes removed.
fn command_basename(raw: &str) -> &str {
    let trimmed = raw.trim();
    let unquoted = strip_quotes(trimmed);
    // A partially-quoted segment (`$DIR/"oc-ledger"`) leaves a quote inside;
    // cut at the first one so the comparison key stays a bare name.
    let last = unquoted.rsplit('/').next().unwrap_or(unquoted);
    last.split(['"', '\'']).next().unwrap_or(last)
}

/// The last path segment of a file path, for corpus membership.
fn basename(path: &str) -> Option<&str> {
    let name = path.rsplit(['/', '\\']).next()?;
    (!name.is_empty()).then_some(name)
}

/// The path an include names: its first argument, one layer of quoting
/// stripped.
///
/// A computed path (`source "$DIR/lib.sh"`) is kept as written — it is what the
/// file says, and inventing a resolved value would be a claim the extractor
/// cannot support. An include with no argument yields `None` and no row.
///
/// `children_by_field_name` rather than `child_by_field_name` because bash
/// commands carry a repeated `argument` field and only the first is the target.
fn include_target(node: Node<'_>, source: &str) -> Option<String> {
    let mut cursor = node.walk();
    let argument = node
        .children_by_field_name("argument", &mut cursor)
        .next()?;
    let target = strip_quotes(node_text(argument, source));
    (!target.is_empty()).then(|| target.to_string())
}

/// One layer of matching `"` or `'` removed.
fn strip_quotes(raw: &str) -> &str {
    let bytes = raw.as_bytes();
    if bytes.len() >= 2 {
        let (first, last) = (bytes[0], bytes[bytes.len() - 1]);
        if (first == b'"' && last == b'"') || (first == b'\'' && last == b'\'') {
            return &raw[1..raw.len() - 1];
        }
    }
    raw
}

/// The 1-based line a call edge reports: the command name's own end.
///
/// Mirrors the Rust and Python `callee_line` so a citation lands on the line
/// holding the call. A command continued with a trailing `\` keeps its name on
/// the first line, which is the line a reader needs. tree-sitter rows are
/// 0-based; citations are 1-based.
fn callee_line(name_node: Node<'_>) -> usize {
    name_node.end_position().row + 1
}
