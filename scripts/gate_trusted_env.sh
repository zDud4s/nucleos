# shellcheck shell=bash
# Sourced through BASH_ENV, which the daemon sets for a branch's gate unit
# (core/src/verify/gate_crates.rs): a branch is gated by the PROJECT ROOT's gate scripts, run against
# the branch's worktree. A branch that predates a gate rule still gets it, and a branch cannot
# weaken its own gate by editing gates.sh.
#
# When the script this bash is about to run is <tree>/scripts/gates.sh or gate-diff.sh of another
# tree, this execs the copy beside this file with the same arguments and names <tree> in
# NUCLEOS_GATE_REPO_ROOT. In every other case it changes nothing.
#
# BASH_ENV is sourced BEFORE bash opens the script, so `$0` and `$@` are not the script's yet: the
# command line is read from /proc/$$/cmdline. Without /proc (macOS) nothing is redirected.
# Being early is also what makes it hold: not one line of the branch's script has run.

gate_trusted_redirect() {
  local arg script name dir here i n
  local -a argv=()
  [ -r "/proc/$$/cmdline" ] || return 0
  while IFS= read -r -d '' arg; do argv+=("$arg"); done < "/proc/$$/cmdline"
  n=${#argv[@]}
  i=1
  while [ "$i" -lt "$n" ]; do
    case "${argv[i]}" in
      --) i=$((i + 1)); break ;;
      --init-file | --rcfile) i=$((i + 2)) ;;
      --*) i=$((i + 1)) ;;
      -*[cs]*) return 0 ;;        # -c / -s: no script file
      [-+]*[oO]) i=$((i + 2)) ;;  # -o pipefail, -euo pipefail
      [-+]?*) i=$((i + 1)) ;;
      *) break ;;
    esac
  done
  [ "$i" -lt "$n" ] || return 0
  script="${argv[i]//\\//}"
  name="${script##*/}"
  case "$name" in gates.sh | gate-diff.sh) ;; *) return 0 ;; esac
  case "$script" in */*) dir="${script%/*}" ;; *) dir=. ;; esac
  dir="$(cd "$dir" 2>/dev/null && pwd)" || return 0
  [ "${dir##*/}" = scripts ] || return 0
  here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd -P)" || return 0
  [ "$dir" -ef "$here" ] && return 0
  # A root whose script does not read the override would gate itself instead of the branch.
  grep -q NUCLEOS_GATE_REPO_ROOT "$here/$name" 2>/dev/null || return 0
  NUCLEOS_GATE_REPO_ROOT="$(cd "$dir/.." && pwd)" || return 0
  export NUCLEOS_GATE_REPO_ROOT
  unset BASH_ENV # nothing below the trusted script is redirected again
  echo "gate: running the project root's $name against $NUCLEOS_GATE_REPO_ROOT"
  exec "$BASH" "$here/$name" "${argv[@]:i+1}"
}
gate_trusted_redirect
unset -f gate_trusted_redirect
