Thanks for your work on this. I appreciate it. Some final
checks before I push.

## How to use this template

The pre-push audit splits into two waves:

**Wave 1 — mechanical.** Build verification, lint,
test suite, and the parts of style conformance that grep
can answer.  Wrapped in a single shell script so it runs
as one tool approval.  Always run wave 1 first; wave 2 is
only worth spending on if wave 1 passes.

**Wave 2 — judgment.** Code-quality, test-coverage,
documentation, and security review.  Some of this is
mechanical (TODO/FIXME/dead-code grep, unsafe block list)
and is wrapped in a second script; the rest needs sub-
agents to read code and apply judgment.  The four
judgment agents are independent and can be spawned in
parallel.

The management session reviews all findings, fixes any
issues, and confirms the push.

## Two ways this runbook is invoked

<!-- shared-block: audit-range-rule v1 -->
Audit range (shared block; do not edit -- the canonical copy lives
in shakenfist/development at
`templates/shared-blocks/audit-range-rule.md`):

- Fetch first. The default range runs from the remote-tracking
  default branch to `HEAD`, with three dots. Never diff against a
  local branch: a stale one silently adds other people's work to the
  audit.
- Write each command's range as
  `"${AUDIT_RANGE:-origin/<default-branch>...HEAD}"`, with this
  repository's default branch spelled out. A bare `$AUDIT_RANGE`
  that is unset leaves `git diff` comparing the working tree with
  the index, which is empty on a clean checkout, so every check
  passes over nothing.
- Work that has already landed is outside the default range. Audit
  it from its recorded landings: `<sha>^1..<sha>` for a merge
  commit, `<first>^..<last>` for commits that landed directly. Read
  several landings one at a time and pool the findings, or read the
  union of their diffs. Never use one span from the first landing to
  the last: it also holds unrelated work.
- A sub-agent's shell inherits nothing. Give every reviewer the
  resolved range, or a patch file made from it, including when
  another document sends a reviewer to a brief in this file.
- Every review reports the insertions and deletions it read. An
  empty diff, or totals that do not match the range, means the work
  was not audited, not that it passed.
<!-- shared-block-end -->

`tools/audit/wave1.sh` and `tools/audit/wave2-mechanical.sh`
read `AUDIT_RANGE` from the environment, through
`tools/audit/audit-range.sh`, and take no arguments. Unset, it
is `origin/develop...HEAD`. Set, it is one range or several
separated by whitespace, and the checks of changes cover all of
them and nothing that landed in between.

The default branch is whichever one `origin` has, read from
`refs/remotes/origin/HEAD`. A clone without that ref asks the
remote each time, so it needs the network; run
`git remote set-head origin -a` once to record it.

**As a pre-push gate.** The classic use: an unpushed
branch, about to become a PR. The range audited is
the default range above, and findings are fixed on the
branch before the push.

**As a master plan's closing phase.** Every master plan
ends with a push-audit phase. That plan's phases each
landed as their own PR, so the audit reads their recorded
landings instead of the default range.

What is wanted is what every phase landed, and the
obvious way to get it does not work. Unrelated work lands
on `develop` between phases, so "everything since the plan
file appeared" is far too wide — measured on
`PLAN-idle-cpu-and-latency`, 340 files and 119 684
insertions against the five phases actually in it — and the
phase branches are gone by then. (That plan is retired;
`docs/plans/index.md` links its text, and the worked example
below is the whole of what it is cited for here.) It has to
be *recorded*:
as each phase of a master plan lands, put what landed it in
the `Merged` column of the plan's *Phase order* table.
Recording it is what makes this phase runnable at all. It
does not go in the `Status` column, which the
`plan-status-vocabulary` shared block reserves for a single
term.

Recording it is what makes the phase *reliable*; it is not
always the only way. Where a plan's phases landed
contiguously on one branch — no unrelated commit
interleaved among them, and so one landing — the range
`<first-plan-commit>^1..<last-plan-commit>` is exact, and
recoverable from `git log` long after the branch is gone.
`PLAN-idle-cpu-and-latency` turned out to be such a case
when its own audit phase ran: all five phases landed in a
single pull request, and `90a954b^1..1c28d6f` isolates them
to 25 files and 1 957 insertions. So when the `Merged`
column is empty, look at how the phases landed before
concluding the diff is unrecoverable.

Two cautions, because the contiguous case is luck rather
than design. Check that nothing unrelated landed *between*
the bounding commits — on that plan, two commits sat just
above the last phase commit and one of them was half in
scope, which is a patch to assemble by hand rather than a
range to widen. And check that the branch carried only the
one plan: that pull request also carried a second plan's
work, entirely below the base, so the merge commit's own
diff was the wrong patch even though the range was right.
When a plan's phases interleave with other work, or a phase
landed directly on `develop` among unrelated commits, only
the recorded `Merged` column will do.

In this repository that is one SHA per phase, because every
phase lands as its own pull request and a merge commit's
diff against its first parent is the whole of it. That is a
property of how ryll merges, not a general rule: the
`plan-push-audit-phase` shared block asks for every commit
of the phase, or its `first..last` range, where a phase
lands directly on the default branch instead. A single
commit is only ever enough when it is a merge commit.

Give the two scripts those merges, in the order they landed:

```
AUDIT_RANGE="$(tools/audit/audit-range.sh <merge-sha> [<merge-sha> ...])" || exit 1
export AUDIT_RANGE
```

Keep those as two lines: `export` on the first would hide a
failure. The script prints one range for each merge. It exits
65 for a commit that is not a merge, one that did not land on
`origin/develop`, or merges out of order, and 69 if it cannot
find the default branch. For commits that landed without a
merge, write `<first>^..<last>` by hand, overlapping no other
range, or its lines are counted twice. Leave out a landing that
changed nothing, which the scripts would refuse, and record
that it was read and empty.

**Do not replace the list with one span from the first merge
to the last.** `PLAN-untrusted-value-sweep` landed as five
merges, `f4526760` (PR #815) through `dfd6d0dd` (#922). Their
union is 59 files and +15,227 / -1,121; the span
`f4526760^1..dfd6d0dd` is 240 files and +51,190 / -12,384 --
four times the diff, with 181 files of unrelated work in it.
(Figures as of that plan's close; they are cited here only
for the ratio.)

The judgment agents get a patch rather than a range. Build it
from the same merges in the session's scratchpad directory --
a per-session working directory outside the repository, so the
patch is neither committed by accident nor left in a
world-readable `/tmp` -- and hand each agent its path, in
place of the `git diff` in its brief:

```
for m in <the phase merge commits>; do
    git diff "$m^1" "$m"
done > <session scratchpad directory>/plan-audit.patch
```

If the *Phase order* table records no commits — true of
every plan written before this convention — reconstruct
what you can from `gh pr list --state merged`,
`git rev-list --first-parent` and the phase plan filenames,
say in the findings how much of the plan you were actually
able to see, and write the commits into the table so the
next audit does not start from nothing. Do not reconstruct
from a path-filtered `git log` alone: it lists the commits
that touched a path without saying which arrived directly
and which arrived inside a pull request, so it will hand
you a commit that came in under a merge and the audit will
then cover one commit of that pull request rather than the
pull request. It will also hand you commits that merely
touched the same paths as some other plan's work, which is
the wrong question — the range wanted is what this plan
did, not what else was going on.

Both scripts exit 6 before their first check if any range
names something that is not a commit here, has its ends
reversed, or changes nothing, or if the default branch cannot
be found. The message says what to write instead. A lost
object, which would otherwise read as nothing found, is exit 6
too.

A default range that changes nothing means the branch has
nothing on it, or has already landed. Wave 1 still runs the
checks that read the whole tree, and then exits 6, because no
commit was audited. Wave 2 has nothing to report on, and
exits 6 at once.

Which files wave 1 reads depends on the check. The ones that
can fail it *on the code* read whatever is checked out:
`pre-commit run --all-files`,
`./scripts/check-rust.sh check`, the Docker
`cargo test --workspace` and the raw
`println!` / `eprintln!` grep. Wave 1's pass/fail verdict is
therefore about the tree it runs in, not about the audited
commits, and in a closing phase a failure in those stages is a
regression on the default branch today rather than a defect in
the audited work -- so run wave 1 from a worktree at the
default branch tip.

The two advisory checks of wave 1, and wave 2's
TODO / FIXME / HACK / XXX scan, read files as of the last
commit in the range instead. Uncommitted changes are not
audited, and both scripts warn when there are some. With
several ranges, that last commit also holds whatever landed
between them. The long-line check and the TODO scan read the
whole of each file the audited work touched, so check that a
hit is the audited work's before acting on it. The
`log_message` check reads the whole channels directory,
whatever the work touched. When it cannot find that directory
at all, that is exit 7, which says the audit has gone stale
rather than that the code is wrong.

`tools/audit/test-audit-range.sh` pins how a range is chosen
and read, and `tools/audit/test-audit-waves.sh` what the two
scripts do with it. Both use scratch repositories, and run in
CI beside shellcheck.

The wave 1b style checks have the same failure mode — a
scan pointed at a directory that no longer exists prints
exactly what a clean scan prints — and
`tools/audit/test-wave1-style.sh` pins them the same way,
against fixture sources with known answers. All three run as
pre-commit hooks on any change under `tools/audit/`.

Three items in the management checklist at the end read
differently here. Findings become their own PR against
`develop` rather than fixes on an unpushed branch; the
commit-history and up-to-date items apply to that
follow-up PR; and "ready to push" becomes "every finding
is fixed, or declined in writing in the master plan".

## Wave 1: Mechanical checks

Run the consolidated script (one approval):

```
git fetch origin develop
tools/audit/wave1.sh
```

It performs (and exits non-zero on any failure):

- `pre-commit run --all-files`
- `./scripts/check-rust.sh check` (rustfmt + clippy via
  Docker)
- `cargo test --workspace` via Docker
- mechanical style checks: no raw `println!`/`eprintln!`
  in non-test source, advisory long-line check on Rust
  files the range changed, advisory check for
  unguarded `logging::log_message` calls.

Exit codes:

| Code | Meaning                                     |
|------|---------------------------------------------|
| 0    | all wave 1 checks passed                    |
| 1    | pre-commit failed                           |
| 2    | rustfmt or clippy failed                    |
| 3    | cargo test failed                           |
| 4    | raw `println!`/`eprintln!` found            |
| 5    | could not `cd` to the repository root       |
| 6    | the audit range is bad, could not be read, or holds no commits, or the script was given an argument |
| 7    | a style check could not find what it scans  |

Code 7 is deliberately not 4.  Four means the code under
audit is wrong; seven means the audit is — the workspace
members would not parse, or the channels directory has
moved again.  A check that cannot find its subject
otherwise reports success, which is how wave 1's only
fatal style check came to miss 46% of the workspace for
months without anyone noticing.

`wave2-mechanical.sh` shares codes 5 and 6, an empty default
range included, and otherwise exits 0; it reports findings as
text rather than as a status.

If wave 1 fails, fix the cause and re-run before
spending on wave 2.

### Style conformance — judgment portion

The script covers what grep can prove.  The remaining
style questions need a sub-agent to read code.

One thing to know before weighing their output.  Judgment
agents agreeing is not verification of a claim about *every*
site.  On `PLAN-idle-cpu-and-latency`'s audit, three agents
independently enumerated 42 paired send/wake-up sites and all
three reported the pairing complete; implementing the fix
found 62 sends against 59 wake-ups, with one event emitting
none at all.  Three readings agreeing made the claim no more
true.  Where a finding is "this invariant holds at every call
site", prefer the structural fix that makes the failure
unwriteable to the enumeration that says it holds, and treat
the enumeration itself as unverified until something
mechanical has counted it.

The judgment questions:

| Setting | Value |
|---------|-------|
| Model | sonnet |
| Effort | low |

**Brief for sub-agent (only if wave 1 passes):**

Check `git diff "${AUDIT_RANGE:-origin/develop...HEAD}"`
(the management session replaces this with the resolved range)
for adherence to project
conventions in `AGENTS.md` and `docs/design-decisions.md`:

- Channel handler conventions: message loop structure,
  ACK handling, channel name prefix on log messages
  (e.g. `"display: ..."`, `"playback: ..."`), and sending
  channel events through `EventSink::emit()` rather than a
  bare `mpsc` send, which is what wakes the renderer (see
  "Event-driven egui repaints rather than a polling cadence" in
  `docs/design-decisions.md`).  The hand-paired `event_tx.send(...)` /
  `repaint_notify.notify_one()` this check used to look for no longer
  exists; an audit of a branch that reintroduces the pair should say so.
- Protocol message conventions: constants in
  `shakenfist-spice-protocol/src/constants.rs`, message
  parsing in `messages/`, name lookups in `logging.rs`.
- Image decompression conventions: header parsing,
  BGRX-to-RGBA conversion, `DecompressedImage` return
  type.
- Field rename / unit-change discipline: did any field
  silently change units (e.g. seconds → ms) without a
  rename or doc comment?

Report a short list of any violations found.  If none,
say "Style checks passed."

## Wave 2: Deeper review

Only run wave 2 after wave 1 passes.

Start with the consolidated mechanical script (one
approval), with the same `AUDIT_RANGE` as wave 1:

```
tools/audit/wave2-mechanical.sh
```

It reports (does not block; never exits non-zero on
findings):

- TODO / FIXME / HACK / XXX in changed source files.
- Newly added `#[allow(dead_code)]` annotations.
- Count of new `#[test]` functions vs Rust files
  changed.
- Documentation files touched (warns if none — the diff
  may have merited doc updates).
- New `unsafe {}` blocks.
- New `.unwrap()` / `.expect()` in changed files (raw
  list — review whether each is in test code or panic-
  safe in production).

Then spawn the judgment agents below.  They can run in
parallel.

### 2a. Code quality

| Setting | Value |
|---------|-------|
| Model | sonnet |
| Effort | medium |

**Brief for sub-agent:**

The mechanical script (`tools/audit/wave2-mechanical.sh`)
already extracted TODO/FIXME comments, new
`#[allow(dead_code)]`, `unsafe{}` blocks, and unwrap/
expect lists.  Take that report as input.

Add the judgment-level review on the diff
(`git diff "${AUDIT_RANGE:-origin/develop...HEAD}"`,
which the management session replaces with the resolved
range):

- **Duplicated code:** Are there significant blocks of
  duplicated logic that the mechanical scan can't see?
  Look for copy-paste patterns across channel handlers
  or message parsers.
- **Missed abstractions:** Should any new code be
  extracted into a shared module?  Look for logic a
  second channel handler or decompressor would likely
  need.
- **Triage the script's raw findings:** for each
  TODO/unwrap/unsafe the mechanical script flagged, say
  blocking or advisory and why.  Skip ones in
  `#[cfg(test)]` blocks.

<!-- shared-block: comment-proportion v2 -->
Comment proportion (shared block; do not edit -- the canonical
copy lives in shakenfist/development at
`templates/shared-blocks/comment-proportion.md`):

- A comment or docstring earns its length by saying what the code
  cannot: the contract, the units, the failure modes, the reason a
  surprising choice is correct. Restating the code in prose is not
  documentation.
- A comment describes the code as it is now. What a block replaced,
  what was removed and which fix came when belong in the commit
  message, not the comment.
- The one exception is a previous mistake that must not be made
  again and that the implementation does not make obvious. It is
  written as the lesson ("do not X: Y happens"), not as the story
  of learning it.
- Measurements, figures, comparisons of alternatives and prose
  about user-visible behaviour go stale in a comment: they belong
  in `docs/`, the comment keeping the conclusion and a pointer.
- When the code a comment describes changes, rewrite the comment to
  fit. A paragraph appended to an existing comment is a finding.
- Treat as candidates any added comment or docstring that is longer
  than the code it documents, and any comment block over roughly
  fifteen lines attached to a body under ten. These are candidates,
  not verdicts -- a subtle algorithm, a public API contract, or a
  hard-won bug explanation can justify the length. In configuration
  (a workflow, an action, an Ansible task) the commented code is
  often one line, so the test is whether each sentence is still a
  constraint on that line.
- Where the length is not justified the finding is advisory, and
  the fix is to cut the restatement rather than delete the comment:
  keep the why, drop the line-by-line narration of the what.
- Where a repository's `source-size-ratchet` baselines comment
  blocks, it ratchets their length alone, so a block the length
  rule accepts can still fail the hook. That asks for a baseline
  entry with a reason in the pull request, not a shorter comment.
<!-- shared-block-end -->

!!! note "In this project"

    The last bullet is enforced here. `tools/comment-block-baseline`
    holds every file with a comment block over fifteen lines, so a
    change that lengthens one, or adds one, fails the
    `source-size-ratchet` hook and its CI job until the file's entry is
    raised by hand. Check that the pull request description gives the
    reason for each raised entry. See "The source size ratchet" in
    `docs/development.md`.

<!-- shared-block: source-file-size v3 -->
Source file size (shared block; do not edit -- the canonical
copy lives in shakenfist/development at
`templates/shared-blocks/source-file-size.md`):

- Where a repository tracks whole-file human review, a file's cost
  is its length times how often it is touched: every change
  discards the review of the whole file, and the next session
  re-reads all of it. That, rather than taste, is why length is
  worth raising in review at all.
- Treat a source file over roughly 800 lines as a candidate to
  split, and one over roughly 1,500 as wanting a stated reason to
  stay whole. These hold whether or not a repository tracks review
  per file: tracking is what makes the cost repeat and become
  measurable, not what makes a long file expensive to read.
- There is no cap, and no file is ever forced to split: a file
  already over 1,500 lines may stay exactly that long. What it may
  not do is grow more than 5% past its baseline entry, and no file
  may cross 1,500, without a reviewed edit to the repository's
  baseline of oversize files -- the ratchet in
  shakenfist/development's `templates/source-size-ratchet/`
  checks that on every commit.
  Raising an entry is allowed: it is the stated reason, asked for
  where a reviewer cannot scroll past it. Where a repository has
  not adopted the ratchet, the push auditor applies the same rule
  by hand.
- The push auditor reads the files the diff touches, not only the
  diff. A branch that grows a file already over 800 lines is a
  finding to raise even when its own addition is small, because
  per-diff review is how slow growth gets past: every step looks
  reasonable on its own. Under 1,500 the finding opens a question
  rather than recording a defect. A raised baseline entry is
  reviewed as the decision it is, and its reason belongs in the
  pull request description.
- Generated files, vendored trees and protocol or data tables are
  exempt: they are not read the way source is, and a tool that
  counts them -- the ratchet included -- is measuring the wrong
  thing, so they belong in its exclusion list, not its baseline.
- Split along a seam that already exists -- one module's public
  entry point, one check, one subcommand, one endpoint -- so that
  a later change touches one of the pieces rather than all of
  them. A file split at a line number rather than at a seam is
  worse than the long file it replaced.
- Length is never reduced by deleting the comments and docstrings
  that explain why the code is the way it is. Those are what make
  a long file reviewable, and trading them for a line count makes
  the review worse while making the number better. A diff that
  shrinks a baselined file by deleting rationale comments or
  docstrings is a finding, not a win: the ratchet counts lines and
  cannot tell the difference, so the reviewer has to. Cut
  duplicated scaffolding first; see `comment-proportion` for what
  earns its length.
<!-- shared-block-end -->

!!! note "In this project"

    ryll has adopted the ratchet from shakenfist/development's
    `templates/source-size-ratchet/`. `tools/source-size-ratchet.py`
    checks every tracked source file against
    `tools/source-size-baseline`, skipping the trees listed in
    `tools/source-size-exclude`, and runs both as a pre-commit hook
    and as the `source size ratchet` CI job, so the auditor no
    longer measures lengths by hand. What the line counter cannot
    see stays with the auditor: whether a raised or added baseline
    entry carries a good reason in the pull request description,
    whether a new exclusion really is generated or vendored, and
    whether a baselined file shrank by losing the rationale
    comments the last bullet protects. ryll also tracks whole-file
    human review in `REVIEWS.md`, so the first bullet's
    repeated-review cost applies here in full.

<!-- shared-block: log-context v1 -->
Log context (shared block; do not edit -- the canonical copy
lives in shakenfist/development at
`templates/shared-blocks/log-context.md`):

- A warning or error about a request, connection or object says
  which one it was, and who asked, using what is in scope at that
  point. "Token is invalid, denying connection" with no client
  address is a finding: nobody can act on it.
- Attach the context once, where the request arrives, and log
  through that logger from then on, adding to it as more becomes
  known. Fields repeated at each call are the ones a new call
  forgets.
- Use the logger's structured fields rather than message text
  where it has them, and the names other components already use
  for the same thing, so that one query follows a request across
  all of them.
- Choose fields by name. Never log a whole request or object: it
  may carry a token, ticket or password.
- A message with no requester or object behind it, such as one
  about startup or configuration, needs none of this.
<!-- shared-block-end -->

<!-- shared-block: embedded-languages v1 -->
Embedded languages (shared block; do not edit -- the canonical
copy lives in shakenfist/development at
`templates/shared-blocks/embedded-languages.md`):

- A program in one language does not live inside a file of another:
  no Python in a shell heredoc or a `python3 -c` string, no shell
  script in a Python string. Linters, type checkers and reviewers
  read a file as the language its name says, so nothing checks the
  embedded program, and the container's quoting rules become traps
  inside it.
- The fix is to do the job in the container's own language, or to
  move the program to a file of its own that takes arguments. Length
  is not a defence: a short program is a short file.
- These are not findings:
  - Shell in a workflow `run:` step, a Makefile recipe or a
    Dockerfile, where the format requires it. More than about five
    lines is a candidate to move into a script, not a finding that
    needs a marker.
  - A short filter in awk, sed or jq, a regular expression or a
    database query: languages made to be written inside another.
  - Inline assembly through a language's own facility for it.
  - Text that is data where it sits: a fixture fed to the tool under
    test, or a template for a file being generated. A program the
    container writes out only in order to run it is not data.
- Anything else needs an exception at the site, in a comment reading
  `audit-ok: embedded-languages -- <reason>`. The reason says why a
  separate file cannot work, such as a script that must reach a host
  as one self-contained file. An embedded program with no marker, or
  a marker whose reason is only brevity or convenience, is a finding.
<!-- shared-block-end -->

<!-- shared-block: python-version-discipline v1 -->
Python version and typing (shared block; do not edit -- the
canonical copy lives in shakenfist/development at
`templates/shared-blocks/python-version-discipline.md`):

- No syntax or standard library API newer than the floor in
  `requires-python`. Structural pattern matching, `X | Y` unions in
  annotations evaluated at runtime, `tomllib`, and
  `datetime.UTC` each raise on an interpreter the package still
  claims to support, and none of them fail in CI when CI runs only
  the newest version. This is the finding to look for first: it is
  a real break on a real user's machine, not a style point.
- New and modified code carries type hints, and mypy is expected to
  be clean over it. A project part way through a staged rollout is
  held to the new code, not to the whole tree.
- Prefer the walrus operator and f-strings where they make the code
  read better, subject to the floor above.
- Raising the floor in `requires-python` is a supported-platforms
  decision, not a convenience: it drops users. If it is genuinely
  right, the platforms table, `requires-python` and
  `constraints.python` in `renovate.json` all move together.
<!-- shared-block-end -->

Report findings as a bullet list.  For each finding,
state the file, line, and whether it's blocking (must
fix before push) or advisory (can address later).

### 2b. Test review

| Setting | Value |
|---------|-------|
| Model | sonnet |
| Effort | medium |

**Brief for sub-agent:**

Review the diff (`git diff "${AUDIT_RANGE:-origin/develop...HEAD}"`,
which the management session replaces with the resolved
range) for test coverage:

- Does every new public function or significant code
  path have test coverage?
- Do the tests include adversarial cases (malformed
  input, empty data, overflow values)?
- Are there any assertions that test implementation
  details rather than behaviour (fragile tests)?
- Are there any new modules or functions with zero test
  coverage that should have at least basic tests?

Also verify:
- All existing tests still pass (wave 1 already
  confirmed this, so just check the wave 1 result).
- If practical, note whether `make test-qemu` should
  be run to verify end-to-end SPICE protocol
  interaction.

<!-- shared-block: functional-test-coverage v1 -->
Functional test coverage (shared block; do not edit -- the
canonical copy lives in shakenfist/development at
`templates/shared-blocks/functional-test-coverage.md`):

- The standard is "do we run the code to do the real thing, and
  does it work as intended". Every subcommand exposed on the command
  line, and every endpoint exposed by an API, should have a test
  that exercises it for real rather than against a mock of itself.
- For a change that adds or alters user-visible behaviour, the
  question to answer is which functional test would have failed
  before it and passes after. If there is none, that is the finding,
  and it is a finding about this change rather than a note for
  later.
- Unit tests are held to no coverage percentage, but a branch that
  is reachable from outside the process and has no test is worth
  naming. Error paths and argument validation are where this bites:
  they are the code most often written once and never run again.
- Mocking the system under test proves nothing. Mock the boundary --
  the network, the clock, the hypervisor -- and let the code being
  tested actually run.
- Where a gap is real but out of scope for the change in hand, say
  so plainly and record it, rather than silently widening the
  change or silently leaving it unsaid.
<!-- shared-block-end -->

<!-- shared-block: test-tooling-separation v1 -->
Test and tooling separation (shared block; do not edit -- the
canonical copy lives in shakenfist/development at
`templates/shared-blocks/test-tooling-separation.md`):

- For each test the change adds or moves, ask what it guards: does
  an operator or user run it, or does only this repository? Tests of
  our own scripts, CI workflows, functional suite helpers, lint
  configuration and documentation checks are of the second kind.
- In a Python package those live in a `tools/` directory beneath the
  package's `tests/`, so that a reader can tell which tests cover
  production code. One among the product tests is a finding.
- What a test guards decides it, not what it imports. A tooling test
  may import product code, and the `test-tooling-separation` audit
  cannot see that it is misplaced, so look for that case.
- Shipped templates, example configuration and deployment roles are
  product. So is a test holding product code and its documentation
  together.
- No product test imports from the tooling tests. A helper both need
  sits above the two.
- This does not apply to a repository whose product is its tooling,
  or to tests which sit outside a Python package.
<!-- shared-block-end -->

!!! note "In this project"

    ryll has no Python package. `tools/test-*.py` and
    `tools/test-*.sh` are the tooling tests the last bullet exempts,
    and product tests live in each crate's `tests/`.

<!-- shared-block: evidence-controls v1 -->
Evidence discipline (shared block; do not edit -- the canonical
copy lives in shakenfist/development at
`templates/shared-blocks/evidence-controls.md`). This applies both to
the change under review and to the findings you report about it:

- A negative result asserted without a positive control is a
  finding. "Not found" and "the query never ran" are
  indistinguishable from the result alone, so a change that reports
  nothing found must also show something being found through the
  same code path. For a pattern-based check, show the pattern
  matching a line you know is present; a judgment review satisfies
  this by naming the files it read.
- A claim says what was compared, not what kind of check was run.
  "Matches HEAD plus the one staged file" is the claim; "verified
  against HEAD" implies more than was done, and the gap between the
  two is where overclaiming lives.
- Where a document asserts a count drawn from a file, the
  reconciliation is an explicit step and the command that did it is
  recorded. A figure and its evidence in separate files drift
  silently, and a reader cannot repeat a check nobody wrote down.
- A checksum proves the bytes are the ones stored. It cannot prove
  the right bytes were stored, so treat integrity and correctness
  as separate questions with separate evidence.
- Coordinating with other agents or sessions follows `docs/swarm.md`
  in shakenfist/development.
<!-- shared-block-end -->

Report findings as a bullet list grouped by file.

### 2c. Documentation review

| Setting | Value |
|---------|-------|
| Model | sonnet |
| Effort | medium |

**Brief for sub-agent:**

Check that documentation matches the current code state.
Read the diff (`git diff "${AUDIT_RANGE:-origin/develop...HEAD}"`,
which the management session replaces with the resolved
range) and verify:

<!-- shared-block: readme-discipline v2 -->
README discipline (shared block; do not edit -- the canonical
copy lives in shakenfist/development at
`templates/shared-blocks/readme-discipline.md`):

- New user-visible features are documented in `docs/` (and
  `ARCHITECTURE.md` / `AGENTS.md` where appropriate), not by
  adding bullets to `README.md`.
- `README.md` is a pitch: what the project is, who it is for,
  minimal installation instructions, a small number of usage
  examples, and curated absolute links into `docs/`. It only
  changes when the pitch, the install story, or the
  documentation links change.
- README growth is itself a finding: if the diff adds README
  content that belongs in `docs/`, flag it as blocking and
  move it.
- A short section near the end that says where to arrange
  paid support, commercial development or sponsorship is part
  of the pitch, not growth. Keep it to a few lines and link to
  the page that holds the details, rather than copying them.
<!-- shared-block-end -->

<!-- shared-block: llm-doc-discipline v1 -->
AGENTS.md and ARCHITECTURE.md discipline (shared block; do not
edit -- the canonical copy lives in shakenfist/development at
`templates/shared-blocks/llm-doc-discipline.md`):

- `AGENTS.md` is a working guide: the conventions, invariants and
  gotchas an agent cannot infer by reading the code, plus curated
  links into `docs/`. It is loaded into every session, so every
  line costs context on every task.
- `ARCHITECTURE.md` is a map: the component inventory, how data
  moves between components, and why the shape is the way it is.
  A deep dive on one subsystem belongs in `docs/`, where humans
  benefit from it too.
- One canonical home per fact. If `docs/` covers it, link to it
  instead of restating it -- and the same rule applies between
  `AGENTS.md` and `ARCHITECTURE.md`.
- Neither file is a reference manual, a runbook, or a changelog.
  CLI flags, configuration keys, wire protocols, step-by-step
  procedures and plan history go to `docs/`.
- Growth in either file is itself a finding: if the diff adds
  content that belongs in `docs/`, flag it as blocking and move
  it.
<!-- shared-block-end -->

<!-- shared-block: diagram-discipline v1 -->
Diagram discipline (shared block; do not edit -- the canonical
copy lives in shakenfist/development at
`templates/shared-blocks/diagram-discipline.md`):

- A diagram of *structure or flow* -- components and the arrows
  between them, an ordered exchange of messages, a state machine
  -- is written as a fenced `mermaid` block, not drawn in ASCII.
  GitHub renders those natively and the mkdocs sites render them
  through `pymdownx.superfences`, so the same source is a picture
  in both places.
- Not every box of characters is a diagram. These stay as plain
  code fences, because mermaid cannot express them and would lose
  what they show: directory and file trees; memory maps, address
  space layouts and register or bit-field diagrams, where column
  alignment carries the meaning; wire-format and on-disk byte
  layouts; captured terminal output; and tables. The test is
  whether the picture is nodes and edges. Something that is a
  table with lines drawn on it is a table.
- Pick the diagram type that matches the claim: `flowchart` for
  components and data flow, `sequenceDiagram` for an ordered
  exchange between parties, `stateDiagram-v2` for a state
  machine, `erDiagram` for data relationships. A sequence drawn
  as a flowchart has thrown away the ordering it existed to show.
- A new ASCII box-and-arrow diagram in the diff is a finding.
  Converting one the diff already touches is in scope; converting
  every other diagram in the file is not, because a sweep is its
  own change and its own review.
<!-- shared-block-end -->

<!-- shared-block: reading-guide-discipline v1 -->
Reading guide discipline (shared block; do not edit -- the
canonical copy lives in shakenfist/development at
`templates/shared-blocks/reading-guide-discipline.md`):

- Where the project carries a reading guide,
  `docs/reading-guide.md` is an order to read its code in and
  what to look at in each file: the invariants a file keeps,
  where a mistake would be subtle, and what to read beside it.
  The top-level `README.md` links it, so somebody who was never
  told finds it anyway. The `reading-guide` consistency
  criterion decides which projects need one; this is what review
  asks of it once it is there.
- A diff that adds, moves, splits or renames a file the guide
  names leaves the guide wrong, and a guide describing code that
  is not there is worse than none. Fixing it belongs in the same
  branch; leaving it is a finding.
- The guide names code by symbol rather than by line number, and
  states the conventions that hold everywhere once, at the
  front, rather than a file at a time.
- **If the guide has to explain something that makes no sense,
  the finding is in the code and not in the guide.** A seam that
  has to be apologised for, a flow the reader is walked around
  rather than through, a file whose contents can only be
  explained by how it came to be: write the explanation down,
  and then raise the refactor it is asking for. A reading guide
  is the cheapest structural review a project gets -- nothing
  else makes somebody state, in order and in prose, what each
  part of the system is for -- and a design that cannot survive
  being stated that way has already told you something.
- That refactor is a finding, not a blocker on the branch under
  review. Say how large it looks and where it should land --
  here, or as a plan of its own -- and leave the decision with
  the operator.
<!-- shared-block-end -->

!!! note "In this project"

    ryll's reading guide is `docs/reading-guide.md`, so this block
    applies: a diff that adds, moves, splits or renames a file the guide
    names updates the guide in the same branch.

<!-- shared-block: plan-phase-references v1 -->
Plan phase references (shared block; do not edit -- the canonical
copy lives in shakenfist/development at
`templates/shared-blocks/plan-phase-references.md`):

- Documentation outside plans directories describes the current
  state of the software, not the history of how it was built. Do
  not write "implemented in phase 5" or "since phase 3 of the
  two-tier CI plan": a reader wants to know whether a feature
  exists, not which phase of which plan delivered it.
- If a documented behaviour is implemented, describe it plainly.
  If it is planned but not yet implemented, link to the master
  plan in `docs/plans/` instead of citing a phase number.
- Reserve the word "phase" for plan documents. A procedural
  document describing a live multi-stage process (a release
  runbook, say) should call its stages "steps" or "stages", so
  that a phase reference in `docs/` is always a plan smell.
- The consistency audit greps `README.md` and `docs/` (excluding
  plans directories) for "phase <number>". Append
  `<!-- audit-ok: phase-reference -->` to a line only when the
  reference is genuinely not about an implementation plan.
<!-- shared-block-end -->

<!-- shared-block: plan-references-in-code v2 -->
Plan references in code (shared block; do not edit -- the
canonical copy lives in shakenfist/development at
`templates/shared-blocks/plan-references-in-code.md`):

- Code, comments, docstrings, test names, fixture descriptions and
  configuration describe the software as it is now. Which plan,
  phase, step or decision produced a line is history, and the plan
  and the commit log already keep it. Do not write "added in phase
  5", "per decision 3", "pending step 5f" or "the phase-4 leaks
  pass": a reader of the code has not read the plan, and the
  number tells them nothing.
- A bare plan label is the same defect as the spelled-out citation:
  `D13`, `P7` (where a phase plan renumbers its decisions to avoid
  colliding with its master plan's), `F5` and `N1` (a survey's
  findings and its census). The citing file usually does not name its
  plan on the same line, so the pointer does not resolve even with
  every plan still in the tree. Retirement erases the referent
  silently: plan retirement rewrites `PLAN-*.md` pointers because
  they are machine-visible, but nothing machine-visible points at a
  bare `D5`.
- Where a comment cites a plan to explain why the code is the way
  it is, the explanation belongs in the comment. Write the reason
  -- the constraint, the measurement, the failure it prevents --
  and drop the citation. A pointer standing in for the reasoning
  costs every reader a detour, and rots when the plan is archived
  or renumbered.
- A plan link is acceptable only for work that is not built yet: a
  deliberate gap or refusal whose lifting is planned, where
  "deferred; see `PLAN-foo.md`" tells the reader the gap is known.
  The link comes out when the work lands. Prefer an issue link
  where one exists, and write a plan in another repository as an
  absolute URL; the `plan-source-references` audit checks that
  these links resolve.
- Plan documents and commit messages may cite phases and decisions
  freely; recording that history is their job.
- "Phase" in its ordinary sense -- a two-phase commit, a compiler's
  link phase -- is not a plan reference.
- A plan reference a diff adds to code is a finding to fix before
  pushing. References on lines the diff does not touch are backlog,
  not findings against the change.
<!-- shared-block-end -->

- `ARCHITECTURE.md` reflects any new or modified
  channels, message types, compression algorithms,
  or the connection model.
- `docs/development.md` reflects any new dependencies or
  build commands, and `AGENTS.md` any new convention an
  agent could not infer by reading the code.
- Plan files in `docs/plans/` are up to date — completed
  phases are marked complete, deferred items are listed.
- If SPICE protocol behaviour changed, note whether
  `shakenfist/kerbside/docs/` needs review.

Report findings as a bullet list. "No documentation
gaps found" is a valid answer.

### 2d. Security review

| Setting | Value |
|---------|-------|
| Model | opus |
| Effort | high |

**Brief for sub-agent:**

Security review of the diff (`git diff "${AUDIT_RANGE:-origin/develop...HEAD}"`,
which the management session replaces with the resolved
range).
This requires careful judgment — read the actual code,
not just the diff summary.

Check for:

- **Input validation:** Could malformed SPICE messages
  cause panics, buffer overflows, or excessive memory
  allocation? Look for unchecked indexing, unbounded
  allocations based on attacker-controlled lengths, and
  arithmetic overflow.
- **Credential handling:** Are user-controlled values
  (connection strings, passwords, certificate paths)
  handled safely? Are passwords logged or stored in
  plaintext?
- **TLS safety:** Is certificate validation correct?
  Are there paths where TLS could be silently
  downgraded? Is the CA cert handling sound?
- **Unsafe code:** Are there any new `unsafe` blocks?
  If so, is the safety invariant documented and sound?
- **Concurrency:** Are there new shared-state patterns
  (Arc, Mutex, atomics)? Could they deadlock or race?
- **Resource exhaustion:** Could a malicious server
  cause unbounded memory growth, file descriptor leaks,
  or CPU spin?

<!-- shared-block: path-traversal-review v1 -->
Path construction from outside data (shared block; do not edit --
the canonical copy lives in shakenfist/development at
`templates/shared-blocks/path-traversal-review.md`):

- Treat as a candidate any filesystem path built from a value the
  process did not choose: a request parameter, an image name, tag or
  digest, a layer path, an archive member name, a filename out of a
  configuration file or a database row.
- The question is not whether the value looks dangerous but whether
  the resulting path is *proved* to stay inside its intended base
  directory. Resolve the joined path with `os.path.realpath()` and
  verify it still starts with the base; a check on the untrusted
  component alone is defeated by symlinks and by encodings the
  check did not anticipate.
- Prefer a helper that cannot be forgotten at a call site --
  `safe_path_join()` in occystrap, or the framework's own
  (`send_from_directory` in Flask) -- over an inline guard repeated
  at each join.
- Archive extraction is the case most often missed: a member name
  inside a tarball or zip is attacker-controlled in exactly the same
  way as a request parameter.
- Where a bare join is correct because every component is
  process-chosen, say so in a comment rather than leaving the
  reader to re-derive it.
<!-- shared-block-end -->

Report findings with severity (critical / high /
medium / low / informational). For each finding, state
the file, line, the vulnerability class, and a
recommended fix.

## Management session checklist

After all agents complete, the management session
should:

- [ ] Wave 1 passed (build, style).
- [ ] Wave 2 findings reviewed.
- [ ] Any blocking findings from 2a/2b/2c have been
      fixed and re-verified.
- [ ] Any security findings from 2d have been assessed
      — critical and high must be fixed before push.
- [ ] The commit history is clean (no fixup commits
      that should be squashed, no accidental files).
- [ ] The branch is up to date with the target branch
      (rebase if needed).
- [ ] Ready to push. (As a master plan's closing phase:
      every finding fixed, or declined in writing in the
      master plan.)

## Merges with no audit record

A merge that was never audited and a merge whose audit was
never written down look the same from the outside, so the
second is recorded here rather than left to be
rediscovered.

Four merges that landed ryll's half of andris's video and
audio work carry no record of a push audit, in their pull
request bodies or in any commit message under the merge:

| Merge | PR | Date | What |
|---|---|---|---|
| `a157ced` | #552 | 2026-10-16 | Ryll's half of andris's video streams |
| `601b9dc` | #554 | 2026-10-16 | Address the ryll#552 review |
| `49072fc` | #557 | 2026-10-16 | Let the H.264 encoder be tuned for video |
| `38c51ef` | #578 | 2026-10-17 | Playback wire types and a stats playback section |

They were not audited, and that is the record. Nothing is
known to be wrong with the code: the three neighbouring
merges for the same programme of work each do record one
(#477, #487 and #534, with their declined items named), and
the four above were reviewed and merged in the ordinary
way. What is missing is the audit, not a finding.

How the gap happened is worth more than the list. That work
was driven by a plan in another repository —
shakenfist/andris's `PLAN-x11-desktop.md`, whose phases 2,
3, 7, 8 and 9 each landed code in both repositories. Its
push-audit phase cites the audit run in ryll's pull request
instead of re-auditing ryll's code under andris's runbook,
which is what the shared convention asks for. That citation
is only as good as the record it points at, and for phases
8 and 9 there was nothing to point at. Andris's plan says
so plainly rather than implying coverage, and tracks this as
ryll's to resolve.

So the convention, for the next programme that spans two
repositories: the repository whose runbook is cited is the
one that has to produce a record, and the citing plan should
name the merge and the record, not the pull request alone.

Auditing the four retrospectively was considered and not
done. The code is two months old and has been through
several releases and a good deal of later work, so an audit
of those diffs now would report against a tree that no
longer looks like the one that merged, which is a different
and weaker exercise than the gate this runbook describes.
If a reason to audit them appears, the patches are
recoverable the usual way — `git diff <merge>^1 <merge>` for
each of the four — and this section is the place to record
the result.

Recorded 2026-12-03, closing shakenfist/ryll#738.
