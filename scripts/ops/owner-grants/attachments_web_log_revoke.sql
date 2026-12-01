-- 所有者による権限の取り消し（migration ではない）。
--
-- 対象: attachments_web_log_grant.sql で付けた INSERT を外す。
-- 順番: 古い Web のバンドルに戻して再起動する前に適用する。記録の行は残る。
--
-- 実行: 確認のみ（ROLLBACK）は -v apply を付けない。適用は -v apply=1。
--   psql "$OWNER_URL" -X -v ON_ERROR_STOP=1 [-v apply=1] -f <このファイル>

\set ON_ERROR_STOP on
BEGIN;
SET LOCAL lock_timeout = '5s';
SET LOCAL statement_timeout = '30s';

REVOKE INSERT (workspace_id, principal_id, file_id, outcome)
    ON public.file_access_log FROM slacklogger_trial_web;

DO $$
BEGIN
    IF has_any_column_privilege('slacklogger_trial_web', 'public.file_access_log',
                                'INSERT,UPDATE') THEN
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
