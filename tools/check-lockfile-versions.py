#!/usr/bin/env python3

"""Assert that every lockfile in the tree records the workspace crates at their manifest version.

The seven workspace crates inherit `[workspace.package].version`, and
two lockfiles record it: the root `Cargo.lock`, which `make lock`
rewrites, and `shakenfist-spice-protocol/fuzz/Cargo.lock`, which only
`make fuzz-lock` reaches -- the fuzz crate detaches from the parent
workspace (see its `[workspace]` table) and resolves its own lockfile
from the members it depends on by path, directly or transitively.

A lockfile left at the old version fails late and far from the edit that
caused it. Every build path passes `--locked` or `--frozen`, so the
refusal is not at the manifest that moved but at a `cargo fetch` in
whichever lane happens to resolve that lockfile next. For the fuzz
workspace that lane is nightly and nothing else enters it: `fuzz.yml`
runs on cron and `workflow_dispatch`, so no pull request resolves the
fuzz lock, and the first sign is a nightly that fails at its first step
days after the release it came from. That is how 0.4.0 went out (#902):
`cargo release version` moved the workspace crates to 0.4.0, `make lock`
rewrote the root lock, and the fuzz lock kept saying 0.3.0.

This check is cheap enough to run on every commit that touches a
manifest or a lockfile, which is the point: the stale entry is then a
red hook at the moment it is created rather than a broken lane later.
`tools/propose-release.sh` runs `pre-commit run --all-files` over the
bumped tree before it commits anything, so a release that forgets a
lockfile cannot reach a pull request.

Three rules, each of which can only fail in the loud direction:

  * every `[[package]]` entry in every lockfile that names a workspace
    member, and carries no `source` (so it is the local crate and not a
    crates.io release of the same name), records that member's manifest
    version;
  * every lockfile found has a refresh command recorded in REFRESH, so
    a new detached workspace cannot be added without deciding how the
    release bump reaches its lockfile -- which is the gap that made
    #902 possible, not the stale entry itself; and
  * at least one such entry was checked in each lockfile REFRESH names,
    and in the tree as a whole, so a lockfile that has been emptied, or
    a parse that silently matches nothing, does not read like a clean
    one.

Scope is the versions of the workspace's own crates. Whether the rest
of a lockfile is up to date is what `--locked` checks. For the root lock
that is every build; for the fuzz lock the only `--locked` lane is the
nightly, so a dependency change in fuzz/Cargo.toml made without
`make fuzz-lock` is still caught late. That gap is not closed here (see
docs/releasing.md).

Python 3.11+, standard library only (tomllib).

Run with no arguments to check the repository this lives in, or pass a
tree to check. Run with `python3 -I` so that a module planted beside it
in tools/ cannot shadow the standard library from inside the check.
"""

import os
import pathlib
import sys

try:
    import tomllib
except ImportError:  # pragma: no cover - environment, not logic
    sys.exit(
        'check-lockfile-versions: this check needs Python 3.11 or newer (tomllib).\n'
        'Refusing to pass: a check that cannot read a lockfile has found nothing, '
        'which is not the same as there being nothing to find.'
    )

# How each lockfile is refreshed. Keyed by path from the repository
# root, because that is what a finding has to name for the reader to
# act on it. A lockfile with no entry here is a finding in itself: the
# release bump in tools/propose-release.sh calls these commands and
# nothing discovers them, so an unlisted lockfile is one the bump does
# not reach.
REFRESH = {
    'Cargo.lock': 'make lock',
    'shakenfist-spice-protocol/fuzz/Cargo.lock': 'make fuzz-lock',
}

# Directories never descended when looking for lockfiles: build output,
# the committed cargo cache and the locally installed scanners in
# .cargo-tools (both hold a lockfile per vendored crate), and git's own
# tree. The walk is of the filesystem, not of git, on purpose: a stray
# Cargo.lock (a nested worktree, a vendor directory) is a finding.
SKIP = {'.git', 'target', '.cargo-cache', '.cargo-tools', 'node_modules', 'vendor', '.venv'}


def member_versions(root):
    """Map each workspace member's crate name to the version its manifest gives it.

    Member paths are read literally, as this workspace lists them; a glob
    entry is reported as not found rather than expanded. A crate cargo
    auto-discovers as a path dependency but the manifest does not list is
    out of scope and is not reported.
    """
    manifest = root / 'Cargo.toml'
    with manifest.open('rb') as handle:
        workspace = tomllib.load(handle).get('workspace', {})

    inherited = workspace.get('package', {}).get('version')
    versions = {}
    failures = []
    for member in workspace.get('members', []):
        path = root / member / 'Cargo.toml'
        if not path.exists():
            failures.append(f'{member}/Cargo.toml: listed as a workspace member but not found')
            continue
        with path.open('rb') as handle:
            package = tomllib.load(handle).get('package', {})
        name = package.get('name')
        if not name:
            failures.append(f'{member}/Cargo.toml: has no [package] name')
            continue
        version = package.get('version')
        if isinstance(version, dict) and version.get('workspace'):
            version = inherited
        if not isinstance(version, str):
            failures.append(f'{member}/Cargo.toml: {name} has no version this check can read')
            continue
        versions[name] = version

    return versions, failures


def find_lockfiles(root):
    """Every Cargo.lock in the tree, as paths relative to its root, sorted."""
    found = []
    for directory, dirnames, filenames in os.walk(root):
        dirnames[:] = [d for d in dirnames if d not in SKIP]
        if 'Cargo.lock' in filenames:
            found.append((pathlib.Path(directory) / 'Cargo.lock').relative_to(root))
    return sorted(found)


def check_lockfile(root, relative, versions):
    """Findings for one lockfile, and the number of member entries it was checked on."""
    key = relative.as_posix()
    try:
        with (root / relative).open('rb') as handle:
            packages = tomllib.load(handle).get('package', [])
    except tomllib.TOMLDecodeError as error:
        return [f'{key}: is not valid TOML ({error})'], 0

    fix = REFRESH.get(key)
    failures = []
    if fix is None:
        # Not a stale-version finding, but the condition that lets one
        # go unnoticed: nothing in the release bump refreshes a
        # lockfile nobody has recorded a command for.
        failures.append(
            f'{key}: no refresh command recorded, so the release bump does not reach it; add an entry '
            f'to REFRESH in tools/check-lockfile-versions.py and call it from bump_version() in '
            f'tools/propose-release.sh. If this is a scratch checkout or vendor directory, move it '
            f'outside the tree or add it to SKIP'
        )

    checked = 0
    for package in packages:
        name = package.get('name')
        if name not in versions:
            continue
        if 'source' in package:
            # A published release of a crate that shares its name with a
            # member, pulled in as somebody else's dependency. Only the
            # sourceless entry is the local crate.
            continue
        checked += 1
        recorded = package.get('version')
        if recorded != versions[name]:
            failures.append(
                f'{key}: {name} is {recorded}, but its manifest says {versions[name]}'
                + (f'; run `{fix}`' if fix else '')
            )

    return failures, checked


def check_tree(root):
    """Findings for the whole tree, member entries checked, and lockfiles found."""
    versions, failures = member_versions(root)
    if not versions:
        failures.append('no workspace member versions could be read, so this check read nothing')
        return failures, 0, 0

    lockfiles = find_lockfiles(root)
    if not lockfiles:
        failures.append('no lockfile was found, so this check read nothing')
        return failures, 0, 0

    present = {relative.as_posix() for relative in lockfiles}
    for key in REFRESH:
        if key not in present:
            failures.append(
                f'{key}: recorded in REFRESH but not found; remove the entry and its bump_version() call '
                f'if the lockfile is gone'
            )

    checked = 0
    for relative in lockfiles:
        found, count = check_lockfile(root, relative, versions)
        failures += found
        checked += count
        key = relative.as_posix()
        if key in REFRESH and not count:
            failures.append(f'{key}: records no workspace crate, so this check verified nothing in it')

    return failures, checked, len(lockfiles)


def main(argv):
    root = pathlib.Path(argv[0]) if argv else pathlib.Path(__file__).resolve().parent.parent
    failures, checked, lockfile_count = check_tree(root)

    if not checked and not failures:
        # A lockfile that records none of the workspace's crates, or a
        # parse that stopped matching them, reads exactly like a clean
        # tree. Neither is one.
        failures.append('no workspace crate was found in any lockfile, so this check verified nothing')

    if failures:
        print('check-lockfile-versions: findings', file=sys.stderr)
        for failure in failures:
            print(f'  - {failure}', file=sys.stderr)
        return 1

    print(f'check-lockfile-versions: {checked} workspace crate '
          f'{"entry" if checked == 1 else "entries"} across '
          f'{lockfile_count} lockfiles, clean')
    return 0


if __name__ == '__main__':
    sys.exit(main(sys.argv[1:]))
