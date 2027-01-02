"""Offline release gate controls with synthetic archives."""

import contextlib
import gzip
import io
import os
import subprocess
from pathlib import Path
import tarfile
import tempfile
import unittest
from unittest.mock import patch
import zipfile

import check_release_privacy as gate


XDG_LITERAL = "overflowedXDG_DATA_HOME.local/shareXDG_CACHE_HOME.cache"


def tar(files):
    stream = io.BytesIO()
    with tarfile.open(fileobj=stream, mode="w:gz") as archive:
        for name, data in files.items():
            entry = tarfile.TarInfo(name)
            entry.size = len(data)
            archive.addfile(entry, io.BytesIO(data))
    return stream.getvalue()


def deb(control, data):
    archive = b"!<arch>\n"
    for name, payload in (("debian-binary", b"2.0\n"), ("control.tar.gz", tar(control)),
                          ("data.tar.gz", tar(data))):
        archive += f"{name:<16}{0:<12}{0:<6}{0:<6}{100644:<8}{len(payload):<10}`\n".encode()
        archive += payload + b"\n" * (len(payload) % 2)
    return archive


class ReleasePrivacy(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        self.sample = b"/Users/" + b"orchard/work"
        self.pair = {"usr/bin/aicx": b"\x00first", "usr/bin/aicx-mcp": b"\x00second"}

    def test_release_matrix_and_archives(self):
        version = "1.2.3"
        for target in ("aarch64-apple-darwin", "x86_64-apple-darwin", "x86_64-pc-windows-msvc"):
            suffix = ".exe" if "windows" in target else ""
            with zipfile.ZipFile(self.root / f"aicx-v{version}-{target}-slim.zip", "w") as archive:
                for name, data in self.pair.items():
                    archive.writestr(name + suffix, data)
        for cpu in ("aarch64", "x86_64"):
            (self.root / f"aicx-v{version}-{cpu}-linux-gnu-slim.tar.gz").write_bytes(tar(self.pair))
        with self.assertRaises(ValueError):
            gate.release_payloads(self.root, version)
        for cpu in ("arm64", "amd64"):
            (self.root / f"aicx_{version}-1_{cpu}.deb").write_bytes(deb({"control": b"ok"}, self.pair))
        paths = gate.release_payloads(self.root, version)
        self.assertEqual(len(paths), 7)
        with contextlib.redirect_stdout(io.StringIO()):
            for path in paths:
                gate.scan(path)
        (self.root / "unexpected.zip").touch()
        with self.assertRaises(ValueError):
            gate.release_payloads(self.root, version)

    def test_rejects_bad_binary_text_and_member_names(self):
        path = self.root / "test.zip"
        for name, value in [("usr/bin/aicx", b"\x00" + self.sample),
                            ("usr/bin/aicx-mcp", self.sample.decode().encode("utf-16le")),
                            ("README", self.sample), (self.sample.decode(), b"hello")]:
            with zipfile.ZipFile(path, "w") as archive:
                for key, data in {**self.pair, name: value}.items():
                    archive.writestr(key, data)
            with self.assertRaises(gate.PrivacyError) as failure:
                gate.scan(path)
            self.assertNotIn("orchard", str(failure.exception))

    def test_debian_control_and_compressed_docs(self):
        path = self.root / "test.deb"
        for value in (deb({"control": self.sample}, self.pair),
                      deb({"control": b"ok"}, {**self.pair, "doc.gz": gzip.compress(self.sample)})):
            path.write_bytes(value)
            with self.assertRaises(gate.PrivacyError):
                gate.scan(path)

    def test_bundler_preserves_flags_and_maps_build_roots(self):
        # Capture the actual command environment without building or signing.
        repo = Path(__file__).resolve().parents[2]
        stub = self.root / "probe"
        stub.write_text('#!/bin/sh\nprintf "%s\\n" "$RUSTFLAGS" "$CFLAGS" "$CXXFLAGS" "$CARGO_ENCODED_RUSTFLAGS" > "$CAPTURE"\nexit 42\n')
        stub.chmod(0o755)
        rustc = self.root / "rustc"
        rustc.write_text('#!/bin/sh\necho /toolchain\n')
        rustc.chmod(0o755)
        capture = self.root / "flags"
        env = dict(os.environ, CAPTURE=str(capture), DIST_DIR=str(self.root),
                   AICX_RELEASE_BUNDLE_ONLY_BINARIES="1", AICX_PRIVATE_KEYCHAIN="1",
                   AICX_CARGO_BUILD_CMD="probe", TARGET="x86_64-unknown-linux-gnu",
                   PATH=str(self.root) + os.pathsep + os.environ["PATH"],
                   RUSTFLAGS="-C debuginfo=1", CFLAGS="-O1", CXXFLAGS="-O2",
                   CARGO_TARGET_DIR=str(self.root / "custom"))
        env.pop("CARGO_ENCODED_RUSTFLAGS", None)
        for spaced in (False, True):
            if spaced:
                env["CARGO_TARGET_DIR"] += " target"
            result = subprocess.run(["bash", "tools/release_bundle.sh"], env=env, cwd=repo,
                                    capture_output=True)
            self.assertEqual(result.returncode, 42, result.stderr)
            rust, c, cxx, *encoded = capture.read_text().rstrip().split("\n")
            if encoded:
                rust = encoded[0].replace("\x1f", " ")
            self.assertTrue(rust.startswith("-C debuginfo=1 "))
            self.assertTrue(c.startswith("-O1 "))
            self.assertTrue(cxx.startswith("-O2 "))
            for dest in ("builder", "source", "cargo", "rust", "build"):
                for value in (rust, c, cxx):
                    self.assertIn("=/" + dest, value)
            self.assertIn("--remap-path-prefix=" + env["CARGO_TARGET_DIR"] + "=/build", rust)

    def test_policy_and_network(self):
        gate.check_line("/home/user/repo")
        for text in ["/Volumes/Example", r"C:\Users" + r"\guest\work", "file:///home" + "%2Fguest",
                     "host.example.ts.net", "printer.local", "10.0.5.6", "172.20.1.1",
                     "192.168.3.4", "100." + "70.1.2", "fd00::1"]:
            with self.assertRaises(gate.PrivacyError):
                gate.check_line(text)
        with patch.object(gate.guard, "RESTRICTED", {gate.guard.digest("orchard")}):
            for version in gate.PROTOCOLS:
                gate.check_line(version, binary=True)
                with self.assertRaises(gate.PrivacyError):
                    gate.check_line(version + " orchard", binary=True)
        with patch.object(gate.subprocess, "run", side_effect=OSError):
            with self.assertRaises(OSError):
                gate.check_file("aicx", b"\x00")

    def assert_executable_rejected(self, line):
        with self.assertRaises(gate.PrivacyError):
            gate.check_line(line, binary=True)
        with self.assertRaises(gate.PrivacyError):
            gate.check_file("aicx", b"\x00" + line.encode() + b"\x00")

    def assert_concat_variants_rejected(self, kind, secret, *, before_sep="", after_sep=""):
        variants = (
            ("before", f"{secret} {XDG_LITERAL}"),
            ("after", f"{XDG_LITERAL} {secret}"),
            ("attached_before", f"{secret}{before_sep}{XDG_LITERAL}"),
            ("attached_after", f"{XDG_LITERAL}{after_sep}{secret}"),
        )
        for placement, line in variants:
            with self.subTest(kind=kind, placement=placement):
                self.assert_executable_rejected(line)

    def test_allows_xdg_literal_concat_in_executable(self):
        gate.check_line(XDG_LITERAL, binary=True)
        gate.check_file("aicx", b"\x00" + XDG_LITERAL.encode() + b"\x00")

    def test_rejects_xdg_literal_concat_with_private_content(self):
        for kind, secret, before_sep in (
            ("home", "/Users/" + "orchard/work", ""),
            ("host", "printer.local", ":"),
            ("ip", "10.0.5.6", ""),
            ("volumes", "/Volumes/Example", ""),
        ):
            self.assert_concat_variants_rejected(kind, secret, before_sep=before_sep)
        with patch.object(gate.guard, "RESTRICTED", {gate.guard.digest("orchard")}):
            self.assert_concat_variants_rejected("restricted", "orchard", before_sep=":", after_sep=":")

    def test_rejects_local_hostnames_in_executable(self):
        for host in (
            "printer.local",
            "xdg-data-home.local",
            "XDG_DATA_HOME.local",
            "XDG_DATA_HOME.local/bin",
            "overflowedXDG_DATA_HOME.local",
        ):
            with self.subTest(host=host):
                self.assert_executable_rejected(host)

    def test_rejects_xdg_literal_concat_in_text_file(self):
        with self.assertRaises(gate.PrivacyError):
            gate.check_line(XDG_LITERAL)
        with self.assertRaises(gate.PrivacyError):
            gate.check_file("README.md", XDG_LITERAL.encode())

    def test_allows_pooled_unreachable_message_in_executable(self):
        # Linkers place this standard library message right after any literal
        # that ends with a period, which then reads like an ".internal" host.
        message = "internal error: entered unreachable code"
        for before in ("but it is being shutdown.", "instead of blocking on it.",
                       "blocking task ran twice.", "on the router."):
            with self.subTest(before=before):
                gate.check_line(before + message, binary=True)
                gate.check_file("aicx", b"\x00" + (before + message).encode() + b"\x00")
                with self.assertRaises(gate.PrivacyError):
                    gate.check_line(before + message)

    def test_rejects_private_content_beside_unreachable_message(self):
        message = "internal error: entered unreachable code"
        for line in (
            "/Users/" + "orchard/work." + message,
            message + ": /Volumes/Example",
            "printer.internal " + message,
            "printer.internal." + message,
            message + " printer.internal",
            "printer.internal",
            "printer.internal error",
            "10.0.5.6 " + message,
        ):
            with self.subTest(line=line):
                self.assert_executable_rejected(line)
        with patch.object(gate.guard, "RESTRICTED", {gate.guard.digest("orchard")}):
            self.assert_executable_rejected("orchard." + message)


if __name__ == "__main__":
    unittest.main()
