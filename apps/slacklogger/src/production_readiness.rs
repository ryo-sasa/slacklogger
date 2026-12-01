//! Shared metadata checks after the CLI's fixed production DB/role/identity gate.
//! This module grants no access and does not admit a database connection. Its
//! separate entry points are selected by code, never a flag or environment value.
use sqlx::{Executor, Postgres};
use uuid::Uuid;

pub struct MetadataScope<'a> {
    pub principal_id: Uuid,
    pub workspace_id: Uuid,
    pub channel_id: Uuid,
    pub team_id: &'a str,
    pub slack_channel_id: &'a str,
    pub viewer: &'a str,
}

/// API and ledger retain the exclusive single-viewer contract.
pub async fn strict_metadata_ready<'e, E>(
    executor: E,
    scope: &MetadataScope<'_>,
) -> Result<bool, sqlx::Error>
where
    E: Executor<'e, Database = Postgres>,
{
    metadata_ready(executor, scope, false).await
}

/// Collection still requires the fixed viewer's live authority and sole target.
/// Other registered people and their sessions do not authorize collection and
/// must not interrupt it. All grant and collection-scope exclusions still apply.
pub async fn collector_metadata_ready<'e, E>(
    executor: E,
    scope: &MetadataScope<'_>,
) -> Result<bool, sqlx::Error>
where
    E: Executor<'e, Database = Postgres>,
{
    metadata_ready(executor, scope, true).await
}

async fn metadata_ready<'e, E>(
    executor: E,
    scope: &MetadataScope<'_>,
    collector: bool,
) -> Result<bool, sqlx::Error>
where
    E: Executor<'e, Database = Postgres>,
{
    sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM principals WHERE id=$1 AND status='enabled')
        AND ($7 OR NOT EXISTS (SELECT 1 FROM principals WHERE status='enabled' AND id<>$1))
        AND EXISTS (SELECT 1 FROM workspaces WHERE id=$2 AND slack_team_id=$4 AND state='enabled')
        AND NOT EXISTS (SELECT 1 FROM workspaces WHERE state='enabled' AND id<>$2)
        AND EXISTS (SELECT 1 FROM channels c JOIN collection_targets ct ON ct.workspace_id=c.workspace_id AND ct.channel_id=c.id
            WHERE c.workspace_id=$2 AND c.id=$3 AND c.slack_channel_id=$5 AND public.channel_kind_admitted(c.workspace_id, c.kind) AND NOT c.archived AND c.collected AND ct.enabled AND ct.approved_scope='messages')
        AND NOT EXISTS (SELECT 1 FROM channels WHERE collected AND (workspace_id<>$2 OR id<>$3))
        AND NOT EXISTS (SELECT 1 FROM collection_targets WHERE enabled AND (workspace_id<>$2 OR channel_id<>$3 OR approved_scope<>'messages'))
        AND EXISTS (SELECT 1 FROM slack_identity_links sil JOIN slack_users su ON su.workspace_id=sil.workspace_id AND su.slack_user_id=sil.slack_user_id
            WHERE sil.principal_id=$1 AND sil.workspace_id=$2 AND sil.slack_user_id=$6 AND sil.verified_at IS NOT NULL AND NOT su.deleted AND su.bot_id IS NULL)
        AND NOT EXISTS (SELECT 1 FROM slack_identity_links WHERE principal_id=$1 AND (workspace_id<>$2 OR slack_user_id<>$6))
        AND EXISTS (SELECT 1 FROM memberships WHERE workspace_id=$2 AND channel_id=$3 AND slack_user_id=$6 AND state='active' AND fresh_until>clock_timestamp())
        AND EXISTS (SELECT 1 FROM channel_grants cg JOIN channels c ON c.id=cg.channel_id WHERE cg.principal_id=$1 AND cg.channel_id=$3 AND c.workspace_id=$2 AND (cg.expires_at IS NULL OR cg.expires_at>clock_timestamp()))
        AND NOT EXISTS (SELECT 1 FROM channel_grants WHERE (expires_at IS NULL OR expires_at>clock_timestamp()) AND (principal_id<>$1 OR channel_id<>$3))
        AND ($7 OR NOT EXISTS (SELECT 1 FROM sessions WHERE revoked_at IS NULL AND expires_at>clock_timestamp() AND principal_id<>$1))",
    )
    .bind(scope.principal_id)
    .bind(scope.workspace_id)
    .bind(scope.channel_id)
    .bind(scope.team_id)
    .bind(scope.slack_channel_id)
    .bind(scope.viewer)
    .bind(collector)
    .fetch_one(executor)
    .await
}
