#!/usr/bin/env python3
"""Reference verifier for the docs site: a backticked path or identifier must exist in the repo.

Scope: the markdown under `docs/use` and `docs/develop` and `docs/index.md`. `--with-sources` adds
every source listed in `site/src/manifest.mjs` (parsed, not copied): those files are upstream docs full
of runtime paths, URL routes and local-only spec names, so they are an audit, not part of the gate.
A backticked span is checked when it
has no space, does not start with `-` and holds no `=` or `:`:

  * a path (has a `/`, or ends in a known extension) must be a tracked file or directory, taken from
    the repo root or from the page's own folder;
  * an identifier (`snake_case`, `CamelCase`, `UPPER_CASE`, 3+ chars) must appear as a whole word in a
    Rust, Go or TypeScript source under `core/`, `sidecars/`, `shell/src` or `shell/src-tauri/src`;
  * a reference into `docs/plans|specs|spikes|notes`, or to `state_dir`, is always a problem: those are
    local working material that a clean clone does not have.

Run from the repo root:  python scripts/docs_refs.py [--with-sources]
Exit 0 = OK (it prints how many references it checked). Exit 1 = one line per dead reference.
"""

import re
import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
DOC_DIRS = ("docs/use", "docs/develop")
INDEX_PAGE = "docs/index.md"
MANIFEST = "site/src/manifest.mjs"
PATH_EXTENSIONS = (".md", ".rs", ".go", ".ts", ".tsx", ".py", ".json", ".yaml", ".toml")
SOURCE_EXTENSIONS = {".rs", ".go", ".ts", ".tsx"}
SOURCE_DIRS = ("core", "sidecars", "shell/src", "shell/src-tauri/src")
SKIP_DIRS = {"node_modules", "target", ".git", "dist", "dist-remote"}
LOCAL_ONLY = re.compile(r"^(\./)?docs/(plans|specs|spikes|notes)(/|$)")
IDENT = re.compile(r"^[A-Za-z_][A-Za-z0-9_]*$")
WORD = re.compile(r"[A-Za-z_][A-Za-z0-9_]*")
NOT_A_PATH = set("*<>{}$~\\|,[]()!?@#%^&+;'\"")


def references(md_text):
    """Backticked spans outside fenced code blocks."""
    spans = []
    fenced = False
    for line in md_text.split("\n"):
        if line.lstrip().startswith("```"):
            fenced = not fenced
            continue
        if not fenced:
            spans.extend(re.findall(r"`([^`\n]+)`", line))
    return spans


def is_checkable(span):
    return not (" " in span or span.startswith("-") or "=" in span or ":" in span)


def classify(span):
    """`path`, `ident` or None."""
    if "/" in span or span.endswith(PATH_EXTENSIONS):
        return "path"
    if IDENT.match(span) and len(span) >= 3 and ("_" in span or any(c.isupper() for c in span)):
        return "ident"
    return None


def manifest_sources(root):
    text = (Path(root) / MANIFEST).read_text(encoding="utf-8")
    return re.findall(r'source:\s*"([^"]+)"', text)


def walk(directory, root, found):
    for entry in directory.iterdir():
        if entry.is_dir():
            if entry.name not in SKIP_DIRS:
                walk(entry, root, found)
        else:
            found.add(entry.relative_to(root).as_posix())


def tracked_files(root):
    """Tracked files of a git checkout; every file on disk when `root` is not one."""
    if (root / ".git").exists():
        done = subprocess.run(
            ["git", "-C", str(root), "ls-files"], capture_output=True, text=True, encoding="utf-8"
        )
        if done.returncode == 0:
            return {line for line in done.stdout.split("\n") if line}
    found = set()
    walk(root, root, found)
    return found


class Index:
    """Lazy facts about the repo: tracked paths and the identifiers its sources use."""

    def __init__(self, root):
        self.root = root
        self.files = tracked_files(root)
        self.dirs = {parent for f in self.files for parent in Path(f).parents if str(parent) != "."}
        self.dirs = {d.as_posix() for d in self.dirs}
        self.basenames = {f.rsplit("/", 1)[-1] for f in self.files}
        self.words = None

    def has_path(self, path):
        path = path.rstrip("/")
        return path in self.files or path in self.dirs

    def has_word(self, word):
        if self.words is None:
            self.words = set()
            for name in SOURCE_DIRS:
                directory = self.root / name
                if directory.is_dir():
                    self.collect(directory)
        return word in self.words

    def collect(self, directory):
        for entry in directory.iterdir():
            if entry.is_dir():
                if entry.name not in SKIP_DIRS:
                    self.collect(entry)
            elif entry.suffix in SOURCE_EXTENSIONS:
                self.words.update(WORD.findall(entry.read_text(encoding="utf-8", errors="replace")))


def path_exists(index, page, span):
    if any(c in NOT_A_PATH for c in span):
        return True  # a glob, a placeholder or a shell fragment is not a repo path
    span = span[2:] if span.startswith("./") else span
    here = Path(page).parent.as_posix()
    bases = ["", f"{here}/", f"{here}/src/"] if here != "." else [""]
    if any(index.has_path(base + span) for base in bases):
        return True
    return "/" not in span and span in index.basenames


def pages_of(root, doc_dirs, extra):
    pages = []
    for name in doc_dirs:
        directory = root / name
        if directory.is_dir():
            pages.extend(p.relative_to(root).as_posix() for p in sorted(directory.rglob("*.md")))
    pages.extend(p for p in extra if (root / p).is_file())
    return sorted(set(pages))


def problems(root, doc_dirs=DOC_DIRS, extra=None):
    """Dead references, one line each. Prints how many references it checked."""
    root = Path(root)
    if extra is None:
        extra = [INDEX_PAGE]
    index = Index(root)
    found = []
    checked = 0
    pages = pages_of(root, doc_dirs, extra)
    for page in pages:
        text = (root / page).read_text(encoding="utf-8", errors="replace")
        for span in references(text):
            span = span[:-2] if span.endswith("()") else span
            if "state_dir" in span or LOCAL_ONLY.match(span):
                checked += 1
                found.append(
                    f"{page}: `{span}` points at local working material a clean clone does not have: "
                    "drop the reference or describe it in words"
                )
                continue
            if not is_checkable(span) or any(c in NOT_A_PATH for c in span):
                continue
            kind = classify(span)
            if kind == "path":
                checked += 1
                if not path_exists(index, page, span):
                    found.append(f"{page}: `{span}` is not a file or folder in the repo: fix or remove it")
            elif kind == "ident":
                checked += 1
                if not index.has_word(span):
                    found.append(
                        f"{page}: `{span}` is not found in any source under core/, sidecars/ or "
                        "shell/src: fix or remove it"
                    )
    print(f"docs_refs: checked {checked} references in {len(pages)} pages")
    return found


def main(root=ROOT, argv=None):
    argv = sys.argv[1:] if argv is None else argv
    extra = [INDEX_PAGE, *manifest_sources(root)] if "--with-sources" in argv else None
    found = problems(root, extra=extra)
    for problem in found:
        print(problem)
    return 1 if found else 0


if __name__ == "__main__":
    sys.exit(main())
