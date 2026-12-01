#!/usr/bin/env python3
"""Offline generator for public-native-inventory-v1 from a read-only old export.

Metadata and counts only. Bodies are parsed in memory, counted, and dropped; they are
never printed, copied, written or sent to Slack or a database. Only the daily JSON files
of the explicitly listed pilot channels are opened. Files over 16 MiB are not opened.
Everything else (non-daily files, symlinks, invalid or over-limit files, duplicate
content) is listed in pending.json by hashed relative path and is not imported.

Output is a fresh 0600 bundle in an owner 0700 parent outside this checkout:
inventory.json, locators.json, pending.json and generation-receipt.safe.json. The
bundle is the input of scripts/prepare-public-native.py --verify-originals.
"""
import argparse
import importlib.util
import json
import os
from pathlib import Path
import re
import stat
import sys
import unicodedata
from datetime import datetime

_PREPARE_SPEC = importlib.util.spec_from_file_location(
    'public_native_prepare', Path(__file__).resolve().parent / 'prepare-public-native.py')
prep = importlib.util.module_from_spec(_PREPARE_SPEC)
_PREPARE_SPEC.loader.exec_module(prep)

Rejected = prep.Rejected
require = prep.require

PARSER_REVISION = prep.PUBLIC_IMPORT_PARSER_REVISION
HISTORICAL_STATUS = 'unique_historical_scope_evidence'
MAX_PILOTS = 512
PLANNING_OBSERVATION_BUDGET = prep.MAX_PLANNED_OBSERVATIONS
DAILY_NAME = re.compile(r'\A\d{4}-\d{2}-\d{2}\.json\Z')
REPOSITORY = Path(__file__).resolve().parent.parent


def nfc(text):
    return unicodedata.normalize('NFC', text)


def pinned_bytes(path, expected):
    require(prep.hex_sha(expected), 'pin_invalid')
    data = prep.read_file(Path(path), prep.METADATA_LIMIT, True)
    require(prep.sha(data) == expected, 'metadata_pin_mismatch')
    return data


def find_channel_directory(directory_names, channel_name):
    """Exact match after NFC normalization on both sides. Zero or several matches are rejected."""
    require(isinstance(channel_name, str) and channel_name and '/' not in channel_name
            and '\x00' not in channel_name and channel_name not in ('.', '..'), 'channel_name_invalid')
    wanted = nfc(channel_name)
    matches = sorted(name for name in directory_names if nfc(name) == wanted)
    require(len(matches) == 1, 'channel_directory_missing_or_ambiguous')
    return matches[0]


def channel_rows(metadata, team):
    require(isinstance(metadata, dict) and metadata.get('version') == 1 and metadata.get('team_id') == team
            and prep.hex_sha(metadata.get('scope_sha256')) and isinstance(metadata.get('channels'), list),
            'metadata_scope_invalid')
    rows = {}
    for row in metadata['channels']:
        require(isinstance(row, dict) and all(key in row for key in
                ['id', 'name', 'kind', 'archived', 'bot_member', 'shared']), 'metadata_channel_fields')
        require(prep.identifier(row['id'], 'C') and row['id'] not in rows, 'metadata_channel_invalid')
        rows[row['id']] = row
    return rows


def pilot_targets(pilot, plan_targets, rows):
    prep.exact_fields(pilot, ['slack_channel_ids'], 'pilot_fields')
    ids = pilot['slack_channel_ids']
    require(type(ids) is list and 1 <= len(ids) <= MAX_PILOTS and len(set(ids)) == len(ids), 'pilot_ids_invalid')
    selected = []
    for channel_id in sorted(ids):
        require(prep.identifier(channel_id, 'C') and channel_id in plan_targets, 'pilot_outside_frozen_plan')
        row = rows.get(channel_id)
        require(row is not None and row['kind'] == 'public' and row['archived'] is False
                and row['shared'] is False and row['bot_member'] is True, 'pilot_not_eligible')
        selected.append(plan_targets[channel_id])
    return selected


def check_approval(approval, approval_sha, metadata_sha, scope_sha, target_count):
    approves = approval.get('approves') if isinstance(approval, dict) else None
    require(isinstance(approves, list) and {'collection', 'historical_import'} <= set(approves)
            and approval.get('approval_state') == 'approved_by_owner'
            and approval.get('scope_count') == target_count
            and approval.get('scope_sha256') == scope_sha
            and approval.get('channel_metadata_names_sha256') == metadata_sha
            and prep.hex_sha(approval.get('historical_mapping_sha256')), 'approval_record_mismatch')
    return approval['historical_mapping_sha256']


def expected_mapping_hash(team, channel_id, historical_sha, approval_sha):
    # Formula from the 2026-10-11 mapping_evidence_hash definition (canonical JSON, sha256).
    return prep.digest({'version': 1, 'slack_team_id': team, 'slack_channel_id': channel_id,
                        'historical_mapping_sha256': historical_sha, 'approval_evidence_sha256': approval_sha})


def pending_entry(relpath, reason, size_bytes=None, records_seen=None):
    # Hashed path: the pending file names no channel or file names.
    return {'pending_id': prep.digest(['slacklogger.public-native.generation-pending.v1', relpath]),
            'reason': reason, 'size_bytes': size_bytes, 'records_seen': records_seen}


def scan_pilot_directory(root, dirname, target, team, seen, pending):
    sources, locators = [], []
    directory = root / dirname
    for entry in sorted(os.scandir(directory), key=lambda item: item.name):
        relpath = f'{dirname}/{entry.name}'
        if not DAILY_NAME.match(entry.name):
            reason = 'non_daily_file' if entry.name.endswith('.json') else 'unexpected_entry'
            pending.append(pending_entry(relpath, reason))
            continue
        try:
            datetime.strptime(entry.name[:-5], '%Y-%m-%d')
        except ValueError:
            pending.append(pending_entry(relpath, 'invalid_daily_name'))
            continue
        info = os.lstat(entry.path)
        if stat.S_ISLNK(info.st_mode):
            pending.append(pending_entry(relpath, 'symlink_rejected'))
            continue
        if not stat.S_ISREG(info.st_mode):
            pending.append(pending_entry(relpath, 'not_regular_file'))
            continue
        if info.st_size > prep.SOURCE_LIMIT:
            # Not opened: size comes from metadata only.
            pending.append(pending_entry(relpath, 'input_too_large', size_bytes=info.st_size))
            continue
        data = prep.read_file(directory / entry.name, prep.SOURCE_LIMIT, False)
        try:
            records = prep.parse_json(data)
        except Rejected:
            pending.append(pending_entry(relpath, 'invalid_daily_json', size_bytes=len(data)))
            continue
        if type(records) is not list:
            pending.append(pending_entry(relpath, 'daily_not_array', size_bytes=len(data)))
            continue
        count = len(records)
        del records
        if count == 0:
            pending.append(pending_entry(relpath, 'empty_daily_file', size_bytes=len(data), records_seen=0))
            continue
        if count > prep.MAX_ROWS:
            pending.append(pending_entry(relpath, 'record_limit_exceeded', size_bytes=len(data),
                                         records_seen=count))
            continue
        source_sha = prep.sha(data)
        size = len(data)
        del data
        if source_sha in seen:
            pending.append(pending_entry(relpath, 'duplicate_source_sha256', size_bytes=size,
                                         records_seen=count))
            continue
        seen.add(source_sha)
        sources.append({
            'source_sha256': source_sha, 'source_kind': 'daily', 'size_bytes': size, 'records_seen': count,
            'source_team_id': team, 'source_channel_id': target['slack_channel_id'],
            'mapping_evidence_hash': target['mapping_evidence_hash'],
            'historical_scope_status': HISTORICAL_STATUS,
            'unit_id': prep.uid('slacklogger.public-native.unit.v1', {
                'source_sha256': source_sha, 'slack_team_id': team,
                'slack_channel_id': target['slack_channel_id']})})
        locators.append({'source_sha256': source_sha, 'root_index': 0, 'relative_path': relpath})
    return sources, locators


def generate(args):
    plan = prep.pinned_document(args.plan, args.plan_sha256)
    prep.validate_plan(plan)
    team = plan['slack_team_id']
    plan_targets = {target['slack_channel_id']: target for target in plan['targets']}

    metadata_bytes = pinned_bytes(args.channel_metadata, args.channel_metadata_sha256)
    metadata = prep.parse_json(metadata_bytes)
    approval = prep.pinned_document(args.approval, args.approval_sha256)
    definition = pinned_bytes(args.mapping_definition, args.mapping_definition_sha256)
    require(b'mapping_evidence_hash' in definition, 'mapping_definition_invalid')
    mapping_revision = Path(args.mapping_definition).stem
    require(prep.revision(mapping_revision), 'mapping_revision_invalid')
    pilot = prep.pinned_document(args.pilot_ids, args.pilot_ids_sha256)
    prep.validate_original_roots([Path(args.export_root)])
    require(prep.revision(args.manifest_batch_id), 'manifest_batch_id_invalid')
    out = Path(args.out)
    require(out.is_absolute() and not out.is_relative_to(REPOSITORY), 'output_inside_checkout')

    rows = channel_rows(metadata, team)
    selected = pilot_targets(pilot, plan_targets, rows)
    historical_sha = check_approval(approval, args.approval_sha256, prep.sha(metadata_bytes),
                                    metadata['scope_sha256'], len(plan['targets']))
    for target in selected:
        require(expected_mapping_hash(team, target['slack_channel_id'], historical_sha,
                                      args.approval_sha256) == target['mapping_evidence_hash'],
                'mapping_evidence_formula_mismatch')

    root = Path(args.export_root)
    directory_names = [entry.name for entry in os.scandir(root) if entry.is_dir(follow_symlinks=False)]
    sources, locators, pending, seen = [], [], [], set()
    for target in sorted(selected, key=lambda item: item['slack_channel_id']):
        name = rows[target['slack_channel_id']]['name']
        dirname = find_channel_directory(directory_names, name)
        found, located = scan_pilot_directory(root, dirname, target, team, seen, pending)
        sources.extend(found)
        locators.extend(located)
    require(sources, 'no_daily_sources')
    sources.sort(key=lambda item: item['source_sha256'])
    locators.sort(key=lambda item: item['source_sha256'])
    manifest_identity = [[s['source_sha256'], s['size_bytes'], s['records_seen'], s['source_channel_id']]
                         for s in sources]
    inventory = {
        'revision': 'public-native-inventory-v1',
        'source_manifest_sha256': prep.digest(['slacklogger.public-native.source-manifest.v1', team,
                                               manifest_identity]),
        'manifest_batch_id': args.manifest_batch_id,
        'parser_revision': PARSER_REVISION,
        'mapping_revision': mapping_revision,
        'sources': sources}
    prep.validate_inventory(inventory)
    locator_document = {'revision': 'public-native-original-locators-v1', 'entries': locators}
    prep.validate_locators(locator_document, inventory)
    inventory_bytes = prep.encoded(inventory)
    require(len(inventory_bytes) <= prep.METADATA_LIMIT, 'inventory_metadata_limit_exceeded')
    pending.sort(key=lambda item: (item['reason'], item['pending_id']))
    pending_document = {'revision': 'public-native-generation-pending-v1', 'sources': pending}
    locator_bytes = prep.encoded(locator_document)
    pending_bytes = prep.encoded(pending_document)
    records_total = sum(s['records_seen'] for s in sources)
    pending_by_reason = {reason: sum(p['reason'] == reason for p in pending)
                         for reason in sorted({p['reason'] for p in pending})}
    receipt = {
        'revision': 'public-native-inventory-generation-receipt-v1',
        'state': 'inventory_generated_runtime_pending',
        'pilot_count': len(selected),
        'inventory_sources': len(sources),
        'pending_sources': len(pending),
        'pending_by_reason': pending_by_reason,
        'records_seen_total': records_total,
        'exceeds_planning_observation_budget': records_total > PLANNING_OBSERVATION_BUDGET,
        'input_sha256': {'plan': args.plan_sha256, 'channel_metadata': args.channel_metadata_sha256,
                         'approval': args.approval_sha256, 'mapping_definition': args.mapping_definition_sha256,
                         'pilot_ids': args.pilot_ids_sha256},
        'mapping_revision': mapping_revision,
        'historical_scope_status': HISTORICAL_STATUS,
        'inventory_sha256': prep.sha(inventory_bytes),
        'locators_sha256': prep.sha(locator_bytes),
        'pending_sha256': prep.sha(pending_bytes),
        'bodies_retained': 0, 'raw_copies': 0, 'database_writes': 0, 'slack_connections': 0,
        'production_approved_by_tool': False}
    artifacts = {
        'inventory.json': inventory_bytes,
        'locators.json': locator_bytes,
        'pending.json': pending_bytes,
        'generation-receipt.safe.json': prep.encoded(receipt)}
    prep.write_bundle(out, artifacts)
    return {'state': receipt['state'], 'pilot_count': receipt['pilot_count'],
            'inventory_sources': receipt['inventory_sources'], 'pending_sources': receipt['pending_sources'],
            'records_seen_total': records_total, 'inventory_sha256': receipt['inventory_sha256'],
            'exceeds_planning_observation_budget': receipt['exceeds_planning_observation_budget']}


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument('--plan', type=Path, required=True)
    parser.add_argument('--plan-sha256', required=True)
    parser.add_argument('--channel-metadata', type=Path, required=True)
    parser.add_argument('--channel-metadata-sha256', required=True)
    parser.add_argument('--approval', type=Path, required=True)
    parser.add_argument('--approval-sha256', required=True)
    parser.add_argument('--mapping-definition', type=Path, required=True)
    parser.add_argument('--mapping-definition-sha256', required=True)
    parser.add_argument('--pilot-ids', type=Path, required=True)
    parser.add_argument('--pilot-ids-sha256', required=True)
    parser.add_argument('--export-root', type=Path, required=True,
                        help='Old export root, read-only. Must be a canonical absolute directory.')
    parser.add_argument('--manifest-batch-id', required=True)
    parser.add_argument('--out', type=Path, required=True,
                        help='Fresh child of an owner 0700 directory outside the checkout.')
    args = parser.parse_args(argv)
    try:
        print(json.dumps(generate(args), sort_keys=True))
        return 0
    except Rejected as error:
        print('public-native inventory rejected: ' + str(error), file=sys.stderr)
        return 2
    except (OSError, ValueError, TypeError, KeyError, AttributeError, OverflowError, RecursionError):
        print('public-native inventory rejected: input_or_filesystem', file=sys.stderr)
        return 2


if __name__ == '__main__':
    sys.exit(main())
