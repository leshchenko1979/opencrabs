//! The code graph's shared vocabulary: symbol rows, call edges, the language
//! dispatch table, and the extractor-semantics stamp.
//!
//! These types are per-graph, not per-language — the node-kind walks that fill
//! them live in [`super::rust`], [`super::python`], [`super::markdown`] and
//! [`super::bash`] (#1073 split the single file once a second language arrived;
//! #1094 added the fourth).

use super::super::types::shebang_is_shell;
use std::path::Path;
use tree_sitter::Node;

/// A symbol extracted from source code.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Symbol {
    pub name: String,
    pub kind: SymbolKind,
    pub file_path: String,
    pub start_line: usize,
    pub end_line: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SymbolKind {
    Function,
    Struct,
    Enum,
    Trait,
    Impl,
    Import,
    Class,
    Method,
    /// A whole-file/module construct. The markdown walk (#1074) claims it: a
    /// heading is a named region of a document, which is the same shape as a
    /// module without a second schema change. Every heading level maps here —
    /// `SymbolKind` has no per-level variant and #1074 adds none — so the kind
    /// says "section", not "h2"; a heading's line range is what tells a reader
    /// where it sits.
    Module,
}

impl std::fmt::Display for SymbolKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SymbolKind::Function => write!(f, "function"),
            SymbolKind::Struct => write!(f, "struct"),
            SymbolKind::Enum => write!(f, "enum"),
            SymbolKind::Trait => write!(f, "trait"),
            SymbolKind::Impl => write!(f, "impl"),
            SymbolKind::Import => write!(f, "import"),
            SymbolKind::Class => write!(f, "class"),
            SymbolKind::Method => write!(f, "method"),
            SymbolKind::Module => write!(f, "module"),
        }
    }
}

/// A call edge: caller function calls callee function.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CallEdge {
    pub caller: String,
    pub callee: String,
    pub file_path: String,
    pub line: usize,
}

/// The extractor semantics a file's graph was written with (#489).
///
/// Bump this whenever a change makes already-stored graph rows wrong: a line
/// computation, a callee normalization, a symbol kind. The content hash cannot
/// observe such a change, so without the stamp a file whose bytes are unchanged
/// keeps rows written by the superseded semantics for as long as it exists.
///
/// 1 — everything before #489: a call site reported at the `call_expression`
///     start, i.e. the receiver's line, and 0-based.
/// 2 — #489: the callee expression's own line, 1-based.
/// 3 — #1073: Python files enter the graph (class/method/import kinds, and a
///     Python callee rule that keeps dotted module paths whole). Files that
///     were indexed as "not a source file" before carry no stamp at all, and
///     nothing but this bump revisits an unchanged file.
/// 4 — #1074: markdown files enter the graph. A `.md` file previously carried
///     no stamp either, so this bump is what makes the ~450 already-indexed
///     documents re-extract instead of staying structurally invisible forever.
/// #1094 (bash) deliberately does NOT bump this to 5, and the reason is
/// mechanical rather than stylistic. This constant's contract is "bump when a
/// change makes already-stored rows WRONG"; bash adds rows and makes none
/// wrong:
///
/// - The Rust, Python and markdown walks are byte-identical to the tree this
///   branched from, and [`Language::for_source`] falls through to
///   [`Language::for_path`] for their suffixes, so every `.rs`/`.py`/`.md`
///   file produces exactly the symbols, edges and imports it produced under 4.
/// - No bash file was ever stamped. Before #1094 `for_path` returned `None`
///   for `.sh`/`.bash`/extensionless, so `is_parseable_source` was false,
///   `extract_and_store` never ran, and `stamp_graph_semantics` was never
///   called for one. Its stamp is therefore `None`.
/// - The re-extract gate in `memory::index` compares
///   `graph_semantics_version(key) != Some(GRAPH_SEMANTICS_VERSION)`, and
///   `None != Some(4)` is true. An unstamped bash file already re-extracts on
///   the first pass that reads it — at 4.
///
/// So a 4 → 5 bump would buy bash nothing (it enters either way) while forcing
/// every already-stamped `.rs`/`.py`/`.md` file in the corpus to be re-parsed
/// and rewritten with byte-identical rows: a cost proportional to the whole
/// corpus for no change in what is stored. The #1074 bump this follows was
/// owed for the opposite reason — markdown *changed* the rows of files that
/// already had a stamp.
pub(crate) const GRAPH_SEMANTICS_VERSION: u32 = 4;

/// The grammar a file is parsed with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Language {
    Rust,
    Python,
    /// Markdown: a reference graph, not a call graph (#1074). Parsed with the
    /// block grammar; [`super::markdown`] re-parses inline content itself.
    Markdown,
    /// Bash / POSIX sh (#1094): function definitions plus a closed-world call
    /// graph. Selected by suffix `.sh`/`.bash`, or — for the half of the fleet
    /// tooling that has no suffix at all — by a `bash`/`sh` shebang.
    Bash,
}

impl Language {
    /// The grammar for `path` by SUFFIX alone, or `None` when no suffix is
    /// registered.
    ///
    /// This is the fast path: it never reads the file. [`Self::for_source`] is
    /// the authoritative selector because 50 of the 79 fleet scripts carry no
    /// suffix at all and can only be recognised by their shebang.
    pub(crate) fn for_path(path: &Path) -> Option<Self> {
        match path.extension().and_then(|ext| ext.to_str()) {
            Some("rs") => Some(Self::Rust),
            Some("py") => Some(Self::Python),
            Some("md") => Some(Self::Markdown),
            Some("sh" | "bash") => Some(Self::Bash),
            _ => None,
        }
    }

    /// The grammar for a file, given its path AND its first bytes.
    ///
    /// Suffix first — the Rust and Python fast paths are untouched. Only when
    /// the suffix matches nothing does the shebang decide, because the fleet's
    /// `oc-*` tools are extensionless (`tools/state/oc-ledger`,
    /// `tools/ship/oc-ship`) and an extension-only dispatch misses the entire
    /// surface worth graphing (#1094 Blocker 1).
    ///
    /// Backup copies (`.bak`) are refused before either test: a
    /// `oc-ship.2026-11-28T093740.bak` is a byte-copy of a live script that
    /// keeps its shebang, so sniffing would index a duplicate of every symbol
    /// in the file it backs up (#1094 Blocker 3). See
    /// [`super::super::types::is_backup_file`].
    pub(crate) fn for_source(path: &Path, source: &str) -> Option<Self> {
        if super::super::types::is_backup_file(&path.to_string_lossy()) {
            return None;
        }
        if let Some(language) = Self::for_path(path) {
            return Some(language);
        }
        // No registered suffix: the first line is the only remaining signal.
        // A path WITH an unregistered suffix (`notes.txt`, `x.json`) is not a
        // shell script even if it happens to start with `#!`, so the shebang
        // tier is reached only for extensionless names.
        if path.extension().is_none() && shebang_is_shell(source) {
            return Some(Self::Bash);
        }
        None
    }

    /// The tree-sitter language for this grammar.
    pub(crate) fn parser_language(self) -> tree_sitter::Language {
        match self {
            Self::Rust => tree_sitter_rust::LANGUAGE.into(),
            Self::Python => tree_sitter_python::LANGUAGE.into(),
            Self::Markdown => tree_sitter_md::LANGUAGE.into(),
            Self::Bash => tree_sitter_bash::LANGUAGE.into(),
        }
    }
}

/// Is `key` a file the code graph can parse, given its body?
///
/// The one predicate the indexing chokepoint gates on, called from both the
/// cold/changed path and the unchanged-content re-extract path in
/// `memory::index` (#1073). A suffix list kept in two places drifts; this one
/// cannot, because it is [`Language::for_source`]. The body is a parameter
/// because a shebang — the only way to recognise half the bash corpus — lives
/// in the content, not the name.
pub(crate) fn is_parseable_source(key: &str, body: &str) -> bool {
    Language::for_source(Path::new(key), body).is_some()
}

/// Would [`Language::for_source`] accept the file at `path`?
///
/// Suffix first, which reads nothing. Only an extensionless name needs the
/// shebang, and that peek is bounded by [`SHEBANG_PEEK_BYTES`] — a shebang is
/// one short line, and the caller is a directory walk that may meet a
/// multi-gigabyte extensionless binary.
///
/// This exists for #1144. The external walk has to decide whether a root
/// ADMITS a file before it can index it, and a bare root's corpus is defined as
/// "what the graph can parse". Re-deriving the suffix list or the shebang rule
/// in the walk is the drift that made the bash graph cover an empty set, so the
/// walk asks this instead and the answer cannot disagree with the extractor.
pub(crate) fn file_is_graph_source(path: &Path) -> bool {
    if Language::for_path(path).is_some() {
        return true;
    }
    path.extension().is_none() && file_has_shell_shebang(path)
}

/// How much of a file the shebang peek reads.
const SHEBANG_PEEK_BYTES: u64 = 256;

/// Does the file at `path` start with a `bash`/`sh` shebang?
///
/// Reads at most [`SHEBANG_PEEK_BYTES`] and applies [`shebang_is_shell`] to the
/// head, so this is the same rule the graph selector applies to a body — never
/// a second opinion about what a shell script is.
pub(crate) fn file_has_shell_shebang(path: &Path) -> bool {
    use std::io::Read;
    let Ok(file) = std::fs::File::open(path) else {
        return false;
    };
    let mut head = Vec::new();
    if file
        .take(SHEBANG_PEEK_BYTES)
        .read_to_end(&mut head)
        .is_err()
    {
        return false;
    }
    // Lossy on purpose: a first line that is not UTF-8 cannot carry a valid
    // shebang, and the replacement characters make `shebang_is_shell` refuse it.
    shebang_is_shell(&String::from_utf8_lossy(&head))
}

/// The UTF-8 text of a node, or `""` for a node spanning invalid UTF-8.
pub(crate) fn node_text<'a>(node: Node<'_>, source: &'a str) -> &'a str {
    node.utf8_text(source.as_bytes()).unwrap_or("")
}
