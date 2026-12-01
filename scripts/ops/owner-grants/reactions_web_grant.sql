-- 所有者による権限付与（migration ではない）。
--
-- 対象: Web のロール slacklogger_trial_web に、移行 0026 の public.message_reactions の
-- SELECT を付ける。データ（行）は変えない。収集のロール slacklogger_app の権限は 0026 が付ける。
--
-- 順番: 0026 の後、新しい Web に切り替える前に適用する。前の版の Web は、この権限が
-- あっても起動できる。新しい Web は、この権限が無いとメッセージを返せない。
--
-- 実行: 確認のみ（ROLLBACK）は -v apply を付けない。適用は -v apply=1。
--   psql "$OWNER_URL" -X -v ON_ERROR_STOP=1 [-v apply=1] -f <このファイル>

\set ON_ERROR_STOP on
BEGIN;
SET LOCAL lock_timeout = '5s';
SET LOCAL statement_timeout = '30s';

GRANT SELECT ON public.message_reactions TO slacklogger_trial_web;

DO $$
BEGIN
    IF NOT has_table_privilege('slacklogger_trial_web', 'public.message_reactions', 'SELECT')
       OR has_table_privilege('slacklogger_trial_web', 'public.message_reactions',
                              'INSERT,UPDATE,DELETE,TRUNCATE,REFERENCES,TRIGGER')
       OR has_any_column_privilege('slacklogger_trial_web', 'public.message_reactions',
                                   'INSERT,UPDATE,REFERENCES') THEN
        RAISE EXCEPTION 'web reaction privilege is not read only' USING ERRCODE = 'P0001';
    END IF;
    IF NOT has_table_privilege('slacklogger_app', 'public.message_reactions', 'SELECT')
       OR NOT has_table_privilege('slacklogger_app', 'public.message_reactions', 'INSERT')
       OR NOT has_table_privilege('slacklogger_app', 'public.message_reactions', 'UPDATE') THEN
        RAISE EXCEPTION 'collector cannot write reactions' USING ERRCODE = 'P0001';
    END IF;
    RAISE NOTICE 'grant verification ok';
END
$$;

\if :{?apply}
COMMIT;
\else
ROLLBACK;
\endif
