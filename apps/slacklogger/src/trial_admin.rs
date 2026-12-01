//! Explicit trial administration. No discovery, provider, migration or listener.
//!
//! Strict JSON v1: {version, database_url_file, spec}. `spec` is the adapter's
//! TrialSpec. `check` reads only these two private files and stays synchronous;
//! DB operations connect only to the explicitly configured local DB. Legacy
//! adoption additionally requires a separate protected observation file.

use archive_adapters::trial_provisioning::{
    LegacyExpectation, PgTrialProvisioning, TrialError, TrialReport, TrialSpec,
};
use serde::Deserialize;
use sqlx::{ConnectOptions, postgres::PgPoolOptions};
use std::{
    ffi::OsString,
    path::{Path, PathBuf},
    time::Duration,
};

use crate::browser_runtime::{Database, check_environment, read_private_file};

const SETTINGS_LIMIT: usize = 128 * 1024;
const STARTUP_TIMEOUT: Duration = Duration::from_secs(20);
const RUN_TIMEOUT: Duration = Duration::from_secs(20);
const CLOSE_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
pub enum RuntimeError {
    #[error("trial_configuration_invalid")]
    Configuration,
    #[error("trial_file_invalid")]
    File,
    #[error("trial_environment_invalid")]
    Environment,
    #[error("trial_database_unavailable")]
    Database,
    #[error("trial_signal_unavailable")]
    Signal,
    #[error("trial_interrupted")]
    Interrupted,
    #[error("trial_shutdown_timeout")]
    Shutdown,
    #[error(transparent)]
    Administration(#[from] TrialError),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Document {
    version: u32,
    database_url_file: PathBuf,
    spec: TrialSpec,
}

/// Checked bytes only. Neither Debug nor Serialize exposes the connection.
pub struct CheckedConfig {
    database: Database,
    spec: TrialSpec,
    legacy_expectation: Option<LegacyExpectation>,
}

/// Pure offline validation; no Tokio runtime, pool or network client is built.
pub fn check(path: impl AsRef<Path>) -> Result<CheckedConfig, RuntimeError> {
    check_environment().map_err(|_| RuntimeError::Environment)?;
    let bytes = read_private_file(path.as_ref(), SETTINGS_LIMIT).map_err(|_| RuntimeError::File)?;
    let document: Document =
        serde_json::from_slice(&bytes).map_err(|_| RuntimeError::Configuration)?;
    if document.version != 1 {
        return Err(RuntimeError::Configuration);
    }
    document
        .spec
        .validate()
        .map_err(|_| RuntimeError::Configuration)?;
    let bytes =
        read_private_file(&document.database_url_file, 8192).map_err(|_| RuntimeError::File)?;
    let database = Database::parse(&bytes).map_err(|_| RuntimeError::Configuration)?;
    Ok(CheckedConfig {
        database,
        spec: document.spec,
        legacy_expectation: None,
    })
}

/// Offline validation of all three explicit files; does not observe the DB.
pub fn check_with_legacy(
    path: impl AsRef<Path>,
    expectation_path: impl AsRef<Path>,
) -> Result<CheckedConfig, RuntimeError> {
    let mut config = check(path)?;
    let bytes = read_private_file(expectation_path.as_ref(), SETTINGS_LIMIT)
        .map_err(|_| RuntimeError::File)?;
    let expected: LegacyExpectation =
        serde_json::from_slice(&bytes).map_err(|_| RuntimeError::Configuration)?;
    expected
        .validate(&config.spec)
        .map_err(|_| RuntimeError::Configuration)?;
    config.legacy_expectation = Some(expected);
    Ok(config)
}

#[derive(Clone, Copy)]
pub enum Operation {
    Inspect,
    Apply,
    Revoke,
    AdoptLegacy,
}

impl Operation {
    fn print(self, report: TrialReport) {
        let status = match self {
            Self::Inspect => "trial_inspect_ok",
            Self::Apply => "trial_apply_ok",
            Self::Revoke => "trial_revoke_ok",
            Self::AdoptLegacy => "trial_adopt_legacy_ok",
        };
        println!(
            "{status} collection_enabled={} login_enabled={} sync_configured={} sync_enabled={}",
            u8::from(report.collection_enabled),
            u8::from(report.login_enabled),
            u8::from(report.sync_configured),
            u8::from(report.sync_enabled),
        );
    }
}

/// DB startup and administration together have a 20s budget; adapter operations
/// also have their own 10s deadline. Pool/runtime teardown is separately bounded.
/// SIGINT/SIGTERM cancel startup or the active transaction, then close the pool.
/// An interruption is not reported as a successful management operation.
#[cfg(unix)]
pub async fn administer(
    config: CheckedConfig,
    operation: Operation,
) -> Result<TrialReport, RuntimeError> {
    if matches!(operation, Operation::AdoptLegacy) != config.legacy_expectation.is_some() {
        return Err(RuntimeError::Configuration);
    }
    use tokio::signal::unix::{SignalKind, signal};
    let mut interrupt = signal(SignalKind::interrupt()).map_err(|_| RuntimeError::Signal)?;
    let mut terminate = signal(SignalKind::terminate()).map_err(|_| RuntimeError::Signal)?;
    let options = config
        .database
        .options()
        .map_err(|_| RuntimeError::Environment)?
        .application_name("slacklogger-trial-admin")
        .disable_statement_logging();
    let pool = PgPoolOptions::new()
        .max_connections(1)
        .min_connections(0)
        .acquire_timeout(Duration::from_secs(5))
        .idle_timeout(Duration::from_secs(30))
        .max_lifetime(Duration::from_secs(60))
        .connect_lazy_with(options);
    let result = {
        let task = async {
            let connection = tokio::time::timeout(STARTUP_TIMEOUT, pool.acquire())
                .await
                .map_err(|_| RuntimeError::Database)?
                .map_err(|_| RuntimeError::Database)?;
            drop(connection);
            let administrator = PgTrialProvisioning::new(pool.clone());
            match operation {
                Operation::Inspect => administrator.inspect(&config.spec).await,
                Operation::Apply => administrator.apply(&config.spec).await,
                Operation::Revoke => administrator.revoke(&config.spec).await,
                Operation::AdoptLegacy => {
                    let expected = config
                        .legacy_expectation
                        .as_ref()
                        .ok_or(RuntimeError::Configuration)?;
                    administrator.adopt_legacy(&config.spec, expected).await
                }
            }
            .map_err(RuntimeError::Administration)
        };
        tokio::select! {
            biased;
            _ = interrupt.recv() => Err(RuntimeError::Interrupted),
            _ = terminate.recv() => Err(RuntimeError::Interrupted),
            result = tokio::time::timeout(RUN_TIMEOUT, task) => {
                result.unwrap_or(Err(RuntimeError::Database))
            },
        }
    };
    let closed = tokio::time::timeout(CLOSE_TIMEOUT, pool.close()).await;
    let report = result?;
    closed.map_err(|_| RuntimeError::Shutdown)?;
    Ok(report)
}

#[cfg(not(unix))]
pub async fn administer(
    _config: CheckedConfig,
    _operation: Operation,
) -> Result<TrialReport, RuntimeError> {
    Err(RuntimeError::Configuration)
}

/// Argument failures never echo supplied paths or values. Only explicit DB
/// commands build a Tokio runtime; check has no default paths or side effects.
pub fn run<I, T>(arguments: I) -> std::process::ExitCode
where
    I: IntoIterator<Item = T>,
    T: Into<OsString> + Clone,
{
    use clap::{Parser, Subcommand, error::ErrorKind};
    #[derive(Parser)]
    #[command(
        name = "slacklogger-trial-admin",
        bin_name = "slacklogger-trial-admin",
        version,
        about = "Explicit one-person, one-public-channel trial administration"
    )]
    struct Cli {
        #[arg(long, value_name = "ABSOLUTE_PATH")]
        config: PathBuf,
        #[command(subcommand)]
        command: Command,
    }
    #[derive(Subcommand)]
    enum Command {
        /// Validate explicit local files without connecting to the database.
        Check {
            #[arg(long, value_name = "ABSOLUTE_PATH")]
            legacy_expectation: Option<PathBuf>,
        },
        /// Inspect management capabilities and trial scope without DB mutations.
        Inspect,
        /// Atomically approve the trial, requiring a new complete membership sync.
        Apply,
        /// Atomically revoke trial login and membership; preserve collection policy.
        Revoke,
        /// Owner-only, one-time transfer of an explicitly observed legacy row.
        AdoptLegacy {
            #[arg(long, value_name = "ABSOLUTE_PATH")]
            legacy_expectation: PathBuf,
        },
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
            eprintln!("trial_arguments_invalid");
            return std::process::ExitCode::from(2);
        }
    };
    let config = match &cli.command {
        Command::Check {
            legacy_expectation: Some(path),
        }
        | Command::AdoptLegacy {
            legacy_expectation: path,
        } => check_with_legacy(&cli.config, path),
        _ => check(&cli.config),
    };
    let result = config.and_then(|config| match cli.command {
        Command::Check { .. } => {
            println!("trial_check_ok");
            Ok(())
        }
        command => {
            let operation = match command {
                Command::Inspect => Operation::Inspect,
                Command::Apply => Operation::Apply,
                Command::Revoke => Operation::Revoke,
                Command::AdoptLegacy { .. } => Operation::AdoptLegacy,
                Command::Check { .. } => unreachable!(),
            };
            let runtime = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .map_err(|_| RuntimeError::Configuration)?;
            let result = runtime.block_on(administer(config, operation));
            runtime.shutdown_timeout(CLOSE_TIMEOUT);
            let report = result?;
            operation.print(report);
            Ok(())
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
