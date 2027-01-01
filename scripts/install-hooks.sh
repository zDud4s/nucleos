#!/usr/bin/env bash
# Recreate this repo's local git hooks and point git at them.
#
# The hooks live in .githooks/, which .gitignore excludes, and git finds them through
# core.hooksPath, which is *local* config. Neither travels with a clone. That is deliberate — they
# are local tooling, not part of the product — but it leaves every fresh clone and every new
# machine silently unguarded, indistinguishable from a guarded one right up to the commit that
# should have been blocked. So the recipe is committed even though the artefact is not.
#
# **This file is the one source of the hooks.** It once drifted: it still wrote a pre-commit that
# refused every staged path under `.claude/` (master unmergeable, since `settings.json` is
# tracked), no plan/memory guard, no queue guard, and a relative core.hooksPath that left every
# linked worktree unguarded. Edit a hook HERE, re-run, and `--check` says whether the installed
# copies still match.
#
# core.hooksPath is set ABSOLUTE: git resolves a relative one against the working tree it runs in,
# and .githooks/ exists only in the main checkout, so a relative value guards no linked worktree.
# Worktrees share the repository config, so one absolute value arms all of them.
#
# Idempotent: re-running overwrites the hooks with the versions below and re-points the config.
#
# Usage: scripts/install-hooks.sh           install
#        scripts/install-hooks.sh --check   exit 1 if the installed hooks differ from these
set -euo pipefail

repo_root="$(cd "$(dirname "$0")/.." && pwd)"
cd "$repo_root"

# The MAIN checkout's .githooks/, found through the shared git directory, so this does the same
# thing from a linked worktree as from the main checkout. `pwd -W` (Git bash) gives the drive-letter
# spelling git itself stores; elsewhere it does not exist and `pwd` is already right.
main_root="$(cd "$(git rev-parse --git-common-dir)/.." && (pwd -W 2>/dev/null || pwd))"
hooks_dir="$main_root/.githooks"
mode="install"
if [ "${1:-}" = "--check" ]; then
  mode="check"
  target="$(mktemp -d)"
  trap 'rm -rf "$target"' EXIT
else
  target="$hooks_dir"
  mkdir -p "$target"
fi

cat > "$target/pre-commit" <<'HOOK_EOF'
#!/bin/sh
# Reject commits that ADD files under the workflow-local, gitignored directories.
#
# Additions only (`--diff-filter=A`), and the narrowing is load-bearing. A few files under
# `.claude/` are tracked and have been since before this guard existed -- `hooks/ask_daemon.py`
# and `settings.json` ship with the repo. Checking every staged path made master unmergeable for
# anyone running this hook: master changes `ask_daemon.py`, the merge stages that change, and the
# commit is refused. The only ways out were to bypass the guard or to record the merge as reverting
# master's work in a file the gate itself tests -- both worse than what the guard is for.
#
# What it is for is unchanged: nothing NEW under these directories enters git. The agent's own
# working material -- memory, decisions, plans, specs -- is created, never inherited, so it is
# caught by exactly this filter. See CLAUDE.md.
forbidden_re='^(\.ai|\.claude|\.agents)/'
bad="$(git -c core.quotePath=false diff --cached --name-only --diff-filter=A | grep -E "$forbidden_re")"

if [ -n "$bad" ]; then
  echo "commit blocked: NEW file(s) under .ai/, .claude/, or .agents/ (must stay untracked):" >&2
  printf '%s\n' "$bad" >&2
  echo "unstage with: git restore --staged <file>" >&2
  exit 1
fi

# Reject commits that stage plans, specs, spikes or notes. Hard project constraint:
# the agent's working material is per-developer state and never enters git. Same rule
# as .ai/ above — these are the copies that ended up under docs/. See CLAUDE.md.
local_only_re='^docs/(plans|specs|spikes|notes)/'
local_bad="$(git -c core.quotePath=false diff --cached --name-only | grep -E "$local_only_re")"

if [ -n "$local_bad" ]; then
  echo "commit blocked: staged plan/spec/spike/note file(s) (must stay untracked):" >&2
  printf '%s\n' "$local_bad" >&2
  echo "unstage with: git restore --staged <file>" >&2
  exit 1
fi

# Reject commits that stage a memory or decisions file carrying entries.
# Hard project constraint: these files may only ever reach git as empty templates
# (header + format + "## Entries" heading). The content is per-developer state and
# never leaves this machine. See CLAUDE.md.
#
# Entry shapes matched: "- YYYY-MM-DD [topic] fact" (memory) and "- Date: YYYY-MM-DD"
# (decisions). A FILLED date is what makes it an entry — the empty template's bare
# "- Date:" line must still pass, so the second alternative demands a digit.
# The check reads the STAGED blob, not the worktree, so a dirty local copy neither
# triggers nor hides the guard.
knowledge_re='(^|/)(memory|decisions)(-archive)?\.md$'
entry_re='^[[:space:]]*[-*][[:space:]]+([0-9]{4}-[0-9]{2}-[0-9]{2}|Date:[[:space:]]*[0-9])'
dirty=''

for f in $(git -c core.quotePath=false diff --cached --name-only --diff-filter=ACMR | grep -iE "$knowledge_re"); do
  if git show ":$f" 2>/dev/null | grep -qE "$entry_re"; then
    dirty="$dirty$f
"
  fi
done

if [ -n "$dirty" ]; then
  echo "commit blocked: memory/decisions file(s) staged WITH entries:" >&2
  printf '%s' "$dirty" >&2
  echo "" >&2
  echo "These files go to git empty — header and format only, zero entries." >&2
  echo "Strip the entries and re-stage, or: git restore --staged <file>" >&2
  exit 1
fi

# Reject commits that stage a whole conflict block at column 0 (ticket #1102). Same rule as
# `conflict_block_files` in core/src/execution/git_exec/marker_scan.rs: only ADDED lines count, so an
# indented or quoted marker and a lone `=======` underline pass.
marked="$(git -c core.quotePath=false diff --cached --no-ext-diff --no-color --no-renames -U0 | LC_ALL=C awk '
  /^diff --git / { header = 1; file = ""; seen = 0; next }
  header {
    if (/^\+\+\+ /) { file = substr($0, 5); sub(/^b\//, "", file) }
    else if (/^@@/) header = 0
    next
  }
  /^\+/ {
    line = substr($0, 2); sub(/\r+$/, "", line)
    if (seen == 0 && line ~ /^<<<<<<</) seen = 1
    else if (seen == 1 && line == "=======") seen = 2
    else if (seen == 2 && line ~ /^>>>>>>>/) {
      if (file != "" && !(file in hit)) { hit[file] = 1; print file }
      seen = 0
    }
  }')"

if [ -n "$marked" ]; then
  echo "commit blocked: staged file(s) with unresolved conflict markers:" >&2
  printf '%s\n' "$marked" >&2
  echo "resolve them and re-stage." >&2
  exit 1
fi

# Cheap structural gates, the same two CI runs, so a violation fails here in seconds instead of in
# the gate: the history-comment ratchet and the module map vs the files on disk (the Python twin of
# core/tests/module_map.rs). Plain Python, no cargo, no broker. Covered by
# scripts/tests/test_precommit_hook.py, which runs this text.
#
# Fail-open on infrastructure only: no usable interpreter, or a script this branch does not have
# (an older checkout), skips the check; a script that RUNS and reports a problem blocks the commit.
# `python3 -c ""` is probed, not just `command -v`, because the Windows Store stub of `python3`
# exists on PATH and fails when run.
root="$(git rev-parse --show-toplevel 2>/dev/null)" || exit 0
py=""
for candidate in python3 python; do
  if command -v "$candidate" >/dev/null 2>&1 && "$candidate" -c "" >/dev/null 2>&1; then
    py="$candidate"
    break
  fi
done
if [ -n "$py" ]; then
  for script in comment_history.py module_map_check.py; do
    [ -f "$root/scripts/$script" ] || continue
    if ! "$py" "$root/scripts/$script" 1>&2; then
      echo "commit blocked: scripts/$script failed (output above); fix it and re-stage." >&2
      exit 1
    fi
  done
fi
HOOK_EOF

cat > "$target/commit-msg" <<'HOOK_EOF'
#!/bin/sh
# Structural rules, enforced for everyone: no local path, no secret, a subject that says what changed
# (conventional title, language-independent). Personal preferences, off unless the user sets them:
# `language=en` (refuse Portuguese letters) and `forbid_attribution` (refuse a Co-Authored-By trailer).
# Resolution, first hit per pref: env NUCLEOS_COMMIT_LANGUAGE / NUCLEOS_COMMIT_FORBID_ATTRIBUTION;
# `git config --global nucleos.commit.language` / `nucleos.commit.forbidAttribution`; the user file
# `commit-prefs` (key=value lines) under %APPDATA%\nucleos\ or $XDG_CONFIG_HOME|~/.config/nucleos/.
# Pure POSIX sh and git, so it works with the daemon down. scripts/commit_prefs.py prints the same
# resolution. Covered by scripts/test-commit-msg.py.
msg_file="$1"

prefs_file=""
if [ -n "$APPDATA" ]; then
  prefs_file="$APPDATA/nucleos/commit-prefs"
elif [ -n "$XDG_CONFIG_HOME" ]; then
  prefs_file="$XDG_CONFIG_HOME/nucleos/commit-prefs"
elif [ -n "$HOME" ]; then
  prefs_file="$HOME/.config/nucleos/commit-prefs"
fi
file_pref() {
  [ -n "$prefs_file" ] && [ -f "$prefs_file" ] || return 0
  sed -n "s/^[[:space:]]*$1[[:space:]]*=[[:space:]]*//p" "$prefs_file" | tr -d '\r' | sed 's/[[:space:]]*$//' | tail -n 1
}
pref_language="${NUCLEOS_COMMIT_LANGUAGE:-}"
[ -n "$pref_language" ] || pref_language="$(git config --global --get nucleos.commit.language 2>/dev/null)"
[ -n "$pref_language" ] || pref_language="$(file_pref language)"
pref_attr="${NUCLEOS_COMMIT_FORBID_ATTRIBUTION:-}"
[ -n "$pref_attr" ] || pref_attr="$(git config --global --get nucleos.commit.forbidAttribution 2>/dev/null)"
[ -n "$pref_attr" ] || pref_attr="$(file_pref forbid_attribution)"
case "$(printf '%s' "$pref_attr" | tr 'A-Z' 'a-z')" in
  true|1|yes|on) pref_attr=1 ;;
  *) pref_attr="" ;;
esac
pref_language="$(printf '%s' "$pref_language" | tr 'A-Z' 'a-z')"

if [ -n "$pref_attr" ] && grep -qiE '^co-authored-by:' "$msg_file"; then
  echo "commit blocked: message contains a Co-Authored-By trailer (your nucleos.commit.forbidAttribution preference)." >&2
  echo "remove the trailer and retry the commit." >&2
  exit 1
fi

# Reject a message that names a path on the owner's machine: this repo is public and the history is
# permanent. Comment lines (git strips them) are not part of the message.
leak="$(grep -v '^#' "$msg_file" | grep -oiE \
  '[a-z]:[/\\](users|projects|nucleos-dev)[/\\][^[:space:]]*|/c/(users|projects|nucleos-dev)/[^[:space:]]*|/users/[^/[:space:]]+/[^[:space:]]*|/home/[^/[:space:]]+/[^[:space:]]*|[^[:space:]]*appdata[^[:space:]]*' \
  | head -n 1)"
if [ -n "$leak" ]; then
  echo "commit blocked: message names a local path ($leak); drop it or write <path> instead." >&2
  exit 1
fi

# The two checks below read the message as git will keep it: no comment lines, nothing below the
# `commit -v` scissors line (the diff there is not part of the message), no trailing space or CR.
body="$(LC_ALL=C sed '/^# -* >8 -*$/,$d' "$msg_file" | LC_ALL=C grep -av '^#' | LC_ALL=C sed 's/[[:space:]]*$//')"

# A credential in the message is permanent in a public history. Shapes only, never a language.
secret="$(printf '%s\n' "$body" | LC_ALL=C grep -aoE -e \
  '-----BEGIN [A-Z ]*PRIVATE KEY-----|AKIA[0-9A-Z]{16}|gh[pousr]_[A-Za-z0-9]{30,}|sk-[A-Za-z0-9_-]{20,}|xox[baprs]-[A-Za-z0-9-]{10,}' | head -n 1)"
if [ -n "$secret" ]; then
  echo "commit blocked: message contains what looks like a secret; remove it." >&2
  exit 1
fi

# Personal preference language=en only: refuse Portuguese letters outside '>' quotation lines and
# backticks. LC_ALL=C plus an
# alternation of whole letters is byte-exact whatever the locale; a bracket expression would match
# single bytes and so hit em dashes and curly quotes too. The letters are spelled as UTF-8 octal:
# a, o with tilde; c cedilla; a, e, i, o, u acute; a, e, o circumflex; a grave (lower, then upper).
if [ "$pref_language" = "en" ]; then
pt="$(printf '\303\243|\303\265|\303\247|\303\241|\303\251|\303\255|\303\263|\303\272|\303\242|\303\252|\303\264|\303\240')"
pt="$pt|$(printf '\303\203|\303\225|\303\207|\303\201|\303\211|\303\215|\303\223|\303\232|\303\202|\303\212|\303\224|\303\200')"
word="$(printf '%s\n' "$body" | LC_ALL=C grep -av '^>' | LC_ALL=C sed 's/`[^`]*`/ /g' \
  | LC_ALL=C grep -aoE "([A-Za-z]|$pt)*($pt)([A-Za-z]|$pt)*" | head -n 1)"
if [ -n "$word" ]; then
  echo "commit blocked: commit messages are English only per your language preference (found '$word'); quote Portuguese with > or backticks" >&2
  exit 1
fi
fi

# The subject has to say what changed: not just a branch name, not "merge X into <target>". Merging
# master into a branch stays allowed (feature branches sync from master). The integration branch and
# master are held to the same subject rules.
integration="$(git config --get nucleos.integrationBranch 2>/dev/null || true)"
integration="${integration:-master}"
integration_re="$(printf '%s' "$integration" | sed 's/[][\.*^$()+?{}|]/\\&/g')"
subject="$(printf '%s\n' "$body" | LC_ALL=C grep -av '^$' | head -n 1)"
if printf '%s\n' "$subject" | LC_ALL=C grep -aqE \
  "^[a-z0-9._-]+/[A-Za-z0-9._/-]+\$|^merge .+ into (master|$integration_re)\$|^Merge branch .* into (master|$integration_re)"; then
  echo "commit blocked: the subject has to say what changed, not only name a branch or a merge ($subject)." >&2
  exit 1
fi

# An empty subject, or one with nothing to read (punctuation only, one repeated character), says
# nothing in any language. No word list: the tests are on character classes only.
subject_summary="${subject#*: }"
if [ -z "$subject" ] || ! printf '%s\n' "$subject" | LC_ALL=C grep -aqE '[A-Za-z0-9]|[^ -~]' \
  || printf '%s\n' "$subject_summary" | LC_ALL=C grep -aqE '^(.)\1*$'; then
  echo "commit blocked: the subject is empty or a placeholder ($subject)." >&2
  exit 1
fi

# Conventional subject: type(scope)!: lowercase summary, no trailing period, at most 72 chars.
# Git-generated subjects (merge, revert, fixup!, squash!) pass on any branch but the integration
# branch and master, where the queue's own commits are the only merges and every subject has to match.
branch="$(git symbolic-ref --short HEAD 2>/dev/null || true)"
if [ "$branch" != "master" ] && [ "$branch" != "$integration" ] && printf '%s\n' "$subject" | LC_ALL=C grep -aqE \
  '^(Merge branch |Merge remote-tracking branch |Revert "|fixup! |squash! )'; then
  exit 0
fi
conv_re='^(feat|fix|docs|chore|refactor|test|perf|build|ci|security)(\([a-z0-9._/-]+\))!?: [^ ].*$'
conv_ok=1
printf '%s\n' "$subject" | LC_ALL=C grep -aqE "$conv_re" || conv_ok=""
case "$subject" in *.) conv_ok="" ;; esac
[ "${#subject}" -le 72 ] || conv_ok=""
if [ -n "$conv_ok" ]; then
  summary="${subject#*: }"
  # grep under LC_ALL=C, not a `case` range: in macOS's sh, [A-Z] also holds the lowercase letters.
  if printf '%s\n' "$summary" | LC_ALL=C grep -aq '^[A-Z]'; then conv_ok=""; fi
fi
if [ -n "$conv_ok" ] && printf '%s\n' "${subject#*: }" | LC_ALL=C grep -aqE \
  '20[0-9][0-9]-[0-9][0-9]-[0-9][0-9]|(^|[ (])spec/[A-Za-z0-9]|(^|[ (])tree-ticket-|(^|[ (])ticket-[0-9]'; then
  echo "commit blocked: the subject names a spec date, spec branch or ticket slug ($subject); describe the change instead." >&2
  exit 1
fi
# The summary has to say something (keep equal to `is_meaningful` in squash_subject.rs): after one
# trailing " (+N more)" count it has 2 words or more, does not end on a function word, holds no other
# "(+" residue and no single upper-case letter as a word (the H of "contract H"), and its parentheses
# balance.
if [ -n "$conv_ok" ]; then
  why="$(printf '%s\n' "${subject#*: }" | LC_ALL=C awk '
    {
      full = $0
      base = full
      sub(/ \(\+[0-9]+ more\)$/, "", base)
      if (index(base, "(+") > 0) { print "a leftover (+N more) count"; exit }
      depth = 0
      for (i = 1; i <= length(full); i++) {
        c = substr(full, i, 1)
        if (c == "(") depth++
        if (c == ")") { depth--; if (depth < 0) break }
      }
      if (depth != 0) { print "unbalanced parentheses"; exit }
      $0 = base
      if (NF < 2) { print "fewer than 2 words"; exit }
      last = tolower($NF)
      gsub(/^[^a-z0-9]+|[^a-z0-9]+$/, "", last)
      if (last ~ /^(in|of|to|for|from|with|and|the|a|an|on|at|by|into)$/) { print "it ends on \"" last "\""; exit }
      for (i = 1; i <= NF; i++) if ($i ~ /^[A-Z]$/) { print "a lone capital letter (" $i ")"; exit }
    }')"
  if [ -n "$why" ]; then
    echo "commit blocked: the subject does not say what changed: $why ($subject)." >&2
    exit 1
  fi
fi
if [ -z "$conv_ok" ]; then
  echo "commit blocked: the subject must be a conventional commit title ($subject)." >&2
  echo "  shape:   type(scope): lowercase summary   (scope required, no trailing period, max 72 chars)" >&2
  echo "  types:   feat fix docs chore refactor test perf build ci security" >&2
  echo "  example: fix(core): stop repeated tree notifications flooding channels" >&2
  exit 1
fi
HOOK_EOF

cat > "$target/pre-merge-commit" <<'HOOK_EOF'
#!/bin/sh
# See nucleos-queue-guard beside this file for what this is and what it is not.
#
# Known limits, stated here so nobody mistakes this for the guarantee:
#   - `--no-verify` skips it, as it skips every client-side git hook.
#   - it does NOT fire on a fast-forward merge, which creates no commit.
#   - there is no pre-tag, pre-fetch or pre-branch-delete hook in git, so those three are covered
#     by the daemon gate alone (`vcs::unqueueable_but_shared`).
. "$(dirname "$0")/nucleos-queue-guard"
queue_guard "merge" "git merge <branch>  /  git merge --no-ff <branch>" "git merge --abort"

# Settle core/MODULE_MAP.md in the merge commit, for a clone whose merge driver is not configured
# (scripts/merge_module_map.py): the union merge leaves duplicate or unsorted rows, and this
# dedupes, sorts and strips spec references before the commit is made. Fail-soft: no interpreter,
# no script or a failing fix leaves the merge as it is, and the gate names the defect.
root="$(git rev-parse --show-toplevel 2>/dev/null)" || exit 0
[ -f "$root/scripts/fix_module_map.py" ] && [ -f "$root/core/MODULE_MAP.md" ] || exit 0
for candidate in python3 python; do
  if command -v "$candidate" >/dev/null 2>&1 && "$candidate" -c "" >/dev/null 2>&1; then
    # Exit 1 means the rows were settled but one is over the cell cap: stage them all the same, the
    # gate names the long row.
    "$candidate" "$root/scripts/fix_module_map.py" >/dev/null 2>&1
    git add -- core/MODULE_MAP.md >/dev/null 2>&1
    break
  fi
done
exit 0
HOOK_EOF

cat > "$target/pre-push" <<'HOOK_EOF'
#!/bin/sh
# See nucleos-queue-guard beside this file for what this is and what it is not.
#
# Known limits, stated here so nobody mistakes this for the guarantee:
#   - `--no-verify` skips it, as it skips every client-side git hook.
#   - pre-merge-commit does NOT fire on a fast-forward merge, which creates no commit.
#   - there is no pre-tag, pre-fetch or pre-branch-delete hook in git, so those three are covered
#     by the daemon gate alone (`vcs::unqueueable_but_shared`).
. "$(dirname "$0")/nucleos-queue-guard"
queue_guard "push" "git push <remote>  /  git push <remote> <branch>"
HOOK_EOF

cat > "$target/pre-rebase" <<'HOOK_EOF'
#!/bin/sh
# See nucleos-queue-guard beside this file for what this is and what it is not.
#
# Known limits, stated here so nobody mistakes this for the guarantee:
#   - `--no-verify` skips it, as it skips every client-side git hook.
#   - pre-merge-commit does NOT fire on a fast-forward merge, which creates no commit.
#   - there is no pre-tag, pre-fetch or pre-branch-delete hook in git, so those three are covered
#     by the daemon gate alone (`vcs::unqueueable_but_shared`).
. "$(dirname "$0")/nucleos-queue-guard"
queue_guard "rebase" "git rebase <onto>"
HOOK_EOF

cat > "$target/post-checkout" <<'HOOK_EOF'
#!/bin/sh
# A worktree made by hand asks the daemon for the project's workflow.
#
# The daemon materializes the pinned workflows (`.nucleos/workflow/`, skills, cockpits, the
# `AGENTS.md` block) into the main checkout and into every tree it opens itself
# (`workflows::materialize::into_worktree`). A `git worktree add` run by a person or a session got
# none of it, so a workflow session in such a tree ran without its rules. `nucleos-core
# --workflow-sync <tree>` does the same sync for any tree; this calls it at the one moment a tree
# is born. Covered by scripts/test-post-checkout.py, which runs this text.
#
# Fail-soft: a tree without its workflow still has its code, so a missing or refusing daemon is a
# line on stderr, never a failed `git worktree add`. Re-run the sync by hand once the daemon is up.

# post-checkout <previous HEAD> <new HEAD> <1 = branch checkout>. Only `git worktree add` (and a
# clone, which has no hooksPath yet) checks out from the null object, all zeros in any hash length.
case "$1" in
  *[!0]*) exit 0 ;;
esac
[ "$3" = "1" ] || exit 0

# Every git process the daemon starts carries this marker (QUEUE_MARKER in
# core/src/execution/git_exec/transport.rs). Its own trees are synced by `into_worktree`, and its
# `integration-*`/`postgate-*` trees must never be: it resets them and measures the commit as it is.
[ -n "$NUCLEOS_QUEUE_EXEC" ] && exit 0

tree="$(git rev-parse --show-toplevel 2>/dev/null)" || exit 0
common="$(git rev-parse --path-format=absolute --git-common-dir 2>/dev/null)" || exit 0
beside="$(dirname "$(dirname "$common")")/.nucleos-run"

# Where scripts/run-daemon.ps1 stages the daemon, in the order core/hooks/ask_daemon.py
# (`run_dir_candidates`) looks: the dev home, then the pre-2026-10-19 run dir beside the checkout.
home="${NUCLEOS_DEV_HOME:-${SystemDrive:-C:}/nucleos-dev}"
core=""
for dir in "$home/run" "$beside"; do
  for name in nucleos-core.exe nucleos-core; do
    if [ -z "$core" ] && [ -f "$dir/$name" ]; then
      core="$dir/$name"
    fi
  done
done

if [ -z "$core" ]; then
  echo "post-checkout: no staged nucleos-core found; this worktree has no workflow until the daemon syncs it (nucleos-core --workflow-sync \"$tree\")" >&2
  exit 0
fi
# Bounded, so a wedged daemon cannot hang `git worktree add` (and whatever script or agent runs it).
bound=""
if command -v timeout >/dev/null 2>&1; then
  bound="timeout 60"
fi
if ! $bound "$core" --workflow-sync "$tree" >/dev/null; then
  echo "post-checkout: the workflow sync of this worktree did not happen; re-run: \"$core\" --workflow-sync \"$tree\"" >&2
fi
exit 0
HOOK_EOF

cat > "$target/reference-transaction" <<'HOOK_EOF'
#!/bin/sh
# Master is closed: nothing but the queue moves refs/heads/<integration branch>.
# git runs this at "prepared" (exit != 0 aborts the whole ref transaction), "committed" and
# "aborted"; stdin carries "<old> <new> <ref>" per ref. Needs git >= 2.28. --no-verify does NOT skip
# it. A convention like nucleos-queue-guard, not a boundary: the daemon detects a write that got past
# it (core/src/task_claims/direct_write.rs). Covered by scripts/test-reference-transaction.py.
state="$1"
case "$state" in prepared|committed) ;; *) exit 0 ;; esac
# Read stdin first and keep only branch refs: the guarded branch names come from git config, so
# any refs/heads/ line could concern them, but a transaction touching none (tags, stash, remotes)
# exits here without forking `git config`. `read` and `case` are builtins.
nl='
'
heads=""
while read -r old new name; do
  case "$name" in refs/heads/*) heads="$heads$old $new $name$nl" ;; esac
done
[ -n "$heads" ] || exit 0
target="$(git config --get nucleos.integrationBranch 2>/dev/null)"
release="$(git config --get nucleos.releaseBranch 2>/dev/null)"
[ -n "$target" ] || [ -n "$release" ] || exit 0
# The release branch (when configured) is closed exactly like the integration branch.
hit=""
# Under the escape, every matching ref of one transaction is logged, not only the last one.
logging=""
if [ -z "$NUCLEOS_QUEUE_EXEC" ] && [ -n "$NUCLEOS_ALLOW_DIRECT_GIT" ] && [ "$state" = "committed" ]; then
  logging=1
  common="$(git rev-parse --path-format=absolute --git-common-dir 2>/dev/null)" || logging=""
fi
# True when the update leaves the ref's value alone, which is what `git pack-refs` (also run by git's
# own maintenance after a commit) does in its two steps. Only meaningful at "prepared", where the ref
# still holds its old value.
unmoved() {
  current="$(git rev-parse --verify --quiet "$3" 2>/dev/null)" || return 1
  case "$2" in
    # Writing packed-refs: new is the current value (old may arrive as zeros).
    *[!0]*) [ "$2" = "$current" ]; return ;;
  esac
  # new is zeros: a delete, unless it only prunes the loose copy of an already packed value. A real
  # delete holds packed-refs.lock at this point; the prune does not.
  [ "$1" = "$current" ] || return 1
  packed="$(git rev-parse --git-path packed-refs 2>/dev/null)" || return 1
  [ ! -e "$packed.lock" ] && grep -qxF "$current $3" "$packed" 2>/dev/null
}
while read -r old new name; do
  matched=""
  if [ -n "$target" ] && [ "$name" = "refs/heads/$target" ]; then
    matched="$target"
  elif [ -n "$release" ] && [ "$name" = "refs/heads/$release" ]; then
    matched="$release"
  fi
  [ -n "$matched" ] || continue
  if [ "$state" = "prepared" ] && unmoved "$old" "$new" "$name"; then
    continue
  fi
  hit="$old $new"; ref="$name"; target_name="$matched"
  if [ -n "$logging" ]; then
    printf 'bypass %s %s %s\n' "$(date +%s)" "$hit" "$ref" >> "$common/nucleos-direct-writes.log"
  fi
done <<REFS_EOF
$heads
REFS_EOF
[ -n "$hit" ] || exit 0
target="$target_name"
# Every git process the queue starts carries the marker (QUEUE_MARKER in
# core/src/execution/git_exec/transport.rs): merge, publish (update-ref or ff-only), revert.
[ -n "$NUCLEOS_QUEUE_EXEC" ] && exit 0
if [ -n "$NUCLEOS_ALLOW_DIRECT_GIT" ]; then
  exit 0
fi
[ "$state" = "prepared" ] || exit 0
echo "blocked: $target only advances through the VCS queue, not by hand." >&2
echo "  to deliver a branch:  nucleos-core --land" >&2
echo "  to act as yourself, deliberately (the daemon records it):  NUCLEOS_ALLOW_DIRECT_GIT=1 git ..." >&2
exit 1
HOOK_EOF

cat > "$target/nucleos-queue-guard" <<'HOOK_EOF'
# Sourced by pre-merge-commit, pre-push and pre-rebase. Not a hook itself, and not executable.
#
# **The second layer under `hooks::session_git_decision`, and it exists because the first one is
# advice.** A PreToolUse hook is only ever as good as the harness that chooses to load it; a git
# hook runs whatever ran git — the VSCode git panel, a plain terminal, another agent's tool, a
# script. Measured on 2026-09-05: the client-side hook fired correctly in an editor session and the
# merge still landed, because the DAEMON allowed a spelling its parsers could not read. That hole is
# closed in `vcs::unqueueable_but_shared`; this layer is what catches the clients that never ask.
#
# **It is a convention, not a boundary.** Anything that can run git can set an environment variable,
# so this stops nobody who means to get past it. What it stops is the case that actually happened —
# a client performing a queue operation because nothing told it not to.
queue_guard() {
  what="$1"
  spelling="$2"
  cleanup="$3"

  # The queue marks every git process it runs; see QUEUE_MARKER in core/src/git_exec.rs. Without
  # this the queue would refuse itself: `compute_merge` runs its merge in the integration worktree,
  # and `publish` and the push run in the project root.
  if [ -n "$NUCLEOS_QUEUE_EXEC" ]; then
    return 0
  fi

  # The queue's own structural signal, and the reason it is here rather than the marker alone:
  # `compute_merge` performs every merge in a worktree named `integration-<project>` (see
  # INTEGRATION_PREFIX in core/src/git_exec.rs), and nothing else has any business merging there.
  # The marker is an environment variable, so it is lost by any daemon built before it existed —
  # this arm is what keeps the queue from refusing itself across that upgrade, and it keeps working
  # if the variable is ever dropped by something in between.
  case "$(git rev-parse --show-toplevel 2>/dev/null)" in
    */integration-*) return 0 ;;
  esac

  # A person acting as themselves, deliberately and in one command. The queue is for ordering work
  # between sessions; a human who has decided to step around it should not have to edit a hook.
  if [ -n "$NUCLEOS_ALLOW_DIRECT_GIT" ]; then
    return 0
  fi

  echo "blocked: a $what goes through the VCS queue, not by hand." >&2
  echo "" >&2
  echo "  the queue orders this operation between sessions. Performing it directly is what the" >&2
  echo "  queue exists to prevent, and it is invisible to every other session while it happens." >&2
  echo "" >&2
  echo "  to deliver a branch:    nucleos-core --land" >&2
  echo "  the queueable spelling: $spelling" >&2
  if [ "$what" = "merge" ]; then
    echo "  a tree run may merge only its base, its tree's feature branch or an approved sibling." >&2
  fi
  echo "" >&2
  echo "  to act as yourself, deliberately:  NUCLEOS_ALLOW_DIRECT_GIT=1 git ..." >&2

  # `pre-merge-commit` runs after the merge is computed and staged, so refusing there leaves
  # MERGE_HEAD and a merged index behind. That is recoverable and the recovery is not obvious,
  # so it is named here rather than left to be discovered.
  if [ -n "$cleanup" ]; then
    echo "" >&2
    echo "  this left the merge half-applied. To undo it:  $cleanup" >&2
  fi

  exit 1
}
HOOK_EOF

if [ "$mode" = "check" ]; then
  if diff -r "$target" "$hooks_dir" >/dev/null 2>&1; then
    echo "hooks: installed copies match scripts/install-hooks.sh"
    exit 0
  fi
  echo "hooks: .githooks/ differs from scripts/install-hooks.sh — re-run it, or port the change here first:" >&2
  diff -r "$target" "$hooks_dir" >&2 || true
  exit 1
fi

# nucleos-queue-guard is sourced, not run, so it is deliberately left non-executable.
chmod +x "$target"/pre-commit "$target"/commit-msg "$target"/pre-merge-commit \
  "$target"/pre-push "$target"/pre-rebase "$target"/post-checkout "$target"/reference-transaction

# The branch reference-transaction keeps closed. An explicit NUCLEOS_INTEGRATION_BRANCH wins; then
# the value already configured; then the remote's default branch; then master, then main. Repository
# config, so every worktree shares it.
branch="${NUCLEOS_INTEGRATION_BRANCH:-}"
if [ -z "$branch" ]; then
  branch="$(git config --get nucleos.integrationBranch 2>/dev/null || true)"
fi
if [ -z "$branch" ]; then
  branch="$(git symbolic-ref --quiet --short refs/remotes/origin/HEAD 2>/dev/null || true)"
  branch="${branch#origin/}"
fi
if [ -z "$branch" ]; then
  if git show-ref --verify --quiet refs/heads/master; then
    branch="master"
  elif git show-ref --verify --quiet refs/heads/main; then
    branch="main"
  fi
fi
if [ -n "$branch" ]; then
  git config nucleos.integrationBranch "$branch"
  echo "nucleos.integrationBranch = $branch"
else
  echo "warning: no integration branch found (set NUCLEOS_INTEGRATION_BRANCH and re-run); reference-transaction guards nothing until nucleos.integrationBranch is set" >&2
fi

if [ -n "${NUCLEOS_RELEASE_BRANCH:-}" ]; then
  git config nucleos.releaseBranch "$NUCLEOS_RELEASE_BRANCH"
  echo "nucleos.releaseBranch = $NUCLEOS_RELEASE_BRANCH"
fi

git config core.hooksPath "$hooks_dir"

# The merge driver behind `merge=union` (.gitattributes): union, then the module map fix for
# core/MODULE_MAP.md (scripts/merge_module_map.py). Git prefers a configured driver of that name
# over its built-in union. Repository config, like core.hooksPath, so every worktree shares it, the
# daemon's merge trees included. Run from the top of the tree being merged; if the script is missing
# there (an older branch) or fails, the plain union runs, which is what an unconfigured clone gets.
merge_py=""
for candidate in python3 python; do
  if command -v "$candidate" >/dev/null 2>&1 && "$candidate" -c "" >/dev/null 2>&1; then
    merge_py="$candidate"
    break
  fi
done
if [ -n "$merge_py" ]; then
  git config merge.union.name "union, then settle core/MODULE_MAP.md"
  git config merge.union.driver "$merge_py scripts/merge_module_map.py %O %A %B %P || git merge-file --union %A %O %B"
  echo "merge.union.driver = $(git config merge.union.driver)"
else
  echo "warning: no python found; merge=union keeps git's built-in union (module map rows are not settled on merge)" >&2
fi

echo "installed: .githooks/{pre-commit,commit-msg,pre-merge-commit,pre-push,pre-rebase,post-checkout,reference-transaction,nucleos-queue-guard}"
echo "core.hooksPath = $(git config core.hooksPath)"
