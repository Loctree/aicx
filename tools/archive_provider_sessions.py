#!/usr/bin/env python3
"""Copy Codex/Claude JSONL to a home-shaped vault and optionally link cold Codex logs."""

import argparse
import collections
import hashlib
import json
import os
from pathlib import Path
import stat
import subprocess
import tempfile
import time


ROOTS = (".codex/sessions", ".codex/archived_sessions", ".claude/projects")
BUFFER = 1024 * 1024


def stamp(path):
    record = path.lstat()
    if not stat.S_ISREG(record.st_mode):
        raise ValueError("expected regular file")
    return record.st_dev, record.st_ino, record.st_size, record.st_mtime_ns, record.st_ctime_ns


def same_prefix(left, right, size):
    with left.open("rb") as a, right.open("rb") as b:
        while size:
            width = min(size, BUFFER)
            chunk = a.read(width)
            if len(chunk) != width or chunk != b.read(width):
                return False
            size -= width
    return True


def copy_verified(source, target, source_stamp, target_stamp):
    target.parent.mkdir(mode=0o700, parents=True, exist_ok=True)
    with tempfile.NamedTemporaryFile(dir=target.parent, prefix=".aicx-copy-", delete=False) as out:
        pending = Path(out.name)
        try:
            digest = hashlib.sha256()
            with source.open("rb") as original:
                for block in iter(lambda: original.read(BUFFER), b""):
                    digest.update(block)
                    out.write(block)
            out.flush()
            os.fsync(out.fileno())
            with pending.open("rb") as check:
                if hashlib.file_digest(check, "sha256").digest() != digest.digest():
                    raise ValueError("copied bytes did not verify")
            if stamp(source) != source_stamp:
                raise ValueError("source changed during copy")
            os.utime(pending, ns=(source_stamp[3], source_stamp[3]))
            if target_stamp is None:
                os.link(pending, target)
            else:
                if stamp(target) != target_stamp:
                    raise ValueError("destination changed during copy")
                os.replace(pending, target)
        finally:
            pending.unlink(missing_ok=True)


def opened_files():
    # BSD lsof exits 1 if some inaccessible processes could not be listed. In
    # that case refuse to change any native session paths.
    result = subprocess.run(["lsof", "-nP", "-u", str(os.getuid()), "-Fn"],
                            check=True, capture_output=True, text=True)
    return {Path(line[1:]) for line in result.stdout.splitlines() if line.startswith("n/")}


def link_cold(source, target, source_stamp, target_stamp):
    with tempfile.TemporaryDirectory(prefix=".aicx-link-", dir=source.parent) as scratch:
        link = Path(scratch) / "session"
        link.symlink_to(target)
        if stamp(source) != source_stamp or stamp(target) != target_stamp:
            raise ValueError("file changed before link")
        os.replace(link, source)


def preserve_variant(vault, relative, target, target_stamp):
    base = vault / ".aicx-source-variants" / relative.parent
    if not base.resolve().is_relative_to(vault):
        raise ValueError("variant directory escapes vault")
    base.mkdir(mode=0o700, parents=True, exist_ok=True)
    with target.open("rb") as existing:
        digest = hashlib.file_digest(existing, "sha256").hexdigest()
    if stamp(target) != target_stamp:
        raise ValueError("destination changed before preserving its variant")
    backup = base / f"{relative.name}.{digest}"
    try:
        os.link(target, backup)
    except FileExistsError:
        if not same_prefix(backup, target, target_stamp[2]) or stamp(backup)[2] != target_stamp[2]:
            raise ValueError("existing variant does not match destination")


def sync(vault, source_home, apply, cutoff, preserve_divergent):
    counts = collections.Counter()
    open_paths = opened_files() if apply and cutoff is not None else set()
    for relative_root in ROOTS:
        base = source_home / relative_root
        if not base.is_dir() or base.resolve() != base:
            continue
        for folder, _, files in os.walk(base, followlinks=False):
            for filename in sorted(files):
                if not filename.endswith(".jsonl"):
                    continue
                source = Path(folder) / filename
                relative = source.relative_to(source_home)
                target = vault / relative
                try:
                    if not target.parent.resolve().is_relative_to(vault):
                        raise ValueError("target parent escapes vault")
                    if source.is_symlink():
                        if source.resolve(strict=True) != target:
                            raise ValueError("unexpected existing source link")
                        counts["linked_already"] += 1
                        continue
                    initial = stamp(source)
                    try:
                        destination = stamp(target)
                    except FileNotFoundError:
                        destination = None
                    if destination is None or same_prefix(source, target, min(initial[2], destination[2])):
                        if destination is not None and (stamp(source) != initial or stamp(target) != destination):
                            raise ValueError("file changed during comparison")
                        if destination is None or initial[2] > destination[2]:
                            counts["needs_copy"] += 1
                            if apply:
                                copy_verified(source, target, initial, destination)
                                destination = stamp(target)
                                counts["copied"] += 1
                        elif initial[2] == destination[2]:
                            counts["identical"] += 1
                        else:
                            counts["vault_has_longer_prefix"] += 1
                    elif apply and preserve_divergent and initial[3] >= destination[3]:
                        preserve_variant(vault, relative, target, destination)
                        copy_verified(source, target, initial, stamp(target))
                        destination = stamp(target)
                        counts["resolved_divergent"] += 1
                    else:
                        counts["divergent"] += 1
                        print(json.dumps({"kind": "divergent", "path": str(relative)}), flush=True)
                        continue
                    if cutoff is None or not relative_root.startswith(".codex/") or initial[3] >= cutoff:
                        continue
                    if destination is None or initial[2] > destination[2] or source in open_paths:
                        counts["link_deferred"] += 1
                        continue
                    counts["link_eligible"] += 1
                    if apply:
                        link_cold(source, target, initial, destination)
                        counts["linked"] += 1
                        counts["linked_bytes"] += initial[2]
                except (OSError, ValueError) as error:
                    counts["deferred"] += 1
                    print(json.dumps({"kind": "deferred", "path": str(relative), "reason": str(error)}), flush=True)
    return dict(counts)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--vault", type=Path, required=True)
    parser.add_argument("--source-home", type=Path, default=Path.home())
    parser.add_argument("--apply", action="store_true")
    parser.add_argument("--link-codex-older-than", type=int, metavar="DAYS")
    parser.add_argument("--preserve-divergent", action="store_true",
                        help="Keep the old Vault bytes under .aicx-source-variants before publishing a newer local variant")
    args = parser.parse_args()
    vault = args.vault.resolve(strict=True)
    source = args.source_home.resolve(strict=True)
    if not vault.is_dir() or not source.is_dir() or source == vault:
        parser.error("source and vault must be different existing directories")
    days = args.link_codex_older_than
    if days is not None and days < 1:
        parser.error("link age must be at least one day")
    cutoff = None if days is None else time.time_ns() - days * 86_400_000_000_000
    summary = sync(vault, source, args.apply, cutoff, args.preserve_divergent)
    print(json.dumps({"kind": "summary", "apply": args.apply, **summary}), flush=True)
    return int(bool(summary.get("divergent") or summary.get("deferred")))


if __name__ == "__main__":
    raise SystemExit(main())
