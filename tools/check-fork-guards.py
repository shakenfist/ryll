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

# Jobs that run on a self-hosted runner on a pull request and carry no
# guard, each with the reason it needs none. Every entry runs nothing
# from the checkout; docs/ci.md states the same list in prose. Adding an
# entry here is a security decision, so it wants a reviewer who reads
# the job and not only this file.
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
        # A job with no runs-on at all is a reusable-workflow call
        # (`uses:`), which runs with the called workflow's own runners.
        return [] if 'uses' in job else None
    if isinstance(spec, dict):
        # The group/labels form.
        labels = spec.get('labels') or []
        return [labels] if isinstance(labels, str) else list(labels)
    items = spec if isinstance(spec, list) else [spec]
    labels = []
    for item in items:
        item = str(item)
        reference = re.fullmatch(r'\$\{\{\s*matrix\.([A-Za-z0-9_-]+)\s*\}\}', item.strip())
        if reference:
            resolved = matrix_values(job, reference.group(1))
            if not resolved:
                return None
            for value in resolved:
                labels.extend(str(value).split(','))
            continue
        if '${{' in item:
            return None
        labels.append(item)
    return [label.strip() for label in labels]


def normalise(expression):
    """Collapse whitespace, so a line break inside an expression still matches."""
    return ' '.join(str(expression).split())


def main():
    root = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
    paths = sorted(glob.glob(os.path.join(root, '.github', 'workflows', '*.yml')))
    paths += sorted(glob.glob(os.path.join(root, '.github', 'workflows', '*.yaml')))
    if not paths:
        sys.exit('check-fork-guards: no workflow files found; refusing to pass')

    failures = []
    checked = 0
    for path in paths:
        name = os.path.basename(path)
        with open(path, encoding='utf-8') as handle:
            workflow = yaml.safe_load(handle)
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
        if 'pull_request' not in events:
            continue

        for job_id, job in (workflow.get('jobs') or {}).items():
            if not isinstance(job, dict):
                failures.append(f'{name}: job {job_id} is not a mapping')
                continue
            labels = runner_labels(job)
            if labels is None:
                failures.append(
                    f'{name}: job {job_id} has a runs-on this check cannot '
                    f'resolve ({job.get("runs-on")!r}), so it cannot tell '
                    f'whether the job is self-hosted'
                )
                continue
            if 'self-hosted' not in labels:
                continue
            if (name, job_id) in ALLOWED:
                continue
            if GUARD in normalise(job.get('if', '')):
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

    print(f'check-fork-guards: {checked} guarded self-hosted jobs, '
          f'{len(ALLOWED)} allowlisted, clean')
    return 0


if __name__ == '__main__':
    sys.exit(main())
