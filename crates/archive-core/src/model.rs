use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use uuid::Uuid;

use crate::{ArchiveError, SlackTs};

pub const MAX_IDENTIFIER_CHARS: usize = 256;
pub const MAX_TEXT_CHARS: usize = 1_000_000;
pub const MAX_QUERY_CHARS: usize = 2_000;
pub const MAX_PAGE_LIMIT: u32 = 200;
pub const MAX_SEARCH_LIMIT: u32 = 100;
pub const MAX_INGEST_PAGE_EVENTS: usize = 1_000;

fn has_forbidden_control_character(value: &str) -> bool {
    value.chars().any(|character| {
        character == '\0'
            || (character.is_control()
                && character != '\n'
                && character != '\r'
                && character != '\t')
    })
}

/// Trim an opaque identity while rejecting control characters and overlong
/// values.  IDs are never lower-cased: Slack IDs are case-sensitive identity
/// material even when a particular deployment currently uses uppercase IDs.
pub fn normalize_identifier(value: &str) -> Result<String, ArchiveError> {
    let value = value.trim();
    if value.is_empty() {
        return Err(ArchiveError::InvalidInput("empty_identifier"));
    }
    if value.chars().count() > MAX_IDENTIFIER_CHARS {
        return Err(ArchiveError::InvalidInput("identifier_too_long"));
    }
    if has_forbidden_control_character(value) || value.chars().any(char::is_whitespace) {
        return Err(ArchiveError::InvalidInput("invalid_identifier"));
    }
    Ok(value.to_owned())
}

pub fn normalize_slack_id(value: &str) -> Result<String, ArchiveError> {
    normalize_identifier(value)
}

/// Normalize message text at the domain boundary.  Slack's CRLF and CR line
/// endings become LF, while all other content is preserved.  This helper does
/// not interpret Markdown or HTML.
pub fn normalize_message_text(value: &str) -> Result<String, ArchiveError> {
    if value.chars().count() > MAX_TEXT_CHARS || has_forbidden_control_character(value) {
        return Err(ArchiveError::InvalidInput("invalid_message_text"));
    }
    let mut normalized = String::with_capacity(value.len());
    let mut characters = value.chars().peekable();
    while let Some(character) = characters.next() {
        if character == '\r' {
            if characters.peek() == Some(&'\n') {
                characters.next();
            }
            normalized.push('\n');
        } else {
            normalized.push(character);
        }
    }
    Ok(normalized)
}

pub fn normalize_text(value: &str) -> Result<String, ArchiveError> {
    normalize_message_text(value)
}

pub fn normalize_display_name(value: &str) -> Result<String, ArchiveError> {
    let value = value.trim();
    if value.is_empty()
        || value.chars().count() > MAX_IDENTIFIER_CHARS
        || has_forbidden_control_character(value)
    {
        return Err(ArchiveError::InvalidInput("invalid_display_name"));
    }
    Ok(value.to_owned())
}

pub fn normalize_file_name(value: &str) -> Result<String, ArchiveError> {
    let value = value.trim();
    if value.is_empty()
        || value.chars().count() > MAX_IDENTIFIER_CHARS
        || has_forbidden_control_character(value)
        || value == "."
        || value == ".."
        || value.contains('/')
        || value.contains('\\')
    {
        return Err(ArchiveError::InvalidInput("invalid_file_name"));
    }
    Ok(value.to_owned())
}

pub fn normalize_mime_type(value: &str) -> Result<String, ArchiveError> {
    let value = value.trim();
    if value.is_empty()
        || value.chars().count() > MAX_IDENTIFIER_CHARS
        || has_forbidden_control_character(value)
    {
        return Err(ArchiveError::InvalidInput("invalid_mime_type"));
    }
    Ok(value.to_ascii_lowercase())
}

fn validate_opaque_identifier(value: &str) -> Result<(), ArchiveError> {
    if normalize_identifier(value)? != value {
        return Err(ArchiveError::InvalidInput("invalid_identifier"));
    }
    Ok(())
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AuthContext {
    pub principal_id: Uuid,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SourceKind {
    Event,
    History,
    Import,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct SourceKey {
    pub team_id: String,
    pub channel_id: String,
    pub ts: SlackTs,
}

impl SourceKey {
    pub fn validate(&self) -> Result<(), ArchiveError> {
        validate_opaque_identifier(&self.team_id)?;
        validate_opaque_identifier(&self.channel_id)?;
        Ok(())
    }
}

/// A stored message as a re-read compares it: its version and the
/// attachments linked to it.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct StoredMessage {
    pub version_micros: i64,
    pub files: Vec<FileInput>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct FileInput {
    pub slack_file_id: String,
    pub name: String,
    pub mime_type: Option<String>,
    pub size: Option<i64>,
}

impl FileInput {
    pub fn validate(&self) -> Result<(), ArchiveError> {
        validate_opaque_identifier(&self.slack_file_id)?;
        if normalize_file_name(&self.name)? != self.name {
            return Err(ArchiveError::InvalidInput("invalid_file_name"));
        }
        if let Some(mime_type) = &self.mime_type {
            normalize_mime_type(mime_type)?;
        }
        if self.size.is_some_and(|size| size < 0) {
            return Err(ArchiveError::InvalidInput("negative_file_size"));
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct AttachmentLineage {
    pub source_file_sha256: String,
    pub record_index: u64,
    pub attachment_index: u64,
    pub parser_revision: String,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum UnresolvedFileReason {
    MetadataMissing,
    Tombstoned,
    Deleted,
    AccessLimited,
    HiddenByLimit,
}

impl UnresolvedFileReason {
    pub const fn code(self) -> &'static str {
        match self {
            Self::MetadataMissing => "metadata_missing",
            Self::Tombstoned => "tombstoned",
            Self::Deleted => "deleted",
            Self::AccessLimited => "access_limited",
            Self::HiddenByLimit => "hidden_by_limit",
        }
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct UnresolvedFileInput {
    pub slack_file_id: String,
    pub name: Option<String>,
    pub mime_type: Option<String>,
    pub size: Option<i64>,
    pub reason: UnresolvedFileReason,
    pub lineage: AttachmentLineage,
}

impl UnresolvedFileInput {
    pub fn validate(&self) -> Result<(), ArchiveError> {
        validate_opaque_identifier(&self.slack_file_id)?;
        if let Some(name) = &self.name
            && normalize_file_name(name)? != *name
        {
            return Err(ArchiveError::InvalidInput("invalid_file_name"));
        }
        if let Some(mime_type) = &self.mime_type {
            normalize_mime_type(mime_type)?;
        }
        if self.size.is_some_and(|size| size < 0) {
            return Err(ArchiveError::InvalidInput("negative_file_size"));
        }
        let lineage = &self.lineage;
        if lineage.source_file_sha256.len() != 64
            || !lineage
                .source_file_sha256
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
            || lineage.attachment_index >= 256
            || lineage.parser_revision.is_empty()
            || lineage.parser_revision.len() > 128
            || lineage.parser_revision.chars().any(char::is_control)
        {
            return Err(ArchiveError::InvalidInput("invalid_attachment_lineage"));
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Change {
    Upsert {
        text: String,
        author_id: String,
        #[serde(default)]
        thread_ts: Option<SlackTs>,
        #[serde(default)]
        subtype: Option<String>,
        #[serde(default)]
        files: Vec<FileInput>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        unresolved_files: Vec<UnresolvedFileInput>,
    },
    Delete,
}

impl Change {
    pub fn validate(&self) -> Result<(), ArchiveError> {
        match self {
            Self::Upsert {
                text,
                author_id,
                thread_ts: _,
                subtype,
                files,
                unresolved_files,
            } => {
                normalize_message_text(text)?;
                validate_opaque_identifier(author_id)?;
                if let Some(subtype) = subtype {
                    validate_opaque_identifier(subtype)?;
                }
                if files.len() + unresolved_files.len() > 256 {
                    return Err(ArchiveError::InvalidInput("too_many_files"));
                }
                for file in files {
                    file.validate()?;
                }
                let mut ids = std::collections::BTreeSet::new();
                for id in files
                    .iter()
                    .map(|f| &f.slack_file_id)
                    .chain(unresolved_files.iter().map(|f| &f.slack_file_id))
                {
                    if !ids.insert(id) {
                        return Err(ArchiveError::InvalidInput("duplicate_file_id"));
                    }
                }
                let mut coordinates = std::collections::BTreeSet::new();
                let mut source_row = None;
                for file in unresolved_files {
                    file.validate()?;
                    let row = (
                        &file.lineage.source_file_sha256,
                        file.lineage.record_index,
                        &file.lineage.parser_revision,
                    );
                    if source_row.is_some_and(|previous| previous != row) {
                        return Err(ArchiveError::InvalidInput("invalid_attachment_lineage"));
                    }
                    source_row = Some(row);
                    if file.lineage.attachment_index
                        >= (files.len() + unresolved_files.len()) as u64
                        || !coordinates.insert(file.lineage.attachment_index)
                    {
                        return Err(ArchiveError::InvalidInput("invalid_attachment_lineage"));
                    }
                }
            }
            Self::Delete => {}
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct IngestEvent {
    pub workspace_id: Uuid,
    pub event_id: String,
    pub source: SourceKey,
    pub source_kind: SourceKind,
    pub source_version: SlackTs,
    pub change: Change,
}

impl IngestEvent {
    pub fn validate(&self) -> Result<(), ArchiveError> {
        if self.workspace_id.is_nil() {
            return Err(ArchiveError::InvalidInput("nil_workspace_id"));
        }
        validate_opaque_identifier(&self.event_id)?;
        self.source.validate()?;
        self.change.validate()?;
        if let Change::Upsert {
            thread_ts: Some(thread_ts),
            ..
        } = &self.change
        {
            // A thread timestamp is itself a source timestamp.  Parsing is
            // performed by serde/SlackTs, and checking non-negative integer
            // microseconds here keeps this validation explicit for callers
            // constructing values directly.
            if thread_ts.micros() < 0 {
                return Err(ArchiveError::InvalidInput("invalid_thread_timestamp"));
            }
        }
        Ok(())
    }

    /// A stable SHA-256 digest for idempotency and audit metadata.  The digest
    /// contains only the typed event and never accesses external data.
    pub fn stable_hash(&self) -> String {
        let encoded = serde_json::to_vec(self).expect("domain event serialization is infallible");
        hex::encode(Sha256::digest(encoded))
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct IngestPage {
    pub workspace_id: Uuid,
    pub channel_id: Uuid,
    pub checkpoint_key: String,
    pub next_cursor: Option<String>,
    pub events: Vec<IngestEvent>,
}

impl IngestPage {
    pub fn validate(&self) -> Result<(), ArchiveError> {
        if self.workspace_id.is_nil() || self.channel_id.is_nil() {
            return Err(ArchiveError::InvalidInput("nil_page_identity"));
        }
        validate_opaque_identifier(&self.checkpoint_key)?;
        if self.events.len() > MAX_INGEST_PAGE_EVENTS {
            return Err(ArchiveError::InvalidInput("ingest_page_too_large"));
        }
        if let Some(cursor) = &self.next_cursor
            && (cursor.is_empty()
                || cursor.chars().count() > 4_096
                || has_forbidden_control_character(cursor))
        {
            return Err(ArchiveError::InvalidInput("invalid_cursor"));
        }
        for event in &self.events {
            event.validate()?;
            if event.workspace_id != self.workspace_id {
                return Err(ArchiveError::InvalidInput("workspace_mismatch"));
            }
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ApplyOutcome {
    Applied,
    Duplicate,
    Stale,
    Tombstoned,
    Uncertain,
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct IngestReport {
    pub applied: u64,
    pub duplicate: u64,
    pub stale: u64,
    pub tombstoned: u64,
    pub uncertain: u64,
}

impl IngestReport {
    pub fn record(&mut self, outcome: ApplyOutcome) {
        match outcome {
            ApplyOutcome::Applied => self.applied += 1,
            ApplyOutcome::Duplicate => self.duplicate += 1,
            ApplyOutcome::Stale => self.stale += 1,
            ApplyOutcome::Tombstoned => self.tombstoned += 1,
            ApplyOutcome::Uncertain => self.uncertain += 1,
        }
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Principal {
    pub id: Uuid,
    pub display_name: String,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Channel {
    pub id: Uuid,
    pub workspace_id: Uuid,
    pub slack_channel_id: String,
    pub name: String,
    pub kind: String,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct MessageSource {
    pub team_id: String,
    pub channel_id: String,
    pub ts: String,
    pub thread_ts: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct MessageBody {
    pub text: String,
    pub format: String,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Author {
    pub slack_user_id: String,
    pub display_name: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ThreadInfo {
    pub parent_missing: bool,
    pub stored_reply_count: i64,
}

/// Largest stored image that is returned for display on screen.
pub const INLINE_IMAGE_MAX_BYTES: u64 = 8 * 1024 * 1024;

/// How the content of an attachment can be returned.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum FileDelivery {
    /// No stored content.
    #[default]
    None,
    /// A small stored image that the screen may display.
    Inline,
    /// Download only.
    Download,
}

impl FileDelivery {
    /// Content is shown on screen only when the stored bytes are a PNG, JPEG,
    /// GIF or WebP, Slack also reported an image type, and it is small. The
    /// kind comes from the stored bytes, never from the reported type.
    pub fn for_stored(content_kind: &str, mime_type: Option<&str>, content_bytes: u64) -> Self {
        let image_bytes = matches!(content_kind, "png" | "jpeg" | "gif" | "webp");
        let image_type =
            mime_type.is_some_and(|value| value.trim().to_ascii_lowercase().starts_with("image/"));
        if image_bytes && image_type && content_bytes <= INLINE_IMAGE_MAX_BYTES {
            Self::Inline
        } else {
            Self::Download
        }
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct FileMetadata {
    pub id: Uuid,
    pub name: String,
    pub mime_type: Option<String>,
    pub size: Option<i64>,
    pub state: String,
    #[serde(default)]
    pub delivery: FileDelivery,
    /// Why Slack content could not be stored, for a `failed` file.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unavailable_reason: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct UnresolvedFileMetadata {
    pub id: Uuid,
    pub slack_file_id: String,
    pub name: Option<String>,
    pub mime_type: Option<String>,
    pub size: Option<i64>,
    pub reason: UnresolvedFileReason,
    /// A stored label for a reference the reason does not explain:
    /// `free_plan_hidden` or `quarantined`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub availability: Option<String>,
}

/// One emoji on a message. `users` can list fewer people than `count`.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Reaction {
    /// Slack's emoji name without colons, such as `+1` or `ok::skin-tone-2`.
    pub name: String,
    pub count: u32,
    pub users: Vec<String>,
}

/// Every reaction Slack showed on one message when a page was read. An empty
/// list means the message had none.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct MessageReactions {
    pub ts: String,
    pub reactions: Vec<Reaction>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Message {
    pub id: Uuid,
    pub workspace_id: Uuid,
    pub channel_id: Uuid,
    pub source: MessageSource,
    pub author: Author,
    pub body: MessageBody,
    pub thread: ThreadInfo,
    pub files: Vec<FileMetadata>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unresolved_files: Vec<UnresolvedFileMetadata>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reactions: Vec<Reaction>,
    pub state: String,
    pub content_version: String,
}

fn default_page_limit() -> u32 {
    50
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct PageRequest {
    #[serde(default = "default_page_limit")]
    pub limit: u32,
    #[serde(default)]
    pub cursor: Option<String>,
}

impl Default for PageRequest {
    fn default() -> Self {
        Self {
            limit: default_page_limit(),
            cursor: None,
        }
    }
}

impl PageRequest {
    pub fn validate(&self) -> Result<(), ArchiveError> {
        if !(1..=MAX_PAGE_LIMIT).contains(&self.limit) {
            return Err(ArchiveError::InvalidInput("invalid_page_limit"));
        }
        if let Some(cursor) = &self.cursor
            && (cursor.is_empty()
                || cursor.chars().count() > 4_096
                || has_forbidden_control_character(cursor))
        {
            return Err(ArchiveError::InvalidInput("invalid_cursor"));
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Page<T> {
    pub items: Vec<T>,
    pub next_cursor: Option<String>,
}

/// Slack user ID to display name, for the mentions in one response. Only IDs
/// that appear in that response's messages are present.
pub type UserNames = BTreeMap<String, String>;

/// Timeline page plus the names of users mentioned or posting in it.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct MessagePage {
    pub items: Vec<Message>,
    pub next_cursor: Option<String>,
    #[serde(default)]
    pub user_names: UserNames,
    #[serde(default)]
    pub user_names_truncated: bool,
    /// Present only for `MessageWindow::OlderThanRecentBoundary`: the exact
    /// boundary applied by the server, in the canonical UTC microsecond form.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cutoff: Option<String>,
}

/// Time window applied to the top-level timeline. `All` keeps the original,
/// unfiltered behaviour used by existing clients.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MessageWindow {
    All,
    /// Messages created strictly before `recent_boundary(now)`, newest first.
    OlderThanRecentBoundary,
    /// Messages created at or after the given instant, oldest first.
    CreatedFrom(DateTime<Utc>),
}

/// Age in days that separates older history from the recent window.
pub const RECENT_BOUNDARY_DAYS: i64 = 90;

/// The server-clock boundary `now - 90 days`, truncated to microseconds. The
/// truncated value is the one returned to clients and used in SQL, so the
/// two sides can never disagree about which side of the boundary a message is.
pub fn recent_boundary(now: DateTime<Utc>) -> DateTime<Utc> {
    let boundary = now - chrono::Duration::days(RECENT_BOUNDARY_DAYS);
    DateTime::from_timestamp_micros(boundary.timestamp_micros()).unwrap_or(boundary)
}

/// Canonical form used for API boundary values, e.g. `2026-07-14T10:00:00.000001Z`.
pub fn format_utc_micros(value: DateTime<Utc>) -> String {
    value.format("%Y-%m-%dT%H:%M:%S%.6fZ").to_string()
}

/// Accepts only the canonical form produced by `format_utc_micros`, for years
/// 2000 through 2100. Other offsets, precisions and separators are rejected.
pub fn parse_utc_micros(value: &str) -> Option<DateTime<Utc>> {
    use chrono::Datelike;
    if value.len() != 27 {
        return None;
    }
    let parsed = chrono::NaiveDateTime::parse_from_str(value, "%Y-%m-%dT%H:%M:%S%.6fZ")
        .ok()?
        .and_utc();
    if !(2000..=2100).contains(&parsed.year()) || format_utc_micros(parsed) != value {
        return None;
    }
    Some(parsed)
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ThreadResponse {
    pub parent: Option<Message>,
    pub parent_missing: bool,
    pub replies: Page<Message>,
    #[serde(default)]
    pub user_names: UserNames,
    #[serde(default)]
    pub user_names_truncated: bool,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SearchMode {
    #[default]
    Literal,
    Semantic,
    Hybrid,
}

fn default_search_limit() -> u32 {
    20
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct SearchRequest {
    pub query: String,
    #[serde(default)]
    pub mode: SearchMode,
    #[serde(default)]
    pub channel_ids: Vec<Uuid>,
    #[serde(default)]
    pub sender_ids: Vec<String>,
    #[serde(default)]
    pub from: Option<DateTime<Utc>>,
    #[serde(default)]
    pub to: Option<DateTime<Utc>>,
    #[serde(default = "default_search_limit")]
    pub limit: u32,
    #[serde(default)]
    pub cursor: Option<String>,
}

impl Default for SearchRequest {
    fn default() -> Self {
        Self {
            query: String::new(),
            mode: SearchMode::Literal,
            channel_ids: Vec::new(),
            sender_ids: Vec::new(),
            from: None,
            to: None,
            limit: default_search_limit(),
            cursor: None,
        }
    }
}

impl SearchRequest {
    pub fn validate(&self) -> Result<(), ArchiveError> {
        if self.query.trim().is_empty() {
            return Err(ArchiveError::InvalidInput("empty_query"));
        }
        if self.query.chars().count() > MAX_QUERY_CHARS
            || has_forbidden_control_character(&self.query)
        {
            return Err(ArchiveError::InvalidInput("query_too_long"));
        }
        if self.mode == SearchMode::Hybrid {
            return Err(ArchiveError::InvalidInput("unsupported_mode"));
        }
        if !(1..=MAX_SEARCH_LIMIT).contains(&self.limit) {
            return Err(ArchiveError::InvalidInput("invalid_search_limit"));
        }
        if self.channel_ids.iter().any(Uuid::is_nil) {
            return Err(ArchiveError::InvalidInput("nil_channel_id"));
        }
        for sender_id in &self.sender_ids {
            validate_opaque_identifier(sender_id)?;
        }
        if let (Some(from), Some(to)) = (self.from.as_ref(), self.to.as_ref())
            && from > to
        {
            return Err(ArchiveError::InvalidInput("invalid_time_range"));
        }
        if let Some(cursor) = &self.cursor
            && (cursor.is_empty()
                || cursor.chars().count() > 4_096
                || has_forbidden_control_character(cursor))
        {
            return Err(ArchiveError::InvalidInput("invalid_cursor"));
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct SearchHit {
    pub message: Message,
    pub score: Option<f64>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct SearchResponse {
    pub items: Vec<SearchHit>,
    pub next_cursor: Option<String>,
    pub executed_modes: Vec<SearchMode>,
    pub partial: bool,
    #[serde(default)]
    pub user_names: UserNames,
    #[serde(default)]
    pub user_names_truncated: bool,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ArchiveStatus {
    pub channel_count: i64,
    pub message_count: i64,
    pub pending_jobs: i64,
    pub semantic_ready: bool,
    pub mode: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ts(value: &str) -> SlackTs {
        SlackTs::parse(value).unwrap()
    }

    fn event(change: Change) -> IngestEvent {
        IngestEvent {
            workspace_id: Uuid::from_u128(1),
            event_id: "evt-1".to_owned(),
            source: SourceKey {
                team_id: "T1".to_owned(),
                channel_id: "C1".to_owned(),
                ts: ts("1.000000"),
            },
            source_kind: SourceKind::Event,
            source_version: ts("1.000001"),
            change,
        }
    }

    #[test]
    fn change_uses_nested_internal_tag() {
        let value = Change::Upsert {
            text: "hello".to_owned(),
            author_id: "U1".to_owned(),
            thread_ts: None,
            subtype: Some("bot_message".to_owned()),
            files: Vec::new(),
            unresolved_files: Vec::new(),
        };
        let json = serde_json::to_value(value).unwrap();
        assert_eq!(json["kind"], "upsert");
        assert_eq!(json["author_id"], "U1");
        assert!(json.get("change").is_none());
    }

    #[test]
    fn empty_extension_preserves_old_event_encoding_and_hash() {
        let original = r#"{"workspace_id":"00000000-0000-0000-0000-000000000001","event_id":"evt-1","source":{"team_id":"T1","channel_id":"C1","ts":"1.000000"},"source_kind":"event","source_version":"1.000001","change":{"kind":"upsert","text":"hello","author_id":"U1","thread_ts":null,"subtype":null,"files":[]}}"#;
        let event: IngestEvent = serde_json::from_str(original).unwrap();
        assert_eq!(serde_json::to_string(&event).unwrap(), original);
        assert_eq!(
            event.stable_hash(),
            hex::encode(Sha256::digest(original.as_bytes()))
        );
        let mut explicit: serde_json::Value = serde_json::from_str(original).unwrap();
        explicit["change"]["unresolved_files"] = serde_json::json!([]);
        let replay: IngestEvent = serde_json::from_value(explicit).unwrap();
        assert_eq!(event.stable_hash(), replay.stable_hash());
    }

    #[test]
    fn validation_rejects_bad_identity_and_file_metadata() {
        let mut value = event(Change::Upsert {
            text: "hello".to_owned(),
            author_id: "U1".to_owned(),
            thread_ts: None,
            subtype: None,
            files: vec![FileInput {
                slack_file_id: "F1".to_owned(),
                name: "../secret".to_owned(),
                mime_type: Some("text/plain".to_owned()),
                size: Some(2),
            }],
            unresolved_files: Vec::new(),
        });
        assert_eq!(
            value.validate(),
            Err(ArchiveError::InvalidInput("invalid_file_name"))
        );
        value.source.channel_id = " C1 ".to_owned();
        assert_eq!(
            value.validate(),
            Err(ArchiveError::InvalidInput("invalid_identifier"))
        );
    }

    #[test]
    fn page_and_search_defaults_are_contract_values() {
        let page: PageRequest = serde_json::from_str("{}").unwrap();
        assert_eq!(page.limit, 50);
        let search: SearchRequest = serde_json::from_str(r#"{"query":"x"}"#).unwrap();
        assert_eq!(search.mode, SearchMode::Literal);
        assert_eq!(search.limit, 20);
        assert!(search.channel_ids.is_empty());
    }

    #[test]
    fn hybrid_is_explicitly_unsupported() {
        let request = SearchRequest {
            query: "x".to_owned(),
            mode: SearchMode::Hybrid,
            ..SearchRequest::default()
        };
        assert_eq!(
            request.validate(),
            Err(ArchiveError::InvalidInput("unsupported_mode"))
        );
    }

    #[test]
    fn ingest_page_validates_tenant_and_size() {
        let event = event(Change::Delete);
        let page = IngestPage {
            workspace_id: event.workspace_id,
            channel_id: Uuid::from_u128(2),
            checkpoint_key: "target-1".to_owned(),
            next_cursor: None,
            events: vec![event],
        };
        assert!(page.validate().is_ok());
        let wrong = IngestPage {
            workspace_id: Uuid::from_u128(3),
            ..page
        };
        assert_eq!(
            wrong.validate(),
            Err(ArchiveError::InvalidInput("workspace_mismatch"))
        );
    }

    #[test]
    fn report_records_all_outcomes() {
        let mut report = IngestReport::default();
        for outcome in [
            ApplyOutcome::Applied,
            ApplyOutcome::Duplicate,
            ApplyOutcome::Stale,
            ApplyOutcome::Tombstoned,
            ApplyOutcome::Uncertain,
        ] {
            report.record(outcome);
        }
        assert_eq!(
            report,
            IngestReport {
                applied: 1,
                duplicate: 1,
                stale: 1,
                tombstoned: 1,
                uncertain: 1,
            }
        );
    }

    #[test]
    fn normalizes_text_without_changing_content() {
        assert_eq!(
            normalize_message_text("a\r\nb\rc\nd").unwrap(),
            "a\nb\nc\nd"
        );
        assert_eq!(normalize_identifier(" U1 ").unwrap(), "U1");
        assert_eq!(normalize_mime_type(" Text/Plain ").unwrap(), "text/plain");
        assert!(normalize_identifier("U 1").is_err());
    }
}

#[cfg(test)]
mod recent_window_tests {
    use super::*;
    use chrono::TimeZone;

    #[test]
    fn boundary_is_exactly_ninety_days_before_now_truncated_to_micros() {
        // 2026-10-13 minus 90 days is 2026-07-15; the sub-microsecond part is dropped.
        let now = Utc.with_ymd_and_hms(2026, 10, 13, 12, 0, 0).unwrap()
            + chrono::Duration::nanoseconds(1_234_567_891);
        let boundary = recent_boundary(now);
        assert_eq!(
            boundary,
            Utc.with_ymd_and_hms(2026, 7, 15, 12, 0, 1).unwrap()
                + chrono::Duration::microseconds(234_567)
        );
        assert_eq!(format_utc_micros(boundary), "2026-07-15T12:00:01.234567Z");
    }

    #[test]
    fn boundary_round_trips_through_the_canonical_form_only() {
        let value = "2026-07-15T12:00:00.001234Z";
        let parsed = parse_utc_micros(value).expect("canonical boundary");
        assert_eq!(format_utc_micros(parsed), value);
        for invalid in [
            "2026-07-15T12:00:00Z",
            "2026-07-15T12:00:00.001234+00:00",
            "2026-07-15T12:00:00.001234",
            "2026-07-15t12:00:00.001234Z",
            "2026-07-15 12:00:00.001234Z",
            "2026-02-30T12:00:00.001234Z",
            "1999-12-31T23:59:59.999999Z",
            "2101-01-01T00:00:00.000000Z",
            "2026-07-15T12:00:00.001234Z ",
            "",
        ] {
            assert!(
                parse_utc_micros(invalid).is_none(),
                "{invalid} must be rejected"
            );
        }
    }
}
