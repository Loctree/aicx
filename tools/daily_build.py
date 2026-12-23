#!/usr/bin/env python3
"""Build a notarized main snapshot without using the operator's working tree."""

import datetime as dt
import fcntl
import hashlib
import json
import os
from pathlib import Path
import re
import shutil
import subprocess as sp
import sys
import tempfile
import time
import traceback

HOME = Path.home()
ROOT = Path(__file__).resolve().parents[1]
VOLUME = Path("/Volumes/DragonTimeMachine")
CACHE = VOLUME / "build-cache/aicx-daily"
CLOUD = HOME / "Library/Mobile Documents/com~apple~CloudDocs"
PRODUCT = CLOUD / "_RELEASES/AICX"
DAILY = PRODUCT / "daily"
STATE = HOME / "Library/Application Support/Loctree/aicx-daily"
LOG = HOME / "Library/Logs/aicx-daily.log"
START = """1. Rozpakuj ZIP i otwórz rozpakowany folder w Terminalu.
2. Uruchom ./aicx dashboard --serve --no-open i pozostaw Terminal otwarty.
3. Otwórz panel w przeglądarce pod adresem http://127.0.0.1:9478/
"""


def output(*args, **kwargs):
    return sp.check_output(args, text=True, **kwargs).strip()


def digest(path):
    with path.open("rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()


def audit(start):
    rows = output(
        "/usr/bin/log",
        "show",
        "--info",
        "--debug",
        "--style",
        "ndjson",
        "--start",
        start,
        "--predicate",
        'process == "securityd" AND eventMessage CONTAINS[c] "displaying keychain prompt"',
    )
    events = [json.loads(line) for line in rows.splitlines()]
    if not events or not events[-1].get("finished"):
        raise RuntimeError("Incomplete securityd log query")
    count = events[-1]["count"]
    print(f"securityd displaying keychain prompt since {start}: {count}")
    if count:
        raise RuntimeError("Keychain prompt detected")


def verify(archive, sha, work):
    target = work / "verify"
    sp.run(["ditto", "-x", "-k", archive, target], check=True)
    (bundle,) = target.iterdir()
    manifest = json.loads((bundle / "release-manifest.json").read_text())
    if manifest["commit"] != sha:
        raise RuntimeError("Unexpected archive commit")
    home = work / "home"
    home.mkdir()
    for name in ("aicx", "aicx-mcp"):
        binary = bundle / name
        sp.run(["lipo", "-verify_arch", "arm64", binary], check=True)
        sp.run(
            [
                "codesign",
                "--verify",
                "--strict",
                "-R=notarized",
                "--check-notarization",
                binary,
            ],
            check=True,
        )
        version = output(
            binary,
            "--version",
            env={"HOME": str(home), "AICX_HOME": str(home / ".aicx")},
        )
        print(version)
        if f"{manifest['version']}+g{sha[:8]}" not in version or "dirty" in version:
            raise RuntimeError("Unexpected binary version")
    return manifest["version"]


def publish(archive, sha, version, history):
    stamp = dt.datetime.now(dt.timezone.utc).strftime("%Y%m%dT%H%M%SZ")
    name = f"aicx-v{version}-{stamp}-{sha[:12]}-arm64.zip"
    checksum = digest(archive)
    # Stage outside iCloud on its local filesystem. Rename only complete files.
    with tempfile.TemporaryDirectory(dir=STATE) as folder:
        stage = Path(folder)
        shutil.copyfile(archive, stage / name)
        if digest(stage / name) != checksum:
            raise RuntimeError("Staging checksum mismatch")
        (stage / (name + ".sha256")).write_text(f"{checksum}  {name}\n")
        (stage / "START.txt").write_text(START)
        DAILY.mkdir(exist_ok=True)
        if DAILY.stat().st_dev != stage.stat().st_dev:
            raise RuntimeError("Cannot publish by atomic rename across filesystems")
        files = [stage / "START.txt", stage / (name + ".sha256"), stage / name]
        if (DAILY / "START.txt").exists() and (
            DAILY / "START.txt"
        ).read_text() == START:
            files.pop(0)
        for file in files:
            if os.path.lexists(DAILY / file.name):
                raise FileExistsError(file.name)
        moved = []
        try:
            for file in files:
                dest = DAILY / file.name
                sp.run(["/bin/mv", "-n", file, dest], check=True)
                if file.exists():
                    raise FileExistsError(dest)
                moved.append(dest)
            if digest(DAILY / name) != checksum:
                raise RuntimeError("Published checksum mismatch")
            history.insert(0, {"name": name, "sha": sha, "checksum": checksum})
            save(history)
        except Exception:
            for file in reversed(moved):
                file.unlink(missing_ok=True)
            raise
    print(DAILY / name, checksum, archive.stat().st_size, "bytes")
    # Local receipts are the ownership boundary. Preserve edited or foreign files.
    for old in history[3:]:
        base = old["name"]
        if not re.fullmatch(
            r"aicx-v[\w.+-]+-\d{8}T\d{6}Z-[a-f0-9]{12}-arm64\.zip", base
        ):
            raise ValueError("Invalid daily receipt")
        path = DAILY / base
        side = DAILY / (base + ".sha256")
        if path.is_file() and not path.is_symlink() and digest(path) == old["checksum"]:
            path.unlink()
        if (
            side.is_file()
            and not side.is_symlink()
            and side.read_text() == f"{old['checksum']}  {base}\n"
        ):
            side.unlink()
    save(history[:3])
    return DAILY / name


def save(history):
    tmp = STATE / "history.tmp"
    tmp.write_text(json.dumps(history))
    tmp.replace(STATE / "history.json")


def keychains():
    return tuple(
        output("security", cmd, "-d", "user")
        for cmd in ("default-keychain", "list-keychains")
    )


def build(start):
    if (
        any(p.is_symlink() for p in (CLOUD / "_RELEASES", PRODUCT, DAILY))
        or not PRODUCT.is_dir()
    ):
        raise RuntimeError("Expected real iCloud _RELEASES/AICX directory")
    origin = output("git", "-C", ROOT, "remote", "get-url", "origin")
    if origin not in (
        "https://github.com/Loctree/aicx.git",
        "git@github.com:Loctree/aicx.git",
    ):
        raise ValueError("Expected Loctree/aicx origin")
    url = "https://github.com/Loctree/aicx.git"
    git = ["git", "-c", "credential.helper="]
    sha, _ = output(*git, "ls-remote", "--exit-code", url, "refs/heads/main").split()
    print("origin/main", sha)
    receipts = STATE / "history.json"
    history = json.loads(receipts.read_text()) if receipts.exists() else []
    if history and history[0]["sha"] == sha:
        return f"Unchanged since last daily build ({sha})"
    if not VOLUME.is_mount():
        raise RuntimeError(f"Build volume not mounted: {VOLUME}")
    for path, minimum in ((VOLUME, 12), (STATE, 2)):
        free = shutil.disk_usage(path).free / 2**30
        print(f"{path}: {free:.1f} GiB free")
        if free < minimum:
            raise RuntimeError(f"Insufficient space on {path}, need {minimum} GiB")
    if output("launchctl", "managername") != "Aqua":
        raise RuntimeError("Daily signing requires Aqua")
    CACHE.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(dir=CACHE) as folder:
        work = Path(folder)
        src = work / "source"
        sp.run(
            [*git, "clone", "--depth=1", "--no-tags", "--branch=main", url, src],
            check=True,
        )
        if output("git", "-C", src, "rev-parse", "HEAD") != sha:
            raise RuntimeError("main moved during clone, retry")
        dist = work / "dist"
        env = dict(
            HOME=str(HOME),
            PATH=os.environ["PATH"],
            PYTHON=sys.executable,
            LOCTREE_GPG_KEY_ID=os.environ["LOCTREE_GPG_KEY_ID"],
            AICX_DAILY_SOURCE=str(src),
            DIST_DIR=str(dist),
            TARGET="aarch64-apple-darwin",
            CARGO_TARGET_DIR=str(src / "target"),
            CARGO_BUILD_JOBS="3",
            NO_DEFAULT_FEATURES="1",
            FEATURES="app,cloud-embedder",
            AICX_BUNDLE_FLAVOR="slim",
            AICX_CLEAN_AFTER_BUILD="0",
        )
        before = keychains()
        try:
            sp.run([ROOT / "tools/release_bundle.sh"], env=env, cwd=src, check=True)
        finally:
            print("Work directory KiB:", output("du", "-sk", work).split()[0])
            if keychains() != before:
                raise RuntimeError("Desktop default or search list changed")
            print("Desktop default and search list unchanged")
        (receipt,) = dist.glob("*.notary.json")
        if json.loads(receipt.read_text())["status"] != "Accepted":
            raise RuntimeError("Apple did not accept the archive")
        (archive,) = dist.glob("*.zip")
        version = verify(archive, sha, work)
        audit(start)
        return publish(archive, sha, version, history)


if __name__ == "__main__":
    os.umask(0o077)
    os.nice(10)
    os.environ["GIT_TERMINAL_PROMPT"] = "0"
    LOG.parent.mkdir(parents=True, exist_ok=True)
    print(f"Daily build log: {LOG}", flush=True)
    with LOG.open("a") as log, os.fdopen(os.dup(1), "w") as console:
        os.dup2(log.fileno(), 1)
        os.dup2(log.fileno(), 2)
        sys.stdout.reconfigure(line_buffering=True)
        start = time.strftime("%Y-%m-%d %H:%M:%S")
        print("Daily start", start)
        try:
            STATE.mkdir(parents=True, exist_ok=True)
            with (STATE / "lock").open("a") as lock:
                fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
                try:
                    result = build(start)
                finally:
                    audit(start)
                print(result)
                print(result, file=console)
        except Exception:
            print(f"Daily build failed. See {LOG}", file=console)
            traceback.print_exc()
            sys.exit(1)
        finally:
            print("Daily end", time.strftime("%Y-%m-%d %H:%M:%S"))
