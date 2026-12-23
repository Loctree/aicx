# Parser projections

The production extraction harness reads assertions.toml. The samples are synthetic. Counts refer to the selected projection, which can differ from the raw record count.

| Assertion | Projection | Expected |
| --- | --- | --- |
| claude-faf2151e-enqueue-count | raw | 26 |
| claude-faf2151e-enqueue-seal | raw | 2026-08-25T19:53:58.988Z |
| claude-faf2151e-user-only-usermsg | extract --conversation --user-only | 25 |
| claude-faf2151e-enqueue-content-presence | extract --conversation --user-only | Na grządce rośnie żółty łubin |
| claude-faf2151e-dequeue-count | raw | 6 |
| claude-faf2151e-remove-count | raw | 20 |
| grok-fac599d8-typed-refusal | extract --conversation | refused: |
| grok-fac599d8-usermsg-today | extract --conversation --user-only | 0 |
| grok-fa7447eb-raw-user-records | raw | 5 |
| grok-fa7447eb-user-only-usermsg | extract --conversation --user-only | 2 |
| gemini-fa7bf69c-raw-user-records | raw | 1 |
| gemini-fa7bf69c-user-only-usermsg | extract --conversation --user-only | 1 |
| gemini-fa7bf69c-conversation-assistant | extract --conversation | 21 |
| junie-200102-user-only-usermsg | extract --conversation --user-only | 0 |
| junie-200102-conversation-assistant | extract --conversation | 1 |
| a2-fae9a256-agent-message-raw | raw | 28 |
| a2-fae9a256-conversation-agent-as-assistant | extract --conversation | 0 |
| a2-fae9a256-kind-inter-agent | extract --conversation --kind inter_agent | 28 |
| a2-fae9a256-compacted-no-new-utterances | extract --conversation | 0 |
| a1-faa5674f-compacted-markers | raw | 38 |
| a1-faa5674f-turn-context-cwd-changes | raw | 0 |
| a1-faa5674f-multiline-echo-quoted-speakers | extract --conversation --user-only | 44 |
