-- 所有者による権限付与（migration ではない。_sqlx_migrations には載せない）。
--
-- 対象: slacklogger-attachments link-unresolved を実行する間だけ、取り込みのロール
-- slacklogger_attachment_importer に付ける。files と message_files の行の追加、
-- message_detached_files の読み取り、message_unresolved_files.availability の更新。
-- データ（行）は変えない。作業が終わったら attachments_link_revoke.sql で外す。
--
-- 前提: attachments_grants.sql と migration 0025 を適用済みであること。
--
-- 実行（所有者 slacklogger_owner）:
--   確認のみ（最後に ROLLBACK）: psql "$OWNER_URL" -X -v ON_ERROR_STOP=1 -f <このファイル>
--   適用（COMMIT）:             psql "$OWNER_URL" -X -v ON_ERROR_STOP=1 -v apply=1 -f <このファイル>

\set ON_ERROR_STOP on
BEGIN;
SET LOCAL lock_timeout = '5s';
SET LOCAL statement_timeout = '30s';

GRANT INSERT ON public.files, public.message_files TO slacklogger_attachment_importer;
GRANT SELECT ON public.message_detached_files TO slacklogger_attachment_importer;
GRANT UPDATE (availability) ON public.message_unresolved_files
    TO slacklogger_attachment_importer;

DO $$
BEGIN
    IF has_table_privilege('slacklogger_attachment_importer', 'public.files', 'DELETE,TRUNCATE')
       OR has_table_privilege('slacklogger_attachment_importer', 'public.message_files',
                              'UPDATE,DELETE,TRUNCATE')
       OR has_column_privilege('slacklogger_attachment_importer',
                               'public.message_unresolved_files', 'reason', 'UPDATE') THEN
        RAISE EXCEPTION 'importer has more than the link privileges' USING ERRCODE = 'P0001';
    END IF;
    RAISE NOTICE 'grant verification ok';
END
$$;

\if :{?apply}
COMMIT;
\else
ROLLBACK;
\endif
