-- slacklogger_readonly の権限の検査。読み取りだけで、違いがあれば例外で終わる。
-- 直接は流さず、render.py check の出力を流す。apply でも COMMIT の前に同じ検査をする。
-- 出すのは、表・列・関数・データベースの名前と件数だけ。

DO $$
DECLARE
    spec jsonb := current_setting('slacklogger.readonly_columns')::jsonb;
    app_db text := current_database();
    ro pg_catalog.pg_roles%ROWTYPE;
    problems text[] := ARRAY[]::text[];
    found_list text;
    n bigint;
    readable_tables bigint;
    readable_columns bigint;
BEGIN
    SELECT * INTO ro FROM pg_catalog.pg_roles WHERE rolname = 'slacklogger_readonly';
    IF NOT FOUND THEN
        RAISE EXCEPTION 'role slacklogger_readonly does not exist' USING ERRCODE = '42704';
    END IF;

    IF NOT ro.rolcanlogin OR ro.rolsuper OR ro.rolcreaterole OR ro.rolcreatedb OR ro.rolreplication
       OR ro.rolbypassrls OR ro.rolinherit THEN
        problems := problems || 'role attributes differ'::text;
    END IF;
    IF ro.rolconnlimit <> 3 THEN
        problems := problems || format('connection limit is %s', ro.rolconnlimit);
    END IF;
    SELECT count(*) INTO n FROM pg_catalog.pg_auth_members WHERE member = ro.oid;
    IF n <> 0 THEN
        problems := problems || format('member of %s role(s)', n);
    END IF;

    SELECT count(*) INTO n FROM pg_catalog.pg_db_role_setting WHERE setrole = ro.oid AND setdatabase <> 0;
    IF n <> 0 THEN
        problems := problems || 'per-database role settings exist'::text;
    END IF;
    IF (SELECT array_agg(x ORDER BY x) FROM pg_catalog.pg_db_role_setting s, unnest(s.setconfig) x
        WHERE s.setrole = ro.oid AND s.setdatabase = 0)
       IS DISTINCT FROM ARRAY['default_transaction_read_only=on', 'idle_in_transaction_session_timeout=60s',
                              'lock_timeout=2s', 'statement_timeout=60s', 'temp_file_limit=256MB'] THEN
        problems := problems || 'role settings differ'::text;
    END IF;

    -- パスワードの有無は superuser だけが読める。
    IF (SELECT rolsuper FROM pg_catalog.pg_roles WHERE rolname = current_user) THEN
        EXECUTE 'SELECT count(*) FROM pg_catalog.pg_authid WHERE oid = $1 AND rolpassword IS NOT NULL'
            INTO n USING ro.oid;
        IF n <> 0 THEN
            problems := problems || 'a password is set'::text;
        END IF;
    END IF;

    IF NOT has_database_privilege(ro.oid, app_db, 'CONNECT') THEN
        problems := problems || 'cannot connect to the application database'::text;
    END IF;
    SELECT string_agg(datname || ':' || p, ', ' ORDER BY datname, p) INTO found_list
    FROM pg_catalog.pg_database d, unnest(ARRAY['CONNECT', 'CREATE', 'TEMPORARY']) p
    WHERE d.datallowconn AND has_database_privilege(ro.oid, d.oid, p)
      AND NOT (d.datname = app_db AND p = 'CONNECT');
    IF found_list IS NOT NULL THEN
        problems := problems || ('database privileges: ' || found_list);
    END IF;

    SELECT string_agg(nspname, ', ' ORDER BY nspname) INTO found_list
    FROM pg_catalog.pg_namespace
    WHERE nspname !~ '^pg_(temp|toast_temp)_' AND has_schema_privilege(ro.oid, oid, 'CREATE');
    IF found_list IS NOT NULL THEN
        problems := problems || ('can create in schema: ' || found_list);
    END IF;

    SELECT string_agg(format('%s.%s', s.nspname, c.relname), ', ' ORDER BY 1) INTO found_list
    FROM pg_catalog.pg_class c JOIN pg_catalog.pg_namespace s ON s.oid = c.relnamespace
    WHERE c.relkind IN ('r', 'p', 'v', 'm', 'f')
      AND (has_table_privilege(ro.oid, c.oid, 'INSERT,UPDATE,DELETE,TRUNCATE,REFERENCES,TRIGGER,MAINTAIN')
           OR has_any_column_privilege(ro.oid, c.oid, 'INSERT,UPDATE,REFERENCES'))
      -- pg_settings の UPDATE は SET と同じで、PostgreSQL が PUBLIC に付けている。
      AND NOT (s.nspname = 'pg_catalog' AND c.relname = 'pg_settings');
    IF found_list IS NOT NULL THEN
        problems := problems || ('write privilege on: ' || found_list);
    END IF;

    SELECT string_agg(format('%s.%s', s.nspname, c.relname), ', ' ORDER BY 1) INTO found_list
    FROM pg_catalog.pg_class c JOIN pg_catalog.pg_namespace s ON s.oid = c.relnamespace
    WHERE s.nspname NOT IN ('pg_catalog', 'information_schema')
      -- CASE にしないと、sequence でない関係にも関数が呼ばれて失敗する。
      AND CASE WHEN c.relkind = 'S' THEN has_sequence_privilege(ro.oid, c.oid, 'USAGE,SELECT,UPDATE') ELSE false END;
    IF found_list IS NOT NULL THEN
        problems := problems || ('sequence privilege on: ' || found_list);
    END IF;

    -- 読める列は、一覧（任意の分は、表と列があるものだけ）と完全に一致する。
    WITH listed AS (
        SELECT t.key AS tbl, c.col
        FROM (SELECT * FROM jsonb_each(spec -> 'readable')
              UNION ALL SELECT * FROM jsonb_each(spec -> 'optional_readable')) t,
             jsonb_array_elements_text(t.value) c(col)
    ), actual AS (
        SELECT s.nspname AS nsp, c.relname::text AS tbl, a.attname::text AS col
        FROM pg_catalog.pg_class c
        JOIN pg_catalog.pg_namespace s ON s.oid = c.relnamespace
        JOIN pg_catalog.pg_attribute a ON a.attrelid = c.oid AND a.attnum > 0 AND NOT a.attisdropped
        WHERE c.relkind IN ('r', 'p', 'v', 'm', 'f')
          AND s.nspname NOT IN ('pg_catalog', 'information_schema') AND s.nspname !~ '^pg_toast'
    ), expected AS (
        SELECT a.nsp, a.tbl, a.col FROM actual a JOIN listed l ON a.nsp = 'public' AND l.tbl = a.tbl AND l.col = a.col
    ), readable AS (
        SELECT a.nsp, a.tbl, a.col FROM actual a
        WHERE has_column_privilege(ro.oid, format('%I.%I', a.nsp, a.tbl), a.col, 'SELECT')
    )
    SELECT string_agg(item, ', ' ORDER BY item), (SELECT count(DISTINCT (nsp, tbl)) FROM readable),
           (SELECT count(*) FROM readable)
    INTO found_list, readable_tables, readable_columns
    FROM (
        SELECT format('extra %s.%s.%s', nsp, tbl, col) AS item FROM (SELECT * FROM readable EXCEPT SELECT * FROM expected) x
        UNION ALL
        SELECT format('not readable %s.%s.%s', nsp, tbl, col) FROM (SELECT * FROM expected EXCEPT SELECT * FROM readable) y
        UNION ALL
        SELECT format('listed but absent %s.%s', t.key, c.col)
        FROM jsonb_each(spec -> 'readable') t, jsonb_array_elements_text(t.value) c(col)
        WHERE NOT EXISTS (SELECT 1 FROM actual a WHERE a.nsp = 'public' AND a.tbl = t.key AND a.col = c.col)
    ) d;
    IF found_list IS NOT NULL THEN
        problems := problems || ('readable columns differ: ' || found_list);
    END IF;

    SELECT string_agg(p.oid::regprocedure::text, ', ' ORDER BY 1) INTO found_list
    FROM pg_catalog.pg_proc p
    WHERE p.prosecdef AND p.prorettype <> 'pg_catalog.trigger'::regtype
      AND has_function_privilege(ro.oid, p.oid, 'EXECUTE');
    IF found_list IS NOT NULL THEN
        problems := problems || ('can execute SECURITY DEFINER: ' || found_list);
    END IF;

    SELECT string_agg(f, ', ' ORDER BY f) INTO found_list
    FROM unnest(ARRAY['pg_catalog.lo_creat(integer)', 'pg_catalog.lo_create(oid)',
                      'pg_catalog.lo_from_bytea(oid,bytea)', 'pg_catalog.lo_import(text)',
                      'pg_catalog.lo_export(oid,text)', 'pg_catalog.pg_read_file(text)',
                      'pg_catalog.pg_read_binary_file(text)', 'pg_catalog.pg_ls_dir(text)']) f
    WHERE has_function_privilege(ro.oid, f::regprocedure, 'EXECUTE');
    IF found_list IS NOT NULL THEN
        problems := problems || ('can execute: ' || found_list);
    END IF;

    SELECT count(*) INTO n FROM pg_catalog.pg_largeobject_metadata m
    WHERE m.lomowner = ro.oid
       OR EXISTS (SELECT 1 FROM aclexplode(m.lomacl) x WHERE x.grantee IN (ro.oid, 0));
    IF n <> 0 THEN
        problems := problems || format('large objects reachable: %s', n);
    END IF;

    SELECT count(*) INTO n FROM pg_catalog.pg_shdepend
    WHERE refclassid = 'pg_catalog.pg_authid'::regclass AND refobjid = ro.oid AND deptype = 'o';
    IF n <> 0 THEN
        problems := problems || format('owns %s object(s)', n);
    END IF;
    SELECT count(*) INTO n FROM pg_catalog.pg_default_acl WHERE defaclrole = ro.oid;
    IF n <> 0 THEN
        problems := problems || format('has %s default privilege entries', n);
    END IF;

    IF cardinality(problems) > 0 THEN
        RAISE EXCEPTION 'readonly role check failed: %', array_to_string(problems, '; ') USING ERRCODE = 'P0001';
    END IF;
    RAISE NOTICE 'readonly role check ok: readable_tables=% readable_columns=%', readable_tables, readable_columns;
END
$$;
