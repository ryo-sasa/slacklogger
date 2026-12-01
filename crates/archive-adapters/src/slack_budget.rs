//! PostgreSQL-clock shared budget. All row locks end before caller HTTP/sleep.

use std::{fmt, time::Duration};

use archive_core::slack_budget::{
    BudgetDecision, MAX_BUDGET_DELAY_MS, SlackBudgetError, SlackBudgetScope, SlackMethod,
    SlackRequestBudget, budget_delay_ms,
};
use async_trait::async_trait;
use sqlx::{PgPool, Postgres, Row, Transaction};

#[derive(Clone)]
pub struct PgSlackRequestBudget {
    pool: PgPool,
    scope: SlackBudgetScope,
}

impl fmt::Debug for PgSlackRequestBudget {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("PgSlackRequestBudget(REDACTED)")
    }
}

impl PgSlackRequestBudget {
    pub fn new(pool: PgPool, scope: SlackBudgetScope) -> Result<Self, SlackBudgetError> {
        Ok(Self { pool, scope })
    }

    async fn locked_row(
        &self,
        method: SlackMethod,
    ) -> Result<Transaction<'_, Postgres>, SlackBudgetError> {
        let mut transaction = self.pool.begin().await.map_err(unavailable)?;
        sqlx::query("SET TRANSACTION ISOLATION LEVEL READ COMMITTED")
            .execute(&mut *transaction)
            .await
            .map_err(unavailable)?;
        // Do not inherit a bulk-import connection's asynchronous commit policy:
        // a successful grant/defer/block must be WAL-durable before HTTP/return.
        sqlx::query("SET LOCAL synchronous_commit = on")
            .execute(&mut *transaction)
            .await
            .map_err(unavailable)?;
        // This validates the actual DB mapping without granting workspace writes.
        sqlx::query(
            "INSERT INTO slack_method_budget(workspace_id,source_team_id,method,next_allowed_at)
             SELECT id,slack_team_id,$3,clock_timestamp() FROM workspaces
             WHERE id=$1 AND slack_team_id=$2 AND state='enabled'
             ON CONFLICT (workspace_id,method) DO NOTHING",
        )
        .bind(self.scope.workspace_id())
        .bind(self.scope.team_id())
        .bind(method.as_str())
        .execute(&mut *transaction)
        .await
        .map_err(unavailable)?;
        let row = sqlx::query(
            "SELECT b.source_team_id FROM slack_method_budget b
             JOIN workspaces w ON w.id=b.workspace_id AND w.slack_team_id=b.source_team_id
             WHERE b.workspace_id=$1 AND b.method=$2 AND w.state='enabled'
             FOR UPDATE OF b",
        )
        .bind(self.scope.workspace_id())
        .bind(method.as_str())
        .fetch_optional(&mut *transaction)
        .await
        .map_err(unavailable)?
        .ok_or(SlackBudgetError::Unavailable)?;
        let team: String = row.try_get("source_team_id").map_err(unavailable)?;
        if team != self.scope.team_id() {
            return Err(SlackBudgetError::Unavailable);
        }
        Ok(transaction)
    }
}

fn unavailable<T>(_: T) -> SlackBudgetError {
    SlackBudgetError::Unavailable
}

#[async_trait]
impl SlackRequestBudget for PgSlackRequestBudget {
    fn scope(&self) -> &SlackBudgetScope {
        &self.scope
    }

    async fn reserve(
        &self,
        method: SlackMethod,
        minimum_interval_ms: u64,
    ) -> Result<BudgetDecision, SlackBudgetError> {
        if minimum_interval_ms == 0 || minimum_interval_ms > MAX_BUDGET_DELAY_MS {
            return Err(SlackBudgetError::Configuration);
        }
        let mut tx = self.locked_row(method).await?;
        // DB clock is evaluated AFTER the lock was acquired, not transaction start.
        let granted = sqlx::query(
            "UPDATE slack_method_budget
             SET next_allowed_at=GREATEST(next_allowed_at,clock_timestamp())
                 + $3::bigint * interval '1 millisecond'
             WHERE workspace_id=$1 AND method=$2 AND NOT blocked
                 AND next_allowed_at<=clock_timestamp() RETURNING method",
        )
        .bind(self.scope.workspace_id())
        .bind(method.as_str())
        .bind(minimum_interval_ms as i64)
        .fetch_optional(&mut *tx)
        .await
        .map_err(unavailable)?
        .is_some();
        let decision = if granted {
            BudgetDecision::Granted
        } else {
            let row = sqlx::query(
                "SELECT blocked,GREATEST(1,CEIL(EXTRACT(EPOCH FROM
                   (next_allowed_at-clock_timestamp()))*1000))::bigint AS wait_ms
                 FROM slack_method_budget WHERE workspace_id=$1 AND method=$2",
            )
            .bind(self.scope.workspace_id())
            .bind(method.as_str())
            .fetch_one(&mut *tx)
            .await
            .map_err(unavailable)?;
            if row.try_get::<bool, _>("blocked").map_err(unavailable)? {
                BudgetDecision::Blocked
            } else {
                let wait: i64 = row.try_get("wait_ms").map_err(unavailable)?;
                BudgetDecision::Deferred {
                    retry_after: Duration::from_millis(wait as u64),
                }
            }
        };
        // Never grant until the durable commit has succeeded.
        tx.commit().await.map_err(unavailable)?;
        Ok(decision)
    }

    async fn defer(
        &self,
        method: SlackMethod,
        retry_after: Duration,
    ) -> Result<(), SlackBudgetError> {
        let delay_ms = match budget_delay_ms(retry_after) {
            Ok(ms) => ms,
            Err(_) => {
                // Even a direct caller cannot erase an unrepresentable 429.
                self.block(method).await?;
                return Err(SlackBudgetError::Configuration);
            }
        };
        let mut tx = self.locked_row(method).await?;
        sqlx::query(
            "UPDATE slack_method_budget SET next_allowed_at=GREATEST(next_allowed_at,
                 clock_timestamp()+$3::bigint*interval '1 millisecond')
             WHERE workspace_id=$1 AND method=$2",
        )
        .bind(self.scope.workspace_id())
        .bind(method.as_str())
        .bind(delay_ms as i64)
        .execute(&mut *tx)
        .await
        .map_err(unavailable)?;
        tx.commit().await.map_err(unavailable)
    }

    async fn block(&self, method: SlackMethod) -> Result<(), SlackBudgetError> {
        let mut tx = self.locked_row(method).await?;
        sqlx::query(
            "UPDATE slack_method_budget SET blocked=true WHERE workspace_id=$1 AND method=$2",
        )
        .bind(self.scope.workspace_id())
        .bind(method.as_str())
        .execute(&mut *tx)
        .await
        .map_err(unavailable)?;
        tx.commit().await.map_err(unavailable)
    }
}

#[cfg(all(test, target_os = "linux"))]
#[path = "../../../apps/slacklogger/tests/support/d0_isolation.rs"]
mod d0_isolation;

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use chrono::{DateTime, Utc};
    use sqlx::{
        ConnectOptions,
        postgres::{PgConnectOptions, PgPoolOptions},
    };
    use std::str::FromStr;
    use uuid::Uuid;

    #[track_caller]
    fn safe<T, E>(result: Result<T, E>, label: &'static str) -> T {
        match result {
            Ok(value) => value,
            Err(_) => panic!("{label}"),
        }
    }

    fn options(name: &str, role: &str) -> PgConnectOptions {
        let value = safe(std::env::var(name), "isolated synthetic URL required");
        let options = safe(PgConnectOptions::from_str(&value), "synthetic URL invalid")
            .disable_statement_logging();
        assert!(
            options.get_socket().is_none()
                && options.get_host() == "127.0.0.1"
                && options.get_port() == 55435
                && options.get_database() == Some("slacklogger_tde_test")
                && options.get_username() == role,
            "isolated target required"
        );
        options
    }

    async fn deadline(pool: &PgPool, workspace: Uuid, method: SlackMethod) -> DateTime<Utc> {
        safe(sqlx::query_scalar(
            "SELECT next_allowed_at FROM slack_method_budget WHERE workspace_id=$1 AND method=$2")
            .bind(workspace).bind(method.as_str()).fetch_one(pool).await, "synthetic deadline read failed")
    }

    /// Parent provisions a NEW unseeded PG17/TDE lane + dedicated nonowner role
    /// with migration 0017's exact grants. Does not migrate/create roles/delete.
    #[tokio::test]
    #[ignore = "requires parent-approved NEW isolated PG17/TDE lane and slacklogger_budget_test role"]
    async fn postgres_shared_budget_concurrency_restart_deadlines_and_minimum_grants() {
        assert_eq!(
            std::env::var("SLACKLOGGER_MODE").ok().as_deref(),
            Some("d0")
        );
        assert_eq!(
            std::env::var("SLACKLOGGER_D0_ISOLATED_BUDGET_TEST")
                .ok()
                .as_deref(),
            Some("1")
        );
        safe(
            d0_isolation::require(),
            "private namespace/artifact proof required",
        );
        // No URL is read before namespace proof.
        let owner_options = options("TEST_DATABASE_URL", "slacklogger_owner");
        let worker_options = options(
            "SLACKLOGGER_BUDGET_TEST_WORKER_URL",
            "slacklogger_budget_test",
        );
        let owner = safe(
            PgPoolOptions::new()
                .max_connections(2)
                .connect_with(owner_options)
                .await,
            "synthetic owner connection failed",
        );
        let worker = safe(
            PgPoolOptions::new()
                .max_connections(8)
                .connect_with(worker_options.clone())
                .await,
            "synthetic worker connection failed",
        );
        let second_worker = safe(
            PgPoolOptions::new()
                .max_connections(2)
                .connect_with(worker_options)
                .await,
            "synthetic second worker connection failed",
        );
        let profile: bool = safe(
            sqlx::query_scalar(
                "SELECT current_setting('server_version_num')::int BETWEEN 170000 AND 179999
               AND current_setting('default_table_access_method')='tde_heap'
               AND current_setting('pg_tde.enforce_encryption')='on'
               AND current_setting('pg_tde.wal_encrypt')='on'
               AND EXISTS(SELECT 1 FROM pg_extension WHERE extname='pg_tde')",
            )
            .fetch_one(&owner)
            .await,
            "TDE profile check failed",
        );
        assert!(profile, "PG17/TDE profile required");
        let empty: bool = safe(
            sqlx::query_scalar("SELECT NOT EXISTS(SELECT 1 FROM slack_method_budget)")
                .fetch_one(&owner)
                .await,
            "new budget fixture check failed",
        );
        assert!(empty, "NEW budget fixture required");
        let restricted: bool = safe(sqlx::query_scalar(
            "SELECT NOT r.rolsuper AND NOT r.rolbypassrls
             AND c.relowner<>r.oid
             AND NOT has_table_privilege(current_user,'slack_method_budget','DELETE')
             AND NOT has_column_privilege(current_user,'slack_method_budget','workspace_id','UPDATE')
             AND NOT has_column_privilege(current_user,'slack_method_budget','source_team_id','UPDATE')
             AND NOT has_column_privilege(current_user,'slack_method_budget','method','UPDATE')
             AND NOT has_column_privilege(current_user,'slack_method_budget','blocked','INSERT')
             AND has_column_privilege(current_user,'slack_method_budget','next_allowed_at','UPDATE')
             AND has_column_privilege(current_user,'slack_method_budget','blocked','UPDATE')
             FROM pg_roles r,pg_class c WHERE r.rolname=current_user AND c.oid='slack_method_budget'::regclass")
            .fetch_one(&worker).await, "minimum grants check failed");
        assert!(restricted, "dedicated nonowner minimum grants required");
        let workspace = Uuid::new_v4();
        let team = format!(
            "T{}",
            Uuid::new_v4().simple().to_string().to_ascii_uppercase()
        );
        safe(
            sqlx::query("INSERT INTO workspaces(id,slack_team_id) VALUES($1,$2)")
                .bind(workspace)
                .bind(&team)
                .execute(&owner)
                .await,
            "synthetic workspace seed failed",
        );
        let scope = safe(
            SlackBudgetScope::new(workspace, team),
            "synthetic scope invalid",
        );
        let first = safe(
            PgSlackRequestBudget::new(worker.clone(), scope.clone()),
            "budget construction failed",
        );
        let second = safe(
            PgSlackRequestBudget::new(second_worker.clone(), scope.clone()),
            "second budget construction failed",
        );
        let mut handles = Vec::new();
        for index in 0..16 {
            let budget = if index % 2 == 0 {
                first.clone()
            } else {
                second.clone()
            };
            handles.push(tokio::spawn(async move {
                budget
                    .reserve(SlackMethod::ConversationsHistory, 600_000)
                    .await
            }));
        }
        let mut grants = 0;
        for handle in handles {
            match safe(
                safe(handle.await, "synthetic reserve task failed"),
                "synthetic reserve failed",
            ) {
                BudgetDecision::Granted => grants += 1,
                BudgetDecision::Deferred { retry_after } => assert!(!retry_after.is_zero()),
                BudgetDecision::Blocked => panic!("unexpected synthetic block"),
            }
        }
        assert_eq!(grants, 1);
        let before = deadline(&owner, workspace, SlackMethod::ConversationsHistory).await;
        for _ in 0..8 {
            assert!(matches!(
                safe(
                    second
                        .reserve(SlackMethod::ConversationsHistory, 600_000)
                        .await,
                    "synthetic reserve failed"
                ),
                BudgetDecision::Deferred { .. }
            ));
        }
        assert_eq!(
            deadline(&owner, workspace, SlackMethod::ConversationsHistory).await,
            before,
            "deferred callers must not reserve future slots"
        );
        assert_eq!(
            safe(
                first.reserve(SlackMethod::ConversationsReplies, 1000).await,
                "different method reserve failed"
            ),
            BudgetDecision::Granted
        );
        safe(
            first
                .defer(SlackMethod::ConversationsHistory, Duration::from_secs(1200))
                .await,
            "synthetic long defer failed",
        );
        let extended = deadline(&owner, workspace, SlackMethod::ConversationsHistory).await;
        assert!(extended > before);
        safe(
            second
                .defer(SlackMethod::ConversationsHistory, Duration::from_secs(1))
                .await,
            "synthetic short defer failed",
        );
        assert_eq!(
            deadline(&owner, workspace, SlackMethod::ConversationsHistory).await,
            extended
        );
        drop(first);
        drop(second);
        let restarted = safe(
            PgSlackRequestBudget::new(worker.clone(), scope.clone()),
            "restart construction failed",
        );
        assert!(
            matches!(safe(restarted.reserve(SlackMethod::ConversationsHistory, 1000).await,
            "restart reserve failed"), BudgetDecision::Deferred { retry_after } if retry_after>Duration::from_secs(1100))
        );
        safe(
            restarted.block(SlackMethod::UsersInfo).await,
            "synthetic block failed",
        );
        let reloaded = safe(
            PgSlackRequestBudget::new(second_worker.clone(), scope.clone()),
            "reload construction failed",
        );
        assert_eq!(
            safe(
                reloaded.reserve(SlackMethod::UsersInfo, 1000).await,
                "reload reserve failed"
            ),
            BudgetDecision::Blocked
        );
        assert!(sqlx::query("UPDATE slack_method_budget SET blocked=false WHERE workspace_id=$1 AND method='users.info'")
            .bind(workspace).execute(&worker).await.is_err(), "worker unblock must fail");
        assert!(sqlx::query("UPDATE slack_method_budget SET next_allowed_at=clock_timestamp() WHERE workspace_id=$1 AND method='conversations.history'")
            .bind(workspace).execute(&worker).await.is_err(), "deadline shortening must fail");
        assert!(
            sqlx::query(
                "UPDATE slack_method_budget SET source_team_id='TOTHER' WHERE workspace_id=$1"
            )
            .bind(workspace)
            .execute(&worker)
            .await
            .is_err(),
            "scope mutation must fail"
        );
        let wrong = safe(
            PgSlackRequestBudget::new(
                worker.clone(),
                safe(
                    SlackBudgetScope::new(workspace, "TOTHER".into()),
                    "wrong synthetic scope invalid",
                ),
            ),
            "wrong construction failed",
        );
        assert_eq!(
            wrong.reserve(SlackMethod::ConversationsHistory, 1000).await,
            Err(SlackBudgetError::Unavailable)
        );
        assert_eq!(
            reloaded
                .defer(SlackMethod::AuthTest, Duration::from_secs(u64::MAX))
                .await,
            Err(SlackBudgetError::Configuration)
        );
        assert_eq!(
            safe(
                restarted.reserve(SlackMethod::AuthTest, 1000).await,
                "overflow block read failed"
            ),
            BudgetDecision::Blocked
        );
        // Closing the pool simulates an unavailable persistence boundary. No
        // grant is returned; source tests separately prove HTTP is then refused.
        worker.close().await;
        assert_eq!(
            restarted
                .reserve(SlackMethod::ConversationsList, 1000)
                .await,
            Err(SlackBudgetError::Unavailable)
        );
        second_worker.close().await;
        owner.close().await;
        // Keep the entire fixture/evidence; no cleanup or real database access.
    }
}
