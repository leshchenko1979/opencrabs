//! Mermaid diagram rendering for Telegram rich messages (#1044).
//!
//! Model output frequently carries ```mermaid fences. They are embedded via
//! `sendRichMessage`: the PRIMARY path is the markdown input mode plus the
//! Bot API 10.2 `media` field (`tg://photo?id=` references), which keeps any
//! tables in the message native; the HTML input mode (`<img>`) is the
//! fallback for servers without the `media` field. A broken image URL makes
//! the whole send fail with `RICH_MESSAGE_PHOTO_NO_MEDIA_FOUND`, so before
//! delivery each fence is pre-validated against the renderer (mermaid.ink):
//! the render's PNG bytes are fetched by us and uploaded via multipart
//! (`attach://`), so Telegram never fetches a third-party URL. A request
//! ladder keeps the render inside Telegram's photo box (natural size first,
//! then a proportional 1200px width clamp); anything else degrades to a
//! legible failure block (the renderer's error note plus the original
//! source) instead of killing the message. Pre-validation never panics or
//! hangs; failure paths yield [`MermaidResult::Failed`].

use super::ast::Block;
pub use super::ast::MermaidResult;
use crate::channels::telegram::markdown::escape_html;
use crate::tui::render::theme;
use futures::FutureExt;
use futures::future::BoxFuture;
use serde_json::json;
use std::collections::HashMap;
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

// ── Channel-agnostic Mermaid vocabulary (#326) ──
//
// The pure fence parser lives in `crate::utils::mermaid` so core can validate
// model output without depending on this channel. Re-exported here so the
// channel's own callers and the test files importing from `rich::mermaid` keep
// one import path per name (house style, see `rich/mod.rs`).
pub(crate) use crate::utils::mermaid::{
    find_mermaid_fences, has_mermaid_fence, looks_like_mermaid_source,
};

/// Base URL of the mermaid.ink image renderer. The diagram source is
/// base64url-appended. NOTE: this sends the diagram text to a third party.
const MERMAID_INK_BASE: &str = "https://mermaid.ink/img/";
/// Vector endpoint base for [`ink_url_svg`].
pub(crate) const MERMAID_INK_SVG_BASE: &str = "https://mermaid.ink/svg/";

/// Ladder rung 2's width clamp: `width` scales the render proportionally
/// (measured: the stress case goes 1611×3727 → 1200×2776), so a single clamp
/// rung covers any realistic aspect ratio without a local redraw.
const MERMAID_INK_CLAMP_WIDTH: &str = "width=1200";

/// The `surface_code` colour `auto` falls back to when the active theme has
/// no RGB form (an index or named colour the terminal resolves itself).
/// Matches `crate::tui::render::palette::SURFACE_CODE`, the `crab-dark`
/// default.
const AUTO_SURFACE_HEX: &str = "#282d37";

/// Relative luminance below which a surface counts as dark (#318). The
/// midpoint of WCAG's 0..=1 range: a surface lighter than mid-grey takes the
/// light glyph palette, a darker one the dark palette.
const DARK_SURFACE_LUMINANCE: f64 = 0.5;

/// The mermaid theme names mermaid.ink accepts. Anything else is a config
/// typo, and falls back to the luminance-derived default with a warning.
const MERMAID_THEME_NAMES: [&str; 5] = ["default", "dark", "neutral", "forest", "base"];

/// The `themeVariables` mermaid.ink actually honours, each proven by a
/// single-key wire probe against a fixed baseline (base md5 `5780049e88a8`).
///
/// Five further keys were probed and moved ZERO pixels — `primaryColor`,
/// `primaryBorderColor`, `secondaryColor`, `background`,
/// `edgeLabelBackground` — and are deliberately absent: emitting them would
/// enlarge every payload for no effect.
#[derive(Debug, Clone)]
pub(crate) struct Palette {
    pub(crate) line: String,
    pub(crate) node_border: String,
    pub(crate) main_bkg: String,
    pub(crate) cluster_bkg: String,
    pub(crate) cluster_border: String,
    pub(crate) text: String,
}

/// How one mermaid render is styled (#318): the glyph palette, the opaque
/// background, and the connector and fill colours that palette carries.
///
/// Before #318 the renderer was asked for a bare `?type=png`, so mermaid.ink
/// returned an RGBA PNG whose background is fully transparent — and a dark
/// client composited mermaid's LIGHT palette onto WHITE (owner report
/// 2026-09-18: "My tg is dark, but the mermaids are white"). `bgColor` is the
/// parameter that removes the transparency; `theme` only selects the glyph
/// palette, and `theme=dark` ALONE makes things worse (light glyphs on the
/// still-transparent white). Both must travel together.
///
/// mermaid.ink accepts the diagram either as base64url of the raw source or as
/// base64url of a JSON **state object**, and only the JSON form carries
/// `themeVariables` — the plain-code form ignores it silently (measured:
/// `lineColor: #ff0000` moved 0 px as code, 180 px as JSON). So [`payload`]
/// always emits the JSON form, and `theme` and `themeVariables` ride inside it
/// while `bgColor` and `width` stay query parameters ([`query`]).
///
/// [`payload`]: MermaidStyle::payload
/// [`query`]: MermaidStyle::query
#[derive(Debug, Clone)]
pub(crate) struct MermaidStyle {
    /// The mermaid glyph palette name.
    pub(crate) theme: &'static str,
    /// Opaque background as BARE 6-hex (no `#`), or `None` for the pre-#318
    /// transparent look. Bare is not cosmetic: mermaid.ink SILENTLY ignores a
    /// `#`-prefixed, percent-encoded, named or wrong-length `bgColor` and
    /// hands back a transparent PNG — the original defect, invisibly.
    /// [`resolve_bg`] is the only writer.
    pub(crate) bg: Option<String>,
    pub(crate) palette: Palette,
}

impl MermaidStyle {
    /// Resolve the style from `[channels.telegram]` plus the ACTIVE TUI
    /// theme. Both keys default to `auto`, which means "follow the theme the
    /// app is already drawing with" — the Telegram Bot API exposes no client
    /// dark/light preference, so the server's own surface is the only honest
    /// reference available.
    pub(crate) fn from_config() -> Self {
        let tg = &crate::config::Config::current().channels.telegram;
        Self::from_values(&tg.mermaid_theme, &tg.mermaid_bg)
    }

    /// [`from_config`] against explicit values, so the normalisation rules are
    /// unit-testable without touching the process-global config.
    ///
    /// [`from_config`]: MermaidStyle::from_config
    pub(crate) fn from_values(theme_cfg: &str, bg_cfg: &str) -> Self {
        let surface_color = theme::active().colors.surface_code;
        let (surface_hex, dark) = match theme::hex_of(surface_color) {
            Some(hex) => (
                hex,
                theme::relative_luminance(surface_color) < DARK_SURFACE_LUMINANCE,
            ),
            // No portable hex: the terminal resolves this colour against its
            // own palette, so fall back to the crab-dark surface as a dark
            // one rather than guessing.
            None => (AUTO_SURFACE_HEX.to_string(), true),
        };
        Self {
            theme: resolve_theme_name(theme_cfg, dark),
            bg: resolve_bg(bg_cfg, &surface_hex),
            palette: Palette::for_surface(&surface_hex, dark),
        }
    }

    /// The query string for one request: `?type=png`, then the opaque
    /// background when one is set, then `extra`.
    ///
    /// `extra` is empty for the natural-size rung — no width or scale
    /// override, so mermaid.ink returns the diagram at its intrinsic
    /// Chromium/ELK render size (the 44-node stress case: 1611×3727; the old
    /// `width=1600&scale=2` override doubled that to 3200×7404, past
    /// Telegram's photo box) — and the clamp width for the clamp rung. The
    /// SVG link builds through the same call, so the vector and the embedded
    /// PNG can never disagree about the render.
    pub(crate) fn query(&self, extra: &str) -> String {
        let mut q = String::from("?type=png");
        if let Some(bg) = &self.bg {
            q.push_str("&bgColor=");
            q.push_str(bg);
        }
        if !extra.is_empty() {
            q.push('&');
            q.push_str(extra);
        }
        q
    }

    /// The base64url payload for one diagram: mermaid.ink's JSON state object,
    /// carrying the source and the `mermaid` config (theme + palette).
    ///
    /// `themeVariables` MUST sit INSIDE the `mermaid` object. mermaid.ink
    /// reads the top-level `mermaid` key as the mermaid CONFIG and ignores
    /// every other top-level key but `code`/`autoSync`/`updateDiagram`, so a
    /// top-level `themeVariables` is silently discarded. Measured on the wire
    /// 2026-09-19, same diagram, same `?type=png&bgColor=282d37`: hoisting the
    /// palette to the top level renders BYTE-IDENTICAL to a payload carrying
    /// no palette at all (19802 B, zero `#ffffff` pixels, connector contrast
    /// 9.22:1); the nested form lands it (20318 B, 95 `#ffffff` pixels,
    /// connector contrast 13.81:1). Nested is the only form that reaches the
    /// renderer.
    ///
    /// #430: the source is normalised on the way in — see `with_contrast_fills`
    /// — so an authored light `fill:` cannot leave a label unreadable under the
    /// dark palette. The rewrite is a pure function of `source`, so
    /// [`Self::cache_key`] needs no extra term for it.
    pub(crate) fn payload(&self, source: &str) -> String {
        let p = &self.palette;
        base64url(
            &json!({
                "code": with_contrast_fills(source),
                "mermaid": {
                    "theme": self.theme,
                    "themeVariables": {
                        "lineColor": p.line,
                        "nodeBorder": p.node_border,
                        "mainBkg": p.main_bkg,
                        "clusterBkg": p.cluster_bkg,
                        "clusterBorder": p.cluster_border,
                        "textColor": p.text,
                    },
                },
            })
            .to_string(),
        )
    }

    /// The render-cache key: every field that changes the rendered bytes, plus
    /// the source. Without the style in the key a render cached under one
    /// theme could be served for another. The #100 trailing-newline
    /// normalisation is folded in here so both cache legs share it by
    /// construction.
    pub(crate) fn cache_key(&self, source: &str) -> String {
        let p = &self.palette;
        format!(
            "{theme}|{bg}|{line}|{nb}|{mb}|{cb}|{clb}|{txt}|{src}",
            theme = self.theme,
            bg = self.bg.as_deref().unwrap_or("none"),
            line = p.line,
            nb = p.node_border,
            mb = p.main_bkg,
            cb = p.cluster_bkg,
            clb = p.cluster_border,
            txt = p.text,
            src = source.trim_end_matches('\n'),
        )
    }
}

impl Palette {
    /// Derive the honoured palette from a surface colour (#318).
    ///
    /// The offsets are what make this track ANY theme rather than being
    /// hardcoded to `crab-dark`: node and subgraph fills sit a fixed step
    /// above (dark surface) or below (light surface) the surface itself, so
    /// shapes read as cards on the diagram's own background instead of as
    /// holes. For `crab-dark` (`#282d37`) that yields the measured worked
    /// example — `mainBkg #333a45`, `clusterBkg #2f3542` — at 1.20:1 and
    /// 1.12:1 against the surface, with `lineColor #ffffff` lifting
    /// connector-only rows from 7.66:1 to 11.28:1 (stroke 13.81:1).
    fn for_surface(surface_hex: &str, dark: bool) -> Self {
        let base = parse_rgb(surface_hex).unwrap_or((0x28, 0x2d, 0x37));
        let (lift, tint) = if dark {
            ((11, 13, 14), (7, 8, 11))
        } else {
            ((-11, -13, -14), (-7, -8, -11))
        };
        Self {
            line: if dark { "#ffffff" } else { "#333333" }.to_string(),
            node_border: if dark { "#ffffff" } else { "#9aa0a6" }.to_string(),
            main_bkg: shift(base, lift),
            cluster_bkg: shift(base, tint),
            cluster_border: "#6b7280".to_string(),
            text: if dark { "#e6e6e6" } else { "#1a1a1a" }.to_string(),
        }
    }
}

/// Resolve the glyph palette name: `auto` (or blank) follows the surface's
/// luminance, a known mermaid theme name passes through, and anything else is
/// a config typo that falls back to the `auto` result. The warning is not
/// decoration — a typo'd value would otherwise change the render with no trace
/// anywhere.
fn resolve_theme_name(cfg: &str, dark: bool) -> &'static str {
    let auto = if dark { "dark" } else { "default" };
    let name = cfg.trim();
    if name.is_empty() || name.eq_ignore_ascii_case("auto") {
        return auto;
    }
    match MERMAID_THEME_NAMES
        .iter()
        .find(|known| name.eq_ignore_ascii_case(known))
    {
        Some(known) => known,
        None => {
            tracing::warn!(
                value = %cfg,
                fallback = auto,
                "mermaid_theme not recognized; using the auto palette"
            );
            auto
        }
    }
}

/// Resolve the background: `auto` (or blank) uses the active theme's surface,
/// `none` restores the pre-#318 transparency, and a 6-hex value is taken
/// verbatim (normalised to bare lowercase). Anything else falls back to the
/// `auto` result — silently accepting it would ship a transparent PNG, which
/// is the defect this whole change exists to remove.
fn resolve_bg(cfg: &str, surface_hex: &str) -> Option<String> {
    let value = cfg.trim();
    if value.eq_ignore_ascii_case("none") {
        return None;
    }
    if value.is_empty() || value.eq_ignore_ascii_case("auto") {
        return Some(bare_hex(surface_hex));
    }
    match normalize_hex(value) {
        Some(hex) => Some(hex),
        None => {
            tracing::warn!(
                value = %cfg,
                fallback = %bare_hex(surface_hex),
                "mermaid_bg not recognized; using the active surface"
            );
            Some(bare_hex(surface_hex))
        }
    }
}

/// Accept `#RRGGBB` or `RRGGBB` and return the bare lowercase 6-hex mermaid.ink
/// requires. Reuses the user-theme hex parser so the two agree on what a colour
/// is; the `#` is dropped because a `#`-prefixed `bgColor` is silently ignored
/// on the wire.
fn normalize_hex(value: &str) -> Option<String> {
    crate::tui::render::user_themes::parse_hex(value).map(|_| bare_hex(value))
}

/// Strip a leading `#` and lowercase — the form `bgColor` accepts on the wire.
fn bare_hex(value: &str) -> String {
    value.trim().trim_start_matches('#').to_ascii_lowercase()
}

/// Parse a bare or `#`-prefixed CSS colour into its channels.
///
/// Both `#RRGGBB` and the 3-digit `#RGB` shorthand are accepted, because CSS
/// expands a shorthand by doubling each digit: `#2b6` IS `#22bb66`, and its
/// luminance reads perfectly well (#1354). Refusing the shorthand made the #430
/// guard silently skip the exact fill the owner hit live — measured 1.56:1
/// against the label colour the renderer really emits.
///
/// What a luminance read cannot resolve stays refused, deliberately: `none`, a
/// CSS colour name, `rgba(…)`, and the 4- and 8-digit forms that carry an ALPHA
/// channel, whose composite over the node's background is unknown from the
/// source alone.
fn parse_rgb(hex: &str) -> Option<(u8, u8, u8)> {
    let h = hex.trim().trim_start_matches('#');
    // CSS 3-digit shorthand doubles each digit; anything else must already be
    // the full 6. `red` lands in the 3 branch and then fails the hex-digit
    // check below, so a named colour is still refused — by the right test.
    let expanded = match h.len() {
        3 => h.chars().flat_map(|c| [c, c]).collect::<String>(),
        6 => h.to_string(),
        _ => return None,
    };
    if !expanded.chars().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    let v = u32::from_str_radix(&expanded, 16).ok()?;
    Some(((v >> 16) as u8, (v >> 8) as u8, v as u8))
}

/// Pure black and pure white — the only label pair that clears WCAG AA against
/// **every** possible fill (see [`label_color_for`]).
const LABEL_COLOR_DARK: &str = "#000000";
const LABEL_COLOR_LIGHT: &str = "#ffffff";

/// WCAG 2.x relative luminance of an sRGB triple.
fn relative_luminance((r, g, b): (u8, u8, u8)) -> f64 {
    let channel = |v: u8| {
        let c = f64::from(v) / 255.0;
        if c <= 0.039_28 {
            c / 12.92
        } else {
            ((c + 0.055) / 1.055).powf(2.4)
        }
    };
    0.2126 * channel(r) + 0.7152 * channel(g) + 0.0722 * channel(b)
}

/// WCAG 2.x contrast ratio between two sRGB triples: 1.0 (identical) to 21.0.
pub(crate) fn contrast_ratio(a: (u8, u8, u8), b: (u8, u8, u8)) -> f64 {
    let (la, lb) = (relative_luminance(a), relative_luminance(b));
    let (hi, lo) = if la > lb { (la, lb) } else { (lb, la) };
    (hi + 0.05) / (lo + 0.05)
}

/// The label colour to pin on a node filled with `fill`: whichever of black or
/// white contrasts more with it.
///
/// That pair is the whole point. Measured over all 256 greys, the worst case is
/// 4.608:1 at `#757575` — still above the WCAG AA floor of 4.5:1. Softening
/// either end fails it: `#1a1a1a`/`#f5f5f5` bottoms out at 3.998:1 at
/// `#797979`, and the theme's own `#1a1a1a`/`#e6e6e6` at 3.745:1 at `#747474`.
fn label_color_for(fill: (u8, u8, u8)) -> &'static str {
    if contrast_ratio(fill, (0, 0, 0)) >= contrast_ratio(fill, (255, 255, 255)) {
        LABEL_COLOR_DARK
    } else {
        LABEL_COLOR_LIGHT
    }
}

/// The label colour to pin on a `style`/`classDef` statement that sets `fill:`
/// and leaves `color:` to the theme — or `None` when the statement is not one
/// this normaliser touches.
///
/// A statement that already sets `color:`, whose `fill:` is not a colour a
/// luminance read can resolve (`red`, `rgba(…)`, `url(...)`, `none`, a
/// 4-/8-digit alpha shorthand), or whose `fill:` key is absent is left alone:
/// inventing a colour from a fill we cannot read would be worse than trusting
/// the author. A 3-digit `#RGB` fill IS resolved — see [`parse_rgb`].
fn pinned_label_color(line: &str) -> Option<&'static str> {
    let trimmed = line.trim_start();
    let rest = trimmed
        .strip_prefix("style ")
        .or_else(|| trimmed.strip_prefix("classDef "))?;
    let mut fill = None;
    let mut has_color = false;
    for (i, prop) in rest.split(',').enumerate() {
        // The first token carries the node id (or class name) ahead of its
        // first property: `A fill:#ffe6e6`.
        let prop = if i == 0 {
            match prop.find(char::is_whitespace) {
                Some(at) => &prop[at + 1..],
                None => continue,
            }
        } else {
            prop
        };
        let Some((key, value)) = prop.split_once(':') else {
            continue;
        };
        match key.trim() {
            "fill" => {
                if let Some(rgb) = parse_rgb(value) {
                    fill = Some(rgb);
                }
            }
            "color" => has_color = true,
            _ => {}
        }
    }
    if has_color {
        return None;
    }
    fill.map(label_color_for)
}

/// #430: pin a readable label colour on every authored `fill:` that omitted one.
///
/// mermaid does not adjust an author's inline `fill:`, so a light pastel under
/// the dark palette's light `textColor` (`#e6e6e6`) renders its label at about
/// 1.05:1 — measured, and the defect the owner reported live. The theme cannot
/// repair it: the inline fill wins.
///
/// This DOES rewrite the author's source, so a node whose fill was authored
/// without a colour renders with a colour the author did not write. That is the
/// trade the design gate accepted — a legible diagram beats a faithful one
/// nobody can read. Line structure and trailing whitespace are otherwise
/// preserved, and a statement naming its own `color:` passes through
/// byte-identical.
fn with_contrast_fills(source: &str) -> String {
    let mut out = String::with_capacity(source.len() + 32);
    for (i, line) in source.lines().enumerate() {
        if i > 0 {
            out.push('\n');
        }
        match pinned_label_color(line) {
            Some(color) => {
                out.push_str(line.trim_end());
                out.push_str(",color:");
                out.push_str(color);
            }
            None => out.push_str(line),
        }
    }
    // `str::lines` drops a trailing newline, and the payload must not silently
    // lose one.
    if source.ends_with('\n') {
        out.push('\n');
    }
    out
}

/// Shift each channel of `base` by `delta`, clamped to the byte range, and
/// render the result as `#rrggbb`.
fn shift(base: (u8, u8, u8), delta: (i16, i16, i16)) -> String {
    let ch = |v: u8, d: i16| -> u8 { (i16::from(v) + d).clamp(0, 255) as u8 };
    format!(
        "#{:02x}{:02x}{:02x}",
        ch(base.0, delta.0),
        ch(base.1, delta.1),
        ch(base.2, delta.2)
    )
}

/// Telegram rejects photos whose width+height exceeds this combined budget
/// (measured live, #1238: 3200×7404 refused, 1611×3727 accepted).
const PHOTO_MAX_TOTAL_DIMS: f32 = 9_600.0;

/// Total budget for one renderer fetch — connect, headers AND body (#189).
/// The body is the expensive leg: live renders measured 12 KB–140 KB
/// (2026-09-12), so this must cover a slow stream rather than only a slow
/// handshake. A stalled download degrades to a legible failure block.
pub(crate) const PREVALIDATE_TIMEOUT_SECS: u64 = 30;

/// Connect-phase budget, split out of the total (#189). A renderer that will
/// not accept a connection within this window is down, and spending the whole
/// body budget waiting for a handshake wastes the ladder. Before the split a
/// single 10s total let a slow body masquerade as an unreachable host.
pub(crate) const PREVALIDATE_CONNECT_TIMEOUT_SECS: u64 = 5;

/// One bounded re-fetch after a transient body failure (#189). By then the
/// response has already passed the `2xx + image/*` check, so the render
/// exists server-side and the retry is a cheap re-read of bytes we know are
/// there — one network wobble should not cost the picture.
const BODY_RETRY_DELAY_MS: u64 = 300;

/// Cap on how much of the renderer's error body we surface, so a huge HTML
/// error page can't blow up the message.
const ERROR_NOTE_MAX_CHARS: usize = 400;

/// The Bot API media `type` an entry declares.
///
/// The rich-body validator already accepts `photo | video | audio`
/// (`rich/table.rs:1049`) and the orphan shield already names
/// `tg://video?id=` — so the *write* side was the only photo-only component in
/// the chain, and it reproduced the exact mistake that produced
/// `RICH_MESSAGE_VIDEO_INVALID` in the anim-lab MIX probe (the video reference
/// had been generated with the photo helper). Emitting the string from the
/// entry's own kind is what makes that mistake unrepresentable (#465).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum MediaKind {
    /// `sendPhoto`-class bytes — a mermaid render, a local picture.
    #[default]
    Photo,
    /// A video in a container Telegram's clients play. The entry's bytes are
    /// uploaded as `video/mp4`; a file that is not MPEG4 belongs on the send
    /// floor as a document instead (D3), so it never becomes this kind.
    Video,
    /// A local document (#1918, live again since #820) — the kind that inlines a
    /// PDF, an archive or any other file in the rich message. #801 retired it on
    /// five multipart probes that all used LINK syntax, which attaches nothing
    /// for ANY kind (its own photo probe delivered nothing either, while every
    /// call returned `ok:true`); re-measured, a document entry returns
    /// `PageBlockDocument` — `text/markdown` 37 B, `application/pdf` 200 B, in a
    /// DM and in a forum topic (ADR-0001 §4.1). `utils/image.rs` emits it again,
    /// one entry per file, and the reference in the body is the
    /// `![label](tg://document?id=docN)` the same call wrote — EMBED syntax, since
    /// §4.3's A/B (2026-11-15) measured the two forms against the Bot API with a
    /// real `attach://docN` part each: the embed returned `PageBlockDocument` +
    /// `documents:[1]` (73 B, `text/markdown`), the LINK a bare `TextUrl` with
    /// `documents:[]` — the entry silently discarded, which is why a tapped
    /// document link did nothing. §4.2's opposite conclusion came from hand-written
    /// `tg://document?id=doc0` references that carried no media entry at all
    /// (msg 96084's shape), i.e. a dead reference measured as if it were a form.
    ///
    /// `as_str` stays the ONE string mapping the shield and the orphan register
    /// key on: a kind whose mapping silently vanished would make a stray entry
    /// unrepresentable rather than visible, and `tg://document?id=` must stay in
    /// the shield's register because a reference can still ARRIVE in a body as
    /// prose — which is what #334 is about.
    Document,
}

impl MediaKind {
    /// The string the API expects in `media[].media.type`.
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            MediaKind::Photo => "photo",
            MediaKind::Video => "video",
            MediaKind::Document => "document",
        }
    }
}

/// One media reference embedded via the markdown `media` field (#1044).
/// `id` matches the `tg://photo?id=<id>` reference in the markdown text.
///
/// Exactly one of the payload sources is set:
/// - `url`: the mermaid.ink renderer image URL Telegram fetches server-side
///   (the legacy, network-dependent path).
/// - `bytes`: the pre-validated mermaid.ink PNG bytes, uploaded to Telegram
///   via multipart as `attach://<id>` — the active delivery mode; Telegram
///   never touches a third-party URL.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct MediaEntry {
    pub(crate) id: String,
    pub(crate) url: Option<String>,
    pub(crate) bytes: Option<Vec<u8>>,
    /// Which `type` this entry declares. Defaults to `Photo` because every
    /// producer until #465 was an image; a video producer sets it explicitly.
    pub(crate) kind: MediaKind,
    /// The multipart part's own file name, when the entry has one worth
    /// carrying (#1918). `None` for the photo and video producers, whose part
    /// name is derived from their bytes (`<id>.<ext>` / `<id>.mp4`); a DOCUMENT
    /// sets it to the file's own name (`q3-report.pdf`) because bytes alone
    /// cannot recover it, and Telegram shows the part name as the file name in
    /// the chat. Threaded as a field rather than derived at the send site so the
    /// producer — which is the only place that still knows the path — owns it.
    pub(crate) name: Option<String>,
}

/// Which media families the rich plane OWNS for one reply (#465 / D6).
///
/// The three flags are separate all the way down, and only the SEND is joint.
/// A single "did the rich plane own anything" boolean would make a video-only
/// body claim to own IMAGES and suppress the image floor for a reply that has
/// none — and symmetrically an image-only body would suppress the video floor,
/// losing the clip. [`any`](Self::any) is that union, and it gates only the
/// send decision.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct RichMediaOwnership {
    /// The rich plane carries this reply's pictures (`MediaKind::Photo`).
    pub(crate) images: bool,
    /// The rich plane carries this reply's clips (`MediaKind::Video`).
    pub(crate) videos: bool,
    /// The rich plane carries this reply's documents (`MediaKind::Document`,
    /// #1918). Its own flag for the same reason the other two are separate: a
    /// document-bearing body must suppress the FILE floor only, and a body with
    /// no document must not have its floor suppressed by an image.
    pub(crate) documents: bool,
}

impl RichMediaOwnership {
    /// Whether the rich plane owns ANY media in this reply — the union the
    /// send itself is gated on, never the per-family floors.
    pub(crate) fn any(self) -> bool {
        self.images || self.videos || self.documents
    }
}

/// Which families the rich plane owns, given that it is sending this body at
/// all (`plane_ok`) and the entries it will carry.
///
/// A named predicate rather than an inline expression at the call site: the
/// split is the whole point of D6, and a decision that lives only inside a
/// `let` cannot be tested without driving delivery end to end.
pub(crate) fn rich_media_ownership(plane_ok: bool, entries: &[MediaEntry]) -> RichMediaOwnership {
    if !plane_ok {
        return RichMediaOwnership::default();
    }
    RichMediaOwnership {
        images: entries.iter().any(|e| e.kind == MediaKind::Photo),
        videos: entries.iter().any(|e| e.kind == MediaKind::Video),
        documents: entries.iter().any(|e| e.kind == MediaKind::Document),
    }
}

/// Encode `input` as base64url (RFC 4648 §5, no padding), the alphabet
/// mermaid.ink requires. Standard base64 (`+`, `/`) returns 404 there.
pub(crate) fn base64url(input: &str) -> String {
    use base64::Engine as _;
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(input.as_bytes())
}

/// Whether `text` should be routed through the mermaid render path:
/// rich messages are enabled, the `mermaid_render` flag is on, and the text
/// actually contains a mermaid fence. Requires `rich_messages` because the
/// image can only be embedded via `sendRichMessage`.
pub(crate) fn should_render_mermaid(text: &str) -> bool {
    let tg = &crate::config::Config::current().channels.telegram;
    tg.rich_messages && tg.mermaid_render && has_mermaid_fence(text)
}

/// Full mermaid.ink embed URL for a diagram source: the style's b64url
/// payload plus the natural-size query ([`MermaidStyle::query`]).
pub(crate) fn ink_url(style: &MermaidStyle, source: &str) -> String {
    ink_url_params(style, source, "")
}

/// The dedicated vector endpoint for a diagram source (owner directive
/// 2026-09-10 03:56Z: "for the plain html - instead of an error message, we
/// should give a mermaid svg link"). Same styled b64url payload and the same
/// query as [`ink_url`], over `https://mermaid.ink/svg/` — the endpoint
/// serves a real `image/svg+xml` (live-verified 2026-09-10); `?type=svg` on
/// `/img/` does NOT. Build-only URL: the browser does the fetch, the server
/// never touches mermaid.ink for this.
pub(crate) fn ink_url_svg(style: &MermaidStyle, source: &str) -> String {
    format!(
        "{}{}{}",
        MERMAID_INK_SVG_BASE,
        style.payload(source),
        style.query("")
    )
}

/// The same URL at an explicit rung — `extra` empty for natural size, the
/// clamp width for the ladder's second rung.
fn ink_url_params(style: &MermaidStyle, source: &str, extra: &str) -> String {
    format!(
        "{}{}{}",
        MERMAID_INK_BASE,
        style.payload(source),
        style.query(extra)
    )
}

/// Standard mobile viewport width and single-screen reading box dimensions.
/// Diagrams exceeding these dimensions or hitting width clamp rungs are considered capped/scaled (>= 1x).
pub(crate) const STANDARD_VIEWPORT_MAX_WIDTH: u32 = 1200;
pub(crate) const STANDARD_VIEWPORT_MAX_HEIGHT: u32 = 1800;

/// Whether a diagram's dimensions represent a capped or scaled-down render (>= 1x).
/// When width exceeds standard reading width (1200px), height exceeds comfortable
/// vertical reading bounds (1800px), or aspect ratio is extreme, Telegram mobile
/// scales the image down substantially, rendering small text illegible.
pub(crate) fn is_diagram_capped(w: u32, h: u32) -> bool {
    w > STANDARD_VIEWPORT_MAX_WIDTH
        || h > STANDARD_VIEWPORT_MAX_HEIGHT
        || (w > 0 && h > 0 && ((w as f32 / h as f32) > 2.5 || (h as f32 / w as f32) > 3.0))
}

/// Whether a render fits Telegram's photo box (width + height budget).
/// Pure f32 arithmetic with no renderer deps — kept out of the
/// feature-gated local-render module so every build can dimension-check
/// remote PNGs.
pub(crate) fn photo_fits(w: u32, h: u32) -> bool {
    (w as f32) + (h as f32) <= PHOTO_MAX_TOTAL_DIMS
}

/// Parse a PNG's IHDR header for its (width, height). Returns `None` for
/// non-PNG bodies and buffers too short to carry the header. Split out so
/// the oversize ladder is unit-testable without a network call.
pub(crate) fn png_dims(png: &[u8]) -> Option<(u32, u32)> {
    const PNG_SIG: [u8; 8] = [0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a];
    if png.len() < 24 || png[..8] != PNG_SIG {
        return None;
    }
    if png[12..16] != *b"IHDR" {
        return None;
    }
    let w = u32::from_be_bytes([png[16], png[17], png[18], png[19]]);
    let h = u32::from_be_bytes([png[20], png[21], png[22], png[23]]);
    Some((w, h))
}

// ── Render cache (#37) ──
//
// The regen-nudge preflight resolves the same fence the delivery path
// resolves moments later, and mermaid.ink renders are deterministic:
// identical source, identical outcome. Caching the fresh outcome spares the
// renderer the duplicate round-trip — and spares the delivery path a second
// chance to hit a transient wobble on an already-proven source. Only
// deterministic outcomes are stored: rendered image bytes and parse errors.
// Transient `Failed` outcomes are never pinned, because the same source may
// render fine seconds later.

/// Freshness window for cached render outcomes (#37).
const RENDER_CACHE_TTL_SECS: u64 = 600;

/// Most cached render outcomes held; the oldest entry is evicted when the
/// cap is reached (#37).
const RENDER_CACHE_CAP: usize = 64;

/// Cached render outcomes keyed by diagram source: insertion time plus the
/// outcome itself (#37).
static RENDER_CACHE: LazyLock<Mutex<HashMap<String, (Instant, MermaidResult)>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// A fresh cached render outcome for `style` and `source`, if any (#37).
/// Expired entries are swept on every lookup so an idle cache cannot bloat.
///
/// The key comes from [`MermaidStyle::cache_key`], which folds in the style as
/// well as the #100 normalisation — trailing newlines are stripped because the
/// raw-markdown fence finder keeps the fence body's trailing newline while the
/// parser's `Block::Code.text` drops it, so without this the same diagram got
/// two keys one byte apart and each delivery surface re-paid the render.
pub(crate) fn cache_get(style: &MermaidStyle, source: &str) -> Option<MermaidResult> {
    let key = style.cache_key(source);
    let mut cache = RENDER_CACHE.lock().ok()?;
    let now = Instant::now();
    cache.retain(|_, (at, _)| now.duration_since(*at) < Duration::from_secs(RENDER_CACHE_TTL_SECS));
    cache.get(&key).map(|(_, outcome)| outcome.clone())
}

/// Store a deterministic render outcome for `style` and `source` (#37). Only
/// [`MermaidResult::ImageBytes`] and [`MermaidResult::ParseError`] are
/// stored; transient failures are skipped so a retryable outage is never
/// pinned as a stuck failure block. Evicts the oldest entry at the cap.
pub(crate) fn cache_put(style: &MermaidStyle, source: &str, outcome: &MermaidResult) {
    let key = style.cache_key(source); // #100: shared normalized key
    if !matches!(
        outcome,
        MermaidResult::ImageBytes(_) | MermaidResult::ParseError(_)
    ) {
        return;
    }
    let Ok(mut cache) = RENDER_CACHE.lock() else {
        return;
    };
    if cache.len() >= RENDER_CACHE_CAP && !cache.contains_key(&key) {
        let oldest = cache
            .iter()
            .min_by_key(|(_, (at, _))| *at)
            .map(|(k, _)| k.clone());
        if let Some(oldest_key) = oldest {
            cache.remove(&oldest_key);
        }
    }
    cache.insert(key, (Instant::now(), outcome.clone()));
}

/// Hand the render outcome to the caller, caching it first when it is
/// deterministic (#37).
fn finish(style: &MermaidStyle, source: &str, outcome: MermaidResult) -> MermaidResult {
    cache_put(style, source, &outcome);
    outcome
}

/// Record a render failure and return it (#189). Before this helper every
/// non-image exit returned [`MermaidResult::Failed`] with ZERO log output, so
/// a dropped body left no trace in the daemon log and incidents were argued
/// from absence — the same defect class #64 fixed for non-200 responses, where
/// the body leg was simply missed. `stage` names the ladder rung, and the
/// `timed_out` split is what distinguishes a stalled download from a refused
/// connection; both used to print the identical user-facing string.
fn fail(
    stage: &str,
    source: &str,
    note: impl Into<String>,
    err: Option<&reqwest::Error>,
) -> MermaidResult {
    let note = note.into();
    let detail = err.map(|e| e.to_string()).unwrap_or_default();
    tracing::warn!(
        stage,
        source_len = source.len(),
        timed_out = err.map(|e| e.is_timeout()).unwrap_or(false),
        error = %detail,
        note = %note,
        "mermaid render failed"
    );
    MermaidResult::Failed(note)
}

/// Read a render body in full, retrying ONCE on a transient failure (#189).
/// The caller only reaches this with a response that already passed the
/// `2xx + image/*` check, so the render exists server-side: one mid-stream
/// drop is worth exactly one cheap re-fetch before we degrade to a failure
/// block. `stage` labels the rung (`body` / `body-clamp`) so the retry rung is
/// distinguishable in the log while the user-facing note stays clean.
async fn read_body_with_retry(
    client: &reqwest::Client,
    url: &str,
    first: reqwest::Response,
    source: &str,
    stage: &str,
) -> Result<Vec<u8>, MermaidResult> {
    match first.bytes().await {
        Ok(b) => return Ok(b.to_vec()),
        Err(e) => {
            tracing::warn!(
                stage,
                source_len = source.len(),
                timed_out = e.is_timeout(),
                error = %e,
                "mermaid render body read failed; retrying once"
            );
        }
    }
    tokio::time::sleep(Duration::from_millis(BODY_RETRY_DELAY_MS)).await;
    let retry = match client.get(url).send().await {
        Ok(r) => r,
        Err(e) => {
            return Err(fail(
                &format!("{stage}-retry"),
                source,
                "diagram renderer unreachable",
                Some(&e),
            ));
        }
    };
    let status = retry.status().as_u16();
    let content_type = retry
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    if !is_image_response(status, &content_type) {
        let body = retry.text().await.unwrap_or_default();
        return Err(fail(
            &format!("{stage}-retry"),
            source,
            error_note(status, &body),
            None,
        ));
    }
    match retry.bytes().await {
        Ok(b) => Ok(b.to_vec()),
        Err(e) => Err(fail(
            &format!("{stage}-retry"),
            source,
            "diagram renderer dropped the image",
            Some(&e),
        )),
    }
}

/// Whether a renderer status is transient enough to be worth exactly one
/// re-send (#1741): server errors plus the two 4xx classes
/// [`classify_render_failure`] already treats as transient. Any other 4xx
/// is a deterministic parse rejection of this exact source and is returned
/// untouched for classification. Kept next to `classify_render_failure` so
/// the two transient splits stay mirrorable.
pub(crate) fn is_transient_status(status: u16) -> bool {
    status >= 500 || status == 408 || status == 429
}

/// Legible note for a transport-level send failure, matching the split the
/// connect stage has always logged (timeout vs unreachable).
pub(crate) fn transport_note(e: &reqwest::Error) -> &'static str {
    if e.is_timeout() {
        "diagram renderer timed out"
    } else {
        "diagram renderer unreachable"
    }
}

/// Send the render request with ONE bounded retry (#1741). The body stage
/// has had this since #189; the connect stage did not, so a single stalled
/// handshake degraded a valid diagram to the failure block: 3 of 4 renders
/// in one 6-minute window failed at `connect` with `timed_out=true` while a
/// manual GET seconds later returned HTTP 200. The GET is idempotent and
/// the render deterministic, so one re-send costs an RTT and recovers the
/// intermittent-stall pattern. A deterministic 4xx (other than 408/429) is
/// NOT retried: the renderer rejected this exact source and will reject it
/// again. `stage` labels the rung (`connect` / `connect-clamp`); the retry
/// rung logs and fails as `{stage}-retry` so the ladder stays legible.
/// Takes the full URL so tests can point it at a local mock server without
/// exposing [`MERMAID_INK_BASE`].
pub(crate) async fn send_with_retry(
    client: &reqwest::Client,
    url: &str,
    source: &str,
    stage: &str,
) -> Result<reqwest::Response, MermaidResult> {
    let retry_stage = format!("{stage}-retry");
    match client.get(url).send().await {
        Ok(r) if !is_transient_status(r.status().as_u16()) => return Ok(r),
        Ok(r) => {
            tracing::warn!(
                stage,
                retry_stage = %retry_stage,
                status = r.status().as_u16(),
                source_len = source.len(),
                "mermaid render request failed transiently; retrying once"
            );
        }
        Err(e) => {
            tracing::warn!(
                stage,
                retry_stage = %retry_stage,
                timed_out = e.is_timeout(),
                source_len = source.len(),
                error = %e,
                "mermaid render request failed transiently; retrying once"
            );
        }
    }
    tokio::time::sleep(Duration::from_millis(BODY_RETRY_DELAY_MS)).await;
    match client.get(url).send().await {
        Ok(r) => Ok(r),
        Err(e) => Err(fail(&retry_stage, source, transport_note(&e), Some(&e))),
    }
}

/// Pre-validate a single mermaid diagram against the renderer. On HTTP 200
/// with an `image/*` content type it DOWNLOADS the rendered PNG and returns
/// [`MermaidResult::ImageBytes`] — Telegram never fetches a URL from us
/// (its own URL fetcher proved the unreliable link: `400 failed to get
/// HTTP URL content` on live probes while the same URL fetched fine from
/// this host). Every other outcome (non-200, non-image, timeout, transport
/// error, client build failure, dropped body) yields
/// [`MermaidResult::Failed`] with a legible note. Never panics, never hangs
/// past the timeout.
///
/// Delivery is remote-only (#1238, owner directive: the in-process
/// renderer's visual quality is not acceptable in production, and the owner
/// later ordered it removed from the tree entirely): the request ladder
/// walks natural size → proportional width clamp, both served by
/// mermaid.ink; if every rung fails or still busts Telegram's photo box,
/// the fence degrades to a legible failure block. No local renderer exists.
pub(crate) async fn resolve(style: &MermaidStyle, source: &str) -> MermaidResult {
    // #37: reuse a fresh render — the regen preflight and the delivery path
    // resolve the same source under the same style, and the renderer's
    // outcome is deterministic.
    if let Some(cached) = cache_get(style, source) {
        return cached;
    }

    let url = ink_url(style, source);

    let client = match reqwest::Client::builder()
        .connect_timeout(std::time::Duration::from_secs(
            PREVALIDATE_CONNECT_TIMEOUT_SECS,
        ))
        .timeout(std::time::Duration::from_secs(PREVALIDATE_TIMEOUT_SECS))
        .build()
    {
        Ok(c) => c,
        Err(e) => return fail("client", source, "diagram renderer unavailable", Some(&e)),
    };

    // #516: the request rung retries ONCE for the transient class — a
    // connect/send failure, a timeout, or a non-image non-4xx status. Pre-fix
    // the rung was a single un-retried send, so one transient hiccup degraded
    // a diagram the renderer would have served on the next try.
    let resp = match send_with_retry(&client, &url, source, "connect").await {
        Ok(r) => r,
        Err(outcome) => return outcome,
    };

    let status = resp.status().as_u16();
    let content_type = resp
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();

    if is_image_response(status, &content_type) {
        // Bytes delivery (hybrid round 2): download the PNG here and hand
        // Telegram the bytes via multipart (`attach://`). Telegram's own
        // server-side URL fetcher is the unreliable hop — it 400s with
        // "failed to get HTTP URL content" on URLs this host fetches fine —
        // so Telegram never sees a URL at all.
        let body = match read_body_with_retry(&client, &url, resp, source, "body").await {
            Ok(b) => b,
            Err(outcome) => return outcome,
        };
        // Dimension ladder (#1238): natural size first; if it busts
        // Telegram's photo box, re-request the SAME diagram with a
        // proportional 1200px width clamp — still mermaid.ink, still
        // Chromium/ELK quality. Delivery never redraws locally.
        match png_dims(&body) {
            Some((w, h)) if !photo_fits(w, h) => {
                tracing::warn!(
                    w,
                    h,
                    "natural render exceeds the photo box; retrying at the width clamp"
                );
                let clamp_url = ink_url_params(style, source, MERMAID_INK_CLAMP_WIDTH);
                let cresp = match client.get(&clamp_url).send().await {
                    Ok(r) => r,
                    Err(e) => {
                        return fail(
                            "clamp-connect",
                            source,
                            format!(
                                "rendered diagram {w}x{h} exceeds the photo box and the width-clamp retry failed"
                            ),
                            Some(&e),
                        );
                    }
                };
                let cstatus = cresp.status().as_u16();
                let ctype = cresp
                    .headers()
                    .get(reqwest::header::CONTENT_TYPE)
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("")
                    .to_string();
                if !is_image_response(cstatus, &ctype) {
                    let cbody = cresp.text().await.unwrap_or_default();
                    return fail("clamp-response", source, error_note(cstatus, &cbody), None);
                }
                let cbytes =
                    match read_body_with_retry(&client, &clamp_url, cresp, source, "body-clamp")
                        .await
                    {
                        Ok(b) => b,
                        Err(outcome) => return outcome,
                    };
                if let Some((cw, ch)) = png_dims(&cbytes).filter(|&(cw, ch)| !photo_fits(cw, ch)) {
                    return fail(
                        "clamp-dims",
                        source,
                        format!(
                            "rendered diagram exceeds the photo box even at the width clamp: {cw}x{ch} px"
                        ),
                        None,
                    );
                }
                tracing::info!(
                    bytes = cbytes.len(),
                    "mermaid.ink clamp render ok; delivering bytes"
                );
                return finish(style, source, MermaidResult::ImageBytes(cbytes.to_vec()));
            }
            _ => {}
        }
        tracing::info!(
            bytes = body.len(),
            "mermaid.ink render ok; delivering bytes"
        );
        return finish(style, source, MermaidResult::ImageBytes(body.to_vec()));
    }

    // Not a usable image: surface the renderer's own error text (mermaid.ink
    // returns a plain-text parse error) so the failure block is legible.
    let body = resp.text().await.unwrap_or_default();
    // Failure telemetry (leshchenko1979/opencrabs#64): the success leg logs
    // `render ok`; without a matching warn here a non-200 is invisible in
    // the daemon log and incidents get argued from absence.
    tracing::warn!(
        status,
        note = %error_note(status, &body),
        "mermaid.ink render failed"
    );
    finish(style, source, classify_render_failure(status, &body))
}

/// Pre-render every mermaid fence in `text` and collect the PARSE errors
/// (#37). Called from the tool loop before the reply is final: each fence
/// is resolved through [`resolve`] — which populates the render cache, so
/// the delivery path reuses every outcome instead of re-asking the
/// renderer — and only deterministic parse rejections are reported.
/// Transient failures stay silent here; the delivery path degrades them
/// to legible failure blocks as before. An empty `Vec` means every fence
/// rendered.
pub(crate) async fn preflight_parse_errors(style: &MermaidStyle, text: &str) -> Vec<String> {
    let mut errors = Vec::new();
    for fence in find_mermaid_fences(text) {
        if let MermaidResult::ParseError(note) = resolve(style, &fence.source).await {
            errors.push(note);
        }
    }
    errors
}

/// Classify a non-image renderer response (#37): HTTP 4xx — except the
/// transient 408/429 — is a deterministic PARSE rejection of this exact
/// source; mermaid.ink answers it with plain-text error text naming the
/// offending construct, which the model can act on (regen nudge). Anything
/// else (server errors, odd non-image responses) is transient/infra and
/// keeps the plain note. Pure, so the branching is unit-testable without a
/// network call.
pub(crate) fn classify_render_failure(status: u16, body: &str) -> MermaidResult {
    if (400..500).contains(&status) && !matches!(status, 408 | 429) {
        MermaidResult::ParseError(error_note(status, body))
    } else {
        MermaidResult::Failed(error_note(status, body))
    }
}

/// Whether an HTTP response represents a usable rendered image. Split out so
/// the accept/reject branching is unit-testable without a network call.
pub(crate) fn is_image_response(status: u16, content_type: &str) -> bool {
    (200..300).contains(&status) && content_type.to_lowercase().starts_with("image/")
}

/// Build a short, legible failure note from the renderer's response body.
///
/// A proxy or CDN in front of the renderer answers an image request with an
/// HTML error page (`<html><head><title>503 Service Temporarily
/// Unavailable</title>…` — issue #636), and passing that through verbatim put
/// raw markup in front of the user and into the failure WARN. Such a body
/// carries exactly one useful field, its `<title>`, so a markup body is
/// reduced to that; with no usable title it degrades to the bare status line,
/// which is what an empty body already produces.
///
/// A non-markup body is kept as-is: there the text IS the diagnosis
/// (mermaid.ink reports parse errors as plain text). The numeric status is
/// logged as its own field beside this note, so reducing a markup body to its
/// title loses nothing for triage.
pub(crate) fn error_note(status: u16, body: &str) -> String {
    let trimmed = body.trim();
    if trimmed.is_empty() {
        return format!("diagram renderer returned HTTP {status}");
    }
    if trimmed.starts_with('<') {
        return match html_title(trimmed) {
            Some(title) if !title.trim().is_empty() => cap_note(title.trim()),
            _ => format!("diagram renderer returned HTTP {status}"),
        };
    }
    cap_note(trimmed)
}

/// Apply the shared note length cap.
fn cap_note(s: &str) -> String {
    s.chars().take(ERROR_NOTE_MAX_CHARS).collect()
}

/// Contents of the first `<title>…</title>` element, matched
/// ASCII-case-insensitively, or `None` when no complete title exists.
///
/// Searches the BYTES rather than a lowercased copy: `str::to_lowercase` can
/// change a string's byte length, which would desynchronise the offsets and
/// slice mid-character. Offsets here are only ever taken at ASCII tag
/// boundaries, so the returned slice is always on `char` boundaries.
fn html_title(s: &str) -> Option<&str> {
    const OPEN: &[u8] = b"<title>";
    const CLOSE: &[u8] = b"</title>";
    let b = s.as_bytes();
    let find_tag = |from: usize, tag: &[u8]| -> Option<usize> {
        let last = b.len().checked_sub(tag.len())?;
        (from..=last).find(|&i| b[i..i + tag.len()].eq_ignore_ascii_case(tag))
    };
    let start = find_tag(0, OPEN)? + OPEN.len();
    let end = find_tag(start, CLOSE)?;
    s.get(start..end)
}

/// Pure: given a pre-validation outcome, the fence's position, and its
/// source, produce the markdown replacement and (for a valid image) the
/// media entry. Split out so the replacement shape is unit-testable without
/// a network call. `index` is the fence's ordinal in the message.
pub(crate) fn replacement_for(
    outcome: &MermaidResult,
    index: usize,
    source: &str,
    style: &MermaidStyle,
) -> (String, Option<MediaEntry>) {
    match outcome {
        MermaidResult::Image(url) => {
            let id = format!("diag{index}");
            // URL path does not carry byte dimensions locally; always provide vector link for URL-based delivery
            let md = format!(
                "![diagram](tg://photo?id={id}){}",
                svg_link_md(style, source)
            );
            (
                md,
                Some(MediaEntry {
                    kind: MediaKind::Photo,
                    id,
                    url: Some(url.clone()),
                    bytes: None,
                    name: None,
                }),
            )
        }
        MermaidResult::ImageBytes(bytes) => {
            let id = format!("diag{index}");
            let capped = png_dims(bytes)
                .map(|(w, h)| is_diagram_capped(w, h))
                .unwrap_or(false);
            let md = if capped {
                format!(
                    "![diagram](tg://photo?id={id}){}",
                    svg_link_md(style, source)
                )
            } else {
                format!("![diagram](tg://photo?id={id})")
            };
            (
                md,
                Some(MediaEntry {
                    kind: MediaKind::Photo,
                    id,
                    url: None,
                    bytes: Some(bytes.clone()),
                    name: None,
                }),
            )
        }
        // #189: a transient failure keeps the svg hatch — the render may well
        // exist server-side; a deterministic parse rejection does not, because
        // the renderer produced no diagram to link to.
        MermaidResult::Failed(err) => (markdown_failure_block_with_link(err, source, style), None),
        MermaidResult::ParseError(err) => (markdown_failure_block(err, source), None),
    }
}

/// Resolve a single fence to a render outcome. Remote-only delivery
/// (#1044 bytes path, #1238 ladder): mermaid.ink renders (ELK layout,
/// Chromium text rendering, full mermaid 11 diagram coverage) and the PNG
/// bytes ride to Telegram via multipart (`attach://`) — Telegram never
/// fetches a URL. On total failure the prevalidation note degrades to the
/// legible failure block; the in-process renderer is never invoked in
/// delivery.
async fn resolve_fence(style: &MermaidStyle, source: &str) -> MermaidResult {
    resolve(style, source).await
}

/// Resolve every mermaid fence in `text` for the markdown+media path: valid
/// diagrams become `![diagram](tg://photo?id=diagN)` references with a
/// matching [`MediaEntry`], broken ones become legible markdown failure
/// blocks, and the renderer's note for each degraded fence comes back as the
/// third element (#982). Non-fence text is untouched (byte-identical). Boxed
/// because the resolver is async and because it spans an await boundary.
///
/// There is deliberately NO 3-tuple wrapper that drops the notes: a
/// compatibility wrapper that discards a report is a bypass that looks like an
/// API, and the plan-card call site silently joined it for exactly that reason
/// (#1174). Every caller must now choose visibly — report the notes, or bind
/// them to `_failures` with a comment saying why dropping them is correct.
///
/// The preflight (`preflight_parse_errors`) tells the MODEL about a fence that
/// will not parse, but only about a DETERMINISTIC rejection it can predict
/// before the reply goes final. At delivery a fence can still fail — a
/// transient 4xx, a 429 cooldown fallback, a renderer hiccup between the two
/// calls — and `replacement_for` silently swaps in a failure block. The reader
/// sees it; the model never hears about it, so it never corrects the diagram.
///
/// Returning the notes is what lets the delivery caller say so. An empty list
/// means every fence rendered (or there were no fences). Notes come back in
/// FENCE ORDER, so the first note belongs to the first diagram in the text.
pub(crate) fn resolve_markdown_media_reporting(
    text: &str,
) -> BoxFuture<'static, (String, Vec<MediaEntry>, Vec<String>)> {
    // Resolve the style ONCE for the whole message (#318): every fence in one
    // message shares the same theme and surface, so re-resolving per fence
    // would only re-read the config.
    resolve_markdown_media_reporting_with_style(MermaidStyle::from_config(), text)
}

/// [`resolve_markdown_media_reporting`] against an EXPLICIT style.
///
/// The same seam shape as [`preflight_parse_errors`]: the delivery entry
/// resolves the style from the live config, while a test passes a pinned one,
/// so the reporting half is provable without touching the process-global
/// config or the renderer endpoint (#1174).
pub(crate) fn resolve_markdown_media_reporting_with_style(
    style: MermaidStyle,
    text: &str,
) -> BoxFuture<'static, (String, Vec<MediaEntry>, Vec<String>)> {
    let text = text.to_string();
    async move {
        let fences = find_mermaid_fences(&text);
        if fences.is_empty() {
            return (text, Vec::new(), Vec::new());
        }
        let mut result = text.clone();
        let mut media = Vec::new();
        let mut failures = Vec::new();
        // Replace from last to first so earlier byte offsets stay valid.
        for (i, fence) in fences.iter().enumerate().rev() {
            let outcome = resolve_fence(&style, &fence.source).await;
            // #982: BOTH failure kinds degrade to a failure block, so both are
            // reported — the model has to learn about a transient renderer
            // failure exactly as it learns about a parse rejection. The note is
            // the renderer's own text, quoted verbatim by the nudge.
            if let MermaidResult::ParseError(note) | MermaidResult::Failed(note) = &outcome {
                failures.push(note.clone());
            }
            let (replacement, entry) = replacement_for(&outcome, i, &fence.source, &style);
            if let Some(e) = entry {
                media.push(e);
            }
            result.replace_range(fence.start..fence.end, &replacement);
        }
        // Both lists were pushed in reverse fence order; restore fence order.
        media.reverse();
        failures.reverse();
        (result, media, failures)
    }
    .boxed()
}

/// Media tag names Telegram's rich-markdown parser resolves as media entities.
/// A LIVE tag from model-authored prose is a whole-message rejection when its
/// source cannot be resolved against the media array (live Bot API probes,
/// 2026-09-11): bare `<img>` → `RICH_MESSAGE_PHOTO_INVALID`,
/// `<img src="tg://photo?id=x">` → same, `<video src="tg://video?id=v">` →
/// `RICH_MESSAGE_VIDEO_INVALID`, `<audio src="tg://audio?id=a">` →
/// `RICH_MESSAGE_AUDIO_INVALID`. `<iframe>` and `<img src="https://…">` pass.
/// Code-span quoting is NOT a safe hiding place: one unbalanced backtick in
/// prose shifts span pairing for the rest of the section and exposes the tag
/// (the surface this neutraliser was added for in `18a9b9d99` — a lone `<img>`
/// in an 18.5K card body 400'd every send).
const PROSE_MEDIA_TAGS: [&str; 3] = ["img", "video", "audio"];

/// Escape the tag opener of every media tag in model-authored prose so it can
/// never go live (see [`PROSE_MEDIA_TAGS`]). Markdown syntax is untouched —
/// only the `<` of a media tag is rewritten, and only where that tag is LIVE.
///
/// A tag inside a BALANCED inline code span or a CLOSED fenced block is already
/// inert on the rich-markdown wire, and `&lt;` never decodes there (CommonMark
/// forbids entity decoding inside code spans), so escaping it ships the escape
/// as literal text — the #809 defect. Those regions are skipped. An UNBALANCED
/// backtick run, or an unterminated fence, leaves the rest of the text LIVE —
/// the exposure this neutraliser exists to close (see `18a9b9d99`) — so it
/// keeps the escape.
pub(crate) fn neutralize_prose_media_html(text: &str) -> String {
    let code = code_ranges(text);
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(pos) = rest.find('<') {
        let at = text.len() - rest.len() + pos;
        out.push_str(&rest[..pos]);
        let tail = &rest[pos + 1..];
        let bytes = tail.as_bytes();
        let mut n = usize::from(bytes.first() == Some(&b'/'));
        let name_start = n;
        while n < bytes.len() && bytes[n].is_ascii_alphabetic() {
            n += 1;
        }
        let is_media = n > name_start
            && PROSE_MEDIA_TAGS
                .iter()
                .any(|t| tail[name_start..n].eq_ignore_ascii_case(t));
        let live = is_media && !in_code_ranges(&code, at);
        out.push_str(if live { "&lt;" } else { "<" });
        rest = tail;
    }
    out.push_str(rest);
    out
}

/// Byte ranges of `text` that CommonMark treats as code — closed fenced blocks
/// and BALANCED inline code spans. A `<` inside one of them cannot go live on
/// the rich-markdown wire, so escaping it only corrupts the delivered text.
///
/// Deliberately strict: a region counts only when its closer is PRESENT. An
/// unterminated fence or an unpaired backtick run leaves the remainder of the
/// text live, which is exactly the exposure that made code-span quoting unsafe
/// in the first place (`18a9b9d99`).
fn code_ranges(text: &str) -> Vec<(usize, usize)> {
    let bytes = text.as_bytes();
    let mut ranges: Vec<(usize, usize)> = Vec::new();
    let mut i = 0usize;
    while i < bytes.len() {
        let ch = bytes[i];
        if ch != b'`' && ch != b'~' {
            i += 1;
            continue;
        }
        let run_start = i;
        while i < bytes.len() && bytes[i] == ch {
            i += 1;
        }
        let run_len = i - run_start;
        let at_line_start = run_start == 0 || bytes[run_start - 1] == b'\n';
        if run_len >= 3 && at_line_start {
            let closed = fence_end(bytes, i, ch, run_len);
            if let Some(end) = closed {
                ranges.push((run_start, end));
                i = end;
            }
            continue;
        }
        if ch != b'`' {
            continue;
        }
        let closed = span_end(bytes, i, run_len);
        if let Some(end) = closed {
            ranges.push((run_start, end));
            i = end;
        }
    }
    ranges
}

/// End offset (just past the closing fence line) of a fenced block opened at
/// `from`, or `None` when no closing fence follows. The opening line's own
/// remainder is never a candidate — a closer must start a later line.
fn fence_end(bytes: &[u8], from: usize, ch: u8, run_len: usize) -> Option<usize> {
    let mut line = from + bytes[from..].iter().position(|&b| b == b'\n')? + 1;
    while line < bytes.len() {
        let line_end = bytes[line..]
            .iter()
            .position(|&b| b == b'\n')
            .map_or(bytes.len(), |p| line + p);
        let mut k = line;
        while k < line_end && (bytes[k] == b' ' || bytes[k] == b'\t') {
            k += 1;
        }
        let ticks = k;
        while k < line_end && bytes[k] == ch {
            k += 1;
        }
        if k - ticks >= run_len {
            let mut tail = k;
            while tail < line_end && matches!(bytes[tail], b' ' | b'\t' | b'\r') {
                tail += 1;
            }
            if tail == line_end {
                return Some(line_end);
            }
        }
        line = line_end + 1;
    }
    None
}

/// End offset of an inline code span opened by a `run_len` backtick run, or
/// `None` when no run of exactly that length closes it.
fn span_end(bytes: &[u8], from: usize, run_len: usize) -> Option<usize> {
    let mut i = from;
    while i < bytes.len() {
        if bytes[i] != b'`' {
            i += 1;
            continue;
        }
        let start = i;
        while i < bytes.len() && bytes[i] == b'`' {
            i += 1;
        }
        if i - start == run_len {
            return Some(i);
        }
    }
    None
}

fn in_code_ranges(ranges: &[(usize, usize)], at: usize) -> bool {
    ranges.iter().any(|&(start, end)| at >= start && at < end)
}

/// Scheme prefixes that make Telegram try to RESOLVE a media reference, paired with
/// the non-triggering form each is rewritten to when its id is absent from `media`.
/// The rewrite drops the `//` after the scheme name, which no trigger prefix contains —
/// so a second pass is a no-op (idempotent) and the text stays readable.
const ORPHAN_MEDIA_SCHEMES: [(&str, &str); 5] = [
    ("tg://photo?id=", "tg:photo?id="),
    ("tg://video?id=", "tg:video?id="),
    ("tg://audio?id=", "tg:audio?id="),
    ("tg://document?id=", "tg:document?id="),
    ("attach://", "attach:"),
];

/// #1292: the markdown EMBED that names media entry `id`, as the rich plane
/// writes it: `![alt](tg://<scheme>?id=<id>)` optionally with a `"title"`.
///
/// The degraded rewrite only ever replaces an ENTIRE embed span, so the
/// reader gets the honest note in the attachment's place instead of a
/// half-eaten `![alt](...)` left dangling beside it.
pub(crate) fn degraded_media_note(entry: Option<&MediaEntry>, id: &str) -> String {
    let noun = match entry.map(|e| e.kind) {
        Some(MediaKind::Video) => "Video",
        Some(MediaKind::Document) => "File",
        Some(MediaKind::Photo) if id.starts_with("diag") => "Diagram",
        Some(MediaKind::Photo) => "Image",
        None => "Attachment",
    };
    let name = match entry.and_then(|e| e.name.as_deref()) {
        Some(name) => name.to_string(),
        // A mermaid render's own id (`diag0`) means nothing to a reader, and
        // the SVG hatch link the body carries right after it stays intact —
        // naming the id would point at an attachment that is not there.
        None if id.starts_with("diag") => "the rendered diagram".to_string(),
        None => id.to_string(),
    };
    format!("⚠️ {noun} not attached — the channel could not deliver it: {name}")
}

/// #1292: rewrite every managed media reference in `text` into the honest
/// note that takes its place, returning the body to DELIVER DEGRADED with NO
/// media array at all.
///
/// This is what the sender does once the #1292 correction budget is spent: the
/// reader gets the reply the model wrote — its prose, its tables, and the
/// working `mermaid.ink` SVG link — with each refused attachment replaced by a
/// note naming what is missing. Never silence, and never a reference the array
/// cannot answer (which is exactly what the channel refused in the first
/// place).
///
/// Every form the writer emits is covered: the markdown EMBEDS a picture or
/// clip rides as (`![…](tg://photo?id=img0)`), the plain markdown LINK a
/// document rides as (`[report.pdf](tg://document?id=doc0)`), and the bare
/// `attach://<id>` form. A reference naming an entry in `media` is replaced by
/// that entry's note (kind + part name); a reference whose id is NOT in `media`
/// is replaced by a generic attachment note — at degradation time no managed
/// reference may survive, because the degraded send carries no array to resolve
/// it against.
///
/// The scan is a plain byte walk on ASCII markers, so it is safe on any UTF-8
/// body and never re-enters an earlier replacement's text.
pub(crate) fn degrade_media_refs(text: &str, media: &[MediaEntry]) -> String {
    let mut out = String::with_capacity(text.len());
    let mut i = 0usize;
    while i < text.len() {
        let rest = &text[i..];
        // Three entry points: a markdown EMBED `![…](…)`, a plain markdown
        // LINK `[…](…)` (the form a document's rich body carries:
        // `[report.pdf](tg://document?id=doc0)`), and a bare `attach://<id>`
        // reference.
        if rest.starts_with("![")
            && let Some(end) = markdown_embed_end(rest)
        {
            let span = &rest[..end];
            if let Some(id) = managed_media_id(span) {
                let entry = media.iter().find(|m| m.id == id);
                out.push_str(&degraded_media_note(entry, id));
                i += end;
                continue;
            }
        }
        if rest.starts_with('[')
            && let Some(end) = markdown_link_end(rest)
        {
            let span = &rest[..end];
            if let Some(id) = managed_media_id(span) {
                let entry = media.iter().find(|m| m.id == id);
                out.push_str(&degraded_media_note(entry, id));
                i += end;
                continue;
            }
        }
        if let Some(prefix) = ORPHAN_MEDIA_SCHEMES
            .iter()
            .map(|(prefix, _)| *prefix)
            .find(|prefix| rest.starts_with(*prefix))
        {
            let after = &rest[prefix.len()..];
            let id_len = after
                .bytes()
                .take_while(|b| b.is_ascii_alphanumeric() || *b == b'_' || *b == b'-')
                .count();
            if id_len > 0 {
                let id = &after[..id_len];
                let entry = media.iter().find(|m| m.id == id);
                out.push_str(&degraded_media_note(entry, id));
                i += prefix.len() + id_len;
                continue;
            }
        }
        let ch = rest.chars().next().expect("i lies on a char boundary");
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

/// End offset of the markdown embed starting at `rest[0]` (which starts with
/// `![`), or `None` when `rest` does not open one.
fn markdown_embed_end(rest: &str) -> Option<usize> {
    // Strip only the `!`: what remains is the `[label](target)` link form, so
    // the two scanners share one implementation.
    let after_bang = rest.strip_prefix('!')?;
    markdown_link_end(after_bang).map(|end| end + 1)
}

/// End offset of the markdown LINK starting at `rest[0]` (which starts with
/// `[`), or `None` when `rest` does not open one.
///
/// The plain `[label](target)` form is where a DOCUMENT's reference lives in a
/// rich body — `[report.pdf](tg://document?id=doc0)` — while a picture or clip
/// rides as an embed. Degrading only the `![…](…)` embeds would leave the
/// document link behind, and a link whose target the array cannot answer is
/// still the whole-message 400 the degrade exists to get past (with a note
/// spliced into the URL, which is worse).
fn markdown_link_end(rest: &str) -> Option<usize> {
    let after_bracket = rest.strip_prefix('[')?;
    let close_alt = after_bracket.find(']')?;
    let after_alt = &after_bracket[close_alt + 1..];
    let after_paren = after_alt.strip_prefix('(')?;
    // A target is a single token: the URL, optionally followed by a `"title"`,
    // and never contains a `)`.
    let close_paren = after_paren.find(')')?;
    // Everything consumed up to `]`: `[` + label + `]` + `(`.
    let head = rest.len() - after_paren.len();
    Some(head + close_paren + 1)
}

/// The media id an embed or link span names, when it is a MANAGED reference —
/// one of the `tg://…?id=` / `attach://` forms the rich plane writes.
fn managed_media_id(span: &str) -> Option<&str> {
    let url_start = span.find("](")? + 2;
    let url = &span[url_start..];
    for (prefix, _) in ORPHAN_MEDIA_SCHEMES {
        if let Some(after) = url.strip_prefix(prefix) {
            let id_len = after
                .bytes()
                .take_while(|b| b.is_ascii_alphanumeric() || *b == b'_' || *b == b'-')
                .count();
            if id_len > 0 {
                return Some(&after[..id_len]);
            }
        }
    }
    None
}

/// Rewrite a media reference in an already-resolved rich body whose id has no
/// matching [`MediaEntry`] into its non-triggering form (probe-verified 200,
/// 2026-09-11) — see [`ORPHAN_MEDIA_SCHEMES`] for the five forms covered. Telegram
/// rejects the WHOLE message with `RICH_MESSAGE_PHOTO_INVALID` /
/// `RICH_MESSAGE_PHOTO_NO_MEDIA_FOUND` when a reference cannot be resolved, and prose
/// can carry such a reference as an example of the construct. `media` is the array of
/// the request this text belongs to; a reference naming an entry in it is left alone.
/// Sibling of [`neutralize_prose_media_html`], which closes the HTML-tag hole.
pub(crate) fn neutralize_orphan_photo_refs(text: &str, media: &[MediaEntry]) -> String {
    if !ORPHAN_MEDIA_SCHEMES
        .iter()
        .any(|(prefix, _)| text.contains(prefix))
    {
        return text.to_string();
    }
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    loop {
        // The EARLIEST match across all schemes wins, so text is always emitted in
        // order and a later scheme can never be rewritten ahead of an earlier one.
        let hit = ORPHAN_MEDIA_SCHEMES
            .iter()
            .filter_map(|(prefix, replacement)| {
                rest.find(prefix).map(|pos| (pos, *prefix, *replacement))
            })
            .min_by_key(|(pos, _, _)| *pos);
        let Some((pos, prefix, replacement)) = hit else {
            break;
        };
        out.push_str(&rest[..pos]);
        let after = &rest[pos + prefix.len()..];
        let id_len = after
            .bytes()
            .take_while(|b| b.is_ascii_alphanumeric() || *b == b'_' || *b == b'-')
            .count();
        let id = &after[..id_len];
        if !id.is_empty() && media.iter().any(|m| m.id == id) {
            out.push_str(prefix);
        } else {
            out.push_str(replacement);
        }
        rest = after;
    }
    out.push_str(rest);
    out
}

/// Every media reference in `text` whose id has no matching entry in `media` —
/// the references a rich rejection is about (#334, H4). Shares
/// [`ORPHAN_MEDIA_SCHEMES`] with [`neutralize_orphan_photo_refs`], so the
/// extractor and the neutralizer can never disagree about what a media reference
/// is. Sorted and deduped so a log line is stable across runs.
///
/// Test-only since #334: the live caller ([`super::api::rich_body_offenders`])
/// holds ids parsed out of a request body, so it uses [`unresolved_media_refs_by`].
/// Kept compiled for tests so both forms stay covered and provably agree.
#[cfg(test)]
pub(crate) fn unresolved_media_refs(text: &str, media: &[MediaEntry]) -> Vec<String> {
    unresolved_media_refs_by(text, |id| media.iter().any(|m| m.id == id))
}

/// [`unresolved_media_refs`] against a bare id set, for callers that hold the ids
/// parsed out of a request body rather than a [`MediaEntry`] slice.
pub(crate) fn unresolved_media_refs_by(text: &str, is_known: impl Fn(&str) -> bool) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for (prefix, _) in ORPHAN_MEDIA_SCHEMES {
        let mut rest = text;
        while let Some(pos) = rest.find(prefix) {
            let after = &rest[pos + prefix.len()..];
            let id_len = after
                .bytes()
                .take_while(|b| b.is_ascii_alphanumeric() || *b == b'_' || *b == b'-')
                .count();
            let id = &after[..id_len];
            if id.is_empty() || !is_known(id) {
                out.push(format!("{prefix}{id}"));
            }
            rest = after;
        }
    }
    out.sort();
    out.dedup();
    out
}

/// Recursively replace every `Code{lang:"mermaid"}` block with a
/// `Mermaid{source, result}` block by pre-validating each fence. Handles
/// top-level fences and fences nested inside quotes, list items, and details.
/// Boxed because the walk is recursive and an async fn cannot recurse
/// without indirection (E0733). Used by the HTML fallback path.
pub(crate) fn resolve_blocks(blocks: Vec<Block>) -> BoxFuture<'static, Vec<Block>> {
    async move {
        // One style for the whole block tree (#318) — same reasoning as
        // resolve_markdown_media_reporting: every fence in one message shares a
        // theme.
        let style = MermaidStyle::from_config();
        let mut out = Vec::with_capacity(blocks.len());
        for block in blocks {
            out.push(resolve_block(&style, block).await);
        }
        out
    }
    .boxed()
}

fn resolve_block(style: &MermaidStyle, block: Block) -> BoxFuture<'static, Block> {
    // The style is borrowed only for this call; the future is boxed for the
    // recursive walk, so clone the (small) style into it.
    let style = style.clone();
    async move {
        match block {
            Block::Code { lang, text }
                if lang.as_deref().is_some_and(is_mermaid_lang)
                    || (lang.is_none() && looks_like_mermaid_source(&text)) =>
            {
                let result = resolve_fence(&style, &text).await;
                Block::Mermaid {
                    source: text,
                    result,
                }
            }
            Block::Quote(inner) => Block::Quote(resolve_blocks(inner).await),
            Block::List(mut list) => {
                for item in &mut list.items {
                    item.children = resolve_blocks(std::mem::take(&mut item.children)).await;
                }
                Block::List(list)
            }
            Block::Details {
                summary,
                blocks,
                open,
            } => Block::Details {
                summary,
                blocks: resolve_blocks(blocks).await,
                open,
            },
            other => other,
        }
    }
    .boxed()
}

fn is_mermaid_lang(lang: &str) -> bool {
    lang.trim().eq_ignore_ascii_case("mermaid")
}

/// Markdown for a diagram that could not be rendered: a bold warning line,
/// then a code fence holding the renderer's error note and the original
/// source so the reader can see (and fix) what failed.
pub(crate) fn markdown_failure_block(err: &str, source: &str) -> String {
    format!(
        "> ⚠️ **Mermaid diagram could not be rendered**\n\n```\n{err}\n\nSource:\n{source}\n```"
    )
}

/// Markdown for a TRANSIENT failure (#1741): the renderer stalled, 5xx'd,
/// or dropped the image, which says nothing about the diagram's syntax.
/// The shared old headline ("could not be rendered") reads as a parse
/// rejection and sent an agent rewriting a valid diagram three times in
/// one session (2026-09-25 daemon log) before anyone curled the renderer.
/// The deterministic [`MermaidResult::ParseError`] path keeps the old
/// headline via [`markdown_failure_block`] because there the diagram IS
/// the problem.
pub(crate) fn markdown_failure_block_transport(err: &str, source: &str) -> String {
    format!(
        "> ⚠️ **Renderer failure, not a syntax error: your diagram was NOT modified**\n\n```\n{err}\n\nSource:\n{source}\n```"
    )
}

/// #189: the markdown failure block plus the shared svg escape hatch, for a
/// TRANSIENT failure ([`MermaidResult::Failed`]) only. In that case the
/// response had already passed the `2xx + image/*` check before the body was
/// lost, so the render very likely exists server-side and the link is worth
/// offering. A [`MermaidResult::ParseError`] is a deterministic rejection of
/// this exact source — the renderer produced no diagram, so the link would be
/// dead and the plain block stays. The URL is build-only: the browser does the
/// fetching, this host never touches mermaid.ink for it.
pub(crate) fn markdown_failure_block_with_link(
    err: &str,
    source: &str,
    style: &MermaidStyle,
) -> String {
    format!(
        "{}{}",
        markdown_failure_block_transport(err, source),
        svg_link_md(style, source)
    )
}

/// HTML for a successfully rendered diagram: a bare `<img>` in a `<figure>`,
/// which the Telegram rich-HTML parser turns into a native photo block.
pub(crate) fn image_html(url: &str) -> String {
    format!("<figure><img src=\"{}\"/></figure>", escape_html(url))
}

/// #134: rendered-image NOTE builder — NOT a failure: the diagram DID
/// render (owner directive 2026-09-10 03:56Z: a successful render is
/// never shown as an error). Legible explanation + raw source, with the
/// caller appending [`svg_link_html`] for the full-size vector link.
pub(crate) fn rendered_image_note(message: &str, source: &str) -> String {
    format!(
        "<b>🖼️ Diagram rendered as image</b>\n<blockquote>{}</blockquote>\n<pre><code>{}</code></pre>",
        escape_html(message),
        escape_html(source)
    )
}

/// HTML headline for a TRANSIENT failure (#1741): same split as
/// [`markdown_failure_block_transport`]. The renderer choked; the diagram
/// did not.
pub(crate) fn failure_html_transport(err: &str, source: &str) -> String {
    format!(
        "<b>⚠️ Renderer failure, not a syntax error: your diagram was NOT modified</b>\n<blockquote>{}</blockquote>\n<pre><code>{}</code></pre>",
        escape_html(err),
        escape_html(source)
    )
}

/// The ONE label every SVG escape hatch wears (#515).
///
/// Before this, the same `ink_url_svg` link shipped under two names — a short
/// `svg` label on the failure block, a longer "Open SVG vector" on the
/// capped-image path — so a reader could not tell two identical links apart.
/// #220 already mandated a single DRY builder emitting the long form; the
/// failure block inlined its own competing label instead of calling it.
pub(crate) const SVG_HATCH_LABEL: &str = "Open SVG vector";

/// #134 / #220 / #239: generic svg escape-hatch link fragment for markdown contexts —
/// a small `[Open SVG vector]` link to the full-size vector render when the diagram
/// is capped or scaled down. Always padded with trailing newline so subsequent markdown
/// blocks (e.g. tables, headers) start on a fresh line and retain proper block spacing.
pub(crate) fn svg_link_md(style: &MermaidStyle, source: &str) -> String {
    format!("\n[{SVG_HATCH_LABEL}]({})\n", ink_url_svg(style, source))
}

/// #134: generic svg escape-hatch link fragment for HTML-fallback
/// contexts — a small hatch anchor to the vector render (generic
/// hatch; the caller owns the trigger copy, ruling (a) 2026-09-10:
/// ONE semantic — generic hatch here, caller-side trigger).
///
/// #515: the anchor text is [`SVG_HATCH_LABEL`], the same label the
/// markdown builder emits, so both render paths read as one thing.
pub(crate) fn svg_link_html(style: &MermaidStyle, source: &str) -> String {
    format!(
        "\n<a href=\"{}\">[{SVG_HATCH_LABEL}]</a>",
        escape_html(&ink_url_svg(style, source))
    )
}

/// HTML for a diagram that could not be rendered: a bold warning line, the
/// renderer's error note in a blockquote, and the original source in a code
/// block so the reader can see (and fix) what failed.
pub(crate) fn failure_html(err: &str, source: &str) -> String {
    format!(
        "<b>⚠️ Mermaid diagram could not be rendered</b>\n<blockquote>{}</blockquote>\n<pre><code>{}</code></pre>",
        escape_html(err),
        escape_html(source)
    )
}
