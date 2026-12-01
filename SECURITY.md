# Security Policy

## Reporting a vulnerability

**Do not open a public issue for a security vulnerability.**

Report it through GitHub's private vulnerability reporting: go to the
[Security tab](https://github.com/adolfousier/opencrabs/security/advisories/new)
and open a draft advisory. That channel is private to the maintainers and
lets us work on a fix before anything is public.

If private reporting is unavailable to you, contact the maintainer listed in
`Cargo.toml` directly rather than filing publicly.

### What to include

- What the issue is, and what an attacker gains
- The version or commit you saw it on, and your platform
- Minimal steps to reproduce

**Please do not include a working exploit.** Describe the class of problem and
enough to reproduce it. If a proof of concept is genuinely needed to
demonstrate impact, say so and we will arrange it privately.

### What to expect

This is a small project, so response times are best-effort rather than
contractual. We aim to acknowledge a report within a few days, and to keep you
updated while a fix is prepared. You will be credited in the advisory unless
you would rather not be.

## Supported versions

Only the latest release receives security fixes. There are no long-term
support branches, and backports to older tags are not provided.

Updating is built in: `opencrabs evolve` fetches the latest release binary and
restarts, and runs automatically on startup and every 24h while
`[agent] auto_update = true` (the default).

## Scope

**In scope** — anything that lets an attacker do something the operator did
not intend, including:

- Leaking credentials: provider API keys, bot tokens, or anything from
  `keys.toml` reaching logs, chat messages, telemetry, or a remote endpoint
- Escaping the approval gate: executing tools or shell commands the user did
  not approve, or a plan activating without consent
- Crossing a session or channel boundary: reading or writing another session's
  context, or delivering to a chat that was never bound
- Remote input causing local execution: a channel message, tool result, or
  fetched page leading to command execution
- Path escapes in file tools, or in the drag-and-drop transfer path

**Out of scope**

- Anything requiring the operator to deliberately configure a hostile provider
  endpoint, a malicious MCP server, or a hostile `tools.toml`. Those are
  trusted inputs by design: the agent runs what you point it at.
- The model doing something you disagree with. That is a prompting or policy
  question, not a vulnerability, unless it bypasses an approval gate.
- Vulnerabilities in a provider's own API or a model's output.
- Dependency advisories that are already known and tracked (see below).

## Known and tracked

Nine advisories in the dependency tree are known, recorded with their reasoning,
and suppressed deliberately rather than by accident. **Every one is a transitive
dependency** — none is declared in our `Cargo.toml`, so the lever is always an
upstream crate, never a version bump we can make here. Each is at its upstream's
latest published release, re-checked 2026-09-04 (#1344), so a routine
`cargo update` will not shift them; only an upstream release or dropping the
dependency will.

Six of the nine trace to ONE dependency, `rwhisper` (the `local-stt` feature),
whose tree is still on reqwest 0.11 / hyper 0.14 / candle 0.8. rwhisper 0.4.1 is
the latest published release, so there is nothing to move to. If `local-stt` is
ever dropped or rwhisper updates, most of this list goes with it.

| Advisory | Kind | Path | Would clear on |
|---|---|---|---|
| `RUSTSEC-2026-0258` | h2 — low DoS, unbounded empty DATA frames | h2 0.3.27 via rwhisper → kalosm-common → reqwest 0.11 → hyper 0.14. Our direct h2 is patched (0.4.17). | rwhisper moving to a reqwest on hyper 1.x. The 0.3 line has no fixed release. We are an HTTP *client*, so the described flood needs a hostile endpoint we are already talking to. |
| `RUSTSEC-2026-0253` | lru — unsound `pop()` panic safety | via rwhisper → kalosm | upstream lru release |
| `RUSTSEC-2026-0002` | lru — unsound `IterMut` | via rwhisper → kalosm | upstream lru release |
| `RUSTSEC-2025-0134` | rustls-pemfile — unmaintained | via rwhisper → kalosm | rwhisper drop/move |
| `RUSTSEC-2025-0119` | number_prefix — unmaintained | via rwhisper → kalosm → indicatif → hf-hub | rwhisper drop/move |
| `RUSTSEC-2024-0436` | paste — unmaintained (candle/gemm) | via rwhisper → kalosm → hf-hub | upstream candle/gemm |
| `RUSTSEC-2025-0141` | bincode — unmaintained | TWO paths, both needed: syntect's `dump-load` (how we load the bundled syntax/theme dumps) and printpdf → azul-layout → hyphenation | upstream releases on both |
| `RUSTSEC-2026-0192` | ttf-parser — unmaintained | via pdf-extract → lopdf. pdf-extract 0.12.0 is the latest release. | upstream pdf-extract |
| `RUSTSEC-2026-0173` | proc-macro-error2 — unmaintained | via teloxide → aquamarine. teloxide 0.17.0 is latest. | upstream teloxide |

**Cleared — do not re-add without evidence.** `RUSTSEC-2024-0320` (yaml-rust) is
gone: syntect no longer pulls it, because we only load the bundled binary dumps,
so the YAML syntax loader was dead weight and the feature set was narrowed off
`default-fancy`. `RUSTSEC-2026-0187` (lopdf) is gone: printpdf 0.12.7 moved off
lopdf 0.39 and the ignore had been stale. `chacha20` (yanked) is gone:
`cargo update` moved it 0.10.1 → 0.10.2 — it never had an ignore, since audit
does not fail on yanked crates, so it had been passing silently.

**This list is currently UNWATCHED.** It lived in `.github/workflows/ci.yml`,
which was deleted on 2026-12-01 (the workflow had been `disabled_manually` since
v0.4.312 and had 0 successes in its last 300 runs). Nothing scans the RustSec DB
automatically until a replacement lands; restoring it is a ~40-line weekly
`audit.yml` carrying the same nine `--ignore` flags. That restore is parked as
open question **q79** in the `opencrabs-dev` register
(<https://questions.l1979.ru/all/>), recommended option: add it now. The list
above is the authority in the meantime — it is why deleting that workflow lost
no reasoning.

Before reporting a dependency advisory, please check this list and
[#1402](https://github.com/adolfousier/opencrabs/issues/1402). A report that one
of them is *reachable in a way we have not accounted for* is very welcome and is
not a duplicate.

## A note on the other SECURITY.md

`src/docs/reference/templates/SECURITY.md` is a different document with the
same name. It is a **brain file**: instructions the agent itself follows about
third-party code review, network posture, and credential handling, seeded into
`~/.opencrabs/` on install and owned by the user afterwards.

It governs how the agent behaves. This file is how you report a vulnerability
in OpenCrabs. They are not substitutes for each other.
