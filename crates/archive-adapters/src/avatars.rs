//! Bounded server-retained avatars, always delivered through a visible message.
//!
//! Refresh is independent of browser credentials. Failed downloads must never
//! call `store_avatar`; a stale cache remains readable after its refresh TTL.

use archive_core::{ArchiveError, AuthContext};
use sqlx::{PgPool, Row};
use uuid::Uuid;

use crate::PgStore;

pub const MAX_AVATAR_BYTES: usize = 256 * 1024;
const MAX_AVATAR_DIMENSION: u32 = 4096;

/// Raster image envelope. Public fields are revalidated at both DB boundaries.
/// Validation checks signatures, framing and header dimensions, not pixel decode.
pub struct AvatarImage {
    pub content_type: String,
    pub bytes: Vec<u8>,
}

impl AvatarImage {
    pub fn new(content_type: &str, bytes: Vec<u8>) -> Result<Self, ArchiveError> {
        validate_image(content_type, &bytes)?;
        Ok(Self {
            content_type: content_type.to_owned(),
            bytes,
        })
    }
}

impl PgStore {
    /// Read only the cached author of this currently authorized message.
    /// Missing, changed, or unauthorized messages and absent caches are 404s.
    pub async fn message_avatar(
        &self,
        auth: &AuthContext,
        workspace_id: Uuid,
        message_id: Uuid,
    ) -> Result<AvatarImage, ArchiveError> {
        let message = self.message(auth, workspace_id, message_id).await?;
        let row = sqlx::query(
            "SELECT avatar_content_type, avatar_bytes
             FROM public.slack_users
             WHERE workspace_id = $1 AND slack_user_id = $2
               AND avatar_content_type IS NOT NULL AND avatar_bytes IS NOT NULL
               AND avatar_fetched_at IS NOT NULL",
        )
        .bind(workspace_id)
        .bind(&message.author.slack_user_id)
        .fetch_optional(self.pool())
        .await
        .map_err(|_| ArchiveError::Unavailable)?
        .ok_or(ArchiveError::NotFound)?;
        let content_type: String = row
            .try_get("avatar_content_type")
            .map_err(|_| ArchiveError::Unavailable)?;
        let bytes: Vec<u8> = row
            .try_get("avatar_bytes")
            .map_err(|_| ArchiveError::Unavailable)?;
        let image =
            AvatarImage::new(&content_type, bytes).map_err(|_| ArchiveError::Unavailable)?;

        // A second fresh message lookup rechecks membership, account, workspace,
        // collection policy and message visibility after the cache read.
        let current = self.message(auth, workspace_id, message_id).await?;
        if current.author.slack_user_id != message.author.slack_user_id
            || current.channel_id != message.channel_id
        {
            return Err(ArchiveError::NotFound);
        }
        Ok(image)
    }
}

/// Existing authors in exactly this enabled collection, absent/oldest cache first.
/// Only Slack IDs leave this query; no message body or profile name is selected.
pub async fn candidates(
    pool: &PgPool,
    workspace_id: Uuid,
    channel_id: Uuid,
    team_id: &str,
    limit: u32,
) -> Result<Vec<String>, ArchiveError> {
    if !(1..=MAX_CANDIDATE_LIMIT).contains(&limit) {
        return Err(ArchiveError::InvalidInput("invalid_avatar_limit"));
    }
    sqlx::query_scalar::<_, String>(
        "SELECT u.slack_user_id
         FROM public.slack_users u
         WHERE u.workspace_id = $1
           AND (u.avatar_bytes IS NULL OR u.avatar_fetched_at < now() - interval '24 hours')
           AND EXISTS (
             SELECT 1 FROM public.messages m
             JOIN public.workspaces w ON w.id = m.workspace_id
             JOIN public.channels c ON c.workspace_id = m.workspace_id AND c.id = m.channel_id
             JOIN public.collection_targets ct ON ct.workspace_id = c.workspace_id AND ct.channel_id = c.id
             WHERE m.workspace_id = u.workspace_id AND m.channel_id = $2
               AND m.author_slack_user_id = u.slack_user_id AND m.state = 'visible'
               AND w.slack_team_id = $3 AND m.source_team_id = $3 AND w.state = 'enabled'
               AND m.source_channel_id = c.slack_channel_id
               AND c.collected AND c.kind = 'public' AND ct.enabled
               AND NOT EXISTS (
                 SELECT 1 FROM public.deletion_tombstones t
                 WHERE t.workspace_id = m.workspace_id AND t.channel_id = m.channel_id
                   AND t.source_ts = m.source_ts
               )
           )
         ORDER BY u.avatar_fetched_at ASC NULLS FIRST, u.slack_user_id ASC
         LIMIT $4",
    )
    .bind(workspace_id)
    .bind(channel_id)
    .bind(team_id)
    .bind(i64::from(limit))
    .fetch_all(pool)
    .await
    .map_err(|_| ArchiveError::Unavailable)
}

/// Largest per-cycle candidate count accepted from any configuration.
pub const MAX_CANDIDATE_LIMIT: u32 = 200;
/// Suppression after a user has no usable image (scope/image rejection).
pub const RETRY_NO_IMAGE_SECONDS: i64 = 24 * 60 * 60;
/// Suppression after a transient transport or response failure.
pub const RETRY_TRANSIENT_SECONDS: i64 = 60 * 60;

/// Workspace-wide candidates (configuration version 3): authors of visible,
/// non-tombstoned messages in any enabled collected channel of this workspace.
/// Unsaved authors come first, then the most recently posting authors. Deleted,
/// bot, suppressed (`avatar_retry_after` in the future) and fresh (<24h) authors
/// are excluded. Only Slack IDs leave this query.
pub async fn workspace_candidates(
    pool: &PgPool,
    workspace_id: Uuid,
    team_id: &str,
    limit: u32,
) -> Result<Vec<String>, ArchiveError> {
    if !(1..=MAX_CANDIDATE_LIMIT).contains(&limit) {
        return Err(ArchiveError::InvalidInput("invalid_avatar_limit"));
    }
    workspace_candidate_rows(pool, workspace_id, team_id, None, i64::from(limit)).await
}

/// Single-author recheck for the workspace candidate policy. One bounded query
/// per author, not a re-run of the whole cycle list.
pub async fn is_workspace_candidate(
    pool: &PgPool,
    workspace_id: Uuid,
    team_id: &str,
    slack_user_id: &str,
) -> Result<bool, ArchiveError> {
    let rows =
        workspace_candidate_rows(pool, workspace_id, team_id, Some(slack_user_id), 1).await?;
    Ok(!rows.is_empty())
}

async fn workspace_candidate_rows(
    pool: &PgPool,
    workspace_id: Uuid,
    team_id: &str,
    slack_user_id: Option<&str>,
    limit: i64,
) -> Result<Vec<String>, ArchiveError> {
    sqlx::query_scalar::<_, String>(
        "SELECT u.slack_user_id
         FROM public.slack_users u
         JOIN public.workspaces w ON w.id = u.workspace_id
         JOIN LATERAL (
           SELECT max(m.created_at) AS last_posted_at
           FROM public.messages m
           JOIN public.channels c ON c.workspace_id = m.workspace_id AND c.id = m.channel_id
           JOIN public.collection_targets ct ON ct.workspace_id = c.workspace_id AND ct.channel_id = c.id
           WHERE m.workspace_id = u.workspace_id
             AND m.author_slack_user_id = u.slack_user_id
             AND m.state = 'visible'
             AND m.source_team_id = $2
             AND m.source_channel_id = c.slack_channel_id
             AND c.collected AND c.kind = 'public' AND ct.enabled
             AND NOT EXISTS (
               SELECT 1 FROM public.deletion_tombstones t
               WHERE t.workspace_id = m.workspace_id AND t.channel_id = m.channel_id
                 AND t.source_ts = m.source_ts
             )
         ) p ON p.last_posted_at IS NOT NULL
         WHERE u.workspace_id = $1
           AND w.slack_team_id = $2 AND w.state = 'enabled'
           AND NOT u.deleted AND u.bot_id IS NULL
           AND (u.avatar_bytes IS NULL OR u.avatar_fetched_at < now() - interval '24 hours')
           AND (u.avatar_retry_after IS NULL OR u.avatar_retry_after <= now())
           AND ($3::text IS NULL OR u.slack_user_id = $3)
         ORDER BY (u.avatar_bytes IS NULL) DESC, p.last_posted_at DESC, u.slack_user_id ASC
         LIMIT $4",
    )
    .bind(workspace_id)
    .bind(team_id)
    .bind(slack_user_id)
    .bind(limit)
    .fetch_all(pool)
    .await
    .map_err(|_| ArchiveError::Unavailable)
}

/// Suppress retries of one author for `seconds` after a failed or empty fetch.
/// Writes only `avatar_retry_after`; the cache columns are untouched.
pub async fn suppress_avatar_retry(
    pool: &PgPool,
    workspace_id: Uuid,
    slack_user_id: &str,
    seconds: i64,
) -> Result<(), ArchiveError> {
    sqlx::query(
        "UPDATE public.slack_users
         SET avatar_retry_after = clock_timestamp() + ($3::bigint * interval '1 second')
         WHERE workspace_id = $1 AND slack_user_id = $2",
    )
    .bind(workspace_id)
    .bind(slack_user_id)
    .bind(seconds)
    .execute(pool)
    .await
    .map_err(|_| ArchiveError::Unavailable)?;
    Ok(())
}

/// Store an image for an author that is still a workspace candidate (version 3).
/// Holds the admission lock and the channel lock of every enabled collected
/// channel in the workspace, taken in sorted order, before the final READ
/// COMMITTED check. `false` means the author is no longer in scope; nothing is
/// written then.
pub async fn store_workspace_avatar(
    pool: &PgPool,
    workspace_id: Uuid,
    team_id: &str,
    slack_user_id: &str,
    image: &AvatarImage,
) -> Result<bool, ArchiveError> {
    validate_image(&image.content_type, &image.bytes)?;
    let mut tx = pool.begin().await.map_err(|_| ArchiveError::Unavailable)?;
    for statement in [
        "SET TRANSACTION ISOLATION LEVEL READ COMMITTED",
        "SET LOCAL lock_timeout = '2s'",
        "SET LOCAL statement_timeout = '5s'",
        "SET LOCAL idle_in_transaction_session_timeout = '5s'",
    ] {
        sqlx::query(statement)
            .execute(&mut *tx)
            .await
            .map_err(|_| ArchiveError::Unavailable)?;
    }
    let channels: Vec<String> = sqlx::query_scalar(
        "SELECT c.slack_channel_id
         FROM public.channels c
         JOIN public.collection_targets ct ON ct.workspace_id = c.workspace_id AND ct.channel_id = c.id
         WHERE c.workspace_id = $1 AND c.collected AND c.kind = 'public' AND ct.enabled
         ORDER BY c.slack_channel_id",
    )
    .bind(workspace_id)
    .fetch_all(&mut *tx)
    .await
    .map_err(|_| ArchiveError::Unavailable)?;
    for source_channel_id in &channels {
        sqlx::query(
            "SELECT pg_catalog.pg_advisory_xact_lock(
               pg_catalog.hashtextextended('channel:' || $1::text || ':' || $2, 0))",
        )
        .bind(workspace_id)
        .bind(source_channel_id)
        .execute(&mut *tx)
        .await
        .map_err(|_| ArchiveError::Unavailable)?;
    }
    sqlx::query("SELECT pg_catalog.pg_advisory_xact_lock(1836217138, 120012)")
        .execute(&mut *tx)
        .await
        .map_err(|_| ArchiveError::Unavailable)?;

    let result = sqlx::query(
        "UPDATE public.slack_users u
         SET avatar_content_type = $4, avatar_bytes = $5,
             avatar_fetched_at = clock_timestamp(), avatar_retry_after = NULL
         WHERE u.workspace_id = $1 AND u.slack_user_id = $3
           AND NOT u.deleted AND u.bot_id IS NULL
           AND EXISTS (
             SELECT 1 FROM public.messages m
             JOIN public.workspaces w ON w.id = m.workspace_id
             JOIN public.channels c ON c.workspace_id = m.workspace_id AND c.id = m.channel_id
             JOIN public.collection_targets ct ON ct.workspace_id = c.workspace_id AND ct.channel_id = c.id
             WHERE m.workspace_id = u.workspace_id
               AND m.author_slack_user_id = u.slack_user_id AND m.state = 'visible'
               AND w.slack_team_id = $2 AND m.source_team_id = $2 AND w.state = 'enabled'
               AND m.source_channel_id = c.slack_channel_id
               AND c.collected AND c.kind = 'public' AND ct.enabled
               AND NOT EXISTS (
                 SELECT 1 FROM public.deletion_tombstones t
                 WHERE t.workspace_id = m.workspace_id AND t.channel_id = m.channel_id
                   AND t.source_ts = m.source_ts
               )
           )",
    )
    .bind(workspace_id)
    .bind(team_id)
    .bind(slack_user_id)
    .bind(&image.content_type)
    .bind(&image.bytes)
    .execute(&mut *tx)
    .await
    .map_err(|_| ArchiveError::Unavailable)?;
    tx.commit().await.map_err(|_| ArchiveError::Unavailable)?;
    Ok(result.rows_affected() == 1)
}

/// Replace only the three cache columns of an existing, still-in-scope author.
/// `false` means the author/collection is no longer a target. No upsert occurs.
///
/// Channel serialization matches PgStore ingestion/purge; the admission lock
/// matches the policy DML triggers in migrations 0012/0013. Acquire both before
/// the final READ COMMITTED UPDATE so its fresh scope stays stable until commit.
/// Direct administrative message DML must honor the same channel lock; as with
/// existing admission, DDL/TRUNCATE requires a quiescent runtime.
pub async fn store_avatar(
    pool: &PgPool,
    workspace_id: Uuid,
    channel_id: Uuid,
    team_id: &str,
    slack_user_id: &str,
    image: &AvatarImage,
) -> Result<bool, ArchiveError> {
    validate_image(&image.content_type, &image.bytes)?;
    let mut tx = pool.begin().await.map_err(|_| ArchiveError::Unavailable)?;
    for statement in [
        "SET TRANSACTION ISOLATION LEVEL READ COMMITTED",
        "SET LOCAL lock_timeout = '2s'",
        "SET LOCAL statement_timeout = '5s'",
        "SET LOCAL idle_in_transaction_session_timeout = '5s'",
    ] {
        sqlx::query(statement)
            .execute(&mut *tx)
            .await
            .map_err(|_| ArchiveError::Unavailable)?;
    }
    let source_channel_id = sqlx::query_scalar::<_, String>(
        "SELECT slack_channel_id FROM public.channels WHERE workspace_id = $1 AND id = $2",
    )
    .bind(workspace_id)
    .bind(channel_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(|_| ArchiveError::Unavailable)?;
    let Some(source_channel_id) = source_channel_id else {
        tx.rollback().await.map_err(|_| ArchiveError::Unavailable)?;
        return Ok(false);
    };
    sqlx::query(
        "SELECT pg_catalog.pg_advisory_xact_lock(
           pg_catalog.hashtextextended('channel:' || $1::text || ':' || $2, 0))",
    )
    .bind(workspace_id)
    .bind(&source_channel_id)
    .execute(&mut *tx)
    .await
    .map_err(|_| ArchiveError::Unavailable)?;
    sqlx::query("SELECT pg_catalog.pg_advisory_xact_lock(1836217138, 120012)")
        .execute(&mut *tx)
        .await
        .map_err(|_| ArchiveError::Unavailable)?;

    let result = sqlx::query(
        "UPDATE public.slack_users u
         SET avatar_content_type = $5, avatar_bytes = $6,
             avatar_fetched_at = clock_timestamp(), avatar_retry_after = NULL
         WHERE u.workspace_id = $1 AND u.slack_user_id = $4
           AND EXISTS (
             SELECT 1 FROM public.messages m
             JOIN public.workspaces w ON w.id = m.workspace_id
             JOIN public.channels c ON c.workspace_id = m.workspace_id AND c.id = m.channel_id
             JOIN public.collection_targets ct ON ct.workspace_id = c.workspace_id AND ct.channel_id = c.id
             WHERE m.workspace_id = u.workspace_id AND m.channel_id = $2
               AND m.author_slack_user_id = u.slack_user_id AND m.state = 'visible'
               AND w.slack_team_id = $3 AND m.source_team_id = $3 AND w.state = 'enabled'
               AND m.source_channel_id = c.slack_channel_id AND c.slack_channel_id = $7
               AND c.collected AND c.kind = 'public' AND ct.enabled
               AND NOT EXISTS (
                 SELECT 1 FROM public.deletion_tombstones t
                 WHERE t.workspace_id = m.workspace_id AND t.channel_id = m.channel_id
                   AND t.source_ts = m.source_ts
               )
           )",
    )
    .bind(workspace_id)
    .bind(channel_id)
    .bind(team_id)
    .bind(slack_user_id)
    .bind(&image.content_type)
    .bind(&image.bytes)
    .bind(&source_channel_id)
    .execute(&mut *tx)
    .await
    .map_err(|_| ArchiveError::Unavailable)?;
    tx.commit().await.map_err(|_| ArchiveError::Unavailable)?;
    Ok(result.rows_affected() == 1)
}

fn validate_image(content_type: &str, bytes: &[u8]) -> Result<(), ArchiveError> {
    if bytes.is_empty() || bytes.len() > MAX_AVATAR_BYTES {
        return Err(ArchiveError::InvalidInput("invalid_avatar_size"));
    }
    let dimensions = match content_type {
        "image/png" => png_dimensions(bytes),
        "image/jpeg" => jpeg_dimensions(bytes),
        "image/gif" => gif_dimensions(bytes),
        "image/webp" => webp_dimensions(bytes),
        _ => return Err(ArchiveError::InvalidInput("invalid_avatar_content_type")),
    };
    let (width, height) = dimensions.ok_or(ArchiveError::InvalidInput("invalid_avatar_image"))?;
    if width == 0 || height == 0 || width > MAX_AVATAR_DIMENSION || height > MAX_AVATAR_DIMENSION {
        return Err(ArchiveError::InvalidInput("invalid_avatar_dimensions"));
    }
    Ok(())
}

fn png_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    if !bytes.starts_with(b"\x89PNG\r\n\x1a\n")
        || bytes.get(8..16)? != b"\0\0\0\rIHDR"
        || bytes.len() < 45
    {
        return None;
    }
    let dimensions = (be32(bytes.get(16..20)?)?, be32(bytes.get(20..24)?)?);
    let mut offset = 33;
    let mut has_data = false;
    while offset < bytes.len() {
        let length = usize::try_from(be32(bytes.get(offset..offset + 4)?)?).ok()?;
        let kind = bytes.get(offset + 4..offset + 8)?;
        let end = offset.checked_add(12)?.checked_add(length)?;
        bytes.get(offset..end)?;
        if kind == b"IEND" {
            return (length == 0 && has_data && end == bytes.len()).then_some(dimensions);
        }
        if kind == b"IDAT" && length > 0 {
            has_data = true;
        }
        offset = end;
    }
    None
}

fn gif_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    if !(bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a"))
        || bytes.len() < 14
        || bytes.last() != Some(&0x3b)
    {
        return None;
    }
    Some((le16(bytes.get(6..8)?)?, le16(bytes.get(8..10)?)?))
}

fn jpeg_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    if !bytes.starts_with(&[0xff, 0xd8]) || !bytes.ends_with(&[0xff, 0xd9]) {
        return None;
    }
    let mut offset = 2;
    let mut dimensions = None;
    while offset < bytes.len() {
        if *bytes.get(offset)? != 0xff {
            return None;
        }
        while *bytes.get(offset)? == 0xff {
            offset += 1;
        }
        let marker = *bytes.get(offset)?;
        offset += 1;
        if marker == 0 || marker == 0xd8 || marker == 0xd9 || (0xd0..=0xd7).contains(&marker) {
            return None;
        }
        if marker == 0x01 {
            continue;
        }
        let length = usize::from(u16::from_be_bytes(
            bytes.get(offset..offset + 2)?.try_into().ok()?,
        ));
        if length < 2 {
            return None;
        }
        let segment = bytes.get(offset..offset.checked_add(length)?)?;
        if matches!(marker, 0xc0..=0xc3 | 0xc5..=0xc7 | 0xc9..=0xcb | 0xcd..=0xcf) {
            let components = usize::from(*segment.get(7)?);
            if !(1..=4).contains(&components) || length != 8 + 3 * components {
                return None;
            }
            let height = u32::from(u16::from_be_bytes(segment.get(3..5)?.try_into().ok()?));
            let width = u32::from(u16::from_be_bytes(segment.get(5..7)?.try_into().ok()?));
            if dimensions.replace((width, height)).is_some() {
                return None;
            }
        }
        if marker == 0xda {
            return (length >= 6 && offset + length < bytes.len() - 2)
                .then_some(dimensions)
                .flatten();
        }
        offset += length;
    }
    None
}

fn webp_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    if !bytes.starts_with(b"RIFF") || bytes.get(8..12)? != b"WEBP" {
        return None;
    }
    let declared = usize::try_from(le32(bytes.get(4..8)?)?).ok()?;
    if declared.checked_add(8)? != bytes.len() {
        return None;
    }
    let mut offset = 12;
    let mut dimensions = None;
    while offset < bytes.len() {
        let kind = bytes.get(offset..offset + 4)?;
        let length = usize::try_from(le32(bytes.get(offset + 4..offset + 8)?)?).ok()?;
        let end = offset.checked_add(8)?.checked_add(length)?;
        let data = bytes.get(offset + 8..end)?;
        if offset == 12 {
            dimensions = Some(match kind {
                b"VP8 " if data.get(3..6)? == b"\x9d\x01\x2a" && data[0] & 1 == 0 => (
                    le16(data.get(6..8)?)? & 0x3fff,
                    le16(data.get(8..10)?)? & 0x3fff,
                ),
                b"VP8L" if *data.first()? == 0x2f => {
                    let packed = le32(data.get(1..5)?)?;
                    if packed >> 29 != 0 {
                        return None;
                    }
                    ((packed & 0x3fff) + 1, ((packed >> 14) & 0x3fff) + 1)
                }
                b"VP8X" if length == 10 => {
                    (le24(data.get(4..7)?)? + 1, le24(data.get(7..10)?)? + 1)
                }
                _ => return None,
            });
        }
        offset = end.checked_add(length % 2)?;
        if offset > bytes.len() {
            return None;
        }
    }
    dimensions
}

fn be32(bytes: &[u8]) -> Option<u32> {
    Some(u32::from_be_bytes(bytes.try_into().ok()?))
}

fn le32(bytes: &[u8]) -> Option<u32> {
    Some(u32::from_le_bytes(bytes.try_into().ok()?))
}

fn le16(bytes: &[u8]) -> Option<u32> {
    Some(u32::from(u16::from_le_bytes(bytes.try_into().ok()?)))
}

fn le24(bytes: &[u8]) -> Option<u32> {
    let [a, b, c]: [u8; 3] = bytes.try_into().ok()?;
    Some(u32::from_le_bytes([a, b, c, 0]))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn gif() -> Vec<u8> {
        // Complete synthetic 1x1 GIF, including its color table and image data.
        b"GIF89a\x01\0\x01\0\x80\0\0\0\0\0\xff\xff\xff\x2c\0\0\0\0\x01\0\x01\0\0\x02\x02\x44\x01\0\x3b".to_vec()
    }

    #[test]
    fn raster_mime_must_match_and_active_formats_are_rejected() {
        assert!(AvatarImage::new("image/gif", gif()).is_ok());
        for mime in [
            "image/png",
            "image/jpeg",
            "image/webp",
            "image/svg+xml",
            "text/html",
            "image/gif; charset=utf-8",
        ] {
            assert!(AvatarImage::new(mime, gif()).is_err());
        }
        assert!(AvatarImage::new("image/png", b"<svg/>".to_vec()).is_err());
        assert!(AvatarImage::new("image/jpeg", vec![0xff, 0xd8, 0xff, 0xd9]).is_err());
    }

    #[test]
    fn bounds_are_inclusive_and_public_field_mutation_is_rejected() {
        let mut image = AvatarImage::new("image/gif", gif()).unwrap();
        image.bytes.resize(MAX_AVATAR_BYTES, 0);
        image.bytes[MAX_AVATAR_BYTES - 1] = 0x3b;
        assert!(validate_image(&image.content_type, &image.bytes).is_ok());
        image.bytes.push(0x3b);
        assert_eq!(
            validate_image(&image.content_type, &image.bytes),
            Err(ArchiveError::InvalidInput("invalid_avatar_size"))
        );
        assert!(AvatarImage::new("image/gif", Vec::new()).is_err());
        let mut large = gif();
        large[6..8].copy_from_slice(&4097_u16.to_le_bytes());
        assert!(AvatarImage::new("image/gif", large).is_err());
        let mut zero = gif();
        zero[8..10].copy_from_slice(&0_u16.to_le_bytes());
        assert!(AvatarImage::new("image/gif", zero).is_err());
        image.content_type = "text/html".to_owned();
        image.bytes = gif();
        assert!(validate_image(&image.content_type, &image.bytes).is_err());
    }

    #[test]
    fn png_jpeg_and_webp_headers_check_dimensions_and_envelopes() {
        // Synthetic envelopes exercise header validation, not pixel decoding.
        let mut png = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR".to_vec();
        png.extend_from_slice(&1_u32.to_be_bytes());
        png.extend_from_slice(&1_u32.to_be_bytes());
        png.extend_from_slice(b"\x08\x06\0\0\0\0\0\0\0");
        png.extend_from_slice(b"\0\0\0\x01IDAT\0\0\0\0\0");
        png.extend_from_slice(b"\0\0\0\0IEND\0\0\0\0");
        assert!(AvatarImage::new("image/png", png.clone()).is_ok());
        png[16..20].copy_from_slice(&4097_u32.to_be_bytes());
        assert!(AvatarImage::new("image/png", png).is_err());

        let mut jpeg = vec![
            0xff, 0xd8, 0xff, 0xc0, 0, 11, 8, 0, 1, 0, 1, 1, 1, 0x11, 0, 0xff, 0xda, 0, 8, 1, 1, 0,
            0, 63, 0, 1, 0xff, 0xd9,
        ];
        assert!(AvatarImage::new("image/jpeg", jpeg.clone()).is_ok());
        jpeg[9..11].copy_from_slice(&4097_u16.to_be_bytes());
        assert!(AvatarImage::new("image/jpeg", jpeg).is_err());

        for (kind, data) in [
            (*b"VP8 ", vec![0, 0, 0, 0x9d, 1, 0x2a, 1, 0, 1, 0]),
            (*b"VP8L", vec![0x2f, 0, 0, 0, 0]),
            (*b"VP8X", vec![0, 0, 0, 0, 0, 0, 0, 0, 0, 0]),
        ] {
            let mut webp = b"RIFF".to_vec();
            let length = data.len() as u32;
            webp.extend_from_slice(&(12 + length + length % 2).to_le_bytes());
            webp.extend_from_slice(b"WEBP");
            webp.extend_from_slice(&kind);
            webp.extend_from_slice(&length.to_le_bytes());
            webp.extend_from_slice(&data);
            if !length.is_multiple_of(2) {
                webp.push(0);
            }
            assert!(AvatarImage::new("image/webp", webp.clone()).is_ok());
            webp.pop();
            assert!(AvatarImage::new("image/webp", webp).is_err());
        }
    }

    #[test]
    fn short_or_overflowing_headers_fail_without_panicking() {
        for mime in ["image/png", "image/jpeg", "image/gif", "image/webp"] {
            for length in 0..48 {
                assert!(AvatarImage::new(mime, vec![0xff; length]).is_err());
            }
        }
        let webp = b"RIFF\xff\xff\xff\xffWEBPVP8X\xff\xff\xff\xff".to_vec();
        assert!(AvatarImage::new("image/webp", webp).is_err());
        let png = b"\x89PNG\r\n\x1a\n\xff\xff\xff\xffIHDR".to_vec();
        assert!(AvatarImage::new("image/png", png).is_err());
    }
}
