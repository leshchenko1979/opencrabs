//! The markdown reference walk (`.md`, #1074).
//!
//! A call graph is impossible for prose, so markdown contributes a *reference*
//! graph instead: headings become symbols, and everything a document points at
//! — link destinations and backtick identifier mentions — becomes an
//! [`SymbolKind::Import`] row. `imports` is already exactly
//! target/source/line, so this needs **no schema change**, and routing through
//! it keeps `call_edges` honest (a document calls nothing).
//!
//! ## Two grammars, one document
//!
//! `tree-sitter-md` ships a **block** grammar and a separate **inline**
//! grammar. The block tree contains the document structure (`section`,
//! `atx_heading`, `paragraph`, …), but its `inline` nodes hold the inline text
//! **unparsed** — a `[a](b.md)` inside one is a run of unnamed leaf characters,
//! not an `inline_link`. So this walk does two passes: it recurses the block
//! tree to find headings, and re-parses every `inline` node's text with the
//! inline grammar to find links and code spans.
//!
//! Row mapping across that second parse: the inline tree's rows are relative to
//! the inline node's own text, which starts at the node's first byte, so row
//! `r` of the inline tree is row `inline_node.start_row + r` of the document.
//! Newlines are preserved verbatim, which is what makes the offset exact.
//!
//! ## Grammar shapes verified, not assumed
//!
//! Every shape below was measured by compiling `tree-sitter-md` 0.3.2's C
//! grammars against the `tree-sitter` 0.24.7 runtime and dumping real trees
//! (ABI 14). They were re-checked against the locked `tree-sitter-md` 0.5.4 /
//! `tree-sitter` 0.27.2 pair (#1096) by diffing both grammars' `node-types.json`
//! and `grammar.js`: every node kind this walk touches is unchanged, and the
//! only grammar deltas are `info_string` becoming a field on
//! `fenced_code_block` (which this walk never reads) and `latex_block` gaining
//! `backslash_escape`. Hence the shapes below still hold under ABI 15:
//!
//! - `atx_heading` carries a `heading_content` field (the `inline` node) and an
//!   `atx_h1_marker` … `atx_h6_marker` child naming the level.
//! - **The closing ATX hashes are inside the inline node's text.** `# Foo ##`
//!   yields `inline [Foo ##]` with two unnamed `#` leaves, so the text must be
//!   cleaned or every heading records a trailing `##`. The closing sequence is
//!   only a closing sequence when preceded by whitespace (CommonMark), which is
//!   why `# C#` keeps its `#`.
//! - `setext_heading` has `heading_content -> paragraph` and a
//!   `setext_h1_underline` / `setext_h2_underline` child.
//! - `inline_link` and `image` both carry a `link_destination` child, but it is
//!   a **bare child, not a field** — the grammar spells it `$.link_destination`
//!   rather than `field('link_destination', …)`, so `child_by_field_name` finds
//!   nothing and the destination has to be located by kind. `heading_content`
//!   on the heading nodes, by contrast, really is a field.
//! - `shortcut_link` (`[x]`) has **no** `link_destination` — it is an
//!   unresolved reference, and `full_reference_link` / `collapsed_reference_link`
//!   resolve through a `link_label` that this walk does not chase. Reference
//!   style is out of scope for #1074 and is skipped explicitly below rather
//!   than falling through a generic arm.
//! - `[d](<a b.md>)` keeps its angle brackets in `link_destination`, and `%20`
//!   stays percent-encoded — so the destination is normalized by stripping
//!   brackets and *not* by decoding, which would make the stored target differ
//!   from the bytes a reader sees.
//! - Fenced code blocks put their body in `code_fence_content`, which is not an
//!   `inline` node, so snippets are naturally excluded — the #1074 requirement
//!   that fenced code is not mined holds by construction, and the explicit skip
//!   below keeps it true if the grammar ever changes.
//! - **The inline grammar's leaves mix syntax with text.** `[`, `(`, `` ` ``,
//!   `*` and `~` arrive as unnamed leaves, and so do the `.` inside
//!   `[BASH.md](BASH.md)` and the `#` of a `# C#` heading. Nothing in the node
//!   kind separates them, so a heading's display name is produced by cutting
//!   the spans that are POSITIVELY markup out of the source, never by
//!   reassembling "the word-like nodes" — that approach turns `BASH.md` into
//!   `BASHmd` and `C#` into `C`.

use std::collections::HashSet;

use tree_sitter::{Node, Parser};

use super::types::node_text;
use super::{CallEdge, Symbol, SymbolKind};

/// Walk one markdown document, appending heading symbols and reference edges.
///
/// `call_edges` is accepted only to match the per-language dispatch signature:
/// markdown emits none, and taking it by name here would suggest otherwise.
pub(crate) fn extract(
    root: Node<'_>,
    source: &str,
    file_path: &str,
    symbols: &mut Vec<Symbol>,
    _call_edges: &mut Vec<CallEdge>,
) {
    let mut parser = Parser::new();
    if let Err(e) = parser.set_language(&tree_sitter_md::INLINE_LANGUAGE.into()) {
        tracing::debug!("code-graph: markdown inline grammar unavailable: {e}");
        return;
    }

    let mut walker = Walker {
        source,
        file_path,
        parser,
        seen: HashSet::new(),
        symbols,
    };
    walker.block(root);
}

struct Walker<'a> {
    source: &'a str,
    file_path: &'a str,
    /// The inline grammar, kept across the document so each `inline` node pays
    /// `set_language` once rather than per node.
    parser: Parser,
    /// Reference targets already recorded for this file, so a document that
    /// names `AGENTS.md` forty times contributes one row rather than forty.
    /// `imports` is a target→source→line index, not an occurrence log: the same
    /// rule a Python module gets, where importing a module twice is still one
    /// import.
    seen: HashSet<String>,
    symbols: &'a mut Vec<Symbol>,
}

impl<'a> Walker<'a> {
    /// Recurse the block tree.
    fn block(&mut self, node: Node<'_>) {
        match node.kind() {
            "atx_heading" | "setext_heading" => {
                self.heading(node, node.child_by_field_name("heading_content"));
            }
            // Not mined for symbols, and no inline node lives inside them, so
            // there is nothing to find — the arm exists to state the exclusion.
            "fenced_code_block" | "indented_code_block" | "html_block" => {}
            // A table cell is raw leaf characters in the block tree: measured,
            // the grammar produces NO `inline` node inside `pipe_table_cell`,
            // so a link or a path written in a table would be invisible to a
            // walk that only visited `inline`. Tables are where reference
            // material puts its file lists, so the cell text is re-parsed like
            // any other inline content.
            "pipe_table_cell" => self.inline(node),
            "inline" => self.inline(node),
            _ => {
                for child in node.children(&mut node.walk()) {
                    self.block(child);
                }
            }
        }
    }

    /// Record one heading symbol, then mine its content for references.
    fn heading(&mut self, node: Node<'_>, content: Option<Node<'_>>) {
        let Some(content) = content else {
            // `#` on its own is a legal empty heading: no name to record, but
            // there is also no content to mine.
            return;
        };
        // `heading_content` is an `inline` node for an ATX heading but the
        // `paragraph` for a setext one (measured: `setext_heading ->
        // heading_content -> paragraph -> inline`). Descend to the inline node
        // so both kinds mine their content through the same path, and so the
        // text handed to the name cleaner and the row counter has no trailing
        // newline to reason about.
        //
        // That descent is by KIND: a `paragraph` wraps its text in an `inline`
        // child that is a plain named child, not a field.
        let content = child_of_kind(content, "inline").unwrap_or(content);
        let text = node_text(content, self.source);

        // The heading's inline text is parsed ONCE, and both things the heading
        // owes come off that one tree: its display name (markup removed) and
        // its references (`### See [BASH.md](BASH.md)`).
        //
        // The name is rendered rather than taken raw because the raw text is
        // markdown source: `## See [BASH.md](BASH.md) for shell rules` would
        // otherwise be stored as the literal string
        // `See [BASH.md](BASH.md) for shell rules`, which is not the heading a
        // reader sees and not something a lookup could match.
        let parsed = self.parse_inline(text);
        let rendered = match parsed.as_ref() {
            Some(tree) => render_inline_text(tree.root_node(), text),
            // No inline pass available: keep the raw text rather than lose the
            // heading entirely. Only reachable if the inline grammar failed to
            // load, which is already logged by `extract`.
            None => text.to_string(),
        };
        let name = heading_text(&rendered);
        if !name.is_empty() {
            // One kind for every level, and **the level is not stored** — a
            // deviation from the issue's "carrying level and line range", and
            // the reason is structural rather than lazy: `symbols` has no level
            // column, and the two ways to avoid a migration are both closed.
            // `SymbolKind` is the only per-row vocabulary and #1074 pins it to
            // `Module` (no new variant); the `kind` column holds
            // `SymbolKind::to_string()`, so there is nowhere else in the row to
            // put a number. A `level` column means a migration, which this
            // change does not carry.
            //
            // What a reader gets instead: the heading text and its line, and
            // the level is recoverable from the marker on that very line. If
            // section depth turns out to matter to a query, the migration that
            // adds the column is a separate, explicit change — not something
            // smuggled in behind a feature.
            self.symbols.push(Symbol {
                name,
                kind: SymbolKind::Module,
                file_path: self.file_path.to_string(),
                start_line: node.start_position().row,
                // Counted off the content TEXT, not the node's end position:
                // an ATX heading's node and a setext heading's paragraph both
                // swallow their trailing newline, so `end_position().row` would
                // report the heading as ending on the line after its own text.
                end_line: node.start_position().row
                    + node_text(content, self.source)
                        .trim_end_matches(['\n', '\r'])
                        .matches('\n')
                        .count(),
            });
        }
        // Mine the same tree for references: a heading's content can hold
        // links and code spans too.
        match parsed {
            Some(tree) => {
                let row_offset = content.start_position().row;
                self.inline_node(tree.root_node(), text, row_offset);
            }
            None => self.inline(content),
        }
    }

    /// Re-parse one content node's text with the inline grammar and walk it.
    ///
    /// The argument is the heading's `heading_content` for a heading, and a
    /// bare `inline` node for a paragraph. Those are **different node kinds**:
    /// an ATX heading's content is an `inline`, a setext heading's is the
    /// `paragraph` the underline follows. Both are handled here because all
    /// this needs is the text and the row it starts on, and both start at the
    /// first byte of their own text.
    fn inline(&mut self, node: Node<'_>) {
        let text = node_text(node, self.source);
        if text.is_empty() {
            return;
        }
        let Some(tree) = self.parse_inline(text) else {
            tracing::debug!(
                "code-graph: markdown inline parse failed in {}",
                self.file_path
            );
            return;
        };
        let row_offset = node.start_position().row;
        // `text`, not `self.source`: every node in `tree` carries byte offsets
        // relative to the text that was handed to the inline parser, so slicing
        // the document with them would read the wrong bytes entirely.
        self.inline_node(tree.root_node(), text, row_offset);
    }

    /// Parse one content node's text with the inline grammar.
    fn parse_inline(&mut self, text: &str) -> Option<tree_sitter::Tree> {
        self.parser.parse(text, None)
    }

    fn inline_node(&mut self, node: Node<'_>, text: &str, row_offset: usize) {
        match node.kind() {
            // `[text](target)` and `![alt](target)` — both carry a destination.
            // An image is a reference to a file like any other, so it is
            // recorded; excluding it would silently drop real edges.
            //
            // The destination is found by KIND, not by field name. Measured:
            // `inline_link` and `image` declare **no fields at all** in
            // `node-types.json` — the grammar spells the destination as a bare
            // `$.link_destination` child, not `field('link_destination', …)` —
            // so `child_by_field_name("link_destination")` returns `None` for
            // every link in every document and this arm would silently record
            // nothing. (By contrast `heading_content` above IS a real field.)
            "inline_link" | "image" => {
                if let Some(dest) = child_of_kind(node, "link_destination") {
                    let target = normalize_destination(node_text(dest, text));
                    self.reference(&target, row_offset + node.start_position().row);
                }
            }
            // `[x]` — a shortcut link has no destination of its own; it
            // resolves through a `link_reference_definition`, which is the
            // reference-style machinery #1074 excludes. `full_reference_link`
            // (`[t][label]`) and `collapsed_reference_link` (`[t][]`) are the
            // same story. Named explicitly so no generic arm quietly picks
            // them up and stores a label as if it were a path.
            "shortcut_link" | "full_reference_link" | "collapsed_reference_link" => {}
            "code_span" => {
                let token = strip_code_delimiters(node_text(node, text));
                if is_identifier_mention(&token) {
                    self.reference(&token, row_offset + node.start_position().row);
                }
            }
            _ => {}
        }
        // Recurse into every node after handling it, so nesting still yields
        // each inner reference: `[![alt](img.png)](page.md)` is two, and a
        // `code_span` inside a `link_text` is a mention *and* part of a link.
        // A `link_destination` reached this way matches no arm and contributes
        // nothing, which is why the destination is read from its own child
        // above rather than by visiting it here.
        for child in node.children(&mut node.walk()) {
            self.inline_node(child, text, row_offset);
        }
    }

    /// Store one reference target as an import row, first mention only.
    fn reference(&mut self, target: &str, row: usize) {
        if target.is_empty() || !self.seen.insert(target.to_string()) {
            return;
        }
        self.symbols.push(Symbol {
            name: target.to_string(),
            kind: SymbolKind::Import,
            file_path: self.file_path.to_string(),
            start_line: row,
            end_line: row,
        });
    }
}

/// The text a reader sees for an inline tree: markup removed, words kept.
///
/// Built by SUBTRACTION rather than reconstruction, because the two are not
/// symmetric here: the inline grammar's leaves mix syntax with text. `[`, `(`
/// and `` ` `` are delimiters, but `.` inside `[BASH.md](BASH.md)` is a
/// character of the name and `#` in a `# C#` heading is a character of the
/// title — all four arrive as unnamed leaves with nothing in the node kind to
/// tell them apart. Rebuilding the text from "the nodes that look like words"
/// therefore drops real characters.
///
/// So this collects the spans that are *definitely* markup — a link's brackets
/// and its destination, an emphasis run's delimiters — and cuts those out of
/// the source, leaving every other byte alone. A construct this walk does not
/// recognise contributes nothing to the cut list, which is the safe direction:
/// the worst case is a heading name that keeps a stray `*`, never one that has
/// lost a word.
fn render_inline_text(root: Node<'_>, text: &str) -> String {
    let mut drops: Vec<(usize, usize)> = Vec::new();
    collect_markup_spans(root, &mut drops);
    if drops.is_empty() {
        return text.to_string();
    }
    drops.sort_unstable();
    let mut out = String::new();
    let mut cursor = 0usize;
    for (start, end) in drops {
        if start > cursor {
            out.push_str(&text[cursor..start]);
        }
        cursor = cursor.max(end);
    }
    if cursor < text.len() {
        out.push_str(&text[cursor..]);
    }
    out
}

/// Accumulate the byte spans of `node`'s subtree that are markdown syntax.
fn collect_markup_spans(node: Node<'_>, drops: &mut Vec<(usize, usize)>) {
    let mut walk = node.walk();
    for child in node.children(&mut walk) {
        match child.kind() {
            // `[text](dest)` / `![alt](dest)`: the brackets and the
            // `(dest)` are syntax, the text between them is not.
            "inline_link" | "image" => {
                let text_child = child_of_kind(child, "link_text")
                    .or_else(|| child_of_kind(child, "image_description"));
                match text_child {
                    Some(text_child) => {
                        drops.push((child.start_byte(), text_child.start_byte()));
                        drops.push((text_child.end_byte(), child.end_byte()));
                        collect_markup_spans(text_child, drops);
                    }
                    None => drops.push((child.start_byte(), child.end_byte())),
                }
            }
            // The reference-style kinds keep their text and drop the brackets
            // and the `[label]`. (`#1074` stores no reference edges for them,
            // but a heading may still contain one and its name must read
            // correctly.)
            "full_reference_link" | "collapsed_reference_link" | "shortcut_link" => {
                match child_of_kind(child, "link_text") {
                    Some(text_child) => {
                        drops.push((child.start_byte(), text_child.start_byte()));
                        drops.push((text_child.end_byte(), child.end_byte()));
                        collect_markup_spans(text_child, drops);
                    }
                    None => drops.push((child.start_byte(), child.end_byte())),
                }
            }
            // The delimiter runs themselves; the words inside stay.
            "emphasis_delimiter" | "code_span_delimiter" => {
                drops.push((child.start_byte(), child.end_byte()));
            }
            // Everything else is a container: descend.
            _ => collect_markup_spans(child, drops),
        }
    }
}

/// The first child of `node` with the given kind.
///
/// Used where the grammar exposes a node as a bare child rather than a field,
/// which `child_by_field_name` cannot see.
fn child_of_kind<'t>(node: Node<'t>, kind: &str) -> Option<Node<'t>> {
    let mut cursor = node.walk();
    node.children(&mut cursor)
        .find(|child| child.kind() == kind)
}

/// A heading's display name: whitespace collapsed, closing ATX hashes removed.
fn heading_text(raw: &str) -> String {
    let collapsed = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    let stripped = collapsed.trim_end_matches('#');
    // The closing sequence only counts when something whitespace-like precedes
    // it; `# C#` keeps its hash, `# Foo ##` loses both.
    let name = if stripped.len() == collapsed.len() {
        collapsed.as_str()
    } else if stripped.is_empty() || stripped.ends_with(' ') {
        stripped
    } else {
        collapsed.as_str()
    };
    name.trim().to_string()
}

/// A link destination as stored: angle brackets removed, encoding left alone.
fn normalize_destination(raw: &str) -> String {
    let trimmed = raw.trim();
    let unangled = trimmed
        .strip_prefix('<')
        .and_then(|rest| rest.strip_suffix('>'))
        .unwrap_or(trimmed);
    unangled.trim().to_string()
}

/// The content of a `code_span`, with its backtick run removed.
///
/// The node's text includes the delimiters, and a span can be opened with any
/// run length (`` ``a`b`` ``), so the opening run's length is what gets removed
/// from both ends.
fn strip_code_delimiters(raw: &str) -> String {
    let opening = raw.len() - raw.trim_start_matches('`').len();
    if opening == 0 {
        return raw.trim().to_string();
    }
    let body = &raw[opening..];
    let closing = body.len() - body.trim_end_matches('`').len();
    body[..body.len() - closing].trim().to_string()
}

/// Is a code-span body worth recording as an identifier mention?
///
/// Two conditions: it must look like a name a lookup could match
/// (`[A-Za-z_][A-Za-z0-9_.\-/]*`, so `src/tui/app/state.rs` and
/// `config.toml` qualify), and it must not be a bare lowercase word.
///
/// The second is a **measured** stoplist, not a guess. Counted with the same
/// block+inline grammars this walk uses (so fenced and indented code
/// contribute nothing — they are not inline content), over this repo's 76
/// markdown files the documents yield 12,974 `code_span` nodes. 6,841 of those
/// bodies pass the identifier regex above, and 2,381 of those are bare
/// all-lowercase single words — dominated by `init` (98), `start` (96),
/// `tasks` (50), `plan` (38), `complete` (22), `create` (21), `description`
/// (20), `finalize` (20) — i.e. the plan tool's own vocabulary written in
/// prose, which no code lookup can ever answer. Dropping that class leaves
/// 4,460 mentions, whose top entries are `config.toml` (66), `add_tasks` (56),
/// `keys.toml` (41), `src/tui/app/state.rs` (36), `memory_search` (30): the
/// identifiers this leg exists to connect.
///
/// The cost, stated rather than hidden: a bare lowercase table name written as
/// `` `symbols` `` is not recorded. Qualifying it (`` `symbols.kind` ``) records
/// it.
fn is_identifier_mention(token: &str) -> bool {
    let mut chars = token.chars();
    match chars.next() {
        Some(c) if c.is_ascii_alphabetic() || c == '_' => {}
        _ => return false,
    }
    if !token
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-' | '/'))
    {
        return false;
    }
    token
        .chars()
        .any(|c| matches!(c, '_' | '.' | '-' | '/') || c.is_ascii_uppercase())
}
