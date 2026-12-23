# Verifying search and intent results

The original provider logs contain the session content. The catalog records
session identity and project attribution. AICX caches readable extracts for
incremental use and publishes an index for text and semantic search.
Use the original session to verify a claim from any of these derived views.

## Operator Surfaces

- `aicx search --json` and MCP `aicx_search` query the published `_all` CURRENT generation, combining lexical and dense matches when vectors are available. Results carry an `index_snapshot`; run `aicx index status`
  when a fresh pending-corpus census is required.
- Only typed `IndexNotBuilt` may use the bounded recency-ranked filesystem
  fallback. Corrupt, stale, and busy indexes propagate their error. Treat
  fallback results as routing evidence only.
- `aicx intents --emit json` and MCP `aicx_intents` return
  `backend = canonical_corpus` and `index_kind = canonical_chunks`. This is
  canonical intent evidence, not semantic similarity.
- `aicx steer --json` and MCP `aicx_steer` return `backend = steer_metadata`
  and `index_kind = metadata_steer`. The index is derived and rebuildable; it is
  safe for Loctree metadata narrowing only when `source_paths_verified = true`
  and followed by canonical chunk reads.
- `aicx doctor --oracle` reports the whole oracle readiness state. Until a
  content semantic index is proven healthy, it reports
  `unsafe_for_loctree_scope`.

## Loctree Rule

Loctree may consume AICX for scoped context only when `loctree_scope_safe = true`
and the returned chunk paths are readable. Fuzzy fallback is deliberately marked
`loctree_scope_safe = false` even when it finds good-looking matches, because it
does not prove semantic coverage or freshness.

## Search Quality Budget

`tests/retrieval_eval/search_quality_seed.toml` is the dialogue-usefulness seed
matrix. It is separate from the 12-query backend retrieval harness and is meant
to keep human-useful dialogue ahead of runtime exhaust.

Each question can declare:

- an `expected_identity` anchor and `expected_frame_kind` lane that a useful
  top-k hit must expose;
- `budget_top_k` plus `min_useful_top_hits` as the usefulness floor;
- `max_forbidden_noise_top_hits` and `[[questions.forbidden_noise]]` rules for
  tool-output exhaust, system-prompt echoes, duplicated compact recall, and
  opaque reasoning blocks;
- `max_duplicate_hits_per_anchor` to make compact-recall inflation visible
  instead of treating repeated copies as extra evidence.

`aicx eval search-quality --strict` validates the seed contract without reading
live sources. The example uses synthetic identifiers. To evaluate an actual
index, provide a seed whose identifiers match the indexed sources. See
`aicx eval search-quality --help` and the [retrieval guide](../tests/retrieval_eval/README.md).
