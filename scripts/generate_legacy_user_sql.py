#!/usr/bin/env python3
"""Offline generator for owner SQL that imports legacy display names (Slack export users.json).

Standard library only. No Slack, database, psql, SSH, WSL, Cargo or network access. This tool
writes files and never runs them. Execution is a later, separate step after user approval and a
backup. It starts with the dry-run file (ROLLBACK), then the apply file (COMMIT).

What it does: inserts rows into legacy_user_profiles (migration 0021) for users who have no row
in slack_users yet. It never updates or deletes a row and never touches slack_users, memberships,
channels, messages or avatars. An existing legacy row is left as it is (ON CONFLICT DO NOTHING).

Stored per user: slack_user_id, display_name (see below), deleted, is_bot, is_app_user, and the
SHA-256 of the input file. Never stored: image URLs, handles (the "name" key), e-mail, phone,
timezone or any other profile field.

Display name, first non-empty value after strip(), in this order:
  profile.display_name, real_name, profile.real_name, otherwise NULL.
A value must be at most 256 characters and must not contain control, surrogate, unassigned or
private-use characters. A value that breaks these rules rejects the whole input (fail closed).

Input (absolute path outside this repository, pinned by --users-sha256):
  a JSON array of 1..1000 user objects. Required keys: id, team_id, deleted, is_bot, is_app_user.
  Optional: real_name, profile (object). All user IDs must match ^[UW][A-Z0-9]{8,20}$, be unique,
  and share one team_id. Duplicate JSON keys and non-finite numbers are rejected.

Values are bound as psql variables (\\set lines in the dry-run and apply files only): IDs, the team
ID, the workspace UUID and the SHA-256 are validated by format; a display name is written as
base64 of its UTF-8 bytes, so no quote or backslash of a name reaches the psql parser, and the SQL
decodes it with decode(..., 'base64'). Booleans are bound as 0/1. The body and verify files contain
no value, only :'name' references. No \\copy and no CSV are used.

Parameters:
  --workspace-id     canonical UUID of the workspace (must exist with the team ID in the input)
  --users-json       absolute path to users.json (outside the repository)
  --users-sha256     SHA-256 of users.json
  --out-dir          existing owner-0700 absolute directory outside the repository

Outputs (fresh files only, mode 0600): legacy-user-body.sql, legacy-user-verify.sql,
legacy-user-dry.sql, legacy-user-apply.sql, legacy-user-receipt.safe.json. Run psql from the output
directory (relative \\i paths). The receipt and this tool's stdout hold counts and hashes only.
"""
import argparse
import base64
import importlib.util
import json
from pathlib import Path
import re
import sys
import unicodedata

REPO_ROOT = Path(__file__).resolve().parents[1]
GENERATOR = Path(__file__).resolve().with_name('generate_owner_channel_sql.py')
TOOL_REVISION = 'generate-legacy-user-sql-v1'
RECEIPT_NAME = 'legacy-user-receipt.safe.json'
MAX_USERS = 1000
MAX_NAME_CHARS = 256
REQUIRED_KEYS = ('id', 'team_id', 'deleted', 'is_bot', 'is_app_user')
FLAG_KEYS = ('deleted', 'is_bot', 'is_app_user')
REJECTED_NAME_CATEGORIES = {'Cc', 'Cs', 'Cn', 'Co'}
FILES = ('legacy-user-body.sql', 'legacy-user-verify.sql', 'legacy-user-dry.sql',
         'legacy-user-apply.sql')

_SLACK_USER = re.compile(r'[UW][A-Z0-9]{8,20}')
_SLACK_TEAM = re.compile(r'T[A-Z0-9]{8,31}')
_ROW_VARIABLE = re.compile(r'lu_r[0-9]{4}_(id|name|deleted|bot|app)')
_SET_LINE = re.compile(
    r'\\set (ON_ERROR_STOP on'
    r'|lu_workspace [0-9a-f-]{36}'
    r'|lu_team T[A-Z0-9]{8,31}'
    r'|lu_sha [0-9a-f]{64}'
    r'|lu_count [0-9]{1,4}'
    r'|lu_r[0-9]{4}_id U[A-Z0-9]{8,20}|lu_r[0-9]{4}_id W[A-Z0-9]{8,20}'
    r'|lu_r[0-9]{4}_name(?: [A-Za-z0-9+/=]+)?'
    r'|lu_r[0-9]{4}_(?:deleted|bot|app) [01])$'
)
_PSQL_VAR = re.compile(r":'([a-z_][a-z0-9_]*)'")
_ALLOWED_VAR = re.compile(r'lu_(workspace|team|sha|count)|lu_r[0-9]{4}_(id|name|deleted|bot|app)')
_FORBIDDEN = re.compile(
    r'\b(DELETE|TRUNCATE|DROP|ALTER|GRANT|REVOKE|UPDATE|CREATE\s+ROLE|SET\s+ROLE)\b'
    r'|\bCOPY\b|\\copy\b|\\!|\\o\b|\\write',
    re.IGNORECASE,
)
_CONNECTION_OR_SECRET = re.compile(
    r'postgres(ql)?://|password|passwd|host\s*=|dbname\s*=|sslmode|PG[A-Z]+\s*=',
    re.IGNORECASE,
)


def _load_generator():
    spec = importlib.util.spec_from_file_location('generate_owner_channel_sql', GENERATOR)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


gen = _load_generator()
require = gen.require
Rejected = gen.Rejected


def row_prefix(index):
    return 'lu_r%04d' % index


# ---------------------------------------------------------------------------
# Static SQL text. No value is interpolated into these strings; only the
# per-row variable references in VALUES_PLACEHOLDER are generated.
# ---------------------------------------------------------------------------

BODY_SQL = r'''-- 生成物: 旧ログ（users.json）由来の表示名の取込本体（静的SQL＋行ごとの変数参照）。値は含まない。
-- 値は dry / apply ファイルの \set 行で束縛する（名前は base64）。単独では実行しない。
-- legacy-user-dry.sql / legacy-user-apply.sql から \i で読む。

CREATE TEMP TABLE lu_params AS
SELECT :'lu_workspace'::uuid AS workspace_id,
       :'lu_team'::text AS slack_team_id,
       :'lu_sha'::text AS source_sha256,
       :'lu_count'::integer AS expected_rows;

-- 事前検査（不一致は中止）。migration 0021 の適用、表、workspace と team の一致を確認する。
DO $$
BEGIN
    IF (SELECT count(*) FROM lu_params) <> 1 THEN
        RAISE EXCEPTION 'precheck_params';
    END IF;
    IF to_regclass('public._sqlx_migrations') IS NULL
       OR NOT EXISTS (SELECT 1 FROM public._sqlx_migrations WHERE version = 21 AND success) THEN
        RAISE EXCEPTION 'precheck_migration_0021_missing';
    END IF;
    IF to_regclass('public.legacy_user_profiles') IS NULL THEN
        RAISE EXCEPTION 'precheck_table_missing';
    END IF;
    IF NOT EXISTS (
        SELECT 1 FROM workspaces AS w
        JOIN lu_params AS p ON p.workspace_id = w.id
        WHERE w.slack_team_id = p.slack_team_id
    ) THEN
        RAISE EXCEPTION 'precheck_workspace_team';
    END IF;
    IF (SELECT expected_rows FROM lu_params) NOT BETWEEN 1 AND 1000 THEN
        RAISE EXCEPTION 'precheck_row_count_range';
    END IF;
END
$$;

-- 入力行。名前は base64 を UTF-8 に戻し、空なら NULL。
CREATE TEMP TABLE lu_src AS
SELECT v.slack_user_id, v.display_name, v.deleted, v.is_bot, v.is_app_user
FROM (VALUES
VALUES_PLACEHOLDER
) AS v(slack_user_id, display_name, deleted, is_bot, is_app_user);

DO $$
BEGIN
    IF (SELECT count(*) FROM lu_src) <> (SELECT expected_rows FROM lu_params) THEN
        RAISE EXCEPTION 'precheck_row_count';
    END IF;
    IF (SELECT count(DISTINCT slack_user_id) FROM lu_src) <> (SELECT count(*) FROM lu_src) THEN
        RAISE EXCEPTION 'precheck_duplicate_ids';
    END IF;
    IF EXISTS (
        SELECT 1 FROM lu_src
        WHERE slack_user_id !~ '^[UW][A-Z0-9]{8,20}$'
           OR (display_name IS NOT NULL AND char_length(display_name) NOT BETWEEN 1 AND 256)
    ) THEN
        RAISE EXCEPTION 'precheck_values';
    END IF;
END
$$;

-- 更新前の既存行。値は保存せず、行ごとのダイジェストだけ持つ（既存行の不変確認用）。
CREATE TEMP TABLE lu_before AS
SELECT p.slack_user_id, md5(to_jsonb(p)::text) AS digest
FROM legacy_user_profiles AS p
JOIN lu_params AS l ON l.workspace_id = p.workspace_id;

-- 取込候補: 現行の slack_users に行がない利用者だけ（slack_users を優先する）。
CREATE TEMP TABLE lu_todo AS
SELECT s.slack_user_id, s.display_name, s.deleted, s.is_bot, s.is_app_user
FROM lu_src AS s
JOIN lu_params AS l ON true
WHERE NOT EXISTS (
    SELECT 1 FROM slack_users AS u
    WHERE u.workspace_id = l.workspace_id AND u.slack_user_id = s.slack_user_id
);

CREATE TEMP TABLE lu_counts AS
SELECT
    (SELECT count(*) FROM lu_src) AS rows_input,
    (SELECT count(*) FROM lu_src) - (SELECT count(*) FROM lu_todo) AS skipped_current_user,
    (SELECT count(*) FROM lu_todo) AS candidates,
    (SELECT count(*) FROM lu_todo AS t
     WHERE NOT EXISTS (SELECT 1 FROM lu_before AS b WHERE b.slack_user_id = t.slack_user_id)) AS new_expected,
    (SELECT count(*) FROM lu_before) AS rows_before;

-- 挿入。既存行は上書きしない（ON CONFLICT DO NOTHING）。挿入件数を結果表へ記録する。
CREATE TEMP TABLE lu_result (inserted bigint NOT NULL);

DO $$
DECLARE
    inserted_now bigint;
BEGIN
    INSERT INTO legacy_user_profiles
        (workspace_id, slack_user_id, display_name, deleted, is_bot, is_app_user, source_sha256)
    SELECT l.workspace_id, t.slack_user_id, t.display_name, t.deleted, t.is_bot, t.is_app_user,
           l.source_sha256
    FROM lu_todo AS t
    JOIN lu_params AS l ON true
    ON CONFLICT (workspace_id, slack_user_id) DO NOTHING;
    GET DIAGNOSTICS inserted_now = ROW_COUNT;
    INSERT INTO lu_result (inserted) VALUES (inserted_now);
END
$$;
'''

VERIFY_SQL = r'''-- 生成物: 取込後の検証（静的SQL）。legacy-user-body.sql の直後に \i で読む。不一致は RAISE EXCEPTION で中止する。
DO $$
DECLARE
    inserted_count bigint;
    expected_new bigint;
    before_count bigint;
    total_count bigint;
BEGIN
    SELECT inserted INTO inserted_count FROM lu_result;
    SELECT new_expected, rows_before INTO expected_new, before_count FROM lu_counts;
    IF inserted_count <> expected_new THEN
        RAISE EXCEPTION 'verify_inserted_count';
    END IF;
    SELECT count(*) INTO total_count
    FROM legacy_user_profiles AS p
    JOIN lu_params AS l ON l.workspace_id = p.workspace_id;
    IF total_count <> before_count + inserted_count THEN
        RAISE EXCEPTION 'verify_total_count';
    END IF;
    -- 既存行は残り、値が変わらない。
    IF (SELECT count(*)
        FROM lu_before AS b
        JOIN lu_params AS l ON true
        JOIN legacy_user_profiles AS p
          ON p.workspace_id = l.workspace_id AND p.slack_user_id = b.slack_user_id
        WHERE md5(to_jsonb(p)::text) = b.digest) <> before_count THEN
        RAISE EXCEPTION 'verify_existing_changed';
    END IF;
    -- 新しく入った行は入力と一致する（既存行は比べない）。
    IF EXISTS (
        SELECT 1
        FROM lu_todo AS t
        JOIN lu_params AS l ON true
        JOIN legacy_user_profiles AS p
          ON p.workspace_id = l.workspace_id AND p.slack_user_id = t.slack_user_id
        WHERE NOT EXISTS (SELECT 1 FROM lu_before AS b WHERE b.slack_user_id = t.slack_user_id)
          AND (p.display_name IS DISTINCT FROM t.display_name
               OR p.deleted IS DISTINCT FROM t.deleted
               OR p.is_bot IS DISTINCT FROM t.is_bot
               OR p.is_app_user IS DISTINCT FROM t.is_app_user
               OR p.source_sha256 IS DISTINCT FROM l.source_sha256)
    ) THEN
        RAISE EXCEPTION 'verify_values';
    END IF;
    -- slack_users に行がある利用者には、この取込で行を作らない。
    IF EXISTS (
        SELECT 1
        FROM lu_src AS s
        JOIN lu_params AS l ON true
        JOIN legacy_user_profiles AS p
          ON p.workspace_id = l.workspace_id AND p.slack_user_id = s.slack_user_id
        WHERE NOT EXISTS (SELECT 1 FROM lu_todo AS t WHERE t.slack_user_id = s.slack_user_id)
          AND NOT EXISTS (SELECT 1 FROM lu_before AS b WHERE b.slack_user_id = s.slack_user_id)
    ) THEN
        RAISE EXCEPTION 'verify_current_user_imported';
    END IF;
END
$$;

-- 件数のみ（氏名・ID・ハンドル・値は出さない）。
SELECT
    (SELECT rows_input FROM lu_counts) AS rows_input,
    (SELECT skipped_current_user FROM lu_counts) AS skipped_current_user,
    (SELECT candidates - new_expected FROM lu_counts) AS skipped_already_imported,
    (SELECT inserted FROM lu_result) AS inserted,
    (SELECT count(*) FROM legacy_user_profiles AS p
     JOIN lu_params AS l ON l.workspace_id = p.workspace_id) AS rows_total_after;
'''

ENTRY_WARNING = (
    '-- 注意: 承認・バックアップ・migration 0021 の適用後にだけ実行する。先に dry の検査が成功していること。\n'
    '-- 名前は base64 で \\set に入っている（平文ではない）。実行後はこのファイルを削除する。\n'
)


def set_lines(workspace_id, team_id, sha256, rows):
    lines = [
        '\\set lu_workspace %s' % workspace_id,
        '\\set lu_team %s' % team_id,
        '\\set lu_sha %s' % sha256,
        '\\set lu_count %d' % len(rows),
    ]
    for index, row in enumerate(rows):
        prefix = row_prefix(index)
        lines.append('\\set %s_id %s' % (prefix, row['id']))
        encoded = encode_name(row['name'])
        lines.append('\\set %s_name %s' % (prefix, encoded) if encoded else '\\set %s_name' % prefix)
        for key, flag in (('deleted', row['deleted']), ('bot', row['is_bot']), ('app', row['is_app_user'])):
            lines.append('\\set %s_%s %d' % (prefix, key, 1 if flag else 0))
    return lines


def entry_sql(workspace_id, team_id, sha256, rows, terminal):
    return (ENTRY_WARNING
            + '\\set ON_ERROR_STOP on\n'
            + '\n'.join(set_lines(workspace_id, team_id, sha256, rows)) + '\n'
            + '-- 読み込みファイルは相対パスなので、必ずこのファイルのあるディレクトリで実行する。\n'
            + 'BEGIN;\n'
            + "SET LOCAL lock_timeout = '5s';\n"
            + "SET LOCAL statement_timeout = '60s';\n"
            + '\\i legacy-user-body.sql\n'
            + '\\i legacy-user-verify.sql\n'
            + terminal + ';\n')


def values_sql(rows):
    lines = []
    for index in range(len(rows)):
        p = row_prefix(index)
        lines.append(
            "  (:'%s_id'::text, NULLIF(convert_from(decode(:'%s_name', 'base64'), 'UTF8'), ''),"
            " :'%s_deleted'::boolean, :'%s_bot'::boolean, :'%s_app'::boolean)" % (p, p, p, p, p))
    return ',\n'.join(lines)


def encode_name(name):
    if name is None:
        return ''
    return base64.b64encode(name.encode('utf-8')).decode('ascii')


# ---------------------------------------------------------------------------
# Input validation
# ---------------------------------------------------------------------------

def display_name_for(user):
    profile = user.get('profile')
    require(profile is None or type(profile) is dict, 'profile_invalid')
    profile = profile or {}
    candidates = (profile.get('display_name'), user.get('real_name'), profile.get('real_name'))
    for value in candidates:
        if value is None:
            continue
        require(type(value) is str, 'name_type_invalid')
        trimmed = value.strip()
        if not trimmed:
            continue
        require(len(trimmed) <= MAX_NAME_CHARS, 'name_too_long')
        for character in trimmed:
            require(unicodedata.category(character) not in REJECTED_NAME_CATEGORIES, 'name_invalid')
        return trimmed
    return None


def parse_users(data):
    doc = gen.parse_json(data)
    require(type(doc) is list, 'users_not_list')
    require(1 <= len(doc) <= MAX_USERS, 'user_count_out_of_range')
    seen = set()
    team = None
    rows = []
    for user in doc:
        require(type(user) is dict, 'user_entry_invalid')
        for key in REQUIRED_KEYS:
            require(key in user, 'required_key_missing')
        user_id = user['id']
        require(type(user_id) is str and _SLACK_USER.fullmatch(user_id) is not None, 'user_id_invalid')
        require(user_id not in seen, 'duplicate_user_id')
        seen.add(user_id)
        team_id = user['team_id']
        require(type(team_id) is str and _SLACK_TEAM.fullmatch(team_id) is not None, 'team_id_invalid')
        if team is None:
            team = team_id
        require(team_id == team, 'team_id_mixed')
        for key in FLAG_KEYS:
            require(type(user[key]) is bool, 'flag_type_invalid')
        rows.append({
            'id': user_id,
            'name': display_name_for(user),
            'deleted': user['deleted'],
            'is_bot': user['is_bot'],
            'is_app_user': user['is_app_user'],
        })
    rows.sort(key=lambda row: row['id'])
    return team, rows


def summarize(rows):
    return {
        'users': len(rows),
        'bots': sum(1 for row in rows if row['is_bot']),
        'deleted': sum(1 for row in rows if row['deleted']),
        'app_users': sum(1 for row in rows if row['is_app_user']),
        'names_present': sum(1 for row in rows if row['name'] is not None),
        'names_absent': sum(1 for row in rows if row['name'] is None),
    }


def static_violations(name, text):
    """Return rule names broken by one generated SQL file. Empty list means it passes."""
    problems = []
    is_entry = name.endswith(('dry.sql', 'apply.sql'))
    # \set lines of the entry files carry the bound values; they are checked by _SET_LINE only.
    sql_text = '\n'.join(line for line in text.splitlines() if not line.startswith('\\set ')) \
        if is_entry else text
    if _FORBIDDEN.search(sql_text):
        problems.append('forbidden_statement')
    if _CONNECTION_OR_SECRET.search(sql_text):
        problems.append('connection_or_secret_text')
    if not is_entry and (gen._LITERAL_UUID.search(text) or gen._LITERAL_SLACK_ID.search(text)):
        problems.append('literal_identifier')
    for line in text.splitlines():
        if line.strip().startswith('--'):
            continue
        for variable in _PSQL_VAR.findall(line):
            if not _ALLOWED_VAR.fullmatch(variable):
                problems.append('unknown_psql_variable')
    code_lines = [line.strip() for line in text.splitlines()
                  if line.strip() and not line.strip().startswith('--')]
    if name in ('legacy-user-body.sql', 'legacy-user-verify.sql'):
        if any(line.startswith('\\') for line in code_lines):
            problems.append('unexpected_meta_command')
        if re.search(r'^\s*(BEGIN|COMMIT|ROLLBACK)\s*;', text, re.IGNORECASE | re.MULTILINE):
            problems.append('transaction_control_outside_runner')
    if name == 'legacy-user-body.sql':
        if 'ON CONFLICT (workspace_id, slack_user_id) DO NOTHING' not in text:
            problems.append('conflict_clause_missing')
        if len(re.findall(r'\bINSERT INTO legacy_user_profiles\b', text)) != 1:
            problems.append('insert_shape')
    if name == 'legacy-user-verify.sql' and re.search(r'\bINSERT\b', text):
        problems.append('forbidden_statement')
    for line in text.splitlines():
        if line.startswith('\\set ') and not _SET_LINE.fullmatch(line):
            problems.append('unexpected_set_line')
        if line.startswith('\\') and not re.match(r'\\(set |i )', line):
            problems.append('unexpected_meta_command')
    if name == 'legacy-user-dry.sql' or name == 'legacy-user-apply.sql':
        if not code_lines or code_lines[-1] != ('ROLLBACK;' if name.endswith('dry.sql') else 'COMMIT;'):
            problems.append('transaction_shape')
    return problems


def generate(args):
    gen.check_output_directory(args.out_dir)
    workspace_id = gen.canonical_uuid(args.workspace_id)
    data = gen.read_pinned_input(args.users_json, args.users_sha256)
    team_id, rows = parse_users(data)
    summary = summarize(rows)
    body = BODY_SQL.replace('VALUES_PLACEHOLDER', values_sql(rows))
    texts = {
        'legacy-user-body.sql': body,
        'legacy-user-verify.sql': VERIFY_SQL,
        'legacy-user-dry.sql': entry_sql(workspace_id, team_id, args.users_sha256, rows, 'ROLLBACK'),
        'legacy-user-apply.sql': entry_sql(workspace_id, team_id, args.users_sha256, rows, 'COMMIT'),
    }
    for name, text in texts.items():
        require(not static_violations(name, text), 'generated_sql_static_check')
    outputs = {name: text.encode('utf-8') for name, text in texts.items()}
    receipt = {
        'schema': 'legacy-user-import-receipt-safe-v1',
        'tool_revision': TOOL_REVISION,
        'execution': {
            'sql_executed_by_tool': False,
            'dry_run_file': 'legacy-user-dry.sql',
            'apply_file': 'legacy-user-apply.sql',
            'dry_run_before_apply': True,
            'approval_required_before_apply': True,
        },
        'input': dict(summary, source_sha256=args.users_sha256),
        'limits': {'max_users': MAX_USERS, 'max_name_chars': MAX_NAME_CHARS},
        'outputs_sha256': {name: gen.sha256_hex(data) for name, data in sorted(outputs.items())},
        'validation': {
            'input': 'passed',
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
        epilog='Run legacy-user-dry.sql before legacy-user-apply.sql.',
    )
    parser.add_argument('--workspace-id', required=True, help='canonical workspace UUID')
    parser.add_argument('--users-json', required=True,
                        help='absolute path to users.json outside the repository')
    parser.add_argument('--users-sha256', required=True, help='SHA-256 of users.json')
    parser.add_argument('--out-dir', required=True,
                        help='existing owner-0700 absolute directory outside the repository')
    return parser


def main(argv=None):
    args = build_parser().parse_args(argv)
    try:
        receipt = generate(args)
    except Rejected as error:
        print(f'legacy user import rejected: {error.args[0]}', file=sys.stderr)
        return 2
    except (OSError, ValueError, TypeError, KeyError, OverflowError, RecursionError):
        print('legacy user import rejected: input_or_filesystem', file=sys.stderr)
        return 2
    print(json.dumps({'input': receipt['input'], 'validation': receipt['validation']}, sort_keys=True))
    return 0


if __name__ == '__main__':
    sys.exit(main())
