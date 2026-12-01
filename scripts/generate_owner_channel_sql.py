#!/usr/bin/env python3
"""Offline generator for owner SQL that registers approved public channels (dry-run first).

Standard library only. No Slack, database, psql, SSH, WSL, Cargo or network access.
This tool writes files and never runs them. Execution is a later, separate step after
user approval and a backup, and must start with the dry-run file.

Inputs (each pinned by its own SHA-256 argument; absolute paths outside this repository):
  --scope                 either {"slack_channel_ids": [...]} or the frozen scope receipt
                          (exact key set, IDs in "selected_channel_ids"; other keys are not read).
                          1..512 IDs. A document with both ID keys, or neither form, is rejected.
  --scope-sha256
  --channel-metadata      {version, scope_sha256, team_id, channels:[{id, name, kind,
                          archived, bot_member, shared}]}; optional generated_at (string) and
                          summary (object) are accepted and ignored; any other key is rejected.
                          Must describe exactly the scope
  --channel-metadata-sha256
  --plan                  public-collection-plan.json (PublicCollectionPlan v1)
  --plan-sha256
  --checked-at            RFC3339 UTC, written to collection_targets.checked_at
  --pilot-ids             optional {"slack_channel_ids": [...]}; only these are staged
  --existing-ids          optional {"slack_channel_ids": [...]}; rows that already exist. SQL checks
                          each one (channel id, target row, approved_scope) before the insert and
                          that its channels/collection_targets values are unchanged after it.
                          Never inserted or updated. Missing from the DB aborts the run.
  --include-admissions    requires --admission-facts; also writes admissions-* files
  --admission-facts       {version, collection_plan_sha256, checked_at, fresh_until,
                          channels: {"C...": {ordinary_public, collector_member}}}
                          ordinary_public is the same ordinary approval for a public and a
                          private channel; the admission row records channel_kind separately.

A private channel (plan target channel_kind="private", metadata kind="private") is staged
exactly like a public one, but only when the workspace private channel policy is enabled
(private_channel_policies, owner-only). The SQL refuses it otherwise, and the database
triggers refuse it again on every write.

Outputs (fresh files only, mode 0600, in an existing owner-0700 absolute directory outside
this repository, reached without symlinks):
  stage_workspace.csv, stage_channels.csv, stage_existing.csv, stage_targets.csv
  body.sql, verify.sql, dry.sql, apply.sql, generation-receipt.safe.json
  with --include-admissions: stage_admissions.csv, admissions-body.sql, admissions-verify.sql,
      admissions-dry.sql, admissions-apply.sql

The stage_*.csv files contain channel names and IDs. Never print or paste them. The SQL
files contain no values: CSV data is read only through \\copy with fixed relative file names
(stage_*.csv). The runner runs psql from the output directory, so the names resolve there.
"""
import argparse
import csv
import datetime
import hashlib
import io
import json
import os
from pathlib import Path
import re
import stat
import sys
import unicodedata
import uuid

REPO_ROOT = Path(__file__).resolve().parents[1]
TOOL_REVISION = 'generate-owner-channel-sql-v3'
RECEIPT_NAME = 'generation-receipt.safe.json'
PLAN_VERSION = 1
METADATA_VERSION = 1
ADMISSION_FACTS_VERSION = 1
DATABASE_DOMAIN = 'slacklogger.ledger.database.v1'
MAX_TARGETS = 512
MAX_INPUT_BYTES = 2 * 1024 * 1024
# Slack's documented channel-name limit. The channels.name column has no length limit.
MAX_CHANNEL_NAME_CHARS = 80
SMALL_PILOT_THRESHOLD = 10
# An admission is valid for at most 7 days from issue; renewal is a new fresh_until (see renew_public_admission.py).
ADMISSION_MAX_VALIDITY = datetime.timedelta(days=7)
SCOPE_KEYS = {'slack_channel_ids'}
PLAN_KEYS = {'version', 'database_identity', 'db_logical_hash', 'workspace_id', 'slack_team_id', 'targets'}
PLAN_TARGET_KEYS = {'workspace_id', 'channel_id', 'slack_team_id', 'slack_channel_id', 'mapping_evidence_hash'}
# Optional. Written only for a private channel; a public target omits it (see generate_public_collection_plan.py).
PLAN_TARGET_OPTIONAL_KEYS = {'channel_kind'}
CHANNEL_KIND_PRIVATE = 'private'
METADATA_KEYS = {'version', 'scope_sha256', 'team_id', 'channels'}
# Known, harmless keys written by the channel-metadata tool. Their values are not used.
METADATA_OPTIONAL_KEYS = {'generated_at', 'summary'}
# Exact key set of the frozen scope receipt. Only selected_channel_ids is read.
SCOPE_RECEIPT_KEYS = {
    'automatic_join', 'automatic_scope_expansion', 'excluded_archived_channel_ids',
    'excluded_nonmember_channel_ids', 'historical_mapping_sha256', 'historical_mapping_summary',
    'history_metadata_is_current_permission', 'message_bodies_read', 'recorded_at', 'rule',
    'selected_channel_ids', 'slack_team_id', 'source_observed_at', 'source_receipt_sha256',
    'version', 'workspace_id',
}
METADATA_CHANNEL_KEYS = {'id', 'name', 'kind', 'archived', 'bot_member', 'shared'}
ADMISSION_KEYS = {'version', 'collection_plan_sha256', 'checked_at', 'fresh_until', 'channels'}
ADMISSION_CHANNEL_KEYS = {'ordinary_public', 'collector_member'}
REJECTED_NAME_CATEGORIES = {'Cc', 'Cf', 'Cs', 'Co', 'Cn', 'Zl', 'Zp'}

_HEX64 = re.compile(r'[0-9a-f]{64}')
_SLACK_BODY = re.compile(r'[A-Z0-9]+')
_DB_TEAM = re.compile(r'T[A-Z0-9]{8,31}')
_DB_CHANNEL = re.compile(r'C[A-Z0-9]{8,31}')
_UTC = re.compile(r'([0-9]{4})-([0-9]{2})-([0-9]{2})T([0-9]{2}):([0-9]{2}):([0-9]{2})(?:\.([0-9]{1,6}))?Z')
_PSQL_VAR = re.compile(r":'([a-z_][a-z0-9_]*)'")

_CSV_FILES = ('stage_workspace.csv', 'stage_channels.csv', 'stage_existing.csv', 'stage_targets.csv')
_ADMISSION_CSV = 'stage_admissions.csv'

# ---------------------------------------------------------------------------
# Static SQL text. No value is interpolated into any of these strings.
# ---------------------------------------------------------------------------

BODY_SQL = r'''-- 生成物: 公開チャンネル登録の本体（静的SQL）。値は埋め込まず、\copy で固定名のCSVだけを読む。
-- 単独では実行しない。dry.sql / apply.sql から \i で読む。
-- CSVは出力ディレクトリ（psqlのカレントディレクトリ）から相対パスで読む。psql変数は使わない。
-- 事前検査で不一致があれば RAISE EXCEPTION で中止し、何も残さない。

CREATE TEMP TABLE stage_workspace (
    workspace_id uuid NOT NULL,
    slack_team_id text NOT NULL
);
CREATE TEMP TABLE stage_channels (
    slack_channel_id text NOT NULL,
    id uuid NOT NULL,
    name text NOT NULL,
    kind text NOT NULL,
    archived boolean NOT NULL,
    collected boolean NOT NULL
);
CREATE TEMP TABLE stage_existing (
    slack_channel_id text NOT NULL,
    id uuid NOT NULL
);
CREATE TEMP TABLE stage_targets (
    workspace_id uuid NOT NULL,
    channel_id uuid NOT NULL,
    approved_scope text NOT NULL,
    enabled boolean NOT NULL,
    checked_at timestamptz NOT NULL
);

\copy stage_workspace FROM 'stage_workspace.csv' CSV HEADER
\copy stage_channels FROM 'stage_channels.csv' CSV HEADER
\copy stage_existing FROM 'stage_existing.csv' CSV HEADER
\copy stage_targets FROM 'stage_targets.csv' CSV HEADER

-- 投入前の件数。verify.sql が投入後の件数と比較する。
SELECT
    (SELECT count(*) FROM channels) AS channels,
    (SELECT count(*) FROM collection_targets) AS collection_targets,
    (SELECT count(*) FROM memberships) AS memberships,
    (SELECT count(*) FROM membership_sync_state) AS membership_sync_state,
    (SELECT count(*) FROM channel_grants) AS channel_grants,
    (SELECT count(*) FROM workspace_directory_targets) AS workspace_directory_targets,
    (SELECT count(*) FROM sessions) AS sessions,
    (SELECT count(*) FROM public_collection_target_admissions) AS admissions
\gset pre_

CREATE TEMP TABLE pre_snapshot AS
SELECT
    :'pre_channels'::bigint AS channels,
    :'pre_collection_targets'::bigint AS collection_targets,
    :'pre_memberships'::bigint AS memberships,
    :'pre_membership_sync_state'::bigint AS membership_sync_state,
    :'pre_channel_grants'::bigint AS channel_grants,
    :'pre_workspace_directory_targets'::bigint AS workspace_directory_targets,
    :'pre_sessions'::bigint AS sessions,
    :'pre_admissions'::bigint AS admissions;

-- 既存IDの行（--existing-ids）の投入前の値。件数とmd5で保存し、verify.sql が投入後に同じ値かを比べる。
SELECT
    (SELECT count(*) FROM stage_existing AS e
     JOIN channels AS ch ON ch.id = e.id) AS existing_count,
    (SELECT md5(coalesce(string_agg(
            concat_ws('|', ch.id, ch.workspace_id, ch.slack_channel_id, ch.collected,
                      t.approved_scope, t.enabled, t.checked_at),
            ';' ORDER BY ch.id), ''))
     FROM stage_existing AS e
     JOIN channels AS ch ON ch.id = e.id
     LEFT JOIN collection_targets AS t
        ON t.workspace_id = ch.workspace_id AND t.channel_id = ch.id) AS existing_digest
\gset pre_

CREATE TEMP TABLE pre_existing_state AS
SELECT :'pre_existing_count'::bigint AS row_count, :'pre_existing_digest'::text AS digest;

-- 今回新規に入る行（既に同じ行がある場合は数えない）
CREATE TEMP TABLE stage_new_channels AS
SELECT s.* FROM stage_channels AS s
WHERE NOT EXISTS (
    SELECT 1 FROM channels AS c
    WHERE c.workspace_id = (SELECT workspace_id FROM stage_workspace)
      AND c.slack_channel_id = s.slack_channel_id
);
CREATE TEMP TABLE stage_new_targets AS
SELECT t.* FROM stage_targets AS t
WHERE NOT EXISTS (
    SELECT 1 FROM collection_targets AS c
    WHERE c.workspace_id = t.workspace_id AND c.channel_id = t.channel_id
);

-- 事前検査（不一致は中止）
DO $$
BEGIN
    IF (SELECT count(*) FROM stage_workspace) <> 1 THEN
        RAISE EXCEPTION 'precheck_workspace_rows';
    END IF;
    IF NOT EXISTS (
        SELECT 1 FROM workspaces AS w
        JOIN stage_workspace AS s ON s.workspace_id = w.id
        WHERE w.slack_team_id = s.slack_team_id
    ) THEN
        RAISE EXCEPTION 'precheck_workspace_team';
    END IF;
    IF EXISTS (
        SELECT 1 FROM stage_channels
        WHERE kind NOT IN ('public', 'private') OR archived OR NOT collected
            OR name IS NULL OR name = '' OR char_length(name) > 80
            OR name ~ '[[:space:][:cntrl:]]' OR strpos(name, chr(92)) > 0
    ) THEN
        RAISE EXCEPTION 'precheck_channel_policy';
    END IF;
    IF EXISTS (SELECT 1 FROM stage_channels WHERE kind = 'private')
       AND NOT EXISTS (
        SELECT 1 FROM private_channel_policies AS p
        JOIN stage_workspace AS s ON s.workspace_id = p.workspace_id
        WHERE p.enabled
    ) THEN
        RAISE EXCEPTION 'precheck_private_policy';
    END IF;
    IF EXISTS (
        SELECT 1 FROM (
            SELECT slack_channel_id FROM stage_channels
            UNION ALL
            SELECT slack_channel_id FROM stage_existing
        ) AS p
        GROUP BY p.slack_channel_id HAVING count(*) > 1
    ) THEN
        RAISE EXCEPTION 'precheck_duplicate_slack_channel';
    END IF;
    IF EXISTS (
        SELECT 1 FROM (
            SELECT id FROM stage_channels
            UNION ALL
            SELECT id FROM stage_existing
        ) AS p
        GROUP BY p.id HAVING count(*) > 1
    ) THEN
        RAISE EXCEPTION 'precheck_duplicate_channel_id';
    END IF;
    -- 同じSlackチャンネルの既存行のidが計画と違えば中止する。DO NOTHINGで別idを黙って残さないため。
    IF EXISTS (
        SELECT 1 FROM stage_channels AS s
        CROSS JOIN stage_workspace AS w
        JOIN channels AS c
            ON c.workspace_id = w.workspace_id AND c.slack_channel_id = s.slack_channel_id
        WHERE c.id IS DISTINCT FROM s.id
    ) THEN
        RAISE EXCEPTION 'precheck_channel_id_mismatch';
    END IF;
    -- 計画のidが別のチャンネル・別ワークスペースの行に既に使われていれば中止する。
    IF EXISTS (
        SELECT 1 FROM stage_channels AS s
        JOIN channels AS c ON c.id = s.id
        CROSS JOIN stage_workspace AS w
        WHERE c.workspace_id IS DISTINCT FROM w.workspace_id
           OR c.slack_channel_id IS DISTINCT FROM s.slack_channel_id
    ) THEN
        RAISE EXCEPTION 'precheck_channel_uuid_conflict';
    END IF;
    IF EXISTS (
        SELECT 1 FROM stage_existing AS e
        WHERE NOT EXISTS (
            SELECT 1 FROM channels AS c
            WHERE c.workspace_id = (SELECT workspace_id FROM stage_workspace)
              AND c.slack_channel_id = e.slack_channel_id
              AND c.id = e.id
        )
    ) THEN
        RAISE EXCEPTION 'precheck_existing_channel_mismatch';
    END IF;
    IF EXISTS (
        SELECT 1 FROM stage_targets AS t
        WHERE t.workspace_id IS DISTINCT FROM (SELECT workspace_id FROM stage_workspace)
           OR t.approved_scope <> 'messages'
           OR t.enabled
    ) THEN
        RAISE EXCEPTION 'precheck_target_policy';
    END IF;
    -- 既存IDは --pilot-ids の外でも存在と識別子だけ検査する。target行は選択された既存IDだけにある。
    IF EXISTS (
        SELECT 1 FROM stage_existing AS e
        CROSS JOIN stage_workspace AS w
        WHERE NOT EXISTS (
            SELECT 1 FROM collection_targets AS c
            WHERE c.workspace_id = w.workspace_id
              AND c.channel_id = e.id
              AND c.approved_scope = 'messages'
        )
    ) THEN
        RAISE EXCEPTION 'precheck_existing_target_policy';
    END IF;
    IF (SELECT count(*) FROM stage_targets) <> (SELECT count(DISTINCT channel_id) FROM stage_targets)
       OR EXISTS (
            SELECT 1 FROM stage_channels AS s
            WHERE NOT EXISTS (
                SELECT 1 FROM stage_targets AS t WHERE t.channel_id = s.id)
       )
       OR EXISTS (
            SELECT 1 FROM stage_targets AS t
            WHERE t.channel_id NOT IN (
                SELECT id FROM stage_channels
                UNION
                SELECT id FROM stage_existing)
       ) THEN
        RAISE EXCEPTION 'precheck_target_set_mismatch';
    END IF;
END
$$;

-- 本体の投入。既存行は上の事前検査で同一idと確認済みのものだけ DO NOTHING で残る。
INSERT INTO channels (id, workspace_id, slack_channel_id, name, kind, archived, collected)
SELECT s.id, (SELECT workspace_id FROM stage_workspace), s.slack_channel_id, s.name, s.kind, s.archived, s.collected
FROM stage_channels AS s
ON CONFLICT (workspace_id, slack_channel_id) DO NOTHING;

INSERT INTO collection_targets (workspace_id, channel_id, approved_scope, enabled, checked_at)
SELECT t.workspace_id, t.channel_id, t.approved_scope, t.enabled, t.checked_at
FROM stage_targets AS t
ON CONFLICT (workspace_id, channel_id) DO NOTHING;
'''

VERIFY_SQL = r'''-- 生成物: 投入後の検証（静的SQL）。body.sql の直後に \i で読む。不一致は RAISE EXCEPTION で中止する。
DO $$
DECLARE
    planned_count bigint;
    matched_count bigint;
    existing_rows_now bigint;
    existing_digest_now text;
BEGIN
    SELECT count(*) INTO planned_count FROM (
        SELECT slack_channel_id, id FROM stage_channels
        UNION ALL
        SELECT slack_channel_id, id FROM stage_existing
    ) AS p;

    SELECT count(*) INTO matched_count FROM (
        SELECT slack_channel_id, id FROM stage_channels
        UNION ALL
        SELECT slack_channel_id, id FROM stage_existing
    ) AS p
    CROSS JOIN stage_workspace AS w
    JOIN channels AS c
        ON c.workspace_id = w.workspace_id
       AND c.slack_channel_id = p.slack_channel_id
       AND c.id = p.id
    WHERE c.kind IN ('public', 'private')
      AND public.channel_kind_admitted(c.workspace_id, c.kind)
      AND NOT c.archived AND c.collected;
    IF matched_count <> planned_count THEN
        RAISE EXCEPTION 'verify_channel_identity_or_policy';
    END IF;

    IF (SELECT count(*) FROM channels)
       <> (SELECT channels FROM pre_snapshot) + (SELECT count(*) FROM stage_new_channels) THEN
        RAISE EXCEPTION 'verify_channel_count';
    END IF;

    -- 新規投入する目標行（--existing-ids に含まれないもの）だけ、承認範囲と無効状態を要求する。
    -- 既存IDの行は有効のままでよいので、下の既存行検査で投入前後の一致だけを見る。
    SELECT count(*) INTO matched_count
    FROM stage_targets AS t
    JOIN collection_targets AS c
        ON c.workspace_id = t.workspace_id AND c.channel_id = t.channel_id
    WHERE t.channel_id NOT IN (SELECT id FROM stage_existing)
      AND c.approved_scope = 'messages'
      AND NOT c.enabled
      AND c.checked_at IS NOT DISTINCT FROM t.checked_at;
    IF matched_count <> (
        SELECT count(*) FROM stage_targets WHERE channel_id NOT IN (SELECT id FROM stage_existing)
    ) THEN
        RAISE EXCEPTION 'verify_target_policy';
    END IF;

    -- 既存IDの行（channels と collection_targets）は投入の前後で同じ値でなければならない。
    SELECT count(*), md5(coalesce(string_agg(
            concat_ws('|', ch.id, ch.workspace_id, ch.slack_channel_id, ch.collected,
                      t.approved_scope, t.enabled, t.checked_at),
            ';' ORDER BY ch.id), ''))
    INTO existing_rows_now, existing_digest_now
    FROM stage_existing AS e
    JOIN channels AS ch ON ch.id = e.id
    LEFT JOIN collection_targets AS t
        ON t.workspace_id = ch.workspace_id AND t.channel_id = ch.id;
    IF existing_rows_now IS DISTINCT FROM (SELECT row_count FROM pre_existing_state)
       OR existing_digest_now IS DISTINCT FROM (SELECT digest FROM pre_existing_state) THEN
        RAISE EXCEPTION 'verify_existing_rows_changed';
    END IF;

    IF (SELECT count(*) FROM collection_targets)
       <> (SELECT collection_targets FROM pre_snapshot) + (SELECT count(*) FROM stage_new_targets) THEN
        RAISE EXCEPTION 'verify_target_count';
    END IF;

    -- 権限・認可の境界に属する表は、投入の前後で件数が変わってはならない。
    IF (SELECT count(*) FROM memberships) <> (SELECT memberships FROM pre_snapshot) THEN
        RAISE EXCEPTION 'verify_boundary_memberships';
    END IF;
    IF (SELECT count(*) FROM membership_sync_state) <> (SELECT membership_sync_state FROM pre_snapshot) THEN
        RAISE EXCEPTION 'verify_boundary_membership_sync_state';
    END IF;
    IF (SELECT count(*) FROM channel_grants) <> (SELECT channel_grants FROM pre_snapshot) THEN
        RAISE EXCEPTION 'verify_boundary_channel_grants';
    END IF;
    IF (SELECT count(*) FROM workspace_directory_targets)
       <> (SELECT workspace_directory_targets FROM pre_snapshot) THEN
        RAISE EXCEPTION 'verify_boundary_directory_targets';
    END IF;
    IF (SELECT count(*) FROM sessions) <> (SELECT sessions FROM pre_snapshot) THEN
        RAISE EXCEPTION 'verify_boundary_sessions';
    END IF;
    IF (SELECT count(*) FROM public_collection_target_admissions) <> (SELECT admissions FROM pre_snapshot) THEN
        RAISE EXCEPTION 'verify_boundary_admissions';
    END IF;
END
$$;
'''

DRY_SQL = r'''\set ON_ERROR_STOP on
-- 検査実行。読み込みファイルは相対パスなので、必ずこのファイルのあるディレクトリで実行する。
-- 最後の ROLLBACK で変更を破棄する。
BEGIN;
SET LOCAL lock_timeout = '5s';
SET LOCAL statement_timeout = '60s';
\i body.sql
\i verify.sql
ROLLBACK;
'''

APPLY_SQL = r'''\set ON_ERROR_STOP on
-- 注意: ユーザー承認後・バックアップ後のみ実行する。先に dry.sql の検査が成功していること。
-- 読み込みファイルは相対パスなので、必ずこのファイルのあるディレクトリで実行する。
BEGIN;
SET LOCAL lock_timeout = '5s';
SET LOCAL statement_timeout = '60s';
\i body.sql
\i verify.sql
COMMIT;
'''

ADMISSION_WARNING = (
    '-- 投入前レビュー必須。admission は削除も変更もできない（binding変更は拒否される）。\n'
    '-- 承認済みの channels / collection_targets の適用後にだけ実行する。\n'
)

ADMISSIONS_BODY_SQL = ADMISSION_WARNING + r'''-- 生成物: 通常の公開・非公開チャンネルの取込許可（admission）の投入本体（静的SQL）。
-- 単独では実行しない。admissions-dry.sql / admissions-apply.sql から \i で読む。
-- CSVは出力ディレクトリから相対パス（固定名 stage_admissions.csv）で読む。psql変数は使わない。

CREATE TEMP TABLE stage_admissions (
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

\copy stage_admissions FROM 'stage_admissions.csv' CSV HEADER

SELECT
    (SELECT count(*) FROM public_collection_target_admissions) AS admissions,
    (SELECT count(*) FROM channels) AS channels,
    (SELECT count(*) FROM collection_targets) AS collection_targets,
    (SELECT count(*) FROM memberships) AS memberships,
    (SELECT count(*) FROM membership_sync_state) AS membership_sync_state,
    (SELECT count(*) FROM channel_grants) AS channel_grants,
    (SELECT count(*) FROM workspace_directory_targets) AS workspace_directory_targets,
    (SELECT count(*) FROM sessions) AS sessions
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
    :'adm_sessions'::bigint AS sessions;

CREATE TEMP TABLE stage_new_admissions AS
SELECT a.* FROM stage_admissions AS a
WHERE NOT EXISTS (
    SELECT 1 FROM public_collection_target_admissions AS p
    WHERE p.workspace_id = a.workspace_id AND p.channel_id = a.channel_id
);

DO $$
BEGIN
    IF EXISTS (
        SELECT 1 FROM stage_admissions
        WHERE channel_kind NOT IN ('public', 'private')
    ) THEN
        RAISE EXCEPTION 'precheck_admission_kind';
    END IF;
    IF EXISTS (
        SELECT 1 FROM stage_admissions
        WHERE NOT ordinary_public OR NOT collector_member
    ) THEN
        RAISE EXCEPTION 'precheck_admission_flags';
    END IF;
    IF EXISTS (
        SELECT 1 FROM stage_admissions
        WHERE fresh_until <= clock_timestamp() OR fresh_until <= checked_at
            OR checked_at > clock_timestamp()
            OR fresh_until - clock_timestamp() > interval '7 days'
    ) THEN
        RAISE EXCEPTION 'precheck_admission_freshness';
    END IF;
    IF EXISTS (
        SELECT 1 FROM stage_admissions AS a
        WHERE NOT EXISTS (
            SELECT 1 FROM channels AS c
            JOIN workspaces AS w ON w.id = c.workspace_id
            JOIN collection_targets AS t
                ON t.workspace_id = c.workspace_id AND t.channel_id = c.id
            WHERE c.workspace_id = a.workspace_id
              AND c.id = a.channel_id
              AND c.slack_channel_id = a.slack_channel_id
              AND w.slack_team_id = a.slack_team_id
              AND t.approved_scope = 'messages'
              AND c.kind = a.channel_kind
              AND public.channel_kind_admitted(c.workspace_id, c.kind)
        )
    ) THEN
        RAISE EXCEPTION 'precheck_admission_binding';
    END IF;
    IF EXISTS (
        SELECT 1 FROM public_collection_target_admissions AS p
        JOIN stage_admissions AS a
            ON a.workspace_id = p.workspace_id AND a.channel_id = p.channel_id
        WHERE (p.slack_team_id, p.slack_channel_id, p.mapping_evidence_hash, p.collection_plan_sha256,
               p.channel_kind)
            IS DISTINCT FROM
            (a.slack_team_id, a.slack_channel_id, a.mapping_evidence_hash, a.collection_plan_sha256,
             a.channel_kind)
    ) THEN
        RAISE EXCEPTION 'precheck_admission_existing_binding';
    END IF;
    IF (SELECT count(*) FROM stage_admissions) <> (SELECT count(DISTINCT channel_id) FROM stage_admissions) THEN
        RAISE EXCEPTION 'precheck_admission_duplicate';
    END IF;
END
$$;

INSERT INTO public_collection_target_admissions (
    workspace_id, channel_id, slack_team_id, slack_channel_id, mapping_evidence_hash,
    collection_plan_sha256, channel_kind, ordinary_public, collector_member, checked_at, fresh_until)
SELECT
    workspace_id, channel_id, slack_team_id, slack_channel_id, mapping_evidence_hash,
    collection_plan_sha256, channel_kind, ordinary_public, collector_member, checked_at, fresh_until
FROM stage_admissions
ON CONFLICT (workspace_id, channel_id) DO NOTHING;
'''

ADMISSIONS_VERIFY_SQL = ADMISSION_WARNING + r'''-- 生成物: admission 投入後の検証（静的SQL）。admissions-body.sql の直後に \i で読む。
DO $$
DECLARE
    matched_count bigint;
BEGIN
    SELECT count(*) INTO matched_count
    FROM stage_admissions AS a
    JOIN public_collection_target_admissions AS p
        ON p.workspace_id = a.workspace_id AND p.channel_id = a.channel_id
    WHERE (p.slack_team_id, p.slack_channel_id, p.mapping_evidence_hash, p.collection_plan_sha256,
           p.channel_kind, p.ordinary_public, p.collector_member, p.checked_at, p.fresh_until)
        = (a.slack_team_id, a.slack_channel_id, a.mapping_evidence_hash, a.collection_plan_sha256,
           a.channel_kind, a.ordinary_public, a.collector_member, a.checked_at, a.fresh_until);
    IF matched_count <> (SELECT count(*) FROM stage_admissions) THEN
        RAISE EXCEPTION 'verify_admission_binding';
    END IF;
    IF (SELECT count(*) FROM public_collection_target_admissions)
       <> (SELECT admissions FROM adm_snapshot) + (SELECT count(*) FROM stage_new_admissions) THEN
        RAISE EXCEPTION 'verify_admission_count';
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
'''

ADMISSIONS_DRY_SQL = ADMISSION_WARNING + r'''\set ON_ERROR_STOP on
-- 検査実行。読み込みファイルは相対パスなので、必ずこのファイルのあるディレクトリで実行する。
BEGIN;
SET LOCAL lock_timeout = '5s';
SET LOCAL statement_timeout = '60s';
\i admissions-body.sql
\i admissions-verify.sql
ROLLBACK;
'''

ADMISSIONS_APPLY_SQL = ADMISSION_WARNING + r'''\set ON_ERROR_STOP on
-- 注意: 投入前レビュー済み・ユーザー承認後・バックアップ後のみ実行する。先に admissions-dry.sql が成功していること。
BEGIN;
SET LOCAL lock_timeout = '5s';
SET LOCAL statement_timeout = '60s';
\i admissions-body.sql
\i admissions-verify.sql
COMMIT;
'''

_FORBIDDEN = re.compile(
    r'\b(DELETE|TRUNCATE|DROP|ALTER|GRANT|REVOKE|UPDATE|VALUES|CREATE\s+ROLE|SET\s+ROLE|DO\s+UPDATE)\b'
    r'|\bCOPY\s+\S+\s+TO\b|\\copy\s+\S+\s+TO\b',
    re.IGNORECASE,
)
_CONNECTION_OR_SECRET = re.compile(
    r'postgres(ql)?://|password|passwd|host\s*=|dbname\s*=|sslmode|PG[A-Z]+\s*=',
    re.IGNORECASE,
)
_LITERAL_UUID = re.compile(r'[0-9a-fA-F]{8}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{12}')
_LITERAL_SLACK_ID = re.compile(r'\b[CTU](?=[A-Z0-9]*[0-9])[A-Z0-9]{8,31}\b')
_COPY_LINE = re.compile(r"\\copy (stage_(?:workspace|channels|existing|targets)) FROM '\1\.csv' CSV HEADER")
_COPY_ADMISSION_LINE = re.compile(r"\\copy stage_admissions FROM 'stage_admissions\.csv' CSV HEADER")


class Rejected(Exception):
    """Carries a short, identifier-free rejection code."""


def require(condition, code):
    if not condition:
        raise Rejected(code)


def canonical_json(value):
    return json.dumps(value, sort_keys=True, ensure_ascii=True, separators=(',', ':'),
                      allow_nan=False).encode('utf-8')


def sha256_hex(data):
    return hashlib.sha256(data).hexdigest()


def database_logical_hash(identity):
    # Same formula as scripts/generate_public_collection_plan.py and the Rust runtime.
    return sha256_hex(canonical_json([DATABASE_DOMAIN, identity]))


def encode_document(doc):
    return (json.dumps(doc, sort_keys=True, indent=2, ensure_ascii=True, allow_nan=False) + '\n').encode('utf-8')


def is_hex64(value):
    return type(value) is str and _HEX64.fullmatch(value) is not None


def canonical_uuid(value):
    require(type(value) is str, 'uuid_invalid')
    try:
        parsed = uuid.UUID(value)
    except ValueError:
        raise Rejected('uuid_invalid') from None
    require(str(parsed) == value and parsed.int != 0, 'uuid_invalid')
    return value


def is_slack_id(value, prefix):
    return (type(value) is str and _SLACK_BODY.fullmatch(value) is not None
            and 9 <= len(value) <= 32 and value[0] == prefix)


def require_slack_id(value, prefix, code):
    require(is_slack_id(value, prefix), code)


def parse_utc(value, code):
    require(type(value) is str, code)
    match = _UTC.fullmatch(value)
    require(match is not None, code)
    fraction = (match.group(7) or '').ljust(6, '0')
    try:
        return datetime.datetime(
            int(match.group(1)), int(match.group(2)), int(match.group(3)),
            int(match.group(4)), int(match.group(5)), int(match.group(6)),
            int(fraction), tzinfo=datetime.timezone.utc)
    except ValueError:
        raise Rejected(code) from None


def format_utc(moment):
    return moment.strftime('%Y-%m-%dT%H:%M:%S') + f'.{moment.microsecond:06d}Z'


def validate_channel_name(value):
    require(type(value) is str and 1 <= len(value) <= MAX_CHANNEL_NAME_CHARS, 'channel_name_invalid')
    require(value == value.strip(), 'channel_name_invalid')
    for character in value:
        require(character != '\\' and not character.isspace()
                and unicodedata.category(character) not in REJECTED_NAME_CATEGORIES,
                'channel_name_invalid')


def read_pinned_input(path_text, expected_sha256):
    require(type(path_text) is str and os.path.isabs(path_text), 'input_path_invalid')
    require(is_hex64(expected_sha256), 'input_sha256_invalid')
    require_outside_repository(path_text, 'input_inside_repository')
    fd = os.open(path_text, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK | os.O_CLOEXEC)
    try:
        before = os.fstat(fd)
        require(stat.S_ISREG(before.st_mode) and 0 < before.st_size <= MAX_INPUT_BYTES, 'input_file_invalid')
        with os.fdopen(fd, 'rb', closefd=False) as handle:
            data = handle.read(MAX_INPUT_BYTES + 1)
        after = os.fstat(fd)
    finally:
        os.close(fd)
    require(len(data) == before.st_size
            and (before.st_size, before.st_mtime_ns, before.st_ino)
            == (after.st_size, after.st_mtime_ns, after.st_ino), 'input_file_changed')
    require(sha256_hex(data) == expected_sha256, 'input_sha256_mismatch')
    return data


def require_outside_repository(path_text, code):
    real = os.path.realpath(path_text)
    repo = str(REPO_ROOT)
    require(not (real == repo or real.startswith(repo + os.sep)), code)


def _no_duplicate_keys(pairs):
    result = {}
    for key, value in pairs:
        require(key not in result, 'duplicate_json_key')
        result[key] = value
    return result


def _reject_nonfinite(_):
    raise Rejected('nonfinite_json')


def parse_json(data):
    try:
        return json.loads(data.decode('utf-8'), object_pairs_hook=_no_duplicate_keys,
                          parse_constant=_reject_nonfinite)
    except Rejected:
        raise
    except (UnicodeDecodeError, ValueError, RecursionError):
        raise Rejected('json_invalid') from None


def validate_id_values(ids, label, minimum):
    require(type(ids) is list and minimum <= len(ids) <= MAX_TARGETS, label + '_count')
    for slack_id in ids:
        require_slack_id(slack_id, 'C', label + '_channel_id_invalid')
    require(len(set(ids)) == len(ids), label + '_duplicate')
    return sorted(ids)


def load_id_list(data, label, minimum):
    doc = parse_json(data)
    require(type(doc) is dict and set(doc) == SCOPE_KEYS, label + '_fields')
    return validate_id_values(doc['slack_channel_ids'], label, minimum)


def load_scope_ids(data):
    """--scope accepts the plain ID list or the frozen receipt. The form is chosen by exact key names."""
    doc = parse_json(data)
    require(type(doc) is dict, 'scope_fields')
    keys = set(doc)
    require(not ({'slack_channel_ids', 'selected_channel_ids'} <= keys), 'scope_format_ambiguous')
    if keys == SCOPE_KEYS:
        ids = doc['slack_channel_ids']
    elif keys == SCOPE_RECEIPT_KEYS:
        ids = doc['selected_channel_ids']
    else:
        raise Rejected('scope_fields')
    return validate_id_values(ids, 'scope', 1)


def parse_channel_metadata(data, scope_set, scope_sha, team):
    doc = parse_json(data)
    keys = set(doc) if type(doc) is dict else set()
    require(METADATA_KEYS <= keys <= METADATA_KEYS | METADATA_OPTIONAL_KEYS, 'metadata_fields')
    if 'generated_at' in keys:
        require(type(doc['generated_at']) is str, 'metadata_generated_at_invalid')
    if 'summary' in keys:
        require(type(doc['summary']) is dict, 'metadata_summary_invalid')
    require(type(doc['version']) is int and doc['version'] == METADATA_VERSION, 'metadata_version')
    require(doc['scope_sha256'] == scope_sha, 'metadata_scope_sha_mismatch')
    require(doc['team_id'] == team, 'metadata_team_mismatch')
    entries = doc['channels']
    require(type(entries) is list and len(entries) <= MAX_TARGETS, 'metadata_channels_invalid')
    result = {}
    for entry in entries:
        require(type(entry) is dict and set(entry) == METADATA_CHANNEL_KEYS, 'metadata_channel_fields')
        slack_id = entry['id']
        require_slack_id(slack_id, 'C', 'metadata_channel_id_invalid')
        require(slack_id not in result, 'metadata_duplicate_channel')
        validate_channel_name(entry['name'])
        require(type(entry['kind']) is str, 'metadata_kind_invalid')
        for key in ('archived', 'bot_member', 'shared'):
            require(type(entry[key]) is bool, 'metadata_flag_invalid')
        result[slack_id] = entry
    require(set(result) == scope_set, 'metadata_scope_mismatch')
    return result


def validate_plan_document(doc):
    """Mirror of PublicCollectionPlan::validate plus deny_unknown_fields. Returns the target list."""
    require(type(doc) is dict and set(doc) == PLAN_KEYS, 'plan_fields')
    require(type(doc['version']) is int and doc['version'] == PLAN_VERSION, 'plan_version')
    canonical_uuid(doc['database_identity'])
    canonical_uuid(doc['workspace_id'])
    require_slack_id(doc['slack_team_id'], 'T', 'plan_team_invalid')
    require(is_hex64(doc['db_logical_hash']), 'plan_hash_invalid')
    require(doc['db_logical_hash'] == database_logical_hash(doc['database_identity']),
            'database_identity_hash_mismatch')
    targets = doc['targets']
    require(type(targets) is list and 1 <= len(targets) <= MAX_TARGETS, 'plan_target_count')
    internal, external = set(), set()
    for target in targets:
        require(type(target) is dict
                and PLAN_TARGET_KEYS <= set(target) <= PLAN_TARGET_KEYS | PLAN_TARGET_OPTIONAL_KEYS,
                'plan_target_fields')
        if 'channel_kind' in target:
            require(target['channel_kind'] == CHANNEL_KIND_PRIVATE, 'plan_target_kind_invalid')
        canonical_uuid(target['workspace_id'])
        canonical_uuid(target['channel_id'])
        require_slack_id(target['slack_team_id'], 'T', 'plan_target_invalid')
        require_slack_id(target['slack_channel_id'], 'C', 'plan_target_invalid')
        require(is_hex64(target['mapping_evidence_hash']), 'plan_target_invalid')
        require(target['workspace_id'] == doc['workspace_id']
                and target['slack_team_id'] == doc['slack_team_id'], 'plan_scope_mismatch')
        require(target['channel_id'] not in internal and target['slack_channel_id'] not in external,
                'plan_duplicate_target')
        internal.add(target['channel_id'])
        external.add(target['slack_channel_id'])
    return targets


def parse_admission_facts(data, plan_sha, checked_at, now, selected):
    doc = parse_json(data)
    require(type(doc) is dict and set(doc) == ADMISSION_KEYS, 'admission_facts_fields')
    require(type(doc['version']) is int and doc['version'] == ADMISSION_FACTS_VERSION,
            'admission_facts_version')
    require(doc['collection_plan_sha256'] == plan_sha, 'admission_plan_sha_mismatch')
    require(parse_utc(doc['checked_at'], 'admission_time_invalid') == checked_at,
            'admission_checked_at_mismatch')
    require(checked_at < now, 'admission_checked_at_in_future')
    fresh_until = parse_utc(doc['fresh_until'], 'admission_time_invalid')
    require(fresh_until > checked_at, 'admission_fresh_until_invalid')
    require(fresh_until > now, 'admission_fresh_until_expired')
    require(fresh_until - now <= ADMISSION_MAX_VALIDITY, 'admission_fresh_until_too_long')
    channels = doc['channels']
    require(type(channels) is dict and set(channels) == set(selected), 'admission_channel_set_mismatch')
    for slack_id in selected:
        entry = channels[slack_id]
        require(type(entry) is dict and set(entry) == ADMISSION_CHANNEL_KEYS, 'admission_channel_fields')
        require(type(entry['ordinary_public']) is bool and type(entry['collector_member']) is bool,
                'admission_flag_invalid')
        require(entry['ordinary_public'] is True, 'admission_not_ordinary_public')
        require(entry['collector_member'] is True, 'admission_not_collector_member')
    return fresh_until


def check_output_directory(path_text):
    require(type(path_text) is str and os.path.isabs(path_text), 'output_dir_invalid')
    require_outside_repository(path_text, 'output_inside_repository')
    real = os.path.realpath(path_text)
    require(real == path_text, 'output_dir_symlink_or_noncanonical')
    try:
        info = os.lstat(path_text)
    except OSError:
        raise Rejected('output_dir_missing') from None
    require(stat.S_ISDIR(info.st_mode) and stat.S_IMODE(info.st_mode) == 0o700
            and info.st_uid == os.geteuid(), 'output_dir_permissions')


def write_outputs(out_dir, outputs):
    for name in outputs:
        require(not os.path.lexists(os.path.join(out_dir, name)), 'output_exists')
    created = []
    try:
        for name, data in outputs.items():
            path = os.path.join(out_dir, name)
            fd = os.open(path, os.O_WRONLY | os.O_CREAT | os.O_EXCL | os.O_NOFOLLOW | os.O_CLOEXEC, 0o600)
            with os.fdopen(fd, 'wb') as handle:
                created.append(path)
                os.fchmod(handle.fileno(), 0o600)
                handle.write(data)
                handle.flush()
                os.fsync(handle.fileno())
    except BaseException:
        for path in created:
            try:
                os.unlink(path)
            except OSError:
                pass
        raise
    for name, data in outputs.items():
        path = os.path.join(out_dir, name)
        fd = os.open(path, os.O_RDONLY | os.O_NOFOLLOW | os.O_CLOEXEC)
        try:
            info = os.fstat(fd)
            require(stat.S_ISREG(info.st_mode) and info.st_nlink == 1 and stat.S_IMODE(info.st_mode) == 0o600
                    and info.st_uid == os.geteuid(), 'readback_permissions')
            with os.fdopen(fd, 'rb', closefd=False) as handle:
                require(handle.read(len(data) + 1) == data, 'readback_mismatch')
        finally:
            os.close(fd)


def csv_bytes(header, rows):
    buffer = io.StringIO()
    writer = csv.writer(buffer, quoting=csv.QUOTE_MINIMAL, lineterminator='\n')
    writer.writerow(header)
    for row in rows:
        writer.writerow(row)
    return buffer.getvalue().encode('utf-8')


def csv_rows(data):
    return list(csv.reader(io.StringIO(data.decode('utf-8'), newline='')))


def static_sql_violations(name, text):
    """Return rule names broken by one generated SQL file. Empty list means it passes."""
    problems = []
    if _FORBIDDEN.search(text):
        problems.append('forbidden_statement')
    if _CONNECTION_OR_SECRET.search(text):
        problems.append('connection_or_secret_text')
    if _LITERAL_UUID.search(text) or _LITERAL_SLACK_ID.search(text):
        problems.append('literal_identifier')
    for variable in _PSQL_VAR.findall(text):
        if not (variable.startswith('pre_') or variable.startswith('adm_')):
            problems.append('unknown_psql_variable')
    for line in text.splitlines():
        if line.startswith('\\copy') and not (_COPY_LINE.fullmatch(line) or _COPY_ADMISSION_LINE.fullmatch(line)):
            problems.append('unexpected_copy_line')
    lines = [line.strip() for line in text.splitlines() if line.strip() and not line.strip().startswith('--')]
    upper = text.upper()
    if name in ('dry.sql', 'admissions-dry.sql'):
        if re.search(r'\bCOMMIT\b', upper) or lines[-1] != 'ROLLBACK;' or 'BEGIN;' not in upper:
            problems.append('dry_transaction_shape')
    elif name in ('apply.sql', 'admissions-apply.sql'):
        if lines[-1] != 'COMMIT;' or 'BEGIN;' not in upper or re.search(r'\bROLLBACK\b', upper):
            problems.append('apply_transaction_shape')
    else:
        # PL/pgSQL DO blocks legitimately contain BEGIN; only statement-level control is rejected.
        if re.search(r'^\s*(BEGIN|COMMIT|ROLLBACK)\s*;', text, re.IGNORECASE | re.MULTILINE):
            problems.append('transaction_control_outside_runner')
    return problems


def plan_channel_kind(target):
    """The kind a plan target was approved as: 'private' only when the plan says so."""
    return CHANNEL_KIND_PRIVATE if target.get('channel_kind') == CHANNEL_KIND_PRIVATE else 'public'


def admission_row_from_plan(target, workspace_id, team, plan_sha, checked_text, fresh_text):
    """Build one admission row from the plan record and check every binding field against it."""
    row = [
        workspace_id, target['channel_id'], team, target['slack_channel_id'],
        target['mapping_evidence_hash'], plan_sha, plan_channel_kind(target), 'true', 'true',
        checked_text, fresh_text,
    ]
    require(row[0] == target['workspace_id'] and row[1] == target['channel_id']
            and row[2] == target['slack_team_id'] and row[3] == target['slack_channel_id']
            and row[4] == target['mapping_evidence_hash'] and row[5] == plan_sha,
            'admission_binding_mismatch')
    require(_DB_TEAM.fullmatch(row[2]) is not None and _DB_CHANNEL.fullmatch(row[3]) is not None,
            'admission_binding_mismatch')
    require(is_hex64(row[4]) and is_hex64(row[5]), 'admission_binding_mismatch')
    require(row[6] in ('public', CHANNEL_KIND_PRIVATE), 'admission_binding_mismatch')
    return row


def generate(args, now=None):
    now = now or datetime.datetime.now(datetime.timezone.utc)
    check_output_directory(args.out_dir)
    require(args.include_admissions == (args.admission_facts is not None), 'admission_flags_invalid')
    require((args.admission_facts is None) == (args.admission_facts_sha256 is None), 'admission_sha_required')
    require((args.pilot_ids is None) == (args.pilot_ids_sha256 is None), 'pilot_sha_required')
    require((args.existing_ids is None) == (args.existing_ids_sha256 is None), 'existing_sha_required')

    checked_at = parse_utc(args.checked_at, 'checked_at_invalid')
    require(checked_at < now, 'checked_at_in_future')
    checked_text = format_utc(checked_at)

    scope_ids = load_scope_ids(read_pinned_input(args.scope, args.scope_sha256))
    scope_set = set(scope_ids)

    plan_bytes = read_pinned_input(args.plan, args.plan_sha256)
    plan_doc = parse_json(plan_bytes)
    plan_targets = validate_plan_document(plan_doc)
    plan_sha = args.plan_sha256
    workspace_id = plan_doc['workspace_id']
    team = plan_doc['slack_team_id']
    plan_by_slack = {target['slack_channel_id']: target for target in plan_targets}
    require(set(plan_by_slack) == scope_set, 'plan_scope_mismatch')

    metadata = parse_channel_metadata(
        read_pinned_input(args.channel_metadata, args.channel_metadata_sha256),
        scope_set, args.scope_sha256, team)

    selected = scope_ids
    if args.pilot_ids is not None:
        selected = load_id_list(read_pinned_input(args.pilot_ids, args.pilot_ids_sha256), 'pilot', 1)
        require(set(selected) <= scope_set, 'pilot_outside_scope')
    selected_set = set(selected)

    existing = []
    if args.existing_ids is not None:
        existing = load_id_list(read_pinned_input(args.existing_ids, args.existing_ids_sha256), 'existing', 0)
        require(set(existing) <= scope_set, 'existing_outside_scope')
    existing_set = set(existing)
    existing_selected = [slack_id for slack_id in selected if slack_id in existing_set]
    new_ids = [slack_id for slack_id in selected if slack_id not in existing_set]

    for slack_id in selected:
        entry = metadata[slack_id]
        kind = plan_channel_kind(plan_by_slack[slack_id])
        require(entry['kind'] == kind,
                'channel_kind_not_public' if kind == 'public' else 'channel_kind_not_private')
        require(entry['archived'] is False, 'channel_archived')
        if kind == CHANNEL_KIND_PRIVATE:
            require(entry['bot_member'] is True and entry['shared'] is False,
                    'private_channel_not_bot_member')

    fresh_text = None
    if args.include_admissions:
        fresh_until = parse_admission_facts(
            read_pinned_input(args.admission_facts, args.admission_facts_sha256),
            plan_sha, checked_at, now, selected)
        fresh_text = format_utc(fresh_until)
        for slack_id in selected:
            entry = metadata[slack_id]
            require(entry['kind'] == plan_channel_kind(plan_by_slack[slack_id])
                    and entry['archived'] is False
                    and entry['shared'] is False and entry['bot_member'] is True,
                    'admission_metadata_mismatch')

    workspace_rows = [[workspace_id, team]]
    channel_rows = [
        [slack_id, plan_by_slack[slack_id]['channel_id'], metadata[slack_id]['name'],
         plan_channel_kind(plan_by_slack[slack_id]), 'false', 'true']
        for slack_id in new_ids
    ]
    # Every listed existing ID is verified in SQL (present, same id, target row, unchanged),
    # even when --pilot-ids leaves it out of this run. Only selected ones get a target row.
    existing_rows = [[slack_id, plan_by_slack[slack_id]['channel_id']] for slack_id in existing]
    target_rows = [
        [workspace_id, plan_by_slack[slack_id]['channel_id'], 'messages', 'false', checked_text]
        for slack_id in selected
    ]
    outputs = {
        'stage_workspace.csv': csv_bytes(['workspace_id', 'slack_team_id'], workspace_rows),
        'stage_channels.csv': csv_bytes(
            ['slack_channel_id', 'id', 'name', 'kind', 'archived', 'collected'], channel_rows),
        'stage_existing.csv': csv_bytes(['slack_channel_id', 'id'], existing_rows),
        'stage_targets.csv': csv_bytes(
            ['workspace_id', 'channel_id', 'approved_scope', 'enabled', 'checked_at'], target_rows),
        'body.sql': BODY_SQL.encode('utf-8'),
        'verify.sql': VERIFY_SQL.encode('utf-8'),
        'dry.sql': DRY_SQL.encode('utf-8'),
        'apply.sql': APPLY_SQL.encode('utf-8'),
    }

    admission_count = 0
    if args.include_admissions:
        admission_rows = [
            admission_row_from_plan(plan_by_slack[slack_id], workspace_id, team, plan_sha,
                                    checked_text, fresh_text)
            for slack_id in selected
        ]
        admission_count = len(admission_rows)
        outputs[_ADMISSION_CSV] = csv_bytes(
            ['workspace_id', 'channel_id', 'slack_team_id', 'slack_channel_id', 'mapping_evidence_hash',
             'collection_plan_sha256', 'channel_kind', 'ordinary_public', 'collector_member',
             'checked_at', 'fresh_until'],
            admission_rows)
        outputs['admissions-body.sql'] = ADMISSIONS_BODY_SQL.encode('utf-8')
        outputs['admissions-verify.sql'] = ADMISSIONS_VERIFY_SQL.encode('utf-8')
        outputs['admissions-dry.sql'] = ADMISSIONS_DRY_SQL.encode('utf-8')
        outputs['admissions-apply.sql'] = ADMISSIONS_APPLY_SQL.encode('utf-8')

    # Read the generated CSV back and compare with the rows that were intended.
    require(csv_rows(outputs['stage_workspace.csv']) == [['workspace_id', 'slack_team_id']] + workspace_rows,
            'csv_readback_mismatch')
    require(csv_rows(outputs['stage_channels.csv'])[1:] == channel_rows, 'csv_readback_mismatch')
    require(csv_rows(outputs['stage_targets.csv'])[1:] == target_rows, 'csv_readback_mismatch')
    require(csv_rows(outputs['stage_existing.csv'])[1:] == existing_rows, 'csv_readback_mismatch')
    for name, data in outputs.items():
        if name.endswith('.sql'):
            require(not static_sql_violations(name, data.decode('utf-8')), 'generated_sql_static_check')

    output_hashes = {name: sha256_hex(data) for name, data in sorted(outputs.items())}
    warnings = []
    if args.pilot_ids is not None:
        if len(selected) < SMALL_PILOT_THRESHOLD:
            warnings.append('small_pilot_sample')
        if len(selected) < len(scope_ids):
            warnings.append('partial_selection_remaining_scope_not_staged')
    if existing:
        warnings.append('existing_rows_verified_not_inserted')
    if len(existing) != len(existing_selected):
        warnings.append('existing_outside_selection_verified_only')
    receipt = {
        'schema': 'owner-channel-sql-generation-receipt-safe-v1',
        'tool_revision': TOOL_REVISION,
        'generated_at_utc': now.strftime('%Y-%m-%dT%H:%M:%SZ'),
        'checked_at_utc': checked_text,
        'execution': {
            'sql_executed_by_tool': False,
            'dry_run_file': 'dry.sql',
            'apply_file': 'apply.sql',
            'dry_run_before_apply': True,
            'approval_required_before_apply': True,
        },
        'input_sha256': {
            'scope': args.scope_sha256,
            'channel_metadata': args.channel_metadata_sha256,
            'plan': plan_sha,
            'pilot_ids': args.pilot_ids_sha256,
            'existing_ids': args.existing_ids_sha256,
            'admission_facts': args.admission_facts_sha256,
        },
        'counts': {
            'scope_channels': len(scope_ids),
            'selected_channels': len(selected),
            'existing_selected': len(existing_selected),
            'new_channels': len(new_ids),
            'targets': len(target_rows),
            'admissions': admission_count,
        },
        'include_admissions': bool(args.include_admissions),
        'pilot_used': args.pilot_ids is not None,
        'warnings': warnings,
        'outputs_sha256': output_hashes,
        'validation': {
            'inputs_sha256': 'passed',
            'plan': 'passed',
            'channel_metadata': 'passed',
            'csv_readback': 'passed',
            'sql_static': 'passed',
            'readback': 'passed',
            'sql_execution': 'not_run',
            'database_precheck': 'not_run',
        },
    }
    receipt_bytes = encode_document(receipt)
    outputs[RECEIPT_NAME] = receipt_bytes
    write_outputs(args.out_dir, outputs)
    return receipt


def _uuid(value):
    try:
        return canonical_uuid(value)
    except Rejected:
        raise argparse.ArgumentTypeError('uuid_invalid') from None


def build_parser():
    parser = argparse.ArgumentParser(
        description=__doc__,
        formatter_class=argparse.RawDescriptionHelpFormatter,
        epilog=(
            'Pinned inputs: every file path is absolute and paired with its SHA-256. '
            'Paths inside this repository are rejected. Run dry.sql before apply.sql.'
        ),
    )
    parser.add_argument('--scope', required=True)
    parser.add_argument('--scope-sha256', required=True)
    parser.add_argument('--channel-metadata', required=True)
    parser.add_argument('--channel-metadata-sha256', required=True)
    parser.add_argument('--plan', required=True)
    parser.add_argument('--plan-sha256', required=True)
    parser.add_argument('--checked-at', required=True, help='RFC3339 UTC, e.g. 2026-10-10T00:00:00Z')
    parser.add_argument('--pilot-ids', default=None)
    parser.add_argument('--pilot-ids-sha256', default=None)
    parser.add_argument('--existing-ids', default=None)
    parser.add_argument('--existing-ids-sha256', default=None)
    parser.add_argument('--include-admissions', action='store_true')
    parser.add_argument('--admission-facts', default=None)
    parser.add_argument('--admission-facts-sha256', default=None)
    parser.add_argument('--out-dir', required=True, help='existing owner-0700 absolute directory outside the repository')
    return parser


def main(argv=None):
    args = build_parser().parse_args(argv)
    try:
        receipt = generate(args)
    except Rejected as error:
        print(f'owner channel SQL generation rejected: {error.args[0]}', file=sys.stderr)
        return 2
    except (OSError, ValueError, TypeError, KeyError, OverflowError, RecursionError):
        print('owner channel SQL generation rejected: input_or_filesystem', file=sys.stderr)
        return 2
    print(json.dumps({
        'counts': receipt['counts'],
        'validation': receipt['validation'],
        'warnings': receipt['warnings'],
    }, sort_keys=True))
    return 0


if __name__ == '__main__':
    sys.exit(main())
