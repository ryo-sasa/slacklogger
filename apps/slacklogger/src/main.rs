//! SlackLogger operator commands: D0 and separate, explicitly admitted fixed
//! production modes. Public offline import requires a pinned frozen scope and
//! owner-issued authority; it never discovers originals, joins channels or
//! reads Slack auth. Serving remains loopback-only.

mod collector_runtime;
mod production_runtime;
mod public_collector_runtime;
mod public_import_runtime;
mod restore_blanked;
mod revisit_import;
mod scenario;

use std::{
    env,
    error::Error,
    fmt,
    fs::{self, File, OpenOptions},
    io::{Read, Write},
    os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt},
    path::{Component, Path, PathBuf},
    process,
    str::FromStr,
    sync::Arc,
};

use archive_adapters::{
    D0SyntheticRetentionPolicy, D0SyntheticRetentionReport, EmbeddingBatchWrite,
    EmbeddingChunkWrite, HttpEmbeddingProvider, ImportCheckpointState, JobLease, PgStore,
    PurgeStatus, THREAD_FAILURE_PARSE, THREAD_FAILURE_SOURCE, THREAD_FAILURE_STORE_REJECTED,
    ThreadAttemptOutcome, apply_d0_synthetic_retention as apply_d0_synthetic_retention_api,
    attachments::{FileObjectFacts, HoldReason, NewFileObject, ObjectOrigin},
};
use archive_core::{
    ApplyOutcome, ArchiveError, Change, EmbeddingProvider, FakeEmbeddingProvider, FileInput,
    ImportPageMetadata, ImportScope, ImportScopeLink, ImportSourcePageState, IngestEvent,
    IngestPage, ModelSpec, SlackTs, SourceKey, SourceKind, SyntheticFixture,
    public_collection::PublicChannelKind, synthetic_fixture,
};
use archive_objects::{ObjectStore, ObjectStoreError};
use archive_sources::{
    APPROVED_CHANNEL_ID, ImportCommitOutcome, ImportMapping, ImportParser, ImportProvenance,
    ImportReport, ImportRunError, ImportRunOptions, ImportStore, MAX_HISTORY_PAGE_LIMIT,
    MAX_REPLIES_PAGE_LIMIT, SlackApiConfig, SlackConfigError, SlackToken, SlackWebApiSource,
    SourceError, SourceRequestKind, StoreError, run_import,
};
use chrono::{DateTime, Duration as ChronoDuration, Utc};
use clap::{Parser, Subcommand};
use sha2::{Digest, Sha256};
use sqlx::{
    ConnectOptions, PgPool, Row,
    postgres::{PgConnectOptions, PgPoolOptions},
};
use uuid::Uuid;

const SERVE_HOST: &str = "127.0.0.1";
const SERVE_PORT: u16 = 8080;
const TOKEN_BYTES: usize = 68;
const FAKE_MODEL_NAME: &str = "slacklogger-fake";
const FAKE_MODEL_REVISION: &str = "d0-v1";
const FAKE_MODEL_DIMENSIONS: usize = 32;
const EMBEDDING_URL_ENV: &str = "SLACKLOGGER_EMBEDDING_URL";
const EMBEDDING_TOKEN_FILE_ENV: &str = "SLACKLOGGER_EMBEDDING_TOKEN_FILE";
const OBJECT_ROOT_ENV: &str = "SLACKLOGGER_OBJECT_ROOT";
const OBJECT_IDENTITY_FILE_ENV: &str = "SLACKLOGGER_OBJECT_IDENTITY_FILE";
const SLACK_TOKEN_ENV: &str = "SLACKLOGGER_SLACK_TOKEN";
const SLACK_TOKEN_FILE_ENV: &str = "SLACKLOGGER_SLACK_TOKEN_FILE";
const SLACK_TOKEN_MAX_BYTES: usize = 4_096;
const SLACK_TOKEN_FILE_MAX_BYTES: u64 = (SLACK_TOKEN_MAX_BYTES + 1) as u64;
const SYNTHETIC_REINDEX_COUNT: usize = 5;
const SEMANTIC_REINDEX_COUNT: usize = 20;
const SEMANTIC_FIRST_TS: &str = "1701000000.000001";
const SEMANTIC_AFTER_LAST_TS: &str = "1701000020.000001";
const SYNTHETIC_FILE_ID: &str = "F_SYN_001";
const SYNTHETIC_FILE_SOURCE_TS: &str = "1700000004.000001";
const SYNTHETIC_FILE_OBJECT_REF: &str = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaac";
const SYNTHETIC_FILE_CRYPTO_FORMAT: &str = "age-v1";
const SYNTHETIC_FILE_KEY_VERSION: &str = "d0-age-x25519-v1";
const SYNTHETIC_FILE_RETIREMENT_DRAIN_LIMIT: usize = 10;
const DATABASE_HOST: &str = "127.0.0.1";
const PG16_PORT: u16 = 55432;
const PG17_TDE_PORT: u16 = 55433;
const REVIEWED_RESTORE_DATABASE: &str = "slacklogger_restore_test";
const REVIEWED_RESTORE_DATABASE_URL_ENV: &str = "SLACKLOGGER_D0_REVIEWED_RESTORE_DATABASE_URL";
const OWNER_ROLE: &str = "slacklogger_owner";
const APP_ROLE: &str = "slacklogger_app";
// Stable, dedicated lock namespace for the fixed D0 object-retirement drain.
// This is a transaction-scoped advisory lock; it is never held by a pooled
// session after the drain transaction commits or rolls back.
const SYNTHETIC_FILE_RETIREMENT_DRAIN_LOCK: i64 = 0x534c_4f47_4440_0001;
// This is synthetic fixture plaintext.  The object store encrypts it before
// publication; no user-provided path or bytes are accepted by the command.
const SYNTHETIC_FILE_PLAINTEXT: &[u8] = b"SLACKLOGGER D0 AGE FILE FIXTURE 000000001\n";
const SEMANTIC_FIXTURE_JSON: &str = include_str!("../../../tests/fixtures/semantic/messages.json");
const IMPORT_FIXTURE_JSON: &str =
    include_str!("../../../tests/fixtures/import/daily_messages.json");

#[derive(Debug, serde::Deserialize)]
struct SemanticFixtureMessage {
    id: String,
    text: String,
}

/// Provider selection is deliberately small and explicit.  `real` means the
/// pinned local HTTP model service; `local` is accepted as a spelling for
/// scripts that describe the service by location rather than model type.
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
enum ProviderMode {
    Fake,
    Real,
}

impl FromStr for ProviderMode {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "fake" => Ok(Self::Fake),
            "real" | "local" => Ok(Self::Real),
            _ => Err("provider must be fake or real".to_owned()),
        }
    }
}

impl fmt::Display for ProviderMode {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Fake => "fake",
            Self::Real => "real",
        })
    }
}

#[derive(Debug, Parser)]
#[command(
    name = "slacklogger",
    version,
    about = "SlackLogger D0 archive commands"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Apply migrations using the owner-only MIGRATION_DATABASE_URL.
    Migrate,
    /// One pinned native original through the durable k22 ingestion ledger.
    LedgerImport {
        #[arg(long)]
        manifest: PathBuf,
        #[arg(long)]
        manifest_sha256: String,
        #[arg(long)]
        pin: PathBuf,
        #[arg(long)]
        pin_sha256: String,
        #[arg(long)]
        locators: PathBuf,
        #[arg(long)]
        locators_sha256: String,
        #[arg(long)]
        unit_index: i64,
        #[arg(long)]
        attempt_id: Uuid,
        #[arg(long)]
        observed_at: String,
        /// Require the approved first batch accounting: 96 originals / 1777 observations.
        #[arg(long)]
        initial_k22: bool,
    },
    /// DB-authoritative current observation accounting, without source bodies.
    LedgerStatus {
        #[arg(long)]
        batch_id: Uuid,
        #[arg(long)]
        initial_k22: bool,
    },
    /// 凍結140対象の旧ログを、明示した原本1 unitだけDBへ取り込む（Slack APIなし）。
    LedgerImportPublic {
        #[command(flatten)]
        context: public_import_runtime::ContextArgs,
        #[arg(long)]
        unit_index: i64,
        #[arg(long)]
        attempt_id: Uuid,
        #[arg(long)]
        observed_at: String,
    },
    /// 凍結planとbatchを照合し、DBの最新receiptだけで完了を判定する（原本を開かない）。
    LedgerStatusPublic {
        #[command(flatten)]
        context: public_import_runtime::ContextArgs,
    },
    /// Seed two isolated synthetic principals, workspaces, channels, and sessions.
    SeedDemo {
        /// Off-repository directory for opaque development session files.
        #[arg(
            long,
            env = "SLACKLOGGER_TOKEN_DIR",
            default_value = "/srv/slacklogger/dev/secrets"
        )]
        token_dir: PathBuf,
    },
    /// Serve the authenticated API on loopback (default 127.0.0.1:8080).
    Serve {
        /// Loopback port; zero is rejected and the host cannot be changed.
        #[arg(long, default_value_t = SERVE_PORT)]
        port: u16,
        /// Mount the same-origin synthetic-data inspection UI.
        #[arg(long)]
        dev_ui: bool,
        /// Explicitly serve only the reviewed, fixed D0 fixture-A restore scope.
        #[arg(long)]
        d0_reviewed_restore: bool,
    },
    /// Ingest the checked-in synthetic fixture into the D0 database.
    IngestFixture,
    /// Ingest the fixed 20-message semantic evaluation fixture.
    IngestSemanticFixture,
    /// Ingest the checked-in synthetic offline import fixture.
    IngestImportFixture,
    /// Apply one fixed stage of the D0 event-ordering scenario.
    #[command(name = "d0-scenario")]
    D0Scenario {
        #[command(subcommand)]
        stage: scenario::Stage,
    },
    /// Apply explicit retention only to the five fixed D0 synthetic fixture keys.
    ApplyD0SyntheticRetention {
        /// Required UTC instant in RFC 3339 format.
        #[arg(long, value_name = "RFC3339")]
        as_of: String,
        /// Required shared message/raw/revision lifetime, in whole seconds.
        #[arg(long, value_name = "SECONDS")]
        message_retention_seconds: String,
        /// Required raw-event lifetime, in whole seconds (must match message retention).
        #[arg(long, value_name = "SECONDS")]
        raw_retention_seconds: String,
        /// Required revision lifetime, in whole seconds (must match message retention).
        #[arg(long, value_name = "SECONDS")]
        revision_retention_seconds: String,
    },
    /// Explicitly preflight the approved Slack workspace/channel.
    SlackProbe {
        /// Formal Slack team ID. It is required and must match auth.test.
        #[arg(long, env = "SLACKLOGGER_SLACK_TEAM_ID")]
        team_id: String,
    },
    /// Explicitly import bounded history and the discovered thread replies.
    SlackImport {
        /// Formal Slack team ID. It is required and must match auth.test.
        #[arg(long, env = "SLACKLOGGER_SLACK_TEAM_ID")]
        team_id: String,
        /// Internal archive workspace UUID prepared by the owner.
        #[arg(long, env = "SLACKLOGGER_ARCHIVE_WORKSPACE_ID")]
        archive_workspace_id: String,
        /// Internal archive channel UUID prepared by the owner.
        #[arg(long, env = "SLACKLOGGER_ARCHIVE_CHANNEL_ID")]
        archive_channel_id: String,
        /// Lower bound for the bounded history scan; the exact timestamp is excluded.
        #[arg(long)]
        oldest: Option<String>,
        /// Upper bound for the bounded history scan; the exact timestamp is excluded.
        #[arg(long)]
        latest: Option<String>,
        /// Import one known thread root instead of scanning history first.
        #[arg(long)]
        root_ts: Option<String>,
        /// Slack page size; history is capped at 999 and defaults to 100.
        #[arg(long, default_value_t = 100)]
        history_limit: u32,
        /// Slack replies page size; defaults to 100.
        #[arg(long, default_value_t = 100)]
        replies_limit: u32,
        /// Maximum history pages in this bounded run.
        #[arg(long, default_value_t = 100)]
        max_history_pages: u32,
        /// Maximum replies pages per thread.
        #[arg(long, default_value_t = 100)]
        max_replies_pages: u32,
        /// Maximum top-level messages whose replies may be requested.
        #[arg(long, default_value_t = 100)]
        max_threads: u32,
        /// Bounded restarts after Slack returns invalid_cursor.
        #[arg(long, default_value_t = 1)]
        max_cursor_recoveries: u32,
        /// Recheck thread roots previously marked unavailable.  The default
        /// skips them without erasing their committed boundary.
        #[arg(long)]
        retry_unavailable: bool,
    },
    /// Continuously collect bounded history/replies windows for one approved
    /// Slack target. The command is an independent process from the API.
    SlackCollect {
        /// Formal Slack team ID. It is required and must match auth.test.
        #[arg(long, env = "SLACKLOGGER_SLACK_TEAM_ID")]
        team_id: String,
        /// Internal archive workspace UUID prepared by the owner.
        #[arg(long, env = "SLACKLOGGER_ARCHIVE_WORKSPACE_ID")]
        archive_workspace_id: String,
        /// Internal archive channel UUID prepared by the owner.
        #[arg(long, env = "SLACKLOGGER_ARCHIVE_CHANNEL_ID")]
        archive_channel_id: String,
        /// Initial lower bound; defaults to one UTC calendar month ago.
        #[arg(long)]
        oldest: Option<String>,
        /// Exact selected-original maximum timestamp (operator DB metadata), backfill only.
        #[arg(long)]
        archive_tail_ts: Option<String>,
        /// legacy is D0 compatibility only; production uses explicit separate phases.
        #[arg(long, value_parser=["legacy", "backfill", "continuous"], default_value="legacy")]
        phase: String,
        /// Fixed initial reconciliation upper bound, required for backfill.
        #[arg(long)]
        backfill_latest: Option<String>,
        /// Immutable continuous observation start; never a completeness watermark.
        #[arg(long)]
        observation_start: Option<String>,
        /// Schedule interval; overlapping cycles are never launched.
        #[arg(long, default_value_t = 60)]
        interval_seconds: u64,
        /// Replay overlap before the successful watermark, in seconds.
        #[arg(long, default_value_t = 600)]
        overlap_seconds: u64,
        /// Execute at most one cycle and exit.
        #[arg(long)]
        once: bool,
        /// Bound cycles for synthetic/runtime checks; omitted means continuous.
        #[arg(long)]
        max_cycles: Option<u32>,
        /// Explicitly retry a previously blocked partial window once.
        #[arg(long)]
        retry_blocked: bool,
        /// D0 fixture-A only: http://127.0.0.1:PORT/api/ mock, no Slack secret.
        #[arg(long)]
        d0_synthetic_slack_base_url: Option<String>,
    },
    /// Collect only the public targets and windows in two private SHA-pinned documents.
    SlackCollectPublic {
        #[arg(long)]
        plan: PathBuf,
        #[arg(long)]
        plan_sha256: String,
        #[arg(long)]
        windows: PathBuf,
        #[arg(long)]
        windows_sha256: String,
        /// Execute one bounded scheduling round, not a completeness assertion.
        #[arg(long)]
        once: bool,
        #[arg(long)]
        max_rounds: Option<u32>,
        /// Retry each persisted blocked lane at most once after operator review.
        #[arg(long)]
        retry_blocked: bool,
        /// Replace the listed channel's blocked observation window once with a
        /// fresh window (same latest, oldest 1 microsecond earlier) after
        /// operator review. Repeatable; cannot be combined with --retry-blocked.
        #[arg(long = "reissue-blocked-observation", value_name = "CHANNEL_UUID")]
        reissue_blocked_observation: Vec<Uuid>,
    },
    /// Restore message bodies that a same-version content conflict blanked,
    /// from the original import files (found by SHA-256 under --export-root)
    /// re-parsed with the public import parser revision.  A message is
    /// restored only when the re-parsed record reproduces its stored version
    /// and content hash.  Checks only, unless --apply.  Prints counts only.
    RestoreBlankedMessages {
        #[arg(long)]
        export_root: PathBuf,
        #[arg(long)]
        apply: bool,
    },
    /// Publish and fence the fixed synthetic encrypted attachment fixture.
    SeedEncryptedFileFixture,
    /// Drain pending local objects retired from the fixed synthetic attachment.
    PurgeEncryptedFileFixtureObjects,
    /// Register the selected embedding model after validating its contract.
    RegisterModel {
        /// Select the deterministic fake or pinned local model provider.
        #[arg(long, env = "SLACKLOGGER_EMBEDDING_PROVIDER", default_value = "fake")]
        provider: ProviderMode,
    },
    /// Queue idempotent embedding jobs for the five checked-in messages.
    Reindex {
        /// Select the pinned local model provider (real is the safe default).
        #[arg(long, env = "SLACKLOGGER_EMBEDDING_PROVIDER", default_value = "real")]
        provider: ProviderMode,
        /// Queue the twenty fixed semantic-evaluation messages instead of the core five.
        #[arg(long)]
        semantic_fixture: bool,
    },
    /// Claim one background job and process only the deterministic D0 embedding.
    Worker {
        /// Run exactly one claim/process cycle and exit.
        #[arg(long)]
        once: bool,
        /// Stable worker label stored with the lease; it contains no secret.
        #[arg(long, default_value = "slacklogger-d0-worker")]
        worker_id: String,
        /// Select fake (default) or the explicitly configured local model.
        #[arg(long, env = "SLACKLOGGER_EMBEDDING_PROVIDER", default_value = "fake")]
        provider: ProviderMode,
    },
}

#[derive(Debug, Clone, Copy)]
enum CliError {
    Usage(&'static str),
    Config(&'static str),
    Database,
    Filesystem,
    Archive(ArchiveError),
    Parse(ArchiveError),
    Slack(SourceError),
    Runtime(&'static str),
}

impl fmt::Display for CliError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Usage(message) | Self::Config(message) | Self::Runtime(message) => {
                formatter.write_str(message)
            }
            Self::Database => formatter.write_str("database operation failed"),
            Self::Filesystem => formatter.write_str("secure token-file operation failed"),
            Self::Archive(error) | Self::Parse(error) => fmt::Display::fmt(&error, formatter),
            Self::Slack(error) => write!(
                formatter,
                "slack source operation failed ({})",
                error.code()
            ),
        }
    }
}

impl Error for CliError {}

impl From<ArchiveError> for CliError {
    fn from(error: ArchiveError) -> Self {
        Self::Archive(error)
    }
}

impl From<SourceError> for CliError {
    fn from(error: SourceError) -> Self {
        Self::Slack(error)
    }
}

#[tokio::main]
async fn main() {
    let cli = Cli::parse();
    if let Err(error) = run(cli).await {
        eprintln!("slacklogger: {error}");
        process::exit(1);
    }
}

async fn run(cli: Cli) -> Result<(), CliError> {
    validate_command_mode(env::var("SLACKLOGGER_MODE").ok().as_deref(), &cli.command)?;
    match cli.command {
        Command::Migrate => migrate().await,
        Command::LedgerStatus {
            batch_id,
            initial_k22,
        } => production_runtime::ledger_status(batch_id, initial_k22).await,
        Command::LedgerImportPublic {
            context,
            unit_index,
            attempt_id,
            observed_at,
        } => {
            public_import_runtime::ledger_import_public(
                &context,
                unit_index,
                attempt_id,
                &observed_at,
            )
            .await
        }
        Command::LedgerStatusPublic { context } => {
            public_import_runtime::ledger_status_public(&context).await
        }
        Command::LedgerImport {
            manifest,
            manifest_sha256,
            pin,
            pin_sha256,
            locators,
            locators_sha256,
            unit_index,
            attempt_id,
            observed_at,
            initial_k22,
        } => {
            production_runtime::ledger_import(
                &manifest,
                &manifest_sha256,
                &pin,
                &pin_sha256,
                &locators,
                &locators_sha256,
                unit_index,
                attempt_id,
                &observed_at,
                initial_k22,
            )
            .await
        }
        Command::SeedDemo { token_dir } => seed_demo(&token_dir).await,
        Command::Serve {
            port,
            dev_ui,
            d0_reviewed_restore,
        } => serve(port, dev_ui, d0_reviewed_restore).await,
        Command::IngestFixture => ingest_fixture().await,
        Command::IngestSemanticFixture => ingest_semantic_fixture().await,
        Command::IngestImportFixture => ingest_import_fixture().await,
        Command::D0Scenario { stage } => d0_scenario(stage).await,
        Command::ApplyD0SyntheticRetention {
            as_of,
            message_retention_seconds,
            raw_retention_seconds,
            revision_retention_seconds,
        } => {
            apply_d0_retention_command(
                &as_of,
                &message_retention_seconds,
                &raw_retention_seconds,
                &revision_retention_seconds,
            )
            .await
        }
        Command::SlackProbe { team_id } => slack_probe(&team_id).await,
        Command::SlackImport {
            team_id,
            archive_workspace_id,
            archive_channel_id,
            oldest,
            latest,
            root_ts,
            history_limit,
            replies_limit,
            max_history_pages,
            max_replies_pages,
            max_threads,
            max_cursor_recoveries,
            retry_unavailable,
        } => {
            slack_import(
                &team_id,
                &archive_workspace_id,
                &archive_channel_id,
                oldest.as_deref(),
                latest.as_deref(),
                root_ts.as_deref(),
                history_limit,
                replies_limit,
                max_history_pages,
                max_replies_pages,
                max_threads,
                max_cursor_recoveries,
                retry_unavailable,
            )
            .await
        }
        Command::SlackCollect {
            team_id,
            archive_workspace_id,
            archive_channel_id,
            oldest,
            archive_tail_ts,
            phase,
            backfill_latest,
            observation_start,
            interval_seconds,
            overlap_seconds,
            once,
            max_cycles,
            retry_blocked,
            d0_synthetic_slack_base_url,
        } => {
            collector_runtime::slack_collect(
                &team_id,
                &archive_workspace_id,
                &archive_channel_id,
                oldest.as_deref(),
                archive_tail_ts.as_deref(),
                &phase,
                backfill_latest.as_deref(),
                observation_start.as_deref(),
                interval_seconds,
                overlap_seconds,
                once,
                max_cycles,
                retry_blocked,
                d0_synthetic_slack_base_url.as_deref(),
            )
            .await
        }
        Command::SeedEncryptedFileFixture => seed_encrypted_file_fixture().await,
        Command::SlackCollectPublic {
            plan,
            plan_sha256,
            windows,
            windows_sha256,
            once,
            max_rounds,
            retry_blocked,
            reissue_blocked_observation,
        } => {
            public_collector_runtime::slack_collect_public(
                &plan,
                &plan_sha256,
                &windows,
                &windows_sha256,
                once,
                max_rounds,
                retry_blocked,
                &reissue_blocked_observation,
            )
            .await
        }
        Command::RestoreBlankedMessages { export_root, apply } => {
            restore_blanked::run(&export_root, apply).await
        }
        Command::PurgeEncryptedFileFixtureObjects => purge_encrypted_file_fixture_objects().await,
        Command::RegisterModel { provider } => register_model(provider).await,
        Command::Reindex {
            provider,
            semantic_fixture,
        } => reindex(provider, semantic_fixture).await,
        Command::Worker {
            once,
            worker_id,
            provider,
        } => worker_once(once, &worker_id, provider).await,
    }
}

fn validate_command_mode(mode: Option<&str>, command: &Command) -> Result<(), CliError> {
    if mode == Some(public_import_runtime::MODE) {
        return if matches!(
            command,
            Command::LedgerImportPublic { .. } | Command::LedgerStatusPublic { .. }
        ) {
            Ok(())
        } else {
            Err(CliError::Config(
                "public import mode admits only ledger-import-public / ledger-status-public",
            ))
        };
    }
    if matches!(
        command,
        Command::LedgerImportPublic { .. } | Command::LedgerStatusPublic { .. }
    ) {
        return Err(CliError::Config(
            "public ledger commands require production-public-import",
        ));
    }
    if mode == Some(public_collector_runtime::MODE) {
        return if matches!(
            command,
            Command::SlackCollectPublic { .. } | Command::RestoreBlankedMessages { .. }
        ) {
            Ok(())
        } else {
            Err(CliError::Config(
                "public collector mode admits only slack-collect-public / restore-blanked-messages",
            ))
        };
    }
    if matches!(command, Command::SlackCollectPublic { .. }) {
        return Err(CliError::Config(
            "slack-collect-public requires production-public-collector",
        ));
    }
    if mode == Some(slacklogger::production_admission::MODE) {
        if matches!(
            command,
            Command::Migrate
                | Command::LedgerImport { .. }
                | Command::LedgerStatus { .. }
                | Command::Serve { .. }
                | Command::SlackCollect { .. }
        ) {
            Ok(())
        } else {
            Err(CliError::Config(
                "command is not admitted in production-k22",
            ))
        }
    } else if matches!(
        command,
        Command::LedgerImport { .. } | Command::LedgerStatus { .. }
    ) {
        Err(CliError::Config("ledger-import requires production-k22"))
    } else {
        validate_d0_mode(mode)
    }
}

fn require_d0_mode() -> Result<(), CliError> {
    validate_d0_mode(env::var("SLACKLOGGER_MODE").ok().as_deref())
}

fn validate_d0_mode(mode: Option<&str>) -> Result<(), CliError> {
    match mode {
        Some("d0") => Ok(()),
        _ => Err(CliError::Config("SLACKLOGGER_MODE must be d0")),
    }
}

async fn migrate() -> Result<(), CliError> {
    let url = required_env("MIGRATION_DATABASE_URL")?;
    let pool = connect(&url, DatabaseRole::MigrationOwner).await?;
    PgStore::migrate(&pool).await.map_err(CliError::from)?;
    println!("migrate: schema is ready");
    Ok(())
}

async fn serve(port: u16, dev_ui: bool, d0_reviewed_restore: bool) -> Result<(), CliError> {
    if port == 0 {
        return Err(CliError::Usage("serve port must be nonzero"));
    }
    if production_runtime::active()
        && (port != slacklogger::production_admission::API_PORT || dev_ui || d0_reviewed_restore)
    {
        return Err(CliError::Config(
            "production-k22 requires API8082 without dev UI or restore",
        ));
    }
    if d0_reviewed_restore {
        require_d0_mode()?;
    }
    // A real provider is opt-in.  In particular, a token path without an
    // endpoint (or vice versa) is a configuration error rather than a reason
    // to silently fall back to fake vectors.
    let content_provider = if d0_reviewed_restore {
        let object_store = required_object_store_from_env()?;
        Some(
            Arc::new(slacklogger::LocalEncryptedObjectProvider::new(object_store))
                as Arc<dyn slacklogger::EncryptedObjectProvider>,
        )
    } else {
        content_provider_from_env()?
    };
    let store = if d0_reviewed_restore {
        connect_reviewed_restore_store_auto().await?
    } else {
        connect_store_auto().await?
    };
    if d0_reviewed_restore {
        validate_reviewed_restore_scope(store.pool()).await?;
    }
    let k22_scope = if production_runtime::active() {
        Some(production_runtime::readiness(store.pool()).await?)
    } else {
        None
    };
    let listener = tokio::net::TcpListener::bind((SERVE_HOST, port))
        .await
        .map_err(|_| CliError::Runtime("loopback listener could not be started"))?;
    let router = if let Some(scope) = k22_scope {
        slacklogger::api::k22_router_with_content_provider(store, scope, content_provider)
    } else {
        slacklogger::api::router_with_content_provider(store, content_provider)
    };
    let router = if dev_ui {
        slacklogger::dev_ui::attach(router)
    } else {
        router
    };
    axum::serve(listener, router)
        .with_graceful_shutdown(shutdown_signal())
        .await
        .map_err(|_| CliError::Runtime("server stopped unexpectedly"))
}

#[cfg(unix)]
async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut signal) => {
                let _ = signal.recv().await;
            }
            Err(_) => std::future::pending::<()>().await,
        }
    };
    tokio::select! {
        _ = ctrl_c => {},
        _ = terminate => {},
    }
}

#[cfg(not(unix))]
async fn shutdown_signal() {
    let _ = tokio::signal::ctrl_c().await;
}

async fn ingest_fixture() -> Result<(), CliError> {
    let store = connect_store().await?;
    let fixture = synthetic_fixture();
    let mut pages: Vec<(Uuid, Uuid, Vec<IngestEvent>)> = Vec::new();
    for event in fixture.events.iter().cloned() {
        let channel_id = fixture_channel_id(&fixture, &event)?;
        if let Some((_, _, events)) = pages.iter_mut().find(|(workspace_id, page_channel_id, _)| {
            *workspace_id == event.workspace_id && *page_channel_id == channel_id
        }) {
            events.push(event);
        } else {
            pages.push((event.workspace_id, channel_id, vec![event]));
        }
    }

    let mut total = archive_core::IngestReport::default();
    for (workspace_id, channel_id, events) in pages {
        let page = IngestPage {
            workspace_id,
            channel_id,
            checkpoint_key: "d0-core-fixture-v1".to_owned(),
            next_cursor: None,
            events,
        };
        let report = store.ingest_page(page).await?;
        total.applied += report.applied;
        total.duplicate += report.duplicate;
        total.stale += report.stale;
        total.tombstoned += report.tombstoned;
        total.uncertain += report.uncertain;
    }
    println!(
        "ingest-fixture: applied={} duplicate={} stale={} tombstoned={} uncertain={}",
        total.applied, total.duplicate, total.stale, total.tombstoned, total.uncertain
    );
    Ok(())
}

async fn d0_scenario(stage: scenario::Stage) -> Result<(), CliError> {
    let store = connect_store().await?;
    let report = scenario::apply_stage(&store, stage).await?;
    println!(
        "d0-scenario: stage={} outcome={}",
        stage.label(),
        scenario::outcome_label(report.outcome)
    );
    if let Some(outcome) = report.post_delete_import {
        println!(
            "d0-scenario: post_delete_import={}",
            scenario::outcome_label(outcome)
        );
    }
    Ok(())
}

async fn ingest_semantic_fixture() -> Result<(), CliError> {
    let records: Vec<SemanticFixtureMessage> = serde_json::from_str(SEMANTIC_FIXTURE_JSON)
        .map_err(|_| CliError::Config("checked-in semantic fixture is invalid"))?;
    if records.len() != 20 {
        return Err(CliError::Config(
            "checked-in semantic fixture must contain twenty messages",
        ));
    }
    let fixture = synthetic_fixture();
    let mut events = Vec::with_capacity(records.len());
    for (index, record) in records.iter().enumerate() {
        let ts = semantic_source_ts(index)?;
        let event = IngestEvent {
            workspace_id: fixture.workspace_a,
            event_id: format!("semantic-fixture-v1:{}", record.id),
            source: SourceKey {
                team_id: "T_SYN_A".to_owned(),
                channel_id: "C_SYN_A".to_owned(),
                ts: ts.clone(),
            },
            source_kind: SourceKind::Import,
            source_version: ts.clone(),
            change: Change::Upsert {
                text: record.text.clone(),
                author_id: "U_SYN_A".to_owned(),
                thread_ts: None,
                subtype: None,
                files: Vec::new(),
                unresolved_files: Vec::new(),
            },
        };
        event.validate().map_err(CliError::from)?;
        events.push(event);
    }

    let store = connect_store().await?;
    let report = store
        .ingest_page(IngestPage {
            workspace_id: fixture.workspace_a,
            channel_id: fixture.channel_a,
            checkpoint_key: "d0-semantic-fixture-v1".to_owned(),
            next_cursor: None,
            events,
        })
        .await?;
    println!(
        "ingest-semantic-fixture: applied={} duplicate={} stale={} tombstoned={} uncertain={}",
        report.applied, report.duplicate, report.stale, report.tombstoned, report.uncertain
    );
    for (index, record) in records.iter().enumerate() {
        let ts = semantic_source_ts(index)?;
        println!("ingest-semantic-fixture: id={} source_ts={}", record.id, ts);
    }
    Ok(())
}

async fn ingest_import_fixture() -> Result<(), CliError> {
    let (parser, mapping, provenance, options) = prepare_import_fixture()?;
    let store = connect_store().await?;
    let report = run_import_fixture(
        &mut PgImportStore { store },
        &parser,
        &mapping,
        provenance,
        options,
    )
    .await?;
    for line in format_import_fixture_report(&report) {
        println!("{line}");
    }
    Ok(())
}

fn prepare_import_fixture() -> Result<
    (
        ImportParser,
        ImportMapping,
        ImportProvenance,
        archive_sources::OfflineImportOptions,
    ),
    CliError,
> {
    let fixture = synthetic_fixture();
    let mapping =
        ImportMapping::single(fixture.workspace_a, fixture.channel_a, "T_SYN_A", "C_SYN_A")?;
    let provenance = ImportProvenance::new(
        "tests/fixtures/import/daily_messages.json",
        "2026-09-21T00:00:00Z",
        SourceKind::Import,
    )?;
    let parser = ImportParser::default();
    let options = archive_sources::OfflineImportOptions::default();
    // Validate the compiled original bytes and bounded identity before opening
    // the DB. No path input or source request exists in this command.
    archive_sources::offline_import_identity(
        IMPORT_FIXTURE_JSON.as_bytes(),
        &parser,
        &mapping,
        SourceKind::Import,
        options,
    )
    .map_err(map_import_run_error)?;
    Ok((parser, mapping, provenance, options))
}

async fn run_import_fixture<St: ImportStore>(
    store: &mut St,
    parser: &ImportParser,
    mapping: &ImportMapping,
    provenance: ImportProvenance,
    options: archive_sources::OfflineImportOptions,
) -> Result<archive_sources::OfflineImportReport, CliError> {
    // The new content/target-bound scope does not remove the old static
    // checkpoint. Original event identities and natural-key dedup are intact.
    archive_sources::run_offline_import(
        IMPORT_FIXTURE_JSON.as_bytes(),
        store,
        parser,
        mapping,
        provenance,
        options,
    )
    .await
    .map_err(map_import_run_error)
}

fn format_import_fixture_report(report: &archive_sources::OfflineImportReport) -> [String; 2] {
    let ingest = &report.ingest;
    [
        format!(
            "ingest-import-fixture: applied={} duplicate={} stale={} tombstoned={} uncertain={} records_seen={} events_emitted={} held={} records_with_unresolved_attachments={} attachments_unresolved={} coverage={}",
            ingest.applied,
            ingest.duplicate,
            ingest.stale,
            ingest.tombstoned,
            ingest.uncertain,
            report.records_seen,
            report.events_emitted,
            report.records_held,
            report.records_with_unresolved_attachments,
            report.attachments_unresolved,
            if report.complete {
                "complete"
            } else {
                "partial"
            }
        ),
        format!(
            "ingest-import-fixture: source_sha256={} parser_revision={} provenance_kind={}",
            report.identity.source_file_sha256,
            report.identity.parser_revision,
            source_kind_label(report.identity.source_kind)
        ),
    ]
}

fn parse_d0_retention_policy(
    as_of: &str,
    message_retention_seconds: &str,
    raw_retention_seconds: &str,
    revision_retention_seconds: &str,
) -> Result<D0SyntheticRetentionPolicy, CliError> {
    let as_of = DateTime::parse_from_rfc3339(as_of)
        .map_err(|_| CliError::Config("--as-of must be a valid RFC 3339 timestamp"))?
        .with_timezone(&Utc);
    let message_retention = parse_retention_seconds(message_retention_seconds)?;
    let raw_retention = parse_retention_seconds(raw_retention_seconds)?;
    let revision_retention = parse_retention_seconds(revision_retention_seconds)?;
    D0SyntheticRetentionPolicy::new(as_of, message_retention, raw_retention, revision_retention)
        .map_err(CliError::from)
}

fn parse_retention_seconds(value: &str) -> Result<ChronoDuration, CliError> {
    let seconds = value
        .parse::<i64>()
        .map_err(|_| CliError::Config("retention durations must be nonnegative whole seconds"))?;
    if seconds < 0 {
        return Err(CliError::Config(
            "retention durations must be nonnegative whole seconds",
        ));
    }
    ChronoDuration::try_seconds(seconds)
        .ok_or(CliError::Config("retention duration is out of range"))
}

async fn apply_d0_retention_command(
    as_of: &str,
    message_retention_seconds: &str,
    raw_retention_seconds: &str,
    revision_retention_seconds: &str,
) -> Result<(), CliError> {
    // Validate every caller-controlled value, including the shared-TTL rule,
    // before opening the approved D0 database connection.
    let policy = parse_d0_retention_policy(
        as_of,
        message_retention_seconds,
        raw_retention_seconds,
        revision_retention_seconds,
    )?;
    let store = connect_store_with_provider(None).await?;
    let report = apply_d0_synthetic_retention_api(&store, &policy).await?;
    print_d0_retention_report(&report);
    Ok(())
}

fn print_d0_retention_report(report: &D0SyntheticRetentionReport) {
    println!(
        "d0-synthetic-retention: as_of={} message_cutoff={} message_candidates={} delete_events={} unresolved_purge_jobs={} purge_worker=not-run",
        report.as_of.to_rfc3339(),
        report.message_cutoff.to_rfc3339(),
        report.message_candidates,
        report.delete_events.len(),
        report.unresolved_purge_jobs
    );
    for event in &report.delete_events {
        println!(
            "d0-synthetic-retention: message_id={} delete_outcome={}",
            event.message_id,
            retention_outcome_label(event.outcome)
        );
    }
}

const fn retention_outcome_label(outcome: ApplyOutcome) -> &'static str {
    match outcome {
        ApplyOutcome::Applied => "applied",
        ApplyOutcome::Duplicate => "duplicate",
        ApplyOutcome::Stale => "stale",
        ApplyOutcome::Tombstoned => "tombstoned",
        ApplyOutcome::Uncertain => "uncertain",
    }
}

struct PgImportStore {
    store: PgStore,
}

#[async_trait::async_trait]
impl ImportStore for PgImportStore {
    async fn commit_page(
        &mut self,
        page: IngestPage,
        metadata: ImportPageMetadata,
        scope: ImportScope,
        source_state: ImportSourcePageState,
        scope_link: Option<ImportScopeLink>,
    ) -> Result<ImportCommitOutcome, StoreError> {
        self.store
            .ingest_import_page_scoped(page, metadata, scope, source_state, scope_link)
            .await
            .map(|ingest| ImportCommitOutcome { ingest })
            .map_err(StoreError::from)
    }

    async fn mark_cursor_expired(
        &mut self,
        workspace_id: Uuid,
        channel_id: Uuid,
        checkpoint_key: &str,
    ) -> Result<(), StoreError> {
        self.store
            .mark_import_cursor_expired(workspace_id, channel_id, checkpoint_key)
            .await
            .map_err(StoreError::from)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum CheckpointState {
    Active,
    Complete,
    Unavailable,
}

#[derive(Clone)]
struct StoredCheckpoint {
    state: CheckpointState,
    next_cursor: Option<String>,
}

struct ThreadRootSelection {
    roots: Vec<SlackTs>,
    truncated: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum CoverageStatus {
    Complete,
    Partial,
    Unknown,
}

impl CoverageStatus {
    const fn label(self) -> &'static str {
        match self {
            Self::Complete => "complete",
            Self::Partial => "partial",
            Self::Unknown => "unknown",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
struct ImportCoverageSummary {
    pages: u64,
    records_seen: u64,
    records_held: u64,
    records_with_unresolved_attachments: u64,
    attachments_unresolved: u64,
    partial: bool,
}

fn summarize_page_reports(page_reports: &[ImportReport]) -> ImportCoverageSummary {
    let mut summary = ImportCoverageSummary::default();
    for report in page_reports {
        summary.pages = summary.pages.saturating_add(1);
        summary.records_seen = summary
            .records_seen
            .saturating_add(report.coverage.records_seen);
        summary.records_held = summary
            .records_held
            .saturating_add(report.coverage.records_held);
        summary.records_with_unresolved_attachments = summary
            .records_with_unresolved_attachments
            .saturating_add(report.coverage.records_with_unresolved_attachments);
        summary.attachments_unresolved = summary
            .attachments_unresolved
            .saturating_add(report.coverage.attachments_unresolved);
        summary.partial |= !report.coverage.complete
            || report.coverage.records_held > 0
            || report.coverage.records_with_unresolved_attachments > 0
            || report.coverage.attachments_unresolved > 0;
    }
    summary
}

fn coverage_status(
    enumeration_complete: bool,
    report_count: u64,
    records_held: u64,
    partial: bool,
    unavailable_threads: u64,
) -> CoverageStatus {
    if !enumeration_complete || records_held > 0 || partial || unavailable_threads > 0 {
        return CoverageStatus::Partial;
    }
    if report_count == 0 {
        CoverageStatus::Unknown
    } else {
        CoverageStatus::Complete
    }
}

#[cfg(test)]
fn checkpoint_state_from_row(
    state: &str,
    next_cursor: Option<&str>,
) -> Result<CheckpointState, &'static str> {
    if next_cursor.is_some_and(str::is_empty) {
        return Err("Slack checkpoint cursor is invalid");
    }
    let state = match state {
        "active" => CheckpointState::Active,
        "complete" => CheckpointState::Complete,
        "unavailable" => CheckpointState::Unavailable,
        _ => return Err("Slack checkpoint state is invalid"),
    };
    if matches!(
        state,
        CheckpointState::Complete | CheckpointState::Unavailable
    ) && next_cursor.is_some()
    {
        return Err("Slack terminal checkpoint has a cursor");
    }
    Ok(state)
}
#[derive(Debug)]
struct SlackImportTarget {
    slack_team_id: String,
    slack_channel_id: String,
    workspace_state: String,
    channel_kind: String,
    /// `channel_kind_admitted(workspace, kind)`: a private kind is admitted only
    /// while the workspace private channel policy is enabled.
    kind_admitted: bool,
    channel_archived: bool,
    channel_collected: bool,
    target_enabled: bool,
    approved_scope: String,
}

fn validate_slack_import_target(
    target: &SlackImportTarget,
    expected_team_id: &str,
) -> Result<(), CliError> {
    validate_slack_target_channel(
        target,
        expected_team_id,
        APPROVED_CHANNEL_ID,
        PublicChannelKind::Public,
    )
}

fn validate_slack_target_channel(
    target: &SlackImportTarget,
    expected_team_id: &str,
    expected_channel_id: &str,
    expected_kind: PublicChannelKind,
) -> Result<(), CliError> {
    if target.slack_team_id != expected_team_id
        || target.slack_channel_id != expected_channel_id
        || target.workspace_state != "enabled"
        || target.channel_kind != expected_kind.database_kind()
        || !target.kind_admitted
        || target.channel_archived
        || !target.channel_collected
        || !target.target_enabled
        || target.approved_scope != "messages"
    {
        return Err(CliError::Config(
            "Slack import target mapping is not approved",
        ));
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
struct StoredImportStatus {
    scope_count: u64,
    report_count: u64,
    records_held: u64,
    partial: bool,
    page_integrity_complete: bool,
    enumeration_complete: bool,
    source_limited: bool,
    uncertain: u64,
    unavailable_threads: u64,
    page_integrity_complete_allowing_deleted_files: bool,
    partial_allowing_deleted_files: bool,
    deleted_file_pages: u64,
}

async fn slack_probe(team_id: &str) -> Result<(), CliError> {
    let config = SlackApiConfig::approved(team_id).map_err(map_slack_config_error)?;
    let token = load_slack_token()?;
    let mut source = SlackWebApiSource::new(token, config).map_err(map_slack_config_error)?;
    let probe = source.probe().await?;
    println!(
        "slack-probe: workspace={} team_id={} channel_id={} channel_name_present={} checks=auth.test+conversations.info history/replies=not-verified",
        probe.auth.workspace_slug,
        probe.auth.team_id,
        probe.conversation.channel_id,
        probe.conversation.channel_name.is_some()
    );
    Ok(())
}

async fn validate_slack_import_target_in_db(
    store: &PgStore,
    workspace_id: Uuid,
    channel_id: Uuid,
    expected_team_id: &str,
) -> Result<(), CliError> {
    validate_slack_target_channel_in_db(
        store,
        workspace_id,
        channel_id,
        expected_team_id,
        APPROVED_CHANNEL_ID,
    )
    .await
}

async fn validate_slack_target_channel_in_db(
    store: &PgStore,
    workspace_id: Uuid,
    channel_id: Uuid,
    expected_team_id: &str,
    expected_channel_id: &str,
) -> Result<(), CliError> {
    validate_slack_target_channel_in_db_as(
        store,
        workspace_id,
        channel_id,
        expected_team_id,
        expected_channel_id,
        PublicChannelKind::Public,
    )
    .await
}

/// The public-plan collector's target check. A private binding is accepted only
/// when the database row is kind='private' and the workspace policy admits it.
pub(crate) async fn validate_collection_target_channel_in_db(
    store: &PgStore,
    workspace_id: Uuid,
    channel_id: Uuid,
    expected_team_id: &str,
    expected_channel_id: &str,
    expected_kind: PublicChannelKind,
) -> Result<(), CliError> {
    validate_slack_target_channel_in_db_as(
        store,
        workspace_id,
        channel_id,
        expected_team_id,
        expected_channel_id,
        expected_kind,
    )
    .await
}

async fn validate_slack_target_channel_in_db_as(
    store: &PgStore,
    workspace_id: Uuid,
    channel_id: Uuid,
    expected_team_id: &str,
    expected_channel_id: &str,
    expected_kind: PublicChannelKind,
) -> Result<(), CliError> {
    let row = sqlx::query(
        "SELECT w.slack_team_id, w.state AS workspace_state,
                c.slack_channel_id, c.kind AS channel_kind,
                public.channel_kind_admitted(w.id, c.kind) AS kind_admitted,
                c.archived AS channel_archived, c.collected AS channel_collected,
                ct.enabled AS target_enabled, ct.approved_scope
         FROM workspaces AS w
         JOIN channels AS c
           ON c.workspace_id = w.id AND c.id = $2
         JOIN collection_targets AS ct
           ON ct.workspace_id = w.id AND ct.channel_id = c.id
         WHERE w.id = $1",
    )
    .bind(workspace_id)
    .bind(channel_id)
    .fetch_optional(store.pool())
    .await
    .map_err(|_| CliError::Database)?;
    let Some(row) = row else {
        return Err(CliError::Config(
            "Slack import target mapping is not configured",
        ));
    };
    let target = SlackImportTarget {
        slack_team_id: row
            .try_get("slack_team_id")
            .map_err(|_| CliError::Database)?,
        slack_channel_id: row
            .try_get("slack_channel_id")
            .map_err(|_| CliError::Database)?,
        workspace_state: row
            .try_get("workspace_state")
            .map_err(|_| CliError::Database)?,
        channel_kind: row
            .try_get("channel_kind")
            .map_err(|_| CliError::Database)?,
        kind_admitted: row
            .try_get("kind_admitted")
            .map_err(|_| CliError::Database)?,
        channel_archived: row
            .try_get("channel_archived")
            .map_err(|_| CliError::Database)?,
        channel_collected: row
            .try_get("channel_collected")
            .map_err(|_| CliError::Database)?,
        target_enabled: row
            .try_get("target_enabled")
            .map_err(|_| CliError::Database)?,
        approved_scope: row
            .try_get("approved_scope")
            .map_err(|_| CliError::Database)?,
    };
    if expected_channel_id == APPROVED_CHANNEL_ID && expected_kind == PublicChannelKind::Public {
        validate_slack_import_target(&target, expected_team_id)
    } else {
        validate_slack_target_channel(
            &target,
            expected_team_id,
            expected_channel_id,
            expected_kind,
        )
    }
}

async fn mark_checkpoint_unavailable(
    store: &PgStore,
    workspace_id: Uuid,
    channel_id: Uuid,
    scope: &ImportScope,
) -> Result<(), CliError> {
    store
        .mark_import_thread_unavailable(workspace_id, channel_id, scope.clone())
        .await
        .map_err(CliError::Archive)
}

async fn mark_checkpoint_retry(
    store: &PgStore,
    workspace_id: Uuid,
    channel_id: Uuid,
    scope: &ImportScope,
) -> Result<(), CliError> {
    store
        .retry_import_thread(workspace_id, channel_id, scope.clone())
        .await
        .map_err(CliError::Archive)
}

async fn load_stored_import_status(
    store: &PgStore,
    workspace_id: Uuid,
    channel_id: Uuid,
    scope_key: &str,
    include_children: bool,
) -> Result<StoredImportStatus, CliError> {
    let status = store
        .load_import_scope_status(workspace_id, channel_id, scope_key, include_children)
        .await
        .map_err(CliError::Archive)?;
    Ok(StoredImportStatus {
        scope_count: status.scope_count,
        report_count: status.report_count,
        records_held: status.records_held,
        partial: status.partial,
        page_integrity_complete: status.page_integrity_complete,
        enumeration_complete: status.scope_count > 0 && status.enumeration_complete,
        source_limited: status.source_limited,
        uncertain: status.uncertain,
        unavailable_threads: status.unavailable_threads,
        page_integrity_complete_allowing_deleted_files: status
            .page_integrity_complete_allowing_deleted_files,
        partial_allowing_deleted_files: status.partial_allowing_deleted_files,
        deleted_file_pages: status.deleted_file_pages,
    })
}

fn validate_slack_import_options(
    history_limit: u32,
    replies_limit: u32,
    max_history_pages: u32,
    max_replies_pages: u32,
    max_threads: u32,
    max_cursor_recoveries: u32,
) -> Result<(), CliError> {
    if !(1..=MAX_HISTORY_PAGE_LIMIT).contains(&history_limit) {
        return Err(CliError::Config("history_limit must be between 1 and 999"));
    }
    if !(1..=MAX_REPLIES_PAGE_LIMIT).contains(&replies_limit) {
        return Err(CliError::Config("replies_limit must be between 1 and 1000"));
    }
    if !(1..=100_000).contains(&max_history_pages) || !(1..=100_000).contains(&max_replies_pages) {
        return Err(CliError::Config(
            "max page counts must be between 1 and 100000",
        ));
    }
    if !(1..=100_000).contains(&max_threads) {
        return Err(CliError::Config("max_threads must be between 1 and 100000"));
    }
    if max_cursor_recoveries > 10 {
        return Err(CliError::Config(
            "max_cursor_recoveries must be between 0 and 10",
        ));
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn slack_import(
    team_id: &str,
    archive_workspace_id: &str,
    archive_channel_id: &str,
    oldest: Option<&str>,
    latest: Option<&str>,
    root_ts: Option<&str>,
    history_limit: u32,
    replies_limit: u32,
    max_history_pages: u32,
    max_replies_pages: u32,
    max_threads: u32,
    max_cursor_recoveries: u32,
    retry_unavailable: bool,
) -> Result<(), CliError> {
    validate_slack_import_options(
        history_limit,
        replies_limit,
        max_history_pages,
        max_replies_pages,
        max_threads,
        max_cursor_recoveries,
    )?;
    if root_ts.is_none() && (oldest.is_none() || latest.is_none()) {
        return Err(CliError::Config(
            "slack history import requires both --oldest and --latest",
        ));
    }
    let oldest = oldest.map(parse_slack_timestamp).transpose()?;
    let latest = latest.map(parse_slack_timestamp).transpose()?;
    if let (Some(oldest), Some(latest)) = (&oldest, &latest)
        && oldest > latest
    {
        return Err(CliError::Config("--oldest must not be after --latest"));
    }
    let root_ts = root_ts.map(parse_slack_timestamp).transpose()?;
    let archive_workspace_id = parse_uuid(archive_workspace_id)?;
    let archive_channel_id = parse_uuid(archive_channel_id)?;
    let mapping = ImportMapping::single(
        archive_workspace_id,
        archive_channel_id,
        team_id,
        APPROVED_CHANNEL_ID,
    )?;

    let config = SlackApiConfig::approved(team_id).map_err(map_slack_config_error)?;
    // Validate the internal archive mapping before loading the Slack secret or
    // making any source request.  An empty source page must not create a
    // checkpoint for an unrelated or disabled archive target.
    let store = connect_store_with_provider(None).await?;
    validate_slack_import_target_in_db(
        &store,
        archive_workspace_id,
        archive_channel_id,
        &config.expected_team_id,
    )
    .await?;

    // This is the only command path that loads the Slack secret or constructs
    // the Web API source. Normal serve/fixture commands never call it.
    let token = load_slack_token()?;
    let mut source = SlackWebApiSource::new(token, config).map_err(map_slack_config_error)?;
    let probe = source.probe().await?;
    let mut import_store = PgImportStore {
        store: store.clone(),
    };
    let parser = ImportParser::default();
    println!(
        "slack-import: workspace={} team_id={} channel_id={} checks=auth.test+conversations.info history/replies=not-verified files=disabled members=disabled",
        probe.auth.workspace_slug, probe.auth.team_id, probe.conversation.channel_id
    );

    if let Some(root_ts) = root_ts {
        let scope = replies_scope(team_id, &root_ts, oldest.as_ref(), latest.as_ref())?;
        let checkpoint = load_checkpoint(
            &store,
            archive_workspace_id,
            archive_channel_id,
            &scope.scope_key,
        )
        .await?;
        let retrying = checkpoint.state == CheckpointState::Unavailable && retry_unavailable;
        match checkpoint.state {
            CheckpointState::Complete => {
                let status = load_stored_import_status(
                    &store,
                    archive_workspace_id,
                    archive_channel_id,
                    &scope.scope_key,
                    false,
                )
                .await?;
                let coverage = coverage_status(
                    status.enumeration_complete,
                    status.report_count,
                    status.records_held,
                    status.partial || status.source_limited || status.uncertain > 0,
                    status.unavailable_threads,
                );
                println!(
                    "slack-import: replies skipped (checkpoint complete) enumeration={} coverage={} records_held={} uncertain={} source_limited={} unavailable_threads={}",
                    if status.enumeration_complete {
                        "complete"
                    } else {
                        "partial"
                    },
                    coverage.label(),
                    status.records_held,
                    status.uncertain,
                    status.source_limited,
                    status.unavailable_threads
                );
                return Ok(());
            }
            CheckpointState::Unavailable if !retry_unavailable => {
                let status = load_stored_import_status(
                    &store,
                    archive_workspace_id,
                    archive_channel_id,
                    &scope.scope_key,
                    false,
                )
                .await?;
                println!(
                    "slack-import: replies skipped (unavailable; use --retry-unavailable) enumeration=partial coverage=partial records_held={} uncertain={} unavailable_threads={}",
                    status.records_held, status.uncertain, status.unavailable_threads
                );
                return Ok(());
            }
            CheckpointState::Unavailable => {
                mark_checkpoint_retry(&store, archive_workspace_id, archive_channel_id, &scope)
                    .await?;
            }
            CheckpointState::Active => {}
        }
        let initial_cursor = if retrying {
            None
        } else {
            checkpoint.next_cursor
        };
        let report = match run_reply_import(
            &mut source,
            &mut import_store,
            &parser,
            &mapping,
            root_ts,
            oldest.clone(),
            latest.clone(),
            initial_cursor,
            scope.scope_key.clone(),
            None,
            replies_limit,
            max_replies_pages,
            max_cursor_recoveries,
            3,
            false,
        )
        .await
        {
            Ok(report) => report,
            Err(CliError::Slack(SourceError::ThreadNotFound)) => {
                mark_checkpoint_unavailable(
                    &store,
                    archive_workspace_id,
                    archive_channel_id,
                    &scope,
                )
                .await?;
                println!(
                    "slack-import: replies unavailable (checkpoint persisted unavailable; coverage=partial)"
                );
                return Ok(());
            }
            Err(error) => return Err(error),
        };
        print_source_report("replies", &report);
        let status = load_stored_import_status(
            &store,
            archive_workspace_id,
            archive_channel_id,
            &scope.scope_key,
            false,
        )
        .await?;
        let coverage = coverage_status(
            status.enumeration_complete,
            status.report_count,
            status.records_held,
            status.partial || status.source_limited || status.uncertain > 0,
            status.unavailable_threads,
        );
        println!(
            "slack-import: replies enumeration={} coverage={} records_held={} uncertain={} source_limited={} unavailable_threads={}",
            if status.enumeration_complete {
                "complete"
            } else {
                "partial"
            },
            coverage.label(),
            status.records_held,
            status.uncertain,
            status.source_limited,
            status.unavailable_threads
        );
        return Ok(());
    }

    run_history_and_replies_import(
        &mut source,
        &store,
        &mut import_store,
        &parser,
        &mapping,
        archive_workspace_id,
        archive_channel_id,
        oldest.expect("history oldest validated"),
        latest.expect("history latest validated"),
        history_limit,
        replies_limit,
        max_history_pages,
        max_replies_pages,
        max_threads,
        max_cursor_recoveries,
        retry_unavailable,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn run_history_and_replies_import<S: archive_sources::SlackSource>(
    source: &mut S,
    store: &PgStore,
    import_store: &mut PgImportStore,
    parser: &ImportParser,
    mapping: &ImportMapping,
    archive_workspace_id: Uuid,
    archive_channel_id: Uuid,
    oldest: SlackTs,
    latest: SlackTs,
    history_limit: u32,
    replies_limit: u32,
    max_history_pages: u32,
    max_replies_pages: u32,
    max_threads: u32,
    max_cursor_recoveries: u32,
    retry_unavailable: bool,
) -> Result<(), CliError> {
    run_history_and_replies_import_inner(
        source,
        store,
        import_store,
        parser,
        mapping,
        archive_workspace_id,
        archive_channel_id,
        oldest,
        latest,
        history_limit,
        replies_limit,
        max_history_pages,
        max_replies_pages,
        max_threads,
        max_cursor_recoveries,
        retry_unavailable,
        None,
    )
    .await
    .map(|_| ())
}

#[allow(clippy::too_many_arguments)]
async fn run_collector_history_and_replies_import<S, St>(
    source: &mut S,
    store: &PgStore,
    import_store: &mut St,
    parser: &ImportParser,
    mapping: &ImportMapping,
    archive_workspace_id: Uuid,
    archive_channel_id: Uuid,
    oldest: SlackTs,
    latest: SlackTs,
    history_limit: u32,
    replies_limit: u32,
    max_history_pages: u32,
    max_replies_pages: u32,
    max_threads: u32,
    max_cursor_recoveries: u32,
    retry_unavailable: bool,
    collector_window: &archive_sources::PendingWindow,
) -> Result<archive_sources::WindowCompletion, CliError>
where
    S: archive_sources::SlackSource,
    St: ImportStore,
{
    run_history_and_replies_import_inner(
        source,
        store,
        import_store,
        parser,
        mapping,
        archive_workspace_id,
        archive_channel_id,
        oldest,
        latest,
        history_limit,
        replies_limit,
        max_history_pages,
        max_replies_pages,
        max_threads,
        max_cursor_recoveries,
        retry_unavailable,
        Some(collector_window),
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn run_history_and_replies_import_inner<S, St>(
    source: &mut S,
    store: &PgStore,
    import_store: &mut St,
    parser: &ImportParser,
    mapping: &ImportMapping,
    archive_workspace_id: Uuid,
    archive_channel_id: Uuid,
    oldest: SlackTs,
    latest: SlackTs,
    history_limit: u32,
    replies_limit: u32,
    max_history_pages: u32,
    max_replies_pages: u32,
    max_threads: u32,
    max_cursor_recoveries: u32,
    retry_unavailable: bool,
    collector_window: Option<&archive_sources::PendingWindow>,
) -> Result<archive_sources::WindowCompletion, CliError>
where
    S: archive_sources::SlackSource,
    St: ImportStore,
{
    let history_scope = if let Some(window) = collector_window {
        ImportScope::new(
            window.scope_key().to_owned(),
            mapping.team_id.clone(),
            mapping.slack_channel_id.clone(),
            "history",
            Some(oldest.clone()),
            Some(latest.clone()),
            None,
        )?
    } else {
        history_scope(&mapping.team_id, &oldest, &latest)?
    };
    let history_checkpoint = load_checkpoint(
        store,
        archive_workspace_id,
        archive_channel_id,
        &history_scope.scope_key,
    )
    .await?;
    let history_enumerated = match history_checkpoint.state {
        CheckpointState::Complete => {
            println!("slack-import: history skipped (checkpoint complete)");
            true
        }
        CheckpointState::Unavailable => {
            return Err(CliError::Runtime("Slack history checkpoint is unavailable"));
        }
        CheckpointState::Active => {
            let report = run_history_import(
                source,
                import_store,
                parser,
                mapping,
                Some(oldest.clone()),
                Some(latest.clone()),
                history_checkpoint.next_cursor,
                history_scope.scope_key.clone(),
                history_limit,
                max_history_pages,
                max_cursor_recoveries,
                if collector_window.is_some() { 0 } else { 3 },
            )
            .await?;
            print_source_report("history", &report);
            report.enumeration_complete
        }
    };

    // Replies are read inside the window that holds their parent, and a window
    // is read once.  After its history, a collector window reads older history,
    // and parents with late replies are queued as its roots.  How far it reads
    // is `OlderRead`: on the observation lane, the windows that read back also
    // store edited and missing messages and read replied threads again.
    let extra_reads = collector_window.map(|window| revisit_import::ExtraReads {
        store,
        parser,
        mapping,
        workspace_id: archive_workspace_id,
        channel_id: archive_channel_id,
        window,
    });
    let mut deferrals = revisit_import::DeferralBudget::default();
    let mut wait = tokio::time::sleep;
    if history_enumerated && let Some(reads) = &extra_reads {
        reads
            .read_older_history(
                source,
                import_store,
                &history_scope,
                revisit_import::OlderRead::of(reads.window, reads.channel_id),
                &mut deferrals,
                &mut wait,
            )
            .await?;
    }
    let root_selection = load_thread_roots(
        store,
        archive_workspace_id,
        archive_channel_id,
        &history_scope,
        max_threads,
        retry_unavailable,
    )
    .await?;
    let root_selection_truncated = root_selection.truncated;
    let mut replies_started = 0_u32;
    let mut replies_skipped = 0_u32;
    let mut replies_unavailable = 0_u32;
    let mut replies_failed = 0_u32;
    for root_ts in root_selection.roots {
        // An older parent queued by the late-reply scan: read its whole thread.
        let whole_thread = collector_window.is_some() && root_ts < oldest;
        let scope = if let Some(window) = collector_window {
            ImportScope::new(
                window.replies_scope_key(&root_ts),
                mapping.team_id.clone(),
                mapping.slack_channel_id.clone(),
                "replies",
                Some(oldest.clone()),
                Some(latest.clone()),
                Some(root_ts.clone()),
            )?
        } else {
            replies_scope(&mapping.team_id, &root_ts, Some(&oldest), Some(&latest))?
        };
        // Persist discovery before the first remote request.  If replies fails
        // before its first page commits, the parent still includes this child
        // scope in durable aggregate coverage.
        let parent_link =
            ImportScopeLink::new(history_scope.scope_key.clone()).map_err(CliError::Archive)?;
        store
            .ensure_import_scope_link(
                archive_workspace_id,
                archive_channel_id,
                scope.clone(),
                parent_link,
            )
            .await
            .map_err(CliError::Archive)?;
        let checkpoint = load_checkpoint(
            store,
            archive_workspace_id,
            archive_channel_id,
            &scope.scope_key,
        )
        .await?;
        let retrying = checkpoint.state == CheckpointState::Unavailable && retry_unavailable;
        let initial_cursor = if retrying {
            mark_checkpoint_retry(store, archive_workspace_id, archive_channel_id, &scope).await?;
            None
        } else {
            checkpoint.next_cursor.clone()
        };
        match checkpoint.state {
            CheckpointState::Complete => {
                replies_skipped += 1;
                continue;
            }
            CheckpointState::Unavailable if !retry_unavailable => {
                replies_unavailable += 1;
                continue;
            }
            CheckpointState::Unavailable | CheckpointState::Active => {}
        }
        // A collector turn writes an open marker first. If the turn is cut by its
        // timeout, the marker stays and this root is deferred, so the next root
        // in the window is reached instead of this one being retried forever.
        let attempt = if collector_window.is_some() {
            Some(
                store
                    .begin_import_thread_attempt(
                        archive_workspace_id,
                        archive_channel_id,
                        scope.clone(),
                    )
                    .await
                    .map_err(CliError::Archive)?,
            )
        } else {
            None
        };
        let result = run_reply_import(
            source,
            import_store,
            parser,
            mapping,
            root_ts,
            Some(oldest.clone()),
            Some(latest.clone()),
            initial_cursor,
            scope.scope_key.clone(),
            Some(history_scope.scope_key.clone()),
            replies_limit,
            max_replies_pages,
            max_cursor_recoveries,
            if collector_window.is_some() { 0 } else { 3 },
            whole_thread,
        )
        .await;
        let report = match (result, attempt) {
            (Ok(report), Some(attempt)) => {
                finish_thread_attempt(
                    store,
                    archive_workspace_id,
                    archive_channel_id,
                    &scope,
                    attempt,
                    ThreadAttemptOutcome::Settled,
                )
                .await?;
                report
            }
            (Ok(report), None) => report,
            (Err(CliError::Slack(SourceError::ThreadNotFound)), attempt) => {
                if let Some(attempt) = attempt {
                    finish_thread_attempt(
                        store,
                        archive_workspace_id,
                        archive_channel_id,
                        &scope,
                        attempt,
                        ThreadAttemptOutcome::Settled,
                    )
                    .await?;
                }
                mark_checkpoint_unavailable(
                    store,
                    archive_workspace_id,
                    archive_channel_id,
                    &scope,
                )
                .await?;
                replies_unavailable += 1;
                println!(
                    "slack-import: replies unavailable (checkpoint persisted unavailable; coverage=partial)"
                );
                continue;
            }
            (Err(error), Some(attempt)) => match thread_attempt_failure(&error) {
                Some(code) => {
                    finish_thread_attempt(
                        store,
                        archive_workspace_id,
                        archive_channel_id,
                        &scope,
                        attempt,
                        ThreadAttemptOutcome::Failed(code),
                    )
                    .await?;
                    replies_failed += 1;
                    println!(
                        "slack-import: replies failed for one thread (root deferred; code={code}; window stays partial)"
                    );
                    continue;
                }
                None => {
                    // Yield, rate limit, or a target-level error: not a root failure.
                    finish_thread_attempt(
                        store,
                        archive_workspace_id,
                        archive_channel_id,
                        &scope,
                        attempt,
                        ThreadAttemptOutcome::Settled,
                    )
                    .await?;
                    return Err(error);
                }
            },
            (Err(error), None) => return Err(error),
        };
        replies_started += 1;
        print_source_report("replies", &report);
    }
    // Threads read again for edits and for replies the older history cannot
    // show, once the window's own threads have all been started.  The window
    // stays pending until they are done, but nothing here counts toward its
    // coverage.
    if history_enumerated
        && !root_selection_truncated
        && let Some(reads) = &extra_reads
        && revisit_import::OlderRead::of(reads.window, reads.channel_id)
            == revisit_import::OlderRead::Whole
    {
        reads
            .revisit_threads(
                source,
                import_store,
                &history_scope,
                &mut deferrals,
                &mut wait,
            )
            .await?;
    }
    let status = load_stored_import_status(
        store,
        archive_workspace_id,
        archive_channel_id,
        &history_scope.scope_key,
        true,
    )
    .await?;
    let enumeration_complete =
        history_enumerated && status.enumeration_complete && !root_selection_truncated;
    // Collector windows only (operator decision 2026-11-09): an attachment whose
    // Slack file was deleted can never be fetched. Its message is stored and the
    // unresolved-file audit keeps the reason, so it does not hold the window open.
    let (page_integrity_complete, partial) = if collector_window.is_some() {
        (
            status.page_integrity_complete_allowing_deleted_files,
            status.partial_allowing_deleted_files,
        )
    } else {
        (status.page_integrity_complete, status.partial)
    };
    let coverage = coverage_status(
        enumeration_complete,
        status.report_count,
        status.records_held,
        partial || status.source_limited || status.uncertain > 0,
        status.unavailable_threads,
    );
    let thread_roots_seen =
        replies_started + replies_skipped + replies_unavailable + replies_failed;
    println!(
        "slack-import: thread_roots={} replies_started={} replies_skipped={} replies_unavailable={} replies_failed={} enumeration={} coverage={} records_held={} uncertain={} source_limited={} unavailable_threads={} remaining_at_least={} deleted_file_pages={}",
        thread_roots_seen,
        replies_started,
        replies_skipped,
        replies_unavailable,
        replies_failed,
        if enumeration_complete {
            "complete"
        } else {
            "partial"
        },
        coverage.label(),
        status.records_held,
        status.uncertain,
        status.source_limited,
        status.unavailable_threads,
        if root_selection_truncated { 1 } else { 0 },
        status.deleted_file_pages
    );
    Ok(archive_sources::WindowCompletion {
        enumeration_complete,
        page_integrity_complete: page_integrity_complete && !root_selection_truncated,
        page_coverage_complete: status.scope_count > 0
            && status.report_count > 0
            && status.records_held == 0
            && !partial
            && !status.source_limited
            && status.uncertain == 0
            && status.unavailable_threads == 0
            && !root_selection_truncated,
        held_records: status.records_held,
        uncertain_events: status.uncertain,
        source_limited: status.source_limited,
        unavailable_threads: status.unavailable_threads,
        duplicate_events: 0,
    })
}

#[allow(clippy::too_many_arguments)]
async fn run_history_import<S, St>(
    source: &mut S,
    store: &mut St,
    parser: &ImportParser,
    mapping: &ImportMapping,
    oldest: Option<SlackTs>,
    latest: Option<SlackTs>,
    initial_cursor: Option<String>,
    checkpoint_key: String,
    page_limit: u32,
    max_pages: u32,
    max_cursor_recoveries: u32,
    max_rate_limit_retries: u32,
) -> Result<archive_sources::ImportRunReport, CliError>
where
    S: archive_sources::SlackSource,
    St: ImportStore,
{
    let provenance = ImportProvenance::new(
        "slack:conversations.history",
        Utc::now().to_rfc3339(),
        SourceKind::History,
    )?;
    let scope = ImportScope::new(
        checkpoint_key.clone(),
        mapping.team_id.clone(),
        mapping.slack_channel_id.clone(),
        "history",
        oldest.clone(),
        latest.clone(),
        None,
    )?;
    run_import(
        source,
        store,
        parser,
        mapping,
        SourceKind::History,
        provenance,
        checkpoint_key,
        ImportRunOptions {
            page_limit,
            initial_cursor,
            request_kind: SourceRequestKind::History {
                oldest,
                latest,
                inclusive: false,
            },
            scope: Some(scope),
            max_cursor_recoveries,
            max_rate_limit_retries,
            max_pages,
            ..ImportRunOptions::default()
        },
    )
    .await
    .map_err(map_import_run_error)
}

#[allow(clippy::too_many_arguments)]
async fn run_reply_import<S, St>(
    source: &mut S,
    store: &mut St,
    parser: &ImportParser,
    mapping: &ImportMapping,
    root_ts: SlackTs,
    oldest: Option<SlackTs>,
    latest: Option<SlackTs>,
    initial_cursor: Option<String>,
    checkpoint_key: String,
    parent_scope_key: Option<String>,
    page_limit: u32,
    max_pages: u32,
    max_cursor_recoveries: u32,
    max_rate_limit_retries: u32,
    whole_thread: bool,
) -> Result<archive_sources::ImportRunReport, CliError>
where
    S: archive_sources::SlackSource,
    St: ImportStore,
{
    let provenance = ImportProvenance::new(
        "slack:conversations.replies",
        Utc::now().to_rfc3339(),
        SourceKind::History,
    )?;
    let scope = ImportScope::new(
        checkpoint_key.clone(),
        mapping.team_id.clone(),
        mapping.slack_channel_id.clone(),
        "replies",
        oldest.clone(),
        latest.clone(),
        Some(root_ts.clone()),
    )?;
    let scope_link = parent_scope_key
        .map(ImportScopeLink::new)
        .transpose()
        .map_err(CliError::Archive)?;
    run_import(
        source,
        store,
        parser,
        mapping,
        SourceKind::History,
        provenance,
        checkpoint_key,
        ImportRunOptions {
            page_limit,
            initial_cursor,
            // The scope keeps the window's bounds; only the request widens.
            request_kind: SourceRequestKind::Replies {
                thread_ts: root_ts,
                oldest: if whole_thread { None } else { oldest },
                latest,
                inclusive: false,
            },
            scope: Some(scope),
            scope_link,
            max_cursor_recoveries,
            max_rate_limit_retries,
            max_pages,
            ..ImportRunOptions::default()
        },
    )
    .await
    .map_err(map_import_run_error)
}

/// Classifies a replies attempt error for the root's failure record. Yield,
/// rate-limit, and target-level errors return `None`: they are not a failure
/// of this one thread, so the existing turn handling keeps them.
fn thread_attempt_failure(error: &CliError) -> Option<&'static str> {
    match error {
        CliError::Slack(
            SourceError::RateLimited { .. }
            | SourceError::MidStreamFailure
            | SourceError::CursorExpired
            | SourceError::ThreadNotFound
            | SourceError::InvalidAuth
            | SourceError::MissingScope
            | SourceError::WorkspaceMismatch
            | SourceError::ChannelNotAllowed,
        ) => None,
        CliError::Slack(_) => Some(THREAD_FAILURE_SOURCE),
        CliError::Parse(_) => Some(THREAD_FAILURE_PARSE),
        CliError::Archive(ArchiveError::InvalidInput(code))
            if *code != "collector_target_mismatch" =>
        {
            Some(THREAD_FAILURE_STORE_REJECTED)
        }
        CliError::Archive(_)
        | CliError::Database
        | CliError::Usage(_)
        | CliError::Config(_)
        | CliError::Filesystem
        | CliError::Runtime(_) => None,
    }
}

async fn finish_thread_attempt(
    store: &PgStore,
    workspace_id: Uuid,
    channel_id: Uuid,
    scope: &ImportScope,
    attempt: Uuid,
    outcome: ThreadAttemptOutcome,
) -> Result<(), CliError> {
    store
        .finish_import_thread_attempt(workspace_id, channel_id, scope.clone(), attempt, outcome)
        .await
        .map_err(CliError::Archive)
}

fn map_import_run_error(error: ImportRunError) -> CliError {
    match error {
        ImportRunError::Source(error) => CliError::Slack(error),
        ImportRunError::Parse(error) => CliError::Parse(error),
        ImportRunError::Store(StoreError::Archive(error)) => CliError::Archive(error),
        ImportRunError::Store(StoreError::TransactionFailed) => CliError::Database,
    }
}

fn format_source_report(label: &str, report: &archive_sources::ImportRunReport) -> String {
    let summary = summarize_page_reports(&report.page_reports);
    let enumeration = report.enumeration_complete;
    let page_coverage = coverage_status(
        enumeration,
        summary.pages,
        summary.records_held,
        summary.partial || report.source_limited || report.store_uncertain > 0,
        0,
    );
    format!(
        "slack-import: {} this_run_pages={} this_run_records_seen={} this_run_records_held={} this_run_records_with_unresolved_attachments={} this_run_attachments_unresolved={} this_run_enumeration={} this_run_page_coverage={} coverage_basis=this_run_only source_limited={} uncertain={} cursor_recoveries={}",
        label,
        report.pages_committed,
        summary.records_seen,
        summary.records_held,
        summary.records_with_unresolved_attachments,
        summary.attachments_unresolved,
        if enumeration { "complete" } else { "partial" },
        page_coverage.label(),
        report.source_limited,
        report.store_uncertain,
        report.cursor_recoveries
    )
}

fn print_source_report(label: &str, report: &archive_sources::ImportRunReport) {
    println!("{}", format_source_report(label, report));
    // Structure-only summaries (subtype, fixed labels, key names) of held
    // records; never a value, text, ID or timestamp.  See parser::held_shape.
    for shape in report
        .page_reports
        .iter()
        .flat_map(|page| page.held_shapes.iter())
    {
        println!("slack-import: {label} held_record {shape}");
    }
}

fn history_checkpoint_key(team_id: &str, oldest: &SlackTs, latest: &SlackTs) -> String {
    format!(
        "slack:v1:team={team_id}:channel={APPROVED_CHANNEL_ID}:kind=history:oldest={oldest}:latest={latest}"
    )
}

fn replies_checkpoint_key(
    team_id: &str,
    root_ts: &SlackTs,
    oldest: Option<&SlackTs>,
    latest: Option<&SlackTs>,
) -> String {
    format!(
        "slack:v1:team={team_id}:channel={APPROVED_CHANNEL_ID}:kind=replies:root={root_ts}:oldest={}:latest={}",
        oldest.map_or("none", SlackTs::as_str),
        latest.map_or("none", SlackTs::as_str)
    )
}

fn history_scope(
    team_id: &str,
    oldest: &SlackTs,
    latest: &SlackTs,
) -> Result<ImportScope, CliError> {
    let scope_key = history_checkpoint_key(team_id, oldest, latest);
    ImportScope::new(
        scope_key,
        team_id,
        APPROVED_CHANNEL_ID,
        "history",
        Some(oldest.clone()),
        Some(latest.clone()),
        None,
    )
    .map_err(CliError::Archive)
}

fn replies_scope(
    team_id: &str,
    root_ts: &SlackTs,
    oldest: Option<&SlackTs>,
    latest: Option<&SlackTs>,
) -> Result<ImportScope, CliError> {
    let scope_key = replies_checkpoint_key(team_id, root_ts, oldest, latest);
    ImportScope::new(
        scope_key,
        team_id,
        APPROVED_CHANNEL_ID,
        "replies",
        oldest.cloned(),
        latest.cloned(),
        Some(root_ts.clone()),
    )
    .map_err(CliError::Archive)
}

async fn load_checkpoint(
    store: &PgStore,
    workspace_id: Uuid,
    channel_id: Uuid,
    checkpoint_key: &str,
) -> Result<StoredCheckpoint, CliError> {
    let checkpoint = store
        .load_import_checkpoint(workspace_id, channel_id, checkpoint_key)
        .await
        .map_err(CliError::Archive)?;
    let state = match checkpoint.state {
        ImportCheckpointState::Active => CheckpointState::Active,
        ImportCheckpointState::Complete => CheckpointState::Complete,
        ImportCheckpointState::Unavailable => CheckpointState::Unavailable,
    };
    Ok(StoredCheckpoint {
        state,
        next_cursor: checkpoint.next_cursor,
    })
}

async fn load_thread_roots(
    store: &PgStore,
    workspace_id: Uuid,
    channel_id: Uuid,
    history_scope: &ImportScope,
    max_threads: u32,
    retry_unavailable: bool,
) -> Result<ThreadRootSelection, CliError> {
    let selected = store
        .select_import_thread_roots(
            workspace_id,
            channel_id,
            history_scope.clone(),
            max_threads,
            retry_unavailable,
        )
        .await
        .map_err(CliError::Archive)?;
    Ok(ThreadRootSelection {
        roots: selected.roots,
        truncated: selected.truncated,
    })
}

fn parse_slack_timestamp(value: &str) -> Result<SlackTs, CliError> {
    SlackTs::parse(value).map_err(|_| CliError::Config("invalid Slack timestamp"))
}

fn map_slack_config_error(_: SlackConfigError) -> CliError {
    CliError::Config("Slack source configuration is invalid")
}

fn load_slack_token() -> Result<SlackToken, CliError> {
    let direct = match env::var_os(SLACK_TOKEN_ENV) {
        None => None,
        Some(value) => Some(
            value
                .into_string()
                .map_err(|_| CliError::Config("Slack token environment is invalid"))?,
        ),
    };
    let file = match env::var_os(SLACK_TOKEN_FILE_ENV) {
        None => None,
        Some(value) => Some(
            value
                .into_string()
                .map_err(|_| CliError::Config("Slack token-file environment is invalid"))?,
        ),
    };
    match (direct, file) {
        (Some(_), Some(_)) => Err(CliError::Config(
            "set only one of SLACKLOGGER_SLACK_TOKEN or SLACKLOGGER_SLACK_TOKEN_FILE",
        )),
        (Some(value), None) => SlackToken::from_secret(value).map_err(map_slack_config_error),
        (None, Some(path)) => read_slack_token_file(Path::new(&path)),
        (None, None) => Err(CliError::Config(
            "SLACKLOGGER_SLACK_TOKEN or SLACKLOGGER_SLACK_TOKEN_FILE is required",
        )),
    }
}

fn read_slack_token_file(path: &Path) -> Result<SlackToken, CliError> {
    read_slack_token_file_outside(path, &slack_repository_root())
}

fn read_slack_token_file_outside(path: &Path, repository: &Path) -> Result<SlackToken, CliError> {
    validate_secure_token_path(path, repository)?;

    let mut file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .map_err(|_| CliError::Filesystem)?;
    let metadata = file.metadata().map_err(|_| CliError::Filesystem)?;
    let effective_uid = unsafe {
        // `geteuid` has no preconditions and only reads the process credential.
        libc::geteuid()
    };
    if !metadata.is_file()
        || metadata.permissions().mode() & 0o077 != 0
        || metadata.uid() != effective_uid
        || metadata.len() > SLACK_TOKEN_FILE_MAX_BYTES
    {
        return Err(CliError::Filesystem);
    }

    let mut bytes = Vec::new();
    Read::by_ref(&mut file)
        .take(SLACK_TOKEN_FILE_MAX_BYTES)
        .read_to_end(&mut bytes)
        .map_err(|_| CliError::Filesystem)?;
    let after_read_metadata = file.metadata().map_err(|_| CliError::Filesystem)?;
    if after_read_metadata.len() != metadata.len() || bytes.len() as u64 != metadata.len() {
        return Err(CliError::Filesystem);
    }
    if bytes.last() == Some(&b'\n') {
        bytes.pop();
        if bytes.last() == Some(&b'\r') {
            bytes.pop();
        }
    }
    let value = String::from_utf8(bytes).map_err(|_| CliError::Filesystem)?;
    SlackToken::from_secret(value).map_err(map_slack_config_error)
}

/// The checkout this binary was built from, used only to reject a token file
/// that lives inside it.  The directory need not exist when the binary runs:
/// an installed binary outlives its build directory, and nothing can be inside
/// a directory that is gone, so the unresolved path then stands in for it.
fn slack_repository_root() -> PathBuf {
    repository_root_of(Path::new(env!("CARGO_MANIFEST_DIR")))
}

fn repository_root_of(manifest_dir: &Path) -> PathBuf {
    let root = manifest_dir
        .parent()
        .and_then(Path::parent)
        .unwrap_or(manifest_dir);
    fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf())
}

fn validate_secure_token_path(path: &Path, repository: &Path) -> Result<(), CliError> {
    if !path.is_absolute()
        || path
            .components()
            .any(|component| matches!(component, Component::CurDir | Component::ParentDir))
    {
        return Err(CliError::Config(
            "Slack token file must be an absolute path",
        ));
    }
    let resolved = fs::canonicalize(path).map_err(|_| CliError::Filesystem)?;
    if resolved.starts_with(repository) {
        return Err(CliError::Config(
            "Slack token file must be outside the repository",
        ));
    }
    Ok(())
}

/// Seed exactly one checked-in attachment fixture, publish its local age
/// object, and commit the database metadata under a scoped file-download
/// lease.  This command deliberately accepts no file path, file bytes,
/// workspace, message, or job identifier from the caller.
async fn seed_encrypted_file_fixture() -> Result<(), CliError> {
    let object_store = required_object_store_from_env()?;
    let fixture = synthetic_fixture();
    let store = connect_store_with_provider(None).await?;

    // Applying the same event is idempotent and also makes this command useful
    // after only `seed-demo`; it still passes through the normal allowlist,
    // inbox, natural-key, and file-job transaction.
    store.apply_event(synthetic_file_event(&fixture)?).await?;

    let Some(mut row) = fetch_synthetic_file(&store, &fixture).await? else {
        return Err(CliError::Runtime(
            "synthetic attachment source is not visible",
        ));
    };
    validate_synthetic_file_row(&row, false)?;

    let expected_checksum = synthetic_file_checksum();
    if row.state == "ready" {
        validate_synthetic_file_row(&row, true)?;
        verify_synthetic_object(&object_store, fixture.workspace_a, expected_checksum)?;
        println!("seed-encrypted-file-fixture: ready (idempotent)");
        return Ok(());
    }
    if !matches!(row.state.as_str(), "pending" | "retry_wait" | "downloading") {
        return Err(CliError::Runtime(
            "synthetic attachment is not in a downloadable state",
        ));
    }

    let unique_key = format!("file:{}", row.file_id);
    let job_id = store
        .enqueue_job(
            "file_download",
            &unique_key,
            Some(fixture.workspace_a),
            Some(fixture.channel_a),
            Some(row.message_id),
            serde_json::json!({"file_id": row.file_id}),
        )
        .await?;
    let lease = claim_fixed_file_job(
        &store,
        fixture.workspace_a,
        fixture.channel_a,
        row.message_id,
        row.file_id,
    )
    .await?
    .ok_or(CliError::Runtime(
        "synthetic attachment job was not claimable",
    ))?;
    if lease.id != job_id {
        let _ = retry_leased_job(
            &store,
            &lease,
            "d0_file_job_identity_mismatch",
            "worker: synthetic attachment job identity mismatch was deferred",
        )
        .await;
        return Err(CliError::Runtime(
            "synthetic attachment job identity changed",
        ));
    }

    if let Err(error) =
        ensure_synthetic_object(&object_store, fixture.workspace_a, expected_checksum)
    {
        // A failed local publication must not leave a live lease marked as
        // successful.  The retry transition is best effort; the command
        // still reports the fixed, redacted failure below.
        let _ = retry_leased_job(
            &store,
            &lease,
            "d0_file_object_error",
            "worker: synthetic object publication failed and the job was deferred",
        )
        .await;
        return Err(error);
    }
    // Record the object before it is published. The owner of a D0 database
    // grants the application role these ledger writes.
    let receipt = object_store
        .verified_receipt(
            fixture.workspace_a,
            parse_uuid(SYNTHETIC_FILE_OBJECT_REF)?,
            expected_checksum,
            SYNTHETIC_FILE_PLAINTEXT.len(),
        )
        .map_err(|_| CliError::Runtime("synthetic object is missing or invalid"))?;
    store
        .register_file_object(&NewFileObject {
            workspace_id: fixture.workspace_a,
            object_ref: SYNTHETIC_FILE_OBJECT_REF.to_owned(),
            slack_file_id: Some(SYNTHETIC_FILE_ID.to_owned()),
            origin: ObjectOrigin::Fetched,
            hold: HoldReason::NotReady,
            facts: FileObjectFacts {
                content_bytes: receipt.plaintext_bytes as u64,
                content_sha256: receipt.plaintext_sha256,
                content_kind: receipt.content_kind.as_str().to_owned(),
                object_bytes: receipt.ciphertext_bytes as u64,
                object_sha256: receipt.ciphertext_sha256,
                crypto_format: SYNTHETIC_FILE_CRYPTO_FORMAT.to_owned(),
                key_version: SYNTHETIC_FILE_KEY_VERSION.to_owned(),
            },
        })
        .await?;
    let completed = store
        .complete_file_download(
            lease.id,
            lease.lease_token,
            row.file_id,
            SYNTHETIC_FILE_OBJECT_REF,
            &expected_checksum,
            SYNTHETIC_FILE_CRYPTO_FORMAT,
            SYNTHETIC_FILE_KEY_VERSION,
        )
        .await?;
    if !completed {
        return Err(CliError::Runtime(
            "synthetic attachment lease was fenced before commit",
        ));
    }

    row = fetch_synthetic_file(&store, &fixture)
        .await?
        .ok_or(CliError::Runtime(
            "synthetic attachment source is no longer visible",
        ))?;
    validate_synthetic_file_row(&row, true)?;
    verify_synthetic_object(&object_store, fixture.workspace_a, expected_checksum)?;
    println!("seed-encrypted-file-fixture: ready");
    Ok(())
}

#[derive(Debug)]
struct SyntheticRetirementRow {
    file_id: Uuid,
    object_ref: String,
}

#[derive(Debug, Default)]
struct SyntheticRetirementDrainCounts {
    selected: usize,
    deleted: usize,
    missing: usize,
    acknowledged: usize,
    skipped_current: usize,
    failed: usize,
}

/// Remove only local objects represented by pending retirement rows for the
/// fixed D0 attachment.  The advisory lock transaction is deliberately kept
/// open across the filesystem operation, while it takes no row locks.  Each
/// acknowledgement uses the store's own short transaction, so purge/ack
/// lock ordering is left to the store contract rather than held behind the
/// guard connection.
async fn purge_encrypted_file_fixture_objects() -> Result<(), CliError> {
    let object_store = required_object_store_from_env()?;
    let fixture = synthetic_fixture();
    let store = connect_store_with_provider(None).await?;
    let mut guard = store.pool().begin().await.map_err(|_| CliError::Database)?;

    sqlx::query("SELECT pg_advisory_xact_lock($1)")
        .bind(SYNTHETIC_FILE_RETIREMENT_DRAIN_LOCK)
        .execute(&mut *guard)
        .await
        .map_err(|_| CliError::Database)?;

    // This SELECT is intentionally after the transaction advisory lock and
    // does not use FOR UPDATE.  The lock serializes drainers without holding
    // file/retirement row locks while local filesystem deletion is in flight.
    let rows = sqlx::query(
        "SELECT r.file_id, r.object_ref
         FROM file_object_retirements r
         JOIN files f ON f.id = r.file_id
         WHERE f.workspace_id = $1
           AND f.slack_file_id = $2
           AND r.state = 'pending'
         ORDER BY r.requested_at, r.id
         LIMIT $3",
    )
    .bind(fixture.workspace_a)
    .bind(SYNTHETIC_FILE_ID)
    .bind((SYNTHETIC_FILE_RETIREMENT_DRAIN_LIMIT + 1) as i64)
    .fetch_all(&mut *guard)
    .await
    .map_err(|_| CliError::Database)?;

    if rows.len() > SYNTHETIC_FILE_RETIREMENT_DRAIN_LIMIT {
        let _ = guard.rollback().await;
        return Err(CliError::Runtime(
            "synthetic retirement batch exceeds the D0 limit",
        ));
    }

    let mut pending = Vec::with_capacity(rows.len());
    for row in rows {
        let file_id = row.try_get("file_id").map_err(|_| CliError::Database)?;
        let object_ref: String = row.try_get("object_ref").map_err(|_| CliError::Database)?;
        let object_id = Uuid::parse_str(&object_ref)
            .map_err(|_| CliError::Runtime("synthetic retirement object reference is invalid"))?;
        if object_id.to_string() != object_ref {
            let _ = guard.rollback().await;
            return Err(CliError::Runtime(
                "synthetic retirement object reference is invalid",
            ));
        }
        pending.push(SyntheticRetirementRow {
            file_id,
            object_ref,
        });
    }

    let mut counts = SyntheticRetirementDrainCounts {
        selected: pending.len(),
        ..SyntheticRetirementDrainCounts::default()
    };
    let mut had_failure = false;

    for retirement in pending {
        // Re-read the current locator immediately before deletion.  A stale
        // retirement must never remove an object that has become current for
        // this file again.  The query is a normal READ COMMITTED statement,
        // with no row lock held by the guard transaction.
        let current_ref = sqlx::query_scalar::<_, Option<String>>(
            "SELECT object_ref FROM files
             WHERE id = $1 AND workspace_id = $2",
        )
        .bind(retirement.file_id)
        .bind(fixture.workspace_a)
        .fetch_optional(&mut *guard)
        .await
        .map_err(|_| CliError::Database)?
        .flatten();
        if current_ref.as_deref() == Some(retirement.object_ref.as_str()) {
            counts.skipped_current += 1;
            had_failure = true;
            continue;
        }

        let object_id = Uuid::parse_str(&retirement.object_ref)
            .map_err(|_| CliError::Runtime("synthetic retirement object reference is invalid"))?;
        match object_store.delete(fixture.workspace_a, object_id) {
            Ok(true) => counts.deleted += 1,
            Ok(false) => counts.missing += 1,
            Err(_) => {
                counts.failed += 1;
                had_failure = true;
                continue;
            }
        }

        // A missing object is an idempotent successful deletion.  The
        // acknowledgement still has to match file_id + expected object_ref;
        // it cannot clear a newer object's retirement row.
        match store
            .acknowledge_file_object_purged(retirement.file_id, &retirement.object_ref)
            .await
        {
            Ok(true) => counts.acknowledged += 1,
            Ok(false) => {
                // Another actor may have acknowledged the row after the
                // guard's SELECT.  Treat that as success only if no pending
                // row remains; otherwise the object was deleted without a
                // durable acknowledgement and the drain must fail closed.
                let remains = sqlx::query_scalar::<_, bool>(
                    "SELECT EXISTS (
                         SELECT 1 FROM file_object_retirements
                         WHERE file_id = $1 AND object_ref = $2 AND state = 'pending'
                     )",
                )
                .bind(retirement.file_id)
                .bind(&retirement.object_ref)
                .fetch_one(&mut *guard)
                .await
                .map_err(|_| CliError::Database)?;
                if remains {
                    counts.failed += 1;
                    had_failure = true;
                } else {
                    counts.acknowledged += 1;
                }
            }
            Err(_) => {
                counts.failed += 1;
                had_failure = true;
            }
        }
    }

    guard.commit().await.map_err(|_| CliError::Database)?;
    println!(
        "purge-encrypted-file-fixture-objects: selected={} deleted={} missing={} acknowledged={} skipped_current={} failed={}",
        counts.selected,
        counts.deleted,
        counts.missing,
        counts.acknowledged,
        counts.skipped_current,
        counts.failed,
    );
    if had_failure {
        return Err(CliError::Runtime(
            "one or more synthetic retirement objects remain pending",
        ));
    }
    Ok(())
}

fn synthetic_file_event(fixture: &SyntheticFixture) -> Result<IngestEvent, CliError> {
    let source_ts = SlackTs::parse(SYNTHETIC_FILE_SOURCE_TS).map_err(CliError::from)?;
    Ok(IngestEvent {
        workspace_id: fixture.workspace_a,
        event_id: "evt-bot-file".to_owned(),
        source: SourceKey {
            team_id: "T_SYN_A".to_owned(),
            channel_id: "C_SYN_A".to_owned(),
            ts: source_ts.clone(),
        },
        source_kind: SourceKind::Event,
        source_version: source_ts,
        change: Change::Upsert {
            text: "合成botが添付メタデータを投稿しました。".to_owned(),
            author_id: "U_SYN_BOT".to_owned(),
            thread_ts: None,
            subtype: Some("bot_message".to_owned()),
            files: vec![FileInput {
                slack_file_id: SYNTHETIC_FILE_ID.to_owned(),
                name: "synthetic-note.txt".to_owned(),
                mime_type: Some("text/plain".to_owned()),
                size: Some(SYNTHETIC_FILE_PLAINTEXT.len() as i64),
            }],
            unresolved_files: Vec::new(),
        },
    })
}

struct SyntheticFileRow {
    file_id: Uuid,
    message_id: Uuid,
    state: String,
    size_bytes: Option<i64>,
    object_ref: Option<String>,
    checksum: Option<Vec<u8>>,
    crypto_format: Option<String>,
    key_version: Option<String>,
}

async fn fetch_synthetic_file(
    store: &PgStore,
    fixture: &SyntheticFixture,
) -> Result<Option<SyntheticFileRow>, CliError> {
    let row = sqlx::query(
        "SELECT f.id AS file_id, m.id AS message_id, f.state, f.size_bytes,
                f.object_ref, f.checksum, f.crypto_format, f.key_version
         FROM files f
         JOIN message_files mf ON mf.file_id = f.id
         JOIN messages m ON m.id = mf.message_id
         WHERE f.workspace_id = $1 AND f.slack_file_id = $2
           AND m.workspace_id = $1 AND m.channel_id = $3
           AND m.source_team_id = 'T_SYN_A'
           AND m.source_channel_id = 'C_SYN_A'
           AND m.source_ts = $4
           AND m.state = 'visible'
         LIMIT 1",
    )
    .bind(fixture.workspace_a)
    .bind(SYNTHETIC_FILE_ID)
    .bind(fixture.channel_a)
    .bind(SYNTHETIC_FILE_SOURCE_TS)
    .fetch_optional(store.pool())
    .await
    .map_err(|_| CliError::Database)?;
    let Some(row) = row else {
        return Ok(None);
    };
    Ok(Some(SyntheticFileRow {
        file_id: row.try_get("file_id").map_err(|_| CliError::Database)?,
        message_id: row.try_get("message_id").map_err(|_| CliError::Database)?,
        state: row.try_get("state").map_err(|_| CliError::Database)?,
        size_bytes: row.try_get("size_bytes").map_err(|_| CliError::Database)?,
        object_ref: row.try_get("object_ref").map_err(|_| CliError::Database)?,
        checksum: row.try_get("checksum").map_err(|_| CliError::Database)?,
        crypto_format: row
            .try_get("crypto_format")
            .map_err(|_| CliError::Database)?,
        key_version: row.try_get("key_version").map_err(|_| CliError::Database)?,
    }))
}

fn validate_synthetic_file_row(
    row: &SyntheticFileRow,
    require_ready: bool,
) -> Result<(), CliError> {
    if row.size_bytes != Some(SYNTHETIC_FILE_PLAINTEXT.len() as i64) {
        return Err(CliError::Runtime(
            "synthetic attachment size metadata mismatched",
        ));
    }
    if require_ready && row.state != "ready" {
        return Err(CliError::Runtime("synthetic attachment is not ready"));
    }
    if row.state == "ready" {
        let expected_checksum = synthetic_file_checksum();
        if row.object_ref.as_deref() != Some(SYNTHETIC_FILE_OBJECT_REF)
            || row.checksum.as_deref() != Some(expected_checksum.as_slice())
            || row.crypto_format.as_deref() != Some(SYNTHETIC_FILE_CRYPTO_FORMAT)
            || row.key_version.as_deref() != Some(SYNTHETIC_FILE_KEY_VERSION)
        {
            return Err(CliError::Runtime(
                "synthetic attachment metadata does not match the fixed object",
            ));
        }
    }
    Ok(())
}

fn synthetic_file_checksum() -> [u8; 32] {
    let digest = Sha256::digest(SYNTHETIC_FILE_PLAINTEXT);
    let mut checksum = [0_u8; 32];
    checksum.copy_from_slice(&digest);
    checksum
}

fn ensure_synthetic_object(
    object_store: &ObjectStore,
    workspace_id: Uuid,
    expected_checksum: [u8; 32],
) -> Result<bool, CliError> {
    match object_store.get_verified(
        workspace_id,
        parse_uuid(SYNTHETIC_FILE_OBJECT_REF)?,
        expected_checksum,
        SYNTHETIC_FILE_PLAINTEXT.len(),
    ) {
        Ok(_) => Ok(false),
        Err(ObjectStoreError::ObjectNotFound) => match object_store.put(
            workspace_id,
            parse_uuid(SYNTHETIC_FILE_OBJECT_REF)?,
            SYNTHETIC_FILE_PLAINTEXT,
        ) {
            Ok(receipt) if receipt.plaintext_sha256 == expected_checksum => Ok(true),
            Ok(_) => Err(CliError::Runtime(
                "synthetic object checksum was not stable",
            )),
            Err(ObjectStoreError::ObjectAlreadyExists) => {
                verify_synthetic_object(object_store, workspace_id, expected_checksum)?;
                Ok(false)
            }
            Err(_) => Err(CliError::Runtime("synthetic object publication failed")),
        },
        Err(_) => Err(CliError::Runtime(
            "synthetic object exists with invalid authenticated content",
        )),
    }
}

fn verify_synthetic_object(
    object_store: &ObjectStore,
    workspace_id: Uuid,
    expected_checksum: [u8; 32],
) -> Result<(), CliError> {
    object_store
        .get_verified(
            workspace_id,
            parse_uuid(SYNTHETIC_FILE_OBJECT_REF)?,
            expected_checksum,
            SYNTHETIC_FILE_PLAINTEXT.len(),
        )
        .map(|_| ())
        .map_err(|_| CliError::Runtime("synthetic object is missing or invalid"))
}

async fn claim_fixed_file_job(
    store: &PgStore,
    workspace_id: Uuid,
    channel_id: Uuid,
    message_id: Uuid,
    file_id: Uuid,
) -> Result<Option<JobLease>, CliError> {
    let unique_key = format!("file:{file_id}");
    let worker_id = "slacklogger-d0-file-fixture";
    let mut tx = store.pool().begin().await.map_err(|_| CliError::Database)?;
    let row = sqlx::query(
        "SELECT id, job_type, unique_key, workspace_id, channel_id, message_id,
                payload, attempts
         FROM jobs
         WHERE job_type = 'file_download' AND unique_key = $1
           AND workspace_id = $2 AND channel_id = $3 AND message_id = $4
           AND payload->>'file_id' = $5
           AND ((state IN ('queued', 'retry_wait') AND next_run_at <= clock_timestamp())
                OR (state = 'running' AND lease_expires_at <= clock_timestamp()))
         FOR UPDATE SKIP LOCKED
         LIMIT 1",
    )
    .bind(&unique_key)
    .bind(workspace_id)
    .bind(channel_id)
    .bind(message_id)
    .bind(file_id.to_string())
    .fetch_optional(&mut *tx)
    .await
    .map_err(|_| CliError::Database)?;
    let Some(row) = row else {
        tx.commit().await.map_err(|_| CliError::Database)?;
        return Ok(None);
    };
    let lease_token = Uuid::new_v4();
    let lease_expires_at = Utc::now() + ChronoDuration::seconds(60);
    let id: Uuid = row.try_get("id").map_err(|_| CliError::Database)?;
    sqlx::query(
        "UPDATE jobs
         SET state = 'running', lease_token = $2, lease_expires_at = $3,
             worker_id = $4, attempts = attempts + 1, updated_at = clock_timestamp()
         WHERE id = $1",
    )
    .bind(id)
    .bind(lease_token)
    .bind(lease_expires_at)
    .bind(worker_id)
    .execute(&mut *tx)
    .await
    .map_err(|_| CliError::Database)?;
    let lease = JobLease {
        id,
        job_type: row.try_get("job_type").map_err(|_| CliError::Database)?,
        unique_key: row.try_get("unique_key").map_err(|_| CliError::Database)?,
        workspace_id: row
            .try_get("workspace_id")
            .map_err(|_| CliError::Database)?,
        channel_id: row.try_get("channel_id").map_err(|_| CliError::Database)?,
        message_id: row.try_get("message_id").map_err(|_| CliError::Database)?,
        payload: row.try_get("payload").map_err(|_| CliError::Database)?,
        attempts: row.try_get("attempts").map_err(|_| CliError::Database)?,
        lease_token,
        lease_expires_at,
    };
    tx.commit().await.map_err(|_| CliError::Database)?;
    Ok(Some(lease))
}

fn source_kind_label(kind: SourceKind) -> &'static str {
    match kind {
        SourceKind::History => "history",
        SourceKind::Import => "import",
        SourceKind::Event => "event",
    }
}

fn semantic_source_ts(index: usize) -> Result<SlackTs, CliError> {
    if index >= SEMANTIC_REINDEX_COUNT {
        return Err(CliError::Config("semantic fixture index is out of range"));
    }
    let raw_ts = format!("{}.{:06}", 1_701_000_000_i64 + index as i64, 1);
    SlackTs::parse(&raw_ts).map_err(CliError::from)
}

async fn worker_once(
    once: bool,
    worker_id: &str,
    provider_mode: ProviderMode,
) -> Result<(), CliError> {
    if !once {
        return Err(CliError::Usage("worker requires --once in D0"));
    }
    if worker_id.is_empty() || worker_id.len() > 256 || worker_id.chars().any(char::is_whitespace) {
        return Err(CliError::Usage("worker_id is invalid"));
    }
    // Claim and process purge/reconcile jobs without constructing or probing
    // an embedding provider.  Only an embedding lease enters the provider
    // path below; deletion must remain available while semantic search is
    // disabled or its local model is unavailable.
    let store = connect_store_with_provider(None).await?;
    let job_types = [
        "embedding".to_owned(),
        "purge_message".to_owned(),
        "reconcile_message".to_owned(),
    ];
    let lease = store
        .claim_job(worker_id, &job_types, ChronoDuration::seconds(60))
        .await?;
    let Some(lease) = lease else {
        println!("worker: no pending D0 jobs");
        return Ok(());
    };

    match lease.job_type.as_str() {
        "embedding" => {
            let provider = build_provider(provider_mode)?;
            process_embedding_job(&store, &lease, provider.as_ref()).await
        }
        "purge_message" => process_purge_job(&store, &lease).await,
        "reconcile_message" => process_reconcile_job(&store, &lease).await,
        _ => {
            retry_leased_job(
                &store,
                &lease,
                "d0_worker_deferred",
                "worker: one unsupported D0 job deferred",
            )
            .await
        }
    }
}

async fn process_purge_job(store: &PgStore, lease: &JobLease) -> Result<(), CliError> {
    let result = store
        .purge_message(lease.id, lease.lease_token)
        .await?
        .ok_or(CliError::Runtime("purge lease was lost before commit"))?;
    match result.status {
        PurgeStatus::Completed => {
            println!("worker: purge completed");
            Ok(())
        }
        PurgeStatus::RetryPendingExternalObject => {
            println!("worker: purge deferred until external object deletion is acknowledged");
            Ok(())
        }
        PurgeStatus::RetryPendingRetention => {
            println!("worker: purge deferred until retention deadline");
            Ok(())
        }
        PurgeStatus::Rejected => Err(CliError::Runtime("purge job was blocked by source state")),
    }
}

async fn process_reconcile_job(store: &PgStore, lease: &JobLease) -> Result<(), CliError> {
    let blocked = store
        .block_reconcile_job(
            lease.id,
            lease.lease_token,
            "slack_reconcile_requires_source",
        )
        .await?;
    if !blocked {
        return Err(CliError::Runtime("reconcile lease was lost before block"));
    }
    println!("worker: reconcile blocked; an approved source is required");
    Ok(())
}

async fn process_embedding_job(
    store: &PgStore,
    lease: &JobLease,
    provider: &dyn EmbeddingProvider,
) -> Result<(), CliError> {
    let Some(message_id) = lease.message_id else {
        return obsolete_leased_job(
            store,
            lease,
            "embedding_job_invalid",
            "worker: malformed embedding job was closed",
        )
        .await;
    };
    let Some(requested_version) = lease
        .payload
        .get("content_version")
        .and_then(|value| value.as_str())
    else {
        return obsolete_leased_job(
            store,
            lease,
            "embedding_job_invalid",
            "worker: malformed embedding job was closed",
        )
        .await;
    };

    let spec = provider.spec();
    let payload_model_name = lease
        .payload
        .get("model_name")
        .and_then(|value| value.as_str());
    let payload_model_revision = lease
        .payload
        .get("model_revision")
        .and_then(|value| value.as_str());
    if payload_model_name.is_some_and(|name| name != spec.name)
        || payload_model_revision.is_some_and(|revision| revision != spec.revision)
    {
        return obsolete_leased_job(
            store,
            lease,
            "embedding_model_mismatch",
            "worker: embedding job model did not match the selected provider",
        )
        .await;
    }

    let row = sqlx::query(
        "SELECT body_text, content_version, content_hash, state
         FROM messages WHERE id = $1",
    )
    .bind(message_id)
    .fetch_optional(store.pool())
    .await
    .map_err(|_| CliError::Database)?;
    let Some(row) = row else {
        return obsolete_leased_job(
            store,
            lease,
            "embedding_source_obsolete",
            "worker: missing embedding source was closed",
        )
        .await;
    };
    let body: Option<String> = row.try_get("body_text").map_err(|_| CliError::Database)?;
    let content_version: String = row
        .try_get("content_version")
        .map_err(|_| CliError::Database)?;
    let source_hash: Vec<u8> = row
        .try_get("content_hash")
        .map_err(|_| CliError::Database)?;
    let state: String = row.try_get("state").map_err(|_| CliError::Database)?;
    if content_version != requested_version {
        return obsolete_leased_job(
            store,
            lease,
            "embedding_source_stale",
            "worker: stale embedding job was closed",
        )
        .await;
    }
    let Some(body) = body else {
        return obsolete_leased_job(
            store,
            lease,
            "embedding_source_obsolete",
            "worker: empty embedding source was closed",
        )
        .await;
    };
    if state != "visible" || source_hash.is_empty() {
        return obsolete_leased_job(
            store,
            lease,
            "embedding_source_obsolete",
            "worker: stale or deleted embedding source was closed",
        )
        .await;
    }

    let chunks = match provider.embed_chunks(&body).await {
        Ok(chunks) => chunks,
        Err(_) => {
            return retry_leased_job(
                store,
                lease,
                "embedding_provider_error",
                "worker: embedding provider failed and the job was deferred",
            )
            .await;
        }
    };
    if chunks.is_empty() {
        return obsolete_leased_job(
            store,
            lease,
            "embedding_chunks_missing",
            "worker: embedding provider returned no chunks",
        )
        .await;
    }

    let mut chunk_writes = Vec::with_capacity(chunks.len());
    for (expected_index, chunk) in chunks.into_iter().enumerate() {
        if chunk.index != expected_index
            || chunk.index > i32::MAX as usize
            || chunk.validate(&spec).is_err()
        {
            return obsolete_leased_job(
                store,
                lease,
                "embedding_result_invalid",
                "worker: embedding provider returned an invalid batch",
            )
            .await;
        }
        chunk_writes.push(EmbeddingChunkWrite {
            chunk_index: chunk.index as i32,
            vector: chunk.vector,
        });
    }
    let chunk_count = chunk_writes.len();
    let accepted = match store
        .complete_embeddings(EmbeddingBatchWrite {
            job_id: lease.id,
            lease_token: lease.lease_token,
            message_id,
            content_version,
            model_name: spec.name,
            model_revision: spec.revision,
            source_hash,
            chunks: chunk_writes,
        })
        .await
    {
        Ok(accepted) => accepted,
        Err(_) => {
            return retry_leased_job(
                store,
                lease,
                "embedding_commit_error",
                "worker: embedding commit failed and the job was deferred",
            )
            .await;
        }
    };
    if accepted {
        println!("worker: embedding batch committed (chunks={chunk_count})");
    } else {
        println!("worker: embedding result was fenced out");
    }
    Ok(())
}

async fn obsolete_leased_job(
    store: &PgStore,
    lease: &JobLease,
    error_code: &'static str,
    message: &'static str,
) -> Result<(), CliError> {
    let closed = store
        .obsolete_job(lease.id, lease.lease_token, error_code)
        .await?;
    if !closed {
        return Err(CliError::Runtime(
            "job lease was lost before obsolete close",
        ));
    }
    println!("{message}");
    Ok(())
}

async fn retry_leased_job(
    store: &PgStore,
    lease: &JobLease,
    error_code: &'static str,
    message: &'static str,
) -> Result<(), CliError> {
    let deferred = store
        .retry_job(
            lease.id,
            lease.lease_token,
            Utc::now() + ChronoDuration::seconds(60),
            error_code,
        )
        .await?;
    if !deferred {
        return Err(CliError::Runtime("job lease was lost before retry"));
    }
    println!("{message}");
    Ok(())
}

fn build_provider(mode: ProviderMode) -> Result<Arc<dyn EmbeddingProvider>, CliError> {
    match mode {
        ProviderMode::Fake => Ok(Arc::new(
            FakeEmbeddingProvider::try_new(FAKE_MODEL_DIMENSIONS).map_err(CliError::from)?,
        )),
        ProviderMode::Real => Ok(Arc::new(real_provider_from_env()?)),
    }
}

fn real_provider_from_env() -> Result<HttpEmbeddingProvider, CliError> {
    let (endpoint, token_path) = embedding_config_from_env()?;
    let Some(endpoint) = endpoint else {
        return Err(CliError::Config(
            "real embedding provider requires SLACKLOGGER_EMBEDDING_URL and SLACKLOGGER_EMBEDDING_TOKEN_FILE",
        ));
    };
    let Some(token_path) = token_path else {
        return Err(CliError::Config(
            "real embedding provider requires SLACKLOGGER_EMBEDDING_URL and SLACKLOGGER_EMBEDDING_TOKEN_FILE",
        ));
    };
    HttpEmbeddingProvider::from_token_file(&endpoint, token_path)
        .map_err(|_| CliError::Config("local embedding provider configuration is invalid"))
}

fn embedding_config_from_env() -> Result<(Option<String>, Option<PathBuf>), CliError> {
    let endpoint = match env::var(EMBEDDING_URL_ENV) {
        Ok(value) if value.is_empty() => {
            return Err(CliError::Config(
                "SLACKLOGGER_EMBEDDING_URL must not be empty",
            ));
        }
        Ok(value) => Some(value),
        Err(env::VarError::NotPresent) => None,
        Err(env::VarError::NotUnicode(_)) => {
            return Err(CliError::Config("SLACKLOGGER_EMBEDDING_URL is invalid"));
        }
    };
    let token_path = match env::var_os(EMBEDDING_TOKEN_FILE_ENV) {
        Some(value) if value.is_empty() => {
            return Err(CliError::Config(
                "SLACKLOGGER_EMBEDDING_TOKEN_FILE must not be empty",
            ));
        }
        Some(value) => Some(PathBuf::from(value)),
        None => None,
    };
    if endpoint.is_some() != token_path.is_some() {
        return Err(CliError::Config(
            "SLACKLOGGER_EMBEDDING_URL and SLACKLOGGER_EMBEDDING_TOKEN_FILE must be set together",
        ));
    }
    Ok((endpoint, token_path))
}

async fn register_model(provider_mode: ProviderMode) -> Result<(), CliError> {
    let provider = build_provider(provider_mode)?;
    ensure_provider_ready(provider.as_ref(), provider_mode).await?;
    let spec = provider.spec();
    let store = connect_store_with_provider(Some(provider)).await?;
    register_model_row(&store, &spec).await?;
    println!("register-model: selected embedding model is ready");
    Ok(())
}

async fn reindex(provider_mode: ProviderMode, semantic_fixture: bool) -> Result<(), CliError> {
    let provider = build_provider(provider_mode)?;
    ensure_provider_ready(provider.as_ref(), provider_mode).await?;
    let spec = provider.spec();
    if spec.is_fake {
        return Err(CliError::Config(
            "reindex requires the real local embedding provider",
        ));
    }
    let store = connect_store_with_provider(Some(provider)).await?;
    register_model_row(&store, &spec).await?;

    let fixture = synthetic_fixture();
    let expected_count = if semantic_fixture {
        SEMANTIC_REINDEX_COUNT
    } else {
        SYNTHETIC_REINDEX_COUNT
    };
    let rows = if semantic_fixture {
        sqlx::query(
            "SELECT id
             FROM messages
             WHERE workspace_id = $1 AND channel_id = $2
               AND source_team_id = 'T_SYN_A' AND source_channel_id = 'C_SYN_A'
               AND source_ts >= $3 AND source_ts < $4 AND state = 'visible'
             ORDER BY source_ts, id
             LIMIT $5",
        )
        .bind(fixture.workspace_a)
        .bind(fixture.channel_a)
        .bind(SEMANTIC_FIRST_TS)
        .bind(SEMANTIC_AFTER_LAST_TS)
        .bind(expected_count as i64)
        .fetch_all(store.pool())
        .await
        .map_err(|_| CliError::Database)?
    } else {
        sqlx::query(
            "SELECT id
             FROM messages
             WHERE workspace_id IN ($1, $2)
               AND channel_id IN ($3, $4)
               AND source_team_id IN ('T_SYN_A', 'T_SYN_B')
               AND source_channel_id IN ('C_SYN_A', 'C_SYN_B')
               AND source_ts < $5 AND state = 'visible'
             ORDER BY workspace_id, created_at, id
             LIMIT $6",
        )
        .bind(fixture.workspace_a)
        .bind(fixture.workspace_b)
        .bind(fixture.channel_a)
        .bind(fixture.channel_b)
        .bind(SEMANTIC_FIRST_TS)
        .bind(expected_count as i64)
        .fetch_all(store.pool())
        .await
        .map_err(|_| CliError::Database)?
    };
    if rows.len() != expected_count {
        return Err(CliError::Config(
            "reindex requires the selected visible synthetic messages; ingest the fixture first",
        ));
    }

    for row in rows {
        let message_id: Uuid = row.try_get("id").map_err(|_| CliError::Database)?;
        store
            .enqueue_embedding_reindex(message_id, &spec.name, &spec.revision)
            .await?;
    }
    if semantic_fixture {
        println!("reindex: twenty semantic synthetic embedding jobs are queued");
    } else {
        println!("reindex: five synthetic embedding jobs are queued");
    }
    Ok(())
}

async fn ensure_provider_ready(
    provider: &dyn EmbeddingProvider,
    mode: ProviderMode,
) -> Result<(), CliError> {
    if mode == ProviderMode::Real {
        provider
            .health_check()
            .await
            .map_err(|_| CliError::Config("local embedding provider is not ready"))?;
    }
    Ok(())
}

async fn register_model_row(store: &PgStore, spec: &ModelSpec) -> Result<(), CliError> {
    spec.validate().map_err(CliError::from)?;
    sqlx::query(
        "INSERT INTO embedding_models (name, revision, dimensions, is_fake, state)
         VALUES ($1, $2, $3, $4, 'ready')
         ON CONFLICT (name, revision) DO UPDATE SET dimensions = EXCLUDED.dimensions,
             is_fake = EXCLUDED.is_fake, state = 'ready'",
    )
    .bind(&spec.name)
    .bind(&spec.revision)
    .bind(spec.dimensions as i32)
    .bind(spec.is_fake)
    .execute(store.pool())
    .await
    .map_err(|_| CliError::Database)?;
    Ok(())
}

fn content_provider_from_env()
-> Result<Option<Arc<dyn slacklogger::EncryptedObjectProvider>>, CliError> {
    let Some(object_store) = object_store_from_env(false)? else {
        return Ok(None);
    };
    Ok(Some(Arc::new(
        slacklogger::LocalEncryptedObjectProvider::new(object_store),
    )))
}

fn required_object_store_from_env() -> Result<ObjectStore, CliError> {
    object_store_from_env(true)?.ok_or(CliError::Config(
        "SLACKLOGGER_OBJECT_ROOT and SLACKLOGGER_OBJECT_IDENTITY_FILE are required",
    ))
}

fn object_store_from_env(required: bool) -> Result<Option<ObjectStore>, CliError> {
    let root = object_path_env(OBJECT_ROOT_ENV)?;
    let identity_file = object_path_env(OBJECT_IDENTITY_FILE_ENV)?;
    validate_object_env_pair(root.as_deref(), identity_file.as_deref(), required)?;
    let (Some(root), Some(identity_file)) = (root, identity_file) else {
        return Ok(None);
    };

    let repository = fs::canonicalize(env::current_dir().map_err(|_| CliError::Filesystem)?)
        .map_err(|_| CliError::Filesystem)?;
    validate_object_path(&root, &repository, "SLACKLOGGER_OBJECT_ROOT")?;
    validate_object_path(
        &identity_file,
        &repository,
        "SLACKLOGGER_OBJECT_IDENTITY_FILE",
    )?;
    ObjectStore::from_identity_file(&root, &identity_file)
        .map(Some)
        .map_err(|_| CliError::Config("local object-store configuration is invalid"))
}

fn validate_object_env_pair(
    root: Option<&Path>,
    identity_file: Option<&Path>,
    required: bool,
) -> Result<(), CliError> {
    if root.is_some() != identity_file.is_some() {
        return Err(CliError::Config(
            "SLACKLOGGER_OBJECT_ROOT and SLACKLOGGER_OBJECT_IDENTITY_FILE must be set together",
        ));
    }
    if required && root.is_none() {
        return Err(CliError::Config(
            "SLACKLOGGER_OBJECT_ROOT and SLACKLOGGER_OBJECT_IDENTITY_FILE are required",
        ));
    }
    Ok(())
}

fn object_path_env(name: &'static str) -> Result<Option<PathBuf>, CliError> {
    match env::var_os(name) {
        None => Ok(None),
        Some(value) => {
            let path = PathBuf::from(value);
            if path.as_os_str().is_empty() {
                return Err(CliError::Config("object-store path must not be empty"));
            }
            Ok(Some(path))
        }
    }
}

fn validate_object_path(
    path: &Path,
    repository: &Path,
    variable: &'static str,
) -> Result<(), CliError> {
    if !path.is_absolute()
        || path
            .components()
            .any(|component| matches!(component, Component::CurDir | Component::ParentDir))
    {
        return Err(CliError::Config(match variable {
            OBJECT_ROOT_ENV => "SLACKLOGGER_OBJECT_ROOT must be an absolute off-repository path",
            OBJECT_IDENTITY_FILE_ENV => {
                "SLACKLOGGER_OBJECT_IDENTITY_FILE must be an absolute off-repository path"
            }
            _ => "object-store path is invalid",
        }));
    }
    let candidate = canonical_candidate(path).map_err(|_| {
        CliError::Config(match variable {
            OBJECT_ROOT_ENV => "SLACKLOGGER_OBJECT_ROOT is not accessible",
            OBJECT_IDENTITY_FILE_ENV => "SLACKLOGGER_OBJECT_IDENTITY_FILE is not accessible",
            _ => "object-store path is not accessible",
        })
    })?;
    if candidate == Path::new("/") {
        return Err(CliError::Config("object-store path is too broad"));
    }
    if candidate.starts_with(repository) {
        return Err(CliError::Config(
            "object-store paths must be outside the repository",
        ));
    }
    Ok(())
}

async fn seed_demo(token_dir: &Path) -> Result<(), CliError> {
    let fixture = synthetic_fixture();
    let token_dir = prepare_token_dir(token_dir)?;
    let principal_a_token = read_or_create_token(&token_dir.join("principal-a.token"))?;
    let principal_b_token = read_or_create_token(&token_dir.join("principal-b.token"))?;
    let pool = connect_required_database().await?;
    let now = Utc::now();
    let fresh_until = now + ChronoDuration::days(30);
    let ids = DemoSessionIds::new()?;

    let mut tx = pool.begin().await.map_err(|_| CliError::Database)?;
    seed_principal(&mut tx, fixture.principal_a, "D0 Principal A").await?;
    seed_principal(&mut tx, fixture.principal_b, "D0 Principal B").await?;
    seed_workspace(&mut tx, fixture.workspace_a, "T_SYN_A", "D0 Workspace A").await?;
    seed_workspace(&mut tx, fixture.workspace_b, "T_SYN_B", "D0 Workspace B").await?;

    seed_user(&mut tx, fixture.workspace_a, "U_SYN_A", "D0 User A", None).await?;
    seed_user(
        &mut tx,
        fixture.workspace_a,
        "U_SYN_BOT",
        "D0 Synthetic Bot",
        Some("B_SYN_BOT"),
    )
    .await?;
    seed_user(&mut tx, fixture.workspace_b, "U_SYN_B", "D0 User B", None).await?;

    seed_channel(
        &mut tx,
        fixture.workspace_a,
        fixture.channel_a,
        "C_SYN_A",
        "synthetic-alpha",
    )
    .await?;
    seed_channel(
        &mut tx,
        fixture.workspace_b,
        fixture.channel_b,
        "C_SYN_B",
        "synthetic-beta",
    )
    .await?;
    seed_collection_target(&mut tx, fixture.workspace_a, fixture.channel_a).await?;
    seed_collection_target(&mut tx, fixture.workspace_b, fixture.channel_b).await?;
    seed_membership(
        &mut tx,
        fixture.workspace_a,
        fixture.channel_a,
        "U_SYN_A",
        now,
        fresh_until,
    )
    .await?;
    seed_membership(
        &mut tx,
        fixture.workspace_b,
        fixture.channel_b,
        "U_SYN_B",
        now,
        fresh_until,
    )
    .await?;
    seed_identity_link(
        &mut tx,
        ids.identity_a,
        fixture.principal_a,
        fixture.workspace_a,
        "U_SYN_A",
        now,
    )
    .await?;
    seed_identity_link(
        &mut tx,
        ids.identity_b,
        fixture.principal_b,
        fixture.workspace_b,
        "U_SYN_B",
        now,
    )
    .await?;
    seed_external_identity(
        &mut tx,
        ids.external_identity_a,
        fixture.principal_a,
        "d0",
        "principal-a",
    )
    .await?;
    seed_external_identity(
        &mut tx,
        ids.external_identity_b,
        fixture.principal_b,
        "d0",
        "principal-b",
    )
    .await?;
    seed_session(
        &mut tx,
        ids.session_a,
        fixture.principal_a,
        &principal_a_token,
        now,
    )
    .await?;
    seed_session(
        &mut tx,
        ids.session_b,
        fixture.principal_b,
        &principal_b_token,
        now,
    )
    .await?;
    seed_fake_embedding_model(&mut tx).await?;
    tx.commit().await.map_err(|_| CliError::Database)?;

    println!("seed-demo: two synthetic workspaces and isolated sessions are ready");
    println!(
        "seed-demo: principal-a token file is {}",
        token_dir.join("principal-a.token").display()
    );
    println!(
        "seed-demo: principal-b token file is {}",
        token_dir.join("principal-b.token").display()
    );
    Ok(())
}

#[derive(Debug, Clone, Copy)]
struct DemoSessionIds {
    identity_a: Uuid,
    identity_b: Uuid,
    external_identity_a: Uuid,
    external_identity_b: Uuid,
    session_a: Uuid,
    session_b: Uuid,
}

impl DemoSessionIds {
    fn new() -> Result<Self, CliError> {
        Ok(Self {
            identity_a: parse_uuid("cccccccc-cccc-4ccc-8ccc-cccccccccccc")?,
            identity_b: parse_uuid("dddddddd-dddd-4ddd-8ddd-dddddddddddd")?,
            external_identity_a: parse_uuid("eeeeeeee-eeee-4eee-8eee-eeeeeeeeeeee")?,
            external_identity_b: parse_uuid("ffffffff-ffff-4fff-8fff-ffffffffffff")?,
            session_a: parse_uuid("12345678-1234-4234-8234-1234567890ab")?,
            session_b: parse_uuid("87654321-4321-4432-8432-ba0987654321")?,
        })
    }
}

fn fixture_channel_id(fixture: &SyntheticFixture, event: &IngestEvent) -> Result<Uuid, CliError> {
    if event.workspace_id == fixture.workspace_a && event.source.channel_id == "C_SYN_A" {
        return Ok(fixture.channel_a);
    }
    if event.workspace_id == fixture.workspace_b && event.source.channel_id == "C_SYN_B" {
        return Ok(fixture.channel_b);
    }
    Err(CliError::Config(
        "synthetic fixture has an unknown workspace/channel",
    ))
}

async fn seed_principal(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    id: Uuid,
    display_name: &str,
) -> Result<(), CliError> {
    sqlx::query(
        "INSERT INTO principals (id, display_name, status)
         VALUES ($1, $2, 'enabled')
         ON CONFLICT (id) DO UPDATE SET display_name = EXCLUDED.display_name, status = 'enabled'",
    )
    .bind(id)
    .bind(display_name)
    .execute(&mut **tx)
    .await
    .map_err(|_| CliError::Database)?;
    Ok(())
}

async fn seed_workspace(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    id: Uuid,
    slack_team_id: &str,
    display_name: &str,
) -> Result<(), CliError> {
    sqlx::query(
        "INSERT INTO workspaces (id, slack_team_id, display_name, state)
         VALUES ($1, $2, $3, 'enabled')
         ON CONFLICT (id) DO UPDATE SET slack_team_id = EXCLUDED.slack_team_id,
             display_name = EXCLUDED.display_name, state = 'enabled'",
    )
    .bind(id)
    .bind(slack_team_id)
    .bind(display_name)
    .execute(&mut **tx)
    .await
    .map_err(|_| CliError::Database)?;
    Ok(())
}

async fn seed_user(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    workspace_id: Uuid,
    slack_user_id: &str,
    display_name: &str,
    bot_id: Option<&str>,
) -> Result<(), CliError> {
    sqlx::query(
        "INSERT INTO slack_users (workspace_id, slack_user_id, display_name, deleted, bot_id)
         VALUES ($1, $2, $3, false, $4)
         ON CONFLICT (workspace_id, slack_user_id) DO UPDATE SET display_name = EXCLUDED.display_name,
             deleted = false, bot_id = EXCLUDED.bot_id, updated_at = now()",
    )
    .bind(workspace_id)
    .bind(slack_user_id)
    .bind(display_name)
    .bind(bot_id)
    .execute(&mut **tx)
    .await
    .map_err(|_| CliError::Database)?;
    Ok(())
}

async fn seed_channel(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    workspace_id: Uuid,
    id: Uuid,
    slack_channel_id: &str,
    name: &str,
) -> Result<(), CliError> {
    sqlx::query(
        "INSERT INTO channels (id, workspace_id, slack_channel_id, name, kind, archived, collected)
         VALUES ($1, $2, $3, $4, 'public', false, true)
         ON CONFLICT (id) DO UPDATE SET workspace_id = EXCLUDED.workspace_id,
             slack_channel_id = EXCLUDED.slack_channel_id, name = EXCLUDED.name,
             kind = 'public', archived = false, collected = true",
    )
    .bind(id)
    .bind(workspace_id)
    .bind(slack_channel_id)
    .bind(name)
    .execute(&mut **tx)
    .await
    .map_err(|_| CliError::Database)?;
    Ok(())
}

async fn seed_collection_target(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    workspace_id: Uuid,
    channel_id: Uuid,
) -> Result<(), CliError> {
    sqlx::query(
        "INSERT INTO collection_targets (workspace_id, channel_id, approved_scope, enabled, checked_at)
         VALUES ($1, $2, 'messages', true, now())
         ON CONFLICT (workspace_id, channel_id) DO UPDATE SET approved_scope = 'messages',
             enabled = true, checked_at = now()",
    )
    .bind(workspace_id)
    .bind(channel_id)
    .execute(&mut **tx)
    .await
    .map_err(|_| CliError::Database)?;
    Ok(())
}

async fn seed_membership(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    workspace_id: Uuid,
    channel_id: Uuid,
    slack_user_id: &str,
    checked_at: chrono::DateTime<Utc>,
    fresh_until: chrono::DateTime<Utc>,
) -> Result<(), CliError> {
    sqlx::query(
        "INSERT INTO memberships (workspace_id, channel_id, slack_user_id, state, checked_at, fresh_until, generation, source)
         VALUES ($1, $2, $3, 'active', $4, $5, 1, 'd0_seed')
         ON CONFLICT (workspace_id, channel_id, slack_user_id) DO UPDATE SET state = 'active',
             checked_at = EXCLUDED.checked_at, fresh_until = EXCLUDED.fresh_until, source = 'd0_seed'",
    )
    .bind(workspace_id)
    .bind(channel_id)
    .bind(slack_user_id)
    .bind(checked_at)
    .bind(fresh_until)
    .execute(&mut **tx)
    .await
    .map_err(|_| CliError::Database)?;
    Ok(())
}

async fn seed_identity_link(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    id: Uuid,
    principal_id: Uuid,
    workspace_id: Uuid,
    slack_user_id: &str,
    verified_at: chrono::DateTime<Utc>,
) -> Result<(), CliError> {
    sqlx::query(
        "INSERT INTO slack_identity_links (id, principal_id, workspace_id, slack_user_id, verified_at)
         VALUES ($1, $2, $3, $4, $5)
         ON CONFLICT (workspace_id, slack_user_id) DO UPDATE SET principal_id = EXCLUDED.principal_id,
             verified_at = EXCLUDED.verified_at",
    )
    .bind(id)
    .bind(principal_id)
    .bind(workspace_id)
    .bind(slack_user_id)
    .bind(verified_at)
    .execute(&mut **tx)
    .await
    .map_err(|_| CliError::Database)?;
    Ok(())
}

async fn seed_external_identity(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    id: Uuid,
    principal_id: Uuid,
    issuer: &str,
    subject: &str,
) -> Result<(), CliError> {
    sqlx::query(
        "INSERT INTO identity_links (id, principal_id, issuer, subject, verified_at)
         VALUES ($1, $2, $3, $4, now())
         ON CONFLICT (issuer, subject) DO UPDATE SET principal_id = EXCLUDED.principal_id,
             verified_at = now()",
    )
    .bind(id)
    .bind(principal_id)
    .bind(issuer)
    .bind(subject)
    .execute(&mut **tx)
    .await
    .map_err(|_| CliError::Database)?;
    Ok(())
}

async fn seed_session(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    id: Uuid,
    principal_id: Uuid,
    token: &str,
    now: chrono::DateTime<Utc>,
) -> Result<(), CliError> {
    let digest = Sha256::digest(token.as_bytes()).to_vec();
    sqlx::query(
        "INSERT INTO sessions (id, principal_id, token_digest, expires_at, revoked_at)
         VALUES ($1, $2, $3, $4, NULL)
         ON CONFLICT (id) DO UPDATE SET principal_id = EXCLUDED.principal_id,
             token_digest = EXCLUDED.token_digest, expires_at = EXCLUDED.expires_at, revoked_at = NULL",
    )
    .bind(id)
    .bind(principal_id)
    .bind(digest)
    .bind(now + ChronoDuration::days(30))
    .execute(&mut **tx)
    .await
    .map_err(|_| CliError::Database)?;
    Ok(())
}

async fn seed_fake_embedding_model(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
) -> Result<(), CliError> {
    sqlx::query(
        "INSERT INTO embedding_models (name, revision, dimensions, is_fake, state)
         VALUES ($1, $2, $3, true, 'ready')
         ON CONFLICT (name, revision) DO UPDATE SET dimensions = EXCLUDED.dimensions,
             is_fake = true, state = 'ready'",
    )
    .bind(FAKE_MODEL_NAME)
    .bind(FAKE_MODEL_REVISION)
    .bind(FAKE_MODEL_DIMENSIONS as i32)
    .execute(&mut **tx)
    .await
    .map_err(|_| CliError::Database)?;
    Ok(())
}

async fn connect_store() -> Result<PgStore, CliError> {
    connect_store_auto().await
}

async fn connect_store_auto() -> Result<PgStore, CliError> {
    let provider = embedding_provider_from_env()?;
    connect_store_with_provider(provider).await
}

fn embedding_provider_from_env() -> Result<Option<Arc<dyn EmbeddingProvider>>, CliError> {
    let (endpoint, token_path) = embedding_config_from_env()?;
    match (endpoint, token_path) {
        (Some(endpoint), Some(token_path)) => {
            let provider =
                HttpEmbeddingProvider::from_token_file(&endpoint, token_path).map_err(|_| {
                    CliError::Config("local embedding provider configuration is invalid")
                })?;
            Ok(Some(Arc::new(provider) as Arc<dyn EmbeddingProvider>))
        }
        (None, None) => Ok(None),
        _ => unreachable!("embedding_config_from_env validates provider configuration"),
    }
}

async fn connect_store_with_provider(
    provider: Option<Arc<dyn EmbeddingProvider>>,
) -> Result<PgStore, CliError> {
    let pool = connect_required_database().await?;
    if production_runtime::active() {
        production_runtime::readiness(&pool).await?;
    }
    let key = cursor_signing_key()?;
    build_store(pool, key, provider)
}

// Only slack-collect uses this entry. Other consumers retain the strict
// single-viewer readiness in connect_store_with_provider.
async fn connect_collector_store() -> Result<PgStore, CliError> {
    let pool = connect_required_database().await?;
    if production_runtime::active() {
        production_runtime::collector_readiness(&pool).await?;
    }
    let key = cursor_signing_key()?;
    build_store(pool, key, None)
}

fn build_store(
    pool: PgPool,
    key: Vec<u8>,
    provider: Option<Arc<dyn EmbeddingProvider>>,
) -> Result<PgStore, CliError> {
    match provider {
        Some(provider) => PgStore::new_with_embedding_provider(pool, key, provider),
        None => PgStore::new(pool, key),
    }
    .map_err(CliError::from)
}

async fn connect_reviewed_restore_store_auto() -> Result<PgStore, CliError> {
    require_d0_mode()?;
    let provider = embedding_provider_from_env()?;
    let url = required_env(REVIEWED_RESTORE_DATABASE_URL_ENV)?;
    let options = PgConnectOptions::from_str(&url)
        .map_err(|_| CliError::Database)?
        .disable_statement_logging();
    validate_reviewed_restore_database_options(&options)?;
    let pool = PgPoolOptions::new()
        .max_connections(8)
        .connect_with(options)
        .await
        .map_err(|_| CliError::Database)?;
    let key = cursor_signing_key()?;
    build_store(pool, key, provider)
}

async fn connect_required_database() -> Result<PgPool, CliError> {
    let url = required_env("DATABASE_URL")?;
    connect(&url, DatabaseRole::Application).await
}

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
enum DatabaseRole {
    MigrationOwner,
    Application,
}

fn validate_database_options(
    options: &PgConnectOptions,
    role: DatabaseRole,
) -> Result<(), CliError> {
    if options.get_socket().is_some()
        || options.get_host() != DATABASE_HOST
        || !matches!(options.get_port(), PG16_PORT | PG17_TDE_PORT)
    {
        return Err(CliError::Config(
            "database endpoint is not an approved D0 cluster",
        ));
    }

    let database = options
        .get_database()
        .ok_or(CliError::Config("database name is required"))?;
    let database_allowed = match options.get_port() {
        PG16_PORT => matches!(database, "slacklogger_dev" | "slacklogger_test"),
        PG17_TDE_PORT => matches!(database, "slacklogger_tde_dev" | "slacklogger_tde_test"),
        _ => false,
    };
    if !database_allowed {
        return Err(CliError::Config(
            "database is not approved for this D0 cluster",
        ));
    }

    let expected_role = match role {
        DatabaseRole::MigrationOwner => OWNER_ROLE,
        DatabaseRole::Application => APP_ROLE,
    };
    if options.get_username() != expected_role {
        return Err(CliError::Config(
            "database role is not approved for this command",
        ));
    }
    Ok(())
}

fn validate_reviewed_restore_database_options(options: &PgConnectOptions) -> Result<(), CliError> {
    if options.get_socket().is_some()
        || options.get_host() != DATABASE_HOST
        || options.get_port() != PG16_PORT
        || options.get_database() != Some(REVIEWED_RESTORE_DATABASE)
        || options.get_username() != APP_ROLE
    {
        return Err(CliError::Config(
            "reviewed restore requires the fixed D0 PG16 app endpoint",
        ));
    }
    Ok(())
}

async fn validate_reviewed_restore_scope(pool: &PgPool) -> Result<(), CliError> {
    let workspace_id = Uuid::parse_str(scenario::SCENARIO_WORKSPACE_ID)
        .map_err(|_| CliError::Runtime("reviewed restore scope is invalid"))?;
    let channel_id = Uuid::parse_str(scenario::SCENARIO_CHANNEL_ID)
        .map_err(|_| CliError::Runtime("reviewed restore scope is invalid"))?;
    let principal_id = Uuid::parse_str(scenario::SCENARIO_PRINCIPAL_ID)
        .map_err(|_| CliError::Runtime("reviewed restore scope is invalid"))?;
    let ready = sqlx::query_scalar::<_, bool>(
        "SELECT current_database() = $1
            AND current_user::text = $2
            AND has_database_privilege(current_user, current_database(), 'CONNECT')
            AND NOT EXISTS (
                SELECT 1 FROM pg_catalog.pg_database d
                CROSS JOIN LATERAL pg_catalog.aclexplode(
                    COALESCE(d.datacl, pg_catalog.acldefault('d', d.datdba))
                ) acl
                WHERE d.datname = current_database()
                  AND acl.grantee = 0 AND acl.privilege_type = 'CONNECT'
            )
            AND EXISTS (
                SELECT 1 FROM principals p
                WHERE p.id = $3 AND p.status = 'enabled'
            )
            AND NOT EXISTS (
                SELECT 1 FROM principals p
                WHERE p.status = 'enabled' AND p.id <> $3
            )
            AND EXISTS (
                SELECT 1 FROM workspaces w
                WHERE w.id = $4 AND w.slack_team_id = $6 AND w.state = 'enabled'
            )
            AND NOT EXISTS (
                SELECT 1 FROM workspaces w
                WHERE w.state = 'enabled' AND w.id <> $4
            )
            AND EXISTS (
                SELECT 1 FROM workspaces w
                JOIN channels c ON c.workspace_id = w.id
                JOIN collection_targets ct
                  ON ct.workspace_id = w.id AND ct.channel_id = c.id
                WHERE w.id = $4 AND c.id = $5
                  AND c.slack_channel_id = $7 AND public.channel_kind_admitted(c.workspace_id, c.kind)
                  AND c.archived = false AND c.collected = true
                  AND ct.approved_scope = 'messages' AND ct.enabled = true
            )
            AND NOT EXISTS (
                SELECT 1 FROM collection_targets ct
                WHERE ct.enabled
                  AND NOT (ct.workspace_id = $4 AND ct.channel_id = $5
                           AND ct.approved_scope = 'messages')
            )
            AND EXISTS (
                SELECT 1 FROM memberships m
                JOIN slack_users su
                  ON su.workspace_id = m.workspace_id
                 AND su.slack_user_id = m.slack_user_id
                JOIN slack_identity_links sil
                  ON sil.workspace_id = m.workspace_id
                 AND sil.slack_user_id = m.slack_user_id
                WHERE m.workspace_id = $4 AND m.channel_id = $5
                  AND m.slack_user_id = $8 AND m.state = 'active'
                  AND m.source = 'd0_seed' AND m.fresh_until > clock_timestamp()
                  AND su.deleted = false AND su.bot_id IS NULL
                  AND sil.principal_id = $3 AND sil.verified_at IS NOT NULL
            )
            AND NOT EXISTS (
                SELECT 1 FROM memberships m
                WHERE m.state = 'active'
                  AND NOT (m.workspace_id = $4 AND m.channel_id = $5
                           AND m.slack_user_id = $8 AND m.source = 'd0_seed'
                           AND m.fresh_until > clock_timestamp())
            )
            AND NOT EXISTS (
                SELECT 1 FROM sessions s
                WHERE s.revoked_at IS NULL
                  AND (s.principal_id <> $3 OR s.expires_at <= clock_timestamp())
            )
            AND (SELECT count(*) FROM sessions s WHERE s.revoked_at IS NULL) = 1
            AND NOT EXISTS (
                SELECT 1 FROM pg_catalog.pg_stat_activity a
                WHERE a.datname = current_database() AND a.pid <> pg_backend_pid()
            )
            AND NOT EXISTS (
                SELECT 1 FROM channel_grants g WHERE g.expires_at > clock_timestamp()
            )
            AND (SELECT count(*) FROM slack_identity_links sil
                 WHERE sil.principal_id = $3) = 1
            AND EXISTS (
                SELECT 1 FROM slack_identity_links sil
                WHERE sil.principal_id = $3 AND sil.workspace_id = $4
                  AND sil.slack_user_id = $8 AND sil.verified_at IS NOT NULL
            )
            AND NOT EXISTS (
                SELECT 1 FROM messages m
                WHERE m.workspace_id = $4 AND m.channel_id = $5
                  AND (m.source_team_id <> $6 OR m.source_channel_id <> $7)
            )
            AND EXISTS (
                SELECT 1 FROM files f
                JOIN message_files mf ON mf.file_id = f.id
                JOIN messages m ON m.id = mf.message_id
                WHERE f.workspace_id = $4 AND f.state = 'ready'
                  AND f.object_ref IS NOT NULL AND f.crypto_format = 'age-v1'
                  AND f.key_version = 'd0-age-x25519-v1'
                  AND m.workspace_id = $4 AND m.channel_id = $5
                  AND m.source_team_id = $6 AND m.source_channel_id = $7
                  AND m.state = 'visible'
                  AND NOT EXISTS (
                      SELECT 1 FROM deletion_tombstones t
                      WHERE t.workspace_id = m.workspace_id
                        AND t.channel_id = m.channel_id AND t.source_ts = m.source_ts
                  )
                  AND NOT EXISTS (
                      SELECT 1 FROM file_object_retirements r
                      WHERE r.file_id = f.id AND r.object_ref = f.object_ref
                  )
                  AND NOT EXISTS (
                      SELECT 1 FROM file_object_uuid_registry r
                      WHERE r.workspace_id = f.workspace_id AND r.object_ref = f.object_ref
                  )
                  AND EXISTS (
                      SELECT 1 FROM file_object_uuid_allocations a
                      WHERE a.workspace_id = f.workspace_id
                        AND a.object_ref = f.object_ref AND a.owner_file_id = f.id
                  )
            )
            AND NOT EXISTS (
                SELECT 1 FROM files f
                WHERE f.state = 'ready'
                  AND (f.workspace_id <> $4 OR f.object_ref IS NULL
                       OR f.crypto_format <> 'age-v1'
                       OR f.key_version <> 'd0-age-x25519-v1'
                       OR NOT EXISTS (
                           SELECT 1 FROM message_files mf
                           JOIN messages m ON m.id = mf.message_id
                           WHERE mf.file_id = f.id AND m.workspace_id = $4
                             AND m.channel_id = $5 AND m.source_team_id = $6
                             AND m.source_channel_id = $7 AND m.state = 'visible'
                             AND NOT EXISTS (
                                 SELECT 1 FROM deletion_tombstones t
                                 WHERE t.workspace_id = m.workspace_id
                                   AND t.channel_id = m.channel_id
                                   AND t.source_ts = m.source_ts
                             )
                       )
                       OR NOT EXISTS (
                           SELECT 1 FROM file_object_uuid_allocations a
                           WHERE a.workspace_id = f.workspace_id
                             AND a.object_ref = f.object_ref AND a.owner_file_id = f.id
                       )
                       OR EXISTS (
                           SELECT 1 FROM file_object_retirements r
                           WHERE r.file_id = f.id AND r.object_ref = f.object_ref
                       )
                       OR EXISTS (
                           SELECT 1 FROM file_object_uuid_registry r
                           WHERE r.workspace_id = f.workspace_id
                             AND r.object_ref = f.object_ref
                       ))
            )
            AND NOT EXISTS (SELECT 1 FROM embeddings WHERE state = 'ready')
            AND NOT EXISTS (SELECT 1 FROM embedding_models WHERE state <> 'disabled')
            AND NOT EXISTS (
                SELECT 1 FROM jobs WHERE state IN ('queued', 'running', 'retry_wait')
            )",
    )
    .bind(REVIEWED_RESTORE_DATABASE)
    .bind(APP_ROLE)
    .bind(principal_id)
    .bind(workspace_id)
    .bind(channel_id)
    .bind(scenario::SCENARIO_SLACK_TEAM_ID)
    .bind(scenario::SCENARIO_SLACK_CHANNEL_ID)
    .bind(scenario::SCENARIO_SLACK_USER_ID)
    .fetch_one(pool)
    .await
    .map_err(|_| CliError::Database)?;
    if !ready {
        return Err(CliError::Config(
            "review-synthetic fixed D0 scope and session state is not ready",
        ));
    }
    Ok(())
}

async fn connect(url: &str, role: DatabaseRole) -> Result<PgPool, CliError> {
    let options = PgConnectOptions::from_str(url)
        .map_err(|_| CliError::Database)?
        .disable_statement_logging();
    if production_runtime::active() {
        production_runtime::validate_connection(&options, role)?;
    } else {
        validate_database_options(&options, role)?;
    }
    PgPoolOptions::new()
        .max_connections(8)
        .connect_with(options)
        .await
        .map_err(|_| CliError::Database)
}

fn required_env(name: &'static str) -> Result<String, CliError> {
    env::var(name).map_err(|_| CliError::Config(name))
}

fn cursor_signing_key() -> Result<Vec<u8>, CliError> {
    let value = required_env("CURSOR_SIGNING_KEY")?;
    decode_hex_key(&value)
}

fn decode_hex_key(value: &str) -> Result<Vec<u8>, CliError> {
    if value.len() != 64 || !value.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(CliError::Config(
            "CURSOR_SIGNING_KEY must be 64 hex characters",
        ));
    }
    let mut bytes = Vec::with_capacity(32);
    let (pairs, remainder) = value.as_bytes().as_chunks::<2>();
    debug_assert!(remainder.is_empty());
    for pair in pairs {
        let high = hex_value(pair[0]).ok_or(CliError::Config("invalid CURSOR_SIGNING_KEY"))?;
        let low = hex_value(pair[1]).ok_or(CliError::Config("invalid CURSOR_SIGNING_KEY"))?;
        bytes.push((high << 4) | low);
    }
    Ok(bytes)
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn prepare_token_dir(path: &Path) -> Result<PathBuf, CliError> {
    if path.as_os_str().is_empty() || !path.is_absolute() {
        return Err(CliError::Config(
            "SLACKLOGGER_TOKEN_DIR must be an absolute off-repository path",
        ));
    }
    let cwd = fs::canonicalize(env::current_dir().map_err(|_| CliError::Filesystem)?)
        .map_err(|_| CliError::Filesystem)?;
    let candidate = canonical_candidate(path)?;
    if candidate == Path::new("/") {
        return Err(CliError::Config("SLACKLOGGER_TOKEN_DIR is too broad"));
    }
    if candidate.starts_with(cwd) {
        return Err(CliError::Config(
            "SLACKLOGGER_TOKEN_DIR must be outside the repository",
        ));
    }
    fs::create_dir_all(path).map_err(|_| CliError::Filesystem)?;
    let metadata = fs::symlink_metadata(path).map_err(|_| CliError::Filesystem)?;
    if !metadata.is_dir() || metadata.file_type().is_symlink() {
        return Err(CliError::Filesystem);
    }
    fs::set_permissions(path, fs::Permissions::from_mode(0o700))
        .map_err(|_| CliError::Filesystem)?;
    Ok(path.to_path_buf())
}

fn canonical_candidate(path: &Path) -> Result<PathBuf, CliError> {
    let mut ancestor = path.to_path_buf();
    let mut missing = Vec::new();
    loop {
        if ancestor.exists() {
            let mut candidate = fs::canonicalize(&ancestor).map_err(|_| CliError::Filesystem)?;
            for component in missing.iter().rev() {
                candidate.push(component);
            }
            return Ok(candidate);
        }
        let component = ancestor
            .file_name()
            .map(|name| PathBuf::from(name.to_owned()))
            .ok_or(CliError::Filesystem)?;
        missing.push(component);
        if !ancestor.pop() {
            return Err(CliError::Filesystem);
        }
    }
}

fn read_or_create_token(path: &Path) -> Result<String, CliError> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => {
            if metadata.file_type().is_symlink() || !metadata.is_file() {
                return Err(CliError::Filesystem);
            }
            fs::set_permissions(path, fs::Permissions::from_mode(0o600))
                .map_err(|_| CliError::Filesystem)?;
            let mut token = String::new();
            File::open(path)
                .map_err(|_| CliError::Filesystem)?
                .read_to_string(&mut token)
                .map_err(|_| CliError::Filesystem)?;
            validate_token(&token)
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            let token = generate_token();
            let mut file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(path)
                .map_err(|_| CliError::Filesystem)?;
            file.write_all(token.as_bytes())
                .map_err(|_| CliError::Filesystem)?;
            file.sync_all().map_err(|_| CliError::Filesystem)?;
            fs::set_permissions(path, fs::Permissions::from_mode(0o600))
                .map_err(|_| CliError::Filesystem)?;
            Ok(token)
        }
        Err(_) => Err(CliError::Filesystem),
    }
}

fn generate_token() -> String {
    let token = format!("slk_{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
    debug_assert_eq!(token.len(), TOKEN_BYTES);
    token
}

fn validate_token(token: &str) -> Result<String, CliError> {
    if token.len() != TOKEN_BYTES
        || token.is_empty()
        || token.chars().any(char::is_whitespace)
        || !token.is_ascii()
    {
        return Err(CliError::Filesystem);
    }
    Ok(token.to_owned())
}

fn parse_uuid(value: &str) -> Result<Uuid, CliError> {
    Uuid::parse_str(value).map_err(|_| CliError::Runtime("invalid D0 identifier"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use std::os::unix::fs::{PermissionsExt, symlink};
    use std::path::Path;

    #[test]
    fn cursor_key_requires_exactly_32_bytes_of_hex() {
        let key = decode_hex_key(&"ab".repeat(32)).unwrap();
        assert_eq!(key.len(), 32);
        assert!(decode_hex_key(&"ab".repeat(31)).is_err());
        assert!(decode_hex_key(&format!("{}ag", "ab".repeat(31))).is_err());
    }

    #[test]
    fn generated_session_token_is_opaque_and_validated() {
        let token = generate_token();
        assert_eq!(token.len(), TOKEN_BYTES);
        assert!(validate_token(&token).is_ok());
        assert!(validate_token("short").is_err());
        assert!(validate_token(&format!("{}\n", token)).is_err());
    }

    #[test]
    fn provider_mode_accepts_only_explicit_fake_or_local_real_values() {
        assert_eq!(ProviderMode::from_str("fake").unwrap(), ProviderMode::Fake);
        assert_eq!(ProviderMode::from_str("real").unwrap(), ProviderMode::Real);
        assert_eq!(ProviderMode::from_str("local").unwrap(), ProviderMode::Real);
        assert!(ProviderMode::from_str("http").is_err());
    }

    #[test]
    fn d0_synthetic_retention_cli_requires_all_explicit_scope_and_policy_inputs() {
        assert!(Cli::try_parse_from(["slacklogger", "apply-d0-synthetic-retention"]).is_err());

        let cli = Cli::try_parse_from([
            "slacklogger",
            "apply-d0-synthetic-retention",
            "--as-of",
            "2027-01-01T00:00:00Z",
            "--message-retention-seconds",
            "86400",
            "--raw-retention-seconds",
            "86400",
            "--revision-retention-seconds",
            "86400",
        ])
        .unwrap();
        assert!(matches!(
            cli.command,
            Command::ApplyD0SyntheticRetention { .. }
        ));
        assert!(
            Cli::try_parse_from([
                "slacklogger",
                "apply-d0-synthetic-retention",
                "--as-of",
                "2027-01-01T00:00:00Z",
                "--message-retention-seconds",
                "86400",
                "--raw-retention-seconds",
                "86400",
                "--revision-retention-seconds",
                "86400",
                "--workspace-id",
                "11111111-1111-4111-8111-111111111111",
            ])
            .is_err()
        );
    }

    #[test]
    fn d0_retention_rejects_bad_times_negative_or_overflowing_durations_and_independent_ttls() {
        assert!(parse_d0_retention_policy("not-a-timestamp", "60", "60", "60").is_err());
        assert!(parse_d0_retention_policy("1969-12-31T23:59:59Z", "0", "0", "0").is_err());
        assert!(parse_d0_retention_policy("2026-09-27T00:00:00Z", "-1", "-1", "-1").is_err());
        assert!(
            parse_d0_retention_policy(
                "2026-09-27T00:00:00Z",
                "9223372036854775808",
                "9223372036854775808",
                "9223372036854775808"
            )
            .is_err()
        );
        assert!(
            parse_d0_retention_policy(
                "2026-09-27T00:00:00Z",
                "9223372036854775807",
                "9223372036854775807",
                "9223372036854775807"
            )
            .is_err()
        );
        assert!(parse_d0_retention_policy("2026-09-27T00:00:00Z", "60", "30", "60").is_err());
        assert!(parse_d0_retention_policy("2026-09-27T00:00:00Z", "60", "60", "30").is_err());
        assert!(parse_d0_retention_policy("2026-09-27T00:00:00Z", "60", "60", "60").is_ok());
    }

    #[test]
    fn d0_mode_validator_rejects_missing_or_non_d0_modes() {
        assert!(validate_d0_mode(Some("d0")).is_ok());
        assert!(validate_d0_mode(None).is_err());
        assert!(validate_d0_mode(Some("production")).is_err());
    }

    #[test]
    fn d0_scenario_cli_has_only_fixed_stages_and_rejects_scope_overrides() {
        for stage in ["new", "edit", "resend", "reverse", "delete"] {
            let cli = Cli::try_parse_from(["slacklogger", "d0-scenario", stage]).unwrap();
            assert!(matches!(
                cli.command,
                Command::D0Scenario { stage: parsed } if parsed.label() == stage
            ));
        }
        assert!(
            Cli::try_parse_from([
                "slacklogger",
                "d0-scenario",
                "new",
                "--workspace-id",
                "11111111-1111-4111-8111-111111111111",
            ])
            .is_err()
        );
        assert!(
            Cli::try_parse_from([
                "slacklogger",
                "d0-scenario",
                "new",
                "--source-id",
                "1700000900.000001",
            ])
            .is_err()
        );
        assert!(
            Cli::try_parse_from([
                "slacklogger",
                "d0-scenario",
                "new",
                "--channel-id",
                "22222222-2222-4222-8222-222222222222",
            ])
            .is_err()
        );
        assert!(
            Cli::try_parse_from([
                "slacklogger",
                "d0-scenario",
                "new",
                "--input",
                "tests/fixtures/slack/core_fixture.json",
            ])
            .is_err()
        );
        assert!(validate_d0_mode(Some("production")).is_err());
    }

    #[test]
    fn database_allowlist_uses_effective_endpoint_database_and_role() {
        let approved = [
            (
                "postgres://slacklogger_owner@127.0.0.1:55432/slacklogger_dev",
                DatabaseRole::MigrationOwner,
            ),
            (
                "postgres://slacklogger_app@127.0.0.1:55432/slacklogger_test",
                DatabaseRole::Application,
            ),
            (
                "postgres://slacklogger_owner@127.0.0.1:55433/slacklogger_tde_dev",
                DatabaseRole::MigrationOwner,
            ),
            (
                "postgres://slacklogger_app@127.0.0.1:55433/slacklogger_tde_test",
                DatabaseRole::Application,
            ),
        ];
        for (url, role) in approved {
            let options = PgConnectOptions::from_str(url).unwrap();
            assert!(validate_database_options(&options, role).is_ok(), "{url}");
        }

        let rejected = [
            (
                "postgres://slacklogger_app@localhost:55432/slacklogger_dev",
                DatabaseRole::Application,
            ),
            (
                "postgres://slacklogger_app@127.0.0.2:55432/slacklogger_dev",
                DatabaseRole::Application,
            ),
            (
                "postgres://slacklogger_app@[::1]:55432/slacklogger_dev",
                DatabaseRole::Application,
            ),
            (
                "postgres://slacklogger_app@127.0.0.1:5432/slacklogger_dev",
                DatabaseRole::Application,
            ),
            (
                "postgres://slacklogger_app@127.0.0.1:55433/slacklogger_dev",
                DatabaseRole::Application,
            ),
            (
                "postgres://slacklogger_app@127.0.0.1:55432/slacklogger_tde_dev",
                DatabaseRole::Application,
            ),
            (
                "postgres://slacklogger_owner@127.0.0.1:55432/slacklogger_dev",
                DatabaseRole::Application,
            ),
            (
                "postgres://slacklogger_app@127.0.0.1:55432/slacklogger_dev",
                DatabaseRole::MigrationOwner,
            ),
            (
                "postgres://slacklogger_app@127.0.0.1:55432/slacklogger_restore_test",
                DatabaseRole::Application,
            ),
            (
                "postgres://slacklogger_app@127.0.0.1:55432/slacklogger_dev?host=127.0.0.2",
                DatabaseRole::Application,
            ),
            (
                "postgres://slacklogger_app@127.0.0.1:55432/slacklogger_dev?port=5432",
                DatabaseRole::Application,
            ),
            (
                "postgres://slacklogger_app@127.0.0.1:55432/slacklogger_dev?dbname=slacklogger_tde_dev",
                DatabaseRole::Application,
            ),
            (
                "postgres://slacklogger_app@127.0.0.1:55432/slacklogger_dev?user=slacklogger_owner",
                DatabaseRole::Application,
            ),
        ];
        for (url, role) in rejected {
            let options = PgConnectOptions::from_str(url).unwrap();
            assert!(validate_database_options(&options, role).is_err(), "{url}");
        }

        let socket_options = PgConnectOptions::from_str(
            "postgres://slacklogger_app@127.0.0.1:55432/slacklogger_dev?host=%2Ftmp",
        )
        .unwrap();
        assert!(validate_database_options(&socket_options, DatabaseRole::Application).is_err());
    }

    #[tokio::test]
    async fn serve_rejects_zero_port_before_database_connection() {
        assert!(matches!(
            serve(0, false, false).await,
            Err(CliError::Usage("serve port must be nonzero"))
        ));
    }

    #[test]
    fn serve_dev_ui_is_explicitly_opt_in() {
        let default = Cli::try_parse_from(["slacklogger", "serve"]).unwrap();
        assert!(matches!(
            default.command,
            Command::Serve {
                port: SERVE_PORT,
                dev_ui: false,
                d0_reviewed_restore: false,
            }
        ));

        let enabled = Cli::try_parse_from(["slacklogger", "serve", "--dev-ui"]).unwrap();
        assert!(matches!(
            enabled.command,
            Command::Serve {
                port: SERVE_PORT,
                dev_ui: true,
                d0_reviewed_restore: false,
            }
        ));
    }

    #[test]
    fn reviewed_restore_is_an_explicit_serve_only_opt_in() {
        let enabled =
            Cli::try_parse_from(["slacklogger", "serve", "--d0-reviewed-restore"]).unwrap();
        assert!(matches!(
            enabled.command,
            Command::Serve {
                port: SERVE_PORT,
                d0_reviewed_restore: true,
                ..
            }
        ));
        assert!(
            Cli::try_parse_from(["slacklogger", "d0-scenario", "new", "--d0-reviewed-restore",])
                .is_err()
        );
        assert!(
            Cli::try_parse_from(["slacklogger", "ingest-fixture", "--d0-reviewed-restore",])
                .is_err()
        );
    }

    #[test]
    fn reviewed_restore_database_guard_is_strict_and_does_not_expand_normal_allowlist() {
        let reviewed = PgConnectOptions::from_str(
            "postgres://slacklogger_app@127.0.0.1:55432/slacklogger_restore_test",
        )
        .unwrap();
        assert!(validate_reviewed_restore_database_options(&reviewed).is_ok());
        assert!(
            validate_database_options(&reviewed, DatabaseRole::Application).is_err(),
            "normal connections must continue to reject the restore database"
        );

        for url in [
            "postgres://slacklogger_app@localhost:55432/slacklogger_restore_test",
            "postgres://slacklogger_app@127.0.0.2:55432/slacklogger_restore_test",
            "postgres://slacklogger_app@[::1]:55432/slacklogger_restore_test",
            "postgres://slacklogger_app@127.0.0.1:55433/slacklogger_restore_test",
            "postgres://slacklogger_owner@127.0.0.1:55432/slacklogger_restore_test",
            "postgres://slacklogger_app@127.0.0.1:55432/slacklogger_dev",
            "postgres://slacklogger_app@127.0.0.1:55432/slacklogger_restore_test?host=127.0.0.2",
            "postgres://slacklogger_app@127.0.0.1:55432/slacklogger_restore_test?port=55433",
            "postgres://slacklogger_app@127.0.0.1:55432/slacklogger_restore_test?dbname=slacklogger_dev",
            "postgres://slacklogger_app@127.0.0.1:55432/slacklogger_restore_test?user=slacklogger_owner",
        ] {
            let options = PgConnectOptions::from_str(url).unwrap();
            assert!(
                validate_reviewed_restore_database_options(&options).is_err(),
                "the reviewed restore lane must reject non-exact target options"
            );
        }
        let socket_options = PgConnectOptions::from_str(
            "postgres://slacklogger_app@127.0.0.1:55432/slacklogger_restore_test?host=%2Ftmp",
        )
        .unwrap();
        assert!(validate_reviewed_restore_database_options(&socket_options).is_err());
    }

    #[test]
    fn slack_import_options_are_rejected_before_secret_or_database_access() {
        assert!(validate_slack_import_options(999, 1_000, 1, 1, 1, 10).is_ok());
        assert!(validate_slack_import_options(1_000, 100, 1, 1, 1, 0).is_err());
        assert!(validate_slack_import_options(100, 1_001, 1, 1, 1, 0).is_err());
        assert!(validate_slack_import_options(100, 100, 0, 1, 1, 0).is_err());
        assert!(validate_slack_import_options(100, 100, 1, 1, 0, 0).is_err());
        assert!(validate_slack_import_options(100, 100, 1, 1, 1, 11).is_err());
    }

    #[test]
    fn slack_collect_cli_defaults_to_sixty_seconds_and_ten_minute_overlap() {
        let cli = Cli::try_parse_from([
            "slacklogger",
            "slack-collect",
            "--team-id",
            "T_SYN_A",
            "--archive-workspace-id",
            "11111111-1111-4111-8111-111111111111",
            "--archive-channel-id",
            "22222222-2222-4222-8222-222222222222",
        ])
        .unwrap();
        assert!(matches!(
            cli.command,
            Command::SlackCollect {
                interval_seconds: 60,
                overlap_seconds: 600,
                once: false,
                max_cycles: None,
                retry_blocked: false,
                oldest: None,
                d0_synthetic_slack_base_url: None,
                ..
            }
        ));
        assert!(collector_runtime::build_collector_config(300, 600).is_ok());
    }

    #[test]
    fn slack_collect_public_cli_accepts_repeated_reissue_targets_only_as_uuids() {
        let base = [
            "slacklogger",
            "slack-collect-public",
            "--plan",
            "/private/plan.json",
            "--plan-sha256",
            "aa",
            "--windows",
            "/private/windows.json",
            "--windows-sha256",
            "bb",
        ];
        let mut args = base.to_vec();
        args.extend([
            "--reissue-blocked-observation",
            "11111111-1111-4111-8111-111111111111",
            "--reissue-blocked-observation",
            "22222222-2222-4222-8222-222222222222",
        ]);
        let cli = Cli::try_parse_from(args).unwrap();
        let Command::SlackCollectPublic {
            reissue_blocked_observation,
            retry_blocked,
            ..
        } = cli.command
        else {
            panic!("slack-collect-public expected");
        };
        assert_eq!(reissue_blocked_observation.len(), 2);
        assert!(!retry_blocked);
        let cli = Cli::try_parse_from(base).unwrap();
        let Command::SlackCollectPublic {
            reissue_blocked_observation,
            ..
        } = cli.command
        else {
            panic!("slack-collect-public expected");
        };
        assert!(reissue_blocked_observation.is_empty());
        let mut bad = base.to_vec();
        bad.extend(["--reissue-blocked-observation", "not-a-uuid"]);
        assert!(Cli::try_parse_from(bad).is_err());
    }

    #[test]
    fn slack_collect_cli_remains_on_the_preapproved_channel_and_has_bounded_test_seams() {
        let cli = Cli::try_parse_from([
            "slacklogger",
            "slack-collect",
            "--team-id",
            "T_SYN_A",
            "--archive-workspace-id",
            "11111111-1111-4111-8111-111111111111",
            "--archive-channel-id",
            "22222222-2222-4222-8222-222222222222",
            "--oldest",
            "1700000000.000001",
            "--interval-seconds",
            "60",
            "--overlap-seconds",
            "30",
            "--once",
        ])
        .unwrap();
        assert!(matches!(
            cli.command,
            Command::SlackCollect {
                oldest: Some(oldest),
                interval_seconds: 60,
                overlap_seconds: 30,
                once: true,
                ..
            } if oldest == "1700000000.000001"
        ));
        assert!(collector_runtime::validate_cycle_bounds(true, Some(2)).is_err());
        assert!(collector_runtime::validate_cycle_bounds(false, Some(0)).is_err());

        let token_argument = Cli::try_parse_from([
            "slacklogger",
            "slack-collect",
            "--team-id",
            "T_SYN_A",
            "--archive-workspace-id",
            "11111111-1111-4111-8111-111111111111",
            "--archive-channel-id",
            "22222222-2222-4222-8222-222222222222",
            "--token",
            "synthetic-only",
        ]);
        assert!(token_argument.is_err());
        let channel_override = Cli::try_parse_from([
            "slacklogger",
            "slack-collect",
            "--team-id",
            "T_SYN_A",
            "--archive-workspace-id",
            "11111111-1111-4111-8111-111111111111",
            "--archive-channel-id",
            "22222222-2222-4222-8222-222222222222",
            "--source-channel-id",
            "C_UNAPPROVED",
        ]);
        assert!(channel_override.is_err());
    }

    #[test]
    fn checkpoint_states_allow_active_restart_and_terminal_unavailable_without_cursor() {
        assert_eq!(
            checkpoint_state_from_row("active", Some("cursor-1")),
            Ok(CheckpointState::Active)
        );
        assert_eq!(
            checkpoint_state_from_row("active", None),
            Ok(CheckpointState::Active)
        );
        assert_eq!(
            checkpoint_state_from_row("complete", None),
            Ok(CheckpointState::Complete)
        );
        assert_eq!(
            checkpoint_state_from_row("unavailable", None),
            Ok(CheckpointState::Unavailable)
        );
        assert!(checkpoint_state_from_row("complete", Some("cursor-1")).is_err());
        assert!(checkpoint_state_from_row("unavailable", Some("cursor-1")).is_err());
        assert!(checkpoint_state_from_row("other", None).is_err());
    }

    #[test]
    fn slack_import_target_requires_exact_enabled_public_mapping() {
        let mut target = SlackImportTarget {
            slack_team_id: "T_EXPECTED".to_owned(),
            slack_channel_id: APPROVED_CHANNEL_ID.to_owned(),
            workspace_state: "enabled".to_owned(),
            channel_kind: "public".to_owned(),
            kind_admitted: true,
            channel_archived: false,
            channel_collected: true,
            target_enabled: true,
            approved_scope: "messages".to_owned(),
        };
        assert!(validate_slack_import_target(&target, "T_EXPECTED").is_ok());
        target.slack_channel_id = "C_OTHER".to_owned();
        assert!(validate_slack_import_target(&target, "T_EXPECTED").is_err());
        target.slack_channel_id = APPROVED_CHANNEL_ID.to_owned();
        target.target_enabled = false;
        assert!(validate_slack_import_target(&target, "T_EXPECTED").is_err());
    }

    #[test]
    fn collection_target_accepts_a_private_row_only_when_kind_and_policy_match() {
        let private = |kind: &str, admitted: bool| SlackImportTarget {
            slack_team_id: "T_SYN_A".to_owned(),
            slack_channel_id: "C_SYN_A".to_owned(),
            workspace_state: "enabled".to_owned(),
            channel_kind: kind.to_owned(),
            kind_admitted: admitted,
            channel_archived: false,
            channel_collected: true,
            target_enabled: true,
            approved_scope: "messages".to_owned(),
        };
        // Approved as private, row is private, and the workspace policy admits it.
        assert!(
            validate_slack_target_channel(
                &private("private", true),
                "T_SYN_A",
                "C_SYN_A",
                PublicChannelKind::Private
            )
            .is_ok()
        );
        // Policy switched off: the row is demoted to unknown, and the kind is not admitted.
        assert!(
            validate_slack_target_channel(
                &private("unknown", false),
                "T_SYN_A",
                "C_SYN_A",
                PublicChannelKind::Private
            )
            .is_err()
        );
        // A private row is never accepted under a public approval.
        assert!(
            validate_slack_target_channel(
                &private("private", true),
                "T_SYN_A",
                "C_SYN_A",
                PublicChannelKind::Public
            )
            .is_err()
        );
        // A public row is never accepted under a private approval.
        assert!(
            validate_slack_target_channel(
                &private("public", true),
                "T_SYN_A",
                "C_SYN_A",
                PublicChannelKind::Private
            )
            .is_err()
        );
        // Even a matching kind is refused when the admission predicate is false.
        assert!(
            validate_slack_target_channel(
                &private("private", false),
                "T_SYN_A",
                "C_SYN_A",
                PublicChannelKind::Private
            )
            .is_err()
        );
        // The import path (APPROVED channel, public) never accepts a private row.
        assert!(validate_slack_import_target(&private("private", true), "T_SYN_A").is_err());
    }

    #[test]
    fn synthetic_collector_mapping_does_not_expand_live_import_allowlist() {
        let mut target = SlackImportTarget {
            slack_team_id: "T_SYN_A".to_owned(),
            slack_channel_id: "C_SYN_A".to_owned(),
            workspace_state: "enabled".to_owned(),
            channel_kind: "public".to_owned(),
            kind_admitted: true,
            channel_archived: false,
            channel_collected: true,
            target_enabled: true,
            approved_scope: "messages".to_owned(),
        };
        assert!(validate_slack_import_target(&target, "T_SYN_A").is_err());
        assert!(
            validate_slack_target_channel(&target, "T_SYN_A", "C_SYN_A", PublicChannelKind::Public)
                .is_ok()
        );
        target.slack_team_id = "T_SYN_B".to_owned();
        assert!(
            validate_slack_target_channel(&target, "T_SYN_A", "C_SYN_A", PublicChannelKind::Public)
                .is_err()
        );
        let approved = SlackApiConfig::approved("T_SYN_A").unwrap();
        assert_eq!(approved.allowed_channel_id, APPROVED_CHANNEL_ID);
        assert_eq!(
            approved.workspace_slug,
            archive_sources::APPROVED_WORKSPACE_SLUG
        );
    }

    #[test]
    fn unresolved_attachments_never_become_complete_coverage() {
        let page = ImportReport {
            source_file_sha256: "a".repeat(64),
            parser_revision: "synthetic-v3".to_owned(),
            provenance: ImportProvenance::new(
                "synthetic:unresolved",
                "2026-10-02T00:00:00Z",
                SourceKind::Import,
            )
            .unwrap(),
            event_ids: vec!["event-1".to_owned()],
            held_by_reason: BTreeMap::new(),
            coverage: archive_sources::ImportCoverage {
                records_seen: 1,
                events_emitted: 1,
                records_with_unresolved_attachments: 1,
                attachments_unresolved: 2,
                // Even an inconsistent producer's flag must not produce a
                // reassuring complete label in the CLI summary.
                complete: true,
                ..archive_sources::ImportCoverage::default()
            },
            held_shapes: Vec::new(),
        };
        let report = archive_sources::ImportRunReport {
            pages_committed: 1,
            page_reports: vec![page],
            last_checkpoint: None,
            cursor_recoveries: 0,
            enumeration_complete: true,
            source_limited: false,
            store_uncertain: 0,
        };
        let summary = summarize_page_reports(&report.page_reports);
        assert_eq!(summary.records_held, 0);
        assert_eq!(summary.records_with_unresolved_attachments, 1);
        assert_eq!(summary.attachments_unresolved, 2);
        assert!(summary.partial);
        let output = format_source_report("synthetic", &report);
        assert!(output.contains("this_run_page_coverage=partial"));
        assert!(output.contains("this_run_records_with_unresolved_attachments=1"));
        assert!(output.contains("this_run_attachments_unresolved=2"));
    }

    #[test]
    fn held_page_reports_cannot_become_complete_coverage() {
        let complete = ImportReport {
            source_file_sha256: "a".repeat(64),
            parser_revision: "test".to_owned(),
            provenance: ImportProvenance::new(
                "slack:test",
                "2026-09-22T00:00:00Z",
                SourceKind::History,
            )
            .unwrap(),
            event_ids: vec!["event-1".to_owned()],
            held_by_reason: BTreeMap::new(),
            coverage: archive_sources::ImportCoverage {
                records_seen: 1,
                events_emitted: 1,
                complete: true,
                ..archive_sources::ImportCoverage::default()
            },
            held_shapes: Vec::new(),
        };
        let held = ImportReport {
            source_file_sha256: "b".repeat(64),
            parser_revision: "test".to_owned(),
            provenance: ImportProvenance::new(
                "slack:test",
                "2026-09-22T00:00:00Z",
                SourceKind::History,
            )
            .unwrap(),
            event_ids: Vec::new(),
            held_by_reason: BTreeMap::new(),
            coverage: archive_sources::ImportCoverage {
                records_seen: 1,
                records_held: 1,
                complete: false,
                ..archive_sources::ImportCoverage::default()
            },
            held_shapes: Vec::new(),
        };
        let summary = summarize_page_reports(&[complete, held]);
        assert_eq!(summary.pages, 2);
        assert_eq!(summary.records_seen, 2);
        assert_eq!(summary.records_held, 1);
        assert!(summary.partial);
        assert_eq!(
            coverage_status(true, 2, summary.records_held, summary.partial, 0),
            CoverageStatus::Partial
        );
        assert_eq!(
            coverage_status(true, 0, 0, false, 0),
            CoverageStatus::Unknown
        );
    }

    #[test]
    fn slack_cli_has_no_secret_argument_and_token_file_is_bounded_and_owner_only() {
        let cli = Cli::try_parse_from([
            "slacklogger",
            "slack-probe",
            "--team-id",
            "T_EXPECTED",
            "--token",
            "secret",
        ]);
        assert!(cli.is_err());

        let root = slack_repository_root();
        assert!(matches!(
            validate_secure_token_path(Path::new("relative-token"), &root),
            Err(CliError::Config(
                "Slack token file must be an absolute path"
            ))
        ));
        let repository_file = Path::new(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml");
        assert!(matches!(
            validate_secure_token_path(&repository_file, &root),
            Err(CliError::Config(
                "Slack token file must be outside the repository"
            ))
        ));

        let directory = std::env::temp_dir().join(format!("slacklogger-token-{}", Uuid::new_v4()));
        fs::create_dir(&directory).unwrap();
        fs::set_permissions(&directory, fs::Permissions::from_mode(0o700)).unwrap();
        let token_path = directory.join("token");
        let target_path = directory.join("target");
        let token = generate_token();
        fs::write(&token_path, format!("{token}\n")).unwrap();
        fs::set_permissions(&token_path, fs::Permissions::from_mode(0o600)).unwrap();
        assert!(read_slack_token_file(&token_path).is_ok());

        fs::set_permissions(&token_path, fs::Permissions::from_mode(0o640)).unwrap();
        assert!(matches!(
            read_slack_token_file(&token_path),
            Err(CliError::Filesystem)
        ));
        fs::set_permissions(&token_path, fs::Permissions::from_mode(0o600)).unwrap();

        fs::write(&target_path, token.as_bytes()).unwrap();
        fs::set_permissions(&target_path, fs::Permissions::from_mode(0o600)).unwrap();
        let symlink_path = directory.join("symlink-token");
        symlink(&target_path, &symlink_path).unwrap();
        assert!(matches!(
            read_slack_token_file(&symlink_path),
            Err(CliError::Filesystem)
        ));

        fs::write(
            &token_path,
            vec![b'a'; usize::try_from(SLACK_TOKEN_FILE_MAX_BYTES).unwrap() + 1],
        )
        .unwrap();
        assert!(matches!(
            read_slack_token_file(&token_path),
            Err(CliError::Filesystem)
        ));
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn token_file_check_does_not_need_the_build_directory() {
        let base = std::env::temp_dir().join(format!("slacklogger-root-{}", Uuid::new_v4()));
        let secrets = base.join("secrets");
        fs::create_dir_all(&secrets).unwrap();
        fs::set_permissions(&secrets, fs::Permissions::from_mode(0o700)).unwrap();
        let token_path = secrets.join("token");
        let token = generate_token();
        fs::write(&token_path, format!("{token}\n")).unwrap();
        fs::set_permissions(&token_path, fs::Permissions::from_mode(0o600)).unwrap();

        // The build directory is gone: the root is the unresolved path and
        // the token outside it is read.
        let gone = base.join("verification-gone/apps/slacklogger");
        let root = repository_root_of(&gone);
        assert_eq!(root, base.join("verification-gone"));
        assert!(!root.exists());
        assert!(read_slack_token_file_outside(&token_path, &root).is_ok());
        // A token path that is itself missing still fails the same way.
        assert!(matches!(
            read_slack_token_file_outside(&secrets.join("missing"), &root),
            Err(CliError::Filesystem)
        ));

        // The build directory exists: a token inside it is rejected, also
        // through a symlink, and one outside it is read.
        let checkout = base.join("checkout");
        fs::create_dir_all(checkout.join("apps/slacklogger")).unwrap();
        let root = repository_root_of(&checkout.join("apps/slacklogger"));
        assert_eq!(root, fs::canonicalize(&checkout).unwrap());
        let inside = checkout.join("token");
        fs::write(&inside, token.as_bytes()).unwrap();
        fs::set_permissions(&inside, fs::Permissions::from_mode(0o600)).unwrap();
        let link = secrets.join("link");
        symlink(&inside, &link).unwrap();
        for path in [&inside, &link] {
            assert!(matches!(
                read_slack_token_file_outside(path, &root),
                Err(CliError::Config(
                    "Slack token file must be outside the repository"
                ))
            ));
        }
        assert!(read_slack_token_file_outside(&token_path, &root).is_ok());
        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn semantic_fixture_timestamp_mapping_is_stable_and_strict() {
        assert_eq!(semantic_source_ts(0).unwrap().as_str(), "1701000000.000001");
        assert_eq!(
            semantic_source_ts(19).unwrap().as_str(),
            "1701000019.000001"
        );
        assert!(semantic_source_ts(20).is_err());
    }

    #[test]
    fn semantic_fixture_is_checked_in_and_has_stable_ids_without_runtime_input() {
        let records: Vec<SemanticFixtureMessage> =
            serde_json::from_str(SEMANTIC_FIXTURE_JSON).unwrap();
        assert_eq!(records.len(), SEMANTIC_REINDEX_COUNT);
        assert!(records.iter().enumerate().all(|(index, record)| {
            record.id == format!("semantic-msg-{:02}", index + 1) && !record.text.is_empty()
        }));
    }

    #[test]
    fn import_fixture_is_fixed_and_maps_only_to_synthetic_channel_a() {
        let fixture = synthetic_fixture();
        let mapping =
            ImportMapping::single(fixture.workspace_a, fixture.channel_a, "T_SYN_A", "C_SYN_A")
                .unwrap();
        let provenance = ImportProvenance::new(
            "tests/fixtures/import/daily_messages.json",
            "2026-09-21T00:00:00Z",
            SourceKind::Import,
        )
        .unwrap();
        let batch = ImportParser::default()
            .parse_daily_messages(
                IMPORT_FIXTURE_JSON.as_bytes(),
                &mapping,
                SourceKind::Import,
                provenance,
            )
            .unwrap();
        assert_eq!(batch.events.len(), 3);
        assert!(batch.held.is_empty());
        assert!(batch.report.coverage.complete);
        assert!(
            batch
                .events
                .iter()
                .all(|event| event.workspace_id == fixture.workspace_a
                    && event.source.team_id == "T_SYN_A"
                    && event.source.channel_id == "C_SYN_A")
        );
    }

    #[tokio::test]
    async fn import_fixture_runner_keeps_original_events_and_scoped_safe_summary() {
        let (parser, mapping, provenance, options) = prepare_import_fixture().unwrap();
        assert_eq!(options.max_input_bytes, 16 * 1024 * 1024);
        assert_eq!(options.max_records, 1000);
        let original = parser
            .parse_daily_messages(
                IMPORT_FIXTURE_JSON.as_bytes(),
                &mapping,
                SourceKind::Import,
                provenance.clone(),
            )
            .unwrap();
        let mut store = archive_sources::MockImportStore::default();
        let report = run_import_fixture(&mut store, &parser, &mapping, provenance, options)
            .await
            .unwrap();
        assert_eq!(store.committed_pages().len(), 1);
        assert!(store.committed_pages()[0].events == original.events);
        assert_eq!(
            report.identity.source_file_sha256,
            original.report.source_file_sha256
        );
        assert!(
            report
                .identity
                .checkpoint_key
                .starts_with("offline-file-v1-")
        );
        assert_ne!(
            report.identity.checkpoint_key,
            "d0-offline-import-fixture-v1"
        );
        assert_eq!(
            store.committed_pages()[0].checkpoint_key,
            report.identity.checkpoint_key
        );
        assert_eq!(store.committed_scopes()[0].request_kind, "offline_file");
        let lines = format_import_fixture_report(&report);
        assert!(lines[0].starts_with("ingest-import-fixture: applied="));
        for field in [
            " duplicate=",
            " stale=",
            " tombstoned=",
            " uncertain=",
            " records_seen=",
            " events_emitted=",
            " held=",
            " coverage=",
        ] {
            assert!(lines[0].contains(field));
        }
        assert!(lines[1].starts_with("ingest-import-fixture: source_sha256="));
        assert!(lines[1].ends_with(" provenance_kind=import"));
        struct UncertainStore;
        #[async_trait::async_trait]
        impl ImportStore for UncertainStore {
            async fn commit_page(
                &mut self,
                _: IngestPage,
                _: ImportPageMetadata,
                _: ImportScope,
                _: ImportSourcePageState,
                _: Option<ImportScopeLink>,
            ) -> Result<ImportCommitOutcome, StoreError> {
                Ok(ImportCommitOutcome {
                    ingest: archive_core::IngestReport {
                        uncertain: 1,
                        ..Default::default()
                    },
                })
            }
            async fn mark_cursor_expired(
                &mut self,
                _: Uuid,
                _: Uuid,
                _: &str,
            ) -> Result<(), StoreError> {
                panic!("offline fixture must not reset a source cursor")
            }
        }
        let (parser, mapping, provenance, options) = prepare_import_fixture().unwrap();
        let uncertain =
            run_import_fixture(&mut UncertainStore, &parser, &mapping, provenance, options)
                .await
                .unwrap();
        assert!(!uncertain.complete && uncertain.partial);
        assert!(format_import_fixture_report(&uncertain)[0].ends_with("coverage=partial"));
        for line in lines {
            assert!(!line.contains("tests/fixtures/"));
            assert!(!line.contains("2026-09-21"));
            assert!(!line.contains("event_id"));
        }
    }

    #[test]
    fn import_fixture_command_rejects_arbitrary_paths() {
        assert!(matches!(
            Cli::try_parse_from(["slacklogger", "ingest-import-fixture"])
                .unwrap()
                .command,
            Command::IngestImportFixture
        ));
        for args in [
            vec!["slacklogger", "ingest-import-fixture", "arbitrary.json"],
            vec![
                "slacklogger",
                "ingest-import-fixture",
                "--input",
                "arbitrary.json",
            ],
            vec![
                "slacklogger",
                "ingest-import-fixture",
                "--path",
                "arbitrary.json",
            ],
        ] {
            assert!(Cli::try_parse_from(args).is_err());
        }
    }

    #[test]
    fn encrypted_file_fixture_is_fixed_and_matches_metadata_size() {
        assert_eq!(SYNTHETIC_FILE_PLAINTEXT.len(), 42);
        assert_eq!(SYNTHETIC_FILE_ID, "F_SYN_001");
        assert_eq!(SYNTHETIC_FILE_SOURCE_TS, "1700000004.000001");
        let object_ref = Uuid::parse_str(SYNTHETIC_FILE_OBJECT_REF).unwrap();
        assert_eq!(object_ref.to_string(), SYNTHETIC_FILE_OBJECT_REF);
        assert_eq!(synthetic_file_checksum().len(), 32);
        let fixture = synthetic_fixture();
        let event = synthetic_file_event(&fixture).unwrap();
        assert_eq!(event.workspace_id, fixture.workspace_a);
        assert_eq!(event.source.channel_id, "C_SYN_A");
        match event.change {
            Change::Upsert { files, .. } => {
                assert_eq!(files.len(), 1);
                assert_eq!(files[0].size, Some(42));
            }
            Change::Delete => panic!("fixed attachment fixture must be an upsert"),
        }
    }

    #[test]
    fn retirement_drain_command_has_fixed_scope_and_hard_bound() {
        assert_eq!(SYNTHETIC_FILE_ID, "F_SYN_001");
        assert_eq!(SYNTHETIC_FILE_RETIREMENT_DRAIN_LIMIT, 10);
        let cli =
            Cli::try_parse_from(["slacklogger", "purge-encrypted-file-fixture-objects"]).unwrap();
        assert!(matches!(
            cli.command,
            Command::PurgeEncryptedFileFixtureObjects
        ));
    }

    #[test]
    fn object_configuration_requires_both_paths_without_reading_process_env() {
        let root = Path::new("/tmp/slacklogger-objects");
        let identity = Path::new("/tmp/slacklogger-identity");
        assert!(validate_object_env_pair(None, None, false).is_ok());
        assert!(matches!(
            validate_object_env_pair(None, None, true),
            Err(CliError::Config(
                "SLACKLOGGER_OBJECT_ROOT and SLACKLOGGER_OBJECT_IDENTITY_FILE are required"
            ))
        ));
        assert!(matches!(
            validate_object_env_pair(Some(root), None, false),
            Err(CliError::Config(
                "SLACKLOGGER_OBJECT_ROOT and SLACKLOGGER_OBJECT_IDENTITY_FILE must be set together"
            ))
        ));
        assert!(validate_object_env_pair(Some(root), Some(identity), true).is_ok());
    }

    #[test]
    fn object_paths_reject_relative_and_repository_paths_before_opening_them() {
        let repository = Path::new("/repo/slacklogger");
        assert!(matches!(
            validate_object_path(Path::new("objects"), repository, OBJECT_ROOT_ENV),
            Err(CliError::Config(
                "SLACKLOGGER_OBJECT_ROOT must be an absolute off-repository path"
            ))
        ));
        assert!(matches!(
            validate_object_path(
                Path::new("/repo/slacklogger/secrets/object.agekey"),
                repository,
                OBJECT_IDENTITY_FILE_ENV,
            ),
            Err(CliError::Config(
                "object-store paths must be outside the repository"
            ))
        ));
    }
}

#[cfg(test)]
mod slack_import_regression_tests;

#[cfg(test)]
mod thread_attempt_failure_tests {
    use super::*;

    #[test]
    fn replies_failures_are_recorded_per_root_but_turn_control_is_not() {
        for control in [
            CliError::Slack(SourceError::MidStreamFailure),
            CliError::Slack(SourceError::RateLimited {
                retry_after_seconds: 1,
            }),
            CliError::Slack(SourceError::CursorExpired),
            CliError::Slack(SourceError::ThreadNotFound),
            CliError::Slack(SourceError::InvalidAuth),
            CliError::Slack(SourceError::ChannelNotAllowed),
            CliError::Archive(ArchiveError::Forbidden),
            CliError::Archive(ArchiveError::InvalidInput("collector_target_mismatch")),
            CliError::Database,
        ] {
            assert_eq!(thread_attempt_failure(&control), None, "{control}");
        }
        assert_eq!(
            thread_attempt_failure(&CliError::Slack(SourceError::InvalidPage)),
            Some(THREAD_FAILURE_SOURCE)
        );
        assert_eq!(
            thread_attempt_failure(&CliError::Parse(ArchiveError::InvalidInput(
                "unsupported_import_shape"
            ))),
            Some(THREAD_FAILURE_PARSE)
        );
        assert_eq!(
            thread_attempt_failure(&CliError::Archive(ArchiveError::InvalidInput(
                "invalid_import_coverage"
            ))),
            Some(THREAD_FAILURE_STORE_REJECTED)
        );
    }
}
