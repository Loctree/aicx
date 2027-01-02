# Publishing Guide - aicx npm packages

The npm surface is one script-free wrapper plus five script-free platform
packages. Every platform tgz contains `aicx` and `aicx-mcp` (`.exe` on
Windows); installation never downloads or extracts a GitHub Release asset.

## Package matrix

| Platform package | Source release asset | Payload |
| --- | --- | --- |
| `@loctree/aicx-darwin-arm64` | `aicx-v{V}-aarch64-apple-darwin-slim.zip` | `bin/aicx`, `bin/aicx-mcp` |
| `@loctree/aicx-darwin-x64` | `aicx-v{V}-x86_64-apple-darwin-slim.zip` | `bin/aicx`, `bin/aicx-mcp` |
| `@loctree/aicx-linux-arm64-gnu` | `aicx-v{V}-aarch64-linux-gnu-slim.tar.gz` | `bin/aicx`, `bin/aicx-mcp` |
| `@loctree/aicx-linux-x64-gnu` | `aicx-v{V}-x86_64-linux-gnu-slim.tar.gz` | `bin/aicx`, `bin/aicx-mcp` |
| `@loctree/aicx-win32-x64-gnu` | `aicx-v{V}-x86_64-pc-windows-msvc-slim.zip` | `bin/aicx.exe`, `bin/aicx-mcp.exe` |

The legacy Windows npm suffix remains `gnu`, but its fenced package carries the
MSVC release binaries.

## Publish contract

Push the signed tag and dispatch `release.yml` with the tag as its ref.
Download the unsigned artifact, sign it locally, and create a draft GitHub
Release with the full signed set. Check the draft before publishing. See
[Releases and Distribution](../../docs/RELEASES.md) for the commands.

Publishing the draft is the irreversible step. It starts the `npm-publish`
job in `release.yml`, which calls `npm-publish.yml` with the released
version. Use `workflow_dispatch` on `npm-publish.yml` for manual retries
after the matching GitHub Release is public. For each platform, a hosted runner:

1. downloads the archive, `.sha256`, `.asc`, and release public key;
2. verifies SHA-256 and the detached GPG signature;
3. extracts exactly one copy of each expected binary and rejects symlinks;
4. stages the pair under the platform package's `bin/` directory;
5. checks suffixes, executable mode, and both `--version` results;
6. inspects `npm pack` contents and uploads the resulting tgz as an attested CI artifact.

Publish jobs consume the packaged artifacts. The wrapper is published
after all platform packages are available from the registry.

Re-dispatching is safe after a partial run: packaging always runs from the
dispatched workflow revision (only the release assets are tag-addressed), and
every publish step is a no-op when the registry already carries that exact
version, so a retry finishes the packages that are still missing instead of
failing on the ones already published.

## Trusted publishers (OIDC)

The publish jobs carry no npm token. They authenticate with the GitHub OIDC
token (`permissions: id-token: write`, granted on the publish jobs and on the
`npm-publish` caller job in `release.yml`), and npm accepts it only when the
package lists a matching trusted publisher. npm validates the **calling**
workflow file, so every package needs two GitHub Actions publishers on
npmjs.com (Settings → Trusted Publisher), each with `Allow npm publish` on
and no environment name:

| Organization / Repository | Workflow filename | Covers |
| --- | --- | --- |
| `Loctree` / `aicx` | `release.yml` | the automatic chain after a signed Release |
| `Loctree` / `aicx` | `npm-publish.yml` | manual `workflow_dispatch` re-runs |

Repeat for `@loctree/aicx`, `@loctree/aicx-darwin-arm64`,
`@loctree/aicx-darwin-x64`, `@loctree/aicx-linux-arm64-gnu`,
`@loctree/aicx-linux-x64-gnu`, and `@loctree/aicx-win32-x64-gnu` (twelve
entries). From a web-authenticated npm login (`npm login`, 2FA):

```bash
for p in @loctree/aicx @loctree/aicx-darwin-arm64 @loctree/aicx-darwin-x64 \
         @loctree/aicx-linux-arm64-gnu @loctree/aicx-linux-x64-gnu @loctree/aicx-win32-x64-gnu; do
  npm trust github "$p" --file release.yml     --repo Loctree/aicx --allow-publish --yes
  npm trust github "$p" --file npm-publish.yml --repo Loctree/aicx --allow-publish --yes
done
```

Before adding another platform, register its package and configure both
trusted publishers. A missing platform package blocks the wrapper.

## Local metadata gate

After staging the current host's signed release asset:

```bash
node distribution/npm/sync-version.mjs 0.17.8
node distribution/npm/stage-platform-package.mjs 0.17.8 darwin-arm64 /path/to/release-input
node distribution/npm/verify-metadata.mjs 0.17.8 --platform=darwin-arm64
```

Use the matching platform key on Linux or Windows. The verifier requires zero
`preinstall`, `install`, `postinstall`, and `prepare` scripts in every manifest,
checks the exact pack list, and refuses cross-platform version attestation.

## Cold-install acceptance

After publication, the workflow runs ten isolated npm 11.17.0 jobs: normal and
`--ignore-scripts` installs on macOS arm64 (`macos-15`), macOS x64
(`macos-15-intel`), Linux x64 GNU (`ubuntu-latest`), Linux arm64 GNU
(`ubuntu-24.04-arm`), and real Windows x64.
Each job uses a fresh prefix and cache, rejects any `allow-scripts` text in the
verbose log, runs both version commands, and executes `aicx config inspect --json`.
