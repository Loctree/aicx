#!/usr/bin/env python3
"""Connecting a client must not replace a connection somebody already made."""

import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import tomllib
import unittest

TOOL = Path(__file__).with_name("configure_mcp_clients.py")
URL = "http://127.0.0.1:18044/mcp"
TOKEN = "unit-test-token"


class ExistingConnection(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory(prefix="aicx-clients-")
        self.addCleanup(directory.cleanup)
        self.home = Path(directory.name)
        (self.home / ".aicx").mkdir()
        (self.home / ".aicx/auth-token").write_text(TOKEN + "\n")

    def wire(self, rel, body):
        path = self.home / rel
        path.parent.mkdir(exist_ok=True)
        path.write_text(body)
        environment = {"PATH": os.environ["PATH"], "HOME": str(self.home)}
        result = subprocess.run(
            [sys.executable, "-B", TOOL, "--wire-defaults", "--transport", "http",
             "--host", "127.0.0.1", "--port", "18044"],
            env=environment, text=True, capture_output=True, check=False,
        )
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertNotIn(TOKEN, result.stdout + result.stderr)
        return path.read_text()

    def unchanged(self, rel, body):
        with self.subTest(body=body):
            self.assertEqual(self.wire(rel, body), body)

    def test_own_credential_stays(self):
        for extra in ({"headersHelper": "/opt/helper"},
                      {"headers": {"Authorization": "Bearer ${AICX_TOKEN}"}}):
            entry = {"type": "http", "url": URL, **extra}
            self.unchanged(".claude.json", json.dumps({"mcpServers": {"aicx": entry}}))
        for extra in ('bearer_token_env_var = "AICX_TOKEN"',
                      'env_http_headers = { Authorization = "AICX_HEADER" }'):
            self.unchanged(".codex/config.toml",
                           f'# mine\n[mcp_servers.aicx]\nurl = "{URL}"\n{extra}\n')

    def test_same_service_is_not_added_twice(self):
        url = URL.replace("127.0.0.1", "localhost")
        entry = {"type": "http", "url": url, "headersHelper": "/opt/helper"}
        self.unchanged(".claude.json", json.dumps({"mcpServers": {"aicx-local": entry}}))
        body = f'[mcp_servers.aicx-local]\nurl = "{url}"\nbearer_token_env_var = "AICX_TOKEN"\n'
        self.unchanged(".codex/config.toml", body)
        servers = tomllib.loads(self.wire(".codex/config.toml", body.replace("18044", "18045")))
        self.assertEqual(set(servers["mcp_servers"]), {"aicx-local", "aicx"})

    def test_old_token_is_refreshed_and_the_rest_kept(self):
        entry = {"type": "http", "url": URL, "timeout": 90000,
                 "headers": {"Authorization": "Bearer old", "X-Team": "blue"}}
        after = json.loads(self.wire(".claude.json", json.dumps({"mcpServers": {"aicx": entry}})))
        entry["headers"]["Authorization"] = f"Bearer {TOKEN}"
        self.assertEqual(after["mcpServers"]["aicx"], entry)
        after = tomllib.loads(self.wire(
            ".codex/config.toml",
            f'[mcp_servers.aicx]\nurl = "{URL}"\nstartup_timeout_sec = 20\n'
            'http_headers = { Authorization = "Bearer old", X-Team = "blue" }\n'))
        self.assertEqual(after["mcp_servers"]["aicx"], {
            "url": URL, "startup_timeout_sec": 20,
            "http_headers": {"Authorization": f"Bearer {TOKEN}", "X-Team": "blue"}})

    def test_python_without_a_toml_parser(self):
        """macOS ships Python 3.9. Ordinary Codex settings must not stop it."""
        rest = ('model = "m"\nratio = 1.5\n\n[projects."/work"]\nlevels = [1, 2]\n\n'
                '[mcp_servers.other]\ncommand = "other"\n')
        path = self.home / "config.toml"
        script = ("import sys; from pathlib import Path; import configure_mcp_clients as tool; "
                  "tool.tomllib = None; spec = {'transport': 'http', 'url': sys.argv[2], "
                  "'token': sys.argv[3]}; "
                  "print(tool.apply_toml_entry(Path(sys.argv[1]), *tool.codex_fields(spec)))")

        def wire():
            return subprocess.run(
                [sys.executable, "-B", "-c", script, path, URL, TOKEN],
                cwd=TOOL.parent, text=True, capture_output=True, check=True).stdout.strip()

        path.write_text(rest)
        self.assertEqual(wire(), "configured")
        self.assertTrue(path.read_text().startswith(rest))
        self.assertEqual(tomllib.loads(path.read_text())["mcp_servers"]["aicx"], {
            "url": URL, "http_headers": {"Authorization": f"Bearer {TOKEN}"}})

        # It cannot tell how this connection signs in, so it must not touch it.
        for host in ("127.0.0.1", "localhost"):
            body = rest + (f'\n[mcp_servers.aicx-local]\nurl = "{URL.replace("127.0.0.1", host)}"\n'
                           'bearer_token_env_var = "AICX_TOKEN"\n')
            path.write_text(body)
            self.assertRegex(wire(), "^failed")
            self.assertEqual(path.read_text(), body)


if __name__ == "__main__":
    unittest.main()
