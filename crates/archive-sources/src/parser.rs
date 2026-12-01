use std::collections::{BTreeMap, BTreeSet};

use archive_core::{
    ArchiveError, AttachmentLineage, Change, FileInput, ImportPageMetadata,
    ImportUnresolvedAttachment, IngestEvent, MessageReactions, Reaction, SlackTs, SourceKey,
    SourceKind, UnresolvedFileInput, UnresolvedFileReason, normalize_identifier,
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use uuid::Uuid;

/// Parser revision recorded with every parsed source page.  Changing the
/// shape or normalization rules must change this value so old imports remain
/// auditable and replayable.
pub const DEFAULT_PARSER_REVISION: &str = "slack-standard-offline-v4";

/// Explicit public-import revision. Only this exact revision uses the deletion
/// event timestamp as its version; the historical default remains unchanged.
pub const PUBLIC_IMPORT_PARSER_REVISION: &str = "slack-standard-offline-v5";

/// Earlier public-collector revision (10-22 to 11-09).  Like v7 it stores a
/// message whose subtype is not on the notification allowlist (subtype string
/// kept) instead of holding it as `unknown_subtype`, but it holds every
/// `hidden` record.  Kept so pages parsed under v6 replay unchanged.
pub const PUBLIC_COLLECTOR_PARSER_REVISION_V6: &str = "slack-standard-offline-v6";

/// Public-collector revision of 11-09 to 11-25.  It keeps v6's unknown-subtype
/// rule and additionally stores Slack's deleted-thread-parent placeholder
/// (`subtype: tombstone`, `hidden: true`, `thread_ts == ts`) as a message, so
/// the thread's surviving replies are collected and nothing that Slack still
/// shows is dropped (operator decision 2026-11-09).  The store never lets such
/// a placeholder replace a message it already holds.  A nameless attachment
/// stub is still `metadata_missing` under v7.  Kept so pages parsed under v7
/// replay unchanged.
pub const PUBLIC_COLLECTOR_PARSER_REVISION_V7: &str = "slack-standard-offline-v7";

/// Public-collector revision of the 11-25 collector.  It keeps every v7 rule and
/// additionally reads a nameless attachment stub whose `file_access` is
/// `file_not_found` (Slack leaves it for a file that no longer exists; it later
/// turns into `mode: tombstone`) as a deleted file, so the page does not stay
/// incomplete for an attachment that can never be fetched (operator decision
/// 2026-11-25).  Its event ids have the historical form.  Kept so pages parsed
/// under v8 replay unchanged.
pub const PUBLIC_COLLECTOR_PARSER_REVISION_V8: &str = "slack-standard-offline-v8";

/// Revision for pages fetched by the public collector (live history/replies).
/// It reads pages exactly as v8 does; only its event ids differ, because they
/// carry the revision.  Older revisions keep their behavior unchanged, so
/// existing offline manifests and replays are not reinterpreted.
pub const PUBLIC_COLLECTOR_PARSER_REVISION: &str = "slack-standard-offline-v9";

/// `file_access` value of the attachment stub Slack returns for a file that no
/// longer exists.
const FILE_NOT_FOUND_ACCESS: &str = "file_not_found";

/// Revision tag in the event ids of `PUBLIC_COLLECTOR_PARSER_REVISION`.  The
/// inbox keeps the first payload stored under an event id, and a payload with
/// unresolved attachments names the parser revision and the reason.  Without the
/// tag a newer revision reading the same bytes meets the older payload under the
/// same id, which is stored as a `conflicting_event_id` and blocks the window.
///
/// Change the tag only together with the revision.  A page receipt is keyed by
/// (bytes, revision) and its unresolved-attachment rows keep the event id, so
/// ids that change under an unchanged revision make every re-read of a stored
/// page with an unresolved attachment fail with `invalid_unresolved_audit`.
const PUBLIC_COLLECTOR_EVENT_ID_TAG: &str = "v9";

/// Top-level records of a `conversations.history` page that Slack marks as
/// thread parents.  Slack sets `thread_ts` (equal to `ts`), `reply_count`
/// and `latest_reply` on a parent as soon as it has a reply, and omits all
/// three on a message that has none.  Any one of the marks is enough, so a
/// parent whose replies were all deleted is still listed (the request then
/// simply returns no replies).  Returns `None` when the input is not a
/// message list, so the caller keeps treating every message as a possible
/// root.
pub fn history_thread_parents(input: &[u8]) -> Option<std::collections::BTreeSet<String>> {
    let value: Value = serde_json::from_slice(input).ok()?;
    let records = match &value {
        Value::Array(records) => records,
        Value::Object(object) => object.get("messages")?.as_array()?,
        _ => return None,
    };
    let mut parents = std::collections::BTreeSet::new();
    for record in records {
        let Some(object) = record.as_object() else {
            continue;
        };
        let Some(ts) = object.get("ts").and_then(Value::as_str) else {
            continue;
        };
        let self_threaded = object.get("thread_ts").and_then(Value::as_str) == Some(ts);
        let counted = object
            .get("reply_count")
            .and_then(Value::as_u64)
            .is_some_and(|count| count > 0);
        let dated = object
            .get("latest_reply")
            .is_some_and(|latest| !latest.is_null());
        if self_threaded || counted || dated {
            parents.insert(ts.to_owned());
        }
    }
    Some(parents)
}

/// Most emoji kept for one message, and most people kept for one emoji.
const MAX_REACTION_KINDS: usize = 200;
const MAX_REACTION_USERS: usize = 1_000;

/// The reactions of every message on a `conversations.history` or
/// `conversations.replies` page.  Slack omits `reactions` on a message that has
/// none.  A message whose reactions cannot be read, and a deleted-parent
/// placeholder, are left out, so what is stored for them stays.  Reactions
/// never hold or reject a message.
pub fn page_reactions(input: &[u8]) -> Vec<MessageReactions> {
    let Ok(value) = serde_json::from_slice::<Value>(input) else {
        return Vec::new();
    };
    let Some(records) = value.get("messages").and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut messages = BTreeMap::new();
    for record in records {
        let Some(ts) = record.get("ts").and_then(Value::as_str) else {
            continue;
        };
        if SlackTs::parse(ts).is_err()
            || record.get("subtype").and_then(Value::as_str) == Some(DELETED_PARENT_SUBTYPE)
        {
            continue;
        }
        if let Some(reactions) = record_reactions(record.get("reactions")) {
            messages.insert(ts.to_owned(), reactions);
        }
    }
    messages
        .into_iter()
        .map(|(ts, reactions)| MessageReactions { ts, reactions })
        .collect()
}

fn record_reactions(value: Option<&Value>) -> Option<Vec<Reaction>> {
    let entries = match value {
        None => return Some(Vec::new()),
        Some(value) => value.as_array()?,
    };
    if entries.len() > MAX_REACTION_KINDS {
        return None;
    }
    let mut names = BTreeSet::new();
    entries
        .iter()
        .map(|entry| {
            let name = entry.get("name")?.as_str()?;
            if name.is_empty()
                || name.chars().count() > 100
                || name.chars().any(|c| c.is_control() || c.is_whitespace())
                || !names.insert(name)
            {
                return None;
            }
            let count = u32::try_from(entry.get("count")?.as_u64()?).ok()?;
            if count == 0 {
                return None;
            }
            let mut users = Vec::new();
            for user in entry.get("users")?.as_array()? {
                let user = user.as_str()?;
                if user.is_empty()
                    || user.len() > 64
                    || !user.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
                {
                    return None;
                }
                if users.len() < MAX_REACTION_USERS {
                    users.push(user.to_owned());
                }
            }
            Some(Reaction {
                name: name.to_owned(),
                count,
                users,
            })
        })
        .collect()
}

/// A thread parent on a `conversations.history` page with what Slack reports
/// about its replies.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ThreadActivity {
    pub ts: String,
    pub reply_count: u64,
    pub latest_reply: Option<String>,
}

/// Thread parents on a `conversations.history` page with their reply count
/// and latest reply.  The collector reads older history with this to find
/// threads that received replies after their own window was read.  Returns
/// `None` when the input is not a message list.
pub fn history_thread_activity(input: &[u8]) -> Option<Vec<ThreadActivity>> {
    let value: Value = serde_json::from_slice(input).ok()?;
    let records = match &value {
        Value::Array(records) => records,
        Value::Object(object) => object.get("messages")?.as_array()?,
        _ => return None,
    };
    let mut threads = Vec::new();
    for record in records {
        let Some(object) = record.as_object() else {
            continue;
        };
        let Some(ts) = object.get("ts").and_then(Value::as_str) else {
            continue;
        };
        let reply_count = object
            .get("reply_count")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let latest_reply = object
            .get("latest_reply")
            .and_then(Value::as_str)
            .map(str::to_owned);
        if reply_count > 0 || latest_reply.is_some() {
            threads.push(ThreadActivity {
                ts: ts.to_owned(),
                reply_count,
                latest_reply,
            });
        }
    }
    Some(threads)
}

/// Subtype Slack gives the placeholder left behind when a thread parent with
/// replies is deleted.
pub const DELETED_PARENT_SUBTYPE: &str = "tombstone";

/// An explicit mapping from one exported Slack channel to its archive IDs.
/// The parser never derives any of these values from a channel name or path.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ImportMapping {
    pub workspace_id: Uuid,
    /// Internal archive channel ID used when constructing an `IngestPage`.
    pub channel_id: Uuid,
    pub team_id: String,
    /// Slack's external channel ID used in `SourceKey` and allowlist checks.
    pub slack_channel_id: String,
    /// Explicit source-channel allowlist.  The mapped channel must be a
    /// member; an empty or name-derived allowlist is rejected.
    pub allowed_channel_ids: Vec<String>,
}

impl ImportMapping {
    pub fn new(
        workspace_id: Uuid,
        channel_id: Uuid,
        team_id: impl Into<String>,
        slack_channel_id: impl Into<String>,
        allowed_channel_ids: Vec<String>,
    ) -> Result<Self, ArchiveError> {
        let mapping = Self {
            workspace_id,
            channel_id,
            team_id: team_id.into(),
            slack_channel_id: slack_channel_id.into(),
            allowed_channel_ids,
        };
        mapping.validate()?;
        Ok(mapping)
    }

    pub fn single(
        workspace_id: Uuid,
        channel_id: Uuid,
        team_id: impl Into<String>,
        slack_channel_id: impl Into<String>,
    ) -> Result<Self, ArchiveError> {
        let slack_channel_id = slack_channel_id.into();
        Self::new(
            workspace_id,
            channel_id,
            team_id,
            slack_channel_id.clone(),
            vec![slack_channel_id],
        )
    }

    pub fn validate(&self) -> Result<(), ArchiveError> {
        if self.workspace_id.is_nil() || self.channel_id.is_nil() {
            return Err(ArchiveError::InvalidInput("nil_import_mapping"));
        }
        if normalize_identifier(&self.team_id)?.as_str() != self.team_id.as_str()
            || normalize_identifier(&self.slack_channel_id)?.as_str()
                != self.slack_channel_id.as_str()
        {
            return Err(ArchiveError::InvalidInput("invalid_import_mapping"));
        }
        if self.allowed_channel_ids.is_empty() {
            return Err(ArchiveError::InvalidInput("empty_channel_allowlist"));
        }
        let mut found = false;
        for channel_id in &self.allowed_channel_ids {
            if normalize_identifier(channel_id)?.as_str() != channel_id.as_str() {
                return Err(ArchiveError::InvalidInput("invalid_channel_allowlist"));
            }
            if channel_id == &self.slack_channel_id {
                found = true;
            }
        }
        if !found {
            return Err(ArchiveError::InvalidInput("channel_not_allowlisted"));
        }
        Ok(())
    }

    pub fn allows_channel(&self, slack_channel_id: &str) -> bool {
        self.allowed_channel_ids
            .iter()
            .any(|allowed| allowed == slack_channel_id)
    }
}

/// Provenance is intentionally metadata-only.  `observed_at` is retained for
/// audit coverage but is never used as a message edit/source version.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ImportProvenance {
    pub source_name: String,
    pub observed_at: String,
    pub source_kind: SourceKind,
}

impl ImportProvenance {
    pub fn new(
        source_name: impl Into<String>,
        observed_at: impl Into<String>,
        source_kind: SourceKind,
    ) -> Result<Self, ArchiveError> {
        let provenance = Self {
            source_name: source_name.into(),
            observed_at: observed_at.into(),
            source_kind,
        };
        provenance.validate()?;
        Ok(provenance)
    }

    pub fn validate(&self) -> Result<(), ArchiveError> {
        if self.source_name.is_empty()
            || self.source_name.len() > 4_096
            || self
                .source_name
                .chars()
                .any(|character| character == '\0' || character.is_control())
            || self.observed_at.is_empty()
            || self.observed_at.len() > 128
            || self
                .observed_at
                .chars()
                .any(|character| character == '\0' || character.is_control())
        {
            return Err(ArchiveError::InvalidInput("invalid_import_provenance"));
        }
        Ok(())
    }
}

/// Fixed, non-content reasons for holding a source record for review.
#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum HoldReason {
    UnknownSubtype,
    MissingIdentifier,
    InvalidTimestamp,
    DisallowedChannel,
    InvalidFileMetadata,
    InvalidRecord,
    UnsupportedShape,
}

impl HoldReason {
    pub const fn code(self) -> &'static str {
        match self {
            Self::UnknownSubtype => "unknown_subtype",
            Self::MissingIdentifier => "missing_identifier",
            Self::InvalidTimestamp => "invalid_timestamp",
            Self::DisallowedChannel => "disallowed_channel",
            Self::InvalidFileMetadata => "invalid_file_metadata",
            Self::InvalidRecord => "invalid_record",
            Self::UnsupportedShape => "unsupported_shape",
        }
    }
}

/// A held record contains only an ordinal, an optional upstream event ID, and
/// a fixed reason.  It never stores or displays message text.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct HeldRecord {
    pub record_index: usize,
    pub event_id: Option<String>,
    pub reason: HoldReason,
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct ImportCoverage {
    pub first_source_ts: Option<SlackTs>,
    pub last_source_ts: Option<SlackTs>,
    pub records_seen: u64,
    pub events_emitted: u64,
    pub records_held: u64,
    #[serde(default)]
    pub records_with_unresolved_attachments: u64,
    #[serde(default)]
    pub attachments_unresolved: u64,
    /// True only when every observed record produced a validated event.  A
    /// caller must report held records as partial coverage.
    #[serde(default)]
    pub complete: bool,
}

/// Audit metadata for one source file/page.  `source_file_sha256` is the hash
/// of the exact input bytes, never a path or a body excerpt.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ImportReport {
    pub source_file_sha256: String,
    pub parser_revision: String,
    pub provenance: ImportProvenance,
    pub event_ids: Vec<String>,
    pub held_by_reason: BTreeMap<HoldReason, u64>,
    pub coverage: ImportCoverage,
    /// Structure-only shape summaries of held records (see `held_shape`), for
    /// the operator log only.  Never serialized, so offline reports and
    /// manifests are unchanged.
    #[serde(skip)]
    pub held_shapes: Vec<String>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ImportBatch {
    pub events: Vec<IngestEvent>,
    pub held: Vec<HeldRecord>,
    pub report: ImportReport,
}

impl ImportBatch {
    /// Convert parser coverage into the metadata committed with the same
    /// typed page and checkpoint.  No source body is copied into this value.
    pub fn metadata(&self, mapping: &ImportMapping) -> Result<ImportPageMetadata, ArchiveError> {
        mapping.validate()?;
        let report = &self.report;
        let mut unresolved_attachments = Vec::new();
        if self
            .events
            .iter()
            .map(|event| &event.event_id)
            .collect::<Vec<_>>()
            != report.event_ids.iter().collect::<Vec<_>>()
        {
            return Err(ArchiveError::InvalidInput("invalid_import_coverage"));
        }
        let held_indices: BTreeSet<_> = self
            .held
            .iter()
            .map(|held| held.record_index as u64)
            .collect();
        let mut record_index = 0_u64;
        for event in &self.events {
            while held_indices.contains(&record_index) {
                record_index = record_index
                    .checked_add(1)
                    .ok_or(ArchiveError::InvalidInput("invalid_import_coverage"))?;
            }
            if record_index >= report.coverage.records_seen {
                return Err(ArchiveError::InvalidInput("invalid_import_coverage"));
            }
            event.validate()?;
            if event.workspace_id != mapping.workspace_id
                || event.source.team_id != mapping.team_id
                || event.source.channel_id != mapping.slack_channel_id
                || event.source_kind != report.provenance.source_kind
            {
                return Err(ArchiveError::InvalidInput("invalid_import_event_scope"));
            }
            if let Change::Upsert {
                unresolved_files, ..
            } = &event.change
            {
                for file in unresolved_files {
                    let lineage = &file.lineage;
                    if lineage.source_file_sha256 != report.source_file_sha256
                        || lineage.parser_revision != report.parser_revision
                        || lineage.record_index != record_index
                    {
                        return Err(ArchiveError::InvalidInput("invalid_attachment_lineage"));
                    }
                    unresolved_attachments.push(ImportUnresolvedAttachment {
                        record_index: lineage.record_index,
                        event_id: event.event_id.clone(),
                        attachment_index: lineage.attachment_index,
                        reason: file.reason,
                    });
                }
            }
            record_index = record_index
                .checked_add(1)
                .ok_or(ArchiveError::InvalidInput("invalid_import_coverage"))?;
        }
        let metadata = ImportPageMetadata {
            source_file_sha256: report.source_file_sha256.clone(),
            parser_revision: report.parser_revision.clone(),
            source_name: report.provenance.source_name.clone(),
            observed_at: report.provenance.observed_at.clone(),
            workspace_id: mapping.workspace_id,
            channel_id: mapping.channel_id,
            source_kind: report.provenance.source_kind,
            first_source_ts: report.coverage.first_source_ts.clone(),
            last_source_ts: report.coverage.last_source_ts.clone(),
            records_seen: report.coverage.records_seen,
            events_emitted: report.coverage.events_emitted,
            records_held: report.coverage.records_held,
            records_with_unresolved_attachments: report
                .coverage
                .records_with_unresolved_attachments,
            attachments_unresolved: report.coverage.attachments_unresolved,
            unresolved_attachments,
            event_ids: report.event_ids.clone(),
            held_by_reason: report
                .held_by_reason
                .iter()
                .map(|(reason, count)| (reason.code().to_owned(), *count))
                .collect(),
            held_records: self
                .held
                .iter()
                .map(|held| archive_core::ImportHeldRecord {
                    record_index: held.record_index as u64,
                    event_id: held.event_id.clone(),
                    reason: held.reason.code().to_owned(),
                })
                .collect(),
            complete: report.coverage.complete,
            partial: !report.coverage.complete,
        };
        metadata.validate()?;
        Ok(metadata)
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ImportParser {
    parser_revision: String,
}

impl Default for ImportParser {
    fn default() -> Self {
        Self {
            parser_revision: DEFAULT_PARSER_REVISION.to_owned(),
        }
    }
}

impl ImportParser {
    /// Whether a plain message with an off-allowlist subtype is stored as a
    /// message (subtype kept) rather than held. Only the public collector's
    /// revisions (v6 and later) opt in; every older revision keeps holding it.
    fn accepts_unknown_subtypes(&self) -> bool {
        matches!(
            self.parser_revision.as_str(),
            PUBLIC_COLLECTOR_PARSER_REVISION_V6
                | PUBLIC_COLLECTOR_PARSER_REVISION_V7
                | PUBLIC_COLLECTOR_PARSER_REVISION_V8
                | PUBLIC_COLLECTOR_PARSER_REVISION
        )
    }

    /// Whether Slack's deleted-thread-parent placeholder is stored instead of
    /// held. The public-collector revisions v7 and later opt in.
    fn accepts_deleted_parent_placeholders(&self) -> bool {
        matches!(
            self.parser_revision.as_str(),
            PUBLIC_COLLECTOR_PARSER_REVISION_V7
                | PUBLIC_COLLECTOR_PARSER_REVISION_V8
                | PUBLIC_COLLECTOR_PARSER_REVISION
        )
    }

    /// Whether a nameless attachment stub with `file_access: file_not_found` is
    /// read as a deleted file instead of `metadata_missing`. The
    /// public-collector revisions v8 and later opt in.
    fn reads_missing_file_as_deleted(&self) -> bool {
        matches!(
            self.parser_revision.as_str(),
            PUBLIC_COLLECTOR_PARSER_REVISION_V8 | PUBLIC_COLLECTOR_PARSER_REVISION
        )
    }

    /// Event id of the record at `record_index` of the page whose bytes hash to
    /// `source_file_sha256`.  Every revision before v9 keeps its historical form
    /// (`offline:<sha>:<index>`), so stored events and replays are unchanged.
    fn event_id(&self, source_file_sha256: &str, record_index: usize) -> String {
        if self.parser_revision == PUBLIC_COLLECTOR_PARSER_REVISION {
            format!(
                "offline:{PUBLIC_COLLECTOR_EVENT_ID_TAG}:{source_file_sha256}:{record_index:08}"
            )
        } else {
            stable_event_id(source_file_sha256, record_index)
        }
    }

    pub fn new(parser_revision: impl Into<String>) -> Result<Self, ArchiveError> {
        let parser_revision = parser_revision.into();
        if parser_revision.is_empty()
            || parser_revision.len() > 128
            || parser_revision
                .chars()
                .any(|character| character == '\0' || character.is_control())
        {
            return Err(ArchiveError::InvalidInput("invalid_parser_revision"));
        }
        Ok(Self { parser_revision })
    }

    pub fn parser_revision(&self) -> &str {
        &self.parser_revision
    }

    /// Count records without constructing domain events.  Transport runners
    /// use this bounded preflight before parsing a page so an oversized array
    /// cannot consume unbounded memory just to discover its limit violation.
    pub fn record_count(&self, input: &[u8]) -> Result<usize, ArchiveError> {
        let value: Value = serde_json::from_slice(input)
            .map_err(|_| ArchiveError::InvalidInput("invalid_import_json"))?;
        match value {
            Value::Array(records) => Ok(records.len()),
            Value::Object(object) if object.get("ok").and_then(Value::as_bool) == Some(false) => {
                Err(ArchiveError::InvalidInput("slack_response_not_ok"))
            }
            Value::Object(object) if object.contains_key("messages") => {
                if object.get("ok").and_then(Value::as_bool) != Some(true) {
                    return Err(ArchiveError::InvalidInput("slack_response_not_ok"));
                }
                object
                    .get("messages")
                    .and_then(Value::as_array)
                    .map(Vec::len)
                    .ok_or(ArchiveError::InvalidInput("unsupported_import_shape"))
            }
            Value::Object(_) => Ok(1),
            _ => Err(ArchiveError::InvalidInput("unsupported_import_shape")),
        }
    }

    /// Parse either a standard daily array or one event envelope.  The input
    /// is already in memory; this function does not open a path or make a
    /// network request.
    pub fn parse(
        &self,
        input: &[u8],
        mapping: &ImportMapping,
        source_kind: SourceKind,
        provenance: ImportProvenance,
    ) -> Result<ImportBatch, ArchiveError> {
        mapping.validate()?;
        provenance.validate()?;
        if provenance.source_kind != source_kind {
            return Err(ArchiveError::InvalidInput("provenance_kind_mismatch"));
        }
        let value: Value = serde_json::from_slice(input)
            .map_err(|_| ArchiveError::InvalidInput("invalid_import_json"))?;
        if matches!(&value, Value::Object(object) if object.get("ok").and_then(Value::as_bool) == Some(false))
        {
            return Err(ArchiveError::InvalidInput("slack_response_not_ok"));
        }
        let source_file_sha256 = hex_digest(&Sha256::digest(input));
        let mut builder =
            BatchBuilder::new(source_file_sha256, self.parser_revision.clone(), provenance);
        match value {
            Value::Array(records) => {
                if source_kind == SourceKind::Event {
                    return Err(ArchiveError::InvalidInput("event_source_requires_object"));
                }
                for (index, record) in records.iter().enumerate() {
                    builder.see_record(record);
                    self.parse_record(record, index, mapping, source_kind, &mut builder);
                }
            }
            Value::Object(object) if object.contains_key("messages") => {
                if source_kind == SourceKind::Event {
                    return Err(ArchiveError::InvalidInput("event_source_requires_object"));
                }
                if object.get("ok").and_then(Value::as_bool) != Some(true) {
                    return Err(ArchiveError::InvalidInput("slack_response_not_ok"));
                }
                let Some(records) = object.get("messages").and_then(Value::as_array) else {
                    return Err(ArchiveError::InvalidInput("unsupported_import_shape"));
                };
                for (index, record) in records.iter().enumerate() {
                    builder.see_record(record);
                    self.parse_record(record, index, mapping, source_kind, &mut builder);
                }
            }
            Value::Object(record) => {
                builder.see_record(&Value::Object(record.clone()));
                self.parse_record(
                    &Value::Object(record),
                    0,
                    mapping,
                    source_kind,
                    &mut builder,
                );
            }
            _ => return Err(ArchiveError::InvalidInput("unsupported_import_shape")),
        }
        Ok(builder.finish())
    }

    pub fn parse_daily_messages(
        &self,
        input: &[u8],
        mapping: &ImportMapping,
        source_kind: SourceKind,
        provenance: ImportProvenance,
    ) -> Result<ImportBatch, ArchiveError> {
        if source_kind == SourceKind::Event {
            return Err(ArchiveError::InvalidInput(
                "daily_requires_history_or_import",
            ));
        }
        let value: Value = serde_json::from_slice(input)
            .map_err(|_| ArchiveError::InvalidInput("invalid_import_json"))?;
        if matches!(&value, Value::Object(object) if object.get("ok").and_then(Value::as_bool) == Some(false))
        {
            return Err(ArchiveError::InvalidInput("slack_response_not_ok"));
        }
        let is_daily_shape = match &value {
            Value::Array(_) => true,
            Value::Object(object) => object.contains_key("messages"),
            _ => false,
        };
        if !is_daily_shape {
            return Err(ArchiveError::InvalidInput("daily_requires_array"));
        }
        self.parse(input, mapping, source_kind, provenance)
    }

    pub fn parse_event(
        &self,
        input: &[u8],
        mapping: &ImportMapping,
        provenance: ImportProvenance,
    ) -> Result<ImportBatch, ArchiveError> {
        if provenance.source_kind != SourceKind::Event {
            return Err(ArchiveError::InvalidInput(
                "event_requires_event_provenance",
            ));
        }
        let value: Value = serde_json::from_slice(input)
            .map_err(|_| ArchiveError::InvalidInput("invalid_import_json"))?;
        if !value.is_object() {
            return Err(ArchiveError::InvalidInput("event_requires_object"));
        }
        self.parse(input, mapping, SourceKind::Event, provenance)
    }

    fn parse_record(
        &self,
        record: &Value,
        index: usize,
        mapping: &ImportMapping,
        source_kind: SourceKind,
        builder: &mut BatchBuilder,
    ) {
        let event_id_hint = record
            .get("event_id")
            .and_then(Value::as_str)
            .and_then(|value| normalize_identifier(value).ok());
        let result = record
            .as_object()
            .ok_or(HoldReason::UnsupportedShape)
            .and_then(|object| {
                if let Some(kind) = object.get("type")
                    && kind.as_str() != Some("message")
                {
                    return Err(HoldReason::UnsupportedShape);
                }
                let subtype = match object.get("subtype") {
                    None | Some(Value::Null) => None,
                    Some(value) => Some(value.as_str().ok_or(HoldReason::UnknownSubtype)?),
                };
                match subtype {
                    None | Some("bot_message") => self.parse_upsert(
                        object,
                        index,
                        mapping,
                        source_kind,
                        builder.source_file_sha256.as_str(),
                    ),
                    Some("message_changed") => self.parse_changed(
                        object,
                        index,
                        mapping,
                        source_kind,
                        builder.source_file_sha256.as_str(),
                    ),
                    Some("message_deleted") => self.parse_deleted(
                        object,
                        index,
                        mapping,
                        source_kind,
                        builder.source_file_sha256.as_str(),
                    ),
                    Some(_) => self.parse_upsert(
                        object,
                        index,
                        mapping,
                        source_kind,
                        builder.source_file_sha256.as_str(),
                    ),
                }
            });
        match result {
            Ok(event) => builder.push_event(event),
            Err(reason) => builder.push_held(index, event_id_hint, reason, held_shape(record)),
        }
    }

    fn parse_upsert(
        &self,
        object: &Map<String, Value>,
        index: usize,
        mapping: &ImportMapping,
        source_kind: SourceKind,
        source_file_sha256: &str,
    ) -> Result<IngestEvent, HoldReason> {
        let phase3 = !matches!(
            self.parser_revision.as_str(),
            "slack-standard-offline-v1" | "slack-standard-offline-v2" | "slack-standard-offline-v3"
        );
        let accept_unknown = self.accepts_unknown_subtypes();
        let accept_deleted_parent = self.accepts_deleted_parent_placeholders();
        validate_snapshot_shape(object, phase3, accept_unknown, accept_deleted_parent)?;
        self.check_scope(object, mapping)?;
        let source_ts = required_ts(object.get("ts"))?;
        if accept_deleted_parent
            && object.get("subtype").and_then(Value::as_str) == Some(DELETED_PARENT_SUBTYPE)
        {
            // Slack leaves this placeholder only where a thread parent was.
            // Anything else with the same subtype stays held so that its
            // shape can be reviewed instead of guessed.
            let thread = object.get("thread_ts").and_then(Value::as_str);
            if thread.is_none() || thread != object.get("ts").and_then(Value::as_str) {
                return Err(HoldReason::UnsupportedShape);
            }
        }
        let source_version = edited_or_original(object, &source_ts)?;
        if matches!(
            object.get("subtype").and_then(Value::as_str),
            Some("thread_broadcast" | "reply_broadcast")
        ) {
            if source_version < source_ts {
                return Err(HoldReason::InvalidTimestamp);
            }
            for key in ["user", "bot_id", "app_id"] {
                if let Some(value) = object.get(key) {
                    let id = value.as_str().ok_or(HoldReason::MissingIdentifier)?;
                    if normalize_identifier(id).map_err(|_| HoldReason::MissingIdentifier)? != id {
                        return Err(HoldReason::MissingIdentifier);
                    }
                }
            }
            let thread = required_ts(object.get("thread_ts"))?;
            if thread >= source_ts {
                return Err(HoldReason::InvalidTimestamp);
            }
            if let Some(root) = object.get("root") {
                let root = root.as_object().ok_or(HoldReason::UnsupportedShape)?;
                if root.get("type").and_then(Value::as_str) != Some("message") {
                    return Err(HoldReason::UnsupportedShape);
                }
                // A broadcast is a reply, not the root of this thread. Do not
                // accept a self-threading reply as an authoritative root.
                if matches!(
                    root.get("subtype").and_then(Value::as_str),
                    Some("thread_broadcast" | "reply_broadcast")
                ) {
                    return Err(HoldReason::UnsupportedShape);
                }
                validate_snapshot_shape(root, phase3, accept_unknown, accept_deleted_parent)?;
                self.check_scope(root, mapping)?;
                if required_ts(root.get("ts"))? != thread {
                    return Err(HoldReason::InvalidTimestamp);
                }
                if let Some(root_thread) = root.get("thread_ts")
                    && required_ts(Some(root_thread))? != thread
                {
                    return Err(HoldReason::InvalidTimestamp);
                }
            }
        }
        let thread_ts = optional_thread_ts(object.get("thread_ts"), &source_ts)?;
        let author_id = author_id(object).ok_or(HoldReason::MissingIdentifier)?;
        let text = object
            .get("text")
            .and_then(Value::as_str)
            .ok_or(HoldReason::InvalidRecord)?
            .to_owned();
        // A historical singular file has exactly the same validation and
        // original attachment ordinal as a one-element modern array.
        let singular = object
            .get("file")
            .map(|file| Value::Array(vec![file.clone()]));
        let (files, unresolved_files) = parse_files(
            object.get("files").or(singular.as_ref()),
            source_file_sha256,
            index,
            &self.parser_revision,
            self.reads_missing_file_as_deleted(),
        )?;
        let subtype = object
            .get("subtype")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned);
        make_event(
            mapping,
            source_kind,
            self.event_id(source_file_sha256, index),
            source_ts,
            source_version,
            Change::Upsert {
                text,
                author_id,
                thread_ts,
                subtype,
                files,
                unresolved_files,
            },
        )
    }

    fn parse_changed(
        &self,
        object: &Map<String, Value>,
        index: usize,
        mapping: &ImportMapping,
        source_kind: SourceKind,
        source_file_sha256: &str,
    ) -> Result<IngestEvent, HoldReason> {
        self.check_scope(object, mapping)?;
        let nested = object
            .get("message")
            .and_then(Value::as_object)
            .ok_or(HoldReason::UnsupportedShape)?;
        self.check_scope(nested, mapping)?;
        self.parse_upsert(nested, index, mapping, source_kind, source_file_sha256)
    }

    fn parse_deleted(
        &self,
        object: &Map<String, Value>,
        index: usize,
        mapping: &ImportMapping,
        source_kind: SourceKind,
        source_file_sha256: &str,
    ) -> Result<IngestEvent, HoldReason> {
        self.check_scope(object, mapping)?;
        let source_ts = required_ts(object.get("deleted_ts"))?;
        let source_version = if self.parser_revision == PUBLIC_IMPORT_PARSER_REVISION {
            explicit_deletion_version(object, &source_ts)?
        } else {
            source_ts.clone()
        };
        make_event(
            mapping,
            source_kind,
            self.event_id(source_file_sha256, index),
            source_ts,
            source_version,
            Change::Delete,
        )
    }

    fn check_scope(
        &self,
        object: &Map<String, Value>,
        mapping: &ImportMapping,
    ) -> Result<(), HoldReason> {
        for key in ["team", "team_id"] {
            if let Some(team) = object.get(key)
                && team.as_str() != Some(mapping.team_id.as_str())
            {
                return Err(HoldReason::DisallowedChannel);
            }
        }
        for key in ["channel", "channel_id"] {
            let Some(channel) = object.get(key) else {
                continue;
            };
            let Some(channel) = channel.as_str() else {
                return Err(HoldReason::DisallowedChannel);
            };
            if channel != mapping.slack_channel_id.as_str() || !mapping.allows_channel(channel) {
                return Err(HoldReason::DisallowedChannel);
            }
        }
        Ok(())
    }
}

/// Snapshot projection only: notification subtypes never mutate channel state.
/// Shared with nested edits so controls cannot bypass subtype eligibility.
fn validate_snapshot_shape(
    object: &Map<String, Value>,
    phase3: bool,
    accept_unknown_subtype: bool,
    accept_deleted_parent: bool,
) -> Result<(), HoldReason> {
    if let Some(kind) = object.get("type")
        && kind.as_str() != Some("message")
    {
        return Err(HoldReason::UnsupportedShape);
    }
    let subtype = match object.get("subtype") {
        None | Some(Value::Null) => None,
        Some(value) => Some(value.as_str().ok_or(HoldReason::UnknownSubtype)?),
    };
    match subtype {
        None | Some("bot_message") => {}
        Some(
            "thread_broadcast"
            | "reply_broadcast"
            | "channel_convert_to_public"
            | "channel_convert_to_private",
        ) if phase3 => {
            if object.get("type").and_then(Value::as_str) != Some("message") {
                return Err(HoldReason::UnsupportedShape);
            }
        }
        Some(
            "me_message" | "file_share" | "channel_join" | "channel_leave" | "channel_name"
            | "channel_topic" | "channel_purpose" | "channel_archive" | "channel_unarchive"
            | "group_join" | "group_leave" | "group_name" | "group_topic" | "group_purpose"
            | "group_archive" | "group_unarchive",
        ) => {
            if object.get("type").and_then(Value::as_str) != Some("message") {
                return Err(HoldReason::UnsupportedShape);
            }
        }
        // An off-allowlist subtype is stored like the notification subtypes
        // above: the message keeps its subtype string and ordinary fields. A
        // name that the event validator would reject stays held.
        Some(name)
            if accept_unknown_subtype
                && normalize_identifier(name).ok().as_deref() == Some(name) =>
        {
            if object.get("type").and_then(Value::as_str) != Some("message") {
                return Err(HoldReason::UnsupportedShape);
            }
        }
        Some(_) => return Err(HoldReason::UnknownSubtype),
    }
    // Slack marks the deleted-thread-parent placeholder `hidden: true`. Only
    // that exact subtype is accepted, and only by the revision that opts in;
    // every other hidden record stays held.
    let deleted_parent_placeholder = accept_deleted_parent
        && subtype == Some(DELETED_PARENT_SUBTYPE)
        && object.get("hidden").and_then(Value::as_bool) == Some(true);
    if let Some(hidden) = object.get("hidden")
        && hidden.as_bool() != Some(false)
        && !deleted_parent_placeholder
    {
        return Err(HoldReason::UnsupportedShape);
    }
    // Never discard a singular file or choose between conflicting forms.
    if object.contains_key("file")
        && (!phase3
            || subtype != Some("file_share")
            || object.contains_key("files")
            || !object.get("file").is_some_and(Value::is_object))
    {
        return Err(HoldReason::InvalidFileMetadata);
    }
    if subtype == Some("file_share")
        && !object.contains_key("file")
        && !object
            .get("files")
            .and_then(Value::as_array)
            .is_some_and(|files| !files.is_empty())
    {
        return Err(HoldReason::InvalidFileMetadata);
    }
    Ok(())
}

struct BatchBuilder {
    source_file_sha256: String,
    parser_revision: String,
    provenance: ImportProvenance,
    events: Vec<IngestEvent>,
    held: Vec<HeldRecord>,
    event_ids: Vec<String>,
    held_by_reason: BTreeMap<HoldReason, u64>,
    held_shapes: Vec<String>,
    coverage: ImportCoverage,
}

/// At most this many held-record shape summaries are kept per page.
const MAX_HELD_SHAPES_PER_PAGE: usize = 20;

impl BatchBuilder {
    fn new(
        source_file_sha256: String,
        parser_revision: String,
        provenance: ImportProvenance,
    ) -> Self {
        Self {
            source_file_sha256,
            parser_revision,
            provenance,
            events: Vec::new(),
            held: Vec::new(),
            event_ids: Vec::new(),
            held_by_reason: BTreeMap::new(),
            held_shapes: Vec::new(),
            coverage: ImportCoverage::default(),
        }
    }

    fn see_record(&mut self, record: &Value) {
        self.coverage.records_seen += 1;
        if let Some(raw) = coverage_ts(record)
            && let Ok(ts) = SlackTs::parse(raw)
        {
            self.coverage.first_source_ts =
                Some(self.coverage.first_source_ts.as_ref().map_or_else(
                    || ts.clone(),
                    |current| {
                        if ts < *current {
                            ts.clone()
                        } else {
                            current.clone()
                        }
                    },
                ));
            self.coverage.last_source_ts = Some(self.coverage.last_source_ts.as_ref().map_or_else(
                || ts.clone(),
                |current| {
                    if ts > *current {
                        ts.clone()
                    } else {
                        current.clone()
                    }
                },
            ));
        }
    }

    fn push_event(&mut self, event: IngestEvent) {
        if let Change::Upsert {
            unresolved_files, ..
        } = &event.change
            && !unresolved_files.is_empty()
        {
            self.coverage.records_with_unresolved_attachments += 1;
            self.coverage.attachments_unresolved += unresolved_files.len() as u64;
        }
        self.coverage.events_emitted += 1;
        self.event_ids.push(event.event_id.clone());
        self.events.push(event);
    }

    fn push_held(
        &mut self,
        record_index: usize,
        event_id: Option<String>,
        reason: HoldReason,
        shape: String,
    ) {
        self.coverage.records_held += 1;
        *self.held_by_reason.entry(reason).or_default() += 1;
        if self.held_shapes.len() < MAX_HELD_SHAPES_PER_PAGE {
            self.held_shapes.push(format!(
                "index={record_index} reason={} {shape}",
                reason.code()
            ));
        }
        self.held.push(HeldRecord {
            record_index,
            event_id,
            reason,
        });
    }

    fn finish(self) -> ImportBatch {
        let complete = self.coverage.records_held == 0 && self.coverage.attachments_unresolved == 0;
        ImportBatch {
            events: self.events,
            held: self.held,
            report: ImportReport {
                source_file_sha256: self.source_file_sha256,
                parser_revision: self.parser_revision,
                provenance: self.provenance,
                event_ids: self.event_ids,
                held_by_reason: self.held_by_reason,
                coverage: ImportCoverage {
                    complete,
                    ..self.coverage
                },
                held_shapes: self.held_shapes,
            },
        }
    }
}

/// Structure-only summary of a held record for operator diagnostics.  It
/// never carries text, names, IDs, timestamps or any other value from the
/// record: only the subtype when it is a plain identifier, fixed labels, and
/// the top-level key names that are plain identifiers.
fn held_shape(record: &Value) -> String {
    let Some(object) = record.as_object() else {
        return "shape=not_object".to_owned();
    };
    let subtype = match object.get("subtype") {
        None | Some(Value::Null) => "none",
        Some(Value::String(name)) if is_plain_key(name) => name.as_str(),
        Some(_) => "other",
    };
    let kind = match object.get("type") {
        None => "absent",
        Some(Value::String(value)) if value == "message" => "message",
        Some(_) => "other",
    };
    let hidden = match object.get("hidden") {
        None => "absent",
        Some(Value::Bool(true)) => "true",
        Some(Value::Bool(false)) => "false",
        Some(_) => "other",
    };
    let thread = match (
        object.get("thread_ts").and_then(Value::as_str),
        object.get("ts").and_then(Value::as_str),
    ) {
        (None, _) => "absent",
        (Some(thread), Some(ts)) if thread == ts => "self",
        (Some(_), _) => "other",
    };
    let mut keys = object
        .keys()
        .map(String::as_str)
        .filter(|key| is_plain_key(key))
        .collect::<Vec<_>>();
    keys.sort_unstable();
    keys.truncate(40);
    format!(
        "subtype={subtype} type={kind} hidden={hidden} thread={thread} root={} files={} keys={}",
        object.contains_key("root"),
        object.contains_key("files") || object.contains_key("file"),
        keys.join(",")
    )
}

fn is_plain_key(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 40
        && value
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_')
}

fn make_event(
    mapping: &ImportMapping,
    source_kind: SourceKind,
    event_id: String,
    source_ts: SlackTs,
    source_version: SlackTs,
    change: Change,
) -> Result<IngestEvent, HoldReason> {
    let event = IngestEvent {
        workspace_id: mapping.workspace_id,
        event_id,
        source: SourceKey {
            team_id: mapping.team_id.clone(),
            channel_id: mapping.slack_channel_id.clone(),
            ts: source_ts,
        },
        source_kind,
        source_version,
        change,
    };
    event.validate().map_err(map_core_hold_reason)?;
    Ok(event)
}

fn map_core_hold_reason(error: ArchiveError) -> HoldReason {
    match error {
        ArchiveError::InvalidInput(code)
            if code == "invalid_slack_timestamp" || code == "slack_timestamp_overflow" =>
        {
            HoldReason::InvalidTimestamp
        }
        ArchiveError::InvalidInput(code)
            if code == "invalid_file_name"
                || code == "invalid_mime_type"
                || code == "negative_file_size"
                || code == "too_many_files" =>
        {
            HoldReason::InvalidFileMetadata
        }
        ArchiveError::InvalidInput("empty_identifier")
        | ArchiveError::InvalidInput("invalid_identifier")
        | ArchiveError::InvalidInput("identifier_too_long") => HoldReason::MissingIdentifier,
        _ => HoldReason::InvalidRecord,
    }
}

fn stable_event_id(source_file_sha256: &str, record_index: usize) -> String {
    format!("offline:{source_file_sha256}:{record_index:08}")
}

fn hex_digest(digest: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut result = String::with_capacity(digest.len() * 2);
    for byte in digest {
        result.push(HEX[(byte >> 4) as usize] as char);
        result.push(HEX[(byte & 0x0f) as usize] as char);
    }
    result
}

fn author_id(object: &Map<String, Value>) -> Option<String> {
    ["user", "bot_id", "app_id"]
        .into_iter()
        .filter_map(|key| object.get(key).and_then(Value::as_str))
        .find(|value| !value.is_empty())
        .map(ToOwned::to_owned)
}

fn required_ts(value: Option<&Value>) -> Result<SlackTs, HoldReason> {
    let Some(value) = value else {
        return Err(HoldReason::MissingIdentifier);
    };
    let Some(value) = value.as_str() else {
        return Err(HoldReason::InvalidTimestamp);
    };
    SlackTs::parse(value).map_err(|_| HoldReason::InvalidTimestamp)
}

fn explicit_deletion_version(
    object: &Map<String, Value>,
    original: &SlackTs,
) -> Result<SlackTs, HoldReason> {
    // Slack's message_deleted.deleted_ts identifies the removed message, not
    // the removal time: https://docs.slack.dev/reference/events/message/message_deleted
    // Validate every supplied timestamp; never select one side of a conflict,
    // infer a version from observation time, or reuse the original as a default.
    let ts = object
        .get("ts")
        .map(|value| required_ts(Some(value)))
        .transpose()?;
    let event_ts = object
        .get("event_ts")
        .map(|value| required_ts(Some(value)))
        .transpose()?;
    let version = match (ts, event_ts) {
        (Some(ts), Some(event_ts)) if ts != event_ts => {
            return Err(HoldReason::InvalidTimestamp);
        }
        (Some(ts), _) => ts,
        (_, Some(event_ts)) => event_ts,
        (None, None) => return Err(HoldReason::MissingIdentifier),
    };
    if version < *original {
        return Err(HoldReason::InvalidTimestamp);
    }
    Ok(version)
}

fn edited_or_original(
    object: &Map<String, Value>,
    original: &SlackTs,
) -> Result<SlackTs, HoldReason> {
    let Some(edited) = object.get("edited") else {
        return Ok(original.clone());
    };
    let Some(edited) = edited.as_object() else {
        return Err(HoldReason::InvalidTimestamp);
    };
    let Some(value) = edited.get("ts") else {
        return Ok(original.clone());
    };
    let Some(value) = value.as_str() else {
        return Err(HoldReason::InvalidTimestamp);
    };
    SlackTs::parse(value).map_err(|_| HoldReason::InvalidTimestamp)
}

fn optional_thread_ts(
    value: Option<&Value>,
    source_ts: &SlackTs,
) -> Result<Option<SlackTs>, HoldReason> {
    let Some(value) = value else {
        return Ok(None);
    };
    if value.is_null() {
        return Ok(None);
    }
    let Some(value) = value.as_str() else {
        return Err(HoldReason::InvalidTimestamp);
    };
    let thread_ts = SlackTs::parse(value).map_err(|_| HoldReason::InvalidTimestamp)?;
    if thread_ts == *source_ts {
        Ok(None)
    } else {
        Ok(Some(thread_ts))
    }
}

fn parse_files(
    value: Option<&Value>,
    sha: &str,
    record_index: usize,
    revision: &str,
    missing_file_is_deleted: bool,
) -> Result<(Vec<FileInput>, Vec<UnresolvedFileInput>), HoldReason> {
    let Some(value) = value else {
        return Ok((Vec::new(), Vec::new()));
    };
    if value.is_null() {
        return Ok((Vec::new(), Vec::new()));
    }
    let Some(files) = value.as_array() else {
        return Err(HoldReason::InvalidFileMetadata);
    };
    let mut result = Vec::with_capacity(files.len());
    let mut unresolved = Vec::new();
    let mut ids = std::collections::BTreeSet::new();
    if files.len() > 256 {
        return Err(HoldReason::InvalidFileMetadata);
    }
    for (attachment_index, file) in files.iter().enumerate() {
        let Some(file) = file.as_object() else {
            return Err(HoldReason::InvalidFileMetadata);
        };
        let mut flags = BTreeMap::new();
        for key in ["is_deleted", "is_tombstoned", "is_hidden_by_limit"] {
            if let Some(value) = file.get(key) {
                flags.insert(key, value.as_bool().ok_or(HoldReason::InvalidFileMetadata)?);
            }
        }
        for key in ["mode", "file_access"] {
            if let Some(value) = file.get(key)
                && !value.is_string()
            {
                return Err(HoldReason::InvalidFileMetadata);
            }
        }
        let Some(id) = file
            .get("id")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
        else {
            return Err(HoldReason::MissingIdentifier);
        };
        if normalize_identifier(id).map_err(|_| HoldReason::MissingIdentifier)? != id {
            return Err(HoldReason::MissingIdentifier);
        }
        if !ids.insert(id) {
            return Err(HoldReason::InvalidFileMetadata);
        }
        let name = match file.get("name") {
            None | Some(Value::Null) => None,
            Some(value) => Some(
                value
                    .as_str()
                    .ok_or(HoldReason::InvalidFileMetadata)?
                    .to_owned(),
            ),
        };
        for key in ["mimetype", "mime_type"] {
            if let Some(value) = file.get(key)
                && !value.is_null()
            {
                archive_core::normalize_mime_type(
                    value.as_str().ok_or(HoldReason::InvalidFileMetadata)?,
                )
                .map_err(|_| HoldReason::InvalidFileMetadata)?;
            }
        }
        let mime_type = match file
            .get("mimetype")
            .filter(|value| !value.is_null())
            .or_else(|| file.get("mime_type"))
        {
            None | Some(Value::Null) => None,
            Some(value) => Some(
                value
                    .as_str()
                    .ok_or(HoldReason::InvalidFileMetadata)?
                    .to_owned(),
            ),
        };
        let size = match file.get("size") {
            None | Some(Value::Null) => None,
            Some(value) => Some(value.as_i64().ok_or(HoldReason::InvalidFileMetadata)?),
        };
        let reason = if flags.get("is_tombstoned") == Some(&true)
            || file.get("mode").and_then(Value::as_str) == Some("tombstone")
        {
            Some(UnresolvedFileReason::Tombstoned)
        } else if flags.get("is_deleted") == Some(&true) {
            Some(UnresolvedFileReason::Deleted)
        } else if flags.get("is_hidden_by_limit") == Some(&true) {
            Some(UnresolvedFileReason::HiddenByLimit)
        } else if file.get("mode").and_then(Value::as_str) == Some("file_access")
            || file.get("file_access").and_then(Value::as_str) == Some("check_file_info")
        {
            Some(UnresolvedFileReason::AccessLimited)
        } else if name.is_none() {
            // A stub that names no file and says it was not found is Slack's
            // trace of a deleted file; any other nameless element stays
            // `metadata_missing` so its shape can be reviewed.
            if missing_file_is_deleted
                && file.get("file_access").and_then(Value::as_str) == Some(FILE_NOT_FOUND_ACCESS)
            {
                Some(UnresolvedFileReason::Deleted)
            } else {
                Some(UnresolvedFileReason::MetadataMissing)
            }
        } else {
            None
        };
        if let Some(reason) = reason {
            let input = UnresolvedFileInput {
                slack_file_id: id.to_owned(),
                name,
                mime_type,
                size,
                reason,
                lineage: AttachmentLineage {
                    source_file_sha256: sha.to_owned(),
                    record_index: record_index as u64,
                    attachment_index: attachment_index as u64,
                    parser_revision: revision.to_owned(),
                },
            };
            input
                .validate()
                .map_err(|_| HoldReason::InvalidFileMetadata)?;
            unresolved.push(input);
            continue;
        }
        result.push(FileInput {
            slack_file_id: id.to_owned(),
            name: name.ok_or(HoldReason::InvalidFileMetadata)?,
            mime_type,
            size,
        });
    }
    Ok((result, unresolved))
}

/// The attachments the parser would store with their metadata for one message
/// record.  Empty when the record's attachments cannot be read.
pub(crate) fn record_files(record: &Value) -> Vec<FileInput> {
    let singular = record
        .get("file")
        .map(|file| Value::Array(vec![file.clone()]));
    parse_files(
        record.get("files").or(singular.as_ref()),
        &"0".repeat(64),
        0,
        PUBLIC_COLLECTOR_PARSER_REVISION,
        true,
    )
    .map(|(files, _)| files)
    .unwrap_or_default()
}

fn coverage_ts(record: &Value) -> Option<&str> {
    if let Some(value) = record.get("deleted_ts").and_then(Value::as_str) {
        return Some(value);
    }
    if let Some(value) = record.get("ts").and_then(Value::as_str) {
        return Some(value);
    }
    record
        .get("message")
        .and_then(Value::as_object)
        .and_then(|message| message.get("ts"))
        .and_then(Value::as_str)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn history_thread_parents_lists_only_messages_slack_marks_as_threaded() {
        let page = br#"{"ok":true,"messages":[
          {"type":"message","user":"U_SYN","text":"plain","ts":"1700000000.000001"},
          {"type":"message","user":"U_SYN","text":"parent","ts":"1700000000.000002","thread_ts":"1700000000.000002","reply_count":3,"latest_reply":"1700000000.000009"},
          {"type":"message","user":"U_SYN","text":"emptied","ts":"1700000000.000003","thread_ts":"1700000000.000003","reply_count":0},
          {"type":"message","user":"U_SYN","text":"count only","ts":"1700000000.000004","reply_count":1},
          {"type":"message","user":"U_SYN","text":"broadcast","ts":"1700000000.000005","thread_ts":"1700000000.000002","subtype":"thread_broadcast"},
          {"type":"message","user":"U_SYN","text":"zero","ts":"1700000000.000006","reply_count":0,"latest_reply":null}
        ]}"#;
        let parents = history_thread_parents(page).unwrap();
        assert_eq!(
            parents.into_iter().collect::<Vec<_>>(),
            [
                "1700000000.000002",
                "1700000000.000003",
                "1700000000.000004"
            ]
        );
        assert!(history_thread_parents(br#"{"ok":true}"#).is_none());
        assert!(history_thread_parents(b"not json").is_none());
        assert_eq!(history_thread_parents(b"[]").unwrap().len(), 0);
    }

    #[test]
    fn history_thread_activity_reports_reply_count_and_latest_reply() {
        let page = br#"[
          {"type":"message","user":"U_SYN","text":"plain","ts":"1700000000.000001"},
          {"type":"message","user":"U_SYN","text":"parent","ts":"1700000000.000002","thread_ts":"1700000000.000002","reply_count":3,"latest_reply":"1700000000.000009"},
          {"type":"message","user":"U_SYN","text":"broadcast","ts":"1700000000.000003","thread_ts":"1700000000.000002","subtype":"thread_broadcast"}
        ]"#;
        assert_eq!(
            history_thread_activity(page).unwrap(),
            vec![ThreadActivity {
                ts: "1700000000.000002".to_owned(),
                reply_count: 3,
                latest_reply: Some("1700000000.000009".to_owned()),
            }]
        );
        assert!(history_thread_activity(br#"{"ok":true}"#).is_none());
        assert!(history_thread_activity(b"not json").is_none());
    }

    #[test]
    fn page_reactions_reads_each_message_and_skips_what_it_cannot_read() {
        let page = br#"{"ok":true,"messages":[
            {"ts":"1700000000.000001","reactions":[
                {"name":"+1","count":3,"users":["U1","U2"]},
                {"name":"synthetic::skin-tone-2","count":1,"users":["U1"]}]},
            {"ts":"1700000000.000002"},
            {"ts":"1700000000.000003","reactions":"broken"},
            {"ts":"1700000000.000004","reactions":[{"name":"a","count":0,"users":[]}]},
            {"ts":"1700000000.000005","reactions":[{"name":"a","count":1,"users":["U1"]},{"name":"a","count":1,"users":["U2"]}]},
            {"ts":"1700000000.000006","subtype":"tombstone"},
            {"ts":"bad","reactions":[]}
        ]}"#;
        let messages = page_reactions(page);
        assert_eq!(
            messages.iter().map(|m| m.ts.as_str()).collect::<Vec<_>>(),
            ["1700000000.000001", "1700000000.000002"]
        );
        assert_eq!(
            messages[0].reactions,
            [
                Reaction {
                    name: "+1".to_owned(),
                    count: 3,
                    users: vec!["U1".to_owned(), "U2".to_owned()],
                },
                Reaction {
                    name: "synthetic::skin-tone-2".to_owned(),
                    count: 1,
                    users: vec!["U1".to_owned()],
                },
            ]
        );
        assert!(messages[1].reactions.is_empty());
        assert!(page_reactions(b"not json").is_empty());
    }

    fn attachment_batch(files: Value) -> ImportBatch {
        let input = serde_json::to_vec(&serde_json::json!([
            {"user":"U_SYN", "text":"SYNTHETIC_BODY_NOT_AUDIT", "ts":"1700000000.000001", "files":files}
        ])).unwrap();
        ImportParser::default()
            .parse(
                &input,
                &mapping(),
                SourceKind::Import,
                provenance(SourceKind::Import),
            )
            .unwrap()
    }

    #[test]
    fn sparse_mixed_refs_keep_exact_lineage_and_metadata_only_audit() {
        let batch = attachment_batch(serde_json::json!([
            {"id":"F_COMPLETE", "name":"safe.txt"},
            {"id":"F_SPARSE", "title":"NOT_A_NAME", "url_private":"https://invalid.example"},
            {"id":"F_NULL", "name":null, "mimetype":null, "size":null}
        ]));
        assert_eq!(batch.events.len(), 1);
        assert!(batch.held.is_empty());
        assert!(!batch.report.coverage.complete);
        let Change::Upsert {
            files,
            unresolved_files,
            ..
        } = &batch.events[0].change
        else {
            panic!()
        };
        assert_eq!(files.len(), 1);
        assert_eq!(unresolved_files.len(), 2);
        for (index, file) in unresolved_files.iter().enumerate() {
            assert_eq!(file.name, None);
            assert_eq!(file.reason, UnresolvedFileReason::MetadataMissing);
            assert_eq!(
                file.lineage.source_file_sha256,
                batch.report.source_file_sha256
            );
            assert_eq!(file.lineage.record_index, 0);
            assert_eq!(file.lineage.attachment_index, index as u64 + 1);
            assert_eq!(file.lineage.parser_revision, DEFAULT_PARSER_REVISION);
        }
        let metadata = batch.metadata(&mapping()).unwrap();
        assert_eq!(metadata.records_with_unresolved_attachments, 1);
        assert_eq!(metadata.attachments_unresolved, 2);
        let encoded = serde_json::to_string(&metadata).unwrap();
        for marker in [
            "SYNTHETIC_BODY_NOT_AUDIT",
            "safe.txt",
            "NOT_A_NAME",
            "https://",
        ] {
            assert!(!encoded.contains(marker));
        }
        let mut tampered = metadata.clone();
        tampered.attachments_unresolved = 0;
        assert!(tampered.validate().is_err());
        let mut tampered = metadata.clone();
        tampered.unresolved_attachments[0].event_id = "wrong".to_owned();
        assert!(tampered.validate().is_err());
        let mut tampered = metadata.clone();
        tampered.unresolved_attachments[0].record_index = 1;
        assert!(tampered.validate().is_err());
        let mut tampered = metadata.clone();
        tampered.complete = true;
        tampered.partial = false;
        assert!(tampered.validate().is_err());
        let mut tampered = batch;
        tampered.report.coverage.records_with_unresolved_attachments = 0;
        assert!(tampered.metadata(&mapping()).is_err());
    }

    #[test]
    fn metadata_associates_original_positions_without_assuming_native_id_format() {
        let bytes = serde_json::to_vec(&serde_json::json!([
            {"type":"unsupported"},
            {"user":"U_SYN", "text":"synthetic", "ts":"1700000000.000001", "files":[{"id":"F_SYN"}]}
        ]))
        .unwrap();
        let mut batch = ImportParser::default()
            .parse(
                &bytes,
                &mapping(),
                SourceKind::Import,
                provenance(SourceKind::Import),
            )
            .unwrap();
        assert_eq!(batch.held[0].record_index, 0);
        // Explicit legacy conversion has a separately derived, stable ID;
        // its normalized batch still has exact parser-input coordinates.
        batch.events[0].event_id = "legacy:synthetic:00000000000000000001".to_owned();
        batch.report.event_ids[0] = batch.events[0].event_id.clone();
        let metadata = batch.metadata(&mapping()).unwrap();
        assert_eq!(metadata.unresolved_attachments[0].record_index, 1);
        let Change::Upsert {
            unresolved_files, ..
        } = &mut batch.events[0].change
        else {
            panic!()
        };
        unresolved_files[0].lineage.record_index = 0;
        assert!(batch.metadata(&mapping()).is_err());
    }

    #[test]
    fn supplied_metadata_is_strict_even_when_unavailable() {
        for (key, values) in [
            (
                "name",
                vec![
                    serde_json::json!(42),
                    serde_json::json!(""),
                    serde_json::json!("../x"),
                ],
            ),
            (
                "mimetype",
                vec![serde_json::json!(42), serde_json::json!("")],
            ),
            (
                "size",
                vec![
                    serde_json::json!(-1),
                    serde_json::json!(1.5),
                    serde_json::json!("1"),
                ],
            ),
            (
                "is_deleted",
                vec![Value::Null, serde_json::json!(1), serde_json::json!("true")],
            ),
        ] {
            for value in values {
                let mut file = serde_json::json!({"id":"F_SYN", "is_tombstoned":true});
                file[key] = value;
                let batch = attachment_batch(serde_json::json!([file]));
                assert!(batch.events.is_empty());
                assert_eq!(batch.held[0].reason, HoldReason::InvalidFileMetadata);
            }
        }
        for key in ["name", "mimetype", "size"] {
            let mut file = serde_json::json!({"id":"F_SYN"});
            file[key] = Value::Null;
            assert_eq!(attachment_batch(serde_json::json!([file])).events.len(), 1);
        }
        assert!(
            attachment_batch(serde_json::json!([{"name":null}]))
                .events
                .is_empty()
        );
        assert!(
            attachment_batch(
                serde_json::json!([{"id":"F_SYN"}, {"id":"F_SYN", "name":"safe.txt"}])
            )
            .events
            .is_empty()
        );
    }

    #[test]
    fn availability_priority_and_unknown_modes_do_not_infer() {
        for (fields, reason) in [
            (
                serde_json::json!({"mode":"tombstone", "is_deleted":true}),
                UnresolvedFileReason::Tombstoned,
            ),
            (
                serde_json::json!({"is_deleted":true, "is_hidden_by_limit":true}),
                UnresolvedFileReason::Deleted,
            ),
            (
                serde_json::json!({"is_hidden_by_limit":true, "mode":"file_access"}),
                UnresolvedFileReason::HiddenByLimit,
            ),
            (
                serde_json::json!({"file_access":"check_file_info"}),
                UnresolvedFileReason::AccessLimited,
            ),
        ] {
            let mut file = fields;
            file["id"] = serde_json::json!("F_SYN");
            file["name"] = serde_json::json!("safe.txt");
            let batch = attachment_batch(serde_json::json!([file]));
            let Change::Upsert {
                unresolved_files, ..
            } = &batch.events[0].change
            else {
                panic!()
            };
            assert_eq!(unresolved_files[0].reason, reason);
        }
        assert!(
            attachment_batch(
                serde_json::json!([{"id":"F_SYN", "name":"safe.txt", "mode":"future_mode"}])
            )
            .report
            .coverage
            .complete
        );
    }

    const WORKSPACE: &str = "11111111-1111-4111-8111-111111111111";
    const CHANNEL: &str = "22222222-2222-4222-8222-222222222222";

    fn mapping() -> ImportMapping {
        ImportMapping::single(
            Uuid::parse_str(WORKSPACE).unwrap(),
            Uuid::parse_str(CHANNEL).unwrap(),
            "T_SYN_IMPORT",
            "C_SYN_IMPORT",
        )
        .unwrap()
    }

    fn provenance(kind: SourceKind) -> ImportProvenance {
        ImportProvenance::new("synthetic/day.json", "2026-09-21T00:00:00Z", kind).unwrap()
    }

    #[test]
    fn parses_daily_messages_without_float_conversion_and_normalizes_parent_thread() {
        let input = br#"[
          {"type":"message","user":"U_SYN","text":"parent","ts":"1700000000.000001","thread_ts":"1700000000.000001"},
          {"type":"message","user":"U_SYN","text":"reply","ts":"1700000000.000002","thread_ts":"1700000000.000001"},
          {"type":"message","subtype":"bot_message","bot_id":"B_SYN","text":"bot","ts":"1700000000.000003","files":[{"id":"F_SYN","name":"report.txt","mimetype":"text/plain","size":3}]}
        ]"#;
        let batch = ImportParser::default()
            .parse_daily_messages(
                input,
                &mapping(),
                SourceKind::Import,
                provenance(SourceKind::Import),
            )
            .unwrap();
        assert_eq!(batch.events.len(), 3);
        assert_eq!(batch.events[0].source.ts.as_str(), "1700000000.000001");
        match &batch.events[0].change {
            Change::Upsert { thread_ts, .. } => assert!(thread_ts.is_none()),
            Change::Delete => panic!("parent is an upsert"),
        }
        match &batch.events[2].change {
            Change::Upsert {
                author_id, files, ..
            } => {
                assert_eq!(author_id, "B_SYN");
                assert_eq!(files[0].slack_file_id, "F_SYN");
            }
            Change::Delete => panic!("bot is an upsert"),
        }
        assert_eq!(batch.report.coverage.records_seen, 3);
        assert_eq!(batch.report.coverage.events_emitted, 3);
        assert!(batch.report.coverage.complete);
        assert!(batch.report.source_file_sha256.len() == 64);
    }

    #[test]
    fn accepts_validated_slack_history_envelope_and_rejects_false_ok() {
        let input = br#"{"ok":true,"messages":[{"type":"message","user":"U_SYN","text":"enveloped","ts":"1700000000.000001"}]}"#;
        let parser = ImportParser::default();
        assert_eq!(parser.record_count(input).unwrap(), 1);
        let batch = parser
            .parse_daily_messages(
                input,
                &mapping(),
                SourceKind::History,
                provenance(SourceKind::History),
            )
            .unwrap();
        assert_eq!(batch.events.len(), 1);
        assert!(batch.report.coverage.complete);

        let false_ok = br#"{"ok":false,"messages":[]}"#;
        assert_eq!(
            parser.record_count(false_ok).unwrap_err(),
            ArchiveError::InvalidInput("slack_response_not_ok")
        );
        assert_eq!(
            parser
                .parse_daily_messages(
                    false_ok,
                    &mapping(),
                    SourceKind::History,
                    provenance(SourceKind::History),
                )
                .unwrap_err(),
            ArchiveError::InvalidInput("slack_response_not_ok")
        );
        let false_ok_without_messages = br#"{"ok":false,"error":"synthetic_error"}"#;
        assert_eq!(
            parser.record_count(false_ok_without_messages).unwrap_err(),
            ArchiveError::InvalidInput("slack_response_not_ok")
        );
        assert_eq!(
            parser
                .parse_daily_messages(
                    false_ok_without_messages,
                    &mapping(),
                    SourceKind::History,
                    provenance(SourceKind::History),
                )
                .unwrap_err(),
            ArchiveError::InvalidInput("slack_response_not_ok")
        );
    }

    #[test]
    fn changed_uses_nested_message_edit_timestamp_and_delete_uses_deleted_ts() {
        let changed = br#"{"type":"message","subtype":"message_changed","channel":"C_SYN_IMPORT","message":{"user":"U_SYN","text":"edited","ts":"1700000000.000001","edited":{"ts":"1700000001.000001"}}}"#;
        let batch = ImportParser::default()
            .parse_event(changed, &mapping(), provenance(SourceKind::Event))
            .unwrap();
        assert_eq!(batch.events[0].source_version.as_str(), "1700000001.000001");

        let deleted = br#"{"type":"message","subtype":"message_deleted","channel":"C_SYN_IMPORT","deleted_ts":"1700000000.000001","event_ts":"1900000000.000001"}"#;
        let batch = ImportParser::default()
            .parse_event(deleted, &mapping(), provenance(SourceKind::Event))
            .unwrap();
        assert_eq!(batch.events[0].source_version.as_str(), "1700000000.000001");
    }

    #[test]
    fn invalid_records_are_held_with_fixed_reason_counts_without_body() {
        let input = br#"[
          {"type":"message","subtype":"future_subtype","user":"U","text":"secret synthetic text","ts":"1700000000.000001"},
          {"type":"message","text":"missing user","ts":"1700000000.000002"},
          {"type":"message","user":"U","text":"numeric ts","ts":1700000000.1},
          {"type":"message","user":"U","text":"wrong channel","ts":"1700000000.000004","channel":"C_OTHER"}
        ]"#;
        let batch = ImportParser::default()
            .parse_daily_messages(
                input,
                &mapping(),
                SourceKind::History,
                provenance(SourceKind::History),
            )
            .unwrap();
        assert!(batch.events.is_empty());
        assert_eq!(batch.held.len(), 4);
        assert_eq!(batch.report.held_by_reason[&HoldReason::UnknownSubtype], 1);
        assert_eq!(
            batch.report.held_by_reason[&HoldReason::MissingIdentifier],
            1
        );
        assert_eq!(
            batch.report.held_by_reason[&HoldReason::InvalidTimestamp],
            1
        );
        assert_eq!(
            batch.report.held_by_reason[&HoldReason::DisallowedChannel],
            1
        );
        assert!(!batch.report.coverage.complete);
        let serialized = serde_json::to_string(&batch.report).unwrap();
        assert!(!serialized.contains("secret synthetic text"));
    }

    #[test]
    fn import_observation_time_does_not_become_source_version() {
        let input = br#"[{"user":"U_SYN","text":"original","ts":"1700000000.000001"}]"#;
        let batch = ImportParser::default()
            .parse_daily_messages(
                input,
                &mapping(),
                SourceKind::Import,
                provenance(SourceKind::Import),
            )
            .unwrap();
        assert_eq!(batch.events[0].source_version.as_str(), "1700000000.000001");
    }

    #[test]
    fn mapping_requires_explicit_allowlist_and_never_uses_channel_name() {
        let result = ImportMapping::new(
            Uuid::parse_str(WORKSPACE).unwrap(),
            Uuid::parse_str(CHANNEL).unwrap(),
            "T_SYN_IMPORT",
            "C_SYN_IMPORT",
            vec!["synthetic-name".to_owned()],
        );
        assert_eq!(
            result.unwrap_err(),
            ArchiveError::InvalidInput("channel_not_allowlisted")
        );
    }

    #[test]
    fn checked_in_daily_fixture_is_synthetic_and_parseable() {
        let input = include_bytes!("../../../tests/fixtures/import/daily_messages.json");
        let batch = ImportParser::default()
            .parse_daily_messages(
                input,
                &mapping(),
                SourceKind::Import,
                provenance(SourceKind::Import),
            )
            .unwrap();
        assert_eq!(batch.events.len(), 3);
        assert_eq!(batch.report.coverage.records_seen, 3);
    }
}
