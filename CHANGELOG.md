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

For earlier versions, see [release notes](https://github.com/Loctree/aicx/releases).
