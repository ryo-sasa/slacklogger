//! Read-only, metadata-only native parser check. No DB/Slack/credential access.
//! Internal UUIDs are explicitly synthetic dry-run values, never bindings.
use archive_core::SourceKind;
use archive_sources::{
    ImportMapping, ImportParser, ImportProvenance, OfflineImportOptions, preflight_offline_import,
};
use std::io::{Read, Write};
use uuid::Uuid;
fn run() -> Result<(), ()> {
    let options = OfflineImportOptions::default();
    let mut bytes = Vec::new();
    std::io::stdin()
        .take(options.max_input_bytes as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| ())?;
    if bytes.len() > options.max_input_bytes {
        return Err(());
    }
    let mapping = ImportMapping::single(
        Uuid::from_u128(1),
        Uuid::from_u128(2),
        "T06QNS223C4",
        "C073XQXCZU6",
    )
    .map_err(|_| ())?;
    let provenance = ImportProvenance::new(
        "k22-readonly-native-preflight",
        "2026-10-05T00:00:00Z",
        SourceKind::Import,
    )
    .map_err(|_| ())?;
    let report = preflight_offline_import(
        &bytes,
        &ImportParser::default(),
        &mapping,
        provenance,
        options,
    )
    .map_err(|_| ())?;
    let value = serde_json::json!({"binding_state":"synthetic_unapproved_dry_run","report":report});
    let encoded = serde_json::to_vec(&value).map_err(|_| ())?;
    std::io::stdout().write_all(&encoded).map_err(|_| ())?;
    Ok(())
}
fn main() {
    if run().is_err() {
        eprintln!("k22 native preflight rejected");
        std::process::exit(1);
    }
}
