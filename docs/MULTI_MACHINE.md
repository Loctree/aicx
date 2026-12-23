# Use AICX on multiple machines

Choose one machine to maintain a shared index. Keep the original provider
files, catalog and index together on that host. Remote clients can query
it through authenticated HTTP. For independent offline use, build a separate
index on each device.

## What to check

| Layer | Command | What to look for |
|---|---|---|
| Sources | `aicx list` | Paths the current machine can read |
| Catalog | `aicx catalog status` | Sessions waiting to be added or missing sources |
| Index | `aicx index status` | Changes since publication |
| Service | `aicx serve --transport http` | Dashboard at `/` and MCP at `/mcp` |

A fresh catalog can coexist with a stale index. Check both after copying logs.

## Source layout

Preserve the [provider directory structure](../README.md#source-coverage).
For example, Codex sessions belong under `.codex/sessions` in the selected
source root. Use `--source-root` to select the directory that contains the
provider folders. AICX does not treat arbitrary JSONL files in the legacy
store as provider sessions.

Copy only provider trees you intend to share, preserving the directory
layout. Run the [post-sync checks](#after-a-sync) on the indexing host.
Copying just the catalog leaves it pointing at paths on the original
machine. Copying an index without its matching model can prevent semantic
search from working.

## Machine-local vs durable state (file-sync tools)

Build the index on each host with `aicx index`. A file-sync tool can
replace `CURRENT` with an incompatible generation. Sync only the source
folders you intend to share. Exclude the AICX home, including authentication
files, indexes, caches and lock files.

Validated reader-conversation caches are also machine-local. They bind to
allowlisted source identities and the canonical AICX home, and must not be
transported as an authority for another host's sources.

Manifests carry `writer_version` /
`build_id`, and both publish and search reject a provable lexical schema
downgrade with a typed conflict naming the foreign writer.

## Relocating AICX home (not session intake)

Precedence (`src/aicx_home.rs`):

1. non-empty `$AICX_HOME`
2. `[storage].home` in `~/.aicx/config.toml`
3. `~/.aicx`

This relocates **catalog + extracts + indexed + state**. It is not a second
pipeline for foreign session dumps.

## Model compatibility

Use one embedding profile per AICX home. Hosts that build their own indexes
can use different models. To experiment with a different vector dimension,
use a separate `AICX_HOME` or rebuild the semantic index. Text search
through Tantivy works without an embedding model.

## Connecting to a shared host

Run the following on the indexing host to start a local listener.

```bash
aicx serve --transport http --host 127.0.0.1 --port 8044
```

For remote access, review the [security guide](../SECURITY.md) before
choosing the bind address, allowed hosts, authentication and TLS setup.
Use `aicx serve --help` for the supported options.

## After a sync

```bash
aicx catalog status --json
aicx catalog rebuild
aicx index status --json
aicx index
aicx search 'smoke query'
```

If catalog status is fresh but a new session is missing, check index
freshness and verify that the source file is readable on the indexing host.

## See also

- [COMMANDS.md](./COMMANDS.md) — daily path and catalog classes
- [AICX_HOME_LAYOUT.md](./AICX_HOME_LAYOUT.md) — on-disk layout
- [EMBEDDINGS.md](./EMBEDDINGS.md) — embedder profiles
