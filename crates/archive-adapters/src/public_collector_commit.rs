//! Frozen target evidence plus live, transactional public-collector admission.
//! No Slack transport or implicit adoption of newly discovered targets.

use archive_core::{
    ArchiveError,
    public_collection::{PublicCollectionPlan, PublicTargetBinding},
};
use archive_sources::CollectorTarget;
use sha2::{Digest, Sha256};
use sqlx::{Postgres, Transaction};
use uuid::Uuid;

use crate::public_worker_admission::{PublicWorkerKind, public_worker_role_is_allowed_tx};

/// Offline evidence, never current permission. Fields cannot be altered after
/// construction. The supplied SHA identifies the caller's pinned original plan
/// bytes, which need not use a canonical JSON layout.
#[derive(Clone)]
pub struct PublicCollectorAdmission {
    database_identity: Uuid,
    db_logical_hash: String,
    plan_sha: String,
    binding: PublicTargetBinding,
}

impl PublicCollectorAdmission {
    pub fn new(
        plan: &PublicCollectionPlan,
        plan_sha: &str,
        binding: &PublicTargetBinding,
    ) -> Result<Self, ArchiveError> {
        plan.validate()?;
        binding.validate()?;
        if !sha256_hex(plan_sha)
            || !plan.targets.contains(binding)
            || database_hash(plan.database_identity)? != plan.db_logical_hash
        {
            return Err(ArchiveError::InvalidInput("public_collector_admission"));
        }
        Ok(Self {
            database_identity: plan.database_identity,
            db_logical_hash: plan.db_logical_hash.clone(),
            plan_sha: plan_sha.to_owned(),
            binding: binding.clone(),
        })
    }

    pub(crate) fn validate_target(&self, target: &CollectorTarget) -> Result<(), ArchiveError> {
        target
            .validate()
            .map_err(|_| ArchiveError::InvalidInput("invalid_collector_target"))?;
        if target.workspace_id() != self.binding.workspace_id
            || target.channel_id() != self.binding.channel_id
            || target.team_id() != self.binding.slack_team_id
            || target.slack_channel_id() != self.binding.slack_channel_id
        {
            return Err(ArchiveError::InvalidInput(
                "public_collector_target_mismatch",
            ));
        }
        Ok(())
    }
}

fn sha256_hex(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn database_hash(identity: Uuid) -> Result<String, ArchiveError> {
    let bytes = serde_json::to_vec(&("slacklogger.ledger.database.v1", identity))
        .map_err(|_| ArchiveError::Internal)?;
    Ok(Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect())
}

/// Must run before any target/fence/channel row or advisory locks. Every
/// registry mutation takes this same lock in migration16's BEFORE STATEMENT
/// trigger; its immutable binding/retirement guards remain in force. Thus the
/// registry needs no new UPDATE privilege or inert locking column.
pub(crate) async fn lock_public_collector_tx(
    tx: &mut Transaction<'_, Postgres>,
    admission: &PublicCollectorAdmission,
    target: &CollectorTarget,
) -> Result<(), ArchiveError> {
    admission.validate_target(target)?;
    sqlx::query("SET TRANSACTION ISOLATION LEVEL READ COMMITTED")
        .execute(&mut **tx)
        .await
        .map_err(|_| ArchiveError::Unavailable)?;
    sqlx::query("SET LOCAL synchronous_commit=on")
        .execute(&mut **tx)
        .await
        .map_err(|_| ArchiveError::Unavailable)?;
    sqlx::query("SELECT pg_catalog.pg_advisory_xact_lock(1836217138,120012)")
        .execute(&mut **tx)
        .await
        .map_err(|_| ArchiveError::Unavailable)?;
    if !public_worker_role_is_allowed_tx(tx, PublicWorkerKind::Collector)
        .await
        .map_err(|_| ArchiveError::Unavailable)?
    {
        return Err(ArchiveError::Forbidden);
    }
    verify_database_identity_tx(tx, admission).await?;
    let binding = &admission.binding;
    let allowed: Option<Uuid> = sqlx::query_scalar(
        "SELECT c.id FROM public.workspaces w
         JOIN public.channels c ON c.workspace_id=w.id AND c.id=$2
         JOIN public.collection_targets ct ON ct.workspace_id=w.id AND ct.channel_id=c.id
         JOIN public.workspace_directory_targets d ON d.workspace_id=w.id AND d.channel_id=c.id
         JOIN public.public_collection_target_admissions a ON a.workspace_id=w.id AND a.channel_id=c.id
         WHERE w.id=$1 AND w.slack_team_id=$3 AND w.state='enabled'
             AND c.slack_channel_id=$4 AND public.channel_kind_admitted(c.workspace_id, c.kind) AND c.kind=a.channel_kind
             AND NOT c.archived AND c.collected
             AND ct.enabled AND ct.approved_scope='messages' AND ct.checked_at IS NOT NULL
             AND ct.checked_at<=clock_timestamp()
             AND d.source_team_id=$3 AND d.source_channel_id=$4 AND d.enabled
             AND a.slack_team_id=$3 AND a.slack_channel_id=$4
             AND a.mapping_evidence_hash=$5 AND a.collection_plan_sha256=$6
             AND a.ordinary_public AND a.collector_member
             AND a.checked_at<=clock_timestamp() AND a.fresh_until>clock_timestamp()
             AND a.fresh_until>a.checked_at
         FOR SHARE OF w,c,ct,a",
    )
    .bind(binding.workspace_id).bind(binding.channel_id)
    .bind(&binding.slack_team_id).bind(&binding.slack_channel_id)
    .bind(&binding.mapping_evidence_hash).bind(&admission.plan_sha)
    .fetch_optional(&mut **tx).await.map_err(|_| ArchiveError::Unavailable)?;
    if allowed != Some(binding.channel_id) {
        return Err(ArchiveError::Forbidden);
    }
    // Row-lock waits may pass expiry after the first statement's predicate.
    public_collector_still_allowed_tx(tx, admission).await
}

async fn verify_database_identity_tx(
    tx: &mut Transaction<'_, Postgres>,
    admission: &PublicCollectorAdmission,
) -> Result<(), ArchiveError> {
    // Logical DB identity is SELECT-only for workers. Verify it in the very
    // same transaction before and after the writes; endpoint admission remains
    // a distinct caller gate, not a property of this restore-stable UUID.
    let identity: Option<Uuid> = sqlx::query_scalar(
        "SELECT identity_id FROM public.ingestion_ledger_database_identity WHERE singleton",
    )
    .fetch_optional(&mut **tx)
    .await
    .map_err(|_| ArchiveError::Unavailable)?;
    if identity != Some(admission.database_identity)
        || database_hash(admission.database_identity)? != admission.db_logical_hash
    {
        return Err(ArchiveError::Forbidden);
    }
    Ok(())
}

/// The admission gate of a collection target, shared by the collector runtime and the
/// database tests. The approved kind must equal the channel row's kind, and that kind
/// must still be admitted (a private kind needs the enabled workspace policy).
pub const PUBLIC_COLLECTOR_ADMISSION_GATE_SQL: &str =
    "SELECT EXISTS (SELECT 1 FROM public.public_collection_target_admissions a
          JOIN public.channels c ON c.workspace_id = a.workspace_id AND c.id = a.channel_id
          WHERE a.workspace_id=$1 AND a.channel_id=$2
            AND a.slack_team_id=$3 AND a.slack_channel_id=$4
            AND a.mapping_evidence_hash=$5 AND a.collection_plan_sha256=$6
            AND a.channel_kind=$7 AND c.kind=a.channel_kind
            AND public.channel_kind_admitted(c.workspace_id, c.kind)
            AND a.ordinary_public AND a.collector_member
            AND a.checked_at <= clock_timestamp() AND a.fresh_until > clock_timestamp())";

pub(crate) async fn public_collector_still_allowed_tx(
    tx: &mut Transaction<'_, Postgres>,
    admission: &PublicCollectorAdmission,
) -> Result<(), ArchiveError> {
    verify_database_identity_tx(tx, admission).await?;
    let binding = &admission.binding;
    // Capability rows are still FOR SHARE locked, and the registry advisory
    // lock is still held. Re-read with the DB clock after ingestion/checkpoint
    // work so an expiry while waiting on body/scope/channel locks rolls it all
    // back, including audit/report/inbox writes made by the generic ingester.
    let allowed: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM public.public_collection_target_admissions a
         JOIN public.workspace_directory_targets d ON d.workspace_id=a.workspace_id AND d.channel_id=a.channel_id
         JOIN public.channels c ON c.workspace_id=a.workspace_id AND c.id=a.channel_id
         WHERE a.workspace_id=$1 AND a.channel_id=$2
             AND a.slack_team_id=$3 AND a.slack_channel_id=$4
             AND a.mapping_evidence_hash=$5 AND a.collection_plan_sha256=$6
             AND c.kind=a.channel_kind AND public.channel_kind_admitted(c.workspace_id,c.kind)
             AND a.ordinary_public AND a.collector_member
             AND a.checked_at<=clock_timestamp() AND a.fresh_until>clock_timestamp()
             AND a.fresh_until>a.checked_at
             AND d.enabled AND d.source_team_id=$3 AND d.source_channel_id=$4)",
    )
    .bind(binding.workspace_id).bind(binding.channel_id)
    .bind(&binding.slack_team_id).bind(&binding.slack_channel_id)
    .bind(&binding.mapping_evidence_hash).bind(&admission.plan_sha)
    .fetch_one(&mut **tx).await.map_err(|_| ArchiveError::Unavailable)?;
    if !allowed {
        return Err(ArchiveError::Forbidden);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plan() -> PublicCollectionPlan {
        let identity = Uuid::from_u128(1);
        PublicCollectionPlan {
            version: 1,
            database_identity: identity,
            db_logical_hash: database_hash(identity).unwrap(),
            workspace_id: Uuid::from_u128(2),
            slack_team_id: "T00000001".into(),
            targets: vec![PublicTargetBinding {
                workspace_id: Uuid::from_u128(2),
                channel_id: Uuid::from_u128(3),
                slack_team_id: "T00000001".into(),
                slack_channel_id: "C00000001".into(),
                mapping_evidence_hash: "a".repeat(64),
                channel_kind: archive_core::public_collection::PublicChannelKind::Public,
            }],
        }
    }

    #[test]
    fn admission_requires_exact_binding_valid_plan_and_database_hash() {
        let mut plan = plan();
        let binding = plan.targets[0].clone();
        let pin = "b".repeat(64);
        let admission = PublicCollectorAdmission::new(&plan, &pin, &binding).unwrap();
        let target = CollectorTarget::new(
            binding.workspace_id,
            binding.channel_id,
            &binding.slack_team_id,
            &binding.slack_channel_id,
        )
        .unwrap();
        assert!(admission.clone().validate_target(&target).is_ok());
        for bad_pin in ["", "abc", &"B".repeat(64)] {
            assert!(PublicCollectorAdmission::new(&plan, bad_pin, &binding).is_err());
        }
        let mut changed = binding.clone();
        changed.mapping_evidence_hash = "c".repeat(64);
        assert!(PublicCollectorAdmission::new(&plan, &pin, &changed).is_err());
        let other = CollectorTarget::new(
            binding.workspace_id,
            Uuid::from_u128(4),
            &binding.slack_team_id,
            "C00000002",
        )
        .unwrap();
        assert!(admission.validate_target(&other).is_err());
        plan.db_logical_hash = "d".repeat(64);
        assert!(PublicCollectorAdmission::new(&plan, &pin, &binding).is_err());
        plan.db_logical_hash = database_hash(plan.database_identity).unwrap();
        plan.targets.push(binding.clone());
        assert!(PublicCollectorAdmission::new(&plan, &pin, &binding).is_err());
    }
}
