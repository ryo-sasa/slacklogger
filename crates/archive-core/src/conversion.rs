//! Content-free, bounded legacy conversion lineage.
use crate::{ArchiveError, ImportPageMetadata, ImportScope, IngestPage, SlackTs, SourceKind};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use uuid::Uuid;

#[derive(Clone, Deserialize, Eq, PartialEq, Serialize)]
pub struct ImportConversionRow {
    pub record_index: u64,
    pub row_ordinal: u64,
    pub event_id: String,
    pub normalized_record_sha256: Option<String>,
}
#[derive(Clone, Deserialize, Eq, PartialEq, Serialize)]
pub struct ImportConversionHold {
    pub record_index: u64,
    pub reason: String,
    pub field: Option<String>,
    pub column_index: Option<u64>,
    pub attachment_index: Option<u64>,
}
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ImportConversionOrigin {
    pub record_index: u64,
    pub sheet_index: u64,
    pub original_row: u64,
}
#[derive(Clone, Deserialize, Eq, PartialEq, Serialize)]
pub struct ImportConversionMetadata {
    pub source_id: Uuid,
    pub original_source_sha256: String,
    pub converter_revision: String,
    pub standard_parser_revision: String,
    pub column_map_sha256: Option<String>,
    pub normalized_source_sha256: String,
    pub rows: Vec<ImportConversionRow>,
    pub held: Vec<ImportConversionHold>,
    pub xlsx_origins: Vec<ImportConversionOrigin>,
}
impl std::fmt::Debug for ImportConversionRow {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ImportConversionRow")
            .field("record_index", &self.record_index)
            .field("row_ordinal", &self.row_ordinal)
            .finish_non_exhaustive()
    }
}
impl std::fmt::Debug for ImportConversionHold {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ImportConversionHold")
            .field("record_index", &self.record_index)
            .field("column_index", &self.column_index)
            .field("attachment_index", &self.attachment_index)
            .finish_non_exhaustive()
    }
}
impl std::fmt::Debug for ImportConversionMetadata {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ImportConversionMetadata")
            .field("rows", &self.rows.len())
            .field("held", &self.held.len())
            .field("xlsx_origins", &self.xlsx_origins.len())
            .finish_non_exhaustive()
    }
}
fn invalid() -> ArchiveError {
    ArchiveError::InvalidInput("invalid_conversion_lineage")
}
fn hash(v: &impl Serialize) -> Result<String, ArchiveError> {
    Ok(hex::encode(Sha256::digest(
        serde_json::to_vec(v).map_err(|_| invalid())?,
    )))
}
fn sha(v: &str) -> bool {
    v.len() == 64
        && v.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}
fn slack_id(v: &str, prefixes: &[u8]) -> bool {
    let b = v.as_bytes();
    b.len() > 1
        && b.len() <= crate::MAX_IDENTIFIER_CHARS
        && prefixes.contains(&b[0])
        && b[1..]
            .iter()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
        && b[1..].iter().any(u8::is_ascii_digit)
}
impl ImportConversionMetadata {
    fn structure(&self) -> Result<(), ArchiveError> {
        if self.column_map_sha256.is_none() && self.held.len() != self.rows.len() {
            return Err(invalid());
        }
        if self.source_id.is_nil()
            || !sha(&self.original_source_sha256)
            || !sha(&self.normalized_source_sha256)
            || self.column_map_sha256.as_ref().is_some_and(|s| !sha(s))
            || self.converter_revision != "legacy-decoded-table-v2"
            || self.standard_parser_revision.is_empty()
            || self.standard_parser_revision.len() > 128
            || !self
                .standard_parser_revision
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
            || self.rows.len() > 1000
            || self.held.len() > self.rows.len()
        {
            return Err(invalid());
        }
        for (i, r) in self.rows.iter().enumerate() {
            if r.record_index != i as u64
                || r.row_ordinal > i64::MAX as u64
                || (i > 0 && self.rows[i - 1].row_ordinal >= r.row_ordinal)
                || r.event_id.len() > 256
                || r.normalized_record_sha256.as_ref().is_some_and(|s| !sha(s))
            {
                return Err(invalid());
            }
        }
        for (i, h) in self.held.iter().enumerate() {
            if h.record_index >= self.rows.len() as u64
                || (i > 0 && self.held[i - 1].record_index >= h.record_index)
                || h.column_index.is_some_and(|v| v >= 1024)
                || h.attachment_index.is_some_and(|v| v >= 256)
            {
                return Err(invalid());
            }
            validate_hold(h)?;
            if (h.reason == "missing_schema") != self.column_map_sha256.is_none() {
                return Err(invalid());
            }
            if self.rows[h.record_index as usize]
                .normalized_record_sha256
                .is_some()
                != (h.reason == "standard_parser_hold")
            {
                return Err(invalid());
            }
        }
        if !self.xlsx_origins.is_empty() {
            if self.xlsx_origins.len() != self.rows.len() {
                return Err(invalid());
            }
            for (i, o) in self.xlsx_origins.iter().enumerate() {
                if o.record_index != i as u64
                    || o.sheet_index >= 64
                    || !(1..=1_048_576).contains(&o.original_row)
                    || o.sheet_index * 1_048_576 + o.original_row - 1 != self.rows[i].row_ordinal
                {
                    return Err(invalid());
                }
            }
        }
        Ok(())
    }
    /// Includes all immutable lineage and origin availability, not observation UUID/time.
    pub fn immutable_sha256(&self) -> Result<String, ArchiveError> {
        self.structure()?;
        hash(&(
            &self.original_source_sha256,
            &self.converter_revision,
            &self.standard_parser_revision,
            &self.column_map_sha256,
            &self.normalized_source_sha256,
            &self.rows,
            &self.held,
            &self.xlsx_origins,
        ))
    }
    /// Stable selected-chunk source + rows + target identity, not workbook completeness.
    pub fn checkpoint_key(
        &self,
        workspace: Uuid,
        channel: Uuid,
        team: &str,
        slack_channel: &str,
    ) -> Result<String, ArchiveError> {
        Ok(format!(
            "legacy-file-v1-{}",
            hash(&(
                self.immutable_sha256()?,
                workspace,
                channel,
                team,
                slack_channel
            ))?
        ))
    }
    pub fn validate(
        &self,
        page: &IngestPage,
        metadata: &ImportPageMetadata,
        scope: &ImportScope,
    ) -> Result<(), ArchiveError> {
        self.structure()?;
        page.validate()?;
        metadata.validate()?;
        scope.validate()?;
        if metadata.records_seen != self.rows.len() as u64
            || metadata.records_held != self.held.len() as u64
            || metadata.source_kind != SourceKind::Import
            || metadata.source_file_sha256 != self.normalized_source_sha256
            || metadata.parser_revision != self.standard_parser_revision
            || metadata.source_name != format!("legacy-source:{}", self.source_id)
            || SlackTs::parse(&metadata.observed_at)?.as_str() != metadata.observed_at
            || page.workspace_id != metadata.workspace_id
            || page.channel_id != metadata.channel_id
            || page.next_cursor.is_some()
            || scope.request_kind != "legacy_conversion"
            || scope.oldest.is_some()
            || scope.latest.is_some()
            || scope.root_ts.is_some()
            || !slack_id(&scope.team_id, b"T")
            || !slack_id(&scope.source_channel_id, b"CGD")
            || scope.scope_key != page.checkpoint_key
            || page.checkpoint_key
                != self.checkpoint_key(
                    page.workspace_id,
                    page.channel_id,
                    &scope.team_id,
                    &scope.source_channel_id,
                )?
            || page.events.len() as u64 != metadata.events_emitted
        {
            return Err(invalid());
        }
        let prefix = hash(&(
            &self.converter_revision,
            &self.standard_parser_revision,
            &self.original_source_sha256,
            &self.column_map_sha256,
            page.workspace_id,
            page.channel_id,
            &scope.team_id,
            &scope.source_channel_id,
        ))?;
        let mut events = page.events.iter();
        for r in &self.rows {
            if r.event_id != format!("legacy:{prefix}:{:020}", r.row_ordinal) {
                return Err(invalid());
            }
            if let Some(h) = self.held.iter().find(|h| h.record_index == r.record_index) {
                let s = metadata
                    .held_records
                    .iter()
                    .find(|h| h.record_index == r.record_index)
                    .ok_or_else(invalid)?;
                if s.event_id.as_ref() != Some(&r.event_id)
                    || standard_reason(&h.reason).is_some_and(|v| s.reason != v)
                {
                    return Err(invalid());
                }
            } else {
                let e = events.next().ok_or_else(invalid)?;
                if r.normalized_record_sha256.is_none()
                    || e.event_id != r.event_id
                    || e.source_kind != SourceKind::Import
                    || e.source.team_id != scope.team_id
                    || e.source.channel_id != scope.source_channel_id
                {
                    return Err(invalid());
                }
                if !matches!(e.change, crate::Change::Upsert { .. })
                    || e.source_version < e.source.ts
                {
                    return Err(invalid());
                }
            }
        }
        if events.next().is_some()
            || metadata.event_ids
                != page
                    .events
                    .iter()
                    .map(|e| e.event_id.clone())
                    .collect::<Vec<_>>()
        {
            return Err(invalid());
        }
        for a in &metadata.unresolved_attachments {
            if self.rows[a.record_index as usize].event_id != a.event_id {
                return Err(invalid());
            }
        }
        Ok(())
    }
}
fn standard_reason(r: &str) -> Option<&'static str> {
    Some(match r {
        "missing_schema" | "missing_field_mapping" | "missing_column" => "unsupported_shape",
        "missing_timestamp" | "missing_identifier" | "invalid_identifier" => "missing_identifier",
        "numeric_timestamp" | "invalid_timestamp" => "invalid_timestamp",
        "invalid_file_metadata" => "invalid_file_metadata",
        "standard_parser_hold" => return None,
        _ => "invalid_record",
    })
}
fn validate_hold(h: &ImportConversionHold) -> Result<(), ArchiveError> {
    let f = h.field.as_deref();
    let file = matches!(
        f,
        Some("file_id" | "file_name" | "file_mime_type" | "file_size")
    );
    let ts = matches!(f, Some("message_ts" | "thread_ts" | "edited_ts"));
    let valid = match h.reason.as_str() {
        "missing_schema" | "invalid_row_shape" | "standard_parser_hold" => {
            f.is_none() && h.column_index.is_none() && h.attachment_index.is_none()
        }
        "missing_column" => f.is_none() && h.column_index.is_some() && h.attachment_index.is_none(),
        "missing_field_mapping" => {
            matches!(
                f,
                Some("message_ts" | "author_id" | "text" | "attachments" | "file_id" | "file_name")
            ) && h.column_index.is_none()
                && (file == h.attachment_index.is_some())
        }
        "missing_timestamp" | "numeric_timestamp" | "invalid_timestamp" => {
            ts && h.column_index.is_some() && h.attachment_index.is_none()
        }
        "missing_identifier" | "invalid_identifier" => {
            f == Some("author_id") && h.column_index.is_some() && h.attachment_index.is_none()
        }
        "invalid_cell_type" => {
            (ts || f == Some("text")) && h.column_index.is_some() && h.attachment_index.is_none()
        }
        "invalid_record" => {
            f == Some("text") && h.column_index.is_some() && h.attachment_index.is_none()
        }
        "invalid_file_metadata" => {
            (file && h.column_index.is_some()
                || f == Some("attachments") && h.column_index.is_none())
                && h.attachment_index.is_some()
        }
        _ => false,
    };
    if valid { Ok(()) } else { Err(invalid()) }
}
