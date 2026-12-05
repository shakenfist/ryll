#!/usr/bin/env python3

"""Unit tests for tools/check-ci-gates.py.

The script's failure mode is the same silence one step further out: a
check that reads no gate, resolves no `needs:` list or exempts every job
passes exactly as a clean tree does, and the thing it was written to
catch -- a job no gate depends on -- is invisible either way. So these
tests cover each rule in both directions, the `needs:` forms a workflow
can actually hold, and the sentinels that refuse a vacuous pass. They
also pin the real ci.yml's gate coverage, because every other assertion
here is satisfied by the fixtures alone.

Needs PyYAML, as the script does. Otherwise stdlib only.
"""

import importlib.util
import pathlib
import sys
import tempfile
import unittest

HERE = pathlib.Path(__file__).resolve().parent
REPO = HERE.parent
SPEC = importlib.util.spec_from_file_location('check_ci_gates',
                                              HERE / 'check-ci-gates.py')
CHECK = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(CHECK)

# A workflow of the shape this checks: two tier jobs, the status check
# the ruleset needs, and the two gates that aggregate the tiers. The
# allowlisted reviewer is here too, because its exemption is what
# check_allowlist_rot() measures itself against.
CLEAN = """\
name: CI
on:
  pull_request:
jobs:
  lint:
    runs-on: [self-hosted, vm, s]
  build:
    runs-on: [self-hosted, vm, l]
  automated_reviewer:
    uses: shakenfist/actions/.github/workflows/pr-auto-review.yml@main
  can_see_status:
    runs-on: [self-hosted, static]
  can_enqueue:
    needs:
      - lint
    runs-on: [self-hosted, static]
  can_merge:
    needs:
      - build
    runs-on: [self-hosted, static]
"""


def write(text):
    """A workflow file in a throwaway directory, returned as a Path."""
    directory = tempfile.mkdtemp()
    path = pathlib.Path(directory) / 'ci.yml'
    path.write_text(text, encoding='utf-8')
    return path


def findings(text):
    """The findings for a workflow written from text."""
    found, _ = CHECK.check_workflow(write(text))
    return found


def required(text):
    """The count of non-gate jobs a gate requires, for a workflow's text."""
    _, count = CHECK.check_workflow(write(text))
    return count


class TestCleanWorkflow(unittest.TestCase):
    def test_no_findings(self):
        self.assertEqual([], findings(CLEAN))

    def test_counts_the_tier_jobs_only(self):
        """lint and build, not the gates and not the allowlisted reviewer."""
        self.assertEqual(2, required(CLEAN))

    def test_main_passes_and_says_so(self):
        self.assertEqual(0, CHECK.main([str(write(CLEAN))]))

    def test_needs_as_a_bare_string(self):
        """`needs: lint` means the same as a one-entry list to GitHub."""
        text = CLEAN.replace('    needs:\n      - lint\n', '    needs: lint\n')
        self.assertEqual([], findings(text))
        self.assertEqual(2, required(text))

    def test_needs_as_a_flow_sequence(self):
        text = CLEAN.replace('    needs:\n      - build\n', '    needs: [build]\n')
        self.assertEqual([], findings(text))


class TestUngatedJob(unittest.TestCase):
    """The finding this script exists for."""

    def test_a_job_in_no_gate_is_a_finding(self):
        text = CLEAN + '  runner-labels:\n    runs-on: [self-hosted, vm, s]\n'
        found = findings(text)
        self.assertEqual(1, len(found))
        self.assertIn('runner-labels', found[0])
        self.assertIn('in no gate', found[0])

    def test_main_fails_on_it(self):
        text = CLEAN + '  runner-labels:\n    runs-on: [self-hosted, vm, s]\n'
        self.assertEqual(1, CHECK.main([str(write(text))]))

    def test_adding_it_to_a_gate_clears_the_finding(self):
        text = (CLEAN + '  runner-labels:\n    runs-on: [self-hosted, vm, s]\n')
        text = text.replace('      - lint\n', '      - lint\n      - runner-labels\n')
        self.assertEqual([], findings(text))
        self.assertEqual(3, required(text))

    def test_a_job_the_merge_gate_requires_is_not_a_finding(self):
        """Either gate satisfies the rule; which one is right is not checked."""
        text = (CLEAN + '  package-check:\n    runs-on: [self-hosted, vm, l]\n')
        text = text.replace('      - build\n', '      - build\n      - package-check\n')
        self.assertEqual([], findings(text))


class TestGateIntegrity(unittest.TestCase):
    def test_a_missing_gate_is_a_finding(self):
        text = CLEAN.replace(
            '  can_merge:\n    needs:\n      - build\n    runs-on: [self-hosted, static]\n',
            '')
        found = findings(text)
        # The gate is gone, and `build` is then in no gate's list.
        self.assertTrue(any('has no can_merge job' in finding for finding in found))
        self.assertTrue(any('job build is in no gate' in finding for finding in found))

    def test_an_empty_needs_list_is_a_finding(self):
        text = CLEAN.replace('    needs:\n      - lint\n', '    needs: []\n')
        found = findings(text)
        self.assertTrue(any('can_enqueue has an empty needs list' in finding
                            for finding in found))

    def test_a_gate_needing_a_job_that_does_not_exist_is_a_finding(self):
        text = CLEAN.replace('      - lint\n', '      - lint\n      - typo\n')
        found = findings(text)
        self.assertEqual(1, len(found))
        self.assertIn('needs typo', found[0])
        self.assertIn('does not exist', found[0])

    def test_a_workflow_with_no_jobs_is_a_finding(self):
        found = findings('name: CI\non:\n  pull_request:\n')
        self.assertEqual(1, len(found))
        self.assertIn('no jobs mapping', found[0])

    def test_a_workflow_that_is_not_a_mapping_is_a_finding(self):
        found = findings('- a list, not a workflow\n')
        self.assertEqual(1, len(found))
        self.assertIn('not a mapping', found[0])


class TestAllowlist(unittest.TestCase):
    def test_the_real_allowlist_is_the_reviewer_alone(self):
        """An entry added to ALLOWED is a decision; pin what it holds today."""
        self.assertEqual({'automated_reviewer'}, set(CHECK.ALLOWED))

    def test_an_entry_naming_a_missing_job_is_a_finding(self):
        text = CLEAN.replace(
            '  automated_reviewer:\n'
            '    uses: shakenfist/actions/.github/workflows/pr-auto-review.yml@main\n',
            '')
        found = findings(text)
        self.assertEqual(1, len(found))
        self.assertIn('not in the workflow', found[0])

    def test_an_entry_a_gate_now_requires_is_a_finding(self):
        """A dead exemption stops reading like the decision it is."""
        text = CLEAN.replace('      - lint\n',
                             '      - lint\n      - automated_reviewer\n')
        found = findings(text)
        self.assertEqual(1, len(found))
        self.assertIn('the exemption is dead', found[0])


class TestSentinels(unittest.TestCase):
    def test_gates_that_aggregate_only_each_other_verify_nothing(self):
        """Zero findings and zero tier jobs is not a clean tree.

        The reviewer is in the fixture because leaving it out is a
        finding in its own right -- an allowlist entry naming a job
        that is not there -- and this is about the case where there is
        nothing to find.
        """
        text = """\
name: CI
on:
  pull_request:
jobs:
  automated_reviewer:
    uses: shakenfist/actions/.github/workflows/pr-auto-review.yml@main
  can_see_status:
    runs-on: [self-hosted, static]
  can_enqueue:
    needs: [can_see_status]
    runs-on: [self-hosted, static]
  can_merge:
    needs: [can_see_status]
    runs-on: [self-hosted, static]
"""
        self.assertEqual([], findings(text))
        self.assertEqual(0, required(text))
        # The per-file check is clean; the sentinel in main() is what
        # refuses it.
        self.assertEqual(1, CHECK.main([str(write(text))]))

    def test_a_missing_file_is_a_finding_rather_than_a_pass(self):
        self.assertEqual(1, CHECK.main(['/nonexistent/ci.yml']))

    def test_a_missing_file_beside_a_good_one_still_fails(self):
        """The sentinel does not cover this: the good file satisfies it.

        So the missing file has to be a finding in its own right, or a
        path typed wrongly in a hook or a workflow step reads as a
        clean run of a check that opened nothing.
        """
        self.assertEqual(1, CHECK.main([str(write(CLEAN)), '/nonexistent/ci.yml']))


class TestTheRealWorkflow(unittest.TestCase):
    def test_ci_yml_passes(self):
        path = REPO / '.github' / 'workflows' / 'ci.yml'
        self.assertEqual(0, CHECK.main([str(path)]))

    def test_every_smoke_tier_job_is_named_by_can_enqueue(self):
        """main() == 0 is also true of a check that read a gate and no jobs.

        So this pins the real coverage: the gate's own `needs:` list,
        read out of the workflow, against the job ids in it.
        """
        import yaml
        path = REPO / '.github' / 'workflows' / 'ci.yml'
        with open(path, encoding='utf-8') as handle:
            workflow = yaml.safe_load(handle)
        jobs = set(workflow['jobs'])
        gated = set()
        for gate in CHECK.GATES:
            gated.update(CHECK.needs_of(workflow['jobs'][gate]))
        ungated = jobs - gated - set(CHECK.GATES) - set(CHECK.UNGATED_GATES)
        self.assertEqual(set(CHECK.ALLOWED), ungated)
        # And the gate lists are not empty, which the assertion above
        # would otherwise tolerate if ALLOWED grew to hold everything.
        self.assertIn('lint', gated)
        self.assertIn('build', gated)


if __name__ == '__main__':
    unittest.main(verbosity=2 if '-v' in sys.argv else 1)
