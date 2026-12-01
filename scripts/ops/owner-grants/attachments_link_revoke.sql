-- 所有者による権限の取り消し（migration ではない）。
--
-- 対象: attachments_link_grants.sql で付けた権限を外す。link-unresolved の作業が
-- 終わったら、結果にかかわらず適用する。行は残る。
--
-- 実行: 確認のみ（ROLLBACK）は -v apply を付けない。適用は -v apply=1。
--   psql "$OWNER_URL" -X -v ON_ERROR_STOP=1 [-v apply=1] -f <このファイル>

\set ON_ERROR_STOP on
BEGIN;
SET LOCAL lock_timeout = '5s';
SET LOCAL statement_timeout = '30s';

REVOKE INSERT ON public.files, public.message_files FROM slacklogger_attachment_importer;
REVOKE SELECT ON public.message_detached_files FROM slacklogger_attachment_importer;
REVOKE UPDATE (availability) ON public.message_unresolved_files
    FROM slacklogger_attachment_importer;

DO $$
BEGIN
    IF has_any_column_privilege('slacklogger_attachment_importer', 'public.files', 'INSERT')
       OR has_any_column_privilege('slacklogger_attachment_importer', 'public.message_files',
                                   'INSERT')
       OR has_any_column_privilege('slacklogger_attachment_importer',
                                   'public.message_detached_files', 'SELECT')
       OR has_any_column_privilege('slacklogger_attachment_importer',
                                   'public.message_unresolved_files', 'UPDATE') THEN
        RAISE EXCEPTION 'revoke verification failed' USING ERRCODE = 'P0001';
    END IF;
    RAISE NOTICE 'revoke verification ok';
END
$$;

\if :{?apply}
COMMIT;
\else
ROLLBACK;
\endif
