# Architecture

`aicx` is a source-first catalog, extraction, and retrieval system.

```mermaid
flowchart LR
  SOURCES[Agent source roots] --> CATALOG[Catalog + source fingerprint]
  CATALOG --> PARSER[Parser adapters]
  PARSER --> FILTER[Signal filter]
  FILTER --> LEX[Tantivy lexical generation]
  FILTER --> EXTRACTS[Cached whole-session extracts]
  LEX --> CURRENT[_all CURRENT]
  CURRENT --> SEARCH[Lexical + recency search]
  CURRENT --> DEEP[Optional dense mmap rerank]
  CATALOG --> PROJECT[Project metadata filter]
  PROJECT --> SEARCH
```

## Authority boundaries

- **Live source roots** own session content.
- **Catalog** owns session identity, topical project attribution, canonical
  source path, and live fingerprint.
- **Extract cache** stores readable session content for incremental reuse.
- **CURRENT generation** is a derived, atomically published search view.
- **Legacy archive** is read/recovery-only for old card trees and projection
  stages.

## Main modules

- `src/catalog.rs` — source census and durable session catalog.
- `src/source_path.rs` — canonical allowlisted source resolver.
- `src/source_index.rs` — signal filtering, per-source parse state, and
  incremental generation materialization.
- `src/search_engine.rs` — typed search routing and fallback policy.
- `src/aicx_home.rs` — the only AICX runtime-root resolver/initializer.
- `src/legacy_archive.rs` + `src/legacy_archive/` — residual corpus
  reads, quarantine inspection, and migration recovery.
- `src/extraction/` and `crates/aicx-parser/` — agent discovery and parsing.
- `src/vector_index.rs` and `crates/aicx-retrieve/` — hybrid generation and
  dense mmap support.
- `src/mcp.rs` — CLI-parity MCP tools.
- Hybrid MCP startup constructs an unscanned dashboard shell before binding.
  Authorized data requests perform the optional scan; MCP health and tool
  readiness never wait for a provider-root walk or dashboard rebuild.
- `src/mcp_session.rs` — MCP session chain (`aicx_sessions` / `aicx_session` /
  `aicx_continuity`): live list, one-session extract, continuity pack.
- `src/doctor/` — bounded health plus explicit deep recovery.
- `src/wizard/` — interactive catalog/index/doctor surface.

## Catalog and incremental indexing

`aicx catalog rebuild` walks registered source roots and writes
`~/.aicx/catalog/sessions.jsonl`. Each row includes source length and mtime-ns.
After that initial census, `aicx catalog refresh` maintains the hot window and
repairs path-guessed project labels from the checkout's git origin without a
daily full walk.

`aicx index` also fingerprints the live source before reuse. A changed existing
session reparses even if the operator did not rebuild the catalog first. Parse
state is persisted in `source_parse_state.v1.json`; a no-op run reuses the
published generation.

Only changed sessions pass through the parser. Filtering retains user messages,
agent replies, plans, and reports while excluding tool calls, internal thought,
system reminders, base64, and image payloads.

## Publication and search

Persistent indexing publishes the global `_all` generation:

```text
$AICX_HOME/indexed/_all/hybrid/
  CURRENT
  generations/<generation>/
    tantivy_lex/
    dense.exact_mmap_v1.bin   # optional
    manifest.json
```

The manifest is written before the pointer flip. CLI and MCP resolve projects
and time filters once. `search_engine::PublishedSearch` supplies that scope to
every read. If dense fusion fails, the reader retries the published Tantivy
generation with the same scope. This path checks lexical schema, commit,
document count, and source policy independently of dense payload integrity.
A healthy lexical result carries its observed freshness and the dense failure.
Ambiguous project filters and base validation errors fail the request.

The app-only `retrieval_quality` module owns optional inference. It sends at
most 50 filtered candidates of up to 4096 UTF-8 bytes to the cross-encoder.
A complete permutation of finite scores orders that prefix. The original hit
scores and remaining candidates survive. Explicit date sorts still apply.
Evidence packets score and deduplicate the selected cross-encoder hits.

The decision endpoint receives a bounded JSON document list and local evidence
IDs. CLI and MCP accept a strict sufficiency verdict only for the served IDs.
A distinct refinement can trigger one more retrieval using the original
filters, followed by optional reranking. The first decision remains attached
to its evidence. An empty or failed refinement leaves the original hits in
the response. Optional stage failures appear alongside the results, and the
published index supplies the oracle's coverage and freshness evidence.

Questions take another path through the same endpoint. `utterance_register`
publishes the operator's utterances and their vectors with each generation.
`search_engine::utterance_search` ranks them by words and meaning, and
`retrieval_quality::answer` puts yes/no questions about them to the judge. The
judge returns one probability per question. Code derives the verdict from the
thresholds and prints the stored quote. CLI and MCP share this path. See
[decision search](DECISION_SEARCH.md).

## Source security

Source candidates are resolved against approved roots:

- AICX home
- Claude projects
- Codex sessions
- Grok sessions
- Gemini tmp chats
- Vibecrafted runtime runs

The resolver canonicalizes root and candidate, rejects non-files, and proves
containment after symlink resolution before opening. Catalog reads, oversized
Codex reads, fingerprints, and parser reads share that owner.

## Legacy archive

`legacy_archive` retains the minimum read/recovery surface needed for:

- doctor inventory and stage quarantine;
- migration of existing old cards;
- compatibility reads for explicit old chunk references.

It owns no card writer, projection writer, card-mill switch, or CLI ingestion
route. New catalog/index code must not import it merely to resolve AICX home;
that owner is `aicx_home`.

## Runtime interfaces

CLI and MCP share project resolution and typed retrieval outcomes.
To rebuild the catalog and update the index manually, run

```bash
aicx catalog rebuild
aicx index
```

`index status` is bounded. When no catalog/CURRENT exists it returns `missing`
immediately; an incomplete pending census reports `pending_scan_timeout`.
