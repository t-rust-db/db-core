#!/usr/bin/env bash
# Docs-only skip for CI: a change that touches only documentation cannot
# change the result of any job, so ci.yml's `changes` job runs this and the
# other jobs are skipped by their `if:` (a job skipped that way satisfies a
# required check, so the merge queue does not stall; a workflow skipped by
# `paths-ignore` never reports and would).
#
# Usage:
#   tools/ci_docs_only.sh diff <base> <head>
#       exit 0 iff base...head changes documentation files only.
#   tools/ci_docs_only.sh ci
#       reads BASE and HEAD from the environment and writes
#       `docs_only=true` or `docs_only=false` to $GITHUB_OUTPUT. It fails
#       open: no BASE/HEAD or an unknown commit is `false`, a full run.
#
# The list is an allow-list on purpose. `*.md` would be wrong:
# tests/public_api.md is a committed snapshot that CI checks against the code.
set -euo pipefail

DOCS='^(\.openspec/.*|README\.md|CHANGELOG\.md)$'

docs_only() {
  local base=$1 head=$2 files
  git cat-file -e "$base^{commit}" 2>/dev/null || return 1
  git cat-file -e "$head^{commit}" 2>/dev/null || return 1
  # --no-renames: a source file renamed to a docs path must show its old path.
  files=$(git -c core.quotePath=true diff --no-renames --name-only "$base...$head") || return 1
  # An empty diff is not a docs change: run in full.
  [ -n "$files" ] || return 1
  ! grep -qvE "$DOCS" <<<"$files"
}

case "${1:-}" in
  diff)
    docs_only "${2:?base}" "${3:?head}"
    ;;
  ci)
    result=false
    if [ -n "${BASE:-}" ] && [ -n "${HEAD:-}" ] && docs_only "$BASE" "$HEAD"; then
      result=true
    fi
    echo "ci_docs_only: docs_only=$result"
    if [ -n "${GITHUB_OUTPUT:-}" ]; then
      echo "docs_only=$result" >> "$GITHUB_OUTPUT"
    fi
    ;;
  *)
    echo "usage: $0 diff <base> <head> | ci" >&2
    exit 2
    ;;
esac
