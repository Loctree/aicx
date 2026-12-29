# Search for a decision

Ask in your own words, in Polish or English. Ordinary search answers questions
from what the operator said or typed.

```sh
aicx search 'What did we decide about snapshot retention?'
aicx search -p example/orchard 'Na czym stanęło z limitem kompresji?'
```

An answer starts with the exact sentence from the source, followed by the
speaker, time, medium, project, session and source line. It says whether a later
utterance replaced it. When nothing settles the question, the answer is **I do
not know** with the cause. Search context follows below it as before.

A query is treated as a question when it ends with a question mark, opens with a
question word, or mentions a decision. `--kind decision` in the CLI and
`kind: "decision"` in MCP always ask. Other queries, such as `snapshot
retention`, browse sessions and return no answer.

## What can be quoted

Every utterance of the human operator with a source receipt can be quoted,
whether typed or spoken, in a session or on the transcript bus. The wording
does not matter, so nobody has to phrase a decision in a special way.

These are left out:

- quoted and pasted text, code, diffs and launcher briefs
- everything an assistant or a tool wrote, including its summaries
- the prompts of subagent sessions, because an agent wrote them
- messages that the source records as sent by a program, and the briefs of
  scripted sessions
- blocks that a program wrapped in its own tags, headings, status lines and the
  header fields of transcripts
- the inside of a long structured text. A sentence typed above or below it stays
- messages that lost their quote boundaries while they were read

These signs come from the recorded origin and the shape of a message, never from
its words. When they leave a doubt, the text is kept and ranks lower. That
applies to the lines of a shorter document, and to prompts of side conversations
and scripted sessions, where a person sometimes types too. The note
`not_a_persons_words` counts what was left out.

A reply such as "D2 -> yes" is stored with a short excerpt of the text directly
before it. The judge reads the excerpt, and the output shows it as "not part of
the quote". When that text is quoted or pasted, the judge learns only that it
was there, so a short reply to pasted text settles nothing. Copies of one event,
such as a bus message and its delivery into a session, count once. Equal texts
share one row, which quotes the first time a person said it and lists other
places. Short replies are equal only when they answer the same words.

The points of a list are separate utterances, each with the lines that introduce
the list. In `a copied line <- the reply` the part behind the arrow is the
operator's, and the copied line ranks lower. A message that shows a copied terminal screen counts as a document.

An unknown project is shown as unknown. It lowers the rank of the utterance for
a question scoped with `-p` and does not hide it. Speaker names are printed
only when a source verifies them.

## How an answer is reached

1. Search picks up to 200 utterances by words and, when the index has vectors, by
   meaning. Each message and each wording gets one place before any gets a
   second.
2. The reranker of `[retrieval.reranker]`, or a local one that AICX finds by
   itself, puts the most relevant first. It reads the utterances without their
   context, as many as fit `max_candidates * max_doc_bytes`. Without a reranker
   the search order stands. A failure is reported as `not_reranked`.
3. The model configured in `[retrieval.decision]` scores the first 100: does
   the utterance settle the question, and does it state a choice. They go out in
   up to five requests at once, each within the input budget.
4. A second search looks for later utterances on the subject of the best
   quotes. It ignores date and agent filters, because a decision can be reversed
   later in another tool.
5. The judge scores whether each later utterance gives another answer to the
   question than an earlier one. AICX accepts a replacement only from a strictly
   later choice about the same question.

That makes at most one reranker call and six judge calls, five of them in
parallel. `judgement.calls` and `timings_ms` show what a question took. The judge
sees temporary ids and returns scores. AICX prints the stored quote, time and
speaker, so a model cannot invent any of them. An answer about an unknown id is
never used. If one of the parallel requests fails, there is no verdict.

A text that ranks lower because it may not be the operator's own is shown at
most as something that was said. It neither settles a question nor replaces a
decision. When several quotes are in force, the best supported one comes first.

With a model of the Qwen3 embedding family, a question is embedded together with
a short description of the task, as its authors recommend. Stored texts and
queries that are not questions are embedded unchanged.

The endpoint, protocol, timeout and redaction are those of the existing decision
stage. `systemone`, `responses` and `chat_completions` share one contract: named
yes/no questions in, one probability per name out. `systemone` fits best, since
a chat model may answer only 0 or 1, which leaves nothing to calibrate. The
input budget of one request is `max_candidates * max_doc_bytes`. When five
requests cannot hold all candidates, the answer says how many were judged. Raise
`timeout_secs` if a slow endpoint cannot score about 100 short questions in one
request.

## When the answer is "I do not know"

| `cause` | Meaning |
| --- | --- |
| `nothing_found` | No utterance matches, or none of the nearest ones is about it. |
| `found_not_settled` | People talked about it. The closest utterances are shown. |
| `judge_unavailable` | No judge is configured or it failed. The closest utterances are shown as "said, not judged". |
| `hidden_by_policy` | `.aicxignore` hides the sources of the requested project. |
| `thresholds_invalid` | `decision-gate.json` cannot be used. |
| `register_unavailable` | The index has no operator utterances yet. Run `aicx index`. |
| `outside_filters` | `--kind` or `--frame-kind` excludes what the operator said. |

Gaps never cancel an answer. Unread sessions, an index behind the live sources,
a changed or missing source file and a search without vectors appear as notes.
"In force" always means as far as the searched sources show.

## JSON output

`aicx search --json` and MCP `aicx_search` return the same `answerability`
object. `answers` holds the quotes with `state` (`in_force`, `replaced` or
`currentness_not_checked`). `said` holds utterances that are not claimed to be
decisions. `searched`, `caveats` and `timings_ms` describe the search.

`judgement` keeps the raw probabilities of every candidate and every
replacement. A probability that a JSON judge left out is `null` and counts as
zero.

## Set the thresholds

Place `decision-gate.json` in `AICX_HOME`. It applies from the next search,
without a new index.

```json
{
  "calibration_id": "example-holdout-v1",
  "min_settles": 0.6,
  "min_decision": 0.6,
  "min_instruction": 0.5,
  "min_replaces": 0.3,
  "min_related": 0.2
}
```

These are the built-in values. They were chosen on a small set of questions with
one Systemone judge. `min_replaces` is low on purpose: showing an outdated
decision as current does more harm than marking a valid one as replaced. All fields are required and lie above 0 and at most 1. Profiles written for
the earlier word-matching gate are invalid.

## Indexing cost

Run `aicx index` once to publish the utterances, or `aicx index --semantic` to
add their vectors. Without vectors, only words are compared, and a paraphrase or
a question in another language can miss its answer.

`aicx index` prints the cost before any vector is computed:

```text
utterances: said=57 vectors_needed=57 reused=0 embedded=0
```

Equal texts share one vector. Vectors are cached by content, so later builds
embed only new texts. Each published index keeps at most 200,000 utterances.
Beyond that, doubtful texts give way first, the oldest of them before newer
ones. What was left out is counted in a note.
