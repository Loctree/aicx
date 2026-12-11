#!/usr/bin/env python3
"""Move secret-named LaunchAgent environment values into <AICX_HOME>/secrets.env.

The loader contract is src/secrets_env.rs. This helper prints key names and the
destination path only. It never prints a secret value.

Exit 0 when the plist no longer contains a secret-named key.
Exit 3 when one or more secret-named keys were kept.
Exit 1 when the plist cannot be read or its update failed.
"""

from __future__ import annotations

import os
import plistlib
import re
import stat
import sys
import tempfile
import tomllib
import unicodedata
from pathlib import Path

MAX_SECRETS_ENV_BYTES = 128 * 1024
HEADER = "# aicx manages this file. It must never be committed.\n"
SECRET_NAME = re.compile(r"^(?:.*_)?(?:API_KEY|TOKEN|SECRET|PASSWORD)$", re.IGNORECASE)
ENV_NAME = re.compile(r"^[A-Za-z_][A-Za-z0-9_]*$")


def main(argv: list[str]) -> int:
    try:
        if len(argv) < 3 or argv[1] != "migrate":
            print(
                "  kept secret env keys in plist: migration helper was invoked incorrectly",
                flush=True,
            )
            return 1
        mode = argv[3] if len(argv) > 3 else "report"
        if mode not in {"report", "quiet"}:
            mode = "report"
        return migrate(Path(argv[2]), mode)
    except Exception:
        print("  kept secret env keys in plist: migration failed", flush=True)
        return 1


def migrate(path: Path, mode: str) -> int:
    try:
        data = plistlib.loads(path.read_bytes())
    except Exception:
        print("  kept secret env keys in plist: cannot read plist", flush=True)
        return 1
    if not isinstance(data, dict):
        print("  kept secret env keys in plist: cannot read plist", flush=True)
        return 1

    env = data.get("EnvironmentVariables")
    if not isinstance(env, dict):
        return 0
    secret_keys = sorted(str(key) for key in env if SECRET_NAME.match(str(key)))
    if not secret_keys:
        return 0

    refused: dict[str, str] = {}
    quotable: dict[str, str] = {}
    for key in secret_keys:
        quoted = quote_secret(key, env.get(key))
        if isinstance(quoted, str) and quoted.startswith("keep:"):
            refused[key] = quoted[5:]
        else:
            quotable[key] = quoted

    if not quotable:
        report(secret_keys, {}, {}, refused, mode)
        return 3

    home = resolve_aicx_home(env)
    if isinstance(home, str):
        for key in quotable:
            refused[key] = home
        report(secret_keys, {}, {}, refused, mode)
        return 3

    secrets_path = home / "secrets.env"
    existing = read_secrets_file(secrets_path)
    if isinstance(existing, str):
        for key in quotable:
            refused[key] = existing
        report(secret_keys, {}, {}, refused, mode)
        return 3

    text, file_mode, absent = existing
    present = parse_present_keys(text) if text is not None else set()
    appended: list[str] = []
    already: list[str] = []
    payload = text or ""
    if text is None:
        payload = HEADER
    elif payload and not payload.endswith("\n"):
        payload += "\n"

    for key in sorted(quotable):
        if key in present:
            already.append(key)
            continue
        line = f"{key}={quotable[key]}\n"
        candidate = payload + line
        if len(candidate.encode("utf-8")) > MAX_SECRETS_ENV_BYTES:
            refused[key] = f"secrets.env would exceed {MAX_SECRETS_ENV_BYTES} bytes"
            continue
        payload += line
        appended.append(key)

    removed = list(already)
    if appended or (already and file_mode is not None and file_mode & 0o077):
        if appended or text is None:
            reason = ensure_home(home)
            if reason is not None:
                for key in list(appended) + list(already):
                    refused[key] = reason
                report(secret_keys, {}, {}, refused, mode)
                return 3
            reason = atomic_write(secrets_path, payload.encode("utf-8"))
            if reason is not None:
                for key in list(appended) + list(already):
                    refused[key] = reason
                report(secret_keys, {}, {}, refused, mode)
                return 3
            removed = list(already) + list(appended)
        else:
            reason = tighten_mode(secrets_path)
            if reason is not None:
                for key in already:
                    refused[key] = reason
                report(secret_keys, {}, {}, refused, mode)
                return 3
            removed = list(already)
    elif already:
        removed = list(already)

    if not removed:
        report(secret_keys, {}, {}, refused, mode)
        return 3

    for key in removed:
        env.pop(key, None)
    if not replace_plist(path, data):
        print("  kept secret env keys in plist: cannot write plist", flush=True)
        return 1
    report(secret_keys, set(appended), set(already), refused, mode, secrets_path)
    return 3 if refused else 0


def quote_secret(key: str, value: object) -> str:
    if not ENV_NAME.match(key):
        return "keep:key is not a valid environment name"
    if not isinstance(value, str):
        return "keep:value is not text"
    if "\n" in value or "\r" in value or "\0" in value or ('"' in value and "'" in value):
        return "keep:value cannot be stored on one secrets.env line"
    if '"' not in value:
        return f'"{value}"'
    return f"'{value}'"


def resolve_aicx_home(env: dict) -> Path | str:
    plist_home = env.get("AICX_HOME")
    if isinstance(plist_home, str) and plist_home.strip():
        return Path(plist_home.strip())
    from_env = os.environ.get("AICX_HOME", "")
    if from_env.strip():
        return Path(from_env.strip())
    user_home = os_user_home()
    if user_home is None:
        return "cannot resolve AICX_HOME"
    default_home = user_home / ".aicx"
    configured = configured_home(user_home, default_home)
    if isinstance(configured, str):
        return configured
    return configured or default_home


def os_user_home() -> Path | None:
    for key in ("HOME", "USERPROFILE"):
        value = os.environ.get(key, "")
        if value.strip():
            return Path(value)
    return None


def configured_home(user_home: Path, default_home: Path) -> Path | str | None:
    config = default_home / "config.toml"
    try:
        info = config.lstat()
    except FileNotFoundError:
        return None
    except OSError:
        return "cannot parse AICX bootstrap config"
    if stat.S_ISLNK(info.st_mode):
        return "AICX bootstrap config is a symlink"
    if not stat.S_ISREG(info.st_mode):
        return "cannot parse AICX bootstrap config"
    try:
        text = read_nofollow(config, 1024 * 1024)
    except OSError:
        return "cannot parse AICX bootstrap config"
    if isinstance(text, str) and text.startswith("reason:"):
        return "cannot parse AICX bootstrap config"
    if not isinstance(text, bytes):
        return "cannot parse AICX bootstrap config"
    try:
        parsed = tomllib.loads(text.decode("utf-8"))
    except (UnicodeDecodeError, tomllib.TOMLDecodeError):
        return "cannot parse AICX bootstrap config"
    if not isinstance(parsed, dict):
        return None
    storage = parsed.get("storage")
    if not isinstance(storage, dict) or "home" not in storage:
        return None
    value = storage.get("home")
    if not isinstance(value, str):
        return "invalid [storage].home"
    trimmed = value.strip()
    if not trimmed:
        return None
    if any(unicodedata.category(char) == "Cc" for char in trimmed):
        return "invalid [storage].home"
    if trimmed == "~":
        path = user_home
    elif trimmed.startswith("~/"):
        path = user_home / trimmed[2:]
    else:
        path = Path(trimmed)
    if any(part == ".." for part in path.parts):
        return "invalid [storage].home"
    if not path.is_absolute():
        return "invalid [storage].home"
    return path


def read_secrets_file(path: Path) -> tuple[str | None, int | None, bool] | str:
    try:
        info = path.lstat()
    except FileNotFoundError:
        return (None, None, True)
    except OSError:
        return "secrets.env is not readable"
    if stat.S_ISLNK(info.st_mode):
        return "secrets.env is a symlink"
    if not stat.S_ISREG(info.st_mode):
        return "secrets.env is not a regular file"
    if info.st_size > MAX_SECRETS_ENV_BYTES:
        return f"secrets.env exceeds {MAX_SECRETS_ENV_BYTES} bytes"
    try:
        raw = read_nofollow(path, MAX_SECRETS_ENV_BYTES + 1)
    except OSError:
        return "secrets.env is not readable"
    if isinstance(raw, str):
        return raw.removeprefix("reason:")
    if len(raw) > MAX_SECRETS_ENV_BYTES:
        return f"secrets.env exceeds {MAX_SECRETS_ENV_BYTES} bytes"
    try:
        text = raw.decode("utf-8")
    except UnicodeDecodeError:
        return "secrets.env is not valid UTF-8"
    return (text, stat.S_IMODE(info.st_mode), False)


def read_nofollow(path: Path, limit: int) -> bytes | str:
    flags = os.O_RDONLY | os.O_NOFOLLOW
    if hasattr(os, "O_NONBLOCK"):
        flags |= os.O_NONBLOCK
    fd = os.open(path, flags)
    try:
        info = os.fstat(fd)
        if stat.S_ISLNK(info.st_mode):
            return "reason:secrets.env is a symlink"
        if not stat.S_ISREG(info.st_mode):
            return "reason:secrets.env is not a regular file"
        chunks: list[bytes] = []
        remaining = limit
        while remaining > 0:
            chunk = os.read(fd, min(65536, remaining))
            if not chunk:
                break
            chunks.append(chunk)
            remaining -= len(chunk)
        return b"".join(chunks)
    finally:
        os.close(fd)


def parse_present_keys(raw: str) -> set[str]:
    found: set[str] = set()
    for line in raw.splitlines():
        stripped = line.strip()
        if not stripped or stripped.startswith("#"):
            continue
        if stripped.startswith("export "):
            stripped = stripped[len("export ") :].lstrip()
        key, separator, value = stripped.partition("=")
        if not separator:
            continue
        key = key.strip()
        if not ENV_NAME.match(key):
            continue
        value = unquote(value.strip())
        if "\0" in value:
            continue
        found.add(key)
    return found


def unquote(value: str) -> str:
    for quote in ('"', "'"):
        if len(value) >= 2 and value.startswith(quote) and value.endswith(quote):
            return value[1:-1]
    return value


def ensure_home(home: Path) -> str | None:
    try:
        info = home.lstat()
    except FileNotFoundError:
        info = None
    except OSError:
        return "cannot create AICX_HOME"
    if info is not None:
        if stat.S_ISLNK(info.st_mode):
            if not home.is_dir():
                return "cannot create AICX_HOME"
            return None
        if not stat.S_ISDIR(info.st_mode):
            return "cannot create AICX_HOME"
        return None
    try:
        previous = os.umask(0o077)
        try:
            home.mkdir(parents=True, mode=0o700)
        finally:
            os.umask(previous)
        home.chmod(0o700)
    except OSError:
        return "cannot create AICX_HOME"
    return None


def atomic_write(path: Path, payload: bytes) -> str | None:
    directory = path.parent
    try:
        fd, tmp_name = tempfile.mkstemp(prefix=".secrets.env.", dir=directory)
    except OSError:
        return "cannot write secrets.env"
    tmp = Path(tmp_name)
    try:
        os.fchmod(fd, 0o600)
        os.write(fd, payload)
        os.fsync(fd)
    except OSError:
        os.close(fd)
        tmp.unlink(missing_ok=True)
        return "cannot write secrets.env"
    os.close(fd)
    try:
        try:
            info = path.lstat()
        except FileNotFoundError:
            info = None
        if info is not None and stat.S_ISLNK(info.st_mode):
            tmp.unlink(missing_ok=True)
            return "secrets.env is a symlink"
        if info is not None and not stat.S_ISREG(info.st_mode):
            tmp.unlink(missing_ok=True)
            return "secrets.env is not a regular file"
        os.replace(tmp, path)
    except OSError:
        tmp.unlink(missing_ok=True)
        return "cannot write secrets.env"
    return None


def tighten_mode(path: Path) -> str | None:
    try:
        flags = os.O_RDONLY | os.O_NOFOLLOW
        fd = os.open(path, flags)
    except OSError:
        return "cannot write secrets.env"
    try:
        info = os.fstat(fd)
        if not stat.S_ISREG(info.st_mode):
            return "secrets.env is not a regular file"
        os.fchmod(fd, 0o600)
    except OSError:
        return "cannot write secrets.env"
    finally:
        os.close(fd)
    return None


def replace_plist(path: Path, data: dict) -> bool:
    directory = str(path.parent) if str(path.parent) not in {"", "."} else "."
    try:
        fd, tmp_name = tempfile.mkstemp(prefix=".aicx-plist.", dir=directory)
    except OSError:
        return False
    tmp = Path(tmp_name)
    try:
        with os.fdopen(fd, "wb") as handle:
            plistlib.dump(data, handle, fmt=plistlib.FMT_XML, sort_keys=False)
            handle.flush()
            os.fsync(handle.fileno())
        os.replace(tmp, path)
        return True
    except Exception:
        tmp.unlink(missing_ok=True)
        return False


def report(
    keys: list[str],
    appended: set[str],
    already: set[str],
    refused: dict[str, str],
    mode: str,
    secrets_path: Path | None = None,
) -> None:
    for key in keys:
        if key in refused:
            print(f"  kept {key} in plist: {refused[key]}", flush=True)
            continue
        if mode == "quiet" or secrets_path is None:
            continue
        if key in appended:
            print(
                f"  moved secret env key {key} from plist to {secrets_path}",
                flush=True,
            )
        elif key in already:
            print(
                f"  kept existing {key} in {secrets_path}; removed it from plist",
                flush=True,
            )


if __name__ == "__main__":
    sys.exit(main(sys.argv))
