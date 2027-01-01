#!/usr/bin/env bash
set +x
set -euo pipefail

die() {
  printf 'Error: %s\n' "$*" >&2
  exit 1
}

candidate=0
if [[ "${1:-}" == --candidate ]]; then
  candidate=1
  shift
fi
[[ $# == 2 && "$1" != --* ]] || die "usage: sign_release_assets.sh [--candidate] <assets-dir> <out-dir>"

script_dir=$(CDPATH='' cd -- "$(dirname "${BASH_SOURCE[0]}")" && pwd -P)
repo_root=$(cd "$script_dir/.." && pwd)
assets_dir="$1"
out_parent=$(CDPATH='' cd -- "$(dirname -- "$2")" && pwd -P) || die "output parent directory must exist"
out_dir="$out_parent/$(basename -- "$2")"
[[ ! -e "$out_dir" && ! -L "$out_dir" ]] || die "output directory already exists"

require_clean_checkout() {
  local status
  status=$(git -C "$repo_root" status --porcelain=v1 --untracked-files=all --ignore-submodules=none)
  [[ -z "$status" ]] || die "signing requires a clean checkout"
}
require_clean_checkout
commit=$(git -C "$repo_root" rev-parse HEAD)

if [[ -z "${PYTHON:-}" ]]; then
  for interpreter in python3.14 python3.13 python3.12 python3.11 python3; do
    if "$interpreter" -c 'import tomllib' >/dev/null 2>&1; then
      PYTHON="$interpreter"
      break
    fi
  done
fi
[[ -n "${PYTHON:-}" ]] && "$PYTHON" -c 'import tomllib' >/dev/null 2>&1 ||
  die "Python 3.11+ is required (set PYTHON to select an interpreter)"

version=$("$PYTHON" -c 'import sys, tomllib; print(tomllib.load(open(sys.argv[1], "rb"))["package"]["version"])' \
  "$repo_root/Cargo.toml")
[[ "$version" =~ ^[0-9]+[.][0-9]+[.][0-9]+$ ]] || die "Cargo version must look like x.y.z"
if [[ "$candidate" == 0 ]]; then
  tag_commit=$(git -C "$repo_root" rev-parse --verify "refs/tags/v${version}^{commit}" 2>/dev/null) ||
    die "release tag v$version is missing"
  [[ "$commit" == "$tag_commit" ]] || die "HEAD must match release tag v$version"
fi

[[ "$(uname -s)" == Darwin ]] || die "signing requires macOS"
umask 077
staging=$(mktemp -d "$out_parent/.aicx-signing.XXXXXXXX")
trap 'rm -rf -- "$staging"' EXIT
trap 'exit 1' HUP INT TERM
signed="$staging/signed"
mkdir "$signed"

validate_assets() {
  "$PYTHON" - "$1" "$version" "$commit" "$assets_dir" "$staging" "$out_dir" "$script_dir" <<'PY'
import hashlib
import json
import os
from pathlib import Path
import re
import shutil
import stat
import subprocess
import sys
import tarfile
import zipfile

phase, version, commit = sys.argv[1:4]
source, staging, destination, tools = map(Path, sys.argv[4:])
signed = staging / "signed"
prefix = f"aicx-v{version}-"
mac = {
    prefix + target + "-slim.tar.gz": target
    for target in ("aarch64-apple-darwin", "x86_64-apple-darwin")
}
other_archives = {
    prefix + "aarch64-linux-gnu-slim.tar.gz": "aarch64-unknown-linux-gnu",
    prefix + "x86_64-linux-gnu-slim.tar.gz": "x86_64-unknown-linux-gnu",
    prefix + "x86_64-pc-windows-msvc-slim.zip": "x86_64-pc-windows-msvc",
}
debs = {f"aicx_{version}-1_{arch}.deb" for arch in ("amd64", "arm64")}
mac_zips = {name.removesuffix(".tar.gz") + ".zip" for name in mac}


def fail(message):
    raise SystemExit(f"Error: {message}")


def require_files(directory, expected):
    if not directory.is_dir() or directory.is_symlink():
        fail("expected assets in a regular directory")
    entries = list(directory.iterdir())
    if {entry.name for entry in entries} != expected or any(
        entry.is_symlink() or not entry.is_file() for entry in entries
    ):
        fail("expected assets do not match the required regular file set")


def with_checksums(payloads):
    return payloads | {name + ".sha256" for name in payloads}


def verify_checksums(directory, payloads):
    for name in sorted(payloads):
        try:
            checksum = (directory / (name + ".sha256")).read_text(encoding="ascii")
            with (directory / name).open("rb") as stream:
                digest = hashlib.file_digest(stream, "sha256").hexdigest()
        except (OSError, UnicodeError):
            fail(f"could not read checksum or payload for {name}")
        match = re.fullmatch(rf"([0-9a-fA-F]{{64}}) [ *]{re.escape(name)}\n?", checksum)
        if match is None or match[1].lower() != digest:
            fail(f"checksum mismatch for {name}")


def check_manifest(data, name, target):
    manifest = json.loads(data)
    if not isinstance(manifest, dict):
        fail(f"invalid manifest in {name}")
    if manifest.get("commit") != commit:
        fail(f"manifest commit does not match HEAD in {name}")
    if manifest.get("version") != version or manifest.get("target") != target:
        fail(f"manifest version or target mismatch in {name}")


def inspect_archive(directory, name, target):
    if name.endswith(".zip"):
        manifest_path = name.removesuffix(".zip") + "/release-manifest.json"
        with zipfile.ZipFile(directory / name) as archive:
            matches = [item for item in archive.infolist() if item.filename == manifest_path]
            if len(matches) != 1 or stat.S_IFMT(matches[0].external_attr >> 16) not in (0, stat.S_IFREG):
                fail(f"expected a single regular manifest in {name}")
            check_manifest(archive.read(matches[0]), name, target)
        return

    base = name.removesuffix(".tar.gz")
    with tarfile.open(directory / name, "r:gz") as archive:
        entries = archive.getmembers()

        def regular_member(filename):
            matches = [item for item in entries if item.name == f"{base}/{filename}"]
            if len(matches) != 1 or not matches[0].isreg():
                fail(f"expected a single regular {filename} in {name}")
            return archive.extractfile(matches[0])

        with regular_member("release-manifest.json") as manifest:
            check_manifest(manifest.read(), name, target)
        if name in mac:
            prebuilt = staging / target
            prebuilt.mkdir()
            for binary in ("aicx", "aicx-mcp"):
                output = prebuilt / binary
                with regular_member(binary) as stream, output.open("xb") as file:
                    shutil.copyfileobj(stream, file)
                output.chmod(0o755)


if phase == "prepare":
    payloads = mac.keys() | other_archives.keys() | debs
    expected = with_checksums(payloads)
    require_files(source, expected)
    snapshot = staging / "unsigned"
    snapshot.mkdir()
    # Verify and read only this private copy, even if the downloads change.
    for name in sorted(expected):
        try:
            fd = os.open(source / name, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
            with os.fdopen(fd, "rb") as stream:
                info = os.fstat(stream.fileno())
                if not stat.S_ISREG(info.st_mode) or info.st_nlink != 1:
                    fail("expected assets must be regular files without links")
                with (snapshot / name).open("xb") as output:
                    shutil.copyfileobj(stream, output)
        except OSError:
            fail(f"could not stage expected assets ({name})")
    verify_checksums(snapshot, payloads)
    for name, target in (mac | other_archives).items():
        try:
            inspect_archive(snapshot, name, target)
        except (OSError, ValueError, EOFError, tarfile.TarError, zipfile.BadZipFile):
            fail(f"could not read archive or manifest in {name}")
    for name in sorted(with_checksums(other_archives.keys() | debs)):
        (snapshot / name).rename(signed / name)
else:
    payloads = mac_zips | other_archives.keys() | debs
    expected = with_checksums(payloads) | {name + ".asc" for name in payloads}
    expected |= {name.removesuffix(".zip") + ".notary.json" for name in mac_zips}
    expected.add("loctree-release-pubkey.asc")
    require_files(signed, expected)
    verify_checksums(signed, payloads)
    for name in sorted(payloads):
        result = subprocess.run(
            ["gpg", "--batch", "--verify", signed / (name + ".asc"), signed / name],
            stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
        )
        if result.returncode:
            fail(f"signature verification failed for {name}")
    if subprocess.run(
        [sys.executable, "-B", tools / "git-hooks/check_release_privacy.py", "--version", version, signed]
    ).returncode:
        fail("release privacy check failed")

    if os.path.lexists(destination):
        fail("output directory already exists")
    try:
        signed.rename(destination)
    except OSError:
        fail("could not move the verified set into the output directory")
PY
}

validate_assets prepare

[[ -n "${LOCTREE_GPG_KEY_ID:-}" ]] || die "set LOCTREE_GPG_KEY_ID before signing"
passphrase_file="${LOCTREE_GPG_PASSPHRASE_FILE:-$HOME/.keys/.gpg.passphrase}"
[[ -r "$passphrase_file" ]] || die "GPG passphrase file is not readable"
gpg --list-secret-keys "$LOCTREE_GPG_KEY_ID" >/dev/null 2>&1 || die "release GPG secret key is unavailable"

for target in aarch64-apple-darwin x86_64-apple-darwin; do
  AICX_PREBUILT_DIR="$staging/$target" \
    AICX_PRIVATE_KEYCHAIN=1 AICX_BUNDLE_FLAVOR=slim AICX_CLEAN_AFTER_BUILD=0 \
    AICX_RELEASE_BUNDLE_ONLY_BINARIES=0 DRY_RUN=0 PACKAGE_NAME=aicx \
    TARGET="$target" DIST_DIR="$signed" PYTHON="$PYTHON" \
    "$script_dir/release_bundle.sh"
done

for payload in "$signed"/*.tar.gz "$signed"/*-pc-windows-msvc-slim.zip "$signed"/*.deb; do
  gpg --batch --yes --armor --pinentry-mode loopback \
    --passphrase-file "$passphrase_file" \
    --sig-notation "apple-developer-team-id@loctree.io=MW223P3NPX" \
    --sig-notation "release-source@loctree.io=Loctree/aicx" \
    --detach-sign --local-user "$LOCTREE_GPG_KEY_ID" \
    --output "$payload.asc" "$payload" || die "GPG signing failed for $(basename "$payload")"
done

require_clean_checkout
[[ "$(git -C "$repo_root" rev-parse HEAD)" == "$commit" ]] || die "checkout commit changed during signing"
validate_assets final
printf 'Signed release assets are ready in %s\n' "$out_dir"
