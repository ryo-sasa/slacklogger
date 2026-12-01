//! Account details for the identity bound to an authenticated browser session.
//! The HTTP layer must authenticate the session before and after materializing
//! these responses. This is not an arbitrary Slack user/profile lookup.

use archive_auth::session::BrowserSessionPrincipal;
use archive_core::ArchiveError;
use serde::Serialize;
use sqlx::Row;
use uuid::Uuid;

use crate::{PgStore, avatars::AvatarImage};

/// Names come from the stored Slack metadata, not the archive principal label.
/// No email, remote image URL, or authentication credential is returned.
#[derive(Serialize)]
pub struct BrowserAccount {
    pub workspace_id: Uuid,
    pub team_id: String,
    pub user_id: String,
    pub display_name: String,
    pub workspace_name: String,
    pub avatar_available: bool,
}

// All three IDs are supplied by the authenticated session, never a request
// parameter. Repeat the identity admission predicates before reading metadata.
const ACCOUNT_SCOPE: &str = "
    FROM public.slack_identity_links l
    JOIN public.principals p ON p.id = l.principal_id
    JOIN public.workspaces w ON w.id = l.workspace_id
    JOIN public.slack_users u ON u.workspace_id = l.workspace_id
        AND u.slack_user_id = l.slack_user_id
    JOIN public.browser_login_policies a ON a.slack_identity_link_id = l.id
    WHERE l.principal_id = $1 AND l.workspace_id = $2 AND l.id = $3
        AND p.status = 'enabled' AND w.state = 'enabled' AND a.enabled
        AND l.verified_at <= clock_timestamp() AND NOT u.deleted AND u.bot_id IS NULL
        AND NOT EXISTS (SELECT 1 FROM public.slack_identity_links other
            WHERE other.principal_id = l.principal_id
                AND other.workspace_id = l.workspace_id AND other.id <> l.id)";

impl PgStore {
    pub async fn browser_account(
        &self,
        session: &BrowserSessionPrincipal,
    ) -> Result<BrowserAccount, ArchiveError> {
        let statement = format!(
            "SELECT w.slack_team_id, u.slack_user_id,
                COALESCE(NULLIF(btrim(u.display_name), ''), u.slack_user_id) AS display_name,
                COALESCE(NULLIF(btrim(w.display_name), ''), w.slack_team_id) AS workspace_name,
                (u.avatar_content_type IS NOT NULL AND u.avatar_bytes IS NOT NULL
                    AND u.avatar_fetched_at IS NOT NULL) AS avatar_available
             {ACCOUNT_SCOPE}"
        );
        let row = sqlx::query(&statement)
            .bind(session.principal_id)
            .bind(session.workspace_id)
            .bind(session.identity_link_id)
            .fetch_optional(self.pool())
            .await
            .map_err(|_| ArchiveError::Unavailable)?
            .ok_or(ArchiveError::Unauthenticated)?;
        Ok(BrowserAccount {
            workspace_id: session.workspace_id,
            team_id: row
                .try_get("slack_team_id")
                .map_err(|_| ArchiveError::Unavailable)?,
            user_id: row
                .try_get("slack_user_id")
                .map_err(|_| ArchiveError::Unavailable)?,
            display_name: row
                .try_get("display_name")
                .map_err(|_| ArchiveError::Unavailable)?,
            workspace_name: row
                .try_get("workspace_name")
                .map_err(|_| ArchiveError::Unavailable)?,
            avatar_available: row
                .try_get("avatar_available")
                .map_err(|_| ArchiveError::Unavailable)?,
        })
    }

    /// Serve only this session's cached portrait. No Slack request or cache write
    /// occurs here; absent caches use the UI's initials fallback.
    pub async fn browser_account_avatar(
        &self,
        session: &BrowserSessionPrincipal,
    ) -> Result<AvatarImage, ArchiveError> {
        let statement = format!(
            "SELECT u.avatar_content_type, u.avatar_bytes,
                u.avatar_fetched_at IS NOT NULL AS fetched {ACCOUNT_SCOPE}"
        );
        let row = sqlx::query(&statement)
            .bind(session.principal_id)
            .bind(session.workspace_id)
            .bind(session.identity_link_id)
            .fetch_optional(self.pool())
            .await
            .map_err(|_| ArchiveError::Unavailable)?
            .ok_or(ArchiveError::Unauthenticated)?;
        let content_type: Option<String> = row
            .try_get("avatar_content_type")
            .map_err(|_| ArchiveError::Unavailable)?;
        let bytes: Option<Vec<u8>> = row
            .try_get("avatar_bytes")
            .map_err(|_| ArchiveError::Unavailable)?;
        let fetched: bool = row
            .try_get("fetched")
            .map_err(|_| ArchiveError::Unavailable)?;
        match (content_type, bytes, fetched) {
            (Some(content_type), Some(bytes), true) => {
                AvatarImage::new(&content_type, bytes).map_err(|_| ArchiveError::Unavailable)
            }
            _ => Err(ArchiveError::NotFound),
        }
    }
}
