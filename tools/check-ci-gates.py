#!/usr/bin/env python3

"""Assert that every job in ci.yml is required by one of the gates.

The `develop` ruleset requires three status checks, and none of them
builds anything: `Can see status` runs `true`, `Can enqueue` aggregates
the smoke tier and `Can merge` aggregates the merge tier. A job is
therefore only really required once it is in `can_enqueue`'s or
`can_merge`'s `needs:` list. See "The three gates" in docs/ci.md.

A job in no gate's `needs:` list fails silently. It goes red on a real
violation and the pull request enqueues and merges anyway, which is the
silence the job was added to remove -- and the job looks exactly like
one that passed, both in the checks list and to anyone reading the
gates. The `runner label contract` job was added in that state and
caught by an automated reviewer reading the diff, not by CI. This
script is the check that goes red instead.

Four rules, and each of them can only fail in the loud direction:

  * every job in ci.yml is a gate, is in ALLOWED with its reason, or is
    named in `can_enqueue`'s or `can_merge`'s `needs:` list;
  * every name in a gate's `needs:` list is a job that exists, so a
    gate cannot be satisfied by a dependency that is merely absent
    (GitHub refuses this too, and actionlint reports it -- it is here
    because this script's own reading of the gates depends on it);
  * both gates exist and neither has an empty `needs:` list, because a
    deleted gate would otherwise leave every job trivially compliant;
    and
  * at least one job outside the gates was found required, so a
    workflow whose tiers have been emptied -- gates that aggregate
    nothing but each other -- does not read like a clean one.

Scope is ci.yml alone, which is where the three required checks and
every job they aggregate live. The other workflows are deliberately not
required -- the nightly lanes report by filing issues, and the mermaid
lint lane is path-filtered and so cannot be a required check (docs/ci.md
says so under "It is deliberately not a gate") -- so there is no gate in
them for this to check against.

Two things this deliberately does not check. Whether a job is in the
right gate: the smoke tier never runs on a merge group and the merge
tier never runs on a pull request, so a job in the wrong gate's list is
skipped rather than run, and the gates' jq counts a skipped dependency
as success. Reading a job's tier means evaluating its `if:`, which is
the guessing this kind of check should not do. And whether a smoke-tier
job is also in `automated_reviewer`'s `needs:`, which docs/ci.md leaves
as a judgement ("if the automated reviewer should wait for them").

Run with no arguments to check ci.yml, or pass workflow files
explicitly. Run with `python3 -I` so that a module planted beside it in
tools/ cannot shadow the standard library or PyYAML from inside the
check.
"""

import pathlib
import sys

try:
    import yaml
except ImportError:  # pragma: no cover - environment, not logic
    sys.exit(
        'check-ci-gates: PyYAML is missing (Debian: python3-yaml).\n'
        'Refusing to pass: a check that cannot read the workflow has '
        'found nothing, which is not the same as there being nothing to '
        'find.'
    )

WORKFLOW = pathlib.Path('.github/workflows/ci.yml')

# The two aggregating gates. Their `needs:` lists are what "required"
# means in this repository; the ruleset names them by their `name:`
# ("Can enqueue", "Can merge") and nothing else requires a check.
GATES = ('can_enqueue', 'can_merge')

# `Can see status` is the third required check. It aggregates nothing --
# it exists so the ruleset always has a check it can see on both events
# -- so it is a gate for the purpose of "needs no gate above it" and is
# not one for the purpose of "has a needs list".
UNGATED_GATES = ('can_see_status',)

# Jobs that no gate depends on, each with the reason. An entry here says
# a red job will not block a merge, so it wants a reviewer who reads the
# job and not only this file. A stale entry is a finding too -- see
# check_allowlist_rot().
ALLOWED = {
    # The reviewer is not a gate on its own review. It depends on the
    # smoke tier so it reviews only once CI has passed, and a gate
    # depending on it in turn would make a merge wait for a review
    # rather than for a build -- which is a decision about who may
    # merge, and the ruleset's business rather than a workflow's.
    'automated_reviewer': 'the reviewer gates nothing; it waits on the smoke tier',
}


def needs_of(job):
    """The job ids a job's `needs:` names.

    `needs:` takes a single job id as well as a list, and both forms
    mean the same thing to GitHub.
    """
    spec = job.get('needs')
    if spec is None:
        return []
    if isinstance(spec, str):
        return [spec]
    if isinstance(spec, list):
        return [str(entry) for entry in spec]
    return []


def check_allowlist_rot(jobs, required):
    """Findings for ALLOWED entries that no longer name an ungated job.

    A dead entry exempts nothing, so this is hygiene rather than a hole
    -- but an allowlist nobody is forced to prune stops reading like the
    decision it is, which is the same silence one level out.
    """
    failures = []
    for job_id, reason in sorted(ALLOWED.items()):
        if job_id not in jobs:
            failures.append(
                f'allowlist entry {job_id} ({reason}) names a job that is '
                f'not in the workflow; remove it from ALLOWED in '
                f'tools/check-ci-gates.py'
            )
        elif job_id in required:
            failures.append(
                f'allowlist entry {job_id} ({reason}) names a job that a '
                f'gate now depends on, so the exemption is dead; remove it '
                f'from ALLOWED in tools/check-ci-gates.py'
            )
    return failures


def check_workflow(path):
    """Findings for one workflow file, and the number of jobs found required."""
    with open(path, encoding='utf-8') as handle:
        workflow = yaml.safe_load(handle)
    name = path.name
    if not isinstance(workflow, dict):
        return [f'{name}: not a mapping, so its jobs cannot be read'], 0

    jobs = workflow.get('jobs')
    if not isinstance(jobs, dict) or not jobs:
        return [f'{name}: has no jobs mapping, so there is nothing to gate'], 0

    failures = []
    required = set()
    for gate in GATES:
        job = jobs.get(gate)
        if not isinstance(job, dict):
            failures.append(
                f'{name}: has no {gate} job, so nothing aggregates its '
                f'tier. Every job would read as required by a gate that '
                f'does not exist.'
            )
            continue
        dependencies = needs_of(job)
        if not dependencies:
            failures.append(
                f'{name}: {gate} has an empty needs list, so it passes '
                f'without waiting for anything'
            )
            continue
        for dependency in dependencies:
            if dependency not in jobs:
                failures.append(
                    f'{name}: {gate} needs {dependency}, which is not a job '
                    f'in this workflow; a gate cannot be satisfied by a '
                    f'dependency that does not exist'
                )
                continue
            required.add(dependency)

    gate_ids = set(GATES) | set(UNGATED_GATES)
    for job_id in sorted(jobs):
        if job_id in gate_ids or job_id in required:
            continue
        if job_id in ALLOWED:
            continue
        failures.append(
            f'{name}: job {job_id} is in no gate\'s needs list, so it can '
            f'fail without blocking anything. Add it to {GATES[0]} if it '
            f'runs on a pull request, to {GATES[1]} if it runs on a merge '
            f'group, or to ALLOWED in tools/check-ci-gates.py with the '
            f'reason it gates nothing.'
        )

    failures += check_allowlist_rot(jobs, required)
    # The gates themselves are not counted: a gate that depends only on
    # another gate aggregates no tier, and counting it would make the
    # sentinel in main() unreachable and the printed count flattering.
    return failures, len(required - gate_ids)


def main(argv):
    paths = [pathlib.Path(argument) for argument in argv] or [WORKFLOW]
    failures = []
    required = 0
    for path in paths:
        if not path.exists():
            failures.append(f'{path}: not found, so this check read nothing')
            continue
        found, count = check_workflow(path)
        failures += found
        required += count

    if not required and not failures:
        # Gates that aggregate nothing but each other, or a workflow
        # whose tiers have been deleted, read exactly like a clean
        # tree. Neither is one.
        failures.append(
            'no job outside the gates was found required by a gate, so '
            'this check verified nothing'
        )

    if failures:
        print('check-ci-gates: findings', file=sys.stderr)
        for failure in failures:
            print(f'  - {failure}', file=sys.stderr)
        return 1

    print(f'check-ci-gates: {required} job{"" if required == 1 else "s"} '
          f'required by a gate, {len(ALLOWED)} allowlisted, clean')
    return 0


if __name__ == '__main__':
    sys.exit(main(sys.argv[1:]))
