#!/usr/bin/env python3
"""Offline generator for the frozen-plan migration (admissions rebind + schedule replace).

Standard library only. No Slack, database, SSH, WSL, Cargo or network access. It writes
files and never runs them. Execution is a later step after user approval and a backup.

Why: adding channels to the frozen plan changes (1) collection_plan_sha256 of every
existing admission row (the row binding is immutable under the admission guard trigger) and
(2) the schedule identity (a function of every binding and window), so the schedule row
must be replaced. Both happen in ONE owner transaction. The admission guard is disabled only
inside that transaction (one trigger, one table, verified enabled again before COMMIT).

Modes:
  forward   old frozen plan (140) -> new frozen plan (140 + private channels). Writes the
            cutover dry/apply files. Private channels are staged: their collection targets
            are inserted disabled, and their windows are written enabled=false by default.
  backward  current frozen plan -> an older frozen plan. Writes rollback dry/apply files.
            Rebinds the common admission rows back and carries the schedule back. Never
            deletes an admission row (the guard forbids it); surplus private rows stay inert.
  identity  prints the schedule identity (SHA-256 hex) of one plan + windows pair.

Lane state is always carried (blocked, complete, failures, pending cutoffs, sequence). A
fresh schedule would silently clear blocked lanes, which is the same as --retry-blocked
and needs its own approval, so this tool has no fresh mode.

Outputs (fresh files only, mode 0600, in an owner-0700 absolute directory outside this
repository): see the file list in docs/ops/plan-migration-runbook.md. Stdout and the receipt
contain counts, SHA-256 values and booleans only, never identifiers or names.
"""
import argparse
import copy
import csv
import hashlib
import importlib.util
import io
import json
import os
from pathlib import Path
import re
import sys
import uuid

REPO_ROOT = Path(__file__).resolve().parents[1]
TOOL_REVISION = 'generate-plan-migration-v1'
SCHEDULE_DOMAIN = 'public-collector-schedule-v1'
MAX_SCHEDULE_TARGETS = 512
PRIVATE_KIND = 'private'
ADMISSION_MAX_VALIDITY_MICROS = 7 * 24 * 3600 * 1_000_000
ADMISSION_TABLE = 'public_collection_target_admissions'
SCHEDULE_TABLE = 'public_collector_schedule'
POLICY_TABLE = 'private_channel_policies'
LANE_DEFAULT = {
    'next_due': 0, 'cutoff': None, 'continuation': False, 'failures': 0,
    'blocked': False, 'cursor_recovery_held': False, 'complete': False, 'last_sequence': 0,
}
WINDOW_COMMON_KEYS = (
    'version', 'workspace_slug', 'interval_seconds', 'schedule_epoch', 'minimum_turn_gap_seconds',
    'continuation_gap_seconds', 'overlap_seconds', 'round_interval_seconds', 'max_turns_per_round',
    'page_requests_per_turn', 'turn_timeout_seconds', 'method_minimum_intervals_ms',
)
SCOPE_NAME = 'scope-target.json'
EXISTING_NAME = 'scope-existing.json'
METADATA_NAME = 'metadata-target.json'
PLAN_NAME = 'public-collection-plan-v2.json'
WINDOWS_NAME = 'public-collector-windows-v8.json'
STATE_CSV = 'pm-schedule-state.csv'
RECEIPT_NAME = 'plan-migration-receipt.safe.json'
OWNER_SUBDIR = 'owner-channel'
OWNER_SCRIPT = REPO_ROOT / 'scripts' / 'generate_owner_channel_sql.py'
PLAN_SCRIPT = REPO_ROOT / 'scripts' / 'generate_public_collection_plan.py'
OWNER_FILES = ('stage_workspace.csv', 'stage_channels.csv', 'stage_existing.csv',
               'stage_targets.csv', 'body.sql', 'verify.sql')

_HEX64 = re.compile(r'[0-9a-f]{64}')
_MD5 = re.compile(r'[0-9a-f]{32}')


def _load(name, path):
    spec = importlib.util.spec_from_file_location(name, path)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


owner = _load('generate_owner_channel_sql', OWNER_SCRIPT)
planlib = _load('generate_public_collection_plan', PLAN_SCRIPT)


class Rejected(Exception):
    """Carries a short, identifier-free rejection code."""


def require(condition, code):
    if not condition:
        raise Rejected(code)


def sha256_hex(data):
    return hashlib.sha256(data).hexdigest()


class Pairs(list):
    """A JSON object whose key order is fixed by the writer (serde struct field order)."""


def compact(value):
    """Mirror of serde_json::to_vec for the value shapes used by the schedule identity."""
    if isinstance(value, Pairs):
        return '{' + ','.join(json.dumps(k, ensure_ascii=False) + ':' + compact(v) for k, v in value) + '}'
    if isinstance(value, list):
        return '[' + ','.join(compact(v) for v in value) + ']'
    if value is None:
        return 'null'
    if value is True:
        return 'true'
    if value is False:
        return 'false'
    if isinstance(value, int):
        return str(value)
    if isinstance(value, str):
        return json.dumps(value, ensure_ascii=False)
    raise Rejected('canonical_value_type')


def parse_ts_micros(value):
    return planlib.parse_ts(value)


def binding_pairs(target):
    pairs = Pairs([
        ('workspace_id', target['workspace_id']),
        ('channel_id', target['channel_id']),
        ('slack_team_id', target['slack_team_id']),
        ('slack_channel_id', target['slack_channel_id']),
        ('mapping_evidence_hash', target['mapping_evidence_hash']),
    ])
    if target.get('channel_kind') == PRIVATE_KIND:
        pairs.append(('channel_kind', PRIVATE_KIND))
    return pairs


def sorted_plan_targets(plan_doc):
    """Schedule order: (slack_channel_id, channel_id), as FairScheduler::new sorts."""
    return sorted(plan_doc['targets'], key=lambda t: (t['slack_channel_id'], uuid.UUID(t['channel_id']).int))


def window_index(windows_doc):
    result = {}
    for window in windows_doc['targets']:
        require(window['channel_id'] not in result, 'windows_duplicate_channel')
        result[window['channel_id']] = window
    return result


def schedule_identity_bytes(plan_doc, windows_doc):
    """Replica of FairScheduler::new's canonical identity input (crates/apps public_collector_runtime.rs)."""
    windows = window_index(windows_doc)
    bound = []
    for target in sorted_plan_targets(plan_doc):
        window = windows[target['channel_id']]
        backfill = None
        if window['backfill'] is not None:
            backfill = Pairs([('oldest', window['backfill']['oldest']), ('latest', window['backfill']['latest'])])
        bound.append([binding_pairs(target), window['bootstrap_start'], window['observation_start'], backfill])
    canonical = [
        SCHEDULE_DOMAIN,
        plan_doc['database_identity'],
        plan_doc['db_logical_hash'],
        bound,
        parse_ts_micros(windows_doc['schedule_epoch']),
        windows_doc['interval_seconds'],
        windows_doc['overlap_seconds'],
        windows_doc['minimum_turn_gap_seconds'],
        windows_doc['continuation_gap_seconds'],
        windows_doc['turn_timeout_seconds'],
        windows_doc['method_minimum_intervals_ms'],
    ]
    return compact(canonical).encode('utf-8')


def schedule_identity(plan_doc, windows_doc):
    return sha256_hex(schedule_identity_bytes(plan_doc, windows_doc))


def _lane_ok(lane, last_sequence_limit):
    require(type(lane) is dict, 'state_lane_invalid')
    require(type(lane['next_due']) is int and lane['next_due'] >= 0, 'state_lane_invalid')
    require(lane['cutoff'] is None or (type(lane['cutoff']) is int and lane['cutoff'] >= 0), 'state_lane_invalid')
    require(type(lane['last_sequence']) is int and 0 <= lane['last_sequence'] <= last_sequence_limit,
            'state_lane_invalid')
    require(not (lane['complete'] and lane['continuation']), 'state_lane_invalid')
    if lane['cursor_recovery_held']:
        require(lane['blocked'] and lane['continuation'] and not lane['complete'], 'state_lane_invalid')


def validate_state(state, ids, identity):
    """Replica of ScheduleState::validate (deny_unknown_fields, the same ordering rule)."""
    require(type(state) is dict and set(state) == {'version', 'identity', 'next_turn', 'last_clock',
                                                   'sequence', 'targets'}, 'state_fields')
    require(state['version'] == 1 and state['identity'] == identity, 'state_identity_mismatch')
    require(type(state['next_turn']) is int and state['next_turn'] >= 0, 'state_next_turn')
    require(type(state['last_clock']) is int and state['last_clock'] >= 0, 'state_last_clock')
    require(type(state['sequence']) is int and 0 <= state['sequence'] < 2 ** 64, 'state_sequence')
    require(1 <= len(ids) <= MAX_SCHEDULE_TARGETS, 'state_target_count')
    require(type(state['targets']) is list and len(state['targets']) == len(ids), 'state_target_count')
    for record, channel_id in zip(state['targets'], ids):
        require(type(record) is dict and set(record) == {'channel_id', 'observation', 'backfill'},
                'state_target_fields')
        require(record['channel_id'] == channel_id, 'state_target_order')
        for lane in (record['observation'], record['backfill']):
            require(set(lane) == set(LANE_DEFAULT), 'state_lane_fields')
            _lane_ok(lane, state['sequence'])
        require(not record['observation']['complete'], 'state_observation_complete')
        require(record['observation']['continuation'] == (record['observation']['cutoff'] is not None),
                'state_observation_cutoff')
        require(record['backfill']['cutoff'] is None, 'state_backfill_cutoff')


def carry_state(old_state, old_plan, new_plan, new_identity, old_identity):
    """Carry every lane record of a target into the new schedule order. Targets that are new get
    default lanes (next_due 0). The restart rule in the runtime moves overdue idle lanes to the
    canonical phase, so a 0 here never runs early. Dropped targets lose their lanes (backward)."""
    old_ids = [t['channel_id'] for t in sorted_plan_targets(old_plan)]
    validate_state(old_state, old_ids, old_identity)
    records = {record['channel_id']: record for record in old_state['targets']}
    targets = []
    for target in sorted_plan_targets(new_plan):
        channel_id = target['channel_id']
        if channel_id in records:
            record = copy.deepcopy(records[channel_id])
        else:
            record = {'channel_id': channel_id, 'observation': dict(LANE_DEFAULT), 'backfill': dict(LANE_DEFAULT)}
        targets.append(record)
    state = {
        'version': 1,
        'identity': new_identity,
        'next_turn': old_state['next_turn'],
        'last_clock': old_state['last_clock'],
        'sequence': old_state['sequence'],
        'targets': targets,
    }
    validate_state(state, [t['channel_id'] for t in sorted_plan_targets(new_plan)], new_identity)
    return state


def check_preservation(old_plan, old_windows, new_plan, new_windows, new_private, private_window):
    """Every existing target keeps its binding and its window. Only the staged private targets are new."""
    for key in ('version', 'database_identity', 'db_logical_hash', 'workspace_id', 'slack_team_id'):
        require(old_plan[key] == new_plan[key], 'plan_header_changed')
    old_by_id = {t['channel_id']: t for t in old_plan['targets']}
    new_by_id = {t['channel_id']: t for t in new_plan['targets']}
    require(set(old_by_id) <= set(new_by_id), 'plan_target_dropped')
    added = set(new_by_id) - set(old_by_id)
    require(added == set(new_private) and len(added) == len(new_private), 'plan_added_set')
    for channel_id, old_target in old_by_id.items():
        require(new_by_id[channel_id] == old_target, 'plan_existing_binding_changed')
    for channel_id in added:
        require(new_by_id[channel_id].get('channel_kind') == PRIVATE_KIND, 'plan_added_not_private')
    for key in WINDOW_COMMON_KEYS:
        require(old_windows[key] == new_windows[key], 'windows_common_changed')
    require(new_windows['plan_sha256'] != old_windows['plan_sha256'], 'windows_plan_sha_unchanged')
    old_w = window_index(old_windows)
    new_w = window_index(new_windows)
    require(set(old_w) == set(old_by_id) and set(new_w) == set(new_by_id), 'windows_coverage')
    for channel_id, window in old_w.items():
        other = new_w[channel_id]
        for key in ('enabled', 'bootstrap_start', 'observation_start', 'backfill'):
            require(window[key] == other[key], 'windows_existing_changed')
    for channel_id in added:
        window = new_w[channel_id]
        require(window['enabled'] is False, 'windows_private_not_staged')
        require(window['bootstrap_start'] == private_window['bootstrap_start']
                and window['observation_start'] == private_window['observation_start']
                and window['backfill'] == private_window['backfill'], 'windows_private_mismatch')
    return {'existing': len(old_by_id), 'added': len(added)}


def parse_private_admission_facts(data, plan_sha, checked_at, now, private_ids):
    doc = owner.parse_json(data)
    require(type(doc) is dict and set(doc) == {'version', 'collection_plan_sha256', 'checked_at',
                                               'fresh_until', 'channels'}, 'admission_facts_fields')
    require(doc['version'] == 1 and doc['collection_plan_sha256'] == plan_sha, 'admission_facts_plan')
    fresh_until = owner.parse_utc(doc['fresh_until'], 'admission_fresh_until')
    facts_checked = owner.parse_utc(doc['checked_at'], 'admission_checked_at')
    require(facts_checked == checked_at, 'admission_checked_at_mismatch')
    require(facts_checked <= now < fresh_until, 'admission_not_fresh')
    require(fresh_until > facts_checked
            and (fresh_until - facts_checked).total_seconds() * 1_000_000 <= ADMISSION_MAX_VALIDITY_MICROS,
            'admission_validity')
    channels = doc['channels']
    require(type(channels) is dict and set(channels) == set(private_ids), 'admission_channel_set')
    for slack_id in private_ids:
        flags = channels[slack_id]
        require(type(flags) is dict and set(flags) == {'ordinary_public', 'collector_member'}, 'admission_flags_fields')
        require(flags['ordinary_public'] is True and flags['collector_member'] is True, 'admission_flags_false')
    return fresh_until


def build_windows_v8(old_windows, new_plan, new_plan_sha, private_ids, private_window, now_micros):
    windows = copy.deepcopy(old_windows)
    windows['plan_sha256'] = new_plan_sha
    windows['targets'] = copy.deepcopy(old_windows['targets'])
    for slack_id in private_ids:
        windows['targets'].append({
            'channel_id': private_ids[slack_id]['channel_id'],
            'enabled': False,
            'bootstrap_start': private_window['bootstrap_start'],
            'observation_start': private_window['observation_start'],
            'backfill': dict(private_window['backfill']),
        })
    planlib.validate_windows_document(windows, new_plan, new_plan_sha, now_micros)
    return windows


def build_plan_v2(old_plan, private_entries):
    plan = copy.deepcopy(old_plan)
    plan['targets'] = copy.deepcopy(old_plan['targets'])
    for slack_id, entry in private_entries.items():
        plan['targets'].append({
            'workspace_id': old_plan['workspace_id'],
            'channel_id': entry['channel_id'],
            'slack_team_id': old_plan['slack_team_id'],
            'slack_channel_id': slack_id,
            'mapping_evidence_hash': entry['mapping_evidence_hash'],
            'channel_kind': PRIVATE_KIND,
        })
    plan['targets'].sort(key=lambda t: t['slack_channel_id'])
    planlib.validate_plan_document(plan)
    return plan


def build_metadata(old_meta_data, old_ids, private_meta_data, private_ids, team_id, scope_sha):
    """Existing 140 metadata entries (must describe exactly the old ids) plus the private entries."""
    old_doc = owner.parse_json(old_meta_data)
    private_doc = owner.parse_json(private_meta_data)
    for doc in (old_doc, private_doc):
        require(type(doc) is dict and 'channels' in doc and type(doc['channels']) is list, 'metadata_shape')
    old_entries = {e['id']: e for e in old_doc['channels']}
    require(set(old_entries) == set(old_ids), 'metadata_existing_scope')
    private_entries = {e['id']: e for e in private_doc['channels']}
    require(set(private_entries) == set(private_ids), 'metadata_private_scope')
    for entry in private_entries.values():
        require(entry['kind'] == PRIVATE_KIND, 'metadata_private_kind')
    channels = [old_entries[i] for i in sorted(old_entries)] + [private_entries[i] for i in sorted(private_entries)]
    return owner.encode_document({'version': 1, 'scope_sha256': scope_sha, 'team_id': team_id, 'channels': channels})


def csv_bytes(header, rows):
    buffer = io.StringIO(newline='')
    writer = csv.writer(buffer, lineterminator='\n')
    writer.writerow(header)
    for row in rows:
        writer.writerow(row)
    return buffer.getvalue().encode('utf-8')


# ---------------------------------------------------------------------------
# SQL templates. Values are never embedded: parameters come from pm-params.csv through
# pm-cfg. The static check below admits exactly the statements each file may contain.
# ---------------------------------------------------------------------------

PRELUDE_SQL = r'''-- 生成物: 計画移行の入力（静的SQL）。値は固定名のCSVから読む。リテラルは含まない。
CREATE TEMP TABLE pm_params (name text NOT NULL PRIMARY KEY, value text NOT NULL);
CREATE TEMP TABLE pm_rebind (
    workspace_id uuid NOT NULL,
    channel_id uuid NOT NULL,
    slack_team_id text NOT NULL,
    slack_channel_id text NOT NULL,
    mapping_evidence_hash text NOT NULL,
    channel_kind text NOT NULL
);
CREATE TEMP TABLE pm_state (state_json text NOT NULL);
CREATE TEMP TABLE pm_admissions (
    workspace_id uuid NOT NULL,
    channel_id uuid NOT NULL,
    slack_team_id text NOT NULL,
    slack_channel_id text NOT NULL,
    mapping_evidence_hash text NOT NULL,
    collection_plan_sha256 text NOT NULL,
    channel_kind text NOT NULL,
    ordinary_public boolean NOT NULL,
    collector_member boolean NOT NULL,
    checked_at timestamptz NOT NULL,
    fresh_until timestamptz NOT NULL
);
\copy pm_params FROM 'pm-params.csv' CSV HEADER
\copy pm_rebind FROM 'pm-rebind.csv' CSV HEADER
\copy pm_state FROM 'pm-schedule-state.csv' CSV HEADER
\copy pm_admissions FROM 'pm-admissions.csv' CSV HEADER
CREATE TEMP TABLE pm_cfg AS
SELECT
    (SELECT value::uuid FROM pm_params WHERE name = 'workspace_id') AS workspace_id,
    (SELECT value FROM pm_params WHERE name = 'slack_team_id') AS slack_team_id,
    (SELECT value FROM pm_params WHERE name = 'old_identity') AS old_identity,
    (SELECT value FROM pm_params WHERE name = 'old_state_md5') AS old_state_md5,
    (SELECT value FROM pm_params WHERE name = 'new_identity') AS new_identity,
    (SELECT value FROM pm_params WHERE name = 'from_sha') AS from_sha,
    (SELECT value FROM pm_params WHERE name = 'to_sha') AS to_sha,
    (SELECT value::bigint FROM pm_params WHERE name = 'expected_from_rows') AS expected_from_rows,
    (SELECT value::bigint FROM pm_params WHERE name = 'expected_rebind') AS expected_rebind,
    (SELECT value::bigint FROM pm_params WHERE name = 'expected_from_left') AS expected_from_left,
    (SELECT value::bigint FROM pm_params WHERE name = 'expected_to_rows') AS expected_to_rows,
    (SELECT value::bigint FROM pm_params WHERE name = 'expected_private_before') AS expected_private_before,
    (SELECT value::bigint FROM pm_params WHERE name = 'expected_private_after') AS expected_private_after,
    (SELECT value::bigint FROM pm_params WHERE name = 'expected_private_admissions') AS expected_private_admissions,
    (SELECT value::bigint FROM pm_params WHERE name = 'expected_targets_total') AS expected_targets_total,
    (SELECT value::bigint FROM pm_params WHERE name = 'expected_enabled_targets') AS expected_enabled_targets,
    (SELECT value FROM pm_params WHERE name = 'policy_mode') AS policy_mode;
'''

PRECHECK_SQL = r'''-- 事前検査（不一致は RAISE EXCEPTION で中止する）。
DO $$
DECLARE
    c pm_cfg%ROWTYPE;
    lock_key bigint;
    tg text;
BEGIN
    SELECT * INTO c FROM pm_cfg;
    IF (SELECT count(*) FROM pm_state) <> 1 THEN
        RAISE EXCEPTION 'pm_precheck_state_rows';
    END IF;
    IF (SELECT count(*) FROM pm_rebind) <> c.expected_rebind
       OR (SELECT count(DISTINCT channel_id) FROM pm_rebind) <> c.expected_rebind
       OR EXISTS (SELECT 1 FROM pm_rebind WHERE workspace_id IS DISTINCT FROM c.workspace_id) THEN
        RAISE EXCEPTION 'pm_precheck_rebind_set';
    END IF;
    IF (SELECT count(*) FROM public.public_collection_target_admissions
        WHERE collection_plan_sha256 = c.from_sha) <> c.expected_from_rows THEN
        RAISE EXCEPTION 'pm_precheck_from_rows';
    END IF;
    IF EXISTS (SELECT 1 FROM public.public_collection_target_admissions
               WHERE collection_plan_sha256 = c.to_sha) THEN
        RAISE EXCEPTION 'pm_precheck_to_rows_present';
    END IF;
    IF (SELECT count(*) FROM public.public_collection_target_admissions
        WHERE channel_kind = 'private') <> c.expected_private_before THEN
        RAISE EXCEPTION 'pm_precheck_private_before';
    END IF;
    IF EXISTS (
        SELECT 1 FROM pm_rebind AS r
        WHERE NOT EXISTS (
            SELECT 1 FROM public.public_collection_target_admissions AS a
            WHERE a.workspace_id = r.workspace_id AND a.channel_id = r.channel_id
              AND a.slack_team_id = r.slack_team_id AND a.slack_channel_id = r.slack_channel_id
              AND a.mapping_evidence_hash = r.mapping_evidence_hash AND a.channel_kind = r.channel_kind
              AND a.collection_plan_sha256 = c.from_sha)
    ) THEN
        RAISE EXCEPTION 'pm_precheck_rebind_binding';
    END IF;
    IF NOT EXISTS (
        SELECT 1 FROM public.public_collector_schedule AS s
        WHERE s.workspace_id = c.workspace_id AND s.source_team_id = c.slack_team_id
          AND s.schedule_sha256 = c.old_identity AND md5(s.state_json::text) = c.old_state_md5
    ) THEN
        RAISE EXCEPTION 'pm_precheck_schedule';
    END IF;
    lock_key := hashtextextended('slacklogger:public-collector-schedule:v1:' || c.workspace_id::text, 0);
    IF NOT pg_try_advisory_lock(lock_key) THEN
        RAISE EXCEPTION 'pm_precheck_collector_running';
    END IF;
    PERFORM pg_advisory_unlock(lock_key);
    SELECT t.tgenabled INTO tg FROM pg_trigger AS t
    WHERE t.tgrelid = 'public.public_collection_target_admissions'::regclass
      AND t.tgname = 'public_collection_target_admission_guard';
    IF tg IS DISTINCT FROM 'O' THEN
        RAISE EXCEPTION 'pm_precheck_trigger_state';
    END IF;
END
$$;
'''

POLICY_SQL = r'''-- 非公開の設定（所有者）。enable は有効化、disable は無効化（0022 の降格を伴う）、keep は変更しない。
DO $$
DECLARE
    c pm_cfg%ROWTYPE;
    enabled_now boolean;
BEGIN
    SELECT * INTO c FROM pm_cfg;
    IF c.policy_mode = 'enable' THEN
        INSERT INTO private_channel_policies (workspace_id, enabled) VALUES (c.workspace_id, true)
        ON CONFLICT (workspace_id) DO UPDATE SET enabled = true;
    ELSIF c.policy_mode = 'disable' THEN
        UPDATE private_channel_policies SET enabled = false WHERE workspace_id = c.workspace_id;
    ELSIF c.policy_mode <> 'keep' THEN
        RAISE EXCEPTION 'pm_policy_mode';
    END IF;
    IF c.policy_mode = 'keep' THEN
        RETURN;
    END IF;
    SELECT p.enabled INTO enabled_now FROM private_channel_policies AS p WHERE p.workspace_id = c.workspace_id;
    IF enabled_now IS DISTINCT FROM (c.policy_mode = 'enable') THEN
        RAISE EXCEPTION 'pm_policy_not_set';
    END IF;
END
$$;
'''

REBIND_SQL = r'''-- 承認行の計画SHAを移す。この DO ブロック一つだけで guard トリガーを無効化する。
-- 対象は承認表の1トリガー、無効化は同じトランザクション内だけ。例外なら全体が巻き戻る。
DO $$
DECLARE
    c pm_cfg%ROWTYPE;
    updated bigint;
    tg text;
BEGIN
    SELECT * INTO c FROM pm_cfg;
    ALTER TABLE public.public_collection_target_admissions DISABLE TRIGGER public_collection_target_admission_guard;
    UPDATE public.public_collection_target_admissions AS a
    SET collection_plan_sha256 = c.to_sha
    FROM pm_rebind AS r
    WHERE a.workspace_id = r.workspace_id AND a.channel_id = r.channel_id
      AND a.slack_team_id = r.slack_team_id AND a.slack_channel_id = r.slack_channel_id
      AND a.mapping_evidence_hash = r.mapping_evidence_hash AND a.channel_kind = r.channel_kind
      AND a.collection_plan_sha256 = c.from_sha;
    GET DIAGNOSTICS updated = ROW_COUNT;
    ALTER TABLE public.public_collection_target_admissions ENABLE TRIGGER public_collection_target_admission_guard;
    IF updated <> c.expected_rebind THEN
        RAISE EXCEPTION 'pm_rebind_row_count';
    END IF;
    SELECT t.tgenabled INTO tg FROM pg_trigger AS t
    WHERE t.tgrelid = 'public.public_collection_target_admissions'::regclass
      AND t.tgname = 'public_collection_target_admission_guard';
    IF tg IS DISTINCT FROM 'O' THEN
        RAISE EXCEPTION 'pm_rebind_trigger_not_restored';
    END IF;
END
$$;
'''

ADMISSIONS_SQL = r'''-- 非公開チャンネルの取込許可（承認行）を新しく投入する。既存の行は変えない。
DO $$
DECLARE
    c pm_cfg%ROWTYPE;
BEGIN
    SELECT * INTO c FROM pm_cfg;
    IF (SELECT count(*) FROM pm_admissions) <> c.expected_private_admissions
       OR (SELECT count(DISTINCT channel_id) FROM pm_admissions) <> c.expected_private_admissions THEN
        RAISE EXCEPTION 'pm_admission_count';
    END IF;
    IF EXISTS (SELECT 1 FROM pm_admissions AS a
               WHERE a.channel_kind <> 'private' OR NOT a.ordinary_public OR NOT a.collector_member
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
                     AND ch.kind = 'private' AND public.channel_kind_admitted(ch.workspace_id, ch.kind)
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

SCHEDULE_SQL = r'''-- 予定表の行を、旧の識別の行だけ削除し、新しい識別・保留の状態を持つ行へ入れ替える。
-- guard は UPDATE の識別変更だけを拒否するため、所有者の DELETE と INSERT で行う。
DO $$
DECLARE
    c pm_cfg%ROWTYPE;
    removed bigint;
    stored text;
BEGIN
    SELECT * INTO c FROM pm_cfg;
    DELETE FROM public.public_collector_schedule AS s
    WHERE s.workspace_id = c.workspace_id AND s.source_team_id = c.slack_team_id
      AND s.schedule_sha256 = c.old_identity AND md5(s.state_json::text) = c.old_state_md5;
    GET DIAGNOSTICS removed = ROW_COUNT;
    IF removed <> 1 THEN
        RAISE EXCEPTION 'pm_schedule_delete_count';
    END IF;
    INSERT INTO public.public_collector_schedule (workspace_id, source_team_id, schedule_sha256, state_json)
    SELECT c.workspace_id, c.slack_team_id, c.new_identity, s.state_json::jsonb FROM pm_state AS s;
    SELECT s.schedule_sha256 INTO stored FROM public.public_collector_schedule AS s
    WHERE s.workspace_id = c.workspace_id;
    IF stored IS DISTINCT FROM c.new_identity
       OR (SELECT count(*) FROM public.public_collector_schedule AS s WHERE s.workspace_id = c.workspace_id) <> 1 THEN
        RAISE EXCEPTION 'pm_schedule_insert_verify';
    END IF;
END
$$;
'''

FINAL_SQL = r'''-- 最終確認（SELECT のみ）。すべて一致しなければ中止する。
DO $$
DECLARE
    c pm_cfg%ROWTYPE;
    tg text;
    enabled_targets bigint;
    total_targets bigint;
    private_channels bigint;
BEGIN
    SELECT * INTO c FROM pm_cfg;
    IF (SELECT count(*) FROM public.public_collection_target_admissions
        WHERE collection_plan_sha256 = c.to_sha) <> c.expected_to_rows THEN
        RAISE EXCEPTION 'pm_final_to_rows';
    END IF;
    IF (SELECT count(*) FROM public.public_collection_target_admissions
        WHERE collection_plan_sha256 = c.from_sha) <> c.expected_from_left THEN
        RAISE EXCEPTION 'pm_final_from_rows';
    END IF;
    SELECT t.tgenabled INTO tg FROM pg_trigger AS t
    WHERE t.tgrelid = 'public.public_collection_target_admissions'::regclass
      AND t.tgname = 'public_collection_target_admission_guard';
    IF tg IS DISTINCT FROM 'O' THEN
        RAISE EXCEPTION 'pm_final_trigger_state';
    END IF;
    SELECT count(*) INTO private_channels FROM public.channels AS ch
    WHERE ch.workspace_id = c.workspace_id AND ch.kind = 'private';
    IF private_channels <> c.expected_private_after THEN
        RAISE EXCEPTION 'pm_final_private_channels';
    END IF;
    SELECT count(*), count(*) FILTER (WHERE t.enabled) INTO total_targets, enabled_targets
    FROM public.collection_targets AS t WHERE t.workspace_id = c.workspace_id;
    IF total_targets <> c.expected_targets_total OR enabled_targets <> c.expected_enabled_targets THEN
        RAISE EXCEPTION 'pm_final_targets';
    END IF;
    IF (SELECT count(*) FROM public.public_collector_schedule AS s
        WHERE s.workspace_id = c.workspace_id AND s.schedule_sha256 = c.new_identity
          AND s.source_team_id = c.slack_team_id) <> 1 THEN
        RAISE EXCEPTION 'pm_final_schedule';
    END IF;
END
$$;
'''

# Statements each generated file may contain, keyed by file name. Anything else is rejected.
ALLOWED_STATEMENTS = {
    'pm-prelude.sql': {('CREATE', 'pm_params'), ('CREATE', 'pm_rebind'), ('CREATE', 'pm_state'),
                       ('CREATE', 'pm_admissions'), ('CREATE', 'pm_cfg')},
    'pm-precheck.sql': set(),
    'pm-policy.sql': {('INSERT', POLICY_TABLE), ('UPDATE', POLICY_TABLE)},
    'pm-rebind.sql': {('UPDATE', ADMISSION_TABLE)},
    'pm-admissions.sql': {('INSERT', ADMISSION_TABLE)},
    'pm-schedule.sql': {('DELETE', SCHEDULE_TABLE), ('INSERT', SCHEDULE_TABLE)},
    'pm-final.sql': set(),
    'runner.sql': set(),
}
_STATEMENT = re.compile(
    r'\b(?:(INSERT\s+INTO)|(?<!DO )(UPDATE)|(DELETE\s+FROM)|(ALTER\s+TABLE)|'
    r'(CREATE\s+TEMP\s+TABLE|CREATE\s+TABLE|CREATE\s+FUNCTION|CREATE\s+INDEX))\s+'
    r'(?:public\.)?([a-z_]+)')
_DENY = re.compile(
    r'\b(DROP|TRUNCATE|GRANT|REVOKE|SET\s+ROLE|SET\s+SESSION\s+AUTHORIZATION|CREATE\s+ROLE|CREATE\s+DATABASE)\b'
    r'|\bCOPY\s+\S+\s+TO\b|\\copy\s+\S+\s+TO\b|postgres(ql)?://|password|\\c\s',
    re.IGNORECASE)
_LITERAL_UUID = re.compile(r'[0-9a-fA-F]{8}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{12}')
_LITERAL_SLACK = re.compile(r'\b[CTU](?=[A-Z0-9]*[0-9])[A-Z0-9]{8,31}\b')
_TRIGGER_TOGGLE = re.compile(
    r'ALTER\s+TABLE\s+public\.public_collection_target_admissions\s+(?:DISABLE|ENABLE)\s+TRIGGER\s+'
    r'public_collection_target_admission_guard')


def static_check(text, allowed):
    """Returns the rejection codes for one file (empty when acceptable). Admits only the listed
    (verb, table) statements, the exact trigger toggle, and no literal identifiers."""
    codes = []
    if _DENY.search(text):
        codes.append('deny_keyword')
    if _LITERAL_UUID.search(text) or _LITERAL_SLACK.search(text):
        codes.append('literal_identifier')
    remainder = _TRIGGER_TOGGLE.sub('', text)
    if re.search(r'\bALTER\b', remainder, re.IGNORECASE):
        codes.append('alter_not_allowed')
    for match in _STATEMENT.finditer(remainder):
        if match.group(1):
            verb = 'INSERT'
        elif match.group(2):
            verb = 'UPDATE'
        elif match.group(3):
            verb = 'DELETE'
        elif match.group(4):
            verb = 'ALTER'
        else:
            verb = 'CREATE'
        if (verb, match.group(6).lower()) not in allowed:
            codes.append('statement_not_allowed')
    return codes


SQL_FILES = {
    'pm-prelude.sql': PRELUDE_SQL,
    'pm-precheck.sql': PRECHECK_SQL,
    'pm-policy.sql': POLICY_SQL,
    'pm-rebind.sql': REBIND_SQL,
    'pm-admissions.sql': ADMISSIONS_SQL,
    'pm-schedule.sql': SCHEDULE_SQL,
    'pm-final.sql': FINAL_SQL,
}
FORWARD_ORDER = ['pm-prelude.sql', 'pm-precheck.sql', 'pm-policy.sql', 'body.sql', 'verify.sql',
                 'pm-rebind.sql', 'pm-admissions.sql', 'pm-schedule.sql', 'pm-final.sql']
BACKWARD_ORDER = ['pm-prelude.sql', 'pm-precheck.sql', 'pm-policy.sql', 'pm-rebind.sql',
                  'pm-schedule.sql', 'pm-final.sql']


def runner_text(order, finish, note):
    lines = ['\\set ON_ERROR_STOP on',
             '-- ' + note,
             '-- 読み込みファイルは相対パスなので、必ずこのファイルのあるディレクトリで実行する。',
             'BEGIN;',
             "SET LOCAL lock_timeout = '5s';",
             "SET LOCAL statement_timeout = '120s';"]
    lines += ['\\i ' + name for name in order]
    lines.append(finish)
    return '\n'.join(lines) + '\n'


def runner_files(forward):
    order = FORWARD_ORDER if forward else BACKWARD_ORDER
    prefix = 'cutover' if forward else 'rollback'
    result = {}
    for kind, finish, note in (
            ('dry', 'ROLLBACK;', 'ドライラン。最後の ROLLBACK で全体を破棄する。'),
            ('apply', 'COMMIT;', '注意: 承認・バックアップ後のみ実行する。先に dry が成功していること。')):
        result[f'{prefix}-{kind}.sql'] = runner_text(order, finish, note)
    return result


def assemble(forward):
    """Returns {name: text} for the SQL runner files. Every SQL file passes the static check first."""
    texts = {}
    for name in (FORWARD_ORDER if forward else BACKWARD_ORDER):
        if name in SQL_FILES:
            texts[name] = SQL_FILES[name]
    for name, text in texts.items():
        require(not static_check(text, ALLOWED_STATEMENTS[name]), 'static_check_' + name[:-4].replace('-', '_'))
    for name, text in runner_files(forward).items():
        require(not static_check(text, ALLOWED_STATEMENTS['runner.sql']), 'static_check_runner')
        texts[name] = text
    return texts


# ---------------------------------------------------------------------------
# Orchestration
# ---------------------------------------------------------------------------

def _fresh_dir(path_text):
    owner.check_output_directory(path_text)
    return Path(path_text)


def read_bytes(path_text, sha_text):
    _check_sha(sha_text)
    return owner.read_pinned_input(path_text, sha_text)


def load_export(path_text, sha_text):
    doc = owner.parse_json(read_bytes(path_text, sha_text))
    require(type(doc) is dict and set(doc) == {'schedule_sha256', 'source_team_id', 'state_json', 'state_md5'},
            'export_fields')
    require(type(doc['schedule_sha256']) is str and _HEX64.fullmatch(doc['schedule_sha256']) is not None,
            'export_hash_invalid')
    require(type(doc['state_md5']) is str and _MD5.fullmatch(doc['state_md5']) is not None, 'export_hash_invalid')
    require(type(doc['state_json']) is dict and type(doc['source_team_id']) is str, 'export_state_invalid')
    return doc


def _check_sha(text):
    require(type(text) is str and _HEX64.fullmatch(text) is not None, 'sha256_invalid')


def run_owner_channel(out_dir, scope_name, scope_sha, meta_name, meta_sha, plan_name, plan_sha,
                      existing_name, existing_sha, checked_text):
    """Runs the reviewed channel generator (registration body + verify) in a fresh owner-0700 subdir."""
    import subprocess
    sub = out_dir / OWNER_SUBDIR
    os.mkdir(sub, 0o700)
    command = [
        sys.executable, '-I', str(OWNER_SCRIPT),
        '--scope', str(out_dir / scope_name), '--scope-sha256', scope_sha,
        '--channel-metadata', str(out_dir / meta_name), '--channel-metadata-sha256', meta_sha,
        '--plan', str(out_dir / plan_name), '--plan-sha256', plan_sha,
        '--checked-at', checked_text,
        '--existing-ids', str(out_dir / existing_name), '--existing-ids-sha256', existing_sha,
        '--out-dir', str(sub),
    ]
    result = subprocess.run(command, stdout=subprocess.PIPE, stderr=subprocess.PIPE, check=False,
                            cwd=str(out_dir))
    require(result.returncode == 0, 'owner_channel_generation_failed')
    return sub


def private_admission_rows(private_ids, private_map, team, workspace_id, plan_sha, checked_text, fresh_text):
    rows = []
    for slack_id in private_ids:
        entry = private_map[slack_id]
        rows.append([workspace_id, entry['channel_id'], team, slack_id, entry['mapping_evidence_hash'],
                     plan_sha, PRIVATE_KIND, 'true', 'true', checked_text, fresh_text])
    return rows


def params_csv(pairs):
    return csv_bytes(['name', 'value'], [[k, v] for k, v in pairs])


def state_csv(state):
    return csv_bytes(['state_json'], [[json.dumps(state, separators=(',', ':'), ensure_ascii=False)]])


REBIND_HEADER = ['workspace_id', 'channel_id', 'slack_team_id', 'slack_channel_id',
                 'mapping_evidence_hash', 'channel_kind']
ADMISSION_HEADER = ['workspace_id', 'channel_id', 'slack_team_id', 'slack_channel_id', 'mapping_evidence_hash',
                    'collection_plan_sha256', 'channel_kind', 'ordinary_public', 'collector_member',
                    'checked_at', 'fresh_until']


def receipt_bytes(mode, counts, facts):
    doc = {'tool': TOOL_REVISION, 'mode': mode, 'counts': counts, 'facts': facts}
    return (json.dumps(doc, sort_keys=True, indent=2, ensure_ascii=True) + '\n').encode('ascii')


def generate_forward(args):
    out_dir = _fresh_dir(args.out_dir)
    old_plan_bytes = read_bytes(args.old_plan, args.old_plan_sha256)
    old_windows_bytes = read_bytes(args.old_windows, args.old_windows_sha256)
    old_plan = owner.parse_json(old_plan_bytes)
    old_windows = owner.parse_json(old_windows_bytes)
    planlib.validate_plan_document(old_plan)
    export = load_export(args.old_schedule_export, args.old_schedule_export_sha256)
    require(export['source_team_id'] == old_plan['slack_team_id'], 'export_team_mismatch')
    old_identity = schedule_identity(old_plan, old_windows)
    require(old_identity == export['schedule_sha256'], 'replica_identity_mismatch_with_export')
    old_ids = [t['slack_channel_id'] for t in old_plan['targets']]

    private_doc = owner.parse_json(read_bytes(args.private_map, args.private_map_sha256))
    require(type(private_doc) is dict and private_doc, 'private_map_fields')
    private_ids = sorted(private_doc)
    require(not set(private_ids) & set(old_ids), 'private_overlaps_existing')
    private_map = parse_private_map(private_doc, private_ids)

    checked_at = owner.parse_utc(args.checked_at, 'checked_at_invalid')
    now = owner.parse_utc(args.now, 'now_invalid')
    require(checked_at <= now, 'checked_at_future')
    private_window = {
        'bootstrap_start': args.private_bootstrap_start,
        'observation_start': args.private_observation_start,
        'backfill': {'oldest': args.private_backfill_oldest, 'latest': args.private_backfill_latest},
    }
    for value in (args.private_bootstrap_start, args.private_observation_start,
                  args.private_backfill_oldest, args.private_backfill_latest):
        parse_ts_micros(value)
    now_micros = parse_ts_micros(args.now_ts)

    new_plan = build_plan_v2(old_plan, private_map)
    new_plan_bytes = planlib.encode_document(new_plan)
    new_plan_sha = sha256_hex(new_plan_bytes)
    new_windows = build_windows_v8(old_windows, new_plan, new_plan_sha, private_map, private_window, now_micros)
    new_windows_bytes = planlib.encode_document(new_windows)
    counts = check_preservation(old_plan, old_windows, new_plan, new_windows,
                                {private_map[s]['channel_id'] for s in private_ids}, private_window)
    new_identity = schedule_identity(new_plan, new_windows)
    new_state = carry_state(export['state_json'], old_plan, new_plan, new_identity, old_identity)

    fresh_until = parse_private_admission_facts(
        read_bytes(args.private_admission_facts, args.private_admission_facts_sha256),
        new_plan_sha, checked_at, now, private_ids)

    team = old_plan['slack_team_id']
    scope_bytes = owner.encode_document({'slack_channel_ids': sorted(old_ids + private_ids)})
    existing_bytes = owner.encode_document({'slack_channel_ids': sorted(old_ids)})
    scope_sha = sha256_hex(scope_bytes)
    existing_sha = sha256_hex(existing_bytes)
    meta_bytes = build_metadata(read_bytes(args.old_metadata, args.old_metadata_sha256), old_ids,
                                read_bytes(args.private_metadata, args.private_metadata_sha256), private_ids,
                                team, scope_sha)
    meta_sha = sha256_hex(meta_bytes)
    owner.write_outputs(str(out_dir), {
        PLAN_NAME: new_plan_bytes,
        WINDOWS_NAME: new_windows_bytes,
        SCOPE_NAME: scope_bytes,
        EXISTING_NAME: existing_bytes,
        METADATA_NAME: meta_bytes,
    })
    sub = run_owner_channel(out_dir, SCOPE_NAME, scope_sha, METADATA_NAME, meta_sha, PLAN_NAME, new_plan_sha,
                            EXISTING_NAME, existing_sha, args.checked_at)
    copied = {name: (sub / name).read_bytes() for name in OWNER_FILES}

    workspace_id = old_plan['workspace_id']
    rebind_rows = [[t['workspace_id'], t['channel_id'], t['slack_team_id'], t['slack_channel_id'],
                    t['mapping_evidence_hash'], 'public'] for t in old_plan['targets']]
    private_rows = private_admission_rows(private_ids, private_map, team, workspace_id, new_plan_sha,
                                          args.checked_at, owner.format_utc(fresh_until))
    pairs = [
        ('workspace_id', workspace_id),
        ('slack_team_id', team),
        ('old_identity', old_identity),
        ('old_state_md5', export['state_md5']),
        ('new_identity', new_identity),
        ('from_sha', sha256_hex(old_plan_bytes)),
        ('to_sha', new_plan_sha),
        ('expected_from_rows', str(len(old_plan['targets']))),
        ('expected_rebind', str(len(old_plan['targets']))),
        ('expected_from_left', '0'),
        ('expected_to_rows', str(len(new_plan['targets']))),
        ('expected_private_before', '0'),
        ('expected_private_after', str(len(private_ids))),
        ('expected_private_admissions', str(len(private_ids))),
        ('expected_targets_total', str(len(new_plan['targets']))),
        ('expected_enabled_targets', str(len(old_plan['targets']))),
        ('policy_mode', args.private_policy),
    ]
    files = {
        'pm-params.csv': params_csv(pairs),
        'pm-rebind.csv': csv_bytes(REBIND_HEADER, rebind_rows),
        STATE_CSV: state_csv(new_state),
        'pm-admissions.csv': csv_bytes(ADMISSION_HEADER, private_rows),
    }
    files.update(copied)
    files.update({name: text.encode('utf-8') for name, text in assemble(True).items()})
    files[RECEIPT_NAME] = receipt_bytes(
        'forward',
        {'existing_targets': counts['existing'], 'staged_private_targets': counts['added'],
         'rebind_rows': len(rebind_rows), 'private_admission_rows': len(private_rows),
         'lane_records_carried': 2 * len(old_plan['targets'])},
        {'old_identity_replica_matches_export': True, 'new_identity_sha256': new_identity,
         'old_identity_sha256': old_identity, 'plan_v2_sha256': new_plan_sha,
         'windows_v8_sha256': sha256_hex(new_windows_bytes), 'static_checks_passed': True,
         'staged_private_windows_enabled': False, 'policy_mode': args.private_policy})
    owner.write_outputs(str(out_dir), files)
    return {'counts': {'existing_targets': counts['existing'], 'staged_private_targets': counts['added']},
            'validation': {'replica_matches_export': True, 'state_carried': True, 'static_checks': True}}


def generate_backward(args):
    out_dir = _fresh_dir(args.out_dir)
    current_plan_bytes = read_bytes(args.current_plan, args.current_plan_sha256)
    current_plan = owner.parse_json(current_plan_bytes)
    current_windows = owner.parse_json(read_bytes(args.current_windows, args.current_windows_sha256))
    target_plan_bytes = read_bytes(args.target_plan, args.target_plan_sha256)
    target_plan = owner.parse_json(target_plan_bytes)
    target_windows_bytes = read_bytes(args.target_windows, args.target_windows_sha256)
    target_windows = owner.parse_json(target_windows_bytes)
    planlib.validate_plan_document(current_plan)
    planlib.validate_plan_document(target_plan)
    now_micros = parse_ts_micros(args.now_ts)
    planlib.validate_windows_document(target_windows, target_plan, args.target_plan_sha256, now_micros)
    export = load_export(args.current_schedule_export, args.current_schedule_export_sha256)
    require(export['source_team_id'] == current_plan['slack_team_id'], 'export_team_mismatch')
    current_identity = schedule_identity(current_plan, current_windows)
    require(current_identity == export['schedule_sha256'], 'replica_identity_mismatch_with_export')
    target_ids = {t['channel_id'] for t in target_plan['targets']}
    current_ids = {t['channel_id'] for t in current_plan['targets']}
    require(target_ids <= current_ids, 'backward_target_not_subset')
    target_identity = schedule_identity(target_plan, target_windows)
    new_state = carry_state(export['state_json'], current_plan, target_plan, target_identity, current_identity)
    common = [t for t in current_plan['targets'] if t['channel_id'] in target_ids]
    left = len(current_plan['targets']) - len(common)
    current_sha = args.current_plan_sha256
    target_sha = args.target_plan_sha256
    pairs = [
        ('workspace_id', current_plan['workspace_id']),
        ('slack_team_id', current_plan['slack_team_id']),
        ('old_identity', current_identity),
        ('old_state_md5', export['state_md5']),
        ('new_identity', target_identity),
        ('from_sha', current_sha),
        ('to_sha', target_sha),
        ('expected_from_rows', str(len(current_plan['targets']))),
        ('expected_rebind', str(len(common))),
        ('expected_from_left', str(left)),
        ('expected_to_rows', str(len(common))),
        ('expected_private_before', str(left)),
        ('expected_private_after', '0' if args.retire_private_policy == 'disable' else str(left)),
        ('expected_private_admissions', '0'),
        ('expected_targets_total', str(len(current_plan['targets']))),
        ('expected_enabled_targets', str(len(common))),
        ('policy_mode', args.retire_private_policy),
    ]
    rows = [[t['workspace_id'], t['channel_id'], t['slack_team_id'], t['slack_channel_id'],
             t['mapping_evidence_hash'], 'public'] for t in common]
    files = {
        'pm-params.csv': params_csv(pairs),
        'pm-rebind.csv': csv_bytes(REBIND_HEADER, rows),
        STATE_CSV: state_csv(new_state),
        'pm-admissions.csv': csv_bytes(ADMISSION_HEADER, []),
    }
    files.update({name: text.encode('utf-8') for name, text in assemble(False).items()})
    files[RECEIPT_NAME] = receipt_bytes(
        'backward',
        {'common_targets': len(common), 'surplus_private_rows': left,
         'lane_records_carried': 2 * len(common)},
        {'current_identity_replica_matches_export': True, 'target_identity_sha256': target_identity,
         'static_checks_passed': True, 'policy_mode': args.retire_private_policy})
    owner.write_outputs(str(out_dir), files)
    return {'counts': {'common_targets': len(common), 'surplus_private_rows': left}}


def parse_private_map(doc, private_ids):
    require(type(doc) is dict and set(doc) == set(private_ids), 'private_map_keys')
    result = {}
    for slack_id in private_ids:
        entry = doc[slack_id]
        require(type(entry) is dict and set(entry) == {'channel_id', 'mapping_evidence_hash', 'channel_kind'},
                'private_map_entry_fields')
        require(entry['channel_kind'] == PRIVATE_KIND, 'private_map_kind')
        require(type(entry['mapping_evidence_hash']) is str and _HEX64.fullmatch(entry['mapping_evidence_hash']),
                'private_map_hash')
        result[slack_id] = {'channel_id': owner.canonical_uuid(entry['channel_id']),
                            'mapping_evidence_hash': entry['mapping_evidence_hash']}
    return result


def build_parser():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    sub = parser.add_subparsers(dest='mode', required=True)

    fwd = sub.add_parser('forward', help='old plan -> new plan (cutover files)')
    fwd.add_argument('--out-dir', required=True)
    fwd.add_argument('--old-plan', required=True)
    fwd.add_argument('--old-plan-sha256', required=True)
    fwd.add_argument('--old-windows', required=True)
    fwd.add_argument('--old-windows-sha256', required=True)
    fwd.add_argument('--old-schedule-export', required=True)
    fwd.add_argument('--old-schedule-export-sha256', required=True)
    fwd.add_argument('--old-metadata', required=True)
    fwd.add_argument('--old-metadata-sha256', required=True)
    fwd.add_argument('--private-map', required=True)
    fwd.add_argument('--private-map-sha256', required=True)
    fwd.add_argument('--private-metadata', required=True)
    fwd.add_argument('--private-metadata-sha256', required=True)
    fwd.add_argument('--private-admission-facts', required=True)
    fwd.add_argument('--private-admission-facts-sha256', required=True)
    fwd.add_argument('--private-bootstrap-start', required=True)
    fwd.add_argument('--private-observation-start', required=True)
    fwd.add_argument('--private-backfill-oldest', required=True)
    fwd.add_argument('--private-backfill-latest', required=True)
    fwd.add_argument('--private-policy', required=True, choices=['enable', 'keep'])
    fwd.add_argument('--checked-at', required=True, help='RFC3339 UTC')
    fwd.add_argument('--now', required=True, help='RFC3339 UTC generation time')
    fwd.add_argument('--now-ts', required=True, help='Slack timestamp of the generation time')

    bwd = sub.add_parser('backward', help='current plan -> older plan (rollback files)')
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
    bwd.add_argument('--retire-private-policy', required=True, choices=['disable', 'keep'])
    bwd.add_argument('--now-ts', required=True)

    ident = sub.add_parser('identity', help='print the schedule identity of a plan + windows pair')
    ident.add_argument('--plan', required=True)
    ident.add_argument('--plan-sha256', required=True)
    ident.add_argument('--windows', required=True)
    ident.add_argument('--windows-sha256', required=True)
    ident.add_argument('--now-ts', required=True)
    return parser


def main(argv=None):
    args = build_parser().parse_args(argv)
    try:
        if args.mode == 'identity':
            plan_bytes = read_bytes(args.plan, args.plan_sha256)
            plan = owner.parse_json(plan_bytes)
            planlib.validate_plan_document(plan)
            windows = owner.parse_json(read_bytes(args.windows, args.windows_sha256))
            planlib.validate_windows_document(windows, plan, args.plan_sha256, parse_ts_micros(args.now_ts))
            print(json.dumps({'schedule_identity_sha256': schedule_identity(plan, windows),
                              'plan_targets': len(plan['targets']), 'windows_targets': len(windows['targets']),
                              'validated': True}, sort_keys=True))
            return 0
        result = generate_forward(args) if args.mode == 'forward' else generate_backward(args)
    except (Rejected, owner.Rejected, planlib.Rejected) as error:
        print(f'plan migration generation rejected: {error.args[0]}', file=sys.stderr)
        return 2
    except (OSError, ValueError, TypeError, KeyError, OverflowError, RecursionError, AttributeError):
        print('plan migration generation rejected: input_or_filesystem', file=sys.stderr)
        return 2
    print(json.dumps(result, sort_keys=True))
    return 0


if __name__ == '__main__':
    sys.exit(main())
