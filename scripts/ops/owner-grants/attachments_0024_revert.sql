-- 所有者による migration 0024 の取り消し（migration ではない）。
--
-- 使えるのは、添付を 1 件も取り込んでいない間だけ（手順 c の後、e の前）。台帳か配信の記録に
-- 行があるか、取り込みが取れない理由を書いた行があれば、何も変えずに中止する。台帳の行は、
-- 保存した本体を照合して配るための唯一の記録なので、行ができた後は取り消さない。
--
-- 落とすもの: 表 file_objects と file_access_log（trigger・索引・identity の sequence を含む）、
--   関数 file_objects_guard と file_access_log_guard、列 files.unavailable_reason、
--   files.checksum の統計の設定、_sqlx_migrations の 24 の行、取り込みのロールの権限。
-- 残すもの: Web のロールの files の列の SELECT。読み取りだけで、686b8bd の起動の検査に
--   影響しない。取り込みのロール。消すときは、接続が無いことを確かめて所有者が DROP ROLE する。
-- この変更を含む版の Web と slacklogger-attachments は、取り消すと動かない。先に止めるか戻す。
--
-- 実行: 確認のみ（最後に ROLLBACK）は -v apply を付けない。適用は -v apply=1。
--   psql "$OWNER_URL" -X -v ON_ERROR_STOP=1 [-v apply=1] -f <このファイル>
-- lock_timeout は 5 秒。ロックが取れなければ何も変えずに中止する。

\set ON_ERROR_STOP on
BEGIN;
SET LOCAL lock_timeout = '5s';
SET LOCAL statement_timeout = '60s';

DO $$
BEGIN
    LOCK TABLE public._sqlx_migrations IN EXCLUSIVE MODE;
    IF (SELECT max(version) FROM public._sqlx_migrations) IS DISTINCT FROM 24 THEN
        RAISE EXCEPTION 'the latest applied migration is not 24' USING ERRCODE = 'P0001';
    END IF;
    -- No row can be added between these checks and the drop.
    LOCK TABLE public.files, public.file_objects, public.file_access_log IN ACCESS EXCLUSIVE MODE;
    IF EXISTS (SELECT 1 FROM public.file_objects) THEN
        RAISE EXCEPTION 'the ledger has rows' USING ERRCODE = 'P0001';
    END IF;
    IF EXISTS (SELECT 1 FROM public.file_access_log) THEN
        RAISE EXCEPTION 'the delivery log has rows' USING ERRCODE = 'P0001';
    END IF;
    IF EXISTS (SELECT 1 FROM public.files WHERE unavailable_reason IS NOT NULL) THEN
        RAISE EXCEPTION 'files have unavailable reasons' USING ERRCODE = 'P0001';
    END IF;
END
$$;

DROP TABLE public.file_access_log;
DROP FUNCTION public.file_access_log_guard();
DROP TABLE public.file_objects;
DROP FUNCTION public.file_objects_guard();
ALTER TABLE public.files DROP COLUMN unavailable_reason;
ALTER TABLE public.files ALTER COLUMN checksum SET STATISTICS -1;
DELETE FROM public._sqlx_migrations WHERE version = 24;

DO $$
BEGIN
    IF EXISTS (SELECT 1 FROM pg_roles WHERE rolname = 'slacklogger_attachment_importer') THEN
        -- Revoking on a table also revokes the column privileges.
        REVOKE ALL ON ALL TABLES IN SCHEMA public FROM slacklogger_attachment_importer;
        REVOKE USAGE ON SCHEMA public FROM slacklogger_attachment_importer;
    END IF;
END
$$;

-- 適用後の確認。想定と違えば例外で中止し、COMMIT されない。
DO $$
BEGIN
    IF to_regclass('public.file_objects') IS NOT NULL
       OR to_regclass('public.file_access_log') IS NOT NULL
       OR EXISTS (SELECT 1 FROM pg_attribute
                  WHERE attrelid = 'public.files'::regclass AND attname = 'unavailable_reason'
                    AND NOT attisdropped)
       OR (SELECT max(version) FROM public._sqlx_migrations) IS DISTINCT FROM 23 THEN
        RAISE EXCEPTION 'revert verification failed' USING ERRCODE = 'P0001';
    END IF;
    IF EXISTS (
        SELECT 1 FROM pg_roles r
        JOIN (SELECT (aclexplode(c.relacl)).grantee FROM pg_class c
              WHERE c.relnamespace = 'public'::regnamespace
              UNION ALL
              SELECT (aclexplode(a.attacl)).grantee FROM pg_attribute a
              JOIN pg_class c ON c.oid = a.attrelid
              WHERE c.relnamespace = 'public'::regnamespace) granted ON granted.grantee = r.oid
        WHERE r.rolname = 'slacklogger_attachment_importer') THEN
        RAISE EXCEPTION 'the importer still has a privilege' USING ERRCODE = 'P0001';
    END IF;
    RAISE NOTICE 'revert verification ok';
END
$$;

\if :{?apply}
COMMIT;
\echo 'migration 24 reverted'
\else
ROLLBACK;
\echo 'migration 24 revert rolled back (check only)'
\endif
