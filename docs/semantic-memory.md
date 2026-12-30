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
passage index with the configured embedder. A change to the model, endpoint,
dimension, distance, or input contract requires `aicx index --semantic --re-embed`.
The report counts reused and newly embedded passages separately. Cloud deployments should use versioned model
identities. AICX cannot detect a server replacing weights behind an unchanged
alias.

Use `aicx index --semantic --dry-run` to preview what a build would send and
how much disk space it needs. It reads the existing session catalog, published
index, and checkpoints without changing them. Use `aicx index --semantic --ready-only`
to publish from vectors already on disk and pause embedding during later
refreshes. Keyword search continues to receive new passages. An explicit
`aicx index --semantic` resumes embedding. Semantic search still sends query
text to the configured embedder. AICX 0.17.7 ignores the pause, so upgrade all
writers before relying on it.

A semantic rebuild first reuses verified rows from the pinned `CURRENT`
generation. The model, endpoint hash, dimension, distance and input contract
must match, as must the passage ID and the hash recomputed from the stored
input text. The published file format is unchanged.

Unpublished vectors go under `dense-checkpoints` in append-only binary segments.
Every row binds its key and vector to the model namespace and its segment
position with a checksum. The writer flushes each embedding batch in groups of
at most 128 rows. A torn or corrupt row is a miss. After publication AICX
retires the rows now served by CURRENT and keeps vectors awaiting admission.
It can also read existing one-file-per-row binary checkpoints.

Matching v2 `.ndjson` checkpoints are read in place. After a durable publication,
AICX copies valid rows that CURRENT does not serve into binary checkpoints and
removes the old file. On Windows the old file stays for one more successful run.
This also applies when sessions are deferred, growing or
unreadable. If space runs short during the copy, the old file stays in place and
the next run can reuse it along with rows already copied.
An unchanged run can finish cleanup interrupted after publication. A lexical-only
build leaves checkpoints alone. Checkpoints for other models or input contracts
are left alone.

A staging marker distinguishes a candidate from a previous publication. AICX
can resume a matching candidate after verifying its artifacts and repeating
admission. A paused candidate cannot complete a full build. Stale candidates
that are busy or cannot be removed are kept with a warning. Once
CURRENT is durable, its generation stops being staging.

Before writing new extracts or computing embeddings, AICX checks space for the
extracts, new generation, checkpoint growth and a 1 GiB reserve. The text plan
allows room for unmerged segments and their merge output. It uses the measured
lexical allocation of CURRENT for reused documents and estimates new documents
from stored bytes and indexed token streams. The refusal gives the total,
available bytes and the amount to free. Existing files already count against
available space. Guards check writes as available space changes. Completed
batches remain reusable, and a failed candidate leaves CURRENT available.

Cloud embedding batches wait up to three minutes to retry interrupted
connections or HTTP 429, 502, 503 and 504. A connection failure before the
server has responded gets a shorter window. Each request can use the full
`[embedder.cloud].timeout_secs`. A request timeout gets one retry with a longer
limit before indexing reports which setting to increase. Other HTTP errors
stop the run and show a short server reason when available. Responses that
provide an index for each vector must match every input exactly once.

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
