#!/usr/bin/env bash
# Smoke test for tools/publish-crates.sh, which cannot be tried for
# real: a release publishes once, and the failure this covers -- a run
# that died part way through and cannot be finished -- only shows up
# during one.
#
# `cargo` and `curl` are stubbed on PATH. The stubs record what the
# script asked for, so each case asserts the crates it published and
# the order it published them in, rather than only its exit status.
#
# No network, no cargo, no crates.io.

set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
SCRIPT="${REPO_ROOT}/tools/publish-crates.sh"

WORK="$(mktemp -d)"
trap 'rm -rf "${WORK}"' EXIT

BIN="${WORK}/bin"
mkdir -p "${BIN}"

# Answers 200 for a crate named in STUB_PUBLISHED, 404 for anything
# else, and STUB_HTTP_CODE for everything when that is set -- which is
# how the "crates.io did not answer" case is driven.
cat > "${BIN}/curl" <<'STUB'
#!/usr/bin/env bash
url="${!#}"
crate="${url%/*}"
crate="${crate##*/}"
echo "${crate}" >> "${STUB_CURL_LOG}"
if [ -n "${STUB_HTTP_CODE:-}" ]; then
    printf '%s' "${STUB_HTTP_CODE}"
    exit 0
fi
for published in ${STUB_PUBLISHED:-}; do
    if [ "${published}" = "${crate}" ]; then
        printf '200'
        exit 0
    fi
done
printf '404'
STUB

# Records every publish and fails for a crate named in STUB_FAIL, which
# is the mid-release failure the resume exists for.
cat > "${BIN}/cargo" <<'STUB'
#!/usr/bin/env bash
crate="${!#}"
echo "${crate}" >> "${STUB_CARGO_LOG}"
for failing in ${STUB_FAIL:-}; do
    if [ "${failing}" = "${crate}" ]; then
        echo "error: the registry said no" >&2
        exit 101
    fi
done
STUB

chmod +x "${BIN}/curl" "${BIN}/cargo"

ALL_CRATES='shakenfist-spice-protocol
shakenfist-spice-compression
shakenfist-spice-usbredir
shakenfist-spice-renderer
shakenfist-spice-webrtc
shakenfist-spice-rdp
ryll'

FAILURES=0

# Runs the script with the stubs in front of PATH and prints what it
# published, one crate per line. The exit status goes to a file, not a
# variable: every caller reads the output through a command
# substitution, whose subshell cannot set one.
run_publish() {
    : > "${WORK}/cargo.log"
    : > "${WORK}/curl.log"
    set +e
    PATH="${BIN}:${PATH}" \
    CARGO_REGISTRY_TOKEN='stub-token' \
    STUB_CARGO_LOG="${WORK}/cargo.log" \
    STUB_CURL_LOG="${WORK}/curl.log" \
        "${SCRIPT}" > "${WORK}/out" 2>&1
    echo $? > "${WORK}/status"
    set -e
    cat "${WORK}/cargo.log"
}

# The exit status of the last run_publish.
run_status() {
    cat "${WORK}/status"
}

check() {
    local name="$1" want="$2" got="$3"
    if [ "${want}" = "${got}" ]; then
        echo "ok: ${name}"
    else
        echo "FAIL: ${name}"
        echo "  expected: ${want}"
        echo "  actual:   ${got}"
        FAILURES=$((FAILURES + 1))
    fi
}

echo "== a first run publishes every crate, in dependency order =="
published="$(STUB_PUBLISHED='' run_publish)"
check 'every crate published' "${ALL_CRATES}" "${published}"
check 'exit status' 0 "$(run_status)"

echo "== a run after one that died at the fourth crate resumes there =="
published="$(
    STUB_PUBLISHED='shakenfist-spice-protocol shakenfist-spice-compression shakenfist-spice-usbredir' \
        run_publish
)"
check 'the published three are skipped' \
    'shakenfist-spice-renderer
shakenfist-spice-webrtc
shakenfist-spice-rdp
ryll' \
    "${published}"
check 'exit status' 0 "$(run_status)"

echo "== a complete release is a no-op rather than a failure =="
published="$(STUB_PUBLISHED="${ALL_CRATES}" run_publish)"
check 'nothing is published twice' '' "${published}"
check 'exit status' 0 "$(run_status)"

echo "== a publish that fails still stops the run =="
published="$(STUB_PUBLISHED='' STUB_FAIL='shakenfist-spice-renderer' run_publish)"
check 'the crates after the failure are left alone' \
    'shakenfist-spice-protocol
shakenfist-spice-compression
shakenfist-spice-usbredir
shakenfist-spice-renderer' \
    "${published}"
check 'exit status is the failure' 101 "$(run_status)"

echo "== crates.io not answering stops the run, publishing nothing =="
published="$(STUB_HTTP_CODE='502' run_publish)"
check 'nothing is published on a guess' '' "${published}"
# A lookup read as "published" would also publish nothing, and would
# say the release had succeeded. The exit status is what tells the two
# apart, so it has a name of its own.
check 'the run stops rather than reporting a release it did not make' \
    1 "$(run_status)"
check 'the lookup was retried' 3 "$(wc -l < "${WORK}/curl.log" | tr -d ' ')"

if [ "${FAILURES}" -ne 0 ]; then
    echo "${FAILURES} check(s) failed"
    exit 1
fi
echo "all checks passed"
