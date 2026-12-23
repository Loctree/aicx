# Selecting what an extract shows

Use `aicx extract codex --session ID --conversation` to read a transcript.
Change ID to a session listed by `aicx sessions list`. Projection flags
select or format recorded events without changing the source.

| Option | Use |
|---|---|
| `--kind` | Select frame kinds. See the provider's help for available tokens. |
| `--dialog` | Include delayed speech in the conversation. |
| `--lineage[=N]` | Request parent relationships, optionally limiting depth. |
| `--result head=2` | Include the first two lines of each shell result. |
| `--result full` | Include whole results. Review before sharing. |

## Scope grammar (`aicx.parser.session_model.v2`)

A reader of the structured model must handle each `scope_status` value.

- `no_drift_observed` means the recorded paths show no change of scope.
- `mixed_candidate` flags possible drift across directories or branches.
- `unattributed` means some work could not be placed.
- `unknown` means the evidence does not establish a status.

These are structural observations. A single directory may contain work on
multiple topics. Check paths and source events before combining sessions.

See the [command guide](COMMANDS.md) for bulk extraction and search filters.
