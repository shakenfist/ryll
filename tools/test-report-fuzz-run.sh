#!/usr/bin/env bash
# test-report-fuzz-run.sh — smoke test for tools/report-fuzz-run.sh.
#
# The marker walk decides what the nightly fuzz lane reports at all.
# Its failure mode is silence: a walk that reports nothing is
# indistinguishable, from the outside, from a nightly with nothing to
# report -- the same argument that pinned tools/report-fuzz-failure.sh
# and tools/fuzz-targets.sh with tests, and the same convention.
#
# The invariant under test is that the report job never finishes
# having reported nothing, because it only runs when the fuzz job did
# not succeed. Every case below is a marker directory fixture, and the
# assertions are about which reporter invocations happened -- so they
# cannot pass by agreeing with the walk about what a marker directory
# looks like.
#
# The reporter itself is stubbed through $REPORTER: what matters here
# is the argv the walk chooses, not the issue body, which
# tools/test-report-fuzz-failure.sh already covers. So no network, no
# GH_TOKEN and no `gh`. Runs in well under a second.
#
# Usage: tools/test-report-fuzz-run.sh
# Exit code: 0 all assertions held, 1 otherwise.

set -u

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
WALKER="$SCRIPT_DIR/report-fuzz-run.sh"

WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT

FAILURES=0
red() { printf '\033[31m%s\033[0m\n' "$*"; }
green() { printf '\033[32m%s\033[0m\n' "$*"; }

# The stub records one line of argv per invocation, and fails for any
# target named in FAIL_FOR so the "could not be reported" path can be
# driven without breaking the others.
STUB="$WORK/stub-reporter.sh"
cat > "$STUB" <<'STUB_EOF'
#!/bin/bash
echo "$*" >> "${STUB_CALLS}"
for BAD in ${FAIL_FOR:-}; do
    if [ "${1:-}" = "${BAD}" ]; then
        exit 1
    fi
done
exit 0
STUB_EOF
chmod +x "$STUB"

# A stub `gh` for the one query the walk makes, `api .../actions/runs/<id>
# --jq .created_at`. GH_CREATED_AT is what it answers with; empty means
# the query fails, which is the third case the walk has to handle.
#
# It checks the request rather than answering anything it is asked,
# because a walk that asks for the wrong thing gets a real 404 and so
# reads every cancellation as one whose age is unknown -- which reports
# every superseded dispatch. A stub that answered regardless would pass
# the tests below with the run id left out of the URL entirely.
GH_STUB="$WORK/stub-gh.sh"
cat > "$GH_STUB" <<'GH_EOF'
#!/bin/bash
echo "$*" >> "${GH_CALLS:-/dev/null}"
if [ "${1:-}" != api ]; then
    echo "stub gh: expected 'api', got '${1:-}'" >&2
    exit 1
fi
if ! [[ "${2:-}" =~ ^repos/[^/]+/[^/]+/actions/runs/[0-9]+$ ]]; then
    echo "stub gh: HTTP 404: '${2:-}' is not a run" >&2
    exit 1
fi
if [ "${3:-}" != --jq ] || [ "${4:-}" != .created_at ]; then
    echo "stub gh: expected '--jq .created_at', got '${3:-} ${4:-}'" >&2
    exit 1
fi
if [ -z "${GH_CREATED_AT:-}" ]; then
    echo "stub gh: HTTP 404" >&2
    exit 1
fi
echo "${GH_CREATED_AT}"
GH_EOF
chmod +x "$GH_STUB"

# An ISO-8601 instant the given number of hours ago, for GH_CREATED_AT.
hours_ago() {
    date -u -d "-$1 hours" +%Y-%m-%dT%H:%M:%SZ
}

CALLS=""
OUT=""
STATUS=0
SUMMARY=""

# Build a marker directory. Arguments are marker specs:
#   target:NAME   a failed fuzz target
#   fmt           a failed format check
#   ran           the target loop completed
#   info          the run marker (i.e. the artifact arrived)
markers() {
    local dir="$1"; shift
    rm -rf "$dir"
    mkdir -p "$dir"
    local spec
    for spec in "$@"; do
        case "$spec" in
            target:*)
                local name="${spec#target:}"
                echo "failed" > "$dir/$name.failed"
                echo "log for $name" > "$dir/$name.log"
                ;;
            fmt)
                mkdir -p "$dir/fmt"
                echo "misformatted" > "$dir/fmt/check.failed"
                echo "the diff" > "$dir/fmt/check.log"
                ;;
            ran) echo "fuzzed 4 target(s)" > "$dir/targets-ran.txt" ;;
            info) echo "run: https://example.invalid/run/1" > "$dir/run-info.txt" ;;
            *) red "test bug: unknown marker spec '$spec'"; exit 1 ;;
        esac
    done
}

run_walker() {
    CALLS="$WORK/calls.$RANDOM"
    : > "$CALLS"
    SUMMARY="$WORK/summary.$RANDOM"
    : > "$SUMMARY"
    GH_CALLS="$WORK/gh-calls.$RANDOM"
    : > "$GH_CALLS"
    OUT="$(REPORTER="$STUB" STUB_CALLS="$CALLS" \
        GH="$GH_STUB" GH_CALLS="$GH_CALLS" \
        GITHUB_REPOSITORY=shakenfist/ryll GITHUB_RUN_ID=424242 \
        GITHUB_STEP_SUMMARY="$SUMMARY" "$WALKER" "$@" 2>&1)"
    STATUS=$?
}

assert_asked_github() {
    local want="$1" what="$2"
    if grep -Fq -- "$want" "$GH_CALLS"; then
        green "ok: $what"
    else
        red "FAIL: $what: no gh call mentioning '$want':"
        sed 's/^/    /' "$GH_CALLS" >&2
        FAILURES=$((FAILURES + 1))
    fi
}

assert_asked_github_nothing() {
    local what="$1"
    if [ -s "$GH_CALLS" ]; then
        red "FAIL: $what: gh was called:"
        sed 's/^/    /' "$GH_CALLS" >&2
        FAILURES=$((FAILURES + 1))
    else
        green "ok: $what"
    fi
}

assert_status() {
    local want="$1" what="$2"
    if [ "$STATUS" -eq "$want" ]; then
        green "ok: $what (exit $want)"
    else
        red "FAIL: $what: expected exit $want, got $STATUS"
        red "  output: $OUT"
        FAILURES=$((FAILURES + 1))
    fi
}

# An exact-line match on the recorded argv, not a substring: `--dry-run`
# matching inside `--dry-run-something` is the kind of near miss that
# makes an assertion pass for the wrong reason.
assert_called() {
    local want="$1" what="$2"
    if grep -Fxq -- "$want" "$CALLS"; then
        green "ok: $what"
    else
        red "FAIL: $what: '$want' not among the reporter calls:"
        sed 's/^/    /' "$CALLS" >&2
        FAILURES=$((FAILURES + 1))
    fi
}

assert_not_called() {
    local want="$1" what="$2"
    if grep -Fxq -- "$want" "$CALLS"; then
        red "FAIL: $what: '$want' was among the reporter calls"
        FAILURES=$((FAILURES + 1))
    else
        green "ok: $what"
    fi
}

assert_call_count() {
    local want="$1" what="$2" got
    got="$(grep -c . "$CALLS" || true)"
    if [ "$got" -eq "$want" ]; then
        green "ok: $what ($want call(s))"
    else
        red "FAIL: $what: expected $want reporter call(s), got $got:"
        sed 's/^/    /' "$CALLS" >&2
        FAILURES=$((FAILURES + 1))
    fi
}

assert_summary_contains() {
    local needle="$1" what="$2"
    if grep -Fq -- "$needle" "$SUMMARY"; then
        green "ok: $what"
    else
        red "FAIL: $what: the step summary does not contain '$needle':"
        sed 's/^/    /' "$SUMMARY" >&2
        FAILURES=$((FAILURES + 1))
    fi
}

echo "== failing targets =="
markers "$WORK/targets" ran info target:fuzz_alpha target:fuzz_bravo
run_walker "$WORK/targets"
assert_status 0 "two failing targets report"
assert_called "fuzz_alpha $WORK/targets/fuzz_alpha.log" "the first target is reported with its log"
assert_called "fuzz_bravo $WORK/targets/fuzz_bravo.log" "the second target is reported with its log"
assert_call_count 2 "a completed loop with failures files nothing else"
assert_summary_contains "targets that failed: 2" "the summary counts the targets"

echo
echo "== the format check alone =="
markers "$WORK/fmt" ran info fmt
run_walker "$WORK/fmt"
assert_status 0 "a format failure reports"
assert_called "--fmt-failure $WORK/fmt/fmt/check.log" "the format check gets its own mode"
assert_not_called "--run-failure" "a completed loop is not called a run failure"
assert_call_count 1 "nothing else is filed"
assert_summary_contains "misformatted" "the summary names the format failure"

echo
echo "== a format failure on a night the target loop never ran =="
# The regression this file was written for. Passing targets write no
# marker, so keying the run-level branch on "no other markers" meant a
# format failure suppressed it: the formatting issue got filed and the
# fact that no target was fuzzed at all was never reported. Both have
# to be filed.
markers "$WORK/both" info fmt
run_walker "$WORK/both"
assert_status 0 "a format failure with no completed loop reports"
assert_called "--fmt-failure $WORK/both/fmt/check.log" "the format check is still filed"
assert_called "--run-failure" "the loop that never ran is filed too"
assert_call_count 2 "both, and only both"
assert_summary_contains "the target loop did not complete" \
    "the summary says the loop did not complete"

echo
echo "== a failing target on a night the loop was cut short =="
# Same shape from the other side: markers exist, so the old branch
# would have stayed quiet about the loop never finishing.
markers "$WORK/cutshort" info target:fuzz_alpha
run_walker "$WORK/cutshort"
assert_status 0 "a cut-short loop with a failing target reports"
assert_called "fuzz_alpha $WORK/cutshort/fuzz_alpha.log" "the target is still reported"
assert_called "--run-failure" "the incomplete loop is reported as well"

echo
echo "== the run died before the targets =="
markers "$WORK/early" info
run_walker "$WORK/early"
assert_status 0 "an early death reports"
assert_called "--run-failure" "an early death is a run failure"
assert_not_called "--no-artifact" "an early death is not a missing artifact"
assert_call_count 1 "exactly one issue for the run"

echo
echo "== the artifact never arrived =="
markers "$WORK/gone"
run_walker "$WORK/gone"
assert_status 0 "an empty marker directory reports"
assert_called "--no-artifact" "a missing run marker is a missing artifact"
assert_not_called "--run-failure" "a missing artifact is not called an early death"
assert_summary_contains "artifact did not arrive" "the summary says the artifact is missing"

# The download is continue-on-error, so the directory may not exist at
# all rather than merely being empty. That must report, not crash.
rm -rf "$WORK/never-made"
run_walker "$WORK/never-made"
assert_status 0 "a marker directory that does not exist reports"
assert_called "--no-artifact" "a missing directory is a missing artifact"

echo
echo "== everything passed, and the job still failed =="
# The report job only runs when the fuzz job did not succeed. A
# complete loop, no failures and clean formatting therefore means
# something outside anything the markers describe went wrong -- the
# artifact upload, say. Reporting nothing here would be the same
# silence in a different place.
markers "$WORK/clean" ran info
run_walker "$WORK/clean"
assert_status 0 "a clean marker set still reports"
assert_called "--run-failure" "a failure the markers do not explain is still filed"
assert_summary_contains "account for nothing that failed" \
    "the summary says the markers explain nothing"

echo
echo "== a reporting failure is counted, not thrown =="
markers "$WORK/reportfail" ran info target:fuzz_alpha target:fuzz_bravo
CALLS="$WORK/calls.reportfail"
: > "$CALLS"
SUMMARY="$WORK/summary.reportfail"
: > "$SUMMARY"
OUT="$(REPORTER="$STUB" STUB_CALLS="$CALLS" FAIL_FOR="fuzz_alpha" \
    GITHUB_STEP_SUMMARY="$SUMMARY" "$WALKER" "$WORK/reportfail" 2>&1)"
STATUS=$?
assert_status 1 "a reporting failure fails the job"
assert_called "fuzz_bravo $WORK/reportfail/fuzz_bravo.log" \
    "the target after the failed report is still reported"
assert_summary_contains "could not be reported: 1" "the summary counts it"

echo
echo "== the marker names the workflow and the walk both hard-code =="
# Every case above builds its fixtures from the same literals
# report-fuzz-run.sh reads, so the script and its test can agree
# perfectly while .github/workflows/fuzz.yml -- the only thing that
# ever *writes* these files -- quietly disagrees. Nothing else joins
# the two: actionlint, which the shellcheck job runs, checks the shell
# in a `run:` block but not the file names it writes, and no lane
# executes the block.
# Renaming targets-ran.txt in the workflow alone would make every
# night file --run-failure with all three suites green, which is the
# silent misdiagnosis this lane exists to close.
#
# A grep is enough to pin the seam and needs no YAML parser. The
# pre-commit hook matches the workflow as well as the scripts, so
# editing either side runs this.
WORKFLOW="$SCRIPT_DIR/../.github/workflows/fuzz.yml"

assert_workflow_writes() {
    local literal="$1"
    if grep -Fq -- "$literal" "$WORKFLOW"; then
        green "ok: the workflow still writes $literal"
    else
        red "FAIL: .github/workflows/fuzz.yml no longer mentions"
        red "      '$literal', which tools/report-fuzz-run.sh reads."
        red "      Rename it on both sides or the walk misdiagnoses."
        FAILURES=$((FAILURES + 1))
    fi
}

if [ ! -f "$WORKFLOW" ]; then
    red "FAIL: $WORKFLOW is missing; the marker contract cannot be checked"
    FAILURES=$((FAILURES + 1))
else
    # `${TARGET}` is the workflow's own text, not an expansion this
    # script wants: the literal is what grep looks for in fuzz.yml.
    # shellcheck disable=SC2016
    assert_workflow_writes 'fuzz-logs/${TARGET}.failed'
    # shellcheck disable=SC2016
    assert_workflow_writes 'fuzz-logs/${TARGET}.log'
    assert_workflow_writes 'fuzz-logs/fmt/check.failed'
    assert_workflow_writes 'fuzz-logs/fmt/check.log'
    assert_workflow_writes 'fuzz-logs/targets-ran.txt'
    assert_workflow_writes 'fuzz-logs/run-info.txt'
    # And that the walk is pointed at the directory those paths are
    # relative to. A LOG_DIR that does not match is the one way to get
    # all six literals right and still walk nothing -- which reports
    # --no-artifact every night.
    assert_workflow_writes 'tools/report-fuzz-run.sh fuzz-logs'
    # And the other half of the same seam: the cancellation decision
    # above is reachable only if the workflow hands the result over and
    # lets a cancelled fuzz job reach the job at all. Both are one line
    # in fuzz.yml, and dropping either turns every assertion above into
    # a test of unreachable code.
    # shellcheck disable=SC2016
    assert_workflow_writes 'FUZZ_RESULT: ${{ needs.fuzz.result }}'
    # The age query needs `actions: read`, and job-level permissions
    # replace the workflow's, so the report job has to grant it itself.
    # The stub gh above answers whatever the token, so nothing else
    # here notices it missing: every cancellation would read as
    # "unreadable" and file.
    if awk '/^  report:/ { in_job = 1; next }
            /^  [a-z]/ { in_job = 0 }
            in_job && /^      actions: read/ { found = 1 }
            END { exit !found }' "$WORKFLOW"; then
        green "ok: the report job's token can read the run's age"
    else
        red "FAIL: the report job in .github/workflows/fuzz.yml does not"
        red "      grant 'actions: read', so tools/report-fuzz-run.sh cannot"
        red "      read the run's age and files every cancellation."
        FAILURES=$((FAILURES + 1))
    fi
    if grep -Fq -- "needs.fuzz.result != 'cancelled'" "$WORKFLOW"; then
        red "FAIL: .github/workflows/fuzz.yml excludes a cancelled fuzz job"
        red "      from the report job again. That is #867: under one of"
        red "      GitHub's two documented readings of the 24-hour queue"
        red "      limit, a starved night then files nothing. The walk"
        red "      tells the two causes of cancellation apart instead."
        FAILURES=$((FAILURES + 1))
    else
        green "ok: a cancelled fuzz job still reaches the report job"
    fi
fi

echo
echo "== a cancellation that waited out the queue limit =="
# The lane's reason for existing: a night starved of `l` runners. The
# job never started, so there is no artifact and nothing in the
# directory -- and the run is nearly a day old.
markers "$WORK/starved"
FUZZ_RESULT=cancelled GH_CREATED_AT="$(hours_ago 23)" \
    run_walker "$WORK/starved"
assert_status 0 "a cancellation 23 hours in"
assert_called "--queue-limit" "the starved night is filed as starved"
assert_not_called "--no-artifact" "not as a lost artifact"
assert_call_count 1 "and nothing else is"
assert_summary_contains "waited out the job queue limit" \
    "the summary says the run was starved"
assert_asked_github "api repos/shakenfist/ryll/actions/runs/424242 --jq .created_at" \
    "it asked for this run's creation time"

echo
echo "== a cancellation at the threshold =="
# 20 hours is the boundary itself, and `-ge` means it reports.
markers "$WORK/boundary"
FUZZ_RESULT=cancelled GH_CREATED_AT="$(hours_ago 20)" \
    run_walker "$WORK/boundary"
assert_called "--queue-limit" "the boundary hour reports"

echo
echo "== a cancellation from a superseding dispatch =="
# A manual dispatch cancels the nightly it supersedes within minutes.
# Filing for that is the spurious issue the old condition avoided, and
# avoiding it is the only thing the old condition got right.
markers "$WORK/superseded"
FUZZ_RESULT=cancelled GH_CREATED_AT="$(hours_ago 1)" \
    run_walker "$WORK/superseded"
assert_status 0 "a cancellation one hour in"
assert_call_count 0 "nothing is filed"
assert_not_called "--no-artifact" "no starved-night issue"
assert_summary_contains "superseded rather" "the summary says why it kept quiet"

echo
echo "== a superseded run that had already found a crash =="
# The upload is `if: always()`, so a nightly cancelled part way through
# the loop still brings its markers. The supersession explains the run
# ending; it does not explain a target that failed before it.
markers "$WORK/superseded-crash" info target:fuzz_alpha fmt
FUZZ_RESULT=cancelled GH_CREATED_AT="$(hours_ago 1)" \
    run_walker "$WORK/superseded-crash"
assert_status 0 "a young cancellation with markers"
assert_called "fuzz_alpha $WORK/superseded-crash/fuzz_alpha.log" \
    "the target that failed is reported"
assert_called "--fmt-failure $WORK/superseded-crash/fmt/check.log" \
    "so is the format check"
assert_not_called "--run-failure" "the cut-short loop is not, being explained"
assert_call_count 2 "and nothing else is"

echo
echo "== a cancellation whose age cannot be read =="
# Silence is the failure this script exists to prevent, so an
# unreadable age reports rather than assumes.
markers "$WORK/unreadable"
FUZZ_RESULT=cancelled GH_CREATED_AT='' \
    run_walker "$WORK/unreadable"
assert_status 0 "a cancellation with no readable age"
assert_called "--no-artifact" "it reports anyway"
# Not --queue-limit: nothing says the run was starved.
assert_not_called "--queue-limit" "it does not claim the run was starved"
assert_summary_contains "the fuzz-logs artifact did not arrive" \
    "the summary names what it filed"
# A 403 from a token without `actions: read` and a network failure
# both land here, and only the error text tells them apart.
if [[ "$OUT" == *"could not be read (gh api failed: stub gh: HTTP 404"* ]]; then
    green "ok: the warning carries why the age could not be read"
else
    red "FAIL: the warning does not carry gh's error:"
    printf '%s\n' "$OUT" | sed 's/^/    /' >&2
    FAILURES=$((FAILURES + 1))
fi

echo
echo "== FUZZ_STARVED_HOURS moves the threshold =="
# Every case above runs at the default, so a misspelt variable name
# would pass them all. Pin the knob from both sides of it.
markers "$WORK/knob-over"
FUZZ_RESULT=cancelled FUZZ_STARVED_HOURS=1 GH_CREATED_AT="$(hours_ago 2)" \
    run_walker "$WORK/knob-over"
assert_called "--queue-limit" "two hours is starved at a one-hour threshold"
markers "$WORK/knob-under"
FUZZ_RESULT=cancelled FUZZ_STARVED_HOURS=30 GH_CREATED_AT="$(hours_ago 23)" \
    run_walker "$WORK/knob-under"
assert_call_count 0 "23 hours is young at a thirty-hour threshold"

echo
echo "== a FUZZ_STARVED_HOURS that is not a number =="
# A comparison against a non-number fails, and a failed comparison
# reads as "young" -- silence. It must fall back to the default.
markers "$WORK/knob-bad"
FUZZ_RESULT=cancelled FUZZ_STARVED_HOURS=twenty GH_CREATED_AT="$(hours_ago 23)" \
    run_walker "$WORK/knob-bad"
assert_called "--queue-limit" "a bad threshold falls back to the default, and reports"
if [[ "$OUT" == *"FUZZ_STARVED_HOURS='twenty' is not a positive whole number"* ]]; then
    green "ok: it warns about the bad threshold"
else
    red "FAIL: no warning about FUZZ_STARVED_HOURS='twenty':"
    printf '%s\n' "$OUT" | sed 's/^/    /' >&2
    FAILURES=$((FAILURES + 1))
fi
# Zero is the opposite failure: every cancellation is at least zero
# hours old, so a superseding dispatch would be filed as starved.
markers "$WORK/knob-zero"
FUZZ_RESULT=cancelled FUZZ_STARVED_HOURS=0 GH_CREATED_AT="$(hours_ago 1)" \
    run_walker "$WORK/knob-zero"
assert_call_count 0 "a zero threshold falls back, and an hour-old cancellation stays young"
if [[ "$OUT" == *"FUZZ_STARVED_HOURS='0' is not a positive whole number"* ]]; then
    green "ok: it warns about the zero threshold"
else
    red "FAIL: no warning about FUZZ_STARVED_HOURS='0':"
    printf '%s\n' "$OUT" | sed 's/^/    /' >&2
    FAILURES=$((FAILURES + 1))
fi

echo
echo "== a cancellation the walk has markers for =="
# A run cancelled past the limit that somehow did upload an artifact
# is reported from its markers like any other failure, not as a
# missing artifact: the cancellation decides whether to speak, not
# what to say.
markers "$WORK/cancelled-markers" ran info target:fuzz_alpha
FUZZ_RESULT=cancelled GH_CREATED_AT="$(hours_ago 24)" \
    run_walker "$WORK/cancelled-markers"
assert_called "fuzz_alpha $WORK/cancelled-markers/fuzz_alpha.log" \
    "the failing target is reported"
assert_not_called "--no-artifact" "not reported as a missing artifact"

echo
echo "== a created_at that does not parse =="
# The unparseable value is the only thing that explains the warning,
# so it has to survive into it.
markers "$WORK/unparsed"
FUZZ_RESULT=cancelled GH_CREATED_AT='not-a-time' \
    run_walker "$WORK/unparsed"
assert_called "--no-artifact" "it reports anyway"
if [[ "$OUT" == *"cannot parse created_at 'not-a-time'"* ]]; then
    green "ok: the warning carries the value that would not parse"
else
    red "FAIL: the warning does not carry the unparseable created_at:"
    printf '%s\n' "$OUT" | sed 's/^/    /' >&2
    FAILURES=$((FAILURES + 1))
fi

echo
echo "== a failure whose markers explain it is not interrogated =="
# No `gh` call is needed when the artifact arrived, and a broken query
# must not change what a failed night reports.
markers "$WORK/failed" ran info target:fuzz_alpha
FUZZ_RESULT=failure GH_CREATED_AT='' run_walker "$WORK/failed"
assert_status 0 "a failed fuzz job"
assert_called "fuzz_alpha $WORK/failed/fuzz_alpha.log" "reports its target"
assert_call_count 1 "and nothing else"
assert_asked_github_nothing "a failure with an artifact asks GitHub nothing"

echo
echo "== a failure that waited out the queue limit =="
# GitHub's other reading of the limit: the starved night ends as
# `failure`. It is the same night, and gets the same diagnosis.
markers "$WORK/starved-failure"
FUZZ_RESULT=failure GH_CREATED_AT="$(hours_ago 23)" \
    run_walker "$WORK/starved-failure"
assert_status 0 "a failure 23 hours in with no artifact"
assert_called "--queue-limit" "it is filed as starved"
assert_not_called "--no-artifact" "not as a lost artifact"
assert_asked_github "api repos/shakenfist/ryll/actions/runs/424242 --jq .created_at" \
    "it asked for this run's creation time"

markers "$WORK/young-failure"
FUZZ_RESULT=failure GH_CREATED_AT="$(hours_ago 1)" \
    run_walker "$WORK/young-failure"
assert_called "--no-artifact" "a young failure with no artifact is a lost artifact"
assert_not_called "--queue-limit" "and is not called starved"

markers "$WORK/unread-failure"
FUZZ_RESULT=failure GH_CREATED_AT='' run_walker "$WORK/unread-failure"
assert_called "--no-artifact" "an unreadable age leaves a failure a lost artifact"
assert_not_called "--queue-limit" "and does not claim it was starved"

echo
echo "== no result at all behaves as before =="
markers "$WORK/noresult" ran info fmt
run_walker "$WORK/noresult"
assert_called "--fmt-failure $WORK/noresult/fmt/check.log" \
    "an unset FUZZ_RESULT walks the markers"

echo
echo "== usage =="
run_walker
assert_status 2 "no arguments is a usage error"
run_walker a b
assert_status 2 "two arguments is a usage error"

echo
if [ "$FAILURES" -eq 0 ]; then
    green "test-report-fuzz-run: all assertions held."
    exit 0
fi
red "test-report-fuzz-run: $FAILURES assertion(s) failed."
exit 1
