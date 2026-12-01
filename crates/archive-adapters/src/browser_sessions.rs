//! Durable, explicitly approved Slack OIDC browser sessions.
//!
//! The browser pool is a nonowner archive reader with column-scoped session
//! INSERT and UPDATE(revoked_at). Call `check_role` before exposing the router.
//! Policy management uses a separate manager pool and is never an HTTP route.
//! See migration 0012 for the admission/trigger lock order and role grants.

use archive_auth::session::{
    BROWSER_LOGIN_MAX_LIFETIME, BrowserSessionPrincipal, BrowserSessionStore, IssuedBrowserSession,
    IssuedExtendedSession, extended_ttl_seconds, new_session_secret, session_digest,
};
use archive_auth::{AuthError, VerifiedSlackIdentity};
use async_trait::async_trait;
use sqlx::{PgPool, Postgres, Row, Transaction};
use std::collections::BTreeSet;
use std::time::Duration;
use uuid::Uuid;

const MAX_ACTIVE_SESSIONS: i64 = 32;
const ADMISSION_LOCK: &str = "SELECT pg_catalog.pg_advisory_xact_lock(1836217138, 120012)";

#[derive(Clone)]
pub struct PgBrowserSessions {
    pool: PgPool,
    require_directory: bool,
    directory_teams: Option<Vec<String>>,
}

impl PgBrowserSessions {
    /// Infallible configuration only; does not connect or perform admission.
    pub fn new(pool: PgPool) -> Self {
        Self {
            pool,
            require_directory: false,
            directory_teams: None,
        }
    }

    /// Team admission cannot fall back to legacy registrations when the
    /// directory has not been populated or has been administratively removed.
    pub fn require_directory(mut self) -> Self {
        self.require_directory = true;
        self
    }

    /// Also bind existing cookies to the teams admitted by this Web runtime.
    /// An empty set explicitly rejects every team.
    pub fn require_directory_for_teams(mut self, teams: &BTreeSet<String>) -> Self {
        self.require_directory = true;
        self.directory_teams = Some(teams.iter().cloned().collect());
        self
    }

    /// Reject owner, privileged, grant-capable and broad-writer connections.
    /// Checks all reachable memberships (including NOINHERIT/SET ROLE paths),
    /// table/column ACLs and PUBLIC/inherited effective privileges. This is an
    /// admission check, not a substitute for controlling later DBA grant changes.
    pub async fn check_role(&self) -> Result<(), AuthError> {
        let allowed: bool = sqlx::query_scalar(BROWSER_ROLE_ALLOWED)
            .fetch_one(&self.pool)
            .await
            .map_err(|_| AuthError::Unavailable)?;
        if allowed {
            Ok(())
        } else {
            Err(AuthError::Configuration)
        }
    }

    /// Administrative capability only: use a separate pool whose role has
    /// table-level SELECT, INSERT and UPDATE on browser_login_policies,
    /// schema USAGE and SELECT on slack_identity_links.
    /// Missing links fail closed. A missing policy is inserted explicitly;
    /// every update (including repeated disable) bumps generation and revokes
    /// all existing browser sessions via migration triggers. Enabling never
    /// restores sessions. This method does not change identity or membership.
    pub async fn set_login_enabled(
        &self,
        identity_link_id: Uuid,
        enabled: bool,
    ) -> Result<(), AuthError> {
        let mut tx = admission_transaction(&self.pool).await?;
        set_login_enabled_tx(&mut tx, identity_link_id, enabled).await?;
        tx.commit().await.map_err(|_| AuthError::Unavailable)
    }
}

/// Caller holds the common admission lock in a READ COMMITTED transaction.
/// Kept shared with the public manager method so composed operations retain the
/// same capability checks and trigger-driven revocation semantics.
pub(crate) async fn set_login_enabled_tx(
    tx: &mut Transaction<'_, Postgres>,
    identity_link_id: Uuid,
    enabled: bool,
) -> Result<(), AuthError> {
    let manager: bool = sqlx::query_scalar(
        "SELECT pg_catalog.has_table_privilege(current_user, \
         'public.browser_login_policies', 'SELECT') \
         AND pg_catalog.has_table_privilege(current_user, \
         'public.browser_login_policies', 'INSERT') \
         AND pg_catalog.has_table_privilege(current_user, \
         'public.browser_login_policies', 'UPDATE')",
    )
    .fetch_one(&mut **tx)
    .await
    .map_err(|_| AuthError::Unavailable)?;
    if !manager {
        return Err(AuthError::Configuration);
    }
    let exists: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM public.slack_identity_links WHERE id = $1)",
    )
    .bind(identity_link_id)
    .fetch_one(&mut **tx)
    .await
    .map_err(|_| AuthError::Unavailable)?;
    if !exists {
        return Err(AuthError::Rejected);
    }
    sqlx::query(
        "INSERT INTO public.browser_login_policies (slack_identity_link_id, enabled) \
         VALUES ($1, $2) ON CONFLICT (slack_identity_link_id) \
         DO UPDATE SET enabled = EXCLUDED.enabled",
    )
    .bind(identity_link_id)
    .bind(enabled)
    .execute(&mut **tx)
    .await
    .map_err(|_| AuthError::Unavailable)?;
    Ok(())
}

/// READ COMMITTED is explicit: a pool configured for repeatable-read must not
/// reuse a pre-lock snapshot after waiting for a management transaction.
async fn admission_transaction(pool: &PgPool) -> Result<Transaction<'_, Postgres>, AuthError> {
    let mut tx = pool.begin().await.map_err(|_| AuthError::Unavailable)?;
    sqlx::query("SET TRANSACTION ISOLATION LEVEL READ COMMITTED")
        .execute(&mut *tx)
        .await
        .map_err(|_| AuthError::Unavailable)?;
    sqlx::query("SET LOCAL lock_timeout = '5s'")
        .execute(&mut *tx)
        .await
        .map_err(|_| AuthError::Unavailable)?;
    sqlx::query("SET LOCAL statement_timeout = '10s'")
        .execute(&mut *tx)
        .await
        .map_err(|_| AuthError::Unavailable)?;
    sqlx::query(ADMISSION_LOCK)
        .execute(&mut *tx)
        .await
        .map_err(|_| AuthError::Unavailable)?;
    Ok(tx)
}

fn ttl_seconds(ttl: Duration) -> Result<i64, AuthError> {
    if ttl < Duration::from_secs(1) || ttl > Duration::from_secs(86_400) {
        return Err(AuthError::Configuration);
    }
    // Cookie Max-Age has whole-second precision; round down consistently.
    Ok(ttl.as_secs() as i64)
}

/// Every request's admission: provenance, enabled identity/principal/workspace,
/// login policy generation, directory registration, expiry and revocation.
const AUTHENTICATE_SQL: &str = "SELECT s.principal_id, s.browser_workspace_id AS workspace_id, \
                 s.slack_identity_link_id AS identity_link_id \
             FROM public.sessions s \
             JOIN public.slack_identity_links l ON l.id = s.slack_identity_link_id \
                 AND l.principal_id = s.principal_id AND l.workspace_id = s.browser_workspace_id \
             JOIN public.browser_login_policies a ON a.slack_identity_link_id = l.id \
                 AND a.generation = s.browser_generation \
             JOIN public.principals p ON p.id = s.principal_id \
             JOIN public.workspaces w ON w.id = s.browser_workspace_id \
             JOIN public.slack_users u ON u.workspace_id = l.workspace_id \
                 AND u.slack_user_id = l.slack_user_id \
             WHERE s.token_digest = $1 AND s.revoked_at IS NULL \
                 AND s.expires_at > clock_timestamp() AND p.status = 'enabled' \
                  AND w.state = 'enabled' AND a.enabled \
                  AND ($3::text[] IS NULL OR w.slack_team_id=ANY($3)) \
                  AND (NOT $2 OR EXISTS (SELECT 1 FROM public.workspace_directory_accounts d \
                      WHERE d.workspace_id=l.workspace_id AND d.slack_user_id=l.slack_user_id)) \
                  AND l.verified_at <= clock_timestamp() AND NOT u.deleted AND u.bot_id IS NULL \
                  AND (NOT EXISTS (SELECT 1 FROM public.workspace_directory_state ds \
                          WHERE ds.workspace_id=l.workspace_id) \
                      OR EXISTS (SELECT 1 FROM public.workspace_directory_accounts d \
                          WHERE d.workspace_id=l.workspace_id AND d.slack_user_id=l.slack_user_id)) \
                  AND NOT EXISTS (SELECT 1 FROM public.workspace_directory_accounts d \
                      WHERE ((d.workspace_id=l.workspace_id AND d.slack_user_id=l.slack_user_id) \
                          OR d.identity_link_id=l.id) AND NOT COALESCE((d.eligible \
                          AND d.workspace_id=l.workspace_id AND d.slack_user_id=l.slack_user_id \
                          AND d.source_team_id=w.slack_team_id AND d.identity_link_id=l.id \
                          AND d.principal_id=l.principal_id AND d.observed_at<=clock_timestamp() \
                          AND d.fresh_until>clock_timestamp() AND EXISTS \
                              (SELECT 1 FROM public.workspace_directory_state ds \
                               WHERE ds.workspace_id=d.workspace_id AND ds.enabled AND ds.active \
                                   AND ds.source_team_id=d.source_team_id \
                                   AND ds.fresh_until>clock_timestamp())),false)) \
                  AND NOT EXISTS (SELECT 1 FROM public.slack_identity_links other \
                     WHERE other.principal_id = l.principal_id \
                         AND other.workspace_id = l.workspace_id AND other.id <> l.id)";

#[async_trait]
impl BrowserSessionStore for PgBrowserSessions {
    async fn issue(
        &self,
        identity: &VerifiedSlackIdentity,
        ttl: Duration,
    ) -> Result<IssuedBrowserSession, AuthError> {
        let seconds = ttl_seconds(ttl)?;
        let mut tx = admission_transaction(&self.pool).await?;
        let row = sqlx::query(
            "SELECT l.id AS identity_link_id, l.principal_id, l.workspace_id, a.generation \
             FROM public.slack_identity_links l \
             JOIN public.workspaces w ON w.id = l.workspace_id \
             JOIN public.principals p ON p.id = l.principal_id \
             JOIN public.slack_users u ON u.workspace_id = l.workspace_id \
                 AND u.slack_user_id = l.slack_user_id \
             JOIN public.browser_login_policies a ON a.slack_identity_link_id = l.id \
             WHERE w.slack_team_id = $1 AND l.slack_user_id = $2 \
                  AND w.state = 'enabled' AND p.status = 'enabled' \
                  AND ($4::text[] IS NULL OR w.slack_team_id=ANY($4)) \
                  AND (NOT $3 OR EXISTS (SELECT 1 FROM public.workspace_directory_accounts d \
                      WHERE d.workspace_id=l.workspace_id AND d.slack_user_id=l.slack_user_id)) \
                 AND l.verified_at <= clock_timestamp() AND NOT u.deleted \
                  AND u.bot_id IS NULL AND a.enabled \
                  AND (NOT EXISTS (SELECT 1 FROM public.workspace_directory_state ds \
                          WHERE ds.workspace_id=l.workspace_id) \
                      OR EXISTS (SELECT 1 FROM public.workspace_directory_accounts d \
                          WHERE d.workspace_id=l.workspace_id AND d.slack_user_id=l.slack_user_id)) \
                  AND NOT EXISTS (SELECT 1 FROM public.workspace_directory_accounts d \
                      WHERE ((d.workspace_id=l.workspace_id AND d.slack_user_id=l.slack_user_id) \
                          OR d.identity_link_id=l.id) AND NOT COALESCE((d.eligible \
                          AND d.workspace_id=l.workspace_id AND d.slack_user_id=l.slack_user_id \
                          AND d.source_team_id=w.slack_team_id AND d.identity_link_id=l.id \
                          AND d.principal_id=l.principal_id AND d.observed_at<=clock_timestamp() \
                          AND d.fresh_until>clock_timestamp() AND EXISTS \
                              (SELECT 1 FROM public.workspace_directory_state ds \
                               WHERE ds.workspace_id=d.workspace_id AND ds.enabled AND ds.active \
                                   AND ds.source_team_id=d.source_team_id \
                                   AND ds.fresh_until>clock_timestamp())),false)) \
                  AND NOT EXISTS (SELECT 1 FROM public.slack_identity_links other \
                     WHERE other.principal_id = l.principal_id \
                         AND other.workspace_id = l.workspace_id AND other.id <> l.id)",
        )
        .bind(identity.team_id())
        .bind(identity.user_id())
        .bind(self.require_directory)
        .bind(&self.directory_teams)
        .fetch_optional(&mut *tx)
        .await
        .map_err(|_| AuthError::Unavailable)?
        .ok_or(AuthError::Rejected)?;
        let identity_link_id: Uuid = row
            .try_get("identity_link_id")
            .map_err(|_| AuthError::Unavailable)?;
        let principal_id: Uuid = row
            .try_get("principal_id")
            .map_err(|_| AuthError::Unavailable)?;
        let workspace_id: Uuid = row
            .try_get("workspace_id")
            .map_err(|_| AuthError::Unavailable)?;
        let generation: i64 = row
            .try_get("generation")
            .map_err(|_| AuthError::Unavailable)?;
        let count: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM public.sessions WHERE slack_identity_link_id = $1 \
             AND revoked_at IS NULL AND expires_at > clock_timestamp()",
        )
        .bind(identity_link_id)
        .fetch_one(&mut *tx)
        .await
        .map_err(|_| AuthError::Unavailable)?;
        if count >= MAX_ACTIVE_SESSIONS {
            return Err(AuthError::Capacity);
        }
        let secret = new_session_secret();
        let digest = session_digest(&secret)?;
        let issued = IssuedBrowserSession::new(secret, Duration::from_secs(seconds as u64))?;
        sqlx::query(
            "INSERT INTO public.sessions \
             (id, principal_id, token_digest, expires_at, slack_identity_link_id, \
              browser_workspace_id, browser_generation) \
             VALUES ($1, $2, $3, clock_timestamp() + $4 * interval '1 second', $5, $6, $7)",
        )
        .bind(Uuid::new_v4())
        .bind(principal_id)
        .bind(digest.as_slice())
        .bind(seconds as f64)
        .bind(identity_link_id)
        .bind(workspace_id)
        .bind(generation)
        .execute(&mut *tx)
        .await
        .map_err(|_| AuthError::Unavailable)?;
        tx.commit().await.map_err(|_| AuthError::Unavailable)?;
        // Secret leaves the adapter only after the digest's commit succeeds.
        Ok(issued)
    }

    async fn authenticate(&self, digest: &[u8; 32]) -> Result<BrowserSessionPrincipal, AuthError> {
        let row = sqlx::query(AUTHENTICATE_SQL)
            .bind(digest.as_slice())
            .bind(self.require_directory)
            .bind(&self.directory_teams)
            .fetch_optional(&self.pool)
            .await
            .map_err(|_| AuthError::Unavailable)?
            .ok_or(AuthError::Rejected)?;
        Ok(BrowserSessionPrincipal {
            principal_id: row
                .try_get("principal_id")
                .map_err(|_| AuthError::Unavailable)?,
            workspace_id: row
                .try_get("workspace_id")
                .map_err(|_| AuthError::Unavailable)?,
            identity_link_id: row
                .try_get("identity_link_id")
                .map_err(|_| AuthError::Unavailable)?,
        })
    }

    async fn logout(&self, digest: &[u8; 32]) -> Result<(), AuthError> {
        sqlx::query(
            "UPDATE public.sessions SET revoked_at = clock_timestamp() \
             WHERE token_digest = $1 AND slack_identity_link_id IS NOT NULL \
                 AND browser_workspace_id IS NOT NULL AND browser_generation IS NOT NULL \
                 AND revoked_at IS NULL",
        )
        .bind(digest.as_slice())
        .execute(&self.pool)
        .await
        .map_err(|_| AuthError::Unavailable)?;
        Ok(())
    }

    async fn issue_extended(
        &self,
        caller: &[u8; 32],
        ttl: Duration,
    ) -> Result<IssuedExtendedSession, AuthError> {
        let seconds = extended_ttl_seconds(ttl)?;
        let mut tx = admission_transaction(&self.pool).await?;
        // The caller passes the same admission as every request, under the lock.
        let admitted = sqlx::query(AUTHENTICATE_SQL)
            .bind(caller.as_slice())
            .bind(self.require_directory)
            .bind(&self.directory_teams)
            .fetch_optional(&mut *tx)
            .await
            .map_err(|_| AuthError::Unavailable)?
            .ok_or(AuthError::Rejected)?;
        let principal_id: Uuid = admitted
            .try_get("principal_id")
            .map_err(|_| AuthError::Unavailable)?;
        let workspace_id: Uuid = admitted
            .try_get("workspace_id")
            .map_err(|_| AuthError::Unavailable)?;
        let identity_link_id: Uuid = admitted
            .try_get("identity_link_id")
            .map_err(|_| AuthError::Unavailable)?;
        // Only a browser-login session may mint one. An extended session's
        // lifetime exceeds the browser maximum, so it can never renew itself.
        let caller_row = sqlx::query(
            "SELECT browser_generation, \
                 expires_at - created_at <= $2 * interval '1 second' AS browser_login \
             FROM public.sessions WHERE token_digest = $1 AND revoked_at IS NULL",
        )
        .bind(caller.as_slice())
        .bind(BROWSER_LOGIN_MAX_LIFETIME.as_secs() as f64)
        .fetch_optional(&mut *tx)
        .await
        .map_err(|_| AuthError::Unavailable)?
        .ok_or(AuthError::Rejected)?;
        let browser_login: bool = caller_row
            .try_get("browser_login")
            .map_err(|_| AuthError::Unavailable)?;
        if !browser_login {
            return Err(AuthError::Rejected);
        }
        let generation: i64 = caller_row
            .try_get("browser_generation")
            .map_err(|_| AuthError::Unavailable)?;
        let count: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM public.sessions WHERE slack_identity_link_id = $1 \
             AND revoked_at IS NULL AND expires_at > clock_timestamp()",
        )
        .bind(identity_link_id)
        .fetch_one(&mut *tx)
        .await
        .map_err(|_| AuthError::Unavailable)?;
        if count >= MAX_ACTIVE_SESSIONS {
            return Err(AuthError::Capacity);
        }
        let secret = new_session_secret();
        let digest = session_digest(&secret)?;
        let expires_at: String = sqlx::query_scalar(
            "INSERT INTO public.sessions \
             (id, principal_id, token_digest, expires_at, slack_identity_link_id, \
              browser_workspace_id, browser_generation) \
             VALUES ($1, $2, $3, clock_timestamp() + $4 * interval '1 second', $5, $6, $7) \
             RETURNING to_char(expires_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"')",
        )
        .bind(Uuid::new_v4())
        .bind(principal_id)
        .bind(digest.as_slice())
        .bind(seconds as f64)
        .bind(identity_link_id)
        .bind(workspace_id)
        .bind(generation)
        .fetch_one(&mut *tx)
        .await
        .map_err(|_| AuthError::Unavailable)?;
        let issued = IssuedExtendedSession::new(secret, expires_at)?;
        tx.commit().await.map_err(|_| AuthError::Unavailable)?;
        // Secret leaves the adapter only after the digest's commit succeeds.
        Ok(issued)
    }
}

// A least-privilege role may read archive tables, but only INSERT these seven
// session columns and the four attachment delivery log columns, and UPDATE
// revoked_at. The delivery log columns are not required: without them only
// attachment delivery fails. Table-level INSERT/UPDATE is rejected,
// as are column grants on other tables, grants with grant option, sequence write
// access, PG17+ MAINTAIN, schema creation, dangerous role attributes and executable SECURITY
// DEFINER routines. Qualified catalog/object names avoid search_path substitution.
const BROWSER_ROLE_ALLOWED: &str = r#"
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
                 'browser_workspace_id','browser_generation'))
            AND NOT (c.relname = 'file_access_log' AND c.attname IN
                ('workspace_id','principal_id','file_id','outcome')))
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
"#;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_lifetime_bounds_and_cookie_precision() {
        assert_eq!(ttl_seconds(Duration::ZERO), Err(AuthError::Configuration));
        assert_eq!(
            ttl_seconds(Duration::from_millis(999)),
            Err(AuthError::Configuration)
        );
        assert_eq!(ttl_seconds(Duration::from_secs(1)), Ok(1));
        assert_eq!(ttl_seconds(Duration::from_millis(1999)), Ok(1));
        assert_eq!(ttl_seconds(Duration::from_secs(86_400)), Ok(86_400));
        assert_eq!(
            ttl_seconds(Duration::from_millis(86_400_001)),
            Err(AuthError::Configuration)
        );
        assert_eq!(ttl_seconds(Duration::MAX), Err(AuthError::Configuration));
    }
}
