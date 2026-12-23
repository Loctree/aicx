# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/).

## [Unreleased]

### Changed

- Dashboard Setup now guides you through five keyboard-accessible tabs with
  progress badges and direct links. Sources marks capped counts while fetching
  totals. Setup and Build index share failure details and retry guidance.
- Direct local dashboard visits open a one-time sign-in link in the server
  user's default browser. Local `localhost` visits first redirect to the
  server's numeric loopback address, where the link also opens. Remote
  and headless clients can sign in with a token.

### Fixed

- Search no longer ranks relevant notes lower just because they mention certain names or task IDs.
- A successful index run clears previous dashboard errors, even when nothing
  changed. A failed refresh leaves a usable setup configured and shows how to retry.
- Build index discovers sessions before indexing, including on the first run.
- With no local model, Build index publishes keyword search and gives download
  instructions. Existing semantic indexes stay intact until the model is restored.
- Automatic refresh no longer releases an active index writer’s lock when
  both operations run in the same process.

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
