# Phase 6: Push audit

Parent plan: [PLAN-untrusted-value-sweep.md](PLAN-untrusted-value-sweep.md)

## Goal

Run `PUSH-AUDIT.md` over the whole of the untrusted-value sweep --
five phases that landed as five separate pull requests -- and
resolve or decline every finding in writing. This is the plan's
closing phase.

## Planning effort

**Medium.** The runbook is written and three earlier closing audits
in this repository set the shape:
[`PLAN-decoder-hardening` phase 2](PLAN-decoder-hardening-phase-02-push-audit.md),
[`PLAN-stream-caps-and-flap` phase 18](PLAN-stream-caps-and-flap-phase-18-push-audit.md)
and [`PLAN-app-split` phase 7](PLAN-app-split-phase-07-push-audit.md).
The judgment that is new here is the range: this is the first plan
in the repository whose phases landed as *five* merge commits with
unrelated work interleaved between them, and the runbook's
procedure for that case costs more than it needs to. The steps
carry their own effort levels.

## Scope

In:

- Wave 1 and wave 2 of `PUSH-AUDIT.md` over the five recorded
  phase merges.
- Triage of every finding against current `develop`.
- A fix-or-decline decision for each finding, recorded in the
  master plan.

Out:

- **Fixing the findings.** Under the `plan-push-audit-phase` shared
  block they land as their own pull request; this phase decides and
  records.
- **The two gaps phase 5 recorded as decision 5's shortfall.** The
  property gate does not catch phase 1's playback refusal, because
  `drive_one` scores a handler by `result.is_ok()` and that refusal
  returns `Ok(())`; and it does not catch the webdav backpressure
  drop. Both are stated in the phase 5 plan around line 692 and
  neither is a defect the audit discovers -- they are declined work
  with a written reason. Closing either is a change to the gate's
  design. The audit may still raise them as findings; if it does,
  step 6f records that they are already declined rather than
  deciding them twice.
- **Review-coverage staleness.** Thirty of the 59 audited files
  carry no `REVIEWS.md` mark. The `plan-phase-landing` shared block
  forbids pruning or regenerating `REVIEWS.md` in a pull request
  that changes code or documentation, and issue #841 ("Consistency:
  Human review coverage") already tracks the backlog.
- **ryll#499.** The issue asks for `openh264` to be made optional
  and commit `6c719a70` did it; the issue was never closed. It is
  not this plan's work and not a finding. It is named here so the
  next reader does not re-derive it.

## What the survey found

Two sub-agents ran: a completion check over phase 5 and a survey of
this phase's premises. **No claim in the master plan's phase 6
section was false.** That is a real result and it is unusual -- the
three-line section says only that `PUSH-AUDIT.md` runs over the
accumulated diff, which is exactly what is about to happen. The
section's claims that `Merged` is the table's last column and that
every phase here lands as one merge commit both hold.

What the survey found instead was in the *runbook*, not the plan,
and it is the reason this phase's steps depart from it. See
decision 1.

### Phase 5 is complete

| Check | Result |
|-------|--------|
| Master plan and `index.md` agree | Both `In progress`; set `Complete` in this branch's close-out commit |
| On `develop` | PR #922 merged 2026-12-13 as `dfd6d0dd`; all 11 commits under it are ancestors of `develop` |
| Leftover branch or worktree | None, local or remote; the remote branch is gone |
| Deferred work | kerbside#825 open and referenced at `PLAN-untrusted-value-sweep.md:998`; *Future work* gates the consistency audit at `:998-1004` |
| Decision 5 | Recorded as met in part, with the shortfall stated rather than rounded up, in the phase 5 plan around line 692 |

Definition-of-done spot checks against the merged tree: all seven
channels carry `async fn handle_message(&mut self, msg_type: u16,
payload: &[u8]) -> Result<()>`; `test_support.rs` is gated at
`channels/mod.rs:10-11` and `harness` is absent from the crate's
`default` list (`shakenfist-spice-renderer/Cargo.toml:23`, with
`harness = []` at `:76`); `channel_properties!` is instantiated
seven times in `properties.rs`; `tools/fuzz-targets.sh` lists
`fuzz_handler_dispatch` last of twelve; the fuzz `Cargo.lock` holds
no `mozjpeg`, `openh264`, `alsa` or `cpal`; `Makefile:684` carries
`-malloc_limit_mb=1024` with its reason at `:648-655`; and the
control-socket version reads `1.9` in all four places that state it.

One done-criterion failed as written and is recorded as failed: the
clause asking that step 5a edit no file under a `#[cfg(test)]`
module. Commit `98636b1e` renamed five call sites inside
`#[cfg(test)]` modules in `inputs.rs`. All five change only
`handle_server_message` to `handle_message`, with arguments and
asserted payloads untouched, and `git grep handle_server_message`
now finds nothing. The criterion's intent held; its wording did not.

### Two commits landed after the pull request was opened

PR #922 was opened at `ce7ce043` and merged at `0bdc0a52`. Two
commits were added in between, and neither is described anywhere in
the phase 5 plan's step table:

- `bc55375c` "Drain the test peer by reading, not polling." Merge CI
  failed on macOS: the webdav liveness property reported "accepted
  PING, never sent PONG" although the channel had sent it.
  `peer_drain` used tokio's `try_read`, which returns `WouldBlock`
  without a syscall until the IO driver has set its readiness flag,
  so the race reproduces on Linux too. The fix makes `peer_drain`
  async under a new `PEER_DRAIN_QUIET` of one second, and adds
  `peer_drain_sees_a_write_with_no_intervening_await`, which fails
  against the old helper deterministically. It raised
  `properties.rs`'s size baseline from 1,820 to 1,877 rather than
  splitting the file.
- `0bdc0a52` "Record the harness's readiness race." Documentation
  only: 33 lines of execution notes recording the above as the third
  instance of "a gate that does not run looks like a gate that
  passes".

**The mutation table predates that fix and was not re-run.** The
four kills stand on reasoning rather than on a second run: a
truncated drain can only under-count, and the two survivors are not
rate-based -- playback is an `Ok(())` refusal and webdav was caught
by its own tests. The audit does not re-run the mutation check, but
step 6d's test reviewer is told this so it can judge whether the
reasoning holds.

### The audit range: five merges, and a shortcut four times too wide

Every figure below was reproduced in the management session.

| Phase | Merge | PR | Files | Shortstat |
|---|---|---|---|---|
| 1 | `f4526760` | #815 | 20 | +1,518 / -29 |
| 2 | `74e1682d` | #826 | 3 | +2,059 / -14 |
| 3 | `320fd498` | #843 | 23 | +4,094 / -175 |
| 4 | `50283f61` | #900 | 22 | +1,697 / -216 |
| 5 | `dfd6d0dd` | #922 | 28 | +5,859 / -687 |
| **Union** | | | **59** | **+15,227 / -1,121** |

`PUSH-AUDIT.md:102-109` tells the auditor to give the scripts the
outer bounds, `AUDIT_BASE=<first merge>^1 AUDIT_HEAD=<last merge>`.
Here that is `f4526760^1..dfd6d0dd`: **240 files, +51,190 /
-12,384**. The runbook is not wrong about this and does not hide it
-- `:111-115` says in its own words to "read the scripts' output as
a superset and check each hit against the patch before acting on
it". But the superset is four times the real diff, and the 181
extra files are CI workflows, renovate bumps, `Cargo.toml` churn
and other plans' work. Decision 1 pays a different price instead.

**Every commit in all five merges belongs to this plan.** Checked
by listing `git log --no-merges <m>^1..<m>` for each: the only
commits that are not step work are this plan's own phase plans and
its close-out commits. Nothing foreign needs filtering out of the
patch, which is the failure
[`PLAN-stream-caps-and-flap` phase 18](PLAN-stream-caps-and-flap-phase-18-push-audit.md)
hit with five foreign commits in its range.

Phase 1 is the one to look at twice, because it landed from a
branch named `content-validation` rather than after the plan, and
the master plan records it as "This file, steps below" rather than
as a phase file. Its seven commits are all this plan's: the
`PLAYBACK_START` refusal, the text sanitiser, the two review-round
follow-ups, the `starts_refused` counter and its control-socket
report, and the plan itself.

### The audited files by area

| Area | Files | Notes |
|---|---|---|
| Renderer | 21 | The bulk of the churn: `properties.rs` (1,877 lines, new), `webdav.rs` (+1,238), `playback.rs` (+889), `tests/handler_allocation.rs` (452, new) |
| Documentation | 12 | `AGENTS.md`, `STYLEGUIDE.md` and ten pages under `docs/` |
| Protocol | 9 | Including the whole `fuzz/` target and `text.rs` |
| Plan prose | 7 | About 5,600 lines; see decision 4 |
| Client | 3 | `ryll/src/main.rs`, `ryll/src/web/cursor.rs`, `shakenfist-spice-rdp/src/clipboard.rs` |
| Other | 7 | `Makefile`, `.github/workflows/fuzz.yml`, `Cargo.lock`, `tools/`, `glz.rs`, `shakenfist-spice-webrtc/src/bridge.rs` |

Files touched by the most phases are where the phases interacted,
which is the whole reason the shared block asks for the accumulated
diff rather than one phase at a time: `docs/plans/index.md` and the
master plan (five phases each), then `tools/source-size-baseline`,
`docs/spice-protocol.md` and `STYLEGUIDE.md` (four each), then
`snapshots.rs`, `usbredir.rs`, `playback.rs`,
`docs/troubleshooting.md` and `docs/channel-diagnostics-audit.md`
(three each).

### Wave 1 does not audit the range

`PUSH-AUDIT.md:156-158` says content-scanning checks read each file
at `AUDIT_HEAD`. That is true of the TODO scan, the long-line check
and the `log_message` snapshot, and **false of everything else in
wave 1**: `pre-commit run --all-files` (`wave1.sh:62`),
`./scripts/check-rust.sh check` (`:69`), the Docker `cargo test
--workspace` (`:79-86`) and the raw-`println!` grep (`:116-121`)
all run against whatever is checked out. The runbook does not say
so. Decision 2 follows from it.

### What the audit is likely to find

- **The source-size ratchet passes.** `python3 -I
  tools/source-size-ratchet.py` exits 0 on `develop`, all 25
  baseline entries equal the tree, and nothing is over threshold.
  Comment blocks are not enforced here -- there is no
  `tools/comment-block-baseline` -- and 118 blocks exceed fifteen
  lines, which the ratchet reports as a note.
- **No TODO, FIXME, HACK or XXX markers**, either in the audited
  files at `develop` or on any added line of the five diffs.
- **Review coverage is stale**, as set out under Scope. Out of scope.
- **No local consistency-audit entry point.** It runs in
  `shakenfist/development` and files issues; #841 is the only open
  one, and it is the review-coverage backlog.

## Decisions

1. **The scripts get five exact ranges, not the runbook's outer
   bounds.** `wave2-mechanical.sh` reads only git and costs nothing
   to run five times, once per merge with `AUDIT_BASE=<m>^1
   AUDIT_HEAD=<m>`. Five exact runs delete the filtering step that
   the outer range would make necessary -- 181 foreign files' worth
   of it -- and remove the risk that a hit from someone else's work
   is acted on as this plan's.

   **This is the decision most open to argument**, because the
   runbook is this repository's authority on the procedure and this
   phase exists to run it. A reviewer could fairly say that
   deviating from the runbook inside the audit phase is the wrong
   place to innovate, and that the documented superset-then-filter
   path is what the next auditor will expect to find. Three things
   answer that. The runbook's advice is for the scripts' convenience
   ("the two scripts want a range rather than a patch"), not a claim
   that the outer range is the right thing to audit. The exact runs
   produce a strict subset of the superset's hits, so nothing is
   lost. And the superset's cost is not evenly spread: at four times
   the diff it is the TODO and style scans that fill with other
   people's lines, which is exactly where a tired auditor stops
   checking. Step 6g writes the result back into `PUSH-AUDIT.md` so
   the next multi-merge plan inherits the cheaper path rather than
   rediscovering it.

2. **Wave 1 runs once, from this worktree at `develop` tip, and its
   verdict is about today's tree.** Running it five times would run
   the same `pre-commit`, clippy and `cargo test --workspace` five
   times over one checkout and call the results five different
   things. Its range-scoped parts -- the empty-range guard and the
   long-line check -- are the only pieces a per-phase run would
   change, and step 6a covers those from the patch instead. A wave 1
   failure is therefore a regression on `develop` today, not a
   defect in this plan, and step 6b must say which it is.

3. **The judgment agents review the patch as it was; one triage step
   maps findings onto today's code.** This is the split all three
   earlier closing audits used. Asking six reviewers to each also
   check current `develop` repeats that work six times and mixes two
   questions in every report.

4. **The judgment patch excludes `docs/plans/`, and the mechanical
   scans do not.** About 5,600 of the 15,227 added lines are this
   plan's own prose. Handing it to six judgment agents has them
   re-reading, as a diff, the plan they were briefed from. The
   mechanical scans still cover all 59 files, because the
   secret-and-private-hostname check is exactly the check that must
   not have a hole in it. Two plan files are read by a judgment
   agent for a specific reason rather than excluded blindly:
   `docs/plans/index.md` and `docs/plans/order.yml`, whose rows five
   phases rewrote, go to the documentation reviewer in step 6d.

5. **Six judgment agents, split by area.** At 59 files this is
   between decoder-hardening's 22 (one agent per area) and stream
   caps' 64 (five area patches). The renderer alone is 21 files and
   holds `properties.rs`, `webdav.rs` and `playback.rs`, so it gets
   its own code-quality and security agents.

6. **The security review is the one that matters, and gets opus at
   high effort, twice.** This plan is a security plan: its whole
   subject is values a hostile server chooses. The question is not
   "is this code safe" but "does each bound actually bound, and did
   any refusal open a new path" -- an off-by-one in a cap, a
   sanitiser that misses a class, a refusal a server can drive to
   flood the log, a queue bound that drops the wrong message.

7. **Findings land in a separate pull request, after this one.**
   This branch carries the close-out, the plan and the execution
   record. If nothing needs a code change, this branch sets the plan
   `Complete` itself and records no `Merged` cell for this phase,
   per `plan-phase-landing`. If the findings are one or two small
   edits, the management session raises folding them in at step 6f
   rather than settling it now.

## Steps

Steps 6a to 6e produce findings recorded in this file, not code.
`$PATCH` is `<scratchpad>/uvs-audit.patch` and `$AREA` is
`<scratchpad>/uvs-<area>.patch`, in the scratchpad directory of the
session running the phase; write their absolute paths into each
brief. The runbook's own example writes to `/tmp`, which this
machine's conventions replace with the session scratchpad.

The five merges, in order, are `f4526760` `74e1682d` `320fd498`
`50283f61` `dfd6d0dd`.

| Step | Effort | Model | Isolation | Brief for sub-agent |
|------|--------|-------|-----------|---------------------|
| 6a | low | sonnet | none | Assemble the patches and run wave 2 mechanical five times. First `for m in f4526760 74e1682d 320fd498 50283f61 dfd6d0dd; do git diff "$m^1" "$m"; done > $PATCH`. **Gate:** `git diff --shortstat` per merge must read exactly 20 files/+1,518/-29, 3/+2,059/-14, 23/+4,094/-175, 22/+1,697/-216 and 28/+5,859/-687, and the union of `git diff --name-only` must be 59 files. If any figure differs, stop and report: every later step depends on the range. Then build five area patches from the same five ranges with `-- <paths>`: `renderer` (`shakenfist-spice-renderer/`), `protocol` (`shakenfist-spice-protocol/`), `client` (`ryll/ shakenfist-spice-rdp/ shakenfist-spice-webrtc/ shakenfist-spice-compression/`), `docs` (`AGENTS.md STYLEGUIDE.md docs/` excluding `docs/plans/`, plus `docs/plans/index.md` and `docs/plans/order.yml`), and `other` (`Makefile .github/ Cargo.lock tools/`). Print the set difference between the union of the area patches and the 59 files to prove the only files left out are the five phase-plan bodies and the master plan. Then run `AUDIT_BASE="$m^1" AUDIT_HEAD="$m" tools/audit/wave2-mechanical.sh` for each of the five and report each run's output verbatim with its exit code. Note that with `AUDIT_HEAD=<m>` the TODO scan reads files as of that merge, so a hit may have been fixed by a later phase -- report hits, do not fix any, and check each against `$PATCH`. Do not interpret anything else; this step assembles and runs. |
| 6b | low | sonnet | none | Run wave 1 once, from this worktree, as a **background task** under `timeout 3600` -- the Docker build and test cycle is long and `docker images ryll-dev` may print nothing, in which case the image is built on first use. Command: `AUDIT_BASE=f4526760^1 AUDIT_HEAD=dfd6d0dd timeout 3600 tools/audit/wave1.sh`. Exit codes are tabulated in `PUSH-AUDIT.md`. Three things to know before reading the output. (i) `pre-commit run --all-files`, `scripts/check-rust.sh check`, the Docker `cargo test --workspace` and the raw-`println!` grep all run against the **current checkout**, not the range, so a failure there is a regression on `develop` today -- say which it is. (ii) The range-scoped long-line and `log_message` checks read file content at `dfd6d0dd`, and because the explicit range here is the 240-file superset, those hits include other plans' files: report every hit with its file, and mark which fall inside the 59 audited files. (iii) On exit 1 to 3, stop and report; do not go on. Report the exit code and every non-pass line. |
| 6c | medium | sonnet | none | The runbook's *Style conformance -- judgment portion* against `$PATCH`. Four areas deserve particular attention in this plan. (i) Every refusal added across five phases should log with a channel-prefixed `warn_once!` key that names its channel and its failure, the way the existing keys do -- list any that use plain `warn!`, or whose key is too broad to tell two refusals apart. (ii) Counter names: five phases added snapshot counters (`starts_refused` and the webdav and usbredir counters among them); check each is named for what it counts and is published consistently. (iii) No plan phase or decision citations in code or documentation -- this repository forbids them, and five phases of prose is where one leaks. (iv) Any field that changed units without a rename. Report a short list, or "Style checks passed." |
| 6d | medium-to-high | sonnet (2a, 2b, 2c), opus (2d) | none | Six judgment agents from `PUSH-AUDIT.md`, run in parallel, each given an **area patch path** and the step 6c report. All six: the patches span 2026-09 to 2026-12; report what the patch shows and do **not** check it against the current tree, which is step 6e's job. Use the runbook's briefs with these additions. **2a-1 (code quality, renderer):** five phases added bounds to seven channels from the same template -- look for a guard written five times that should be one helper, and for comments longer than the guard they explain, per the `comment-proportion` rule. `properties.rs` is 1,877 new lines built from a `channel_properties!` macro instantiated seven times: judge whether the macro earns its complexity. **2a-2 (code quality, protocol + client + other):** `text.rs`'s sanitiser, `proxy.rs`, the RDP clipboard bound and the web cursor clamp were written by different phases to solve the same shape of problem; say whether they should share code. **2b (test review, whole code patch):** each bound and refusal these five phases added should have a regression test that fails on the old code; map test to bound and name any bound without one. Phase 5's mutation table claims four kills with the per-fix tests disabled, and the two survivors are recorded as declined work -- **the table was produced before `bc55375c` fixed a readiness race in the test harness and was not re-run**; judge whether the reasoning that the kills still stand (a truncated drain can only under-count, and neither survivor is rate-based) actually holds. **2c (documentation review, docs patch):** `docs/spice-protocol.md`, `STYLEGUIDE.md`, `AGENTS.md`, `docs/troubleshooting.md`, `docs/channel-diagnostics-audit.md`, `docs/development.md` and `docs/ci.md` must agree with each other and with the code, and none may quote a cap's value where the code is the authority. Check the control-socket version agrees everywhere it is stated. Also check `docs/plans/index.md`'s row for this plan and `docs/plans/order.yml`, which five phases rewrote. **2d-1 (security, opus, high, renderer):** the highest-value target. For each bound these phases added to the seven channels, say whether it actually bounds and whether the refusal opened anything new: the webdav closed-id hold and its write queue, the usbredir decompression refusal, the SCSI data-out overshoot check, the `STREAM_ACTIVATE_REPORT` window floor, the GLZ cross-reference budget, the `CHANNELS_LIST` length bound, and the playback `START` refusal. Check whether a hostile server can drive any new `warn_once!` site or counter to unbounded growth, and whether the `harness` feature can reach a build where it is not meant to be. **2d-2 (security, opus, high, protocol + client):** `text.rs`'s `sanitise_untrusted` -- does it cover every class it claims, including the bidi set and the two mandatory line separators, and can a server construct text that escapes it; `proxy.rs`; the Opus forward gated on ryll's own decode; the clipboard bound in the guest-to-client direction and whether the other direction is still unbounded; the web cursor clamp against the RDP one. Severity per the runbook. |
| 6e | high | opus | none | Triage. Take every finding from 6a, 6b, 6c and 6d and classify each against **current `develop`** as `still-present`, `already-fixed` or `moved`. All 59 audited files are still at the same paths. The drift is uneven: phase 1's files have had three months of other work over them, phase 5's barely any. A finding you cannot locate is `already-fixed` **only** if you can name the commit that fixed it; otherwise it stays `still-present` for a human look. Two findings are already decided and must be marked as such rather than re-opened: the property gate's blindness to an `Ok(())` refusal, and the webdav backpressure drop -- both are declined in writing in the phase 5 plan around line 692. Output one table: finding, source agent, severity, status, current file and line, and for `already-fixed` the fixing commit. |
| 6f | medium | opus | none | Management step, not a sub-agent step. Decide fix-or-decline for each `still-present` finding and record the outcome in the master plan under a new *Items deferred from the push audit* heading, in the shape `PLAN-decoder-hardening.md` uses. Every declination gives a reason. Record the wave exit codes, the wave 2 output summarised, and the 6e table in this file under an *Execution record* heading. Update the master plan's *Bugs fixed during this work* if the audit adds any. If nothing needs a code change, say so in one sentence and set the plan `Complete` in both the Execution table and `index.md` on this branch; otherwise leave it `In progress` and open the findings pull request after this one merges. Raise decision 7's fold-in question with the operator if the findings are one or two small edits. Commit subject: "Record the untrusted-value sweep push audit." |
| 6g | low | sonnet | none | Write decision 1's result back into `PUSH-AUDIT.md`, in its *Two ways this runbook is invoked* section near `:102-115`. Two corrections, both load-bearing for the next multi-merge plan. (i) Where a plan landed as several merges, `wave2-mechanical.sh` reads only git and is cheap, so it is run once per merge with the exact `<m>^1..<m>` range rather than once over the outer bounds; give this plan's numbers as the worked example -- five merges, 59 files and +15,227 against the outer range's 240 files and +51,190. Keep the superset-and-filter paragraph for `wave1.sh`, which cannot be run per merge for the reason in (ii). (ii) The claim at `:156-158` that content-scanning checks read at `AUDIT_HEAD` is true only of the TODO, long-line and `log_message` checks; say plainly that `pre-commit`, clippy, `cargo test --workspace` and the raw-`println!` grep run against the checkout, so wave 1's verdict is about the tree it runs in and not about the range. Also change the `/tmp/plan-audit.patch` example at `:99` to the session scratchpad. Do not touch the three shared blocks, whose canonical copies live in `shakenfist/development`. Own commit, subject "Correct the runbook on multi-merge ranges." |

## Risks and mitigations

- **A clean audit for the wrong reason.** An empty or wrong range
  reads as no findings, and this is the failure the whole phase
  exists to prevent. Step 6a gates on five exact shortstats and the
  59-file union before anything else runs; the management session
  checks the 6a report states those figures before starting 6d.
- **Wave 1 fails for reasons that have nothing to do with this
  plan.** It runs against today's tree. Step 6b must say which kind
  of failure it is; a `develop` regression is reported and handled
  outside this phase, and it does not block wave 2, which only
  reads git.
- **The superset's style hits are read as this plan's.** Step 6b
  runs wave 1 on the 240-file outer range, so its long-line and
  `log_message` hits include other plans' files. The brief requires
  each hit to be marked inside or outside the 59, and the management
  session spot-checks two before accepting the report.
- **Stale findings from phase 1.** Three months of unrelated work
  has gone over `playback.rs`, `main_channel.rs` and
  `docs/spice-protocol.md` since `f4526760`. Step 6e exists to stop
  a finding being acted on at old line numbers, and its "name the
  fixing commit" rule stops one being waved away as fixed. The
  management session spot-checks two `already-fixed` claims.
- **The two declined gaps are re-litigated.** The security agents
  are well placed to find exactly the two things phase 5 already
  declined, and an audit that re-opens a decided question burns the
  triage step's credibility. Step 6e marks both as decided; step 6f
  records rather than re-decides.
- **Six agents is more review than 59 files need.** The area split
  could be three agents. The case for six is that the renderer is a
  third of the files and carries all of the concurrency, and that
  the security question is the plan's whole subject. If 6d's reports
  overlap heavily, that is worth recording for the next audit.

## Definition of done

- The five per-merge shortstats and the 59-file union in this
  plan's survey section are reproduced by step 6a and recorded in
  the execution record. The two sets of numbers are equal.
- The execution record holds wave 1's exit code, the five wave 2
  runs' exit codes and output in summary, and the step 6e triage
  table.
- Every row of the 6e table marked `still-present` appears under
  *Items deferred from the push audit* in the master plan, as
  fixed, to be fixed in the findings pull request, or declined with
  a reason. Checkable by counting: the two numbers are equal.
- The two findings phase 5 already declined appear in the 6e table
  marked as decided, not as new findings, if the agents raise them.
- The master plan's Execution table reads phase 5 `Complete` with
  `Merged` `dfd6d0dd`, and phase 6 linked to this file.
- `PUSH-AUDIT.md` no longer tells a multi-merge plan to use only the
  outer bounds, and no longer claims that all of wave 1's
  content-scanning reads at `AUDIT_HEAD`. Checkable by grep: the
  section names `wave2-mechanical.sh` as runnable per merge, and
  names `pre-commit`, clippy and `cargo test` as running on the
  checkout.
- No shared block in `PUSH-AUDIT.md` or the master plan is modified.
  Checkable by `git diff` over the `shared-block:` markers.
- If the audit found nothing needing code, the master plan and
  `index.md` both read `Complete` and phase 6's `Merged` cell is
  empty. Otherwise both read `In progress`.
- `pre-commit run --all-files` passes on each commit.

## Back brief

Before executing any step, back brief the operator on:

- the range (five merges, 59 files, +15,227) and decision 1's
  departure from the runbook, which is the decision most likely to
  be argued with;
- the six judgment agents and their models;
- how findings will be landed, and decision 7's fold-in question;
- whether step 6g's edit to `PUSH-AUDIT.md` belongs in this phase at
  all, or in its own pull request. It is a runbook correction rather
  than an audit finding, and a reviewer may prefer it separated.

Gate the phase after step 6a: if the shortstats do not match, the
range is wrong and nothing after it is worth running.
