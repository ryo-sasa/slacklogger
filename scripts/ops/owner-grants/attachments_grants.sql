-- 所有者による権限付与（migration ではない。_sqlx_migrations には載せない）。
--
-- 対象: 0024（添付の暗号化保存）。次を付与する。データ（行）は変えない。
--   1. 取り込みのロール slacklogger_attachment_importer
--      （slacklogger-attachments import・verify・list・skip-ids・extract・prune-access-log）：
--      添付の台帳への登録と公開に使う読み書きだけ。行の削除は、配信の記録の
--      1 年を過ぎた行だけ（若い行の削除は表の trigger が拒否する）。読めるのは occurred_at だけ。
--      messages の UPDATE は updated_at の列だけ。公開の前に行を
--      SELECT ... FOR UPDATE で固定するのに、UPDATE の権限が 1 列以上必要なため。
--   2. Web のロール slacklogger_trial_web：台帳の SELECT と、一覧と配信で読む files の列の SELECT。
-- Web への配信の記録の INSERT は付けない。attachments_web_log_grant.sql で、
-- 新しい Web に切り替える直前に付ける。今の Web は、この INSERT があると起動できない。
--
-- 前提: 2 つのロールがあること。取り込みのロールは所有者が別に作る:
--   CREATE ROLE slacklogger_attachment_importer LOGIN NOSUPERUSER NOCREATEDB
--       NOCREATEROLE NOINHERIT NOREPLICATION NOBYPASSRLS;
--   パスワードは \password で設定し、このリポジトリに書かない。
--
-- 実行（所有者 slacklogger_owner、接続先は運用の手順のとおり）:
--   確認のみ（最後に ROLLBACK）: psql "$OWNER_URL" -X -v ON_ERROR_STOP=1 -f <このファイル>
--   適用（COMMIT）:             psql "$OWNER_URL" -X -v ON_ERROR_STOP=1 -v apply=1 -f <このファイル>
-- lock_timeout は 5 秒。ロックが取れなければ何も変えずに中止する。

\set ON_ERROR_STOP on
BEGIN;
SET LOCAL lock_timeout = '5s';
SET LOCAL statement_timeout = '30s';

DO $$
DECLARE
    r text;
BEGIN
    FOREACH r IN ARRAY ARRAY['slacklogger_attachment_importer', 'slacklogger_trial_web'] LOOP
        IF NOT EXISTS (SELECT 1 FROM pg_roles WHERE rolname = r) THEN
            RAISE EXCEPTION 'required role is missing' USING ERRCODE = '42704';
        END IF;
    END LOOP;
    IF EXISTS (SELECT 1 FROM pg_roles WHERE rolname = 'slacklogger_attachment_importer'
               AND (rolsuper OR rolcreaterole OR rolcreatedb OR rolreplication OR rolbypassrls))
    THEN
        RAISE EXCEPTION 'importer role has elevated attributes' USING ERRCODE = 'P0001';
    END IF;
END
$$;

GRANT USAGE ON SCHEMA public TO slacklogger_attachment_importer;
GRANT SELECT ON public.files, public.messages, public.message_files,
    public.message_unresolved_files, public.jobs, public.file_objects,
    public.file_object_uuid_allocations, public.file_object_uuid_registry
    TO slacklogger_attachment_importer;
GRANT UPDATE (object_ref, checksum, crypto_format, key_version, state, unavailable_reason,
    updated_at) ON public.files TO slacklogger_attachment_importer;
GRANT UPDATE (updated_at) ON public.messages TO slacklogger_attachment_importer;
GRANT INSERT ON public.jobs, public.file_objects, public.file_object_uuid_allocations
    TO slacklogger_attachment_importer;
GRANT UPDATE (state, lease_token, lease_expires_at, worker_id, workspace_id, channel_id,
    message_id, payload, attempts, error_code, completed_at, updated_at)
    ON public.jobs TO slacklogger_attachment_importer;
GRANT UPDATE (hold_reason, verified_at) ON public.file_objects
    TO slacklogger_attachment_importer;

GRANT DELETE ON public.file_access_log TO slacklogger_attachment_importer;
GRANT SELECT (occurred_at) ON public.file_access_log TO slacklogger_attachment_importer;

GRANT SELECT ON public.file_objects TO slacklogger_trial_web;
GRANT SELECT (slack_file_id, object_ref, checksum, crypto_format, key_version,
    unavailable_reason) ON public.files TO slacklogger_trial_web;

-- 適用後の確認。想定と違えば例外で中止し、COMMIT されない。
DO $$
DECLARE
    t text;
BEGIN
    IF NOT has_table_privilege('slacklogger_trial_web', 'public.file_objects', 'SELECT')
       OR has_table_privilege('slacklogger_trial_web', 'public.file_objects',
                              'INSERT,UPDATE,DELETE,TRUNCATE')
       OR has_any_column_privilege('slacklogger_trial_web', 'public.file_objects',
                                   'INSERT,UPDATE') THEN
        RAISE EXCEPTION 'web ledger privilege is not read only' USING ERRCODE = 'P0001';
    END IF;
    FOREACH t IN ARRAY ARRAY['id', 'workspace_id', 'slack_file_id', 'name', 'mime_type',
                             'size_bytes', 'object_ref', 'checksum', 'crypto_format',
                             'key_version', 'state', 'unavailable_reason'] LOOP
        IF NOT has_column_privilege('slacklogger_trial_web', 'public.files', t, 'SELECT') THEN
            RAISE EXCEPTION 'web cannot read a delivery column' USING ERRCODE = 'P0001';
        END IF;
    END LOOP;
    FOREACH t IN ARRAY ARRAY['files', 'messages', 'message_files', 'message_unresolved_files',
                             'jobs', 'file_objects', 'file_object_uuid_allocations',
                             'file_object_uuid_registry'] LOOP
        IF has_table_privilege('slacklogger_attachment_importer', 'public.' || t,
                               'DELETE,TRUNCATE') THEN
            RAISE EXCEPTION 'importer can delete rows' USING ERRCODE = 'P0001';
        END IF;
    END LOOP;
    IF has_any_column_privilege('slacklogger_attachment_importer', 'public.file_access_log',
                                'INSERT,UPDATE,REFERENCES')
       OR has_table_privilege('slacklogger_attachment_importer', 'public.file_access_log',
                              'SELECT,TRUNCATE,TRIGGER')
       OR EXISTS (SELECT 1 FROM pg_attribute a
                  WHERE a.attrelid = 'public.file_access_log'::regclass AND a.attnum > 0
                    AND NOT a.attisdropped AND a.attname <> 'occurred_at'
                    AND has_column_privilege('slacklogger_attachment_importer', a.attrelid,
                                             a.attnum, 'SELECT')) THEN
        RAISE EXCEPTION 'importer can use the delivery log' USING ERRCODE = 'P0001';
    END IF;
    -- Table level only: the four-column INSERT of the later grant file passes.
    IF has_table_privilege('slacklogger_trial_web', 'public.file_access_log',
                           'SELECT,INSERT,UPDATE,DELETE,TRUNCATE,REFERENCES,TRIGGER')
       OR has_sequence_privilege('slacklogger_trial_web', 'public.file_access_log_id_seq',
                                 'USAGE,UPDATE') THEN
        RAISE EXCEPTION 'web has an unexpected delivery log privilege' USING ERRCODE = 'P0001';
    END IF;
    RAISE NOTICE 'grant verification ok';
END
$$;

\if :{?apply}
COMMIT;
\else
ROLLBACK;
\endif
