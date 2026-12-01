//! Bounded, externally pinned public import waves. No paths, bodies or DB grants.
use super::*;
use archive_core::public_collection::{PublicCollectionPlan, PublicTargetBinding};

pub const MAX_PUBLIC_IMPORT_METADATA_BYTES: usize = 2 * 1024 * 1024;
pub const MAX_PUBLIC_IMPORT_BATCH_REFS: usize = 128;
pub const MAX_PUBLIC_NATIVE_UNITS: usize = 128;

#[derive(Clone)]
pub struct PinnedPublicCollectionPlan {
    plan: PublicCollectionPlan,
    sha256: String,
}

impl PinnedPublicCollectionPlan {
    pub fn parse_pinned(bytes: &[u8], expected_sha256: &str) -> Result<Self, ArchiveError> {
        verify_public_metadata(bytes, expected_sha256)?;
        let plan: PublicCollectionPlan = serde_json::from_slice(bytes).map_err(|_| invalid())?;
        plan.validate()?;
        if digest(&("slacklogger.ledger.database.v1", plan.database_identity))?
            != plan.db_logical_hash
        {
            return Err(invalid());
        }
        Ok(Self {
            plan,
            sha256: expected_sha256.into(),
        })
    }

    pub fn plan(&self) -> &PublicCollectionPlan {
        &self.plan
    }
    pub fn sha256(&self) -> &str {
        &self.sha256
    }

    pub fn admits(&self, target: &PublicTargetBinding) -> Result<(), ArchiveError> {
        target.validate()?;
        if !self.plan.targets.contains(target) {
            return Err(invalid());
        }
        Ok(())
    }
}

pub(super) fn verify_public_metadata(bytes: &[u8], expected: &str) -> Result<(), ArchiveError> {
    if bytes.len() > MAX_PUBLIC_IMPORT_METADATA_BYTES || !hash_ok(expected) {
        return Err(invalid());
    }
    let actual: String = Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    if actual != expected {
        return Err(invalid());
    }
    Ok(())
}

/// Offline evidence only. Live database identity and ordinary-public/member
/// evidence are rechecked under row locks in the receipt transaction.
#[derive(Clone)]
pub struct PublicImportAdmission {
    collection: PinnedPublicCollectionPlan,
    target: PublicTargetBinding,
}

impl PublicImportAdmission {
    pub fn new(
        collection: &PinnedPublicCollectionPlan,
        target: &PublicTargetBinding,
    ) -> Result<Self, ArchiveError> {
        collection.admits(target)?;
        Ok(Self {
            collection: collection.clone(),
            target: target.clone(),
        })
    }

    pub fn target(&self) -> &PublicTargetBinding {
        &self.target
    }
    pub fn collection_plan(&self) -> &PinnedPublicCollectionPlan {
        &self.collection
    }

    pub(super) fn validate_batch(&self, batch: &LedgerBatch) -> Result<(), ArchiveError> {
        batch.validate()?;
        self.collection.admits(&self.target)?;
        if batch.workspace_id != self.target.workspace_id
            || batch.channel_id != self.target.channel_id
            || batch.database_target_sha256 != self.collection.plan.db_logical_hash
            || batch.mapping_evidence_sha256 != self.target.mapping_evidence_hash
            || batch.converter_revision.is_some()
            || batch.parser_revision != archive_sources::PUBLIC_IMPORT_PARSER_REVISION
        {
            return Err(invalid());
        }
        Ok(())
    }

    pub fn prepared_sha256(&self, prepared: &LedgerPreparedPage) -> Result<String, ArchiveError> {
        digest(&(
            "slacklogger.public-ledger.prepared.v1",
            prepared.prepared_sha256()?,
            self.collection.sha256(),
            self.collection.plan(),
            &self.target,
        ))
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct PublicImportBatchRef {
    pub reference_index: u32,
    pub batch_id: Uuid,
    pub target: PublicTargetBinding,
    pub manifest_sha256: String,
    pub pin_sha256: String,
    pub locators_sha256: String,
    pub unit_count: i64,
    pub observation_count: i64,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PublicImportBatchPlan {
    revision: String,
    wave_id: Uuid,
    collection_plan_sha256: String,
    batches: Vec<PublicImportBatchRef>,
    #[serde(skip)]
    admitted_sha256: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct PublicImportWaveSummary {
    pub expected_batches: u64,
    pub missing_batches: u64,
    pub complete_batches: u64,
    pub partial_batches: u64,
    pub blocked_batches: u64,
    pub expected_observations: u64,
    /// Registered DB identities, not unique message/body counts.
    pub recorded_observations: u64,
    pub success_observations: u64,
    pub duplicate_skip_observations: u64,
    pub unregistered_observations: u64,
    pub held_observations: u64,
    pub failed_observations: u64,
    pub planned_observations: u64,
    /// Only these explicit references, never the whole inventory/history.
    pub complete_for_wave: bool,
}

impl PublicImportBatchPlan {
    pub fn parse_pinned(
        bytes: &[u8],
        expected_sha256: &str,
        collection: &PinnedPublicCollectionPlan,
    ) -> Result<Self, ArchiveError> {
        verify_public_metadata(bytes, expected_sha256)?;
        let mut plan: Self = serde_json::from_slice(bytes).map_err(|_| invalid())?;
        plan.admitted_sha256 = expected_sha256.into();
        plan.validate(collection)?;
        Ok(plan)
    }

    fn validate(&self, collection: &PinnedPublicCollectionPlan) -> Result<(), ArchiveError> {
        if !hash_ok(&self.admitted_sha256)
            || self.revision != "public-native-import-wave-v1"
            || self.wave_id.is_nil()
            || self.collection_plan_sha256 != collection.sha256()
            || self.batches.is_empty()
            || self.batches.len() > MAX_PUBLIC_IMPORT_BATCH_REFS
        {
            return Err(invalid());
        }
        let mut ids = BTreeSet::new();
        let mut manifests = BTreeSet::new();
        for (index, batch) in self.batches.iter().enumerate() {
            collection.admits(&batch.target)?;
            if batch.reference_index != index as u32 + 1
                || batch.batch_id.is_nil()
                || !ids.insert(batch.batch_id)
                || !manifests.insert(&batch.manifest_sha256)
                || ![
                    &batch.manifest_sha256,
                    &batch.pin_sha256,
                    &batch.locators_sha256,
                ]
                .into_iter()
                .all(|s| hash_ok(s))
                || !(1..=MAX_PUBLIC_NATIVE_UNITS as i64).contains(&batch.unit_count)
                || !(0..=batch.unit_count * MAX_INGEST_EVENTS as i64)
                    .contains(&batch.observation_count)
            {
                return Err(invalid());
            }
        }
        Ok(())
    }

    pub fn wave_id(&self) -> Uuid {
        self.wave_id
    }
    pub fn batches(&self) -> &[PublicImportBatchRef] {
        &self.batches
    }
    pub fn sha256(&self) -> &str {
        &self.admitted_sha256
    }

    pub fn reference(&self, reference_index: u32) -> Result<&PublicImportBatchRef, ArchiveError> {
        if !hash_ok(&self.admitted_sha256) {
            return Err(invalid());
        }
        self.batches
            .get(reference_index.checked_sub(1).ok_or_else(invalid)? as usize)
            .ok_or_else(invalid)
    }

    /// The CLI must hash the actual private files and compare all three pins
    /// before opening an original; the reference is not a path or auth grant.
    pub fn validate_input_pins(
        &self,
        reference_index: u32,
        manifest_sha256: &str,
        pin_sha256: &str,
        locators_sha256: &str,
    ) -> Result<(), ArchiveError> {
        let reference = self.reference(reference_index)?;
        if reference.manifest_sha256 != manifest_sha256
            || reference.pin_sha256 != pin_sha256
            || reference.locators_sha256 != locators_sha256
        {
            return Err(invalid());
        }
        Ok(())
    }

    pub fn summarize(
        &self,
        collection: &PinnedPublicCollectionPlan,
        projections: &[LedgerProjection],
    ) -> Result<PublicImportWaveSummary, ArchiveError> {
        self.validate(collection)?;
        if projections.len() > self.batches.len() {
            return Err(invalid());
        }
        let mut by_batch = BTreeMap::new();
        for projection in projections {
            if by_batch
                .insert(projection.batch.batch_id, projection)
                .is_some()
                || !self
                    .batches
                    .iter()
                    .any(|r| r.batch_id == projection.batch.batch_id)
            {
                return Err(invalid());
            }
        }
        let mut summary = PublicImportWaveSummary {
            expected_batches: self.batches.len() as u64,
            ..PublicImportWaveSummary::default()
        };
        for reference in &self.batches {
            summary.expected_observations += reference.observation_count as u64;
            let Some(projection) = by_batch.get(&reference.batch_id) else {
                summary.missing_batches += 1;
                summary.unregistered_observations += reference.observation_count as u64;
                continue;
            };
            let batch = &projection.batch;
            if batch.workspace_id != reference.target.workspace_id
                || batch.channel_id != reference.target.channel_id
                || batch.mapping_evidence_sha256 != reference.target.mapping_evidence_hash
                || batch.database_target_sha256 != collection.plan().db_logical_hash
                || batch.unit_count != reference.unit_count
                || batch.observation_count != reference.observation_count
                || batch.converter_revision.is_some()
                || batch.parser_revision != archive_sources::PUBLIC_IMPORT_PARSER_REVISION
            {
                return Err(invalid());
            }
            let state = projection.latest_receipt_summary()?;
            summary.recorded_observations += state.observations;
            summary.success_observations += state.success;
            summary.duplicate_skip_observations += state.duplicate_skip;
            summary.unregistered_observations += state.unregistered;
            summary.held_observations += state.held;
            summary.failed_observations += state.failed;
            summary.planned_observations += state.planned + state.unprocessed;
            if state.complete {
                summary.complete_batches += 1;
            } else if state.failed_units + state.planned_units + state.unprocessed_units > 0
                || state.unregistered > 0
            {
                summary.blocked_batches += 1;
            } else {
                summary.partial_batches += 1;
            }
        }
        summary.complete_for_wave = summary.complete_batches == summary.expected_batches;
        Ok(summary)
    }

    pub fn validate_manifest(
        &self,
        reference_index: u32,
        manifest: &PublicLedgerImportManifest,
        collection: &PinnedPublicCollectionPlan,
    ) -> Result<(), ArchiveError> {
        self.validate(collection)?;
        let reference = self.reference(reference_index)?;
        if reference.batch_id != manifest.batch().batch_id
            || reference.target != *manifest.target()
            || reference.manifest_sha256 != manifest.sha256()
            || reference.unit_count != manifest.batch().unit_count
            || reference.observation_count != manifest.batch().observation_count
        {
            return Err(invalid());
        }
        Ok(())
    }
}

#[cfg(test)]
#[path = "import_batch_plan_tests.rs"]
mod tests;
