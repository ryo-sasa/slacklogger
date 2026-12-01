//! Synthetic metadata-only preflight and shared runner preparation regressions.
use archive_core::{ArchiveError, SourceKind};
use archive_sources::{
    HoldReason, ImportMapping, ImportParser, ImportProvenance, ImportRunError, MockImportStore,
    OfflineImportOptions, SourceError, preflight_offline_import, run_offline_import,
};
use serde_json::{Value, json};
use uuid::Uuid;

fn mapping() -> ImportMapping {
    ImportMapping::single(Uuid::from_u128(1), Uuid::from_u128(2), "T_SYN", "C_SYN").unwrap()
}

fn provenance() -> ImportProvenance {
    ImportProvenance::new("SECRET_SOURCE_PATH", "2026-10-03", SourceKind::Import).unwrap()
}

fn message() -> Value {
    json!({"type":"message", "user":"U_SECRET", "ts":"1700000000.000001",
        "text":"SECRET_BODY", "files":[{"id":"F_SECRET", "name":"SECRET_FILENAME",
        "mimetype":"text/plain", "size":4, "url_private":"https://SECRET_URL"}]})
}

fn inspect(rows: &[Value]) -> archive_sources::OfflineImportPreflightReport {
    preflight_offline_import(
        &serde_json::to_vec(rows).unwrap(),
        &ImportParser::default(),
        &mapping(),
        provenance(),
        OfflineImportOptions::default(),
    )
    .unwrap()
}

#[test]
fn complete_format_is_not_live_authorization_or_production_approval() {
    let report = inspect(&[message()]);
    assert_eq!(report.records_seen, 1);
    assert_eq!(report.events_emitted, 1);
    assert!(report.format_complete && !report.format_partial);
    assert!(!report.database_target_verified);
    assert!(!report.authorization_verified);
    assert!(!report.production_approved);
    assert_eq!(report.database_writes, 0);
    for output in [
        serde_json::to_string(&report).unwrap(),
        format!("{report:?}"),
    ] {
        assert!(!output.contains("SECRET"));
        assert!(!output.contains("https://"));
    }
}

#[test]
fn unresolved_and_whole_row_holds_are_distinct_and_partial() {
    let mut unresolved = message();
    unresolved["files"] = json!([{"id":"F_SECRET"}, {"id":"F_OTHER", "mode":"tombstone"}]);
    let mut held = message();
    held["subtype"] = json!("SECRET_UNSUPPORTED");
    held["event_id"] = json!("SECRET_EVENT_HINT");
    let report = inspect(&[message(), unresolved, held]);
    assert_eq!(report.records_seen, 3);
    assert_eq!(report.events_emitted, 2);
    assert_eq!(report.records_held, 1);
    assert_eq!(report.records_with_unresolved_attachments, 1);
    assert_eq!(report.attachments_unresolved, 2);
    assert_eq!(
        report.held_by_reason.get(&HoldReason::UnknownSubtype),
        Some(&1)
    );
    assert!(report.format_partial && !report.format_complete);
    assert!(!serde_json::to_string(&report).unwrap().contains("SECRET"));
}

#[test]
fn scope_alias_contradiction_is_held_without_guessing_target() {
    for key in ["team", "team_id", "channel", "channel_id"] {
        let mut row = message();
        row["team"] = json!("T_SYN");
        row["team_id"] = json!("T_SYN");
        row["channel"] = json!("C_SYN");
        row["channel_id"] = json!("C_SYN");
        row[key] = json!("SECRET_OTHER_SCOPE");
        let report = inspect(&[row]);
        assert_eq!(report.events_emitted, 0);
        assert_eq!(
            report.held_by_reason.get(&HoldReason::DisallowedChannel),
            Some(&1)
        );
        assert!(report.format_partial);
    }
}

#[tokio::test]
async fn preflight_and_runner_share_validation_identity_and_coverage() {
    let mut unresolved = message();
    unresolved["files"] = json!([{"id":"F_SECRET"}]);
    let bytes = serde_json::to_vec(&[message(), unresolved]).unwrap();
    let before = bytes.clone();
    let preflight = preflight_offline_import(
        &bytes,
        &ImportParser::default(),
        &mapping(),
        provenance(),
        OfflineImportOptions::default(),
    )
    .unwrap();
    let mut store = MockImportStore::default();
    assert!(store.committed_pages().is_empty());
    let committed = run_offline_import(
        &bytes,
        &mut store,
        &ImportParser::default(),
        &mapping(),
        provenance(),
        OfflineImportOptions::default(),
    )
    .await
    .unwrap();
    assert_eq!(bytes, before);
    assert_eq!(preflight.identity, committed.identity);
    assert_eq!(preflight.records_seen, committed.records_seen);
    assert_eq!(preflight.events_emitted, committed.events_emitted);
    assert_eq!(preflight.records_held, committed.records_held);
    assert_eq!(
        preflight.records_with_unresolved_attachments,
        committed.records_with_unresolved_attachments
    );
    assert_eq!(
        preflight.attachments_unresolved,
        committed.attachments_unresolved
    );
    assert_eq!(preflight.held_by_reason, committed.held_by_reason);
    assert_eq!(preflight.format_complete, committed.complete);
    assert_eq!(preflight.database_writes, 0);
    assert_eq!(committed.pages_committed, 1);
    assert_eq!(store.committed_pages().len(), 1);
}

#[tokio::test]
async fn invalid_mapping_and_bounds_fail_before_store_and_match_dry_run() {
    let bytes = serde_json::to_vec(&[message()]).unwrap();
    let mut bad = mapping();
    bad.allowed_channel_ids.clear();
    let mut store = MockImportStore::default();
    assert!(
        preflight_offline_import(
            &bytes,
            &ImportParser::default(),
            &bad,
            provenance(),
            OfflineImportOptions::default()
        )
        .is_err()
    );
    assert!(
        run_offline_import(
            &bytes,
            &mut store,
            &ImportParser::default(),
            &bad,
            provenance(),
            OfflineImportOptions::default()
        )
        .await
        .is_err()
    );
    assert!(store.committed_pages().is_empty());
    let limits = OfflineImportOptions {
        max_input_bytes: bytes.len() - 1,
        ..OfflineImportOptions::default()
    };
    assert!(matches!(
        preflight_offline_import(
            &bytes,
            &ImportParser::default(),
            &mapping(),
            provenance(),
            limits
        ),
        Err(ImportRunError::Source(SourceError::InputTooLarge))
    ));
    assert!(matches!(
        run_offline_import(
            &bytes,
            &mut store,
            &ImportParser::default(),
            &mapping(),
            provenance(),
            limits
        )
        .await,
        Err(ImportRunError::Source(SourceError::InputTooLarge))
    ));
    assert!(store.committed_pages().is_empty());
    let too_many = serde_json::to_vec(&vec![message(); 1001]).unwrap();
    assert!(matches!(
        preflight_offline_import(
            &too_many,
            &ImportParser::default(),
            &mapping(),
            provenance(),
            OfflineImportOptions::default()
        ),
        Err(ImportRunError::Source(SourceError::RecordLimitExceeded))
    ));
}

#[test]
fn empty_input_has_only_format_completeness_not_production_admission() {
    let report = inspect(&[]);
    assert_eq!(report.records_seen, 0);
    assert!(report.format_complete);
    assert!(!report.production_approved);
    assert!(!report.authorization_verified);
}

#[tokio::test]
async fn conversion_marker_or_all_held_legacy_hint_cannot_drop_sidecar() {
    let mut held = message();
    held["subtype"] = json!("SECRET_UNSUPPORTED");
    held["event_id"] = json!("legacy:SECRET_HINT");
    for (rows, label) in [
        (
            vec![message()],
            "legacy-source:00000000-0000-0000-0000-000000000001",
        ),
        (vec![held], "SECRET_SOURCE_PATH"),
        (
            Vec::new(),
            "legacy-source:00000000-0000-0000-0000-000000000001",
        ),
    ] {
        let bytes = serde_json::to_vec(&rows).unwrap();
        let source = ImportProvenance::new(label, "2026-10-03", SourceKind::Import).unwrap();
        let mut store = MockImportStore::default();
        for result in [
            preflight_offline_import(
                &bytes,
                &ImportParser::default(),
                &mapping(),
                source.clone(),
                OfflineImportOptions::default(),
            )
            .map(|_| ()),
            run_offline_import(
                &bytes,
                &mut store,
                &ImportParser::default(),
                &mapping(),
                source,
                OfflineImportOptions::default(),
            )
            .await
            .map(|_| ()),
        ] {
            assert!(matches!(
                result,
                Err(ImportRunError::Parse(ArchiveError::InvalidInput(
                    "conversion_sidecar_required"
                )))
            ));
        }
        assert!(store.committed_pages().is_empty());
    }
}
