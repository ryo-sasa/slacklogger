//! Explicit conversion of already-decoded tabular snapshots, not an Excel reader.
//!
//! Only synthetic rows are approved for this prototype. No headers, paths,
//! labels, Excel dates, or project JSON are interpreted as Slack identities.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use archive_core::{
    MAX_IDENTIFIER_CHARS, MAX_INGEST_PAGE_EVENTS, SlackTs, SourceKind, normalize_message_text,
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Number, Value};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::{
    HoldReason, ImportBatch, ImportCoverage, ImportMapping, ImportParser, ImportProvenance,
};

pub const LEGACY_CONVERTER_REVISION: &str = "legacy-decoded-table-v2";
pub const MAX_LEGACY_ROWS: usize = MAX_INGEST_PAGE_EVENTS;
pub const MAX_LEGACY_COLUMNS: usize = 1_024;
pub const MAX_LEGACY_DECODED_BYTES: usize = 16 * 1_024 * 1_024;
const MAX_FILE_COLUMNS: usize = 256;

/// Preserve the decoder's cell type. A numeric cell can never supply a ts or ID,
/// even if it happens to print as an integer or has an Excel date display format.
#[derive(Clone, Deserialize, PartialEq, Serialize)]
#[serde(untagged)]
pub enum LegacyCell {
    Unusable { unusable: LegacyUnusableCell },
    String(String),
    Number(Number),
    Null,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum LegacyUnusableCell {
    Formula,
    Boolean,
    Error,
    Unsupported,
}

impl fmt::Debug for LegacyCell {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::String(_) => "String([redacted])",
            Self::Number(_) => "Number([redacted])",
            Self::Null => "Null",
            Self::Unusable { .. } => "Unusable([redacted])",
        })
    }
}

/// A globally assigned, zero-based original-source ordinal, not a sheet-local
/// row number or the position in a filtered/chunked batch. Gaps are allowed.
#[derive(Clone, Deserialize, PartialEq, Serialize)]
pub struct LegacyDecodedRow {
    pub row_ordinal: u64,
    pub cells: Vec<LegacyCell>,
}

impl fmt::Debug for LegacyDecodedRow {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("LegacyDecodedRow")
            .field("row_ordinal", &self.row_ordinal)
            .field("column_count", &self.cells.len())
            .finish()
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum LegacyAuthorKind {
    User,
    Bot,
    App,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct LegacyAuthorColumn {
    pub column: usize,
    pub kind: LegacyAuthorKind,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct LegacyFileColumns {
    pub id: Option<usize>,
    pub name: Option<usize>,
    pub mime_type: Option<usize>,
    pub size: Option<usize>,
}

/// Attachment absence must be confirmed, not inferred by failing to map files.
/// Each `Columns` entry describes one metadata slot, with all-null cells meaning
/// that slot is unused. A partially populated slot holds the entire message.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "kind", content = "files", rename_all = "snake_case")]
pub enum LegacyAttachmentMapping {
    Unconfirmed,
    ConfirmedAbsent,
    Columns(Vec<LegacyFileColumns>),
    ReferenceColumns(Vec<LegacyFileColumns>),
}

/// Exact zero-based column indices in one caller-confirmed decoded row layout.
/// Missing required mappings hold rows rather than being guessed from headers.
/// `None` for thread/edited ts means no such reference/version is established;
/// it does not prove that historical threads/edits never existed.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct LegacyColumnMap {
    pub column_count: usize,
    pub message_ts: Option<usize>,
    pub author: Option<LegacyAuthorColumn>,
    pub text: Option<usize>,
    pub thread_ts: Option<usize>,
    pub edited_ts: Option<usize>,
    pub attachments: LegacyAttachmentMapping,
}

/// Metadata supplied by the byte decoder or an explicitly mapped decoded caller. This module does not read
/// or verify original bytes. A UUID, rather than a path/name, labels the source.
/// The observation timestamp is audit data and never becomes a content version.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct LegacyOriginalSource {
    pub source_id: Uuid,
    pub original_sha256: String,
    pub observed_at: SlackTs,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum LegacyField {
    MessageTs,
    AuthorId,
    Text,
    ThreadTs,
    EditedTs,
    Attachments,
    FileId,
    FileName,
    FileMimeType,
    FileSize,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum LegacyHoldCategory {
    MappingUnconfirmed,
    InvalidData,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum LegacyHoldReason {
    MissingSchema,
    MissingFieldMapping,
    MissingColumn,
    InvalidRowShape,
    MissingTimestamp,
    NumericTimestamp,
    InvalidTimestamp,
    MissingIdentifier,
    InvalidIdentifier,
    InvalidCellType,
    InvalidFileMetadata,
    InvalidRecord,
    StandardParserHold,
}

impl LegacyHoldReason {
    pub const fn category(self) -> LegacyHoldCategory {
        match self {
            Self::MissingSchema | Self::MissingFieldMapping | Self::MissingColumn => {
                LegacyHoldCategory::MappingUnconfirmed
            }
            _ => LegacyHoldCategory::InvalidData,
        }
    }

    fn standard_reason(self) -> HoldReason {
        match self {
            Self::MissingSchema | Self::MissingFieldMapping | Self::MissingColumn => {
                HoldReason::UnsupportedShape
            }
            Self::MissingTimestamp | Self::MissingIdentifier | Self::InvalidIdentifier => {
                HoldReason::MissingIdentifier
            }
            Self::NumericTimestamp | Self::InvalidTimestamp => HoldReason::InvalidTimestamp,
            Self::InvalidFileMetadata => HoldReason::InvalidFileMetadata,
            _ => HoldReason::InvalidRecord,
        }
    }
}

/// Fixed codes/indices only. Never contains cell values, headers, URLs or paths.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct LegacyHeldRow {
    pub record_index: usize,
    pub row_ordinal: u64,
    /// Stable candidate ID; a held row does not emit an event with this ID.
    pub event_id: String,
    pub reason: LegacyHoldReason,
    pub standard_reason: HoldReason,
    pub field: Option<LegacyField>,
    pub column_index: Option<usize>,
    pub attachment_index: Option<usize>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct LegacyRowLineage {
    pub record_index: usize,
    pub row_ordinal: u64,
    pub event_id: String,
    /// Hash of a formed normalized record, not an original-row/file hash.
    /// Absent when conversion could only form a content-free hold placeholder.
    pub normalized_record_sha256: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct LegacyConversionReport {
    pub original_source: LegacyOriginalSource,
    pub converter_revision: String,
    pub standard_parser_revision: String,
    pub column_map_sha256: Option<String>,
    /// Exact parser-input array hash, including metadata-only hold placeholders.
    /// This is intentionally distinct from `original_source.original_sha256`.
    pub normalized_bytes_sha256: String,
    pub rows: Vec<LegacyRowLineage>,
    pub held: Vec<LegacyHeldRow>,
    pub held_by_reason: BTreeMap<LegacyHoldReason, u64>,
    /// Complete means row conversion only, not archive/history completeness.
    pub coverage: ImportCoverage,
}

#[derive(Clone, Eq, PartialEq)]
pub struct LegacyConversionBatch {
    /// Normal standard-parser batch. Its source hash identifies normalized
    /// bytes, not the original Excel/container file. Held indices are local.
    pub batch: ImportBatch,
    /// Retain this alongside the batch; standard metadata alone loses lineage.
    pub report: LegacyConversionReport,
}

impl fmt::Debug for LegacyConversionBatch {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("LegacyConversionBatch")
            .field("report", &self.report)
            .finish_non_exhaustive()
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LegacyConversionError {
    InvalidOriginalSource,
    InvalidTargetMapping,
    InvalidColumnMap,
    RowLimitExceeded,
    ColumnLimitExceeded,
    DecodedByteLimitExceeded,
    InvalidRowOrdinals,
    NormalizationFailed,
    StandardParserRejected,
    ParserInvariant,
}

impl LegacyConversionError {
    pub const fn code(self) -> &'static str {
        match self {
            Self::InvalidOriginalSource => "invalid_legacy_original_source",
            Self::InvalidTargetMapping => "invalid_legacy_target_mapping",
            Self::InvalidColumnMap => "invalid_legacy_column_map",
            Self::RowLimitExceeded => "legacy_row_limit_exceeded",
            Self::ColumnLimitExceeded => "legacy_column_limit_exceeded",
            Self::DecodedByteLimitExceeded => "legacy_decoded_byte_limit_exceeded",
            Self::InvalidRowOrdinals => "invalid_legacy_row_ordinals",
            Self::NormalizationFailed => "legacy_normalization_failed",
            Self::StandardParserRejected => "legacy_standard_parser_rejected",
            Self::ParserInvariant => "legacy_parser_invariant",
        }
    }
}

impl fmt::Display for LegacyConversionError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.code())
    }
}

impl std::error::Error for LegacyConversionError {}

/// Convert one bounded decoded snapshot batch using explicit target/column maps.
/// No I/O, formula evaluation, name resolution, format detection or URL fetching.
/// A missing schema holds every observed row; an invalid target fails closed.
pub fn convert_legacy_rows(
    rows: &[LegacyDecodedRow],
    columns: Option<&LegacyColumnMap>,
    target: &ImportMapping,
    original_source: LegacyOriginalSource,
) -> Result<LegacyConversionBatch, LegacyConversionError> {
    validate_source(&original_source)?;
    validate_target(target)?;
    validate_rows(rows)?;
    if let Some(columns) = columns {
        validate_columns(columns)?;
    }

    let parser = ImportParser::default();
    let column_map_sha256 = columns.map(hash_json).transpose()?;
    // Hash identity material, not observation time, normalized content or source
    // aliases. This also prevents corrected mappings/revisions from reusing IDs.
    let identity_hash = hash_json(&(
        LEGACY_CONVERTER_REVISION,
        parser.parser_revision(),
        &original_source.original_sha256,
        &column_map_sha256,
        target.workspace_id,
        target.channel_id,
        &target.team_id,
        &target.slack_channel_id,
    ))?;
    let mut normalized = Vec::with_capacity(rows.len());
    let mut lineage = Vec::with_capacity(rows.len());
    let mut conversion_holds = Vec::with_capacity(rows.len());
    for (record_index, row) in rows.iter().enumerate() {
        let event_id = format!("legacy:{identity_hash}:{:020}", row.row_ordinal);
        let result = columns
            .ok_or_else(|| HoldDetail::new(LegacyHoldReason::MissingSchema, None, None))
            .and_then(|columns| normalize_row(row, columns, &event_id));
        let (record, normalized_record_sha256, held) = match result {
            Ok(record) => {
                let digest = hash_json(&record)?;
                (record, Some(digest), None)
            }
            Err(held) => {
                let mut placeholder = Map::new();
                placeholder.insert("event_id".to_owned(), Value::String(event_id.clone()));
                placeholder.insert(
                    "type".to_owned(),
                    Value::String("legacy_conversion_hold".to_owned()),
                );
                (Value::Object(placeholder), None, Some(held))
            }
        };
        normalized.push(record);
        conversion_holds.push(held);
        lineage.push(LegacyRowLineage {
            record_index,
            row_ordinal: row.row_ordinal,
            event_id,
            normalized_record_sha256,
        });
    }

    let input =
        serde_json::to_vec(&normalized).map_err(|_| LegacyConversionError::NormalizationFailed)?;
    let provenance = ImportProvenance {
        source_name: format!("legacy-source:{}", original_source.source_id),
        observed_at: original_source.observed_at.as_str().to_owned(),
        source_kind: SourceKind::Import,
    };
    let mut batch = parser
        .parse_daily_messages(&input, target, SourceKind::Import, provenance)
        .map_err(|_| LegacyConversionError::StandardParserRejected)?;

    let mut held = Vec::with_capacity(batch.held.len());
    let mut held_by_reason = BTreeMap::new();
    batch.report.held_by_reason.clear();
    for parser_hold in &mut batch.held {
        let row = lineage
            .get(parser_hold.record_index)
            .ok_or(LegacyConversionError::ParserInvariant)?;
        let detail = conversion_holds[parser_hold.record_index]
            .clone()
            .unwrap_or_else(|| HoldDetail::new(LegacyHoldReason::StandardParserHold, None, None));
        if detail.reason != LegacyHoldReason::StandardParserHold {
            parser_hold.reason = detail.reason.standard_reason();
        }
        parser_hold.event_id = Some(row.event_id.clone());
        *batch
            .report
            .held_by_reason
            .entry(parser_hold.reason)
            .or_default() += 1;
        *held_by_reason.entry(detail.reason).or_default() += 1;
        held.push(LegacyHeldRow {
            record_index: row.record_index,
            row_ordinal: row.row_ordinal,
            event_id: row.event_id.clone(),
            reason: detail.reason,
            standard_reason: parser_hold.reason,
            field: detail.field,
            column_index: detail.column_index,
            attachment_index: detail.attachment_index,
        });
    }

    let held_indices: BTreeSet<_> = held.iter().map(|row| row.record_index).collect();
    let mut emitted = batch.events.iter_mut();
    for row in &lineage {
        if !held_indices.contains(&row.record_index) {
            let event = emitted
                .next()
                .ok_or(LegacyConversionError::ParserInvariant)?;
            event.event_id = row.event_id.clone();
            event
                .validate()
                .map_err(|_| LegacyConversionError::ParserInvariant)?;
        } else if conversion_holds[row.record_index].is_some()
            && normalized[row.record_index]
                .get("type")
                .and_then(Value::as_str)
                != Some("legacy_conversion_hold")
        {
            return Err(LegacyConversionError::ParserInvariant);
        }
    }
    if emitted.next().is_some()
        || conversion_holds
            .iter()
            .enumerate()
            .any(|(index, detail)| detail.is_some() && !held_indices.contains(&index))
    {
        return Err(LegacyConversionError::ParserInvariant);
    }
    batch.report.event_ids = batch
        .events
        .iter()
        .map(|event| event.event_id.clone())
        .collect();

    // Coverage includes explicitly mapped valid string ts on held rows too.
    // Missing/numeric timestamps do not contribute guessed dates.
    let timestamps = rows.iter().filter_map(|row| {
        let column = columns?.message_ts?;
        match row.cells.get(column)? {
            LegacyCell::String(value) => SlackTs::parse(value).ok(),
            _ => None,
        }
    });
    let mut first = None::<SlackTs>;
    let mut last = None::<SlackTs>;
    for ts in timestamps {
        if first.as_ref().is_none_or(|current| &ts < current) {
            first = Some(ts.clone());
        }
        if last.as_ref().is_none_or(|current| &ts > current) {
            last = Some(ts);
        }
    }
    batch.report.coverage.first_source_ts = first;
    batch.report.coverage.last_source_ts = last;
    batch
        .metadata(target)
        .map_err(|_| LegacyConversionError::ParserInvariant)?;

    let report = LegacyConversionReport {
        original_source,
        converter_revision: LEGACY_CONVERTER_REVISION.to_owned(),
        standard_parser_revision: parser.parser_revision().to_owned(),
        column_map_sha256,
        normalized_bytes_sha256: batch.report.source_file_sha256.clone(),
        rows: lineage,
        held,
        held_by_reason,
        coverage: batch.report.coverage.clone(),
    };
    Ok(LegacyConversionBatch { batch, report })
}

fn validate_source(source: &LegacyOriginalSource) -> Result<(), LegacyConversionError> {
    if source.source_id.is_nil()
        || source.original_sha256.len() != 64
        || !source
            .original_sha256
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    {
        return Err(LegacyConversionError::InvalidOriginalSource);
    }
    Ok(())
}

fn validate_target(target: &ImportMapping) -> Result<(), LegacyConversionError> {
    if target.validate().is_err()
        || !is_slack_id(&target.team_id, b"T")
        || !is_slack_id(&target.slack_channel_id, b"CGD")
        || target
            .allowed_channel_ids
            .iter()
            .any(|id| !is_slack_id(id, b"CGD"))
    {
        return Err(LegacyConversionError::InvalidTargetMapping);
    }
    Ok(())
}

// Deliberately conservative subset: a known prefix, uppercase ASCII/digits,
// at least one digit, no padding/alias normalization. This is not proof that
// the ID exists in Slack; caller-confirmed identity mapping remains necessary.
fn is_slack_id(value: &str, prefixes: &[u8]) -> bool {
    let bytes = value.as_bytes();
    bytes.len() > 1
        && bytes.len() <= MAX_IDENTIFIER_CHARS
        && prefixes.contains(&bytes[0])
        && bytes[1..]
            .iter()
            .all(|byte| byte.is_ascii_uppercase() || byte.is_ascii_digit())
        && bytes[1..].iter().any(u8::is_ascii_digit)
}

fn validate_rows(rows: &[LegacyDecodedRow]) -> Result<(), LegacyConversionError> {
    if rows.len() > MAX_LEGACY_ROWS {
        return Err(LegacyConversionError::RowLimitExceeded);
    }
    if rows
        .windows(2)
        .any(|pair| pair[0].row_ordinal >= pair[1].row_ordinal)
    {
        return Err(LegacyConversionError::InvalidRowOrdinals);
    }
    let mut decoded_bytes = 0_usize;
    for row in rows {
        if row.cells.len() > MAX_LEGACY_COLUMNS {
            return Err(LegacyConversionError::ColumnLimitExceeded);
        }
        for cell in &row.cells {
            let bytes = match cell {
                LegacyCell::String(value) => value.len(),
                LegacyCell::Number(_) => 32,
                LegacyCell::Null => 1,
                LegacyCell::Unusable { .. } => 1,
            };
            decoded_bytes = decoded_bytes
                .checked_add(bytes)
                .filter(|total| *total <= MAX_LEGACY_DECODED_BYTES)
                .ok_or(LegacyConversionError::DecodedByteLimitExceeded)?;
        }
    }
    Ok(())
}

fn validate_columns(columns: &LegacyColumnMap) -> Result<(), LegacyConversionError> {
    if columns.column_count == 0 || columns.column_count > MAX_LEGACY_COLUMNS {
        return Err(LegacyConversionError::InvalidColumnMap);
    }
    let mut assigned = BTreeSet::new();
    let mut add = |column: Option<usize>| -> Result<(), LegacyConversionError> {
        if let Some(column) = column
            && (column >= columns.column_count || !assigned.insert(column))
        {
            return Err(LegacyConversionError::InvalidColumnMap);
        }
        Ok(())
    };
    add(columns.message_ts)?;
    add(columns.author.as_ref().map(|author| author.column))?;
    add(columns.text)?;
    add(columns.thread_ts)?;
    add(columns.edited_ts)?;
    if let LegacyAttachmentMapping::Columns(files)
    | LegacyAttachmentMapping::ReferenceColumns(files) = &columns.attachments
    {
        if files.is_empty() || files.len() > MAX_FILE_COLUMNS {
            return Err(LegacyConversionError::InvalidColumnMap);
        }
        for file in files {
            add(file.id)?;
            add(file.name)?;
            add(file.mime_type)?;
            add(file.size)?;
        }
    }
    Ok(())
}

#[derive(Clone)]
struct HoldDetail {
    reason: LegacyHoldReason,
    field: Option<LegacyField>,
    column_index: Option<usize>,
    attachment_index: Option<usize>,
}

impl HoldDetail {
    fn new(
        reason: LegacyHoldReason,
        field: Option<LegacyField>,
        column_index: Option<usize>,
    ) -> Self {
        Self {
            reason,
            field,
            column_index,
            attachment_index: None,
        }
    }
}

fn required_column(column: Option<usize>, field: LegacyField) -> Result<usize, HoldDetail> {
    column.ok_or_else(|| HoldDetail::new(LegacyHoldReason::MissingFieldMapping, Some(field), None))
}

fn timestamp_cell(
    cell: &LegacyCell,
    field: LegacyField,
    column: usize,
) -> Result<SlackTs, HoldDetail> {
    let reason = match cell {
        LegacyCell::Null => LegacyHoldReason::MissingTimestamp,
        LegacyCell::Number(_) => LegacyHoldReason::NumericTimestamp,
        LegacyCell::Unusable { .. } => LegacyHoldReason::InvalidCellType,
        LegacyCell::String(value) => {
            return SlackTs::parse(value).map_err(|_| {
                HoldDetail::new(
                    LegacyHoldReason::InvalidTimestamp,
                    Some(field),
                    Some(column),
                )
            });
        }
    };
    Err(HoldDetail::new(reason, Some(field), Some(column)))
}

fn normalize_row(
    row: &LegacyDecodedRow,
    columns: &LegacyColumnMap,
    event_id: &str,
) -> Result<Value, HoldDetail> {
    let ts_column = required_column(columns.message_ts, LegacyField::MessageTs)?;
    let author = columns.author.as_ref().ok_or_else(|| {
        HoldDetail::new(
            LegacyHoldReason::MissingFieldMapping,
            Some(LegacyField::AuthorId),
            None,
        )
    })?;
    let text_column = required_column(columns.text, LegacyField::Text)?;
    match &columns.attachments {
        LegacyAttachmentMapping::Unconfirmed => {
            return Err(HoldDetail::new(
                LegacyHoldReason::MissingFieldMapping,
                Some(LegacyField::Attachments),
                None,
            ));
        }
        LegacyAttachmentMapping::Columns(files) => {
            for (index, file) in files.iter().enumerate() {
                for (column, field) in [
                    (file.id, LegacyField::FileId),
                    (file.name, LegacyField::FileName),
                ] {
                    required_column(column, field).map_err(|mut held| {
                        held.attachment_index = Some(index);
                        held
                    })?;
                }
            }
        }
        LegacyAttachmentMapping::ReferenceColumns(files) => {
            for (index, file) in files.iter().enumerate() {
                required_column(file.id, LegacyField::FileId).map_err(|mut held| {
                    held.attachment_index = Some(index);
                    held
                })?;
            }
        }
        LegacyAttachmentMapping::ConfirmedAbsent => {}
    }
    if row.cells.len() < columns.column_count {
        return Err(HoldDetail::new(
            LegacyHoldReason::MissingColumn,
            None,
            Some(row.cells.len()),
        ));
    }
    if row.cells.len() > columns.column_count {
        return Err(HoldDetail::new(
            LegacyHoldReason::InvalidRowShape,
            None,
            None,
        ));
    }
    let ts = timestamp_cell(&row.cells[ts_column], LegacyField::MessageTs, ts_column)?;
    let prefixes: &[u8] = match author.kind {
        LegacyAuthorKind::User => b"UW",
        LegacyAuthorKind::Bot => b"B",
        LegacyAuthorKind::App => b"A",
    };
    let author_id = match &row.cells[author.column] {
        LegacyCell::String(value) if is_slack_id(value, prefixes) => value.clone(),
        LegacyCell::Null => {
            return Err(HoldDetail::new(
                LegacyHoldReason::MissingIdentifier,
                Some(LegacyField::AuthorId),
                Some(author.column),
            ));
        }
        LegacyCell::String(value) if value.is_empty() => {
            return Err(HoldDetail::new(
                LegacyHoldReason::MissingIdentifier,
                Some(LegacyField::AuthorId),
                Some(author.column),
            ));
        }
        _ => {
            return Err(HoldDetail::new(
                LegacyHoldReason::InvalidIdentifier,
                Some(LegacyField::AuthorId),
                Some(author.column),
            ));
        }
    };
    let text = match &row.cells[text_column] {
        LegacyCell::String(value) => normalize_message_text(value).map_err(|_| {
            HoldDetail::new(
                LegacyHoldReason::InvalidRecord,
                Some(LegacyField::Text),
                Some(text_column),
            )
        })?,
        _ => {
            return Err(HoldDetail::new(
                LegacyHoldReason::InvalidCellType,
                Some(LegacyField::Text),
                Some(text_column),
            ));
        }
    };
    let mut record = Map::new();
    record.insert("type".to_owned(), Value::String("message".to_owned()));
    record.insert("event_id".to_owned(), Value::String(event_id.to_owned()));
    record.insert("ts".to_owned(), Value::String(ts.as_str().to_owned()));
    record.insert("text".to_owned(), Value::String(text));
    let author_key = match author.kind {
        LegacyAuthorKind::User => "user",
        LegacyAuthorKind::Bot => "bot_id",
        LegacyAuthorKind::App => "app_id",
    };
    record.insert(author_key.to_owned(), Value::String(author_id));
    if author.kind != LegacyAuthorKind::User {
        record.insert(
            "subtype".to_owned(),
            Value::String("bot_message".to_owned()),
        );
    }
    for (column, field, key) in [
        (columns.thread_ts, LegacyField::ThreadTs, "thread_ts"),
        (columns.edited_ts, LegacyField::EditedTs, "edited"),
    ] {
        if let Some(column) = column {
            if matches!(row.cells[column], LegacyCell::Null) {
                continue;
            }
            let optional_ts = timestamp_cell(&row.cells[column], field, column)?;
            if field == LegacyField::EditedTs && optional_ts < ts {
                return Err(HoldDetail::new(
                    LegacyHoldReason::InvalidTimestamp,
                    Some(field),
                    Some(column),
                ));
            }
            let value = if field == LegacyField::EditedTs {
                let mut edited = Map::new();
                edited.insert(
                    "ts".to_owned(),
                    Value::String(optional_ts.as_str().to_owned()),
                );
                Value::Object(edited)
            } else {
                Value::String(optional_ts.as_str().to_owned())
            };
            record.insert(key.to_owned(), value);
        }
    }
    let mut files = Vec::new();
    let mut file_ids = BTreeSet::new();
    if let LegacyAttachmentMapping::Columns(file_columns) = &columns.attachments {
        for (index, file) in file_columns.iter().enumerate() {
            if let Some(normalized) = normalize_file(row, file).map_err(|mut held| {
                held.attachment_index = Some(index);
                held
            })? {
                if !file_ids.insert(normalized.slack_file_id.clone()) {
                    let mut held = HoldDetail::new(
                        LegacyHoldReason::InvalidFileMetadata,
                        Some(LegacyField::FileId),
                        file.id,
                    );
                    held.attachment_index = Some(index);
                    return Err(held);
                }
                let mut value = Map::new();
                value.insert("id".to_owned(), Value::String(normalized.slack_file_id));
                value.insert("name".to_owned(), Value::String(normalized.name));
                if let Some(mime_type) = normalized.mime_type {
                    value.insert("mimetype".to_owned(), Value::String(mime_type));
                }
                if let Some(size) = normalized.size {
                    value.insert("size".to_owned(), Value::Number(size.into()));
                }
                files.push(Value::Object(value));
            }
        }
    }
    if let LegacyAttachmentMapping::ReferenceColumns(file_columns) = &columns.attachments {
        for (index, file) in file_columns.iter().enumerate() {
            if let Some(value) = normalize_reference(row, file).map_err(|mut held| {
                held.attachment_index = Some(index);
                held
            })? {
                let id = value.get("id").and_then(Value::as_str).ok_or_else(|| {
                    HoldDetail::new(
                        LegacyHoldReason::InvalidFileMetadata,
                        Some(LegacyField::FileId),
                        file.id,
                    )
                })?;
                if !file_ids.insert(id.to_owned()) {
                    let mut held = HoldDetail::new(
                        LegacyHoldReason::InvalidFileMetadata,
                        Some(LegacyField::FileId),
                        file.id,
                    );
                    held.attachment_index = Some(index);
                    return Err(held);
                }
                files.push(Value::Object(value));
            }
        }
    }
    record.insert("files".to_owned(), Value::Array(files));
    Ok(Value::Object(record))
}

fn normalize_file(
    row: &LegacyDecodedRow,
    columns: &LegacyFileColumns,
) -> Result<Option<archive_core::FileInput>, HoldDetail> {
    let populated = [columns.id, columns.name, columns.mime_type, columns.size]
        .into_iter()
        .flatten()
        .any(|column| !matches!(row.cells[column], LegacyCell::Null));
    if !populated {
        return Ok(None);
    }
    let invalid =
        |field, column| HoldDetail::new(LegacyHoldReason::InvalidFileMetadata, Some(field), column);
    let id_column = required_column(columns.id, LegacyField::FileId)?;
    let name_column = required_column(columns.name, LegacyField::FileName)?;
    let id = match &row.cells[id_column] {
        LegacyCell::String(value) if is_slack_id(value, b"F") => value.clone(),
        _ => return Err(invalid(LegacyField::FileId, columns.id)),
    };
    let name = match &row.cells[name_column] {
        LegacyCell::String(value)
            if archive_core::normalize_file_name(value)
                .as_ref()
                .is_ok_and(|normalized| normalized == value) =>
        {
            value.clone()
        }
        _ => return Err(invalid(LegacyField::FileName, columns.name)),
    };
    let mime_type = match columns.mime_type.map(|column| &row.cells[column]) {
        None | Some(LegacyCell::Null) => None,
        Some(LegacyCell::String(value)) if valid_mime_type(value) => Some(value.clone()),
        _ => return Err(invalid(LegacyField::FileMimeType, columns.mime_type)),
    };
    let size = match columns.size.map(|column| &row.cells[column]) {
        None | Some(LegacyCell::Null) => None,
        Some(LegacyCell::Number(value)) => Some(
            value
                .as_i64()
                .filter(|size| *size >= 0)
                .ok_or_else(|| invalid(LegacyField::FileSize, columns.size))?,
        ),
        Some(LegacyCell::String(value))
            if !value.is_empty() && value.bytes().all(|byte| byte.is_ascii_digit()) =>
        {
            Some(
                value
                    .parse::<i64>()
                    .map_err(|_| invalid(LegacyField::FileSize, columns.size))?,
            )
        }
        _ => return Err(invalid(LegacyField::FileSize, columns.size)),
    };
    let file = archive_core::FileInput {
        slack_file_id: id,
        name,
        mime_type,
        size,
    };
    file.validate()
        .map_err(|_| invalid(LegacyField::Attachments, None))?;
    Ok(Some(file))
}

fn normalize_reference(
    row: &LegacyDecodedRow,
    columns: &LegacyFileColumns,
) -> Result<Option<Map<String, Value>>, HoldDetail> {
    if ![columns.id, columns.name, columns.mime_type, columns.size]
        .into_iter()
        .flatten()
        .any(|c| !matches!(row.cells[c], LegacyCell::Null))
    {
        return Ok(None);
    }
    let invalid =
        |field, column| HoldDetail::new(LegacyHoldReason::InvalidFileMetadata, Some(field), column);
    let id_column = required_column(columns.id, LegacyField::FileId)?;
    let id = match &row.cells[id_column] {
        LegacyCell::String(v) if is_slack_id(v, b"F") => v.clone(),
        _ => return Err(invalid(LegacyField::FileId, columns.id)),
    };
    let mut value = Map::new();
    value.insert("id".to_owned(), Value::String(id));
    match columns.name.map(|c| &row.cells[c]) {
        None | Some(LegacyCell::Null) => (),
        Some(LegacyCell::String(v))
            if archive_core::normalize_file_name(v)
                .as_ref()
                .is_ok_and(|n| n == v) =>
        {
            value.insert("name".to_owned(), Value::String(v.clone()));
        }
        _ => return Err(invalid(LegacyField::FileName, columns.name)),
    }
    match columns.mime_type.map(|c| &row.cells[c]) {
        None | Some(LegacyCell::Null) => (),
        Some(LegacyCell::String(v)) if valid_mime_type(v) => {
            value.insert("mimetype".to_owned(), Value::String(v.clone()));
        }
        _ => return Err(invalid(LegacyField::FileMimeType, columns.mime_type)),
    }
    let size = match columns.size.map(|c| &row.cells[c]) {
        None | Some(LegacyCell::Null) => None,
        Some(LegacyCell::Number(v)) => Some(
            v.as_i64()
                .filter(|n| *n >= 0)
                .ok_or_else(|| invalid(LegacyField::FileSize, columns.size))?,
        ),
        Some(LegacyCell::String(v)) if !v.is_empty() && v.bytes().all(|b| b.is_ascii_digit()) => {
            Some(
                v.parse::<i64>()
                    .map_err(|_| invalid(LegacyField::FileSize, columns.size))?,
            )
        }
        _ => return Err(invalid(LegacyField::FileSize, columns.size)),
    };
    if let Some(size) = size {
        value.insert("size".to_owned(), Value::Number(size.into()));
    }
    Ok(Some(value))
}

fn valid_mime_type(value: &str) -> bool {
    let Some((kind, subtype)) = value.split_once('/') else {
        return false;
    };
    let token = |value: &str| {
        !value.is_empty()
            && value
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"!#$&^_.+-".contains(&byte))
    };
    value.len() <= MAX_IDENTIFIER_CHARS && token(kind) && token(subtype)
}

fn hash_json(value: &impl Serialize) -> Result<String, LegacyConversionError> {
    let bytes =
        serde_json::to_vec(value).map_err(|_| LegacyConversionError::NormalizationFailed)?;
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let digest = Sha256::digest(bytes);
    let mut result = String::with_capacity(64);
    for byte in digest {
        result.push(HEX[(byte >> 4) as usize] as char);
        result.push(HEX[(byte & 0x0f) as usize] as char);
    }
    Ok(result)
}
