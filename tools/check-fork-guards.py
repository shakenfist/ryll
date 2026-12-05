#!/usr/bin/env python3

"""Assert that every self-hosted job reachable from a fork keeps its fork guard.

The `vm` runners the smoke tier uses hold /srv/github/id_ci -- the key to
every node in the CI mesh -- and ~/.shakenfist, written onto each fresh
runner by the conductor's cloud-init. A self-hosted job that runs the
pull request's own code (its Makefile, its tools/*.sh, a dependency's
build.rs) therefore carries

    github.event.pull_request.head.repo.full_name == github.repository

in its `if:`, so that a fork's pull request skips it. docs/ci.md has the
threat model.

The guard's failure mode is silence. A new self-hosted job added without
it, or one copy dropped in a merge resolution, turns nothing red: the job
simply runs, and `Can enqueue`'s jq counts a skipped dependency as
success, so even deleting a job from the tier leaves the gate green. This
script is the check that goes red instead. It is deliberately not the
security boundary -- a fork can edit this file in the same pull request
that removes a guard, and what stops that is GitHub's fork workflow
approval plus the reviewer reading .github/ first (tools/wave0-scan.sh
runs this script from the base branch's copy for exactly that reading).

Scope: workflows triggered by `pull_request`, and local workflows
triggered by `workflow_call`, because a `pull_request` workflow can call
one. It does not cover the `issue_comment` lanes, pr-re-review.yml and
pr-retest.yml, which also check out a pull request's merge ref on a
self-hosted runner. Those are gated by
shakenfist/actions/pr-bot-trigger's `authorized` and `same-repo`
outputs instead of by this guard, and nothing here checks that: it is
the second control in docs/ci.md with no red light behind it, after the
fork-PR approval policy.

Two limits on the guard match itself, both deliberate. It is a
substring test on the whitespace-normalised `if:`, in either operand
order, so an `if:` that ORs the guard with something permissive
(`... || github.actor == 'someone'`) still passes -- a bypass that
needs write access and a deliberately odd expression, which is a far
higher bar than the silence this closes. And the expression is read
statically, so a guard built by an expression this cannot evaluate
reads as absent, which is the safe direction.

Run with `python3 -I` so that a module planted beside it in tools/ cannot
shadow the standard library or PyYAML from inside the check.
"""

import glob
import os
import re
import sys

try:
    import yaml
except ImportError:  # pragma: no cover - environment, not logic
    sys.exit(
        'check-fork-guards: PyYAML is missing (Debian: python3-yaml).\n'
        'Refusing to pass: a check that cannot read the workflows has '
        'found nothing, which is not the same as there being nothing to '
        'find.'
    )

GUARD = 'github.event.pull_request.head.repo.full_name == github.repository'
# The same comparison written the other way round. Accepting both means
# a contributor who writes the operands in the order that reads better
# to them gets a passing check rather than a failure they have to guess
# at; `==` is symmetric, so nothing is loosened.
GUARD_REVERSED = 'github.repository == github.event.pull_request.head.repo.full_name'

# Every runner label the fleet's self-hosted pool answers to. GitHub
# does not require the `self-hosted` label in `runs-on`: a runner is
# matched by any subset of its labels, so `runs-on: [vm, debian-13, s]`
# reaches a self-hosted runner perfectly well and must not read as
# GitHub-hosted. .github/actionlint.yaml carries the same list for
# actionlint, and check_label_drift() below fails when the two disagree
# rather than reading actionlint's copy -- a pull request can edit
# actionlint.yaml, and tools/wave0-scan.sh runs the base branch's copy
# of this script against the pull request's tree, so a label list taken
# from that tree would let a fork exempt its own job by deleting a line.
SELF_HOSTED_LABELS = frozenset({
    'self-hosted',
    'claude-code',
    'debian-13',
    'debian-13-docker',
    'static',
    'vm',
    'xs',
    's',
    'm',
    'l',
    'xl',
    # The bound-job labels. A bound lane carries no plain vm, image or
    # size label on purpose -- see "The Proxmox lane" in docs/ci.md --
    # so these are the only labels standing between such a job and
    # reading as GitHub-hosted.
    'bound-debian-13-docker',
    'bound-l',
})

# Jobs that run on a self-hosted runner on a pull request and carry no
# guard, each with the reason it needs none. Every entry runs nothing
# from the checkout, or is guarded somewhere a pull request here cannot
# edit; docs/ci.md states the same list in prose. Adding an entry here
# is a security decision, so it wants a reviewer who reads the job and
# not only this file. A stale entry is a finding too -- see
# check_allowlist_rot().
ALLOWED = {
    # Reads the fork's content purely as data: it installs its own
    # gitleaks and scans files without executing any of them, so it is
    # both safe to run and the one CI signal a fork pull request still
    # gets. On a fork it takes its configuration from the base branch
    # and re-scans the pull request's commits, so the fork cannot
    # silence it.
    ('ci.yml', 'gitleaks'): 'reads the fork content as data, runs none of it',
    # Checks out only on merge_group; on a pull request it reads the
    # changed files from the API, so a fork's content never reaches the
    # persistent static pool.
    ('ci.yml', 'check_paths'): 'no checkout on pull_request',
    ('codeql-analysis.yml', 'check_paths'): 'no checkout on pull_request',
    # The three gates run a jq expression over the needs context. They
    # check out nothing.
    ('ci.yml', 'can_see_status'): 'jq over the needs context, no checkout',
    ('ci.yml', 'can_enqueue'): 'jq over the needs context, no checkout',
    ('ci.yml', 'can_merge'): 'jq over the needs context, no checkout',
    # A cross-repository reusable workflow call. The guard lives in
    # shakenfist/actions' pr-auto-review.yml, on the `review` job that
    # actually holds the [self-hosted, claude-code] runner, which is a
    # stronger place for it than here: a pull request to this
    # repository cannot edit it. This script cannot read that file, so
    # the exemption is recorded rather than resolved.
    ('ci.yml', 'automated_reviewer'): 'guarded in shakenfist/actions pr-auto-review.yml',
}


def triggers(workflow):
    """The event names a workflow is triggered by.

    PyYAML reads YAML 1.1, where the bare key `on` is the boolean True,
    so the mapping holds it under True rather than under 'on'.
    """
    spec = workflow.get('on', workflow.get(True))
    if isinstance(spec, dict):
        return set(spec)
    if isinstance(spec, str):
        return {spec}
    if isinstance(spec, list):
        return set(spec)
    return set()


def matrix_values(job, key):
    """Every value a matrix key takes, across `include:` and the plain form."""
    matrix = (job.get('strategy') or {}).get('matrix') or {}
    values = []
    plain = matrix.get(key)
    if isinstance(plain, list):
        values.extend(plain)
    elif plain is not None:
        values.append(plain)
    for entry in matrix.get('include') or []:
        if isinstance(entry, dict) and key in entry:
            values.append(entry[key])
    return values


def runner_labels(job):
    """The labels a job's `runs-on` resolves to, or None if it cannot be read.

    None is a failure, not a pass: a `runs-on` this cannot resolve may
    be self-hosted, and guessing in the permissive direction is how a
    check of this kind comes to read nothing.
    """
    spec = job.get('runs-on')
    if spec is None:
        return None
    if isinstance(spec, dict):
        # The group/labels form. A runner group may hold self-hosted
        # runners, and the group's membership is not in this
        # repository, so `group:` with no labels to judge it by is
        # unresolvable rather than GitHub-hosted.
        labels = spec.get('labels') or []
        if isinstance(labels, str):
            labels = [labels]
        if not labels:
            return None
        return list(labels)
    # A work list rather than one pass over `runs-on`, so that a label
    # reached by resolving a matrix reference goes through exactly the
    # same rules as one written literally. A matrix value may itself be
    # a list -- `runs-on: ${{ matrix.runs-on }}` with an `include:`
    # entry of `runs-on: [self-hosted, vm, debian-13-docker, l]`, which
    # is release.yml's shape -- and stringifying that list yields
    # "['self-hosted'", "'vm'", ... , none of which match a label, so
    # the job would have read as GitHub-hosted and been exempted in
    # silence.
    pending = list(spec) if isinstance(spec, list) else [spec]
    labels = []
    resolved_keys = set()
    unresolvable = False
    while pending:
        item = pending.pop(0)
        if isinstance(item, list):
            pending.extend(item)
            continue
        if isinstance(item, dict) or item is None:
            # The group/labels form nested inside a matrix value, or an
            # empty list entry. Both are shapes this cannot read as a
            # label, and unresolvable is a failure, not a pass.
            return None
        item = str(item)
        reference = re.fullmatch(r'\$\{\{\s*matrix\.([A-Za-z0-9_-]+)\s*\}\}', item.strip())
        if reference:
            key = reference.group(1)
            if key in resolved_keys:
                # A matrix key that resolves back to itself. GitHub
                # does not accept it, and resolving it here would not
                # terminate.
                return None
            resolved_keys.add(key)
            resolved = matrix_values(job, key)
            if not resolved:
                return None
            pending.extend(resolved)
            continue
        if '${{' in item:
            # An expression this cannot evaluate, which is not the
            # matrix reference handled above. A bound lane's per-job
            # binding token is the live example:
            # `bind-${{ github.run_id }}-${{ github.run_attempt }}-x`.
            #
            # GitHub ANDs the labels in `runs-on` -- a runner matches
            # only if it carries all of them -- so an extra label can
            # only narrow the set of runners that match. It can never
            # move a job from a self-hosted runner to a GitHub-hosted
            # one. So an unresolvable label beside a label this script
            # does recognise as self-hosted changes nothing it decides,
            # and bailing on the whole list there would read a guarded
            # self-hosted job as unresolvable.
            #
            # It is only unresolvable when nothing else in the list
            # settles the question, which is what the check below the
            # loop decides. Dropping it here rather than keeping it is
            # deliberate: a label nobody can resolve must not be the
            # thing that makes a job read as self-hosted either.
            unresolvable = True
            continue
        labels.extend(item.split(','))
    labels = [label.strip() for label in labels if label.strip()]
    if unresolvable and not any(label in SELF_HOSTED_LABELS for label in labels):
        # Either nothing resolved, or what resolved is GitHub-hosted as
        # far as this script knows -- and an expression it cannot read
        # may name a self-hosted label. Permissive is the direction
        # this never takes.
        return None
    if not labels:
        # `runs-on: []`, or one that resolves only to empty strings.
        # GitHub matches no runner for it, so the job is broken rather
        # than GitHub-hosted -- and reading it as GitHub-hosted is the
        # permissive direction, which is the one this never takes. The
        # group form with no labels is refused just above for the same
        # reason.
        return None
    return labels


def normalise(expression):
    """Collapse whitespace, so a line break inside an expression still matches."""
    return ' '.join(str(expression).split())


def is_guarded(job):
    """Whether a job's `if:` carries the fork guard, in either operand order."""
    expression = normalise(job.get('if', ''))
    return GUARD in expression or GUARD_REVERSED in expression


def local_callee(uses):
    """The workflow file a local `uses:` names, or None if it is not local.

    GitHub accepts a called workflow in this repository only as a path
    from the repository root, written `./.github/workflows/x.yml`.
    """
    if not uses.startswith('./'):
        return None
    return os.path.basename(uses.split('@', 1)[0])


def check_label_drift(root):
    """Findings for runner labels actionlint knows and this script does not.

    The two lists are kept separately on purpose -- see
    SELF_HOSTED_LABELS -- so the thing that stops them drifting apart
    has to be a check. A label actionlint has been taught about but
    this script has not is a job this script would read as
    GitHub-hosted, which is the silent direction.
    """
    path = os.path.join(root, '.github', 'actionlint.yaml')
    if not os.path.exists(path):
        # Not every tree this runs against has one; the fixtures in
        # tools/test-check-fork-guards.sh do not. Nothing to compare.
        return []
    with open(path, encoding='utf-8') as handle:
        config = yaml.safe_load(handle)
    if not isinstance(config, dict):
        return ['.github/actionlint.yaml: not a mapping, so its runner labels cannot be read']
    labels = ((config.get('self-hosted-runner') or {}).get('labels')) or []
    unknown = sorted(set(labels) - SELF_HOSTED_LABELS)
    if not unknown:
        return []
    return [
        f'.github/actionlint.yaml names runner label(s) {unknown} that '
        f'SELF_HOSTED_LABELS in tools/check-fork-guards.py does not, so a '
        f'job using one would read as GitHub-hosted; add them there too'
    ]


def check_allowlist_rot(matched, present):
    """Findings for ALLOWED entries that no longer name a real exemption.

    A dead entry exempts nothing, so this is hygiene rather than a
    hole -- but an allowlist nobody is forced to prune stops reading
    like the security decision it is, which is the same silence one
    level out. Only enforced when at least one of the workflow files
    ALLOWED names is in the tree: the fixture trees in
    tools/test-check-fork-guards.sh are not this repository, and the
    allowlist does not describe them.
    """
    if not {name for name, _ in ALLOWED} & present:
        return []
    failures = []
    for name, job_id in sorted(ALLOWED):
        if (name, job_id) in matched:
            continue
        if name not in present:
            failures.append(
                f'allowlist entry ({name}, {job_id}) names a workflow file '
                f'that is not in .github/workflows; remove it from ALLOWED '
                f'in tools/check-fork-guards.py'
            )
        else:
            failures.append(
                f'allowlist entry ({name}, {job_id}) matches no self-hosted '
                f'job this check examined; the job was renamed, removed or '
                f'is no longer self-hosted, so remove it from ALLOWED in '
                f'tools/check-fork-guards.py'
            )
    return failures


def main():
    root = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
    paths = sorted(glob.glob(os.path.join(root, '.github', 'workflows', '*.yml')))
    paths += sorted(glob.glob(os.path.join(root, '.github', 'workflows', '*.yaml')))
    if not paths:
        sys.exit('check-fork-guards: no workflow files found; refusing to pass')

    # Parsed up front rather than file by file, because a job's local
    # `uses:` is only in scope if the file it names declares
    # workflow_call, and that is read from the callee rather than from
    # the caller.
    parsed = {}
    for path in paths:
        with open(path, encoding='utf-8') as handle:
            parsed[os.path.basename(path)] = yaml.safe_load(handle)

    present = set(parsed)
    # The files a local `uses:` may name. A file this cannot parse as a
    # mapping, or one whose `on:` does not name workflow_call, is not
    # in it: the jobs inside such a file are skipped by the scope test
    # below, so treating a call to it as "checked directly" would leave
    # a self-hosted job in it examined by nothing.
    callable_locally = {
        callee for callee, workflow in parsed.items()
        if isinstance(workflow, dict) and 'workflow_call' in triggers(workflow)
    }
    failures = check_label_drift(root)
    matched = set()
    checked = 0
    for name in sorted(parsed):
        workflow = parsed[name]
        if not isinstance(workflow, dict):
            failures.append(f'{name}: not a mapping, so its jobs cannot be read')
            continue

        events = triggers(workflow)
        if 'pull_request_target' in events:
            # The guard's `github.event_name != 'pull_request'` arm is
            # true for a pull_request_target event, so the guard would
            # permit it -- on a trigger that runs with the base
            # branch's secrets against the fork's code.
            failures.append(
                f'{name}: triggered by pull_request_target, which the guard '
                f'does not cover; use pull_request'
            )
        # workflow_call as well as pull_request: a pull_request
        # workflow may call a local reusable workflow, and the called
        # workflow's own jobs are where its runs-on lives. Checking
        # every workflow_call workflow in the tree means a self-hosted
        # job moved into one is still examined, without this script
        # having to work out which callers reach it.
        if not events & {'pull_request', 'workflow_call'}:
            continue

        for job_id, job in (workflow.get('jobs') or {}).items():
            if not isinstance(job, dict):
                failures.append(f'{name}: job {job_id} is not a mapping')
                continue

            uses = job.get('uses')
            if uses is not None:
                # A reusable-workflow call runs on the called
                # workflow's runners, not on one named here.
                callee = local_callee(str(uses))
                if callee is not None:
                    if callee in callable_locally:
                        # Checked directly: it is in this tree and
                        # workflow_call is in scope above.
                        continue
                    if callee in present:
                        failures.append(
                            f'{name}: job {job_id} calls {uses}, which is in '
                            f'.github/workflows but does not declare '
                            f'workflow_call, so this check does not examine '
                            f'its jobs (GitHub refuses the call too)'
                        )
                        continue
                    failures.append(
                        f'{name}: job {job_id} calls {uses}, which is not in '
                        f'.github/workflows, so this check cannot tell what '
                        f'runners it uses'
                    )
                    continue
                # A cross-repository call. The runner is in the other
                # repository, so the only honest readings are "guarded
                # here" or "allowlisted with the reason".
                if (name, job_id) in ALLOWED:
                    matched.add((name, job_id))
                    continue
                if is_guarded(job):
                    checked += 1
                    continue
                failures.append(
                    f'{name}: job {job_id} calls the reusable workflow {uses} '
                    f'in another repository on a pull request, and this check '
                    f'cannot read its runs-on. Either carry the fork guard in '
                    f'this job\'s if:, or add it to ALLOWED in '
                    f'tools/check-fork-guards.py naming where the guard is.'
                )
                continue

            labels = runner_labels(job)
            if labels is None:
                failures.append(
                    f'{name}: job {job_id} has a runs-on this check cannot '
                    f'resolve ({job.get("runs-on")!r}), so it cannot tell '
                    f'whether the job is self-hosted'
                )
                continue
            if not SELF_HOSTED_LABELS.intersection(labels):
                continue
            if (name, job_id) in ALLOWED:
                matched.add((name, job_id))
                continue
            if is_guarded(job):
                checked += 1
                continue
            failures.append(
                f'{name}: job {job_id} runs on {labels} on a pull request '
                f'without a fork guard. Add to its if:\n'
                f'    && (github.event_name != \'pull_request\'\n'
                f'        || {GUARD})\n'
                f'  or, if it runs nothing from the checkout, add it to '
                f'ALLOWED in tools/check-fork-guards.py with the reason.'
            )

    failures += check_allowlist_rot(matched, present)

    if not checked and not failures:
        # Every guard gone, or every job allowlisted, reads exactly like
        # a clean tree. It is not one.
        failures.append(
            'no guarded self-hosted job was found at all, so this check '
            'verified nothing'
        )

    if failures:
        print('check-fork-guards: findings', file=sys.stderr)
        for failure in failures:
            print(f'  - {failure}', file=sys.stderr)
        return 1

    # The matched count, not len(ALLOWED): "6 allowlisted" is true of a
    # table whose entries resolve to nothing, and the whole point of
    # the line is that a human can read what the check verified.
    print(f'check-fork-guards: {checked} guarded self-hosted '
          f'job{"" if checked == 1 else "s"}, '
          f'{len(matched)} of {len(ALLOWED)} allowlist entries matched, clean')
    return 0


if __name__ == '__main__':
    sys.exit(main())
