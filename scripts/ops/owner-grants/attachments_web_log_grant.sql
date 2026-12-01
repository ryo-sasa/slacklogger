-- 所有者による権限付与（migration ではない）。
--
-- 対象: Web のロール slacklogger_trial_web に、添付の配信の記録 public.file_access_log への
-- 4 列の INSERT を付ける。id と時刻は DB が決める。読み取りと更新と削除は付けない。
--
-- 順番: 新しい Web のバンドルと設定に切り替える直前に適用し、続けて再起動する。
-- 古い Web は、この INSERT があると起動の検査で失敗する。古い版に戻すときは、
-- 先に attachments_web_log_revoke.sql を適用する。
--
-- 実行: 確認のみ（ROLLBACK）は -v apply を付けない。適用は -v apply=1。
--   psql "$OWNER_URL" -X -v ON_ERROR_STOP=1 [-v apply=1] -f <このファイル>

\set ON_ERROR_STOP on
BEGIN;
SET LOCAL lock_timeout = '5s';
SET LOCAL statement_timeout = '30s';

GRANT INSERT (workspace_id, principal_id, file_id, outcome)
    ON public.file_access_log TO slacklogger_trial_web;

DO $$
BEGIN
    IF NOT has_column_privilege('slacklogger_trial_web', 'public.file_access_log', 'outcome',
                                'INSERT')
       OR has_column_privilege('slacklogger_trial_web', 'public.file_access_log',
                               'occurred_at', 'INSERT')
       OR has_table_privilege('slacklogger_trial_web', 'public.file_access_log',
                              'SELECT,INSERT,UPDATE,DELETE,TRUNCATE') THEN
        RAISE EXCEPTION 'grant verification failed' USING ERRCODE = 'P0001';
    END IF;
    RAISE NOTICE 'grant verification ok';
END
$$;

\if :{?apply}
COMMIT;
\else
ROLLBACK;
\endif
