//! Complete workspace-account observations, never archive content or membership
//! evidence. The separate directory writer pre-registers an exact Slack tuple;
//! signed OIDC still proves browser ownership. See migration 0015 for grants.

use std::{
    collections::{BTreeMap, BTreeSet},
    future::Future,
    time::Duration,
};

use archive_core::{
    directory::{
        DirectoryAccountKind, DirectoryError, DirectoryScope, DirectorySnapshot,
        WorkspaceDirectoryScope,
    },
    membership::{
        DirectoryAccountEvidenceRow, MAX_DIRECTORY_INTERVAL_SECONDS, MAX_FRESHNESS_SECONDS,
        MEMBERSHIP_FRESHNESS_SECONDS, MEMBERSHIP_INTERVAL_SECONDS, MEMBERSHIP_SOURCE,
        MembershipScope, MembershipViewer, VerifiedWorkspaceDirectoryEvidence,
    },
};
use chrono::{DateTime, TimeDelta, Utc};
use sqlx::{PgPool, Postgres, Row, Transaction};
use uuid::Uuid;

#[derive(Clone)]
pub struct PgWorkspaceDirectory {
    pool: PgPool,
}

/// Aggregate-only: safe to report without disclosing account identities.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct DirectoryReport {
    pub registered: u32,
    pub eligible: u32,
    pub inactive: u32,
    pub pages: u32,
    pub membership_changed: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DirectoryGate {
    Ready,
    Wait { seconds: u64 },
    Blocked,
}

#[derive(sqlx::FromRow)]
struct Account {
    slack_user_id: String,
    source_team_id: String,
    identity_link_id: Option<Uuid>,
    principal_id: Option<Uuid>,
}

#[derive(sqlx::FromRow)]
struct Binding {
    slack_user_id: String,
    identity_link_id: Uuid,
    principal_id: Uuid,
    admitted: bool,
}

impl PgWorkspaceDirectory {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    /// Strict nonowner, column-scoped capability admission, including reachable
    /// NOINHERIT/SET ROLE roles. No archive writes or session issuance accepted.
    pub async fn check_role(&self) -> Result<(), DirectoryError> {
        bounded(async {
            let allowed: bool = sqlx::query_scalar(DIRECTORY_ROLE_ALLOWED)
                .fetch_one(&self.pool)
                .await
                .map_err(unavailable)?;
            if allowed {
                Ok(())
            } else {
                Err(DirectoryError::Configuration)
            }
        })
        .await
    }

    /// New v2 runtime additionally requires the shared limiter's exact column
    /// minimum; legacy unbudgeted roles/configuration need not have these grants.
    pub async fn check_budget_role(&self) -> Result<(), DirectoryError> {
        self.check_role().await?;
        bounded(async {
            let allowed: bool = sqlx::query_scalar(BUDGET_ROLE_REQUIRED)
                .fetch_one(&self.pool)
                .await
                .map_err(unavailable)?;
            if allowed {
                Ok(())
            } else {
                Err(DirectoryError::Configuration)
            }
        })
        .await
    }

    /// Persist an attempt's minimum spacing before any provider request. The
    /// runtime also holds a workspace session lock while doing network I/O.
    pub async fn begin_attempt(
        &self,
        scope: &DirectoryScope,
        interval_seconds: u32,
    ) -> Result<DirectoryGate, DirectoryError> {
        scope.validate()?;
        self.begin_directory_attempt(
            &scope.workspace_scope(),
            std::slice::from_ref(scope),
            Some(scope),
            interval_seconds,
        )
        .await
    }

    pub async fn begin_workspace_attempt(
        &self,
        scope: &WorkspaceDirectoryScope,
        targets: &[DirectoryScope],
        interval_seconds: u32,
    ) -> Result<DirectoryGate, DirectoryError> {
        self.begin_directory_attempt(scope, targets, None, interval_seconds)
            .await
    }

    async fn begin_directory_attempt(
        &self,
        scope: &WorkspaceDirectoryScope,
        targets: &[DirectoryScope],
        legacy: Option<&DirectoryScope>,
        interval_seconds: u32,
    ) -> Result<DirectoryGate, DirectoryError> {
        scope.validate_targets(targets)?;
        if !(1..=MAX_DIRECTORY_INTERVAL_SECONDS).contains(&interval_seconds) {
            return Err(DirectoryError::Configuration);
        }
        bounded(async {
            let mut tx = directory_transaction(&self.pool).await?;
            if let Some(legacy) = legacy { require_legacy_anchor(&mut tx, legacy).await?; }
            configure_targets(&mut tx, scope, targets).await?;
            let stopped: bool = sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM public.workspace_directory_state
                 WHERE workspace_id=$1 AND (NOT enabled OR source_team_id<>$2))"
             ).bind(scope.workspace_id).bind(&scope.team_id).fetch_one(&mut *tx).await.map_err(unavailable)?;
            if stopped { return Err(DirectoryError::Rejected); }
            let old = sqlx::query(
                "SELECT channel_id,source_team_id,source_channel_id,blocked,
                     CEIL(EXTRACT(EPOCH FROM (next_attempt_at-clock_timestamp())))::bigint AS wait_seconds
                 FROM public.workspace_directory_schedule WHERE workspace_id=$1 FOR UPDATE"
            ).bind(scope.workspace_id).fetch_optional(&mut *tx).await.map_err(unavailable)?;
            if let Some(old) = old {
                if old.try_get::<String,_>("source_team_id").map_err(unavailable)? != scope.team_id
                { return Err(DirectoryError::Rejected); }
                if old.try_get::<bool,_>("blocked").map_err(unavailable)? {
                    tx.commit().await.map_err(unavailable)?;
                    return Ok(DirectoryGate::Blocked);
                }
                let seconds: i64 = old.try_get("wait_seconds").map_err(unavailable)?;
                if seconds > 0 {
                    tx.commit().await.map_err(unavailable)?;
                    return Ok(DirectoryGate::Wait { seconds: seconds as u64 });
                }
            }
            sqlx::query("INSERT INTO public.workspace_directory_schedule
                (workspace_id,channel_id,source_team_id,source_channel_id,next_attempt_at)
                VALUES ($1,$2,$3,$4,clock_timestamp()+$5*interval '1 second')
                ON CONFLICT (workspace_id) DO UPDATE SET next_attempt_at=EXCLUDED.next_attempt_at")
                .bind(scope.workspace_id).bind(legacy.map(|t| t.channel_id)).bind(&scope.team_id)
                .bind(legacy.map(|t| t.channel_slack_id.as_str())).bind(f64::from(interval_seconds))
                .execute(&mut *tx).await.map_err(unavailable)?;
            tx.commit().await.map_err(unavailable)?;
            Ok(DirectoryGate::Ready)
        }).await
    }

    /// Defer without refreshing account or membership evidence. A later shorter
    /// delay never overwrites a longer provider deadline; blocks are sticky.
    pub async fn defer(
        &self,
        scope: &DirectoryScope,
        seconds: u32,
        blocked: bool,
    ) -> Result<(), DirectoryError> {
        scope.validate()?;
        bounded(async {
            let mut tx = directory_transaction(&self.pool).await?;
            require_legacy_anchor(&mut tx, scope).await?;
            defer_tx(&mut tx, &scope.workspace_scope(), seconds, blocked).await?;
            tx.commit().await.map_err(unavailable)
        })
        .await
    }

    pub async fn defer_workspace(
        &self,
        scope: &WorkspaceDirectoryScope,
        seconds: u32,
        blocked: bool,
    ) -> Result<(), DirectoryError> {
        scope.validate()?;
        bounded(async {
            let mut tx = directory_transaction(&self.pool).await?;
            defer_tx(&mut tx, scope, seconds, blocked).await?;
            tx.commit().await.map_err(unavailable)?;
            Ok(())
        })
        .await
    }

    /// Apply only a trusted complete observation. Equal/older observations are
    /// rejected; a newer observation with unchanged viewers does not touch the
    /// membership configuration, generations, claims, block or retry schedule.
    /// Freshness/interval describe directory evidence; a new membership scope
    /// starts at 600/120 seconds and existing membership timing is preserved.
    pub async fn reconcile(
        &self,
        snapshot: &DirectorySnapshot,
        freshness_seconds: u32,
        interval_seconds: u32,
    ) -> Result<DirectoryReport, DirectoryError> {
        let target = snapshot
            .legacy_target()
            .ok_or(DirectoryError::Configuration)?;
        self.reconcile_directory(
            snapshot,
            std::slice::from_ref(target),
            Some(target),
            freshness_seconds,
            interval_seconds,
        )
        .await
    }

    /// Workspace evidence and an independently explicit approved target set.
    pub async fn reconcile_targets(
        &self,
        snapshot: &DirectorySnapshot,
        targets: &[DirectoryScope],
        freshness_seconds: u32,
        interval_seconds: u32,
    ) -> Result<DirectoryReport, DirectoryError> {
        self.reconcile_directory(snapshot, targets, None, freshness_seconds, interval_seconds)
            .await
    }

    async fn reconcile_directory(
        &self,
        snapshot: &DirectorySnapshot,
        targets: &[DirectoryScope],
        legacy: Option<&DirectoryScope>,
        freshness_seconds: u32,
        interval_seconds: u32,
    ) -> Result<DirectoryReport, DirectoryError> {
        snapshot.scope().validate_targets(targets)?;
        if !(60..=MAX_FRESHNESS_SECONDS).contains(&freshness_seconds)
            || interval_seconds == 0
            || interval_seconds >= freshness_seconds
        {
            return Err(DirectoryError::Configuration);
        }
        bounded(async {
            let mut tx = directory_transaction(&self.pool).await?;
            if let Some(legacy) = legacy {
                require_legacy_anchor(&mut tx, legacy).await?;
            }
            let report = reconcile_tx(
                &mut tx,
                snapshot,
                targets,
                legacy,
                freshness_seconds,
                interval_seconds,
            )
            .await?;
            tx.commit().await.map_err(unavailable)?;
            Ok(report)
        })
        .await
    }
}

async fn bounded<T>(
    future: impl Future<Output = Result<T, DirectoryError>>,
) -> Result<T, DirectoryError> {
    tokio::time::timeout(Duration::from_secs(10), future)
        .await
        .map_err(|_| DirectoryError::Unavailable)?
}

fn unavailable(_: sqlx::Error) -> DirectoryError {
    DirectoryError::Unavailable
}

async fn directory_transaction(pool: &PgPool) -> Result<Transaction<'_, Postgres>, DirectoryError> {
    let mut tx = pool.begin().await.map_err(unavailable)?;
    for statement in [
        "SET TRANSACTION ISOLATION LEVEL READ COMMITTED",
        "SET LOCAL lock_timeout = '2s'",
        "SET LOCAL statement_timeout = '10s'",
        "SET LOCAL idle_in_transaction_session_timeout = '10s'",
        "SELECT pg_catalog.pg_advisory_xact_lock(1836217138,120012)",
    ] {
        sqlx::query(statement)
            .execute(&mut *tx)
            .await
            .map_err(unavailable)?;
    }
    Ok(tx)
}

async fn defer_tx(
    tx: &mut Transaction<'_, Postgres>,
    scope: &WorkspaceDirectoryScope,
    seconds: u32,
    blocked: bool,
) -> Result<(), DirectoryError> {
    let updated = sqlx::query(
        "UPDATE public.workspace_directory_schedule
        SET next_attempt_at=GREATEST(next_attempt_at,clock_timestamp()+$3*interval '1 second'),
            blocked=blocked OR $4 WHERE workspace_id=$1 AND source_team_id=$2",
    )
    .bind(scope.workspace_id)
    .bind(&scope.team_id)
    .bind(f64::from(seconds))
    .bind(blocked)
    .execute(&mut **tx)
    .await
    .map_err(unavailable)?;
    if updated.rows_affected() != 1 {
        return Err(DirectoryError::Rejected);
    }
    Ok(())
}

/// Legacy entry points cannot take over another channel's initial retry row.
/// Workspace-v2 entry points deliberately do not use this historical anchor.
async fn require_legacy_anchor(
    tx: &mut Transaction<'_, Postgres>,
    target: &DirectoryScope,
) -> Result<(), DirectoryError> {
    let invalid: bool = sqlx::query_scalar("SELECT EXISTS (
        SELECT 1 FROM public.workspace_directory_state WHERE workspace_id=$1
            AND (channel_id IS DISTINCT FROM $2 OR source_team_id<>$3 OR source_channel_id IS DISTINCT FROM $4)
        UNION ALL SELECT 1 FROM public.workspace_directory_schedule WHERE workspace_id=$1
            AND (channel_id IS DISTINCT FROM $2 OR source_team_id<>$3 OR source_channel_id IS DISTINCT FROM $4))")
        .bind(target.workspace_id).bind(target.channel_id).bind(&target.team_id).bind(&target.channel_slack_id)
        .fetch_one(&mut **tx).await.map_err(unavailable)?;
    if invalid {
        return Err(DirectoryError::Rejected);
    }
    Ok(())
}

async fn require_workspace(
    tx: &mut Transaction<'_, Postgres>,
    scope: &WorkspaceDirectoryScope,
) -> Result<(), DirectoryError> {
    let valid: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM public.workspaces w
        WHERE w.id=$1 AND w.slack_team_id=$2 AND w.state='enabled')
        AND NOT EXISTS (SELECT 1 FROM public.workspace_directory_state d
            WHERE d.workspace_id=$1 AND (NOT d.enabled OR d.source_team_id<>$2))",
    )
    .bind(scope.workspace_id)
    .bind(&scope.team_id)
    .fetch_one(&mut **tx)
    .await
    .map_err(unavailable)?;
    if !valid {
        return Err(DirectoryError::Rejected);
    }
    Ok(())
}

struct ManagedTarget {
    scope: DirectoryScope,
    auto_disabled: Option<Uuid>,
    active: bool,
}

/// Configuration is explicit and content-free. Newly adopted targets must be
/// currently enabled collections of an admitted kind: public, or private while the
/// workspace private channel policy is on. A stopped existing target is retired
/// without interrupting workspace account acquisition or extending its ACLs.
async fn configure_targets(
    tx: &mut Transaction<'_, Postgres>,
    scope: &WorkspaceDirectoryScope,
    targets: &[DirectoryScope],
) -> Result<(Vec<ManagedTarget>, bool), DirectoryError> {
    require_workspace(tx, scope).await?;
    let mut managed = Vec::with_capacity(targets.len());
    for target in targets {
        let old = sqlx::query("SELECT source_team_id,source_channel_id,enabled,membership_auto_disabled_revision
            FROM public.workspace_directory_targets WHERE workspace_id=$1 AND channel_id=$2 FOR UPDATE")
            .bind(scope.workspace_id).bind(target.channel_id).fetch_optional(&mut **tx).await.map_err(unavailable)?;
        if let Some(old) = &old {
            if old
                .try_get::<String, _>("source_team_id")
                .map_err(unavailable)?
                != target.team_id
                || old
                    .try_get::<String, _>("source_channel_id")
                    .map_err(unavailable)?
                    != target.channel_slack_id
            {
                return Err(DirectoryError::Rejected);
            }
        } else {
            require_target(tx, target).await?;
            sqlx::query(
                "INSERT INTO public.workspace_directory_targets
                (workspace_id,channel_id,source_team_id,source_channel_id) VALUES ($1,$2,$3,$4)",
            )
            .bind(target.workspace_id)
            .bind(target.channel_id)
            .bind(&target.team_id)
            .bind(&target.channel_slack_id)
            .execute(&mut **tx)
            .await
            .map_err(unavailable)?;
        }
        let mapped = sqlx::query("SELECT c.kind,public.channel_kind_admitted(c.workspace_id,c.kind) AS kind_admitted,
                c.archived,c.collected,COALESCE(t.enabled,false) AS enabled,
                COALESCE(t.approved_scope,'') AS approved_scope
            FROM public.channels c JOIN public.workspaces w ON w.id=c.workspace_id
            LEFT JOIN public.collection_targets t ON t.workspace_id=c.workspace_id AND t.channel_id=c.id
            WHERE c.workspace_id=$1 AND c.id=$2 AND w.slack_team_id=$3 AND c.slack_channel_id=$4")
            .bind(target.workspace_id).bind(target.channel_id).bind(&target.team_id).bind(&target.channel_slack_id)
            .fetch_optional(&mut **tx).await.map_err(unavailable)?.ok_or(DirectoryError::Rejected)?;
        let active = old
            .as_ref()
            .map(|r| r.try_get::<bool, _>("enabled").map_err(unavailable))
            .transpose()?
            .unwrap_or(true)
            && mapped
                .try_get::<bool, _>("kind_admitted")
                .map_err(unavailable)?
            && !mapped.try_get::<bool, _>("archived").map_err(unavailable)?
            && mapped
                .try_get::<bool, _>("collected")
                .map_err(unavailable)?
            && mapped.try_get::<bool, _>("enabled").map_err(unavailable)?
            && mapped
                .try_get::<String, _>("approved_scope")
                .map_err(unavailable)?
                == "messages";
        let foreign: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM public.memberships
            WHERE workspace_id=$1 AND channel_id=$2 AND source<>$3)",
        )
        .bind(target.workspace_id)
        .bind(target.channel_id)
        .bind(MEMBERSHIP_SOURCE)
        .fetch_one(&mut **tx)
        .await
        .map_err(unavailable)?;
        if foreign {
            return Err(DirectoryError::Rejected);
        }
        let auto_disabled = old
            .as_ref()
            .map(|r| {
                r.try_get("membership_auto_disabled_revision")
                    .map_err(unavailable)
            })
            .transpose()?
            .flatten();
        if !active {
            // Reuse the same retirement guard without enabling a manager-stopped
            // binding. A collection stop also clears only this target's marker.
            retire_target(tx, target).await?;
        }
        managed.push(ManagedTarget {
            scope: target.clone(),
            auto_disabled: if active { auto_disabled } else { None },
            active,
        });
    }
    let channels: Vec<_> = targets.iter().map(|t| t.channel_id).collect();
    let removed = sqlx::query(
        "UPDATE public.workspace_directory_targets SET enabled=false
        WHERE workspace_id=$1 AND enabled AND NOT(channel_id=ANY($2))",
    )
    .bind(scope.workspace_id)
    .bind(channels)
    .execute(&mut **tx)
    .await
    .map_err(unavailable)?;
    Ok((managed, removed.rows_affected() > 0))
}

async fn retire_target(
    tx: &mut Transaction<'_, Postgres>,
    target: &DirectoryScope,
) -> Result<(), DirectoryError> {
    sqlx::query("UPDATE public.membership_sync_state SET enabled=false,revision=gen_random_uuid(),fence=fence+1,
        run_id=NULL,observed_at=NULL,fresh_until=NULL,lease_expires_at=NULL,configured_at=clock_timestamp()
        WHERE workspace_id=$1 AND channel_id=$2 AND (enabled OR run_id IS NOT NULL)")
        .bind(target.workspace_id).bind(target.channel_id).execute(&mut **tx).await.map_err(unavailable)?;
    sqlx::query("UPDATE public.memberships SET state='inactive',checked_at=clock_timestamp(),
        fresh_until=LEAST(fresh_until,clock_timestamp()),generation=generation+1
        WHERE workspace_id=$1 AND channel_id=$2 AND source=$3 AND (state<>'inactive' OR fresh_until>clock_timestamp())")
        .bind(target.workspace_id).bind(target.channel_id).bind(MEMBERSHIP_SOURCE)
        .execute(&mut **tx).await.map_err(unavailable)?;
    sqlx::query(
        "UPDATE public.workspace_directory_targets SET membership_auto_disabled_revision=NULL
        WHERE workspace_id=$1 AND channel_id=$2 AND membership_auto_disabled_revision IS NOT NULL",
    )
    .bind(target.workspace_id)
    .bind(target.channel_id)
    .execute(&mut **tx)
    .await
    .map_err(unavailable)?;
    Ok(())
}

async fn require_target(
    tx: &mut Transaction<'_, Postgres>,
    scope: &DirectoryScope,
) -> Result<(), DirectoryError> {
    let target: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM public.workspaces w
         JOIN public.channels c ON c.workspace_id=w.id AND c.id=$2
         JOIN public.collection_targets t ON t.workspace_id=w.id AND t.channel_id=c.id
         WHERE w.id=$1 AND w.slack_team_id=$3 AND w.state='enabled'
             AND c.slack_channel_id=$4 AND public.channel_kind_admitted(c.workspace_id, c.kind)
             AND NOT c.archived AND c.collected
             AND t.enabled AND t.approved_scope='messages')",
    )
    .bind(scope.workspace_id)
    .bind(scope.channel_id)
    .bind(&scope.team_id)
    .bind(&scope.channel_slack_id)
    .fetch_one(&mut **tx)
    .await
    .map_err(unavailable)?;
    if target {
        Ok(())
    } else {
        Err(DirectoryError::Rejected)
    }
}

async fn reconcile_tx(
    tx: &mut Transaction<'_, Postgres>,
    snapshot: &DirectorySnapshot,
    targets: &[DirectoryScope],
    legacy: Option<&DirectoryScope>,
    freshness_seconds: u32,
    interval_seconds: u32,
) -> Result<DirectoryReport, DirectoryError> {
    let scope = snapshot.scope();
    let now: DateTime<Utc> = sqlx::query_scalar("SELECT clock_timestamp()")
        .fetch_one(&mut **tx)
        .await
        .map_err(unavailable)?;
    // PostgreSQL stores microseconds, while a live source clock may include
    // nanoseconds. Seal exactly the persisted timestamp representation so the
    // full-row digest can be verified after a round trip through timestamptz.
    let observed_at =
        DateTime::<Utc>::from_timestamp_micros(snapshot.observed_at().timestamp_micros())
            .ok_or(DirectoryError::Rejected)?;
    let directory_revision = Uuid::new_v4();
    let kinds: BTreeMap<_, _> = snapshot
        .account_kinds()
        .unwrap_or(&[])
        .iter()
        .cloned()
        .collect();
    let fresh_until = observed_at
        .checked_add_signed(TimeDelta::seconds(i64::from(freshness_seconds)))
        .ok_or(DirectoryError::Rejected)?;
    if observed_at > now || fresh_until <= now {
        return Err(DirectoryError::Rejected);
    }
    let (targets, mut membership_changed) = configure_targets(tx, scope, targets).await?;
    let state = sqlx::query(
        "SELECT channel_id,source_team_id,source_channel_id,enabled,observed_at,fresh_until,
             membership_auto_disabled_revision FROM public.workspace_directory_state
         WHERE workspace_id=$1 FOR UPDATE",
    )
    .bind(scope.workspace_id)
    .fetch_optional(&mut **tx)
    .await
    .map_err(unavailable)?;
    let mut directory_gap = false;
    if let Some(state) = &state {
        if !state.try_get::<bool, _>("enabled").map_err(unavailable)?
            || state
                .try_get::<String, _>("source_team_id")
                .map_err(unavailable)?
                != scope.team_id
            || state
                .try_get::<DateTime<Utc>, _>("observed_at")
                .map_err(unavailable)?
                >= observed_at
        {
            return Err(DirectoryError::Rejected);
        }
        directory_gap = state
            .try_get::<DateTime<Utc>, _>("fresh_until")
            .map_err(unavailable)?
            <= now;
    }
    let previous: BTreeMap<String, Account> = sqlx::query_as::<_, Account>(
        "SELECT slack_user_id,source_team_id,identity_link_id,principal_id
         FROM public.workspace_directory_accounts WHERE workspace_id=$1 ORDER BY slack_user_id",
    )
    .bind(scope.workspace_id)
    .fetch_all(&mut **tx)
    .await
    .map_err(unavailable)?
    .into_iter()
    .map(|a| (a.slack_user_id.clone(), a))
    .collect();
    if previous.values().any(|a| a.source_team_id != scope.team_id) {
        return Err(DirectoryError::Rejected);
    }
    let mut bindings: BTreeMap<String, Binding> = sqlx::query_as::<_, Binding>(
        "SELECT l.slack_user_id,l.id AS identity_link_id,l.principal_id,
             (p.status='enabled' AND NOT u.deleted AND u.bot_id IS NULL
              AND l.verified_at <= clock_timestamp() AND COALESCE(a.enabled,false)
              AND NOT EXISTS (SELECT 1 FROM public.slack_identity_links other
                  WHERE other.principal_id=l.principal_id AND other.workspace_id=l.workspace_id
                  AND other.id<>l.id)) AS admitted
         FROM public.slack_identity_links l
         JOIN public.principals p ON p.id=l.principal_id
         JOIN public.slack_users u ON u.workspace_id=l.workspace_id AND u.slack_user_id=l.slack_user_id
         LEFT JOIN public.browser_login_policies a ON a.slack_identity_link_id=l.id
         WHERE l.workspace_id=$1"
    ).bind(scope.workspace_id).fetch_all(&mut **tx).await.map_err(unavailable)?
        .into_iter().map(|b| (b.slack_user_id.clone(), b)).collect();
    let blocked_users: BTreeSet<String> = sqlx::query_scalar(
        "SELECT slack_user_id FROM public.slack_users WHERE workspace_id=$1 AND (deleted OR bot_id IS NOT NULL)"
    ).bind(scope.workspace_id).fetch_all(&mut **tx).await.map_err(unavailable)?
        .into_iter().collect();

    let mut new_users = Vec::new();
    let mut new_names = Vec::new();
    let mut new_principals = Vec::new();
    let mut new_links = Vec::new();
    for member in snapshot.members() {
        if !member.eligible
            || member.deleted
            || member.bot_id.is_some()
            || bindings.contains_key(&member.user_id)
            || blocked_users.contains(&member.user_id)
            || previous
                .get(&member.user_id)
                .is_some_and(|a| a.identity_link_id.is_some())
        {
            continue;
        }
        let principal_id = Uuid::new_v4();
        let identity_link_id = Uuid::new_v4();
        new_users.push(member.user_id.clone());
        new_names.push(member.display_name.clone());
        new_principals.push(principal_id);
        new_links.push(identity_link_id);
        bindings.insert(
            member.user_id.clone(),
            Binding {
                slack_user_id: member.user_id.clone(),
                principal_id,
                identity_link_id,
                admitted: true,
            },
        );
    }
    // Do not reset existing collector account flags. An existing deleted/bot
    // slack_users row cannot be made eligible by directory pre-registration.
    if !new_users.is_empty() {
        sqlx::query(
            "INSERT INTO public.slack_users(workspace_id,slack_user_id,display_name)
            SELECT $1,u,n FROM unnest($2::text[],$3::text[]) v(u,n)
            ON CONFLICT (workspace_id,slack_user_id) DO NOTHING",
        )
        .bind(scope.workspace_id)
        .bind(&new_users)
        .bind(&new_names)
        .execute(&mut **tx)
        .await
        .map_err(unavailable)?;
        sqlx::query(
            "INSERT INTO public.principals(id,display_name)
            SELECT p,n FROM unnest($1::uuid[],$2::text[]) v(p,n)",
        )
        .bind(&new_principals)
        .bind(&new_names)
        .execute(&mut **tx)
        .await
        .map_err(unavailable)?;
        sqlx::query("INSERT INTO public.slack_identity_links(id,principal_id,workspace_id,slack_user_id,verified_at)
            SELECT l,p,$1,u,$5 FROM unnest($2::uuid[],$3::uuid[],$4::text[]) v(l,p,u)")
            .bind(scope.workspace_id).bind(&new_links).bind(&new_principals).bind(&new_users).bind(observed_at)
            .execute(&mut **tx).await.map_err(unavailable)?;
        sqlx::query(
            "INSERT INTO public.browser_login_policies(slack_identity_link_id,enabled)
            SELECT l.id,true FROM public.slack_identity_links l JOIN public.slack_users u
                ON u.workspace_id=l.workspace_id AND u.slack_user_id=l.slack_user_id
            WHERE l.id=ANY($1) AND NOT u.deleted AND u.bot_id IS NULL",
        )
        .bind(&new_links)
        .execute(&mut **tx)
        .await
        .map_err(unavailable)?;
    }
    let mut users = Vec::new();
    let mut links = Vec::new();
    let mut principals = Vec::new();
    let mut eligible = Vec::new();
    let mut account_kinds = Vec::new();
    let mut viewers = Vec::new();
    for member in snapshot.members() {
        let binding = bindings.get(&member.user_id);
        let old = previous.get(&member.user_id);
        let link = old
            .and_then(|a| a.identity_link_id)
            .or_else(|| binding.map(|b| b.identity_link_id));
        let principal = old
            .and_then(|a| a.principal_id)
            .or_else(|| binding.map(|b| b.principal_id));
        let admitted = member.eligible
            && !member.deleted
            && member.bot_id.is_none()
            && binding.is_some_and(|b| {
                b.admitted && Some(b.identity_link_id) == link && Some(b.principal_id) == principal
            });
        if admitted {
            let b = binding.ok_or(DirectoryError::Rejected)?;
            viewers.push(MembershipViewer {
                principal_id: b.principal_id,
                identity_link_id: b.identity_link_id,
                slack_user_id: member.user_id.clone(),
            });
        }
        users.push(member.user_id.clone());
        links.push(link);
        principals.push(principal);
        eligible.push(admitted);
        account_kinds.push(
            kinds
                .get(&member.user_id)
                .copied()
                .unwrap_or(DirectoryAccountKind::Unknown)
                .as_str()
                .to_owned(),
        );
    }
    // First adoption also accounts for pre-existing browser registrations absent
    // from the complete directory. Absence must not leave an unmanaged bypass.
    let observed_users: BTreeSet<_> = users.iter().cloned().collect();
    for (user, binding) in &bindings {
        if observed_users.contains(user) || previous.contains_key(user) {
            continue;
        }
        users.push(user.clone());
        links.push(Some(binding.identity_link_id));
        principals.push(Some(binding.principal_id));
        eligible.push(false);
        account_kinds.push(DirectoryAccountKind::Absent.as_str().to_owned());
    }
    // Sticky revocation BEFORE extending any expired evidence. Missing accounts,
    // rejected exact bindings and gaps all revoke; ordinary fresh refresh does not.
    sqlx::query(
        "UPDATE public.sessions s SET revoked_at=clock_timestamp()
        FROM public.workspace_directory_accounts d
        WHERE d.workspace_id=$1 AND s.slack_identity_link_id=d.identity_link_id
            AND s.revoked_at IS NULL AND ($4 OR NOT d.eligible OR d.fresh_until<=clock_timestamp()
                OR NOT EXISTS (SELECT 1 FROM unnest($2::text[],$3::boolean[]) v(u,e)
                    WHERE v.u=d.slack_user_id AND v.e))",
    )
    .bind(scope.workspace_id)
    .bind(&users)
    .bind(&eligible)
    .bind(directory_gap)
    .execute(&mut **tx)
    .await
    .map_err(unavailable)?;
    // Includes the initial adoption of an already disabled/nonpersonal account.
    sqlx::query(
        "UPDATE public.sessions SET revoked_at=clock_timestamp()
        WHERE revoked_at IS NULL AND slack_identity_link_id IN
            (SELECT l FROM unnest($1::uuid[],$2::boolean[]) v(l,e) WHERE NOT e)",
    )
    .bind(&links)
    .bind(&eligible)
    .execute(&mut **tx)
    .await
    .map_err(unavailable)?;
    sqlx::query("UPDATE public.workspace_directory_accounts SET eligible=false,observed_at=$2,fresh_until=$3,
            account_kind='absent',directory_revision=$5
        WHERE workspace_id=$1 AND NOT (slack_user_id=ANY($4))")
        .bind(scope.workspace_id).bind(observed_at).bind(fresh_until).bind(&users)
        .bind(directory_revision)
        .execute(&mut **tx).await.map_err(unavailable)?;
    sqlx::query("INSERT INTO public.workspace_directory_accounts
        (workspace_id,slack_user_id,source_team_id,identity_link_id,principal_id,eligible,observed_at,fresh_until,account_kind,directory_revision)
        SELECT $1,u,$2,l,p,e,$3,$4,k,$10 FROM unnest($5::text[],$6::uuid[],$7::uuid[],$8::boolean[],$9::text[]) v(u,l,p,e,k)
        ON CONFLICT (workspace_id,slack_user_id) DO UPDATE SET
            identity_link_id=EXCLUDED.identity_link_id,principal_id=EXCLUDED.principal_id,
            eligible=EXCLUDED.eligible,observed_at=EXCLUDED.observed_at,fresh_until=EXCLUDED.fresh_until,
            account_kind=EXCLUDED.account_kind,directory_revision=EXCLUDED.directory_revision")
        .bind(scope.workspace_id).bind(&scope.team_id).bind(observed_at).bind(fresh_until)
        .bind(&users).bind(&links).bind(&principals).bind(&eligible).bind(&account_kinds).bind(directory_revision)
        .execute(&mut **tx).await.map_err(unavailable)?;
    viewers.sort_by(|a, b| a.slack_user_id.cmp(&b.slack_user_id));
    let eligible_count = viewers.len() as u32;
    for target in targets {
        if !target.active {
            continue;
        }
        let (changed, auto_disabled) =
            reconcile_membership(tx, &target.scope, viewers.clone(), target.auto_disabled).await?;
        membership_changed |= changed;
        sqlx::query("UPDATE public.workspace_directory_targets SET membership_auto_disabled_revision=$3
            WHERE workspace_id=$1 AND channel_id=$2 AND membership_auto_disabled_revision IS DISTINCT FROM $3")
            .bind(scope.workspace_id).bind(target.scope.channel_id).bind(auto_disabled)
            .execute(&mut **tx).await.map_err(unavailable)?;
    }
    // A complete matching auth.test observation is the only runtime name source.
    // Legacy synthetic constructors carry no name and never overwrite metadata.
    if let Some(name) = snapshot.workspace_name() {
        archive_core::directory::validate_workspace_name(name)?;
        let updated = sqlx::query(
            "UPDATE public.workspaces SET display_name=$3
            WHERE id=$1 AND slack_team_id=$2 AND state='enabled'",
        )
        .bind(scope.workspace_id)
        .bind(&scope.team_id)
        .bind(name)
        .execute(&mut **tx)
        .await
        .map_err(unavailable)?;
        if updated.rows_affected() != 1 {
            return Err(DirectoryError::Rejected);
        }
    }
    let account_evidence_complete = snapshot.account_kinds().is_some();
    let account_evidence_digest = if account_evidence_complete {
        let records = sqlx::query("SELECT slack_user_id,source_team_id,identity_link_id,principal_id,
            eligible,account_kind,directory_revision,observed_at,fresh_until
            FROM public.workspace_directory_accounts WHERE workspace_id=$1 ORDER BY slack_user_id LIMIT 10001")
            .bind(scope.workspace_id).fetch_all(&mut **tx).await.map_err(unavailable)?;
        let mut rows = Vec::with_capacity(records.len());
        for record in records {
            rows.push(DirectoryAccountEvidenceRow {
                slack_user_id: record.try_get("slack_user_id").map_err(unavailable)?,
                source_team_id: record.try_get("source_team_id").map_err(unavailable)?,
                identity_link_id: record.try_get("identity_link_id").map_err(unavailable)?,
                principal_id: record.try_get("principal_id").map_err(unavailable)?,
                eligible: record.try_get("eligible").map_err(unavailable)?,
                kind: DirectoryAccountKind::from_stored(
                    &record
                        .try_get::<String, _>("account_kind")
                        .map_err(unavailable)?,
                )?,
                revision: record.try_get("directory_revision").map_err(unavailable)?,
                observed_at: record.try_get("observed_at").map_err(unavailable)?,
                fresh_until: record.try_get("fresh_until").map_err(unavailable)?,
            });
        }
        Some(
            VerifiedWorkspaceDirectoryEvidence::digest_accounts(
                scope.workspace_id,
                &scope.team_id,
                directory_revision,
                observed_at,
                fresh_until,
                &rows,
            )
            .map_err(|_| DirectoryError::Incomplete)?
            .to_vec(),
        )
    } else {
        None
    };
    sqlx::query(
        "INSERT INTO public.workspace_directory_state
        (workspace_id,channel_id,source_team_id,source_channel_id,active,observed_at,fresh_until,
         freshness_seconds,interval_seconds,membership_auto_disabled_revision,revision,account_evidence_complete,account_evidence_digest)
          VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,NULL,$10,$11,$12)
        ON CONFLICT (workspace_id) DO UPDATE SET active=EXCLUDED.active,
            observed_at=EXCLUDED.observed_at,fresh_until=EXCLUDED.fresh_until,
             freshness_seconds=EXCLUDED.freshness_seconds,interval_seconds=EXCLUDED.interval_seconds,
             revision=EXCLUDED.revision,account_evidence_complete=EXCLUDED.account_evidence_complete,
             account_evidence_digest=EXCLUDED.account_evidence_digest",
    )
    .bind(scope.workspace_id)
    .bind(legacy.map(|t| t.channel_id))
    .bind(&scope.team_id)
    .bind(legacy.map(|t| t.channel_slack_id.as_str()))
    .bind(eligible_count > 0)
    .bind(observed_at)
    .bind(fresh_until)
    .bind(freshness_seconds as i32)
    .bind(interval_seconds as i32)
    .bind(directory_revision)
    .bind(account_evidence_complete)
    .bind(account_evidence_digest)
    .execute(&mut **tx)
    .await
    .map_err(unavailable)?;
    // Preserve the initial legacy marker as a compatibility projection only.
    sqlx::query("UPDATE public.workspace_directory_state d SET membership_auto_disabled_revision=t.membership_auto_disabled_revision
        FROM public.workspace_directory_targets t WHERE d.workspace_id=$1
            AND t.workspace_id=d.workspace_id AND t.channel_id=d.channel_id
            AND d.membership_auto_disabled_revision IS DISTINCT FROM t.membership_auto_disabled_revision")
        .bind(scope.workspace_id).execute(&mut **tx).await.map_err(unavailable)?;
    let still_fresh: bool = sqlx::query_scalar("SELECT $1::timestamptz>clock_timestamp()")
        .bind(fresh_until)
        .fetch_one(&mut **tx)
        .await
        .map_err(unavailable)?;
    if !still_fresh {
        return Err(DirectoryError::Rejected);
    }
    let inactive: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM public.workspace_directory_accounts
        WHERE workspace_id=$1 AND NOT eligible",
    )
    .bind(scope.workspace_id)
    .fetch_one(&mut **tx)
    .await
    .map_err(unavailable)?;
    Ok(DirectoryReport {
        registered: new_links.len() as u32,
        eligible: eligible_count,
        inactive: u32::try_from(inactive).map_err(|_| DirectoryError::Capacity)?,
        pages: snapshot.pages(),
        membership_changed,
    })
}

async fn reconcile_membership(
    tx: &mut Transaction<'_, Postgres>,
    target: &DirectoryScope,
    viewers: Vec<MembershipViewer>,
    auto_disabled: Option<Uuid>,
) -> Result<(bool, Option<Uuid>), DirectoryError> {
    let old = sqlx::query(
        "SELECT scope_json,scope_digest,source_team_id,source_channel_id,enabled,revision
        FROM public.membership_sync_state WHERE workspace_id=$1 AND channel_id=$2 FOR UPDATE",
    )
    .bind(target.workspace_id)
    .bind(target.channel_id)
    .fetch_optional(&mut **tx)
    .await
    .map_err(unavailable)?;
    let empty = viewers.is_empty();
    let scope = MembershipScope {
        workspace_id: target.workspace_id,
        channel_id: target.channel_id,
        slack_team_id: target.team_id.clone(),
        slack_channel_id: target.channel_slack_id.clone(),
        viewers,
    };
    let mut can_enable = true;
    if let Some(old) = &old {
        let stored: MembershipScope =
            serde_json::from_value(old.try_get("scope_json").map_err(unavailable)?)
                .map_err(|_| DirectoryError::Rejected)?;
        let digest: Vec<u8> = old.try_get("scope_digest").map_err(unavailable)?;
        if stored.workspace_id != target.workspace_id
            || stored.channel_id != target.channel_id
            || stored.slack_team_id != target.team_id
            || stored.slack_channel_id != target.channel_slack_id
            || old
                .try_get::<String, _>("source_team_id")
                .map_err(unavailable)?
                != target.team_id
            || old
                .try_get::<String, _>("source_channel_id")
                .map_err(unavailable)?
                != target.channel_slack_id
            || stored
                .fingerprint()
                .map_err(|_| DirectoryError::Rejected)?
                .as_slice()
                != digest.as_slice()
        {
            return Err(DirectoryError::Rejected);
        }
        let enabled: bool = old.try_get("enabled").map_err(unavailable)?;
        let revision: Uuid = old.try_get("revision").map_err(unavailable)?;
        can_enable = enabled || auto_disabled == Some(revision);
        if empty && !enabled {
            return Ok((false, auto_disabled.filter(|r| *r == revision)));
        }
        if !empty
            && stored.fingerprint().map_err(|_| DirectoryError::Rejected)?
                == scope.fingerprint().map_err(|_| DirectoryError::Rejected)?
            && (enabled || !can_enable)
        {
            return Ok((false, None));
        }
    } else if empty {
        return Ok((false, None));
    }

    // Removed viewers lose evidence atomically. Repeated unchanged observations
    // never execute this UPDATE, so normal refresh cannot invalidate cursors.
    let remaining: Vec<String> = scope
        .viewers
        .iter()
        .map(|v| v.slack_user_id.clone())
        .collect();
    sqlx::query("UPDATE public.memberships SET state='inactive',checked_at=clock_timestamp(),
        fresh_until=LEAST(fresh_until,clock_timestamp()),generation=generation+1
        WHERE workspace_id=$1 AND channel_id=$2 AND source=$3
            AND NOT (slack_user_id=ANY($4)) AND (state<>'inactive' OR fresh_until>clock_timestamp())")
        .bind(target.workspace_id).bind(target.channel_id).bind(MEMBERSHIP_SOURCE).bind(&remaining)
        .execute(&mut **tx).await.map_err(unavailable)?;
    let revision = Uuid::new_v4();
    if empty {
        sqlx::query("UPDATE public.membership_sync_state SET enabled=false,revision=$3,fence=fence+1,
            run_id=NULL,observed_at=NULL,fresh_until=NULL,lease_expires_at=NULL,configured_at=clock_timestamp()
            WHERE workspace_id=$1 AND channel_id=$2")
            .bind(target.workspace_id).bind(target.channel_id).bind(revision)
            .execute(&mut **tx).await.map_err(unavailable)?;
        return Ok((true, Some(revision)));
    }
    let digest = scope.fingerprint().map_err(|_| DirectoryError::Rejected)?;
    let json = serde_json::to_value(&scope).map_err(|_| DirectoryError::Rejected)?;
    if old.is_none() {
        sqlx::query("INSERT INTO public.membership_sync_state
            (workspace_id,channel_id,source_team_id,source_channel_id,scope_json,scope_digest,revision,
             freshness_seconds,interval_seconds,fence) VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,1)")
            .bind(target.workspace_id).bind(target.channel_id).bind(&target.team_id).bind(&target.channel_slack_id)
            .bind(json).bind(digest.as_slice()).bind(revision)
            .bind(MEMBERSHIP_FRESHNESS_SECONDS as i32).bind(MEMBERSHIP_INTERVAL_SECONDS as i32)
            .execute(&mut **tx).await.map_err(unavailable)?;
    } else {
        sqlx::query("UPDATE public.membership_sync_state SET scope_json=$3,scope_digest=$4,revision=$5,
            enabled=$6,fence=fence+1,run_id=NULL,observed_at=NULL,fresh_until=NULL,
            lease_expires_at=NULL,configured_at=clock_timestamp() WHERE workspace_id=$1 AND channel_id=$2")
            .bind(target.workspace_id).bind(target.channel_id).bind(json).bind(digest.as_slice())
            .bind(revision).bind(can_enable).execute(&mut **tx).await.map_err(unavailable)?;
    }
    Ok((true, None))
}

// Exact allowed columns, not table-level INSERT/UPDATE. Required privileges are
// checked as well, so startup fails before the first partial attempt. Catalog
// checks include effective PUBLIC privileges and every reachable role.
const DIRECTORY_ROLE_ALLOWED: &str = r#"
WITH RECURSIVE reachable(oid) AS (
 SELECT oid FROM pg_catalog.pg_roles WHERE rolname IN (current_user,session_user)
 UNION SELECT m.roleid FROM pg_catalog.pg_auth_members m JOIN reachable r ON r.oid=m.member
), roles AS (SELECT r.* FROM pg_catalog.pg_roles r JOIN reachable x USING(oid)),
relations AS (SELECT c.* FROM pg_catalog.pg_class c JOIN pg_catalog.pg_namespace n ON n.oid=c.relnamespace
 WHERE n.nspname='public' AND c.relkind IN ('r','p','v','m','f')),
columns AS (SELECT c.oid,c.relname,a.attnum,a.attname FROM relations c
 JOIN pg_catalog.pg_attribute a ON a.attrelid=c.oid WHERE a.attnum>0 AND NOT a.attisdropped),
inserts(relation,names) AS (VALUES
 ('principals',ARRAY['id','display_name']),
 ('slack_users',ARRAY['workspace_id','slack_user_id','display_name']),
 ('slack_identity_links',ARRAY['id','principal_id','workspace_id','slack_user_id','verified_at']),
 ('browser_login_policies',ARRAY['slack_identity_link_id','enabled']),
 ('membership_sync_state',ARRAY['workspace_id','channel_id','source_team_id','source_channel_id','scope_json',
     'scope_digest','revision','freshness_seconds','interval_seconds','fence']),
  ('workspace_directory_state',ARRAY['workspace_id','channel_id','source_team_id','source_channel_id','active',
      'observed_at','fresh_until','freshness_seconds','interval_seconds','membership_auto_disabled_revision',
      'revision','account_evidence_complete','account_evidence_digest']),
  ('workspace_directory_accounts',ARRAY['workspace_id','slack_user_id','source_team_id','identity_link_id',
        'principal_id','eligible','observed_at','fresh_until','account_kind','directory_revision']),
  ('slack_method_budget',ARRAY['workspace_id','source_team_id','method','next_allowed_at']),
   ('workspace_directory_targets',ARRAY['workspace_id','channel_id','source_team_id','source_channel_id']),
  ('workspace_directory_schedule',ARRAY['workspace_id','channel_id','source_team_id','source_channel_id','next_attempt_at'])
), updates(relation,names) AS (VALUES
  ('workspaces',ARRAY['display_name']),
 ('sessions',ARRAY['revoked_at']), ('memberships',ARRAY['state','checked_at','fresh_until','generation']),
 ('membership_sync_state',ARRAY['scope_json','scope_digest','revision','enabled','fence','run_id','observed_at',
     'fresh_until','lease_expires_at','configured_at']),
  ('workspace_directory_state',ARRAY['active','observed_at','fresh_until','freshness_seconds','interval_seconds',
      'membership_auto_disabled_revision','revision','account_evidence_complete','account_evidence_digest']),
    ('workspace_directory_accounts',ARRAY['identity_link_id','principal_id','eligible','observed_at','fresh_until','account_kind','directory_revision']),
    ('slack_method_budget',ARRAY['next_allowed_at','blocked']),
   ('workspace_directory_targets',ARRAY['enabled','membership_auto_disabled_revision']),
  ('workspace_directory_schedule',ARRAY['next_attempt_at','blocked'])
)
SELECT NOT EXISTS (SELECT 1 FROM roles WHERE rolsuper OR rolbypassrls OR rolcreaterole OR rolcreatedb
 OR rolreplication OR pg_catalog.left(rolname,3)='pg_')
AND NOT EXISTS (SELECT 1 FROM pg_catalog.pg_auth_members m JOIN reachable r ON r.oid=m.member WHERE m.admin_option)
AND NOT EXISTS (SELECT 1 FROM relations c JOIN reachable r ON r.oid=c.relowner)
AND NOT EXISTS (SELECT 1 FROM relations WHERE relrowsecurity)
AND NOT EXISTS (SELECT 1 FROM pg_catalog.pg_namespace n JOIN reachable r ON r.oid=n.nspowner WHERE n.nspname='public')
AND NOT EXISTS (SELECT 1 FROM pg_catalog.pg_database d JOIN reachable r ON r.oid=d.datdba WHERE d.datname=current_database())
AND NOT EXISTS (SELECT 1 FROM roles r WHERE pg_catalog.has_schema_privilege(r.oid,'public','CREATE')
 OR pg_catalog.has_schema_privilege(r.oid,'public','USAGE WITH GRANT OPTION')
 OR pg_catalog.has_database_privilege(r.oid,current_database(),'CREATE'))
AND NOT EXISTS (SELECT 1 FROM roles r CROSS JOIN relations c
 WHERE pg_catalog.has_table_privilege(r.oid,c.oid,'INSERT,UPDATE,DELETE,TRUNCATE,REFERENCES,TRIGGER')
 OR pg_catalog.has_table_privilege(r.oid,c.oid,'SELECT WITH GRANT OPTION')
 OR CASE WHEN pg_catalog.current_setting('server_version_num')::integer>=170000
     THEN pg_catalog.has_table_privilege(r.oid,c.oid,'MAINTAIN') ELSE false END)
AND NOT EXISTS (SELECT 1 FROM roles r CROSS JOIN columns c
 WHERE (pg_catalog.has_column_privilege(r.oid,c.oid,c.attnum,'INSERT')
     AND NOT EXISTS (SELECT 1 FROM inserts i WHERE i.relation=c.relname AND c.attname=ANY(i.names)))
 OR (pg_catalog.has_column_privilege(r.oid,c.oid,c.attnum,'UPDATE')
     AND NOT EXISTS (SELECT 1 FROM updates u WHERE u.relation=c.relname AND c.attname=ANY(u.names)))
 OR pg_catalog.has_column_privilege(r.oid,c.oid,c.attnum,'REFERENCES')
 OR pg_catalog.has_column_privilege(r.oid,c.oid,c.attnum,'SELECT WITH GRANT OPTION,INSERT WITH GRANT OPTION,UPDATE WITH GRANT OPTION'))
AND NOT EXISTS (SELECT 1 FROM roles r CROSS JOIN pg_catalog.pg_class c
 JOIN pg_catalog.pg_namespace n ON n.oid=c.relnamespace WHERE n.nspname='public' AND c.relkind='S'
 AND (c.relowner=r.oid OR pg_catalog.has_sequence_privilege(r.oid,c.oid,'USAGE,UPDATE')
     OR pg_catalog.has_sequence_privilege(r.oid,c.oid,'SELECT WITH GRANT OPTION')))
AND NOT EXISTS (SELECT 1 FROM roles r CROSS JOIN pg_catalog.pg_proc p
 JOIN pg_catalog.pg_namespace n ON n.oid=p.pronamespace
 WHERE n.nspname NOT IN ('pg_catalog','information_schema') AND p.prosecdef
 AND (p.proowner=r.oid OR pg_catalog.has_function_privilege(r.oid,p.oid,'EXECUTE')))
AND pg_catalog.has_schema_privilege(current_user,'public','USAGE')
AND NOT EXISTS (SELECT 1 FROM (VALUES ('workspaces'),('channels'),('collection_targets'),('principals'),
 ('slack_users'),('slack_identity_links'),('browser_login_policies'),('sessions'),('memberships'),
  ('membership_sync_state'),('workspace_directory_state'),('workspace_directory_accounts'),
   ('workspace_directory_schedule'),('workspace_directory_targets')) required(name)
 WHERE NOT pg_catalog.has_table_privilege(current_user,'public.'||required.name,'SELECT'))
AND NOT EXISTS (SELECT 1 FROM inserts i CROSS JOIN LATERAL unnest(i.names) c(name)
  WHERE i.relation<>'slack_method_budget' AND NOT pg_catalog.has_column_privilege(current_user,'public.'||i.relation,c.name,'INSERT'))
AND NOT EXISTS (SELECT 1 FROM updates u CROSS JOIN LATERAL unnest(u.names) c(name)
  WHERE u.relation<>'slack_method_budget' AND NOT pg_catalog.has_column_privilege(current_user,'public.'||u.relation,c.name,'UPDATE'))
"#;

const BUDGET_ROLE_REQUIRED: &str = r#"
SELECT NOT EXISTS (SELECT 1 FROM unnest(ARRAY['workspace_id','source_team_id','method','next_allowed_at','blocked']) c(name)
    WHERE NOT pg_catalog.has_column_privilege(current_user,'public.slack_method_budget',c.name,'SELECT'))
AND NOT EXISTS (SELECT 1 FROM unnest(ARRAY['workspace_id','source_team_id','method','next_allowed_at']) c(name)
    WHERE NOT pg_catalog.has_column_privilege(current_user,'public.slack_method_budget',c.name,'INSERT'))
AND NOT EXISTS (SELECT 1 FROM unnest(ARRAY['next_allowed_at','blocked']) c(name)
    WHERE NOT pg_catalog.has_column_privilege(current_user,'public.slack_method_budget',c.name,'UPDATE'))
"#;
