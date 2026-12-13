# MCP privacy and diagnostics

AICX serves the native MCP tool responses. The server applies the operator's
source allowlist and reloads `$AICX_HOME/.aicxignore` for each call. Absolute
checkout prefixes and paths beginning with `~/` deny that checkout and its
descendants. Relative patterns apply to legacy store cards. Invalid or
unreadable policy stops the read, including a policy symlink whose target is
missing. Tilde expansion follows the source discovery home for MCP readers.

Source-backed reads check session and frame attribution, including recorded
workdirs. Addressed continuity checks the ledger and catalog attribution of
its recipients. Session counts and project discovery use admitted sources.
Search and steer recheck published metadata against the live policy.
If the published policy differs, the response sets
`privacy_policy_newer_than_index: true`. Search serves the verified lexical
view in this case and requires recorded workdir evidence before serving an
older aggregate extract. An index rebuild can admit content omitted by an
earlier publication. Legacy card reads and rank also check checkout
attribution when present.

## Tool availability

Start `aicx-mcp` with repeatable `--disable-tool NAME` options, set
`AICX_MCP_DISABLED_TOOLS` to comma-separated tool names, or add this to
`$AICX_HOME/config.toml`.

```toml
[mcp]
disabled_tools = ["aicx_rank", "aicx_steer"]
```

The server combines all three settings. Both server entry points honor the
environment and file settings. Unknown names, empty list entries, and a
policy disabling every tool stop startup. The active tool surface is
reported through `mcp.audit`. Disabled tools disappear from `tools/list`
and receive the same `tools/call` response as an unknown name.

## Read-only tools

The nine tools carry `readOnlyHint: true`, `destructiveHint: false`, and
`idempotentHint: true`. Their data operations read sessions, artifacts, and
published indexes. The local reader-conversations cache and operational
audit log are incidental writes. Server bootstrap prepares its own runtime
directory and HTTP auth state. Explicit experimental background indexing
remains separate from tool calls.

`aicx_search` advertises `openWorldHint: true` because configured embedding,
reranking, and decision stages can contact remote services. The other tool
annotations use `openWorldHint: false`. Privacy admission precedes optional
candidate reranking and decision-making.

## Call correlation

Each HTTP request to `/mcp` receives a server-generated, random 32-character
hex ID in `X-AICX-Correlation-Id`, including SSE and auth/rate-limit
responses. Any inbound header of that name is ignored. Every stdio tool
call mints its own ID.

A completed tool call carries the same value in `_meta.correlation_id` and
the top-level JSON payload, or in a supplemental JSON text block after
existing non-JSON content. A JSON-RPC error carries it in
`error.data.correlation_id`. Transport rejections still carry the HTTP
header. The JSONL audit log records calls that reach tool dispatch.

## Audit log

The default path is `$AICX_HOME/state/mcp-audit.jsonl`, independent of
`RUST_LOG`. Set `AICX_MCP_AUDIT_LOG=off` to disable it, or set a filesystem
path to redirect it. Use a private parent directory for custom paths. On
Unix, newly created log directories use mode `0700` and log and lock files
use `0600`. The current file rotates at 8 MiB with up to four numbered
backups. A stable sibling lock serializes append and rotation across server
processes. A log write failure is reported once to stderr per process while
tool responses continue. The standalone server uses `error,mcp.audit=info`
when `RUST_LOG` is unset.

Each JSONL record has exactly these fields.

| Field | Value |
|---|---|
| `schema` | `aicx.mcp_audit.v1` |
| `ts` | UTC RFC 3339 with milliseconds |
| `correlation_id` | Server-generated hexadecimal ID |
| `transport` | `http` or `stdio` |
| `tool_name` | Active AICX tool name or `unknown_tool` |
| `duration_ms` | Tool dispatch latency in milliseconds |
| `status` | `ok`, `partial`, or `error` |
| `error_code` | Static error category, or `null` |
| `response_bytes` | Serialized result or error byte count, excluding the transport envelope |
| `incomplete` | Whether an incomplete reason was present |
| `incomplete_reasons` | Array drawn from `page`, `truncated`, `semantic_fallback`, `filter_partial`, `source_errors`, `warnings`, `prefix_changed`, `privacy_policy_newer_than_index`, and `coverage` |

Query text, arguments, raw error messages, conversation content, checkout
paths, and caller-supplied names are excluded from the record schema.
