//! Explicit v5 parser contracts with synthetic input only. These checks do not
//! prove store version ordering or tombstone behavior; parent verifies that in DB.
use archive_core::{Change, SourceKind};
use archive_sources::{
    DEFAULT_PARSER_REVISION, HoldReason, ImportBatch, ImportMapping, ImportParser,
    ImportProvenance, ImportRunError, OfflineImportOptions, PUBLIC_IMPORT_PARSER_REVISION,
    SourceError, offline_import_identity,
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use uuid::Uuid;

const BIRTH: &str = "1700000000.000001";
const EDIT: &str = "1700000001.000001";
const DELETE: &str = "1700000002.000001";

fn mapping() -> ImportMapping {
    ImportMapping::single(Uuid::from_u128(1), Uuid::from_u128(2), "T_SYN", "C_SYN").unwrap()
}

fn parser() -> ImportParser {
    ImportParser::new(PUBLIC_IMPORT_PARSER_REVISION).unwrap()
}

fn deletion() -> Value {
    json!({"type":"message","subtype":"message_deleted","hidden":true,
        "team_id":"T_SYN","channel":"C_SYN","deleted_ts":BIRTH})
}

fn parse(value: &Value, kind: SourceKind, observed_at: &str) -> ImportBatch {
    parser()
        .parse(
            &serde_json::to_vec(value).unwrap(),
            &mapping(),
            kind,
            ImportProvenance::new("synthetic/deletions.json", observed_at, kind).unwrap(),
        )
        .unwrap()
}

fn held(value: &Value, reason: HoldReason) {
    for kind in [SourceKind::Event, SourceKind::History, SourceKind::Import] {
        let batch = parse(value, kind, "2999-01-01T00:00:00Z");
        assert!(batch.events.is_empty());
        assert_eq!(batch.held.len(), 1);
        assert_eq!(batch.held[0].record_index, 0);
        assert_eq!(batch.held[0].reason, reason);
        assert_eq!(batch.report.held_by_reason[&reason], 1);
        assert_eq!(batch.report.coverage.records_seen, 1);
        assert_eq!(batch.report.coverage.records_held, 1);
        assert!(!batch.report.coverage.complete);
        let metadata = batch.metadata(&mapping()).unwrap();
        assert!(metadata.partial && !metadata.complete);
    }
}

#[test]
fn documented_deletion_keeps_removed_message_identity_and_uses_explicit_event_time_as_version() {
    // Shape/timestamps from the official message_deleted example, with only
    // synthetic scope IDs: https://docs.slack.dev/reference/events/message/message_deleted
    let value = json!({"type":"message","subtype":"message_deleted","hidden":true,
        "channel":"C_SYN","deleted_ts":"1358878749.000002","ts":"1358878755.000001"});
    let bytes = serde_json::to_vec(&value).unwrap();
    let batch = parser()
        .parse_event(
            &bytes,
            &mapping(),
            ImportProvenance::new("synthetic/event.json", "2099", SourceKind::Event).unwrap(),
        )
        .unwrap();
    assert_eq!(PUBLIC_IMPORT_PARSER_REVISION, "slack-standard-offline-v5");
    assert_eq!(batch.report.parser_revision, PUBLIC_IMPORT_PARSER_REVISION);
    assert!(batch.report.coverage.complete);
    assert_eq!(batch.events.len(), 1);
    let event = &batch.events[0];
    assert!(matches!(event.change, Change::Delete));
    assert_eq!(event.source.team_id, "T_SYN");
    assert_eq!(event.source.channel_id, "C_SYN");
    assert_eq!(event.source.ts.as_str(), "1358878749.000002");
    assert_eq!(event.source_version.as_str(), "1358878755.000001");
    assert_eq!(
        batch.report.coverage.first_source_ts,
        Some(event.source.ts.clone())
    );
    assert_eq!(
        batch.report.coverage.last_source_ts,
        Some(event.source.ts.clone())
    );
    batch.metadata(&mapping()).unwrap();
}

#[test]
fn parsed_edit_then_delete_has_the_same_source_and_a_later_delete_version() {
    let mut deleted = deletion();
    deleted["ts"] = json!(DELETE);
    let value = json!([
        {"type":"message","subtype":"message_changed","channel":"C_SYN",
            "ts":"1900000000.000001","message":{"user":"U_SYN",
                "text":"SYNTHETIC_EDIT_BODY","ts":BIRTH,"edited":{"ts":EDIT}}},
        deleted
    ]);
    let bytes = serde_json::to_vec(&value).unwrap();
    let batch = parser()
        .parse_daily_messages(
            &bytes,
            &mapping(),
            SourceKind::Import,
            ImportProvenance::new("synthetic/day.json", "2099", SourceKind::Import).unwrap(),
        )
        .unwrap();
    assert_eq!(batch.events.len(), 2);
    assert!(batch.held.is_empty());
    assert!(matches!(batch.events[0].change, Change::Upsert { .. }));
    assert!(matches!(batch.events[1].change, Change::Delete));
    assert_eq!(batch.events[0].source, batch.events[1].source);
    assert_eq!(batch.events[0].source.ts.as_str(), BIRTH);
    assert_eq!(batch.events[0].source_version.as_str(), EDIT);
    assert_eq!(batch.events[1].source_version.as_str(), DELETE);
    assert!(batch.events[1].source_version > batch.events[0].source_version);
    assert!(batch.report.coverage.complete);
    batch.metadata(&mapping()).unwrap();
}

#[test]
fn only_explicit_valid_ts_or_event_ts_is_a_delete_version_and_equal_birth_is_allowed() {
    for fields in [
        json!({"ts":DELETE}),
        json!({"event_ts":DELETE}),
        json!({"ts":DELETE,"event_ts":DELETE}),
        json!({"ts":BIRTH}),
        json!({"event_ts":BIRTH}),
    ] {
        let mut value = deletion();
        value
            .as_object_mut()
            .unwrap()
            .extend(fields.as_object().unwrap().clone());
        let expected = fields
            .get("ts")
            .or_else(|| fields.get("event_ts"))
            .unwrap()
            .as_str()
            .unwrap();
        for kind in [SourceKind::Event, SourceKind::History, SourceKind::Import] {
            let batch = parse(&value, kind, "2099");
            assert_eq!(batch.events.len(), 1);
            assert!(batch.held.is_empty());
            assert_eq!(batch.events[0].source.ts.as_str(), BIRTH);
            assert_eq!(batch.events[0].source_version.as_str(), expected);
            batch.metadata(&mapping()).unwrap();
        }
    }
    let mut value = deletion();
    value["deleted_ts"] = json!("9.999999");
    value["ts"] = json!("10.000000");
    let batch = parse(&value, SourceKind::Import, "2099");
    assert_eq!(
        batch.events[0].source_version.as_str(),
        "10.000000",
        "Timestamp ordering is numeric, not lexical"
    );
}

#[test]
fn missing_delete_time_is_held_and_never_inferred_from_observation_or_nested_metadata() {
    for fields in [
        json!({}),
        json!({"observed_at":DELETE,"event_time":1700000002}),
        json!({"edited":{"ts":DELETE},"previous_message":{"ts":BIRTH,"edited":{"ts":EDIT}}}),
    ] {
        let mut value = deletion();
        value
            .as_object_mut()
            .unwrap()
            .extend(fields.as_object().unwrap().clone());
        held(&value, HoldReason::MissingIdentifier);
        let earlier = parse(&value, SourceKind::Import, BIRTH);
        let later = parse(&value, SourceKind::Import, "2999-01-01T00:00:00Z");
        assert_eq!(earlier.events, later.events);
        assert_eq!(earlier.held, later.held);
        assert_eq!(
            earlier.report.source_file_sha256,
            later.report.source_file_sha256
        );
    }
}

#[test]
fn every_supplied_delete_timestamp_is_validated_even_if_the_other_alias_is_valid() {
    let invalid = [
        Value::Null,
        json!(false),
        json!(1700000002),
        json!(1.5),
        json!(""),
        json!("bad"),
        json!("1700000002.1"),
        json!("1700000002.0000000"),
        json!("01700000002.000001"),
        json!("-1.000000"),
        json!(" 1700000002.000001"),
        json!("9223372036854775807.000001"),
        json!("9".repeat(4096)),
    ];
    for key in ["ts", "event_ts"] {
        for invalid in &invalid {
            for supply_other in [false, true] {
                let mut value = deletion();
                value[key] = invalid.clone();
                if supply_other {
                    value[if key == "ts" { "event_ts" } else { "ts" }] = json!(DELETE);
                }
                held(&value, HoldReason::InvalidTimestamp);
            }
        }
        for older in ["1699999999.999999", "1700000000.000000"] {
            let mut value = deletion();
            value[key] = json!(older);
            held(&value, HoldReason::InvalidTimestamp);
        }
    }
    let mut missing_identity = deletion();
    missing_identity
        .as_object_mut()
        .unwrap()
        .remove("deleted_ts");
    missing_identity["ts"] = json!(DELETE);
    held(&missing_identity, HoldReason::MissingIdentifier);
    for invalid in [Value::Null, json!(42), json!("1700000000.1")] {
        let mut value = deletion();
        value["deleted_ts"] = invalid;
        value["ts"] = json!(DELETE);
        held(&value, HoldReason::InvalidTimestamp);
    }
}

#[test]
fn contradictory_ts_and_event_ts_are_held_instead_of_selecting_either_version() {
    for (ts, event_ts) in [(DELETE, "1700000003.000001"), ("1700000003.000001", DELETE)] {
        let mut value = deletion();
        value["ts"] = json!(ts);
        value["event_ts"] = json!(event_ts);
        held(&value, HoldReason::InvalidTimestamp);
    }
}

#[test]
fn deletion_revision_does_not_relax_team_channel_aliases_or_explicit_allowlists() {
    for key in ["team", "team_id", "channel", "channel_id"] {
        for invalid in [json!("OTHER"), Value::Null, json!(42)] {
            let mut value = deletion();
            value["ts"] = json!(DELETE);
            value["team"] = json!("T_SYN");
            value["team_id"] = json!("T_SYN");
            value["channel"] = json!("C_SYN");
            value["channel_id"] = json!("C_SYN");
            value[key] = invalid;
            held(&value, HoldReason::DisallowedChannel);
        }
    }
    let mut value = deletion();
    value["ts"] = json!(DELETE);
    for allowed in [Vec::new(), vec!["C_OTHER".to_owned()]] {
        let mut target = mapping();
        target.allowed_channel_ids = allowed;
        assert!(
            parser()
                .parse(
                    &serde_json::to_vec(&value).unwrap(),
                    &target,
                    SourceKind::Import,
                    ImportProvenance::new("synthetic", "2099", SourceKind::Import).unwrap(),
                )
                .is_err()
        );
    }
}

#[test]
fn observation_changes_do_not_change_delete_events_original_lineage_or_revision_scope() {
    let mut valid = deletion();
    valid["event_ts"] = json!(DELETE);
    let value = json!([
        {"type":"message","subtype":"message_deleted","deleted_ts":BIRTH},
        valid
    ]);
    let bytes = serde_json::to_vec(&value).unwrap();
    let first = parse(&value, SourceKind::Import, BIRTH);
    let replay = parse(&value, SourceKind::Import, "2999-01-01T00:00:00Z");
    assert_eq!(first.events, replay.events);
    assert_eq!(first.held, replay.held);
    assert_eq!(first.report.coverage, replay.report.coverage);
    assert_eq!(first.events.len(), 1);
    assert_eq!(first.held[0].record_index, 0);
    let sha = format!("{:x}", Sha256::digest(&bytes));
    assert_eq!(first.report.source_file_sha256, sha);
    assert_eq!(first.events[0].event_id, format!("offline:{sha}:00000001"));
    assert_eq!(first.events[0].source_version.as_str(), DELETE);
    let metadata = first.metadata(&mapping()).unwrap();
    assert_eq!(metadata.parser_revision, PUBLIC_IMPORT_PARSER_REVISION);
    assert!(metadata.partial && !metadata.complete);
    let old_parser = ImportParser::new(DEFAULT_PARSER_REVISION).unwrap();
    let old = old_parser
        .parse(
            &bytes,
            &mapping(),
            SourceKind::Import,
            ImportProvenance::new("synthetic", "2099", SourceKind::Import).unwrap(),
        )
        .unwrap();
    assert_eq!(
        old.events[1].event_id, first.events[0].event_id,
        "Revision does not rewrite original SHA/ordinal IDs"
    );
    assert_ne!(old.events[1].stable_hash(), first.events[0].stable_hash());
    let identity = |parser: &ImportParser| {
        offline_import_identity(
            &bytes,
            parser,
            &mapping(),
            SourceKind::Import,
            OfflineImportOptions::default(),
        )
        .unwrap()
    };
    assert_ne!(
        identity(&old_parser).checkpoint_key,
        identity(&parser()).checkpoint_key
    );
}

#[test]
fn explicit_revision_keeps_existing_whole_file_byte_and_record_bounds() {
    let bytes = serde_json::to_vec(&json!([deletion(), deletion()])).unwrap();
    let options = OfflineImportOptions {
        max_input_bytes: bytes.len() - 1,
        max_records: 2,
    };
    assert!(matches!(
        offline_import_identity(&bytes, &parser(), &mapping(), SourceKind::Import, options),
        Err(ImportRunError::Source(SourceError::InputTooLarge))
    ));
    let options = OfflineImportOptions {
        max_input_bytes: bytes.len(),
        max_records: 1,
    };
    assert!(matches!(
        offline_import_identity(&bytes, &parser(), &mapping(), SourceKind::Import, options),
        Err(ImportRunError::Source(SourceError::RecordLimitExceeded))
    ));
    let options = OfflineImportOptions {
        max_input_bytes: bytes.len(),
        max_records: 2,
    };
    let identity =
        offline_import_identity(&bytes, &parser(), &mapping(), SourceKind::Import, options)
            .unwrap();
    assert_eq!(identity.parser_revision, PUBLIC_IMPORT_PARSER_REVISION);
}
