//! Portable synthetic checks only: the closed lazy pool cannot access a DB.
use archive_adapters::PgStore;
use archive_core::{ArchiveError, SlackTs};
use archive_sources::{
    ImportMapping, LegacyAttachmentMapping, LegacyAuthorColumn, LegacyAuthorKind, LegacyCell,
    LegacyColumnMap, LegacyDecodedRow, LegacyOriginalSource, PreparedLegacyImport,
    convert_legacy_rows, prepare_legacy_import,
};
use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
use uuid::Uuid;

fn prepared(held: bool) -> PreparedLegacyImport {
    let mapping = ImportMapping::single(
        Uuid::from_u128(1),
        Uuid::from_u128(2),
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
            LegacyCell::String(
                if held {
                    "not-a-ts"
                } else {
                    "1700000000.000001"
                }
                .into(),
            ),
            LegacyCell::String("U01SYNTH001".into()),
            LegacyCell::String("synthetic body must not enter lineage".into()),
        ],
    }];
    let batch = convert_legacy_rows(
        &rows,
        Some(&columns),
        &mapping,
        LegacyOriginalSource {
            source_id: Uuid::from_u128(3),
            original_sha256: "a".repeat(64),
            observed_at: SlackTs::parse("1900000000.000001").unwrap(),
        },
    )
    .unwrap();
    prepare_legacy_import(&batch, &mapping).unwrap()
}

async fn closed_store() -> PgStore {
    let pool = PgPoolOptions::new().connect_lazy_with(PgConnectOptions::new());
    pool.close().await;
    PgStore::new(pool, vec![42; 32]).unwrap()
}

#[tokio::test]
async fn converter_marked_full_and_all_held_pages_require_sidecar_before_pool() {
    let store = closed_store().await;
    for held in [false, true] {
        let value = prepared(held);
        assert!(matches!(
            store
                .ingest_import_page(value.page.clone(), value.metadata.clone())
                .await,
            Err(ArchiveError::InvalidInput("conversion_metadata_required"))
        ));
        assert!(matches!(
            store
                .ingest_import_page_scoped(
                    value.page.clone(),
                    value.metadata.clone(),
                    value.scope.clone(),
                    value.source_state.clone(),
                    None,
                )
                .await,
            Err(ArchiveError::InvalidInput("conversion_metadata_required"))
        ));
        assert!(matches!(
            store.ingest_page(value.page.clone()).await,
            Err(ArchiveError::InvalidInput("conversion_metadata_required"))
        ));
        if !held {
            assert!(matches!(
                store.apply_event(value.page.events[0].clone()).await,
                Err(ArchiveError::InvalidInput("conversion_metadata_required"))
            ));
        }
    }
}

#[tokio::test]
async fn empty_and_all_held_conversion_namespace_cannot_omit_all_metadata() {
    let mapping = ImportMapping::single(
        Uuid::from_u128(1),
        Uuid::from_u128(2),
        "T01SYNTH001",
        "C01SYNTH001",
    )
    .unwrap();
    let empty_batch = convert_legacy_rows(
        &[],
        None,
        &mapping,
        LegacyOriginalSource {
            source_id: Uuid::from_u128(3),
            original_sha256: "a".repeat(64),
            observed_at: SlackTs::parse("1900000000.000001").unwrap(),
        },
    )
    .unwrap();
    let empty = prepare_legacy_import(&empty_batch, &mapping).unwrap();
    let store = closed_store().await;
    for mut value in [empty, prepared(true)] {
        assert!(value.page.events.is_empty());
        // There are no emitted IDs and no metadata in the generic page call.
        assert!(matches!(
            store.ingest_page(value.page.clone()).await,
            Err(ArchiveError::InvalidInput("conversion_metadata_required"))
        ));
        // The reserved checkpoint namespace remains evidence of a conversion
        // even after the ordinary metadata loses source-label/held-ID markers.
        value.metadata.source_name = "native-synthetic".into();
        for held in &mut value.metadata.held_records {
            held.event_id = None;
        }
        assert!(matches!(
            store.ingest_import_page(value.page, value.metadata).await,
            Err(ArchiveError::InvalidInput("conversion_metadata_required"))
        ));
    }
}

#[tokio::test]
async fn held_event_hint_and_source_label_independently_fail_closed() {
    let store = closed_store().await;
    let mut value = prepared(true);
    value.metadata.source_name = "native-synthetic".into();
    assert!(matches!(
        store
            .ingest_import_page(value.page.clone(), value.metadata.clone())
            .await,
        Err(ArchiveError::InvalidInput("conversion_metadata_required"))
    ));
    value.metadata.source_name = format!("legacy-source:{}", value.conversion.source_id);
    value.metadata.held_records[0].event_id = None;
    assert!(matches!(
        store.ingest_import_page(value.page, value.metadata).await,
        Err(ArchiveError::InvalidInput("conversion_metadata_required"))
    ));
}

#[tokio::test]
async fn tampered_conversion_metadata_never_reaches_pool() {
    let store = closed_store().await;
    for variant in 0..6 {
        let mut value = prepared(false);
        match variant {
            0 => value.conversion.rows[0].record_index = u64::MAX,
            1 => value.conversion.rows[0].row_ordinal = u64::MAX,
            2 => value.conversion.rows[0].event_id = "legacy:tampered".into(),
            3 => value.conversion.normalized_source_sha256 = "b".repeat(64),
            4 => value.metadata.observed_at = "1900000000.1".into(),
            _ => value.scope.request_kind = "history".into(),
        }
        assert!(matches!(
            store.ingest_prepared_legacy_import(value).await,
            Err(ArchiveError::InvalidInput(_))
        ));
    }
}

#[tokio::test]
async fn source_page_facts_are_validated_before_pool() {
    let store = closed_store().await;
    for variant in 0..3 {
        let mut value = prepared(true);
        match variant {
            0 => value.source_state.enumeration_complete = false,
            1 => value.source_state.source_limited = false,
            _ => value.source_state.source_cursor = Some("synthetic-cursor".into()),
        }
        assert!(matches!(
            store.ingest_prepared_legacy_import(value).await,
            Err(ArchiveError::InvalidInput(
                "invalid_conversion_source_state"
            ))
        ));
    }
}

#[tokio::test]
async fn valid_full_and_all_held_preparations_pass_pure_validation() {
    let store = closed_store().await;
    for held in [false, true] {
        let value = prepared(held);
        assert!(value.source_state.source_limited);
        // Unavailable comes solely from the closed pool, not DTO rejection.
        assert!(matches!(
            store.ingest_prepared_legacy_import(value).await,
            Err(ArchiveError::Unavailable)
        ));
    }
}

#[tokio::test]
async fn detailed_hold_and_origin_tampering_never_reaches_pool() {
    let store = closed_store().await;
    for variant in 0..4 {
        let mut value = prepared(true);
        match variant {
            0 => value.conversion.held[0].reason = "arbitrary source text".into(),
            1 => value.conversion.held[0].column_index = Some(u64::MAX),
            2 => value.conversion.held[0].attachment_index = Some(u64::MAX),
            _ => value
                .conversion
                .xlsx_origins
                .push(archive_core::ImportConversionOrigin {
                    record_index: 0,
                    sheet_index: 0,
                    original_row: u64::MAX,
                }),
        }
        assert!(matches!(
            store.ingest_prepared_legacy_import(value).await,
            Err(ArchiveError::InvalidInput(_))
        ));
    }
}

#[tokio::test]
async fn native_import_identity_and_audit_hash_are_unchanged() {
    use archive_core::{IngestPage, SourceKind};
    use archive_sources::{ImportParser, ImportProvenance};
    use sha2::{Digest, Sha256};
    let bytes = br#"[{"type":"message","ts":"1700000000.000001","user":"U01SYNTH001","text":"synthetic native"}]"#;
    let expected_sha: String = Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    let mapping = ImportMapping::single(
        Uuid::from_u128(1),
        Uuid::from_u128(2),
        "T01SYNTH001",
        "C01SYNTH001",
    )
    .unwrap();
    let batch = ImportParser::default()
        .parse_daily_messages(
            bytes,
            &mapping,
            SourceKind::Import,
            ImportProvenance {
                source_name: "synthetic-native".into(),
                observed_at: "1900000000.000001".into(),
                source_kind: SourceKind::Import,
            },
        )
        .unwrap();
    let metadata = batch.metadata(&mapping).unwrap();
    assert_eq!(metadata.source_file_sha256, expected_sha);
    assert_eq!(
        metadata.event_ids,
        vec![format!("offline:{expected_sha}:00000000")]
    );
    let store = closed_store().await;
    let page = IngestPage {
        workspace_id: mapping.workspace_id,
        channel_id: mapping.channel_id,
        checkpoint_key: "synthetic-native".into(),
        next_cursor: None,
        events: batch.events,
    };
    assert!(matches!(
        store.ingest_import_page(page, metadata).await,
        Err(ArchiveError::Unavailable)
    ));
}

#[test]
fn migration_is_metadata_only_bounded_and_report_cascaded() {
    let sql = include_str!("../../../migrations/0010_conversion_lineage.sql");
    for table in [
        "import_conversion_reports",
        "import_conversion_rows",
        "import_conversion_observations",
    ] {
        assert!(sql.contains(&format!("CREATE TABLE {table}")));
    }
    assert!(sql.contains("REFERENCES import_page_reports(id) ON DELETE CASCADE"));
    assert!(sql.contains("REFERENCES import_conversion_reports(report_id) ON DELETE CASCADE"));
    assert!(sql.contains("record_index bigint NOT NULL CHECK (record_index >= 0)"));
    assert!(sql.contains("row_ordinal bigint NOT NULL CHECK (row_ordinal >= 0)"));
    assert!(sql.contains("attachment_index BETWEEN 0 AND 255"));
    assert!(sql.contains("GRANT SELECT, INSERT ON"));
    assert!(!sql.contains("GRANT ALL"));
    assert!(!sql.contains("GRANT SELECT, INSERT, UPDATE"));
    assert!(!sql.contains("REFERENCES messages"));
    assert!(!sql.contains("REFERENCES files"));
    assert!(!sql.contains("REFERENCES jobs"));
    assert!(!sql.contains("USING heap"));
}

#[test]
fn observation_identity_does_not_replace_immutable_metadata() {
    let first = prepared(false);
    let mut later = first.conversion.clone();
    later.source_id = Uuid::from_u128(99);
    assert_eq!(
        first.conversion.immutable_sha256().unwrap(),
        later.immutable_sha256().unwrap()
    );
    let audit = serde_json::to_string(&first.conversion).unwrap();
    assert!(!audit.contains("synthetic body must not enter lineage"));
    assert_eq!(first.conversion.rows[0].row_ordinal, 42);
    assert_eq!(first.conversion.rows[0].record_index, 0);
}
