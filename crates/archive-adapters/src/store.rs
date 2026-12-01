use crate::attachments::valid_key_version;
use crate::cursor;
use crate::public_collector_commit::{
    PublicCollectorAdmission, lock_public_collector_tx, public_collector_still_allowed_tx,
};
use archive_core::{
    ApplyOutcome, ArchiveError, ArchiveStatus, AuthContext, Author, Change, Channel,
    EmbeddingProvider, FileDelivery, FileInput, FileMetadata, ImportPageMetadata, ImportScope,
    ImportScopeLink, ImportSourcePageState, IngestEvent, IngestPage, IngestReport, Message,
    MessageBody, MessagePage, MessageReactions, MessageSource, MessageWindow, ModelSpec, Page,
    PageRequest, Principal, Reaction, SearchHit, SearchMode, SearchRequest, SearchResponse,
    SlackTs, StoredMessage, ThreadInfo, ThreadResponse, UnresolvedFileInput,
    UnresolvedFileMetadata, UnresolvedFileReason, format_utc_micros, recent_boundary,
    validate_embedding_for_spec,
};
use archive_sources::{CollectorFence, CollectorTarget};
use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx::{PgPool, Postgres, Row, Transaction};
use std::sync::Arc;
use uuid::Uuid;

const MAX_PAGE: u32 = 200;
const MAX_INGEST_EVENTS: usize = 1000;
const MAX_TOKEN_BYTES: usize = 4096;
const MAX_CHECKPOINT_KEY_BYTES: usize = 256;

/// Retention policy used by the disposable synthetic D0 database.  This is
/// intentionally explicit: a deployment must select an approved retention
/// policy before it accepts non-synthetic data.
pub const D0_PURGE_POLICY: &str = "d0_immediate_synthetic";
pub const D0_RETENTION_SECONDS: i64 = 0;

/// A leased background job.  The lease token is a fencing token: every
/// mutation of the job or its result must present the current token.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JobLease {
    pub id: Uuid,
    pub job_type: String,
    pub unique_key: String,
    pub workspace_id: Option<Uuid>,
    pub channel_id: Option<Uuid>,
    pub message_id: Option<Uuid>,
    pub payload: Value,
    pub attempts: i32,
    pub lease_token: Uuid,
    pub lease_expires_at: DateTime<Utc>,
}

/// The outcome of a durable purge attempt.  `RetryPendingExternalObject`
/// means the database work is fenced and safe, but an object store deletion
/// acknowledgement is still required before the file metadata can be
/// removed.  The adapter never reports that state as success.
#[derive(Debug, Clone, Copy, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PurgeStatus {
    Completed,
    RetryPendingExternalObject,
    RetryPendingRetention,
    Rejected,
}

#[derive(Debug, Clone, Deserialize, Eq, PartialEq, Serialize)]
pub struct PurgeResult {
    pub message_id: Uuid,
    pub status: PurgeStatus,
    pub revisions_removed: u64,
    pub embeddings_removed: u64,
    pub event_payloads_purged: u64,
    pub file_links_removed: u64,
    pub files_removed: u64,
    pub jobs_cancelled: u64,
}

/// Read-only status for a reconcile job.  Reconcile is deliberately a DB
/// boundary here; an external Slack source/provider is not invoked by this
/// adapter.
#[derive(Debug, Clone, Deserialize, Eq, PartialEq, Serialize)]
pub struct ReconcileJobStatus {
    pub job_id: Uuid,
    pub message_id: Option<Uuid>,
    pub state: String,
    pub error_code: Option<String>,
    pub attempts: i32,
    pub next_run_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// Authorized metadata required by the byte-delivery boundary.  The store
/// returns this only for a ready file referenced by a currently visible,
/// authorized message.  The object itself is fetched and decrypted by a
/// separate provider; this record never contains plaintext bytes.
#[derive(Debug, Clone, Deserialize, Eq, PartialEq, Serialize)]
pub struct FileDeliveryRecord {
    pub metadata: FileMetadata,
    pub object_ref: String,
    /// SHA-256 of the plaintext, equal to the ledger value.
    pub checksum: Vec<u8>,
    pub crypto_format: String,
    pub key_version: String,
    pub content_bytes: u64,
    /// Kind determined from the stored bytes.
    pub content_kind: String,
    pub object_bytes: u64,
    /// SHA-256 of the ciphertext.
    pub object_sha256: Vec<u8>,
}

/// The result of one embedding worker invocation.  `source_hash` is the hash
/// of the exact source representation embedded by the worker; it is checked
/// against the current message before the vector becomes ready.
#[derive(Debug, Clone)]
pub struct EmbeddingWrite {
    pub job_id: Uuid,
    pub lease_token: Uuid,
    pub message_id: Uuid,
    pub content_version: String,
    pub model_name: String,
    pub model_revision: String,
    pub chunk_index: i32,
    pub source_hash: Vec<u8>,
    pub vector: Vec<f32>,
}

/// One chunk in an atomic embedding batch.  Chunk indexes must be contiguous
/// from zero; no caller can accidentally commit only the first chunk of a
/// long passage.
#[derive(Debug, Clone)]
pub struct EmbeddingChunkWrite {
    pub chunk_index: i32,
    pub vector: Vec<f32>,
}

/// A fenced, all-or-nothing embedding result for one message version/model.
#[derive(Debug, Clone)]
pub struct EmbeddingBatchWrite {
    pub job_id: Uuid,
    pub lease_token: Uuid,
    pub message_id: Uuid,
    pub content_version: String,
    pub model_name: String,
    pub model_revision: String,
    pub source_hash: Vec<u8>,
    pub chunks: Vec<EmbeddingChunkWrite>,
}

#[derive(Clone)]
pub struct PgStore {
    pool: PgPool,
    cursor_key: Vec<u8>,
    embedding_provider: Option<Arc<dyn EmbeddingProvider>>,
    /// Whether the deletion features run: a Slack deletion blanking and
    /// purging the stored message, a same-version content conflict blanking
    /// the stored body, and an edit purging attachments that the new version
    /// no longer references.  They exist for the D0 synthetic fixture only.
    /// For every other mode they are disabled (operator decision 2026-11-09:
    /// "基本的に削除はしない"): a deletion is recorded but nothing is
    /// blanked, hidden or purged, and a conflicting copy is kept beside the
    /// stored one.
    deletion_enforced: bool,
}

/// A message whose body a same-version content conflict blanked; see
/// `PgStore::list_blanked_messages`.  Identity and source hashes only.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BlankedMessage {
    pub message_id: Uuid,
    pub workspace_id: Uuid,
    pub channel_id: Uuid,
    pub source_team_id: String,
    pub source_channel_id: String,
    pub source_ts: SlackTs,
    /// SHA-256 of every import source page whose range covers the message.
    pub import_source_sha256: Vec<String>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BlankedRestoreOutcome {
    Restored,
    /// Dry run: every check passed and nothing was written.
    WouldRestore,
    /// The message is no longer blanked (or no longer exists).
    NotBlanked,
    /// The event does not reproduce the stored identity, version or hash.
    SourceMismatch,
}

/// Subtype of Slack's deleted-thread-parent placeholder (see the parser's
/// `DELETED_PARENT_SUBTYPE`).  Such a placeholder never replaces a message the
/// archive already holds.
const DELETED_PARENT_SUBTYPE: &str = "tombstone";

/// Mode in which the deletion features run (`PgStore::deletion_enforced`).
const DELETION_ENFORCED_MODE: &str = "d0";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ImportCheckpointState {
    Active,
    Complete,
    Unavailable,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ImportCheckpoint {
    pub state: ImportCheckpointState,
    pub next_cursor: Option<String>,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct ImportScopeStatus {
    pub scope_count: u64,
    pub report_count: u64,
    pub records_held: u64,
    pub partial: bool,
    pub page_integrity_complete: bool,
    pub enumeration_complete: bool,
    pub source_limited: bool,
    pub uncertain: u64,
    pub unavailable_threads: u64,
    /// `page_integrity_complete`, except that a page whose only gap is
    /// attachments whose Slack file was deleted (`tombstoned` or `deleted` in
    /// the unresolved-file audit, no held or uncertain record) does not count
    /// as a gap. The deleted file can never be fetched; the message is stored.
    pub page_integrity_complete_allowing_deleted_files: bool,
    /// `partial` under the same exception.
    pub partial_allowing_deleted_files: bool,
    /// Pages whose only gap is deleted Slack files.
    pub deleted_file_pages: u64,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ImportThreadRootSelection {
    pub roots: Vec<SlackTs>,
    pub truncated: bool,
}

/// Open marker written before a replies request. A turn cut by its timeout
/// leaves it behind, so the root is deferred instead of being retried first on
/// every turn.
pub const THREAD_ATTEMPT_OPEN: &str = "attempt_open";
/// Failure codes for one replies attempt. Each open row defers its root for
/// `THREAD_RETRY_BACKOFF_SECONDS` after `failed_at`; other failure codes (for
/// example `thread_not_found`) keep their own explicit retry path.
pub const THREAD_FAILURE_SOURCE: &str = "source_failure";
pub const THREAD_FAILURE_PARSE: &str = "parse_failure";
pub const THREAD_FAILURE_STORE_REJECTED: &str = "store_rejected";
/// A re-read request that failed for a passing reason.  Counted while open,
/// so a thread that keeps failing is passed over in the end.
pub const THREAD_FAILURE_PASSING: &str = "passing_failure";
pub const THREAD_RETRY_BACKOFF_SECONDS: i64 = 3600;

/// Failure codes that mean a re-read thread was not wholly stored.
fn unread_thread_codes() -> Vec<String> {
    [
        THREAD_FAILURE_SOURCE,
        THREAD_FAILURE_PARSE,
        THREAD_FAILURE_STORE_REJECTED,
    ]
    .map(str::to_owned)
    .to_vec()
}

/// How far before a collector window's start older thread parents are
/// checked for replies that arrived after their own window was read.  Slack's
/// free plan shows 90 days of history.
pub const LATE_THREAD_LOOKBACK_SECONDS: i64 = 90 * 86_400;

/// A thread whose newest stored reply is within this long before the window's
/// end is re-read each observation window, to pick up edited replies.
pub const REVISIT_RECENT_REPLY_SECONDS: i64 = 14 * 86_400;

/// A parent older than this may not appear in the older-history read, so its
/// new replies are found only by re-reading the thread.  A little under the
/// lookback, so that no parent falls between the two reads.
pub const REVISIT_OLD_PARENT_SECONDS: i64 = 88 * 86_400;

/// Such an old thread is re-read while its newest stored reply is within this.
pub const REVISIT_OLD_REPLY_SECONDS: i64 = 90 * 86_400;

/// A channel's first completed re-read reaches back this far, to pick up what
/// was missed before re-reading existed.
pub const REVISIT_RECOVERY_REPLY_SECONDS: i64 = 180 * 86_400;

/// Import scope kinds of the reads that never count toward a window's
/// coverage: they are not linked to the window's history scope.
pub const SCOPE_KIND_OLDER_HISTORY: &str = "older_history";
pub const SCOPE_KIND_REVISIT_REPLIES: &str = "revisit_replies";
pub const SCOPE_KIND_REVISIT_DONE: &str = "revisit_done";

/// Threads to re-read in this window that are not done yet.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct RevisitThreadSelection {
    pub roots: Vec<SlackTs>,
    pub truncated: bool,
    /// The channel has no completed re-read yet.
    pub recovery: bool,
}

/// An older thread parent and what Slack's history reports about its replies.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LateThreadCandidate {
    pub root: SlackTs,
    pub reply_count: u64,
    pub latest_reply: Option<SlackTs>,
}

/// Outcome recorded when a bounded replies attempt ends.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ThreadAttemptOutcome {
    /// No failure for this root: a page committed, the turn quota or a rate
    /// limit ended the attempt, or the thread was reported unavailable.
    Settled,
    /// The attempt failed for this root with one of the failure codes above.
    Failed(&'static str),
}

#[derive(Debug, Clone)]
struct MessageRow {
    id: Uuid,
    workspace_id: Uuid,
    channel_id: Uuid,
    source_team_id: String,
    source_channel_id: String,
    source_ts: String,
    thread_root_ts: Option<String>,
    author_slack_user_id: String,
    author_display_name: Option<String>,
    body_text: String,
    body_format: String,
    state: String,
    content_version: String,
}

#[derive(Debug, Clone)]
struct IngestTarget {
    slack_team_id: String,
    slack_channel_id: String,
}

#[derive(Debug, Serialize)]
struct SearchCursorFilter<'a> {
    mode: SearchMode,
    query: &'a str,
    channel_ids: &'a [Uuid],
    sender_ids: &'a [String],
    from: Option<String>,
    to: Option<String>,
    limit: u32,
    model: Option<SearchCursorModel<'a>>,
}

#[derive(Debug, Serialize)]
struct SearchCursorModel<'a> {
    name: &'a str,
    revision: &'a str,
    dimensions: usize,
}

fn search_cursor_filter_hash(request: &SearchRequest, model: Option<&ModelSpec>) -> String {
    let model = model.map(|spec| SearchCursorModel {
        name: &spec.name,
        revision: &spec.revision,
        dimensions: spec.dimensions,
    });
    let filter = SearchCursorFilter {
        mode: request.mode,
        query: &request.query,
        channel_ids: &request.channel_ids,
        sender_ids: &request.sender_ids,
        from: request.from.as_ref().map(|value| value.to_rfc3339()),
        to: request.to.as_ref().map(|value| value.to_rfc3339()),
        limit: request.limit,
        model,
    };
    let encoded = serde_json::to_vec(&filter).expect("search cursor filter is serializable");
    cursor::filter_hash_bytes(&encoded)
}

impl PgStore {
    pub fn new(pool: PgPool, cursor_key: Vec<u8>) -> Result<Self, ArchiveError> {
        if cursor_key.len() < 32 {
            return Err(ArchiveError::InvalidInput("cursor_key_too_short"));
        }
        Ok(Self {
            pool,
            cursor_key,
            embedding_provider: None,
            deletion_enforced: std::env::var("SLACKLOGGER_MODE").ok().as_deref()
                == Some(DELETION_ENFORCED_MODE),
        })
    }

    /// Override the mode-derived deletion setting.  Tests use this to exercise
    /// both behaviors; production code never enables deletion.
    pub fn with_deletion_enforced(mut self, enforced: bool) -> Self {
        self.deletion_enforced = enforced;
        self
    }

    pub fn deletion_enforced(&self) -> bool {
        self.deletion_enforced
    }

    /// Attach the optional real embedding provider used by semantic search
    /// and model-aware worker helpers.  Fake providers remain attachable for
    /// fenced tests, but never make semantic readiness true.
    pub fn with_embedding_provider(
        mut self,
        provider: Arc<dyn EmbeddingProvider>,
    ) -> Result<Self, ArchiveError> {
        provider.spec().validate()?;
        self.embedding_provider = Some(provider);
        Ok(self)
    }

    pub fn new_with_embedding_provider(
        pool: PgPool,
        cursor_key: Vec<u8>,
        provider: Arc<dyn EmbeddingProvider>,
    ) -> Result<Self, ArchiveError> {
        Self::new(pool, cursor_key)?.with_embedding_provider(provider)
    }

    pub fn pool(&self) -> &PgPool {
        &self.pool
    }

    pub async fn migrate(pool: &PgPool) -> Result<(), ArchiveError> {
        sqlx::migrate!("../../migrations")
            .run(pool)
            .await
            .map_err(|_| ArchiveError::Unavailable)
    }

    pub async fn health(&self) -> bool {
        let result = sqlx::query_scalar::<_, bool>(
            "SELECT to_regclass('public.messages') IS NOT NULL AND to_regclass('public.workspaces') IS NOT NULL",
        )
        .fetch_one(&self.pool)
        .await;
        matches!(result, Ok(true))
    }

    pub async fn authenticate(&self, bearer: &str) -> Result<AuthContext, ArchiveError> {
        if bearer.is_empty() || bearer.len() > MAX_TOKEN_BYTES {
            return Err(ArchiveError::Unauthenticated);
        }
        let digest = Sha256::digest(bearer.as_bytes()).to_vec();
        let row = sqlx::query(
            "SELECT p.id
             FROM sessions s
             JOIN principals p ON p.id = s.principal_id
             WHERE s.token_digest = $1
               AND s.slack_identity_link_id IS NULL
               AND s.browser_workspace_id IS NULL
               AND s.browser_generation IS NULL
               AND s.revoked_at IS NULL
               AND s.expires_at > now()
               AND p.status = 'enabled'",
        )
        .bind(digest)
        .fetch_optional(&self.pool)
        .await
        .map_err(map_db_error)?;
        let row = row.ok_or(ArchiveError::Unauthenticated)?;
        let principal_id = row.try_get("id").map_err(|_| ArchiveError::Unavailable)?;
        Ok(AuthContext { principal_id })
    }

    /// Revalidate the exact session that authenticated a request without
    /// retaining the bearer token. The API carries only its SHA-256 digest in
    /// a private request extension and calls this immediately before returning
    /// attachment bytes, so revocation or principal disablement during a
    /// blocking object read fails closed.
    pub async fn validate_session_digest(
        &self,
        auth: &AuthContext,
        token_digest: &[u8; 32],
    ) -> Result<(), ArchiveError> {
        let active: bool = sqlx::query_scalar(
            "SELECT EXISTS (
                 SELECT 1
                 FROM sessions s
                 JOIN principals p ON p.id = s.principal_id
                  WHERE s.token_digest = $1
                    AND s.principal_id = $2
                    AND s.slack_identity_link_id IS NULL
                    AND s.browser_workspace_id IS NULL
                    AND s.browser_generation IS NULL
                    AND s.revoked_at IS NULL
                   AND s.expires_at > clock_timestamp()
                   AND p.status = 'enabled'
             )",
        )
        .bind(token_digest.as_slice())
        .bind(auth.principal_id)
        .fetch_one(&self.pool)
        .await
        .map_err(map_db_error)?;
        if active {
            Ok(())
        } else {
            Err(ArchiveError::Unauthenticated)
        }
    }

    pub async fn me(&self, auth: &AuthContext) -> Result<Principal, ArchiveError> {
        let row = sqlx::query(
            "SELECT id, display_name
             FROM principals
             WHERE id = $1 AND status = 'enabled'",
        )
        .bind(auth.principal_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(map_db_error)?
        .ok_or(ArchiveError::Unauthenticated)?;
        Ok(Principal {
            id: row.try_get("id").map_err(|_| ArchiveError::Unavailable)?,
            display_name: row
                .try_get("display_name")
                .map_err(|_| ArchiveError::Unavailable)?,
        })
    }

    pub async fn channels(
        &self,
        auth: &AuthContext,
        workspace_id: Uuid,
        page: PageRequest,
    ) -> Result<Page<Channel>, ArchiveError> {
        let limit = checked_page_limit(page.limit)?;
        let epoch = self.policy_epoch(auth, workspace_id).await?;
        let filter = cursor::filter_hash("channels:name,id");
        let after = page.cursor.as_deref().map(|raw| {
            cursor::decode(
                &self.cursor_key,
                raw,
                "channels",
                auth.principal_id,
                workspace_id,
                None,
                None,
                epoch,
                &filter,
            )
        });
        let after = match after {
            Some(value) => Some(value?),
            None => None,
        };

        let mut query = String::from(
            "SELECT c.id, c.workspace_id, c.slack_channel_id, c.name, c.kind
             FROM channels c
             JOIN workspaces w ON w.id = c.workspace_id AND w.state = 'enabled'
             JOIN collection_targets ct ON ct.workspace_id = c.workspace_id AND ct.channel_id = c.id AND ct.enabled
             WHERE c.workspace_id = $1 AND c.collected AND public.channel_kind_admitted(c.workspace_id, c.kind)
               AND EXISTS (
                 SELECT 1
                 FROM principals p
                 JOIN slack_identity_links sil ON sil.principal_id = p.id AND sil.workspace_id = c.workspace_id AND sil.verified_at IS NOT NULL
                 JOIN memberships mem ON mem.workspace_id = c.workspace_id AND mem.channel_id = c.id AND mem.slack_user_id = sil.slack_user_id
                 JOIN slack_users smem ON smem.workspace_id = mem.workspace_id AND smem.slack_user_id = mem.slack_user_id AND smem.deleted = false
                 WHERE p.id = $2 AND p.status = 'enabled' AND mem.state = 'active' AND mem.fresh_until > now()
               )",
        );
        if after.is_some() {
            query.push_str(" AND (c.name, c.id) > ($3, $4)");
        }
        let limit_bind = if after.is_some() { 5 } else { 3 };
        query.push_str(&format!(
            " ORDER BY c.name ASC, c.id ASC LIMIT ${limit_bind}"
        ));
        let mut q = sqlx::query(&query)
            .bind(workspace_id)
            .bind(auth.principal_id);
        if let Some(after) = after.as_ref() {
            q = q.bind(&after.sort_key).bind(after.sort_id);
        }
        q = q.bind(limit as i64);
        let rows = q.fetch_all(&self.pool).await.map_err(map_db_error)?;
        let mut items = Vec::with_capacity(rows.len());
        for row in rows.iter() {
            items.push(Channel {
                id: row.try_get("id").map_err(|_| ArchiveError::Unavailable)?,
                workspace_id: row
                    .try_get("workspace_id")
                    .map_err(|_| ArchiveError::Unavailable)?,
                slack_channel_id: row
                    .try_get("slack_channel_id")
                    .map_err(|_| ArchiveError::Unavailable)?,
                name: row.try_get("name").map_err(|_| ArchiveError::Unavailable)?,
                kind: row.try_get("kind").map_err(|_| ArchiveError::Unavailable)?,
            });
        }
        let next_cursor = if items.len() == limit as usize {
            items
                .last()
                .map(|item| {
                    let cursor = cursor::fresh(
                        "channels",
                        auth.principal_id,
                        workspace_id,
                        None,
                        None,
                        epoch,
                        filter.clone(),
                        item.name.clone(),
                        item.id,
                    );
                    cursor::encode(&self.cursor_key, cursor)
                })
                .transpose()?
        } else {
            None
        };
        Ok(Page { items, next_cursor })
    }

    pub async fn messages(
        &self,
        auth: &AuthContext,
        workspace_id: Uuid,
        channel_id: Uuid,
        page: PageRequest,
    ) -> Result<MessagePage, ArchiveError> {
        self.messages_in_window(auth, workspace_id, channel_id, page, MessageWindow::All)
            .await
    }

    pub async fn messages_in_window(
        &self,
        auth: &AuthContext,
        workspace_id: Uuid,
        channel_id: Uuid,
        page: PageRequest,
        window: MessageWindow,
    ) -> Result<MessagePage, ArchiveError> {
        let limit = checked_page_limit(page.limit)?;
        let epoch = self.policy_epoch(auth, workspace_id).await?;
        // `lower` is inclusive and `upper` exclusive. The boundary is computed
        // once per request from the server clock and returned as `cutoff`.
        let (filter, lower, upper, descending, cutoff) = match window {
            MessageWindow::All => (
                cursor::filter_hash("timeline:top-level:created_at,id"),
                None,
                None,
                true,
                None,
            ),
            MessageWindow::OlderThanRecentBoundary => {
                let boundary = recent_boundary(Utc::now());
                (
                    cursor::filter_hash(
                        "timeline:top-level:created_at,id:older-than-recent-boundary:desc",
                    ),
                    None,
                    Some(boundary),
                    true,
                    Some(format_utc_micros(boundary)),
                )
            }
            MessageWindow::CreatedFrom(from) => (
                cursor::filter_hash(&format!(
                    "timeline:top-level:created_at,id:created-from:{}:asc",
                    format_utc_micros(from)
                )),
                Some(from),
                None,
                false,
                None,
            ),
        };
        let after = page.cursor.as_deref().map(|raw| {
            cursor::decode(
                &self.cursor_key,
                raw,
                "messages",
                auth.principal_id,
                workspace_id,
                Some(channel_id),
                None,
                epoch,
                &filter,
            )
        });
        let after = match after {
            Some(value) => Some(value?),
            None => None,
        };
        if let Some(cursor) = after.as_ref() {
            // A cursor must stay on the side of the boundary it was issued for.
            let position = cursor_datetime(&cursor.sort_key)?;
            if !cursor_within_window(position, lower, upper) {
                return Err(ArchiveError::InvalidInput("invalid_cursor"));
            }
        }
        let mut query = String::from(
            "SELECT m.id, m.workspace_id, m.channel_id, m.source_team_id, m.source_channel_id,
                    m.source_ts, m.thread_root_ts, m.author_slack_user_id, su.display_name AS author_display_name,
                    m.body_text, m.body_format, m.state, m.content_version, m.created_at
             FROM messages m
             JOIN workspaces w ON w.id = m.workspace_id AND w.state = 'enabled'
             JOIN channels c ON c.id = m.channel_id AND c.collected AND public.channel_kind_admitted(c.workspace_id, c.kind)
             LEFT JOIN slack_users su ON su.workspace_id = m.workspace_id AND su.slack_user_id = m.author_slack_user_id
             WHERE m.workspace_id = $1 AND m.channel_id = $2 AND m.thread_root_ts IS NULL
               AND m.state = 'visible'
               AND EXISTS (
                 SELECT 1 FROM principals p
                 JOIN slack_identity_links sil ON sil.principal_id = p.id AND sil.workspace_id = m.workspace_id AND sil.verified_at IS NOT NULL
                 JOIN memberships mem ON mem.workspace_id = m.workspace_id AND mem.channel_id = m.channel_id AND mem.slack_user_id = sil.slack_user_id
                 JOIN slack_users smem ON smem.workspace_id = mem.workspace_id AND smem.slack_user_id = mem.slack_user_id AND smem.deleted = false
                 JOIN collection_targets ct ON ct.workspace_id = m.workspace_id AND ct.channel_id = m.channel_id AND ct.enabled
                 WHERE p.id = $3 AND p.status = 'enabled' AND mem.state = 'active' AND mem.fresh_until > now()
               )",
        );
        // Placeholders are numbered in the same order as the binds below.
        let mut next_placeholder = 4_u32;
        if lower.is_some() {
            query.push_str(&format!(" AND m.created_at >= ${next_placeholder}"));
            next_placeholder += 1;
        }
        if upper.is_some() {
            query.push_str(&format!(" AND m.created_at < ${next_placeholder}"));
            next_placeholder += 1;
        }
        if after.is_some() {
            let operator = if descending { "<" } else { ">" };
            query.push_str(&format!(
                " AND (m.created_at, m.id) {operator} (${next_placeholder}, ${})",
                next_placeholder + 1
            ));
            next_placeholder += 2;
        }
        let direction = if descending { "DESC" } else { "ASC" };
        query.push_str(&format!(
            " ORDER BY m.created_at {direction}, m.id {direction} LIMIT ${next_placeholder}"
        ));
        let mut q = sqlx::query(&query)
            .bind(workspace_id)
            .bind(channel_id)
            .bind(auth.principal_id);
        if let Some(from) = lower {
            q = q.bind(from);
        }
        if let Some(before) = upper {
            q = q.bind(before);
        }
        if let Some(after) = after.as_ref() {
            let created = cursor_datetime(&after.sort_key)?;
            q = q.bind(created).bind(after.sort_id);
        }
        q = q.bind(limit as i64);
        let rows = q.fetch_all(&self.pool).await.map_err(map_db_error)?;
        let mut items = Vec::with_capacity(rows.len());
        for row in rows {
            items.push(
                self.hydrate_message(Self::decode_message_row(&row)?)
                    .await?,
            );
        }
        let next_cursor = if items.len() == limit as usize {
            items
                .last()
                .map(|item| {
                    let cursor = cursor::fresh(
                        "messages",
                        auth.principal_id,
                        workspace_id,
                        Some(channel_id),
                        None,
                        epoch,
                        filter.clone(),
                        item_created_at(item),
                        item.id,
                    );
                    cursor::encode(&self.cursor_key, cursor)
                })
                .transpose()?
        } else {
            None
        };
        let names = self.resolve_user_names(workspace_id, items.iter()).await?;
        Ok(MessagePage {
            items,
            next_cursor,
            user_names: names.names,
            user_names_truncated: names.truncated,
            cutoff,
        })
    }

    pub async fn message(
        &self,
        auth: &AuthContext,
        workspace_id: Uuid,
        message_id: Uuid,
    ) -> Result<Message, ArchiveError> {
        let row = self
            .load_message_row(auth, workspace_id, message_id)
            .await?;
        self.hydrate_message(row).await
    }

    pub async fn thread(
        &self,
        auth: &AuthContext,
        workspace_id: Uuid,
        message_id: Uuid,
        page: PageRequest,
    ) -> Result<ThreadResponse, ArchiveError> {
        let limit = checked_page_limit(page.limit)?;
        let row = self
            .load_message_row(auth, workspace_id, message_id)
            .await?;
        let root_ts = row
            .thread_root_ts
            .clone()
            .unwrap_or_else(|| row.source_ts.clone());
        let channel_id = row.channel_id;
        let epoch = self.policy_epoch(auth, workspace_id).await?;
        let filter = cursor::filter_hash(&format!("thread:{root_ts}:created_at,id"));
        let after = page.cursor.as_deref().map(|raw| {
            cursor::decode(
                &self.cursor_key,
                raw,
                "thread",
                auth.principal_id,
                workspace_id,
                Some(channel_id),
                Some(message_id),
                epoch,
                &filter,
            )
        });
        let after = match after {
            Some(value) => Some(value?),
            None => None,
        };
        let parent_row = sqlx::query(
            "SELECT m.id, m.workspace_id, m.channel_id, m.source_team_id, m.source_channel_id,
                    m.source_ts, m.thread_root_ts, m.author_slack_user_id, su.display_name AS author_display_name,
                    m.body_text, m.body_format, m.state, m.content_version, m.created_at
             FROM messages m
             JOIN workspaces w ON w.id = m.workspace_id AND w.state = 'enabled'
             JOIN channels c ON c.id = m.channel_id AND c.workspace_id = m.workspace_id
                              AND c.collected AND public.channel_kind_admitted(c.workspace_id, c.kind)
             LEFT JOIN slack_users su ON su.workspace_id = m.workspace_id AND su.slack_user_id = m.author_slack_user_id
             WHERE m.workspace_id = $1 AND m.channel_id = $2 AND m.source_ts = $3 AND m.thread_root_ts IS NULL
               AND m.state = 'visible'
               AND EXISTS (
                 SELECT 1 FROM principals p
                 JOIN slack_identity_links sil ON sil.principal_id = p.id AND sil.workspace_id = m.workspace_id AND sil.verified_at IS NOT NULL
                 JOIN memberships mem ON mem.workspace_id = m.workspace_id AND mem.channel_id = m.channel_id AND mem.slack_user_id = sil.slack_user_id
                 JOIN slack_users smem ON smem.workspace_id = mem.workspace_id AND smem.slack_user_id = mem.slack_user_id AND smem.deleted = false
                 JOIN collection_targets ct ON ct.workspace_id = m.workspace_id AND ct.channel_id = m.channel_id AND ct.enabled
                 WHERE p.id = $4 AND p.status = 'enabled' AND mem.state = 'active' AND mem.fresh_until > now()
               )",
        )
        .bind(workspace_id)
        .bind(channel_id)
        .bind(&root_ts)
        .bind(auth.principal_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(map_db_error)?;
        let parent = match parent_row {
            Some(row) => Some(
                self.hydrate_message(Self::decode_message_row(&row)?)
                    .await?,
            ),
            None => None,
        };
        let parent_missing = parent.is_none();
        let mut query = String::from(
            "SELECT m.id, m.workspace_id, m.channel_id, m.source_team_id, m.source_channel_id,
                    m.source_ts, m.thread_root_ts, m.author_slack_user_id, su.display_name AS author_display_name,
                    m.body_text, m.body_format, m.state, m.content_version, m.created_at
             FROM messages m
             JOIN workspaces w ON w.id = m.workspace_id AND w.state = 'enabled'
             JOIN channels c ON c.id = m.channel_id AND c.workspace_id = m.workspace_id
                              AND c.collected AND public.channel_kind_admitted(c.workspace_id, c.kind)
             LEFT JOIN slack_users su ON su.workspace_id = m.workspace_id AND su.slack_user_id = m.author_slack_user_id
             WHERE m.workspace_id = $1 AND m.channel_id = $2 AND m.thread_root_ts = $3
               AND m.state = 'visible'
               AND EXISTS (
                 SELECT 1 FROM principals p
                 JOIN slack_identity_links sil ON sil.principal_id = p.id AND sil.workspace_id = m.workspace_id AND sil.verified_at IS NOT NULL
                 JOIN memberships mem ON mem.workspace_id = m.workspace_id AND mem.channel_id = m.channel_id AND mem.slack_user_id = sil.slack_user_id
                 JOIN slack_users smem ON smem.workspace_id = mem.workspace_id AND smem.slack_user_id = mem.slack_user_id AND smem.deleted = false
                 JOIN collection_targets ct ON ct.workspace_id = m.workspace_id AND ct.channel_id = m.channel_id AND ct.enabled
                 WHERE p.id = $4 AND p.status = 'enabled' AND mem.state = 'active' AND mem.fresh_until > now()
               )",
        );
        if after.is_some() {
            query.push_str(" AND (m.created_at, m.id) > ($5, $6)");
        }
        let limit_bind = if after.is_some() { 7 } else { 5 };
        query.push_str(&format!(
            " ORDER BY m.created_at ASC, m.id ASC LIMIT ${limit_bind}"
        ));
        let mut q = sqlx::query(&query)
            .bind(workspace_id)
            .bind(channel_id)
            .bind(&root_ts)
            .bind(auth.principal_id);
        if let Some(after) = after.as_ref() {
            let created = cursor_datetime(&after.sort_key)?;
            q = q.bind(created).bind(after.sort_id);
        }
        q = q.bind(limit as i64);
        let rows = q.fetch_all(&self.pool).await.map_err(map_db_error)?;
        let mut replies = Vec::with_capacity(rows.len());
        for row in rows {
            replies.push(
                self.hydrate_message(Self::decode_message_row(&row)?)
                    .await?,
            );
        }
        let next_cursor = if replies.len() == limit as usize {
            replies
                .last()
                .map(|item| {
                    cursor::encode(
                        &self.cursor_key,
                        cursor::fresh(
                            "thread",
                            auth.principal_id,
                            workspace_id,
                            Some(channel_id),
                            Some(message_id),
                            epoch,
                            filter.clone(),
                            item_created_at(item),
                            item.id,
                        ),
                    )
                })
                .transpose()?
        } else {
            None
        };
        let names = self
            .resolve_user_names(workspace_id, parent.iter().chain(replies.iter()))
            .await?;
        Ok(ThreadResponse {
            parent,
            parent_missing,
            replies: Page {
                items: replies,
                next_cursor,
            },
            user_names: names.names,
            user_names_truncated: names.truncated,
        })
    }

    pub async fn search(
        &self,
        auth: &AuthContext,
        workspace_id: Uuid,
        request: SearchRequest,
    ) -> Result<SearchResponse, ArchiveError> {
        request.validate()?;
        match request.mode {
            SearchMode::Semantic => return self.semantic_search(auth, workspace_id, request).await,
            SearchMode::Hybrid => return Err(ArchiveError::InvalidInput("unsupported_mode")),
            SearchMode::Literal => {}
        }
        let epoch = self.policy_epoch(auth, workspace_id).await?;
        let filter = search_cursor_filter_hash(&request, None);
        let after = request.cursor.as_deref().map(|raw| {
            cursor::decode(
                &self.cursor_key,
                raw,
                "search",
                auth.principal_id,
                workspace_id,
                None,
                None,
                epoch,
                &filter,
            )
        });
        let after = match after {
            Some(value) => Some(value?),
            None => None,
        };

        if !request.channel_ids.is_empty() {
            let visible = sqlx::query_scalar::<_, i64>(
                "SELECT count(*)
                 FROM channels c
                 WHERE c.workspace_id = $1 AND c.id = ANY($2)
                   AND c.collected AND public.channel_kind_admitted(c.workspace_id, c.kind)
                   AND EXISTS (
                     SELECT 1 FROM principals p
                     JOIN slack_identity_links sil ON sil.principal_id = p.id AND sil.workspace_id = c.workspace_id AND sil.verified_at IS NOT NULL
                     JOIN memberships mem ON mem.workspace_id = c.workspace_id AND mem.channel_id = c.id AND mem.slack_user_id = sil.slack_user_id
                     JOIN slack_users smem ON smem.workspace_id = mem.workspace_id AND smem.slack_user_id = mem.slack_user_id AND smem.deleted = false
                     JOIN collection_targets ct ON ct.workspace_id = c.workspace_id AND ct.channel_id = c.id AND ct.enabled
                     JOIN workspaces w ON w.id = c.workspace_id AND w.state = 'enabled'
                     WHERE p.id = $3 AND p.status = 'enabled' AND mem.state = 'active' AND mem.fresh_until > now()
                   )",
            )
            .bind(workspace_id)
            .bind(&request.channel_ids)
            .bind(auth.principal_id)
            .fetch_one(&self.pool)
            .await
            .map_err(map_db_error)?;
            if visible != request.channel_ids.len() as i64 {
                return Err(ArchiveError::NotFound);
            }
        }

        let escaped = escape_like(&request.query);
        let mut query = String::from(
            "SELECT m.id, m.workspace_id, m.channel_id, m.source_team_id, m.source_channel_id,
                    m.source_ts, m.thread_root_ts, m.author_slack_user_id, su.display_name AS author_display_name,
                    m.body_text, m.body_format, m.state, m.content_version, m.created_at
             FROM messages m
             JOIN workspaces w ON w.id = m.workspace_id AND w.state = 'enabled'
             JOIN channels c ON c.id = m.channel_id AND c.collected AND public.channel_kind_admitted(c.workspace_id, c.kind)
             LEFT JOIN slack_users su ON su.workspace_id = m.workspace_id AND su.slack_user_id = m.author_slack_user_id
             WHERE m.workspace_id = $1 AND m.state = 'visible'
               AND m.body_text ILIKE $2 ESCAPE CHR(92)
               AND EXISTS (
                 SELECT 1 FROM principals p
                 JOIN slack_identity_links sil ON sil.principal_id = p.id AND sil.workspace_id = m.workspace_id AND sil.verified_at IS NOT NULL
                 JOIN memberships mem ON mem.workspace_id = m.workspace_id AND mem.channel_id = m.channel_id AND mem.slack_user_id = sil.slack_user_id
                 JOIN slack_users smem ON smem.workspace_id = mem.workspace_id AND smem.slack_user_id = mem.slack_user_id AND smem.deleted = false
                 JOIN collection_targets ct ON ct.workspace_id = m.workspace_id AND ct.channel_id = m.channel_id AND ct.enabled
                 WHERE p.id = $3 AND p.status = 'enabled' AND mem.state = 'active' AND mem.fresh_until > now()
               )",
        );
        let mut bind_index = 4;
        if !request.channel_ids.is_empty() {
            query.push_str(&format!(" AND m.channel_id = ANY(${bind_index})"));
            bind_index += 1;
        }
        if !request.sender_ids.is_empty() {
            query.push_str(&format!(" AND m.author_slack_user_id = ANY(${bind_index})"));
            bind_index += 1;
        }
        if request.from.is_some() {
            query.push_str(&format!(" AND m.created_at >= ${bind_index}"));
            bind_index += 1;
        }
        if request.to.is_some() {
            query.push_str(&format!(" AND m.created_at < ${bind_index}"));
            bind_index += 1;
        }
        if after.is_some() {
            query.push_str(&format!(
                " AND (m.created_at, m.id) < (${}, ${})",
                bind_index,
                bind_index + 1
            ));
            bind_index += 2;
        }
        query.push_str(&format!(
            " ORDER BY m.created_at DESC, m.id DESC LIMIT ${bind_index}"
        ));
        let mut q = sqlx::query(&query)
            .bind(workspace_id)
            .bind(format!("%{escaped}%"))
            .bind(auth.principal_id);
        if !request.channel_ids.is_empty() {
            q = q.bind(&request.channel_ids);
        }
        if !request.sender_ids.is_empty() {
            q = q.bind(&request.sender_ids);
        }
        if let Some(from) = request.from {
            q = q.bind(from);
        }
        if let Some(to) = request.to {
            q = q.bind(to);
        }
        if let Some(after) = after.as_ref() {
            let created = cursor_datetime(&after.sort_key)?;
            q = q.bind(created).bind(after.sort_id);
        }
        q = q.bind(request.limit as i64);
        let rows = q.fetch_all(&self.pool).await.map_err(map_db_error)?;
        let mut items = Vec::with_capacity(rows.len());
        for row in rows {
            let message = self
                .hydrate_message(Self::decode_message_row(&row)?)
                .await?;
            items.push(SearchHit {
                message,
                score: None,
            });
        }
        let next_cursor = if items.len() == request.limit as usize {
            items
                .last()
                .map(|hit| {
                    cursor::encode(
                        &self.cursor_key,
                        cursor::fresh(
                            "search",
                            auth.principal_id,
                            workspace_id,
                            None,
                            None,
                            epoch,
                            filter.clone(),
                            item_created_at(&hit.message),
                            hit.message.id,
                        ),
                    )
                })
                .transpose()?
        } else {
            None
        };
        let names = self
            .resolve_user_names(workspace_id, items.iter().map(|hit| &hit.message))
            .await?;
        Ok(SearchResponse {
            items,
            next_cursor,
            executed_modes: vec![SearchMode::Literal],
            partial: false,
            user_names: names.names,
            user_names_truncated: names.truncated,
        })
    }

    pub async fn status(
        &self,
        auth: &AuthContext,
        workspace_id: Uuid,
    ) -> Result<ArchiveStatus, ArchiveError> {
        self.policy_epoch(auth, workspace_id).await?;
        let channel_count = sqlx::query_scalar::<_, i64>(
            "SELECT count(*)
             FROM channels c
             JOIN workspaces w ON w.id = c.workspace_id AND w.state = 'enabled'
             JOIN collection_targets ct ON ct.workspace_id = c.workspace_id
                                        AND ct.channel_id = c.id AND ct.enabled
             WHERE c.workspace_id = $1 AND c.collected AND public.channel_kind_admitted(c.workspace_id, c.kind)
               AND EXISTS (
                 SELECT 1 FROM principals p
                 JOIN slack_identity_links sil ON sil.principal_id = p.id AND sil.workspace_id = c.workspace_id AND sil.verified_at IS NOT NULL
                 JOIN memberships mem ON mem.workspace_id = c.workspace_id AND mem.channel_id = c.id AND mem.slack_user_id = sil.slack_user_id
                 JOIN slack_users smem ON smem.workspace_id = mem.workspace_id AND smem.slack_user_id = mem.slack_user_id AND smem.deleted = false
                 WHERE p.id = $2 AND p.status = 'enabled' AND mem.state = 'active' AND mem.fresh_until > now()
               )",
        )
        .bind(workspace_id)
        .bind(auth.principal_id)
        .fetch_one(&self.pool)
        .await
        .map_err(map_db_error)?;
        let message_count = sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM messages m
             JOIN workspaces w ON w.id = m.workspace_id AND w.state = 'enabled'
             JOIN channels c ON c.id = m.channel_id AND c.workspace_id = m.workspace_id
                              AND c.collected AND public.channel_kind_admitted(c.workspace_id, c.kind)
             JOIN collection_targets ct ON ct.workspace_id = m.workspace_id
                                        AND ct.channel_id = m.channel_id AND ct.enabled
             WHERE m.workspace_id = $1 AND m.state = 'visible'
               AND EXISTS (
                 SELECT 1 FROM principals p
                 JOIN slack_identity_links sil ON sil.principal_id = p.id AND sil.workspace_id = m.workspace_id AND sil.verified_at IS NOT NULL
                 JOIN memberships mem ON mem.workspace_id = m.workspace_id AND mem.channel_id = m.channel_id AND mem.slack_user_id = sil.slack_user_id
                 JOIN slack_users smem ON smem.workspace_id = mem.workspace_id AND smem.slack_user_id = mem.slack_user_id AND smem.deleted = false
                 WHERE p.id = $2 AND p.status = 'enabled' AND mem.state = 'active' AND mem.fresh_until > now()
               )",
        )
        .bind(workspace_id)
        .bind(auth.principal_id)
        .fetch_one(&self.pool)
        .await
        .map_err(map_db_error)?;
        let pending_jobs = sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM jobs j
             JOIN workspaces w ON w.id = j.workspace_id AND w.state = 'enabled'
             JOIN channels jc ON jc.id = j.channel_id AND jc.workspace_id = j.workspace_id
                              AND jc.collected AND public.channel_kind_admitted(jc.workspace_id, jc.kind)
             JOIN collection_targets jct ON jct.workspace_id = j.workspace_id
                                         AND jct.channel_id = j.channel_id AND jct.enabled
             WHERE j.workspace_id = $1 AND j.state IN ('queued', 'running', 'retry_wait')
               AND j.channel_id IS NOT NULL
               AND EXISTS (
                 SELECT 1 FROM principals p
                 JOIN slack_identity_links sil ON sil.principal_id = p.id AND sil.workspace_id = $1 AND sil.verified_at IS NOT NULL
                 JOIN memberships mem ON mem.workspace_id = $1 AND mem.channel_id = j.channel_id AND mem.slack_user_id = sil.slack_user_id
                 JOIN slack_users smem ON smem.workspace_id = mem.workspace_id AND smem.slack_user_id = mem.slack_user_id AND smem.deleted = false
                 WHERE p.id = $2 AND p.status = 'enabled' AND mem.state = 'active' AND mem.fresh_until > now()
               )",
        )
        .bind(workspace_id)
        .bind(auth.principal_id)
        .fetch_one(&self.pool)
        .await
        .map_err(map_db_error)?;
        let semantic_ready = self.semantic_ready().await;
        Ok(ArchiveStatus {
            channel_count,
            message_count,
            pending_jobs,
            semantic_ready,
            mode: if semantic_ready {
                "literal+semantic".to_string()
            } else {
                "literal".to_string()
            },
        })
    }

    pub async fn file_metadata(
        &self,
        auth: &AuthContext,
        workspace_id: Uuid,
        file_id: Uuid,
    ) -> Result<FileMetadata, ArchiveError> {
        let row = sqlx::query(
            "SELECT f.id, f.name, f.mime_type, f.size_bytes, f.state,
                    o.content_kind, o.content_bytes
             FROM files f
             JOIN message_files mf ON mf.file_id = f.id
             JOIN messages m ON m.id = mf.message_id AND m.workspace_id = f.workspace_id AND m.state = 'visible'
             LEFT JOIN file_objects o ON o.workspace_id = f.workspace_id AND o.object_ref = f.object_ref
                  AND o.slack_file_id = f.slack_file_id AND o.hold_reason IS NULL
                  AND o.content_sha256 = f.checksum AND o.crypto_format = f.crypto_format
                  AND o.key_version = f.key_version
                  AND (f.size_bytes IS NULL OR o.content_bytes = f.size_bytes)
             WHERE f.id = $1 AND f.workspace_id = $2
               AND EXISTS (
                 SELECT 1 FROM principals p
                 JOIN slack_identity_links sil ON sil.principal_id = p.id AND sil.workspace_id = m.workspace_id AND sil.verified_at IS NOT NULL
                 JOIN memberships mem ON mem.workspace_id = m.workspace_id AND mem.channel_id = m.channel_id AND mem.slack_user_id = sil.slack_user_id
                 JOIN slack_users smem ON smem.workspace_id = mem.workspace_id AND smem.slack_user_id = mem.slack_user_id AND smem.deleted = false
                 JOIN collection_targets ct ON ct.workspace_id = m.workspace_id AND ct.channel_id = m.channel_id AND ct.enabled
                 JOIN channels c ON c.id = m.channel_id AND c.collected AND public.channel_kind_admitted(c.workspace_id, c.kind)
                 JOIN workspaces w ON w.id = m.workspace_id AND w.state = 'enabled'
                 WHERE p.id = $3 AND p.status = 'enabled' AND mem.state = 'active' AND mem.fresh_until > now()
               )
             LIMIT 1",
        )
        .bind(file_id)
        .bind(workspace_id)
        .bind(auth.principal_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(map_db_error)?
        .ok_or(ArchiveError::NotFound)?;
        let state: String = row
            .try_get("state")
            .map_err(|_| ArchiveError::Unavailable)?;
        if state != "ready" {
            return Err(ArchiveError::Unavailable);
        }
        let mime_type: Option<String> = row
            .try_get("mime_type")
            .map_err(|_| ArchiveError::Unavailable)?;
        Ok(FileMetadata {
            id: row.try_get("id").map_err(|_| ArchiveError::Unavailable)?,
            name: row.try_get("name").map_err(|_| ArchiveError::Unavailable)?,
            delivery: stored_file_delivery(&row, mime_type.as_deref())?,
            mime_type,
            size: row
                .try_get("size_bytes")
                .map_err(|_| ArchiveError::Unavailable)?,
            state,
            unavailable_reason: None,
        })
    }

    /// Load the cryptographic locator for an authorized ready file.  This is
    /// a narrow hand-off to the byte provider: all authorization is repeated
    /// in SQL and every locator/format field is validated before it crosses
    /// the adapter boundary.  Missing or malformed delivery metadata is an
    /// availability failure, while an inaccessible resource stays hidden as
    /// `NotFound`.
    pub async fn file_delivery_record(
        &self,
        auth: &AuthContext,
        workspace_id: Uuid,
        file_id: Uuid,
    ) -> Result<FileDeliveryRecord, ArchiveError> {
        let row = sqlx::query(
            "SELECT f.id, f.name, f.mime_type, f.size_bytes, f.state,
                    f.object_ref, f.checksum, f.crypto_format, f.key_version,
                    o.content_kind, o.content_bytes, o.object_bytes, o.object_sha256,
                    EXISTS (SELECT 1 FROM file_objects h
                            WHERE h.workspace_id = f.workspace_id
                              AND h.object_ref = f.object_ref
                              AND h.hold_reason IS NOT NULL) AS held
             FROM files f
             JOIN message_files mf ON mf.file_id = f.id
             JOIN messages m ON m.id = mf.message_id
                            AND m.workspace_id = f.workspace_id
                            AND m.state = 'visible'
             JOIN workspaces w ON w.id = m.workspace_id AND w.state = 'enabled'
             JOIN channels c ON c.id = m.channel_id AND c.workspace_id = m.workspace_id
                              AND c.collected AND public.channel_kind_admitted(c.workspace_id, c.kind)
             JOIN collection_targets ct ON ct.workspace_id = m.workspace_id
                                        AND ct.channel_id = m.channel_id AND ct.enabled
             LEFT JOIN file_objects o ON o.workspace_id = f.workspace_id
                                     AND o.object_ref = f.object_ref
                                     AND o.slack_file_id = f.slack_file_id
                                     AND o.hold_reason IS NULL
                                     AND o.content_sha256 = f.checksum
                                     AND o.crypto_format = f.crypto_format
                                     AND o.key_version = f.key_version
                                     AND (f.size_bytes IS NULL OR o.content_bytes = f.size_bytes)
             WHERE f.id = $1 AND f.workspace_id = $2
               AND EXISTS (
                 SELECT 1
                 FROM principals p
                 JOIN slack_identity_links sil ON sil.principal_id = p.id
                                              AND sil.workspace_id = m.workspace_id
                                              AND sil.verified_at IS NOT NULL
                 JOIN memberships mem ON mem.workspace_id = m.workspace_id
                                      AND mem.channel_id = m.channel_id
                                      AND mem.slack_user_id = sil.slack_user_id
                 JOIN slack_users smem ON smem.workspace_id = mem.workspace_id
                                       AND smem.slack_user_id = mem.slack_user_id
                                       AND smem.deleted = false
                 WHERE p.id = $3 AND p.status = 'enabled'
                   AND mem.state = 'active' AND mem.fresh_until > clock_timestamp()
               )
             LIMIT 1",
        )
        .bind(file_id)
        .bind(workspace_id)
        .bind(auth.principal_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(map_db_error)?
        .ok_or(ArchiveError::NotFound)?;

        // A held object is hidden like a file the viewer cannot see.
        if row.try_get("held").map_err(|_| ArchiveError::Unavailable)? {
            return Err(ArchiveError::NotFound);
        }
        let state: String = row
            .try_get("state")
            .map_err(|_| ArchiveError::Unavailable)?;
        if state != "ready" {
            return Err(ArchiveError::Unavailable);
        }
        // A ready row without a released ledger row of its current size is
        // never delivered.  The size can change without the row being reset.
        let ledger = |name: &str| {
            row.try_get::<Option<i64>, _>(name)
                .map_err(|_| ArchiveError::Unavailable)?
                .and_then(|value| u64::try_from(value).ok())
                .ok_or(ArchiveError::Unavailable)
        };
        let content_bytes = ledger("content_bytes")?;
        let object_bytes = ledger("object_bytes")?;
        let content_kind: String = row
            .try_get::<Option<String>, _>("content_kind")
            .map_err(|_| ArchiveError::Unavailable)?
            .ok_or(ArchiveError::Unavailable)?;
        let object_sha256: Vec<u8> = row
            .try_get::<Option<Vec<u8>>, _>("object_sha256")
            .map_err(|_| ArchiveError::Unavailable)?
            .filter(|value| value.len() == 32)
            .ok_or(ArchiveError::Unavailable)?;
        let mime_type: Option<String> = row
            .try_get("mime_type")
            .map_err(|_| ArchiveError::Unavailable)?;
        let metadata = FileMetadata {
            id: row.try_get("id").map_err(|_| ArchiveError::Unavailable)?,
            name: row.try_get("name").map_err(|_| ArchiveError::Unavailable)?,
            delivery: FileDelivery::for_stored(&content_kind, mime_type.as_deref(), content_bytes),
            mime_type,
            size: row
                .try_get("size_bytes")
                .map_err(|_| ArchiveError::Unavailable)?,
            state,
            unavailable_reason: None,
        };
        let object_ref: String = row
            .try_get::<Option<String>, _>("object_ref")
            .map_err(|_| ArchiveError::Unavailable)?
            .ok_or(ArchiveError::Unavailable)?;
        validate_canonical_object_ref(&object_ref)?;
        let checksum: Vec<u8> = row
            .try_get::<Option<Vec<u8>>, _>("checksum")
            .map_err(|_| ArchiveError::Unavailable)?
            .ok_or(ArchiveError::Unavailable)?;
        if checksum.len() != 32 {
            return Err(ArchiveError::Unavailable);
        }
        let crypto_format: String = row
            .try_get::<Option<String>, _>("crypto_format")
            .map_err(|_| ArchiveError::Unavailable)?
            .ok_or(ArchiveError::Unavailable)?;
        let key_version: String = row
            .try_get::<Option<String>, _>("key_version")
            .map_err(|_| ArchiveError::Unavailable)?
            .ok_or(ArchiveError::Unavailable)?;
        if crypto_format != "age-v1" || !valid_key_version(&key_version) {
            return Err(ArchiveError::Unavailable);
        }

        Ok(FileDeliveryRecord {
            metadata,
            object_ref,
            checksum,
            crypto_format,
            key_version,
            content_bytes,
            content_kind,
            object_bytes,
            object_sha256,
        })
    }

    /// Commit a file worker's encrypted-object metadata under a live
    /// `file_download` lease.  This method never fetches or uploads bytes;
    /// the caller supplies a locator and checksum after an approved local
    /// provider has completed the transfer and registered the object in
    /// `file_objects`.  The same transaction makes the file ready and releases
    /// the ledger row.  A delete/edit that removed the
    /// message reference wins under the same channel/source/message lock order
    /// as ingest and purge, so a late worker result is fenced and returns
    /// `false` without making a deleted file ready.
    // The worker contract intentionally keeps lease, file identity, locator,
    // checksum, and crypto metadata separate so each fence is explicit at the
    // database boundary; grouping them would make accidental omission easier.
    #[allow(clippy::too_many_arguments)]
    pub async fn complete_file_download(
        &self,
        job_id: Uuid,
        lease_token: Uuid,
        file_id: Uuid,
        object_ref: &str,
        checksum: &[u8],
        crypto_format: &str,
        key_version: &str,
    ) -> Result<bool, ArchiveError> {
        validate_canonical_object_ref(object_ref)?;
        if checksum.len() != 32 {
            return Err(ArchiveError::InvalidInput("invalid_file_checksum"));
        }
        if crypto_format != "age-v1" || !valid_key_version(key_version) {
            return Err(ArchiveError::InvalidInput("invalid_file_crypto_metadata"));
        }

        let mut tx = self.pool.begin().await.map_err(map_db_error)?;
        let job = sqlx::query(
            "SELECT job_type, workspace_id, channel_id, message_id, payload
             FROM jobs
             WHERE id = $1 AND lease_token = $2 AND state = 'running'
               AND lease_expires_at > clock_timestamp()",
        )
        .bind(job_id)
        .bind(lease_token)
        .fetch_optional(&mut *tx)
        .await
        .map_err(map_db_error)?;
        let Some(job) = job else {
            tx.rollback().await.map_err(map_db_error)?;
            return Ok(false);
        };
        let job_type: String = job
            .try_get("job_type")
            .map_err(|_| ArchiveError::Unavailable)?;
        if job_type != "file_download" {
            tx.rollback().await.map_err(map_db_error)?;
            return Err(ArchiveError::InvalidInput("not_file_download_job"));
        }
        let workspace_id: Option<Uuid> = job
            .try_get("workspace_id")
            .map_err(|_| ArchiveError::Unavailable)?;
        let job_channel_id: Option<Uuid> = job
            .try_get("channel_id")
            .map_err(|_| ArchiveError::Unavailable)?;
        let message_id: Option<Uuid> = job
            .try_get("message_id")
            .map_err(|_| ArchiveError::Unavailable)?;
        let payload: Value = job
            .try_get("payload")
            .map_err(|_| ArchiveError::Unavailable)?;
        let payload_file_id = payload
            .get("file_id")
            .and_then(Value::as_str)
            .and_then(|value| Uuid::parse_str(value).ok());
        let Some(message_id) = message_id else {
            let cancelled =
                cancel_running_job_tx(&mut tx, job_id, lease_token, "file_job_invalid").await?;
            if !cancelled {
                tx.rollback().await.map_err(map_db_error)?;
                return Ok(false);
            }
            tx.commit().await.map_err(map_db_error)?;
            return Ok(false);
        };
        if payload_file_id != Some(file_id) {
            let cancelled =
                cancel_running_job_tx(&mut tx, job_id, lease_token, "file_job_identity_mismatch")
                    .await?;
            if !cancelled {
                tx.rollback().await.map_err(map_db_error)?;
                return Ok(false);
            }
            tx.commit().await.map_err(map_db_error)?;
            return Ok(false);
        }

        let target = sqlx::query(
            "SELECT workspace_id, channel_id, source_channel_id, source_ts
             FROM messages WHERE id = $1",
        )
        .bind(message_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(map_db_error)?;
        let Some(target) = target else {
            let cancelled =
                cancel_running_job_tx(&mut tx, job_id, lease_token, "file_source_missing").await?;
            if !cancelled {
                tx.rollback().await.map_err(map_db_error)?;
                return Ok(false);
            }
            tx.commit().await.map_err(map_db_error)?;
            return Ok(false);
        };
        let target_workspace_id: Uuid = target
            .try_get("workspace_id")
            .map_err(|_| ArchiveError::Unavailable)?;
        let target_channel_id: Uuid = target
            .try_get("channel_id")
            .map_err(|_| ArchiveError::Unavailable)?;
        let source_channel_id: String = target
            .try_get("source_channel_id")
            .map_err(|_| ArchiveError::Unavailable)?;
        let source_ts: String = target
            .try_get("source_ts")
            .map_err(|_| ArchiveError::Unavailable)?;
        if workspace_id != Some(target_workspace_id) || job_channel_id != Some(target_channel_id) {
            let cancelled =
                cancel_running_job_tx(&mut tx, job_id, lease_token, "file_job_scope_mismatch")
                    .await?;
            if !cancelled {
                tx.rollback().await.map_err(map_db_error)?;
                return Ok(false);
            }
            tx.commit().await.map_err(map_db_error)?;
            return Ok(false);
        }
        lock_channel_tx(&mut tx, target_workspace_id, &source_channel_id).await?;
        lock_source_key_tx(&mut tx, target_workspace_id, &source_channel_id, &source_ts).await?;

        let message = sqlx::query("SELECT state FROM messages WHERE id = $1 FOR UPDATE")
            .bind(message_id)
            .fetch_optional(&mut *tx)
            .await
            .map_err(map_db_error)?;
        let Some(message) = message else {
            let cancelled =
                cancel_running_job_tx(&mut tx, job_id, lease_token, "file_source_missing").await?;
            if !cancelled {
                tx.rollback().await.map_err(map_db_error)?;
                return Ok(false);
            }
            tx.commit().await.map_err(map_db_error)?;
            return Ok(false);
        };
        let state: String = message
            .try_get("state")
            .map_err(|_| ArchiveError::Unavailable)?;
        if state != "visible" {
            let cancelled =
                cancel_running_job_tx(&mut tx, job_id, lease_token, "file_source_obsolete").await?;
            if !cancelled {
                tx.rollback().await.map_err(map_db_error)?;
                return Ok(false);
            }
            tx.commit().await.map_err(map_db_error)?;
            return Ok(false);
        }

        let file = sqlx::query(
            "SELECT workspace_id, object_ref, checksum, crypto_format, key_version, state
             FROM files WHERE id = $1 FOR UPDATE",
        )
        .bind(file_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(map_db_error)?;
        let Some(file) = file else {
            let cancelled =
                cancel_running_job_tx(&mut tx, job_id, lease_token, "file_source_missing").await?;
            if !cancelled {
                tx.rollback().await.map_err(map_db_error)?;
                return Ok(false);
            }
            tx.commit().await.map_err(map_db_error)?;
            return Ok(false);
        };
        let file_workspace_id: Uuid = file
            .try_get("workspace_id")
            .map_err(|_| ArchiveError::Unavailable)?;
        let linked = sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS (
                 SELECT 1 FROM message_files
                 WHERE message_id = $1 AND file_id = $2
             )",
        )
        .bind(message_id)
        .bind(file_id)
        .fetch_one(&mut *tx)
        .await
        .map_err(map_db_error)?;
        if file_workspace_id != target_workspace_id || !linked {
            let cancelled =
                cancel_running_job_tx(&mut tx, job_id, lease_token, "file_source_obsolete").await?;
            if !cancelled {
                tx.rollback().await.map_err(map_db_error)?;
                return Ok(false);
            }
            tx.commit().await.map_err(map_db_error)?;
            return Ok(false);
        }
        let object_is_retired = sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS (
                 SELECT 1 FROM file_object_uuid_registry
                 WHERE workspace_id = $1 AND object_ref = $2
             )",
        )
        .bind(target_workspace_id)
        .bind(object_ref)
        .fetch_one(&mut *tx)
        .await
        .map_err(map_db_error)?;
        if object_is_retired {
            let cancelled =
                cancel_running_job_tx(&mut tx, job_id, lease_token, "file_object_retired").await?;
            if !cancelled {
                tx.rollback().await.map_err(map_db_error)?;
                return Ok(false);
            }
            tx.commit().await.map_err(map_db_error)?;
            return Ok(false);
        }
        let existing_state: String = file
            .try_get("state")
            .map_err(|_| ArchiveError::Unavailable)?;
        if existing_state == "purged" {
            let cancelled =
                cancel_running_job_tx(&mut tx, job_id, lease_token, "file_source_obsolete").await?;
            if !cancelled {
                tx.rollback().await.map_err(map_db_error)?;
                return Ok(false);
            }
            tx.commit().await.map_err(map_db_error)?;
            return Ok(false);
        }
        if existing_state == "ready" {
            let existing_ref = file
                .try_get::<Option<String>, _>("object_ref")
                .map_err(|_| ArchiveError::Unavailable)?;
            let existing_checksum = file
                .try_get::<Option<Vec<u8>>, _>("checksum")
                .map_err(|_| ArchiveError::Unavailable)?;
            let existing_format = file
                .try_get::<Option<String>, _>("crypto_format")
                .map_err(|_| ArchiveError::Unavailable)?;
            let existing_key = file
                .try_get::<Option<String>, _>("key_version")
                .map_err(|_| ArchiveError::Unavailable)?;
            if existing_ref.as_deref() != Some(object_ref)
                || existing_checksum.as_deref() != Some(checksum)
                || existing_format.as_deref() != Some(crypto_format)
                || existing_key.as_deref() != Some(key_version)
            {
                let cancelled =
                    cancel_running_job_tx(&mut tx, job_id, lease_token, "file_metadata_conflict")
                        .await?;
                if !cancelled {
                    tx.rollback().await.map_err(map_db_error)?;
                    return Ok(false);
                }
                tx.commit().await.map_err(map_db_error)?;
                return Ok(false);
            }
        }

        // Only an object recorded for this Slack file with the same plaintext
        // digest and key version can be published.
        let registered = sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS (
                 SELECT 1 FROM file_objects o
                 JOIN files f ON f.workspace_id = o.workspace_id
                             AND f.slack_file_id = o.slack_file_id
                 WHERE f.id = $1 AND o.workspace_id = $2 AND o.object_ref = $3
                   AND o.origin = 'fetched' AND o.content_sha256 = $4
                   AND o.crypto_format = $5 AND o.key_version = $6
             )",
        )
        .bind(file_id)
        .bind(target_workspace_id)
        .bind(object_ref)
        .bind(checksum.to_vec())
        .bind(crypto_format)
        .bind(key_version)
        .fetch_one(&mut *tx)
        .await
        .map_err(map_db_error)?;
        if !registered {
            let cancelled =
                cancel_running_job_tx(&mut tx, job_id, lease_token, "file_object_unregistered")
                    .await?;
            if !cancelled {
                tx.rollback().await.map_err(map_db_error)?;
                return Ok(false);
            }
            tx.commit().await.map_err(map_db_error)?;
            return Ok(false);
        }

        // Reserve every published object UUID for its first file row before
        // writing the current locator.  The immutable allocation row closes
        // the race between a separate retired-registry check and another
        // file's retirement of the same current object: a conflicting owner
        // remains visible even after that owner's `files` row is cleared or
        // deleted.  The unique index on `files` remains a second invariant
        // check for legacy/direct SQL writers.
        sqlx::query(
            "INSERT INTO file_object_uuid_allocations
                 (workspace_id, object_ref, owner_file_id)
             VALUES ($1, $2, $3)
             ON CONFLICT (workspace_id, object_ref) DO NOTHING",
        )
        .bind(target_workspace_id)
        .bind(object_ref)
        .bind(file_id)
        .execute(&mut *tx)
        .await
        .map_err(map_db_error)?;
        let object_owner = sqlx::query_scalar::<_, Uuid>(
            "SELECT owner_file_id FROM file_object_uuid_allocations
             WHERE workspace_id = $1 AND object_ref = $2",
        )
        .bind(target_workspace_id)
        .bind(object_ref)
        .fetch_one(&mut *tx)
        .await
        .map_err(map_db_error)?;
        if object_owner != file_id {
            let cancelled =
                cancel_running_job_tx(&mut tx, job_id, lease_token, "file_object_in_use").await?;
            if !cancelled {
                tx.rollback().await.map_err(map_db_error)?;
                return Ok(false);
            }
            tx.commit().await.map_err(map_db_error)?;
            return Ok(false);
        }
        if existing_state != "ready" {
            sqlx::query(
                "UPDATE files
                 SET object_ref = $2, checksum = $3, crypto_format = $4,
                     key_version = $5, state = 'ready', unavailable_reason = NULL,
                     updated_at = clock_timestamp()
                 WHERE id = $1",
            )
            .bind(file_id)
            .bind(object_ref)
            .bind(checksum.to_vec())
            .bind(crypto_format)
            .bind(key_version)
            .execute(&mut *tx)
            .await
            .map_err(map_db_error)?;
        }
        sqlx::query(
            "UPDATE file_objects SET hold_reason = NULL
             WHERE workspace_id = $1 AND object_ref = $2 AND hold_reason IS NOT NULL",
        )
        .bind(target_workspace_id)
        .bind(object_ref)
        .execute(&mut *tx)
        .await
        .map_err(map_db_error)?;
        let completed = sqlx::query(
            "UPDATE jobs SET state = 'succeeded', lease_token = NULL,
                    lease_expires_at = NULL, completed_at = clock_timestamp(),
                    updated_at = clock_timestamp()
             WHERE id = $1 AND lease_token = $2 AND job_type = 'file_download'
               AND state = 'running' AND lease_expires_at > clock_timestamp()",
        )
        .bind(job_id)
        .bind(lease_token)
        .execute(&mut *tx)
        .await
        .map_err(map_db_error)?;
        if completed.rows_affected() != 1 {
            tx.rollback().await.map_err(map_db_error)?;
            return Ok(false);
        }
        tx.commit().await.map_err(map_db_error)?;
        Ok(true)
    }

    /// Run exact pgvector cosine search over only current, visible, and
    /// authorized messages.  Authorization is part of the candidate CTE, so
    /// an ANN/top-k stage can never rank an untrusted candidate before the
    /// tenant and membership filters are applied.
    async fn semantic_search(
        &self,
        auth: &AuthContext,
        workspace_id: Uuid,
        request: SearchRequest,
    ) -> Result<SearchResponse, ArchiveError> {
        let epoch = self.policy_epoch(auth, workspace_id).await?;
        self.ensure_visible_channels(auth, workspace_id, &request.channel_ids)
            .await?;
        let (provider, spec) = self.semantic_provider().await?;
        let query_vector = provider
            .embed_query(&request.query)
            .await
            .map_err(map_semantic_provider_error)?;
        validate_embedding_for_spec(&query_vector, &spec)
            .map_err(|_| ArchiveError::SemanticUnavailable)?;

        let filter = search_cursor_filter_hash(&request, Some(&spec));
        let after = request.cursor.as_deref().map(|raw| {
            cursor::decode(
                &self.cursor_key,
                raw,
                "search",
                auth.principal_id,
                workspace_id,
                None,
                None,
                epoch,
                &filter,
            )
        });
        let after = match after {
            Some(value) => Some(value?),
            None => None,
        };

        // `$1..$6` are deliberately fixed so every dynamic predicate is
        // bound after the model and principal identity.  The authorization
        // joins live inside semantic_hits, before grouping/max similarity.
        let mut query = String::from(
            "WITH semantic_hits AS (
                 SELECT m2.id AS message_id,
                        MAX(1.0 - (e.vector <=> CAST($2 AS vector))) AS score
                 FROM embeddings e
                 JOIN embedding_models em ON em.name = e.model_name
                                          AND em.revision = e.model_revision
                                          AND em.dimensions = e.dimensions
                                          AND em.state = 'ready'
                                          AND em.is_fake = false
                 JOIN messages m2 ON m2.id = e.message_id
                                  AND m2.workspace_id = $1
                                  AND m2.state = 'visible'
                                  AND m2.body_text IS NOT NULL
                                  AND m2.content_version = e.content_version
                                  AND m2.content_hash = e.source_hash
                 JOIN workspaces w2 ON w2.id = m2.workspace_id AND w2.state = 'enabled'
                 JOIN channels c2 ON c2.id = m2.channel_id
                                  AND c2.workspace_id = m2.workspace_id
                                  AND c2.collected AND public.channel_kind_admitted(c2.workspace_id, c2.kind)
                 JOIN collection_targets ct2 ON ct2.workspace_id = m2.workspace_id
                                             AND ct2.channel_id = m2.channel_id
                                             AND ct2.enabled
                 JOIN principals p2 ON p2.id = $6 AND p2.status = 'enabled'
                 JOIN slack_identity_links sil2 ON sil2.principal_id = p2.id
                                               AND sil2.workspace_id = m2.workspace_id
                                               AND sil2.verified_at IS NOT NULL
                 JOIN memberships mem2 ON mem2.workspace_id = m2.workspace_id
                                      AND mem2.channel_id = m2.channel_id
                                      AND mem2.slack_user_id = sil2.slack_user_id
                                      AND mem2.state = 'active'
                                      AND mem2.fresh_until > now()
                 JOIN slack_users smem2 ON smem2.workspace_id = mem2.workspace_id
                                        AND smem2.slack_user_id = mem2.slack_user_id
                                        AND smem2.deleted = false
                 WHERE e.model_name = $3 AND e.model_revision = $4
                   AND e.dimensions = $5 AND e.state = 'ready'",
        );
        let mut bind_index = 7;
        if !request.channel_ids.is_empty() {
            query.push_str(&format!(" AND m2.channel_id = ANY(${bind_index})"));
            bind_index += 1;
        }
        if !request.sender_ids.is_empty() {
            query.push_str(&format!(
                " AND m2.author_slack_user_id = ANY(${bind_index})"
            ));
            bind_index += 1;
        }
        if request.from.is_some() {
            query.push_str(&format!(" AND m2.created_at >= ${bind_index}"));
            bind_index += 1;
        }
        if request.to.is_some() {
            query.push_str(&format!(" AND m2.created_at < ${bind_index}"));
            bind_index += 1;
        }
        query.push_str(" GROUP BY m2.id )");
        query.push_str(
            " SELECT m.id, m.workspace_id, m.channel_id, m.source_team_id, m.source_channel_id,
                     m.source_ts, m.thread_root_ts, m.author_slack_user_id,
                     su.display_name AS author_display_name, m.body_text, m.body_format,
                     m.state, m.content_version, m.created_at, sh.score AS semantic_score
              FROM semantic_hits sh
              JOIN messages m ON m.id = sh.message_id
              LEFT JOIN slack_users su ON su.workspace_id = m.workspace_id
                                      AND su.slack_user_id = m.author_slack_user_id
              WHERE m.workspace_id = $1",
        );
        if after.is_some() {
            query.push_str(&format!(
                " AND (sh.score, m.id) < (${}, ${})",
                bind_index,
                bind_index + 1
            ));
            bind_index += 2;
        }
        query.push_str(&format!(
            " ORDER BY sh.score DESC, m.id DESC LIMIT ${bind_index}"
        ));

        let vector = vector_literal(&query_vector);
        let mut sql = sqlx::query(&query)
            .bind(workspace_id)
            .bind(vector)
            .bind(&spec.name)
            .bind(&spec.revision)
            .bind(spec.dimensions as i32)
            .bind(auth.principal_id);
        if !request.channel_ids.is_empty() {
            sql = sql.bind(&request.channel_ids);
        }
        if !request.sender_ids.is_empty() {
            sql = sql.bind(&request.sender_ids);
        }
        if let Some(from) = request.from {
            sql = sql.bind(from);
        }
        if let Some(to) = request.to {
            sql = sql.bind(to);
        }
        if let Some(after) = after.as_ref() {
            let score = cursor_score(&after.sort_key)?;
            sql = sql.bind(score).bind(after.sort_id);
        }
        sql = sql.bind(request.limit as i64);
        let rows = sql.fetch_all(&self.pool).await.map_err(map_db_error)?;
        let mut items = Vec::with_capacity(rows.len());
        for row in rows {
            let message = self
                .hydrate_message(Self::decode_message_row(&row)?)
                .await?;
            let score: f64 = row
                .try_get("semantic_score")
                .map_err(|_| ArchiveError::Unavailable)?;
            if !score.is_finite() {
                return Err(ArchiveError::Unavailable);
            }
            items.push(SearchHit {
                message,
                score: Some(score),
            });
        }
        let next_cursor = if items.len() == request.limit as usize {
            items
                .last()
                .map(|hit| {
                    cursor::encode(
                        &self.cursor_key,
                        cursor::fresh(
                            "search",
                            auth.principal_id,
                            workspace_id,
                            None,
                            None,
                            epoch,
                            filter.clone(),
                            semantic_score_key(hit.score.expect("validated semantic score")),
                            hit.message.id,
                        ),
                    )
                })
                .transpose()?
        } else {
            None
        };
        let names = self
            .resolve_user_names(workspace_id, items.iter().map(|hit| &hit.message))
            .await?;
        Ok(SearchResponse {
            items,
            next_cursor,
            executed_modes: vec![SearchMode::Semantic],
            partial: false,
            user_names: names.names,
            user_names_truncated: names.truncated,
        })
    }

    async fn ensure_visible_channels(
        &self,
        auth: &AuthContext,
        workspace_id: Uuid,
        channel_ids: &[Uuid],
    ) -> Result<(), ArchiveError> {
        if channel_ids.is_empty() {
            return Ok(());
        }
        let visible = sqlx::query_scalar::<_, i64>(
            "SELECT count(*)
             FROM channels c
             JOIN workspaces w ON w.id = c.workspace_id AND w.state = 'enabled'
             JOIN collection_targets ct ON ct.workspace_id = c.workspace_id
                                        AND ct.channel_id = c.id AND ct.enabled
             WHERE c.workspace_id = $1 AND c.id = ANY($2)
               AND c.collected AND public.channel_kind_admitted(c.workspace_id, c.kind)
               AND EXISTS (
                 SELECT 1 FROM principals p
                 JOIN slack_identity_links sil ON sil.principal_id = p.id
                                               AND sil.workspace_id = c.workspace_id
                                               AND sil.verified_at IS NOT NULL
                 JOIN memberships mem ON mem.workspace_id = c.workspace_id
                                      AND mem.channel_id = c.id
                                      AND mem.slack_user_id = sil.slack_user_id
                 JOIN slack_users smem ON smem.workspace_id = mem.workspace_id
                                       AND smem.slack_user_id = mem.slack_user_id
                                       AND smem.deleted = false
                 WHERE p.id = $3 AND p.status = 'enabled'
                   AND mem.state = 'active' AND mem.fresh_until > now()
               )",
        )
        .bind(workspace_id)
        .bind(channel_ids)
        .bind(auth.principal_id)
        .fetch_one(&self.pool)
        .await
        .map_err(map_db_error)?;
        if visible != channel_ids.len() as i64 {
            return Err(ArchiveError::NotFound);
        }
        Ok(())
    }

    async fn semantic_provider(
        &self,
    ) -> Result<(Arc<dyn EmbeddingProvider>, ModelSpec), ArchiveError> {
        let provider = self
            .embedding_provider
            .as_ref()
            .cloned()
            .ok_or(ArchiveError::SemanticUnavailable)?;
        let spec = provider.spec();
        if spec.is_fake || spec.validate().is_err() || spec.dimensions > 16_000 {
            return Err(ArchiveError::SemanticUnavailable);
        }
        provider
            .health_check()
            .await
            .map_err(|_| ArchiveError::SemanticUnavailable)?;
        let row = sqlx::query(
            "SELECT dimensions, is_fake, state
             FROM embedding_models WHERE name = $1 AND revision = $2",
        )
        .bind(&spec.name)
        .bind(&spec.revision)
        .fetch_optional(&self.pool)
        .await
        .map_err(|_| ArchiveError::SemanticUnavailable)?;
        let Some(row) = row else {
            return Err(ArchiveError::SemanticUnavailable);
        };
        let dimensions: i32 = row
            .try_get("dimensions")
            .map_err(|_| ArchiveError::SemanticUnavailable)?;
        let is_fake: bool = row
            .try_get("is_fake")
            .map_err(|_| ArchiveError::SemanticUnavailable)?;
        let state: String = row
            .try_get("state")
            .map_err(|_| ArchiveError::SemanticUnavailable)?;
        if is_fake || state != "ready" || dimensions != spec.dimensions as i32 {
            return Err(ArchiveError::SemanticUnavailable);
        }
        Ok((provider, spec))
    }

    async fn semantic_ready(&self) -> bool {
        self.semantic_provider().await.is_ok()
    }

    pub async fn ingest_page(&self, page: IngestPage) -> Result<IngestReport, ArchiveError> {
        reject_missing_conversion(&page, None)?;
        validate_ingest_page_input(&page, None)?;
        let mut tx = self.pool.begin().await.map_err(map_db_error)?;
        let report = ingest_page_tx(
            &mut tx,
            &page,
            None,
            None,
            ImportSourcePageState {
                enumeration_complete: page.next_cursor.is_none(),
                source_limited: false,
                source_cursor: None,
                thread_parents: None,
                reactions: Vec::new(),
            },
            None,
            self.deletion_enforced,
        )
        .await?;
        tx.commit().await.map_err(map_db_error)?;
        Ok(report)
    }

    /// Persist one offline source page together with provenance and coverage.
    /// Typed events, inbox deduplication, the checkpoint, and the metadata
    /// report share one transaction, so a failed page cannot advance either
    /// the source cursor or its audit count.
    pub async fn ingest_import_page(
        &self,
        page: IngestPage,
        metadata: ImportPageMetadata,
    ) -> Result<IngestReport, ArchiveError> {
        let scope = ImportScope::legacy(page.checkpoint_key.clone(), "legacy", "legacy")?;
        self.ingest_import_page_scoped(
            page.clone(),
            metadata,
            scope,
            ImportSourcePageState {
                enumeration_complete: page.next_cursor.is_none(),
                source_limited: false,
                source_cursor: None,
                thread_parents: None,
                reactions: Vec::new(),
            },
            None,
        )
        .await
    }

    /// Persist a Slack page, its stable scope identity, source enumeration
    /// facts, parser report, typed events, checkpoint, and ingest outcome in
    /// one transaction.  Content reports remain globally deduplicated while
    /// `import_scope_pages` records every scope that observed the content.
    pub async fn ingest_import_page_scoped(
        &self,
        page: IngestPage,
        metadata: ImportPageMetadata,
        scope: ImportScope,
        source_state: ImportSourcePageState,
        scope_link: Option<ImportScopeLink>,
    ) -> Result<IngestReport, ArchiveError> {
        reject_missing_conversion(&page, Some(&metadata))?;
        scope.validate()?;
        validate_ingest_page_input(&page, Some(&metadata))?;
        let mut tx = self.pool.begin().await.map_err(map_db_error)?;
        let report = ingest_page_tx(
            &mut tx,
            &page,
            Some(&metadata),
            Some(&scope),
            source_state,
            scope_link,
            self.deletion_enforced,
        )
        .await?;
        tx.commit().await.map_err(map_db_error)?;
        Ok(report)
    }

    /// Collector-only variant of [`Self::ingest_import_page_scoped`]. The
    /// active per-target fence is locked and checked in the same transaction
    /// as every imported page, so a former lease holder cannot continue to
    /// commit pages after a replacement collector advances the epoch.
    #[allow(clippy::too_many_arguments)]
    pub async fn ingest_import_page_scoped_fenced(
        &self,
        page: IngestPage,
        metadata: ImportPageMetadata,
        scope: ImportScope,
        source_state: ImportSourcePageState,
        scope_link: Option<ImportScopeLink>,
        target: &CollectorTarget,
        fence: CollectorFence,
    ) -> Result<IngestReport, ArchiveError> {
        reject_missing_conversion(&page, Some(&metadata))?;
        scope.validate()?;
        validate_ingest_page_input(&page, Some(&metadata))?;
        if page.workspace_id != target.workspace_id()
            || page.channel_id != target.channel_id()
            || scope.team_id != target.team_id()
            || scope.source_channel_id != target.slack_channel_id()
        {
            return Err(ArchiveError::InvalidInput("collector_target_mismatch"));
        }
        let mut tx = self.pool.begin().await.map_err(map_db_error)?;
        ensure_collector_fence_tx(&mut tx, target, fence).await?;
        let report = ingest_page_tx(
            &mut tx,
            &page,
            Some(&metadata),
            Some(&scope),
            source_state,
            scope_link,
            self.deletion_enforced,
        )
        .await?;
        tx.commit().await.map_err(map_db_error)?;
        Ok(report)
    }

    /// Public-mode counterpart: current frozen admission/registry capability
    /// and the collector fence protect the entire body/report/checkpoint commit.
    /// The legacy fenced API deliberately keeps its previous contract.
    #[allow(clippy::too_many_arguments)]
    pub async fn ingest_public_import_page_scoped_fenced(
        &self,
        page: IngestPage,
        metadata: ImportPageMetadata,
        scope: ImportScope,
        source_state: ImportSourcePageState,
        scope_link: Option<ImportScopeLink>,
        target: &CollectorTarget,
        fence: CollectorFence,
        admission: &PublicCollectorAdmission,
    ) -> Result<IngestReport, ArchiveError> {
        reject_missing_conversion(&page, Some(&metadata))?;
        scope.validate()?;
        validate_ingest_page_input(&page, Some(&metadata))?;
        admission.validate_target(target)?;
        if !fence.is_bound_to(target) {
            return Err(ArchiveError::Forbidden);
        }
        if page.workspace_id != target.workspace_id()
            || page.channel_id != target.channel_id()
            || scope.team_id != target.team_id()
            || scope.source_channel_id != target.slack_channel_id()
        {
            return Err(ArchiveError::InvalidInput("collector_target_mismatch"));
        }
        let mut tx = self.pool.begin().await.map_err(map_db_error)?;
        lock_public_collector_tx(&mut tx, admission, target).await?;
        ensure_collector_fence_tx(&mut tx, target, fence).await?;
        let report = ingest_page_tx(
            &mut tx,
            &page,
            Some(&metadata),
            Some(&scope),
            source_state,
            scope_link,
            self.deletion_enforced,
        )
        .await?;
        public_collector_still_allowed_tx(&mut tx, admission).await?;
        tx.commit().await.map_err(map_db_error)?;
        Ok(report)
    }

    /// Commit validated conversion lineage and its standard ingest atomically.
    /// Observation UUID/time never replace the first immutable report or rows.
    pub async fn ingest_prepared_legacy_import(
        &self,
        prepared: archive_sources::PreparedLegacyImport,
    ) -> Result<IngestReport, ArchiveError> {
        let validated = validate_prepared_conversion(&prepared)?;
        let mut tx = self.pool.begin().await.map_err(map_db_error)?;
        let (report, _) =
            ingest_prepared_conversion_tx(&mut tx, &prepared, validated, self.deletion_enforced)
                .await?;
        tx.commit().await.map_err(map_db_error)?;
        Ok(report)
    }

    /// Create an idempotent relation between an independently identified
    /// child scope and a parent scope.  This is also used when a complete
    /// child checkpoint is skipped, so discovery history is never lost merely
    /// because no new page transaction was needed.
    pub async fn ensure_import_scope_link(
        &self,
        workspace_id: Uuid,
        channel_id: Uuid,
        child_scope: ImportScope,
        link: ImportScopeLink,
    ) -> Result<(), ArchiveError> {
        child_scope.validate()?;
        let link = ImportScopeLink::new(link.parent_scope_key)?;
        let mut tx = self.pool.begin().await.map_err(map_db_error)?;
        let child_scope_id =
            ensure_import_scope_identity_tx(&mut tx, workspace_id, channel_id, &child_scope)
                .await?;
        ensure_import_scope_link_tx(&mut tx, workspace_id, channel_id, child_scope_id, &link)
            .await?;
        tx.commit().await.map_err(map_db_error)
    }

    pub async fn load_import_checkpoint(
        &self,
        workspace_id: Uuid,
        channel_id: Uuid,
        checkpoint_key: &str,
    ) -> Result<ImportCheckpoint, ArchiveError> {
        if workspace_id.is_nil()
            || channel_id.is_nil()
            || checkpoint_key.is_empty()
            || checkpoint_key.len() > MAX_CHECKPOINT_KEY_BYTES
        {
            return Err(ArchiveError::InvalidInput("invalid_checkpoint_key"));
        }
        let row = sqlx::query(
            "SELECT state, next_cursor
             FROM ingest_checkpoints
             WHERE workspace_id = $1 AND channel_id = $2 AND checkpoint_key = $3",
        )
        .bind(workspace_id)
        .bind(channel_id)
        .bind(checkpoint_key)
        .fetch_optional(&self.pool)
        .await
        .map_err(map_db_error)?;
        let Some(row) = row else {
            return Ok(ImportCheckpoint {
                state: ImportCheckpointState::Active,
                next_cursor: None,
            });
        };
        let state: String = row
            .try_get("state")
            .map_err(|_| ArchiveError::Unavailable)?;
        let next_cursor: Option<String> = row
            .try_get("next_cursor")
            .map_err(|_| ArchiveError::Unavailable)?;
        if next_cursor.as_deref().is_some_and(str::is_empty) {
            return Err(ArchiveError::InvalidInput("invalid_checkpoint_cursor"));
        }
        let state = match state.as_str() {
            "active" => ImportCheckpointState::Active,
            "complete" => ImportCheckpointState::Complete,
            "unavailable" => ImportCheckpointState::Unavailable,
            _ => return Err(ArchiveError::InvalidInput("invalid_checkpoint_state")),
        };
        if matches!(
            state,
            ImportCheckpointState::Complete | ImportCheckpointState::Unavailable
        ) && next_cursor.is_some()
        {
            return Err(ArchiveError::InvalidInput("invalid_checkpoint_state"));
        }
        Ok(ImportCheckpoint { state, next_cursor })
    }

    pub async fn load_import_scope_status(
        &self,
        workspace_id: Uuid,
        channel_id: Uuid,
        scope_key: &str,
        include_children: bool,
    ) -> Result<ImportScopeStatus, ArchiveError> {
        if workspace_id.is_nil()
            || channel_id.is_nil()
            || scope_key.is_empty()
            || scope_key.len() > MAX_CHECKPOINT_KEY_BYTES
        {
            return Err(ArchiveError::InvalidInput("invalid_import_scope_key"));
        }
        let row = sqlx::query(
            "WITH selected_scopes AS (
                 SELECT s.id
                 FROM import_scopes s
                 WHERE s.workspace_id = $1 AND s.channel_id = $2 AND s.scope_key = $3
                 UNION
                 SELECT child.id
                 FROM import_scope_links l
                 JOIN import_scopes parent ON parent.id = l.parent_scope_id
                 JOIN import_scopes child ON child.id = l.child_scope_id
                 WHERE $4
                   AND parent.workspace_id = $1
                   AND parent.channel_id = $2
                   AND parent.scope_key = $3
             ),
             page_rows AS (
                 SELECT selected.id AS scope_id,
                        p.report_id AS page_report_id,
                        r.id AS report_row_id,
                        p.parser_partial,
                        p.source_limited,
                        p.uncertain,
                        COALESCE(
                            p.parser_partial
                            AND r.records_held = 0
                            AND p.uncertain = 0
                            AND r.attachments_unresolved > 0
                            AND NOT EXISTS (
                                SELECT 1
                                FROM import_unresolved_attachments u
                                WHERE u.report_id = r.id
                                  AND u.reason NOT IN ('tombstoned', 'deleted')
                            ),
                            false
                        ) AS deleted_files_only
                 FROM selected_scopes selected
                 LEFT JOIN import_scope_pages p ON p.scope_id = selected.id
                 LEFT JOIN import_page_reports r ON r.id = p.report_id
             ),
             deleted_only_scopes AS (
                 SELECT scope_id, bool_and(deleted_files_only) AS only_deleted
                 FROM page_rows
                 WHERE parser_partial
                 GROUP BY scope_id
             ),
             scope_agg AS (
                 SELECT count(*)::bigint AS scope_count,
                        COALESCE(bool_and(s.enumeration_complete), false) AS enumeration_complete,
                        COALESCE(bool_and(s.enumeration_complete AND NOT s.parser_partial AND s.uncertain_count=0 AND s.unavailable_threads=0 AND s.coverage_state IN ('complete','partial')),false) AS scope_integrity,
                        COALESCE(bool_or(s.source_limited), false) AS scope_source_limited,
                        COALESCE(bool_or(
                            s.coverage_state <> 'complete'
                            OR s.uncertain_count > 0
                            OR s.unavailable_threads > 0
                        ), false) AS scope_partial,
                        COALESCE(sum(s.unavailable_threads), 0)::bigint AS unavailable_threads,
                        COALESCE(bool_and(
                            s.enumeration_complete
                            AND (NOT s.parser_partial OR COALESCE(d.only_deleted, false))
                            AND s.uncertain_count=0
                            AND s.unavailable_threads=0
                            AND s.coverage_state IN ('complete','partial')
                        ), false) AS scope_integrity_allowing_deleted,
                        COALESCE(bool_or(
                            (s.coverage_state <> 'complete'
                             OR s.uncertain_count > 0
                             OR s.unavailable_threads > 0)
                            AND NOT (
                                s.coverage_state = 'partial'
                                AND s.enumeration_complete
                                AND NOT s.source_limited
                                AND s.uncertain_count = 0
                                AND s.unavailable_threads = 0
                                AND s.parser_partial
                                AND COALESCE(d.only_deleted, false)
                            )
                        ), false) AS scope_partial_allowing_deleted
                 FROM selected_scopes selected
                 JOIN import_scopes s ON s.id = selected.id
                 LEFT JOIN deleted_only_scopes d ON d.scope_id = s.id
             ),
             page_agg AS (
                 SELECT count(p.report_id)::bigint AS report_count,
                        COALESCE(sum(r.records_held), 0)::bigint AS records_held,
                        COALESCE(bool_and(p.report_id IS NOT NULL AND r.id IS NOT NULL AND NOT p.parser_partial AND p.uncertain=0),false) AS receipt_integrity,
                        COALESCE(bool_or(p.parser_partial OR p.source_limited), false) AS page_partial,
                        COALESCE(bool_or(p.source_limited), false) AS page_source_limited,
                        COALESCE(sum(p.uncertain), 0)::bigint AS uncertain
                 FROM selected_scopes selected
                 LEFT JOIN import_scope_pages p ON p.scope_id = selected.id
                 LEFT JOIN import_page_reports r ON r.id = p.report_id
             ),
             page_deleted_agg AS (
                 SELECT COALESCE(bool_and(page_report_id IS NOT NULL AND report_row_id IS NOT NULL AND (NOT parser_partial OR deleted_files_only) AND uncertain=0),false) AS receipt_integrity_allowing_deleted,
                        COALESCE(bool_or((parser_partial AND NOT deleted_files_only) OR source_limited), false) AS page_partial_allowing_deleted,
                        count(*) FILTER (WHERE deleted_files_only)::bigint AS deleted_file_pages
                 FROM page_rows
             )
             SELECT scope_agg.scope_count,
                    page_agg.report_count,
                    page_agg.records_held,
                    (scope_agg.scope_count>0 AND scope_agg.scope_integrity AND page_agg.receipt_integrity) AS page_integrity_complete,
                    (scope_agg.scope_partial OR page_agg.page_partial) AS partial,
                    scope_agg.enumeration_complete,
                    (scope_agg.scope_source_limited OR page_agg.page_source_limited) AS source_limited,
                    page_agg.uncertain,
                    scope_agg.unavailable_threads,
                    (scope_agg.scope_count>0 AND scope_agg.scope_integrity_allowing_deleted AND page_deleted_agg.receipt_integrity_allowing_deleted) AS page_integrity_complete_allowing_deleted_files,
                    (scope_agg.scope_partial_allowing_deleted OR page_deleted_agg.page_partial_allowing_deleted) AS partial_allowing_deleted_files,
                    page_deleted_agg.deleted_file_pages
             FROM scope_agg CROSS JOIN page_agg CROSS JOIN page_deleted_agg",
        )
        .bind(workspace_id)
        .bind(channel_id)
        .bind(scope_key)
        .bind(include_children)
        .fetch_one(&self.pool)
        .await
        .map_err(map_db_error)?;
        let to_u64 = |name: &str| -> Result<u64, ArchiveError> {
            let value: i64 = row.try_get(name).map_err(|_| ArchiveError::Unavailable)?;
            u64::try_from(value).map_err(|_| ArchiveError::Unavailable)
        };
        Ok(ImportScopeStatus {
            scope_count: to_u64("scope_count")?,
            report_count: to_u64("report_count")?,
            records_held: to_u64("records_held")?,
            page_integrity_complete: row
                .try_get("page_integrity_complete")
                .map_err(|_| ArchiveError::Unavailable)?,
            partial: row
                .try_get("partial")
                .map_err(|_| ArchiveError::Unavailable)?,
            enumeration_complete: row
                .try_get("enumeration_complete")
                .map_err(|_| ArchiveError::Unavailable)?,
            source_limited: row
                .try_get("source_limited")
                .map_err(|_| ArchiveError::Unavailable)?,
            uncertain: to_u64("uncertain")?,
            unavailable_threads: to_u64("unavailable_threads")?,
            page_integrity_complete_allowing_deleted_files: row
                .try_get("page_integrity_complete_allowing_deleted_files")
                .map_err(|_| ArchiveError::Unavailable)?,
            partial_allowing_deleted_files: row
                .try_get("partial_allowing_deleted_files")
                .map_err(|_| ArchiveError::Unavailable)?,
            deleted_file_pages: to_u64("deleted_file_pages")?,
        })
    }

    pub async fn select_import_thread_roots(
        &self,
        workspace_id: Uuid,
        channel_id: Uuid,
        history_scope: ImportScope,
        max_threads: u32,
        retry_unavailable: bool,
    ) -> Result<ImportThreadRootSelection, ArchiveError> {
        if workspace_id.is_nil() || channel_id.is_nil() || max_threads == 0 {
            return Err(ArchiveError::InvalidInput("invalid_import_thread_limit"));
        }
        history_scope.validate()?;
        let oldest_micros = history_scope
            .oldest
            .as_ref()
            .map(SlackTs::micros)
            .ok_or(ArchiveError::InvalidInput("invalid_import_scope_window"))?;
        let latest_micros = history_scope
            .latest
            .as_ref()
            .map(SlackTs::micros)
            .ok_or(ArchiveError::InvalidInput("invalid_import_scope_window"))?;
        let row_limit = i64::from(max_threads)
            .checked_add(1)
            .ok_or(ArchiveError::InvalidInput("invalid_import_thread_limit"))?;
        let mut tx = self.pool.begin().await.map_err(map_db_error)?;
        let parent_scope_id =
            ensure_import_scope_identity_tx(&mut tx, workspace_id, channel_id, &history_scope)
                .await?;
        // A standalone replies import may predate the history import.  Attach
        // every matching child now so both directions converge on the same
        // durable relation without putting parent identity into child scope
        // identity.
        sqlx::query(
            "INSERT INTO import_scope_links (parent_scope_id, child_scope_id, relation_kind)
             SELECT $1, child.id, 'parent'
             FROM import_scopes child
             WHERE child.workspace_id = $2
               AND child.channel_id = $3
               AND child.request_kind = 'replies'
               AND child.root_ts_micros > $4
               AND child.root_ts_micros < $5
               AND child.oldest_ts_micros IS NOT DISTINCT FROM $6
               AND child.latest_ts_micros IS NOT DISTINCT FROM $7
               AND child.id <> $1
             ON CONFLICT (parent_scope_id, child_scope_id) DO NOTHING",
        )
        .bind(parent_scope_id)
        .bind(workspace_id)
        .bind(channel_id)
        .bind(oldest_micros)
        .bind(latest_micros)
        .bind(history_scope.oldest.as_ref().map(SlackTs::micros))
        .bind(history_scope.latest.as_ref().map(SlackTs::micros))
        .execute(&mut *tx)
        .await
        .map_err(map_db_error)?;
        let rows = sqlx::query(
            "SELECT DISTINCT r.root_ts, r.root_ts_micros
             FROM import_thread_roots r
             WHERE r.scope_id = $1
               AND r.root_ts_micros > $2 - $9::bigint
               AND r.root_ts_micros < $3
               AND NOT EXISTS (
                   SELECT 1
                   FROM import_scope_links l
                   JOIN import_scopes child ON child.id = l.child_scope_id
                   JOIN ingest_checkpoints cp
                     ON cp.workspace_id = child.workspace_id
                    AND cp.channel_id = child.channel_id
                    AND cp.checkpoint_key = child.scope_key
                   WHERE l.parent_scope_id = $1
                     AND child.request_kind = 'replies'
                     AND child.root_ts_micros = r.root_ts_micros
                     AND child.oldest_ts_micros IS NOT DISTINCT FROM $4
                     AND child.latest_ts_micros IS NOT DISTINCT FROM $5
                     AND (
                         cp.state = 'complete'
                         OR (cp.state = 'unavailable' AND NOT $6)
                     )
               )
               AND NOT EXISTS (
                   SELECT 1
                   FROM import_scope_links dl
                   JOIN import_scopes dchild ON dchild.id = dl.child_scope_id
                   JOIN import_scope_failures f ON f.scope_id = dchild.id
                   WHERE dl.parent_scope_id = $1
                     AND dchild.request_kind = 'replies'
                     AND dchild.root_ts_micros = r.root_ts_micros
                     AND dchild.oldest_ts_micros IS NOT DISTINCT FROM $4
                     AND dchild.latest_ts_micros IS NOT DISTINCT FROM $5
                     AND f.root_ts = r.root_ts
                     AND f.resolved_at IS NULL
                     AND f.error_code IN ('attempt_open', 'source_failure', 'parse_failure', 'store_rejected')
                     AND f.failed_at > now() - make_interval(secs => $8::float8)
               )
             ORDER BY r.root_ts_micros ASC, r.root_ts ASC
             LIMIT $7",
        )
        .bind(parent_scope_id)
        .bind(oldest_micros)
        .bind(latest_micros)
        .bind(history_scope.oldest.as_ref().map(SlackTs::micros))
        .bind(history_scope.latest.as_ref().map(SlackTs::micros))
        .bind(retry_unavailable)
        .bind(row_limit)
        .bind(THREAD_RETRY_BACKOFF_SECONDS)
        .bind(LATE_THREAD_LOOKBACK_SECONDS * 1_000_000)
        .fetch_all(&mut *tx)
        .await
        .map_err(map_db_error)?;
        tx.commit().await.map_err(map_db_error)?;
        let truncated = rows.len() > max_threads as usize;
        let roots = rows
            .into_iter()
            .take(max_threads as usize)
            .map(|row| {
                let root_ts: String = row
                    .try_get("root_ts")
                    .map_err(|_| ArchiveError::Unavailable)?;
                let root_micros: i64 = row
                    .try_get("root_ts_micros")
                    .map_err(|_| ArchiveError::Unavailable)?;
                let parsed = SlackTs::parse(&root_ts)
                    .map_err(|_| ArchiveError::InvalidInput("invalid_import_root_ts"))?;
                if parsed.micros() != root_micros {
                    return Err(ArchiveError::InvalidInput("invalid_import_root_ts"));
                }
                Ok(parsed)
            })
            .collect::<Result<Vec<_>, ArchiveError>>()?;
        Ok(ImportThreadRootSelection { roots, truncated })
    }

    /// Queue, under this history window, the older parents (up to
    /// `LATE_THREAD_LOOKBACK_SECONDS` before the window) whose replies on Slack
    /// are ahead of what is stored.  Returns how many were newly queued.
    pub async fn register_late_thread_roots(
        &self,
        workspace_id: Uuid,
        channel_id: Uuid,
        history_scope: &ImportScope,
        candidates: &[LateThreadCandidate],
    ) -> Result<u32, ArchiveError> {
        history_scope.validate()?;
        if workspace_id.is_nil() || channel_id.is_nil() || history_scope.request_kind != "history" {
            return Err(ArchiveError::InvalidInput("invalid_import_scope"));
        }
        let oldest_micros = history_scope
            .oldest
            .as_ref()
            .map(SlackTs::micros)
            .ok_or(ArchiveError::InvalidInput("invalid_import_scope_window"))?;
        let floor_micros = oldest_micros - LATE_THREAD_LOOKBACK_SECONDS * 1_000_000;
        let candidates: Vec<&LateThreadCandidate> = candidates
            .iter()
            .filter(|c| c.root.micros() > floor_micros && c.root.micros() < oldest_micros)
            .collect();
        if candidates.is_empty() {
            return Ok(0);
        }
        let mut tx = self.pool.begin().await.map_err(map_db_error)?;
        let scope_id =
            ensure_import_scope_identity_tx(&mut tx, workspace_id, channel_id, history_scope)
                .await?;
        let roots: Vec<String> = candidates
            .iter()
            .map(|c| c.root.as_str().to_owned())
            .collect();
        let rows = sqlx::query(
            "SELECT thread_root_ts, count(*) AS replies, max(source_ts_micros) AS newest
             FROM messages
             WHERE workspace_id = $1
               AND channel_id = $2
               AND thread_root_ts = ANY($3)
               AND source_ts <> thread_root_ts
             GROUP BY thread_root_ts",
        )
        .bind(workspace_id)
        .bind(channel_id)
        .bind(&roots)
        .fetch_all(&mut *tx)
        .await
        .map_err(map_db_error)?;
        let mut stored = std::collections::HashMap::new();
        for row in rows {
            let root: String = row
                .try_get("thread_root_ts")
                .map_err(|_| ArchiveError::Unavailable)?;
            let replies: i64 = row
                .try_get("replies")
                .map_err(|_| ArchiveError::Unavailable)?;
            let newest: i64 = row
                .try_get("newest")
                .map_err(|_| ArchiveError::Unavailable)?;
            stored.insert(root, (u64::try_from(replies).unwrap_or(0), newest));
        }
        let mut queued = 0_u32;
        for candidate in candidates {
            if !late_thread_needs_replies(candidate, stored.get(candidate.root.as_str()).copied()) {
                continue;
            }
            let inserted = sqlx::query(
                "INSERT INTO import_thread_roots (scope_id, root_ts, root_ts_micros)
                 VALUES ($1, $2, $3)
                 ON CONFLICT (scope_id, root_ts) DO NOTHING",
            )
            .bind(scope_id)
            .bind(candidate.root.as_str())
            .bind(candidate.root.micros())
            .execute(&mut *tx)
            .await
            .map_err(map_db_error)?
            .rows_affected();
            queued += u32::try_from(inserted).unwrap_or(0);
        }
        tx.commit().await.map_err(map_db_error)?;
        Ok(queued)
    }

    /// The stored version and linked attachments of each of these messages, by
    /// `ts`.  A `ts` that is not stored is absent.
    pub async fn stored_messages(
        &self,
        workspace_id: Uuid,
        channel_id: Uuid,
        timestamps: &[String],
    ) -> Result<std::collections::HashMap<String, StoredMessage>, ArchiveError> {
        if workspace_id.is_nil() || channel_id.is_nil() || timestamps.len() > MAX_INGEST_EVENTS {
            return Err(ArchiveError::InvalidInput("invalid_version_lookup"));
        }
        let rows = sqlx::query(
            "SELECT m.source_ts, m.source_version_micros,
                    f.slack_file_id, f.name, f.mime_type, f.size_bytes
             FROM messages m
             LEFT JOIN message_files mf ON mf.message_id = m.id
             LEFT JOIN files f ON f.id = mf.file_id
             WHERE m.workspace_id = $1 AND m.channel_id = $2 AND m.source_ts = ANY($3)",
        )
        .bind(workspace_id)
        .bind(channel_id)
        .bind(timestamps)
        .fetch_all(&self.pool)
        .await
        .map_err(map_db_error)?;
        let mut messages = std::collections::HashMap::<String, StoredMessage>::new();
        for row in rows {
            let ts = row
                .try_get("source_ts")
                .map_err(|_| ArchiveError::Unavailable)?;
            let message = messages.entry(ts).or_default();
            message.version_micros = row
                .try_get("source_version_micros")
                .map_err(|_| ArchiveError::Unavailable)?;
            let file_id: Option<String> = row
                .try_get("slack_file_id")
                .map_err(|_| ArchiveError::Unavailable)?;
            if let Some(slack_file_id) = file_id {
                message.files.push(FileInput {
                    slack_file_id,
                    name: row.try_get("name").map_err(|_| ArchiveError::Unavailable)?,
                    mime_type: row
                        .try_get("mime_type")
                        .map_err(|_| ArchiveError::Unavailable)?,
                    size: row
                        .try_get("size_bytes")
                        .map_err(|_| ArchiveError::Unavailable)?,
                });
            }
        }
        Ok(messages)
    }

    /// How many pages have been committed under this import scope.
    pub async fn import_scope_page_count(
        &self,
        workspace_id: Uuid,
        channel_id: Uuid,
        scope_key: &str,
    ) -> Result<u64, ArchiveError> {
        let count: i64 = sqlx::query_scalar(
            "SELECT count(*)
             FROM import_scope_pages p
             JOIN import_scopes s ON s.id = p.scope_id
             WHERE s.workspace_id = $1 AND s.channel_id = $2 AND s.scope_key = $3",
        )
        .bind(workspace_id)
        .bind(channel_id)
        .bind(scope_key)
        .fetch_one(&self.pool)
        .await
        .map_err(map_db_error)?;
        u64::try_from(count).map_err(|_| ArchiveError::Unavailable)
    }

    /// Threads this window should re-read and has not read yet, newest reply
    /// first.  Chosen from stored replies as of the window's end:
    /// a recent reply, or a parent too old for the older-history read with a
    /// reply within the old-thread span, or a reply whose reactions were never
    /// read.  A channel without a completed
    /// re-read takes every thread with a reply within the recovery span.
    /// Threads the window already reads as roots are left out.
    pub async fn select_revisit_thread_roots(
        &self,
        workspace_id: Uuid,
        channel_id: Uuid,
        window_history_scope_key: &str,
        older_history_scope_key: &str,
        as_of: &SlackTs,
        max_threads: u32,
    ) -> Result<RevisitThreadSelection, ArchiveError> {
        if workspace_id.is_nil() || channel_id.is_nil() || max_threads == 0 {
            return Err(ArchiveError::InvalidInput("invalid_import_thread_limit"));
        }
        let recovery: bool = sqlx::query_scalar(
            "SELECT NOT EXISTS (
                 SELECT 1
                 FROM import_scopes s
                 JOIN ingest_checkpoints cp
                   ON cp.workspace_id = s.workspace_id
                  AND cp.channel_id = s.channel_id
                  AND cp.checkpoint_key = s.scope_key
                 WHERE s.workspace_id = $1 AND s.channel_id = $2
                   AND s.request_kind = $3 AND cp.state = 'complete'
             )",
        )
        .bind(workspace_id)
        .bind(channel_id)
        .bind(SCOPE_KIND_REVISIT_DONE)
        .fetch_one(&self.pool)
        .await
        .map_err(map_db_error)?;
        let as_of = as_of.micros();
        let rows = sqlx::query(
            "WITH threads AS (
                 SELECT thread_root_ts AS root_ts,
                        (thread_root_ts::numeric * 1000000)::bigint AS root_micros,
                        max(source_ts_micros) AS last_reply
                 FROM messages
                 WHERE workspace_id = $1 AND channel_id = $2
                   AND thread_root_ts IS NOT NULL AND thread_root_ts <> source_ts
                 GROUP BY thread_root_ts
             )
             SELECT t.root_ts
             FROM threads t
             WHERE t.root_micros < $3
               AND (
                   t.last_reply >= $3 - $5::bigint
                   OR (t.root_micros < $3 - $6::bigint AND t.last_reply >= $3 - $7::bigint)
                   OR ($4 AND t.last_reply >= $3 - $8::bigint
                       AND NOT EXISTS (
                           SELECT 1
                           FROM import_scopes whole
                           JOIN ingest_checkpoints wcp
                             ON wcp.workspace_id = whole.workspace_id
                            AND wcp.channel_id = whole.channel_id
                            AND wcp.checkpoint_key = whole.scope_key
                           WHERE whole.workspace_id = $1 AND whole.channel_id = $2
                             AND whole.request_kind = $12
                             AND whole.root_ts_micros = t.root_micros
                             AND wcp.state = 'complete'
                             AND NOT EXISTS (
                                 SELECT 1 FROM import_scope_failures wf
                                 WHERE wf.scope_id = whole.id AND wf.error_code = ANY($13)
                             )
                       ))
                   -- A reply that has never had its reactions read: the
                   -- thread is read once more, unless it was read whole, or
                   -- found gone, since this channel began storing reactions.
                   OR (t.last_reply >= $3 - $7::bigint
                       AND EXISTS (
                           SELECT 1 FROM messages reply
                           WHERE reply.workspace_id = $1 AND reply.channel_id = $2
                             AND reply.thread_root_ts = t.root_ts
                             AND reply.source_ts <> t.root_ts
                             AND reply.state = 'visible'
                             AND reply.source_ts_micros > (extract(epoch FROM
                                 clock_timestamp() - interval '89 days') * 1000000)::bigint
                             AND NOT EXISTS (
                                 SELECT 1 FROM message_reactions seen
                                 WHERE seen.message_id = reply.id
                                   AND seen.source = 'slack'))
                       AND NOT EXISTS (
                           SELECT 1
                           FROM import_scopes since
                           JOIN ingest_checkpoints scp
                             ON scp.workspace_id = since.workspace_id
                            AND scp.channel_id = since.channel_id
                            AND scp.checkpoint_key = since.scope_key
                           WHERE since.workspace_id = $1 AND since.channel_id = $2
                             AND since.request_kind = $12
                             AND since.root_ts_micros = t.root_micros
                             AND scp.state IN ('complete', 'unavailable')
                             AND scp.updated_at > (
                                 SELECT min(first.observed_at)
                                 FROM message_reactions first
                                 JOIN messages seen_in ON seen_in.id = first.message_id
                                 WHERE seen_in.workspace_id = $1
                                   AND seen_in.channel_id = $2
                                   AND first.source = 'slack')
                       ))
               )
               AND NOT EXISTS (
                   SELECT 1
                   FROM import_thread_roots r
                   JOIN import_scopes s ON s.id = r.scope_id
                   WHERE s.workspace_id = $1 AND s.channel_id = $2
                     AND s.scope_key = $9 AND r.root_ts = t.root_ts
               )
               AND NOT EXISTS (
                   SELECT 1
                   FROM import_scopes parent
                   JOIN import_scope_links l ON l.parent_scope_id = parent.id
                   JOIN import_scopes child ON child.id = l.child_scope_id
                   JOIN ingest_checkpoints cp
                     ON cp.workspace_id = child.workspace_id
                    AND cp.channel_id = child.channel_id
                    AND cp.checkpoint_key = child.scope_key
                   WHERE parent.workspace_id = $1 AND parent.channel_id = $2
                     AND parent.scope_key = $10
                     AND child.root_ts_micros = t.root_micros
                     AND cp.state IN ('complete', 'unavailable')
               )
             ORDER BY t.last_reply DESC, t.root_ts
             LIMIT $11",
        )
        .bind(workspace_id)
        .bind(channel_id)
        .bind(as_of)
        .bind(recovery)
        .bind(REVISIT_RECENT_REPLY_SECONDS * 1_000_000)
        .bind(REVISIT_OLD_PARENT_SECONDS * 1_000_000)
        .bind(REVISIT_OLD_REPLY_SECONDS * 1_000_000)
        .bind(REVISIT_RECOVERY_REPLY_SECONDS * 1_000_000)
        .bind(window_history_scope_key)
        .bind(older_history_scope_key)
        .bind(i64::from(max_threads) + 1)
        .bind(SCOPE_KIND_REVISIT_REPLIES)
        .bind(unread_thread_codes())
        .fetch_all(&self.pool)
        .await
        .map_err(map_db_error)?;
        let truncated = rows.len() > max_threads as usize;
        let roots = rows
            .into_iter()
            .take(max_threads as usize)
            .map(|row| {
                let root: String = row
                    .try_get("root_ts")
                    .map_err(|_| ArchiveError::Unavailable)?;
                SlackTs::parse(&root)
                    .map_err(|_| ArchiveError::InvalidInput("invalid_import_root_ts"))
            })
            .collect::<Result<Vec<_>, ArchiveError>>()?;
        Ok(RevisitThreadSelection {
            roots,
            truncated,
            recovery,
        })
    }

    /// Whether the re-read under this older-history scope left a thread that is
    /// worth another try: it was passed over for a reason other than being
    /// gone, or part of it was not stored, in fewer than `max_failures`
    /// re-reads.
    pub async fn revisit_has_retryable_skip(
        &self,
        workspace_id: Uuid,
        channel_id: Uuid,
        older_history_scope_key: &str,
        max_failures: i64,
    ) -> Result<bool, ArchiveError> {
        sqlx::query_scalar(
            "SELECT EXISTS (
                 SELECT 1
                 FROM import_scopes parent
                 JOIN import_scope_links l ON l.parent_scope_id = parent.id
                 JOIN import_scopes child ON child.id = l.child_scope_id
                 JOIN import_scope_failures f ON f.scope_id = child.id
                 WHERE parent.workspace_id = $1 AND parent.channel_id = $2
                   AND parent.scope_key = $3
                   AND f.error_code = ANY($4)
                   AND (
                       SELECT count(DISTINCT s.id)
                       FROM import_scopes s
                       JOIN import_scope_failures g ON g.scope_id = s.id
                       WHERE s.workspace_id = $1 AND s.channel_id = $2
                         AND s.request_kind = $5
                         AND s.root_ts_micros = child.root_ts_micros
                         AND g.error_code = ANY($4)
                   ) < $6
             )",
        )
        .bind(workspace_id)
        .bind(channel_id)
        .bind(older_history_scope_key)
        .bind(unread_thread_codes())
        .bind(SCOPE_KIND_REVISIT_REPLIES)
        .bind(max_failures)
        .fetch_one(&self.pool)
        .await
        .map_err(map_db_error)
    }

    /// Persist a bounded thread lookup failure without erasing the last
    /// committed message boundary.  The failure row is append-only so a later
    /// explicit retry can be distinguished from a permanent skip.
    pub async fn mark_import_thread_unavailable(
        &self,
        workspace_id: Uuid,
        channel_id: Uuid,
        scope: ImportScope,
    ) -> Result<(), ArchiveError> {
        self.mark_import_thread_skipped(workspace_id, channel_id, scope, "thread_not_found")
            .await
    }

    /// Like [`Self::mark_import_thread_unavailable`], recording why the thread
    /// was passed over.
    pub async fn mark_import_thread_skipped(
        &self,
        workspace_id: Uuid,
        channel_id: Uuid,
        scope: ImportScope,
        error_code: &'static str,
    ) -> Result<(), ArchiveError> {
        scope.validate()?;
        if workspace_id.is_nil() || channel_id.is_nil() || scope.root_ts.is_none() {
            return Err(ArchiveError::InvalidInput("invalid_import_thread_scope"));
        }
        let root_ts = scope.root_ts.as_ref().expect("root checked above");
        let mut tx = self.pool.begin().await.map_err(map_db_error)?;
        let scope_id =
            ensure_import_scope_identity_tx(&mut tx, workspace_id, channel_id, &scope).await?;
        sqlx::query(
            "INSERT INTO ingest_checkpoints
                (workspace_id, channel_id, checkpoint_key, next_cursor,
                 committed_boundary, state, updated_at)
             VALUES ($1, $2, $3, NULL, NULL, 'unavailable', now())
             ON CONFLICT (workspace_id, channel_id, checkpoint_key) DO UPDATE SET
                next_cursor = NULL,
                state = 'unavailable',
                updated_at = now()",
        )
        .bind(workspace_id)
        .bind(channel_id)
        .bind(&scope.scope_key)
        .execute(&mut *tx)
        .await
        .map_err(map_db_error)?;
        sqlx::query(
            "INSERT INTO import_scope_failures (id, scope_id, root_ts, error_code)
             VALUES ($1, $2, $3, $4)",
        )
        .bind(Uuid::new_v4())
        .bind(scope_id)
        .bind(root_ts.as_str())
        .bind(error_code)
        .execute(&mut *tx)
        .await
        .map_err(map_db_error)?;
        sqlx::query(
            "UPDATE import_scopes
             SET unavailable_threads = 1,
                 coverage_state = 'partial',
                 updated_at = now()
             WHERE id = $1",
        )
        .bind(scope_id)
        .execute(&mut *tx)
        .await
        .map_err(map_db_error)?;
        tx.commit().await.map_err(map_db_error)?;

        let row = sqlx::query(
            "SELECT state, next_cursor
             FROM ingest_checkpoints
             WHERE workspace_id = $1 AND channel_id = $2 AND checkpoint_key = $3",
        )
        .bind(workspace_id)
        .bind(channel_id)
        .bind(&scope.scope_key)
        .fetch_one(&self.pool)
        .await
        .map_err(map_db_error)?;
        let state: String = row
            .try_get("state")
            .map_err(|_| ArchiveError::Unavailable)?;
        let next_cursor: Option<String> = row
            .try_get("next_cursor")
            .map_err(|_| ArchiveError::Unavailable)?;
        if state != "unavailable" || next_cursor.is_some() {
            return Err(ArchiveError::Unavailable);
        }
        Ok(())
    }

    /// Explicitly reopen an unavailable thread for one bounded retry.  The
    /// committed boundary and all prior failure rows remain intact.
    pub async fn retry_import_thread(
        &self,
        workspace_id: Uuid,
        channel_id: Uuid,
        scope: ImportScope,
    ) -> Result<(), ArchiveError> {
        scope.validate()?;
        if workspace_id.is_nil() || channel_id.is_nil() || scope.root_ts.is_none() {
            return Err(ArchiveError::InvalidInput("invalid_import_thread_scope"));
        }
        let mut tx = self.pool.begin().await.map_err(map_db_error)?;
        let scope_id =
            ensure_import_scope_identity_tx(&mut tx, workspace_id, channel_id, &scope).await?;
        sqlx::query(
            "INSERT INTO ingest_checkpoints
                (workspace_id, channel_id, checkpoint_key, next_cursor,
                 committed_boundary, state, updated_at)
             VALUES ($1, $2, $3, NULL, NULL, 'active', now())
             ON CONFLICT (workspace_id, channel_id, checkpoint_key) DO UPDATE SET
                next_cursor = NULL,
                state = 'active',
                updated_at = now()",
        )
        .bind(workspace_id)
        .bind(channel_id)
        .bind(&scope.scope_key)
        .execute(&mut *tx)
        .await
        .map_err(map_db_error)?;
        sqlx::query(
            "UPDATE import_scopes
             SET enumeration_complete = false,
                 coverage_state = 'partial',
                 updated_at = now()
             WHERE id = $1",
        )
        .bind(scope_id)
        .execute(&mut *tx)
        .await
        .map_err(map_db_error)?;
        tx.commit().await.map_err(map_db_error)
    }
    /// Write the open marker for one replies request before it is sent.  The
    /// returned id is passed to `finish_import_thread_attempt`.
    pub async fn begin_import_thread_attempt(
        &self,
        workspace_id: Uuid,
        channel_id: Uuid,
        scope: ImportScope,
    ) -> Result<Uuid, ArchiveError> {
        let root_ts = thread_attempt_root(&scope, workspace_id, channel_id)?;
        let mut tx = self.pool.begin().await.map_err(map_db_error)?;
        let scope_id =
            ensure_import_scope_identity_tx(&mut tx, workspace_id, channel_id, &scope).await?;
        let attempt_id = Uuid::new_v4();
        sqlx::query(
            "INSERT INTO import_scope_failures (id, scope_id, root_ts, error_code)
             VALUES ($1, $2, $3, $4)",
        )
        .bind(attempt_id)
        .bind(scope_id)
        .bind(root_ts.as_str())
        .bind(THREAD_ATTEMPT_OPEN)
        .execute(&mut *tx)
        .await
        .map_err(map_db_error)?;
        tx.commit().await.map_err(map_db_error)?;
        Ok(attempt_id)
    }

    /// Close the marker from `begin_import_thread_attempt`.  The marker is
    /// always removed; a failure is written as a new open row so the root is
    /// deferred for the backoff.  A committed page has already resolved every
    /// open row of the scope, so success leaves no failure behind.
    pub async fn finish_import_thread_attempt(
        &self,
        workspace_id: Uuid,
        channel_id: Uuid,
        scope: ImportScope,
        attempt_id: Uuid,
        outcome: ThreadAttemptOutcome,
    ) -> Result<(), ArchiveError> {
        let root_ts = thread_attempt_root(&scope, workspace_id, channel_id)?;
        if let ThreadAttemptOutcome::Failed(code) = outcome
            && ![
                THREAD_FAILURE_SOURCE,
                THREAD_FAILURE_PARSE,
                THREAD_FAILURE_STORE_REJECTED,
                THREAD_FAILURE_PASSING,
            ]
            .contains(&code)
        {
            return Err(ArchiveError::InvalidInput("invalid_import_thread_failure"));
        }
        let mut tx = self.pool.begin().await.map_err(map_db_error)?;
        let scope_id =
            ensure_import_scope_identity_tx(&mut tx, workspace_id, channel_id, &scope).await?;
        sqlx::query(
            "DELETE FROM import_scope_failures
             WHERE id = $1 AND scope_id = $2 AND error_code = $3",
        )
        .bind(attempt_id)
        .bind(scope_id)
        .bind(THREAD_ATTEMPT_OPEN)
        .execute(&mut *tx)
        .await
        .map_err(map_db_error)?;
        if let ThreadAttemptOutcome::Failed(code) = outcome {
            sqlx::query(
                "INSERT INTO import_scope_failures (id, scope_id, root_ts, error_code)
                 VALUES ($1, $2, $3, $4)",
            )
            .bind(Uuid::new_v4())
            .bind(scope_id)
            .bind(root_ts.as_str())
            .bind(code)
            .execute(&mut *tx)
            .await
            .map_err(map_db_error)?;
        }
        tx.commit().await.map_err(map_db_error)
    }

    /// Requests of one re-read thread that failed for a passing reason, or
    /// were cut off with their turn, since its last stored page.
    pub async fn open_import_thread_attempts(
        &self,
        workspace_id: Uuid,
        channel_id: Uuid,
        scope_key: &str,
    ) -> Result<i64, ArchiveError> {
        sqlx::query_scalar(
            "SELECT count(*)
             FROM import_scope_failures f
             JOIN import_scopes s ON s.id = f.scope_id
             WHERE s.workspace_id = $1 AND s.channel_id = $2 AND s.scope_key = $3
               AND f.resolved_at IS NULL AND f.error_code IN ($4, $5)",
        )
        .bind(workspace_id)
        .bind(channel_id)
        .bind(scope_key)
        .bind(THREAD_ATTEMPT_OPEN)
        .bind(THREAD_FAILURE_PASSING)
        .fetch_one(&self.pool)
        .await
        .map_err(map_db_error)
    }

    /// Record that part of a re-read thread was not stored.  The thread's read
    /// goes on; the record keeps it chosen again during recovery.
    pub async fn record_import_thread_failure(
        &self,
        workspace_id: Uuid,
        channel_id: Uuid,
        scope: ImportScope,
        error_code: &'static str,
    ) -> Result<(), ArchiveError> {
        let root_ts = thread_attempt_root(&scope, workspace_id, channel_id)?;
        if ![THREAD_FAILURE_PARSE, THREAD_FAILURE_STORE_REJECTED].contains(&error_code) {
            return Err(ArchiveError::InvalidInput("invalid_import_thread_failure"));
        }
        let mut tx = self.pool.begin().await.map_err(map_db_error)?;
        let scope_id =
            ensure_import_scope_identity_tx(&mut tx, workspace_id, channel_id, &scope).await?;
        sqlx::query(
            "INSERT INTO import_scope_failures (id, scope_id, root_ts, error_code)
             VALUES ($1, $2, $3, $4)",
        )
        .bind(Uuid::new_v4())
        .bind(scope_id)
        .bind(root_ts)
        .bind(error_code)
        .execute(&mut *tx)
        .await
        .map_err(map_db_error)?;
        tx.commit().await.map_err(map_db_error)
    }

    /// Mark a persisted source cursor as requiring a bounded restart.  The
    /// committed boundary is retained, but a NULL cursor is never marked
    /// `complete` by this operation.
    pub async fn mark_import_cursor_expired(
        &self,
        workspace_id: Uuid,
        channel_id: Uuid,
        checkpoint_key: &str,
    ) -> Result<(), ArchiveError> {
        if workspace_id.is_nil()
            || channel_id.is_nil()
            || checkpoint_key.is_empty()
            || checkpoint_key.len() > MAX_CHECKPOINT_KEY_BYTES
        {
            return Err(ArchiveError::InvalidInput("invalid_checkpoint_key"));
        }
        let mut tx = self.pool.begin().await.map_err(map_db_error)?;
        let target = ensure_ingest_target(&mut tx, workspace_id, channel_id).await?;
        lock_channel_tx(&mut tx, workspace_id, &target.slack_channel_id).await?;
        sqlx::query(
            "INSERT INTO ingest_checkpoints
                (workspace_id, channel_id, checkpoint_key, next_cursor, committed_boundary, state, updated_at)
             VALUES ($1, $2, $3, NULL, NULL, 'active', now())
             ON CONFLICT (workspace_id, channel_id, checkpoint_key) DO UPDATE SET
                next_cursor = NULL,
                state = 'active',
                updated_at = now()",
        )
        .bind(workspace_id)
        .bind(channel_id)
        .bind(checkpoint_key)
        .execute(&mut *tx)
        .await
        .map_err(map_db_error)?;
        sqlx::query(
            "UPDATE import_scopes
             SET enumeration_complete = false,
                 coverage_state = 'partial',
                 updated_at = now()
             WHERE workspace_id = $1 AND channel_id = $2 AND scope_key = $3",
        )
        .bind(workspace_id)
        .bind(channel_id)
        .bind(checkpoint_key)
        .execute(&mut *tx)
        .await
        .map_err(map_db_error)?;
        tx.commit().await.map_err(map_db_error)
    }

    /// Collector-fenced cursor restart. The checkpoint reset shares a
    /// transaction with the persistent lease check, preventing stale workers
    /// from mutating a resumed window after another process takes ownership.
    pub async fn mark_import_cursor_expired_fenced(
        &self,
        target: &CollectorTarget,
        fence: CollectorFence,
        checkpoint_key: &str,
    ) -> Result<(), ArchiveError> {
        if checkpoint_key.is_empty() || checkpoint_key.len() > MAX_CHECKPOINT_KEY_BYTES {
            return Err(ArchiveError::InvalidInput("invalid_checkpoint_key"));
        }
        let mut tx = self.pool.begin().await.map_err(map_db_error)?;
        ensure_collector_fence_tx(&mut tx, target, fence).await?;
        let current_target =
            ensure_ingest_target(&mut tx, target.workspace_id(), target.channel_id()).await?;
        if current_target.slack_team_id != target.team_id()
            || current_target.slack_channel_id != target.slack_channel_id()
        {
            return Err(ArchiveError::NotFound);
        }
        lock_channel_tx(
            &mut tx,
            target.workspace_id(),
            &current_target.slack_channel_id,
        )
        .await?;
        sqlx::query(
            "INSERT INTO ingest_checkpoints
                (workspace_id, channel_id, checkpoint_key, next_cursor, committed_boundary, state, updated_at)
             VALUES ($1, $2, $3, NULL, NULL, 'active', now())
             ON CONFLICT (workspace_id, channel_id, checkpoint_key) DO UPDATE SET
                next_cursor = NULL, state = 'active', updated_at = now()",
        )
        .bind(target.workspace_id())
        .bind(target.channel_id())
        .bind(checkpoint_key)
        .execute(&mut *tx)
        .await
        .map_err(map_db_error)?;
        sqlx::query(
            "UPDATE import_scopes
             SET enumeration_complete = false, coverage_state = 'partial', updated_at = now()
             WHERE workspace_id = $1 AND channel_id = $2 AND scope_key = $3",
        )
        .bind(target.workspace_id())
        .bind(target.channel_id())
        .bind(checkpoint_key)
        .execute(&mut *tx)
        .await
        .map_err(map_db_error)?;
        tx.commit().await.map_err(map_db_error)
    }

    /// Public cursor restart cannot mutate coverage after admission revocation,
    /// registry retirement, fence replacement or expiry during the transaction.
    pub async fn mark_public_import_cursor_expired_fenced(
        &self,
        target: &CollectorTarget,
        fence: CollectorFence,
        checkpoint_key: &str,
        admission: &PublicCollectorAdmission,
    ) -> Result<(), ArchiveError> {
        if checkpoint_key.is_empty() || checkpoint_key.len() > MAX_CHECKPOINT_KEY_BYTES {
            return Err(ArchiveError::InvalidInput("invalid_checkpoint_key"));
        }
        admission.validate_target(target)?;
        if !fence.is_bound_to(target) {
            return Err(ArchiveError::Forbidden);
        }
        let mut tx = self.pool.begin().await.map_err(map_db_error)?;
        lock_public_collector_tx(&mut tx, admission, target).await?;
        ensure_collector_fence_tx(&mut tx, target, fence).await?;
        lock_channel_tx(&mut tx, target.workspace_id(), target.slack_channel_id()).await?;
        sqlx::query(
            "INSERT INTO ingest_checkpoints
                (workspace_id, channel_id, checkpoint_key, next_cursor, committed_boundary, state, updated_at)
             VALUES ($1, $2, $3, NULL, NULL, 'active', now())
             ON CONFLICT (workspace_id, channel_id, checkpoint_key) DO UPDATE SET
                next_cursor = NULL, state = 'active', updated_at = now()",
        )
        .bind(target.workspace_id()).bind(target.channel_id()).bind(checkpoint_key)
        .execute(&mut *tx).await.map_err(map_db_error)?;
        sqlx::query(
            "UPDATE import_scopes
             SET enumeration_complete=false, coverage_state='partial', updated_at=now()
             WHERE workspace_id=$1 AND channel_id=$2 AND scope_key=$3",
        )
        .bind(target.workspace_id())
        .bind(target.channel_id())
        .bind(checkpoint_key)
        .execute(&mut *tx)
        .await
        .map_err(map_db_error)?;
        public_collector_still_allowed_tx(&mut tx, admission).await?;
        tx.commit().await.map_err(map_db_error)
    }

    pub async fn apply_event(&self, event: IngestEvent) -> Result<ApplyOutcome, ArchiveError> {
        if event.event_id.starts_with("legacy:") {
            return Err(ArchiveError::InvalidInput("conversion_metadata_required"));
        }
        event.validate()?;
        validate_unresolved_sql_bounds(&event)?;
        let mut tx = self.pool.begin().await.map_err(map_db_error)?;
        let target = ensure_ingest_target_by_external(
            &mut tx,
            event.workspace_id,
            &event.source.team_id,
            &event.source.channel_id,
        )
        .await?;
        lock_channel_tx(&mut tx, event.workspace_id, &target.slack_channel_id).await?;
        let outcome = apply_event_tx(&mut tx, &event, &target, self.deletion_enforced).await?;
        tx.commit().await.map_err(map_db_error)?;
        Ok(outcome)
    }

    /// Messages whose stored body a same-version content conflict blanked
    /// (`uncertain`, body NULL; the behavior before deletion was disabled on
    /// 2026-11-09), with the SHA-256 of every import source page that covers
    /// their timestamp.  Metadata only: no body is read.
    pub async fn list_blanked_messages(&self) -> Result<Vec<BlankedMessage>, ArchiveError> {
        let rows = sqlx::query(
            "SELECT m.id, m.workspace_id, m.channel_id, m.source_team_id, m.source_channel_id,
                    m.source_ts,
                    COALESCE(array_agg(DISTINCT r.source_file_sha256)
                             FILTER (WHERE r.id IS NOT NULL), '{}') AS sources
             FROM messages m
             LEFT JOIN import_page_reports r
               ON r.channel_id = m.channel_id
              AND r.source_kind = 'import'
              AND r.first_source_ts ~ '^[0-9]+[.][0-9]+$'
              AND r.last_source_ts ~ '^[0-9]+[.][0-9]+$'
              AND r.first_source_ts::numeric <= m.source_ts::numeric
              AND r.last_source_ts::numeric >= m.source_ts::numeric
             WHERE m.state = 'uncertain' AND m.body_text IS NULL
             GROUP BY m.id
             ORDER BY m.workspace_id, m.channel_id, m.source_ts_micros, m.id",
        )
        .fetch_all(&self.pool)
        .await
        .map_err(map_db_error)?;
        rows.into_iter()
            .map(|row| {
                let source_ts: String = row
                    .try_get("source_ts")
                    .map_err(|_| ArchiveError::Unavailable)?;
                Ok(BlankedMessage {
                    message_id: row.try_get("id").map_err(|_| ArchiveError::Unavailable)?,
                    workspace_id: row
                        .try_get("workspace_id")
                        .map_err(|_| ArchiveError::Unavailable)?,
                    channel_id: row
                        .try_get("channel_id")
                        .map_err(|_| ArchiveError::Unavailable)?,
                    source_team_id: row
                        .try_get("source_team_id")
                        .map_err(|_| ArchiveError::Unavailable)?,
                    source_channel_id: row
                        .try_get("source_channel_id")
                        .map_err(|_| ArchiveError::Unavailable)?,
                    source_ts: SlackTs::parse(&source_ts)?,
                    import_source_sha256: row
                        .try_get("sources")
                        .map_err(|_| ArchiveError::Unavailable)?,
                })
            })
            .collect()
    }

    /// Restore one blanked message from an event re-parsed out of its
    /// original source.  Nothing is written unless the message is still
    /// blanked and the event reproduces the stored identity, version and
    /// content hash exactly; `apply = false` only checks.  A restore puts back
    /// the body, the unresolved-attachment records the blanking removed and
    /// the `visible` state, and closes the message's open reconcile jobs.
    pub async fn restore_blanked_message(
        &self,
        message_id: Uuid,
        event: &IngestEvent,
        apply: bool,
    ) -> Result<BlankedRestoreOutcome, ArchiveError> {
        event.validate()?;
        let Change::Upsert {
            text,
            author_id,
            thread_ts,
            subtype,
            files,
            unresolved_files,
        } = &event.change
        else {
            return Ok(BlankedRestoreOutcome::SourceMismatch);
        };
        let mut tx = self.pool.begin().await.map_err(map_db_error)?;
        let identity = sqlx::query(
            "SELECT m.workspace_id, c.slack_channel_id, m.source_ts
             FROM messages m JOIN channels c ON c.id = m.channel_id
             WHERE m.id = $1",
        )
        .bind(message_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(map_db_error)?;
        let Some(identity) = identity else {
            return Ok(BlankedRestoreOutcome::NotBlanked);
        };
        let workspace_id: Uuid = identity
            .try_get("workspace_id")
            .map_err(|_| ArchiveError::Unavailable)?;
        let slack_channel_id: String = identity
            .try_get("slack_channel_id")
            .map_err(|_| ArchiveError::Unavailable)?;
        let source_ts: String = identity
            .try_get("source_ts")
            .map_err(|_| ArchiveError::Unavailable)?;
        if workspace_id != event.workspace_id
            || slack_channel_id != event.source.channel_id
            || source_ts != event.source.ts.as_str()
        {
            return Ok(BlankedRestoreOutcome::SourceMismatch);
        }
        // Same lock order as event application: channel, source message, row.
        lock_channel_tx(&mut tx, workspace_id, &slack_channel_id).await?;
        sqlx::query(
            "SELECT pg_advisory_xact_lock(
                hashtextextended($1::text || ':' || $2 || ':' || $3, 0)
             )",
        )
        .bind(workspace_id)
        .bind(&slack_channel_id)
        .bind(&source_ts)
        .execute(&mut *tx)
        .await
        .map_err(map_db_error)?;
        let current = sqlx::query(
            "SELECT content_version, content_hash, state, body_text IS NULL AS blank
             FROM messages WHERE id = $1 FOR UPDATE",
        )
        .bind(message_id)
        .fetch_one(&mut *tx)
        .await
        .map_err(map_db_error)?;
        let state: String = current
            .try_get("state")
            .map_err(|_| ArchiveError::Unavailable)?;
        let blank: bool = current
            .try_get("blank")
            .map_err(|_| ArchiveError::Unavailable)?;
        if state != "uncertain" || !blank {
            return Ok(BlankedRestoreOutcome::NotBlanked);
        }
        let content_version: String = current
            .try_get("content_version")
            .map_err(|_| ArchiveError::Unavailable)?;
        let stored_hash: Vec<u8> = current
            .try_get("content_hash")
            .map_err(|_| ArchiveError::Unavailable)?;
        let normalized_thread_ts = thread_ts
            .as_ref()
            .filter(|candidate| candidate.as_str() != source_ts);
        let hash = content_hash(
            text,
            author_id,
            normalized_thread_ts,
            subtype.as_deref(),
            files,
            unresolved_files,
        )?;
        if content_version != event.source_version.as_str() || stored_hash != hash {
            return Ok(BlankedRestoreOutcome::SourceMismatch);
        }
        if !apply {
            return Ok(BlankedRestoreOutcome::WouldRestore);
        }
        sqlx::query(
            "UPDATE messages SET body_text = $2, state = 'visible', updated_at = now()
             WHERE id = $1",
        )
        .bind(message_id)
        .bind(text)
        .execute(&mut *tx)
        .await
        .map_err(map_db_error)?;
        let unlinked = unlinked_unresolved_files_tx(&mut tx, message_id, unresolved_files).await?;
        replace_unresolved_files_tx(&mut tx, message_id, &unlinked).await?;
        sqlx::query(
            "UPDATE jobs
             SET state = 'cancelled', error_code = 'restored_from_source',
                 completed_at = clock_timestamp(), updated_at = clock_timestamp()
             WHERE job_type = 'reconcile_message' AND message_id = $1
               AND state IN ('queued', 'retry_wait', 'blocked')",
        )
        .bind(message_id)
        .execute(&mut *tx)
        .await
        .map_err(map_db_error)?;
        tx.commit().await.map_err(map_db_error)?;
        Ok(BlankedRestoreOutcome::Restored)
    }

    /// Claim one ready job.  Expired running leases are recoverable by a new
    /// worker, while a live lease is never stolen.
    pub async fn claim_job(
        &self,
        worker_id: &str,
        job_types: &[String],
        lease_for: Duration,
    ) -> Result<Option<JobLease>, ArchiveError> {
        if worker_id.is_empty() || worker_id.len() > 256 || job_types.is_empty() {
            return Err(ArchiveError::InvalidInput("invalid_job_claim"));
        }
        lease_seconds(lease_for)?;
        let mut tx = self.pool.begin().await.map_err(map_db_error)?;
        let row = sqlx::query(
            "SELECT id, job_type, unique_key, workspace_id, channel_id, message_id, payload, attempts
             FROM jobs
             WHERE job_type = ANY($1)
               AND ((state IN ('queued', 'retry_wait') AND next_run_at <= now())
                    OR (state = 'running' AND lease_expires_at <= clock_timestamp()))
             ORDER BY priority ASC, created_at ASC
             FOR UPDATE SKIP LOCKED
             LIMIT 1",
        )
        .bind(job_types)
        .fetch_optional(&mut *tx)
        .await
        .map_err(map_db_error)?;
        let Some(row) = row else {
            tx.commit().await.map_err(map_db_error)?;
            return Ok(None);
        };
        let id: Uuid = row.try_get("id").map_err(|_| ArchiveError::Unavailable)?;
        let lease_token = Uuid::new_v4();
        let lease_expires_at = Utc::now() + lease_for;
        sqlx::query(
            "UPDATE jobs
             SET state = 'running', lease_token = $2, lease_expires_at = $3,
                 worker_id = $4, attempts = attempts + 1, updated_at = now()
             WHERE id = $1",
        )
        .bind(id)
        .bind(lease_token)
        .bind(lease_expires_at)
        .bind(worker_id)
        .execute(&mut *tx)
        .await
        .map_err(map_db_error)?;
        tx.commit().await.map_err(map_db_error)?;
        Ok(Some(JobLease {
            id,
            job_type: row
                .try_get("job_type")
                .map_err(|_| ArchiveError::Unavailable)?,
            unique_key: row
                .try_get("unique_key")
                .map_err(|_| ArchiveError::Unavailable)?,
            workspace_id: row
                .try_get("workspace_id")
                .map_err(|_| ArchiveError::Unavailable)?,
            channel_id: row
                .try_get("channel_id")
                .map_err(|_| ArchiveError::Unavailable)?,
            message_id: row
                .try_get("message_id")
                .map_err(|_| ArchiveError::Unavailable)?,
            payload: row
                .try_get("payload")
                .map_err(|_| ArchiveError::Unavailable)?,
            attempts: row
                .try_get("attempts")
                .map_err(|_| ArchiveError::Unavailable)?,
            lease_token,
            lease_expires_at,
        }))
    }

    pub async fn renew_job(
        &self,
        job_id: Uuid,
        lease_token: Uuid,
        lease_for: Duration,
    ) -> Result<bool, ArchiveError> {
        let _ = lease_seconds(lease_for)?;
        let expires = Utc::now() + lease_for;
        let result = sqlx::query(
            "UPDATE jobs SET lease_expires_at = $3, updated_at = now()
             WHERE id = $1 AND lease_token = $2 AND state = 'running' AND lease_expires_at > clock_timestamp()",
        )
        .bind(job_id)
        .bind(lease_token)
        .bind(expires)
        .execute(&self.pool)
        .await
        .map_err(map_db_error)?;
        Ok(result.rows_affected() == 1)
    }

    pub async fn complete_job(
        &self,
        job_id: Uuid,
        lease_token: Uuid,
    ) -> Result<bool, ArchiveError> {
        let result = sqlx::query(
            "UPDATE jobs SET state = 'succeeded', lease_token = NULL, lease_expires_at = NULL,
                    completed_at = now(), updated_at = now()
             WHERE id = $1 AND lease_token = $2 AND state = 'running' AND lease_expires_at > clock_timestamp()",
        )
        .bind(job_id)
        .bind(lease_token)
        .execute(&self.pool)
        .await
        .map_err(map_db_error)?;
        Ok(result.rows_affected() == 1)
    }

    pub async fn retry_job(
        &self,
        job_id: Uuid,
        lease_token: Uuid,
        next_run_at: DateTime<Utc>,
        error_code: &str,
    ) -> Result<bool, ArchiveError> {
        if error_code.is_empty() || error_code.len() > 128 {
            return Err(ArchiveError::InvalidInput("invalid_job_error"));
        }
        let result = sqlx::query(
            "UPDATE jobs SET state = 'retry_wait', next_run_at = $3, error_code = $4,
                    lease_token = NULL, lease_expires_at = NULL, updated_at = now()
             WHERE id = $1 AND lease_token = $2 AND state = 'running' AND lease_expires_at > clock_timestamp()",
        )
        .bind(job_id)
        .bind(lease_token)
        .bind(next_run_at)
        .bind(error_code)
        .execute(&self.pool)
        .await
        .map_err(map_db_error)?;
        Ok(result.rows_affected() == 1)
    }

    /// Fence and close a job whose source is obsolete (for example, a
    /// deleted message or an embedding result for an old content version).
    /// This is terminal cancellation, so stale workers cannot retry the old
    /// source after a newer ingest has superseded it.
    pub async fn obsolete_job(
        &self,
        job_id: Uuid,
        lease_token: Uuid,
        error_code: &str,
    ) -> Result<bool, ArchiveError> {
        if error_code.is_empty() || error_code.len() > 128 {
            return Err(ArchiveError::InvalidInput("invalid_job_error"));
        }
        let result = sqlx::query(
            "UPDATE jobs SET state = 'cancelled', error_code = $3,
                    lease_token = NULL, lease_expires_at = NULL,
                    completed_at = now(), updated_at = now()
             WHERE id = $1 AND lease_token = $2 AND state = 'running'
               AND lease_expires_at > clock_timestamp()",
        )
        .bind(job_id)
        .bind(lease_token)
        .bind(error_code)
        .execute(&self.pool)
        .await
        .map_err(map_db_error)?;
        Ok(result.rows_affected() == 1)
    }

    /// Purge the sensitive derivatives of a deleted message under the
    /// current job lease.  The source row and deletion tombstone are retained
    /// as the durable anti-resurrection identity.  This is a logical purge:
    /// it does not prove physical erasure from MVCC pages, WAL, backups,
    /// statistics, or SSD media.  `None` means that the lease was lost (or
    /// the job was already reclaimed); callers must not report a successful
    /// purge in that case.
    pub async fn purge_message(
        &self,
        job_id: Uuid,
        lease_token: Uuid,
    ) -> Result<Option<PurgeResult>, ArchiveError> {
        if !self.deletion_enforced {
            // Deletion is disabled outside the D0 synthetic mode: a purge job
            // never removes a message, revision, file or raw payload.
            return Err(ArchiveError::InvalidInput("deletion_disabled"));
        }
        let mut tx = self.pool.begin().await.map_err(map_db_error)?;
        let job = sqlx::query(
            "SELECT job_type, workspace_id, channel_id, message_id, payload
             FROM jobs
             WHERE id = $1 AND lease_token = $2 AND state = 'running'
               AND lease_expires_at > clock_timestamp()",
        )
        .bind(job_id)
        .bind(lease_token)
        .fetch_optional(&mut *tx)
        .await
        .map_err(map_db_error)?;
        let Some(job) = job else {
            tx.rollback().await.map_err(map_db_error)?;
            return Ok(None);
        };
        let job_type: String = job
            .try_get("job_type")
            .map_err(|_| ArchiveError::Unavailable)?;
        if job_type != "purge_message" {
            tx.rollback().await.map_err(map_db_error)?;
            return Err(ArchiveError::InvalidInput("not_purge_job"));
        }
        let message_id: Uuid = job
            .try_get::<Option<Uuid>, _>("message_id")
            .map_err(|_| ArchiveError::Unavailable)?
            .ok_or(ArchiveError::InvalidInput("purge_job_missing_message"))?;
        let job_workspace_id: Option<Uuid> = job
            .try_get("workspace_id")
            .map_err(|_| ArchiveError::Unavailable)?;
        let job_channel_id: Option<Uuid> = job
            .try_get("channel_id")
            .map_err(|_| ArchiveError::Unavailable)?;
        let message_id_text = message_id.to_string();
        let payload: Value = job
            .try_get("payload")
            .map_err(|_| ArchiveError::Unavailable)?;
        if payload.get("message_id").and_then(Value::as_str) != Some(message_id_text.as_str()) {
            let blocked =
                block_running_job_tx(&mut tx, job_id, lease_token, "purge_job_identity_mismatch")
                    .await?;
            if !blocked {
                tx.rollback().await.map_err(map_db_error)?;
                return Ok(None);
            }
            tx.commit().await.map_err(map_db_error)?;
            return Ok(Some(rejected_purge_result(message_id)));
        }

        // Ingest/edit/delete transactions take the channel lock before the
        // natural source-key lock.  Keep this order so an expired purge
        // cannot deadlock with a concurrent event for the same message.
        let target = sqlx::query(
            "SELECT workspace_id, channel_id, source_channel_id, source_ts
             FROM messages WHERE id = $1",
        )
        .bind(message_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(map_db_error)?;
        let Some(target) = target else {
            tx.rollback().await.map_err(map_db_error)?;
            return Ok(None);
        };
        let workspace_id: Uuid = target
            .try_get("workspace_id")
            .map_err(|_| ArchiveError::Unavailable)?;
        let channel_id: Uuid = target
            .try_get("channel_id")
            .map_err(|_| ArchiveError::Unavailable)?;
        let source_channel_id: String = target
            .try_get("source_channel_id")
            .map_err(|_| ArchiveError::Unavailable)?;
        let source_ts: String = target
            .try_get("source_ts")
            .map_err(|_| ArchiveError::Unavailable)?;
        if job_workspace_id != Some(workspace_id) || job_channel_id != Some(channel_id) {
            let blocked =
                block_running_job_tx(&mut tx, job_id, lease_token, "purge_job_scope_mismatch")
                    .await?;
            if !blocked {
                tx.rollback().await.map_err(map_db_error)?;
                return Ok(None);
            }
            tx.commit().await.map_err(map_db_error)?;
            return Ok(Some(rejected_purge_result(message_id)));
        }
        lock_channel_tx(&mut tx, workspace_id, &source_channel_id).await?;
        lock_source_key_tx(&mut tx, workspace_id, &source_channel_id, &source_ts).await?;

        let message = sqlx::query(
            "SELECT state, source_channel_id, source_ts
             FROM messages WHERE id = $1 FOR UPDATE",
        )
        .bind(message_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(map_db_error)?;
        let Some(message) = message else {
            tx.rollback().await.map_err(map_db_error)?;
            return Ok(None);
        };
        let state: String = message
            .try_get("state")
            .map_err(|_| ArchiveError::Unavailable)?;

        // Lock the job after the message, matching embedding commit order.
        // The lease check uses clock_timestamp rather than transaction-start
        // now(), so a long purge cannot commit after its lease expires.
        let job = sqlx::query(
            "SELECT job_type, message_id, payload
             FROM jobs
             WHERE id = $1 AND lease_token = $2 AND state = 'running'
               AND lease_expires_at > clock_timestamp()
             FOR UPDATE",
        )
        .bind(job_id)
        .bind(lease_token)
        .fetch_optional(&mut *tx)
        .await
        .map_err(map_db_error)?;
        let Some(job) = job else {
            tx.rollback().await.map_err(map_db_error)?;
            return Ok(None);
        };
        let locked_job_type: String = job
            .try_get("job_type")
            .map_err(|_| ArchiveError::Unavailable)?;
        let locked_message_id: Option<Uuid> = job
            .try_get("message_id")
            .map_err(|_| ArchiveError::Unavailable)?;
        let locked_payload: Value = job
            .try_get("payload")
            .map_err(|_| ArchiveError::Unavailable)?;
        if locked_job_type != "purge_message"
            || locked_message_id != Some(message_id)
            || locked_payload.get("message_id").and_then(Value::as_str)
                != Some(message_id_text.as_str())
        {
            let blocked =
                block_running_job_tx(&mut tx, job_id, lease_token, "purge_job_identity_mismatch")
                    .await?;
            if !blocked {
                tx.rollback().await.map_err(map_db_error)?;
                return Ok(None);
            }
            tx.commit().await.map_err(map_db_error)?;
            return Ok(Some(rejected_purge_result(message_id)));
        }

        let tombstone = sqlx::query(
            "SELECT purge_policy, retention_until,
                    retention_until <= clock_timestamp() AS retention_due
             FROM deletion_tombstones
             WHERE workspace_id = $1 AND channel_id = $2 AND source_ts = $3
             FOR UPDATE",
        )
        .bind(workspace_id)
        .bind(channel_id)
        .bind(&source_ts)
        .fetch_optional(&mut *tx)
        .await
        .map_err(map_db_error)?;
        let Some(tombstone) = tombstone else {
            let blocked =
                block_running_job_tx(&mut tx, job_id, lease_token, "purge_missing_tombstone")
                    .await?;
            if !blocked {
                tx.rollback().await.map_err(map_db_error)?;
                return Ok(None);
            }
            tx.commit().await.map_err(map_db_error)?;
            return Ok(Some(rejected_purge_result(message_id)));
        };
        let purge_policy: String = tombstone
            .try_get("purge_policy")
            .map_err(|_| ArchiveError::Unavailable)?;
        let retention_until: DateTime<Utc> = tombstone
            .try_get("retention_until")
            .map_err(|_| ArchiveError::Unavailable)?;
        let retention_due: bool = tombstone
            .try_get("retention_due")
            .map_err(|_| ArchiveError::Unavailable)?;
        if state != "deleted" {
            let blocked =
                block_running_job_tx(&mut tx, job_id, lease_token, "purge_source_not_deleted")
                    .await?;
            if !blocked {
                tx.rollback().await.map_err(map_db_error)?;
                return Ok(None);
            }
            tx.commit().await.map_err(map_db_error)?;
            return Ok(Some(rejected_purge_result(message_id)));
        }
        if purge_policy != D0_PURGE_POLICY && purge_policy != "approved_retention" {
            let blocked =
                block_running_job_tx(&mut tx, job_id, lease_token, "unknown_purge_policy").await?;
            if !blocked {
                tx.rollback().await.map_err(map_db_error)?;
                return Ok(None);
            }
            tx.commit().await.map_err(map_db_error)?;
            return Ok(Some(rejected_purge_result(message_id)));
        }
        if !retention_due {
            let updated = sqlx::query(
                "UPDATE jobs SET state = 'retry_wait', next_run_at = $3,
                        error_code = 'retention_not_due', lease_token = NULL,
                        lease_expires_at = NULL, updated_at = clock_timestamp()
                 WHERE id = $1 AND lease_token = $2 AND state = 'running'
                   AND lease_expires_at > clock_timestamp()",
            )
            .bind(job_id)
            .bind(lease_token)
            .bind(retention_until)
            .execute(&mut *tx)
            .await
            .map_err(map_db_error)?;
            if updated.rows_affected() != 1 {
                tx.rollback().await.map_err(map_db_error)?;
                return Ok(None);
            }
            tx.commit().await.map_err(map_db_error)?;
            return Ok(Some(PurgeResult {
                message_id,
                status: PurgeStatus::RetryPendingRetention,
                revisions_removed: 0,
                embeddings_removed: 0,
                event_payloads_purged: 0,
                file_links_removed: 0,
                files_removed: 0,
                jobs_cancelled: 0,
            }));
        }

        let revisions_removed = sqlx::query("DELETE FROM message_revisions WHERE message_id = $1")
            .bind(message_id)
            .execute(&mut *tx)
            .await
            .map_err(map_db_error)?
            .rows_affected();
        let embeddings_removed = sqlx::query("DELETE FROM embeddings WHERE message_id = $1")
            .bind(message_id)
            .execute(&mut *tx)
            .await
            .map_err(map_db_error)?
            .rows_affected();

        let file_rows = sqlx::query(
            "SELECT f.id, f.object_ref, f.state
             FROM files f
             WHERE f.id IN (
                 SELECT file_id FROM message_files WHERE message_id = $1
                 UNION
                 SELECT file_id FROM message_detached_files WHERE message_id = $1
             )
             FOR UPDATE OF f",
        )
        .bind(message_id)
        .fetch_all(&mut *tx)
        .await
        .map_err(map_db_error)?;
        let mut file_links_removed = 0_u64;
        let mut files_removed = 0_u64;
        let mut external_object_pending = false;
        for row in file_rows {
            let file_id: Uuid = row.try_get("id").map_err(|_| ArchiveError::Unavailable)?;
            let object_ref: Option<String> = row
                .try_get("object_ref")
                .map_err(|_| ArchiveError::Unavailable)?;
            let file_state: String = row
                .try_get("state")
                .map_err(|_| ArchiveError::Unavailable)?;
            let shared = sqlx::query_scalar::<_, bool>(
                "SELECT EXISTS (
                    SELECT 1 FROM message_files other
                    WHERE other.file_id = $1 AND other.message_id <> $2
                ) OR EXISTS (
                    SELECT 1 FROM message_detached_files other
                    WHERE other.file_id = $1 AND other.message_id <> $2
                )",
            )
            .bind(file_id)
            .bind(message_id)
            .fetch_one(&mut *tx)
            .await
            .map_err(map_db_error)?;
            if object_ref.as_deref().is_some_and(|value| !value.is_empty()) && !shared {
                external_object_pending = true;
                let object_ref = object_ref.as_deref().ok_or(ArchiveError::Unavailable)?;
                retire_file_object_tx(&mut tx, file_id, object_ref).await?;
                sqlx::query(
                    "UPDATE files SET name = '[purged]', mime_type = NULL, size_bytes = NULL,
                            object_ref = NULL, checksum = NULL, crypto_format = NULL,
                            key_version = NULL, state = 'purged', updated_at = clock_timestamp()
                     WHERE id = $1",
                )
                .bind(file_id)
                .execute(&mut *tx)
                .await
                .map_err(map_db_error)?;
                continue;
            }
            if !shared && has_pending_file_object_retirement_tx(&mut tx, file_id).await? {
                // The current object was already detached by an earlier
                // transaction, but its external deletion is not acknowledged
                // yet.  Keep the message link and purge job pending so the
                // retirement row cannot be lost by deleting the file row.
                external_object_pending = true;
                continue;
            }
            let removed =
                sqlx::query("DELETE FROM message_files WHERE message_id = $1 AND file_id = $2")
                    .bind(message_id)
                    .bind(file_id)
                    .execute(&mut *tx)
                    .await
                    .map_err(map_db_error)?
                    .rows_affected();
            let detached = sqlx::query(
                "DELETE FROM message_detached_files WHERE message_id = $1 AND file_id = $2",
            )
            .bind(message_id)
            .bind(file_id)
            .execute(&mut *tx)
            .await
            .map_err(map_db_error)?
            .rows_affected();
            file_links_removed += removed + detached;
            if shared && file_state != "ready" && object_ref.as_deref().is_none_or(str::is_empty) {
                // A pending shared attachment may have its stable job bound
                // to the message being purged.  Rebind it after removing the
                // link so the later message still gets a download attempt.
                cancel_file_download_jobs_tx(&mut tx, file_id).await?;
                if let Some(remaining) = sqlx::query(
                    "SELECT m.id, m.workspace_id, m.channel_id
                     FROM message_files mf
                     JOIN messages m ON m.id = mf.message_id
                     WHERE mf.file_id = $1 AND m.state = 'visible'
                     ORDER BY m.id
                     LIMIT 1",
                )
                .bind(file_id)
                .fetch_optional(&mut *tx)
                .await
                .map_err(map_db_error)?
                {
                    let remaining_message: Uuid = remaining
                        .try_get("id")
                        .map_err(|_| ArchiveError::Unavailable)?;
                    let remaining_workspace: Uuid = remaining
                        .try_get("workspace_id")
                        .map_err(|_| ArchiveError::Unavailable)?;
                    let remaining_channel: Uuid = remaining
                        .try_get("channel_id")
                        .map_err(|_| ArchiveError::Unavailable)?;
                    enqueue_file_download_job_tx(
                        &mut tx,
                        file_id,
                        remaining_workspace,
                        remaining_channel,
                        remaining_message,
                    )
                    .await?;
                }
            }
            if !shared && object_ref.as_deref().is_none_or(str::is_empty) {
                files_removed += sqlx::query("DELETE FROM files WHERE id = $1")
                    .bind(file_id)
                    .execute(&mut *tx)
                    .await
                    .map_err(map_db_error)?
                    .rows_affected();
            }
        }

        replace_unresolved_files_tx(&mut tx, message_id, &[]).await?;
        sqlx::query("DELETE FROM message_reactions WHERE message_id = $1")
            .bind(message_id)
            .execute(&mut *tx)
            .await
            .map_err(map_db_error)?;
        // A purged source keeps only identity/fencing metadata.  The zero
        // hash prevents an old worker result from matching after purge.
        sqlx::query(
            "UPDATE messages
             SET body_text = NULL, thread_root_ts = NULL,
                 author_slack_user_id = '[purged]', source_team_id = '[purged]',
                 subtype = NULL, content_hash = $2, updated_at = clock_timestamp()
             WHERE id = $1",
        )
        .bind(message_id)
        .bind(vec![0_u8; 32])
        .execute(&mut *tx)
        .await
        .map_err(map_db_error)?;

        let event_payloads_purged = sqlx::query(
            "UPDATE event_inbox
             SET payload = jsonb_build_object('purged', true),
                 payload_purged_at = COALESCE(payload_purged_at, clock_timestamp())
             WHERE workspace_id = $1 AND source_channel_id = $2 AND source_ts = $3
               AND payload <> jsonb_build_object('purged', true)",
        )
        .bind(workspace_id)
        .bind(&source_channel_id)
        .bind(&source_ts)
        .execute(&mut *tx)
        .await
        .map_err(map_db_error)?
        .rows_affected();

        let jobs_cancelled = sqlx::query(
            "UPDATE jobs
             SET state = 'cancelled', error_code = 'purged_source',
                 lease_token = NULL, lease_expires_at = NULL,
                 completed_at = clock_timestamp(), updated_at = clock_timestamp()
             WHERE message_id = $1 AND id <> $2
               AND state IN ('queued', 'running', 'retry_wait', 'blocked')",
        )
        .bind(message_id)
        .bind(job_id)
        .execute(&mut *tx)
        .await
        .map_err(map_db_error)?
        .rows_affected();

        let (status, error_code) = if external_object_pending {
            (
                PurgeStatus::RetryPendingExternalObject,
                "external_object_delete_required",
            )
        } else {
            (PurgeStatus::Completed, "")
        };
        if external_object_pending {
            sqlx::query(
                "UPDATE deletion_tombstones
                 SET purge_state = 'blocked', purge_error_code = $4,
                     purge_requested_at = COALESCE(purge_requested_at, clock_timestamp()),
                     purged_at = NULL
                 WHERE workspace_id = $1 AND channel_id = $2 AND source_ts = $3",
            )
            .bind(workspace_id)
            .bind(channel_id)
            .bind(&source_ts)
            .bind(error_code)
            .execute(&mut *tx)
            .await
            .map_err(map_db_error)?;
        } else {
            sqlx::query(
                "UPDATE deletion_tombstones
                 SET purge_state = 'completed', purge_error_code = NULL,
                     purge_requested_at = COALESCE(purge_requested_at, clock_timestamp()),
                     purged_at = clock_timestamp()
                 WHERE workspace_id = $1 AND channel_id = $2 AND source_ts = $3",
            )
            .bind(workspace_id)
            .bind(channel_id)
            .bind(&source_ts)
            .execute(&mut *tx)
            .await
            .map_err(map_db_error)?;
        }
        let completed = if external_object_pending {
            sqlx::query(
                "UPDATE jobs SET state = 'retry_wait', next_run_at = clock_timestamp() + interval '60 seconds',
                        error_code = $3, lease_token = NULL, lease_expires_at = NULL,
                        updated_at = clock_timestamp()
                 WHERE id = $1 AND lease_token = $2 AND state = 'running'
                   AND lease_expires_at > clock_timestamp()",
            )
            .bind(job_id)
            .bind(lease_token)
            .bind(error_code)
            .execute(&mut *tx)
            .await
            .map_err(map_db_error)?
        } else {
            sqlx::query(
                "UPDATE jobs SET state = 'succeeded', lease_token = NULL,
                        lease_expires_at = NULL, completed_at = clock_timestamp(),
                        updated_at = clock_timestamp()
                 WHERE id = $1 AND lease_token = $2 AND state = 'running'
                   AND lease_expires_at > clock_timestamp()",
            )
            .bind(job_id)
            .bind(lease_token)
            .execute(&mut *tx)
            .await
            .map_err(map_db_error)?
        };
        if completed.rows_affected() != 1 {
            tx.rollback().await.map_err(map_db_error)?;
            return Ok(None);
        }
        tx.commit().await.map_err(map_db_error)?;
        Ok(Some(PurgeResult {
            message_id,
            status,
            revisions_removed,
            embeddings_removed,
            event_payloads_purged,
            file_links_removed,
            files_removed,
            jobs_cancelled,
        }))
    }

    /// A file/object worker calls this only after it has independently
    /// confirmed deletion of `expected_object_ref`.  The expected identity is
    /// required so a stale acknowledgement cannot clear a newer object.  The
    /// transaction locks retry-wait purge jobs before touching the file row,
    /// matching `purge_message`'s job-then-file order and avoiding the former
    /// file-then-job deadlock.
    pub async fn acknowledge_file_object_purged(
        &self,
        file_id: Uuid,
        expected_object_ref: &str,
    ) -> Result<bool, ArchiveError> {
        validate_canonical_object_ref(expected_object_ref)?;
        let mut tx = self.pool.begin().await.map_err(map_db_error)?;

        // A purge transaction locks its running job before it locks a file.
        // Lock every retry-wait purge job associated with this file first so
        // an acknowledgement cannot hold the file while waiting for a job.
        let _pending_jobs = sqlx::query(
            "SELECT j.id
             FROM jobs j
             WHERE j.job_type = 'purge_message' AND j.state = 'retry_wait'
               AND j.message_id IN (
                   SELECT message_id FROM message_files WHERE file_id = $1
                   UNION
                   SELECT message_id FROM message_detached_files WHERE file_id = $1
               )
             ORDER BY j.id
             FOR UPDATE OF j",
        )
        .bind(file_id)
        .fetch_all(&mut *tx)
        .await
        .map_err(map_db_error)?;

        // New rows keep detached object identities here.  Removing the
        // retirement is safe even when the file has already been reattached:
        // the retired object is no longer the file's current object.
        let retirement = sqlx::query(
            "DELETE FROM file_object_retirements
             WHERE file_id = $1 AND object_ref = $2 AND state = 'pending'",
        )
        .bind(file_id)
        .bind(expected_object_ref)
        .execute(&mut *tx)
        .await
        .map_err(map_db_error)?;

        // Keep a narrow compatibility path for rows created before the
        // retirement table was introduced.  It still requires an exact object
        // identity, retry_wait state, and no visible message reference.
        let legacy_workspace_id: Option<Uuid> = if retirement.rows_affected() == 0 {
            let row = sqlx::query(
                "UPDATE files
                 SET object_ref = NULL, checksum = NULL, crypto_format = NULL,
                     key_version = NULL, state = 'purged', updated_at = clock_timestamp()
                 WHERE id = $1 AND object_ref = $2 AND state = 'retry_wait'
                   AND NOT EXISTS (
                       SELECT 1 FROM message_files mf
                       JOIN messages m ON m.id = mf.message_id
                       WHERE mf.file_id = files.id AND m.state = 'visible'
                   )
                 RETURNING workspace_id",
            )
            .bind(file_id)
            .bind(expected_object_ref)
            .fetch_optional(&mut *tx)
            .await
            .map_err(map_db_error)?;
            row.map(|value| {
                value
                    .try_get("workspace_id")
                    .map_err(|_| ArchiveError::Unavailable)
            })
            .transpose()?
        } else {
            None
        };
        if let Some(workspace_id) = legacy_workspace_id {
            sqlx::query(
                "INSERT INTO file_object_uuid_allocations
                     (workspace_id, object_ref, owner_file_id)
                 VALUES ($1, $2, $3)
                 ON CONFLICT (workspace_id, object_ref) DO NOTHING",
            )
            .bind(workspace_id)
            .bind(expected_object_ref)
            .bind(file_id)
            .execute(&mut *tx)
            .await
            .map_err(map_db_error)?;
            let allocation_owner = sqlx::query_scalar::<_, Uuid>(
                "SELECT owner_file_id FROM file_object_uuid_allocations
                 WHERE workspace_id = $1 AND object_ref = $2",
            )
            .bind(workspace_id)
            .bind(expected_object_ref)
            .fetch_one(&mut *tx)
            .await
            .map_err(map_db_error)?;
            if allocation_owner != file_id {
                return Err(ArchiveError::Unavailable);
            }
            sqlx::query(
                "INSERT INTO file_object_uuid_registry (workspace_id, object_ref)
                 VALUES ($1, $2)
                 ON CONFLICT (workspace_id, object_ref) DO NOTHING",
            )
            .bind(workspace_id)
            .bind(expected_object_ref)
            .execute(&mut *tx)
            .await
            .map_err(map_db_error)?;
        }
        let changed = retirement.rows_affected() == 1 || legacy_workspace_id.is_some();
        if changed {
            // Edits can detach a file without creating a purge job.  Once the
            // worker has acknowledged the retired object, remove that
            // orphaned purged row only when no current object, message link,
            // or other pending retirement still protects it.  A reattached
            // file remains untouched because it is pending/ready or has a
            // live object_ref.
            sqlx::query(
                "DELETE FROM files
                 WHERE id = $1 AND object_ref IS NULL AND state = 'purged'
                   AND NOT EXISTS (
                       SELECT 1 FROM message_files mf WHERE mf.file_id = files.id
                   )
                   AND NOT EXISTS (
                       SELECT 1 FROM message_detached_files d WHERE d.file_id = files.id
                   )
                   AND NOT EXISTS (
                       SELECT 1 FROM file_object_retirements r
                       WHERE r.file_id = files.id AND r.state = 'pending'
                   )",
            )
            .bind(file_id)
            .execute(&mut *tx)
            .await
            .map_err(map_db_error)?;
            sqlx::query(
                "UPDATE jobs SET state = 'queued', next_run_at = clock_timestamp(),
                        error_code = NULL, lease_token = NULL, lease_expires_at = NULL,
                        completed_at = NULL, updated_at = clock_timestamp()
                 WHERE job_type = 'purge_message' AND state = 'retry_wait'
                   AND message_id IN (
                       SELECT message_id FROM message_files WHERE file_id = $1
                       UNION
                       SELECT message_id FROM message_detached_files WHERE file_id = $1
                   )",
            )
            .bind(file_id)
            .execute(&mut *tx)
            .await
            .map_err(map_db_error)?;
        }
        tx.commit().await.map_err(map_db_error)?;
        Ok(changed)
    }

    /// Return durable status for a reconcile job.  This is intentionally a
    /// local status boundary: no Slack/API call is made here.
    pub async fn reconcile_status(
        &self,
        job_id: Uuid,
    ) -> Result<Option<ReconcileJobStatus>, ArchiveError> {
        let row = sqlx::query(
            "SELECT id, message_id, state, error_code, attempts, next_run_at, updated_at
             FROM jobs WHERE id = $1 AND job_type = 'reconcile_message'",
        )
        .bind(job_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(map_db_error)?;
        let Some(row) = row else {
            return Ok(None);
        };
        Ok(Some(ReconcileJobStatus {
            job_id: row.try_get("id").map_err(|_| ArchiveError::Unavailable)?,
            message_id: row
                .try_get("message_id")
                .map_err(|_| ArchiveError::Unavailable)?,
            state: row
                .try_get("state")
                .map_err(|_| ArchiveError::Unavailable)?,
            error_code: row
                .try_get("error_code")
                .map_err(|_| ArchiveError::Unavailable)?,
            attempts: row
                .try_get("attempts")
                .map_err(|_| ArchiveError::Unavailable)?,
            next_run_at: row
                .try_get("next_run_at")
                .map_err(|_| ArchiveError::Unavailable)?,
            updated_at: row
                .try_get("updated_at")
                .map_err(|_| ArchiveError::Unavailable)?,
        }))
    }

    /// Mark a reconcile job blocked when no approved external source/provider
    /// is configured.  The live lease and job type are fenced in SQL.
    pub async fn block_reconcile_job(
        &self,
        job_id: Uuid,
        lease_token: Uuid,
        error_code: &str,
    ) -> Result<bool, ArchiveError> {
        validate_job_error_code(error_code)?;
        let changed = sqlx::query(
            "UPDATE jobs SET state = 'blocked', error_code = $3,
                    lease_token = NULL, lease_expires_at = NULL, updated_at = clock_timestamp()
             WHERE id = $1 AND lease_token = $2 AND job_type = 'reconcile_message'
               AND state = 'running' AND lease_expires_at > clock_timestamp()",
        )
        .bind(job_id)
        .bind(lease_token)
        .bind(error_code)
        .execute(&self.pool)
        .await
        .map_err(map_db_error)?;
        Ok(changed.rows_affected() == 1)
    }

    pub async fn enqueue_job(
        &self,
        job_type: &str,
        unique_key: &str,
        workspace_id: Option<Uuid>,
        channel_id: Option<Uuid>,
        message_id: Option<Uuid>,
        payload: Value,
    ) -> Result<Uuid, ArchiveError> {
        let mut tx = self.pool.begin().await.map_err(map_db_error)?;
        let file_job_payload = payload.clone();
        let id = enqueue_job_tx(
            &mut tx,
            job_type,
            unique_key,
            workspace_id,
            channel_id,
            message_id,
            payload,
        )
        .await?;
        // The fixed D0 attachment command deliberately uses the stable
        // `file:{file_id}` key through this public method.  Requeue terminal
        // file jobs when that command is run after a detach/re-attach cycle;
        // generic jobs retain their idempotent terminal semantics.
        if job_type == "file_download"
            && let (Some(workspace_id), Some(channel_id), Some(message_id)) =
                (workspace_id, channel_id, message_id)
        {
            refresh_file_download_job_tx(
                &mut tx,
                id,
                workspace_id,
                channel_id,
                message_id,
                file_job_payload,
            )
            .await?;
        }
        tx.commit().await.map_err(map_db_error)?;
        Ok(id)
    }

    /// Enqueue an idempotent real-model reindex for the message's current
    /// content version.  The model revision and content version are part of
    /// the unique key and payload, so a newer edit or model cannot reuse an
    /// older worker result.
    pub async fn enqueue_embedding_reindex(
        &self,
        message_id: Uuid,
        model_name: &str,
        model_revision: &str,
    ) -> Result<Uuid, ArchiveError> {
        if model_name.is_empty() || model_revision.is_empty() {
            return Err(ArchiveError::InvalidInput("invalid_model_spec"));
        }
        let mut tx = self.pool.begin().await.map_err(map_db_error)?;
        let model = sqlx::query(
            "SELECT dimensions, is_fake, state
             FROM embedding_models WHERE name = $1 AND revision = $2",
        )
        .bind(model_name)
        .bind(model_revision)
        .fetch_optional(&mut *tx)
        .await
        .map_err(map_db_error)?
        .ok_or(ArchiveError::InvalidInput("unknown_embedding_model"))?;
        let dimensions: i32 = model
            .try_get("dimensions")
            .map_err(|_| ArchiveError::Unavailable)?;
        let is_fake: bool = model
            .try_get("is_fake")
            .map_err(|_| ArchiveError::Unavailable)?;
        let state: String = model
            .try_get("state")
            .map_err(|_| ArchiveError::Unavailable)?;
        if is_fake || state != "ready" || !(1..=16_000).contains(&dimensions) {
            return Err(ArchiveError::InvalidInput("embedding_model_not_ready"));
        }
        let message = sqlx::query(
            "SELECT workspace_id, channel_id, content_version, state
             FROM messages WHERE id = $1 FOR UPDATE",
        )
        .bind(message_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(map_db_error)?
        .ok_or(ArchiveError::NotFound)?;
        let workspace_id: Uuid = message
            .try_get("workspace_id")
            .map_err(|_| ArchiveError::Unavailable)?;
        let channel_id: Uuid = message
            .try_get("channel_id")
            .map_err(|_| ArchiveError::Unavailable)?;
        let content_version: String = message
            .try_get("content_version")
            .map_err(|_| ArchiveError::Unavailable)?;
        let message_state: String = message
            .try_get("state")
            .map_err(|_| ArchiveError::Unavailable)?;
        if message_state != "visible" {
            return Err(ArchiveError::InvalidInput("embedding_source_not_visible"));
        }
        let unique_key =
            format!("embedding:{message_id}:{content_version}:{model_name}:{model_revision}");
        let job_id = enqueue_job_tx(
            &mut tx,
            "embedding",
            &unique_key,
            Some(workspace_id),
            Some(channel_id),
            Some(message_id),
            json!({
                "message_id": message_id,
                "content_version": content_version,
                "model_name": model_name,
                "model_revision": model_revision,
                "dimensions": dimensions,
            }),
        )
        .await?;
        tx.commit().await.map_err(map_db_error)?;
        Ok(job_id)
    }

    /// Compatibility wrapper for the original one-chunk worker API.
    pub async fn complete_embedding(&self, write: EmbeddingWrite) -> Result<bool, ArchiveError> {
        self.complete_embeddings(EmbeddingBatchWrite {
            job_id: write.job_id,
            lease_token: write.lease_token,
            message_id: write.message_id,
            content_version: write.content_version,
            model_name: write.model_name,
            model_revision: write.model_revision,
            source_hash: write.source_hash,
            chunks: vec![EmbeddingChunkWrite {
                chunk_index: write.chunk_index,
                vector: write.vector,
            }],
        })
        .await
    }

    /// Fenced, all-or-nothing embedding commit.  Every chunk is validated
    /// against the same message version/hash/model and the job lease.  The
    /// transaction deletes/replaces all existing chunks for that model so a
    /// shorter reindex cannot leave an old tail chunk ready.
    pub async fn complete_embeddings(
        &self,
        write: EmbeddingBatchWrite,
    ) -> Result<bool, ArchiveError> {
        if write.source_hash.is_empty()
            || write.content_version.is_empty()
            || write.model_name.is_empty()
            || write.model_revision.is_empty()
            || write.chunks.is_empty()
        {
            return Err(ArchiveError::InvalidInput("invalid_embedding"));
        }
        for (expected, chunk) in write.chunks.iter().enumerate() {
            if chunk.chunk_index != expected as i32 {
                return Err(ArchiveError::InvalidInput("embedding_chunk_order"));
            }
            validate_vector(&chunk.vector)?;
        }
        let mut tx = self.pool.begin().await.map_err(map_db_error)?;
        // Ingest/edit transactions lock the message row before they enqueue
        // or update a job.  Take the same order here (message, then job) so
        // a concurrent edit cannot deadlock against an embedding commit that
        // is replacing the current vector set.
        let current = sqlx::query(
            "SELECT m.content_version, m.content_hash, m.state
             FROM messages m WHERE m.id = $1 FOR UPDATE",
        )
        .bind(write.message_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(map_db_error)?;
        let Some(current) = current else {
            tx.rollback().await.map_err(map_db_error)?;
            return Ok(false);
        };
        let current_version: String = current
            .try_get("content_version")
            .map_err(|_| ArchiveError::Unavailable)?;
        let current_hash: Vec<u8> = current
            .try_get("content_hash")
            .map_err(|_| ArchiveError::Unavailable)?;
        let state: String = current
            .try_get("state")
            .map_err(|_| ArchiveError::Unavailable)?;
        let job = sqlx::query(
            "SELECT job_type, message_id, payload
             FROM jobs
             WHERE id = $1 AND lease_token = $2 AND state = 'running'
               AND lease_expires_at > clock_timestamp()
             FOR UPDATE",
        )
        .bind(write.job_id)
        .bind(write.lease_token)
        .fetch_optional(&mut *tx)
        .await
        .map_err(map_db_error)?;
        let Some(job) = job else {
            tx.rollback().await.map_err(map_db_error)?;
            return Ok(false);
        };
        let job_type: String = job
            .try_get("job_type")
            .map_err(|_| ArchiveError::Unavailable)?;
        let job_message_id: Option<Uuid> = job
            .try_get("message_id")
            .map_err(|_| ArchiveError::Unavailable)?;
        let job_payload: Value = job
            .try_get("payload")
            .map_err(|_| ArchiveError::Unavailable)?;
        let job_content_version = job_payload.get("content_version").and_then(Value::as_str);
        let job_model_name = job_payload.get("model_name").and_then(Value::as_str);
        let job_model_revision = job_payload.get("model_revision").and_then(Value::as_str);
        let job_chunk_count = job_payload.get("chunk_count").and_then(Value::as_u64);
        if job_type != "embedding"
            || job_message_id != Some(write.message_id)
            || job_content_version != Some(write.content_version.as_str())
            || job_model_name.is_some_and(|name| name != write.model_name.as_str())
            || job_model_revision.is_some_and(|revision| revision != write.model_revision.as_str())
            || job_chunk_count.is_some_and(|count| count != write.chunks.len() as u64)
        {
            tx.rollback().await.map_err(map_db_error)?;
            return Ok(false);
        }
        if current_version != write.content_version
            || current_hash != write.source_hash
            || state != "visible"
        {
            sqlx::query(
                "UPDATE jobs SET state = 'cancelled', lease_token = NULL, lease_expires_at = NULL, updated_at = now()
                 WHERE id = $1 AND lease_token = $2",
            )
            .bind(write.job_id)
            .bind(write.lease_token)
            .execute(&mut *tx)
            .await
            .map_err(map_db_error)?;
            tx.commit().await.map_err(map_db_error)?;
            return Ok(false);
        }
        let model = sqlx::query(
            "SELECT dimensions, is_fake FROM embedding_models
             WHERE name = $1 AND revision = $2 AND state = 'ready'",
        )
        .bind(&write.model_name)
        .bind(&write.model_revision)
        .fetch_optional(&mut *tx)
        .await
        .map_err(map_db_error)?
        .ok_or(ArchiveError::InvalidInput("unknown_embedding_model"))?;
        let model_dimensions: i32 = model
            .try_get("dimensions")
            .map_err(|_| ArchiveError::Unavailable)?;
        let model_is_fake: bool = model
            .try_get("is_fake")
            .map_err(|_| ArchiveError::Unavailable)?;
        let model_spec = ModelSpec {
            name: write.model_name.clone(),
            revision: write.model_revision.clone(),
            dimensions: model_dimensions as usize,
            is_fake: model_is_fake,
        };
        for chunk in &write.chunks {
            // The generic preflight above only protects the SQL/vector
            // boundary.  The model contract also requires finite, non-zero,
            // unit-normalized vectors, so preserve those specific failures
            // instead of collapsing them into a dimension error.
            validate_embedding_for_spec(&chunk.vector, &model_spec)?;
        }

        sqlx::query(
            "DELETE FROM embeddings
             WHERE message_id = $1 AND model_name = $2 AND model_revision = $3",
        )
        .bind(write.message_id)
        .bind(&write.model_name)
        .bind(&write.model_revision)
        .execute(&mut *tx)
        .await
        .map_err(map_db_error)?;
        for chunk in &write.chunks {
            sqlx::query(
                "INSERT INTO embeddings
                    (id, message_id, chunk_index, model_name, model_revision, dimensions,
                     source_hash, content_version, vector, state, created_at, updated_at)
                 VALUES ($1, $2, $3, $4, $5, $6, $7, $8, CAST($9 AS vector), 'ready', now(), now())",
            )
            .bind(Uuid::new_v4())
            .bind(write.message_id)
            .bind(chunk.chunk_index)
            .bind(&write.model_name)
            .bind(&write.model_revision)
            .bind(model_dimensions)
            .bind(&write.source_hash)
            .bind(&write.content_version)
            .bind(vector_literal(&chunk.vector))
            .execute(&mut *tx)
            .await
            .map_err(map_db_error)?;
        }
        let completed = sqlx::query(
            "UPDATE jobs SET state = 'succeeded', lease_token = NULL, lease_expires_at = NULL,
                    completed_at = now(), updated_at = now()
             WHERE id = $1 AND lease_token = $2 AND state = 'running' AND lease_expires_at > clock_timestamp()",
        )
        .bind(write.job_id)
        .bind(write.lease_token)
        .execute(&mut *tx)
        .await
        .map_err(map_db_error)?;
        if completed.rows_affected() != 1 {
            tx.rollback().await.map_err(map_db_error)?;
            return Ok(false);
        }
        tx.commit().await.map_err(map_db_error)?;
        Ok(true)
    }

    /// Succeeds only while this principal may open the workspace.
    pub async fn workspace_access(
        &self,
        auth: &AuthContext,
        workspace_id: Uuid,
    ) -> Result<(), ArchiveError> {
        self.policy_epoch(auth, workspace_id).await.map(|_| ())
    }

    async fn policy_epoch(
        &self,
        auth: &AuthContext,
        workspace_id: Uuid,
    ) -> Result<i64, ArchiveError> {
        // A cursor must be invalidated by any authorization state that can
        // change the rows visible to this principal.  Summing membership
        // generations is insufficient: two rows can change while retaining
        // the same sum, and expiry/disable flags can change without touching
        // generation.  Hash a canonical, ordered JSON digest instead.  The
        // digest is opaque to callers; it contains no message data.
        sqlx::query_scalar::<_, i64>(
            "SELECT hashtextextended(
                 concat_ws('|',
                   p.status,
                   p.authz_epoch::text,
                   w.state,
                   w.policy_generation::text,
                   COALESCE((
                     SELECT jsonb_agg(
                                jsonb_build_array(sil.id, sil.slack_user_id, sil.verified_at)
                                ORDER BY sil.id
                            )::text
                     FROM slack_identity_links sil
                     WHERE sil.principal_id = p.id AND sil.workspace_id = w.id
                   ), '[]'),
                   COALESCE((
                     SELECT jsonb_agg(
                                jsonb_build_array(
                                    c.id,
                                    c.slack_channel_id,
                                    c.kind,
                                    c.archived,
                                    c.collected,
                                    ct.approved_scope,
                                    ct.enabled,
                                    ct.checked_at,
                                    mem.slack_user_id,
                                    mem.state,
                                    mem.checked_at,
                                    mem.fresh_until,
                                    (mem.fresh_until > clock_timestamp()),
                                    mem.generation,
                                    mem.source,
                                    su.deleted
                                )
                                ORDER BY c.id, mem.slack_user_id
                            )::text
                     FROM channels c
                     LEFT JOIN collection_targets ct
                            ON ct.workspace_id = c.workspace_id AND ct.channel_id = c.id
                     LEFT JOIN memberships mem
                            ON mem.workspace_id = c.workspace_id AND mem.channel_id = c.id
                           AND EXISTS (
                               SELECT 1
                               FROM slack_identity_links sil_mem
                               WHERE sil_mem.principal_id = p.id
                                 AND sil_mem.workspace_id = c.workspace_id
                                 AND sil_mem.slack_user_id = mem.slack_user_id
                                 AND sil_mem.verified_at IS NOT NULL
                           )
                     LEFT JOIN slack_users su
                            ON su.workspace_id = mem.workspace_id
                           AND su.slack_user_id = mem.slack_user_id
                     WHERE c.workspace_id = w.id
                   ), '[]'),
                   -- The owner's private-channel switch. NULL (skipped by concat_ws)
                   -- when no row exists, so public-only digests are unchanged. Any
                   -- flip changes the digest, so cursors across a switch go stale.
                   (SELECT pcp.enabled::text
                    FROM private_channel_policies pcp
                    WHERE pcp.workspace_id = w.id)
                 ), 0)
             FROM principals p
             JOIN workspaces w ON w.id = $1
             WHERE p.id = $2 AND p.status = 'enabled' AND w.state = 'enabled'
               AND EXISTS (
                 SELECT 1
                 FROM slack_identity_links sil
                 JOIN memberships mem ON mem.workspace_id = w.id AND mem.slack_user_id = sil.slack_user_id
                 JOIN slack_users su_member ON su_member.workspace_id = mem.workspace_id
                                            AND su_member.slack_user_id = mem.slack_user_id
                                            AND su_member.deleted = false
                 JOIN channels c ON c.id = mem.channel_id AND c.workspace_id = w.id
                                  AND c.collected AND public.channel_kind_admitted(c.workspace_id, c.kind)
                 JOIN collection_targets ct ON ct.workspace_id = w.id AND ct.channel_id = c.id AND ct.enabled
                 WHERE sil.principal_id = p.id AND sil.workspace_id = w.id
                   AND sil.verified_at IS NOT NULL
                   AND mem.state = 'active' AND mem.fresh_until > clock_timestamp()
               )",
        )
        .bind(workspace_id)
        .bind(auth.principal_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(map_db_error)?
        .ok_or(ArchiveError::NotFound)
    }

    async fn load_message_row(
        &self,
        auth: &AuthContext,
        workspace_id: Uuid,
        message_id: Uuid,
    ) -> Result<MessageRow, ArchiveError> {
        let row = sqlx::query(
            "SELECT m.id, m.workspace_id, m.channel_id, m.source_team_id, m.source_channel_id,
                    m.source_ts, m.thread_root_ts, m.author_slack_user_id, su.display_name AS author_display_name,
                    m.body_text, m.body_format, m.state, m.content_version, m.created_at
             FROM messages m
             JOIN channels c ON c.id = m.channel_id AND c.collected AND public.channel_kind_admitted(c.workspace_id, c.kind)
             JOIN workspaces w ON w.id = m.workspace_id AND w.state = 'enabled'
             LEFT JOIN slack_users su ON su.workspace_id = m.workspace_id AND su.slack_user_id = m.author_slack_user_id
             WHERE m.id = $1 AND m.workspace_id = $2 AND m.state = 'visible'
               AND EXISTS (
                 SELECT 1 FROM principals p
                 JOIN slack_identity_links sil ON sil.principal_id = p.id AND sil.workspace_id = m.workspace_id AND sil.verified_at IS NOT NULL
                 JOIN memberships mem ON mem.workspace_id = m.workspace_id AND mem.channel_id = m.channel_id AND mem.slack_user_id = sil.slack_user_id
                 JOIN slack_users smem ON smem.workspace_id = mem.workspace_id AND smem.slack_user_id = mem.slack_user_id AND smem.deleted = false
                 JOIN collection_targets ct ON ct.workspace_id = m.workspace_id AND ct.channel_id = m.channel_id AND ct.enabled
                 WHERE p.id = $3 AND p.status = 'enabled' AND mem.state = 'active' AND mem.fresh_until > now()
               )",
        )
        .bind(message_id)
        .bind(workspace_id)
        .bind(auth.principal_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(map_db_error)?
        .ok_or(ArchiveError::NotFound)?;
        Self::decode_message_row(&row)
    }

    fn decode_message_row(row: &sqlx::postgres::PgRow) -> Result<MessageRow, ArchiveError> {
        Ok(MessageRow {
            id: row.try_get("id").map_err(|_| ArchiveError::Unavailable)?,
            workspace_id: row
                .try_get("workspace_id")
                .map_err(|_| ArchiveError::Unavailable)?,
            channel_id: row
                .try_get("channel_id")
                .map_err(|_| ArchiveError::Unavailable)?,
            source_team_id: row
                .try_get("source_team_id")
                .map_err(|_| ArchiveError::Unavailable)?,
            source_channel_id: row
                .try_get("source_channel_id")
                .map_err(|_| ArchiveError::Unavailable)?,
            source_ts: row
                .try_get("source_ts")
                .map_err(|_| ArchiveError::Unavailable)?,
            thread_root_ts: row
                .try_get("thread_root_ts")
                .map_err(|_| ArchiveError::Unavailable)?,
            author_slack_user_id: row
                .try_get("author_slack_user_id")
                .map_err(|_| ArchiveError::Unavailable)?,
            author_display_name: row
                .try_get("author_display_name")
                .map_err(|_| ArchiveError::Unavailable)?,
            body_text: row
                .try_get::<Option<String>, _>("body_text")
                .map_err(|_| ArchiveError::Unavailable)?
                .unwrap_or_default(),
            body_format: row
                .try_get("body_format")
                .map_err(|_| ArchiveError::Unavailable)?,
            state: row
                .try_get("state")
                .map_err(|_| ArchiveError::Unavailable)?,
            content_version: row
                .try_get("content_version")
                .map_err(|_| ArchiveError::Unavailable)?,
        })
    }

    async fn hydrate_message(&self, row: MessageRow) -> Result<Message, ArchiveError> {
        let files = sqlx::query(
            "SELECT f.id, f.name, f.mime_type, f.size_bytes, f.state, f.unavailable_reason,
                    o.content_kind, o.content_bytes
             FROM files f JOIN message_files mf ON mf.file_id = f.id
             LEFT JOIN file_objects o ON o.workspace_id = f.workspace_id
                  AND o.object_ref = f.object_ref AND o.slack_file_id = f.slack_file_id
                  AND o.hold_reason IS NULL AND o.content_sha256 = f.checksum
                  AND o.crypto_format = f.crypto_format AND o.key_version = f.key_version
                  AND (f.size_bytes IS NULL OR o.content_bytes = f.size_bytes)
             WHERE mf.message_id = $1 ORDER BY f.id",
        )
        .bind(row.id)
        .fetch_all(&self.pool)
        .await
        .map_err(map_db_error)?
        .into_iter()
        .map(|file| {
            let state: String = file
                .try_get("state")
                .map_err(|_| ArchiveError::Unavailable)?;
            let mime_type: Option<String> = file
                .try_get("mime_type")
                .map_err(|_| ArchiveError::Unavailable)?;
            let delivery = if state == "ready" {
                stored_file_delivery(&file, mime_type.as_deref())?
            } else {
                FileDelivery::None
            };
            let unavailable_reason = if state == "failed" {
                file.try_get("unavailable_reason")
                    .map_err(|_| ArchiveError::Unavailable)?
            } else {
                None
            };
            Ok(FileMetadata {
                id: file.try_get("id").map_err(|_| ArchiveError::Unavailable)?,
                name: file
                    .try_get("name")
                    .map_err(|_| ArchiveError::Unavailable)?,
                mime_type,
                size: file
                    .try_get("size_bytes")
                    .map_err(|_| ArchiveError::Unavailable)?,
                state,
                delivery,
                unavailable_reason,
            })
        })
        .collect::<Result<Vec<_>, ArchiveError>>()?;
        let reply_root = row.thread_root_ts.as_deref().unwrap_or(&row.source_ts);
        let stored_reply_count = sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM messages
             WHERE workspace_id = $1 AND channel_id = $2 AND thread_root_ts = $3 AND state = 'visible'",
        )
        .bind(row.workspace_id)
        .bind(row.channel_id)
        .bind(reply_root)
        .fetch_one(&self.pool)
        .await
        .map_err(map_db_error)?;
        let parent_missing = match row.thread_root_ts.as_deref() {
            Some(root) => !sqlx::query_scalar::<_, bool>(
                "SELECT EXISTS (
                   SELECT 1 FROM messages
                   WHERE workspace_id = $1 AND channel_id = $2 AND source_ts = $3
                     AND thread_root_ts IS NULL AND state = 'visible'
                 )",
            )
            .bind(row.workspace_id)
            .bind(row.channel_id)
            .bind(root)
            .fetch_one(&self.pool)
            .await
            .map_err(map_db_error)?,
            None => false,
        };
        Ok(Message {
            id: row.id,
            workspace_id: row.workspace_id,
            channel_id: row.channel_id,
            source: MessageSource {
                team_id: row.source_team_id,
                channel_id: row.source_channel_id,
                ts: row.source_ts,
                thread_ts: row.thread_root_ts,
            },
            author: Author {
                slack_user_id: row.author_slack_user_id,
                display_name: row.author_display_name,
            },
            body: MessageBody {
                text: row.body_text,
                format: row.body_format,
            },
            thread: ThreadInfo {
                parent_missing,
                stored_reply_count,
            },
            files,
            unresolved_files: self.unresolved_message_files(row.id).await?,
            reactions: self.message_reactions(row.id).await?,
            state: row.state,
            content_version: row.content_version,
        })
    }

    async fn message_reactions(&self, message_id: Uuid) -> Result<Vec<Reaction>, ArchiveError> {
        // Called only by hydrate_message, after its existing message authorization.
        let stored: Option<Value> = sqlx::query_scalar(
            "SELECT r.reactions FROM message_reactions r JOIN messages m ON m.id = r.message_id
             WHERE r.message_id = $1 AND m.state = 'visible'",
        )
        .bind(message_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(map_db_error)?;
        stored.map_or(Ok(Vec::new()), |value| {
            serde_json::from_value(value).map_err(|_| ArchiveError::Unavailable)
        })
    }

    async fn unresolved_message_files(
        &self,
        message_id: Uuid,
    ) -> Result<Vec<UnresolvedFileMetadata>, ArchiveError> {
        // Called only by hydrate_message, after its existing message authorization.
        // Recheck visibility so a concurrent deletion cannot expose current names.
        // A reference whose file is linked to the message is shown as that file.
        sqlx::query(
            "SELECT u.id, u.slack_file_id, u.name, u.mime_type, u.size_bytes, u.reason,
                            u.availability
                     FROM message_unresolved_files u JOIN messages m ON m.id = u.message_id
                     WHERE u.message_id = $1 AND m.state = 'visible'
                       AND NOT EXISTS (
                           SELECT 1 FROM message_files mf JOIN files f ON f.id = mf.file_id
                           WHERE mf.message_id = u.message_id AND f.workspace_id = m.workspace_id
                             AND f.slack_file_id = u.slack_file_id)
                     ORDER BY u.attachment_index, u.id",
        )
        .bind(message_id)
        .fetch_all(&self.pool)
        .await
        .map_err(map_db_error)?
        .into_iter()
        .map(|r| {
            Ok(UnresolvedFileMetadata {
                id: r.try_get("id").map_err(|_| ArchiveError::Unavailable)?,
                slack_file_id: r
                    .try_get("slack_file_id")
                    .map_err(|_| ArchiveError::Unavailable)?,
                name: r.try_get("name").map_err(|_| ArchiveError::Unavailable)?,
                mime_type: r
                    .try_get("mime_type")
                    .map_err(|_| ArchiveError::Unavailable)?,
                size: r
                    .try_get("size_bytes")
                    .map_err(|_| ArchiveError::Unavailable)?,
                reason: unresolved_reason(
                    &r.try_get::<String, _>("reason")
                        .map_err(|_| ArchiveError::Unavailable)?,
                )?,
                availability: r
                    .try_get("availability")
                    .map_err(|_| ArchiveError::Unavailable)?,
            })
        })
        .collect()
    }
}

fn unresolved_reason(code: &str) -> Result<UnresolvedFileReason, ArchiveError> {
    match code {
        "metadata_missing" => Ok(UnresolvedFileReason::MetadataMissing),
        "tombstoned" => Ok(UnresolvedFileReason::Tombstoned),
        "deleted" => Ok(UnresolvedFileReason::Deleted),
        "access_limited" => Ok(UnresolvedFileReason::AccessLimited),
        "hidden_by_limit" => Ok(UnresolvedFileReason::HiddenByLimit),
        _ => Err(ArchiveError::Unavailable),
    }
}

fn validate_unresolved_sql_bounds(event: &IngestEvent) -> Result<(), ArchiveError> {
    if let Change::Upsert {
        unresolved_files, ..
    } = &event.change
    {
        for file in unresolved_files {
            i64::try_from(file.lineage.record_index)
                .map_err(|_| ArchiveError::InvalidInput("invalid_attachment_lineage"))?;
        }
    }
    Ok(())
}

fn validate_unresolved_audit(
    page: &IngestPage,
    metadata: &ImportPageMetadata,
) -> Result<(), ArchiveError> {
    let invalid = || ArchiveError::InvalidInput("invalid_unresolved_audit");
    let mut actual = std::collections::BTreeMap::new();
    let mut records = std::collections::BTreeSet::new();
    let held_indices: std::collections::BTreeSet<_> = metadata
        .held_records
        .iter()
        .map(|held| held.record_index)
        .collect();
    let mut record_index = 0_u64;
    for event in &page.events {
        while held_indices.contains(&record_index) {
            record_index = record_index.checked_add(1).ok_or_else(invalid)?;
        }
        if record_index >= metadata.records_seen {
            return Err(invalid());
        }
        if let Change::Upsert {
            files,
            unresolved_files,
            ..
        } = &event.change
        {
            for file in unresolved_files {
                let lineage = &file.lineage;
                if lineage.source_file_sha256 != metadata.source_file_sha256
                    || lineage.parser_revision != metadata.parser_revision
                    || lineage.attachment_index >= (files.len() + unresolved_files.len()) as u64
                    || i64::try_from(lineage.record_index).is_err()
                    || lineage.record_index != record_index
                    || metadata
                        .held_records
                        .iter()
                        .any(|held| held.record_index == lineage.record_index)
                {
                    return Err(invalid());
                }
                records.insert(lineage.record_index);
                if actual
                    .insert(
                        (lineage.record_index, lineage.attachment_index),
                        (event.event_id.as_str(), file.reason.code()),
                    )
                    .is_some()
                {
                    return Err(invalid());
                }
            }
        }
        record_index = record_index.checked_add(1).ok_or_else(invalid)?;
    }
    let mut observed = std::collections::BTreeMap::new();
    for detail in &metadata.unresolved_attachments {
        if observed
            .insert(
                (detail.record_index, detail.attachment_index),
                (detail.event_id.as_str(), detail.reason.code()),
            )
            .is_some()
        {
            return Err(invalid());
        }
    }
    if actual != observed
        || actual.len() as u64 != metadata.attachments_unresolved
        || records.len() as u64 != metadata.records_with_unresolved_attachments
        || (!actual.is_empty() && (metadata.complete || !metadata.partial))
    {
        return Err(invalid());
    }
    Ok(())
}

async fn replace_unresolved_files_tx(
    tx: &mut Transaction<'_, Postgres>,
    message_id: Uuid,
    files: &[UnresolvedFileInput],
) -> Result<(), ArchiveError> {
    sqlx::query("DELETE FROM message_unresolved_files WHERE message_id = $1")
        .bind(message_id)
        .execute(&mut **tx)
        .await
        .map_err(map_db_error)?;
    for file in files {
        sqlx::query(
            "INSERT INTO message_unresolved_files
            (id, message_id, slack_file_id, name, mime_type, size_bytes, reason,
             source_file_sha256, record_index, attachment_index, parser_revision)
            VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11)",
        )
        .bind(Uuid::new_v4())
        .bind(message_id)
        .bind(&file.slack_file_id)
        .bind(&file.name)
        .bind(&file.mime_type)
        .bind(file.size)
        .bind(file.reason.code())
        .bind(&file.lineage.source_file_sha256)
        .bind(
            i64::try_from(file.lineage.record_index)
                .map_err(|_| ArchiveError::InvalidInput("invalid_attachment_lineage"))?,
        )
        .bind(
            i64::try_from(file.lineage.attachment_index)
                .map_err(|_| ArchiveError::InvalidInput("invalid_attachment_lineage"))?,
        )
        .bind(&file.lineage.parser_revision)
        .execute(&mut **tx)
        .await
        .map_err(map_db_error)?;
    }
    Ok(())
}

fn reject_missing_conversion(
    page: &IngestPage,
    metadata: Option<&ImportPageMetadata>,
) -> Result<(), ArchiveError> {
    if page.checkpoint_key.starts_with("legacy-file-v1-")
        || page
            .events
            .iter()
            .any(|event| event.event_id.starts_with("legacy:"))
        || metadata.is_some_and(|metadata| {
            metadata.source_name.starts_with("legacy-source:")
                || metadata
                    .event_ids
                    .iter()
                    .any(|id| id.starts_with("legacy:"))
                || metadata.held_records.iter().any(|held| {
                    held.event_id
                        .as_ref()
                        .is_some_and(|id| id.starts_with("legacy:"))
                })
        })
    {
        return Err(ArchiveError::InvalidInput("conversion_metadata_required"));
    }
    Ok(())
}

fn conversion_integer(value: u64) -> Result<i64, ArchiveError> {
    i64::try_from(value).map_err(|_| ArchiveError::InvalidInput("invalid_conversion_integer"))
}

fn conversion_rows(
    conversion: &archive_core::ImportConversionMetadata,
) -> Result<Value, ArchiveError> {
    let mut rows = Vec::with_capacity(conversion.rows.len());
    for row in &conversion.rows {
        let held = conversion
            .held
            .iter()
            .find(|held| held.record_index == row.record_index);
        let origin = conversion
            .xlsx_origins
            .iter()
            .find(|origin| origin.record_index == row.record_index);
        rows.push(json!({
            "record_index": conversion_integer(row.record_index)?,
            "row_ordinal": conversion_integer(row.row_ordinal)?,
            "event_id": row.event_id,
            "normalized_record_sha256": row.normalized_record_sha256,
            "hold_reason": held.map(|held| &held.reason),
            "hold_field": held.and_then(|held| held.field.as_ref()),
            "column_index": held.and_then(|held| held.column_index).map(conversion_integer).transpose()?,
            "attachment_index": held.and_then(|held| held.attachment_index).map(conversion_integer).transpose()?,
            "sheet_index": origin.map(|origin| conversion_integer(origin.sheet_index)).transpose()?,
            "original_row": origin.map(|origin| conversion_integer(origin.original_row)).transpose()?,
        }));
    }
    Ok(Value::Array(rows))
}

async fn conversion_report_id(
    tx: &mut Transaction<'_, Postgres>,
    metadata: &ImportPageMetadata,
) -> Result<Option<Uuid>, ArchiveError> {
    sqlx::query_scalar(
        "SELECT id FROM import_page_reports
        WHERE workspace_id=$1 AND channel_id=$2 AND source_kind=$3
          AND source_file_sha256=$4 AND parser_revision=$5 FOR UPDATE",
    )
    .bind(metadata.workspace_id)
    .bind(metadata.channel_id)
    .bind(source_kind_name(&metadata.source_kind))
    .bind(&metadata.source_file_sha256)
    .bind(&metadata.parser_revision)
    .fetch_optional(&mut **tx)
    .await
    .map_err(map_db_error)
}

async fn compare_conversion_tx(
    tx: &mut Transaction<'_, Postgres>,
    id: Uuid,
    hash: &str,
    immutable: &Value,
    rows: &Value,
) -> Result<(), ArchiveError> {
    let matches = sqlx::query_scalar::<_, bool>(
        "SELECT immutable_sha256=$2 AND immutable_metadata=$3
        AND original_source_sha256=$3->>'original_source_sha256'
        AND converter_revision=$3->>'converter_revision'
        AND standard_parser_revision=$3->>'standard_parser_revision'
        AND column_map_sha256 IS NOT DISTINCT FROM $3->>'column_map_sha256'
        AND normalized_source_sha256=$3->>'normalized_source_sha256'
        FROM import_conversion_reports WHERE report_id=$1",
    )
    .bind(id)
    .bind(hash)
    .bind(immutable)
    .fetch_optional(&mut **tx)
    .await
    .map_err(map_db_error)?;
    if matches != Some(true) {
        return Err(ArchiveError::InvalidInput("conversion_lineage_conflict"));
    }
    let stored = sqlx::query_scalar::<_, Value>(
        "SELECT COALESCE(
        jsonb_agg(to_jsonb(r) - 'report_id' ORDER BY record_index), '[]'::jsonb)
        FROM import_conversion_rows r WHERE report_id=$1",
    )
    .bind(id)
    .fetch_one(&mut **tx)
    .await
    .map_err(map_db_error)?;
    if &stored != rows {
        return Err(ArchiveError::InvalidInput("conversion_lineage_conflict"));
    }
    Ok(())
}

async fn insert_conversion_tx(
    tx: &mut Transaction<'_, Postgres>,
    id: Uuid,
    hash: &str,
    immutable: &Value,
    rows: &Value,
) -> Result<(), ArchiveError> {
    sqlx::query(
        "INSERT INTO import_conversion_reports
        (report_id, immutable_sha256, original_source_sha256, converter_revision,
         standard_parser_revision, column_map_sha256, normalized_source_sha256, immutable_metadata)
        VALUES ($1,$2,$3->>'original_source_sha256',$3->>'converter_revision',
                $3->>'standard_parser_revision',$3->>'column_map_sha256',
                $3->>'normalized_source_sha256',$3)",
    )
    .bind(id)
    .bind(hash)
    .bind(immutable)
    .execute(&mut **tx)
    .await
    .map_err(map_db_error)?;
    sqlx::query(
        "INSERT INTO import_conversion_rows
        SELECT $1, r.* FROM jsonb_to_recordset($2) AS r(
            record_index bigint, row_ordinal bigint, event_id text,
            normalized_record_sha256 text, hold_reason text, hold_field text,
            column_index bigint, attachment_index bigint, sheet_index bigint, original_row bigint)",
    )
    .bind(id)
    .bind(rows)
    .execute(&mut **tx)
    .await
    .map_err(map_db_error)?;
    compare_conversion_tx(tx, id, hash, immutable, rows).await
}

async fn compare_conversion_standard_tx(
    tx: &mut Transaction<'_, Postgres>,
    id: Uuid,
    page: &IngestPage,
    metadata: &ImportPageMetadata,
) -> Result<(), ArchiveError> {
    let mut expected = serde_json::to_value(metadata).map_err(|_| ArchiveError::Internal)?;
    let object = expected.as_object_mut().ok_or(ArchiveError::Internal)?;
    for key in [
        "source_name",
        "observed_at",
        "held_records",
        "unresolved_attachments",
    ] {
        object.remove(key);
    }
    object.insert("checkpoint_key".into(), json!(page.checkpoint_key));
    object.insert("next_cursor".into(), json!(page.next_cursor));
    // The standard DTO omits these zero-valued fields in its wire format.
    object.insert(
        "records_with_unresolved_attachments".into(),
        json!(metadata.records_with_unresolved_attachments),
    );
    object.insert(
        "attachments_unresolved".into(),
        json!(metadata.attachments_unresolved),
    );
    let stored = sqlx::query_scalar::<_, Value>("SELECT to_jsonb(r) -
        ARRAY['id','source_name','observed_at','created_at'] FROM import_page_reports r WHERE id=$1")
        .bind(id).fetch_one(&mut **tx).await.map_err(map_db_error)?;
    let held = sqlx::query_scalar::<_, Value>(
        "SELECT COALESCE(
        jsonb_agg(to_jsonb(r) - 'report_id' ORDER BY record_index), '[]'::jsonb)
        FROM import_held_records r WHERE report_id=$1",
    )
    .bind(id)
    .fetch_one(&mut **tx)
    .await
    .map_err(map_db_error)?;
    let unresolved = sqlx::query_scalar::<_, Value>(
        "SELECT COALESCE(
        jsonb_agg(to_jsonb(r) - 'report_id' ORDER BY record_index, attachment_index), '[]'::jsonb)
        FROM import_unresolved_attachments r WHERE report_id=$1",
    )
    .bind(id)
    .fetch_one(&mut **tx)
    .await
    .map_err(map_db_error)?;
    if stored != expected
        || held
            != serde_json::to_value(&metadata.held_records).map_err(|_| ArchiveError::Internal)?
        || unresolved
            != serde_json::to_value(&metadata.unresolved_attachments)
                .map_err(|_| ArchiveError::Internal)?
    {
        return Err(ArchiveError::InvalidInput("conversion_lineage_conflict"));
    }
    Ok(())
}

fn validate_ingest_page_input(
    page: &IngestPage,
    metadata: Option<&ImportPageMetadata>,
) -> Result<(), ArchiveError> {
    page.validate()?;
    if page.events.len() > MAX_INGEST_EVENTS {
        return Err(ArchiveError::InvalidInput("too_many_events"));
    }
    if page.checkpoint_key.is_empty() || page.checkpoint_key.len() > MAX_CHECKPOINT_KEY_BYTES {
        return Err(ArchiveError::InvalidInput("invalid_checkpoint_key"));
    }
    for event in &page.events {
        event.validate()?;
        validate_unresolved_sql_bounds(event)?;
        if event.workspace_id != page.workspace_id || event.source.channel_id.is_empty() {
            return Err(ArchiveError::InvalidInput("source_identity"));
        }
    }
    if let Some(metadata) = metadata {
        metadata.validate()?;
        if metadata.workspace_id != page.workspace_id || metadata.channel_id != page.channel_id {
            return Err(ArchiveError::InvalidInput("import_scope_mismatch"));
        }
        if page
            .events
            .iter()
            .any(|event| event.source_kind != metadata.source_kind)
        {
            return Err(ArchiveError::InvalidInput("import_source_kind_mismatch"));
        }
        if metadata.event_ids.len() != page.events.len()
            || !metadata
                .event_ids
                .iter()
                .zip(page.events.iter())
                .all(|(metadata_id, event)| metadata_id == &event.event_id)
        {
            return Err(ArchiveError::InvalidInput("import_event_ids_mismatch"));
        }
        validate_unresolved_audit(page, metadata)?;
    }
    Ok(())
}

async fn ingest_page_tx(
    tx: &mut Transaction<'_, Postgres>,
    page: &IngestPage,
    metadata: Option<&ImportPageMetadata>,
    scope: Option<&ImportScope>,
    source_state: ImportSourcePageState,
    scope_link: Option<ImportScopeLink>,
    deletion_enforced: bool,
) -> Result<IngestReport, ArchiveError> {
    ingest_page_outcomes_tx(
        tx,
        page,
        metadata,
        scope,
        source_state,
        scope_link,
        deletion_enforced,
    )
    .await
    .map(|(report, _)| report)
}

async fn ingest_page_outcomes_tx(
    tx: &mut Transaction<'_, Postgres>,
    page: &IngestPage,
    metadata: Option<&ImportPageMetadata>,
    scope: Option<&ImportScope>,
    source_state: ImportSourcePageState,
    scope_link: Option<ImportScopeLink>,
    deletion_enforced: bool,
) -> Result<(IngestReport, Vec<ApplyOutcome>), ArchiveError> {
    // Preserve source page order.  A page boundary is defined by source
    // pagination order; sorting here could turn an edit/delete race into a
    // different state transition.  One stable channel lock serializes pages
    // without changing that source order.
    let target = ensure_ingest_target(tx, page.workspace_id, page.channel_id).await?;
    lock_channel_tx(tx, page.workspace_id, &target.slack_channel_id).await?;
    if source_state.enumeration_complete != page.next_cursor.is_none() {
        return Err(ArchiveError::InvalidInput("invalid_import_coverage"));
    }
    if let Some(cursor) = &source_state.source_cursor
        && (cursor.is_empty()
            || cursor.len() > 4_096
            || cursor.chars().any(|character| character.is_control()))
    {
        return Err(ArchiveError::InvalidInput("invalid_source_cursor"));
    }
    let scope_id = if let Some(scope) = scope {
        if scope.scope_key != page.checkpoint_key
            || (scope.request_kind != "unspecified"
                && (scope.team_id != target.slack_team_id
                    || scope.source_channel_id != target.slack_channel_id))
        {
            return Err(ArchiveError::InvalidInput("import_scope_mismatch"));
        }
        Some(ensure_import_scope_tx(tx, page, scope).await?)
    } else {
        None
    };
    if let (Some(scope_id), Some(scope_link), Some(_scope)) = (scope_id, scope_link.as_ref(), scope)
    {
        ensure_import_scope_link_tx(tx, page.workspace_id, page.channel_id, scope_id, scope_link)
            .await?;
    }
    let mut report = IngestReport::default();
    let mut outcomes = Vec::with_capacity(page.events.len());
    for event in &page.events {
        if event.source.team_id != target.slack_team_id
            || event.source.channel_id != target.slack_channel_id
        {
            return Err(ArchiveError::InvalidInput("source_identity"));
        }
        let outcome = apply_event_tx(tx, event, &target, deletion_enforced).await?;
        increment_report(&mut report, outcome);
        outcomes.push(outcome);
    }
    store_reactions_tx(
        tx,
        page.workspace_id,
        page.channel_id,
        &source_state.reactions,
    )
    .await?;
    let checkpoint_state = if page.next_cursor.is_some() {
        "active"
    } else {
        "complete"
    };
    sqlx::query(
        "INSERT INTO ingest_checkpoints
            (workspace_id, channel_id, checkpoint_key, next_cursor, committed_boundary, state, updated_at)
         VALUES ($1, $2, $3, $4, $5, $6, now())
         ON CONFLICT (workspace_id, channel_id, checkpoint_key) DO UPDATE SET
            next_cursor = EXCLUDED.next_cursor,
            committed_boundary = COALESCE(EXCLUDED.committed_boundary, ingest_checkpoints.committed_boundary),
            state = EXCLUDED.state,
            updated_at = now()",
    )
    .bind(page.workspace_id)
    .bind(page.channel_id)
    .bind(&page.checkpoint_key)
    .bind(&page.next_cursor)
    .bind(page.events.last().map(|event| event.source.ts.as_str()))
    .bind(checkpoint_state)
    .execute(&mut **tx)
    .await
    .map_err(map_db_error)?;
    if let (Some(metadata), Some(scope_id), Some(scope)) = (metadata, scope_id, scope) {
        record_import_page_tx(tx, page, metadata, scope_id, scope, &source_state, &report).await?;
    }
    Ok((report, outcomes))
}

/// Replace the stored reactions of the page's messages with what Slack showed.
/// Only rows that change are written. Slack's free plan stops showing messages
/// after 90 days, so an empty set never touches an older message.
async fn store_reactions_tx(
    tx: &mut Transaction<'_, Postgres>,
    workspace_id: Uuid,
    channel_id: Uuid,
    messages: &[MessageReactions],
) -> Result<(), ArchiveError> {
    if messages.is_empty() {
        return Ok(());
    }
    let snapshot = serde_json::to_value(messages).map_err(|_| ArchiveError::Internal)?;
    sqlx::query(
        "INSERT INTO message_reactions (message_id, reactions, source)
         SELECT m.id, v.reactions, 'slack'
         FROM jsonb_to_recordset($3) AS v(ts text, reactions jsonb)
         JOIN messages m ON m.workspace_id = $1 AND m.channel_id = $2 AND m.source_ts = v.ts
         LEFT JOIN message_reactions r ON r.message_id = m.id
         WHERE m.state <> 'deleted'
           AND (r.reactions IS DISTINCT FROM v.reactions OR r.source = 'export')
           AND (v.reactions <> '[]'::jsonb
                OR m.created_at > clock_timestamp() - interval '90 days')
         ON CONFLICT (message_id) DO UPDATE SET
            reactions = EXCLUDED.reactions, source = EXCLUDED.source,
            observed_at = clock_timestamp()",
    )
    .bind(workspace_id)
    .bind(channel_id)
    .bind(snapshot)
    .execute(&mut **tx)
    .await
    .map_err(map_db_error)?;
    Ok(())
}

async fn ensure_import_scope_tx(
    tx: &mut Transaction<'_, Postgres>,
    page: &IngestPage,
    scope: &ImportScope,
) -> Result<Uuid, ArchiveError> {
    ensure_import_scope_identity_tx(tx, page.workspace_id, page.channel_id, scope).await
}

fn thread_attempt_root(
    scope: &ImportScope,
    workspace_id: Uuid,
    channel_id: Uuid,
) -> Result<String, ArchiveError> {
    scope.validate()?;
    if workspace_id.is_nil()
        || channel_id.is_nil()
        || !["replies", SCOPE_KIND_REVISIT_REPLIES].contains(&scope.request_kind.as_str())
    {
        return Err(ArchiveError::InvalidInput("invalid_import_thread_scope"));
    }
    scope
        .root_ts
        .as_ref()
        .map(|root| root.as_str().to_owned())
        .ok_or(ArchiveError::InvalidInput("invalid_import_thread_scope"))
}

async fn ensure_import_scope_identity_tx(
    tx: &mut Transaction<'_, Postgres>,
    workspace_id: Uuid,
    channel_id: Uuid,
    scope: &ImportScope,
) -> Result<Uuid, ArchiveError> {
    let oldest = scope.oldest.as_ref().map(SlackTs::as_str);
    let oldest_micros = scope.oldest.as_ref().map(SlackTs::micros);
    let latest = scope.latest.as_ref().map(SlackTs::as_str);
    let latest_micros = scope.latest.as_ref().map(SlackTs::micros);
    let root_ts = scope.root_ts.as_ref().map(SlackTs::as_str);
    let root_ts_micros = scope.root_ts.as_ref().map(SlackTs::micros);
    let existing = sqlx::query(
        "SELECT id, team_id, source_channel_id, request_kind,
                oldest_ts_micros, latest_ts_micros, root_ts_micros
         FROM import_scopes
         WHERE workspace_id = $1 AND channel_id = $2 AND scope_key = $3
         FOR UPDATE",
    )
    .bind(workspace_id)
    .bind(channel_id)
    .bind(&scope.scope_key)
    .fetch_optional(&mut **tx)
    .await
    .map_err(map_db_error)?;
    if let Some(row) = existing {
        let matches = row
            .try_get::<String, _>("team_id")
            .map_err(|_| ArchiveError::Unavailable)?
            == scope.team_id
            && row
                .try_get::<String, _>("source_channel_id")
                .map_err(|_| ArchiveError::Unavailable)?
                == scope.source_channel_id
            && row
                .try_get::<String, _>("request_kind")
                .map_err(|_| ArchiveError::Unavailable)?
                == scope.request_kind
            && row
                .try_get::<Option<i64>, _>("oldest_ts_micros")
                .map_err(|_| ArchiveError::Unavailable)?
                == oldest_micros
            && row
                .try_get::<Option<i64>, _>("latest_ts_micros")
                .map_err(|_| ArchiveError::Unavailable)?
                == latest_micros
            && row
                .try_get::<Option<i64>, _>("root_ts_micros")
                .map_err(|_| ArchiveError::Unavailable)?
                == root_ts_micros;
        if !matches {
            return Err(ArchiveError::InvalidInput("import_scope_identity_conflict"));
        }
        let id = row.try_get("id").map_err(|_| ArchiveError::Unavailable)?;
        sqlx::query("UPDATE import_scopes SET updated_at = now() WHERE id = $1")
            .bind(id)
            .execute(&mut **tx)
            .await
            .map_err(map_db_error)?;
        return Ok(id);
    }
    let id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO import_scopes
            (id, workspace_id, channel_id, scope_key, team_id, source_channel_id,
             request_kind, oldest_ts, oldest_ts_micros, latest_ts, latest_ts_micros,
             root_ts, root_ts_micros)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13)",
    )
    .bind(id)
    .bind(workspace_id)
    .bind(channel_id)
    .bind(&scope.scope_key)
    .bind(&scope.team_id)
    .bind(&scope.source_channel_id)
    .bind(&scope.request_kind)
    .bind(oldest)
    .bind(oldest_micros)
    .bind(latest)
    .bind(latest_micros)
    .bind(root_ts)
    .bind(root_ts_micros)
    .execute(&mut **tx)
    .await
    .map_err(map_db_error)?;
    Ok(id)
}

async fn ensure_import_scope_link_tx(
    tx: &mut Transaction<'_, Postgres>,
    workspace_id: Uuid,
    channel_id: Uuid,
    child_scope_id: Uuid,
    link: &ImportScopeLink,
) -> Result<(), ArchiveError> {
    let parent_scope_id = sqlx::query_scalar::<_, Uuid>(
        "SELECT id
         FROM import_scopes
         WHERE workspace_id = $1 AND channel_id = $2 AND scope_key = $3
         FOR UPDATE",
    )
    .bind(workspace_id)
    .bind(channel_id)
    .bind(&link.parent_scope_key)
    .fetch_optional(&mut **tx)
    .await
    .map_err(map_db_error)?
    .ok_or(ArchiveError::NotFound)?;
    if parent_scope_id == child_scope_id {
        return Err(ArchiveError::InvalidInput("invalid_import_scope_link"));
    }
    sqlx::query(
        "INSERT INTO import_scope_links (parent_scope_id, child_scope_id, relation_kind)
         VALUES ($1, $2, 'parent')
         ON CONFLICT (parent_scope_id, child_scope_id) DO NOTHING",
    )
    .bind(parent_scope_id)
    .bind(child_scope_id)
    .execute(&mut **tx)
    .await
    .map_err(map_db_error)?;
    Ok(())
}

async fn record_import_page_tx(
    tx: &mut Transaction<'_, Postgres>,
    page: &IngestPage,
    metadata: &ImportPageMetadata,
    scope_id: Uuid,
    scope: &ImportScope,
    source_state: &ImportSourcePageState,
    report: &IngestReport,
) -> Result<(), ArchiveError> {
    let records_seen = i64::try_from(metadata.records_seen)
        .map_err(|_| ArchiveError::InvalidInput("invalid_import_coverage"))?;
    let events_emitted = i64::try_from(metadata.events_emitted)
        .map_err(|_| ArchiveError::InvalidInput("invalid_import_coverage"))?;
    let records_held = i64::try_from(metadata.records_held)
        .map_err(|_| ArchiveError::InvalidInput("invalid_import_coverage"))?;
    let applied = i64::try_from(report.applied)
        .map_err(|_| ArchiveError::InvalidInput("invalid_import_coverage"))?;
    let duplicate = i64::try_from(report.duplicate)
        .map_err(|_| ArchiveError::InvalidInput("invalid_import_coverage"))?;
    let stale = i64::try_from(report.stale)
        .map_err(|_| ArchiveError::InvalidInput("invalid_import_coverage"))?;
    let tombstoned = i64::try_from(report.tombstoned)
        .map_err(|_| ArchiveError::InvalidInput("invalid_import_coverage"))?;
    let uncertain = i64::try_from(report.uncertain)
        .map_err(|_| ArchiveError::InvalidInput("invalid_import_coverage"))?;
    let event_ids =
        serde_json::to_value(&metadata.event_ids).map_err(|_| ArchiveError::Internal)?;
    let held_by_reason =
        serde_json::to_value(&metadata.held_by_reason).map_err(|_| ArchiveError::Internal)?;
    let source_kind = source_kind_name(&metadata.source_kind);
    let first_source_ts = metadata
        .first_source_ts
        .as_ref()
        .map(|value| value.as_str());
    let last_source_ts = metadata.last_source_ts.as_ref().map(|value| value.as_str());
    let inserted = sqlx::query(
        "INSERT INTO import_page_reports
            (id, workspace_id, channel_id, checkpoint_key, source_kind,
             source_file_sha256, parser_revision, source_name, observed_at,
             next_cursor, first_source_ts, last_source_ts, records_seen,
             events_emitted, records_held, event_ids, held_by_reason,
              complete, partial, records_with_unresolved_attachments, attachments_unresolved)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12,
                  $13, $14, $15, $16, $17, $18, $19, $20, $21)
         ON CONFLICT (workspace_id, channel_id, source_kind,
                      source_file_sha256, parser_revision)
         DO UPDATE SET id = import_page_reports.id
          RETURNING id, records_with_unresolved_attachments, attachments_unresolved",
    )
    .bind(Uuid::new_v4())
    .bind(metadata.workspace_id)
    .bind(metadata.channel_id)
    .bind(&page.checkpoint_key)
    .bind(source_kind)
    .bind(&metadata.source_file_sha256)
    .bind(&metadata.parser_revision)
    .bind(&metadata.source_name)
    .bind(&metadata.observed_at)
    .bind(&page.next_cursor)
    .bind(first_source_ts)
    .bind(last_source_ts)
    .bind(records_seen)
    .bind(events_emitted)
    .bind(records_held)
    .bind(event_ids)
    .bind(held_by_reason)
    .bind(metadata.complete)
    .bind(metadata.partial)
    .bind(
        i64::try_from(metadata.records_with_unresolved_attachments)
            .map_err(|_| ArchiveError::InvalidInput("invalid_import_coverage"))?,
    )
    .bind(
        i64::try_from(metadata.attachments_unresolved)
            .map_err(|_| ArchiveError::InvalidInput("invalid_import_coverage"))?,
    )
    .fetch_one(&mut **tx)
    .await
    .map_err(map_db_error)?;
    let report_id: Uuid = inserted
        .try_get("id")
        .map_err(|_| ArchiveError::Unavailable)?;
    if inserted
        .try_get::<i64, _>("records_with_unresolved_attachments")
        .map_err(|_| ArchiveError::Unavailable)?
        != i64::try_from(metadata.records_with_unresolved_attachments)
            .map_err(|_| ArchiveError::InvalidInput("invalid_unresolved_audit"))?
        || inserted
            .try_get::<i64, _>("attachments_unresolved")
            .map_err(|_| ArchiveError::Unavailable)?
            != i64::try_from(metadata.attachments_unresolved)
                .map_err(|_| ArchiveError::InvalidInput("invalid_unresolved_audit"))?
    {
        return Err(ArchiveError::InvalidInput("invalid_unresolved_audit"));
    }
    for held in &metadata.held_records {
        sqlx::query(
            "INSERT INTO import_held_records (report_id, record_index, event_id, reason)
             VALUES ($1, $2, $3, $4)
             ON CONFLICT (report_id, record_index) DO NOTHING",
        )
        .bind(report_id)
        .bind(
            i64::try_from(held.record_index)
                .map_err(|_| ArchiveError::InvalidInput("invalid_import_held_record"))?,
        )
        .bind(&held.event_id)
        .bind(&held.reason)
        .execute(&mut **tx)
        .await
        .map_err(map_db_error)?;
    }

    for detail in &metadata.unresolved_attachments {
        let matches = sqlx::query_scalar::<_, bool>(
            "INSERT INTO import_unresolved_attachments
            (report_id, record_index, event_id, attachment_index, reason)
            VALUES ($1, $2, $3, $4, $5)
            ON CONFLICT (report_id, record_index, attachment_index) DO UPDATE
                SET report_id = import_unresolved_attachments.report_id
            RETURNING event_id = $3 AND reason = $5",
        )
        .bind(report_id)
        .bind(
            i64::try_from(detail.record_index)
                .map_err(|_| ArchiveError::InvalidInput("invalid_unresolved_audit"))?,
        )
        .bind(&detail.event_id)
        .bind(
            i64::try_from(detail.attachment_index)
                .map_err(|_| ArchiveError::InvalidInput("invalid_unresolved_audit"))?,
        )
        .bind(detail.reason.code())
        .fetch_one(&mut **tx)
        .await
        .map_err(map_db_error)?;
        if !matches {
            return Err(ArchiveError::InvalidInput("invalid_unresolved_audit"));
        }
    }

    let stored_details = sqlx::query_scalar::<_, i64>(
        "SELECT count(*) FROM import_unresolved_attachments WHERE report_id = $1",
    )
    .bind(report_id)
    .fetch_one(&mut **tx)
    .await
    .map_err(map_db_error)?;
    if stored_details
        != i64::try_from(metadata.attachments_unresolved)
            .map_err(|_| ArchiveError::InvalidInput("invalid_unresolved_audit"))?
    {
        return Err(ArchiveError::InvalidInput("invalid_unresolved_audit"));
    }

    let source_cursor = source_state.source_cursor.as_deref().unwrap_or("");
    sqlx::query(
        "INSERT INTO import_scope_pages
            (scope_id, report_id, source_cursor, next_cursor,
             enumeration_complete, source_limited, parser_partial,
             applied, duplicate, stale, tombstoned, uncertain)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12)
         ON CONFLICT (scope_id, report_id, source_cursor) DO UPDATE SET
            next_cursor = EXCLUDED.next_cursor,
            enumeration_complete = EXCLUDED.enumeration_complete,
            source_limited = import_scope_pages.source_limited OR EXCLUDED.source_limited,
            parser_partial = import_scope_pages.parser_partial OR EXCLUDED.parser_partial,
            applied = EXCLUDED.applied,
            duplicate = EXCLUDED.duplicate,
            stale = EXCLUDED.stale,
            tombstoned = EXCLUDED.tombstoned,
            uncertain = EXCLUDED.uncertain,
            committed_at = now()",
    )
    .bind(scope_id)
    .bind(report_id)
    .bind(source_cursor)
    .bind(&page.next_cursor)
    .bind(source_state.enumeration_complete)
    .bind(source_state.source_limited)
    .bind(metadata.partial)
    .bind(applied)
    .bind(duplicate)
    .bind(stale)
    .bind(tombstoned)
    .bind(uncertain)
    .execute(&mut **tx)
    .await
    .map_err(map_db_error)?;

    sqlx::query(
        "UPDATE import_scopes
         SET enumeration_complete = import_scopes.enumeration_complete OR $2,
             source_limited = import_scopes.source_limited OR $3,
             parser_partial = import_scopes.parser_partial OR $4,
             uncertain_count = COALESCE((
                 SELECT SUM(p.uncertain)
                 FROM import_scope_pages p
                 WHERE p.scope_id = import_scopes.id
             ), 0),
             coverage_state = CASE
                 WHEN NOT (import_scopes.enumeration_complete OR $2)
                   OR import_scopes.source_limited OR $3
                   OR import_scopes.parser_partial OR $4
                   OR COALESCE((
                       SELECT SUM(p.uncertain)
                       FROM import_scope_pages p
                       WHERE p.scope_id = import_scopes.id
                   ), 0) > 0
                   OR import_scopes.unavailable_threads > 0
                 THEN 'partial'
                 ELSE 'complete'
             END,
             updated_at = now()
         WHERE id = $1",
    )
    .bind(scope_id)
    .bind(source_state.enumeration_complete)
    .bind(source_state.source_limited)
    .bind(metadata.partial)
    .execute(&mut **tx)
    .await
    .map_err(map_db_error)?;

    if scope.request_kind == "history" {
        for event in &page.events {
            if let Change::Upsert {
                thread_ts: None, ..
            } = &event.change
            {
                // When the source page says which messages have a thread,
                // only those become roots; the rest have nothing to fetch.
                if source_state
                    .thread_parents
                    .as_ref()
                    .is_some_and(|parents| !parents.contains(event.source.ts.as_str()))
                {
                    continue;
                }
                sqlx::query(
                    "INSERT INTO import_thread_roots
                        (scope_id, root_ts, root_ts_micros)
                     VALUES ($1, $2, $3)
                     ON CONFLICT (scope_id, root_ts) DO NOTHING",
                )
                .bind(scope_id)
                .bind(event.source.ts.as_str())
                .bind(event.source.ts.micros())
                .execute(&mut **tx)
                .await
                .map_err(map_db_error)?;
            }
        }
    }

    if scope.root_ts.is_some() {
        sqlx::query(
            "UPDATE import_scope_failures
             SET resolved_at = COALESCE(resolved_at, now())
             WHERE scope_id = $1 AND resolved_at IS NULL",
        )
        .bind(scope_id)
        .execute(&mut **tx)
        .await
        .map_err(map_db_error)?;
        sqlx::query(
            "UPDATE import_scopes
             SET unavailable_threads = 0,
                 coverage_state = CASE
                     WHEN NOT enumeration_complete OR source_limited OR parser_partial
                          OR uncertain_count > 0 THEN 'partial'
                     ELSE 'complete'
                 END,
                 updated_at = now()
             WHERE id = $1",
        )
        .bind(scope_id)
        .execute(&mut **tx)
        .await
        .map_err(map_db_error)?;
    }
    Ok(())
}

async fn ensure_collector_fence_tx(
    tx: &mut Transaction<'_, Postgres>,
    target: &CollectorTarget,
    fence: CollectorFence,
) -> Result<(), ArchiveError> {
    target
        .validate()
        .map_err(|_| ArchiveError::InvalidInput("invalid_collector_target"))?;
    // Reject a fence minted for another target before the epoch comparison,
    // so an equal epoch from a different channel cannot pass this check.
    if !fence.is_bound_to(target) {
        return Err(ArchiveError::Forbidden);
    }
    let epoch = i64::try_from(fence.epoch())
        .map_err(|_| ArchiveError::InvalidInput("invalid_collector_fence"))?;
    let current = sqlx::query_scalar::<_, i64>(
        "SELECT state.fence_epoch
         FROM collector_channel_state state
         JOIN workspaces w ON w.id = state.workspace_id AND w.state = 'enabled'
         JOIN channels c ON c.workspace_id = w.id AND c.id = state.channel_id
         JOIN collection_targets ct ON ct.workspace_id = c.workspace_id AND ct.channel_id = c.id
         WHERE state.workspace_id = $1 AND state.channel_id = $2
           AND state.source_team_id = $3 AND state.source_channel_id = $4
           AND state.fence_epoch = $5
           AND w.slack_team_id = $3
           AND c.slack_channel_id = $4 AND public.channel_kind_admitted(c.workspace_id, c.kind)
           AND NOT c.archived AND c.collected
           AND ct.enabled AND ct.approved_scope = 'messages'
         FOR SHARE OF state, w, c, ct",
    )
    .bind(target.workspace_id())
    .bind(target.channel_id())
    .bind(target.team_id())
    .bind(target.slack_channel_id())
    .bind(epoch)
    .fetch_optional(&mut **tx)
    .await
    .map_err(map_db_error)?;
    if current.is_none() {
        return Err(ArchiveError::Conflict);
    }
    Ok(())
}

async fn ensure_ingest_target(
    tx: &mut Transaction<'_, Postgres>,
    workspace_id: Uuid,
    channel_id: Uuid,
) -> Result<IngestTarget, ArchiveError> {
    let row = sqlx::query(
        "SELECT w.slack_team_id, c.slack_channel_id
         FROM workspaces w
         JOIN channels c ON c.workspace_id = w.id AND c.id = $2 AND c.collected AND public.channel_kind_admitted(c.workspace_id, c.kind)
         JOIN collection_targets ct ON ct.workspace_id = w.id AND ct.channel_id = c.id AND ct.enabled
         WHERE w.id = $1 AND w.state = 'enabled'",
    )
    .bind(workspace_id)
    .bind(channel_id)
    .fetch_optional(&mut **tx)
    .await
    .map_err(map_db_error)?
    .ok_or(ArchiveError::NotFound)?;
    Ok(IngestTarget {
        slack_team_id: row
            .try_get("slack_team_id")
            .map_err(|_| ArchiveError::Unavailable)?,
        slack_channel_id: row
            .try_get("slack_channel_id")
            .map_err(|_| ArchiveError::Unavailable)?,
    })
}

async fn ensure_ingest_target_by_external(
    tx: &mut Transaction<'_, Postgres>,
    workspace_id: Uuid,
    slack_team_id: &str,
    slack_channel_id: &str,
) -> Result<IngestTarget, ArchiveError> {
    let row = sqlx::query(
        "SELECT w.slack_team_id, c.slack_channel_id
         FROM workspaces w
         JOIN channels c ON c.workspace_id = w.id AND c.slack_channel_id = $3 AND c.collected AND public.channel_kind_admitted(c.workspace_id, c.kind)
         JOIN collection_targets ct ON ct.workspace_id = w.id AND ct.channel_id = c.id AND ct.enabled
         WHERE w.id = $1 AND w.slack_team_id = $2 AND w.state = 'enabled'",
    )
    .bind(workspace_id)
    .bind(slack_team_id)
    .bind(slack_channel_id)
    .fetch_optional(&mut **tx)
    .await
    .map_err(map_db_error)?
    .ok_or(ArchiveError::NotFound)?;
    Ok(IngestTarget {
        slack_team_id: row
            .try_get("slack_team_id")
            .map_err(|_| ArchiveError::Unavailable)?,
        slack_channel_id: row
            .try_get("slack_channel_id")
            .map_err(|_| ArchiveError::Unavailable)?,
    })
}

async fn apply_event_tx(
    tx: &mut Transaction<'_, Postgres>,
    event: &IngestEvent,
    target: &IngestTarget,
    deletion_enforced: bool,
) -> Result<ApplyOutcome, ArchiveError> {
    sqlx::query(
        "SELECT pg_advisory_xact_lock(
            hashtextextended($1::text || ':' || $2 || ':' || $3, 0)
         )",
    )
    .bind(event.workspace_id)
    .bind(&target.slack_channel_id)
    .bind(event.source.ts.as_str())
    .execute(&mut **tx)
    .await
    .map_err(map_db_error)?;
    let payload =
        serde_json::to_value(event).map_err(|_| ArchiveError::InvalidInput("invalid_event"))?;
    let inbox_id = Uuid::new_v4();
    let inserted = sqlx::query_scalar::<_, Uuid>(
        "INSERT INTO event_inbox
            (id, workspace_id, event_id, source_kind, source_channel_id, source_ts, payload, state)
         VALUES ($1, $2, $3, $4, $5, $6, $7, 'received')
         ON CONFLICT (workspace_id, event_id) DO NOTHING
         RETURNING id",
    )
    .bind(inbox_id)
    .bind(event.workspace_id)
    .bind(&event.event_id)
    .bind(source_kind_name(&event.source_kind))
    .bind(&event.source.channel_id)
    .bind(event.source.ts.as_str())
    .bind(payload.clone())
    .fetch_optional(&mut **tx)
    .await
    .map_err(map_db_error)?;
    if inserted.is_none() {
        let stored = sqlx::query_scalar::<_, Value>(
            "SELECT payload FROM event_inbox WHERE workspace_id = $1 AND event_id = $2",
        )
        .bind(event.workspace_id)
        .bind(&event.event_id)
        .fetch_optional(&mut **tx)
        .await
        .map_err(map_db_error)?;
        if stored.as_ref() == Some(&payload) {
            let message_state = sqlx::query_scalar::<_, String>(
                "SELECT m.state
                 FROM messages m
                 JOIN channels c ON c.id = m.channel_id
                 WHERE m.workspace_id = $1
                   AND c.slack_channel_id = $2
                   AND m.source_ts = $3",
            )
            .bind(event.workspace_id)
            .bind(&target.slack_channel_id)
            .bind(event.source.ts.as_str())
            .fetch_optional(&mut **tx)
            .await
            .map_err(map_db_error)?;
            if message_state.as_deref() == Some("uncertain") {
                sqlx::query(
                    "UPDATE event_inbox
                     SET state = 'uncertain', outcome = 'uncertain',
                         attempts = attempts + 1, processed_at = clock_timestamp()
                     WHERE workspace_id = $1 AND event_id = $2",
                )
                .bind(event.workspace_id)
                .bind(&event.event_id)
                .execute(&mut **tx)
                .await
                .map_err(map_db_error)?;
                return Ok(ApplyOutcome::Uncertain);
            }
            sqlx::query(
                "UPDATE event_inbox
                 SET state = 'processed', outcome = 'duplicate',
                     attempts = attempts + 1, processed_at = clock_timestamp()
                 WHERE workspace_id = $1 AND event_id = $2",
            )
            .bind(event.workspace_id)
            .bind(&event.event_id)
            .execute(&mut **tx)
            .await
            .map_err(map_db_error)?;
            return Ok(ApplyOutcome::Duplicate);
        }
        let stored_was_purged = stored
            .as_ref()
            .and_then(|value| value.get("purged"))
            .and_then(Value::as_bool)
            == Some(true);
        if stored_was_purged
            && source_tombstone_exists_tx(
                tx,
                event.workspace_id,
                &target.slack_channel_id,
                event.source.ts.as_str(),
            )
            .await?
        {
            sqlx::query(
                "UPDATE event_inbox
                 SET state = 'processed', outcome = 'tombstoned', attempts = attempts + 1,
                     processed_at = clock_timestamp()
                 WHERE workspace_id = $1 AND event_id = $2",
            )
            .bind(event.workspace_id)
            .bind(&event.event_id)
            .execute(&mut **tx)
            .await
            .map_err(map_db_error)?;
            return Ok(ApplyOutcome::Tombstoned);
        }
        sqlx::query(
            "UPDATE event_inbox
             SET state = 'uncertain', outcome = 'conflicting_event_id', attempts = attempts + 1
             WHERE workspace_id = $1 AND event_id = $2",
        )
        .bind(event.workspace_id)
        .bind(&event.event_id)
        .execute(&mut **tx)
        .await
        .map_err(map_db_error)?;
        return Ok(ApplyOutcome::Uncertain);
    }

    let source_ts = event.source.ts.as_str();
    let source_version_micros = event.source_version.micros();
    let current = sqlx::query(
        "SELECT id, channel_id, source_version_micros, content_hash, state
         FROM messages
         WHERE workspace_id = $1 AND channel_id = (
             SELECT id FROM channels WHERE workspace_id = $1 AND slack_channel_id = $2
         ) AND source_ts = $3
         FOR UPDATE",
    )
    .bind(event.workspace_id)
    .bind(&target.slack_channel_id)
    .bind(source_ts)
    .fetch_optional(&mut **tx)
    .await
    .map_err(map_db_error)?;
    let current_id = current
        .as_ref()
        .map(|r| r.try_get::<Uuid, _>("id"))
        .transpose()
        .map_err(|_| ArchiveError::Unavailable)?;
    let current_channel_id = current
        .as_ref()
        .map(|r| r.try_get::<Uuid, _>("channel_id"))
        .transpose()
        .map_err(|_| ArchiveError::Unavailable)?;
    let current_version = current
        .as_ref()
        .map(|r| r.try_get::<i64, _>("source_version_micros"))
        .transpose()
        .map_err(|_| ArchiveError::Unavailable)?;
    let current_hash = current
        .as_ref()
        .map(|r| r.try_get::<Vec<u8>, _>("content_hash"))
        .transpose()
        .map_err(|_| ArchiveError::Unavailable)?;
    let current_state = current
        .as_ref()
        .map(|r| r.try_get::<String, _>("state"))
        .transpose()
        .map_err(|_| ArchiveError::Unavailable)?;

    // With deletion disabled a recorded deletion does not fence later copies:
    // whatever Slack still provides is stored.
    let tombstone_exists = deletion_enforced
        && source_tombstone_exists_tx(tx, event.workspace_id, &target.slack_channel_id, source_ts)
            .await?;

    let outcome = match &event.change {
        Change::Delete => {
            if current_version.is_some_and(|version| version > source_version_micros) {
                ApplyOutcome::Stale
            } else if !deletion_enforced {
                // Deletion is disabled: record that Slack deleted the message,
                // but blank, hide and purge nothing, and keep the raw event.
                // `blocked` keeps the record out of every purge path.
                sqlx::query(
                    "INSERT INTO deletion_tombstones
                        (workspace_id, channel_id, source_ts, deleted_version, deleted_version_micros,
                         applied_at, purge_state, purge_policy, retention_until, purge_requested_at,
                         purge_error_code)
                     SELECT $1, c.id, $3, $4, $5, clock_timestamp(), 'blocked', 'approved_retention',
                            clock_timestamp(), NULL, 'deletion_disabled'
                     FROM channels c WHERE c.workspace_id = $1 AND c.slack_channel_id = $2
                     ON CONFLICT (workspace_id, channel_id, source_ts) DO UPDATE SET
                        deleted_version = CASE WHEN EXCLUDED.deleted_version_micros > deletion_tombstones.deleted_version_micros THEN EXCLUDED.deleted_version ELSE deletion_tombstones.deleted_version END,
                        deleted_version_micros = GREATEST(EXCLUDED.deleted_version_micros, deletion_tombstones.deleted_version_micros),
                        applied_at = clock_timestamp()",
                )
                .bind(event.workspace_id)
                .bind(&target.slack_channel_id)
                .bind(source_ts)
                .bind(event.source_version.as_str())
                .bind(source_version_micros)
                .execute(&mut **tx)
                .await
                .map_err(map_db_error)?;
                ApplyOutcome::Applied
            } else {
                sqlx::query(
                    "INSERT INTO deletion_tombstones
                        (workspace_id, channel_id, source_ts, deleted_version, deleted_version_micros,
                         applied_at, purge_state, purge_policy, retention_until, purge_requested_at)
                     SELECT $1, c.id, $3, $4, $5, clock_timestamp(), 'pending', $6,
                            clock_timestamp() + ($7::double precision * interval '1 second'), clock_timestamp()
                     FROM channels c WHERE c.workspace_id = $1 AND c.slack_channel_id = $2
                     ON CONFLICT (workspace_id, channel_id, source_ts) DO UPDATE SET
                        deleted_version = CASE WHEN EXCLUDED.deleted_version_micros > deletion_tombstones.deleted_version_micros THEN EXCLUDED.deleted_version ELSE deletion_tombstones.deleted_version END,
                        deleted_version_micros = GREATEST(EXCLUDED.deleted_version_micros, deletion_tombstones.deleted_version_micros),
                        applied_at = clock_timestamp(),
                        purge_state = CASE WHEN EXCLUDED.deleted_version_micros > deletion_tombstones.deleted_version_micros THEN 'pending' ELSE deletion_tombstones.purge_state END,
                        purge_policy = CASE WHEN EXCLUDED.deleted_version_micros > deletion_tombstones.deleted_version_micros THEN EXCLUDED.purge_policy ELSE deletion_tombstones.purge_policy END,
                        retention_until = CASE WHEN EXCLUDED.deleted_version_micros > deletion_tombstones.deleted_version_micros THEN EXCLUDED.retention_until ELSE deletion_tombstones.retention_until END,
                        purge_requested_at = CASE WHEN EXCLUDED.deleted_version_micros > deletion_tombstones.deleted_version_micros THEN EXCLUDED.purge_requested_at ELSE deletion_tombstones.purge_requested_at END,
                        purged_at = CASE WHEN EXCLUDED.deleted_version_micros > deletion_tombstones.deleted_version_micros THEN NULL ELSE deletion_tombstones.purged_at END,
                        purge_error_code = CASE WHEN EXCLUDED.deleted_version_micros > deletion_tombstones.deleted_version_micros THEN NULL ELSE deletion_tombstones.purge_error_code END",
                )
                .bind(event.workspace_id)
                .bind(&target.slack_channel_id)
                .bind(source_ts)
                .bind(event.source_version.as_str())
                .bind(source_version_micros)
                .bind(D0_PURGE_POLICY)
                .bind(D0_RETENTION_SECONDS)
                .execute(&mut **tx)
                .await
                .map_err(map_db_error)?;
                if let Some(message_id) = current_id {
                    replace_unresolved_files_tx(tx, message_id, &[]).await?;
                    sqlx::query("DELETE FROM message_reactions WHERE message_id = $1")
                        .bind(message_id)
                        .execute(&mut **tx)
                        .await
                        .map_err(map_db_error)?;
                    sqlx::query(
                        "UPDATE messages SET state = 'deleted', body_text = NULL, updated_at = now()
                         WHERE id = $1",
                    )
                    .bind(message_id)
                    .execute(&mut **tx)
                    .await
                    .map_err(map_db_error)?;
                    sqlx::query("UPDATE embeddings SET state = 'deleted', updated_at = now() WHERE message_id = $1")
                        .bind(message_id)
                        .execute(&mut **tx)
                        .await
                        .map_err(map_db_error)?;
                    enqueue_job_tx(
                        tx,
                        "purge_message",
                        &format!("purge:{message_id}:{source_version_micros}"),
                        Some(event.workspace_id),
                        current_channel_id,
                        Some(message_id),
                        json!({
                            "message_id": message_id,
                            "source_channel_id": target.slack_channel_id.as_str(),
                            "source_ts": source_ts,
                            "deleted_version": event.source_version.as_str(),
                        }),
                    )
                    .await?;
                } else {
                    // A delete can arrive before the first upsert.  The
                    // tombstone is already sufficient to fence later
                    // imports, so complete its durable purge state and scrub
                    // this delete event's raw payload immediately.
                    sqlx::query(
                        "UPDATE deletion_tombstones
                         SET purge_state = 'completed', purged_at = clock_timestamp(),
                             purge_error_code = NULL
                         WHERE workspace_id = $1
                           AND channel_id = (
                               SELECT id FROM channels
                               WHERE workspace_id = $1 AND slack_channel_id = $2
                           )
                           AND source_ts = $3",
                    )
                    .bind(event.workspace_id)
                    .bind(&target.slack_channel_id)
                    .bind(source_ts)
                    .execute(&mut **tx)
                    .await
                    .map_err(map_db_error)?;
                    purge_inbox_payload_tx(tx, inbox_id).await?;
                }
                ApplyOutcome::Applied
            }
        }
        Change::Upsert {
            text,
            author_id,
            thread_ts,
            subtype,
            files,
            unresolved_files,
        } => {
            // Slack may represent a top-level message with `thread_ts == ts`.
            // Persist the canonical root form (`NULL`) so timeline reads and
            // thread-root checks treat that message as its own parent.
            let normalized_thread_ts = thread_ts
                .as_ref()
                .filter(|candidate| candidate.as_str() != source_ts);
            let hash = content_hash(
                text,
                author_id,
                normalized_thread_ts,
                subtype.as_deref(),
                files,
                unresolved_files,
            )?;
            if tombstone_exists {
                ApplyOutcome::Tombstoned
            } else if subtype.as_deref() == Some(DELETED_PARENT_SUBTYPE)
                && let Some(message_id) = current_id
                && current_hash.as_deref() != Some(hash.as_slice())
            {
                // Slack replaced a thread parent the archive already holds
                // with its deleted-parent placeholder.  The placeholder never
                // replaces the stored message, whatever its version; it is
                // kept beside it instead.
                keep_observed_variant_tx(
                    tx,
                    message_id,
                    &event.source_version,
                    source_version_micros,
                    text,
                    &hash,
                )
                .await?;
                ApplyOutcome::Duplicate
            } else if current_version.is_some_and(|version| version > source_version_micros) {
                ApplyOutcome::Stale
            } else if current_version == Some(source_version_micros) {
                // A collector read carries the attachment metadata Slack
                // reports now.  An import carries what an export held, so it
                // never replaces stored metadata.
                let adopts_metadata =
                    !deletion_enforced && event.source_kind != archive_core::SourceKind::Import;
                if current_hash.as_deref() == Some(hash.as_slice()) {
                    if current_state.as_deref() == Some("uncertain") {
                        ApplyOutcome::Uncertain
                    } else {
                        // Metadata that changed and came back reads like the
                        // stored copy.
                        if adopts_metadata
                            && current_state.as_deref() == Some("visible")
                            && let Some(message_id) = current_id
                        {
                            adopt_file_metadata_tx(tx, message_id, files).await?;
                        }
                        ApplyOutcome::Duplicate
                    }
                } else if !deletion_enforced
                    && current_state.as_deref() == Some("visible")
                    && let Some(message_id) = current_id
                    && same_version_differs_only_in_attachments_tx(
                        tx,
                        message_id,
                        text,
                        author_id,
                        normalized_thread_ts.map(SlackTs::as_str),
                        subtype.as_deref(),
                        files,
                        unresolved_files,
                        adopts_metadata,
                    )
                    .await?
                {
                    // Slack keeps the version when a file of the message is
                    // deleted, or its content replaced, later.  That is not a
                    // conflicting copy: the stored body and attachments stay,
                    // the new shape is kept beside them, and a collector read
                    // updates the metadata of the linked files.
                    keep_observed_variant_tx(
                        tx,
                        message_id,
                        &event.source_version,
                        source_version_micros,
                        text,
                        &hash,
                    )
                    .await?;
                    if adopts_metadata {
                        adopt_file_metadata_tx(tx, message_id, files).await?;
                    }
                    ApplyOutcome::Duplicate
                } else {
                    if let Some(message_id) = current_id {
                        if deletion_enforced {
                            replace_unresolved_files_tx(tx, message_id, &[]).await?;
                            sqlx::query(
                                "UPDATE messages SET state = 'uncertain', body_text = NULL, updated_at = now()
                                 WHERE id = $1",
                            )
                            .bind(message_id)
                            .execute(&mut **tx)
                            .await
                            .map_err(map_db_error)?;
                        } else {
                            // Deletion is disabled: the stored body, state and
                            // attachment records stay as they are, and the
                            // conflicting copy is kept beside them for review.
                            keep_observed_variant_tx(
                                tx,
                                message_id,
                                &event.source_version,
                                source_version_micros,
                                text,
                                &hash,
                            )
                            .await?;
                        }
                        enqueue_job_tx(
                            tx,
                            "reconcile_message",
                            &format!("reconcile:{message_id}:{source_version_micros}"),
                            Some(event.workspace_id),
                            current_channel_id,
                            Some(message_id),
                            json!({"message_id": message_id, "source_version": event.source_version.as_str()}),
                        )
                        .await?;
                    }
                    ApplyOutcome::Uncertain
                }
            } else {
                let channel_id = sqlx::query_scalar::<_, Uuid>(
                    "SELECT id FROM channels WHERE workspace_id = $1 AND slack_channel_id = $2",
                )
                .bind(event.workspace_id)
                .bind(&target.slack_channel_id)
                .fetch_one(&mut **tx)
                .await
                .map_err(map_db_error)?;
                let message_id = current_id.unwrap_or_else(Uuid::new_v4);
                let created_at = timestamp_datetime(&event.source.ts)?;
                if let Some(existing_id) = current_id {
                    sqlx::query(
                        "INSERT INTO message_revisions
                            (id, message_id, content_version, source_version_micros, body_text, content_hash)
                         SELECT $1, id, content_version, source_version_micros, body_text, content_hash
                         FROM messages WHERE id = $2",
                    )
                    .bind(Uuid::new_v4())
                    .bind(existing_id)
                    .execute(&mut **tx)
                    .await
                    .map_err(map_db_error)?;
                    sqlx::query(
                        "UPDATE messages SET source_team_id = $2, source_channel_id = $3, source_ts = $4,
                                source_ts_micros = $5, thread_root_ts = $6, author_slack_user_id = $7,
                                body_text = $8, body_format = 'slack_mrkdwn', subtype = $9,
                                state = 'visible', content_version = $10, source_version_micros = $11,
                                content_hash = $12, created_at = $13, updated_at = now()
                         WHERE id = $1",
                    )
                    .bind(existing_id)
                    .bind(&target.slack_team_id)
                    .bind(&target.slack_channel_id)
                    .bind(source_ts)
                    .bind(event.source.ts.micros())
                    .bind(normalized_thread_ts.map(SlackTs::as_str))
                    .bind(author_id)
                    .bind(text)
                    .bind(subtype)
                    .bind(event.source_version.as_str())
                    .bind(source_version_micros)
                    .bind(&hash)
                    .bind(created_at)
                    .execute(&mut **tx)
                    .await
                    .map_err(map_db_error)?;
                } else {
                    sqlx::query(
                        "INSERT INTO messages
                            (id, workspace_id, channel_id, source_team_id, source_channel_id, source_ts,
                             source_ts_micros, thread_root_ts, author_slack_user_id, body_text, body_format,
                             subtype, state, content_version, source_version_micros, content_hash, created_at)
                         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, 'slack_mrkdwn', $11, 'visible', $12, $13, $14, $15)",
                    )
                    .bind(message_id)
                    .bind(event.workspace_id)
                    .bind(channel_id)
                    .bind(&target.slack_team_id)
                    .bind(&target.slack_channel_id)
                    .bind(source_ts)
                    .bind(event.source.ts.micros())
                    .bind(normalized_thread_ts.map(SlackTs::as_str))
                    .bind(author_id)
                    .bind(text)
                    .bind(subtype)
                    .bind(event.source_version.as_str())
                    .bind(source_version_micros)
                    .bind(&hash)
                    .bind(created_at)
                    .execute(&mut **tx)
                    .await
                    .map_err(map_db_error)?;
                }
                sqlx::query("UPDATE embeddings SET state = 'stale', updated_at = now() WHERE message_id = $1")
                    .bind(message_id)
                    .execute(&mut **tx)
                    .await
                    .map_err(map_db_error)?;
                let retained: Vec<String> = files
                    .iter()
                    .map(|file| file.slack_file_id.clone())
                    .collect();
                replace_message_files_tx(tx, message_id, &retained, deletion_enforced).await?;
                if !deletion_enforced {
                    move_detached_links_tx(
                        tx,
                        message_id,
                        source_version_micros,
                        files,
                        unresolved_files,
                    )
                    .await?;
                }
                let unlinked =
                    unlinked_unresolved_files_tx(tx, message_id, unresolved_files).await?;
                replace_unresolved_files_tx(tx, message_id, &unlinked).await?;
                enqueue_job_tx(
                    tx,
                    "embedding",
                    &format!("embedding:{message_id}:{}", event.source_version.as_str()),
                    Some(event.workspace_id),
                    Some(channel_id),
                    Some(message_id),
                    json!({"message_id": message_id, "content_version": event.source_version.as_str()}),
                )
                .await?;
                for file in files {
                    let file_id =
                        upsert_file_tx(tx, event.workspace_id, message_id, file, deletion_enforced)
                            .await?;
                    enqueue_file_download_job_tx(
                        tx,
                        file_id,
                        event.workspace_id,
                        channel_id,
                        message_id,
                    )
                    .await?;
                }
                ApplyOutcome::Applied
            }
        }
    };
    if matches!(outcome, ApplyOutcome::Tombstoned) {
        // A late import must not leave a new raw payload behind after the
        // source has been purged.  Keep the event identity for deduplication,
        // but replace its body-bearing payload with a fixed marker.
        purge_inbox_payload_tx(tx, inbox_id).await?;
    }
    let (state, outcome_name) = match outcome {
        ApplyOutcome::Applied => ("processed", "applied"),
        ApplyOutcome::Duplicate => ("processed", "duplicate"),
        ApplyOutcome::Stale => ("processed", "stale"),
        ApplyOutcome::Tombstoned => ("processed", "tombstoned"),
        ApplyOutcome::Uncertain => ("uncertain", "uncertain"),
    };
    sqlx::query(
        "UPDATE event_inbox SET state = $2, outcome = $3, attempts = attempts + 1, processed_at = now()
         WHERE id = $1",
    )
    .bind(inbox_id)
    .bind(state)
    .bind(outcome_name)
    .execute(&mut **tx)
    .await
    .map_err(map_db_error)?;
    Ok(outcome)
}

pub(crate) async fn lock_channel_tx(
    tx: &mut Transaction<'_, Postgres>,
    workspace_id: Uuid,
    slack_channel_id: &str,
) -> Result<(), ArchiveError> {
    sqlx::query(
        "SELECT pg_advisory_xact_lock(
            hashtextextended('channel:' || $1::text || ':' || $2, 0)
         )",
    )
    .bind(workspace_id)
    .bind(slack_channel_id)
    .execute(&mut **tx)
    .await
    .map_err(map_db_error)?;
    Ok(())
}

pub(crate) async fn lock_source_key_tx(
    tx: &mut Transaction<'_, Postgres>,
    workspace_id: Uuid,
    slack_channel_id: &str,
    source_ts: &str,
) -> Result<(), ArchiveError> {
    sqlx::query(
        "SELECT pg_advisory_xact_lock(
            hashtextextended($1::text || ':' || $2 || ':' || $3, 0)
         )",
    )
    .bind(workspace_id)
    .bind(slack_channel_id)
    .bind(source_ts)
    .execute(&mut **tx)
    .await
    .map_err(map_db_error)?;
    Ok(())
}

async fn source_tombstone_exists_tx(
    tx: &mut Transaction<'_, Postgres>,
    workspace_id: Uuid,
    slack_channel_id: &str,
    source_ts: &str,
) -> Result<bool, ArchiveError> {
    sqlx::query_scalar::<_, bool>(
        "SELECT EXISTS (
           SELECT 1 FROM deletion_tombstones t
           JOIN channels c ON c.id = t.channel_id
           WHERE t.workspace_id = $1 AND c.slack_channel_id = $2 AND t.source_ts = $3
         )",
    )
    .bind(workspace_id)
    .bind(slack_channel_id)
    .bind(source_ts)
    .fetch_one(&mut **tx)
    .await
    .map_err(map_db_error)
}

async fn purge_inbox_payload_tx(
    tx: &mut Transaction<'_, Postgres>,
    inbox_id: Uuid,
) -> Result<(), ArchiveError> {
    sqlx::query(
        "UPDATE event_inbox
         SET payload = jsonb_build_object('purged', true),
             payload_purged_at = COALESCE(payload_purged_at, clock_timestamp())
         WHERE id = $1",
    )
    .bind(inbox_id)
    .execute(&mut **tx)
    .await
    .map_err(map_db_error)?;
    Ok(())
}

async fn block_running_job_tx(
    tx: &mut Transaction<'_, Postgres>,
    job_id: Uuid,
    lease_token: Uuid,
    error_code: &str,
) -> Result<bool, ArchiveError> {
    validate_job_error_code(error_code)?;
    let changed = sqlx::query(
        "UPDATE jobs SET state = 'blocked', error_code = $3,
                lease_token = NULL, lease_expires_at = NULL,
                updated_at = clock_timestamp()
         WHERE id = $1 AND lease_token = $2 AND state = 'running'
           AND lease_expires_at > clock_timestamp()",
    )
    .bind(job_id)
    .bind(lease_token)
    .bind(error_code)
    .execute(&mut **tx)
    .await
    .map_err(map_db_error)?;
    Ok(changed.rows_affected() == 1)
}

async fn cancel_running_job_tx(
    tx: &mut Transaction<'_, Postgres>,
    job_id: Uuid,
    lease_token: Uuid,
    error_code: &str,
) -> Result<bool, ArchiveError> {
    validate_job_error_code(error_code)?;
    let changed = sqlx::query(
        "UPDATE jobs SET state = 'cancelled', error_code = $3,
                lease_token = NULL, lease_expires_at = NULL,
                completed_at = clock_timestamp(), updated_at = clock_timestamp()
         WHERE id = $1 AND lease_token = $2 AND state = 'running'
           AND lease_expires_at > clock_timestamp()",
    )
    .bind(job_id)
    .bind(lease_token)
    .bind(error_code)
    .execute(&mut **tx)
    .await
    .map_err(map_db_error)?;
    Ok(changed.rows_affected() == 1)
}

fn validate_job_error_code(error_code: &str) -> Result<(), ArchiveError> {
    if error_code.is_empty()
        || error_code.len() > 128
        || error_code
            .chars()
            .any(|character| character == '\0' || character.is_control())
    {
        return Err(ArchiveError::InvalidInput("invalid_job_error"));
    }
    Ok(())
}

pub(crate) fn validate_canonical_object_ref(object_ref: &str) -> Result<(), ArchiveError> {
    let parsed = Uuid::parse_str(object_ref).map_err(|_| ArchiveError::Unavailable)?;
    if parsed.to_string() != object_ref {
        return Err(ArchiveError::Unavailable);
    }
    Ok(())
}

fn rejected_purge_result(message_id: Uuid) -> PurgeResult {
    PurgeResult {
        message_id,
        status: PurgeStatus::Rejected,
        revisions_removed: 0,
        embeddings_removed: 0,
        event_payloads_purged: 0,
        file_links_removed: 0,
        files_removed: 0,
        jobs_cancelled: 0,
    }
}

async fn retire_file_object_tx(
    tx: &mut Transaction<'_, Postgres>,
    file_id: Uuid,
    object_ref: &str,
) -> Result<(), ArchiveError> {
    if object_ref.is_empty() {
        return Err(ArchiveError::Unavailable);
    }
    validate_canonical_object_ref(object_ref)?;
    // Keep the immutable first-owner allocation and permanent workspace
    // retirement fence before adding the short-lived deletion work item.
    // Both writes are in the caller's transaction, so a rollback cannot leave
    // an incomplete fence.
    sqlx::query(
        "INSERT INTO file_object_uuid_allocations
             (workspace_id, object_ref, owner_file_id)
         SELECT workspace_id, $2, id FROM files WHERE id = $1
         ON CONFLICT (workspace_id, object_ref) DO NOTHING",
    )
    .bind(file_id)
    .bind(object_ref)
    .execute(&mut **tx)
    .await
    .map_err(map_db_error)?;
    let owner_file_id = sqlx::query_scalar::<_, Uuid>(
        "SELECT owner_file_id FROM file_object_uuid_allocations
         WHERE workspace_id = (SELECT workspace_id FROM files WHERE id = $1)
           AND object_ref = $2",
    )
    .bind(file_id)
    .bind(object_ref)
    .fetch_optional(&mut **tx)
    .await
    .map_err(map_db_error)?;
    if owner_file_id != Some(file_id) {
        return Err(ArchiveError::Unavailable);
    }
    sqlx::query(
        "INSERT INTO file_object_uuid_registry (workspace_id, object_ref)
         SELECT workspace_id, $2 FROM files WHERE id = $1
         ON CONFLICT (workspace_id, object_ref) DO NOTHING",
    )
    .bind(file_id)
    .bind(object_ref)
    .execute(&mut **tx)
    .await
    .map_err(map_db_error)?;
    sqlx::query(
        "INSERT INTO file_object_retirements (id, file_id, object_ref)
         VALUES ($1, $2, $3)
         ON CONFLICT (file_id, object_ref) DO NOTHING",
    )
    .bind(Uuid::new_v4())
    .bind(file_id)
    .bind(object_ref)
    .execute(&mut **tx)
    .await
    .map_err(map_db_error)?;
    Ok(())
}

async fn has_pending_file_object_retirement_tx(
    tx: &mut Transaction<'_, Postgres>,
    file_id: Uuid,
) -> Result<bool, ArchiveError> {
    sqlx::query_scalar::<_, bool>(
        "SELECT EXISTS (
             SELECT 1 FROM file_object_retirements
             WHERE file_id = $1 AND state = 'pending'
         )",
    )
    .bind(file_id)
    .fetch_one(&mut **tx)
    .await
    .map_err(map_db_error)
}

async fn cancel_file_download_jobs_tx(
    tx: &mut Transaction<'_, Postgres>,
    file_id: Uuid,
) -> Result<(), ArchiveError> {
    sqlx::query(
        "UPDATE jobs
         SET state = 'cancelled', error_code = 'file_source_obsolete',
             lease_token = NULL, lease_expires_at = NULL,
             completed_at = clock_timestamp(), updated_at = clock_timestamp()
         WHERE job_type = 'file_download'
           AND payload->>'file_id' = $1
           AND state IN ('queued', 'running', 'retry_wait')",
    )
    .bind(file_id.to_string())
    .execute(&mut **tx)
    .await
    .map_err(map_db_error)?;
    Ok(())
}

/// Keep a copy of a message's content that the archive did not adopt (a
/// same-version conflict while deletion is disabled, or a deleted-parent
/// placeholder over a stored message), so nothing a source provided is lost.
/// Idempotent per (message, version, content).
async fn keep_observed_variant_tx(
    tx: &mut Transaction<'_, Postgres>,
    message_id: Uuid,
    content_version: &SlackTs,
    source_version_micros: i64,
    body_text: &str,
    content_hash: &[u8],
) -> Result<(), ArchiveError> {
    sqlx::query(
        "INSERT INTO message_revisions
            (id, message_id, content_version, source_version_micros, body_text, content_hash)
         VALUES ($1, $2, $3, $4, $5, $6)
         ON CONFLICT (message_id, content_version, content_hash) DO NOTHING",
    )
    .bind(Uuid::new_v4())
    .bind(message_id)
    .bind(content_version.as_str())
    .bind(source_version_micros)
    .bind(body_text)
    .bind(content_hash)
    .execute(&mut **tx)
    .await
    .map_err(map_db_error)?;
    Ok(())
}

/// Take the name, MIME type and size a re-read of the same version reports for
/// the attachments linked to a message.  Only this metadata changes: the stored
/// object and the file's state stay, so nothing is retired.  A value the read
/// does not carry keeps the stored one.
async fn adopt_file_metadata_tx(
    tx: &mut Transaction<'_, Postgres>,
    message_id: Uuid,
    files: &[FileInput],
) -> Result<(), ArchiveError> {
    for file in files {
        sqlx::query(
            "UPDATE files f
             SET name = $3, mime_type = COALESCE($4, f.mime_type),
                 size_bytes = COALESCE($5, f.size_bytes), updated_at = clock_timestamp()
             FROM message_files mf
             WHERE mf.message_id = $1 AND f.id = mf.file_id AND f.slack_file_id = $2
               AND (f.name, f.mime_type, f.size_bytes)
                   IS DISTINCT FROM ($3, COALESCE($4, f.mime_type), COALESCE($5, f.size_bytes))",
        )
        .bind(message_id)
        .bind(&file.slack_file_id)
        .bind(&file.name)
        .bind(&file.mime_type)
        .bind(file.size)
        .execute(&mut **tx)
        .await
        .map_err(map_db_error)?;
    }
    Ok(())
}

/// The unresolved attachments to show beside a message: those whose file is
/// not already linked to it.  A linked file stays shown as stored.
async fn unlinked_unresolved_files_tx(
    tx: &mut Transaction<'_, Postgres>,
    message_id: Uuid,
    unresolved_files: &[UnresolvedFileInput],
) -> Result<Vec<UnresolvedFileInput>, ArchiveError> {
    if unresolved_files.is_empty() {
        return Ok(Vec::new());
    }
    let linked: Vec<String> = sqlx::query_scalar(
        "SELECT f.slack_file_id FROM message_files mf JOIN files f ON f.id = mf.file_id
         WHERE mf.message_id = $1",
    )
    .bind(message_id)
    .fetch_all(&mut **tx)
    .await
    .map_err(map_db_error)?;
    Ok(unresolved_files
        .iter()
        .filter(|file| !linked.contains(&file.slack_file_id))
        .cloned()
        .collect())
}

/// With deletion disabled, a newer version of a message moves the links of
/// the attachments it no longer lists to `message_detached_files`, which the
/// Web and search do not read.  A file it lists again, served or not, moves
/// back.  Every attachment ever stored for a message stays linked in one of
/// the two tables.
async fn move_detached_links_tx(
    tx: &mut Transaction<'_, Postgres>,
    message_id: Uuid,
    version_micros: i64,
    files: &[FileInput],
    unresolved_files: &[UnresolvedFileInput],
) -> Result<(), ArchiveError> {
    let listed: Vec<&str> = files
        .iter()
        .map(|file| file.slack_file_id.as_str())
        .chain(
            unresolved_files
                .iter()
                .map(|file| file.slack_file_id.as_str()),
        )
        .collect();
    sqlx::query(
        "WITH removed AS (
             DELETE FROM message_files mf USING files f
             WHERE mf.message_id = $1 AND f.id = mf.file_id
               AND NOT (f.slack_file_id = ANY($2))
             RETURNING mf.message_id, mf.file_id
         )
         INSERT INTO message_detached_files (message_id, file_id, detached_version_micros)
         SELECT message_id, file_id, $3 FROM removed
         ON CONFLICT (message_id, file_id) DO UPDATE
             SET detached_version_micros = EXCLUDED.detached_version_micros,
                 detached_at = clock_timestamp()",
    )
    .bind(message_id)
    .bind(&listed)
    .bind(version_micros)
    .execute(&mut **tx)
    .await
    .map_err(map_db_error)?;
    sqlx::query(
        "WITH restored AS (
             DELETE FROM message_detached_files d USING files f
             WHERE d.message_id = $1 AND f.id = d.file_id AND f.slack_file_id = ANY($2)
             RETURNING d.message_id, d.file_id
         )
         INSERT INTO message_files (message_id, file_id)
         SELECT message_id, file_id FROM restored
         ON CONFLICT DO NOTHING",
    )
    .bind(message_id)
    .bind(&listed)
    .execute(&mut **tx)
    .await
    .map_err(map_db_error)?;
    Ok(())
}

/// Detach the attachments an edit no longer references.  Files the new version
/// still references keep their link, download job and stored object, and
/// `upsert_file_tx` applies their new metadata.  For the others, unreferenced D0
/// metadata is removed immediately when no external object exists; shared
/// files stay available to their other messages.  An external object is moved
/// to the durable retirement table before the current file metadata is reset;
/// this prevents a same-ID reattachment from overwriting the old deletion
/// request.  With deletion disabled nothing happens here: see
/// `move_detached_links_tx`.
async fn replace_message_files_tx(
    tx: &mut Transaction<'_, Postgres>,
    message_id: Uuid,
    retained: &[String],
    deletion_enforced: bool,
) -> Result<(), ArchiveError> {
    if !deletion_enforced {
        return Ok(());
    }
    let rows = sqlx::query(
        "SELECT f.id, f.object_ref
         FROM files f JOIN message_files mf ON mf.file_id = f.id
         WHERE mf.message_id = $1 AND f.slack_file_id <> ALL($2)
         FOR UPDATE OF f",
    )
    .bind(message_id)
    .bind(retained)
    .fetch_all(&mut **tx)
    .await
    .map_err(map_db_error)?;
    let removed = rows
        .iter()
        .map(|row| row.try_get("id").map_err(|_| ArchiveError::Unavailable))
        .collect::<Result<Vec<Uuid>, _>>()?;
    sqlx::query("DELETE FROM message_files WHERE message_id = $1 AND file_id = ANY($2)")
        .bind(message_id)
        .bind(&removed)
        .execute(&mut **tx)
        .await
        .map_err(map_db_error)?;
    for row in rows {
        let file_id: Uuid = row.try_get("id").map_err(|_| ArchiveError::Unavailable)?;
        let object_ref: Option<String> = row
            .try_get("object_ref")
            .map_err(|_| ArchiveError::Unavailable)?;
        let shared = sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS (SELECT 1 FROM message_files WHERE file_id = $1)
                 OR EXISTS (SELECT 1 FROM message_detached_files WHERE file_id = $1)",
        )
        .bind(file_id)
        .fetch_one(&mut **tx)
        .await
        .map_err(map_db_error)?;
        if !shared {
            cancel_file_download_jobs_tx(tx, file_id).await?;
            if let Some(object_ref) = object_ref.as_deref().filter(|value| !value.is_empty()) {
                retire_file_object_tx(tx, file_id, object_ref).await?;
                sqlx::query(
                    "UPDATE files
                     SET name = '[purged]', mime_type = NULL, size_bytes = NULL,
                         object_ref = NULL, checksum = NULL, crypto_format = NULL,
                         key_version = NULL, state = 'purged', updated_at = clock_timestamp()
                     WHERE id = $1",
                )
                .bind(file_id)
                .execute(&mut **tx)
                .await
                .map_err(map_db_error)?;
            } else if has_pending_file_object_retirement_tx(tx, file_id).await? {
                sqlx::query(
                    "UPDATE files SET state = 'purged', updated_at = clock_timestamp()
                     WHERE id = $1",
                )
                .bind(file_id)
                .execute(&mut **tx)
                .await
                .map_err(map_db_error)?;
            } else {
                sqlx::query("DELETE FROM files WHERE id = $1")
                    .bind(file_id)
                    .execute(&mut **tx)
                    .await
                    .map_err(map_db_error)?;
            }
        } else {
            // If a shared file is still downloading, the old job may be bound
            // to the message whose edit just removed its link.  Rebind one
            // remaining message after cancelling that stale lease.
            let state = sqlx::query_scalar::<_, String>("SELECT state FROM files WHERE id = $1")
                .bind(file_id)
                .fetch_one(&mut **tx)
                .await
                .map_err(map_db_error)?;
            if state != "ready" {
                cancel_file_download_jobs_tx(tx, file_id).await?;
                if let Some(remaining) = sqlx::query(
                    "SELECT m.id, m.workspace_id, m.channel_id
                     FROM message_files mf
                     JOIN messages m ON m.id = mf.message_id
                     WHERE mf.file_id = $1 AND m.state = 'visible'
                     ORDER BY m.id
                     LIMIT 1",
                )
                .bind(file_id)
                .fetch_optional(&mut **tx)
                .await
                .map_err(map_db_error)?
                {
                    let remaining_message: Uuid = remaining
                        .try_get("id")
                        .map_err(|_| ArchiveError::Unavailable)?;
                    let remaining_workspace: Uuid = remaining
                        .try_get("workspace_id")
                        .map_err(|_| ArchiveError::Unavailable)?;
                    let remaining_channel: Uuid = remaining
                        .try_get("channel_id")
                        .map_err(|_| ArchiveError::Unavailable)?;
                    enqueue_file_download_job_tx(
                        tx,
                        file_id,
                        remaining_workspace,
                        remaining_channel,
                        remaining_message,
                    )
                    .await?;
                }
            }
        }
    }
    Ok(())
}

/// Record one attachment of the applied message version.  A stored object stays
/// published while only the name or type changes.  A different known size means
/// new content, so the row returns to `pending` and shows nothing until that
/// content is stored.  With deletion disabled the earlier object is not
/// retired: no deletion work is queued, its reference is not fenced, and its
/// ledger row and bytes stay.
async fn upsert_file_tx(
    tx: &mut Transaction<'_, Postgres>,
    workspace_id: Uuid,
    message_id: Uuid,
    input: &FileInput,
    deletion_enforced: bool,
) -> Result<Uuid, ArchiveError> {
    let inserted = sqlx::query(
        "INSERT INTO files (id, workspace_id, slack_file_id, name, mime_type, size_bytes, state)
         VALUES ($1, $2, $3, $4, $5, $6, 'pending')
         ON CONFLICT (workspace_id, slack_file_id) DO NOTHING
         RETURNING id",
    )
    .bind(Uuid::new_v4())
    .bind(workspace_id)
    .bind(&input.slack_file_id)
    .bind(&input.name)
    .bind(&input.mime_type)
    .bind(input.size)
    .fetch_optional(&mut **tx)
    .await
    .map_err(map_db_error)?;
    let file_id = if let Some(row) = inserted {
        row.try_get("id").map_err(|_| ArchiveError::Unavailable)?
    } else {
        let row = sqlx::query(
            "SELECT id, name, mime_type, size_bytes, object_ref, state
             FROM files
             WHERE workspace_id = $1 AND slack_file_id = $2
             FOR UPDATE",
        )
        .bind(workspace_id)
        .bind(&input.slack_file_id)
        .fetch_one(&mut **tx)
        .await
        .map_err(map_db_error)?;
        let file_id: Uuid = row.try_get("id").map_err(|_| ArchiveError::Unavailable)?;
        let existing_name: String = row.try_get("name").map_err(|_| ArchiveError::Unavailable)?;
        let existing_mime: Option<String> = row
            .try_get("mime_type")
            .map_err(|_| ArchiveError::Unavailable)?;
        let existing_size: Option<i64> = row
            .try_get("size_bytes")
            .map_err(|_| ArchiveError::Unavailable)?;
        let existing_object: Option<String> = row
            .try_get("object_ref")
            .map_err(|_| ArchiveError::Unavailable)?;
        let existing_state: String = row
            .try_get("state")
            .map_err(|_| ArchiveError::Unavailable)?;
        let metadata_changed = existing_name != input.name
            || existing_mime != input.mime_type
            || existing_size != input.size;
        let current_object = existing_object.as_deref().filter(|value| !value.is_empty());
        // A different known size means new content. A missing size does not.
        let size_changed =
            matches!((existing_size, input.size), (Some(old), Some(new)) if old != new);
        let refresh = if current_object.is_some() {
            existing_state != "ready" || size_changed
        } else {
            metadata_changed || existing_state != "pending"
        };
        if refresh {
            cancel_file_download_jobs_tx(tx, file_id).await?;
            if let Some(object_ref) = current_object
                && deletion_enforced
            {
                retire_file_object_tx(tx, file_id, object_ref).await?;
            }
            sqlx::query(
                "UPDATE files
                 SET name = $2, mime_type = $3, size_bytes = $4,
                     object_ref = NULL, checksum = NULL, crypto_format = NULL,
                     key_version = NULL, state = 'pending', updated_at = clock_timestamp()
                 WHERE id = $1",
            )
            .bind(file_id)
            .bind(&input.name)
            .bind(&input.mime_type)
            .bind(input.size)
            .execute(&mut **tx)
            .await
            .map_err(map_db_error)?;
        } else {
            sqlx::query(
                "UPDATE files SET name = $2, mime_type = $3, size_bytes = $4,
                        updated_at = clock_timestamp()
                 WHERE id = $1",
            )
            .bind(file_id)
            .bind(&input.name)
            .bind(&input.mime_type)
            .bind(input.size)
            .execute(&mut **tx)
            .await
            .map_err(map_db_error)?;
        }
        file_id
    };
    sqlx::query(
        "INSERT INTO message_files (message_id, file_id) VALUES ($1, $2) ON CONFLICT DO NOTHING",
    )
    .bind(message_id)
    .bind(file_id)
    .execute(&mut **tx)
    .await
    .map_err(map_db_error)?;
    Ok(file_id)
}

async fn enqueue_file_download_job_tx(
    tx: &mut Transaction<'_, Postgres>,
    file_id: Uuid,
    workspace_id: Uuid,
    channel_id: Uuid,
    message_id: Uuid,
) -> Result<Uuid, ArchiveError> {
    let unique_key = format!("file:{file_id}");
    let payload = json!({"file_id": file_id});
    let job_id = enqueue_job_tx(
        tx,
        "file_download",
        &unique_key,
        Some(workspace_id),
        Some(channel_id),
        Some(message_id),
        payload.clone(),
    )
    .await?;
    let ready = sqlx::query_scalar::<_, bool>(
        "SELECT state = 'ready' AND object_ref IS NOT NULL FROM files WHERE id = $1",
    )
    .bind(file_id)
    .fetch_one(&mut **tx)
    .await
    .map_err(map_db_error)?;
    if !ready {
        refresh_file_download_job_tx(tx, job_id, workspace_id, channel_id, message_id, payload)
            .await?;
    }
    Ok(job_id)
}

async fn refresh_file_download_job_tx(
    tx: &mut Transaction<'_, Postgres>,
    job_id: Uuid,
    workspace_id: Uuid,
    channel_id: Uuid,
    message_id: Uuid,
    payload: Value,
) -> Result<(), ArchiveError> {
    // A reattached file may have a succeeded/cancelled job from its former
    // message.  Reuse the stable key, but refresh every non-running terminal
    // row.  A live lease is left alone; callers cancel it before invoking this
    // helper when its source was fenced.
    sqlx::query(
        "UPDATE jobs
         SET state = 'queued', next_run_at = clock_timestamp(),
             workspace_id = $2, channel_id = $3, message_id = $4,
             payload = $5, error_code = NULL, lease_token = NULL,
             lease_expires_at = NULL, completed_at = NULL,
             updated_at = clock_timestamp()
         WHERE id = $1 AND job_type = 'file_download'
           AND state IN ('queued', 'retry_wait', 'succeeded', 'failed', 'blocked', 'cancelled')",
    )
    .bind(job_id)
    .bind(workspace_id)
    .bind(channel_id)
    .bind(message_id)
    .bind(payload)
    .execute(&mut **tx)
    .await
    .map_err(map_db_error)?;
    Ok(())
}

async fn enqueue_job_tx(
    tx: &mut Transaction<'_, Postgres>,
    job_type: &str,
    unique_key: &str,
    workspace_id: Option<Uuid>,
    channel_id: Option<Uuid>,
    message_id: Option<Uuid>,
    payload: Value,
) -> Result<Uuid, ArchiveError> {
    if job_type.is_empty()
        || job_type.len() > 128
        || unique_key.is_empty()
        || unique_key.len() > 512
    {
        return Err(ArchiveError::InvalidInput("invalid_job"));
    }
    let row = sqlx::query(
        "INSERT INTO jobs (id, job_type, unique_key, workspace_id, channel_id, message_id, payload)
         VALUES ($1, $2, $3, $4, $5, $6, $7)
         ON CONFLICT (unique_key) DO UPDATE SET updated_at = now()
         RETURNING id",
    )
    .bind(Uuid::new_v4())
    .bind(job_type)
    .bind(unique_key)
    .bind(workspace_id)
    .bind(channel_id)
    .bind(message_id)
    .bind(payload)
    .fetch_one(&mut **tx)
    .await
    .map_err(map_db_error)?;
    row.try_get("id").map_err(|_| ArchiveError::Unavailable)
}

fn source_kind_name(kind: &archive_core::SourceKind) -> &'static str {
    match kind {
        archive_core::SourceKind::Event => "event",
        archive_core::SourceKind::History => "history",
        archive_core::SourceKind::Import => "import",
    }
}

/// One attachment of a message as the store compares it across reads.
#[derive(Clone, Debug, PartialEq, Eq)]
enum AttachmentState {
    Resolved {
        name: String,
        mime_type: Option<String>,
        size: Option<i64>,
    },
    Unresolved(String),
}

fn is_deleted_attachment(state: &AttachmentState) -> bool {
    matches!(state, AttachmentState::Unresolved(reason) if reason == "tombstoned" || reason == "deleted")
}

fn incoming_attachment_states(
    files: &[FileInput],
    unresolved_files: &[UnresolvedFileInput],
) -> std::collections::BTreeMap<String, AttachmentState> {
    let mut states = std::collections::BTreeMap::new();
    for file in files {
        states.insert(
            file.slack_file_id.clone(),
            AttachmentState::Resolved {
                name: file.name.clone(),
                mime_type: file.mime_type.clone(),
                size: file.size,
            },
        );
    }
    for file in unresolved_files {
        states.insert(
            file.slack_file_id.clone(),
            AttachmentState::Unresolved(file.reason.code().to_owned()),
        );
    }
    states
}

/// Slack lists the file without serving it.
fn is_withheld_attachment(state: &AttachmentState) -> bool {
    matches!(state, AttachmentState::Unresolved(reason)
        if reason == "hidden_by_limit" || reason == "access_limited" || reason == "metadata_missing")
}

/// Whether an older parent has replies on Slack that are not stored: Slack
/// counts more replies than are stored, or its latest reply is newer than the
/// newest stored one.  Stored replies include ones Slack has since deleted
/// (nothing is deleted here), so a deletion alone never queues a thread.
fn late_thread_needs_replies(candidate: &LateThreadCandidate, stored: Option<(u64, i64)>) -> bool {
    let (count, newest) = stored.unwrap_or((0, i64::MIN));
    candidate.reply_count > count
        || candidate
            .latest_reply
            .as_ref()
            .is_some_and(|latest| latest.micros() > newest)
}

/// How the attachments of a re-read differ from the stored ones, when none of
/// the differences by itself makes it a conflicting copy.
#[derive(Debug, Default, PartialEq, Eq)]
struct AttachmentDifference {
    /// A stored attachment has another name, MIME type or size.
    metadata: bool,
    /// An attachment is now deleted or tombstoned.
    deleted: bool,
    /// Slack stopped serving a file the archive keeps linked.
    withheld: bool,
}

impl AttachmentDifference {
    /// `None` when a stored attachment is missing from the incoming copy, or an
    /// attachment differs in any other way.
    fn between(
        stored: &std::collections::BTreeMap<String, AttachmentState>,
        incoming: &std::collections::BTreeMap<String, AttachmentState>,
    ) -> Option<Self> {
        let mut difference = Self::default();
        for (id, state) in incoming {
            let before = stored.get(id);
            if before == Some(state) {
                continue;
            }
            match before {
                Some(AttachmentState::Resolved { .. })
                    if matches!(state, AttachmentState::Resolved { .. }) =>
                {
                    difference.metadata = true;
                }
                Some(AttachmentState::Resolved { .. }) if is_withheld_attachment(state) => {
                    difference.withheld = true;
                }
                _ if is_deleted_attachment(state) => difference.deleted = true,
                _ => return None,
            }
        }
        stored
            .keys()
            .all(|id| incoming.contains_key(id))
            .then_some(difference)
    }

    /// Whether a re-read that differs this way, with the same body, is the
    /// stored message.  Withholding alone stays a conflict.  Equal attachments
    /// under another content hash are the same message: the metadata of a file
    /// shared with another message may already have moved.  Without
    /// `adopts_metadata` only a deletion is accepted.
    fn is_same_message(&self, adopts_metadata: bool) -> bool {
        if adopts_metadata {
            self.metadata || self.deleted || !self.withheld
        } else {
            self.deleted && !self.metadata
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn same_version_differs_only_in_attachments_tx(
    tx: &mut Transaction<'_, Postgres>,
    message_id: Uuid,
    text: &str,
    author_id: &str,
    thread_ts: Option<&str>,
    subtype: Option<&str>,
    files: &[FileInput],
    unresolved_files: &[UnresolvedFileInput],
    adopts_metadata: bool,
) -> Result<bool, ArchiveError> {
    let row = sqlx::query(
        "SELECT body_text, author_slack_user_id, thread_root_ts, subtype
         FROM messages WHERE id = $1",
    )
    .bind(message_id)
    .fetch_one(&mut **tx)
    .await
    .map_err(map_db_error)?;
    let body: Option<String> = row
        .try_get("body_text")
        .map_err(|_| ArchiveError::Unavailable)?;
    let author: String = row
        .try_get("author_slack_user_id")
        .map_err(|_| ArchiveError::Unavailable)?;
    let thread: Option<String> = row
        .try_get("thread_root_ts")
        .map_err(|_| ArchiveError::Unavailable)?;
    let stored_subtype: Option<String> = row
        .try_get("subtype")
        .map_err(|_| ArchiveError::Unavailable)?;
    if body.as_deref() != Some(text)
        || author != author_id
        || thread.as_deref() != thread_ts
        || stored_subtype.as_deref() != subtype
    {
        return Ok(false);
    }
    let mut stored = std::collections::BTreeMap::new();
    let rows = sqlx::query(
        "SELECT f.slack_file_id, f.name, f.mime_type, f.size_bytes
         FROM message_files mf JOIN files f ON f.id = mf.file_id
         WHERE mf.message_id = $1",
    )
    .bind(message_id)
    .fetch_all(&mut **tx)
    .await
    .map_err(map_db_error)?;
    for row in rows {
        let id: String = row
            .try_get("slack_file_id")
            .map_err(|_| ArchiveError::Unavailable)?;
        stored.insert(
            id,
            AttachmentState::Resolved {
                name: row.try_get("name").map_err(|_| ArchiveError::Unavailable)?,
                mime_type: row
                    .try_get("mime_type")
                    .map_err(|_| ArchiveError::Unavailable)?,
                size: row
                    .try_get("size_bytes")
                    .map_err(|_| ArchiveError::Unavailable)?,
            },
        );
    }
    let rows = sqlx::query(
        "SELECT slack_file_id, reason FROM message_unresolved_files WHERE message_id = $1",
    )
    .bind(message_id)
    .fetch_all(&mut **tx)
    .await
    .map_err(map_db_error)?;
    for row in rows {
        let id: String = row
            .try_get("slack_file_id")
            .map_err(|_| ArchiveError::Unavailable)?;
        let reason: String = row
            .try_get("reason")
            .map_err(|_| ArchiveError::Unavailable)?;
        stored.insert(id, AttachmentState::Unresolved(reason));
    }
    Ok(AttachmentDifference::between(
        &stored,
        &incoming_attachment_states(files, unresolved_files),
    )
    .is_some_and(|difference| difference.is_same_message(adopts_metadata)))
}

fn content_hash(
    text: &str,
    author_id: &str,
    thread_ts: Option<&SlackTs>,
    subtype: Option<&str>,
    files: &[FileInput],
    unresolved_files: &[UnresolvedFileInput],
) -> Result<Vec<u8>, ArchiveError> {
    let mut hasher = Sha256::new();
    hasher.update(text.as_bytes());
    hasher.update([0]);
    hasher.update(author_id.as_bytes());
    hasher.update([0]);
    if let Some(ts) = thread_ts {
        hasher.update(ts.as_str().as_bytes());
    }
    hasher.update([0]);
    if let Some(subtype) = subtype {
        hasher.update(subtype.as_bytes());
    }
    for file in files {
        hasher.update([0]);
        hasher.update(file.slack_file_id.as_bytes());
        hasher.update([0]);
        hasher.update(file.name.as_bytes());
        hasher.update([0]);
        hasher.update(file.mime_type.as_deref().unwrap_or_default().as_bytes());
        hasher.update([0]);
        hasher.update(
            file.size
                .map(|size| size.to_string())
                .unwrap_or_default()
                .as_bytes(),
        );
    }
    if !unresolved_files.is_empty() {
        // Hash snapshot semantics, not the incidental export provenance. The
        // event hash and audit still cover full lineage. Length framing keeps
        // optional values distinct without changing legacy empty hashes.
        hasher.update(b"\0unresolved-files-v1\0");
        for file in unresolved_files {
            let bytes = serde_json::to_vec(&(
                &file.slack_file_id,
                &file.name,
                &file.mime_type,
                file.size,
                file.reason,
                file.lineage.attachment_index,
            ))
            .map_err(|_| ArchiveError::Internal)?;
            hasher.update((bytes.len() as u64).to_be_bytes());
            hasher.update(bytes);
        }
    }
    Ok(hasher.finalize().to_vec())
}

fn increment_report(report: &mut IngestReport, outcome: ApplyOutcome) {
    match outcome {
        ApplyOutcome::Applied => report.applied += 1,
        ApplyOutcome::Duplicate => report.duplicate += 1,
        ApplyOutcome::Stale => report.stale += 1,
        ApplyOutcome::Tombstoned => report.tombstoned += 1,
        ApplyOutcome::Uncertain => report.uncertain += 1,
    }
}

fn timestamp_datetime(ts: &SlackTs) -> Result<DateTime<Utc>, ArchiveError> {
    let micros = ts.micros();
    DateTime::<Utc>::from_timestamp(
        micros.div_euclid(1_000_000),
        (micros.rem_euclid(1_000_000) as u32) * 1_000,
    )
    .ok_or(ArchiveError::InvalidInput("invalid_timestamp"))
}

fn checked_page_limit(limit: u32) -> Result<u32, ArchiveError> {
    if (1..=MAX_PAGE).contains(&limit) {
        Ok(limit)
    } else {
        Err(ArchiveError::InvalidInput("invalid_limit"))
    }
}

fn escape_like(value: &str) -> String {
    value
        .replace('\\', "\\\\")
        .replace('%', "\\%")
        .replace('_', "\\_")
}

fn item_created_at(message: &Message) -> String {
    // The public Message contract intentionally does not expose created_at;
    // source timestamps are exact six-digit SlackTs and therefore preserve the
    // same ordering key without converting through f64.
    SlackTs::parse(&message.source.ts)
        .ok()
        .and_then(|ts| timestamp_datetime(&ts).ok())
        .map(|date| date.to_rfc3339())
        .unwrap_or_else(|| message.source.ts.clone())
}

/// Inclusive lower bound and exclusive upper bound of a timeline window.
fn cursor_within_window(
    position: DateTime<Utc>,
    lower: Option<DateTime<Utc>>,
    upper: Option<DateTime<Utc>>,
) -> bool {
    lower.is_none_or(|from| position >= from) && upper.is_none_or(|before| position < before)
}

fn cursor_datetime(value: &str) -> Result<DateTime<Utc>, ArchiveError> {
    if let Ok(value) = DateTime::parse_from_rfc3339(value) {
        return Ok(value.with_timezone(&Utc));
    }
    let ts = SlackTs::parse(value).map_err(|_| ArchiveError::InvalidInput("invalid_cursor"))?;
    timestamp_datetime(&ts)
}

fn cursor_score(value: &str) -> Result<f64, ArchiveError> {
    let score = value
        .parse::<f64>()
        .map_err(|_| ArchiveError::InvalidInput("invalid_cursor"))?;
    if score.is_finite() {
        Ok(score)
    } else {
        Err(ArchiveError::InvalidInput("invalid_cursor"))
    }
}

fn semantic_score_key(score: f64) -> String {
    format!("{score:.17}")
}

fn map_semantic_provider_error(error: ArchiveError) -> ArchiveError {
    match error {
        ArchiveError::InvalidInput(code) => ArchiveError::InvalidInput(code),
        _ => ArchiveError::SemanticUnavailable,
    }
}

pub(crate) fn lease_seconds(duration: Duration) -> Result<i64, ArchiveError> {
    let seconds = duration.num_seconds();
    if !(1..=86_400).contains(&seconds) {
        return Err(ArchiveError::InvalidInput("invalid_lease"));
    }
    Ok(seconds)
}

fn validate_vector(vector: &[f32]) -> Result<(), ArchiveError> {
    if vector.is_empty() || vector.len() > 16_000 || vector.iter().any(|value| !value.is_finite()) {
        return Err(ArchiveError::InvalidInput("invalid_embedding"));
    }
    Ok(())
}

fn vector_literal(vector: &[f32]) -> String {
    let values = vector
        .iter()
        .map(|value| value.to_string())
        .collect::<Vec<_>>()
        .join(",");
    format!("[{values}]")
}

/// The delivery mode of a row joined to its released ledger row, if any.
fn stored_file_delivery(
    row: &sqlx::postgres::PgRow,
    mime_type: Option<&str>,
) -> Result<FileDelivery, ArchiveError> {
    let content_kind: Option<String> = row
        .try_get("content_kind")
        .map_err(|_| ArchiveError::Unavailable)?;
    let content_bytes: Option<i64> = row
        .try_get("content_bytes")
        .map_err(|_| ArchiveError::Unavailable)?;
    Ok(
        match (
            content_kind,
            content_bytes.and_then(|value| u64::try_from(value).ok()),
        ) {
            (Some(kind), Some(bytes)) => FileDelivery::for_stored(&kind, mime_type, bytes),
            _ => FileDelivery::None,
        },
    )
}

pub(crate) fn map_db_error<E>(_error: E) -> ArchiveError {
    ArchiveError::Unavailable
}

#[cfg(test)]
mod tests {
    fn resolved(name: &str) -> AttachmentState {
        AttachmentState::Resolved {
            name: name.to_owned(),
            mime_type: Some("text/plain".to_owned()),
            size: Some(3),
        }
    }

    fn unresolved(reason: &str) -> AttachmentState {
        AttachmentState::Unresolved(reason.to_owned())
    }

    /// The difference an import accepts: only deletions.
    fn only_deletion(
        stored: &std::collections::BTreeMap<String, AttachmentState>,
        incoming: &std::collections::BTreeMap<String, AttachmentState>,
    ) -> bool {
        AttachmentDifference::between(stored, incoming)
            .is_some_and(|difference| difference.is_same_message(false))
    }

    /// The difference a collector read accepts.
    fn collector_accepts(
        stored: &std::collections::BTreeMap<String, AttachmentState>,
        incoming: &std::collections::BTreeMap<String, AttachmentState>,
    ) -> bool {
        AttachmentDifference::between(stored, incoming)
            .is_some_and(|difference| difference.is_same_message(true))
    }

    fn states(
        items: &[(&str, AttachmentState)],
    ) -> std::collections::BTreeMap<String, AttachmentState> {
        items
            .iter()
            .map(|(id, state)| ((*id).to_owned(), state.clone()))
            .collect()
    }

    #[test]
    fn a_file_deleted_after_the_read_is_not_a_conflicting_copy() {
        let stored = states(&[
            ("F1", resolved("a.txt")),
            ("F2", unresolved("metadata_missing")),
        ]);
        // The nameless attachment became a tombstone.
        let later = states(&[("F1", resolved("a.txt")), ("F2", unresolved("tombstoned"))]);
        assert!(only_deletion(&stored, &later));
        // A resolved attachment was deleted.
        let later = states(&[
            ("F1", unresolved("deleted")),
            ("F2", unresolved("metadata_missing")),
        ]);
        assert!(only_deletion(&stored, &later));
    }

    #[test]
    fn a_file_not_found_stub_and_its_later_shapes() {
        // v8 reads the stub as deleted; v7 stored it as metadata_missing.
        let stub = states(&[("F1", unresolved("deleted"))]);
        // Slack tombstoned it later.
        assert!(only_deletion(
            &stub,
            &states(&[("F1", unresolved("tombstoned"))])
        ));
        // A page stored under v7 and read again under v8.
        assert!(only_deletion(
            &states(&[("F1", unresolved("metadata_missing"))]),
            &stub
        ));
        // A file stored with its metadata that is now only the stub.
        assert!(only_deletion(&states(&[("F1", resolved("a.txt"))]), &stub));
        // A stub that comes back with its metadata is not a deletion: the
        // same version then differs in another way and stays a conflict.
        assert!(!only_deletion(&stub, &states(&[("F1", resolved("a.txt"))])));
        // Reading the same stub again is no difference at all (equal hashes
        // never reach this comparison).
        assert!(!only_deletion(&stub, &stub));
    }

    #[test]
    fn a_linked_file_slack_withholds_is_no_difference_beside_a_deletion() {
        let stored = states(&[("F1", resolved("a.txt")), ("F2", resolved("b.txt"))]);
        for reason in ["hidden_by_limit", "access_limited", "metadata_missing"] {
            assert!(only_deletion(
                &stored,
                &states(&[("F1", unresolved(reason)), ("F2", unresolved("tombstoned"))])
            ));
        }
        // Withholding alone is still not a deletion.
        assert!(!only_deletion(
            &stored,
            &states(&[
                ("F1", unresolved("hidden_by_limit")),
                ("F2", resolved("b.txt"))
            ])
        ));
    }

    #[test]
    fn any_other_attachment_difference_stays_a_conflict() {
        let stored = states(&[("F1", resolved("a.txt"))]);
        assert!(!only_deletion(&stored, &stored));
        assert!(!only_deletion(
            &stored,
            &states(&[("F1", resolved("b.txt"))])
        ));
        assert!(!only_deletion(&stored, &states(&[])));
        assert!(!only_deletion(
            &stored,
            &states(&[("F1", resolved("a.txt")), ("F9", resolved("new.txt"))])
        ));
        assert!(!only_deletion(
            &stored,
            &states(&[("F1", unresolved("hidden_by_limit"))])
        ));
        // A new attachment that is already deleted is still only a deletion.
        assert!(only_deletion(
            &stored,
            &states(&[("F1", resolved("a.txt")), ("F9", unresolved("tombstoned"))])
        ));
    }

    #[test]
    fn a_collector_read_accepts_other_attachment_metadata() {
        let stored = states(&[("F1", resolved("a.txt")), ("F2", resolved("b.txt"))]);
        let resized = AttachmentState::Resolved {
            name: "a.txt".to_owned(),
            mime_type: Some("text/plain".to_owned()),
            size: Some(4),
        };
        for later in [
            states(&[("F1", resized.clone()), ("F2", resolved("b.txt"))]),
            states(&[("F1", resolved("c.txt")), ("F2", resolved("b.txt"))]),
            // Beside a deletion or a withheld file.
            states(&[("F1", resized.clone()), ("F2", unresolved("tombstoned"))]),
            states(&[
                ("F1", resized.clone()),
                ("F2", unresolved("hidden_by_limit")),
            ]),
            // Equal attachments under another hash, such as a file another
            // message already updated.
            stored.clone(),
        ] {
            assert!(collector_accepts(&stored, &later), "{later:?}");
        }
        // An import keeps the metadata conflict.
        assert!(!only_deletion(
            &stored,
            &states(&[("F1", resized.clone()), ("F2", resolved("b.txt"))])
        ));
        for later in [
            // Withholding alone.
            states(&[
                ("F1", resolved("a.txt")),
                ("F2", unresolved("hidden_by_limit")),
            ]),
            // A stored file is missing, or another one appeared.
            states(&[("F1", resized.clone())]),
            states(&[
                ("F1", resolved("a.txt")),
                ("F2", resolved("b.txt")),
                ("F9", resolved("new.txt")),
            ]),
            states(&[
                ("F1", resized),
                ("F2", resolved("b.txt")),
                ("F9", resolved("new.txt")),
            ]),
        ] {
            assert!(!collector_accepts(&stored, &later), "{later:?}");
        }
        // A stub that comes back with its metadata stays a conflict.
        assert!(!collector_accepts(
            &states(&[("F1", unresolved("deleted"))]),
            &states(&[("F1", resolved("a.txt"))])
        ));
    }

    use super::*;

    #[test]
    fn an_older_thread_is_queued_only_when_slack_has_replies_not_stored() {
        let ts = |value: &str| SlackTs::parse(value).unwrap();
        let candidate = |count: u64, latest: Option<&str>| LateThreadCandidate {
            root: ts("1700000000.000001"),
            reply_count: count,
            latest_reply: latest.map(ts),
        };
        let newest = ts("1700000100.000000").micros();
        // Nothing stored yet: any reply is missing.
        assert!(late_thread_needs_replies(
            &candidate(1, Some("1700000100.000000")),
            None
        ));
        // All stored.
        assert!(!late_thread_needs_replies(
            &candidate(3, Some("1700000100.000000")),
            Some((3, newest))
        ));
        // A later reply arrived.
        assert!(late_thread_needs_replies(
            &candidate(3, Some("1700000200.000000")),
            Some((3, newest))
        ));
        // A reply inside the thread is missing.
        assert!(late_thread_needs_replies(
            &candidate(4, Some("1700000100.000000")),
            Some((3, newest))
        ));
        // Slack deleted a reply that is still stored.
        assert!(!late_thread_needs_replies(
            &candidate(2, Some("1700000050.000000")),
            Some((3, newest))
        ));
    }

    #[test]
    fn timeline_window_bounds_are_inclusive_below_and_exclusive_above() {
        let boundary = DateTime::parse_from_rfc3339("2026-07-15T12:00:00.000001Z")
            .expect("boundary")
            .with_timezone(&Utc);
        let just_before = boundary - Duration::microseconds(1);
        // Older window: the boundary itself belongs to the recent side.
        assert!(cursor_within_window(just_before, None, Some(boundary)));
        assert!(!cursor_within_window(boundary, None, Some(boundary)));
        // Recent window: the boundary is included and the older side is excluded.
        assert!(cursor_within_window(boundary, Some(boundary), None));
        assert!(!cursor_within_window(just_before, Some(boundary), None));
        // Unbounded timeline keeps every position.
        assert!(cursor_within_window(boundary, None, None));
    }
    use sqlx::postgres::PgPoolOptions;

    #[test]
    fn conversion_sql_integer_guard_rejects_unsigned_overflow() {
        assert_eq!(conversion_integer(0).unwrap(), 0);
        assert_eq!(conversion_integer(i64::MAX as u64).unwrap(), i64::MAX);
        for value in [i64::MAX as u64 + 1, u64::MAX] {
            assert!(matches!(
                conversion_integer(value),
                Err(ArchiveError::InvalidInput("invalid_conversion_integer"))
            ));
        }
    }

    mod db_guard {
        include!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../tests/support/db_guard.rs"
        ));
    }

    #[test]
    fn like_escaping_keeps_wildcards_literal() {
        assert_eq!(escape_like(r"a%b_c\\d"), r"a\%b\_c\\\\d");
    }

    fn unresolved_fixture() -> (IngestPage, ImportPageMetadata) {
        let sha = "a".repeat(64);
        let id = format!("offline:{sha}:00000000");
        let workspace_id = Uuid::from_u128(1);
        let channel_id = Uuid::from_u128(2);
        let timestamp = SlackTs::parse("1700000000.000001").unwrap();
        let file = UnresolvedFileInput {
            slack_file_id: "F_SYN_UNRESOLVED".into(),
            name: Some("synthetic.txt".into()),
            mime_type: Some("text/plain".into()),
            size: Some(7),
            reason: UnresolvedFileReason::AccessLimited,
            lineage: archive_core::AttachmentLineage {
                source_file_sha256: sha.clone(),
                record_index: 0,
                attachment_index: 0,
                parser_revision: "slack-standard-offline-v3".into(),
            },
        };
        let metadata = ImportPageMetadata {
            source_file_sha256: sha,
            parser_revision: file.lineage.parser_revision.clone(),
            source_name: "synthetic.json".into(),
            observed_at: "2026-10-02T00:00:00Z".into(),
            workspace_id,
            channel_id,
            source_kind: archive_core::SourceKind::Import,
            first_source_ts: Some(timestamp.clone()),
            last_source_ts: Some(timestamp.clone()),
            records_seen: 1,
            events_emitted: 1,
            records_held: 0,
            records_with_unresolved_attachments: 1,
            attachments_unresolved: 1,
            event_ids: vec![id.clone()],
            held_by_reason: Default::default(),
            held_records: vec![],
            unresolved_attachments: vec![archive_core::ImportUnresolvedAttachment {
                record_index: 0,
                event_id: id.clone(),
                attachment_index: 0,
                reason: file.reason,
            }],
            complete: false,
            partial: true,
        };
        let page = IngestPage {
            workspace_id,
            channel_id,
            checkpoint_key: "synthetic-unresolved".into(),
            next_cursor: None,
            events: vec![IngestEvent {
                workspace_id,
                event_id: id,
                source: archive_core::SourceKey {
                    team_id: "T_SYN".into(),
                    channel_id: "C_SYN".into(),
                    ts: timestamp.clone(),
                },
                source_kind: archive_core::SourceKind::Import,
                source_version: timestamp,
                change: Change::Upsert {
                    text: "synthetic body".into(),
                    author_id: "U_SYN".into(),
                    thread_ts: None,
                    subtype: None,
                    files: vec![],
                    unresolved_files: vec![file],
                },
            }],
        };
        (page, metadata)
    }

    #[test]
    fn unresolved_audit_accepts_exact_emitted_observation() {
        let (page, metadata) = unresolved_fixture();
        validate_ingest_page_input(&page, Some(&metadata)).unwrap();
    }

    #[test]
    fn unresolved_audit_rejects_missing_extra_duplicate_and_wrong_reason() {
        let (page, metadata) = unresolved_fixture();
        for variant in 0..5 {
            let mut bad = metadata.clone();
            match variant {
                0 => bad.unresolved_attachments.clear(),
                1 => bad
                    .unresolved_attachments
                    .push(bad.unresolved_attachments[0].clone()),
                2 => bad.unresolved_attachments[0].reason = UnresolvedFileReason::Deleted,
                3 => bad.unresolved_attachments[0].event_id = "other-event".into(),
                _ => bad.unresolved_attachments[0].attachment_index = 1,
            }
            assert!(validate_unresolved_audit(&page, &bad).is_err());
        }
    }

    #[test]
    fn unresolved_audit_rejects_wrong_lineage_and_bigint_overflow() {
        let (page, metadata) = unresolved_fixture();
        for variant in 0..5 {
            let mut bad = page.clone();
            let Change::Upsert {
                unresolved_files, ..
            } = &mut bad.events[0].change
            else {
                unreachable!()
            };
            match variant {
                0 => unresolved_files[0].lineage.source_file_sha256 = "b".repeat(64),
                1 => unresolved_files[0].lineage.parser_revision = "other-revision".into(),
                2 => unresolved_files[0].lineage.record_index = 1,
                3 => unresolved_files[0].lineage.attachment_index = 1,
                _ => unresolved_files[0].lineage.record_index = u64::MAX,
            }
            assert!(validate_ingest_page_input(&bad, Some(&metadata)).is_err());
        }
    }

    #[test]
    fn unresolved_audit_rejects_counts_complete_and_held_overlap() {
        let (page, metadata) = unresolved_fixture();
        for variant in 0..5 {
            let mut bad = metadata.clone();
            match variant {
                0 => bad.attachments_unresolved = 0,
                1 => bad.records_with_unresolved_attachments = 0,
                2 => bad.complete = true,
                3 => bad.partial = false,
                _ => bad.held_records.push(archive_core::ImportHeldRecord {
                    record_index: 0,
                    event_id: None,
                    reason: "invalid_record".into(),
                }),
            }
            assert!(validate_unresolved_audit(&page, &bad).is_err());
        }
    }

    #[test]
    fn unresolved_audit_rejects_cross_workspace_channel_and_source_kind() {
        let (page, metadata) = unresolved_fixture();
        for variant in 0..3 {
            let mut bad = metadata.clone();
            match variant {
                0 => bad.workspace_id = Uuid::from_u128(3),
                1 => bad.channel_id = Uuid::from_u128(3),
                _ => bad.source_kind = archive_core::SourceKind::History,
            }
            assert!(validate_ingest_page_input(&page, Some(&bad)).is_err());
        }
    }

    #[test]
    fn empty_unresolved_extension_preserves_legacy_content_hash() {
        let hash = content_hash("text", "author", None, None, &[], &[]).unwrap();
        assert_eq!(hash, Sha256::digest(b"text\0author\0\0").to_vec());
        let complete = FileInput {
            slack_file_id: "F_SYN".into(),
            name: "file.txt".into(),
            mime_type: Some("text/plain".into()),
            size: Some(7),
        };
        let mut prior = Sha256::new();
        prior.update(b"text\0author\0\0\0F_SYN\0file.txt\0text/plain\0");
        prior.update(b"7");
        assert_eq!(
            content_hash("text", "author", None, None, &[complete], &[]).unwrap(),
            prior.finalize().to_vec()
        );
    }

    #[test]
    fn mixed_complete_and_unresolved_preserve_attachment_ordinal_and_fixed_reasons() {
        let (mut page, mut metadata) = unresolved_fixture();
        let Change::Upsert {
            files,
            unresolved_files,
            ..
        } = &mut page.events[0].change
        else {
            unreachable!()
        };
        files.push(FileInput {
            slack_file_id: "F_SYN_COMPLETE".into(),
            name: "complete.txt".into(),
            mime_type: None,
            size: None,
        });
        unresolved_files[0].lineage.attachment_index = 1;
        metadata.unresolved_attachments[0].attachment_index = 1;
        for reason in [
            UnresolvedFileReason::MetadataMissing,
            UnresolvedFileReason::Tombstoned,
            UnresolvedFileReason::Deleted,
            UnresolvedFileReason::AccessLimited,
            UnresolvedFileReason::HiddenByLimit,
        ] {
            let Change::Upsert {
                unresolved_files, ..
            } = &mut page.events[0].change
            else {
                unreachable!()
            };
            unresolved_files[0].reason = reason;
            metadata.unresolved_attachments[0].reason = reason;
            validate_ingest_page_input(&page, Some(&metadata)).unwrap();
            assert_eq!(unresolved_reason(reason.code()).unwrap(), reason);
        }
    }

    #[test]
    fn unresolved_audit_cannot_claim_attachments_absent_from_emitted_event() {
        let (mut page, metadata) = unresolved_fixture();
        let Change::Upsert {
            unresolved_files, ..
        } = &mut page.events[0].change
        else {
            unreachable!()
        };
        unresolved_files.clear();
        assert!(validate_ingest_page_input(&page, Some(&metadata)).is_err());
    }

    #[test]
    fn unresolved_content_hash_covers_semantic_fields_and_optional_presence() {
        let (page, _) = unresolved_fixture();
        let Change::Upsert {
            unresolved_files, ..
        } = &page.events[0].change
        else {
            unreachable!()
        };
        let hash = |files: &[UnresolvedFileInput]| {
            content_hash("text", "author", None, None, &[], files).unwrap()
        };
        let expected = hash(unresolved_files);
        assert_ne!(expected, hash(&[]));
        for variant in 0..7 {
            let mut changed = unresolved_files.clone();
            let file = &mut changed[0];
            match variant {
                0 => file.slack_file_id.push('2'),
                1 => file.name = None,
                2 => file.name = Some("different.txt".into()),
                3 => file.mime_type = None,
                4 => file.size = None,
                5 => file.reason = UnresolvedFileReason::Deleted,
                _ => file.lineage.attachment_index = 1,
            }
            assert_ne!(expected, hash(&changed));
        }
    }

    #[test]
    fn unresolved_content_hash_ignores_export_provenance_but_event_hash_keeps_it() {
        let (page, _) = unresolved_fixture();
        let original = &page.events[0];
        let semantic_hash = |event: &IngestEvent| {
            let Change::Upsert {
                unresolved_files, ..
            } = &event.change
            else {
                unreachable!()
            };
            content_hash("text", "author", None, None, &[], unresolved_files).unwrap()
        };
        for variant in 0..3 {
            let mut changed = original.clone();
            let Change::Upsert {
                unresolved_files, ..
            } = &mut changed.change
            else {
                unreachable!()
            };
            match variant {
                0 => unresolved_files[0].lineage.source_file_sha256 = "b".repeat(64),
                1 => unresolved_files[0].lineage.record_index = 1,
                _ => unresolved_files[0].lineage.parser_revision.push('2'),
            }
            assert_eq!(semantic_hash(original), semantic_hash(&changed));
            assert_ne!(original.stable_hash(), changed.stable_hash());
        }
    }

    #[test]
    fn legacy_event_ids_accept_exact_ordinals_skipping_held_rows() {
        let (mut page, mut metadata) = unresolved_fixture();
        page.events[0].event_id = "legacy:synthetic-workbook:sheet-row".into();
        metadata.event_ids[0] = page.events[0].event_id.clone();
        metadata.records_seen = 2;
        metadata.records_held = 1;
        metadata.held_by_reason.insert("invalid_record".into(), 1);
        metadata.held_records.push(archive_core::ImportHeldRecord {
            record_index: 0,
            event_id: None,
            reason: "invalid_record".into(),
        });
        let Change::Upsert {
            unresolved_files, ..
        } = &mut page.events[0].change
        else {
            unreachable!()
        };
        unresolved_files[0].lineage.record_index = 1;
        metadata.unresolved_attachments[0].record_index = 1;
        metadata.unresolved_attachments[0].event_id = page.events[0].event_id.clone();
        validate_ingest_page_input(&page, Some(&metadata)).unwrap();
    }

    #[test]
    fn renamed_matching_event_ids_cannot_hide_wrong_unresolved_record_ordinal() {
        let (mut page, mut metadata) = unresolved_fixture();
        let mut first = page.events[0].clone();
        first.event_id = "legacy:first".into();
        let Change::Upsert {
            unresolved_files, ..
        } = &mut first.change
        else {
            unreachable!()
        };
        unresolved_files.clear();
        page.events[0].event_id = "legacy:second-renamed".into();
        metadata.unresolved_attachments[0].event_id = page.events[0].event_id.clone();
        page.events.insert(0, first);
        metadata.event_ids = page
            .events
            .iter()
            .map(|event| event.event_id.clone())
            .collect();
        metadata.records_seen = 2;
        metadata.events_emitted = 2;
        // All declared IDs and audit coordinates agree, but the unresolved
        // event is actually the second emitted record, not record zero.
        assert!(validate_ingest_page_input(&page, Some(&metadata)).is_err());
        let Change::Upsert {
            unresolved_files, ..
        } = &mut page.events[1].change
        else {
            unreachable!()
        };
        unresolved_files[0].lineage.record_index = 1;
        metadata.unresolved_attachments[0].record_index = 1;
        validate_ingest_page_input(&page, Some(&metadata)).unwrap();
    }

    #[test]
    fn unresolved_api_metadata_has_no_provenance_or_download_fields() {
        let metadata = UnresolvedFileMetadata {
            id: Uuid::from_u128(1),
            slack_file_id: "F_SYN".into(),
            name: None,
            mime_type: None,
            size: None,
            reason: UnresolvedFileReason::MetadataMissing,
            availability: None,
        };
        let json = serde_json::to_value(metadata).unwrap();
        let keys: std::collections::BTreeSet<_> = json
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(
            keys,
            ["id", "slack_file_id", "name", "mime_type", "size", "reason"]
                .into_iter()
                .collect()
        );
        assert!(unresolved_reason("pending").is_err());
    }

    #[tokio::test]
    #[ignore = "requires the dedicated synthetic TEST_DATABASE_URL and app role"]
    async fn migration_is_readable_by_nonowner_role() {
        let owner_url = std::env::var("TEST_DATABASE_URL")
            .expect("TEST_DATABASE_URL must point to the disposable owner database");
        let app_url = std::env::var("TEST_APP_DATABASE_URL")
            .expect("TEST_APP_DATABASE_URL must point to the disposable app database");
        db_guard::assert_dedicated_test_databases(&owner_url, &app_url);
        let owner = PgPoolOptions::new()
            .max_connections(2)
            .connect(&owner_url)
            .await
            .expect("owner database connection");
        PgStore::migrate(&owner).await.expect("migration");
        let app = PgPoolOptions::new()
            .max_connections(2)
            .connect(&app_url)
            .await
            .expect("app database connection");
        let store = PgStore::new(app, vec![3_u8; 32]).expect("cursor key");
        assert!(
            store.health().await,
            "app role must read the migrated schema"
        );
    }
}

#[path = "ingestion_ledger.rs"]
mod ingestion_ledger;
pub use ingestion_ledger::{
    LedgerBatch, LedgerBatchSummary, LedgerCurrentObservation, LedgerFailureDetail,
    LedgerFailureReason, LedgerImportManifest, LedgerImportStore, LedgerManifestPin,
    LedgerManifestUnitRun, LedgerObservation, LedgerPreparedPage, LedgerProjection, LedgerReceipt,
    LedgerUnit, MAX_PUBLIC_IMPORT_BATCH_REFS, MAX_PUBLIC_IMPORT_METADATA_BYTES,
    MAX_PUBLIC_NATIVE_UNITS, PinnedPublicCollectionPlan, PublicImportAdmission,
    PublicImportBatchPlan, PublicImportBatchRef, PublicImportWaveSummary,
    PublicLedgerImportManifest, PublicLedgerManifestPin,
};

fn validate_prepared_conversion(
    prepared: &archive_sources::PreparedLegacyImport,
) -> Result<(Value, String, Value), ArchiveError> {
    prepared
        .conversion
        .validate(&prepared.page, &prepared.metadata, &prepared.scope)?;
    prepared.scope.validate()?;
    validate_ingest_page_input(&prepared.page, Some(&prepared.metadata))?;
    if prepared.scope.request_kind != "legacy_conversion"
            || !prepared.scope.scope_key.starts_with("legacy-file-v1-")
            || prepared.scope.oldest.is_some()
            || prepared.scope.latest.is_some()
            || prepared.scope.root_ts.is_some()
            || prepared.page.next_cursor.is_some()
            || !prepared.source_state.enumeration_complete
            // Preparation enumerates a selected chunk, not the whole workbook.
            || !prepared.source_state.source_limited
            || prepared.source_state.source_cursor.is_some()
    {
        return Err(ArchiveError::InvalidInput(
            "invalid_conversion_source_state",
        ));
    }
    // Construct/check every SQL integer before acquiring a connection.
    let rows = conversion_rows(&prepared.conversion)?;
    let immutable_hash = prepared.conversion.immutable_sha256()?;
    let mut immutable =
        serde_json::to_value(&prepared.conversion).map_err(|_| ArchiveError::Internal)?;
    immutable
        .as_object_mut()
        .ok_or(ArchiveError::Internal)?
        .remove("source_id");
    Ok((rows, immutable_hash, immutable))
}
async fn ingest_prepared_conversion_tx(
    tx: &mut Transaction<'_, Postgres>,
    prepared: &archive_sources::PreparedLegacyImport,
    validated: (Value, String, Value),
    deletion_enforced: bool,
) -> Result<(IngestReport, Vec<ApplyOutcome>), ArchiveError> {
    let (rows, immutable_hash, immutable) = validated;
    let target =
        ensure_ingest_target(tx, prepared.page.workspace_id, prepared.page.channel_id).await?;
    lock_channel_tx(tx, prepared.page.workspace_id, &target.slack_channel_id).await?;
    // A pre-existing standard report without lineage is not safely enrichable.
    let existing = conversion_report_id(tx, &prepared.metadata).await?;
    if let Some(id) = existing {
        compare_conversion_tx(tx, id, &immutable_hash, &immutable, &rows).await?;
        compare_conversion_standard_tx(tx, id, &prepared.page, &prepared.metadata).await?;
    }
    let (report, outcomes) = ingest_page_outcomes_tx(
        tx,
        &prepared.page,
        Some(&prepared.metadata),
        Some(&prepared.scope),
        prepared.source_state.clone(),
        None,
        deletion_enforced,
    )
    .await?;
    let id = conversion_report_id(tx, &prepared.metadata)
        .await?
        .ok_or(ArchiveError::InvalidInput("conversion_lineage_conflict"))?;
    compare_conversion_standard_tx(tx, id, &prepared.page, &prepared.metadata).await?;
    if existing.is_none() {
        insert_conversion_tx(tx, id, &immutable_hash, &immutable, &rows).await?;
    }
    // The complete observational key is the only deduplicated mutable fact.
    sqlx::query("INSERT INTO import_conversion_observations (report_id, source_id, observed_at)
                     VALUES ($1, $2, $3) ON CONFLICT (report_id, source_id, observed_at) DO NOTHING")
            .bind(id).bind(prepared.conversion.source_id).bind(&prepared.metadata.observed_at)
            .execute(&mut **tx).await.map_err(map_db_error)?;
    Ok((report, outcomes))
}
