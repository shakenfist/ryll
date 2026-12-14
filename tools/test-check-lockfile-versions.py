#!/usr/bin/env python3

"""Unit tests for tools/check-lockfile-versions.py.

The script's failure mode is the same silence one step further out than
the one it was written for: a check that reads no lockfile, matches no
workspace crate or resolves every version to None passes exactly as a
clean tree does, and the stale entry it exists to catch is invisible
either way. So these tests cover each rule in both directions, the
version forms a member manifest can hold, and the sentinels that refuse
a vacuous pass. They also pin the real tree, because every other
assertion here is satisfied by the fixtures alone.

Stdlib only, as the script is.
"""

import importlib.util
import pathlib
import sys
import tempfile
import unittest
import unittest.mock

HERE = pathlib.Path(__file__).resolve().parent
REPO = HERE.parent
SPEC = importlib.util.spec_from_file_location('check_lockfile_versions',
                                              HERE / 'check-lockfile-versions.py')
CHECK = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(CHECK)

ROOT_MANIFEST = """\
[workspace]
members = ["crate-one", "crate-two"]

[workspace.package]
version = "1.2.3"
"""

# The inherited form, which every crate in this repository uses.
MEMBER = """\
[package]
name = "{name}"
version.workspace = true
"""

ROOT_LOCK = """\
version = 4

[[package]]
name = "crate-one"
version = "{one}"

[[package]]
name = "crate-two"
version = "{two}"

[[package]]
name = "serde"
version = "1.0.0"
source = "registry+https://github.com/rust-lang/crates.io-index"
"""

# A second workspace that pins a member by path, as the fuzz crate does.
DETACHED_LOCK = """\
version = 4

[[package]]
name = "crate-one"
version = "{one}"

[[package]]
name = "detached-fuzz"
version = "0.0.0"
"""


def tree(root, *, one='1.2.3', two='1.2.3', member_version=None, detached=None):
    """Write a fixture tree, by default a clean one."""
    root = pathlib.Path(root)
    (root / 'Cargo.toml').write_text(ROOT_MANIFEST)
    for name in ('crate-one', 'crate-two'):
        (root / name).mkdir()
        manifest = MEMBER.format(name=name)
        if member_version is not None and name == 'crate-one':
            manifest = f'[package]\nname = "{name}"\nversion = "{member_version}"\n'
        (root / name / 'Cargo.toml').write_text(manifest)
    (root / 'Cargo.lock').write_text(ROOT_LOCK.format(one=one, two=two))
    if detached is not None:
        (root / 'detached').mkdir()
        (root / 'detached' / 'Cargo.lock').write_text(DETACHED_LOCK.format(one=detached))
    return root

REAL_REFRESH = dict(CHECK.REFRESH)


class CheckLockfileVersions(unittest.TestCase):

    def setUp(self):
        # The real table names the fuzz lockfile, which fixture trees lack.
        patch = unittest.mock.patch.object(CHECK, 'REFRESH', {'Cargo.lock': 'make lock'})
        patch.start()
        self.addCleanup(patch.stop)

    def check(self, **kwargs):
        with tempfile.TemporaryDirectory() as scratch:
            return CHECK.check_tree(tree(scratch, **kwargs))

    def test_clean_tree_passes(self):
        failures, checked, _ = self.check()
        self.assertEqual(failures, [])
        self.assertEqual(checked, 2)

    def test_stale_entry_is_a_finding(self):
        failures, checked, _ = self.check(two='1.2.2')
        self.assertEqual(checked, 2)
        self.assertEqual(len(failures), 1)
        self.assertIn('crate-two is 1.2.2, but its manifest says 1.2.3', failures[0])
        # The finding names the way out, because the reader of a failed
        # hook has no other pointer to it.
        self.assertIn('make lock', failures[0])

    def test_every_stale_entry_is_reported(self):
        # Not just the first: a release bump leaves one per crate the
        # lockfile pins, and a reader who fixes only the reported one
        # runs the check again for the next.
        failures, _, _ = self.check(one='1.2.2', two='1.2.2')
        self.assertEqual(len(failures), 2)

    def test_detached_lockfile_is_checked_too(self):
        # The #902 shape: the root lock moves with the bump and a
        # second workspace's lock does not.
        failures, checked, _ = self.check(detached='1.2.2')
        self.assertEqual(checked, 3)
        self.assertTrue(any('detached/Cargo.lock: crate-one is 1.2.2' in failure for failure in failures))

    def test_unrecorded_lockfile_is_a_finding_on_its_own(self):
        # Even when its versions agree. A lockfile the release bump has
        # no command for is the gap that lets a stale entry happen; the
        # fixture's detached lock is not in REFRESH.
        failures, _, _ = self.check(detached='1.2.3')
        self.assertEqual(len(failures), 1)
        self.assertIn('no refresh command recorded', failures[0])
        self.assertIn('bump_version()', failures[0])

    def test_literal_member_version_is_read_from_its_own_manifest(self):
        # A member that does not inherit is checked against what it
        # says, not against [workspace.package].
        failures, _, _ = self.check(member_version='9.9.9', one='9.9.9')
        self.assertEqual(failures, [])
        failures, _, _ = self.check(member_version='9.9.9', one='1.2.3')
        self.assertEqual(len(failures), 1)
        self.assertIn('crate-one is 1.2.3, but its manifest says 9.9.9', failures[0])

    def test_published_crate_of_the_same_name_is_ignored(self):
        # The sourced `serde` entry in the fixture stands for one: a
        # lockfile can hold a crates.io release of a crate that shares
        # a member's name, and only the sourceless entry is local.
        with tempfile.TemporaryDirectory() as scratch:
            root = tree(scratch)
            lock = root / 'Cargo.lock'
            lock.write_text(lock.read_text() + '\n[[package]]\nname = "crate-one"\nversion = "0.0.1"\n'
                            'source = "registry+https://github.com/rust-lang/crates.io-index"\n')
            failures, checked, _ = CHECK.check_tree(root)
        self.assertEqual(failures, [])
        self.assertEqual(checked, 2)

    def test_refresh_entry_with_no_lockfile_is_a_finding(self):
        # A deleted or moved lockfile must not leave its refresh command
        # looking like coverage.
        with unittest.mock.patch.object(CHECK, 'REFRESH', {'Cargo.lock': 'make lock', 'gone/Cargo.lock': 'x'}):
            failures, _, _ = self.check()
        self.assertEqual(len(failures), 1)
        self.assertIn('gone/Cargo.lock: recorded in REFRESH but not found', failures[0])

    def test_build_output_and_cargo_cache_are_not_read(self):
        # Vendored crates carry a lockfile each, none of which this has
        # any business checking.
        with tempfile.TemporaryDirectory() as scratch:
            root = tree(scratch)
            for skipped in ('target', '.cargo-cache', '.cargo-tools/registry'):
                (root / skipped).mkdir(parents=True)
                (root / skipped / 'Cargo.lock').write_text(ROOT_LOCK.format(one='0.0.1', two='0.0.1'))
            failures, checked, _ = CHECK.check_tree(root)
        self.assertEqual(failures, [])
        self.assertEqual(checked, 2)

    def test_a_tree_with_no_lockfile_does_not_read_as_clean(self):
        with tempfile.TemporaryDirectory() as scratch:
            root = tree(scratch)
            (root / 'Cargo.lock').unlink()
            failures, checked, _ = CHECK.check_tree(root)
        self.assertEqual(checked, 0)
        self.assertTrue(any('no lockfile was found' in failure for failure in failures))

    def test_a_tree_with_no_readable_members_does_not_read_as_clean(self):
        with tempfile.TemporaryDirectory() as scratch:
            root = tree(scratch)
            for name in ('crate-one', 'crate-two'):
                (root / name / 'Cargo.toml').unlink()
            failures, checked, _ = CHECK.check_tree(root)
        self.assertEqual(checked, 0)
        self.assertTrue(any('read nothing' in failure for failure in failures))
        self.assertTrue(any('listed as a workspace member but not found' in failure for failure in failures))

    def test_lockfile_holding_no_workspace_crate_does_not_read_as_clean(self):
        # main()'s sentinel, not check_tree()'s: the tree parses, the
        # lockfile is recorded, and nothing in it is ours.
        with tempfile.TemporaryDirectory() as scratch:
            root = tree(scratch)
            (root / 'Cargo.lock').write_text('version = 4\n\n[[package]]\nname = "serde"\nversion = "1.0.0"\n'
                                             'source = "registry+https://github.com/rust-lang/crates.io-index"\n')
            self.assertEqual(CHECK.main([str(root)]), 1)

    def test_malformed_lockfile_is_a_finding_not_a_traceback(self):
        with tempfile.TemporaryDirectory() as scratch:
            root = tree(scratch)
            (root / 'Cargo.lock').write_text('this is [not toml\n')
            failures, _, _ = CHECK.check_tree(root)
        self.assertTrue(any('Cargo.lock: is not valid TOML' in failure for failure in failures))

    def test_detached_lockfile_holding_no_workspace_crate_is_a_finding(self):
        # The root lock keeps the tree-wide total non-zero, so only a
        # per-lockfile floor sees the detached one go quiet.
        with tempfile.TemporaryDirectory() as scratch:
            root = tree(scratch, detached='1.2.3')
            (root / 'detached' / 'Cargo.lock').write_text('version = 4\n')
            with unittest.mock.patch.object(CHECK, 'REFRESH', {'Cargo.lock': 'make lock',
                                                               'detached/Cargo.lock': 'make x'}):
                failures, _, _ = CHECK.check_tree(root)
        self.assertEqual(len(failures), 1)
        self.assertIn('detached/Cargo.lock: records no workspace crate', failures[0])

    def test_the_real_tree_is_clean(self):
        # The assertion that would have caught #902, and the only one
        # here that reads this repository rather than a fixture.
        patch = unittest.mock.patch.dict(CHECK.REFRESH, REAL_REFRESH, clear=True)
        patch.start()
        self.addCleanup(patch.stop)
        failures, checked, _ = CHECK.check_tree(REPO)
        self.assertEqual(failures, [])
        self.assertGreaterEqual(checked, 11, 'seven members in the root lock, four path members in the fuzz lock')

    def test_every_refresh_command_is_called_by_bump_version(self):
        # The check demands a REFRESH entry for each lockfile; nothing
        # else ties that table to the release bump that must run it.
        script = (HERE / 'propose-release.sh').read_text()
        start = script.index('bump_version() {')
        body = script[start:script.index('\n}', start)]
        for command in REAL_REFRESH.values():
            self.assertIn(command, body, f'bump_version() in propose-release.sh does not run `{command}`')


if __name__ == '__main__':
    unittest.main(verbosity=2 if '-v' in sys.argv else 1)
