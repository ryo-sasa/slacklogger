#!/usr/bin/env python3
"""Offline generator for owner SQL that moves EXISTING membership_sync_state rows to the 48h/72h windows.

Standard library only. No Slack, database, psql, SSH, WSL, Cargo or network access. This tool
writes files and never runs them. Execution is a later, separate step after user approval, a
backup and migration 0020; it starts with the dry-run file (ROLLBACK), then the apply file (COMMIT).

What it changes (UPDATE of existing rows only; never INSERT or DELETE):
  membership_sync_state.freshness_seconds / interval_seconds -> the two bound values below,
  and, so that the table CHECK on a claim (fresh_until = observed_at + freshness) stays valid:
  run_id / observed_at / fresh_until / lease_expires_at -> NULL, fence -> fence + 1, and
  next_attempt_at -> clock_timestamp() for enabled, non-blocked rows (the first wave).
It never touches memberships, workspace_directory_*, scope columns, failure history or the
last_completed_* markers. Rows already at the target values are left untouched, so a second run
changes nothing.

The directory (workspace_directory_state) is NOT edited here: the directory worker writes its own
configured values on its next reconcile. The body refuses to run while a directory row of a
workspace with membership rows has freshness < membership freshness + directory interval + 12h, so
the directory must be switched first. It also refuses while any claim lease is live (stop the
membership worker first) and when migration 0020 is not applied.

Values: the two settings are bound as psql variables (mfr_freshness, mfr_interval), set by a
\\set line in the dry-run and apply files and used only as :'name'::integer. The body, verify and
check files contain no value. No \\copy and no CSV are used.

Parameters:
  --membership-freshness   seconds, 60..604800, default 259200 (72h)
  --membership-interval    seconds, 1..604800, interval < freshness, default 172800 (48h)
  --out-dir                existing owner-0700 absolute directory outside the repository

Outputs (fresh files only, mode 0600): membership-freshness-body.sql, membership-freshness-verify.sql,
membership-freshness-dry.sql, membership-freshness-apply.sql, membership-freshness-check.sql,
membership-freshness-receipt.safe.json. Run psql from the output directory (relative \\i paths).
"""
import argparse
import importlib.util
import json
from pathlib import Path
import re
import sys

REPO_ROOT = Path(__file__).resolve().parents[1]
GENERATOR = Path(__file__).resolve().with_name('generate_owner_channel_sql.py')
TOOL_REVISION = 'migrate-membership-freshness-v1'
RECEIPT_NAME = 'membership-freshness-receipt.safe.json'
DEFAULT_FRESHNESS = 259200
DEFAULT_INTERVAL = 172800
MAX_SECONDS = 604800
MIN_FRESHNESS = 60
VARIABLES = ('mfr_freshness', 'mfr_interval')
# Columns the single UPDATE may assign. Scope, revision, enabled, blocked, failure and
# last_completed_* columns are never assigned.
ALLOWED_SET_COLUMNS = {'freshness_seconds', 'interval_seconds', 'fence', 'run_id', 'observed_at',
                       'fresh_until', 'lease_expires_at', 'next_attempt_at'}
CHANGED_COLUMNS = sorted(ALLOWED_SET_COLUMNS)
# Same list as a SQL text array, for jsonb "- text[]" retained-column digests.
_CHANGED_ARRAY = "ARRAY[" + ", ".join("'%s'" % c for c in CHANGED_COLUMNS) + "]"

_FORBIDDEN = re.compile(
    r'\b(DELETE|TRUNCATE|DROP|ALTER|GRANT|REVOKE|INSERT|VALUES|CREATE\s+ROLE|SET\s+ROLE|DO\s+UPDATE)\b'
    r'|\bCOPY\b|\\copy\b|\\!|\\o\b|\\write',
    re.IGNORECASE,
)
_SET_LINE = re.compile(r'\\set (mfr_freshness|mfr_interval) (\d+)')
_PSQL_VAR = re.compile(r":'([a-z_][a-z0-9_]*)'|(?<!:):([a-z_][a-z0-9_]*)")
_ALLOWED_VAR = re.compile(r'mfr_(freshness|interval)|check_(values_ok|claims_ok)')
_ASSIGN = re.compile(r'(?<![\w.])(\w+)\s*=(?!=)')


def _load_generator():
    spec = importlib.util.spec_from_file_location('generate_owner_channel_sql', GENERATOR)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


gen = _load_generator()
require = gen.require
Rejected = gen.Rejected

_MEMBERSHIP_DIGEST = ("SELECT md5(coalesce(string_agg(md5(to_jsonb(m)::text), ';' "
                      "ORDER BY m.workspace_id, m.channel_id, m.slack_user_id), '')) FROM memberships AS m")
_DIRECTORY_DIGEST = ("SELECT md5(coalesce(string_agg(md5(to_jsonb(d)::text), ';' "
                     "ORDER BY d.workspace_id), '')) FROM workspace_directory_state AS d")
_ACCOUNTS_DIGEST = ("SELECT md5(coalesce(string_agg(md5(to_jsonb(a)::text), ';' "
                    "ORDER BY a.workspace_id, a.slack_user_id), '')) FROM workspace_directory_accounts AS a")

# ---------------------------------------------------------------------------
# Static SQL text. No setting value is interpolated into any of these strings.
# ---------------------------------------------------------------------------

BODY_SQL = r'''-- 生成物: 参加情報（membership_sync_state）の既存行を 周期・有効期間 の新しい値へ移す（静的SQL）。
-- 変更するのは freshness_seconds / interval_seconds と、claim解除のための run_id / observed_at /
-- fresh_until / lease_expires_at / fence / next_attempt_at だけ。memberships と directory は変えない。
-- 単独では実行しない。membership-freshness-dry.sql / -apply.sql から \i で読む。
-- 値は psql 変数 mfr_freshness / mfr_interval（dry / apply ファイルの \set）を引用付きで束縛して使う。

CREATE TEMP TABLE mfr_params AS
SELECT :'mfr_freshness'::integer AS freshness_seconds, :'mfr_interval'::integer AS interval_seconds;

-- 事前検査（不一致は中止）。
DO $$
BEGIN
    IF (SELECT count(*) FROM mfr_params) <> 1 THEN
        RAISE EXCEPTION 'precheck_params';
    END IF;
    IF EXISTS (
        SELECT 1 FROM mfr_params
        WHERE freshness_seconds NOT BETWEEN 60 AND 604800
           OR interval_seconds NOT BETWEEN 1 AND 604800
           OR interval_seconds >= freshness_seconds
    ) THEN
        RAISE EXCEPTION 'precheck_params_range';
    END IF;
    IF to_regclass('public._sqlx_migrations') IS NULL
       OR NOT EXISTS (SELECT 1 FROM public._sqlx_migrations WHERE version = 20 AND success) THEN
        RAISE EXCEPTION 'precheck_migration_0020_missing';
    END IF;
    IF (SELECT count(*) FROM membership_sync_state) = 0 THEN
        RAISE EXCEPTION 'precheck_no_rows';
    END IF;
    IF EXISTS (
        SELECT 1 FROM membership_sync_state
        WHERE run_id IS NOT NULL AND lease_expires_at > clock_timestamp()
    ) THEN
        RAISE EXCEPTION 'precheck_live_claim';
    END IF;
    IF EXISTS (
        SELECT 1
        FROM membership_sync_state AS m
        JOIN workspace_directory_state AS d ON d.workspace_id = m.workspace_id
        CROSS JOIN mfr_params AS p
        WHERE d.freshness_seconds < p.freshness_seconds + d.interval_seconds + 43200
    ) THEN
        RAISE EXCEPTION 'precheck_directory_margin';
    END IF;
END
$$;

-- 更新前の状態。行ごとのダイジェストと、触れない表のダイジェスト・件数。
CREATE TEMP TABLE mfr_before AS
SELECT
    s.workspace_id,
    s.channel_id,
    s.fence,
    s.enabled,
    s.blocked,
    ((s.freshness_seconds, s.interval_seconds) IS DISTINCT FROM (p.freshness_seconds, p.interval_seconds)) AS changes,
    md5(to_jsonb(s)::text) AS whole_digest,
    md5((to_jsonb(s) - CHANGED_ARRAY)::text) AS retained_digest
FROM membership_sync_state AS s
CROSS JOIN mfr_params AS p;

CREATE TEMP TABLE mfr_counts AS
SELECT
    (SELECT count(*) FROM memberships) AS memberships,
    (MEMBERSHIP_DIGEST) AS memberships_digest,
    (SELECT count(*) FROM workspace_directory_state) AS directory_state,
    (DIRECTORY_DIGEST) AS directory_digest,
    (SELECT count(*) FROM workspace_directory_accounts) AS directory_accounts,
    (ACCOUNTS_DIGEST) AS accounts_digest,
    (SELECT count(*) FROM channels) AS channels,
    (SELECT count(*) FROM collection_targets) AS collection_targets,
    (SELECT count(*) FROM channel_grants) AS channel_grants,
    (SELECT count(*) FROM workspace_directory_targets) AS directory_targets,
    (SELECT count(*) FROM sessions) AS sessions;

-- 更新本体。対象は新しい値と異なる既存行だけ。fence を進めて古い claim / proof を無効にする。
DO $$
DECLARE
    expected bigint;
    updated bigint;
BEGIN
    SELECT count(*) INTO expected FROM mfr_before WHERE changes;
    UPDATE membership_sync_state AS s
    SET freshness_seconds = p.freshness_seconds,
        interval_seconds = p.interval_seconds,
        fence = s.fence + 1,
        run_id = NULL,
        observed_at = NULL,
        fresh_until = NULL,
        lease_expires_at = NULL,
        next_attempt_at = CASE WHEN s.enabled AND NOT s.blocked THEN clock_timestamp() ELSE s.next_attempt_at END
    FROM mfr_params AS p, mfr_before AS b
    WHERE b.workspace_id = s.workspace_id AND b.channel_id = s.channel_id
      AND b.changes AND s.fence < 9223372036854775807;
    GET DIAGNOSTICS updated = ROW_COUNT;
    IF updated <> expected THEN
        RAISE EXCEPTION 'update_count';
    END IF;
END
$$;
'''.replace('CHANGED_ARRAY', _CHANGED_ARRAY).replace('MEMBERSHIP_DIGEST', _MEMBERSHIP_DIGEST).replace(
    'DIRECTORY_DIGEST', _DIRECTORY_DIGEST).replace('ACCOUNTS_DIGEST', _ACCOUNTS_DIGEST)

VERIFY_SQL = r'''-- 生成物: 更新後の検証（静的SQL）。membership-freshness-body.sql の直後に \i で読む。不一致は RAISE EXCEPTION で中止する。
DO $$
BEGIN
    IF (SELECT count(*) FROM membership_sync_state) <> (SELECT count(*) FROM mfr_before) THEN
        RAISE EXCEPTION 'verify_row_count';
    END IF;
    IF EXISTS (
        SELECT 1 FROM mfr_before AS b
        WHERE NOT EXISTS (SELECT 1 FROM membership_sync_state AS s
                          WHERE s.workspace_id = b.workspace_id AND s.channel_id = b.channel_id)
    ) THEN
        RAISE EXCEPTION 'verify_row_set';
    END IF;
    -- 全行が新しい値で、制約（interval < freshness）を満たす。
    IF EXISTS (
        SELECT 1 FROM membership_sync_state AS s CROSS JOIN mfr_params AS p
        WHERE (s.freshness_seconds, s.interval_seconds) IS DISTINCT FROM (p.freshness_seconds, p.interval_seconds)
           OR s.interval_seconds >= s.freshness_seconds
    ) THEN
        RAISE EXCEPTION 'verify_values';
    END IF;
    -- 更新した行: fence+1、claim解除、他の列は不変、最初の波として直ちに実行可能。
    IF EXISTS (
        SELECT 1
        FROM mfr_before AS b
        JOIN membership_sync_state AS s ON s.workspace_id = b.workspace_id AND s.channel_id = b.channel_id
        WHERE b.changes AND (
            s.fence <> b.fence + 1
            OR s.run_id IS NOT NULL OR s.observed_at IS NOT NULL
            OR s.fresh_until IS NOT NULL OR s.lease_expires_at IS NOT NULL
            OR md5((to_jsonb(s) - CHANGED_ARRAY)::text) <> b.retained_digest
            OR (b.enabled AND NOT b.blocked AND s.next_attempt_at > clock_timestamp())
        )
    ) THEN
        RAISE EXCEPTION 'verify_updated_rows';
    END IF;
    -- 更新対象外の行は完全に不変。
    IF EXISTS (
        SELECT 1
        FROM mfr_before AS b
        JOIN membership_sync_state AS s ON s.workspace_id = b.workspace_id AND s.channel_id = b.channel_id
        WHERE NOT b.changes AND md5(to_jsonb(s)::text) <> b.whole_digest
    ) THEN
        RAISE EXCEPTION 'verify_other_rows_changed';
    END IF;
    -- 触れない表。
    IF (SELECT count(*) FROM memberships) <> (SELECT memberships FROM mfr_counts) THEN
        RAISE EXCEPTION 'verify_memberships_count';
    END IF;
    IF (MEMBERSHIP_DIGEST) IS DISTINCT FROM (SELECT memberships_digest FROM mfr_counts) THEN
        RAISE EXCEPTION 'verify_memberships_changed';
    END IF;
    IF (SELECT count(*) FROM workspace_directory_state) <> (SELECT directory_state FROM mfr_counts) THEN
        RAISE EXCEPTION 'verify_directory_state_count';
    END IF;
    IF (DIRECTORY_DIGEST) IS DISTINCT FROM (SELECT directory_digest FROM mfr_counts) THEN
        RAISE EXCEPTION 'verify_directory_state_changed';
    END IF;
    IF (SELECT count(*) FROM workspace_directory_accounts) <> (SELECT directory_accounts FROM mfr_counts) THEN
        RAISE EXCEPTION 'verify_directory_accounts_count';
    END IF;
    IF (ACCOUNTS_DIGEST) IS DISTINCT FROM (SELECT accounts_digest FROM mfr_counts) THEN
        RAISE EXCEPTION 'verify_directory_accounts_changed';
    END IF;
    IF (SELECT count(*) FROM channels) <> (SELECT channels FROM mfr_counts) THEN
        RAISE EXCEPTION 'verify_boundary_channels';
    END IF;
    IF (SELECT count(*) FROM collection_targets) <> (SELECT collection_targets FROM mfr_counts) THEN
        RAISE EXCEPTION 'verify_boundary_collection_targets';
    END IF;
    IF (SELECT count(*) FROM channel_grants) <> (SELECT channel_grants FROM mfr_counts) THEN
        RAISE EXCEPTION 'verify_boundary_channel_grants';
    END IF;
    IF (SELECT count(*) FROM workspace_directory_targets) <> (SELECT directory_targets FROM mfr_counts) THEN
        RAISE EXCEPTION 'verify_boundary_directory_targets';
    END IF;
    IF (SELECT count(*) FROM sessions) <> (SELECT sessions FROM mfr_counts) THEN
        RAISE EXCEPTION 'verify_boundary_sessions';
    END IF;
END
$$;

-- 件数のみ（識別子・値は出さない）。
SELECT
    (SELECT count(*) FROM mfr_before) AS rows_total,
    (SELECT count(*) FROM mfr_before WHERE changes) AS rows_updated,
    (SELECT count(*) FROM mfr_before WHERE NOT changes) AS rows_already_current;
'''.replace('CHANGED_ARRAY', _CHANGED_ARRAY).replace('MEMBERSHIP_DIGEST', _MEMBERSHIP_DIGEST).replace(
    'DIRECTORY_DIGEST', _DIRECTORY_DIGEST).replace('ACCOUNTS_DIGEST', _ACCOUNTS_DIGEST)

CHECK_SQL = r'''-- 生成物: 適用後の読み取り専用確認（静的SQL）。
-- 例: psql -v ON_ERROR_STOP=1 -v mfr_freshness=<秒> -v mfr_interval=<秒> -f membership-freshness-check.sql
-- 件数のみ出力し、識別子・値は出さない。不一致は RAISE EXCEPTION で終了する（ON_ERROR_STOP）。
\set ON_ERROR_STOP on
BEGIN READ ONLY;
SELECT
    NOT EXISTS (
        SELECT 1 FROM membership_sync_state
        WHERE freshness_seconds <> :'mfr_freshness'::integer
           OR interval_seconds <> :'mfr_interval'::integer
           OR interval_seconds >= freshness_seconds
    ) AS values_ok,
    NOT EXISTS (
        SELECT 1 FROM membership_sync_state
        WHERE run_id IS NOT NULL
          AND (observed_at IS NULL OR fresh_until IS NULL OR lease_expires_at IS NULL
               OR fresh_until <> observed_at + freshness_seconds * interval '1 second')
    ) AS claims_ok
\gset check_
\if :check_values_ok
\else
DO $$ BEGIN RAISE EXCEPTION 'check_values'; END $$;
\endif
\if :check_claims_ok
\else
DO $$ BEGIN RAISE EXCEPTION 'check_claim_shape'; END $$;
\endif
SELECT
    count(*) AS rows_total,
    count(*) FILTER (WHERE run_id IS NOT NULL) AS rows_with_claim,
    count(*) FILTER (WHERE enabled AND NOT blocked AND next_attempt_at <= clock_timestamp()) AS rows_due_now,
    (SELECT count(*) FROM memberships WHERE fresh_until > clock_timestamp()) AS memberships_fresh
FROM membership_sync_state;
ROLLBACK;
'''

WARNING = (
    '-- 注意: 承認・バックアップ・migration 0020 適用後にだけ実行する。先に directory を新しい設定\n'
    '-- （周期6時間・有効期間96時間）で起動し、参加情報のworkerを停止してから行う。\n'
)


def entry_sql(freshness, interval, terminal):
    return (WARNING +
            '\\set ON_ERROR_STOP on\n'
            '\\set mfr_freshness %d\n'
            '\\set mfr_interval %d\n'
            '-- 読み込みファイルは相対パスなので、必ずこのファイルのあるディレクトリで実行する。\n'
            'BEGIN;\n'
            "SET LOCAL lock_timeout = '5s';\n"
            "SET LOCAL statement_timeout = '60s';\n"
            '\\i membership-freshness-body.sql\n'
            '\\i membership-freshness-verify.sql\n'
            '%s;\n') % (freshness, interval, terminal)


def static_violations(name, text):
    """Return rule names broken by one generated SQL file. Empty list means it passes."""
    problems = []
    if _FORBIDDEN.search(text):
        problems.append('forbidden_statement')
    if gen._CONNECTION_OR_SECRET.search(text):
        problems.append('connection_or_secret_text')
    if gen._LITERAL_UUID.search(text) or gen._LITERAL_SLACK_ID.search(text):
        problems.append('literal_identifier')
    for line in text.splitlines():
        if line.strip().startswith('--'):
            continue  # psql does not interpolate inside comments
        for quoted, bare in _PSQL_VAR.findall(line):
            if not _ALLOWED_VAR.fullmatch(quoted or bare):
                problems.append('unknown_psql_variable')
    for line in text.splitlines():
        if line.startswith('\\set ') and not line.startswith('\\set ON_ERROR_STOP on'):
            if name not in ('membership-freshness-dry.sql', 'membership-freshness-apply.sql') \
                    or not _SET_LINE.fullmatch(line):
                problems.append('unexpected_set_line')
        if line.startswith('\\') and not re.match(r'\\(set |i |if |else$|endif$|gset check_$)', line):
            problems.append('unexpected_meta_command')
    code_lines = [line.strip() for line in text.splitlines()
                  if line.strip() and not line.strip().startswith('--')]
    if name in ('membership-freshness-body.sql', 'membership-freshness-verify.sql'):
        if re.search(r'^\s*(BEGIN|COMMIT|ROLLBACK)\s*;', text, re.IGNORECASE | re.MULTILINE):
            problems.append('transaction_control_outside_runner')
        code_text = '\n'.join(code_lines)
        if re.search(r'\\i\s', code_text) or '\\set' in code_text:
            problems.append('nested_include_or_set')
        # The setting values live only in the entry files' \\set lines.
        if re.search(r'\b(259200|172800)\b', code_text):
            problems.append('literal_setting_value')
    if name == 'membership-freshness-body.sql':
        updates = re.findall(r'\bUPDATE\b', text)
        if len(updates) != 1 or not re.search(r'UPDATE membership_sync_state AS s\s+SET ', text):
            problems.append('update_shape')
        match = re.search(r'UPDATE membership_sync_state AS s\s+SET (.*?)\s+FROM mfr_params', text, re.DOTALL)
        if match is None:
            problems.append('update_shape')
        else:
            targets = {m.group(1) for m in _ASSIGN.finditer(match.group(1))}
            if not targets or not targets <= ALLOWED_SET_COLUMNS or targets != ALLOWED_SET_COLUMNS:
                problems.append('update_columns')
    if name in ('membership-freshness-verify.sql', 'membership-freshness-check.sql') \
            and re.search(r'\bUPDATE\b', text):
        problems.append('forbidden_statement')
    if name == 'membership-freshness-dry.sql':
        if re.search(r'\bCOMMIT\b', text, re.IGNORECASE) or code_lines[-1] != 'ROLLBACK;':
            problems.append('dry_transaction_shape')
    elif name == 'membership-freshness-apply.sql':
        if code_lines[-1] != 'COMMIT;' or re.search(r'\bROLLBACK\b', text, re.IGNORECASE):
            problems.append('apply_transaction_shape')
    elif name == 'membership-freshness-check.sql':
        if 'BEGIN READ ONLY;' not in code_lines[:2] or code_lines[-1] != 'ROLLBACK;' \
                or re.search(r'\bCOMMIT\b', text, re.IGNORECASE):
            problems.append('check_transaction_shape')
    return problems


def validate_settings(freshness, interval):
    require(type(freshness) is int and type(interval) is int, 'settings_not_integer')
    require(MIN_FRESHNESS <= freshness <= MAX_SECONDS, 'freshness_out_of_range')
    require(1 <= interval <= MAX_SECONDS, 'interval_out_of_range')
    require(interval < freshness, 'interval_not_below_freshness')


def generate(args):
    gen.check_output_directory(args.out_dir)
    freshness = args.membership_freshness
    interval = args.membership_interval
    validate_settings(freshness, interval)
    outputs = {
        'membership-freshness-body.sql': BODY_SQL.encode('utf-8'),
        'membership-freshness-verify.sql': VERIFY_SQL.encode('utf-8'),
        'membership-freshness-dry.sql': entry_sql(freshness, interval, 'ROLLBACK').encode('utf-8'),
        'membership-freshness-apply.sql': entry_sql(freshness, interval, 'COMMIT').encode('utf-8'),
        'membership-freshness-check.sql': CHECK_SQL.encode('utf-8'),
    }
    for name, data in outputs.items():
        require(not static_violations(name, data.decode('utf-8')), 'generated_sql_static_check')
    receipt = {
        'schema': 'membership-freshness-migration-receipt-safe-v1',
        'tool_revision': TOOL_REVISION,
        'execution': {
            'sql_executed_by_tool': False,
            'dry_run_file': 'membership-freshness-dry.sql',
            'apply_file': 'membership-freshness-apply.sql',
            'check_file': 'membership-freshness-check.sql',
            'dry_run_before_apply': True,
            'approval_required_before_apply': True,
        },
        'settings': {'freshness_seconds': freshness, 'interval_seconds': interval},
        'changed_columns': CHANGED_COLUMNS,
        'outputs_sha256': {name: gen.sha256_hex(data) for name, data in sorted(outputs.items())},
        'validation': {
            'settings': 'passed',
            'sql_static': 'passed',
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
        epilog='Run membership-freshness-dry.sql before membership-freshness-apply.sql.',
    )
    parser.add_argument('--membership-freshness', type=int, default=DEFAULT_FRESHNESS)
    parser.add_argument('--membership-interval', type=int, default=DEFAULT_INTERVAL)
    parser.add_argument('--out-dir', required=True,
                        help='existing owner-0700 absolute directory outside the repository')
    return parser


def main(argv=None):
    args = build_parser().parse_args(argv)
    try:
        receipt = generate(args)
    except Rejected as error:
        print(f'membership freshness migration rejected: {error.args[0]}', file=sys.stderr)
        return 2
    except (OSError, ValueError, TypeError, KeyError, OverflowError, RecursionError):
        print('membership freshness migration rejected: input_or_filesystem', file=sys.stderr)
        return 2
    print(json.dumps({'settings': receipt['settings'], 'validation': receipt['validation']}, sort_keys=True))
    return 0


if __name__ == '__main__':
    sys.exit(main())
