use super::*;

fn projection(complete: bool) -> LedgerProjection {
    let batch = LedgerBatch {
        batch_id: Uuid::from_u128(1),
        manifest_sha256: "a".repeat(64),
        manifest_batch_id: "synthetic-public".into(),
        database_target_sha256: "b".repeat(64),
        workspace_id: Uuid::from_u128(2),
        channel_id: Uuid::from_u128(3),
        parser_revision: "native-v1".into(),
        converter_revision: None,
        mapping_revision: "mapping-v1".into(),
        mapping_evidence_sha256: "c".repeat(64),
        unit_count: 1,
        observation_count: 1,
    };
    let unit = LedgerUnit {
        unit_id: Uuid::from_u128(4),
        unit_index: 1,
        original_source_sha256: "d".repeat(64),
        observations: vec![LedgerObservation {
            observation_id: "e".repeat(64),
            coordinate_sha256: "f".repeat(64),
            original_ordinal: 0,
            record_index: 0,
        }],
    };
    let attempt = Uuid::from_u128(5);
    let receipt = LedgerReceipt {
        attempt_id: attempt,
        batch_id: batch.batch_id,
        unit_id: unit.unit_id,
        report_id: Uuid::from_u128(6),
        checkpoint_key: "synthetic".into(),
        source_sha256: unit.original_source_sha256.clone(),
        normalized_page_sha256: "0".repeat(64),
        ingest: IngestReport {
            applied: 1,
            ..IngestReport::default()
        },
        complete,
        records: vec![LedgerRecordReceipt {
            observation_id: "e".repeat(64),
            coordinate_sha256: "f".repeat(64),
            original_ordinal: 0,
            record_index: 0,
            event_id: Some("synthetic-event".into()),
            normalized_event_sha256: Some("1".repeat(64)),
            status: "success".into(),
            store_outcome: Some(ApplyOutcome::Applied),
            reason: None,
        }],
    };
    LedgerProjection {
        batch,
        units: vec![unit.clone()],
        attempts: vec![
            serde_json::json!({"attempt_id":attempt,"unit_id":unit.unit_id,"attempt_order":1,"failure_reason":null}),
        ],
        receipts: vec![receipt],
        scanned_through: 1,
        db_receipted_through: 1,
    }
}

#[test]
fn unresolved_attachment_only_partial_never_becomes_complete() {
    let partial = projection(false).latest_receipt_summary().unwrap();
    assert_eq!(partial.success, 1);
    assert_eq!(partial.held, 0);
    assert_eq!(partial.receipted_partial_units, 1);
    assert!(!partial.complete);
    assert!(projection(true).latest_receipt_summary().unwrap().complete);
}

#[test]
fn latest_attempt_order_not_clock_or_vector_order_controls_completion() {
    let mut p = projection(true);
    let unit = p.units[0].unit_id;
    p.attempts.insert(
        0,
        serde_json::json!({"attempt_id":Uuid::from_u128(8),"unit_id":unit,
        "attempt_order":2,"started_at":"1900-01-01T00:00:00Z","failure_reason":null}),
    );
    let s = p.latest_receipt_summary().unwrap();
    assert_eq!(s.planned, 1);
    assert!(!s.complete);
    p.attempts[0]["failure_reason"] = "commit_outcome_unknown".into();
    let s = p.latest_receipt_summary().unwrap();
    assert_eq!(s.failed, 1);
    assert!(!s.complete);
}

#[test]
fn held_inconsistent_or_unregistered_observations_fail_closed() {
    let mut p = projection(true);
    p.receipts[0].records[0].status = "held".into();
    p.receipts[0].records[0].store_outcome = Some(ApplyOutcome::Uncertain);
    p.receipts[0].ingest = IngestReport {
        uncertain: 1,
        ..IngestReport::default()
    };
    assert!(!p.latest_receipt_summary().unwrap().complete);
    p.receipts[0].records[0].original_ordinal = 99;
    assert!(p.latest_receipt_summary().is_err());
    let mut p = projection(true);
    p.batch.observation_count = 2;
    let s = p.latest_receipt_summary().unwrap();
    assert_eq!(s.unregistered, 1);
    assert!(!s.complete);
    let mut p = projection(true);
    p.attempts[0]["failure_reason"] = "store_rejected".into();
    assert!(p.latest_receipt_summary().is_err());
}

#[test]
fn empty_native_unit_still_requires_latest_complete_receipt_and_no_unknown_outcome() {
    let mut p = projection(true);
    p.batch.observation_count = 0;
    p.units[0].observations.clear();
    p.receipts[0].records.clear();
    p.receipts[0].ingest = IngestReport::default();
    assert!(p.latest_receipt_summary().unwrap().complete);
    p.receipts[0].complete = false;
    assert!(!p.latest_receipt_summary().unwrap().complete);
    p.receipts[0].complete = true;
    p.attempts.push(
        serde_json::json!({"attempt_id":Uuid::from_u128(10),"unit_id":p.units[0].unit_id,
        "attempt_order":2,"failure_reason":"commit_outcome_unknown"}),
    );
    let summary = p.latest_receipt_summary().unwrap();
    assert_eq!(summary.failed_units, 1);
    assert!(!summary.complete);
}

#[test]
fn success_label_cannot_hide_uncertain_outcome_or_inconsistent_ingest_counts() {
    let mut p = projection(true);
    p.receipts[0].records[0].store_outcome = Some(ApplyOutcome::Uncertain);
    assert!(p.latest_receipt_summary().is_err());
    let mut p = projection(true);
    p.receipts[0].ingest.applied = 2;
    assert!(p.latest_receipt_summary().is_err());
}
