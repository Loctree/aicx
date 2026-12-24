"""Run with AICX_BIN set to the freshly built CLI. Uses only synthetic homes."""

import datetime
import http.client
import json
import os
from pathlib import Path
import secrets
import socket
import subprocess
import tempfile
import time
import unittest
from urllib.parse import urlencode

BINARY = Path(os.environ["AICX_BIN"]).resolve(strict=True)
PUBLIC = "sunflower"
PRIVATE = "nightingale"
OPEN_ID = "11111111-2222-4333-8444-555555555555"
HIDDEN_ID = "66666666-7777-4888-8999-000000000000"


class Sandbox(unittest.TestCase):
    def setUp(self):
        work = tempfile.TemporaryDirectory()
        self.addCleanup(work.cleanup)
        self.home = Path(work.name).resolve()
        self.store = self.home / ".aicx"
        self.store.mkdir()
        self.rules = self.store / ".aicxignore"
        self.env = dict(
            HOME=str(self.home),
            AICX_HOME=str(self.store),
            PATH=str(BINARY.parent) + os.pathsep + os.environ["PATH"],
            XDG_CONFIG_HOME=str(self.home / ".config"),
            AICX_ALLOW_TMP="1",
            AICX_ONBOARDING_NO_OPEN="1",
            AICX_NO_MUTATION_WARN="1",
        )

    def cli(self, *args, check=True):
        return subprocess.run(
            [BINARY, *args],
            env=self.env,
            cwd=self.home,
            capture_output=True,
            text=True,
            timeout=60,
            check=check,
        )

    def source(self, sid, repo, turns):
        now = datetime.datetime.now(datetime.timezone.utc) - datetime.timedelta(minutes=5)
        path = self.home / ".codex/sessions" / now.strftime("%Y/%m/%d")
        path.mkdir(parents=True, exist_ok=True)
        path /= f"rollout-{now:%Y-%m-%dT%H-%M-%S}-{sid}.jsonl"
        rows = []

        def write(kind, **payload):
            stamp = now + datetime.timedelta(seconds=len(rows))
            rows.append(
                json.dumps(
                    dict(timestamp=stamp.strftime("%Y-%m-%dT%H:%M:%SZ"), type=kind, payload=payload)
                )
            )

        write("session_meta", id=sid, cwd=str(repo))
        for cwd, token in turns:
            cwd.joinpath(".git").mkdir(parents=True, exist_ok=True)
            write("turn_context", cwd=str(cwd))
            write(
                "response_item",
                type="message",
                role="user",
                content=[
                    dict(type="input_text", text=f"Decision: preserve the {token} migration plan.")
                ],
            )
            write(
                "response_item",
                type="message",
                role="assistant",
                content=[dict(type="output_text", text=f"Recorded the {token} plan.")],
            )
        path.write_text("\n".join(rows) + "\n")
        return path

    def seed(self):
        self.open = self.home / "example/garden"
        self.hidden = self.home / "example/aviary"
        self.source(OPEN_ID, self.open, [(self.open, PUBLIC)])
        self.raw = self.source(HIDDEN_ID, self.hidden, [(self.hidden, PRIVATE)])

    def start(self):
        with socket.socket() as sock:
            sock.bind(("127.0.0.1", 0))
            self.port = sock.getsockname()[1]
        token = secrets.token_hex(24)
        self.headers = {
            "Authorization": f"Bearer {token}",
            "Content-Type": "application/json",
            "Accept": "application/json, text/event-stream",
        }
        self.server = subprocess.Popen(
            [BINARY, "serve", "--transport", "http", "--port", str(self.port)],
            env=self.env | {"AICX_HTTP_AUTH_TOKEN": token},
            cwd=self.home,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        self.addCleanup(self.stop)
        deadline = time.monotonic() + 30.0
        last_error = None
        while time.monotonic() < deadline:
            self.assertIsNone(self.server.poll())
            try:
                if self.get("health")[0] == 200:
                    break
            except (ConnectionRefusedError, OSError, http.client.HTTPException) as exc:
                last_error = exc
            time.sleep(0.1)
        else:
            self.fail(f"server did not start within 30s (last_error={last_error!r})")
        self.sequence = 0
        self.info = self.rpc(
            "initialize",
            protocolVersion="2025-03-26",
            capabilities={},
            clientInfo=dict(name="reader", version="1"),
        )
        self.rpc("notifications/initialized")

    def stop(self):
        self.server.terminate()
        self.server.wait(timeout=10)

    def request(self, route, body=None):
        client = http.client.HTTPConnection("127.0.0.1", self.port, timeout=15)
        try:
            client.request("GET" if body is None else "POST", route, body, self.headers)
            response = client.getresponse()
            if session := response.getheader("Mcp-Session-Id"):
                self.headers["Mcp-Session-Id"] = session
            data = response.read().decode()
            self.assertNotEqual(response.status, 429, route)
            return response.status, data
        finally:
            client.close()

    def get(self, route, **params):
        return self.request("/api/" + route + "?" + urlencode(params))

    def rpc(self, method, **params):
        message = dict(jsonrpc="2.0", method=method, params=params)
        if not method.startswith("notifications/"):
            self.sequence += 1
            message["id"] = self.sequence
        status, data = self.request("/mcp", json.dumps(message))
        if "id" not in message:
            self.assertEqual(status, 202)
            return
        self.assertEqual(status, 200, data)
        for line in data.splitlines():
            if line.startswith("data:"):
                data = line[5:]
        result = json.loads(data)
        self.assertEqual(result["id"], self.sequence)
        return result

    def tool(self, name, **args):
        reply = self.rpc("tools/call", name="aicx_" + name, arguments=args)
        if "error" in reply:
            return False, json.dumps(reply["error"])
        result = reply["result"]
        return not result.get("isError"), "\n".join(x["text"] for x in result["content"])


class LegacyReads(Sandbox):
    def test_snapshot_policy(self):
        card = (
            self.store
            / "store/local/demo/2026_0224/conversations/codex/2026_0224_codex_demo001_001.md"
        )
        card.parent.mkdir(parents=True)
        card.write_text(f"# demo\n\n### 2026-02-24 10:11:12 UTC | user\n> {PRIVATE}\n")
        self.start()
        self.assertFalse((self.store / "catalog/sessions.jsonl").exists())
        (row,) = json.loads(self.get("browse")[1])["records"]
        routes = [
            ("browse", {}),
            ("detail", dict(id=row["id"])),
            ("chunk", dict(id=row["id"])),
            ("chunk", dict(path=row["relative_path"])),
        ]
        rule = str(card.relative_to(self.store)).encode()
        policies = [
            ("before", b""),
            ("hidden", rule),
            ("invalid UTF-8", b"\xff"),
            ("bad glob", b"["),
            ("unreadable", rule),
            ("restored", b""),
        ]
        for phase, data in policies:
            self.rules.write_bytes(data)
            if phase == "unreadable":
                self.rules.chmod(0)
                if os.access(self.rules, os.R_OK):
                    self.rules.chmod(0o600)
                    continue
            try:
                for tool, args in [
                    ("rank", dict(project="local/demo", hours=0)),
                    ("read", dict(reference=str(card))),
                ]:
                    with self.subTest(phase=phase, tool=tool):
                        ok, result = self.tool(tool, **args)
                        marker = card.name if tool == "rank" else PRIVATE
                        if phase in ("before", "restored"):
                            self.assertTrue(ok)
                            self.assertIn(marker, result)
                        else:
                            self.assertNotIn(marker, result)
                for route, params in routes:
                    with self.subTest(phase=phase, route=route, key=list(params)):
                        status, body = self.get(route, **params)
                        if phase in ("before", "restored"):
                            self.assertEqual(status, 200)
                            self.assertIn(PRIVATE, body)
                        else:
                            self.assertFalse(
                                PRIVATE in body, f"hidden body returned with HTTP {status}"
                            )
                            self.assertNotIn(card.name, body)
                            if phase == "hidden" and route == "browse":
                                self.assertNotIn(row["project"], json.loads(body)["projects"])
                            else:
                                self.assertGreaterEqual(status, 400)
            finally:
                self.rules.chmod(0o600)


class LiveReads(Sandbox):
    def surfaces(self, phase):
        for name, args in [
            ("list", ["sessions", "list", "--format", "json"]),
            ("show", ["sessions", "show", HIDDEN_ID, "-j"]),
            ("intents", ["intents", "--emit", "json"]),
            ("utterances", ["utterances", "-j"]),
            ("session search", ["search", "migration", "--session", HIDDEN_ID, "-j"]),
            ("search", ["search", "migration", "-j"]),
            ("steer", ["steer", "-j"]),
            ("continuity", ["continuity", "show", "-p", "example/aviary", "--no-refresh"]),
        ]:
            result = self.cli(*args, check=False)
            yield "cli", name, result.returncode == 0, result.stdout + result.stderr
        for ref, path in [("source", self.raw), ("extract", self.extract)]:
            result = self.cli("read", path, "-j", check=False)
            yield "cli", ref, result.returncode == 0, result.stdout + result.stderr
            yield "mcp", ref, *self.tool("read", reference=str(path))
        for name, params in [
            ("sessions", {}),
            ("session", dict(session=HIDDEN_ID)),
            ("session", dict(session=HIDDEN_ID, conversation=False)),
            ("intents", {}),
            ("search", dict(query="migration", slim=False)),
            ("steer", {}),
            ("continuity", dict(project="example/aviary")),
        ]:
            label = "metadata" if params.get("conversation") is False else name
            yield "mcp", label, *self.tool(name, **params)
        for route, params in [
            ("browse", {}),
            ("browse", dict(catalog="true")),
            ("detail", dict(id=self.row)),
            ("detail", dict(id=self.row, full=1)),
            ("chunk", dict(id=self.row)),
            ("search/semantic", dict(q="migration")),
            ("search/steer", {}),
            ("intents", {}),
            ("continuity", dict(project="example/aviary")),
        ]:
            status, body = self.get(route, **params)
            label = route.split("/")[-1]
            if "catalog" in params:
                label = "catalog"
            if "full" in params:
                label = "full"
            yield "dashboard", label, status == 200, body
        out = self.home / phase
        result = self.cli("conversations", "--agent", "codex", "--out-dir", out, check=False)
        files = [str(p.relative_to(out)) + p.read_text() for p in out.rglob("*.json")]
        yield "export", "batch", result.returncode == 0, "\n".join(files)
        for option, value in [("--session", HIDDEN_ID), ("--file", self.raw)]:
            dest = self.home / f"{phase}{option}.md"
            result = self.cli("extract", "codex", option, value, "-o", dest, check=False)
            yield (
                "export",
                option,
                result.returncode == 0,
                dest.read_text() if dest.exists() else "",
            )

    def check_phase(self, phase, hidden):
        for channel, name, ok, body in self.surfaces(phase):
            with self.subTest(phase=phase, channel=channel, name=name):
                if not hidden:
                    self.assertTrue(ok, body[:300])
                    marker = (
                        HIDDEN_ID
                        if name in ("sessions", "list", "metadata", "steer", "catalog")
                        else PRIVATE
                    )
                    self.assertIn(marker, body)
                    continue
                # A refusal can repeat the reference supplied by the caller.
                if name in ("source", "extract"):
                    body = body.replace(str(self.raw), "").replace(str(self.extract), "")
                if name in ("session", "metadata", "show", "session search"):
                    body = body.replace(HIDDEN_ID, "")
                if name == "continuity":
                    body = body.replace("example/aviary", "")
                for marker in (PRIVATE, HIDDEN_ID, "aviary", "AICX session extract"):
                    self.assertFalse(marker in body, f"returned {marker}")
                if name in (
                    "list",
                    "sessions",
                    "intents",
                    "utterances",
                    "browse",
                    "catalog",
                    "batch",
                ):
                    self.assertTrue(ok)
                    self.assertIn(
                        OPEN_ID if name in ("list", "sessions", "catalog") else PUBLIC, body
                    )
                elif name in ("search", "semantic", "steer"):
                    self.assertFalse(ok)
                    self.assertIn(
                        "privacy policy changed" if name == "steer" else "retrieval_manifest_stale",
                        body,
                    )
                elif name in ("source", "extract"):
                    self.assertFalse(ok)
                    self.assertIn("chunk not found", body)
                elif name in ("session", "metadata", "show", "session search"):
                    self.assertFalse(ok)
                    self.assertRegex(
                        body, "session_not_found|not found|no session found|no .*session matched"
                    )
                elif name in ("detail", "full", "chunk"):
                    self.assertFalse(ok)

    def test_live_policy(self):
        self.seed()
        self.cli("index", "--cache-extracts")
        self.extract = self.store / f"extracts/codex/{HIDDEN_ID}_conversation.md"
        self.assertIn(PRIVATE, self.extract.read_text())
        current = self.store / "indexed/_all/hybrid/CURRENT"
        generation = current.read_bytes()
        self.start()
        records = json.loads(self.get("browse")[1])["records"]
        (self.row,) = [r["id"] for r in records if r["session_id"] == HIDDEN_ID]
        self.check_phase("before", False)
        for kind, path in [("checkout", self.hidden), ("source", self.raw)]:
            self.rules.write_text(str(path) + "\n")
            self.check_phase(kind, True)
            self.check_protocol()
            self.rules.unlink()
            self.check_phase(kind + "-restored", False)
            self.assertEqual(current.read_bytes(), generation)
            self.assertIsNone(self.server.poll())

    def check_protocol(self):
        for method, key in [
            ("resources/list", "resources"),
            ("prompts/list", "prompts"),
            ("resources/templates/list", "resourceTemplates"),
        ]:
            self.assertEqual(self.rpc(method)["result"][key], [])
        for method, params in [
            ("resources/read", dict(uri="aicx://sessions/" + HIDDEN_ID)),
            ("prompts/get", dict(name="session", arguments=dict(session=HIDDEN_ID))),
        ]:
            self.assertEqual(self.rpc(method, **params)["error"]["code"], -32601)

    def test_public_queries_after_one_exclusion(self):
        self.seed()
        # Increase the corpus for a local cost measurement without imposing
        # a machine-specific latency threshold on the regression test.
        count = int(os.environ.get("AICX_TEST_CORPUS_SIZE", "2"))
        for n in range(count - 2):
            self.source(
                f"22222222-3333-4444-8555-{n:012d}", self.open, [(self.open, f"gardenia{n}")] * 5
            )

        for phase in ("initial", "restricted", "republished"):
            if phase == "restricted":
                self.rules.write_text(str(self.hidden) + "\n")
            else:
                start = time.monotonic()
                self.cli("index", "--cache-extracts")
                print(f"{phase} index ({count} sessions) {time.monotonic() - start:.3f}s")
            for args in [
                ("search", PUBLIC, "-j"),
                ("steer", "-p", "example/garden", "-j", "--limit", str(count)),
            ]:
                with self.subTest(phase=phase, command=args[0]):
                    start = time.monotonic()
                    result = self.cli(*args, check=False)
                    print(
                        f"{phase} {args[0]} {time.monotonic() - start:.3f}s exit={result.returncode}"
                    )
                    self.assertNotIn(HIDDEN_ID, result.stdout)
                    if phase == "restricted":
                        self.assertNotEqual(result.returncode, 0)
                        self.assertIn("privacy policy changed", result.stderr)
                    else:
                        self.assertEqual(result.returncode, 0, result.stderr)
                        self.assertIn(OPEN_ID, result.stdout)

    def test_reader_cache(self):
        self.seed()
        self.cli("catalog", "rebuild")
        self.start()
        for rule in (None, self.hidden, None, self.raw, None):
            self.rules.write_text(str(rule) + "\n" if rule else "")
            ok, data = self.tool("intents")
            self.assertTrue(ok)
            self.assertIn(PUBLIC, data)
            self.assertEqual(PRIVATE in data, rule is None)
            files = (self.store / "reader-conversations-v1").rglob("catalog-source-v1-*")
            cached = b"".join(p.read_bytes() for p in files if p.is_file())
            self.assertIn(PUBLIC.encode(), cached)
            self.assertEqual(PRIVATE.encode() in cached, rule is None)

    def test_long_response_files(self):
        self.seed()
        # Force a response well beyond the ordinary preview budget.
        text = " ".join(f"note{n}" for n in range(5000))
        self.raw.write_text(self.raw.read_text().replace(PRIVATE, PRIVATE + " " + text))
        self.cli("index", "--cache-extracts")
        self.start()
        ok, response = self.tool("session", session=HIDDEN_ID)
        self.assertTrue(ok)
        self.assertIn(PRIVATE, response)
        self.assertIn("note4999", response)
        self.rules.write_text(str(self.hidden) + "\n")
        before = {p: p.stat().st_mtime_ns for p in self.home.rglob("*") if p.is_file()}
        for name, args in [
            ("session", dict(session=HIDDEN_ID)),
            ("intents", {}),
            ("sessions", {}),
            ("read", dict(reference=str(self.raw))),
            ("search", dict(query="migration", slim=False, verbose=True)),
            ("steer", {}),
            ("index_status", {}),
        ]:
            with self.subTest(tool=name):
                ok, data = self.tool(name, **args)
                self.assertNotIn(PRIVATE, data)
                if name in ("sessions", "intents", "index_status"):
                    self.assertTrue(ok)
                else:
                    self.assertFalse(ok)
        for path in self.home.rglob("*"):
            if path.is_file() and before.get(path) != path.stat().st_mtime_ns:
                self.assertFalse(
                    PRIVATE.encode() in path.read_bytes(), str(path.relative_to(self.home))
                )

    def test_mixed_turns(self):
        garden = self.home / "example/garden"
        aviary = self.home / "example/aviary"
        self.source(OPEN_ID, garden, [(garden, PUBLIC), (aviary, PRIVATE)])
        self.source(HIDDEN_ID, garden, [(aviary, PRIVATE)])
        self.cli("index", "--cache-extracts")
        self.start()
        for phase in ("before", "hidden", "restored"):
            self.rules.write_text(str(aviary) + "\n" if phase == "hidden" else "")
            for sid in (OPEN_ID, HIDDEN_ID):
                with self.subTest(phase=phase, sid=sid):
                    ok, data = self.tool("session", session=sid)
                    if sid == OPEN_ID:
                        self.assertTrue(ok)
                        self.assertIn(PUBLIC, data)
                    if phase == "hidden":
                        self.assertNotIn(PRIVATE, data)
                        if sid == HIDDEN_ID:
                            self.assertFalse(ok)
                            self.assertIn("session_not_found", data)
                    else:
                        self.assertTrue(ok)
                        self.assertIn(PRIVATE, data)


if __name__ == "__main__":
    unittest.main()
