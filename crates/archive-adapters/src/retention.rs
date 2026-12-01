//! Explicit retention processing for the checked-in D0 synthetic fixture only.
//!
//! This is deliberately not an organization policy. Callers must supply the
//! clock and each retention duration. The target is fixed to the core
//! synthetic workspace/channel and its five fixture message timestamps; it
//! cannot be widened to arbitrary business data.

use crate::store::PgStore;
use archive_core::{
    ApplyOutcome, ArchiveError, Change, IngestEvent, SlackTs, SourceKey, SourceKind,
};
use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use sqlx::Row;
use uuid::Uuid;

const D0_RETENTION_EVENT_PREFIX: &str = "d0-retention:d0-synthetic-v1";
const D0_TEAM_ID: &str = "T_SYN_A";
const D0_CHANNEL_ID: &str = "C_SYN_A";
const D0_SYNTHETIC_SOURCE_TIMESTAMPS: [&str; 5] = [
    "1700000000.000001",
    "1700000000.000002",
    "1700000000.000003",
    "1700000004.000001",
    "1700000005.000001",
];
const MICROS_PER_SECOND: i64 = 1_000_000;

/// A caller-selected, synthetic-only D0 policy. No duration is implied or
/// defaulted; callers supply an explicit clock and message/raw/revision
/// retention values. D0 currently supports only one shared lifetime measured
/// from the parent message's `created_at`; raw or revision TTLs that differ
/// are rejected instead of being silently deferred or treated as successful
/// expiry.
#[derive(Clone, Debug)]
pub struct D0SyntheticRetentionPolicy {
    pub as_of: DateTime<Utc>,
    pub message_retention: Duration,
    pub raw_retention: Duration,
    pub revision_retention: Duration,
}

impl D0SyntheticRetentionPolicy {
    pub fn new(
        as_of: DateTime<Utc>,
        message_retention: Duration,
        raw_retention: Duration,
        revision_retention: Duration,
    ) -> Result<Self, ArchiveError> {
        let policy = Self {
            as_of,
            message_retention,
            raw_retention,
            revision_retention,
        };
        policy.validate()?;
        Ok(policy)
    }

    fn validate(&self) -> Result<(), ArchiveError> {
        let as_of_micros = self
            .as_of
            .timestamp()
            .checked_mul(MICROS_PER_SECOND)
            .and_then(|seconds| {
                seconds.checked_add(i64::from(self.as_of.timestamp_subsec_micros()))
            });
        if self.as_of.timestamp() < 0
            || as_of_micros.is_none()
            || self.message_retention < Duration::zero()
            || self.raw_retention < Duration::zero()
            || self.revision_retention < Duration::zero()
            || self.message_retention.num_microseconds().is_none()
            || self.raw_retention.num_microseconds().is_none()
            || self.revision_retention.num_microseconds().is_none()
            || self
                .as_of
                .checked_sub_signed(self.message_retention)
                .is_none()
        {
            return Err(ArchiveError::InvalidInput("invalid_d0_retention_policy"));
        }
        if self.raw_retention != self.message_retention
            || self.revision_retention != self.message_retention
        {
            return Err(ArchiveError::InvalidInput(
                "independent_d0_retention_unsupported",
            ));
        }
        Ok(())
    }

    fn message_cutoff(&self) -> Result<DateTime<Utc>, ArchiveError> {
        self.as_of
            .checked_sub_signed(self.message_retention)
            .ok_or(ArchiveError::InvalidInput("invalid_d0_retention_policy"))
    }
}

/// Safe, content-free outcome for a policy-generated delete event.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct RetentionDeleteOutcome {
    pub message_id: Uuid,
    pub outcome: ApplyOutcome,
}

/// Counters from one D0 retention pass. Raw inbox payloads and revisions stay
/// with their message until the existing `purge_message` worker removes them.
/// This function does not claim or run worker jobs.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct D0SyntheticRetentionReport {
    pub as_of: DateTime<Utc>,
    pub message_cutoff: DateTime<Utc>,
    /// Rows selected for source-version-fenced delete attempts. Inspect each
    /// outcome; a stale result is not a completed expiry.
    pub message_candidates: u64,
    pub delete_events: Vec<RetentionDeleteOutcome>,
    /// Nonterminal purge jobs in the fixed synthetic scope, including failed
    /// jobs that need operator attention. Zero does not prove physical erasure.
    pub unresolved_purge_jobs: u64,
}

#[derive(Debug)]
struct ExpiredMessage {
    id: Uuid,
    source_team_id: String,
    source_channel_id: String,
    source_ts: String,
    source_version_micros: i64,
}

/// Apply an explicit D0 retention policy to only the checked-in synthetic
/// workspace A / channel A fixture keys.
///
/// Raw events and revisions inherit their parent message's one shared D0
/// lifetime from `created_at`; their later receive/observation times do not
/// renew it, and they do not get independent expiries. When the message cutoff is
/// due it enters the normal `Change::Delete` path, and the existing fenced
/// `purge_message` worker removes its raw payloads and revisions. This function
/// does not mutate inbox/revision expiry columns, claim jobs, or directly
/// touch files, embeddings, or worker leases.
pub async fn apply_d0_synthetic_retention(
    store: &PgStore,
    policy: &D0SyntheticRetentionPolicy,
) -> Result<D0SyntheticRetentionReport, ArchiveError> {
    policy.validate()?;
    let workspace_id = d0_workspace_id();
    let channel_id = d0_channel_id();
    let source_timestamps = D0_SYNTHETIC_SOURCE_TIMESTAMPS
        .iter()
        .map(|value| (*value).to_owned())
        .collect::<Vec<_>>();
    let message_cutoff = policy.message_cutoff()?;
    let expired_rows = sqlx::query(
        "SELECT id, source_team_id, source_channel_id, source_ts, source_version_micros
         FROM messages m
         WHERE m.workspace_id = $1 AND m.channel_id = $2
           AND m.source_team_id = $3 AND m.source_channel_id = $4
           AND m.source_ts = ANY($5::text[])
           AND m.state = 'visible' AND m.created_at <= $6
         ORDER BY m.source_ts_micros, m.id",
    )
    .bind(workspace_id)
    .bind(channel_id)
    .bind(D0_TEAM_ID)
    .bind(D0_CHANNEL_ID)
    .bind(&source_timestamps)
    .bind(message_cutoff)
    .fetch_all(store.pool())
    .await
    .map_err(|_| ArchiveError::Unavailable)?;

    let mut delete_events = Vec::with_capacity(expired_rows.len());
    for row in expired_rows {
        let message = ExpiredMessage {
            id: row.try_get("id").map_err(|_| ArchiveError::Unavailable)?,
            source_team_id: row
                .try_get("source_team_id")
                .map_err(|_| ArchiveError::Unavailable)?,
            source_channel_id: row
                .try_get("source_channel_id")
                .map_err(|_| ArchiveError::Unavailable)?,
            source_ts: row
                .try_get("source_ts")
                .map_err(|_| ArchiveError::Unavailable)?,
            source_version_micros: row
                .try_get("source_version_micros")
                .map_err(|_| ArchiveError::Unavailable)?,
        };
        let event = retention_delete_event(&message)?;
        let outcome = store.apply_event(event).await?;
        delete_events.push(RetentionDeleteOutcome {
            message_id: message.id,
            outcome,
        });
    }

    // The normal purge worker redacts source_team_id, so use the immutable
    // workspace/channel scope plus the fixed source channel and timestamp
    // allowlist to keep pending external-object work visible after redaction.
    let unresolved_purge_jobs = sqlx::query_scalar::<_, i64>(
        "SELECT count(*)
         FROM jobs j
         JOIN messages m ON m.id = j.message_id
         WHERE j.job_type = 'purge_message'
           AND j.state IN ('queued', 'running', 'retry_wait', 'blocked', 'failed')
           AND m.workspace_id = $1 AND m.channel_id = $2
           AND m.source_channel_id = $3
           AND m.source_ts = ANY($4::text[])",
    )
    .bind(workspace_id)
    .bind(channel_id)
    .bind(D0_CHANNEL_ID)
    .bind(&source_timestamps)
    .fetch_one(store.pool())
    .await
    .map_err(|_| ArchiveError::Unavailable)?;

    Ok(D0SyntheticRetentionReport {
        as_of: policy.as_of,
        message_cutoff,
        message_candidates: delete_events.len() as u64,
        delete_events,
        unresolved_purge_jobs: unresolved_purge_jobs as u64,
    })
}

fn retention_delete_event(message: &ExpiredMessage) -> Result<IngestEvent, ArchiveError> {
    if message.source_team_id != D0_TEAM_ID
        || message.source_channel_id != D0_CHANNEL_ID
        || !D0_SYNTHETIC_SOURCE_TIMESTAMPS.contains(&message.source_ts.as_str())
    {
        return Err(ArchiveError::InvalidInput("outside_d0_retention_scope"));
    }
    // Use the current source version itself: Delete accepts equality, and
    // deriving a source version from the policy clock could manufacture a
    // future Slack version that makes later real events appear stale.
    let source_version = slack_ts_from_micros(message.source_version_micros)?;
    let source_ts = SlackTs::parse(&message.source_ts)?;
    Ok(IngestEvent {
        workspace_id: d0_workspace_id(),
        event_id: format!(
            "{D0_RETENTION_EVENT_PREFIX}:{}:{}",
            message.id,
            source_version.micros()
        ),
        source: SourceKey {
            team_id: D0_TEAM_ID.to_owned(),
            channel_id: D0_CHANNEL_ID.to_owned(),
            ts: source_ts,
        },
        source_kind: SourceKind::Event,
        source_version,
        change: Change::Delete,
    })
}

fn slack_ts_from_micros(micros: i64) -> Result<SlackTs, ArchiveError> {
    if micros < 0 {
        return Err(ArchiveError::InvalidInput("invalid_d0_retention_policy"));
    }
    let seconds = micros / MICROS_PER_SECOND;
    let fraction = micros % MICROS_PER_SECOND;
    SlackTs::parse(&format!("{seconds}.{fraction:06}"))
}

const fn d0_workspace_id() -> Uuid {
    Uuid::from_u128(0x1111_1111_1111_4111_8111_1111_1111_1111)
}

const fn d0_channel_id() -> Uuid {
    Uuid::from_u128(0x2222_2222_2222_4222_8222_2222_2222_2222)
}
