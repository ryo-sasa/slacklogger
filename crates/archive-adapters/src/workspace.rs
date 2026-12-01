use archive_core::{ArchiveError, AuthContext};
use serde::Serialize;
use sqlx::Row;
use uuid::Uuid;

use crate::PgStore;

/// Maximum number of workspaces returned by the `/me` endpoint.
///
/// The query deliberately fetches one extra row.  A caller never receives a
/// silently truncated authorization set: if the bound is exceeded the
/// adapter returns `ArchiveError::Unavailable`, which the HTTP layer exposes
/// as a safe 503 envelope.
pub const MAX_AVAILABLE_WORKSPACES: i64 = 200;

/// A workspace that has at least one channel currently visible to the
/// authenticated principal.  Only the public workspace identity is exposed;
/// authorization details remain inside the adapter query.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct AvailableWorkspace {
    pub id: Uuid,
    pub display_name: String,
}

impl PgStore {
    /// Return the current workspace authorization set for `/me`.
    ///
    /// This is intentionally the same relational policy as `channels`: an
    /// enabled principal and workspace, a verified Slack identity, a live
    /// Slack user, a fresh active membership, an enabled collection target,
    /// and a known collected channel are all required.  `EXISTS` keeps a
    /// workspace unique even when a principal has multiple eligible channels.
    pub async fn available_workspaces(
        &self,
        auth: &AuthContext,
    ) -> Result<Vec<AvailableWorkspace>, ArchiveError> {
        let rows = sqlx::query(
            "SELECT w.id, w.display_name
             FROM workspaces w
             WHERE w.state = 'enabled'
               AND EXISTS (
                 SELECT 1
                 FROM principals p
                 JOIN slack_identity_links sil
                   ON sil.principal_id = p.id
                  AND sil.workspace_id = w.id
                  AND sil.verified_at IS NOT NULL
                 JOIN slack_users su
                   ON su.workspace_id = sil.workspace_id
                  AND su.slack_user_id = sil.slack_user_id
                  AND su.deleted = false
                 JOIN channels c
                   ON c.workspace_id = w.id
                  AND c.collected
                  AND public.channel_kind_admitted(c.workspace_id, c.kind)
                 JOIN collection_targets ct
                   ON ct.workspace_id = c.workspace_id
                  AND ct.channel_id = c.id
                  AND ct.enabled
                 JOIN memberships mem
                   ON mem.workspace_id = c.workspace_id
                  AND mem.channel_id = c.id
                  AND mem.slack_user_id = sil.slack_user_id
                 WHERE p.id = $1
                   AND p.status = 'enabled'
                   AND mem.state = 'active'
                   AND mem.fresh_until > now()
               )
             ORDER BY w.id ASC
             LIMIT $2",
        )
        .bind(auth.principal_id)
        .bind(MAX_AVAILABLE_WORKSPACES + 1)
        .fetch_all(self.pool())
        .await
        .map_err(|_| ArchiveError::Unavailable)?;

        if rows.len() as i64 > MAX_AVAILABLE_WORKSPACES {
            return Err(ArchiveError::Unavailable);
        }

        rows.into_iter()
            .map(|row| {
                Ok(AvailableWorkspace {
                    id: row.try_get("id").map_err(|_| ArchiveError::Unavailable)?,
                    display_name: row
                        .try_get("display_name")
                        .map_err(|_| ArchiveError::Unavailable)?,
                })
            })
            .collect()
    }
}
