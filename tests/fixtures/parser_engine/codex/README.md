# Codex parser fixtures

## `human_shape_faa5674f.jsonl`

Golden for `codex_frozen_human_shape_has_25_human_plus_9_echo_seals`
(`crates/aicx-parser/tests/codex_adapter.rs`): 38 lines —
1 `session_meta` + 37 `response_item/message/role=user`. Expected shape on
`codex-rollout-v3`: 34 `UserMsg` (25 human prose + 9 echo-seals), the
remaining envelopes are shell actions (`ToolCall` marker + verbatim
`ToolResult`).

## Projection
A synthetic session header precedes 25 ordinary user messages, nine quoted echo messages and three shell controls. The long tool result stays outside the dialog.





Verify the expected split and both echo-seal timestamps when updating this sample.

## Other files

- `minimal.jsonl`, `expected.json` — frozen differential oracle
  (`codex_differential_envelope_matches_frozen_oracle`).
- `dual_envelope.jsonl`, `compaction_markers.jsonl` — boundary shapes
  for the opaque/compaction tests.
