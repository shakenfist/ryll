#!/usr/bin/env python3

"""Unit tests for tools/check-runner-labels.py.

The script's failure mode is a parser that reads nothing and therefore
passes everything, so these tests cover the `runs-on` shapes a workflow
can actually hold -- flow style, block style, a bare scalar, an
expression, multi-line flow, quoted entries and a trailing comment --
the shapes it deliberately refuses to guess at, and each contract
violation. They also pin the parse of the one real bound lane, because
every other sentinel here is satisfied by the flow-style lanes alone.
Stdlib only.
"""

import importlib.util
import os
import pathlib
import sys
import tempfile
import unittest

HERE = pathlib.Path(__file__).resolve().parent
REPO = HERE.parent
SPEC = importlib.util.spec_from_file_location('check_runner_labels',
                                              HERE / 'check-runner-labels.py')
CHECK = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(CHECK)

# The real lane's token, written as the workflow writes it.
BIND = 'bind-${{ github.run_id }}-${{ github.run_attempt }}-proxmox-functional'

BOUND_JOB = """\
name: Bound
jobs:
  bound:
    runs-on:
      - self-hosted
      - bound-debian-13-docker
      - bound-l
      - "%s"
""" % BIND


def labels_of(text):
    return list(CHECK.parse_runs_on(text.splitlines()))


def problems_of(text):
    found = []
    for line_number, labels in labels_of(text):
        if labels is not None:
            found.extend(CHECK.check_labels(pathlib.Path('w.yml'), line_number, labels))
    return found


def chdir(directory):
    """Enter a directory, returning the previous one."""
    previous = os.getcwd()
    os.chdir(directory)
    return previous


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
        text = f'runs-on: [self-hosted,\n  bound-l,\n  "{BIND}"]\n'
        self.assertEqual([(1, ['self-hosted', 'bound-l', BIND])], labels_of(text))

    def test_trailing_comment_is_stripped(self):
        text = f'runs-on:\n  - self-hosted  # the only pool-free label\n  - bound-l\n  - {BIND}\n'
        self.assertEqual([(1, ['self-hosted', 'bound-l', BIND])], labels_of(text))

    def test_block_ends_at_the_next_key(self):
        text = f'runs-on:\n  - self-hosted\n  - bound-l\n  - {BIND}\ntimeout-minutes: 120\n'
        self.assertEqual([(1, ['self-hosted', 'bound-l', BIND])], labels_of(text))

    def test_inline_mapping_form_is_refused_not_skipped(self):
        """`runs-on: {group:, labels:}` must not read as "nothing to check"."""
        parsed = labels_of('runs-on: {group: ci, labels: [self-hosted, vm]}\n')
        self.assertEqual(1, len(parsed))
        self.assertIsInstance(parsed[0][1], CHECK.Unparsed)
        self.assertIn('mapping form', parsed[0][1].reason)

    def test_block_mapping_form_is_refused_not_skipped(self):
        text = f'runs-on:\n  group: ci\n  labels:\n    - bound-l\n    - "{BIND}"\n'
        parsed = labels_of(text)
        self.assertIsInstance(parsed[0][1], CHECK.Unparsed)
        # Named as the mapping form, not as the generic empty block: the
        # nested labels: list is never examined, so saying so is the
        # whole value of the message.
        self.assertIn('mapping form', parsed[0][1].reason)

    def test_unterminated_flow_sequence_is_refused(self):
        """The old parser chopped the last entry's final character."""
        parsed = labels_of('runs-on: [self-hosted, bound-l\n')
        self.assertEqual(1, len(parsed))
        self.assertIsInstance(parsed[0][1], CHECK.Unparsed)
        self.assertIn('never closed', parsed[0][1].reason)

    def test_runs_on_with_no_value_at_all_is_refused(self):
        parsed = labels_of('jobs:\n  a:\n    runs-on:\n    timeout-minutes: 5\n')
        self.assertEqual(1, len(parsed))
        self.assertIsInstance(parsed[0][1], CHECK.Unparsed)
        self.assertIn('no labels', parsed[0][1].reason)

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
        text = f'runs-on:\n  - self-hosted\n  - vm\n  - bound-l\n  - {BIND}\n'
        found = problems_of(text)
        self.assertEqual(1, len(found))
        self.assertIn('vm', found[0])

    def test_size_label_restored_beside_a_bind_token_is_rejected(self):
        """The exact regression the guard exists for: `l` put back."""
        text = f'runs-on:\n  - self-hosted\n  - bound-debian-13-docker\n  - l\n  - {BIND}\n'
        found = problems_of(text)
        self.assertEqual(1, len(found))
        self.assertIn('also carries: l', found[0])

    def test_bind_token_without_a_bound_label_is_rejected(self):
        found = problems_of(f'runs-on: [self-hosted, {BIND}]\n')
        self.assertEqual(1, len(found))
        self.assertIn('no bound-* label', found[0])

    def test_bound_label_without_a_bind_token_is_rejected(self):
        found = problems_of('runs-on: [self-hosted, bound-l]\n')
        self.assertEqual(1, len(found))
        self.assertIn('no bind- token', found[0])

    def test_two_bind_tokens_are_rejected(self):
        text = f'runs-on: [self-hosted, bound-l, {BIND}, {BIND}-two]\n'
        found = problems_of(text)
        self.assertTrue(any('more than one bind- token' in problem for problem in found))

    def test_expression_runs_on_raises_nothing(self):
        self.assertEqual([], problems_of('runs-on: ${{ matrix.runner }}\n'))

    def test_a_static_bind_token_is_rejected(self):
        """The one wrong edit the first two rules would wave through."""
        text = 'runs-on:\n  - self-hosted\n  - bound-l\n  - bind-proxmox-functional\n'
        found = problems_of(text)
        self.assertEqual(1, len(found))
        self.assertIn('github.run_id', found[0])

    def test_a_bind_token_without_run_attempt_is_rejected(self):
        text = ('runs-on:\n  - self-hosted\n  - bound-l\n'
                '  - "bind-${{ github.run_id }}-proxmox-functional"\n')
        found = problems_of(text)
        self.assertEqual(1, len(found))
        self.assertIn('github.run_attempt', found[0])

    def test_an_unreadable_runs_on_is_a_violation(self):
        found = problems_of('runs-on: {group: ci, labels: [bound-l]}\n')
        self.assertEqual(1, len(found))
        self.assertIn('mapping form', found[0])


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
        bad = f'runs-on:\n  - self-hosted\n  - vm\n  - bound-l\n  - {BIND}\n'
        self.assertEqual(1, self._run({'a.yml': bad}))

    def test_a_file_with_no_runs_on_is_a_broken_check_not_a_clean_one(self):
        """Zero parsed blocks must not read as success."""
        self.assertEqual(2, self._run({'a.yml': 'name: Nothing\n'}))

    def test_an_expression_only_tree_does_not_satisfy_the_sentinel(self):
        """Blocks this check skips must not stand in for blocks it read."""
        text = 'jobs:\n  a:\n    runs-on: ${{ matrix.runner }}\n'
        self.assertEqual(2, self._run({'a.yml': text}))

    def test_a_nonexistent_path_is_an_error_not_a_traceback(self):
        with tempfile.TemporaryDirectory() as directory:
            missing = str(pathlib.Path(directory) / 'absent.yml')
            self.assertEqual(2, CHECK.main([missing]))

    def test_a_directory_argument_is_an_error_not_a_traceback(self):
        with tempfile.TemporaryDirectory() as directory:
            self.assertEqual(2, CHECK.main([directory]))

    def test_a_scan_outside_the_repository_root_is_an_error(self):
        with tempfile.TemporaryDirectory() as directory:
            previous = chdir(directory)
            try:
                self.assertEqual(2, CHECK.main([]))
            finally:
                chdir(previous)

    def test_a_scan_finding_no_bound_lane_is_an_error(self):
        """The flow-style lanes alone must not look like a healthy scan."""
        with tempfile.TemporaryDirectory() as directory:
            workflows = pathlib.Path(directory) / '.github' / 'workflows'
            workflows.mkdir(parents=True)
            (workflows / 'a.yml').write_text(
                'jobs:\n  a:\n    runs-on: [self-hosted, vm, l]\n', encoding='utf-8')
            previous = chdir(directory)
            try:
                self.assertEqual(2, CHECK.main([]))
            finally:
                chdir(previous)

    def test_the_real_workflows_satisfy_the_contract(self):
        workflows = sorted((REPO / '.github' / 'workflows').glob('*.yml'))
        self.assertTrue(workflows, 'no workflows found')
        self.assertEqual(0, CHECK.main([str(path) for path in workflows]))

    def test_the_real_scan_from_the_repository_root_passes(self):
        """Exercises the directory-scan path, sentinels included."""
        previous = chdir(REPO)
        try:
            self.assertEqual(0, CHECK.main([]))
        finally:
            chdir(previous)

    def test_the_real_bound_lane_parses_to_its_four_labels(self):
        """main() == 0 is also true of a parser that never saw this lane.

        The bound lane is the only block-style runs-on in the tree and
        the only thing these rules protect, so its parse is pinned here
        rather than left to the aggregate exit code.
        """
        path = REPO / '.github' / 'workflows' / 'proxmox-functional.yml'
        parsed = [labels for _, labels in
                  CHECK.parse_runs_on(path.read_text(encoding='utf-8').splitlines())]
        self.assertIn(
            ['self-hosted', 'bound-debian-13-docker', 'bound-l',
             'bind-${{ github.run_id }}-${{ github.run_attempt }}-proxmox-functional'],
            parsed)


if __name__ == '__main__':
    unittest.main(verbosity=2 if '-v' in sys.argv else 1)
