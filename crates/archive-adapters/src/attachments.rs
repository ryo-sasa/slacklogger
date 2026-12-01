//! Attachment ledger, importer job claims and the delivery log.
//!
//! `file_objects` has one row per stored ciphertext. A row is registered held
//! and is released only by `complete_file_download`, in the transaction that
//! publishes the object on its `files` row. Nothing here deletes a ledger row
//! or an object. Only delivery log rows older than one year are removed.

use crate::store::{
    JobLease, PgStore, lease_seconds, lock_channel_tx, lock_source_key_tx, map_db_error,
    validate_canonical_object_ref,
};
use archive_core::{ArchiveError, FileInput};
use chrono::{DateTime, Duration, Utc};
use sqlx::{Row, postgres::PgRow};
use uuid::Uuid;

/// Largest page returned by `file_objects_page`.
pub const MAX_FILE_OBJECT_PAGE: i64 = 1000;

macro_rules! database_enum {
    ($(#[$meta:meta])* $name:ident { $($variant:ident => $value:literal),+ $(,)? }) => {
        $(#[$meta])*
        #[derive(Clone, Copy, Debug, Eq, PartialEq)]
        pub enum $name {
            $($variant),+
        }

        impl $name {
            /// The value stored in the database.
            pub const fn as_str(self) -> &'static str {
                match self {
                    $(Self::$variant => $value),+
                }
            }

            pub fn parse(value: &str) -> Option<Self> {
                match value {
                    $($value => Some(Self::$variant),)+
                    _ => None,
                }
            }
        }
    };
}

database_enum!(
    /// Where a stored object came from.
    ObjectOrigin {
        Fetched => "fetched",
        Quarantine => "quarantine",
        Superseded => "superseded",
        Manifest => "manifest",
    }
);

database_enum!(
    /// Why a stored object is not delivered.
    HoldReason {
        NoFileRow => "no_file_row",
        Unresolved => "unresolved",
        NotReady => "not_ready",
        Quarantined => "quarantined",
        Superseded => "superseded",
        Manifest => "manifest",
    }
);

database_enum!(
    /// Why Slack content could not be stored.
    UnavailableReason {
        TooLarge => "too_large",
        SizeMismatch => "size_mismatch",
        HtmlPage => "html_page",
        NotFound => "not_found",
        NonSlackHost => "non_slack_host",
        NoUrl => "no_url",
        EmptyBody => "empty_body",
        Other => "other",
    }
);

database_enum!(
    /// The result of one request for attachment content.
    FileAccessOutcome {
        Served => "served",
        Unavailable => "unavailable",
        Denied => "denied",
    }
);

database_enum!(
    /// Why an unresolved reference has no content, as the Web labels it.
    UnresolvedAvailability {
        FreePlanHidden => "free_plan_hidden",
        Quarantined => "quarantined",
    }
);

/// What linking one saved file to its unresolved references did, or would do.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LinkOutcome {
    Linked {
        created: bool,
        links: u64,
    },
    /// No visible message lists the file as withheld.
    NoReference,
    /// Every such message is already linked.
    Unchanged,
    Purged,
}

/// Measured facts about one encrypted object.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FileObjectFacts {
    pub content_bytes: u64,
    pub content_sha256: [u8; 32],
    pub content_kind: String,
    pub object_bytes: u64,
    pub object_sha256: [u8; 32],
    pub crypto_format: String,
    pub key_version: String,
}

/// A row to register. New rows are always held.
#[derive(Clone, Debug)]
pub struct NewFileObject {
    pub workspace_id: Uuid,
    pub object_ref: String,
    pub slack_file_id: Option<String>,
    pub origin: ObjectOrigin,
    pub hold: HoldReason,
    pub facts: FileObjectFacts,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FileObject {
    pub object_ref: String,
    pub slack_file_id: Option<String>,
    pub origin: ObjectOrigin,
    pub hold: Option<HoldReason>,
    pub facts: FileObjectFacts,
    pub verified_at: Option<DateTime<Utc>>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Registration {
    Created,
    /// The same facts were registered before; the value is the current hold.
    Existing(Option<HoldReason>),
}

/// The current `files` row for one Slack file ID.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ImportFileRow {
    pub file_id: Uuid,
    pub state: String,
    pub object_ref: Option<String>,
    pub size_bytes: Option<i64>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum UnavailableOutcome {
    Marked,
    /// The row already has stored content, which is left as it is.
    AlreadyStored,
    NoFileRow,
}

const FILE_OBJECT_COLUMNS: &str = "object_ref, slack_file_id, origin, hold_reason, content_bytes, \
    content_sha256, content_kind, object_bytes, object_sha256, crypto_format, key_version, \
    verified_at";

fn file_object_from_row(row: &PgRow) -> Result<FileObject, ArchiveError> {
    fn get<'r, T>(row: &'r PgRow, name: &str) -> Result<T, ArchiveError>
    where
        T: sqlx::Decode<'r, sqlx::Postgres> + sqlx::Type<sqlx::Postgres>,
    {
        row.try_get(name).map_err(|_| ArchiveError::Unavailable)
    }
    fn digest(bytes: Vec<u8>) -> Result<[u8; 32], ArchiveError> {
        bytes.try_into().map_err(|_| ArchiveError::Unavailable)
    }
    let origin: String = get(row, "origin")?;
    let hold: Option<String> = get(row, "hold_reason")?;
    let hold = match hold {
        Some(value) => Some(HoldReason::parse(&value).ok_or(ArchiveError::Unavailable)?),
        None => None,
    };
    let content_bytes: i64 = get(row, "content_bytes")?;
    let object_bytes: i64 = get(row, "object_bytes")?;
    Ok(FileObject {
        object_ref: get(row, "object_ref")?,
        slack_file_id: get(row, "slack_file_id")?,
        origin: ObjectOrigin::parse(&origin).ok_or(ArchiveError::Unavailable)?,
        hold,
        facts: FileObjectFacts {
            content_bytes: u64::try_from(content_bytes).map_err(|_| ArchiveError::Unavailable)?,
            content_sha256: digest(get(row, "content_sha256")?)?,
            content_kind: get(row, "content_kind")?,
            object_bytes: u64::try_from(object_bytes).map_err(|_| ArchiveError::Unavailable)?,
            object_sha256: digest(get(row, "object_sha256")?)?,
            crypto_format: get(row, "crypto_format")?,
            key_version: get(row, "key_version")?,
        },
        verified_at: get(row, "verified_at")?,
    })
}

/// Key versions are short public labels, never key material.
pub(crate) fn valid_key_version(value: &str) -> bool {
    let bytes = value.as_bytes();
    (1..=64).contains(&bytes.len())
        && (bytes[0].is_ascii_lowercase() || bytes[0].is_ascii_digit())
        && bytes
            .iter()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || b"._-".contains(byte))
}

impl PgStore {
    /// Record a stored object before it is published. Registering the same
    /// facts again is not an error; different facts under one object
    /// reference are refused.
    pub async fn register_file_object(
        &self,
        object: &NewFileObject,
    ) -> Result<Registration, ArchiveError> {
        validate_canonical_object_ref(&object.object_ref)?;
        let facts = &object.facts;
        if facts.crypto_format != "age-v1" || !valid_key_version(&facts.key_version) {
            return Err(ArchiveError::InvalidInput("invalid_file_crypto_metadata"));
        }
        let content_bytes = i64::try_from(facts.content_bytes)
            .map_err(|_| ArchiveError::InvalidInput("invalid_file_size"))?;
        let object_bytes = i64::try_from(facts.object_bytes)
            .map_err(|_| ArchiveError::InvalidInput("invalid_file_size"))?;
        let inserted = sqlx::query(
            "INSERT INTO file_objects
                 (workspace_id, object_ref, slack_file_id, origin, hold_reason, content_bytes,
                  content_sha256, content_kind, object_bytes, object_sha256, crypto_format,
                  key_version)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12)
             ON CONFLICT (workspace_id, object_ref) DO NOTHING",
        )
        .bind(object.workspace_id)
        .bind(&object.object_ref)
        .bind(&object.slack_file_id)
        .bind(object.origin.as_str())
        .bind(object.hold.as_str())
        .bind(content_bytes)
        .bind(facts.content_sha256.as_slice())
        .bind(&facts.content_kind)
        .bind(object_bytes)
        .bind(facts.object_sha256.as_slice())
        .bind(&facts.crypto_format)
        .bind(&facts.key_version)
        .execute(self.pool())
        .await
        .map_err(map_db_error)?;
        if inserted.rows_affected() == 1 {
            return Ok(Registration::Created);
        }
        let existing = self
            .file_object(object.workspace_id, &object.object_ref)
            .await?
            .ok_or(ArchiveError::Unavailable)?;
        if existing.facts != *facts
            || existing.origin != object.origin
            || existing.slack_file_id != object.slack_file_id
        {
            return Err(ArchiveError::InvalidInput("file_object_conflict"));
        }
        Ok(Registration::Existing(existing.hold))
    }

    pub async fn file_object(
        &self,
        workspace_id: Uuid,
        object_ref: &str,
    ) -> Result<Option<FileObject>, ArchiveError> {
        let sql = format!(
            "SELECT {FILE_OBJECT_COLUMNS} FROM file_objects
             WHERE workspace_id = $1 AND object_ref = $2"
        );
        sqlx::query(&sql)
            .bind(workspace_id)
            .bind(object_ref)
            .fetch_optional(self.pool())
            .await
            .map_err(map_db_error)?
            .map(|row| file_object_from_row(&row))
            .transpose()
    }

    /// A copy of one current version that is still held, for example after an
    /// interrupted publication. It was never published, so its reference can
    /// still be used.
    pub async fn held_file_object(
        &self,
        workspace_id: Uuid,
        slack_file_id: &str,
        facts: &FileObjectFacts,
    ) -> Result<Option<FileObject>, ArchiveError> {
        let content_bytes = i64::try_from(facts.content_bytes)
            .map_err(|_| ArchiveError::InvalidInput("invalid_file_size"))?;
        let sql = format!(
            "SELECT {FILE_OBJECT_COLUMNS} FROM file_objects
             WHERE workspace_id = $1 AND slack_file_id = $2 AND origin = 'fetched'
               AND hold_reason IS NOT NULL AND content_sha256 = $3 AND content_bytes = $4
               AND crypto_format = $5 AND key_version = $6
             ORDER BY stored_at, object_ref LIMIT 1"
        );
        sqlx::query(&sql)
            .bind(workspace_id)
            .bind(slack_file_id)
            .bind(facts.content_sha256.as_slice())
            .bind(content_bytes)
            .bind(&facts.crypto_format)
            .bind(&facts.key_version)
            .fetch_optional(self.pool())
            .await
            .map_err(map_db_error)?
            .map(|row| file_object_from_row(&row))
            .transpose()
    }

    /// Remove delivery log rows older than one year and return how many. The
    /// table refuses to remove younger rows from any role.
    pub async fn prune_file_access_log(&self) -> Result<u64, ArchiveError> {
        let removed = sqlx::query(
            "DELETE FROM file_access_log WHERE occurred_at < now() - interval '1 year'",
        )
        .execute(self.pool())
        .await
        .map_err(map_db_error)?;
        Ok(removed.rows_affected())
    }

    /// Slack file IDs that need to be fetched again: a version was published
    /// once and no stored version has the row's current size. A row can still
    /// be ready with an earlier size; nothing is shown for it. A row that only
    /// lost its name or type is published again from the ledger and is not
    /// listed.
    pub async fn refetch_file_ids(&self, workspace_id: Uuid) -> Result<Vec<String>, ArchiveError> {
        sqlx::query_scalar(
            "SELECT f.slack_file_id FROM files f
             WHERE f.workspace_id = $1 AND f.state <> 'purged'
               AND f.size_bytes IS NOT NULL
               AND EXISTS (
                   SELECT 1 FROM file_objects o
                   WHERE o.workspace_id = f.workspace_id AND o.slack_file_id = f.slack_file_id
                     AND o.origin = 'fetched' AND o.hold_reason IS NULL)
               AND NOT EXISTS (
                   SELECT 1 FROM file_objects o
                   WHERE o.workspace_id = f.workspace_id AND o.slack_file_id = f.slack_file_id
                     AND o.origin = 'fetched' AND o.content_bytes = f.size_bytes)
             ORDER BY f.slack_file_id",
        )
        .bind(workspace_id)
        .fetch_all(self.pool())
        .await
        .map_err(map_db_error)
    }

    /// Ledger rows of one workspace in object reference order.
    pub async fn file_objects_page(
        &self,
        workspace_id: Uuid,
        after: Option<&str>,
        limit: i64,
    ) -> Result<Vec<FileObject>, ArchiveError> {
        if !(1..=MAX_FILE_OBJECT_PAGE).contains(&limit) {
            return Err(ArchiveError::InvalidInput("invalid_page_limit"));
        }
        let sql = format!(
            "SELECT {FILE_OBJECT_COLUMNS} FROM file_objects
             WHERE workspace_id = $1 AND object_ref > $2
             ORDER BY object_ref LIMIT $3"
        );
        sqlx::query(&sql)
            .bind(workspace_id)
            .bind(after.unwrap_or_default())
            .bind(limit)
            .fetch_all(self.pool())
            .await
            .map_err(map_db_error)?
            .iter()
            .map(file_object_from_row)
            .collect()
    }

    /// Change why a fetched object is still held. A released object is never
    /// held again.
    pub async fn set_file_object_hold(
        &self,
        workspace_id: Uuid,
        object_ref: &str,
        hold: HoldReason,
    ) -> Result<bool, ArchiveError> {
        if !matches!(
            hold,
            HoldReason::NoFileRow | HoldReason::Unresolved | HoldReason::NotReady
        ) {
            return Err(ArchiveError::InvalidInput("invalid_hold_reason"));
        }
        let changed = sqlx::query(
            "UPDATE file_objects SET hold_reason = $3
             WHERE workspace_id = $1 AND object_ref = $2
               AND origin = 'fetched' AND hold_reason IS NOT NULL",
        )
        .bind(workspace_id)
        .bind(object_ref)
        .bind(hold.as_str())
        .execute(self.pool())
        .await
        .map_err(map_db_error)?;
        Ok(changed.rows_affected() == 1)
    }

    /// Record that the stored object was just read back and matched.
    pub async fn mark_file_object_verified(
        &self,
        workspace_id: Uuid,
        object_ref: &str,
    ) -> Result<bool, ArchiveError> {
        let changed = sqlx::query(
            "UPDATE file_objects SET verified_at = clock_timestamp()
             WHERE workspace_id = $1 AND object_ref = $2",
        )
        .bind(workspace_id)
        .bind(object_ref)
        .execute(self.pool())
        .await
        .map_err(map_db_error)?;
        Ok(changed.rows_affected() == 1)
    }

    /// Return a ready row to pending when the object it points to no longer has
    /// the row's size, so that content of the current size can be published.
    /// Nothing is retired or removed: the earlier object and its ledger row
    /// stay. A row whose object has the current size is not changed.
    pub async fn reset_outdated_file_row(
        &self,
        workspace_id: Uuid,
        file_id: Uuid,
    ) -> Result<bool, ArchiveError> {
        let changed = sqlx::query(
            "UPDATE files f
             SET object_ref = NULL, checksum = NULL, crypto_format = NULL, key_version = NULL,
                 state = 'pending', updated_at = clock_timestamp()
             WHERE f.id = $1 AND f.workspace_id = $2 AND f.state = 'ready'
               AND EXISTS (
                   SELECT 1 FROM file_objects o
                   WHERE o.workspace_id = f.workspace_id AND o.object_ref = f.object_ref
                     AND o.content_bytes <> f.size_bytes)",
        )
        .bind(file_id)
        .bind(workspace_id)
        .execute(self.pool())
        .await
        .map_err(map_db_error)?;
        Ok(changed.rows_affected() == 1)
    }

    pub async fn import_file_row(
        &self,
        workspace_id: Uuid,
        slack_file_id: &str,
    ) -> Result<Option<ImportFileRow>, ArchiveError> {
        sqlx::query(
            "SELECT id, state, object_ref, size_bytes FROM files
             WHERE workspace_id = $1 AND slack_file_id = $2",
        )
        .bind(workspace_id)
        .bind(slack_file_id)
        .fetch_optional(self.pool())
        .await
        .map_err(map_db_error)?
        .map(|row| {
            Ok(ImportFileRow {
                file_id: row.try_get("id").map_err(|_| ArchiveError::Unavailable)?,
                state: row
                    .try_get("state")
                    .map_err(|_| ArchiveError::Unavailable)?,
                object_ref: row
                    .try_get("object_ref")
                    .map_err(|_| ArchiveError::Unavailable)?,
                size_bytes: row
                    .try_get("size_bytes")
                    .map_err(|_| ArchiveError::Unavailable)?,
            })
        })
        .transpose()
    }

    /// Whether a message refers to this Slack file only as unresolved.
    pub async fn has_unresolved_file_reference(
        &self,
        workspace_id: Uuid,
        slack_file_id: &str,
    ) -> Result<bool, ArchiveError> {
        sqlx::query_scalar(
            "SELECT EXISTS (
                 SELECT 1 FROM message_unresolved_files u
                 JOIN messages m ON m.id = u.message_id
                 WHERE m.workspace_id = $1 AND u.slack_file_id = $2)",
        )
        .bind(workspace_id)
        .bind(slack_file_id)
        .fetch_one(self.pool())
        .await
        .map_err(map_db_error)
    }

    /// Create the file row of a saved attachment that messages list only as
    /// unresolved, and link it to those messages. Only visible messages whose
    /// reference Slack merely withheld are linked; an existing file row is not
    /// changed. The unresolved rows stay: the collector compares them on a
    /// re-read, and the Web leaves out those whose file is linked. Nothing is
    /// written unless `apply` is set.
    pub async fn link_unresolved_file(
        &self,
        workspace_id: Uuid,
        file: &FileInput,
        apply: bool,
    ) -> Result<LinkOutcome, ArchiveError> {
        file.validate()?;
        let mut tx = self.pool().begin().await.map_err(map_db_error)?;
        let messages = sqlx::query(
            "SELECT DISTINCT m.id, m.source_channel_id, m.source_ts
             FROM message_unresolved_files u
             JOIN messages m ON m.id = u.message_id
             WHERE m.workspace_id = $1 AND u.slack_file_id = $2 AND m.state = 'visible'
               AND u.reason IN ('metadata_missing', 'hidden_by_limit', 'access_limited')
             ORDER BY m.source_channel_id, m.source_ts",
        )
        .bind(workspace_id)
        .bind(&file.slack_file_id)
        .fetch_all(&mut *tx)
        .await
        .map_err(map_db_error)?;
        if messages.is_empty() {
            return Ok(LinkOutcome::NoReference);
        }
        // The same lock order as ingest, so no message changes under the link.
        let mut message_ids = Vec::with_capacity(messages.len());
        for message in &messages {
            let channel: String = message
                .try_get("source_channel_id")
                .map_err(|_| ArchiveError::Unavailable)?;
            let ts: String = message
                .try_get("source_ts")
                .map_err(|_| ArchiveError::Unavailable)?;
            lock_channel_tx(&mut tx, workspace_id, &channel).await?;
            lock_source_key_tx(&mut tx, workspace_id, &channel, &ts).await?;
            message_ids.push(
                message
                    .try_get::<Uuid, _>("id")
                    .map_err(|_| ArchiveError::Unavailable)?,
            );
        }
        let created: Option<Uuid> = sqlx::query_scalar(
            "INSERT INTO files (id, workspace_id, slack_file_id, name, mime_type, size_bytes, state)
             VALUES ($1, $2, $3, $4, $5, $6, 'pending')
             ON CONFLICT (workspace_id, slack_file_id) DO NOTHING
             RETURNING id",
        )
        .bind(Uuid::new_v4())
        .bind(workspace_id)
        .bind(&file.slack_file_id)
        .bind(&file.name)
        .bind(&file.mime_type)
        .bind(file.size)
        .fetch_optional(&mut *tx)
        .await
        .map_err(map_db_error)?;
        let file_id = match created {
            Some(file_id) => file_id,
            None => {
                let row = sqlx::query(
                    "SELECT id, state FROM files
                     WHERE workspace_id = $1 AND slack_file_id = $2",
                )
                .bind(workspace_id)
                .bind(&file.slack_file_id)
                .fetch_one(&mut *tx)
                .await
                .map_err(map_db_error)?;
                let state: String = row
                    .try_get("state")
                    .map_err(|_| ArchiveError::Unavailable)?;
                if state == "purged" {
                    return Ok(LinkOutcome::Purged);
                }
                row.try_get("id").map_err(|_| ArchiveError::Unavailable)?
            }
        };
        // Read again under the locks: a newer version may have been applied.
        let links = sqlx::query(
            "INSERT INTO message_files (message_id, file_id)
             SELECT m.id, $2 FROM messages m
             WHERE m.id = ANY($1) AND m.state = 'visible'
               AND EXISTS (
                   SELECT 1 FROM message_unresolved_files u
                   WHERE u.message_id = m.id AND u.slack_file_id = $3
                     AND u.reason IN ('metadata_missing', 'hidden_by_limit', 'access_limited'))
               AND NOT EXISTS (
                   SELECT 1 FROM message_detached_files d
                   WHERE d.message_id = m.id AND d.file_id = $2)
             ON CONFLICT DO NOTHING",
        )
        .bind(&message_ids)
        .bind(file_id)
        .bind(&file.slack_file_id)
        .execute(&mut *tx)
        .await
        .map_err(map_db_error)?
        .rows_affected();
        if links == 0 {
            // A new row without a message would never be shown.
            return Ok(LinkOutcome::Unchanged);
        }
        if apply {
            tx.commit().await.map_err(map_db_error)?;
        } else {
            tx.rollback().await.map_err(map_db_error)?;
        }
        Ok(LinkOutcome::Linked {
            created: created.is_some(),
            links,
        })
    }

    /// Record why unresolved references of these files have no content and
    /// return how many rows change. Only references the parser could not
    /// explain are labelled. Nothing is written unless `apply` is set.
    pub async fn label_unresolved_files(
        &self,
        workspace_id: Uuid,
        availability: UnresolvedAvailability,
        slack_file_ids: &[String],
        apply: bool,
    ) -> Result<u64, ArchiveError> {
        let mut tx = self.pool().begin().await.map_err(map_db_error)?;
        let changed = sqlx::query(
            "UPDATE message_unresolved_files u SET availability = $3
             FROM messages m
             WHERE m.id = u.message_id AND m.workspace_id = $1 AND u.slack_file_id = ANY($2)
               AND u.reason = 'metadata_missing' AND u.availability IS DISTINCT FROM $3",
        )
        .bind(workspace_id)
        .bind(slack_file_ids)
        .bind(availability.as_str())
        .execute(&mut *tx)
        .await
        .map_err(map_db_error)?
        .rows_affected();
        if apply {
            tx.commit().await.map_err(map_db_error)?;
        } else {
            tx.rollback().await.map_err(map_db_error)?;
        }
        Ok(changed)
    }

    /// Lease the download job of one file, whatever state its earlier attempts
    /// left it in. The job is bound to a visible message that still links the
    /// file. Returns `None` when there is no such message, when the file is
    /// already ready or purged, or when another worker holds a live lease.
    pub async fn claim_file_download_job(
        &self,
        workspace_id: Uuid,
        file_id: Uuid,
        worker_id: &str,
        lease_for: Duration,
    ) -> Result<Option<JobLease>, ArchiveError> {
        if worker_id.is_empty() || worker_id.len() > 256 {
            return Err(ArchiveError::InvalidInput("invalid_job_claim"));
        }
        lease_seconds(lease_for)?;
        let mut tx = self.pool().begin().await.map_err(map_db_error)?;
        let Some(candidate) = sqlx::query(
            "SELECT m.id, m.channel_id, m.source_channel_id, m.source_ts
             FROM files f
             JOIN message_files mf ON mf.file_id = f.id
             JOIN messages m ON m.id = mf.message_id AND m.workspace_id = f.workspace_id
                            AND m.state = 'visible'
             WHERE f.id = $1 AND f.workspace_id = $2 AND f.state NOT IN ('ready', 'purged')
             ORDER BY m.id
             LIMIT 1",
        )
        .bind(file_id)
        .bind(workspace_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(map_db_error)?
        else {
            return Ok(None);
        };
        let message_id: Uuid = candidate
            .try_get("id")
            .map_err(|_| ArchiveError::Unavailable)?;
        let channel_id: Uuid = candidate
            .try_get("channel_id")
            .map_err(|_| ArchiveError::Unavailable)?;
        let source_channel_id: String = candidate
            .try_get("source_channel_id")
            .map_err(|_| ArchiveError::Unavailable)?;
        let source_ts: String = candidate
            .try_get("source_ts")
            .map_err(|_| ArchiveError::Unavailable)?;
        // The same lock order as ingest and completion.
        lock_channel_tx(&mut tx, workspace_id, &source_channel_id).await?;
        lock_source_key_tx(&mut tx, workspace_id, &source_channel_id, &source_ts).await?;
        let state: Option<String> =
            sqlx::query_scalar("SELECT state FROM files WHERE id = $1 FOR UPDATE")
                .bind(file_id)
                .fetch_optional(&mut *tx)
                .await
                .map_err(map_db_error)?;
        if !matches!(state.as_deref(), Some(value) if value != "ready" && value != "purged") {
            return Ok(None);
        }
        let still_linked: bool = sqlx::query_scalar(
            "SELECT EXISTS (
                 SELECT 1 FROM message_files mf JOIN messages m ON m.id = mf.message_id
                 WHERE mf.message_id = $1 AND mf.file_id = $2 AND m.state = 'visible')",
        )
        .bind(message_id)
        .bind(file_id)
        .fetch_one(&mut *tx)
        .await
        .map_err(map_db_error)?;
        if !still_linked {
            return Ok(None);
        }
        let unique_key = format!("file:{file_id}");
        let payload = serde_json::json!({ "file_id": file_id });
        sqlx::query(
            "INSERT INTO jobs
                 (id, job_type, unique_key, workspace_id, channel_id, message_id, payload)
             VALUES ($1, 'file_download', $2, $3, $4, $5, $6)
             ON CONFLICT (unique_key) DO NOTHING",
        )
        .bind(Uuid::new_v4())
        .bind(&unique_key)
        .bind(workspace_id)
        .bind(channel_id)
        .bind(message_id)
        .bind(&payload)
        .execute(&mut *tx)
        .await
        .map_err(map_db_error)?;
        let job = sqlx::query(
            "SELECT id, job_type,
                    state = 'running' AND lease_expires_at > clock_timestamp() AS leased
             FROM jobs WHERE unique_key = $1 FOR UPDATE",
        )
        .bind(&unique_key)
        .fetch_one(&mut *tx)
        .await
        .map_err(map_db_error)?;
        let job_id: Uuid = job.try_get("id").map_err(|_| ArchiveError::Unavailable)?;
        let job_type: String = job
            .try_get("job_type")
            .map_err(|_| ArchiveError::Unavailable)?;
        let leased: Option<bool> = job
            .try_get("leased")
            .map_err(|_| ArchiveError::Unavailable)?;
        if job_type != "file_download" || leased == Some(true) {
            return Ok(None);
        }
        let lease_token = Uuid::new_v4();
        let lease_expires_at = Utc::now() + lease_for;
        let attempts: i32 = sqlx::query_scalar(
            "UPDATE jobs
             SET state = 'running', lease_token = $2, lease_expires_at = $3, worker_id = $4,
                 workspace_id = $5, channel_id = $6, message_id = $7, payload = $8,
                 attempts = attempts + 1, error_code = NULL, completed_at = NULL,
                 updated_at = clock_timestamp()
             WHERE id = $1
             RETURNING attempts",
        )
        .bind(job_id)
        .bind(lease_token)
        .bind(lease_expires_at)
        .bind(worker_id)
        .bind(workspace_id)
        .bind(channel_id)
        .bind(message_id)
        .bind(&payload)
        .fetch_one(&mut *tx)
        .await
        .map_err(map_db_error)?;
        tx.commit().await.map_err(map_db_error)?;
        Ok(Some(JobLease {
            id: job_id,
            job_type,
            unique_key,
            workspace_id: Some(workspace_id),
            channel_id: Some(channel_id),
            message_id: Some(message_id),
            payload,
            attempts,
            lease_token,
            lease_expires_at,
        }))
    }

    /// Mark a Slack file whose content could not be stored. Rows with stored
    /// content are never changed.
    pub async fn mark_file_unavailable(
        &self,
        workspace_id: Uuid,
        slack_file_id: &str,
        reason: UnavailableReason,
    ) -> Result<UnavailableOutcome, ArchiveError> {
        let changed = sqlx::query(
            "UPDATE files
             SET state = 'failed', unavailable_reason = $3, updated_at = clock_timestamp()
             WHERE workspace_id = $1 AND slack_file_id = $2 AND object_ref IS NULL
               AND state IN ('pending', 'downloading', 'retry_wait', 'failed')",
        )
        .bind(workspace_id)
        .bind(slack_file_id)
        .bind(reason.as_str())
        .execute(self.pool())
        .await
        .map_err(map_db_error)?;
        if changed.rows_affected() == 1 {
            return Ok(UnavailableOutcome::Marked);
        }
        Ok(
            match self.import_file_row(workspace_id, slack_file_id).await? {
                Some(_) => UnavailableOutcome::AlreadyStored,
                None => UnavailableOutcome::NoFileRow,
            },
        )
    }

    /// Append one delivery log row. The caller must not return content unless
    /// this succeeds.
    pub async fn record_file_access(
        &self,
        workspace_id: Uuid,
        principal_id: Uuid,
        file_id: Option<Uuid>,
        outcome: FileAccessOutcome,
    ) -> Result<(), ArchiveError> {
        if (outcome == FileAccessOutcome::Denied) != file_id.is_none() {
            return Err(ArchiveError::InvalidInput("invalid_file_access"));
        }
        sqlx::query(
            "INSERT INTO file_access_log (workspace_id, principal_id, file_id, outcome)
             VALUES ($1, $2, $3, $4)",
        )
        .bind(workspace_id)
        .bind(principal_id)
        .bind(file_id)
        .bind(outcome.as_str())
        .execute(self.pool())
        .await
        .map_err(map_db_error)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn key_versions_are_short_lowercase_labels() {
        for valid in ["d0-age-x25519-v1", "k22-attach-v1", "a", "v1.2_3"] {
            assert!(valid_key_version(valid), "{valid}");
        }
        for invalid in ["", "-v1", "V1", "a b", "a/b", &"a".repeat(65)] {
            assert!(!valid_key_version(invalid), "{invalid}");
        }
    }
}
