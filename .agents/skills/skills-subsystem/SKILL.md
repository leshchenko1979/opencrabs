---
name: skills-subsystem
description: Conventions for changing how OpenCrabs discovers, gates, trusts and publishes skills. Load before editing the skill loader, the glob gate, the trust store, the Telegram command catalog, or any SKILL.md frontmatter key. Establishes the two upstream specs a design must be checked against — agentskills.io and the Claude Code skill reference — and the rule that a new key must copy an existing spelling rather than invent one.
globs:
  - "**/src/brain/skills.rs"
  - "**/src/brain/skill_trust.rs"
  - "**/src/brain/tools/skill_gate.rs"
  - "**/src/brain/tools/seen_skills.rs"
  - "**/src/channels/telegram/agent.rs"
  - "**/src/channels/telegram/menu_refresh.rs"
  - "**/src/channels/commands.rs"
  - "**/.agents/skills/**"
  - "**/src/docs/reference/templates/skills/**"
  - "**/src/tests/*skill*test.rs"
---

# Skills subsystem — design law

Work on the skill loader, the glob gate, the trust store, the Telegram catalog or
`SKILL.md` frontmatter touches a subsystem with **two external authorities and one
internal one**. Check every design against them before writing code, not after a
reviewer asks.

## The three authorities, in order

1. **agentskills.io** — the cross-client `SKILL.md` specification. It defines the
   required and optional key set. Fetch `https://agentskills.io/llms.txt` for the
   current field list rather than recalling it.
2. **Claude Code's skill reference** — the other implementation that reads the same
   files. It accepts the spec keys and adds its own extensions.
3. **OpenCrabs' own extensions** — legal, but never to be presented as spec.

## The key rule

**When OpenCrabs needs a concept that already exists in one of the two upstreams,
use THAT spelling. Do not invent a synonym.**

Measured cost of ignoring this: issue #1332 implemented `menu: true`, then renamed
it to Claude Code's `user-invocable` after the fact — a full implement-then-rename
cycle caused entirely by not checking the upstream first. `user-invocable` and its
semantic — "the model can still invoke it, the user is not offered it" — were
already specified upstream.

Where a concept exists upstream under a different name than ours (`globs` is ours;
Claude Code calls it `paths`), state the divergence in the doc and say which
spelling a NEW key should follow. Extensions to date: `globs`, `review_gate`,
`user-invocable`.

## Known upstream divergences — do not "fix" these without an owner decision

| key | agentskills.io | Claude Code | OpenCrabs |
|---|---|---|---|
| `name` · `description` | required | required | required |
| `license` · `compatibility` | optional | accepted | accepted |
| `metadata` · `allowed-tools` | optional | supported | supported |
| `paths` / `globs` | absent | `paths` | **`globs`** |
| `user-invocable` | absent | present | **present, same spelling** |
| `review_gate` | absent | absent | OpenCrabs-only |

A skill carrying any OpenCrabs extension is **not** portable to `claude.ai` uploads
or `package_skill.py`, which hard-error on unknown keys. That is a known, accepted
trade — say so plainly rather than implying spec conformance.

## The tiers and their precedence

Weakest to strongest — a later tier REPLACES an earlier one with the same name;
the loader never keeps two copies:

1. built-in (`include_str!` table in `src/brain/skills.rs`)
2. shared `~/.agents/skills/` — one directory, every profile, every client
3. repo `<cwd>/.agents/skills/` — the repo tier, cwd-scoped
4. project `<profile>/projects/*/skills/`
5. user `<profile home>/skills/`

Two mechanics follow from this, and both have produced defects:

- **A repo-tier skill is withheld before it is trusted.** `filter_by_trust` drops
  `SkillSource::Repo` unless the profile's `skills-trust.json` holds an `Allow` for
  `(canonical repo root, dir_name)` whose digest matches the `SKILL.md` bytes. So a
  repo-tier skill's `globs` never reach the gate until it is granted.
- **The gate BLOCKS, it does not load.** `skill_gate` returns a refusal naming the
  skill and its globs; the agent must read the body and retry. It does nothing on
  headless surfaces (`run`, cron, sub-agents) — those fail open by design (#405).

## Before you change the loader

- Find every caller of the function you are touching: several loaders exist
  (`load_all_skills` — no repo tier; `load_trusted_skills_for_cwd` — repo tier,
  trust-filtered) and using the wrong one silently disables a feature rather than
  failing. Two shipped defects came from exactly this (#1316, #1318).
- A new frontmatter key needs: the field on `Skill`, the parse arm, the ctor wiring,
  and a test asserting polarity in **both** directions plus the underscore spelling
  (`user_invocable` is accepted alongside `user-invocable`).
- `oc-skill validate` is the mechanical conformance check; run it on any skill you
  add. Rule 6 warns on extension keys — an expected warning, not a defect.
