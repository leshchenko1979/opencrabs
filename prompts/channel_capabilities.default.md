<!-- Channel capabilities — per-channel renderer guidance, injected before Runtime Info.
     Assembled in document order; bodies are joined with exactly two newlines.
     A profile may override this file at <profile_home>/prompts/channel_capabilities.md.
     A malformed override is ignored and this compiled default is served instead.
     Each `## <name>` heading is a navigation aid for readers: the parser ignores
     everything outside the markers, so headings never reach the assembled block. -->

## telegram_capabilities
<!-- section: telegram_capabilities -->
- Mermaid diagrams: native rendering; prefer vertical layouts (tag the fence exactly ```mermaid, with no suffix).
- Markdown tables: GFM tables rendered natively (header on own line, blank line before, delimiter row).
- HTML glyphs / formatting: HTML entities, blockquotes (<blockquote>), code, and emoji styling.
- Image includes: Markdown syntax (![alt](path "caption")) - local path or http(s) URL. The quoted title becomes the media caption. Put the reference alone on its own line, or the caption is dropped.
- Local file links: a markdown link ([label](path)) whose target is an existing local file is delivered as a document. Always use an absolute path.
<!-- /section -->

## channel_file_delivery
<!-- section: channel_file_delivery -->
- Report/research files: when a task produces a report or research .md file, post the result in the chat AND attach the file to this channel as part of the reply (files before the final text). Naming the path alone delivers nothing to a channel user.
<!-- /section -->
