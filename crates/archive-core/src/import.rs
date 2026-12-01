use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::{ArchiveError, SlackTs, SourceKind, UnresolvedFileReason, normalize_identifier};

fn is_zero(value: &u64) -> bool {
    *value == 0
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ImportUnresolvedAttachment {
    pub record_index: u64,
    pub event_id: String,
    pub attachment_index: u64,
    pub reason: UnresolvedFileReason,
}

/// Transport-level facts for one successfully parsed source page.  These are
/// deliberately separate from parser coverage: a page can parse completely
/// while the upstream enumeration is explicitly limited, or can be an
/// intermediate page even when every record emitted a typed event.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct ImportSourcePageState {
    pub enumeration_complete: bool,
    pub source_limited: bool,
    /// Cursor used to request this page.  `None` denotes the first page.
    /// It is metadata-only and is used to make scope/page association
    /// idempotent without storing the source response body.
    pub source_cursor: Option<String>,
    /// For a history page fetched by the collector: the `ts` of every
    /// top-level record that Slack itself marks as having a thread
    /// (`thread_ts == ts`, a positive `reply_count`, or `latest_reply`).
    /// `None` means the caller did not look, and every top-level message is
    /// then treated as a possible thread root (the behavior before
    /// 2026-11-11).  With `Some`, only the listed messages get a replies
    /// request, so a channel of mostly unthreaded messages no longer spends
    /// one request per message to learn that it has no replies.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread_parents: Option<std::collections::BTreeSet<String>>,
    /// Reactions of the messages on a page Slack returned now. The store
    /// replaces what it holds for those messages in the page's transaction.
    /// Empty for imports.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reactions: Vec<crate::MessageReactions>,
}

/// Stable, secret-free identity for one bounded import scope.  The scope is
/// deliberately separate from content deduplication: the same source bytes
/// may be observed in more than one time window or thread run.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ImportScope {
    pub scope_key: String,
    pub team_id: String,
    pub source_channel_id: String,
    pub request_kind: String,
    pub oldest: Option<SlackTs>,
    pub latest: Option<SlackTs>,
    pub root_ts: Option<SlackTs>,
}

/// A relation between two independently identified import scopes.  Parent
/// references are deliberately not part of [`ImportScope`] identity: one
/// replies scope may be discovered from a standalone root and later linked to
/// one or more history scopes without an identity conflict.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ImportScopeLink {
    pub parent_scope_key: String,
}

impl ImportScopeLink {
    pub fn new(parent_scope_key: impl Into<String>) -> Result<Self, ArchiveError> {
        let link = Self {
            parent_scope_key: parent_scope_key.into(),
        };
        validate_scope_text(&link.parent_scope_key, 256, "invalid_import_parent_scope")?;
        Ok(link)
    }
}

impl ImportScope {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        scope_key: impl Into<String>,
        team_id: impl Into<String>,
        source_channel_id: impl Into<String>,
        request_kind: impl Into<String>,
        oldest: Option<SlackTs>,
        latest: Option<SlackTs>,
        root_ts: Option<SlackTs>,
    ) -> Result<Self, ArchiveError> {
        let scope = Self {
            scope_key: scope_key.into(),
            team_id: team_id.into(),
            source_channel_id: source_channel_id.into(),
            request_kind: request_kind.into(),
            oldest,
            latest,
            root_ts,
        };
        scope.validate()?;
        Ok(scope)
    }

    pub fn legacy(
        scope_key: impl Into<String>,
        team_id: impl Into<String>,
        source_channel_id: impl Into<String>,
    ) -> Result<Self, ArchiveError> {
        Self::new(
            scope_key,
            team_id,
            source_channel_id,
            "unspecified",
            None,
            None,
            None,
        )
    }

    pub fn validate(&self) -> Result<(), ArchiveError> {
        validate_scope_text(&self.scope_key, 256, "invalid_import_scope_key")?;
        validate_scope_text(&self.request_kind, 64, "invalid_import_scope_kind")?;
        validate_identifier(&self.team_id, "invalid_import_scope_team")?;
        validate_identifier(&self.source_channel_id, "invalid_import_scope_channel")?;
        if let (Some(oldest), Some(latest)) = (&self.oldest, &self.latest)
            && oldest > latest
        {
            return Err(ArchiveError::InvalidInput("invalid_import_scope_window"));
        }
        Ok(())
    }
}

fn validate_scope_text(
    value: &str,
    max_bytes: usize,
    error: &'static str,
) -> Result<(), ArchiveError> {
    if value.is_empty()
        || value.len() > max_bytes
        || value
            .chars()
            .any(|character| character == '\0' || character.is_control())
    {
        return Err(ArchiveError::InvalidInput(error));
    }
    Ok(())
}

/// The fixed hold-reason vocabulary shared by the offline parser and the
/// durable import audit table.  These values are metadata only; no held
/// record body or raw source payload crosses this boundary.
pub const IMPORT_HOLD_REASON_CODES: &[&str] = &[
    "unknown_subtype",
    "missing_identifier",
    "invalid_timestamp",
    "disallowed_channel",
    "invalid_file_metadata",
    "invalid_record",
    "unsupported_shape",
];

/// One held source record.  Only its source ordinal, optional stable event
/// identifier, and fixed reason are retained for review and coverage.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ImportHeldRecord {
    pub record_index: u64,
    pub event_id: Option<String>,
    pub reason: String,
}

/// Metadata committed with one offline source page.  The page's typed events
/// are ingested through the normal inbox/checkpoint transaction; this value
/// carries provenance and coverage without copying source bodies.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ImportPageMetadata {
    pub source_file_sha256: String,
    pub parser_revision: String,
    pub source_name: String,
    pub observed_at: String,
    pub workspace_id: Uuid,
    pub channel_id: Uuid,
    pub source_kind: SourceKind,
    pub first_source_ts: Option<SlackTs>,
    pub last_source_ts: Option<SlackTs>,
    pub records_seen: u64,
    pub events_emitted: u64,
    pub records_held: u64,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub records_with_unresolved_attachments: u64,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub attachments_unresolved: u64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unresolved_attachments: Vec<ImportUnresolvedAttachment>,
    pub event_ids: Vec<String>,
    pub held_by_reason: BTreeMap<String, u64>,
    pub held_records: Vec<ImportHeldRecord>,
    /// Coverage flags are mutually exclusive: `complete` means every
    /// observed source record emitted a validated event and every attachment
    /// resolved; `partial` also includes emitted bodies with unresolved refs.
    pub complete: bool,
    pub partial: bool,
}

impl ImportPageMetadata {
    pub fn validate(&self) -> Result<(), ArchiveError> {
        if self.workspace_id.is_nil() || self.channel_id.is_nil() {
            return Err(ArchiveError::InvalidInput("nil_import_scope"));
        }
        if self.source_file_sha256.len() != 64
            || !self
                .source_file_sha256
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        {
            return Err(ArchiveError::InvalidInput("invalid_import_sha256"));
        }
        validate_metadata_text(&self.parser_revision, 128, "invalid_parser_revision")?;
        validate_metadata_text(&self.source_name, 4_096, "invalid_import_provenance")?;
        validate_metadata_text(&self.observed_at, 128, "invalid_import_provenance")?;

        if self.first_source_ts.is_some() != self.last_source_ts.is_some() {
            return Err(ArchiveError::InvalidInput("invalid_import_coverage"));
        }
        if let (Some(first), Some(last)) = (&self.first_source_ts, &self.last_source_ts)
            && first > last
        {
            return Err(ArchiveError::InvalidInput("invalid_import_coverage"));
        }

        let emitted_plus_held = self
            .events_emitted
            .checked_add(self.records_held)
            .ok_or(ArchiveError::InvalidInput("invalid_import_coverage"))?;
        if emitted_plus_held != self.records_seen
            || self.event_ids.len() as u64 != self.events_emitted
            || self.held_records.len() as u64 != self.records_held
        {
            return Err(ArchiveError::InvalidInput("invalid_import_coverage"));
        }
        if (self.records_held > 0 || self.attachments_unresolved > 0) && !self.partial {
            return Err(ArchiveError::InvalidInput("invalid_import_coverage"));
        }
        if self.complete == self.partial {
            return Err(ArchiveError::InvalidInput("invalid_import_coverage"));
        }

        let mut event_ids = BTreeSet::new();
        for event_id in &self.event_ids {
            validate_identifier(event_id, "invalid_import_event_id")?;
            if !event_ids.insert(event_id) {
                return Err(ArchiveError::InvalidInput("duplicate_import_event_id"));
            }
        }

        let mut reason_total = 0_u64;
        for (reason, count) in &self.held_by_reason {
            if !IMPORT_HOLD_REASON_CODES.contains(&reason.as_str()) {
                return Err(ArchiveError::InvalidInput("invalid_import_hold_reason"));
            }
            reason_total = reason_total
                .checked_add(*count)
                .ok_or(ArchiveError::InvalidInput("invalid_import_coverage"))?;
        }
        if reason_total != self.records_held {
            return Err(ArchiveError::InvalidInput("invalid_import_coverage"));
        }

        let mut held_indices = BTreeSet::new();
        let mut held_reason_counts = BTreeMap::<String, u64>::new();
        for held in &self.held_records {
            if held.record_index >= self.records_seen || !held_indices.insert(held.record_index) {
                return Err(ArchiveError::InvalidInput("invalid_import_held_record"));
            }
            if let Some(event_id) = &held.event_id {
                validate_identifier(event_id, "invalid_import_event_id")?;
                if event_ids.contains(event_id) {
                    return Err(ArchiveError::InvalidInput("invalid_import_held_record"));
                }
            }
            if !IMPORT_HOLD_REASON_CODES.contains(&held.reason.as_str()) {
                return Err(ArchiveError::InvalidInput("invalid_import_hold_reason"));
            }
            *held_reason_counts
                .entry(held.reason.clone())
                .or_insert(0_u64) += 1;
        }
        if held_reason_counts
            .iter()
            .any(|(reason, count)| self.held_by_reason.get(reason).copied().unwrap_or(0) != *count)
            || self.held_by_reason.iter().any(|(reason, count)| {
                held_reason_counts.get(reason).copied().unwrap_or(0) != *count
            })
        {
            return Err(ArchiveError::InvalidInput("invalid_import_coverage"));
        }
        let mut coordinates = BTreeSet::new();
        let mut unresolved_records = BTreeSet::new();
        let mut record_events = BTreeMap::new();
        for attachment in &self.unresolved_attachments {
            if attachment.record_index >= self.records_seen
                || attachment.attachment_index >= 256
                || held_indices.contains(&attachment.record_index)
                || !event_ids.contains(&attachment.event_id)
                || !coordinates.insert((attachment.record_index, attachment.attachment_index))
                || record_events
                    .insert(attachment.record_index, &attachment.event_id)
                    .is_some_and(|id| id != &attachment.event_id)
            {
                return Err(ArchiveError::InvalidInput(
                    "invalid_import_unresolved_attachment",
                ));
            }
            unresolved_records.insert(attachment.record_index);
        }
        if self.attachments_unresolved != self.unresolved_attachments.len() as u64
            || self.records_with_unresolved_attachments != unresolved_records.len() as u64
            || self.records_with_unresolved_attachments > self.events_emitted
            || record_events.values().collect::<BTreeSet<_>>().len() != record_events.len()
        {
            return Err(ArchiveError::InvalidInput("invalid_import_coverage"));
        }
        Ok(())
    }
}

fn validate_metadata_text(
    value: &str,
    max_bytes: usize,
    error: &'static str,
) -> Result<(), ArchiveError> {
    if value.is_empty()
        || value.len() > max_bytes
        || value
            .chars()
            .any(|character| character == '\0' || character.is_control())
    {
        return Err(ArchiveError::InvalidInput(error));
    }
    Ok(())
}

fn validate_identifier(value: &str, error: &'static str) -> Result<(), ArchiveError> {
    normalize_identifier(value)
        .map(|_| ())
        .map_err(|_| ArchiveError::InvalidInput(error))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn metadata() -> ImportPageMetadata {
        ImportPageMetadata {
            source_file_sha256: "a".repeat(64),
            parser_revision: "synthetic-parser-v1".to_owned(),
            source_name: "synthetic/day.json".to_owned(),
            observed_at: "2026-09-21T00:00:00Z".to_owned(),
            workspace_id: Uuid::new_v4(),
            channel_id: Uuid::new_v4(),
            source_kind: SourceKind::Import,
            first_source_ts: Some(SlackTs::parse("1700000000.000001").unwrap()),
            last_source_ts: Some(SlackTs::parse("1700000001.000001").unwrap()),
            records_seen: 1,
            events_emitted: 1,
            records_held: 0,
            records_with_unresolved_attachments: 0,
            attachments_unresolved: 0,
            unresolved_attachments: Vec::new(),
            event_ids: vec!["offline:event-1".to_owned()],
            held_by_reason: BTreeMap::new(),
            held_records: Vec::new(),
            complete: true,
            partial: false,
        }
    }

    #[test]
    fn metadata_accepts_zero_record_complete_page() {
        let mut value = metadata();
        value.first_source_ts = None;
        value.last_source_ts = None;
        value.records_seen = 0;
        value.events_emitted = 0;
        value.event_ids.clear();
        value.complete = true;
        value.partial = false;
        value.validate().unwrap();
    }

    #[test]
    fn held_metadata_requires_partial_coverage_and_reason_totals() {
        let mut value = metadata();
        value.records_seen = 2;
        value.events_emitted = 1;
        value.records_held = 1;
        value.held_by_reason.insert("invalid_record".to_owned(), 1);
        value.held_records.push(ImportHeldRecord {
            record_index: 1,
            event_id: None,
            reason: "invalid_record".to_owned(),
        });
        assert!(value.validate().is_err());
        value.complete = false;
        value.partial = true;
        value.validate().unwrap();
    }
}
