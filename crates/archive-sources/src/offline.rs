//! One bounded original file, one atomic import transaction.
//!
//! Callers supply bytes and an explicit mapping/provenance. This module does
//! not open paths, enumerate directories, fetch URLs, or invent source IDs.
//! Coverage describes only the supplied file, not an entire Slack history.

use std::collections::{BTreeMap, BTreeSet};

use archive_core::{
    ArchiveError, ImportPageMetadata, ImportScope, ImportSourcePageState, IngestPage, IngestReport,
    MAX_INGEST_PAGE_EVENTS, SourceKind,
};
use serde::Serialize;
use sha2::{Digest, Sha256};

use crate::{
    HoldReason, ImportCoverage, ImportMapping, ImportParser, ImportProvenance, ImportRunError,
    ImportStore, SourceError,
};

pub const DEFAULT_OFFLINE_INPUT_BYTES: usize = 16 * 1024 * 1024;
pub const MAX_OFFLINE_INPUT_BYTES: usize = 256 * 1024 * 1024;

/// Limits apply to the whole original file, including records held by the
/// parser. Oversized files are rejected, never truncated or split into pages.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct OfflineImportOptions {
    pub max_input_bytes: usize,
    pub max_records: usize,
}

impl Default for OfflineImportOptions {
    fn default() -> Self {
        Self {
            max_input_bytes: DEFAULT_OFFLINE_INPUT_BYTES,
            max_records: MAX_INGEST_PAGE_EVENTS,
        }
    }
}

impl OfflineImportOptions {
    pub fn validate(&self) -> Result<(), ArchiveError> {
        if !(1..=MAX_OFFLINE_INPUT_BYTES).contains(&self.max_input_bytes) {
            return Err(ArchiveError::InvalidInput("invalid_offline_input_limit"));
        }
        if !(1..=MAX_INGEST_PAGE_EVENTS).contains(&self.max_records) {
            return Err(ArchiveError::InvalidInput("invalid_offline_record_limit"));
        }
        Ok(())
    }
}

/// Metadata-only identity suitable for loading the matching durable
/// checkpoint. Event IDs remain the parser's original-SHA/original-ordinal IDs.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct OfflineImportIdentity {
    pub source_file_sha256: String,
    pub parser_revision: String,
    pub source_kind: SourceKind,
    pub checkpoint_key: String,
}

/// Summary returned only after the store's transaction succeeds. Provenance
/// labels, paths, source bodies, held event-ID hints, and file names are not
/// included. `complete` additionally requires no uncertain store outcomes;
/// it never means that all history outside this original file was collected.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct OfflineImportReport {
    pub identity: OfflineImportIdentity,
    pub input_bytes: u64,
    pub pages_committed: u64,
    pub records_seen: u64,
    pub events_emitted: u64,
    pub records_held: u64,
    pub records_with_unresolved_attachments: u64,
    pub attachments_unresolved: u64,
    pub held_by_reason: BTreeMap<HoldReason, u64>,
    pub ingest: IngestReport,
    pub complete: bool,
    pub partial: bool,
}

/// Derive a checkpoint key from exact original bytes, parser revision, source
/// kind, internal/external target IDs, and the canonical allowlist. File names,
/// observation times, and execution limits are deliberately not identity.
///
/// Mapping, byte bounds, JSON shape, and record bounds are checked before
/// returning a key. Domain-record validation remains the parser's job in
/// [`run_offline_import`]; this helper alone does not certify import coverage.
pub fn offline_import_identity(
    original_bytes: &[u8],
    parser: &ImportParser,
    mapping: &ImportMapping,
    source_kind: SourceKind,
    options: OfflineImportOptions,
) -> Result<OfflineImportIdentity, ImportRunError> {
    options.validate().map_err(ImportRunError::Parse)?;
    mapping.validate().map_err(ImportRunError::Parse)?;
    if original_bytes.len() > options.max_input_bytes {
        return Err(ImportRunError::Source(SourceError::InputTooLarge));
    }
    let records = parser
        .record_count(original_bytes)
        .map_err(ImportRunError::Parse)?;
    if records > options.max_records {
        return Err(ImportRunError::Source(SourceError::RecordLimitExceeded));
    }

    let source_file_sha256 = lower_hex(&Sha256::digest(original_bytes));
    let mut digest = Sha256::new();
    digest.update(b"slacklogger.offline-file.scope.v1\0");
    update_len_prefixed(&mut digest, source_file_sha256.as_bytes());
    update_len_prefixed(&mut digest, parser.parser_revision().as_bytes());
    update_len_prefixed(
        &mut digest,
        match source_kind {
            SourceKind::Event => b"event",
            SourceKind::History => b"history",
            SourceKind::Import => b"import",
        },
    );
    digest.update(mapping.workspace_id.as_bytes());
    digest.update(mapping.channel_id.as_bytes());
    update_len_prefixed(&mut digest, mapping.team_id.as_bytes());
    update_len_prefixed(&mut digest, mapping.slack_channel_id.as_bytes());
    let allowlist: BTreeSet<&str> = mapping
        .allowed_channel_ids
        .iter()
        .map(String::as_str)
        .collect();
    digest.update((allowlist.len() as u64).to_be_bytes());
    for channel in allowlist {
        update_len_prefixed(&mut digest, channel.as_bytes());
    }

    Ok(OfflineImportIdentity {
        source_file_sha256,
        parser_revision: parser.parser_revision().to_owned(),
        source_kind,
        checkpoint_key: format!("offline-file-v1-{}", lower_hex(&digest.finalize())),
    })
}

/// Import one original file through the existing parser and store transaction
/// boundary. No caller-supplied cursor or checkpoint key can redirect a replay
/// to another file/target. Restart by supplying the same original bytes and
/// mapping; the store remains responsible for durable deduplication.
/// Changing a mapping segregates checkpoint/scope identity, not inbox event
/// IDs: stores with workspace-wide event-ID uniqueness may report a changed
/// payload under the same original event ID as uncertain.
///
/// All validation and bounds checks precede the only store call. Valid records
/// in a mixed file may commit, but held records keep its coverage partial.
/// Events, held ordinals, exact input SHA, and parser metadata are passed
/// unchanged. `observed_at` is audit metadata, never a source version.
///
/// One file is deliberately one page: existing import-audit uniqueness is
/// whole-file SHA/parser based and must be addressed before adding subpages.
pub async fn run_offline_import<St: ImportStore + ?Sized>(
    original_bytes: &[u8],
    store: &mut St,
    parser: &ImportParser,
    mapping: &ImportMapping,
    provenance: ImportProvenance,
    options: OfflineImportOptions,
) -> Result<OfflineImportReport, ImportRunError> {
    let prepared = prepare_offline_import(original_bytes, parser, mapping, provenance, options)?;
    let commit = store
        .commit_page(
            prepared.page,
            prepared.metadata,
            prepared.scope,
            ImportSourcePageState {
                // The supplied file ended. This is not upstream history
                // enumeration, and no Slack response cursor is resumed.
                enumeration_complete: true,
                source_limited: false,
                source_cursor: None,
                thread_parents: None,
                reactions: Vec::new(),
            },
            None,
        )
        .await
        .map_err(ImportRunError::Store)?;
    let coverage = prepared.coverage;
    let complete = coverage.complete && commit.ingest.uncertain == 0;
    Ok(OfflineImportReport {
        identity: prepared.identity,
        input_bytes: prepared.input_bytes,
        pages_committed: 1,
        records_seen: coverage.records_seen,
        events_emitted: coverage.events_emitted,
        records_held: coverage.records_held,
        records_with_unresolved_attachments: coverage.records_with_unresolved_attachments,
        attachments_unresolved: coverage.attachments_unresolved,
        held_by_reason: prepared.held_by_reason,
        ingest: commit.ingest,
        complete,
        partial: !complete,
    })
}

/// Internal preparation shared by dry-run inspection and the actual runner.
/// Contains typed bodies: deliberately not Debug/Serialize or public API.
pub(crate) struct PreparedOfflineImport {
    pub(crate) identity: OfflineImportIdentity,
    pub(crate) input_bytes: u64,
    pub(crate) page: IngestPage,
    pub(crate) metadata: ImportPageMetadata,
    pub(crate) scope: ImportScope,
    pub(crate) coverage: ImportCoverage,
    pub(crate) held_by_reason: BTreeMap<HoldReason, u64>,
}

pub(crate) fn prepare_offline_import(
    original_bytes: &[u8],
    parser: &ImportParser,
    mapping: &ImportMapping,
    provenance: ImportProvenance,
    options: OfflineImportOptions,
) -> Result<PreparedOfflineImport, ImportRunError> {
    provenance.validate().map_err(ImportRunError::Parse)?;
    let source_kind = provenance.source_kind;
    let identity = offline_import_identity(original_bytes, parser, mapping, source_kind, options)?;
    let batch = parser
        .parse(original_bytes, mapping, source_kind, provenance)
        .map_err(ImportRunError::Parse)?;
    let metadata = batch.metadata(mapping).map_err(ImportRunError::Parse)?;
    // Conversion output must use its typed sidecar-aware preparation/store
    // path. This also detects all-held conversion batches, which have no
    // emitted events from which to recognize lost provenance.
    if metadata.source_name.starts_with("legacy-source:")
        || metadata
            .event_ids
            .iter()
            .any(|id| id.starts_with("legacy:"))
        || metadata.held_records.iter().any(|row| {
            row.event_id
                .as_deref()
                .is_some_and(|id| id.starts_with("legacy:"))
        })
    {
        return Err(ImportRunError::Parse(ArchiveError::InvalidInput(
            "conversion_sidecar_required",
        )));
    }
    let scope = ImportScope::new(
        identity.checkpoint_key.clone(),
        mapping.team_id.clone(),
        mapping.slack_channel_id.clone(),
        "offline_file",
        None,
        None,
        None,
    )
    .map_err(ImportRunError::Parse)?;
    let page = IngestPage {
        workspace_id: mapping.workspace_id,
        channel_id: mapping.channel_id,
        checkpoint_key: identity.checkpoint_key.clone(),
        next_cursor: None,
        events: batch.events,
    };
    page.validate().map_err(ImportRunError::Parse)?;
    Ok(PreparedOfflineImport {
        identity,
        input_bytes: original_bytes.len() as u64,
        page,
        metadata,
        scope,
        coverage: batch.report.coverage,
        held_by_reason: batch.report.held_by_reason,
    })
}

fn update_len_prefixed(digest: &mut Sha256, value: &[u8]) {
    digest.update((value.len() as u64).to_be_bytes());
    digest.update(value);
}

fn lower_hex(digest: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut result = String::with_capacity(digest.len() * 2);
    for byte in digest {
        result.push(HEX[(byte >> 4) as usize] as char);
        result.push(HEX[(byte & 0x0f) as usize] as char);
    }
    result
}
