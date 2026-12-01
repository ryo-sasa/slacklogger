-- 今の本番の Web（686b8bd）が起動のときに行うロールの検査。読むだけで、何も変えない。
--
-- Web のロール本人の接続で実行する。検査は current_user と session_user を見るので、
-- 所有者から SET ROLE しても代わりにならない。
--   psql "$WEB_URL" -X -v ON_ERROR_STOP=1 -f scripts/ops/owner-grants/web_role_check_686b8bd.sql
--
-- old_web_startup_allowed=true なら、686b8bd の Web は起動できる。false なら起動に失敗するので、
-- 続く extra= の行で原因の権限を調べて外す。extra= は、今のロールに直接または継承で付いた
-- 書き込みと SECURITY DEFINER の関数の実行権限だけを示し、SET ROLE で使える権限は含まない。
\set ON_ERROR_STOP on
\set QUIET on
\pset format unaligned
\pset tuples_only on
BEGIN READ ONLY;
-- ここから AS allowed の前までは、686b8bd の BROWSER_ROLE_ALLOWED の写し。変えない。
SELECT 'old_web_startup_allowed=' || allowed::text FROM (
WITH RECURSIVE reachable(oid) AS (
    SELECT oid FROM pg_catalog.pg_roles WHERE rolname IN (current_user, session_user)
    UNION
    SELECT m.roleid FROM pg_catalog.pg_auth_members m JOIN reachable r ON r.oid = m.member
), roles AS (
    SELECT r.* FROM pg_catalog.pg_roles r JOIN reachable x USING (oid)
), relations AS (
    SELECT c.* FROM pg_catalog.pg_class c
    JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace
    WHERE n.nspname = 'public' AND c.relkind IN ('r','p','v','m','f')
), columns AS (
    SELECT c.oid, c.relname, a.attnum, a.attname
    FROM relations c JOIN pg_catalog.pg_attribute a ON a.attrelid = c.oid
    WHERE a.attnum > 0 AND NOT a.attisdropped
)
SELECT
    NOT EXISTS (SELECT 1 FROM roles WHERE rolsuper OR rolbypassrls OR rolcreaterole
        OR rolcreatedb OR rolreplication OR pg_catalog.left(rolname, 3) = 'pg_')
    AND NOT EXISTS (SELECT 1 FROM pg_catalog.pg_auth_members m JOIN reachable r ON r.oid = m.member
        WHERE m.admin_option)
    AND NOT EXISTS (SELECT 1 FROM relations c JOIN reachable r ON r.oid = c.relowner)
    AND NOT EXISTS (SELECT 1 FROM pg_catalog.pg_namespace n JOIN reachable r ON r.oid = n.nspowner
        WHERE n.nspname = 'public')
    AND NOT EXISTS (SELECT 1 FROM pg_catalog.pg_database d JOIN reachable r ON r.oid = d.datdba
        WHERE d.datname = current_database())
    AND NOT EXISTS (SELECT 1 FROM roles r
        WHERE pg_catalog.has_schema_privilege(r.oid, 'public', 'CREATE')
            OR pg_catalog.has_schema_privilege(r.oid, 'public', 'USAGE WITH GRANT OPTION')
            OR pg_catalog.has_database_privilege(r.oid, current_database(), 'CREATE'))
    AND NOT EXISTS (SELECT 1 FROM roles r CROSS JOIN relations c
        WHERE pg_catalog.has_table_privilege(r.oid, c.oid,
            'INSERT,UPDATE,DELETE,TRUNCATE,REFERENCES,TRIGGER')
        OR CASE WHEN pg_catalog.current_setting('server_version_num')::integer >= 170000
            THEN pg_catalog.has_table_privilege(r.oid, c.oid, 'MAINTAIN') ELSE false END
        OR pg_catalog.has_table_privilege(r.oid, c.oid, 'SELECT WITH GRANT OPTION'))
    AND NOT EXISTS (SELECT 1 FROM roles r CROSS JOIN columns c
        WHERE (pg_catalog.has_column_privilege(r.oid, c.oid, c.attnum, 'INSERT')
            AND NOT (c.relname = 'sessions' AND c.attname IN
                ('id','principal_id','token_digest','expires_at','slack_identity_link_id',
                 'browser_workspace_id','browser_generation')))
        OR (pg_catalog.has_column_privilege(r.oid, c.oid, c.attnum, 'UPDATE')
            AND NOT (c.relname = 'sessions' AND c.attname = 'revoked_at'))
        OR pg_catalog.has_column_privilege(r.oid, c.oid, c.attnum, 'REFERENCES')
        OR pg_catalog.has_column_privilege(r.oid, c.oid, c.attnum,
            'SELECT WITH GRANT OPTION,INSERT WITH GRANT OPTION,UPDATE WITH GRANT OPTION'))
    AND NOT EXISTS (SELECT 1 FROM roles r CROSS JOIN pg_catalog.pg_class c
        JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace
        WHERE n.nspname = 'public' AND c.relkind = 'S'
            AND (c.relowner = r.oid OR pg_catalog.has_sequence_privilege(r.oid, c.oid, 'USAGE,UPDATE')
                OR pg_catalog.has_sequence_privilege(r.oid, c.oid, 'SELECT WITH GRANT OPTION')))
    AND NOT EXISTS (SELECT 1 FROM roles r CROSS JOIN pg_catalog.pg_proc p
        JOIN pg_catalog.pg_namespace n ON n.oid = p.pronamespace
        WHERE n.nspname = 'public' AND p.prosecdef
            AND (p.proowner = r.oid OR pg_catalog.has_function_privilege(r.oid, p.oid, 'EXECUTE')))
    AND pg_catalog.has_schema_privilege(current_user, 'public', 'USAGE')
    AND NOT EXISTS (SELECT 1 FROM (VALUES ('principals'), ('workspaces'), ('slack_users'),
        ('slack_identity_links'), ('browser_login_policies'), ('sessions'),
        ('workspace_directory_state'), ('workspace_directory_accounts')) required(name)
        WHERE NOT pg_catalog.has_table_privilege(current_user, 'public.' || required.name, 'SELECT'))
    AND NOT EXISTS (SELECT 1 FROM (VALUES ('id'), ('principal_id'), ('token_digest'), ('expires_at'),
        ('slack_identity_link_id'), ('browser_workspace_id'), ('browser_generation')) required(name)
        WHERE NOT pg_catalog.has_column_privilege(current_user, 'public.sessions', required.name, 'INSERT'))
    AND pg_catalog.has_column_privilege(current_user, 'public.sessions', 'revoked_at', 'UPDATE')
    AND NOT EXISTS (SELECT 1 FROM (VALUES ('workspace_id'), ('slack_user_id'), ('display_name'),
        ('deleted'), ('is_bot')) required(name)
        WHERE NOT pg_catalog.has_column_privilege(current_user, 'public.legacy_user_profiles', required.name, 'SELECT'))
AS allowed) AS startup_check;
SELECT 'extra=table ' || c.relname || ' ' || p.privilege
FROM pg_catalog.pg_class c
JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace
CROSS JOIN unnest(ARRAY['INSERT', 'UPDATE', 'DELETE', 'TRUNCATE', 'REFERENCES', 'TRIGGER'])
    AS p(privilege)
WHERE n.nspname = 'public' AND c.relkind IN ('r', 'p', 'v', 'm', 'f')
  AND pg_catalog.has_table_privilege(current_user, c.oid, p.privilege)
ORDER BY 1;
SELECT 'extra=column ' || c.relname || '.' || a.attname || ' ' || p.privilege
FROM pg_catalog.pg_class c
JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace
JOIN pg_catalog.pg_attribute a ON a.attrelid = c.oid AND a.attnum > 0 AND NOT a.attisdropped
CROSS JOIN unnest(ARRAY['INSERT', 'UPDATE', 'REFERENCES']) AS p(privilege)
WHERE n.nspname = 'public' AND c.relkind IN ('r', 'p', 'v', 'm', 'f')
  AND pg_catalog.has_column_privilege(current_user, c.oid, a.attnum, p.privilege)
  AND NOT pg_catalog.has_table_privilege(current_user, c.oid, p.privilege)
  AND NOT (c.relname = 'sessions' AND p.privilege = 'INSERT' AND a.attname IN
      ('id', 'principal_id', 'token_digest', 'expires_at', 'slack_identity_link_id',
       'browser_workspace_id', 'browser_generation'))
  AND NOT (c.relname = 'sessions' AND p.privilege = 'UPDATE' AND a.attname = 'revoked_at')
ORDER BY 1;
SELECT 'extra=sequence ' || c.relname
FROM pg_catalog.pg_class c
JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace
WHERE n.nspname = 'public' AND c.relkind = 'S'
  AND pg_catalog.has_sequence_privilege(current_user, c.oid, 'USAGE,UPDATE')
ORDER BY 1;
SELECT 'extra=function ' || p.proname
FROM pg_catalog.pg_proc p
JOIN pg_catalog.pg_namespace n ON n.oid = p.pronamespace
WHERE n.nspname = 'public' AND p.prosecdef
  AND pg_catalog.has_function_privilege(current_user, p.oid, 'EXECUTE')
ORDER BY 1;
ROLLBACK;
