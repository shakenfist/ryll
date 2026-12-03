#!/usr/bin/env bash
# test-check-fork-guards.sh — smoke test for tools/check-fork-guards.py.
#
# The checker exists because a missing fork guard is silent. Its own
# failure mode is the same silence one step further out: a checker that
# resolves no `runs-on`, reads no workflow or allowlists everything
# passes exactly as a clean tree does. So every case below is a workflow
# fixture in a scratch tree, and the assertions are on the exit status
# and on which job the finding names -- not on the checker agreeing with
# itself about what a workflow looks like.
#
# The real tree is checked too, last, because a fixture suite that
# passes while the repository's own workflows fail would be the same
# false green.
#
# No network, no Docker, no cargo. Needs python3 and PyYAML. Runs in
# about a second.
#
# Usage: tools/test-check-fork-guards.sh
# Exit code: 0 all assertions held, 1 otherwise.

set -u

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
CHECKER="$SCRIPT_DIR/check-fork-guards.py"
REPO_ROOT="$(cd "$SCRIPT_DIR/.." && pwd)"

WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT

FAILURES=0
red() { printf '\033[31m%s\033[0m\n' "$*"; }
green() { printf '\033[32m%s\033[0m\n' "$*"; }

GUARD="github.event.pull_request.head.repo.full_name == github.repository"

OUT=""
STATUS=0

# Each case gets its own scratch tree holding a copy of the checker,
# because the checker finds the workflows by walking up from its own
# path. A copy, not a symlink: it resolves its own path with
# os.path.abspath, which keeps the symlink's directory, and the tree
# under test must be the fixture's.
new_tree() {
    TREE="$WORK/$1"
    rm -rf "$TREE"
    mkdir -p "$TREE/tools" "$TREE/.github/workflows"
    cp "$CHECKER" "$TREE/tools/check-fork-guards.py"
}

run_checker() {
    OUT="$(cd "$TREE" && python3 -I tools/check-fork-guards.py 2>&1)"
    STATUS=$?
}

assert_status() {
    local want="$1" what="$2"
    if [ "$STATUS" -eq "$want" ]; then
        green "ok: $what (exit $want)"
    else
        red "FAIL: $what: expected exit $want, got $STATUS"
        printf '%s\n' "$OUT"
        FAILURES=$((FAILURES + 1))
    fi
}

assert_mentions() {
    local want="$1" what="$2"
    if printf '%s' "$OUT" | grep -qF -- "$want"; then
        green "ok: $what"
    else
        red "FAIL: $what: output does not mention '$want'"
        printf '%s\n' "$OUT"
        FAILURES=$((FAILURES + 1))
    fi
}

# A self-hosted job on a pull request, with the guard. The baseline: if
# this does not pass, nothing below means anything.
new_tree guarded
cat > "$TREE/.github/workflows/w.yml" <<EOF
name: W
on:
  pull_request:
jobs:
  lint:
    runs-on: [self-hosted, vm, debian-13, s]
    if: >-
      github.event_name != 'pull_request'
      || ${GUARD}
    steps:
      - run: make lint
EOF
run_checker
assert_status 0 "a guarded self-hosted job passes"
assert_mentions "1 guarded self-hosted jobs" "it says how many it verified"

# The same job with the guard removed. This is the case the whole script
# exists for.
new_tree unguarded
cat > "$TREE/.github/workflows/w.yml" <<'EOF'
name: W
on:
  pull_request:
jobs:
  lint:
    runs-on: [self-hosted, vm, debian-13, s]
    steps:
      - run: make lint
EOF
run_checker
assert_status 1 "an unguarded self-hosted job fails"
assert_mentions "job lint" "the finding names the job"

# An `if:` that is present but tests something else. A guard check that
# only looked for the presence of `if:` would pass this.
new_tree wrong_if
cat > "$TREE/.github/workflows/w.yml" <<'EOF'
name: W
on:
  pull_request:
jobs:
  lint:
    runs-on: [self-hosted, vm, debian-13, s]
    if: github.event_name != 'merge_group'
    steps:
      - run: make lint
EOF
run_checker
assert_status 1 "an if: that is not the guard fails"

# The guard broken across lines by a block scalar, which is how
# mermaid-lint.yml and ci.yml's gates write theirs. A substring test on
# the raw file would pass this and one on the unnormalised YAML string
# would not, so it pins the whitespace normalisation.
new_tree folded
cat > "$TREE/.github/workflows/w.yml" <<'EOF'
name: W
on:
  pull_request:
jobs:
  lint:
    runs-on: [self-hosted, vm, debian-13, s]
    if: |
      github.event_name != 'pull_request' ||
      github.event.pull_request.head.repo.full_name ==
        github.repository
    steps:
      - run: make lint
EOF
run_checker
assert_status 0 "a guard wrapped mid-expression still matches"

# A GitHub-hosted job needs no guard: a fork's code runs on a runner
# GitHub discards, holding none of the fleet's secrets.
new_tree hosted
cat > "$TREE/.github/workflows/w.yml" <<'EOF'
name: W
on:
  pull_request:
jobs:
  build:
    runs-on: ubuntu-latest
    steps:
      - run: make build
  matrixed:
    strategy:
      matrix:
        include:
          - os: windows-latest
          - os: macos-latest
    runs-on: ${{ matrix.os }}
    steps:
      - run: make build
EOF
run_checker
assert_status 1 "a tree with no self-hosted job at all is not silently clean"
assert_mentions "verified nothing" "it says it verified nothing"

# A matrix whose values *are* self-hosted still needs the guard, so the
# resolution has to look at the values and not just at the expression.
new_tree matrix_selfhosted
cat > "$TREE/.github/workflows/w.yml" <<'EOF'
name: W
on:
  pull_request:
jobs:
  build:
    strategy:
      matrix:
        include:
          - runner: ubuntu-latest
          - runner: self-hosted
    runs-on: ${{ matrix.runner }}
    steps:
      - run: make build
EOF
run_checker
assert_status 1 "a matrix that resolves to self-hosted needs the guard"
assert_mentions "job build" "the finding names the matrixed job"

# A runs-on the checker cannot resolve is a failure, not a pass. The
# permissive reading is how this class of check comes to verify nothing.
new_tree unresolvable
cat > "$TREE/.github/workflows/w.yml" <<'EOF'
name: W
on:
  pull_request:
jobs:
  build:
    runs-on: ${{ vars.RUNNER }}
    steps:
      - run: make build
EOF
run_checker
assert_status 1 "an unresolvable runs-on fails"
assert_mentions "cannot resolve" "the finding says it could not resolve it"

# pull_request_target runs with the base branch's secrets against the
# fork's code, and the guard's own `event_name != 'pull_request'` arm
# would permit it. Refused outright, guard or no guard.
new_tree pr_target
cat > "$TREE/.github/workflows/w.yml" <<EOF
name: W
on:
  pull_request_target:
jobs:
  lint:
    runs-on: [self-hosted, vm, debian-13, s]
    if: ${GUARD}
    steps:
      - run: make lint
EOF
run_checker
assert_status 1 "pull_request_target is refused"
assert_mentions "pull_request_target" "the finding names the trigger"

# A workflow that cannot run on a pull request at all is out of scope:
# a fork cannot start it.
new_tree not_pr
cat > "$TREE/.github/workflows/w.yml" <<'EOF'
name: W
on:
  schedule:
    - cron: '0 0 * * *'
  workflow_dispatch:
jobs:
  nightly:
    runs-on: [self-hosted, vm, debian-13, s]
    steps:
      - run: make test
EOF
run_checker
assert_status 1 "a schedule-only workflow leaves nothing verified"
assert_mentions "verified nothing" "and says so rather than passing"

# No workflows at all. A checker pointed at the wrong tree reads zero
# files, finds zero findings and passes; this is that case.
new_tree empty
run_checker
assert_status 1 "a tree with no workflows fails"
assert_mentions "no workflow files found" "and says there were none"

# The allowlist is keyed by file and job name, so it cannot be reached
# from a fixture under another name: a job called `gitleaks` in w.yml is
# still checked.
new_tree allowlist_by_name
cat > "$TREE/.github/workflows/w.yml" <<'EOF'
name: W
on:
  pull_request:
jobs:
  gitleaks:
    runs-on: [self-hosted, vm, debian-13, s]
    steps:
      - run: gitleaks detect
EOF
run_checker
assert_status 1 "the allowlist does not key on the job name alone"

# And the real tree, which must be clean.
OUT="$(cd "$REPO_ROOT" && python3 -I tools/check-fork-guards.py 2>&1)"
STATUS=$?
assert_status 0 "the repository's own workflows are clean"

echo
if [ "$FAILURES" -eq 0 ]; then
    green "check-fork-guards: all assertions held"
    exit 0
fi
red "check-fork-guards: $FAILURES assertion(s) failed"
exit 1
