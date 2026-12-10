#!/bin/bash
#
# Walk the marker files the nightly fuzz job left behind and report
# every failure they describe, plus any failure they do not.
#
# This is the part of the nightly fuzz lane that decides *what* gets
# reported; tools/report-fuzz-failure.sh decides what an issue says.
# It lives in a script for the same reason its two siblings do:
# nothing in this repository *tests* a workflow `run:` block --
# actionlint, which the shellcheck job runs, lints the shell in one,
# but no lane executes it -- and this block's failure mode is
# silence. A
# report job that walks the markers wrongly is indistinguishable, from
# the outside, from a nightly with nothing to report. See
# tools/test-report-fuzz-run.sh.
#
# The invariant it exists to hold: the report job only runs when the
# fuzz job did not succeed, so it must never finish having reported
# nothing. Three kinds of evidence, in the order they are trusted:
#
#   LOG_DIR/<target>.failed   one fuzz target failed to build or
#                             smoke-run. Reported per target.
#   LOG_DIR/fmt/check.failed  `make fuzz-fmt-check` failed. Its own
#                             mode and its own issue title; it lives
#                             in a subdirectory so the target glob
#                             cannot mistake it for a target.
#   LOG_DIR/targets-ran.txt   written by the fuzz job *after* the
#                             target loop completes.
#
# The last of those is the one that makes the invariant hold. A
# passing target writes no marker, so an empty marker set is ambiguous
# between "every target passed" and "the target loop never ran" -- and
# the loop does abort, with `exit 1`, when tools/fuzz-targets.sh
# rejects the manifest. Keying the run-level branch on the absence of
# a positive completion marker says which of those happened directly,
# rather than inferring it from the absence of other markers, which is
# a signal any second failure on the same night can mask.
#
# Usage:
#   tools/report-fuzz-run.sh LOG_DIR
#
# Inputs (environment):
#   GH_TOKEN     (required) for `gh`, via the reporter.
#   WORKFLOW_URL (optional) run URL, passed through to the reporter.
#   REPORTER     (optional) the reporter command, for tests to stub.
#   GITHUB_STEP_SUMMARY (optional) step summary file to append to.
#   FUZZ_RESULT  (optional) the fuzz job's `result`. When it is
#                `cancelled` the walk first decides whether the run
#                itself is worth an issue; see below. Otherwise the
#                run's age is read only when no artifact arrived.
#   GH           (optional) the `gh` command, for tests to stub.
#   FUZZ_STARVED_HOURS (optional) the age, in hours, past which a
#                run is read as the queue limit. Default 20.
#   GITHUB_REPOSITORY, GITHUB_RUN_ID (from the runner) name the run
#                whose age is read.
#
# GitHub documents a job held past the 24-hour queue limit as *failed*
# on one page and *cancelled* on another, so the lane cannot rest on
# either reading; it asks instead whether this run was starved, which
# it can observe from the run's age:
#
#   * a run nearly a day old with no artifact was waiting for a runner
#     that never came, whichever of the two results it ended with: the
#     job never started, so it uploaded nothing. It is filed as
#     --queue-limit, whose body points at the runner pool rather than
#     at the artifact steps;
#   * a run cancelled while it is young was superseded by a manual
#     dispatch -- the fuzz job's cancel-in-progress is true for
#     workflow_dispatch alone, so that is the only cancellation this
#     lane produces deliberately -- or stopped by hand. Both are
#     explained, so the run-level issue is not filed. The markers are
#     still walked: a target that had already failed before the
#     cancellation is a real failure, and an `if: always()` upload
#     brings its marker here.
#
# A `timeout-minutes` kill arriving as `cancelled` is young too, so it
# is reported only through the markers it uploaded: the truncation
# itself files nothing. Telling it from a supersession needs evidence
# the run's age does not carry (#906).
#
# When the run's age cannot be read at all, it reports --no-artifact,
# and the warning carries the first line of the error. An issue filed about a
# superseded dispatch is noise someone closes; a silent lane is the
# failure this script exists to prevent. The same goes for a
# FUZZ_STARVED_HOURS that is not a positive whole number: it falls back
# to the default rather than to a comparison that fails and reads as
# "young", or to a zero that reads every superseding dispatch as
# starved.
#
# Reading the age needs `actions: read` on the job's token, which
# fuzz.yml's report job grants and tools/test-report-fuzz-run.sh
# checks; a failed read makes every cancellation "unreadable".
#
# GNU date is assumed for parsing the timestamp: this runs on Linux
# runners, and the test runs where the hooks do.
#
# Exits 0 when everything that needed reporting was reported, 1 when
# any report failed, and 2 on a usage error.

set -euo pipefail

usage() {
    echo "usage: $0 LOG_DIR" >&2
    exit 2
}

if [ "$#" -ne 1 ]; then
    usage
fi

LOG_DIR="$1"

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"

# A seam for the same reason report-fuzz-failure.sh takes `gh` from
# $GH: the interesting behaviour here is which reporter invocations
# happen, and a test that had to reach GitHub to observe that could
# not run in pre-commit.
REPORTER="${REPORTER:-${SCRIPT_DIR}/report-fuzz-failure.sh}"

# The same seam for the query below, for the same reason
# report-fuzz-failure.sh takes `gh` from $GH.
GH="${GH:-gh}"

STARVED_HOURS_DEFAULT=20
STARVED_HOURS="${FUZZ_STARVED_HOURS:-${STARVED_HOURS_DEFAULT}}"
if ! [[ "${STARVED_HOURS}" =~ ^[1-9][0-9]*$ ]]; then
    echo "::warning::FUZZ_STARVED_HOURS='${STARVED_HOURS}' is not a positive" \
         "whole number of hours; using ${STARVED_HOURS_DEFAULT}"
    STARVED_HOURS="${STARVED_HOURS_DEFAULT}"
fi

# Set by cancellation_is_news when the cancellation was read as the
# queue limit, so the run-level branch below files --queue-limit
# rather than --no-artifact without asking GitHub a second time.
STARVED=0

AGE_ERR="$(mktemp)"
trap 'rm -f "${AGE_ERR}"' EXIT

# This run's age in hours on stdout, or non-zero with the reason on
# stdout. `created_at` is when the run was made, which for a scheduled
# run is when the cron fired, so for a job that never started it is
# also how long that job sat in the queue.
run_age_hours() {
    local created epoch now
    if ! created="$("${GH}" api \
            "repos/${GITHUB_REPOSITORY:-}/actions/runs/${GITHUB_RUN_ID:-}" \
            --jq .created_at 2>"${AGE_ERR}")"; then
        # `gh api` puts an HTTP error's body on stdout, not stderr.
        echo "gh api failed: $(head -n 1 "${AGE_ERR}") $(head -n 1 <<< "${created}")"
        return 1
    fi
    if [ -z "${created}" ]; then
        echo "gh api returned no created_at"
        return 1
    fi
    if ! epoch="$(date -u -d "${created}" +%s 2>/dev/null)"; then
        echo "cannot parse created_at '${created}'"
        return 1
    fi
    now="$(date -u +%s)"
    echo "$(( (now - epoch) / 3600 ))"
}

# A cancellation this lane produced on purpose is not news; one that
# arrived because the run waited out the queue limit is the whole
# point of the lane. Returns 0 when the run itself is worth an issue,
# 1 when it was superseded.
cancellation_is_news() {
    local age
    if ! age="$(run_age_hours)"; then
        echo "::warning::the fuzz job was cancelled and this run's age could" \
             "not be read (${age}); reporting rather than assuming it was" \
             "superseded"
        return 0
    fi
    if [ "${age}" -ge "${STARVED_HOURS}" ]; then
        echo "::warning::the fuzz job was cancelled ${age}h after this run was" \
             "created, at or past the ${STARVED_HOURS}h mark: it waited out the" \
             "job queue limit rather than being superseded"
        STARVED=1
        return 0
    fi
    echo "the fuzz job was cancelled ${age}h after this run was created," \
         "under the ${STARVED_HOURS}h mark: a manual dispatch superseded it," \
         "or it was stopped by hand. Only its markers are reported."
    return 1
}

# The same question for a fuzz job that did not end `cancelled`, asked
# only when its artifact is missing: GitHub's other reading of the
# queue limit. An unreadable age is no evidence of starvation, so it
# answers no and the run is filed as a missing artifact.
starved_without_cancellation() {
    local age
    if [ "${FUZZ_RESULT:-}" = 'cancelled' ]; then
        return 1
    fi
    if ! age="$(run_age_hours)"; then
        echo "::warning::this run's age could not be read (${age}); filing" \
             "the missing artifact as one"
        return 1
    fi
    [ "${age}" -ge "${STARVED_HOURS}" ]
}

SUPERSEDED=0
if [ "${FUZZ_RESULT:-}" = 'cancelled' ] && ! cancellation_is_news; then
    SUPERSEDED=1
fi

shopt -s nullglob

FAILURES=0
REPORT_FAILURES=0

# A failure to report must not stop the walk: the other failures still
# have to be reported. They are counted and turned into a job failure
# at the end, so a nightly that could not tell anyone about a broken
# target is never silently green -- but one target nobody could file
# about does not stop the other three being filed.
report() {
    if "${REPORTER}" "$@"; then
        return 0
    fi
    echo "::warning::could not file an issue: $*"
    REPORT_FAILURES=$((REPORT_FAILURES + 1))
}

for MARKER in "${LOG_DIR}"/*.failed; do
    TARGET="$(basename "${MARKER}" .failed)"
    FAILURES=$((FAILURES + 1))
    report "${TARGET}" "${LOG_DIR}/${TARGET}.log"
done

# The format check is not a target and must not be reported as one. It
# does not count towards FAILURES either, because it says nothing
# about whether the targets ran: that is what targets-ran.txt is for.
FMT_FAILED=0
if [ -f "${LOG_DIR}/fmt/check.failed" ]; then
    FMT_FAILED=1
    report --fmt-failure "${LOG_DIR}/fmt/check.log"
fi

# Two ways the markers can fail to account for a job that did not
# succeed, and both file a run-level issue.
#
# The loop did not complete: no targets-ran.txt. The job died before
# the target step (the cargo cache, the devcontainer build, or
# checkout -- though checkout is ahead of the run marker, so that one
# arrives as --no-artifact below),
# the target step aborted on a manifest tools/fuzz-targets.sh would
# not read, or the loop was cut short part way through. Note that this
# is checked whatever else was found -- a format-check failure on the
# same night must not suppress it, which is precisely the hole that
# keying this branch on "no other markers" left open.
#
# Or the loop completed, every target passed, the formatting was
# clean, and the job still failed: something outside everything the
# markers describe went wrong, such as the artifact upload. Reporting
# nothing at all there would be the same silence in a different place.
RUN_LEVEL=0
RUN_LEVEL_WHY=""
if [ ! -f "${LOG_DIR}/targets-ran.txt" ]; then
    RUN_LEVEL=1
    RUN_LEVEL_WHY="the target loop did not complete"
elif [ "${FAILURES}" -eq 0 ] && [ "${FMT_FAILED}" -eq 0 ]; then
    RUN_LEVEL=1
    RUN_LEVEL_WHY="the markers account for nothing that failed"
fi

# run-info.txt tells apart "the job failed and we can see its logs"
# from "the logs never got here". The fuzz job writes it immediately
# after checkout, ahead of everything else that can fail, so its
# presence means the artifact round-tripped; its absence means either
# the download was empty or checkout itself failed, and in both cases
# the fuzz job's own failure is still unread -- unless the run is old
# enough to have been starved, when the job never started and there
# was nothing to upload. The three carry different issue titles, so a
# spell of missing artifacts or starved nights cannot dedup on top of
# a genuine run failure and bury it.
RUN_MODE=""
if [ "${RUN_LEVEL}" -eq 1 ] && [ "${SUPERSEDED}" -eq 1 ]; then
    RUN_LEVEL=0
    RUN_LEVEL_WHY=""
fi
if [ "${RUN_LEVEL}" -eq 1 ]; then
    if [ -f "${LOG_DIR}/run-info.txt" ]; then
        RUN_MODE=--run-failure
    elif [ "${STARVED}" -eq 1 ] || starved_without_cancellation; then
        RUN_MODE=--queue-limit
        RUN_LEVEL_WHY="the fuzz job waited out the job queue limit"
    else
        RUN_MODE=--no-artifact
        RUN_LEVEL_WHY="the fuzz-logs artifact did not arrive"
    fi
    echo "::warning::${RUN_LEVEL_WHY}; filing ${RUN_MODE}"
    report "${RUN_MODE}"
fi

{
    echo "### Nightly fuzz"
    echo ""
    echo "- targets that failed: ${FAILURES}"
    if [ "${FMT_FAILED}" -eq 1 ]; then
        echo "- the fuzz workspace is misformatted"
    fi
    if [ "${RUN_LEVEL}" -eq 1 ]; then
        echo "- ${RUN_LEVEL_WHY}"
    fi
    if [ "${SUPERSEDED}" -eq 1 ]; then
        echo "- the fuzz job was cancelled young, so it was superseded rather"
        echo "  than starved: no run-level issue filed"
    fi
    echo "- could not be reported: ${REPORT_FAILURES}"
} >> "${GITHUB_STEP_SUMMARY:-/dev/null}"

if [ "${REPORT_FAILURES}" -ne 0 ]; then
    echo "::error::${REPORT_FAILURES} failure(s) could not be reported"
    exit 1
fi
