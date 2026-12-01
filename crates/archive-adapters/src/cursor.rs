use archive_core::ArchiveError;
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use chrono::{Duration, Utc};
use hmac::{Hmac, Mac};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use uuid::Uuid;

type HmacSha256 = Hmac<Sha256>;

const CURSOR_VERSION: u8 = 1;
const CURSOR_TTL_SECS: i64 = 3600;

#[derive(Debug, Clone, Eq, PartialEq)]
pub(crate) struct Cursor {
    pub kind: String,
    pub principal_id: Uuid,
    pub workspace_id: Uuid,
    pub channel_id: Option<Uuid>,
    pub message_id: Option<Uuid>,
    pub policy_epoch: i64,
    pub filter_hash: String,
    pub expires_at: i64,
    pub sort_key: String,
    pub sort_id: Uuid,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct CursorBody {
    v: u8,
    k: String,
    p: Uuid,
    w: Uuid,
    c: Option<Uuid>,
    m: Option<Uuid>,
    e: i64,
    f: String,
    x: i64,
    s: String,
    i: Uuid,
}

pub(crate) fn filter_hash(value: &str) -> String {
    filter_hash_bytes(value.as_bytes())
}

pub(crate) fn filter_hash_bytes(value: &[u8]) -> String {
    let digest = Sha256::digest(value);
    URL_SAFE_NO_PAD.encode(digest)
}

pub(crate) fn encode(key: &[u8], cursor: Cursor) -> Result<String, ArchiveError> {
    let body = CursorBody {
        v: CURSOR_VERSION,
        k: cursor.kind,
        p: cursor.principal_id,
        w: cursor.workspace_id,
        c: cursor.channel_id,
        m: cursor.message_id,
        e: cursor.policy_epoch,
        f: cursor.filter_hash,
        x: cursor.expires_at,
        s: cursor.sort_key,
        i: cursor.sort_id,
    };
    let encoded_body = serde_json::to_vec(&body).map_err(|_| ArchiveError::Internal)?;
    let mut mac = HmacSha256::new_from_slice(key).map_err(|_| ArchiveError::Internal)?;
    mac.update(&encoded_body);
    let signature = mac.finalize().into_bytes();
    Ok(format!(
        "{}.{}",
        URL_SAFE_NO_PAD.encode(encoded_body),
        URL_SAFE_NO_PAD.encode(signature)
    ))
}

// Cursor construction keeps every scope and ordering component explicit so a
// caller cannot accidentally omit a field from the signed contract.
#[allow(clippy::too_many_arguments)]
pub(crate) fn fresh(
    kind: impl Into<String>,
    principal_id: Uuid,
    workspace_id: Uuid,
    channel_id: Option<Uuid>,
    message_id: Option<Uuid>,
    policy_epoch: i64,
    filter_hash: String,
    sort_key: impl Into<String>,
    sort_id: Uuid,
) -> Cursor {
    Cursor {
        kind: kind.into(),
        principal_id,
        workspace_id,
        channel_id,
        message_id,
        policy_epoch,
        filter_hash,
        expires_at: (Utc::now() + Duration::seconds(CURSOR_TTL_SECS)).timestamp(),
        sort_key: sort_key.into(),
        sort_id,
    }
}

// Verification likewise receives the expected authorization scope and
// filter independently; grouping these values would obscure the MAC-bound
// comparison at this security boundary.
#[allow(clippy::too_many_arguments)]
pub(crate) fn decode(
    key: &[u8],
    raw: &str,
    expected_kind: &str,
    principal_id: Uuid,
    workspace_id: Uuid,
    channel_id: Option<Uuid>,
    message_id: Option<Uuid>,
    policy_epoch: i64,
    expected_filter_hash: &str,
) -> Result<Cursor, ArchiveError> {
    let (body_part, sig_part) = raw
        .split_once('.')
        .ok_or(ArchiveError::InvalidInput("invalid_cursor"))?;
    let body_bytes = URL_SAFE_NO_PAD
        .decode(body_part)
        .map_err(|_| ArchiveError::InvalidInput("invalid_cursor"))?;
    let signature = URL_SAFE_NO_PAD
        .decode(sig_part)
        .map_err(|_| ArchiveError::InvalidInput("invalid_cursor"))?;
    let mut mac = HmacSha256::new_from_slice(key).map_err(|_| ArchiveError::Internal)?;
    mac.update(&body_bytes);
    mac.verify_slice(&signature)
        .map_err(|_| ArchiveError::InvalidInput("invalid_cursor"))?;
    let body: CursorBody = serde_json::from_slice(&body_bytes)
        .map_err(|_| ArchiveError::InvalidInput("invalid_cursor"))?;
    if body.v != CURSOR_VERSION
        || body.k != expected_kind
        || body.p != principal_id
        || body.w != workspace_id
        || body.c != channel_id
        || body.m != message_id
        || body.f != expected_filter_hash
    {
        return Err(ArchiveError::InvalidInput("invalid_cursor"));
    }
    if body.x <= Utc::now().timestamp() {
        return Err(ArchiveError::CursorStale);
    }
    if body.e != policy_epoch {
        return Err(ArchiveError::CursorStale);
    }
    Ok(Cursor {
        kind: body.k,
        principal_id: body.p,
        workspace_id: body.w,
        channel_id: body.c,
        message_id: body.m,
        policy_epoch: body.e,
        filter_hash: body.f,
        expires_at: body.x,
        sort_key: body.s,
        sort_id: body.i,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cursor_is_bound_to_principal_resource_policy_and_filter() {
        let key = [7_u8; 32];
        let principal = Uuid::from_u128(1);
        let workspace = Uuid::from_u128(2);
        let channel = Uuid::from_u128(3);
        let filter = filter_hash("messages:created_at,id");
        let raw = encode(
            &key,
            fresh(
                "messages",
                principal,
                workspace,
                Some(channel),
                None,
                9,
                filter.clone(),
                "2026-01-01T00:00:00Z",
                Uuid::from_u128(4),
            ),
        )
        .expect("cursor encoding");
        assert!(
            decode(
                &key,
                &raw,
                "messages",
                principal,
                workspace,
                Some(channel),
                None,
                9,
                &filter,
            )
            .is_ok()
        );
        assert_eq!(
            decode(
                &key,
                &raw,
                "messages",
                Uuid::from_u128(10),
                workspace,
                Some(channel),
                None,
                9,
                &filter,
            ),
            Err(ArchiveError::InvalidInput("invalid_cursor"))
        );
        assert_eq!(
            decode(
                &key,
                &raw,
                "messages",
                principal,
                workspace,
                Some(channel),
                None,
                10,
                &filter,
            ),
            Err(ArchiveError::CursorStale)
        );
    }
}
