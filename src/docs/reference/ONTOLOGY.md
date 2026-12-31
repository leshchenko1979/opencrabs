# OpenCrabs Ontology — Shared Vocabulary (SSOT)

> **Owns:** the project's shared/core vocabulary — one concept = one name, defined once, used everywhere.
> **Status:** AS IS (describes terms as the codebase uses them today)
> **Audience:** every contributor — human or LLM agent — writing code, docs, issues, or PRs in this repo.

**Law of this file:** a concept gets ONE name. If you need to name a new concept, propose it here first. If an existing term fits, use it — never invent a synonym. **This file is the single vocabulary SSOT for every slice, brain and plan-mode included** — a slice does not keep a private glossary. What a slice keeps is its **executable specification**: a JSON schema, a template, a code module doc. The test is whether a reader could act on the text without this file: prose that only names and defines belongs here, prose that specifies a machine-readable contract stays with its artifact. Definitions describe what the code DOES (AS IS) — behavior changes go through issues, not redefinitions.

**Why an ontology matters here:** the primary readers of this repo's docs and prompts are LLM agents. Unanchored vocabulary produces invented synonyms, misrouted tool calls, and conflated concepts (the codebase already carries `tool_name_heal.rs` and `phantom.rs` to absorb exactly this failure class). One grounded name per concept is cheaper than healing.

## How to read this file

| Mark | Meaning |
|---|---|
| *(term)* | the canonical name — use exactly this |
| **Not:** X, Y | known synonyms/wrong names — do not use them |
| → | deeper definition lives in the linked slice; that slice is canonical for that domain |

**A `**Not:**` entry bans a CONCEPT NAME, not a character string.** Code identifiers, module and file names, and CLI strings legitimately carry these words and are NOT vocabulary violations — `plan_files.rs` and the `🦀 Memory Files` listing are the names the code ships, and this file describes the code AS IS. A `**Not:**` entry tells you what to call the *concept* when you write prose, docs, issues, or prompts; it never says an identifier must be renamed.

## Core concepts

### Runtime & identity

**OpenCrabs** — the binary and project: an AI orchestration agent with tools, channels, memory, and skills.

**Profile** — an isolated instance configuration rooted at `~/.opencrabs/profiles/<name>/` (own config, keys, brain files, sessions). The default install runs at `~/.opencrabs/` with no profile subdirectory. **Not:** "instance", "workspace".

**Session** — one conversation with its own context window, history, and tool loop, identified by a UUID (`session_id`). Sessions belong to a profile. **Not:** "chat" (a chat is a channel-side conversation; one chat can drive a session, sessions can exist without a chat).

**Channel** — a messaging surface connected to OpenCrabs (Telegram, Discord, Slack, WhatsApp, Trello). The harness routes inbound channel messages into sessions and outbound replies back. **Not:** "surface", "connection".

**A2A** — Agent-to-Agent protocol: JSON-RPC 2.0 peer communication between OpenCrabs and remote agents (agent card discovery, task send/get/cancel). See `src/a2a/`.

**Cron job** — a scheduled task in the `cron_jobs` table, polled by the scheduler and executed in the user's active session. Defined by prompt + schedule; delivery goes through a configured channel. See `src/cron/`. **Not:** "timer", "task" (a task is a plan checklist row).

### Channels & delivery

**Delivery mode** — how a `session_notify` reaches its target. `turn-end` (the default) queues the message for the target's next tool-loop boundary: against an IDLE target that is immediate delivery, against a BUSY one it queues instead of being dropped. `quiet` defers until the target has been idle for `quiet_for_secs` (any turn activity restarts the clock; `max_delay_secs` forces delivery into a busy turn). The retired `now` mode refused a mid-turn target instead of queueing and is now rejected (#373). **Not:** "interrupt" — that legacy argument is accepted but selects no behaviour.

**Target URL** — the `oc://` scheme a tool takes to name where a message goes (#148, #1303). One resolver, `src/channels/target_resolver.rs`, parses and constructs every `oc://` string and is the ONLY place allowed to: consumers hand the raw string over and get a resolved target or an error naming the candidates — the opaqueness wall (D11, `src/tests/oc_opaqueness_wall_test.rs`), so no other module splits or re-parses one. Accepted authorities: `oc://session/<uuid|8-char-prefix>`, `oc://profile/<name>` (that profile's A2A endpoint, #1301), `oc://profile/<name>/session/<uuid>` (a session on that profile), `oc://telegram/<chat_id>[/<thread>]` (thread=1 is the General topic; thread=0 is a parse error, never coerced), `oc://discord/<channel_id>`, `oc://slack/<channel_id>`, `oc://whatsapp/<phone|jid>`, plus the bare token `here` (the ambient origin conversation's channel; a headless surface has no origin and refuses it). The legacy `telegram:<chat>[:<thread>]` and `session:<uuid>` forms stay accepted and distinct (no `://`), so existing cron rows keep working. The grammar text agents are actually served is the `TARGET_URL_GRAMMAR` const in that module — the module doc is the prose home, and the const is the single copy each target-taking tool's description quotes, because a tool description is the only instruction surface that ships in every request (a skill body loads only on `/slash`). **Not:** "delivery target" or "target_session" as names for the URL form (those name the argument a tool accepts, not the scheme), "URI" (the scheme is internal and never a web address).

**Cron delivery envelope** — the block prepended to a cron turn's prompt stating what happens to the turn's output (#819). It has three arms, selected by `deliver_to` and `CronJob::delivers_result()`: **targetless** (nothing is posted, no send permission), **auto** (the harness posts the final text — the turn must not send), and **silent** (`deliver_mode = silent`: the harness posts nothing, the turn HAS send permission to its `deliver_to` targets and must use it, and its final text is discarded, #1042). The silent arm is the mirror of the auto arm and is unreachable from a non-silent job and vice versa. Single home `src/cron/delivery_envelope.rs`, wrapped in at the one call site in `scheduler::execute_job`. **Not:** the job's own prompt (the envelope is added information, never a rewrite), "system prompt" (the envelope is per-job and rides the turn message, so the compactor keeps it).

**Local image attachment** — an image on the local filesystem that a reply references and OpenCrabs delivers as native channel media, instead of leaving the reference in the message body as dead text. Two reference forms resolve to it: the **marker form** `<<IMG:/abs/path.png>>` and the **markdown form** `![alt](path)` (absolute, `~/…`, or relative to the session working directory). A remote `http(s)://` or `data:` target is fetched and delivered by the same path but is not a local file. Extraction is single-homed in `src/utils/image.rs` (`extract_local_images`; `strip_image_references` is the strip-only variant for surfaces that never send media; remote targets are resolved by `src/utils/image_fetch.rs`). **Not:** "image marker" as a name for the markdown form (a marker is the `<<IMG:…>>` form only), "attachment" alone (that names the channel-side artifact, not the reference).

### Brain & directives

**Directive** — any information that shapes agent behavior: rules, tool definitions, skills, commands, config, project knowledge. → `## Request anatomy` (which channel carries which directive).

**Brain file** — a markdown file in the profile home that shapes agent behavior; each declares what it owns in an `Owns:` header. Two load classes and no others: **always-loaded** (in the system channel on every turn — the preamble, `USER.md`, `SOUL.md`, `AGENTS.md`) and **on-demand** (read only when a turn asks for it, via `load_brain_file` — `TOOLS.md`, `CODE.md`, `SECURITY.md`, `MEMORY.md`, `BOOT.md`, `HEARTBEAT.md`, and any user-created file). The class is carried by the code's own constants (`CORE_BRAIN_FILES`, `ALWAYS_LOADED_FILES`, `CONTEXTUAL_BRAIN_FILES` in `prompt_builder.rs`), which are the list; no prose copy of the list is maintained. **Not:** "memory file" as a name for a brain file — memory is one brain file among several, and the `memory/` daily logs are a separate thing; "core file" / "contextual file" as names for the classes — those were the old vocabulary and `core` now names nothing.

**Skill** — a reusable multi-step workflow defined in `SKILL.md` with YAML frontmatter; every skill is a file on disk in one of four tiers (`~/.agents/skills/`, a project overlay, a repo's `.agents/skills/`, `<profile home>/skills/<name>/`) — the binary embeds none (#1336). **Not:** "command" (a command is a slash mapping, below).

**Command** — a user-defined `/<name>` slash command in `commands.toml`, mapping to a prompt or system action. **Not:** "skill".

**Retained document** — a `.md` file a session read WHOLE, outside the three classes that are not documents: a skill body (own class, above), a brain file (the prompt builder's job), and a file the session WROTE (a plan, a report, an evidence file). Tracked per session at the read site (`read_state::mark_document_read`, canonicalised, capped) and carried across compaction in three steps: listed as a `Document` row in the context inventory the summariser reads, named back by the summariser in the manifest's `retained_documents` section, and — only if the session really did read that path in this process — re-injected by absolute path as `## Retained documents` from the retained-set leftover, floored at 10% of the context window. The point is project law that lives in a repo (`CLAUDE.md`, `AGENTS.md`, a project's own `docs/*.md`): it is read, obeyed, and would otherwise be forgotten at the next compaction, because the retention machinery knew only `skills/<slug>/`. **Not:** "skill" (a skill is registered by slug and re-injected whole; a document is registered by path and shares the leftover budget), "context manifest" (the manifest is the summariser's ANSWER — the section that names which skills and documents to carry — while a retained document is one of the things it names), "brain file" (brain files are rebuilt from disk by the prompt builder on every turn, so they never needed retaining).

**Dynamic tool** — a runtime tool definition in `tools.toml` adding a callable tool without recompiling. Distinct from an extended tool, which is compiled into the binary and lazily surfaced via `tool_search`.

### Tools & the loop

**Tool** — a callable function the model invokes through the structured tool-call API. **Not:** "function", "action".

**Core tool** — schema sent to the LLM on every request. **Extended tool** — schema surfaced only after `tool_search` activates it. → `## Request anatomy` (the `tools` channel), and the registry itself for the list.

**Tool call** — one structured invocation of a tool (emitted between turns; results arrive as tool results). A tool call that is *described* in prose but never emitted is a phantom tool call — the codebase's phantom-heal machinery exists because of it. **Not:** "command run".

**Tool result** — the output returned to the model after a tool call. The only evidence a tool executed.

**Serialised read-modify-write** — a mutation that holds a per-target lock across the WHOLE read-then-write, not the write alone. The lock is taken BEFORE the read: taken after, two writers share one baseline, the later save replaces the target outright, and both callers still receive success — so the loss is silent (a *lost update*). Two mechanisms, one per store kind: `src/brain/tools/path_lock.rs` for path-addressed files (`edit`, `write`, `hashline`, `session_context`), and the `state` slot in `src/utils/plan_files.rs` for the plan sidecar (`mutate_plan`, "the single serialised read-modify-write for a session's plan", #506). Both are ADVISORY — a contended writer waits briefly, then proceeds and REPORTS the overlap rather than failing, so the notice is part of the contract, not decoration. **Not:** "atomic write" (that names the temp-file-plus-rename publish that `ContextStore::save` and `plan_files::save_plan` use — it prevents TORN writes and says nothing about lost updates), "file lock" alone (it names the mechanism, not the scope of the hold).

### Context & compaction

**Compaction marker** — a `user` row in `messages` whose content BEGINS with `[CONTEXT COMPACTION` — the durable record that a compaction happened. Anchored at the row start, never `contains`, so an assistant row quoting the banner (or a lane reading it out of a log) is not a marker (#175). Classified in `src/brain/agent/compaction_boundary.rs`. **Not:** "compaction row" as a synonym (a row is a marker only if it classifies as one).

**Marker kind** (`MarkerKind`) — the three shapes a marker row can take: `Restart` (history before it was summarised away), `DeltaSegment` (a frozen segment appended to the window its restart opened), `Suspended` (the loop guard / non-reducing brake declined to compact, so nothing was summarised). One classifier answers for every reader — the SQL loader, the in-memory trim and the LLM-row cleaner — because two implementations of one rule drift (#987).

**Compaction boundary** — the row a reload window starts at: the NEWEST `Restart` marker, in `rowid` (insertion) order — never `sequence`, which is not authoritative because a delete once let a later insert reuse an earlier number (#730). A `DeltaSegment` or `Suspended` row is a marker but NOT a boundary: a segment extends the window its restart opened, and a suspended row summarised nothing, so anchoring there would drop live history. **Not:** "last marker" (the newest marker and the boundary are different rows).

**Compaction window** (`CompactionWindow`) — the reload payload of `MessageRepository::load_compaction_window`: `messages` (boundary through tip), `total_rows`, and `boundary: Option<BoundaryMeta>` naming the boundary row's id, rowid and kind. It carries its own provenance so the skipped-row count is reported once, at load, instead of being re-derived by each reader (#987).

### Memory

**Index search** (`index_search`, formerly `memory_search` — the old name still resolves for one release, #1214) — retrieval over past daily logs (`history` scope), brain files (`rules` scope), indexed external paths (`files` scope), or all three (`all`). See `src/brain/tools/index_search.rs`. Named for the mechanism, not a corpus: it searches code and docs as well as memory. **Not:** "recall" as a synonym for the tool (recall is the ranking subsystem inside it).

**Daily log** — the per-day log at `memory/YYYY-MM-DD.md` that records what happened in past sessions. Distinct from brain files (rules/policy).

### Plan mode

**Plan** — a session's structured plan: design prose plus an executable checklist, stored as JSON sidecar (`.opencrabs_plan_<session-id>.json`) mirrored to a session `.md`. Managed by the `plan` tool. **Not:** "task list" alone (a plan holds the design and its execution track), "roadmap".

**Session plan / checklist** — the two representations of a plan: the design `.md` (Editing status, user-reviewable) and the executable `tasks[]` (Active status). **Not:** "todo list". ("Plan file" is the on-disk artifact's own name — the module is `src/utils/plan_files.rs` — not a name for the concept.)

**Design track / checklist track** — how a plan starts: design goes to Editing and waits for user Approve; a checklist with inline tasks goes Active immediately. → plan-mode slice (`plans/plan-mode/README.md`).

**ADR** — Architecture Decision Record: a numbered doc capturing one decision cluster with phases and done criteria (used by the plan-mode slices). → `plans/plan-mode/README.md`.

### Goals & the judge

**Goal** — a session's declared objective that the agent works toward across turns, stored in the `goal_state` table keyed by `session_id` and bounded by a turn budget. Set by the `/goal` command or the `goal_manage` tool. **Not:** "task" (a task is a plan checklist row), "intent", "mission".

**Criterion** — one declared, checkable condition a goal is judged against; a goal carries a list of them, identified `c1`, `c2`, … . Supplied at `set` time or derived once from the goal text. **Not:** "acceptance criteria" (that is the plan-task field).

**Criterion status** — how one criterion fared against the evidence: `MET`, `UNMET`, or `NO_EVIDENCE`. `NO_EVIDENCE` is what any absent, blank, or garbled status degrades to — the one status that cannot verify a goal.

**Goal verdict** — the aggregate outcome of a judge call, computed deterministically in Rust from the per-criterion statuses: `VERIFIED` (every criterion `MET`), `REJECTED` (any `UNMET`), `UNCERTAIN` (otherwise, including a goal that declares no criteria). Only `VERIFIED` ends a goal. **Not:** `DONE` / `CONTINUE` as verdict names — those name loop decisions (`GoalDecision`), not verdicts; a legacy `DONE` row reads as `VERIFIED`.

**Evidence pack** — the mechanical facts the runtime supplies to the judge: running background tasks, unresolved plan tasks, and the turn budget used/max. **Not:** "context" (the judge is given no session history, tool results, or plan text).

**Mechanical gate** — the pre-judge short-circuit: while a background task is still running or a plan task is unresolved, the goal loop acts **without** consulting the model. The two cases then diverge (#567): an unresolved **plan task** is work the agent can advance, so the loop re-prompts and bills the turn; a **running background task** is work it is *waiting on*, so the loop defers — the turn ends, the budget is untouched, and an await record arms the completion wake. Both are machine-readable signs the agent's own prose cannot make untrue.

**Uncertain streak** — consecutive `UNCERTAIN` verdicts on a goal. At `MAX_CONSECUTIVE_UNCERTAIN` (3) the goal parks as `paused`, naming the exhausted evidence budget; a `VERIFIED` or `REJECTED` verdict resets the streak.

### Session recovery

**Await record** — the three `session_bindings` columns (`await_kind`, `await_ref`, `await_at`) recording that a session ended its turn waiting on an EXTERNAL completion: a CI run, a peer lane, an owner reply. `await_at IS NULL` means not awaiting, so pre-feature rows keep their classification. Read by an OR-path beside the boot classifier's freshness gate (`WAKE_RECENT_SECS`), so a stale binding carrying a wait is still classified. **Not:** "parked" (that is the route sense — a report waiting for a channel route, `src/brain/agent/service/restart_recovery.rs`), "blocked", "pending".

**Awaiting** — the boot-classifier outcome for a session carrying an await record. It is resumed through the same `resume_session` continuation an `interrupted` turn uses — no second wake mechanism. Distinct from the freshness gate, which is unchanged: this adds an eighth signal, it does not widen the window. **Not:** `interrupted` (a turn killed in flight), `unclassified` (no evidence either way).

### Fleet & process terms

These live with the ops skill outside this repo (`SKILL.md` §Glossary: carrier, fan-out, lane, roster, CI gate, ORDER gates, single-flight, GREEN / RED, S2 / S3). They are listed here by NAME ONLY so repo readers know the terms exist and where they are defined — this file does not copy them (single-writer law).

## Request anatomy

The request the model receives is not one document. It is four **channels**, assembled independently and cached independently — a fact the vocabulary needs, because most confusion in this repo comes from calling all four "the prompt".

| Channel | What it carries | Code anchor | Cache regime |
|---|---|---|---|
| **system** | the assembled brain: preamble, brain files, project directives, skills index, Runtime Info | `LLMRequest::system_full()` (`provider/types.rs:170`) | `explicit-breakpoint` on Anthropic (`anthropic.rs`, `cache_control` on the block); `automatic-prefix` on OI-compatible routes |
| **tools** | every tool schema, in registry order | tool catalog (`catalog.rs`) | same regime as `system`, and ordered **before** it — a tool-set change invalidates the system block too |
| **messages** | the dialogue plus every harness injection | `Message` vec on the request | **no breakpoint of ours** — the Anthropic adapter marks only the system block and the last tool, yet the history IS cached: measured 2026-12-12, 685 of 715 turns on a long session report a cache read, and ~39,400 of ~39,700 steady-state input tokens come back cached. The gateway routes these models through providers doing **automatic-prefix** caching, which needs no marker. Do not read the adapter alone and conclude the history is unprotected. |
| **request metadata** | `working_directory`, `session_id`, `max_tokens` | `LLMRequest` fields (`provider/types.rs`) | `none` — not part of the cached prefix, forwarded as request fields |

**Pinned section** — the bytes of the system channel that must not move for the life of a session, because moving them re-bills everything after them. **Volatile section** — the bytes that legitimately change. "Static" is **not** a usable term here: it has meant all three of a token count that includes tools, a byte range that excludes them, and an ordering property, and no reader could tell which. Say **pinned** or **volatile**.

**The volatile set is CLOSED, and it is these eight.** Each entry names what moves it and why it cannot move to the message tail; a ninth append is a defect, not a judgement call. The guard is `tests/prompt_system_channel_stability_test.rs`, which asserts byte equality across identical assemblies.

Four are written by the builder (`prompt_builder.rs` / `builder.rs::render`):

| Volatile append | Moves when | Why it stays |
|---|---|---|
| project directive index | a directive file in the working directory is added, edited or removed | the trigger is a FILE EDIT, never a turn — and the value IS the file set |
| commands / skills index | a skill or command is added | same: a file edit, not a turn |
| Runtime Info | the UTC date rolls; Model/Provider patched per session | sits LAST among the builder's sections, so a rollover re-bills the tail only |
| lazy-tools append | `set_headless` flips the flag | set once at startup, before the first turn, and the render cache is cleared on the flip |

Four are appended after the builder returns, and all four are STABLE WITHIN A SESSION — they change when the session's own state changes, not when a turn runs:

| Volatile append | Moves when | Why it stays |
|---|---|---|
| MiMo tool-call hint (`tool_loop.rs`, `MIMO_TOOL_CALL_HINT`) | the session's model is a MiMo route | model-dependent, and a model swap rebuilds the brain anyway; it exists because that route narrates tool calls instead of emitting them |
| active skill bodies (`tool_loop.rs`, `active_skill_injection`) | a skill is activated or deactivated in the session | re-injection is what keeps a skill alive across compaction (#219); it is the same bytes every turn in between |
| retained documents (`tool_loop.rs`, `retained_docs::render`) | a compaction keeps or drops a document | the set only changes AT a compaction, which re-bills everything anyway |
| pressure warning (`compaction.rs`, `maybe_emit_pressure_warning`) | context crosses into the 55–64% band | throttled to once per band ENTRY, so it fires a handful of times per session at most. It is scaffolding, so it is the next candidate to move to the message tail — `ONTOLOGY.md` §Harness note lists the five kinds that already share one mechanism |

Everything else that changes per turn rides the **messages** channel instead: the time marker, the working directory marker, the recently-accessed path note, recall hits, the plan reminder, and the nudge. The cwd left the system channel in step 5 and the recent-paths note in step 6, both for the same reason — each moves on an ordinary action (`/cd`, a file read), so keeping it in the prefix bought a cache break per action for a value the model reads far more often than it changes.

**Cache regime** — how a provider decides what to reuse, which is per-route and never a property of our code alone. Three values, and a claim that omits the regime is not a claim:

| Regime | Mechanism | Consequence of a mid-prefix edit |
|---|---|---|
| `explicit-breakpoint` | cache written only at a `cache_control` marker | a byte before the marker invalidates the whole block — no partial hit |
| `automatic-prefix` | provider hashes the prefix server-side at block granularity (~128 tokens) | degrades to a tail re-bill |
| `none` | nothing is cached | full re-bill every turn |

**The six senses of "cache"** this file now separates, because one sentence used to carry all of them: the **provider prompt cache** (regime above); the **render cache** `BrainCache` (`builder.rs:91`), which keys a rendered brain string on `(brain_files_mtime, cwd, dir_mtime)` and returns it byte-identically when nothing changed; the **token budget** (`request_budget.rs`), which is not a cache at all; the **message cache** implied by a `cached_tokens` figure; the **embedding index** (`index_search`'s store); and the **skill/document retention** set carried across compaction. Only the first two are caches in the sense of reusing bytes.

**Harness note** — text the harness authors and injects as a **user-role** row so the model sees it but the transcript does not show it as the user speaking: the time marker, recall hits, the plan reminder, the nudge, and the compaction marker. Five names, one mechanism. It is `QueuedUserMessage::system(context, display)` (`provider/types.rs:570`): `context` is what the model reads, `display` is what the transcript keeps. **Not:** "system message" — a mid-history `Role::System` row is silently dropped by the Gemini arm (`gemini.rs`), which is why the injection must be user-role.

**Scaffolding** — the harness note *as the tool loop injects it mid-turn*, named by the reason the loop spoke: `TimeMarker`, `Continuation` (compaction continuation, plan hold, goal continuation, truncation recovery), `Nudge` (the model narrated instead of executing, repeated itself, or returned output the loop rejected), `Notice` (provider rotation, sticky fallback, a mid-turn rule observation). `Scaffolding` (`service/scaffolding.rs`) carries the kind and `AgentContext::add_scaffolding` adds one; `into_message` emits a `debug` line on the `scaffolding` target with the kind and the byte count, which is what makes the set countable and budgetable from a log. **Not:** "system message", "injection" as a synonym (an injection is any harness-authored row, scaffolding is the loop's own). A kind is a REASON, not a wording — a new wording of an existing reason belongs in the existing variant.

**The three budget thresholds**, all percentages of the active context window (`request_budget.rs:150/154/164`): **65** (`COMPACTION_TARGET_PCT`) is where Tier-1 compaction aims; **80** (`BACKPRESSURE_CEILING_PCT`) is what a turn waits for an in-flight summariser at, and what failure-only truncation actually cuts back to; **85** (`PRE_TRUNCATE_PCT`) is carried for forensics and **gates nothing**. An earlier design called the last one a "90% hard cut"; it is neither 90 nor a cut.

## Maintenance

- **Adding a term:** PR-only. Define AS IS, add NOT-references for any synonym you found in the wild, and give it a **code anchor** — a term with no anchor is a rumour. Terms about the request carry a **cache regime** column value as well.
- **Changing a definition:** the definition must match what the code does. If code and ontology disagree, file an issue — do not redefine the term to match intent.
- **Drift check:** when a slice renames or retires a term, the same PR updates the entry here. This file is the SSOT, so a slice cannot drift from it silently — the slice's prose either cites this file or it is wrong.
- **What does NOT belong here:** a machine-readable contract (a plan-mode JSON schema, a template, a code module's doc comment). A slice's **vocabulary** lives here; its **executable specification** stays with its artifact.
