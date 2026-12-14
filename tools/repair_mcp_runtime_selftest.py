#!/usr/bin/env python3
"""Mocked Darwin regression checks for the in-place MCP runtime migration."""

import importlib.util
import io
import os
import plistlib
import shutil
import stat
import subprocess
import sys
import tempfile
import threading
import time
from contextlib import redirect_stdout
from pathlib import Path


ROOT = Path(__file__).parents[1]
SCRIPT = Path(sys.argv[1]) if len(sys.argv) == 2 else ROOT / "tools/repair-mcp-runtime.sh"
SCHEDULER_SCRIPT = ROOT / "tools/install-reindex-schedule.sh"


def write_plist(path: Path, label: str, args: list[str]) -> None:
    path.write_bytes(
        plistlib.dumps(
            {
                "Label": label,
                "ProgramArguments": args,
                "EnvironmentVariables": {
                    "PATH": "/fixture/bin:/usr/bin:/bin",
                    "RUST_LOG": "mcp.audit=info,rmcp=info",
                },
                "KeepAlive": True,
                "StandardOutPath": "/fixture/log/aicx.log",
                "StandardErrorPath": "/fixture/log/aicx.log",
            },
            sort_keys=False,
        )
    )


def fixture(tmp: Path) -> tuple[Path, Path, dict[str, str], Path, Path]:
    home = tmp / "home"
    agents = home / "Library/LaunchAgents"
    fake_bin = tmp / "fake bin"
    agents.mkdir(parents=True)
    fake_bin.mkdir()

    if os.uname().sysname != "Darwin":
        # Exercise the real shell control flow on Linux too; only OS APIs are mocked.
        # macOS plutil -extract -o - writes a missing-key error to stdout, not stderr.
        machine = "arm64" if os.uname().machine in ("arm64", "aarch64") else "x86_64"
        uname = fake_bin / "uname"
        uname.write_text(
            f'#!/bin/sh\nif [ "$1" = "-m" ]; then echo {machine}; else echo Darwin; fi\n'
        )
        uname.chmod(0o755)
        plutil = fake_bin / "plutil"
        plutil.write_text(
            f"#!{sys.executable}\n"
            "import json, plistlib, sys\n"
            "from pathlib import Path\n"
            "args = sys.argv[1:]\n"
            "path = Path(args[-1])\n"
            "data = plistlib.loads(path.read_bytes())\n"
            "if args[0] == '-extract':\n"
            "    if args[1] not in data:\n"
            "        sys.stdout.write(args[1] + ': Could not extract value, error: No value at that key path or invalid key path: ' + args[1] + '\\n')\n"
            "        raise SystemExit(1)\n"
            "    print(json.dumps(data[args[1]]))\n"
            "elif args[0] == '-replace':\n"
            " data[args[1]] = json.loads(args[3]) if args[2] == '-json' else args[3]\n"
            " path.write_bytes(plistlib.dumps(data, sort_keys=False))\n"
        )
        plutil.chmod(0o755)

    launcher = fake_bin / "aicx"
    calls = tmp / "aicx-calls.log"
    launcher.write_text(
        "#!/bin/sh\n"
        "printf '%s\\n' \"$*\" >> \"$AICX_SELFTEST_CALLS\"\n"
        "if [ \"$*\" = 'catalog refresh --json' ]; then\n"
        "  printf '{\"catalog_present\": %s}\\n' \"${AICX_SELFTEST_CATALOG_PRESENT:-false}\"\n"
        "fi\n"
        "exit 0\n",
        encoding="utf-8",
    )
    launcher.chmod(0o755)

    launchctl_log = tmp / "launchctl.log"
    launchctl_marker = tmp / "bootstrap-failed-once"
    launchctl_state = tmp / "launchctl-state"
    launchctl_state.mkdir()
    launchctl = fake_bin / "launchctl"
    launchctl.write_text(
        "#!/bin/sh\n"
        "printf '%s\\n' \"$*\" >> \"$AICX_SELFTEST_LAUNCHCTL_LOG\"\n"
        "if [ \"${1:-}\" = managername ]; then echo \"${AICX_SELFTEST_MANAGER:-Aqua}\"; exit 0; fi\n"
        "if [ \"${1:-}\" = print ]; then\n"
        "  label=${2##*/}\n"
        "  if [ ! -e \"$AICX_SELFTEST_LAUNCHCTL_STATE/$label\" ]; then\n"
        "    printf 'Could not find service \"%s\" in domain for user gui: %s\\n' \"$label\" \"$(id -u)\" >&2\n"
        "    exit 113\n"
        "  fi\n"
        "  printf '\\tstate = running\\n\\tpid = %s\\n\\tlast exit code = %s\\n' \\\n"
        "    \"${AICX_SELFTEST_JOB_PID:-4242}\" \"${AICX_SELFTEST_LAST_EXIT:-(never exited)}\"\n"
        "  exit 0\n"
        "fi\n"
        "if [ \"${1:-}\" = print-disabled ]; then\n"
        "  printf 'disabled services = {\\n'\n"
        "  if [ -n \"${AICX_SELFTEST_DISABLED_LABEL:-}\" ]; then\n"
        "    printf '\\t\"%s\" => disabled\\n' \"$AICX_SELFTEST_DISABLED_LABEL\"\n"
        "  fi\n"
        "  printf '}\\n'\n"
        "  exit 0\n"
        "fi\n"
        "if [ \"${1:-}\" = bootout ]; then\n"
        "  label=${2##*/}\n"
        "  rm -f \"$AICX_SELFTEST_LAUNCHCTL_STATE/$label\"\n"
        "  exit 0\n"
        "fi\n"
        "if [ \"${1:-}\" = bootstrap ]; then\n"
        "  target=${3:-}\n"
        "  label=${target##*/}\n"
        "  label=${label%.plist}\n"
        "  if [ -n \"${AICX_SELFTEST_EXPECT_FILE_AT_BOOTSTRAP:-}\" ]; then\n"
        "    if [ -e \"$AICX_SELFTEST_EXPECT_FILE_AT_BOOTSTRAP\" ]; then\n"
        "      printf 'bootstrap-presence=present\\n' >> \"$AICX_SELFTEST_LAUNCHCTL_LOG\"\n"
        "    else\n"
        "      printf 'bootstrap-presence=missing\\n' >> \"$AICX_SELFTEST_LAUNCHCTL_LOG\"\n"
        "    fi\n"
        "  fi\n"
        "  fail=0\n"
        "  [ \"${AICX_SELFTEST_FAIL_BOOTSTRAP_ONCE:-0}\" = 1 ] && fail=1\n"
        "  [ \"${AICX_SELFTEST_FAIL_BOOTSTRAP_LABEL:-}\" = \"$label\" ] && fail=1\n"
        "  if [ \"$fail\" = 1 ]; then\n"
        "    count=0\n"
        "    [ -f \"$AICX_SELFTEST_BOOTSTRAP_MARKER\" ] && count=\"$(cat \"$AICX_SELFTEST_BOOTSTRAP_MARKER\")\"\n"
        "    if [ \"$count\" -lt \"${AICX_SELFTEST_FAIL_BOOTSTRAP_COUNT:-1}\" ]; then\n"
        "      echo $((count + 1)) > \"$AICX_SELFTEST_BOOTSTRAP_MARKER\"\n"
        "      echo 'Bootstrap failed: 5: Input/output error' >&2\n"
        "      exit 1\n"
        "    fi\n"
        "  fi\n"
        "  [ \"${AICX_SELFTEST_BOOTSTRAP_DROPS_JOB:-0}\" = 1 ] && exit 0\n"
        "  : > \"$AICX_SELFTEST_LAUNCHCTL_STATE/$label\"\n"
        "  exit 0\n"
        "fi\n"
        "exit 0\n",
        encoding="utf-8",
    )
    launchctl.chmod(0o755)

    lsof_log = tmp / "lsof.log"
    lsof = fake_bin / "lsof"
    lsof.write_text(
        "#!/bin/sh\n"
        "printf '%s\\n' \"$*\" >> \"$AICX_SELFTEST_LSOF_LOG\"\n"
        "printf 'p%s\\n' \"${AICX_SELFTEST_LISTENER_PID:-${AICX_SELFTEST_JOB_PID:-4242}}\"\n",
        encoding="utf-8",
    )
    lsof.chmod(0o755)

    ps = fake_bin / "ps"
    ps.write_text(
        "#!/bin/sh\n"
        "pid=\n"
        "while [ \"$#\" -gt 0 ]; do\n"
        "  if [ \"$1\" = -p ]; then shift; pid=${1:-}; fi\n"
        "  shift\n"
        "done\n"
        "if [ \"$pid\" = \"${AICX_SELFTEST_LISTENER_PID:-}\" ]; then\n"
        "  printf '%s\\n' \"${AICX_SELFTEST_LISTENER_PARENT_PID:-1}\"\n"
        "else\n"
        "  printf '1\\n'\n"
        "fi\n",
        encoding="utf-8",
    )
    ps.chmod(0o755)

    curl_log = tmp / "curl.log"
    curl = fake_bin / "curl"
    curl.write_text(
        "#!/bin/sh\n"
        "printf '%s\\n' \"$*\" >> \"$AICX_SELFTEST_CURL_LOG\"\n"
        "[ \"${AICX_SELFTEST_FAIL_HEALTH:-0}\" = 1 ] && exit 22\n"
        "printf '200'\n",
        encoding="utf-8",
    )
    curl.chmod(0o755)

    env = os.environ | {
        "HOME": str(home),
        "PATH": f"{fake_bin}:{os.environ['PATH']}",
        "AICX_BIN": str(launcher),
        "AICX_RUNTIME_HEALTH_ATTEMPTS": "1",
        "AICX_SELFTEST_CALLS": str(calls),
        "AICX_SELFTEST_LAUNCHCTL_LOG": str(launchctl_log),
        "AICX_SELFTEST_BOOTSTRAP_MARKER": str(launchctl_marker),
        "AICX_SELFTEST_LAUNCHCTL_STATE": str(launchctl_state),
        "AICX_SELFTEST_CURL_LOG": str(curl_log),
        "AICX_SELFTEST_LSOF_LOG": str(lsof_log),
        "AICX_PLIST_SECRET_HELPER": str(ROOT / "tools/plist_secret_migrate.py"),
    }
    return agents, launcher, env, launchctl_log, curl_log


def run_repair(env: dict[str, str], *, check: bool = True) -> subprocess.CompletedProcess[str]:
    command = ["bash", str(SCRIPT)]
    if os.uname().sysname != "Darwin":
        # Mock the absolute macOS API and scratch allocation; all test artifacts
        # stay under the repository fixture, never the host's temporary directory.
        source = SCRIPT.read_text().replace(
            '/usr/libexec/PlistBuddy -c "Set :Label $LABEL" "$CANONICAL_PLIST"',
            'plutil -replace Label -string "$LABEL" "$CANONICAL_PLIST"',
        ).replace(
            'BACKUP_PLIST="$(mktemp "${TMPDIR:-/tmp}/aicx-mcp-plist.XXXXXX")"',
            'BACKUP_PLIST="$CANONICAL_PLIST.repair-backup.$$"\n'
            '(umask 077; set -o noclobber; : > "$BACKUP_PLIST")',
        ).replace(
            'LEGACY_ARCHIVE="$(mktemp "${LEGACY_PLIST}.migrated.$(date -u +%Y%m%dT%H%M%SZ).XXXXXX")"',
            'LEGACY_ARCHIVE="${LEGACY_PLIST}.migrated.fixture.$$"\n'
            '  (umask 077; set -o noclobber; : > "$LEGACY_ARCHIVE")',
        )
        command = ["bash", "-c", source]
    return subprocess.run(
        command,
        env=env,
        check=check,
        capture_output=True,
        text=True,
    )


def assert_common_plist_preserved(before: dict, after: dict) -> None:
    for key in (
        "EnvironmentVariables",
        "KeepAlive",
        "StandardOutPath",
        "StandardErrorPath",
    ):
        assert after[key] == before[key], f"repair changed operator-owned plist key {key}"


def launchctl_state(env: dict[str, str], label: str) -> Path:
    return Path(env["AICX_SELFTEST_LAUNCHCTL_STATE"]) / label


def mcp_down_error(plist_path: Path) -> str:
    domain = f"gui/{os.getuid()}"
    return (
        f"Error: previous MCP plist restored at {plist_path}, but launchd could not "
        f"reload the service — MCP is DOWN until you run: launchctl bootstrap "
        f"{domain} {plist_path}"
    )


def test_clean_reader_and_scheduler(tmp: Path) -> None:
    agents, launcher, env, _, curl_log = fixture(tmp)
    plist_path = agents / "com.loctree.aicx.mcp.plist"
    original_args = [
        "/stale/aicx",
        "serve",
        "--transport",
        "http",
        "--host",
        "192.0.2.44",
        "--port",
        "9044",
        "--require-auth",
        "--auth-token",
        "fixture-token",
        "--allowed-host",
        "localhost",
        "--allowed-host",
        "tailnet.example",
        "--verbose",
        "--no-auto-refresh",
    ]
    write_plist(plist_path, "com.loctree.aicx.mcp", original_args)
    before = plistlib.loads(plist_path.read_bytes())

    result = run_repair(env)
    repaired = plistlib.loads(plist_path.read_bytes())
    assert repaired["ProgramArguments"] == [str(launcher), *original_args[1:]]
    assert repaired["ProgramArguments"].count("--no-auto-refresh") == 1
    assert "--experimental-auto-refresh" not in repaired["ProgramArguments"]
    assert_common_plist_preserved(before, repaired)
    assert "is ready at http://192.0.2.44:9044/health" in result.stdout
    assert "--no-auto-refresh" in result.stdout
    assert "http://192.0.2.44:9044/health" in curl_log.read_text(encoding="utf-8")
    assert "-iTCP@192.0.2.44:9044" in Path(
        env["AICX_SELFTEST_LSOF_LOG"]
    ).read_text(encoding="utf-8")

    # A current reader is already the fixed point: another repair may reload it,
    # but it must not change its plist contract or duplicate the reader flag.
    run_repair(env)
    assert plistlib.loads(plist_path.read_bytes()) == repaired

    if os.uname().sysname != "Darwin":
        return  # The scheduler's macOS-specific contract is tested on Darwin.

    subprocess.run(
        ["bash", str(SCHEDULER_SCRIPT)],
        env=env,
        check=True,
        capture_output=True,
        text=True,
    )
    scheduler_path = agents / "com.loctree.aicx.reindex.plist"
    scheduler = plistlib.loads(scheduler_path.read_bytes())
    assert scheduler["ProgramArguments"] == [str(launcher), "maintain", "--scheduled"]
    scheduler_env = scheduler.get("EnvironmentVariables") or {}
    assert not any(
        key.upper().endswith(("API_KEY", "TOKEN", "SECRET", "PASSWORD"))
        for key in scheduler_env
    ), f"scheduler plist must not carry secret env keys: {scheduler_env}"

    calls = Path(env["AICX_SELFTEST_CALLS"])
    subprocess.run(scheduler["ProgramArguments"], env=env, check=True, capture_output=True)
    assert calls.read_text(encoding="utf-8").splitlines() == [
        "maintain --scheduled",
    ]


def test_experimental_writer_becomes_reader(tmp: Path) -> None:
    agents, launcher, env, _, _ = fixture(tmp)
    plist_path = agents / "com.loctree.aicx.mcp.plist"
    original_args = [
        "/stale/aicx",
        "serve",
        "--transport",
        "http",
        "--host",
        "127.0.0.1",
        "--port",
        "8044",
        "--allowed-host",
        "localhost",
        "--no-require-auth",
        "--experimental-auto-refresh",
        "--refresh-interval-seconds",
        "17",
        "--experimental-auto-refresh",
    ]
    write_plist(plist_path, "com.loctree.aicx.mcp", original_args)

    run_repair(env)
    args = plistlib.loads(plist_path.read_bytes())["ProgramArguments"]
    assert args == [
        str(launcher),
        "serve",
        "--transport",
        "http",
        "--host",
        "127.0.0.1",
        "--port",
        "8044",
        "--allowed-host",
        "localhost",
        "--refresh-interval-seconds",
        "17",
        "--no-auto-refresh",
    ]


def test_existing_hybrid_launcher_is_preserved(tmp: Path) -> None:
    agents, launcher, env, _, _ = fixture(tmp)
    custom = launcher.parent / "custom-aicx"
    custom.write_bytes(launcher.read_bytes())
    custom.chmod(0o755)
    plist_path = agents / "com.loctree.aicx.mcp.plist"
    write_plist(plist_path, "com.loctree.aicx.mcp", [str(custom), "serve", "--port", "8044"])
    env.pop("AICX_BIN")
    run_repair(env)
    assert plistlib.loads(plist_path.read_bytes())["ProgramArguments"][:2] == [str(custom), "serve"]


def test_explicit_standalone_launcher_migrates_to_hybrid(tmp: Path) -> None:
    agents, launcher, env, _, _ = fixture(tmp)
    standalone = launcher.parent / "aicx-mcp"
    standalone.write_bytes(launcher.read_bytes())
    standalone.chmod(0o755)
    plist_path = agents / "com.loctree.aicx.mcp.plist"
    write_plist(plist_path, "com.loctree.aicx.mcp", [str(standalone), "--port", "8044"])
    run_repair(env | {"AICX_BIN": str(standalone)})
    assert plistlib.loads(plist_path.read_bytes())["ProgramArguments"][:2] == [str(launcher), "serve"]
    original = plist_path.read_bytes()
    launcher.unlink()
    result = run_repair(env | {"AICX_BIN": str(standalone)}, check=False)
    assert result.returncode != 0
    assert plist_path.read_bytes() == original


def test_legacy_missing_serve_uses_native_subcommand(tmp: Path) -> None:
    agents, launcher, env, _, _ = fixture(tmp)
    legacy_path = agents / "io.vetcoders.aicx.mcp.plist"
    canonical_path = agents / "com.loctree.aicx.mcp.plist"
    original_args = [
        "/stale/aicx-mcp",
        "--transport",
        "http",
        "--host",
        "127.0.0.1",
        "--port",
        "8044",
        "--no-require-auth",
        "--experimental-auto-refresh",
    ]
    write_plist(legacy_path, "io.vetcoders.aicx.mcp", original_args)
    legacy_original = legacy_path.read_bytes()
    prior_archive = agents / "io.vetcoders.aicx.mcp.plist.migrated.prior"
    prior_archive.write_bytes(b"prior archive sentinel\n")

    result = run_repair(env)
    repaired = plistlib.loads(canonical_path.read_bytes())
    assert repaired["Label"] == "com.loctree.aicx.mcp"
    assert repaired["ProgramArguments"] == [
        str(launcher),
        "serve",
        "--transport",
        "http",
        "--host",
        "127.0.0.1",
        "--port",
        "8044",
        "--no-auto-refresh",
    ]
    assert not legacy_path.exists()
    assert prior_archive.read_bytes() == b"prior archive sentinel\n"
    archives = list(agents.glob("io.vetcoders.aicx.mcp.plist.migrated.*"))
    migrated = [path for path in archives if path != prior_archive]
    assert len(migrated) == 1
    assert migrated[0].read_bytes() == legacy_original
    assert f"legacy MCP plist archived: {migrated[0]}" in result.stdout
    assert not launchctl_state(env, "io.vetcoders.aicx.mcp").exists()


def secret_canary() -> str:
    return "fixture-" + ("S" * 24)


def assert_secret_unprinted(result: subprocess.CompletedProcess[str], *values: str) -> None:
    for value in values:
        assert value not in result.stdout
        assert value not in result.stderr


def assert_secrets_file(path: Path, expected_line: str) -> None:
    assert path.is_file()
    assert not path.is_symlink()
    assert stat.S_IMODE(path.stat().st_mode) == 0o600
    assert expected_line in path.read_text(encoding="utf-8")


def test_legacy_secret_env_is_stripped_on_rollback_and_archive(tmp: Path) -> None:
    for mode in ("rollback", "archive"):
        case_dir = tmp / mode
        agents, _, env, _, _ = fixture(case_dir)
        legacy_path = agents / "io.vetcoders.aicx.mcp.plist"
        canonical_path = agents / "com.loctree.aicx.mcp.plist"
        canary_val = secret_canary()
        plist_home = case_dir / "plist-home"
        decoy_home = case_dir / "env-home"
        legacy_path.write_bytes(
            plistlib.dumps(
                {
                    "Label": "io.vetcoders.aicx.mcp",
                    "ProgramArguments": ["/stale/aicx", "serve", "--transport", "http", "--port", "8044"],
                    "EnvironmentVariables": {
                        "PATH": "/fixture/bin:/usr/bin:/bin",
                        "RUST_LOG": "mcp.audit=info",
                        "AICX_HOME": str(plist_home),
                        "LIBRAXIS_API_KEY": canary_val,
                    },
                    "KeepAlive": True,
                    "StandardOutPath": "/fixture/log/aicx.log",
                    "StandardErrorPath": "/fixture/log/aicx.log",
                },
                sort_keys=False,
            )
        )
        run_env = env | {"AICX_HOME": str(decoy_home), "AICX_SELFTEST_FAIL_HEALTH": "1" if mode == "rollback" else "0"}
        secrets = plist_home / "secrets.env"
        if mode == "rollback":
            launchctl_state(env, "io.vetcoders.aicx.mcp").touch()
            result = run_repair(run_env, check=False)
            assert result.returncode != 0
            assert not canonical_path.exists()
            restored_raw = legacy_path.read_text(encoding="utf-8")
            assert canary_val not in restored_raw
            restored = plistlib.loads(legacy_path.read_bytes())
            assert "LIBRAXIS_API_KEY" not in restored["EnvironmentVariables"]
            assert restored["EnvironmentVariables"]["AICX_HOME"] == str(plist_home)
        else:
            result = run_repair(run_env)
            assert f"moved secret env key LIBRAXIS_API_KEY from plist to {secrets}" in result.stdout
            assert not legacy_path.exists()
            archives = list(agents.glob("io.vetcoders.aicx.mcp.plist.migrated.*"))
            assert len(archives) == 1
            assert canary_val not in archives[0].read_text(encoding="utf-8")
            assert canary_val not in canonical_path.read_text(encoding="utf-8")
        assert_secret_unprinted(result, canary_val)
        assert f"moved secret env key LIBRAXIS_API_KEY from plist to {secrets}" in result.stdout
        assert_secrets_file(secrets, f'LIBRAXIS_API_KEY="{canary_val}"')
        text = secrets.read_text(encoding="utf-8")
        assert text.startswith("# aicx manages this file. It must never be committed.\n")
        assert not (decoy_home / "secrets.env").exists()


def write_secret_plist(path: Path, label: str, args: list[str], env: dict[str, str]) -> None:
    path.write_bytes(
        plistlib.dumps(
            {
                "Label": label,
                "ProgramArguments": args,
                "EnvironmentVariables": env,
            },
            sort_keys=False,
        )
    )


def test_existing_secrets_env_is_preserved_and_not_overwritten(tmp: Path) -> None:
    agents, _, env, _, _ = fixture(tmp)
    plist_path = agents / "com.loctree.aicx.mcp.plist"
    canary_val = secret_canary()
    fresh = "fresh-token-value"
    plist_home = tmp / "plist-home"
    plist_home.mkdir()
    secrets = plist_home / "secrets.env"
    original = (
        "# keep me\n"
        "OTHER_TOKEN=already-there\n"
        "LIBRAXIS_API_KEY=already-present\n"
        'EQUAL_TOKEN="same-value"\n'
    )
    secrets.write_text(original, encoding="utf-8")
    secrets.chmod(0o644)
    write_secret_plist(
        plist_path,
        "com.loctree.aicx.mcp",
        ["/stale/aicx", "serve", "--transport", "http", "--port", "8044"],
        {
            "PATH": "/fixture/bin:/usr/bin:/bin",
            "AICX_HOME": str(plist_home),
            "LIBRAXIS_API_KEY": canary_val,
            "FRESH_API_KEY": fresh,
            "EQUAL_TOKEN": "same-value",
        },
    )

    result = run_repair(env | {"AICX_HOME": str(tmp / "env-home")})
    text = secrets.read_text(encoding="utf-8")
    assert text.startswith(original)
    assert text.count("LIBRAXIS_API_KEY=") == 1
    assert "LIBRAXIS_API_KEY=already-present" in text
    assert text.count('EQUAL_TOKEN="same-value"') == 1
    assert canary_val not in text
    assert 'FRESH_API_KEY="fresh-token-value"' in text
    assert stat.S_IMODE(secrets.stat().st_mode) == 0o600
    repaired = plistlib.loads(plist_path.read_bytes())
    assert repaired["EnvironmentVariables"]["LIBRAXIS_API_KEY"] == canary_val
    assert "FRESH_API_KEY" not in repaired["EnvironmentVariables"]
    assert "EQUAL_TOKEN" not in repaired["EnvironmentVariables"]
    assert (
        "kept LIBRAXIS_API_KEY in plist: secrets.env holds a different value"
        in result.stdout
    )
    assert f"kept existing EQUAL_TOKEN in {secrets}; removed it from plist" in result.stdout
    assert f"moved secret env key FRESH_API_KEY from plist to {secrets}" in result.stdout
    assert_secret_unprinted(result, canary_val, fresh, "already-present", "same-value")


def test_symlinked_secrets_env_keeps_the_plist_key(tmp: Path) -> None:
    agents, _, env, _, _ = fixture(tmp)
    plist_path = agents / "com.loctree.aicx.mcp.plist"
    canary_val = secret_canary()
    plist_home = tmp / "plist-home"
    plist_home.mkdir()
    target = tmp / "real-secrets.env"
    target.write_text("OTHER=keep\n", encoding="utf-8")
    target.chmod(0o600)
    secrets = plist_home / "secrets.env"
    secrets.symlink_to(target)
    write_secret_plist(
        plist_path,
        "com.loctree.aicx.mcp",
        ["/stale/aicx", "serve", "--transport", "http", "--port", "8044"],
        {
            "PATH": "/fixture/bin:/usr/bin:/bin",
            "AICX_HOME": str(plist_home),
            "LIBRAXIS_API_KEY": canary_val,
        },
    )

    result = run_repair(env)
    repaired = plistlib.loads(plist_path.read_bytes())
    assert repaired["EnvironmentVariables"]["LIBRAXIS_API_KEY"] == canary_val
    assert secrets.is_symlink()
    assert target.read_text(encoding="utf-8") == "OTHER=keep\n"
    assert f"kept LIBRAXIS_API_KEY in plist:" in result.stdout
    assert "symlink" in result.stdout
    assert_secret_unprinted(result, canary_val)


def test_secret_migration_uses_env_then_default_home(tmp: Path) -> None:
    canary_val = secret_canary()
    agents, _, env, _, _ = fixture(tmp / "from-env")
    env_home = tmp / "from-env" / "explicit-home"
    plist_path = agents / "com.loctree.aicx.mcp.plist"
    write_secret_plist(
        plist_path,
        "com.loctree.aicx.mcp",
        ["/stale/aicx", "serve", "--transport", "http", "--port", "8044"],
        {"PATH": "/fixture/bin:/usr/bin:/bin", "LIBRAXIS_API_KEY": canary_val},
    )
    result = run_repair(env | {"AICX_HOME": str(env_home)})
    secrets = env_home / "secrets.env"
    assert_secrets_file(secrets, f'LIBRAXIS_API_KEY="{canary_val}"')
    assert not (Path(env["HOME"]) / ".aicx" / "secrets.env").exists()
    assert_secret_unprinted(result, canary_val)

    agents, _, env, _, _ = fixture(tmp / "from-default")
    plist_path = agents / "com.loctree.aicx.mcp.plist"
    write_secret_plist(
        plist_path,
        "com.loctree.aicx.mcp",
        ["/stale/aicx", "serve", "--transport", "http", "--port", "8044"],
        {"PATH": "/fixture/bin:/usr/bin:/bin", "TOKEN": canary_val},
    )
    default_env = dict(env)
    default_env.pop("AICX_HOME", None)
    result = run_repair(default_env)
    secrets = Path(default_env["HOME"]) / ".aicx" / "secrets.env"
    assert_secrets_file(secrets, f'TOKEN="{canary_val}"')
    assert_secret_unprinted(result, canary_val)


def run_migrate_helper(
    plist: Path, env: dict[str, str], policy: str = "plist"
) -> subprocess.CompletedProcess[str]:
    return subprocess.run(
        [
            sys.executable,
            "-I",
            str(ROOT / "tools/plist_secret_migrate.py"),
            "migrate",
            str(plist),
            "report",
            policy,
        ],
        env=env,
        capture_output=True,
        text=True,
        check=False,
    )


def test_unquotable_and_oversized_secrets_stay_in_the_plist(tmp: Path) -> None:
    home = tmp / "home"
    home.mkdir(parents=True)
    env = os.environ.copy()
    env["HOME"] = str(home)
    env.pop("AICX_HOME", None)
    plist = tmp / "unit.plist"
    newline_value = "line-one\nline-two"
    both_quotes = "a\"b'c"
    write_secret_plist(
        plist,
        "com.loctree.aicx.mcp",
        ["/bin/aicx"],
        {
            "AICX_HOME": str(tmp / "aicx-home"),
            "LIBRAXIS_API_KEY": newline_value,
            "OTHER_TOKEN": both_quotes,
        },
    )
    before = plist.read_bytes()
    result = run_migrate_helper(plist, env)
    assert result.returncode == 3
    assert plist.read_bytes() == before
    assert not (tmp / "aicx-home" / "secrets.env").exists()
    assert "kept LIBRAXIS_API_KEY in plist:" in result.stdout
    assert "kept OTHER_TOKEN in plist:" in result.stdout
    assert "value cannot be stored on one secrets.env line" in result.stdout
    assert_secret_unprinted(result, newline_value, both_quotes)

    aicx_home = tmp / "sized-home"
    aicx_home.mkdir()
    secrets = aicx_home / "secrets.env"
    secrets.write_bytes(b"#\n" * (131072 // 2))
    secrets.chmod(0o600)
    sized = tmp / "sized.plist"
    write_secret_plist(
        sized,
        "com.loctree.aicx.mcp",
        ["/bin/aicx"],
        {"AICX_HOME": str(aicx_home), "LIBRAXIS_API_KEY": "plain-value"},
    )
    sized_before = sized.read_bytes()
    secrets_before = secrets.read_bytes()
    result = run_migrate_helper(sized, env)
    assert result.returncode == 3
    assert sized.read_bytes() == sized_before
    assert secrets.read_bytes() == secrets_before
    assert "kept LIBRAXIS_API_KEY in plist:" in result.stdout
    assert "would exceed the size cap" in result.stdout
    assert "131072" not in result.stdout
    assert "plain-value" not in result.stdout
    assert "plain-value" not in result.stderr

    configured = tmp / "configured-home"
    configured.mkdir()
    (configured / ".aicx").mkdir()
    (configured / ".aicx" / "config.toml").write_text(
        '[storage]\nhome = "../not-allowed"\n',
        encoding="utf-8",
    )
    invalid = tmp / "invalid-config.plist"
    write_secret_plist(
        invalid,
        "com.loctree.aicx.mcp",
        ["/bin/aicx"],
        {"API_KEY": "config-canary"},
    )
    invalid_before = invalid.read_bytes()
    result = run_migrate_helper(invalid, env | {"HOME": str(configured)})
    assert result.returncode == 3
    assert invalid.read_bytes() == invalid_before
    assert "kept API_KEY in plist:" in result.stdout
    assert "invalid [storage].home" in result.stdout
    assert "config-canary" not in result.stdout
    assert "config-canary" not in result.stderr
    assert not (configured / ".aicx" / "secrets.env").exists()

    landed = tmp / "landed-home"
    user_home = tmp / "bootstrap-user"
    (user_home / ".aicx").mkdir(parents=True)
    (user_home / ".aicx" / "config.toml").write_text(
        "[other]\nhome = "
        + '"'
        + str(tmp / "wrong-home")
        + '"\n\n[storage]\nhome = "'
        + str(landed)
        + '"\n',
        encoding="utf-8",
    )
    configured_plist = tmp / "configured-home.plist"
    configured_canary = "configured-home-canary"
    write_secret_plist(
        configured_plist,
        "com.loctree.aicx.mcp",
        ["/bin/aicx"],
        {"API_KEY": configured_canary},
    )
    result = run_migrate_helper(configured_plist, env | {"HOME": str(user_home)})
    assert result.returncode == 0
    assert_secrets_file(landed / "secrets.env", f'API_KEY="{configured_canary}"')
    assert "API_KEY" not in plistlib.loads(configured_plist.read_bytes())["EnvironmentVariables"]
    assert not (tmp / "wrong-home" / "secrets.env").exists()
    assert not (user_home / ".aicx" / "secrets.env").exists()
    assert_secret_unprinted(result, configured_canary)


def test_different_quoted_value_stays_in_the_plist(tmp: Path) -> None:
    home = tmp / "aicx-home"
    home.mkdir(parents=True)
    env = os.environ.copy()
    env["HOME"] = str(tmp / "user-home")
    env.pop("AICX_HOME", None)
    secrets = home / "secrets.env"
    original = 'LIBRAXIS_API_KEY="old"\n'
    secrets.write_text(original, encoding="utf-8")
    secrets.chmod(0o600)
    plist = tmp / "rotated.plist"
    write_secret_plist(
        plist,
        "com.loctree.aicx.mcp",
        ["/bin/aicx"],
        {"AICX_HOME": str(home), "LIBRAXIS_API_KEY": "new"},
    )
    before_mode = stat.S_IMODE(secrets.stat().st_mode)
    result = run_migrate_helper(plist, env)
    assert result.returncode == 3
    assert secrets.read_text(encoding="utf-8") == original
    assert stat.S_IMODE(secrets.stat().st_mode) == before_mode
    kept = plistlib.loads(plist.read_bytes())["EnvironmentVariables"]["LIBRAXIS_API_KEY"]
    assert kept == "new"
    assert "kept LIBRAXIS_API_KEY in plist: secrets.env holds a different value" in result.stdout
    # "holds" contains the letters of the file value; compare the values themselves.
    visible = (result.stdout + "\n" + result.stderr).replace("holds", "")
    assert '"old"' not in visible
    assert "=old" not in visible
    assert "new" not in visible


def test_helper_crash_keeps_the_key_and_repair_completes(tmp: Path) -> None:
    agents, launcher, env, _, _ = fixture(tmp)
    plist_path = agents / "com.loctree.aicx.mcp.plist"
    canary_val = secret_canary()
    write_secret_plist(
        plist_path,
        "com.loctree.aicx.mcp",
        ["/stale/aicx", "serve", "--transport", "http", "--port", "8044"],
        {
            "PATH": "/fixture/bin:/usr/bin:/bin",
            "LIBRAXIS_API_KEY": canary_val,
        },
    )
    helper = tmp / "crash_helper.py"
    helper.write_text("import sys\nraise SystemExit(2)\n", encoding="utf-8")
    result = run_repair(env | {"AICX_PLIST_SECRET_HELPER": str(helper)})
    repaired = plistlib.loads(plist_path.read_bytes())
    assert repaired["EnvironmentVariables"]["LIBRAXIS_API_KEY"] == canary_val
    assert repaired["ProgramArguments"][0] == str(launcher)
    assert "kept secret env keys in plist: migration helper failed" in result.stdout
    assert "is ready at http://127.0.0.1:8044/health" in result.stdout
    assert not (Path(env["HOME"]) / ".aicx" / "secrets.env").exists()
    assert_secret_unprinted(result, canary_val)


def test_scheduler_helper_crash_does_not_replace_the_plist(tmp: Path) -> None:
    agents, _, env, _, _ = fixture(tmp)
    plist = agents / "com.loctree.aicx.reindex.plist"
    canary_val = secret_canary()
    write_secret_plist(
        plist,
        "com.loctree.aicx.reindex",
        ["/old/aicx", "index"],
        {"LIBRAXIS_API_KEY": canary_val},
    )
    original = plist.read_bytes()
    helper = tmp / "crash_helper.py"
    helper.write_text("import sys\nraise SystemExit(2)\n", encoding="utf-8")
    result = run_scheduler(
        env | {"AICX_PLIST_SECRET_HELPER": str(helper)},
        check=False,
    )
    assert result.returncode != 0
    assert plist.read_bytes() == original
    assert "kept secret env keys in plist: migration helper failed" in result.stdout
    assert "was not replaced" in result.stderr
    assert not (Path(env["HOME"]) / ".aicx" / "secrets.env").exists()
    assert_secret_unprinted(result, canary_val)


def run_scheduler(
    env: dict[str, str], *, check: bool = True
) -> subprocess.CompletedProcess[str]:
    return subprocess.run(
        ["bash", str(SCHEDULER_SCRIPT)],
        env=env,
        check=check,
        capture_output=True,
        text=True,
    )


def test_scheduler_migrates_secrets_before_replace(tmp: Path) -> None:
    agents, _, env, _, _ = fixture(tmp)
    plist = agents / "com.loctree.aicx.reindex.plist"
    canary_val = secret_canary()
    plist_home = tmp / "plist-home"
    decoy_home = tmp / "env-home"
    write_secret_plist(
        plist,
        "com.loctree.aicx.reindex",
        ["/old/aicx", "index"],
        {
            "PATH": "/fixture/bin",
            "AICX_HOME": str(plist_home),
            "LIBRAXIS_API_KEY": canary_val,
        },
    )
    run_env = dict(env)
    run_env.pop("AICX_HOME", None)
    run_env["AICX_HOME"] = str(decoy_home)
    result = run_scheduler(run_env)
    repaired = plistlib.loads(plist.read_bytes())
    assert repaired["EnvironmentVariables"].get("AICX_HOME") == str(decoy_home)
    assert "LIBRAXIS_API_KEY" not in repaired["EnvironmentVariables"]
    assert canary_val not in plist.read_text(encoding="utf-8")
    secrets = decoy_home / "secrets.env"
    assert_secrets_file(secrets, f'LIBRAXIS_API_KEY="{canary_val}"')
    assert f"moved secret env key LIBRAXIS_API_KEY from plist to {secrets}" in result.stdout
    assert not (plist_home / "secrets.env").exists()
    assert_secret_unprinted(result, canary_val)


def test_scheduler_rollback_does_not_restore_plaintext_secrets(tmp: Path) -> None:
    agents, _, env, _, _ = fixture(tmp)
    plist = agents / "com.loctree.aicx.reindex.plist"
    canary_val = secret_canary()
    plist_home = tmp / "plist-home"
    write_secret_plist(
        plist,
        "com.loctree.aicx.reindex",
        ["/old/aicx", "index"],
        {
            "PATH": "/fixture/bin",
            "AICX_HOME": str(plist_home),
            "LIBRAXIS_API_KEY": canary_val,
        },
    )
    original = plist.read_bytes()
    launchctl_state(env, "com.loctree.aicx.reindex").touch()
    run_env = dict(env)
    run_env.pop("AICX_HOME", None)
    run_env["AICX_SELFTEST_FAIL_BOOTSTRAP_LABEL"] = "com.loctree.aicx.reindex"
    run_env["AICX_RUNTIME_BOOTSTRAP_ATTEMPTS"] = "1"
    result = run_scheduler(run_env, check=False)
    assert result.returncode != 0
    restored = plist.read_bytes()
    assert restored != original
    assert canary_val not in restored.decode("utf-8", errors="replace")
    parsed = plistlib.loads(restored)
    assert "LIBRAXIS_API_KEY" not in parsed.get("EnvironmentVariables", {})
    # The restored unit must name the directory that received the credential.
    # Clearing AICX_HOME would let a HOME override on this plist hide it.
    secrets_home = Path(run_env["HOME"]) / ".aicx"
    assert parsed.get("EnvironmentVariables", {}).get("AICX_HOME") == str(secrets_home)
    secrets = secrets_home / "secrets.env"
    assert_secrets_file(secrets, f'LIBRAXIS_API_KEY="{canary_val}"')
    assert not (plist_home / "secrets.env").exists()
    assert_secret_unprinted(result, canary_val)


def test_scheduler_symlink_does_not_replace_the_plist(tmp: Path) -> None:
    agents, _, env, _, _ = fixture(tmp)
    plist = agents / "com.loctree.aicx.reindex.plist"
    canary_val = secret_canary()
    run_env = dict(env)
    run_env.pop("AICX_HOME", None)
    # The replacement job resolves the bootstrap default, not the old plist's home.
    destination = Path(run_env["HOME"]) / ".aicx"
    destination.mkdir(parents=True)
    target = tmp / "real-secrets.env"
    target.write_text("OTHER=keep\n", encoding="utf-8")
    target.chmod(0o600)
    secrets = destination / "secrets.env"
    secrets.symlink_to(target)
    plist_home = tmp / "plist-home"
    write_secret_plist(
        plist,
        "com.loctree.aicx.reindex",
        ["/old/aicx", "index"],
        {
            "AICX_HOME": str(plist_home),
            "LIBRAXIS_API_KEY": canary_val,
        },
    )
    original = plist.read_bytes()
    result = run_scheduler(run_env, check=False)
    assert result.returncode != 0
    assert plist.read_bytes() == original
    assert secrets.is_symlink()
    assert target.read_text(encoding="utf-8") == "OTHER=keep\n"
    assert "kept LIBRAXIS_API_KEY in plist:" in result.stdout
    assert "symlink" in result.stdout
    assert "was not replaced" in result.stderr
    assert_secret_unprinted(result, canary_val)


def test_scheduler_missing_helper_keeps_the_secret_plist(tmp: Path) -> None:
    agents, _, env, _, _ = fixture(tmp)
    plist = agents / "com.loctree.aicx.reindex.plist"
    canary_val = secret_canary()
    write_secret_plist(
        plist,
        "com.loctree.aicx.reindex",
        ["/old/aicx", "index"],
        {"LIBRAXIS_API_KEY": canary_val},
    )
    original = plist.read_bytes()
    isolated = tmp / "install-reindex-schedule.sh"
    isolated.write_text(SCHEDULER_SCRIPT.read_text(encoding="utf-8"), encoding="utf-8")
    isolated.chmod(0o755)
    isolated_env = dict(env)
    isolated_env.pop("AICX_PLIST_SECRET_HELPER", None)
    result = subprocess.run(
        ["bash", str(isolated)],
        env=isolated_env,
        capture_output=True,
        text=True,
        check=False,
    )
    assert result.returncode != 0
    assert plist.read_bytes() == original
    assert "migration helper is missing" in result.stdout
    assert not (Path(env["HOME"]) / ".aicx" / "secrets.env").exists()
    assert_secret_unprinted(result, canary_val)


def test_transient_bootstrap_failure_recovers(tmp: Path) -> None:
    # launchd's asynchronous bootout makes the first bootstrap of a just-removed
    # label fail with EIO; the retry must absorb exactly that race.
    agents, launcher, env, launchctl_log, _ = fixture(tmp)
    plist_path = agents / "com.loctree.aicx.mcp.plist"
    write_plist(
        plist_path,
        "com.loctree.aicx.mcp",
        ["/stale/aicx", "serve", "--transport", "http", "--port", "8044"],
    )
    launchctl_state(env, "com.loctree.aicx.mcp").touch()

    result = run_repair(env | {"AICX_SELFTEST_FAIL_BOOTSTRAP_ONCE": "1"})
    assert "is ready at http://127.0.0.1:8044/health" in result.stdout
    args = plistlib.loads(plist_path.read_bytes())["ProgramArguments"]
    assert args[0] == str(launcher)
    assert launchctl_log.read_text(encoding="utf-8").count("bootstrap ") == 2


def test_exhausted_bootstrap_retries_restore_loaded_state(tmp: Path) -> None:
    agents, _, env, launchctl_log, curl_log = fixture(tmp)
    plist_path = agents / "com.loctree.aicx.mcp.plist"
    write_plist(
        plist_path,
        "com.loctree.aicx.mcp",
        ["/stale/aicx", "serve", "--transport", "http", "--port", "8044"],
    )
    original = plist_path.read_bytes()
    launchctl_state(env, "com.loctree.aicx.mcp").touch()

    result = run_repair(
        env
        | {
            "AICX_SELFTEST_FAIL_BOOTSTRAP_ONCE": "1",
            "AICX_SELFTEST_FAIL_BOOTSTRAP_COUNT": "2",
            "AICX_RUNTIME_BOOTSTRAP_ATTEMPTS": "2",
        },
        check=False,
    )
    assert result.returncode != 0
    assert plist_path.read_bytes() == original
    assert "did not load; rolling back" in result.stderr
    domain = f"gui/{os.getuid()}"
    # The failed repair bootstrap carries launchd context, not a bare EIO.
    assert f"launchd diagnostics for {domain}/com.loctree.aicx.mcp:" in result.stderr
    assert "launchctl print: service is not loaded" in result.stderr
    assert "job not listed after 2 attempt(s)" in result.stderr
    # Rollback claims loaded state only after launchd lists the job again.
    assert "previous MCP plist and loaded state restored" in result.stdout
    assert "verified via launchctl print" in result.stdout
    assert launchctl_state(env, "com.loctree.aicx.mcp").exists()
    log_lines = launchctl_log.read_text(encoding="utf-8").splitlines()
    assert log_lines[-1] == f"print {domain}/com.loctree.aicx.mcp"
    assert "Error: previous MCP plist restored" not in result.stderr
    assert launchctl_log.read_text(encoding="utf-8").count("bootstrap ") == 3
    assert not curl_log.exists()


def test_persistent_bootstrap_failure_names_manual_recovery(tmp: Path) -> None:
    agents, _, env, launchctl_log, curl_log = fixture(tmp)
    plist_path = agents / "com.loctree.aicx.mcp.plist"
    write_plist(
        plist_path,
        "com.loctree.aicx.mcp",
        ["/stale/aicx", "serve", "--transport", "http", "--port", "8044"],
    )
    original = plist_path.read_bytes()
    launchctl_state(env, "com.loctree.aicx.mcp").touch()

    result = run_repair(
        env
        | {
            "AICX_SELFTEST_FAIL_BOOTSTRAP_ONCE": "1",
            "AICX_SELFTEST_FAIL_BOOTSTRAP_COUNT": "99",
            "AICX_RUNTIME_BOOTSTRAP_ATTEMPTS": "2",
        },
        check=False,
    )
    assert result.returncode != 0
    assert plist_path.read_bytes() == original
    assert "did not load; rolling back" in result.stderr
    assert "Bootstrap failed: 5: Input/output error" in result.stderr
    assert (
        f"launchd diagnostics for gui/{os.getuid()}/com.loctree.aicx.mcp:"
        in result.stderr
    )
    # Restored file + dead service is an outage: a hard error whose last word
    # is the exact one-line recovery, never a soft warning.
    assert result.stderr.rstrip().splitlines()[-1] == mcp_down_error(plist_path)
    assert "Warning:" not in result.stderr
    assert "loaded state restored" not in result.stdout
    assert not launchctl_state(env, "com.loctree.aicx.mcp").exists()
    assert launchctl_log.read_text(encoding="utf-8").count("bootstrap ") == 4
    assert not curl_log.exists()


def test_disabled_label_is_named_in_bootstrap_diagnostics(tmp: Path) -> None:
    agents, _, env, _, _ = fixture(tmp)
    plist_path = agents / "com.loctree.aicx.mcp.plist"
    write_plist(
        plist_path,
        "com.loctree.aicx.mcp",
        ["/stale/aicx", "serve", "--transport", "http", "--port", "8044"],
    )
    launchctl_state(env, "com.loctree.aicx.mcp").touch()

    result = run_repair(
        env
        | {
            "AICX_SELFTEST_FAIL_BOOTSTRAP_ONCE": "1",
            "AICX_SELFTEST_FAIL_BOOTSTRAP_COUNT": "99",
            "AICX_RUNTIME_BOOTSTRAP_ATTEMPTS": "1",
            "AICX_SELFTEST_DISABLED_LABEL": "com.loctree.aicx.mcp",
        },
        check=False,
    )
    assert result.returncode != 0
    assert (
        'launchctl print-disabled: "com.loctree.aicx.mcp" => disabled' in result.stderr
    )
    assert result.stderr.rstrip().splitlines()[-1] == mcp_down_error(plist_path)


def test_silent_bootstrap_drop_is_reported_as_down(tmp: Path) -> None:
    # launchctl may exit 0 without the job ever being listed. Loaded state is
    # launchd's listing, so both the repair and the rollback must see the
    # outage and name the recovery even though launchctl printed no error.
    agents, _, env, launchctl_log, curl_log = fixture(tmp)
    plist_path = agents / "com.loctree.aicx.mcp.plist"
    write_plist(
        plist_path,
        "com.loctree.aicx.mcp",
        ["/stale/aicx", "serve", "--transport", "http", "--port", "8044"],
    )
    original = plist_path.read_bytes()
    launchctl_state(env, "com.loctree.aicx.mcp").touch()

    result = run_repair(
        env
        | {
            "AICX_SELFTEST_BOOTSTRAP_DROPS_JOB": "1",
            "AICX_RUNTIME_BOOTSTRAP_ATTEMPTS": "2",
        },
        check=False,
    )
    assert result.returncode != 0
    assert plist_path.read_bytes() == original
    assert "Bootstrap failed" not in result.stderr
    assert "did not load; rolling back" in result.stderr
    assert result.stderr.count("launchctl print: service is not loaded") == 2
    assert result.stderr.rstrip().splitlines()[-1] == mcp_down_error(plist_path)
    assert "loaded state restored" not in result.stdout
    assert not launchctl_state(env, "com.loctree.aicx.mcp").exists()
    assert launchctl_log.read_text(encoding="utf-8").count("bootstrap ") == 4
    assert not curl_log.exists()


def test_rollback_reload_failure_names_each_down_label(tmp: Path) -> None:
    agents, _, env, _, _ = fixture(tmp)
    canonical = agents / "com.loctree.aicx.mcp.plist"
    legacy = agents / "io.vetcoders.aicx.mcp.plist"
    write_plist(
        canonical,
        "com.loctree.aicx.mcp",
        ["/old/canonical", "serve", "--transport", "http", "--port", "8044"],
    )
    write_plist(
        legacy,
        "io.vetcoders.aicx.mcp",
        ["/old/legacy", "--transport", "http", "--port", "8044"],
    )
    launchctl_state(env, "com.loctree.aicx.mcp").touch()
    launchctl_state(env, "io.vetcoders.aicx.mcp").touch()

    result = run_repair(
        env
        | {
            "AICX_SELFTEST_BOOTSTRAP_DROPS_JOB": "1",
            "AICX_RUNTIME_BOOTSTRAP_ATTEMPTS": "1",
        },
        check=False,
    )
    assert result.returncode != 0
    stderr_lines = result.stderr.rstrip().splitlines()
    assert stderr_lines[-2:] == [mcp_down_error(canonical), mcp_down_error(legacy)]
    assert "loaded state restored" not in result.stdout


def test_health_failure_restores_previous_plist(tmp: Path) -> None:
    agents, _, env, launchctl_log, curl_log = fixture(tmp)
    plist_path = agents / "com.loctree.aicx.mcp.plist"
    write_plist(
        plist_path,
        "com.loctree.aicx.mcp",
        ["/stale/aicx", "serve", "--transport", "http", "--port", "8044"],
    )
    original = plist_path.read_bytes()
    assert not launchctl_state(env, "com.loctree.aicx.mcp").exists()

    result = run_repair(
        env
        | {
            "AICX_SELFTEST_FAIL_HEALTH": "1",
            "AICX_SELFTEST_LAST_EXIT": "78: EX_CONFIG",
        },
        check=False,
    )
    assert result.returncode != 0
    assert plist_path.read_bytes() == original
    # The repaired job is still listed when health fails, so its launchd
    # state and exit code reach the operator before rollback boots it out.
    assert "  state = running" in result.stderr
    assert "  last exit code = 78: EX_CONFIG" in result.stderr
    assert "did not own the listening socket and return HTTP 200" in result.stderr
    assert "previous MCP plist restored; previous services remained unloaded" in result.stdout
    assert "loaded state restored" not in result.stdout
    assert not launchctl_state(env, "com.loctree.aicx.mcp").exists()
    assert launchctl_log.read_text(encoding="utf-8").count("bootstrap ") == 1
    assert "http://127.0.0.1:8044/health" in curl_log.read_text(encoding="utf-8")


def test_foreign_http_listener_cannot_mask_bind_failure(tmp: Path) -> None:
    agents, _, env, launchctl_log, curl_log = fixture(tmp)
    plist_path = agents / "com.loctree.aicx.mcp.plist"
    write_plist(
        plist_path,
        "com.loctree.aicx.mcp",
        ["/stale/aicx", "serve", "--transport", "http", "--port", "8044"],
    )
    original = plist_path.read_bytes()
    foreign_env = env | {
        "AICX_SELFTEST_JOB_PID": "4242",
        "AICX_SELFTEST_LISTENER_PID": "9001",
        "AICX_SELFTEST_LISTENER_PARENT_PID": "1",
    }

    result = run_repair(foreign_env, check=False)
    assert result.returncode != 0
    assert plist_path.read_bytes() == original
    assert "did not own the listening socket and return HTTP 200" in result.stderr
    assert "previous MCP plist restored; previous services remained unloaded" in result.stdout
    assert not launchctl_state(env, "com.loctree.aicx.mcp").exists()
    assert "http://127.0.0.1:8044/health" in curl_log.read_text(encoding="utf-8")
    assert "-iTCP@127.0.0.1:8044" in Path(
        env["AICX_SELFTEST_LSOF_LOG"]
    ).read_text(encoding="utf-8")
    assert launchctl_log.read_text(encoding="utf-8").count("bootstrap ") == 1


def test_health_failure_restores_both_labels_and_registrations(tmp: Path) -> None:
    agents, _, env, launchctl_log, _ = fixture(tmp)
    canonical = agents / "com.loctree.aicx.mcp.plist"
    legacy = agents / "io.vetcoders.aicx.mcp.plist"
    write_plist(
        canonical,
        "com.loctree.aicx.mcp",
        ["/old/canonical", "serve", "--transport", "http", "--port", "8044"],
    )
    write_plist(
        legacy,
        "io.vetcoders.aicx.mcp",
        ["/old/legacy", "--transport", "http", "--port", "8044"],
    )
    canonical_original = canonical.read_bytes()
    legacy_original = legacy.read_bytes()
    launchctl_state(env, "io.vetcoders.aicx.mcp").touch()

    result = run_repair(env | {"AICX_SELFTEST_FAIL_HEALTH": "1"}, check=False)
    assert result.returncode != 0
    assert canonical.read_bytes() == canonical_original
    assert legacy.read_bytes() == legacy_original
    assert not launchctl_state(env, "com.loctree.aicx.mcp").exists()
    assert launchctl_state(env, "io.vetcoders.aicx.mcp").exists()
    assert "previous MCP plist and loaded state restored" in result.stdout
    log = launchctl_log.read_text(encoding="utf-8")
    assert log.count("bootstrap ") == 2
    assert str(canonical) in log
    assert str(legacy) in log


def test_descendant_listener_is_owned_by_launchd_job(tmp: Path) -> None:
    agents, _, env, _, _ = fixture(tmp)
    plist_path = agents / "com.loctree.aicx.mcp.plist"
    write_plist(
        plist_path,
        "com.loctree.aicx.mcp",
        ["/stale/aicx", "serve", "--transport", "http", "--port", "8044"],
    )
    descendant_env = env | {
        "AICX_SELFTEST_JOB_PID": "4242",
        "AICX_SELFTEST_LISTENER_PID": "4343",
        "AICX_SELFTEST_LISTENER_PARENT_PID": "4242",
    }

    result = run_repair(descendant_env)
    assert "is ready at http://127.0.0.1:8044/health" in result.stdout


def test_ipv6_wildcard_uses_port_only_socket_ownership(tmp: Path) -> None:
    agents, _, env, _, curl_log = fixture(tmp)
    plist_path = agents / "com.loctree.aicx.mcp.plist"
    write_plist(
        plist_path,
        "com.loctree.aicx.mcp",
        [
            "/stale/aicx",
            "serve",
            "--transport",
            "http",
            "--host",
            "::",
            "--port",
            "8044",
            "--require-auth",
        ],
    )

    result = run_repair(env)
    assert "is ready at http://127.0.0.1:8044/health" in result.stdout
    assert "http://127.0.0.1:8044/health" in curl_log.read_text(encoding="utf-8")
    lsof_call = Path(env["AICX_SELFTEST_LSOF_LOG"]).read_text(encoding="utf-8")
    assert "-iTCP:8044" in lsof_call
    assert "-iTCP@[::]:8044" not in lsof_call


def test_scheduler_failure_restores_canonical_file_and_loaded_state(tmp: Path) -> None:
    agents, _, env, launchctl_log, _ = fixture(tmp)
    canonical = agents / "com.loctree.aicx.reindex.plist"
    write_plist(canonical, "com.loctree.aicx.reindex", ["/old/aicx", "index"])
    original = canonical.read_bytes()
    launchctl_state(env, "com.loctree.aicx.reindex").touch()

    result = subprocess.run(
        ["bash", str(SCHEDULER_SCRIPT)],
        env=env
        | {
            "AICX_SELFTEST_FAIL_BOOTSTRAP_LABEL": "com.loctree.aicx.reindex",
            "AICX_RUNTIME_BOOTSTRAP_ATTEMPTS": "1",
        },
        check=False,
        capture_output=True,
        text=True,
    )
    assert result.returncode != 0
    assert canonical.read_bytes() == original
    assert launchctl_state(env, "com.loctree.aicx.reindex").exists()
    assert "failed to register; rolling back" in result.stderr
    assert "previous plist files and loaded state restored" in result.stdout
    assert launchctl_log.read_text(encoding="utf-8").count("bootstrap ") == 2


def test_scheduler_failure_restores_legacy_file_and_loaded_state(tmp: Path) -> None:
    agents, _, env, launchctl_log, _ = fixture(tmp)
    canonical = agents / "com.loctree.aicx.reindex.plist"
    legacy = agents / "io.vetcoders.aicx.reindex.plist"
    write_plist(legacy, "io.vetcoders.aicx.reindex", ["/old/aicx", "index"])
    original = legacy.read_bytes()
    launchctl_state(env, "io.vetcoders.aicx.reindex").touch()

    result = subprocess.run(
        ["bash", str(SCHEDULER_SCRIPT)],
        env=env
        | {
            "AICX_SELFTEST_FAIL_BOOTSTRAP_LABEL": "com.loctree.aicx.reindex",
            "AICX_SELFTEST_EXPECT_FILE_AT_BOOTSTRAP": str(legacy),
            "AICX_RUNTIME_BOOTSTRAP_ATTEMPTS": "1",
        },
        check=False,
        capture_output=True,
        text=True,
    )
    assert result.returncode != 0
    assert not canonical.exists()
    assert legacy.read_bytes() == original
    assert not launchctl_state(env, "com.loctree.aicx.reindex").exists()
    assert launchctl_state(env, "io.vetcoders.aicx.reindex").exists()
    assert "failed to register; rolling back" in result.stderr
    assert "previous plist files and loaded state restored" in result.stdout
    log = launchctl_log.read_text(encoding="utf-8")
    assert log.count("bootstrap ") == 2
    assert str(legacy) in log
    assert "bootstrap-presence=missing" not in log
    assert not list(agents.glob("io.vetcoders.aicx.reindex.plist.migrated.*"))


def test_scheduler_failure_preserves_both_unloaded_jobs(tmp: Path) -> None:
    agents, _, env, launchctl_log, _ = fixture(tmp)
    canonical = agents / "com.loctree.aicx.reindex.plist"
    legacy = agents / "io.vetcoders.aicx.reindex.plist"
    write_plist(canonical, "com.loctree.aicx.reindex", ["/old/canonical", "index"])
    write_plist(legacy, "io.vetcoders.aicx.reindex", ["/old/legacy", "index"])
    canonical_original = canonical.read_bytes()
    legacy_original = legacy.read_bytes()

    result = subprocess.run(
        ["bash", str(SCHEDULER_SCRIPT)],
        env=env
        | {
            "AICX_SELFTEST_FAIL_BOOTSTRAP_LABEL": "com.loctree.aicx.reindex",
            "AICX_RUNTIME_BOOTSTRAP_ATTEMPTS": "1",
        },
        check=False,
        capture_output=True,
        text=True,
    )
    assert result.returncode != 0
    assert canonical.read_bytes() == canonical_original
    assert legacy.read_bytes() == legacy_original
    assert not launchctl_state(env, "com.loctree.aicx.reindex").exists()
    assert not launchctl_state(env, "io.vetcoders.aicx.reindex").exists()
    assert launchctl_log.read_text(encoding="utf-8").count("bootstrap ") == 1


def test_scheduler_success_retires_legacy_after_canonical_load(tmp: Path) -> None:
    agents, _, env, launchctl_log, _ = fixture(tmp)
    canonical = agents / "com.loctree.aicx.reindex.plist"
    legacy = agents / "io.vetcoders.aicx.reindex.plist"
    write_plist(legacy, "io.vetcoders.aicx.reindex", ["/old/aicx", "index"])
    legacy_original = legacy.read_bytes()
    launchctl_state(env, "io.vetcoders.aicx.reindex").touch()

    result = subprocess.run(
        ["bash", str(SCHEDULER_SCRIPT)],
        env=env | {"AICX_SELFTEST_EXPECT_FILE_AT_BOOTSTRAP": str(legacy)},
        check=True,
        capture_output=True,
        text=True,
    )
    assert canonical.exists()
    assert not legacy.exists()
    archives = list(agents.glob("io.vetcoders.aicx.reindex.plist.migrated.*"))
    assert len(archives) == 1
    assert archives[0].read_bytes() == legacy_original
    assert launchctl_state(env, "com.loctree.aicx.reindex").exists()
    assert not launchctl_state(env, "io.vetcoders.aicx.reindex").exists()
    assert "reindex schedule: loaded every" in result.stdout
    assert f"legacy schedule archived: {archives[0]}" in result.stdout
    assert "bootstrap-presence=present" in launchctl_log.read_text(encoding="utf-8")


def load_migrate_module():
    name = "plist_secret_migrate_under_test"
    sys.modules.pop(name, None)
    spec = importlib.util.spec_from_file_location(name, ROOT / "tools/plist_secret_migrate.py")
    module = importlib.util.module_from_spec(spec)
    assert spec is not None and spec.loader is not None
    sys.modules[name] = module
    spec.loader.exec_module(module)
    return module


def test_explicit_aicx_home_keeps_leading_and_trailing_spaces(tmp: Path) -> None:
    tmp.mkdir(parents=True, exist_ok=True)
    spaced_dir = tmp / " lead trail "
    spaced_dir.mkdir()
    spaced = str(spaced_dir)
    decoy = tmp / "decoy-home"
    canary_val = secret_canary()
    plist = tmp / "spaced.plist"
    write_secret_plist(
        plist,
        "com.loctree.aicx.mcp",
        ["/bin/aicx"],
        {"AICX_HOME": spaced, "API_KEY": canary_val},
    )
    env = os.environ.copy()
    env["HOME"] = str(tmp / "user-home")
    env["AICX_HOME"] = str(decoy)
    result = run_migrate_helper(plist, env)
    assert result.returncode == 0, result.stdout + result.stderr
    assert_secrets_file(spaced_dir / "secrets.env", f'API_KEY="{canary_val}"')
    assert not (decoy / "secrets.env").exists()
    assert not (tmp / "lead trail" / "secrets.env").exists()
    loaded = plistlib.loads(plist.read_bytes())
    assert loaded["EnvironmentVariables"]["AICX_HOME"] == spaced
    assert "API_KEY" not in loaded["EnvironmentVariables"]
    assert_secret_unprinted(result, canary_val)


def test_shell_aicx_home_is_persisted_verbatim(tmp: Path) -> None:
    tmp.mkdir(parents=True, exist_ok=True)
    spaced = str(tmp / "envhome") + " "
    canary_val = secret_canary()
    plist = tmp / "unit.plist"
    write_secret_plist(
        plist,
        "com.loctree.aicx.mcp",
        ["/bin/aicx"],
        {"TOKEN": canary_val},
    )
    env = os.environ.copy()
    env["HOME"] = str(tmp / "user-home")
    env["AICX_HOME"] = spaced
    result = run_migrate_helper(plist, env)
    assert result.returncode == 0, result.stdout + result.stderr
    assert_secrets_file(Path(spaced) / "secrets.env", f'TOKEN="{canary_val}"')
    loaded = plistlib.loads(plist.read_bytes())
    assert loaded["EnvironmentVariables"]["AICX_HOME"] == spaced
    assert "TOKEN" not in loaded["EnvironmentVariables"]
    assert_secret_unprinted(result, canary_val)


def test_empty_plist_aicx_home_uses_shell_home(tmp: Path) -> None:
    tmp.mkdir(parents=True, exist_ok=True)
    home = tmp / "from-shell"
    canary_val = secret_canary()
    plist = tmp / "unit.plist"
    write_secret_plist(
        plist,
        "com.loctree.aicx.mcp",
        ["/bin/aicx"],
        {"AICX_HOME": "", "API_KEY": canary_val},
    )
    env = os.environ.copy()
    env["HOME"] = str(tmp / "user-home")
    env["AICX_HOME"] = str(home)
    result = run_migrate_helper(plist, env)
    assert result.returncode == 0, result.stdout + result.stderr
    assert_secrets_file(home / "secrets.env", f'API_KEY="{canary_val}"')
    loaded = plistlib.loads(plist.read_bytes())
    assert loaded["EnvironmentVariables"]["AICX_HOME"] == str(home)
    assert "API_KEY" not in loaded["EnvironmentVariables"]
    assert_secret_unprinted(result, canary_val)


def test_cr_and_unicode_separators_are_not_record_boundaries(tmp: Path) -> None:
    tmp.mkdir(parents=True, exist_ok=True)
    home = tmp / "home"
    home.mkdir()
    secrets = home / "secrets.env"
    secrets.write_bytes(b"OTHER=x\rAPI_KEY=old\nOTHER=y\xe2\x80\xa8TOKEN=kept\n")
    secrets.chmod(0o600)
    plist = tmp / "unit.plist"
    write_secret_plist(
        plist,
        "com.loctree.aicx.mcp",
        ["/bin/aicx"],
        {"AICX_HOME": str(home), "API_KEY": "old", "TOKEN": "kept"},
    )
    env = os.environ.copy()
    env["HOME"] = str(tmp / "user-home")
    env.pop("AICX_HOME", None)
    result = run_migrate_helper(plist, env)
    assert result.returncode == 0, result.stdout + result.stderr
    text = secrets.read_text(encoding="utf-8")
    visible = [line for line in text.split("\n") if line.startswith("API_KEY=") or line.startswith("TOKEN=")]
    assert any(line.startswith('API_KEY="old"') for line in visible)
    assert any(line.startswith('TOKEN="kept"') for line in visible)
    loaded = plistlib.loads(plist.read_bytes())["EnvironmentVariables"]
    assert "API_KEY" not in loaded
    assert "TOKEN" not in loaded
    assert_secret_unprinted(result, "old", "kept")


def test_duplicate_secret_keeps_the_first_loader_value(tmp: Path) -> None:
    tmp.mkdir(parents=True, exist_ok=True)
    home = tmp / "home"
    home.mkdir()
    secrets = home / "secrets.env"
    original = "TOKEN=old\nTOKEN=new\n"
    secrets.write_text(original, encoding="utf-8")
    secrets.chmod(0o600)
    env = os.environ.copy()
    env["HOME"] = str(tmp / "user-home")
    env.pop("AICX_HOME", None)

    differing = tmp / "differing.plist"
    write_secret_plist(
        differing,
        "com.loctree.aicx.mcp",
        ["/bin/aicx"],
        {"AICX_HOME": str(home), "TOKEN": "new"},
    )
    result = run_migrate_helper(differing, env)
    assert result.returncode == 3, result.stdout + result.stderr
    assert secrets.read_text(encoding="utf-8") == original
    assert plistlib.loads(differing.read_bytes())["EnvironmentVariables"]["TOKEN"] == "new"
    assert "kept TOKEN in plist:" in result.stdout
    visible = (result.stdout + "\n" + result.stderr).replace("holds", "")
    assert "TOKEN=old" not in visible and '"old"' not in visible
    assert "TOKEN=new" not in visible and '"new"' not in visible

    matching = tmp / "matching.plist"
    write_secret_plist(
        matching,
        "com.loctree.aicx.mcp",
        ["/bin/aicx"],
        {"AICX_HOME": str(home), "TOKEN": "old"},
    )
    result = run_migrate_helper(matching, env)
    assert result.returncode == 0, result.stdout + result.stderr
    assert secrets.read_text(encoding="utf-8") == original
    assert "TOKEN" not in plistlib.loads(matching.read_bytes())["EnvironmentVariables"]
    visible = (result.stdout + "\n" + result.stderr).replace("holds", "")
    assert "TOKEN=old" not in visible and '"old"' not in visible
    assert "TOKEN=new" not in visible and '"new"' not in visible


def test_short_write_does_not_replace_secrets_or_drop_the_key(tmp: Path) -> None:
    tmp.mkdir(parents=True, exist_ok=True)
    mod = load_migrate_module()
    home = tmp / "home"
    home.mkdir()
    secrets = home / "secrets.env"
    original = "KEEP_TOKEN=stay-put\n"
    secrets.write_text(original, encoding="utf-8")
    secrets.chmod(0o600)
    plist = tmp / "unit.plist"
    canary_val = secret_canary()
    write_secret_plist(
        plist,
        "label",
        ["/bin/aicx"],
        {"AICX_HOME": str(home), "NEW_API_KEY": canary_val},
    )
    real_write = mod.os.write
    calls = {"n": 0}

    def short(fd, data):
        calls["n"] += 1
        blob = data.tobytes() if isinstance(data, memoryview) else data
        if calls["n"] == 1 and blob:
            real_write(fd, blob[:1])
            return 1
        return 0

    mod.os.write = short
    captured = io.StringIO()
    try:
        with redirect_stdout(captured):
            status = mod.migrate(plist, "quiet")
    finally:
        mod.os.write = real_write
    assert canary_val not in captured.getvalue()
    assert status == 3
    assert secrets.read_text(encoding="utf-8") == original
    assert plistlib.loads(plist.read_bytes())["EnvironmentVariables"]["NEW_API_KEY"] == canary_val
    assert canary_val not in secrets.read_text(encoding="utf-8")
    leftovers = [path for path in home.glob(".secrets.env.*") if path.name != ".secrets.env.lock"]
    assert leftovers == []


def test_one_byte_writes_still_store_the_whole_secret(tmp: Path) -> None:
    tmp.mkdir(parents=True, exist_ok=True)
    mod = load_migrate_module()
    home = tmp / "home"
    home.mkdir()
    plist = tmp / "unit.plist"
    canary_val = secret_canary()
    write_secret_plist(
        plist,
        "label",
        ["/bin/aicx"],
        {"AICX_HOME": str(home), "NEW_API_KEY": canary_val},
    )
    real_write = mod.os.write

    def one_byte(fd, data):
        blob = data.tobytes() if isinstance(data, memoryview) else data
        if not blob:
            return 0
        real_write(fd, blob[:1])
        return 1

    mod.os.write = one_byte
    try:
        status = mod.migrate(plist, "quiet")
    finally:
        mod.os.write = real_write
    assert status == 0
    text = (home / "secrets.env").read_text(encoding="utf-8")
    assert f'NEW_API_KEY="{canary_val}"\n' in text
    assert "NEW_API_KEY" not in plistlib.loads(plist.read_bytes())["EnvironmentVariables"]


def test_concurrent_migrations_keep_both_credentials(tmp: Path) -> None:
    tmp.mkdir(parents=True, exist_ok=True)
    mod = load_migrate_module()
    home = tmp / "shared-home"
    home.mkdir()
    plist_a = tmp / "a.plist"
    plist_b = tmp / "b.plist"
    write_secret_plist(
        plist_a,
        "a",
        ["/bin/aicx"],
        {"AICX_HOME": str(home), "ALPHA_TOKEN": "alpha-value"},
    )
    write_secret_plist(
        plist_b,
        "b",
        ["/bin/aicx"],
        {"AICX_HOME": str(home), "BETA_API_KEY": "beta-value"},
    )
    state = {"reads": 0}
    guard = threading.Lock()
    release = threading.Event()
    original = mod.read_secrets_file

    def wrapped(path: Path):
        result = original(path)
        with guard:
            state["reads"] += 1
            is_first = state["reads"] == 1
        if is_first and not release.wait(timeout=5):
            raise AssertionError("first migration was not released")
        return result

    mod.read_secrets_file = wrapped
    results: dict[str, int] = {}

    def run(name: str, plist: Path) -> None:
        results[name] = mod.migrate(plist, "quiet")

    first = threading.Thread(target=run, args=("a", plist_a))
    second = threading.Thread(target=run, args=("b", plist_b))
    try:
        first.start()
        for _ in range(100):
            if state["reads"] >= 1:
                break
            time.sleep(0.01)
        assert state["reads"] == 1
        second.start()
        time.sleep(0.3)
        assert state["reads"] == 1, "second migration read secrets.env before the first committed"
        release.set()
        first.join(timeout=5)
        second.join(timeout=5)
    finally:
        release.set()
        mod.read_secrets_file = original
    assert not first.is_alive() and not second.is_alive()
    assert results["a"] == 0 and results["b"] == 0
    text = (home / "secrets.env").read_text(encoding="utf-8")
    assert 'ALPHA_TOKEN="alpha-value"\n' in text
    assert 'BETA_API_KEY="beta-value"\n' in text
    assert "ALPHA_TOKEN" not in plistlib.loads(plist_a.read_bytes())["EnvironmentVariables"]
    assert "BETA_API_KEY" not in plistlib.loads(plist_b.read_bytes())["EnvironmentVariables"]
    lock_path = home / ".secrets.env.lock"
    secrets_path = home / "secrets.env"
    assert lock_path.is_file() and not lock_path.is_symlink()
    assert lock_path.stat().st_ino != secrets_path.stat().st_ino


def test_lockfile_symlink_keeps_the_plist_key(tmp: Path) -> None:
    tmp.mkdir(parents=True, exist_ok=True)
    home = tmp / "home"
    home.mkdir()
    outside = tmp / "outside-lock"
    outside.write_text("not-the-lock\n", encoding="utf-8")
    (home / ".secrets.env.lock").symlink_to(outside)
    canary_val = secret_canary()
    plist = tmp / "unit.plist"
    write_secret_plist(
        plist,
        "label",
        ["/bin/aicx"],
        {"AICX_HOME": str(home), "API_KEY": canary_val},
    )
    env = os.environ.copy()
    env["HOME"] = str(tmp / "user-home")
    env.pop("AICX_HOME", None)
    result = run_migrate_helper(plist, env)
    assert result.returncode == 3, result.stdout + result.stderr
    assert (home / ".secrets.env.lock").is_symlink()
    assert not (home / "secrets.env").exists()
    assert outside.read_text(encoding="utf-8") == "not-the-lock\n"
    assert plistlib.loads(plist.read_bytes())["EnvironmentVariables"]["API_KEY"] == canary_val
    assert_secret_unprinted(result, canary_val)


def test_size_cap_log_names_the_key_only(tmp: Path) -> None:
    tmp.mkdir(parents=True, exist_ok=True)
    home = tmp / "home"
    home.mkdir()
    marker = "FILEBODY-" + ("M" * 24)
    secrets = home / "secrets.env"
    secrets.write_bytes((marker + "\n").encode() + (b"#\n" * (131072 // 2)))
    secrets.chmod(0o600)
    plist = tmp / "unit.plist"
    canary_val = secret_canary()
    write_secret_plist(
        plist,
        "label",
        ["/bin/aicx"],
        {"AICX_HOME": str(home), "LIBRAXIS_API_KEY": canary_val},
    )
    env = os.environ.copy()
    env["HOME"] = str(tmp / "user-home")
    env.pop("AICX_HOME", None)
    before = plist.read_bytes()
    result = run_migrate_helper(plist, env)
    assert result.returncode == 3
    assert plist.read_bytes() == before
    assert "kept LIBRAXIS_API_KEY in plist:" in result.stdout
    assert "size cap" in result.stdout
    assert marker not in result.stdout and marker not in result.stderr
    assert canary_val not in result.stdout and canary_val not in result.stderr
    assert "131072" not in result.stdout


def launchd_unit_xml(label: str, name_markup: str, sample: str, extra: str = "") -> str:
    return f"""<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key>
  <string>{label}</string>
  <key>ProgramArguments</key>
  <array>
    <string>/stale/aicx</string>
    <string>serve</string>
    <string>--transport</string>
    <string>http</string>
    <string>--port</string>
    <string>8044</string>
  </array>
  <key>EnvironmentVariables</key>
  <dict>
    {extra}
    <key>{name_markup}</key>
    <string>{sample}</string>
  </dict>
</dict>
</plist>
"""


def test_scheduler_migrates_xml_escaped_secret_keys(tmp: Path) -> None:
    agents, _, env, _, _ = fixture(tmp)
    plist = agents / "com.loctree.aicx.reindex.plist"
    probe = "fixture-" + ("S" * 24)
    home = tmp / "installer-home"
    plist.write_text(
        launchd_unit_xml("com.loctree.aicx.reindex", "T&#79;KEN", probe),
        encoding="utf-8",
    )
    run_env = dict(env)
    run_env.pop("AICX_HOME", None)
    run_env["AICX_HOME"] = str(home)
    result = run_scheduler(run_env)
    assert probe not in plist.read_text(encoding="utf-8")
    assert_secrets_file(home / "secrets.env", f'TOKEN="{probe}"')
    assert_secret_unprinted(result, probe)


def test_scheduler_refuses_unparsed_plist(tmp: Path) -> None:
    agents, _, env, _, _ = fixture(tmp)
    plist = agents / "com.loctree.aicx.reindex.plist"
    original = b"not a plist\x00T&#79;KEN canary-stays"
    plist.write_bytes(original)
    run_env = dict(env)
    run_env.pop("AICX_HOME", None)
    result = run_scheduler(run_env, check=False)
    assert result.returncode != 0
    assert plist.read_bytes() == original


def test_repair_migrates_xml_escaped_keys_before_snapshot(tmp: Path) -> None:
    agents, _, env, _, _ = fixture(tmp)
    plist = agents / "com.loctree.aicx.mcp.plist"
    probe = "fixture-" + ("S" * 24)
    plist_home = tmp / "plist-home"
    extra = f"<key>AICX_HOME</key><string>{plist_home}</string>"
    plist.write_text(
        launchd_unit_xml("com.loctree.aicx.mcp", "LIBRAXIS_API_&#75;EY", probe, extra),
        encoding="utf-8",
    )
    run_env = dict(env)
    run_env.pop("AICX_HOME", None)
    run_env["AICX_HOME"] = str(tmp / "decoy-home")
    run_env["AICX_SELFTEST_FAIL_HEALTH"] = "1"
    result = run_repair(run_env, check=False)
    assert result.returncode != 0
    restored = plist.read_text(encoding="utf-8")
    assert probe not in restored
    parsed = plistlib.loads(plist.read_bytes())
    assert "LIBRAXIS_API_KEY" not in parsed["EnvironmentVariables"]
    assert parsed["EnvironmentVariables"]["AICX_HOME"] == str(plist_home)
    assert_secrets_file(plist_home / "secrets.env", f'LIBRAXIS_API_KEY="{probe}"')
    assert not (tmp / "decoy-home" / "secrets.env").exists()
    assert_secret_unprinted(result, probe)


def test_scheduler_refreshes_a_clean_plist_without_python(tmp: Path) -> None:
    agents, _, env, _, _ = fixture(tmp)
    plist = agents / "com.loctree.aicx.reindex.plist"
    plist.write_bytes(
        plistlib.dumps(
            {
                "Label": "com.loctree.aicx.reindex",
                "ProgramArguments": ["/old/aicx", "index"],
            },
            sort_keys=False,
        )
    )
    marker = tmp / "python3-called"
    fake_python = Path(env["PATH"].split(":")[0]) / "python3"
    fake_python.write_text(
        "#!/bin/sh\nprintf called > \"$AICX_PYTHON_STUB_MARKER\"\nexit 127\n",
        encoding="utf-8",
    )
    fake_python.chmod(0o755)
    run_env = dict(env)
    run_env["AICX_PYTHON_STUB_MARKER"] = str(marker)
    result = run_scheduler(run_env)
    assert result.returncode == 0, result.stdout + result.stderr
    assert not marker.exists()
    replaced = plistlib.loads(plist.read_bytes())
    assert replaced["Label"] == "com.loctree.aicx.reindex"
    assert "maintain" in replaced["ProgramArguments"]


def test_scheduler_partial_secret_does_not_retarget_home(tmp: Path) -> None:
    agents, _, env, _, _ = fixture(tmp)
    plist = agents / "com.loctree.aicx.reindex.plist"
    old_home = tmp / "old-home"
    new_home = tmp / "installer-home"
    canary_val = secret_canary()
    write_secret_plist(
        plist,
        "com.loctree.aicx.reindex",
        ["/old/aicx", "index"],
        {
            "PATH": "/fixture/bin",
            "AICX_HOME": str(old_home),
            "TOKEN": canary_val,
            "API_KEY": "line-one\nline-two",
        },
    )
    before = plist.read_bytes()
    run_env = dict(env)
    run_env["AICX_HOME"] = str(new_home)
    result = run_scheduler(run_env, check=False)
    assert result.returncode != 0
    assert plist.read_bytes() == before
    assert "was not replaced" in result.stderr
    assert not (new_home / "secrets.env").exists()
    assert not (old_home / "secrets.env").exists()
    assert_secret_unprinted(result, canary_val)


def test_trailing_newline_in_env_name_stays_in_the_plist(tmp: Path) -> None:
    tmp.mkdir(parents=True, exist_ok=True)
    home = tmp / "home"
    plist = tmp / "unit.plist"
    canary_val = secret_canary()
    write_secret_plist(
        plist,
        "com.loctree.aicx.mcp",
        ["/bin/aicx"],
        {"AICX_HOME": str(home), "TOKEN\n": canary_val},
    )
    env = os.environ.copy()
    env["HOME"] = str(tmp / "user-home")
    env.pop("AICX_HOME", None)
    result = run_migrate_helper(plist, env)
    assert result.returncode == 3, result.stdout + result.stderr
    loaded = plistlib.loads(plist.read_bytes())
    assert loaded["EnvironmentVariables"]["TOKEN\n"] == canary_val
    assert not (home / "secrets.env").exists()
    assert_secret_unprinted(result, canary_val)


def test_plist_home_selects_the_service_bootstrap_directory(tmp: Path) -> None:
    tmp.mkdir(parents=True, exist_ok=True)
    service_home = tmp / "service-home"
    repair_home = tmp / "repair-home"
    configured = tmp / "configured-home"
    bootstrap = service_home / ".aicx"
    bootstrap.mkdir(parents=True)
    (bootstrap / "config.toml").write_text(
        f'[storage]\nhome = "{configured}"\n',
        encoding="utf-8",
    )
    plist = tmp / "unit.plist"
    canary_val = secret_canary()
    write_secret_plist(
        plist,
        "com.loctree.aicx.mcp",
        ["/bin/aicx"],
        {"HOME": str(service_home), "API_KEY": canary_val},
    )
    env = os.environ.copy()
    env["HOME"] = str(repair_home)
    env.pop("AICX_HOME", None)
    result = run_migrate_helper(plist, env)
    assert result.returncode == 0, result.stdout + result.stderr
    assert_secrets_file(configured / "secrets.env", f'API_KEY="{canary_val}"')
    assert not (service_home / ".aicx" / "secrets.env").exists()
    assert not (repair_home / ".aicx" / "secrets.env").exists()
    loaded = plistlib.loads(plist.read_bytes())
    assert loaded["EnvironmentVariables"]["HOME"] == str(service_home)
    assert "AICX_HOME" not in loaded["EnvironmentVariables"]
    assert "API_KEY" not in loaded["EnvironmentVariables"]
    assert_secret_unprinted(result, canary_val)


def test_plist_home_without_config_uses_that_directory(tmp: Path) -> None:
    tmp.mkdir(parents=True, exist_ok=True)
    service_home = tmp / "service-home"
    repair_home = tmp / "repair-home"
    plist = tmp / "unit.plist"
    canary_val = secret_canary()
    write_secret_plist(
        plist,
        "com.loctree.aicx.mcp",
        ["/bin/aicx"],
        {"HOME": str(service_home), "TOKEN": canary_val},
    )
    env = os.environ.copy()
    env["HOME"] = str(repair_home)
    env.pop("AICX_HOME", None)
    result = run_migrate_helper(plist, env)
    assert result.returncode == 0, result.stdout + result.stderr
    assert_secrets_file(service_home / ".aicx" / "secrets.env", f'TOKEN="{canary_val}"')
    assert not (repair_home / ".aicx" / "secrets.env").exists()
    assert_secret_unprinted(result, canary_val)


def test_replacement_ignores_plist_home_override(tmp: Path) -> None:
    tmp.mkdir(parents=True, exist_ok=True)
    service_home = tmp / "service-home"
    repair_home = tmp / "repair-home"
    plist = tmp / "unit.plist"
    canary_val = secret_canary()
    write_secret_plist(
        plist,
        "com.loctree.aicx.reindex",
        ["/bin/aicx"],
        {"HOME": str(service_home), "API_KEY": canary_val},
    )
    env = os.environ.copy()
    env["HOME"] = str(repair_home)
    env.pop("AICX_HOME", None)
    result = run_migrate_helper(plist, env, "replacement")
    assert result.returncode == 0, result.stdout + result.stderr
    assert_secrets_file(repair_home / ".aicx" / "secrets.env", f'API_KEY="{canary_val}"')
    assert not (service_home / ".aicx" / "secrets.env").exists()
    loaded = plistlib.loads(plist.read_bytes())
    assert "API_KEY" not in loaded["EnvironmentVariables"]
    assert loaded["EnvironmentVariables"]["HOME"] == str(service_home)
    assert loaded["EnvironmentVariables"]["AICX_HOME"] == str(repair_home / ".aicx")
    assert_secret_unprinted(result, canary_val)


def test_hyphenated_secret_name_is_not_treated_as_clean(tmp: Path) -> None:
    agents, _, env, _, _ = fixture(tmp)
    plist = agents / "com.loctree.aicx.reindex.plist"
    canary_val = secret_canary()
    write_secret_plist(
        plist,
        "com.loctree.aicx.reindex",
        ["/old/aicx", "index"],
        {"PATH": "/fixture/bin", "MY-APP_TOKEN": canary_val},
    )
    before = plist.read_bytes()
    run_env = dict(env)
    run_env.pop("AICX_HOME", None)
    result = run_scheduler(run_env, check=False)
    assert result.returncode != 0
    assert plist.read_bytes() == before
    assert "was not replaced" in result.stderr
    assert_secret_unprinted(result, canary_val)


def test_plain_token_substring_is_not_a_secret_name(tmp: Path) -> None:
    agents, _, env, _, _ = fixture(tmp)
    plist = agents / "com.loctree.aicx.reindex.plist"
    write_secret_plist(
        plist,
        "com.loctree.aicx.reindex",
        ["/old/aicx", "index"],
        {"PATH": "/fixture/bin", "NOTATOKEN": "ordinary", "TOKEN_FILE": "/tmp/x"},
    )
    run_env = dict(env)
    run_env.pop("AICX_HOME", None)
    result = run_scheduler(run_env)
    assert result.returncode == 0, result.stdout + result.stderr
    replaced = plistlib.loads(plist.read_bytes())
    assert "maintain" in replaced["ProgramArguments"]
    assert not (Path(run_env["HOME"]) / ".aicx" / "secrets.env").exists()


def test_legacy_refusal_restores_the_canonical_plist(tmp: Path) -> None:
    agents, _, env, _, _ = fixture(tmp)
    canonical = agents / "com.loctree.aicx.reindex.plist"
    legacy = agents / "io.vetcoders.aicx.reindex.plist"
    canary_val = secret_canary()
    old_home = tmp / "old-home"
    new_home = tmp / "installer-home"
    write_secret_plist(
        canonical,
        "com.loctree.aicx.reindex",
        ["/old/aicx", "index"],
        {"AICX_HOME": str(old_home), "TOKEN": canary_val},
    )
    write_secret_plist(
        legacy,
        "io.vetcoders.aicx.reindex",
        ["/old/aicx", "index"],
        {"API_KEY": "line-one\nline-two"},
    )
    before_canonical = canonical.read_bytes()
    before_legacy = legacy.read_bytes()
    run_env = dict(env)
    run_env["AICX_HOME"] = str(new_home)
    result = run_scheduler(run_env, check=False)
    assert result.returncode != 0
    assert canonical.read_bytes() == before_canonical
    assert legacy.read_bytes() == before_legacy
    assert "was not replaced" in result.stderr
    assert_secret_unprinted(result, canary_val)


def test_relative_plist_home_uses_launchd_working_directory(tmp: Path) -> None:
    tmp.mkdir(parents=True, exist_ok=True)
    service_dir = tmp / "srv"
    service_dir.mkdir()
    plist = tmp / "unit.plist"
    canary_val = secret_canary()
    write_secret_plist(
        plist,
        "com.loctree.aicx.mcp",
        ["/bin/aicx"],
        {"AICX_HOME": "state", "API_KEY": canary_val},
    )
    data = plistlib.loads(plist.read_bytes())
    data["WorkingDirectory"] = str(service_dir)
    plist.write_bytes(plistlib.dumps(data, sort_keys=False))
    env = os.environ.copy()
    env["HOME"] = str(tmp / "repair-home")
    env.pop("AICX_HOME", None)
    result = run_migrate_helper(plist, env)
    assert result.returncode == 0, result.stdout + result.stderr
    assert_secrets_file(service_dir / "state" / "secrets.env", f'API_KEY="{canary_val}"')
    assert not (Path.cwd() / "state" / "secrets.env").exists()
    loaded = plistlib.loads(plist.read_bytes())
    assert loaded["EnvironmentVariables"]["AICX_HOME"] == "state"
    assert loaded["WorkingDirectory"] == str(service_dir)
    assert "API_KEY" not in loaded["EnvironmentVariables"]
    assert_secret_unprinted(result, canary_val)


def test_relative_home_without_working_directory_uses_launchd_root(tmp: Path) -> None:
    tmp.mkdir(parents=True, exist_ok=True)
    mod = load_migrate_module()
    home, action, _pointer = mod.resolve_aicx_home({"AICX_HOME": "state"}, "plist", None)
    assert home == Path("/state")
    assert action == "keep"
    previous = os.environ.get("AICX_HOME")
    os.environ["AICX_HOME"] = "state"
    try:
        replaced, replaced_action, pointer = mod.resolve_aicx_home(
            {"AICX_HOME": str(tmp / "ignored")},
            "replacement",
            str(tmp / "srv"),
        )
        repaired, repaired_action, repaired_pointer = mod.resolve_aicx_home(
            {},
            "plist",
            str(tmp / "srv"),
        )
    finally:
        if previous is None:
            os.environ.pop("AICX_HOME", None)
        else:
            os.environ["AICX_HOME"] = previous
    assert replaced == Path("/state")
    assert replaced_action == "set"
    assert pointer == "/state"
    assert repaired == tmp / "srv" / "state"
    assert repaired_action == "set"
    assert repaired_pointer == "state"


def test_rollback_pins_home_when_plist_overrides_home(tmp: Path) -> None:
    agents, _, env, _, _ = fixture(tmp)
    plist = agents / "com.loctree.aicx.reindex.plist"
    canary_val = secret_canary()
    service_home = tmp / "service-home"
    write_secret_plist(
        plist,
        "com.loctree.aicx.reindex",
        ["/old/aicx", "index"],
        {"HOME": str(service_home), "API_KEY": canary_val},
    )
    launchctl_state(env, "com.loctree.aicx.reindex").touch()
    run_env = dict(env)
    run_env.pop("AICX_HOME", None)
    run_env["AICX_SELFTEST_FAIL_BOOTSTRAP_LABEL"] = "com.loctree.aicx.reindex"
    run_env["AICX_RUNTIME_BOOTSTRAP_ATTEMPTS"] = "1"
    result = run_scheduler(run_env, check=False)
    assert result.returncode != 0
    parsed = plistlib.loads(plist.read_bytes())
    pinned = Path(run_env["HOME"]) / ".aicx"
    assert parsed["EnvironmentVariables"]["AICX_HOME"] == str(pinned)
    assert parsed["EnvironmentVariables"]["HOME"] == str(service_home)
    assert "API_KEY" not in parsed["EnvironmentVariables"]
    assert_secrets_file(pinned / "secrets.env", f'API_KEY="{canary_val}"')
    assert not (service_home / ".aicx" / "secrets.env").exists()
    assert_secret_unprinted(result, canary_val)


def test_newline_in_secret_name_is_not_treated_as_clean(tmp: Path) -> None:
    agents, _, env, _, _ = fixture(tmp)
    plist = agents / "com.loctree.aicx.reindex.plist"
    canary_val = secret_canary()
    write_secret_plist(
        plist,
        "com.loctree.aicx.reindex",
        ["/old/aicx", "index"],
        {"PATH": "/fixture/bin", "TOKEN\n": canary_val},
    )
    before = plist.read_bytes()
    run_env = dict(env)
    run_env.pop("AICX_HOME", None)
    result = run_scheduler(run_env, check=False)
    assert result.returncode != 0
    assert plist.read_bytes() == before
    assert "was not replaced" in result.stderr
    assert_secret_unprinted(result, canary_val)


def test_file_separator_record_is_not_an_existing_token(tmp: Path) -> None:
    tmp.mkdir(parents=True, exist_ok=True)
    home = tmp / "home"
    home.mkdir()
    secrets = home / "secrets.env"
    secrets.write_text("\u001cTOKEN=visible-line\n", encoding="utf-8")
    secrets.chmod(0o600)
    plist = tmp / "unit.plist"
    write_secret_plist(
        plist,
        "com.loctree.aicx.mcp",
        ["/bin/aicx"],
        {"AICX_HOME": str(home), "TOKEN": "visible-line"},
    )
    env = os.environ.copy()
    env["HOME"] = str(tmp / "user-home")
    env.pop("AICX_HOME", None)
    result = run_migrate_helper(plist, env)
    assert result.returncode == 0, result.stdout + result.stderr
    text = secrets.read_text(encoding="utf-8")
    assert text.startswith("\u001cTOKEN=visible-line\n")
    assert 'TOKEN="visible-line"' in text
    loaded = plistlib.loads(plist.read_bytes())
    assert "TOKEN" not in loaded["EnvironmentVariables"]
    mod = load_migrate_module()
    assert mod.parse_present_values("\u001cTOKEN=visible-line\n") == {}
    assert mod.parse_present_values("\u001cTOKEN=old\nTOKEN=visible\n") == {"TOKEN": "visible"}
    assert mod.rust_trim("\u001cTOKEN") == "\u001cTOKEN"
    assert mod.rust_trim(" \u00a0TOKEN ") == "TOKEN"
    assert mod.is_secret_env_name("TOKEN\n")
    assert not mod.is_secret_env_name("NOTATOKEN")
    assert not mod.is_secret_env_name("TOKEN_FILE")
    assert_secret_unprinted(result, "visible-line")


def test_relative_shell_home_rollback_pins_absolute_destination(tmp: Path) -> None:
    agents, _, env, _, _ = fixture(tmp)
    plist = agents / "com.loctree.aicx.reindex.plist"
    canary_val = secret_canary()
    service_dir = tmp / "srv"
    service_dir.mkdir()
    leaf = "aicx-relhome-" + tmp.name
    destination = Path("/tmp") / leaf
    write_secret_plist(
        plist,
        "com.loctree.aicx.reindex",
        ["/old/aicx", "index"],
        {"PATH": "/fixture/bin", "TOKEN": canary_val},
    )
    data = plistlib.loads(plist.read_bytes())
    data["WorkingDirectory"] = str(service_dir)
    plist.write_bytes(plistlib.dumps(data, sort_keys=False))
    launchctl_state(env, "com.loctree.aicx.reindex").touch()
    run_env = dict(env)
    run_env["AICX_HOME"] = "tmp/" + leaf
    run_env["AICX_SELFTEST_FAIL_BOOTSTRAP_LABEL"] = "com.loctree.aicx.reindex"
    run_env["AICX_RUNTIME_BOOTSTRAP_ATTEMPTS"] = "1"
    try:
        result = run_scheduler(run_env, check=False)
        assert result.returncode != 0, result.stdout + result.stderr
        parsed = plistlib.loads(plist.read_bytes())
        assert parsed["WorkingDirectory"] == str(service_dir)
        assert parsed["EnvironmentVariables"]["AICX_HOME"] == str(destination)
        assert "TOKEN" not in parsed["EnvironmentVariables"]
        assert_secrets_file(destination / "secrets.env", f'TOKEN="{canary_val}"')
        assert not (service_dir / "tmp").exists()
        assert_secret_unprinted(result, canary_val)
    finally:
        shutil.rmtree(destination, ignore_errors=True)


def test_repair_parse_failure_does_not_skip_migration(tmp: Path) -> None:
    agents, _, env, _, _ = fixture(tmp)
    plist = agents / "com.loctree.aicx.mcp.plist"
    plist.write_bytes(b"garbage-plist-without-tags")
    marker = tmp / "helper-called"
    helper = tmp / "record_helper.py"
    helper.write_text(
        "import pathlib, sys\n"
        f"pathlib.Path({str(marker)!r}).write_text('called', encoding='utf-8')\n"
        "raise SystemExit(1)\n",
        encoding="utf-8",
    )
    run_env = dict(env)
    run_env["AICX_PLIST_SECRET_HELPER"] = str(helper)
    result = run_repair(run_env, check=False)
    assert marker.is_file(), result.stdout + result.stderr


def main() -> None:
    if len(sys.argv) > 2:
        raise SystemExit(f"usage: {Path(sys.argv[0]).name} [repair-script]")
    if os.name == "nt":
        print("repair MCP runtime shell mocks skipped on Windows; covered by Linux/macOS CI")
        return
    assert SCRIPT.is_file(), f"repair script not found: {SCRIPT}"
    with tempfile.TemporaryDirectory(prefix=".aicx-runtime-repair-", dir=ROOT) as raw_tmp:
        base = Path(raw_tmp)
        test_clean_reader_and_scheduler(base / "clean")
        test_experimental_writer_becomes_reader(base / "writer")
        test_legacy_missing_serve_uses_native_subcommand(base / "legacy")
        test_legacy_secret_env_is_stripped_on_rollback_and_archive(base / "legacy-secrets")
        test_existing_hybrid_launcher_is_preserved(base / "preserve-hybrid")
        test_explicit_standalone_launcher_migrates_to_hybrid(base / "standalone-to-hybrid")
        test_transient_bootstrap_failure_recovers(base / "bootstrap-transient")
        test_exhausted_bootstrap_retries_restore_loaded_state(
            base / "bootstrap-exhausted"
        )
        test_persistent_bootstrap_failure_names_manual_recovery(
            base / "bootstrap-persistent"
        )
        test_disabled_label_is_named_in_bootstrap_diagnostics(base / "bootstrap-disabled")
        test_silent_bootstrap_drop_is_reported_as_down(base / "bootstrap-silent-drop")
        test_rollback_reload_failure_names_each_down_label(base / "two-label-down")
        test_health_failure_restores_previous_plist(base / "health-failure")
        test_foreign_http_listener_cannot_mask_bind_failure(base / "foreign-listener")
        test_health_failure_restores_both_labels_and_registrations(
            base / "two-label-rollback"
        )
        test_descendant_listener_is_owned_by_launchd_job(base / "descendant-listener")
        test_ipv6_wildcard_uses_port_only_socket_ownership(base / "ipv6-wildcard")
        test_existing_secrets_env_is_preserved_and_not_overwritten(base / "existing-secrets")
        test_symlinked_secrets_env_keeps_the_plist_key(base / "symlink-secrets")
        test_secret_migration_uses_env_then_default_home(base / "home-resolution")
        test_unquotable_and_oversized_secrets_stay_in_the_plist(base / "unquotable")
        test_different_quoted_value_stays_in_the_plist(base / "different-value")
        test_helper_crash_keeps_the_key_and_repair_completes(base / "helper-crash")
        test_scheduler_helper_crash_does_not_replace_the_plist(base / "scheduler-crash")
        test_scheduler_migrates_secrets_before_replace(base / "scheduler-migrate")
        test_scheduler_rollback_does_not_restore_plaintext_secrets(
            base / "scheduler-secret-rollback"
        )
        test_scheduler_symlink_does_not_replace_the_plist(base / "scheduler-symlink")
        test_scheduler_missing_helper_keeps_the_secret_plist(base / "scheduler-missing-helper")
        test_explicit_aicx_home_keeps_leading_and_trailing_spaces(base / "spaced-home")
        test_shell_aicx_home_is_persisted_verbatim(base / "persist-shell-home")
        test_empty_plist_aicx_home_uses_shell_home(base / "empty-plist-home")
        test_cr_and_unicode_separators_are_not_record_boundaries(base / "loader-lines")
        test_duplicate_secret_keeps_the_first_loader_value(base / "first-value")
        test_short_write_does_not_replace_secrets_or_drop_the_key(base / "short-write")
        test_one_byte_writes_still_store_the_whole_secret(base / "one-byte-write")
        test_concurrent_migrations_keep_both_credentials(base / "concurrent")
        test_lockfile_symlink_keeps_the_plist_key(base / "lock-symlink")
        test_size_cap_log_names_the_key_only(base / "size-cap-log")
        test_scheduler_migrates_xml_escaped_secret_keys(base / "scheduler-escaped")
        test_scheduler_refuses_unparsed_plist(base / "scheduler-unparsed")
        test_scheduler_refreshes_a_clean_plist_without_python(base / "scheduler-no-python")
        test_scheduler_partial_secret_does_not_retarget_home(base / "scheduler-partial")
        test_trailing_newline_in_env_name_stays_in_the_plist(base / "newline-name")
        test_plist_home_selects_the_service_bootstrap_directory(base / "plist-home-config")
        test_plist_home_without_config_uses_that_directory(base / "plist-home-default")
        test_replacement_ignores_plist_home_override(base / "replacement-ignores-home")
        test_hyphenated_secret_name_is_not_treated_as_clean(base / "hyphen-name")
        test_plain_token_substring_is_not_a_secret_name(base / "not-a-token")
        test_newline_in_secret_name_is_not_treated_as_clean(base / "newline-key")
        test_file_separator_record_is_not_an_existing_token(base / "file-separator")
        test_relative_shell_home_rollback_pins_absolute_destination(base / "relative-rollback")
        test_legacy_refusal_restores_the_canonical_plist(base / "legacy-refusal")
        test_relative_plist_home_uses_launchd_working_directory(base / "relative-home")
        test_relative_home_without_working_directory_uses_launchd_root(base / "relative-root")
        test_rollback_pins_home_when_plist_overrides_home(base / "rollback-home-pin")
        test_repair_migrates_xml_escaped_keys_before_snapshot(base / "repair-escaped")
        test_repair_parse_failure_does_not_skip_migration(base / "repair-unparsed")
        if os.uname().sysname != "Darwin":
            print("repair MCP runtime migration and rollback: passed (mocked macOS APIs)")
            return
        test_scheduler_failure_restores_canonical_file_and_loaded_state(
            base / "scheduler-canonical-failure"
        )
        test_scheduler_failure_restores_legacy_file_and_loaded_state(
            base / "scheduler-legacy-failure"
        )
        test_scheduler_failure_preserves_both_unloaded_jobs(
            base / "scheduler-unloaded-failure"
        )
        test_scheduler_success_retires_legacy_after_canonical_load(
            base / "scheduler-legacy-success"
        )
    print("repair MCP runtime reader-only migration and rollback: passed")


if __name__ == "__main__":
    main()
