use archive_core::{Change, SlackTs};
use archive_sources::*;
use serde_json::json;
use sha2::{Digest, Sha256};
use uuid::Uuid;

fn rows() -> Vec<LegacyDecodedRow> {
    serde_json::from_slice(include_bytes!(
        "../../../tests/fixtures/legacy_conversion/decoded_rows.json"
    ))
    .unwrap()
}

fn target() -> ImportMapping {
    ImportMapping::single(
        Uuid::parse_str("11111111-1111-4111-8111-111111111111").unwrap(),
        Uuid::parse_str("22222222-2222-4222-8222-222222222222").unwrap(),
        "T01SYNTH001",
        "C01SYNTH001",
    )
    .unwrap()
}

fn source() -> LegacyOriginalSource {
    // Fabricated decoded JSON is the synthetic original for this test only;
    // production would supply the original container hash, not decoded bytes.
    let digest = Sha256::digest(include_bytes!(
        "../../../tests/fixtures/legacy_conversion/decoded_rows.json"
    ));
    let original_sha256 = digest.iter().map(|byte| format!("{byte:02x}")).collect();
    LegacyOriginalSource {
        source_id: Uuid::parse_str("33333333-3333-4333-8333-333333333333").unwrap(),
        original_sha256,
        observed_at: SlackTs::parse("1900000000.000001").unwrap(),
    }
}

fn columns() -> LegacyColumnMap {
    LegacyColumnMap {
        column_count: 10,
        message_ts: Some(0),
        author: Some(LegacyAuthorColumn {
            column: 1,
            kind: LegacyAuthorKind::User,
        }),
        text: Some(2),
        thread_ts: Some(3),
        edited_ts: Some(4),
        attachments: LegacyAttachmentMapping::Columns(vec![LegacyFileColumns {
            id: Some(5),
            name: Some(6),
            mime_type: Some(7),
            size: Some(8),
        }]),
    }
}

fn convert(rows: &[LegacyDecodedRow]) -> LegacyConversionBatch {
    convert_legacy_rows(rows, Some(&columns()), &target(), source()).unwrap()
}

fn cell(value: serde_json::Value) -> LegacyCell {
    serde_json::from_value(value).unwrap()
}

#[test]
fn explicit_reference_mapping_validates_known_fields_without_guessing_absence() {
    let mut map = columns();
    map.attachments = LegacyAttachmentMapping::ReferenceColumns(vec![LegacyFileColumns {
        id: Some(5),
        name: Some(6),
        mime_type: Some(7),
        size: Some(8),
    }]);
    let mut row = rows().remove(0);
    row.cells[6] = LegacyCell::Null;
    let output = convert_legacy_rows(&[row.clone()], Some(&map), &target(), source()).unwrap();
    assert_eq!(output.batch.events.len(), 1);
    assert!(!output.report.coverage.complete);
    assert!(output.report.held.is_empty());
    assert_eq!(
        output
            .batch
            .metadata(&target())
            .unwrap()
            .attachments_unresolved,
        1
    );
    match &output.batch.events[0].change {
        Change::Upsert {
            unresolved_files, ..
        } => {
            assert_eq!(unresolved_files[0].name, None);
            assert_eq!(unresolved_files[0].size, Some(7));
        }
        _ => panic!("expected synthetic upsert"),
    }
    for (column, bad) in [
        (5, LegacyCell::Null),
        (6, cell(json!("../not-a-basename"))),
        (7, cell(json!("invalid mime"))),
        (8, cell(json!(-1))),
        (8, cell(json!(1.5))),
    ] {
        let mut invalid = row.clone();
        invalid.cells[column] = bad;
        let output = convert_legacy_rows(&[invalid], Some(&map), &target(), source()).unwrap();
        assert!(output.batch.events.is_empty());
        assert_eq!(
            output.report.held[0].reason,
            LegacyHoldReason::InvalidFileMetadata
        );
    }
    if let LegacyAttachmentMapping::ReferenceColumns(files) = &mut map.attachments {
        files[0].id = None;
    }
    let missing = convert_legacy_rows(&[row.clone()], Some(&map), &target(), source()).unwrap();
    assert_eq!(
        missing.report.held[0].reason,
        LegacyHoldReason::MissingFieldMapping
    );
    if let LegacyAttachmentMapping::ReferenceColumns(files) = &mut map.attachments {
        files[0].id = Some(5);
    }
    for column in 5..=8 {
        row.cells[column] = LegacyCell::Null;
    }
    let absent = convert_legacy_rows(&[row], Some(&map), &target(), source()).unwrap();
    assert!(absent.report.coverage.complete);
    assert_eq!(
        absent
            .batch
            .metadata(&target())
            .unwrap()
            .attachments_unresolved,
        0
    );
}

#[test]
fn complete_string_ids_preserve_exact_ts_and_metadata() {
    let result = convert(&rows()[..1]);
    assert_eq!(result.batch.events.len(), 1);
    assert!(result.report.coverage.complete);
    assert!(result.report.held.is_empty());
    let event = &result.batch.events[0];
    event.validate().unwrap();
    assert_eq!(event.source.ts.as_str(), "1700000000.000001");
    assert_eq!(event.source.team_id, "T01SYNTH001");
    assert_eq!(event.source.channel_id, "C01SYNTH001");
    match &event.change {
        Change::Upsert {
            author_id, files, ..
        } => {
            assert_eq!(author_id, "U01SYNTH001");
            assert_eq!(files.len(), 1);
            assert_eq!(files[0].slack_file_id, "F01SYNTH001");
            assert_eq!(files[0].size, Some(7));
        }
        Change::Delete => panic!("conversion only emits snapshots"),
    }
    let metadata = result.batch.metadata(&target()).unwrap();
    metadata.validate().unwrap();
    assert_eq!(
        metadata.source_file_sha256,
        result.report.normalized_bytes_sha256
    );
    assert_ne!(
        metadata.source_file_sha256,
        result.report.original_source.original_sha256
    );
}

#[test]
fn numeric_float_integer_and_excel_date_timestamps_are_held_without_rounding() {
    for value in [json!(1700000000.1234567), json!(1700000000), json!(45123.5)] {
        let mut row = rows().remove(0);
        row.cells[0] = cell(value);
        let result = convert(&[row]);
        assert!(result.batch.events.is_empty());
        assert!(!result.report.coverage.complete);
        assert_eq!(
            result.report.held[0].reason,
            LegacyHoldReason::NumericTimestamp
        );
        assert_eq!(
            result.report.held[0].standard_reason,
            HoldReason::InvalidTimestamp
        );
        assert!(result.report.coverage.first_source_ts.is_none());
    }
}

#[test]
fn display_names_numeric_ids_and_padded_ids_are_not_resolved_or_trimmed() {
    for value in [
        json!("Synthetic Display Name"),
        json!("USER"),
        json!(" U01SYNTH001 "),
        json!(42),
    ] {
        let mut row = rows().remove(0);
        row.cells[1] = cell(value);
        let result = convert(&[row]);
        assert!(result.batch.events.is_empty());
        assert_eq!(
            result.report.held[0].reason,
            LegacyHoldReason::InvalidIdentifier
        );
        assert_eq!(result.report.held[0].field, Some(LegacyField::AuthorId));
    }
}

#[test]
fn missing_ids_and_noncanonical_string_timestamps_stay_held() {
    for (column, value, reason) in [
        (0, json!(null), LegacyHoldReason::MissingTimestamp),
        (
            0,
            json!("01700000000.000001"),
            LegacyHoldReason::InvalidTimestamp,
        ),
        (
            0,
            json!("1700000000.00001"),
            LegacyHoldReason::InvalidTimestamp,
        ),
        (
            0,
            json!("1700000000.0000001"),
            LegacyHoldReason::InvalidTimestamp,
        ),
        (1, json!(null), LegacyHoldReason::MissingIdentifier),
        (1, json!(""), LegacyHoldReason::MissingIdentifier),
    ] {
        let mut row = rows().remove(0);
        row.cells[column] = cell(value);
        let result = convert(&[row]);
        assert!(result.batch.events.is_empty());
        assert_eq!(result.report.held[0].reason, reason);
        assert!(!result.report.coverage.complete);
    }
}

#[test]
fn missing_schema_field_mapping_and_column_are_not_structural_success() {
    let input = rows();
    let absent = convert_legacy_rows(&input[..1], None, &target(), source()).unwrap();
    assert_eq!(
        absent.report.held[0].reason,
        LegacyHoldReason::MissingSchema
    );
    assert!(absent.report.column_map_sha256.is_none());

    let mut schema = columns();
    schema.author = None;
    let unmapped = convert_legacy_rows(&input[..1], Some(&schema), &target(), source()).unwrap();
    assert_eq!(
        unmapped.report.held[0].reason,
        LegacyHoldReason::MissingFieldMapping
    );
    assert_eq!(unmapped.report.held[0].field, Some(LegacyField::AuthorId));

    let mut short = input[0].clone();
    short.cells.pop();
    let absent_column = convert(&[short]);
    assert_eq!(
        absent_column.report.held[0].reason,
        LegacyHoldReason::MissingColumn
    );
    assert_eq!(absent_column.report.held[0].column_index, Some(9));
    for result in [absent, unmapped, absent_column] {
        assert!(!result.report.coverage.complete);
        assert!(result.batch.events.is_empty());
        assert_eq!(
            result.report.held[0].reason.category(),
            LegacyHoldCategory::MappingUnconfirmed
        );
        result.batch.metadata(&target()).unwrap();
    }

    let mut long = input[0].clone();
    long.cells.push(LegacyCell::Null);
    let invalid = convert(&[long]);
    assert_eq!(
        invalid.report.held[0].reason,
        LegacyHoldReason::InvalidRowShape
    );
    assert_eq!(
        invalid.report.held[0].reason.category(),
        LegacyHoldCategory::InvalidData
    );
}

#[test]
fn unconfirmed_attachments_and_missing_file_mapping_hold_entire_rows() {
    let input = rows();
    let mut schema = columns();
    schema.attachments = LegacyAttachmentMapping::Unconfirmed;
    let result = convert_legacy_rows(&input[1..2], Some(&schema), &target(), source()).unwrap();
    assert!(result.batch.events.is_empty());
    assert_eq!(
        result.report.held[0].reason,
        LegacyHoldReason::MissingFieldMapping
    );
    assert_eq!(result.report.held[0].field, Some(LegacyField::Attachments));

    schema.attachments = LegacyAttachmentMapping::Columns(vec![LegacyFileColumns {
        id: None,
        name: Some(6),
        mime_type: Some(7),
        size: Some(8),
    }]);
    let result = convert_legacy_rows(&input[1..2], Some(&schema), &target(), source()).unwrap();
    assert!(result.batch.events.is_empty());
    assert_eq!(result.report.held[0].field, Some(LegacyField::FileId));
    assert_eq!(result.report.held[0].attachment_index, Some(0));
}

#[test]
fn mixed_batch_retains_local_indices_global_ordinals_and_partial_coverage() {
    let result = convert(&rows());
    assert_eq!(result.batch.events.len(), 2);
    assert_eq!(result.report.coverage.records_seen, 5);
    assert_eq!(result.report.coverage.events_emitted, 2);
    assert_eq!(result.report.coverage.records_held, 3);
    assert!(!result.report.coverage.complete);
    assert_eq!(
        result
            .report
            .held
            .iter()
            .map(|row| row.row_ordinal)
            .collect::<Vec<_>>(),
        vec![42, 43, 44]
    );
    assert_eq!(
        result
            .batch
            .held
            .iter()
            .map(|row| row.record_index)
            .collect::<Vec<_>>(),
        vec![2, 3, 4]
    );
    assert_eq!(
        result
            .report
            .coverage
            .last_source_ts
            .as_ref()
            .unwrap()
            .as_str(),
        "1700000000.000005"
    );
    result
        .batch
        .metadata(&target())
        .unwrap()
        .validate()
        .unwrap();
}

#[test]
fn parent_reference_is_normalized_and_reply_can_precede_missing_parent() {
    let input = rows();
    let result = convert(&input[..2]);
    match &result.batch.events[0].change {
        Change::Upsert { thread_ts, .. } => assert!(thread_ts.is_none()),
        Change::Delete => panic!("expected parent snapshot"),
    }
    let reply_only = convert(&input[1..2]);
    assert!(reply_only.report.coverage.complete);
    match &reply_only.batch.events[0].change {
        Change::Upsert { thread_ts, .. } => {
            assert_eq!(thread_ts.as_ref().unwrap().as_str(), "1700000000.000001")
        }
        Change::Delete => panic!("expected reply snapshot"),
    }
}

#[test]
fn explicit_edit_version_never_gains_observation_time() {
    let input = rows();
    let first = convert(&input[..2]);
    assert_eq!(
        first.batch.events[0].source_version.as_str(),
        "1700000000.000001"
    );
    assert_eq!(
        first.batch.events[1].source_version.as_str(),
        "1700000001.000002"
    );
    let mut later_source = source();
    later_source.observed_at = SlackTs::parse("2000000000.000001").unwrap();
    let later =
        convert_legacy_rows(&input[..2], Some(&columns()), &target(), later_source).unwrap();
    assert_eq!(first.batch.events, later.batch.events);
    assert_eq!(
        first.report.normalized_bytes_sha256,
        later.report.normalized_bytes_sha256
    );
    assert_ne!(
        first.report.original_source.observed_at,
        later.report.original_source.observed_at
    );
}

#[test]
fn malformed_optional_timestamps_hold_instead_of_being_dropped() {
    for (column, value) in [
        (3, json!(1700000000.1)),
        (3, json!("")),
        (4, json!("1699999999.000001")),
        (4, json!("2026-10-02")),
    ] {
        let mut row = rows().remove(0);
        row.cells[column] = cell(value);
        let result = convert(&[row]);
        assert!(result.batch.events.is_empty());
        assert_eq!(result.report.held[0].column_index, Some(column));
        assert!(!result.report.coverage.complete);
    }
}

#[test]
fn malformed_attachment_never_becomes_a_complete_message_without_files() {
    for (column, value) in [
        (5, json!(null)),
        (5, json!("Synthetic File")),
        (6, json!("../bad.txt")),
        (7, json!("https://invalid.example/type")),
        (7, json!(42)),
        (8, json!(-1)),
        (8, json!(3.5)),
        (8, json!("3.5")),
    ] {
        let mut row = rows().remove(0);
        row.cells[column] = cell(value);
        let result = convert(&[row]);
        assert!(result.batch.events.is_empty());
        assert_eq!(
            result.report.held[0].reason,
            LegacyHoldReason::InvalidFileMetadata
        );
        assert_eq!(result.report.held[0].attachment_index, Some(0));
        assert!(!result.report.coverage.complete);
    }
    let mut row = rows().remove(0);
    row.cells[8] = cell(json!("7"));
    assert!(convert(&[row]).report.coverage.complete);
}

#[test]
fn dangerous_html_is_inert_data_and_reports_debug_and_errors_are_content_free() {
    let mut row = rows().remove(0);
    let inert = "<script>synthetic_only()</script><img src=x onerror=synthetic_only()>";
    row.cells[2] = cell(json!(inert));
    let result = convert(std::slice::from_ref(&row));
    match &result.batch.events[0].change {
        Change::Upsert { text, .. } => assert_eq!(text, inert),
        Change::Delete => panic!("expected inert upsert"),
    }
    let report = serde_json::to_string(&result.report).unwrap();
    let parser_report = serde_json::to_string(&result.batch.report).unwrap();
    let held = serde_json::to_string(&result.batch.held).unwrap();
    let debug = format!("{result:?} {row:?} {:?}", row.cells[2]);
    for output in [report, parser_report, held, debug] {
        assert!(!output.contains(inert));
        assert!(!output.contains("invalid.example"));
        assert!(!output.contains("synthetic.txt"));
    }
    row.cells[6] = cell(json!("../invalid.txt"));
    let held_result = convert(&[row]);
    assert!(held_result.batch.events.is_empty());
    assert!(
        !serde_json::to_string(&held_result.report)
            .unwrap()
            .contains(inert)
    );
    // A child-process harness below verifies no stdout/stderr even with nocapture.
}

#[test]
fn conversion_emits_no_stdout_or_stderr() {
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "silent_conversion_child",
            "--ignored",
            "--nocapture",
            "--quiet",
        ])
        .env("SLACKLOGGER_LEGACY_SILENT_CHILD", "1")
        .output()
        .unwrap();
    assert!(output.status.success());
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(output.stderr.is_empty());
    // Rust's test harness emits status, but the converter must emit nothing.
    assert!(!stdout.contains("<script>"));
    assert!(!stdout.contains("invalid.example"));
    assert!(!stdout.contains("Synthetic"));
    assert!(stdout.lines().all(|line| line.is_empty()
        || line == "running 1 test"
        || line == "."
        || line.starts_with("test result: ok.")));
}

#[test]
#[ignore = "only runs as a captured child in conversion_emits_no_stdout_or_stderr"]
fn silent_conversion_child() {
    if std::env::var_os("SLACKLOGGER_LEGACY_SILENT_CHILD").is_none() {
        return;
    }
    let mut input = rows();
    input[0].cells[2] = cell(json!("<script>synthetic_only()</script>"));
    let result = convert(&input);
    assert_eq!(result.batch.events.len(), 2);
}

#[test]
fn replay_and_chunking_keep_event_identity_and_hash_lineage_distinct() {
    let input = rows();
    let full = convert(&input);
    assert_eq!(full, convert(&input));
    let first = convert(&input[..1]);
    let second = convert(&input[1..2]);
    assert_eq!(full.batch.events[0], first.batch.events[0]);
    assert_eq!(full.batch.events[1], second.batch.events[0]);
    assert_eq!(
        full.report.rows[1].normalized_record_sha256,
        second.report.rows[0].normalized_record_sha256
    );
    assert_eq!(second.report.rows[0].record_index, 0);
    assert_eq!(second.report.rows[0].row_ordinal, 41);
    assert_ne!(
        full.report.normalized_bytes_sha256,
        first.report.normalized_bytes_sha256
    );
    assert_eq!(
        full.report.original_source.original_sha256,
        first.report.original_source.original_sha256
    );
    assert_eq!(full.report.converter_revision, LEGACY_CONVERTER_REVISION);
    assert_eq!(
        full.report.standard_parser_revision,
        archive_sources::DEFAULT_PARSER_REVISION
    );
    assert!(full.report.rows[2].normalized_record_sha256.is_none());

    let held_chunk = convert(&input[3..4]);
    assert_eq!(held_chunk.batch.held[0].record_index, 0);
    assert_eq!(held_chunk.report.held[0].row_ordinal, 43);
    assert_eq!(
        held_chunk.report.held[0].event_id,
        full.report.rows[3].event_id
    );
    held_chunk
        .batch
        .metadata(&target())
        .unwrap()
        .validate()
        .unwrap();

    let mut other_alias = source();
    other_alias.source_id = Uuid::parse_str("44444444-4444-4444-8444-444444444444").unwrap();
    let aliased =
        convert_legacy_rows(&input[..1], Some(&columns()), &target(), other_alias).unwrap();
    assert_eq!(first.batch.events, aliased.batch.events);
    assert_ne!(
        first.report.original_source.source_id,
        aliased.report.original_source.source_id
    );

    let mut other_original = source();
    other_original.original_sha256 = "a".repeat(64);
    let different =
        convert_legacy_rows(&input[..1], Some(&columns()), &target(), other_original).unwrap();
    assert_ne!(
        first.batch.events[0].event_id,
        different.batch.events[0].event_id
    );
    let mut different_ordinal = input[0].clone();
    different_ordinal.row_ordinal = 140;
    assert_ne!(
        first.batch.events[0].event_id,
        convert(&[different_ordinal]).batch.events[0].event_id
    );

    let mut changed_columns = columns();
    changed_columns.edited_ts = None;
    let remapped =
        convert_legacy_rows(&input[..1], Some(&changed_columns), &target(), source()).unwrap();
    assert_ne!(
        first.batch.events[0].event_id,
        remapped.batch.events[0].event_id
    );
    assert_ne!(
        first.report.column_map_sha256,
        remapped.report.column_map_sha256
    );

    let mut other_target = target();
    other_target.slack_channel_id = "C01SYNTH002".to_owned();
    other_target.allowed_channel_ids = vec![other_target.slack_channel_id.clone()];
    let retargeted =
        convert_legacy_rows(&input[..1], Some(&columns()), &other_target, source()).unwrap();
    assert_ne!(
        first.batch.events[0].event_id,
        retargeted.batch.events[0].event_id
    );
}

#[test]
fn unknown_columns_are_not_copied_and_project_json_is_not_a_row_format() {
    let mut row = rows().remove(0);
    let original = convert(std::slice::from_ref(&row));
    row.cells[9] = cell(json!("/synthetic/raw/path/never-opened"));
    let different_unknown = convert(&[row]);
    assert_eq!(original, different_unknown);
    assert!(
        !serde_json::to_string(&different_unknown.report)
            .unwrap()
            .contains("never-opened")
    );
    assert!(serde_json::from_value::<Vec<LegacyDecodedRow>>(json!({"files": []})).is_err());
    for value in [
        json!(true),
        json!({"url": "https://invalid.example/"}),
        json!([1, 2]),
    ] {
        assert!(serde_json::from_value::<LegacyCell>(value).is_err());
    }
}

#[test]
fn target_labels_unallowlisted_mapping_and_invalid_column_maps_fail_closed() {
    let input = rows();
    for (team, channel) in [
        ("Synthetic Team", "C01SYNTH001"),
        ("T01SYNTH001", "GENERAL"),
    ] {
        let mut mapping = target();
        mapping.team_id = team.to_owned();
        mapping.slack_channel_id = channel.to_owned();
        mapping.allowed_channel_ids = vec![channel.to_owned()];
        assert_eq!(
            convert_legacy_rows(&input[..1], Some(&columns()), &mapping, source()).unwrap_err(),
            LegacyConversionError::InvalidTargetMapping
        );
    }
    let mut mapping = target();
    mapping.allowed_channel_ids.clear();
    assert_eq!(
        convert_legacy_rows(&input[..1], Some(&columns()), &mapping, source()).unwrap_err(),
        LegacyConversionError::InvalidTargetMapping
    );

    let mut schema = columns();
    schema.text = Some(10);
    assert_eq!(
        convert_legacy_rows(&input[..1], Some(&schema), &target(), source()).unwrap_err(),
        LegacyConversionError::InvalidColumnMap
    );
    schema.text = Some(1);
    assert_eq!(
        convert_legacy_rows(&input[..1], Some(&schema), &target(), source()).unwrap_err(),
        LegacyConversionError::InvalidColumnMap
    );
}

#[test]
fn explicit_bot_and_app_id_columns_do_not_resolve_display_names() {
    for (kind, id) in [
        (LegacyAuthorKind::Bot, "B01SYNTH001"),
        (LegacyAuthorKind::App, "A01SYNTH001"),
    ] {
        let mut schema = columns();
        schema.author.as_mut().unwrap().kind = kind;
        let mut row = rows().remove(0);
        row.cells[1] = cell(json!(id));
        let result = convert_legacy_rows(&[row], Some(&schema), &target(), source()).unwrap();
        match &result.batch.events[0].change {
            Change::Upsert {
                author_id, subtype, ..
            } => {
                assert_eq!(author_id, id);
                assert_eq!(subtype.as_deref(), Some("bot_message"));
            }
            Change::Delete => panic!("expected bot/app upsert"),
        }
    }
}

#[test]
fn invalid_original_lineage_ordinals_and_limits_do_not_emit_partial_success() {
    let input = rows();
    let mut invalid_source = source();
    invalid_source.original_sha256 = "not-a-hash".to_owned();
    let error =
        convert_legacy_rows(&input, Some(&columns()), &target(), invalid_source).unwrap_err();
    assert_eq!(error, LegacyConversionError::InvalidOriginalSource);
    assert_eq!(error.to_string(), "invalid_legacy_original_source");
    assert_eq!(
        convert_legacy_rows(
            &[input[0].clone(), input[0].clone()],
            Some(&columns()),
            &target(),
            source()
        )
        .unwrap_err(),
        LegacyConversionError::InvalidRowOrdinals
    );
    assert_eq!(
        convert_legacy_rows(
            &vec![input[0].clone(); MAX_LEGACY_ROWS + 1],
            Some(&columns()),
            &target(),
            source()
        )
        .unwrap_err(),
        LegacyConversionError::RowLimitExceeded
    );
    let mut wide = input[0].clone();
    wide.cells = vec![LegacyCell::Null; MAX_LEGACY_COLUMNS + 1];
    assert_eq!(
        convert_legacy_rows(&[wide], Some(&columns()), &target(), source()).unwrap_err(),
        LegacyConversionError::ColumnLimitExceeded
    );
    let mut large = input[0].clone();
    large.cells[9] = LegacyCell::String("x".repeat(MAX_LEGACY_DECODED_BYTES + 1));
    assert_eq!(
        convert_legacy_rows(&[large], Some(&columns()), &target(), source()).unwrap_err(),
        LegacyConversionError::DecodedByteLimitExceeded
    );
}

#[test]
fn confirmed_no_attachment_schema_and_null_optional_fields_are_explicit() {
    let mut row = rows().remove(1);
    row.cells.truncate(3);
    let schema = LegacyColumnMap {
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
    let result = convert_legacy_rows(&[row], Some(&schema), &target(), source()).unwrap();
    assert!(result.report.coverage.complete);
    assert_eq!(
        result.batch.events[0].source_version.as_str(),
        "1700000000.000002"
    );
    match &result.batch.events[0].change {
        Change::Upsert {
            thread_ts, files, ..
        } => {
            assert!(thread_ts.is_none());
            assert!(files.is_empty());
        }
        Change::Delete => panic!("expected snapshot"),
    }
}
