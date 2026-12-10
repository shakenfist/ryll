#!/usr/bin/env bash
# test-docker-pull-retry.sh — smoke test for tools/docker-pull-retry.sh.
#
# The retry's failure modes are both quiet. One is not retrying at all,
# which looks exactly like the single-attempt `docker build` it
# replaced and only shows up as another ejected pull request. The other
# is pulling when it should not: an unconditional `docker pull` turns
# every `make` target into one that needs a registry, so a warm machine
# with no network stops building and the reason is a layer the build
# never needed to fetch.
#
# Both are asserted here, against a stub `docker` on PATH that counts
# its calls: no network, no daemon, no image. Runs in under a second,
# because DOCKER_PULL_SLEEP drops the backoff to nothing.
#
# Usage: tools/test-docker-pull-retry.sh
# Exit code: 0 all assertions held, 1 otherwise.

set -u

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
PULLER="$SCRIPT_DIR/docker-pull-retry.sh"
REPO_ROOT="$(cd "$SCRIPT_DIR/.." && pwd)"

WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT
# Exported, because the stub docker below reads its behaviour from
# files in here and runs as a separate process.
export WORK

FAILURES=0
red() { printf '\033[31m%s\033[0m\n' "$*"; }
green() { printf '\033[32m%s\033[0m\n' "$*"; }

OUT=""
STATUS=0

# A stub docker whose behaviour is read from files in $WORK, so each
# case sets up the daemon it wants without a daemon.
#
#   $WORK/in-store      newline-separated references `image inspect` finds
#   $WORK/pull-failures how many `pull` calls fail before one succeeds
#   $WORK/pull-log      every reference `pull` was called with, appended
write_stub_docker() {
    mkdir -p "$WORK/bin"
    cat > "$WORK/bin/docker" <<'STUB'
#!/usr/bin/env bash
set -u
verb="$1"
shift
case "$verb" in
    image)
        # `image inspect -- <ref>`
        shift 2
        grep -qxF "$1" "$WORK/in-store" 2>/dev/null
        exit $?
        ;;
    pull)
        shift            # --
        echo "$1" >> "$WORK/pull-log"
        left="$(cat "$WORK/pull-failures" 2>/dev/null || echo 0)"
        if [ "$left" -gt 0 ]; then
            echo "$((left - 1))" > "$WORK/pull-failures"
            echo "failed to register layer: archive/tar: invalid tar header" >&2
            exit 1
        fi
        echo "Status: Downloaded newer image for $1"
        exit 0
        ;;
    *)
        echo "stub docker: unexpected verb $verb" >&2
        exit 99
        ;;
esac
STUB
    chmod +x "$WORK/bin/docker"
}

reset_stub() {
    : > "$WORK/in-store"
    : > "$WORK/pull-log"
    echo "${1:-0}" > "$WORK/pull-failures"
}

run_puller() {
    OUT="$(PATH="$WORK/bin:$PATH" DOCKER_PULL_SLEEP=0 \
        DOCKER_PULL_ATTEMPTS="${ATTEMPTS:-3}" "$PULLER" "$@" 2>&1)"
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

assert_pulls() {
    local want="$1" what="$2" got
    got="$(wc -l < "$WORK/pull-log" | tr -d ' ')"
    if [ "$got" = "$want" ]; then
        green "ok: $what ($want pull(s))"
    else
        red "FAIL: $what: expected $want pull(s), got $got"
        printf '%s\n' "$OUT"
        FAILURES=$((FAILURES + 1))
    fi
}

assert_pulled() {
    local want="$1" what="$2"
    if grep -qxF "$want" "$WORK/pull-log"; then
        green "ok: $what"
    else
        red "FAIL: $what: $want was never pulled"
        printf '%s\n' "$OUT"
        FAILURES=$((FAILURES + 1))
    fi
}

assert_contains() {
    local want="$1" what="$2"
    if printf '%s' "$OUT" | grep -qF -- "$want"; then
        green "ok: $what"
    else
        red "FAIL: $what: output does not mention '$want'"
        printf '%s\n' "$OUT"
        FAILURES=$((FAILURES + 1))
    fi
}

write_stub_docker

echo '── A pull that fails in transit is retried ──────────────'
# The #364 signature: the first attempt dies on a corrupt layer and the
# second succeeds. One attempt is what the bare `docker build` had.
cat > "$WORK/one.Dockerfile" <<'EOF'
FROM mcr.microsoft.com/devcontainers/base:debian
RUN true
EOF
reset_stub 1
run_puller "$WORK/one.Dockerfile"
assert_status 0 'a pull that fails once then succeeds'
assert_pulls 2 'the failed pull is tried again'

echo
echo '── A pull that always fails gives up, bounded ───────────'
reset_stub 99
ATTEMPTS=3 run_puller "$WORK/one.Dockerfile"
assert_status 1 'a pull that never succeeds'
assert_pulls 3 'it stops at DOCKER_PULL_ATTEMPTS'
assert_contains 'giving up' 'it says it gave up'

echo
echo '── An image already in the store is not pulled ──────────'
# Without this the wrapper would make every make target need a
# registry, and an offline machine that builds today would stop.
reset_stub 0
echo 'mcr.microsoft.com/devcontainers/base:debian' > "$WORK/in-store"
run_puller "$WORK/one.Dockerfile"
assert_status 0 'an image already in the local store'
assert_pulls 0 'no pull is attempted for it'
assert_contains 'already in the local store' 'it says why it did not pull'

echo
echo '── The syntax frontend is pulled too ────────────────────'
# BuildKit fetches it from a registry, and on a cold store it is the
# first external pull of the build.
cat > "$WORK/syntax.Dockerfile" <<'EOF'
# syntax=docker/dockerfile:1
# The release here must match something else.
FROM mcr.microsoft.com/devcontainers/base:debian
EOF
reset_stub 0
run_puller "$WORK/syntax.Dockerfile"
assert_status 0 'a Dockerfile with a syntax directive'
assert_pulls 2 'both images are pulled'
assert_pulled 'docker/dockerfile:1' 'the frontend image'
assert_pulled 'mcr.microsoft.com/devcontainers/base:debian' 'the base image'

echo
echo '── FROM flags and an AS alias are not part of the ref ───'
# And `FROM builder` names the stage above it, not an image: pulling
# that would fail, and would take the build with it.
cat > "$WORK/flags.Dockerfile" <<'EOF'
FROM --platform=linux/amd64 docker.io/library/debian:trixie AS builder
RUN true
FROM builder
EOF
reset_stub 0
run_puller "$WORK/flags.Dockerfile"
assert_status 0 'a multi-stage Dockerfile'
assert_pulls 1 'only the one real image is pulled'
assert_pulled 'docker.io/library/debian:trixie' 'the reference without its flag or alias'

echo
echo '── Stage names match case-insensitively ─────────────────'
# Docker lowercases them, so `AS Builder` is named by `FROM builder`.
cat > "$WORK/case.Dockerfile" <<'EOF'
FROM docker.io/library/debian:trixie AS Builder
RUN true
FROM builder
EOF
reset_stub 0
run_puller "$WORK/case.Dockerfile"
assert_status 0 'a stage alias in a different case'
assert_pulls 1 'the later FROM is read as the stage'

echo
echo '── FROM scratch is not pulled ───────────────────────────'
# A reserved name, not an image: pulling it fails three times.
cat > "$WORK/scratch.Dockerfile" <<'EOF'
FROM docker.io/library/debian:trixie AS build
RUN true
FROM scratch
COPY --from=build /etc/hostname /
EOF
reset_stub 0
run_puller "$WORK/scratch.Dockerfile"
assert_status 0 'a Dockerfile ending in FROM scratch'
assert_pulls 1 'only the real image is pulled'

echo
echo '── A Dockerfile that needs no image pulled succeeds ─────'
# Every FROM is scratch or a stage: there is nothing to pull, which is
# not the same as a parse that found no FROM at all.
printf 'FROM scratch AS base\nCOPY hello /\nFROM base\n' > "$WORK/scratch-only.Dockerfile"
reset_stub 0
run_puller "$WORK/scratch-only.Dockerfile"
assert_status 0 'a Dockerfile built only from scratch'
assert_pulls 0 'nothing is pulled'

echo
echo '── A FROM continued over a backslash is joined ──────────'
# Docker accepts it; reading the line alone would pull `\` three times
# and fail a build Docker would have run.
printf 'FROM --platform=linux/amd64 \\\n    docker.io/library/debian:trixie \\\n    AS build\nFROM build\n' \
    > "$WORK/continued.Dockerfile"
reset_stub 0
run_puller "$WORK/continued.Dockerfile"
assert_status 0 'a FROM split across lines'
assert_pulls 1 'one image is pulled'
assert_pulled 'docker.io/library/debian:trixie' 'the reference from the continuation'

echo
echo '── A bad DOCKER_PULL_ATTEMPTS falls back, bounded ───────'
# A count the give-up test cannot compare would retry for ever, so each
# run is under timeout: a regression fails here rather than hangs.
for bad in many 0 -1; do
    reset_stub 99
    OUT="$(PATH="$WORK/bin:$PATH" DOCKER_PULL_SLEEP=0 DOCKER_PULL_ATTEMPTS="$bad" \
        timeout 10 "$PULLER" "$WORK/one.Dockerfile" 2>&1)"
    STATUS=$?
    assert_status 1 "DOCKER_PULL_ATTEMPTS=$bad gives up"
    assert_pulls 3 "DOCKER_PULL_ATTEMPTS=$bad falls back to three attempts"
    assert_contains "DOCKER_PULL_ATTEMPTS='$bad' is not valid" "it warns about '$bad'"
done
reset_stub 0
OUT="$(PATH="$WORK/bin:$PATH" DOCKER_PULL_SLEEP=soon \
    timeout 10 "$PULLER" "$WORK/one.Dockerfile" 2>&1)"
STATUS=$?
assert_status 0 'a bad DOCKER_PULL_SLEEP still pulls'
assert_contains "DOCKER_PULL_SLEEP='soon' is not valid" 'it warns about the bad sleep'

echo
echo '── A syntax directive below the header is a comment ─────'
# Docker reads directives only before the first comment, blank line or
# instruction; one further down is prose, and pulling it would fail.
cat > "$WORK/late-syntax.Dockerfile" <<'EOF'
# A note about the base image.
# syntax=example.invalid/not-a-frontend:1
FROM mcr.microsoft.com/devcontainers/base:debian
RUN true
EOF
reset_stub 0
run_puller "$WORK/late-syntax.Dockerfile"
assert_status 0 'a syntax line after a plain comment'
assert_pulls 1 'only the base image is pulled'
printf '\n# syntax=example.invalid/not-a-frontend:1\nFROM mcr.microsoft.com/devcontainers/base:debian\n' \
    > "$WORK/blank-syntax.Dockerfile"
reset_stub 0
run_puller "$WORK/blank-syntax.Dockerfile"
assert_pulls 1 'a syntax line after a blank line is a comment too'

echo
echo '── Every Dockerfile named is read ───────────────────────'
# The usage takes several; a loop that stopped after the first would
# leave the rest single-attempt.
reset_stub 0
run_puller "$WORK/one.Dockerfile" "$WORK/flags.Dockerfile"
assert_status 0 'two Dockerfiles in one invocation'
assert_pulled 'mcr.microsoft.com/devcontainers/base:debian' 'the image from the first file'
assert_pulled 'docker.io/library/debian:trixie' 'the image from the second file'

echo
echo '── A templated reference is skipped, not guessed ────────'
# .devcontainer/wheel/Dockerfile holds one. Expanding it here would
# mean knowing the caller's build arguments.
cat > "$WORK/arg.Dockerfile" <<'EOF'
ARG ARCH=x86_64
FROM quay.io/pypa/manylinux_2_28_${ARCH}
EOF
reset_stub 0
run_puller "$WORK/arg.Dockerfile"
assert_status 0 'a FROM holding a build argument'
assert_pulls 0 'it is not pulled'
assert_contains 'holds a build argument' 'it says it skipped one'

echo
echo '── A file with no FROM is an error, not a pass ──────────'
# The parse failing silently would retire the retry without saying so.
printf 'RUN true\n' > "$WORK/empty.Dockerfile"
reset_stub 0
run_puller "$WORK/empty.Dockerfile"
assert_status 1 'a file the parse read no FROM from'
assert_contains 'read no FROM line' 'it says the parse found nothing'

echo
printf '# syntax=docker/dockerfile:1\nRUN true\n' > "$WORK/syntax-only.Dockerfile"
reset_stub 0
run_puller "$WORK/syntax-only.Dockerfile"
assert_status 1 'a syntax directive is not a FROM'
assert_contains 'read no FROM line' 'it says the parse found no FROM there either'

echo
echo '── A FROM in a trailing continuation is still read ──────'
printf 'FROM docker.io/library/debian:trixie \\\n' > "$WORK/dangling.Dockerfile"
reset_stub 0
run_puller "$WORK/dangling.Dockerfile"
assert_status 0 'a Dockerfile ending in a backslash'
assert_pulled 'docker.io/library/debian:trixie' 'the FROM the continuation held'

echo
echo '── A missing file is an error ───────────────────────────'
reset_stub 0
run_puller "$WORK/not-here.Dockerfile"
assert_status 1 'a Dockerfile that does not exist'

echo
echo '── The real devcontainer Dockerfile parses ──────────────'
# The fixtures above cannot catch a parse that works on them and not on
# the file the Makefile actually passes. The literals are that file's
# images, so a base-image bump updates them here too.
reset_stub 0
run_puller "$REPO_ROOT/.devcontainer/Dockerfile"
assert_status 0 'the devcontainer Dockerfile'
assert_pulled 'mcr.microsoft.com/devcontainers/base:debian' 'its base image'
assert_pulled 'docker/dockerfile:1' 'its syntax frontend'

echo
echo '── The real rdp-smoke Dockerfile parses ─────────────────'
reset_stub 0
run_puller "$REPO_ROOT/tools/rdp-smoke/Dockerfile"
assert_status 0 'the rdp-smoke Dockerfile'
assert_pulls 1 'one image is pulled'
assert_pulled 'debian:13' 'its base image'

echo
echo '── Both Makefile targets still pull through the retry ───'
# Everything above is moot if a target stops calling the wrapper, and
# that reads exactly like the single-attempt build it replaced.
assert_target_pulls() {
    local target="$1" dockerfile="$2"
    if awk -v target="$target:" -v want="tools/docker-pull-retry.sh $dockerfile" '
            $1 == target { in_target = 1; next }
            in_target && !/^\t/ { in_target = 0 }
            in_target && index($0, want) { found = 1 }
            in_target && found && /docker build/ { ok = 1 }
            END { exit !ok }' "$REPO_ROOT/Makefile"; then
        green "ok: make $target pulls $dockerfile's images before building"
    else
        red "FAIL: make $target no longer runs tools/docker-pull-retry.sh"
        red "      $dockerfile ahead of its docker build"
        FAILURES=$((FAILURES + 1))
    fi
}
# shellcheck disable=SC2016
assert_target_pulls devcontainer '$(DEVCONTAINER_DIR)/Dockerfile'
assert_target_pulls rdp-smoke-image tools/rdp-smoke/Dockerfile

echo
if [ "$FAILURES" -eq 0 ]; then
    green "All docker-pull-retry assertions held."
    exit 0
fi
red "$FAILURES assertion(s) failed."
exit 1
