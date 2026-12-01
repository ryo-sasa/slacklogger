//! Pure preparation. Enumeration covers only the selected conversion chunk.
use crate::{ImportMapping, LegacyConversionBatch, XlsxConversion};
use archive_core::{
    ArchiveError, ImportConversionHold, ImportConversionMetadata, ImportConversionOrigin,
    ImportConversionRow, ImportPageMetadata, ImportScope, ImportSourcePageState, IngestPage,
};
use std::fmt;
#[derive(Clone, Eq, PartialEq)]
pub struct PreparedLegacyImport {
    pub page: IngestPage,
    pub metadata: ImportPageMetadata,
    pub scope: ImportScope,
    pub source_state: ImportSourcePageState,
    pub conversion: ImportConversionMetadata,
}
impl fmt::Debug for PreparedLegacyImport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PreparedLegacyImport")
            .field("records_seen", &self.metadata.records_seen)
            .field("records_held", &self.metadata.records_held)
            .finish_non_exhaustive()
    }
}
fn code(v: &impl serde::Serialize) -> Result<String, ArchiveError> {
    serde_json::to_value(v)
        .map_err(|_| ArchiveError::Internal)?
        .as_str()
        .map(str::to_owned)
        .ok_or(ArchiveError::Internal)
}
pub fn prepare_legacy_import(
    batch: &LegacyConversionBatch,
    mapping: &ImportMapping,
) -> Result<PreparedLegacyImport, ArchiveError> {
    mapping.validate()?; // Includes explicit allowlist, even for empty/all-held batches.
    if mapping.allowed_channel_ids.iter().any(|id| {
        let b = id.as_bytes();
        b.len() <= 1
            || b.len() > archive_core::MAX_IDENTIFIER_CHARS
            || !b"CGD".contains(&b[0])
            || !b[1..]
                .iter()
                .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
            || !b[1..].iter().any(u8::is_ascii_digit)
    }) {
        return Err(ArchiveError::InvalidInput("invalid_legacy_allowlist"));
    }
    let r = &batch.report;
    let metadata = batch.batch.metadata(mapping)?;
    if r.coverage != batch.batch.report.coverage
        || r.original_source.observed_at.as_str() != metadata.observed_at
        || r.held.len() != batch.batch.held.len()
    {
        return Err(ArchiveError::InvalidInput("invalid_conversion_report"));
    }
    let mut counts = std::collections::BTreeMap::new();
    for h in &r.held {
        *counts.entry(h.reason).or_insert(0_u64) += 1;
        if r.rows
            .get(h.record_index)
            .is_none_or(|row| row.row_ordinal != h.row_ordinal || row.event_id != h.event_id)
            || batch
                .batch
                .held
                .iter()
                .find(|v| v.record_index == h.record_index)
                .is_none_or(|v| {
                    v.reason != h.standard_reason || v.event_id.as_ref() != Some(&h.event_id)
                })
        {
            return Err(ArchiveError::InvalidInput("invalid_conversion_report"));
        }
    }
    if counts != r.held_by_reason {
        return Err(ArchiveError::InvalidInput("invalid_conversion_report"));
    }
    let conversion = ImportConversionMetadata {
        source_id: r.original_source.source_id,
        original_source_sha256: r.original_source.original_sha256.clone(),
        converter_revision: r.converter_revision.clone(),
        standard_parser_revision: r.standard_parser_revision.clone(),
        column_map_sha256: r.column_map_sha256.clone(),
        normalized_source_sha256: r.normalized_bytes_sha256.clone(),
        rows: r
            .rows
            .iter()
            .map(|v| ImportConversionRow {
                record_index: v.record_index as u64,
                row_ordinal: v.row_ordinal,
                event_id: v.event_id.clone(),
                normalized_record_sha256: v.normalized_record_sha256.clone(),
            })
            .collect(),
        held: r
            .held
            .iter()
            .map(|v| {
                Ok(ImportConversionHold {
                    record_index: v.record_index as u64,
                    reason: code(&v.reason)?,
                    field: v.field.as_ref().map(code).transpose()?,
                    column_index: v.column_index.map(|v| v as u64),
                    attachment_index: v.attachment_index.map(|v| v as u64),
                })
            })
            .collect::<Result<_, ArchiveError>>()?,
        xlsx_origins: Vec::new(),
    };
    assemble(batch, mapping, metadata, conversion)
}
fn assemble(
    batch: &LegacyConversionBatch,
    mapping: &ImportMapping,
    metadata: ImportPageMetadata,
    conversion: ImportConversionMetadata,
) -> Result<PreparedLegacyImport, ArchiveError> {
    let key = conversion.checkpoint_key(
        mapping.workspace_id,
        mapping.channel_id,
        &mapping.team_id,
        &mapping.slack_channel_id,
    )?;
    let page = IngestPage {
        workspace_id: mapping.workspace_id,
        channel_id: mapping.channel_id,
        checkpoint_key: key.clone(),
        next_cursor: None,
        events: batch.batch.events.clone(),
    };
    let scope = ImportScope::new(
        key,
        mapping.team_id.clone(),
        mapping.slack_channel_id.clone(),
        "legacy_conversion",
        None,
        None,
        None,
    )?;
    conversion.validate(&page, &metadata, &scope)?;
    Ok(PreparedLegacyImport {
        page,
        metadata,
        scope,
        conversion,
        // Unseen workbook rows are not enumerated. Even a valid chunk is limited.
        source_state: ImportSourcePageState {
            enumeration_complete: true,
            source_limited: true,
            source_cursor: None,
            thread_parents: None,
            reactions: Vec::new(),
        },
    })
}
pub fn prepare_xlsx_import(
    batch: &XlsxConversion,
    mapping: &ImportMapping,
) -> Result<PreparedLegacyImport, ArchiveError> {
    let prepared = prepare_legacy_import(&batch.conversion, mapping)?;
    let mut conversion = prepared.conversion;
    if batch.origins.len() != conversion.rows.len() {
        return Err(ArchiveError::InvalidInput("invalid_conversion_origins"));
    }
    for (i, o) in batch.origins.iter().enumerate() {
        if o.row_ordinal != conversion.rows[i].row_ordinal {
            return Err(ArchiveError::InvalidInput("invalid_conversion_origins"));
        }
        conversion.xlsx_origins.push(ImportConversionOrigin {
            record_index: i as u64,
            sheet_index: o.sheet_index as u64,
            original_row: o.original_row as u64,
        });
    }
    assemble(&batch.conversion, mapping, prepared.metadata, conversion)
}
