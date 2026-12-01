//! Bounded, metadata-only manifest admission. Does not grant DB execution.
use super::*;

const MAX_MANIFEST_BYTES: usize = 2 * 1024 * 1024;
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LedgerImportManifest {
    revision: String,
    source_workspace_slug: String,
    source_team_id: String,
    source_channel_id: String,
    batch: LedgerBatch,
    units: Vec<LedgerUnit>,
    #[serde(skip)]
    admitted_manifest_sha256: String,
}
/// Supplied separately by the operator, never accepted from the manifest.
/// A pin is an integrity/scope constraint, not a connection authorization.
pub struct LedgerManifestPin {
    pub manifest_file_sha256: String,
    pub source_manifest_sha256: String,
    pub source_team_id: String,
    pub workspace_id: Uuid,
    pub channel_id: Uuid,
    pub database_target_sha256: String,
    pub mapping_revision: String,
    pub mapping_evidence_sha256: String,
    pub approved_source_sha256: BTreeSet<String>,
}
/// Bounded source bytes supplied by a separately admitted caller.
/// Intentionally has no Debug/Serialize implementation.
pub struct LedgerManifestUnitRun<'a> {
    pub unit_index: i64,
    pub attempt_id: Uuid,
    pub bytes: &'a [u8],
    pub parser: &'a archive_sources::ImportParser,
    pub provenance: archive_sources::ImportProvenance,
    pub options: archive_sources::OfflineImportOptions,
}
impl LedgerImportManifest {
    pub fn parse_pinned(bytes: &[u8], pin: &LedgerManifestPin) -> Result<Self, ArchiveError> {
        if bytes.len() > MAX_MANIFEST_BYTES || !hash_ok(&pin.manifest_file_sha256) {
            return Err(invalid());
        }
        let actual: String = Sha256::digest(bytes)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        if actual != pin.manifest_file_sha256 {
            return Err(invalid());
        }
        let mut manifest: Self = serde_json::from_slice(bytes).map_err(|_| invalid())?;
        manifest.admitted_manifest_sha256 = actual;
        manifest.validate_pin(pin)?;
        Ok(manifest)
    }
    pub fn batch(&self) -> &LedgerBatch {
        &self.batch
    }
    pub fn units(&self) -> &[LedgerUnit] {
        &self.units
    }
    fn validate_pin(&self, pin: &LedgerManifestPin) -> Result<(), ArchiveError> {
        self.batch.validate()?;
        if !hash_ok(&pin.manifest_file_sha256)
            || self.admitted_manifest_sha256 != pin.manifest_file_sha256
            || self.revision != "ledger-native-manifest-v1"
            || self.source_workspace_slug != archive_sources::APPROVED_WORKSPACE_SLUG
            || self.source_channel_id != archive_sources::APPROVED_CHANNEL_ID
            || self.source_team_id.is_empty()
            || self.source_team_id != pin.source_team_id
            || self.batch.manifest_sha256 != pin.source_manifest_sha256
            || self.batch.workspace_id != pin.workspace_id
            || self.batch.channel_id != pin.channel_id
            || self.batch.database_target_sha256 != pin.database_target_sha256
            || self.batch.mapping_revision != pin.mapping_revision
            || self.batch.mapping_evidence_sha256 != pin.mapping_evidence_sha256
            || self.batch.converter_revision.is_some()
            || usize::try_from(self.batch.unit_count).ok() != Some(self.units.len())
            || self.units.is_empty()
            || pin.approved_source_sha256.is_empty()
        {
            return Err(invalid());
        }
        let mut unit_ids = BTreeSet::new();
        let mut observation_ids = BTreeSet::new();
        let mut coordinates = BTreeSet::new();
        let mut count = 0i64;
        for (index, unit) in self.units.iter().enumerate() {
            unit.validate(&self.batch)?;
            if unit.unit_index != index as i64 + 1
                || !unit_ids.insert(unit.unit_id)
                || !pin
                    .approved_source_sha256
                    .contains(&unit.original_source_sha256)
                || unit.observations.is_empty()
            {
                return Err(invalid());
            }
            for row in &unit.observations {
                if row.original_ordinal != row.record_index
                    || !observation_ids.insert(&row.observation_id)
                    || !coordinates.insert((
                        &unit.original_source_sha256,
                        &row.coordinate_sha256,
                        row.original_ordinal,
                    ))
                {
                    return Err(invalid());
                }
                count = count.checked_add(1).ok_or_else(invalid)?;
            }
        }
        if count != self.batch.observation_count {
            return Err(invalid());
        }
        Ok(())
    }
    /// Executes one native unit through the existing DB-ledger transaction.
    /// No files or credentials are opened here; connection admission is separate.
    pub async fn run_unit(
        &self,
        pin: &LedgerManifestPin,
        store: PgStore,
        run: LedgerManifestUnitRun<'_>,
    ) -> Result<
        (archive_sources::OfflineImportReport, LedgerReceipt),
        archive_sources::ImportRunError,
    > {
        use archive_sources::{ImportMapping, ImportRunError, StoreError};
        let to_run_error = |e| ImportRunError::Store(StoreError::Archive(e));
        let mut runner = self
            .unit_runner(pin, store, run.unit_index, run.attempt_id)
            .map_err(to_run_error)?;
        let mapping = ImportMapping::single(
            self.batch.workspace_id,
            self.batch.channel_id,
            &self.source_team_id,
            &self.source_channel_id,
        )
        .map_err(to_run_error)?;
        let report = runner
            .run_offline_import(run.bytes, run.parser, &mapping, run.provenance, run.options)
            .await?;
        let receipt = runner
            .last_receipt
            .ok_or_else(|| to_run_error(ArchiveError::Internal))?;
        Ok((report, receipt))
    }
    /// Builds the existing ledger-backed runner for one immutable native unit.
    /// Caller still supplies authorized connection, current mapping and source
    /// bytes; run_offline_import verifies bytes and commits through PgStore.
    fn unit_runner(
        &self,
        pin: &LedgerManifestPin,
        store: PgStore,
        unit_index: i64,
        attempt_id: Uuid,
    ) -> Result<LedgerImportStore, ArchiveError> {
        self.validate_pin(pin)?;
        if attempt_id.is_nil() {
            return Err(invalid());
        }
        let index = usize::try_from(unit_index.checked_sub(1).ok_or_else(invalid)?)
            .map_err(|_| invalid())?;
        let unit = self.units.get(index).ok_or_else(invalid)?.clone();
        Ok(LedgerImportStore {
            store,
            batch: self.batch.clone(),
            unit,
            attempt_id,
            last_receipt: None,
        })
    }
}

/// Separate public-native format. The existing fixed-scope v1 stays unchanged.
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PublicLedgerImportManifest {
    revision: String,
    collection_plan_sha256: String,
    target: archive_core::public_collection::PublicTargetBinding,
    batch: LedgerBatch,
    units: Vec<LedgerUnit>,
    #[serde(skip)]
    admitted_manifest_sha256: String,
}

/// Must be supplied and file-hash pinned independently of the manifest.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PublicLedgerManifestPin {
    pub manifest_file_sha256: String,
    pub source_manifest_sha256: String,
    pub collection_plan_sha256: String,
    pub target: archive_core::public_collection::PublicTargetBinding,
    pub mapping_revision: String,
    pub approved_source_sha256: BTreeSet<String>,
}

impl PublicLedgerImportManifest {
    pub fn parse_pinned(
        bytes: &[u8],
        pin: &PublicLedgerManifestPin,
        collection: &PinnedPublicCollectionPlan,
    ) -> Result<Self, ArchiveError> {
        import_batch_plan::verify_public_metadata(bytes, &pin.manifest_file_sha256)?;
        let mut manifest: Self = serde_json::from_slice(bytes).map_err(|_| invalid())?;
        manifest.admitted_manifest_sha256 = pin.manifest_file_sha256.clone();
        manifest.validate_pin(pin, collection)?;
        Ok(manifest)
    }

    pub fn batch(&self) -> &LedgerBatch {
        &self.batch
    }
    pub fn units(&self) -> &[LedgerUnit] {
        &self.units
    }
    pub fn target(&self) -> &archive_core::public_collection::PublicTargetBinding {
        &self.target
    }
    pub fn sha256(&self) -> &str {
        &self.admitted_manifest_sha256
    }

    fn validate_pin(
        &self,
        pin: &PublicLedgerManifestPin,
        collection: &PinnedPublicCollectionPlan,
    ) -> Result<(), ArchiveError> {
        let admission = PublicImportAdmission::new(collection, &self.target)?;
        admission.validate_batch(&self.batch)?;
        if self.revision != "ledger-public-native-manifest-v1"
            || self.batch.parser_revision != archive_sources::PUBLIC_IMPORT_PARSER_REVISION
            || !hash_ok(&self.admitted_manifest_sha256)
            || self.admitted_manifest_sha256 != pin.manifest_file_sha256
            || self.collection_plan_sha256 != collection.sha256()
            || pin.collection_plan_sha256 != collection.sha256()
            || self.target != pin.target
            || self.batch.manifest_sha256 != pin.source_manifest_sha256
            || self.batch.mapping_revision != pin.mapping_revision
            || self.units.is_empty()
            || self.units.len() > MAX_PUBLIC_NATIVE_UNITS
            || self.batch.unit_count != self.units.len() as i64
            || pin.approved_source_sha256.len() != self.units.len()
        {
            return Err(invalid());
        }
        let mut unit_ids = BTreeSet::new();
        let mut sources = BTreeSet::new();
        let mut observations = BTreeSet::new();
        let mut count = 0i64;
        for (index, unit) in self.units.iter().enumerate() {
            unit.validate(&self.batch)?;
            if unit.unit_index != index as i64 + 1
                || !unit_ids.insert(unit.unit_id)
                || !sources.insert(unit.original_source_sha256.clone())
                || !pin
                    .approved_source_sha256
                    .contains(&unit.original_source_sha256)
            {
                return Err(invalid());
            }
            for (ordinal, observation) in unit.observations.iter().enumerate() {
                let coordinate = serde_json::json!({"source_sha256":unit.original_source_sha256,
                    "direct_index_0based":ordinal});
                let original_observation = serde_json::json!({"source_kind":"daily",
                    "source_coordinate":coordinate});
                if observation.original_ordinal != ordinal as u64
                    || observation.record_index != ordinal as u64
                    || observation.coordinate_sha256 != digest(&coordinate)?
                    || observation.observation_id != digest(&original_observation)?
                    || !observations.insert(&observation.observation_id)
                {
                    return Err(invalid());
                }
                count = count.checked_add(1).ok_or_else(invalid)?;
            }
        }
        if count != self.batch.observation_count {
            return Err(invalid());
        }
        Ok(())
    }

    /// Files and credentials are opened by the separately admitted CLI, never
    /// here. All commits use the public-only live gate in the receipt transaction.
    pub async fn run_unit(
        &self,
        pin: &PublicLedgerManifestPin,
        collection: &PinnedPublicCollectionPlan,
        store: PgStore,
        run: LedgerManifestUnitRun<'_>,
    ) -> Result<
        (archive_sources::OfflineImportReport, LedgerReceipt),
        archive_sources::ImportRunError,
    > {
        use archive_sources::{ImportMapping, ImportRunError, StoreError};
        let error = |e| ImportRunError::Store(StoreError::Archive(e));
        self.validate_pin(pin, collection).map_err(error)?;
        if run.attempt_id.is_nil()
            || run.parser.parser_revision() != archive_sources::PUBLIC_IMPORT_PARSER_REVISION
        {
            return Err(error(invalid()));
        }
        let index = run
            .unit_index
            .checked_sub(1)
            .and_then(|i| usize::try_from(i).ok())
            .ok_or_else(|| error(invalid()))?;
        let unit = self
            .units
            .get(index)
            .ok_or_else(|| error(invalid()))?
            .clone();
        let admission = PublicImportAdmission::new(collection, &self.target).map_err(error)?;
        let mapping = ImportMapping::single(
            self.target.workspace_id,
            self.target.channel_id,
            &self.target.slack_team_id,
            &self.target.slack_channel_id,
        )
        .map_err(error)?;
        let mut runner = LedgerImportStore {
            store,
            batch: self.batch.clone(),
            unit,
            attempt_id: run.attempt_id,
            last_receipt: None,
        };
        let report = runner
            .run_public_offline_import(
                run.bytes,
                run.parser,
                &mapping,
                run.provenance,
                run.options,
                &admission,
            )
            .await?;
        let receipt = runner
            .last_receipt
            .ok_or_else(|| error(ArchiveError::Internal))?;
        Ok((report, receipt))
    }
}

#[cfg(test)]
#[path = "public_import_manifest_tests.rs"]
mod public_tests;

#[cfg(test)]
mod tests {
    use super::*;
    fn fixture() -> (Vec<u8>, LedgerManifestPin) {
        let batch = LedgerBatch {
            batch_id: Uuid::from_u128(1),
            manifest_sha256: "b".repeat(64),
            manifest_batch_id: "synthetic-added-1".into(),
            database_target_sha256: "c".repeat(64),
            workspace_id: Uuid::from_u128(2),
            channel_id: Uuid::from_u128(3),
            parser_revision: "native-v1".into(),
            converter_revision: None,
            mapping_revision: "mapping-v1".into(),
            mapping_evidence_sha256: "d".repeat(64),
            unit_count: 1,
            observation_count: 1,
        };
        let unit = LedgerUnit {
            unit_id: Uuid::from_u128(4),
            unit_index: 1,
            original_source_sha256: "a".repeat(64),
            observations: vec![LedgerObservation {
                observation_id: "e".repeat(64),
                coordinate_sha256: "f".repeat(64),
                original_ordinal: 0,
                record_index: 0,
            }],
        };
        let m = LedgerImportManifest {
            revision: "ledger-native-manifest-v1".into(),
            source_workspace_slug: "skk-from2024".into(),
            source_team_id: "T_SYN_A".into(),
            source_channel_id: "C073XQXCZU6".into(),
            batch: batch.clone(),
            units: vec![unit],
            admitted_manifest_sha256: String::new(),
        };
        let bytes = serde_json::to_vec(&m).unwrap();
        let p = LedgerManifestPin {
            manifest_file_sha256: hex(&bytes),
            source_manifest_sha256: batch.manifest_sha256,
            source_team_id: "T_SYN_A".into(),
            workspace_id: batch.workspace_id,
            channel_id: batch.channel_id,
            database_target_sha256: batch.database_target_sha256,
            mapping_revision: batch.mapping_revision,
            mapping_evidence_sha256: batch.mapping_evidence_sha256,
            approved_source_sha256: BTreeSet::from(["a".repeat(64)]),
        };
        (bytes, p)
    }
    fn hex(bytes: &[u8]) -> String {
        Sha256::digest(bytes)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect()
    }
    fn change(bytes: &[u8], pin: &mut LedgerManifestPin, f: impl FnOnce(&mut Value)) -> Vec<u8> {
        let mut v: Value = serde_json::from_slice(bytes).unwrap();
        f(&mut v);
        let b = serde_json::to_vec(&v).unwrap();
        pin.manifest_file_sha256 = hex(&b);
        b
    }
    #[test]
    fn immutable_manifest_and_later_batch_keep_original_identity() {
        let (b, mut p) = fixture();
        let m = LedgerImportManifest::parse_pinned(&b, &p).unwrap();
        assert_eq!(m.units()[0].observations[0].original_ordinal, 0);
        let later = change(&b, &mut p, |v| {
            v["batch"]["batch_id"] = serde_json::json!(Uuid::from_u128(11));
            v["batch"]["manifest_batch_id"] = serde_json::json!("synthetic-added-2");
        });
        let l = LedgerImportManifest::parse_pinned(&later, &p).unwrap();
        assert_ne!(m.batch().batch_id, l.batch().batch_id);
        assert_eq!(m.units()[0].observations, l.units()[0].observations);
        assert!(m.validate_pin(&p).is_err());
    }
    #[test]
    fn altered_bytes_unapproved_source_and_wrong_mapping_rejected() {
        let (mut b, mut p) = fixture();
        b.push(b' ');
        assert!(LedgerImportManifest::parse_pinned(&b, &p).is_err());
        let (b, _) = fixture();
        p.approved_source_sha256.clear();
        assert!(LedgerImportManifest::parse_pinned(&b, &p).is_err());
        let (b, mut p) = fixture();
        p.mapping_revision = "mapping-v2".into();
        assert!(LedgerImportManifest::parse_pinned(&b, &p).is_err());
    }
    #[test]
    fn different_channel_unknown_fields_and_converter_rejected() {
        for variant in 0..3 {
            let (b, mut p) = fixture();
            let b = change(&b, &mut p, |v| match variant {
                0 => v["source_channel_id"] = serde_json::json!("C_OTHER"),
                1 => v["body"] = serde_json::json!("synthetic"),
                _ => v["batch"]["converter_revision"] = serde_json::json!("converter-v1"),
            });
            assert!(LedgerImportManifest::parse_pinned(&b, &p).is_err());
        }
    }
    #[test]
    fn repeated_original_coordinate_and_inconsistent_counts_rejected() {
        for variant in 0..3 {
            let (b, mut p) = fixture();
            let b = change(&b, &mut p, |v| match variant {
                0 => {
                    let mut u = v["units"][0].clone();
                    u["unit_id"] = serde_json::json!(Uuid::from_u128(5));
                    u["unit_index"] = serde_json::json!(2);
                    v["units"].as_array_mut().unwrap().push(u);
                    v["batch"]["unit_count"] = serde_json::json!(2);
                    v["batch"]["observation_count"] = serde_json::json!(2);
                }
                1 => v["batch"]["observation_count"] = serde_json::json!(2),
                _ => v["units"][0]["observations"][0]["original_ordinal"] = serde_json::json!(42),
            });
            assert!(LedgerImportManifest::parse_pinned(&b, &p).is_err());
        }
    }
    #[test]
    fn oversized_manifest_rejected_before_deserialization() {
        let (_, p) = fixture();
        assert!(
            LedgerImportManifest::parse_pinned(&vec![b' '; MAX_MANIFEST_BYTES + 1], &p).is_err()
        );
    }
    #[test]
    fn direct_deserialize_cannot_bypass_pinned_admission() {
        let (bytes, mut pin) = fixture();
        let manifest: LedgerImportManifest = serde_json::from_slice(&bytes).unwrap();
        assert!(manifest.validate_pin(&pin).is_err());
        pin.manifest_file_sha256.clear();
        assert!(manifest.validate_pin(&pin).is_err());
    }
}
