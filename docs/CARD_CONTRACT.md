# Reading indexed cards

An indexed card represents derived session information. Use `aicx search`
to find a match and `aicx extract` to verify it against the conversation.
Check the session identifier, the provider and the evidence location before
using a signal. A decision candidate needs confirmation from the source.

Current index documents can carry `card.v3` data. Earlier card formats
belong to the legacy archive. Keep the schema identifier when exporting
data and treat a missing field as unavailable.

See [distillation](DISTILLATION.md) for the relationship between the source
and the derived signals.

The `utterance-register.v1` sidecar is published with each source generation.
It holds the operator's utterances from the generation's redacted source spans
with their time, attribution, scope, preceding context and coverage. It does
not say which of them are decisions. The judge does that when a question is
asked. `card.v3` remains a browsing and candidate-filter surface. See [decision
search](DECISION_SEARCH.md) for the public output.
