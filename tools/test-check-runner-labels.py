#!/usr/bin/env python3

"""Unit tests for tools/check-runner-labels.py.

The script's failure mode is a parser that reads nothing and therefore
passes everything, so these tests cover the `runs-on` shapes a workflow
can actually hold -- flow style, block style, a bare scalar, an
expression, multi-line flow, quoted entries and a trailing comment --
as well as each contract violation. Stdlib only.
"""

import importlib.util
import pathlib
import sys
import tempfile
import unittest

HERE = pathlib.Path(__file__).resolve().parent
SPEC = importlib.util.spec_from_file_location('check_runner_labels', HERE / 'check-runner-labels.py')
CHECK = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(CHECK)

BOUND_JOB = """\
name: Bound
jobs:
  bound:
    runs-on:
      - self-hosted
      - bound-debian-13-docker
      - bound-l
      - "bind-${{ github.run_id }}-${{ github.run_attempt }}-proxmox-functional"
"""


def labels_of(text):
    return list(CHECK.parse_runs_on(text.splitlines()))


def problems_of(text):
    found = []
    for line_number, labels in labels_of(text):
        if labels is not None:
            found.extend(CHECK.check_labels(pathlib.Path('w.yml'), line_number, labels))
    return found


class TestParsing(unittest.TestCase):
    def test_flow_style(self):
        text = 'jobs:\n  a:\n    runs-on: [self-hosted, vm, debian-13-docker, l]\n'
        self.assertEqual([(3, ['self-hosted', 'vm', 'debian-13-docker', 'l'])], labels_of(text))

    def test_block_style_with_quoted_expression(self):
        parsed = labels_of(BOUND_JOB)
        self.assertEqual(1, len(parsed))
        self.assertEqual(
            ['self-hosted', 'bound-debian-13-docker', 'bound-l',
             'bind-${{ github.run_id }}-${{ github.run_attempt }}-proxmox-functional'],
            parsed[0][1])

    def test_bare_scalar_is_a_single_label(self):
        self.assertEqual([(1, ['ubuntu-latest'])], labels_of('runs-on: ubuntu-latest\n'))

    def test_expression_value_is_unknown_not_empty(self):
        """An expression must parse as None, never as an empty list."""
        self.assertEqual([(1, None)], labels_of('runs-on: ${{ matrix.runner }}\n'))

    def test_commented_out_runs_on_is_ignored(self):
        self.assertEqual([], labels_of('    # runs-on: [self-hosted, vm]\n'))

    def test_multi_line_flow_sequence(self):
        text = 'runs-on: [self-hosted,\n  bound-l,\n  "bind-1-1-x"]\n'
        self.assertEqual([(1, ['self-hosted', 'bound-l', 'bind-1-1-x'])], labels_of(text))

    def test_trailing_comment_is_stripped(self):
        text = 'runs-on:\n  - self-hosted  # the only pool-free label\n  - bound-l\n  - bind-1-1-x\n'
        self.assertEqual([(1, ['self-hosted', 'bound-l', 'bind-1-1-x'])], labels_of(text))

    def test_block_ends_at_the_next_key(self):
        text = 'runs-on:\n  - self-hosted\n  - bound-l\n  - bind-1-1-x\ntimeout-minutes: 120\n'
        self.assertEqual([(1, ['self-hosted', 'bound-l', 'bind-1-1-x'])], labels_of(text))

    def test_several_blocks_in_one_file(self):
        text = ('jobs:\n  a:\n    runs-on: [self-hosted, vm, l]\n'
                '  b:\n    runs-on: [self-hosted, static]\n')
        self.assertEqual(2, len(labels_of(text)))


class TestContract(unittest.TestCase):
    def test_pooled_labels_are_fine(self):
        self.assertEqual([], problems_of('runs-on: [self-hosted, vm, debian-13-docker, l]\n'))

    def test_correct_binding_is_fine(self):
        self.assertEqual([], problems_of(BOUND_JOB))

    def test_pool_label_beside_a_bind_token_is_rejected(self):
        text = 'runs-on:\n  - self-hosted\n  - vm\n  - bound-l\n  - bind-1-1-x\n'
        found = problems_of(text)
        self.assertEqual(1, len(found))
        self.assertIn('vm', found[0])

    def test_size_label_restored_beside_a_bind_token_is_rejected(self):
        """The exact regression the guard exists for: `l` put back."""
        text = 'runs-on:\n  - self-hosted\n  - bound-debian-13-docker\n  - l\n  - bind-1-1-x\n'
        found = problems_of(text)
        self.assertEqual(1, len(found))
        self.assertIn('also carries: l', found[0])

    def test_bind_token_without_a_bound_label_is_rejected(self):
        found = problems_of('runs-on: [self-hosted, bind-1-1-x]\n')
        self.assertEqual(1, len(found))
        self.assertIn('no bound-* label', found[0])

    def test_bound_label_without_a_bind_token_is_rejected(self):
        found = problems_of('runs-on: [self-hosted, bound-l]\n')
        self.assertEqual(1, len(found))
        self.assertIn('no bind- token', found[0])

    def test_two_bind_tokens_are_rejected(self):
        text = 'runs-on: [self-hosted, bound-l, bind-1-1-x, bind-1-1-y]\n'
        found = problems_of(text)
        self.assertTrue(any('more than one bind- token' in problem for problem in found))

    def test_expression_runs_on_raises_nothing(self):
        self.assertEqual([], problems_of('runs-on: ${{ matrix.runner }}\n'))


class TestMain(unittest.TestCase):
    def _run(self, files):
        with tempfile.TemporaryDirectory() as directory:
            paths = []
            for name, text in files.items():
                path = pathlib.Path(directory) / name
                path.write_text(text, encoding='utf-8')
                paths.append(str(path))
            return CHECK.main(paths)

    def test_clean_tree_passes(self):
        self.assertEqual(0, self._run({'a.yml': BOUND_JOB}))

    def test_violation_fails(self):
        bad = 'runs-on:\n  - self-hosted\n  - vm\n  - bound-l\n  - bind-1-1-x\n'
        self.assertEqual(1, self._run({'a.yml': bad}))

    def test_a_file_with_no_runs_on_is_a_broken_check_not_a_clean_one(self):
        """Zero parsed blocks must not read as success."""
        self.assertEqual(2, self._run({'a.yml': 'name: Nothing\n'}))

    def test_the_real_workflows_satisfy_the_contract(self):
        repo = HERE.parent
        workflows = sorted((repo / '.github' / 'workflows').glob('*.yml'))
        self.assertTrue(workflows, 'no workflows found')
        self.assertEqual(0, CHECK.main([str(path) for path in workflows]))


if __name__ == '__main__':
    unittest.main(verbosity=2 if '-v' in sys.argv else 1)
