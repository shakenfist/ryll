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

# The finding for a self-hosted job with no guard, named job and all,
# rather than any finding that happens to mention the same job. Asking
# only for "job build" is satisfied by "job build has a runs-on this
# check cannot resolve" too, so a resolution bug would read as the
# missing guard the case was written to catch -- and the exit code
# cannot tell them apart either, because the "verified nothing" rule
# makes a tree whose only job resolved wrongly exit 1 as well. Mutation
# testing is what found that: dropping the plain matrix form left every
# assertion in the matrix cases green.
assert_unguarded() {
    local job="$1" what="$2"
    assert_mentions "job ${job} runs on " "$what"
    assert_mentions "without a fork guard" "$what, as a missing guard"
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
# A substring, not the whole count-and-noun: the exact wording is the
# line a human reads, and pinning it here made a pluralisation wart
# load-bearing.
assert_mentions "guarded self-hosted job" "it says how many it verified"
assert_mentions "1 guarded" "the count is right"
# This tree holds none of the workflow files ALLOWED names, so nothing
# in it is exempt. Asserting the matched count here rather than the
# table size is the only place the difference is visible: in a tree
# that does name them, a run that passes has matched every entry,
# because an unmatched one is a finding.
assert_mentions "0 of " "it reports how many allowlist entries matched"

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
assert_unguarded lint "the finding names the job"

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
assert_unguarded build "the finding names the matrixed job"

# The same in the plain form, where the matrix key carries the list
# itself rather than one value per `include:` entry. Both reach the
# same resolution, and nothing exercised this one.
new_tree matrix_plain
cat > "$TREE/.github/workflows/w.yml" <<'EOF'
name: W
on:
  pull_request:
jobs:
  build:
    strategy:
      matrix:
        runner: [ubuntu-latest, self-hosted]
    runs-on: ${{ matrix.runner }}
    steps:
      - run: make build
EOF
run_checker
assert_status 1 "a plain matrix list resolving to self-hosted needs the guard"
assert_unguarded build "the finding names the matrixed job"

# A matrix value that is itself a list of labels -- release.yml's
# shape. Stringifying the list rather than flattening it yields labels
# like "['self-hosted'", which match nothing, so the job would read as
# GitHub-hosted and be exempted in the one direction this never takes.
new_tree matrix_list_value
cat > "$TREE/.github/workflows/w.yml" <<'EOF'
name: W
on:
  pull_request:
jobs:
  build:
    strategy:
      matrix:
        include:
          - runner: [self-hosted, vm, debian-13, s]
    runs-on: ${{ matrix.runner }}
    steps:
      - run: make build
EOF
run_checker
assert_status 1 "a matrix value that is a list of labels is still self-hosted"
assert_unguarded build "the finding names the job"
assert_mentions "'self-hosted', 'vm', 'debian-13', 's'" "the finding names the flattened labels"

# And the same shape with the guard, so the case above is failing on
# the missing guard rather than on the list resolution itself.
new_tree matrix_list_value_guarded
cat > "$TREE/.github/workflows/w.yml" <<EOF
name: W
on:
  pull_request:
jobs:
  build:
    strategy:
      matrix:
        include:
          - runner: [self-hosted, vm, debian-13, s]
    runs-on: \${{ matrix.runner }}
    if: >-
      github.event_name != 'pull_request'
      || ${GUARD}
    steps:
      - run: make build
EOF
run_checker
assert_status 0 "a guarded job with a list-valued matrix runner passes"

# An empty runs-on matches no runner, so the job is broken rather than
# GitHub-hosted. Reading it as GitHub-hosted would exempt it.
new_tree runs_on_empty
cat > "$TREE/.github/workflows/w.yml" <<'EOF'
name: W
on:
  pull_request:
jobs:
  build:
    runs-on: []
    steps:
      - run: make build
EOF
run_checker
assert_status 1 "an empty runs-on is unresolvable, not hosted"
assert_mentions "cannot resolve" "the finding says it could not resolve it"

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

# A bound lane's `runs-on` carries a per-job binding token built from
# ${{ github.run_id }} beside the labels that pick the pool. GitHub ANDs
# the labels in `runs-on`, so a token nothing here can resolve only
# narrows which runners match -- it cannot move the job off the
# self-hosted pool its other labels name. Reading the whole list as
# unresolvable would hide a missing guard behind a "cannot resolve"
# finding, which the exit code cannot tell apart, so this asserts the
# missing-guard finding by name.
new_tree bound_token
cat > "$TREE/.github/workflows/w.yml" <<'EOF'
name: W
on:
  pull_request:
jobs:
  bound:
    runs-on:
      - self-hosted
      - bound-debian-13-docker
      - bound-l
      - "bind-${{ github.run_id }}-${{ github.run_attempt }}-bound"
    steps:
      - run: make build
EOF
run_checker
assert_status 1 "an unresolvable token beside a self-hosted label still needs the guard"
assert_unguarded bound "the finding names the bound job"

# And the other direction, which is the one that must stay strict: when
# nothing in the list resolves to a label this script knows as
# self-hosted, an expression it cannot read may be naming one. The
# narrowing argument above says nothing about that case, so it is
# unresolvable exactly as before.
new_tree bound_token_hosted
cat > "$TREE/.github/workflows/w.yml" <<'EOF'
name: W
on:
  pull_request:
jobs:
  build:
    runs-on:
      - ubuntu-latest
      - "pool-${{ github.run_id }}"
    steps:
      - run: make build
EOF
run_checker
assert_status 1 "an unresolvable token beside no self-hosted label is still unresolvable"
assert_mentions "cannot resolve" "the finding says it could not resolve it"

# One self-hosted label among labels this script does not know is enough:
# a runner carrying all of them is a self-hosted runner, whatever the
# rest of the list says. Written because asking that *every* resolved
# label be self-hosted passes both cases above and still exempts this
# one, and because a self-hosted pool gaining a label nobody has added
# to SELF_HOSTED_LABELS yet is the realistic way to arrive here.
new_tree bound_token_mixed
cat > "$TREE/.github/workflows/w.yml" <<'EOF'
name: W
on:
  pull_request:
jobs:
  build:
    runs-on:
      - self-hosted
      - gpu-a100
      - "bind-${{ github.run_id }}-build"
    steps:
      - run: make build
EOF
run_checker
assert_status 1 "one self-hosted label among unknown ones still needs the guard"
assert_unguarded build "the finding names the mixed-label job"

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

# GitHub matches a runner on any subset of its labels, so `self-hosted`
# need not appear in runs-on at all. A check that looked for that
# literal label would read this fleet's own label set as GitHub-hosted
# and exempt the job.
new_tree bare_labels
cat > "$TREE/.github/workflows/w.yml" <<'EOF'
name: W
on:
  pull_request:
jobs:
  lint:
    runs-on: [vm, debian-13, s]
    steps:
      - run: make lint
EOF
run_checker
assert_status 1 "runs-on without the self-hosted label is still self-hosted"
assert_unguarded lint "the finding names the job"

# The group form with no labels. A runner group's membership lives in
# the organisation's settings, not in this tree, so it may hold
# self-hosted runners and cannot be read as GitHub-hosted.
new_tree runs_on_group
cat > "$TREE/.github/workflows/w.yml" <<'EOF'
name: W
on:
  pull_request:
jobs:
  lint:
    runs-on:
      group: ryll-runners
    steps:
      - run: make lint
EOF
run_checker
assert_status 1 "a runs-on group with no labels is unresolvable, not hosted"
assert_mentions "cannot resolve" "the finding says it could not resolve it"

# The group form that does carry labels is resolved from those.
new_tree runs_on_group_labels
cat > "$TREE/.github/workflows/w.yml" <<'EOF'
name: W
on:
  pull_request:
jobs:
  lint:
    runs-on:
      group: ryll-runners
      labels: [vm, debian-13, s]
    steps:
      - run: make lint
EOF
run_checker
assert_status 1 "a runs-on group's labels decide whether it is self-hosted"
assert_unguarded lint "the finding names the job"

# The guard written with its operands the other way round. `==` is
# symmetric, so rejecting this would be a false failure a contributor
# would have to guess at.
new_tree guard_reversed
cat > "$TREE/.github/workflows/w.yml" <<'EOF'
name: W
on:
  pull_request:
jobs:
  lint:
    runs-on: [self-hosted, vm, debian-13, s]
    if: >-
      github.event_name != 'pull_request'
      || github.repository == github.event.pull_request.head.repo.full_name
    steps:
      - run: make lint
EOF
run_checker
assert_status 0 "the guard is accepted in either operand order"

# `on:` as a bare string and as a list. triggers() handles both, and a
# workflow written either way is as reachable from a fork as the
# mapping form is.
new_tree on_string
cat > "$TREE/.github/workflows/w.yml" <<'EOF'
name: W
on: pull_request
jobs:
  lint:
    runs-on: [self-hosted, vm, debian-13, s]
    steps:
      - run: make lint
EOF
run_checker
assert_status 1 "a string-form on: is in scope"
assert_unguarded lint "the finding names the job"

new_tree on_list
cat > "$TREE/.github/workflows/w.yml" <<'EOF'
name: W
on: [pull_request, push]
jobs:
  lint:
    runs-on: [self-hosted, vm, debian-13, s]
    steps:
      - run: make lint
EOF
run_checker
assert_status 1 "a list-form on: is in scope"
assert_unguarded lint "the finding names the job"

# A cross-repository reusable-workflow call. The runner is named in the
# other repository, which this check cannot read, so the permissive
# reading -- no runs-on, therefore nothing to guard -- would exempt the
# job silently. ci.yml's automated_reviewer is exactly this shape.
new_tree remote_uses
cat > "$TREE/.github/workflows/w.yml" <<'EOF'
name: W
on:
  pull_request:
jobs:
  review:
    uses: other/repo/.github/workflows/review.yml@main
EOF
run_checker
assert_status 1 "a cross-repository uses: is not silently exempt"
assert_mentions "another repository" "the finding says why it cannot tell"
assert_mentions "job review" "the finding names the job"

new_tree remote_uses_guarded
cat > "$TREE/.github/workflows/w.yml" <<EOF
name: W
on:
  pull_request:
jobs:
  review:
    uses: other/repo/.github/workflows/review.yml@main
    if: >-
      github.event_name != 'pull_request'
      || ${GUARD}
EOF
run_checker
assert_status 0 "a guarded cross-repository uses: passes"

# A local reusable workflow. Checking every workflow_call workflow in
# the tree is what covers this, so the caller needs no guard of its own
# and the callee's jobs are examined on their merits.
new_tree local_uses
cat > "$TREE/.github/workflows/w.yml" <<'EOF'
name: W
on:
  pull_request:
jobs:
  call:
    uses: ./.github/workflows/called.yml
EOF
cat > "$TREE/.github/workflows/called.yml" <<EOF
name: Called
on:
  workflow_call:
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
assert_status 0 "a local reusable workflow's guarded job passes"

new_tree local_uses_unguarded
cat > "$TREE/.github/workflows/w.yml" <<'EOF'
name: W
on:
  pull_request:
jobs:
  call:
    uses: ./.github/workflows/called.yml
EOF
cat > "$TREE/.github/workflows/called.yml" <<'EOF'
name: Called
on:
  workflow_call:
jobs:
  lint:
    runs-on: [self-hosted, vm, debian-13, s]
    steps:
      - run: make lint
EOF
run_checker
assert_status 1 "a self-hosted job moved into a workflow_call workflow is found"
assert_mentions "called.yml: job lint" "the finding names the called workflow's job"

new_tree local_uses_missing
cat > "$TREE/.github/workflows/w.yml" <<'EOF'
name: W
on:
  pull_request:
jobs:
  call:
    uses: ./.github/workflows/nowhere.yml
EOF
run_checker
assert_status 1 "a local uses: naming no workflow in the tree fails"
assert_mentions "cannot tell what runners" "the finding says what it could not read"

# A local callee that is in the tree but does not declare
# workflow_call. Treating "it is in .github/workflows" as "it is
# checked directly" would skip the caller while the scope test above
# skips the callee, leaving its self-hosted job examined by nothing.
new_tree local_uses_not_callable
cat > "$TREE/.github/workflows/w.yml" <<'EOF'
name: W
on:
  pull_request:
jobs:
  call:
    uses: ./.github/workflows/called.yml
EOF
cat > "$TREE/.github/workflows/called.yml" <<'EOF'
name: Called
on:
  workflow_dispatch:
jobs:
  lint:
    runs-on: [self-hosted, vm, debian-13, s]
    steps:
      - run: make lint
EOF
run_checker
assert_status 1 "a local callee that does not declare workflow_call fails"
assert_mentions "does not declare workflow_call" "the finding says why it is not in scope"

# A runner label actionlint has been taught about and this script has
# not. The two lists are kept separately on purpose -- a pull request
# can edit actionlint.yaml, and wave0-scan.sh runs the base branch's
# checker against the pull request's tree -- so what stops them
# drifting has to be a finding.
new_tree label_drift
cat > "$TREE/.github/actionlint.yaml" <<'EOF'
self-hosted-runner:
  labels:
    - vm
    - gpu-box
EOF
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
assert_status 1 "a runner label actionlint knows and the script does not fails"
assert_mentions "gpu-box" "the finding names the label"
assert_mentions "SELF_HOSTED_LABELS" "and says where to add it"

# The allowlist resolving in full: every ALLOWED entry matched by an
# unguarded self-hosted job of that name, plus one guarded job so the
# "verified nothing" rule is not what is being tested. Without this the
# ALLOWED lookup is pinned only by the real tree.
allowlist_tree() {
    cat > "$TREE/.github/workflows/ci.yml" <<EOF
name: CI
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
  gitleaks:
    runs-on: [self-hosted, vm, debian-13, s]
    steps:
      - run: gitleaks detect
  can_see_status:
    runs-on: [self-hosted, static]
    steps:
      - run: jq .
  can_enqueue:
    runs-on: [self-hosted, static]
    steps:
      - run: jq .
  can_merge:
    runs-on: [self-hosted, static]
    steps:
      - run: jq .
  automated_reviewer:
    uses: shakenfist/actions/.github/workflows/pr-auto-review.yml@main
EOF
    if [ "${1:-with-check-paths}" = "with-check-paths" ]; then
        cat >> "$TREE/.github/workflows/ci.yml" <<'EOF'
  check_paths:
    runs-on: [self-hosted, static]
    steps:
      - run: true
EOF
    fi
}

new_tree allowlist_full
allowlist_tree
cat > "$TREE/.github/workflows/codeql-analysis.yml" <<'EOF'
name: CodeQL
on:
  pull_request:
jobs:
  check_paths:
    runs-on: [self-hosted, static]
    steps:
      - run: true
EOF
run_checker
assert_status 0 "every allowlist entry resolving is clean"
# This couples to ALLOWED's size on purpose: an eighth entry fails here
# until allowlist_tree() above grows a job that matches it. Adding to
# the allowlist is a security decision, so it should cost a test edit.
# If this is what failed, it is the ratchet firing, not an off-by-one.
assert_mentions "7 of 7 allowlist entries matched" "it reports what matched, not the table size"

# The same tree with ci.yml's check_paths removed. A dead entry exempts
# nothing, so this is hygiene -- but an allowlist nobody is forced to
# prune stops reading like the security decision it is, which is the
# same silence one level out.
new_tree allowlist_stale
allowlist_tree without-check-paths
cat > "$TREE/.github/workflows/codeql-analysis.yml" <<'EOF'
name: CodeQL
on:
  pull_request:
jobs:
  check_paths:
    runs-on: [self-hosted, static]
    steps:
      - run: true
EOF
run_checker
assert_status 1 "an allowlist entry matching no job fails"
assert_mentions "(ci.yml, check_paths) matches no self-hosted job" "the finding names the entry"

# And an entry whose workflow file has gone entirely.
new_tree allowlist_missing_file
allowlist_tree
run_checker
assert_status 1 "an allowlist entry naming a missing workflow file fails"
assert_mentions "codeql-analysis.yml" "the finding names the file"
assert_mentions "not in .github/workflows" "and says it is not there"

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
