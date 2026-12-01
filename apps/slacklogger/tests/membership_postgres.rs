//! Opt-in, fresh Mac or isolated Linux/TDE acceptance with synthetic Slack responses.
//! Cookie sessions are deliberately fixture-issued in SQL; signed OIDC issuance
//! is covered separately by browser_postgres. No external network is used here.
#![cfg(unix)]

#[path = "support/synthetic_postgres.rs"]
mod synthetic_postgres;

use archive_adapters::{PgBrowserSessions, PgStore, membership_sync::PgMembershipSync};
use archive_auth::{
    session::{new_session_secret, session_digest},
    web::SESSION_COOKIE,
};
use archive_core::membership::{
    MembershipScope, MembershipSource, MembershipSyncError, MembershipSyncStore, MembershipViewer,
    synchronize_membership,
};
use archive_sources::membership::{
    MembershipFetchLimits, MembershipHttpResponse, MembershipHttpTransport, MembershipRequest,
    SlackMembershipSource,
};
use async_trait::async_trait;
use axum::{
    Router,
    body::{Body, to_bytes},
    http::{Request, header},
};
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::{
    ConnectOptions, PgPool,
    postgres::{PgConnectOptions, PgPoolOptions, PgSslMode},
};
use std::{
    collections::{BTreeSet, VecDeque},
    path::PathBuf,
    sync::{Arc, Mutex},
    time::Duration,
};
use tower::ServiceExt;
use uuid::Uuid;

const ORIGIN: &str = "https://slacklogger.team-logbook.workers.dev";
const TEAM: &str = "TSYNTHETIC";

#[track_caller]
fn checked<T, E>(result: Result<T, E>) -> T {
    result
        .ok()
        .expect("synthetic membership acceptance operation failed")
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Fixture {
    socket_dir: PathBuf,
    data_dir: PathBuf,
    database: String,
    owner_user: String,
    writer_user: String,
    web_user: String,
}

fn fixture(admission: &synthetic_postgres::Admission) -> Fixture {
    assert!(
        std::env::var("SLACKLOGGER_MEMBERSHIP_SYNTHETIC")
            .ok()
            .as_deref()
            == Some("1"),
        "explicit synthetic opt-in required"
    );
    let path = PathBuf::from(
        std::env::var_os("SLACKLOGGER_MEMBERSHIP_FIXTURE").expect("synthetic fixture required"),
    );
    let bytes = admission.read_config(&path);
    let fixture: Fixture = checked(serde_json::from_slice(&bytes));
    admission.directories(&fixture.socket_dir, &fixture.data_dir);
    admission.directory(path.parent().expect("fixture parent"));
    assert!(
        fixture.owner_user == "slacklogger_membership_owner",
        "fixture owner mismatch"
    );
    for (value, prefix) in [
        (&fixture.database, "slacklogger_membership_r"),
        (&fixture.writer_user, "slacklogger_membership_writer_r"),
        (&fixture.web_user, "slacklogger_membership_web_r"),
    ] {
        let suffix = value
            .strip_prefix(prefix)
            .expect("fixture identifier mismatch");
        assert!(
            !suffix.is_empty() && suffix.len() <= 3 && suffix.bytes().all(|b| b.is_ascii_digit()),
            "invalid fixture identifier"
        );
    }
    fixture
}

async fn connect(
    admission: &synthetic_postgres::Admission,
    fixture: &Fixture,
    user: &str,
) -> PgPool {
    let options = PgConnectOptions::new_without_pgpass()
        .host(fixture.socket_dir.to_str().expect("socket path encoding"))
        .port(65432)
        .database(&fixture.database)
        .username(user)
        .password("")
        .ssl_mode(PgSslMode::Disable)
        .options([
            ("statement_timeout", "10000"),
            ("lock_timeout", "5000"),
            ("search_path", "public"),
        ])
        .disable_statement_logging();
    let pool = checked(
        PgPoolOptions::new()
            .max_connections(3)
            .acquire_timeout(Duration::from_secs(5))
            .connect_with(options)
            .await,
    );
    admission.identity(&pool, &fixture.database, user).await;
    pool
}

async fn sql(pool: &PgPool, statement: &str) {
    checked(sqlx::query(statement).execute(pool).await);
}

async fn grants(owner: &PgPool, cfg: &Fixture) {
    // Identifiers have a fixed prefix and a bounded decimal suffix, above.
    for role in [&cfg.writer_user, &cfg.web_user] {
        sql(
            owner,
            &format!("GRANT USAGE ON SCHEMA public TO \"{role}\""),
        )
        .await;
        // Migration 0022: the admission predicate is SECURITY INVOKER and reads the
        // policy switch, so each role that reaches it needs both grants (as the app role has).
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
    for statement in [
        "GRANT SELECT(workspace_id,source_team_id,method,next_allowed_at,blocked) ON slack_method_budget",
        "GRANT INSERT(workspace_id,source_team_id,method,next_allowed_at) ON slack_method_budget",
        "GRANT UPDATE(next_allowed_at,blocked) ON slack_method_budget",
    ] {
        sql(owner, &format!("{statement} TO \"{writer}\"")).await;
    }
    sql(owner, &format!("GRANT INSERT (workspace_id,channel_id,slack_user_id,state,checked_at,fresh_until,generation,source) ON memberships TO \"{writer}\"")).await;
    sql(
        owner,
        &format!(
            "GRANT UPDATE (state,checked_at,fresh_until,generation) ON memberships TO \"{writer}\""
        ),
    )
    .await;
    sql(owner, &format!("GRANT UPDATE (fence,run_id,observed_at,fresh_until,lease_expires_at,next_attempt_at,blocked,failure_count,last_failure_code,last_failure_at,last_completed_run_id,last_completed_revision,last_completed_scope_digest,last_completed_fence,last_completed_at,last_completed_observed_at,last_completed_fresh_until,last_completed_pages,last_completed_active,last_completed_inactive) ON membership_sync_state TO \"{writer}\"")).await;
    let web = &cfg.web_user;
    sql(owner, &format!("GRANT SELECT (workspace_id,slack_user_id,display_name,deleted,is_bot) ON legacy_user_profiles TO \"{web}\"")).await;
    sql(owner, &format!("GRANT SELECT ON principals,workspaces,slack_users,slack_identity_links,browser_login_policies,sessions,channels,collection_targets,memberships,messages,files,file_objects,message_files,message_unresolved_files,message_reactions,jobs,embedding_models,embeddings,ingest_checkpoints,workspace_directory_state,workspace_directory_accounts TO \"{web}\"")).await;
    sql(owner, &format!("GRANT INSERT (id,principal_id,token_digest,expires_at,slack_identity_link_id,browser_workspace_id,browser_generation) ON sessions TO \"{web}\"")).await;
    sql(
        owner,
        &format!("GRANT UPDATE (revoked_at) ON sessions TO \"{web}\""),
    )
    .await;
}

struct Seed {
    scopes: [MembershipScope; 2],
    messages: [[Uuid; 2]; 2],
    cookies: [String; 2],
}

async fn seed(owner: &PgPool) -> Seed {
    let workspace = Uuid::new_v4();
    checked(
        sqlx::query("INSERT INTO workspaces (id,slack_team_id) VALUES ($1,$2)")
            .bind(workspace)
            .bind(TEAM)
            .execute(owner)
            .await,
    );
    let mut viewers = Vec::new();
    let mut cookies = Vec::new();
    for user in ["UALPHA", "WBETA"] {
        let viewer = MembershipViewer {
            principal_id: Uuid::new_v4(),
            identity_link_id: Uuid::new_v4(),
            slack_user_id: user.into(),
        };
        checked(
            sqlx::query("INSERT INTO principals (id,display_name) VALUES ($1,'Synthetic person')")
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
        checked(sqlx::query("INSERT INTO slack_identity_links (id,principal_id,workspace_id,slack_user_id,verified_at) VALUES ($1,$2,$3,$4,now())")
            .bind(viewer.identity_link_id).bind(viewer.principal_id).bind(workspace).bind(user).execute(owner).await);
        checked(
            PgBrowserSessions::new(owner.clone())
                .set_login_enabled(viewer.identity_link_id, true)
                .await,
        );
        // Fixture-only issuance, not a production identity-verification shortcut.
        let secret = new_session_secret();
        checked(sqlx::query("INSERT INTO sessions (id,principal_id,token_digest,expires_at,slack_identity_link_id,browser_workspace_id,browser_generation) SELECT $1,$2,$3,now()+interval '1 hour',$4,$5,generation FROM browser_login_policies WHERE slack_identity_link_id=$4 AND enabled")
            .bind(Uuid::new_v4()).bind(viewer.principal_id).bind(checked(session_digest(&secret)).as_slice())
            .bind(viewer.identity_link_id).bind(workspace).execute(owner).await);
        cookies.push(format!("{SESSION_COOKIE}={}", secret.as_str()));
        viewers.push(viewer);
    }
    checked(
        sqlx::query("INSERT INTO slack_users (workspace_id,slack_user_id) VALUES ($1,'UOUTSIDE')")
            .bind(workspace)
            .execute(owner)
            .await,
    );
    let mut scopes = Vec::new();
    let mut messages = Vec::new();
    for channel in ["CALPHA", "CBETA"] {
        let scope = MembershipScope {
            workspace_id: workspace,
            slack_team_id: TEAM.into(),
            channel_id: Uuid::new_v4(),
            slack_channel_id: channel.into(),
            viewers: viewers.clone(),
        };
        checked(sqlx::query("INSERT INTO channels (id,workspace_id,slack_channel_id,name,kind) VALUES ($1,$2,$3,$3,'public')")
            .bind(scope.channel_id).bind(workspace).bind(channel).execute(owner).await);
        checked(sqlx::query("INSERT INTO collection_targets (workspace_id,channel_id,enabled,checked_at) VALUES ($1,$2,true,now())")
            .bind(workspace).bind(scope.channel_id).execute(owner).await);
        let ids = [Uuid::new_v4(), Uuid::new_v4()];
        for (index, id) in ids.into_iter().enumerate() {
            let ts = format!("1700000000.{:06}", index + 1);
            checked(sqlx::query("INSERT INTO messages (id,workspace_id,channel_id,source_team_id,source_channel_id,source_ts,source_ts_micros,author_slack_user_id,body_text,content_version,source_version_micros,content_hash,created_at) VALUES ($1,$2,$3,$4,$5,$6,$7,'UALPHA','synthetic membership needle',$6,$7,$8,now())")
                .bind(id).bind(workspace).bind(scope.channel_id).bind(TEAM).bind(channel).bind(ts)
                .bind(1_700_000_000_000_001_i64 + index as i64).bind(vec![42_u8; 32]).execute(owner).await);
        }
        scopes.push(scope);
        messages.push(ids);
    }
    Seed {
        scopes: checked(scopes.try_into()),
        messages: checked(messages.try_into()),
        cookies: checked(cookies.try_into()),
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
        assert!(request == expected, "synthetic request mismatch");
        response
    }
}

fn response(value: Value) -> Result<MembershipHttpResponse, MembershipSyncError> {
    MembershipHttpResponse::new(200, None, checked(serde_json::to_vec(&value)))
}

fn channel(scope: &MembershipScope) -> Step {
    (
        MembershipRequest::ConversationInfo {
            channel_id: scope.slack_channel_id.clone(),
        },
        response(json!({"ok":true,"channel":{
        "id":scope.slack_channel_id,"context_team_id":TEAM,"is_channel":true,
        "is_group":false,"is_im":false,"is_mpim":false,"is_private":false,"is_shared":false,
        "is_org_shared":false,"is_ext_shared":false,"is_archived":false}})),
    )
}

fn scripted_source(
    scope: &MembershipScope,
    users: &[&str],
    failure: Option<MembershipSyncError>,
) -> (SlackMembershipSource, Arc<Transport>) {
    // Even a short first page with the desired user must continue to page two.
    let mut steps = VecDeque::from([
        (
            MembershipRequest::AuthTest,
            response(json!({"ok":true,"team_id":TEAM})),
        ),
        channel(scope),
        (
            MembershipRequest::ConversationMembers {
                channel_id: scope.slack_channel_id.clone(),
                cursor: None,
            },
            response(
                json!({"ok":true,"members":users,"response_metadata":{"next_cursor":"second"}}),
            ),
        ),
    ]);
    steps.push_back((
        MembershipRequest::ConversationMembers {
            channel_id: scope.slack_channel_id.clone(),
            cursor: Some("second".into()),
        },
        failure.map_or_else(
            || response(json!({"ok":true,"members":[],"response_metadata":{"next_cursor":""}})),
            Err,
        ),
    ));
    if failure.is_none() {
        for viewer in &scope.viewers {
            if users.contains(&viewer.slack_user_id.as_str()) {
                steps.push_back((MembershipRequest::UserInfo{user_id:viewer.slack_user_id.clone()},
                    response(json!({"ok":true,"user":{"id":viewer.slack_user_id,"team_id":TEAM,"deleted":false,"is_bot":false,"is_app_user":false}}))));
            }
        }
        steps.push_back(channel(scope));
    }
    let transport = Arc::new(Transport(Mutex::new(steps)));
    let source = checked(SlackMembershipSource::with_transport(
        scope,
        MembershipFetchLimits::default(),
        transport.clone(),
    ));
    (source, transport)
}

async fn publish(store: &PgMembershipSync, scope: &MembershipScope, users: &[&str]) {
    let (source, transport) = scripted_source(scope, users, None);
    checked(synchronize_membership(store, &source, scope, Duration::from_secs(5)).await);
    assert!(
        checked(transport.0.lock()).is_empty(),
        "full traversal was not completed"
    );
}

async fn due(owner: &PgPool, scope: &MembershipScope) {
    checked(sqlx::query("UPDATE membership_sync_state SET next_attempt_at=clock_timestamp() WHERE workspace_id=$1 AND channel_id=$2 AND run_id IS NULL")
        .bind(scope.workspace_id).bind(scope.channel_id).execute(owner).await);
}

// Compare every published membership value plus every completed marker; run/retry
// metadata is intentionally excluded because that is allowed to change on failure.
async fn published(owner: &PgPool, scope: &MembershipScope) -> Value {
    checked(sqlx::query_scalar("SELECT jsonb_build_object('members',(SELECT coalesce(jsonb_agg(to_jsonb(m) ORDER BY slack_user_id),'[]') FROM memberships m WHERE workspace_id=$1 AND channel_id=$2),'completed',(SELECT to_jsonb(s) - ARRAY['workspace_id','channel_id','source_team_id','source_channel_id','scope_json','scope_digest','revision','enabled','freshness_seconds','interval_seconds','fence','run_id','observed_at','fresh_until','lease_expires_at','next_attempt_at','blocked','failure_count','last_failure_code','last_failure_at','created_at','configured_at'] FROM membership_sync_state s WHERE workspace_id=$1 AND channel_id=$2))")
        .bind(scope.workspace_id).bind(scope.channel_id).fetch_one(owner).await)
}

async fn api(
    app: &Router,
    cookie: &str,
    method: &str,
    path: &str,
    payload: &str,
    expected: u16,
) -> Value {
    let request = checked(
        Request::builder()
            .method(method)
            .uri(path)
            .header(header::COOKIE, cookie)
            .header(header::ORIGIN, ORIGIN)
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(payload.to_owned())),
    );
    let response = checked(app.clone().oneshot(request).await);
    assert_eq!(
        response.status().as_u16(),
        expected,
        "synthetic API status mismatch"
    );
    assert!(
        response
            .headers()
            .get(header::CACHE_CONTROL)
            .is_some_and(|v| v == "no-store")
    );
    checked(serde_json::from_slice(&checked(
        to_bytes(response.into_body(), 65536).await,
    )))
}

async fn channel_ids(app: &Router, seed: &Seed, viewer: usize) -> BTreeSet<Uuid> {
    let path = format!(
        "/api/v1/workspaces/{}/channels",
        seed.scopes[0].workspace_id
    );
    api(app, &seed.cookies[viewer], "GET", &path, "", 200).await["items"]
        .as_array()
        .expect("channel items missing")
        .iter()
        .map(|v| {
            checked(Uuid::parse_str(
                v["id"].as_str().expect("channel ID missing"),
            ))
        })
        .collect()
}

async fn no_workspace(app: &Router, seed: &Seed, viewer: usize) {
    let me = api(app, &seed.cookies[viewer], "GET", "/api/v1/me", "", 200).await;
    assert!(me["workspaces"].as_array().is_some_and(Vec::is_empty));
    let path = format!(
        "/api/v1/workspaces/{}/channels",
        seed.scopes[0].workspace_id
    );
    api(app, &seed.cookies[viewer], "GET", &path, "", 404).await;
}

#[tokio::test]
#[ignore = "requires a fresh parent-owned synthetic PostgreSQL fixture; --test-threads=1"]
async fn complete_membership_publication_api_isolation_and_fencing() {
    checked(tokio::time::timeout(Duration::from_secs(120), acceptance()).await);
}

async fn acceptance() {
    let admission = synthetic_postgres::admit();
    let cfg = fixture(&admission);
    let owner = connect(&admission, &cfg, &cfg.owner_user).await;
    let writer_pool = connect(&admission, &cfg, &cfg.writer_user).await;
    let web_pool = connect(&admission, &cfg, &cfg.web_user).await;
    admission.before_migrations(&owner, &cfg.data_dir).await;
    // Execute the same pinned migrations as PgStore::migrate, retaining only a
    // validated SQLSTATE on failure. The store intentionally erases SQL details.
    let migration = sqlx::migrate!("../../migrations").run(&owner).await;
    if let Err(error) = &migration {
        let mut source: Option<&(dyn std::error::Error + 'static)> = Some(error);
        let mut code = None;
        while let Some(error) = source {
            if let Some(database) = error
                .downcast_ref::<sqlx::Error>()
                .and_then(sqlx::Error::as_database_error)
            {
                code = database.code().map(|code| code.into_owned());
                break;
            }
            source = error.source();
        }
        let code = code.filter(|code| {
            code.len() == 5
                && code
                    .bytes()
                    .all(|byte| byte.is_ascii_uppercase() || byte.is_ascii_digit())
        });
        eprintln!(
            "fixture_migration_sqlstate={}",
            code.as_deref().unwrap_or("unknown")
        );
    }
    checked(migration);
    admission.after_migrations(&owner, &cfg.owner_user).await;
    grants(&owner, &cfg).await;
    let manager = PgMembershipSync::new(owner.clone());
    let writer = PgMembershipSync::new(writer_pool.clone());
    let sessions = Arc::new(PgBrowserSessions::new(web_pool.clone()));
    assert!(manager.check_role().await == Err(MembershipSyncError::Configuration));
    assert!(
        PgMembershipSync::new(web_pool.clone()).check_role().await
            == Err(MembershipSyncError::Configuration)
    );
    checked(writer.check_role().await);
    checked(writer.check_budget_role().await);
    for privilege in ["SELECT(blocked)", "INSERT(method)", "UPDATE(blocked)"] {
        sql(
            &owner,
            &format!(
                "REVOKE {privilege} ON slack_method_budget FROM {}",
                cfg.writer_user
            ),
        )
        .await;
        checked(writer.check_role().await);
        assert_eq!(
            writer.check_budget_role().await,
            Err(MembershipSyncError::Configuration)
        );
        sql(
            &owner,
            &format!(
                "GRANT {privilege} ON slack_method_budget TO {}",
                cfg.writer_user
            ),
        )
        .await;
    }
    checked(writer.check_budget_role().await);
    checked(sessions.check_role().await);
    // Column config writes, broad inherited roles, and grant options are rejected.
    for (grant, revoke) in [
        (
            format!(
                "GRANT INSERT(blocked) ON slack_method_budget TO {}",
                cfg.writer_user
            ),
            format!(
                "REVOKE INSERT(blocked) ON slack_method_budget FROM {}",
                cfg.writer_user
            ),
        ),
        (
            format!(
                "GRANT UPDATE(source_team_id) ON slack_method_budget TO {}",
                cfg.writer_user
            ),
            format!(
                "REVOKE UPDATE(source_team_id) ON slack_method_budget FROM {}",
                cfg.writer_user
            ),
        ),
        (
            format!(
                "GRANT UPDATE (scope_json) ON membership_sync_state TO {}",
                cfg.writer_user
            ),
            format!(
                "REVOKE UPDATE (scope_json) ON membership_sync_state FROM {}",
                cfg.writer_user
            ),
        ),
        (
            format!("GRANT slacklogger_app TO {}", cfg.writer_user),
            format!("REVOKE slacklogger_app FROM {}", cfg.writer_user),
        ),
        (
            format!(
                "GRANT SELECT ON memberships TO {} WITH GRANT OPTION",
                cfg.writer_user
            ),
            format!(
                "REVOKE GRANT OPTION FOR SELECT ON memberships FROM {}",
                cfg.writer_user
            ),
        ),
    ] {
        sql(&owner, &grant).await;
        assert!(writer.check_role().await == Err(MembershipSyncError::Configuration));
        sql(&owner, &revoke).await;
    }
    checked(writer.check_role().await);
    let seed = seed(&owner).await;
    let [a, b] = &seed.scopes;
    for scope in &seed.scopes {
        assert!(writer.configure(scope, 600, 120).await == Err(MembershipSyncError::Configuration));
        checked(manager.configure(scope, 600, 120).await);
    }
    publish(&writer, a, &["UALPHA", "UOUTSIDE"]).await;
    publish(&writer, b, &["WBETA"]).await;
    let outside: i64 = checked(
        sqlx::query_scalar("SELECT count(*) FROM memberships WHERE slack_user_id='UOUTSIDE'")
            .fetch_one(&owner)
            .await,
    );
    assert_eq!(outside, 0, "unconfigured member was imported");
    let app = checked(slacklogger::api::browser_router(
        checked(PgStore::new(web_pool.clone(), vec![17; 32])),
        sessions.clone(),
        ORIGIN,
    ));
    assert!(channel_ids(&app, &seed, 0).await == BTreeSet::from([a.channel_id]));
    assert!(channel_ids(&app, &seed, 1).await == BTreeSet::from([b.channel_id]));
    let base = format!("/api/v1/workspaces/{}", a.workspace_id);
    let page_path = format!("{base}/channels/{}/messages?limit=1", a.channel_id);
    let page = api(&app, &seed.cookies[0], "GET", &page_path, "", 200).await;
    let cursor = page["next_cursor"]
        .as_str()
        .expect("pagination cursor required")
        .to_owned();
    due(&owner, a).await;
    publish(&writer, a, &["UALPHA", "WBETA"]).await;
    api(
        &app,
        &seed.cookies[0],
        "GET",
        &format!("{page_path}&cursor={cursor}"),
        "",
        409,
    )
    .await;
    assert!(channel_ids(&app, &seed, 1).await == BTreeSet::from([a.channel_id, b.channel_id]));

    // A later-page failure must preserve the complete snapshot byte-for-byte.
    let before = published(&owner, a).await;
    for failure in [
        MembershipSyncError::Incomplete,
        MembershipSyncError::Unavailable,
        MembershipSyncError::RateLimited {
            retry_after_seconds: 7200,
        },
    ] {
        due(&owner, a).await;
        let (source, transport) = scripted_source(a, &["UALPHA"], Some(failure));
        assert!(
            synchronize_membership(&writer, &source, a, Duration::from_secs(5)).await
                == Err(failure)
        );
        assert!(checked(transport.0.lock()).is_empty());
        assert!(
            published(&owner, a).await == before,
            "failed run modified completed evidence"
        );
        assert!(matches!(
            writer.begin(a).await,
            Err(MembershipSyncError::Deferred { .. })
        ));
    }
    let retry: i64 = checked(sqlx::query_scalar("SELECT ceil(extract(epoch FROM next_attempt_at-last_failure_at))::bigint FROM membership_sync_state WHERE channel_id=$1")
        .bind(a.channel_id).fetch_one(&owner).await);
    assert!(retry >= 7200, "Retry-After was shortened");
    let restarted = PgMembershipSync::new(writer_pool.clone());
    let (not_called, transport) = scripted_source(a, &[], None);
    let unconsumed = checked(transport.0.lock()).len();
    assert!(matches!(
        synchronize_membership(&restarted, &not_called, a, Duration::from_secs(5)).await,
        Err(MembershipSyncError::Deferred { .. })
    ));
    assert_eq!(
        checked(transport.0.lock()).len(),
        unconsumed,
        "deferred run called Slack"
    );

    // Atomic rollback: fail the second viewer in the same upsert statement.
    due(&owner, a).await;
    let claim = checked(writer.begin(a).await);
    let (source, _) = scripted_source(a, &[], None);
    let snapshot = checked(source.acquire(&claim).await);
    sql(&owner, "CREATE FUNCTION synthetic_membership_failure() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN IF NEW.slack_user_id='WBETA' THEN RAISE EXCEPTION 'synthetic_membership_failure'; END IF; RETURN NEW; END $$").await;
    sql(&owner, "CREATE TRIGGER synthetic_membership_failure BEFORE INSERT OR UPDATE ON memberships FOR EACH ROW EXECUTE FUNCTION synthetic_membership_failure()").await;
    assert!(writer.commit(&claim, &snapshot).await == Err(MembershipSyncError::Unavailable));
    assert!(
        published(&owner, a).await == before,
        "partial batch committed"
    );
    sql(
        &owner,
        "DROP TRIGGER synthetic_membership_failure ON memberships",
    )
    .await;
    sql(&owner, "DROP FUNCTION synthetic_membership_failure()").await;
    checked(
        writer
            .record_failure(&claim, MembershipSyncError::Unavailable)
            .await,
    );

    // Complete claims are single-use; newer failures cannot revive an old proof.
    due(&owner, a).await;
    let claim = checked(writer.begin(a).await);
    let (source, _) = scripted_source(a, &["UALPHA", "WBETA"], None);
    let snapshot = checked(source.acquire(&claim).await);
    checked(writer.commit(&claim, &snapshot).await);
    let complete = published(&owner, a).await;
    assert!(writer.commit(&claim, &snapshot).await == Err(MembershipSyncError::StaleAttempt));
    assert!(
        writer
            .record_failure(&claim, MembershipSyncError::Blocked)
            .await
            == Err(MembershipSyncError::StaleAttempt)
    );
    due(&owner, a).await;
    let newer = checked(writer.begin(a).await);
    assert!(newer.fence > claim.fence);
    assert!(
        writer.commit(&newer, &snapshot).await == Err(MembershipSyncError::StaleAttempt),
        "old snapshot was rebound to a fresh claim"
    );
    checked(
        writer
            .record_failure(&newer, MembershipSyncError::Unavailable)
            .await,
    );
    assert!(writer.commit(&claim, &snapshot).await == Err(MembershipSyncError::StaleAttempt));
    assert!(published(&owner, a).await == complete);

    // Crash/cancel leaves the pending lease, then consumes it with durable backoff.
    due(&owner, a).await;
    let abandoned = checked(writer.begin(a).await);
    assert!(matches!(
        restarted.begin(a).await,
        Err(MembershipSyncError::Deferred { .. })
    ));
    checked(sqlx::query("UPDATE membership_sync_state SET observed_at=observed_at-interval '400 seconds',fresh_until=fresh_until-interval '400 seconds',lease_expires_at=lease_expires_at-interval '400 seconds' WHERE channel_id=$1")
        .bind(a.channel_id).execute(&owner).await);
    assert!(matches!(
        restarted.begin(a).await,
        Err(MembershipSyncError::Deferred { .. })
    ));
    assert!(writer.commit(&abandoned, &snapshot).await == Err(MembershipSyncError::StaleAttempt));
    assert!(published(&owner, a).await == complete);

    // Current target policy is revalidated at commit, not just at acquisition start.
    due(&owner, a).await;
    let claim = checked(writer.begin(a).await);
    let (source, _) = scripted_source(a, &["UALPHA", "WBETA"], None);
    let snapshot = checked(source.acquire(&claim).await);
    checked(
        sqlx::query("UPDATE collection_targets SET enabled=false WHERE channel_id=$1")
            .bind(a.channel_id)
            .execute(&owner)
            .await,
    );
    assert!(writer.commit(&claim, &snapshot).await == Err(MembershipSyncError::ScopeRejected));
    checked(
        writer
            .record_failure(&claim, MembershipSyncError::ScopeRejected)
            .await,
    );
    assert!(published(&owner, a).await == complete);
    assert!(matches!(
        writer.begin(a).await,
        Err(MembershipSyncError::Blocked)
    ));
    checked(
        sqlx::query("UPDATE collection_targets SET enabled=true WHERE channel_id=$1")
            .bind(a.channel_id)
            .execute(&owner)
            .await,
    );
    assert!(matches!(
        writer.begin(a).await,
        Err(MembershipSyncError::Blocked)
    ));
    checked(manager.configure(a, 600, 120).await);

    // Reconfiguration retires a removed person immediately and fences old config.
    let old = checked(writer.begin(a).await);
    let (source, _) = scripted_source(a, &["UALPHA", "WBETA"], None);
    let old_snapshot = checked(source.acquire(&old).await);
    let mut reduced = a.clone();
    reduced.viewers.truncate(1);
    checked(manager.configure(&reduced, 600, 120).await);
    assert!(matches!(
        writer.begin(a).await,
        Err(MembershipSyncError::ScopeRejected)
    ));
    assert!(writer.commit(&old, &old_snapshot).await == Err(MembershipSyncError::StaleAttempt));
    assert!(channel_ids(&app, &seed, 1).await == BTreeSet::from([b.channel_id]));
    // A full absence is a completed negative snapshot, not an acquisition failure.
    publish(&writer, &reduced, &[]).await;
    no_workspace(&app, &seed, 0).await;
    for message in seed.messages[0] {
        for suffix in ["", "/thread"] {
            api(
                &app,
                &seed.cookies[0],
                "GET",
                &format!("{base}/messages/{message}{suffix}"),
                "",
                404,
            )
            .await;
        }
    }
    api(&app, &seed.cookies[0], "GET", &page_path, "", 404).await;
    api(
        &app,
        &seed.cookies[0],
        "POST",
        &format!("{base}/search"),
        r#"{"query":"synthetic membership needle","mode":"literal"}"#,
        404,
    )
    .await;
    api(
        &app,
        &seed.cookies[0],
        "GET",
        &format!("{base}/status"),
        "",
        404,
    )
    .await;

    // Expiration still denies subsequent reads without changing the membership state.
    due(&owner, &reduced).await;
    publish(&writer, &reduced, &["UALPHA"]).await;
    checked(sqlx::query("UPDATE memberships SET fresh_until=clock_timestamp()-interval '1 second' WHERE channel_id=$1 AND slack_user_id='UALPHA'")
        .bind(a.channel_id).execute(&owner).await);
    no_workspace(&app, &seed, 0).await;
    // Explicit disable retires only this channel; the other person's channel remains.
    checked(manager.disable(&reduced).await);
    assert!(matches!(
        writer.begin(&reduced).await,
        Err(MembershipSyncError::Blocked)
    ));
    assert!(channel_ids(&app, &seed, 1).await == BTreeSet::from([b.channel_id]));

    // Existing legacy-source rows are neither adopted nor overwritten.
    checked(sqlx::query("INSERT INTO memberships (workspace_id,channel_id,slack_user_id,state,checked_at,fresh_until,source) VALUES ($1,$2,'UOUTSIDE','active',now(),now()+interval '1 hour','legacy-synthetic')")
        .bind(b.workspace_id).bind(b.channel_id).execute(&owner).await);
    let mut legacy = b.clone();
    legacy.viewers[0].slack_user_id = "UOUTSIDE".into();
    // Missing verified binding is rejected before any takeover.
    assert!(manager.configure(&legacy, 600, 120).await == Err(MembershipSyncError::ScopeRejected));
    checked(sqlx::query("UPDATE memberships SET source='legacy-synthetic' WHERE channel_id=$1 AND slack_user_id='UALPHA'")
        .bind(b.channel_id).execute(&owner).await);
    let legacy_before = published(&owner, b).await;
    assert!(manager.configure(b, 600, 120).await == Err(MembershipSyncError::ScopeRejected));
    assert!(published(&owner, b).await == legacy_before);

    // Reusing an internal UUID for a different Slack channel retires evidence at
    // the mutation itself, including mutation-then-back before reconfiguration.
    let mut rebound = reduced.clone();
    rebound.channel_id = Uuid::new_v4();
    rebound.slack_channel_id = "CEMPTY".into();
    checked(sqlx::query("INSERT INTO channels (id,workspace_id,slack_channel_id,name,kind) VALUES ($1,$2,$3,'Synthetic empty','public')")
        .bind(rebound.channel_id).bind(rebound.workspace_id).bind(&rebound.slack_channel_id).execute(&owner).await);
    checked(sqlx::query("INSERT INTO collection_targets (workspace_id,channel_id,enabled,checked_at) VALUES ($1,$2,true,now())")
        .bind(rebound.workspace_id).bind(rebound.channel_id).execute(&owner).await);
    checked(manager.configure(&rebound, 600, 120).await);
    publish(&writer, &rebound, &["UALPHA"]).await;
    assert!(channel_ids(&app, &seed, 0).await == BTreeSet::from([rebound.channel_id]));
    due(&owner, &rebound).await;
    let old_claim = checked(writer.begin(&rebound).await);
    let (source, _) = scripted_source(&rebound, &["UALPHA"], None);
    let old_snapshot = checked(source.acquire(&old_claim).await);
    for id in ["CREBOUND", "CEMPTY"] {
        checked(
            sqlx::query("UPDATE channels SET slack_channel_id=$2 WHERE id=$1")
                .bind(rebound.channel_id)
                .bind(id)
                .execute(&owner)
                .await,
        );
        no_workspace(&app, &seed, 0).await;
    }
    assert!(
        writer.commit(&old_claim, &old_snapshot).await == Err(MembershipSyncError::StaleAttempt)
    );
    assert!(writer.begin(&rebound).await.is_err());
    checked(manager.configure(&rebound, 600, 120).await);
    no_workspace(&app, &seed, 0).await;
    publish(&writer, &rebound, &["UALPHA"]).await;
    assert!(channel_ids(&app, &seed, 0).await == BTreeSet::from([rebound.channel_id]));
    long_freshness_window_fails_closed_and_respects_limits(
        &owner, &manager, &writer, &app, &seed, &rebound,
    )
    .await;
    directory_refresh_discards_only_current_partial_claim_without_provider_backoff(
        &owner, &writer, &rebound,
    )
    .await;
    checked(sessions.check_role().await);
    checked(writer.check_role().await);
    web_pool.close().await;
    writer_pool.close().await;
    owner.close().await;
}

/// Production window: 72h freshness, 48h interval. Uses a channel already
/// published for viewer 0 and restores its 600/120 configuration afterwards.
async fn long_freshness_window_fails_closed_and_respects_limits(
    owner: &PgPool,
    manager: &PgMembershipSync,
    writer: &PgMembershipSync,
    app: &Router,
    seed: &Seed,
    target: &MembershipScope,
) {
    // Migration 0020: only 604800-second limits remain; the 3600 limits are gone.
    let limits: (i64, i64) = checked(
        sqlx::query_as(
            "SELECT count(*) FILTER (WHERE pg_get_constraintdef(oid) ~ '3600'),
                    count(*) FILTER (WHERE pg_get_constraintdef(oid) ~ '604800')
             FROM pg_constraint
             WHERE conrelid IN ('public.membership_sync_state'::regclass,
                                'public.workspace_directory_state'::regclass)",
        )
        .fetch_one(owner)
        .await,
    );
    assert_eq!(limits, (0, 4), "freshness/interval limits are not 604800");
    for (freshness, interval) in [(604_801, 172_800), (604_800, 604_800), (259_200, 259_200)] {
        assert!(
            manager.configure(target, freshness, interval).await
                == Err(MembershipSyncError::Configuration)
        );
    }
    let rejected = sqlx::query(
        "UPDATE membership_sync_state SET freshness_seconds=604801 WHERE channel_id=$1",
    )
    .bind(target.channel_id)
    .execute(owner)
    .await;
    assert!(
        rejected.is_err(),
        "database accepted freshness above 7 days"
    );

    checked(manager.configure(target, 259_200, 172_800).await);
    publish(writer, target, &["UALPHA"]).await;
    let window: i64 = checked(sqlx::query_scalar("SELECT extract(epoch FROM fresh_until-checked_at)::bigint FROM memberships WHERE channel_id=$1 AND slack_user_id='UALPHA'")
        .bind(target.channel_id).fetch_one(owner).await);
    assert_eq!(window, 259_200);
    let next: i64 = checked(sqlx::query_scalar("SELECT round(extract(epoch FROM next_attempt_at-last_completed_at))::bigint FROM membership_sync_state WHERE channel_id=$1")
        .bind(target.channel_id).fetch_one(owner).await);
    assert_eq!(next, 172_800);
    assert!(channel_ids(app, seed, 0).await == BTreeSet::from([target.channel_id]));

    // 72 hours later without a successful refresh: access is denied. Failed,
    // partial and rate-limited attempts do not extend the expired evidence.
    checked(sqlx::query("UPDATE memberships SET checked_at=checked_at-interval '72 hours',fresh_until=fresh_until-interval '72 hours' WHERE channel_id=$1")
        .bind(target.channel_id).execute(owner).await);
    no_workspace(app, seed, 0).await;
    let before = published(owner, target).await;
    for failure in [
        MembershipSyncError::Incomplete,
        MembershipSyncError::Unavailable,
        MembershipSyncError::RateLimited {
            retry_after_seconds: 60,
        },
    ] {
        due(owner, target).await;
        let (source, _) = scripted_source(target, &["UALPHA"], Some(failure));
        assert!(
            synchronize_membership(writer, &source, target, Duration::from_secs(5)).await
                == Err(failure)
        );
        assert!(published(owner, target).await == before);
        no_workspace(app, seed, 0).await;
    }
    // A failure retries within 30 minutes, not at the next 48 hour slot.
    let retry: i64 = checked(sqlx::query_scalar("SELECT round(extract(epoch FROM next_attempt_at-last_failure_at))::bigint FROM membership_sync_state WHERE channel_id=$1")
        .bind(target.channel_id).fetch_one(owner).await);
    assert!(
        (1..=1800).contains(&retry),
        "failure retry is outside 30 minutes"
    );

    // A later complete refresh restores access with a new 72 hour window.
    due(owner, target).await;
    publish(writer, target, &["UALPHA"]).await;
    assert!(channel_ids(app, seed, 0).await == BTreeSet::from([target.channel_id]));

    // Restore the configuration used by the remaining acceptance sections.
    checked(manager.configure(target, 600, 120).await);
    publish(writer, target, &["UALPHA"]).await;
}

async fn directory_refresh_discards_only_current_partial_claim_without_provider_backoff(
    owner: &PgPool,
    writer: &PgMembershipSync,
    target: &MembershipScope,
) {
    use archive_adapters::workspace_directory::PgWorkspaceDirectory;
    use archive_core::directory::{
        DirectoryAccountKind, DirectoryMember, DirectoryScope, DirectorySnapshot,
    };
    use archive_core::membership::CompleteMembershipSnapshot;
    use chrono::{DateTime, TimeDelta, Utc};
    let selected = DirectoryScope {
        workspace_id: target.workspace_id,
        team_id: target.slack_team_id.clone(),
        channel_id: target.channel_id,
        channel_slack_id: target.slack_channel_id.clone(),
    };
    let directory = PgWorkspaceDirectory::new(owner.clone());
    let now: DateTime<Utc> = checked(
        sqlx::query_scalar("SELECT clock_timestamp()")
            .fetch_one(owner)
            .await,
    );
    let observation = |at| {
        checked(DirectorySnapshot::for_verified_accounts(
            selected.workspace_scope(),
            None,
            "Synthetic workspace".into(),
            ["UALPHA", "WBETA"]
                .into_iter()
                .map(|id| DirectoryMember {
                    user_id: id.into(),
                    display_name: "Synthetic person".into(),
                    eligible: true,
                    deleted: false,
                    bot_id: None,
                })
                .collect(),
            ["UALPHA", "WBETA"]
                .into_iter()
                .map(|id| (id.into(), DirectoryAccountKind::Personal))
                .collect(),
            at,
            1,
        ))
    };
    checked(
        directory
            .reconcile_targets(
                &observation(now - TimeDelta::seconds(10)),
                std::slice::from_ref(&selected),
                900,
                300,
            )
            .await,
    );
    let scope =
        checked(writer.load_directory_scope(&selected).await).expect("synthetic directory scope");
    due(owner, &scope).await;
    checked(sqlx::query("UPDATE membership_sync_state SET failure_count=3 WHERE workspace_id=$1 AND channel_id=$2")
        .bind(scope.workspace_id).bind(scope.channel_id).execute(owner).await);
    let evidence = checked(
        writer
            .load_workspace_directory_evidence(&selected.workspace_scope())
            .await,
    );
    let attempt = checked(writer.begin(&scope).await);
    let old = checked(CompleteMembershipSnapshot::from_directory(
        &attempt,
        &evidence,
        BTreeSet::from(["UALPHA".into()]),
        1,
    ));
    let before = published(owner, &scope).await;
    let refresh = checked(
        directory
            .reconcile_targets(
                &observation(now - TimeDelta::seconds(5)),
                std::slice::from_ref(&selected),
                900,
                300,
            )
            .await,
    );
    assert!(
        !refresh.membership_changed,
        "unchanged viewers replaced membership claim"
    );
    assert_eq!(
        writer
            .validate_directory_attempt(&attempt, evidence.stamp())
            .await,
        Err(MembershipSyncError::StaleAttempt)
    );
    assert_eq!(
        writer.commit(&attempt, &old).await,
        Err(MembershipSyncError::StaleAttempt)
    );
    assert_eq!(published(owner, &scope).await, before);
    let failure_history:Value=checked(sqlx::query_scalar("SELECT jsonb_build_object('count',failure_count,'code',last_failure_code,'at',last_failure_at) FROM membership_sync_state WHERE workspace_id=$1 AND channel_id=$2")
        .bind(scope.workspace_id).bind(scope.channel_id).fetch_one(owner).await);
    let discard_before: DateTime<Utc> = checked(
        sqlx::query_scalar("SELECT clock_timestamp()")
            .fetch_one(owner)
            .await,
    );
    assert!(checked(
        writer
            .discard_obsolete_directory_attempt(&attempt, evidence.stamp())
            .await
    ));
    assert_eq!(
        published(owner, &scope).await,
        before,
        "discard published partial/changed completed evidence"
    );
    let state: (i32, i32, i32, bool, bool, DateTime<Utc>) = checked(
        sqlx::query_as(
            "SELECT failure_count,freshness_seconds,interval_seconds,blocked,
        run_id IS NULL,next_attempt_at FROM membership_sync_state
        WHERE workspace_id=$1 AND channel_id=$2",
        )
        .bind(scope.workspace_id)
        .bind(scope.channel_id)
        .fetch_one(owner)
        .await,
    );
    let discard_after: DateTime<Utc> = checked(
        sqlx::query_scalar("SELECT clock_timestamp()")
            .fetch_one(owner)
            .await,
    );
    assert_eq!(
        (state.0, state.1, state.2, state.3, state.4),
        (3, 600, 120, false, true)
    );
    assert!(
        state.5 >= discard_before + TimeDelta::seconds(1)
            && state.5 <= discard_after + TimeDelta::seconds(1)
    );
    let after_history:Value=checked(sqlx::query_scalar("SELECT jsonb_build_object('count',failure_count,'code',last_failure_code,'at',last_failure_at) FROM membership_sync_state WHERE workspace_id=$1 AND channel_id=$2")
        .bind(scope.workspace_id).bind(scope.channel_id).fetch_one(owner).await);
    assert_eq!(
        after_history, failure_history,
        "normal revision changed provider failure history"
    );
    assert_eq!(
        writer
            .discard_obsolete_directory_attempt(&attempt, evidence.stamp())
            .await,
        Err(MembershipSyncError::StaleAttempt)
    );

    // Parent-owned synthetic setup only: make the one-second retry due without
    // sleeping. Same-stamp and expired claims cannot take the fast discard path.
    due(owner, &scope).await;
    let mut next = checked(writer.begin(&scope).await);
    let current = checked(
        writer
            .load_workspace_directory_evidence(&selected.workspace_scope())
            .await,
    );
    assert!(!checked(
        writer
            .discard_obsolete_directory_attempt(&next, current.stamp())
            .await
    ));
    checked(sqlx::query("UPDATE membership_sync_state SET observed_at=observed_at-interval '400 seconds',
        fresh_until=fresh_until-interval '400 seconds',lease_expires_at=lease_expires_at-interval '400 seconds'
        WHERE workspace_id=$1 AND channel_id=$2").bind(scope.workspace_id).bind(scope.channel_id).execute(owner).await);
    next.observed_at -= TimeDelta::seconds(400);
    next.fresh_until -= TimeDelta::seconds(400);
    assert!(!checked(
        writer
            .discard_obsolete_directory_attempt(&next, evidence.stamp())
            .await
    ));
    assert_eq!(published(owner, &scope).await, before);
}
