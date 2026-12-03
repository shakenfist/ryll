#!/usr/bin/env python3

"""Enforce the bound-runner label contract in .github/workflows/.

A job bound to a runner of its own carries `self-hosted`, one or more
`bound-` labels and a per-run `bind-` token, and nothing else. The
omission of the pool labels (`vm`, an image, a size) is the whole point:
GitHub gives a job to any runner whose labels are a superset of the
job's, so a bound runner that advertised `vm` could be taken by an
unbound job, and the conductor therefore refuses a binding whose label
set carries anything else. See "The Proxmox lane" in docs/ci.md.

Getting that set wrong fails silently. The conductor refuses the
binding, no runner ever appears, and the job sits queued for a day
instead of going red -- so a future edit "restoring" `vm` or `l` beside
the bind token breaks the lane in a way no other check reports. This
converts that into a lint failure.

Two rules, in both directions:

  * a `runs-on` list containing a `bind-` token may contain only
    `self-hosted` and `bound-*` labels; and
  * a `runs-on` list containing a `bound-*` label must contain a
    `bind-` token, since a bound runner with no token to claim it is
    just an unbound runner with unusual labels.

Run with no arguments to check the default workflow directory, or pass
workflow files explicitly. Stdlib only, so it needs no managed
environment.
"""

import pathlib
import re
import sys

WORKFLOW_DIR = pathlib.Path('.github/workflows')

# `runs-on:` as a mapping key, at any indentation, ignoring one inside a
# comment. The value, when present on the same line, is captured.
RUNS_ON_RE = re.compile(r'^(?P<indent>\s*)runs-on:(?P<inline>.*)$')

# A block-sequence entry: `- label`, with an optional trailing comment.
ITEM_RE = re.compile(r'^\s*-\s*(?P<value>.*?)\s*$')


def _strip_comment(text):
    """Drop a trailing YAML comment from a line, respecting quotes."""
    quote = None
    for index, char in enumerate(text):
        if quote:
            if char == quote:
                quote = None
        elif char in '"\'':
            quote = char
        elif char == '#':
            return text[:index]
    return text


def _unquote(value):
    value = value.strip()
    if len(value) >= 2 and value[0] == value[-1] and value[0] in '"\'':
        return value[1:-1]
    return value


def _parse_flow(text):
    """Split a `[a, b, c]` flow sequence into its entries."""
    inner = text.strip()[1:-1]
    return [_unquote(part) for part in inner.split(',') if part.strip()]


def parse_runs_on(lines):
    """Yield (line number, labels) for every runs-on block in a workflow.

    `labels` is None when the value is a single expression or an
    ordinary scalar rather than a list -- there is no label contract to
    check on those, and they must not be confused with an empty list.
    """
    index = 0
    while index < len(lines):
        match = RUNS_ON_RE.match(lines[index])
        if not match:
            index += 1
            continue

        line_number = index + 1
        inline = _strip_comment(match.group('inline')).strip()

        if inline.startswith('['):
            # A flow sequence, possibly spanning several lines.
            buffer = inline
            while ']' not in buffer and index + 1 < len(lines):
                index += 1
                buffer += ' ' + _strip_comment(lines[index]).strip()
            yield line_number, _parse_flow(buffer)
        elif inline:
            # A plain scalar or a `${{ }}` expression: one label, and
            # not a list, so the contract does not apply.
            yield line_number, [_unquote(inline)] if '${{' not in inline else None
        else:
            # A block sequence on the following lines.
            labels = []
            indent = len(match.group('indent'))
            while index + 1 < len(lines):
                nxt = lines[index + 1]
                if not nxt.strip() or nxt.lstrip().startswith('#'):
                    index += 1
                    continue
                if len(nxt) - len(nxt.lstrip()) <= indent and not nxt.lstrip().startswith('-'):
                    break
                item = ITEM_RE.match(nxt)
                if not item:
                    break
                labels.append(_unquote(_strip_comment(item.group('value'))))
                index += 1
            yield line_number, labels or None

        index += 1


def check_labels(path, line_number, labels):
    """Return a list of contract violations for one runs-on block."""
    problems = []
    bind = [label for label in labels if label.startswith('bind-')]
    bound = [label for label in labels if label.startswith('bound-')]

    if bind:
        stray = [label for label in labels
                 if label != 'self-hosted' and not label.startswith(('bound-', 'bind-'))]
        if stray:
            problems.append(
                f'{path}:{line_number}: a bound job\'s runs-on may carry only self-hosted and '
                f'bound-* labels beside its bind- token, but also carries: {", ".join(sorted(stray))}. '
                f'The conductor refuses such a binding and the job then queues with no runner. '
                f'See "The Proxmox lane" in docs/ci.md.')
        if not bound:
            problems.append(
                f'{path}:{line_number}: a bind- token with no bound-* label requests a runner no '
                f'image or size is claimed for. See "The Proxmox lane" in docs/ci.md.')
        if len(bind) > 1:
            problems.append(
                f'{path}:{line_number}: more than one bind- token ({", ".join(sorted(bind))}); a job '
                f'binds to exactly one runner.')
    elif bound:
        problems.append(
            f'{path}:{line_number}: bound-* labels ({", ".join(sorted(bound))}) with no bind- token. '
            f'A bound runner with no token to claim it is reachable by any job whose labels it '
            f'covers. See "The Proxmox lane" in docs/ci.md.')

    return problems


def main(argv):
    if argv:
        paths = [pathlib.Path(arg) for arg in argv]
    else:
        if not WORKFLOW_DIR.is_dir():
            print(f'{WORKFLOW_DIR} is not a directory; run from the repository root.', file=sys.stderr)
            return 2
        paths = sorted(WORKFLOW_DIR.glob('*.yml')) + sorted(WORKFLOW_DIR.glob('*.yaml'))

    problems = []
    blocks = 0
    for path in paths:
        lines = path.read_text(encoding='utf-8').splitlines()
        for line_number, labels in parse_runs_on(lines):
            blocks += 1
            if labels is None:
                continue
            problems.extend(check_labels(path, line_number, labels))

    # A parser that reads nothing passes every rule, which looks exactly
    # like a clean tree. Treat finding no runs-on at all as a failure:
    # these workflows always have some, so zero means this script broke,
    # not that the contract holds.
    if not blocks and paths:
        print('check-runner-labels: parsed no runs-on blocks at all, which means this check is '
              'broken rather than satisfied.', file=sys.stderr)
        return 2

    for problem in problems:
        print(problem, file=sys.stderr)

    if problems:
        print(f'\ncheck-runner-labels: {len(problems)} violation(s) in {blocks} runs-on block(s).',
              file=sys.stderr)
        return 1

    print(f'check-runner-labels: {blocks} runs-on block(s) satisfy the bound-runner label contract.')
    return 0


if __name__ == '__main__':
    sys.exit(main(sys.argv[1:]))
