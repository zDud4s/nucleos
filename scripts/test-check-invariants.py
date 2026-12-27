#!/usr/bin/env python3
"""Cover `scripts/check_invariants.py`: the same cases core/tests/file_size.rs and module_map.rs hold.

Hermetic: the module-map checks run on a throwaway tree, and the counting rule on strings.

Run:  python scripts/test-check-invariants.py
"""

import contextlib
import importlib.util
import io
import tempfile
import unittest
from pathlib import Path

SCRIPT = Path(__file__).resolve().parent / "check_invariants.py"
spec = importlib.util.spec_from_file_location("check_invariants", SCRIPT)
ci = importlib.util.module_from_spec(spec)
spec.loader.exec_module(ci)


class CodeLines(unittest.TestCase):
    def test_only_code_is_counted(self):
        source = (
            "//! module doc\nuse std::fs;\n\n/// item doc\npub mod child;\n#[cfg(test)]\nmod fixture;\n\n"
            "fn a() {\n    // a comment\n    /* one line */\n    /*\n       a block\n    */\n"
            "    *value = 1; // a trailing comment stays code\n}\n\n#[cfg(test)]\nfn helper() {}\n\n"
            "#[cfg(test)]\npub(crate) mod tests {\n    fn not_counted() {}\n}\n"
        )
        self.assertEqual(ci.code_lines(source), 6)

    def test_code_after_a_mid_file_test_module_is_counted(self):
        source = "fn a() {}\n\n#[cfg(test)]\nmod tests {\n    fn not_counted() {\n        let x = 1;\n    }\n}\n\nfn b() {}\n"
        self.assertEqual(ci.code_lines(source), 2)

    def test_crlf_counts_like_lf(self):
        self.assertEqual(ci.code_lines("fn a() {}\r\n\r\nfn b() {}\r\n"), 2)


class Ceilings(unittest.TestCase):
    def test_a_file_may_shrink_under_its_ceiling_but_not_grow_past_it(self):
        ceilings = {"src/big.rs": 1500}
        self.assertEqual(ci.size_problems_for({"src/big.rs": 1400}, ceilings), [])
        self.assertEqual(len(ci.size_problems_for({"src/big.rs": 1501}, ceilings)), 1)
        self.assertEqual(len(ci.size_problems_for({"src/big.rs": 900}, ceilings)), 1)

    def test_a_new_file_past_the_limit_fails_and_a_stale_line_fails(self):
        found = ci.size_problems_for({"src/new.rs": ci.LIMIT + 1}, {"src/gone.rs": 2000})
        self.assertEqual(len(found), 2, found)

    def test_between_the_soft_and_hard_limit_only_warns(self):
        counts = {"src/mid.rs": ci.WARN + 1, "src/top.rs": ci.LIMIT, "src/ok.rs": ci.WARN}
        self.assertEqual(ci.size_problems_for(counts, {}), [])
        warned = ci.size_warnings_for(counts, {})
        self.assertEqual(len(warned), 2, warned)
        self.assertEqual(ci.size_warnings_for({"src/big.rs": ci.LIMIT + 1}, {}), [])

    def test_baseline_skips_comments_and_blank_lines(self):
        self.assertEqual(ci.baseline("# c\n\nsrc/a.rs 1200\n"), {"src/a.rs": 1200})


class ModuleMap(unittest.TestCase):
    def tree(self, rows, files):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        core = Path(tmp.name) / "core"
        for name in files:
            path = core / name
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_text("fn a() {}\n")
        body = "".join(f"| `{row}` | does something |\n" for row in sorted(rows))
        (core / "MODULE_MAP.md").write_text(f"## Module map\n\n| File | R |\n|---|---|\n{body}")
        return core

    def test_a_matching_map_is_clean(self):
        core = self.tree(
            ["main.rs", "verify/batch.rs", "crates/nucleos-base/src/lib.rs"],
            ["src/main.rs", "src/verify/batch.rs", "crates/nucleos-base/src/lib.rs"],
        )
        self.assertEqual(ci.module_map_problems(core), [])

    def test_a_file_without_a_row_and_a_row_without_a_file_both_fail(self):
        core = self.tree(["main.rs", "gone.rs"], ["src/main.rs", "src/new.rs"])
        found = ci.module_map_problems(core)
        self.assertEqual(len(found), 2, found)
        self.assertTrue(any("new.rs" in line and "no row" in line for line in found))
        self.assertTrue(any("gone.rs" in line for line in found))

    def test_a_row_outside_the_map_section_does_not_count(self):
        core = self.tree(["main.rs"], ["src/main.rs", "src/other.rs"])
        with open(core / "MODULE_MAP.md", "a") as f:
            f.write("\n## Elsewhere\n\n| `other.rs` | not the map |\n")
        self.assertEqual(len(ci.module_map_problems(core)), 1)


class ModuleMapShape(unittest.TestCase):
    def text(self, body):
        return f"intro\n\n## Module map\n\n| File | R |\n|---|---|\n{body}\n## Elsewhere\n\n| `z.rs` | x |\n"

    def test_sorted_single_line_unique_rows_are_clean(self):
        self.assertEqual(ci.map_shape_problems(self.text("| `a.rs` | x |\n| `b.rs` | y |\n")), [])

    def test_unsorted_duplicate_and_broken_rows_are_flagged_with_the_fix(self):
        found = ci.map_shape_problems(self.text("| `b.rs` | x |\n| `a.rs` | y |\n| `a.rs` | z |\ncontinued |\n"))
        self.assertEqual(len(found), 3, found)
        self.assertTrue(all("fix_module_map.py" in line for line in found))

    def test_a_300_char_cell_passes_and_301_fails_naming_key_and_length(self):
        cap = ci.MODULE_MAP_CELL_MAX_CHARS
        self.assertEqual(cap, 300)
        self.assertEqual(ci.map_shape_problems(self.text(f"| `a.rs` | {'x' * 300} |\n")), [])
        found = ci.map_shape_problems(self.text(f"| `a.rs` | {'x' * 301} |\n"))
        self.assertEqual(len(found), 1, found)
        self.assertIn("`a.rs`", found[0])
        self.assertIn("301", found[0])
        self.assertIn("cut the row to one sentence of responsibility", found[0])
        # Characters, not bytes.
        self.assertEqual(ci.map_shape_problems(self.text(f"| `a.rs` | {'é' * 300} |\n")), [])

    def test_normalize_joins_dedupes_sorts_and_leaves_the_rest(self):
        text = self.text("| `b.rs` | x |\n| `a.rs` | y |\n\n| `a.rs` | longer\nrow |\n")
        fixed = ci.normalize_map(text)
        self.assertEqual(fixed, self.text("| `a.rs` | longer row |\n| `b.rs` | x |\n"))
        self.assertEqual(ci.map_shape_problems(fixed), [])
        self.assertEqual(ci.normalize_map(fixed), fixed)


class EnsureDir(unittest.TestCase):
    PROD = "fn a() {\n    std::fs::create_dir_all(p).unwrap();\n}\n"
    TEST_ONLY = (
        "fn a() {}\n\n#[cfg(test)]\nmod tests {\n    fn t() {\n"
        "        std::fs::create_dir_all(p).unwrap();\n    }\n}\n"
    )

    def repo(self, rel, body, allowlist):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        root = Path(tmp.name)
        (root / rel).parent.mkdir(parents=True, exist_ok=True)
        (root / rel).write_text(body)
        (root / "scripts").mkdir()
        (root / ci.ENSURE_DIR_ALLOWLIST).write_text(allowlist)
        return root

    def test_stray_create_dir_all_fails_and_repo_passes(self):
        root = self.repo("core/src/foo.rs", self.PROD, "# none\n")
        found = ci.ensure_dir_problems(root)
        self.assertEqual(len(found), 1, found)
        self.assertIn("core/src/foo.rs", found[0])
        self.assertIn("ensure_dir", found[0])
        # Raising the allowlist count clears it.
        (root / ci.ENSURE_DIR_ALLOWLIST).write_text("1 core/src/foo.rs\n")
        self.assertEqual(ci.ensure_dir_problems(root), [])
        # Test modules do not count, and the helper file is exempt.
        self.assertEqual(ci.ensure_dir_problems(self.repo("core/src/foo.rs", self.TEST_ONLY, "")), [])
        self.assertEqual(ci.ensure_dir_problems(self.repo(ci.HELPER_FILE, self.PROD, "")), [])

    def test_ceiling_drops_are_not_errors(self):
        self.assertEqual(ci.ensure_dir_problems_for({"core/src/a.rs": 1}, {"core/src/a.rs": 3}), [])
        self.assertEqual(len(ci.ensure_dir_problems_for({"core/src/a.rs": 4}, {"core/src/a.rs": 3})), 1)


FIX =Path(__file__).resolve().parent / "fix_module_map.py"
fspec = importlib.util.spec_from_file_location("fix_module_map", FIX)
fm = importlib.util.module_from_spec(fspec)
fspec.loader.exec_module(fm)


def fixture_core(rows, files, sources=None):
    """A throwaway `core/` holding `files` (path from core/ -> a one-line fn, or `sources[path]`)
    and a MODULE_MAP.md whose map section has `rows` (in the given order)."""
    tmp = tempfile.TemporaryDirectory()
    core = Path(tmp.name) / "core"
    for name in files:
        path = core / name
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text((sources or {}).get(name, "fn a() {}\n"))
    body = "".join(f"| `{row}` | does {row} |\n" for row in rows)
    (core / "MODULE_MAP.md").write_text(f"# Map\n\n## Module map\n\n| File | R |\n|---|---|\n{body}\n## Other\n\ntext\n")
    return tmp, core


class ModuleMapParity(unittest.TestCase):
    """The cases `the_module_map_matches_the_files_on_disk` fails on, on fixtures, and their repair."""

    def core(self, rows, files):
        tmp, core = fixture_core(rows, files)
        self.addCleanup(tmp.cleanup)
        return core

    def test_nested_and_crate_files_need_rows_like_the_rust_scan(self):
        core = self.core(["main.rs"], ["src/main.rs", "src/verify/deep/batch.rs", "crates/nucleos-base/src/lib.rs"])
        found = ci.module_map_problems(core)
        self.assertEqual(len(found), 2, found)
        self.assertTrue(any("verify/deep/batch.rs" in p and "no row" in p for p in found))
        self.assertTrue(any("crates/nucleos-base/src/lib.rs" in p and "no row" in p for p in found))

    def test_a_non_rust_file_and_a_crate_without_src_need_no_row(self):
        core = self.core(["main.rs"], ["src/main.rs", "src/notes.md", "crates/empty/Cargo.toml"])
        self.assertEqual(ci.module_map_problems(core), [])

    def test_a_misplaced_row_is_reported_on_both_sides(self):
        core = self.core(["old/place.rs"], ["src/new/place.rs"])
        found = ci.module_map_problems(core)
        self.assertEqual(len(found), 2, found)
        self.assertTrue(any("new/place.rs" in p and "no row" in p for p in found))
        self.assertTrue(any("old/place.rs" in p and "no such file" in p for p in found))

    def test_fix_adds_missing_rows_and_the_map_is_clean_after(self):
        core = self.core(["main.rs"], ["src/main.rs", "src/zz.rs", "src/aa/b.rs", "crates/x/src/lib.rs"])
        self.assertEqual(len(ci.module_map_problems(core)), 3)
        self.assertEqual(fm.main(core.parent), 0)
        self.assertEqual(ci.module_map_problems(core), [])
        text = (core / "MODULE_MAP.md").read_text()
        self.assertIn(f"| `zz.rs` | {fm.PLACEHOLDER} |", text)
        self.assertTrue(text.endswith("\n## Other\n\ntext\n"))

    def test_fix_moves_a_misplaced_row_with_its_description(self):
        core = self.core(["main.rs", "old/place.rs"], ["src/main.rs", "src/new/place.rs"])
        fm.main(core.parent)
        self.assertEqual(ci.module_map_problems(core), [])
        self.assertIn("| `new/place.rs` | does old/place.rs |", (core / "MODULE_MAP.md").read_text())

    def test_an_ambiguous_move_gets_a_placeholder_and_keeps_the_stale_row_reported(self):
        core = self.core(["a/mod.rs", "b/mod.rs"], ["src/c/mod.rs"])
        fm.main(core.parent)
        found = ci.module_map_problems(core)
        self.assertEqual(len(found), 2, found)
        self.assertTrue(all("no such file" in p for p in found))
        self.assertIn(f"| `c/mod.rs` | {fm.PLACEHOLDER} |", (core / "MODULE_MAP.md").read_text())

    def test_fix_on_a_clean_map_changes_nothing(self):
        core = self.core(["main.rs"], ["src/main.rs"])
        before = (core / "MODULE_MAP.md").read_text()
        fm.main(core.parent)
        self.assertEqual((core / "MODULE_MAP.md").read_text(), before)


class FileSizeParity(unittest.TestCase):
    """`no_core_file_holds_more_code_than_its_ceiling` on a fixture tree (the scan needs > 100 files)."""

    def core(self, sources, baseline_text):
        files = [f"src/f{i}.rs" for i in range(101)] + list(sources)
        tmp, core = fixture_core([], files, sources)
        self.addCleanup(tmp.cleanup)
        (core / "file-size-baseline.txt").write_text(baseline_text)
        return core

    def body(self, lines):
        return "".join(f"fn f{i}() {{}}\n" for i in range(lines))

    def quietly(self, core):
        with contextlib.redirect_stderr(io.StringIO()):
            return ci.file_size_problems(core)

    def test_a_file_past_the_limit_without_a_ceiling_fails(self):
        core = self.core({"src/big.rs": self.body(ci.LIMIT + 1)}, "")
        found = self.quietly(core)
        self.assertEqual(len(found), 1, found)
        self.assertIn("core/src/big.rs", found[0])

    def test_a_file_past_its_ceiling_fails_and_one_under_it_passes(self):
        core = self.core(
            {"src/over.rs": self.body(1201), "crates/c/src/under.rs": self.body(1150)},
            "src/over.rs 1200\ncrates/c/src/under.rs 1200\n",
        )
        found = self.quietly(core)
        self.assertEqual(len(found), 1, found)
        self.assertIn("src/over.rs", found[0])

    def test_test_modules_and_comments_do_not_count_toward_the_limit(self):
        source = self.body(ci.LIMIT) + "// note\n#[cfg(test)]\nmod tests {\n" + self.body(50) + "}\n"
        self.assertEqual(self.quietly(self.core({"src/edge.rs": source}, "")), [])

    def test_a_generated_route_index_is_skipped_only_with_its_header(self):
        header = ci.GENERATED_HEADER + " --write`\n"
        clean = self.core({ci.GENERATED_FILE: header + self.body(ci.LIMIT + 5)}, "")
        self.assertEqual(self.quietly(clean), [])
        forged = self.core({ci.GENERATED_FILE: self.body(ci.LIMIT + 5)}, "")
        self.assertEqual(len(self.quietly(forged)), 1)


class TxIo(unittest.TestCase):
    def hits(self, body):
        return ci.tx_io_hits("async fn f(pool: &SqlitePool) {\n" + body + "}\n")

    def test_io_between_begin_and_commit_is_flagged(self):
        body = (
            "    let mut tx = storage::begin_write(pool).await?;\n"
            "    let reply = client.post(url).send().await?;\n"
            "    tx.commit().await?;\n"
        )
        self.assertEqual(self.hits(body), [3])

    def test_each_kind_of_call_is_flagged(self):
        for call in (
            "reqwest::get(url).await?;",
            "tokio::process::Command::new(\"git\").output().await?;",
            "tokio::fs::read(path).await?;",
            "tokio::time::sleep(pause).await;",
            "provider.complete(prompt).await?;",
            "let text = std::fs::read_to_string(path)?;",
            "let out = Command::new(\"git\").output()?;",
        ):
            body = f"    let mut tx = pool.begin().await?;\n    {call}\n    tx.commit().await?;\n"
            self.assertEqual(self.hits(body), [3], call)

    def test_a_statement_split_over_lines_is_flagged(self):
        body = (
            "    let mut tx = begin_write(pool).await?;\n"
            "    let reply = client\n        .get(url)\n        .send()\n        .await?;\n"
            "    tx.commit().await?;\n"
        )
        self.assertEqual(self.hits(body), [3])

    def test_io_before_begin_or_after_commit_is_fine(self):
        body = (
            "    let reply = client.post(url).send().await?;\n"
            "    let mut tx = storage::begin_write(pool).await?;\n"
            "    sqlx::query(\"INSERT INTO t VALUES (?)\").bind(reply).execute(&mut *tx).await?;\n"
            "    tx.commit().await?;\n"
            "    tokio::time::sleep(pause).await;\n"
        )
        self.assertEqual(self.hits(body), [])

    def test_database_awaits_and_comments_are_fine(self):
        body = (
            "    let mut tx = storage::begin_write(pool).await?;\n"
            "    // client.post(url).send().await would hold the lock\n"
            "    sqlx::query(\"UPDATE t SET a = 1\").execute(&mut *tx).await?;\n"
            "    tx.commit().await?;\n"
        )
        self.assertEqual(self.hits(body), [])

    def test_a_new_fn_ends_the_region(self):
        text = (
            "fn a() { let tx = begin_write(p).await?; }\n"
            "async fn b() { tokio::time::sleep(pause).await; }\n"
        )
        self.assertEqual(ci.tx_io_hits(text), [])

    def test_counts_over_the_allowlist_are_refused(self):
        self.assertEqual(ci.tx_io_problems_for({"a.rs": 1}, {"a.rs": 1}), [])
        self.assertEqual(len(ci.tx_io_problems_for({"a.rs": 2}, {"a.rs": 1})), 1)
        self.assertEqual(len(ci.tx_io_problems_for({"b.rs": 1}, {"a.rs": 1})), 1)

    def test_a_missing_allowlist_is_a_problem(self):
        with tempfile.TemporaryDirectory() as root:
            self.assertEqual(len(ci.tx_io_problems(root)), 1)


class ConflictBlocks(unittest.TestCase):
    def test_a_whole_block_is_found(self):
        self.assertTrue(ci.has_conflict_block("a\n<<<<<<< HEAD\nx\n=======\ny\n>>>>>>> topic\nb\n"))

    def test_a_lone_marker_or_underline_is_not(self):
        self.assertFalse(ci.has_conflict_block("Title\n=======\n"))
        self.assertFalse(ci.has_conflict_block("x\n>>>>>>> theirs\n"))
        self.assertFalse(ci.has_conflict_block("    <<<<<<< ours\n=======\n>>>>>>> t\n"))

    def test_a_clean_tree_outside_git_fails_open(self):
        with tempfile.TemporaryDirectory() as root:
            self.assertEqual(ci.conflict_marker_problems(root), [])


class MigrationChecksums(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.root = Path(directory.name)
        (self.root / "core" / "migrations").mkdir(parents=True)
        (self.root / "scripts").mkdir()
        self.manifest = self.root / ci.MIGRATION_CHECKSUMS
        self.write("0001_init.sql", b"CREATE TABLE a (id INTEGER);\n")

    def write(self, name, content):
        (self.root / "core" / "migrations" / name).write_bytes(content)

    def the_problem(self):
        problems = ci.migration_checksum_problems(self.root)
        self.assertEqual(len(problems), 1, problems)
        return problems[0]

    def test_recorded_migrations_pass(self):
        self.assertEqual(ci.record_migrations(self.root), ["0001_init.sql"])
        self.assertEqual(ci.migration_checksum_problems(self.root), [])

    def test_an_unlisted_migration_names_the_record_command(self):
        self.assertIn(ci.RECORD_COMMAND, self.the_problem())

    def test_a_changed_byte_fails(self):
        ci.record_migrations(self.root)
        self.write("0001_init.sql", b"CREATE TABLE a (id INTEGER);\r\n")
        self.assertIn("content differs", self.the_problem())

    def test_a_missing_file_fails(self):
        ci.record_migrations(self.root)
        (self.root / "core" / "migrations" / "0001_init.sql").unlink()
        self.assertIn("missing", self.the_problem())

    def test_recording_adds_new_files_and_never_rewrites_a_line(self):
        ci.record_migrations(self.root)
        before = self.manifest.read_bytes()
        self.write("0001_init.sql", b"edited\n")
        self.write("0002_more.sql", b"CREATE TABLE b (id INTEGER);\n")
        out = io.StringIO()
        with contextlib.redirect_stdout(out):
            code = ci.cli([ci.RECORD_FLAG], self.root)
        self.assertEqual((code, out.getvalue()), (0, "recorded 0002_more.sql\n"))
        self.assertTrue(self.manifest.read_bytes().startswith(before))
        self.assertIn("content differs", self.the_problem())

    def test_two_lines_that_disagree_fail(self):
        ci.record_migrations(self.root)
        with self.manifest.open("ab") as manifest:
            manifest.write(b"0" * 64 + b"  0001_init.sql\n")
        self.assertIn("content differs", self.the_problem())


class RealRepo(unittest.TestCase):
    def test_this_checkout_passes(self):
        out = io.StringIO()
        with contextlib.redirect_stdout(out):
            code = ci.main()
        self.assertEqual((code, out.getvalue()), (0, ""))


if __name__ == "__main__":
    unittest.main()
