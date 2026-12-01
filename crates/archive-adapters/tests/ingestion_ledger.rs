//! Actual DB proof requires a separately approved NEW UNSEEDED PG17/TDE lane.
//! Never reset a previous lane. All fixtures remain. Secret errors are redacted.
#[path = "../../../apps/slacklogger/tests/support/d0_isolation.rs"]
mod d0_isolation;
use archive_adapters::{
    LedgerBatch, LedgerFailureReason, LedgerImportStore, LedgerObservation, LedgerPreparedPage,
    LedgerUnit, PgStore,
};
use archive_core::{ImportScope, ImportSourcePageState, IngestPage, SourceKind};
use archive_sources::{
    ImportMapping, ImportParser, ImportProvenance, OfflineImportOptions, offline_import_identity,
};
use sha2::{Digest, Sha256};
use sqlx::{
    ConnectOptions, PgPool,
    postgres::{PgConnectOptions, PgPoolOptions},
};
use std::{str::FromStr, time::Duration};
use uuid::Uuid;
fn safe<T, E>(result: Result<T, E>, label: &'static str) -> T {
    match result {
        Ok(v) => v,
        Err(_) => panic!("{label}"),
    }
}
const INPUT:&[u8]=br#"[{"type":"message","ts":"1900000000.000001","user":"U_SYN_A","text":"synthetic ledger body"},{"type":"message","ts":"invalid","user":"U_SYN_A","text":"held synthetic ledger"}]"#;
const INPUT2:&[u8]=br#"[{"type":"message","ts":"1900000001.000001","user":"U_SYN_A","text":"later synthetic source"},{"type":"message","ts":"invalid","user":"U_SYN_A","text":"later held synthetic"}]"#;
fn mapping() -> ImportMapping {
    safe(
        ImportMapping::single(Uuid::from_u128(2), Uuid::from_u128(3), "T_SYN_A", "C_SYN_A"),
        "mapping",
    )
}
fn prepare() -> LedgerPreparedPage {
    prepare_for(INPUT)
}
fn prepare_for(input: &[u8]) -> LedgerPreparedPage {
    let m = mapping();
    let p = ImportParser::default();
    let i = safe(
        offline_import_identity(
            input,
            &p,
            &m,
            SourceKind::Import,
            OfflineImportOptions::default(),
        ),
        "identity",
    );
    let parsed = safe(
        p.parse(
            input,
            &m,
            SourceKind::Import,
            safe(
                ImportProvenance::new(
                    "synthetic-ledger",
                    "2026-10-04T00:00:00Z",
                    SourceKind::Import,
                ),
                "provenance",
            ),
        ),
        "parse",
    );
    let metadata = safe(parsed.metadata(&m), "metadata");
    let scope = safe(
        ImportScope::new(
            i.checkpoint_key.clone(),
            "T_SYN_A",
            "C_SYN_A",
            "offline_file",
            None,
            None,
            None,
        ),
        "scope",
    );
    LedgerPreparedPage::Native {
        page: IngestPage {
            workspace_id: m.workspace_id,
            channel_id: m.channel_id,
            checkpoint_key: i.checkpoint_key,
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
    }
}
async fn open() -> (PgPool, PgStore) {
    assert_eq!(
        std::env::var("SLACKLOGGER_MODE").ok().as_deref(),
        Some("d0"),
        "D0 required"
    );
    assert_eq!(
        std::env::var("SLACKLOGGER_D0_ISOLATED_LEDGER_TEST")
            .ok()
            .as_deref(),
        Some("1"),
        "explicit lane approval required"
    );
    safe(
        d0_isolation::require(),
        "private namespace and artifact proof required",
    ); // Before URL reads.
    let connect = |name: &str, role: &str| {
        let value = safe(std::env::var(name), "test URL required");
        let options =
            safe(PgConnectOptions::from_str(&value), "test URL shape").disable_statement_logging();
        assert!(
            options.get_socket().is_none()
                && options.get_host() == "127.0.0.1"
                && options.get_port() == 55435
                && options.get_database() == Some("slacklogger_tde_test")
                && options.get_username() == role,
            "isolated target only"
        );
        options
    };
    let owner = safe(
        PgPoolOptions::new()
            .max_connections(2)
            .acquire_timeout(Duration::from_secs(5))
            .connect_with(connect("TEST_DATABASE_URL", "slacklogger_owner"))
            .await,
        "owner connect",
    );
    let profile:bool=safe(sqlx::query_scalar("SELECT current_setting('server_version_num')::int BETWEEN 170000 AND 179999 AND current_setting('default_table_access_method')='tde_heap' AND current_setting('pg_tde.enforce_encryption')='on' AND current_setting('pg_tde.wal_encrypt')='on' AND EXISTS(SELECT 1 FROM pg_extension WHERE extname='pg_tde')").fetch_one(&owner).await,"TDE profile");
    assert!(profile);
    for table in [
        "workspaces",
        "channels",
        "collection_targets",
        "messages",
        "event_inbox",
        "ingest_checkpoints",
        "import_page_reports",
        "import_scopes",
        "ingestion_ledger_batches",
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
                "fresh row probe",
            );
            assert_eq!(
                count, 0,
                "NEW UNSEEDED lane required; never reset existing data"
            );
        }
    }
    safe(PgStore::migrate(&owner).await, "fresh migrate");
    let app = safe(
        PgPoolOptions::new()
            .max_connections(3)
            .connect_with(connect("TEST_APP_DATABASE_URL", "slacklogger_app"))
            .await,
        "app connect",
    );
    let limited:bool=safe(sqlx::query_scalar("SELECT NOT rolsuper AND NOT rolbypassrls AND NOT rolinherit AND NOT rolcreatedb AND NOT rolcreaterole AND NOT EXISTS(SELECT 1 FROM pg_auth_members m WHERE m.member=r.oid) AND NOT pg_has_role(current_user,'slacklogger_owner','MEMBER') AND NOT EXISTS(SELECT 1 FROM pg_database d WHERE d.datname=current_database() AND d.datdba=r.oid) FROM pg_roles r WHERE rolname=current_user").fetch_one(&app).await,"app privilege proof");
    assert!(limited);
    safe(sqlx::query("INSERT INTO workspaces(id,slack_team_id,display_name,state,policy_generation) VALUES($1,'T_SYN_A','Synthetic ledger','enabled',0)").bind(Uuid::from_u128(2)).execute(&owner).await,"seed workspace");
    safe(sqlx::query("INSERT INTO channels(id,workspace_id,slack_channel_id,name,kind,collected) VALUES($1,$2,'C_SYN_A','synthetic-ledger','public',true)").bind(Uuid::from_u128(3)).bind(Uuid::from_u128(2)).execute(&owner).await,"seed channel");
    safe(sqlx::query("INSERT INTO collection_targets(workspace_id,channel_id,approved_scope,enabled) VALUES($1,$2,'messages',true)").bind(Uuid::from_u128(2)).bind(Uuid::from_u128(3)).execute(&owner).await,"seed target");
    (owner, safe(PgStore::new(app, vec![42; 32]), "store"))
}
fn unit(index: i64) -> LedgerUnit {
    LedgerUnit {
        unit_id: Uuid::new_v4(),
        unit_index: index,
        original_source_sha256: Sha256::digest(if index == 1 { INPUT } else { INPUT2 })
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect(),
        observations: (0..2)
            .map(|i| LedgerObservation {
                observation_id: format!(
                    "{}",
                    if index == 1 {
                        if i == 0 { 'a' } else { 'b' }
                    } else {
                        if i == 0 { 'c' } else { 'd' }
                    }
                )
                .repeat(64),
                coordinate_sha256: format!(
                    "{}",
                    if index == 1 {
                        if i == 0 { 'e' } else { 'f' }
                    } else {
                        if i == 0 { '1' } else { '2' }
                    }
                )
                .repeat(64),
                original_ordinal: i,
                record_index: i,
            })
            .collect(),
    }
}
async fn count(owner: &PgPool, table: &str) -> i64 {
    safe(
        sqlx::query_scalar(&format!("SELECT count(*) FROM {table}"))
            .fetch_one(owner)
            .await,
        "metadata count",
    )
}
#[tokio::test]
#[ignore = "NEW UNSEEDED approved private Linux PG17/pg_tde lane required; never existing DB"]
async fn actual_offline_ledger_crash_resume_replay_additional_batch_and_held() {
    let (owner, store) = open().await;
    let batch = LedgerBatch {
        batch_id: Uuid::new_v4(),
        manifest_sha256: "1".repeat(64),
        manifest_batch_id: "synthetic-initial".into(),
        database_target_sha256: safe(
            store.ledger_database_target_sha256().await,
            "target identity",
        ),
        workspace_id: Uuid::from_u128(2),
        channel_id: Uuid::from_u128(3),
        parser_revision: ImportParser::default().parser_revision().into(),
        converter_revision: None,
        mapping_revision: "synthetic-approved-v1".into(),
        mapping_evidence_sha256: "2".repeat(64),
        unit_count: 2,
        observation_count: 4,
    };
    let u = unit(1);
    let before = Uuid::new_v4();
    let prepared = prepare();
    safe(
        store
            .begin_ledger_attempt(
                &batch,
                &u,
                before,
                &safe(prepared.prepared_sha256(), "prepared hash"),
            )
            .await,
        "begin interrupted",
    );
    // Test-owned receipt fault fires AFTER inbox/body/audit/checkpoint statements,
    // BEFORE COMMIT, proving the real transaction rolls them back together.
    let suffix = Uuid::new_v4().simple().to_string();
    let name = format!("ledger_fault_{suffix}");
    safe(sqlx::query(&format!("CREATE FUNCTION {name}() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RAISE EXCEPTION 'synthetic receipt fault'; END $$")).execute(&owner).await,"create owned fault function");
    safe(sqlx::query(&format!("CREATE TRIGGER {name} BEFORE INSERT ON ingestion_ledger_receipts FOR EACH ROW EXECUTE FUNCTION {name}()")).execute(&owner).await,"create owned fault trigger");
    assert!(
        store
            .commit_ledger_attempt(&batch, &u, before, prepared)
            .await
            .is_err()
    );
    for table in [
        "messages",
        "event_inbox",
        "ingest_checkpoints",
        "import_page_reports",
        "import_scopes",
        "ingestion_ledger_receipts",
    ] {
        assert_eq!(count(&owner, table).await, 0, "atomic rollback");
    }
    safe(
        sqlx::query(&format!("DROP TRIGGER {name} ON ingestion_ledger_receipts"))
            .execute(&owner)
            .await,
        "remove only owned trigger",
    );
    assert!(
        safe(
            store
                .fail_or_reconcile_ledger_attempt(before, LedgerFailureReason::CommitOutcomeUnknown)
                .await,
            "reconcile before commit"
        )
        .is_none()
    );
    let current = safe(
        store.ledger_projection(batch.batch_id).await,
        "failed projection",
    );
    assert_eq!(current.scanned_through, 1);
    assert_eq!(current.db_receipted_through, 0);
    assert!(
        current
            .current_observations()
            .unwrap()
            .iter()
            .all(|r| r.status == "failed")
    );
    // Resume with new attempt after a proved failure; actual public runner uses
    // LedgerImportStore -> the actual PgStore transaction, not a model/mock DB.
    let attempt = Uuid::new_v4();
    let mut adapter = LedgerImportStore {
        store: store.clone(),
        batch: batch.clone(),
        unit: u.clone(),
        attempt_id: attempt,
        last_receipt: None,
    };
    let run = safe(
        adapter
            .run_offline_import(
                INPUT,
                &ImportParser::default(),
                &mapping(),
                safe(
                    ImportProvenance::new(
                        "synthetic-ledger",
                        "2026-10-04T00:00:00Z",
                        SourceKind::Import,
                    ),
                    "provenance",
                ),
                OfflineImportOptions::default(),
            )
            .await,
        "actual offline runner",
    );
    assert_eq!(run.ingest.applied, 1);
    assert_eq!(run.records_held, 1);
    assert!(!run.complete);
    let receipt = adapter.last_receipt.unwrap();
    assert_eq!(receipt.records[0].status, "success");
    assert_eq!(receipt.records[1].status, "held");
    // Lost response/file write after COMMIT: reconcile the same attempt, don't
    // re-ingest; original failure remains separate and append-only.
    let recovered = safe(
        store
            .fail_or_reconcile_ledger_attempt(attempt, LedgerFailureReason::CommitOutcomeUnknown)
            .await,
        "after commit recovery",
    )
    .unwrap();
    assert_eq!(receipt, recovered);
    assert_eq!(count(&owner, "ingestion_ledger_receipts").await, 1);
    assert_eq!(count(&owner, "messages").await, 1);
    // Same attempt is replayed without another ingest. New attempt re-ingests
    // idempotently and records duplicate_skip only from the DB outcome.
    let same = safe(
        store
            .commit_ledger_attempt(&batch, &u, attempt, prepare())
            .await,
        "same attempt replay",
    );
    assert_eq!(same, receipt);
    let replay = Uuid::new_v4();
    let p = prepare();
    safe(
        store
            .begin_ledger_attempt(&batch, &u, replay, &p.prepared_sha256().unwrap())
            .await,
        "begin replay",
    );
    let replay = safe(
        store.commit_ledger_attempt(&batch, &u, replay, p).await,
        "replay commit",
    );
    assert_eq!(replay.records[0].status, "duplicate_skip");
    assert_eq!(replay.records[1].status, "held");
    // A different immutable manifest gets its own lineage receipt even with
    // identical content. No global success sum is presented as unique posts.
    let mut later = batch.clone();
    later.batch_id = Uuid::new_v4();
    later.manifest_sha256 = "3".repeat(64);
    later.unit_count = 1;
    later.observation_count = 2;
    let id = Uuid::new_v4();
    let p = prepare();
    safe(
        store
            .begin_ledger_attempt(&later, &u, id, &p.prepared_sha256().unwrap())
            .await,
        "later batch begin",
    );
    let r = safe(
        store.commit_ledger_attempt(&later, &u, id, p).await,
        "later batch commit",
    );
    assert_eq!(r.records[0].status, "duplicate_skip");
    assert_eq!(count(&owner, "messages").await, 1);
    // Failed second unit advances scan only. A retry records held observations
    // and recovers the contiguous receipted boundary without claiming complete.
    let second = unit(2);
    let failed = Uuid::new_v4();
    let mut rejected = LedgerImportStore {
        store: store.clone(),
        batch: batch.clone(),
        unit: second.clone(),
        attempt_id: failed,
        last_receipt: None,
    };
    let rejected = rejected
        .run_offline_import(
            INPUT2,
            &ImportParser::default(),
            &mapping(),
            safe(
                ImportProvenance::new(
                    "synthetic-ledger",
                    "2026-10-04T00:00:00Z",
                    SourceKind::Import,
                ),
                "provenance",
            ),
            OfflineImportOptions {
                max_records: 1,
                ..OfflineImportOptions::default()
            },
        )
        .await;
    assert!(rejected.is_err());
    let projection = safe(
        store.ledger_projection(batch.batch_id).await,
        "partial boundary",
    );
    assert_eq!(projection.scanned_through, 2);
    assert_eq!(projection.db_receipted_through, 1);
    let id = Uuid::new_v4();
    let p = prepare_for(INPUT2);
    safe(
        store
            .begin_ledger_attempt(&batch, &second, id, &p.prepared_sha256().unwrap())
            .await,
        "second retry",
    );
    safe(
        store.commit_ledger_attempt(&batch, &second, id, p).await,
        "second retry commit",
    );
    let projection = safe(
        store.ledger_projection(batch.batch_id).await,
        "final projection",
    );
    assert_eq!(projection.scanned_through, 2);
    assert_eq!(projection.db_receipted_through, 2);
    assert_eq!(projection.current_observations().unwrap().len(), 4);
    assert_eq!(projection.unregistered_observation_count().unwrap(), 0);
    assert!(projection.receipts.iter().all(|r| !r.complete));
    assert_eq!(count(&owner, "messages").await, 2);
    assert_eq!(count(&owner, "ingestion_ledger_failures").await, 2); // old failures retained
    // No teardown deletes. Sole lane operator stops its own PG/Bao afterward.
    store.pool().close().await;
    owner.close().await;
}
