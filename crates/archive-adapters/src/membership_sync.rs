//! Durable, per-channel publication of complete, explicitly scoped memberships.
//!
//! Provisioning uses a separate administrator pool. Runtime admission accepts
//! only the column-scoped writer documented in migration 0013. Neither path
//! creates identities, changes account flags, or approves collection/login.

use std::{collections::BTreeMap, future::Future, time::Duration};

use archive_core::directory::{DirectoryAccountKind, DirectoryScope, WorkspaceDirectoryScope};
use archive_core::membership::{
    CompleteMembershipSnapshot, DirectoryAccountEvidenceRow, DirectoryEvidenceStamp,
    DirectoryMembershipSyncStore, MAX_FRESHNESS_SECONDS, MEMBERSHIP_SOURCE, MembershipAttempt,
    MembershipScope, MembershipSyncError, MembershipSyncStore, MembershipSyncSummary,
    VerifiedWorkspaceDirectoryEvidence,
};
use async_trait::async_trait;
use chrono::{DateTime, TimeDelta, Utc};
use sqlx::{PgPool, Postgres, Row, Transaction};
use uuid::Uuid;

const DATABASE_DEADLINE: Duration = Duration::from_secs(10);
const MAX_LEASE_SECONDS: u32 = 300;
const MAX_BACKOFF_SECONDS: u32 = 1800;
const ADMISSION_LOCK: &str = "SELECT pg_catalog.pg_advisory_xact_lock(1836217138, 120012)";

#[derive(Clone)]
pub struct PgMembershipSync {
    pool: PgPool,
}

#[derive(sqlx::FromRow)]
struct SyncState {
    source_team_id: String,
    source_channel_id: String,
    scope_json: serde_json::Value,
    scope_digest: Vec<u8>,
    revision: Uuid,
    enabled: bool,
    freshness_seconds: i32,
    interval_seconds: i32,
    fence: i64,
    run_id: Option<Uuid>,
    observed_at: Option<DateTime<Utc>>,
    fresh_until: Option<DateTime<Utc>>,
    lease_expires_at: Option<DateTime<Utc>>,
    next_attempt_at: DateTime<Utc>,
    blocked: bool,
    failure_count: i32,
}

impl SyncState {
    fn scope(&self) -> Result<MembershipScope, MembershipSyncError> {
        let scope: MembershipScope = serde_json::from_value(self.scope_json.clone())
            .map_err(|_| MembershipSyncError::Configuration)?;
        let digest = scope.fingerprint()?;
        if self.scope_digest.as_slice() != digest.as_slice()
            || self.source_team_id != scope.slack_team_id
            || self.source_channel_id != scope.slack_channel_id
        {
            return Err(MembershipSyncError::Configuration);
        }
        Ok(scope)
    }

    fn matches_scope(&self, scope: &MembershipScope) -> Result<(), MembershipSyncError> {
        let stored = self.scope()?;
        if stored.workspace_id != scope.workspace_id
            || stored.channel_id != scope.channel_id
            || self.scope_digest.as_slice() != scope.fingerprint()?.as_slice()
        {
            return Err(MembershipSyncError::ScopeRejected);
        }
        Ok(())
    }

    fn matches_attempt(&self, attempt: &MembershipAttempt) -> Result<(), MembershipSyncError> {
        // An old configuration is a stale claim, not a reason to block the new one.
        self.matches_scope(&attempt.scope)
            .map_err(|_| MembershipSyncError::StaleAttempt)?;
        if !self.enabled
            || self.blocked
            || self.revision != attempt.revision
            || self.run_id != Some(attempt.run_id)
            || self.fence != attempt.fence
            || self.observed_at != Some(attempt.observed_at)
            || self.fresh_until != Some(attempt.fresh_until)
        {
            return Err(MembershipSyncError::StaleAttempt);
        }
        Ok(())
    }
}

impl PgMembershipSync {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    /// One complete, current workspace account proof for all explicitly selected
    /// channels. It contains no names/email and never grants channel membership.
    pub async fn load_workspace_directory_evidence(
        &self,
        scope: &WorkspaceDirectoryScope,
    ) -> Result<VerifiedWorkspaceDirectoryEvidence, MembershipSyncError> {
        scope
            .validate()
            .map_err(|_| MembershipSyncError::Configuration)?;
        bounded(async {
            let mut tx = transaction(&self.pool, true).await?;
            let evidence = load_directory_evidence_tx(&mut tx, scope).await?;
            tx.commit().await.map_err(unavailable)?;
            Ok(evidence)
        })
        .await
    }

    /// Resume admission BEFORE another provider request. The same durable claim
    /// and directory proof must still be valid; no DB transaction spans HTTP.
    pub async fn validate_directory_attempt(
        &self,
        attempt: &MembershipAttempt,
        stamp: &DirectoryEvidenceStamp,
    ) -> Result<(), MembershipSyncError> {
        bounded(async {
            let mut tx = transaction(&self.pool, true).await?;
            let state = load_state(&mut tx, &attempt.scope)
                .await?
                .ok_or(MembershipSyncError::StaleAttempt)?;
            state.matches_attempt(attempt)?;
            let now = server_now(&mut tx).await?;
            if attempt.fresh_until <= now || state.lease_expires_at.is_none_or(|lease| lease <= now)
            {
                return Err(MembershipSyncError::StaleAttempt);
            }
            validate_bindings(&mut tx, &attempt.scope).await?;
            verify_directory_stamp(&mut tx, &attempt.scope, stamp).await?;
            tx.commit().await.map_err(unavailable)
        })
        .await
    }

    /// New directory path only: permanent current-channel denial also expires
    /// sync-owned ACLs immediately. Legacy acquisition-failure semantics stay
    /// unchanged. Neither collection policy nor other writers' rows are altered.
    pub async fn record_directory_failure(
        &self,
        attempt: &MembershipAttempt,
        failure: MembershipSyncError,
    ) -> Result<(), MembershipSyncError> {
        bounded(async {
            let mut tx = transaction(&self.pool, true).await?;
            let state = load_state(&mut tx, &attempt.scope)
                .await?
                .ok_or(MembershipSyncError::StaleAttempt)?;
            state.matches_attempt(attempt)?;
            let now = server_now(&mut tx).await?;
            fail_state(
                &mut tx,
                &attempt.scope,
                &state,
                now,
                Failure::from_error(failure),
            )
            .await?;
            if matches!(
                failure,
                MembershipSyncError::Blocked | MembershipSyncError::ScopeRejected
            ) {
                retire(&mut tx, &attempt.scope, None).await?;
            }
            tx.commit().await.map_err(unavailable)
        })
        .await
    }

    /// Consume an obsolete directory-backed claim without provider-failure
    /// exponential backoff. This is NOT a proof rebase: partial pages are dropped.
    /// A full current sealed directory proof must still match the exact viewer
    /// scope, bindings and unexpired claim/lease under the common admission lock.
    /// Replaced/expired claims, missing proofs and changed viewers cannot use it.
    pub async fn discard_obsolete_directory_attempt(
        &self,
        attempt: &MembershipAttempt,
        old: &DirectoryEvidenceStamp,
    ) -> Result<bool, MembershipSyncError> {
        if old.workspace_id() != attempt.scope.workspace_id
            || old.team_id() != attempt.scope.slack_team_id
        {
            return Err(MembershipSyncError::StaleAttempt);
        }
        bounded(async {
            let mut tx = transaction(&self.pool, true).await?;
            let state = load_state(&mut tx, &attempt.scope)
                .await?
                .ok_or(MembershipSyncError::StaleAttempt)?;
            state.matches_attempt(attempt)?;
            let now = server_now(&mut tx).await?;
            if attempt.observed_at > now
                || attempt.fresh_until <= now
                || state.lease_expires_at.is_none_or(|lease| lease <= now)
            {
                return Ok(false);
            }
            validate_bindings(&mut tx, &attempt.scope).await?;
            let current = load_directory_evidence_tx(
                &mut tx,
                &WorkspaceDirectoryScope {
                    workspace_id: attempt.scope.workspace_id,
                    team_id: attempt.scope.slack_team_id.clone(),
                },
            )
            .await?;
            current.validate_scope(&attempt.scope, server_now(&mut tx).await?)?;
            if current.stamp() == old {
                tx.commit().await.map_err(unavailable)?;
                return Ok(false);
            }
            // Only forward trusted observations qualify. A tuple/viewer change
            // remains a normal fenced rejection, never an accelerated retry.
            if current.stamp().observed_at() <= old.observed_at() {
                return Ok(false);
            }
            let cleared = sqlx::query(
                "UPDATE public.membership_sync_state SET
                run_id=NULL,observed_at=NULL,fresh_until=NULL,lease_expires_at=NULL,
                next_attempt_at=clock_timestamp()+interval '1 second'
                WHERE workspace_id=$1 AND channel_id=$2 AND revision=$3 AND run_id=$4 AND fence=$5
                    AND enabled AND NOT blocked AND observed_at<=clock_timestamp()
                    AND fresh_until>clock_timestamp() AND lease_expires_at>clock_timestamp()",
            )
            .bind(attempt.scope.workspace_id)
            .bind(attempt.scope.channel_id)
            .bind(attempt.revision)
            .bind(attempt.run_id)
            .bind(attempt.fence)
            .execute(&mut *tx)
            .await
            .map_err(unavailable)?;
            if cleared.rows_affected() != 1 {
                return Err(MembershipSyncError::StaleAttempt);
            }
            // Do not alter failure_count/provider failure history, last completed markers, memberships,
            // configured freshness/interval, or the independently durable budget.
            tx.commit().await.map_err(unavailable)?;
            Ok(true)
        })
        .await
    }

    /// Resolve only the explicitly fixed, currently collected directory target.
    /// Read afresh each runtime cycle; begin/commit independently validate the
    /// resulting scope and retire stale claims when reconciliation changes it.
    pub async fn load_directory_scope(
        &self,
        target: &DirectoryScope,
    ) -> Result<Option<MembershipScope>, MembershipSyncError> {
        target
            .validate()
            .map_err(|_| MembershipSyncError::Configuration)?;
        bounded(async {
            let mut tx = transaction(&self.pool, true).await?;
            let row = sqlx::query(
                "SELECT s.scope_json,s.scope_digest FROM public.membership_sync_state s
                 JOIN public.workspace_directory_state d ON d.workspace_id=s.workspace_id
                      AND d.source_team_id=s.source_team_id
                 JOIN public.workspace_directory_targets t ON t.workspace_id=s.workspace_id
                      AND t.channel_id=s.channel_id AND t.source_team_id=s.source_team_id
                      AND t.source_channel_id=s.source_channel_id AND t.enabled
                 WHERE s.workspace_id=$1 AND s.channel_id=$2 AND s.source_team_id=$3
                     AND s.source_channel_id=$4 AND s.enabled AND d.enabled AND d.active
                     AND d.observed_at<=clock_timestamp() AND d.fresh_until>clock_timestamp()",
            )
            .bind(target.workspace_id)
            .bind(target.channel_id)
            .bind(&target.team_id)
            .bind(&target.channel_slack_id)
            .fetch_optional(&mut *tx)
            .await
            .map_err(unavailable)?;
            let Some(row) = row else {
                return Ok(None);
            };
            let scope: MembershipScope =
                serde_json::from_value(row.try_get("scope_json").map_err(unavailable)?)
                    .map_err(|_| MembershipSyncError::Configuration)?;
            let digest: Vec<u8> = row.try_get("scope_digest").map_err(unavailable)?;
            if scope.workspace_id != target.workspace_id
                || scope.channel_id != target.channel_id
                || scope.slack_team_id != target.team_id
                || scope.slack_channel_id != target.channel_slack_id
                || scope.fingerprint()?.as_slice() != digest.as_slice()
            {
                return Err(MembershipSyncError::ScopeRejected);
            }
            validate_bindings(&mut tx, &scope).await?;
            tx.commit().await.map_err(unavailable)?;
            Ok(Some(scope))
        })
        .await
    }

    /// Startup admission for the runtime pool, including SET ROLE reachability.
    /// Provisioning must use a different pool; owner is rejected here.
    pub async fn check_role(&self) -> Result<(), MembershipSyncError> {
        bounded(async {
            let mut tx = transaction(&self.pool, false).await?;
            let allowed: bool = sqlx::query_scalar(WRITER_ROLE_ALLOWED)
                .fetch_one(&mut *tx)
                .await
                .map_err(unavailable)?;
            if !allowed {
                return Err(MembershipSyncError::Configuration);
            }
            tx.commit().await.map_err(unavailable)
        })
        .await
    }

    pub async fn check_budget_role(&self) -> Result<(), MembershipSyncError> {
        self.check_role().await?;
        bounded(async {
            let allowed: bool = sqlx::query_scalar(BUDGET_ROLE_REQUIRED)
                .fetch_one(&self.pool)
                .await
                .map_err(unavailable)?;
            if allowed {
                Ok(())
            } else {
                Err(MembershipSyncError::Configuration)
            }
        })
        .await
    }

    /// Administrator-only provisioning, never an HTTP operation. Reconfiguring
    /// even an identical scope advances its revision/fence and clears a block.
    /// The interval must be strictly shorter than the freshness horizon.
    pub async fn configure(
        &self,
        scope: &MembershipScope,
        freshness_seconds: u32,
        interval_seconds: u32,
    ) -> Result<(), MembershipSyncError> {
        validate_configuration(scope, freshness_seconds, interval_seconds)?;
        bounded(async {
            let mut tx = transaction(&self.pool, true).await?;
            configure_tx(&mut tx, scope, freshness_seconds, interval_seconds).await?;
            tx.commit().await.map_err(unavailable)
        })
        .await
    }

    /// Retire this configuration's sync-owned rows and invalidate every claim.
    /// A stale scope cannot disable a replacement configuration.
    pub async fn disable(&self, scope: &MembershipScope) -> Result<(), MembershipSyncError> {
        scope.validate()?;
        bounded(async {
            let mut tx = transaction(&self.pool, true).await?;
            disable_tx(&mut tx, scope).await?;
            tx.commit().await.map_err(unavailable)
        })
        .await
    }
}

pub(crate) fn validate_configuration(
    scope: &MembershipScope,
    freshness_seconds: u32,
    interval_seconds: u32,
) -> Result<(), MembershipSyncError> {
    scope.validate()?;
    if !(60..=MAX_FRESHNESS_SECONDS).contains(&freshness_seconds)
        || !(1..=MAX_FRESHNESS_SECONDS).contains(&interval_seconds)
        || interval_seconds >= freshness_seconds
    {
        return Err(MembershipSyncError::Configuration);
    }
    Ok(())
}

/// Caller owns a READ COMMITTED transaction and holds the common admission lock.
/// Does not commit; public configure and atomic trial provisioning share this SQL.
pub(crate) async fn configure_tx(
    tx: &mut Transaction<'_, Postgres>,
    scope: &MembershipScope,
    freshness_seconds: u32,
    interval_seconds: u32,
) -> Result<(), MembershipSyncError> {
    validate_configuration(scope, freshness_seconds, interval_seconds)?;
    let mut canonical = scope.clone();
    canonical
        .viewers
        .sort_by(|left, right| left.slack_user_id.cmp(&right.slack_user_id));
    let digest = canonical.fingerprint()?;
    let json = serde_json::to_value(&canonical).map_err(|_| MembershipSyncError::Configuration)?;
    administrator(tx).await?;
    let previous = load_state(tx, scope).await?;
    validate_bindings(tx, scope).await?;
    ensure_owned_rows(tx, scope).await?;
    if let Some(previous) = previous {
        let old = previous.scope()?;
        if old.slack_team_id != scope.slack_team_id
            || old.slack_channel_id != scope.slack_channel_id
        {
            // A reused target cannot inherit evidence for its previous binding.
            retire(tx, &old, None).await?;
        } else {
            // Never retire unrelated rows or silently adopt a legacy source.
            let removed: Vec<String> = old
                .viewers
                .iter()
                .filter(|viewer| {
                    !scope
                        .viewers
                        .iter()
                        .any(|current| current.slack_user_id == viewer.slack_user_id)
                })
                .map(|viewer| viewer.slack_user_id.clone())
                .collect();
            retire(tx, scope, Some(&removed)).await?;
        }
    }
    let updated = sqlx::query(
        "INSERT INTO public.membership_sync_state
            (workspace_id, channel_id, source_team_id, source_channel_id,
             scope_json, scope_digest, revision, freshness_seconds, interval_seconds, fence)
         VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,1)
         ON CONFLICT (workspace_id, channel_id) DO UPDATE SET
            source_team_id = EXCLUDED.source_team_id,
            source_channel_id = EXCLUDED.source_channel_id,
            scope_json = EXCLUDED.scope_json, scope_digest = EXCLUDED.scope_digest,
            revision = EXCLUDED.revision, enabled = true,
            freshness_seconds = EXCLUDED.freshness_seconds,
            interval_seconds = EXCLUDED.interval_seconds,
            fence = membership_sync_state.fence + 1,
            run_id = NULL, observed_at = NULL, fresh_until = NULL, lease_expires_at = NULL,
            next_attempt_at = clock_timestamp(), blocked = false, failure_count = 0,
            last_failure_code = NULL, last_failure_at = NULL,
            configured_at = clock_timestamp()
         WHERE membership_sync_state.fence < 9223372036854775807",
    )
    .bind(scope.workspace_id)
    .bind(scope.channel_id)
    .bind(&scope.slack_team_id)
    .bind(&scope.slack_channel_id)
    .bind(json)
    .bind(digest.as_slice())
    .bind(Uuid::new_v4())
    .bind(freshness_seconds as i32)
    .bind(interval_seconds as i32)
    .execute(&mut **tx)
    .await
    .map_err(unavailable)?;
    if updated.rows_affected() != 1 {
        return Err(MembershipSyncError::Configuration);
    }
    Ok(())
}

/// Caller owns a READ COMMITTED transaction and holds the common admission lock.
/// Revocation deliberately does not require currently admitted live bindings.
pub(crate) async fn disable_tx(
    tx: &mut Transaction<'_, Postgres>,
    scope: &MembershipScope,
) -> Result<(), MembershipSyncError> {
    scope.validate()?;
    administrator(tx).await?;
    let state = load_state(tx, scope)
        .await?
        .ok_or(MembershipSyncError::ScopeRejected)?;
    state.matches_scope(scope)?;
    retire(tx, scope, None).await?;
    let updated = sqlx::query(
        "UPDATE public.membership_sync_state SET enabled = false,
            revision = $3, fence = fence + 1,
            run_id = NULL, observed_at = NULL, fresh_until = NULL, lease_expires_at = NULL,
            configured_at = clock_timestamp()
         WHERE workspace_id = $1 AND channel_id = $2 AND fence < 9223372036854775807",
    )
    .bind(scope.workspace_id)
    .bind(scope.channel_id)
    .bind(Uuid::new_v4())
    .execute(&mut **tx)
    .await
    .map_err(unavailable)?;
    if updated.rows_affected() != 1 {
        return Err(MembershipSyncError::Configuration);
    }
    Ok(())
}

/// Returns the enabled flag only if the complete stored scope still matches.
/// A non-locking read supports inspect's READ ONLY transaction.
pub(crate) async fn matching_configuration_tx(
    tx: &mut Transaction<'_, Postgres>,
    scope: &MembershipScope,
    lock: bool,
) -> Result<Option<bool>, MembershipSyncError> {
    let state = load_state_with_lock(tx, scope, lock).await?;
    state
        .map(|state| {
            state.matches_scope(scope)?;
            Ok(state.enabled)
        })
        .transpose()
}

#[async_trait]
impl MembershipSyncStore for PgMembershipSync {
    async fn begin(
        &self,
        scope: &MembershipScope,
    ) -> Result<MembershipAttempt, MembershipSyncError> {
        scope.validate()?;
        bounded(async {
            let mut tx = transaction(&self.pool, true).await?;
            let state = load_state(&mut tx, scope)
                .await?
                .ok_or(MembershipSyncError::ScopeRejected)?;
            state.matches_scope(scope)?;
            if !state.enabled || state.blocked {
                return Err(MembershipSyncError::Blocked);
            }
            let now = server_now(&mut tx).await?;
            if let Some(lease) = state.lease_expires_at {
                if lease > now {
                    return Err(MembershipSyncError::Deferred { retry_at: lease });
                }
                // Cancellation/crash left no failure callback. Consume the old
                // run and persist retry metadata; membership values stay intact.
                let retry_at = fail_state(&mut tx, scope, &state, now, Failure::expired()).await?;
                tx.commit().await.map_err(unavailable)?;
                return Err(MembershipSyncError::Deferred { retry_at });
            }
            if state.next_attempt_at > now {
                return Err(MembershipSyncError::Deferred {
                    retry_at: state.next_attempt_at,
                });
            }
            // Structural mapping failures block until explicit reconfiguration.
            // Directory freshness/account changes reject this acquisition without
            // permanently blocking the remaining viewers or resetting scheduling.
            // No failed acquisition can modify the last complete snapshot.
            if let Err(error) = validate_bindings(&mut tx, scope).await {
                if error == MembershipSyncError::ScopeRejected {
                    fail_state(&mut tx, scope, &state, now, Failure::from_error(error)).await?;
                    tx.commit().await.map_err(unavailable)?;
                }
                return Err(error);
            }
            if let Err(error) = ensure_owned_rows(&mut tx, scope).await {
                if error == MembershipSyncError::ScopeRejected {
                    fail_state(&mut tx, scope, &state, now, Failure::from_error(error)).await?;
                    tx.commit().await.map_err(unavailable)?;
                }
                return Err(error);
            }
            let now = server_now(&mut tx).await?;
            let freshness = u32::try_from(state.freshness_seconds)
                .map_err(|_| MembershipSyncError::Configuration)?;
            let fresh_until = after(now, freshness)?;
            let lease = after(now, freshness.min(MAX_LEASE_SECONDS))?;
            let fence = state
                .fence
                .checked_add(1)
                .ok_or(MembershipSyncError::Configuration)?;
            let run_id = Uuid::new_v4();
            sqlx::query(
                "UPDATE public.membership_sync_state SET fence = $3, run_id = $4,
                    observed_at = $5, fresh_until = $6, lease_expires_at = $7,
                    next_attempt_at = $7
                 WHERE workspace_id = $1 AND channel_id = $2",
            )
            .bind(scope.workspace_id)
            .bind(scope.channel_id)
            .bind(fence)
            .bind(run_id)
            .bind(now)
            .bind(fresh_until)
            .bind(lease)
            .execute(&mut *tx)
            .await
            .map_err(unavailable)?;
            // Read in the same transaction that validate_bindings admitted. The flag
            // only selects the Slack channel shape the source may accept.
            let channel_private: bool = sqlx::query_scalar(
                "SELECT c.kind = 'private' FROM public.channels c
                 WHERE c.workspace_id = $1 AND c.id = $2 AND c.slack_channel_id = $3",
            )
            .bind(scope.workspace_id)
            .bind(scope.channel_id)
            .bind(&scope.slack_channel_id)
            .fetch_one(&mut *tx)
            .await
            .map_err(unavailable)?;
            let attempt = MembershipAttempt {
                scope: state.scope()?,
                revision: state.revision,
                run_id,
                fence,
                observed_at: now,
                fresh_until,
                channel_private,
            };
            tx.commit().await.map_err(unavailable)?;
            Ok(attempt)
        })
        .await
    }

    async fn commit(
        &self,
        attempt: &MembershipAttempt,
        snapshot: &CompleteMembershipSnapshot,
    ) -> Result<MembershipSyncSummary, MembershipSyncError> {
        let digest = attempt.scope.fingerprint()?;
        if snapshot.scope_fingerprint() != &digest {
            return Err(MembershipSyncError::ScopeRejected);
        }
        if !snapshot.matches_attempt(attempt) {
            // A complete proof from an earlier acquisition cannot refresh a
            // newer claim, even when its configured viewer scope is identical.
            return Err(MembershipSyncError::StaleAttempt);
        }
        bounded(async {
            let scope = &attempt.scope;
            let mut tx = transaction(&self.pool, true).await?;
            let state = load_state(&mut tx, scope).await?
                .ok_or(MembershipSyncError::StaleAttempt)?;
            state.matches_attempt(attempt)?;
            validate_bindings(&mut tx, scope).await?;
            ensure_owned_rows(&mut tx, scope).await?;
            // Re-load the sealed FULL account ledger at publication under the
            // common admission lock used by directory/identity/target triggers.
            // A prior pre-HTTP check is never sufficient. The final completion
            // predicate below rechecks the capped directory deadline after writes.
            let publication_fresh_until = if let Some(stamp) = snapshot.directory_evidence() {
                verify_directory_stamp(&mut tx, scope, stamp).await?;
                attempt.fresh_until.min(stamp.fresh_until())
            } else { attempt.fresh_until };
            let now = server_now(&mut tx).await?;
            if attempt.observed_at > now || attempt.fresh_until <= now
                || state.lease_expires_at.is_none_or(|lease| lease <= now)
            {
                return Err(MembershipSyncError::StaleAttempt);
            }
            let users: Vec<String> = scope.viewers.iter()
                .map(|viewer| viewer.slack_user_id.clone()).collect();
            let states: Vec<String> = users.iter().map(|user| {
                if snapshot.active_users().contains(user) { "active" } else { "inactive" }.to_owned()
            }).collect();
            let applied = sqlx::query(
                "INSERT INTO public.memberships AS existing
                    (workspace_id,channel_id,slack_user_id,state,checked_at,fresh_until,generation,source)
                 SELECT $1,$2,u.slack_user_id,u.state,$5,$6,1,$7
                 FROM unnest($3::text[], $4::text[]) AS u(slack_user_id,state)
                 ORDER BY u.slack_user_id
                 ON CONFLICT (workspace_id,channel_id,slack_user_id) DO UPDATE SET
                    state = EXCLUDED.state, checked_at = EXCLUDED.checked_at,
                    fresh_until = EXCLUDED.fresh_until, generation = existing.generation + 1
                 WHERE existing.source = $7 AND existing.generation < 9223372036854775807",
            )
            .bind(scope.workspace_id)
            .bind(scope.channel_id)
            .bind(&users)
            .bind(&states)
            .bind(attempt.observed_at)
            .bind(publication_fresh_until)
            .bind(MEMBERSHIP_SOURCE)
            .execute(&mut *tx)
            .await
            .map_err(unavailable)?;
            if applied.rows_affected() != users.len() as u64 {
                return Err(MembershipSyncError::ScopeRejected);
            }
            let summary = MembershipSyncSummary {
                active: snapshot.active_users().len() as u32,
                inactive: (users.len() - snapshot.active_users().len()) as u32,
                pages: snapshot.pages(),
            };
            // Recheck time at publication, after all potentially blocking writes.
            // Failure rolls back every row. Clearing run_id consumes the proof.
            let completed = sqlx::query(
                "UPDATE public.membership_sync_state SET
                    last_completed_run_id = run_id, last_completed_revision = revision,
                    last_completed_scope_digest = scope_digest, last_completed_fence = fence,
                    last_completed_at = clock_timestamp(), last_completed_observed_at = observed_at,
                     last_completed_fresh_until = $10, last_completed_pages = $7,
                    last_completed_active = $8, last_completed_inactive = $9,
                    run_id = NULL, observed_at = NULL, fresh_until = NULL, lease_expires_at = NULL,
                    next_attempt_at = clock_timestamp() + interval_seconds * interval '1 second',
                    failure_count = 0, last_failure_code = NULL, last_failure_at = NULL
                 WHERE workspace_id = $1 AND channel_id = $2 AND revision = $3
                    AND run_id = $4 AND fence = $5 AND scope_digest = $6 AND enabled AND NOT blocked
                    AND observed_at <= clock_timestamp() AND fresh_until > clock_timestamp()
                     AND lease_expires_at > clock_timestamp() AND $10>clock_timestamp()",
            )
            .bind(scope.workspace_id)
            .bind(scope.channel_id)
            .bind(attempt.revision)
            .bind(attempt.run_id)
            .bind(attempt.fence)
            .bind(digest.as_slice())
            .bind(summary.pages as i32)
            .bind(summary.active as i32)
            .bind(summary.inactive as i32)
            .bind(publication_fresh_until)
            .execute(&mut *tx)
            .await
            .map_err(unavailable)?;
            if completed.rows_affected() != 1 {
                return Err(MembershipSyncError::StaleAttempt);
            }
            tx.commit().await.map_err(unavailable)?;
            Ok(summary)
        })
        .await
    }

    async fn record_failure(
        &self,
        attempt: &MembershipAttempt,
        failure: MembershipSyncError,
    ) -> Result<(), MembershipSyncError> {
        attempt.scope.validate()?;
        bounded(async {
            let mut tx = transaction(&self.pool, true).await?;
            let state = load_state(&mut tx, &attempt.scope)
                .await?
                .ok_or(MembershipSyncError::StaleAttempt)?;
            state.matches_attempt(attempt)?;
            // An expired but still-current run may record its timeout. A replaced
            // or consumed run can neither block nor reschedule the new state.
            let now = server_now(&mut tx).await?;
            fail_state(
                &mut tx,
                &attempt.scope,
                &state,
                now,
                Failure::from_error(failure),
            )
            .await?;
            tx.commit().await.map_err(unavailable)
        })
        .await
    }
}

#[async_trait]
impl DirectoryMembershipSyncStore for PgMembershipSync {
    async fn load_directory_scope(
        &self,
        target: &DirectoryScope,
    ) -> Result<Option<MembershipScope>, MembershipSyncError> {
        PgMembershipSync::load_directory_scope(self, target).await
    }
    async fn load_workspace_directory_evidence(
        &self,
        scope: &WorkspaceDirectoryScope,
    ) -> Result<VerifiedWorkspaceDirectoryEvidence, MembershipSyncError> {
        PgMembershipSync::load_workspace_directory_evidence(self, scope).await
    }
    async fn validate_directory_attempt(
        &self,
        attempt: &MembershipAttempt,
        stamp: &DirectoryEvidenceStamp,
    ) -> Result<(), MembershipSyncError> {
        PgMembershipSync::validate_directory_attempt(self, attempt, stamp).await
    }
    async fn record_directory_failure(
        &self,
        attempt: &MembershipAttempt,
        failure: MembershipSyncError,
    ) -> Result<(), MembershipSyncError> {
        PgMembershipSync::record_directory_failure(self, attempt, failure).await
    }
}

async fn bounded<T>(
    operation: impl Future<Output = Result<T, MembershipSyncError>>,
) -> Result<T, MembershipSyncError> {
    // Includes pool acquisition, lock waits, queries and COMMIT. SQLx transaction
    // drop queues rollback on cancellation; no connection holds a session lock.
    tokio::time::timeout(DATABASE_DEADLINE, operation)
        .await
        .map_err(|_| MembershipSyncError::Unavailable)?
}

fn unavailable(_: sqlx::Error) -> MembershipSyncError {
    MembershipSyncError::Unavailable
}

async fn transaction(
    pool: &PgPool,
    lock: bool,
) -> Result<Transaction<'_, Postgres>, MembershipSyncError> {
    let mut tx = pool.begin().await.map_err(unavailable)?;
    sqlx::query("SET TRANSACTION ISOLATION LEVEL READ COMMITTED")
        .execute(&mut *tx)
        .await
        .map_err(unavailable)?;
    sqlx::query("SET LOCAL lock_timeout = '2s'")
        .execute(&mut *tx)
        .await
        .map_err(unavailable)?;
    sqlx::query("SET LOCAL statement_timeout = '5s'")
        .execute(&mut *tx)
        .await
        .map_err(unavailable)?;
    sqlx::query("SET LOCAL idle_in_transaction_session_timeout = '5s'")
        .execute(&mut *tx)
        .await
        .map_err(unavailable)?;
    if lock {
        sqlx::query(ADMISSION_LOCK)
            .execute(&mut *tx)
            .await
            .map_err(unavailable)?;
    }
    Ok(tx)
}

async fn administrator(tx: &mut Transaction<'_, Postgres>) -> Result<(), MembershipSyncError> {
    let allowed: bool = sqlx::query_scalar(
        "SELECT pg_catalog.has_table_privilege(current_user, 'public.membership_sync_state', 'SELECT')
            AND pg_catalog.has_table_privilege(current_user, 'public.membership_sync_state', 'INSERT')
            AND pg_catalog.has_table_privilege(current_user, 'public.membership_sync_state', 'UPDATE')",
    ).fetch_one(&mut **tx).await.map_err(unavailable)?;
    if allowed {
        Ok(())
    } else {
        Err(MembershipSyncError::Configuration)
    }
}

async fn load_state(
    tx: &mut Transaction<'_, Postgres>,
    scope: &MembershipScope,
) -> Result<Option<SyncState>, MembershipSyncError> {
    load_state_with_lock(tx, scope, true).await
}

async fn load_state_with_lock(
    tx: &mut Transaction<'_, Postgres>,
    scope: &MembershipScope,
    lock: bool,
) -> Result<Option<SyncState>, MembershipSyncError> {
    let query = "SELECT source_team_id, source_channel_id, scope_json, scope_digest, revision,
            enabled, freshness_seconds, interval_seconds, fence, run_id, observed_at,
            fresh_until, lease_expires_at, next_attempt_at, blocked, failure_count
         FROM public.membership_sync_state WHERE workspace_id = $1 AND channel_id = $2";
    let query = if lock {
        format!("{query} FOR UPDATE")
    } else {
        query.to_owned()
    };
    sqlx::query_as::<_, SyncState>(&query)
        .bind(scope.workspace_id)
        .bind(scope.channel_id)
        .fetch_optional(&mut **tx)
        .await
        .map_err(unavailable)
}

async fn server_now(
    tx: &mut Transaction<'_, Postgres>,
) -> Result<DateTime<Utc>, MembershipSyncError> {
    sqlx::query_scalar("SELECT clock_timestamp()")
        .fetch_one(&mut **tx)
        .await
        .map_err(unavailable)
}

fn after(now: DateTime<Utc>, seconds: u32) -> Result<DateTime<Utc>, MembershipSyncError> {
    now.checked_add_signed(TimeDelta::seconds(i64::from(seconds)))
        .ok_or(MembershipSyncError::Unavailable)
}

async fn load_directory_evidence_tx(
    tx: &mut Transaction<'_, Postgres>,
    scope: &WorkspaceDirectoryScope,
) -> Result<VerifiedWorkspaceDirectoryEvidence, MembershipSyncError> {
    let state = sqlx::query(
        "SELECT d.revision,d.observed_at,d.fresh_until,d.account_evidence_digest
        FROM public.workspace_directory_state d JOIN public.workspaces w ON w.id=d.workspace_id
        WHERE d.workspace_id=$1 AND d.source_team_id=$2 AND w.slack_team_id=$2
            AND w.state='enabled' AND d.enabled AND d.active AND d.account_evidence_complete
            AND d.observed_at<=clock_timestamp() AND d.fresh_until>clock_timestamp()",
    )
    .bind(scope.workspace_id)
    .bind(&scope.team_id)
    .fetch_optional(&mut **tx)
    .await
    .map_err(unavailable)?
    .ok_or(MembershipSyncError::StaleAttempt)?;
    let revision: Uuid = state.try_get("revision").map_err(unavailable)?;
    let observed_at = state.try_get("observed_at").map_err(unavailable)?;
    let fresh_until = state.try_get("fresh_until").map_err(unavailable)?;
    let digest: Vec<u8> = state
        .try_get("account_evidence_digest")
        .map_err(unavailable)?;
    let digest: [u8; 32] = digest
        .try_into()
        .map_err(|_| MembershipSyncError::StaleAttempt)?;
    // A full bounded projection, not just eligible viewers. Removing a negative
    // or eligible row, changing flags without a new sealed observation, or a
    // policy/identity mutation must never silently produce a partial proof.
    let records = sqlx::query("SELECT d.slack_user_id,d.source_team_id,d.identity_link_id,d.principal_id,
            d.eligible,d.account_kind,d.directory_revision,d.observed_at,d.fresh_until,
            (NOT d.eligible OR (d.account_kind='personal' AND l.id IS NOT NULL
                AND p.status='enabled' AND NOT u.deleted AND u.bot_id IS NULL
                AND a.enabled AND l.verified_at<=clock_timestamp()
                AND NOT EXISTS (SELECT 1 FROM public.slack_identity_links other
                    WHERE other.principal_id=l.principal_id AND other.workspace_id=l.workspace_id AND other.id<>l.id))) AS admitted
        FROM public.workspace_directory_accounts d
        LEFT JOIN public.slack_identity_links l ON l.id=d.identity_link_id AND l.principal_id=d.principal_id
            AND l.workspace_id=d.workspace_id AND l.slack_user_id=d.slack_user_id
        LEFT JOIN public.principals p ON p.id=l.principal_id
        LEFT JOIN public.slack_users u ON u.workspace_id=l.workspace_id AND u.slack_user_id=l.slack_user_id
        LEFT JOIN public.browser_login_policies a ON a.slack_identity_link_id=l.id
        WHERE d.workspace_id=$1 ORDER BY d.slack_user_id LIMIT 10001")
        .bind(scope.workspace_id).fetch_all(&mut **tx).await.map_err(unavailable)?;
    let mut rows = Vec::with_capacity(records.len());
    for record in records {
        if record
            .try_get::<Option<bool>, _>("admitted")
            .map_err(unavailable)?
            != Some(true)
        {
            return Err(MembershipSyncError::StaleAttempt);
        }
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
            )
            .map_err(|_| MembershipSyncError::StaleAttempt)?,
            revision: record
                .try_get::<Option<Uuid>, _>("directory_revision")
                .map_err(unavailable)?
                .ok_or(MembershipSyncError::StaleAttempt)?,
            observed_at: record.try_get("observed_at").map_err(unavailable)?,
            fresh_until: record.try_get("fresh_until").map_err(unavailable)?,
        });
    }
    let now = server_now(tx).await?;
    VerifiedWorkspaceDirectoryEvidence::from_verified_database_snapshot(
        scope.workspace_id,
        scope.team_id.clone(),
        revision,
        observed_at,
        fresh_until,
        rows,
        digest,
        now,
    )
}

async fn verify_directory_stamp(
    tx: &mut Transaction<'_, Postgres>,
    scope: &MembershipScope,
    stamp: &DirectoryEvidenceStamp,
) -> Result<(), MembershipSyncError> {
    if stamp.workspace_id() != scope.workspace_id || stamp.team_id() != scope.slack_team_id {
        return Err(MembershipSyncError::StaleAttempt);
    }
    let evidence = load_directory_evidence_tx(
        tx,
        &WorkspaceDirectoryScope {
            workspace_id: scope.workspace_id,
            team_id: scope.slack_team_id.clone(),
        },
    )
    .await?;
    if evidence.stamp() != stamp {
        return Err(MembershipSyncError::StaleAttempt);
    }
    evidence.validate_scope(scope, server_now(tx).await?)
}

async fn validate_bindings(
    tx: &mut Transaction<'_, Postgres>,
    scope: &MembershipScope,
) -> Result<(), MembershipSyncError> {
    let target: bool = sqlx::query(
        "SELECT w.id FROM public.workspaces w
         JOIN public.channels c ON c.workspace_id = w.id AND c.id = $2
         JOIN public.collection_targets ct ON ct.workspace_id = w.id AND ct.channel_id = c.id
         WHERE w.id = $1 AND w.slack_team_id = $3 AND w.state = 'enabled'
            AND c.slack_channel_id = $4 AND public.channel_kind_admitted(c.workspace_id, c.kind) AND NOT c.archived AND c.collected
            AND ct.enabled AND ct.approved_scope = 'messages'",
    )
    .bind(scope.workspace_id)
    .bind(scope.channel_id)
    .bind(&scope.slack_team_id)
    .bind(&scope.slack_channel_id)
    .fetch_optional(&mut **tx)
    .await
    .map_err(unavailable)?
    .is_some();
    if !target {
        return Err(MembershipSyncError::ScopeRejected);
    }
    // Workspace directory freshness is independent of the initial channel.
    // Every directory-managed membership still requires an explicit exact target
    // binding. Extra Slack discoveries or bot memberships never add one here.
    let directory = sqlx::query(
        "SELECT source_team_id
         FROM public.workspace_directory_state WHERE workspace_id=$1",
    )
    .bind(scope.workspace_id)
    .fetch_optional(&mut **tx)
    .await
    .map_err(unavailable)?;
    if let Some(directory) = &directory
        && (directory
            .try_get::<String, _>("source_team_id")
            .map_err(unavailable)?
            != scope.slack_team_id)
    {
        return Err(MembershipSyncError::ScopeRejected);
    }
    if directory.is_some() {
        let managed: bool = sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM public.workspace_directory_targets
            WHERE workspace_id=$1 AND channel_id=$2 AND source_team_id=$3 AND source_channel_id=$4 AND enabled)")
            .bind(scope.workspace_id).bind(scope.channel_id).bind(&scope.slack_team_id).bind(&scope.slack_channel_id)
            .fetch_one(&mut **tx).await.map_err(unavailable)?;
        if !managed {
            return Err(MembershipSyncError::ScopeRejected);
        }
    }
    let ids: Vec<Uuid> = scope
        .viewers
        .iter()
        .map(|viewer| viewer.identity_link_id)
        .collect();
    let rows = sqlx::query(
        "SELECT l.id, l.principal_id, l.slack_user_id,
              (p.status='enabled' AND NOT u.deleted AND u.bot_id IS NULL) AS account_enabled,
              ((NOT EXISTS (SELECT 1 FROM public.workspace_directory_state ds
                     WHERE ds.workspace_id=l.workspace_id)
                 OR EXISTS (SELECT 1 FROM public.workspace_directory_accounts d
                     WHERE d.workspace_id=l.workspace_id AND d.slack_user_id=l.slack_user_id))
              AND NOT EXISTS (SELECT 1 FROM public.workspace_directory_accounts d
                  WHERE ((d.workspace_id=l.workspace_id AND d.slack_user_id=l.slack_user_id)
                      OR d.identity_link_id=l.id) AND NOT COALESCE((
                      d.workspace_id=l.workspace_id AND d.slack_user_id=l.slack_user_id
                      AND d.identity_link_id=l.id AND d.principal_id=l.principal_id
                      AND d.source_team_id=$3),false))) AS directory_binding_valid,
              NOT EXISTS (SELECT 1 FROM public.workspace_directory_accounts d
                  WHERE ((d.workspace_id=l.workspace_id AND d.slack_user_id=l.slack_user_id)
                      OR d.identity_link_id=l.id) AND NOT COALESCE((d.eligible
                      AND d.observed_at<=clock_timestamp()
                     AND d.fresh_until>clock_timestamp() AND EXISTS
                         (SELECT 1 FROM public.workspace_directory_state ds
                           WHERE ds.workspace_id=d.workspace_id AND ds.source_team_id=$3
                              AND ds.enabled AND ds.active AND ds.fresh_until>clock_timestamp())
                     AND EXISTS (SELECT 1 FROM public.browser_login_policies a
                           WHERE a.slack_identity_link_id=l.id AND a.enabled)),false)) AS directory_admitted
          FROM public.slack_identity_links l
          JOIN public.principals p ON p.id = l.principal_id
          JOIN public.slack_users u ON u.workspace_id = l.workspace_id
             AND u.slack_user_id = l.slack_user_id
          WHERE l.workspace_id = $1 AND l.id = ANY($2) AND l.verified_at <= clock_timestamp()
              AND NOT EXISTS (SELECT 1 FROM public.slack_identity_links other
                WHERE other.principal_id = l.principal_id AND other.workspace_id = l.workspace_id
                    AND other.id <> l.id)
         ORDER BY l.id",
    )
    .bind(scope.workspace_id)
    .bind(ids)
    .bind(&scope.slack_team_id)
    .fetch_all(&mut **tx)
    .await
    .map_err(unavailable)?;
    if rows.len() != scope.viewers.len() {
        return Err(MembershipSyncError::ScopeRejected);
    }
    let expected: BTreeMap<Uuid, _> = scope
        .viewers
        .iter()
        .map(|viewer| (viewer.identity_link_id, viewer))
        .collect();
    let mut admitted = true;
    for row in rows {
        let id: Uuid = row.try_get("id").map_err(unavailable)?;
        let principal: Uuid = row.try_get("principal_id").map_err(unavailable)?;
        let user: String = row.try_get("slack_user_id").map_err(unavailable)?;
        if expected
            .get(&id)
            .is_none_or(|viewer| viewer.principal_id != principal || viewer.slack_user_id != user)
            || !row
                .try_get::<bool, _>("directory_binding_valid")
                .map_err(unavailable)?
        {
            return Err(MembershipSyncError::ScopeRejected);
        }
        admitted &= row
            .try_get::<bool, _>("account_enabled")
            .map_err(unavailable)?
            && row
                .try_get::<bool, _>("directory_admitted")
                .map_err(unavailable)?;
    }
    if !admitted {
        // A fresh directory observation can restore freshness or remove just the
        // disabled viewer. Do not turn that wait into a permanent channel block.
        // Structural tuple/ambiguity failures above still take precedence.
        return Err(if directory.is_some() {
            MembershipSyncError::StaleAttempt
        } else {
            MembershipSyncError::ScopeRejected
        });
    }
    Ok(())
}

async fn ensure_owned_rows(
    tx: &mut Transaction<'_, Postgres>,
    scope: &MembershipScope,
) -> Result<(), MembershipSyncError> {
    let users: Vec<String> = scope
        .viewers
        .iter()
        .map(|viewer| viewer.slack_user_id.clone())
        .collect();
    let rows = sqlx::query(
        "SELECT source FROM public.memberships
         WHERE workspace_id = $1 AND channel_id = $2 AND slack_user_id = ANY($3)
         ORDER BY slack_user_id FOR UPDATE",
    )
    .bind(scope.workspace_id)
    .bind(scope.channel_id)
    .bind(users)
    .fetch_all(&mut **tx)
    .await
    .map_err(unavailable)?;
    for row in rows {
        let source: String = row.try_get("source").map_err(unavailable)?;
        if source != MEMBERSHIP_SOURCE {
            return Err(MembershipSyncError::ScopeRejected);
        }
    }
    Ok(())
}

async fn retire(
    tx: &mut Transaction<'_, Postgres>,
    scope: &MembershipScope,
    users: Option<&Vec<String>>,
) -> Result<(), MembershipSyncError> {
    // Generation overflow aborts the whole administrator transaction rather than
    // leaving a removed viewer active. Other sources are never touched.
    sqlx::query(
        "UPDATE public.memberships SET state = 'inactive', checked_at = clock_timestamp(),
            fresh_until = LEAST(fresh_until, clock_timestamp()), generation = generation + 1
         WHERE workspace_id = $1 AND channel_id = $2 AND source = $3
            AND ($4::text[] IS NULL OR slack_user_id = ANY($4))",
    )
    .bind(scope.workspace_id)
    .bind(scope.channel_id)
    .bind(MEMBERSHIP_SOURCE)
    .bind(users)
    .execute(&mut **tx)
    .await
    .map_err(unavailable)?;
    Ok(())
}

struct Failure {
    code: &'static str,
    blocked: bool,
    retry_after: u32,
    retry_at: Option<DateTime<Utc>>,
}

impl Failure {
    fn expired() -> Self {
        Self {
            code: "lease_expired",
            blocked: false,
            retry_after: 0,
            retry_at: None,
        }
    }

    fn from_error(error: MembershipSyncError) -> Self {
        let mut failure = Self {
            code: "unavailable",
            blocked: false,
            retry_after: 0,
            retry_at: None,
        };
        match error {
            MembershipSyncError::Configuration => {
                failure.code = "configuration";
                failure.blocked = true;
            }
            MembershipSyncError::ScopeRejected => {
                failure.code = "scope_rejected";
                failure.blocked = true;
            }
            MembershipSyncError::Unavailable => {}
            MembershipSyncError::Incomplete => failure.code = "incomplete",
            MembershipSyncError::RateLimited {
                retry_after_seconds,
            } => {
                failure.code = "rate_limited";
                failure.retry_after = retry_after_seconds;
            }
            MembershipSyncError::StaleAttempt => failure.code = "stale_attempt",
            MembershipSyncError::Deferred { retry_at } => {
                failure.code = "deferred";
                failure.retry_at = Some(retry_at);
            }
            MembershipSyncError::Blocked => {
                failure.code = "blocked";
                failure.blocked = true;
            }
        }
        failure
    }
}

/// Retry delay after the `count`-th consecutive failure (count >= 1). It never
/// exceeds MAX_BACKOFF_SECONDS, so a 48 hour interval still retries every 30
/// minutes after a failure, and a failure never extends `memberships.fresh_until`.
fn failure_backoff_seconds(interval: u32, count: i32) -> u32 {
    interval
        .saturating_mul(1u32 << (count - 1).clamp(0, 11))
        .min(MAX_BACKOFF_SECONDS)
}

async fn fail_state(
    tx: &mut Transaction<'_, Postgres>,
    scope: &MembershipScope,
    state: &SyncState,
    now: DateTime<Utc>,
    failure: Failure,
) -> Result<DateTime<Utc>, MembershipSyncError> {
    let count = state.failure_count.saturating_add(1);
    let interval =
        u32::try_from(state.interval_seconds).map_err(|_| MembershipSyncError::Configuration)?;
    let backoff = failure_backoff_seconds(interval, count);
    // Retry-After is unsigned and intentionally NOT capped at the backoff limit.
    let mut retry_at = after(now, backoff.max(failure.retry_after))?;
    if let Some(provider_retry_at) = failure.retry_at {
        retry_at = retry_at.max(provider_retry_at);
    }
    sqlx::query(
        "UPDATE public.membership_sync_state SET run_id = NULL, observed_at = NULL,
            fresh_until = NULL, lease_expires_at = NULL, next_attempt_at = $3,
            failure_count = $4, blocked = $5, last_failure_code = $6, last_failure_at = $7
         WHERE workspace_id = $1 AND channel_id = $2",
    )
    .bind(scope.workspace_id)
    .bind(scope.channel_id)
    .bind(retry_at)
    .bind(count)
    .bind(state.blocked || failure.blocked)
    .bind(failure.code)
    .bind(now)
    .execute(&mut **tx)
    .await
    .map_err(unavailable)?;
    Ok(retry_at)
}

// Like browser admission, this checks effective PUBLIC/inherited ACLs as well as
// every role reachable through SET ROLE, including NOINHERIT memberships. MAINTAIN
// is rejected on PG17+; the version-gated branch keeps PG16 privilege parsing valid.
const WRITER_ROLE_ALLOWED: &str = r#"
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
), inserts(relation,name) AS (
    VALUES ('memberships','workspace_id'),('memberships','channel_id'),('memberships','slack_user_id'),('memberships','state'),
           ('memberships','checked_at'),('memberships','fresh_until'),('memberships','generation'),('memberships','source'),
           ('slack_method_budget','workspace_id'),('slack_method_budget','source_team_id'),
           ('slack_method_budget','method'),('slack_method_budget','next_allowed_at')
), updates(relation, name) AS (
    VALUES ('memberships','state'),('memberships','checked_at'),
           ('memberships','fresh_until'),('memberships','generation'),
           ('membership_sync_state','fence'),('membership_sync_state','run_id'),
           ('membership_sync_state','observed_at'),('membership_sync_state','fresh_until'),
           ('membership_sync_state','lease_expires_at'),('membership_sync_state','next_attempt_at'),
           ('membership_sync_state','blocked'),('membership_sync_state','failure_count'),
           ('membership_sync_state','last_failure_code'),('membership_sync_state','last_failure_at'),
           ('membership_sync_state','last_completed_run_id'),('membership_sync_state','last_completed_revision'),
           ('membership_sync_state','last_completed_scope_digest'),('membership_sync_state','last_completed_fence'),
           ('membership_sync_state','last_completed_at'),('membership_sync_state','last_completed_observed_at'),
           ('membership_sync_state','last_completed_fresh_until'),('membership_sync_state','last_completed_pages'),
            ('membership_sync_state','last_completed_active'),('membership_sync_state','last_completed_inactive'),
            ('slack_method_budget','next_allowed_at'),('slack_method_budget','blocked')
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
            AND NOT EXISTS (SELECT 1 FROM inserts i WHERE i.relation=c.relname AND i.name=c.attname))
            OR (pg_catalog.has_column_privilege(r.oid, c.oid, c.attnum, 'UPDATE')
                AND NOT EXISTS (SELECT 1 FROM updates u WHERE u.relation = c.relname AND u.name = c.attname))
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
    AND NOT EXISTS (SELECT 1 FROM (VALUES ('principals'),('workspaces'),('channels'),
        ('collection_targets'),('slack_users'),('slack_identity_links'),('memberships'),
        ('membership_sync_state'),('workspace_directory_state'),('workspace_directory_accounts'),('workspace_directory_targets'),
        ('browser_login_policies')) required(name)
        WHERE NOT pg_catalog.has_table_privilege(current_user, 'public.' || required.name, 'SELECT'))
    AND NOT EXISTS (SELECT 1 FROM inserts required
        WHERE required.relation<>'slack_method_budget' AND NOT pg_catalog.has_column_privilege(current_user, 'public.'||required.relation, required.name, 'INSERT'))
    AND NOT EXISTS (SELECT 1 FROM updates required
        WHERE required.relation<>'slack_method_budget' AND NOT pg_catalog.has_column_privilege(current_user, 'public.' || required.relation, required.name, 'UPDATE'))
"#;

const BUDGET_ROLE_REQUIRED: &str = r#"
SELECT NOT EXISTS (SELECT 1 FROM unnest(ARRAY['workspace_id','source_team_id','method','next_allowed_at','blocked']) c(name)
    WHERE NOT pg_catalog.has_column_privilege(current_user,'public.slack_method_budget',c.name,'SELECT'))
AND NOT EXISTS (SELECT 1 FROM unnest(ARRAY['workspace_id','source_team_id','method','next_allowed_at']) c(name)
    WHERE NOT pg_catalog.has_column_privilege(current_user,'public.slack_method_budget',c.name,'INSERT'))
AND NOT EXISTS (SELECT 1 FROM unnest(ARRAY['next_allowed_at','blocked']) c(name)
    WHERE NOT pg_catalog.has_column_privilege(current_user,'public.slack_method_budget',c.name,'UPDATE'))
"#;

#[cfg(test)]
mod tests {
    use super::*;
    use archive_core::membership::{
        MEMBERSHIP_FRESHNESS_SECONDS, MEMBERSHIP_INTERVAL_SECONDS, MembershipViewer,
    };

    fn scope() -> MembershipScope {
        MembershipScope {
            workspace_id: Uuid::from_u128(1),
            channel_id: Uuid::from_u128(2),
            slack_team_id: "TTEST".into(),
            slack_channel_id: "CTEST".into(),
            viewers: vec![MembershipViewer {
                principal_id: Uuid::from_u128(3),
                identity_link_id: Uuid::from_u128(4),
                slack_user_id: "UTEST".into(),
            }],
        }
    }

    fn valid(freshness: u32, interval: u32) -> bool {
        validate_configuration(&scope(), freshness, interval).is_ok()
    }

    #[test]
    fn configuration_accepts_the_new_defaults_and_seven_day_limit() {
        assert!(valid(
            MEMBERSHIP_FRESHNESS_SECONDS,
            MEMBERSHIP_INTERVAL_SECONDS
        ));
        assert!(valid(604_800, 604_799)); // upper boundary
        assert!(valid(604_800, 1));
        assert!(valid(60, 1)); // lower boundary
        assert!(valid(600, 120)); // existing rows and trial specs stay valid
        assert!(valid(3600, 3599));
    }

    #[test]
    fn configuration_rejects_out_of_range_and_non_decreasing_values() {
        assert!(!valid(604_801, 1)); // above the limit
        assert!(!valid(604_801, 604_800));
        assert!(!valid(59, 1)); // below the minimum
        assert!(!valid(600, 0));
        assert!(!valid(600, 600)); // interval == freshness
        assert!(!valid(600, 601));
        assert!(!valid(604_800, 604_800));
        assert!(!valid(1_000_000, 172_800));
    }

    #[test]
    fn default_interval_leaves_a_day_of_margin() {
        const { assert!(MEMBERSHIP_INTERVAL_SECONDS < MEMBERSHIP_FRESHNESS_SECONDS) };
        assert_eq!(MEMBERSHIP_INTERVAL_SECONDS, 48 * 3600);
        assert_eq!(MEMBERSHIP_FRESHNESS_SECONDS, 72 * 3600);
        assert_eq!(
            MEMBERSHIP_FRESHNESS_SECONDS - MEMBERSHIP_INTERVAL_SECONDS,
            24 * 3600
        );
    }

    #[test]
    fn failure_retry_stays_within_thirty_minutes_even_for_a_two_day_interval() {
        // A failure never waits for the next 48 hour slot; the unchanged
        // fresh_until simply runs out (fail-closed) if retries keep failing.
        for count in [1, 2, 3, 12, 48, i32::MAX] {
            assert_eq!(
                failure_backoff_seconds(MEMBERSHIP_INTERVAL_SECONDS, count),
                1800
            );
        }
        // Short intervals keep the doubling schedule up to the same cap.
        assert_eq!(failure_backoff_seconds(120, 1), 120);
        assert_eq!(failure_backoff_seconds(120, 2), 240);
        assert_eq!(failure_backoff_seconds(120, 5), 1800);
    }
}
