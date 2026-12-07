#!/usr/bin/env python3
"""Service installer regressions using real shell/PowerShell and mocked OS APIs."""

import os
import plistlib
import shutil
import subprocess
import tempfile
from pathlib import Path

from repair_mcp_runtime_selftest import fixture

ROOT = Path(__file__).resolve().parents[1]


def linux_installer(root: Path) -> None:
    root.mkdir()
    bin_dir = root / 'space %u $HOME "quote" \\slash'
    bin_dir.mkdir()
    launcher = bin_dir / "aicx"
    launcher.write_text("#!/bin/sh\nexit 0\n")
    launcher.chmod(0o755)
    fake_bin = root / "bin"
    fake_bin.mkdir()
    if os.uname().sysname != "Linux":
        uname = fake_bin / "uname"
        uname.write_text("#!/bin/sh\necho Linux\n")
        uname.chmod(0o755)
    systemctl = fake_bin / "systemctl"
    systemctl.write_text('#!/bin/sh\nprintf "%s\\n" "$*" >> "$CALLS"\n')
    systemctl.chmod(0o755)
    env = os.environ | {
        "PATH": f"{fake_bin}:{os.environ['PATH']}",
        "HOME": str(root),
        "XDG_CONFIG_HOME": str(root / "config"),
        "AICX_BIN": str(launcher),
        "CALLS": str(root / "calls"),
    }
    script = ROOT / "tools/install-mcp-service-linux.sh"
    subprocess.run(["bash", str(script)], env=env, check=True, capture_output=True)
    unit = root / "config/systemd/user/aicx-mcp.service"
    content = unit.read_text()
    escaped = str(launcher).replace("\\", "\\\\").replace('"', '\\"').replace("%", "%%").replace("$", "$$")
    assert f'ExecStart=/usr/bin/env "{escaped}" serve ' in content
    assert (root / "calls").read_text().splitlines() == [
        "--user daemon-reload", "--user enable --now aicx-mcp.service"
    ]
    if shutil.which("systemd-analyze"):
        verified = subprocess.run(["systemd-analyze", "verify", str(unit)], capture_output=True, text=True)
        assert verified.returncode == 0, verified.stderr
    before = unit.read_bytes()
    for port in ("bad\nRestart=always", "0", "65536"):
        result = subprocess.run(["bash", str(script)], env=env | {"AICX_MCP_PORT": port}, capture_output=True)
        assert result.returncode != 0
        assert unit.read_bytes() == before
    assert "Environment=" not in content

    custom_home = root / 'home %u $LITERAL "quote" \\slash'
    subprocess.run(
        ["bash", str(script)],
        env=env | {"AICX_HOME": str(custom_home)},
        check=True,
        capture_output=True,
    )
    home_content = unit.read_text()
    escaped_home = (
        str(custom_home)
        .replace("\\", "\\\\")
        .replace('"', '\\"')
        .replace("%", "%%")
    )
    assert f'Environment="AICX_HOME={escaped_home}"' in home_content
    if shutil.which("systemd-analyze"):
        verified = subprocess.run(["systemd-analyze", "verify", str(unit)], capture_output=True, text=True)
        assert verified.returncode == 0, verified.stderr
    before_home = unit.read_bytes()
    bad_home = subprocess.run(
        ["bash", str(script)],
        env=env | {"AICX_HOME": "bad\nExecStart=/bin/evil"},
        capture_output=True,
    )
    assert bad_home.returncode != 0
    assert unit.read_bytes() == before_home


def darwin_installer(root: Path) -> None:
    agents, launcher, env, launchctl_log, _ = fixture(root)
    # Isolate the actual installer from its production helper files.
    script = root / "install-mcp-service.sh"
    shutil.copyfile(ROOT / "tools/install-mcp-service.sh", script)
    scheduler = root / "install-reindex-schedule.sh"
    scheduler.write_text("#!/bin/sh\nexit 1\n")  # non-Aqua scheduler defers too
    standalone = launcher.parent / "aicx-mcp"
    standalone.write_text("#!/bin/sh\nexit 99\n")
    standalone.chmod(0o755)
    deferred_env = env | {
        "AICX_SELFTEST_MANAGER": "Background",
        "AICX_SKIP_MCP_CLIENTS": "1",
    }
    result = subprocess.run(["bash", str(script)], env=deferred_env, check=True, capture_output=True, text=True)
    plist = plistlib.loads((agents / "com.loctree.aicx.mcp.plist").read_bytes())
    assert plist["ProgramArguments"][:2] == [str(launcher), "serve"]
    assert "NOT loaded" in result.stdout
    assert "bootstrap " not in launchctl_log.read_text()
    # An explicit old standalone path must also resolve to the hybrid sibling.
    subprocess.run(["bash", str(script)], env=deferred_env | {"AICX_BIN": str(standalone)}, check=True, capture_output=True)
    plist = plistlib.loads((agents / "com.loctree.aicx.mcp.plist").read_bytes())
    assert plist["ProgramArguments"][:2] == [str(launcher), "serve"]
    launcher.unlink()
    result = subprocess.run(["bash", str(script)], env=deferred_env | {"AICX_BIN": str(standalone)}, capture_output=True)
    assert result.returncode != 0

    # macOS npm wrapper unwrap contract: a `#!/usr/bin/env node` shim pointing
    # at @loctree/aicx/bin/aicx must resolve to the sibling native Mach-O binary
    # in BOTH mcp and reindex plists, while non-node stubs stay untouched.
    arch = "darwin-arm64" if os.uname().machine in ("arm64", "aarch64") else "darwin-x64"
    for layout in ("nested", "hoisted"):
        npm_root = root / f"npm-{layout}"
        wrapper = npm_root / "lib/node_modules/@loctree/aicx/bin/aicx"
        wrapper.parent.mkdir(parents=True)
        wrapper.write_text("#!/usr/bin/env node\nconsole.log('shim');\n")
        wrapper.chmod(0o755)
        if layout == "nested":
            native = wrapper.parent.parent / f"node_modules/@loctree/aicx-{arch}/bin/aicx"
        else:
            native = wrapper.parent.parent.parent / f"aicx-{arch}/bin/aicx"
        native.parent.mkdir(parents=True)
        native.write_text("#!/bin/sh\nexit 0\n")
        native.chmod(0o755)
        bin_link = npm_root / "bin/aicx"
        bin_link.parent.mkdir(parents=True)
        bin_link.symlink_to(wrapper)

        subprocess.run(["bash", str(script)], env=deferred_env | {"AICX_BIN": str(bin_link)}, check=True, capture_output=True)
        mcp_plist = plistlib.loads((agents / "com.loctree.aicx.mcp.plist").read_bytes())
        assert Path(mcp_plist["ProgramArguments"][0]).resolve() == native.resolve(), (
            f"mcp plist ({layout}) should unwrap node shim to {native}, got {mcp_plist['ProgramArguments'][0]}"
        )

        reindex_script = root / f"install-reindex-schedule-{layout}.sh"
        shutil.copyfile(ROOT / "tools/install-reindex-schedule.sh", reindex_script)
        subprocess.run(
            ["bash", str(reindex_script)],
            env=env | {"AICX_BIN": str(bin_link)},
            check=True,
            capture_output=True,
        )
        reindex_plist = plistlib.loads((agents / "com.loctree.aicx.reindex.plist").read_bytes())
        assert Path(reindex_plist["ProgramArguments"][0]).resolve() == native.resolve(), (
            f"reindex plist ({layout}) should unwrap node shim to {native}, got {reindex_plist['ProgramArguments'][0]}"
        )


def main() -> None:
    if os.name == "nt":
        print("MCP installer mocks run on POSIX hosts (including PowerShell); covered by Linux CI")
        return
    with tempfile.TemporaryDirectory(prefix=".aicx-service-test-", dir=ROOT) as raw:
        root = Path(raw)
        linux_installer(root / "linux")
        darwin_installer(root / "darwin")
        if shutil.which("pwsh"):
            subprocess.run(
                ["pwsh", "-NoProfile", "-File", str(ROOT / "tools/install_mcp_service_selftest.ps1"), str(root / "windows")],
                check=True,
            )
        else:
            print("Windows scheduled task tests skipped: pwsh unavailable")
    print("MCP service installer contracts: passed")


if __name__ == "__main__":
    main()
