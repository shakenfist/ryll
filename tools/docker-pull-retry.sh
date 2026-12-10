#!/usr/bin/env bash
# docker-pull-retry.sh — pull the external images a Dockerfile needs,
# retrying a pull that failed in transit.
#
# Every `sfcbr` CI runner is ephemeral, so it starts with a cold Docker
# image store and re-pulls the devcontainer's base image from an
# external registry on every job that touches a `make` target. A single
# truncated or corrupted layer blob is then a hard job failure: `docker
# build` reports `failed to register layer: archive/tar: invalid tar
# header` in `Step 1/11`, twenty-five seconds in, and every step after
# it is skipped. That happened to a lockfile-only pull request on the
# merge queue and ejected it (#364). Nothing in a diff can influence a
# base-image pull, so the retry belongs here rather than in whatever
# called make.
#
# What it does, in order, for each image the Dockerfile names:
#
#   * skips it when the local store already has it, so a build that
#     needs no network today still needs none. `docker build` does not
#     re-pull a tag it already has either (that takes `--pull`), so
#     this preserves the behaviour it wraps rather than adding a
#     network dependency to a warm machine;
#   * skips a reference holding a `$`, which is a build argument this
#     script will not expand -- `.devcontainer/wheel/Dockerfile`'s
#     `FROM quay.io/pypa/manylinux_2_28_${ARCH}` is one. It says so on
#     stderr rather than guessing, and the caller keeps whatever
#     arrangement it had;
#   * otherwise pulls it, up to DOCKER_PULL_ATTEMPTS times, sleeping
#     DOCKER_PULL_SLEEP seconds and then twice that between tries.
#
# The images are the `FROM` lines and, when the file carries one, the
# `# syntax=` directive's frontend image: BuildKit fetches that from a
# registry too, and on a cold store it is the first external pull of
# the build rather than the second.
#
# A reference that names no registry host is pulled like any other if
# it is not in the store. That is deliberate: `docker build` would fail
# on it anyway, and a failed pull of `ryll-dev` says what is wrong more
# clearly than a Dockerfile step does. A reference naming an earlier
# stage of the same build (`FROM builder`, after `AS builder`) is the
# exception, and is skipped: there is no such image to pull, and
# treating one as an image would fail the first multi-stage Dockerfile
# this is pointed at. So is `FROM scratch`.
#
# Only the devcontainer and rdp-smoke Makefile targets call this.
# `.devcontainer/wheel/Dockerfile` and `tools/kasm/Dockerfile` take
# their base from a build argument, so their pulls are still single
# attempts.
#
# Usage: tools/docker-pull-retry.sh <dockerfile> [<dockerfile> ...]
# Exit code: 0 every image is in the store or was pulled, 1 otherwise.
#
# Covered by tools/test-docker-pull-retry.sh, which runs it against a
# stub docker: no network, no daemon.

set -uo pipefail

ATTEMPTS="${DOCKER_PULL_ATTEMPTS:-3}"
SLEEP="${DOCKER_PULL_SLEEP:-5}"

if [ "$#" -eq 0 ]; then
    echo "usage: $0 <dockerfile> [<dockerfile> ...]" >&2
    exit 1
fi

# The images one Dockerfile names, in the order BuildKit needs them:
# the syntax frontend first, then each FROM. `--platform=` and any
# other flag between FROM and the reference is dropped, as is a
# trailing `AS <name>`. Two FROM references are not images and are
# left out: a stage an earlier AS declared, matched case-insensitively
# because Docker lowercases stage names, and `scratch`, which is
# reserved and cannot be pulled.
images_in() {
    awk '
        # Parser directives are honoured only in the leading run of
        # `# key=value` lines; anything else -- a plain comment, a
        # blank line, an instruction -- ends it, so a `# syntax=`
        # further down is an ordinary comment.
        !in_body && /^#[ \t]*[A-Za-z]+[ \t]*=/ {
            if (tolower($0) ~ /^#[ \t]*syntax[ \t]*=/) {
                line = $0
                sub(/^#[ \t]*[Ss][Yy][Nn][Tt][Aa][Xx][ \t]*=[ \t]*/, "", line)
                sub(/[ \t].*$/, "", line)
                if (line != "") {
                    print line
                }
            }
            next
        }
        { in_body = 1 }
        /^[ \t]*#/ { next }
        tolower($1) == "from" {
            # Skip FROM and any --flag before the reference.
            i = 2
            while (i <= NF && substr($i, 1, 2) == "--") {
                i++
            }
            if (i > NF) {
                next
            }
            ref = tolower($i)
            # `AS <name>` declares a stage this build can name later.
            if (i + 2 <= NF && tolower($(i + 1)) == "as") {
                stage[tolower($(i + 2))] = 1
            }
            if (ref != "scratch" && !(ref in stage)) {
                print $i
            }
        }
    ' "$1"
}

pull_one() {
    local image="$1" attempt=1 delay="$SLEEP"

    if docker image inspect -- "$image" >/dev/null 2>&1; then
        echo "docker-pull-retry: $image is already in the local store"
        return 0
    fi

    while :; do
        echo "docker-pull-retry: pulling $image (attempt $attempt of $ATTEMPTS)"
        if docker pull -- "$image"; then
            return 0
        fi
        if [ "$attempt" -ge "$ATTEMPTS" ]; then
            echo "docker-pull-retry: giving up on $image after $ATTEMPTS attempts" >&2
            echo 'A pull that fails every time is not the transient fault this' >&2
            echo 'retry exists for: check the reference and the registry.' >&2
            return 1
        fi
        echo "docker-pull-retry: pull of $image failed; retrying in ${delay}s" >&2
        sleep "$delay"
        attempt=$((attempt + 1))
        delay=$((delay * 2))
    done
}

STATUS=0
for file in "$@"; do
    if [ ! -f "$file" ]; then
        echo "docker-pull-retry: no such Dockerfile: $file" >&2
        STATUS=1
        continue
    fi

    FOUND=0
    while IFS= read -r image; do
        [ -n "$image" ] || continue
        FOUND=$((FOUND + 1))
        case "$image" in
            *'$'*)
                echo "docker-pull-retry: skipping $image in $file: it holds a build argument" >&2
                continue
                ;;
        esac
        pull_one "$image" || STATUS=1
    done < <(images_in "$file")

    # An empty list means the parse found nothing, not that the file
    # needs nothing: every Dockerfile has a FROM.
    if [ "$FOUND" -eq 0 ]; then
        echo "docker-pull-retry: read no FROM line from $file" >&2
        STATUS=1
    fi
done

exit "$STATUS"
