//! Explicit single-workspace account registration worker. No public listener,
//! collection-target creation, schema migration, or environment credentials.

use archive_adapters::slack_budget::PgSlackRequestBudget;
use archive_adapters::workspace_directory::{DirectoryGate, PgWorkspaceDirectory};
use archive_core::directory::{
    DirectoryError, DirectoryScope, DirectorySource, WorkspaceDirectoryScope,
};
use archive_core::membership::{
    MAX_DIRECTORY_INTERVAL_SECONDS, MAX_FRESHNESS_SECONDS, MEMBERSHIP_FRESHNESS_SECONDS,
    directory_freshness_covers_membership,
};
use archive_core::slack_budget::{SlackBudgetScope, SlackMethodPolicy, SlackRequestBudget};
use serde::Deserialize;
use sqlx::{ConnectOptions, PgConnection, PgPool, postgres::PgPoolOptions};
use std::{
    ffi::OsString,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use crate::browser_runtime::{Database, check_environment, read_private_file};

const STARTUP_TIMEOUT: Duration = Duration::from_secs(20);
const CLOSE_TIMEOUT: Duration = Duration::from_secs(2);
const BUDGET_SETTLE_TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
pub enum RuntimeError {
    #[error("directory_configuration_invalid")]
    Configuration,
    #[error("directory_file_invalid")]
    File,
    #[error("directory_environment_invalid")]
    Environment,
    #[error("directory_database_unavailable")]
    Database,
    #[error("directory_admission_rejected")]
    Admission,
    #[error("directory_worker_already_running")]
    Busy,
    #[error("directory_provider_unavailable")]
    Provider,
    #[error("directory_cycle_failed")]
    Cycle,
    #[error("directory_worker_blocked")]
    Blocked,
    #[error("directory_attempt_deferred")]
    Deferred,
    #[error("directory_signal_unavailable")]
    Signal,
    #[error("directory_shutdown_timeout")]
    Shutdown,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Document {
    version: u32,
    database_url_file: PathBuf,
    slack_token_file: PathBuf,
    scope: ScopeDocument,
    targets: Option<Vec<DirectoryScope>>,
    #[serde(default, deserialize_with = "method_intervals")]
    method_minimum_intervals_ms: Option<[u64; 8]>,
    #[serde(default = "default_interval")]
    interval_seconds: u32,
    #[serde(default = "default_freshness")]
    freshness_seconds: u32,
}

fn method_intervals<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<[u64; 8]>, D::Error> {
    // Absent means legacy only; an explicitly supplied null is malformed, not
    // an instruction to select an unbudgeted fallback.
    <[u64; 8]>::deserialize(deserializer).map(Some)
}

#[derive(Deserialize)]
#[serde(untagged)]
enum ScopeDocument {
    Legacy(DirectoryScope),
    Workspace(WorkspaceDirectoryScope),
}

fn default_interval() -> u32 {
    300
}
fn default_freshness() -> u32 {
    900
}

/// Opaque validated private settings; check never constructs a network client.
pub struct CheckedConfig {
    database: Database,
    token: String,
    scope: WorkspaceDirectoryScope,
    targets: Vec<DirectoryScope>,
    legacy: Option<DirectoryScope>,
    interval_seconds: u32,
    freshness_seconds: u32,
    method_policy: Option<SlackMethodPolicy>,
}

pub fn check(path: impl AsRef<Path>) -> Result<CheckedConfig, RuntimeError> {
    check_environment().map_err(|_| RuntimeError::Environment)?;
    let bytes = read_private_file(path.as_ref(), 1024 * 1024).map_err(|_| RuntimeError::File)?;
    let doc: Document = serde_json::from_slice(&bytes).map_err(|_| RuntimeError::Configuration)?;
    if !(60..=MAX_DIRECTORY_INTERVAL_SECONDS).contains(&doc.interval_seconds)
        || !(300..=MAX_FRESHNESS_SECONDS).contains(&doc.freshness_seconds)
        || doc.freshness_seconds < doc.interval_seconds * 2
    {
        return Err(RuntimeError::Configuration);
    }
    let (scope, targets, legacy) = match (doc.version, doc.scope, doc.targets) {
        (1, ScopeDocument::Legacy(target), None) => {
            (target.workspace_scope(), vec![target.clone()], Some(target))
        }
        (2, ScopeDocument::Workspace(scope), Some(targets)) => (scope, targets, None),
        _ => return Err(RuntimeError::Configuration),
    };
    // Dynamic (v2) mode feeds membership: its freshness is capped by this
    // directory evidence, so it must outlast membership freshness plus slack.
    if legacy.is_none()
        && !directory_freshness_covers_membership(
            doc.freshness_seconds,
            doc.interval_seconds,
            MEMBERSHIP_FRESHNESS_SECONDS,
        )
    {
        return Err(RuntimeError::Configuration);
    }
    scope
        .validate_targets(&targets)
        .map_err(|_| RuntimeError::Configuration)?;
    let method_policy = if legacy.is_none() {
        Some(
            SlackMethodPolicy::new(
                doc.method_minimum_intervals_ms
                    .ok_or(RuntimeError::Configuration)?,
            )
            .map_err(|_| RuntimeError::Configuration)?,
        )
    } else {
        if doc.method_minimum_intervals_ms.is_some() {
            return Err(RuntimeError::Configuration);
        }
        None
    };
    let database = Database::parse(
        &read_private_file(&doc.database_url_file, 8192).map_err(|_| RuntimeError::File)?,
    )
    .map_err(|_| RuntimeError::Configuration)?;
    let token = read_private_file(&doc.slack_token_file, 4097).map_err(|_| RuntimeError::File)?;
    let token = token.strip_suffix(b"\n").unwrap_or(&token);
    if token.is_empty() || token.len() > 4096 || !token.iter().all(u8::is_ascii_graphic) {
        return Err(RuntimeError::Configuration);
    }
    Ok(CheckedConfig {
        database,
        token: String::from_utf8(token.to_vec()).map_err(|_| RuntimeError::Configuration)?,
        scope,
        targets,
        legacy,
        interval_seconds: doc.interval_seconds,
        freshness_seconds: doc.freshness_seconds,
        method_policy,
    })
}

async fn database_profile(pool: &PgPool) -> Result<(), RuntimeError> {
    let encrypted: bool = sqlx::query_scalar(
        "SELECT current_setting('server_version_num')::int BETWEEN 170000 AND 179999
         AND current_setting('default_table_access_method') = 'tde_heap'
         AND current_setting('pg_tde.enforce_encryption', true) IS NOT DISTINCT FROM 'on'
         AND current_setting('pg_tde.wal_encrypt', true) IS NOT DISTINCT FROM 'on'
         AND EXISTS (SELECT 1 FROM pg_catalog.pg_extension WHERE extname='pg_tde')
         AND NOT EXISTS (SELECT 1 FROM pg_catalog.pg_class c
             JOIN pg_catalog.pg_namespace n ON n.oid=c.relnamespace
             JOIN pg_catalog.pg_am a ON a.oid=c.relam
             WHERE n.nspname='public' AND c.relkind='r' AND a.amname <> 'tde_heap')",
    )
    .fetch_one(pool)
    .await
    .map_err(|_| RuntimeError::Database)?;
    if encrypted {
        Ok(())
    } else {
        Err(RuntimeError::Admission)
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

#[cfg(unix)]
pub async fn work(config: CheckedConfig, periodic: bool) -> Result<(), RuntimeError> {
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
        .application_name("slacklogger-directory")
        .disable_statement_logging();
    let pool = PgPoolOptions::new()
        .max_connections(3)
        .min_connections(0)
        .acquire_timeout(Duration::from_secs(5))
        .idle_timeout(Duration::from_secs(60))
        .max_lifetime(Duration::from_secs(600))
        .connect_lazy_with(options);
    let store = PgWorkspaceDirectory::new(pool.clone());
    // Retain this SAME Arc outside both cancellable futures. Constructors here
    // perform no HTTP/DB work; the source is still built only after admission.
    let budget: Option<Arc<dyn SlackRequestBudget>> = match config.method_policy {
        Some(_) => {
            let scope =
                SlackBudgetScope::new(config.scope.workspace_id, config.scope.team_id.clone())
                    .map_err(|_| RuntimeError::Configuration)?;
            Some(Arc::new(
                PgSlackRequestBudget::new(pool.clone(), scope)
                    .map_err(|_| RuntimeError::Configuration)?,
            ))
        }
        None => None,
    };
    let worker = async {
        let mut lock = tokio::time::timeout(STARTUP_TIMEOUT, async {
            database_profile(&pool).await?;
            match config.method_policy {
                Some(_) => store.check_budget_role().await,
                None => store.check_role().await,
            }
            .map_err(|_| RuntimeError::Admission)?;
            let mut connection = pool.acquire().await.map_err(|_| RuntimeError::Database)?;
            connection.close_on_drop();
            let acquired: bool = sqlx::query_scalar(
                "SELECT pg_catalog.pg_try_advisory_lock(pg_catalog.hashtextextended(
                 'slacklogger.directory.v1:' || $1::text,0))",
            )
            .bind(config.scope.workspace_id)
            .fetch_one(&mut *connection)
            .await
            .map_err(|_| RuntimeError::Database)?;
            if !acquired {
                return Err(RuntimeError::Busy);
            }
            Ok(connection)
        })
        .await
        .map_err(|_| RuntimeError::Database)??;
        let run = async {
            let source = match config.method_policy {
                Some(policy) => {
                    archive_sources::directory_transport::build_source_for_workspace_with_budget(
                        config.token.clone(),
                        &config.scope,
                        budget.as_ref().ok_or(RuntimeError::Configuration)?.clone(),
                        policy,
                    )
                }
                None => archive_sources::directory_transport::build_source(config.token.clone()),
            }
            .map_err(|_| RuntimeError::Provider)?;
            loop {
                let gate = match &config.legacy {
                    Some(target) => store.begin_attempt(target, config.interval_seconds).await,
                    None => {
                        store
                            .begin_workspace_attempt(
                                &config.scope,
                                &config.targets,
                                config.interval_seconds,
                            )
                            .await
                    }
                }
                .map_err(|_| RuntimeError::Admission)?;
                match gate {
                    DirectoryGate::Blocked => return Err(RuntimeError::Blocked),
                    DirectoryGate::Wait { seconds } => {
                        if !periodic {
                            return Err(RuntimeError::Deferred);
                        }
                        // Recheck administrative stops periodically even when a
                        // provider deadline is far in the future. No HTTP call.
                        tokio::time::sleep(Duration::from_secs(seconds.min(300))).await;
                        continue;
                    }
                    DirectoryGate::Ready => {}
                }
                let acquisition = async {
                    match &config.legacy {
                        Some(target) => source.acquire(target).await,
                        None => source.acquire_workspace(&config.scope).await,
                    }
                };
                let acquired = tokio::time::timeout(Duration::from_secs(120), acquisition)
                    .await
                    .unwrap_or(Err(DirectoryError::Unavailable));
                // A poisoned persistence gate is a database failure, not an
                // ordinary provider retry. Also drains an acquisition timeout.
                settle_budget(budget.as_ref()).await?;
                let mut wait_seconds = config.interval_seconds;
                let mut blocked = false;
                let successful = match acquired {
                    Ok(snapshot) => {
                        let reconciled = match &config.legacy {
                            Some(_) => {
                                store
                                    .reconcile(
                                        &snapshot,
                                        config.freshness_seconds,
                                        config.interval_seconds,
                                    )
                                    .await
                            }
                            None => {
                                store
                                    .reconcile_targets(
                                        &snapshot,
                                        &config.targets,
                                        config.freshness_seconds,
                                        config.interval_seconds,
                                    )
                                    .await
                            }
                        };
                        match reconciled {
                            Ok(report) => {
                                println!(
                                    "directory_cycle completed=1 failed=0 rate_limited=0 eligible={} registered={} inactive={} pages={}",
                                    report.eligible,
                                    report.registered,
                                    report.inactive,
                                    report.pages
                                );
                                true
                            }
                            Err(_) => {
                                println!("directory_cycle completed=0 failed=1 rate_limited=0");
                                false
                            }
                        }
                    }
                    Err(DirectoryError::RateLimited {
                        retry_after_seconds,
                    }) => {
                        wait_seconds = wait_seconds.max(retry_after_seconds);
                        println!("directory_cycle completed=0 failed=0 rate_limited=1");
                        false
                    }
                    Err(DirectoryError::Blocked) => {
                        blocked = true;
                        println!("directory_cycle completed=0 failed=1 rate_limited=1");
                        false
                    }
                    Err(_) => {
                        println!("directory_cycle completed=0 failed=1 rate_limited=0");
                        false
                    }
                };
                match &config.legacy {
                    Some(target) => store.defer(target, wait_seconds, blocked).await,
                    None => {
                        store
                            .defer_workspace(&config.scope, wait_seconds, blocked)
                            .await
                    }
                }
                .map_err(|_| RuntimeError::Database)?;
                if blocked {
                    return Err(RuntimeError::Blocked);
                }
                if !periodic {
                    return if successful {
                        Ok(())
                    } else {
                        Err(RuntimeError::Cycle)
                    };
                }
                tokio::time::sleep(Duration::from_secs(u64::from(wait_seconds.min(300)))).await;
            }
        };
        tokio::select! {
            result = run => result,
            result = monitor_lock(&mut lock) => result,
        }
    };
    let result = tokio::select! {
        biased;
        _ = interrupt.recv() => Ok(()),
        _ = terminate.recv() => Ok(()),
        result = worker => result,
    };
    // This barrier runs on success, failure and signal cancellation before pool
    // close/runtime shutdown. Its safe fixed error must not be swallowed.
    let settled = settle_budget(budget.as_ref()).await;
    let close = tokio::time::timeout(CLOSE_TIMEOUT, pool.close()).await;
    settled?;
    result?;
    close.map_err(|_| RuntimeError::Shutdown)?;
    Ok(())
}

async fn settle_budget(budget: Option<&Arc<dyn SlackRequestBudget>>) -> Result<(), RuntimeError> {
    let Some(budget) = budget else {
        return Ok(());
    };
    tokio::time::timeout(
        BUDGET_SETTLE_TIMEOUT,
        archive_sources::avatar::settle_budget(budget),
    )
    .await
    .map_err(|_| RuntimeError::Database)?
    .map_err(|_| RuntimeError::Database)
}

#[cfg(not(unix))]
pub async fn work(_config: CheckedConfig, _periodic: bool) -> Result<(), RuntimeError> {
    Err(RuntimeError::Admission)
}

pub fn run<I, T>(arguments: I) -> std::process::ExitCode
where
    I: IntoIterator<Item = T>,
    T: Into<OsString> + Clone,
{
    use clap::{Parser, Subcommand, error::ErrorKind};
    #[derive(Parser)]
    #[command(
        name = "slacklogger-directory",
        bin_name = "slacklogger-directory",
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
            eprintln!("directory_arguments_invalid");
            return std::process::ExitCode::from(2);
        }
    };
    let result = check(cli.config).and_then(|config| match cli.command {
        Command::Check => {
            println!("directory_check_ok");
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
