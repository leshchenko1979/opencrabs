//! Channel capabilities preamble (#1773, port of fork #295 with the fork
//! #513 fence fix folded in).
//!
//! What is pinned here and why:
//!
//! 1. **Placement + idempotence.** The injected block lands before
//!    `--- Runtime Info ---` (or appends when absent), and re-injection is a
//!    no-op. A duplicated block would re-bill tokens on every turn.
//! 2. **The fence example must be one the renderer accepts (#513).** The
//!    mermaid resolvers trim the fence info string and accept EXACTLY
//!    `mermaid` (src/utils/mermaid.rs:95,144; telegram rich mermaid
//!    :1123). An example like "```mermaid vertical" ships the diagram as an
//!    ordinary code fence: no render, no image, and no error.
//! 3. **The loader stays channel-agnostic.** Channel awareness is a
//!    per-session runtime decision; one process serves Telegram, Discord,
//!    Slack and cron alike, so the startup brain must carry no block.
//! 4. **Telegram is the ONLY channel with a block (#1260).** The generic
//!    file-delivery block and the #1773 directive it carried are gone, so a
//!    Discord/Slack/WhatsApp session gets no capabilities block at all.
//! 5. **Survival across compaction.** Upstream welds nothing onto the
//!    summary (#1649/#1676) because `system_brain` survives compaction
//!    untouched: that property is asserted here, so a future compaction
//!    rework cannot silently drop the block.

use crate::brain::agent::context::{AgentContext, CompactionScope};
use crate::brain::agent::service::AgentService;
use crate::brain::prompt_builder::{
    BrainLoader, TELEGRAM_CHANNEL_CAPABILITIES_MARKER, has_telegram_channel_capabilities,
    inject_channel_capabilities, inject_telegram_channel_capabilities,
    telegram_channel_capabilities,
};
use tempfile::TempDir;

#[test]
fn test_inject_telegram_channel_capabilities_explicit() {
    let brain_with_runtime = "You are OpenCrabs.\n\n--- Runtime Info ---\nModel: test\n";
    let injected = inject_telegram_channel_capabilities(brain_with_runtime);
    assert!(has_telegram_channel_capabilities(&injected));
    // #513: the preamble must demonstrate the fence tag the renderer accepts.
    assert!(
        injected.contains("tag the fence exactly ```mermaid"),
        "the preamble must show the exact fence tag the renderer accepts"
    );
    assert!(
        !injected.contains("```mermaid "),
        "no mermaid example may carry a suffixed info string: the renderer \
         trims it and accepts only exactly mermaid"
    );
    assert!(injected.contains("- Markdown tables: GFM tables rendered natively"));
    assert!(injected.contains("- HTML glyphs / formatting"));
    assert!(injected.contains("- Image includes: Markdown syntax"));
    // #1260: the #1773 file-delivery directive is gone from the block.
    assert!(
        !injected.contains("- Report/research files:"),
        "the file-delivery directive was removed by #1260 and must not return"
    );
    assert!(
        !injected.contains("--- CHANNEL FILE DELIVERY ---"),
        "the generic block was removed by #1260 and must not be emitted"
    );

    // Ensure it was placed before Runtime Info
    let cap_pos = injected.find(TELEGRAM_CHANNEL_CAPABILITIES_MARKER).unwrap();
    let runtime_pos = injected.find("--- Runtime Info ---").unwrap();
    assert!(cap_pos < runtime_pos);

    // Idempotent injection
    let injected_again = inject_telegram_channel_capabilities(&injected);
    assert_eq!(injected, injected_again);
}

#[test]
fn test_inject_telegram_channel_capabilities_without_runtime_info() {
    let plain_brain = "You are OpenCrabs.\n";
    let injected = inject_telegram_channel_capabilities(plain_brain);
    assert!(has_telegram_channel_capabilities(&injected));
    assert!(injected.starts_with("You are OpenCrabs."));
}

#[test]
fn test_brain_loader_does_not_inject_channel_capabilities() {
    // Channel awareness is a per-session runtime decision (#295/#1773), not
    // a property of the startup brain: one process serves Telegram, Discord,
    // Slack and cron sessions alike, so the loader must stay channel-agnostic.
    let temp_dir = TempDir::new().unwrap();
    let loader = BrainLoader::new(temp_dir.path().to_path_buf());

    let brain = loader.build_core_brain(None, true);
    assert!(!has_telegram_channel_capabilities(&brain));
}

#[test]
fn test_channel_capabilities_dispatcher() {
    let brain = "You are OpenCrabs.\n\n--- Runtime Info ---\n";

    // Telegram-bound: renderer capabilities block.
    let telegram = inject_channel_capabilities(brain, true);
    assert!(has_telegram_channel_capabilities(&telegram));

    // Not Telegram-bound (TUI, cron, and — since #1260 — every other channel):
    // no block at all. The generic file-delivery block is gone, so there is no
    // second destination for the dispatcher.
    let unbound = inject_channel_capabilities(brain, false);
    assert_eq!(unbound, brain);
    assert!(!has_telegram_channel_capabilities(&unbound));
}

#[test]
fn test_file_delivery_directive_is_gone_from_the_block() {
    // #1260 removed the #1773 directive and the generic block that shared it.
    // Pin the removal so a later edit cannot resurrect half of it: the
    // Telegram block is renderer facts only, and neither the directive's
    // wording nor the generic marker may come back.
    let telegram = telegram_channel_capabilities();
    assert!(
        !telegram.contains("Report/research files"),
        "the #1773 file-delivery directive was removed by #1260"
    );
    assert!(
        !telegram.contains("attach the file to this channel"),
        "the #1773 delivery directive was removed by #1260"
    );
    assert!(
        !telegram.contains("files before the final text"),
        "the ORDERING reference belonged to the removed directive (#1260)"
    );
    assert!(
        !telegram.contains("--- CHANNEL FILE DELIVERY ---"),
        "the generic block marker was removed by #1260"
    );
}

#[test]
fn test_compaction_preserves_capabilities_in_system_brain() {
    // Upstream welds nothing onto the summary (#1649/#1676): system_brain
    // survives compaction untouched, which is WHY the injection needs no
    // post-compaction re-wire (the fork needed one; upstream does not).
    // Pin the property so a compaction rework cannot silently drop it.
    let mut context = AgentContext::new(uuid::Uuid::new_v4(), 100_000);
    context.system_brain = Some(format!(
        "You are OpenCrabs.\n\n{}\n\n--- Runtime Info ---\n",
        telegram_channel_capabilities()
    ));

    AgentService::apply_scoped_compaction_summary(
        &mut context,
        CompactionScope::FullWindow,
        "Summary of previous tasks.",
    );

    let brain = context.system_brain.as_deref().expect("system brain kept");
    assert!(brain.contains(TELEGRAM_CHANNEL_CAPABILITIES_MARKER));
    assert!(brain.contains("- Local file links:"));
}

#[test]
fn test_local_file_link_line_is_telegram_only_and_stated_once() {
    // #1916, reworded by #1940, by #801 and again by #820, and cut to its
    // first sentence by the owner's 2026-12-14 text edit (#1258). The preamble
    // teaches the model what a markdown link to a local file becomes. The line
    // belongs to the TELEGRAM block — a document bubble is a Telegram renderer
    // fact, and since #1260 no other channel carries a capabilities block at
    // all, so nothing else can restate it.
    //
    // The owner's edit removed the mode-dependent wording: the agent cannot
    // know whether rich is on or off, so the line states only what is always
    // true — the link is delivered as a document, and the path must be
    // absolute. The stale promises (#801's "never inlined", #1968's markdown
    // carve-out, the caption claim, the rich-plane vocabulary) must stay out.
    let telegram = telegram_channel_capabilities();
    assert_eq!(
        telegram.matches("- Local file links:").count(),
        1,
        "the file-link line must appear exactly once in the Telegram block"
    );
    assert!(
        telegram.contains("is delivered as a document"),
        "the line must state the OUTCOME, not just the syntax"
    );
    assert!(
        telegram.contains("Always use an absolute path."),
        "the line must tell the model to use an absolute path"
    );
    assert!(
        !telegram.contains("never inlined into the reply"),
        "the dead promise: #801 told the model a document can never inline, which \
         is the conclusion its own link-syntax probes could not support (#820)"
    );
    assert!(
        !telegram.contains("except a markdown (.md) document"),
        "the #1968 carve-out is DEAD (#823): markdown inlines like any other \
         document, so the model must not be taught an exception that no longer \
         exists"
    );
    assert!(
        !telegram.contains("inline_markdown_documents"),
        "the config key is gone entirely (#823); the prompt must not name a \
         switch a user cannot set"
    );
    assert!(
        !telegram.contains("the link label as its caption"),
        "the caption promise is stale — the rich plane sends no separate bubble, \
         so the note must not describe a caption the reader never sees (#1940)"
    );
    assert!(
        !telegram.contains("rich"),
        "the owner's 2026-12-14 edit dropped the word `rich` from the Telegram \
         block: the agent cannot know whether rich is on or off"
    );
    // #1260: a non-Telegram channel-bound session gets NO block, so the line
    // cannot leak to a channel whose renderer may not have a document bubble.
    let brain = "You are OpenCrabs.\n\n--- Runtime Info ---\n";
    assert_eq!(inject_channel_capabilities(brain, false), brain);
}
