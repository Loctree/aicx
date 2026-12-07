#!/usr/bin/env python3
"""Write AICX MCP client entries as stdio or Streamable HTTP.

Used by install.sh and tools/install-mcp-service.sh so a Darwin HTTP
LaunchAgent and the client configs stay on the same transport.

`--wire-defaults` writes the files the clients actually read:
  claude  ~/.claude.json                         mcpServers.aicx (type "http")
  codex   ~/.codex/config.toml                   [mcp_servers.aicx] (url + http_headers)
  gemini  ~/.gemini/settings.json                mcpServers.aicx (httpUrl + url)
  agy     ~/.gemini/config/mcp_config.json       mcpServers.aicx (serverUrl)
          ~/.gemini/antigravity/mcp_config.json  mcpServers.aicx (serverUrl)
Every write is atomic (temp file + rename) and leaves the file at mode 0600,
because the HTTP entries carry the Bearer token. Other servers, other keys and
unrelated TOML sections (including [mcp_servers.aicx.tools.*]) stay verbatim.

`aicx serve` enforces Bearer auth on every bind (loopback included), so an
HTTP entry without a token is never written. Pass --ensure-token to create
<AICX_HOME>/auth-token (0600) first when it does not exist yet; the token value
is never printed.

Stdio desired shape (url/headers/type dropped):
  {"command": "...", "args": []}
"""

from __future__ import annotations

import argparse
import json
import os
import re
import secrets
import sys
import tempfile
from pathlib import Path
from typing import Any

tomllib: Any
try:
    import tomllib as _tomllib  # Python 3.11+
except ModuleNotFoundError:  # pragma: no cover - Python < 3.11 fallback
    tomllib = None
else:
    tomllib = _tomllib


# (display name, config path, kind). kind picks the on-disk shape:
#   json    generic JSON `mcpServers.aicx` (used by --settings)
#   claude  ~/.claude.json user-scope entry
#   codex   ~/.codex/config.toml table
#   gemini  Gemini CLI settings.json
#   agy     Antigravity mcp_config.json
Target = tuple[str, Path, str]


def default_targets(home: Path | None = None) -> list[Target]:
    root = home if home is not None else Path.home()
    return [
        ("claude", root / ".claude.json", "claude"),
        ("codex", root / ".codex" / "config.toml", "codex"),
        ("gemini", root / ".gemini" / "settings.json", "gemini"),
        ("agy", root / ".gemini" / "config" / "mcp_config.json", "agy"),
        ("agy", root / ".gemini" / "antigravity" / "mcp_config.json", "agy"),
    ]


WILDCARD_HOSTS = {"0.0.0.0", "::", "[::]"}

# Codex keys that belong to one transport. Switching transport drops the other
# transport's keys so the table never mixes `command` with `url`.
CODEX_HTTP_KEYS = ("url", "http_headers", "env_http_headers", "bearer_token_env_var")
CODEX_STDIO_KEYS = ("command", "args", "env", "env_vars", "cwd")


def client_url(host: str, port: str) -> str:
    host = host.strip()
    port = str(port).strip()
    if host in WILDCARD_HOSTS:
        host = "127.0.0.1"
    if host.startswith("[") and host.endswith("]"):
        return f"http://{host}:{port}/mcp"
    if ":" in host:
        return f"http://[{host}]:{port}/mcp"
    return f"http://{host}:{port}/mcp"


def url_from_plist(path: Path) -> str | None:
    try:
        import plistlib
    except ImportError:
        return None
    try:
        with path.open("rb") as handle:
            data = plistlib.load(handle)
    except (OSError, ValueError):
        return None
    args = data.get("ProgramArguments")
    if not isinstance(args, list):
        return None
    host = "127.0.0.1"
    port = "8044"
    pending: str | None = None
    for raw in args:
        item = str(raw)
        if pending == "host":
            host = item
            pending = None
            continue
        if pending == "port":
            port = item
            pending = None
            continue
        if item == "--host":
            pending = "host"
        elif item == "--port":
            pending = "port"
    return client_url(host, port)


def resolve_url(
    *,
    url: str | None = None,
    host: str | None = None,
    port: str | None = None,
    plist: Path | None = None,
) -> str:
    if url:
        return url.rstrip("/")
    if plist is not None and plist.is_file():
        from_plist = url_from_plist(plist)
        if from_plist:
            return from_plist
    resolved_host = host or os.environ.get("AICX_MCP_HOST") or "127.0.0.1"
    resolved_port = port or os.environ.get("AICX_MCP_PORT") or "8044"
    return client_url(resolved_host, resolved_port)


def read_token(token_file: Path | None) -> str | None:
    if token_file is None or not token_file.is_file():
        return None
    try:
        token = token_file.read_text(encoding="utf-8").strip()
    except OSError:
        return None
    return token or None


def ensure_token(token_file: Path) -> str:
    """Return the token in token_file, creating it (0600) when absent or empty.

    Creation is exclusive (O_EXCL), so a service that generated the token first
    wins the race and its token is adopted. The value is never printed.
    """
    existing = read_token(token_file)
    if existing:
        if os.name == "posix" and token_file.stat().st_mode & 0o077:
            token_file.chmod(0o600)
        return existing
    token_file.parent.mkdir(parents=True, exist_ok=True)
    token = secrets.token_hex(32)
    flags = os.O_WRONLY | os.O_CREAT | os.O_EXCL
    try:
        fd = os.open(token_file, flags, 0o600)
    except FileExistsError:
        # Empty or racing writer: replace atomically when empty, else adopt.
        adopted = read_token(token_file)
        if adopted:
            return adopted
        tmp = token_file.with_name(f".{token_file.name}.{os.getpid()}.tmp")
        fd = os.open(tmp, flags, 0o600)
        with os.fdopen(fd, "w", encoding="utf-8") as handle:
            handle.write(token + "\n")
        os.replace(tmp, token_file)
        return token
    with os.fdopen(fd, "w", encoding="utf-8") as handle:
        handle.write(token + "\n")
    return token


# --- desired entry shapes -------------------------------------------------


def desired_http(url: str, token: str | None) -> dict[str, Any]:
    """Generic JSON HTTP entry (used for explicit --settings targets)."""
    entry: dict[str, Any] = {"url": url}
    if token:
        entry["headers"] = {"Authorization": f"Bearer {token}"}
    return entry


def desired_stdio(command: str, args: list[str]) -> dict[str, Any]:
    return {"command": command, "args": args}


def desired_for(kind: str, spec: dict[str, Any]) -> dict[str, Any]:
    """The JSON entry a client of `kind` reads, from a transport spec.

    spec is {"transport": "http", "url": ..., "token": ...} or
    {"transport": "stdio", "command": ..., "args": [...]}.
    """
    if spec["transport"] == "stdio":
        entry = desired_stdio(spec["command"], list(spec["args"]))
        if kind == "claude":
            return {"type": "stdio", **entry}
        if kind == "agy":
            return {**entry, "disabled": False}
        return entry
    url = spec["url"]
    token = spec.get("token")
    headers = {"headers": {"Authorization": f"Bearer {token}"}} if token else {}
    if kind == "claude":
        return {"type": "http", "url": url, **headers}
    if kind == "gemini":
        return {"httpUrl": url, "url": url, **headers}
    if kind == "agy":
        return {"serverUrl": url, **headers, "disabled": False}
    return desired_http(url, token)


def codex_fields(spec: dict[str, Any]) -> tuple[list[tuple[str, Any]], set[str]]:
    """TOML keys to set under [mcp_servers.aicx], and stale keys to drop."""
    if spec["transport"] == "stdio":
        return (
            [("command", spec["command"]), ("args", list(spec["args"]))],
            set(CODEX_HTTP_KEYS),
        )
    fields: list[tuple[str, Any]] = [("url", spec["url"])]
    token = spec.get("token")
    if token:
        fields.append(("http_headers", {"Authorization": f"Bearer {token}"}))
    return fields, set(CODEX_STDIO_KEYS) | set(CODEX_HTTP_KEYS)


# --- atomic private write -------------------------------------------------


def write_private_atomic(path: Path, text: str) -> None:
    """Write text to path through a 0600 temp file and a rename.

    Symlinked configs (dotfile managers) are written through to their target.
    """
    real = Path(os.path.realpath(path))
    tmp = real.with_name(f".{real.name}.{os.getpid()}.{secrets.token_hex(4)}.tmp")
    fd = os.open(tmp, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
    try:
        with os.fdopen(fd, "w", encoding="utf-8") as handle:
            handle.write(text)
            handle.flush()
            os.fsync(handle.fileno())
        os.replace(tmp, real)
    except BaseException:
        try:
            tmp.unlink()
        except OSError:
            # Temp cleanup failure is non-fatal; preserve and re-raise the original write error.
            pass
        raise


def tighten_mode(path: Path) -> None:
    """Drop group/other access on a file that holds a Bearer token."""
    if os.name == "posix" and path.is_file() and path.stat().st_mode & 0o077:
        path.chmod(0o600)


# --- JSON clients ---------------------------------------------------------


def apply_entry(path: Path, desired: dict[str, Any]) -> str:
    if not path.parent.is_dir():
        return "skipped (dir not found)"
    try:
        raw = path.read_text(encoding="utf-8") if path.is_file() else ""
    except OSError as exc:
        return f"failed (cannot read: {exc.strerror or exc})"
    try:
        data = json.loads(raw) if raw.strip() else {}
    except json.JSONDecodeError:
        return "failed (invalid json)"
    if not isinstance(data, dict):
        return "failed (settings root is not an object)"
    servers = data.setdefault("mcpServers", {})
    if not isinstance(servers, dict):
        return "failed (mcpServers is not an object)"
    secret = "headers" in desired
    if servers.get("aicx") == desired:
        if secret:
            tighten_mode(path)
        return "already configured"
    servers["aicx"] = desired
    try:
        write_private_atomic(path, json.dumps(data, indent=2) + "\n")
    except OSError as exc:
        return f"failed (cannot write: {exc.strerror or exc})"
    return "configured"


# --- Codex TOML (stdlib-only surgical section updater) --------------------


def toml_key(key: str) -> str:
    return key if re.fullmatch(r"[A-Za-z0-9_-]+", key) else toml_string(key)


def toml_string(value: str) -> str:
    out = ['"']
    for ch in value:
        if ch == "\\":
            out.append("\\\\")
        elif ch == '"':
            out.append('\\"')
        elif ch == "\n":
            out.append("\\n")
        elif ch == "\r":
            out.append("\\r")
        elif ch == "\t":
            out.append("\\t")
        elif ord(ch) < 0x20 or ord(ch) == 0x7F:
            out.append(f"\\u{ord(ch):04x}")
        else:
            out.append(ch)
    out.append('"')
    return "".join(out)


def toml_value(value: Any) -> str:
    if isinstance(value, bool):
        return "true" if value else "false"
    if isinstance(value, str):
        return toml_string(value)
    if isinstance(value, list):
        return "[" + ", ".join(toml_value(item) for item in value) + "]"
    if isinstance(value, dict):
        inner = ", ".join(f"{toml_key(k)} = {toml_value(v)}" for k, v in value.items())
        return "{ " + inner + " }" if inner else "{}"
    raise TypeError(f"unsupported TOML value: {type(value).__name__}")


def _toml_advance(line: str, state: list[Any]) -> None:
    """Advance the scan state over one line.

    state is [multiline-string delimiter or None, open bracket depth]. Strings
    and comments are skipped so a `[` inside them never counts.
    """
    i = 0
    n = len(line)
    while i < n:
        delim = state[0]
        if delim:
            if delim == '"""' and line[i] == "\\":
                i += 2
                continue
            if line.startswith(delim, i):
                state[0] = None
                i += 3
                continue
            i += 1
            continue
        ch = line[i]
        if ch == "#":
            return
        if line.startswith('"""', i) or line.startswith("'''", i):
            state[0] = line[i : i + 3]
            i += 3
            continue
        if ch == '"':
            i += 1
            while i < n and line[i] != '"':
                i += 2 if line[i] == "\\" else 1
            i += 1
            continue
        if ch == "'":
            end = line.find("'", i + 1)
            i = n if end < 0 else end + 1
            continue
        if ch in "[{":
            state[1] += 1
        elif ch in "]}":
            state[1] -= 1
        i += 1


def _toml_key_path(text: str, start: int) -> tuple[list[str], int] | None:
    """Parse a bare/quoted dotted key at text[start:]. Returns (parts, next index)."""
    parts: list[str] = []
    i = start
    n = len(text)
    while True:
        while i < n and text[i] in " \t":
            i += 1
        if i >= n:
            return None
        ch = text[i]
        if ch == '"':
            j = i + 1
            buf: list[str] = []
            while j < n and text[j] != '"':
                if text[j] == "\\" and j + 1 < n:
                    buf.append(text[j + 1])
                    j += 2
                else:
                    buf.append(text[j])
                    j += 1
            if j >= n:
                return None
            parts.append("".join(buf))
            i = j + 1
        elif ch == "'":
            j = text.find("'", i + 1)
            if j < 0:
                return None
            parts.append(text[i + 1 : j])
            i = j + 1
        else:
            j = i
            while j < n and (text[j].isalnum() or text[j] in "_-"):
                j += 1
            if j == i:
                return None
            parts.append(text[i:j])
            i = j
        while i < n and text[i] in " \t":
            i += 1
        if i < n and text[i] == ".":
            i += 1
            continue
        return parts, i


def _toml_classify(line: str) -> tuple[Any, ...]:
    """Classify a line that starts at bracket depth 0 outside any string."""
    stripped = line.strip()
    if not stripped or stripped.startswith("#"):
        return ("other",)
    if stripped.startswith("["):
        is_array = stripped.startswith("[[")
        parsed = _toml_key_path(stripped, 2 if is_array else 1)
        if parsed is None:
            return ("other",)
        parts, i = parsed
        closer = "]]" if is_array else "]"
        if not stripped.startswith(closer, i):
            return ("other",)
        rest = stripped[i + len(closer) :].strip()
        if rest and not rest.startswith("#"):
            return ("other",)
        return ("header", parts, is_array)
    parsed = _toml_key_path(stripped, 0)
    if parsed is None:
        return ("other",)
    parts, i = parsed
    if i < len(stripped) and stripped[i] == "=":
        return ("key", parts)
    return ("other",)


def upsert_toml_table(
    raw: str,
    table: list[str],
    fields: list[tuple[str, Any]],
    drop: set[str],
) -> tuple[str | None, str | None]:
    """Set `fields` under [table] and drop stale keys, touching nothing else.

    Returns (new_text, None) or (None, reason). Keys already present are
    replaced in place; missing ones are inserted right under the header; keys
    in `drop` that are not being set are removed (with their continuation
    lines). Every other line, section and subsection stays byte-for-byte.
    """
    nl = "\r\n" if "\r\n" in raw else "\n"
    lines = raw.splitlines(keepends=True)
    state: list[Any] = [None, 0]
    infos: list[tuple[Any, ...]] = []
    for line in lines:
        info: tuple[Any, ...] = ("cont",)
        if state[0] is None and state[1] == 0:
            info = _toml_classify(line)
        infos.append(info)
        _toml_advance(line, state)

    # Refuse shapes a header insert would duplicate: `aicx = {...}` under
    # [mcp_servers], or `mcp_servers.aicx.url = ...` as a dotted root key.
    current: list[str] = []
    for info in infos:
        if info[0] == "header":
            current = info[1]
        elif info[0] == "key":
            full = current + info[1]
            if full[: len(table)] == table and current[: len(table)] != table:
                return None, "failed (aicx is defined inline in the TOML; edit it by hand)"

    set_map = {key: f"{toml_key(key)} = {toml_value(value)}" for key, value in fields}
    managed = set(set_map) | set(drop)

    start = None
    for idx, info in enumerate(infos):
        if info[0] == "header" and not info[2] and info[1] == table:
            start = idx
            break

    if start is None:
        header = "[" + ".".join(toml_key(part) for part in table) + "]" + nl
        block = [header] + [set_map[key] + nl for key, _ in fields]
        sub = None
        for idx, info in enumerate(infos):
            if info[0] == "header" and len(info[1]) > len(table) and info[1][: len(table)] == table:
                sub = idx
                break
        if sub is not None:
            return "".join(lines[:sub] + block + [nl] + lines[sub:]), None
        out = list(lines)
        if out and not out[-1].endswith(("\n", "\r")):
            out[-1] += nl
        if out and out[-1].strip():
            out.append(nl)
        return "".join(out + block), None

    end = len(lines)
    for idx in range(start + 1, len(lines)):
        if infos[idx][0] == "header":
            end = idx
            break

    written: set[str] = set()
    body: list[str] = []
    idx = start + 1
    while idx < end:
        info = infos[idx]
        if info[0] == "key" and info[1][0] in managed:
            nxt = idx + 1
            while nxt < end and infos[nxt][0] == "cont":
                nxt += 1
            key = info[1][0]
            if len(info[1]) == 1 and key in set_map and key not in written:
                body.append(set_map[key] + nl)
                written.add(key)
            idx = nxt
            continue
        body.append(lines[idx])
        idx += 1

    header_line = lines[start]
    if not header_line.endswith(("\n", "\r")):
        header_line += nl
    inserted = [set_map[key] + nl for key, _ in fields if key not in written]
    return "".join(lines[:start] + [header_line] + inserted + body + lines[end:]), None


def apply_toml_entry(path: Path, fields: list[tuple[str, Any]], drop: set[str]) -> str:
    if not path.parent.is_dir():
        return "skipped (dir not found)"
    try:
        raw = path.read_text(encoding="utf-8") if path.is_file() else ""
    except OSError as exc:
        return f"failed (cannot read: {exc.strerror or exc})"
    if raw.strip() and tomllib is not None:
        try:
            tomllib.loads(raw)
        except tomllib.TOMLDecodeError:
            return "failed (invalid toml)"
    updated, reason = upsert_toml_table(raw, ["mcp_servers", "aicx"], fields, drop)
    if updated is None:
        return reason or "failed (toml)"
    secret = any(key == "http_headers" for key, _ in fields)
    if updated == raw and path.is_file():
        if secret:
            tighten_mode(path)
        return "already configured"
    try:
        write_private_atomic(path, updated)
    except OSError as exc:
        return f"failed (cannot write: {exc.strerror or exc})"
    return "configured"


# --- target dispatch ------------------------------------------------------


def client_present(path: Path, kind: str) -> bool:
    """Whether the client this config belongs to looks installed."""
    if kind == "claude":
        # ~/.claude.json sits in $HOME, so the parent always exists.
        return path.is_file() or (path.parent / ".claude").is_dir()
    return path.parent.is_dir()


def apply_target(target: Target, spec: dict[str, Any]) -> str:
    _name, path, kind = target
    if not client_present(path, kind):
        return "skipped (dir not found)"
    if kind == "codex" or path.suffix == ".toml":
        fields, drop = codex_fields(spec)
        return apply_toml_entry(path, fields, drop)
    return apply_entry(path, desired_for(kind, spec))


def _parse_storage_home_fallback(raw: str) -> str | None:
    in_storage = False
    for line in raw.splitlines():
        stripped = line.strip()
        if not stripped or stripped.startswith("#"):
            continue
        if stripped.startswith("[") and stripped.endswith("]") and not stripped.startswith("[["):
            in_storage = stripped[1:-1].strip() == "storage"
            continue
        if in_storage and re.match(r"^home\s*=", stripped):
            rhs = stripped.split("=", 1)[1].strip()
            if len(rhs) >= 2 and rhs[0] == rhs[-1] == '"':
                return str(json.loads(rhs))
            if len(rhs) >= 2 and rhs[0] == rhs[-1] == "'":
                return rhs[1:-1]
    return None


def resolve_aicx_home(
    *,
    home: Path | None = None,
    env_aicx_home: str | None = None,
    config_path: Path | None = None,
) -> Path:
    """Resolve AICX runtime home with the same precedence as `aicx::aicx_home::resolve`:
    1. non-empty `$AICX_HOME`;
    2. `[storage].home` in `$AICX_CONFIG_PATH` / `$HOME/.aicx/config.toml`;
    3. `$HOME/.aicx`.
    """
    explicit = env_aicx_home if env_aicx_home is not None else os.environ.get("AICX_HOME", "")
    if explicit:
        return Path(explicit)
    root = home if home is not None else Path.home()
    default_home = root / ".aicx"
    cfg = config_path
    if cfg is None:
        env_cfg = os.environ.get("AICX_CONFIG_PATH") if home is None else None
        cfg = Path(env_cfg).expanduser() if env_cfg else (default_home / "config.toml")
    if not cfg.is_file():
        return default_home
    try:
        raw = cfg.read_text(encoding="utf-8")
    except OSError as exc:
        raise ValueError(f"failed to read bootstrap config {cfg}: {exc.strerror or exc}") from exc
    configured: Any = None
    if tomllib is not None:
        try:
            parsed = tomllib.loads(raw)
        except tomllib.TOMLDecodeError as exc:
            raise ValueError(f"failed to parse bootstrap config {cfg}: {exc}") from exc
        storage = parsed.get("storage")
        if isinstance(storage, dict):
            configured = storage.get("home")
    else:
        configured = _parse_storage_home_fallback(raw)
    if not isinstance(configured, str):
        return default_home
    trimmed = configured.strip()
    if not trimmed:
        return default_home
    if any(ord(ch) < 32 or ord(ch) == 127 for ch in trimmed):
        raise ValueError(f"invalid [storage].home in {cfg}: control characters are not allowed")
    if trimmed == "~":
        resolved = root
    elif trimmed.startswith("~/"):
        resolved = root / trimmed[2:]
    else:
        resolved = Path(trimmed)
    if ".." in resolved.parts:
        raise ValueError(
            f"invalid [storage].home in {cfg}: parent-directory traversal (`..`) is not allowed"
        )
    if not resolved.is_absolute():
        raise ValueError(
            f"invalid [storage].home in {cfg}: expected an absolute path or ~/..."
        )
    return resolved


def default_token_file(
    *,
    home: Path | None = None,
    env_aicx_home: str | None = None,
    config_path: Path | None = None,
) -> Path:
    return (
        resolve_aicx_home(home=home, env_aicx_home=env_aicx_home, config_path=config_path)
        / "auth-token"
    )


def default_plist() -> Path:
    return Path.home() / "Library" / "LaunchAgents" / "com.loctree.aicx.mcp.plist"


def wire_targets(targets: list[Target], spec: dict[str, Any]) -> int:
    failures = 0
    for target in targets:
        name, path, _kind = target
        status = apply_target(target, spec)
        print(f"  [{name}] {status}: {path}")
        if status.startswith("failed"):
            failures += 1
    return failures


def self_test() -> int:
    failures = 0

    def check(name: str, ok: bool) -> None:
        nonlocal failures
        if ok:
            print(f"ok {name}")
        else:
            print(f"FAIL {name}", file=sys.stderr)
            failures += 1

    def mode(path: Path) -> int:
        return path.stat().st_mode & 0o777

    check("wildcard host becomes loopback", client_url("0.0.0.0", "8044") == "http://127.0.0.1:8044/mcp")
    check("ipv6 wildcard becomes loopback", client_url("::", "8044") == "http://127.0.0.1:8044/mcp")
    check("tailscale host kept", client_url("100.82.232.70", "8044") == "http://100.82.232.70:8044/mcp")
    check("ipv6 literal is bracketed", client_url("::1", "8044") == "http://[::1]:8044/mcp")

    url = "http://127.0.0.1:8044/mcp"
    bearer = {"Authorization": "Bearer unit-test-token"}
    http_spec = {"transport": "http", "url": url, "token": "unit-test-token"}

    with tempfile.TemporaryDirectory() as raw:
        root = Path(raw)

        # --- generic JSON (--settings) ---
        settings = root / "settings.json"
        settings.write_text(
            json.dumps(
                {
                    "mcpServers": {
                        "aicx": {"command": "/old/aicx-mcp", "args": []},
                        "other": {"command": "keep-me"},
                    }
                }
            )
            + "\n",
            encoding="utf-8",
        )
        settings.chmod(0o644)
        status = apply_entry(settings, desired_http(url, None))
        payload = json.loads(settings.read_text(encoding="utf-8"))
        aicx = payload["mcpServers"]["aicx"]
        check("http replace reports configured", status == "configured")
        check("http writes url only", aicx == {"url": url})
        check("http drops command", "command" not in aicx)
        check("other servers preserved", payload["mcpServers"]["other"] == {"command": "keep-me"})
        check("json write is 0600", mode(settings) == 0o600)

        again = apply_entry(settings, desired_http(url, None))
        check("http idempotent", again == "already configured")

        with_token = apply_entry(settings, desired_http(url, "unit-test-token"))
        aicx = json.loads(settings.read_text(encoding="utf-8"))["mcpServers"]["aicx"]
        check("http with token reports configured", with_token == "configured")
        check("http token stays in headers", aicx.get("headers") == bearer)

        stdio = apply_entry(settings, desired_stdio("/new/aicx-mcp", []))
        aicx = json.loads(settings.read_text(encoding="utf-8"))["mcpServers"]["aicx"]
        check("stdio replace reports configured", stdio == "configured")
        check("stdio drops url and headers", aicx == {"command": "/new/aicx-mcp", "args": []})

        missing_dir = apply_entry(root / "nope" / "settings.json", desired_stdio("/bin/aicx-mcp", []))
        check("missing dir is skipped", missing_dir == "skipped (dir not found)")

        broken = root / "broken.json"
        broken.write_text("{not json", encoding="utf-8")
        check("invalid json is refused", apply_entry(broken, desired_http(url, None)) == "failed (invalid json)")
        check("invalid json left untouched", broken.read_text(encoding="utf-8") == "{not json")

        # --- real client files under a fake $HOME ---
        home = root / "home"
        (home / ".claude").mkdir(parents=True)
        (home / ".codex").mkdir()
        (home / ".gemini" / "config").mkdir(parents=True)
        (home / ".gemini" / "antigravity").mkdir()
        claude_json = home / ".claude.json"
        claude_json.write_text(
            json.dumps(
                {
                    "numStartups": 7,
                    "projects": {"/work": {"allowedTools": []}},
                    "mcpServers": {"keep": {"type": "stdio", "command": "x"}},
                }
            ),
            encoding="utf-8",
        )
        claude_json.chmod(0o644)
        codex_toml = home / ".codex" / "config.toml"
        codex_before = (
            '# codex settings\n'
            'model = "gpt-5"\n'
            "\n"
            "[mcp_servers.other]\n"
            'command = "other-mcp"\n'
            "\n"
            "[mcp_servers.aicx]\n"
            "# stale stdio entry\n"
            'command = "/old/aicx-mcp"\n'
            "args = [\n"
            '  "serve",\n'
            "  \"--stdio\",\n"
            "]\n"
            "startup_timeout_sec = 20\n"
            "\n"
            "[mcp_servers.aicx.tools.aicx_search]\n"
            'approval_mode = "approve"\n'
            "\n"
            "[profiles.fast]\n"
            'model = "gpt-5-mini"\n'
        )
        codex_toml.write_text(codex_before, encoding="utf-8")
        codex_toml.chmod(0o644)
        gemini_json = home / ".gemini" / "settings.json"
        gemini_json.write_text(json.dumps({"theme": "dark"}), encoding="utf-8")
        agy_a = home / ".gemini" / "config" / "mcp_config.json"
        agy_b = home / ".gemini" / "antigravity" / "mcp_config.json"

        targets = default_targets(home)
        statuses = [apply_target(target, http_spec) for target in targets]
        check("all five real targets configured", statuses == ["configured"] * 5)

        claude_payload = json.loads(claude_json.read_text(encoding="utf-8"))
        check(
            "claude entry is type http with bearer",
            claude_payload["mcpServers"]["aicx"]
            == {"type": "http", "url": url, "headers": bearer},
        )
        check("claude other servers kept", claude_payload["mcpServers"]["keep"] == {"type": "stdio", "command": "x"})
        check("claude other top-level keys kept", claude_payload["numStartups"] == 7 and "projects" in claude_payload)
        check("claude.json is 0600", mode(claude_json) == 0o600)

        codex_after = codex_toml.read_text(encoding="utf-8")
        check("codex url written", f'url = "{url}"' in codex_after)
        check(
            "codex http_headers written",
            'http_headers = { Authorization = "Bearer unit-test-token" }' in codex_after,
        )
        check("codex stale command removed", "/old/aicx-mcp" not in codex_after and "command = \"/old" not in codex_after)
        check("codex stale multiline args removed", '"--stdio"' not in codex_after and "args" not in codex_after)
        check("codex sibling key kept", "startup_timeout_sec = 20" in codex_after)
        check(
            "codex subsection preserved verbatim",
            '[mcp_servers.aicx.tools.aicx_search]\napproval_mode = "approve"\n' in codex_after,
        )
        check(
            "codex other sections preserved verbatim",
            '# codex settings\nmodel = "gpt-5"\n' in codex_after
            and '[mcp_servers.other]\ncommand = "other-mcp"\n' in codex_after
            and '[profiles.fast]\nmodel = "gpt-5-mini"\n' in codex_after,
        )
        check("codex config.toml is 0600", mode(codex_toml) == 0o600)

        gemini_payload = json.loads(gemini_json.read_text(encoding="utf-8"))
        check(
            "gemini settings carry httpUrl and url",
            gemini_payload["mcpServers"]["aicx"] == {"httpUrl": url, "url": url, "headers": bearer},
        )
        check("gemini other keys kept", gemini_payload["theme"] == "dark")
        for label, agy_path in (("config", agy_a), ("antigravity", agy_b)):
            agy_payload = json.loads(agy_path.read_text(encoding="utf-8"))
            check(
                f"agy {label} mcp_config uses serverUrl",
                agy_payload["mcpServers"]["aicx"]
                == {"serverUrl": url, "headers": bearer, "disabled": False},
            )
            check(f"agy {label} mcp_config is 0600", mode(agy_path) == 0o600)

        again_statuses = [apply_target(target, http_spec) for target in targets]
        check("real targets idempotent", again_statuses == ["already configured"] * 5)
        check("codex text stable on rerun", codex_toml.read_text(encoding="utf-8") == codex_after)

        # A world-readable file that already holds the token is tightened.
        codex_toml.chmod(0o644)
        apply_target(targets[1], http_spec)
        check("already-configured codex is re-tightened to 0600", mode(codex_toml) == 0o600)

        # Switching codex to stdio drops url/http_headers but keeps subsections.
        stdio_spec = {"transport": "stdio", "command": "/new/aicx-mcp", "args": []}
        apply_target(targets[1], stdio_spec)
        codex_stdio = codex_toml.read_text(encoding="utf-8")
        check("codex stdio sets command", 'command = "/new/aicx-mcp"' in codex_stdio and "args = []" in codex_stdio)
        check("codex stdio drops url and headers", "url =" not in codex_stdio and "http_headers" not in codex_stdio)
        check("codex stdio keeps subsection", "[mcp_servers.aicx.tools.aicx_search]" in codex_stdio)

        # Absent table is appended; subsection-only file gets the parent header first.
        fresh = root / "fresh.toml"
        fresh.write_text('model = "x"', encoding="utf-8")
        fields, drop = codex_fields(http_spec)
        check("toml append reports configured", apply_toml_entry(fresh, fields, drop) == "configured")
        fresh_text = fresh.read_text(encoding="utf-8")
        check(
            "toml append keeps existing text and adds table",
            fresh_text.startswith('model = "x"\n\n[mcp_servers.aicx]\n') and f'url = "{url}"' in fresh_text,
        )
        sub_only = root / "sub_only.toml"
        sub_only.write_text(
            '[mcp_servers.aicx.tools.aicx_read]\napproval_mode = "approve"\n', encoding="utf-8"
        )
        apply_toml_entry(sub_only, fields, drop)
        sub_text = sub_only.read_text(encoding="utf-8")
        check(
            "toml parent header lands before subsection",
            sub_text.index("[mcp_servers.aicx]") < sub_text.index("[mcp_servers.aicx.tools.aicx_read]"),
        )

        # An inline definition would be duplicated by a header, so it is refused.
        inline = root / "inline.toml"
        inline_text = '[mcp_servers]\naicx = { command = "x" }\n'
        inline.write_text(inline_text, encoding="utf-8")
        inline_status = apply_toml_entry(inline, fields, drop)
        check("inline toml aicx is refused", inline_status.startswith("failed"))
        check("inline toml left untouched", inline.read_text(encoding="utf-8") == inline_text)

        # Syntactically corrupt TOML is refused and left untouched.
        if tomllib is not None:
            bad_toml = root / "corrupt.toml"
            bad_toml_text = "[mcp_servers\nurl = \"http://127.0.0.1:8044/mcp\"\n"
            bad_toml.write_text(bad_toml_text, encoding="utf-8")
            bad_toml_status = apply_toml_entry(bad_toml, fields, drop)
            check("invalid toml is refused", bad_toml_status == "failed (invalid toml)")
            check("invalid toml left untouched", bad_toml.read_text(encoding="utf-8") == bad_toml_text)

        # A missing client is skipped, not created.
        empty_home = root / "empty_home"
        empty_home.mkdir()
        check(
            "absent clients are skipped",
            [apply_target(target, http_spec) for target in default_targets(empty_home)]
            == ["skipped (dir not found)"] * 5,
        )
        check("absent clients create no files", not (empty_home / ".claude.json").exists())

        plist = root / "com.loctree.aicx.mcp.plist"
        plist.write_bytes(
            b"""<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>ProgramArguments</key>
  <array>
    <string>/opt/aicx</string>
    <string>serve</string>
    <string>--transport</string>
    <string>http</string>
    <string>--host</string>
    <string>100.82.232.70</string>
    <string>--port</string>
    <string>8044</string>
  </array>
</dict>
</plist>
"""
        )
        check(
            "plist host/port become client url",
            url_from_plist(plist) == "http://100.82.232.70:8044/mcp",
        )

        # --- [storage].home resolution matches aicx::aicx_home::resolve ---
        cfg_home = root / "cfg_home"
        (cfg_home / ".aicx").mkdir(parents=True)
        check(
            "default token file uses ~/.aicx without config",
            default_token_file(home=cfg_home, env_aicx_home="")
            == cfg_home / ".aicx" / "auth-token",
        )
        custom_store = root / "custom-store"
        (cfg_home / ".aicx" / "config.toml").write_text(
            f"[storage]\nhome = {json.dumps(str(custom_store))}\n",
            encoding="utf-8",
        )
        check(
            "default token file honors [storage].home absolute path",
            default_token_file(home=cfg_home, env_aicx_home="")
            == custom_store / "auth-token",
        )
        check(
            "AICX_HOME overrides [storage].home",
            default_token_file(home=cfg_home, env_aicx_home=str(root / "env-store"))
            == root / "env-store" / "auth-token",
        )
        (cfg_home / ".aicx" / "config.toml").write_text(
            '[storage]\nhome = "~/rel-store"\n',
            encoding="utf-8",
        )
        check(
            "default token file expands ~/ [storage].home",
            default_token_file(home=cfg_home, env_aicx_home="")
            == cfg_home / "rel-store" / "auth-token",
        )
        (cfg_home / ".aicx" / "config.toml").write_text(
            '[storage]\nhome = "~/../escape"\n',
            encoding="utf-8",
        )
        rejected_traversal = False
        try:
            default_token_file(home=cfg_home, env_aicx_home="")
        except ValueError:
            rejected_traversal = True
        check("default token file rejects .. traversal in [storage].home", rejected_traversal)

    return failures


def parse_args(argv: list[str]) -> argparse.Namespace:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--self-test", action="store_true")
    parser.add_argument("--print-url", action="store_true")
    parser.add_argument("--wire-defaults", action="store_true")
    parser.add_argument("--settings", action="append", default=[])
    parser.add_argument("--name", default="aicx")
    parser.add_argument("--transport", choices=("http", "stdio"))
    parser.add_argument("--url")
    parser.add_argument("--host")
    parser.add_argument("--port")
    parser.add_argument("--plist")
    parser.add_argument("--token-file")
    parser.add_argument(
        "--ensure-token",
        action="store_true",
        help="create <token-file> (0600, secrets.token_hex(32)) when missing before wiring HTTP",
    )
    parser.add_argument("--command")
    parser.add_argument("--args-json", default="[]")
    return parser.parse_args(argv)


def main(argv: list[str] | None = None) -> int:
    args = parse_args(argv if argv is not None else sys.argv[1:])
    if args.self_test:
        failures = self_test()
        return 1 if failures else 0

    plist = Path(args.plist) if args.plist else None
    url = resolve_url(url=args.url, host=args.host, port=args.port, plist=plist)
    if args.print_url:
        print(url)
        return 0

    if not args.transport:
        print("error: --transport is required unless --self-test or --print-url", file=sys.stderr)
        return 2

    spec: dict[str, Any]
    if args.transport == "http":
        try:
            token_path = Path(args.token_file) if args.token_file else default_token_file()
        except ValueError as exc:
            print(f"error: {exc}", file=sys.stderr)
            return 3
        if args.ensure_token:
            try:
                token = ensure_token(token_path)
            except OSError as exc:
                print(f"error: cannot create auth token at {token_path}: {exc.strerror or exc}", file=sys.stderr)
                return 3
        else:
            token = read_token(token_path)
        if token is None:
            print(
                f"error: MCP HTTP is token-gated and {token_path} has no readable token; "
                "no client was changed (start the service once, or pass --ensure-token)",
                file=sys.stderr,
            )
            return 3
        spec = {"transport": "http", "url": url, "token": token}
    else:
        if not args.command:
            print("error: --command is required for stdio transport", file=sys.stderr)
            return 2
        try:
            parsed_args = json.loads(args.args_json)
        except json.JSONDecodeError as exc:
            print(f"error: --args-json is not valid JSON: {exc}", file=sys.stderr)
            return 2
        if not isinstance(parsed_args, list) or not all(isinstance(item, str) for item in parsed_args):
            print("error: --args-json must be a JSON array of strings", file=sys.stderr)
            return 2
        spec = {"transport": "stdio", "command": args.command, "args": parsed_args}

    targets: list[Target] = []
    if args.wire_defaults:
        targets.extend(default_targets())
    for index, raw in enumerate(args.settings):
        label = args.name if len(args.settings) == 1 else f"{args.name}-{index}"
        targets.append((label, Path(raw), "json"))
    if not targets:
        print("error: pass --wire-defaults and/or --settings", file=sys.stderr)
        return 2
    return 1 if wire_targets(targets, spec) else 0


if __name__ == "__main__":
    raise SystemExit(main())
