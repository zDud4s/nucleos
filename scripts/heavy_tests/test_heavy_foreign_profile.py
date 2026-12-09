#!/usr/bin/env python3
"""#112: a cargo config naming another user's profile must be re-homed by the broker."""

from __future__ import annotations

import importlib.util
import tempfile
import unittest
from pathlib import Path

_SPEC = importlib.util.spec_from_file_location(
    "heavy_under_test", Path(__file__).resolve().parents[1] / "heavy.py")
heavy = importlib.util.module_from_spec(_SPEC)
_SPEC.loader.exec_module(heavy)

CFG = '''
[build]
rustc-wrapper = "C:/Users/Paulo/AppData/Local/sccache.exe"

[target.x86_64-pc-windows-gnu]
rustflags = ["-C", "link-arg=-fuse-ld=lld", "-C", "link-arg=-BC:/Users/Paulo/.rustup/x/gcc-ld"]
'''


class ForeignProfileTest(unittest.TestCase):
    def _cfg(self, text):
        d = tempfile.mkdtemp()
        p = Path(d) / "config.toml"
        p.write_text(text, encoding="utf-8")
        return p

    def test_rehomes_flags_and_drops_missing_wrapper(self):
        out = heavy.foreign_profile_env({"USERPROFILE": "C:\\Users\\Dudas"}, self._cfg(CFG))
        self.assertEqual(out["CARGO_BUILD_RUSTC_WRAPPER"], "")
        flags = out["CARGO_ENCODED_RUSTFLAGS"].split("\x1f")
        self.assertIn("link-arg=-BC:/Users/Dudas/.rustup/x/gcc-ld", flags)
        self.assertNotIn("Paulo", out["CARGO_ENCODED_RUSTFLAGS"])

    def test_rehomed_flags_drop_pe_timestamp(self):
        # The env var replaces the repo config's rustflags, so it must carry the flag that
        # keeps proc-macro DLLs byte-identical across target dirs (sccache hashes externs).
        out = heavy.foreign_profile_env({"USERPROFILE": "C:\\Users\\Dudas"}, self._cfg(CFG))
        flags = out["CARGO_ENCODED_RUSTFLAGS"].split("\x1f")
        self.assertEqual(flags[-2:], ["-C", "link-arg=-Wl,--no-insert-timestamp"])
        self.assertEqual(flags.count("link-arg=-Wl,--no-insert-timestamp"), 1)

    def test_reproducible_link_only_windows_gnu_and_once(self):
        f = ["-C", "link-arg=-fuse-ld=lld"]
        self.assertEqual(heavy.with_reproducible_link(f, "x86_64-unknown-linux-gnu"), f)
        once = heavy.with_reproducible_link(f, "x86_64-pc-windows-gnu")
        self.assertEqual(heavy.with_reproducible_link(once, "x86_64-pc-windows-gnu"), once)
        self.assertEqual(f, ["-C", "link-arg=-fuse-ld=lld"])  # input not mutated

    def test_own_profile_untouched(self):
        cfg = CFG.replace("Paulo", "Dudas")
        self.assertEqual(heavy.foreign_profile_env({"USERPROFILE": "C:\\Users\\Dudas"},
                                                   self._cfg(cfg)), {})

    def test_explicit_env_wins(self):
        env = {"USERPROFILE": "C:\\Users\\Dudas", "RUSTFLAGS": "-Cx", "RUSTC_WRAPPER": ""}
        self.assertEqual(heavy.foreign_profile_env(env, self._cfg(CFG)), {})

    def test_bad_config_fails_open(self):
        self.assertEqual(heavy.foreign_profile_env({"USERPROFILE": "C:\\Users\\Dudas"},
                                                   self._cfg("[[[")), {})


if __name__ == "__main__":
    unittest.main()
