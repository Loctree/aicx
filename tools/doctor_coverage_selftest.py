"""Exercise both doctor modes with current and partially read sources."""

import http.server
import json
import plistlib
import sys
import threading
import unittest

from live_reads_selftest import BINARY, Sandbox


class Doctor(Sandbox):
    def report(self, *args):
        return json.loads(self.cli("doctor", "--format", "json", *args).stdout)

    def test_running_service(self):
        class Health(http.server.BaseHTTPRequestHandler):
            def log_message(self, *args):
                pass

            def do_GET(self):
                self.server.calls.append(self.path)
                self.send_response(200)
                self.end_headers()
                self.wfile.write(json.dumps(dict(ok=True, version=self.server.version)).encode())

        version = self.cli("--version").stdout.split()[1]
        folder = self.home / "Library/LaunchAgents"
        folder.mkdir(parents=True)
        plist = folder / "com.loctree.aicx.mcp.plist"
        with http.server.HTTPServer(("127.0.0.1", 0), Health) as service:
            service.calls = []
            service.version = "0.1.0"
            thread = threading.Thread(target=service.serve_forever)
            thread.start()
            try:
                for current in (False, True):
                    with self.subTest(current=current):
                        program = (
                            BINARY if current else self.home / "node_modules/@loctree/aicx/bin/aicx"
                        )
                        plist.write_bytes(
                            plistlib.dumps(
                                dict(
                                    ProgramArguments=[
                                        str(program),
                                        "serve",
                                        "--transport",
                                        "http",
                                        "--port",
                                        str(service.server_port),
                                    ]
                                )
                            )
                        )
                        if current:
                            service.version = version
                        service.calls.clear()
                        report = self.report()
                        self.assertEqual(service.calls, ["/health"])
                        pair = report["binary_pair"]
                        self.assertIn(version, pair["detail"])
                        self.assertIn(
                            "running service " + (version if current else "version drift"),
                            pair["detail"],
                        )
                        if current:
                            self.assertEqual(pair["severity"], "green")
                            self.assertIn("matches CLI", pair["detail"])
                        else:
                            self.assertIn(service.version, pair["detail"])
                            self.assertEqual(pair["severity"], "warning")
                            # Only macOS can repair the service in place. Other
                            # systems must not be sent to a command that refuses.
                            expect = self.assertIn if sys.platform == "darwin" else self.assertNotIn
                            for check in (pair, report["http_auth_token"]):
                                expect("aicx doctor --repair-runtime", check["recommendation"])
                            if sys.platform.startswith("linux"):
                                self.assertIn("systemctl --user restart", pair["recommendation"])
                            self.assertIn("node_modules", report["http_auth_token"]["detail"])
            finally:
                service.shutdown()
                thread.join()

    def test_coverage(self):
        self.seed()
        original = self.raw.read_bytes()
        self.raw.write_bytes(original + b"bad record\nbad record\n")
        self.cli("index", "--cache-extracts")
        (receipt,) = (self.store / "indexed").rglob("source-coverage.v1.json")
        partial = json.loads(receipt.read_text())
        self.assertTrue(partial["details"])
        for case in ("partial", "deferred", "both", "clean"):
            # Replay the writer's recorded race outcomes deterministically.
            if case in ("deferred", "both"):
                data = json.loads(json.dumps(partial))
                if case == "deferred":
                    data["details"].clear()
                data["omitted"] = dict.fromkeys(
                    ["writing", "changed"], "source_changed_during_read"
                )
                data["unfinished_tails"] = {"writing": "pending"}
                for reason in ("source_changed_using_prior_extract", "source_changed_after_read"):
                    data["details"][reason] = dict(
                        partial_records={}, truncated={}, uncertain={reason: 1}
                    )
                receipt.write_text(json.dumps(data))
            elif case == "clean":
                self.raw.write_bytes(original)
                self.cli("index", "--full-rescan", "--cache-extracts")
            for flags in ([], ["--deep"]):
                with self.subTest(case=case, flags=flags):
                    report = self.report(*flags)
                    check = report["steer_lance"]
                    self.assertEqual(check["name"], "steer_current_metadata")
                    self.assertEqual(check["severity"], "green" if case == "clean" else "warning")
                    if case != "clean":
                        self.assertNotEqual(report["overall"], "green")
                    detail = check["detail"]
                    if case in ("partial", "both"):
                        self.assertIn("partially read sources: 1 (malformed record=1)", detail)
                    else:
                        self.assertNotIn("partially read sources", detail)
                    if case in ("deferred", "both"):
                        self.assertIn("deferred sources: 4 ", detail)
                        for reason in (
                            "changed during read",
                            "unfinished tail",
                            "prior extract carried forward",
                            "changed after read",
                        ):
                            self.assertIn(reason + "=1", detail)
                    else:
                        self.assertNotIn("deferred sources", detail)


if __name__ == "__main__":
    unittest.main()
