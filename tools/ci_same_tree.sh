#!/usr/bin/env bash
# Same-tree skip for the merge queue: when main has not moved since a PR was
# pushed, the queue's merge commit holds exactly the files the PR run already
# tested, so ci.yml's jobs can be skipped (a job skipped by its `if:`
# satisfies a required check).
#
# Usage:
#   tools/ci_same_tree.sh diff <commit>
#       exit 0 iff <commit> is a merge whose second parent (the PR head)
#       already contains the first (main) and has the same tree; prints it.
#   tools/ci_same_tree.sh ci
#       reads EVENT, HEAD, REPO and GH_TOKEN from the environment and writes
#       `tested=true` or `tested=false` to $GITHUB_OUTPUT: true only for a
#       merge_group commit as above whose PR head's latest CI run succeeded.
#       It fails open: anything unexpected is `false`, a full run.
#
# Push runs to main are not skipped: they save the build caches that PR runs
# restore from.
set -euo pipefail

same_tree() {
  local commit=$1 main head extra
  # Exactly two parents.
  read -r main head extra <<<"$(git rev-list --parents -n 1 "$commit" 2>/dev/null | cut -s -d' ' -f2-)"
  [ -n "${head:-}" ] && [ -z "${extra:-}" ] || return 1
  git merge-base --is-ancestor "$main" "$head" 2>/dev/null || return 1
  [ "$(git rev-parse "$commit^{tree}")" = "$(git rev-parse "$head^{tree}")" ] || return 1
  echo "$head"
}

emit() {
  echo "ci_same_tree: tested=$1 ($2)"
  if [ -n "${GITHUB_OUTPUT:-}" ]; then
    echo "tested=$1" >> "$GITHUB_OUTPUT"
  fi
}

case "${1:-}" in
  diff)
    same_tree "${2:?commit}"
    ;;
  ci)
    if [ "${EVENT:-}" != "merge_group" ]; then
      emit false "event ${EVENT:-unset} always runs in full"; exit 0
    fi
    if ! head=$(same_tree "${HEAD:-}"); then
      emit false "the merge commit is not the tree of an up-to-date PR head"; exit 0
    fi
    # Newest first; a failed, cancelled or still running one is a full run.
    conclusion=$(gh api "repos/$REPO/actions/workflows/ci.yml/runs?head_sha=$head&event=pull_request" \
      --jq '.workflow_runs[0].conclusion') || conclusion=unknown
    if [ "$conclusion" != "success" ]; then
      emit false "CI on ${head:0:8} concluded '$conclusion'"; exit 0
    fi
    emit true "same tree as ${head:0:8}, which passed CI"
    ;;
  *)
    echo "usage: $0 diff <commit> | ci" >&2
    exit 2
    ;;
esac
