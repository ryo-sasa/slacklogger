use std::{
    collections::{HashSet, VecDeque},
    fmt,
    time::Duration,
};

use archive_core::{
    ArchiveError, ImportPageMetadata, ImportScope, ImportScopeLink, ImportSourcePageState,
    IngestPage, IngestReport, SlackTs, SourceKind, normalize_identifier,
};
use async_trait::async_trait;
use uuid::Uuid;

use crate::parser::{ImportBatch, ImportMapping, ImportParser, ImportProvenance, ImportReport};

pub const DEFAULT_SOURCE_PAGE_LIMIT: u32 = 100;
pub const MAX_HISTORY_PAGE_LIMIT: u32 = 999;
pub const MAX_REPLIES_PAGE_LIMIT: u32 = 1_000;

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum SourceRequestKind {
    History {
        oldest: Option<SlackTs>,
        latest: Option<SlackTs>,
        inclusive: bool,
    },
    Replies {
        thread_ts: SlackTs,
        oldest: Option<SlackTs>,
        latest: Option<SlackTs>,
        inclusive: bool,
    },
}

impl Default for SourceRequestKind {
    fn default() -> Self {
        Self::History {
            oldest: None,
            latest: None,
            inclusive: false,
        }
    }
}

impl SourceRequestKind {
    pub fn validate(&self, limit: u32) -> Result<(), ArchiveError> {
        let (oldest, latest, max_limit) = match self {
            Self::History { oldest, latest, .. } => (oldest, latest, MAX_HISTORY_PAGE_LIMIT),
            Self::Replies { oldest, latest, .. } => (oldest, latest, MAX_REPLIES_PAGE_LIMIT),
        };
        if !(1..=max_limit).contains(&limit) {
            return Err(ArchiveError::InvalidInput("invalid_source_page_limit"));
        }
        if let (Some(oldest), Some(latest)) = (oldest, latest)
            && oldest > latest
        {
            return Err(ArchiveError::InvalidInput("invalid_source_time_window"));
        }
        Ok(())
    }

    pub fn is_bounded_for_cursor_recovery(&self) -> bool {
        match self {
            Self::History { oldest, latest, .. } => oldest.is_some() && latest.is_some(),
            // A replies request is bounded by its required thread root even
            // when the optional time window is omitted.
            Self::Replies { .. } => true,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SourceRequest {
    pub team_id: String,
    pub channel_id: String,
    pub kind: SourceRequestKind,
    pub cursor: Option<String>,
    pub limit: u32,
}

impl SourceRequest {
    pub fn validate(&self) -> Result<(), ArchiveError> {
        if normalize_identifier(&self.team_id)?.as_str() != self.team_id.as_str()
            || normalize_identifier(&self.channel_id)?.as_str() != self.channel_id.as_str()
        {
            return Err(ArchiveError::InvalidInput("invalid_source_scope"));
        }
        self.kind.validate(self.limit)?;
        if let Some(cursor) = &self.cursor
            && (cursor.is_empty()
                || cursor.len() > 4_096
                || cursor.chars().any(|character| character.is_control()))
        {
            return Err(ArchiveError::InvalidInput("invalid_source_cursor"));
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SourcePage {
    pub payload: Vec<u8>,
    pub next_cursor: Option<String>,
    /// True when the upstream response declares that enumeration has ended.
    /// This is separate from parser coverage and from the database outcome.
    pub enumeration_complete: bool,
    /// True when the upstream explicitly reports a limited/partial result.
    pub source_limited: bool,
}

/// Errors intentionally contain no upstream body, URL, token, or message
/// text.  A real Slack transport can map HTTP status details to these stable
/// variants without widening the archive boundary.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SourceError {
    RateLimited {
        retry_after_seconds: u64,
    },
    CursorExpired,
    ThreadNotFound,
    InvalidAuth,
    MissingScope,
    WorkspaceMismatch,
    ChannelNotAllowed,
    ApiFailure,
    /// Slack answered `ok:false` with one of the `error` values the operator
    /// log tells apart; the payload is a static table entry, never the
    /// response text.  Any other value stays `ApiFailure`.
    ApiError(&'static str),
    HttpFailure {
        status: u16,
    },
    TransportFailure,
    /// The request to Slack did not finish within the client timeout.
    Timeout,
    InvalidResponse,
    PreflightRequired,
    InvalidRequest,
    MidStreamFailure,
    InvalidPage,
    PageLimitExceeded,
    CursorCycle,
    InputTooLarge,
    RecordLimitExceeded,
}

impl fmt::Display for SourceError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::RateLimited { .. } => "source rate limited",
            Self::CursorExpired => "source cursor expired",
            Self::ThreadNotFound => "source thread was not found",
            Self::InvalidAuth => "source authentication failed",
            Self::MissingScope => "source scope is insufficient",
            Self::WorkspaceMismatch => "source workspace does not match the configured workspace",
            Self::ChannelNotAllowed => "source channel is not allowlisted",
            Self::ApiFailure | Self::ApiError(_) => "source API request was rejected",
            Self::HttpFailure { .. } => "source HTTP request failed",
            Self::TransportFailure => "source transport failed",
            Self::Timeout => "source request timed out",
            Self::InvalidResponse => "source response is invalid",
            Self::PreflightRequired => "source authentication preflight is required",
            Self::InvalidRequest => "source request is invalid",
            Self::MidStreamFailure => "source interrupted",
            Self::InvalidPage => "source page is invalid",
            Self::PageLimitExceeded => "source page limit exceeded",
            Self::CursorCycle => "source cursor cycle detected",
            Self::InputTooLarge => "source input is too large",
            Self::RecordLimitExceeded => "source record limit exceeded",
        })
    }
}

impl SourceError {
    pub const fn code(self) -> &'static str {
        match self {
            Self::RateLimited { .. } => "rate_limited",
            Self::CursorExpired => "cursor_expired",
            Self::ThreadNotFound => "thread_not_found",
            Self::InvalidAuth => "invalid_auth",
            Self::MissingScope => "missing_scope",
            Self::WorkspaceMismatch => "workspace_mismatch",
            Self::ChannelNotAllowed => "channel_not_allowed",
            Self::ApiFailure | Self::ApiError(_) => "slack_api_error",
            Self::HttpFailure { .. } => "http_failure",
            Self::TransportFailure => "transport_failure",
            Self::Timeout => "timeout",
            Self::InvalidResponse => "invalid_response",
            Self::PreflightRequired => "preflight_required",
            Self::InvalidRequest => "invalid_request",
            Self::MidStreamFailure => "mid_stream_failure",
            Self::InvalidPage => "invalid_page",
            Self::PageLimitExceeded => "page_limit_exceeded",
            Self::CursorCycle => "cursor_cycle",
            Self::InputTooLarge => "input_too_large",
            Self::RecordLimitExceeded => "record_limit_exceeded",
        }
    }

    /// The finer value behind `code()` when there is one: Slack's `error`
    /// value for `ApiError`, the status for `HttpFailure`.  Numbers and table
    /// entries only, so it is safe for the operator log.
    pub fn detail(self) -> Option<String> {
        match self {
            Self::ApiError(error) => Some(error.to_owned()),
            Self::HttpFailure { status } => Some(status.to_string()),
            _ => None,
        }
    }
}

impl std::error::Error for SourceError {}

/// Network implementations may later wrap Slack history/replies calls behind
/// this trait.  They own response-shape normalization: a Slack API response
/// such as `{"ok":true,"messages":[...]}` must be passed to the parser as a
/// validated envelope (or its message array), and `ok:false` must never be
/// treated as an empty successful page. This crate provides only the
/// deterministic mock below.
#[async_trait]
pub trait SlackSource: Send {
    async fn fetch_page(&mut self, request: SourceRequest) -> Result<SourcePage, SourceError>;
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum MockReply {
    Page {
        expected_cursor: Option<String>,
        payload: Vec<u8>,
        next_cursor: Option<String>,
        source_limited: bool,
    },
    RateLimited {
        retry_after_seconds: u64,
    },
    ExpiredCursor,
    MidStreamFailure,
}

impl MockReply {
    pub fn page(
        expected_cursor: Option<String>,
        payload: impl Into<Vec<u8>>,
        next_cursor: Option<String>,
    ) -> Self {
        Self::Page {
            expected_cursor,
            payload: payload.into(),
            next_cursor,
            source_limited: false,
        }
    }

    pub fn limited_page(
        expected_cursor: Option<String>,
        payload: impl Into<Vec<u8>>,
        next_cursor: Option<String>,
    ) -> Self {
        Self::Page {
            expected_cursor,
            payload: payload.into(),
            next_cursor,
            source_limited: true,
        }
    }

    pub fn rate_limited(retry_after_seconds: u64) -> Self {
        Self::RateLimited {
            retry_after_seconds,
        }
    }

    pub const fn expired_cursor() -> Self {
        Self::ExpiredCursor
    }

    pub const fn mid_stream_failure() -> Self {
        Self::MidStreamFailure
    }
}

/// Scripted source used by interface tests.  It records every request so
/// callers can prove retry-after repeats the same cursor and that expiry or an
/// interruption happens after already committed pages.
#[derive(Clone, Debug)]
pub struct MockSlackSource {
    replies: VecDeque<MockReply>,
    requests: Vec<SourceRequest>,
}

impl MockSlackSource {
    pub fn new(replies: impl IntoIterator<Item = MockReply>) -> Self {
        Self {
            replies: replies.into_iter().collect(),
            requests: Vec::new(),
        }
    }

    pub fn requests(&self) -> &[SourceRequest] {
        &self.requests
    }

    pub fn remaining_replies(&self) -> usize {
        self.replies.len()
    }
}

#[async_trait]
impl SlackSource for MockSlackSource {
    async fn fetch_page(&mut self, request: SourceRequest) -> Result<SourcePage, SourceError> {
        request
            .validate()
            .map_err(|_| SourceError::InvalidRequest)?;
        self.requests.push(request.clone());
        let Some(reply) = self.replies.pop_front() else {
            return Err(SourceError::MidStreamFailure);
        };
        match reply {
            MockReply::Page {
                expected_cursor,
                payload,
                next_cursor,
                source_limited,
            } if expected_cursor == request.cursor => Ok(SourcePage {
                payload,
                enumeration_complete: next_cursor.is_none(),
                next_cursor,
                source_limited,
            }),
            MockReply::Page { .. } => Err(SourceError::InvalidPage),
            MockReply::RateLimited {
                retry_after_seconds,
            } => Err(SourceError::RateLimited {
                retry_after_seconds,
            }),
            MockReply::ExpiredCursor => Err(SourceError::CursorExpired),
            MockReply::MidStreamFailure => Err(SourceError::MidStreamFailure),
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ImportRunOptions {
    pub page_limit: u32,
    pub max_rate_limit_retries: u32,
    /// Cursor supplied by a persisted checkpoint.  `None` starts at the
    /// source's first page; it is never inferred from a filename or payload.
    pub initial_cursor: Option<String>,
    /// The Slack endpoint shape and bounded time/thread scope for every page.
    pub request_kind: SourceRequestKind,
    /// Stable, secret-free run scope persisted with every page. `None` keeps
    /// generic runner usable for legacy callers; it derives a legacy
    /// scope from the checkpoint key.
    pub scope: Option<ImportScope>,
    /// Optional relation from this scope to an independently identified parent
    /// scope. The relation is persisted separately from scope identity.
    pub scope_link: Option<ImportScopeLink>,
    /// A cursor-expiry recovery restarts the same bounded source scope from
    /// its beginning.  It never advances the checkpoint until a page commits.
    pub max_cursor_recoveries: u32,
    /// Maximum number of source pages fetched in one bounded run.
    pub max_pages: u32,
    /// Maximum input bytes consumed across all fetched pages.
    pub max_input_bytes: usize,
    /// Maximum records observed across all fetched pages.
    pub max_records: usize,
}

impl Default for ImportRunOptions {
    fn default() -> Self {
        Self {
            page_limit: DEFAULT_SOURCE_PAGE_LIMIT,
            max_rate_limit_retries: 3,
            initial_cursor: None,
            request_kind: SourceRequestKind::default(),
            scope: None,
            scope_link: None,
            max_cursor_recoveries: 0,
            max_pages: 1_000,
            max_input_bytes: 16 * 1024 * 1024,
            max_records: 100_000,
        }
    }
}

impl ImportRunOptions {
    pub fn validate(&self) -> Result<(), ArchiveError> {
        if !(1..=1_000).contains(&self.page_limit) {
            return Err(ArchiveError::InvalidInput("invalid_source_page_limit"));
        }
        if self.max_rate_limit_retries > 100 {
            return Err(ArchiveError::InvalidInput("invalid_rate_limit_retries"));
        }
        if self.max_cursor_recoveries > 10 {
            return Err(ArchiveError::InvalidInput("invalid_cursor_recoveries"));
        }
        self.request_kind.validate(self.page_limit)?;
        if self.max_cursor_recoveries > 0 && !self.request_kind.is_bounded_for_cursor_recovery() {
            return Err(ArchiveError::InvalidInput(
                "cursor_recovery_requires_bounded_scope",
            ));
        }
        if !(1..=100_000).contains(&self.max_pages) {
            return Err(ArchiveError::InvalidInput("invalid_source_page_count"));
        }
        if !(1..=256 * 1024 * 1024).contains(&self.max_input_bytes) {
            return Err(ArchiveError::InvalidInput("invalid_source_input_limit"));
        }
        if !(1..=10_000_000).contains(&self.max_records) {
            return Err(ArchiveError::InvalidInput("invalid_source_record_limit"));
        }
        if let Some(cursor) = &self.initial_cursor
            && (cursor.is_empty()
                || cursor.len() > 4_096
                || cursor.chars().any(|character| character.is_control()))
        {
            return Err(ArchiveError::InvalidInput("invalid_source_cursor"));
        }
        if let Some(scope_link) = &self.scope_link {
            ImportScopeLink::new(scope_link.parent_scope_key.clone())?;
        }
        Ok(())
    }
}

/// Waiting is injected so interface tests can prove Retry-After behavior
/// without sleeping in real time.  A production caller can use
/// [`TokioSleeper`], while a scheduler can provide its own bounded clock.
#[async_trait]
pub trait ImportSleeper: Send {
    async fn sleep(&mut self, duration: Duration);
}

#[derive(Clone, Copy, Debug, Default)]
pub struct TokioSleeper;

#[async_trait]
impl ImportSleeper for TokioSleeper {
    async fn sleep(&mut self, duration: Duration) {
        tokio::time::sleep(duration).await;
    }
}

/// Deterministic sleeper for tests and callers that want to record a retry
/// schedule without waiting.  It does not alter source or store behavior.
#[derive(Clone, Debug, Default)]
pub struct MockSleeper {
    waits: Vec<Duration>,
}

impl MockSleeper {
    pub fn waits(&self) -> &[Duration] {
        &self.waits
    }
}

#[async_trait]
impl ImportSleeper for MockSleeper {
    async fn sleep(&mut self, duration: Duration) {
        self.waits.push(duration);
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum StoreError {
    TransactionFailed,
    Archive(ArchiveError),
}

impl fmt::Display for StoreError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TransactionFailed => formatter.write_str("store transaction failed"),
            Self::Archive(_) => formatter.write_str("store archive boundary failed"),
        }
    }
}

impl std::error::Error for StoreError {}

impl From<ArchiveError> for StoreError {
    fn from(error: ArchiveError) -> Self {
        Self::Archive(error)
    }
}

/// Durable result of one page transaction.  The parser report alone cannot
/// establish coverage because a same-version conflict may leave a message
/// uncertain even when parsing and source enumeration succeeded.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ImportCommitOutcome {
    pub ingest: IngestReport,
}

/// The adapter calls this method with the page, its parsed metadata, its
/// stable scope, and transport coverage facts as one logical commit.
#[async_trait]
pub trait ImportStore: Send {
    async fn commit_page(
        &mut self,
        page: IngestPage,
        metadata: ImportPageMetadata,
        scope: ImportScope,
        source_state: ImportSourcePageState,
        scope_link: Option<ImportScopeLink>,
    ) -> Result<ImportCommitOutcome, StoreError>;

    /// Persist that the source cursor must be restarted from the bounded
    /// scope.  A restart is not a completed checkpoint and must remain
    /// distinguishable from a successful empty-cursor page.
    async fn mark_cursor_expired(
        &mut self,
        workspace_id: Uuid,
        channel_id: Uuid,
        checkpoint_key: &str,
    ) -> Result<(), StoreError>;
}

#[derive(Debug)]
pub enum ImportRunError {
    Source(SourceError),
    Parse(ArchiveError),
    Store(StoreError),
}

impl fmt::Display for ImportRunError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Source(error) => fmt::Display::fmt(error, formatter),
            Self::Parse(error) => fmt::Display::fmt(error, formatter),
            Self::Store(error) => fmt::Display::fmt(error, formatter),
        }
    }
}

impl std::error::Error for ImportRunError {}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ImportRunReport {
    pub pages_committed: u64,
    pub page_reports: Vec<ImportReport>,
    pub last_checkpoint: Option<String>,
    pub cursor_recoveries: u32,
    pub enumeration_complete: bool,
    pub source_limited: bool,
    pub store_uncertain: u64,
}

/// Pull pages until the source returns no next cursor.  Rate limits retry the
/// same cursor; expiry and mid-stream errors return without moving the local
/// cursor.  A store implementation is responsible for making each page and
/// checkpoint update one transaction.
#[allow(clippy::too_many_arguments)]
pub async fn run_import<S, St>(
    source: &mut S,
    store: &mut St,
    parser: &ImportParser,
    mapping: &ImportMapping,
    source_kind: SourceKind,
    provenance: ImportProvenance,
    checkpoint_key: impl Into<String>,
    options: ImportRunOptions,
) -> Result<ImportRunReport, ImportRunError>
where
    S: SlackSource,
    St: ImportStore,
{
    let mut sleeper = TokioSleeper;
    run_import_with_sleeper(
        source,
        store,
        parser,
        mapping,
        source_kind,
        provenance,
        checkpoint_key,
        options,
        &mut sleeper,
    )
    .await
}

/// Variant of [`run_import`] with an injected Retry-After sleeper.  Keeping
/// the default wrapper preserves a small production API while making wait
/// behavior directly testable and schedulable.
#[allow(clippy::too_many_arguments)]
pub async fn run_import_with_sleeper<S, St, Sl>(
    source: &mut S,
    store: &mut St,
    parser: &ImportParser,
    mapping: &ImportMapping,
    source_kind: SourceKind,
    provenance: ImportProvenance,
    checkpoint_key: impl Into<String>,
    options: ImportRunOptions,
    sleeper: &mut Sl,
) -> Result<ImportRunReport, ImportRunError>
where
    S: SlackSource,
    St: ImportStore,
    Sl: ImportSleeper,
{
    mapping.validate().map_err(ImportRunError::Parse)?;
    provenance.validate().map_err(ImportRunError::Parse)?;
    options.validate().map_err(ImportRunError::Parse)?;
    if provenance.source_kind != source_kind {
        return Err(ImportRunError::Parse(ArchiveError::InvalidInput(
            "provenance_kind_mismatch",
        )));
    }
    let checkpoint_key = checkpoint_key.into();
    if checkpoint_key.is_empty() {
        return Err(ImportRunError::Parse(ArchiveError::InvalidInput(
            "invalid_checkpoint_key",
        )));
    }
    let scope = match options.scope.clone() {
        Some(scope) => {
            scope.validate().map_err(ImportRunError::Parse)?;
            if scope.scope_key != checkpoint_key
                || scope.team_id != mapping.team_id
                || scope.source_channel_id != mapping.slack_channel_id
            {
                return Err(ImportRunError::Parse(ArchiveError::InvalidInput(
                    "import_scope_mismatch",
                )));
            }
            scope
        }
        None => ImportScope::legacy(
            checkpoint_key.clone(),
            mapping.team_id.clone(),
            mapping.slack_channel_id.clone(),
        )
        .map_err(ImportRunError::Parse)?,
    };

    let mut cursor = options.initial_cursor.clone();
    let mut seen_cursors = HashSet::new();
    let mut retries = 0;
    let mut cursor_recoveries = 0_u32;
    let mut pages_fetched = 0_u32;
    let mut input_bytes = 0_usize;
    let mut records_seen = 0_usize;
    let mut page_reports = Vec::new();
    let mut source_limited = false;
    let mut store_uncertain = 0_u64;
    loop {
        if pages_fetched >= options.max_pages {
            return Err(ImportRunError::Source(SourceError::PageLimitExceeded));
        }
        if !seen_cursors.insert(cursor.clone()) {
            return Err(ImportRunError::Source(SourceError::CursorCycle));
        }
        let page = loop {
            let request = SourceRequest {
                team_id: mapping.team_id.clone(),
                channel_id: mapping.slack_channel_id.clone(),
                kind: options.request_kind.clone(),
                cursor: cursor.clone(),
                limit: options.page_limit,
            };
            match source.fetch_page(request).await {
                Ok(page) => {
                    retries = 0;
                    break page;
                }
                Err(SourceError::RateLimited {
                    retry_after_seconds,
                }) if retries < options.max_rate_limit_retries => {
                    sleeper
                        .sleep(Duration::from_secs(retry_after_seconds))
                        .await;
                    retries += 1;
                }
                Err(SourceError::CursorExpired)
                    if cursor_recoveries < options.max_cursor_recoveries =>
                {
                    store
                        .mark_cursor_expired(
                            mapping.workspace_id,
                            mapping.channel_id,
                            &checkpoint_key,
                        )
                        .await
                        .map_err(ImportRunError::Store)?;
                    cursor_recoveries += 1;
                    cursor = None;
                    seen_cursors.clear();
                    retries = 0;
                }
                Err(error) => return Err(ImportRunError::Source(error)),
            }
        };
        // `cursor` may have changed while recovering an expired cursor.  The
        // persisted page association must describe the cursor actually used
        // for the successful fetch.
        let requested_cursor = cursor.clone();
        pages_fetched += 1;
        if page.next_cursor.as_deref() == Some("")
            || page.enumeration_complete != page.next_cursor.is_none()
        {
            return Err(ImportRunError::Source(SourceError::InvalidPage));
        }
        source_limited |= page.source_limited;
        input_bytes = input_bytes
            .checked_add(page.payload.len())
            .ok_or(ImportRunError::Source(SourceError::InputTooLarge))?;
        if input_bytes > options.max_input_bytes {
            return Err(ImportRunError::Source(SourceError::InputTooLarge));
        }
        let page_records = parser
            .record_count(&page.payload)
            .map_err(ImportRunError::Parse)?;
        records_seen = records_seen
            .checked_add(page_records)
            .ok_or(ImportRunError::Source(SourceError::RecordLimitExceeded))?;
        if records_seen > options.max_records {
            return Err(ImportRunError::Source(SourceError::RecordLimitExceeded));
        }
        let batch: ImportBatch = parser
            .parse(&page.payload, mapping, source_kind, provenance.clone())
            .map_err(ImportRunError::Parse)?;
        let metadata = batch.metadata(mapping).map_err(ImportRunError::Parse)?;
        let next_cursor = page.next_cursor.clone();
        let ingest_page = IngestPage {
            workspace_id: mapping.workspace_id,
            channel_id: mapping.channel_id,
            checkpoint_key: checkpoint_key.clone(),
            next_cursor: next_cursor.clone(),
            events: batch.events,
        };
        ingest_page.validate().map_err(ImportRunError::Parse)?;
        let commit = store
            .commit_page(
                ingest_page,
                metadata,
                scope.clone(),
                ImportSourcePageState {
                    enumeration_complete: page.enumeration_complete,
                    source_limited: page.source_limited,
                    source_cursor: requested_cursor,
                    thread_parents: (scope.request_kind == "history"
                        && parser.parser_revision()
                            == crate::parser::PUBLIC_COLLECTOR_PARSER_REVISION)
                        .then(|| crate::parser::history_thread_parents(&page.payload))
                        .flatten(),
                    reactions: crate::parser::page_reactions(&page.payload),
                },
                options.scope_link.clone(),
            )
            .await
            .map_err(ImportRunError::Store)?;
        store_uncertain = store_uncertain.saturating_add(commit.ingest.uncertain);
        page_reports.push(batch.report);
        let last_checkpoint = next_cursor.clone();
        let Some(next_cursor) = next_cursor else {
            return Ok(ImportRunReport {
                pages_committed: page_reports.len() as u64,
                page_reports,
                last_checkpoint,
                cursor_recoveries,
                enumeration_complete: page.enumeration_complete,
                source_limited,
                store_uncertain,
            });
        };
        cursor = Some(next_cursor);
    }
}

/// In-memory transaction recorder for offline interface tests.  It only moves
/// its checkpoint after a page has passed the configured failure gate.
#[derive(Debug, Default)]
pub struct MockImportStore {
    committed_pages: Vec<IngestPage>,
    committed_metadata: Vec<ImportPageMetadata>,
    committed_scopes: Vec<ImportScope>,
    committed_states: Vec<ImportSourcePageState>,
    committed_scope_links: Vec<Option<ImportScopeLink>>,
    committed_outcomes: Vec<ImportCommitOutcome>,
    checkpoint: Option<String>,
    checkpoint_reset: bool,
    checkpoint_complete: bool,
    fail_on_page: Option<usize>,
}

impl MockImportStore {
    pub fn fail_on_page(&mut self, page_index: usize) {
        self.fail_on_page = Some(page_index);
    }

    pub fn committed_pages(&self) -> &[IngestPage] {
        &self.committed_pages
    }

    pub fn committed_metadata(&self) -> &[ImportPageMetadata] {
        &self.committed_metadata
    }

    pub fn committed_scopes(&self) -> &[ImportScope] {
        &self.committed_scopes
    }

    pub fn committed_states(&self) -> &[ImportSourcePageState] {
        &self.committed_states
    }

    pub fn committed_scope_links(&self) -> &[Option<ImportScopeLink>] {
        &self.committed_scope_links
    }

    pub fn committed_outcomes(&self) -> &[ImportCommitOutcome] {
        &self.committed_outcomes
    }

    pub fn checkpoint(&self) -> Option<&str> {
        self.checkpoint.as_deref()
    }

    pub fn checkpoint_was_reset(&self) -> bool {
        self.checkpoint_reset
    }

    pub fn checkpoint_is_complete(&self) -> bool {
        self.checkpoint_complete
    }
}

#[async_trait]
impl ImportStore for MockImportStore {
    async fn commit_page(
        &mut self,
        page: IngestPage,
        metadata: ImportPageMetadata,
        scope: ImportScope,
        source_state: ImportSourcePageState,
        scope_link: Option<ImportScopeLink>,
    ) -> Result<ImportCommitOutcome, StoreError> {
        if self.fail_on_page == Some(self.committed_pages.len()) {
            return Err(StoreError::TransactionFailed);
        }
        self.checkpoint = page.next_cursor.clone();
        self.checkpoint_reset = false;
        let outcome = ImportCommitOutcome::default();
        self.checkpoint_complete = source_state.enumeration_complete
            && !source_state.source_limited
            && metadata.complete
            && !metadata.partial
            && outcome.ingest.uncertain == 0;
        self.committed_pages.push(page);
        self.committed_metadata.push(metadata);
        self.committed_scopes.push(scope);
        self.committed_states.push(source_state);
        self.committed_scope_links.push(scope_link);
        self.committed_outcomes.push(outcome.clone());
        Ok(outcome)
    }

    async fn mark_cursor_expired(
        &mut self,
        _workspace_id: Uuid,
        _channel_id: Uuid,
        _checkpoint_key: &str,
    ) -> Result<(), StoreError> {
        self.checkpoint = None;
        self.checkpoint_reset = true;
        self.checkpoint_complete = false;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parser::ImportParser;
    use std::time::Duration as TestDuration;
    use uuid::Uuid;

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

    fn provenance() -> ImportProvenance {
        ImportProvenance::new(
            "synthetic/pages.json",
            "2026-09-21T00:00:00Z",
            SourceKind::Import,
        )
        .unwrap()
    }

    fn page(text: &str, ts: &str) -> Vec<u8> {
        format!("[{{\"type\":\"message\",\"user\":\"U_SYN\",\"text\":\"{text}\",\"ts\":\"{ts}\"}}]")
            .into_bytes()
    }

    #[tokio::test]
    async fn rate_limit_retries_same_cursor_and_commits_after_success() {
        let mut source = MockSlackSource::new([
            MockReply::page(
                None,
                page("one", "1700000000.000001"),
                Some("cursor-1".to_owned()),
            ),
            MockReply::rate_limited(5),
            MockReply::page(
                Some("cursor-1".to_owned()),
                page("two", "1700000000.000002"),
                None,
            ),
        ]);
        let mut store = MockImportStore::default();
        let mut sleeper = MockSleeper::default();
        let report = run_import_with_sleeper(
            &mut source,
            &mut store,
            &ImportParser::default(),
            &mapping(),
            SourceKind::Import,
            provenance(),
            "synthetic-checkpoint",
            ImportRunOptions::default(),
            &mut sleeper,
        )
        .await
        .unwrap();
        assert_eq!(report.pages_committed, 2);
        assert_eq!(source.requests().len(), 3);
        assert_eq!(source.requests()[1].cursor, Some("cursor-1".to_owned()));
        assert_eq!(source.requests()[2].cursor, Some("cursor-1".to_owned()));
        assert_eq!(sleeper.waits(), &[TestDuration::from_secs(5)]);
        assert_eq!(store.committed_pages().len(), 2);
        assert_eq!(store.checkpoint(), None);
    }

    #[tokio::test]
    async fn initial_cursor_is_used_for_the_first_request() {
        let mut source = MockSlackSource::new([MockReply::page(
            Some("resume-from-here".to_owned()),
            page("resumed", "1700000000.000001"),
            None,
        )]);
        let mut store = MockImportStore::default();
        let options = ImportRunOptions {
            initial_cursor: Some("resume-from-here".to_owned()),
            ..ImportRunOptions::default()
        };
        let report = run_import(
            &mut source,
            &mut store,
            &ImportParser::default(),
            &mapping(),
            SourceKind::Import,
            provenance(),
            "synthetic-checkpoint",
            options,
        )
        .await
        .unwrap();
        assert_eq!(report.pages_committed, 1);
        assert_eq!(
            source.requests()[0].cursor.as_deref(),
            Some("resume-from-here")
        );
    }

    #[tokio::test]
    async fn cursor_cycle_is_rejected_after_committed_boundary() {
        let mut source = MockSlackSource::new([
            MockReply::page(
                None,
                page("one", "1700000000.000001"),
                Some("cycle".to_owned()),
            ),
            MockReply::page(
                Some("cycle".to_owned()),
                page("two", "1700000000.000002"),
                Some("cycle".to_owned()),
            ),
        ]);
        let mut store = MockImportStore::default();
        let error = run_import(
            &mut source,
            &mut store,
            &ImportParser::default(),
            &mapping(),
            SourceKind::Import,
            provenance(),
            "synthetic-checkpoint",
            ImportRunOptions::default(),
        )
        .await
        .unwrap_err();
        assert!(matches!(
            error,
            ImportRunError::Source(SourceError::CursorCycle)
        ));
        assert_eq!(source.requests().len(), 2);
        assert_eq!(store.committed_pages().len(), 2);
        assert_eq!(store.checkpoint(), Some("cycle"));
    }

    #[tokio::test]
    async fn page_limit_stops_before_fetching_an_unbounded_cursor_chain() {
        let mut source = MockSlackSource::new([MockReply::page(
            None,
            page("one", "1700000000.000001"),
            Some("cursor-1".to_owned()),
        )]);
        let mut store = MockImportStore::default();
        let error = run_import(
            &mut source,
            &mut store,
            &ImportParser::default(),
            &mapping(),
            SourceKind::Import,
            provenance(),
            "synthetic-checkpoint",
            ImportRunOptions {
                max_pages: 1,
                ..ImportRunOptions::default()
            },
        )
        .await
        .unwrap_err();
        assert!(matches!(
            error,
            ImportRunError::Source(SourceError::PageLimitExceeded)
        ));
        assert_eq!(source.requests().len(), 1);
        assert_eq!(store.checkpoint(), Some("cursor-1"));
    }

    #[tokio::test]
    async fn input_and_record_limits_fail_before_store_commit() {
        let mut source = MockSlackSource::new([MockReply::page(
            None,
            page("payload exceeds ten bytes", "1700000000.000001"),
            None,
        )]);
        let mut store = MockImportStore::default();
        let error = run_import(
            &mut source,
            &mut store,
            &ImportParser::default(),
            &mapping(),
            SourceKind::Import,
            provenance(),
            "synthetic-checkpoint",
            ImportRunOptions {
                max_input_bytes: 10,
                ..ImportRunOptions::default()
            },
        )
        .await
        .unwrap_err();
        assert!(matches!(
            error,
            ImportRunError::Source(SourceError::InputTooLarge)
        ));
        assert!(store.committed_pages().is_empty());

        let mut source = MockSlackSource::new([MockReply::page(
            None,
            b"[{\"type\":\"message\",\"user\":\"U_SYN\",\"text\":\"one\",\"ts\":\"1700000000.000001\"},{\"type\":\"message\",\"user\":\"U_SYN\",\"text\":\"two\",\"ts\":\"1700000000.000002\"}]".to_vec(),
            None,
        )]);
        let mut store = MockImportStore::default();
        let error = run_import(
            &mut source,
            &mut store,
            &ImportParser::default(),
            &mapping(),
            SourceKind::Import,
            provenance(),
            "synthetic-checkpoint",
            ImportRunOptions {
                max_records: 1,
                ..ImportRunOptions::default()
            },
        )
        .await
        .unwrap_err();
        assert!(matches!(
            error,
            ImportRunError::Source(SourceError::RecordLimitExceeded)
        ));
        assert!(store.committed_pages().is_empty());
    }

    #[tokio::test]
    async fn expired_cursor_keeps_last_committed_page_and_checkpoint_boundary() {
        let mut source = MockSlackSource::new([
            MockReply::page(
                None,
                page("one", "1700000000.000001"),
                Some("cursor-1".to_owned()),
            ),
            MockReply::expired_cursor(),
        ]);
        let mut store = MockImportStore::default();
        let error = run_import(
            &mut source,
            &mut store,
            &ImportParser::default(),
            &mapping(),
            SourceKind::Import,
            provenance(),
            "synthetic-checkpoint",
            ImportRunOptions::default(),
        )
        .await
        .unwrap_err();
        assert!(matches!(
            error,
            ImportRunError::Source(SourceError::CursorExpired)
        ));
        assert_eq!(store.committed_pages().len(), 1);
        assert_eq!(
            store.committed_pages()[0].next_cursor.as_deref(),
            Some("cursor-1")
        );
    }

    #[tokio::test]
    async fn mid_stream_failure_keeps_last_committed_checkpoint_boundary() {
        let mut source = MockSlackSource::new([
            MockReply::page(
                None,
                page("one", "1700000000.000001"),
                Some("cursor-1".to_owned()),
            ),
            MockReply::mid_stream_failure(),
        ]);
        let mut store = MockImportStore::default();
        let error = run_import(
            &mut source,
            &mut store,
            &ImportParser::default(),
            &mapping(),
            SourceKind::Import,
            provenance(),
            "synthetic-checkpoint",
            ImportRunOptions::default(),
        )
        .await
        .unwrap_err();
        assert!(matches!(
            error,
            ImportRunError::Source(SourceError::MidStreamFailure)
        ));
        assert_eq!(source.requests().len(), 2);
        assert_eq!(store.checkpoint(), Some("cursor-1"));
    }

    #[tokio::test]
    async fn store_failure_does_not_advance_checkpoint_or_commit_failed_page() {
        let mut source = MockSlackSource::new([
            MockReply::page(
                None,
                page("one", "1700000000.000001"),
                Some("cursor-1".to_owned()),
            ),
            MockReply::page(
                Some("cursor-1".to_owned()),
                page("two", "1700000000.000002"),
                None,
            ),
        ]);
        let mut store = MockImportStore::default();
        store.fail_on_page(1);
        let error = run_import(
            &mut source,
            &mut store,
            &ImportParser::default(),
            &mapping(),
            SourceKind::Import,
            provenance(),
            "synthetic-checkpoint",
            ImportRunOptions::default(),
        )
        .await
        .unwrap_err();
        assert!(matches!(
            error,
            ImportRunError::Store(StoreError::TransactionFailed)
        ));
        assert_eq!(store.committed_pages().len(), 1);
        assert_eq!(
            store.committed_pages()[0].next_cursor.as_deref(),
            Some("cursor-1")
        );
        assert_eq!(store.checkpoint(), Some("cursor-1"));
    }
}
