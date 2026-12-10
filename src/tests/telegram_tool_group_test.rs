//! Tests for the processing-log flow renderers.
//!
//! Classic path: grouped tool calls render as native Telegram HTML using
//! `<blockquote expandable>` (Bot API 7.3+), never `<details>` — Telegram's
//! regular HTML parse mode does not support `<details>`, so that tag leaks
//! into the chat as literal text. Rich path (#420 path A): the rich API's
//! HTML INPUT mode is different — there `<details><summary>` is parsed
//! server-side into a native RichBlockDetails collapsible, so
//! `render_flow_details` emits exactly that wrapper.

use crate::channels::telegram::flow::{
    FlowEntry, FlowHeader, FlowOutcome, HeaderMarkup, extract_status_from_text, flow_header_text,
    humanize_duration, latest_activity_preview, pop_trailing_folded_texts,
    render_flow_details_with, render_flow_html_with,
};
use crate::channels::telegram::handler::{
    FlowLine, folded_duplicates_final, render_flow_details, render_flow_html, render_flow_rich,
};

fn tline(label: &str, context: &str) -> FlowLine {
    FlowLine::Tool {
        label: label.to_string(),
        context: context.to_string(),
        raw_context: String::new(),
    }
}

/// Build a bash flow line the way production does (#488): `context` is the
/// decorated, middle-truncated display hint and `raw_context` is the untruncated
/// command. Status extraction must read `raw_context`, so tests that assert
/// `#`-comment status go through this, not `tline` (which passed the raw command
/// as `context` and so tested input the pipeline never produces).
fn bash_line(raw_command: &str) -> FlowLine {
    let input = serde_json::json!({ "command": raw_command });
    FlowLine::Tool {
        label: "⚙️ bash".to_string(),
        context: crate::utils::tool_context_hint("bash", &input),
        raw_context: crate::utils::tool_status_source("bash", &input),
    }
}

#[test]
fn empty_group_renders_footer_only() {
    // ADR 0005 F1: with no entries there is no log block, so the classic message
    // collapses to the plain merged footer, which with elapsed_secs=0 (the
    // wrapper passes 0) is just the clock. The legacy live-status argument no
    // longer feeds the footer.
    assert_eq!(render_flow_html(&[], None), "⚙️ • 0:00 ⏱️");
    assert_eq!(render_flow_html(&[], Some("45s")), "⚙️ • 0:00 ⏱️");
}

#[test]
fn single_tool_renders_block() {
    // ADR 0005 F1: a single tool is no longer a plain one-liner — it renders as
    // a normal log block, the entry inside the blockquote and the merged footer
    // (status/activity + count + clock) on the plain line below.
    let out = render_flow_html(&[tline("✅ bash", "git status")], None);
    assert_eq!(
        out,
        "⚙️ • 0:00 ⏱️\n<blockquote expandable open><b>⛏️ bash git status</b>\n\n<b>✅ bash</b> <code>git status</code></blockquote>"
    );
    assert!(out.contains("<blockquote expandable"));
}

#[test]
fn single_tool_without_context_omits_trailing_space() {
    // Empty context → the entry body is just the bold label, no trailing
    // <code>/space, even now that a lone tool renders as a block.
    let out = render_flow_html(&[tline("⚙️ web_search", "")], None);
    assert!(out.contains(
        "<blockquote expandable open><b>⛏️ web_search</b>\n\n<b>⚙️ web_search</b></blockquote>"
    ));
    assert!(!out.contains("<b>⚙️ web_search</b> "));
    assert!(!out.contains("<code>"));
}

#[test]
fn multiple_tools_render_expandable_blockquote() {
    let out = render_flow_html(
        &[
            tline("✅ bash", "cargo fmt"),
            tline("✅ read_file", "handler.rs"),
            tline("❌ grep", "pattern"),
        ],
        None,
    );
    // ADR 0005 F1: the blockquote holds only the entry bodies; the status +
    // activity + count live in the merged footer (plain line after the block).
    assert!(
        out.starts_with("⚙️ • 0:00 ⏱️\n<blockquote expandable open><b>⛏️ grep pattern</b>\n\n")
    );
    assert!(out.contains("<b>✅ bash</b> <code>cargo fmt</code>"));
    assert!(out.contains("<b>✅ read_file</b> <code>handler.rs</code>"));
    assert!(out.contains("<b>❌ grep</b> <code>pattern</code></blockquote>"));
}

#[test]
fn blocks_are_separated_by_blank_lines() {
    let out = render_flow_html(
        &[
            tline("✅ bash", "cargo fmt"),
            FlowLine::Text("Reformatted three files.".to_string()),
            tline("✅ read_file", "handler.rs"),
        ],
        None,
    );
    // ADR 0005 F1: entries sit inside the blockquote separated by blank lines;
    // the summary header prefers the latest intermediary thought (#291).
    assert!(out.starts_with(
        "⚙️ • 0:00 ⏱️\n<blockquote expandable open><b>Reformatted three files.</b>\n\n"
    ));
    assert!(out.contains("<b>✅ bash</b> <code>cargo fmt</code>\n\nReformatted three files."));
    assert!(
        out.contains("Reformatted three files.\n\n<b>✅ read_file</b> <code>handler.rs</code>")
    );
}

#[test]
fn tool_context_renders_as_monospace() {
    // Paths / commands / queries read as code, not prose, in the expanded block.
    let out = render_flow_html(
        &[
            tline("✅ read", "src/channels/telegram/handler.rs"),
            tline("✅ bash", "cargo clippy --all-features"),
        ],
        None,
    );
    assert!(out.contains("<b>✅ read</b> <code>src/channels/telegram/handler.rs</code>"));
    assert!(out.contains("<b>✅ bash</b> <code>cargo clippy --all-features</code>"));
}

#[test]
fn intermediate_text_renders_inline_markdown() {
    // Narration folded into the block gets the same inline markdown as the final
    // completion below it: `code` spans, **bold**, *italic* render, not raw.
    let out = render_flow_html(
        &[
            tline("✅ bash", "grep foo"),
            FlowLine::Text("Calling `analyze_image` then **committing** the *fix*.".to_string()),
        ],
        None,
    );
    assert!(out.contains("<code>analyze_image</code>"));
    assert!(out.contains("<b>committing</b>"));
    assert!(out.contains("<i>fix</i>"));
    // No raw markdown markers survive — the body renders them and the
    // latest-activity preview strips them (#405).
    assert!(!out.contains("`analyze_image`"));
    assert!(!out.contains("**committing**"));
}

#[test]
fn never_emits_details_tags() {
    let out = render_flow_html(&[tline("✅ a", "x"), tline("✅ b", "y")], None);
    assert!(!out.contains("<details>"));
    assert!(!out.contains("<summary>"));
}

#[test]
fn escapes_html_in_labels_and_context() {
    let out = render_flow_html(
        &[
            tline("✅ bash", "grep '<details>' & \"stuff\""),
            tline("✅ edit_file", "a < b > c"),
        ],
        None,
    );
    assert!(out.contains("grep '&lt;details&gt;' &amp; \"stuff\""));
    assert!(out.contains("a &lt; b &gt; c"));
    // No raw angle brackets from content survive outside our own tags
    assert!(!out.contains("'<details>'"));
}

// ── latest_activity_preview: whole human-readable text, JSON/code skip (#481) ──

#[test]
fn preview_uses_whole_human_readable_text_untruncated() {
    // Amendment: the whole intermediary text is the status source — every
    // paragraph, newlines preserved, no 96-char cap.
    let long = "First paragraph of the plan.\nSecond line with more detail.\nThird line that pushes well past the old ninety-six character truncation limit so the whole thing survives.";
    let out = latest_activity_preview(&[
        tline("✅ bash", "cargo test"),
        FlowLine::Text(long.to_string()),
    ]);
    assert_eq!(out.as_deref(), Some(long));
}

#[test]
fn preview_skips_json_last_entry_back_to_narration() {
    // A raw-JSON last entry is not human-readable; the preview walks back to the
    // prior narration instead of showing `{"model": ...}`.
    let out = latest_activity_preview(&[
        FlowLine::Text("Checking the model roster.".to_string()),
        FlowLine::Text("{\"model\": \"deepseek-v4-flash\", \"ok\": true}".to_string()),
    ]);
    assert_eq!(out.as_deref(), Some("Checking the model roster."));
}

#[test]
fn preview_skips_code_block_last_entry() {
    let out = latest_activity_preview(&[
        FlowLine::Text("Here is the fix.".to_string()),
        FlowLine::Text("```rust\nfn main() {}\n```".to_string()),
    ]);
    assert_eq!(out.as_deref(), Some("Here is the fix."));
}

#[test]
fn preview_strips_inline_markdown_markers() {
    let out = latest_activity_preview(&[FlowLine::Text(
        "Calling `grep` then **committing** the *fix*.".to_string(),
    )]);
    assert_eq!(
        out.as_deref(),
        Some("Calling grep then committing the fix.")
    );
}

#[test]
fn preview_keeps_one_word_sentence_but_skips_bare_path() {
    // "Done." is narration (keeps letters); a bare path is raw output, skipped.
    assert_eq!(
        latest_activity_preview(&[FlowLine::Text("Done.".to_string())]).as_deref(),
        Some("Done.")
    );
    let out = latest_activity_preview(&[
        tline("✅ read_file", "handler.rs"),
        FlowLine::Text("src/channels/telegram/flow.rs".to_string()),
    ]);
    assert_eq!(out.as_deref(), Some("✅ read_file handler.rs"));
}

#[test]
fn preview_falls_back_to_tool_when_no_human_readable_text() {
    let out = latest_activity_preview(&[
        tline("✅ read_file", "handler.rs"),
        FlowLine::Text("[1,2,3]".to_string()),
    ]);
    assert_eq!(out.as_deref(), Some("✅ read_file handler.rs"));
}

#[test]
fn preview_is_none_when_empty() {
    assert_eq!(latest_activity_preview(&[]), None);
}

// ── bash flow rows name the work (#1135) ──

#[test]
fn bash_flow_hint_names_the_work_not_the_cd() {
    // The #909 shape end-to-end through the hint the flow row renders: the old
    // 80-byte middle truncation of the RAW command kept `cd <path>` at the head
    // and `| tail -40` at the tail and deleted the arguments. The ladder keeps
    // the tool name and its identifying argument and drops the preamble, so the
    // row never opens with the working-directory change.
    let out = bash_line(
        "cd /tmp/af-something && ~/.opencrabs/profiles/ops/skills/opencrabs-dev/tools/harvest/oc-prchecks fix/x --wait 2400 2>&1 | tail -40; echo \"RC=$?\"",
    );
    let FlowLine::Tool { context, .. } = out else {
        panic!("bash_line must produce a Tool line");
    };
    assert!(
        context.contains("oc-prchecks"),
        "the row must name the tool being run, got: {context:?}"
    );
    assert!(
        !context.starts_with("cd"),
        "the row must not open with the invariant `cd`, got: {context:?}"
    );
}

// ── extract_status_from_text: bash line-start # comments (#482) ──

#[test]
fn bash_comment_single_strips_decoration() {
    assert_eq!(
        extract_status_from_text("# --- Setup environment ---\nexport FOO=bar").as_deref(),
        Some("Setup environment")
    );
}

#[test]
fn bash_comment_multiple_join_with_newlines() {
    let cmd = "# Step one\napt-get update\n# Step two\napt-get install foo";
    assert_eq!(
        extract_status_from_text(cmd).as_deref(),
        Some("Step one\nStep two")
    );
}

#[test]
fn bash_comment_ignores_inline_hash_and_shebang() {
    // A shebang and an inline (not line-start) `#` are not status comments.
    let cmd = "#!/bin/bash\ncurl https://x.com/a#frag\necho ok";
    assert_eq!(extract_status_from_text(cmd), None);
}

#[test]
fn bash_comment_none_when_no_comments() {
    assert_eq!(extract_status_from_text("cargo build --release"), None);
}

#[test]
fn preview_uses_bash_comments_when_no_narration() {
    // No human-readable text → priority 2 pulls the bash command's comments.
    // bash_line (not tline) so the pipeline is realistic: context is decorated,
    // raw_context holds the raw command that extraction must read (#488).
    let out = latest_activity_preview(&[bash_line("# --- Installing deps ---\nnpm install")]);
    assert_eq!(out.as_deref(), Some("Installing deps"));
}

#[test]
fn preview_bash_comment_on_first_line_survives_decoration() {
    // The #488 regression: the display hint wraps the command as `` (`…`) ``, so
    // a comment on the command's FIRST line no longer starts with `#` after
    // decoration and was dropped. Reading raw_context restores it.
    let out = latest_activity_preview(&[bash_line("# --- Setup environment ---\nexport FOO=bar")]);
    assert_eq!(out.as_deref(), Some("Setup environment"));
}

#[test]
fn preview_bash_comment_survives_long_command_no_truncation() {
    // The display hint middle-truncates to 80 bytes, which elided comments in a
    // long command (#488). raw_context is untruncated, so a trailing comment
    // past the 80-byte budget still surfaces.
    let long = format!(
        "# Build step\n{}\n# Deploy step\nmake deploy",
        "echo padding-".repeat(12)
    );
    assert!(long.len() > 80);
    let out = latest_activity_preview(&[bash_line(&long)]);
    assert_eq!(out.as_deref(), Some("Build step\nDeploy step"));
}

#[test]
fn preview_narration_beats_bash_comments() {
    // Single-pass chronological: when narration is the latest event, it wins.
    let out = latest_activity_preview(&[
        bash_line("# --- Installing deps ---\nnpm install"),
        FlowLine::Text("Wiring up the new module.".to_string()),
    ]);
    assert_eq!(out.as_deref(), Some("Wiring up the new module."));
}

#[test]
fn preview_tool_overwrites_earlier_narration() {
    // Single-pass chronological (#249): a later tool call overwrites earlier narration.
    let out = latest_activity_preview(&[
        FlowLine::Text("Wiring up the new module.".to_string()),
        tline("🔍 glob", "src/**/*.rs"),
    ]);
    assert_eq!(out.as_deref(), Some("🔍 glob src/**/*.rs"));
}

// ── Mixed processing-log flow (tool calls + intermediate text) — #300 ──

#[test]
fn tool_plus_text_folds_into_one_blockquote() {
    let out = render_flow_html(
        &[
            tline("✅ bash", "git status"),
            FlowLine::Text("Checked the tree, all clean.".to_string()),
            tline("✅ read_file", "handler.rs"),
        ],
        None,
    );
    // ADR 0005 F1: tool + text fold into one blockquote body; the latest intermediary
    // thought (#291) precedes tool calls and rides as the unexpanded summary header.
    assert!(out.contains("<blockquote expandable open><b>Checked the tree, all clean.</b>\n\n"));
    let top_line = out.lines().next().unwrap();
    assert_eq!(top_line, "⚙️ • 0:00 ⏱️");
    assert!(out.contains("<b>✅ bash</b> <code>git status</code>"));
    assert!(out.contains("Checked the tree, all clean."));
    assert!(out.contains("<b>✅ read_file</b> <code>handler.rs</code>"));
    assert!(!out.contains("<details>"));
}

#[test]
fn text_only_flow_uses_processing_log_header() {
    let out = render_flow_html(&[FlowLine::Text("Switching provider…".to_string())], None);
    // Text-only flow (0 tools) still has an entry, so it renders a block; the
    // summary header shows the intermediary thought (#291).
    assert!(out.contains(
        "<blockquote expandable open><b>Switching provider…</b>\n\nSwitching provider…</blockquote>"
    ));
    let top_line = out.lines().next().unwrap();
    assert_eq!(top_line, "⚙️ • 0:00 ⏱️");
    assert!(!out.contains("tool calls"));
}

#[test]
fn intermediate_text_is_html_escaped_in_flow() {
    let out = render_flow_html(
        &[
            tline("✅ bash", "echo hi"),
            FlowLine::Text("result: <b>bold</b> & <script>alert(1)</script>".to_string()),
        ],
        None,
    );
    assert!(out.contains("&lt;b&gt;bold&lt;/b&gt; &amp; &lt;script&gt;"));
    // The injected tags must never survive as live HTML.
    assert!(!out.contains("<script>"));
}

#[test]
fn blank_text_entries_are_dropped() {
    let out = render_flow_html(
        &[tline("✅ bash", "x"), FlowLine::Text("   ".to_string())],
        None,
    );
    // Blank text is dropped, leaving one tool entry rendered as a normal block.
    assert_eq!(
        out,
        "⚙️ • 0:00 ⏱️\n<blockquote expandable open><b>⛏️ bash x</b>\n\n<b>✅ bash</b> <code>x</code></blockquote>"
    );
}

#[test]
fn empty_flow_renders_footer_only() {
    assert_eq!(render_flow_html(&[], None), "⚙️ • 0:00 ⏱️");
}

// ── folded_duplicates_final: block dedup against the final answer ──
// A streamed copy of the final answer can land folded in the collapsed block.
// On API providers the answer also comes back in response.content, so it must
// be dropped from the block or it renders twice (once folded, once as the
// completion). Streaming often folds only a truncated head, so the check must
// catch a PREFIX, not just an exact match.

#[test]
fn folded_dup_matches_exact_final() {
    let answer = "The rebuild finished and the binary is swapped in.";
    assert!(folded_duplicates_final(answer, answer));
}

#[test]
fn folded_dup_matches_truncated_prefix() {
    // The block captured only the streamed head, cut off mid-sentence.
    let folded = "Yes, Adolfo. After you told me to search for the tool, I";
    let final_text =
        "Yes, Adolfo. After you told me to search for the tool, I found it and used it.";
    assert!(folded_duplicates_final(folded, final_text));
}

#[test]
fn folded_dup_ignores_whitespace_differences() {
    let folded = "line one\n\n  line two three four five";
    let final_text = "line one line two three four five and the rest of the answer here";
    assert!(folded_duplicates_final(folded, final_text));
}

#[test]
fn folded_dup_rejects_distinct_narration() {
    // A genuine mid-turn narration line that isn't the final answer.
    let folded = "Let me trace the delivery path first.";
    let final_text = "The root cause is an exact-equality dedup that misses a truncated prefix.";
    assert!(!folded_duplicates_final(folded, final_text));
}

#[test]
fn folded_dup_rejects_short_shared_opening() {
    // Too short an overlap to be sure it's the answer, not a coincidental start.
    let folded = "Done.";
    let final_text = "Done. Here is the full breakdown of everything that changed this turn.";
    assert!(!folded_duplicates_final(folded, final_text));
}

#[test]
fn folded_dup_exact_short_answer_matches() {
    // #316: a short final answer folded verbatim used to slip under the
    // 20-char prefix guard and render twice (in the block AND as the
    // completion). Exact equality is a duplicate at any length.
    assert!(folded_duplicates_final("Dropped it.", "Dropped it."));
}

#[test]
fn folded_dup_exact_short_with_whitespace_matches() {
    assert!(folded_duplicates_final("  Dropped   it.\n", "Dropped it."));
}

#[test]
fn folded_dup_empty_sides_never_match() {
    assert!(!folded_duplicates_final("", ""));
    assert!(!folded_duplicates_final("", "Dropped it."));
    assert!(!folded_duplicates_final("Dropped it.", ""));
}

// ── Live status in the block header — single progress surface (#360) ──
// While the turn runs, the open block's header carries the rolling status
// ("N tool calls • read_file • 45s") so no standalone ticker message exists
// alongside the block. When the final response lands the status is cleared
// and the header settles back to the plain count.

#[test]
fn live_status_rides_in_footer() {
    // ADR 0005 F1: the live status/activity + count now rides in the merged
    // footer (plain line after the block), not a header inside the blockquote.
    // The wrapper passes elapsed_secs=0, so the clock reads 0:00 regardless of
    // the legacy live-status argument.
    let out = render_flow_html(
        &[
            tline("✅ bash", "cargo fmt"),
            FlowLine::Text("Reading the handler.".to_string()),
            tline("⚙️ read_file", "handler.rs"),
        ],
        Some("45s"),
    );
    assert!(
        out.starts_with(
            "⚙️ • 0:00 ⏱️\n<blockquote expandable open><b>Reading the handler.</b>\n\n"
        )
    );
    assert!(out.contains("<b>✅ bash</b> <code>cargo fmt</code>\n\nReading the handler.\n\n<b>⚙️ read_file</b> <code>handler.rs</code>"));
}

#[test]
fn no_duration_still_leads_with_activity() {
    // No elapsed duration yet: the header still leads with the latest activity
    // (here the most-recent tool line fallback) and the count, with no trailing
    // duration segment (#509).
    let out = render_flow_html(
        &[
            tline("✅ bash", "cargo fmt"),
            tline("✅ read_file", "handler.rs"),
        ],
        None,
    );
    assert!(out.starts_with(
        "⚙️ • 0:00 ⏱️\n<blockquote expandable open><b>⛏️ read_file handler.rs</b>\n\n"
    ));
    assert!(out.contains(
        "<b>✅ bash</b> <code>cargo fmt</code>\n\n<b>✅ read_file</b> <code>handler.rs</code>"
    ));
    assert!(!out.contains("45s"));
}

#[test]
fn running_tool_fallback_does_not_double_the_gear() {
    // The bare-tool fallback leads with a still-running tool whose label already
    // carries the running gear (`⚙️ bash`). The header prints its own gear, so
    // without the strip this would render a double gear (#509 follow-up).
    let out = render_flow_html(
        &[
            tline("⚙️ bash", "gh repo view"),
            tline("⚙️ bash", "gh pr list"),
        ],
        Some("10s"),
    );
    assert!(
        !out.contains("⚙️ ⚙️"),
        "the running-tool fallback must not double the footer gear: {out}"
    );
    assert!(out.contains("<blockquote expandable open><b>⛏️ bash gh pr list</b>"));
}

#[test]
fn live_status_on_text_only_flow_uses_processing_log_header() {
    let out = render_flow_html(
        &[FlowLine::Text("Looking into it.".to_string())],
        Some("15s"),
    );
    // Text-only flow: intermediary thought is preferred as the summary header (#291).
    assert_eq!(
        out,
        "⚙️ • 0:00 ⏱️\n<blockquote expandable open><b>Looking into it.</b>\n\nLooking into it.</blockquote>"
    );
}

#[test]
fn single_tool_progress_rides_in_footer() {
    // ADR 0005 F1: a lone tool call renders as a block; its progress (activity +
    // count) rides in the merged footer so the single surface shows progress
    // from call one.
    let out = render_flow_html(&[tline("⚙️ bash", "git status")], Some("bash • 5s"));
    assert_eq!(
        out,
        "⚙️ • 0:00 ⏱️\n<blockquote expandable open><b>⛏️ bash git status</b>\n\n<b>⚙\u{fe0f} bash</b> <code>git status</code></blockquote>"
    );
    assert!(out.contains("<blockquote expandable"));
}

// ── Header wall-clock duration + settled outcome states (#480) ──

#[test]
fn humanize_duration_precise_then_minutes() {
    // Precise wall-clock seconds under a minute, then "X min Ys" (#480).
    assert_eq!(humanize_duration(0), "0s");
    assert_eq!(humanize_duration(45), "45s");
    assert_eq!(humanize_duration(59), "59s");
    assert_eq!(humanize_duration(60), "1 min 0s");
    assert_eq!(humanize_duration(90), "1 min 30s");
    assert_eq!(humanize_duration(300), "5 min 0s");
    assert_eq!(humanize_duration(3661), "61 min 1s");
}

#[test]
fn flow_header_live_and_settled_formats() {
    // Live order (#509): pick + bold status message FIRST, then the italic
    // tool-call count, then the italic duration, `•`-separated.
    assert_eq!(
        flow_header_text(
            3,
            &FlowHeader::Live(Some("45s")),
            Some("Reading logs"),
            HeaderMarkup::Html
        ),
        "⛏️ <b>Reading logs</b> • <i>3 tool calls</i> • <i>45s</i>"
    );
    // No status message, duration present → count + duration (italic), no lead.
    assert_eq!(
        flow_header_text(3, &FlowHeader::Live(Some("45s")), None, HeaderMarkup::Html),
        "⛏️ <i>3 tool calls</i> • <i>45s</i>"
    );
    // Neither status nor duration (just started) → plain bold count / log.
    assert_eq!(
        flow_header_text(3, &FlowHeader::Live(None), None, HeaderMarkup::Html),
        "<b>3 tool calls</b>"
    );
    assert_eq!(
        flow_header_text(0, &FlowHeader::Live(None), None, HeaderMarkup::Html),
        "<b>Processing log</b>"
    );
    // Markdown dialect swaps the tags: `**`/`_` where HTML uses `<b>`/`<i>`.
    assert_eq!(
        flow_header_text(
            3,
            &FlowHeader::Live(Some("45s")),
            Some("Reading logs"),
            HeaderMarkup::Markdown
        ),
        "⛏️ **Reading logs** • _3 tool calls_ • _45s_"
    );
    // Live header with completed/failed tool status glyphs strips the glyph
    // so in-flight turns keep the ⛏ pick and do NOT present bare ✅ / ❌.
    assert_eq!(
        flow_header_text(
            55,
            &FlowHeader::Live(Some("3:14")),
            Some("✅ glob reviews/20260915-c14/**"),
            HeaderMarkup::Markdown
        ),
        "⛏️ **glob reviews/20260915-c14/**** • _55 tool calls_ • _3:14_"
    );
    assert_eq!(
        flow_header_text(
            55,
            &FlowHeader::Live(Some("3:14")),
            Some("❌ read_file missing.md"),
            HeaderMarkup::Html
        ),
        "⛏️ <b>read_file missing.md</b> • <i>55 tool calls</i> • <i>3:14</i>"
    );
    // Live header with genuine system status icons (like ⏳ compaction) keeps
    // the icon bare and drops the standing pick.
    assert_eq!(
        flow_header_text(
            2,
            &FlowHeader::Live(Some("10s")),
            Some("⏳ Compacting context…"),
            HeaderMarkup::Html
        ),
        "<b>⏳ Compacting context…</b> • <i>2 tool calls</i> • <i>10s</i>"
    );
    // Settled: outcome verb, count-in-parens, duration, fully bold; count clause
    // dropped when no tools ran. The status-message arg is ignored when settled.
    assert_eq!(
        flow_header_text(
            12,
            &FlowHeader::Settled {
                icon: "✅",
                verb: "Finished",
                duration: "45s"
            },
            None,
            HeaderMarkup::Html
        ),
        "<b>✅ Finished (12 tool calls, 45s)</b>"
    );
    assert_eq!(
        flow_header_text(
            0,
            &FlowHeader::Settled {
                icon: "✅",
                verb: "Finished",
                duration: "45s"
            },
            None,
            HeaderMarkup::Html
        ),
        "<b>✅ Finished (45s)</b>"
    );
}

#[test]
fn flow_outcome_icons_and_verbs() {
    assert_eq!(FlowOutcome::Finished.icon_verb(), ("✅", "Finished"));
    assert_eq!(FlowOutcome::Failed.icon_verb(), ("❌", "Failed"));
    assert_eq!(FlowOutcome::TimedOut.icon_verb(), ("⏱️", "Timed out"));
}

#[test]
fn settled_outcome_renders_block_header_over_lone_tool() {
    // A settled outcome always renders the block header (not the live lone-tool
    // one-liner) so the ❌/✅/⏱ badge, count, and duration show (#480).
    let out = render_flow_html_with(
        &[tline("✅ bash", "cargo test")],
        &FlowHeader::Settled {
            icon: "❌",
            verb: "Failed",
            duration: "12s",
        },
    );
    // ADR 0005 F1: the settled outcome badge + count now renders in the merged
    // footer below the log block, not as a header inside the blockquote.
    assert_eq!(
        out,
        "❌ • 0:00 ⏱️\n<blockquote expandable><b>⛏️ bash cargo test</b>\n\n<b>✅ bash</b> <code>cargo test</code></blockquote>"
    );
}

#[test]
fn settled_block_carries_no_activity_preview_classic() {
    // #498: the latest-activity preview is live-only. Once the block settles,
    // the stale narration must NOT stick under the Finished header — the rollup
    // stands alone. The narration still lives in the collapsed body log; only
    // the header-attached `•` preview is suppressed.
    let out = render_flow_html_with(
        &[
            tline("✅ bash", "cargo test"),
            FlowLine::Text("Running the test suite".to_string()),
        ],
        &FlowHeader::Settled {
            icon: "✅",
            verb: "Finished",
            duration: "3 min 15s",
        },
    );
    // The narration still lives in the collapsed body log, and the summary
    // header prefers the intermediary thought (#291).
    assert!(
        out.starts_with("✅ • 0:00 ⏱️\n<blockquote expandable><b>Running the test suite</b>\n\n")
    );
    assert!(out.contains("Running the test suite"));
}

#[test]
fn settled_block_carries_no_activity_preview_rich() {
    // #498, rich <details> surface (the one Adolfo runs): summary header
    // prefers intermediary thought (#291).
    let out = render_flow_details_with(
        &[
            tline("✅ bash", "cargo test"),
            FlowLine::Text("Running the test suite".to_string()),
        ],
        &FlowHeader::Settled {
            icon: "✅",
            verb: "Finished",
            duration: "3 min 15s",
        },
    );
    assert!(
        out.starts_with("<p>✅ • 0:00 ⏱️</p><details><summary><sub>Running the test suite</sub>")
    );
}

// ── Rich API flow rendering tests (#393) ─────────────────────────────────────

#[test]
fn rich_empty_group_renders_header_only() {
    assert_eq!(render_flow_rich(&[], None, false), "**Processing log**");
}

#[test]
fn rich_single_tool_renders_plain_line() {
    let out = render_flow_rich(&[tline("✅ bash", "git status")], None, false);
    assert_eq!(out, "**✅ bash** `git status`");
    // Single tool: no blockquote wrapping, just bold label + context
    assert!(!out.contains(">"));
}

#[test]
fn rich_multiple_tools_render_markdown_header() {
    let out = render_flow_rich(
        &[tline("✅ bash", "git status"), tline("✅ read", "file.rs")],
        None,
        false,
    );
    // No narration: the activity fallback (most recent tool line) leads the
    // header, bold, then the italic count (#509). Icon-led activity: the
    // standing gear is stripped (owner directive 2026-08-29).
    assert!(out.starts_with("⛏️ **read file.rs** • _2 tool calls_\n\n"));
    assert!(out.contains("**✅ bash** `git status`"));
    assert!(out.contains("**✅ read** `file.rs`"));
}

#[test]
fn rich_live_status_in_header() {
    // Status-first order (#509): narration (bold) leads, then the count and the
    // duration (italic).
    let out = render_flow_rich(
        &[
            tline("✅ bash", "x"),
            FlowLine::Text("Searching.".to_string()),
            tline("⚙️ grep", "pattern"),
        ],
        Some("10s"),
        false,
    );
    assert!(out.starts_with("⛏️ **grep pattern** • _2 tool calls_ • _10s_\n\n"));
}

#[test]
fn rich_single_tool_live_status_appends() {
    let out = render_flow_rich(&[tline("⚙️ bash", "git status")], Some("bash • 5s"), false);
    assert_eq!(out, "**⚙️ bash** `git status` • bash • 5s");
}

// ── Rich-API details flow rendering (#420 path A) ──

#[test]
fn details_empty_group_renders_footer_only() {
    // ADR 0005 F1: no entries → a plain <sub> footer line, no <details> wrapper.
    assert_eq!(render_flow_details(&[], None), "<sub>⚙️ • 0:00 ⏱️</sub>");
}

#[test]
fn details_single_tool_renders_details_block() {
    // ADR 0005 F1: a lone tool line now renders as a full <details> block, the
    // merged footer as the <sub> summary and the entry as a <p> body.
    let out = render_flow_details(&[tline("✅ bash", "git status")], None);
    assert_eq!(
        out,
        "<p>⚙️ • 0:00 ⏱️</p><details open><summary><sub>⛏️ bash git status</sub></summary>\
         <p><b>✅ bash</b> <code>git status</code></p></details>"
    );
    assert!(out.contains("<details open>"));
}

#[test]
fn details_multiple_tools_wrap_in_live_open_details() {
    let out = render_flow_details(
        &[tline("✅ bash", "git status"), tline("✅ read", "file.rs")],
        None,
    );
    // Live turn (#1021): the processing-log details block is open by default so
    // tool activity stays visible across refresh edits; the merged footer is the
    // <sub> summary (#405).
    assert!(out.starts_with(
        "<p>⚙️ • 0:00 ⏱️</p><details open><summary><sub>⛏️ read file.rs</sub></summary>"
    ));
    assert!(out.ends_with("</details>"));
    assert!(out.contains("<details open>"));
    // Each entry is its own <p>: the rich HTML parser ignores raw newlines,
    // so without block-level wrapping the log runs together as one wall.
    assert!(out.contains("<p><b>✅ bash</b> <code>git status</code></p>"));
    assert!(out.contains("<p><b>✅ read</b> <code>file.rs</code></p>"));
}

#[test]
fn details_summary_carries_live_status() {
    let out = render_flow_details(
        &[
            tline("✅ bash", "x"),
            FlowLine::Text("Grepping.".to_string()),
            tline("⚙️ grep", "pattern"),
        ],
        Some("10s"),
    );
    let summary_end = out.find("</summary>").expect("summary");
    let summary = &out[..summary_end];
    // ADR 0005 F1: the merged footer is the summary — cog + narration + count +
    // clock. The wrapper passes elapsed_secs=0, so the clock reads 0:00.
    assert!(out.starts_with("<p>⚙️ • 0:00 ⏱️</p>"));
    // Summary carries latest intermediary thought (#291)
    assert!(summary.contains("<sub>Grepping.</sub>"));
}

#[test]
fn details_collapsed_summary_shows_intermediate_narration() {
    // Regression (#405): the COLLAPSED rich block must surface the latest
    // narration in its summary — the body is hidden by default, so the summary
    // is the only place a user sees mid-turn progress. Narration wins over the
    // trailing tool line as the preview source (#481, #291).
    let out = render_flow_details(
        &[
            FlowLine::Text("Running the test suite".to_string()),
            tline("⚙️ bash", "cargo test"),
        ],
        Some("45s"),
    );
    let summary_end = out.find("</summary>").expect("summary");
    let summary = &out[..summary_end];
    // Summary header prefers intermediary thought (#291)
    assert!(summary.contains("Running the test suite"));
}

#[test]
fn details_escapes_html_in_tool_context() {
    let out = render_flow_details(&[tline("✅ bash", "a < b"), tline("✅ read", "x.rs")], None);
    assert!(out.contains("<code>a &lt; b</code>"));
}

// ── Latest-activity preview in the collapsed block (#405) ──

#[test]
fn collapsed_preview_prefers_narration_over_tool_line() {
    // #481, #291: the status source is the most recent human-readable narration — the
    // latest thing the agent SAID — even when a tool line follows it (that
    // narration usually describes the tool now running), which reads better
    // than a bare "⚙️ read_file src/agent.rs".
    let out = render_flow_html(
        &[
            FlowLine::Text("Checking how the scheduler resolves the next run".to_string()),
            tline("✅ bash", "grep flow"),
            tline("⚙️ read_file", "src/agent.rs"),
        ],
        None,
    );
    // Intermediary thought preview rides in the summary header (#291).
    assert!(
        out.contains(
            "<blockquote expandable open><b>Checking how the scheduler resolves the next run</b>\n\n"
        ),
        "header must carry the latest activity preview: {out}"
    );
    // Full chronological log still follows for the expanded view.
    assert!(out.contains("<b>⚙️ read_file</b> <code>src/agent.rs</code>"));
}

#[test]
fn preview_keeps_long_text_whole_and_strips_markdown() {
    // #481 amendment: no truncation. Inline markers still stripped so the
    // preview never shows raw ** source.
    let long = format!("**{}**", "x".repeat(200));
    let out = render_flow_html(&[tline("✅ bash", "a"), FlowLine::Text(long)], None);
    // ADR 0005 F1: the narration preview rides in the merged footer; it stays
    // whole and markdown markers are stripped before it is shown.
    let footer = out.rsplit('\n').next().unwrap();
    assert!(!footer.contains('…'), "not truncated: {footer}");
    assert!(
        footer.contains(&"x".repeat(200)),
        "whole text kept: {footer}"
    );
    assert!(!footer.contains("**"), "markers stripped: {footer}");
}

// ── trailing folded-answer reclaim (#478) ───────────────────────────

#[test]
fn trailing_text_run_pops_joined_in_order() {
    // The incident shape: tool rounds, then TWO trailing answer texts
    // (the second folded after a queued follow-up). Both must come out,
    // in order, so neither stays imprisoned in the block.
    let mut entries = vec![
        FlowEntry::Tool(0),
        FlowEntry::Text("first part of the answer".into()),
        FlowEntry::Text("Already factored in. Standing by.".into()),
    ];
    let (reclaimed, trailer) = pop_trailing_folded_texts(&mut entries, false);
    assert_eq!(
        reclaimed.as_deref(),
        Some("first part of the answer\n\nAlready factored in. Standing by.")
    );
    assert_eq!(trailer, None);
    assert_eq!(entries.len(), 1, "tool entry stays");
    assert!(matches!(entries[0], FlowEntry::Tool(0)));
}

#[test]
fn text_only_flow_pops_everything() {
    let mut entries = vec![
        FlowEntry::Text("the whole answer".into()),
        FlowEntry::Text("plus a follow-up".into()),
    ];
    let (reclaimed, _) = pop_trailing_folded_texts(&mut entries, false);
    assert!(
        reclaimed
            .as_deref()
            .unwrap_or_default()
            .starts_with("the whole answer")
    );
    assert!(entries.is_empty());
}

#[test]
fn tool_last_flow_reclaims_nothing() {
    // Trailing tool call = the answer is in response.content, not folded.
    let mut entries = vec![FlowEntry::Text("narration".into()), FlowEntry::Tool(0)];
    assert_eq!(pop_trailing_folded_texts(&mut entries, false), (None, None));
    assert_eq!(entries.len(), 2, "nothing consumed");
}

// ── folded narration cap keeps the block compact (#489) ─────────────

#[test]
fn long_folded_narration_is_capped_in_the_block() {
    // A verbose CLI narration entry (over the 300-char cap) renders
    // truncated with an ellipsis, so the collapsed block stays small and
    // more tool rounds fit before the 30K rich size freeze.
    let long = "x".repeat(1200);
    let out = render_flow_html(
        &[
            tline("✅ bash", "cargo test"),
            FlowLine::Text(long.clone()),
            FlowLine::Text("all done here now".into()),
            tline("✅ read", "flow.rs"),
        ],
        None,
    );
    assert!(out.contains('…'), "capped body entry ends with an ellipsis");
    // A LATER human text is the latest-activity preview (#487, shown whole),
    // so the long entry is body-only and its full run must NOT appear.
    assert!(!out.contains(&long), "body narration must be truncated");
}

#[test]
fn test_tool_class_icons() {
    use crate::channels::telegram::flow::{ToolClass, tool_entry_icon};

    assert_eq!(ToolClass::from_tool_name("read_file").class_icon(), "📄");
    assert_eq!(ToolClass::from_tool_name("write_file").class_icon(), "📝");
    assert_eq!(ToolClass::from_tool_name("grep").class_icon(), "🔍");
    assert_eq!(ToolClass::from_tool_name("bash").class_icon(), "💻");
    assert_eq!(ToolClass::from_tool_name("plan").class_icon(), "📋");
    assert_eq!(
        ToolClass::from_tool_name("session_notify").class_icon(),
        "✉️"
    );
    assert_eq!(
        ToolClass::from_tool_name("config_manager").class_icon(),
        "⚙️"
    );
    assert_eq!(
        ToolClass::from_tool_name("load_brain_file").class_icon(),
        "🧠"
    );
    assert_eq!(ToolClass::from_tool_name("index_search").class_icon(), "🧠");
    // The one-release legacy alias (#1214) must group identically: a model or
    // saved prompt still calling `memory_search` should not drop into the
    // unknown-tool bucket mid-conversation.
    assert_eq!(
        ToolClass::from_tool_name("memory_search").class_icon(),
        "🧠"
    );
    assert_eq!(
        ToolClass::from_tool_name("session_search").class_icon(),
        "🧠"
    );
    assert_eq!(
        ToolClass::from_tool_name("channel_search").class_icon(),
        "🧠"
    );
    assert_eq!(ToolClass::from_tool_name("http_request").class_icon(), "🌐");
    assert_eq!(ToolClass::from_tool_name("cron_manage").class_icon(), "⏰");
    assert_eq!(ToolClass::from_tool_name("web_search").class_icon(), "🌐");
    assert_eq!(ToolClass::from_tool_name("exa_search").class_icon(), "🌐");
    assert_eq!(ToolClass::from_tool_name("brave_search").class_icon(), "🌐");

    // Completion status mapping: running/success uses class icon, failure uses ❌
    assert_eq!(tool_entry_icon("read_file", None), "📄");
    assert_eq!(tool_entry_icon("read_file", Some(true)), "📄");
    assert_eq!(tool_entry_icon("read_file", Some(false)), "❌");
    assert_eq!(tool_entry_icon("bash", Some(false)), "❌");

    // Clean tool entry mapping
    let (icon, target) =
        crate::channels::telegram::flow::clean_tool_entry("read_file", Some(true), "foo.rs", false);
    assert_eq!(icon, "📄");
    assert_eq!(target, "foo.rs");

    let (plan_label, plan_target) =
        crate::channels::telegram::flow::clean_tool_entry("plan", Some(true), "show_plan", false);
    assert_eq!(plan_label, "📋 plan");
    assert_eq!(plan_target, "show_plan");

    let (cron_icon, cron_target) = crate::channels::telegram::flow::clean_tool_entry(
        "cron_manage",
        Some(true),
        "list jobs",
        false,
    );
    assert_eq!(cron_icon, "⏰");
    assert_eq!(cron_target, "list jobs");

    let (cron_empty_label, cron_empty_target) =
        crate::channels::telegram::flow::clean_tool_entry("cron_manage", Some(true), "", false);
    assert_eq!(cron_empty_label, "⏰ cron_manage");
    assert_eq!(cron_empty_target, "");

    let (notify_icon, notify_target) = crate::channels::telegram::flow::clean_tool_entry(
        "session_notify",
        Some(true),
        "[ISSUE DISPATCH: #273]",
        false,
    );
    assert_eq!(notify_icon, "✉️");
    assert_eq!(notify_target, "[ISSUE DISPATCH: #273]");

    let (notify_empty_label, notify_empty_target) =
        crate::channels::telegram::flow::clean_tool_entry("session_notify", Some(true), "", false);
    assert_eq!(notify_empty_label, "✉️ session_notify");
    assert_eq!(notify_empty_target, "");

    // Context hint extraction tests for session_notify and session_search
    let notify_input = serde_json::json!({
        "action": "send",
        "message": "[ISSUE DISPATCH: #273]\nTarget: #273",
        "target_session": "530c29ec-596e-43a4-9c7e-1b6dfc3cd870"
    });
    assert_eq!(
        crate::utils::tool_context_hint("session_notify", &notify_input),
        "[ISSUE DISPATCH: #273]"
    );

    let notify_target_only = serde_json::json!({
        "target_session": "530c29ec-596e-43a4-9c7e-1b6dfc3cd870"
    });
    assert_eq!(
        crate::utils::tool_context_hint("session_notify", &notify_target_only),
        "to 530c29ec-596e-43a4-9c7e-1b6dfc3cd870"
    );

    let notify_status = serde_json::json!({
        "action": "status",
        "notify_id": "notif_123"
    });
    assert_eq!(
        crate::utils::tool_context_hint("session_notify", &notify_status),
        "status notif_123"
    );

    let search_list = serde_json::json!({
        "operation": "list",
        "status": "all"
    });
    assert_eq!(
        crate::utils::tool_context_hint("session_search", &search_list),
        "list"
    );

    let search_list_active = serde_json::json!({
        "operation": "list",
        "status": "active"
    });
    assert_eq!(
        crate::utils::tool_context_hint("session_search", &search_list_active),
        "list (active)"
    );

    let search_title = serde_json::json!({
        "operation": "query",
        "title_contains": "HQ"
    });
    assert_eq!(
        crate::utils::tool_context_hint("session_search", &search_title),
        "title: HQ"
    );
}

/// #1135: the bash flow row must name the work, not the delivery.
///
/// The card used to middle-truncate the RAW command to 80 bytes, and
/// `truncate_middle` keeps both ends — so the invariant `cd <path>` survived at
/// the head and `| tail -40` at the tail while every argument that identified
/// the call was deleted. This is the #909 shape that produced the complaint.
#[test]
fn bash_flow_row_names_the_work_not_the_preamble() {
    const FLOW_909: &str = "cd /tmp/af-something && ~/.opencrabs/profiles/ops/skills/opencrabs-dev/tools/harvest/oc-prchecks fix/x --wait 2400 2>&1 | tail -40; echo \"RC=$?\"";

    let line = bash_line(FLOW_909);
    let context = match &line {
        FlowLine::Tool { context, .. } => context.clone(),
        // No `{other:?}` here: `FlowLine` has no `Debug` derive, and adding one
        // would expose `raw_context` (unredacted commands) in any log line.
        _ => panic!("expected a FlowLine::Tool from bash_line()"),
    };

    assert!(
        context.contains("oc-prchecks"),
        "the row must name the tool being run, got: {context:?}"
    );
    assert!(
        !context.starts_with("cd"),
        "the invariant preamble must not lead the row, got: {context:?}"
    );
    assert!(
        !context.contains("tail -40") && !context.contains("RC="),
        "delivery plumbing is not the work, got: {context:?}"
    );
    assert!(
        context.len() <= crate::utils::command_label::BASH_LABEL_CAP,
        "row is {} bytes, over the {}-byte cap: {context:?}",
        context.len(),
        crate::utils::command_label::BASH_LABEL_CAP
    );

    // The cap is the labeler's, so the raw command must still be intact
    // downstream: #488 reads `#` comments out of `raw_context`.
    match &line {
        FlowLine::Tool { raw_context, .. } => assert_eq!(raw_context, FLOW_909),
        _ => unreachable!(),
    }
}

/// `run_code` is a Python sandbox, not a shell command. Before this it fell
/// through to `ToolClass::Other` and rendered the same ⛏️ as any unclassified
/// tool, so a roll could not distinguish "a program drove ten tool calls" from
/// "something unknown happened".
#[test]
fn run_code_gets_its_own_icon_and_a_meaningful_hint() {
    use crate::channels::telegram::flow::{ToolClass, clean_tool_entry, tool_entry_icon};

    assert_eq!(ToolClass::from_tool_name("run_code").class_icon(), "🧩");
    assert_eq!(tool_entry_icon("run_code", None), "🧩");
    assert_eq!(tool_entry_icon("run_code", Some(true)), "🧩");
    // Failure still wins over the class icon.
    assert_eq!(tool_entry_icon("run_code", Some(false)), "❌");

    // bash keeps 💻: the two surfaces must stay tellable apart, because one is
    // a shell command and the other is a program that calls our own tools.
    assert_eq!(ToolClass::from_tool_name("bash").class_icon(), "💻");
    assert_ne!(
        ToolClass::from_tool_name("run_code").class_icon(),
        ToolClass::from_tool_name("bash").class_icon(),
        "run_code must not collapse into the bash icon"
    );
    // `execute_code` is retired (#1218): the name no longer classifies as
    // Shell, because there is no such tool to classify. `bash` above keeps 💻
    // and `run_code` keeps 🧩, so the two live surfaces stay tellable apart.

    // The row renders `🧩 <hint>`, not `🧩 run_code <hint>` — `run_code` is in
    // the icon+context arm, so the tool name is not repeated beside the work.
    let (label, context) = clean_tool_entry(
        "run_code",
        Some(true),
        "rows = db.execute('select 1')",
        false,
    );
    assert_eq!(label, "🧩");
    assert_eq!(context, "rows = db.execute('select 1')");

    // A program's only string field is its whole source. The row joins its
    // meaningful statements with `"; "` instead of showing the first line
    // alone, and the cap ladder drops trailing statements rather than cutting
    // through one (#1181).
    let program = serde_json::json!({
        "code": "\n# fetch the rows\nimport json\nfrom pathlib import Path\n\nrows = db.execute(\"select 1\")\nprint(rows)\n",
        "timeout_secs": 30
    });
    assert_eq!(
        crate::utils::tool_context_hint("run_code", &program),
        "rows = db.execute(\"select 1\"); print(rows)",
        "the hint must join every meaningful statement, not just the first"
    );

    // Scaffolding is not work: blanks, comments and imports are dropped, and a
    // trailing `:` goes too, because in a joined chain `for row in rows:; …`
    // reads as a syntax error.
    let loop_program = serde_json::json!({
        "code": "rows = db.execute(\"select 1\")\nfor row in rows:\n    print(row[\"id\"])\n"
    });
    assert_eq!(
        crate::utils::tool_context_hint("run_code", &loop_program),
        "rows = db.execute(\"select 1\"); for row in rows; print(row[\"id\"])"
    );

    // Over the cap, the ladder drops WHOLE trailing statements and counts them.
    // The failure this pins: middle-truncating the joined label kept the head of
    // one statement and the tail of another and spliced them into text that was
    // never in the program.
    let long_tail: Vec<String> = (0..40)
        .map(|i| {
            format!(
                "value_{} = compute({}, \"a fairly long argument here\")",
                i, i
            )
        })
        .collect();
    let long_program = serde_json::json!({ "code": long_tail.join("\n") });
    let long_hint = crate::utils::tool_context_hint("run_code", &long_program);
    assert!(
        long_hint.len() <= 240,
        "the label must respect CODE_LABEL_CAP, got {} bytes: {}",
        long_hint.len(),
        long_hint
    );
    assert!(
        long_hint.starts_with("value_0 = compute(0,"),
        "the label must start at the first statement, got: {}",
        long_hint
    );
    let (kept, dropped) = long_hint
        .rsplit_once(" +")
        .expect("an over-cap label must count what it dropped");
    assert!(
        dropped.ends_with(" more"),
        "the drop tail must read `+N more`, got: {}",
        dropped
    );
    assert!(
        kept.split("; ").count() < 40,
        "the ladder must drop statements, not keep all 40"
    );
    // Each kept statement must be WHOLE. Every statement here ends in `)`, so a
    // cut mid-statement shows up as a segment that does not.
    for stmt in kept.split("; ") {
        assert!(
            stmt.ends_with(')'),
            "a kept statement must be whole, got: {}",
            stmt
        );
    }

    // A program of nothing but scaffolding must still name something rather
    // than render an empty context.
    let scaffolding_only = serde_json::json!({ "code": "# nothing here\nimport os\n" });
    assert_eq!(
        crate::utils::tool_context_hint("run_code", &scaffolding_only),
        "2 line(s)"
    );

    // Missing `code` entirely must not panic and must not leak the tool name
    // into the context slot.
    assert_eq!(
        crate::utils::tool_context_hint("run_code", &serde_json::json!({})),
        ""
    );
}
