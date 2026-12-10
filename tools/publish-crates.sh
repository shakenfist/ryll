#!/usr/bin/env bash
# Publish all workspace crates to crates.io in dependency order.
#
# cargo publish waits for each crate to appear in the index before
# returning, so serial publishing is safe.
#
# Dependency graph (→ means "depends on"):
#   protocol          (leaf)
#   compression       → protocol
#   usbredir          → protocol
#   renderer          → protocol + compression + usbredir
#   webrtc            → renderer
#   rdp               → protocol + renderer
#   ryll              → all of the above
#
# A crate whose version is already on crates.io is skipped, so a run
# that died part way through can be finished by re-running this: the
# crates that did publish are already at the new version, and
# `cargo publish` would stop at the first of them with "already
# exists". The check is positive-only -- a crates.io lookup that does
# not answer stops the run rather than guessing, because reading "not
# published" from a failed lookup publishes nothing new, and reading
# "published" skips a crate the release needs.
#
# Run via `make publish-crates`, which executes this inside the
# devcontainer with CARGO_REGISTRY_TOKEN forwarded from the caller's
# environment.

set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "${REPO_ROOT}"

# How many times a crates.io lookup is tried before the run stops. The
# check is not the release; a transient 502 should not end one.
LOOKUP_ATTEMPTS=3

# crates.io asks API clients to identify themselves and answers 403 to
# some default agents. Nothing about the caller goes in it.
USER_AGENT='ryll-release-tooling'

if [ -z "${CARGO_REGISTRY_TOKEN:-}" ]; then
    echo "ERROR: CARGO_REGISTRY_TOKEN is not set"
    exit 1
fi

VERSION="$(tools/release-version.sh get)"
echo "=== Publishing workspace crates at ${VERSION} ==="

# Whether crates.io already has this version of a crate. 0 = yes,
# 1 = no, 2 = crates.io did not say.
already_published() {
    local crate="$1" code attempt
    for attempt in $(seq "${LOOKUP_ATTEMPTS}"); do
        # `|| true`: curl's own failure would end the run through
        # `set -e` before the retry below could happen. It writes 000
        # for a connection it could not make, and nothing at all when
        # it is not there to write it, so both arrive here as "did not
        # say".
        code="$(curl -sS -o /dev/null -w '%{http_code}' \
            --max-time 30 -A "${USER_AGENT}" \
            "https://crates.io/api/v1/crates/${crate}/${VERSION}" 2>/dev/null || true)"
        case "${code}" in
            200) return 0 ;;
            404) return 1 ;;
            *)
                echo "  crates.io said ${code:-nothing} for ${crate} ${VERSION}" \
                     "(attempt ${attempt}/${LOOKUP_ATTEMPTS})"
                sleep 2
                ;;
        esac
    done
    return 2
}

for crate in \
        shakenfist-spice-protocol \
        shakenfist-spice-compression \
        shakenfist-spice-usbredir \
        shakenfist-spice-renderer \
        shakenfist-spice-webrtc \
        shakenfist-spice-rdp \
        ryll; do
    state=0
    already_published "${crate}" || state=$?
    case "${state}" in
        0)
            echo "=== Skipping ${crate}: ${VERSION} is already on crates.io ==="
            continue
            ;;
        2)
            echo "ERROR: cannot tell whether ${crate} ${VERSION} is published;" \
                 "re-run once crates.io answers"
            exit 1
            ;;
    esac
    echo "=== Publishing ${crate} ==="
    cargo publish -p "${crate}"
done
