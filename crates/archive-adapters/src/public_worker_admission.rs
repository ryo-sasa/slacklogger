//! Read-only admission for the new public collector/import worker roles.
//! This checks effective, inherited and reachable-role capabilities; it grants
//! nothing and is separate from target identity/current-permission checks.
use sqlx::{PgPool, Postgres, Transaction};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PublicWorkerKind {
    Import,
    Collector,
}

pub async fn public_worker_role_is_allowed(
    pool: &PgPool,
    kind: PublicWorkerKind,
) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(PUBLIC_WORKER_ROLE_ALLOWED)
        .bind(kind == PublicWorkerKind::Collector)
        .fetch_one(pool)
        .await
}

pub(crate) async fn public_worker_role_is_allowed_tx(
    tx: &mut Transaction<'_, Postgres>,
    kind: PublicWorkerKind,
) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(PUBLIC_WORKER_ROLE_ALLOWED)
        .bind(kind == PublicWorkerKind::Collector)
        .fetch_one(&mut **tx)
        .await
}

const PUBLIC_WORKER_ROLE_ALLOWED: &str = "WITH reachable AS (
             SELECT oid,rolname,rolsuper,rolbypassrls,rolcreatedb,rolcreaterole,rolreplication
             FROM pg_catalog.pg_roles
             WHERE pg_catalog.pg_has_role(current_user,oid,'MEMBER')
         ), controlled(name,insert_columns,update_columns) AS (
             VALUES
             ('workspace_directory_targets',ARRAY[]::text[],ARRAY[]::text[]),
             ('slack_method_budget',
                 ARRAY['workspace_id','source_team_id','method','next_allowed_at'],
                 ARRAY['next_allowed_at','blocked']),
             ('public_collection_target_admissions',ARRAY[]::text[],ARRAY['lock_guard']),
             ('public_collector_schedule',
                 ARRAY['workspace_id','source_team_id','schedule_sha256','state_json'],
                 ARRAY['state_json','updated_at'])
         ), columns AS (
             SELECT t.name,t.insert_columns,t.update_columns,c.oid,a.attname
             FROM controlled t
             JOIN pg_catalog.pg_namespace n ON n.nspname='public'
             JOIN pg_catalog.pg_class c ON c.relnamespace=n.oid AND c.relname=t.name
             JOIN pg_catalog.pg_attribute a ON a.attrelid=c.oid
             WHERE a.attnum>0 AND NOT a.attisdropped
         ), required(name,select_columns,insert_columns,update_columns) AS (
             VALUES
             ('public_collection_target_admissions',
                 ARRAY['workspace_id','channel_id','slack_team_id','slack_channel_id',
                     'mapping_evidence_hash','collection_plan_sha256','channel_kind','ordinary_public',
                     'collector_member','checked_at','fresh_until','lock_guard'],
                 ARRAY[]::text[],ARRAY['lock_guard']),
             ('slack_method_budget',
                 ARRAY['workspace_id','source_team_id','method','next_allowed_at','blocked'],
                 ARRAY['workspace_id','source_team_id','method','next_allowed_at'],
                 ARRAY['next_allowed_at','blocked']),
             ('workspace_directory_targets',
                 ARRAY['workspace_id','channel_id','source_team_id','source_channel_id','enabled'],
                 ARRAY[]::text[],ARRAY[]::text[]),
             ('public_collector_schedule',
                 ARRAY['workspace_id','source_team_id','schedule_sha256','state_json'],
                 ARRAY['workspace_id','source_team_id','schedule_sha256','state_json'],
                 ARRAY['state_json','updated_at'])
         )
         SELECT current_user=session_user
             AND pg_catalog.has_schema_privilege(current_user,'public','USAGE')
             AND current_setting('server_version_num')::int BETWEEN 170000 AND 179999
             AND current_setting('default_table_access_method')='tde_heap'
             AND current_setting('pg_tde.enforce_encryption',true) IS NOT DISTINCT FROM 'on'
             AND current_setting('pg_tde.wal_encrypt',true) IS NOT DISTINCT FROM 'on'
              AND NOT EXISTS (SELECT 1 FROM reachable r
                  WHERE r.rolsuper OR r.rolbypassrls OR r.rolcreatedb OR r.rolcreaterole
                      OR r.rolreplication OR pg_catalog.left(r.rolname,3)='pg_'
                      OR pg_catalog.has_schema_privilege(r.rolname,'public','CREATE')
                      OR pg_catalog.has_schema_privilege(r.rolname,'public','USAGE WITH GRANT OPTION')
                      OR pg_catalog.has_database_privilege(r.rolname,current_database(),'CREATE'))
             AND NOT EXISTS (SELECT 1 FROM pg_catalog.pg_database d JOIN reachable r ON r.oid=d.datdba
                 WHERE d.datname=current_database())
             AND NOT EXISTS (SELECT 1 FROM pg_catalog.pg_auth_members m
                 JOIN reachable r ON r.oid=m.member WHERE m.admin_option)
              AND NOT EXISTS (SELECT 1 FROM pg_catalog.pg_class c
                  JOIN pg_catalog.pg_namespace n ON n.oid=c.relnamespace
                  JOIN reachable r ON r.oid=c.relowner WHERE n.nspname='public')
              AND NOT EXISTS (SELECT 1 FROM reachable r CROSS JOIN pg_catalog.pg_proc p
                  JOIN pg_catalog.pg_namespace n ON n.oid=p.pronamespace
                  WHERE n.nspname='public' AND p.prosecdef
                      AND (p.proowner=r.oid
                          OR pg_catalog.has_function_privilege(r.rolname,p.oid,'EXECUTE')))
             AND NOT EXISTS (SELECT 1 FROM controlled t
                 LEFT JOIN pg_catalog.pg_namespace n ON n.nspname='public'
                 LEFT JOIN pg_catalog.pg_class c ON c.relnamespace=n.oid AND c.relname=t.name
                 LEFT JOIN pg_catalog.pg_am a ON a.oid=c.relam
                 WHERE c.relkind IS DISTINCT FROM 'r' OR a.amname IS DISTINCT FROM 'tde_heap')
             AND NOT EXISTS (SELECT 1 FROM reachable r CROSS JOIN controlled t
                 WHERE pg_catalog.has_table_privilege(r.rolname,'public.'||t.name,
                     'INSERT,UPDATE,DELETE,TRUNCATE,REFERENCES,TRIGGER,MAINTAIN')
                 OR pg_catalog.has_table_privilege(r.rolname,'public.'||t.name,'SELECT WITH GRANT OPTION'))
             AND NOT EXISTS (SELECT 1 FROM reachable r CROSS JOIN columns c
                 WHERE (pg_catalog.has_column_privilege(r.rolname,c.oid,c.attname,'INSERT')
                     AND NOT c.attname=ANY(c.insert_columns))
                 OR (pg_catalog.has_column_privilege(r.rolname,c.oid,c.attname,'UPDATE')
                     AND NOT c.attname=ANY(c.update_columns))
                 OR pg_catalog.has_column_privilege(r.rolname,c.oid,c.attname,'REFERENCES')
                 OR pg_catalog.has_column_privilege(r.rolname,c.oid,c.attname,
                     'SELECT WITH GRANT OPTION,INSERT WITH GRANT OPTION,UPDATE WITH GRANT OPTION,REFERENCES WITH GRANT OPTION'))
             AND NOT EXISTS (SELECT 1 FROM required t
                 WHERE ($1 OR t.name='public_collection_target_admissions') AND (
                     EXISTS (SELECT 1 FROM unnest(t.select_columns) AS c(name)
                         WHERE NOT pg_catalog.has_column_privilege(current_user,'public.'||t.name,c.name,'SELECT'))
                     OR EXISTS (SELECT 1 FROM unnest(t.insert_columns) AS c(name)
                         WHERE NOT pg_catalog.has_column_privilege(current_user,'public.'||t.name,c.name,'INSERT'))
                     OR EXISTS (SELECT 1 FROM unnest(t.update_columns) AS c(name)
                         WHERE NOT pg_catalog.has_column_privilege(current_user,'public.'||t.name,c.name,'UPDATE'))
                  ))";
