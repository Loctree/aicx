# Linux Release Matrix

The Release workflow builds the production Linux payloads on GitHub-hosted
runners. A maintainer signs the checked payloads locally before publication.

## Supported Release Target

| Target | Support | Artifact |
| --- | --- | --- |
| `x86_64-unknown-linux-gnu` | First-class | `aicx-vX.Y.Z-x86_64-linux-gnu-slim.tar.gz` |
| `aarch64-unknown-linux-gnu` | First-class | `aicx-vX.Y.Z-aarch64-linux-gnu-slim.tar.gz` |

The archive includes `aicx`, `aicx-mcp`, the installer, license, release
manifest, and command/release documentation. It is published with adjacent
`.sha256` and `.asc` files. The release also publishes
`loctree-release-pubkey.asc`.

Both targets ship the same feature set (default features, GGUF included) and
the same glibc 2.28 floor, so the arm64 archive runs in the Debian/Ubuntu arm64
containers Docker starts by default on Apple Silicon. Debian packages ship as
`aicx_X.Y.Z-1_amd64.deb` and `aicx_X.Y.Z-1_arm64.deb`.

musl is not in the public matrix. It must not be advertised until the build
workflow, installer, npm mapping, checksums, signatures, and cold-install smoke
all support it.

## Production Build

After pushing the signed `vX.Y.Z` tag, dispatch the Release workflow with
that tag as its ref and the tag's commit as `source_commit`. Each Linux leg
builds natively on a GitHub-hosted runner of its architecture
(`ubuntu-latest` for x64, `ubuntu-24.04-arm` for arm64):

```bash
TARGET=aarch64-unknown-linux-gnu \
  AICX_RELEASE_BUNDLE_ONLY_BINARIES=1 \
  AICX_RELEASE_SKIP_SIGNING=1 \
  AICX_BUNDLE_FLAVOR=slim \
  AICX_CARGO_BUILD_CMD="cargo zigbuild" \
  AICX_BUILD_TARGET=aarch64-unknown-linux-gnu.2.28 \
  ./tools/release_bundle.sh
```

(x64: the same with `x86_64-unknown-linux-gnu`.) The script normalizes the
target name in the public asset to `x86_64-linux-gnu` / `aarch64-linux-gnu`
and writes the SHA-256 sidecar.
`cargo zigbuild` links against the declared glibc 2.28 floor; before upload,
the workflow extracts both binaries, runs their version commands, and rejects
any imported `GLIBC_*` symbol newer than 2.28.

Each Linux leg also builds a Debian package with a SHA-256 sidecar. Both
formats go into `aicx-release-unsigned`. Download that artifact and sign
the whole set on macOS with `tools/sign_release_assets.sh`. Attach the
signed set to a draft GitHub Release and check it before publishing.
Publishing the draft is irreversible and starts npm publication.
See [Releases and Distribution](RELEASES.md) for the full procedure.

## Local Verification

Build a supported Linux target on a host of the same architecture (for arm64
on Apple Silicon: `docker run --platform linux/arm64 rust:1.95.0-bookworm`,
plus `cmake clang libclang-dev` from apt for the GGUF backend):

```bash
cargo zigbuild --locked --release --target aarch64-unknown-linux-gnu.2.28 \
  --bin aicx --bin aicx-mcp
```

Install the pinned release tool first with
`python3 -m pip install cargo-zigbuild==0.23.0`; that package also supplies the
Zig toolchain used by `cargo zigbuild`.

For a local packaging check, use the same unsigned binary-only mode:

```bash
AICX_RELEASE_SKIP_SIGNING=1 make release-bundle-only-binaries \
  TARGET=x86_64-unknown-linux-gnu \
  CLEAN=0
```

Use the checked workflow output as input to local signing for a public release.

## Cold-Install Gate

Verify an installer from a published tag in a temporary directory.
Replace the example tag with the release being checked.

```bash
tag=v0.17.8
smoke_home="$(mktemp -d)"
curl -fsSL "https://raw.githubusercontent.com/Loctree/aicx/$tag/install.sh" -o "$smoke_home/install.sh"
HOME="$smoke_home" AICX_INSTALL_MODE=release AICX_RELEASE_TAG="$tag" bash "$smoke_home/install.sh"
HOME="$smoke_home" "$smoke_home/.local/bin/aicx" --version
HOME="$smoke_home" "$smoke_home/.local/bin/aicx-mcp" --version
```
