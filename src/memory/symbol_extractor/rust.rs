//! The Rust node-kind walk (`.rs`).
//!
//! Lifted verbatim out of the single-file extractor in #1073 — the arms, their
//! order and their line conventions are unchanged, so every `.rs` graph row
//! this walk produces is byte-identical to the pre-#1073 output. Any change
//! here is a `GRAPH_SEMANTICS_VERSION` bump.
//!
//! ## Macro invocation arguments (#1216)
//!
//! tree-sitter-rust produces **no `call_expression` node inside a macro
//! invocation**: `format!("{}", f(x))` parses as a `macro_invocation` whose
//! only child is a `token_tree` of raw, unparsed tokens. A walk that pushes
//! edges on `call_expression` alone therefore records nothing for the call
//! sites written inside `format!`, `assert_eq!`, `println!`, `vec!` and every
//! other macro — and "who calls X" silently under-reports callers.
//!
//! The `macro_invocation` arm closes that gap by re-entering the token tree as
//! **source text**: the outer delimiters are stripped and the body is parsed as
//! `f(<body>)`, which turns any comma-separated macro argument list into a
//! real `arguments` node. Only that `arguments` node's children are walked —
//! never the synthetic `call_expression` itself, or the fake callee name `f`
//! would land in the edge table. Rows produced inside the synthetic tree are
//! offset by the token tree's own start row, so citations stay on the line a
//! reader would open. A body that does not re-parse as a call's argument list
//! (`matches!(x, Some(y) if y > 0)`, a `macro_rules!`-style rule list) yields
//! nothing, which is exactly the pre-#1216 behaviour: fail open, no regression.

use tree_sitter::{Node, Parser, Tree};

use super::types::node_text;
use super::{CallEdge, Language, Symbol, SymbolKind};

/// How many macro invocations deep the re-entry may nest (#1216).
///
/// A macro inside a macro's token tree re-enters the arm on the synthetic
/// subtree, so a pathological source could otherwise recurse without bound.
/// Eight levels is far past anything a real file writes; the guard exists so a
/// hostile or generated file cannot turn indexing into a stack overflow.
const MAX_MACRO_DEPTH: usize = 8;

/// Walk one Rust syntax tree, appending symbols and call edges.
pub(crate) fn extract(
    root: Node<'_>,
    source: &str,
    file_path: &str,
    symbols: &mut Vec<Symbol>,
    call_edges: &mut Vec<CallEdge>,
) {
    let mut walker = Walker {
        file_path,
        symbols,
        call_edges,
        // Built on first use, not eagerly: the overwhelming majority of files
        // hold no macro invocation, and those pay nothing for #1216.
        parser: None,
        macro_depth: 0,
    };
    walker.walk(
        root, source, None, // no current function context at root
        0,    // rows are absolute at the root
    );
}

/// The walk's own state: the rows it is filling, plus the parser it re-enters
/// macro token trees with.
struct Walker<'a> {
    file_path: &'a str,
    symbols: &'a mut Vec<Symbol>,
    call_edges: &'a mut Vec<CallEdge>,
    /// The Rust grammar, kept across the file so each macro invocation pays
    /// `set_language` once rather than per node.
    parser: Option<Parser>,
    /// How many macro invocations deep the walk currently is (#1216). A field
    /// rather than a parameter because it is meaningful only at the re-entry
    /// boundary — every other arm would just forward it.
    macro_depth: usize,
}

impl<'a> Walker<'a> {
    /// Walk one node and its subtree.
    ///
    /// `source` is the text the node's byte offsets are relative to — the file
    /// for the real tree, the synthetic `f(..)` text inside a re-entered macro
    /// token tree (#1216). `line_offset` is the 0-based row of that text's
    /// first line in the FILE, so every line this subtree produces can be
    /// reported where the reader would find it.
    fn walk(
        &mut self,
        node: Node<'_>,
        source: &str,
        current_function: Option<&str>,
        line_offset: usize,
    ) {
        match node.kind() {
            "function_item" => {
                if let Some(name) = child_text(node, "name", source) {
                    let start_line = node.start_position().row + line_offset;
                    let end_line = node.end_position().row + line_offset;
                    self.symbols.push(Symbol {
                        name: name.clone(),
                        kind: SymbolKind::Function,
                        file_path: self.file_path.to_string(),
                        start_line,
                        end_line,
                    });

                    // Recurse into function body with this function as context
                    self.children(node, source, Some(&name), line_offset);
                }
            }
            "struct_item" => {
                if let Some(name) = child_text(node, "name", source) {
                    self.symbols.push(Symbol {
                        name,
                        kind: SymbolKind::Struct,
                        file_path: self.file_path.to_string(),
                        start_line: node.start_position().row + line_offset,
                        end_line: node.end_position().row + line_offset,
                    });
                }
            }
            "enum_item" => {
                if let Some(name) = child_text(node, "name", source) {
                    self.symbols.push(Symbol {
                        name,
                        kind: SymbolKind::Enum,
                        file_path: self.file_path.to_string(),
                        start_line: node.start_position().row + line_offset,
                        end_line: node.end_position().row + line_offset,
                    });
                }
            }
            "trait_item" => {
                if let Some(name) = child_text(node, "name", source) {
                    self.symbols.push(Symbol {
                        name,
                        kind: SymbolKind::Trait,
                        file_path: self.file_path.to_string(),
                        start_line: node.start_position().row + line_offset,
                        end_line: node.end_position().row + line_offset,
                    });
                }
            }
            "impl_item" => {
                // Extract impl block (trait implementation), then recurse:
                // impl bodies contain `function_item` methods, and stopping
                // here made every impl method in the codebase invisible to the
                // symbols table (#1325 — `insert_symbol`, `query_callers_of`
                // had edges but no symbol rows).
                self.symbols.push(Symbol {
                    name: impl_name(node, source),
                    kind: SymbolKind::Impl,
                    file_path: self.file_path.to_string(),
                    start_line: node.start_position().row + line_offset,
                    end_line: node.end_position().row + line_offset,
                });
                self.children(node, source, current_function, line_offset);
            }
            "use_declaration" => {
                // Extract the full use path (e.g., "std::collections::HashMap")
                let import_path = node
                    .child_by_field_name("argument")
                    .map(|n| node_text(n, source).to_string())
                    .unwrap_or_else(|| "use".to_string());
                self.symbols.push(Symbol {
                    name: import_path,
                    kind: SymbolKind::Import,
                    file_path: self.file_path.to_string(),
                    start_line: node.start_position().row + line_offset,
                    end_line: node.end_position().row + line_offset,
                });
            }
            "call_expression" => {
                // Extract function call, then recurse: calls nest inside other
                // calls' subtrees (receiver `.await.context()` chains, call
                // arguments, method chains) and each nested call is its own
                // edge (#1325 — `retry_db_operation(..).await.context(..)`
                // dropped the inner edge when this arm stopped after handling).
                if let (Some(caller), Some(callee)) = (current_function, callee(node, source)) {
                    self.call_edges.push(CallEdge {
                        caller: caller.to_string(),
                        callee,
                        file_path: self.file_path.to_string(),
                        line: callee_line(node) + line_offset,
                    });
                }
                self.children(node, source, current_function, line_offset);
            }
            // #1216: the arm whose absence lost every call written inside a
            // macro's argument list. It re-enters the token tree and walks the
            // re-parsed argument list with the SAME `current_function`, so an
            // edge found there belongs to the function that wrote the macro.
            "macro_invocation" => {
                self.macro_invocation(node, source, current_function, line_offset)
            }
            _ => {
                // Recurse into children
                self.children(node, source, current_function, line_offset);
            }
        }
    }

    /// Recurse into every child of `node`, carrying the walk's context.
    fn children(
        &mut self,
        node: Node<'_>,
        source: &str,
        current_function: Option<&str>,
        line_offset: usize,
    ) {
        for child in node.children(&mut node.walk()) {
            self.walk(child, source, current_function, line_offset);
        }
    }

    /// Record the calls written inside one macro invocation's argument list.
    ///
    /// The token tree is raw tokens — the grammar parses nothing inside it — so
    /// the body is handed back to the Rust grammar as `f(<body>)`. That wrapper
    /// is what makes a comma-separated macro argument list a legal
    /// `arguments` node; the wrapper itself is then discarded, because `f` is
    /// not a real callee and an edge for it would be a phantom caller of a
    /// function nobody wrote.
    fn macro_invocation(
        &mut self,
        node: Node<'_>,
        source: &str,
        current_function: Option<&str>,
        line_offset: usize,
    ) {
        if self.macro_depth >= MAX_MACRO_DEPTH {
            return;
        }
        // `macro_invocation` carries its token tree as a plain child, not a
        // field: `node-types.json` lists it under `children`, while `macro` is
        // the only field. Located by kind for that reason.
        let Some(token_tree) = child_of_kind(node, "token_tree") else {
            return;
        };
        let Some(inner) = strip_outer_delimiters(node_text(token_tree, source)) else {
            return;
        };
        // The body is re-parsed inside a synthetic call, one newline before the
        // closing paren: a macro whose last token is a `//` comment would
        // otherwise comment out the `);` and lose the whole invocation.
        let synthetic = format!("f({inner}\n);");
        let Some(parsed) = self.reparse(&synthetic) else {
            return;
        };
        // A body the Rust grammar cannot read as an argument list — a
        // `matches!` guard (`x, Some(y) if y > 0`), a `macro_rules!`-shaped
        // rule list, `thread_local!`'s `static` items — makes tree-sitter
        // recover with `ERROR` nodes. Walking a misparse would invent edges
        // from token soup, so the whole invocation is skipped instead: fail
        // open, which is exactly the pre-#1216 behaviour for this macro.
        if parsed.root_node().has_error() {
            return;
        }
        let Some(arguments) = synthetic_arguments(parsed.root_node()) else {
            return;
        };

        // The synthetic text's first line is the token tree's own first line:
        // stripping the opening delimiter leaves the body starting on that same
        // row. Every row inside the re-parse therefore lands on
        // `token_tree.start_row + synthetic_row` of the file, and the outer
        // offset is added so a macro nested inside a macro composes.
        let offset = line_offset + token_tree.start_position().row;
        // Named children only: the `(` `,` `)` leaves carry no call structure
        // and this walk would visit them for nothing.
        let mut cursor = arguments.walk();
        self.macro_depth += 1;
        for arg in arguments.named_children(&mut cursor) {
            self.walk(arg, &synthetic, current_function, offset);
        }
        self.macro_depth -= 1;
    }

    /// Parse `text` with the Rust grammar, reusing one parser across the file.
    fn reparse(&mut self, text: &str) -> Option<Tree> {
        if self.parser.is_none() {
            let mut parser = Parser::new();
            if let Err(e) = parser.set_language(&Language::Rust.parser_language()) {
                tracing::debug!("code-graph: rust re-parse grammar unavailable: {e}");
                return None;
            }
            self.parser = Some(parser);
        }
        self.parser.as_mut()?.parse(text, None)
    }
}

fn child_text(node: Node<'_>, field: &str, source: &str) -> Option<String> {
    node.child_by_field_name(field)
        .map(|n| node_text(n, source).to_string())
}

/// The first child of `node` with the given kind.
///
/// Used where the grammar exposes a node as a bare child rather than a field,
/// which `child_by_field_name` cannot see — `macro_invocation`'s `token_tree`
/// is exactly that case (#1216).
fn child_of_kind<'t>(node: Node<'t>, kind: &str) -> Option<Node<'t>> {
    let mut cursor = node.walk();
    node.children(&mut cursor)
        .find(|child| child.kind() == kind)
}

/// A macro token tree's body, without its outer delimiters.
///
/// `token_tree` is one of `( .. )`, `[ .. ]` or `{ .. }`, so the body is the
/// text between the first and last character. `None` for anything else, which
/// keeps a future grammar change from slicing a string it does not understand.
fn strip_outer_delimiters(text: &str) -> Option<&str> {
    let open = text.chars().next()?;
    let close = text.chars().next_back()?;
    let expected = match open {
        '(' => ')',
        '[' => ']',
        '{' => '}',
        _ => return None,
    };
    if close != expected {
        return None;
    }
    // Both delimiters are ASCII, so one byte each; `get` keeps this panic-free
    // if the text is ever shorter than the pair implies.
    text.get(1..text.len().checked_sub(1)?)
}

/// The `arguments` node of the synthetic `f(..)` call at the top of `root`.
///
/// Deliberately strict: the first statement must be a well-formed
/// `call_expression`. When a macro body does not parse as an argument list,
/// tree-sitter's recovery puts an `ERROR` node there and this returns `None`,
/// so no edge is invented from a misparse.
fn synthetic_arguments<'t>(root: Node<'t>) -> Option<Node<'t>> {
    let statement = root.named_child(0)?;
    let expression = statement.named_child(0)?;
    if expression.kind() != "call_expression" {
        return None;
    }
    expression.child_by_field_name("arguments")
}

/// "impl Trait for Type" or "impl Type".
fn impl_name(node: Node<'_>, source: &str) -> String {
    let mut result = String::from("impl");
    if let Some(type_node) = node.child_by_field_name("type") {
        result.push(' ');
        result.push_str(node_text(type_node, source));
    }
    result
}

/// The 1-based line a call edge reports (#489).
///
/// This is the **callee expression's own** end, not the `call_expression`'s
/// start. A method chain's `call_expression` begins at the *receiver*, so
/// every link of `a.trim().trim_matches(x).trim()` shares that start: they
/// all report the receiver's line, which puts a citation on a line that
/// does not hold the call, and collapses same-name links onto one line so
/// they store as duplicate rows. The callee expression ends at its own
/// method name, which is the line a reader looking for the call needs.
///
/// tree-sitter rows are 0-based; citations are 1-based.
fn callee_line(node: Node<'_>) -> usize {
    node.child_by_field_name("function")
        .map(|callee| callee.end_position().row + 1)
        .unwrap_or_else(|| node.start_position().row + 1)
}

fn callee(node: Node<'_>, source: &str) -> Option<String> {
    // Extract the function being called.
    // Receiver-qualified calls (`store.insert_symbol(..)`, `lines.push(..)`)
    // are normalized to the bare method name (`insert_symbol`, `push`):
    // the receiver is a local variable name that carries no lookup value,
    // and callers-of queries search by bare method name. Module paths
    // (`Arc::new`, `Vec::new`) keep their full path — no `.` receiver.
    let raw = node
        .child_by_field_name("function")
        .map(|n| node_text(n, source).to_string())?;
    let callee = match raw.rsplit_once('.') {
        Some((_, method)) => method.to_string(),
        None => raw,
    };
    // Skip enum-variant constructor noise: `Some(x)`, `Ok(x)`, `Err(e)`.
    // tree-sitter cannot distinguish these from function calls
    // syntactically, and they otherwise dominate the edge table
    // (1278 + 698 edges of garbage in the 1383-file repo benchmark).
    if matches!(callee.as_str(), "Some" | "Ok" | "Err" | "None") {
        return None;
    }
    Some(callee)
}
