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
