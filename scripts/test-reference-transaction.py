#!/usr/bin/env python3
"""Cover the reference-transaction hook `scripts/install-hooks.sh` writes: master is closed.

Nothing but the queue moves `refs/heads/<integration branch>`. The hook refuses every other writer
of that one ref -- a plain commit, `reset --hard`, `update-ref`, `branch -f`, a fast-forward merge
-- and `--no-verify` does not skip it. The queue's own git processes carry NUCLEOS_QUEUE_EXEC and
pass silently; a person who sets NUCLEOS_ALLOW_DIRECT_GIT=1 passes too, but leaves a `bypass` line
in `<git-common-dir>/nucleos-direct-writes.log` for the daemon to read. Every other ref, a detached
HEAD and a fetch are untouched, and a repository with no `nucleos.integrationBranch` is not guarded.

The installer is covered too: it writes the hook and derives the target into the repository config.

Temp repositories only -- no real repository's config or hooks are touched.

Run:  python scripts/test-reference-transaction.py
"""

import os
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
INSTALLER = ROOT / "scripts" / "install-hooks.sh"
LOG_NAME = "nucleos-direct-writes.log"


def hook_text():
    """The reference-transaction body exactly as scripts/install-hooks.sh writes it: `.githooks/`
    is gitignored, so the installer is the only committed copy, and the one worth testing."""
    lines = INSTALLER.read_text(encoding="utf-8").splitlines(keepends=True)
    start = lines.index("cat > \"$target/reference-transaction\" <<'HOOK_EOF'\n") + 1
    end = lines.index("HOOK_EOF\n", start)
    return "".join(lines[start:end])


MIN_FREE_BYTES = 64 * 1024 * 1024
_FALLBACK_BASE = None


def _usable(base):
    """True when `base` exists, is writable and has room for the temp repositories."""
    try:
        base = Path(base)
        base.mkdir(parents=True, exist_ok=True)
        if shutil.disk_usage(base).free < MIN_FREE_BYTES:
            return False
        probe = tempfile.mkdtemp(dir=base)
        os.rmdir(probe)
        return True
    except OSError:
        return False


def choose_temp_base():
    """Keep the default temp dir when it works; otherwise fall back to a scratch dir in the
    worktree (target/ is gitignored) or the home directory. Point `tempfile` at it so every
    TemporaryDirectory below lands there and is removed on exit."""
    global _FALLBACK_BASE
    if _usable(tempfile.gettempdir()):
        return
    for candidate in (ROOT / "target" / "reftx-tmp", Path.home() / ".nucleos-reftx-tmp"):
        if _usable(candidate):
            _FALLBACK_BASE = candidate
            tempfile.tempdir = str(candidate)
            return


failures = []

# Variables that would change what the hook or git sees; the tests set them explicitly.
SCRUBBED = (
    "NUCLEOS_QUEUE_EXEC",
    "NUCLEOS_ALLOW_DIRECT_GIT",
    "NUCLEOS_INTEGRATION_BRANCH",
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_COMMON_DIR",
    "GIT_INDEX_FILE",
)


def env_with(**extra):
    env = {k: v for k, v in os.environ.items() if k not in SCRUBBED}
    env.update(extra)
    return env


def git(cwd, *args, env=None):
    return subprocess.run(
        ["git", *args], cwd=cwd, env=env if env is not None else env_with(), capture_output=True, text=True
    )


def rev(repo, ref):
    return git(repo, "rev-parse", "--verify", "--quiet", ref).stdout.strip()


def check(name, condition, detail=""):
    if not condition:
        failures.append(f"{name}: {detail}")


def commit_file(repo, name, env=None, *extra):
    (repo / name).write_text(name + "\n")
    git(repo, "add", name, env=env)
    return git(repo, "commit", "-q", *extra, "-m", name, env=env)


def make_repo(temp, target="master", release=None):
    """A repo on master with one commit and a branch `other` one commit ahead, then the hook armed
    (when `target` is set; `release` also sets `nucleos.releaseBranch`). The setup commits happen
    before the hook exists."""
    repo = temp / "repo"
    repo.mkdir()
    git(repo, "init", "-q", "-b", "master")
    git(repo, "config", "user.email", "t@example.com")
    git(repo, "config", "user.name", "t")
    commit_file(repo, "a.txt")
    git(repo, "checkout", "-q", "-b", "other")
    commit_file(repo, "b.txt")
    git(repo, "checkout", "-q", "master")
    hooks = temp / "hooks"
    hooks.mkdir()
    hook = hooks / "reference-transaction"
    hook.write_text(hook_text(), newline="\n")
    hook.chmod(0o755)
    git(repo, "config", "core.hooksPath", hooks.as_posix())
    if target:
        git(repo, "config", "nucleos.integrationBranch", target)
    if release:
        git(repo, "config", "nucleos.releaseBranch", release)
    return repo


def log_lines(repo):
    log = repo / ".git" / LOG_NAME
    return log.read_text().splitlines() if log.exists() else []


def test_direct_commit_on_target_is_refused():
    with tempfile.TemporaryDirectory() as raw:
        repo = make_repo(Path(raw))
        before = rev(repo, "master")
        done = commit_file(repo, "c.txt")
        check("direct commit: refused", done.returncode != 0, done.stderr)
        check("direct commit: says why", "blocked" in done.stderr, repr(done.stderr))
        check("direct commit: ref intact", rev(repo, "master") == before, rev(repo, "master"))
        skipped = git(repo, "commit", "-q", "--no-verify", "-m", "c2")
        check("--no-verify: still refused", skipped.returncode != 0, skipped.stderr)
        check("--no-verify: ref intact", rev(repo, "master") == before, rev(repo, "master"))
        check("direct commit: nothing logged", log_lines(repo) == [], repr(log_lines(repo)))


def test_other_writers_of_the_target_are_refused():
    cases = {
        "reset --hard": lambda repo: git(repo, "reset", "-q", "--hard", "other"),
        "update-ref": lambda repo: git(repo, "update-ref", "refs/heads/master", rev(repo, "other")),
        "branch -f": lambda repo: (git(repo, "checkout", "-q", "other"), git(repo, "branch", "-f", "master", "other"))[1],
        "merge --ff-only": lambda repo: git(repo, "merge", "-q", "--ff-only", "other"),
        "branch -D": lambda repo: (git(repo, "checkout", "-q", "other"), git(repo, "branch", "-D", "master"))[1],
    }
    for label, write in cases.items():
        with tempfile.TemporaryDirectory() as raw:
            repo = make_repo(Path(raw))
            before = rev(repo, "master")
            done = write(repo)
            check(f"{label}: refused", done.returncode != 0, done.stderr)
            check(f"{label}: ref intact", rev(repo, "master") == before, rev(repo, "master") or "<deleted>")


def test_other_branches_detached_head_and_fetch_pass():
    with tempfile.TemporaryDirectory() as raw:
        temp = Path(raw)
        repo = make_repo(temp)
        master = rev(repo, "master")
        git(repo, "checkout", "-q", "other")
        before = rev(repo, "other")
        done = commit_file(repo, "c.txt")
        check("other branch: commit passes", done.returncode == 0, done.stderr)
        check("other branch: moved", rev(repo, "other") != before, rev(repo, "other"))

        git(repo, "checkout", "-q", "--detach", "master")
        done = commit_file(repo, "d.txt")
        check("detached: commit passes", done.returncode == 0, done.stderr)
        check("detached: master intact", rev(repo, "master") == master, rev(repo, "master"))

        # An upstream whose master is ahead: fetching writes refs/remotes/origin/*, never the target.
        upstream = temp / "upstream"
        cloned = git(temp, "clone", "-q", str(repo), str(upstream))
        check("fetch: clone for upstream", cloned.returncode == 0, cloned.stderr)
        git(upstream, "config", "user.email", "t@example.com")
        git(upstream, "config", "user.name", "t")
        git(upstream, "checkout", "-q", "master")
        commit_file(upstream, "e.txt")
        git(repo, "remote", "add", "origin", str(upstream))
        fetched = git(repo, "fetch", "-q", "origin")
        check("fetch: passes", fetched.returncode == 0, fetched.stderr)
        check("fetch: remote ref updated", rev(repo, "refs/remotes/origin/master") == rev(upstream, "master"), fetched.stderr)
        check("fetch: master intact", rev(repo, "master") == master, rev(repo, "master"))
        check("passing writes: nothing logged", log_lines(repo) == [], repr(log_lines(repo)))


def test_queue_marker_lets_the_write_through_unlogged():
    with tempfile.TemporaryDirectory() as raw:
        repo = make_repo(Path(raw))
        before = rev(repo, "master")
        env = env_with(NUCLEOS_QUEUE_EXEC="1")
        done = git(repo, "update-ref", "refs/heads/master", rev(repo, "other"), before, env=env)
        check("queue: update-ref passes", done.returncode == 0, done.stderr)
        check("queue: master moved", rev(repo, "master") == rev(repo, "other"), rev(repo, "master"))
        git(repo, "reset", "-q", "--hard", "master", env=env)
        done = commit_file(repo, "c.txt", env)
        check("queue: commit passes", done.returncode == 0, done.stderr)
        check("queue: nothing logged", log_lines(repo) == [], repr(log_lines(repo)))


def test_escape_passes_and_is_logged_as_bypass():
    with tempfile.TemporaryDirectory() as raw:
        repo = make_repo(Path(raw))
        before = rev(repo, "master")
        done = commit_file(repo, "c.txt", env_with(NUCLEOS_ALLOW_DIRECT_GIT="1"))
        after = rev(repo, "master")
        check("escape: commit passes", done.returncode == 0, done.stderr)
        check("escape: master moved", after != before, after)
        lines = log_lines(repo)
        check("escape: one line logged", len(lines) == 1, repr(lines))
        if lines:
            parts = lines[0].split()
            check(
                "escape: line shape",
                len(parts) == 5 and parts[0] == "bypass" and parts[1].isdigit(),
                repr(lines[0]),
            )
            check(
                "escape: old, new, ref",
                parts[2:] == [before, after, "refs/heads/master"],
                repr(lines[0]),
            )


def test_no_configured_target_is_a_no_op():
    with tempfile.TemporaryDirectory() as raw:
        repo = make_repo(Path(raw), target=None)
        before = rev(repo, "master")
        done = commit_file(repo, "c.txt")
        check("no target: commit passes", done.returncode == 0, done.stderr)
        check("no target: master moved", rev(repo, "master") != before, rev(repo, "master"))
        check("no target: nothing logged", log_lines(repo) == [], repr(log_lines(repo)))


def git_bash():
    """Git's own bash: on Windows the `bash` on PATH is WSL, which sees neither these paths nor git."""
    chosen = os.environ.get("NUCLEOS_GIT_BASH")
    if chosen:
        return chosen
    default = Path("C:/Program Files/Git/bin/bash.exe")
    if default.exists():
        return str(default)
    return "bash"


def installed_repo(temp, name):
    """A repo with one master commit, ready for `run_installer`."""
    repo = temp / name
    repo.mkdir()
    git(repo, "init", "-q", "-b", "master")
    git(repo, "config", "user.email", "t@example.com")
    git(repo, "config", "user.name", "t")
    commit_file(repo, "a.txt")
    return repo


def run_installer(repo, **env_extra):
    (repo / "scripts").mkdir(exist_ok=True)
    shutil.copy(INSTALLER, repo / "scripts" / "install-hooks.sh")
    return subprocess.run(
        [git_bash(), "scripts/install-hooks.sh"],
        cwd=repo,
        env=env_with(**env_extra),
        capture_output=True,
        text=True,
    )


def config(repo, key):
    return git(repo, "config", "--get", key).stdout.strip()


def test_installer_writes_config_and_hook():
    with tempfile.TemporaryDirectory() as raw:
        temp = Path(raw)

        repo = installed_repo(temp, "plain")
        done = run_installer(repo)
        check("installer: runs", done.returncode == 0, done.stdout + done.stderr)
        check("installer: master by default", config(repo, "nucleos.integrationBranch") == "master",
              config(repo, "nucleos.integrationBranch"))
        hook = repo / ".githooks" / "reference-transaction"
        check("installer: hook written", hook.exists(), str(hook))
        if hook.exists():
            check("installer: hook text", hook.read_text(encoding="utf-8") == hook_text(), "differs")
        check("installer: listed", "reference-transaction" in done.stdout, done.stdout)
        # The installed hook is live in this temp repo: a direct commit on master is refused.
        before = rev(repo, "master")
        refused = commit_file(repo, "z.txt")
        check("installer: hook armed", refused.returncode != 0 and rev(repo, "master") == before, refused.stderr)

        repo = installed_repo(temp, "main-only")
        git(repo, "branch", "-m", "master", "main")
        done = run_installer(repo)
        check("installer: main fallback runs", done.returncode == 0, done.stdout + done.stderr)
        check("installer: main fallback", config(repo, "nucleos.integrationBranch") == "main",
              config(repo, "nucleos.integrationBranch"))

        repo = installed_repo(temp, "remote-head")
        git(repo, "symbolic-ref", "refs/remotes/origin/HEAD", "refs/remotes/origin/develop")
        done = run_installer(repo)
        check("installer: origin/HEAD runs", done.returncode == 0, done.stdout + done.stderr)
        check("installer: origin/HEAD wins over master", config(repo, "nucleos.integrationBranch") == "develop",
              config(repo, "nucleos.integrationBranch"))

        repo = installed_repo(temp, "override")
        git(repo, "symbolic-ref", "refs/remotes/origin/HEAD", "refs/remotes/origin/develop")
        done = run_installer(repo, NUCLEOS_INTEGRATION_BRANCH="trunk")
        check("installer: override runs", done.returncode == 0, done.stdout + done.stderr)
        check("installer: override wins", config(repo, "nucleos.integrationBranch") == "trunk",
              config(repo, "nucleos.integrationBranch"))

        repo = installed_repo(temp, "configured")
        git(repo, "config", "nucleos.integrationBranch", "integration")
        git(repo, "symbolic-ref", "refs/remotes/origin/HEAD", "refs/remotes/origin/develop")
        done = run_installer(repo)
        check("installer: configured runs", done.returncode == 0, done.stdout + done.stderr)
        check("installer: configured value kept",
              config(repo, "nucleos.integrationBranch") == "integration",
              config(repo, "nucleos.integrationBranch"))


def release_repo(temp, release="master"):
    """A repo guarded on two branches: `integration` (the queue's land target) and `release`.
    `integration` is born through the queue marker, as the daemon does it."""
    repo = make_repo(temp, target="integration", release=release)
    born = git(repo, "update-ref", "refs/heads/integration", rev(repo, "master"), env=env_with(NUCLEOS_QUEUE_EXEC="1"))
    check("release setup: integration born", born.returncode == 0, born.stderr)
    return repo


def test_release_branch_direct_write_is_refused():
    with tempfile.TemporaryDirectory() as raw:
        repo = release_repo(Path(raw))
        before = rev(repo, "master")
        done = commit_file(repo, "c.txt")
        check("release: direct commit refused", done.returncode != 0, done.stderr)
        check("release: says why", "blocked" in done.stderr, repr(done.stderr))
        check("release: ref intact", rev(repo, "master") == before, rev(repo, "master"))
        moved = git(repo, "update-ref", "refs/heads/master", rev(repo, "other"))
        check("release: update-ref refused", moved.returncode != 0, moved.stderr)
        check("release: update-ref intact", rev(repo, "master") == before, rev(repo, "master"))
        # The integration branch stays guarded too.
        integration = rev(repo, "integration")
        moved = git(repo, "update-ref", "refs/heads/integration", rev(repo, "other"))
        check("release: integration still refused", moved.returncode != 0, moved.stderr)
        check("release: integration intact", rev(repo, "integration") == integration, rev(repo, "integration"))
        check("release: nothing logged", log_lines(repo) == [], repr(log_lines(repo)))


def test_release_branch_queue_marker_passes():
    with tempfile.TemporaryDirectory() as raw:
        repo = release_repo(Path(raw))
        env = env_with(NUCLEOS_QUEUE_EXEC="1")
        done = git(repo, "update-ref", "refs/heads/master", rev(repo, "other"), rev(repo, "master"), env=env)
        check("release queue: master ff passes", done.returncode == 0, done.stderr)
        check("release queue: master moved", rev(repo, "master") == rev(repo, "other"), rev(repo, "master"))
        done = git(repo, "update-ref", "refs/heads/integration", rev(repo, "other"), env=env)
        check("release queue: integration passes", done.returncode == 0, done.stderr)
        check("release queue: nothing logged", log_lines(repo) == [], repr(log_lines(repo)))


def test_release_branch_escape_is_logged_as_bypass():
    with tempfile.TemporaryDirectory() as raw:
        repo = release_repo(Path(raw))
        before = rev(repo, "master")
        done = commit_file(repo, "c.txt", env_with(NUCLEOS_ALLOW_DIRECT_GIT="1"))
        after = rev(repo, "master")
        check("release escape: commit passes", done.returncode == 0, done.stderr)
        check("release escape: master moved", after != before, after)
        lines = log_lines(repo)
        check("release escape: one line logged", len(lines) == 1, repr(lines))
        if lines:
            parts = lines[0].split()
            check(
                "release escape: line shape",
                len(parts) == 5 and parts[0] == "bypass" and parts[1].isdigit(),
                repr(lines[0]),
            )
            check(
                "release escape: old, new, ref",
                parts[2:] == [before, after, "refs/heads/master"],
                repr(lines[0]),
            )


def test_escape_logs_both_branches_in_one_transaction():
    with tempfile.TemporaryDirectory() as raw:
        repo = release_repo(Path(raw))
        master_before = rev(repo, "master")
        integration_before = rev(repo, "integration")
        other = rev(repo, "other")
        script = (
            f"start\nupdate refs/heads/integration {other} {integration_before}\n"
            f"update refs/heads/master {other} {master_before}\nprepare\ncommit\n"
        )
        done = subprocess.run(
            ["git", "update-ref", "--stdin"],
            cwd=repo,
            env=env_with(NUCLEOS_ALLOW_DIRECT_GIT="1"),
            # Bytes, not text: in text mode Windows writes CRLF and git reads "start" plus a CR.
            input=script.encode(),
            capture_output=True,
        )
        check(
            "two-ref escape: transaction passes",
            done.returncode == 0,
            done.stderr.decode(errors="replace"),
        )
        lines = log_lines(repo)
        check("two-ref escape: two lines logged", len(lines) == 2, repr(lines))
        refs = sorted(line.split()[-1] for line in lines)
        check(
            "two-ref escape: both refs logged",
            refs == ["refs/heads/integration", "refs/heads/master"],
            repr(lines),
        )


def test_no_release_key_leaves_master_open_as_before():
    with tempfile.TemporaryDirectory() as raw:
        # Only the integration key: master is not guarded, exactly as before the release key existed.
        repo = make_repo(Path(raw), target="integration")
        before = rev(repo, "master")
        done = commit_file(repo, "c.txt")
        check("no release key: master commit passes", done.returncode == 0, done.stderr)
        check("no release key: master moved", rev(repo, "master") != before, rev(repo, "master"))
        check("no release key: nothing logged", log_lines(repo) == [], repr(log_lines(repo)))
        born = git(repo, "update-ref", "refs/heads/integration", rev(repo, "other"))
        check("no release key: integration still guarded", born.returncode != 0, born.stderr)


def test_same_value_update_passes_and_a_real_advance_does_not():
    with tempfile.TemporaryDirectory() as raw:
        repo = make_repo(Path(raw))
        before = rev(repo, "master")
        for label, old in (("without old", []), ("with old", [before])):
            done = git(repo, "update-ref", "refs/heads/master", before, *old)
            check(f"same value {label}: passes", done.returncode == 0, done.stderr)
        moved = git(repo, "update-ref", "refs/heads/master", rev(repo, "other"), before)
        check("same value: real advance refused", moved.returncode != 0, moved.stderr)
        check("same value: ref intact", rev(repo, "master") == before, rev(repo, "master"))
        check("same value: nothing logged", log_lines(repo) == [], repr(log_lines(repo)))


def test_one_real_move_blocks_a_transaction_with_a_same_value_ref():
    with tempfile.TemporaryDirectory() as raw:
        repo = release_repo(Path(raw))
        master = rev(repo, "master")
        integration = rev(repo, "integration")
        script = (
            f"start\nupdate refs/heads/integration {integration} {integration}\n"
            f"update refs/heads/master {rev(repo, 'other')} {master}\nprepare\ncommit\n"
        )
        done = subprocess.run(
            ["git", "update-ref", "--stdin"], cwd=repo, env=env_with(), input=script.encode(), capture_output=True
        )
        check("mixed transaction: refused", done.returncode != 0, done.stderr.decode(errors="replace"))
        check("mixed transaction: master intact", rev(repo, "master") == master, rev(repo, "master"))


def test_pack_refs_passes_and_delete_stays_refused():
    with tempfile.TemporaryDirectory() as raw:
        repo = make_repo(Path(raw))
        git_dir = repo / ".git"
        loose = git_dir / "refs" / "heads" / "master"

        def pack(label):
            before = rev(repo, "master")
            done = git(repo, "pack-refs", "--all")
            check(f"{label}: passes", done.returncode == 0, done.stderr)
            check(f"{label}: nothing refused", "blocked" not in done.stderr, repr(done.stderr))
            check(f"{label}: value unchanged", rev(repo, "master") == before, rev(repo, "master"))
            check(f"{label}: loose ref pruned", not loose.exists(), str(loose))
            check(f"{label}: no stale file", not (git_dir / "packed-refs.new").exists(), "packed-refs.new")

        def refused_deletes(label):
            before = rev(repo, "master")
            for args in (["branch", "-D", "master"], ["update-ref", "-d", "refs/heads/master"],
                         ["update-ref", "-d", "refs/heads/master", before]):
                done = git(repo, *args)
                check(f"{label} {args}: refused", done.returncode != 0, done.stderr)
                check(f"{label} {args}: ref intact", rev(repo, "master") == before, rev(repo, "master") or "<deleted>")

        pack("pack-refs")
        git(repo, "checkout", "-q", "other")
        refused_deletes("delete packed")
        # Loose and packed agreeing is what pack-refs sees while pruning; a delete there is still a delete.
        loose.parent.mkdir(parents=True, exist_ok=True)
        loose.write_text(rev(repo, "master") + "\n", newline="\n")
        refused_deletes("delete loose over equal packed")
        pack("pack-refs over an existing entry")
        check("pack-refs: nothing logged", log_lines(repo) == [], repr(log_lines(repo)))


if __name__ == "__main__":
    choose_temp_base()
    try:
        for name, test in list(globals().items()):
            if name.startswith("test_") and callable(test):
                test()
    finally:
        if _FALLBACK_BASE is not None:
            shutil.rmtree(_FALLBACK_BASE, ignore_errors=True)
    if failures:
        print("\n".join(failures))
        sys.exit(1)
    print("reference-transaction: ok")
