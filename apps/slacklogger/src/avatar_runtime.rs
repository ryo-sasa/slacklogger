//! Independent, single-target avatar refresh worker. The browser gets no Slack
//! bot credential. `check` is offline; `once`/`run` require an already migrated
//! Linux PG17/TDE database and a separately provisioned column-scoped role.
//!
//! JSON v2 additionally requires method_minimum_intervals_ms in SlackMethod::ALL
//! order. Normal once/run require v2; v1 is checked offline or explicitly legacy.
//! JSON v3 has no channel_id: it covers every enabled collected channel of the
//! workspace, requires the shared budget and an explicit max_candidates_per_cycle.
//! v1/v2 remain readable for rollback. No environment credential fallback or
//! hidden per-method quota default.

use archive_adapters::avatars::{
    self, AvatarImage, MAX_CANDIDATE_LIMIT, RETRY_NO_IMAGE_SECONDS, RETRY_TRANSIENT_SECONDS,
};
use archive_adapters::slack_budget::PgSlackRequestBudget;
use archive_core::slack_budget::{SlackBudgetScope, SlackMethodPolicy, SlackRequestBudget};
use archive_sources::avatar::{AvatarSource, SourceError, slack_id, valid_token};
use serde::Deserialize;
use sqlx::{ConnectOptions, PgConnection, PgPool, postgres::PgPoolOptions};
use std::{
    ffi::OsString,
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};
use uuid::Uuid;

use crate::browser_runtime::{Database, check_environment, read_private_file};

const STARTUP_TIMEOUT: Duration = Duration::from_secs(20);
const DATABASE_TIMEOUT: Duration = Duration::from_secs(15);
const CLOSE_TIMEOUT: Duration = Duration::from_secs(2);
const CYCLE_INTERVAL: Duration = Duration::from_secs(15 * 60);
const CANDIDATE_LIMIT: u32 = 200;

#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
pub enum RuntimeError {
    #[error("avatar_configuration_invalid")]
    Configuration,
    #[error("avatar_file_invalid")]
    File,
    #[error("avatar_environment_invalid")]
    Environment,
    #[error("avatar_database_unavailable")]
    Database,
    #[error("avatar_admission_rejected")]
    Admission,
    #[error("avatar_worker_already_running")]
    Busy,
    #[error("avatar_provider_unavailable")]
    Provider,
    #[error("avatar_cycle_failed")]
    Cycle,
    #[error("avatar_signal_unavailable")]
    Signal,
    #[error("avatar_shutdown_timeout")]
    Shutdown,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Document {
    version: u32,
    database_url_file: PathBuf,
    slack_token_file: PathBuf,
    workspace_id: Uuid,
    /// Outer None: key absent. Some(None): explicit null. Only v1/v2 accept Some(Some).
    #[serde(default, deserialize_with = "present")]
    channel_id: Option<Option<Uuid>>,
    team_id: String,
    /// Required in v3 and rejected elsewhere.
    #[serde(default)]
    max_candidates_per_cycle: Option<u32>,
    #[serde(default, deserialize_with = "policy_field")]
    method_minimum_intervals_ms: Option<[u64; 8]>,
}

fn present<'de, T: Deserialize<'de>, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<T>, D::Error> {
    T::deserialize(deserializer).map(Some)
}

fn policy_field<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<[u64; 8]>, D::Error> {
    <[u64; 8]>::deserialize(deserializer).map(Some)
}

/// What one cycle selects. Version 1/2 keep the single-channel list; version 3
/// selects across the whole workspace.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Target {
    Channel(Uuid),
    Workspace { limit: u32 },
}

impl Target {
    fn code(self) -> &'static str {
        match self {
            Self::Channel(_) => "channel",
            Self::Workspace { .. } => "workspace",
        }
    }

    fn candidate_limit(self) -> u32 {
        match self {
            Self::Channel(_) => CANDIDATE_LIMIT,
            Self::Workspace { limit } => limit,
        }
    }
}

/// Advisory lock key. Version 1/2 keys are unchanged; version 3 locks the
/// workspace only, because it has no channel.
fn lock_key(workspace_id: Uuid, target: Target) -> String {
    match target {
        Target::Channel(channel_id) => {
            format!("slacklogger.avatars.v1:{workspace_id}:{channel_id}")
        }
        Target::Workspace { .. } => format!("slacklogger.avatars.v3:{workspace_id}"),
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Mode {
    LegacyUnbudgeted,
    SharedBudget(SlackMethodPolicy),
}

fn shared_policy(intervals: [u64; 8]) -> Result<Mode, RuntimeError> {
    SlackMethodPolicy::new(intervals)
        .map(Mode::SharedBudget)
        .map_err(|_| RuntimeError::Configuration)
}

/// Accepted shapes:
/// - v1: channel_id, no intervals, no candidate limit (legacy, unbudgeted)
/// - v2: channel_id, intervals, no candidate limit (shared budget)
/// - v3: no channel_id, intervals, candidate limit 1..=200 (shared budget only)
fn plan_from_document(document: &Document) -> Result<(Target, Mode), RuntimeError> {
    match (
        document.version,
        document.channel_id,
        document.method_minimum_intervals_ms,
        document.max_candidates_per_cycle,
    ) {
        (1, Some(Some(channel)), None, None) if !channel.is_nil() => {
            Ok((Target::Channel(channel), Mode::LegacyUnbudgeted))
        }
        (2, Some(Some(channel)), Some(intervals), None) if !channel.is_nil() => {
            Ok((Target::Channel(channel), shared_policy(intervals)?))
        }
        (3, None, Some(intervals), Some(limit)) if (1..=MAX_CANDIDATE_LIMIT).contains(&limit) => {
            Ok((Target::Workspace { limit }, shared_policy(intervals)?))
        }
        _ => Err(RuntimeError::Configuration),
    }
}

impl Mode {
    fn budgeted(self) -> bool {
        matches!(self, Self::SharedBudget(_))
    }

    fn code(self) -> &'static str {
        match self {
            Self::LegacyUnbudgeted => "legacy_unbudgeted",
            Self::SharedBudget(_) => "shared_budget",
        }
    }

    fn require_execution(self, explicit_legacy: bool) -> Result<(), RuntimeError> {
        if self.budgeted() == explicit_legacy {
            return Err(RuntimeError::Configuration);
        }
        Ok(())
    }
}

/// Opaque checked bytes; never printable or serializable.
pub struct CheckedConfig {
    database: Database,
    token: String,
    workspace_id: Uuid,
    team_id: String,
    target: Target,
    mode: Mode,
}

/// Reads only explicitly named descriptor-validated private files. Does not
/// construct a runtime, pool, HTTP client, or listener.
pub fn check(path: impl AsRef<Path>) -> Result<CheckedConfig, RuntimeError> {
    check_environment().map_err(|_| RuntimeError::Environment)?;
    let bytes = read_private_file(path.as_ref(), 128 * 1024).map_err(|_| RuntimeError::File)?;
    let document: Document =
        serde_json::from_slice(&bytes).map_err(|_| RuntimeError::Configuration)?;
    let (target, mode) = plan_from_document(&document)?;
    if document.workspace_id.is_nil() || !slack_id(&document.team_id, b'T') {
        return Err(RuntimeError::Configuration);
    }
    let bytes =
        read_private_file(&document.database_url_file, 8192).map_err(|_| RuntimeError::File)?;
    let database = Database::parse(&bytes).map_err(|_| RuntimeError::Configuration)?;
    let bytes =
        read_private_file(&document.slack_token_file, 4097).map_err(|_| RuntimeError::File)?;
    let token = bytes.strip_suffix(b"\n").unwrap_or(&bytes);
    if !valid_token(token) {
        return Err(RuntimeError::Configuration);
    }
    let token = String::from_utf8(token.to_vec()).map_err(|_| RuntimeError::Configuration)?;
    Ok(CheckedConfig {
        database,
        token,
        workspace_id: document.workspace_id,
        team_id: document.team_id,
        target,
        mode,
    })
}

#[derive(Default)]
struct CycleReport {
    candidates: u32,
    stored: u32,
    skipped: u32,
    failed: u32,
    rate_limited: u32,
    limit: u32,
    elapsed: Duration,
    retry_after: Duration,
    deferred_waits: u32,
}

impl CycleReport {
    fn print(&self) {
        println!(
            "avatar_cycle candidates={} stored={} skipped={} failed={} rate_limited={} limit={} elapsed_s={} deferred_waits={}",
            self.candidates,
            self.stored,
            self.skipped,
            self.failed,
            self.rate_limited,
            self.limit,
            self.elapsed.as_secs(),
            self.deferred_waits
        );
    }
}

/// A shared-budget deferral at most this long is waited out inside the cycle.
const INLINE_DEFER_MAX: Duration = Duration::from_secs(10);
/// Inline waits allowed for one candidate; the third deferral ends the cycle.
const INLINE_DEFER_ATTEMPTS: u32 = 2;
/// Small margin added to each inline wait so the retry lands after the gate.
const INLINE_DEFER_MARGIN: Duration = Duration::from_millis(50);
/// Total inline waiting allowed in one cycle.
const INLINE_DEFER_CYCLE_TOTAL: Duration = Duration::from_secs(600);

/// How long to wait before retrying the same candidate after a shared-budget
/// deferral, or None to end the cycle as for a rate limit.
fn inline_wait(retry_after: Duration, attempts: u32, waited: Duration) -> Option<Duration> {
    if attempts >= INLINE_DEFER_ATTEMPTS || retry_after > INLINE_DEFER_MAX {
        return None;
    }
    let wait = retry_after.checked_add(INLINE_DEFER_MARGIN)?;
    let total = waited.checked_add(wait)?;
    (total <= INLINE_DEFER_CYCLE_TOTAL).then_some(wait)
}

async fn candidates(pool: &PgPool, config: &CheckedConfig) -> Result<Vec<String>, RuntimeError> {
    let selected = async {
        match config.target {
            Target::Channel(channel_id) => {
                avatars::candidates(
                    pool,
                    config.workspace_id,
                    channel_id,
                    &config.team_id,
                    CANDIDATE_LIMIT,
                )
                .await
            }
            Target::Workspace { limit } => {
                avatars::workspace_candidates(pool, config.workspace_id, &config.team_id, limit)
                    .await
            }
        }
    };
    tokio::time::timeout(DATABASE_TIMEOUT, selected)
        .await
        .map_err(|_| RuntimeError::Database)?
        .map_err(|_| RuntimeError::Database)
}

/// Recheck one author just before its HTTP work. Version 1/2 keep the existing
/// list comparison; version 3 uses a single-author query.
async fn still_candidate(
    pool: &PgPool,
    config: &CheckedConfig,
    user: &str,
) -> Result<bool, RuntimeError> {
    match config.target {
        Target::Channel(_) => Ok(candidates(pool, config).await?.iter().any(|id| id == user)),
        Target::Workspace { .. } => tokio::time::timeout(
            DATABASE_TIMEOUT,
            avatars::is_workspace_candidate(pool, config.workspace_id, &config.team_id, user),
        )
        .await
        .map_err(|_| RuntimeError::Database)?
        .map_err(|_| RuntimeError::Database),
    }
}

/// Version 3 only: remember a failed author for a fixed period so that the same
/// users do not consume the shared users.info budget every cycle.
async fn suppress_retry(
    pool: &PgPool,
    config: &CheckedConfig,
    user: &str,
    seconds: i64,
) -> Result<(), RuntimeError> {
    if !matches!(config.target, Target::Workspace { .. }) {
        return Ok(());
    }
    tokio::time::timeout(
        DATABASE_TIMEOUT,
        avatars::suppress_avatar_retry(pool, config.workspace_id, user, seconds),
    )
    .await
    .map_err(|_| RuntimeError::Database)?
    .map_err(|_| RuntimeError::Database)
}

/// Retry period after a failed fetch. Missing or rejected images wait a day;
/// transport and response failures wait an hour.
fn failure_retry_seconds(error: SourceError) -> i64 {
    match error {
        SourceError::Scope | SourceError::Image => RETRY_NO_IMAGE_SECONDS,
        _ => RETRY_TRANSIENT_SECONDS,
    }
}

async fn store(
    pool: &PgPool,
    config: &CheckedConfig,
    user: &str,
    image: &AvatarImage,
) -> Result<bool, RuntimeError> {
    let stored = async {
        match config.target {
            Target::Channel(channel_id) => {
                avatars::store_avatar(
                    pool,
                    config.workspace_id,
                    channel_id,
                    &config.team_id,
                    user,
                    image,
                )
                .await
            }
            Target::Workspace { .. } => {
                avatars::store_workspace_avatar(
                    pool,
                    config.workspace_id,
                    &config.team_id,
                    user,
                    image,
                )
                .await
            }
        }
    };
    tokio::time::timeout(DATABASE_TIMEOUT, stored)
        .await
        .map_err(|_| RuntimeError::Database)?
        .map_err(|_| RuntimeError::Database)
}

async fn cycle(
    pool: &PgPool,
    config: &CheckedConfig,
    source: &mut AvatarSource,
    verified: &mut bool,
) -> Result<CycleReport, RuntimeError> {
    let started = Instant::now();
    let users = candidates(pool, config).await?;
    if !users.is_empty() && !*verified {
        verify(source, &config.team_id).await?;
        *verified = true;
    }
    let mut report = CycleReport {
        candidates: users.len() as u32,
        limit: config.target.candidate_limit(),
        ..CycleReport::default()
    };
    let mut waited = Duration::ZERO;
    for user in users {
        // Recheck the still-stale author and its scope; store repeats the check
        // transactionally after the HTTP work.
        if !still_candidate(pool, config, &user).await? {
            report.skipped += 1;
            continue;
        }
        let mut attempts = 0;
        let fetched = loop {
            match source.fetch(&user).await {
                // Deferred before any HTTP request, so the same user can be retried.
                Err(SourceError::BudgetDeferred { retry_after }) => {
                    let Some(wait) = inline_wait(retry_after, attempts, waited) else {
                        // Leave the cycle as for a rate limit; the periodic loop waits.
                        break Err(SourceError::RateLimited { retry_after });
                    };
                    tokio::time::sleep(wait).await;
                    waited += wait;
                    attempts += 1;
                    report.deferred_waits += 1;
                }
                // Never yields BudgetDeferred: the loop above consumes it.
                result => break result,
            }
        };
        let fetched = match fetched {
            Ok(fetched) => fetched,
            Err(SourceError::RateLimited { retry_after }) => {
                // The shared budget and this wait keep Slack's Retry-After in force.
                report.rate_limited += 1;
                report.retry_after = retry_after;
                break;
            }
            Err(SourceError::RetryDeadline | SourceError::Configuration) => {
                report.failed += 1;
                report.elapsed = started.elapsed();
                report.print();
                return Err(RuntimeError::Provider);
            }
            Err(SourceError::BudgetUnavailable) => return Err(RuntimeError::Database),
            Err(error) => {
                report.failed += 1;
                suppress_retry(pool, config, &user, failure_retry_seconds(error)).await?;
                continue;
            }
        };
        let image = match AvatarImage::new(&fetched.content_type, fetched.bytes) {
            Ok(image) => image,
            Err(_) => {
                report.failed += 1;
                suppress_retry(pool, config, &user, RETRY_NO_IMAGE_SECONDS).await?;
                continue;
            }
        };
        if store(pool, config, &user, &image).await? {
            report.stored += 1;
        } else {
            report.skipped += 1;
        }
    }
    report.elapsed = started.elapsed();
    Ok(report)
}

/// The held session is never returned to the pool with an advisory lock intact.
/// Cancellation drops it with close_on_drop. Heartbeats fail the worker if the
/// lock connection dies while an HTTP request or a long retry wait is pending.
#[cfg(unix)]
pub async fn work(config: CheckedConfig, periodic: bool) -> Result<(), RuntimeError> {
    config.mode.require_execution(false)?;
    work_mode(config, periodic).await
}

#[cfg(unix)]
async fn work_legacy(config: CheckedConfig, periodic: bool) -> Result<(), RuntimeError> {
    config.mode.require_execution(true)?;
    work_mode(config, periodic).await
}

#[cfg(unix)]
async fn work_mode(config: CheckedConfig, periodic: bool) -> Result<(), RuntimeError> {
    if !cfg!(target_os = "linux") {
        return Err(RuntimeError::Admission);
    }
    use tokio::signal::unix::{SignalKind, signal};
    let mut interrupt = signal(SignalKind::interrupt()).map_err(|_| RuntimeError::Signal)?;
    let mut terminate = signal(SignalKind::terminate()).map_err(|_| RuntimeError::Signal)?;
    let options = config
        .database
        .options()
        .map_err(|_| RuntimeError::Environment)?
        .application_name("slacklogger-avatars")
        .disable_statement_logging();
    let pool = PgPoolOptions::new()
        .max_connections(2)
        .min_connections(0)
        .acquire_timeout(Duration::from_secs(5))
        .idle_timeout(Duration::from_secs(60))
        .max_lifetime(Duration::from_secs(600))
        .connect_lazy_with(options);
    // Keep this exact Arc outside the cancellable worker future so shutdown can
    // drain all observed 429 writes BEFORE closing its database pool.
    let budget = build_budget(&pool, &config)?;
    let result = {
        let worker = async {
            let mut lock = tokio::time::timeout(STARTUP_TIMEOUT, async {
                let mut connection = pool.acquire().await.map_err(|_| RuntimeError::Database)?;
                connection.close_on_drop();
                let locked: bool = sqlx::query_scalar(
                    "SELECT pg_catalog.pg_try_advisory_lock(pg_catalog.hashtextextended($1::text, 0))",
                )
                .bind(lock_key(config.workspace_id, config.target))
                .fetch_one(&mut *connection)
                .await
                .map_err(|_| RuntimeError::Database)?;
                if !locked {
                    return Err(RuntimeError::Busy);
                }
                check_database_mode(&pool, config.mode.budgeted()).await?;
                Ok(connection)
            })
            .await
            .map_err(|_| RuntimeError::Database)??;
            let run = async {
                // Confirm target scope through the same helper used by cycles
                // before constructing the credential-bearing source.
                let _ = candidates(&pool, &config).await?;
                let mut source = build_source(&config, budget.as_ref())?;
                let mut verified = false;
                loop {
                    // Recheck TDE and least-privilege admission each cycle.
                    tokio::time::timeout(
                        STARTUP_TIMEOUT,
                        check_database_mode(&pool, config.mode.budgeted()),
                    )
                    .await
                    .map_err(|_| RuntimeError::Database)??;
                    let report = cycle(&pool, &config, &mut source, &mut verified).await?;
                    report.print();
                    if !periodic {
                        // No automatic retry in once mode. Keep the exclusive
                        // lock during Retry-After so another worker cannot make
                        // an immediate retry while this process is alive.
                        if !report.retry_after.is_zero() {
                            tokio::time::sleep(report.retry_after).await;
                        }
                        return if report.failed == 0 && report.rate_limited == 0 {
                            Ok(())
                        } else {
                            Err(RuntimeError::Cycle)
                        };
                    }
                    tokio::time::sleep(CYCLE_INTERVAL.max(report.retry_after)).await;
                }
            };
            tokio::select! {
                result = monitor_lock(&mut lock) => result,
                result = run => result,
            }
        };
        tokio::select! {
            biased;
            _ = interrupt.recv() => Ok(()),
            _ = terminate.recv() => Ok(()),
            result = worker => result,
        }
    };
    let settled = if let Some(budget) = &budget {
        tokio::time::timeout(
            DATABASE_TIMEOUT,
            archive_sources::avatar::settle_budget(budget),
        )
        .await
        .map_err(|_| RuntimeError::Database)
        .and_then(|result| result.map_err(|_| RuntimeError::Database))
    } else {
        Ok(())
    };
    let closed = tokio::time::timeout(CLOSE_TIMEOUT, pool.close()).await;
    result?;
    settled?;
    closed.map_err(|_| RuntimeError::Shutdown)?;
    Ok(())
}

#[cfg(not(unix))]
pub async fn work(_config: CheckedConfig, _periodic: bool) -> Result<(), RuntimeError> {
    Err(RuntimeError::Admission)
}

#[cfg(not(unix))]
async fn work_legacy(_config: CheckedConfig, _periodic: bool) -> Result<(), RuntimeError> {
    Err(RuntimeError::Admission)
}

fn build_budget(
    pool: &PgPool,
    config: &CheckedConfig,
) -> Result<Option<Arc<dyn SlackRequestBudget>>, RuntimeError> {
    if !config.mode.budgeted() {
        return Ok(None);
    }
    let scope = SlackBudgetScope::new(config.workspace_id, config.team_id.clone())
        .map_err(|_| RuntimeError::Configuration)?;
    let budget: Arc<dyn SlackRequestBudget> = Arc::new(
        PgSlackRequestBudget::new(pool.clone(), scope).map_err(|_| RuntimeError::Configuration)?,
    );
    Ok(Some(budget))
}

fn build_source(
    config: &CheckedConfig,
    budget: Option<&Arc<dyn SlackRequestBudget>>,
) -> Result<AvatarSource, RuntimeError> {
    let source = AvatarSource::new(config.token.clone()).map_err(|_| RuntimeError::Provider)?;
    match (config.mode, budget) {
        (Mode::LegacyUnbudgeted, None) => Ok(source),
        (Mode::SharedBudget(policy), Some(budget)) => {
            if budget.scope().workspace_id() != config.workspace_id
                || budget.scope().team_id() != config.team_id
            {
                return Err(RuntimeError::Configuration);
            }
            source
                .with_budget(budget.clone(), policy)
                .map_err(|_| RuntimeError::Provider)
        }
        _ => Err(RuntimeError::Configuration),
    }
}

async fn verify(source: &AvatarSource, team: &str) -> Result<(), RuntimeError> {
    match source.verify_team(team).await {
        Ok(()) => Ok(()),
        Err(SourceError::RateLimited { retry_after }) => {
            CycleReport {
                rate_limited: 1,
                ..CycleReport::default()
            }
            .print();
            tokio::time::sleep(retry_after).await;
            Err(RuntimeError::Provider)
        }
        Err(SourceError::BudgetUnavailable) => Err(RuntimeError::Database),
        Err(_) => Err(RuntimeError::Provider),
    }
}

async fn monitor_lock(connection: &mut PgConnection) -> Result<(), RuntimeError> {
    loop {
        tokio::time::sleep(Duration::from_secs(2)).await;
        tokio::time::timeout(
            Duration::from_secs(5),
            sqlx::query("SELECT 1").execute(&mut *connection),
        )
        .await
        .map_err(|_| RuntimeError::Database)?
        .map_err(|_| RuntimeError::Database)?;
    }
}

/// Read-only runtime admission. No migrations, CREATE, GRANT, role changes, or
/// provisioning. Uses the existing live pg_tde catalog/function probe pattern.
pub async fn check_database(pool: &PgPool) -> Result<(), RuntimeError> {
    check_database_mode(pool, false).await
}

/// Shared-budget admission for the new public worker; legacy check_database is
/// retained for old isolated fixture contracts, not selected by normal work().
pub async fn check_database_shared_budget(pool: &PgPool) -> Result<(), RuntimeError> {
    check_database_mode(pool, true).await
}

async fn check_database_mode(pool: &PgPool, budgeted: bool) -> Result<(), RuntimeError> {
    let allowed: bool = sqlx::query_scalar(WRITER_ROLE_ALLOWED)
        .bind(budgeted)
        .fetch_one(pool)
        .await
        .map_err(|_| RuntimeError::Admission)?;
    if !allowed {
        return Err(RuntimeError::Admission);
    }
    let encrypted: bool = sqlx::query_scalar(
        "SELECT current_setting('server_version_num')::int BETWEEN 170000 AND 179999
         AND current_setting('default_table_access_method') = 'tde_heap'
         AND current_setting('pg_tde.enforce_encryption', true) IS NOT DISTINCT FROM 'on'
         AND current_setting('pg_tde.wal_encrypt', true) IS NOT DISTINCT FROM 'on'
         AND EXISTS (SELECT 1 FROM pg_catalog.pg_extension WHERE extname = 'pg_tde')
         AND EXISTS (SELECT 1 FROM pg_catalog.pg_class c
             JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace
             JOIN pg_catalog.pg_am a ON a.oid = c.relam
             WHERE n.nspname = 'public' AND c.relname = 'slack_users'
                  AND c.relkind = 'r' AND a.amname = 'tde_heap')
          AND (NOT $1::boolean OR EXISTS (SELECT 1 FROM pg_catalog.pg_class c
              JOIN pg_catalog.pg_namespace n ON n.oid=c.relnamespace
              JOIN pg_catalog.pg_am a ON a.oid=c.relam
              WHERE n.nspname='public' AND c.relname='slack_method_budget'
                  AND c.relkind='r' AND a.amname='tde_heap'))",
    )
    .bind(budgeted)
    .fetch_one(pool)
    .await
    .map_err(|_| RuntimeError::Admission)?;
    if !encrypted {
        return Err(RuntimeError::Admission);
    }
    let schemas: Vec<String> = sqlx::query_scalar(
        "SELECT n.nspname::text FROM pg_catalog.pg_proc p
         JOIN pg_catalog.pg_namespace n ON n.oid = p.pronamespace
         JOIN pg_catalog.pg_depend d ON d.classid = 'pg_catalog.pg_proc'::regclass
             AND d.objid = p.oid AND d.objsubid = 0 AND d.deptype = 'e'
             AND d.refclassid = 'pg_catalog.pg_extension'::regclass
         JOIN pg_catalog.pg_extension e ON e.oid = d.refobjid
         WHERE e.extname = 'pg_tde' AND p.proname = 'pg_tde_is_encrypted'
             AND p.prokind = 'f' AND p.pronargs = 1 AND p.pronargdefaults = 0
             AND p.provariadic = 0 AND NOT p.proretset
             AND p.proargtypes[0] = 'pg_catalog.regclass'::regtype
             AND p.prorettype = 'pg_catalog.bool'::regtype",
    )
    .fetch_all(pool)
    .await
    .map_err(|_| RuntimeError::Admission)?;
    if schemas.len() != 1 {
        return Err(RuntimeError::Admission);
    }
    let inspection = format!(
        "SELECT \"{}\".pg_tde_is_encrypted($1::bigint::pg_catalog.oid::pg_catalog.regclass)",
        schemas[0].replace('"', "\"\"")
    );
    let relations: Vec<i64> = sqlx::query_scalar(
        "WITH base AS (SELECT c.oid, c.reltoastrelid FROM pg_catalog.pg_class c
             JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace
              WHERE n.nspname = 'public' AND c.relkind = 'r'
                AND (c.relname='slack_users' OR ($1::boolean AND c.relname='slack_method_budget'))),
         heaps AS (SELECT oid FROM base UNION SELECT reltoastrelid FROM base WHERE reltoastrelid <> 0),
         relations AS (SELECT oid FROM heaps UNION SELECT i.indexrelid FROM pg_catalog.pg_index i
             JOIN heaps h ON h.oid = i.indrelid)
          SELECT oid::bigint FROM relations",
     ).bind(budgeted).fetch_all(pool).await.map_err(|_| RuntimeError::Admission)?;
    if relations.is_empty() {
        return Err(RuntimeError::Admission);
    }
    for relation in relations {
        let encrypted: Option<bool> = sqlx::query_scalar(&inspection)
            .bind(relation)
            .fetch_one(pool)
            .await
            .map_err(|_| RuntimeError::Admission)?;
        if encrypted != Some(true) {
            return Err(RuntimeError::Admission);
        }
    }
    Ok(())
}

// Includes inherited/PUBLIC grants and all SET ROLE reachable memberships.
// Only scope metadata/cache columns are readable. Shared mode adds precisely
// budget INSERT4 / UPDATE2; scope mutation, blocked INSERT and DELETE stay denied.
const WRITER_ROLE_ALLOWED: &str = r#"
WITH RECURSIVE reachable(oid) AS (
    SELECT oid FROM pg_catalog.pg_roles WHERE rolname IN (current_user, session_user)
    UNION
    SELECT m.roleid FROM pg_catalog.pg_auth_members m JOIN reachable r ON r.oid = m.member
), roles AS (
    SELECT r.* FROM pg_catalog.pg_roles r JOIN reachable x USING (oid)
), relations AS (
    SELECT c.* FROM pg_catalog.pg_class c
    JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace
    WHERE n.nspname = 'public' AND c.relkind IN ('r','p','v','m','f')
), columns AS (
    SELECT c.oid, c.relname, a.attnum, a.attname FROM relations c
    JOIN pg_catalog.pg_attribute a ON a.attrelid = c.oid WHERE a.attnum > 0 AND NOT a.attisdropped
), reads(name, column_name) AS (
    VALUES ('workspaces','id'),('workspaces','slack_team_id'),('workspaces','state'),
      ('channels','workspace_id'),('channels','id'),('channels','slack_channel_id'),('channels','collected'),('channels','kind'),
      ('collection_targets','workspace_id'),('collection_targets','channel_id'),('collection_targets','enabled'),
      ('slack_users','workspace_id'),('slack_users','slack_user_id'),('slack_users','avatar_bytes'),('slack_users','avatar_fetched_at'),
      ('slack_users','deleted'),('slack_users','bot_id'),('slack_users','avatar_retry_after'),
      ('messages','workspace_id'),('messages','channel_id'),('messages','author_slack_user_id'),('messages','state'),
      ('messages','source_team_id'),('messages','source_channel_id'),('messages','source_ts'),('messages','created_at'),
       ('deletion_tombstones','workspace_id'),('deletion_tombstones','channel_id'),('deletion_tombstones','source_ts')
    UNION ALL SELECT 'slack_method_budget', column_name FROM unnest(
       ARRAY['workspace_id','source_team_id','method','next_allowed_at','blocked']) AS c(column_name)
       WHERE $1::boolean
), updates(name, column_name) AS (
    VALUES ('slack_users','avatar_content_type'),('slack_users','avatar_bytes'),('slack_users','avatar_fetched_at'),
      ('slack_users','avatar_retry_after')
    UNION ALL SELECT 'slack_method_budget', column_name FROM unnest(
       ARRAY['next_allowed_at','blocked']) AS c(column_name) WHERE $1::boolean
), inserts(name, column_name) AS (
    SELECT 'slack_method_budget', column_name FROM unnest(
       ARRAY['workspace_id','source_team_id','method','next_allowed_at']) AS c(column_name)
       WHERE $1::boolean
)
SELECT
    NOT EXISTS (SELECT 1 FROM roles WHERE rolsuper OR rolbypassrls OR rolcreaterole
        OR rolcreatedb OR rolreplication OR pg_catalog.left(rolname, 3) = 'pg_')
    AND NOT EXISTS (SELECT 1 FROM pg_catalog.pg_auth_members m JOIN reachable r ON r.oid = m.member WHERE m.admin_option)
    AND NOT EXISTS (SELECT 1 FROM relations c JOIN reachable r ON r.oid = c.relowner)
    AND NOT EXISTS (SELECT 1 FROM pg_catalog.pg_namespace n JOIN reachable r ON r.oid = n.nspowner WHERE n.nspname = 'public')
    AND NOT EXISTS (SELECT 1 FROM pg_catalog.pg_database d JOIN reachable r ON r.oid = d.datdba WHERE d.datname = current_database())
    AND NOT EXISTS (SELECT 1 FROM roles r WHERE pg_catalog.has_schema_privilege(r.oid, 'public', 'CREATE')
        OR pg_catalog.has_schema_privilege(r.oid, 'public', 'USAGE WITH GRANT OPTION')
        OR pg_catalog.has_database_privilege(r.oid, current_database(), 'CREATE'))
    AND NOT EXISTS (SELECT 1 FROM roles r CROSS JOIN relations c
        WHERE pg_catalog.has_table_privilege(r.oid, c.oid, 'INSERT,UPDATE,DELETE,TRUNCATE,REFERENCES,TRIGGER')
            OR CASE WHEN pg_catalog.current_setting('server_version_num')::integer >= 170000
                THEN pg_catalog.has_table_privilege(r.oid, c.oid, 'MAINTAIN') ELSE false END
            OR pg_catalog.has_table_privilege(r.oid, c.oid, 'SELECT WITH GRANT OPTION')
            OR (c.relname NOT IN (SELECT name FROM reads) AND pg_catalog.has_table_privilege(r.oid, c.oid, 'SELECT')))
    AND NOT EXISTS (SELECT 1 FROM roles r CROSS JOIN columns c
        WHERE pg_catalog.has_column_privilege(r.oid, c.oid, c.attnum, 'REFERENCES')
            OR (pg_catalog.has_column_privilege(r.oid, c.oid, c.attnum, 'INSERT')
                AND NOT EXISTS (SELECT 1 FROM inserts a WHERE a.name=c.relname AND a.column_name=c.attname))
            OR (pg_catalog.has_column_privilege(r.oid, c.oid, c.attnum, 'UPDATE')
                AND NOT EXISTS (SELECT 1 FROM updates a WHERE a.name=c.relname AND a.column_name=c.attname))
            OR (pg_catalog.has_column_privilege(r.oid, c.oid, c.attnum, 'SELECT')
                AND NOT EXISTS (SELECT 1 FROM reads a WHERE a.name = c.relname AND a.column_name = c.attname))
            OR pg_catalog.has_column_privilege(r.oid, c.oid, c.attnum,
                'SELECT WITH GRANT OPTION,INSERT WITH GRANT OPTION,UPDATE WITH GRANT OPTION'))
    AND NOT EXISTS (SELECT 1 FROM roles r CROSS JOIN pg_catalog.pg_class c
        JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace WHERE n.nspname = 'public' AND c.relkind = 'S'
            AND (c.relowner = r.oid OR pg_catalog.has_sequence_privilege(r.oid, c.oid, 'USAGE,UPDATE')
                OR pg_catalog.has_sequence_privilege(r.oid, c.oid, 'SELECT WITH GRANT OPTION')))
    AND NOT EXISTS (SELECT 1 FROM roles r CROSS JOIN pg_catalog.pg_proc p
        JOIN pg_catalog.pg_namespace n ON n.oid = p.pronamespace WHERE n.nspname = 'public' AND p.prosecdef
            AND (p.proowner = r.oid OR pg_catalog.has_function_privilege(r.oid, p.oid, 'EXECUTE')))
    AND pg_catalog.has_schema_privilege(current_user, 'public', 'USAGE')
    AND NOT EXISTS (SELECT 1 FROM reads required
        WHERE NOT pg_catalog.has_column_privilege(current_user, 'public.' || required.name, required.column_name, 'SELECT'))
    AND NOT EXISTS (SELECT 1 FROM updates required
        WHERE NOT pg_catalog.has_column_privilege(current_user, 'public.' || required.name, required.column_name, 'UPDATE'))
    AND NOT EXISTS (SELECT 1 FROM inserts required
        WHERE NOT pg_catalog.has_column_privilege(current_user, 'public.' || required.name, required.column_name, 'INSERT'))
"#;

pub fn run<I, T>(arguments: I) -> std::process::ExitCode
where
    I: IntoIterator<Item = T>,
    T: Into<OsString> + Clone,
{
    use clap::{Parser, Subcommand, error::ErrorKind};
    #[derive(Parser)]
    #[command(
        name = "slacklogger-avatars",
        bin_name = "slacklogger-avatars",
        version
    )]
    struct Cli {
        #[arg(long, value_name = "ABSOLUTE_PATH")]
        config: PathBuf,
        #[command(subcommand)]
        command: Command,
    }
    #[derive(Clone, Copy, Subcommand)]
    enum Command {
        Check,
        Once,
        Run,
        LegacyOnce,
        LegacyRun,
    }
    let cli = match Cli::try_parse_from(arguments) {
        Ok(cli) => cli,
        Err(error)
            if matches!(
                error.kind(),
                ErrorKind::DisplayHelp | ErrorKind::DisplayVersion
            ) =>
        {
            let _ = error.print();
            return std::process::ExitCode::SUCCESS;
        }
        Err(_) => {
            eprintln!("avatar_arguments_invalid");
            return std::process::ExitCode::from(2);
        }
    };
    let result = check(cli.config).and_then(|config| match cli.command {
        Command::Check => {
            println!(
                "avatar_check_ok mode={} scope={}",
                config.mode.code(),
                config.target.code()
            );
            Ok(())
        }
        Command::Once | Command::Run | Command::LegacyOnce | Command::LegacyRun => {
            let legacy = matches!(cli.command, Command::LegacyOnce | Command::LegacyRun);
            config.mode.require_execution(legacy)?;
            let runtime = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .map_err(|_| RuntimeError::Configuration)?;
            let periodic = matches!(cli.command, Command::Run | Command::LegacyRun);
            println!(
                "avatar_start mode={} scope={}",
                config.mode.code(),
                config.target.code()
            );
            let result = runtime.block_on(async {
                if legacy {
                    work_legacy(config, periodic).await
                } else {
                    work(config, periodic).await
                }
            });
            runtime.shutdown_timeout(CLOSE_TIMEOUT);
            result
        }
    });
    match result {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("{error}");
            std::process::ExitCode::from(1)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const INTERVALS: [u64; 8] = [1000, 2000, 3000, 4000, 5000, 6000, 7000, 8000];

    fn document(version: u32) -> serde_json::Value {
        json!({"version":version,"database_url_file":"/synthetic/database.url",
            "slack_token_file":"/synthetic/token","workspace_id":Uuid::from_u128(1),
            "channel_id":Uuid::from_u128(2),"team_id":"T123"})
    }

    fn workspace_document() -> serde_json::Value {
        json!({"version":3,"database_url_file":"/synthetic/database.url",
            "slack_token_file":"/synthetic/token","workspace_id":Uuid::from_u128(1),
            "team_id":"T123","max_candidates_per_cycle":60,
            "method_minimum_intervals_ms":INTERVALS})
    }

    fn plan(value: serde_json::Value) -> Result<(Target, Mode), RuntimeError> {
        let document: Document =
            serde_json::from_value(value).map_err(|_| RuntimeError::Configuration)?;
        plan_from_document(&document)
    }

    fn policy() -> Mode {
        Mode::SharedBudget(SlackMethodPolicy::new(INTERVALS).unwrap())
    }

    #[test]
    fn strict_budgeted_schema_requires_all_explicit_positive_spacings() {
        assert_eq!(
            plan(document(1)),
            Ok((Target::Channel(Uuid::from_u128(2)), Mode::LegacyUnbudgeted))
        );
        assert_eq!(plan(document(2)), Err(RuntimeError::Configuration));
        for intervals in [
            serde_json::to_value([0u64; 8]).unwrap(),
            json!([1, 2]),
            json!([1, 2, 3, 4, 5, 6, 7, -1]),
            serde_json::to_value([u64::MAX; 8]).unwrap(),
            serde_json::Value::Null,
        ] {
            let mut value = document(2);
            value["method_minimum_intervals_ms"] = intervals;
            assert_eq!(plan(value), Err(RuntimeError::Configuration));
        }
        let mut value = document(2);
        value["method_minimum_intervals_ms"] = json!(INTERVALS);
        assert_eq!(
            plan(value.clone()),
            Ok((Target::Channel(Uuid::from_u128(2)), policy()))
        );
        value["version"] = 1.into();
        assert_eq!(
            plan(value),
            Err(RuntimeError::Configuration),
            "v1 must not silently accept new mode fields"
        );
        let mut value = document(2);
        value["method_minimum_intervals_ms"] = json!(INTERVALS);
        value["use_shared_budget"] = true.into();
        assert_eq!(plan(value), Err(RuntimeError::Configuration));
    }

    #[test]
    fn version_one_and_two_keep_channel_scope_and_reject_version_three_fields() {
        let mut v2 = document(2);
        v2["method_minimum_intervals_ms"] = json!(INTERVALS);
        let mut with_limit = v2.clone();
        with_limit["max_candidates_per_cycle"] = 60.into();
        assert_eq!(plan(with_limit), Err(RuntimeError::Configuration));
        let mut null_channel = v2.clone();
        null_channel["channel_id"] = serde_json::Value::Null;
        assert_eq!(plan(null_channel), Err(RuntimeError::Configuration));
        let mut nil_channel = v2;
        nil_channel["channel_id"] = json!(Uuid::nil());
        assert_eq!(plan(nil_channel), Err(RuntimeError::Configuration));

        let mut v1 = document(1);
        v1["max_candidates_per_cycle"] = 60.into();
        assert_eq!(plan(v1), Err(RuntimeError::Configuration));
    }

    #[test]
    fn version_three_is_workspace_scoped_and_shared_budget_only() {
        assert_eq!(
            plan(workspace_document()),
            Ok((Target::Workspace { limit: 60 }, policy()))
        );

        let mut value = workspace_document();
        value["max_candidates_per_cycle"] = 200.into();
        assert!(plan(value).is_ok(), "200 is the largest accepted limit");

        for limit in [serde_json::Value::from(0), 201.into()] {
            let mut value = workspace_document();
            value["max_candidates_per_cycle"] = limit;
            assert_eq!(plan(value), Err(RuntimeError::Configuration));
        }
        let mut value = workspace_document();
        value
            .as_object_mut()
            .unwrap()
            .remove("max_candidates_per_cycle");
        assert_eq!(plan(value), Err(RuntimeError::Configuration));

        let mut value = workspace_document();
        value["channel_id"] = json!(Uuid::from_u128(2));
        assert_eq!(
            plan(value),
            Err(RuntimeError::Configuration),
            "channel_id is removed in v3"
        );
        let mut value = workspace_document();
        value["channel_id"] = serde_json::Value::Null;
        assert_eq!(
            plan(value),
            Err(RuntimeError::Configuration),
            "null channel_id is rejected"
        );

        let mut value = workspace_document();
        value
            .as_object_mut()
            .unwrap()
            .remove("method_minimum_intervals_ms");
        assert_eq!(
            plan(value),
            Err(RuntimeError::Configuration),
            "v3 has no legacy_unbudgeted form"
        );
        let mut value = workspace_document();
        value["method_minimum_intervals_ms"] = json!([1, 2]);
        assert_eq!(plan(value), Err(RuntimeError::Configuration));

        let mut value = workspace_document();
        value.as_object_mut().unwrap().remove("workspace_id");
        assert_eq!(plan(value), Err(RuntimeError::Configuration));
        let mut value = workspace_document();
        value.as_object_mut().unwrap().remove("team_id");
        assert_eq!(plan(value), Err(RuntimeError::Configuration));

        let mut value = workspace_document();
        value["use_shared_budget"] = true.into();
        assert_eq!(plan(value), Err(RuntimeError::Configuration));
        let mut value = workspace_document();
        value["version"] = 4.into();
        assert_eq!(plan(value), Err(RuntimeError::Configuration));
    }

    #[test]
    fn execution_never_silently_selects_legacy_unbudgeted() {
        let shared = policy();
        assert_eq!(
            Mode::LegacyUnbudgeted.require_execution(false),
            Err(RuntimeError::Configuration)
        );
        assert_eq!(Mode::LegacyUnbudgeted.require_execution(true), Ok(()));
        assert_eq!(shared.require_execution(false), Ok(()));
        assert_eq!(
            shared.require_execution(true),
            Err(RuntimeError::Configuration)
        );
    }

    #[test]
    fn advisory_lock_keys_keep_version_one_two_text_and_scope_version_three_to_workspace() {
        let workspace = Uuid::from_u128(1);
        let channel = Uuid::from_u128(2);
        assert_eq!(
            lock_key(workspace, Target::Channel(channel)),
            "slacklogger.avatars.v1:00000000-0000-0000-0000-000000000001:00000000-0000-0000-0000-000000000002"
        );
        assert_eq!(
            lock_key(workspace, Target::Workspace { limit: 60 }),
            "slacklogger.avatars.v3:00000000-0000-0000-0000-000000000001"
        );
        assert_ne!(
            lock_key(workspace, Target::Workspace { limit: 60 }),
            lock_key(workspace, Target::Channel(channel))
        );
        assert_eq!(
            lock_key(workspace, Target::Workspace { limit: 1 }),
            lock_key(workspace, Target::Workspace { limit: 200 }),
            "the limit is not part of the workspace lock"
        );
    }

    #[test]
    fn failures_map_to_fixed_retry_periods() {
        assert_eq!(failure_retry_seconds(SourceError::Scope), 24 * 60 * 60);
        assert_eq!(failure_retry_seconds(SourceError::Image), 24 * 60 * 60);
        assert_eq!(failure_retry_seconds(SourceError::Transport), 60 * 60);
        assert_eq!(failure_retry_seconds(SourceError::Response), 60 * 60);
    }

    #[test]
    fn candidate_limit_is_per_target() {
        assert_eq!(
            Target::Channel(Uuid::from_u128(2)).candidate_limit(),
            CANDIDATE_LIMIT
        );
        assert_eq!(Target::Workspace { limit: 60 }.candidate_limit(), 60);
    }

    #[test]
    fn inline_wait_bounds() {
        let margin = INLINE_DEFER_MARGIN;
        let none = Duration::ZERO;
        // Zero and a typical 3 second users.info gap, first attempt.
        assert_eq!(inline_wait(Duration::ZERO, 0, none), Some(margin));
        assert_eq!(
            inline_wait(Duration::from_secs(3), 0, none),
            Some(Duration::from_secs(3) + margin)
        );
        // Exactly 10 seconds is inline; 10.001 seconds ends the cycle.
        assert_eq!(
            inline_wait(Duration::from_secs(10), 0, none),
            Some(Duration::from_secs(10) + margin)
        );
        assert_eq!(inline_wait(Duration::from_millis(10_001), 0, none), None);
        // Second inline attempt is allowed; the third deferral ends the cycle.
        assert!(inline_wait(Duration::from_secs(3), 1, none).is_some());
        assert_eq!(inline_wait(Duration::from_secs(3), 2, none), None);
        assert_eq!(inline_wait(Duration::from_secs(3), 3, none), None);
        // The per-cycle total is inclusive: exactly 600 seconds is allowed.
        let almost_full = INLINE_DEFER_CYCLE_TOTAL - Duration::from_secs(10) - margin;
        assert_eq!(
            inline_wait(Duration::from_secs(10), 0, almost_full),
            Some(Duration::from_secs(10) + margin)
        );
        assert_eq!(
            inline_wait(
                Duration::from_secs(10),
                0,
                almost_full + Duration::from_millis(1)
            ),
            None
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn normal_work_rejects_v1_before_pool_or_provider_initialization() {
        let config = CheckedConfig {
            database: Database::parse(
                b"postgresql://synthetic:synthetic@127.0.0.1:55435/synthetic",
            )
            .unwrap(),
            token: "synthetic-token".into(),
            workspace_id: Uuid::from_u128(1),
            team_id: "T123".into(),
            target: Target::Channel(Uuid::from_u128(2)),
            mode: Mode::LegacyUnbudgeted,
        };
        assert_eq!(work(config, false).await, Err(RuntimeError::Configuration));
    }
}
