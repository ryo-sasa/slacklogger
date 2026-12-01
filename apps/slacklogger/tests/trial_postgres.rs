//! Parent-provisioned, fresh PG17 synthetic acceptance; Linux requires the shared
//! namespace/TDE admission profile. No HTTP client/listener or real Slack data.
//! Opt in with SLACKLOGGER_TRIAL_SYNTHETIC=1 and SLACKLOGGER_TRIAL_FIXTURE pointing
//! directly under the admitted root. Run ignored with --test-threads=1.
//!
//! The parent creates the database, extensions and four dedicated roles. The
//! migration owner must be able to grant/revoke fixture table privileges and
//! membership in the fixture admin role. That role is temporarily a privilege
//! carrier BEFORE management grants; no extra roles/functions are created.
//! Failed fixtures are retained; this test never drops a database or directory.
#![cfg(unix)]

#[path = "support/synthetic_postgres.rs"]
mod synthetic_postgres;

use archive_adapters::{
    PgBrowserSessions, PgStore,
    membership_sync::PgMembershipSync,
    trial_provisioning::{
        CollectionAction, LEGACY_MEMBERSHIP_SOURCE, LegacyExpectation, PgTrialProvisioning,
        TrialError, TrialSpec,
    },
};
use archive_auth::{
    AuthError,
    session::{BrowserSessionStore, new_session_secret, session_digest},
};
use archive_core::{
    ArchiveError, AuthContext, PageRequest,
    membership::{
        MEMBERSHIP_SOURCE, MembershipScope, MembershipSource, MembershipSyncError,
        MembershipSyncStore, MembershipViewer, synchronize_membership,
    },
};
use archive_sources::membership::{
    MembershipFetchLimits, MembershipHttpResponse, MembershipHttpTransport, MembershipRequest,
    SlackMembershipSource,
};
use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::{
    ConnectOptions, PgPool, Row,
    postgres::{PgConnectOptions, PgPoolOptions, PgSslMode},
};
use std::{
    collections::VecDeque,
    path::PathBuf,
    sync::{Arc, Mutex},
    time::Duration,
};
use uuid::Uuid;

#[track_caller]
fn checked<T, E>(result: Result<T, E>) -> T {
    result
        .ok()
        .expect("synthetic trial acceptance operation failed")
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Fixture {
    socket_dir: PathBuf,
    data_dir: PathBuf,
    database: String,
    owner_user: String,
    admin_user: String,
    writer_user: String,
    web_user: String,
}

fn fixture(admission: &synthetic_postgres::Admission) -> Fixture {
    assert!(
        std::env::var("SLACKLOGGER_TRIAL_SYNTHETIC").ok().as_deref() == Some("1"),
        "explicit synthetic trial opt-in required"
    );
    let path = PathBuf::from(
        std::env::var_os("SLACKLOGGER_TRIAL_FIXTURE").expect("explicit trial fixture required"),
    );
    let cfg: Fixture = checked(serde_json::from_slice(&admission.read_config(&path)));
    let root = path.parent().expect("fixture root required");
    admission.directory(root);
    admission.directories(&cfg.socket_dir, &cfg.data_dir);
    assert!(
        cfg.socket_dir == root.join("socket") && cfg.data_dir == root.join("pgdata"),
        "fixture config must be directly under the socket/PGDATA root"
    );
    assert!(
        cfg.owner_user == "slacklogger_trial_owner",
        "fixture owner mismatch"
    );
    for (value, prefix) in [
        (&cfg.database, "slacklogger_trial_r"),
        (&cfg.admin_user, "slacklogger_trial_admin_r"),
        (&cfg.writer_user, "slacklogger_trial_writer_r"),
        (&cfg.web_user, "slacklogger_trial_web_r"),
    ] {
        let suffix = value
            .strip_prefix(prefix)
            .expect("fixture identifier mismatch");
        assert!(
            (1..=3).contains(&suffix.len()) && suffix.bytes().all(|b| b.is_ascii_digit()),
            "fixture identifier suffix rejected"
        );
    }
    cfg
}

async fn connect(admission: &synthetic_postgres::Admission, cfg: &Fixture, user: &str) -> PgPool {
    let options = PgConnectOptions::new_without_pgpass()
        .host(cfg.socket_dir.to_str().expect("fixture socket encoding"))
        .port(65432)
        .database(&cfg.database)
        .username(user)
        .password("")
        .ssl_mode(PgSslMode::Disable)
        .application_name("slacklogger-trial-synthetic")
        .options([
            ("statement_timeout", "10000"),
            ("lock_timeout", "5000"),
            ("search_path", "public"),
        ])
        .disable_statement_logging();
    let pool = checked(
        PgPoolOptions::new()
            .max_connections(4)
            .acquire_timeout(Duration::from_secs(5))
            .after_connect(|connection, _| {
                Box::pin(async move {
                    sqlx::query(
                        "SET SESSION CHARACTERISTICS AS TRANSACTION ISOLATION LEVEL READ COMMITTED",
                    )
                    .execute(connection)
                    .await?;
                    Ok(())
                })
            })
            .connect_with(options)
            .await,
    );
    admission.identity(&pool, &cfg.database, user).await;
    pool
}

async fn sql(pool: &PgPool, statement: &str) {
    checked(sqlx::query(statement).execute(pool).await);
}

async fn runtime_grants(owner: &PgPool, cfg: &Fixture) {
    // Only bounded, fixed-prefix fixture identifiers are interpolated as roles.
    for role in [&cfg.admin_user, &cfg.writer_user, &cfg.web_user] {
        sql(
            owner,
            &format!("GRANT USAGE ON SCHEMA public TO \"{role}\""),
        )
        .await;
    }
    // Migration 0022: the admission predicate is SECURITY INVOKER and reads the
    // policy switch. The admin (trial apply binds the target), writer (membership
    // sync) and web (store reads) roles reach it.
    for role in [&cfg.admin_user, &cfg.writer_user, &cfg.web_user] {
        sql(
            owner,
            &format!(
                "GRANT EXECUTE ON FUNCTION public.channel_kind_admitted(uuid,text) TO \"{role}\""
            ),
        )
        .await;
        sql(
            owner,
            &format!("GRANT SELECT ON public.private_channel_policies TO \"{role}\""),
        )
        .await;
    }
    let writer = &cfg.writer_user;
    sql(owner, &format!("GRANT SELECT ON principals,workspaces,channels,collection_targets,slack_users,slack_identity_links,memberships,membership_sync_state,browser_login_policies,workspace_directory_state,workspace_directory_accounts,workspace_directory_targets TO \"{writer}\"")).await;
    sql(owner, &format!("GRANT INSERT (workspace_id,channel_id,slack_user_id,state,checked_at,fresh_until,generation,source) ON memberships TO \"{writer}\"")).await;
    sql(
        owner,
        &format!(
            "GRANT UPDATE (state,checked_at,fresh_until,generation) ON memberships TO \"{writer}\""
        ),
    )
    .await;
    sql(owner, &format!("GRANT UPDATE (fence,run_id,observed_at,fresh_until,lease_expires_at,next_attempt_at,blocked,failure_count,last_failure_code,last_failure_at,last_completed_run_id,last_completed_revision,last_completed_scope_digest,last_completed_fence,last_completed_at,last_completed_observed_at,last_completed_fresh_until,last_completed_pages,last_completed_active,last_completed_inactive) ON membership_sync_state TO \"{writer}\"")).await;
    sql(owner, &format!("GRANT SELECT (workspace_id,source_team_id,method,next_allowed_at,blocked) ON slack_method_budget TO \"{writer}\"")).await;
    sql(owner, &format!("GRANT INSERT (workspace_id,source_team_id,method,next_allowed_at) ON slack_method_budget TO \"{writer}\"")).await;
    sql(
        owner,
        &format!("GRANT UPDATE (next_allowed_at,blocked) ON slack_method_budget TO \"{writer}\""),
    )
    .await;
    let web = &cfg.web_user;
    sql(owner, &format!("GRANT SELECT ON principals,workspaces,slack_users,slack_identity_links,browser_login_policies,sessions,channels,collection_targets,memberships,workspace_directory_state,workspace_directory_accounts TO \"{web}\"")).await;
    sql(owner, &format!("GRANT SELECT (workspace_id,slack_user_id,display_name,deleted,is_bot) ON legacy_user_profiles TO \"{web}\"")).await;
    sql(owner, &format!("GRANT INSERT (id,principal_id,token_digest,expires_at,slack_identity_link_id,browser_workspace_id,browser_generation) ON sessions TO \"{web}\"")).await;
    sql(
        owner,
        &format!("GRANT UPDATE (revoked_at) ON sessions TO \"{web}\""),
    )
    .await;
}

async fn manager_grants(owner: &PgPool, cfg: &Fixture) {
    let admin = &cfg.admin_user;
    sql(owner, &format!("GRANT SELECT ON principals,workspaces,channels,slack_users,slack_identity_links,collection_targets,memberships,membership_sync_state,browser_login_policies,workspace_directory_state,workspace_directory_accounts,workspace_directory_targets TO \"{admin}\"")).await;
    sql(
        owner,
        &format!("GRANT UPDATE (enabled) ON workspace_directory_targets TO \"{admin}\""),
    )
    .await;
    sql(
        owner,
        &format!(
            "GRANT INSERT,UPDATE ON membership_sync_state,browser_login_policies TO \"{admin}\""
        ),
    )
    .await;
    sql(
        owner,
        &format!(
            "GRANT UPDATE (state,checked_at,fresh_until,generation) ON memberships TO \"{admin}\""
        ),
    )
    .await;
    sql(owner, &format!("GRANT INSERT (workspace_id,channel_id,approved_scope,enabled,checked_at) ON collection_targets TO \"{admin}\"")).await;
    sql(
        owner,
        &format!("GRANT UPDATE (enabled,checked_at) ON collection_targets TO \"{admin}\""),
    )
    .await;
}

async fn manager_is_restricted(pool: &PgPool) {
    let restricted: bool = checked(sqlx::query_scalar(
        "SELECT NOT r.rolsuper AND NOT r.rolbypassrls AND NOT r.rolcreaterole
             AND NOT r.rolcreatedb AND NOT r.rolreplication
             AND NOT EXISTS (SELECT 1 FROM pg_catalog.pg_auth_members WHERE member=r.oid)
             AND NOT EXISTS (SELECT 1 FROM pg_catalog.pg_database WHERE datname=current_database() AND datdba=r.oid)
             AND NOT EXISTS (SELECT 1 FROM pg_catalog.pg_class c
                 JOIN pg_catalog.pg_namespace n ON n.oid=c.relnamespace
                 WHERE n.nspname='public' AND c.relowner=r.oid)
             AND NOT EXISTS (SELECT 1 FROM (VALUES ('principals'),('workspaces'),('channels'),
                 ('slack_users'),('slack_identity_links'),('sessions')) t(name)
                 WHERE pg_catalog.has_table_privilege(current_user,'public.'||t.name,'INSERT,UPDATE,DELETE,TRUNCATE')
                     OR pg_catalog.has_any_column_privilege(current_user,'public.'||t.name,'INSERT,UPDATE'))
             AND NOT EXISTS (SELECT 1 FROM (VALUES ('workspace_id'),('channel_id'),('approved_scope')) c(name)
                 WHERE pg_catalog.has_column_privilege(current_user,'public.collection_targets',c.name,'UPDATE'))
         FROM pg_catalog.pg_roles r WHERE r.rolname=current_user",
    ).fetch_one(pool).await);
    assert!(
        restricted,
        "manager fixture has extra ownership or identity/session write capabilities"
    );
}

async fn admitted(web: &PgBrowserSessions, writer: &PgMembershipSync) {
    checked(web.check_role().await);
    checked(writer.check_role().await);
}

async fn maintain_boundaries(
    owner: &PgPool,
    cfg: &Fixture,
    web: &PgBrowserSessions,
    writer: &PgMembershipSync,
    web_pool: &PgPool,
    writer_pool: &PgPool,
) {
    // No skip on PG16: this acceptance specifically requires PG17 semantics.
    let pg17: bool = checked(
        sqlx::query_scalar(
            "SELECT current_setting('server_version_num')::integer BETWEEN 170000 AND 179999",
        )
        .fetch_one(owner)
        .await,
    );
    assert!(pg17, "PG17 fixture required for MAINTAIN acceptance");
    admitted(web, writer).await;
    for (role, browser) in [(&cfg.web_user, true), (&cfg.writer_user, false)] {
        sql(owner, &format!("GRANT MAINTAIN ON channels TO \"{role}\"")).await;
        if browser {
            assert!(web.check_role().await == Err(AuthError::Configuration));
            checked(writer.check_role().await);
        } else {
            assert!(writer.check_role().await == Err(MembershipSyncError::Configuration));
            checked(web.check_role().await);
        }
        sql(
            owner,
            &format!("REVOKE MAINTAIN ON channels FROM \"{role}\""),
        )
        .await;
        admitted(web, writer).await;
    }
    sql(owner, "GRANT MAINTAIN ON channels TO PUBLIC").await;
    assert!(web.check_role().await == Err(AuthError::Configuration));
    assert!(writer.check_role().await == Err(MembershipSyncError::Configuration));
    sql(owner, "REVOKE MAINTAIN ON channels FROM PUBLIC").await;
    admitted(web, writer).await;

    // The existing empty admin role is the carrier, before manager_grants. This
    // avoids fixture role creation and isolates MAINTAIN from management writes.
    let carrier = &cfg.admin_user;
    for (role, browser, pool) in [
        (&cfg.web_user, true, web_pool),
        (&cfg.writer_user, false, writer_pool),
    ] {
        for inherit in [true, false] {
            let inherit_option = if inherit { "TRUE" } else { "FALSE" };
            sql(
                owner,
                &format!(
                    "GRANT \"{carrier}\" TO \"{role}\" WITH INHERIT {inherit_option}, SET TRUE"
                ),
            )
            .await;
            // Reachability alone must not reject the otherwise unprivileged carrier.
            admitted(web, writer).await;
            sql(
                owner,
                &format!("GRANT MAINTAIN ON channels TO \"{carrier}\""),
            )
            .await;
            let effective: bool = checked(sqlx::query_scalar(
                "SELECT pg_catalog.has_table_privilege(current_user, 'public.channels', 'MAINTAIN')",
            ).fetch_one(pool).await);
            assert!(
                effective == inherit,
                "fixture inheritance option did not take effect"
            );
            if browser {
                assert!(web.check_role().await == Err(AuthError::Configuration));
            } else {
                assert!(writer.check_role().await == Err(MembershipSyncError::Configuration));
            }
            sql(
                owner,
                &format!("REVOKE MAINTAIN ON channels FROM \"{carrier}\""),
            )
            .await;
            // Check while the membership edge still exists, then remove the edge.
            admitted(web, writer).await;
            sql(owner, &format!("REVOKE \"{carrier}\" FROM \"{role}\"")).await;
            admitted(web, writer).await;
        }
    }
}

async fn viewer(owner: &PgPool, workspace: Uuid, user: &str) -> MembershipViewer {
    let viewer = MembershipViewer {
        principal_id: Uuid::new_v4(),
        identity_link_id: Uuid::new_v4(),
        slack_user_id: user.to_owned(),
    };
    checked(
        sqlx::query(
            "INSERT INTO principals (id,display_name) VALUES ($1,'Synthetic trial person')",
        )
        .bind(viewer.principal_id)
        .execute(owner)
        .await,
    );
    checked(
        sqlx::query("INSERT INTO slack_users (workspace_id,slack_user_id) VALUES ($1,$2)")
            .bind(workspace)
            .bind(user)
            .execute(owner)
            .await,
    );
    checked(sqlx::query("INSERT INTO slack_identity_links (id,principal_id,workspace_id,slack_user_id,verified_at) VALUES ($1,$2,$3,$4,clock_timestamp())")
        .bind(viewer.identity_link_id).bind(viewer.principal_id).bind(workspace).bind(user).execute(owner).await);
    viewer
}

async fn seed(owner: &PgPool, label: &str) -> TrialSpec {
    let workspace = Uuid::new_v4();
    let team = format!("T{label}");
    checked(
        sqlx::query("INSERT INTO workspaces (id,slack_team_id) VALUES ($1,$2)")
            .bind(workspace)
            .bind(&team)
            .execute(owner)
            .await,
    );
    let viewer = viewer(owner, workspace, "UTRIAL").await;
    let scope = MembershipScope {
        workspace_id: workspace,
        slack_team_id: team,
        channel_id: Uuid::new_v4(),
        slack_channel_id: format!("C{label}"),
        viewers: vec![viewer],
    };
    insert_channel(owner, &scope).await;
    TrialSpec {
        scope,
        collection_action: CollectionAction::EnableMessages,
        freshness_seconds: 600,
        interval_seconds: 120,
    }
}

async fn insert_channel(owner: &PgPool, scope: &MembershipScope) {
    checked(sqlx::query("INSERT INTO channels (id,workspace_id,slack_channel_id,name,kind,collected) VALUES ($1,$2,$3,'synthetic-trial','public',true)")
        .bind(scope.channel_id).bind(scope.workspace_id).bind(&scope.slack_channel_id).execute(owner).await);
}

async fn target(owner: &PgPool, scope: &MembershipScope, enabled: bool) {
    checked(sqlx::query("INSERT INTO collection_targets (workspace_id,channel_id,approved_scope,enabled,checked_at) VALUES ($1,$2,'messages',$3,clock_timestamp()) ON CONFLICT (workspace_id,channel_id) DO UPDATE SET enabled=EXCLUDED.enabled,checked_at=EXCLUDED.checked_at")
        .bind(scope.workspace_id).bind(scope.channel_id).bind(enabled).execute(owner).await);
}

async fn seed_membership(owner: &PgPool, scope: &MembershipScope, source: &str, seconds: i32) {
    checked(sqlx::query("INSERT INTO memberships (workspace_id,channel_id,slack_user_id,state,checked_at,fresh_until,generation,source) VALUES ($1,$2,$3,'active',clock_timestamp()-interval '2 hours',clock_timestamp()+$5::integer*interval '1 second',1,$4) ON CONFLICT (workspace_id,channel_id,slack_user_id) DO UPDATE SET fresh_until=EXCLUDED.fresh_until")
        .bind(scope.workspace_id).bind(scope.channel_id).bind(&scope.viewers[0].slack_user_id)
        .bind(source).bind(seconds).execute(owner).await);
}

// Capture authorization/configuration state, not content or token digests. Use
// assert!(before == after) so a mismatch never Debug-prints rows/identifiers.
async fn durable(owner: &PgPool) -> Value {
    checked(sqlx::query_scalar(
        "SELECT jsonb_build_object(
            'principals',(SELECT coalesce(jsonb_agg(to_jsonb(p) ORDER BY id),'[]') FROM principals p),
            'workspaces',(SELECT coalesce(jsonb_agg(to_jsonb(w) ORDER BY id),'[]') FROM workspaces w),
            'users',(SELECT coalesce(jsonb_agg(to_jsonb(u) ORDER BY workspace_id,slack_user_id),'[]') FROM slack_users u),
            'links',(SELECT coalesce(jsonb_agg(to_jsonb(l) ORDER BY id),'[]') FROM slack_identity_links l),
            'channels',(SELECT coalesce(jsonb_agg(to_jsonb(c) ORDER BY id),'[]') FROM channels c),
            'targets',(SELECT coalesce(jsonb_agg(to_jsonb(t) ORDER BY workspace_id,channel_id),'[]') FROM collection_targets t),
            'grants',(SELECT coalesce(jsonb_agg(to_jsonb(g) ORDER BY principal_id,channel_id),'[]') FROM channel_grants g),
            'memberships',(SELECT coalesce(jsonb_agg(to_jsonb(m) ORDER BY workspace_id,channel_id,slack_user_id),'[]') FROM memberships m),
            'sync',(SELECT coalesce(jsonb_agg(to_jsonb(s) ORDER BY workspace_id,channel_id),'[]') FROM membership_sync_state s),
            'policies',(SELECT coalesce(jsonb_agg(to_jsonb(p) ORDER BY slack_identity_link_id),'[]') FROM browser_login_policies p),
            'sessions',(SELECT coalesce(jsonb_agg(jsonb_build_array(id,principal_id,expires_at,revoked_at,slack_identity_link_id,browser_workspace_id,browser_generation,created_at) ORDER BY id),'[]') FROM sessions))",
    ).fetch_one(owner).await)
}

async fn identities(owner: &PgPool) -> Value {
    let state = durable(owner).await;
    json!([
        state["principals"],
        state["workspaces"],
        state["users"],
        state["links"],
        state["channels"]
    ])
}

async fn history(owner: &PgPool, scope: &MembershipScope) -> Value {
    checked(sqlx::query_scalar(
        "SELECT jsonb_build_array(last_completed_run_id,last_completed_revision,last_completed_scope_digest,
            last_completed_fence,last_completed_at,last_completed_observed_at,last_completed_fresh_until,
            last_completed_pages,last_completed_active,last_completed_inactive)
         FROM membership_sync_state WHERE workspace_id=$1 AND channel_id=$2",
    ).bind(scope.workspace_id).bind(scope.channel_id).fetch_one(owner).await)
}

async fn rejected_unchanged(
    owner: &PgPool,
    manager: &PgTrialProvisioning,
    spec: &TrialSpec,
    error: TrialError,
) {
    let before = durable(owner).await;
    assert!(
        manager.inspect(spec).await == Err(error),
        "inspection did not reject trial conflict"
    );
    assert!(
        durable(owner).await == before,
        "inspection mutated durable state"
    );
    assert!(
        manager.apply(spec).await == Err(error),
        "apply did not reject trial conflict"
    );
    assert!(
        durable(owner).await == before,
        "rejected apply changed durable state"
    );
}

async fn fixture_session(owner: &PgPool, scope: &MembershipScope) -> [u8; 32] {
    // Fixture-issued browser provenance; signed OIDC is a separate acceptance.
    // The generated secret is never returned, queried back or printed.
    let digest = checked(session_digest(&new_session_secret()));
    let result = checked(sqlx::query(
        "INSERT INTO sessions (id,principal_id,token_digest,expires_at,slack_identity_link_id,browser_workspace_id,browser_generation)
         SELECT $1,$2,$3,clock_timestamp()+interval '1 hour',$4,$5,generation
         FROM browser_login_policies WHERE slack_identity_link_id=$4 AND enabled",
    ).bind(Uuid::new_v4()).bind(scope.viewers[0].principal_id).bind(digest.as_slice())
        .bind(scope.viewers[0].identity_link_id).bind(scope.workspace_id).execute(owner).await);
    assert!(
        result.rows_affected() == 1,
        "fixture session policy missing"
    );
    digest
}

async fn visible(store: &PgStore, scope: &MembershipScope, allowed: bool) {
    let result = store
        .channels(
            &AuthContext {
                principal_id: scope.viewers[0].principal_id,
            },
            scope.workspace_id,
            PageRequest {
                limit: 10,
                cursor: None,
            },
        )
        .await;
    if allowed {
        let page = checked(result);
        assert!(
            page.items.len() == 1 && page.items[0].id == scope.channel_id,
            "trial viewer received a different channel set"
        );
    } else {
        assert!(
            matches!(result, Err(ArchiveError::NotFound)),
            "trial unexpectedly readable"
        );
    }
}

type Step = (
    MembershipRequest,
    Result<MembershipHttpResponse, MembershipSyncError>,
);
struct Transport(Mutex<VecDeque<Step>>);

#[async_trait]
impl MembershipHttpTransport for Transport {
    async fn execute(
        &self,
        request: MembershipRequest,
    ) -> Result<MembershipHttpResponse, MembershipSyncError> {
        let (expected, response) = checked(self.0.lock())
            .pop_front()
            .expect("unexpected synthetic request");
        assert!(request == expected, "synthetic membership request mismatch");
        response
    }
}

fn response(value: Value) -> Result<MembershipHttpResponse, MembershipSyncError> {
    MembershipHttpResponse::new(200, None, checked(serde_json::to_vec(&value)))
}

fn channel_step(scope: &MembershipScope) -> Step {
    (
        MembershipRequest::ConversationInfo {
            channel_id: scope.slack_channel_id.clone(),
        },
        response(json!({"ok":true,"channel":{
            "id":scope.slack_channel_id,"context_team_id":scope.slack_team_id,
            "is_channel":true,"is_group":false,"is_im":false,"is_mpim":false,
            "is_private":false,"is_shared":false,"is_org_shared":false,
            "is_ext_shared":false,"is_archived":false}})),
    )
}

fn source(scope: &MembershipScope, complete: bool) -> (SlackMembershipSource, Arc<Transport>) {
    let user = &scope.viewers[0].slack_user_id;
    let mut steps = VecDeque::from([
        (
            MembershipRequest::AuthTest,
            response(json!({"ok":true,"team_id":scope.slack_team_id})),
        ),
        channel_step(scope),
        (
            MembershipRequest::ConversationMembers {
                channel_id: scope.slack_channel_id.clone(),
                cursor: None,
            },
            response(
                json!({"ok":true,"members":[user,"UUNCONFIGURED"],"response_metadata":{"next_cursor":"second"}}),
            ),
        ),
        (
            MembershipRequest::ConversationMembers {
                channel_id: scope.slack_channel_id.clone(),
                cursor: Some("second".into()),
            },
            if complete {
                response(json!({"ok":true,"members":[],"response_metadata":{"next_cursor":""}}))
            } else {
                Err(MembershipSyncError::Incomplete)
            },
        ),
    ]);
    if complete {
        steps.push_back((
            MembershipRequest::UserInfo {
                user_id: user.clone(),
            },
            response(
                json!({"ok":true,"user":{"id":user,"team_id":scope.slack_team_id,
                "deleted":false,"is_bot":false,"is_app_user":false}}),
            ),
        ));
        steps.push_back(channel_step(scope));
    }
    let transport = Arc::new(Transport(Mutex::new(steps)));
    let source = checked(SlackMembershipSource::with_transport(
        scope,
        MembershipFetchLimits::default(),
        transport.clone(),
    ));
    (source, transport)
}

async fn due(owner: &PgPool, scope: &MembershipScope) {
    checked(sqlx::query("UPDATE membership_sync_state SET next_attempt_at=clock_timestamp() WHERE workspace_id=$1 AND channel_id=$2 AND run_id IS NULL")
        .bind(scope.workspace_id).bind(scope.channel_id).execute(owner).await);
}

async fn publish(owner: &PgPool, writer: &PgMembershipSync, scope: &MembershipScope) {
    due(owner, scope).await;
    let before = identities(owner).await;
    let (source, transport) = source(scope, true);
    let summary =
        checked(synchronize_membership(writer, &source, scope, Duration::from_secs(5)).await);
    assert!(summary.active == 1 && summary.inactive == 0 && summary.pages == 2);
    assert!(
        checked(transport.0.lock()).is_empty(),
        "full traversal not consumed"
    );
    assert!(
        identities(owner).await == before,
        "worker synthesized an identity"
    );
    let count: i64 = checked(
        sqlx::query_scalar(
            "SELECT count(*) FROM memberships WHERE workspace_id=$1 AND channel_id=$2",
        )
        .bind(scope.workspace_id)
        .bind(scope.channel_id)
        .fetch_one(owner)
        .await,
    );
    assert!(count == 1, "worker imported an unconfigured member");
}

async fn admission_conflicts(owner: &PgPool, manager: &PgTrialProvisioning) {
    let spec = seed(owner, "BINDING").await;
    let other = seed(owner, "OTHERBINDING").await;
    for field in 0..6 {
        let mut wrong = spec.clone();
        match field {
            0 => wrong.scope.workspace_id = other.scope.workspace_id,
            1 => wrong.scope.channel_id = other.scope.channel_id,
            2 => wrong.scope.slack_team_id = other.scope.slack_team_id.clone(),
            3 => wrong.scope.slack_channel_id = other.scope.slack_channel_id.clone(),
            4 => wrong.scope.viewers[0].principal_id = other.scope.viewers[0].principal_id,
            _ => wrong.scope.viewers[0].identity_link_id = other.scope.viewers[0].identity_link_id,
        }
        rejected_unchanged(owner, manager, &wrong, TrialError::Binding).await;
    }
    let mut absent = spec.clone();
    absent.scope.viewers[0].identity_link_id = Uuid::new_v4();
    rejected_unchanged(owner, manager, &absent, TrialError::Binding).await;
    absent = spec.clone();
    absent.scope.viewers[0].slack_user_id = "UNOTREGISTERED".into();
    rejected_unchanged(owner, manager, &absent, TrialError::Binding).await;

    let legacy = seed(owner, "LEGACY").await;
    for seconds in [600, -60] {
        seed_membership(owner, &legacy.scope, "synthetic-legacy", seconds).await;
        rejected_unchanged(
            owner,
            manager,
            &legacy,
            TrialError::LegacyMembershipConflict,
        )
        .await;
    }
    checked(
        sqlx::query(
            "UPDATE memberships SET state='inactive' WHERE workspace_id=$1 AND channel_id=$2",
        )
        .bind(legacy.scope.workspace_id)
        .bind(legacy.scope.channel_id)
        .execute(owner)
        .await,
    );
    rejected_unchanged(
        owner,
        manager,
        &legacy,
        TrialError::LegacyMembershipConflict,
    )
    .await;

    let outside = seed(owner, "OUTSIDE").await;
    let mut extra = outside.scope.clone();
    extra.channel_id = Uuid::new_v4();
    extra.slack_channel_id = "COUTSIDEEXTRA".into();
    insert_channel(owner, &extra).await;
    target(owner, &extra, true).await;
    seed_membership(owner, &extra, "synthetic-existing-access", 600).await;
    rejected_unchanged(owner, manager, &outside, TrialError::ScopeConflict).await;

    // A second enabled configured channel is also a conflict even before it has
    // any successful membership evidence. The target in the proposed trial stays absent.
    let multiscope = seed(owner, "MULTISCOPE").await;
    let mut extra = multiscope.scope.clone();
    extra.channel_id = Uuid::new_v4();
    extra.slack_channel_id = "CMULTISCOPEEXTRA".into();
    insert_channel(owner, &extra).await;
    target(owner, &extra, true).await;
    checked(
        PgMembershipSync::new(owner.clone())
            .configure(&extra, 600, 120)
            .await,
    );
    rejected_unchanged(owner, manager, &multiscope, TrialError::ScopeConflict).await;

    // A single-viewer request must not overwrite an existing multi-viewer configuration.
    let multiviewer = seed(owner, "MULTIVIEWER").await;
    target(owner, &multiviewer.scope, true).await;
    let mut wider = multiviewer.scope.clone();
    wider
        .viewers
        .push(viewer(owner, wider.workspace_id, "WSECOND").await);
    checked(
        PgMembershipSync::new(owner.clone())
            .configure(&wider, 600, 120)
            .await,
    );
    rejected_unchanged(owner, manager, &multiviewer, TrialError::ScopeConflict).await;

    // Enabling collection must not expose another viewer's preexisting evidence.
    let planned = seed(owner, "PLANNED").await;
    target(owner, &planned.scope, false).await;
    let mut other_viewer = planned.scope.clone();
    other_viewer.viewers = vec![viewer(owner, planned.scope.workspace_id, "WPLANNED").await];
    seed_membership(owner, &other_viewer, "synthetic-other-viewer", 600).await;
    rejected_unchanged(owner, manager, &planned, TrialError::ScopeConflict).await;
}

async fn late_policy_failure(
    owner: &PgPool,
    cfg: &Fixture,
    manager: &PgTrialProvisioning,
    spec: &TrialSpec,
    privilege: &str,
) {
    assert!(
        matches!(privilege, "INSERT" | "UPDATE"),
        "fixture privilege rejected"
    );
    let before = durable(owner).await;
    let mut blocker = checked(owner.begin().await);
    // SHARE admits preflight SELECTs, but blocks RowExclusiveLock for the final
    // policy INSERT. Explicit table locking avoids policy DML's advisory trigger,
    // which would instead stop apply before any mutations had been attempted.
    checked(
        sqlx::query("LOCK TABLE public.browser_login_policies IN SHARE MODE")
            .execute(&mut *blocker)
            .await,
    );
    let blocker_pid: i32 = checked(
        sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(&mut *blocker)
            .await,
    );
    let change_acl = async {
        let observed = tokio::time::timeout(Duration::from_millis(1500), async {
            loop {
                let waiting: bool = checked(sqlx::query_scalar(
                    "SELECT EXISTS (
                         SELECT 1 FROM pg_catalog.pg_locks l
                         JOIN pg_catalog.pg_stat_activity a ON a.pid=l.pid
                         WHERE a.datname=current_database() AND a.usename=$1
                             AND l.locktype='relation' AND l.relation='public.browser_login_policies'::regclass
                             AND l.mode='RowExclusiveLock' AND NOT l.granted
                             AND $2=ANY(pg_catalog.pg_blocking_pids(a.pid)))",
                ).bind(&cfg.admin_user).bind(blocker_pid).fetch_one(owner).await);
                if waiting {
                    break;
                }
                tokio::task::yield_now().await;
            }
        }).await.is_ok();
        if observed {
            // Separate connection commits the ACL change while apply is blocked.
            sql(
                owner,
                &format!(
                    "REVOKE {privilege} ON browser_login_policies FROM \"{}\"",
                    cfg.admin_user
                ),
            )
            .await;
        }
        checked(blocker.rollback().await);
        observed
    };
    let (result, observed) = tokio::join!(manager.apply(spec), change_acl);
    // Restore fixture ACL even when the expected product failure was not observed.
    sql(
        owner,
        &format!(
            "GRANT {privilege} ON browser_login_policies TO \"{}\"",
            cfg.admin_user
        ),
    )
    .await;
    assert!(observed, "late policy-write lock boundary was not observed");
    assert!(
        result == Err(TrialError::Unavailable),
        "late revoked privilege did not fail policy write"
    );
    assert!(
        durable(owner).await == before,
        "failed policy write partially committed collection, scope, evidence or session changes"
    );
}

async fn lifecycle(
    owner: &PgPool,
    cfg: &Fixture,
    manager: &PgTrialProvisioning,
    writer: &PgMembershipSync,
    web: &PgBrowserSessions,
    store: &PgStore,
) {
    let spec = seed(owner, "LIFECYCLE").await;
    let mut required = spec.clone();
    required.collection_action = CollectionAction::RequireEnabled;
    rejected_unchanged(owner, manager, &required, TrialError::Binding).await;
    target(owner, &spec.scope, false).await;
    rejected_unchanged(owner, manager, &required, TrialError::Binding).await;
    // An incompatible existing approval must not be overwritten by enable_messages.
    checked(sqlx::query("UPDATE collection_targets SET approved_scope='synthetic-other-scope' WHERE workspace_id=$1 AND channel_id=$2")
        .bind(spec.scope.workspace_id).bind(spec.scope.channel_id).execute(owner).await);
    rejected_unchanged(owner, manager, &spec, TrialError::Binding).await;
    checked(sqlx::query("UPDATE collection_targets SET approved_scope='messages' WHERE workspace_id=$1 AND channel_id=$2")
        .bind(spec.scope.workspace_id).bind(spec.scope.channel_id).execute(owner).await);
    let before = durable(owner).await;
    let report = checked(manager.inspect(&spec).await);
    assert!(
        !report.collection_enabled
            && !report.login_enabled
            && !report.sync_configured
            && !report.sync_enabled
    );
    assert!(
        durable(owner).await == before,
        "successful inspect wrote durable state"
    );

    let identity_before = identities(owner).await;
    let report = checked(manager.apply(&spec).await);
    assert!(
        report.collection_enabled
            && report.login_enabled
            && report.sync_configured
            && report.sync_enabled
    );
    assert!(
        identities(owner).await == identity_before,
        "apply synthesized or changed identity/target binding"
    );
    let members: i64 = checked(
        sqlx::query_scalar(
            "SELECT count(*) FROM memberships WHERE workspace_id=$1 AND channel_id=$2",
        )
        .bind(spec.scope.workspace_id)
        .bind(spec.scope.channel_id)
        .fetch_one(owner)
        .await,
    );
    assert!(
        members == 0,
        "provisioning manufactured membership evidence"
    );
    let session = fixture_session(owner, &spec.scope).await;
    checked(web.authenticate(&session).await);
    visible(store, &spec.scope, false).await;

    let (partial, transport) = source(&spec.scope, false);
    assert!(
        synchronize_membership(writer, &partial, &spec.scope, Duration::from_secs(5)).await
            == Err(MembershipSyncError::Incomplete)
    );
    assert!(checked(transport.0.lock()).is_empty());
    visible(store, &spec.scope, false).await;
    let members: i64 = checked(
        sqlx::query_scalar(
            "SELECT count(*) FROM memberships WHERE workspace_id=$1 AND channel_id=$2",
        )
        .bind(spec.scope.workspace_id)
        .bind(spec.scope.channel_id)
        .fetch_one(owner)
        .await,
    );
    assert!(members == 0, "partial acquisition published a membership");
    publish(owner, writer, &spec.scope).await;
    visible(store, &spec.scope, true).await;

    // require_enabled succeeds on an already approved target without rewriting it.
    let targets_before = durable(owner).await["targets"].clone();
    let history_before = history(owner, &spec.scope).await;
    checked(manager.apply(&required).await);
    assert!(durable(owner).await["targets"] == targets_before);
    assert!(
        history(owner, &spec.scope).await == history_before,
        "reapply erased completed history"
    );
    assert!(
        web.authenticate(&session).await == Err(AuthError::Rejected),
        "reapply retained old session"
    );
    visible(store, &spec.scope, false).await;
    publish(owner, writer, &spec.scope).await;
    visible(store, &spec.scope, true).await;
    let current_session = fixture_session(owner, &spec.scope).await;
    checked(web.authenticate(&current_session).await);

    // A preexisting missing privilege is rejected before work, with no changes.
    for privilege in ["INSERT", "UPDATE"] {
        sql(
            owner,
            &format!(
                "REVOKE {privilege} ON browser_login_policies FROM \"{}\"",
                cfg.admin_user
            ),
        )
        .await;
        rejected_unchanged(owner, manager, &spec, TrialError::Administration).await;
        sql(
            owner,
            &format!(
                "GRANT {privilege} ON browser_login_policies TO \"{}\"",
                cfg.admin_user
            ),
        )
        .await;
    }
    // Disabled collection plus still-fresh evidence makes partial apply visible
    // in all three domains if transaction composition is ever broken.
    target(owner, &spec.scope, false).await;
    for privilege in ["INSERT", "UPDATE"] {
        late_policy_failure(owner, cfg, manager, &spec, privilege).await;
        checked(web.authenticate(&current_session).await);
    }
    checked(manager.apply(&spec).await);
    assert!(web.authenticate(&current_session).await == Err(AuthError::Rejected));
    publish(owner, writer, &spec.scope).await;
    let session = fixture_session(owner, &spec.scope).await;
    checked(web.authenticate(&session).await);

    // Acquire a complete proof, then revoke before publication. Neither the
    // session nor the in-flight claim may survive the administrator transaction.
    due(owner, &spec.scope).await;
    let claim = checked(writer.begin(&spec.scope).await);
    let (source, transport) = source(&spec.scope, true);
    let proof = checked(source.acquire(&claim).await);
    assert!(checked(transport.0.lock()).is_empty());
    let history_before = history(owner, &spec.scope).await;
    let targets_before = durable(owner).await["targets"].clone();
    let identity_before = identities(owner).await;
    let fence_before: i64 = checked(
        sqlx::query_scalar(
            "SELECT fence FROM membership_sync_state WHERE workspace_id=$1 AND channel_id=$2",
        )
        .bind(spec.scope.workspace_id)
        .bind(spec.scope.channel_id)
        .fetch_one(owner)
        .await,
    );
    let generation_before: i64 = checked(sqlx::query_scalar("SELECT generation FROM memberships WHERE workspace_id=$1 AND channel_id=$2 AND slack_user_id=$3")
        .bind(spec.scope.workspace_id).bind(spec.scope.channel_id)
        .bind(&spec.scope.viewers[0].slack_user_id).fetch_one(owner).await);
    let revoked = checked(manager.revoke(&spec).await);
    assert!(
        revoked.collection_enabled
            && !revoked.login_enabled
            && revoked.sync_configured
            && !revoked.sync_enabled
    );
    assert!(
        history(owner, &spec.scope).await == history_before,
        "revoke erased completed history"
    );
    assert!(
        durable(owner).await["targets"] == targets_before,
        "revoke changed collection policy"
    );
    assert!(
        identities(owner).await == identity_before,
        "revoke changed identity state"
    );
    assert!(web.authenticate(&session).await == Err(AuthError::Rejected));
    assert!(writer.commit(&claim, &proof).await == Err(MembershipSyncError::StaleAttempt));
    let retired: bool = checked(sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM membership_sync_state WHERE workspace_id=$1 AND channel_id=$2
             AND NOT enabled AND fence>$3 AND run_id IS NULL AND observed_at IS NULL
             AND fresh_until IS NULL AND lease_expires_at IS NULL)
         AND EXISTS (SELECT 1 FROM memberships WHERE workspace_id=$1 AND channel_id=$2
             AND slack_user_id=$4 AND source=$5 AND state='inactive'
             AND fresh_until<=clock_timestamp() AND generation>$6)",
    ).bind(spec.scope.workspace_id).bind(spec.scope.channel_id).bind(fence_before)
        .bind(&spec.scope.viewers[0].slack_user_id).bind(MEMBERSHIP_SOURCE)
        .bind(generation_before).fetch_one(owner).await);
    assert!(retired, "revoke did not fence and retire evidence");
    visible(store, &spec.scope, false).await;
    checked(manager.revoke(&spec).await);
    checked(manager.apply(&spec).await);
    assert!(
        web.authenticate(&session).await == Err(AuthError::Rejected),
        "re-enable resurrected a session"
    );
    visible(store, &spec.scope, false).await;

    // Disabled-account revoke must work and must not re-enable the account.
    publish(owner, writer, &spec.scope).await;
    let disabled_session = fixture_session(owner, &spec.scope).await;
    checked(web.authenticate(&disabled_session).await);
    checked(
        sqlx::query("UPDATE principals SET status='disabled' WHERE id=$1")
            .bind(spec.scope.viewers[0].principal_id)
            .execute(owner)
            .await,
    );
    let identity_before = identities(owner).await;
    let history_before = history(owner, &spec.scope).await;
    let revoked = checked(manager.revoke(&spec).await);
    assert!(!revoked.login_enabled && !revoked.sync_enabled && revoked.collection_enabled);
    assert!(
        identities(owner).await == identity_before,
        "disabled account was altered by revoke"
    );
    assert!(history(owner, &spec.scope).await == history_before);
    checked(
        sqlx::query("UPDATE principals SET status='enabled' WHERE id=$1")
            .bind(spec.scope.viewers[0].principal_id)
            .execute(owner)
            .await,
    );
    assert!(web.authenticate(&disabled_session).await == Err(AuthError::Rejected));
    visible(store, &spec.scope, false).await;
}

async fn replacement_revoke(owner: &PgPool, manager: &PgTrialProvisioning) {
    let old = seed(owner, "REPLACEMENT").await;
    checked(manager.apply(&old).await);
    let mut replacement = old.scope.clone();
    replacement.viewers = vec![viewer(owner, old.scope.workspace_id, "WREPLACEMENT").await];
    checked(
        PgMembershipSync::new(owner.clone())
            .configure(&replacement, 600, 120)
            .await,
    );
    let before = durable(owner).await;
    assert!(manager.revoke(&old).await == Err(TrialError::ScopeConflict));
    assert!(
        durable(owner).await == before,
        "stale revoke modified replacement configuration/policy"
    );
    rejected_unchanged(owner, manager, &old, TrialError::ScopeConflict).await;

    let binding = seed(owner, "REBIND").await;
    checked(manager.apply(&binding).await);
    let replacement_principal = viewer(owner, binding.scope.workspace_id, "WREBIND").await;
    checked(
        sqlx::query("UPDATE slack_identity_links SET principal_id=$2 WHERE id=$1")
            .bind(binding.scope.viewers[0].identity_link_id)
            .bind(replacement_principal.principal_id)
            .execute(owner)
            .await,
    );
    let before = durable(owner).await;
    assert!(manager.revoke(&binding).await == Err(TrialError::Binding));
    assert!(
        durable(owner).await == before,
        "revoke accepted a replaced identity binding"
    );
}

async fn stale_channel_revoke(
    owner: &PgPool,
    manager: &PgTrialProvisioning,
    writer: &PgMembershipSync,
    web: &PgBrowserSessions,
    store: &PgStore,
) {
    let old = seed(owner, "STALECHANNEL").await;
    checked(manager.apply(&old).await);
    checked(manager.revoke(&old).await);
    let mut replacement = old.clone();
    replacement.scope.channel_id = Uuid::new_v4();
    replacement.scope.slack_channel_id = "CNEWTRIAL".into();
    insert_channel(owner, &replacement.scope).await;
    checked(manager.apply(&replacement).await);
    publish(owner, writer, &replacement.scope).await;
    let session = fixture_session(owner, &replacement.scope).await;
    let before = durable(owner).await;
    assert!(manager.revoke(&old).await == Err(TrialError::ScopeConflict));
    assert!(
        durable(owner).await == before,
        "stale channel revoke changed a replacement trial"
    );
    checked(web.authenticate(&session).await);
    visible(store, &replacement.scope, true).await;
}

async fn filtered_administrator_is_rejected(
    owner: &PgPool,
    cfg: &Fixture,
    admin_pool: &PgPool,
    manager: &PgTrialProvisioning,
    writer: &PgMembershipSync,
    web: &PgBrowserSessions,
    store: &PgStore,
) {
    let spec = seed(owner, "FILTEREDADMIN").await;
    checked(manager.apply(&spec).await);
    publish(owner, writer, &spec.scope).await;
    let session = fixture_session(owner, &spec.scope).await;
    sql(owner, "ALTER TABLE memberships ENABLE ROW LEVEL SECURITY").await;
    sql(owner, &format!("CREATE POLICY synthetic_admin_hidden ON memberships TO \"{}\" USING (false) WITH CHECK (false)", cfg.admin_user)).await;
    sql(owner, &format!("CREATE POLICY synthetic_runtime_visible ON memberships TO \"{}\",\"{}\" USING (true) WITH CHECK (true)", cfg.web_user, cfg.writer_user)).await;
    let count: i64 = checked(
        sqlx::query_scalar("SELECT count(*) FROM memberships")
            .fetch_one(admin_pool)
            .await,
    );
    assert!(
        count == 0,
        "RLS fixture did not hide memberships from manager"
    );
    visible(store, &spec.scope, true).await;
    let before = durable(owner).await;
    assert!(manager.inspect(&spec).await == Err(TrialError::Unavailable));
    assert!(manager.apply(&spec).await == Err(TrialError::Unavailable));
    assert!(manager.revoke(&spec).await == Err(TrialError::Unavailable));
    assert!(
        durable(owner).await == before,
        "filtered manager partially changed authorization"
    );
    checked(web.authenticate(&session).await);
    visible(store, &spec.scope, true).await;
    sql(owner, "ALTER TABLE memberships DISABLE ROW LEVEL SECURITY").await;
    checked(manager.revoke(&spec).await);
    assert!(web.authenticate(&session).await == Err(AuthError::Rejected));
}

async fn legacy_seed(owner: &PgPool, label: &str) -> TrialSpec {
    let mut spec = seed(owner, label).await;
    spec.collection_action = CollectionAction::RequireEnabled;
    target(owner, &spec.scope, true).await;
    seed_membership(owner, &spec.scope, LEGACY_MEMBERSHIP_SOURCE, 600).await;
    checked(
        sqlx::query("INSERT INTO channel_grants (principal_id,channel_id) VALUES ($1,$2)")
            .bind(spec.scope.viewers[0].principal_id)
            .bind(spec.scope.channel_id)
            .execute(owner)
            .await,
    );
    spec
}

async fn legacy_expectation(owner: &PgPool, spec: &TrialSpec) -> LegacyExpectation {
    let row = checked(
        sqlx::query(
            "SELECT source,generation,state,checked_at,fresh_until FROM memberships
         WHERE workspace_id=$1 AND channel_id=$2 AND slack_user_id=$3",
        )
        .bind(spec.scope.workspace_id)
        .bind(spec.scope.channel_id)
        .bind(&spec.scope.viewers[0].slack_user_id)
        .fetch_one(owner)
        .await,
    );
    LegacyExpectation {
        version: 1,
        database_identity_id: checked(
            sqlx::query_scalar(
                "SELECT identity_id FROM ingestion_ledger_database_identity WHERE singleton",
            )
            .fetch_one(owner)
            .await,
        ),
        scope: spec.scope.clone(),
        source: checked(row.try_get("source")),
        generation: checked(row.try_get("generation")),
        state: checked(row.try_get("state")),
        checked_at: checked(row.try_get("checked_at")),
        fresh_until: checked(row.try_get("fresh_until")),
    }
}

async fn adoption_rejected(
    owner: &PgPool,
    adopter: &PgTrialProvisioning,
    spec: &TrialSpec,
    expected: &LegacyExpectation,
    error: TrialError,
) {
    let before = durable(owner).await;
    assert!(
        adopter.adopt_legacy(spec, expected).await == Err(error),
        "legacy admission did not fail closed"
    );
    assert!(
        durable(owner).await == before,
        "rejected adoption changed durable state"
    );
}

// Preserve ALL unrelated metadata, plus every identity, collection target and
// grant. No messages or session digests are read for this comparison.
fn outside_adoption(mut snapshot: Value, spec: &TrialSpec) -> Value {
    let workspace = json!(spec.scope.workspace_id);
    let channel = json!(spec.scope.channel_id);
    let user = json!(spec.scope.viewers[0].slack_user_id);
    let link = json!(spec.scope.viewers[0].identity_link_id);
    snapshot["memberships"]
        .as_array_mut()
        .unwrap()
        .retain(|row| {
            row["workspace_id"] != workspace
                || row["channel_id"] != channel
                || row["slack_user_id"] != user
        });
    snapshot["sync"]
        .as_array_mut()
        .unwrap()
        .retain(|row| row["workspace_id"] != workspace || row["channel_id"] != channel);
    snapshot["policies"]
        .as_array_mut()
        .unwrap()
        .retain(|row| row["slack_identity_link_id"] != link);
    snapshot["sessions"]
        .as_array_mut()
        .unwrap()
        .retain(|row| row[4] != link);
    snapshot
}

async fn adoption_generation_race(owner: &PgPool, adopter: &PgTrialProvisioning) {
    let spec = legacy_seed(owner, "ADOPTRACE").await;
    let expected = legacy_expectation(owner, &spec).await;
    let mut before = durable(owner).await;
    let mut blocker = checked(owner.begin().await);
    // A legacy writer's ordinary UPDATE holds RowExclusiveLock, without the
    // advisory lock. Adoption must wait, then observe its committed generation.
    checked(sqlx::query("UPDATE memberships SET generation=generation+1 WHERE workspace_id=$1 AND channel_id=$2")
        .bind(spec.scope.workspace_id).bind(spec.scope.channel_id).execute(&mut *blocker).await);
    let pid: i32 = checked(
        sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(&mut *blocker)
            .await,
    );
    let finish_writer = async {
        let observed = tokio::time::timeout(Duration::from_millis(1500), async {
            loop {
                let waiting: bool = checked(
                    sqlx::query_scalar(
                        "SELECT EXISTS (SELECT 1 FROM pg_catalog.pg_locks l
                     WHERE l.locktype='relation' AND l.relation='public.memberships'::regclass
                         AND l.mode='ShareRowExclusiveLock' AND NOT l.granted
                         AND $1=ANY(pg_catalog.pg_blocking_pids(l.pid)))",
                    )
                    .bind(pid)
                    .fetch_one(owner)
                    .await,
                );
                if waiting {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .is_ok();
        checked(blocker.commit().await);
        observed
    };
    let (result, observed) = tokio::join!(adopter.adopt_legacy(&spec, &expected), finish_writer);
    assert!(observed, "legacy concurrent writer boundary not observed");
    assert!(
        result == Err(TrialError::LegacyExpectation),
        "stale generation was adopted"
    );
    for row in before["memberships"].as_array_mut().unwrap() {
        if row["workspace_id"] == json!(spec.scope.workspace_id)
            && row["channel_id"] == json!(spec.scope.channel_id)
        {
            row["generation"] = json!(expected.generation + 1);
        }
    }
    assert!(
        durable(owner).await == before,
        "adoption changed more than the racing writer"
    );
}

async fn legacy_adoption(
    owner: &PgPool,
    cfg: &Fixture,
    admin_pool: &PgPool,
    writer_pool: &PgPool,
    web_pool: &PgPool,
    store: &PgStore,
) {
    let adopter = PgTrialProvisioning::new(owner.clone());
    let manager = PgTrialProvisioning::new(admin_pool.clone());
    let writer = PgMembershipSync::new(writer_pool.clone());
    let web = PgBrowserSessions::new(web_pool.clone());
    let spec = legacy_seed(owner, "ADOPT").await;
    let expected = legacy_expectation(owner, &spec).await;
    // Ordinary apply retains its legacy collision boundary for owner and manager.
    rejected_unchanged(owner, &manager, &spec, TrialError::LegacyMembershipConflict).await;
    rejected_unchanged(owner, &adopter, &spec, TrialError::LegacyMembershipConflict).await;
    for pool in [admin_pool, writer_pool, web_pool] {
        adoption_rejected(
            owner,
            &PgTrialProvisioning::new(pool.clone()),
            &spec,
            &expected,
            TrialError::Administration,
        )
        .await;
    }
    // Extra ACLs do not turn a nonowner manager into a legacy adopter.
    sql(
        owner,
        &format!(
            "GRANT UPDATE (source) ON memberships TO \"{}\"",
            cfg.admin_user
        ),
    )
    .await;
    sql(
        owner,
        &format!(
            "GRANT SELECT ON ingestion_ledger_database_identity TO \"{}\"",
            cfg.admin_user
        ),
    )
    .await;
    adoption_rejected(
        owner,
        &manager,
        &spec,
        &expected,
        TrialError::Administration,
    )
    .await;
    sql(
        owner,
        &format!(
            "REVOKE UPDATE (source) ON memberships FROM \"{}\"",
            cfg.admin_user
        ),
    )
    .await;
    sql(
        owner,
        &format!(
            "REVOKE SELECT ON ingestion_ledger_database_identity FROM \"{}\"",
            cfg.admin_user
        ),
    )
    .await;
    manager_is_restricted(admin_pool).await;

    for field in 0..6 {
        let mut wrong = expected.clone();
        match field {
            0 => wrong.database_identity_id = Uuid::new_v4(),
            1 => wrong.generation += 1,
            2 => wrong.state = "inactive".into(),
            3 => wrong.checked_at += chrono::Duration::microseconds(1),
            4 => wrong.fresh_until += chrono::Duration::microseconds(1),
            _ => wrong.source = "synthetic-other-legacy".into(),
        }
        adoption_rejected(
            owner,
            &adopter,
            &spec,
            &wrong,
            if field == 5 {
                TrialError::Configuration
            } else {
                TrialError::LegacyExpectation
            },
        )
        .await;
    }
    for field in 0..7 {
        let mut wrong = spec.clone();
        match field {
            0 => wrong.scope.workspace_id = Uuid::new_v4(),
            1 => wrong.scope.channel_id = Uuid::new_v4(),
            2 => wrong.scope.slack_team_id = "TWRONGADOPTION".into(),
            3 => wrong.scope.slack_channel_id = "CWRONGADOPTION".into(),
            4 => wrong.scope.viewers[0].principal_id = Uuid::new_v4(),
            5 => wrong.scope.viewers[0].identity_link_id = Uuid::new_v4(),
            _ => wrong.scope.viewers[0].slack_user_id = "UWRONGADOPTION".into(),
        }
        let mut wrong_expected = expected.clone();
        wrong_expected.scope = wrong.scope.clone();
        adoption_rejected(
            owner,
            &adopter,
            &wrong,
            &wrong_expected,
            TrialError::Binding,
        )
        .await;
    }
    for replacement_source in ["synthetic-other-legacy", MEMBERSHIP_SOURCE] {
        checked(
            sqlx::query("UPDATE memberships SET source=$3 WHERE workspace_id=$1 AND channel_id=$2")
                .bind(spec.scope.workspace_id)
                .bind(spec.scope.channel_id)
                .bind(replacement_source)
                .execute(owner)
                .await,
        );
        adoption_rejected(
            owner,
            &adopter,
            &spec,
            &expected,
            TrialError::LegacyExpectation,
        )
        .await;
    }
    checked(
        sqlx::query("UPDATE memberships SET source=$3 WHERE workspace_id=$1 AND channel_id=$2")
            .bind(spec.scope.workspace_id)
            .bind(spec.scope.channel_id)
            .bind(LEGACY_MEMBERSHIP_SOURCE)
            .execute(owner)
            .await,
    );
    target(owner, &spec.scope, false).await;
    adoption_rejected(owner, &adopter, &spec, &expected, TrialError::Binding).await;
    target(owner, &spec.scope, true).await;

    // A fresh channel outside the proposed scope rejects AFTER transfer/configure
    // have been attempted; the entire transaction must disappear.
    let mut outside = spec.scope.clone();
    outside.channel_id = Uuid::new_v4();
    outside.slack_channel_id = "CADOPTOUTSIDE".into();
    insert_channel(owner, &outside).await;
    target(owner, &outside, true).await;
    seed_membership(owner, &outside, "synthetic-unrelated", 600).await;
    adoption_rejected(owner, &adopter, &spec, &expected, TrialError::ScopeConflict).await;
    seed_membership(owner, &outside, "synthetic-unrelated", -60).await;

    checked(
        PgBrowserSessions::new(owner.clone())
            .set_login_enabled(spec.scope.viewers[0].identity_link_id, true)
            .await,
    );
    let old_session = fixture_session(owner, &spec.scope).await;
    checked(web.authenticate(&old_session).await);
    visible(store, &spec.scope, true).await;
    let before = outside_adoption(durable(owner).await, &spec);
    let report = checked(adopter.adopt_legacy(&spec, &expected).await);
    assert!(
        report.collection_enabled
            && report.login_enabled
            && report.sync_configured
            && report.sync_enabled
    );
    assert!(
        outside_adoption(durable(owner).await, &spec) == before,
        "adoption changed unrelated state, identities, grants or collection targets"
    );
    let retired: bool = checked(
        sqlx::query_scalar(
            "SELECT count(*)=1 AND bool_and(source=$4 AND state='inactive'
             AND fresh_until<=clock_timestamp() AND generation=$5)
         FROM memberships WHERE workspace_id=$1 AND channel_id=$2 AND slack_user_id=$3",
        )
        .bind(spec.scope.workspace_id)
        .bind(spec.scope.channel_id)
        .bind(&spec.scope.viewers[0].slack_user_id)
        .bind(MEMBERSHIP_SOURCE)
        .bind(expected.generation + 1)
        .fetch_one(owner)
        .await,
    );
    assert!(
        retired,
        "legacy adoption did not retire exactly the observed evidence"
    );
    assert!(web.authenticate(&old_session).await == Err(AuthError::Rejected));
    visible(store, &spec.scope, false).await;
    adoption_rejected(owner, &adopter, &spec, &expected, TrialError::ScopeConflict).await;
    publish(owner, &writer, &spec.scope).await;
    visible(store, &spec.scope, true).await;
    let session = fixture_session(owner, &spec.scope).await;
    checked(web.authenticate(&session).await);
    let history_before = history(owner, &spec.scope).await;
    checked(manager.revoke(&spec).await);
    assert!(web.authenticate(&session).await == Err(AuthError::Rejected));
    assert!(history(owner, &spec.scope).await == history_before);
    assert!(outside_adoption(durable(owner).await, &spec) == before);

    // Inactive/expired evidence is retained and explicitly transferred, not deleted.
    let expired = legacy_seed(owner, "ADOPTEXPIRED").await;
    checked(sqlx::query("UPDATE memberships SET state='inactive',fresh_until=clock_timestamp()-interval '1 hour' WHERE workspace_id=$1 AND channel_id=$2")
        .bind(expired.scope.workspace_id).bind(expired.scope.channel_id).execute(owner).await);
    let expired_expected = legacy_expectation(owner, &expired).await;
    rejected_unchanged(
        owner,
        &manager,
        &expired,
        TrialError::LegacyMembershipConflict,
    )
    .await;
    // An orphan browser-provenance row with no policy must not come alive when
    // adoption creates the policy. There is deliberately no bearer/token read.
    let orphan_session = checked(session_digest(&new_session_secret()));
    checked(
        sqlx::query(
            "INSERT INTO sessions (id,principal_id,token_digest,expires_at,
             slack_identity_link_id,browser_workspace_id,browser_generation)
         VALUES ($1,$2,$3,clock_timestamp()+interval '1 hour',$4,$5,0)",
        )
        .bind(Uuid::new_v4())
        .bind(expired.scope.viewers[0].principal_id)
        .bind(orphan_session.as_slice())
        .bind(expired.scope.viewers[0].identity_link_id)
        .bind(expired.scope.workspace_id)
        .execute(owner)
        .await,
    );
    assert!(web.authenticate(&orphan_session).await == Err(AuthError::Rejected));
    checked(adopter.adopt_legacy(&expired, &expired_expected).await);
    assert!(web.authenticate(&orphan_session).await == Err(AuthError::Rejected));
    visible(store, &expired.scope, false).await;

    // No matching or replacement configuration, even disabled, may be overwritten.
    let configured = seed(owner, "ADOPTCONFIGURED").await;
    checked(manager.apply(&configured).await);
    checked(manager.revoke(&configured).await);
    let mut configured = configured;
    configured.collection_action = CollectionAction::RequireEnabled;
    seed_membership(owner, &configured.scope, LEGACY_MEMBERSHIP_SOURCE, 600).await;
    let configured_expected = legacy_expectation(owner, &configured).await;
    adoption_rejected(
        owner,
        &adopter,
        &configured,
        &configured_expected,
        TrialError::ScopeConflict,
    )
    .await;

    let extra = legacy_seed(owner, "ADOPTEXTRA").await;
    let mut extra_scope = extra.scope.clone();
    extra_scope.viewers = vec![viewer(owner, extra.scope.workspace_id, "WEXTRA").await];
    seed_membership(owner, &extra_scope, MEMBERSHIP_SOURCE, -60).await;
    let extra_expected = legacy_expectation(owner, &extra).await;
    adoption_rejected(
        owner,
        &adopter,
        &extra,
        &extra_expected,
        TrialError::ScopeConflict,
    )
    .await;

    // Owner cannot be tested by revoking its implicit table rights. Overflow in
    // the LAST policy write triggers a real DB failure after transfer/configure;
    // neither that write's session revocation nor preceding mutations may commit.
    let failure = legacy_seed(owner, "ADOPTLATEFAIL").await;
    checked(sqlx::query("INSERT INTO browser_login_policies (slack_identity_link_id,enabled,generation) VALUES ($1,true,$2)")
        .bind(failure.scope.viewers[0].identity_link_id).bind(i64::MAX - 1).execute(owner).await);
    let failure_expected = legacy_expectation(owner, &failure).await;
    let session = fixture_session(owner, &failure.scope).await;
    checked(web.authenticate(&session).await);
    adoption_rejected(
        owner,
        &adopter,
        &failure,
        &failure_expected,
        TrialError::Unavailable,
    )
    .await;
    checked(web.authenticate(&session).await);
    adoption_generation_race(owner, &adopter).await;
}

#[tokio::test]
#[ignore = "requires a fresh parent-provisioned PG17/TDE trial fixture; --test-threads=1"]
async fn trial_provisioning_atomicity_revocation_and_runtime_privileges() {
    checked(tokio::time::timeout(Duration::from_secs(180), acceptance()).await);
}

async fn acceptance() {
    // Admission must precede fixture reads, DB options, connections and migration.
    let admission = synthetic_postgres::admit();
    let cfg = fixture(&admission);
    let owner = connect(&admission, &cfg, &cfg.owner_user).await;
    let admin_pool = connect(&admission, &cfg, &cfg.admin_user).await;
    let writer_pool = connect(&admission, &cfg, &cfg.writer_user).await;
    let web_pool = connect(&admission, &cfg, &cfg.web_user).await;
    admission.before_migrations(&owner, &cfg.data_dir).await;
    checked(PgStore::migrate(&owner).await);
    admission.after_migrations(&owner, &cfg.owner_user).await;
    runtime_grants(&owner, &cfg).await;
    let writer = PgMembershipSync::new(writer_pool.clone());
    let web = PgBrowserSessions::new(web_pool.clone());
    maintain_boundaries(&owner, &cfg, &web, &writer, &web_pool, &writer_pool).await;
    manager_grants(&owner, &cfg).await;
    manager_is_restricted(&admin_pool).await;
    admitted(&web, &writer).await;
    assert!(
        PgBrowserSessions::new(admin_pool.clone())
            .check_role()
            .await
            == Err(AuthError::Configuration)
    );
    assert!(
        PgMembershipSync::new(admin_pool.clone()).check_role().await
            == Err(MembershipSyncError::Configuration)
    );
    let manager = PgTrialProvisioning::new(admin_pool.clone());
    let spec = seed(&owner, "ROLEBOUNDARY").await;
    rejected_unchanged(
        &owner,
        &PgTrialProvisioning::new(web_pool.clone()),
        &spec,
        TrialError::Administration,
    )
    .await;
    rejected_unchanged(
        &owner,
        &PgTrialProvisioning::new(writer_pool.clone()),
        &spec,
        TrialError::Administration,
    )
    .await;

    admission_conflicts(&owner, &manager).await;
    let store = checked(PgStore::new(web_pool.clone(), vec![23; 32]));
    legacy_adoption(&owner, &cfg, &admin_pool, &writer_pool, &web_pool, &store).await;
    lifecycle(&owner, &cfg, &manager, &writer, &web, &store).await;
    replacement_revoke(&owner, &manager).await;
    stale_channel_revoke(&owner, &manager, &writer, &web, &store).await;
    filtered_administrator_is_rejected(&owner, &cfg, &admin_pool, &manager, &writer, &web, &store)
        .await;
    admitted(&web, &writer).await;
    // Recheck encrypted relation coverage after fixture writes, without exposing rows.
    admission.after_migrations(&owner, &cfg.owner_user).await;
    for pool in [&admin_pool, &writer_pool, &web_pool, &owner] {
        checked(tokio::time::timeout(Duration::from_secs(2), pool.close()).await);
    }
}
