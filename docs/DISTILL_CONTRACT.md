# Comparing session summaries

An `AgentLaneDistiller` extracts structured signals from one provider's
session segments. Run `cargo test -p aicx --test tb_oracle_harness` from the
repository root to compare common metadata in the synthetic Transcript
Builder (TB) examples. The harness checks the summary and index records.
For selected providers it also compares them with AICX parser output.
The distillation tests compare the extracted signals with separate golden files.

## TB to AICX field mapping

| TB (`index_payload.v1` / `human.md`) | AICX (`src/extraction/distill`) | Interpretation |
|---|---|---|
| `decision_candidates[]` | `SegmentDistillate::decision_candidates` | Keep each candidate's kind. Confirm decisions against the source. |
| `gates[]` | `SegmentDistillate::gates` | An unknown outcome provides no evidence of a pass. |
| `open_questions[]` | `SegmentDistillate::open_questions` | Preserve kind, text and evidence location. |
| Handoff signals in `human.md` | `SegmentDistillate::handoff_signals` | Usually the segment's final assistant reply. |
| `agent_outcome` | `LaneOutcome::agent_outcome` | Defaults to `Unknown` until evidence supports a result. |
| `ending` | `LaneOutcome::ending` | Optional description of the ending, such as an interruption. |
| `evidence_locator` | `EvidenceLocator` | Contains the segment ID and optional turn index and timestamp. |
| `segment_id` | `SegmentDistillate::segment_id` | Copied from the parser segment. |
| `agent` | `SegmentDistillate::agent` | Uses the parser's `AgentKind`. |
| — | `SegmentDistillate::scope_status` | Inherits the segment's scope classification. |
| `schema` | `SegmentDistillate::schema` | `aicx.distill.segment_distillate.v1` |

The ordinary decision answer uses a generation's source-utterance register.
Distillation signals remain useful for browsing and finding candidate sessions.
See [decision search](DECISION_SEARCH.md).

## Append-only rule

To support a new provider, add its module and register its distiller.
Preserve existing field mappings and meanings. Document a change in field
semantics as a schema version change.
