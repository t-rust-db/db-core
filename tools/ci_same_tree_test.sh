#!/usr/bin/env bash
# Tests for tools/ci_same_tree.sh, over a throwaway repository.
set -euo pipefail

script="$(cd "$(dirname "$0")" && pwd)/ci_same_tree.sh"
repo=$(mktemp -d)
trap 'rm -rf "$repo"' EXIT
cd "$repo"
git init -q -b main
git config user.name test
git config user.email test@example.invalid
git config commit.gpgsign false
git config core.hooksPath /dev/null

failed=0
commit() {
  echo "$1" > "$1"
  git add -A
  git commit -qm "$1"
}
# check <name> <expected: same|full> <commit>
check() {
  local got=full
  if "$script" diff "$3" >/dev/null; then got=same; fi
  if [ "$got" != "$2" ]; then
    echo "FAIL $1: want $2, got $got" >&2
    failed=1
  fi
}

commit base
git checkout -qb pr
commit change
git checkout -qb queue main
git merge -q --no-ff -m merge pr
check up-to-date same HEAD
check not-a-merge full pr

git checkout -q main
commit moved
git checkout -qb queue2
git merge -q --no-ff -m merge pr
check main-moved full HEAD
check unknown-commit full 0000000000000000000000000000000000000000

[ "$failed" -eq 0 ] && echo "ci_same_tree_test: ok"
exit "$failed"
