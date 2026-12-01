-- 戻し。slacklogger_readonly を消し、apply.sql が外した PUBLIC の権限を付け直す。
-- 直接は流さず、render.py remove の出力を流す。

DO $$
DECLARE
    ro oid := (SELECT oid FROM pg_catalog.pg_roles WHERE rolname = 'slacklogger_readonly');
BEGIN
    IF NOT (SELECT rolsuper FROM pg_catalog.pg_roles WHERE rolname = current_user) THEN
        RAISE EXCEPTION 'run this as a superuser' USING ERRCODE = '42501';
    END IF;
    IF current_database() <> current_setting('slacklogger.readonly_database') THEN
        RAISE EXCEPTION 'connected to the wrong database' USING ERRCODE = 'P0001';
    END IF;
    IF ro IS NOT NULL THEN
        -- DROP OWNED BY は持ち物も消すので、持ち物が無いことを先に確かめる。本人が残した既定の権限の設定は消してよい。
        IF EXISTS (SELECT 1 FROM pg_catalog.pg_shdepend
                   WHERE refclassid = 'pg_catalog.pg_authid'::regclass AND refobjid = ro AND deptype = 'o'
                     AND classid <> 'pg_catalog.pg_default_acl'::regclass) THEN
            RAISE EXCEPTION 'the role owns objects' USING ERRCODE = 'P0001';
        END IF;
        -- このデータベースで付けた権限と、本人が残した既定の権限の設定を消す。
        DROP OWNED BY slacklogger_readonly;
        DROP ROLE slacklogger_readonly;
    END IF;
END
$$;

-- apply.sql の前の状態に戻す（2026-11-27 の本番のカタログ：postgres は既定の ACL、template1 は PUBLIC に CONNECT、
-- 3 つの関数は PUBLIC が実行できた）。
GRANT CONNECT, TEMPORARY ON DATABASE postgres TO PUBLIC;
GRANT CONNECT ON DATABASE template1 TO PUBLIC;
GRANT EXECUTE ON FUNCTION pg_catalog.lo_creat(integer), pg_catalog.lo_create(oid),
    pg_catalog.lo_from_bytea(oid, bytea) TO PUBLIC;

DO $$
BEGIN
    IF EXISTS (SELECT 1 FROM pg_catalog.pg_roles WHERE rolname = 'slacklogger_readonly') THEN
        RAISE EXCEPTION 'role still exists' USING ERRCODE = 'P0001';
    END IF;
    IF NOT has_database_privilege('public', 'postgres', 'CONNECT')
       OR NOT has_database_privilege('public', 'postgres', 'TEMPORARY')
       OR NOT has_database_privilege('public', 'template1', 'CONNECT')
       OR NOT has_function_privilege('public', 'pg_catalog.lo_create(oid)', 'EXECUTE') THEN
        RAISE EXCEPTION 'PUBLIC privileges were not restored' USING ERRCODE = 'P0001';
    END IF;
    RAISE NOTICE 'readonly role removed';
END
$$;
