//! PostgreSQL persistence and fencing for `archive_sources` collector state.
//!
//! The planner/state machine lives exclusively in `archive-sources`. This
//! module stores that versioned, content-free state as JSONB and supplies the
//! persistent per-target fence/session lock required by its async traits.

use crate::store::PgStore;
use archive_core::ArchiveError;
use archive_sources::{
    COLLECTOR_STATE_VERSION, CollectorFence, CollectorPersistenceError, CollectorState,
    CollectorStateStore, CollectorTarget,
};
use async_trait::async_trait;
use sqlx::{Acquire, Postgres, Row, pool::PoolConnection};

/// Holds a channel-scoped PostgreSQL session advisory lock until released or
/// dropped, together with the monotonically increasing state-store fence.
/// The dedicated connection is marked close-on-drop so a cancelled task can
/// never return a live lock session to the shared pool.
pub struct CollectorSession {
    connection: Option<PoolConnection<Postgres>>,
    lock_key: String,
    fence: CollectorFence,
}

impl CollectorSession {
    pub const fn fence(&self) -> CollectorFence {
        self.fence
    }

    /// Explicitly unlock and close the pinned session. Drop also closes this
    /// connection, which releases the PostgreSQL session lock on cancellation.
    pub async fn release(mut self) -> Result<(), ArchiveError> {
        let Some(mut connection) = self.connection.take() else {
            return Ok(());
        };
        let unlocked =
            sqlx::query_scalar::<_, bool>("SELECT pg_advisory_unlock(hashtextextended($1, 0))")
                .bind(&self.lock_key)
                .fetch_one(&mut *connection)
                .await;
        let close_result = connection.close().await;
        match (unlocked, close_result) {
            (Ok(true), Ok(())) => Ok(()),
            (Ok(false), _) | (Err(_), _) | (_, Err(_)) => Err(ArchiveError::Unavailable),
        }
    }
}

impl PgStore {
    /// Acquire a non-blocking session lock for exactly one internal channel,
    /// increment its persistent fence epoch, and return both together. Source
    /// IDs are pinned in the DB row and a later remapping fails closed.
    pub async fn acquire_collector_session(
        &self,
        target: &CollectorTarget,
    ) -> Result<CollectorSession, ArchiveError> {
        target
            .validate()
            .map_err(|_| ArchiveError::InvalidInput("invalid_collector_target"))?;
        let lock_key = collector_lock_key(target);
        let mut connection = self
            .pool()
            .acquire()
            .await
            .map_err(|_| ArchiveError::Unavailable)?;
        connection.close_on_drop();
        let acquired =
            sqlx::query_scalar::<_, bool>("SELECT pg_try_advisory_lock(hashtextextended($1, 0))")
                .bind(&lock_key)
                .fetch_one(&mut *connection)
                .await
                .map_err(|_| ArchiveError::Unavailable)?;
        if !acquired {
            let _ = connection.close().await;
            return Err(ArchiveError::Conflict);
        }

        let mut tx = (&mut connection)
            .begin()
            .await
            .map_err(|_| ArchiveError::Unavailable)?;
        ensure_target_tx(&mut tx, target)
            .await
            .map_err(map_target_error)?;
        sqlx::query(
            "INSERT INTO collector_channel_state
                (workspace_id, channel_id, source_team_id, source_channel_id)
             VALUES ($1, $2, $3, $4)
             ON CONFLICT (workspace_id, channel_id) DO NOTHING",
        )
        .bind(target.workspace_id())
        .bind(target.channel_id())
        .bind(target.team_id())
        .bind(target.slack_channel_id())
        .execute(&mut *tx)
        .await
        .map_err(|_| ArchiveError::Unavailable)?;
        let epoch: i64 = sqlx::query_scalar(
            "UPDATE collector_channel_state
             SET fence_epoch = fence_epoch + 1, updated_at = clock_timestamp()
             WHERE workspace_id = $1 AND channel_id = $2
               AND source_team_id = $3 AND source_channel_id = $4
               AND fence_epoch < 9223372036854775807
             RETURNING fence_epoch",
        )
        .bind(target.workspace_id())
        .bind(target.channel_id())
        .bind(target.team_id())
        .bind(target.slack_channel_id())
        .fetch_optional(&mut *tx)
        .await
        .map_err(|_| ArchiveError::Unavailable)?
        .ok_or(ArchiveError::Conflict)?;
        tx.commit().await.map_err(|_| ArchiveError::Unavailable)?;
        let epoch = u64::try_from(epoch).map_err(|_| ArchiveError::Unavailable)?;
        let fence = CollectorFence::new(target, epoch).map_err(|_| ArchiveError::Unavailable)?;
        Ok(CollectorSession {
            connection: Some(connection),
            lock_key,
            fence,
        })
    }
}

#[async_trait]
impl CollectorStateStore for PgStore {
    async fn load(
        &mut self,
        target: &CollectorTarget,
        fence: CollectorFence,
    ) -> Result<Option<CollectorState>, CollectorPersistenceError> {
        validate_target(target)?;
        fence.ensure_bound_to(target)?;
        let mut tx = self
            .pool()
            .begin()
            .await
            .map_err(map_persistence_db_error)?;
        lock_state_tx(&mut tx, target).await?;
        ensure_target_tx(&mut tx, target).await?;
        let row = sqlx::query(
            "SELECT source_team_id, source_channel_id, fence_epoch,
                    state_version, state_json
             FROM collector_channel_state
             WHERE workspace_id = $1 AND channel_id = $2
             FOR SHARE",
        )
        .bind(target.workspace_id())
        .bind(target.channel_id())
        .fetch_optional(&mut *tx)
        .await
        .map_err(map_persistence_db_error)?
        .ok_or(CollectorPersistenceError::StaleFence)?;
        validate_row_target(&row, target)?;
        let stored_epoch: i64 = row
            .try_get("fence_epoch")
            .map_err(|_| CollectorPersistenceError::Unavailable)?;
        if u64::try_from(stored_epoch).ok() != Some(fence.epoch()) {
            return Err(CollectorPersistenceError::StaleFence);
        }
        let version: Option<i16> = row
            .try_get("state_version")
            .map_err(|_| CollectorPersistenceError::Unavailable)?;
        let state_value: Option<serde_json::Value> = row
            .try_get("state_json")
            .map_err(|_| CollectorPersistenceError::Unavailable)?;
        let state = match (version, state_value) {
            (None, None) => None,
            (Some(version), Some(value))
                if [1, COLLECTOR_STATE_VERSION as i16].contains(&version) =>
            {
                let state: CollectorState = serde_json::from_value(value)
                    .map_err(|_| CollectorPersistenceError::InvalidState)?;
                state
                    .validate_for_target(target)
                    .map_err(|_| CollectorPersistenceError::InvalidState)?;
                Some(state)
            }
            _ => return Err(CollectorPersistenceError::InvalidState),
        };
        tx.commit().await.map_err(map_persistence_db_error)?;
        Ok(state)
    }

    async fn persist(
        &mut self,
        state: &CollectorState,
        fence: CollectorFence,
    ) -> Result<(), CollectorPersistenceError> {
        state
            .validate()
            .map_err(|_| CollectorPersistenceError::InvalidState)?;
        let target = state.target();
        validate_target(target)?;
        fence.ensure_bound_to(target)?;
        let state_value =
            serde_json::to_value(state).map_err(|_| CollectorPersistenceError::InvalidState)?;
        let epoch =
            i64::try_from(fence.epoch()).map_err(|_| CollectorPersistenceError::StaleFence)?;
        let version = i16::try_from(state.schema_version())
            .map_err(|_| CollectorPersistenceError::InvalidState)?;

        let mut tx = self
            .pool()
            .begin()
            .await
            .map_err(map_persistence_db_error)?;
        lock_state_tx(&mut tx, target).await?;
        ensure_target_tx(&mut tx, target).await?;
        let result = sqlx::query(
            "UPDATE collector_channel_state
             SET state_version = $5, state_json = $6, updated_at = clock_timestamp()
             WHERE workspace_id = $1 AND channel_id = $2
               AND source_team_id = $3 AND source_channel_id = $4
               AND fence_epoch = $7",
        )
        .bind(target.workspace_id())
        .bind(target.channel_id())
        .bind(target.team_id())
        .bind(target.slack_channel_id())
        .bind(version)
        .bind(state_value)
        .bind(epoch)
        .execute(&mut *tx)
        .await
        .map_err(map_persistence_db_error)?;
        if result.rows_affected() != 1 {
            return Err(CollectorPersistenceError::StaleFence);
        }
        tx.commit().await.map_err(map_persistence_db_error)
    }
}

fn collector_lock_key(target: &CollectorTarget) -> String {
    format!(
        "slacklogger:collector-session:v1:{}:{}",
        target.workspace_id(),
        target.channel_id()
    )
}

fn validate_target(target: &CollectorTarget) -> Result<(), CollectorPersistenceError> {
    target
        .validate()
        .map_err(|_| CollectorPersistenceError::InvalidState)
}

async fn lock_state_tx(
    tx: &mut sqlx::Transaction<'_, Postgres>,
    target: &CollectorTarget,
) -> Result<(), CollectorPersistenceError> {
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(format!(
            "slacklogger:collector-state:v1:{}:{}",
            target.workspace_id(),
            target.channel_id()
        ))
        .execute(&mut **tx)
        .await
        .map_err(map_persistence_db_error)?;
    Ok(())
}

async fn ensure_target_tx(
    tx: &mut sqlx::Transaction<'_, Postgres>,
    target: &CollectorTarget,
) -> Result<(), CollectorPersistenceError> {
    let row = sqlx::query(
        "SELECT w.slack_team_id, c.slack_channel_id
         FROM workspaces w
         JOIN channels c ON c.workspace_id = w.id AND c.id = $2
         JOIN collection_targets ct ON ct.workspace_id = w.id AND ct.channel_id = c.id
         WHERE w.id = $1 AND w.state = 'enabled'
           AND public.channel_kind_admitted(c.workspace_id, c.kind) AND NOT c.archived AND c.collected
           AND ct.enabled AND ct.approved_scope = 'messages'
         FOR SHARE OF w, c, ct",
    )
    .bind(target.workspace_id())
    .bind(target.channel_id())
    .fetch_optional(&mut **tx)
    .await
    .map_err(map_persistence_db_error)?
    .ok_or(CollectorPersistenceError::Conflict)?;
    let team_id: String = row
        .try_get("slack_team_id")
        .map_err(|_| CollectorPersistenceError::Unavailable)?;
    let channel_id: String = row
        .try_get("slack_channel_id")
        .map_err(|_| CollectorPersistenceError::Unavailable)?;
    if team_id != target.team_id() || channel_id != target.slack_channel_id() {
        return Err(CollectorPersistenceError::Conflict);
    }
    Ok(())
}

fn validate_row_target(
    row: &sqlx::postgres::PgRow,
    target: &CollectorTarget,
) -> Result<(), CollectorPersistenceError> {
    let team_id: String = row
        .try_get("source_team_id")
        .map_err(|_| CollectorPersistenceError::Unavailable)?;
    let channel_id: String = row
        .try_get("source_channel_id")
        .map_err(|_| CollectorPersistenceError::Unavailable)?;
    if team_id != target.team_id() || channel_id != target.slack_channel_id() {
        return Err(CollectorPersistenceError::Conflict);
    }
    Ok(())
}

fn map_target_error(error: CollectorPersistenceError) -> ArchiveError {
    match error {
        CollectorPersistenceError::Conflict => ArchiveError::NotFound,
        CollectorPersistenceError::InvalidState => {
            ArchiveError::InvalidInput("invalid_collector_target")
        }
        CollectorPersistenceError::StaleFence => ArchiveError::Conflict,
        // A fence minted for another target is a permission-boundary refusal,
        // never a transient conflict, so it must not be retried.
        CollectorPersistenceError::FenceTargetMismatch => ArchiveError::Forbidden,
        CollectorPersistenceError::Unavailable => ArchiveError::Unavailable,
    }
}

fn map_persistence_db_error(_: sqlx::Error) -> CollectorPersistenceError {
    CollectorPersistenceError::Unavailable
}

#[cfg(test)]
mod tests {
    use super::*;
    use archive_sources::{CollectorConfig, PendingWindow};
    use std::time::Duration;
    use uuid::Uuid;

    fn target() -> CollectorTarget {
        CollectorTarget::new(Uuid::from_u128(1), Uuid::from_u128(2), "T_SYN_A", "C_SYN_A").unwrap()
    }

    #[test]
    fn database_adapter_uses_the_public_state_contract_without_shadow_types() {
        let target = target();
        let config =
            CollectorConfig::new(Duration::from_secs(300), Duration::from_secs(600)).unwrap();
        let mut state = CollectorState::new(
            target.clone(),
            config,
            archive_core::SlackTs::parse("1700000000.000001").unwrap(),
        )
        .unwrap();
        let plan = state
            .plan_cycle(archive_core::SlackTs::parse("1700000300.000001").unwrap())
            .unwrap();
        let archive_sources::CollectorPlan::Run(window) = plan else {
            panic!("initial synthetic cycle must reserve a window")
        };
        let _: PendingWindow = window;
        assert_eq!(state.target(), &target);
        assert_eq!(state.schema_version(), COLLECTOR_STATE_VERSION);
    }

    #[tokio::test]
    async fn foreign_target_fence_is_refused_before_any_database_io() {
        // The lazy pool never connects: the binding check must reject first.
        let pool = sqlx::postgres::PgPoolOptions::new()
            .connect_lazy_with(sqlx::postgres::PgConnectOptions::new());
        let mut store = PgStore::new(pool, vec![42; 32]).unwrap();
        let mine = target();
        let other =
            CollectorTarget::new(Uuid::from_u128(4), Uuid::from_u128(5), "T_SYN_B", "C_SYN_B")
                .unwrap();
        // Epoch 1 on both sides: equal epochs must not authorize another target.
        let foreign = CollectorFence::new(&other, 1).unwrap();
        assert!(matches!(
            store.load(&mine, foreign).await,
            Err(CollectorPersistenceError::FenceTargetMismatch)
        ));
        let config =
            CollectorConfig::new(Duration::from_secs(300), Duration::from_secs(600)).unwrap();
        let state = CollectorState::new(
            mine.clone(),
            config,
            archive_core::SlackTs::parse("1700000000.000001").unwrap(),
        )
        .unwrap();
        assert!(matches!(
            store.persist(&state, foreign).await,
            Err(CollectorPersistenceError::FenceTargetMismatch)
        ));
    }

    #[test]
    fn lock_key_is_channel_scoped_across_workspaces_and_channels() {
        let first = target();
        let second =
            CollectorTarget::new(Uuid::from_u128(1), Uuid::from_u128(3), "T_SYN_A", "C_SYN_B")
                .unwrap();
        let other_workspace =
            CollectorTarget::new(Uuid::from_u128(4), Uuid::from_u128(2), "T_SYN_B", "C_SYN_A")
                .unwrap();
        assert_ne!(collector_lock_key(&first), collector_lock_key(&second));
        assert_ne!(
            collector_lock_key(&first),
            collector_lock_key(&other_workspace)
        );
    }
}
