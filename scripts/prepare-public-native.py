#!/usr/bin/env python3
"""Pinned metadata planning; optional read-only verification of approved originals.

No Slack access, DB connection, autojoin, raw copying or normalized input creation.
Only exact bindings in the supplied frozen plan are eligible. Future bot membership
does not extend that plan. Unmapped/nonmember/oversized sources stay pending.
"""
import argparse
import hashlib
import json
import os
from pathlib import Path
import stat
import sys
import uuid

METADATA_LIMIT = 2 * 1024 * 1024
SOURCE_LIMIT = 16 * 1024 * 1024
MAX_ROWS = 1000
PUBLIC_IMPORT_PARSER_REVISION = 'slack-standard-offline-v5'
MAX_UNITS = 128
MAX_REFS = 128
MAX_SOURCES = 4096
MAX_PLANNED_OBSERVATIONS = 50000
OUTPUT_LIMIT = 64 * 1024 * 1024


class Rejected(Exception):
    pass


def require(ok, code):
    if not ok:
        raise Rejected(code)


def sha(data):
    return hashlib.sha256(data).hexdigest()


def canonical(value):
    return json.dumps(value, sort_keys=True, ensure_ascii=True, separators=(',', ':'),
                      allow_nan=False).encode('ascii')


def digest(value):
    return sha(canonical(value))


def uid(domain, value):
    return str(uuid.UUID(hex=digest([domain, value])[:32]))


def hex_sha(value):
    return isinstance(value, str) and len(value) == 64 and all(c in '0123456789abcdef' for c in value)


def integer(value, lower, upper):
    return type(value) is int and lower <= value <= upper


def exact_fields(value, fields, code):
    require(type(value) is dict and set(value) == set(fields), code)


def identifier(value, prefix):
    return (isinstance(value, str) and 9 <= len(value) <= 32 and value.startswith(prefix)
            and all(c in 'ABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789' for c in value))


def nonnil_uuid(value):
    try:
        parsed = uuid.UUID(value)
        return parsed.int != 0 and str(parsed) == value
    except (ValueError, TypeError, AttributeError):
        return False


def revision(value):
    return (isinstance(value, str) and 1 <= len(value) <= 128
            and all(c in 'abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789._-' for c in value))


def unique_object(pairs):
    result = {}
    for key, value in pairs:
        require(key not in result, 'duplicate_json_key')
        result[key] = value
    return result


def parse_json(data):
    try:
        return json.loads(data, object_pairs_hook=unique_object,
                          parse_constant=lambda _: (_ for _ in ()).throw(Rejected('nonfinite_json')))
    except Rejected:
        raise
    except (ValueError, UnicodeError, RecursionError):
        raise Rejected('invalid_json') from None


def stable_facts(info):
    return (info.st_dev, info.st_ino, info.st_size, info.st_mtime_ns, info.st_ctime_ns, info.st_nlink)


def open_path(path):
    """Walk every component without symlinks; return an owned FD and parent FD."""
    path = Path(path)
    require(path.is_absolute() and '..' not in path.parts, 'noncanonical_path')
    require(str(path) == os.path.abspath(str(path)), 'noncanonical_path')
    parts = path.parts[1:]
    require(bool(parts), 'nonregular_file')
    directory = os.open('/', os.O_RDONLY | os.O_DIRECTORY | os.O_CLOEXEC)
    try:
        for part in parts[:-1]:
            next_fd = os.open(part, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW | os.O_CLOEXEC,
                              dir_fd=directory)
            os.close(directory)
            directory = next_fd
        fd = os.open(parts[-1], os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK | os.O_CLOEXEC,
                     dir_fd=directory)
        return fd, directory
    except BaseException:
        os.close(directory)
        raise


def read_file(path, limit, private):
    fd, parent = open_path(path)
    try:
        before = os.fstat(fd)
        require(stat.S_ISREG(before.st_mode) and before.st_nlink >= 1 and before.st_size <= limit,
                'file_bounds_or_type')
        if private:
            directory = os.fstat(parent)
            require(before.st_nlink == 1 and before.st_uid == os.geteuid()
                    and stat.S_IMODE(before.st_mode) == 0o600
                    and directory.st_uid == os.geteuid() and stat.S_IMODE(directory.st_mode) == 0o700,
                    'metadata_permissions')
        with os.fdopen(fd, 'rb', closefd=False) as file:
            data = file.read(limit + 1)
        require(len(data) == before.st_size and len(data) <= limit
                and stable_facts(before) == stable_facts(os.fstat(fd)), 'file_changed')
        return data
    finally:
        os.close(fd)
        os.close(parent)


def pinned_document(path, expected):
    require(hex_sha(expected), 'metadata_pin_invalid')
    data = read_file(path, METADATA_LIMIT, True)
    require(sha(data) == expected, 'metadata_pin_mismatch')
    return parse_json(data)


def validate_target(target):
    exact_fields(target, ['workspace_id', 'channel_id', 'slack_team_id', 'slack_channel_id',
                          'mapping_evidence_hash'], 'target_fields')
    require(nonnil_uuid(target['workspace_id']) and nonnil_uuid(target['channel_id'])
            and identifier(target['slack_team_id'], 'T') and identifier(target['slack_channel_id'], 'C')
            and hex_sha(target['mapping_evidence_hash']), 'target_invalid')


def validate_plan(plan):
    exact_fields(plan, ['version', 'database_identity', 'db_logical_hash', 'workspace_id',
                       'slack_team_id', 'targets'], 'plan_fields')
    require(type(plan['version']) is int and plan['version'] == 1
            and nonnil_uuid(plan['database_identity']) and nonnil_uuid(plan['workspace_id'])
            and identifier(plan['slack_team_id'], 'T') and hex_sha(plan['db_logical_hash'])
            and type(plan['targets']) is list and 1 <= len(plan['targets']) <= 512, 'plan_invalid')
    require(plan['db_logical_hash'] == digest(['slacklogger.ledger.database.v1', plan['database_identity']]),
            'database_identity_hash_mismatch')
    internal, external = set(), set()
    for target in plan['targets']:
        validate_target(target)
        require(target['workspace_id'] == plan['workspace_id'] and target['slack_team_id'] == plan['slack_team_id']
                and target['channel_id'] not in internal and target['slack_channel_id'] not in external,
                'plan_ambiguous_scope')
        internal.add(target['channel_id'])
        external.add(target['slack_channel_id'])


def validate_inventory(inventory):
    exact_fields(inventory, ['revision', 'source_manifest_sha256', 'manifest_batch_id', 'parser_revision',
                            'mapping_revision', 'sources'], 'inventory_fields')
    require(inventory['revision'] == 'public-native-inventory-v1'
            and inventory['parser_revision'] == PUBLIC_IMPORT_PARSER_REVISION
            and hex_sha(inventory['source_manifest_sha256'])
            and all(revision(inventory[key]) for key in ['manifest_batch_id', 'parser_revision', 'mapping_revision'])
            and type(inventory['sources']) is list and 1 <= len(inventory['sources']) <= MAX_SOURCES,
            'inventory_invalid')
    sources, units = set(), set()
    for source in inventory['sources']:
        exact_fields(source, ['source_sha256', 'source_kind', 'size_bytes', 'records_seen', 'source_team_id',
                              'source_channel_id', 'mapping_evidence_hash', 'historical_scope_status', 'unit_id'], 'source_fields')
        require(hex_sha(source['source_sha256']) and nonnil_uuid(source['unit_id'])
                and integer(source['size_bytes'], 0, 1024 * 1024 * 1024)
                and integer(source['records_seen'], 0, 1000000000)
                and source['source_kind'] in ['daily', 'excel', 'derived']
                and source['historical_scope_status'] in ['unique_historical_scope_evidence',
                    'no_historical_scope_evidence', 'conflicting_historical_scope_evidence']
                and source['source_sha256'] not in sources and source['unit_id'] not in units,
                'source_invalid_or_duplicate')
        require(source['mapping_evidence_hash'] is None or hex_sha(source['mapping_evidence_hash']),
                'source_mapping_evidence_invalid')
        for field, prefix in [('source_team_id', 'T'), ('source_channel_id', 'C')]:
            require(source[field] is None or identifier(source[field], prefix), 'source_scope_invalid')
        sources.add(source['source_sha256'])
        units.add(source['unit_id'])


def validate_locators(document, inventory):
    exact_fields(document, ['revision', 'entries'], 'locator_fields')
    require(document['revision'] == 'public-native-original-locators-v1'
            and type(document['entries']) is list and len(document['entries']) <= MAX_SOURCES,
            'locators_invalid')
    all_sources = {s['source_sha256'] for s in inventory['sources']}
    result = {}
    for entry in document['entries']:
        exact_fields(entry, ['source_sha256', 'root_index', 'relative_path'], 'locator_entry_fields')
        require(entry['source_sha256'] in all_sources and entry['source_sha256'] not in result
                and integer(entry['root_index'], 0, 127) and isinstance(entry['relative_path'], str),
                'locator_entry_invalid')
        relative = Path(entry['relative_path'])
        require(not relative.is_absolute() and relative.parts and '..' not in relative.parts
                and str(relative) == entry['relative_path'] and '\x00' not in entry['relative_path'],
                'locator_path_invalid')
        result[entry['source_sha256']] = entry
    return result


def original_path(entry, roots):
    require(entry['root_index'] < len(roots), 'original_root_missing')
    root = Path(roots[entry['root_index']])
    require(root.is_absolute() and '..' not in root.parts and root.resolve(strict=True) == root,
            'original_root_noncanonical')
    repository = Path(__file__).resolve().parent.parent
    path = root / entry['relative_path']
    require(not path.is_relative_to(repository), 'original_inside_checkout')
    # Every component is checked again during open, including approved root.
    require(path.is_relative_to(root), 'original_outside_approved_root')
    return path


def validate_original_roots(roots):
    require(1 <= len(roots) <= 128, 'original_root_limit')
    repository = Path(__file__).resolve().parent.parent
    for index, value in enumerate(roots):
        root = Path(value)
        require(root.is_absolute() and len(root.parts) >= 3 and '..' not in root.parts
                and root.resolve(strict=True) == root and root.is_dir()
                and not root.is_relative_to(repository), 'original_root_noncanonical_or_broad')
        for other in roots[index + 1:]:
            other = Path(other)
            require(not root.is_relative_to(other) and not other.is_relative_to(root),
                    'original_roots_overlap')


def verify_original(source, path):
    data = read_file(path, SOURCE_LIMIT, False)
    require(len(data) == source['size_bytes'] and sha(data) == source['source_sha256'],
            'original_hash_or_size_mismatch')
    records = parse_json(data)
    require(type(records) is list and len(records) == source['records_seen'] and len(records) <= MAX_ROWS,
            'original_shape_or_count_mismatch')
    # Inert shape check only. The actual product parser must still check every
    # record, edited.ts/deletion/version/aliases/files before its DB transaction.


def unit_for(source, index):
    observations = []
    for ordinal in range(source['records_seen']):
        coordinate = {'source_sha256': source['source_sha256'], 'direct_index_0based': ordinal}
        observations.append({'observation_id': digest({'source_kind': 'daily', 'source_coordinate': coordinate}),
                             'coordinate_sha256': digest(coordinate), 'original_ordinal': ordinal,
                             'record_index': ordinal})
    return {'unit_id': source['unit_id'], 'unit_index': index,
            'original_source_sha256': source['source_sha256'], 'observations': observations}


def manifest_for(inventory, plan, plan_sha, target, sources):
    identity = {'source_manifest_sha256': inventory['source_manifest_sha256'], 'collection_plan_sha256': plan_sha,
                'target': target, 'mapping_revision': inventory['mapping_revision'],
                'parser_revision': inventory['parser_revision'], 'sources': [s['source_sha256'] for s in sources]}
    return {'revision': 'ledger-public-native-manifest-v1', 'collection_plan_sha256': plan_sha,
            'target': target, 'batch': {'batch_id': uid('slacklogger.public-native.batch.v1', identity),
                'manifest_sha256': inventory['source_manifest_sha256'], 'manifest_batch_id': inventory['manifest_batch_id'],
                'database_target_sha256': plan['db_logical_hash'], 'workspace_id': target['workspace_id'],
                'channel_id': target['channel_id'], 'parser_revision': inventory['parser_revision'],
                'converter_revision': None, 'mapping_revision': inventory['mapping_revision'],
                'mapping_evidence_sha256': target['mapping_evidence_hash'], 'unit_count': len(sources),
                'observation_count': sum(s['records_seen'] for s in sources)},
            'units': [unit_for(source, index) for index, source in enumerate(sources, 1)]}


def encoded(value):
    # Compact canonical JSON is part of the pin; no platform-specific whitespace.
    return canonical(value) + b'\n'


def prepare(plan, plan_sha, inventory, inventory_sha, locators=None, roots=(), verify=False):
    validate_plan(plan)
    validate_inventory(inventory)
    require(len(roots) <= 128, 'original_root_limit')
    if verify:
        validate_original_roots(roots)
    by_scope = {(t['slack_team_id'], t['slack_channel_id']): t for t in plan['targets']}
    groups, pending, selected, paths = {}, [], [], {}
    planned_rows = 0
    for source in sorted(inventory['sources'], key=lambda s: s['source_sha256']):
        scope = (source['source_team_id'], source['source_channel_id'])
        reason = None
        if source['source_kind'] != 'daily':
            reason = 'conversion_lineage_required'
        elif source['historical_scope_status'] != 'unique_historical_scope_evidence':
            reason = source['historical_scope_status']
        elif scope not in by_scope:
            reason = 'outside_frozen_approved_targets'
        elif source['mapping_evidence_hash'] != by_scope[scope]['mapping_evidence_hash']:
            reason = 'mapping_evidence_mismatch'
        elif source['size_bytes'] > SOURCE_LIMIT:
            reason = 'input_too_large'
        elif source['records_seen'] > MAX_ROWS:
            reason = 'record_limit_exceeded'
        elif planned_rows + source['records_seen'] > MAX_PLANNED_OBSERVATIONS:
            reason = 'planning_observation_budget'
        if reason:
            pending.append({'source_sha256': source['source_sha256'], 'records_seen': source['records_seen'],
                            'reason': reason})
            continue
        if verify:
            require(locators is not None and source['source_sha256'] in locators, 'selected_locator_missing')
            path = original_path(locators[source['source_sha256']], roots)
            verify_original(source, path)
            paths[source['source_sha256']] = str(path)
        groups.setdefault(scope, []).append(source)
        selected.append(source)
        planned_rows += source['records_seen']
    artifacts, references, runtime = {}, [], []
    for scope, sources in sorted(groups.items()):
        target = by_scope[scope]
        chunks, current = [], []
        for source in sources:
            trial = current + [source]
            if len(trial) > MAX_UNITS or len(encoded(manifest_for(inventory, plan, plan_sha, target, trial))) > METADATA_LIMIT:
                require(bool(current), 'single_unit_metadata_limit')
                chunks.append(current)
                current = [source]
            else:
                current = trial
        if current:
            chunks.append(current)
        for chunk in chunks:
            manifest = manifest_for(inventory, plan, plan_sha, target, chunk)
            number = len(runtime) + 1
            manifest_name, pin_name, locator_name = (f'{kind}-{number:04d}.json' for kind in ['manifest', 'pin', 'locators'])
            manifest_bytes = encoded(manifest)
            require(len(manifest_bytes) <= METADATA_LIMIT, 'single_unit_metadata_limit')
            pin = {'manifest_file_sha256': sha(manifest_bytes), 'source_manifest_sha256': inventory['source_manifest_sha256'],
                   'collection_plan_sha256': plan_sha, 'target': target, 'mapping_revision': inventory['mapping_revision'],
                   'approved_source_sha256': sorted(s['source_sha256'] for s in chunk)}
            locator = {'revision': 'ledger-native-locators-v1', 'entries': [
                {'unit_index': index, 'source_sha256': source['source_sha256'],
                 'path': paths.get(source['source_sha256'])} for index, source in enumerate(chunk, 1)]}
            artifacts[manifest_name], artifacts[pin_name], artifacts[locator_name] = manifest_bytes, encoded(pin), encoded(locator)
            ref = {'reference_index': 0, 'batch_id': manifest['batch']['batch_id'], 'target': target,
                   'manifest_sha256': sha(manifest_bytes), 'pin_sha256': sha(artifacts[pin_name]),
                   'locators_sha256': sha(artifacts[locator_name]), 'unit_count': manifest['batch']['unit_count'],
                   'observation_count': manifest['batch']['observation_count']}
            references.append(ref)
            runtime.append({'batch_id': manifest['batch']['batch_id'], 'manifest': manifest_name,
                            'pin': pin_name, 'locators': locator_name, 'units': [
                                {'unit_index': unit['unit_index'], 'attempt_id': uid('slacklogger.public-native.attempt.v1',
                                 {'batch_id': manifest['batch']['batch_id'], 'unit_id': unit['unit_id']})}
                                for unit in manifest['units']]})
            require(sum(map(len, artifacts.values())) <= OUTPUT_LIMIT, 'output_budget_exceeded')
    # Metadata-only runs produce templates, not runnable waves with invented paths.
    if verify:
        artifacts['roots.json'] = encoded({'revision': 'public-native-original-roots-v1',
                                          'roots': [str(root) for root in roots]})
        for start in range(0, len(references), MAX_REFS):
            refs = [dict(r, reference_index=index) for index, r in enumerate(references[start:start + MAX_REFS], 1)]
            wave = {'revision': 'public-native-import-wave-v1', 'collection_plan_sha256': plan_sha,
                    'wave_id': uid('slacklogger.public-native.wave.v1', refs), 'batches': refs}
            artifacts[f'wave-{start // MAX_REFS + 1:04d}.json'] = encoded(wave)
    summary = {'revision': 'public-native-preparation-summary-v1', 'collection_plan_sha256': plan_sha,
               'inventory_sha256': inventory_sha, 'approved_target_count': len(plan['targets']),
               'inventory_sources': len(inventory['sources']), 'selected_sources': len(selected),
               'selected_observations': planned_rows, 'pending_sources': len(pending),
               'pending_observations': sum(p['records_seen'] for p in pending), 'batch_count': len(references),
               'originals_verified': verify, 'originals_changed': False, 'raw_copies': 0,
               'normalized_inputs_created': 0, 'database_writes': 0, 'production_approved_by_tool': False,
               'product_parser_verified': False, 'coverage_complete': False,
               'state': 'originals_verified_runtime_admission_pending' if verify else 'metadata_only_paths_pending',
               'pending_by_reason': {reason: sum(p['reason'] == reason for p in pending)
                                     for reason in sorted({p['reason'] for p in pending})}}
    artifacts['summary.json'] = encoded(summary)
    artifacts['pending.json'] = encoded({'revision': 'public-native-pending-v1', 'sources': pending})
    artifacts['runtime-metadata.json'] = encoded({'revision': 'public-native-runtime-metadata-v1',
                                                'runtime_admission_pending': True, 'batches': runtime})
    artifacts['transfer-selection.json'] = encoded({'revision': 'public-native-transfer-selection-v1',
        'raw_copy_authorized_by_tool': False, 'sources': [{'source_sha256': s['source_sha256'],
            'size_bytes': s['size_bytes'], 'locator': locators.get(s['source_sha256']) if locators else None} for s in selected]})
    require(all(len(data) <= METADATA_LIMIT for data in artifacts.values())
            and sum(map(len, artifacts.values())) <= OUTPUT_LIMIT, 'output_budget_exceeded')
    artifacts['checksums.json'] = encoded({name: sha(data) for name, data in sorted(artifacts.items())})
    return summary, artifacts


def write_bundle(out, artifacts):
    out = Path(out)
    require(out.is_absolute() and not out.exists() and out.parent.resolve(strict=True) == out.parent,
            'output_exists_or_noncanonical')
    parent_fd, ancestor_fd = open_path(out.parent)
    directory_fd = None
    try:
        parent = os.fstat(parent_fd)
        require(stat.S_ISDIR(parent.st_mode) and parent.st_uid == os.geteuid()
                and stat.S_IMODE(parent.st_mode) == 0o700, 'output_parent_permissions')
        os.mkdir(out.name, mode=0o700, dir_fd=parent_fd)
        directory_fd = os.open(out.name, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW | os.O_CLOEXEC,
                               dir_fd=parent_fd)
        created = os.fstat(directory_fd)
        for name, data in sorted(artifacts.items()):
            require(Path(name).name == name and name not in ('.', '..'), 'output_name_invalid')
            fd = os.open(name, os.O_WRONLY | os.O_CREAT | os.O_EXCL | os.O_NOFOLLOW | os.O_CLOEXEC,
                         0o600, dir_fd=directory_fd)
            with os.fdopen(fd, 'wb') as file:
                file.write(data)
                file.flush()
                os.fsync(file.fileno())
        os.fsync(directory_fd)
        current = os.stat(out.name, dir_fd=parent_fd, follow_symlinks=False)
        require((created.st_dev, created.st_ino) == (current.st_dev, current.st_ino), 'output_directory_changed')
        os.fsync(parent_fd)
    finally:
        if directory_fd is not None:
            os.close(directory_fd)
        os.close(parent_fd)
        os.close(ancestor_fd)


def main():
    parser = argparse.ArgumentParser(description=__doc__, epilog='''
All metadata: canonical absolute 0600 single-link files in an owner 0700 parent,
each pinned by a separately supplied SHA. PLAN uses the exact core
PublicCollectionPlan v1 fields. INVENTORY public-native-inventory-v1 requires
source_manifest_sha256, manifest_batch_id, parser_revision (exactly
slack-standard-offline-v5, never the legacy default v4), mapping_revision,
sources[{source_sha256,source_kind,size_bytes,records_seen,source_team_id,source_channel_id,
mapping_evidence_hash,historical_scope_status,unit_id}]. The source binding evidence
hash must exactly match the frozen target's mapping_evidence_hash. Source IDs must be backed by approved historical
metadata, never guessed from names; unit_id retains the original unit identity.
Only source_kind=daily original arrays are eligible. excel/derived inventory
entries stay pending/conversion_lineage_required, never relabeled as native.
The standard source-SHA/direct-ordinal coordinate and observation rules are kept.
LOCATORS public-native-original-locators-v1 contains entries[{source_sha256,
root_index,relative_path}], indexing explicitly approved --original-root values.
--check alone reads metadata only; --verify-originals explicitly enables bounded
read-only SHA/array-count checks. No source is copied. Sources outside the frozen
plan (including the excluded nonmember channels), >16MiB or >1000 rows remain
pending and are NOT read; never split/rewrite originals. A call plans at most
50000 observations; remaining sources stay pending for another explicit inventory.
The product parser, live public/nonshared/member admission and DB receipt remain
mandatory. Output contains private metadata, not production approval or complete
history proof. --out must be a fresh child of an owner 0700 directory. Failure
artifacts are retained; no automatic cleanup or reexecution occurs.
Verified bundles also contain roots.json (public-native-original-roots-v1,
roots[absolute paths]); its independent SHA is required by the runtime CLI.
Future operator command: SLACKLOGGER_MODE=production-public-import slacklogger
ledger-import-public --plan PLAN --plan-sha256 APPROVED_SHA --wave WAVE
--wave-sha256 SHA --reference-index N --manifest MANIFEST --manifest-sha256 SHA
--pin PIN --pin-sha256 SHA --locators LOCATORS --locators-sha256 SHA --roots ROOTS
--roots-sha256 SHA --unit-index N --attempt-id UUID --observed-at RFC3339.
One invocation runs ONE whole original <=16MiB/1000 rows, never an entire wave.
ledger-status-public uses the same context without unit/attempt/time and opens
no original. Runtime requires the unchanged frozen 140-target plan, exact fixed
DB/app role/identity and separately owner-issued admission rows (migration18).
The tool never grants authority. Retrying an unknown outcome keeps the SAME
attempt ID; a new attempt is only an explicit decision after DB reconciliation.
Keep the SAME pins, original bytes, parser/options and --observed-at on resume;
the durable prepared fingerprint is immutable for an attempt.
v4 -> v5 retains source-SHA/ordinal event IDs: conflicting existing inbox payloads
are held, not rewritten. Original unit IDs/coordinates can remain unchanged in
a NEW explicit revision batch (unit key is batch_id + unit_id); an existing
batch's parser/spec and old receipts cannot be changed. No automatic conflict
repair or replacement event IDs are generated; conflicting sources need review.
''', formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument('--plan', type=Path, required=True)
    parser.add_argument('--plan-sha256', required=True)
    parser.add_argument('--inventory', type=Path, required=True)
    parser.add_argument('--inventory-sha256', required=True)
    parser.add_argument('--locators', type=Path)
    parser.add_argument('--locators-sha256')
    parser.add_argument('--original-root', type=Path, action='append', default=[])
    parser.add_argument('--verify-originals', action='store_true')
    action = parser.add_mutually_exclusive_group(required=True)
    action.add_argument('--check', action='store_true')
    action.add_argument('--out', type=Path)
    args = parser.parse_args()
    try:
        plan = pinned_document(args.plan, args.plan_sha256)
        inventory = pinned_document(args.inventory, args.inventory_sha256)
        require((args.locators is None) == (args.locators_sha256 is None), 'locator_pin_required')
        require(not args.verify_originals or (args.locators is not None and args.original_root),
                'original_verification_requires_explicit_roots_and_locators')
        locators = validate_locators(pinned_document(args.locators, args.locators_sha256), inventory) if args.locators else None
        summary, artifacts = prepare(plan, args.plan_sha256, inventory, args.inventory_sha256,
                                     locators, args.original_root, args.verify_originals)
        if args.out:
            write_bundle(args.out, artifacts)
        print(json.dumps({key: summary[key] for key in ['state', 'approved_target_count', 'inventory_sources',
            'selected_sources', 'selected_observations', 'pending_sources', 'pending_observations',
            'originals_verified', 'originals_changed', 'raw_copies', 'database_writes', 'coverage_complete']},
            sort_keys=True))
        return 0
    except Rejected as error:
        print('public-native preparation rejected: ' + str(error), file=sys.stderr)
        return 2
    except (OSError, ValueError, TypeError, KeyError, OverflowError, RecursionError):
        print('public-native preparation rejected: input_or_filesystem', file=sys.stderr)
        return 2


if __name__ == '__main__':
    sys.exit(main())
