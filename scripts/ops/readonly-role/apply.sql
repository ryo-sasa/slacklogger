-- slacklogger_readonly を作るか、columns.json の一覧に合わせて権限と設定を付け直す。
-- migration ではない（_sqlx_migrations には載せない）。表の行は変えない。
-- 直接は流さず、render.py apply の出力を流す（トランザクション、一覧の読み込み、check.sql が付く）。

DO $$
BEGIN
    IF NOT (SELECT rolsuper FROM pg_catalog.pg_roles WHERE rolname = current_user) THEN
        RAISE EXCEPTION 'run this as a superuser' USING ERRCODE = '42501';
    END IF;
    IF current_database() <> current_setting('slacklogger.readonly_database') THEN
        RAISE EXCEPTION 'connected to the wrong database' USING ERRCODE = 'P0001';
    END IF;
    IF NOT EXISTS (SELECT 1 FROM pg_catalog.pg_roles WHERE rolname = 'slacklogger_readonly') THEN
        CREATE ROLE slacklogger_readonly LOGIN;
    END IF;
END
$$;

-- パスワードは付けない。UNIX ソケット（pg_hba の local の trust か peer）からだけ接続し、TCP の認証は通らない。
ALTER ROLE slacklogger_readonly LOGIN NOSUPERUSER NOCREATEDB NOCREATEROLE NOINHERIT NOREPLICATION
    NOBYPASSRLS CONNECTION LIMIT 3 PASSWORD NULL;

-- 接続したときの設定。temp_file_limit だけは superuser しか変えられない。ほかは本人が SET で外せる。
ALTER ROLE slacklogger_readonly RESET ALL;
ALTER ROLE slacklogger_readonly SET default_transaction_read_only = 'on';
ALTER ROLE slacklogger_readonly SET statement_timeout = '60s';
ALTER ROLE slacklogger_readonly SET idle_in_transaction_session_timeout = '60s';
ALTER ROLE slacklogger_readonly SET lock_timeout = '2s';
ALTER ROLE slacklogger_readonly SET temp_file_limit = '256MB';

-- PUBLIC の権限のうち、権限の無いロールでも書き込める 2 つを外す。全ロールに効く。
-- 1. postgres と template1 は、どのロールも接続できる。postgres では TEMP の表も作れる。
REVOKE CONNECT, TEMPORARY ON DATABASE postgres FROM PUBLIC;
REVOKE CONNECT, TEMPORARY ON DATABASE template1 FROM PUBLIC;
-- 2. large object は表の権限なしで作れる。関数の権限はデータベースごとなので、このデータベースだけに効く。
REVOKE EXECUTE ON FUNCTION pg_catalog.lo_creat(integer), pg_catalog.lo_create(oid),
    pg_catalog.lo_from_bytea(oid, bytea) FROM PUBLIC;

DO $$
DECLARE
    spec jsonb := current_setting('slacklogger.readonly_columns')::jsonb;
    entry record;
    wanted text;
    cols text[];
    db text := current_database();
BEGIN
    EXECUTE format('REVOKE ALL ON DATABASE %I FROM slacklogger_readonly', db);
    EXECUTE format('GRANT CONNECT ON DATABASE %I TO slacklogger_readonly', db);
    REVOKE ALL ON SCHEMA public FROM slacklogger_readonly;
    GRANT USAGE ON SCHEMA public TO slacklogger_readonly;
    -- 表の REVOKE は列の権限も外す。一覧から消した列の権限は残らない。
    REVOKE ALL ON ALL TABLES IN SCHEMA public FROM slacklogger_readonly;
    REVOKE ALL ON ALL SEQUENCES IN SCHEMA public FROM slacklogger_readonly;

    FOR entry IN
        SELECT t.key AS tbl, t.value AS columns, false AS optional
        FROM jsonb_each(spec -> 'readable') t
        UNION ALL
        SELECT t.key, t.value, true FROM jsonb_each(spec -> 'optional_readable') t
    LOOP
        IF to_regclass(format('public.%I', entry.tbl)) IS NULL THEN
            IF entry.optional THEN
                CONTINUE;
            END IF;
            RAISE EXCEPTION 'listed table is missing: %', entry.tbl USING ERRCODE = '42P01';
        END IF;
        cols := ARRAY[]::text[];
        FOR wanted IN SELECT jsonb_array_elements_text(entry.columns) LOOP
            IF EXISTS (SELECT 1 FROM pg_catalog.pg_attribute a
                       WHERE a.attrelid = to_regclass(format('public.%I', entry.tbl))
                         AND a.attname = wanted AND a.attnum > 0 AND NOT a.attisdropped) THEN
                cols := cols || quote_ident(wanted);
            ELSIF NOT entry.optional THEN
                RAISE EXCEPTION 'listed column is missing: %.%', entry.tbl, wanted USING ERRCODE = '42703';
            END IF;
        END LOOP;
        IF cardinality(cols) > 0 THEN
            EXECUTE format('GRANT SELECT (%s) ON public.%I TO slacklogger_readonly',
                           array_to_string(cols, ', '), entry.tbl);
        END IF;
    END LOOP;
END
$$;
