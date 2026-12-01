//! Synthetic multi-target persistence in the parent-owned isolated PG17/TDE lane.
//! No production endpoint, migration, resets or fixture deletion here. Explicit
//! minimum/denial grants affect only this fresh synthetic fixture.
#[path = "../../../apps/slacklogger/tests/support/d0_isolation.rs"]
mod d0_isolation;

use archive_adapters::public_worker_admission::{PublicWorkerKind, public_worker_role_is_allowed};
use archive_adapters::{PgStore, PublicCollectorAdmission};
use archive_core::public_collection::{PublicCollectionPlan, PublicTargetBinding};
use archive_core::{ImportScope, ImportSourcePageState, IngestPage, SlackTs, SourceKind};
use archive_sources::{
    CollectorConfig, CollectorPlan, CollectorState, CollectorStateStore, CollectorTarget,
    ImportMapping, ImportParser, ImportProvenance, PendingWindow,
};
use serde_json::json;
use sha2::{Digest, Sha256};
use sqlx::{
    ConnectOptions, PgPool,
    postgres::{PgConnectOptions, PgPoolOptions},
};
use std::{str::FromStr, time::Duration};
use uuid::Uuid;

#[track_caller]
fn checked<T, E>(result: Result<T, E>) -> T {
    match result {
        Ok(value) => value,
        Err(_) => panic!("synthetic multi-target operation failed"),
    }
}

async fn connect(name: &str, role: &str) -> PgPool {
    let raw = checked(std::env::var(name));
    let options = checked(PgConnectOptions::from_str(&raw)).disable_statement_logging();
    assert!(
        options.get_socket().is_none()
            && options.get_host() == "127.0.0.1"
            && options.get_port() == 55435
            && options.get_database() == Some("slacklogger_tde_test")
            && options.get_username() == role,
        "isolated synthetic target required"
    );
    checked(
        PgPoolOptions::new()
            .max_connections(5)
            .acquire_timeout(Duration::from_secs(5))
            .connect_with(options)
            .await,
    )
}

async fn inspect_public_worker_relations(owner: &PgPool) {
    let inventory: bool = checked(
        sqlx::query_scalar(
            "WITH required(name) AS (VALUES ('workspace_directory_targets'),
             ('slack_method_budget'), ('public_collection_target_admissions'),
             ('public_collector_schedule'))
         SELECT NOT EXISTS (SELECT 1 FROM required t
             LEFT JOIN pg_catalog.pg_namespace n ON n.nspname='public'
             LEFT JOIN pg_catalog.pg_class c ON c.relnamespace=n.oid AND c.relname=t.name
             LEFT JOIN pg_catalog.pg_am a ON a.oid=c.relam
             WHERE c.relkind IS DISTINCT FROM 'r' OR a.amname IS DISTINCT FROM 'tde_heap'
                 OR c.relowner IS DISTINCT FROM (SELECT oid FROM pg_catalog.pg_roles
                     WHERE rolname=current_user))",
        )
        .fetch_one(owner)
        .await,
    );
    assert!(inventory, "four migration-owned encrypted tables required");

    // Resolve the extension-owned inspection API, not an arbitrary same-named
    // function. The worker receives no extra inspection/function privileges.
    let schemas: Vec<String> = checked(
        sqlx::query_scalar(
            "SELECT n.nspname::text FROM pg_catalog.pg_proc p
         JOIN pg_catalog.pg_namespace n ON n.oid=p.pronamespace
         JOIN pg_catalog.pg_depend d ON d.classid='pg_catalog.pg_proc'::regclass
             AND d.objid=p.oid AND d.objsubid=0 AND d.deptype='e'
             AND d.refclassid='pg_catalog.pg_extension'::regclass
         JOIN pg_catalog.pg_extension e ON e.oid=d.refobjid
         WHERE e.extname='pg_tde' AND p.proname='pg_tde_is_encrypted'
             AND p.prokind='f' AND p.pronargs=1 AND p.pronargdefaults=0
             AND p.provariadic=0 AND NOT p.proretset
             AND p.proargtypes[0]='pg_catalog.regclass'::regtype
             AND p.prorettype='pg_catalog.bool'::regtype",
        )
        .fetch_all(owner)
        .await,
    );
    assert!(
        schemas.len() == 1,
        "extension-owned TDE inspection API required"
    );
    let inspection = format!(
        "SELECT \"{}\".pg_tde_is_encrypted($1::text::pg_catalog.regclass)",
        schemas[0].replace('"', "\"\"")
    );
    let relations: Vec<String> = checked(
        sqlx::query_scalar(
            "WITH tables AS (SELECT c.oid,c.reltoastrelid FROM pg_catalog.pg_class c
             JOIN pg_catalog.pg_namespace n ON n.oid=c.relnamespace
             WHERE n.nspname='public' AND c.relkind='r'
                 AND c.relname IN ('workspace_directory_targets','slack_method_budget',
                     'public_collection_target_admissions','public_collector_schedule')),
         heaps AS (SELECT oid FROM tables UNION SELECT reltoastrelid FROM tables
             WHERE reltoastrelid<>0),
         relations AS (SELECT oid FROM heaps UNION SELECT i.indexrelid
             FROM pg_catalog.pg_index i JOIN heaps h ON h.oid=i.indrelid)
         SELECT pg_catalog.quote_ident(n.nspname)||'.'||pg_catalog.quote_ident(c.relname)
         FROM relations r JOIN pg_catalog.pg_class c ON c.oid=r.oid
         JOIN pg_catalog.pg_namespace n ON n.oid=c.relnamespace ORDER BY c.oid",
        )
        .fetch_all(owner)
        .await,
    );
    assert!(
        relations.len() >= 4,
        "encrypted relation inventory required"
    );
    for relation in relations {
        let encrypted: Option<bool> = checked(
            sqlx::query_scalar(&inspection)
                .bind(relation)
                .fetch_one(owner)
                .await,
        );
        assert!(encrypted == Some(true), "fixture relation is not encrypted");
    }
}

async fn assert_worker_modes(app: &PgPool, collector: bool, import: bool) {
    assert_eq!(
        checked(public_worker_role_is_allowed(app, PublicWorkerKind::Collector).await),
        collector,
        "unexpected synthetic collector admission"
    );
    assert_eq!(
        checked(public_worker_role_is_allowed(app, PublicWorkerKind::Import).await),
        import,
        "unexpected synthetic import admission"
    );
}

async fn role_capability_denials(owner: &PgPool, app: &PgPool) {
    for (role, grant, revoke) in [
        (
            "pg_execute_server_program",
            "GRANT pg_execute_server_program TO slacklogger_app WITH INHERIT FALSE, SET TRUE",
            "REVOKE pg_execute_server_program FROM slacklogger_app",
        ),
        (
            "pg_read_server_files",
            "GRANT pg_read_server_files TO slacklogger_app WITH INHERIT FALSE, SET TRUE",
            "REVOKE pg_read_server_files FROM slacklogger_app",
        ),
        (
            "pg_write_server_files",
            "GRANT pg_write_server_files TO slacklogger_app WITH INHERIT FALSE, SET TRUE",
            "REVOKE pg_write_server_files FROM slacklogger_app",
        ),
    ] {
        checked(sqlx::query(grant).execute(owner).await);
        let reachable_only: bool = checked(
            sqlx::query_scalar(
                "SELECT pg_catalog.pg_has_role(current_user,$1::name,'MEMBER')
                 AND pg_catalog.pg_has_role(current_user,$1::name,'SET')
                 AND NOT pg_catalog.pg_has_role(current_user,$1::name,'USAGE')",
            )
            .bind(role)
            .fetch_one(app)
            .await,
        );
        assert!(reachable_only, "noninherited SET ROLE fixture required");
        assert_worker_modes(app, false, false).await;
        checked(sqlx::query(revoke).execute(owner).await);
        assert_worker_modes(app, true, true).await;
    }

    for (grant, revoke) in [
        (
            "GRANT CREATE ON DATABASE slacklogger_tde_test TO slacklogger_app",
            "REVOKE CREATE ON DATABASE slacklogger_tde_test FROM slacklogger_app",
        ),
        (
            "GRANT USAGE ON SCHEMA public TO slacklogger_app WITH GRANT OPTION",
            "REVOKE GRANT OPTION FOR USAGE ON SCHEMA public FROM slacklogger_app",
        ),
        (
            "GRANT UPDATE (blocked) ON slack_method_budget TO slacklogger_app WITH GRANT OPTION",
            "REVOKE GRANT OPTION FOR UPDATE (blocked) ON slack_method_budget FROM slacklogger_app",
        ),
        (
            "GRANT INSERT (next_allowed_at) ON slack_method_budget TO slacklogger_app WITH GRANT OPTION",
            "REVOKE GRANT OPTION FOR INSERT (next_allowed_at) ON slack_method_budget FROM slacklogger_app",
        ),
        (
            "GRANT SELECT ON public_collection_target_admissions TO slacklogger_app WITH GRANT OPTION",
            "REVOKE GRANT OPTION FOR SELECT ON public_collection_target_admissions FROM slacklogger_app",
        ),
    ] {
        checked(sqlx::query(grant).execute(owner).await);
        assert_worker_modes(app, false, false).await;
        checked(sqlx::query(revoke).execute(owner).await);
        assert_worker_modes(app, true, true).await;
    }

    // No role switch, program execution or authority mutation occurs. The
    // no-op function and NOLOGIN probe role remain in this owned fixture.
    for statement in [
        "CREATE ROLE slacklogger_public_denial_fixture NOLOGIN NOINHERIT NOSUPERUSER NOCREATEDB NOCREATEROLE NOREPLICATION NOBYPASSRLS",
        "CREATE FUNCTION public.public_worker_definer_fixture() RETURNS boolean LANGUAGE sql SECURITY DEFINER SET search_path=pg_catalog AS $$ SELECT true $$",
        "REVOKE ALL ON FUNCTION public.public_worker_definer_fixture() FROM PUBLIC,slacklogger_app",
        "GRANT slacklogger_public_denial_fixture TO slacklogger_app WITH INHERIT FALSE, SET TRUE",
    ] {
        checked(sqlx::query(statement).execute(owner).await);
    }
    let reachable_only: bool = checked(sqlx::query_scalar(
        "SELECT pg_catalog.pg_has_role(current_user,'slacklogger_public_denial_fixture','MEMBER')
             AND pg_catalog.pg_has_role(current_user,'slacklogger_public_denial_fixture','SET')
             AND NOT pg_catalog.pg_has_role(current_user,'slacklogger_public_denial_fixture','USAGE')",
    ).fetch_one(app).await);
    assert!(reachable_only, "noninherited capability fixture required");
    assert_worker_modes(app, true, true).await;
    for (grant, revoke) in [
        (
            "GRANT EXECUTE ON FUNCTION public.public_worker_definer_fixture() TO slacklogger_app",
            "REVOKE EXECUTE ON FUNCTION public.public_worker_definer_fixture() FROM slacklogger_app",
        ),
        (
            "GRANT EXECUTE ON FUNCTION public.public_worker_definer_fixture() TO PUBLIC",
            "REVOKE EXECUTE ON FUNCTION public.public_worker_definer_fixture() FROM PUBLIC",
        ),
        (
            "GRANT EXECUTE ON FUNCTION public.public_worker_definer_fixture() TO slacklogger_public_denial_fixture",
            "REVOKE EXECUTE ON FUNCTION public.public_worker_definer_fixture() FROM slacklogger_public_denial_fixture",
        ),
        (
            "GRANT INSERT (workspace_id) ON public_collection_target_admissions TO slacklogger_public_denial_fixture",
            "REVOKE INSERT (workspace_id) ON public_collection_target_admissions FROM slacklogger_public_denial_fixture",
        ),
    ] {
        checked(sqlx::query(grant).execute(owner).await);
        assert_worker_modes(app, false, false).await;
        checked(sqlx::query(revoke).execute(owner).await);
        assert_worker_modes(app, true, true).await;
    }
    checked(
        sqlx::query("REVOKE slacklogger_public_denial_fixture FROM slacklogger_app")
            .execute(owner)
            .await,
    );
    assert_worker_modes(app, true, true).await;
}

async fn required_grant_denials(owner: &PgPool, app: &PgPool) {
    for (revoke, restore, import_allowed) in [
        (
            "REVOKE UPDATE (lock_guard) ON public_collection_target_admissions FROM slacklogger_app",
            "GRANT UPDATE (lock_guard) ON public_collection_target_admissions TO slacklogger_app",
            false,
        ),
        (
            "REVOKE SELECT ON public_collection_target_admissions FROM slacklogger_app",
            "GRANT SELECT ON public_collection_target_admissions TO slacklogger_app",
            false,
        ),
        (
            "REVOKE SELECT (method) ON slack_method_budget FROM slacklogger_app",
            "GRANT SELECT (method) ON slack_method_budget TO slacklogger_app",
            true,
        ),
        (
            "REVOKE INSERT (method) ON slack_method_budget FROM slacklogger_app",
            "GRANT INSERT (method) ON slack_method_budget TO slacklogger_app",
            true,
        ),
        (
            "REVOKE UPDATE (blocked) ON slack_method_budget FROM slacklogger_app",
            "GRANT UPDATE (blocked) ON slack_method_budget TO slacklogger_app",
            true,
        ),
        (
            "REVOKE SELECT ON workspace_directory_targets FROM slacklogger_app",
            "GRANT SELECT ON workspace_directory_targets TO slacklogger_app",
            true,
        ),
        (
            "REVOKE UPDATE (state_json) ON public_collector_schedule FROM slacklogger_app",
            "GRANT UPDATE (state_json) ON public_collector_schedule TO slacklogger_app",
            true,
        ),
    ] {
        checked(sqlx::query(revoke).execute(owner).await);
        assert_worker_modes(app, false, import_allowed).await;
        checked(sqlx::query(restore).execute(owner).await);
        assert_worker_modes(app, true, true).await;
    }
}

async fn page(
    store: &PgStore,
    target: &CollectorTarget,
    window: &PendingWindow,
    fence: archive_sources::CollectorFence,
) -> Result<(), archive_core::ArchiveError> {
    let mapping = ImportMapping::single(
        target.workspace_id(),
        target.channel_id(),
        target.team_id(),
        target.slack_channel_id(),
    )?;
    let bytes = serde_json::to_vec(&json!([{
        "type":"message", "channel":target.slack_channel_id(),
        "user":"U00000001", "ts":"1700000001.000001", "text":"Synthetic collector data"
    }]))
    .map_err(|_| archive_core::ArchiveError::Internal)?;
    let parsed = ImportParser::default().parse(
        &bytes,
        &mapping,
        SourceKind::History,
        ImportProvenance::new("synthetic:multi-target", "2026-10-10", SourceKind::History)?,
    )?;
    let metadata = parsed.metadata(&mapping)?;
    let scope = ImportScope::new(
        window.scope_key().to_owned(),
        target.team_id().to_owned(),
        target.slack_channel_id().to_owned(),
        "history",
        Some(window.oldest().clone()),
        Some(window.latest().clone()),
        None,
    )?;
    store
        .ingest_import_page_scoped_fenced(
            IngestPage {
                workspace_id: target.workspace_id(),
                channel_id: target.channel_id(),
                checkpoint_key: window.scope_key().to_owned(),
                next_cursor: None,
                events: parsed.events,
            },
            metadata,
            scope,
            ImportSourcePageState {
                enumeration_complete: true,
                source_limited: false,
                source_cursor: None,
                thread_parents: None,
                reactions: Vec::new(),
            },
            None,
            target,
            fence,
        )
        .await?;
    Ok(())
}

fn synthetic_hash(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

struct PublicPageCase<'a> {
    key: &'a str,
    ts: &'a str,
    cursor: Option<&'a str>,
}

async fn public_page(
    store: &PgStore,
    target: &CollectorTarget,
    window: &PendingWindow,
    fence: archive_sources::CollectorFence,
    admission: &PublicCollectorAdmission,
    case: PublicPageCase<'_>,
) -> Result<(), archive_core::ArchiveError> {
    let mapping = ImportMapping::single(
        target.workspace_id(),
        target.channel_id(),
        target.team_id(),
        target.slack_channel_id(),
    )?;
    let bytes = serde_json::to_vec(&json!([{
        "type":"message", "channel":target.slack_channel_id(),
        "user":"U00000001", "ts":case.ts, "text":"Synthetic public collector data"
    }]))
    .map_err(|_| archive_core::ArchiveError::Internal)?;
    let parsed = ImportParser::default().parse(
        &bytes,
        &mapping,
        SourceKind::History,
        ImportProvenance::new("synthetic:public-atomic", "2026-10-10", SourceKind::History)?,
    )?;
    let metadata = parsed.metadata(&mapping)?;
    let scope = ImportScope::new(
        case.key,
        target.team_id(),
        target.slack_channel_id(),
        "history",
        Some(window.oldest().clone()),
        Some(window.latest().clone()),
        None,
    )?;
    store
        .ingest_public_import_page_scoped_fenced(
            IngestPage {
                workspace_id: target.workspace_id(),
                channel_id: target.channel_id(),
                checkpoint_key: case.key.to_owned(),
                next_cursor: case.cursor.map(str::to_owned),
                events: parsed.events,
            },
            metadata,
            scope,
            ImportSourcePageState {
                enumeration_complete: case.cursor.is_none(),
                source_limited: false,
                source_cursor: None,
                thread_parents: None,
                reactions: Vec::new(),
            },
            None,
            target,
            fence,
            admission,
        )
        .await?;
    Ok(())
}

// Fingerprints never leave the test or appear in assertions/logs. Include body,
// inbox, checkpoints, coverage, reports and jobs to detect partial rollback.
async fn commit_fingerprint(owner: &PgPool, target: &CollectorTarget) -> String {
    checked(sqlx::query_scalar(
        "SELECT md5(jsonb_build_object(
            'messages',(SELECT jsonb_agg(to_jsonb(r) ORDER BY r.id) FROM messages r WHERE workspace_id=$1 AND channel_id=$2),
            'inbox',(SELECT jsonb_agg(to_jsonb(r) ORDER BY r.id) FROM event_inbox r WHERE workspace_id=$1 AND source_channel_id=$3),
            'checkpoints',(SELECT jsonb_agg(to_jsonb(r) ORDER BY r.checkpoint_key) FROM ingest_checkpoints r WHERE workspace_id=$1 AND channel_id=$2),
            'scopes',(SELECT jsonb_agg(to_jsonb(r) ORDER BY r.id) FROM import_scopes r WHERE workspace_id=$1 AND channel_id=$2),
            'reports',(SELECT jsonb_agg(to_jsonb(r) ORDER BY r.id) FROM import_page_reports r WHERE workspace_id=$1 AND channel_id=$2),
            'pages',(SELECT jsonb_agg(to_jsonb(r) ORDER BY r.scope_id,r.report_id,r.source_cursor) FROM import_scope_pages r JOIN import_scopes s ON s.id=r.scope_id WHERE s.workspace_id=$1 AND s.channel_id=$2),
            'revisions',(SELECT jsonb_agg(to_jsonb(r) ORDER BY r.id) FROM message_revisions r JOIN messages m ON m.id=r.message_id WHERE m.workspace_id=$1 AND m.channel_id=$2),
            'tombstones',(SELECT jsonb_agg(to_jsonb(r) ORDER BY r.source_ts) FROM deletion_tombstones r WHERE workspace_id=$1 AND channel_id=$2),
            'jobs',(SELECT jsonb_agg(to_jsonb(r) ORDER BY r.id) FROM jobs r WHERE workspace_id=$1 AND channel_id=$2)
        )::text)",
    ).bind(target.workspace_id()).bind(target.channel_id()).bind(target.slack_channel_id())
        .fetch_one(owner).await)
}

async fn restore_capability(owner: &PgPool, target: &CollectorTarget) {
    checked(sqlx::query(
        "UPDATE public_collection_target_admissions SET ordinary_public=true,collector_member=true,
             checked_at=clock_timestamp()-interval '1 second',fresh_until=clock_timestamp()+interval '10 minutes'
         WHERE workspace_id=$1 AND channel_id=$2",
    ).bind(target.workspace_id()).bind(target.channel_id()).execute(owner).await);
}

async fn rejected_public_operations(
    owner: &PgPool,
    store: &PgStore,
    target: &CollectorTarget,
    window: &PendingWindow,
    fence: archive_sources::CollectorFence,
    admission: &PublicCollectorAdmission,
) {
    let before = commit_fingerprint(owner, target).await;
    assert!(
        public_page(
            store,
            target,
            window,
            fence,
            admission,
            PublicPageCase {
                key: "synthetic-public-rejected",
                ts: "1700000091.000001",
                cursor: None,
            }
        )
        .await
        .is_err(),
        "revoked public page admitted"
    );
    assert!(
        store
            .mark_public_import_cursor_expired_fenced(
                target,
                fence,
                "synthetic-public-good",
                admission
            )
            .await
            .is_err(),
        "revoked cursor reset admitted"
    );
    assert!(
        before == commit_fingerprint(owner, target).await,
        "rejected public operation changed body/checkpoint/accounting"
    );
}

async fn wait_for_lock(owner: &PgPool, prefix: &str) -> bool {
    for _ in 0..100 {
        let waiting: bool = checked(
            sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM pg_catalog.pg_stat_activity
             WHERE usename='slacklogger_app' AND datname=current_database()
                 AND wait_event_type='Lock' AND query LIKE $1)",
            )
            .bind(prefix)
            .fetch_one(owner)
            .await,
        );
        if waiting {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    false
}

async fn wait_for_expiry(owner: &PgPool, target: &CollectorTarget) -> bool {
    for _ in 0..400 {
        let expired: bool = checked(
            sqlx::query_scalar(
                "SELECT fresh_until<=clock_timestamp() FROM public_collection_target_admissions
             WHERE workspace_id=$1 AND channel_id=$2",
            )
            .bind(target.workspace_id())
            .bind(target.channel_id())
            .fetch_one(owner)
            .await,
        );
        if expired {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    false
}

async fn expect_rejected_task(
    mut task: tokio::task::JoinHandle<Result<(), archive_core::ArchiveError>>,
) {
    let result = match tokio::time::timeout(Duration::from_secs(10), &mut task).await {
        Ok(result) => checked(result),
        Err(_) => {
            task.abort();
            let _ = task.await;
            panic!("bounded synthetic public commit wait exceeded")
        }
    };
    assert!(result.is_err(), "raced public operation admitted");
}

async fn public_commit_regressions(
    owner: &PgPool,
    store: &PgStore,
    targets: &[CollectorTarget],
    window: &PendingWindow,
) {
    let identity: Uuid = checked(
        sqlx::query_scalar(
            "SELECT identity_id FROM ingestion_ledger_database_identity WHERE singleton",
        )
        .fetch_one(owner)
        .await,
    );
    let bindings: Vec<PublicTargetBinding> = targets
        .iter()
        .enumerate()
        .map(|(index, target)| PublicTargetBinding {
            workspace_id: target.workspace_id(),
            channel_id: target.channel_id(),
            slack_team_id: target.team_id().to_owned(),
            slack_channel_id: target.slack_channel_id().to_owned(),
            mapping_evidence_hash: (index + 1).to_string().repeat(64),
            channel_kind: archive_core::public_collection::PublicChannelKind::Public,
        })
        .collect();
    let plan = PublicCollectionPlan {
        version: 1,
        database_identity: identity,
        db_logical_hash: synthetic_hash(&checked(serde_json::to_vec(&(
            "slacklogger.ledger.database.v1",
            identity,
        )))),
        workspace_id: targets[0].workspace_id(),
        slack_team_id: targets[0].team_id().to_owned(),
        targets: bindings,
    };
    let plan_sha = synthetic_hash(&checked(serde_json::to_vec(&plan)));
    for binding in &plan.targets {
        checked(sqlx::query(
            "INSERT INTO workspace_directory_targets(workspace_id,channel_id,source_team_id,source_channel_id)
             VALUES($1,$2,$3,$4)",
        ).bind(binding.workspace_id).bind(binding.channel_id).bind(&binding.slack_team_id)
            .bind(&binding.slack_channel_id).execute(owner).await);
        checked(sqlx::query(
            "INSERT INTO public_collection_target_admissions(workspace_id,channel_id,slack_team_id,slack_channel_id,
                 mapping_evidence_hash,collection_plan_sha256,ordinary_public,collector_member,checked_at,fresh_until)
             VALUES($1,$2,$3,$4,$5,$6,true,true,clock_timestamp(),clock_timestamp()+interval '10 minutes')",
        ).bind(binding.workspace_id).bind(binding.channel_id).bind(&binding.slack_team_id)
            .bind(&binding.slack_channel_id).bind(&binding.mapping_evidence_hash).bind(&plan_sha).execute(owner).await);
    }
    let target = &targets[0];
    let admission = checked(PublicCollectorAdmission::new(
        &plan,
        &plan_sha,
        &plan.targets[0],
    ));
    let session = checked(store.acquire_collector_session(target).await);
    let fence = session.fence();
    checked(
        public_page(
            store,
            target,
            window,
            fence,
            &admission,
            PublicPageCase {
                key: "synthetic-public-good",
                ts: "1700000011.000001",
                cursor: Some("synthetic-public-current"),
            },
        )
        .await,
    );
    checked(
        store
            .mark_public_import_cursor_expired_fenced(
                target,
                fence,
                "synthetic-public-good",
                &admission,
            )
            .await,
    );
    let reset: bool = checked(sqlx::query_scalar(
        "SELECT next_cursor IS NULL AND state='active' AND committed_boundary='1700000011.000001'
         FROM ingest_checkpoints WHERE workspace_id=$1 AND channel_id=$2 AND checkpoint_key='synthetic-public-good'",
    ).bind(target.workspace_id()).bind(target.channel_id()).fetch_one(owner).await);
    assert!(reset, "public cursor restart lost committed boundary");

    let other = checked(PublicCollectorAdmission::new(
        &plan,
        &plan_sha,
        &plan.targets[1],
    ));
    rejected_public_operations(owner, store, target, window, fence, &other).await;
    let wrong_plan = checked(PublicCollectorAdmission::new(
        &plan,
        &"e".repeat(64),
        &plan.targets[0],
    ));
    rejected_public_operations(owner, store, target, window, fence, &wrong_plan).await;
    let mut changed_mapping = plan.clone();
    changed_mapping.targets[0].mapping_evidence_hash = "f".repeat(64);
    let wrong_mapping = checked(PublicCollectorAdmission::new(
        &changed_mapping,
        &plan_sha,
        &changed_mapping.targets[0],
    ));
    rejected_public_operations(owner, store, target, window, fence, &wrong_mapping).await;
    let mut changed_identity = plan.clone();
    changed_identity.database_identity = Uuid::new_v4();
    changed_identity.db_logical_hash = synthetic_hash(&checked(serde_json::to_vec(&(
        "slacklogger.ledger.database.v1",
        changed_identity.database_identity,
    ))));
    let wrong_identity = checked(PublicCollectorAdmission::new(
        &changed_identity,
        &plan_sha,
        &changed_identity.targets[0],
    ));
    rejected_public_operations(owner, store, target, window, fence, &wrong_identity).await;

    for statement in [
        "UPDATE public_collection_target_admissions SET collector_member=false WHERE workspace_id=$1 AND channel_id=$2",
        "UPDATE public_collection_target_admissions SET ordinary_public=false WHERE workspace_id=$1 AND channel_id=$2",
        "UPDATE public_collection_target_admissions SET checked_at=clock_timestamp()-interval '2 minutes',fresh_until=clock_timestamp()-interval '1 minute' WHERE workspace_id=$1 AND channel_id=$2",
    ] {
        checked(
            sqlx::query(statement)
                .bind(target.workspace_id())
                .bind(target.channel_id())
                .execute(owner)
                .await,
        );
        rejected_public_operations(owner, store, target, window, fence, &admission).await;
        restore_capability(owner, target).await;
    }
    checked(sqlx::query("UPDATE workspace_directory_targets SET enabled=false WHERE workspace_id=$1 AND channel_id=$2")
        .bind(target.workspace_id()).bind(target.channel_id()).execute(owner).await);
    rejected_public_operations(owner, store, target, window, fence, &admission).await;
    checked(sqlx::query("UPDATE workspace_directory_targets SET enabled=true WHERE workspace_id=$1 AND channel_id=$2")
        .bind(target.workspace_id()).bind(target.channel_id()).execute(owner).await);

    // Actual admission-row contention: not a sequential cancellation test.
    let before = commit_fingerprint(owner, target).await;
    let mut revoke = checked(owner.begin().await);
    checked(sqlx::query("UPDATE public_collection_target_admissions SET collector_member=false WHERE workspace_id=$1 AND channel_id=$2")
        .bind(target.workspace_id()).bind(target.channel_id()).execute(&mut *revoke).await);
    let child_store = store.clone();
    let child_target = target.clone();
    let child_window = window.clone();
    let child_admission = admission.clone();
    let task = tokio::spawn(async move {
        public_page(
            &child_store,
            &child_target,
            &child_window,
            fence,
            &child_admission,
            PublicPageCase {
                key: "synthetic-public-row-race",
                ts: "1700000021.000001",
                cursor: None,
            },
        )
        .await
    });
    let waiting = wait_for_lock(owner, "SELECT c.id FROM public.workspaces w%").await;
    checked(revoke.commit().await);
    expect_rejected_task(task).await;
    assert!(waiting, "actual public admission row-lock wait required");
    assert!(
        before == commit_fingerprint(owner, target).await,
        "row-race changed body/checkpoint/accounting"
    );
    restore_capability(owner, target).await;

    // Registry writers must serialize on the existing advisory protocol, even
    // though the read-only worker receives no registry UPDATE column grant.
    let before = commit_fingerprint(owner, target).await;
    let mut disable = checked(owner.begin().await);
    checked(sqlx::query("UPDATE workspace_directory_targets SET enabled=false WHERE workspace_id=$1 AND channel_id=$2")
        .bind(target.workspace_id()).bind(target.channel_id()).execute(&mut *disable).await);
    let child_store = store.clone();
    let child_target = target.clone();
    let child_window = window.clone();
    let child_admission = admission.clone();
    let task = tokio::spawn(async move {
        public_page(
            &child_store,
            &child_target,
            &child_window,
            fence,
            &child_admission,
            PublicPageCase {
                key: "synthetic-public-registry-race",
                ts: "1700000031.000001",
                cursor: None,
            },
        )
        .await
    });
    let waiting = wait_for_lock(
        owner,
        "SELECT pg_catalog.pg_advisory_xact_lock(1836217138,120012)%",
    )
    .await;
    checked(disable.commit().await);
    expect_rejected_task(task).await;
    assert!(waiting, "actual registry advisory wait required");
    assert!(
        before == commit_fingerprint(owner, target).await,
        "registry-race changed body/checkpoint/accounting"
    );
    checked(sqlx::query("UPDATE workspace_directory_targets SET enabled=true WHERE workspace_id=$1 AND channel_id=$2")
        .bind(target.workspace_id()).bind(target.channel_id()).execute(owner).await);

    // First prove a retained cursor. For each API, hold the checkpoint row after
    // admission passes, let DB time expire, and release. Page ingestion has
    // already written uncommitted body/inbox data by this checkpoint wait.
    checked(
        public_page(
            store,
            target,
            window,
            fence,
            &admission,
            PublicPageCase {
                key: "synthetic-public-good",
                ts: "1700000041.000001",
                cursor: Some("synthetic-public-retained"),
            },
        )
        .await,
    );
    for cursor_reset in [false, true] {
        let before = commit_fingerprint(owner, target).await;
        checked(sqlx::query(
            "UPDATE public_collection_target_admissions SET checked_at=clock_timestamp()-interval '1 second',
                 fresh_until=clock_timestamp()+interval '5 seconds' WHERE workspace_id=$1 AND channel_id=$2",
        ).bind(target.workspace_id()).bind(target.channel_id()).execute(owner).await);
        let mut blocker = checked(owner.begin().await);
        let _: String = checked(sqlx::query_scalar(
            "SELECT checkpoint_key FROM ingest_checkpoints WHERE workspace_id=$1 AND channel_id=$2
                 AND checkpoint_key='synthetic-public-good' FOR UPDATE",
        ).bind(target.workspace_id()).bind(target.channel_id()).fetch_one(&mut *blocker).await);
        let child_store = store.clone();
        let child_target = target.clone();
        let child_window = window.clone();
        let child_admission = admission.clone();
        let task = tokio::spawn(async move {
            if cursor_reset {
                child_store
                    .mark_public_import_cursor_expired_fenced(
                        &child_target,
                        fence,
                        "synthetic-public-good",
                        &child_admission,
                    )
                    .await
            } else {
                public_page(
                    &child_store,
                    &child_target,
                    &child_window,
                    fence,
                    &child_admission,
                    PublicPageCase {
                        key: "synthetic-public-good",
                        ts: "1700000051.000001",
                        cursor: None,
                    },
                )
                .await
            }
        });
        let waiting = wait_for_lock(owner, "INSERT INTO ingest_checkpoints%").await;
        let expired = wait_for_expiry(owner, target).await;
        checked(blocker.commit().await);
        expect_rejected_task(task).await;
        assert!(
            waiting && expired,
            "actual checkpoint wait through DB expiry required"
        );
        assert!(
            before == commit_fingerprint(owner, target).await,
            "expired transaction changed body/checkpoint/accounting"
        );
        restore_capability(owner, target).await;
    }
    // A replaced fence still cannot commit with otherwise valid public evidence.
    let stale = archive_sources::CollectorFence::new(target, fence.epoch() - 1).unwrap();
    rejected_public_operations(owner, store, target, window, stale, &admission).await;
    checked(session.release().await);
}

async fn schedule_persistence_regression(
    owner: &PgPool,
    store: &PgStore,
    target: &CollectorTarget,
) {
    let identity = "d".repeat(64);
    let state = json!({ "version":1, "identity":identity, "next_turn":1, "last_clock":1,
        "sequence":1, "targets":[{"channel_id":target.channel_id()}] });
    checked(sqlx::query(
        "INSERT INTO public_collector_schedule(workspace_id,source_team_id,schedule_sha256,state_json)
         VALUES($1,$2,$3,$4)",
    ).bind(target.workspace_id()).bind(target.team_id()).bind(&identity).bind(&state)
        .execute(store.pool()).await);
    let mut forward = state.clone();
    for field in ["next_turn", "last_clock", "sequence"] {
        forward[field] = json!(2);
    }
    checked(sqlx::query(
        "UPDATE public_collector_schedule SET state_json=$2,updated_at=clock_timestamp() WHERE workspace_id=$1",
    ).bind(target.workspace_id()).bind(&forward).execute(store.pool()).await);
    for field in ["next_turn", "last_clock", "sequence"] {
        let mut backwards = forward.clone();
        backwards[field] = json!(1);
        assert!(
            sqlx::query("UPDATE public_collector_schedule SET state_json=$2 WHERE workspace_id=$1")
                .bind(target.workspace_id())
                .bind(backwards)
                .execute(store.pool())
                .await
                .is_err(),
            "schedule pacing moved backwards"
        );
    }
    assert!(
        sqlx::query(
            "UPDATE public_collector_schedule SET source_team_id='T00000009' WHERE workspace_id=$1"
        )
        .bind(target.workspace_id())
        .execute(store.pool())
        .await
        .is_err(),
        "schedule scope update allowed"
    );
    assert!(
        sqlx::query("DELETE FROM public_collector_schedule WHERE workspace_id=$1")
            .bind(target.workspace_id())
            .execute(store.pool())
            .await
            .is_err(),
        "schedule delete allowed"
    );
    let retained: bool = checked(
        sqlx::query_scalar(
            "SELECT state_json=$2 AND source_team_id=$3 AND schedule_sha256=$4
         FROM public_collector_schedule WHERE workspace_id=$1",
        )
        .bind(target.workspace_id())
        .bind(forward)
        .bind(target.team_id())
        .bind(identity)
        .fetch_one(owner)
        .await,
    );
    assert!(retained, "failed schedule mutation changed durable state");
}

#[tokio::test]
#[ignore = "parent-owned isolated synthetic PG17/TDE fixture after public-native migration"]
async fn public_targets_keep_separate_checkpoints_and_reject_retired_or_stale_writers() {
    assert_eq!(
        std::env::var("SLACKLOGGER_MODE").ok().as_deref(),
        Some("d0")
    );
    assert_eq!(
        std::env::var("SLACKLOGGER_D0_ISOLATED_PUBLIC_COLLECTOR_TEST")
            .ok()
            .as_deref(),
        Some("1")
    );
    checked(d0_isolation::require());
    let owner = connect("TEST_DATABASE_URL", "slacklogger_owner").await;
    let app = connect("TEST_APP_DATABASE_URL", "slacklogger_app").await;
    let profile: bool = checked(
        sqlx::query_scalar(
            "SELECT current_setting('server_version_num')::int BETWEEN 170000 AND 179999
         AND current_setting('default_table_access_method')='tde_heap'
         AND current_setting('pg_tde.enforce_encryption')='on'
         AND current_setting('pg_tde.wal_encrypt')='on'
         AND EXISTS(SELECT 1 FROM pg_extension WHERE extname='pg_tde')",
        )
        .fetch_one(&owner)
        .await,
    );
    assert!(profile, "encrypted PG17 fixture required");
    inspect_public_worker_relations(&owner).await;
    let restricted: bool = checked(
        sqlx::query_scalar(
            "SELECT NOT rolsuper AND NOT rolbypassrls AND NOT rolcreatedb AND NOT rolcreaterole
         AND NOT pg_has_role(current_user,'slacklogger_owner','MEMBER')
         FROM pg_roles WHERE rolname=current_user",
        )
        .fetch_one(&app)
        .await,
    );
    assert!(restricted, "nonowner collector required");
    assert!(!checked(
        public_worker_role_is_allowed(&owner, PublicWorkerKind::Collector).await
    ));
    assert!(checked(
        public_worker_role_is_allowed(&app, PublicWorkerKind::Import).await
    ));
    assert!(!checked(
        public_worker_role_is_allowed(&app, PublicWorkerKind::Collector).await
    ));
    for statement in [
        "GRANT SELECT ON workspace_directory_targets TO slacklogger_app",
        "GRANT SELECT (workspace_id,source_team_id,method,next_allowed_at,blocked) ON slack_method_budget TO slacklogger_app",
        "GRANT INSERT (workspace_id,source_team_id,method,next_allowed_at) ON slack_method_budget TO slacklogger_app",
        "GRANT UPDATE (next_allowed_at,blocked) ON slack_method_budget TO slacklogger_app",
        "GRANT SELECT (workspace_id,source_team_id,schedule_sha256,state_json) ON public_collector_schedule TO slacklogger_app",
        "GRANT INSERT (workspace_id,source_team_id,schedule_sha256,state_json) ON public_collector_schedule TO slacklogger_app",
        "GRANT UPDATE (state_json,updated_at) ON public_collector_schedule TO slacklogger_app",
    ] {
        checked(sqlx::query(statement).execute(&owner).await);
    }
    assert!(checked(
        public_worker_role_is_allowed(&app, PublicWorkerKind::Collector).await
    ));
    for (grant, revoke) in [
        (
            "GRANT INSERT (workspace_id) ON public_collection_target_admissions TO slacklogger_app",
            "REVOKE INSERT (workspace_id) ON public_collection_target_admissions FROM slacklogger_app",
        ),
        (
            "GRANT UPDATE (collector_member) ON public_collection_target_admissions TO slacklogger_app",
            "REVOKE UPDATE (collector_member) ON public_collection_target_admissions FROM slacklogger_app",
        ),
        (
            "GRANT INSERT (blocked) ON slack_method_budget TO slacklogger_app",
            "REVOKE INSERT (blocked) ON slack_method_budget FROM slacklogger_app",
        ),
        (
            "GRANT UPDATE (source_team_id) ON public_collector_schedule TO slacklogger_app",
            "REVOKE UPDATE (source_team_id) ON public_collector_schedule FROM slacklogger_app",
        ),
        (
            "GRANT UPDATE (ordinary_public) ON public_collection_target_admissions TO PUBLIC",
            "REVOKE UPDATE (ordinary_public) ON public_collection_target_admissions FROM PUBLIC",
        ),
    ] {
        checked(sqlx::query(grant).execute(&owner).await);
        assert!(!checked(
            public_worker_role_is_allowed(&app, PublicWorkerKind::Collector).await
        ));
        assert!(!checked(
            public_worker_role_is_allowed(&app, PublicWorkerKind::Import).await
        ));
        checked(sqlx::query(revoke).execute(&owner).await);
        assert!(checked(
            public_worker_role_is_allowed(&app, PublicWorkerKind::Collector).await
        ));
    }
    role_capability_denials(&owner, &app).await;
    required_grant_denials(&owner, &app).await;
    let workspace = Uuid::new_v4();
    checked(
        sqlx::query(
            "INSERT INTO workspaces(id,slack_team_id,display_name,state)
         VALUES($1,'T00000002','Synthetic collector','enabled')",
        )
        .bind(workspace)
        .execute(&owner)
        .await,
    );
    let mut targets = Vec::new();
    for slack_channel in ["C00000001", "C00000002"] {
        let channel = Uuid::new_v4();
        checked(
            sqlx::query(
                "INSERT INTO channels(id,workspace_id,slack_channel_id,name,kind,collected)
             VALUES($1,$2,$3,'synthetic','public',true)",
            )
            .bind(channel)
            .bind(workspace)
            .bind(slack_channel)
            .execute(&owner)
            .await,
        );
        checked(sqlx::query(
            "INSERT INTO collection_targets(workspace_id,channel_id,approved_scope,enabled,checked_at)
             VALUES($1,$2,'messages',true,clock_timestamp())",
        ).bind(workspace).bind(channel).execute(&owner).await);
        targets.push(checked(CollectorTarget::new(
            workspace,
            channel,
            "T00000002",
            slack_channel,
        )));
    }
    let mut store = checked(PgStore::new(app, vec![42; 32]));
    let config = checked(CollectorConfig::new(
        Duration::from_secs(300),
        Duration::from_secs(600),
    ));
    let bootstrap = checked(SlackTs::parse("1700000000.000001"));
    let through = checked(SlackTs::parse("1700001800.000001"));
    let mut saved = Vec::new();
    // Runtime schedules one target at a time; each released session frees the pool slot.
    for target in &targets {
        let session = checked(store.acquire_collector_session(target).await);
        assert!(store.acquire_collector_session(target).await.is_err());
        let mut state = checked(CollectorState::new(
            target.clone(),
            config.clone(),
            bootstrap.clone(),
        ));
        let CollectorPlan::Run(window) = checked(state.plan_cycle(through.clone())) else {
            panic!("synthetic pending window required")
        };
        checked(store.persist(&state, session.fence()).await);
        checked(page(&store, target, &window, session.fence()).await);
        saved.push((state, window, session.fence()));
        checked(session.release().await);
    }
    let count: i64 = checked(
        sqlx::query_scalar("SELECT count(*) FROM messages WHERE workspace_id=$1")
            .bind(workspace)
            .fetch_one(&owner)
            .await,
    );
    assert_eq!(count, 2, "same timestamp in two channels remains separate");
    public_commit_regressions(&owner, &store, &targets, &saved[0].1).await;
    schedule_persistence_regression(&owner, &store, &targets[0]).await;
    let next = checked(store.acquire_collector_session(&targets[1]).await);
    assert!(next.fence().epoch() > saved[1].2.epoch());
    assert!(store.load(&targets[1], saved[1].2).await.is_err());
    assert!(
        page(&store, &targets[1], &saved[1].1, saved[1].2)
            .await
            .is_err()
    );
    let resumed =
        checked(store.load(&targets[1], next.fence()).await).expect("saved state required");
    assert_eq!(resumed.pending_window(), Some(&saved[1].1));
    // Fences are bound to their target. Equal epoch numbers across channels
    // carry no authority: a fence minted for targets[1] with targets[0]'s
    // currently stored epoch must be refused by every target-scoped operation.
    let stored_epoch_0: i64 = checked(
        sqlx::query_scalar(
            "SELECT fence_epoch FROM collector_channel_state WHERE workspace_id=$1 AND channel_id=$2",
        )
        .bind(workspace)
        .bind(targets[0].channel_id())
        .fetch_one(&owner)
        .await,
    );
    let cross = checked(archive_sources::CollectorFence::new(
        &targets[1],
        checked(u64::try_from(stored_epoch_0)),
    ));
    assert!(matches!(
        store.load(&targets[0], cross).await,
        Err(archive_sources::CollectorPersistenceError::FenceTargetMismatch)
    ));
    assert!(matches!(
        store.persist(&saved[0].0, cross).await,
        Err(archive_sources::CollectorPersistenceError::FenceTargetMismatch)
    ));
    assert!(
        page(&store, &targets[0], &saved[0].1, cross).await.is_err(),
        "cross-target fence must not commit a page"
    );
    let reverse = checked(archive_sources::CollectorFence::new(
        &targets[0],
        next.fence().epoch(),
    ));
    assert!(matches!(
        store.load(&targets[1], reverse).await,
        Err(archive_sources::CollectorPersistenceError::FenceTargetMismatch)
    ));
    // The target's own current fence still reads its saved state.
    let own_0 = checked(archive_sources::CollectorFence::new(
        &targets[0],
        checked(u64::try_from(stored_epoch_0)),
    ));
    assert!(checked(store.load(&targets[0], own_0).await).is_some());

    checked(
        sqlx::query(
            "UPDATE collection_targets SET enabled=false WHERE workspace_id=$1 AND channel_id=$2",
        )
        .bind(workspace)
        .bind(targets[0].channel_id())
        .execute(&owner)
        .await,
    );
    assert!(store.acquire_collector_session(&targets[0]).await.is_err());
    assert!(store.persist(&saved[0].0, saved[0].2).await.is_err());
    assert!(
        page(&store, &targets[0], &saved[0].1, saved[0].2)
            .await
            .is_err()
    );
    checked(page(&store, &targets[1], &saved[1].1, next.fence()).await);
    checked(store.persist(&resumed, next.fence()).await);
    checked(next.release().await);
    checked(
        sqlx::query("UPDATE channels SET kind='unknown' WHERE workspace_id=$1 AND id=$2")
            .bind(workspace)
            .bind(targets[1].channel_id())
            .execute(&owner)
            .await,
    );
    assert!(store.acquire_collector_session(&targets[1]).await.is_err());
    store.pool().close().await;
    owner.close().await;
    // Retain all fixture rows. The parent stops only this owned fixture.
}
