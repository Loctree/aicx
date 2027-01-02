#!/usr/bin/env python3
"""Contract of the split release: hosted runners build, a signing Mac signs.

Two halves. The workflow half keeps signing material and write access out of
release.yml. The script half runs tools/sign_release_assets.sh against made-up
assets, with stand-ins for every Apple and GnuPG tool, so it needs no keys.
"""

import hashlib
import io
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
import tarfile
import tempfile
import tomllib
import unittest
import zipfile


ROOT = Path(__file__).resolve().parents[1]
RELEASE = ROOT / ".github/workflows/release.yml"
NPM = ROOT / ".github/workflows/npm-publish.yml"
VERSION = tomllib.loads((ROOT / "Cargo.toml").read_text(encoding="utf-8"))["package"]["version"]
MAC = ("aarch64-apple-darwin", "x86_64-apple-darwin")
UNTOUCHED = (
    f"aicx-v{VERSION}-aarch64-linux-gnu-slim.tar.gz",
    f"aicx-v{VERSION}-x86_64-linux-gnu-slim.tar.gz",
    f"aicx-v{VERSION}-x86_64-pc-windows-msvc-slim.zip",
    f"aicx_{VERSION}-1_amd64.deb",
    f"aicx_{VERSION}-1_arm64.deb",
)
MAC_ZIPS = tuple(f"aicx-v{VERSION}-{target}-slim.zip" for target in MAC)
NOTARY = tuple(f"aicx-v{VERSION}-{target}-slim.notary.json" for target in MAC)
# The key that signed every earlier release. Users may have pinned it.
RELEASE_KEY = "8868139E8A9A2291D067135FB979B60C7079E4D4"
# The exact set users already know from earlier releases.
PUBLISHED = {
    "loctree-release-pubkey.asc", *NOTARY,
    *(name + suffix for name in UNTOUCHED + MAC_ZIPS for suffix in ("", ".sha256", ".asc")),
}


def job(workflow, name):
    """Return the text of one top-level job."""
    match = re.search(rf"^  {re.escape(name)}:\n(.*?)(?=^  [\w-]+:\n|\Z)", workflow, re.M | re.S)
    if not match:
        raise AssertionError(f"job {name} is missing")
    return match[1]


def code(workflow):
    """Drop comment lines, so prose about signing does not count as signing."""
    return "\n".join(x for x in workflow.splitlines() if not x.lstrip().startswith("#"))


class Workflow(unittest.TestCase):
    def assertIn(self, word, text, message=None):
        self.assertTrue(word in text, message or f"missing: {word}")

    def assertNotIn(self, word, text, message=None):
        self.assertFalse(word in text, message or f"not allowed: {word}")

    def setUp(self):
        self.release = code(RELEASE.read_text(encoding="utf-8"))
        self.npm = code(NPM.read_text(encoding="utf-8"))
        self.triggers = self.release.split("\non:\n", 1)[1].split("\npermissions:", 1)[0]

    def test_no_signing_material_or_write_access(self):
        for word in ("secrets.", "secrets:", "contents: write", "codesign", "notarytool", "gpg ",
                     ".p12", "/.keys", "gh release create", "gh release upload", "gh release edit"):
            self.assertNotIn(word, self.release)
        self.assertIn("permissions:\n  contents: read\n", self.release)

    def test_starts_by_hand_or_after_publication_only(self):
        self.assertNotIn("push:", self.triggers)
        self.assertNotIn("pull_request", self.triggers)
        for name in ("version:", "source_commit:", "candidate:"):
            self.assertIn(name, self.triggers)
        self.assertRegex(self.triggers, r"release:\n    types: \[published\]")

    def test_publication_runs_npm_and_nothing_else(self):
        for name in re.findall(r"^  ([\w-]+):\n", self.release.split("\njobs:\n", 1)[1], re.M):
            event = "release" if name == "npm-publish" else "workflow_dispatch"
            self.assertIn(f"if: github.event_name == '{event}'", job(self.release, name), name)
        publish = job(self.release, "npm-publish")
        self.assertIn("uses: ./.github/workflows/npm-publish.yml", publish)
        self.assertIn("id-token: write", publish)
        # npm would offer a prerelease to everybody as the latest version.
        self.assertIn("!github.event.release.prerelease", publish)
        # needs: on a job skipped by a release event would skip npm as well.
        self.assertNotIn("needs:", publish)

    def test_one_automatic_npm_entry(self):
        # npm trusts the workflow file that starts the run. Two automatic
        # entries would race for the same version.
        triggers = self.npm.split("\non:\n", 1)[1].split("\npermissions:", 1)[0]
        self.assertNotIn("release:", triggers)
        self.assertIn("workflow_call:", triggers)
        self.assertIn("workflow_dispatch:", triggers)
        self.assertIn("gpg", self.npm)

    def test_builds_the_requested_commit(self):
        for name in ("verify", "build"):
            self.assertIn("SOURCE_COMMIT", job(self.release, name))
        self.assertIn("refs/tags/v", job(self.release, "verify"))

    def test_checked_set_is_one_artifact(self):
        bundle = job(self.release, "bundle")
        self.assertIn("needs: [verify, build]", bundle)
        self.assertIn("check_release_privacy.py", bundle)
        self.assertLess(bundle.index("check_release_privacy.py"), bundle.index("upload-artifact"))
        self.assertIn("aicx-release-unsigned", bundle)
        self.assertIn('AICX_RELEASE_SKIP_SIGNING: "1"', job(self.release, "build"))


@unittest.skipIf(os.name == "nt", "the signing script runs on macOS")
class Signing(unittest.TestCase):
    def setUp(self):
        self.tmp = Path(tempfile.mkdtemp(prefix="aicx-signing-")).resolve()
        self.addCleanup(shutil.rmtree, self.tmp)
        self.repo = self.tmp / "repo"
        self.copy_repo()
        self.bin = self.tmp / "bin"
        self.log = self.tmp / "calls.log"
        self.log.touch()
        self.stubs()
        self.keys()
        self.assets = self.tmp / "in"
        self.assets.mkdir()
        self.out = self.tmp / "out"
        self.make_assets(self.commit)

    def git(self, *args):
        return subprocess.run(["git", "-C", self.repo, "-c", "user.name=t", "-c", "user.email=t@example.com",
                               "-c", "commit.gpgsign=false", "-c", "tag.gpgsign=false",
                               "-c", "core.hooksPath=/dev/null", *args],
                              check=True, capture_output=True, text=True).stdout.strip()

    def copy_repo(self):
        shutil.copytree(ROOT / "tools", self.repo / "tools", ignore=shutil.ignore_patterns("__pycache__"))
        sys.path.insert(0, str(ROOT / "tools/git-hooks"))
        import check_fixture_privacy
        for name in ("Cargo.toml", "LICENSE", "README.md", "install.sh", "docs/COMMANDS.md",
                     "docs/RELEASES.md", *check_fixture_privacy.PROTOCOL_LINES):
            (self.repo / name).parent.mkdir(parents=True, exist_ok=True)
            shutil.copy2(ROOT / name, self.repo / name)
        self.git("init", "-q")
        self.git("add", "-A")
        self.git("commit", "-q", "-m", "x")
        self.git("tag", f"v{VERSION}")
        self.commit = self.git("rev-parse", "HEAD")

    def stubs(self):
        self.bin.mkdir()
        python = sys.executable
        sh = "#!/bin/bash\n" + f'echo "$(basename "$0") $*" >> "{self.log}"\n'
        py = (f"#!{python}\nimport sys,os,pathlib,io,json,tarfile,zipfile\na=sys.argv[1:]\n"
              f"open({str(self.log)!r},'a').write(os.path.basename(sys.argv[0])+' '+' '.join(a)+'\\n')\n")
        scripts = {
            "uname": '#!/bin/bash\n[ "$1" = -s ] && echo Darwin || echo arm64\n',
            "launchctl": "#!/bin/bash\necho Aqua\n",
            # Signing must reuse the checked binaries. Any compiler call fails.
            "cargo": sh + "exit 97\n",
            "rustc": sh + "exit 97\n",
            "security": sh + 'case "$1" in create-keychain) : > "${@: -1}";; delete-keychain) rm -f "$2";;\n'
                             'find-identity) echo "  1) ' + "A" * 40 + ' \\"Test Identity\\"";; esac\n',
            "codesign": py + "if '--sign' in a:\n open(a[-1],'ab').write(b'SIGNED')\n",
            "ditto": py + "src=pathlib.Path(a[-2])\n"
                          "with zipfile.ZipFile(a[-1],'w') as z:\n"
                          " for f in sorted(src.rglob('*')):\n"
                          "  if f.is_file(): z.write(f,f.relative_to(src.parent))\n",
            "xcrun": py + "print(json.dumps({'id':'submission-1','status':os.environ.get('TEST_NOTARY','Accepted')}))\n",
            # The signature names its key and the digest of the file at the time of signing.
            # Verification works only in a key directory holding just the exported key.
            "gpg": py + "import hashlib\nh=lambda p:hashlib.sha256(open(p,'rb').read()).hexdigest()\n"
                        "key=os.environ.get('TEST_KEY'," + repr(RELEASE_KEY) + ")\n"
                        "signer=os.environ.get('TEST_SIGNER',key)\n"
                        "home=a[a.index('--homedir')+1] if '--homedir' in a else os.environ.get('GNUPGHOME','')\n"
                        "known=pathlib.Path(home or '/nonexistent','imported')\n"
                        "if '--detach-sign' in a:\n"
                        " out=a[a.index('--output')+1] if '--output' in a else a[-1]+'.asc'\n"
                        " open(out,'w').write(signer+' '+h(a[-1]))\n"
                        "elif '--import' in a: known.write_text(open(a[-1]).read().split()[-1])\n"
                        "elif '--verify' in a:\n"
                        " who,digest=open(a[-2]).read().split()\n"
                        " if not known.exists() or known.read_text()!=who or digest!=h(a[-1]): sys.exit(1)\n"
                        " if '--status-fd' in a: print(f'[GNUPG:] VALIDSIG {who} 2027-01-01 1 0 4 0 1 10 00 {who}')\n"
                        "elif '--export' in a: print('PUBLIC KEY '+key)\n"
                        "elif '--list-secret-keys' in a or '-K' in a:\n"
                        " print('sec:u:4096:1:'+key[-16:]+':1:::u:::scESC:::+:::23::0:\\nfpr:::::::::'+key+':')\n",
            # A test .deb is a zip holding its two tar parts.
            "dpkg-deb": py + "part={'--ctrl-tarfile':'control','--fsys-tarfile':'data'}[a[0]]\n"
                             "sys.stdout.buffer.write(zipfile.ZipFile(a[-1]).read(part))\n",
        }
        for name, text in scripts.items():
            path = self.bin / name
            path.write_text(text)
            path.chmod(0o755)

    def keys(self):
        self.key_dir = self.tmp / "keys"
        self.key_dir.mkdir()
        for name, text in {"signing-identity.txt": "Test Identity", "Certificates.p12": "x",
                           "cert_password.txt": "cert-password", ".gpg.passphrase": "phrase",
                           ".notary.env": "NOTARY_APPLE_ID=a\nNOTARY_TEAM_ID=t\nNOTARY_PASSWORD=notary-password\n"
                           }.items():
            (self.key_dir / name).write_text(text)

    def archive_files(self, target, commit, exe=""):
        manifest = {"source": "Loctree/aicx", "version": VERSION, "target": target, "flavor": "slim",
                    "commit": commit, "short_commit": commit[:12], "signed": False, "notarized": False}
        return {"aicx" + exe: f"program one {target}\0".encode(),
                "aicx-mcp" + exe: f"program two {target}\0".encode(),
                "release-manifest.json": json.dumps(manifest).encode(), "LICENSE": b"text\n"}

    def write(self, name, data):
        (self.assets / name).write_bytes(data)
        (self.assets / (name + ".sha256")).write_text(f"{hashlib.sha256(data).hexdigest()}  {name}\n")

    def tar(self, files, prefix="", gz=True):
        buffer = io.BytesIO()
        with tarfile.open(fileobj=buffer, mode="w:gz" if gz else "w") as archive:
            for name, data in files.items():
                info = tarfile.TarInfo(prefix + name)
                info.size, info.mode = len(data), 0o755
                archive.addfile(info, io.BytesIO(data))
        return buffer.getvalue()

    def make_assets(self, commit):
        for target in MAC:
            base = f"aicx-v{VERSION}-{target}-slim"
            self.write(base + ".tar.gz", self.tar(self.archive_files(target, commit), base + "/"))
        for arch in ("aarch64", "x86_64"):
            base = f"aicx-v{VERSION}-{arch}-linux-gnu-slim"
            files = self.archive_files(f"{arch}-unknown-linux-gnu", commit)
            self.write(base + ".tar.gz", self.tar(files, base + "/"))
        base = f"aicx-v{VERSION}-x86_64-pc-windows-msvc-slim"
        buffer = io.BytesIO()
        with zipfile.ZipFile(buffer, "w") as archive:
            for name, data in self.archive_files("x86_64-pc-windows-msvc", commit, ".exe").items():
                archive.writestr(f"{base}/{name}", data)
        self.write(base + ".zip", buffer.getvalue())
        for arch in ("amd64", "arm64"):
            self.make_deb(arch)

    def make_deb(self, arch, **changes):
        """Write a .deb with the binaries of the matching Linux archive, unless changed."""
        target = {"amd64": "x86_64", "arm64": "aarch64"}[arch] + "-unknown-linux-gnu"
        files = self.archive_files(target, self.commit)
        control = {"Package": "aicx", "Version": f"{VERSION}-1", "Architecture": arch,
                   **changes.get("control", {})}
        data = {"./usr/bin/" + name: files[name] for name in ("aicx", "aicx-mcp")}
        data.update(changes.get("data", {}))
        text = "".join(f"{key}: {value}\n" for key, value in control.items()).encode()
        buffer = io.BytesIO()
        with zipfile.ZipFile(buffer, "w") as archive:
            archive.writestr("control", self.tar({"./control": text}, gz=False))
            archive.writestr("data", self.tar(data, gz=False))
        self.write(f"aicx_{VERSION}-1_{arch}.deb", buffer.getvalue())

    def run_script(self, *flags, **extra):
        env = {**os.environ, "PATH": f"{self.bin}{os.pathsep}{os.environ['PATH']}", "HOME": str(self.tmp),
               "KEYS": str(self.key_dir), "LOCTREE_GPG_KEY_ID": "TESTKEY", "PYTHON": sys.executable,
               "LOCTREE_GPG_PASSPHRASE_FILE": str(self.key_dir / ".gpg.passphrase"), **extra}
        for name in ("CARGO_TARGET_DIR", "DIST_DIR", "TARGET", "FEATURES", "NATIVE", "DRY_RUN",
                     "NOTARY_PROFILE", "AICX_NOTARY_PROFILE", "NOTARY_KEYCHAIN_PROFILE"):
            env.pop(name, None)
        return subprocess.run(["bash", str(self.repo / "tools/sign_release_assets.sh"), *flags,
                               str(self.assets), str(self.out)], env=env, cwd=self.tmp,
                              capture_output=True, text=True)

    def refuse(self, reason, *flags, **extra):
        result = self.run_script(*flags, **extra)
        self.assertNotEqual(result.returncode, 0, result.stdout)
        # Name the reason, so an unrelated crash does not pass as a refusal.
        self.assertRegex(result.stderr, "(?i)" + reason)
        # A refused run must not leave something that looks ready to upload.
        self.assertFalse(self.out.exists(), result.stderr)
        return result

    def test_complete_signed_set(self):
        result = self.run_script()
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual({p.name for p in self.out.iterdir()}, PUBLISHED)
        for name in UNTOUCHED:
            for suffix in ("", ".sha256"):
                self.assertEqual((self.out / (name + suffix)).read_bytes(),
                                 (self.assets / (name + suffix)).read_bytes(), name)
        for name in UNTOUCHED + MAC_ZIPS:
            digest = hashlib.sha256((self.out / name).read_bytes()).hexdigest()
            self.assertEqual((self.out / (name + ".sha256")).read_text().split(), [digest, name])
            self.assertEqual((self.out / (name + ".asc")).read_text(), f"{RELEASE_KEY} {digest}")
        for target in MAC:
            base = f"aicx-v{VERSION}-{target}-slim"
            with zipfile.ZipFile(self.out / (base + ".zip")) as archive:
                self.assertEqual(archive.read(f"{base}/aicx"), f"program one {target}\0SIGNED".encode())
                self.assertEqual(archive.read(f"{base}/aicx-mcp"), f"program two {target}\0SIGNED".encode())
                manifest = json.loads(archive.read(f"{base}/release-manifest.json"))
            self.assertEqual((manifest["commit"], manifest["target"], manifest["signed"], manifest["notarized"]),
                             (self.commit, target, True, True))
        calls = self.log.read_text()
        self.assertNotRegex(calls, r"(?m)^(cargo|rustc) ")
        # The login keychain and its search list stay as they were.
        self.assertNotIn("default-keychain", calls)
        self.assertNotIn("list-keychains", calls)
        signed = [x for x in calls.splitlines() if x.startswith("gpg ") and "--detach-sign" in x]
        self.assertEqual(len(signed), 7)
        for line in signed:
            self.assertIn("--armor", line)
            self.assertIn("apple-developer-team-id@loctree.io=MW223P3NPX", line)
            self.assertIn("release-source@loctree.io=Loctree/aicx", line)
        for secret in ("cert-password", "notary-password", "phrase\n"):
            self.assertNotIn(secret, result.stdout + result.stderr)

    def test_rejected_notarization(self):
        result = self.refuse("notariz", TEST_NOTARY="Invalid")
        # Needed to ask Apple for the reason, and lost with the staging directory.
        self.assertIn("submission-1", result.stderr)
        self.assertIn("Invalid", result.stderr)

    def test_other_key_signs_nothing(self):
        self.refuse("release key", TEST_KEY="F" * 40)
        self.assertNotRegex(self.log.read_text(), r"(?m)^(codesign|xcrun) |--detach-sign")

    def test_signature_by_another_key(self):
        self.refuse("signature", TEST_SIGNER="F" * 40)

    def test_debian_package_must_match_its_archive(self):
        changes = (
            {"data": {"./usr/bin/aicx": b"another program\0"}},
            {"data": {"./usr/bin/aicx-mcp": b"another program\0"}},
            {"data": {"./usr/bin/extra": b"program\0"}},
            {"control": {"Version": "0.0.1-1"}},
            {"control": {"Architecture": "all"}},
            {"control": {"Package": "other"}},
        )
        for arch in ("amd64", "arm64"):
            for change in changes:
                with self.subTest(arch=arch, change=change):
                    self.make_deb(arch, **change)
                    self.refuse("debian package")
            self.make_deb(arch)

    def test_changed_asset(self):
        for name in (UNTOUCHED[0], f"aicx-v{VERSION}-{MAC[0]}-slim.tar.gz"):
            with self.subTest(name):
                original = (self.assets / name).read_bytes()
                (self.assets / name).write_bytes(original + b"x")
                self.refuse("checksum")
                (self.assets / name).write_bytes(original)

    def test_incomplete_or_larger_set(self):
        missing = self.assets / UNTOUCHED[3]
        data = missing.read_bytes()
        missing.unlink()
        self.refuse("expected assets")
        missing.write_bytes(data)
        (self.assets / "extra.zip").write_bytes(b"x")
        self.refuse("expected assets")

    def test_other_commit(self):
        self.make_assets("b" * 40)
        self.refuse("commit")

    def test_untagged_commit_needs_candidate(self):
        self.git("tag", "-d", f"v{VERSION}")
        self.refuse("tag")
        result = self.run_script("--candidate")
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual({p.name for p in self.out.iterdir()}, PUBLISHED)

    def test_dirty_checkout(self):
        (self.repo / "README.md").write_text("changed\n")
        self.refuse("clean", "--candidate")

    def test_existing_output_is_kept(self):
        self.out.mkdir()
        (self.out / "keep").write_text("x")
        self.assertNotEqual(self.run_script().returncode, 0)
        self.assertEqual([p.name for p in self.out.iterdir()], ["keep"])

    def test_private_content(self):
        base = f"aicx-v{VERSION}-{MAC[0]}-slim"
        files = self.archive_files(MAC[0], self.commit)
        files["aicx"] += b"/Volumes/private-disk/project\0"
        self.write(base + ".tar.gz", self.tar(files, base + "/"))
        self.refuse("privacy")


if __name__ == "__main__":
    unittest.main()
