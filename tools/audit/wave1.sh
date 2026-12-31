#!/usr/bin/env bash
# wave1.sh — the mechanical wave of the pre-push audit, behind one approval.
# Only fully mechanical checks belong here: judgment is a wave 2 sub-agent's.
#
# Usage: tools/audit/wave1.sh
# AUDIT_RANGE says which commits to audit: PUSH-AUDIT.md describes it.
#
# Exit status, as PUSH-AUDIT.md's table has it:
#   0  every check passed          4  a raw println! or eprintln! was found
#   1  pre-commit failed           5  could not cd to the repository root
#   2  rustfmt or clippy failed    6  the audit range is bad, unreadable or empty
#   3  cargo test failed           7  a style check could not find what it scans,
#                                     or its scan failed: the audit is wrong

set -u

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/../.." && pwd)"
cd "$REPO_ROOT" || exit 5

red() { printf '\033[31m%s\033[0m\n' "$*"; }
green() { printf '\033[32m%s\033[0m\n' "$*"; }
bold() { printf '\033[1m%s\033[0m\n' "$*"; }

# A failed read leaves nothing to search, which would look like a clean result.
unreadable() {
    red "FAIL: could not read the audited range" >&2
    exit 6
}

# The range read fine; the scan of it did not. That is the audit being wrong.
scan_failed() {
    red "FAIL: the log_message scan itself failed; see the error above" >&2
    exit 7
}

if (($#)); then
    red "FAIL: wave1.sh takes no arguments; set AUDIT_RANGE to name the commits" >&2
    exit 6
fi

# shellcheck source=tools/audit/audit-range.sh
. "$SCRIPT_DIR/audit-range.sh"
# shellcheck source=tools/audit/wave1-checks.sh
. "$SCRIPT_DIR/wave1-checks.sh"
audit_range_resolve || exit 6

WORK="$(mktemp -d)" || unreadable
trap 'rm -rf "$WORK"' EXIT

# Read the range now, so a lost object fails in seconds and not after the
# builds. A list goes through a file because mapfile hides a failed reader.
audit_range_files '*.rs' > "$WORK/list" || unreadable
mapfile -d '' -t RUST_FILES < "$WORK/list"
audit_range_diff --patch > /dev/null || unreadable

bold "=== wave 1a: pre-commit ==="
if ! pre-commit run --all-files; then
    red "FAIL: pre-commit"
    exit 1
fi
green "PASS: pre-commit"
echo

bold "=== wave 1a: rustfmt + clippy via Docker ==="
if ! ./scripts/check-rust.sh check; then
    red "FAIL: rustfmt/clippy"
    exit 2
fi
green "PASS: rustfmt + clippy"
echo

bold "=== wave 1a: cargo test --workspace via Docker ==="
mkdir -p .cargo-cache/registry .cargo-cache/git
if ! docker run --rm \
    -v "$(pwd)":/workspace \
    -v "$(pwd)/.cargo-cache/registry":/build/.cargo/registry \
    -v "$(pwd)/.cargo-cache/git":/build/.cargo/git \
    -w /workspace \
    -u "$(id -u):$(id -g)" \
    -e HOME=/build \
    ryll-dev cargo test --workspace; then
    red "FAIL: cargo test"
    exit 3
fi
green "PASS: cargo test"
echo

bold "=== wave 1b: mechanical style checks ==="

# 1. No raw println! / eprintln! in non-test source code, read from the
#    working tree. A file that carries the comment `audit-allow-println` is
#    exempt as a whole. The commit that adds such a marker justifies it.
mapfile -t MEMBER_SRC_DIRS < <(workspace_member_src_dirs Cargo.toml)
#    With no directories to scan, the check would pass over nothing.
if [[ ${#MEMBER_SRC_DIRS[@]} -eq 0 ]]; then
    red "FAIL: could not read workspace members from Cargo.toml"
    exit 7
fi
PRINTLN_HITS=$(grep -rn --include='*.rs' -E '^[[:space:]]*(println|eprintln)!' \
    "${MEMBER_SRC_DIRS[@]}" 2>/dev/null \
    | grep -v '/tests/' \
    | python3 "$SCRIPT_DIR/filter-println-hits.py" \
    || true)
if [[ -n "$PRINTLN_HITS" ]]; then
    red "FAIL: raw println!/eprintln! found:"
    echo "$PRINTLN_HITS"
    exit 4
fi
green "PASS: no raw println!/eprintln!"

# 2. No log_message calls outside a verbosity guard. This is about the whole
#    directory and not what changed in it, so it needs no commits to audit,
#    but like every other read of the range it is of the audited head.
CHANNELS_DIR=shakenfist-spice-renderer/src/channels
git ls-tree -r -z --name-only "$AUDIT_RANGE_HEAD" -- "$CHANNELS_DIR" > "$WORK/list" || unreadable
mapfile -d '' -t CHANNEL_FILES < "$WORK/list"
if ((${#CHANNEL_FILES[@]} == 0)); then
    red "FAIL: $CHANNELS_DIR does not exist at $AUDIT_RANGE_HEAD; the log_message check has gone stale"
    exit 7
fi
for file in "${CHANNEL_FILES[@]}"; do
    mkdir -p "$WORK/head/$(dirname "$file")"
    audit_range_show "$file" > "$WORK/head/$file" || unreadable
done
UNGUARDED=$(cd "$WORK/head" && unguarded_log_messages "$CHANNELS_DIR") || scan_failed
if [[ -n "$UNGUARDED" ]]; then
    echo "ADVISORY: possibly-unguarded logging::log_message:"
    echo "$UNGUARDED"
    echo "(verify manually; this heuristic has false positives)"
fi

# 3. Lines over 120 characters in the Rust files the range changed. Advisory.
LONG_LINES=()
for file in "${RUST_FILES[@]}"; do
    found=$(audit_range_show "$file" \
        | FILE="$file" awk 'length > 120 {print ENVIRON["FILE"]":"NR": "length" chars"}'
        exit "${PIPESTATUS[0]}") || unreadable
    [[ -z "$found" ]] || mapfile -t -O "${#LONG_LINES[@]}" LONG_LINES <<< "$found"
done
if ((${#LONG_LINES[@]})); then
    if ((${#LONG_LINES[@]} > 20)); then
        echo "ADVISORY: lines over 120 chars in changed Rust files (showing first 20 of ${#LONG_LINES[@]}):"
    else
        echo "ADVISORY: lines over 120 chars in changed Rust files (${#LONG_LINES[@]} hit(s)):"
    fi
    printf '%s\n' "${LONG_LINES[@]:0:20}"
fi

if ((${#AUDIT_RANGE_MEMBERS[@]})); then
    green "PASS: wave 1b mechanical"
else
    echo "SKIP: the check of changed files, because no commits are audited"
fi
echo

bold "=== wave 1 complete ==="
if ! audit_range_summary; then
    red "FAIL: no commits were audited" >&2
    exit 6
fi
green "all mechanical checks passed; proceed to wave 2 (judgment agents)"
exit 0
