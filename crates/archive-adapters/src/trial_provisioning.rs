//! Explicit, content-free provisioning of one existing identity and public target.
//!
//! This administrator capability is never used by an HTTP route or worker.
//! All writes compose the existing policy/synchronization helpers in one bounded
//! READ COMMITTED transaction. Collection approval is explicit; revoke preserves
//! collection policy. No identities, verified timestamps or active memberships
//! are created here. Scope checks describe current DB policy, not a new permanent
//! channel restriction on the browser API.

use std::{future::Future, time::Duration};

use archive_auth::AuthError;
use archive_core::membership::{MEMBERSHIP_SOURCE, MembershipScope, MembershipSyncError};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sqlx::{PgPool, Postgres, Row, Transaction};
use uuid::Uuid;

use crate::{
    browser_sessions::set_login_enabled_tx,
    membership_sync::{
        configure_tx, disable_tx, matching_configuration_tx, validate_configuration,
    },
};

const DATABASE_DEADLINE: Duration = Duration::from_secs(10);
const ADMISSION_LOCK: &str = "SELECT pg_catalog.pg_advisory_xact_lock(1836217138, 120012)";
pub const LEGACY_MEMBERSHIP_SOURCE: &str = "slack-k22-owner-refresh";

#[derive(Clone, Copy, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CollectionAction {
    RequireEnabled,
    EnableMessages,
}

/// Strict version-1 spec, nested under the application document's `spec` field.
/// Deliberately not Debug: supplied identity values are not diagnostics.
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TrialSpec {
    pub scope: MembershipScope,
    pub collection_action: CollectionAction,
    pub freshness_seconds: u32,
    pub interval_seconds: u32,
}

impl TrialSpec {
    pub fn validate(&self) -> Result<(), TrialError> {
        validate_configuration(&self.scope, self.freshness_seconds, self.interval_seconds)
            .map_err(|_| TrialError::Configuration)?;
        if self.scope.viewers.len() != 1 {
            return Err(TrialError::Configuration);
        }
        Ok(())
    }
}

/// Separate, strict operator observation. Not a discovery result or a force flag.
/// Times retain PostgreSQL microsecond precision; no credentials or message data.
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LegacyExpectation {
    pub version: u32,
    pub database_identity_id: Uuid,
    pub scope: MembershipScope,
    pub source: String,
    pub generation: i64,
    pub state: String,
    pub checked_at: DateTime<Utc>,
    pub fresh_until: DateTime<Utc>,
}

impl LegacyExpectation {
    pub fn validate(&self, spec: &TrialSpec) -> Result<(), TrialError> {
        spec.validate()?;
        if self.version != 1
            || self.database_identity_id.is_nil()
            || self.scope != spec.scope
            || spec.collection_action != CollectionAction::RequireEnabled
            || self.source != LEGACY_MEMBERSHIP_SOURCE
            || !(0..i64::MAX).contains(&self.generation)
            || !matches!(self.state.as_str(), "active" | "inactive" | "unknown")
            || !self
                .checked_at
                .timestamp_subsec_nanos()
                .is_multiple_of(1_000)
            || !self
                .fresh_until
                .timestamp_subsec_nanos()
                .is_multiple_of(1_000)
        {
            return Err(TrialError::Configuration);
        }
        Ok(())
    }
}

/// Only fixed, content-free errors cross the administrative boundary.
#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
pub enum TrialError {
    #[error("trial_configuration_invalid")]
    Configuration,
    #[error("trial_administration_rejected")]
    Administration,
    #[error("trial_binding_rejected")]
    Binding,
    #[error("trial_scope_conflict")]
    ScopeConflict,
    #[error("trial_legacy_membership_conflict")]
    LegacyMembershipConflict,
    #[error("trial_legacy_expectation_rejected")]
    LegacyExpectation,
    #[error("trial_database_unavailable")]
    Unavailable,
}

/// Aggregate state only; no identifiers, source strings or database errors.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TrialReport {
    pub collection_enabled: bool,
    pub login_enabled: bool,
    pub sync_configured: bool,
    pub sync_enabled: bool,
}

#[derive(Clone)]
pub struct PgTrialProvisioning {
    pool: PgPool,
}

impl PgTrialProvisioning {
    /// Configuration only. Does not connect, grant privileges or migrate.
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    /// READ ONLY transaction, with no row locks or durable mutations. The common
    /// advisory lock stabilizes inspection against cooperating management/writers.
    /// Apply repeats every check; this report is not an authorization token.
    pub async fn inspect(&self, spec: &TrialSpec) -> Result<TrialReport, TrialError> {
        spec.validate()?;
        bounded(async {
            let mut tx = transaction(&self.pool, true).await?;
            administrator(&mut tx, spec, true).await?;
            let report = preflight(&mut tx, spec, false).await?;
            tx.commit().await.map_err(unavailable)?;
            Ok(report)
        })
        .await
    }

    /// Reapplying deliberately retires evidence and invalidates old sessions.
    /// The next complete worker snapshot is required before renewed access.
    pub async fn apply(&self, spec: &TrialSpec) -> Result<TrialReport, TrialError> {
        spec.validate()?;
        bounded(async {
            let mut tx = transaction(&self.pool, false).await?;
            administrator(&mut tx, spec, true).await?;
            let before = preflight(&mut tx, spec, true).await?;
            if spec.collection_action == CollectionAction::EnableMessages {
                // Existing incompatible approved_scope was rejected in preflight.
                // Bound values only; neither table/column names nor SQL come from config.
                sqlx::query(
                    "INSERT INTO public.collection_targets
                        (workspace_id, channel_id, approved_scope, enabled, checked_at)
                     VALUES ($1, $2, 'messages', true, clock_timestamp())
                     ON CONFLICT (workspace_id, channel_id) DO UPDATE SET
                        enabled = true, checked_at = clock_timestamp()",
                )
                .bind(spec.scope.workspace_id)
                .bind(spec.scope.channel_id)
                .execute(&mut *tx)
                .await
                .map_err(unavailable)?;
            }
            if before.sync_configured {
                disable_tx(&mut tx, &spec.scope)
                    .await
                    .map_err(membership_error)?;
            }
            configure_tx(
                &mut tx,
                &spec.scope,
                spec.freshness_seconds,
                spec.interval_seconds,
            )
            .await
            .map_err(membership_error)?;
            // Last mutation: a failure here also rolls back target approval and
            // evidence retirement. Triggers revoke sessions on every policy UPDATE.
            set_login_enabled_tx(&mut tx, spec.scope.viewers[0].identity_link_id, true)
                .await
                .map_err(browser_error)?;
            tx.commit().await.map_err(unavailable)?;
            Ok(TrialReport {
                collection_enabled: true,
                login_enabled: true,
                sync_configured: true,
                sync_enabled: true,
            })
        })
        .await
    }

    /// One-time owner-only transfer of the explicitly observed legacy row.
    /// The operator MUST first stop the legacy writer and drain in-flight work:
    /// that writer does not honor the advisory lock or the new source ownership.
    pub async fn adopt_legacy(
        &self,
        spec: &TrialSpec,
        expected: &LegacyExpectation,
    ) -> Result<TrialReport, TrialError> {
        expected.validate(spec)?;
        bounded(async {
            let mut tx = transaction(&self.pool, false).await?;
            legacy_owner(&mut tx).await?;
            administrator(&mut tx, spec, true).await?;
            // Identity/target DML is serialized by 0012/0013 admission triggers.
            // These three tables also admit direct legacy writes: stabilize the
            // singleton and absence checks, including phantom membership rows.
            // Readers continue; contending writers cause bounded wait/rollback.
            sqlx::query(
                "LOCK TABLE public.ingestion_ledger_database_identity,
                    public.memberships, public.membership_sync_state
                 IN SHARE ROW EXCLUSIVE MODE",
            )
            .execute(&mut *tx)
            .await
            .map_err(unavailable)?;
            let identity: Option<Uuid> = sqlx::query_scalar(
                "SELECT identity_id FROM public.ingestion_ledger_database_identity WHERE singleton",
            )
            .fetch_optional(&mut *tx)
            .await
            .map_err(unavailable)?;
            if identity != Some(expected.database_identity_id) {
                return Err(TrialError::LegacyExpectation);
            }
            exact_binding(&mut tx, spec, true).await?;
            if collection_status(&mut tx, spec).await? != (true, true) {
                return Err(TrialError::Binding);
            }
            let scope = &spec.scope;
            let viewer = &scope.viewers[0];
            // Never replace a configured scope, even disabled, nor adopt an
            // orphan sync row or any additional user's row at this target.
            let conflict: bool = sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM public.membership_sync_state
                     WHERE workspace_id=$1 AND channel_id=$2)
                 OR EXISTS (SELECT 1 FROM public.memberships
                     WHERE workspace_id=$1 AND channel_id=$2 AND slack_user_id<>$3)",
            )
            .bind(scope.workspace_id)
            .bind(scope.channel_id)
            .bind(&viewer.slack_user_id)
            .fetch_one(&mut *tx)
            .await
            .map_err(unavailable)?;
            if conflict {
                return Err(TrialError::ScopeConflict);
            }
            let transferred = sqlx::query(
                "UPDATE public.memberships SET source=$4, state='inactive',
                     checked_at=clock_timestamp(),
                     fresh_until=LEAST(fresh_until,clock_timestamp()), generation=generation+1
                 WHERE workspace_id=$1 AND channel_id=$2 AND slack_user_id=$3
                     AND source=$5 AND generation=$6 AND state=$7
                     AND checked_at=$8 AND fresh_until=$9",
            )
            .bind(scope.workspace_id)
            .bind(scope.channel_id)
            .bind(&viewer.slack_user_id)
            .bind(MEMBERSHIP_SOURCE)
            .bind(&expected.source)
            .bind(expected.generation)
            .bind(&expected.state)
            .bind(expected.checked_at)
            .bind(expected.fresh_until)
            .execute(&mut *tx)
            .await
            .map_err(unavailable)?;
            if transferred.rows_affected() != 1 {
                return Err(TrialError::LegacyExpectation);
            }
            // Establish a disabled policy even if none exists. The final enable
            // is then always an UPDATE: it invalidates any preexisting browser
            // provenance, including an orphan session without a policy row.
            set_login_enabled_tx(&mut tx, viewer.identity_link_id, false)
                .await
                .map_err(browser_error)?;
            configure_tx(
                &mut tx,
                scope,
                spec.freshness_seconds,
                spec.interval_seconds,
            )
            .await
            .map_err(membership_error)?;
            // Reuse the ordinary authorization/conflict checks after composing
            // the transfer and configuration, before any permission is enabled.
            preflight(&mut tx, spec, true).await?;
            set_login_enabled_tx(&mut tx, viewer.identity_link_id, true)
                .await
                .map_err(browser_error)?;
            tx.commit().await.map_err(unavailable)?;
            Ok(TrialReport {
                collection_enabled: true,
                login_enabled: true,
                sync_configured: true,
                sync_enabled: true,
            })
        })
        .await
    }

    /// Preserves collection policy and identities. Disabled/deleted/bot accounts
    /// and invalid channel flags do not prevent revoke, but a replaced identity,
    /// target binding or configured scope does. No state rows are deleted.
    pub async fn revoke(&self, spec: &TrialSpec) -> Result<TrialReport, TrialError> {
        spec.validate()?;
        bounded(async {
            let mut tx = transaction(&self.pool, false).await?;
            administrator(&mut tx, spec, false).await?;
            exact_binding(&mut tx, spec, false).await?;
            let configured = matching_configuration_tx(&mut tx, &spec.scope, true)
                .await
                .map_err(membership_error)?;
            if configured.is_none() {
                return Err(TrialError::ScopeConflict);
            }
            // Login policy belongs to the identity, not this retained channel
            // configuration. A stale revoke must not cancel a newer trial.
            if other_enabled_scope(&mut tx, spec).await? {
                return Err(TrialError::ScopeConflict);
            }
            // disable retires all sync-owned rows at the target. Refuse to touch
            // any extra viewer's evidence, even when it is already inactive.
            membership_rows(&mut tx, spec, true, true).await?;
            let collection_enabled = collection_status(&mut tx, spec).await?.0;
            set_login_enabled_tx(&mut tx, spec.scope.viewers[0].identity_link_id, false)
                .await
                .map_err(browser_error)?;
            disable_tx(&mut tx, &spec.scope)
                .await
                .map_err(membership_error)?;
            tx.commit().await.map_err(unavailable)?;
            Ok(TrialReport {
                collection_enabled,
                login_enabled: false,
                sync_configured: true,
                sync_enabled: false,
            })
        })
        .await
    }
}

async fn bounded<T>(
    operation: impl Future<Output = Result<T, TrialError>>,
) -> Result<T, TrialError> {
    tokio::time::timeout(DATABASE_DEADLINE, operation)
        .await
        .map_err(|_| TrialError::Unavailable)?
}

fn unavailable(_: sqlx::Error) -> TrialError {
    TrialError::Unavailable
}

fn membership_error(error: MembershipSyncError) -> TrialError {
    match error {
        MembershipSyncError::Configuration => TrialError::Configuration,
        MembershipSyncError::ScopeRejected => TrialError::ScopeConflict,
        _ => TrialError::Unavailable,
    }
}

fn browser_error(error: AuthError) -> TrialError {
    match error {
        AuthError::Configuration => TrialError::Administration,
        AuthError::Rejected => TrialError::Binding,
        _ => TrialError::Unavailable,
    }
}

async fn transaction(
    pool: &PgPool,
    read_only: bool,
) -> Result<Transaction<'_, Postgres>, TrialError> {
    let mut tx = pool.begin().await.map_err(unavailable)?;
    sqlx::query(if read_only {
        "SET TRANSACTION ISOLATION LEVEL READ COMMITTED, READ ONLY"
    } else {
        "SET TRANSACTION ISOLATION LEVEL READ COMMITTED, READ WRITE"
    })
    .execute(&mut *tx)
    .await
    .map_err(unavailable)?;
    for statement in [
        "SET LOCAL lock_timeout = '2s'",
        "SET LOCAL statement_timeout = '5s'",
        "SET LOCAL idle_in_transaction_session_timeout = '5s'",
        // This does not grant BYPASSRLS. PostgreSQL rejects a query that would
        // silently filter rows, instead of letting management miss old evidence.
        "SET LOCAL row_security = off",
        ADMISSION_LOCK,
    ] {
        sqlx::query(statement)
            .execute(&mut *tx)
            .await
            .map_err(unavailable)?;
    }
    Ok(tx)
}

async fn administrator(
    tx: &mut Transaction<'_, Postgres>,
    spec: &TrialSpec,
    applying: bool,
) -> Result<(), TrialError> {
    // Owner is accepted only on this management path. Runtime roles cannot pass
    // these table-level capability checks. No grants or role switching occur.
    let allowed: bool = sqlx::query_scalar(
        "SELECT pg_catalog.has_schema_privilege(current_user, 'public', 'USAGE')
         AND NOT EXISTS (
             SELECT 1 FROM (VALUES ('principals'), ('workspaces'), ('channels'),
                 ('slack_users'), ('slack_identity_links'), ('collection_targets'),
                 ('memberships'), ('membership_sync_state'), ('browser_login_policies')) r(name)
             WHERE NOT pg_catalog.has_table_privilege(current_user, 'public.' || r.name, 'SELECT'))
         AND NOT EXISTS (
             SELECT 1 FROM (VALUES ('membership_sync_state'), ('browser_login_policies')) r(name)
             WHERE NOT pg_catalog.has_table_privilege(current_user, 'public.' || r.name, 'INSERT')
                 OR NOT pg_catalog.has_table_privilege(current_user, 'public.' || r.name, 'UPDATE'))
         AND NOT EXISTS (
             SELECT 1 FROM (VALUES ('state'), ('checked_at'), ('fresh_until'), ('generation')) c(name)
             WHERE NOT pg_catalog.has_column_privilege(current_user, 'public.memberships', c.name, 'UPDATE'))
         AND (NOT $1 OR (
             NOT EXISTS (
                 SELECT 1 FROM (VALUES ('workspace_id'), ('channel_id'), ('approved_scope'),
                     ('enabled'), ('checked_at')) c(name)
                 WHERE NOT pg_catalog.has_column_privilege(current_user, 'public.collection_targets', c.name, 'INSERT'))
             AND NOT EXISTS (
                 SELECT 1 FROM (VALUES ('enabled'), ('checked_at')) c(name)
                 WHERE NOT pg_catalog.has_column_privilege(current_user, 'public.collection_targets', c.name, 'UPDATE'))))",
    )
    .bind(applying && spec.collection_action == CollectionAction::EnableMessages)
    .fetch_one(&mut **tx)
    .await
    .map_err(unavailable)?;
    if !allowed {
        return Err(TrialError::Administration);
    }
    Ok(())
}

async fn legacy_owner(tx: &mut Transaction<'_, Postgres>) -> Result<(), TrialError> {
    // Actual ownership, not inherited ACLs, superuser status, or SET ROLE. The
    // existing nonowner manager deliberately has no source-transfer capability.
    let allowed: bool = sqlx::query_scalar(
        "SELECT current_user=session_user AND NOT EXISTS (
             SELECT 1 FROM (VALUES ('ingestion_ledger_database_identity'),
                 ('principals'), ('workspaces'), ('channels'), ('slack_users'),
                 ('slack_identity_links'), ('collection_targets'), ('memberships'),
                 ('membership_sync_state'), ('browser_login_policies'), ('sessions')) t(name)
             LEFT JOIN pg_catalog.pg_namespace n ON n.nspname='public'
             LEFT JOIN pg_catalog.pg_class c ON c.relnamespace=n.oid AND c.relname=t.name
             LEFT JOIN pg_catalog.pg_roles r ON r.oid=c.relowner
             WHERE r.rolname IS DISTINCT FROM current_user OR c.relkind IS DISTINCT FROM 'r')",
    )
    .fetch_one(&mut **tx)
    .await
    .map_err(unavailable)?;
    if !allowed {
        return Err(TrialError::Administration);
    }
    Ok(())
}

async fn exact_binding(
    tx: &mut Transaction<'_, Postgres>,
    spec: &TrialSpec,
    active: bool,
) -> Result<(), TrialError> {
    let scope = &spec.scope;
    let viewer = &scope.viewers[0];
    let bound: bool = sqlx::query_scalar(
        "SELECT EXISTS (
             SELECT 1 FROM public.slack_identity_links l
             JOIN public.principals p ON p.id = l.principal_id
             JOIN public.workspaces w ON w.id = l.workspace_id
             JOIN public.slack_users u ON u.workspace_id = l.workspace_id
                 AND u.slack_user_id = l.slack_user_id
             JOIN public.channels c ON c.workspace_id = w.id AND c.id = $5
             WHERE l.id = $1 AND l.principal_id = $2 AND l.workspace_id = $3
                 AND l.slack_user_id = $4 AND w.slack_team_id = $6 AND c.slack_channel_id = $7
                 AND (NOT $8 OR (
                     p.status = 'enabled' AND w.state = 'enabled'
                     AND l.verified_at <= clock_timestamp() AND NOT u.deleted AND u.bot_id IS NULL
                     AND c.kind = 'public' AND NOT c.archived AND c.collected
                     AND NOT EXISTS (
                         SELECT 1 FROM public.slack_identity_links other
                         WHERE other.principal_id = l.principal_id
                             AND other.workspace_id = l.workspace_id AND other.id <> l.id))))",
    )
    .bind(viewer.identity_link_id)
    .bind(viewer.principal_id)
    .bind(scope.workspace_id)
    .bind(&viewer.slack_user_id)
    .bind(scope.channel_id)
    .bind(&scope.slack_team_id)
    .bind(&scope.slack_channel_id)
    .bind(active)
    .fetch_one(&mut **tx)
    .await
    .map_err(unavailable)?;
    if !bound {
        return Err(TrialError::Binding);
    }
    Ok(())
}

async fn collection_status(
    tx: &mut Transaction<'_, Postgres>,
    spec: &TrialSpec,
) -> Result<(bool, bool), TrialError> {
    let row = sqlx::query(
        "SELECT enabled, approved_scope = 'messages' AS messages
         FROM public.collection_targets WHERE workspace_id = $1 AND channel_id = $2",
    )
    .bind(spec.scope.workspace_id)
    .bind(spec.scope.channel_id)
    .fetch_optional(&mut **tx)
    .await
    .map_err(unavailable)?;
    match row {
        Some(row) => Ok((
            row.try_get("enabled").map_err(unavailable)?,
            row.try_get("messages").map_err(unavailable)?,
        )),
        // An absent target may be explicitly inserted with the messages scope.
        None => Ok((false, true)),
    }
}

async fn membership_rows(
    tx: &mut Transaction<'_, Postgres>,
    spec: &TrialSpec,
    lock: bool,
    configured: bool,
) -> Result<(), TrialError> {
    let query = "SELECT slack_user_id, source FROM public.memberships
                 WHERE workspace_id = $1 AND channel_id = $2
                     AND (slack_user_id = $3 OR source = $4)
                 ORDER BY slack_user_id";
    let query = if lock {
        format!("{query} FOR UPDATE")
    } else {
        query.to_owned()
    };
    let rows = sqlx::query(&query)
        .bind(spec.scope.workspace_id)
        .bind(spec.scope.channel_id)
        .bind(&spec.scope.viewers[0].slack_user_id)
        .bind(MEMBERSHIP_SOURCE)
        .fetch_all(&mut **tx)
        .await
        .map_err(unavailable)?;
    for row in rows {
        let source: String = row.try_get("source").map_err(unavailable)?;
        if source != MEMBERSHIP_SOURCE {
            // This check intentionally includes expired/inactive legacy rows.
            return Err(TrialError::LegacyMembershipConflict);
        }
        let user: String = row.try_get("slack_user_id").map_err(unavailable)?;
        if !configured || user != spec.scope.viewers[0].slack_user_id {
            return Err(TrialError::ScopeConflict);
        }
    }
    Ok(())
}

async fn preflight(
    tx: &mut Transaction<'_, Postgres>,
    spec: &TrialSpec,
    lock: bool,
) -> Result<TrialReport, TrialError> {
    exact_binding(tx, spec, true).await?;
    let (collection_enabled, messages) = collection_status(tx, spec).await?;
    if !messages
        || (spec.collection_action == CollectionAction::RequireEnabled && !collection_enabled)
    {
        return Err(TrialError::Binding);
    }
    let configured = matching_configuration_tx(tx, &spec.scope, lock)
        .await
        .map_err(membership_error)?;
    membership_rows(tx, spec, lock, configured.is_some()).await?;
    let scope = &spec.scope;
    let viewer = &scope.viewers[0];
    // Match the existing PgStore visibility join, rather than assuming worker
    // scopes or channel_grants restrict browser access. A later separate admin
    // grant can still expand access; this operation does not change that policy.
    let conflict: bool = sqlx::query_scalar(
        "SELECT EXISTS (
             SELECT 1 FROM public.channels c
             JOIN public.workspaces w ON w.id = c.workspace_id AND w.state = 'enabled'
             JOIN public.collection_targets ct ON ct.workspace_id = c.workspace_id
                 AND ct.channel_id = c.id AND ct.enabled
             JOIN public.slack_identity_links l ON l.workspace_id = c.workspace_id
                 AND l.principal_id = $3 AND l.verified_at IS NOT NULL
             JOIN public.principals p ON p.id = l.principal_id AND p.status = 'enabled'
             JOIN public.memberships m ON m.workspace_id = c.workspace_id
                 AND m.channel_id = c.id AND m.slack_user_id = l.slack_user_id
             JOIN public.slack_users u ON u.workspace_id = m.workspace_id
                 AND u.slack_user_id = m.slack_user_id AND NOT u.deleted
             WHERE c.workspace_id = $1 AND c.id <> $2 AND c.collected AND c.kind = 'public'
                 AND m.state = 'active' AND m.fresh_until > now())
         OR EXISTS (
             SELECT 1 FROM public.membership_sync_state s
             CROSS JOIN LATERAL jsonb_array_elements(s.scope_json->'viewers') v
             WHERE s.workspace_id = $1 AND s.channel_id <> $2 AND s.enabled
                 AND (v.value->>'principal_id' = $3::uuid::text
                     OR v.value->>'identity_link_id' = $4::uuid::text
                     OR v.value->>'slack_user_id' = $5))
         OR (NOT $6 AND EXISTS (
             SELECT 1 FROM public.memberships m
             WHERE m.workspace_id = $1 AND m.channel_id = $2 AND m.slack_user_id <> $5
                 AND m.state = 'active' AND m.fresh_until > now()))",
    )
    .bind(scope.workspace_id)
    .bind(scope.channel_id)
    .bind(viewer.principal_id)
    .bind(viewer.identity_link_id)
    .bind(&viewer.slack_user_id)
    .bind(collection_enabled)
    .fetch_one(&mut **tx)
    .await
    .map_err(unavailable)?;
    if conflict {
        return Err(TrialError::ScopeConflict);
    }
    let login_enabled: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM public.browser_login_policies
         WHERE slack_identity_link_id = $1 AND enabled)",
    )
    .bind(viewer.identity_link_id)
    .fetch_one(&mut **tx)
    .await
    .map_err(unavailable)?;
    Ok(TrialReport {
        collection_enabled,
        login_enabled,
        sync_configured: configured.is_some(),
        sync_enabled: configured.unwrap_or(false),
    })
}

async fn other_enabled_scope(
    tx: &mut Transaction<'_, Postgres>,
    spec: &TrialSpec,
) -> Result<bool, TrialError> {
    let viewer = &spec.scope.viewers[0];
    sqlx::query_scalar(
        "SELECT EXISTS (
             SELECT 1 FROM public.membership_sync_state s
             CROSS JOIN LATERAL jsonb_array_elements(s.scope_json->'viewers') v
             WHERE s.workspace_id = $1 AND s.channel_id <> $2 AND s.enabled
                 AND (v.value->>'principal_id' = $3::uuid::text
                     OR v.value->>'identity_link_id' = $4::uuid::text
                     OR v.value->>'slack_user_id' = $5))",
    )
    .bind(spec.scope.workspace_id)
    .bind(spec.scope.channel_id)
    .bind(viewer.principal_id)
    .bind(viewer.identity_link_id)
    .bind(&viewer.slack_user_id)
    .fetch_one(&mut **tx)
    .await
    .map_err(unavailable)
}
