#!/usr/bin/env python3
"""Unit tests for secondary_server.parse_range / safe_key.

Run: python3 -m unittest discover -s secondary
"""
import importlib.util
import pathlib
import unittest

spec = importlib.util.spec_from_file_location(
    "secondary_server", pathlib.Path(__file__).with_name("secondary_server.py"))
mod = importlib.util.module_from_spec(spec)
spec.loader.exec_module(mod)


class TestParseRange(unittest.TestCase):
    def test_suffix_returns_last_bytes(self):
        self.assertEqual(mod.parse_range("bytes=-500", 1000), (500, 999))
        self.assertEqual(mod.parse_range("bytes=-999999", 100), (0, 99))
        self.assertEqual(mod.parse_range("bytes=-0", 100), None)
        self.assertEqual(mod.parse_range("bytes=-5-10", 100), None)

    def test_bounded(self):
        self.assertEqual(mod.parse_range("bytes=0-10", 100), (0, 10))
        self.assertEqual(mod.parse_range("bytes=90-", 100), (90, 99))
        self.assertEqual(mod.parse_range("bytes=0-9999", 100), (0, 99))
        self.assertEqual(mod.parse_range("bytes=100-50", 200), None)  # inverted
        self.assertEqual(mod.parse_range("bytes=100-", 100), None)    # start == size
        self.assertEqual(mod.parse_range("bytes=0-10", 0), None)      # empty file
        self.assertEqual(mod.parse_range("bytes=0-5, 10-15", 100), None)  # multi
        self.assertEqual(mod.parse_range("bytes=abc-def", 100), None)
        self.assertEqual(mod.parse_range("items=0-10", 100), None)


class TestSafeKey(unittest.TestCase):
    def test_rejects(self):
        for bad in (".put-foo", "..", ".", "a/b", "a\\b", "", "caf\u00e9.mp3", ".hidden"):
            self.assertIsNone(mod.safe_key(bad), bad)

    def test_accepts(self):
        self.assertEqual(mod.safe_key("img-123_thumb.jpg"), "img-123_thumb.jpg")
        self.assertEqual(mod.safe_key("a.mp3"), "a.mp3")


if __name__ == "__main__":
    unittest.main()
