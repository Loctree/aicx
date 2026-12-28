# Search for a decision

Ask a decision question in ordinary search. Exact project scopes help when
several projects use the same terminology.

```sh
aicx search -p example/orchard 'What did we decide about snapshot retention?'
aicx search -p example/orchard 'What was the previous snapshot retention decision?'
aicx search -p example/orchard 'Co ustaliliśmy w sprawie limitu kompresji?'
```

A verified answer starts with the source quote and reports the decision state,
time, project, provider, session and source location. If the decision was
replaced, the answer includes the newer decision and its source. A source may
establish operator speech while leaving the operator's name unknown. Naming a
person requires verified identity evidence.

When the source or lifecycle cannot be verified, the first line is
**I do not know** with an explanation. Ordinary search excerpts can still
appear as context. Agent summaries, pasted quotations, instructions and policy
files are context for interpreting a decision. A short topic query can surface
a decision when its wording matches the source quote closely enough. The lookup
uses normalized topic words and common inflections. Paraphrases with no shared
terms can require a narrower query or wording closer to the source.

`aicx search --json` and MCP `aicx_search` return the same `answerability`
object for equivalent requests. It includes a status, reason, display message,
calibration ID and, when supported, the exact citation chain in `evidence_refs`.
The ordinary `items` array carries search context. `--kind decision` in the CLI
and `kind: "decision"` in MCP opt into decision lookup explicitly. This also
filters context to conversation cards tagged with decision candidates.

## Record a decision clearly

State a durable decision in the operator lane of a session with an established
project scope. The structured form makes the subject stable when a decision changes.

```text
Decision: snapshot retention = keep snapshots for 7 days
Decision: snapshot retention = keep snapshots for 30 days; replaces previous decision
Decyzja: limit kompresji = ustawiamy limit na osiem gigabajtów
```

Examples assume the lines are original operator messages. A later declaration
can name an exact `decision:…` identifier from a citation or use
`; replaces "snapshot retention"` for a unique active subject in the same scope.
The Polish form accepts `; zastępuje poprzednią decyzję`. Replacement needs a
strictly later source time and authority to replace the earlier decision. For
unnamed native operator speech, the source must establish the same session
for both decisions. Multiple plausible targets, competing declarations, unknown
scope and unresolved replacement links withhold currentness. Bus recipient routing
alone cannot establish project authority.

## Upgrade and indexing cost

Older indexes remain usable for browsing. Decision questions report that the
index cannot verify decisions until a source index build publishes the register.
Run `aicx index` for lexical search or `aicx index --semantic` to retain hybrid
search. The first run rereads accessible source sessions to recover receipts
that old Markdown extracts do not contain. Its cost scales with source bytes
and sessions, and includes a new Tantivy generation plus the register. The
semantic build can reuse cached vectors for identical passage inputs and the
same model and input contract. Changed passages, including some affected by
queue deduplication, must be embedded again. Missing originals and incomplete
history can still limit verified answers after a rebuild.

## Calibrate the gate locally

Place a `decision-gate.json` file in `AICX_HOME` to override the built-in profile.
Both transports read the same file. A profile change applies on the next search
without reindexing. Keep the ID of the calibrated profile with evaluation results.

```json
{
  "calibration_id": "example-holdout-v1",
  "min_matched_anchors": 1,
  "min_anchor_coverage": 0.6666666666666666,
  "min_score_gap": 0.2
}
```

The values above are the built-in thresholds, which have not been calibrated on
private questions. Coverage is the share of query topic anchors supported by the
quote. The score gap is the minimum separation from a competing decision outside
the replacement chain. Both are fractions greater than zero and at most one.
A profile can tune matching while source, visibility, scope and lifecycle checks
remain required. An invalid profile makes explicit decision queries abstain.
