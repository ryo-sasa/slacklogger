//! Authoritative DB receipts and a rebuildable metadata-only file projection.
//! This is an operator ingestion interface, not an authenticated reader API.
use super::*;
use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone, Debug, Serialize, Deserialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct LedgerBatch {
    pub batch_id: Uuid,
    pub manifest_sha256: String,
    pub manifest_batch_id: String,
    pub database_target_sha256: String,
    pub workspace_id: Uuid,
    pub channel_id: Uuid,
    pub parser_revision: String,
    pub converter_revision: Option<String>,
    pub mapping_revision: String,
    pub mapping_evidence_sha256: String,
    pub unit_count: i64,
    pub observation_count: i64,
}
#[derive(Clone, Debug, Serialize, Deserialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct LedgerObservation {
    pub observation_id: String,
    /// Hash of exact original coordinates in the external immutable manifest.
    pub coordinate_sha256: String,
    /// Ordinal in original file/workbook, never a filtered chunk ordinal.
    pub original_ordinal: u64,
    pub record_index: u64,
}
#[derive(Clone, Debug, Serialize, Deserialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct LedgerUnit {
    pub unit_id: Uuid,
    pub unit_index: i64,
    pub original_source_sha256: String,
    pub observations: Vec<LedgerObservation>,
}
/// Contains typed bodies; intentionally no Debug or Serialize implementation.
// `Conversion` is re-exported from archive-adapters (lib.rs) and matched by
// its tests and import_batch_plan. Boxing it would change the public variant
// type for every consumer, so the size difference is accepted instead.
#[allow(clippy::large_enum_variant)]
pub enum LedgerPreparedPage {
    Native {
        page: IngestPage,
        metadata: ImportPageMetadata,
        scope: ImportScope,
        source_state: ImportSourcePageState,
    },
    Conversion(archive_sources::PreparedLegacyImport),
}
#[derive(Clone, Debug, Serialize, Deserialize, Eq, PartialEq)]
pub struct LedgerReceipt {
    pub attempt_id: Uuid,
    pub batch_id: Uuid,
    pub unit_id: Uuid,
    pub report_id: Uuid,
    pub checkpoint_key: String,
    pub source_sha256: String,
    pub normalized_page_sha256: String,
    pub records: Vec<LedgerRecordReceipt>,
    pub ingest: IngestReport,
    /// A receipted partial file is not complete original-source coverage.
    pub complete: bool,
}
#[derive(Clone, Debug, Serialize, Deserialize, Eq, PartialEq)]
pub struct LedgerRecordReceipt {
    pub observation_id: String,
    pub coordinate_sha256: String,
    pub original_ordinal: u64,
    pub record_index: u64,
    pub event_id: Option<String>,
    pub normalized_event_sha256: Option<String>,
    pub status: String,
    pub store_outcome: Option<ApplyOutcome>,
    pub reason: Option<String>,
}
#[derive(Clone, Copy, Debug, Serialize, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum LedgerFailureReason {
    PreflightRejected,
    StoreRejected,
    CommitOutcomeUnknown,
    InterruptedBeforeCommit,
}
#[derive(Clone, Copy, Debug, Serialize, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum LedgerFailureDetail {
    InputTooLarge,
    RecordLimitExceeded,
    SourceRejected,
    ParserRejected,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LedgerProjection {
    pub batch: LedgerBatch,
    pub units: Vec<LedgerUnit>,
    pub attempts: Vec<Value>,
    pub receipts: Vec<LedgerReceipt>,
    pub scanned_through: i64,
    pub db_receipted_through: i64,
}
fn invalid() -> ArchiveError {
    ArchiveError::InvalidInput("invalid_ledger_identity")
}
fn digest(value: &impl Serialize) -> Result<String, ArchiveError> {
    let bytes = serde_json::to_vec(value).map_err(|_| ArchiveError::Internal)?;
    Ok(Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect())
}
fn hash_ok(v: &str) -> bool {
    v.len() == 64
        && v.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}
fn revision_ok(v: &str) -> bool {
    !v.is_empty()
        && v.len() <= 128
        && v.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
}
impl LedgerBatch {
    pub fn validate(&self) -> Result<(), ArchiveError> {
        if self.batch_id.is_nil()
            || self.workspace_id.is_nil()
            || self.channel_id.is_nil()
            || !(1..=1_000_000).contains(&self.unit_count)
            || !(0..=1_000_000_000).contains(&self.observation_count)
            || ![
                &self.manifest_sha256,
                &self.database_target_sha256,
                &self.mapping_evidence_sha256,
            ]
            .into_iter()
            .all(|v| hash_ok(v))
            || !revision_ok(&self.manifest_batch_id)
            || !revision_ok(&self.parser_revision)
            || !revision_ok(&self.mapping_revision)
            || self
                .converter_revision
                .as_deref()
                .is_some_and(|v| !revision_ok(v))
        {
            return Err(invalid());
        }
        Ok(())
    }
}
impl LedgerUnit {
    pub fn validate(&self, batch: &LedgerBatch) -> Result<(), ArchiveError> {
        batch.validate()?;
        let mut ids = BTreeSet::new();
        let mut ordinals = BTreeSet::new();
        if self.unit_id.is_nil()
            || !(1..=batch.unit_count).contains(&self.unit_index)
            || !hash_ok(&self.original_source_sha256)
            || self.observations.len() > MAX_INGEST_EVENTS
        {
            return Err(invalid());
        }
        for (index, row) in self.observations.iter().enumerate() {
            if row.record_index != index as u64
                || !hash_ok(&row.observation_id)
                || !hash_ok(&row.coordinate_sha256)
                || !ids.insert(&row.observation_id)
                || !ordinals.insert(row.original_ordinal)
                || i64::try_from(row.original_ordinal).is_err()
            {
                return Err(invalid());
            }
        }
        Ok(())
    }
}
impl LedgerPreparedPage {
    fn parts(
        &self,
    ) -> (
        &IngestPage,
        &ImportPageMetadata,
        &ImportScope,
        &ImportSourcePageState,
    ) {
        match self {
            Self::Native {
                page,
                metadata,
                scope,
                source_state,
            } => (page, metadata, scope, source_state),
            Self::Conversion(p) => (&p.page, &p.metadata, &p.scope, &p.source_state),
        }
    }
    fn validate(&self, batch: &LedgerBatch, unit: &LedgerUnit) -> Result<(), ArchiveError> {
        unit.validate(batch)?;
        let (page, metadata, scope, source_state) = self.parts();
        validate_ingest_page_input(page, Some(metadata))?;
        scope.validate()?;
        if page.workspace_id != batch.workspace_id
            || page.channel_id != batch.channel_id
            || metadata.parser_revision != batch.parser_revision
            || page.checkpoint_key != scope.scope_key
            || metadata.records_seen != unit.observations.len() as u64
            || page.next_cursor.is_some()
            || !source_state.enumeration_complete
        {
            return Err(invalid());
        }
        match self {
            Self::Native { .. } => {
                reject_missing_conversion(page, Some(metadata))?;
                if batch.converter_revision.is_some()
                    || scope.request_kind != "offline_file"
                    || !scope.scope_key.starts_with("offline-file-v1-")
                    || metadata.source_file_sha256 != unit.original_source_sha256
                    || source_state.source_limited
                    || source_state.source_cursor.is_some()
                    || unit
                        .observations
                        .iter()
                        .any(|r| r.original_ordinal != r.record_index)
                {
                    return Err(invalid());
                }
            }
            Self::Conversion(p) => {
                validate_prepared_conversion(p)?;
                if batch.converter_revision.as_deref()
                    != Some(p.conversion.converter_revision.as_str())
                    || p.conversion.original_source_sha256 != unit.original_source_sha256
                    || p.conversion
                        .rows
                        .iter()
                        .zip(&unit.observations)
                        .any(|(r, o)| r.row_ordinal != o.original_ordinal)
                    || p.conversion.rows.len() != unit.observations.len()
                {
                    return Err(invalid());
                }
            }
        }
        Ok(())
    }
    fn identity(&self) -> Result<String, ArchiveError> {
        let (page, metadata, scope, source_state) = self.parts();
        // No body in the ledger. Exact event hashes bind event ID/version/body.
        let hashes: Vec<_> = page.events.iter().map(IngestEvent::stable_hash).collect();
        let conversion = match self {
            Self::Conversion(p) => Some(p.conversion.immutable_sha256()?),
            _ => None,
        };
        let mut facts = serde_json::to_value(metadata).map_err(|_| ArchiveError::Internal)?;
        let object = facts.as_object_mut().ok_or(ArchiveError::Internal)?;
        object.remove("source_name");
        object.remove("observed_at");
        digest(&(hashes, facts, scope, source_state, conversion))
    }
}

async fn lock_attempt(tx: &mut Transaction<'_, Postgres>, id: Uuid) -> Result<(), ArchiveError> {
    // Ledger-only advisory fence works with append-only table privileges.
    let key = i64::from_be_bytes(
        id.as_bytes()[..8]
            .try_into()
            .map_err(|_| ArchiveError::Internal)?,
    );
    sqlx::query("SELECT pg_advisory_xact_lock(1818584929,$1)")
        .bind((key ^ (key >> 32)) as i32)
        .execute(&mut **tx)
        .await
        .map_err(map_db_error)?;
    sqlx::query("SELECT attempt_id FROM ingestion_ledger_attempts WHERE attempt_id=$1")
        .bind(id)
        .fetch_optional(&mut **tx)
        .await
        .map_err(map_db_error)?
        .ok_or_else(invalid)?;
    Ok(())
}
async fn load_receipt_tx(
    tx: &mut Transaction<'_, Postgres>,
    id: Uuid,
) -> Result<Option<LedgerReceipt>, ArchiveError> {
    let value: Option<Value> =
        sqlx::query_scalar("SELECT receipt FROM ingestion_ledger_receipts WHERE attempt_id=$1")
            .bind(id)
            .fetch_optional(&mut **tx)
            .await
            .map_err(map_db_error)?;
    value
        .map(|v| serde_json::from_value(v).map_err(|_| ArchiveError::Internal))
        .transpose()
}

/// The operator-owned admission row is deliberately separate from generic
/// ingestion. `ordinary_public` includes the nonprivate/nonshared/non-DM proof;
/// `collector_member` is current bot membership, never a viewer grant. Only a
/// target in the independently pinned frozen collection plan can reach here.
/// The owner must REVOKE ALL inherited/default app grants, then grant SELECT
/// and UPDATE(lock_guard) (an inert constrained column) on this new table:
/// PostgreSQL row locking needs UPDATE privilege,
/// but the app must not gain UPDATE on authority/evidence columns.
async fn validate_public_import_tx(
    tx: &mut Transaction<'_, Postgres>,
    batch: &LedgerBatch,
    prepared: &LedgerPreparedPage,
    admission: &PublicImportAdmission,
) -> Result<(), ArchiveError> {
    admission.validate_batch(batch)?;
    let target = admission.target();
    let (_, _, scope, _) = prepared.parts();
    if !matches!(prepared, LedgerPreparedPage::Native { .. })
        || scope.team_id != target.slack_team_id
        || scope.source_channel_id != target.slack_channel_id
    {
        return Err(invalid());
    }
    let database_identity: Uuid = sqlx::query_scalar(
        "SELECT identity_id FROM ingestion_ledger_database_identity WHERE singleton",
    )
    .fetch_one(&mut **tx)
    .await
    .map_err(map_db_error)?;
    let collection = admission.collection_plan().plan();
    if database_identity != collection.database_identity
        || digest(&("slacklogger.ledger.database.v1", database_identity))?
            != collection.db_logical_hash
    {
        return Err(invalid());
    }
    // Fail closed if inherited/default grants accidentally turn this reader
    // into its own authority issuer. The owner uses a different administration
    // path; it must not run the public import commit API as that privileged role.
    let reader_only: bool = sqlx::query_scalar(
        "SELECT NOT has_table_privilege(current_user,'public.public_collection_target_admissions','INSERT')
          AND NOT has_table_privilege(current_user,'public.public_collection_target_admissions','DELETE')
          AND NOT has_table_privilege(current_user,'public.public_collection_target_admissions','TRUNCATE')
          AND NOT EXISTS(SELECT 1 FROM pg_attribute a
            WHERE a.attrelid='public.public_collection_target_admissions'::regclass
               AND a.attnum>0 AND NOT a.attisdropped
               AND (has_column_privilege(current_user,a.attrelid,a.attname,'INSERT')
                 OR (a.attname<>'lock_guard'
                   AND has_column_privilege(current_user,a.attrelid,a.attname,'UPDATE'))))",
    ).fetch_one(&mut **tx).await.map_err(map_db_error)?;
    if !reader_only {
        return Err(ArchiveError::Forbidden);
    }
    // Lock the metadata as part of THIS receipt transaction. An owner changing
    // channel kind, target scope or membership evidence cannot race the ingest.
    let allowed: Option<Uuid> = sqlx::query_scalar(
        "SELECT c.id FROM workspaces w
         JOIN channels c ON c.workspace_id=w.id AND c.id=$2
         JOIN collection_targets ct ON ct.workspace_id=w.id AND ct.channel_id=c.id
         JOIN public_collection_target_admissions a ON a.workspace_id=w.id AND a.channel_id=c.id
         WHERE w.id=$1 AND w.slack_team_id=$3 AND w.state='enabled'
           AND c.slack_channel_id=$4 AND c.kind='public' AND a.channel_kind='public'
           AND NOT c.archived AND c.collected
           AND ct.enabled AND ct.approved_scope='messages' AND ct.checked_at IS NOT NULL
           AND ct.checked_at<=clock_timestamp()
            AND a.slack_team_id=$3 AND a.slack_channel_id=$4 AND a.mapping_evidence_hash=$5
            AND a.collection_plan_sha256=$6
           AND a.ordinary_public AND a.collector_member AND a.checked_at<=clock_timestamp()
           AND a.fresh_until>clock_timestamp() AND a.fresh_until>a.checked_at
         FOR SHARE OF w,c,ct,a",
    )
    .bind(target.workspace_id)
    .bind(target.channel_id)
    .bind(&target.slack_team_id)
    .bind(&target.slack_channel_id)
    .bind(&target.mapping_evidence_hash)
    .bind(admission.collection_plan().sha256())
    .fetch_optional(&mut **tx)
    .await
    .map_err(map_db_error)?;
    if allowed != Some(target.channel_id) {
        return Err(ArchiveError::Forbidden);
    }
    public_import_still_fresh_tx(tx, admission).await
}

async fn public_import_still_fresh_tx(
    tx: &mut Transaction<'_, Postgres>,
    admission: &PublicImportAdmission,
) -> Result<(), ArchiveError> {
    // Re-evaluate the clock AFTER any row-lock wait and again after ingestion.
    // Authority rows remain locked; only the passage of time can expire them.
    let fresh: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM public_collection_target_admissions
         WHERE workspace_id=$1 AND channel_id=$2 AND collection_plan_sha256=$3
           AND channel_kind='public' AND fresh_until>clock_timestamp())",
    )
    .bind(admission.target().workspace_id)
    .bind(admission.target().channel_id)
    .bind(admission.collection_plan().sha256())
    .fetch_one(&mut **tx)
    .await
    .map_err(map_db_error)?;
    if !fresh {
        return Err(ArchiveError::Forbidden);
    }
    Ok(())
}
async fn refresh_checkpoint(
    tx: &mut Transaction<'_, Postgres>,
    batch_id: Uuid,
) -> Result<(), ArchiveError> {
    // Serialize projection refreshes for concurrent units of this batch.
    let key = i32::from_be_bytes(
        batch_id.as_bytes()[..4]
            .try_into()
            .map_err(|_| ArchiveError::Internal)?,
    );
    sqlx::query("SELECT pg_advisory_xact_lock(1818584930,$1)")
        .bind(key)
        .execute(&mut **tx)
        .await
        .map_err(map_db_error)?;
    sqlx::query("SELECT batch_id FROM ingestion_ledger_batches WHERE batch_id=$1")
        .bind(batch_id)
        .fetch_one(&mut **tx)
        .await
        .map_err(map_db_error)?;
    sqlx::query("INSERT INTO ingestion_ledger_checkpoints(batch_id,scanned_through,db_receipted_through)
      SELECT b.batch_id,
       COALESCE((SELECT min(i)-1 FROM generate_series(1,b.unit_count) i WHERE NOT EXISTS
        (SELECT 1 FROM ingestion_ledger_units u JOIN ingestion_ledger_attempts a USING(batch_id,unit_id)
         LEFT JOIN ingestion_ledger_receipts r USING(attempt_id) LEFT JOIN ingestion_ledger_failures f USING(attempt_id)
         WHERE u.batch_id=b.batch_id AND u.unit_index=i AND (r.attempt_id IS NOT NULL OR f.attempt_id IS NOT NULL))),b.unit_count),
       COALESCE((SELECT min(i)-1 FROM generate_series(1,b.unit_count) i WHERE NOT EXISTS
        (SELECT 1 FROM ingestion_ledger_units u JOIN ingestion_ledger_attempts a USING(batch_id,unit_id)
         JOIN ingestion_ledger_receipts r USING(attempt_id) WHERE u.batch_id=b.batch_id AND u.unit_index=i)),b.unit_count)
      FROM ingestion_ledger_batches b WHERE b.batch_id=$1
      ON CONFLICT(batch_id) DO UPDATE SET scanned_through=EXCLUDED.scanned_through,
       db_receipted_through=EXCLUDED.db_receipted_through,updated_at=now()")
        .bind(batch_id).execute(&mut **tx).await.map_err(map_db_error)?;
    Ok(())
}

impl PgStore {
    pub async fn ledger_database_target_sha256(&self) -> Result<String, ArchiveError> {
        let id: Uuid = sqlx::query_scalar(
            "SELECT identity_id FROM ingestion_ledger_database_identity WHERE singleton",
        )
        .fetch_one(self.pool())
        .await
        .map_err(map_db_error)?;
        digest(&("slacklogger.ledger.database.v1", id))
    }
    /// Record a planned attempt before work. Reuse the same UUID after an
    /// uncertain commit; retries after a proven terminal failure use a new UUID.
    /// `prepared_sha256` binds real parser output, not canonical source JSON.
    pub async fn begin_ledger_attempt(
        &self,
        batch: &LedgerBatch,
        unit: &LedgerUnit,
        attempt_id: Uuid,
        prepared_sha256: &str,
    ) -> Result<(), ArchiveError> {
        unit.validate(batch)?;
        if attempt_id.is_nil() || !hash_ok(prepared_sha256) {
            return Err(invalid());
        }
        if self.ledger_database_target_sha256().await? != batch.database_target_sha256 {
            return Err(invalid());
        }
        let mut tx = self.pool.begin().await.map_err(map_db_error)?;
        let key = i32::from_be_bytes(
            batch.batch_id.as_bytes()[..4]
                .try_into()
                .map_err(|_| ArchiveError::Internal)?,
        );
        sqlx::query("SELECT pg_advisory_xact_lock(1818584930,$1)")
            .bind(key)
            .execute(&mut *tx)
            .await
            .map_err(map_db_error)?;
        sqlx::query("INSERT INTO ingestion_ledger_batches(batch_id,manifest_sha256,spec_sha256,spec,workspace_id,channel_id,unit_count)
          VALUES($1,$2,$3,$4,$5,$6,$7) ON CONFLICT(batch_id) DO NOTHING")
            .bind(batch.batch_id).bind(&batch.manifest_sha256).bind(digest(batch)?)
            .bind(serde_json::to_value(batch).map_err(|_| ArchiveError::Internal)?)
            .bind(batch.workspace_id).bind(batch.channel_id).bind(batch.unit_count)
            .execute(&mut *tx).await.map_err(map_db_error)?;
        let stored: String = sqlx::query_scalar(
            "SELECT spec_sha256 FROM ingestion_ledger_batches WHERE batch_id=$1",
        )
        .bind(batch.batch_id)
        .fetch_one(&mut *tx)
        .await
        .map_err(map_db_error)?;
        if stored != digest(batch)? {
            return Err(invalid());
        }
        sqlx::query(
            "INSERT INTO ingestion_ledger_units(batch_id,unit_id,unit_index,spec_sha256,spec)
          VALUES($1,$2,$3,$4,$5) ON CONFLICT DO NOTHING",
        )
        .bind(batch.batch_id)
        .bind(unit.unit_id)
        .bind(unit.unit_index)
        .bind(digest(unit)?)
        .bind(serde_json::to_value(unit).map_err(|_| ArchiveError::Internal)?)
        .execute(&mut *tx)
        .await
        .map_err(map_db_error)?;
        let stored: Option<String> = sqlx::query_scalar(
            "SELECT spec_sha256 FROM ingestion_ledger_units WHERE batch_id=$1 AND unit_id=$2",
        )
        .bind(batch.batch_id)
        .bind(unit.unit_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(map_db_error)?;
        if stored.as_deref() != Some(digest(unit)?.as_str()) {
            return Err(invalid());
        }
        for observation in &unit.observations {
            sqlx::query("INSERT INTO ingestion_ledger_observations(batch_id,observation_id,unit_id,identity_sha256)
              VALUES($1,$2,$3,$4) ON CONFLICT(batch_id,observation_id) DO NOTHING")
                .bind(batch.batch_id).bind(&observation.observation_id).bind(unit.unit_id)
                .bind(digest(&(unit.original_source_sha256.as_str(),observation.coordinate_sha256.as_str(),observation.original_ordinal))?)
                .execute(&mut *tx).await.map_err(map_db_error)?;
            let row=sqlx::query("SELECT unit_id,identity_sha256 FROM ingestion_ledger_observations WHERE batch_id=$1 AND observation_id=$2")
                .bind(batch.batch_id).bind(&observation.observation_id).fetch_one(&mut *tx).await.map_err(map_db_error)?;
            if row.try_get::<Uuid, _>("unit_id").map_err(map_db_error)? != unit.unit_id
                || row
                    .try_get::<String, _>("identity_sha256")
                    .map_err(map_db_error)?
                    != digest(&(
                        unit.original_source_sha256.as_str(),
                        observation.coordinate_sha256.as_str(),
                        observation.original_ordinal,
                    ))?
            {
                return Err(invalid());
            }
        }
        let registered: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM ingestion_ledger_observations WHERE batch_id=$1",
        )
        .bind(batch.batch_id)
        .fetch_one(&mut *tx)
        .await
        .map_err(map_db_error)?;
        if registered > batch.observation_count {
            return Err(invalid());
        }
        sqlx::query(
            "INSERT INTO ingestion_ledger_attempts(attempt_id,batch_id,unit_id,prepared_sha256)
          VALUES($1,$2,$3,$4) ON CONFLICT(attempt_id) DO NOTHING",
        )
        .bind(attempt_id)
        .bind(batch.batch_id)
        .bind(unit.unit_id)
        .bind(prepared_sha256)
        .execute(&mut *tx)
        .await
        .map_err(map_db_error)?;
        let stored = sqlx::query("SELECT batch_id,unit_id,prepared_sha256 FROM ingestion_ledger_attempts WHERE attempt_id=$1")
            .bind(attempt_id).fetch_one(&mut *tx).await.map_err(map_db_error)?;
        if stored
            .try_get::<Uuid, _>("batch_id")
            .map_err(map_db_error)?
            != batch.batch_id
            || stored.try_get::<Uuid, _>("unit_id").map_err(map_db_error)? != unit.unit_id
            || stored
                .try_get::<String, _>("prepared_sha256")
                .map_err(map_db_error)?
                != prepared_sha256
        {
            return Err(invalid());
        }
        tx.commit().await.map_err(map_db_error)
    }

    /// Events, inbox, report, conversion lineage, checkpoint, per-observation
    /// outcomes and this receipt commit together. Nothing is written to disk.
    /// A connection error at COMMIT is unknown, never inferred success/failure.
    pub async fn commit_ledger_attempt(
        &self,
        batch: &LedgerBatch,
        unit: &LedgerUnit,
        attempt_id: Uuid,
        prepared: LedgerPreparedPage,
    ) -> Result<LedgerReceipt, ArchiveError> {
        self.commit_ledger_attempt_for(batch, unit, attempt_id, prepared, None)
            .await
    }

    /// Explicit public-only entry; the generic/D0/fixed-v1 entry is not relaxed.
    /// Register the attempt with admission.prepared_sha256(&prepared), not the
    /// generic hash, so a retry cannot swap its approved collection plan.
    pub async fn commit_public_ledger_attempt(
        &self,
        batch: &LedgerBatch,
        unit: &LedgerUnit,
        attempt_id: Uuid,
        prepared: LedgerPreparedPage,
        admission: &PublicImportAdmission,
    ) -> Result<LedgerReceipt, ArchiveError> {
        admission.validate_batch(batch)?;
        self.commit_ledger_attempt_for(batch, unit, attempt_id, prepared, Some(admission))
            .await
    }

    async fn commit_ledger_attempt_for(
        &self,
        batch: &LedgerBatch,
        unit: &LedgerUnit,
        attempt_id: Uuid,
        prepared: LedgerPreparedPage,
        admission: Option<&PublicImportAdmission>,
    ) -> Result<LedgerReceipt, ArchiveError> {
        prepared.validate(batch, unit)?;
        let fingerprint = match admission {
            Some(admission) => admission.prepared_sha256(&prepared)?,
            None => prepared.identity()?,
        };
        let mut tx = self.pool.begin().await.map_err(map_db_error)?;
        lock_attempt(&mut tx, attempt_id).await?;
        let row = sqlx::query("SELECT a.batch_id,a.unit_id,a.prepared_sha256,b.spec_sha256 AS batch_sha,u.spec_sha256 AS unit_sha
          FROM ingestion_ledger_attempts a JOIN ingestion_ledger_batches b USING(batch_id)
          JOIN ingestion_ledger_units u USING(batch_id,unit_id) WHERE attempt_id=$1")
            .bind(attempt_id).fetch_one(&mut *tx).await.map_err(map_db_error)?;
        if row.try_get::<Uuid, _>("batch_id").map_err(map_db_error)? != batch.batch_id
            || row.try_get::<Uuid, _>("unit_id").map_err(map_db_error)? != unit.unit_id
            || row
                .try_get::<String, _>("prepared_sha256")
                .map_err(map_db_error)?
                != fingerprint
            || row
                .try_get::<String, _>("batch_sha")
                .map_err(map_db_error)?
                != digest(batch)?
            || row.try_get::<String, _>("unit_sha").map_err(map_db_error)? != digest(unit)?
        {
            return Err(invalid());
        }
        if let Some(receipt) = load_receipt_tx(&mut tx, attempt_id).await? {
            tx.commit().await.map_err(map_db_error)?;
            return Ok(receipt); // Crash-after-commit recovery, no new ingest.
        }
        let failed: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM ingestion_ledger_failures WHERE attempt_id=$1)",
        )
        .bind(attempt_id)
        .fetch_one(&mut *tx)
        .await
        .map_err(map_db_error)?;
        if failed {
            return Err(ArchiveError::Conflict);
        }
        if let Some(admission) = admission {
            validate_public_import_tx(&mut tx, batch, &prepared, admission).await?;
        }
        let (ingest, outcomes) = match &prepared {
            LedgerPreparedPage::Native {
                page,
                metadata,
                scope,
                source_state,
            } => {
                ingest_page_outcomes_tx(
                    &mut tx,
                    page,
                    Some(metadata),
                    Some(scope),
                    source_state.clone(),
                    None,
                    self.deletion_enforced(),
                )
                .await?
            }
            LedgerPreparedPage::Conversion(p) => {
                ingest_prepared_conversion_tx(
                    &mut tx,
                    p,
                    validate_prepared_conversion(p)?,
                    self.deletion_enforced(),
                )
                .await?
            }
        };
        let (page, metadata, _, _) = prepared.parts();
        let report_id = conversion_report_id(&mut tx, metadata)
            .await?
            .ok_or(ArchiveError::Internal)?;
        let records = record_receipts(unit, page, metadata, &outcomes)?;
        let receipt = LedgerReceipt {
            attempt_id,
            batch_id: batch.batch_id,
            unit_id: unit.unit_id,
            report_id,
            checkpoint_key: page.checkpoint_key.clone(),
            source_sha256: unit.original_source_sha256.clone(),
            normalized_page_sha256: fingerprint,
            records,
            complete: metadata.complete && ingest.uncertain == 0,
            ingest,
        };
        if let Some(admission) = admission {
            public_import_still_fresh_tx(&mut tx, admission).await?;
        }
        sqlx::query("INSERT INTO ingestion_ledger_receipts(attempt_id,report_id,checkpoint_key,receipt) VALUES($1,$2,$3,$4)")
            .bind(attempt_id).bind(report_id).bind(&receipt.checkpoint_key)
            .bind(serde_json::to_value(&receipt).map_err(|_| ArchiveError::Internal)?)
            .execute(&mut *tx).await.map_err(map_db_error)?;
        refresh_checkpoint(&mut tx, batch.batch_id).await?;
        tx.commit().await.map_err(map_db_error)?;
        Ok(receipt)
    }

    /// Reconcile first under the same attempt fence. Existing receipt wins;
    /// a proven failed/interrupted attempt is append-only and cannot commit
    /// later. An in-flight commit must finish before this fence is acquired.
    pub async fn fail_or_reconcile_ledger_attempt(
        &self,
        attempt_id: Uuid,
        reason: LedgerFailureReason,
    ) -> Result<Option<LedgerReceipt>, ArchiveError> {
        self.fail_or_reconcile_ledger_attempt_detailed(attempt_id, reason, None)
            .await
    }

    pub async fn fail_or_reconcile_ledger_attempt_detailed(
        &self,
        attempt_id: Uuid,
        reason: LedgerFailureReason,
        detail: Option<LedgerFailureDetail>,
    ) -> Result<Option<LedgerReceipt>, ArchiveError> {
        let mut tx = self.pool.begin().await.map_err(map_db_error)?;
        lock_attempt(&mut tx, attempt_id).await?;
        if let Some(receipt) = load_receipt_tx(&mut tx, attempt_id).await? {
            tx.commit().await.map_err(map_db_error)?;
            return Ok(Some(receipt));
        }
        let batch_id: Uuid = sqlx::query_scalar(
            "SELECT batch_id FROM ingestion_ledger_attempts WHERE attempt_id=$1",
        )
        .bind(attempt_id)
        .fetch_one(&mut *tx)
        .await
        .map_err(map_db_error)?;
        let reason = serde_json::to_value(reason).map_err(|_| ArchiveError::Internal)?;
        sqlx::query("INSERT INTO ingestion_ledger_failures(attempt_id,reason,detail_code) VALUES($1,$2,$3) ON CONFLICT(attempt_id) DO NOTHING")
            .bind(attempt_id).bind(reason.as_str().ok_or(ArchiveError::Internal)?)
            .bind(detail.map(|d|serde_json::to_value(d).map_err(|_|ArchiveError::Internal)).transpose()?.and_then(|v|v.as_str().map(str::to_owned)))
            .execute(&mut *tx).await.map_err(map_db_error)?;
        refresh_checkpoint(&mut tx, batch_id).await?;
        tx.commit().await.map_err(map_db_error)?;
        Ok(None)
    }

    /// Consistent DB snapshot. File failures do not affect DB outcome; export
    /// again after a crash instead of trusting a JSONL append or local marker.
    pub async fn ledger_projection(
        &self,
        batch_id: Uuid,
    ) -> Result<LedgerProjection, ArchiveError> {
        let mut tx = self.pool.begin().await.map_err(map_db_error)?;
        sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ, READ ONLY")
            .execute(&mut *tx)
            .await
            .map_err(map_db_error)?;
        let batch: Value =
            sqlx::query_scalar("SELECT spec FROM ingestion_ledger_batches WHERE batch_id=$1")
                .bind(batch_id)
                .fetch_one(&mut *tx)
                .await
                .map_err(map_db_error)?;
        let units: Vec<Value> = sqlx::query_scalar(
            "SELECT spec FROM ingestion_ledger_units WHERE batch_id=$1 ORDER BY unit_index",
        )
        .bind(batch_id)
        .fetch_all(&mut *tx)
        .await
        .map_err(map_db_error)?;
        let attempts: Vec<Value> = sqlx::query_scalar(
            "SELECT jsonb_build_object('attempt_id',a.attempt_id,'unit_id',a.unit_id,
            'started_at',a.started_at,'attempt_order',a.attempt_order,'prepared_sha256',a.prepared_sha256,'receipt_id',r.attempt_id,
            'finished_at',COALESCE(r.recorded_at,f.recorded_at),'failure_reason',f.reason,'failure_detail',f.detail_code)
            FROM ingestion_ledger_attempts a LEFT JOIN ingestion_ledger_receipts r USING(attempt_id)
            LEFT JOIN ingestion_ledger_failures f USING(attempt_id)
            WHERE a.batch_id=$1 ORDER BY a.attempt_order",
        )
        .bind(batch_id)
        .fetch_all(&mut *tx)
        .await
        .map_err(map_db_error)?;
        let receipts: Vec<Value> = sqlx::query_scalar("SELECT r.receipt FROM ingestion_ledger_receipts r
            JOIN ingestion_ledger_attempts a USING(attempt_id) WHERE a.batch_id=$1 ORDER BY a.attempt_order")
            .bind(batch_id).fetch_all(&mut *tx).await.map_err(map_db_error)?;
        let row = sqlx::query("SELECT scanned_through,db_receipted_through FROM ingestion_ledger_checkpoints WHERE batch_id=$1")
            .bind(batch_id).fetch_optional(&mut *tx).await.map_err(map_db_error)?;
        let (scanned_through, db_receipted_through) = match row {
            Some(r) => (
                r.try_get("scanned_through").map_err(map_db_error)?,
                r.try_get("db_receipted_through").map_err(map_db_error)?,
            ),
            None => (0, 0),
        };
        let parse = |v| serde_json::from_value(v).map_err(|_| ArchiveError::Internal);
        let result = LedgerProjection {
            batch: parse(batch)?,
            units: units
                .into_iter()
                .map(|v| serde_json::from_value(v).map_err(|_| ArchiveError::Internal))
                .collect::<Result<_, _>>()?,
            attempts,
            receipts: receipts
                .into_iter()
                .map(|v| serde_json::from_value(v).map_err(|_| ArchiveError::Internal))
                .collect::<Result<_, _>>()?,
            scanned_through,
            db_receipted_through,
        };
        tx.commit().await.map_err(map_db_error)?;
        Ok(result)
    }
}

impl LedgerPreparedPage {
    pub fn prepared_sha256(&self) -> Result<String, ArchiveError> {
        self.identity()
    }
}
fn record_receipts(
    unit: &LedgerUnit,
    page: &IngestPage,
    metadata: &ImportPageMetadata,
    outcomes: &[ApplyOutcome],
) -> Result<Vec<LedgerRecordReceipt>, ArchiveError> {
    if outcomes.len() != page.events.len() {
        return Err(invalid());
    }
    let held: BTreeMap<_, _> = metadata
        .held_records
        .iter()
        .map(|h| (h.record_index, h))
        .collect();
    let mut events = page.events.iter().zip(outcomes);
    let mut records = Vec::with_capacity(unit.observations.len());
    for observation in &unit.observations {
        let (event_id, normalized_event_sha256, status, store_outcome, reason) =
            if let Some(held) = held.get(&observation.record_index) {
                (
                    held.event_id.clone(),
                    None,
                    "held",
                    None,
                    Some(held.reason.clone()),
                )
            } else {
                let (event, outcome) = events.next().ok_or_else(invalid)?;
                let (status, reason) = match outcome {
                    ApplyOutcome::Duplicate => ("duplicate_skip", None),
                    ApplyOutcome::Uncertain => ("held", Some("version_conflict".into())),
                    _ => ("success", None),
                };
                (
                    Some(event.event_id.clone()),
                    Some(event.stable_hash()),
                    status,
                    Some(*outcome),
                    reason,
                )
            };
        records.push(LedgerRecordReceipt {
            observation_id: observation.observation_id.clone(),
            coordinate_sha256: observation.coordinate_sha256.clone(),
            original_ordinal: observation.original_ordinal,
            record_index: observation.record_index,
            event_id,
            normalized_event_sha256,
            status: status.into(),
            store_outcome,
            reason,
        });
    }
    if events.next().is_some() {
        return Err(invalid());
    }
    Ok(records)
}

#[derive(Clone, Debug, Serialize, Deserialize, Eq, PartialEq)]
pub struct LedgerCurrentObservation {
    pub observation_id: String,
    pub unit_id: Uuid,
    pub attempt_id: Option<Uuid>,
    pub status: String,
    pub reason: Option<String>,
}

/// Latest-attempt accounting, not the sum of historical successes. In
/// particular a body with an unresolved attachment is receipted_partial even
/// when every record status is success/duplicate_skip.
#[derive(Clone, Debug, Serialize, Deserialize, Default, PartialEq, Eq)]
pub struct LedgerBatchSummary {
    pub observations: u64,
    pub success: u64,
    pub duplicate_skip: u64,
    pub held: u64,
    pub failed: u64,
    pub planned: u64,
    pub unprocessed: u64,
    pub unregistered: u64,
    pub receipted_complete_units: u64,
    pub receipted_partial_units: u64,
    pub failed_units: u64,
    pub planned_units: u64,
    pub unprocessed_units: u64,
    pub complete: bool,
}

impl LedgerProjection {
    pub fn latest_receipt_summary(&self) -> Result<LedgerBatchSummary, ArchiveError> {
        self.batch.validate()?;
        if self.scanned_through < 0
            || self.scanned_through > self.batch.unit_count
            || self.db_receipted_through < 0
            || self.db_receipted_through > self.scanned_through
        {
            return Err(invalid());
        }
        let mut unit_ids = BTreeSet::new();
        let mut unit_indices = BTreeSet::new();
        let mut observation_ids = BTreeSet::new();
        for unit in &self.units {
            unit.validate(&self.batch)?;
            if !unit_ids.insert(unit.unit_id)
                || !unit_indices.insert(unit.unit_index)
                || unit
                    .observations
                    .iter()
                    .any(|o| !observation_ids.insert(&o.observation_id))
            {
                return Err(invalid());
            }
        }
        let mut latest: BTreeMap<Uuid, (i64, Uuid, bool)> = BTreeMap::new();
        let mut attempt_ids = BTreeSet::new();
        let mut attempt_facts = BTreeMap::new();
        let mut orders = BTreeSet::new();
        for attempt in &self.attempts {
            let id: Uuid =
                serde_json::from_value(attempt.get("attempt_id").cloned().ok_or_else(invalid)?)
                    .map_err(|_| invalid())?;
            let unit: Uuid =
                serde_json::from_value(attempt.get("unit_id").cloned().ok_or_else(invalid)?)
                    .map_err(|_| invalid())?;
            let order = attempt
                .get("attempt_order")
                .and_then(Value::as_i64)
                .ok_or_else(invalid)?;
            let failed = match attempt.get("failure_reason") {
                None | Some(Value::Null) => false,
                Some(Value::String(reason))
                    if [
                        "preflight_rejected",
                        "store_rejected",
                        "commit_outcome_unknown",
                        "interrupted_before_commit",
                    ]
                    .contains(&reason.as_str()) =>
                {
                    true
                }
                _ => return Err(invalid()),
            };
            if id.is_nil()
                || !unit_ids.contains(&unit)
                || order < 1
                || !attempt_ids.insert(id)
                || !orders.insert(order)
            {
                return Err(invalid());
            }
            if latest
                .get(&unit)
                .is_none_or(|(previous, _, _)| order > *previous)
            {
                latest.insert(unit, (order, id, failed));
            }
            attempt_facts.insert(id, (unit, failed));
        }
        let mut receipts = BTreeMap::new();
        for receipt in &self.receipts {
            if receipt.batch_id != self.batch.batch_id
                || !attempt_ids.contains(&receipt.attempt_id)
                || !unit_ids.contains(&receipt.unit_id)
                || receipts.insert(receipt.attempt_id, receipt).is_some()
            {
                return Err(invalid());
            }
            if attempt_facts.get(&receipt.attempt_id) != Some(&(receipt.unit_id, false)) {
                return Err(invalid());
            }
        }
        let mut summary = LedgerBatchSummary {
            observations: observation_ids.len() as u64,
            unregistered: u64::try_from(self.unregistered_observation_count()?)
                .map_err(|_| invalid())?,
            ..LedgerBatchSummary::default()
        };
        for unit in &self.units {
            let Some((_, attempt_id, failed)) = latest.get(&unit.unit_id) else {
                summary.unprocessed_units += 1;
                summary.unprocessed += unit.observations.len() as u64;
                continue;
            };
            if let Some(receipt) = receipts.get(attempt_id) {
                if *failed
                    || receipt.unit_id != unit.unit_id
                    || receipt.source_sha256 != unit.original_source_sha256
                    || receipt.records.len() != unit.observations.len()
                {
                    return Err(invalid());
                }
                let mut all_records_complete = true;
                let mut expected_ingest = IngestReport::default();
                for (row, original) in receipt.records.iter().zip(&unit.observations) {
                    if row.observation_id != original.observation_id
                        || row.coordinate_sha256 != original.coordinate_sha256
                        || row.original_ordinal != original.original_ordinal
                        || row.record_index != original.record_index
                    {
                        return Err(invalid());
                    }
                    match (row.status.as_str(), row.store_outcome) {
                        (
                            "success",
                            Some(
                                ApplyOutcome::Applied
                                | ApplyOutcome::Stale
                                | ApplyOutcome::Tombstoned,
                            ),
                        ) => summary.success += 1,
                        ("duplicate_skip", Some(ApplyOutcome::Duplicate)) => {
                            summary.duplicate_skip += 1
                        }
                        ("held", None | Some(ApplyOutcome::Uncertain)) => {
                            summary.held += 1;
                            all_records_complete = false;
                        }
                        _ => return Err(invalid()),
                    }
                    match row.store_outcome {
                        Some(ApplyOutcome::Applied) => expected_ingest.applied += 1,
                        Some(ApplyOutcome::Duplicate) => expected_ingest.duplicate += 1,
                        Some(ApplyOutcome::Stale) => expected_ingest.stale += 1,
                        Some(ApplyOutcome::Tombstoned) => expected_ingest.tombstoned += 1,
                        Some(ApplyOutcome::Uncertain) => expected_ingest.uncertain += 1,
                        None => {}
                    }
                }
                if expected_ingest != receipt.ingest {
                    return Err(invalid());
                }
                if receipt.complete && all_records_complete && receipt.ingest.uncertain == 0 {
                    summary.receipted_complete_units += 1;
                } else {
                    summary.receipted_partial_units += 1;
                }
            } else if *failed {
                summary.failed_units += 1;
                summary.failed += unit.observations.len() as u64;
            } else {
                summary.planned_units += 1;
                summary.planned += unit.observations.len() as u64;
            }
        }
        summary.complete = summary.unregistered == 0
            && summary.observations == self.batch.observation_count as u64
            && self.units.len() as i64 == self.batch.unit_count
            && summary.receipted_complete_units == self.batch.unit_count as u64
            && self.db_receipted_through == self.batch.unit_count;
        Ok(summary)
    }

    pub fn current_observations(&self) -> Result<Vec<LedgerCurrentObservation>, ArchiveError> {
        let mut latest = BTreeMap::new();
        for attempt in &self.attempts {
            let id: Uuid =
                serde_json::from_value(attempt.get("unit_id").cloned().ok_or_else(invalid)?)
                    .map_err(|_| invalid())?;
            latest.insert(id, attempt);
        }
        let receipts: BTreeMap<_, _> = self.receipts.iter().map(|r| (r.attempt_id, r)).collect();
        let mut result = Vec::new();
        for unit in &self.units {
            for observation in &unit.observations {
                let mut state = LedgerCurrentObservation {
                    observation_id: observation.observation_id.clone(),
                    unit_id: unit.unit_id,
                    attempt_id: None,
                    status: "unprocessed".into(),
                    reason: None,
                };
                if let Some(attempt) = latest.get(&unit.unit_id) {
                    let id: Uuid = serde_json::from_value(
                        attempt.get("attempt_id").cloned().ok_or_else(invalid)?,
                    )
                    .map_err(|_| invalid())?;
                    state.attempt_id = Some(id);
                    if let Some(receipt) = receipts.get(&id) {
                        let row = receipt
                            .records
                            .iter()
                            .find(|r| r.observation_id == observation.observation_id)
                            .ok_or_else(invalid)?;
                        state.status = row.status.clone();
                        state.reason = row.reason.clone();
                    } else if let Some(reason) =
                        attempt.get("failure_reason").and_then(Value::as_str)
                    {
                        state.status = "failed".into();
                        state.reason = Some(reason.into());
                    } else {
                        state.status = "planned".into();
                    }
                }
                result.push(state);
            }
        }
        Ok(result)
    }
    pub fn unregistered_observation_count(&self) -> Result<i64, ArchiveError> {
        let n = self.units.iter().try_fold(0_i64, |n, u| {
            n.checked_add(u.observations.len() as i64)
                .ok_or_else(invalid)
        })?;
        self.batch
            .observation_count
            .checked_sub(n)
            .filter(|n| *n >= 0)
            .ok_or_else(invalid)
    }
    /// Replace ONE private projection atomically. No authoritative writes,
    /// no append acknowledgement, no modification of the initial manifest.
    /// Caller provides an existing canonical 0700 directory outside source.
    pub fn write_private_snapshot(&self, path: &std::path::Path) -> Result<(), ArchiveError> {
        use std::io::Write;
        use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
        let dir = path.parent().ok_or_else(invalid)?;
        let canonical = std::fs::canonicalize(dir).map_err(|_| ArchiveError::Internal)?;
        let cwd =
            std::fs::canonicalize(std::env::current_dir().map_err(|_| ArchiveError::Internal)?)
                .map_err(|_| ArchiveError::Internal)?;
        let meta = std::fs::metadata(&canonical).map_err(|_| ArchiveError::Internal)?;
        if path.file_name().and_then(|n| n.to_str()) != Some("db-ledger-projection.json")
            || !path.is_absolute()
            || dir != canonical
            || canonical.starts_with(&cwd)
            || !meta.is_dir()
            || meta.permissions().mode() & 0o7777 != 0o700
        {
            return Err(invalid());
        }
        if let Ok(existing) = std::fs::symlink_metadata(path)
            && (!existing.is_file()
                || existing.file_type().is_symlink()
                || existing.nlink() != 1
                || existing.uid() != meta.uid()
                || existing.permissions().mode() & 0o7777 != 0o600)
        {
            return Err(invalid());
        }
        let temp = canonical.join(format!(".ledger-{}.tmp", Uuid::new_v4()));
        let result = (|| {
            let mut file = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&temp)
                .map_err(|_| ArchiveError::Internal)?;
            let current = self.current_observations()?;
            let unregistered = self.unregistered_observation_count()?;
            let mut counts = BTreeMap::<String, i64>::new();
            for row in &current {
                *counts.entry(row.status.clone()).or_default() += 1;
            }
            *counts.entry("unprocessed".into()).or_default() += unregistered;
            let mut snapshot = serde_json::to_value(self).map_err(|_| ArchiveError::Internal)?;
            let object = snapshot.as_object_mut().ok_or(ArchiveError::Internal)?;
            object.insert(
                "current_observations".into(),
                serde_json::to_value(current).map_err(|_| ArchiveError::Internal)?,
            );
            object.insert(
                "unregistered_observation_count".into(),
                Value::from(unregistered),
            );
            object.insert(
                "status_counts".into(),
                serde_json::to_value(counts).map_err(|_| ArchiveError::Internal)?,
            );
            serde_json::to_writer(&mut file, &snapshot).map_err(|_| ArchiveError::Internal)?;
            file.write_all(b"\n").map_err(|_| ArchiveError::Internal)?;
            file.sync_all().map_err(|_| ArchiveError::Internal)?;
            std::fs::rename(&temp, path).map_err(|_| ArchiveError::Internal)?;
            std::fs::File::open(&canonical)
                .and_then(|d| d.sync_all())
                .map_err(|_| ArchiveError::Internal)
        })();
        if result.is_err() {
            let _ = std::fs::remove_file(&temp);
        }
        result
    }
}

/// Connect the existing actual offline runner to DB-backed attempt receipts.
/// Owns one manifest unit; it cannot enumerate/open source paths or import a
/// different batch. Keep instance.last_receipt for optional export only.
pub struct LedgerImportStore {
    pub store: PgStore,
    pub batch: LedgerBatch,
    pub unit: LedgerUnit,
    pub attempt_id: Uuid,
    pub last_receipt: Option<LedgerReceipt>,
}
impl LedgerImportStore {
    /// Production-facing bounded native runner. Parser/source failures that
    /// happen before commit_page are audited too. If DB audit is unavailable,
    /// return unavailable; never manufacture a successful local ledger row.
    pub async fn run_offline_import(
        &mut self,
        bytes: &[u8],
        parser: &archive_sources::ImportParser,
        mapping: &archive_sources::ImportMapping,
        provenance: archive_sources::ImportProvenance,
        options: archive_sources::OfflineImportOptions,
    ) -> Result<archive_sources::OfflineImportReport, archive_sources::ImportRunError> {
        self.run_offline_import_for(bytes, parser, mapping, provenance, options, None)
            .await
    }

    /// Pinned frozen target admission. No filename-derived mapping or implicit
    /// future membership admission, and no weakening of the native file limits.
    #[allow(clippy::too_many_arguments)]
    pub async fn run_public_offline_import(
        &mut self,
        bytes: &[u8],
        parser: &archive_sources::ImportParser,
        mapping: &archive_sources::ImportMapping,
        provenance: archive_sources::ImportProvenance,
        options: archive_sources::OfflineImportOptions,
        admission: &PublicImportAdmission,
    ) -> Result<archive_sources::OfflineImportReport, archive_sources::ImportRunError> {
        use archive_sources::{ImportRunError, StoreError};
        admission
            .validate_batch(&self.batch)
            .map_err(|e| ImportRunError::Store(StoreError::Archive(e)))?;
        if mapping.team_id != admission.target().slack_team_id
            || mapping.slack_channel_id != admission.target().slack_channel_id
            || mapping.allowed_channel_ids != vec![admission.target().slack_channel_id.clone()]
            || options.max_input_bytes > archive_sources::DEFAULT_OFFLINE_INPUT_BYTES
        {
            return Err(ImportRunError::Parse(invalid()));
        }
        self.run_offline_import_for(bytes, parser, mapping, provenance, options, Some(admission))
            .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn run_offline_import_for(
        &mut self,
        bytes: &[u8],
        parser: &archive_sources::ImportParser,
        mapping: &archive_sources::ImportMapping,
        provenance: archive_sources::ImportProvenance,
        options: archive_sources::OfflineImportOptions,
        admission: Option<&PublicImportAdmission>,
    ) -> Result<archive_sources::OfflineImportReport, archive_sources::ImportRunError> {
        use archive_sources::{ImportRunError, StoreError};
        let result = if self.unit.original_source_sha256
            != Sha256::digest(bytes)
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect::<String>()
            || self.batch.parser_revision != parser.parser_revision()
            || self.batch.workspace_id != mapping.workspace_id
            || self.batch.channel_id != mapping.channel_id
            || self.batch.converter_revision.is_some()
        {
            Err(ImportRunError::Parse(invalid()))
        } else {
            match admission {
                Some(admission) => {
                    let mut store = PublicLedgerCommitStore {
                        inner: self,
                        admission,
                    };
                    archive_sources::run_offline_import(
                        bytes, &mut store, parser, mapping, provenance, options,
                    )
                    .await
                }
                None => {
                    archive_sources::run_offline_import(
                        bytes, self, parser, mapping, provenance, options,
                    )
                    .await
                }
            }
        };
        if matches!(
            &result,
            Err(ImportRunError::Parse(_) | ImportRunError::Source(_))
        ) {
            let source_hash: String = Sha256::digest(bytes)
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect();
            let fingerprint = match admission {
                Some(admission) => digest(&(
                    "public-preflight-rejected-v1",
                    &source_hash,
                    parser.parser_revision(),
                    options.max_input_bytes,
                    options.max_records,
                    admission.collection_plan().sha256(),
                    admission.target(),
                )),
                None => digest(&(
                    "preflight-rejected-v1",
                    source_hash,
                    parser.parser_revision(),
                    options.max_input_bytes,
                    options.max_records,
                )),
            }
            .map_err(|e| ImportRunError::Store(StoreError::Archive(e)))?;
            self.store
                .begin_ledger_attempt(&self.batch, &self.unit, self.attempt_id, &fingerprint)
                .await
                .map_err(|e| ImportRunError::Store(StoreError::Archive(e)))?;
            let detail = match &result {
                Err(ImportRunError::Source(archive_sources::SourceError::InputTooLarge)) => {
                    LedgerFailureDetail::InputTooLarge
                }
                Err(ImportRunError::Source(archive_sources::SourceError::RecordLimitExceeded)) => {
                    LedgerFailureDetail::RecordLimitExceeded
                }
                Err(ImportRunError::Source(_)) => LedgerFailureDetail::SourceRejected,
                _ => LedgerFailureDetail::ParserRejected,
            };
            self.store
                .fail_or_reconcile_ledger_attempt_detailed(
                    self.attempt_id,
                    LedgerFailureReason::PreflightRejected,
                    Some(detail),
                )
                .await
                .map_err(|e| ImportRunError::Store(StoreError::Archive(e)))?;
        }
        result
    }

    async fn commit_prepared(
        &mut self,
        prepared: LedgerPreparedPage,
        admission: Option<&PublicImportAdmission>,
    ) -> Result<archive_sources::ImportCommitOutcome, archive_sources::StoreError> {
        let hash = match admission {
            Some(admission) => admission.prepared_sha256(&prepared),
            None => prepared.prepared_sha256(),
        }
        .map_err(|_| archive_sources::StoreError::Archive(ArchiveError::Unavailable))?;
        self.store
            .begin_ledger_attempt(&self.batch, &self.unit, self.attempt_id, &hash)
            .await
            .map_err(|_| archive_sources::StoreError::Archive(ArchiveError::Unavailable))?;
        let committed = match admission {
            Some(admission) => {
                self.store
                    .commit_public_ledger_attempt(
                        &self.batch,
                        &self.unit,
                        self.attempt_id,
                        prepared,
                        admission,
                    )
                    .await
            }
            None => {
                self.store
                    .commit_ledger_attempt(&self.batch, &self.unit, self.attempt_id, prepared)
                    .await
            }
        };
        match committed {
            Ok(receipt) => {
                let outcome = archive_sources::ImportCommitOutcome {
                    ingest: receipt.ingest.clone(),
                };
                self.last_receipt = Some(receipt);
                Ok(outcome)
            }
            Err(error) => {
                let reason = match error {
                    ArchiveError::InvalidInput(_)
                    | ArchiveError::Conflict
                    | ArchiveError::Forbidden
                    | ArchiveError::NotFound => LedgerFailureReason::StoreRejected,
                    _ => LedgerFailureReason::CommitOutcomeUnknown,
                };
                // COMMIT may have reached the DB. Reconcile under the fence;
                // if DB remains unavailable leave planned, never advance locally.
                match self
                    .store
                    .fail_or_reconcile_ledger_attempt(self.attempt_id, reason)
                    .await
                {
                    Ok(Some(receipt)) => {
                        let outcome = archive_sources::ImportCommitOutcome {
                            ingest: receipt.ingest.clone(),
                        };
                        self.last_receipt = Some(receipt);
                        Ok(outcome)
                    }
                    _ => Err(archive_sources::StoreError::Archive(
                        ArchiveError::Unavailable,
                    )),
                }
            }
        }
    }
}

#[async_trait::async_trait]
impl archive_sources::ImportStore for LedgerImportStore {
    async fn commit_page(
        &mut self,
        page: IngestPage,
        metadata: ImportPageMetadata,
        scope: ImportScope,
        source_state: ImportSourcePageState,
        scope_link: Option<ImportScopeLink>,
    ) -> Result<archive_sources::ImportCommitOutcome, archive_sources::StoreError> {
        if scope_link.is_some() {
            return Err(archive_sources::StoreError::Archive(
                ArchiveError::Unavailable,
            ));
        }
        self.commit_prepared(
            LedgerPreparedPage::Native {
                page,
                metadata,
                scope,
                source_state,
            },
            None,
        )
        .await
    }
    async fn mark_cursor_expired(
        &mut self,
        _workspace_id: Uuid,
        _channel_id: Uuid,
        _checkpoint_key: &str,
    ) -> Result<(), archive_sources::StoreError> {
        // Whole original files never have transport cursors.
        Err(archive_sources::StoreError::Archive(
            ArchiveError::Unavailable,
        ))
    }
}

struct PublicLedgerCommitStore<'a> {
    inner: &'a mut LedgerImportStore,
    admission: &'a PublicImportAdmission,
}

#[async_trait::async_trait]
impl archive_sources::ImportStore for PublicLedgerCommitStore<'_> {
    async fn commit_page(
        &mut self,
        page: IngestPage,
        metadata: ImportPageMetadata,
        scope: ImportScope,
        source_state: ImportSourcePageState,
        scope_link: Option<ImportScopeLink>,
    ) -> Result<archive_sources::ImportCommitOutcome, archive_sources::StoreError> {
        if scope_link.is_some() {
            return Err(archive_sources::StoreError::Archive(
                ArchiveError::Unavailable,
            ));
        }
        self.inner
            .commit_prepared(
                LedgerPreparedPage::Native {
                    page,
                    metadata,
                    scope,
                    source_state,
                },
                Some(self.admission),
            )
            .await
    }
    async fn mark_cursor_expired(
        &mut self,
        _workspace_id: Uuid,
        _channel_id: Uuid,
        _checkpoint_key: &str,
    ) -> Result<(), archive_sources::StoreError> {
        Err(archive_sources::StoreError::Archive(
            ArchiveError::Unavailable,
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use archive_core::SourceKind;
    fn batch() -> LedgerBatch {
        LedgerBatch {
            batch_id: Uuid::from_u128(1),
            manifest_sha256: "a".repeat(64),
            manifest_batch_id: "synthetic-initial".into(),
            database_target_sha256: "b".repeat(64),
            workspace_id: Uuid::from_u128(2),
            channel_id: Uuid::from_u128(3),
            parser_revision: "offline-v1".into(),
            converter_revision: None,
            mapping_revision: "synthetic-v1".into(),
            mapping_evidence_sha256: "c".repeat(64),
            unit_count: 2,
            observation_count: 2,
        }
    }
    fn unit() -> LedgerUnit {
        LedgerUnit {
            unit_id: Uuid::from_u128(4),
            unit_index: 1,
            original_source_sha256: "d".repeat(64),
            observations: vec![LedgerObservation {
                observation_id: "e".repeat(64),
                coordinate_sha256: "f".repeat(64),
                original_ordinal: 0,
                record_index: 0,
            }],
        }
    }
    #[test]
    fn identities_fail_closed() {
        let b = batch();
        let u = unit();
        assert!(u.validate(&b).is_ok());
        for field in [
            "https://secret.invalid/",
            "postgres://user:secret@host/db",
            "space revision",
        ] {
            let mut bad = b.clone();
            bad.mapping_revision = field.into();
            assert!(bad.validate().is_err());
        }
        let mut bad = u.clone();
        bad.observations[0].record_index = 1;
        assert!(bad.validate(&b).is_err());
        let mut bad = u.clone();
        bad.unit_index = 3;
        assert!(bad.validate(&b).is_err());
        let mut bad = u.clone();
        bad.observations.push(bad.observations[0].clone());
        assert!(bad.validate(&b).is_err());
    }
    #[test]
    fn batch_revision_and_scope_segregate_identity() {
        let a = batch();
        let mut b = a.clone();
        b.mapping_evidence_sha256 = "d".repeat(64);
        assert_ne!(digest(&a).unwrap(), digest(&b).unwrap());
        b = a.clone();
        b.workspace_id = Uuid::from_u128(9);
        assert_ne!(digest(&a).unwrap(), digest(&b).unwrap());
    }
    fn native() -> (LedgerBatch, LedgerUnit, LedgerPreparedPage) {
        use archive_sources::{
            ImportMapping, ImportParser, ImportProvenance, OfflineImportOptions,
            offline_import_identity,
        };
        let mapping =
            ImportMapping::single(Uuid::from_u128(2), Uuid::from_u128(3), "T_SYN_A", "C_SYN_A")
                .unwrap();
        let bytes=br#"[{"type":"message","ts":"1700000000.000001","user":"U_SYN_A","text":"synthetic content must not appear in receipts"},{"type":"message","ts":"invalid","user":"U_SYN_A","text":"held synthetic"}]"#;
        let parser = ImportParser::default();
        let identity = offline_import_identity(
            bytes,
            &parser,
            &mapping,
            SourceKind::Import,
            OfflineImportOptions::default(),
        )
        .unwrap();
        let parsed = parser
            .parse(
                bytes,
                &mapping,
                SourceKind::Import,
                ImportProvenance::new(
                    "synthetic-fixture",
                    "2026-10-04T00:00:00Z",
                    SourceKind::Import,
                )
                .unwrap(),
            )
            .unwrap();
        let metadata = parsed.metadata(&mapping).unwrap();
        let mut b = batch();
        b.parser_revision = parser.parser_revision().into();
        let mut u = unit();
        u.original_source_sha256 = identity.source_file_sha256;
        u.observations.push(LedgerObservation {
            observation_id: "1".repeat(64),
            coordinate_sha256: "2".repeat(64),
            original_ordinal: 1,
            record_index: 1,
        });
        let scope = ImportScope::new(
            identity.checkpoint_key.clone(),
            "T_SYN_A",
            "C_SYN_A",
            "offline_file",
            None,
            None,
            None,
        )
        .unwrap();
        let page = IngestPage {
            workspace_id: b.workspace_id,
            channel_id: b.channel_id,
            checkpoint_key: identity.checkpoint_key,
            next_cursor: None,
            events: parsed.events,
        };
        let prepared = LedgerPreparedPage::Native {
            page,
            metadata,
            scope,
            source_state: ImportSourcePageState {
                enumeration_complete: true,
                source_limited: false,
                source_cursor: None,
                thread_parents: None,
                reactions: Vec::new(),
            },
        };
        (b, u, prepared)
    }
    #[test]
    fn held_and_exact_db_outcomes_keep_original_coordinates_and_no_bodies() {
        let (b, u, p) = native();
        p.validate(&b, &u).unwrap();
        let (page, metadata, _, _) = p.parts();
        for (outcome, state) in [
            (ApplyOutcome::Applied, "success"),
            (ApplyOutcome::Duplicate, "duplicate_skip"),
            (ApplyOutcome::Stale, "success"),
            (ApplyOutcome::Tombstoned, "success"),
            (ApplyOutcome::Uncertain, "held"),
        ] {
            let records = record_receipts(&u, page, metadata, &[outcome]).unwrap();
            assert_eq!(records[0].status, state);
            assert_eq!(records[0].store_outcome, Some(outcome));
            assert_eq!(records[1].status, "held");
            assert_eq!(records[1].original_ordinal, 1);
            assert!(records[1].normalized_event_sha256.is_none());
            assert!(records[1].store_outcome.is_none());
            let encoded = serde_json::to_string(&records).unwrap();
            assert!(!encoded.contains("synthetic content"));
            assert!(!encoded.contains("held synthetic"));
        }
        assert!(record_receipts(&u, page, metadata, &[]).is_err());
    }
    #[test]
    fn restart_identity_ignores_observation_labels_but_binds_event_and_scope() {
        let (_, _, mut p) = native();
        let initial = p.prepared_sha256().unwrap();
        if let LedgerPreparedPage::Native { metadata, .. } = &mut p {
            metadata.source_name = "new-observation-label".into();
            metadata.observed_at = "2026-10-05T00:00:00Z".into();
        }
        assert_eq!(initial, p.prepared_sha256().unwrap());
        if let LedgerPreparedPage::Native { page, .. } = &mut p {
            page.events[0].source_version = SlackTs::parse("1700000001.000001").unwrap();
        }
        assert_ne!(initial, p.prepared_sha256().unwrap());
    }
    #[test]
    fn native_scope_and_filtered_ordinal_cannot_redirect_receipt() {
        let (b, mut u, p) = native();
        u.observations[0].original_ordinal = 42;
        assert!(p.validate(&b, &u).is_err());
        let (mut b, u, p) = native();
        b.workspace_id = Uuid::from_u128(99);
        assert!(p.validate(&b, &u).is_err());
        let (mut b, u, p) = native();
        b.converter_revision = Some("unconfirmed-converter".into());
        assert!(p.validate(&b, &u).is_err());
    }
    #[test]
    fn private_projection_is_replaceable_not_authoritative_and_refuses_symlink() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let dir = std::env::temp_dir().join(format!("slacklogger-ledger-unit-{}", Uuid::new_v4()));
        std::fs::create_dir(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        let dir = std::fs::canonicalize(dir).unwrap();
        let path = dir.join("db-ledger-projection.json");
        let mut p = LedgerProjection {
            batch: batch(),
            units: vec![unit()],
            attempts: vec![],
            receipts: vec![],
            scanned_through: 0,
            db_receipted_through: 0,
        };
        p.write_private_snapshot(&path).unwrap();
        p.scanned_through = 1;
        p.write_private_snapshot(&path).unwrap();
        let v: LedgerProjection = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(v.scanned_through, 1);
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let link = dir.join("linked.json");
        symlink(&path, &link).unwrap();
        assert!(p.write_private_snapshot(&link).is_err());
        std::fs::remove_file(link).unwrap();
        std::fs::remove_file(path).unwrap();
        std::fs::remove_dir(dir).unwrap();
    }
    #[test]
    fn projection_latest_attempt_is_exclusive_and_history_is_not_a_success_sum() {
        let u = unit();
        let mut p = LedgerProjection {
            batch: batch(),
            units: vec![u.clone()],
            attempts: vec![],
            receipts: vec![],
            scanned_through: 0,
            db_receipted_through: 0,
        };
        assert_eq!(p.current_observations().unwrap()[0].status, "unprocessed");
        assert_eq!(p.unregistered_observation_count().unwrap(), 1);
        let first = Uuid::from_u128(11);
        let next = Uuid::from_u128(12);
        p.attempts.push(serde_json::json!({"unit_id":u.unit_id,"attempt_id":first,"failure_reason":"preflight_rejected"}));
        assert_eq!(p.current_observations().unwrap()[0].status, "failed");
        p.attempts
            .push(serde_json::json!({"unit_id":u.unit_id,"attempt_id":next,"failure_reason":null}));
        assert_eq!(p.current_observations().unwrap()[0].status, "planned");
        assert_eq!(p.attempts.len(), 2);
        assert_eq!(p.current_observations().unwrap().len(), 1);
    }
    #[test]
    fn conversion_receipt_requires_exact_original_ordinal_and_sidecar() {
        use archive_sources::{
            ImportMapping, LegacyAttachmentMapping, LegacyAuthorColumn, LegacyAuthorKind,
            LegacyCell, LegacyColumnMap, LegacyDecodedRow, LegacyOriginalSource,
            convert_legacy_rows, prepare_legacy_import,
        };
        let mapping = ImportMapping::single(
            Uuid::from_u128(2),
            Uuid::from_u128(3),
            "T01SYNTH001",
            "C01SYNTH001",
        )
        .unwrap();
        let columns = LegacyColumnMap {
            column_count: 3,
            message_ts: Some(0),
            author: Some(LegacyAuthorColumn {
                column: 1,
                kind: LegacyAuthorKind::User,
            }),
            text: Some(2),
            thread_ts: None,
            edited_ts: None,
            attachments: LegacyAttachmentMapping::ConfirmedAbsent,
        };
        let rows = vec![LegacyDecodedRow {
            row_ordinal: 42,
            cells: vec![
                LegacyCell::String("1700000000.000001".into()),
                LegacyCell::String("U01SYNTH001".into()),
                LegacyCell::String("synthetic conversion".into()),
            ],
        }];
        let converted = convert_legacy_rows(
            &rows,
            Some(&columns),
            &mapping,
            LegacyOriginalSource {
                source_id: Uuid::from_u128(8),
                original_sha256: "a".repeat(64),
                observed_at: SlackTs::parse("1900000000.000001").unwrap(),
            },
        )
        .unwrap();
        let prepared = prepare_legacy_import(&converted, &mapping).unwrap();
        let mut b = batch();
        b.converter_revision = Some(prepared.conversion.converter_revision.clone());
        b.parser_revision = prepared.metadata.parser_revision.clone();
        let mut u = unit();
        u.original_source_sha256 = "a".repeat(64);
        u.observations[0].original_ordinal = 42;
        let p = LedgerPreparedPage::Conversion(prepared);
        p.validate(&b, &u).unwrap();
        u.observations[0].original_ordinal = 0;
        assert!(p.validate(&b, &u).is_err());
    }
}

#[path = "import_manifest.rs"]
mod import_manifest;
pub use import_manifest::{
    LedgerImportManifest, LedgerManifestPin, LedgerManifestUnitRun, PublicLedgerImportManifest,
    PublicLedgerManifestPin,
};
#[path = "import_batch_plan.rs"]
mod import_batch_plan;
pub use import_batch_plan::{
    MAX_PUBLIC_IMPORT_BATCH_REFS, MAX_PUBLIC_IMPORT_METADATA_BYTES, MAX_PUBLIC_NATIVE_UNITS,
    PinnedPublicCollectionPlan, PublicImportAdmission, PublicImportBatchPlan, PublicImportBatchRef,
    PublicImportWaveSummary,
};

#[cfg(test)]
#[path = "ingestion_ledger_public_tests.rs"]
mod public_ledger_tests;
