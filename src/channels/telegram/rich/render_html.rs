//! Render the AST to Telegram HTML — the fallback path used when the rich
//! `sendRichMessage` API is unavailable or rejects a message.
//!
//! Telegram HTML has no table/heading/list tags, so structure is approximated:
//! headings become bold, lists become bullet/number/checkbox lines, and tables
//! become an aligned monospace grid inside `<pre>`. Inline styling is preserved
//! everywhere except inside table cells (preformatted text can't carry tags).

use super::ast::{Align, Block, Inline, List, MermaidResult, Table};
use super::mermaid;
use super::parse::parse_markdown;
use crate::channels::telegram::markdown::escape_html;

/// Render a block list to a Telegram-HTML string. Block-level elements are
/// separated by a blank line so paragraphs, headings, lists, and tables keep
/// their breathing room (the source markdown's paragraph breaks); list items
/// themselves stay single-spaced.
pub(super) fn render_html(blocks: &[Block]) -> String {
    render_html_inner(blocks, false, &mermaid::MermaidStyle::from_config())
}

/// Like [`render_html`] but wraps every paragraph in `<p>` tags and drops the
/// `\n\n` separator (the tags provide their own spacing). Used by the
/// chrome_rich path where Telegram's HTML renderer expects native paragraph
/// elements inside `<details>` blocks.
pub(super) fn render_html_p(blocks: &[Block]) -> String {
    render_html_inner(blocks, true, &mermaid::MermaidStyle::from_config())
}

fn render_html_inner(blocks: &[Block], wrap_p: bool, style: &mermaid::MermaidStyle) -> String {
    let sep = if wrap_p { "" } else { "\n\n" };
    blocks
        .iter()
        .map(|b| render_block(b, wrap_p, style))
        .collect::<Vec<_>>()
        .join(sep)
        .trim()
        .to_string()
}

fn render_block(block: &Block, wrap_p: bool, style: &mermaid::MermaidStyle) -> String {
    match block {
        Block::Heading { level, content } => {
            // No heading tags in Telegram HTML: bold, and italicize deeper
            // headings (level >= 3) so the hierarchy stays visible.
            let inner = render_inlines(content, wrap_p);
            let styled = if *level >= 3 {
                format!("<b><i>{inner}</i></b>")
            } else {
                format!("<b>{inner}</b>")
            };
            // wrap_p: a heading is a block too; without its own <p> two
            // consecutive headings merge into one line in the rich dialect.
            if wrap_p {
                format!("<p>{styled}</p>")
            } else {
                styled
            }
        }
        Block::Paragraph(content) => {
            let inner = render_inlines(content, wrap_p);
            if wrap_p {
                format!("<p>{inner}</p>")
            } else {
                inner
            }
        }
        Block::List(list) => render_list(list, 0, wrap_p, style),
        Block::Table(table) => render_table(table),
        Block::Code { lang, text } => match lang {
            Some(l) => format!(
                "<pre><code class=\"language-{}\">{}</code></pre>",
                escape_html(l),
                escape_html(text)
            ),
            None => format!("<pre><code>{}</code></pre>", escape_html(text)),
        },
        // Resolved mermaid fence (#1044): embed the rendered image, or degrade
        // to a legible failure block. Both HTML shapes are built in
        // super::mermaid so the escaping stays in one place.
        Block::Mermaid { source, result } => match result {
            MermaidResult::Image(url) => super::mermaid::image_html(url),
            // Locally-rendered PNG bytes are delivered via the multipart
            // markdown path, never through vector HTML `<img>` (Telegram
            // rejects it). This arm is a defensive fallback — but a
            // SUCCESSFUL render is never discarded as a failure (owner
            // directive 2026-09-10 03:56Z): degrade to the clamped-image
            // note plus a small hatch link the reader can open in a
            // browser. Broken fences keep the legible failure block.
            MermaidResult::ImageBytes(_) => {
                super::mermaid::rendered_image_note(
                    "open the svg link for the full-size vector",
                    source,
                ) + &super::mermaid::svg_link_html(style, source)
            }
            // #189: same split as the markdown path — a transient failure
            // offers the svg hatch (the response had already passed the
            // image check, so the render may exist server-side), while a
            // deterministic parse rejection does not. #1741: the transient
            // headline also says the failure is the renderer's, not the
            // diagram's syntax.
            MermaidResult::Failed(err) => {
                super::mermaid::failure_html_transport(err, source)
                    + &super::mermaid::svg_link_html(style, source)
            }
            MermaidResult::ParseError(err) => super::mermaid::failure_html(err, source),
        },
        Block::Quote(inner) => format!(
            "<blockquote>{}</blockquote>",
            render_html_inner(inner, wrap_p, style)
        ),
        Block::Math(expr) => format!("<pre>{}</pre>", escape_html(expr)),
        Block::Divider => "──────────".to_string(),
        // Telegram HTML has no <details> — render as flat indented blocks
        // with a bold summary header so content is still visible.
        Block::Details {
            summary,
            blocks,
            open: _,
        } => {
            let summary_html = render_inlines(summary, wrap_p);
            let body = render_html_inner(blocks, wrap_p, style);
            format!(
                "<b>▸ {summary_html}</b>\n{}",
                body.lines()
                    .map(|l| format!("  {l}"))
                    .collect::<Vec<_>>()
                    .join("\n")
            )
        }
    }
}

/// Render a list to single-spaced lines. Nested child blocks (typically a
/// deeper list) are indented under their item. When `wrap_p` is set (the rich
/// `sendRichMessage` dialect, where a bare newline is just whitespace), every
/// line instead gets its own `<p>` so items keep their line breaks, and child
/// blocks are rendered in the same dialect.
fn render_list(list: &List, depth: usize, wrap_p: bool, style: &mermaid::MermaidStyle) -> String {
    let pad = "  ".repeat(depth);
    let mut lines = Vec::new();
    for (idx, item) in list.items.iter().enumerate() {
        let bullet = match item.task {
            Some(true) => "☑".to_string(),
            Some(false) => "☐".to_string(),
            None if list.ordered => format!("{}.", idx + 1),
            None => "•".to_string(),
        };
        let line = format!("{pad}{bullet} {}", render_inlines(&item.content, wrap_p));
        lines.push(if wrap_p {
            format!("<p>{line}</p>")
        } else {
            line
        });
        for child in &item.children {
            match child {
                Block::List(inner) => lines.push(render_list(inner, depth + 1, wrap_p, style)),
                other if wrap_p => lines.push(render_block(other, true, style)),
                other => lines.push(format!("{pad}  {}", render_block(other, false, style))),
            }
        }
    }
    lines.join(if wrap_p { "" } else { "\n" })
}

/// Width (monospace chars) up to which an aligned grid fits a typical phone.
/// Wider tables render as responsive cards / key-value lists instead, so they
/// never overflow the narrow Telegram or Web view (where a `<pre>` grid would
/// horizontal-scroll). The TUI sizes columns to the terminal; Telegram can't,
/// so this is how a "fits the view" table looks on messengers.
const NARROW_TABLE_WIDTH: usize = 40;

fn render_table(table: &Table) -> String {
    let cols = table.header.len();
    let header: Vec<String> = table.header.iter().map(|c| plain(c)).collect();
    let rows: Vec<Vec<String>> = table
        .rows
        .iter()
        .map(|r| r.iter().map(|c| plain(c)).collect())
        .collect();

    // Column widths from the widest plain-text cell in each column.
    let mut width = vec![0usize; cols];
    for (i, h) in header.iter().enumerate() {
        width[i] = width[i].max(h.chars().count());
    }
    for row in &rows {
        for (i, c) in row.iter().enumerate().take(cols) {
            width[i] = width[i].max(c.chars().count());
        }
    }

    // Width of one rendered grid line (columns + " | " separators). If it fits
    // a phone, keep the compact aligned grid; otherwise switch to a layout that
    // can't overflow: a key/value list for 2-column tables, cards for wider.
    let grid_width = width.iter().sum::<usize>() + cols.saturating_sub(1) * 3;
    if grid_width <= NARROW_TABLE_WIDTH {
        return render_grid(table, &header, &rows, &width);
    }
    if cols <= 2 {
        return render_key_value(table);
    }
    render_cards(table)
}

/// Compact aligned `<pre>` grid — used for tables narrow enough to fit a phone.
fn render_grid(table: &Table, header: &[String], rows: &[Vec<String>], width: &[usize]) -> String {
    let cols = width.len();
    let fmt = |cells: &[String]| -> String {
        width
            .iter()
            .enumerate()
            .map(|(i, w)| {
                let cell = cells.get(i).map(String::as_str).unwrap_or("");
                let align = table.align.get(i).copied().unwrap_or(Align::None);
                let padded = pad_cell(cell, *w, align);
                if i + 1 < cols {
                    format!("{} | ", padded)
                } else {
                    padded
                }
            })
            .collect()
    };
    let sep: String = width
        .iter()
        .map(|w| "-".repeat(*w))
        .collect::<Vec<_>>()
        .join("-+-");
    let mut lines = vec![fmt(header), sep];
    for row in rows {
        lines.push(fmt(row));
    }
    format!("<pre>{}</pre>", escape_html(&lines.join("\n")))
}

/// One- or two-column table → a `key: value` list. The header row is dropped
/// because the columns are self-labelling (e.g. "Total commits: 52"). Wraps
/// naturally on any width; inline formatting is preserved (not inside `<pre>`).
///
/// An EMPTY first cell is a CONTINUATION row, not a label: the compaction card
/// hangs the names under the row that counts them (`|  | names |`), so a row
/// whose label is blank renders the value alone. Emitting `<b></b>: value`
/// would leave a bare leading colon where the label was deliberately omitted.
fn render_key_value(table: &Table) -> String {
    // Cells come from single table lines and never contain a soft break, so
    // the wrap_p dialect flag is irrelevant here (false = no-op).
    let render = |inl: &[Inline]| render_inlines(inl, false);
    table
        .rows
        .iter()
        .map(|row| {
            let label = row.first().map(|c| render(c)).unwrap_or_default();
            match row.get(1) {
                Some(val) if label.is_empty() => render(val),
                Some(val) => format!("<b>{label}</b>: {}", render(val)),
                None => format!("<b>{label}</b>"),
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// 3+ column table → one card per row that never overflows: the first cell is
/// the bold title, the rest become "Header: value" lines. Inline formatting is
/// preserved.
fn render_cards(table: &Table) -> String {
    // Cells never contain soft breaks (single source lines): false is a no-op.
    let render = |inl: &[Inline]| render_inlines(inl, false);
    table
        .rows
        .iter()
        .map(|row| {
            let mut card = vec![format!(
                "<b>{}</b>",
                row.first().map(|c| render(c)).unwrap_or_default()
            )];
            for (i, cell) in row.iter().enumerate().skip(1) {
                let label = table.header.get(i).map(|h| plain(h)).unwrap_or_default();
                card.push(format!("{label}: {}", render(cell)));
            }
            card.join("\n")
        })
        .collect::<Vec<_>>()
        .join("\n\n")
}

fn pad_cell(s: &str, width: usize, align: Align) -> String {
    let len = s.chars().count();
    if len >= width {
        return s.to_string();
    }
    let total = width - len;
    match align {
        Align::Right => format!("{}{}", " ".repeat(total), s),
        Align::Center => {
            let left = total / 2;
            format!("{}{}{}", " ".repeat(left), s, " ".repeat(total - left))
        }
        Align::Left | Align::None => format!("{}{}", s, " ".repeat(total)),
    }
}

fn render_inlines(inlines: &[Inline], wrap_p: bool) -> String {
    let mut s = String::new();
    for i in inlines {
        render_inline(i, &mut s, wrap_p);
    }
    s
}

fn render_inline(inline: &Inline, s: &mut String, wrap_p: bool) {
    match inline {
        // Soft line breaks inside a paragraph (#1142): the classic HTML
        // dialect renders a literal `\n` as a line break, so it passes
        // through; the rich dialect collapses a bare newline to whitespace,
        // so it becomes an explicit `<br>`. Code/math spans keep `\n` as-is
        // in both dialects (a newline inside inline code is data, not a
        // break).
        Inline::Text(t) => {
            let esc = escape_html(t);
            if wrap_p {
                s.push_str(&soft_breaks_to_br(&esc));
            } else {
                s.push_str(&esc);
            }
        }
        Inline::Bold(c) => wrap(s, "<b>", c, "</b>", wrap_p),
        Inline::Italic(c) => wrap(s, "<i>", c, "</i>", wrap_p),
        Inline::Underline(c) => wrap(s, "<u>", c, "</u>", wrap_p),
        Inline::Strike(c) => wrap(s, "<s>", c, "</s>", wrap_p),
        // Classic Telegram HTML has no <sub>; keep the content and drop the
        // tag so a downgraded rich message never shows its own markup.
        Inline::Sub(c) => {
            if wrap_p {
                wrap(s, "<sub>", c, "</sub>", wrap_p);
            } else {
                for x in c {
                    render_inline(x, s, wrap_p);
                }
            }
        }
        Inline::Code(t) | Inline::Math(t) => {
            s.push_str("<code>");
            s.push_str(&escape_html(t));
            s.push_str("</code>");
        }
        Inline::Link { content, url } => {
            // #1345: a link to a LOCAL PATH is dead where the reader taps it —
            // Telegram has no file system. The label is what he can act on, so
            // the anchor collapses to its own words rather than pointing at
            // `/tmp/…` on the host. Measured 2026-12-31: a hand-over document
            // went out as `<a href="/tmp/annotate/svodka-problem-31-12.html">`
            // in `msg=40695` while the bytes sat in `msg=40696`.
            if crate::utils::image::is_local_path_target(url) {
                for c in content {
                    render_inline(c, s, wrap_p);
                }
                return;
            }
            s.push_str(&format!("<a href=\"{}\">", escape_html(url)));
            for c in content {
                render_inline(c, s, wrap_p);
            }
            s.push_str("</a>");
        }
    }
}

fn wrap(s: &mut String, open: &str, content: &[Inline], close: &str, wrap_p: bool) {
    s.push_str(open);
    for c in content {
        render_inline(c, s, wrap_p);
    }
    s.push_str(close);
}

/// Flatten inline content to plain text (used for table cells, which can't
/// carry styling tags inside `<pre>`).
fn plain(inlines: &[Inline]) -> String {
    let mut s = String::new();
    for i in inlines {
        plain_one(i, &mut s);
    }
    s
}

fn plain_one(inline: &Inline, s: &mut String) {
    match inline {
        Inline::Text(t) | Inline::Code(t) | Inline::Math(t) => s.push_str(t),
        Inline::Bold(c)
        | Inline::Italic(c)
        | Inline::Underline(c)
        | Inline::Strike(c)
        | Inline::Sub(c) => {
            for x in c {
                plain_one(x, s);
            }
        }
        Inline::Link { content, .. } => {
            for x in content {
                plain_one(x, s);
            }
        }
    }
}

/// Whether `s` (which starts at a `<`) is markup this renderer itself emits.
///
/// This is a **closed** whitelist, not a `find('>')` scan (#1221). The
/// function's contract is that its input is already escaped, but that contract
/// was unenforced: `paragraph_html` is `pub(crate)` and a caller that skips
/// `escape_html` hands us raw model text, where `<<bip>>` decomposes as
/// literal `<` + `<bip>` + `>` and the inner `<bip>` was copied through as a
/// tag. Telegram drops the unknown tag and the reader sees a bare `<>`.
/// Enumerating what may pass is the only shape that survives a future caller
/// forgetting to escape; anything else is data and is escaped.
///
/// The `tg-` prefix covers Telegram's own inline emoji/spoiler tags. A closing
/// tag (`</b>`) and a self-closing/attributed form (`<a href="…">`,
/// `<blockquote expandable>`, `<pre><code …>`) both qualify by name.
fn is_renderer_tag(s: &str) -> bool {
    // The renderer's whole vocabulary, not a sample of it: a real tag missing
    // here would be escaped and ship as visible `&lt;blockquote>`, which is a
    // worse failure than the one this guard fixes. Everything outside this set
    // is data.
    const TAGS: [&str; 17] = [
        "a",
        "audio",
        "b",
        "blockquote",
        "br",
        "code",
        "details",
        "hr",
        "i",
        "img",
        "p",
        "pre",
        "s",
        "sub",
        "summary",
        "u",
        "video",
    ];
    let Some(rest) = s.strip_prefix('<') else {
        return false;
    };
    let rest = rest.strip_prefix('/').unwrap_or(rest);
    let end = rest
        .find(|c: char| !c.is_ascii_alphanumeric() && c != '-')
        .unwrap_or(rest.len());
    let name = &rest[..end];
    if name.is_empty() {
        return false;
    }
    TAGS.iter().any(|&t| t.eq_ignore_ascii_case(name)) || name.starts_with("tg-")
}

/// The single owner of the rich dialect's soft-break rule.
///
/// The rich `sendRichMessage` dialect collapses a bare newline to whitespace
/// (#1142), so a soft break inside a paragraph must be an explicit `<br>`.
/// The AST renderer's `Inline::Text` arm delegates here, and the hand-rolled
/// `<p>` sites build their paragraphs through [`paragraph_html`] — one rule,
/// one home.
///
/// `fragment` should already be escaped (see [`escape`]), so the only tags it
/// carries are markup generated downstream and `<code>` spans are copied
/// verbatim: a newline inside inline code is data, not a break.
///
/// That contract is now **enforced here** rather than trusted (#1221): only
/// [`is_renderer_tag`] passes through, every other `<` is escaped as data, and
/// a `<<…>>` span — lawful `<<react:emoji>>` / `<<suggest_options:…>>` syntax,
/// never markup — is exempted before any tag handling so it can never be
/// decomposed into tags by this or any future caller.
pub(crate) fn soft_breaks_to_br(fragment: &str) -> String {
    // The rule itself: the one place a soft break becomes an explicit break.
    fn br(s: &str) -> String {
        s.replace('\n', "<br>")
    }
    let mut out = String::with_capacity(fragment.len());
    let mut rest = fragment;
    while let Some(i) = rest.find('<') {
        // Text before the tag: soft breaks apply.
        out.push_str(&br(&rest[..i]));
        let tail = &rest[i..];
        // Directive span first (#1221): `<<…>>` is the reaction /
        // suggest_options syntax, and its body is never a tag. Escaped as a
        // unit so no `<` inside it can be read as an opener. An unterminated
        // `<<` is left to the normal path below (it is text, not a directive).
        if tail.starts_with("<<")
            && let Some(end) = tail.find(">>")
        {
            // Escape first, then apply the break rule: `br` introduces a real
            // `<br>`, which escaping afterwards would turn into visible text.
            // A directive is normally one line, but a span that happens to
            // carry one must still break like any other text.
            let span = &tail[..end + 2];
            out.push_str(&br(&span.replace('<', "&lt;").replace('>', "&gt;")));
            rest = &tail[end + 2..];
            continue;
        }
        if tail.starts_with("<!--") {
            // A comment is invisible markup, so it must stay invisible: escaping
            // it would print `&lt;!-- … -->` to the reader. Copy the whole
            // comment through; an unterminated one is not a comment, so it
            // falls through to the data path below and is escaped.
            match tail.find("-->") {
                Some(end) => {
                    out.push_str(&tail[..end + 3]);
                    rest = &tail[end + 3..];
                }
                None => {
                    out.push_str("&lt;");
                    rest = &tail[1..];
                }
            }
        } else if tail.starts_with("<code>") {
            match tail.find("</code>") {
                Some(end) => {
                    out.push_str(&tail[..end + "</code>".len()]);
                    rest = &tail[end + "</code>".len()..];
                }
                None => {
                    // Unterminated span: the remainder is code.
                    out.push_str(tail);
                    return out;
                }
            }
        } else if is_renderer_tag(tail) {
            // Markup this renderer emits — copy it through and keep scanning.
            match tail.find('>') {
                Some(end) => {
                    out.push_str(&tail[..end + 1]);
                    rest = &tail[end + 1..];
                }
                None => {
                    out.push_str(tail);
                    return out;
                }
            }
        } else {
            // Not our markup: data that arrived unescaped. Escape it so it can
            // never be read as a tag — this is the #1221 defect. An unterminated
            // `<<` escapes BOTH brackets, or the second `<` would be re-read as
            // an opener on the next pass and could still match a real tag name.
            let len = if tail.starts_with("<<") { 2 } else { 1 };
            out.push_str(&"&lt;".repeat(len));
            rest = &tail[len..];
        }
    }
    out.push_str(&br(rest));
    out
}

/// Wrap an already-escaped, inline-formatted fragment as a rich-dialect
/// paragraph.
///
/// The `<p>` is hand-rolled rather than routed through the markdown AST
/// renderer: that renderer escapes its input, which would mangle an
/// already-tagged fragment (`<code>` would arrive as `&lt;code&gt;`). Keeping
/// the wrap here means the soft-break rule lives in exactly one place.
pub(crate) fn paragraph_html(fragment: &str) -> String {
    format!("<p>{}</p>", soft_breaks_to_br(fragment))
}

/// Parse `text` and render it as Telegram HTML in one call (the fallback path).
pub(crate) fn markdown_to_html(text: &str) -> String {
    render_html(&parse_markdown(text))
}

/// Like [`markdown_to_html`] but wraps paragraphs in `<p>` tags. Used by the
/// chrome_rich path where Telegram expects native paragraph elements.
pub(crate) fn markdown_to_html_p(text: &str) -> String {
    render_html_p(&parse_markdown(text))
}

/// Parse `text`, resolve any mermaid fences to rendered images (or legible
/// failure blocks) via [`mermaid::resolve_blocks`], and render the result as
/// Telegram HTML. Async because mermaid pre-validation makes an HTTP call to
/// the renderer. This is the FALLBACK path, used when the primary
/// markdown+media send fails (e.g. a Bot API server < 10.2 without the
/// `media` field); the primary path keeps tables native via the markdown
/// dialect's `media` array (#1044).
///
/// Gated on [`mermaid::should_render_mermaid`]: when the feature is off or
/// the text has no mermaid fence, no HTTP is made and the output equals
/// [`markdown_to_html`]. Every chrome surface that can embed images renders
/// prose through this pair (or the `_p` variant) so a mermaid fence in plan
/// prose degrades exactly like one in a final reply (#1142).
pub(crate) async fn markdown_to_html_mermaid(text: &str) -> String {
    let blocks = parse_markdown(text);
    let resolved = if mermaid::should_render_mermaid(text) {
        mermaid::resolve_blocks(blocks).await
    } else {
        blocks
    };
    render_html(&resolved)
}

/// Like [`markdown_to_html_mermaid`] but wraps paragraphs in `<p>` tags (and
/// renders soft line breaks as `<br>`): the rich `sendRichMessage` HTML
/// dialect used by the plan card's prose bodies (#1142).
pub(crate) async fn markdown_to_html_mermaid_p(text: &str) -> String {
    let blocks = parse_markdown(text);
    let resolved = if mermaid::should_render_mermaid(text) {
        mermaid::resolve_blocks(blocks).await
    } else {
        blocks
    };
    render_html_p(&resolved)
}

#[cfg(test)]
mod tests {
    use super::*;

    // #134 family, owner directive 03:56Z: the whole-message HTML fallback
    // stops discarding a successful render — ImageBytes yields the
    // rendered-image note + the shared svg hatch link. Broken fences keep the failure
    // block. Direct render_html() (module-internal), no resolver involved.

    #[test]
    fn image_bytes_arm_yields_note_and_svg_link_not_failure() {
        let blocks = vec![Block::Mermaid {
            source: "graph TD\n    A --> B".into(),
            result: MermaidResult::ImageBytes(vec![0x89, b'P']),
        }];
        let html = render_html(&blocks);
        assert!(
            html.contains("Diagram rendered as image"),
            "ImageBytes must yield the rendered-image note banner. Got:\n{html}"
        );
        assert!(
            html.contains("<a href=\"https://mermaid.ink/svg/"),
            "the note must carry the svg link. Got:\n{html}"
        );
        assert!(
            !html.contains("could not be rendered"),
            "a SUCCESSFUL render must not read as a failure. Got:\n{html}"
        );
    }

    #[test]
    fn parse_error_arm_still_yields_the_failure_block() {
        let blocks = vec![Block::Mermaid {
            source: "graph TD\n    A -->".into(),
            result: MermaidResult::ParseError("Parse error on line 2".into()),
        }];
        let html = render_html(&blocks);
        assert!(
            html.contains("Mermaid diagram could not be rendered"),
            "broken fences keep the legible failure block. Got:\n{html}"
        );
        assert!(
            !html.contains("mermaid.ink/svg/"),
            "no svg link for a render that never happened. Got:\n{html}"
        );
    }

    #[test]
    fn a_local_path_link_renders_as_its_own_label_not_an_anchor() {
        // #1345 acceptance 2, the HTML-FALLBACK leg — the one that shipped the
        // defect. Measured 2026-12-31 (thread 33653): `sendRichMessage` refused
        // with `RICH_MESSAGE_PHOTO_INVALID`, the reply fell back to this html
        // dialect, and `msg=40695` went out carrying
        // `<a href="/tmp/annotate/svodka-problem-31-12.html">Открыть сводку</a>`
        // — a link that opens nothing in Telegram, in the message the reader was
        // given. The whole output is asserted here, exactly as the live body
        // would carry it, so the fix cannot pass by moving the anchor somewhere
        // else in the message.
        let html =
            markdown_to_html("**[Открыть сводку](/tmp/annotate/svodka-problem-31-12.html)**");
        assert!(
            !html.contains("/tmp/") && !html.contains("href="),
            "no local path may be published as a link target. Got:\n{html}"
        );
        assert!(
            html.contains("Открыть сводку"),
            "the anchor text is what the reader can act on, so it must survive. Got:\n{html}"
        );
        // The other two shapes keep their anchors: a remote link is Telegram's
        // to resolve and a relative target is prose, so neither may be eaten.
        let remote = markdown_to_html("[docs](https://example.com/a.pdf)");
        assert!(
            remote.contains("<a href=\"https://example.com/a.pdf\">docs</a>"),
            "a remote link keeps its anchor. Got:\n{remote}"
        );
        let relative = markdown_to_html("[x](docs/a.md)");
        assert!(
            relative.contains("<a href=\"docs/a.md\">x</a>"),
            "a relative target is prose, not a local path. Got:\n{relative}"
        );
        // A `tg://document` embed is the RICH plane's own channel and must not
        // be collapsed: that is how a document rides the media array (#820), and
        // the guard is deliberately narrow enough to leave it alone.
        let embed = markdown_to_html("![Q3](tg://document?id=doc0)");
        assert!(
            embed.contains("tg://document"),
            "a tg:// document embed is not a local path — its target survives. Got:\n{embed}"
        );
    }

    #[test]
    fn failed_arm_yields_the_svg_hatch() {
        // #189 Leg 4: a TRANSIENT failure (transport/infra) offers the escape
        // hatch — the response had already passed the `2xx + image/*` check
        // before the body was lost, so the render very likely exists
        // server-side. This is the arm the owner's dropped #180 diagram hit.
        let blocks = vec![Block::Mermaid {
            source: "flowchart TD\n    A --> B".into(),
            result: MermaidResult::Failed("diagram renderer dropped the image".into()),
        }];
        let html = render_html(&blocks);
        assert!(
            html.contains("Renderer failure, not a syntax error"),
            "the transient failure keeps the legible block. Got:\n{html}"
        );
        assert!(
            html.contains("<a href=\"https://mermaid.ink/svg/"),
            "a transient failure must offer the svg hatch. Got:\n{html}"
        );
        assert!(
            html.contains("diagram renderer dropped the image"),
            "the renderer note must survive. Got:\n{html}"
        );
    }
}
