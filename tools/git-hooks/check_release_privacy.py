"""Inspect release payloads in memory, without executing or logging their contents."""

import argparse
import gzip
import io
from pathlib import Path
import re
import shutil
import subprocess
import sys
import tarfile
import zipfile

import check_fixture_privacy as guard


PRIVATE_HOST = re.compile(
    r"(?<![\d.])(?:10\.\d{1,3}|192\.168|172\.(?:1[6-9]|2\d|3[01]))"
    r"\.\d{1,3}\.\d{1,3}(?![\d.])"
    r"|\b[\w-]+\.(?:ts\.net|local|lan|internal|home\.arpa)\b"
    r"|\bf[cd][0-9a-f]{2}:[0-9a-f:]*:"
)
# Exact printable DER subject fields (Developer ID common name and organization).
# These are only valid inside the signed Apple executables.
APPLE_SUBJECTS = {
    "de9e90328bae2a8358997d22f757be95aae55715d56e22f28e7ef2bf50100f66",
    "0afcc0429b5aaebbb3bc05d4f485922691fb67d065b914cd0446bf5af2662b8d",
}


def protocol_versions():
    # Preserve the same parser wire identifiers as the Git hook. Never exempt
    # a whole strings line: the linker may pool unrelated literals beside one.
    repo = Path(__file__).resolve().parents[2]
    for path, digest in guard.PROTOCOL_LINES.items():
        for line in (repo / path).read_text(encoding="utf-8").splitlines():
            if guard.digest(line) == digest:
                yield line.split('"')[1]


PROTOCOLS = tuple(protocol_versions())


class PrivacyError(ValueError):
    pass


def check_line(line, *, binary=False, apple=False):
    if apple and guard.digest(line) in APPLE_SUBJECTS:
        return
    if binary:
        for version in PROTOCOLS:
            line = line.replace(version, " ")
        # Rust float formatting source, and adjacent CLI/XDG path fragments.
        line = line.replace("/library/core/src/num/flt2dec/strategy/dragon.rs", " ")
        line = line.replace(".cargo/bin.local/bin", " ")
        # Linux linkers pool the XDG_DATA_HOME and ".local/share" literals.
        line = line.replace("XDG_DATA_HOME.local/share", " ")
        # They also append unreachable!() messages to literals ending in a period.
        line = line.replace(".internal error: entered unreachable code", " ")
    value = guard.normalize(line)
    if "/volumes/" in value or PRIVATE_HOST.search(value) or guard.flagged(line):
        raise PrivacyError("private content")


def check_file(name, data):
    if name.endswith(".gz"):
        data = gzip.decompress(data)
    executable = Path(name).name in {"aicx", "aicx-mcp", "aicx.exe", "aicx-mcp.exe"}
    if not executable and b"\0" not in data:
        for line in data.decode("utf-8", errors="replace").splitlines():
            check_line(line)
        return
    apple = executable and data.startswith(b"\xcf\xfa\xed\xfe")
    # Stdin avoids platform-specific object section selection and temporary
    # extraction paths. Also inspect Unicode strings omitted by ASCII tools.
    output = subprocess.run(["strings", "-a"], input=data, capture_output=True, check=True)
    for line in output.stdout.decode(errors="replace").splitlines():
        check_line(line, binary=True, apple=apple)
    for match in re.finditer(r"[^\x00-\x1f\ufffd]{4,}", data.decode(errors="replace")):
        if not match[0].isascii():
            check_line(match[0], binary=True, apple=apple)
    for match in re.finditer(rb"(?:[ -~]\x00){4,}", data):
        check_line(match[0].decode("utf-16le"), binary=True)


def tar_members(stream):
    with tarfile.open(fileobj=stream, mode="r:*") as archive:
        for member in archive:
            if member.isdir():
                continue
            if not member.isfile():
                raise PrivacyError("unexpected archive link or special file")
            yield member.name, archive.extractfile(member).read()


def deb_tar_stream(path, option, part):
    # Ubuntu handles zstd through dpkg. macOS ships libarchive.
    cmd = (["dpkg-deb", option, path] if shutil.which("dpkg-deb")
           else ["bsdtar", "-xOf", path, part + ".tar.*"])
    result = subprocess.run(cmd, capture_output=True, check=True)
    return io.BytesIO(result.stdout)


def members(path):
    if path.name.endswith(".tar.gz"):
        with path.open("rb") as stream:
            yield from tar_members(stream)
    elif path.suffix == ".zip":
        with zipfile.ZipFile(path) as archive:
            for member in archive.infolist():
                if not member.is_dir():
                    yield member.filename, archive.read(member)
    elif path.suffix == ".deb":
        for option, part in (("--ctrl-tarfile", "control"), ("--fsys-tarfile", "data")):
            yield from tar_members(deb_tar_stream(path, option, part))
    else:
        raise PrivacyError("unsupported payload")


def scan(path):
    count = 0
    binaries = set()
    for count, (name, data) in enumerate(members(path), 1):
        try:
            check_line(name)
            check_file(name, data)
        except ValueError as exc:
            raise PrivacyError(f"member {count} failed privacy check") from exc
        if data:
            binaries.add(Path(name).name.removesuffix(".exe"))
    if not {"aicx", "aicx-mcp"} <= binaries:
        raise PrivacyError("missing executable pair")
    print(f"PASS {path.name} ({count} files)")


def release_payloads(directory, version):
    prefix = f"aicx-v{version}-"
    expected = {prefix + target + "-slim.zip" for target in
                ("aarch64-apple-darwin", "x86_64-apple-darwin", "x86_64-pc-windows-msvc")}
    expected.update(prefix + arch + "-linux-gnu-slim.tar.gz" for arch in ("aarch64", "x86_64"))
    expected.update(f"aicx_{version}-1_{arch}.deb" for arch in ("amd64", "arm64"))
    payloads = sorted(p for p in directory.iterdir() if p.name.endswith((".zip", ".tar.gz", ".deb")))
    if {p.name for p in payloads} != expected:
        raise PrivacyError("expected exactly five release archives and two Debian packages")
    return payloads


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--version", help="require the full release set in a directory")
    parser.add_argument("path", type=Path)
    args = parser.parse_args()
    paths = release_payloads(args.path, args.version) if args.version else [args.path]
    for path in paths:
        scan(path)


if __name__ == "__main__":
    try:
        main()
    except (OSError, ValueError, subprocess.SubprocessError, tarfile.TarError, zipfile.BadZipFile) as exc:
        # Only controlled error messages may enter public build logs.
        print("Release privacy check failed:", str(exc) if isinstance(exc, PrivacyError) else type(exc).__name__,
              file=sys.stderr)
        sys.exit(1)
