# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/).

## [Unreleased]

### Added

- Ordinary CLI and MCP search answer questions about decisions with the exact
  sentence the operator said or typed, in Polish or English and without any
  special wording. The answer names time and source and tells whether something
  later replaced it, or says why it does not know. The model in
  `[retrieval.decision]` judges the quotes. Run `aicx index` or
  `aicx index --semantic` to publish the utterances. See [decision
  search](docs/DECISION_SEARCH.md).
- Decision search looks at 200 utterances instead of 30, lets the reranker put
  the most relevant first and has the judge read up to 100 of them in parallel
  requests. Copies and further pieces of one message no longer push other
  messages out. The best supported quote comes first, a later choice on the same
  question marks an earlier one as replaced, and text that may not be the
  operator's own is never given as a decision.
- `aicx index` reports how many operator utterances it holds and how many
  vectors they need.

### Fixed

- Claude conversations display a queued message and its matched delivery once,
  retaining both source locations. Separate submissions with the same text
  remain separate messages.
- Indented code, delivered bus copies and pasted text no longer count as the
  operator's own words. Prose typed after a paste marker does.
- Messages sent by programs, scripted briefs, machine envelopes and the inside of
  long pasted documents no longer take places from what people said. Equal texts
  share one row, so the utterances of a longer history fit the index. The next
  `aicx index` reads all sessions again once to record who sent each message.
- Each point of a list and each reply written behind a copied line (`<-`) is an
  utterance of its own, so one answer no longer mixes several decisions.
- Phrase suggestions in the setup screen skip fenced and quoted text.

## [0.17.7] - 2026-12-24

### Security

- **Live privacy rules (`.aicxignore`):** Sessions excluded by checkout path or source file disappear immediately from CLI reads, MCP tools, the dashboard, and exports (`conversations` and `extract`) without restarting the service. Mixed sessions keep public turns while removing hidden ones.
- **Fail-closed policy loading:** An unreadable, non-UTF-8, or syntactically invalid `.aicxignore` file refuses reads and returns an error instead of falling back to showing everything.
- **Previously exported files stay on disk:** Adding a rule stops future exports from writing hidden sessions, but does not delete files exported earlier. After hiding a session, export to a fresh directory before sharing output.
- **Search after policy changes:** Editing `.aicxignore` pauses search and steer against the prior index until you rebuild it with `aicx index` (or `aicx index --semantic` for vector search).

### Upgrade

- **npm service upgrades:** Background services now run through a managed symlink (`~/.aicx/bin/aicx`) tied to the installing npm prefix, so `npm install -g @loctree/aicx` updates no longer leave the daemon on an old package path. Existing installations or version/prefix mismatches can migrate and restart in one step with `aicx doctor --repair-runtime` on macOS. On Linux, Doctor shows the `systemctl` command to run.
- **Legacy dashboard browse speed:** If `/api/browse` without `catalog=true` is slow after upgrading an older index, run `aicx index --full-rescan` once so the published coverage receipt records preview eligibility.

### Changed

- `aicx doctor` reports CLI-versus-service version or npm-prefix drift with a ready repair command, and reports counts and reasons for deferred and partially read sources instead of showing green when any exist.
- Index builds and readers retain verified sessions across chained offline provider links, live writes, and damaged generations, verifying replacement indexes before retiring recovery copies.
- Dashboard paging counts readable sessions before applying offsets, stops work when a client disconnects, and separates empty catalogs from filtered-out views.

### Fixed

- Progress for long index and doctor steps shows only finished work. A slow step no longer moves the bar early or adds a wait of several seconds at the end.

## [0.17.6] - 2026-12-23

### Changed

- Dashboard Setup now has five tabs you can navigate with the keyboard. Progress
  badges show what remains, and Sources tells you when counts are estimates.
- On the server computer, opening the dashboard starts sign-in in your default
  browser with a one-time link. You can still use a token from another computer
  or on a server without a browser.
- Example data in the packages is synthetic.

### Fixed

- Search keeps relevant notes near the top even when they mention names or task IDs.
- Build index finds sessions on the first run. If a local model is missing,
  you can use keyword search and follow the download instructions. Your existing
  semantic index stays intact.
- A successful refresh clears old dashboard errors even when nothing changed.
  If a refresh fails, the dashboard keeps your setup and shows how to retry.
- Automatic refresh no longer unlocks an index while it is being written.

## [0.17.5] - 2026-12-22

### Upgrade

- **Breaking MCP change** ([#124](https://github.com/Loctree/aicx/pull/124), 919c34f).
  In `aicx_search`, `since` is the inclusive lower bound and `until` is the
  inclusive upper bound. Replace `since: "2026-12-21"` with `date: "2026-12-21"`
  to keep selecting one day.

### Fixed

- A single `search --date YYYY-MM-DD` matches the same sessions as an
  inclusive range with both endpoints set to that day.
- Search coverage now includes days between the start of a session and its
  last recorded activity. Doctor reports deferred sources in the current index.

## [0.17.4] - 2026-12-22

### Upgrade

- The v5 privacy rules recognize more Windows path spellings. If Doctor
  reports a v4 index, review `.aicxignore` and run `aicx index` for text
  search or `aicx index --semantic` for vector search. Check `aicx doctor`
  again before relying on stored results.

### Fixed

- A short project name can use the current checkout's Git origin to resolve
  ambiguity. Explicit owner/repository filters keep their scope.
- Intent phrases match with or without diacritics. Search can open a healthy
  Tantivy index without write access.

## [0.17.3] - 2026-12-18

### Changed

- Search ranks matching projects above incidental mentions. Queries with
  extra words can still find matches without diacritics.
- Deep search reports when semantic data has not been built. Concurrent
  searches share a freshness check for the same index and policy.

### Fixed

- When a session changes during indexing, the publisher can retain its last
  validated extract after rechecking privacy, identity and scope.
- Overlay can use the last complete read of a busy source.

## [0.17.2] - 2026-12-09

### Fixed

- When a configured source root lacks a provider's store, discovery can use
  that provider's local home directory unless isolation was requested.
- Project filters recognize checkout directories and recover project names
  from nested worktrees.

## [0.17.1] - 2026-12-07

### Security

- Data endpoints require authentication, including on loopback. Redaction
  covers more JSON fields and key spellings.
- Services no longer need plaintext API credentials in their launch
  configuration.

### Added

- `aicx maintain` runs a catalog refresh and incremental index update.
  Onboarding can configure MCP clients.

## [0.17.0] - 2026-11-29

### Added

- Set `--source-root`, `AICX_SOURCE_ROOT` or `[sources].root` to select
  a directory of provider logs.
- Search can optionally rerank matching passages and assess whether the
  retrieved evidence answers the question.

### Fixed

- A healthy text index remains searchable when an optional semantic or
  reranking step fails.

## [0.16.1] - 2026-11-20

### Changed

- CLI and MCP searches combine text and semantic matches automatically
  when the published index has vectors. Subsequent indexing runs maintain
  the selected embedding configuration.
- Search reports the freshness of the source snapshot.

### Fixed

- Indexing can defer active sessions that change while they are being read
  and still publish stable sessions.

## [0.16.0] - 2026-11-16

### Upgrade

- Passage indexing uses schema 3.0. Upgrade every writer before building
  the first passage index. The migration needs new vectors.

### Added

- Semantic indexing covers complete admitted extracts in bounded passages.
  Search returns the matching passage, including answers near the end of a
  long conversation.
- Completed embedding batches can be reused after interruption and across
  updates when their input and model configuration still match.

## [0.15.1] - 2026-11-14

### Fixed

- Indexing protects an existing usable semantic generation when publication
  would lose its vectors. Deep search reads the published manifest and
  memory-mapped data.
- A nonempty `AICX_HOME` works even when the OS home cannot be resolved.

## [0.15.0] - 2026-11-10

### Added

- A first-run dashboard helps configure sources. In HTTP mode the dashboard
  and MCP share one listener at `/` and `/mcp`.
- Added session support for Antigravity CLI, oh-my-pi, pi, GitHub Copilot CLI
  and Codescribe Transcript Bus.
- Added prebuilt binaries for Linux arm64 with glibc and Intel macOS.

## [0.14.0] - 2026-09-18

### Added

- Cursor sessions are available through discovery, extraction, search and
  MCP. Use `aicx extract cursor --session ID` to inspect one.
- Brief extracts summarize a session. Search can filter for decisions.

### Fixed

- Junie session identifiers from the session list work for extraction.
  Extracting two files with the same basename keeps their outputs separate.

## [0.13.0] - 2026-09-01

### Changed

- Claude, Codex, Gemini, Grok and Junie share a classification system for
  user messages, assistant replies, tool activity and injected content.
- User-only extracts include queued speech. Codex messages from other
  agents are distinguished from the assistant's own answers.
- A single-session extraction with no visible output reports a reason and
  exits unsuccessfully.

For earlier versions, see [release notes](https://github.com/Loctree/aicx/releases).
