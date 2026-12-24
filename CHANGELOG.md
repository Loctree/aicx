# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/).

## [Unreleased]

### Upgrade

- If `/api/browse` without `catalog=true` is slow after upgrading an older index, run `aicx index --full-rescan` once so the published coverage receipt records preview eligibility and avoids live fallback scans on every page.

### Changed

- Offline provider links retain verified sessions on the first run after upgrading. A file blocking a provider directory also leaves its sessions intact.
- Doctor checks whether the published index can answer a query. An update can replace a damaged index after verifying the replacement. A full rescan can replace a zeroed or linked pointer and rebuild a truncated manifest. Keyword recovery explains how to restore semantic search.
- Browse counts sessions with readable messages before applying the page offset. Empty sessions no longer leave gaps or change the total between pages.
- Index and scheduled maintenance can rebuild an empty CURRENT pointer or a missing generation or manifest. The replacement is published only after the normal admission checks.
- Older dashboard clients get up to 400 previews with working chunk IDs. The total excludes vanished files. Closing the request stops further session reads. Sessions distinguishes an empty catalog from a list hidden by scope or rules.
- A cataloged session that grew before deletion stays searchable from its verified extract. A returning source replaces the saved text. An unavailable source root keeps its verified sessions. When all roots are away, maintenance leaves the index unchanged.
- A complete final record needs no newline. Unchanged sessions with malformed records keep partial coverage without forcing another build. First use reports waiting only when every source has an unfinished tail. Setup and the terminal offer search after publication.
- Before retiring another index, cleanup verifies segment checksums, runs a lookup and reads the stored document. A damaged index keeps a working recovery copy and reports the repair command. It retires abandoned write files and continues past damaged generations.
- Until you enable semantic search with Build index, Setup builds a keyword index without loading a model or contacting a provider. Both actions refresh existing vectors. If the local model is missing, they keep the existing semantic index and explain why. A keyword refresh keeps that notice until the model returns.
- Sessions filters the current catalog before paging, opens conversation details on demand and links an empty catalog to Setup.
- Index builds estimate disk use from the previous generation and source growth. Relocated stores and Finder metadata are supported. Cleanup errors produce warnings. Cleanup reports reclaimed bytes, respects active readers and keeps recovery data when CURRENT is missing or its dense payload is damaged.
- Dashboard, MCP and CLI readers pin the generation before opening it and retry if publication overtakes them. Idle servers release the lease.
- A stable truncated session keeps its complete records with partial coverage. The final census reports unknown counts on discovery errors and runs outside the publication lock.
- Index and scheduled maintenance publish completed session reads while agents keep writing. Later changes are counted for the next pass.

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
