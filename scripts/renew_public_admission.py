#!/usr/bin/env python3
"""Offline generator for owner SQL that renews public collection admissions (dry-run first).

Standard library only. No Slack, database, psql, SSH, WSL, Cargo or network access. This tool
writes files and never runs them. Execution is a later, separate step after user approval and a
backup, and must start with the dry-run file.

A renewal sets a new checked_at and fresh_until on EXISTING admission rows. It never inserts,
deletes, or changes a binding column (workspace, channel, team, Slack channel, mapping evidence,
plan SHA-256) or the ordinary_public / collector_member flags. Migration 0018 has one row per
target (PRIMARY KEY (workspace_id, channel_id)), so a renewal cannot append a history row; its
guard blocks binding changes and DELETE, which leaves UPDATE(checked_at, fresh_until) as the only
renewal path.

Inputs (each pinned by SHA-256; absolute paths outside this repository):
  --plan / --plan-sha256         PublicCollectionPlan v1 (binding values)
  --targets / --targets-sha256   {"slack_channel_ids": [...]} admissions to renew (1..512)
  --facts / --facts-sha256       {version: 1, collection_plan_sha256, channels: {"C...":
                                 {ordinary_public: true, collector_member: true}}}; attests the
                                 flags as of --checked-at
  --checked-at                   RFC3339 UTC. Default: now (whole seconds). Not in the future,
                                 and at most 6 hours old (2026-10-15 one-off approval; was 1 hour).
  --fresh-until                  RFC3339 UTC. Default: now + 7 days. More than 1 hour away and at
                                 most 7 days from now.
  --out-dir                      existing owner-0700 absolute directory outside the repository

Outputs (fresh files only, mode 0600): stage_renewals.csv, renewal-body.sql, renewal-verify.sql,
renewal-dry.sql, renewal-apply.sql, renewal-receipt.safe.json

The stage_renewals.csv file holds binding IDs and times, and the SQL files contain no values. CSV
data is read only through \\copy with a fixed relative name (stage_renewals.csv); the runner runs
psql from the output directory so the name resolves there. Never print or paste the generated files.
"""
import argparse
import datetime
import importlib.util
import json
from pathlib import Path
import re
import sys

REPO_ROOT = Path(__file__).resolve().parents[1]
GENERATOR = Path(__file__).resolve().with_name('generate_owner_channel_sql.py')
TOOL_REVISION = 'renew-public-admission-v1'
RECEIPT_NAME = 'renewal-receipt.safe.json'
CSV_NAME = 'stage_renewals.csv'
RENEWAL_FACTS_KEYS = {'version', 'collection_plan_sha256', 'channels'}
MAX_CHECK_AGE = datetime.timedelta(hours=6)  # 2026-10-15 one-off approval: 6h instead of 1h
MIN_REMAINING = datetime.timedelta(hours=1)
CSV_HEADER = ['workspace_id', 'channel_id', 'slack_team_id', 'slack_channel_id', 'mapping_evidence_hash',
              'collection_plan_sha256', 'channel_kind', 'ordinary_public', 'collector_member',
              'checked_at', 'fresh_until']
BOUNDARY_COUNTS = ('channels', 'collection_targets', 'memberships', 'membership_sync_state',
                   'channel_grants', 'workspace_directory_targets', 'sessions')

_RENEWAL_FORBIDDEN = re.compile(
    r'\b(DELETE|TRUNCATE|DROP|ALTER|GRANT|REVOKE|INSERT|VALUES|CREATE\s+ROLE|SET\s+ROLE|DO\s+UPDATE)\b'
    r'|\bCOPY\s+\S+\s+TO\b|\\copy\s+\S+\s+TO\b',
    re.IGNORECASE,
)
_RENEWAL_COPY_LINE = re.compile(r"\\copy stage_renewals FROM 'stage_renewals\.csv' CSV HEADER")
_RENEWAL_UPDATE = re.compile(
    r'UPDATE public_collection_target_admissions AS p\s+'
    r'SET checked_at = s\.checked_at, fresh_until = s\.fresh_until\s+'
    r'FROM stage_renewals AS s\s+'
    r'WHERE p\.workspace_id = s\.workspace_id AND p\.channel_id = s\.channel_id;'
)
_SET_TARGET = re.compile(r'\bSET\s+(?!LOCAL\b)(\w+)\s*=')
_PSQL_VAR = re.compile(r":'([a-z_][a-z0-9_]*)'")


def _load_generator():
    spec = importlib.util.spec_from_file_location('generate_owner_channel_sql', GENERATOR)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


gen = _load_generator()
require = gen.require
Rejected = gen.Rejected

# Shared digest expressions. The body records them before the UPDATE and the verify compares after.
_ROW_BINDING = ("concat_ws('|', p.workspace_id, p.channel_id, p.slack_team_id, p.slack_channel_id, "
                "p.mapping_evidence_hash, p.collection_plan_sha256, p.channel_kind, p.ordinary_public, "
                "p.collector_member)")
_ROW_ALL = ("concat_ws('|', p.workspace_id, p.channel_id, p.slack_team_id, p.slack_channel_id, "
            "p.mapping_evidence_hash, p.collection_plan_sha256, p.channel_kind, p.ordinary_public, "
            "p.collector_member, p.checked_at, p.fresh_until)")
_NOT_RENEWED = ("WHERE NOT EXISTS (SELECT 1 FROM stage_renewals AS s "
                "WHERE s.workspace_id = p.workspace_id AND s.channel_id = p.channel_id)")

# ---------------------------------------------------------------------------
# Static SQL text. No value is interpolated into any of these strings.
# ---------------------------------------------------------------------------

RENEWAL_BODY_SQL = r'''-- 生成物: 公開チャンネルの取込許可（admission）の期限延長（静的SQL）。
-- 変更するのは checked_at と fresh_until だけ。binding（workspace / channel / team / Slack channel /
-- mapping evidence / plan SHA-256）と ordinary_public / collector_member は変えない。
-- 単独では実行しない。renewal-dry.sql / renewal-apply.sql から \i で読む。
-- CSVは出力ディレクトリから相対パス（固定名 stage_renewals.csv）で読む。psql変数は adm_ だけ使う。

CREATE TEMP TABLE stage_renewals (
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

\copy stage_renewals FROM 'stage_renewals.csv' CSV HEADER

-- 更新前の件数と、binding・フラグ・時刻のダイジェスト。verify.sql が更新後と比べる。
SELECT
    (SELECT count(*) FROM public_collection_target_admissions) AS admissions,
    (SELECT count(*) FROM channels) AS channels,
    (SELECT count(*) FROM collection_targets) AS collection_targets,
    (SELECT count(*) FROM memberships) AS memberships,
    (SELECT count(*) FROM membership_sync_state) AS membership_sync_state,
    (SELECT count(*) FROM channel_grants) AS channel_grants,
    (SELECT count(*) FROM workspace_directory_targets) AS workspace_directory_targets,
    (SELECT count(*) FROM sessions) AS sessions,
    (SELECT coalesce(md5(string_agg(BINDING_EXPR, ';' ORDER BY p.workspace_id, p.channel_id)), '')
       FROM public_collection_target_admissions AS p) AS binding_digest,
    (SELECT coalesce(md5(string_agg(ALL_EXPR, ';' ORDER BY p.workspace_id, p.channel_id)), '')
       FROM public_collection_target_admissions AS p NOT_RENEWED_EXPR) AS others_digest
\gset adm_

CREATE TEMP TABLE adm_snapshot AS
SELECT
    :'adm_admissions'::bigint AS admissions,
    :'adm_channels'::bigint AS channels,
    :'adm_collection_targets'::bigint AS collection_targets,
    :'adm_memberships'::bigint AS memberships,
    :'adm_membership_sync_state'::bigint AS membership_sync_state,
    :'adm_channel_grants'::bigint AS channel_grants,
    :'adm_workspace_directory_targets'::bigint AS workspace_directory_targets,
    :'adm_sessions'::bigint AS sessions,
    :'adm_binding_digest'::text AS binding_digest,
    :'adm_others_digest'::text AS others_digest;

-- 事前検査（不一致は中止）。既存行の現在値と比べ、更新は新しい checked_at かつ新しい fresh_until の場合だけ。
DO $$
BEGIN
    IF (SELECT count(*) FROM stage_renewals) = 0 THEN
        RAISE EXCEPTION 'precheck_renewal_empty';
    END IF;
    IF (SELECT count(*) FROM stage_renewals) <> (SELECT count(DISTINCT channel_id) FROM stage_renewals) THEN
        RAISE EXCEPTION 'precheck_renewal_duplicate';
    END IF;
    IF EXISTS (SELECT 1 FROM stage_renewals WHERE NOT ordinary_public OR NOT collector_member) THEN
        RAISE EXCEPTION 'precheck_renewal_flags';
    END IF;
    IF EXISTS (
        SELECT 1 FROM stage_renewals
        WHERE checked_at > clock_timestamp()
           OR fresh_until <= clock_timestamp()
           OR fresh_until <= checked_at
           OR fresh_until - clock_timestamp() > interval '7 days'
    ) THEN
        RAISE EXCEPTION 'precheck_renewal_freshness';
    END IF;
    IF EXISTS (
        SELECT 1 FROM stage_renewals AS s
        WHERE NOT EXISTS (
            SELECT 1 FROM public_collection_target_admissions AS p
            JOIN workspaces AS w ON w.id = p.workspace_id
            JOIN channels AS c ON c.workspace_id = p.workspace_id AND c.id = p.channel_id
            JOIN collection_targets AS t ON t.workspace_id = p.workspace_id AND t.channel_id = p.channel_id
            WHERE p.workspace_id = s.workspace_id
              AND p.channel_id = s.channel_id
              AND (p.slack_team_id, p.slack_channel_id, p.mapping_evidence_hash, p.collection_plan_sha256,
                   p.channel_kind)
                  = (s.slack_team_id, s.slack_channel_id, s.mapping_evidence_hash, s.collection_plan_sha256,
                     s.channel_kind)
              AND w.slack_team_id = s.slack_team_id
              AND c.slack_channel_id = s.slack_channel_id
              AND c.kind = p.channel_kind
              AND public.channel_kind_admitted(c.workspace_id, c.kind)
              AND t.approved_scope = 'messages'
              AND p.ordinary_public
              AND p.collector_member
        )
    ) THEN
        RAISE EXCEPTION 'precheck_renewal_binding';
    END IF;
    IF EXISTS (
        SELECT 1 FROM stage_renewals AS s
        JOIN public_collection_target_admissions AS p
            ON p.workspace_id = s.workspace_id AND p.channel_id = s.channel_id
        WHERE s.checked_at <= p.checked_at OR s.fresh_until <= p.fresh_until
    ) THEN
        RAISE EXCEPTION 'precheck_renewal_not_newer';
    END IF;
END
$$;

-- 更新本体。binding 列とフラグ列は SET に含めない。
DO $$
DECLARE
    updated bigint;
BEGIN
    UPDATE public_collection_target_admissions AS p
    SET checked_at = s.checked_at, fresh_until = s.fresh_until
    FROM stage_renewals AS s
    WHERE p.workspace_id = s.workspace_id AND p.channel_id = s.channel_id;
    GET DIAGNOSTICS updated = ROW_COUNT;
    IF updated <> (SELECT count(*) FROM stage_renewals) THEN
        RAISE EXCEPTION 'renewal_update_count';
    END IF;
END
$$;
'''.replace('BINDING_EXPR', _ROW_BINDING).replace('ALL_EXPR', _ROW_ALL).replace(
    'NOT_RENEWED_EXPR', ' ' + _NOT_RENEWED)

RENEWAL_VERIFY_SQL = r'''-- 生成物: 期限延長後の検証（静的SQL）。renewal-body.sql の直後に \i で読む。不一致は RAISE EXCEPTION で中止する。
DO $$
DECLARE
    matched_count bigint;
    binding_now text;
    others_now text;
BEGIN
    SELECT count(*) INTO matched_count
    FROM stage_renewals AS s
    JOIN public_collection_target_admissions AS p
        ON p.workspace_id = s.workspace_id AND p.channel_id = s.channel_id
    WHERE (p.slack_team_id, p.slack_channel_id, p.mapping_evidence_hash, p.collection_plan_sha256,
           p.channel_kind, p.ordinary_public, p.collector_member, p.checked_at, p.fresh_until)
        = (s.slack_team_id, s.slack_channel_id, s.mapping_evidence_hash, s.collection_plan_sha256,
           s.channel_kind, s.ordinary_public, s.collector_member, s.checked_at, s.fresh_until);
    IF matched_count <> (SELECT count(*) FROM stage_renewals) THEN
        RAISE EXCEPTION 'verify_renewal_values';
    END IF;
    IF (SELECT count(*) FROM public_collection_target_admissions) <> (SELECT admissions FROM adm_snapshot) THEN
        RAISE EXCEPTION 'verify_renewal_admission_count';
    END IF;
    SELECT coalesce(md5(string_agg(BINDING_EXPR, ';' ORDER BY p.workspace_id, p.channel_id)), '')
    INTO binding_now
    FROM public_collection_target_admissions AS p;
    IF binding_now IS DISTINCT FROM (SELECT binding_digest FROM adm_snapshot) THEN
        RAISE EXCEPTION 'verify_renewal_binding_changed';
    END IF;
    SELECT coalesce(md5(string_agg(ALL_EXPR, ';' ORDER BY p.workspace_id, p.channel_id)), '')
    INTO others_now
    FROM public_collection_target_admissions AS p NOT_RENEWED_EXPR;
    IF others_now IS DISTINCT FROM (SELECT others_digest FROM adm_snapshot) THEN
        RAISE EXCEPTION 'verify_renewal_other_rows_changed';
    END IF;
    IF (SELECT count(*) FROM channels) <> (SELECT channels FROM adm_snapshot) THEN
        RAISE EXCEPTION 'verify_boundary_channels';
    END IF;
    IF (SELECT count(*) FROM collection_targets) <> (SELECT collection_targets FROM adm_snapshot) THEN
        RAISE EXCEPTION 'verify_boundary_collection_targets';
    END IF;
    IF (SELECT count(*) FROM memberships) <> (SELECT memberships FROM adm_snapshot) THEN
        RAISE EXCEPTION 'verify_boundary_memberships';
    END IF;
    IF (SELECT count(*) FROM membership_sync_state) <> (SELECT membership_sync_state FROM adm_snapshot) THEN
        RAISE EXCEPTION 'verify_boundary_membership_sync_state';
    END IF;
    IF (SELECT count(*) FROM channel_grants) <> (SELECT channel_grants FROM adm_snapshot) THEN
        RAISE EXCEPTION 'verify_boundary_channel_grants';
    END IF;
    IF (SELECT count(*) FROM workspace_directory_targets)
       <> (SELECT workspace_directory_targets FROM adm_snapshot) THEN
        RAISE EXCEPTION 'verify_boundary_directory_targets';
    END IF;
    IF (SELECT count(*) FROM sessions) <> (SELECT sessions FROM adm_snapshot) THEN
        RAISE EXCEPTION 'verify_boundary_sessions';
    END IF;
END
$$;
'''.replace('BINDING_EXPR', _ROW_BINDING).replace('ALL_EXPR', _ROW_ALL).replace(
    'NOT_RENEWED_EXPR', ' ' + _NOT_RENEWED)

RENEWAL_WARNING = (
    '-- 注意: 承認・バックアップ後にだけ実行する。admission の有効期限が切れる前に行う。\n'
    '-- 失効済みの行は本SQLで延長できない（事前検査で拒否する）。\n'
)

RENEWAL_DRY_SQL = RENEWAL_WARNING + r'''\set ON_ERROR_STOP on
-- 検査実行。読み込みファイルは相対パスなので、必ずこのファイルのあるディレクトリで実行する。
-- 最後の ROLLBACK で期限延長を破棄する。
BEGIN;
SET LOCAL lock_timeout = '5s';
SET LOCAL statement_timeout = '60s';
\i renewal-body.sql
\i renewal-verify.sql
ROLLBACK;
'''

RENEWAL_APPLY_SQL = RENEWAL_WARNING + r'''\set ON_ERROR_STOP on
-- 注意: 先に renewal-dry.sql が成功していること。読み込みファイルは相対パスなので、必ずこのファイルのあるディレクトリで実行する。
BEGIN;
SET LOCAL lock_timeout = '5s';
SET LOCAL statement_timeout = '60s';
\i renewal-body.sql
\i renewal-verify.sql
COMMIT;
'''


def renewal_static_violations(name, text):
    """Return rule names broken by one generated renewal SQL file. Empty list means it passes."""
    problems = []
    if _RENEWAL_FORBIDDEN.search(text):
        problems.append('forbidden_statement')
    if gen._CONNECTION_OR_SECRET.search(text):
        problems.append('connection_or_secret_text')
    if gen._LITERAL_UUID.search(text) or gen._LITERAL_SLACK_ID.search(text):
        problems.append('literal_identifier')
    for variable in _PSQL_VAR.findall(text):
        if not variable.startswith('adm_'):
            problems.append('unknown_psql_variable')
    for line in text.splitlines():
        if line.startswith('\\copy') and not _RENEWAL_COPY_LINE.fullmatch(line):
            problems.append('unexpected_copy_line')
    if name in ('renewal-body.sql', 'renewal-verify.sql'):
        if re.search(r'^\s*(BEGIN|COMMIT|ROLLBACK)\s*;', text, re.IGNORECASE | re.MULTILINE):
            problems.append('transaction_control_outside_runner')
    if name == 'renewal-body.sql':
        if len(re.findall(r'\bUPDATE\b', text)) != 1 or len(_RENEWAL_UPDATE.findall(text)) != 1:
            problems.append('update_shape')
        for target in _SET_TARGET.findall(text):
            if target != 'checked_at':
                problems.append('update_binding_or_flag_column')
                break
    if name == 'renewal-verify.sql' and re.search(r'\bUPDATE\b', text):
        problems.append('forbidden_statement')
    lines = [line.strip() for line in text.splitlines() if line.strip() and not line.strip().startswith('--')]
    if name == 'renewal-dry.sql':
        if re.search(r'\bCOMMIT\b', text, re.IGNORECASE) or lines[-1] != 'ROLLBACK;':
            problems.append('dry_transaction_shape')
    elif name == 'renewal-apply.sql':
        if lines[-1] != 'COMMIT;' or re.search(r'\bROLLBACK\b', text, re.IGNORECASE):
            problems.append('apply_transaction_shape')
    return problems


def parse_renewal_facts(data, plan_sha, selected):
    doc = gen.parse_json(data)
    require(type(doc) is dict and set(doc) == RENEWAL_FACTS_KEYS, 'renewal_facts_fields')
    require(type(doc['version']) is int and doc['version'] == gen.ADMISSION_FACTS_VERSION, 'renewal_facts_version')
    require(doc['collection_plan_sha256'] == plan_sha, 'renewal_plan_sha_mismatch')
    channels = doc['channels']
    require(type(channels) is dict and set(channels) == set(selected), 'renewal_facts_channel_set_mismatch')
    for slack_id in selected:
        entry = channels[slack_id]
        require(type(entry) is dict and set(entry) == gen.ADMISSION_CHANNEL_KEYS, 'renewal_facts_channel_fields')
        require(type(entry['ordinary_public']) is bool and type(entry['collector_member']) is bool,
                'renewal_facts_flag_invalid')
        require(entry['ordinary_public'] is True, 'renewal_not_ordinary_public')
        require(entry['collector_member'] is True, 'renewal_not_collector_member')


def generate(args, now=None):
    now = now or datetime.datetime.now(datetime.timezone.utc)
    gen.check_output_directory(args.out_dir)
    checked_at = (gen.parse_utc(args.checked_at, 'renewal_checked_at_invalid')
                  if args.checked_at is not None else now.replace(microsecond=0))
    fresh_until = (gen.parse_utc(args.fresh_until, 'renewal_fresh_until_invalid')
                   if args.fresh_until is not None else now.replace(microsecond=0) + gen.ADMISSION_MAX_VALIDITY)
    require(checked_at <= now, 'renewal_checked_at_in_future')
    require(now - checked_at <= MAX_CHECK_AGE, 'renewal_checked_at_too_old')
    require(fresh_until > checked_at, 'renewal_fresh_until_invalid')
    require(fresh_until - now >= MIN_REMAINING, 'renewal_fresh_until_too_soon')
    require(fresh_until - now <= gen.ADMISSION_MAX_VALIDITY, 'renewal_fresh_until_too_long')
    checked_text = gen.format_utc(checked_at)
    fresh_text = gen.format_utc(fresh_until)

    plan_sha = args.plan_sha256
    gen.require(gen.is_hex64(plan_sha), 'input_sha256_invalid')
    plan_doc = gen.parse_json(gen.read_pinned_input(args.plan, plan_sha))
    plan_targets = gen.validate_plan_document(plan_doc)
    workspace_id = plan_doc['workspace_id']
    team = plan_doc['slack_team_id']
    plan_by_slack = {target['slack_channel_id']: target for target in plan_targets}

    targets = gen.load_id_list(gen.read_pinned_input(args.targets, args.targets_sha256), 'targets', 1)
    require(set(targets) <= set(plan_by_slack), 'renewal_target_outside_plan')
    parse_renewal_facts(gen.read_pinned_input(args.facts, args.facts_sha256), plan_sha, targets)

    rows = [
        gen.admission_row_from_plan(plan_by_slack[slack_id], workspace_id, team, plan_sha,
                                    checked_text, fresh_text)
        for slack_id in targets
    ]
    outputs = {
        CSV_NAME: gen.csv_bytes(CSV_HEADER, rows),
        'renewal-body.sql': RENEWAL_BODY_SQL.encode('utf-8'),
        'renewal-verify.sql': RENEWAL_VERIFY_SQL.encode('utf-8'),
        'renewal-dry.sql': RENEWAL_DRY_SQL.encode('utf-8'),
        'renewal-apply.sql': RENEWAL_APPLY_SQL.encode('utf-8'),
    }
    # Read the generated CSV back and compare with the rows that were intended.
    require(gen.csv_rows(outputs[CSV_NAME]) == [CSV_HEADER] + rows, 'csv_readback_mismatch')
    for name, data in outputs.items():
        if name.endswith('.sql'):
            require(not renewal_static_violations(name, data.decode('utf-8')), 'generated_sql_static_check')

    output_hashes = {name: gen.sha256_hex(data) for name, data in sorted(outputs.items())}
    receipt = {
        'schema': 'public-admission-renewal-receipt-safe-v1',
        'tool_revision': TOOL_REVISION,
        'generated_at_utc': now.strftime('%Y-%m-%dT%H:%M:%SZ'),
        'checked_at_utc': checked_text,
        'fresh_until_utc': fresh_text,
        'execution': {
            'sql_executed_by_tool': False,
            'dry_run_file': 'renewal-dry.sql',
            'apply_file': 'renewal-apply.sql',
            'dry_run_before_apply': True,
            'approval_required_before_apply': True,
        },
        'input_sha256': {
            'plan': plan_sha,
            'targets': args.targets_sha256,
            'facts': args.facts_sha256,
        },
        'counts': {
            'targets': len(targets),
            'renewal_rows': len(rows),
        },
        'changed_columns': ['checked_at', 'fresh_until'],
        'outputs_sha256': output_hashes,
        'validation': {
            'inputs_sha256': 'passed',
            'plan': 'passed',
            'facts': 'passed',
            'csv_readback': 'passed',
            'sql_static': 'passed',
            'readback': 'passed',
            'sql_execution': 'not_run',
            'database_precheck': 'not_run',
        },
    }
    outputs[RECEIPT_NAME] = gen.encode_document(receipt)
    gen.write_outputs(args.out_dir, outputs)
    return receipt


def build_parser():
    parser = argparse.ArgumentParser(
        description=__doc__,
        formatter_class=argparse.RawDescriptionHelpFormatter,
        epilog='Pinned inputs: every file path is absolute and paired with its SHA-256. '
               'Paths inside this repository are rejected. Run renewal-dry.sql before renewal-apply.sql.',
    )
    parser.add_argument('--plan', required=True)
    parser.add_argument('--plan-sha256', required=True)
    parser.add_argument('--targets', required=True)
    parser.add_argument('--targets-sha256', required=True)
    parser.add_argument('--facts', required=True)
    parser.add_argument('--facts-sha256', required=True)
    parser.add_argument('--checked-at', default=None, help='RFC3339 UTC; default now')
    parser.add_argument('--fresh-until', default=None, help='RFC3339 UTC; default now + 7 days')
    parser.add_argument('--out-dir', required=True,
                        help='existing owner-0700 absolute directory outside the repository')
    return parser


def main(argv=None):
    args = build_parser().parse_args(argv)
    try:
        receipt = generate(args)
    except Rejected as error:
        print(f'public admission renewal rejected: {error.args[0]}', file=sys.stderr)
        return 2
    except (OSError, ValueError, TypeError, KeyError, OverflowError, RecursionError):
        print('public admission renewal rejected: input_or_filesystem', file=sys.stderr)
        return 2
    print(json.dumps({
        'counts': receipt['counts'],
        'validation': receipt['validation'],
    }, sort_keys=True))
    return 0


if __name__ == '__main__':
    sys.exit(main())
