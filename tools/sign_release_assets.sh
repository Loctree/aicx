#!/usr/bin/env bash
set +x
set -euo pipefail

readonly RELEASE_KEY_FINGERPRINT=8868139E8A9A2291D067135FB979B60C7079E4D4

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
verification_home=
cleanup() {
  if [[ -n "$verification_home" ]]; then
    if command -v gpgconf >/dev/null 2>&1; then
      gpgconf --homedir "$verification_home" --kill all >/dev/null 2>&1 || true
    fi
    rm -rf -- "$verification_home"
  fi
  rm -rf -- "$staging"
}
trap cleanup EXIT
trap 'exit 1' HUP INT TERM
signed="$staging/signed"
mkdir "$signed"

validate_assets() {
  "$PYTHON" -B - "$1" "$version" "$commit" "$assets_dir" "$staging" "$out_dir" "$script_dir" \
    "$RELEASE_KEY_FINGERPRINT" "$verification_home" <<'PY'
import hashlib
import json
import lzma
import os
from pathlib import Path
import re
import shutil
import stat
import subprocess
import sys
import tarfile
import zipfile
import zlib

phase, version, commit = sys.argv[1:4]
source, staging, destination, tools = map(Path, sys.argv[4:8])
release_key, verification_home = sys.argv[8:]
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
debian_arches = {"amd64": "x86_64", "arm64": "aarch64"}
debs = {f"aicx_{version}-1_{arch}.deb": arch for arch in debian_arches}
mac_zips = {name.removesuffix(".tar.gz") + ".zip" for name in mac}


def fail(message):
    raise SystemExit(f"Error: {message}")


def payload_label(name):
    return f"Debian package {name}" if name in debs else name


def require_files(directory, expected):
    if not directory.is_dir() or directory.is_symlink():
        fail("expected assets in a regular directory")
    entries = list(directory.iterdir())
    if {entry.name for entry in entries} != expected:
        fail("expected assets do not match the required regular file set")
    for entry in entries:
        if entry.is_symlink() or not entry.is_file():
            fail(f"expected assets must be regular files ({payload_label(entry.name)})")


def with_checksums(payloads):
    return payloads | {name + ".sha256" for name in payloads}


def verify_checksums(directory, payloads):
    for name in sorted(payloads):
        try:
            checksum = (directory / (name + ".sha256")).read_text(encoding="ascii")
            with (directory / name).open("rb") as stream:
                digest = hashlib.file_digest(stream, "sha256").hexdigest()
        except (OSError, UnicodeError):
            fail(f"could not read checksum or payload for {payload_label(name)}")
        match = re.fullmatch(rf"([0-9a-fA-F]{{64}}) [ *]{re.escape(name)}\n?", checksum)
        if match is None or match[1].lower() != digest:
            fail(f"checksum mismatch for {payload_label(name)}")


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


class DebianError(ValueError):
    pass


def check_deb_control(control, arch):
    expected = {"package": "aicx", "version": version + "-1", "architecture": arch}
    seen = set()
    field = None
    for line in control.decode("utf-8").strip("\n").split("\n"):
        if line.startswith((" ", "\t")) and field is not None and field not in expected:
            continue
        key, separator, value = line.partition(":")
        if not separator or not re.fullmatch(r"[A-Za-z0-9-]+", key):
            raise DebianError("invalid control field")
        field = key.lower()
        if field in expected:
            if field in seen or value.strip(" \t") != expected[field]:
                raise DebianError("wrong or duplicate control field")
            seen.add(field)
    if seen != expected.keys():
        raise DebianError("missing control field")


def inspect_deb(path, arch, linux_archive):
    from check_release_privacy import deb_tar_stream

    with tarfile.open(fileobj=deb_tar_stream(path, "--ctrl-tarfile", "control")) as control:
        entries = control.getmembers()
        if len(entries) != 1 or entries[0].name != "./control" or not entries[0].isfile():
            raise DebianError("expected only a regular control file")
        check_deb_control(control.extractfile(entries[0]).read(), arch)

    binaries = {"./usr/bin/aicx", "./usr/bin/aicx-mcp"}
    seen = set()
    with tarfile.open(fileobj=deb_tar_stream(path, "--fsys-tarfile", "data")) as data, \
            tarfile.open(linux_archive, "r:gz") as linux:
        for member in data:
            name = member.name
            components = name.split("/")
            if (not name.startswith("./") or name in seen
                    or any(part in {"", ".", ".."} for part in components[1:])):
                raise DebianError("invalid or duplicate data path")
            seen.add(name)
            if member.isdir():
                continue
            if not member.isfile() or not (name in binaries or name.startswith("./usr/share/doc/aicx/")):
                raise DebianError("unexpected data file")
            if name in binaries:
                base = linux_archive.name.removesuffix(".tar.gz")
                matches = [item for item in linux.getmembers() if item.name == f"{base}/{components[-1]}"]
                if len(matches) != 1 or not matches[0].isfile() or matches[0].size != member.size:
                    raise DebianError(f"{components[-1]} does not match the Linux archive")
                with data.extractfile(member) as deb_binary, linux.extractfile(matches[0]) as linux_binary:
                    for block in iter(lambda: deb_binary.read(1024 * 1024), b""):
                        if block != linux_binary.read(len(block)):
                            raise DebianError(f"{components[-1]} does not match the Linux archive")
                binaries.remove(name)
    if binaries:
        raise DebianError("missing binary")


def verify_signatures(payloads):
    gpg = ["gpg", "--no-options", "--homedir", verification_home, "--batch", "--no-auto-key-retrieve"]
    imported = subprocess.run(
        [*gpg, "--import", signed / "loctree-release-pubkey.asc"],
        stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
    )
    if imported.returncode:
        fail("could not import the release public key for signature verification")
    for name in sorted(payloads):
        result = subprocess.run(
            [*gpg, "--status-fd", "1", "--verify", signed / (name + ".asc"), signed / name],
            stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True, errors="replace",
        )
        valid = [fields for line in result.stdout.splitlines()
                 if (fields := line.split())[:2] == ["[GNUPG:]", "VALIDSIG"]]
        if (result.returncode or len(valid) != 1 or len(valid[0]) != 12
                or valid[0][2] != release_key or valid[0][-1] != release_key):
            fail(f"signature verification failed for {name}")


if phase == "prepare":
    sys.path.insert(0, str(tools / "git-hooks"))

    payloads = mac.keys() | other_archives.keys() | debs.keys()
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
                    fail(f"expected assets must be regular files without links ({payload_label(name)})")
                with (snapshot / name).open("xb") as output:
                    shutil.copyfileobj(stream, output)
        except OSError:
            fail(f"could not stage expected assets ({payload_label(name)})")
    verify_checksums(snapshot, payloads)
    for name, target in (mac | other_archives).items():
        try:
            inspect_archive(snapshot, name, target)
        except (OSError, ValueError, EOFError, tarfile.TarError, zipfile.BadZipFile):
            fail(f"could not read archive or manifest in {name}")
    for name, arch in debs.items():
        linux_archive = snapshot / f"{prefix}{debian_arches[arch]}-linux-gnu-slim.tar.gz"
        try:
            inspect_deb(snapshot / name, arch, linux_archive)
        except DebianError as exc:
            fail(f"Debian package {name}: {exc}")
        except (OSError, ValueError, EOFError, tarfile.TarError, subprocess.SubprocessError,
                lzma.LZMAError, zlib.error):
            fail(f"Debian package {name}: unreadable package")
    for name in sorted(with_checksums(other_archives.keys() | debs.keys())):
        (snapshot / name).rename(signed / name)
else:
    payloads = mac_zips | other_archives.keys() | debs.keys()
    expected = with_checksums(payloads) | {name + ".asc" for name in payloads}
    expected |= {name.removesuffix(".zip") + ".notary.json" for name in mac_zips}
    expected.add("loctree-release-pubkey.asc")
    require_files(signed, expected)
    verify_checksums(signed, payloads)
    try:
        verify_signatures(payloads)
    except OSError:
        fail("could not run release signature verification")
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

[[ -n "${LOCTREE_GPG_KEY_ID:-}" ]] || die "set LOCTREE_GPG_KEY_ID to the release key before signing"
key_listing=$(gpg --batch --with-colons --list-secret-keys -- "$LOCTREE_GPG_KEY_ID" 2>/dev/null) ||
  die "release key is unavailable"
printf '%s\n' "$key_listing" | awk -F: -v expected="$RELEASE_KEY_FINGERPRINT" '
  $1 == "sec" { primaries++; primary = 1 }
  $1 == "ssb" { primary = 0 }
  $1 == "fpr" && primary { fingerprint = $10; primary = 0 }
  END { exit !(primaries == 1 && fingerprint == expected) }
' || die "release key does not match the pinned fingerprint"

passphrase_file="${LOCTREE_GPG_PASSPHRASE_FILE:-$HOME/.keys/.gpg.passphrase}"
[[ -r "$passphrase_file" ]] || die "GPG passphrase file is not readable"

for target in aarch64-apple-darwin x86_64-apple-darwin; do
  AICX_PREBUILT_DIR="$staging/$target" \
    AICX_PRIVATE_KEYCHAIN=1 AICX_BUNDLE_FLAVOR=slim AICX_CLEAN_AFTER_BUILD=0 \
    AICX_RELEASE_BUNDLE_ONLY_BINARIES=0 DRY_RUN=0 PACKAGE_NAME=aicx \
    TARGET="$target" DIST_DIR="$signed" PYTHON="$PYTHON" \
    LOCTREE_GPG_KEY_ID="$RELEASE_KEY_FINGERPRINT" \
    "$script_dir/release_bundle.sh"
done

for payload in "$signed"/*.tar.gz "$signed"/*-pc-windows-msvc-slim.zip "$signed"/*.deb; do
  gpg --batch --yes --armor --pinentry-mode loopback \
    --passphrase-file "$passphrase_file" \
    --sig-notation "apple-developer-team-id@loctree.io=MW223P3NPX" \
    --sig-notation "release-source@loctree.io=Loctree/aicx" \
    --detach-sign --local-user "$RELEASE_KEY_FINGERPRINT" \
    --output "$payload.asc" "$payload" || die "GPG signing failed for $(basename "$payload")"
done

require_clean_checkout
[[ "$(git -C "$repo_root" rev-parse HEAD)" == "$commit" ]] || die "checkout commit changed during signing"
verification_home=$(mktemp -d /tmp/aicx-gpg.XXXXXXXX) || die "could not create key directory for signature verification"
validate_assets final
printf 'Signed release assets are ready in %s\n' "$out_dir"
