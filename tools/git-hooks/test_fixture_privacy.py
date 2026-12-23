"""Offline regression controls for the Git blob check."""

import contextlib
import io
import unittest
from unittest.mock import patch

import check_fixture_privacy as guard


class FixturePrivacy(unittest.TestCase):
    def test_paths_and_diagnostics(self):
        for prefix in ["/Users/", "/home/", "C:\\Users\\", "file:///Users%2F"]:
            with self.subTest(prefix=prefix):
                data = ("first\n" + prefix + "guest/repo\n").encode()
                capture = io.StringIO()
                with contextlib.redirect_stdout(capture):
                    self.assertTrue(guard.check("sample.txt", data))
                self.assertEqual(capture.getvalue(), "sample.txt:2\n")
        self.assertFalse(guard.flagged("/Users/user/garden"))

    def test_author_exception_applies_to_one_line_in_one_file(self):
        line = "Author: Orchard"
        with patch.object(guard, "RESTRICTED", {guard.digest("orchard")}), \
             patch.object(guard, "AUTHOR_LINES", {"authors": {guard.digest(line)}}), \
             contextlib.redirect_stdout(io.StringIO()):
            self.assertFalse(guard.check("authors", line.encode()))
            self.assertTrue(guard.check("notes", line.encode()))
            self.assertTrue(guard.check("authors", (line + " extra").encode()))
            self.assertTrue(guard.flagged("demo/ORCHARD-tools"))

    def test_record_id(self):
        record = "01234567-" + "abcd-7123-8abc-" + "0123456789ab"
        self.assertTrue(guard.flagged(record))
        self.assertFalse(guard.flagged(record.replace("abcd-", "0000-")))


if __name__ == "__main__":
    unittest.main()
