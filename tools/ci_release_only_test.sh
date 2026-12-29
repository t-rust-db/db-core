#!/usr/bin/env bash
# Tests for tools/ci_release_only.sh's `ci` mode, over a throwaway repository
# and a stand-in `gh` that reports $CHECKS as the job's conclusions.
set -euo pipefail

script="$(cd "$(dirname "$0")" && pwd)/ci_release_only.sh"
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
mkdir "$tmp/bin" "$tmp/repo"
printf '#!/usr/bin/env bash\nprintf "%%s\\n" $CHECKS\n' > "$tmp/bin/gh"
chmod +x "$tmp/bin/gh"
cd "$tmp/repo"
git init -q -b main
git config user.name test
git config user.email test@example.invalid
git config commit.gpgsign false
git config core.hooksPath /dev/null
git remote add origin "$tmp/repo"

commit() {
  git add -A
  git commit -qm "$1"
  git rev-parse HEAD
}
echo 'version = "1.0.0"' > Cargo.toml
base=$(commit base)
echo 'version = "1.1.0"' > Cargo.toml
echo log > CHANGELOG.md
release=$(commit release)
echo code > code
code=$(commit code)

failed=0
# check <name> <want: true|false> <before> <base> <head> <conclusions>
check() {
  local got
  got=$(PATH="$tmp/bin:$PATH" EVENT=pull_request BEFORE=$3 BASE=$4 HEAD=$5 \
    REPO=o/r CHECKS=$6 "$script" ci Test)
  if [[ $got != *"skip=$2 "* ]]; then
    echo "FAIL $1: want $2, got $got" >&2
    failed=1
  fi
}

check new-release-pr       true  ""          "$base" "$release" success
check queue-skip-beside    true  ""          "$base" "$release" "skipped success"
check only-skipped         false ""          "$base" "$release" skipped
check base-failed          false ""          "$base" "$release" "success failure"
check new-code-pr          false ""          "$base" "$code"    success
check release-push         true  "$base"     ""      "$release" success
check code-push            false "$release"  "$base" "$code"    success

[ "$failed" -eq 0 ] && echo "ci_release_only_test: ok"
exit "$failed"
