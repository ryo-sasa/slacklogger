//! Fresh parent-provisioned synthetic PG17/TDE acceptance; no network HTTP or real Slack.
//! SLACKLOGGER_DIRECTORY_SYNTHETIC=1 and SLACKLOGGER_DIRECTORY_FIXTURE opt in.
//! The fixture contains socket_dir,data_dir,database,owner_user,directory_user,
//! membership_user,web_user; run ignored with --test-threads=1. No provisioning
//! or cleanup of databases/roles/directories occurs in this test.
#![cfg(unix)]

#[path = "support/synthetic_postgres.rs"]
mod synthetic_postgres;

use archive_adapters::{
    PgBrowserSessions, PgStore, membership_sync::PgMembershipSync,
    workspace_directory::PgWorkspaceDirectory,
};
use archive_auth::{
    AuthError,
    session::{BrowserSessionStore, new_session_secret, session_digest},
};
use archive_core::{
    directory::{
        DirectoryError, DirectoryMember, DirectoryScope, DirectorySnapshot, WorkspaceDirectoryScope,
    },
    membership::{
        CompleteMembershipSnapshot, MembershipScope, MembershipSyncError, MembershipSyncStore,
        MembershipViewer,
    },
};
use chrono::{DateTime, TimeDelta, Utc};
use serde::Deserialize;
use serde_json::Value;
use sqlx::{
    ConnectOptions, PgPool,
    postgres::{PgConnectOptions, PgPoolOptions, PgSslMode},
};
use std::{collections::BTreeSet, path::PathBuf, time::Duration};
use uuid::Uuid;

#[track_caller]
fn checked<T, E>(result: Result<T, E>) -> T {
    result
        .ok()
        .expect("synthetic directory acceptance operation failed")
}

// Fixed diagnostic labels only; never the Debug text of an error value.
fn result_kind<T>(result: &Result<T, MembershipSyncError>) -> &'static str {
    match result {
        Ok(_) => "Ok",
        Err(MembershipSyncError::StaleAttempt) => "StaleAttempt",
        Err(MembershipSyncError::Unavailable) => "Unavailable",
        Err(MembershipSyncError::Configuration) => "Configuration",
        Err(MembershipSyncError::ScopeRejected) => "ScopeRejected",
        Err(MembershipSyncError::Incomplete) => "Incomplete",
        Err(MembershipSyncError::RateLimited { .. }) => "RateLimited",
        Err(MembershipSyncError::Deferred { .. }) => "Deferred",
        Err(MembershipSyncError::Blocked) => "Blocked",
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Fixture {
    socket_dir: PathBuf,
    data_dir: PathBuf,
    database: String,
    owner_user: String,
    directory_user: String,
    membership_user: String,
    web_user: String,
}

fn fixture(admission: &synthetic_postgres::Admission) -> Fixture {
    assert!(
        std::env::var("SLACKLOGGER_DIRECTORY_SYNTHETIC")
            .ok()
            .as_deref()
            == Some("1")
    );
    let path = PathBuf::from(
        std::env::var_os("SLACKLOGGER_DIRECTORY_FIXTURE")
            .expect("explicit directory fixture required"),
    );
    let cfg: Fixture = checked(serde_json::from_slice(&admission.read_config(&path)));
    let root = path.parent().expect("fixture root required");
    admission.directory(root);
    admission.directories(&cfg.socket_dir, &cfg.data_dir);
    assert!(cfg.socket_dir == root.join("socket") && cfg.data_dir == root.join("pgdata"));
    assert!(cfg.owner_user == "slacklogger_directory_owner");
    for (value, prefix) in [
        (&cfg.database, "slacklogger_directory_r"),
        (&cfg.directory_user, "slacklogger_directory_writer_r"),
        (&cfg.membership_user, "slacklogger_directory_membership_r"),
        (&cfg.web_user, "slacklogger_directory_web_r"),
    ] {
        let suffix = value
            .strip_prefix(prefix)
            .expect("fixture identifier rejected");
        assert!((1..=3).contains(&suffix.len()) && suffix.bytes().all(|b| b.is_ascii_digit()));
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
        .application_name("slacklogger-directory-synthetic")
        .options([
            ("statement_timeout", "10000"),
            ("lock_timeout", "2000"),
            ("search_path", "public"),
        ])
        .disable_statement_logging();
    let pool = checked(
        PgPoolOptions::new()
            .max_connections(4)
            .acquire_timeout(Duration::from_secs(5))
            .after_connect(|c, _| {
                Box::pin(async move {
                    sqlx::query(
                        "SET SESSION CHARACTERISTICS AS TRANSACTION ISOLATION LEVEL READ COMMITTED",
                    )
                    .execute(c)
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

async fn sql(pool: &PgPool, text: &str) {
    checked(sqlx::query(text).execute(pool).await);
}

async fn grants(owner: &PgPool, cfg: &Fixture) {
    for role in [&cfg.directory_user, &cfg.membership_user, &cfg.web_user] {
        sql(
            owner,
            &format!("GRANT USAGE ON SCHEMA public TO \"{role}\";"),
        )
        .await;
        sql(owner, &format!("GRANT SELECT ON principals,workspaces,channels,collection_targets,
            slack_users,slack_identity_links,browser_login_policies,sessions,memberships,
             membership_sync_state,workspace_directory_accounts,workspace_directory_state,workspace_directory_targets TO \"{role}\"")).await;
        // Migration 0022: the admission predicate is SECURITY INVOKER and reads the
        // policy switch. Directory, membership and web (readiness) roles all reach it.
        sql(
            owner,
            &format!(
                "GRANT EXECUTE ON FUNCTION public.channel_kind_admitted(uuid,text) TO \"{role}\";"
            ),
        )
        .await;
        sql(
            owner,
            &format!("GRANT SELECT ON public.private_channel_policies TO \"{role}\";"),
        )
        .await;
    }
    for role in [&cfg.directory_user, &cfg.membership_user] {
        for statement in [
            "GRANT SELECT(workspace_id,source_team_id,method,next_allowed_at,blocked) ON slack_method_budget",
            "GRANT INSERT(workspace_id,source_team_id,method,next_allowed_at) ON slack_method_budget",
            "GRANT UPDATE(next_allowed_at,blocked) ON slack_method_budget",
        ] {
            sql(owner, &format!("{statement} TO \"{role}\"")).await;
        }
    }
    let directory = &cfg.directory_user;
    for statement in [
        "GRANT UPDATE(display_name) ON workspaces",
        "GRANT INSERT(workspace_id,channel_id,source_team_id,source_channel_id) ON workspace_directory_targets",
        "GRANT UPDATE(enabled,membership_auto_disabled_revision) ON workspace_directory_targets",
        "GRANT INSERT(revision,account_evidence_complete,account_evidence_digest) ON workspace_directory_state",
        "GRANT UPDATE(revision,account_evidence_complete,account_evidence_digest) ON workspace_directory_state",
        "GRANT INSERT(account_kind,directory_revision) ON workspace_directory_accounts",
        "GRANT UPDATE(account_kind,directory_revision) ON workspace_directory_accounts",
        "GRANT SELECT ON workspace_directory_schedule",
        "GRANT INSERT(workspace_id,channel_id,source_team_id,source_channel_id,next_attempt_at) ON workspace_directory_schedule",
        "GRANT UPDATE(next_attempt_at,blocked) ON workspace_directory_schedule",
        "GRANT INSERT(id,display_name) ON principals",
        "GRANT INSERT(workspace_id,slack_user_id,display_name) ON slack_users",
        "GRANT INSERT(id,principal_id,workspace_id,slack_user_id,verified_at) ON slack_identity_links",
        "GRANT INSERT(slack_identity_link_id,enabled) ON browser_login_policies",
        "GRANT UPDATE(revoked_at) ON sessions",
        "GRANT UPDATE(state,checked_at,fresh_until,generation) ON memberships",
        "GRANT INSERT(workspace_id,channel_id,source_team_id,source_channel_id,scope_json,scope_digest,
            revision,freshness_seconds,interval_seconds,fence) ON membership_sync_state",
        "GRANT UPDATE(scope_json,scope_digest,revision,enabled,fence,run_id,observed_at,fresh_until,
            lease_expires_at,configured_at) ON membership_sync_state",
        "GRANT INSERT(workspace_id,channel_id,source_team_id,source_channel_id,active,observed_at,
            fresh_until,freshness_seconds,interval_seconds,membership_auto_disabled_revision) ON workspace_directory_state",
        "GRANT UPDATE(active,observed_at,fresh_until,freshness_seconds,interval_seconds,
            membership_auto_disabled_revision) ON workspace_directory_state",
        "GRANT INSERT(workspace_id,slack_user_id,source_team_id,identity_link_id,principal_id,
            eligible,observed_at,fresh_until) ON workspace_directory_accounts",
        "GRANT UPDATE(identity_link_id,principal_id,eligible,observed_at,fresh_until) ON workspace_directory_accounts",
    ] { sql(owner, &format!("{statement} TO \"{directory}\"")).await; }
    let membership = &cfg.membership_user;
    for statement in [
        "GRANT INSERT(workspace_id,channel_id,slack_user_id,state,checked_at,fresh_until,generation,source) ON memberships",
        "GRANT UPDATE(state,checked_at,fresh_until,generation) ON memberships",
        "GRANT UPDATE(fence,run_id,observed_at,fresh_until,lease_expires_at,next_attempt_at,blocked,
            failure_count,last_failure_code,last_failure_at,last_completed_run_id,last_completed_revision,
            last_completed_scope_digest,last_completed_fence,last_completed_at,last_completed_observed_at,
            last_completed_fresh_until,last_completed_pages,last_completed_active,last_completed_inactive) ON membership_sync_state",
    ] { sql(owner, &format!("{statement} TO \"{membership}\"")).await; }
    let web = &cfg.web_user;
    sql(owner, &format!("GRANT SELECT (workspace_id,slack_user_id,display_name,deleted,is_bot) ON legacy_user_profiles TO \"{web}\"")).await;
    sql(
        owner,
        &format!(
            "GRANT INSERT(id,principal_id,token_digest,expires_at,slack_identity_link_id,
        browser_workspace_id,browser_generation) ON sessions TO \"{web}\""
        ),
    )
    .await;
    sql(
        owner,
        &format!("GRANT UPDATE(revoked_at) ON sessions TO \"{web}\""),
    )
    .await;
}

async fn seed_target(owner: &PgPool, suffix: &str) -> DirectoryScope {
    let scope = DirectoryScope {
        workspace_id: Uuid::new_v4(),
        channel_id: Uuid::new_v4(),
        team_id: format!("T{suffix}"),
        channel_slack_id: format!("C{suffix}"),
    };
    checked(
        sqlx::query("INSERT INTO workspaces(id,slack_team_id) VALUES($1,$2)")
            .bind(scope.workspace_id)
            .bind(&scope.team_id)
            .execute(owner)
            .await,
    );
    checked(
        sqlx::query(
            "INSERT INTO channels(id,workspace_id,slack_channel_id,name,kind,collected)
        VALUES($1,$2,$3,'synthetic-directory','public',true)",
        )
        .bind(scope.channel_id)
        .bind(scope.workspace_id)
        .bind(&scope.channel_slack_id)
        .execute(owner)
        .await,
    );
    checked(
        sqlx::query(
            "INSERT INTO collection_targets(workspace_id,channel_id,enabled,approved_scope)
        VALUES($1,$2,true,'messages')",
        )
        .bind(scope.workspace_id)
        .bind(scope.channel_id)
        .execute(owner)
        .await,
    );
    scope
}

async fn seed_identity(owner: &PgPool, scope: &DirectoryScope, user: &str) -> MembershipViewer {
    let viewer = MembershipViewer {
        principal_id: Uuid::new_v4(),
        identity_link_id: Uuid::new_v4(),
        slack_user_id: user.into(),
    };
    checked(
        sqlx::query("INSERT INTO principals(id,display_name) VALUES($1,'existing-owner-label')")
            .bind(viewer.principal_id)
            .execute(owner)
            .await,
    );
    checked(sqlx::query("INSERT INTO slack_users(workspace_id,slack_user_id,display_name) VALUES($1,$2,'existing-user-label')")
        .bind(scope.workspace_id).bind(user).execute(owner).await);
    checked(sqlx::query("INSERT INTO slack_identity_links(id,principal_id,workspace_id,slack_user_id,verified_at)
        VALUES($1,$2,$3,$4,clock_timestamp()-interval '1 day')")
        .bind(viewer.identity_link_id).bind(viewer.principal_id).bind(scope.workspace_id).bind(user).execute(owner).await);
    checked(
        sqlx::query(
            "INSERT INTO browser_login_policies(slack_identity_link_id,enabled) VALUES($1,true)",
        )
        .bind(viewer.identity_link_id)
        .execute(owner)
        .await,
    );
    viewer
}

async fn snapshot(owner: &PgPool, scope: &DirectoryScope, users: &[&str]) -> DirectorySnapshot {
    let now: DateTime<Utc> = checked(
        sqlx::query_scalar("SELECT clock_timestamp()")
            .fetch_one(owner)
            .await,
    );
    checked(DirectorySnapshot::new(
        scope.clone(),
        users
            .iter()
            .map(|u| DirectoryMember {
                user_id: (*u).into(),
                display_name: "synthetic-person".into(),
                eligible: true,
                deleted: false,
                bot_id: None,
            })
            .collect(),
        now,
        1,
    ))
}

async fn session(owner: &PgPool, scope: &DirectoryScope, user: &str) -> [u8; 32] {
    // Owner-created synthetic provenance isolates ledger admission/revocation;
    // production issue() still requires VerifiedSlackIdentity from signed OIDC.
    let digest = checked(session_digest(&new_session_secret()));
    let inserted = checked(sqlx::query("INSERT INTO sessions(id,principal_id,token_digest,expires_at,
        slack_identity_link_id,browser_workspace_id,browser_generation)
        SELECT $1,l.principal_id,$2,clock_timestamp()+interval '1 hour',l.id,l.workspace_id,p.generation
        FROM slack_identity_links l JOIN browser_login_policies p ON p.slack_identity_link_id=l.id
        WHERE l.workspace_id=$3 AND l.slack_user_id=$4")
        .bind(Uuid::new_v4()).bind(digest.as_slice()).bind(scope.workspace_id).bind(user).execute(owner).await);
    assert_eq!(inserted.rows_affected(), 1);
    digest
}

async fn sync_state(owner: &PgPool, scope: &DirectoryScope) -> Value {
    checked(sqlx::query_scalar("SELECT to_jsonb(s) FROM membership_sync_state s WHERE workspace_id=$1 AND channel_id=$2")
        .bind(scope.workspace_id).bind(scope.channel_id).fetch_one(owner).await)
}

async fn preserved_identity(
    owner: &PgPool,
    scope: &DirectoryScope,
    viewer: &MembershipViewer,
) -> Value {
    checked(
        sqlx::query_scalar(
            "SELECT jsonb_build_array(to_jsonb(p),to_jsonb(l),to_jsonb(a),to_jsonb(u))
        FROM principals p JOIN slack_identity_links l ON l.principal_id=p.id
        JOIN browser_login_policies a ON a.slack_identity_link_id=l.id
        JOIN slack_users u ON u.workspace_id=l.workspace_id AND u.slack_user_id=l.slack_user_id
        WHERE l.workspace_id=$1 AND l.id=$2",
        )
        .bind(scope.workspace_id)
        .bind(viewer.identity_link_id)
        .fetch_one(owner)
        .await,
    )
}

async fn acceptance() {
    let admission = synthetic_postgres::admit();
    let cfg = fixture(&admission);
    let owner = connect(&admission, &cfg, &cfg.owner_user).await;
    let directory_pool = connect(&admission, &cfg, &cfg.directory_user).await;
    let membership_pool = connect(&admission, &cfg, &cfg.membership_user).await;
    let web_pool = connect(&admission, &cfg, &cfg.web_user).await;
    admission.before_migrations(&owner, &cfg.data_dir).await;
    migration_adoption::acceptance(&owner).await;
    checked(PgStore::migrate(&owner).await);
    admission.after_migrations(&owner, &cfg.owner_user).await;
    grants(&owner, &cfg).await;
    let directory = PgWorkspaceDirectory::new(directory_pool.clone());
    let membership = PgMembershipSync::new(membership_pool.clone());
    let web = PgBrowserSessions::new(web_pool.clone());
    checked(directory.check_role().await);
    checked(membership.check_role().await);
    checked(directory.check_budget_role().await);
    checked(membership.check_budget_role().await);
    checked(web.check_role().await);
    // Budget mode requires all three minimal column-grant groups, while legacy
    // admission still does not require this optional shared-budget capability.
    for role in [&cfg.directory_user, &cfg.membership_user] {
        for privilege in ["SELECT(blocked)", "INSERT(method)", "UPDATE(blocked)"] {
            sql(
                &owner,
                &format!("REVOKE {privilege} ON slack_method_budget FROM \"{role}\""),
            )
            .await;
            if role == &cfg.directory_user {
                checked(directory.check_role().await);
                assert_eq!(
                    directory.check_budget_role().await,
                    Err(DirectoryError::Configuration)
                );
            } else {
                checked(membership.check_role().await);
                assert_eq!(
                    membership.check_budget_role().await,
                    Err(MembershipSyncError::Configuration)
                );
            }
            sql(
                &owner,
                &format!("GRANT {privilege} ON slack_method_budget TO \"{role}\""),
            )
            .await;
        }
        for privilege in ["INSERT(blocked)", "UPDATE(source_team_id)"] {
            sql(
                &owner,
                &format!("GRANT {privilege} ON slack_method_budget TO \"{role}\""),
            )
            .await;
            if role == &cfg.directory_user {
                assert_eq!(
                    directory.check_budget_role().await,
                    Err(DirectoryError::Configuration)
                );
            } else {
                assert_eq!(
                    membership.check_budget_role().await,
                    Err(MembershipSyncError::Configuration)
                );
            }
            sql(
                &owner,
                &format!("REVOKE {privilege} ON slack_method_budget FROM \"{role}\""),
            )
            .await;
        }
    }
    checked(directory.check_budget_role().await);
    checked(membership.check_budget_role().await);
    assert_eq!(
        PgWorkspaceDirectory::new(owner.clone()).check_role().await,
        Err(DirectoryError::Configuration)
    );
    assert_eq!(
        PgWorkspaceDirectory::new(web_pool.clone())
            .check_role()
            .await,
        Err(DirectoryError::Configuration)
    );
    assert_eq!(
        PgBrowserSessions::new(directory_pool.clone())
            .check_role()
            .await,
        Err(AuthError::Configuration)
    );
    assert_eq!(
        PgMembershipSync::new(directory_pool.clone())
            .check_role()
            .await,
        Err(MembershipSyncError::Configuration)
    );
    for query in [
        "UPDATE messages SET body_text=NULL WHERE false",
        "UPDATE collection_targets SET enabled=true WHERE false",
        "UPDATE principals SET status='enabled' WHERE false",
        "UPDATE slack_identity_links SET verified_at=clock_timestamp() WHERE false",
        "UPDATE browser_login_policies SET enabled=true WHERE false",
        "INSERT INTO sessions(id,principal_id,token_digest,expires_at) SELECT id,id,''::bytea,clock_timestamp() FROM principals WHERE false",
        "DELETE FROM workspace_directory_accounts WHERE false",
        "DELETE FROM workspace_directory_schedule WHERE false",
        "UPDATE workspace_directory_schedule SET source_team_id=source_team_id WHERE false",
        "UPDATE workspaces SET slack_team_id=slack_team_id WHERE false",
        "UPDATE workspace_directory_targets SET source_channel_id=source_channel_id WHERE false",
        "DELETE FROM workspace_directory_targets WHERE false",
        "UPDATE slack_method_budget SET source_team_id=source_team_id WHERE false",
        "UPDATE slack_method_budget SET workspace_id=workspace_id WHERE false",
        "DELETE FROM slack_method_budget WHERE false",
    ] {
        assert!(sqlx::query(query).execute(&directory_pool).await.is_err());
    }
    sql(
        &owner,
        &format!(
            "GRANT UPDATE(body_text) ON messages TO \"{}\"",
            cfg.directory_user
        ),
    )
    .await;
    assert_eq!(
        directory.check_role().await,
        Err(DirectoryError::Configuration)
    );
    sql(
        &owner,
        &format!(
            "REVOKE UPDATE(body_text) ON messages FROM \"{}\"",
            cfg.directory_user
        ),
    )
    .await;
    sql(
        &owner,
        &format!(
            "GRANT EXECUTE ON FUNCTION browser_admission_lock() TO \"{}\"",
            cfg.directory_user
        ),
    )
    .await;
    assert_eq!(
        directory.check_role().await,
        Err(DirectoryError::Configuration)
    );
    sql(
        &owner,
        &format!(
            "REVOKE EXECUTE ON FUNCTION browser_admission_lock() FROM \"{}\"",
            cfg.directory_user
        ),
    )
    .await;
    checked(directory.check_role().await);

    collector_readiness::acceptance(&owner, &cfg).await;

    let scope = seed_target(&owner, "DIRECTORY").await;
    let existing = seed_identity(&owner, &scope, "UOWNER").await;
    let disabled = seed_identity(&owner, &scope, "UDISABLED").await;
    let denied = seed_identity(&owner, &scope, "UPOLICY").await;
    let removed = seed_identity(&owner, &scope, "UREMOVED").await;
    checked(
        sqlx::query("UPDATE principals SET status='disabled' WHERE id=$1")
            .bind(disabled.principal_id)
            .execute(&owner)
            .await,
    );
    checked(
        sqlx::query(
            "UPDATE browser_login_policies SET enabled=false WHERE slack_identity_link_id=$1",
        )
        .bind(denied.identity_link_id)
        .execute(&owner)
        .await,
    );
    checked(
        sqlx::query("DELETE FROM browser_login_policies WHERE slack_identity_link_id=$1")
            .bind(removed.identity_link_id)
            .execute(&owner)
            .await,
    );
    let old_scope = MembershipScope {
        workspace_id: scope.workspace_id,
        channel_id: scope.channel_id,
        slack_team_id: scope.team_id.clone(),
        slack_channel_id: scope.channel_slack_id.clone(),
        viewers: vec![existing.clone()],
    };
    checked(
        PgMembershipSync::new(owner.clone())
            .configure(&old_scope, 600, 120)
            .await,
    );
    checked(sqlx::query("INSERT INTO memberships(workspace_id,channel_id,slack_user_id,state,checked_at,fresh_until,generation,source)
        VALUES($1,$2,'UOWNER','active',clock_timestamp(),clock_timestamp()+interval '600 seconds',7,'slack-membership-sync-v1')")
        .bind(scope.workspace_id).bind(scope.channel_id).execute(&owner).await);
    checked(sqlx::query("UPDATE membership_sync_state SET blocked=true,next_attempt_at=clock_timestamp()+interval '300 seconds',
        failure_count=2,last_failure_code='rate_limited',last_failure_at=clock_timestamp() WHERE workspace_id=$1")
        .bind(scope.workspace_id).execute(&owner).await);
    let original = preserved_identity(&owner, &scope, &existing).await;
    let before = sync_state(&owner, &scope).await;
    let old_session = session(&owner, &scope, "UOWNER").await;
    checked(web.authenticate(&old_session).await);
    let users = ["UOWNER", "UNEW", "UDISABLED", "UPOLICY", "UREMOVED"];
    let first = snapshot(&owner, &scope, &users).await;
    let report = checked(directory.reconcile(&first, 900, 300).await);
    assert_eq!(
        (report.registered, report.eligible, report.inactive),
        (1, 2, 3)
    );
    assert!(report.membership_changed);
    assert_eq!(
        original,
        preserved_identity(&owner, &scope, &existing).await
    );
    assert!(
        sqlx::query(
            "UPDATE workspace_directory_accounts SET principal_id=$1
        WHERE workspace_id=$2 AND slack_user_id='UOWNER'"
        )
        .bind(Uuid::new_v4())
        .bind(scope.workspace_id)
        .execute(&directory_pool)
        .await
        .is_err()
    );
    let after = sync_state(&owner, &scope).await;
    for key in [
        "blocked",
        "next_attempt_at",
        "failure_count",
        "last_failure_code",
        "last_failure_at",
    ] {
        assert_eq!(before[key], after[key]);
    }
    checked(web.authenticate(&old_session).await);
    let new_session = session(&owner, &scope, "UNEW").await;
    checked(web.authenticate(&new_session).await);
    let current =
        checked(membership.load_directory_scope(&scope).await).expect("current directory scope");
    assert_eq!(current.viewers.len(), 2);
    assert_ne!(
        current.viewers[0].principal_id,
        current.viewers[1].principal_id
    );
    let second = snapshot(&owner, &scope, &users).await;
    let report = checked(directory.reconcile(&second, 900, 300).await);
    assert_eq!(report.registered, 0);
    assert!(!report.membership_changed);
    assert_eq!(after, sync_state(&owner, &scope).await);
    let generation: i64 = checked(
        sqlx::query_scalar(
            "SELECT generation FROM memberships
        WHERE workspace_id=$1 AND channel_id=$2 AND slack_user_id='UOWNER'",
        )
        .bind(scope.workspace_id)
        .bind(scope.channel_id)
        .fetch_one(&owner)
        .await,
    );
    assert_eq!(generation, 7);
    assert_eq!(
        directory.reconcile(&first, 900, 300).await,
        Err(DirectoryError::Rejected)
    );
    checked(web.authenticate(&old_session).await);

    // A removed viewer retires an in-flight claim, preserves 429 scheduling and
    // revokes that viewer even if the general collector resets user.deleted.
    checked(sqlx::query("UPDATE membership_sync_state SET blocked=false,next_attempt_at=clock_timestamp() WHERE workspace_id=$1")
        .bind(scope.workspace_id).execute(&owner).await);
    let attempt = checked(membership.begin(&current).await);
    let proof = checked(CompleteMembershipSnapshot::new(
        &attempt,
        BTreeSet::new(),
        1,
    ));
    let no_new = snapshot(
        &owner,
        &scope,
        &["UOWNER", "UDISABLED", "UPOLICY", "UREMOVED"],
    )
    .await;
    checked(directory.reconcile(&no_new, 900, 300).await);
    assert_eq!(
        membership.commit(&attempt, &proof).await,
        Err(MembershipSyncError::StaleAttempt)
    );
    assert!(matches!(
        web.authenticate(&new_session).await,
        Err(AuthError::Rejected)
    ));
    checked(
        sqlx::query("UPDATE slack_users SET deleted=false WHERE workspace_id=$1")
            .bind(scope.workspace_id)
            .execute(&owner)
            .await,
    );
    assert!(matches!(
        web.authenticate(&new_session).await,
        Err(AuthError::Rejected)
    ));
    let returned = snapshot(&owner, &scope, &users).await;
    checked(directory.reconcile(&returned, 900, 300).await);
    assert!(matches!(
        web.authenticate(&new_session).await,
        Err(AuthError::Rejected)
    ));
    let fresh_session = session(&owner, &scope, "UNEW").await;
    checked(web.authenticate(&fresh_session).await);

    // Model a durable gap without sleeping: both evidence horizons are expired.
    checked(sqlx::query("UPDATE workspace_directory_accounts SET observed_at=clock_timestamp()-interval '1000 seconds',
        fresh_until=clock_timestamp()-interval '100 seconds' WHERE workspace_id=$1")
        .bind(scope.workspace_id).execute(&owner).await);
    checked(sqlx::query("UPDATE workspace_directory_state SET observed_at=statement_timestamp()-interval '1000 seconds',
        fresh_until=statement_timestamp()-interval '1000 seconds'+freshness_seconds*interval '1 second' WHERE workspace_id=$1")
        .bind(scope.workspace_id).execute(&owner).await);
    assert!(matches!(
        web.authenticate(&fresh_session).await,
        Err(AuthError::Rejected)
    ));
    assert!(checked(membership.load_directory_scope(&scope).await).is_none());
    let gap_return = snapshot(&owner, &scope, &users).await;
    checked(directory.reconcile(&gap_return, 900, 300).await);
    assert!(matches!(
        web.authenticate(&fresh_session).await,
        Err(AuthError::Rejected)
    ));
    assert!(matches!(
        web.authenticate(&old_session).await,
        Err(AuthError::Rejected)
    ));
    let revoked: bool = checked(
        sqlx::query_scalar("SELECT revoked_at IS NOT NULL FROM sessions WHERE token_digest=$1")
            .bind(fresh_session.as_slice())
            .fetch_one(&owner)
            .await,
    );
    assert!(revoked);
    checked(
        sqlx::query("UPDATE sessions SET revoked_at=NULL WHERE token_digest=$1")
            .bind(fresh_session.as_slice())
            .execute(&web_pool)
            .await,
    );
    assert!(matches!(
        web.authenticate(&fresh_session).await,
        Err(AuthError::Rejected)
    ));

    // Declared nonpersonal/deleted observations revoke even when slack_users
    // remains apparently active. Returning cannot revive the old session.
    let declared_session = session(&owner, &scope, "UNEW").await;
    let now: DateTime<Utc> = checked(
        sqlx::query_scalar("SELECT clock_timestamp()")
            .fetch_one(&owner)
            .await,
    );
    let declared = checked(DirectorySnapshot::new(
        scope.clone(),
        vec![
            DirectoryMember {
                user_id: "UOWNER".into(),
                display_name: String::new(),
                eligible: true,
                deleted: false,
                bot_id: None,
            },
            DirectoryMember {
                user_id: "UNEW".into(),
                display_name: String::new(),
                eligible: false,
                deleted: true,
                bot_id: None,
            },
        ],
        now,
        1,
    ));
    checked(directory.reconcile(&declared, 900, 300).await);
    assert!(matches!(
        web.authenticate(&declared_session).await,
        Err(AuthError::Rejected)
    ));

    // Zero is automatic disable; return resumes only its own exact revision.
    let empty = snapshot(&owner, &scope, &[]).await;
    checked(directory.reconcile(&empty, 900, 300).await);
    assert!(checked(membership.load_directory_scope(&scope).await).is_none());
    let restored = snapshot(&owner, &scope, &users).await;
    checked(directory.reconcile(&restored, 900, 300).await);
    let restored_scope =
        checked(membership.load_directory_scope(&scope).await).expect("automatic scope return");
    checked(
        PgMembershipSync::new(owner.clone())
            .disable(&restored_scope)
            .await,
    );
    let stopped = snapshot(&owner, &scope, &["UOWNER"]).await;
    checked(directory.reconcile(&stopped, 900, 300).await);
    assert!(checked(membership.load_directory_scope(&scope).await).is_none());
    let disabled_status: String = checked(
        sqlx::query_scalar("SELECT status FROM principals WHERE id=$1")
            .bind(disabled.principal_id)
            .fetch_one(&owner)
            .await,
    );
    assert_eq!(disabled_status, "disabled");
    let deleted_policy: bool = checked(
        sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM browser_login_policies WHERE slack_identity_link_id=$1)",
        )
        .bind(removed.identity_link_id)
        .fetch_one(&owner)
        .await,
    );
    assert!(!deleted_policy);
    let enabled_policy: bool = checked(
        sqlx::query_scalar(
            "SELECT enabled FROM browser_login_policies WHERE slack_identity_link_id=$1",
        )
        .bind(denied.identity_link_id)
        .fetch_one(&owner)
        .await,
    );
    assert!(!enabled_policy);

    // Deleting a registered link must not produce a new principal/policy on the
    // next observation. A replacement tuple binding is rejected by the ledger.
    let binding_scope = seed_target(&owner, "BINDING").await;
    let binding_snapshot = snapshot(&owner, &binding_scope, &["UBOUND"]).await;
    checked(directory.reconcile(&binding_snapshot, 900, 300).await);
    let bound_scope =
        checked(membership.load_directory_scope(&binding_scope).await).expect("bound scope");
    let bound = &bound_scope.viewers[0];
    checked(
        sqlx::query("DELETE FROM slack_identity_links WHERE id=$1")
            .bind(bound.identity_link_id)
            .execute(&owner)
            .await,
    );
    let unlinked = snapshot(&owner, &binding_scope, &["UBOUND"]).await;
    let report = checked(directory.reconcile(&unlinked, 900, 300).await);
    assert_eq!((report.registered, report.eligible), (0, 0));
    let replacement = Uuid::new_v4();
    checked(sqlx::query("INSERT INTO slack_identity_links(id,principal_id,workspace_id,slack_user_id,verified_at)
        VALUES($1,$2,$3,'UBOUND',clock_timestamp())")
        .bind(replacement).bind(bound.principal_id).bind(binding_scope.workspace_id).execute(&owner).await);
    checked(
        sqlx::query(
            "INSERT INTO browser_login_policies(slack_identity_link_id,enabled) VALUES($1,true)",
        )
        .bind(replacement)
        .execute(&owner)
        .await,
    );
    let rebound = snapshot(&owner, &binding_scope, &["UBOUND"]).await;
    let report = checked(directory.reconcile(&rebound, 900, 300).await);
    assert_eq!((report.registered, report.eligible), (0, 0));
    let rebound_session = session(&owner, &binding_scope, "UBOUND").await;
    assert!(matches!(
        web.authenticate(&rebound_session).await,
        Err(AuthError::Rejected)
    ));

    // Repeated SQL administrator disable also overrides a zero-viewer marker.
    let stopped_scope: MembershipScope = checked(serde_json::from_value(
        sync_state(&owner, &scope).await["scope_json"].clone(),
    ));
    checked(
        PgMembershipSync::new(owner.clone())
            .configure(&stopped_scope, 600, 120)
            .await,
    );
    let zero_again = snapshot(&owner, &scope, &[]).await;
    checked(directory.reconcile(&zero_again, 900, 300).await);
    checked(
        sqlx::query("UPDATE membership_sync_state SET enabled=false WHERE workspace_id=$1")
            .bind(scope.workspace_id)
            .execute(&owner)
            .await,
    );
    let after_admin = snapshot(&owner, &scope, &users).await;
    checked(directory.reconcile(&after_admin, 900, 300).await);
    assert!(checked(membership.load_directory_scope(&scope).await).is_none());
    let before_stop = session(&owner, &scope, "UOWNER").await;
    checked(web.authenticate(&before_stop).await);
    checked(
        sqlx::query("UPDATE workspace_directory_state SET enabled=false WHERE workspace_id=$1")
            .bind(scope.workspace_id)
            .execute(&owner)
            .await,
    );
    assert!(matches!(
        web.authenticate(&before_stop).await,
        Err(AuthError::Rejected)
    ));
    let while_stopped = snapshot(&owner, &scope, &users).await;
    assert_eq!(
        directory.reconcile(&while_stopped, 900, 300).await,
        Err(DirectoryError::Rejected)
    );
    checked(
        sqlx::query("UPDATE workspace_directory_state SET enabled=true WHERE workspace_id=$1")
            .bind(scope.workspace_id)
            .execute(&owner)
            .await,
    );
    assert!(matches!(
        web.authenticate(&before_stop).await,
        Err(AuthError::Rejected)
    ));

    // Wrong target and foreign membership rows reject atomically, before account
    // creation; no implicit collection enabling or cross-workspace adoption.
    let foreign_scope = seed_target(&owner, "FOREIGN").await;
    let foreign_user = seed_identity(&owner, &foreign_scope, "UFOREIGN").await;
    checked(sqlx::query("INSERT INTO memberships(workspace_id,channel_id,slack_user_id,state,checked_at,fresh_until,source)
        VALUES($1,$2,$3,'active',clock_timestamp(),clock_timestamp()+interval '600 seconds','legacy')")
        .bind(foreign_scope.workspace_id).bind(foreign_scope.channel_id).bind(&foreign_user.slack_user_id).execute(&owner).await);
    let foreign = snapshot(&owner, &foreign_scope, &["UFOREIGN", "UNEW"]).await;
    assert_eq!(
        directory.reconcile(&foreign, 900, 300).await,
        Err(DirectoryError::Rejected)
    );
    let absent: bool = checked(
        sqlx::query_scalar(
            "SELECT NOT EXISTS(SELECT 1 FROM workspace_directory_state WHERE workspace_id=$1)",
        )
        .bind(foreign_scope.workspace_id)
        .fetch_one(&owner)
        .await,
    );
    assert!(absent);
    let no_collection = seed_target(&owner, "NOCOLLECTION").await;
    checked(
        sqlx::query("UPDATE collection_targets SET enabled=false WHERE workspace_id=$1")
            .bind(no_collection.workspace_id)
            .execute(&owner)
            .await,
    );
    let no_collection_snapshot = snapshot(&owner, &no_collection, &["UNEW"]).await;
    assert_eq!(
        directory.reconcile(&no_collection_snapshot, 900, 300).await,
        Err(DirectoryError::Rejected)
    );
    let mut wrong = scope.clone();
    wrong.channel_id = foreign_scope.channel_id;
    let wrong_snapshot = snapshot(&owner, &wrong, &["UNEW"]).await;
    assert_eq!(
        directory.reconcile(&wrong_snapshot, 900, 300).await,
        Err(DirectoryError::Rejected)
    );
    let expired = checked(DirectorySnapshot::new(
        scope.clone(),
        vec![],
        Utc::now() - TimeDelta::seconds(1000),
        1,
    ));
    assert_eq!(
        directory.reconcile(&expired, 900, 300).await,
        Err(DirectoryError::Rejected)
    );

    dynamic_membership::acceptance(&owner, &directory, &membership).await;
    workspace_targets::acceptance(&owner, &directory, &membership, &web, &web_pool).await;
    directory_account_evidence::acceptance(&owner, &directory, &membership).await;
    directory_account_evidence::long_window(&owner, &directory, &membership).await;
    durable_schedule::acceptance(&owner, &directory_pool, &membership).await;
    signed_oidc::acceptance(&owner, &directory, &membership, &web_pool).await;
    checked(directory.check_role().await);
    checked(membership.check_role().await);
    checked(web.check_role().await);
    admission.after_migrations(&owner, &cfg.owner_user).await;
    for pool in [&directory_pool, &membership_pool, &web_pool, &owner] {
        checked(tokio::time::timeout(Duration::from_secs(2), pool.close()).await);
    }
}

#[tokio::test]
#[ignore = "requires fresh parent-provisioned PG17/TDE directory fixture; --test-threads=1"]
async fn directory_registration_freshness_revocation_and_role_boundaries() {
    checked(tokio::time::timeout(Duration::from_secs(180), acceptance()).await);
}

/// Exercise the real 0015 -> 0016 SQL against old ledgers. All synthetic rows
/// and the provisional 0016 DDL roll back; the normal migrator then applies the
/// forward migrations and leaves the existing fresh-fixture tests intact.
mod migration_adoption {
    use super::*;
    use sqlx::{Postgres, Transaction};

    async fn retained(tx: &mut Transaction<'_, Postgres>) -> Value {
        checked(sqlx::query_scalar("SELECT jsonb_build_object(
            'workspaces',(SELECT jsonb_agg(to_jsonb(w) ORDER BY id) FROM workspaces w),
            'directory',(SELECT jsonb_agg(to_jsonb(d)-ARRAY['revision','account_evidence_complete','account_evidence_digest'] ORDER BY workspace_id) FROM workspace_directory_state d),
            'schedule',(SELECT jsonb_agg(to_jsonb(d) ORDER BY workspace_id) FROM workspace_directory_schedule d),
            'sync',(SELECT jsonb_agg(to_jsonb(s) ORDER BY workspace_id) FROM membership_sync_state s WHERE source_team_id<>'TADOPT3'),
            'accounts',(SELECT jsonb_agg(to_jsonb(a)-ARRAY['account_kind','directory_revision'] ORDER BY workspace_id,slack_user_id) FROM workspace_directory_accounts a),
            'principals',(SELECT jsonb_agg(to_jsonb(p) ORDER BY id) FROM principals p),
            'users',(SELECT jsonb_agg(to_jsonb(u) ORDER BY workspace_id) FROM slack_users u),
            'links',(SELECT jsonb_agg(to_jsonb(l) ORDER BY id) FROM slack_identity_links l),
            'policies',(SELECT jsonb_agg(to_jsonb(p) ORDER BY slack_identity_link_id) FROM browser_login_policies p),
            'sessions',(SELECT jsonb_agg(to_jsonb(s) ORDER BY id) FROM sessions s))")
            .fetch_one(&mut **tx).await)
    }

    pub(super) async fn acceptance(owner: &PgPool) {
        let mut old = sqlx::migrate!("../../migrations");
        old.migrations =
            std::borrow::Cow::Owned(old.iter().filter(|m| m.version <= 15).cloned().collect());
        checked(old.run(owner).await);
        let mut tx = checked(owner.begin().await);
        checked(
            sqlx::query("SET TRANSACTION ISOLATION LEVEL READ COMMITTED")
                .execute(&mut *tx)
                .await,
        );
        let mut bindings = Vec::new();
        for index in 0..4 {
            let target = DirectoryScope {
                workspace_id: Uuid::new_v4(),
                channel_id: Uuid::new_v4(),
                team_id: format!("TADOPT{index}"),
                channel_slack_id: format!("CADOPT{index}"),
            };
            checked(sqlx::query("INSERT INTO workspaces(id,slack_team_id,display_name) VALUES($1,$2,'old-label')")
                .bind(target.workspace_id).bind(&target.team_id).execute(&mut *tx).await);
            checked(
                sqlx::query(
                    "INSERT INTO channels(id,workspace_id,slack_channel_id,name,kind,collected)
                VALUES($1,$2,$3,'old-channel','public',true)",
                )
                .bind(target.channel_id)
                .bind(target.workspace_id)
                .bind(&target.channel_slack_id)
                .execute(&mut *tx)
                .await,
            );
            checked(
                sqlx::query(
                    "INSERT INTO collection_targets(workspace_id,channel_id,enabled,approved_scope)
                VALUES($1,$2,$3,'messages')",
                )
                .bind(target.workspace_id)
                .bind(target.channel_id)
                .bind(index != 3)
                .execute(&mut *tx)
                .await,
            );
            checked(
                sqlx::query(
                    "INSERT INTO workspace_directory_schedule
                (workspace_id,channel_id,source_team_id,source_channel_id,next_attempt_at,blocked)
                VALUES($1,$2,$3,$4,clock_timestamp()+interval '1 hour',true)",
                )
                .bind(target.workspace_id)
                .bind(target.channel_id)
                .bind(&target.team_id)
                .bind(&target.channel_slack_id)
                .execute(&mut *tx)
                .await,
            );
            let revision = Uuid::new_v4();
            if index != 2 {
                let scope = MembershipScope {
                    workspace_id: target.workspace_id,
                    channel_id: target.channel_id,
                    slack_team_id: target.team_id.clone(),
                    slack_channel_id: target.channel_slack_id.clone(),
                    viewers: vec![MembershipViewer {
                        principal_id: Uuid::new_v4(),
                        identity_link_id: Uuid::new_v4(),
                        slack_user_id: "UADOPT".into(),
                    }],
                };
                let viewer = &scope.viewers[0];
                checked(sqlx::query("INSERT INTO principals(id,display_name) VALUES($1,'existing-person-label')")
                    .bind(viewer.principal_id).execute(&mut *tx).await);
                checked(sqlx::query("INSERT INTO slack_users(workspace_id,slack_user_id,display_name) VALUES($1,'UADOPT','existing-user-label')")
                    .bind(target.workspace_id).execute(&mut *tx).await);
                checked(sqlx::query("INSERT INTO slack_identity_links(id,principal_id,workspace_id,slack_user_id,verified_at)
                    VALUES($1,$2,$3,'UADOPT',clock_timestamp()-interval '1 day')")
                    .bind(viewer.identity_link_id).bind(viewer.principal_id).bind(target.workspace_id).execute(&mut *tx).await);
                checked(sqlx::query("INSERT INTO browser_login_policies(slack_identity_link_id,enabled) VALUES($1,true)")
                    .bind(viewer.identity_link_id).execute(&mut *tx).await);
                checked(sqlx::query("INSERT INTO workspace_directory_accounts
                    (workspace_id,slack_user_id,source_team_id,identity_link_id,principal_id,eligible,observed_at,fresh_until)
                    VALUES($1,'UADOPT',$2,$3,$4,$5,statement_timestamp()-interval '10 seconds',statement_timestamp()+interval '890 seconds')")
                    .bind(target.workspace_id).bind(&target.team_id).bind(viewer.identity_link_id).bind(viewer.principal_id)
                    .bind(index == 3).execute(&mut *tx).await);
                checked(
                    sqlx::query(
                        "INSERT INTO sessions(id,principal_id,token_digest,expires_at,
                    slack_identity_link_id,browser_workspace_id,browser_generation)
                    SELECT $1,$2,$3,clock_timestamp()+interval '1 hour',$4,$5,generation
                    FROM browser_login_policies WHERE slack_identity_link_id=$4",
                    )
                    .bind(Uuid::new_v4())
                    .bind(viewer.principal_id)
                    .bind(vec![42_u8 + index as u8; 32])
                    .bind(viewer.identity_link_id)
                    .bind(target.workspace_id)
                    .execute(&mut *tx)
                    .await,
                );
                checked(sqlx::query("INSERT INTO membership_sync_state
                    (workspace_id,channel_id,source_team_id,source_channel_id,scope_json,scope_digest,
                     revision,enabled,freshness_seconds,interval_seconds,fence,next_attempt_at,blocked)
                    VALUES($1,$2,$3,$4,$5,$6,$7,$8,600,120,9,clock_timestamp()+interval '2 hours',true)")
                    .bind(target.workspace_id).bind(target.channel_id).bind(&target.team_id).bind(&target.channel_slack_id)
                    .bind(checked(serde_json::to_value(&scope))).bind(checked(scope.fingerprint()).as_slice())
                    .bind(revision).bind(index == 3).execute(&mut *tx).await);
                // A matching automatic zero-viewer revision is adopted; a stale
                // marker superseded by a manual stop must not become resumable.
                let marker = if index == 0 { revision } else { Uuid::new_v4() };
                checked(sqlx::query("INSERT INTO workspace_directory_state
                    (workspace_id,channel_id,source_team_id,source_channel_id,active,observed_at,
                     fresh_until,freshness_seconds,interval_seconds,membership_auto_disabled_revision)
                    VALUES($1,$2,$3,$4,false,statement_timestamp()-interval '10 seconds',
                     statement_timestamp()+interval '890 seconds',900,300,$5)")
                    .bind(target.workspace_id).bind(target.channel_id).bind(&target.team_id)
                    .bind(&target.channel_slack_id).bind(marker).execute(&mut *tx).await);
            }
            bindings.push((target, revision));
        }
        let before = retained(&mut tx).await;
        checked(
            sqlx::raw_sql(include_str!(
                "../../../migrations/0016_workspace_directory_targets.sql"
            ))
            .execute(&mut *tx)
            .await,
        );
        assert_eq!(retained(&mut tx).await, before);
        let unverified: bool = checked(sqlx::query_scalar("SELECT bool_and(NOT account_evidence_complete AND account_evidence_digest IS NULL) FROM workspace_directory_state")
            .fetch_one(&mut *tx).await);
        assert!(
            unverified,
            "legacy adoption must require new complete attribute acquisition"
        );
        for (index, (target, revision)) in bindings.iter().enumerate() {
            let actual: (String, String, bool, Option<Uuid>) = checked(sqlx::query_as(
                "SELECT source_team_id,source_channel_id,enabled,membership_auto_disabled_revision
                 FROM workspace_directory_targets WHERE workspace_id=$1 AND channel_id=$2")
                .bind(target.workspace_id).bind(target.channel_id).fetch_one(&mut *tx).await);
            assert_eq!(actual.0, target.team_id);
            assert_eq!(actual.1, target.channel_slack_id);
            assert_eq!(actual.2, index != 3);
            assert_eq!(actual.3, if index == 0 { Some(*revision) } else { None });
            if index == 3 {
                let stopped: (bool, i64, Uuid) = checked(sqlx::query_as("SELECT enabled,fence,revision FROM membership_sync_state WHERE workspace_id=$1 AND channel_id=$2")
                    .bind(target.workspace_id).bind(target.channel_id).fetch_one(&mut *tx).await);
                assert!(!stopped.0);
                assert_eq!(stopped.1, 10);
                assert_ne!(stopped.2, *revision);
            }
        }
        checked(tx.rollback().await);
    }
}

/// The exact production metadata query after forward migrations, with an effective
/// nonowner role. All rows and the temporary SELECT grant roll back before the
/// existing directory scenarios; each denial also rolls back trigger effects.
mod collector_readiness {
    use super::*;
    use slacklogger::production_readiness::{
        MetadataScope, collector_metadata_ready, strict_metadata_ready,
    };
    use sqlx::{PgConnection, Postgres, Transaction};

    async fn statement(connection: &mut PgConnection, text: &str) {
        checked(sqlx::query(text).execute(connection).await);
    }

    async fn assert_ready(
        connection: &mut PgConnection,
        cfg: &Fixture,
        scope: &MetadataScope<'_>,
        expected: (bool, bool),
        case: &str,
    ) {
        // fixture() restricts this identifier to a fixed prefix and digits.
        statement(connection, &format!("SET LOCAL ROLE \"{}\"", cfg.web_user)).await;
        let restricted: bool = checked(
            sqlx::query_scalar(
                "SELECT current_user::text=$1 AND NOT pg_has_role(current_user,$2,'MEMBER')
             AND NOT EXISTS (SELECT 1 FROM pg_roles r WHERE
                 (r.rolsuper OR r.rolbypassrls OR r.rolcreaterole OR r.rolcreatedb)
                 AND pg_has_role(current_user,r.rolname,'MEMBER'))",
            )
            .bind(&cfg.web_user)
            .bind(&cfg.owner_user)
            .fetch_one(&mut *connection)
            .await,
        );
        assert!(restricted, "readiness must run as restricted nonowner");
        let collector = checked(collector_metadata_ready(&mut *connection, scope).await);
        let strict = checked(strict_metadata_ready(&mut *connection, scope).await);
        statement(connection, "RESET ROLE").await;
        assert_eq!((collector, strict), expected, "{case}");
    }

    async fn register(
        tx: &mut Transaction<'_, Postgres>,
        scope: &MetadataScope<'_>,
        principal: Uuid,
        user: &str,
    ) {
        // The same enabled principal, verified tuple and enabled policy that
        // directory reconcile inserts; registration is not an archive grant.
        checked(
            sqlx::query("INSERT INTO principals(id,display_name) VALUES($1,'synthetic-readiness')")
                .bind(principal)
                .execute(&mut **tx)
                .await,
        );
        checked(
            sqlx::query("INSERT INTO slack_users(workspace_id,slack_user_id) VALUES($1,$2)")
                .bind(scope.workspace_id)
                .bind(user)
                .execute(&mut **tx)
                .await,
        );
        let link = Uuid::new_v4();
        checked(sqlx::query("INSERT INTO slack_identity_links(id,principal_id,workspace_id,slack_user_id,verified_at)
            VALUES($1,$2,$3,$4,clock_timestamp())")
            .bind(link).bind(principal).bind(scope.workspace_id).bind(user).execute(&mut **tx).await);
        checked(sqlx::query("INSERT INTO browser_login_policies(slack_identity_link_id,enabled) VALUES($1,true)")
            .bind(link).execute(&mut **tx).await);
        checked(sqlx::query("INSERT INTO workspace_directory_accounts
            (workspace_id,slack_user_id,source_team_id,identity_link_id,principal_id,eligible,observed_at,fresh_until)
            VALUES($1,$2,$3,$4,$5,true,statement_timestamp(),statement_timestamp()+interval '900 seconds')")
            .bind(scope.workspace_id).bind(user).bind(scope.team_id).bind(link).bind(principal)
            .execute(&mut **tx).await);
    }

    async fn browser_session(connection: &mut PgConnection, principal: Uuid) {
        // Synthetic provenance only, as in the outer session() helper. This is
        // an actual browser-shaped session row, not an OIDC issuance test.
        let digest = checked(session_digest(&new_session_secret()));
        let result = checked(sqlx::query("INSERT INTO sessions
            (id,principal_id,token_digest,expires_at,slack_identity_link_id,browser_workspace_id,browser_generation)
            SELECT $1,l.principal_id,$2,clock_timestamp()+interval '1 hour',l.id,l.workspace_id,p.generation
            FROM slack_identity_links l JOIN browser_login_policies p ON p.slack_identity_link_id=l.id
            WHERE l.principal_id=$3")
            .bind(Uuid::new_v4()).bind(digest.as_slice()).bind(principal).execute(connection).await);
        assert_eq!(result.rows_affected(), 1);
    }

    pub(super) async fn acceptance(owner: &PgPool, cfg: &Fixture) {
        let empty: bool = checked(sqlx::query_scalar(
            "SELECT NOT EXISTS (SELECT 1 FROM principals) AND NOT EXISTS (SELECT 1 FROM workspaces)",
        ).fetch_one(owner).await);
        assert!(
            empty,
            "collector metadata regression requires fresh directory fixture"
        );
        let mut tx = checked(owner.begin().await);
        statement(
            &mut tx,
            &format!("GRANT SELECT ON channel_grants TO \"{}\"", cfg.web_user),
        )
        .await;
        let scope = MetadataScope {
            principal_id: Uuid::new_v4(),
            workspace_id: Uuid::new_v4(),
            channel_id: Uuid::new_v4(),
            team_id: "TREADINESS",
            slack_channel_id: "CREADINESS",
            viewer: "UREADOWNER",
        };
        checked(
            sqlx::query("INSERT INTO workspaces(id,slack_team_id) VALUES($1,$2)")
                .bind(scope.workspace_id)
                .bind(scope.team_id)
                .execute(&mut *tx)
                .await,
        );
        checked(
            sqlx::query(
                "INSERT INTO channels(id,workspace_id,slack_channel_id,name,kind,collected)
            VALUES($1,$2,$3,'synthetic-readiness','public',true)",
            )
            .bind(scope.channel_id)
            .bind(scope.workspace_id)
            .bind(scope.slack_channel_id)
            .execute(&mut *tx)
            .await,
        );
        checked(
            sqlx::query(
                "INSERT INTO collection_targets(workspace_id,channel_id,enabled,approved_scope)
            VALUES($1,$2,true,'messages')",
            )
            .bind(scope.workspace_id)
            .bind(scope.channel_id)
            .execute(&mut *tx)
            .await,
        );
        checked(sqlx::query("INSERT INTO workspace_directory_state
            (workspace_id,channel_id,source_team_id,source_channel_id,active,observed_at,fresh_until,freshness_seconds,interval_seconds)
            VALUES($1,$2,$3,$4,true,statement_timestamp(),statement_timestamp()+interval '900 seconds',900,300)")
            .bind(scope.workspace_id).bind(scope.channel_id).bind(scope.team_id).bind(scope.slack_channel_id)
            .execute(&mut *tx).await);
        register(&mut tx, &scope, scope.principal_id, scope.viewer).await;
        checked(sqlx::query("INSERT INTO memberships(workspace_id,channel_id,slack_user_id,state,checked_at,fresh_until,source)
            VALUES($1,$2,$3,'active',statement_timestamp(),statement_timestamp()+interval '600 seconds','slack-membership-sync-v1')")
            .bind(scope.workspace_id).bind(scope.channel_id).bind(scope.viewer).execute(&mut *tx).await);
        checked(
            sqlx::query("INSERT INTO channel_grants(principal_id,channel_id) VALUES($1,$2)")
                .bind(scope.principal_id)
                .bind(scope.channel_id)
                .execute(&mut *tx)
                .await,
        );
        browser_session(&mut tx, scope.principal_id).await;
        assert_ready(&mut tx, cfg, &scope, (true, true), "one registered viewer").await;

        let second = Uuid::new_v4();
        register(&mut tx, &scope, second, "UREADSECOND").await;
        checked(sqlx::query("INSERT INTO memberships(workspace_id,channel_id,slack_user_id,state,checked_at,fresh_until,source)
            VALUES($1,$2,'UREADSECOND','inactive',statement_timestamp(),statement_timestamp()+interval '600 seconds','slack-membership-sync-v1')")
            .bind(scope.workspace_id).bind(scope.channel_id).execute(&mut *tx).await);
        assert_ready(
            &mut tx,
            cfg,
            &scope,
            (true, false),
            "second registered nonmember",
        )
        .await;
        checked(sqlx::query("UPDATE memberships SET state='active' WHERE workspace_id=$1 AND slack_user_id='UREADSECOND'")
            .bind(scope.workspace_id).execute(&mut *tx).await);
        assert_ready(
            &mut tx,
            cfg,
            &scope,
            (true, false),
            "second registered member",
        )
        .await;

        // Isolate the strict session exclusion from its principal exclusion.
        // A deliberately stale session row is not valid browser authorization.
        statement(&mut tx, "SAVEPOINT session_only").await;
        checked(
            sqlx::query("UPDATE principals SET status='disabled' WHERE id=$1")
                .bind(second)
                .execute(&mut *tx)
                .await,
        );
        assert_ready(
            &mut tx,
            cfg,
            &scope,
            (true, true),
            "disabled second principal without session",
        )
        .await;
        browser_session(&mut tx, second).await;
        assert_ready(
            &mut tx,
            cfg,
            &scope,
            (true, false),
            "strict session exclusion independently",
        )
        .await;
        statement(&mut tx, "ROLLBACK TO SAVEPOINT session_only").await;
        statement(&mut tx, "RELEASE SAVEPOINT session_only").await;
        browser_session(&mut tx, second).await;
        assert_ready(
            &mut tx,
            cfg,
            &scope,
            (true, false),
            "second person's live browser session",
        )
        .await;

        // Uncollected, disabled targets are harmless until explicitly enabled.
        let dormant = Uuid::new_v4();
        checked(
            sqlx::query(
                "INSERT INTO channels(id,workspace_id,slack_channel_id,name,kind,collected)
            VALUES($1,$2,'CDORMANT','synthetic-dormant','public',false)",
            )
            .bind(dormant)
            .bind(scope.workspace_id)
            .execute(&mut *tx)
            .await,
        );
        checked(
            sqlx::query(
                "INSERT INTO collection_targets(workspace_id,channel_id,enabled,approved_scope)
            VALUES($1,$2,false,'messages')",
            )
            .bind(scope.workspace_id)
            .bind(dormant)
            .execute(&mut *tx)
            .await,
        );
        checked(
            sqlx::query(
                "INSERT INTO slack_users(workspace_id,slack_user_id) VALUES($1,'UREADALIAS')",
            )
            .bind(scope.workspace_id)
            .execute(&mut *tx)
            .await,
        );
        assert_ready(&mut tx, cfg, &scope, (true, false), "dormant target").await;

        for (case, mutation, id) in [
            (
                "principal disabled",
                "UPDATE principals SET status='disabled' WHERE id=$1",
                scope.principal_id,
            ),
            (
                "identity tuple mismatch",
                "UPDATE slack_identity_links SET slack_user_id='UREADALIAS' WHERE principal_id=$1",
                scope.principal_id,
            ),
            (
                "additional viewer identity",
                "INSERT INTO slack_identity_links(id,principal_id,workspace_id,slack_user_id,verified_at) SELECT gen_random_uuid(),principal_id,workspace_id,'UREADALIAS',clock_timestamp() FROM slack_identity_links WHERE principal_id=$1",
                scope.principal_id,
            ),
            (
                "viewer deleted",
                "UPDATE slack_users SET deleted=true WHERE workspace_id=$1 AND slack_user_id='UREADOWNER'",
                scope.workspace_id,
            ),
            (
                "viewer bot",
                "UPDATE slack_users SET bot_id='BREADINESS' WHERE workspace_id=$1 AND slack_user_id='UREADOWNER'",
                scope.workspace_id,
            ),
            (
                "membership expired",
                "UPDATE memberships SET fresh_until=clock_timestamp()-interval '1 second' WHERE channel_id=$1 AND slack_user_id='UREADOWNER'",
                scope.channel_id,
            ),
            (
                "membership inactive",
                "UPDATE memberships SET state='inactive' WHERE channel_id=$1 AND slack_user_id='UREADOWNER'",
                scope.channel_id,
            ),
            (
                "grant expired",
                "UPDATE channel_grants SET expires_at=clock_timestamp()-interval '1 second' WHERE principal_id=$1",
                scope.principal_id,
            ),
            (
                "grant absent",
                "DELETE FROM channel_grants WHERE principal_id=$1",
                scope.principal_id,
            ),
            (
                "other principal grant",
                "INSERT INTO channel_grants(principal_id,channel_id) SELECT $1,channel_id FROM memberships WHERE slack_user_id='UREADOWNER'",
                second,
            ),
            (
                "workspace disabled",
                "UPDATE workspaces SET state='disabled' WHERE id=$1",
                scope.workspace_id,
            ),
            (
                "workspace mapping changed",
                "UPDATE workspaces SET slack_team_id='TWRONG' WHERE id=$1",
                scope.workspace_id,
            ),
            (
                "other enabled workspace",
                "INSERT INTO workspaces(id,slack_team_id) VALUES($1,'TOTHERREADINESS')",
                Uuid::new_v4(),
            ),
            (
                "channel mapping changed",
                "UPDATE channels SET slack_channel_id='CWRONG' WHERE id=$1",
                scope.channel_id,
            ),
            (
                "channel kind not admitted",
                "UPDATE channels SET kind='unknown' WHERE id=$1",
                scope.channel_id,
            ),
            (
                "channel archived",
                "UPDATE channels SET archived=true WHERE id=$1",
                scope.channel_id,
            ),
            (
                "channel uncollected",
                "UPDATE channels SET collected=false WHERE id=$1",
                scope.channel_id,
            ),
            (
                "target disabled",
                "UPDATE collection_targets SET enabled=false WHERE channel_id=$1",
                scope.channel_id,
            ),
            (
                "target scope changed",
                "UPDATE collection_targets SET approved_scope='files' WHERE channel_id=$1",
                scope.channel_id,
            ),
            (
                "other collected channel",
                "UPDATE channels SET collected=true WHERE id=$1",
                dormant,
            ),
            (
                "other enabled target",
                "UPDATE collection_targets SET enabled=true WHERE channel_id=$1",
                dormant,
            ),
            (
                "other channel grant",
                "INSERT INTO channel_grants(principal_id,channel_id) SELECT principal_id,$1 FROM memberships JOIN slack_identity_links USING(workspace_id,slack_user_id) WHERE slack_user_id='UREADOWNER'",
                dormant,
            ),
        ] {
            statement(&mut tx, "SAVEPOINT denied_case").await;
            let changed = checked(sqlx::query(mutation).bind(id).execute(&mut *tx).await);
            assert_eq!(changed.rows_affected(), 1, "{case}");
            assert_ready(&mut tx, cfg, &scope, (false, false), case).await;
            statement(&mut tx, "ROLLBACK TO SAVEPOINT denied_case").await;
            statement(&mut tx, "RELEASE SAVEPOINT denied_case").await;
            assert_ready(
                &mut tx,
                cfg,
                &scope,
                (true, false),
                "case rollback restores admission",
            )
            .await;
        }
        checked(tx.rollback().await);
        let restored: bool = checked(sqlx::query_scalar(
            "SELECT NOT EXISTS (SELECT 1 FROM principals) AND NOT EXISTS (SELECT 1 FROM workspaces)
             AND NOT EXISTS (SELECT 1 FROM sessions) AND NOT EXISTS (SELECT 1 FROM workspace_directory_accounts)",
        ).fetch_one(owner).await);
        assert!(
            restored,
            "collector regression must not alter subsequent directory cases"
        );
    }
}

/// Deterministically change admission after begin and before commit. No sleeps,
/// provider requests or concurrent scheduling assumptions are needed for the race.
mod dynamic_membership {
    use super::*;
    use archive_core::membership::MembershipAttempt;

    async fn rows(owner: &PgPool, target: &DirectoryScope) -> Value {
        checked(
            sqlx::query_scalar(
                "SELECT COALESCE(jsonb_agg(to_jsonb(m) ORDER BY slack_user_id),'[]'::jsonb)
             FROM memberships m WHERE workspace_id=$1 AND channel_id=$2",
            )
            .bind(target.workspace_id)
            .bind(target.channel_id)
            .fetch_one(owner)
            .await,
        )
    }

    async fn make_due(owner: &PgPool, target: &DirectoryScope) {
        // Advance only this synthetic target's clock; never clear blocked,
        // enabled, a claim, or a failure to make a recovery assertion pass.
        let updated = checked(sqlx::query(
            "UPDATE membership_sync_state SET next_attempt_at=clock_timestamp()-interval '1 second'
             WHERE workspace_id=$1 AND channel_id=$2 AND run_id IS NULL",
        ).bind(target.workspace_id).bind(target.channel_id).execute(owner).await);
        assert_eq!(updated.rows_affected(), 1);
    }

    fn proof(attempt: &MembershipAttempt) -> CompleteMembershipSnapshot {
        checked(CompleteMembershipSnapshot::new(
            attempt,
            attempt
                .scope
                .viewers
                .iter()
                .map(|v| v.slack_user_id.clone())
                .collect(),
            1,
        ))
    }

    async fn publish(
        owner: &PgPool,
        membership: &PgMembershipSync,
        target: &DirectoryScope,
    ) -> MembershipScope {
        make_due(owner, target).await;
        let scope = checked(membership.load_directory_scope(target).await)
            .expect("dynamic membership scope missing");
        let attempt = checked(membership.begin(&scope).await);
        let summary = checked(membership.commit(&attempt, &proof(&attempt)).await);
        assert_eq!(summary.active as usize, scope.viewers.len());
        assert_eq!(summary.inactive, 0);
        scope
    }

    async fn expire(owner: &PgPool, target: &DirectoryScope) {
        checked(sqlx::query(
            "UPDATE workspace_directory_accounts SET observed_at=statement_timestamp()-interval '1000 seconds',
             fresh_until=statement_timestamp()-interval '100 seconds' WHERE workspace_id=$1",
        ).bind(target.workspace_id).execute(owner).await);
        checked(sqlx::query(
            "UPDATE workspace_directory_state SET observed_at=statement_timestamp()-interval '1000 seconds',
             fresh_until=statement_timestamp()-interval '1000 seconds'+freshness_seconds*interval '1 second'
             WHERE workspace_id=$1",
        ).bind(target.workspace_id).execute(owner).await);
    }

    async fn reject_transient(
        owner: &PgPool,
        membership: &PgMembershipSync,
        target: &DirectoryScope,
        attempt: &MembershipAttempt,
    ) -> Value {
        let before_rows = rows(owner, target).await;
        let before_state = sync_state(owner, target).await;
        let failure = membership
            .commit(attempt, &proof(attempt))
            .await
            .expect_err("changed directory admission was accepted");
        assert_eq!(failure, MembershipSyncError::StaleAttempt);
        assert_eq!(before_rows, rows(owner, target).await);
        assert_eq!(before_state, sync_state(owner, target).await);
        // This is the production core's commit-error path, including durable
        // retry bookkeeping; checking commit rejection alone misses the bug.
        checked(membership.record_failure(attempt, failure).await);
        let failed = sync_state(owner, target).await;
        assert_eq!(failed["blocked"], false);
        assert_eq!(failed["enabled"], true);
        assert_eq!(failed["last_failure_code"], "stale_attempt");
        assert!(failed["run_id"].is_null());
        assert_eq!(before_rows, rows(owner, target).await);
        failed
    }

    async fn assert_wait(membership: &PgMembershipSync, scope: &MembershipScope, failed: &Value) {
        let deadline: DateTime<Utc> =
            checked(serde_json::from_value(failed["next_attempt_at"].clone()));
        assert_eq!(
            membership.begin(scope).await.err(),
            Some(MembershipSyncError::Deferred { retry_at: deadline })
        );
    }

    async fn expiry_during_claim(
        owner: &PgPool,
        directory: &PgWorkspaceDirectory,
        membership: &PgMembershipSync,
    ) {
        let target = seed_target(owner, "MEMBEREXPIRY").await;
        let users = ["UALPHA", "UBETA"];
        checked(
            directory
                .reconcile(&snapshot(owner, &target, &users).await, 900, 300)
                .await,
        );
        let scope = publish(owner, membership, &target).await;
        make_due(owner, &target).await;
        let attempt = checked(membership.begin(&scope).await);
        expire(owner, &target).await;
        assert!(checked(membership.load_directory_scope(&target).await).is_none());
        let failed = reject_transient(owner, membership, &target, &attempt).await;
        let report = checked(
            directory
                .reconcile(&snapshot(owner, &target, &users).await, 900, 300)
                .await,
        );
        assert!(!report.membership_changed);
        assert_eq!(failed, sync_state(owner, &target).await);
        assert_wait(membership, &scope, &failed).await;
        let resumed = publish(owner, membership, &target).await;
        assert_eq!(resumed, scope);
        let completed = sync_state(owner, &target).await;
        assert_eq!(
            membership.commit(&attempt, &proof(&attempt)).await.err(),
            Some(MembershipSyncError::StaleAttempt)
        );
        assert_eq!(
            membership
                .record_failure(&attempt, MembershipSyncError::ScopeRejected)
                .await,
            Err(MembershipSyncError::StaleAttempt)
        );
        assert_eq!(completed, sync_state(owner, &target).await);

        // Also cover the load -> begin boundary: a due but expired directory
        // must not create a claim, a permanent block, or a new retry deadline.
        make_due(owner, &target).await;
        expire(owner, &target).await;
        let due = sync_state(owner, &target).await;
        assert_eq!(
            membership.begin(&scope).await.err(),
            Some(MembershipSyncError::StaleAttempt)
        );
        assert_eq!(due, sync_state(owner, &target).await);
        checked(
            directory
                .reconcile(&snapshot(owner, &target, &users).await, 900, 300)
                .await,
        );
        assert_eq!(due, sync_state(owner, &target).await);
        publish(owner, membership, &target).await;
    }

    async fn disable_during_claim(
        owner: &PgPool,
        directory: &PgWorkspaceDirectory,
        membership: &PgMembershipSync,
        principal: bool,
    ) {
        let target = seed_target(
            owner,
            if principal {
                "MEMBERPRINCIPAL"
            } else {
                "MEMBERPOLICY"
            },
        )
        .await;
        let users = ["UALPHA", "UBETA"];
        checked(
            directory
                .reconcile(&snapshot(owner, &target, &users).await, 900, 300)
                .await,
        );
        let scope = publish(owner, membership, &target).await;
        let beta = scope
            .viewers
            .iter()
            .find(|v| v.slack_user_id == "UBETA")
            .expect("second viewer missing");
        make_due(owner, &target).await;
        let attempt = checked(membership.begin(&scope).await);
        if principal {
            checked(
                sqlx::query("UPDATE principals SET status='disabled' WHERE id=$1")
                    .bind(beta.principal_id)
                    .execute(owner)
                    .await,
            );
        } else {
            checked(sqlx::query("UPDATE browser_login_policies SET enabled=false WHERE slack_identity_link_id=$1")
                .bind(beta.identity_link_id).execute(owner).await);
        }
        let failed = reject_transient(owner, membership, &target, &attempt).await;
        let report = checked(
            directory
                .reconcile(&snapshot(owner, &target, &users).await, 900, 300)
                .await,
        );
        assert!(report.membership_changed);
        assert_eq!(report.eligible, 1);
        let rebuilt = sync_state(owner, &target).await;
        for key in [
            "blocked",
            "next_attempt_at",
            "failure_count",
            "last_failure_code",
            "last_failure_at",
        ] {
            assert_eq!(failed[key], rebuilt[key]);
        }
        let remaining = checked(membership.load_directory_scope(&target).await)
            .expect("remaining viewer missing");
        assert_eq!(remaining.viewers.len(), 1);
        assert_eq!(remaining.viewers[0].slack_user_id, "UALPHA");
        assert_wait(membership, &remaining, &failed).await;
        assert_eq!(publish(owner, membership, &target).await, remaining);
        let inactive: String = checked(sqlx::query_scalar(
            "SELECT state FROM memberships WHERE workspace_id=$1 AND channel_id=$2 AND slack_user_id='UBETA'",
        ).bind(target.workspace_id).bind(target.channel_id).fetch_one(owner).await);
        assert_eq!(inactive, "inactive");
        let still_disabled: bool = if principal {
            checked(
                sqlx::query_scalar("SELECT status='disabled' FROM principals WHERE id=$1")
                    .bind(beta.principal_id)
                    .fetch_one(owner)
                    .await,
            )
        } else {
            checked(sqlx::query_scalar("SELECT NOT enabled FROM browser_login_policies WHERE slack_identity_link_id=$1")
                .bind(beta.identity_link_id).fetch_one(owner).await)
        };
        assert!(still_disabled);

        // Transient classification must not clear a real permanent block or an
        // explicit administrator stop, even on later successful observations.
        make_due(owner, &target).await;
        let blocked_attempt = checked(membership.begin(&remaining).await);
        checked(
            membership
                .record_failure(&blocked_attempt, MembershipSyncError::ScopeRejected)
                .await,
        );
        let blocked = sync_state(owner, &target).await;
        assert_eq!(blocked["blocked"], true);
        checked(
            directory
                .reconcile(&snapshot(owner, &target, &users).await, 900, 300)
                .await,
        );
        assert_eq!(blocked, sync_state(owner, &target).await);
        assert_eq!(
            membership.begin(&remaining).await.err(),
            Some(MembershipSyncError::Blocked)
        );
        checked(
            PgMembershipSync::new(owner.clone())
                .disable(&remaining)
                .await,
        );
        let stopped = sync_state(owner, &target).await;
        checked(
            directory
                .reconcile(&snapshot(owner, &target, &users).await, 900, 300)
                .await,
        );
        assert_eq!(stopped, sync_state(owner, &target).await);
        assert!(checked(membership.load_directory_scope(&target).await).is_none());
        assert_eq!(
            membership.begin(&remaining).await.err(),
            Some(MembershipSyncError::Blocked)
        );
    }

    async fn legacy_rejection(owner: &PgPool, membership: &PgMembershipSync) {
        let target = seed_target(owner, "MEMBERLEGACY").await;
        let viewer = seed_identity(owner, &target, "ULEGACY").await;
        let scope = MembershipScope {
            workspace_id: target.workspace_id,
            channel_id: target.channel_id,
            slack_team_id: target.team_id.clone(),
            slack_channel_id: target.channel_slack_id.clone(),
            viewers: vec![viewer.clone()],
        };
        checked(
            PgMembershipSync::new(owner.clone())
                .configure(&scope, 600, 120)
                .await,
        );
        let attempt = checked(membership.begin(&scope).await);
        checked(
            sqlx::query("UPDATE principals SET status='disabled' WHERE id=$1")
                .bind(viewer.principal_id)
                .execute(owner)
                .await,
        );
        assert_eq!(
            membership.commit(&attempt, &proof(&attempt)).await.err(),
            Some(MembershipSyncError::ScopeRejected)
        );
        checked(
            membership
                .record_failure(&attempt, MembershipSyncError::ScopeRejected)
                .await,
        );
        assert_eq!(sync_state(owner, &target).await["blocked"], true);
        assert_eq!(
            membership.begin(&scope).await.err(),
            Some(MembershipSyncError::Blocked)
        );
    }

    pub(super) async fn acceptance(
        owner: &PgPool,
        directory: &PgWorkspaceDirectory,
        membership: &PgMembershipSync,
    ) {
        expiry_during_claim(owner, directory, membership).await;
        disable_during_claim(owner, directory, membership, false).await;
        disable_during_claim(owner, directory, membership, true).await;
        legacy_rejection(owner, membership).await;
    }
}

/// A frozen explicit list, independent workspace identity/freshness, distinct
/// per-channel evidence, and target-only retirement. No Slack discovery or join.
mod workspace_targets {
    use super::*;
    use archive_core::membership::MembershipAttempt;
    use archive_core::{ArchiveError, AuthContext, PageRequest};

    async fn another_target(
        owner: &PgPool,
        initial: &DirectoryScope,
        suffix: &str,
    ) -> DirectoryScope {
        let target = DirectoryScope {
            channel_id: Uuid::new_v4(),
            channel_slack_id: format!("C{suffix}"),
            ..initial.clone()
        };
        checked(
            sqlx::query(
                "INSERT INTO channels(id,workspace_id,slack_channel_id,name,kind,collected)
            VALUES($1,$2,$3,'synthetic-second-channel','public',true)",
            )
            .bind(target.channel_id)
            .bind(target.workspace_id)
            .bind(&target.channel_slack_id)
            .execute(owner)
            .await,
        );
        checked(
            sqlx::query(
                "INSERT INTO collection_targets(workspace_id,channel_id,enabled,approved_scope)
            VALUES($1,$2,true,'messages')",
            )
            .bind(target.workspace_id)
            .bind(target.channel_id)
            .execute(owner)
            .await,
        );
        target
    }

    async fn named(
        owner: &PgPool,
        target: &DirectoryScope,
        name: &str,
        users: &[&str],
    ) -> DirectorySnapshot {
        let legacy = snapshot(owner, target, users).await;
        checked(DirectorySnapshot::for_workspace(
            WorkspaceDirectoryScope {
                workspace_id: target.workspace_id,
                team_id: target.team_id.clone(),
            },
            name.into(),
            legacy.members().to_vec(),
            legacy.observed_at(),
            legacy.pages(),
        ))
    }

    async fn claim(
        owner: &PgPool,
        membership: &PgMembershipSync,
        target: &DirectoryScope,
    ) -> MembershipAttempt {
        checked(sqlx::query("UPDATE membership_sync_state SET next_attempt_at=clock_timestamp()-interval '1 second'
            WHERE workspace_id=$1 AND channel_id=$2 AND run_id IS NULL")
            .bind(target.workspace_id).bind(target.channel_id).execute(owner).await);
        let scope = checked(membership.load_directory_scope(target).await)
            .expect("workspace target scope missing");
        checked(membership.begin(&scope).await)
    }

    fn proof(attempt: &MembershipAttempt, members: &[&str]) -> CompleteMembershipSnapshot {
        checked(CompleteMembershipSnapshot::new(
            attempt,
            members.iter().map(|u| (*u).to_owned()).collect(),
            1,
        ))
    }

    async fn active(owner: &PgPool, target: &DirectoryScope) -> Vec<String> {
        checked(
            sqlx::query_scalar(
                "SELECT slack_user_id FROM memberships WHERE workspace_id=$1 AND channel_id=$2
            AND state='active' AND fresh_until>clock_timestamp() ORDER BY slack_user_id",
            )
            .bind(target.workspace_id)
            .bind(target.channel_id)
            .fetch_all(owner)
            .await,
        )
    }

    async fn workspace_name(owner: &PgPool, target: &DirectoryScope) -> String {
        checked(
            sqlx::query_scalar("SELECT display_name FROM workspaces WHERE id=$1")
                .bind(target.workspace_id)
                .fetch_one(owner)
                .await,
        )
    }

    pub(super) async fn acceptance(
        owner: &PgPool,
        directory: &PgWorkspaceDirectory,
        membership: &PgMembershipSync,
        web: &PgBrowserSessions,
        web_pool: &PgPool,
    ) {
        let archive = checked(PgStore::new(web_pool.clone(), vec![77; 32]));
        let initial = seed_target(owner, "WORKSPACEV2").await;
        let second = another_target(owner, &initial, "WORKSPACESECOND").await;
        let future = another_target(owner, &initial, "FUTUREUNAPPROVED").await;
        let users = ["UALPHA", "UBETA"];
        // Existing v1 initial binding is adopted without rewriting its provenance.
        checked(
            directory
                .reconcile(&snapshot(owner, &initial, &users).await, 900, 300)
                .await,
        );
        let targets = [initial.clone(), second.clone()];
        let first = named(owner, &initial, "verified-workspace", &users).await;
        let mut unknown = second.clone();
        unknown.channel_id = Uuid::new_v4();
        let before = sync_state(owner, &initial).await;
        assert_eq!(
            directory
                .reconcile_targets(&first, &[initial.clone(), unknown], 900, 300)
                .await,
            Err(DirectoryError::Rejected)
        );
        assert_eq!(sync_state(owner, &initial).await, before);
        assert_eq!(workspace_name(owner, &initial).await, "");
        checked(
            directory
                .reconcile_targets(&first, &targets, 900, 300)
                .await,
        );
        assert_eq!(workspace_name(owner, &initial).await, "verified-workspace");
        let anchor: Uuid = checked(
            sqlx::query_scalar(
                "SELECT channel_id FROM workspace_directory_state WHERE workspace_id=$1",
            )
            .bind(initial.workspace_id)
            .fetch_one(owner)
            .await,
        );
        assert_eq!(anchor, initial.channel_id);
        let registered: i64 = checked(
            sqlx::query_scalar(
                "SELECT count(*) FROM workspace_directory_targets WHERE workspace_id=$1",
            )
            .bind(initial.workspace_id)
            .fetch_one(owner)
            .await,
        );
        assert_eq!(registered, 2); // another eligible/bot-member discovery is not added
        assert!(checked(membership.load_directory_scope(&future).await).is_none());
        let a = claim(owner, membership, &initial).await;
        let b = claim(owner, membership, &second).await;
        checked(membership.commit(&a, &proof(&a, &["UALPHA"])).await);
        checked(membership.commit(&b, &proof(&b, &["UBETA"])).await);
        assert_eq!(active(owner, &initial).await, vec!["UALPHA"]);
        assert_eq!(active(owner, &second).await, vec!["UBETA"]);
        // Exercise the existing archive authorization query with a nonowner,
        // using only principals returned by browser-session authentication.
        for (user, visible) in [("UALPHA", initial.channel_id), ("UBETA", second.channel_id)] {
            let principal = checked(
                web.authenticate(&session(owner, &initial, user).await)
                    .await,
            );
            let page = checked(
                archive
                    .channels(
                        &AuthContext {
                            principal_id: principal.principal_id,
                        },
                        initial.workspace_id,
                        PageRequest::default(),
                    )
                    .await,
            );
            assert_eq!(
                page.items.iter().map(|c| c.id).collect::<Vec<_>>(),
                vec![visible]
            );
        }

        // Account changes rebuild every configured target revision and fence old
        // in-flight claims without copying one channel's membership to another.
        let a = claim(owner, membership, &initial).await;
        let b = claim(owner, membership, &second).await;
        checked(
            directory
                .reconcile_targets(
                    &named(owner, &initial, "verified-workspace", &["UALPHA"]).await,
                    &targets,
                    900,
                    300,
                )
                .await,
        );
        for (target, attempt) in [(&initial, &a), (&second, &b)] {
            assert_ne!(
                sync_state(owner, target).await["revision"],
                serde_json::json!(attempt.revision)
            );
            assert_eq!(
                membership
                    .commit(attempt, &proof(attempt, &["UALPHA"]))
                    .await
                    .err(),
                Some(MembershipSyncError::StaleAttempt)
            );
        }
        assert!(active(owner, &second).await.is_empty());

        // Automatic empty-account retirement is per target. A repeated manual
        // stop overrides just its own marker; the other target can auto-resume.
        checked(
            directory
                .reconcile_targets(
                    &named(owner, &initial, "verified-workspace", &[]).await,
                    &targets,
                    900,
                    300,
                )
                .await,
        );
        for target in &targets {
            assert!(checked(membership.load_directory_scope(target).await).is_none());
        }
        checked(sqlx::query("UPDATE membership_sync_state SET enabled=false WHERE workspace_id=$1 AND channel_id=$2")
            .bind(initial.workspace_id).bind(initial.channel_id).execute(owner).await);
        checked(
            directory
                .reconcile_targets(
                    &named(owner, &initial, "verified-workspace", &users).await,
                    &targets,
                    900,
                    300,
                )
                .await,
        );
        assert!(checked(membership.load_directory_scope(&initial).await).is_none());
        let resumed = checked(membership.load_directory_scope(&second).await)
            .expect("other automatic target did not resume");
        assert_eq!(resumed.viewers.len(), 2);

        // Explicit administrator configuration is needed to resume a manual stop.
        let initial_scope: MembershipScope = checked(serde_json::from_value(
            sync_state(owner, &initial).await["scope_json"].clone(),
        ));
        checked(
            PgMembershipSync::new(owner.clone())
                .configure(&initial_scope, 600, 120)
                .await,
        );
        let a = claim(owner, membership, &initial).await;
        checked(membership.commit(&a, &proof(&a, &["UALPHA"])).await);
        let b = claim(owner, membership, &second).await;
        checked(membership.commit(&b, &proof(&b, &["UBETA"])).await);
        let login = session(owner, &initial, "UALPHA").await;
        let principal = checked(web.authenticate(&login).await);
        let auth = AuthContext {
            principal_id: principal.principal_id,
        };
        let before_second = sync_state(owner, &second).await;
        let stopped_claim = claim(owner, membership, &initial).await;
        // Initial-channel stop is immediate and sticky, but does not invalidate
        // workspace login or users.list. Verified rename commits with the refresh.
        checked(sqlx::query("UPDATE collection_targets SET enabled=false WHERE workspace_id=$1 AND channel_id=$2")
            .bind(initial.workspace_id).bind(initial.channel_id).execute(owner).await);
        assert!(active(owner, &initial).await.is_empty());
        assert!(checked(membership.load_directory_scope(&initial).await).is_none());
        assert_eq!(
            membership
                .commit(&stopped_claim, &proof(&stopped_claim, &["UALPHA"]))
                .await
                .err(),
            Some(MembershipSyncError::StaleAttempt)
        );
        let stopped_state = sync_state(owner, &initial).await;
        assert_eq!(
            membership
                .record_failure(&stopped_claim, MembershipSyncError::ScopeRejected)
                .await,
            Err(MembershipSyncError::StaleAttempt)
        );
        assert_eq!(sync_state(owner, &initial).await, stopped_state);
        checked(web.authenticate(&login).await);
        assert!(matches!(
            archive
                .channels(&auth, initial.workspace_id, PageRequest::default())
                .await,
            Err(ArchiveError::NotFound)
        ));
        let renamed = named(owner, &initial, "verified-renamed-workspace", &users).await;
        checked(
            directory
                .reconcile_targets(&renamed, &targets, 900, 300)
                .await,
        );
        checked(web.authenticate(&login).await);
        assert_eq!(
            workspace_name(owner, &initial).await,
            "verified-renamed-workspace"
        );
        assert_eq!(before_second, sync_state(owner, &second).await);
        assert_eq!(active(owner, &second).await, vec!["UBETA"]);
        // A target changed back remains stopped; source/ACL freshness is not reset.
        checked(sqlx::query("UPDATE collection_targets SET enabled=true WHERE workspace_id=$1 AND channel_id=$2")
            .bind(initial.workspace_id).bind(initial.channel_id).execute(owner).await);
        checked(
            directory
                .reconcile_targets(
                    &named(owner, &initial, "verified-renamed-workspace", &users).await,
                    &targets,
                    900,
                    300,
                )
                .await,
        );
        assert!(checked(membership.load_directory_scope(&initial).await).is_none());
        assert!(membership.begin(&initial_scope).await.is_err());

        // Reordered or stale complete snapshots cannot rename/refresh evidence.
        let older_name = checked(DirectorySnapshot::for_workspace(
            initial.workspace_scope(),
            "forged-old-name".into(),
            renamed.members().to_vec(),
            renamed.observed_at(),
            1,
        ));
        assert_eq!(
            directory
                .reconcile_targets(&older_name, &targets, 900, 300)
                .await,
            Err(DirectoryError::Rejected)
        );
        let stale = checked(DirectorySnapshot::for_workspace(
            initial.workspace_scope(),
            "stale-name".into(),
            renamed.members().to_vec(),
            Utc::now() - TimeDelta::seconds(1000),
            1,
        ));
        assert_eq!(
            directory
                .reconcile_targets(&stale, &targets, 900, 300)
                .await,
            Err(DirectoryError::Rejected)
        );
        assert_eq!(
            workspace_name(owner, &initial).await,
            "verified-renamed-workspace"
        );

        // Removing a configured target is not merely hiding it in the worker.
        // Its in-flight claim and ACL retire atomically, while workspace identity
        // and unrelated stopped bindings survive. Re-adding cannot auto-enable.
        let old_claim = claim(owner, membership, &second).await;
        checked(
            directory
                .reconcile_targets(
                    &named(owner, &initial, "verified-renamed-workspace", &users).await,
                    &[],
                    900,
                    300,
                )
                .await,
        );
        assert!(checked(membership.load_directory_scope(&second).await).is_none());
        assert!(active(owner, &second).await.is_empty());
        assert_eq!(
            membership
                .commit(&old_claim, &proof(&old_claim, &["UBETA"]))
                .await
                .err(),
            Some(MembershipSyncError::StaleAttempt)
        );
        checked(web.authenticate(&login).await);
        checked(
            directory
                .reconcile_targets(
                    &named(owner, &initial, "verified-renamed-workspace", &users).await,
                    &targets,
                    900,
                    300,
                )
                .await,
        );
        assert!(checked(membership.load_directory_scope(&second).await).is_none());
        assert!(checked(membership.load_directory_scope(&future).await).is_none());
        // Fresh workspace evidence is still mandatory even if all channels stop.
        checked(sqlx::query("UPDATE workspace_directory_accounts SET observed_at=statement_timestamp()-interval '1000 seconds',fresh_until=statement_timestamp()-interval '100 seconds' WHERE workspace_id=$1")
            .bind(initial.workspace_id).execute(owner).await);
        checked(sqlx::query("UPDATE workspace_directory_state SET observed_at=statement_timestamp()-interval '1000 seconds',fresh_until=statement_timestamp()-interval '100 seconds' WHERE workspace_id=$1")
            .bind(initial.workspace_id).execute(owner).await);
        assert!(matches!(
            web.authenticate(&login).await,
            Err(AuthError::Rejected)
        ));
        checked(
            directory
                .reconcile_targets(
                    &named(owner, &initial, "verified-renamed-workspace", &users).await,
                    &targets,
                    900,
                    300,
                )
                .await,
        );
        assert!(matches!(
            web.authenticate(&login).await,
            Err(AuthError::Rejected)
        )); // no session resurrection
        checked(
            web.authenticate(&session(owner, &initial, "UALPHA").await)
                .await,
        );

        // A newly configured v2 workspace has no initial-channel anchor at all.
        let unregistered = WorkspaceDirectoryScope {
            workspace_id: Uuid::new_v4(),
            team_id: "TUNREGISTERED".into(),
        };
        assert_eq!(
            directory
                .begin_workspace_attempt(&unregistered, &[], 300)
                .await,
            Err(DirectoryError::Rejected)
        );
        let fresh = seed_target(owner, "FRESHWORKSPACEV2").await;
        let bindings = std::slice::from_ref(&fresh);
        assert_eq!(
            directory
                .begin_workspace_attempt(&fresh.workspace_scope(), &[], 300)
                .await,
            Ok(archive_adapters::workspace_directory::DirectoryGate::Ready)
        );
        checked(
            directory
                .reconcile_targets(
                    &named(owner, &fresh, "new-verified-workspace", &["UFRESH"]).await,
                    &[],
                    900,
                    300,
                )
                .await,
        );
        let none: i64 = checked(
            sqlx::query_scalar(
                "SELECT count(*) FROM workspace_directory_targets WHERE workspace_id=$1",
            )
            .bind(fresh.workspace_id)
            .fetch_one(owner)
            .await,
        );
        assert_eq!(none, 0);
        assert!(checked(membership.load_directory_scope(&fresh).await).is_none());
        checked(
            web.authenticate(&session(owner, &fresh, "UFRESH").await)
                .await,
        );
        checked(
            directory
                .reconcile_targets(
                    &named(owner, &fresh, "new-verified-workspace", &["UFRESH"]).await,
                    bindings,
                    900,
                    300,
                )
                .await,
        );
        let independent: bool = checked(sqlx::query_scalar("SELECT d.channel_id IS NULL AND d.source_channel_id IS NULL
            AND s.channel_id IS NULL AND s.source_channel_id IS NULL FROM workspace_directory_state d
            JOIN workspace_directory_schedule s USING(workspace_id) WHERE d.workspace_id=$1")
            .bind(fresh.workspace_id).fetch_one(owner).await);
        assert!(independent);
        let login = session(owner, &fresh, "UFRESH").await;
        checked(
            sqlx::query("UPDATE collection_targets SET enabled=false WHERE workspace_id=$1")
                .bind(fresh.workspace_id)
                .execute(owner)
                .await,
        );
        checked(
            directory
                .reconcile_targets(
                    &named(owner, &fresh, "new-verified-workspace", &["UFRESH"]).await,
                    bindings,
                    900,
                    300,
                )
                .await,
        );
        checked(web.authenticate(&login).await);
        assert!(checked(membership.load_directory_scope(&fresh).await).is_none());
        for (index, mutation) in [
            "UPDATE channels SET kind='unknown' WHERE id=$1",
            "UPDATE channels SET kind='shared' WHERE id=$1",
            "UPDATE channels SET archived=true WHERE id=$1",
        ]
        .iter()
        .enumerate()
        {
            let policy = another_target(owner, &fresh, &format!("WORKSPACEPOLICY{index}")).await;
            let frozen = [fresh.clone(), policy.clone()];
            checked(
                directory
                    .reconcile_targets(
                        &named(owner, &fresh, "new-verified-workspace", &["UFRESH"]).await,
                        &frozen,
                        900,
                        300,
                    )
                    .await,
            );
            let attempt = claim(owner, membership, &policy).await;
            checked(
                membership
                    .commit(&attempt, &proof(&attempt, &["UFRESH"]))
                    .await,
            );
            checked(
                sqlx::query(mutation)
                    .bind(policy.channel_id)
                    .execute(owner)
                    .await,
            );
            checked(
                directory
                    .reconcile_targets(
                        &named(owner, &fresh, "new-verified-workspace", &["UFRESH"]).await,
                        &frozen,
                        900,
                        300,
                    )
                    .await,
            );
            checked(web.authenticate(&login).await);
            assert!(checked(membership.load_directory_scope(&policy).await).is_none());
            assert!(active(owner, &policy).await.is_empty());
        }
        let removed = another_target(owner, &fresh, "WORKSPACEREMOVED").await;
        let frozen = [fresh.clone(), removed.clone()];
        checked(
            directory
                .reconcile_targets(
                    &named(owner, &fresh, "new-verified-workspace", &["UFRESH"]).await,
                    &frozen,
                    900,
                    300,
                )
                .await,
        );
        let attempt = claim(owner, membership, &removed).await;
        checked(
            membership
                .commit(&attempt, &proof(&attempt, &["UFRESH"]))
                .await,
        );
        checked(
            sqlx::query("DELETE FROM collection_targets WHERE workspace_id=$1 AND channel_id=$2")
                .bind(removed.workspace_id)
                .bind(removed.channel_id)
                .execute(owner)
                .await,
        );
        assert!(active(owner, &removed).await.is_empty());
        checked(
            directory
                .reconcile_targets(
                    &named(owner, &fresh, "new-verified-workspace", &["UFRESH"]).await,
                    &frozen,
                    900,
                    300,
                )
                .await,
        );
        checked(web.authenticate(&login).await);
        checked(sqlx::query("INSERT INTO collection_targets(workspace_id,channel_id,enabled,approved_scope) VALUES($1,$2,true,'messages')")
            .bind(removed.workspace_id).bind(removed.channel_id).execute(owner).await);
        checked(
            directory
                .reconcile_targets(
                    &named(owner, &fresh, "new-verified-workspace", &["UFRESH"]).await,
                    &frozen,
                    900,
                    300,
                )
                .await,
        );
        assert!(checked(membership.load_directory_scope(&removed).await).is_none());
    }
}

/// Actual restricted-writer issuance/publication, including changes that leave
/// the viewer scope unchanged. No real provider is used by these synthetic proofs.
mod directory_account_evidence {
    use super::*;
    use archive_core::{
        directory::DirectoryAccountKind, membership::VerifiedWorkspaceDirectoryEvidence,
    };

    async fn verified(
        owner: &PgPool,
        target: &DirectoryScope,
        users: &[&str],
    ) -> DirectorySnapshot {
        let legacy = snapshot(owner, target, users).await;
        checked(DirectorySnapshot::for_verified_accounts(
            target.workspace_scope(),
            None,
            "verified-batch-workspace".into(),
            legacy.members().to_vec(),
            users
                .iter()
                .map(|u| ((*u).into(), DirectoryAccountKind::Personal))
                .collect(),
            // Exercise real-source nanoseconds against PostgreSQL microseconds.
            legacy.observed_at() + TimeDelta::nanoseconds(777),
            legacy.pages(),
        ))
    }

    async fn due(owner: &PgPool, target: &DirectoryScope) {
        checked(sqlx::query("UPDATE membership_sync_state SET next_attempt_at=clock_timestamp()-interval '1 second' WHERE workspace_id=$1 AND channel_id=$2 AND run_id IS NULL")
            .bind(target.workspace_id).bind(target.channel_id).execute(owner).await);
    }

    async fn rows(owner: &PgPool, target: &DirectoryScope) -> Value {
        checked(sqlx::query_scalar("SELECT COALESCE(jsonb_agg(to_jsonb(m) ORDER BY slack_user_id),'[]'::jsonb) FROM memberships m WHERE workspace_id=$1 AND channel_id=$2")
            .bind(target.workspace_id).bind(target.channel_id).fetch_one(owner).await)
    }

    fn complete(
        attempt: &archive_core::membership::MembershipAttempt,
        evidence: &VerifiedWorkspaceDirectoryEvidence,
        user: &str,
    ) -> CompleteMembershipSnapshot {
        checked(CompleteMembershipSnapshot::from_directory(
            attempt,
            evidence,
            [user.to_owned()].into(),
            1,
        ))
    }

    /// Production windows: membership 72h/48h (new rows) under directory 96h/6h.
    /// The claim is 72h, a shorter directory proof caps it, an expired directory
    /// refuses a new claim, and the next attempt is scheduled 48h after completion.
    pub(super) async fn long_window(
        owner: &PgPool,
        directory: &PgWorkspaceDirectory,
        membership: &PgMembershipSync,
    ) {
        let target = seed_target(owner, "LONGWINDOW").await;
        let targets = [target.clone()];
        let users = ["UALPHA"];
        checked(
            directory
                .reconcile_targets(
                    &verified(owner, &target, &users).await,
                    &targets,
                    345_600,
                    21_600,
                )
                .await,
        );
        // Rows created by directory reconciliation use the membership constants.
        let state = sync_state(owner, &target).await;
        assert_eq!(state["freshness_seconds"], 259_200);
        assert_eq!(state["interval_seconds"], 172_800);
        let directory_state: (i32, i32) = checked(
            sqlx::query_as(
                "SELECT freshness_seconds,interval_seconds FROM workspace_directory_state WHERE workspace_id=$1",
            )
            .bind(target.workspace_id)
            .fetch_one(owner)
            .await,
        );
        assert_eq!(directory_state, (345_600, 21_600));

        let evidence = checked(
            membership
                .load_workspace_directory_evidence(&target.workspace_scope())
                .await,
        );
        due(owner, &target).await;
        let scope = checked(membership.load_directory_scope(&target).await).expect("long scope");
        let attempt = checked(membership.begin(&scope).await);
        assert_eq!(
            attempt.fresh_until - attempt.observed_at,
            TimeDelta::seconds(259_200)
        );
        checked(
            membership
                .commit(&attempt, &complete(&attempt, &evidence, "UALPHA"))
                .await,
        );
        // min(claim start + 72h, directory expiry 96h) is the 72h claim.
        let window: i64 = checked(
            sqlx::query_scalar(
                "SELECT extract(epoch FROM fresh_until-checked_at)::bigint FROM memberships
                 WHERE workspace_id=$1 AND channel_id=$2 AND slack_user_id='UALPHA'",
            )
            .bind(target.workspace_id)
            .bind(target.channel_id)
            .fetch_one(owner)
            .await,
        );
        assert_eq!(window, 259_200);
        let next: i64 = checked(
            sqlx::query_scalar(
                "SELECT round(extract(epoch FROM next_attempt_at-last_completed_at))::bigint
                 FROM membership_sync_state WHERE workspace_id=$1 AND channel_id=$2",
            )
            .bind(target.workspace_id)
            .bind(target.channel_id)
            .fetch_one(owner)
            .await,
        );
        assert_eq!(next, 172_800);

        // A shorter directory proof caps the published expiry (min), and the
        // value is not extended by the row's longer configured freshness.
        checked(
            directory
                .reconcile_targets(
                    &verified(owner, &target, &users).await,
                    &targets,
                    3_600,
                    900,
                )
                .await,
        );
        let short = checked(
            membership
                .load_workspace_directory_evidence(&target.workspace_scope())
                .await,
        );
        due(owner, &target).await;
        let attempt = checked(membership.begin(&scope).await);
        checked(
            membership
                .commit(&attempt, &complete(&attempt, &short, "UALPHA"))
                .await,
        );
        let capped: DateTime<Utc> = checked(
            sqlx::query_scalar(
                "SELECT fresh_until FROM memberships WHERE workspace_id=$1 AND channel_id=$2 AND slack_user_id='UALPHA'",
            )
            .bind(target.workspace_id)
            .bind(target.channel_id)
            .fetch_one(owner)
            .await,
        );
        assert_eq!(capped, short.stamp().fresh_until());
        assert!(capped < attempt.observed_at + TimeDelta::seconds(259_200));

        // An expired directory refuses a new claim and leaves memberships untouched.
        let before = rows(owner, &target).await;
        checked(sqlx::query("UPDATE workspace_directory_accounts SET observed_at=statement_timestamp()-interval '1000 seconds',fresh_until=statement_timestamp()-interval '100 seconds' WHERE workspace_id=$1")
            .bind(target.workspace_id).execute(owner).await);
        // The row's freshness is 3600s here, so observed 2h ago expires it 1h ago.
        checked(sqlx::query("UPDATE workspace_directory_state SET observed_at=statement_timestamp()-interval '2 hours',fresh_until=statement_timestamp()-interval '1 hour' WHERE workspace_id=$1")
            .bind(target.workspace_id).execute(owner).await);
        due(owner, &target).await;
        assert_eq!(
            membership.begin(&scope).await.err(),
            Some(MembershipSyncError::StaleAttempt)
        );
        assert_eq!(rows(owner, &target).await, before);
    }

    pub(super) async fn acceptance(
        owner: &PgPool,
        directory: &PgWorkspaceDirectory,
        membership: &PgMembershipSync,
    ) {
        let first = seed_target(owner, "ACCOUNTBATCH").await;
        let second = DirectoryScope {
            channel_id: Uuid::new_v4(),
            channel_slack_id: "CACCOUNTBATCHSECOND".into(),
            ..first.clone()
        };
        checked(sqlx::query("INSERT INTO channels(id,workspace_id,slack_channel_id,name,kind,collected) VALUES($1,$2,$3,'second-batch','public',true)")
            .bind(second.channel_id).bind(second.workspace_id).bind(&second.channel_slack_id).execute(owner).await);
        checked(sqlx::query("INSERT INTO collection_targets(workspace_id,channel_id,enabled,approved_scope) VALUES($1,$2,true,'messages')")
            .bind(second.workspace_id).bind(second.channel_id).execute(owner).await);
        let targets = [first.clone(), second.clone()];
        let users = ["UALPHA", "UBETA"];
        checked(
            directory
                .reconcile_targets(&snapshot(owner, &first, &users).await, &targets, 300, 60)
                .await,
        );
        assert_eq!(
            membership
                .load_workspace_directory_evidence(&first.workspace_scope())
                .await
                .err(),
            Some(MembershipSyncError::StaleAttempt)
        );
        checked(
            directory
                .reconcile_targets(&verified(owner, &first, &users).await, &targets, 300, 60)
                .await,
        );
        let evidence = checked(
            membership
                .load_workspace_directory_evidence(&first.workspace_scope())
                .await,
        );
        assert_eq!(
            evidence.stamp().observed_at().timestamp_subsec_nanos() % 1000,
            0
        );
        for (target, user) in [(&first, "UALPHA"), (&second, "UBETA")] {
            let scope = checked(membership.load_directory_scope(target).await)
                .expect("verified-batch scope");
            checked(evidence.validate_scope(&scope, Utc::now()));
            let attempt = checked(membership.begin(&scope).await);
            checked(
                membership
                    .validate_directory_attempt(&attempt, evidence.stamp())
                    .await,
            );
            checked(
                membership
                    .commit(&attempt, &complete(&attempt, &evidence, user))
                    .await,
            );
            let bounded:DateTime<Utc>=checked(sqlx::query_scalar("SELECT fresh_until FROM memberships WHERE workspace_id=$1 AND channel_id=$2 AND slack_user_id=$3")
                .bind(target.workspace_id).bind(target.channel_id).bind(user).fetch_one(owner).await);
            assert_eq!(bounded, evidence.stamp().fresh_until()); // shorter than configured membership freshness (259200s for new rows)
            let completed: Option<DateTime<Utc>> = checked(
                sqlx::query_scalar(
                    "SELECT last_completed_fresh_until FROM membership_sync_state WHERE workspace_id=$1 AND channel_id=$2",
                )
                .bind(target.workspace_id)
                .bind(target.channel_id)
                .fetch_one(owner)
                .await,
            );
            assert_eq!(
                completed,
                Some(bounded),
                "membership_sync_state.last_completed_fresh_until (completed={completed:?}) must equal bounded fresh_until ({bounded:?})"
            );
        }

        // A complete directory refresh with identical viewers still changes its
        // proof revision; old partial work cannot publish using the new freshness.
        due(owner, &first).await;
        let scope = checked(membership.load_directory_scope(&first).await).expect("claim scope");
        let attempt = checked(membership.begin(&scope).await);
        let stale_proof = complete(&attempt, &evidence, "UALPHA");
        let before = rows(owner, &first).await;
        let configured_revision = sync_state(owner, &first).await["revision"].clone();
        checked(
            directory
                .reconcile_targets(&verified(owner, &first, &users).await, &targets, 300, 60)
                .await,
        );
        assert_eq!(
            sync_state(owner, &first).await["revision"],
            configured_revision
        );
        assert_eq!(
            membership
                .validate_directory_attempt(&attempt, evidence.stamp())
                .await,
            Err(MembershipSyncError::StaleAttempt)
        );
        assert_eq!(
            membership.commit(&attempt, &stale_proof).await.err(),
            Some(MembershipSyncError::StaleAttempt)
        );
        assert_eq!(rows(owner, &first).await, before);
        checked(
            membership
                .record_directory_failure(&attempt, MembershipSyncError::StaleAttempt)
                .await,
        );
        assert_eq!(sync_state(owner, &first).await["blocked"], false);

        // No row omission, same-revision mutation, denied policy or deleted/bot
        // flag can turn the full ledger into a silently filtered partial cache.
        // Restores run in order. The browser_user_invalidate trigger disables the
        // UBETA login policy when deleted becomes true or bot_id changes, and a
        // restore never re-enables it, so the policy is re-enabled last.
        const POLICY_ENABLE: &str = "UPDATE browser_login_policies p SET enabled=true FROM slack_identity_links l WHERE l.id=p.slack_identity_link_id AND l.workspace_id=$1 AND l.slack_user_id='UBETA'";
        let mutations: [(&str, &[&str]); 7] = [
            (
                "UPDATE workspace_directory_accounts SET account_kind='guest',eligible=false WHERE workspace_id=$1 AND slack_user_id='UBETA'",
                &[],
            ),
            (
                "UPDATE workspace_directory_accounts SET account_kind='unknown' WHERE workspace_id=$1 AND slack_user_id='UBETA'",
                &[],
            ),
            (
                "UPDATE workspace_directory_accounts SET directory_revision=gen_random_uuid() WHERE workspace_id=$1 AND slack_user_id='UBETA'",
                &[],
            ),
            (
                "DELETE FROM workspace_directory_accounts WHERE workspace_id=$1 AND slack_user_id='UBETA'",
                &[],
            ),
            (
                "UPDATE slack_users SET deleted=true WHERE workspace_id=$1 AND slack_user_id='UBETA'",
                &[
                    "UPDATE slack_users SET deleted=false WHERE workspace_id=$1 AND slack_user_id='UBETA'",
                    POLICY_ENABLE,
                ],
            ),
            (
                "UPDATE slack_users SET bot_id='BBATCH' WHERE workspace_id=$1 AND slack_user_id='UBETA'",
                &[
                    "UPDATE slack_users SET bot_id=NULL WHERE workspace_id=$1 AND slack_user_id='UBETA'",
                    POLICY_ENABLE,
                ],
            ),
            (
                "UPDATE browser_login_policies p SET enabled=false FROM slack_identity_links l WHERE l.id=p.slack_identity_link_id AND l.workspace_id=$1 AND l.slack_user_id='UBETA'",
                &[POLICY_ENABLE],
            ),
        ];
        for (index, (mutation, restores)) in mutations.into_iter().enumerate() {
            // Preconditions: detect pollution left by an earlier mutation; never repair it here.
            let (eligible, account_kind): (bool, String) = checked(
                sqlx::query_as(
                    "SELECT eligible,account_kind FROM workspace_directory_accounts WHERE workspace_id=$1 AND slack_user_id='UBETA'",
                )
                .bind(first.workspace_id)
                .fetch_one(owner)
                .await,
            );
            assert!(
                eligible,
                "mutation precondition index={index}: UBETA directory account is not eligible"
            );
            assert!(
                account_kind == "personal",
                "mutation precondition index={index}: UBETA account_kind={account_kind:?} is not personal"
            );
            let (deleted, bot_id_is_null): (bool, bool) = checked(
                sqlx::query_as(
                    "SELECT deleted,bot_id IS NULL FROM slack_users WHERE workspace_id=$1 AND slack_user_id='UBETA'",
                )
                .bind(first.workspace_id)
                .fetch_one(owner)
                .await,
            );
            assert!(
                !deleted && bot_id_is_null,
                "mutation precondition index={index}: UBETA slack_users deleted={deleted} bot_id_is_null={bot_id_is_null}"
            );
            let policy_enabled: bool = checked(
                sqlx::query_scalar(
                    "SELECT p.enabled FROM browser_login_policies p JOIN slack_identity_links l ON l.id=p.slack_identity_link_id WHERE l.workspace_id=$1 AND l.slack_user_id='UBETA'",
                )
                .bind(first.workspace_id)
                .fetch_one(owner)
                .await,
            );
            assert!(
                policy_enabled,
                "mutation precondition index={index}: UBETA browser_login_policies.enabled is false"
            );
            let current = checked(
                membership
                    .load_workspace_directory_evidence(&first.workspace_scope())
                    .await,
            );
            let scope = checked(membership.load_directory_scope(&first).await)
                .expect("mutation-test scope");
            due(owner, &first).await;
            let attempt = checked(membership.begin(&scope).await);
            let snapshot = complete(&attempt, &current, "UALPHA");
            checked(
                sqlx::query(mutation)
                    .bind(first.workspace_id)
                    .execute(owner)
                    .await,
            );
            let loaded = membership
                .load_workspace_directory_evidence(&first.workspace_scope())
                .await;
            println!(
                "directory_diag mutation={index} result={}",
                result_kind(&loaded)
            );
            assert_eq!(loaded.err(), Some(MembershipSyncError::StaleAttempt));
            let validated = membership
                .validate_directory_attempt(&attempt, current.stamp())
                .await;
            println!(
                "directory_diag_validate mutation={index} ok={}",
                validated.is_ok()
            );
            assert!(validated.is_err());
            let after_mutation = rows(owner, &first).await;
            let committed = membership.commit(&attempt, &snapshot).await;
            println!(
                "directory_diag_commit mutation={index} result={}",
                result_kind(&committed)
            );
            let failure = committed.expect_err("changed directory/account proof published");
            assert!(matches!(
                failure,
                MembershipSyncError::StaleAttempt | MembershipSyncError::ScopeRejected
            ));
            assert_eq!(rows(owner, &first).await, after_mutation);
            checked(membership.record_directory_failure(&attempt, failure).await);
            for restore in restores {
                checked(
                    sqlx::query(restore)
                        .bind(first.workspace_id)
                        .execute(owner)
                        .await,
                );
            }
            checked(
                directory
                    .reconcile_targets(&verified(owner, &first, &users).await, &targets, 300, 60)
                    .await,
            );
            let rebuilt = checked(membership.load_directory_scope(&first).await)
                .expect("restored synthetic scope");
            // Explicit administrator repair, never automatic clearing of a real
            // permanent block introduced by the synthetic provenance mutation.
            checked(
                PgMembershipSync::new(owner.clone())
                    .configure(&rebuilt, 600, 120)
                    .await,
            );
        }
        let current = checked(
            membership
                .load_workspace_directory_evidence(&first.workspace_scope())
                .await,
        );
        // Commit a same-revision guest change, then reject publication and issuance.
        due(owner, &first).await;
        let scope = checked(membership.load_directory_scope(&first).await).expect("mutation scope");
        let attempt = checked(membership.begin(&scope).await);
        let original = complete(&attempt, &current, "UALPHA");
        let before = rows(owner, &first).await;
        checked(sqlx::query("UPDATE workspace_directory_accounts SET account_kind='guest',eligible=false WHERE workspace_id=$1 AND slack_user_id='UBETA'")
            .bind(first.workspace_id).execute(owner).await);
        assert_eq!(
            membership
                .load_workspace_directory_evidence(&first.workspace_scope())
                .await
                .err(),
            Some(MembershipSyncError::StaleAttempt)
        );
        assert_eq!(
            membership.commit(&attempt, &original).await.err(),
            Some(MembershipSyncError::StaleAttempt)
        );
        assert_eq!(rows(owner, &first).await, before);
        checked(
            membership
                .record_directory_failure(&attempt, MembershipSyncError::StaleAttempt)
                .await,
        );
        checked(
            directory
                .reconcile_targets(&verified(owner, &first, &users).await, &targets, 300, 60)
                .await,
        );

        // Guest/deleted/bot/unknown entries in a COMPLETE observation remain
        // negative evidence; they are not active viewers just because listed.
        let base = snapshot(owner, &first, &users).await;
        let mut members = base.members().to_vec();
        members[1].eligible = false;
        let guest = checked(DirectorySnapshot::for_verified_accounts(
            first.workspace_scope(),
            None,
            "verified-batch-workspace".into(),
            members,
            vec![
                ("UALPHA".into(), DirectoryAccountKind::Personal),
                ("UBETA".into(), DirectoryAccountKind::Guest),
            ],
            base.observed_at(),
            1,
        ));
        checked(directory.reconcile_targets(&guest, &targets, 300, 60).await);
        let evidence = checked(
            membership
                .load_workspace_directory_evidence(&first.workspace_scope())
                .await,
        );
        let scope = checked(membership.load_directory_scope(&first).await)
            .expect("remaining personal scope");
        assert_eq!(scope.viewers.len(), 1);
        assert_eq!(scope.viewers[0].slack_user_id, "UALPHA");
        checked(evidence.validate_scope(&scope, Utc::now()));
        due(owner, &first).await;
        let attempt = checked(membership.begin(&scope).await);
        checked(
            membership
                .commit(&attempt, &complete(&attempt, &evidence, "UALPHA"))
                .await,
        );
        due(owner, &first).await;
        let blocked = checked(membership.begin(&scope).await);
        checked(
            membership
                .record_directory_failure(&blocked, MembershipSyncError::Blocked)
                .await,
        );
        assert_eq!(sync_state(owner, &first).await["blocked"], true);
        let denied:bool=checked(sqlx::query_scalar("SELECT NOT EXISTS(SELECT 1 FROM memberships WHERE workspace_id=$1 AND channel_id=$2 AND state='active' AND fresh_until>clock_timestamp())")
            .bind(first.workspace_id).bind(first.channel_id).fetch_one(owner).await);
        assert!(denied);
        let mut wrong = first.workspace_scope();
        wrong.team_id = "TOTHER".into();
        assert_eq!(
            membership
                .load_workspace_directory_evidence(&wrong)
                .await
                .err(),
            Some(MembershipSyncError::StaleAttempt)
        );
        due(owner, &second).await;
        let remaining = checked(membership.load_directory_scope(&second).await)
            .expect("second current binding");
        let attempt = checked(membership.begin(&remaining).await);
        let snapshot = complete(&attempt, &evidence, "UALPHA");
        checked(sqlx::query("UPDATE collection_targets SET enabled=false WHERE workspace_id=$1 AND channel_id=$2")
            .bind(second.workspace_id).bind(second.channel_id).execute(owner).await);
        assert_eq!(
            membership
                .validate_directory_attempt(&attempt, evidence.stamp())
                .await,
            Err(MembershipSyncError::StaleAttempt)
        );
        assert_eq!(
            membership.commit(&attempt, &snapshot).await.err(),
            Some(MembershipSyncError::StaleAttempt)
        );
        assert!(
            checked(
                membership
                    .load_workspace_directory_evidence(&first.workspace_scope())
                    .await
            )
            .stamp()
                == evidence.stamp()
        );
        checked(sqlx::query("UPDATE workspace_directory_state SET observed_at=statement_timestamp()-interval '1000 seconds',fresh_until=statement_timestamp()-interval '700 seconds' WHERE workspace_id=$1")
            .bind(first.workspace_id).execute(owner).await);
        assert_eq!(
            membership
                .load_workspace_directory_evidence(&first.workspace_scope())
                .await
                .err(),
            Some(MembershipSyncError::StaleAttempt)
        );
    }
}

/// Durable failure scheduling must never manufacture or refresh directory or
/// channel-membership evidence. Each store below uses the restricted writer.
mod durable_schedule {
    use super::*;
    use archive_adapters::workspace_directory::DirectoryGate;

    async fn schedule(owner: &PgPool, scope: &DirectoryScope) -> (DateTime<Utc>, bool) {
        checked(sqlx::query_as(
            "SELECT next_attempt_at,blocked FROM workspace_directory_schedule WHERE workspace_id=$1")
            .bind(scope.workspace_id).fetch_one(owner).await)
    }

    async fn clock(owner: &PgPool) -> DateTime<Utc> {
        checked(
            sqlx::query_scalar("SELECT clock_timestamp()")
                .fetch_one(owner)
                .await,
        )
    }

    async fn evidence(owner: &PgPool, scope: &DirectoryScope) -> Value {
        checked(sqlx::query_scalar(
            "SELECT jsonb_build_object(
                'directory',(SELECT to_jsonb(d) FROM workspace_directory_state d WHERE d.workspace_id=$1),
                'accounts',(SELECT COALESCE(jsonb_agg(to_jsonb(a) ORDER BY a.slack_user_id),'[]'::jsonb)
                    FROM workspace_directory_accounts a WHERE a.workspace_id=$1),
                'sync',(SELECT to_jsonb(s) FROM membership_sync_state s WHERE s.workspace_id=$1),
                'memberships',(SELECT COALESCE(jsonb_agg(to_jsonb(m) ORDER BY m.channel_id,m.slack_user_id),'[]'::jsonb)
                    FROM memberships m WHERE m.workspace_id=$1))")
            .bind(scope.workspace_id).fetch_one(owner).await)
    }

    async fn assert_wait(
        owner: &PgPool,
        pool: &PgPool,
        scope: &DirectoryScope,
        deadline: DateTime<Utc>,
    ) -> u64 {
        // Reconstruct the adapter, so no prior in-memory wait can satisfy this.
        let restarted = PgWorkspaceDirectory::new(pool.clone());
        let before = clock(owner).await;
        let gate = checked(restarted.begin_attempt(scope, 300).await);
        let after = clock(owner).await;
        let DirectoryGate::Wait { seconds } = gate else {
            panic!("durable directory wait was not respected");
        };
        // Bound the returned ceil-seconds by DB clocks around the operation;
        // avoid sleeps and arbitrary timing tolerances even for u32::MAX.
        let lower = (deadline - after).num_seconds().max(0) as u64;
        let upper = (deadline - before).num_seconds().max(0) as u64 + 1;
        assert!(seconds > 0 && (lower..=upper).contains(&seconds));
        assert_eq!(schedule(owner, scope).await, (deadline, false));
        seconds
    }

    pub(super) async fn acceptance(owner: &PgPool, pool: &PgPool, membership: &PgMembershipSync) {
        let directory = PgWorkspaceDirectory::new(pool.clone());
        let scope = seed_target(owner, "SCHEDULE").await;
        let observed = snapshot(owner, &scope, &["USCHEDULE"]).await;
        checked(directory.reconcile(&observed, 900, 300).await);
        let current = checked(membership.load_directory_scope(&scope).await)
            .expect("schedule viewers missing");
        let attempt = checked(membership.begin(&current).await);
        let proof = checked(CompleteMembershipSnapshot::new(
            &attempt,
            ["USCHEDULE".to_owned()].into(),
            1,
        ));
        checked(membership.commit(&attempt, &proof).await);
        let baseline = evidence(owner, &scope).await;
        assert_eq!(
            baseline["accounts"]
                .as_array()
                .expect("directory evidence missing")
                .len(),
            1
        );
        assert_eq!(
            baseline["memberships"]
                .as_array()
                .expect("membership evidence missing")
                .len(),
            1
        );
        assert!(baseline["memberships"][0]["state"] == "active");
        assert_eq!(
            baseline["accounts"][0]["fresh_until"],
            baseline["directory"]["fresh_until"]
        );

        assert_eq!(
            directory.begin_attempt(&scope, 300).await,
            Ok(DirectoryGate::Ready)
        );
        let initial = schedule(owner, &scope).await;
        assert!(!initial.1);
        assert_wait(owner, pool, &scope, initial.0).await;
        assert_eq!(baseline, evidence(owner, &scope).await);

        // Simulate a provider 429 after admission, without invoking any source.
        let before = clock(owner).await;
        checked(directory.defer(&scope, 3600, false).await);
        let after = clock(owner).await;
        let long = schedule(owner, &scope).await;
        assert!(long.0 >= before + TimeDelta::seconds(3600));
        assert!(long.0 <= after + TimeDelta::seconds(3600));
        assert_wait(owner, pool, &scope, long.0).await;
        checked(
            PgWorkspaceDirectory::new(pool.clone())
                .defer(&scope, 1, false)
                .await,
        );
        assert_eq!(long, schedule(owner, &scope).await);
        assert_eq!(baseline, evidence(owner, &scope).await);

        let before_max = clock(owner).await;
        checked(directory.defer(&scope, u32::MAX, false).await);
        let after_max = clock(owner).await;
        let maximum = schedule(owner, &scope).await;
        let span = TimeDelta::seconds(i64::from(u32::MAX));
        assert!(maximum.0 >= before_max + span && maximum.0 <= after_max + span);
        assert!(assert_wait(owner, pool, &scope, maximum.0).await > i32::MAX as u64);
        checked(
            PgWorkspaceDirectory::new(pool.clone())
                .defer(&scope, 0, false)
                .await,
        );
        assert_eq!(maximum, schedule(owner, &scope).await);

        // Blocking wins over both a long wait and later nonblocking failures.
        checked(directory.defer(&scope, 1, true).await);
        let restarted = PgWorkspaceDirectory::new(pool.clone());
        assert_eq!(
            restarted.begin_attempt(&scope, 300).await,
            Ok(DirectoryGate::Blocked)
        );
        checked(restarted.defer(&scope, 1, false).await);
        assert_eq!(schedule(owner, &scope).await, (maximum.0, true));
        assert_eq!(baseline, evidence(owner, &scope).await);
        // Even an elapsed deadline does not clear the separately persisted block.
        checked(sqlx::query("UPDATE workspace_directory_schedule SET next_attempt_at=clock_timestamp()-interval '1 second'
            WHERE workspace_id=$1").bind(scope.workspace_id).execute(owner).await);
        assert_eq!(
            PgWorkspaceDirectory::new(pool.clone())
                .begin_attempt(&scope, 300)
                .await,
            Ok(DirectoryGate::Blocked)
        );
        let blocked = schedule(owner, &scope).await;

        // Target/config checks precede a blocked/wait result, and cannot mutate
        // the schedule or successful evidence when the supplied binding is wrong.
        let mut invalid = scope.clone();
        invalid.channel_id = Uuid::nil();
        assert_eq!(
            directory.begin_attempt(&invalid, 300).await,
            Err(DirectoryError::Configuration)
        );
        for interval in [0, 86401] {
            assert_eq!(
                directory.begin_attempt(&scope, interval).await,
                Err(DirectoryError::Configuration)
            );
        }
        let mut wrong_team = scope.clone();
        wrong_team.team_id = "TWRONG".into();
        let mut wrong_channel = scope.clone();
        wrong_channel.channel_slack_id = "CWRONG".into();
        let mut missing = scope.clone();
        missing.channel_id = Uuid::new_v4();
        for wrong in [&wrong_team, &wrong_channel, &missing] {
            assert_eq!(
                directory.begin_attempt(wrong, 300).await,
                Err(DirectoryError::Rejected)
            );
            assert_eq!(
                directory.defer(wrong, 1, false).await,
                Err(DirectoryError::Rejected)
            );
        }
        assert_eq!(blocked, schedule(owner, &scope).await);
        assert_eq!(baseline, evidence(owner, &scope).await);
        checked(
            sqlx::query("UPDATE workspace_directory_state SET enabled=false WHERE workspace_id=$1")
                .bind(scope.workspace_id)
                .execute(owner)
                .await,
        );
        assert_eq!(
            directory.begin_attempt(&scope, 300).await,
            Err(DirectoryError::Rejected)
        );
        assert_eq!(blocked, schedule(owner, &scope).await);

        let denied = seed_target(owner, "SCHEDULEDENIED").await;
        checked(
            sqlx::query("UPDATE collection_targets SET enabled=false WHERE workspace_id=$1")
                .bind(denied.workspace_id)
                .execute(owner)
                .await,
        );
        assert_eq!(
            directory.begin_attempt(&denied, 300).await,
            Err(DirectoryError::Rejected)
        );
        checked(
            sqlx::query("UPDATE collection_targets SET enabled=true WHERE workspace_id=$1")
                .bind(denied.workspace_id)
                .execute(owner)
                .await,
        );
        checked(
            sqlx::query("UPDATE workspaces SET state='disabled' WHERE id=$1")
                .bind(denied.workspace_id)
                .execute(owner)
                .await,
        );
        assert_eq!(
            directory.begin_attempt(&denied, 300).await,
            Err(DirectoryError::Rejected)
        );
        let absent: bool = checked(sqlx::query_scalar(
            "SELECT NOT EXISTS(SELECT 1 FROM workspace_directory_schedule WHERE workspace_id=$1)")
            .bind(denied.workspace_id).fetch_one(owner).await);
        assert!(absent, "rejected target acquired a directory schedule");

        // With no directory evidence yet, a valid alternate collected channel
        // still cannot take over the first channel's durable retry row.
        let bound = seed_target(owner, "SCHEDULEBINDING").await;
        assert_eq!(
            directory.begin_attempt(&bound, 300).await,
            Ok(DirectoryGate::Ready)
        );
        let bound_before = schedule(owner, &bound).await;
        let mut alternate = bound.clone();
        alternate.channel_id = Uuid::new_v4();
        alternate.channel_slack_id = "CSCHEDULEALTERNATE".into();
        checked(
            sqlx::query(
                "INSERT INTO channels(id,workspace_id,slack_channel_id,name,kind,collected)
            VALUES($1,$2,$3,'synthetic-alternate','public',true)",
            )
            .bind(alternate.channel_id)
            .bind(alternate.workspace_id)
            .bind(&alternate.channel_slack_id)
            .execute(owner)
            .await,
        );
        checked(
            sqlx::query(
                "INSERT INTO collection_targets(workspace_id,channel_id,enabled,approved_scope)
            VALUES($1,$2,true,'messages')",
            )
            .bind(alternate.workspace_id)
            .bind(alternate.channel_id)
            .execute(owner)
            .await,
        );
        assert_eq!(
            directory.begin_attempt(&alternate, 300).await,
            Err(DirectoryError::Rejected)
        );
        assert_eq!(
            directory.defer(&alternate, 1, false).await,
            Err(DirectoryError::Rejected)
        );
        assert_eq!(bound_before, schedule(owner, &bound).await);
        let no_evidence = evidence(owner, &bound).await;
        assert!(no_evidence["directory"].is_null() && no_evidence["sync"].is_null());
        assert!(
            no_evidence["accounts"]
                .as_array()
                .expect("account array missing")
                .is_empty()
        );
        assert!(
            no_evidence["memberships"]
                .as_array()
                .expect("membership array missing")
                .is_empty()
        );
    }
}

/// Exercise real RS256 verification and the production router/session adapter.
/// Only the OIDC HTTP transport is replaced; keys and all claims are synthetic.
mod signed_oidc {
    use super::*;
    use archive_auth::{
        CALLBACK_PATH, SLACK_AUTHORIZE_URL, SLACK_ISSUER, SLACK_JWKS_URL, SLACK_TOKEN_URL,
        credentials::SlackOidcCredentials,
        login::{LoginConfig, LoginService},
        oidc::{OidcHttpTransport, SlackOidcProvider},
        web,
    };
    use async_trait::async_trait;
    use axum::{
        Router,
        body::{Body, to_bytes},
        extract::Request,
        http::header,
        response::Response,
    };
    use openidconnect::{
        AccessToken, AdditionalClaims, HttpRequest, HttpResponse, IdToken, IdTokenClaims,
        JsonWebKeyId, PrivateSigningKey,
        core::{
            CoreGenderClaim, CoreJsonWebKeySet, CoreJweContentEncryptionAlgorithm,
            CoreJwsSigningAlgorithm, CoreRsaPrivateSigningKey,
        },
        http,
        url::{Url, form_urlencoded},
    };
    use rsa::pkcs1::{EncodeRsaPrivateKey, LineEnding};
    use serde::{Deserialize, Serialize};
    use serde_json::json;
    use std::{
        collections::BTreeMap,
        sync::{Arc, Mutex},
    };
    use tower::ServiceExt;

    const PUBLIC: &str = "https://directory-synthetic.example.invalid";
    const CLIENT: &str = "100000.200000";
    const SECRET: &str = "synthetic-directory-client-secret";
    const CODE: &str = "synthetic-directory-code+&=encoded";
    const ACCESS: &str = "synthetic-directory-access";

    struct Transport {
        token: Mutex<Option<Vec<u8>>>,
        keys: Vec<u8>,
    }

    #[async_trait]
    impl OidcHttpTransport for Transport {
        async fn execute(&self, request: HttpRequest) -> Result<HttpResponse, AuthError> {
            let bytes =
                if request.method() == http::Method::POST && request.uri() == SLACK_TOKEN_URL {
                    let redirect = format!("{PUBLIC}{CALLBACK_PATH}");
                    let expected = form(&[
                        ("grant_type", "authorization_code"),
                        ("code", CODE),
                        ("client_id", CLIENT),
                        ("client_secret", SECRET),
                        ("redirect_uri", &redirect),
                    ]);
                    assert!(
                        request.body().as_slice() == expected.as_bytes(),
                        "unexpected OIDC form"
                    );
                    checked(self.token.lock())
                        .take()
                        .expect("synthetic token missing")
                } else if request.method() == http::Method::GET && request.uri() == SLACK_JWKS_URL {
                    self.keys.clone()
                } else {
                    panic!("unexpected synthetic OIDC endpoint");
                };
            Ok(checked(
                http::Response::builder()
                    .status(200)
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(bytes),
            ))
        }
    }

    #[derive(Clone, Debug, Deserialize, Serialize)]
    struct Claims {
        #[serde(rename = "https://slack.com/team_id")]
        team: String,
        #[serde(rename = "https://slack.com/user_id")]
        user: String,
    }
    impl AdditionalClaims for Claims {}
    type SignedToken = IdToken<
        Claims,
        CoreGenderClaim,
        CoreJweContentEncryptionAlgorithm,
        CoreJwsSigningAlgorithm,
    >;

    struct Browser {
        app: Router,
        team: String,
        transport: Arc<Transport>,
        key: CoreRsaPrivateSigningKey,
    }

    impl Browser {
        async fn new(pool: &PgPool, team: &str) -> Self {
            let private = checked(rsa::RsaPrivateKey::new(&mut rand_08::rngs::OsRng, 2048));
            let pem = checked(private.to_pkcs1_pem(LineEnding::LF));
            let key = checked(CoreRsaPrivateSigningKey::from_pem(
                &pem,
                Some(JsonWebKeyId::new("synthetic-directory-key".into())),
            ));
            let transport = Arc::new(Transport {
                token: Mutex::new(None),
                keys: checked(serde_json::to_vec(&CoreJsonWebKeySet::new(vec![
                    key.as_verification_key(),
                ]))),
            });
            let provider = checked(SlackOidcProvider::with_transport(
                checked(SlackOidcCredentials::new(CLIENT.into(), SECRET.into())),
                &format!("{PUBLIC}{CALLBACK_PATH}"),
                transport.clone(),
            ));
            let service = Arc::new(checked(LoginService::new(
                Arc::new(provider),
                LoginConfig {
                    allowed_teams: [team.to_owned()].into(),
                    ..LoginConfig::default()
                },
            )));
            let app = checked(
                slacklogger::browser_entry::router(
                    checked(PgStore::new(pool.clone(), vec![29; 32])),
                    service,
                    PUBLIC,
                )
                .await,
            );
            Self {
                app,
                team: team.into(),
                transport,
                key,
            }
        }

        async fn proof(&self, team: &str, user: &str, callback_status: u16) -> Option<String> {
            let started = send(&self.app, request("POST", "/auth/slack/start", "", ""), 303).await;
            let binding = cookie(&started, web::BROWSER_COOKIE);
            let mut url = checked(Url::parse(checked(
                started.headers()[header::LOCATION].to_str(),
            )));
            let params: BTreeMap<_, _> = url.query_pairs().into_owned().collect();
            assert!(params.get("client_id").is_some_and(|v| v == CLIENT));
            assert!(
                params
                    .get("response_mode")
                    .is_some_and(|v| v == "form_post")
            );
            assert!(
                params
                    .get("redirect_uri")
                    .is_some_and(|v| v == &format!("{PUBLIC}{CALLBACK_PATH}"))
            );
            url.set_query(None);
            assert!(url.as_str() == SLACK_AUTHORIZE_URL);
            let state = params.get("state").expect("synthetic state missing");
            let nonce = params.get("nonce").expect("synthetic nonce missing");
            let now = Utc::now().timestamp();
            let claims: IdTokenClaims<Claims, CoreGenderClaim> = checked(serde_json::from_value(
                json!({
                    "iss": SLACK_ISSUER, "aud": CLIENT, "sub": user, "exp": now + 300, "iat": now,
                    "nonce": nonce, "https://slack.com/team_id": team, "https://slack.com/user_id": user
                }),
            ));
            let jwt = checked(SignedToken::new(
                claims,
                &self.key,
                CoreJwsSigningAlgorithm::RsaSsaPkcs1V15Sha256,
                Some(&AccessToken::new(ACCESS.into())),
                None,
            ))
            .to_string();
            assert!(checked(self.transport.token.lock()).is_none());
            *checked(self.transport.token.lock()) = Some(checked(serde_json::to_vec(&json!({
                "id_token": jwt, "access_token": ACCESS, "token_type": "Bearer"
            }))));
            let callback = send(
                &self.app,
                request(
                    "POST",
                    CALLBACK_PATH,
                    "",
                    &form(&[("state", state), ("code", CODE)]),
                ),
                callback_status,
            )
            .await;
            assert!(
                checked(self.transport.token.lock()).is_none(),
                "signed exchange not consumed"
            );
            if callback_status != 303 {
                assert!(!callback.headers().contains_key(header::SET_COOKIE));
                return None;
            }
            assert!(callback.headers()[header::LOCATION] == "/auth/slack/finish");
            assert_eq!(
                callback
                    .headers()
                    .get_all(header::SET_COOKIE)
                    .iter()
                    .count(),
                1
            );
            let proof = format!("{binding}; {}", cookie(&callback, web::STATE_COOKIE));
            let finished = send(
                &self.app,
                request("GET", "/auth/slack/finish", &proof, ""),
                200,
            )
            .await;
            assert!(!finished.headers().contains_key(header::SET_COOKIE));
            let html = checked(to_bytes(finished.into_body(), 65536).await);
            assert!(checked(std::str::from_utf8(&html)).contains("/auth/slack/complete"));
            Some(proof)
        }

        async fn login(&self, user: &str, status: u16) -> Option<String> {
            // A 303 signed callback must succeed even for rejected DB admissions.
            let proof = self
                .proof(&self.team, user, 303)
                .await
                .expect("verified proof missing");
            let response = send(
                &self.app,
                request("POST", "/auth/slack/complete", &proof, ""),
                status,
            )
            .await;
            let session = if status == 204 {
                let session = cookie(&response, web::SESSION_COOKIE);
                assert!(checked(to_bytes(response.into_body(), 4096).await).is_empty());
                Some(session)
            } else {
                assert!(!response.headers().contains_key(header::SET_COOKIE));
                None
            };
            let replay = send(
                &self.app,
                request("POST", "/auth/slack/complete", &proof, ""),
                400,
            )
            .await;
            assert!(!replay.headers().contains_key(header::SET_COOKIE));
            session
        }
    }

    fn form(pairs: &[(&str, &str)]) -> String {
        form_urlencoded::Serializer::new(String::new())
            .extend_pairs(pairs.iter().copied())
            .finish()
    }

    fn request(method: &str, path: &str, cookies: &str, body: &str) -> Request {
        let callback = path == CALLBACK_PATH;
        let mut builder = Request::builder()
            .method(method)
            .uri(path)
            .header(header::ORIGIN, if callback { SLACK_ISSUER } else { PUBLIC })
            .header(
                "sec-fetch-site",
                if callback {
                    "cross-site"
                } else {
                    "same-origin"
                },
            );
        if !cookies.is_empty() {
            builder = builder.header(header::COOKIE, cookies);
        }
        if method == "POST" {
            builder = builder.header(
                header::CONTENT_TYPE,
                if callback {
                    "application/x-www-form-urlencoded"
                } else {
                    "application/json"
                },
            );
        }
        checked(builder.body(Body::from(body.to_owned())))
    }

    fn cookie(response: &Response, name: &str) -> String {
        let prefix = format!("{name}=");
        let raw = response
            .headers()
            .get_all(header::SET_COOKIE)
            .iter()
            .map(|value| checked(value.to_str()))
            .find(|value| value.starts_with(&prefix))
            .expect("expected synthetic cookie missing");
        assert!(raw.contains("; Secure; HttpOnly; Path=/; SameSite=Lax;"));
        raw.split(';')
            .next()
            .expect("synthetic cookie pair missing")
            .to_owned()
    }

    async fn send(app: &Router, request: Request, status: u16) -> Response {
        let response = checked(checked(
            tokio::time::timeout(Duration::from_secs(20), app.clone().oneshot(request)).await,
        ));
        assert_eq!(
            response.status().as_u16(),
            status,
            "synthetic OIDC/API status mismatch"
        );
        assert!(
            response
                .headers()
                .get(header::CACHE_CONTROL)
                .is_some_and(|value| value == "no-store")
        );
        response
    }

    async fn api(browser: &Browser, path: &str, cookie: &str, status: u16) -> Value {
        let response = send(&browser.app, request("GET", path, cookie, ""), status).await;
        checked(serde_json::from_slice(&checked(
            to_bytes(response.into_body(), 65536).await,
        )))
    }

    async fn membership_for(
        owner: &PgPool,
        store: &PgMembershipSync,
        scope: &DirectoryScope,
        user: &str,
    ) {
        // Advance only this synthetic target's scheduler, instead of sleeping.
        checked(sqlx::query("UPDATE membership_sync_state SET next_attempt_at=clock_timestamp() WHERE workspace_id=$1")
            .bind(scope.workspace_id).execute(owner).await);
        let current = checked(store.load_directory_scope(scope).await)
            .expect("signed directory scope missing");
        let attempt = checked(store.begin(&current).await);
        let proof = checked(CompleteMembershipSnapshot::new(
            &attempt,
            [user.to_owned()].into(),
            1,
        ));
        checked(store.commit(&attempt, &proof).await);
    }

    pub(super) async fn acceptance(
        owner: &PgPool,
        directory: &PgWorkspaceDirectory,
        membership: &PgMembershipSync,
        web_pool: &PgPool,
    ) {
        let scope = seed_target(owner, "SIGNEDDIRECTORY").await;
        let users = ["UALPHA", "UBETA"];
        let first = snapshot(owner, &scope, &users).await;
        let report = checked(directory.reconcile(&first, 900, 300).await);
        assert_eq!((report.registered, report.eligible), (2, 2));
        let viewers =
            checked(membership.load_directory_scope(&scope).await).expect("new identities missing");
        assert_eq!(viewers.viewers.len(), 2);
        assert_ne!(
            viewers.viewers[0].principal_id,
            viewers.viewers[1].principal_id
        );
        membership_for(owner, membership, &scope, users[0]).await;
        let browser = Browser::new(web_pool, &scope.team_id).await;
        let alpha = browser
            .login(users[0], 204)
            .await
            .expect("alpha cookie missing");
        let beta = browser
            .login(users[1], 204)
            .await
            .expect("beta cookie missing");
        assert!(alpha != beta, "distinct accounts shared a session");
        let channels = format!("/api/v1/workspaces/{}/channels", scope.workspace_id);
        for (index, session) in [&alpha, &beta].into_iter().enumerate() {
            let viewer = viewers
                .viewers
                .iter()
                .find(|v| v.slack_user_id == users[index])
                .expect("viewer missing");
            let me = api(&browser, "/api/v1/me", session, 200).await;
            assert!(me["id"] == viewer.principal_id.to_string());
            assert!(me["slack_account"]["user_id"] == users[index]);
            assert!(me["slack_account"]["team_id"] == scope.team_id);
            assert!(me["slack_account"]["workspace_id"] == scope.workspace_id.to_string());
            let visible = me["workspaces"].as_array().expect("workspaces missing");
            assert_eq!(visible.len(), usize::from(index == 0));
            if index == 0 {
                assert!(visible[0]["id"] == scope.workspace_id.to_string());
            }
            let raw = session.split_once('=').expect("session pair missing").1;
            let digest = checked(session_digest(raw));
            let binding: (Uuid, Uuid, Uuid) = checked(sqlx::query_as(
                "SELECT principal_id,browser_workspace_id,slack_identity_link_id FROM sessions WHERE token_digest=$1")
                .bind(digest.as_slice()).fetch_one(owner).await);
            assert_eq!(
                binding,
                (
                    viewer.principal_id,
                    scope.workspace_id,
                    viewer.identity_link_id
                )
            );
        }
        let visible = api(&browser, &channels, &alpha, 200).await;
        assert_eq!(
            visible["items"].as_array().expect("channels missing").len(),
            1
        );
        assert!(visible["items"][0]["id"] == scope.channel_id.to_string());
        api(&browser, &channels, &beta, 404).await;
        // Current membership changes affect the same genuinely issued cookies.
        membership_for(owner, membership, &scope, users[1]).await;
        api(&browser, &channels, &alpha, 404).await;
        let visible = api(&browser, &channels, &beta, 200).await;
        assert_eq!(
            visible["items"].as_array().expect("channels missing").len(),
            1
        );
        assert!(visible["items"][0]["id"] == scope.channel_id.to_string());
        let alpha_me = api(&browser, "/api/v1/me", &alpha, 200).await;
        let beta_me = api(&browser, "/api/v1/me", &beta, 200).await;
        assert!(
            alpha_me["workspaces"]
                .as_array()
                .expect("alpha workspaces missing")
                .is_empty()
        );
        assert_eq!(
            beta_me["workspaces"]
                .as_array()
                .expect("beta workspaces missing")
                .len(),
            1
        );
        assert!(beta_me["workspaces"][0]["id"] == scope.workspace_id.to_string());

        let foreign = seed_target(owner, "SIGNEDFOREIGN").await;
        seed_identity(owner, &foreign, users[0]).await;
        let foreign_browser = Browser::new(web_pool, &foreign.team_id).await;
        // Team mode rejects both issuance and an old cookie when both directory
        // tables are empty for the workspace; legacy mode remains explicit.
        assert!(foreign_browser.login(users[0], 400).await.is_none());
        let legacy_digest = session(owner, &foreign, users[0]).await;
        let legacy_sessions = PgBrowserSessions::new(web_pool.clone());
        assert!(legacy_sessions.authenticate(&legacy_digest).await.is_ok());
        let restricted = PgBrowserSessions::new(web_pool.clone())
            .require_directory_for_teams(&[foreign.team_id.clone()].into());
        assert_eq!(
            restricted.authenticate(&legacy_digest).await.err(),
            Some(AuthError::Rejected)
        );

        checked(
            directory
                .reconcile(&snapshot(owner, &foreign, &[users[0]]).await, 900, 300)
                .await,
        );
        membership_for(owner, membership, &foreign, users[0]).await;
        let foreign_cookie = foreign_browser
            .login(users[0], 204)
            .await
            .expect("foreign cookie missing");
        api(&foreign_browser, "/api/v1/me", &foreign_cookie, 200).await;
        // A genuinely valid cookie from another configured team must not pass
        // this router merely because both teams share the same database.
        api(&browser, "/api/v1/me", &foreign_cookie, 401).await;
        assert!(
            browser
                .proof(&foreign.team_id, users[0], 400)
                .await
                .is_none()
        );
        api(
            &browser,
            &format!("/api/v1/workspaces/{}/channels", foreign.workspace_id),
            &alpha,
            404,
        )
        .await;
        // Also reject an enabled legacy link/policy with no directory account.
        seed_identity(owner, &scope, "ULEGACY").await;
        let count: i64 = checked(
            sqlx::query_scalar("SELECT count(*) FROM sessions")
                .fetch_one(owner)
                .await,
        );
        for user in ["UUNREGISTERED", "ULEGACY"] {
            assert!(browser.login(user, 400).await.is_none());
        }
        let after: i64 = checked(
            sqlx::query_scalar("SELECT count(*) FROM sessions")
                .fetch_one(owner)
                .await,
        );
        assert_eq!(count, after, "denied issuance persisted a session");

        checked(sqlx::query("UPDATE workspace_directory_accounts SET observed_at=clock_timestamp()-interval '1000 seconds',
            fresh_until=clock_timestamp()-interval '100 seconds' WHERE workspace_id=$1")
            .bind(scope.workspace_id).execute(owner).await);
        checked(sqlx::query("UPDATE workspace_directory_state SET observed_at=statement_timestamp()-interval '1000 seconds',
            fresh_until=statement_timestamp()-interval '1000 seconds'+freshness_seconds*interval '1 second' WHERE workspace_id=$1")
            .bind(scope.workspace_id).execute(owner).await);
        for (user, cookie) in users.iter().zip([&alpha, &beta]) {
            api(&browser, "/api/v1/me", cookie, 401).await;
            assert!(browser.login(user, 400).await.is_none());
        }
        let refreshed = snapshot(owner, &scope, &users).await;
        checked(directory.reconcile(&refreshed, 900, 300).await);
        for cookie in [&alpha, &beta] {
            api(&browser, "/api/v1/me", cookie, 401).await;
        }
        let fresh_alpha = browser
            .login(users[0], 204)
            .await
            .expect("renewed alpha missing");
        let fresh_beta = browser
            .login(users[1], 204)
            .await
            .expect("renewed beta missing");
        let removed = snapshot(owner, &scope, &[users[0]]).await;
        checked(directory.reconcile(&removed, 900, 300).await);
        api(&browser, "/api/v1/me", &fresh_beta, 401).await;
        assert!(browser.login(users[1], 400).await.is_none());
        api(&browser, "/api/v1/me", &fresh_alpha, 200).await;
        let returned = snapshot(owner, &scope, &users).await;
        checked(directory.reconcile(&returned, 900, 300).await);
        api(&browser, "/api/v1/me", &fresh_beta, 401).await;
        let returned_beta = browser
            .login(users[1], 204)
            .await
            .expect("returned beta missing");
        let beta_link = viewers
            .viewers
            .iter()
            .find(|v| v.slack_user_id == users[1])
            .expect("beta link missing");
        checked(
            PgBrowserSessions::new(owner.clone())
                .set_login_enabled(beta_link.identity_link_id, false)
                .await,
        );
        api(&browser, "/api/v1/me", &returned_beta, 401).await;
        assert!(browser.login(users[1], 400).await.is_none());
    }
}

#[tokio::test]
#[ignore = "requires fresh parent-provisioned PG17/TDE rollout fixture; --test-threads=1"]
async fn migration_rollout_from_15_to_19_with_owner_sql_boundaries() {
    checked(tokio::time::timeout(Duration::from_secs(300), migration_rollout::acceptance()).await);
}

/// Owner rollout 15 -> 19 on its own synthetic database. The committed 15-era seed
/// is migrated and left in place so scripts/verify-public-wsl.sh can run the generated
/// owner SQL against it. Every other mutation here rolls back. Only fixed
/// `rollout_diag step=<name> ok=<bool>` lines leave this test.
mod migration_rollout {
    use super::*;
    use std::borrow::Cow;

    const WORKSPACE: Uuid = Uuid::from_u128(0xB001);
    const TEAM: &str = "TSYNTHETIC01";
    const EXISTING: Uuid = Uuid::from_u128(0xA000);
    const EXISTING_SLACK: &str = "C00000000";
    const USER: &str = "UROLLOUT01";

    type Counts = (i64, i64, i64, i64, i64, i64);

    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct RolloutFixture {
        socket_dir: PathBuf,
        data_dir: PathBuf,
        database: String,
        owner_user: String,
    }

    #[track_caller]
    fn step(name: &'static str, ok: bool) {
        println!("rollout_diag step={name} ok={ok}");
        assert!(ok, "synthetic rollout check failed");
    }

    fn fixture(admission: &synthetic_postgres::Admission) -> RolloutFixture {
        assert!(
            std::env::var("SLACKLOGGER_ROLLOUT_SYNTHETIC")
                .ok()
                .as_deref()
                == Some("1")
        );
        let path = PathBuf::from(
            std::env::var_os("SLACKLOGGER_ROLLOUT_FIXTURE")
                .expect("explicit rollout fixture required"),
        );
        let cfg: RolloutFixture = checked(serde_json::from_slice(&admission.read_config(&path)));
        let root = path.parent().expect("fixture root required");
        admission.directory(root);
        admission.directories(&cfg.socket_dir, &cfg.data_dir);
        assert!(cfg.socket_dir == root.join("socket") && cfg.data_dir == root.join("pgdata"));
        assert!(cfg.owner_user == "slacklogger_rollout_owner");
        let suffix = cfg
            .database
            .strip_prefix("slacklogger_rollout_r")
            .expect("fixture identifier rejected");
        assert!((1..=3).contains(&suffix.len()) && suffix.bytes().all(|b| b.is_ascii_digit()));
        cfg
    }

    async fn connect_owner(
        admission: &synthetic_postgres::Admission,
        cfg: &RolloutFixture,
    ) -> PgPool {
        let options = PgConnectOptions::new_without_pgpass()
            .host(cfg.socket_dir.to_str().expect("fixture socket encoding"))
            .port(65432)
            .database(&cfg.database)
            .username(&cfg.owner_user)
            .password("")
            .ssl_mode(PgSslMode::Disable)
            .application_name("slacklogger-rollout-synthetic")
            .options([
                ("statement_timeout", "10000"),
                ("lock_timeout", "2000"),
                ("search_path", "public"),
            ])
            .disable_statement_logging();
        let pool = checked(
            PgPoolOptions::new()
                .max_connections(2)
                .acquire_timeout(Duration::from_secs(5))
                .connect_with(options)
                .await,
        );
        admission
            .identity(&pool, &cfg.database, &cfg.owner_user)
            .await;
        pool
    }

    /// Only row counts of the boundary tables and the public admission table.
    async fn counts<'e, X: sqlx::PgExecutor<'e>>(executor: X) -> Counts {
        checked(
            sqlx::query_as(
                "SELECT (SELECT count(*) FROM memberships),
                        (SELECT count(*) FROM membership_sync_state),
                        (SELECT count(*) FROM channel_grants),
                        (SELECT count(*) FROM sessions),
                        (SELECT count(*) FROM channels),
                        (SELECT count(*) FROM collection_targets)",
            )
            .fetch_one(executor)
            .await,
        )
    }

    /// Synthetic 15-era state: one directory-registered, collecting, enabled channel
    /// with a viewer, membership, sync configuration, session and schedule.
    async fn seed_15(owner: &PgPool) {
        let principal = Uuid::from_u128(0xC000);
        let link = Uuid::from_u128(0xD000);
        let mut tx = checked(owner.begin().await);
        checked(
            sqlx::query("INSERT INTO workspaces(id,slack_team_id,display_name) VALUES($1,$2,'synthetic-rollout')")
                .bind(WORKSPACE)
                .bind(TEAM)
                .execute(&mut *tx)
                .await,
        );
        checked(
            sqlx::query(
                "INSERT INTO channels(id,workspace_id,slack_channel_id,name,kind,collected)
                VALUES($1,$2,$3,'synthetic-existing','public',true)",
            )
            .bind(EXISTING)
            .bind(WORKSPACE)
            .bind(EXISTING_SLACK)
            .execute(&mut *tx)
            .await,
        );
        checked(
            sqlx::query("INSERT INTO collection_targets(workspace_id,channel_id,enabled,approved_scope,checked_at)
                VALUES($1,$2,true,'messages',clock_timestamp())")
                .bind(WORKSPACE)
                .bind(EXISTING)
                .execute(&mut *tx)
                .await,
        );
        checked(
            sqlx::query("INSERT INTO slack_users(workspace_id,slack_user_id,display_name) VALUES($1,$2,'synthetic-user')")
                .bind(WORKSPACE)
                .bind(USER)
                .execute(&mut *tx)
                .await,
        );
        checked(
            sqlx::query("INSERT INTO principals(id,display_name) VALUES($1,'synthetic-principal')")
                .bind(principal)
                .execute(&mut *tx)
                .await,
        );
        checked(
            sqlx::query("INSERT INTO slack_identity_links(id,principal_id,workspace_id,slack_user_id,verified_at)
                VALUES($1,$2,$3,$4,clock_timestamp()-interval '1 day')")
                .bind(link)
                .bind(principal)
                .bind(WORKSPACE)
                .bind(USER)
                .execute(&mut *tx)
                .await,
        );
        checked(
            sqlx::query("INSERT INTO browser_login_policies(slack_identity_link_id,enabled) VALUES($1,true)")
                .bind(link)
                .execute(&mut *tx)
                .await,
        );
        checked(
            sqlx::query("INSERT INTO memberships(workspace_id,channel_id,slack_user_id,state,checked_at,fresh_until,generation,source)
                VALUES($1,$2,$3,'active',clock_timestamp(),clock_timestamp()+interval '1 hour',0,$4)")
                .bind(WORKSPACE)
                .bind(EXISTING)
                .bind(USER)
                .bind(archive_core::membership::MEMBERSHIP_SOURCE)
                .execute(&mut *tx)
                .await,
        );
        checked(
            sqlx::query(
                "INSERT INTO workspace_directory_state
                (workspace_id,channel_id,source_team_id,source_channel_id,active,observed_at,
                 fresh_until,freshness_seconds,interval_seconds)
                VALUES($1,$2,$3,$4,false,statement_timestamp()-interval '10 seconds',
                 statement_timestamp()+interval '890 seconds',900,300)",
            )
            .bind(WORKSPACE)
            .bind(EXISTING)
            .bind(TEAM)
            .bind(EXISTING_SLACK)
            .execute(&mut *tx)
            .await,
        );
        checked(
            sqlx::query(
                "INSERT INTO workspace_directory_schedule
                (workspace_id,channel_id,source_team_id,source_channel_id,next_attempt_at,blocked)
                VALUES($1,$2,$3,$4,clock_timestamp()+interval '1 hour',true)",
            )
            .bind(WORKSPACE)
            .bind(EXISTING)
            .bind(TEAM)
            .bind(EXISTING_SLACK)
            .execute(&mut *tx)
            .await,
        );
        checked(
            sqlx::query("INSERT INTO workspace_directory_accounts
                (workspace_id,slack_user_id,source_team_id,identity_link_id,principal_id,eligible,observed_at,fresh_until)
                VALUES($1,$2,$3,$4,$5,false,statement_timestamp()-interval '10 seconds',statement_timestamp()+interval '890 seconds')")
                .bind(WORKSPACE)
                .bind(USER)
                .bind(TEAM)
                .bind(link)
                .bind(principal)
                .execute(&mut *tx)
                .await,
        );
        let scope = MembershipScope {
            workspace_id: WORKSPACE,
            channel_id: EXISTING,
            slack_team_id: TEAM.into(),
            slack_channel_id: EXISTING_SLACK.into(),
            viewers: vec![MembershipViewer {
                principal_id: principal,
                identity_link_id: link,
                slack_user_id: USER.into(),
            }],
        };
        checked(
            sqlx::query("INSERT INTO membership_sync_state
                (workspace_id,channel_id,source_team_id,source_channel_id,scope_json,scope_digest,
                 revision,enabled,freshness_seconds,interval_seconds,fence,next_attempt_at,blocked)
                VALUES($1,$2,$3,$4,$5,$6,$7,true,600,120,0,clock_timestamp()+interval '2 hours',true)")
                .bind(WORKSPACE)
                .bind(EXISTING)
                .bind(TEAM)
                .bind(EXISTING_SLACK)
                .bind(checked(serde_json::to_value(&scope)))
                .bind(checked(scope.fingerprint()).as_slice())
                .bind(Uuid::from_u128(0xE000))
                .execute(&mut *tx)
                .await,
        );
        checked(
            sqlx::query(
                "INSERT INTO sessions(id,principal_id,token_digest,expires_at,
                slack_identity_link_id,browser_workspace_id,browser_generation)
                SELECT $1,$2,$3,clock_timestamp()+interval '1 hour',$4,$5,generation
                FROM browser_login_policies WHERE slack_identity_link_id=$4",
            )
            .bind(Uuid::from_u128(0xF000))
            .bind(principal)
            .bind(vec![42_u8; 32])
            .bind(link)
            .bind(WORKSPACE)
            .execute(&mut *tx)
            .await,
        );
        checked(tx.commit().await);
    }

    pub(super) async fn acceptance() {
        let admission = synthetic_postgres::admit();
        let cfg = fixture(&admission);
        let owner = connect_owner(&admission, &cfg).await;
        admission.before_migrations(&owner, &cfg.data_dir).await;
        step("fresh_fixture", true);
        let mut old = sqlx::migrate!("../../migrations");
        old.migrations = Cow::Owned(old.iter().filter(|m| m.version <= 15).cloned().collect());
        checked(old.run(&owner).await);
        seed_15(&owner).await;
        let before = counts(&owner).await;
        step("seeded_15", before == (1, 1, 0, 1, 1, 1));

        checked(PgStore::migrate(&owner).await);
        admission.after_migrations(&owner, &cfg.owner_user).await;
        step("migrated_0019", true);
        step(
            "boundary_unchanged_by_0016_0019",
            counts(&owner).await == before,
        );

        let adopted: (String, String, bool) = checked(
            sqlx::query_as(
                "SELECT source_team_id,source_channel_id,enabled FROM workspace_directory_targets
                 WHERE workspace_id=$1 AND channel_id=$2",
            )
            .bind(WORKSPACE)
            .bind(EXISTING)
            .fetch_one(&owner)
            .await,
        );
        step(
            "legacy_binding_adopted_enabled",
            adopted == (TEAM.to_owned(), EXISTING_SLACK.to_owned(), true),
        );
        let columns: i64 = checked(
            sqlx::query_scalar(
                "SELECT count(*) FROM information_schema.columns WHERE table_schema='public' AND (
                    (table_name='workspace_directory_state'
                        AND column_name IN ('revision','account_evidence_complete','account_evidence_digest'))
                 OR (table_name='workspace_directory_accounts'
                        AND column_name IN ('account_kind','directory_revision')))",
            )
            .fetch_one(&owner)
            .await,
        );
        step("migration_0016_columns", columns == 5);
        let nullable: String = checked(
            sqlx::query_scalar(
                "SELECT is_nullable::text FROM information_schema.columns
                 WHERE table_schema='public' AND table_name='workspace_directory_state'
                   AND column_name='channel_id'",
            )
            .fetch_one(&owner)
            .await,
        );
        step("legacy_channel_pair_nullable", nullable == "YES");
        let triggers: i64 = checked(
            sqlx::query_scalar(
                "SELECT count(*) FROM pg_trigger WHERE NOT tgisinternal AND tgname IN
                 ('workspace_directory_targets_lock','workspace_directory_target_guard',
                  'workspace_directory_collection_stop')",
            )
            .fetch_one(&owner)
            .await,
        );
        step("migration_0016_triggers", triggers == 3);
        let tables: i64 = checked(
            sqlx::query_scalar(
                "SELECT count(*) FROM (VALUES ('slack_method_budget'),
                    ('public_collection_target_admissions'),('public_collector_schedule')) AS r(name)
                 WHERE to_regclass('public.' || r.name) IS NOT NULL",
            )
            .fetch_one(&owner)
            .await,
        );
        step("migrations_0017_0019_tables", tables == 3);
        let admissions: i64 = checked(
            sqlx::query_scalar("SELECT count(*) FROM public_collection_target_admissions")
                .fetch_one(&owner)
                .await,
        );
        step("admissions_empty_after_rollout", admissions == 0);

        // Collection stop (the trigger path also used by an operator's approval
        // change) must retire the directory target and the membership sync claim.
        let mut tx = checked(owner.begin().await);
        checked(
            sqlx::query("UPDATE collection_targets SET enabled=false WHERE workspace_id=$1 AND channel_id=$2")
                .bind(WORKSPACE)
                .bind(EXISTING)
                .execute(&mut *tx)
                .await,
        );
        let target_enabled: bool = checked(
            sqlx::query_scalar(
                "SELECT enabled FROM workspace_directory_targets WHERE workspace_id=$1 AND channel_id=$2",
            )
            .bind(WORKSPACE)
            .bind(EXISTING)
            .fetch_one(&mut *tx)
            .await,
        );
        step("stop_disables_directory_target", !target_enabled);
        let sync_enabled: bool = checked(
            sqlx::query_scalar(
                "SELECT enabled FROM membership_sync_state WHERE workspace_id=$1 AND channel_id=$2",
            )
            .bind(WORKSPACE)
            .bind(EXISTING)
            .fetch_one(&mut *tx)
            .await,
        );
        step("stop_disables_membership_sync", !sync_enabled);
        let member_state: String = checked(
            sqlx::query_scalar(
                "SELECT state FROM memberships WHERE workspace_id=$1 AND channel_id=$2",
            )
            .bind(WORKSPACE)
            .bind(EXISTING)
            .fetch_one(&mut *tx)
            .await,
        );
        step(
            "stop_inactivates_sync_memberships",
            member_state == "inactive",
        );
        checked(tx.rollback().await);
        step(
            "stop_rollback_restores_counts",
            counts(&owner).await == before,
        );

        // Equivalent of the generated body's ON CONFLICT DO NOTHING inserts, run twice.
        // The first pass adds exactly the new rows; the second adds none, and the
        // boundary tables never change.
        let mut tx = checked(owner.begin().await);
        let base = counts(&mut *tx).await;
        let mut after = Vec::new();
        for _ in 0..2 {
            for (index, slack) in [(1_u128, "C00000001"), (2_u128, "C00000002")] {
                checked(
                    sqlx::query("INSERT INTO channels(id,workspace_id,slack_channel_id,name,kind,archived,collected)
                        VALUES($1,$2,$3,'synthetic-new','public',false,true)
                        ON CONFLICT (workspace_id,slack_channel_id) DO NOTHING")
                        .bind(Uuid::from_u128(0xA000 + index))
                        .bind(WORKSPACE)
                        .bind(slack)
                        .execute(&mut *tx)
                        .await,
                );
                checked(
                    sqlx::query("INSERT INTO collection_targets(workspace_id,channel_id,approved_scope,enabled,checked_at)
                        VALUES($1,$2,'messages',false,clock_timestamp())
                        ON CONFLICT (workspace_id,channel_id) DO NOTHING")
                        .bind(WORKSPACE)
                        .bind(Uuid::from_u128(0xA000 + index))
                        .execute(&mut *tx)
                        .await,
                );
            }
            after.push(counts(&mut *tx).await);
        }
        step(
            "owner_insert_adds_new_channels_once",
            after[0].4 == base.4 + 2 && after[0].5 == base.5 + 2,
        );
        step("owner_insert_repeat_adds_nothing", after[1] == after[0]);
        step(
            "owner_insert_keeps_boundaries",
            after[1].0 == base.0
                && after[1].1 == base.1
                && after[1].2 == base.2
                && after[1].3 == base.3,
        );
        checked(tx.rollback().await);
        step(
            "insert_rollback_restores_counts",
            counts(&owner).await == before,
        );
    }
}
