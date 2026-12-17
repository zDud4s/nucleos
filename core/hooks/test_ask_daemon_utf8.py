#!/usr/bin/env python3
"""Ticket 1028: the payload is UTF-8 whatever the locale code page of stdin and stdout is.

Run: `python core/hooks/test_ask_daemon_utf8.py`.
"""
import importlib.util
import io
import json
import os
import unittest
from unittest import mock

HOOK = os.path.join(os.path.dirname(os.path.abspath(__file__)), "ask_daemon.py")
spec = importlib.util.spec_from_file_location("ask_daemon", HOOK)
hook = importlib.util.module_from_spec(spec)
spec.loader.exec_module(hook)

# U+00C1, U+00CD, U+00CF, U+00D0, U+00DD: the second UTF-8 byte of each is undefined in cp1252.
ACCENTED = (
    "\N{LATIN CAPITAL LETTER A WITH ACUTE}"
    "\N{LATIN CAPITAL LETTER I WITH ACUTE}"
    "\N{LATIN CAPITAL LETTER I WITH DIAERESIS}"
    "\N{LATIN CAPITAL LETTER ETH}"
    "\N{LATIN CAPITAL LETTER Y WITH ACUTE}"
)


def cp1252_stream(data=b""):
    return io.TextIOWrapper(io.BytesIO(data), encoding="cp1252", errors="surrogateescape")


class Utf8Streams(unittest.TestCase):
    def test_stdin_payload_with_accented_capitals_comes_back_intact(self):
        sent = {"tool_name": "Write", "tool_input": {"content": ACCENTED}}
        data = json.dumps(sent, ensure_ascii=False).encode("utf-8")
        with mock.patch("sys.stdin", cp1252_stream(data)):
            payload, reason = hook.read_stdin_once()
        self.assertIsNone(reason)
        self.assertEqual(payload, sent)

    def test_stdin_that_is_not_utf8_fails_closed(self):
        not_utf8 = json.dumps({"a": ACCENTED}, ensure_ascii=False).encode("cp1252", "replace")
        with mock.patch("sys.stdin", cp1252_stream(not_utf8)):
            payload, reason = hook.read_stdin_once()
        self.assertIsNone(payload)
        self.assertTrue(reason.startswith("failed to parse hook payload from stdin ("), reason)

    def test_bundle_output_is_written_as_utf8(self):
        stream = cp1252_stream()
        hook.write_utf8(stream, ACCENTED)
        self.assertEqual(stream.buffer.getvalue(), ACCENTED.encode("utf-8"))


if __name__ == "__main__":
    unittest.main()
