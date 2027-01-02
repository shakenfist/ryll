#!/usr/bin/env bash
# test-audit-waves.sh — tests for what wave1.sh and wave2-mechanical.sh do
# with the commits they are given.
#
# How AUDIT_RANGE becomes those commits is test-audit-range.sh's to test, and
# the text processing in wave 1b is test-wave1-style.sh's. Each case here runs
# copies of the real scripts in a small clone, because they work on the
# repository they are in. pre-commit, docker and check-rust.sh are stubs that
# record how they were called.
#
# Usage: tools/audit/test-audit-waves.sh
# Exit code: 0 all assertions held, 1 otherwise.

set -uo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"

# An audit exports the range it is reading, and git exports GIT_DIR to a hook,
# which would turn every command here on the real repository.
for inherited in "${!GIT_@}" "${!AUDIT_RANGE@}"; do
    unset "$inherited"
done
export GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_SYSTEM=/dev/null
export GIT_AUTHOR_NAME='Wave Test' GIT_AUTHOR_EMAIL='test@example.com'
export GIT_COMMITTER_NAME='Wave Test' GIT_COMMITTER_EMAIL='test@example.com'

WORK="$(mktemp -d)" || exit 1
trap 'rm -rf "$WORK"' EXIT
FIX="$WORK/clone"
export CALLS="$WORK/calls"
CHANNELS=shakenfist-spice-renderer/src/channels
SPACED='ryll/src/with space.rs'

FAILURES=0
start() { echo "--- $1"; }
ok() { echo "    ok: $1"; }

# fail NAME OUTPUT
fail() {
    echo "    FAIL: $1" >&2
    # shellcheck disable=SC2001  # sed anchors per line; bash patterns cannot
    sed 's/^/        /' <<< "$2" >&2
    FAILURES=$((FAILURES + 1))
}

# same NAME WANTED GOT
same() {
    if [[ "$2" == "$3" ]]; then ok "$1"; else fail "$1" "wanted:
$2
got:
$3"; fi
}

git_in() { git -C "$FIX" "$@"; }

broken() { echo "FAIL: could not build the fixture: $1" >&2; exit 1; }

# write PATH LINE... -- replace a file in the clone.
write() {
    local path="$FIX/$1"
    shift
    mkdir -p "$(dirname "$path")"
    printf '%s\n' "$@" > "$path"
}

commit() {
    git_in add -A
    git_in commit -q -m "$1" || broken "$1"
}

# land NAME -- merge what the caller wrote on branch NAME into develop, and
# leave the range it landed as in LANDED.
land() {
    commit "$1"
    git_in checkout -q develop
    git_in merge -q --no-ff -m "merge $1" "$1" || broken "$1"
    LANDED="$(git_in rev-parse HEAD^1)..$(git_in rev-parse HEAD)"
}

# lose REVISION -- delete the file or directory it names from git's store.
lose() {
    local sha
    sha="$(git_in rev-parse --verify "$1")" || broken "$1"
    rm -f "$FIX/.git/objects/${sha:0:2}/${sha:2}"
    ! git_in cat-file -e "$sha" 2>/dev/null || broken "$1 is still there"
}

# fresh [STATE] -- a new clone, on a branch with nothing on it unless STATE is
# the name of another saved clone.
fresh() {
    rm -rf "$FIX"
    cp -a "$WORK/${1:-pristine}" "$FIX"
}

# run SCRIPT [ARGUMENT...] -- run one of the scripts, leaving OUT, ERR, RC, and
# in $CALLS what it started.
run() {
    local script="$1"
    shift
    : > "$CALLS"
    PATH="$WORK/bin:$PATH" "$FIX/tools/audit/$script" "$@" < /dev/null > "$WORK/out" 2> "$WORK/err"
    RC=$?
    OUT="$(< "$WORK/out")"
    ERR="$(< "$WORK/err")"
}

# expect NAME STATUS [NEEDLE...] -- the last run exited with STATUS and printed
# each NEEDLE, on either stream.
expect() {
    local name="$1" status="$2" needle
    shift 2
    if ((RC != status)); then
        fail "$name" "exit $RC, wanted $status
$OUT
$ERR"
        return
    fi
    for needle in "$@"; do
        if [[ "$OUT
$ERR" != *"$needle"* ]]; then
            fail "$name" "wanted: $needle
$OUT
$ERR"
            return
        fi
    done
    ok "$name"
}

# expect_not NAME NEEDLE... -- the last run printed no NEEDLE.
expect_not() {
    local name="$1" needle
    shift
    for needle in "$@"; do
        if [[ "$OUT
$ERR" == *"$needle"* ]]; then
            fail "$name" "did not want: $needle
$OUT
$ERR"
            return
        fi
    done
    ok "$name"
}

# section HEADING -- what the last run printed under the heading that contains
# HEADING, without empty lines. 'new unsafe' and 'new .unwrap()' are headings.
section() {
    awk -v wanted="$1" '
        /=== / || /^new (unsafe|\.unwrap)/ { inside = index($0, wanted) > 0; next }
        inside && NF
    ' <<< "$OUT"
}

# A stub logs its name and arguments, and fails if they contain FAIL_CALL.
mkdir -p "$WORK/bin"
cat > "$WORK/bin/docker" <<'STUB'
#!/bin/sh
call="$(basename "$0") $*"
echo "$call" >> "$CALLS"
case "$call" in *"${FAIL_CALL:-no such call}"*) exit 9 ;; esac
STUB
chmod +x "$WORK/bin/docker"
cp "$WORK/bin/docker" "$WORK/bin/pre-commit"

# calls -- what the last run started, without the options of docker run.
calls() { sed 's/ run .* ryll-dev / run ryll-dev /' "$CALLS"; }
GATES='pre-commit run --all-files
check-rust.sh check
docker run ryll-dev cargo test --workspace'

git init -q --bare -b develop "$WORK/origin.git" || broken 'the remote'
git clone -q "$WORK/origin.git" "$FIX" 2>/dev/null || broken 'the clone'
git_in checkout -q -B develop
mkdir -p "$FIX/tools/audit" "$FIX/scripts"
for tool in audit-range.sh filter-println-hits.py wave1.sh wave1-checks.sh wave2-mechanical.sh; do
    cp "$SCRIPT_DIR/$tool" "$FIX/tools/audit/" || broken "$tool"
done
cp "$WORK/bin/docker" "$FIX/scripts/check-rust.sh"
write .gitignore .cargo-cache/ __pycache__/
write Cargo.toml '[workspace]' 'members = [' '    "ryll",' ']'
write README.md 'A project.'
write docs/guide.md 'A guide.'
write notes/untouched.txt 'words'
write ryll/src/main.rs 'fn main() {}'
write ryll/src/gone.rs 'fn gone() {} // TODO gone'
write "$CHANNELS/quiet.rs" 'if self.log_config.verbose {' 'logging::log_message(a);' '}'
write "$CHANNELS/deep/loud.rs" 'logging::log_message(b);'
commit base
git_in push -q origin develop || broken 'the push'
git_in remote set-head origin develop
git_in checkout -q -b work
mv "$FIX" "$WORK/pristine"

start 'a range that cannot be audited is refused before anything runs'
fresh
write ryll/src/main.rs 'fn main() {}' 'fn b() {}'
commit work
for script in wave1.sh wave2-mechanical.sh; do
    for bad in 'HEAD..HEAD=changes nothing' 'develop..HEAD HEAD...HEAD=changes nothing' \
            'nosuch..HEAD=nosuch' 'develop..nosuch=nosuch' 'notarange=not a range' \
            ' =only whitespace' 'derivation-failed=derivation-failed'; do
        AUDIT_RANGE="${bad%=*}" run "$script"
        expect "$script: '${bad%=*}'" 6 "${bad##*=}"
        same '  prints nothing on stdout, and starts nothing' '' "$OUT$(calls)"
        expect_not '  and does not go on to read it' 'no range is resolved'
    done
    run "$script" 'develop..HEAD'
    expect "$script: an argument, which would otherwise be ignored" 6 'set AUDIT_RANGE'
    same '  prints nothing on stdout, and starts nothing' '' "$OUT$(calls)"
done
git_in remote remove origin
for script in wave1.sh wave2-mechanical.sh; do
    run "$script"
    expect "$script: no default branch to compare with" 6 "no 'origin' remote"
    same '  prints nothing on stdout, and starts nothing' '' "$OUT$(calls)"
done

start 'a repository that cannot be entered'
fresh
for script in wave1.sh wave2-mechanical.sh; do
    env 'BASH_FUNC_cd%%=() { return 1; }' "$FIX/tools/audit/$script" > "$WORK/out" 2>&1
    same "$script has a status of its own" 5 "$?"
done

start 'a branch with nothing on it does not pass'
fresh
run wave1.sh
expect 'wave 1 fails' 6 'no commits were audited' 'SKIP: the check of changed files' 'WARNING: '
expect_not 'wave 1 does not claim the check of changed files' \
    'PASS: wave 1b' 'all mechanical checks passed'
same 'wave 1 still runs the gates that cover the whole tree' "$GATES" "$(calls)"
expect 'and the log_message check, which does too' 6 "$CHANNELS/deep/loud.rs:1:logging"
run wave2-mechanical.sh
expect 'wave 2 fails' 6 'no commits were audited' 'WARNING: '
same 'wave 2 repeats the warning in its summary' 1 "$(grep -c '^WARNING: ' <<< "$OUT")"
expect_not 'wave 2 claims nothing about what it did not read' '===' '(none)' 'spawn agents'

start 'the default range starts at the remote branch, not a stale local one'
fresh
git_in checkout -q -b foreign develop
write ryll/src/foreign.rs 'fn f() { x.unwrap(); }'
land foreign
git_in push -q origin develop
git_in checkout -q -B work
git_in branch -q -f develop 'develop^1'
write ryll/src/main.rs 'fn main() { y.unwrap(); }'
commit work
write uncommitted.txt 'x'
AUDITED="audited: $(git_in rev-parse HEAD^)..$(git_in rev-parse HEAD)"
run wave2-mechanical.sh
expect 'wave 2 reads this branch' 0 '+fn main() { y.unwrap(); }'
expect_not "and not other people's work" 'x.unwrap()'
expect 'its summary names the commits, and what was left out' 0 "$AUDITED" 'uncommitted changes are not audited'
run wave1.sh
expect 'as does the summary of wave 1' 0 "$AUDITED" 'uncommitted changes are not audited'

# Two landings with somebody else's between them. The second deletes a file,
# and touches one that the first did.
printf -v LONG '// %0125d' 0
fresh
git_in checkout -q -b one develop
write "$SPACED" 'fn s() {}' '// TODO spaced' 'fn t() { a.unwrap(); }' "$LONG"
write ryll/src/main.rs 'fn main() {}' 'fn one() {}'
write docs/guide.md 'Another guide.'
land one
ONE="$LANDED"
git_in checkout -q -b foreign develop
write ryll/src/foreign.rs 'fn f() { x.unwrap(); } // TODO foreign' "$LONG"
write docs/foreign.md 'Not ours.'
write ryll/src/main.rs '// not ours' 'fn main() {}' 'fn one() {}'
land foreign
git_in checkout -q -b two develop
write docs/guide.md 'A third guide.'
write "$SPACED" 'fn s() {}' '// TODO spaced' 'fn t() { a.unwrap(); }' "$LONG" 'fn u() {}'
# Larger than a pipe buffer, so that a grep which stops at the first NUL
# without draining its input would show as a failed read.
{ printf 'TODO \0binary\n'; head -c 200000 /dev/zero; } > "$FIX/blob.bin"
git_in rm -q ryll/src/gone.rs
land two
TWO="$LANDED"
git_in checkout -q -B work
cp -a "$FIX" "$WORK/landed"

start 'both landings are read, and nothing between them'
fresh landed
# Content is read from the last landing and not from what is checked out.
write "$SPACED" '// TODO not committed'
rm "$FIX/ryll/src/main.rs"
AUDIT_RANGE="$ONE $TWO" run wave2-mechanical.sh
expect 'wave 2 completes' 0 'wave 2 mechanical complete'
same 'TODO: read at the head, and a binary file is not text' "$SPACED:2:// TODO spaced" \
    "$(section 'TODO / FIXME')"
same 'unwrap: only what was landed' '1 hit(s):
+fn t() { a.unwrap(); }
(review each: are they panic-safe given the inputs?)' "$(section '.unwrap()')"
same 'Rust files: one that both touched counts once, and one that has gone counts' \
    'new #[test] functions: 0
rust files changed: 3' "$(section 'new test count')"
same 'documentation that both touched is named once' 'docs/guide.md' "$(section 'doc files touched')"
expect_not 'nothing from between the landings' 'foreign' 'not ours'
expect_not 'no file that has gone is opened' 'No such file' 'gone.rs'
expect_not 'a binary file is not mentioned' 'binary file'
AUDIT_RANGE="$ONE $TWO" run wave1.sh
expect 'wave 1 passes' 0 'PASS: wave 1b' 'all mechanical checks passed' "audited: $ONE" "audited: $TWO"
same 'long lines: read at the head, and only in what was landed' \
    "ADVISORY: lines over 120 chars in changed Rust files (1 hit(s)):
$SPACED:4: 128 chars" "$(section 'wave 1b' | grep -A1 'lines over')"

start 'what each check of wave 2 looks for'
fresh
write ryll/src/found.rs '#[allow(dead_code)]' '    #[test]' 'unsafe { a() }' 'x.expect("y");' '++ b.unwrap()'
write ryll/src/unsafe.rs 'fn named_for_a_finding() {}'
write docs/plans/later.md 'TODO in a plan'
write 'docs/naïve.md' 'HACK'
write STYLEGUIDE.md 'Style.'
write AGENTS.md 'XXX, see docs/plans/later.md'
write ARCHITECTURE.md 'todo in lower case, and TODOS'
write ryll/src/main.rs 'fn main() {} // FIXME'
git_in rm -q README.md
commit findings
run wave2-mechanical.sh
expect 'it completes' 0 'mechanical complete' 'spawn agents'
same 'TODO: every marker, but not in plans' 'AGENTS.md:1:XXX, see docs/plans/later.md
docs/naïve.md:1:HACK
ryll/src/main.rs:1:fn main() {} // FIXME' "$(section 'TODO / FIXME')"
same 'dead code' '1 hit(s):
+#[allow(dead_code)]
(consider whether the dead code can be deleted instead)' "$(section 'allow(dead_code)')"
same 'tests and Rust files counted' 'new #[test] functions: 1
rust files changed: 3' "$(section 'new test count')"
same 'documentation, with a deleted file and a name that is not ASCII' 'AGENTS.md
ARCHITECTURE.md
README.md
STYLEGUIDE.md
docs/naïve.md
docs/plans/later.md' "$(section 'doc files touched')"
same 'unsafe, but not in the name of a file' '1 hit(s):
+unsafe { a() }' "$(section 'new unsafe')"
same 'unwrap and expect, on a line that looks like a header too' '2 hit(s):
+x.expect("y");
+++ b.unwrap()
(review each: are they panic-safe given the inputs?)' "$(section '.unwrap()')"

fresh
for ((n = 1; n <= 25; n++)); do
    printf '#[allow(dead_code)] unsafe { x%d.unwrap() }\n' "$n"
done > "$FIX/ryll/src/many.rs"
commit capped
run wave2-mechanical.sh
for list in 'allow(dead_code)=20' 'new unsafe=10' '.unwrap()=20'; do
    same "a list that is cut says so, and is cut: ${list%=*}" "showing first ${list#*=} of 25:
+#[allow(dead_code)] unsafe { x${list#*=}.unwrap() }" \
        "$(section "${list%=*}" | grep -v '^(' | sed -n '1p;$p')"
done
expect 'no documentation touched is a warning' 0 'WARNING: no documentation files touched'
same 'nothing found says so' '(none)' "$(section 'TODO / FIXME')"

fresh
for ((n = 1; n <= 20; n++)); do echo "x$n.unwrap()"; done > "$FIX/ryll/src/many.rs"
commit 'at the cap'
run wave2-mechanical.sh
same 'a list that just fits does not say that it was cut' '20 hit(s):' "$(section '.unwrap()' | head -n 1)"
same 'and nothing found says so' '(none)
(none)' "$(section 'allow(dead_code)')
$(section 'new unsafe')"

# Colour would hide every '+' from the checks. It does not fail.
git_in config color.ui always
git_in config color.diff always
run wave2-mechanical.sh
expect 'the configuration of git does not hide a finding' 0 '20 hit(s):'

start 'what each check of wave 1 looks for'
fresh
write notes/new.txt "$LONG"
commit clean
run wave1.sh
expect 'a clean branch passes' 0 'PASS: wave 1b' 'all mechanical checks passed'
same 'after every gate' "$GATES" "$(calls)"
expect_not 'only Rust is checked for long lines' 'lines over 120'
same 'log_message is read in the whole directory, guarded calls left out' \
    "ADVISORY: possibly-unguarded logging::log_message:
$CHANNELS/deep/loud.rs:1:logging::log_message(b);
(verify manually; this heuristic has false positives)" "$(section 'wave 1b' | grep -A2 'ADVISORY')"

for ((n = 1; n <= 20; n++)); do echo "$LONG"; done > "$FIX/ryll/src/wide.rs"
write ryll/src/wider.rs "$LONG"
write "$CHANNELS/later.rs" 'fn later() {}'
write "$CHANNELS/deep/loud.rs" 'if self.log_config.verbose {' 'logging::log_message(b);' '}'
commit wide
# Neither of these is committed.
write ryll/src/wide.rs 'short'
write "$CHANNELS/quiet.rs" 'logging::log_message(a);'
run wave1.sh
expect 'a list of long lines that is cut says so' 0 '(showing first 20 of 21):' 'ryll/src/wide.rs:20: 128 chars'
expect_not '  and is cut' 'ryll/src/wider.rs:1:'
expect_not 'log_message is read at the head' 'possibly-unguarded'
AUDIT_RANGE='HEAD^^..HEAD^' run wave1.sh
expect 'which need not be what is checked out' 0 "$CHANNELS/deep/loud.rs:1:logging"

fresh
write "$CHANNELS/quiet.rs" 'fn quiet() {}'
write "$CHANNELS/deep/loud.rs" 'fn loud() {}'
commit silent
run wave1.sh
expect 'channels with no log_message call at all are clean' 0 'wave 1 complete'
expect_not '  and nothing is reported' 'possibly-unguarded'

fresh
write ryll/src/main.rs 'fn main() {' '    println!("x");' '}'
commit print
run wave1.sh
expect 'a raw print' 4 'ryll/src/main.rs:2:'
expect_not '  and it stops there' 'ADVISORY' 'wave 1 complete'
write Cargo.toml '[package]'
run wave1.sh
expect 'workspace members that cannot be found' 7 'could not read workspace members'
expect_not '  and it stops there' 'raw println' 'wave 1 complete'

fresh
git_in mv "$CHANNELS" shakenfist-spice-renderer/src/moved
commit moved
run wave1.sh
expect 'a channels directory that has moved' 7 "$CHANNELS does not exist"
expect_not '  and it stops there' 'ADVISORY' 'wave 1 complete'

fresh
write notes/new.txt 'x'
commit work
export FAIL_CALL
while read -r status FAIL_CALL; do
    run wave1.sh
    expect "wave 1 exits $status if '$FAIL_CALL' fails" "$status"
    same '  and stops there' "$FAIL_CALL" "$(calls | tail -n 1 | grep -o "$FAIL_CALL")"
done <<'STATUSES'
1 pre-commit run --all-files
2 check-rust.sh check
3 cargo test --workspace
STATUSES
unset FAIL_CALL

# In each of these the resolver succeeds, and something a check reads is gone.
start 'a range that cannot be read is fatal, and not a clean result'
# stops SCRIPT NAME RANGE HEADING -- it fails, before it prints HEADING.
stops() {
    AUDIT_RANGE="$3" run "$1"
    expect "$1: $2" 6 'FAIL: could not read the audited range'
    same '  which it says on stderr' '' "$(grep 'could not read' <<< "$OUT")"
    expect_not '  and it stops there' "$4" 'mechanical complete' 'wave 1 complete'
}

fresh
write ryll/src/main.rs 'fn main() { changed(); }'
commit work
lose 'HEAD^:ryll/src/main.rs'
stops wave1.sh 'a diff' 'HEAD^..HEAD' 'wave 1a'
same '  having started nothing' '' "$(calls)"
stops wave2-mechanical.sh 'a diff' 'HEAD^..HEAD' 'wave 2a'

fresh
write notes/new.txt 'x'
commit work
lose "HEAD:$CHANNELS/deep"
stops wave1.sh 'the list of changed files' 'HEAD^..HEAD' 'wave 1a'
same '  having started nothing' '' "$(calls)"
stops wave2-mechanical.sh 'the list of changed files' 'HEAD^..HEAD' 'allow(dead_code)'

# A blob that no landing's diff opens: it belongs to the commit between them.
fresh landed
lose 'HEAD:ryll/src/main.rs'
stops wave1.sh 'the content of a changed file' "$ONE $TWO" 'lines over'
stops wave2-mechanical.sh 'the content of a changed file' "$ONE $TWO" 'allow(dead_code)'

# With no commits to audit, the log_message check is the first to read this.
fresh
lose "HEAD:$CHANNELS/deep/loud.rs"
stops wave1.sh 'the content of a channel' '' 'possibly-unguarded'

# What is left cannot be made to fail alone by losing an object, because an
# earlier read opens it too. So git itself fails, for one command.
cat > "$WORK/bin/git" <<STUB
#!/bin/sh
case "\$*" in *"\${FAIL_GIT:-no such command}") exit 1 ;; esac
exec "$(command -v git)" "\$@"
STUB
chmod +x "$WORK/bin/git"
fresh
write ryll/src/main.rs 'fn main() { changed(); }'
commit work
RANGE="$(git_in rev-parse HEAD^)..$(git_in rev-parse HEAD)"
export FAIL_GIT="--name-only ${RANGE#*..} -- $CHANNELS"
stops wave1.sh 'the list of channels' "$RANGE" 'does not exist'
FAIL_GIT="--name-only $RANGE -- *.rs"
stops wave2-mechanical.sh 'the names of the Rust files' "$RANGE" 'rust files changed'
FAIL_GIT="--name-only $RANGE --"
stops wave2-mechanical.sh 'the names of all files' "$RANGE" 'no documentation'
unset FAIL_GIT

# The same for the two programs that do the log_message scan. The stub reads
# its input first, or a failing awk would show only as grep's broken pipe.
for tool in grep awk; do
    cat > "$WORK/bin/$tool" <<STUB
#!/bin/sh
case "\$*" in *log_message*) cat > /dev/null; exit 2 ;; esac
exec "$(command -v "$tool")" "\$@"
STUB
    chmod +x "$WORK/bin/$tool"
    AUDIT_RANGE="$RANGE" run wave1.sh
    expect "wave1.sh: the log_message scan, if $tool fails" 7 'FAIL: the log_message scan itself failed'
    expect_not '  and it stops there' 'possibly-unguarded' 'wave 1 complete'
    rm "$WORK/bin/$tool"
done
run wave1.sh
expect 'with nothing failing, wave 1 completes' 0 'wave 1 complete'
run wave2-mechanical.sh
expect 'and so does wave 2' 0 'mechanical complete'

if ((FAILURES)); then
    echo "$FAILURES failure(s)" >&2
    exit 1
fi
echo 'all audit-wave tests passed'
