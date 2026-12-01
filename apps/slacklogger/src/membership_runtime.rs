//! Explicit membership worker; checking is synchronous and entirely local.
//! Administrative configuration, migrations and identity provisioning are not
//! worker operations. Durable admission, leases and retry policy belong to the store.
//! Acquisition defaults to 240 seconds independently of the configured
//! freshness and interval. Rows created by directory reconciliation use 259200
//! seconds of freshness and 172800 seconds of interval (72 and 48 hours); the
//! 24 hour margin covers acquisition, queueing and 30-minute failure retries.
//! interval < freshness alone does not guarantee continuous access, and the
//! published expiry is also capped by the directory evidence expiry.

use archive_adapters::membership_sync::PgMembershipSync;
use archive_adapters::slack_budget::PgSlackRequestBudget;
use archive_core::directory::{DirectoryScope, MAX_DIRECTORY_TARGETS};
use archive_core::membership::{
    MembershipScope, MembershipSource, MembershipSyncError, MembershipSyncStore,
    synchronize_membership,
};
use archive_core::slack_budget::{SlackBudgetScope, SlackMethodPolicy, SlackRequestBudget};
use archive_sources::membership::{
    MembershipHttpTransport, MembershipToken, ReqwestMembershipTransport,
};
use chrono::{DateTime, Utc};
use serde::Deserialize;
use sqlx::{ConnectOptions, postgres::PgPoolOptions};
use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::OsString,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use crate::browser_runtime::{Database, check_environment, read_private_file};

#[path = "directory_membership_worker.rs"]
mod directory_worker;

const STARTUP_TIMEOUT: Duration = Duration::from_secs(20);
const CLOSE_TIMEOUT: Duration = Duration::from_secs(2);
const MAX_IDLE: Duration = Duration::from_secs(30);
const RETRY_IDLE: Duration = Duration::from_secs(5);
const BUDGET_SETTLE_TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
pub enum RuntimeError {
    #[error("membership_configuration_invalid")]
    Configuration,
    #[error("membership_file_invalid")]
    File,
    #[error("membership_environment_invalid")]
    Environment,
    #[error("membership_database_unavailable")]
    Database,
    #[error("membership_admission_rejected")]
    Admission,
    #[error("membership_provider_unavailable")]
    Provider,
    #[error("membership_cycle_failed")]
    Cycle,
    #[error("membership_signal_unavailable")]
    Signal,
    #[error("membership_shutdown_timeout")]
    Shutdown,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Document {
    version: u32,
    database_url_file: PathBuf,
    slack_token_file: PathBuf,
    scopes: Option<Vec<MembershipScope>>,
    directory_scopes: Option<Vec<DirectoryScope>>,
    #[serde(default = "default_acquisition_timeout")]
    acquisition_timeout_seconds: u64,
    #[serde(default, deserialize_with = "method_intervals")]
    method_minimum_intervals_ms: Option<[u64; 8]>,
}

fn method_intervals<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<[u64; 8]>, D::Error> {
    <[u64; 8]>::deserialize(deserializer).map(Some)
}

fn default_acquisition_timeout() -> u64 {
    240
}

/// Intentionally opaque, without Debug or serialization implementations.
pub struct CheckedConfig {
    database: Database,
    token: String,
    scopes: ScopeSelection,
    acquisition_timeout: Duration,
    method_policy: Option<SlackMethodPolicy>,
}

enum ScopeSelection {
    Fixed(Vec<MembershipScope>),
    Directory(Vec<DirectoryScope>),
}

/// Opens only explicitly named, descriptor-validated private files. No runtime,
/// pool, provider or HTTP client is constructed here.
pub fn check(path: impl AsRef<Path>) -> Result<CheckedConfig, RuntimeError> {
    check_environment().map_err(|_| RuntimeError::Environment)?;
    let bytes = read_private_file(path.as_ref(), 1024 * 1024).map_err(|_| RuntimeError::File)?;
    let doc: Document = serde_json::from_slice(&bytes).map_err(|_| RuntimeError::Configuration)?;
    if !(1..=300).contains(&doc.acquisition_timeout_seconds) {
        return Err(RuntimeError::Configuration);
    }
    let mut targets = BTreeSet::new();
    let mut external = BTreeSet::new();
    let mut teams = BTreeMap::new();
    let scopes = match (doc.version, doc.scopes, doc.directory_scopes) {
        (1, Some(scopes), None) if (1..=MAX_DIRECTORY_TARGETS).contains(&scopes.len()) => {
            for scope in &scopes {
                scope.validate().map_err(|_| RuntimeError::Configuration)?;
                if !targets.insert((scope.workspace_id, scope.channel_id))
                    || !external.insert((scope.workspace_id, scope.slack_channel_id.clone()))
                    || teams
                        .insert(scope.workspace_id, scope.slack_team_id.clone())
                        .is_some_and(|team| team != scope.slack_team_id)
                {
                    return Err(RuntimeError::Configuration);
                }
            }
            ScopeSelection::Fixed(scopes)
        }
        (2, None, Some(scopes)) if (1..=MAX_DIRECTORY_TARGETS).contains(&scopes.len()) => {
            for scope in &scopes {
                scope.validate().map_err(|_| RuntimeError::Configuration)?;
                if !targets.insert((scope.workspace_id, scope.channel_id))
                    || !external.insert((scope.workspace_id, scope.channel_slack_id.clone()))
                    || teams
                        .insert(scope.workspace_id, scope.team_id.clone())
                        .is_some_and(|team| team != scope.team_id)
                {
                    return Err(RuntimeError::Configuration);
                }
            }
            ScopeSelection::Directory(scopes)
        }
        _ => return Err(RuntimeError::Configuration),
    };
    let method_policy = match &scopes {
        ScopeSelection::Directory(_) => Some(
            SlackMethodPolicy::new(
                doc.method_minimum_intervals_ms
                    .ok_or(RuntimeError::Configuration)?,
            )
            .map_err(|_| RuntimeError::Configuration)?,
        ),
        ScopeSelection::Fixed(_) => {
            if doc.method_minimum_intervals_ms.is_some() {
                return Err(RuntimeError::Configuration);
            }
            None
        }
    };
    let database_bytes =
        read_private_file(&doc.database_url_file, 8192).map_err(|_| RuntimeError::File)?;
    let database = Database::parse(&database_bytes).map_err(|_| RuntimeError::Configuration)?;
    let token = read_private_file(&doc.slack_token_file, 4097).map_err(|_| RuntimeError::File)?;
    let token = token.strip_suffix(b"\n").unwrap_or(&token);
    if token.is_empty() || token.len() > 4096 || !token.iter().all(u8::is_ascii_graphic) {
        return Err(RuntimeError::Configuration);
    }
    let token = String::from_utf8(token.to_vec()).map_err(|_| RuntimeError::Configuration)?;
    Ok(CheckedConfig {
        database,
        token,
        scopes,
        acquisition_timeout: Duration::from_secs(doc.acquisition_timeout_seconds),
        method_policy,
    })
}

/// Fixed aggregate output, deliberately excluding identities and raw errors.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct CycleReport {
    pub completed: u32,
    pub deferred: u32,
    pub blocked: u32,
    pub failed: u32,
    pub active: u32,
    pub inactive: u32,
    pub pages: u32,
    next_retry: Option<DateTime<Utc>>,
}

impl CycleReport {
    /// Durable deadlines govern retries; bounded polling also detects operator
    /// corrections. All failures have a nonzero backoff, including stale dates.
    pub fn idle_wait(&self, now: DateTime<Utc>) -> Duration {
        let fallback = if self.completed > 0 || self.failed > 0 {
            RETRY_IDLE
        } else {
            MAX_IDLE
        };
        self.next_retry
            .map(|deadline| (deadline - now).to_std().unwrap_or_default())
            .unwrap_or(fallback)
            .min(fallback)
            .clamp(Duration::from_secs(1), MAX_IDLE)
    }

    fn print(&self) {
        println!(
            "membership_cycle completed={} deferred={} blocked={} failed={} active={} inactive={} pages={}",
            self.completed,
            self.deferred,
            self.blocked,
            self.failed,
            self.active,
            self.inactive,
            self.pages,
        );
    }
}

/// Synthetic coordination seam; no provider is selected through CLI/config.
/// Scopes run sequentially. Dropping this future drops the in-flight acquisition
/// or store operation; there are no spawned scope tasks or per-page commits.
/// Already completed scopes remain committed; atomic publication is per scope.
/// Core passes the admitted attempt to the source and rejects evidence bound to
/// any other claim before invoking the store's atomic commit.
pub async fn synchronize_scopes(
    store: &dyn MembershipSyncStore,
    source: &dyn MembershipSource,
    scopes: &[MembershipScope],
    timeout: Duration,
) -> CycleReport {
    let mut report = CycleReport::default();
    for scope in scopes {
        match synchronize_membership(store, source, scope, timeout).await {
            Ok(summary) => {
                report.completed += 1;
                report.active += summary.active;
                report.inactive += summary.inactive;
                report.pages += summary.pages;
            }
            Err(MembershipSyncError::Deferred { retry_at }) => {
                report.deferred += 1;
                report.next_retry =
                    Some(report.next_retry.map_or(retry_at, |old| old.min(retry_at)));
            }
            Err(MembershipSyncError::Blocked) => report.blocked += 1,
            Err(_) => report.failed += 1,
        }
    }
    report
}

/// SIGINT/SIGTERM cancel startup, acquisition and idle waits alike. The pool
/// outlives the canceled work future so close is explicitly bounded afterward.
#[cfg(unix)]
pub async fn work(config: CheckedConfig, periodic: bool) -> Result<(), RuntimeError> {
    use tokio::signal::unix::{SignalKind, signal};
    let mut interrupt = signal(SignalKind::interrupt()).map_err(|_| RuntimeError::Signal)?;
    let mut terminate = signal(SignalKind::terminate()).map_err(|_| RuntimeError::Signal)?;
    let options = config
        .database
        .options()
        .map_err(|_| RuntimeError::Environment)?
        .application_name("slacklogger-membership")
        .disable_statement_logging();
    let pool = PgPoolOptions::new()
        .max_connections(4)
        .min_connections(0)
        .acquire_timeout(Duration::from_secs(5))
        .idle_timeout(Duration::from_secs(60))
        .max_lifetime(Duration::from_secs(600))
        .after_connect(|connection, _| {
            Box::pin(async move {
                sqlx::query(
                    "SET SESSION CHARACTERISTICS AS TRANSACTION ISOLATION LEVEL READ COMMITTED",
                )
                .execute(connection)
                .await
                .map_err(|_| sqlx::Error::Protocol("membership_database_unavailable".into()))?;
                Ok(())
            })
        })
        .connect_lazy_with(options);
    // Exact per-workspace Arcs outlive the cancellable coordinator and every
    // transport clone, including startup errors. No constructor performs HTTP.
    let mut budgets: BTreeMap<uuid::Uuid, Arc<dyn SlackRequestBudget>> = BTreeMap::new();
    if let ScopeSelection::Directory(targets) = &config.scopes {
        for target in targets {
            if budgets.contains_key(&target.workspace_id) {
                continue;
            }
            let scope = SlackBudgetScope::new(target.workspace_id, target.team_id.clone())
                .map_err(|_| RuntimeError::Configuration)?;
            budgets.insert(
                target.workspace_id,
                Arc::new(
                    PgSlackRequestBudget::new(pool.clone(), scope)
                        .map_err(|_| RuntimeError::Configuration)?,
                ),
            );
        }
    }
    let result = {
        let worker = async {
            let store = PgMembershipSync::new(pool.clone());
            let admission = async {
                match config.method_policy {
                    Some(_) => store.check_budget_role().await,
                    None => store.check_role().await,
                }
            };
            tokio::time::timeout(STARTUP_TIMEOUT, admission)
                .await
                .map_err(|_| RuntimeError::Database)?
                .map_err(|_| RuntimeError::Admission)?;
            // Construct the real acquisition component only after role admission.
            let source = match &config.scopes {
                ScopeSelection::Fixed(_) => Some(
                    crate::membership_source::build_source(config.token.clone())
                        .map_err(|_| RuntimeError::Provider)?,
                ),
                ScopeSelection::Directory(_) => None,
            };
            // Version 2 rolls only four live claims at a time. Once remembers a
            // fixed terminal wave instead of renewing completed targets while
            // later channels are still traversing their first complete snapshot.
            let mut directory_worker = match &config.scopes {
                ScopeSelection::Directory(targets) => {
                    let policy = config.method_policy.ok_or(RuntimeError::Configuration)?;
                    let mut transports: BTreeMap<_, Arc<dyn MembershipHttpTransport>> =
                        BTreeMap::new();
                    for target in targets {
                        if transports.contains_key(&target.workspace_id) {
                            continue;
                        }
                        let budget = budgets
                            .get(&target.workspace_id)
                            .ok_or(RuntimeError::Configuration)?
                            .clone();
                        let transport = ReqwestMembershipTransport::new(
                            MembershipToken::from_secret(config.token.clone())
                                .map_err(|_| RuntimeError::Provider)?,
                        )
                        .and_then(|transport| transport.with_budget(budget, policy))
                        .map_err(|_| RuntimeError::Provider)?;
                        transports.insert(target.workspace_id, Arc::new(transport));
                    }
                    Some(
                        directory_worker::DirectoryMembershipWorker::new(
                            targets.clone(),
                            transports,
                            config.acquisition_timeout,
                            !periodic,
                        )
                        .map_err(|_| RuntimeError::Provider)?,
                    )
                }
                ScopeSelection::Fixed(_) => None,
            };
            let mut once_failed = false;
            loop {
                let report = match &config.scopes {
                    ScopeSelection::Fixed(scopes) => {
                        synchronize_scopes(
                            &store,
                            source.as_ref().ok_or(RuntimeError::Provider)?.as_ref(),
                            scopes,
                            config.acquisition_timeout,
                        )
                        .await
                    }
                    ScopeSelection::Directory(_) => {
                        directory_worker
                            .as_mut()
                            .ok_or(RuntimeError::Provider)?
                            .cycle(&store)
                            .await
                    }
                };
                // Surface failed 429 persistence as a fixed database error;
                // never continue a periodic loop on a poisoned Arc.
                settle_budgets(&budgets).await?;
                report.print();
                once_failed |= report.failed > 0 || report.blocked > 0;
                if !periodic
                    && directory_worker
                        .as_ref()
                        .is_none_or(|worker| worker.wave_finished())
                {
                    return if !once_failed {
                        Ok(())
                    } else {
                        Err(RuntimeError::Cycle)
                    };
                }
                tokio::time::sleep(report.idle_wait(Utc::now())).await;
            }
        };
        tokio::select! {
            biased;
            _ = interrupt.recv() => Ok(()),
            _ = terminate.recv() => Ok(()),
            result = worker => result,
        }
    };
    let settled = settle_budgets(&budgets).await;
    let closed = tokio::time::timeout(CLOSE_TIMEOUT, pool.close()).await;
    settled?;
    result?;
    closed.map_err(|_| RuntimeError::Shutdown)?;
    Ok(())
}

async fn settle_budgets(
    budgets: &BTreeMap<uuid::Uuid, Arc<dyn SlackRequestBudget>>,
) -> Result<(), RuntimeError> {
    // Drain every workspace even if one reports a failure. The whole barrier is
    // bounded; returning Database on timeout is not proof of restart durability.
    tokio::time::timeout(BUDGET_SETTLE_TIMEOUT, async {
        let mut failed = false;
        for budget in budgets.values() {
            failed |= archive_sources::avatar::settle_budget(budget)
                .await
                .is_err();
        }
        if failed {
            Err(RuntimeError::Database)
        } else {
            Ok(())
        }
    })
    .await
    .map_err(|_| RuntimeError::Database)?
}

#[cfg(not(unix))]
pub async fn work(_config: CheckedConfig, _periodic: bool) -> Result<(), RuntimeError> {
    Err(RuntimeError::Configuration)
}

/// No default command, implicit paths, environment credentials or argument echo.
pub fn run<I, T>(arguments: I) -> std::process::ExitCode
where
    I: IntoIterator<Item = T>,
    T: Into<OsString> + Clone,
{
    use clap::{Parser, Subcommand, error::ErrorKind};
    #[derive(Parser)]
    #[command(
        name = "slacklogger-membership",
        bin_name = "slacklogger-membership",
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
            eprintln!("membership_arguments_invalid");
            return std::process::ExitCode::from(2);
        }
    };
    let result = check(cli.config).and_then(|config| match cli.command {
        Command::Check => {
            println!("membership_check_ok");
            Ok(())
        }
        Command::Once | Command::Run => {
            let runtime = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .map_err(|_| RuntimeError::Configuration)?;
            let result = runtime.block_on(work(config, matches!(cli.command, Command::Run)));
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
