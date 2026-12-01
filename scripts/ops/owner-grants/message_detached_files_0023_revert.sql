-- 所有者による migration 0023（message_detached_files）の取り消し（migration ではない）。
--
-- 使えるのは、表に行が 1 つも無い間だけ。行は、編集で外れた添付がどのメッセージにあったかの記録なので、
-- 行があれば何も変えずに中止する。収集を旧い版に戻すだけなら、取り消さずに表を残す。旧い収集は表を読まない。
-- この表を使う版の収集は、表が無いと、新しいメッセージも編集も保存できない。取り消す前に旧い版へ戻す。
--
-- 落とすもの: 表 message_detached_files（索引と権限を含む）と、_sqlx_migrations の 23 の行。
--
-- 表の持ち主のロール（slacklogger_owner）で実行する。確認のみ（最後に ROLLBACK）は -v apply を付けない。
--   psql <持ち主の接続> -X -v ON_ERROR_STOP=1 [-v apply=1] -f <このファイル>
-- lock_timeout は 5 秒。ロックが取れなければ何も変えずに中止する。

\set ON_ERROR_STOP on
BEGIN;
SET LOCAL lock_timeout = '5s';
SET LOCAL statement_timeout = '60s';

DO $$
BEGIN
    LOCK TABLE public._sqlx_migrations IN EXCLUSIVE MODE;
    IF (SELECT max(version) FROM public._sqlx_migrations) IS DISTINCT FROM 23
       OR NOT EXISTS (SELECT 1 FROM public._sqlx_migrations
                      WHERE version = 23 AND description = 'message detached files') THEN
        RAISE EXCEPTION 'the latest applied migration is not 0023 message detached files'
            USING ERRCODE = 'P0001';
    END IF;
    -- No row can be added between this check and the drop.
    LOCK TABLE public.message_detached_files IN ACCESS EXCLUSIVE MODE;
    IF EXISTS (SELECT 1 FROM public.message_detached_files) THEN
        RAISE EXCEPTION 'detached links exist' USING ERRCODE = 'P0001';
    END IF;
END
$$;

DROP TABLE public.message_detached_files;
DELETE FROM public._sqlx_migrations WHERE version = 23;

DO $$
BEGIN
    IF to_regclass('public.message_detached_files') IS NOT NULL
       OR (SELECT max(version) FROM public._sqlx_migrations) IS DISTINCT FROM 22 THEN
        RAISE EXCEPTION 'revert verification failed' USING ERRCODE = 'P0001';
    END IF;
    RAISE NOTICE 'revert verification ok';
END
$$;

\if :{?apply}
COMMIT;
\echo 'migration 23 reverted'
\else
ROLLBACK;
\echo 'migration 23 revert rolled back (check only)'
\endif
