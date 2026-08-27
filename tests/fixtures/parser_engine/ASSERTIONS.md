# Parser-engine oracle assertions

Machine source: `assertions.toml` (`schema = "aicx.parser.oracle_assertions.v1"`).
The production extraction harness reads assertions.toml. The samples are synthetic. Counts refer to the selected projection, which can differ from the raw record count.
Synthetic parser-oracle envelopes stay in per-agent `expected.json`; they are a different contract.


UserMsg means rendered markdown headings of the form `**[HH:MM:SS] user:**` from `aicx extract <agent> --file <fixture> --conversation [--user-only]`.

## Fixtures

| Id | Path | Bound | Notes |
|---|---|---|---|
| claude faf2151e | `claude/human_shape_faf2151e.jsonl` | 52 queue-operation lines | enqueue=26 dequeue=6 remove=20 |
| grok fac599d8 | `grok/degenerate_fac599d8/` | whole session minus locks | 2-line `chat_history.jsonl` |
| grok fa7447eb | `grok/human_shape_fa7447eb/` | user+system + summary | 5 raw user records |
| junie 200102 | `junie/human_shape_200102.jsonl` | selected A2UX kinds | no UserPromptEvent |
| gemini fa7bf69c | `gemini/human_shape_fa7bf69c.jsonl` | complete synthetic sample | 1 raw user record |
| A2 fae9a256 | `human_shape_fae9a256_interagent.jsonl` | 28 agent_message + 1 compacted | inter-agent messages |

The sibling READMEs show how to extract each sample.



## Frozen counts

| Assertion id | kind | expected | status |
|---|---|---|---|
| claude-faf2151e-enqueue-count | count | 26 | baseline |
| claude-faf2151e-enqueue-seal | seal | 2026-08-25T19:53:58.988Z | baseline |
| claude-faf2151e-user-only-usermsg | count | 25 | baseline |
| claude-faf2151e-enqueue-content-presence | presence | Na grządce rośnie żółty łubin | baseline |
| claude-faf2151e-dequeue-count | count | 6 | hypothesis |
| claude-faf2151e-remove-count | count | 20 | hypothesis |
| grok-fac599d8-typed-refusal | presence | refused: | expected failure |
| grok-fac599d8-usermsg-today | count | 0 | baseline |
| grok-fa7447eb-raw-user-records | count | 5 | baseline |
| grok-fa7447eb-user-only-usermsg | count | 2 | baseline |
| gemini-fa7bf69c-raw-user-records | count | 1 | baseline |
| gemini-fa7bf69c-user-only-usermsg | count | 1 | baseline |
| gemini-fa7bf69c-conversation-assistant | count | 21 | baseline |
| junie-200102-user-only-usermsg | count | 0 | baseline |
| junie-200102-conversation-assistant | count | 1 | baseline |
| a2-fae9a256-agent-message-raw | count | 28 | baseline |
| a2-fae9a256-conversation-agent-as-assistant | count | 0 | expected failure |
| a2-fae9a256-kind-inter-agent | count | 28 | expected failure |
| a2-fae9a256-compacted-no-new-utterances | count | 0 | baseline (see note in TOML) |
| a1-faa5674f-compacted-markers | count | 38 | hypothesis |
| a1-faa5674f-turn-context-cwd-changes | count | 0 | hypothesis |
| a1-faa5674f-multiline-echo-quoted-speakers | count | 44 | expected failure |

## Measurement notes

- Claude dequeue/remove: bytes exist; meaning is hypothesis.
