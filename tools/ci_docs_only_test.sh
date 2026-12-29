#!/usr/bin/env bash
# Tests for tools/ci_docs_only.sh, over a throwaway repository.
set -euo pipefail

script="$(cd "$(dirname "$0")" && pwd)/ci_docs_only.sh"
repo=$(mktemp -d)
trap 'rm -rf "$repo"' EXIT
cd "$repo"
git init -q
git config user.name test
git config user.email test@example.invalid
git config commit.gpgsign false
git config core.hooksPath /dev/null

mkdir -p src tests .openspec/adr
echo code > src/lib.rs
echo docs > README.md
echo api > tests/public_api.md
git add -A
git commit -qm base
base=$(git rev-parse HEAD)
failed=0

# check <name> <expected: docs|full> <command that edits the tree>
check() {
  local name=$1 want=$2 got=full
  git checkout -qf "$base"
  eval "$3"
  git add -A
  git commit -qm "$name" --allow-empty
  if "$script" diff "$base" HEAD; then got=docs; fi
  if [ "$got" != "$want" ]; then
    echo "FAIL $name: want $want, got $got" >&2
    failed=1
  fi
}

check readme           docs 'echo more >> README.md'
check adr              docs 'echo adr > .openspec/adr/0001.md'
check changelog        docs 'echo log > CHANGELOG.md'
check source           full 'echo more >> src/lib.rs'
check mixed            full 'echo more >> README.md; echo more >> src/lib.rs'
check api-snapshot     full 'echo more >> tests/public_api.md'
check other-markdown   full 'echo x > src/notes.md'
check lookalike        full 'echo x > src/README.md'
check renamed-to-docs  full 'mkdir -p .openspec; git mv src/lib.rs .openspec/lib.rs'
check deleted-source   full 'git rm -q src/lib.rs'
check empty            full 'true'

if "$script" diff 0000000000000000000000000000000000000000 HEAD; then
  echo "FAIL unknown-base: want full, got docs" >&2
  failed=1
fi

[ "$failed" -eq 0 ] && echo "ci_docs_only_test: ok"
exit "$failed"
