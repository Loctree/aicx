---
archive: vetcoders-skill-suite-feb-2026
era: pre-rebrand
captured_at: 2026-05-08
captured_by: claude
authority: RepoVerified
---

# VetCoders skill suite — pre-rebrand archive (Feb–Mar 2026)

This directory captures the **original `vetcoders-*` skill suite** as it
existed in `aicx` repo before the framework rename to `vibecrafted` and
the skill prefix shift `vetcoders-*` → `vc-*`. Folder mtimes range
2026-02-27 → 2026-03-08.

It was discovered 2026-05-08 sitting untracked under `aicx/skills/`,
ignored by the `/skills` rule in `.gitignore`.

## Why archive (not delete)

The skill suite is **doctrine-grade history**. Today's `vc-*` skills
inherit names, mental models, and trigger phrases from these earlier
forms. Reading them side-by-side shows precisely how the framework
sharpened:

- `vetcoders-init` → `vc-init` — neutral "give context" → post-vibe-coding triage doctrine
- `vetcoders-spawn` → `vc-agents` — osascript Terminal hack → proper agent fleet abstraction
- `vetcoders-subagents` → `vc-delegate` — how-to script → decision doctrine
- `vetcoders-ship` → `vc-release` — pipeline orchestrator → publish-readiness gate (security/DNS/SEO/verification)
- `vetcoders-marbles` → `vc-marbles` — "noise scheduler" metaphor → "truth-convergence executor" operational
- `vetcoders-implement` → `vc-implement` — delegation tool → end-to-end delivery owner

Plus 9 brand-new skills appeared between Mar and May 2026:
`vc-ownership`, `vc-partner`, `vc-research`, `vc-review`, `vc-scaffold`,
`vc-prune`, `vc-intents`, `vc-polarize` (added 2026-05-08, day of this
archive), and the `vc-justdo` legacy alias.

5 utility skills (`ai-contexters`, `bravesearch`, `loctree`, `pdf`,
`docs`) were lifted out of the bundle during the rebrand and live now
either as standalone user-skills (`~/.claude/skills/<name>/`) or were
absorbed into the MCP layer (brave-search MCP, loctree-mcp).

## Provenance

Source: `aicx` repository.
The original suite contained 16 top-level directories
and `README.md` (6.8 KB suite description).

The current skill sources live
in the development repository with the `vc-*` naming. This archive
is **not** the install path — operators install skills via vibecrafted
and the Claude Code surface
(`~/.claude/skills/`).

## Authority

`RepoVerified` — directory structure preserved during archival.

## Redaction note (2026-05-08)

`bravesearch/brave_search.py` historically hardcoded a real Brave Search
API key. The archive review led to the following changes:

1. Replaced in source with `os.environ.get("BRAVE_API_KEY", ...)` — the
   env-var pattern matching every other API surface in the suite.
2. **Rotated** at the Brave Search dashboard. The
   leaked token is no longer accepted upstream.


If a future archive pass surfaces a similarly leaked value, the same
rule applies: redact in source first, push history must NEVER carry
secrets. `tools/githooks/pre-push` does not currently scan archive
content for secret patterns; widening that gate is a follow-up.

## Out of scope

- This archive is **frozen**. Do not edit `vetcoders-*` files here.
  The current skill set is maintained in the development repository.
- This archive is **not** a fallback skill source. If a tool tries to
  load skills from here, that's a wiring bug — fix the wiring.

`𝚅𝚒𝚋𝚎𝚌𝚛𝚊𝚏𝚝𝚎𝚍.` with AI Agents by VetCoders (c)2024-2026 LibraxisAI
