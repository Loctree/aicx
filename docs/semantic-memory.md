# Durable semantic memory and search quality

AICX 0.16 covers durable passage indexing and evidence retrieval. Personal,
team and shared memory boundaries remain a separate design phase; this release
does not introduce tenants or sharing.

Acceptance contract:

- Retain successful embedding work across interruption, corpus changes and
  publication. Reuse only an exact admitted input and model/input contract.
- Embed bounded passages covering the complete admitted extract, including its
  end. Keep parser/extract coverage limits explicit. Reject native token
  overflow instead of silently dropping input.
- Publish lexical sessions and their complete dense passages together through
  the existing atomic generation gate. Recheck source/privacy state before
  admission. Deleted and withheld material cannot enter the new generation.
- Fuse at session identity without rewarding sessions for having more passages;
  return the matching passage as evidence. Ordinary CLI and MCP search use
  the published semantic generation when available.
- Verify interruption plus corpus drift, edits, removals, model changes,
  malformed vectors, tail retrieval, snippets, CLI/MCP behavior and fixed-query
  retrieval quality. Distinguish mock pipeline contracts from real-model quality.

Production index, preserved checkpoint and paused refresh schedule are protected.
Tests use isolated storage/provider roots; implementation does not imply a
production rebuild or an installed service restart.

## Incremental operation

Start passage indexing with `aicx index --semantic`. Subsequent `aicx index`
runs, MCP auto-refresh and `aicx maintain --scheduled` maintain the published
passage index with the configured embedder. A model or passage-contract change
requires explicit `--semantic` again. The report counts reused and newly
embedded passages separately. Cloud deployments should use versioned model
identities. AICX cannot detect a server replacing weights behind an unchanged
alias.

A semantic rebuild first reuses verified rows from the pinned `CURRENT`
generation. The model, endpoint hash, dimension, distance and input contract
must match, as must the passage ID and the hash recomputed from the stored
input text. The published file format is unchanged.

Unpublished vectors go under `dense-checkpoints` as checksummed binary rows,
with one independently removable file per row. A batch is reported complete
after syncing its rows and directory entries. A torn or corrupt row is a miss.
After publication and validation, AICX unlinks superseded rows. When sessions
are deferred, AICX keeps unpublished work, including any needed rows displaced
from the previous generation. A lexical-only build leaves these checkpoints
alone.

Matching v2 `.ndjson` checkpoints are read in place. AICX removes the matching
file only when a validated semantic generation covers all valid legacy rows,
or a new publication has no omitted or pending sessions and establishes that
absent rows are obsolete.
An unchanged run can verify coverage after an interrupted cleanup. During a partial run, an
unpublished valid row keeps the entire legacy file in place. An incomplete
last line and invalid rows are ignored. Checkpoints for other models or input
contracts and older session-prefix checkpoints are left alone.

Before computing embeddings, AICX checks the space for the whole candidate
alongside the current generation. It checks again after finding the missing
vectors, budgeting their checkpoint allocations, dense metadata, the lexical
index and its staging/merge space, and a 1 GiB reserve. Existing files already
count against available space. The writer also checks available space during
embedding and generation writes. If the check refuses, free space on the
reported volume and retry. Completed batches remain reusable, and a failed
candidate never replaces `CURRENT`. A space measurement failure is reported
as an error. Other processes can change free space between measurements.

Passages cover the complete **admitted extract**. Parser/extract bounds and
`conversation_coverage` remain explicit; this is not a claim that every raw
provider byte is conversation. Native token overflow is an error, never silent
truncation. Batch fsync precedes progress, and preparation, reuse, throughput,
ETA and failures remain observable.

Every new source generation binds its privacy policy. A policy edit blocks
serving its stored text until a replacement is admitted. The candidate is
checked against the current source/policy snapshot before CURRENT changes.
Removed inputs disappear from the new generation. Older generations and
checkpoints for other embedding contracts can still contain that data.

When upgrading an index built with the v4 checkout policy to the v5 matcher,
`aicx doctor` reports a critical fingerprint mismatch and `aicx search` refuses
stored text. Review `.aicxignore`, then run `aicx index` for lexical CURRENT or
`aicx index --semantic` for a generation with vectors. The v5 matcher recognizes
additional Windows path spellings even when their logs are read on other systems.
AICX must recheck the original frame and tool workdirs before admitting text
under v5. Existing vectors can be reused for identical admitted passages under
the same embedding contract.

Passage generations use manifest schema 3.0. Upgrade every index writer before
building the first passage generation, and keep scheduled writers paused until
that is verified. Older readers reject this schema; older running writers cannot
be repaired by changing a file on disk. The new writer refuses to replace an
unsupported future contract. The existing source generation remains intact
until the first new generation is atomically admitted.

New dense payloads carry a BLAKE3 digest and readers reject modified bytes.
Payload and native-weight digests are cached against file identity, length,
write time and metadata change time. Unchanged warm queries reuse only the
small digest receipt; modified or replaced files are hashed again. Filesystems
without a reliable identity/change stamp are hashed on every verification.
The cache retains no open handles, mappings or model buffers.
Legacy payloads remain readable with unknown freshness/integrity evidence;
upgrading a reader does not manufacture a new receipt for an old artifact.

## Query surfaces

CLI: `aicx search 'question' --json`.
MCP: `aicx_search` with `{"query":"question"}`.
Both automatically combine lexical and semantic matches when the published generation contains vectors.
A session votes once through its best semantic passage, so a long session does
not win by contributing more vectors. Evidence uses that complete bounded
passage in CLI text/JSON and MCP rather than truncating it a second time to 200
characters. Lexical snippets include bounded neighbouring context around the actual match.

`index_snapshot.freshness` is `current`, `stale` or `unknown`, separately from
successful query execution. CLI and MCP JSON, including evidence searches, explain the observation in `index_snapshot.freshness_reason`. A legacy generation without a policy fingerprint reports `missing_policy_fingerprint`. An unreadable live source observation reports `source_observation_unavailable`. Compare the catalog separately using `aicx index status`. Freshness covers the durable catalog and its known
live sources. New provider files enter that observation after catalog refresh;
`aicx index --semantic` performs the census before indexing. A current result is
a fingerprint observation at query time, with historical conversation coverage
still defined by the parser/extract receipts.

## Acceptance evidence

The canonical `make test-retrieval-eval` now executes source indexing and lexical
queries on twelve public fixtures; each known answer must appear in the top
five and in its evidence snippet. `make test-retrieval-eval-live` runs the same
questions against an explicitly configured real model and isolated index. A
cross-language control must miss the target lexically and rank it first through
hybrid retrieval, with the expected answer evidence.
Full instructions live in
`tests/retrieval_eval/README.md`.

A fixed small corpus does not certify daily usefulness on all private session
history. Transcript Builder/Memex comparisons require matching source material;
no comparative ranking win is inferred from these gates.
