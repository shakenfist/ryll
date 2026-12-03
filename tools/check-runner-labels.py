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

Three rules, in both directions:

  * a `runs-on` list containing a `bind-` token may contain only
    `self-hosted` and `bound-*` labels;
  * a `runs-on` list containing a `bound-*` label must contain a
    `bind-` token, since a bound runner with no token to claim it is
    just an unbound runner with unusual labels; and
  * a `bind-` token must interpolate both `github.run_id` and
    `github.run_attempt`, because a token that is the same on every run
    is shared between runs and the lane's pool of one stops being one.

A `runs-on` this parser cannot read as a label list is a failure too,
not a pass: see `Unparsed` below.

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

# A per-run bind token: the suffix names the lane, but the run_id and
# run_attempt interpolations are what make the token unique to one run.
BIND_TOKEN_RE = re.compile(
    r'^bind-\$\{\{\s*github\.run_id\s*\}\}'
    r'-\$\{\{\s*github\.run_attempt\s*\}\}-[\w.-]+$')


MAPPING_FORM = ('the mapping form of runs-on (group:/labels:) is not '
                'supported by this check, so the label contract cannot be '
                'verified; write the labels as a sequence instead')


class Unparsed:
    """A runs-on whose labels this check could not read.

    Yielded instead of a label list so that an unreadable `runs-on`
    fails rather than passing as "nothing to check" -- the silent pass
    is the failure mode this whole script exists to remove, and a shape
    the parser does not understand is the easiest way to reintroduce it.
    """

    def __init__(self, reason):
        self.reason = reason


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


def _mapping_key(line):
    """True when a line is a `key:` mapping entry rather than a `- item`."""
    stripped = line.strip()
    return not stripped.startswith('-') and re.match(r'^[\w.-]+\s*:', stripped)


def parse_runs_on(lines):
    """Yield (line number, labels) for every runs-on block in a workflow.

    `labels` is None when the value is a single expression -- there is
    no label contract to check on those, and they must not be confused
    with an empty list. It is an `Unparsed` when the shape is one this
    parser does not read as a label list, which is a violation and not
    a pass.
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
            if ']' not in buffer:
                yield line_number, Unparsed(
                    'runs-on opens a [ flow sequence that is never closed')
            else:
                yield line_number, _parse_flow(buffer)
        elif inline.startswith('{'):
            yield line_number, Unparsed(MAPPING_FORM)
        elif inline:
            # A plain scalar or a `${{ }}` expression: one label, and
            # not a list, so the contract does not apply.
            yield line_number, [_unquote(inline)] if '${{' not in inline else None
        else:
            # A block sequence on the following lines -- or the mapping
            # form, whose keys sit at the same deeper indentation.
            labels = []
            unparsed = None
            indent = len(match.group('indent'))
            while index + 1 < len(lines):
                nxt = lines[index + 1]
                if not nxt.strip() or nxt.lstrip().startswith('#'):
                    index += 1
                    continue
                nxt_indent = len(nxt) - len(nxt.lstrip())
                if nxt_indent <= indent and not nxt.lstrip().startswith('-'):
                    break
                if _mapping_key(nxt):
                    unparsed = Unparsed(MAPPING_FORM)
                    break
                item = ITEM_RE.match(nxt)
                if not item:
                    break
                labels.append(_unquote(_strip_comment(item.group('value'))))
                index += 1
            if unparsed is not None:
                yield line_number, unparsed
            elif labels:
                yield line_number, labels
            else:
                yield line_number, Unparsed(
                    'runs-on carries no labels on its own line or below it')

        index += 1


def check_labels(path, line_number, labels):
    """Return a list of contract violations for one runs-on block."""
    if isinstance(labels, Unparsed):
        return [f'{path}:{line_number}: {labels.reason}.']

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
        for token in bind:
            if not BIND_TOKEN_RE.match(token):
                problems.append(
                    f'{path}:{line_number}: the bind- token ({token}) does not interpolate both '
                    f'github.run_id and github.run_attempt, so every run of this job requests the '
                    f'same runner: two runs, or a re-run racing the runner a cancelled run left '
                    f'behind, would compete for it and the lane stops being a pool of one. Expected '
                    f'bind-${{{{ github.run_id }}}}-${{{{ github.run_attempt }}}}-<lane>.')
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
    label_lists = 0
    bound_lanes = 0
    for path in paths:
        try:
            lines = path.read_text(encoding='utf-8').splitlines()
        except OSError as error:
            print(f'{path}: {error}', file=sys.stderr)
            return 2
        except UnicodeDecodeError as error:
            print(f'{path}: not UTF-8 text: {error}', file=sys.stderr)
            return 2
        for line_number, labels in parse_runs_on(lines):
            blocks += 1
            if labels is None:
                continue
            if not isinstance(labels, Unparsed):
                label_lists += 1
                if any(label.startswith('bind-') for label in labels):
                    bound_lanes += 1
            problems.extend(check_labels(path, line_number, labels))

    # A parser that reads nothing passes every rule, which looks exactly
    # like a clean tree. Three sentinels against that, because a
    # regression in one branch of the parser leaves the others counting.
    #
    # No runs-on at all, or none that parsed as a list of labels: these
    # workflows always have both, so zero means this script broke rather
    # than that the contract holds. `blocks` alone is not enough, since
    # it counts the expression-valued runs-on this check skips.
    if paths and not label_lists:
        print(f'check-runner-labels: parsed {blocks} runs-on block(s) but read labels from none of '
              'them, which means this check is broken rather than satisfied.', file=sys.stderr)
        return 2

    # And, in directory-scan mode, no bound lane. The flow style every
    # other lane uses would keep the count above healthy on its own
    # while the one block-style bound lane -- the only thing these rules
    # protect -- went unread. This repository has exactly one, so zero
    # means either it was unbound or the parser stopped seeing it.
    if not argv and not bound_lanes:
        print('check-runner-labels: found no runs-on carrying a bind- token. Either the bound lane '
              'was unbound (if that was deliberate, drop this sentinel) or this check no longer '
              'reads it. See "The Proxmox lane" in docs/ci.md.', file=sys.stderr)
        return 2

    for problem in problems:
        print(problem, file=sys.stderr)

    if problems:
        print(f'\ncheck-runner-labels: {len(problems)} violation(s) in {blocks} runs-on block(s).',
              file=sys.stderr)
        return 1

    print(f'check-runner-labels: {blocks} runs-on block(s), {label_lists} with labels and '
          f'{bound_lanes} bound, satisfy the bound-runner label contract.')
    return 0


if __name__ == '__main__':
    sys.exit(main(sys.argv[1:]))
