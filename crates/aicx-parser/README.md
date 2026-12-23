# aicx-parser

Use this crate to parse coding-agent logs, divide timelines into searchable
chunks, or group entries by project. The [AICX command-line application](https://github.com/Loctree/aicx)
uses the same parser for its catalog and search index.

The `adapters` module handles provider formats. Applications with normalized
`TimelineEntry` values can use the chunker directly.

## Quickstart

```rust
use aicx_parser::{chunker::chunk_entries, ChunkerConfig, TimelineEntry};

fn main() {
    let entries: Vec<TimelineEntry> = vec![
        // Loaded by your adapter from Claude, Codex, Gemini, Junie, or another source.
    ];

    let config = ChunkerConfig::default();
    let chunks = chunk_entries(&entries, "my-project", "codex", &config);

    for chunk in chunks {
        println!("{:?}: {} bytes", chunk.kind, chunk.text.len());
    }
}
```

Adapters are expected to handle IO and source-specific parse failures before
calling into this crate. The parser core receives already-normalized timeline
entries and returns deterministic in-memory chunks and segments.

## Public API Surface

The crate root re-exports the primary types and helpers used by `aicx`:

- `chunker`: `Chunk`, `ChunkerConfig`, `ChunkMetadataSidecar`, `classify_kind`
- `frontmatter`: `ReportFrontmatter`
- `sanitize`: `filter_self_echo`, `is_self_echo`, `normalize_query`
- `segmentation`: `ProjectHashRegistry`, `TieredIdentity`,
  `classify_cwd_tier`, `infer_repo_identity_from_entry`,
  `infer_tiered_identity_from_entry`, `semantic_segments`,
  `semantic_segments_with_registry`
- `timeline`: `ConversationMessage`, `ExtractionConfig`, `FrameKind`, `Kind`,
  `RepoIdentity`, `SemanticSegment`, `SourceInfo`, `SourceTier`,
  `TimelineEntry`
- `types`: `EntryState`, `EntryType`, `IntentEntry`, `Link`, `LinkType`

Module-level APIs are also public for consumers that need lower-level control:

- `chunker::chunk_entries`
- `chunker::format_chunk_text`
- `chunker::estimate_tokens`
- `chunker::chunk_summary`
- `frontmatter::parse`
- `sanitize::validate_read_path`
- `sanitize::validate_write_path`
- `sanitize::validate_dir_path`

The public type vocabulary includes the stable axes used by downstream stores:

- `Kind` for conversation, plan, report, or other chunk classification
- `FrameKind` for user message, agent reply, internal thought, and tool call
- `RepoIdentity` for owner/repository identity
- `SourceTier` for primary, secondary, fallback, or opaque identity evidence
- `SemanticSegment` for repo-aware groups of timeline entries

## Feature Flags

`aicx-parser` keeps its default dependency surface small:

- `default = []` - lean default build
- `json-schema` - opt in to `schemars::JsonSchema` derives on supported public
  types

The `json-schema` feature is useful for tools that expose parser types over MCP,
HTTP, or generated contract documentation. Consumers that only chunk or segment
in process can leave it disabled.

## Provider adapters

The built-in registry includes Antigravity, Claude, Codex, Copilot, Cursor,
Gemini, Grok, Junie, Kimi and oh-my-pi. For a custom application, use the
`engine` and `adapters` modules to parse selected inputs. The AICX application
handles session discovery, indexing, retrieval and the MCP interface.

## License

`aicx-parser` is licensed under the Business Source License 1.1 (BUSL-1.1).
See [LICENSE](LICENSE).

## Authors

- Vetcoders <hello@vetcoders.io>
