#!/usr/bin/env python3
"""Print the resolved dependency paths to a package in both minimal BMUX profiles.

Run inside nix develop. Use --expect-absent after a dependency is retired. Cargo
errors are never treated as absence. This checks the selected compilation target,
including host build dependencies; it does not claim native behavior was tested.
"""
import argparse
import os
import subprocess
import sys

SPLITS = ','.join('bundled-plugin-' + plugin for plugin in
                  ('pane-runtime', 'windows', 'sessions', 'contexts', 'clients'))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('packages', nargs='+', help='exact Cargo package names')
    parser.add_argument('--target', help='Cargo target triple (default: native)')
    parser.add_argument('--expect-absent', action='store_true')
    args = parser.parse_args()
    found = False
    root = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
    for profile, features in [('bare', []), ('splits', ['--features', SPLITS])]:
        cmd = ['cargo', 'tree', '--locked', '-p', 'bmux_cli', '--no-default-features',
               '-e', 'normal,build', *features]
        if args.target:
            cmd += ['--target', args.target]
        # Asking Cargo to invert a nonexistent package is itself an error. First
        # enumerate the graph, then invert only exact name/version pairs in it.
        rows = subprocess.check_output([*cmd, '--prefix', 'none', '-f', '{p}'],
                                       cwd=root, text=True).splitlines()
        for name in args.packages:
            versions = sorted({parts[1][1:] for row in rows if
                               len(parts := row.split()) >= 2 and parts[0] == name
                               and parts[1].startswith('v')})
            print(f'{profile} {name}: {", ".join(versions) or "absent"}', flush=True)
            for version in versions:
                found = True
                subprocess.run([*cmd, '-i', f'{name}@{version}'], cwd=root, check=True)
    return int(args.expect_absent and found)


if __name__ == '__main__':
    sys.exit(main())
