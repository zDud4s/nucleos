#!/usr/bin/env python3
"""sanitize_cargo_env (scripts/heavy.py): a stale `-B <dir>` link arg or a missing sccache
wrapper (another user profile's toolchain path) is neutralised for a cargo child; fail-open."""

from __future__ import annotations

import importlib.util
import tempfile
import unittest
from pathlib import Path

_spec = importlib.util.spec_from_file_location(
    "heavy_mod", Path(__file__).resolve().parent.parent / "heavy.py")
heavy = importlib.util.module_from_spec(_spec)
_spec.loader.exec_module(heavy)

STALE = "C:/Users/Nobody/.rustup/toolchains/x/lib/rustlib/x/bin/gcc-ld"


class StaleEnvTests(unittest.TestCase):
    def test_strip_stale_b_variants(self) -> None:
        flags = ["-Clink-arg=-fuse-ld=lld", "-Clink-arg=-B", STALE, "-B", STALE,
                 f"-B{STALE}", "-C", f"link-arg=-B{STALE}", "-Ctarget-cpu=native"]
        out, changed = heavy._strip_stale_b(flags)
        self.assertTrue(changed)
        self.assertEqual(out, ["-Clink-arg=-fuse-ld=lld", "-Ctarget-cpu=native"])

    def test_existing_dir_is_kept(self) -> None:
        with tempfile.TemporaryDirectory() as d:
            flags = ["-B", d, "-Cfoo"]
            out, changed = heavy._strip_stale_b(flags)
            self.assertFalse(changed)
            self.assertEqual(out, flags)

    def test_env_rustflags_and_wrapper(self) -> None:
        env = {"RUSTFLAGS": f"-Cfoo -B {STALE}", "RUSTC_WRAPPER": "C:/Users/Nobody/sccache.exe"}
        heavy.sanitize_cargo_env(env)
        self.assertEqual(env["RUSTFLAGS"], "-Cfoo")
        self.assertEqual(env["RUSTC_WRAPPER"], "")

    def test_config_toml_gets_a_target_override(self) -> None:
        with tempfile.TemporaryDirectory() as home:
            (Path(home) / "config.toml").write_text(
                '[target.x86_64-pc-windows-gnu]\n'
                f'rustflags = ["-Clink-arg=-fuse-ld=lld", "-Clink-arg=-B", "{STALE}"]\n',
                encoding="utf-8")
            env: dict = {}
            heavy.sanitize_cargo_env(env, home)
            self.assertEqual(env["CARGO_TARGET_X86_64_PC_WINDOWS_GNU_RUSTFLAGS"],
                             "-Clink-arg=-fuse-ld=lld")

    def test_fail_open(self) -> None:
        env = {"CARGO_HOME": "Z:/does/not/exist"}
        self.assertEqual(heavy.sanitize_cargo_env(dict(env)), env)


if __name__ == "__main__":
    unittest.main()
