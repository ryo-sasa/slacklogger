use archive_core::SlackTs;
use archive_sources::*;
use uuid::Uuid;

fn mapping() -> ImportMapping {
    ImportMapping::single(Uuid::from_u128(1), Uuid::from_u128(2), "T01", "C01").unwrap()
}
fn source() -> LegacyOriginalSource {
    LegacyOriginalSource {
        source_id: Uuid::from_u128(3),
        original_sha256: "a".repeat(64),
        observed_at: SlackTs::parse("1900000000.000001").unwrap(),
    }
}
fn columns() -> LegacyColumnMap {
    LegacyColumnMap {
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
    }
}
fn row(n: u64) -> LegacyDecodedRow {
    LegacyDecodedRow {
        row_ordinal: n,
        cells: vec![
            LegacyCell::String("1700000000.000001".into()),
            LegacyCell::String("U01".into()),
            LegacyCell::String("synthetic-private-body https://example.invalid/private".into()),
        ],
    }
}
fn prepared(rows: &[LegacyDecodedRow], map: Option<&LegacyColumnMap>) -> PreparedLegacyImport {
    prepare_legacy_import(
        &convert_legacy_rows(rows, map, &mapping(), source()).unwrap(),
        &mapping(),
    )
    .unwrap()
}
fn valid(p: &PreparedLegacyImport) -> bool {
    p.conversion
        .validate(&p.page, &p.metadata, &p.scope)
        .is_ok()
}

#[test]
fn full_partial_all_held_empty_and_redaction() {
    let full = prepared(&[row(7)], Some(&columns()));
    assert!(full.metadata.complete && valid(&full));
    assert!(full.source_state.enumeration_complete && full.source_state.source_limited);
    let debug = format!("{full:?}");
    assert!(!debug.contains("private") && !debug.contains("https") && !debug.contains("U01"));
    let mut bad = row(9);
    bad.cells[0] = LegacyCell::Number(42.into());
    let partial = prepared(&[row(7), bad.clone()], Some(&columns()));
    assert_eq!(partial.page.events.len(), 1);
    assert_eq!(partial.conversion.held[0].reason, "numeric_timestamp");
    assert!(
        partial.conversion.rows[1]
            .normalized_record_sha256
            .is_none()
    );
    let held = prepared(&[bad], None);
    assert!(
        held.page.events.is_empty() && held.conversion.column_map_sha256.is_none() && valid(&held)
    );
    assert!(valid(&prepared(&[], None)));
}
#[test]
fn candidates_stable_across_chunks_and_observations() {
    let all = prepared(&[row(7), row(9)], Some(&columns()));
    let chunk = prepared(&[row(9)], Some(&columns()));
    assert_eq!(
        all.conversion.rows[1].event_id,
        chunk.conversion.rows[0].event_id
    );
    let mut changed_source = source();
    changed_source.source_id = Uuid::from_u128(4);
    changed_source.observed_at = SlackTs::parse("1900000001.000001").unwrap();
    let observed = prepare_legacy_import(
        &convert_legacy_rows(&[row(9)], Some(&columns()), &mapping(), changed_source).unwrap(),
        &mapping(),
    )
    .unwrap();
    assert_eq!(
        chunk.conversion.immutable_sha256().unwrap(),
        observed.conversion.immutable_sha256().unwrap()
    );
    assert_eq!(chunk.scope, observed.scope);
    assert_ne!(chunk.metadata.source_name, observed.metadata.source_name);
}

#[test]
fn unresolved_references_keep_normalized_local_coordinates() {
    let mut map = columns();
    map.column_count = 4;
    map.attachments = LegacyAttachmentMapping::ReferenceColumns(vec![LegacyFileColumns {
        id: Some(3),
        name: None,
        mime_type: None,
        size: None,
    }]);
    let mut r = row(1_048_583);
    r.cells.push(LegacyCell::String("F01".into()));
    let p = prepared(&[r], Some(&map));
    assert!(p.metadata.partial && valid(&p));
    assert_eq!(p.metadata.unresolved_attachments[0].record_index, 0);
    assert_eq!(p.conversion.rows[0].row_ordinal, 1_048_583);
    assert_eq!(
        p.metadata.unresolved_attachments[0].event_id,
        p.conversion.rows[0].event_id
    );
    let mut changed = p;
    changed.metadata.unresolved_attachments[0].event_id = "legacy:wrong".into();
    assert!(!valid(&changed));
}
#[test]
fn tampering_rejected() {
    let p = prepared(&[row(7)], Some(&columns()));
    for mutate in [
        |v: &mut PreparedLegacyImport| v.conversion.original_source_sha256 = "b".repeat(64),
        |v: &mut PreparedLegacyImport| v.conversion.normalized_source_sha256 = "b".repeat(64),
        |v: &mut PreparedLegacyImport| v.conversion.rows[0].record_index = 1,
        |v: &mut PreparedLegacyImport| v.conversion.rows[0].row_ordinal = u64::MAX,
        |v: &mut PreparedLegacyImport| v.conversion.rows[0].event_id.push('x'),
        |v: &mut PreparedLegacyImport| v.conversion.rows[0].normalized_record_sha256 = None,
        |v: &mut PreparedLegacyImport| v.scope.source_channel_id = "C02".into(),
        |v: &mut PreparedLegacyImport| v.page.next_cursor = Some("cursor".into()),
        |v: &mut PreparedLegacyImport| v.metadata.observed_at = "not-ts".into(),
    ] {
        let mut changed = p.clone();
        mutate(&mut changed);
        assert!(!valid(&changed));
    }
    let h = prepared(&[row(7)], None);
    let mut changed = h.clone();
    changed.conversion.held[0].reason = "raw-secret".into();
    assert!(!valid(&changed));
    let mut changed = h.clone();
    changed.conversion.held[0].field = Some("text".into());
    assert!(!valid(&changed));
    let mut changed = h.clone();
    changed.conversion.held.clear();
    assert!(!valid(&changed));
    let mut changed = h;
    changed.conversion.held[0].column_index = Some(u64::MAX);
    assert!(!valid(&changed));
    let batch = convert_legacy_rows(&[row(7)], None, &mapping(), source()).unwrap();
    let mut denied = mapping();
    denied.allowed_channel_ids.clear();
    assert!(prepare_legacy_import(&batch, &denied).is_err());
}
#[test]
fn complete_origin_set_and_reader_bounds() {
    let conversion = convert_legacy_rows(
        &[row(7), row(1_048_576)],
        Some(&columns()),
        &mapping(),
        source(),
    )
    .unwrap();
    let mut x = XlsxConversion {
        conversion,
        origins: vec![
            XlsxRowOrigin {
                sheet_index: 0,
                original_row: 8,
                row_ordinal: 7,
            },
            XlsxRowOrigin {
                sheet_index: 1,
                original_row: 1,
                row_ordinal: 1_048_576,
            },
        ],
    };
    let decoded = prepare_legacy_import(&x.conversion, &mapping()).unwrap();
    let p = prepare_xlsx_import(&x, &mapping()).unwrap();
    assert!(valid(&p));
    assert_ne!(
        p.conversion.immutable_sha256().unwrap(),
        decoded.conversion.immutable_sha256().unwrap()
    );
    x.origins[0].original_row = 0;
    assert!(prepare_xlsx_import(&x, &mapping()).is_err());
    x.origins[0].original_row = 8;
    x.origins[1].sheet_index = 64;
    assert!(prepare_xlsx_import(&x, &mapping()).is_err());
    x.origins.pop();
    assert!(prepare_xlsx_import(&x, &mapping()).is_err());
}

#[test]
fn in_memory_workbook_public_pipeline() {
    use sha2::{Digest, Sha256};
    use std::io::{Cursor, Write};
    let mut zip = zip::ZipWriter::new(Cursor::new(Vec::new()));
    let files = [
        (
            "[Content_Types].xml",
            "<Types xmlns=\"http://schemas.openxmlformats.org/package/2006/content-types\"><Default Extension=\"rels\" ContentType=\"application/vnd.openxmlformats-package.relationships+xml\"/><Default Extension=\"xml\" ContentType=\"application/xml\"/><Override PartName=\"/xl/workbook.xml\" ContentType=\"application/vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml\"/><Override PartName=\"/xl/worksheets/sheet1.xml\" ContentType=\"application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml\"/></Types>",
        ),
        (
            "_rels/.rels",
            "<Relationships xmlns=\"http://schemas.openxmlformats.org/package/2006/relationships\"><Relationship Id=\"office\" Type=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument\" Target=\"xl/workbook.xml\"/></Relationships>",
        ),
        (
            "xl/workbook.xml",
            "<workbook xmlns=\"http://schemas.openxmlformats.org/spreadsheetml/2006/main\" xmlns:r=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships\"><sheets><sheet name=\"PRIVATE_SHEET\" sheetId=\"1\" r:id=\"r1\"/></sheets></workbook>",
        ),
        (
            "xl/_rels/workbook.xml.rels",
            "<Relationships xmlns=\"http://schemas.openxmlformats.org/package/2006/relationships\"><Relationship Id=\"r1\" Type=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet\" Target=\"worksheets/sheet1.xml\"/></Relationships>",
        ),
        (
            "xl/worksheets/sheet1.xml",
            "<worksheet xmlns=\"http://schemas.openxmlformats.org/spreadsheetml/2006/main\"><sheetData><row r=\"8\"><c r=\"A8\" t=\"inlineStr\"><is><t>1700000000.000001</t></is></c><c r=\"B8\" t=\"inlineStr\"><is><t>U01</t></is></c><c r=\"C8\" t=\"inlineStr\"><is><t>PRIVATE_BODY</t></is></c></row></sheetData></worksheet>",
        ),
    ];
    for (name, text) in files {
        zip.start_file(name, zip::write::SimpleFileOptions::default())
            .unwrap();
        zip.write_all(text.as_bytes()).unwrap();
    }
    let bytes = zip.finish().unwrap().into_inner();
    let converted = convert_xlsx(
        &bytes,
        &[XlsxSelection {
            sheet_index: 0,
            first_row: 8,
            last_row: 8,
            column_count: 3,
        }],
        Some(&columns()),
        &mapping(),
        source().source_id,
        source().observed_at,
    )
    .unwrap();
    let p = prepare_xlsx_import(&converted, &mapping()).unwrap();
    let digest: String = Sha256::digest(&bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    assert_eq!(p.conversion.original_source_sha256, digest);
    assert_eq!(p.conversion.rows[0].row_ordinal, 7);
    assert_eq!(p.conversion.xlsx_origins[0].original_row, 8);
    assert_ne!(p.metadata.source_file_sha256, digest);
    assert!(!format!("{p:?}").contains("PRIVATE"));
    assert!(valid(&p));
}

#[test]
fn detailed_converter_hold_matrix_remains_preparable_and_content_free() {
    fn full_map() -> LegacyColumnMap {
        LegacyColumnMap {
            column_count: 9,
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
    fn full_row() -> LegacyDecodedRow {
        LegacyDecodedRow {
            row_ordinal: 17,
            cells: vec![
                LegacyCell::String("1700000000.000001".into()),
                LegacyCell::String("U01".into()),
                LegacyCell::String("PRIVATE_BODY_AND_URL https://example.invalid/private".into()),
                LegacyCell::Null,
                LegacyCell::Null,
                LegacyCell::String("F01".into()),
                LegacyCell::String("PRIVATE_FILENAME".into()),
                LegacyCell::String("text/plain".into()),
                LegacyCell::Number(7.into()),
            ],
        }
    }
    type Mutation = fn(&mut LegacyDecodedRow, &mut LegacyColumnMap);
    let cases: &[(LegacyHoldReason, Mutation)] = &[
        (LegacyHoldReason::MissingFieldMapping, |_, m| {
            m.message_ts = None
        }),
        (LegacyHoldReason::MissingFieldMapping, |_, m| {
            m.author = None
        }),
        (LegacyHoldReason::MissingFieldMapping, |_, m| m.text = None),
        (LegacyHoldReason::MissingFieldMapping, |_, m| {
            m.attachments = LegacyAttachmentMapping::Unconfirmed
        }),
        (LegacyHoldReason::MissingFieldMapping, |_, m| {
            if let LegacyAttachmentMapping::Columns(v) = &mut m.attachments {
                v[0].id = None;
            }
        }),
        (LegacyHoldReason::MissingFieldMapping, |_, m| {
            if let LegacyAttachmentMapping::Columns(v) = &mut m.attachments {
                v[0].name = None;
            }
        }),
        (LegacyHoldReason::MissingColumn, |r, _| {
            r.cells.pop();
        }),
        (LegacyHoldReason::InvalidRowShape, |r, _| {
            r.cells.push(LegacyCell::Null)
        }),
        (LegacyHoldReason::MissingTimestamp, |r, _| {
            r.cells[0] = LegacyCell::Null
        }),
        (LegacyHoldReason::NumericTimestamp, |r, _| {
            r.cells[0] = LegacyCell::Number(45123.into())
        }),
        (LegacyHoldReason::InvalidTimestamp, |r, _| {
            r.cells[0] = LegacyCell::String("1700000000.1".into())
        }),
        (LegacyHoldReason::InvalidTimestamp, |r, _| {
            r.cells[4] = LegacyCell::String("1600000000.000001".into())
        }),
        (LegacyHoldReason::InvalidCellType, |r, _| {
            r.cells[0] = LegacyCell::Unusable {
                unusable: LegacyUnusableCell::Formula,
            }
        }),
        (LegacyHoldReason::NumericTimestamp, |r, _| {
            r.cells[3] = LegacyCell::Number(42.into())
        }),
        (LegacyHoldReason::MissingIdentifier, |r, _| {
            r.cells[1] = LegacyCell::Null
        }),
        (LegacyHoldReason::InvalidIdentifier, |r, _| {
            r.cells[1] = LegacyCell::Number(42.into())
        }),
        (LegacyHoldReason::InvalidCellType, |r, _| {
            r.cells[2] = LegacyCell::Null
        }),
        (LegacyHoldReason::InvalidRecord, |r, _| {
            r.cells[2] = LegacyCell::String("PRIVATE\0BODY".into())
        }),
        (LegacyHoldReason::InvalidFileMetadata, |r, _| {
            r.cells[5] = LegacyCell::Null
        }),
        (LegacyHoldReason::InvalidFileMetadata, |r, _| {
            r.cells[6] = LegacyCell::String("../PRIVATE".into())
        }),
        (LegacyHoldReason::InvalidFileMetadata, |r, _| {
            r.cells[7] = LegacyCell::String("not MIME".into())
        }),
        (LegacyHoldReason::InvalidFileMetadata, |r, _| {
            r.cells[8] = LegacyCell::Number((-1).into())
        }),
    ];
    for (expected, mutate) in cases {
        let mut r = full_row();
        let mut map = full_map();
        mutate(&mut r, &mut map);
        let converted = convert_legacy_rows(&[r], Some(&map), &mapping(), source()).unwrap();
        assert_eq!(converted.report.held[0].reason, *expected);
        let prepared = prepare_legacy_import(&converted, &mapping()).unwrap();
        assert!(valid(&prepared));
        assert!(prepared.page.events.is_empty());
        assert!(prepared.metadata.partial);
        let fixed = serde_json::to_value(expected).unwrap();
        assert_eq!(prepared.conversion.held[0].reason, fixed.as_str().unwrap());
        assert_eq!(prepared.conversion.rows[0].row_ordinal, 17);
        assert_eq!(prepared.conversion.held[0].record_index, 0);
        assert!(
            prepared.conversion.rows[0]
                .normalized_record_sha256
                .is_none()
        );
        let audit = serde_json::to_string(&prepared.conversion).unwrap();
        assert!(!audit.contains("PRIVATE") && !audit.contains("https://"));
        assert!(!audit.contains("U01") && !audit.contains("F01"));
    }
}
