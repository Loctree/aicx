"""Offline regression controls for the Git blob check."""

import contextlib
import io
import unittest
from unittest.mock import patch

import check_fixture_privacy as guard


class FixturePrivacy(unittest.TestCase):
    def rejected(self, line, path="sample.txt"):
        output = io.StringIO()
        with contextlib.redirect_stdout(output):
            self.assertTrue(guard.check(path, ("first\n" + line + "\n").encode()))
        self.assertEqual(output.getvalue(), f"{path}:2\n")

    def test_paths(self):
        for prefix in ["/Users/", "/home/", "C:\\Users\\", "file:///Users%2F"]:
            self.rejected(prefix + "guest/repo")
        self.assertFalse(guard.flagged("/Users/user/garden"))

    def test_person_and_repository(self):
        with patch.object(guard, "RESTRICTED", {guard.digest("orchard"), guard.digest("berry-tools")}):
            self.rejected("Author: ORCHARD")
            self.rejected("checkout demo/berry-tools/src")
            self.rejected(r"\u006frchard")

    def test_path_only(self):
        path = "examples/" + "W" + "9-T7.txt"
        output = io.StringIO()
        with contextlib.redirect_stdout(output):
            self.assertTrue(guard.check(path, b""))
        self.assertEqual(output.getvalue(), f"{path}:1\n")

    def test_record_id_and_map(self):
        record = "01234567-" + "abcd-7123-8abc-" + "0123456789ab"
        self.rejected(record)
        self.rejected("agent__abcde123" + "__2020-03-04__abcde456")
        self.rejected("demo-" + "200101-123456-56789")
        self.assertFalse(guard.flagged(record.replace("abcd-", "0000-")))

    def test_known_phrase(self):
        with patch.object(guard, "PHRASES", {guard.digest("skąd wraca paczka")}):
            self.rejected("Skąd, WRACA paczka?")
            self.assertFalse(guard.flagged("Skąd wraca wózek?"))

    def test_network_examples(self):
        for value in ["100." + "65.1.2", "100." + "127.1.1", "[100u8," + " 70, 5, 6]"]:
            self.rejected(value)
        for value in ["100.64.0.1", "100.63.1.2", "100.128.1.2"]:
            self.assertFalse(guard.flagged(value))

    def test_process_labels(self):
        for value in ["W" + "9-84", "W" + "9-T7", "R-" + "P1-99", "Z-" + "P0-5",
                      "Round " + "IV / oś 9", "Lane " + "4-5", "Lane " + "3", "fleet " + "cuts",
                      "compile " + "embar" + "go", "Live " + "case:", "Live " + "case", "signed: " + "codex",
                      "operator " + "decision 2020-01-02", "thr" + "one",
                      "pre-" + "G-8", "post-" + "A-7", "D" + "-5: example",
                      "Area " + "E.14", "AUD" + "-6", "E." + "6: example",
                      "pre-" + "C4", "C5" + "X owns dispatch", "C7" + "H intake",
                      "L" + "36 (c)", "audit item " + "2 / sample", "B" + "7: the CLI",
                      "Plan " + "winter-garden-v3", "~/.aicx/" + "aicx-problems.md",
                      ".vibecrafted/" + "embar" + "go.toml"]:
            self.rejected(value)
        for line in ["plan: count boxes", "Cargo.toml", "SHA-256", "Lane registry"]:
            self.assertFalse(guard.flagged(line))

    def test_protocol_exception_cannot_cover_other_lines(self):
        line = "W" + "8-T4"
        with patch.object(guard, "PROTOCOL_LINES", {"example": guard.digest(line)}):
            self.assertFalse(guard.check("example", line.encode()))
            self.rejected(line, "another")
            self.rejected(line + " extra", "example")


if __name__ == "__main__":
    unittest.main()
