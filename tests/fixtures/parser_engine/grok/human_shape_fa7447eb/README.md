# human_shape_fa7447eb

The sample includes five user records and a session summary.

See assertions.toml in the fixture root for the expected projection.





## Extract

    aicx extract grok --file tests/fixtures/parser_engine/grok/human_shape_fa7447eb/chat_history.jsonl --conversation --user-only -o /tmp/fa7447eb-user.md

The projection renders two user headings from five raw user records.
