# `aicx_session` — resolution and lossless pagination

`aicx_session` opens one session by id (or unique prefix) and returns its
metadata plus a **paged** conversation extract. This document is the contract
for how a reference is resolved and how the extract is paged.

The tool is annotated `read_only_hint = true`, `destructive_hint = false`,
`idempotent_hint = true`, `open_world_hint = false` (title
`AICX: open session`).

## Resolution

A reference is resolved by the session catalog across **every root of every
agent in scope** (all ten agents when `agent` is omitted; both Codex stores
`sessions/` and `archived_sessions/`; both omp/pi and both agy stores). No
root wins by being visited first.

Resolution runs in two phases:

1. **Physical phase.** Each catalog answers from source coordinates only and
   opens just the headers of files whose coordinates match:
   - exact physical source id — filename UUID, Claude subagent stem
     `agent-<id>`, Grok/Copilot/Junie session directory, Kimi
     `<uuid>` / `<uuid>:<lane>`;
   - exact filename alias of a physically identified source —
     `rollout-<ts>-<uuid>`, `<ts>_<uuid>`, `session-<id>`, `<uuid>.jsonl`,
     Gemini `session-*` stems. This tier yields to the full probe when a
     source without a physical id carries the same filename alias.
   Copilot `workspace.yaml` sidecars are not opened during this walk; their
   bundle fingerprint is completed only for the probed candidate.
2. **Full phase.** Only when the physical phase found nothing visible, every
   catalog runs the bounded header probe with the full precedence table:
   exact source id → exact logical id → exact header alias → exact filename
   alias → UUID suffix (≥ 8 chars) → unique prefix.

Every hit and every ambiguity candidate is checked by the privacy gate on its
own single-file metadata **before** it is counted. A hidden candidate is
indistinguishable from an absent one: one visible plus one hidden resolves to
the visible one, and a fully hidden session returns exactly the same
`session_not_found` error as a missing id.

Outcomes:

| Visible matches | Result |
|---|---|
| 0 | `session_not_found` |
| 1 | resolved |
| ≥ 2 | `session_ambiguous` with `{agent, session_id, path}` candidates |

Any non-canonical match carries `substitution` (for example
`substituted: <query> → <source_id>`), including a logical id that differs
from the physical source id. `catalog_candidates`, `catalog_files_opened` and
`catalog_body_reads` are summed over both phases and all roots; an exact
physical id such as `agent-<id>` opens at most one header across all agents
and reads no bodies.

Session metadata comes from the agent's single-file scanner run on **the same
file** whose transcript is returned, and `session.session_id` is always the
resolved catalog identity (a Claude subagent stays `agent-<id>`). If that
scanner cannot read the file, catalog identity is returned with a
`metadata_unavailable` warning — never another file's metadata.

## Parameters

| Parameter | Type | Default | Meaning |
|---|---|---|---|
| `session` | string | — | Session id or unique prefix. |
| `agent` | string | all agents | Restrict resolution to one agent. |
| `conversation` | bool | `true` | Include the conversation extract. |
| `user_only` | bool | `false` | Keep only user turns. |
| `offset` | integer | `0` | Window start, in Unicode scalar values (chars). |
| `max_chars` | integer | `20000` | Page size in chars. `0` is rejected. |
| `full` | bool | `false` | Conscious full-conversation fetch. |
| `prefix_digest` | string | — | Required when `offset > 0`: the digest from the previous page. |

These combinations fail closed with `invalid_params`:

| Condition | `error` |
|---|---|
| `conversation = false` with any paging parameter | `conflicting_page_params` |
| `full = true` with `offset > 0`, `max_chars` or `prefix_digest` | `conflicting_page_params` |
| `prefix_digest` with `offset = 0` | `conflicting_page_params` |
| `max_chars = 0` | `invalid_max_chars` |
| `prefix_digest` that is not 32 lowercase hex chars | `invalid_prefix_digest` |
| `offset > 0` without `prefix_digest` | `prefix_digest_required` |
| `offset > total_chars` | `offset_out_of_range` (with `total_chars`) |

`offset == total_chars` is valid and returns an empty final page with
`has_more: false`.

## Constants

- `DEFAULT_SESSION_PAGE_CHARS = 20_000` — a conservative **starting design
  target** (roughly 5k–10k tokens of mixed prose and code), chosen so one
  page fits a single text or Voice turn. It is **not** a published ChatGPT
  limit and must be verified empirically against ChatGPT Voice.
- `MAX_SESSION_PAGE_CHARS = 1_000_000` — derived from the OpenAI Secure MCP
  Tunnel's documented 10 MiB (10,485,760 bytes) serialized-envelope limit.
  One million chars is at most 4 MB of UTF-8; even worst-case JSON escaping
  (6 bytes per control char) stays near 6 MB, leaving headroom for framing,
  `message_map` and metadata. `full: true`, or a `max_chars` above the cap,
  is served up to the cap with `has_more: true`, `next_offset` and
  `page_limit_reason: "envelope_cap"`. Nothing is ever truncated silently.

## Canonical markdown

The conversation is rendered once into a canonical markdown:

```text
# Session extract

- agent: <agent>
- session: <source_id>

**[<timestamp>] <role>:**

<body>

…
```

The header holds only stable identity (there is no message count line), so a
session that grows by appending turns grows by appending blocks. Secrets are
redacted in every piece **before** offsets, spans and digests are computed.
Windows are sliced by Unicode scalar values, never bytes; a page may split a
grapheme cluster (for example a ZWJ emoji or a base letter and its combining
mark), and concatenating pages restores it exactly.

## Response fields

`conversation` carries:

- `markdown` — the returned window.
- `offset`, `returned_chars`, `total_chars`, `has_more`, `next_offset`.
  Whenever `offset < total_chars`, `returned_chars ≥ 1`.
- `truncated` — `has_more || offset > 0`: this response is not the whole
  conversation.
- `page_limit_reason` — `"max_chars"` or `"envelope_cap"` when `has_more`.
- `prefix_digest` — 32 lowercase hex chars of BLAKE3 over a domain tag, the
  session identity (agent, source id), `user_only`, and markdown chars
  `[0, offset + returned_chars)`.
- `prefix_changed`, `restart_required` — see below.
- `message_map` — body-less provenance for every message whose block
  intersects the window: `index`, `timestamp`, `role`, `char_start`,
  `char_len` (the block's span in the full markdown), `repo_project`,
  `source_path`, `branch`, `message_kind`, `collapse_stub_kind`. Message
  bodies appear only once, inside `markdown`.
- Transparency counters: `message_count`, `timeline_entries`,
  `projection_excluded`, `shell_actions_dropped`, `harness_noise_dropped`,
  `exact_short_duplicates_dropped`, `privacy_hidden_scopes`,
  `redaction_enabled`.
- `conversation`, `scope_status`, `context_epochs` — provider identity and
  scope as before.

## Reading a whole session

```text
page = aicx_session(session=ID)                      # offset 0
while page.conversation.has_more:
    page = aicx_session(session=ID,
                        offset=page.conversation.next_offset,
                        prefix_digest=page.conversation.prefix_digest)
    if page.conversation.prefix_changed: restart from offset 0
```

Each call re-resolves and re-parses the source, so a live session is read at
its current state. Appending turns keeps the prefix stable and `total_chars`
simply grows. If anything before `offset` changed (a rewritten or compacted
turn, a dedupe or redaction shift), the recomputed digest of chars
`[0, offset)` no longer matches: the requested window is still served, but
`prefix_changed` and `restart_required` are `true` and `warnings` contains a
`prefix_changed` notice to restart from offset 0. Pages from before and after
the change must not be stitched.

`full: true` is the conscious alternative for callers that want the whole
conversation in one response (up to the envelope cap).
