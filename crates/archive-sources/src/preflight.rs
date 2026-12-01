//! Metadata-only dry run. No file I/O, store access or production authorization.

use std::collections::BTreeMap;

use serde::Serialize;

use crate::{
    HoldReason, ImportMapping, ImportParser, ImportProvenance, ImportRunError,
    OfflineImportIdentity, OfflineImportOptions, offline::prepare_offline_import,
};

/// Describes the supplied bytes only. Format completeness is not database
/// acceptance, unique-post coverage, attachment download or production safety.
/// Labels, bodies, user/channel/file IDs, URLs and held event hints are absent.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct OfflineImportPreflightReport {
    pub identity: OfflineImportIdentity,
    pub input_bytes: u64,
    pub records_seen: u64,
    pub events_emitted: u64,
    pub records_held: u64,
    pub records_with_unresolved_attachments: u64,
    pub attachments_unresolved: u64,
    pub held_by_reason: BTreeMap<HoldReason, u64>,
    pub format_complete: bool,
    pub format_partial: bool,
    /// Always false: no live database target or current membership was checked.
    pub database_target_verified: bool,
    pub authorization_verified: bool,
    /// Always false. This is not a token capable of admitting production data.
    pub production_approved: bool,
    pub database_writes: u64,
}

/// Apply the actual offline runner's bounds, provenance, explicit mapping,
/// record scope/field validation and page/audit association, without accepting
/// a store or making its transaction call. Revalidate at actual execution;
/// neither this result nor its checkpoint identity grants permissions.
/// Converted Excel/table input requires the separate sidecar-aware API.
pub fn preflight_offline_import(
    original_bytes: &[u8],
    parser: &ImportParser,
    mapping: &ImportMapping,
    provenance: ImportProvenance,
    options: OfflineImportOptions,
) -> Result<OfflineImportPreflightReport, ImportRunError> {
    let prepared = prepare_offline_import(original_bytes, parser, mapping, provenance, options)?;
    let coverage = prepared.coverage;
    Ok(OfflineImportPreflightReport {
        identity: prepared.identity,
        input_bytes: prepared.input_bytes,
        records_seen: coverage.records_seen,
        events_emitted: coverage.events_emitted,
        records_held: coverage.records_held,
        records_with_unresolved_attachments: coverage.records_with_unresolved_attachments,
        attachments_unresolved: coverage.attachments_unresolved,
        held_by_reason: prepared.held_by_reason,
        format_complete: coverage.complete,
        format_partial: !coverage.complete,
        database_target_verified: false,
        authorization_verified: false,
        production_approved: false,
        database_writes: 0,
    })
}
