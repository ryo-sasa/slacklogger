//! Focused storage/trigger regression tests. These do not fabricate a
//! VerifiedSlackIdentity or claim to test OIDC issuance: the parent integration
//! suite supplies the genuinely signed OIDC -> issue -> HTTP path.
//!
//! Explicitly ignored; the parent must provision and migrate a fresh database
//! named slacklogger_browser_m2_<32 lowercase hex digits>, plus a nonowner
//! browser role with the grants documented in migration 0012. No database URL
//! fallback, migration, role creation, cleanup, or real-provider connection here.

use archive_adapters::PgBrowserSessions;
use archive_auth::AuthError;
use archive_auth::session::{BrowserSessionStore, new_session_secret, session_digest};
use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
use sqlx::{ConnectOptions, PgPool};
use std::{net::IpAddr, str::FromStr};
use uuid::Uuid;

fn safe<T, E>(result: Result<T, E>) -> T {
    result.unwrap_or_else(|_| panic!("synthetic browser-session test operation failed"))
}

fn guarded_options(value: &str) -> Result<PgConnectOptions, &'static str> {
    let options = PgConnectOptions::from_str(value).map_err(|_| "invalid synthetic test URL")?;
    let host = options.get_host();
    if !host.starts_with('/') && !host.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback()) {
        return Err("synthetic database must use loopback or a Unix socket");
    }
    let suffix = options
        .get_database()
        .and_then(|name| name.strip_prefix("slacklogger_browser_m2_"))
        .ok_or("unique disposable database name required")?;
    if suffix.len() != 32
        || !suffix
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return Err("unique disposable database name required");
    }
    Ok(options.disable_statement_logging())
}

async fn fixture_session(owner: &PgPool, principal: Uuid, workspace: Uuid, link: Uuid) -> [u8; 32] {
    let secret = new_session_secret();
    let digest = safe(session_digest(&secret));
    safe(
        sqlx::query(
            "INSERT INTO public.sessions (id,principal_id,token_digest,expires_at, \
         slack_identity_link_id,browser_workspace_id,browser_generation) \
         SELECT $1,$2,$3,clock_timestamp()+interval '1 hour',$4,$5,generation \
         FROM public.browser_login_policies WHERE slack_identity_link_id=$4",
        )
        .bind(Uuid::new_v4())
        .bind(principal)
        .bind(digest.as_slice())
        .bind(link)
        .bind(workspace)
        .execute(owner)
        .await,
    );
    digest
}

#[test]
fn refuses_existing_or_remote_database_names() {
    let suffix = "0123456789abcdef0123456789abcdef";
    assert!(
        guarded_options(&format!(
            "postgresql://synthetic@127.0.0.1/slacklogger_browser_m2_{suffix}"
        ))
        .is_ok()
    );
    for url in [
        "postgresql://synthetic@127.0.0.1/postgres",
        "postgresql://synthetic@127.0.0.1/slacklogger_tde_test",
        "postgresql://synthetic@127.0.0.1/slacklogger_browser_m2_",
        "postgresql://synthetic@192.0.2.1/slacklogger_browser_m2_0123456789abcdef0123456789abcdef",
        "postgresql://synthetic@localhost/slacklogger_browser_m2_0123456789abcdef0123456789abcdef",
    ] {
        assert!(guarded_options(url).is_err());
    }
}

#[tokio::test]
#[ignore = "requires explicitly provisioned unique disposable synthetic PostgreSQL database"]
async fn browser_provenance_logout_and_administrative_invalidation() {
    assert!(
        std::env::var("SLACKLOGGER_BROWSER_TEST_OPT_IN").is_ok_and(|v| v == "disposable-synthetic")
    );
    let owner_options = safe(guarded_options(&safe(std::env::var(
        "SLACKLOGGER_BROWSER_TEST_OWNER_URL",
    ))));
    let browser_options = safe(guarded_options(&safe(std::env::var(
        "SLACKLOGGER_BROWSER_TEST_APP_URL",
    ))));
    assert!(owner_options.get_database() == browser_options.get_database());
    assert!(owner_options.get_host() == browser_options.get_host());
    assert!(owner_options.get_port() == browser_options.get_port());
    let owner = safe(
        PgPoolOptions::new()
            .max_connections(2)
            .connect_with(owner_options)
            .await,
    );
    let browser = safe(
        PgPoolOptions::new()
            .max_connections(2)
            .connect_with(browser_options)
            .await,
    );
    let manager = PgBrowserSessions::new(owner.clone());
    let sessions = PgBrowserSessions::new(browser.clone());
    safe(sessions.check_role().await);
    assert_eq!(manager.check_role().await, Err(AuthError::Configuration));

    let principal = Uuid::new_v4();
    let other_principal = Uuid::new_v4();
    let workspace = Uuid::new_v4();
    let link = Uuid::new_v4();
    let team = format!("T_SYNTHETIC_{}", Uuid::new_v4().simple());
    safe(sqlx::query("INSERT INTO public.principals(id,display_name) VALUES ($1,'synthetic'),($2,'synthetic')")
        .bind(principal).bind(other_principal).execute(&owner).await);
    safe(
        sqlx::query("INSERT INTO public.workspaces(id,slack_team_id) VALUES ($1,$2)")
            .bind(workspace)
            .bind(team)
            .execute(&owner)
            .await,
    );
    safe(
        sqlx::query(
            "INSERT INTO public.slack_users(workspace_id,slack_user_id) VALUES ($1,'U_SYNTHETIC')",
        )
        .bind(workspace)
        .execute(&owner)
        .await,
    );
    safe(sqlx::query("INSERT INTO public.slack_identity_links(id,principal_id,workspace_id,slack_user_id,verified_at) VALUES ($1,$2,$3,'U_SYNTHETIC',clock_timestamp())")
        .bind(link).bind(principal).bind(workspace).execute(&owner).await);
    assert_eq!(
        sessions.set_login_enabled(link, true).await,
        Err(AuthError::Configuration)
    );
    safe(manager.set_login_enabled(link, true).await);

    // An old bearer digest remains unusable as a browser session; browser
    // logout must not accidentally revoke that old-mode bearer row.
    let legacy = safe(session_digest(&new_session_secret()));
    safe(sqlx::query("INSERT INTO public.sessions(id,principal_id,token_digest,expires_at) VALUES ($1,$2,$3,clock_timestamp()+interval '1 hour')")
        .bind(Uuid::new_v4()).bind(principal).bind(legacy.as_slice()).execute(&owner).await);
    assert_eq!(
        sessions.authenticate(&legacy).await,
        Err(AuthError::Rejected)
    );
    safe(sessions.logout(&legacy).await);
    let untouched: bool = safe(
        sqlx::query_scalar("SELECT revoked_at IS NULL FROM public.sessions WHERE token_digest=$1")
            .bind(legacy.as_slice())
            .fetch_one(&owner)
            .await,
    );
    assert!(untouched);

    let digest = fixture_session(&owner, principal, workspace, link).await;
    let authenticated = safe(sessions.authenticate(&digest).await);
    assert!(
        authenticated.principal_id == principal
            && authenticated.workspace_id == workspace
            && authenticated.identity_link_id == link
    );
    safe(sessions.logout(&digest).await);
    safe(sessions.logout(&digest).await);
    safe(
        sqlx::query("UPDATE public.sessions SET revoked_at=NULL WHERE token_digest=$1")
            .bind(digest.as_slice())
            .execute(&browser)
            .await,
    );
    assert_eq!(
        sessions.authenticate(&digest).await,
        Err(AuthError::Rejected)
    );

    let digest = fixture_session(&owner, principal, workspace, link).await;
    safe(manager.set_login_enabled(link, false).await);
    safe(manager.set_login_enabled(link, false).await);
    safe(manager.set_login_enabled(link, true).await);
    assert_eq!(
        sessions.authenticate(&digest).await,
        Err(AuthError::Rejected)
    );

    let digest = fixture_session(&owner, principal, workspace, link).await;
    safe(
        sqlx::query("UPDATE public.principals SET status='disabled' WHERE id=$1")
            .bind(principal)
            .execute(&owner)
            .await,
    );
    safe(
        sqlx::query("UPDATE public.principals SET status='enabled' WHERE id=$1")
            .bind(principal)
            .execute(&owner)
            .await,
    );
    assert_eq!(
        sessions.authenticate(&digest).await,
        Err(AuthError::Rejected)
    );

    let digest = fixture_session(&owner, principal, workspace, link).await;
    safe(
        sqlx::query("UPDATE public.slack_identity_links SET principal_id=$2 WHERE id=$1")
            .bind(link)
            .bind(other_principal)
            .execute(&owner)
            .await,
    );
    safe(
        sqlx::query("UPDATE public.slack_identity_links SET principal_id=$2 WHERE id=$1")
            .bind(link)
            .bind(principal)
            .execute(&owner)
            .await,
    );
    safe(manager.set_login_enabled(link, true).await);
    assert_eq!(
        sessions.authenticate(&digest).await,
        Err(AuthError::Rejected)
    );

    let digest = fixture_session(&owner, principal, workspace, link).await;
    safe(
        sqlx::query("DELETE FROM public.browser_login_policies WHERE slack_identity_link_id=$1")
            .bind(link)
            .execute(&owner)
            .await,
    );
    safe(manager.set_login_enabled(link, true).await);
    assert_eq!(
        sessions.authenticate(&digest).await,
        Err(AuthError::Rejected)
    );

    let digest = fixture_session(&owner, principal, workspace, link).await;
    safe(sqlx::query("UPDATE public.sessions SET expires_at=clock_timestamp()-interval '1 second' WHERE token_digest=$1")
        .bind(digest.as_slice()).execute(&owner).await);
    assert_eq!(
        sessions.authenticate(&digest).await,
        Err(AuthError::Rejected)
    );

    let digest = fixture_session(&owner, other_principal, workspace, link).await;
    assert_eq!(
        sessions.authenticate(&digest).await,
        Err(AuthError::Rejected)
    );

    let digest = fixture_session(&owner, principal, workspace, link).await;
    safe(sqlx::query("UPDATE public.slack_users SET deleted=true WHERE workspace_id=$1 AND slack_user_id='U_SYNTHETIC'")
        .bind(workspace).execute(&owner).await);
    safe(sqlx::query("UPDATE public.slack_users SET deleted=false WHERE workspace_id=$1 AND slack_user_id='U_SYNTHETIC'")
        .bind(workspace).execute(&owner).await);
    safe(manager.set_login_enabled(link, true).await);
    assert_eq!(
        sessions.authenticate(&digest).await,
        Err(AuthError::Rejected)
    );

    let digest = fixture_session(&owner, principal, workspace, link).await;
    safe(sqlx::query("UPDATE public.slack_users SET bot_id='B_SYNTHETIC' WHERE workspace_id=$1 AND slack_user_id='U_SYNTHETIC'")
        .bind(workspace).execute(&owner).await);
    assert_eq!(
        sessions.authenticate(&digest).await,
        Err(AuthError::Rejected)
    );
    safe(sqlx::query("UPDATE public.slack_users SET bot_id=NULL WHERE workspace_id=$1 AND slack_user_id='U_SYNTHETIC'")
        .bind(workspace).execute(&owner).await);
    safe(manager.set_login_enabled(link, true).await);
    assert_eq!(
        sessions.authenticate(&digest).await,
        Err(AuthError::Rejected)
    );

    let digest = fixture_session(&owner, principal, workspace, link).await;
    safe(
        sqlx::query("UPDATE public.workspaces SET state='disabled' WHERE id=$1")
            .bind(workspace)
            .execute(&owner)
            .await,
    );
    safe(
        sqlx::query("UPDATE public.workspaces SET state='enabled' WHERE id=$1")
            .bind(workspace)
            .execute(&owner)
            .await,
    );
    safe(manager.set_login_enabled(link, true).await);
    assert_eq!(
        sessions.authenticate(&digest).await,
        Err(AuthError::Rejected)
    );

    let digest = fixture_session(&owner, principal, workspace, link).await;
    safe(
        sqlx::query("DELETE FROM public.slack_identity_links WHERE id=$1")
            .bind(link)
            .execute(&owner)
            .await,
    );
    assert_eq!(
        sessions.authenticate(&digest).await,
        Err(AuthError::Rejected)
    );
    safe(sessions.logout(&digest).await);
    browser.close().await;
    owner.close().await;
}
