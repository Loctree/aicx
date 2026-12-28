# How to review intent search results

Run `aicx intents --help` to see the available filters. Start with
`aicx intents --kind decision` to find candidate decisions. Compare each match
with the earlier request and later replies in the original conversation.

| Signal | What to check |
|---|---|
| Intent | Does the author describe a desired result? |
| Task | Is there a concrete action to perform? |
| Decision | Did someone actually select a course of action? |
| Outcome | Is there evidence that the action occurred? |

Quoted text, copied checklists and agent summaries can resemble direct
requests. Verify the speaker and the timestamp. A promised action can
remain open even when a later message mentions it.

See [signal categories](INTENTS_CORE_ONTOLOGY.md) for examples.

For decisions with original source citations and replacement history, use an
ordinary search question such as `aicx search 'What did we decide about snapshot retention?'`.
See [decision search](DECISION_SEARCH.md).
