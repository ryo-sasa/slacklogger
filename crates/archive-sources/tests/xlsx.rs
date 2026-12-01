use archive_core::SlackTs;
use archive_sources::*;
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    io::{Cursor, Read, Write},
};
use uuid::Uuid;

fn workbook(rows: &str, extra: &[(&str, &str)]) -> Vec<u8> {
    let mut writer = zip::ZipWriter::new(Cursor::new(Vec::new()));
    let opts =
        zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
    let sheet = format!(
        "<worksheet xmlns=\"http://schemas.openxmlformats.org/spreadsheetml/2006/main\"><dimension ref=\"A1:XFD1048576\"/><sheetData>{rows}</sheetData></worksheet>"
    );
    let files = [
        (
            "[Content_Types].xml",
            "<Types xmlns=\"http://schemas.openxmlformats.org/package/2006/content-types\"><Default Extension=\"rels\" ContentType=\"application/vnd.openxmlformats-package.relationships+xml\"/><Default Extension=\"xml\" ContentType=\"application/xml\"/><Override PartName=\"/xl/workbook.xml\" ContentType=\"application/vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml\"/><Override PartName=\"/xl/worksheets/sheet1.xml\" ContentType=\"application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml\"/><Override PartName=\"/xl/worksheets/sheet2.xml\" ContentType=\"application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml\"/><Override PartName=\"/xl/sharedStrings.xml\" ContentType=\"application/vnd.openxmlformats-officedocument.spreadsheetml.sharedStrings+xml\"/></Types>",
        ),
        (
            "_rels/.rels",
            "<Relationships xmlns=\"http://schemas.openxmlformats.org/package/2006/relationships\"><Relationship Id=\"office\" Type=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument\" Target=\"xl/workbook.xml\"/></Relationships>",
        ),
        (
            "xl/workbook.xml",
            "<workbook xmlns=\"http://schemas.openxmlformats.org/spreadsheetml/2006/main\" xmlns:r=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships\"><sheets><sheet name=\"PRIVATE_SENTINEL\" sheetId=\"1\" r:id=\"r1\"/><sheet name=\"second\" sheetId=\"2\" r:id=\"r2\"/></sheets></workbook>",
        ),
        (
            "xl/_rels/workbook.xml.rels",
            "<Relationships xmlns=\"http://schemas.openxmlformats.org/package/2006/relationships\"><Relationship Id=\"r1\" Type=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet\" Target=\"worksheets/sheet1.xml\"/><Relationship Id=\"r2\" Type=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet\" Target=\"worksheets/sheet2.xml\"/><Relationship Id=\"strings\" Type=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships/sharedStrings\" Target=\"sharedStrings.xml\"/></Relationships>",
        ),
        ("xl/worksheets/sheet1.xml", sheet.as_str()),
        ("xl/worksheets/sheet2.xml", sheet.as_str()),
        (
            "xl/sharedStrings.xml",
            "<sst xmlns=\"http://schemas.openxmlformats.org/spreadsheetml/2006/main\"><si><t>U01SYNTH001</t></si><si><t>synthetic &amp; inert</t></si></sst>",
        ),
    ];
    for (name, text) in files
        .into_iter()
        .filter(|(name, _)| !extra.iter().any(|(n, _)| n == name))
        .chain(extra.iter().copied())
    {
        writer.start_file(name, opts).unwrap();
        writer.write_all(text.as_bytes()).unwrap();
    }
    writer.finish().unwrap().into_inner()
}
fn ordinary_workbook(rows: &str, overrides: &[(&str, &str)]) -> Vec<u8> {
    let base = workbook(rows, &[]);
    let mut archive = zip::ZipArchive::new(Cursor::new(base)).unwrap();
    let mut files = BTreeMap::new();
    for i in 0..archive.len() {
        let mut f = archive.by_index(i).unwrap();
        let mut text = String::new();
        f.read_to_string(&mut text).unwrap();
        files.insert(f.name().unwrap().into_owned(), text);
    }
    let types = files.get_mut("[Content_Types].xml").unwrap();
    *types = types.replace("</Types>", "<Override PartName=\"/docProps/core.xml\" ContentType=\"application/vnd.openxmlformats-package.core-properties+xml\"/><Override PartName=\"/docProps/app.xml\" ContentType=\"application/vnd.openxmlformats-officedocument.extended-properties+xml\"/><Override PartName=\"/xl/theme/theme1.xml\" ContentType=\"application/vnd.openxmlformats-officedocument.theme+xml\"/><Override PartName=\"/xl/styles.xml\" ContentType=\"application/vnd.openxmlformats-officedocument.spreadsheetml.styles+xml\"/></Types>");
    let root_rels = files.get_mut("_rels/.rels").unwrap();
    *root_rels = root_rels.replace("</Relationships>", "<Relationship Id=\"core\" Type=\"http://schemas.openxmlformats.org/package/2006/relationships/metadata/core-properties\" Target=\"docProps/core.xml\"/><Relationship Id=\"app\" Type=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships/extended-properties\" Target=\"docProps/app.xml\"/></Relationships>");
    let workbook_rels = files.get_mut("xl/_rels/workbook.xml.rels").unwrap();
    *workbook_rels = workbook_rels.replace("</Relationships>", "<Relationship Id=\"theme\" Type=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships/theme\" Target=\"theme/theme1.xml\"/><Relationship Id=\"styles\" Type=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships/styles\" Target=\"styles.xml\"/></Relationships>");
    files.insert("docProps/core.xml".to_owned(), "<cp:coreProperties xmlns:cp=\"http://schemas.openxmlformats.org/package/2006/metadata/core-properties\" xmlns:dc=\"http://purl.org/dc/elements/1.1/\" xmlns:dcterms=\"http://purl.org/dc/terms/\" xmlns:xsi=\"http://www.w3.org/2001/XMLSchema-instance\"><dc:creator>U99METADATA999</dc:creator><dc:title>ANCILLARY_SENTINEL</dc:title><dcterms:created xsi:type=\"dcterms:W3CDTF\">2026-10-02T00:00:00Z</dcterms:created></cp:coreProperties>".to_owned());
    files.insert("docProps/app.xml".to_owned(), "<Properties xmlns=\"http://schemas.openxmlformats.org/officeDocument/2006/extended-properties\" xmlns:vt=\"http://schemas.openxmlformats.org/officeDocument/2006/docPropsVTypes\"><Application>Synthetic Excel Writer</Application><TitlesOfParts><vt:vector size=\"2\" baseType=\"lpstr\"><vt:lpstr>ANCILLARY_SENTINEL</vt:lpstr><vt:lpstr>second</vt:lpstr></vt:vector></TitlesOfParts></Properties>".to_owned());
    files.insert("xl/theme/theme1.xml".to_owned(), "<a:theme xmlns:a=\"http://schemas.openxmlformats.org/drawingml/2006/main\" name=\"ANCILLARY_SENTINEL\"><a:themeElements><a:clrScheme name=\"synthetic\"><a:dk1><a:sysClr val=\"windowText\" lastClr=\"000000\"/></a:dk1></a:clrScheme><a:fontScheme name=\"synthetic\"><a:majorFont><a:latin typeface=\"Calibri\"/></a:majorFont><a:minorFont><a:latin typeface=\"Calibri\"/></a:minorFont></a:fontScheme><a:fmtScheme name=\"synthetic\"/></a:themeElements></a:theme>".to_owned());
    files.insert("xl/styles.xml".to_owned(), "<styleSheet xmlns=\"http://schemas.openxmlformats.org/spreadsheetml/2006/main\"><numFmts count=\"1\"><numFmt numFmtId=\"164\" formatCode=\"yyyy-mm-dd\"/></numFmts><fonts count=\"1\"><font><sz val=\"11\"/><name val=\"Calibri\"/></font></fonts><fills count=\"2\"><fill><patternFill patternType=\"none\"/></fill><fill><patternFill patternType=\"gray125\"/></fill></fills><borders count=\"1\"><border/></borders><cellStyleXfs count=\"1\"><xf numFmtId=\"0\" fontId=\"0\" fillId=\"0\" borderId=\"0\"/></cellStyleXfs><cellXfs count=\"2\"><xf numFmtId=\"0\" fontId=\"0\" fillId=\"0\" borderId=\"0\" xfId=\"0\"/><xf numFmtId=\"164\" fontId=\"0\" fillId=\"0\" borderId=\"0\" xfId=\"0\"/></cellXfs></styleSheet>".to_owned());
    for (name, text) in overrides {
        files.insert((*name).to_owned(), (*text).to_owned());
    }
    let mut writer = zip::ZipWriter::new(Cursor::new(Vec::new()));
    let options = zip::write::SimpleFileOptions::default()
        .compression_method(zip::CompressionMethod::Deflated);
    for (name, text) in files {
        writer.start_file(name, options).unwrap();
        writer.write_all(text.as_bytes()).unwrap();
    }
    writer.finish().unwrap().into_inner()
}
fn select(sheet_index: usize, first_row: u32, last_row: u32) -> XlsxSelection {
    XlsxSelection {
        sheet_index,
        first_row,
        last_row,
        column_count: 3,
    }
}
fn good_row(row: u32, timestamp: &str) -> String {
    format!(
        "<row r=\"{row}\"><c r=\"A{row}\" {timestamp}</c><c r=\"B{row}\" t=\"s\"><v>0</v></c><c r=\"C{row}\" t=\"s\"><v>1</v></c></row>"
    )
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
fn converted(
    bytes: &[u8],
    selection: &[XlsxSelection],
    columns: Option<&LegacyColumnMap>,
) -> XlsxConversion {
    convert_xlsx(
        bytes,
        selection,
        columns,
        &ImportMapping::single(
            Uuid::from_u128(1),
            Uuid::from_u128(2),
            "T01SYNTH001",
            "C01SYNTH001",
        )
        .unwrap(),
        Uuid::from_u128(3),
        SlackTs::parse("1900000000.000001").unwrap(),
    )
    .unwrap()
}
#[test]
fn genuine_strings_and_workbook_identity() {
    let bytes = workbook(
        &good_row(4, "t=\"inlineStr\"><is><t>1700000000.000001</t></is>"),
        &[],
    );
    let out = converted(&bytes, &[select(0, 4, 4)], Some(&columns()));
    assert_eq!(out.conversion.batch.events.len(), 1);
    assert_eq!(
        out.conversion.report.original_source.original_sha256,
        format!("{:x}", Sha256::digest(&bytes))
    );
    assert_ne!(
        out.conversion.report.original_source.original_sha256,
        out.conversion.report.normalized_bytes_sha256
    );
    assert_eq!(out.origins[0].original_row, 4);
    assert!(!format!("{out:?}").contains("PRIVATE_SENTINEL"));
    assert!(!format!("{out:?}").contains("synthetic & inert"));
}
#[test]
fn numeric_dates_formula_cached_identity_and_missing_schema_hold() {
    for (timestamp, reason) in [
        ("s=\"1\"><v>45200</v>", LegacyHoldReason::NumericTimestamp),
        (
            "t=\"str\"><f>PRIVATE_SENTINEL()</f><v>1700000000.000001</v>",
            LegacyHoldReason::InvalidCellType,
        ),
    ] {
        let bytes = workbook(&good_row(1, timestamp), &[]);
        let out = converted(&bytes, &[select(0, 1, 1)], Some(&columns()));
        assert!(out.conversion.batch.events.is_empty());
        assert_eq!(out.conversion.report.held[0].reason, reason);
        let missing = converted(&bytes, &[select(0, 1, 1)], None);
        assert_eq!(
            missing.conversion.report.held[0].reason,
            LegacyHoldReason::MissingSchema
        );
    }
}
#[test]
fn sparse_sheets_chunks_preserve_ordinals_and_candidate_ids() {
    let rows = format!(
        "{}{}",
        good_row(2, "t=\"inlineStr\"><is><t>1700000000.000001</t></is>"),
        good_row(99, "t=\"inlineStr\"><is><t>1700000000.000002</t></is>")
    );
    let bytes = workbook(&rows, &[]);
    let full = converted(
        &bytes,
        &[select(0, 2, 99), select(1, 2, 99)],
        Some(&columns()),
    );
    let chunk = converted(&bytes, &[select(1, 99, 99)], Some(&columns()));
    assert_eq!(
        full.origins
            .iter()
            .map(|r| r.row_ordinal)
            .collect::<Vec<_>>(),
        [1, 98, 1_048_577, 1_048_674]
    );
    assert_eq!(
        full.conversion.report.rows[3].event_id,
        chunk.conversion.report.rows[0].event_id
    );
}
#[test]
fn unsafe_members_dtd_invalid_zip_and_limits_fail_redacted() {
    assert_eq!(
        decode_xlsx(b"not zip", &[select(0, 1, 1)]).unwrap_err(),
        XlsxError::InvalidZip
    );
    for (name, content, expected) in [
        ("../private.xml", "<x/>", XlsxError::UnsafeZip),
        (
            "hidden.xml",
            "<!DOCTYPE x [<!ENTITY secret 'PRIVATE_SENTINEL'>]><x/>",
            XlsxError::InvalidXml,
        ),
        (
            "macro.bin",
            "PRIVATE_SENTINEL",
            XlsxError::UnsupportedWorkbook,
        ),
    ] {
        let bytes = workbook("", &[(name, content)]);
        let error = decode_xlsx(&bytes, &[select(0, 1, 1)]).unwrap_err();
        assert_eq!(error, expected);
        assert!(!error.to_string().contains("PRIVATE_SENTINEL"));
    }
    let bytes = workbook("", &[]);
    assert_eq!(
        decode_xlsx(&bytes, &[select(0, 0, 1)]).unwrap_err(),
        XlsxError::InvalidSelection
    );
    assert_eq!(
        decode_xlsx(&vec![0; 16 * 1024 * 1024 + 1], &[select(0, 1, 1)]).unwrap_err(),
        XlsxError::LimitExceeded
    );
}
#[test]
fn empty_and_unsupported_types_remain_distinct() {
    let bytes = workbook(
        "<row r=\"7\"><c r=\"A7\"/><c r=\"B7\" t=\"b\"><v>1</v></c><c r=\"C7\" t=\"e\"><v>#REF!</v></c></row>",
        &[],
    );
    let decoded = decode_xlsx(&bytes, &[select(0, 7, 7)]).unwrap();
    assert_eq!(decoded.rows[0].cells[0], LegacyCell::Null);
    assert!(matches!(
        decoded.rows[0].cells[1],
        LegacyCell::Unusable { .. }
    ));
    assert!(matches!(
        decoded.rows[0].cells[2],
        LegacyCell::Unusable { .. }
    ));
}

#[test]
fn duplicate_member_and_nesting_and_column_bounds_fail_closed() {
    let bytes = workbook("", &[]);
    // Duplicate central-directory name without relying on writer duplicate policy.
    let mut duplicate = bytes.clone();
    let old = b"xl/worksheets/sheet2.xml";
    let new = b"xl/worksheets/sheet1.xml";
    for i in 0..duplicate.len() - old.len() {
        if &duplicate[i..i + old.len()] == old {
            duplicate[i..i + old.len()].copy_from_slice(new);
        }
    }
    assert_eq!(
        decode_xlsx(&duplicate, &[select(0, 1, 1)]).unwrap_err(),
        XlsxError::UnsafeZip
    );
    let nested = format!("{}{}", "<x>".repeat(33), "</x>".repeat(33));
    assert_eq!(
        decode_xlsx(
            &workbook("", &[("nested.xml", &nested)]),
            &[select(0, 1, 1)]
        )
        .unwrap_err(),
        XlsxError::LimitExceeded
    );
    let wide = workbook("<row r=\"1\"><c r=\"D1\"/></row>", &[]);
    assert_eq!(
        decode_xlsx(&wide, &[select(0, 1, 1)]).unwrap_err(),
        XlsxError::InvalidSelection
    );
}

#[test]
#[ignore = "captured by reader_emits_no_stdout_or_stderr"]
fn silent_reader_child() {
    let bytes = workbook(
        &good_row(1, "t=\"inlineStr\"><is><t>1700000000.000001</t></is>"),
        &[],
    );
    let _ = converted(&bytes, &[select(0, 1, 1)], Some(&columns()));
    let _ = decode_xlsx(b"PRIVATE_SENTINEL", &[select(0, 1, 1)]);
}
#[test]
fn reader_emits_no_stdout_or_stderr() {
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "silent_reader_child",
            "--ignored",
            "--nocapture",
            "--quiet",
        ])
        .output()
        .unwrap();
    assert!(output.status.success());
    assert!(output.stderr.is_empty());
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(!stdout.contains("PRIVATE_SENTINEL"));
    assert!(!stdout.contains("synthetic"));
    assert!(stdout.contains("1 passed"));
}

#[test]
fn package_namespace_nested_values_and_selection_bounds() {
    for (name, xml) in [
        (
            "[Content_Types].xml",
            "<Types xmlns=\"http://schemas.openxmlformats.org/package/2006/content-types\"/>",
        ),
        (
            "_rels/.rels",
            "<Relationships xmlns=\"http://schemas.openxmlformats.org/package/2006/relationships\"/>",
        ),
        (
            "xl/workbook.xml",
            "<workbook xmlns=\"urn:foreign\"><sheets/></workbook>",
        ),
        (
            "xl/workbook.xml",
            "<workbook xmlns=\"http://schemas.openxmlformats.org/spreadsheetml/2006/main\"><sheets><sheet r:id=\"r1\"/></sheets></workbook>",
        ),
    ] {
        assert_eq!(
            decode_xlsx(&workbook("", &[(name, xml)]), &[select(0, 1, 1)]).unwrap_err(),
            XlsxError::UnsupportedWorkbook
        );
    }
    for value in [
        "<v><t>0</t></v>",
        "<v>0</v><v>1</v>",
        "identity<v>0</v>",
        "<is><t>hidden</t></is>",
    ] {
        let row = format!("<row r=\"1\"><c r=\"A1\" t=\"s\">{value}</c></row>");
        assert_eq!(
            decode_xlsx(&workbook(&row, &[]), &[select(0, 1, 1)]).unwrap_err(),
            XlsxError::UnsupportedWorkbook
        );
    }
    let ranges = (1..=257).map(|r| select(0, r, r)).collect::<Vec<_>>();
    assert_eq!(
        decode_xlsx(&workbook("", &[]), &ranges).unwrap_err(),
        XlsxError::InvalidSelection
    );
    let refs = "&amp;".repeat(1024 * 1024 + 1);
    let strings = format!(
        "<sst xmlns=\"http://schemas.openxmlformats.org/spreadsheetml/2006/main\"><si><t>{refs}</t></si></sst>"
    );
    assert_eq!(
        decode_xlsx(
            &workbook("", &[("xl/sharedStrings.xml", &strings)]),
            &[select(0, 1, 1)]
        )
        .unwrap_err(),
        XlsxError::LimitExceeded
    );
}

#[test]
fn escaped_literal_text_is_inert_and_many_ranges_do_not_reset_ordinals() {
    let row = "<row r=\"9\"><c r=\"A9\" t=\"inlineStr\"><is><t>&lt;script&gt;&#65;&amp;&quot;&apos;&lt;/script&gt;</t></is></c></row>";
    let bytes = workbook(row, &[]);
    let ranges = (1..=256).map(|r| select(0, r, r)).collect::<Vec<_>>();
    let decoded = decode_xlsx(&bytes, &ranges).unwrap();
    assert_eq!(decoded.rows.len(), 1);
    assert_eq!(decoded.rows[0].row_ordinal, 8);
    assert_eq!(
        decoded.rows[0].cells[0],
        LegacyCell::String("<script>A&\"'</script>".to_owned())
    );
}

#[test]
fn bounded_corrupt_zip_samples_never_panic() {
    let bytes = workbook("", &[]);
    for length in (0..bytes.len()).step_by(47) {
        let result = std::panic::catch_unwind(|| decode_xlsx(&bytes[..length], &[select(0, 1, 1)]));
        assert!(result.is_ok());
        assert!(result.unwrap().is_err());
    }
    for position in (0..bytes.len()).step_by(71) {
        let mut corrupt = bytes.clone();
        corrupt[position] ^= 0xff;
        assert!(std::panic::catch_unwind(|| decode_xlsx(&corrupt, &[select(0, 1, 1)])).is_ok());
    }
}

#[test]
fn ordinary_deflated_metadata_theme_and_styles_are_inert() {
    let rows = format!(
        "<row r=\"1\"><c r=\"A1\" t=\"inlineStr\"><is><t>ts header</t></is></c></row>{}{}{}",
        good_row(2, "t=\"inlineStr\"><is><t>1700000000.000001</t></is>"),
        good_row(3, "s=\"1\"><v>45200</v>"),
        good_row(
            4,
            "t=\"str\"><f>NEVER_EVALUATE()</f><v>1700000000.000002</v>"
        )
    );
    let bytes = ordinary_workbook(&rows, &[]);
    let mut zip = zip::ZipArchive::new(Cursor::new(&bytes)).unwrap();
    for i in 0..zip.len() {
        assert_eq!(
            zip.by_index(i).unwrap().compression(),
            zip::CompressionMethod::Deflated
        );
    }
    let decoded = decode_xlsx(&bytes, &[select(0, 2, 4)]).unwrap();
    assert_eq!(
        decoded
            .rows
            .iter()
            .map(|r| r.row_ordinal)
            .collect::<Vec<_>>(),
        [1, 2, 3]
    );
    assert!(matches!(decoded.rows[1].cells[0], LegacyCell::Number(_)));
    assert!(matches!(
        decoded.rows[2].cells[0],
        LegacyCell::Unusable {
            unusable: LegacyUnusableCell::Formula
        }
    ));
    let output = converted(&bytes, &[select(0, 2, 4)], Some(&columns()));
    assert_eq!(output.conversion.batch.events.len(), 1);
    assert_eq!(output.conversion.report.held.len(), 2);
    assert_eq!(
        output.conversion.batch.events[0].source.ts.as_str(),
        "1700000000.000001"
    );
    match &output.conversion.batch.events[0].change {
        archive_core::Change::Upsert {
            author_id, text, ..
        } => {
            assert_eq!(author_id, "U01SYNTH001");
            assert_eq!(text, "synthetic & inert");
        }
        _ => panic!("expected synthetic upsert"),
    }
    assert!(!format!("{decoded:?}{output:?}").contains("ANCILLARY_SENTINEL"));
    assert!(!format!("{decoded:?}{output:?}").contains("U99METADATA999"));
    let missing = converted(&bytes, &[select(0, 2, 4)], None);
    assert_eq!(missing.conversion.report.held.len(), 3);
}

#[test]
fn ancillary_dtd_external_relationship_unknown_mime_and_foreign_roots_fail() {
    for (name, text, expected) in [
        (
            "docProps/core.xml",
            "<!DOCTYPE cp:coreProperties [<!ENTITY unsafe 'secret'>]><cp:coreProperties xmlns:cp=\"http://schemas.openxmlformats.org/package/2006/metadata/core-properties\"/>",
            XlsxError::InvalidXml,
        ),
        (
            "docProps/app.xml",
            "<Properties xmlns=\"urn:foreign\"/>",
            XlsxError::UnsupportedWorkbook,
        ),
        (
            "xl/theme/theme1.xml",
            "<a:theme xmlns:a=\"urn:foreign\"/>",
            XlsxError::UnsupportedWorkbook,
        ),
        (
            "xl/theme/theme1.xml",
            "<a:theme/>",
            XlsxError::UnsupportedWorkbook,
        ),
        (
            "docProps/core.xml",
            "<cp:coreProperties xmlns:cp=\"http://schemas.openxmlformats.org/package/2006/metadata/core-properties\"><cp:title>&unknown;</cp:title></cp:coreProperties>",
            XlsxError::InvalidXml,
        ),
        (
            "docProps/app.xml",
            "<?unsafe execute?><Properties xmlns=\"http://schemas.openxmlformats.org/officeDocument/2006/extended-properties\"/>",
            XlsxError::InvalidXml,
        ),
        (
            "docProps/custom.xml",
            "<Properties xmlns=\"http://schemas.openxmlformats.org/officeDocument/2006/custom-properties\"/>",
            XlsxError::UnsupportedWorkbook,
        ),
    ] {
        assert_eq!(
            decode_xlsx(&ordinary_workbook("", &[(name, text)]), &[select(0, 1, 1)]).unwrap_err(),
            expected
        );
    }
    let base = ordinary_workbook("", &[]);
    let mut archive = zip::ZipArchive::new(Cursor::new(&base)).unwrap();
    for (name, old, new) in [
        (
            "[Content_Types].xml",
            "application/vnd.openxmlformats-package.core-properties+xml",
            "application/unknown",
        ),
        (
            "_rels/.rels",
            "Target=\"docProps/core.xml\"",
            "Target=\"https://invalid.example/metadata\" TargetMode=\"External\"",
        ),
        (
            "xl/_rels/workbook.xml.rels",
            "Target=\"theme/theme1.xml\"",
            "Target=\"https://invalid.example/theme\" TargetMode=\"External\"",
        ),
        ("_rels/.rels", "Id=\"core\"", "Id=\"office\""),
    ] {
        let mut text = String::new();
        archive
            .by_name(name)
            .unwrap()
            .read_to_string(&mut text)
            .unwrap();
        let bad = text.replace(old, new);
        assert_eq!(
            decode_xlsx(&ordinary_workbook("", &[(name, &bad)]), &[select(0, 1, 1)]).unwrap_err(),
            XlsxError::UnsupportedWorkbook
        );
    }
}

#[test]
fn reference_only_mapping_retains_both_lineages_and_mixed_complete_metadata() {
    let mut map = columns();
    map.column_count = 6;
    map.attachments = LegacyAttachmentMapping::ReferenceColumns(vec![
        LegacyFileColumns {
            id: Some(3),
            name: None,
            mime_type: None,
            size: None,
        },
        LegacyFileColumns {
            id: Some(4),
            name: Some(5),
            mime_type: None,
            size: None,
        },
    ]);
    let mut rows = String::new();
    for r in [2, 99] {
        let base = good_row(r, "t=\"inlineStr\"><is><t>1700000000.000001</t></is>");
        rows.push_str(&base.replace("</row>", &format!("<c r=\"D{r}\" t=\"inlineStr\"><is><t>F01SYNTH001</t></is></c><c r=\"E{r}\" t=\"inlineStr\"><is><t>F01SYNTH002</t></is></c><c r=\"F{r}\" t=\"inlineStr\"><is><t>synthetic.txt</t></is></c></row>")));
    }
    let bytes = workbook(&rows, &[]);
    let mut selection = select(1, 2, 99);
    selection.column_count = 6;
    let full = converted(&bytes, &[selection], Some(&map));
    assert_eq!(full.conversion.batch.events.len(), 2);
    assert!(!full.conversion.report.coverage.complete);
    assert!(full.conversion.report.held.is_empty());
    let target = ImportMapping::single(
        Uuid::from_u128(1),
        Uuid::from_u128(2),
        "T01SYNTH001",
        "C01SYNTH001",
    )
    .unwrap();
    let metadata = full.conversion.batch.metadata(&target).unwrap();
    assert_eq!(metadata.attachments_unresolved, 2);
    match &full.conversion.batch.events[1].change {
        archive_core::Change::Upsert {
            files,
            unresolved_files,
            ..
        } => {
            assert_eq!(files.len(), 1);
            assert_eq!(unresolved_files.len(), 1);
            assert_eq!(unresolved_files[0].lineage.record_index, 1);
            assert_eq!(
                unresolved_files[0].lineage.source_file_sha256,
                full.conversion.report.normalized_bytes_sha256
            );
            assert_ne!(
                unresolved_files[0].lineage.source_file_sha256,
                full.conversion.report.original_source.original_sha256
            );
        }
        _ => panic!("expected synthetic upsert"),
    }
    assert_eq!(full.origins[1].row_ordinal, 1_048_674);
    selection.first_row = 99;
    let chunk = converted(&bytes, &[selection], Some(&map));
    assert_eq!(
        full.conversion.report.rows[1].event_id,
        chunk.conversion.report.rows[0].event_id
    );
    chunk.conversion.batch.metadata(&target).unwrap();
}
