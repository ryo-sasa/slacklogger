//! Synthetic proof only; the sole operator runs this in a NEW UNSEEDED TDE lane.
//! No resets or fixture cleanup. Errors are fixed labels, never connection text.
#[path = "../../../apps/slacklogger/tests/support/d0_isolation.rs"]
mod d0_isolation;

use archive_adapters::{
    LedgerBatch, LedgerFailureReason, LedgerManifestUnitRun, LedgerObservation, LedgerPreparedPage,
    LedgerUnit, PgStore, PinnedPublicCollectionPlan, PublicImportAdmission,
    PublicLedgerImportManifest, PublicLedgerManifestPin,
};
use archive_core::public_collection::{PublicCollectionPlan, PublicTargetBinding};
use archive_core::{ApplyOutcome, ImportScope, ImportSourcePageState, IngestPage, SourceKind};
use archive_sources::{
    ImportMapping, ImportParser, ImportProvenance, OfflineImportOptions,
    PUBLIC_IMPORT_PARSER_REVISION, offline_import_identity,
};
use serde_json::json;
use sha2::{Digest, Sha256};
use sqlx::{
    ConnectOptions, PgPool,
    postgres::{PgConnectOptions, PgPoolOptions},
};
use std::{collections::BTreeSet, str::FromStr, time::Duration};
use uuid::Uuid;

fn safe<T, E>(value: Result<T, E>, label: &'static str) -> T {
    match value {
        Ok(value) => value,
        Err(_) => panic!("{label}"),
    }
}
fn hash(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}
fn provenance() -> ImportProvenance {
    safe(
        ImportProvenance::new(
            "synthetic-public",
            "2026-10-10T00:00:00Z",
            SourceKind::Import,
        ),
        "provenance",
    )
}
const COMPLETE: &[u8] = br#"[{"type":"message","ts":"1900000000.000001","user":"U00000001","text":"synthetic public complete"}]"#;
const PARTIAL: &[u8] = br#"[{"type":"message","ts":"1900000000.000001","user":"U00000001","text":"synthetic public partial","files":[{"id":"F00000001"}]}]"#;
const FAULT: &[u8] = br#"[{"type":"message","ts":"1900000001.000001","user":"U00000001","text":"synthetic rollback body"}]"#;
const EDIT: &[u8] = br#"[{"type":"message","subtype":"message_changed","ts":"1900000020.000001","message":{"ts":"1900000010.000001","user":"U00000001","text":"synthetic edit","edited":{"ts":"1900000020.000001"}}}]"#;
const LEGACY_DELETE: &[u8] = br#"[{"type":"message","subtype":"message_deleted","hidden":true,"deleted_ts":"1900000010.000001","ts":"1900000030.000001"}]"#;
// Separate synthetic original: not a rewrite/normalization of LEGACY_DELETE.
const FRESH_DELETE: &[u8] = br#"[{"type":"message","subtype":"message_deleted","hidden":true,"deleted_ts":"1900000010.000001","ts":"1900000030.000001","event_ts":"1900000030.000001"}]"#;
const STALE_DELETE: &[u8] = br#"[{"type":"message","subtype":"message_deleted","hidden":true,"deleted_ts":"1900000010.000001","ts":"1900000015.000001"}]"#;
const OLD_SNAPSHOT: &[u8] = br#"[{"type":"message","ts":"1900000010.000001","user":"U00000001","text":"synthetic old snapshot"}]"#;
const MISSING_DELETE_VERSION: &[u8] = br#"[{"type":"message","subtype":"message_deleted","hidden":true,"deleted_ts":"1900000040.000001"}]"#;

async fn open() -> (PgPool, PgStore, PinnedPublicCollectionPlan) {
    assert_eq!(
        std::env::var("SLACKLOGGER_MODE").ok().as_deref(),
        Some("d0"),
        "D0 only"
    );
    assert_eq!(
        std::env::var("SLACKLOGGER_D0_ISOLATED_LEDGER_TEST")
            .ok()
            .as_deref(),
        Some("1"),
        "explicit lane approval"
    );
    safe(
        d0_isolation::require(),
        "private namespace/artifact proof required",
    );
    let options = |name: &str, role: &str| {
        let value = safe(std::env::var(name), "test connection supply required");
        let options = safe(PgConnectOptions::from_str(&value), "connection shape")
            .disable_statement_logging();
        assert!(
            options.get_host() == "127.0.0.1"
                && options.get_socket().is_none()
                && options.get_port() == 55435
                && options.get_database() == Some("slacklogger_tde_test")
                && options.get_username() == role,
            "new isolated target only"
        );
        options
    };
    let owner = safe(
        PgPoolOptions::new()
            .max_connections(3)
            .acquire_timeout(Duration::from_secs(5))
            .connect_with(options("TEST_DATABASE_URL", "slacklogger_owner"))
            .await,
        "owner connect",
    );
    let profile: bool = safe(sqlx::query_scalar("SELECT current_setting('server_version_num')::int BETWEEN 170000 AND 179999 AND current_setting('default_table_access_method')='tde_heap' AND current_setting('pg_tde.enforce_encryption')='on' AND current_setting('pg_tde.wal_encrypt')='on' AND EXISTS(SELECT 1 FROM pg_extension WHERE extname='pg_tde')")
        .fetch_one(&owner).await, "TDE profile");
    assert!(profile, "PG17/TDE required");
    for table in [
        "workspaces",
        "channels",
        "collection_targets",
        "messages",
        "event_inbox",
        "import_page_reports",
        "ingestion_ledger_batches",
        "public_collection_target_admissions",
    ] {
        let exists: bool = safe(
            sqlx::query_scalar("SELECT to_regclass($1) IS NOT NULL")
                .bind(table)
                .fetch_one(&owner)
                .await,
            "fresh table probe",
        );
        if exists {
            let count: i64 = safe(
                sqlx::query_scalar(&format!("SELECT count(*) FROM {table}"))
                    .fetch_one(&owner)
                    .await,
                "fresh metadata count",
            );
            assert_eq!(count, 0, "NEW UNSEEDED lane; do not reset prior evidence");
        }
    }
    safe(
        PgStore::migrate(&owner).await,
        "fresh migrate including public admission schema",
    );
    let app = safe(
        PgPoolOptions::new()
            .max_connections(3)
            .acquire_timeout(Duration::from_secs(5))
            .connect_with(options("TEST_APP_DATABASE_URL", "slacklogger_app"))
            .await,
        "app connect",
    );
    let limited: bool = safe(sqlx::query_scalar("SELECT NOT rolsuper AND NOT rolbypassrls AND NOT rolcreatedb AND NOT rolcreaterole AND NOT pg_has_role(current_user,'slacklogger_owner','MEMBER') FROM pg_roles WHERE rolname=current_user")
        .fetch_one(&app).await, "limited app proof");
    assert!(limited);
    let workspace = Uuid::from_u128(2);
    safe(sqlx::query("INSERT INTO workspaces(id,slack_team_id,display_name,state) VALUES($1,'T00000001','Synthetic public','enabled')")
        .bind(workspace).execute(&owner).await, "seed workspace");
    let mut targets = Vec::new();
    for index in 0..2 {
        let target = PublicTargetBinding {
            workspace_id: workspace,
            channel_id: Uuid::from_u128(3 + index),
            slack_team_id: "T00000001".into(),
            slack_channel_id: format!("C0000000{}", index + 1),
            mapping_evidence_hash: format!("{}", index + 1).repeat(64),
            channel_kind: archive_core::public_collection::PublicChannelKind::Public,
        };
        safe(sqlx::query("INSERT INTO channels(id,workspace_id,slack_channel_id,name,kind,collected) VALUES($1,$2,$3,'synthetic-public','public',true)")
            .bind(target.channel_id).bind(workspace).bind(&target.slack_channel_id).execute(&owner).await, "seed channel");
        safe(sqlx::query("INSERT INTO collection_targets(workspace_id,channel_id,approved_scope,enabled,checked_at) VALUES($1,$2,'messages',true,clock_timestamp())")
            .bind(workspace).bind(target.channel_id).execute(&owner).await, "seed target");
        targets.push(target);
    }
    let identity: Uuid = safe(
        sqlx::query_scalar(
            "SELECT identity_id FROM ingestion_ledger_database_identity WHERE singleton",
        )
        .fetch_one(&owner)
        .await,
        "logical DB identity",
    );
    let store = safe(PgStore::new(app, vec![42; 32]), "store");
    let plan = PublicCollectionPlan {
        version: 1,
        database_identity: identity,
        db_logical_hash: safe(
            store.ledger_database_target_sha256().await,
            "logical DB hash",
        ),
        workspace_id: workspace,
        slack_team_id: "T00000001".into(),
        targets,
    };
    let bytes = safe(serde_json::to_vec(&plan), "plan bytes");
    let plan = safe(
        PinnedPublicCollectionPlan::parse_pinned(&bytes, &hash(&bytes)),
        "plan pin",
    );
    for target in &plan.plan().targets {
        safe(sqlx::query("INSERT INTO public_collection_target_admissions(workspace_id,channel_id,slack_team_id,slack_channel_id,mapping_evidence_hash,collection_plan_sha256,ordinary_public,collector_member,checked_at,fresh_until) VALUES($1,$2,$3,$4,$5,$6,true,true,clock_timestamp(),clock_timestamp()+interval '10 minutes')")
            .bind(workspace).bind(target.channel_id).bind(&target.slack_team_id).bind(&target.slack_channel_id)
            .bind(&target.mapping_evidence_hash).bind(plan.sha256()).execute(&owner).await, "seed frozen admission");
    }
    (owner, store, plan)
}

fn manifest(
    input: &[u8],
    collection: &PinnedPublicCollectionPlan,
    target_index: usize,
) -> (
    PublicLedgerImportManifest,
    PublicLedgerManifestPin,
    LedgerPreparedPage,
) {
    let target = &collection.plan().targets[target_index];
    let mapping = safe(
        ImportMapping::single(
            target.workspace_id,
            target.channel_id,
            &target.slack_team_id,
            &target.slack_channel_id,
        ),
        "mapping",
    );
    let parser = safe(
        ImportParser::new(PUBLIC_IMPORT_PARSER_REVISION),
        "explicit public parser",
    );
    let identity = safe(
        offline_import_identity(
            input,
            &parser,
            &mapping,
            SourceKind::Import,
            OfflineImportOptions::default(),
        ),
        "source identity",
    );
    let parsed = safe(
        parser.parse(input, &mapping, SourceKind::Import, provenance()),
        "parse synthetic source",
    );
    let metadata = safe(parsed.metadata(&mapping), "metadata");
    let batch = LedgerBatch {
        batch_id: Uuid::new_v4(),
        manifest_sha256: "a".repeat(64),
        manifest_batch_id: "synthetic-public-originals".into(),
        database_target_sha256: collection.plan().db_logical_hash.clone(),
        workspace_id: target.workspace_id,
        channel_id: target.channel_id,
        parser_revision: parser.parser_revision().into(),
        converter_revision: None,
        mapping_revision: "synthetic-public-v1".into(),
        mapping_evidence_sha256: target.mapping_evidence_hash.clone(),
        unit_count: 1,
        observation_count: metadata.records_seen as i64,
    };
    let unit = LedgerUnit { unit_id: Uuid::new_v4(), unit_index: 1,
        original_source_sha256: identity.source_file_sha256.clone(), observations: (0..metadata.records_seen)
            .map(|ordinal| {
                let coordinate = json!({"source_sha256":identity.source_file_sha256,"direct_index_0based":ordinal});
                LedgerObservation { observation_id: hash(&serde_json::to_vec(&json!({"source_kind":"daily","source_coordinate":coordinate})).unwrap()),
                    coordinate_sha256: hash(&serde_json::to_vec(&coordinate).unwrap()), original_ordinal: ordinal, record_index: ordinal }
            }).collect() };
    let bytes = safe(
        serde_json::to_vec(&json!({"revision":"ledger-public-native-manifest-v1",
        "collection_plan_sha256":collection.sha256(),"target":target,"batch":batch,"units":[unit]})),
        "manifest bytes",
    );
    let pin = PublicLedgerManifestPin {
        manifest_file_sha256: hash(&bytes),
        source_manifest_sha256: batch.manifest_sha256,
        collection_plan_sha256: collection.sha256().into(),
        target: target.clone(),
        mapping_revision: batch.mapping_revision,
        approved_source_sha256: BTreeSet::from([identity.source_file_sha256]),
    };
    let manifest = safe(
        PublicLedgerImportManifest::parse_pinned(&bytes, &pin, collection),
        "manifest admission",
    );
    let scope = safe(
        ImportScope::new(
            identity.checkpoint_key.clone(),
            &target.slack_team_id,
            &target.slack_channel_id,
            "offline_file",
            None,
            None,
            None,
        ),
        "scope",
    );
    let prepared = LedgerPreparedPage::Native {
        page: IngestPage {
            workspace_id: target.workspace_id,
            channel_id: target.channel_id,
            checkpoint_key: identity.checkpoint_key,
            next_cursor: None,
            events: parsed.events,
        },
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
    (manifest, pin, prepared)
}

async fn deletion_revision_compatibility(
    owner: &PgPool,
    store: &PgStore,
    collection: &PinnedPublicCollectionPlan,
    parser: &ImportParser,
) {
    let target = &collection.plan().targets[0];
    let (edit, pin, _) = manifest(EDIT, collection, 0);
    let (_, edited) = safe(
        edit.run_unit(
            &pin,
            collection,
            store.clone(),
            LedgerManifestUnitRun {
                unit_index: 1,
                attempt_id: Uuid::new_v4(),
                bytes: EDIT,
                parser,
                provenance: provenance(),
                options: OfflineImportOptions::default(),
            },
        )
        .await,
        "v5 edit commit",
    );
    assert_eq!(edited.records[0].store_outcome, Some(ApplyOutcome::Applied));
    let (stale_delete, pin, _) = manifest(STALE_DELETE, collection, 0);
    let (_, stale_delete_receipt) = safe(
        stale_delete
            .run_unit(
                &pin,
                collection,
                store.clone(),
                LedgerManifestUnitRun {
                    unit_index: 1,
                    attempt_id: Uuid::new_v4(),
                    bytes: STALE_DELETE,
                    parser,
                    provenance: provenance(),
                    options: OfflineImportOptions::default(),
                },
            )
            .await,
        "v5 older deletion rejected by sourceVersion",
    );
    assert_eq!(
        stale_delete_receipt.records[0].store_outcome,
        Some(ApplyOutcome::Stale)
    );

    let (reparse, reparse_pin, _) = manifest(LEGACY_DELETE, collection, 0);
    // Existing explicit v4 batch is NOT altered. Original unit ID/coordinates
    // can be retained in a distinct batch; the schema keys units by (batch,id).
    let mut old_batch = reparse.batch().clone();
    old_batch.batch_id = Uuid::new_v4();
    old_batch.parser_revision = archive_sources::DEFAULT_PARSER_REVISION.into();
    let old_unit = reparse.units()[0].clone();
    let old_parser = ImportParser::default();
    let mapping = safe(
        ImportMapping::single(
            target.workspace_id,
            target.channel_id,
            &target.slack_team_id,
            &target.slack_channel_id,
        ),
        "v4 explicit mapping",
    );
    let identity = safe(
        offline_import_identity(
            LEGACY_DELETE,
            &old_parser,
            &mapping,
            SourceKind::Import,
            OfflineImportOptions::default(),
        ),
        "v4 identity",
    );
    let parsed = safe(
        old_parser.parse(LEGACY_DELETE, &mapping, SourceKind::Import, provenance()),
        "v4 parse",
    );
    let metadata = safe(parsed.metadata(&mapping), "v4 metadata");
    let scope = safe(
        ImportScope::new(
            identity.checkpoint_key.clone(),
            &target.slack_team_id,
            &target.slack_channel_id,
            "offline_file",
            None,
            None,
            None,
        ),
        "v4 scope",
    );
    let prepared = LedgerPreparedPage::Native {
        page: IngestPage {
            workspace_id: target.workspace_id,
            channel_id: target.channel_id,
            checkpoint_key: identity.checkpoint_key,
            next_cursor: None,
            events: parsed.events,
        },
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
    let attempt = Uuid::new_v4();
    safe(
        store
            .begin_ledger_attempt(
                &old_batch,
                &old_unit,
                attempt,
                &prepared.prepared_sha256().unwrap(),
            )
            .await,
        "legacy revision batch begin",
    );
    let old_receipt = safe(
        store
            .commit_ledger_attempt(&old_batch, &old_unit, attempt, prepared)
            .await,
        "legacy deletion stale receipt",
    );
    assert_eq!(
        old_receipt.records[0].store_outcome,
        Some(ApplyOutcome::Stale)
    );
    let before: bool = safe(sqlx::query_scalar("SELECT state='visible' AND content_version='1900000020.000001' FROM messages WHERE channel_id=$1 AND source_ts='1900000010.000001'")
        .bind(target.channel_id).fetch_one(owner).await, "stale deletion preserves edited message");
    assert!(before);

    let (_, held) = safe(
        reparse
            .run_unit(
                &reparse_pin,
                collection,
                store.clone(),
                LedgerManifestUnitRun {
                    unit_index: 1,
                    attempt_id: Uuid::new_v4(),
                    bytes: LEGACY_DELETE,
                    parser,
                    provenance: provenance(),
                    options: OfflineImportOptions::default(),
                },
            )
            .await,
        "same original v5 conflict receipt",
    );
    assert_eq!(held.records[0].event_id, old_receipt.records[0].event_id);
    assert_ne!(
        held.records[0].normalized_event_sha256,
        old_receipt.records[0].normalized_event_sha256
    );
    assert_eq!(held.records[0].store_outcome, Some(ApplyOutcome::Uncertain));
    assert_eq!(held.records[0].status, "held");
    assert!(!held.complete);
    let unchanged: bool = safe(sqlx::query_scalar("SELECT payload->>'source_version'='1900000010.000001' AND outcome='conflicting_event_id' FROM event_inbox WHERE workspace_id=$1 AND event_id=$2")
        .bind(target.workspace_id).bind(old_receipt.records[0].event_id.as_ref().unwrap())
        .fetch_one(owner).await, "original inbox payload preserved");
    assert!(unchanged);
    let old_projection = safe(
        store.ledger_projection(old_batch.batch_id).await,
        "legacy receipt retained",
    );
    assert_eq!(old_projection.receipts, vec![old_receipt]);
    assert_eq!(
        old_projection.batch.parser_revision,
        archive_sources::DEFAULT_PARSER_REVISION
    );
    assert!(
        !safe(
            store.ledger_projection(reparse.batch().batch_id).await,
            "reparse projection"
        )
        .latest_receipt_summary()
        .unwrap()
        .complete
    );
    let mut tampered = old_batch.clone();
    tampered.parser_revision = PUBLIC_IMPORT_PARSER_REVISION.into();
    assert!(
        store
            .begin_ledger_attempt(&tampered, &old_unit, Uuid::new_v4(), &"f".repeat(64))
            .await
            .is_err(),
        "an existing batch's parser/spec cannot be replaced"
    );

    let (fresh, pin, _) = manifest(FRESH_DELETE, collection, 0);
    let (_, deleted) = safe(
        fresh
            .run_unit(
                &pin,
                collection,
                store.clone(),
                LedgerManifestUnitRun {
                    unit_index: 1,
                    attempt_id: Uuid::new_v4(),
                    bytes: FRESH_DELETE,
                    parser,
                    provenance: provenance(),
                    options: OfflineImportOptions::default(),
                },
            )
            .await,
        "fresh v5 deletion applies after edit",
    );
    assert!(deleted.complete);
    assert_eq!(
        deleted.records[0].store_outcome,
        Some(ApplyOutcome::Applied)
    );
    // A delete does not advance messages.content_version; the deletion version lives only in deletion_tombstones.deleted_version.
    let tombstone: bool = safe(sqlx::query_scalar("SELECT m.state='deleted' AND m.content_version='1900000020.000001' AND EXISTS(SELECT 1 FROM deletion_tombstones t WHERE t.channel_id=m.channel_id AND t.source_ts=m.source_ts AND t.deleted_version='1900000030.000001') FROM messages m WHERE m.channel_id=$1 AND m.source_ts='1900000010.000001'")
        .bind(target.channel_id).fetch_one(owner).await, "v5 tombstone metadata");
    assert!(tombstone);
    let (snapshot, pin, _) = manifest(OLD_SNAPSHOT, collection, 0);
    let (_, stale) = safe(
        snapshot
            .run_unit(
                &pin,
                collection,
                store.clone(),
                LedgerManifestUnitRun {
                    unit_index: 1,
                    attempt_id: Uuid::new_v4(),
                    bytes: OLD_SNAPSHOT,
                    parser,
                    provenance: provenance(),
                    options: OfflineImportOptions::default(),
                },
            )
            .await,
        "old snapshot after delete",
    );
    assert_eq!(
        stale.records[0].store_outcome,
        Some(ApplyOutcome::Tombstoned)
    );
    let (missing, pin, _) = manifest(MISSING_DELETE_VERSION, collection, 0);
    let (_, held) = safe(
        missing
            .run_unit(
                &pin,
                collection,
                store.clone(),
                LedgerManifestUnitRun {
                    unit_index: 1,
                    attempt_id: Uuid::new_v4(),
                    bytes: MISSING_DELETE_VERSION,
                    parser,
                    provenance: provenance(),
                    options: OfflineImportOptions::default(),
                },
            )
            .await,
        "missing v5 deletion version held durably",
    );
    assert_eq!(held.records[0].status, "held");
    assert!(!held.complete);
    assert!(
        !safe(
            store.ledger_projection(missing.batch().batch_id).await,
            "held deletion projection"
        )
        .latest_receipt_summary()
        .unwrap()
        .complete
    );
}

#[tokio::test]
#[ignore = "sole operator: NEW UNSEEDED private PG17/TDE lane and public admission migration required"]
async fn public_native_two_channels_partial_resume_atomic_failure_and_metadata_race() {
    let (owner, store, collection) = open().await;
    assert!(
        sqlx::query("UPDATE public_collection_target_admissions SET collector_member=false")
            .execute(store.pool())
            .await
            .is_err(),
        "app must not update authority columns"
    );
    assert!(
        sqlx::query("DELETE FROM public_collection_target_admissions")
            .execute(store.pool())
            .await
            .is_err()
    );
    assert!(sqlx::query("INSERT INTO public_collection_target_admissions SELECT * FROM public_collection_target_admissions LIMIT 0")
        .execute(store.pool()).await.is_err(), "app cannot self-admit even an empty insert");
    safe(
        sqlx::query("UPDATE public_collection_target_admissions SET lock_guard=false")
            .execute(store.pool())
            .await,
        "inert app row-lock privilege",
    );
    assert!(
        sqlx::query("UPDATE public_collection_target_admissions SET lock_guard=true")
            .execute(store.pool())
            .await
            .is_err(),
        "inert column CHECK"
    );
    assert!(
        sqlx::query("UPDATE public_collection_target_admissions SET mapping_evidence_hash=$1")
            .bind("f".repeat(64))
            .execute(&owner)
            .await
            .is_err(),
        "owner cannot mutate immutable binding proof"
    );
    assert!(
        sqlx::query("UPDATE public_collection_target_admissions SET collection_plan_sha256=$1")
            .bind("f".repeat(64))
            .execute(&owner)
            .await
            .is_err(),
        "frozen plan pin cannot silently change"
    );
    assert!(
        sqlx::query("DELETE FROM public_collection_target_admissions")
            .execute(&owner)
            .await
            .is_err()
    );
    let parser = safe(
        ImportParser::new(PUBLIC_IMPORT_PARSER_REVISION),
        "explicit public parser",
    );
    let (first, pin, _) = manifest(COMPLETE, &collection, 0);
    // Recheck column-level authority inside the receipt transaction as well as
    // runtime startup. A later role-grant mistake must not permit body writes.
    safe(
        sqlx::query(
            "GRANT INSERT (workspace_id) ON public_collection_target_admissions TO slacklogger_app",
        )
        .execute(&owner)
        .await,
        "synthetic extra column grant",
    );
    assert!(
        first
            .run_unit(
                &pin,
                &collection,
                store.clone(),
                LedgerManifestUnitRun {
                    unit_index: 1,
                    attempt_id: Uuid::new_v4(),
                    bytes: COMPLETE,
                    parser: &parser,
                    provenance: provenance(),
                    options: OfflineImportOptions::default()
                }
            )
            .await
            .is_err()
    );
    let unchanged: bool = safe(sqlx::query_scalar("SELECT NOT EXISTS(SELECT 1 FROM messages) AND NOT EXISTS(SELECT 1 FROM ingestion_ledger_receipts)")
        .fetch_one(&owner).await, "extra authority rejects before body or receipt");
    assert!(unchanged);
    safe(sqlx::query("REVOKE INSERT (workspace_id) ON public_collection_target_admissions FROM slacklogger_app")
        .execute(&owner).await, "restore synthetic least privilege");
    let attempt = Uuid::new_v4();
    let (_, receipt) = safe(
        first
            .run_unit(
                &pin,
                &collection,
                store.clone(),
                LedgerManifestUnitRun {
                    unit_index: 1,
                    attempt_id: attempt,
                    bytes: COMPLETE,
                    parser: &parser,
                    provenance: provenance(),
                    options: OfflineImportOptions::default(),
                },
            )
            .await,
        "first public commit",
    );
    assert!(receipt.complete);
    let (_, replay) = safe(
        first
            .run_unit(
                &pin,
                &collection,
                store.clone(),
                LedgerManifestUnitRun {
                    unit_index: 1,
                    attempt_id: attempt,
                    bytes: COMPLETE,
                    parser: &parser,
                    provenance: provenance(),
                    options: OfflineImportOptions::default(),
                },
            )
            .await,
        "same attempt recovery",
    );
    assert_eq!(receipt, replay);
    let (second, second_pin, _) = manifest(PARTIAL, &collection, 1);
    let (_, receipt) = safe(
        second
            .run_unit(
                &second_pin,
                &collection,
                store.clone(),
                LedgerManifestUnitRun {
                    unit_index: 1,
                    attempt_id: Uuid::new_v4(),
                    bytes: PARTIAL,
                    parser: &parser,
                    provenance: provenance(),
                    options: OfflineImportOptions::default(),
                },
            )
            .await,
        "partial public commit",
    );
    assert!(!receipt.complete);
    let summary = safe(
        store.ledger_projection(second.batch().batch_id).await,
        "partial projection",
    )
    .latest_receipt_summary()
    .unwrap();
    assert_eq!(summary.success, 1);
    assert_eq!(summary.held, 0);
    assert_eq!(summary.receipted_partial_units, 1);
    assert!(!summary.complete);
    let count: i64 = safe(
        sqlx::query_scalar("SELECT count(*) FROM messages")
            .fetch_one(&owner)
            .await,
        "message count",
    );
    assert_eq!(count, 2, "same ts in different channels must not collide");

    // A byte-different scope artifact with the very same target names/IDs is
    // not the owner-pinned frozen snapshot. The receipt gate rejects its hash.
    let mut changed_plan = serde_json::to_vec(collection.plan()).unwrap();
    changed_plan.push(b' ');
    let changed = safe(
        PinnedPublicCollectionPlan::parse_pinned(&changed_plan, &hash(&changed_plan)),
        "offline rehashed plan",
    );
    let changed_admission = safe(
        PublicImportAdmission::new(&changed, first.target()),
        "rehashed admission",
    );
    let (_, _, prepared) = manifest(COMPLETE, &collection, 0);
    let changed_attempt = Uuid::new_v4();
    safe(
        store
            .begin_ledger_attempt(
                first.batch(),
                &first.units()[0],
                changed_attempt,
                &changed_admission.prepared_sha256(&prepared).unwrap(),
            )
            .await,
        "begin wrong scope pin",
    );
    assert!(
        store
            .commit_public_ledger_attempt(
                first.batch(),
                &first.units()[0],
                changed_attempt,
                prepared,
                &changed_admission
            )
            .await
            .is_err(),
        "same target with different authority plan hash is rejected"
    );
    safe(
        store
            .fail_or_reconcile_ledger_attempt(changed_attempt, LedgerFailureReason::StoreRejected)
            .await,
        "rehashed pin confirmed failure",
    );

    let (_, _, prepared) = manifest(COMPLETE, &collection, 0);
    let admission = safe(
        PublicImportAdmission::new(&collection, first.target()),
        "public admission",
    );
    let pending = Uuid::new_v4();
    safe(
        store
            .begin_ledger_attempt(
                first.batch(),
                &first.units()[0],
                pending,
                &safe(
                    admission.prepared_sha256(&prepared),
                    "public preparation hash",
                ),
            )
            .await,
        "begin interrupted retry",
    );
    let summary = safe(
        store.ledger_projection(first.batch().batch_id).await,
        "pending projection",
    )
    .latest_receipt_summary()
    .unwrap();
    assert_eq!(summary.planned, 1);
    assert!(
        !summary.complete,
        "old complete receipt cannot cover new planned attempt"
    );
    let duplicate = safe(
        store
            .commit_public_ledger_attempt(
                first.batch(),
                &first.units()[0],
                pending,
                prepared,
                &admission,
            )
            .await,
        "same pending attempt restart",
    );
    assert_eq!(duplicate.records[0].status, "duplicate_skip");

    // Owner holds the row before the public transaction attempts FOR SHARE.
    // It commits an archive change while that statement waits. The statement
    // must recheck the changed row and reject before body/audit/receipt writes.
    let (_, _, prepared) = manifest(COMPLETE, &collection, 0);
    let race_attempt = Uuid::new_v4();
    safe(
        store
            .begin_ledger_attempt(
                first.batch(),
                &first.units()[0],
                race_attempt,
                &admission.prepared_sha256(&prepared).unwrap(),
            )
            .await,
        "begin race",
    );
    let mut change = safe(owner.begin().await, "owner race transaction");
    safe(
        sqlx::query("UPDATE channels SET archived=true WHERE id=$1")
            .bind(first.target().channel_id)
            .execute(&mut *change)
            .await,
        "owner archives target",
    );
    let race_store = store.clone();
    let batch = first.batch().clone();
    let unit = first.units()[0].clone();
    let race_admission = admission.clone();
    let task = tokio::spawn(async move {
        race_store
            .commit_public_ledger_attempt(&batch, &unit, race_attempt, prepared, &race_admission)
            .await
    });
    let mut waiting = false;
    for _ in 0..100 {
        waiting = safe(sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM pg_stat_activity WHERE usename='slacklogger_app' AND datname=current_database() AND wait_event_type='Lock' AND query LIKE 'SELECT c.id FROM workspaces w%')")
            .fetch_one(&owner).await, "race wait metadata");
        if waiting {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    safe(change.commit().await, "owner archive commit");
    let raced = safe(
        tokio::time::timeout(Duration::from_secs(10), task).await,
        "bounded race wait",
    );
    assert!(safe(raced, "race task join").is_err());
    assert!(
        waiting,
        "must observe actual lock contention, not only sequential rejection"
    );
    assert!(
        safe(
            store
                .fail_or_reconcile_ledger_attempt(race_attempt, LedgerFailureReason::StoreRejected)
                .await,
            "confirmed race failure"
        )
        .is_none()
    );
    let summary = safe(
        store.ledger_projection(first.batch().batch_id).await,
        "race summary",
    )
    .latest_receipt_summary()
    .unwrap();
    assert_eq!(summary.failed, 1);
    assert!(!summary.complete);
    safe(
        sqlx::query("UPDATE channels SET archived=false WHERE id=$1")
            .bind(first.target().channel_id)
            .execute(&owner)
            .await,
        "restore synthetic channel state",
    );

    // A receipt insert fault occurs after body/inbox/import-audit statements.
    let (fault, fault_pin, _) = manifest(FAULT, &collection, 0);
    let function = format!("public_ledger_fault_{}", Uuid::new_v4().simple());
    safe(sqlx::query(&format!("CREATE FUNCTION {function}() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RAISE EXCEPTION 'synthetic public receipt fault'; END $$"))
        .execute(&owner).await, "create owned receipt fault");
    safe(sqlx::query(&format!("CREATE TRIGGER {function} BEFORE INSERT ON ingestion_ledger_receipts FOR EACH ROW EXECUTE FUNCTION {function}()"))
        .execute(&owner).await, "create owned receipt trigger");
    let failed_attempt = Uuid::new_v4();
    assert!(
        fault
            .run_unit(
                &fault_pin,
                &collection,
                store.clone(),
                LedgerManifestUnitRun {
                    unit_index: 1,
                    attempt_id: failed_attempt,
                    bytes: FAULT,
                    parser: &parser,
                    provenance: provenance(),
                    options: OfflineImportOptions::default()
                }
            )
            .await
            .is_err()
    );
    let absent: bool = safe(sqlx::query_scalar("SELECT NOT EXISTS(SELECT 1 FROM messages WHERE source_ts='1900000001.000001') AND NOT EXISTS(SELECT 1 FROM ingestion_ledger_receipts WHERE attempt_id=$1)")
        .bind(failed_attempt).fetch_one(&owner).await, "fault rollback metadata");
    assert!(absent);
    safe(
        sqlx::query(&format!(
            "DROP TRIGGER {function} ON ingestion_ledger_receipts"
        ))
        .execute(&owner)
        .await,
        "remove only owned fault trigger",
    );
    let failed_summary = safe(
        store.ledger_projection(fault.batch().batch_id).await,
        "fault projection",
    )
    .latest_receipt_summary()
    .unwrap();
    assert!(!failed_summary.complete);
    assert_eq!(failed_summary.failed_units, 1);
    let (_, recovered) = safe(
        fault
            .run_unit(
                &fault_pin,
                &collection,
                store.clone(),
                LedgerManifestUnitRun {
                    unit_index: 1,
                    attempt_id: Uuid::new_v4(),
                    bytes: FAULT,
                    parser: &parser,
                    provenance: provenance(),
                    options: OfflineImportOptions::default(),
                },
            )
            .await,
        "new attempt after terminal fault",
    );
    assert!(recovered.complete);
    let reconciled = safe(
        store
            .fail_or_reconcile_ledger_attempt(
                recovered.attempt_id,
                LedgerFailureReason::CommitOutcomeUnknown,
            )
            .await,
        "commit response loss reconciliation",
    )
    .unwrap();
    assert_eq!(recovered, reconciled);

    deletion_revision_compatibility(&owner, &store, &collection, &parser).await;

    safe(sqlx::query("UPDATE public_collection_target_admissions SET checked_at=clock_timestamp()-interval '2 minutes',fresh_until=clock_timestamp()-interval '1 minute' WHERE channel_id=$1")
        .bind(first.target().channel_id).execute(&owner).await,"expire synthetic capability proof");
    assert!(
        first
            .run_unit(
                &pin,
                &collection,
                store.clone(),
                LedgerManifestUnitRun {
                    unit_index: 1,
                    attempt_id: Uuid::new_v4(),
                    bytes: COMPLETE,
                    parser: &parser,
                    provenance: provenance(),
                    options: OfflineImportOptions::default()
                }
            )
            .await
            .is_err(),
        "expired proof never permits a new receipt"
    );
    safe(sqlx::query("UPDATE public_collection_target_admissions SET checked_at=clock_timestamp(),fresh_until=clock_timestamp()+interval '10 minutes' WHERE channel_id=$1")
        .bind(first.target().channel_id).execute(&owner).await,"owner-only explicit synthetic refresh");

    // Current membership evidence can expire/revoke without altering the frozen
    // plan; it rejects a new import rather than silently expanding/reauthorizing.
    safe(sqlx::query("UPDATE public_collection_target_admissions SET collector_member=false WHERE channel_id=$1")
        .bind(first.target().channel_id).execute(&owner).await, "revoke synthetic collector membership");
    assert!(
        first
            .run_unit(
                &pin,
                &collection,
                store.clone(),
                LedgerManifestUnitRun {
                    unit_index: 1,
                    attempt_id: Uuid::new_v4(),
                    bytes: COMPLETE,
                    parser: &parser,
                    provenance: provenance(),
                    options: OfflineImportOptions::default()
                }
            )
            .await
            .is_err()
    );
    store.pool().close().await;
    owner.close().await;
    // All fixture rows/failure/function evidence are retained. Operator stops
    // only its own PG/Bao fixture after this test; no reset/drop database here.
}
