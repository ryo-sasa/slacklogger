use archive_core::*;
use uuid::Uuid;
fn empty() -> ImportConversionMetadata {
    ImportConversionMetadata {
        source_id: Uuid::from_u128(1),
        original_source_sha256: "a".repeat(64),
        converter_revision: "legacy-decoded-table-v2".into(),
        standard_parser_revision: "synthetic-v4".into(),
        column_map_sha256: None,
        normalized_source_sha256: "b".repeat(64),
        rows: vec![],
        held: vec![],
        xlsx_origins: vec![],
    }
}
#[test]
fn immutable_hash_observation_exclusion_and_bounds() {
    let a = empty();
    let mut b = a.clone();
    b.source_id = Uuid::from_u128(2);
    assert_eq!(a.immutable_sha256().unwrap(), b.immutable_sha256().unwrap());
    b.original_source_sha256 = "c".repeat(64);
    assert_ne!(a.immutable_sha256().unwrap(), b.immutable_sha256().unwrap());
    b.rows.push(ImportConversionRow {
        record_index: 0,
        row_ordinal: u64::MAX,
        event_id: "fixed".into(),
        normalized_record_sha256: None,
    });
    assert!(b.immutable_sha256().is_err());
}
