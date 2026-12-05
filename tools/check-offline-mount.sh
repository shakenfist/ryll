#!/bin/bash
# Assert that the offline build mount is still read-only where it has to be.
#
# Every Makefile target that compiles runs through DOCKER_RUN_OFFLINE,
# which severs the network, mounts the cargo cache read-only, and mounts
# the checkout read-only with only target/ writable. docs/ci.md explains
# why under "Build network isolation": the default cargo cache lives
# inside the checkout, so a writable /workspace would let a dependency's
# build.rs poison the cache CI carries forward, or plant core.hooksPath
# in /workspace/.git/config and have it run on the host, with network,
# at the next git command there.
#
# That was measured once, by hand, when the mount was made read-only.
# Nothing re-measured it. A later edit moving an offline target back onto
# DOCKER_RUN, or dropping WORKSPACE_MOUNT_RO from DOCKER_RUN_OFFLINE,
# un-measures it silently -- which is the failure mode the read-only
# mount exists to close everywhere else. This is the check that goes red
# instead.
#
# It takes the flags from the Makefile (`make print-DOCKER_RUN_OFFLINE`)
# rather than restating them. A check carrying its own copy of the mount
# flags passes while the real ones change, which is the same silence one
# step out.
#
# Two things to know about how the probes are written.
#
# A negative assertion is satisfied by a container that never ran: if
# `docker run` fails for an unrelated reason, every "cannot write" holds
# vacuously. So the probes run inside one container that prints a verdict
# line per path, and this script requires every expected line to be
# present as well as correct. A missing verdict is a failure.
#
# And the probes create a new file in each directory rather than
# appending to .git/config or to a source file. Under a read-only mount
# the two are equivalent -- both need write access the mount refuses --
# but if the mount is broken, an appending probe would corrupt the
# checkout as it reported the breakage.
#
# Needs Docker and a `debian:13` pull, so it is a Makefile target and a
# CI job rather than a pre-commit hook: every hook in
# .pre-commit-config.yaml runs without Docker.

set -euo pipefail

# debian:13 rather than a smaller image because tools/rdp-smoke/Dockerfile
# already builds on it, so this introduces no new base image. Nothing here
# depends on what is in it: the assertions are about docker's mount flags.
PROBE_IMAGE=${PROBE_IMAGE:-debian:13}

REPO=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
cd "${REPO}"

MAKE=${MAKE:-make}

# `FAIL: <what>` on the first line, then the prose. The prefix is the
# convention the fleet's hand-rolled check scripts share (instar's
# tools/ci/test-*.sh), and $HOME/bin/mutation-check reads it, so a
# mutation check of the mount can name which assertion caught each
# mutant rather than only that the script went red.
fail() {
    echo "FAIL: $*" >&2
    exit 1
}

# One Makefile variable, as the Makefile expands it.
makevar() {
    "${MAKE}" --no-print-directory "print-$1"
}

OFFLINE=$(makevar DOCKER_RUN_OFFLINE)
[ -n "${OFFLINE}" ] || fail "make print-DOCKER_RUN_OFFLINE printed nothing"
case "${OFFLINE}" in
    docker\ run*) ;;
    *) fail "DOCKER_RUN_OFFLINE does not start with 'docker run': ${OFFLINE}" ;;
esac

CARGO_CACHE_DIR=$(makevar CARGO_CACHE_DIR)
[ -n "${CARGO_CACHE_DIR}" ] || fail "make print-CARGO_CACHE_DIR printed nothing"

# A source file to probe, named rather than discovered: the point of the
# assertion is that a build script cannot rewrite the code being built.
SOURCE_DIR=ryll/src
[ -f "${SOURCE_DIR}/main.rs" ] || fail "${SOURCE_DIR}/main.rs is missing, so this check read the wrong tree"

# Where to probe for the .git/config plant. In a clone .git is the
# directory that holds config, which is the path docs/ci.md names. In a
# worktree it is a file holding a `gitdir:` pointer and the config it
# names is outside the mount altogether, so the checkout root stands in:
# it is the same read-only mount, and a writable one there is the same
# finding. Reported either way, so a passing run says which it measured.
if [ -d .git ]; then
    GIT_PROBE_DIR=/workspace/.git
    GIT_PROBE_WHAT='.git/'
else
    [ -f .git ] || fail ".git is missing, so this check read the wrong tree"
    GIT_PROBE_DIR=/workspace
    GIT_PROBE_WHAT='the checkout root (.git is a worktree pointer file)'
fi

# The in-checkout cargo cache, if that is where it is. With the default
# CARGO_CACHE it is, and it is the path a build script would poison; with
# CARGO_CACHE pointed outside the checkout there is nothing there to
# probe, and the whole-checkout assertions below cover the same mount.
CACHE_IN_CHECKOUT=
case "${CARGO_CACHE_DIR}" in
    "${REPO}"/*)
        CACHE_IN_CHECKOUT=${CARGO_CACHE_DIR#"${REPO}"/}
        ;;
esac

# The probe script. `probe` reports, for one path, whether a new file can
# be created in it; it removes the file again when one can, so a broken
# mount leaves nothing behind. An unreadable or absent directory is
# reported as `missing` rather than as a refusal, because a refusal for
# the wrong reason is exactly what this check exists to catch.
#
# `touch`, not a redirection: a redirection that fails on a special
# builtin (`: > file`) makes a non-interactive dash exit on the spot, so
# the first refused probe would end the container and read here as "the
# probe container did not run" -- the check failing closed, but for the
# wrong reason and with nothing else measured.
read -r -d '' PROBE_SCRIPT <<'PROBE' || true
probe() {
    name=$1
    directory=$2
    if [ ! -d "${directory}" ]; then
        echo "MOUNT-PROBE ${name} missing"
        return
    fi
    file="${directory}/.offline-mount-probe.$$"
    if touch "${file}" 2>/dev/null; then
        rm -f "${file}" 2>/dev/null || true
        echo "MOUNT-PROBE ${name} writable"
    else
        echo "MOUNT-PROBE ${name} refused"
    fi
}
PROBE

run_probes() {
    local script="${PROBE_SCRIPT}"
    script+=$'\n'"probe git-dir ${GIT_PROBE_DIR}"
    script+=$'\n'"probe source /workspace/${SOURCE_DIR}"
    script+=$'\n'"probe build-cache /build/.cargo/registry"
    script+=$'\n'"probe target /workspace/target"
    if [ -n "${CACHE_IN_CHECKOUT}" ]; then
        script+=$'\n'"probe checkout-cache /workspace/${CACHE_IN_CHECKOUT}/registry"
    fi
    # eval, because DOCKER_RUN_OFFLINE is a shell word list from the
    # Makefile -- quoted paths included -- and splitting it by hand is
    # the restatement this check exists to avoid. It comes from the
    # Makefile in the checkout, which the CI job that runs this is
    # fork-guarded against.
    eval "${OFFLINE} \"\${PROBE_IMAGE}\" sh -c \"\${script}\""
}

echo "check-offline-mount: probing ${PROBE_IMAGE} with DOCKER_RUN_OFFLINE's flags"
echo "check-offline-mount: the git probe reads ${GIT_PROBE_WHAT}"
PROBE_OUTPUT=$(run_probes) || fail "the probe container did not run; nothing was verified"

verdict() {
    local name=$1 line
    line=$(printf '%s\n' "${PROBE_OUTPUT}" | grep "^MOUNT-PROBE ${name} " || true)
    [ -n "${line}" ] || fail "no verdict for ${name}; the probe container printed:
${PROBE_OUTPUT}"
    printf '%s\n' "${line}" | awk '{print $3}'
}

expect() {
    local name=$1 wanted=$2 got
    got=$(verdict "${name}")
    if [ "${got}" != "${wanted}" ]; then
        fail "${name} is ${got} under DOCKER_RUN_OFFLINE, expected ${wanted}.
The offline build mount no longer matches what docs/ci.md's \"Build
network isolation\" section claims. Check WORKSPACE_MOUNT_RO and
CACHE_MOUNTS_RO in the Makefile, and that the target still uses
DOCKER_RUN_OFFLINE."
    fi
    echo "  ${name}: ${got}"
}

# The negatives: what a build script must not be able to touch.
expect git-dir refused
expect source refused
expect build-cache refused
if [ -n "${CACHE_IN_CHECKOUT}" ]; then
    expect checkout-cache refused
else
    echo "  checkout-cache: skipped, CARGO_CACHE is outside the checkout (${CARGO_CACHE_DIR})"
fi

# The positive control. Without it a mount typo that refused everything
# -- or a container that cannot write anywhere at all -- would satisfy
# every assertion above and the build would simply be broken instead.
expect target writable

# And the target-dir prerequisite, which is the other half of the same
# protection: target/ is gitignored only as a directory, so a branch can
# commit a `target` symlink, and mounting that writable would hand a
# build script whatever it points at. Exercised in a scratch directory
# with the repository's own Makefile, so the real target/ is never
# touched.
SCRATCH=$(mktemp -d)
trap 'rm -rf "${SCRATCH}"' EXIT

ln -s /etc "${SCRATCH}/target"
if (cd "${SCRATCH}" && "${MAKE}" -f "${REPO}/Makefile" target-dir >/dev/null 2>&1); then
    fail "make target-dir accepted a symlinked target/, so a committed
\`target\` symlink would be mounted writable"
fi
echo "  target-dir: refuses a symlinked target/"

# And accepts an ordinary one, so the refusal above is not simply a
# target that always fails.
rm -f "${SCRATCH}/target"
if ! (cd "${SCRATCH}" && "${MAKE}" -f "${REPO}/Makefile" target-dir >/dev/null 2>&1); then
    fail "make target-dir failed with no target/ present, so its refusal
of a symlink proves nothing"
fi
[ -d "${SCRATCH}/target" ] || fail "make target-dir did not create target/"
echo "  target-dir: creates an ordinary target/"

echo "check-offline-mount: clean"
