#!/usr/bin/env python3
"""Synthetic pinned inputs for the owner-SQL rollout step of the fixture driver.

Runs the real scripts/generate_owner_channel_sql.py CLI on synthetic inputs. It never runs SQL
and never touches a database, Slack, SSH, WSL or the network. The one existing channel is the
row the driver reads back from the rollout database (--existing-uuid, --existing-slack), so the
plan agrees with the real row. The other 139 channels are synthetic; the workspace and team
match the 15-era seed in apps/slacklogger/tests/directory_postgres.rs (workspace 0xB001,
team TSYNTHETIC01). Every identifier is synthetic.

Usage (the fixture driver supplies an absolute, owner-0700 root outside the repository):
  python3 -I -B tests/owner-sql/synthetic_rollout.py --root ABS_ROOT --variant VARIANT \
      --existing-uuid UUID --existing-slack CID

Variants:
  missing-existing  140 scope rows including the existing channel; NO --existing-ids. The
                    existing row is enabled, so the generated verify must abort (P0001).
  existing          the same scope with --existing-ids naming the existing channel.
  existing-mismatch the same, but the plan gives the existing channel a different UUID.
  id-mismatch       139 new channels only, every planned UUID moved (no existing row).

Creates ABS_ROOT/<variant>-inputs and ABS_ROOT/<variant>-out (both new, mode 0700). Exit 0 on
success, 2 when refused. Prints only the generator's count/validation JSON, never identifiers.
"""
import argparse
import datetime
import importlib.util
import json
import os
from pathlib import Path
import re
import sys
import uuid

REPO_ROOT = Path(__file__).resolve().parents[2]
GENERATOR = REPO_ROOT / 'scripts' / 'generate_owner_channel_sql.py'

WORKSPACE = str(uuid.UUID(int=0xB001))
TEAM = 'TSYNTHETIC01'
NEW_COUNT = 139
CHANNEL_UUID_BASE = 0xA000
MISMATCH_OFFSET = 0x4000
DATABASE_IDENTITY = str(uuid.UUID(int=0xC001))
# variant -> (existing channel in scope, existing-ids flag, UUID offset of the existing plan row,
#             UUID offset of the new plan rows)
VARIANTS = {
    'missing-existing': (True, False, 0, 0),
    'existing': (True, True, 0, 0),
    'existing-mismatch': (True, True, MISMATCH_OFFSET, 0),
    'id-mismatch': (False, False, 0, MISMATCH_OFFSET),
}
UUID_TEXT = re.compile(r'[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}')
SLACK_TEXT = re.compile(r'C[A-Z0-9]{8,31}')


def load_generator():
    spec = importlib.util.spec_from_file_location('generate_owner_channel_sql', GENERATOR)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


gen = load_generator()


def slack_channel(index):
    return f'C{index:08d}'


def channel_uuid(index, offset=0):
    return str(uuid.UUID(int=CHANNEL_UUID_BASE + index + offset))


def evidence(index):
    return gen.sha256_hex(f'synthetic-evidence-{index}'.encode('ascii'))


def pin(directory, key, document):
    """Write one pinned input owner-only and return (path, sha256) for the generator."""
    data = gen.encode_document(document) if isinstance(document, dict) else document
    path = directory / f'{key}.json'
    descriptor = os.open(path, os.O_WRONLY | os.O_CREAT | os.O_EXCL | os.O_NOFOLLOW, 0o600)
    with os.fdopen(descriptor, 'wb') as stream:
        stream.write(data)
    return str(path), gen.sha256_hex(data)


def make_directory(path):
    os.mkdir(path, 0o700)
    os.chmod(path, 0o700)
    return Path(path)


def build_inputs(directory, variant, existing_uuid, existing_slack, checked_at):
    with_existing, use_existing_ids, existing_offset, new_offset = VARIANTS[variant]
    new_indices = range(1, NEW_COUNT + 1)
    # Scope and metadata order: existing first (when present), then the new synthetic channels.
    rows = []
    if with_existing:
        rows.append({'slack': existing_slack, 'uuid': existing_uuid, 'offset_uuid': existing_offset,
                     'name': 'synthetic-existing', 'index': 0})
    for i in new_indices:
        rows.append({'slack': slack_channel(i), 'uuid': channel_uuid(i, new_offset),
                     'name': f'synthetic-channel-{i:03d}', 'index': i})
    scope_ids = [row['slack'] for row in rows]
    scope_path, scope_sha = pin(directory, 'scope', {'slack_channel_ids': scope_ids})
    plan_targets = []
    for row in rows:
        if row['index'] == 0:
            channel = str(uuid.UUID(int=uuid.UUID(row['uuid']).int + row['offset_uuid']))
        else:
            channel = row['uuid']
        plan_targets.append({
            'workspace_id': WORKSPACE,
            'channel_id': channel,
            'slack_team_id': TEAM,
            'slack_channel_id': row['slack'],
            'mapping_evidence_hash': evidence(row['index']),
        })
    plan_doc = {
        'version': 1,
        'database_identity': DATABASE_IDENTITY,
        'db_logical_hash': gen.database_logical_hash(DATABASE_IDENTITY),
        'workspace_id': WORKSPACE,
        'slack_team_id': TEAM,
        'targets': plan_targets,
    }
    plan_path, plan_sha = pin(directory, 'plan', plan_doc)
    metadata_doc = {
        'version': 1,
        'scope_sha256': scope_sha,
        'team_id': TEAM,
        'channels': [
            {
                'id': row['slack'],
                'name': row['name'],
                'kind': 'public',
                'archived': False,
                'bot_member': True,
                'shared': False,
            }
            for row in rows
        ],
    }
    metadata_path, metadata_sha = pin(directory, 'metadata', metadata_doc)
    argv = [
        '--scope', scope_path, '--scope-sha256', scope_sha,
        '--channel-metadata', metadata_path, '--channel-metadata-sha256', metadata_sha,
        '--plan', plan_path, '--plan-sha256', plan_sha,
        '--checked-at', checked_at,
    ]
    if use_existing_ids:
        existing_path, existing_sha = pin(directory, 'existing',
                                          {'slack_channel_ids': [existing_slack]})
        argv += ['--existing-ids', existing_path, '--existing-ids-sha256', existing_sha]
    return argv


def generate(root, variant, existing_uuid=None, existing_slack=None):
    """Return the generator's exit code (0 success, 2 refused) for one synthetic variant."""
    if variant not in VARIANTS:
        return 2
    if not Path(root).is_absolute():
        return 2
    root_path = Path(os.path.realpath(root))
    if root_path == REPO_ROOT or REPO_ROOT in root_path.parents:
        return 2
    with_existing = VARIANTS[variant][0]
    if with_existing and (not existing_uuid or not existing_slack):
        return 2
    if with_existing and (not UUID_TEXT.fullmatch(existing_uuid) or not SLACK_TEXT.fullmatch(existing_slack)):
        return 2
    now = datetime.datetime.now(datetime.timezone.utc).replace(microsecond=0)
    checked_at = (now - datetime.timedelta(hours=1)).strftime('%Y-%m-%dT%H:%M:%SZ')
    inputs = make_directory(root_path / f'{variant}-inputs')
    output = make_directory(root_path / f'{variant}-out')
    argv = build_inputs(inputs, variant, existing_uuid, existing_slack, checked_at)
    return gen.main(argv + ['--out-dir', str(output)])


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument('--root', required=True)
    parser.add_argument('--variant', required=True, choices=sorted(VARIANTS))
    parser.add_argument('--existing-uuid', default=None)
    parser.add_argument('--existing-slack', default=None)
    args = parser.parse_args(argv)
    try:
        return generate(args.root, args.variant, args.existing_uuid, args.existing_slack)
    except (OSError, ValueError, TypeError, KeyError):
        print('synthetic rollout refused: input_or_filesystem', file=sys.stderr)
        return 2


if __name__ == '__main__':
    sys.exit(main())
