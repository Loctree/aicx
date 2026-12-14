#!/usr/bin/env python3
"""Move secret-named LaunchAgent environment values into <AICX_HOME>/secrets.env.

The loader contract is src/secrets_env.rs and src/aicx_home.rs. This helper
prints key names, constant refusal reasons, and the destination path only.
It never prints a secret value.

Explicit AICX_HOME values are kept verbatim, including surrounding spaces.
A relative value is opened from the job's working directory: the unit's
WorkingDirectory, or / when launchd has none. Replacement builds a unit
with no WorkingDirectory, so a relative shell home is opened from /.
The rollback copy still carries the old WorkingDirectory, so replacement
always records the absolute destination, including when the shell value
itself is relative. When the plist has no AICX_HOME and the shell does,
the plist policy writes that pointer so the restarted job can find
secrets.env. When AICX_HOME is unset, the plist policy resolves bootstrap
config from the unit's HOME, because the restarted job keeps that variable.
The `replacement` policy ignores the old plist's AICX_HOME and HOME and
stores the credential where the replacement job will look. It does not
edit that plist unless every secret-named key can move. `scan` answers
with the same secret-name predicate as `migrate`. secrets.env lines are
trimmed with Unicode White_Space, matching Rust `str::trim`.

A key already present in secrets.env is removed only when the first
loader-visible value equals the plist value. Records split on LF, matching
the Rust loader. One lock file per home covers the read, the secrets.env
replace, and the plist update.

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
import unicodedata
from pathlib import Path

MAX_ENV_FILE_BYTES = 128 * 1024
HEADER = "# aicx manages this file. It must never be committed.\n"
SECRET_NAME = re.compile(r"^(?:.*_)?(?:API_KEY|TOKEN|SECRET|PASSWORD)$", re.IGNORECASE)
# \Z, not $: Python's $ also matches before a final newline, which would
# accept "TOKEN\n" and write a record the loader cannot read.
ENV_NAME = re.compile(r"\A[A-Za-z_][A-Za-z0-9_]*\Z")
_TABLE_HEADER = re.compile(r"^\[\s*([A-Za-z0-9_.-]+)\s*\]$")
_ASSIGNMENT = re.compile(r"^([A-Za-z0-9_-]+)\s*=\s*(.*)$")
_NUMBER = re.compile(r"[+-]?(?:0|[1-9][0-9]*)(?:\.[0-9]+)?(?:[eE][+-]?[0-9]+)?$")

# Refusal reasons are codes here and become sentences only inside reason_text().
# quote_accepted_secret() is the only function that returns a secret-derived
# string, and that string is written to secrets.env, never printed.
REASON_INVALID_NAME = "invalid_name"
REASON_NOT_TEXT = "not_text"
REASON_ONE_LINE = "one_line"
REASON_DIFFERENT = "different"
REASON_NO_HOME = "no_home"
REASON_CONFIG = "config"
REASON_CONFIG_SYMLINK = "config_symlink"
REASON_CONFIG_HOME = "config_home"
REASON_UNREADABLE = "unreadable"
REASON_SYMLINK = "symlink"
REASON_NOT_REGULAR = "not_regular"
REASON_TOO_BIG = "too_big"
REASON_UTF8 = "utf8"
REASON_WOULD_EXCEED = "would_exceed"
REASON_HOME = "home"
REASON_WRITE = "write"


def is_secret_env_name(name: object) -> bool:
    """True when migrate() would treat this environment key as secret-named."""
    return SECRET_NAME.match(str(name)) is not None


def scan(path: Path) -> int:
    """Exit 0 when the plist has no secret-named key. Exit 3 otherwise.

    Callers treat every non-zero status as "not clean", including an
    unreadable plist. This is the predicate the installers share; they do
    not keep a second pattern.
    """
    try:
        data = plistlib.loads(path.read_bytes())
    except Exception:
        return 3
    if not isinstance(data, dict):
        return 3
    env = data.get("EnvironmentVariables")
    if not isinstance(env, dict):
        return 0
    if any(is_secret_env_name(name) for name in env):
        return 3
    return 0


def main(argv: list[str]) -> int:
    try:
        if len(argv) >= 3 and argv[1] == "scan":
            return scan(Path(argv[2]))
        if len(argv) < 3 or argv[1] != "migrate":
            print(
                "  kept secret env keys in plist: migration helper was invoked incorrectly",
                flush=True,
            )
            return 1
        mode = argv[3] if len(argv) > 3 else "report"
        if mode not in {"report", "quiet"}:
            mode = "report"
        home_policy = argv[4] if len(argv) > 4 else "plist"
        if home_policy not in {"plist", "replacement"}:
            print(
                "  kept secret env keys in plist: migration helper was invoked incorrectly",
                flush=True,
            )
            return 1
        return migrate(Path(argv[2]), mode, home_policy)
    except Exception:
        print("  kept secret env keys in plist: migration failed", flush=True)
        return 1


def migrate(path: Path, mode: str, home_policy: str = "plist") -> int:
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
    migratable_names = sorted(str(name) for name in env if is_secret_env_name(name))
    if not migratable_names:
        return 0

    refused: dict[str, str] = {}
    quoted_lines: dict[str, str] = {}
    for key in migratable_names:
        code = refusal_code(key, env.get(key))
        if code is not None:
            refused[key] = code
            continue
        value = env.get(key)
        if not isinstance(value, str):
            refused[key] = REASON_NOT_TEXT
            continue
        quoted_lines[key] = quote_accepted_secret(value)

    if not quoted_lines:
        report(migratable_names, set(), set(), refused, mode)
        return 3

    resolved = resolve_aicx_home(env, home_policy, data.get("WorkingDirectory"))
    if isinstance(resolved, str):
        for key in quoted_lines:
            refused[key] = resolved
        report(migratable_names, set(), set(), refused, mode)
        return 3

    home, pointer_action, pointer_value = resolved
    reason = ensure_home(home)
    if reason is not None:
        for key in quoted_lines:
            refused[key] = reason
        report(migratable_names, set(), set(), refused, mode)
        return 3

    lock_fd = acquire_home_lock(home)
    if isinstance(lock_fd, str):
        for key in quoted_lines:
            refused[key] = lock_fd
        report(migratable_names, set(), set(), refused, mode)
        return 3

    try:
        return commit_migration(
            path,
            data,
            env,
            mode,
            home,
            pointer_action,
            pointer_value,
            quoted_lines,
            refused,
            migratable_names,
            home_policy,
        )
    finally:
        os.close(lock_fd)


def commit_migration(
    path: Path,
    data: dict,
    env: dict,
    mode: str,
    home: Path,
    pointer_action: str,
    pointer_value: str,
    quoted_lines: dict[str, str],
    refused: dict[str, str],
    migratable_names: list[str],
    home_policy: str,
) -> int:
    secrets_path = home / "secrets.env"
    existing = read_secrets_file(secrets_path)
    if isinstance(existing, str):
        for key in quoted_lines:
            refused[key] = existing
        report(migratable_names, set(), set(), refused, mode)
        return 3

    text, file_mode, _absent = existing
    present = parse_present_values(text) if text is not None else {}
    appended: list[str] = []
    already: list[str] = []
    payload = text or ""
    if text is None:
        payload = HEADER
    elif payload and not payload.endswith("\n"):
        payload += "\n"

    for key in sorted(quoted_lines):
        plist_value = env.get(key)
        if not isinstance(plist_value, str):
            refused[key] = REASON_NOT_TEXT
            continue
        if key in present:
            if present[key] == plist_value:
                already.append(key)
            else:
                refused[key] = REASON_DIFFERENT
            continue
        line = key + "=" + quoted_lines[key] + "\n"
        candidate = payload + line
        if len(candidate.encode("utf-8")) > MAX_ENV_FILE_BYTES:
            refused[key] = REASON_WOULD_EXCEED
            continue
        payload += line
        appended.append(key)

    # The installer aborts on exit 3 before its rollback trap exists. A partial
    # replacement would leave the live unit pointed at a different home.
    if home_policy == "replacement" and refused:
        report(migratable_names, set(), set(), refused, mode)
        return 3

    removed = list(already)
    if appended or (already and file_mode is not None and file_mode & 0o077):
        if appended or text is None:
            reason = atomic_write(secrets_path, payload.encode("utf-8"))
            if reason is not None:
                for key in list(appended) + list(already):
                    refused[key] = reason
                report(migratable_names, set(), set(), refused, mode)
                return 3
            removed = list(already) + list(appended)
        else:
            reason = tighten_mode(secrets_path)
            if reason is not None:
                for key in already:
                    refused[key] = reason
                report(migratable_names, set(), set(), refused, mode)
                return 3
            removed = list(already)
    elif already:
        removed = list(already)

    if not removed:
        report(migratable_names, set(), set(), refused, mode)
        return 3

    for key in removed:
        env.pop(key, None)
    if pointer_action == "set":
        env["AICX_HOME"] = pointer_value
    elif pointer_action == "clear":
        env.pop("AICX_HOME", None)
    if not replace_plist(path, data):
        print("  kept secret env keys in plist: cannot write plist", flush=True)
        return 1
    report(migratable_names, set(appended), set(already), refused, mode, secrets_path)
    return 3 if refused else 0


def refusal_code(key: str, value: object) -> str | None:
    if ENV_NAME.fullmatch(key) is None:
        return REASON_INVALID_NAME
    if not isinstance(value, str):
        return REASON_NOT_TEXT
    if "\n" in value or "\r" in value or "\0" in value or ('"' in value and "'" in value):
        return REASON_ONE_LINE
    return None


def quote_accepted_secret(value: str) -> str:
    if '"' not in value:
        return '"' + value + '"'
    return "'" + value + "'"


def launchd_cwd(working_directory: object, *, replacement: bool) -> Path:
    """Directory the job will have as its cwd when it opens a relative home.

    launchd uses WorkingDirectory, and / when that key is absent. A replacement
    unit is generated without WorkingDirectory, so its cwd is /.
    """
    if replacement:
        return Path("/")
    if isinstance(working_directory, str) and working_directory != "":
        if Path(working_directory).is_absolute():
            return Path(working_directory)
        return Path("/") / working_directory
    return Path("/")


def rooted(value: str, base: Path) -> Path:
    """Open an absolute home as written. A relative home joins the job cwd."""
    if Path(value).is_absolute():
        return Path(value)
    return base / value


def resolve_aicx_home(
    env: dict, home_policy: str, working_directory: object = None
) -> tuple[Path, str, str] | str:
    """Return (home, pointer action, pointer value) or a refusal code.

    Pointer actions:
    - keep: leave AICX_HOME in the plist unchanged
    - set: write pointer value into the plist
    - clear: remove AICX_HOME so the job uses bootstrap resolution
    Explicit plist and environment values are not stripped. src/aicx_home.rs
    treats any non-empty AICX_HOME as the home, spaces included. Relative
    values are opened from launchd_cwd, not from this process's cwd.
    """
    base = launchd_cwd(working_directory, replacement=home_policy == "replacement")
    if home_policy != "replacement":
        plist_home = env.get("AICX_HOME")
        if isinstance(plist_home, str) and plist_home != "":
            return (rooted(plist_home, base), "keep", "")
    from_env = os.environ.get("AICX_HOME")
    if isinstance(from_env, str) and from_env != "":
        home = rooted(from_env, base)
        if home_policy == "replacement":
            # The write used launchd_cwd, which is / for a replacement unit.
            # Rollback restores the old WorkingDirectory, so a relative
            # pointer would open somewhere else.
            return (home, "set", str(home))
        return (home, "set", from_env)
    if home_policy == "replacement":
        user_home = os_user_home()
    else:
        user_home = plist_user_home(env) or os_user_home()
    if user_home is None:
        return REASON_NO_HOME
    default_home = user_home / ".aicx"
    configured = configured_home(user_home, default_home)
    if isinstance(configured, str):
        return configured
    home = configured or default_home
    if not home.is_absolute():
        home = rooted(str(home), base)
    if home_policy == "replacement":
        # The rollback copy is this plist. Pin the directory that received
        # the credential so a restored HOME override cannot hide it.
        return (home, "set", str(home))
    return (home, "keep", "")


def plist_user_home(env: dict) -> Path | None:
    """HOME on the unit. The plist policy uses it for bootstrap resolution."""
    for key in ("HOME", "USERPROFILE"):
        value = env.get(key)
        if isinstance(value, str) and value.strip():
            return Path(value)
    return None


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
        return REASON_CONFIG
    if stat.S_ISLNK(info.st_mode):
        return REASON_CONFIG_SYMLINK
    if not stat.S_ISREG(info.st_mode):
        return REASON_CONFIG
    try:
        text = read_nofollow(config, 1024 * 1024)
    except OSError:
        return REASON_CONFIG
    if isinstance(text, str):
        return REASON_CONFIG
    if not isinstance(text, bytes):
        return REASON_CONFIG
    try:
        decoded = text.decode("utf-8")
    except UnicodeDecodeError:
        return REASON_CONFIG
    status, value = load_storage_home(decoded)
    if status == "error":
        return REASON_CONFIG
    if status == "invalid":
        return REASON_CONFIG_HOME
    if status != "value" or not isinstance(value, str):
        return None
    trimmed = value.strip()
    if not trimmed:
        return None
    if any(unicodedata.category(char) == "Cc" for char in trimmed):
        return REASON_CONFIG_HOME
    if trimmed == "~":
        path = user_home
    elif trimmed.startswith("~/"):
        path = user_home / trimmed[2:]
    else:
        path = Path(trimmed)
    if any(part == ".." for part in path.parts):
        return REASON_CONFIG_HOME
    if not path.is_absolute():
        return REASON_CONFIG_HOME
    return path


def load_storage_home(text: str) -> tuple[str, str | None]:
    try:
        import tomllib
    except ImportError:
        return load_storage_home_py39(text)
    try:
        parsed = tomllib.loads(text)
    except tomllib.TOMLDecodeError:
        return ("error", None)
    if not isinstance(parsed, dict):
        return ("absent", None)
    storage = parsed.get("storage")
    if not isinstance(storage, dict) or "home" not in storage:
        return ("absent", None)
    value = storage.get("home")
    if not isinstance(value, str):
        return ("invalid", None)
    return ("value", value)


def load_storage_home_py39(text: str) -> tuple[str, str | None]:
    """Read only [storage].home without tomllib. Anything else fails closed."""
    if '"""' in text or "'''" in text:
        return ("error", None)
    section = ""
    found = False
    home: str | None = None
    invalid = False
    for raw in text.splitlines():
        stripped = raw.strip()
        if not stripped or stripped.startswith("#"):
            continue
        header = _TABLE_HEADER.fullmatch(stripped)
        if header is not None:
            section = header.group(1)
            continue
        if stripped.startswith("["):
            return ("error", None)
        assignment = _ASSIGNMENT.fullmatch(stripped)
        if assignment is None:
            return ("error", None)
        key = assignment.group(1)
        value_src = assignment.group(2).strip()
        parsed = _simple_toml_value(value_src)
        if parsed is None:
            return ("error", None)
        kind, value = parsed
        if section == "storage" and key == "home":
            found = True
            if kind == "string" and isinstance(value, str):
                home = value
                invalid = False
            else:
                home = None
                invalid = True
    if invalid:
        return ("invalid", None)
    if not found or home is None:
        return ("absent", None)
    return ("value", home)


def _simple_toml_value(value_src: str) -> tuple[str, str] | None:
    if value_src[:1] in {'"', "'"}:
        parsed = _parse_quoted(value_src, 0)
        if parsed is None:
            return None
        value, end = parsed
        tail = value_src[end:].strip()
        if tail and not tail.startswith("#"):
            return None
        return ("string", value)
    token = value_src.split("#", 1)[0].strip()
    if token in {"true", "false"} or _NUMBER.fullmatch(token):
        return ("other", token)
    return None


def _parse_quoted(token: str, index: int) -> tuple[str, int] | None:
    quote = token[index]
    if quote not in {'"', "'"}:
        return None
    chars: list[str] = []
    i = index + 1
    while i < len(token):
        char = token[i]
        if char == quote:
            return ("".join(chars), i + 1)
        if quote == '"' and char == "\\":
            if i + 1 >= len(token):
                return None
            escaped = token[i + 1]
            mapped = {
                "n": "\n",
                "t": "\t",
                "r": "\r",
                "\\": "\\",
                '"': '"',
                "b": "\b",
                "f": "\f",
            }.get(escaped)
            if mapped is None:
                return None
            chars.append(mapped)
            i += 2
            continue
        chars.append(char)
        i += 1
    return None


def read_secrets_file(path: Path) -> tuple[str | None, int | None, bool] | str:
    try:
        info = path.lstat()
    except FileNotFoundError:
        return (None, None, True)
    except OSError:
        return REASON_UNREADABLE
    if stat.S_ISLNK(info.st_mode):
        return REASON_SYMLINK
    if not stat.S_ISREG(info.st_mode):
        return REASON_NOT_REGULAR
    if info.st_size > MAX_ENV_FILE_BYTES:
        return REASON_TOO_BIG
    try:
        raw = read_nofollow(path, MAX_ENV_FILE_BYTES + 1)
    except OSError:
        return REASON_UNREADABLE
    if isinstance(raw, str):
        if raw == "code:symlink":
            return REASON_SYMLINK
        if raw == "code:not_file":
            return REASON_NOT_REGULAR
        return REASON_UNREADABLE
    if len(raw) > MAX_ENV_FILE_BYTES:
        return REASON_TOO_BIG
    try:
        text = raw.decode("utf-8")
    except UnicodeDecodeError:
        return REASON_UTF8
    return (text, stat.S_IMODE(info.st_mode), False)


def read_nofollow(path: Path, limit: int) -> bytes | str:
    flags = os.O_RDONLY | os.O_NOFOLLOW
    if hasattr(os, "O_NONBLOCK"):
        flags |= os.O_NONBLOCK
    fd = os.open(path, flags)
    try:
        info = os.fstat(fd)
        if stat.S_ISLNK(info.st_mode):
            return "code:symlink"
        if not stat.S_ISREG(info.st_mode):
            return "code:not_file"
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


# Rust str::trim uses Unicode White_Space. Python str.strip also removes
# U+001C–U+001F, so a record the loader skips would look like a real key here.
_RUST_WHITE_SPACE = frozenset(
    "\t\n\v\f\r \u0085\u00a0\u1680"
    "\u2000\u2001\u2002\u2003\u2004\u2005\u2006\u2007\u2008\u2009\u200a"
    "\u2028\u2029\u202f\u205f\u3000"
)


def rust_trim(value: str) -> str:
    """Strip leading and trailing Unicode White_Space, matching Rust str::trim."""
    start = 0
    end = len(value)
    while start < end and value[start] in _RUST_WHITE_SPACE:
        start += 1
    while end > start and value[end - 1] in _RUST_WHITE_SPACE:
        end -= 1
    return value[start:end]


def rust_trim_start(value: str) -> str:
    """Strip leading Unicode White_Space, matching Rust str::trim_start."""
    start = 0
    while start < len(value) and value[start] in _RUST_WHITE_SPACE:
        start += 1
    return value[start:]


def loader_lines(raw: str) -> list[str]:
    """Match Rust str::lines: split on LF, drop one trailing LF, strip one CR."""
    if raw == "":
        return []
    parts = raw.split("\n")
    if raw.endswith("\n"):
        parts = parts[:-1]
    lines: list[str] = []
    for part in parts:
        if part.endswith("\r"):
            part = part[:-1]
        lines.append(part)
    return lines


def parse_present_values(raw: str) -> dict[str, str]:
    found: dict[str, str] = {}
    for line in loader_lines(raw):
        stripped = rust_trim(line)
        if not stripped or stripped.startswith("#"):
            continue
        if stripped.startswith("export "):
            stripped = rust_trim_start(stripped[len("export ") :])
        key, separator, value = stripped.partition("=")
        if not separator:
            continue
        key = rust_trim(key)
        if ENV_NAME.fullmatch(key) is None:
            continue
        value = unquote(rust_trim(value))
        if "\0" in value:
            continue
        if key in found:
            continue
        found[key] = value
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
        return REASON_HOME
    if info is not None:
        if stat.S_ISLNK(info.st_mode):
            if not home.is_dir():
                return REASON_HOME
            return None
        if not stat.S_ISDIR(info.st_mode):
            return REASON_HOME
        return None
    try:
        previous = os.umask(0o077)
        try:
            home.mkdir(parents=True, mode=0o700)
        finally:
            os.umask(previous)
        home.chmod(0o700)
    except OSError:
        try:
            if home.is_dir():
                return None
        except OSError:
            return REASON_HOME
        return REASON_HOME
    return None


def write_all(fd: int, payload: bytes) -> None:
    view = memoryview(payload)
    while len(view) > 0:
        written = os.write(fd, view)
        if written <= 0:
            raise OSError("incomplete write")
        view = view[written:]


def acquire_home_lock(home: Path) -> int | str:
    """Lock a stable file next to secrets.env.

    Renaming secrets.env replaces its inode, so a lock on that file would not
    cover the next reader. The lock file itself holds no secret bytes.
    """
    try:
        import fcntl
    except ImportError:
        return REASON_WRITE
    lock_path = home / ".secrets.env.lock"
    flags = os.O_CREAT | os.O_RDWR
    if hasattr(os, "O_NOFOLLOW"):
        flags |= os.O_NOFOLLOW
    try:
        fd = os.open(lock_path, flags, 0o600)
    except OSError:
        return REASON_WRITE
    try:
        info = os.fstat(fd)
        if not stat.S_ISREG(info.st_mode):
            os.close(fd)
            return REASON_WRITE
        os.fchmod(fd, 0o600)
        fcntl.flock(fd, fcntl.LOCK_EX)
    except OSError:
        os.close(fd)
        return REASON_WRITE
    return fd


def atomic_write(path: Path, payload: bytes) -> str | None:
    directory = path.parent
    try:
        fd, tmp_name = tempfile.mkstemp(prefix=".secrets.env.", dir=directory)
    except OSError:
        return REASON_WRITE
    tmp = Path(tmp_name)
    try:
        os.fchmod(fd, 0o600)
        write_all(fd, payload)
        os.fsync(fd)
    except OSError:
        os.close(fd)
        tmp.unlink(missing_ok=True)
        return REASON_WRITE
    os.close(fd)
    try:
        try:
            info = path.lstat()
        except FileNotFoundError:
            info = None
        if info is not None and stat.S_ISLNK(info.st_mode):
            tmp.unlink(missing_ok=True)
            return REASON_SYMLINK
        if info is not None and not stat.S_ISREG(info.st_mode):
            tmp.unlink(missing_ok=True)
            return REASON_NOT_REGULAR
        os.replace(tmp, path)
    except OSError:
        tmp.unlink(missing_ok=True)
        return REASON_WRITE
    return None


def tighten_mode(path: Path) -> str | None:
    try:
        flags = os.O_RDONLY | os.O_NOFOLLOW
        fd = os.open(path, flags)
    except OSError:
        return REASON_WRITE
    try:
        info = os.fstat(fd)
        if not stat.S_ISREG(info.st_mode):
            return REASON_NOT_REGULAR
        os.fchmod(fd, 0o600)
    except OSError:
        return REASON_WRITE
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


def reason_text(code: str) -> str:
    if code == REASON_INVALID_NAME:
        return "key is not a valid environment name"
    if code == REASON_NOT_TEXT:
        return "value is not text"
    if code == REASON_ONE_LINE:
        return "value cannot be stored on one secrets.env line"
    if code == REASON_DIFFERENT:
        return "secrets.env holds a different value"
    if code == REASON_NO_HOME:
        return "cannot resolve AICX_HOME"
    if code == REASON_CONFIG:
        return "cannot parse AICX bootstrap config"
    if code == REASON_CONFIG_SYMLINK:
        return "AICX bootstrap config is a symlink"
    if code == REASON_CONFIG_HOME:
        return "invalid [storage].home"
    if code == REASON_UNREADABLE:
        return "secrets.env is not readable"
    if code == REASON_SYMLINK:
        return "secrets.env is a symlink"
    if code == REASON_NOT_REGULAR:
        return "secrets.env is not a regular file"
    if code == REASON_TOO_BIG:
        return "secrets.env exceeds the size cap"
    if code == REASON_UTF8:
        return "secrets.env is not valid UTF-8"
    if code == REASON_WOULD_EXCEED:
        return "secrets.env would exceed the size cap"
    if code == REASON_HOME:
        return "cannot create AICX_HOME"
    if code == REASON_WRITE:
        return "cannot write secrets.env"
    return "migration refused"


def report(
    env_names: list[str],
    appended: set[str],
    already: set[str],
    refused: dict[str, str],
    mode: str,
    secrets_path: Path | None = None,
) -> None:
    for env_name in env_names:
        if ENV_NAME.fullmatch(env_name) is None:
            print(
                "  kept secret env key in plist: key is not a valid environment name",
                flush=True,
            )
            continue
        if env_name in refused:
            print("  kept " + env_name + " in plist: " + reason_text(refused[env_name]), flush=True)
            continue
        if mode == "quiet" or secrets_path is None:
            continue
        if env_name in appended:
            print(
                "  moved secret env key " + env_name + " from plist to " + str(secrets_path),
                flush=True,
            )
        elif env_name in already:
            print(
                "  kept existing "
                + env_name
                + " in "
                + str(secrets_path)
                + "; removed it from plist",
                flush=True,
            )


if __name__ == "__main__":
    sys.exit(main(sys.argv))
