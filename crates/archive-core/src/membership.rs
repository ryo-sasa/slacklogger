//! Explicit multi-viewer membership synchronization contracts.
//! No secrets, external transport, or automatic identity provisioning.

use std::{collections::BTreeSet, time::Duration};

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::directory::{
    DirectoryAccountKind, DirectoryScope, MAX_DIRECTORY_MEMBERS, WorkspaceDirectoryScope,
};

pub const MAX_MEMBERSHIP_VIEWERS: usize = 1024;
pub const MEMBERSHIP_SOURCE: &str = "slack-membership-sync-v1";

/// Per-channel membership refresh: every 48 hours, valid for 72 hours. The 24
/// hour margin covers acquisition (<= 5 minutes), queueing (~20 minutes) and
/// 30-minute failure retries. `interval < freshness` is mandatory.
pub const MEMBERSHIP_INTERVAL_SECONDS: u32 = 172_800;
pub const MEMBERSHIP_FRESHNESS_SECONDS: u32 = 259_200;
/// Upper bound (7 days) accepted for any freshness/interval setting.
pub const MAX_FRESHNESS_SECONDS: u32 = 604_800;
/// Workspace directory refresh: every 6 hours, valid for 96 hours.
pub const DIRECTORY_INTERVAL_SECONDS: u32 = 21_600;
pub const DIRECTORY_FRESHNESS_SECONDS: u32 = 345_600;
/// Upper bound (24 hours) accepted for the workspace directory refresh interval.
pub const MAX_DIRECTORY_INTERVAL_SECONDS: u32 = 86_400;
/// Tolerated directory refresh delay (12 hours) when sizing directory freshness.
pub const DIRECTORY_DELAY_ALLOWANCE_SECONDS: u32 = 43_200;

/// Membership freshness is capped by the directory evidence expiry. Directory
/// freshness must therefore cover membership freshness plus one directory
/// interval plus the delay allowance, or membership would lapse between
/// acquisitions.
pub fn directory_freshness_covers_membership(
    directory_freshness_seconds: u32,
    directory_interval_seconds: u32,
    membership_freshness_seconds: u32,
) -> bool {
    u64::from(directory_freshness_seconds)
        >= u64::from(membership_freshness_seconds)
            + u64::from(directory_interval_seconds)
            + u64::from(DIRECTORY_DELAY_ALLOWANCE_SECONDS)
}

/// Exact projection of a directory ledger row. These are database/source
/// metadata, not an HTTP/configuration completeness or active-account flag.
#[derive(Clone, Serialize)]
pub struct DirectoryAccountEvidenceRow {
    pub slack_user_id: String,
    pub source_team_id: String,
    pub identity_link_id: Option<Uuid>,
    pub principal_id: Option<Uuid>,
    pub eligible: bool,
    pub kind: DirectoryAccountKind,
    pub revision: Uuid,
    pub observed_at: DateTime<Utc>,
    pub fresh_until: DateTime<Utc>,
}

/// A small sealed provenance stamp retained in a per-channel complete proof.
/// No Deserialize/Serialize/Debug: callers cannot claim completeness via input.
#[derive(Clone, Eq, PartialEq)]
pub struct DirectoryEvidenceStamp {
    workspace_id: Uuid,
    team_id: String,
    revision: Uuid,
    digest: [u8; 32],
    observed_at: DateTime<Utc>,
    fresh_until: DateTime<Utc>,
}

impl DirectoryEvidenceStamp {
    pub fn workspace_id(&self) -> Uuid {
        self.workspace_id
    }
    pub fn team_id(&self) -> &str {
        &self.team_id
    }
    pub fn revision(&self) -> Uuid {
        self.revision
    }
    pub fn digest(&self) -> &[u8; 32] {
        &self.digest
    }
    pub fn observed_at(&self) -> DateTime<Utc> {
        self.observed_at
    }
    pub fn fresh_until(&self) -> DateTime<Utc> {
        self.fresh_until
    }
}

/// Created ONLY after a locked DB transaction verifies a complete trusted
/// users.list observation, its full digest and current enabled identity/policy
/// bindings. Shared across channels; never a per-channel users.info cache.
#[derive(Clone)]
pub struct VerifiedWorkspaceDirectoryEvidence {
    stamp: DirectoryEvidenceStamp,
    viewers: Vec<MembershipViewer>,
}

impl VerifiedWorkspaceDirectoryEvidence {
    pub fn digest_accounts(
        workspace_id: Uuid,
        team_id: &str,
        revision: Uuid,
        observed_at: DateTime<Utc>,
        fresh_until: DateTime<Utc>,
        rows: &[DirectoryAccountEvidenceRow],
    ) -> Result<[u8; 32], MembershipSyncError> {
        if rows.len() > MAX_DIRECTORY_MEMBERS {
            return Err(MembershipSyncError::Incomplete);
        }
        let mut rows = rows.to_vec();
        rows.sort_by(|a, b| a.slack_user_id.cmp(&b.slack_user_id));
        let bytes = serde_json::to_vec(&(
            "slacklogger.directory.accounts.v1",
            workspace_id,
            team_id,
            revision,
            observed_at,
            fresh_until,
            rows,
        ))
        .map_err(|_| MembershipSyncError::Incomplete)?;
        Ok(Sha256::digest(bytes).into())
    }

    /// The trusted DB adapter must additionally verify enabled workspace,
    /// policies/principals/current Slack identity flags in the same transaction.
    // Each argument is an independently verified DB value. The constructor is
    // called from six places (membership_sync, directory worker and tests); a
    // parameter struct would change every call site and the public signature,
    // so the argument count is kept and documented here.
    #[allow(clippy::too_many_arguments)]
    pub fn from_verified_database_snapshot(
        workspace_id: Uuid,
        team_id: String,
        revision: Uuid,
        observed_at: DateTime<Utc>,
        fresh_until: DateTime<Utc>,
        rows: Vec<DirectoryAccountEvidenceRow>,
        expected_digest: [u8; 32],
        database_now: DateTime<Utc>,
    ) -> Result<Self, MembershipSyncError> {
        if workspace_id.is_nil()
            || revision.is_nil()
            || !valid_slack_id(&team_id, b"T")
            || observed_at > database_now
            || observed_at >= fresh_until
            || fresh_until <= database_now
        {
            return Err(MembershipSyncError::StaleAttempt);
        }
        let mut users = BTreeSet::new();
        let mut links = BTreeSet::new();
        let mut principals = BTreeSet::new();
        let mut viewers = Vec::new();
        for row in &rows {
            if !valid_slack_id(&row.slack_user_id, b"UW")
                || !users.insert(&row.slack_user_id)
                || row.source_team_id != team_id
                || row.revision != revision
                || row.observed_at != observed_at
                || row.fresh_until != fresh_until
                || row.identity_link_id.is_some() != row.principal_id.is_some()
                || row.identity_link_id.is_some_and(|id| id.is_nil())
                || row.principal_id.is_some_and(|id| id.is_nil())
            {
                return Err(MembershipSyncError::StaleAttempt);
            }
            if row.eligible {
                if row.kind != DirectoryAccountKind::Personal || row.slack_user_id == "USLACKBOT" {
                    return Err(MembershipSyncError::StaleAttempt);
                }
                let identity_link_id = row
                    .identity_link_id
                    .ok_or(MembershipSyncError::StaleAttempt)?;
                let principal_id = row.principal_id.ok_or(MembershipSyncError::StaleAttempt)?;
                if !links.insert(identity_link_id) || !principals.insert(principal_id) {
                    return Err(MembershipSyncError::StaleAttempt);
                }
                viewers.push(MembershipViewer {
                    principal_id,
                    identity_link_id,
                    slack_user_id: row.slack_user_id.clone(),
                });
            }
        }
        if viewers.len() > MAX_MEMBERSHIP_VIEWERS
            || Self::digest_accounts(
                workspace_id,
                &team_id,
                revision,
                observed_at,
                fresh_until,
                &rows,
            )? != expected_digest
        {
            return Err(MembershipSyncError::StaleAttempt);
        }
        viewers.sort_by(|a, b| a.slack_user_id.cmp(&b.slack_user_id));
        Ok(Self {
            stamp: DirectoryEvidenceStamp {
                workspace_id,
                team_id,
                revision,
                digest: expected_digest,
                observed_at,
                fresh_until,
            },
            viewers,
        })
    }

    pub fn stamp(&self) -> &DirectoryEvidenceStamp {
        &self.stamp
    }

    pub fn validate_scope(
        &self,
        scope: &MembershipScope,
        now: DateTime<Utc>,
    ) -> Result<(), MembershipSyncError> {
        scope.validate()?;
        let mut viewers = scope.viewers.clone();
        viewers.sort_by(|a, b| a.slack_user_id.cmp(&b.slack_user_id));
        if scope.workspace_id != self.stamp.workspace_id
            || scope.slack_team_id != self.stamp.team_id
            || self.stamp.observed_at > now
            || self.stamp.fresh_until <= now
            || viewers != self.viewers
        {
            return Err(MembershipSyncError::StaleAttempt);
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MembershipViewer {
    pub principal_id: Uuid,
    pub identity_link_id: Uuid,
    pub slack_user_id: String,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MembershipScope {
    pub workspace_id: Uuid,
    pub slack_team_id: String,
    pub channel_id: Uuid,
    pub slack_channel_id: String,
    pub viewers: Vec<MembershipViewer>,
}

pub fn valid_slack_id(value: &str, prefixes: &[u8]) -> bool {
    (2..=64).contains(&value.len())
        && prefixes.contains(&value.as_bytes()[0])
        && value
            .bytes()
            .all(|byte| byte.is_ascii_uppercase() || byte.is_ascii_digit())
}

impl MembershipScope {
    pub fn validate(&self) -> Result<(), MembershipSyncError> {
        if self.workspace_id.is_nil()
            || self.channel_id.is_nil()
            || !valid_slack_id(&self.slack_team_id, b"T")
            || !valid_slack_id(&self.slack_channel_id, b"C")
            || self.viewers.is_empty()
            || self.viewers.len() > MAX_MEMBERSHIP_VIEWERS
        {
            return Err(MembershipSyncError::Configuration);
        }
        let (mut users, mut principals, mut links) =
            (BTreeSet::new(), BTreeSet::new(), BTreeSet::new());
        for viewer in &self.viewers {
            if viewer.principal_id.is_nil()
                || viewer.identity_link_id.is_nil()
                || !valid_slack_id(&viewer.slack_user_id, b"UW")
                || !users.insert(&viewer.slack_user_id)
                || !principals.insert(viewer.principal_id)
                || !links.insert(viewer.identity_link_id)
            {
                return Err(MembershipSyncError::Configuration);
            }
        }
        Ok(())
    }

    /// Canonical order makes reordering a configuration irrelevant to its scope.
    pub fn fingerprint(&self) -> Result<[u8; 32], MembershipSyncError> {
        self.validate()?;
        let mut scope = self.clone();
        scope
            .viewers
            .sort_by(|left, right| left.slack_user_id.cmp(&right.slack_user_id));
        let bytes = serde_json::to_vec(&(MEMBERSHIP_SOURCE, scope))
            .map_err(|_| MembershipSyncError::Configuration)?;
        Ok(Sha256::digest(bytes).into())
    }
}

/// Constructed by the trusted acquisition component only after full traversal.
/// Deliberately not Deserialize: there is no HTTP/configuration "complete" flag.
#[derive(Clone)]
pub struct CompleteMembershipSnapshot {
    scope_fingerprint: [u8; 32],
    revision: Uuid,
    run_id: Uuid,
    fence: i64,
    observed_at: DateTime<Utc>,
    fresh_until: DateTime<Utc>,
    active_users: BTreeSet<String>,
    pages: u32,
    directory_evidence: Option<DirectoryEvidenceStamp>,
}

impl CompleteMembershipSnapshot {
    pub fn new(
        attempt: &MembershipAttempt,
        active_users: BTreeSet<String>,
        pages: u32,
    ) -> Result<Self, MembershipSyncError> {
        let scope = &attempt.scope;
        let scope_fingerprint = scope.fingerprint()?;
        if attempt.revision.is_nil()
            || attempt.run_id.is_nil()
            || attempt.fence <= 0
            || attempt.observed_at >= attempt.fresh_until
            || pages > 1000
            || active_users.iter().any(|user| {
                !scope
                    .viewers
                    .iter()
                    .any(|viewer| &viewer.slack_user_id == user)
            })
        {
            return Err(MembershipSyncError::ScopeRejected);
        }
        Ok(Self {
            scope_fingerprint,
            revision: attempt.revision,
            run_id: attempt.run_id,
            fence: attempt.fence,
            observed_at: attempt.observed_at,
            fresh_until: attempt.fresh_until,
            active_users,
            pages,
            directory_evidence: None,
        })
    }

    pub fn from_directory(
        attempt: &MembershipAttempt,
        evidence: &VerifiedWorkspaceDirectoryEvidence,
        active_users: BTreeSet<String>,
        pages: u32,
    ) -> Result<Self, MembershipSyncError> {
        evidence.validate_scope(&attempt.scope, Utc::now())?;
        if pages == 0 {
            return Err(MembershipSyncError::Incomplete);
        }
        let mut snapshot = Self::new(attempt, active_users, pages)?;
        snapshot.directory_evidence = Some(evidence.stamp.clone());
        Ok(snapshot)
    }

    pub fn directory_evidence(&self) -> Option<&DirectoryEvidenceStamp> {
        self.directory_evidence.as_ref()
    }

    pub fn scope_fingerprint(&self) -> &[u8; 32] {
        &self.scope_fingerprint
    }
    pub fn active_users(&self) -> &BTreeSet<String> {
        &self.active_users
    }
    pub fn pages(&self) -> u32 {
        self.pages
    }

    /// Evidence from one acquisition cannot refresh a later durable claim.
    pub fn matches_attempt(&self, attempt: &MembershipAttempt) -> bool {
        attempt
            .scope
            .fingerprint()
            .is_ok_and(|digest| digest == self.scope_fingerprint)
            && self.revision == attempt.revision
            && self.run_id == attempt.run_id
            && self.fence == attempt.fence
            && self.observed_at == attempt.observed_at
            && self.fresh_until == attempt.fresh_until
    }
}

/// Every field is checked against the current durable claim at commit time.
#[derive(Clone)]
pub struct MembershipAttempt {
    pub scope: MembershipScope,
    pub revision: Uuid,
    pub run_id: Uuid,
    pub fence: i64,
    pub observed_at: DateTime<Utc>,
    pub fresh_until: DateTime<Utc>,
    /// True only when the channel row was `kind='private'` at claim time. The
    /// Slack source then accepts the private-group shape and nothing else.
    pub channel_private: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct MembershipSyncSummary {
    pub active: u32,
    pub inactive: u32,
    pub pages: u32,
}

/// Safe categories: never include provider error strings, URLs or identifiers.
#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
pub enum MembershipSyncError {
    #[error("membership_configuration_invalid")]
    Configuration,
    #[error("membership_scope_rejected")]
    ScopeRejected,
    #[error("membership_unavailable")]
    Unavailable,
    #[error("membership_evidence_incomplete")]
    Incomplete,
    #[error("membership_rate_limited")]
    RateLimited { retry_after_seconds: u32 },
    #[error("membership_stale_attempt")]
    StaleAttempt,
    #[error("membership_deferred")]
    Deferred { retry_at: DateTime<Utc> },
    #[error("membership_blocked")]
    Blocked,
}

#[async_trait]
pub trait MembershipSource: Send + Sync {
    async fn acquire(
        &self,
        attempt: &MembershipAttempt,
    ) -> Result<CompleteMembershipSnapshot, MembershipSyncError>;
}

#[async_trait]
pub trait MembershipSyncStore: Send + Sync {
    async fn begin(
        &self,
        scope: &MembershipScope,
    ) -> Result<MembershipAttempt, MembershipSyncError>;
    async fn commit(
        &self,
        attempt: &MembershipAttempt,
        snapshot: &CompleteMembershipSnapshot,
    ) -> Result<MembershipSyncSummary, MembershipSyncError>;
    /// Changes scheduling/attempt metadata only, never membership or freshness.
    async fn record_failure(
        &self,
        attempt: &MembershipAttempt,
        failure: MembershipSyncError,
    ) -> Result<(), MembershipSyncError>;
}

/// Explicit verified-batch opt-in, separate from the general legacy store API.
/// Implementations recheck full directory provenance and target/claim admission
/// before each resumed provider step and again at atomic publication.
#[async_trait]
pub trait DirectoryMembershipSyncStore: MembershipSyncStore {
    async fn load_directory_scope(
        &self,
        target: &DirectoryScope,
    ) -> Result<Option<MembershipScope>, MembershipSyncError>;
    async fn load_workspace_directory_evidence(
        &self,
        scope: &WorkspaceDirectoryScope,
    ) -> Result<VerifiedWorkspaceDirectoryEvidence, MembershipSyncError>;
    async fn validate_directory_attempt(
        &self,
        attempt: &MembershipAttempt,
        stamp: &DirectoryEvidenceStamp,
    ) -> Result<(), MembershipSyncError>;
    async fn record_directory_failure(
        &self,
        attempt: &MembershipAttempt,
        failure: MembershipSyncError,
    ) -> Result<(), MembershipSyncError>;
}

/// One bounded acquisition; there is no per-page publication. A dropped future
/// leaves the durable claim uncompleted and prior memberships age naturally.
pub async fn synchronize_membership(
    store: &dyn MembershipSyncStore,
    source: &dyn MembershipSource,
    scope: &MembershipScope,
    timeout: Duration,
) -> Result<MembershipSyncSummary, MembershipSyncError> {
    scope.validate()?;
    if timeout.is_zero() || timeout > Duration::from_secs(300) {
        return Err(MembershipSyncError::Configuration);
    }
    let attempt = store.begin(scope).await?;
    if attempt.scope.fingerprint()? != scope.fingerprint()? {
        return Err(MembershipSyncError::ScopeRejected);
    }
    let result = match tokio::time::timeout(timeout, source.acquire(&attempt)).await {
        Ok(result) => result,
        Err(_) => Err(MembershipSyncError::Unavailable),
    };
    match result {
        Ok(snapshot) if !snapshot.matches_attempt(&attempt) => {
            store
                .record_failure(&attempt, MembershipSyncError::StaleAttempt)
                .await?;
            Err(MembershipSyncError::StaleAttempt)
        }
        Ok(snapshot) => match store.commit(&attempt, &snapshot).await {
            Ok(summary) => Ok(summary),
            Err(failure) => {
                let _ = store.record_failure(&attempt, failure).await;
                Err(failure)
            }
        },
        Err(failure) => {
            store.record_failure(&attempt, failure).await?;
            Err(failure)
        }
    }
}

#[cfg(test)]
mod directory_evidence_contract {
    use super::*;
    use chrono::TimeDelta;

    #[test]
    fn digest_revision_freshness_and_full_account_classification_are_bound() {
        let now = Utc::now();
        let observed = now - TimeDelta::seconds(1);
        let fresh = now + TimeDelta::seconds(900);
        let revision = Uuid::from_u128(9);
        let workspace = Uuid::from_u128(1);
        let rows = vec![DirectoryAccountEvidenceRow {
            slack_user_id: "UPERSON".into(),
            source_team_id: "TTEST".into(),
            identity_link_id: Some(Uuid::from_u128(2)),
            principal_id: Some(Uuid::from_u128(3)),
            eligible: true,
            kind: DirectoryAccountKind::Personal,
            revision,
            observed_at: observed,
            fresh_until: fresh,
        }];
        let digest = VerifiedWorkspaceDirectoryEvidence::digest_accounts(
            workspace, "TTEST", revision, observed, fresh, &rows,
        )
        .unwrap();
        let make = |rows: Vec<DirectoryAccountEvidenceRow>, epoch: Uuid, time: DateTime<Utc>| {
            VerifiedWorkspaceDirectoryEvidence::from_verified_database_snapshot(
                workspace,
                "TTEST".into(),
                epoch,
                observed,
                fresh,
                rows,
                digest,
                time,
            )
        };
        let evidence = make(rows.clone(), revision, now).unwrap();
        let scope = MembershipScope {
            workspace_id: workspace,
            channel_id: Uuid::from_u128(4),
            slack_team_id: "TTEST".into(),
            slack_channel_id: "CTEST".into(),
            viewers: vec![MembershipViewer {
                principal_id: Uuid::from_u128(3),
                identity_link_id: Uuid::from_u128(2),
                slack_user_id: "UPERSON".into(),
            }],
        };
        assert_eq!(evidence.validate_scope(&scope, now), Ok(()));
        assert_eq!(
            make(vec![], revision, now).err(),
            Some(MembershipSyncError::StaleAttempt)
        );
        assert_eq!(
            make(rows.clone(), Uuid::new_v4(), now).err(),
            Some(MembershipSyncError::StaleAttempt)
        );
        assert_eq!(
            make(rows.clone(), revision, fresh).err(),
            Some(MembershipSyncError::StaleAttempt)
        );
        for kind in [
            DirectoryAccountKind::Deleted,
            DirectoryAccountKind::Bot,
            DirectoryAccountKind::Guest,
            DirectoryAccountKind::Foreign,
            DirectoryAccountKind::Unknown,
            DirectoryAccountKind::Absent,
        ] {
            let mut changed = rows.clone();
            changed[0].kind = kind;
            let changed_digest = VerifiedWorkspaceDirectoryEvidence::digest_accounts(
                workspace, "TTEST", revision, observed, fresh, &changed,
            )
            .unwrap();
            assert_eq!(
                VerifiedWorkspaceDirectoryEvidence::from_verified_database_snapshot(
                    workspace,
                    "TTEST".into(),
                    revision,
                    observed,
                    fresh,
                    changed,
                    changed_digest,
                    now
                )
                .err(),
                Some(MembershipSyncError::StaleAttempt)
            );
        }
        let mut alias = scope.clone();
        alias.viewers[0].identity_link_id = Uuid::new_v4();
        assert_eq!(
            evidence.validate_scope(&alias, now),
            Err(MembershipSyncError::StaleAttempt)
        );
        let mut other = scope.clone();
        other.slack_team_id = "TOTHER".into();
        assert_eq!(
            evidence.validate_scope(&other, now),
            Err(MembershipSyncError::StaleAttempt)
        );
        let claim = MembershipAttempt {
            scope,
            revision: Uuid::new_v4(),
            run_id: Uuid::new_v4(),
            fence: 1,
            observed_at: now,
            fresh_until: now + TimeDelta::seconds(600),
            channel_private: false,
        };
        assert!(
            CompleteMembershipSnapshot::new(&claim, BTreeSet::new(), 1)
                .unwrap()
                .directory_evidence()
                .is_none()
        );
        assert_eq!(
            CompleteMembershipSnapshot::from_directory(&claim, &evidence, BTreeSet::new(), 0).err(),
            Some(MembershipSyncError::Incomplete)
        );
    }
}

#[cfg(test)]
mod freshness_constants {
    use super::*;

    #[test]
    fn production_windows_are_fixed_and_ordered() {
        assert_eq!(MEMBERSHIP_INTERVAL_SECONDS, 48 * 3600);
        assert_eq!(MEMBERSHIP_FRESHNESS_SECONDS, 72 * 3600);
        assert_eq!(DIRECTORY_INTERVAL_SECONDS, 6 * 3600);
        assert_eq!(DIRECTORY_FRESHNESS_SECONDS, 96 * 3600);
        assert_eq!(MAX_FRESHNESS_SECONDS, 7 * 24 * 3600);
        assert_eq!(MAX_DIRECTORY_INTERVAL_SECONDS, 24 * 3600);
        const {
            assert!(MEMBERSHIP_INTERVAL_SECONDS < MEMBERSHIP_FRESHNESS_SECONDS);
            assert!(DIRECTORY_INTERVAL_SECONDS < DIRECTORY_FRESHNESS_SECONDS);
            assert!(DIRECTORY_FRESHNESS_SECONDS <= MAX_FRESHNESS_SECONDS);
        };
        // 72h + 6h + 12h = 90h <= 96h
        assert!(directory_freshness_covers_membership(
            DIRECTORY_FRESHNESS_SECONDS,
            DIRECTORY_INTERVAL_SECONDS,
            MEMBERSHIP_FRESHNESS_SECONDS,
        ));
    }

    #[test]
    fn directory_margin_boundary_is_exact() {
        let needed = MEMBERSHIP_FRESHNESS_SECONDS
            + DIRECTORY_INTERVAL_SECONDS
            + DIRECTORY_DELAY_ALLOWANCE_SECONDS;
        assert!(directory_freshness_covers_membership(
            needed,
            DIRECTORY_INTERVAL_SECONDS,
            MEMBERSHIP_FRESHNESS_SECONDS
        ));
        assert!(!directory_freshness_covers_membership(
            needed - 1,
            DIRECTORY_INTERVAL_SECONDS,
            MEMBERSHIP_FRESHNESS_SECONDS
        ));
        // Overflow-safe even at the u32 extremes.
        assert!(!directory_freshness_covers_membership(
            u32::MAX - 1,
            u32::MAX,
            u32::MAX
        ));
        // 72h directory with a 24h interval cannot cover 72h membership.
        assert!(!directory_freshness_covers_membership(
            72 * 3600,
            24 * 3600,
            72 * 3600
        ));
    }
}
