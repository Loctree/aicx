# Releases and Distribution

The npm packages contain the same binaries as the signed GitHub Release.
Use the release archives directly when npm is unavailable.

`Cargo.toml` owns the semantic version. `CHANGELOG.md` owns release notes.
`tools/release_sync.py` keeps maintainer tag examples and npm manifests aligned
with that version. The installation instructions in `README.md` and below stay
unpinned, so they keep installing the current published release instead of the
workspace version, which can be ahead of GitHub and npm.

## Canonical Asset Set

A maintainer dispatches `.github/workflows/release.yml` to build unsigned
assets, then signs them locally. The published GitHub Release contains:

| Platform | Release asset | Platform proof |
| --- | --- | --- |
| macOS arm64 | `aicx-vX.Y.Z-aarch64-apple-darwin-slim.zip` | Developer ID codesign + Apple notarization |
| macOS x64 (Intel) | `aicx-vX.Y.Z-x86_64-apple-darwin-slim.zip` | Developer ID codesign + Apple notarization |
| Linux x64 GNU | `aicx-vX.Y.Z-x86_64-linux-gnu-slim.tar.gz` | GPG detached signature |
| Linux arm64 GNU | `aicx-vX.Y.Z-aarch64-linux-gnu-slim.tar.gz` | GPG detached signature |
| Windows x64 | `aicx-vX.Y.Z-x86_64-pc-windows-msvc-slim.zip` | GPG detached signature |
| Debian x64 | `aicx_X.Y.Z-1_amd64.deb` | GPG detached signature |
| Debian arm64 | `aicx_X.Y.Z-1_arm64.deb` | GPG detached signature |

Every archive and Debian package has an adjacent `.sha256` and `.asc`.
The 24 files include `loctree-release-pubkey.asc` and one `.notary.json`
receipt for each macOS zip.

Each bundle contains:

- `aicx`
- `aicx-mcp`
- `install.sh`
- `LICENSE`
- `README.md`
- `docs/COMMANDS.md`
- `docs/RELEASES.md`
- `release-manifest.json`

The Windows zip is portable and intentionally omits the Unix-only
`install.sh`; users invoke `aicx.exe` and `aicx-mcp.exe` directly.

The release workflow builds exactly five binary targets, each natively on a
GitHub-hosted runner of its own architecture (no `cross`):

| Target | Runner label |
| --- | --- |
| `aarch64-apple-darwin` | `macos-15` |
| `x86_64-apple-darwin` | `macos-15-intel` |
| `x86_64-unknown-linux-gnu` | `ubuntu-latest` |
| `aarch64-unknown-linux-gnu` | `ubuntu-24.04-arm` |
| `x86_64-pc-windows-msvc` | `windows-latest` |

Both macOS targets and both Linux targets build with default features, so
in-process GGUF embeddings (`native-embedder` → `llama-cpp-2`) ship on all four.
Both Linux legs use `cargo zigbuild` against the glibc 2.28 floor. Windows
alone drops `native-embedder` (see below).

The Windows job uses MSVC and builds with `app,cloud-embedder` and
default features disabled. The Linux releases require glibc. Adding a
platform requires updating the build matrix, installer, npm metadata,
documentation and cold-install checks together.

## User Install

To install the current published build, leave the release tag unset so
the installer resolves the latest GitHub Release. The `install.sh` URL below
is only the bootstrap script; the binaries come from that release.

```bash
npm install -g @loctree/aicx
```

The npm package is `@loctree/aicx`. The unscoped name `aicx` on npm and on
PyPI belongs to other projects.

```bash
curl -fsSL https://raw.githubusercontent.com/Loctree/aicx/main/install.sh -o install.sh
AICX_INSTALL_MODE=release bash install.sh
```

Release mode selects the platform archive from the latest GitHub Release
(`AICX_RELEASE_TAG` defaults to `latest`), downloads its adjacent `.sha256`,
verifies the digest, and delegates to the installer inside the verified
bundle. It installs `aicx` and `aicx-mcp` into `~/.local/bin`. Set
`AICX_RELEASE_TAG=vX.Y.Z` only when a smoke or rollback must hit one tag.

For an unreleased checkout, use the local source path:

```bash
cargo install --path . --locked --force --bin aicx --bin aicx-mcp
```

`AICX_INSTALL_MODE=git` exists for maintainer testing of unreleased GitHub
source. It is not proof that a tagged binary release works.

## Maintainer Preparation

Prepare and inspect the release on the candidate branch:

```bash
make release-prepare VERSION=patch
make release-check
git diff --check
```

`make release-check` enforces the version/tag channel, a closed changelog
section, formatting, tests, clippy, builds, and Semgrep. The release is still
blocked if the runtime acceptance criteria or public install path are not
proven, even when this gate is green.

The user-facing release must come from the intended commit on `main`. Verify
the exact commit before tagging:

```bash
git status --short --branch
git rev-parse HEAD
git rev-parse origin/main
git merge-base --is-ancestor origin/main HEAD
```

## Local Signing

Sign from a clean checkout in an Aqua login session on macOS
(`launchctl managername` reports `Aqua`). Export `KEYS` to select the local
credential directory. It must contain `signing-identity.txt`, `Certificates.p12`,
`cert_password.txt`, and a `.notary.env` with `NOTARY_APPLE_ID`,
`NOTARY_TEAM_ID`, and `NOTARY_PASSWORD`. Import the release GPG secret key
into the local keyring and export `LOCTREE_GPG_KEY_ID` and
`LOCTREE_GPG_PASSPHRASE_FILE`. Keep credentials on the signing Mac.
The signing script accepts only the known release key.

The signing script checks the unsigned asset set against the checkout and
reuses the two checked binaries per macOS target without compiling them. It
uses a temporary keychain, signs both binaries with Developer ID, and
requires an Accepted notarization receipt for each zip. It signs the Linux,
Windows, and Debian files without changing their bytes.

To rehearse from a branch, dispatch the build with `candidate=true` and
download `candidate-aicx-release-unsigned`. Check out that exact commit and
pass `--candidate` to the signing script. Keep the candidate assets for
testing.

## Publish Flow

After review, runtime acceptance, and merge to `main`:

1. Run `make release-check` on the exact commit, then run `make release-tag`
   and `make release-push` to create and push the signed tag.
2. Dispatch the Release workflow with the tag as the ref, the Cargo version,
   and the full commit SHA. Wait for the bundle job to finish.
3. Before downloading `aicx-release-unsigned` into a new empty directory, use
   `gh run view RUN_ID --json workflowName,conclusion,headSha` to confirm that
   the `Release` workflow succeeded and its `headSha` matches the release commit.
4. On the signing Mac, check out the tagged commit and run the signer.
5. Create a draft GitHub Release with the changelog notes and all 24 files.
   Check the draft's tag, notes, and uploaded files. Verify a fresh download
   against the local signed set and smoke-test the signed binaries.
6. Publish the draft. **This is the irreversible step.** Publication makes
   the assets public and automatically starts npm publishing. Verify the
   public cold install and check the npm workflow result.

The equivalent explicit tag commands are:

```bash
git tag -as v0.17.8 -m "Release v0.17.8"
git push origin v0.17.8
```

Then, for example:

```bash
tag=vX.Y.Z
gh workflow run release.yml --ref "$tag" \
  -f version="${tag#v}" -f source_commit="$(git rev-parse "${tag}^{commit}")"

# Use the completed build run's ID.
gh run download RUN_ID -n aicx-release-unsigned -D dist/unsigned
tools/sign_release_assets.sh dist/unsigned dist/signed
python3 tools/release_sync.py notes "${tag#v}" --output dist/release-notes.md
gh release create "$tag" --verify-tag --draft --title "$tag" \
  --notes-file dist/release-notes.md dist/signed/*
```

Do not tag or push from a dirty tree, an unmerged branch, or a commit whose
runtime acceptance is operator-deferred.

## Verification

Verify a downloaded asset without trusting its filename. The curls below are a
worked example of the asset names. A machine install uses the User Install
section, which tracks the latest GitHub Release.

```bash
curl -fsSLO https://github.com/Loctree/aicx/releases/download/v0.17.8/loctree-release-pubkey.asc
curl -fsSLO https://github.com/Loctree/aicx/releases/download/v0.17.8/aicx-v0.17.8-aarch64-apple-darwin-slim.zip
curl -fsSLO https://github.com/Loctree/aicx/releases/download/v0.17.8/aicx-v0.17.8-aarch64-apple-darwin-slim.zip.sha256
curl -fsSLO https://github.com/Loctree/aicx/releases/download/v0.17.8/aicx-v0.17.8-aarch64-apple-darwin-slim.zip.asc
shasum -a 256 -c aicx-v0.17.8-aarch64-apple-darwin-slim.zip.sha256
gpg --import loctree-release-pubkey.asc
gpg --verify aicx-v0.17.8-aarch64-apple-darwin-slim.zip.asc \
  aicx-v0.17.8-aarch64-apple-darwin-slim.zip
```

On macOS, also verify the extracted binaries and notarization:

```bash
codesign --verify --deep --strict --verbose=2 aicx
codesign --verify --deep --strict --verbose=2 aicx-mcp
spctl --assess --type execute --verbose=2 aicx
spctl --assess --type execute --verbose=2 aicx-mcp
```

Cold-install smoke must use a fresh temporary directory and the public release
URL, not the working tree or an existing `PATH` binary:

```bash
smoke_home="$(mktemp -d)"
HOME="$smoke_home" AICX_INSTALL_MODE=release AICX_RELEASE_TAG=v0.17.8 bash install.sh
HOME="$smoke_home" "$smoke_home/.local/bin/aicx" --version
HOME="$smoke_home" "$smoke_home/.local/bin/aicx-mcp" --version
```

Verify the version contains the intended release version and provenance. Then
exercise the release's user-visible acceptance queries against an explicitly
prepared test corpus. Do not turn a read-only release check into an implicit
publish of the operator's live index.

## npm

Cold-install smoke waits until the wrapper and every optional native package
at the requested version are visible from the registry. Waiting for the
wrapper alone is insufficient: npm can expose it before a just-published
platform tarball has propagated, causing a transient missing-binary failure on
one runner even though a later install succeeds.

Windows ZIP extraction is pinned to `%SystemRoot%\System32\tar.exe`. An
unqualified `tar` is not a portable Windows contract: Git Bash can put GNU tar
first on `PATH`, and GNU tar does not extract the release ZIP. The npm packaging script
validates the system extractor path and invokes it directly without a shell;
PowerShell and CI therefore exercise the same native Windows path.

`distribution/npm/` contains one wrapper plus five platform packages:

- `@loctree/aicx-darwin-arm64`
- `@loctree/aicx-darwin-x64`
- `@loctree/aicx-linux-arm64-gnu`
- `@loctree/aicx-linux-x64-gnu`
- `@loctree/aicx-win32-x64-gnu` (legacy npm suffix; MSVC binary)
- `@loctree/aicx`

On any other host (Linux musl/Alpine, Windows arm64, BSDs) the wrapper exits
non-zero with a stderr message naming `platform`, `arch`, `libc`, the
supported set, and the issues link; it never fails silently.

Publishing the signed draft starts `.github/workflows/npm-publish.yml`
through the Release workflow. The npm workflow checks the five archives
and their sidecars, validates package metadata, and publishes the platform
packages followed by the wrapper. Use manual dispatch to retry a published
version if needed.
See `distribution/npm/PUBLISHING.md`.

## Publishing Rust crates

Publishing the signed draft makes the binary assets available and starts the
npm workflow. Publishing the Rust libraries to crates.io is a separate step.
`cargo install aicx` uses that registry's version.

Catching crates.io up to the version in `Cargo.toml` is a maintainer action
from that commit, with a crates.io API token for an owner:

```bash
make publish-crates-dry
make publish-crates
```

`make publish-crates` uploads the current workspace version in dependency
order (`aicx-parser`, `aicx-embeddings`, `aicx-progress-contracts`,
`aicx-monitor`, `aicx-retrieve`, then `aicx`). It does not backfill
versions that were never uploaded, and it is not part of tagging a release.
The dry run covers only independent leaves. `aicx-monitor` needs
`aicx-progress-contracts`; the remaining dependent crates can be verified only
after their siblings are available on crates.io.

The crates.io index can take a minute to show a crate just uploaded. If a later
crate cannot resolve its sibling, wait for the index to update and publish
only the remaining crates individually, in the order above:

```bash
cargo publish -p <remaining-crate> --locked
```

The aggregate target does not resume partial publication: rerunning it starts
at the first immutable version already uploaded and fails there.
`AICX_INSTALL_MODE=crates` stays unsupported in `install.sh`.

## Deployment Surface

The normal deployment is local CLI plus MCP stdio. `aicx serve` can expose
streamable HTTP, but remote exposure is an operator deployment decision:
non-loopback binds require Bearer auth, Host validation must be deliberate,
and TLS/reverse-proxy ownership sits outside the binary release.

Release verification must inventory the actual bind, auth, CORS/Host policy,
secret materialization, observability, and rollback path before treating an
HTTP deployment as public.

## Recovery and Rollback

- A failed workflow is rerun for the same tag only after its cause is fixed.
- A tag/version mismatch fails before publication.
- A bad immutable release is not silently overwritten. Mark it as affected,
  publish a corrected patch release, and keep the provenance trail.
- npm versions are immutable; deprecate or unpublish only within registry
  policy, then publish a corrected patch.
- Keep the previously proven release available until the new cold-install
  smoke and runtime acceptance pass.
- Never delete or rewrite operator indexes as part of release rollback.
