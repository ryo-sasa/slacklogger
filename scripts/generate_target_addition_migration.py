#!/usr/bin/env python3
"""Offline generator: add collection targets (public or private) to the frozen plan.

Generalizes scripts/generate_plan_migration.py, which adds only private targets. Standard
library only. No Slack, database, SSH, WSL or network access. The reviewed helpers of
generate_plan_migration.py and generate_owner_channel_sql.py are reused by file path.

Subcommands:
  allocate  gives each added channel a fresh random UUID (the owner supplies the hashes).
  preview   computes the new plan, windows, schedule identity and counts. Writes nothing.
  forward   writes the new plan and windows, the owner registration SQL (targets staged as
            disabled), the admission rows, the schedule row replacement, an optional enable
            step, the directory and membership settings that include the added targets, and
            cutover-dry.sql / cutover-apply.sql.
  backward  removes added targets again. The target plan must be a subset of the current plan.
            Writes rollback-dry.sql / rollback-apply.sql. The private policy is never changed.

Nothing is applied here. The SQL runs only in the approved procedure, dry run first.

Output files are fresh only (mode 0600) in an existing owner-0700 absolute directory outside
the repository. Stdout and receipts carry counts and SHA-256 values only, never identifiers
or names.
"""
import argparse
import copy
import datetime
import importlib.util
import json
import os
from pathlib import Path
import re
import sys

REPO_ROOT = Path(__file__).resolve().parents[1]
GPM_PATH = REPO_ROOT / 'scripts' / 'generate_plan_migration.py'
TOOL_REVISION = 'generate-target-addition-v1'
MAX_DIRECTORY_TARGETS = 512
MAX_ADDITIONS = 64
PUBLIC = 'public'
PRIVATE = 'private'
KINDS = (PUBLIC, PRIVATE)
LABEL = re.compile(r'[a-z0-9][a-z0-9-]{0,19}')
COLLECTION_TABLE = 'collection_targets'


def _load(name, path):
    spec = importlib.util.spec_from_file_location(name, path)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


gpm = _load('generate_plan_migration', GPM_PATH)
owner = gpm.owner
planlib = gpm.planlib
require = gpm.require
sha256_hex = gpm.sha256_hex


# ---------------------------------------------------------------------------
# SQL templates. Same contract as generate_plan_migration.py, with the kind taken per row.
# ---------------------------------------------------------------------------

# The prelude adds one parameter: the number of added admission rows.
PRELUDE_SQL = gpm.PRELUDE_SQL.replace(
    "    (SELECT value FROM pm_params WHERE name = 'policy_mode') AS policy_mode;",
    "    (SELECT value::bigint FROM pm_params WHERE name = 'expected_added_admissions') AS expected_added_admissions,\n"
    "    (SELECT value FROM pm_params WHERE name = 'policy_mode') AS policy_mode;")
require(PRELUDE_SQL != gpm.PRELUDE_SQL, 'prelude_template_changed')

ADMISSIONS_SQL = r'''-- 追加する対象の承認行（公開または非公開）を新しく投入する。既存の行は変えない。
DO $$
DECLARE
    c pm_cfg%ROWTYPE;
BEGIN
    SELECT * INTO c FROM pm_cfg;
    IF (SELECT count(*) FROM pm_admissions) <> c.expected_added_admissions
       OR (SELECT count(DISTINCT channel_id) FROM pm_admissions) <> c.expected_added_admissions THEN
        RAISE EXCEPTION 'pm_admission_count';
    END IF;
    IF EXISTS (SELECT 1 FROM pm_admissions AS a
               WHERE a.channel_kind NOT IN ('public', 'private') OR NOT a.ordinary_public OR NOT a.collector_member
                  OR a.collection_plan_sha256 <> c.to_sha OR a.workspace_id <> c.workspace_id
                  OR a.fresh_until <= a.checked_at OR a.checked_at > clock_timestamp()
                  OR a.fresh_until <= clock_timestamp()
                  OR a.fresh_until - clock_timestamp() > interval '7 days') THEN
        RAISE EXCEPTION 'pm_admission_policy';
    END IF;
    IF EXISTS (SELECT 1 FROM pm_admissions AS a
               WHERE NOT EXISTS (
                   SELECT 1 FROM public.channels AS ch
                   JOIN public.workspaces AS w ON w.id = ch.workspace_id
                   JOIN public.collection_targets AS t
                     ON t.workspace_id = ch.workspace_id AND t.channel_id = ch.id
                   WHERE ch.workspace_id = a.workspace_id AND ch.id = a.channel_id
                     AND ch.slack_channel_id = a.slack_channel_id AND w.slack_team_id = a.slack_team_id
                     AND ch.kind = a.channel_kind AND public.channel_kind_admitted(ch.workspace_id, ch.kind)
                     AND t.approved_scope = 'messages')) THEN
        RAISE EXCEPTION 'pm_admission_binding';
    END IF;
    IF EXISTS (SELECT 1 FROM pm_admissions AS a
               JOIN public.public_collection_target_admissions AS p
                 ON p.workspace_id = a.workspace_id AND p.channel_id = a.channel_id) THEN
        RAISE EXCEPTION 'pm_admission_exists';
    END IF;
END
$$;
INSERT INTO public.public_collection_target_admissions (
    workspace_id, channel_id, slack_team_id, slack_channel_id, mapping_evidence_hash,
    collection_plan_sha256, channel_kind, ordinary_public, collector_member, checked_at, fresh_until)
SELECT workspace_id, channel_id, slack_team_id, slack_channel_id, mapping_evidence_hash,
       collection_plan_sha256, channel_kind, ordinary_public, collector_member, checked_at, fresh_until
FROM pm_admissions;
'''

# Enables the added targets (forward, only when --additions-enabled true).
ENABLE_SQL = r'''-- 追加した対象を有効にする（所有者）。承認行の投入の後に行う。
DO $$
DECLARE
    c pm_cfg%ROWTYPE;
    updated bigint;
BEGIN
    SELECT * INTO c FROM pm_cfg;
    UPDATE public.collection_targets AS t
    SET enabled = true
    FROM pm_admissions AS a
    WHERE t.workspace_id = c.workspace_id AND t.channel_id = a.channel_id
      AND t.approved_scope = 'messages' AND t.enabled = false;
    GET DIAGNOSTICS updated = ROW_COUNT;
    IF updated <> c.expected_added_admissions THEN
        RAISE EXCEPTION 'pm_enable_count';
    END IF;
END
$$;
'''

# Disables the targets that are not in the target plan (backward only).
DISABLE_SQL = r'''-- 巻き戻しで計画から外れる対象を無効にする（所有者）。計画に残る対象は変えない。
DO $$
DECLARE
    c pm_cfg%ROWTYPE;
BEGIN
    SELECT * INTO c FROM pm_cfg;
    UPDATE public.collection_targets AS t
    SET enabled = false
    WHERE t.workspace_id = c.workspace_id AND t.enabled = true
      AND t.channel_id NOT IN (SELECT r.channel_id FROM pm_rebind AS r);
END
$$;
'''

PRECHECK_SQL = gpm.PRECHECK_SQL
POLICY_SQL = gpm.POLICY_SQL
REBIND_SQL = gpm.REBIND_SQL
SCHEDULE_SQL = gpm.SCHEDULE_SQL
FINAL_SQL = gpm.FINAL_SQL

ALLOWED_STATEMENTS = dict(gpm.ALLOWED_STATEMENTS)
ALLOWED_STATEMENTS.update({
    'pm-admissions.sql': {('INSERT', gpm.ADMISSION_TABLE)},
    'pm-enable.sql': {('UPDATE', COLLECTION_TABLE)},
    'pm-disable.sql': {('UPDATE', COLLECTION_TABLE)},
})

SQL_FILES = {
    'pm-prelude.sql': PRELUDE_SQL,
    'pm-precheck.sql': PRECHECK_SQL,
    'pm-policy.sql': POLICY_SQL,
    'pm-rebind.sql': REBIND_SQL,
    'pm-admissions.sql': ADMISSIONS_SQL,
    'pm-enable.sql': ENABLE_SQL,
    'pm-disable.sql': DISABLE_SQL,
    'pm-schedule.sql': SCHEDULE_SQL,
    'pm-final.sql': FINAL_SQL,
}
FORWARD_ORDER = ['pm-prelude.sql', 'pm-precheck.sql', 'pm-policy.sql', 'body.sql', 'verify.sql',
                 'pm-rebind.sql', 'pm-admissions.sql', 'pm-enable.sql', 'pm-schedule.sql', 'pm-final.sql']
BACKWARD_ORDER = ['pm-prelude.sql', 'pm-precheck.sql', 'pm-policy.sql', 'pm-rebind.sql',
                  'pm-disable.sql', 'pm-schedule.sql', 'pm-final.sql']

NAMES = {
    'scope': 'scope-target.json',
    'existing': 'scope-existing.json',
    'metadata': 'metadata-target.json',
    'state': gpm.STATE_CSV,
    'params': 'pm-params.csv',
    'rebind': 'pm-rebind.csv',
    'admissions': 'pm-admissions.csv',
    'receipt': 'addition-migration-receipt.safe.json',
}


def label_names(label):
    return {
        'plan': f'public-collection-plan-{label}.json',
        'windows': f'public-collector-windows-{label}.json',
        'directory': f'team-directory-settings-{label}.json',
        'membership': f'team-membership-settings-{label}.json',
    }


# ---------------------------------------------------------------------------
# Pure helpers (no I/O). Used by tests and by the orchestration below.
# ---------------------------------------------------------------------------

def target_kind(target):
    return PRIVATE if target.get('channel_kind') == PRIVATE else PUBLIC


def parse_additions(doc):
    """{"C...": {"channel_id", "mapping_evidence_hash", "channel_kind": "public"|"private"}}"""
    require(type(doc) is dict and 1 <= len(doc) <= MAX_ADDITIONS, 'additions_map_count')
    result = {}
    for slack_id in sorted(doc):
        entry = doc[slack_id]
        require(type(entry) is dict and set(entry) == {'channel_id', 'mapping_evidence_hash', 'channel_kind'},
                'additions_entry_fields')
        require(entry['channel_kind'] in KINDS, 'additions_kind_invalid')
        require(type(entry['mapping_evidence_hash']) is str and gpm._HEX64.fullmatch(entry['mapping_evidence_hash']),
                'additions_hash_invalid')
        result[slack_id] = {'channel_id': owner.canonical_uuid(entry['channel_id']),
                            'mapping_evidence_hash': entry['mapping_evidence_hash'],
                            'channel_kind': entry['channel_kind']}
    return result


def build_plan(old_plan, additions):
    plan = copy.deepcopy(old_plan)
    plan['targets'] = copy.deepcopy(old_plan['targets'])
    for slack_id, entry in additions.items():
        target = {'workspace_id': old_plan['workspace_id'], 'channel_id': entry['channel_id'],
                  'slack_team_id': old_plan['slack_team_id'], 'slack_channel_id': slack_id,
                  'mapping_evidence_hash': entry['mapping_evidence_hash']}
        if entry['channel_kind'] == PRIVATE:
            target['channel_kind'] = PRIVATE
        plan['targets'].append(target)
    plan['targets'].sort(key=lambda t: t['slack_channel_id'])
    planlib.validate_plan_document(plan)
    return plan


def build_windows(old_windows, new_plan, new_plan_sha, additions, window, enabled, now_micros):
    windows = copy.deepcopy(old_windows)
    windows['plan_sha256'] = new_plan_sha
    windows['targets'] = copy.deepcopy(old_windows['targets'])
    for entry in additions.values():
        windows['targets'].append({
            'channel_id': entry['channel_id'],
            'enabled': enabled,
            'bootstrap_start': window['bootstrap_start'],
            'observation_start': window['observation_start'],
            'backfill': dict(window['backfill']),
        })
    planlib.validate_windows_document(windows, new_plan, new_plan_sha, now_micros)
    return windows


def check_additions(old_plan, old_windows, new_plan, new_windows, additions, window, enabled):
    """Every existing target keeps its binding and window. Only the additions are new."""
    for key in ('version', 'database_identity', 'db_logical_hash', 'workspace_id', 'slack_team_id'):
        require(old_plan[key] == new_plan[key], 'plan_header_changed')
    old_by_id = {t['channel_id']: t for t in old_plan['targets']}
    new_by_id = {t['channel_id']: t for t in new_plan['targets']}
    added_ids = {entry['channel_id'] for entry in additions.values()}
    require(set(old_by_id) <= set(new_by_id), 'plan_target_dropped')
    require(set(new_by_id) - set(old_by_id) == added_ids and len(added_ids) == len(additions),
            'plan_added_set')
    for channel_id, old_target in old_by_id.items():
        require(new_by_id[channel_id] == old_target, 'plan_existing_binding_changed')
    for slack_id, entry in additions.items():
        target = new_by_id[entry['channel_id']]
        require(target['slack_channel_id'] == slack_id and target_kind(target) == entry['channel_kind'],
                'plan_added_kind_mismatch')
    for key in gpm.WINDOW_COMMON_KEYS:
        require(old_windows[key] == new_windows[key], 'windows_common_changed')
    require(new_windows['plan_sha256'] != old_windows['plan_sha256'], 'windows_plan_sha_unchanged')
    old_w = gpm.window_index(old_windows)
    new_w = gpm.window_index(new_windows)
    require(set(old_w) == set(old_by_id) and set(new_w) == set(new_by_id), 'windows_coverage')
    for channel_id, old_window in old_w.items():
        for key in ('enabled', 'bootstrap_start', 'observation_start', 'backfill'):
            require(old_window[key] == new_w[channel_id][key], 'windows_existing_changed')
    for entry in additions.values():
        added = new_w[entry['channel_id']]
        require(added['enabled'] is enabled and added['bootstrap_start'] == window['bootstrap_start']
                and added['observation_start'] == window['observation_start']
                and added['backfill'] == window['backfill'], 'windows_added_mismatch')
    return {'existing': len(old_by_id), 'added': len(added_ids),
            'added_public': sum(1 for e in additions.values() if e['channel_kind'] == PUBLIC),
            'added_private': sum(1 for e in additions.values() if e['channel_kind'] == PRIVATE)}


def build_metadata(old_plan, old_meta_bytes, additions, add_meta_bytes, team, scope_sha):
    """Metadata for the whole scope: the existing targets (kinds must match the plan) plus additions."""
    old_doc = owner.parse_json(old_meta_bytes)
    add_doc = owner.parse_json(add_meta_bytes)
    for doc in (old_doc, add_doc):
        require(type(doc) is dict and type(doc.get('channels')) is list, 'metadata_shape')
    old_entries = {e['id']: e for e in old_doc['channels']}
    old_kinds = {t['slack_channel_id']: target_kind(t) for t in old_plan['targets']}
    require(set(old_entries) == set(old_kinds), 'metadata_existing_scope')
    for slack_id, kind in old_kinds.items():
        require(old_entries[slack_id]['kind'] == kind, 'metadata_existing_kind')
    add_entries = {e['id']: e for e in add_doc['channels']}
    require(set(add_entries) == set(additions) and len(add_entries) == len(add_doc['channels']),
            'metadata_additions_scope')
    for slack_id, entry in additions.items():
        meta = add_entries[slack_id]
        require(meta['kind'] == entry['channel_kind'], 'metadata_additions_kind')
        require(meta['archived'] is False and meta['shared'] is False and meta['bot_member'] is True,
                'metadata_additions_state')
    channels = [old_entries[i] for i in old_entries] + [add_entries[i] for i in add_entries]
    channels.sort(key=lambda e: e['id'])
    return owner.encode_document({'version': 1, 'scope_sha256': scope_sha, 'team_id': team,
                                  'channels': channels})


def admission_rows(additions, workspace_id, team, plan_sha, checked_text, fresh_text):
    rows = []
    for slack_id in sorted(additions):
        entry = additions[slack_id]
        rows.append([workspace_id, entry['channel_id'], team, slack_id, entry['mapping_evidence_hash'],
                     plan_sha, entry['channel_kind'], 'true', 'true', checked_text, fresh_text])
    return rows


def extend_settings(raw, key, plan, additions, old_ids, label):
    """Appends the added targets to a directory or membership settings document (pure)."""
    doc = owner.parse_json(raw)
    require(type(doc) is dict and type(doc.get(key)) is list, label + '_shape')
    if label == 'directory':
        require(doc.get('version') == 2 and type(doc.get('scope')) is dict, 'directory_version')
        require(doc['scope'].get('workspace_id') == plan['workspace_id']
                and doc['scope'].get('team_id') == plan['slack_team_id'], 'directory_scope_mismatch')
    existing = {entry['channel_id'] for entry in doc[key]}
    require(existing == old_ids, label + '_targets_not_plan')
    for slack_id, entry in additions.items():
        doc[key].append({'workspace_id': plan['workspace_id'], 'team_id': plan['slack_team_id'],
                         'channel_id': entry['channel_id'], 'channel_slack_id': slack_id})
    require(len(doc[key]) <= MAX_DIRECTORY_TARGETS, label + '_target_count')
    return (json.dumps(doc, ensure_ascii=False, indent=2) + '\n').encode('utf-8')


def window_from_args(args):
    window = {
        'bootstrap_start': args.additions_bootstrap_start,
        'observation_start': args.additions_observation_start,
        'backfill': {'oldest': args.additions_backfill_oldest, 'latest': args.additions_backfill_latest},
    }
    for value in (args.additions_bootstrap_start, args.additions_observation_start,
                  args.additions_backfill_oldest, args.additions_backfill_latest):
        gpm.parse_ts_micros(value)
    require(gpm.parse_ts_micros(args.additions_backfill_oldest) < gpm.parse_ts_micros(args.additions_backfill_latest),
            'window_backfill_order')
    return window


SLACK_CHANNEL = re.compile(r'C[A-Z0-9]{8,}')


def allocate_entries(doc, existing_plan):
    """Input: {"channels": [{"slack_channel_id", "channel_kind", "mapping_evidence_hash"}]}. The
    mapping hashes come from the owner. Returns the additions map with a fresh random (v4)
    channel UUID for each channel. A UUID that collides with the plan is never used."""
    import uuid
    require(type(doc) is dict and set(doc) == {'channels'} and type(doc['channels']) is list
            and 1 <= len(doc['channels']) <= MAX_ADDITIONS, 'allocate_input_fields')
    existing_slack = {t['slack_channel_id'] for t in existing_plan['targets']}
    existing_uuid = {t['channel_id'] for t in existing_plan['targets']}
    seen_slack, seen_hash, result = set(), set(), {}
    for entry in doc['channels']:
        require(type(entry) is dict and set(entry) == {'slack_channel_id', 'channel_kind', 'mapping_evidence_hash'},
                'allocate_entry_fields')
        slack_id = entry['slack_channel_id']
        require(type(slack_id) is str and SLACK_CHANNEL.fullmatch(slack_id) is not None, 'allocate_slack_id')
        require(slack_id not in existing_slack and slack_id not in seen_slack, 'allocate_duplicate_or_existing')
        require(entry['channel_kind'] in KINDS, 'allocate_kind_invalid')
        digest = entry['mapping_evidence_hash']
        require(type(digest) is str and gpm._HEX64.fullmatch(digest) is not None
                and digest not in seen_hash, 'allocate_hash_invalid')
        seen_slack.add(slack_id)
        seen_hash.add(digest)
        channel_id = str(uuid.uuid4())
        while channel_id in existing_uuid or channel_id in {v['channel_id'] for v in result.values()}:
            channel_id = str(uuid.uuid4())
        result[slack_id] = {'channel_id': channel_id, 'mapping_evidence_hash': digest,
                            'channel_kind': entry['channel_kind']}
    return result


def cmd_allocate(args):
    out_dir = _fresh_dir(args.out_dir)
    existing_plan = owner.parse_json(gpm.read_bytes(args.existing_plan, args.existing_plan_sha256))
    planlib.validate_plan_document(existing_plan)
    entries = allocate_entries(owner.parse_json(gpm.read_bytes(args.input, args.input_sha256)), existing_plan)
    owner.write_outputs(str(out_dir), {
        'additions-map.json': owner.encode_document(entries),
        NAMES['receipt']: receipt_bytes('allocate', {
            'channels': len(entries),
            'public': sum(1 for e in entries.values() if e['channel_kind'] == PUBLIC),
            'private': sum(1 for e in entries.values() if e['channel_kind'] == PRIVATE)},
            {'new_uuids_checked_against_plan': True, 'map_sha256': sha256_hex(owner.encode_document(entries))}),
    })
    print(json.dumps({'allocated': len(entries)}, sort_keys=True))
    return 0


# ---------------------------------------------------------------------------
# Orchestration
# ---------------------------------------------------------------------------

def _fresh_dir(path_text):
    owner.check_output_directory(path_text)
    return Path(path_text)


def compute_forward(args):
    """Everything forward needs, without writing. Returns a dict of values and bytes."""
    old_plan_bytes = gpm.read_bytes(args.old_plan, args.old_plan_sha256)
    old_windows_bytes = gpm.read_bytes(args.old_windows, args.old_windows_sha256)
    old_plan = owner.parse_json(old_plan_bytes)
    old_windows = owner.parse_json(old_windows_bytes)
    planlib.validate_plan_document(old_plan)
    export = gpm.load_export(args.old_schedule_export, args.old_schedule_export_sha256)
    require(export['source_team_id'] == old_plan['slack_team_id'], 'export_team_mismatch')
    old_identity = gpm.schedule_identity(old_plan, old_windows)
    require(old_identity == export['schedule_sha256'], 'replica_identity_mismatch_with_export')
    old_ids = {t['channel_id'] for t in old_plan['targets']}

    additions = parse_additions(owner.parse_json(gpm.read_bytes(args.additions_map, args.additions_map_sha256)))
    old_slack = {t['slack_channel_id'] for t in old_plan['targets']}
    require(not set(additions) & old_slack, 'additions_overlap_existing')
    window = window_from_args(args)
    enabled = args.additions_enabled == 'true'
    now = owner.parse_utc(args.now, 'now_invalid')
    now_micros = gpm.parse_ts_micros(args.now_ts)

    new_plan = build_plan(old_plan, additions)
    new_plan_bytes = planlib.encode_document(new_plan)
    new_plan_sha = sha256_hex(new_plan_bytes)
    new_windows = build_windows(old_windows, new_plan, new_plan_sha, additions, window, enabled, now_micros)
    new_windows_bytes = planlib.encode_document(new_windows)
    counts = check_additions(old_plan, old_windows, new_plan, new_windows, additions, window, enabled)
    new_identity = gpm.schedule_identity(new_plan, new_windows)
    new_state = gpm.carry_state(export['state_json'], old_plan, new_plan, new_identity, old_identity)

    team = old_plan['slack_team_id']
    all_slack = sorted(old_slack | set(additions))
    scope_bytes = owner.encode_document({'slack_channel_ids': all_slack})
    existing_bytes = owner.encode_document({'slack_channel_ids': sorted(old_slack)})
    scope_sha = sha256_hex(scope_bytes)
    meta_bytes = build_metadata(old_plan, gpm.read_bytes(args.old_metadata, args.old_metadata_sha256),
                                additions, gpm.read_bytes(args.additions_metadata, args.additions_metadata_sha256),
                                team, scope_sha)
    return {
        'old_plan_bytes': old_plan_bytes, 'old_plan': old_plan, 'old_windows': old_windows,
        'old_identity': old_identity, 'export': export, 'old_ids': old_ids, 'additions': additions,
        'window': window, 'enabled': enabled, 'now': now,
        'new_plan': new_plan, 'new_plan_bytes': new_plan_bytes, 'new_plan_sha': new_plan_sha,
        'new_windows': new_windows, 'new_windows_bytes': new_windows_bytes,
        'new_identity': new_identity, 'new_state': new_state, 'counts': counts,
        'team': team, 'scope_bytes': scope_bytes, 'existing_bytes': existing_bytes, 'scope_sha': scope_sha,
        'meta_bytes': meta_bytes, 'all_slack': all_slack,
    }


def cmd_preview(args):
    values = compute_forward(args)
    print(json.dumps({
        'counts': values['counts'],
        'old_targets': len(values['old_plan']['targets']),
        'new_targets': len(values['new_plan']['targets']),
        'new_plan_sha256_prefix': values['new_plan_sha'][:12],
        'new_identity_prefix': values['new_identity'][:12],
        'old_identity_matches_export': True,
        'enabled_after_forward': len(values['old_plan']['targets']) + (len(values['additions']) if values['enabled'] else 0),
    }, sort_keys=True))
    return 0


def cmd_forward(args):
    out_dir = _fresh_dir(args.out_dir)
    values = compute_forward(args)
    names = label_names(args.label)
    checked_at = owner.parse_utc(args.checked_at, 'checked_at_invalid')
    require(checked_at <= values['now'], 'checked_at_future')
    new_plan_sha = values['new_plan_sha']
    fresh_until = gpm.parse_private_admission_facts(
        gpm.read_bytes(args.admission_facts, args.admission_facts_sha256),
        new_plan_sha, checked_at, values['now'], sorted(values['additions']))
    workspace_id = values['old_plan']['workspace_id']
    team = values['team']
    directory_bytes = extend_settings(gpm.read_bytes(args.directory_settings, args.directory_settings_sha256),
                                      'targets', values['new_plan'], values['additions'], values['old_ids'],
                                      'directory')
    membership_bytes = extend_settings(gpm.read_bytes(args.membership_settings, args.membership_settings_sha256),
                                       'directory_scopes', values['new_plan'], values['additions'],
                                       values['old_ids'], 'membership')
    owner.write_outputs(str(out_dir), {
        names['plan']: values['new_plan_bytes'],
        names['windows']: values['new_windows_bytes'],
        NAMES['scope']: values['scope_bytes'],
        NAMES['existing']: values['existing_bytes'],
        NAMES['metadata']: values['meta_bytes'],
    })
    scope_sha = values['scope_sha']
    meta_sha = sha256_hex(values['meta_bytes'])
    existing_sha = sha256_hex(values['existing_bytes'])
    sub = gpm.run_owner_channel(out_dir, NAMES['scope'], scope_sha, NAMES['metadata'], meta_sha,
                                names['plan'], new_plan_sha, NAMES['existing'], existing_sha, args.checked_at)
    copied = {name: (sub / name).read_bytes() for name in gpm.OWNER_FILES}

    rebind_rows = [[t['workspace_id'], t['channel_id'], t['slack_team_id'], t['slack_channel_id'],
                    t['mapping_evidence_hash'], target_kind(t)] for t in values['old_plan']['targets']]
    add_rows = admission_rows(values['additions'], workspace_id, team, new_plan_sha, args.checked_at,
                              owner.format_utc(fresh_until))
    old_private = sum(1 for t in values['old_plan']['targets'] if target_kind(t) == PRIVATE)
    new_private = sum(1 for t in values['new_plan']['targets'] if target_kind(t) == PRIVATE)
    old_count = len(values['old_plan']['targets'])
    new_count = len(values['new_plan']['targets'])
    pairs = [
        ('workspace_id', workspace_id),
        ('slack_team_id', team),
        ('old_identity', values['old_identity']),
        ('old_state_md5', values['export']['state_md5']),
        ('new_identity', values['new_identity']),
        ('from_sha', sha256_hex(values['old_plan_bytes'])),
        ('to_sha', new_plan_sha),
        ('expected_from_rows', str(old_count)),
        ('expected_rebind', str(old_count)),
        ('expected_from_left', '0'),
        ('expected_to_rows', str(new_count)),
        ('expected_private_before', str(old_private)),
        ('expected_private_after', str(new_private)),
        ('expected_added_admissions', str(len(values['additions']))),
        ('expected_targets_total', str(new_count)),
        ('expected_enabled_targets', str(old_count + (len(values['additions']) if values['enabled'] else 0))),
        ('policy_mode', args.policy_mode),
    ]
    files = {
        NAMES['params']: gpm.params_csv(pairs),
        NAMES['rebind']: gpm.csv_bytes(gpm.REBIND_HEADER, rebind_rows),
        NAMES['state']: gpm.state_csv(values['new_state']),
        NAMES['admissions']: gpm.csv_bytes(gpm.ADMISSION_HEADER, add_rows),
    }
    files.update(copied)
    order = list(FORWARD_ORDER)
    if not values['enabled']:
        order.remove('pm-enable.sql')
    texts = assemble(order, forward=True)
    files.update({name: text.encode('utf-8') for name, text in texts.items()})
    files[NAMES['receipt']] = receipt_bytes('forward', {
        'existing_targets': old_count, 'added_targets': len(values['additions']),
        'added_public': values['counts']['added_public'], 'added_private': values['counts']['added_private'],
        'new_targets': new_count, 'rebind_rows': len(rebind_rows), 'admission_rows': len(add_rows),
        'enabled_after_forward': old_count + (len(values['additions']) if values['enabled'] else 0),
        'directory_targets': len(values['old_plan']['targets']) + len(values['additions']),
    }, {
        'old_identity_replica_matches_export': True, 'new_identity_sha256': values['new_identity'],
        'plan_sha256': new_plan_sha, 'windows_sha256': sha256_hex(values['new_windows_bytes']),
        'directory_settings_sha256': sha256_hex(directory_bytes),
        'membership_settings_sha256': sha256_hex(membership_bytes),
        'static_checks_passed': True, 'additions_enabled': values['enabled'], 'policy_mode': args.policy_mode,
    })
    files[names['directory']] = directory_bytes
    files[names['membership']] = membership_bytes
    files.update({name: text.encode('utf-8') for name, text in runner_for(order, forward=True).items()})
    owner.write_outputs(str(out_dir), files)
    print(json.dumps({'counts': {'existing': old_count, 'added': len(values['additions']),
                                 'added_public': values['counts']['added_public'],
                                 'added_private': values['counts']['added_private']},
                      'validation': {'replica_matches_export': True, 'state_carried': True,
                                     'static_checks': True}}, sort_keys=True))
    return 0


def cmd_backward(args):
    out_dir = _fresh_dir(args.out_dir)
    current_plan_bytes = gpm.read_bytes(args.current_plan, args.current_plan_sha256)
    current_plan = owner.parse_json(current_plan_bytes)
    current_windows = owner.parse_json(gpm.read_bytes(args.current_windows, args.current_windows_sha256))
    target_plan_bytes = gpm.read_bytes(args.target_plan, args.target_plan_sha256)
    target_plan = owner.parse_json(target_plan_bytes)
    target_windows = owner.parse_json(gpm.read_bytes(args.target_windows, args.target_windows_sha256))
    planlib.validate_plan_document(current_plan)
    planlib.validate_plan_document(target_plan)
    now_micros = gpm.parse_ts_micros(args.now_ts)
    planlib.validate_windows_document(target_windows, target_plan, args.target_plan_sha256, now_micros)
    export = gpm.load_export(args.current_schedule_export, args.current_schedule_export_sha256)
    require(export['source_team_id'] == current_plan['slack_team_id'], 'export_team_mismatch')
    current_identity = gpm.schedule_identity(current_plan, current_windows)
    require(current_identity == export['schedule_sha256'], 'replica_identity_mismatch_with_export')
    target_ids = {t['channel_id'] for t in target_plan['targets']}
    current_ids = {t['channel_id'] for t in current_plan['targets']}
    require(target_ids <= current_ids, 'backward_target_not_subset')
    require(target_windows['plan_sha256'] == args.target_plan_sha256, 'target_windows_sha')
    target_identity = gpm.schedule_identity(target_plan, target_windows)
    new_state = gpm.carry_state(export['state_json'], current_plan, target_plan, target_identity, current_identity)
    left = len(current_plan['targets']) - len(target_plan['targets'])
    current_private = sum(1 for t in current_plan['targets'] if target_kind(t) == PRIVATE)
    pairs = [
        ('workspace_id', current_plan['workspace_id']),
        ('slack_team_id', current_plan['slack_team_id']),
        ('old_identity', current_identity),
        ('old_state_md5', export['state_md5']),
        ('new_identity', target_identity),
        ('from_sha', args.current_plan_sha256),
        ('to_sha', args.target_plan_sha256),
        ('expected_from_rows', str(len(current_plan['targets']))),
        ('expected_rebind', str(len(target_plan['targets']))),
        ('expected_from_left', str(left)),
        ('expected_to_rows', str(len(target_plan['targets']))),
        ('expected_private_before', str(current_private)),
        # Channel rows are never deleted by a rollback, so the private channel count stays as it is.
        ('expected_private_after', str(current_private)),
        ('expected_added_admissions', '0'),
        ('expected_targets_total', str(len(current_plan['targets']))),
        ('expected_enabled_targets', str(len(target_plan['targets']))),
        ('policy_mode', 'keep'),
    ]
    rows = [[t['workspace_id'], t['channel_id'], t['slack_team_id'], t['slack_channel_id'],
             t['mapping_evidence_hash'], target_kind(t)] for t in target_plan['targets']]
    files = {
        NAMES['params']: gpm.params_csv(pairs),
        NAMES['rebind']: gpm.csv_bytes(gpm.REBIND_HEADER, rows),
        NAMES['state']: gpm.state_csv(new_state),
        NAMES['admissions']: gpm.csv_bytes(gpm.ADMISSION_HEADER, []),
    }
    order = list(BACKWARD_ORDER)
    files.update({name: text.encode('utf-8') for name, text in assemble(order, forward=False).items()})
    files.update({name: text.encode('utf-8') for name, text in runner_for(order, forward=False).items()})
    files[NAMES['receipt']] = receipt_bytes('backward', {
        'common_targets': len(target_plan['targets']), 'removed_targets': left,
        'lane_records_carried': 2 * len(target_plan['targets'])},
        {'current_identity_replica_matches_export': True, 'target_identity_sha256': target_identity,
         'static_checks_passed': True, 'policy_mode': 'keep'})
    owner.write_outputs(str(out_dir), files)
    print(json.dumps({'counts': {'common_targets': len(target_plan['targets']), 'removed_targets': left}},
                     sort_keys=True))
    return 0


def assemble(order, forward):
    """SQL file texts, each checked by the static check before it is returned."""
    texts = {}
    for name in order:
        if name in SQL_FILES:
            texts[name] = SQL_FILES[name]
    for name, text in texts.items():
        require(not gpm.static_check(text, ALLOWED_STATEMENTS[name]), 'static_check_' + name[:-4].replace('-', '_'))
    return texts


def runner_for(order, forward):
    prefix = 'cutover' if forward else 'rollback'
    result = {}
    for kind, finish, note in (
            ('dry', 'ROLLBACK;', 'ドライラン。最後の ROLLBACK で全体を破棄する。'),
            ('apply', 'COMMIT;', '注意: 承認・バックアップ後のみ実行する。先に dry が成功していること。')):
        text = gpm.runner_text(order, finish, note)
        require(not gpm.static_check(text, gpm.ALLOWED_STATEMENTS['runner.sql']), 'static_check_runner')
        result[f'{prefix}-{kind}.sql'] = text
    return result


def receipt_bytes(mode, counts, facts):
    doc = {'tool': TOOL_REVISION, 'mode': mode, 'counts': counts, 'facts': facts,
           'generated_at_utc': datetime.datetime.now(datetime.timezone.utc).strftime('%Y-%m-%dT%H:%M:%SZ')}
    return (json.dumps(doc, sort_keys=True, indent=2, ensure_ascii=True) + '\n').encode('ascii')


def _label(text):
    require(type(text) is str and LABEL.fullmatch(text) is not None, 'label_invalid')
    return text


def build_parser():
    parser = argparse.ArgumentParser(description=__doc__.split('\n\n')[0])
    sub = parser.add_subparsers(dest='mode', required=True)

    def inputs(p):
        p.add_argument('--old-plan', required=True)
        p.add_argument('--old-plan-sha256', required=True)
        p.add_argument('--old-windows', required=True)
        p.add_argument('--old-windows-sha256', required=True)
        p.add_argument('--old-schedule-export', required=True)
        p.add_argument('--old-schedule-export-sha256', required=True)
        p.add_argument('--old-metadata', required=True)
        p.add_argument('--old-metadata-sha256', required=True)
        p.add_argument('--additions-map', required=True)
        p.add_argument('--additions-map-sha256', required=True)
        p.add_argument('--additions-metadata', required=True)
        p.add_argument('--additions-metadata-sha256', required=True)
        p.add_argument('--additions-bootstrap-start', required=True)
        p.add_argument('--additions-observation-start', required=True)
        p.add_argument('--additions-backfill-oldest', required=True)
        p.add_argument('--additions-backfill-latest', required=True)
        p.add_argument('--additions-enabled', required=True, choices=['true', 'false'])
        p.add_argument('--now', required=True, help='RFC3339 UTC generation time')
        p.add_argument('--now-ts', required=True, help='Slack timestamp of the generation time')

    al = sub.add_parser('allocate', help='new random channel UUIDs for additions (owner hashes in input)')
    al.add_argument('--existing-plan', required=True)
    al.add_argument('--existing-plan-sha256', required=True)
    al.add_argument('--input', required=True)
    al.add_argument('--input-sha256', required=True)
    al.add_argument('--out-dir', required=True)
    al.set_defaults(func=cmd_allocate)

    pv = sub.add_parser('preview')
    inputs(pv)
    pv.set_defaults(func=cmd_preview)

    fwd = sub.add_parser('forward')
    inputs(fwd)
    fwd.add_argument('--out-dir', required=True)
    fwd.add_argument('--label', required=True)
    fwd.add_argument('--checked-at', required=True, help='RFC3339 UTC')
    fwd.add_argument('--admission-facts', required=True)
    fwd.add_argument('--admission-facts-sha256', required=True)
    fwd.add_argument('--directory-settings', required=True)
    fwd.add_argument('--directory-settings-sha256', required=True)
    fwd.add_argument('--membership-settings', required=True)
    fwd.add_argument('--membership-settings-sha256', required=True)
    fwd.add_argument('--policy-mode', required=True, choices=['keep', 'enable'])
    fwd.set_defaults(func=cmd_forward)

    bwd = sub.add_parser('backward')
    bwd.add_argument('--out-dir', required=True)
    bwd.add_argument('--current-plan', required=True)
    bwd.add_argument('--current-plan-sha256', required=True)
    bwd.add_argument('--current-windows', required=True)
    bwd.add_argument('--current-windows-sha256', required=True)
    bwd.add_argument('--current-schedule-export', required=True)
    bwd.add_argument('--current-schedule-export-sha256', required=True)
    bwd.add_argument('--target-plan', required=True)
    bwd.add_argument('--target-plan-sha256', required=True)
    bwd.add_argument('--target-windows', required=True)
    bwd.add_argument('--target-windows-sha256', required=True)
    bwd.add_argument('--now-ts', required=True)
    bwd.set_defaults(func=cmd_backward)
    return parser


def main(argv=None):
    args = build_parser().parse_args(argv)
    if hasattr(args, 'label'):
        args.label = _label(args.label)
    try:
        return args.func(args)
    except gpm.Rejected as exc:
        print(json.dumps({'rejected': str(exc)}))
        return 2


if __name__ == '__main__':
    sys.exit(main())
