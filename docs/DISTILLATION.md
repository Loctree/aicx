# How to interpret session signals

AICX groups related turns into segments. A provider-specific extractor
can attach decision candidates, observed checks, open questions and handoff
signals to a segment. A location links each observation to its evidence.
An unknown check outcome is insufficient evidence of success.

Use `aicx intents --kind decision` to find candidates. Inspect the corresponding
session with `aicx extract <agent> --session <id> --conversation` to determine
whether a proposal was accepted or superseded.

[Card formats](CARD_CONTRACT.md) · [Field mapping](DISTILL_CONTRACT.md)
