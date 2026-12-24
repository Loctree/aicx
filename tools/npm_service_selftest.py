"""Darwin npm service contracts with native fixtures and a mocked job manager."""

import json
import os
from pathlib import Path
import plistlib
import shutil
import subprocess
import sys
import tempfile
import unittest

from repair_mcp_runtime_selftest import fixture, write_plist

ROOT = Path(__file__).resolve().parents[1]
LABEL = "com.loctree.aicx.mcp"
INSTALL = "install-mcp-service.sh"
SCHEDULE = "install-reindex-schedule.sh"
REPAIR = "repair-mcp-runtime.sh"


@unittest.skipUnless(sys.platform == "darwin", "requires Darwin and Node")
class NpmService(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name).resolve()
        agents, self.plain, env, _, _ = fixture(self.root)
        self.mcp = agents / f"{LABEL}.plist"
        self.schedule = agents / "com.loctree.aicx.reindex.plist"
        self.link = self.root / "home/.aicx/bin/aicx"
        self.link.parent.mkdir(parents=True)
        self.env = {k: v for k, v in env.items() if k.startswith("AICX_SELFTEST_")}
        self.env.update(
            HOME=env["HOME"],
            PATH=env["PATH"],
            TMPDIR=str(self.root),
            AICX_HOME=str(self.link.parent.parent),
            AICX_SKIP_MCP_CLIENTS="1",
            AICX_MCP_PORT="19031",
            AICX_PLIST_SECRET_HELPER=env["AICX_PLIST_SECRET_HELPER"],
        )
        (self.plain.parent / "python3").symlink_to(sys.executable)
        for name in ("launchctl", "curl", "lsof"):
            self.assertEqual(
                shutil.which(name, path=self.env["PATH"]), str(self.plain.parent / name)
            )
        # Isolate each installer from its optional sibling scripts.
        for script in (INSTALL, SCHEDULE, REPAIR):
            folder = self.root / script.removesuffix(".sh")
            folder.mkdir()
            shutil.copyfile(ROOT / "tools" / script, folder / script)
        self.v1, self.first = self.package("1.0.0", nested=True)
        self.v2, self.second = self.package("2.0.0", nested=False)

    def package(self, version, nested):
        prefix = self.root / version
        modules = prefix / "lib/node_modules/@loctree"
        wrapper = modules / "aicx"
        (wrapper / "bin").mkdir(parents=True)
        for file in ("index.js", "bin/aicx"):
            shutil.copy(ROOT / "distribution/npm/aicx" / file, wrapper / file)
        shim = prefix / "bin/aicx"
        shim.parent.mkdir()
        shim.symlink_to(wrapper / "bin/aicx")
        arch = "arm64" if os.uname().machine == "arm64" else "x64"
        package = (wrapper / "node_modules/@loctree" if nested else modules) / f"aicx-darwin-{arch}"
        native = package / "bin/aicx"
        native.parent.mkdir(parents=True)
        (package / "package.json").write_text(json.dumps(dict(version=version)))
        # A long-lived process reports its loaded version again after a link swap.
        source = """
            #include <stdio.h>
            int main(int argc, char **argv) {
                puts(VERSION);
                fflush(stdout);
                if (argc > 1 && argv[1][0] == 's') {
                    getchar();
                    puts(VERSION);
                }
                return 0;
            }
        """
        subprocess.run(
            ["clang", "-x", "c", f'-DVERSION="{version}"', "-", "-o", native],
            input=source,
            text=True,
            check=True,
            env=self.env,
        )
        return shim, native

    def script(self, script, binary, check=True):
        env = self.env.copy()
        if binary:
            env["AICX_BIN"] = str(binary)
        else:
            env["PATH"] = str(self.v2.parent) + os.pathsep + env["PATH"]
        if script != REPAIR:
            env["AICX_SELFTEST_MANAGER"] = "Background"
        path = self.root / script.removesuffix(".sh") / script
        result = subprocess.run(["bash", path], env=env, text=True, capture_output=True, timeout=30)
        if check:
            self.assertEqual(result.returncode, 0, result.stderr)
        return result

    def check_program(self, plist, target):
        program = Path(plistlib.loads(plist.read_bytes())["ProgramArguments"][0])
        if target == self.plain:
            self.assertEqual(program, target)
        else:
            self.assertEqual(program, self.link)
            self.assertTrue(program.is_symlink())
            self.assertEqual(program.resolve(strict=True), target)

    def invoke(self, shim):
        result = subprocess.run(
            [shim, "--version"], env=self.env, capture_output=True, text=True, timeout=15
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        return result.stdout.strip()

    def legacy(self):
        write_plist(
            self.mcp, LABEL, [str(self.first), "serve", "--transport", "http", "--port", "19031"]
        )

    def test_program_arguments(self):
        for shim, native in [
            (self.plain, self.plain),
            (self.v1, self.first),
            (self.v2, self.second),
        ]:
            for script, plist in [(INSTALL, self.mcp), (SCHEDULE, self.schedule)]:
                with self.subTest(script=script, prefix=shim.parent.parent.name):
                    self.script(script, shim)
                    self.check_program(plist, native)
        for explicit in (self.v2, None):
            with self.subTest(explicit=bool(explicit)):
                self.legacy()
                self.script(REPAIR, explicit)
                self.check_program(self.mcp, self.second)

    def test_regular_file(self):
        for action in ("wrapper", INSTALL, SCHEDULE, REPAIR):
            with self.subTest(action=action):
                self.link.unlink(missing_ok=True)
                self.link.write_text("owner data")
                if action == "wrapper":
                    self.assertEqual(self.invoke(self.v1), "1.0.0")
                else:
                    if action == REPAIR:
                        self.legacy()
                    self.script(action, self.v2, check=False)
                self.assertFalse(self.link.is_symlink())
                self.assertEqual(self.link.read_text(), "owner data")

    def test_running_and_dangling(self):
        self.assertEqual(self.invoke(self.v1), "1.0.0")
        self.assertFalse(os.path.lexists(self.link))
        self.script(INSTALL, self.v1)
        original = self.mcp.read_bytes()
        with subprocess.Popen(
            [self.link, "serve"],
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            env=self.env,
            text=True,
        ) as running:
            self.assertEqual(running.stdout.readline().strip(), "1.0.0")
            try:
                shutil.rmtree(self.v1.parent.parent / "lib/node_modules")
                self.assertTrue(self.link.is_symlink())
                self.assertFalse(self.link.exists())
                self.assertEqual(self.invoke(self.v2), "2.0.0")
                self.check_program(self.mcp, self.second)
                self.assertEqual(self.mcp.read_bytes(), original)
                self.assertIsNone(running.poll())
            finally:
                final, _ = running.communicate("\n", timeout=10)
            self.assertEqual(final.strip(), "1.0.0")
        self.assertEqual(self.invoke(self.link), "2.0.0")

    def test_alternating_prefixes(self):
        self.script(INSTALL, self.v2)
        versions = []
        for shim in [self.v1, self.v2] * 2:
            self.assertEqual(self.invoke(shim), shim.parent.parent.name)
            versions.append(self.invoke(self.link))
        self.assertEqual(versions, ["2.0.0"] * 4)


if __name__ == "__main__":
    unittest.main()
