#!/usr/bin/env python3
"""Tests for scripts/new-migration.py. Run: python scripts/test-new-migration.py"""
import importlib.util
import tempfile
import unittest
from datetime import datetime, timezone
from pathlib import Path

SPEC = importlib.util.spec_from_file_location(
    "new_migration", Path(__file__).resolve().parent / "new-migration.py"
)
new_migration = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(new_migration)

FIXED = datetime(2026, 12, 21, 10, 30, 5, tzinfo=timezone.utc)


def clock():
    return FIXED


class NewMigrationTest(unittest.TestCase):
    def setUp(self):
        self._tmp = tempfile.TemporaryDirectory()
        self.dir = Path(self._tmp.name)

    def tearDown(self):
        self._tmp.cleanup()

    def test_writes_a_timestamped_file(self):
        path = new_migration.create("add_things", self.dir, clock)
        self.assertEqual(path.name, "20261221103005_add_things.sql")
        self.assertTrue(path.is_file())
        self.assertEqual(path.read_text(encoding="utf-8"), "-- add_things\n")

    def test_refuses_names_that_are_not_snake_case(self):
        for bad in ["Add", "add-things", "add things", "_x", "x_", "a__b", "1abc", "", "a/b", "a.sql"]:
            with self.assertRaises(ValueError, msg=bad):
                new_migration.create(bad, self.dir, clock)
        self.assertEqual(list(self.dir.iterdir()), [])

    def test_same_second_clash_bumps_the_second(self):
        first = new_migration.create("a_one", self.dir, clock)
        second = new_migration.create("b_two", self.dir, clock)
        third = new_migration.create("a_one", self.dir, clock)
        self.assertEqual(first.name, "20261221103005_a_one.sql")
        self.assertEqual(second.name, "20261221103006_b_two.sql")
        self.assertEqual(third.name, "20261221103007_a_one.sql")

    def test_bump_rolls_over_the_minute(self):
        last = datetime(2026, 12, 21, 10, 30, 59, tzinfo=timezone.utc)
        new_migration.create("x", self.dir, lambda: last)
        path = new_migration.create("y", self.dir, lambda: last)
        self.assertEqual(path.name, "20261221103100_y.sql")

    def test_missing_directory_is_an_error(self):
        with self.assertRaises(FileNotFoundError):
            new_migration.create("x", self.dir / "nope", clock)

    def test_old_numbered_files_do_not_matter(self):
        (self.dir / "0428_old.sql").write_text("-- old\n")
        path = new_migration.create("fresh", self.dir, clock)
        self.assertEqual(path.name, "20261221103005_fresh.sql")


if __name__ == "__main__":
    unittest.main()
