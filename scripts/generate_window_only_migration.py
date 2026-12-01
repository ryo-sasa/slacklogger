#!/usr/bin/env python3
"""Offline generator for a window-only change of the public collector (pacing keys and period).

Standard library only. No Slack, database, SSH, WSL, Cargo or network access. It writes
files and never runs them. Execution is a later step after user approval and a backup.

Why: the pacing keys (minimum_turn_gap_seconds, continuation_gap_seconds, turn_timeout_seconds,
method_minimum_intervals_ms) are part of the schedule identity (schedule_identity_bytes, the
replica of FairScheduler::new), so changing one changes schedule_sha256 and the identity field
inside state_json. The runtime refuses a stored schedule whose identity differs. Nothing else
has to change, so this tool keeps everything else fixed:
  - the frozen plan and its SHA-256 (every admission row keeps collection_plan_sha256),
  - the admission rows, channels, collection targets and the private channel policy,
  - every windows target (bootstrap, observation, backfill, enabled) and every other key
    (version, plan_sha256, workspace_slug, schedule_epoch, overlap_seconds).
The pacing keys that are not part of the identity (round_interval_seconds, max_turns_per_round,
page_requests_per_turn) may change in the same step; they only change how often the loop polls
and how much one turn may do, never which lane is due or where a lane resumes.
The schedule row is replaced: the owner DELETEs the row with the old identity and INSERTs
the same state with the new identity, in one transaction. When interval_seconds stays the same,
the lane records (next_due, cutoff, continuation, failures, blocked, cursor_recovery_held,
complete, last_sequence), next_turn, last_clock and sequence are carried unchanged. The phase
grid depends on the period, the epoch and the target count only, so it does not move.

Period change (interval_seconds, 172800 <-> 14400). Each side is validated against its own period.
Two more things change in the same transaction:
  - The next_due of every idle lane (not continuation, not complete) moves to the target grid at
    or after the generation time (--now-ts). Without this a lane scheduled on the old grid could
    wait up to one old period. A failed lane keeps its later backoff. A continuation lane keeps
    next_due and cutoff.
  - Every collector_channel_state row of the workspace that has a state gets the new
    config.interval_micros. The runtime validates the stored state before it replaces the config,
    so a row that still has the old period cannot be loaded. The number of such rows is given by
    --collector-state-rows (read it from the database after the collector stops). The SQL stops
    unless exactly that many rows exist, all with the old period and externally_scheduled, and it
    checks that nothing else in those rows changed (wo-collector.sql).

Modes:
  make-windows  writes the next windows document from an existing one. Only the pacing keys and
                interval_seconds given on the command line differ, each must differ from the base.
                Output: public-collector-windows-v10.json unless --out-name says otherwise.
  forward       current windows -> target windows (cutover files: window-cutover-dry/apply.sql).
  backward      current windows -> target windows (rollback files: window-rollback-dry/apply.sql).
                Used after forward with the schedule export taken after forward, so the
                progress made in between is kept. After a period change the idle lanes are moved
                back onto the grid of the old period, and collector_channel_state is rewritten back.

The schedule export (schedule_sha256, source_team_id, state_json, state_md5) is taken read-only
from the database. Its identity is replayed from the pinned plan and the current windows, and
the run stops when the replica does not match the export.

Outputs (fresh files only, mode 0600, in an owner-0700 absolute directory outside this
repository). Stdout and receipts contain counts, SHA-256 values and booleans only, never
identifiers or names.
"""
import argparse
import copy
import hashlib
import importlib.util
import json
from pathlib import Path
import re
import sys

REPO_ROOT = Path(__file__).resolve().parents[1]
TOOL_REVISION = 'generate-window-only-migration-v3'
ONLY_CHANGED_KEY = 'minimum_turn_gap_seconds'
PERIOD_KEY = 'interval_seconds'
# Keys a window-only change may touch: the period and the pacing keys. Everything else (targets,
# epoch, overlap, plan pin, version, slug) is fixed. The order is the order of the command-line
# options.
PACING_KEYS = (
    'minimum_turn_gap_seconds',
    'continuation_gap_seconds',
    'round_interval_seconds',
    'turn_timeout_seconds',
    'max_turns_per_round',
    'page_requests_per_turn',
    'method_minimum_intervals_ms',
)
CHANGEABLE_KEYS = (PERIOD_KEY,) + PACING_KEYS
WINDOWS_V10_NAME = 'public-collector-windows-v10.json'
MAKE_RECEIPT_NAME = 'windows-receipt.safe.json'
RECEIPT_NAME = 'window-receipt.safe.json'
PARAMS_CSV = 'wo-params.csv'
STATE_CSV = 'wo-schedule-state.csv'
SCHEDULE_TABLE = 'public_collector_schedule'
ADMISSION_TABLE = 'public_collection_target_admissions'
COLLECTOR_STATE_TABLE = 'collector_channel_state'


def _load(name, path):
    spec = importlib.util.spec_from_file_location(name, path)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


# The plan generator provides the schedule identity replica, the state carry and the reviewed
# helpers (pinned reads, output directories, runner text, static check). It is used unchanged.
gen = _load('generate_plan_migration', REPO_ROOT / 'scripts' / 'generate_plan_migration.py')
owner = gen.owner
planlib = gen.planlib


def require(condition, code):
    if not condition:
        raise gen.Rejected(code)


def _fresh_dir(path_text):
    owner.check_output_directory(path_text)
    return Path(path_text)


def validate_windows(doc, plan, plan_sha, now_micros):
    """Each side is checked against its own period (172800 or 14400)."""
    require(type(doc) is dict and PERIOD_KEY in doc, 'windows_fields')
    interval = doc[PERIOD_KEY]
    require(type(interval) is int and interval in planlib.SUPPORTED_INTERVAL_SECONDS, 'windows_interval')
    planlib.validate_windows_document(doc, plan, plan_sha, now_micros, interval_seconds=interval)


def changed_keys(current, target):
    """The changeable keys whose value differs, in CHANGEABLE_KEYS order."""
    return [key for key in CHANGEABLE_KEYS if current[key] != target[key]]


def check_window_only(current, target):
    """The only permitted differences are the period and the pacing keys. Targets must be identical."""
    require(type(current) is dict and type(target) is dict, 'windows_fields')
    require(set(current) == set(target) == planlib.WINDOWS_KEYS, 'windows_fields')
    for key in planlib.WINDOWS_KEYS:
        if key in CHANGEABLE_KEYS or key == 'targets':
            continue
        require(current[key] == target[key], 'window_only_other_change')
    require(current['targets'] == target['targets'], 'window_only_targets_changed')
    require(changed_keys(current, target) != [], 'window_only_no_change')


def pacing_values(doc):
    return {key: doc[key] for key in PACING_KEYS}


def strip_identity(state):
    return {key: value for key, value in state.items() if key != 'identity'}


def at_or_after(first, now, period_micros):
    """Mirror of PhaseGrid::at_or_after (apps/slacklogger/src/public_collector_schedule.rs)."""
    if now <= first:
        return first
    delta = now - first
    periods = delta // period_micros + (1 if delta % period_micros else 0)
    return first + periods * period_micros


def regrid_idle_lanes(state, plan, windows, now_micros):
    """Moves every idle lane (not continuation, not complete) onto the grid of the target windows at or
    after now. A failed lane keeps its backoff when that is later. Returns the number of lanes whose
    next_due changed. The index is the schedule order of the plan (the runtime index)."""
    period = windows[PERIOD_KEY] * 1_000_000
    epoch = planlib.parse_ts(windows['schedule_epoch'])
    ids = [target['channel_id'] for target in gen.sorted_plan_targets(plan)]
    require([record['channel_id'] for record in state['targets']] == ids, 'state_target_order')
    moved = 0
    for index, record in enumerate(state['targets']):
        for name, backfill in (('observation', False), ('backfill', True)):
            lane = record[name]
            if lane['continuation'] or lane['complete']:
                continue
            due = at_or_after(planlib.phase_first(epoch, index, len(ids), backfill, period), now_micros, period)
            if lane['failures'] > 0:
                due = max(due, lane['next_due'])
            if due != lane['next_due']:
                moved += 1
            lane['next_due'] = due
    return moved


def carry_except_idle_next_due(old, new):
    """True when the new state differs from the old one only in the identity and in next_due of idle lanes."""
    def head(state):
        return {key: value for key, value in state.items() if key not in ('identity', 'targets')}

    if head(old) != head(new) or len(old['targets']) != len(new['targets']):
        return False
    for before, after in zip(old['targets'], new['targets']):
        if set(before) != set(after) or before['channel_id'] != after['channel_id']:
            return False
        for name in ('observation', 'backfill'):
            lane_before, lane_after = before[name], after[name]
            if lane_before['continuation'] or lane_before['complete']:
                if lane_before != lane_after:
                    return False
            elif {k: v for k, v in lane_before.items() if k != 'next_due'} != \
                    {k: v for k, v in lane_after.items() if k != 'next_due'}:
                return False
    return True


def lane_counts(state):
    lanes = [lane for record in state['targets'] for lane in (record['observation'], record['backfill'])]
    return {
        'lanes_blocked': sum(1 for lane in lanes if lane['blocked']),
        'lanes_complete': sum(1 for lane in lanes if lane['complete']),
        'lanes_pending_cutoff': sum(1 for lane in lanes if lane['continuation']),
        'lanes_with_failures': sum(1 for lane in lanes if lane['failures'] > 0),
    }


# ---------------------------------------------------------------------------
# SQL templates. Values are never embedded: parameters come from wo-params.csv through wo-cfg.
# ---------------------------------------------------------------------------

WO_PRELUDE_SQL = r'''-- 生成物: 窓のみの変更（最小休止）の入力（静的SQL）。値は固定名のCSVから読む。リテラルは含まない。
CREATE TEMP TABLE pm_params (name text NOT NULL PRIMARY KEY, value text NOT NULL);
CREATE TEMP TABLE pm_state (state_json text NOT NULL);
\copy pm_params FROM 'wo-params.csv' CSV HEADER
\copy pm_state FROM 'wo-schedule-state.csv' CSV HEADER
CREATE TEMP TABLE pm_cfg AS
SELECT
    (SELECT value::uuid FROM pm_params WHERE name = 'workspace_id') AS workspace_id,
    (SELECT value FROM pm_params WHERE name = 'slack_team_id') AS slack_team_id,
    (SELECT value FROM pm_params WHERE name = 'plan_sha') AS plan_sha,
    (SELECT value FROM pm_params WHERE name = 'old_identity') AS old_identity,
    (SELECT value FROM pm_params WHERE name = 'old_state_md5') AS old_state_md5,
    (SELECT value FROM pm_params WHERE name = 'new_identity') AS new_identity,
    (SELECT value::bigint FROM pm_params WHERE name = 'expected_admissions') AS expected_admissions,
    (SELECT value::bigint FROM pm_params WHERE name = 'expected_private_admissions') AS expected_private_admissions,
    (SELECT value::bigint FROM pm_params WHERE name = 'expected_targets_total') AS expected_targets_total,
    (SELECT value::bigint FROM pm_params WHERE name = 'expected_enabled_targets') AS expected_enabled_targets;
'''

WO_PRECHECK_SQL = r'''-- 事前検査（不一致は RAISE EXCEPTION で中止する）。
-- 収集の停止は、予定表の鍵をこのトランザクションで取れることで確かめる（収集は同じ鍵を保持している）。
DO $$
DECLARE
    c pm_cfg%ROWTYPE;
    lock_key bigint;
    tg text;
BEGIN
    SELECT * INTO c FROM pm_cfg;
    IF (SELECT count(*) FROM pm_state) <> 1 THEN
        RAISE EXCEPTION 'wo_precheck_state_rows';
    END IF;
    IF (SELECT count(*) FROM public.public_collector_schedule WHERE workspace_id = c.workspace_id) <> 1 THEN
        RAISE EXCEPTION 'wo_precheck_schedule_rows';
    END IF;
    IF NOT EXISTS (
        SELECT 1 FROM public.public_collector_schedule AS s
        WHERE s.workspace_id = c.workspace_id AND s.source_team_id = c.slack_team_id
          AND s.schedule_sha256 = c.old_identity AND md5(s.state_json::text) = c.old_state_md5
    ) THEN
        RAISE EXCEPTION 'wo_precheck_schedule';
    END IF;
    IF (SELECT count(*) FROM public.public_collection_target_admissions) <> c.expected_admissions
       OR (SELECT count(*) FROM public.public_collection_target_admissions
           WHERE collection_plan_sha256 = c.plan_sha) <> c.expected_admissions THEN
        RAISE EXCEPTION 'wo_precheck_admission_rows';
    END IF;
    IF (SELECT count(*) FROM public.public_collection_target_admissions
        WHERE channel_kind = 'private') <> c.expected_private_admissions THEN
        RAISE EXCEPTION 'wo_precheck_private_admissions';
    END IF;
    IF (SELECT count(*) FROM public.collection_targets WHERE workspace_id = c.workspace_id) <> c.expected_targets_total
       OR (SELECT count(*) FROM public.collection_targets
           WHERE workspace_id = c.workspace_id AND enabled) <> c.expected_enabled_targets THEN
        RAISE EXCEPTION 'wo_precheck_targets';
    END IF;
    SELECT t.tgenabled INTO tg FROM pg_trigger AS t
    WHERE t.tgrelid = 'public.public_collection_target_admissions'::regclass
      AND t.tgname = 'public_collection_target_admission_guard';
    IF tg IS DISTINCT FROM 'O' THEN
        RAISE EXCEPTION 'wo_precheck_trigger_state';
    END IF;
    lock_key := hashtextextended('slacklogger:public-collector-schedule:v1:' || c.workspace_id::text, 0);
    IF NOT pg_try_advisory_xact_lock(lock_key) THEN
        RAISE EXCEPTION 'wo_precheck_collector_running';
    END IF;
END
$$;
'''

WO_COLLECTOR_SQL = r'''-- 周期を変えるときだけ実行する。収集の状態の行の config.interval_micros を、予定表と同じトランザクションで書き換える。
-- 収集は保存した状態を読んで検査してから設定を差し替えるので、旧い周期の行が残ると、その行を読めない。
-- 状態を持つ行が指定の件数で、すべて旧い周期と externally_scheduled であることを先に確かめ、
-- 書き換えの前後で config.interval_micros 以外が変わらないことを md5 で確かめる。
DO $$
DECLARE
    c pm_cfg%ROWTYPE;
    old_value jsonb;
    new_value jsonb;
    expected bigint;
    found bigint;
    changed bigint;
    digest_before text;
    digest_after text;
BEGIN
    SELECT * INTO c FROM pm_cfg;
    old_value := to_jsonb((SELECT value::bigint FROM pm_params WHERE name = 'old_interval_micros'));
    new_value := to_jsonb((SELECT value::bigint FROM pm_params WHERE name = 'new_interval_micros'));
    expected := (SELECT value::bigint FROM pm_params WHERE name = 'expected_collector_state_rows');
    IF old_value IS NULL OR new_value IS NULL OR expected IS NULL OR old_value = new_value THEN
        RAISE EXCEPTION 'wo_collector_params';
    END IF;
    SELECT count(*),
           md5(coalesce(string_agg(
               s.channel_id::text || '|' || s.source_team_id || '|' || s.source_channel_id || '|'
               || s.fence_epoch::text || '|' || s.state_version::text || '|'
               || md5((s.state_json #- '{config,interval_micros}')::text), ',' ORDER BY s.channel_id), ''))
      INTO found, digest_before
      FROM public.collector_channel_state AS s
     WHERE s.workspace_id = c.workspace_id AND s.state_json IS NOT NULL;
    IF found <> expected THEN
        RAISE EXCEPTION 'wo_collector_precheck_rows';
    END IF;
    IF (SELECT count(*) FROM public.collector_channel_state AS s
         WHERE s.workspace_id = c.workspace_id AND s.state_json IS NOT NULL
           AND s.state_json #> '{config,interval_micros}' = old_value
           AND s.state_json #> '{config,externally_scheduled}' = 'true'::jsonb) <> expected THEN
        RAISE EXCEPTION 'wo_collector_precheck_period';
    END IF;
    UPDATE public.collector_channel_state AS s
       SET state_json = jsonb_set(s.state_json, '{config,interval_micros}', new_value, false)
     WHERE s.workspace_id = c.workspace_id AND s.state_json IS NOT NULL
       AND s.state_json #> '{config,interval_micros}' = old_value;
    GET DIAGNOSTICS changed = ROW_COUNT;
    IF changed <> expected THEN
        RAISE EXCEPTION 'wo_collector_change_count';
    END IF;
    SELECT count(*),
           md5(coalesce(string_agg(
               s.channel_id::text || '|' || s.source_team_id || '|' || s.source_channel_id || '|'
               || s.fence_epoch::text || '|' || s.state_version::text || '|'
               || md5((s.state_json #- '{config,interval_micros}')::text), ',' ORDER BY s.channel_id), ''))
      INTO found, digest_after
      FROM public.collector_channel_state AS s
     WHERE s.workspace_id = c.workspace_id AND s.state_json IS NOT NULL
       AND s.state_json #> '{config,interval_micros}' = new_value;
    IF found <> expected OR digest_after <> digest_before THEN
        RAISE EXCEPTION 'wo_collector_verify';
    END IF;
END
$$;
'''

WO_SCHEDULE_SQL = r'''-- 予定表の行を、旧い識別と内容の md5 が一致する行だけ削除し、新しい識別で同じ状態を入れる。
-- guard は識別の変更を拒否するため、所有者の DELETE と INSERT で行う。
-- 承認行・対象・チャンネル・非公開の設定は変更しない。
DO $$
DECLARE
    c pm_cfg%ROWTYPE;
    removed bigint;
BEGIN
    SELECT * INTO c FROM pm_cfg;
    DELETE FROM public.public_collector_schedule AS s
    WHERE s.workspace_id = c.workspace_id AND s.source_team_id = c.slack_team_id
      AND s.schedule_sha256 = c.old_identity AND md5(s.state_json::text) = c.old_state_md5;
    GET DIAGNOSTICS removed = ROW_COUNT;
    IF removed <> 1 THEN
        RAISE EXCEPTION 'wo_schedule_delete_count';
    END IF;
    INSERT INTO public.public_collector_schedule (workspace_id, source_team_id, schedule_sha256, state_json)
    SELECT c.workspace_id, c.slack_team_id, c.new_identity, s.state_json::jsonb FROM pm_state AS s;
    IF (SELECT count(*) FROM public.public_collector_schedule AS s
        WHERE s.workspace_id = c.workspace_id AND s.source_team_id = c.slack_team_id
          AND s.schedule_sha256 = c.new_identity) <> 1 THEN
        RAISE EXCEPTION 'wo_schedule_insert_verify';
    END IF;
END
$$;
'''

WO_FINAL_SQL = r'''-- 最終確認（SELECT のみ）。すべて一致しなければ中止する。
DO $$
DECLARE
    c pm_cfg%ROWTYPE;
    tg text;
BEGIN
    SELECT * INTO c FROM pm_cfg;
    IF (SELECT count(*) FROM public.public_collector_schedule WHERE workspace_id = c.workspace_id) <> 1 THEN
        RAISE EXCEPTION 'wo_final_schedule_rows';
    END IF;
    IF NOT EXISTS (
        SELECT 1 FROM public.public_collector_schedule AS s CROSS JOIN pm_state AS p
        WHERE s.workspace_id = c.workspace_id AND s.source_team_id = c.slack_team_id
          AND s.schedule_sha256 = c.new_identity AND s.state_json = p.state_json::jsonb
    ) THEN
        RAISE EXCEPTION 'wo_final_schedule';
    END IF;
    IF (SELECT count(*) FROM public.public_collection_target_admissions) <> c.expected_admissions
       OR (SELECT count(*) FROM public.public_collection_target_admissions
           WHERE collection_plan_sha256 = c.plan_sha) <> c.expected_admissions THEN
        RAISE EXCEPTION 'wo_final_admission_rows';
    END IF;
    IF (SELECT count(*) FROM public.collection_targets
        WHERE workspace_id = c.workspace_id AND enabled) <> c.expected_enabled_targets THEN
        RAISE EXCEPTION 'wo_final_enabled_targets';
    END IF;
    SELECT t.tgenabled INTO tg FROM pg_trigger AS t
    WHERE t.tgrelid = 'public.public_collection_target_admissions'::regclass
      AND t.tgname = 'public_collection_target_admission_guard';
    IF tg IS DISTINCT FROM 'O' THEN
        RAISE EXCEPTION 'wo_final_trigger_state';
    END IF;
END
$$;
'''

# Statements each generated file may contain. Nothing may touch admissions, targets or channels.
WO_ALLOWED = {
    'wo-prelude.sql': {('CREATE', 'pm_params'), ('CREATE', 'pm_state'), ('CREATE', 'pm_cfg')},
    'wo-precheck.sql': set(),
    'wo-collector.sql': {('UPDATE', COLLECTOR_STATE_TABLE)},
    'wo-schedule.sql': {('DELETE', SCHEDULE_TABLE), ('INSERT', SCHEDULE_TABLE)},
    'wo-final.sql': set(),
    'runner.sql': set(),
}
WO_SQL_FILES = {
    'wo-prelude.sql': WO_PRELUDE_SQL,
    'wo-precheck.sql': WO_PRECHECK_SQL,
    'wo-collector.sql': WO_COLLECTOR_SQL,
    'wo-schedule.sql': WO_SCHEDULE_SQL,
    'wo-final.sql': WO_FINAL_SQL,
}
WO_ORDER = ['wo-prelude.sql', 'wo-precheck.sql', 'wo-schedule.sql', 'wo-final.sql']
# A period change also rewrites collector_channel_state, after the collector-stop check.
WO_PERIOD_ORDER = ['wo-prelude.sql', 'wo-precheck.sql', 'wo-collector.sql', 'wo-schedule.sql', 'wo-final.sql']
RUNNER_PREFIX = {'forward': 'window-cutover', 'backward': 'window-rollback'}
_ADMISSION_WRITE = re.compile(
    r'\b(?:INSERT\s+INTO|UPDATE|DELETE\s+FROM|ALTER\s+TABLE)\s+(?:public\.)?' + ADMISSION_TABLE, re.IGNORECASE)


def assemble(direction, period_changed=False):
    """Returns {name: text} for the SQL files and the two runner files. Every file passes the
    static check, and no generated text writes to the admission table."""
    order = WO_PERIOD_ORDER if period_changed else WO_ORDER
    texts = {name: WO_SQL_FILES[name] for name in order}
    for name, text in texts.items():
        require(not gen.static_check(text, WO_ALLOWED[name]), 'static_check_' + name[:-4].replace('-', '_'))
        require(_ADMISSION_WRITE.search(text) is None, 'admission_write_generated')
    prefix = RUNNER_PREFIX[direction]
    for kind, finish, note in (
            ('dry', 'ROLLBACK;', 'ドライラン。最後の ROLLBACK で全体を破棄する。'),
            ('apply', 'COMMIT;', '注意: 承認・バックアップ・収集の停止の後のみ実行する。先に dry が成功していること。')):
        runner = gen.runner_text(order, finish, note)
        require(not gen.static_check(runner, WO_ALLOWED['runner.sql']), 'static_check_runner')
        texts[f'{prefix}-{kind}.sql'] = runner
    return texts


def transition_files(direction, plan_sha, plan, export, current_identity, target_identity, new_state,
                     enabled_count, private_count, targets_count, period=None):
    """period is None, or (old interval_micros, new interval_micros, collector state rows)."""
    pairs = [
        ('workspace_id', plan['workspace_id']),
        ('slack_team_id', plan['slack_team_id']),
        ('plan_sha', plan_sha),
        ('old_identity', current_identity),
        ('old_state_md5', export['state_md5']),
        ('new_identity', target_identity),
        ('expected_admissions', str(targets_count)),
        ('expected_private_admissions', str(private_count)),
        ('expected_targets_total', str(targets_count)),
        ('expected_enabled_targets', str(enabled_count)),
    ]
    if period is not None:
        pairs += [
            ('old_interval_micros', str(period[0])),
            ('new_interval_micros', str(period[1])),
            ('expected_collector_state_rows', str(period[2])),
        ]
    files = {
        PARAMS_CSV: gen.params_csv(pairs),
        STATE_CSV: gen.state_csv(new_state),
    }
    files.update({name: text.encode('utf-8') for name, text in assemble(direction, period is not None).items()})
    return files


# ---------------------------------------------------------------------------
# Orchestration
# ---------------------------------------------------------------------------

def make_windows(args):
    out_dir = _fresh_dir(args.out_dir)
    plan_sha = args.plan_sha256
    plan = owner.parse_json(gen.read_bytes(args.plan, plan_sha))
    planlib.validate_plan_document(plan)
    now_micros = gen.parse_ts_micros(args.now_ts)
    base_bytes = gen.read_bytes(args.base_windows, args.base_windows_sha256)
    base = owner.parse_json(base_bytes)
    validate_windows(base, plan, plan_sha, now_micros)
    changes = requested_changes(args)
    require(changes != {}, 'window_only_no_change')
    for key, value in changes.items():
        require(value != base[key], 'window_only_no_change')
    windows = copy.deepcopy(base)
    windows.update(changes)
    validate_windows(windows, plan, plan_sha, now_micros)
    check_window_only(base, windows)
    out_name = args.out_name or WINDOWS_V10_NAME
    require(re.fullmatch(r'[A-Za-z0-9][A-Za-z0-9._-]{0,99}\.json', out_name) is not None, 'out_name_invalid')
    windows_bytes = planlib.encode_document(windows)
    changed = changed_keys(base, windows)
    facts = {'plan_sha256': plan_sha, 'base_windows_sha256': args.base_windows_sha256,
             'windows_v10_sha256': hashlib.sha256(windows_bytes).hexdigest(),
             'windows_name': out_name,
             'changed_keys': changed,
             'base_values': {key: base[key] for key in changed},
             'new_values': {key: windows[key] for key in changed},
             'validated': True}
    if changed == [ONLY_CHANGED_KEY]:
        # Receipt fields of tool revision v1, kept for the existing runbooks.
        facts.update({'changed_key': ONLY_CHANGED_KEY, 'base_value': base[ONLY_CHANGED_KEY],
                      'new_value': windows[ONLY_CHANGED_KEY]})
    receipt = (json.dumps({
        'tool': TOOL_REVISION,
        'mode': 'make-windows',
        'counts': {'targets': len(windows['targets']), 'enabled_targets': sum(
            1 for w in windows['targets'] if w['enabled'])},
        'facts': facts,
    }, sort_keys=True, indent=2, ensure_ascii=True) + '\n').encode('ascii')
    owner.write_outputs(str(out_dir), {out_name: windows_bytes, MAKE_RECEIPT_NAME: receipt})
    return {'windows_sha256': hashlib.sha256(windows_bytes).hexdigest(), 'windows_name': out_name,
            'changed_keys': changed, 'base_values': facts['base_values'], 'new_values': facts['new_values'],
            'validated': True}


def requested_changes(args):
    """The changeable keys given on the command line, as {key: value}. Absent options are not changes."""
    changes = {}
    for key in CHANGEABLE_KEYS:
        value = getattr(args, key, None)
        if value is None:
            continue
        if key == 'method_minimum_intervals_ms':
            parts = [part.strip() for part in value.split(',')]
            require(len(parts) == len(planlib.METHOD_NAMES) and all(re.fullmatch(r'[0-9]{1,10}', p) for p in parts),
                    'method_intervals_invalid')
            value = [int(part) for part in parts]
        else:
            require(type(value) is int, 'pacing_value_invalid')
        changes[key] = value
    return changes


def transition(args, direction):
    out_dir = _fresh_dir(args.out_dir)
    plan_sha = args.plan_sha256
    plan = owner.parse_json(gen.read_bytes(args.plan, plan_sha))
    planlib.validate_plan_document(plan)
    now_micros = gen.parse_ts_micros(args.now_ts)
    current_bytes = gen.read_bytes(args.current_windows, args.current_windows_sha256)
    target_bytes = gen.read_bytes(args.target_windows, args.target_windows_sha256)
    current = owner.parse_json(current_bytes)
    target = owner.parse_json(target_bytes)
    validate_windows(current, plan, plan_sha, now_micros)
    validate_windows(target, plan, plan_sha, now_micros)
    check_window_only(current, target)
    period_changed = current[PERIOD_KEY] != target[PERIOD_KEY]
    state_rows = args.collector_state_rows
    if period_changed:
        require(type(state_rows) is int and 1 <= state_rows <= len(plan['targets']),
                'collector_state_rows_invalid')
    else:
        require(state_rows is None, 'collector_state_rows_without_period_change')
    export = gen.load_export(args.schedule_export, args.schedule_export_sha256)
    require(export['source_team_id'] == plan['slack_team_id'], 'export_team_mismatch')
    current_identity = gen.schedule_identity(plan, current)
    require(current_identity == export['schedule_sha256'], 'replica_identity_mismatch_with_export')
    target_identity = gen.schedule_identity(plan, target)
    require(target_identity != current_identity, 'identity_unchanged')
    new_state = gen.carry_state(export['state_json'], plan, plan, target_identity, current_identity)
    moved = 0
    if period_changed:
        moved = regrid_idle_lanes(new_state, plan, target, now_micros)
        require(carry_except_idle_next_due(export['state_json'], new_state), 'state_carry_changed')
        gen.validate_state(new_state, [t['channel_id'] for t in gen.sorted_plan_targets(plan)], target_identity)
    else:
        require(strip_identity(new_state) == strip_identity(export['state_json']), 'state_carry_changed')
    require(new_state['identity'] == target_identity, 'state_identity_not_replaced')

    targets_count = len(plan['targets'])
    private_count = sum(1 for t in plan['targets'] if t.get('channel_kind') == gen.PRIVATE_KIND)
    enabled_count = sum(1 for w in current['targets'] if w['enabled'])
    period = None
    if period_changed:
        period = (current[PERIOD_KEY] * 1_000_000, target[PERIOD_KEY] * 1_000_000, state_rows)
    files = transition_files(direction, plan_sha, plan, export, current_identity, target_identity, new_state,
                             enabled_count, private_count, targets_count, period)
    counts = {'targets': targets_count, 'private_targets': private_count, 'enabled_targets': enabled_count,
              'lane_records_carried': 2 * targets_count}
    counts.update(lane_counts(new_state))
    if period_changed:
        counts.update({'lanes_regridded': moved, 'collector_state_rows': state_rows})
    changed = changed_keys(current, target)
    carried = {'state_carried_except_identity': True}
    if period_changed:
        carried = {'state_carried_except_identity_and_idle_next_due': True}
    receipt = {
        'tool': TOOL_REVISION,
        'mode': direction,
        'counts': counts,
        'facts': {
            'plan_sha256': plan_sha,
            'current_windows_sha256': args.current_windows_sha256,
            'target_windows_sha256': args.target_windows_sha256,
            'current_identity_sha256': current_identity,
            'target_identity_sha256': target_identity,
            'changed_keys': changed,
            'current_pacing': pacing_values(current),
            'target_pacing': pacing_values(target),
            # Receipt fields of tool revision v1, kept for the existing runbooks.
            'changed_key': ','.join(changed),
            'current_minimum_turn_gap_seconds': current[ONLY_CHANGED_KEY],
            'target_minimum_turn_gap_seconds': target[ONLY_CHANGED_KEY],
            'identity_replica_matches_export': True,
            **carried,
            'current_interval_seconds': current[PERIOD_KEY],
            'target_interval_seconds': target[PERIOD_KEY],
            'admission_write_statements': 0,
            'static_checks_passed': True,
        },
    }
    files[RECEIPT_NAME] = (json.dumps(receipt, sort_keys=True, indent=2, ensure_ascii=True) + '\n').encode('ascii')
    owner.write_outputs(str(out_dir), files)
    result_counts = {'targets': targets_count, 'private_targets': private_count,
                     'enabled_targets': enabled_count}
    if period_changed:
        result_counts.update({'lanes_regridded': moved, 'collector_state_rows': state_rows})
    return {'counts': result_counts,
            'validation': {'identity_replica_matches_export': True, **carried,
                           'static_checks': True, 'admission_write_statements': 0},
            'target_identity_sha256': target_identity}


def build_parser():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    sub = parser.add_subparsers(dest='mode', required=True)

    make = sub.add_parser('make-windows', help='write the next windows document (only the given keys change)')
    make.add_argument('--out-dir', required=True)
    make.add_argument('--plan', required=True)
    make.add_argument('--plan-sha256', required=True)
    make.add_argument('--base-windows', required=True)
    make.add_argument('--base-windows-sha256', required=True)
    make.add_argument('--interval-seconds', type=int, dest='interval_seconds', help='172800 or 14400')
    make.add_argument('--minimum-turn-gap-seconds', type=int, dest='minimum_turn_gap_seconds')
    make.add_argument('--continuation-gap-seconds', type=int, dest='continuation_gap_seconds')
    make.add_argument('--round-interval-seconds', type=int, dest='round_interval_seconds')
    make.add_argument('--turn-timeout-seconds', type=int, dest='turn_timeout_seconds')
    make.add_argument('--max-turns-per-round', type=int, dest='max_turns_per_round')
    make.add_argument('--page-requests-per-turn', type=int, dest='page_requests_per_turn')
    make.add_argument('--method-minimum-intervals-ms', dest='method_minimum_intervals_ms',
                      help='8 comma-separated values in SlackMethod::ALL order')
    make.add_argument('--out-name', help='file name of the written windows document (default: %s)' % WINDOWS_V10_NAME)
    make.add_argument('--now-ts', required=True)

    for name, help_text in (('forward', 'current windows -> target windows (cutover files)'),
                            ('backward', 'current windows -> target windows (rollback files)')):
        part = sub.add_parser(name, help=help_text)
        part.add_argument('--out-dir', required=True)
        part.add_argument('--plan', required=True)
        part.add_argument('--plan-sha256', required=True)
        part.add_argument('--current-windows', required=True)
        part.add_argument('--current-windows-sha256', required=True)
        part.add_argument('--target-windows', required=True)
        part.add_argument('--target-windows-sha256', required=True)
        part.add_argument('--schedule-export', required=True)
        part.add_argument('--schedule-export-sha256', required=True)
        part.add_argument('--collector-state-rows', type=int, dest='collector_state_rows',
                          help='period change only: number of collector_channel_state rows with a state')
        part.add_argument('--now-ts', required=True)
    return parser


def main(argv=None):
    args = build_parser().parse_args(argv)
    try:
        if args.mode == 'make-windows':
            result = make_windows(args)
        else:
            result = transition(args, args.mode)
    except (gen.Rejected, owner.Rejected, planlib.Rejected) as error:
        print(f'window-only migration rejected: {error.args[0]}', file=sys.stderr)
        return 2
    except (OSError, ValueError, TypeError, KeyError, OverflowError, RecursionError, AttributeError):
        print('window-only migration rejected: input_or_filesystem', file=sys.stderr)
        return 2
    print(json.dumps(result, sort_keys=True))
    return 0


if __name__ == '__main__':
    sys.exit(main())
