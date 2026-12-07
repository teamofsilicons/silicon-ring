#!/usr/bin/env python3
"""Register Ring's Ting notification types from deploy/ting-types.json, as an author of `ring`.

  deploy/ting-types.py                       show what would change (reads the current types only)
  deploy/ting-types.py --apply               register new types, update changed descriptions/schemas
  deploy/ting-types.py --apply --retire      also re-describe two-part ring.* types Ring no longer sends

Run it before a release that sends a new type: Ting refuses a ting whose type is not registered.

Needs the Ting 0.4.0 CLI (`TING=/path/to/ting` to use another binary) and a Ting session for si:tos:
  silicon-accounts login --app ting -q | ting login --token-stdin

Since Ting 0.4.0 a type is exactly `ring.<tingid>` (ASCII letters and digits), with a description
and a JSON Schema for its `data`. Type names are permanent (there is no delete). The three-part
names Ring used before (`ring.call.incoming`, ...) stay in Ting's catalog as history; Ting refuses
new sends and edits for them, so they are only listed here.
"""

import argparse
import json
import os
import pathlib
import re
import subprocess
import sys
import tempfile

TYPES = pathlib.Path(__file__).resolve().parent / 'ting-types.json'
APP = 'ring'
NAME = re.compile(rf'^{APP}\.[A-Za-z0-9]+$')
RETIRED = 'Retired: Silicon Ring no longer sends this notification.'
TING = os.environ.get('TING', 'ting')


def fail(message):
    raise SystemExit(f'ting-types: {message}')


def ting(*args):
    result = subprocess.run([TING, *args, '--json'], text=True, capture_output=True)
    if result.returncode != 0:
        fail(f'ting {" ".join(args[:2])} failed: {(result.stderr or result.stdout).strip()[:400]}')
    return json.loads(result.stdout) if result.stdout.strip() else {}


def current_types():
    found, cursor = {}, None
    while True:
        args = ['types', 'list', '--app', APP, '--limit', '100']
        if cursor:
            args += ['--cursor', cursor]
        page = ting(*args)
        for item in page.get('items', []):
            found[item['type']] = {'description': item.get('description', ''), 'schema': item.get('schema')}
        cursor = page.get('next_cursor')
        if not cursor:
            return found


def check_cli():
    version = ting('--version').get('version', '0')
    if tuple(int(p) for p in re.findall(r'\d+', version)[:2]) < (0, 4):
        fail(f'{TING} is Ting CLI {version}; two-part types with schemas need 0.4.0 or later (set TING=...)')


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument('--apply', action='store_true', help='make the changes (otherwise only show them)')
    parser.add_argument('--retire', action='store_true', help='re-describe two-part ring.* types that Ring does not send')
    args = parser.parse_args()

    wanted = json.loads(TYPES.read_text())
    for name, spec in wanted.items():
        description, schema = spec.get('description', ''), spec.get('schema')
        if not NAME.match(name):
            fail(f'{name}: names are {APP}.<letters and digits>')
        if not 0 < len(description.encode()) <= 1000:
            fail(f'{name}: descriptions are 1-1000 bytes')
        if not isinstance(schema, (dict, bool)):
            fail(f'{name}: the schema must be a JSON Schema object or boolean')

    check_cli()
    existing = current_types()
    plan = {
        'register': sorted(n for n in wanted if n not in existing),
        'update': sorted(n for n in wanted if n in existing and existing[n] != wanted[n]),
        'unchanged': sorted(n for n in wanted if existing.get(n) == wanted[n]),
        'legacy': sorted(n for n in existing if n not in wanted),
    }
    retire = [n for n in plan['legacy'] if NAME.match(n) and existing[n]['description'] != RETIRED] if args.retire else []
    print(json.dumps({**plan, 'retire': retire}, indent=2))
    if not args.apply:
        print('dry run: nothing changed (pass --apply)', file=sys.stderr)
        return 0

    with tempfile.TemporaryDirectory() as scratch:
        def schema_file(name):
            path = pathlib.Path(scratch) / f'{name}.json'
            path.write_text(json.dumps(wanted[name]['schema']))
            return f'@{path}'

        for name in plan['register']:
            ting('types', 'register', '--app', APP, '--type', name,
                 '--description', wanted[name]['description'], '--schema', schema_file(name))
            print(f'registered {name}', file=sys.stderr)
        for name in plan['update']:
            ting('types', 'update', '--app', APP, '--type', name,
                 '--description', wanted[name]['description'], '--schema', schema_file(name))
            print(f'updated {name}', file=sys.stderr)
        for name in retire:
            ting('types', 'update', '--app', APP, '--type', name, '--description', RETIRED)
            print(f'retired {name}', file=sys.stderr)
    return 0


if __name__ == '__main__':
    sys.exit(main())
