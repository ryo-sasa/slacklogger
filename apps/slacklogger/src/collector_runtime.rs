//! Independent long-running `slack-collect` process.
//!
//! Poll planning and durable state transitions are owned by
//! `archive-sources::run_collector_cycle`; this module only adapts the
//! existing import loop and CLI lifecycle to that public interface.

use std::time::Duration;

use archive_adapters::PgStore;
use archive_core::{ArchiveError, SlackTs};
use archive_core::{
    ImportPageMetadata, ImportScope, ImportScopeLink, ImportSourcePageState, IngestPage,
};
use archive_sources::{
    CollectorConfig, CollectorCycleGate, CollectorCycleResult, CollectorExecutionError,
    CollectorFence, CollectorPersistenceError, CollectorStateStore, CollectorTarget,
    CollectorWindowExecutor, ImportCommitOutcome, ImportMapping, ImportParser, ImportStore,
    SlackApiConfig, SlackSource, SlackWebApiSource, SourceError, StoreError, WindowCompletion,
};
use async_trait::async_trait;
use chrono::{DateTime, Months, Utc};
use uuid::Uuid;

use crate::{
    CliError, connect_collector_store, load_slack_token, parse_uuid,
    validate_slack_import_target_in_db,
};

const DEFAULT_HISTORY_LIMIT: u32 = 100;
const DEFAULT_REPLIES_LIMIT: u32 = 100;
const DEFAULT_MAX_HISTORY_PAGES: u32 = 100;
const DEFAULT_MAX_REPLIES_PAGES: u32 = 100;
const DEFAULT_MAX_THREADS: u32 = 100;
const DEFAULT_MAX_CURSOR_RECOVERIES: u32 = 1;
const MAX_COLLECTOR_CYCLES: u32 = 100_000;

#[async_trait]
trait CollectorRuntimeHooks: Send {
    fn now(&mut self) -> Result<SlackTs, CliError>;
    async fn sleep(&mut self, duration: Duration);
}

struct SystemCollectorRuntimeHooks;

#[async_trait]
impl CollectorRuntimeHooks for SystemCollectorRuntimeHooks {
    fn now(&mut self) -> Result<SlackTs, CliError> {
        collector_now()
    }

    async fn sleep(&mut self, duration: Duration) {
        tokio::time::sleep(duration).await;
    }
}

/// One-calendar-month bootstrap lower bound. Calendar arithmetic is checked;
/// it is deliberately not approximated as 30 days.
pub(crate) fn default_bootstrap_start(now: DateTime<Utc>) -> Result<SlackTs, CliError> {
    let start = now
        .checked_sub_months(Months::new(1))
        .ok_or(CliError::Config("collector bootstrap date is out of range"))?;
    slack_ts_from_datetime(start)
}

fn slack_ts_from_datetime(value: DateTime<Utc>) -> Result<SlackTs, CliError> {
    if value.timestamp() < 0 {
        return Err(CliError::Config("collector timestamp is out of range"));
    }
    let text = format!(
        "{}.{:06}",
        value.timestamp(),
        value.timestamp_subsec_micros()
    );
    SlackTs::parse(&text).map_err(|_| CliError::Config("collector timestamp is invalid"))
}

fn collector_now() -> Result<SlackTs, CliError> {
    slack_ts_from_datetime(Utc::now())
}

fn parse_oldest(value: Option<&str>) -> Result<Option<SlackTs>, CliError> {
    value
        .map(|value| SlackTs::parse(value).map_err(|_| CliError::Config("invalid Slack timestamp")))
        .transpose()
}

pub(super) fn build_collector_config(
    interval_seconds: u64,
    overlap_seconds: u64,
) -> Result<CollectorConfig, CliError> {
    CollectorConfig::new(
        Duration::from_secs(interval_seconds),
        Duration::from_secs(overlap_seconds),
    )
    .map_err(|_| CliError::Config("collector interval or overlap is out of range"))
}

pub(super) fn validate_cycle_bounds(once: bool, max_cycles: Option<u32>) -> Result<(), CliError> {
    if max_cycles.is_some_and(|count| count == 0 || count > MAX_COLLECTOR_CYCLES) {
        return Err(CliError::Config("max-cycles must be between 1 and 100000"));
    }
    if once && max_cycles.is_some_and(|count| count > 1) {
        return Err(CliError::Config(
            "--once cannot be combined with --max-cycles above 1",
        ));
    }
    Ok(())
}

/// Run the configured collector independently of `serve` and worker loops.
/// Every cycle keeps the target-scoped PostgreSQL advisory session and its
/// persistent fence alive for the lifetime of this process.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn slack_collect(
    team_id: &str,
    archive_workspace_id: &str,
    archive_channel_id: &str,
    oldest: Option<&str>,
    archive_tail_ts: Option<&str>,
    phase: &str,
    backfill_latest: Option<&str>,
    observation_start: Option<&str>,
    interval_seconds: u64,
    overlap_seconds: u64,
    once: bool,
    max_cycles: Option<u32>,
    retry_blocked: bool,
    d0_synthetic_slack_base_url: Option<&str>,
) -> Result<(), CliError> {
    let config = build_collector_config(interval_seconds, overlap_seconds)?;
    validate_cycle_bounds(once, max_cycles)?;
    let mut configured_oldest = parse_oldest(oldest)?;
    let tail = parse_oldest(archive_tail_ts)?;
    if phase == "backfill" {
        let tail = tail.ok_or(CliError::Config("exact archive tail required for backfill"))?;
        if configured_oldest.is_some() {
            return Err(CliError::Config(
                "backfill derives oldest from archive tail and overlap",
            ));
        }
        let micros = tail
            .micros()
            .checked_sub(
                i64::try_from(overlap_seconds)
                    .map_err(|_| CliError::Config("overlap overflow"))?
                    .checked_mul(1_000_000)
                    .ok_or(CliError::Config("overlap overflow"))?,
            )
            .ok_or(CliError::Config("tail overlap underflow"))?;
        if micros < 0 {
            return Err(CliError::Config("tail overlap before epoch"));
        }
        configured_oldest = Some(
            SlackTs::parse(&format!("{}.{:06}", micros / 1_000_000, micros % 1_000_000))
                .map_err(|_| CliError::Config("invalid tail overlap"))?,
        );
    } else if tail.is_some() {
        return Err(CliError::Config("archive tail is backfill-only"));
    }
    let observation_start = parse_oldest(observation_start)?;
    let backfill_latest = parse_oldest(backfill_latest)?;
    match phase {
        "backfill"
            if configured_oldest.is_some()
                && backfill_latest.is_some()
                && observation_start.is_none()
                && once => {}
        "continuous"
            if configured_oldest.is_none()
                && backfill_latest.is_none()
                && observation_start.is_some()
                && interval_seconds == 60 => {}
        "legacy"
            if observation_start.is_none()
                && backfill_latest.is_none()
                && !crate::production_runtime::active() => {}
        _ => {
            return Err(CliError::Config(
                "explicit backfill bounds/once or continuous start/60s required",
            ));
        }
    }
    let workspace_id = parse_uuid(archive_workspace_id)?;
    let channel_id = parse_uuid(archive_channel_id)?;
    if crate::production_runtime::active() {
        crate::production_runtime::validate_target(team_id, workspace_id, channel_id)?;
        if d0_synthetic_slack_base_url.is_some() {
            return Err(CliError::Config(
                "production-k22 rejects synthetic Slack endpoint",
            ));
        }
    }
    let synthetic_source = d0_synthetic_slack_base_url
        .map(|url| d0_synthetic_source(url, team_id, workspace_id, channel_id))
        .transpose()?;
    let source_config = if let Some(source) = &synthetic_source {
        source.config().clone()
    } else {
        SlackApiConfig::approved(team_id)
            .map_err(|_| CliError::Config("Slack source configuration is invalid"))?
    };
    let target = CollectorTarget::new(
        workspace_id,
        channel_id,
        source_config.expected_team_id.clone(),
        source_config.allowed_channel_id.clone(),
    )
    .map_err(|_| CliError::Config("Slack collector target is invalid"))?;
    let mapping = ImportMapping::single(
        workspace_id,
        channel_id,
        target.team_id(),
        target.slack_channel_id(),
    )?;

    // Verify the current DB target before reading any Slack secret or making
    // any HTTP request. The live transport's existing allowlist is unchanged.
    let store = connect_collector_store().await?;
    if synthetic_source.is_some() {
        crate::validate_slack_target_channel_in_db(
            &store,
            workspace_id,
            channel_id,
            target.team_id(),
            "C_SYN_A",
        )
        .await?;
    } else {
        validate_slack_import_target_in_db(&store, workspace_id, channel_id, target.team_id())
            .await?;
    }
    let session = store.acquire_collector_session(&target).await?;
    let fence = session.fence();
    let mut bootstrap_start = configured_oldest
        .clone()
        .or(observation_start.clone())
        .map(Ok)
        .unwrap_or_else(|| default_bootstrap_start(Utc::now()))?;
    let mut state_store = store.clone();

    let existing = state_store
        .load(&target, fence)
        .await
        .map_err(map_persistence_error)?;
    if let Some(state) = &existing {
        bootstrap_start = state.bootstrap_start().clone();
    }
    if crate::production_runtime::active() && phase == "continuous" {
        validate_production_cutover(
            existing.as_ref().and_then(|s| s.backfill_cutoff()),
            observation_start.as_ref(),
        )?;
    }
    if phase == "legacy"
        && let (Some(requested), Some(state)) = (configured_oldest.as_ref(), existing.as_ref())
        && requested != state.bootstrap_start()
    {
        return Err(CliError::Config(
            "--oldest differs from the collector's persisted bootstrap bound",
        ));
    }
    if retry_blocked
        && phase == "legacy"
        && let Some(mut state) = existing
        && state.blocked_reason().is_some()
    {
        state
            .retry_blocked()
            .map_err(|_| CliError::Runtime("collector blocked window cannot be retried"))?;
        state_store
            .persist(&state, fence)
            .await
            .map_err(map_persistence_error)?;
    }

    if retry_blocked
        && phase != "legacy"
        && let Some(mut state) = state_store
            .load(&target, fence)
            .await
            .map_err(map_persistence_error)?
    {
        state
            .retry_secondary_blocked(phase == "backfill")
            .map_err(|_| CliError::Config("no blocked window for phase"))?;
        state_store
            .persist(&state, fence)
            .await
            .map_err(map_persistence_error)?;
    }

    // Only the live path loads a secret, after source/DB mapping validation.
    // Synthetic mode uses only its internal harmless token.
    let source = match synthetic_source {
        Some(source) => source,
        None => SlackWebApiSource::new(load_slack_token()?, source_config)
            .map_err(|_| CliError::Config("Slack source configuration is invalid"))?,
    };
    let mut executor =
        SlackCollectorExecutor::new(store.clone(), source, target.clone(), fence, mapping);
    let mut hooks = SystemCollectorRuntimeHooks;
    run_collector_loop_mode(
        &mut state_store,
        &mut executor,
        &target,
        config,
        bootstrap_start,
        fence,
        once,
        max_cycles,
        &mut hooks,
        if phase == "backfill" {
            configured_oldest
        } else {
            observation_start
        },
        backfill_latest,
    )
    .await?;

    session.release().await?;
    Ok(())
}

// Test-only wrapper: the production path calls run_collector_loop_mode directly.
#[cfg(test)]
#[allow(clippy::too_many_arguments)]
async fn run_collector_loop<S, E, H>(
    state_store: &mut S,
    executor: &mut E,
    target: &CollectorTarget,
    config: CollectorConfig,
    bootstrap_start: SlackTs,
    fence: CollectorFence,
    once: bool,
    max_cycles: Option<u32>,
    hooks: &mut H,
) -> Result<u32, CliError>
where
    S: CollectorStateStore,
    E: CollectorWindowExecutor,
    H: CollectorRuntimeHooks,
{
    run_collector_loop_mode(
        state_store,
        executor,
        target,
        config,
        bootstrap_start,
        fence,
        once,
        max_cycles,
        hooks,
        None,
        None,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn run_collector_loop_mode<S, E, H>(
    state_store: &mut S,
    executor: &mut E,
    target: &CollectorTarget,
    config: CollectorConfig,
    bootstrap_start: SlackTs,
    fence: CollectorFence,
    once: bool,
    max_cycles: Option<u32>,
    hooks: &mut H,
    secondary_start: Option<SlackTs>,
    backfill_end: Option<SlackTs>,
) -> Result<u32, CliError>
where
    S: CollectorStateStore,
    E: CollectorWindowExecutor,
    H: CollectorRuntimeHooks,
{
    validate_cycle_bounds(once, max_cycles)?;
    let gate = CollectorCycleGate::default();
    let max_cycles = if once { Some(1) } else { max_cycles };
    let mut completed_cycles = 0_u32;

    println!(
        "slack-collect: started interval_seconds={} overlap_seconds={} once={} max_cycles={}",
        config.interval().as_secs(),
        config.overlap().as_secs(),
        once,
        max_cycles.map_or_else(|| "continuous".to_owned(), |count| count.to_string())
    );
    loop {
        if max_cycles.is_some_and(|limit| completed_cycles >= limit) {
            break;
        }
        let cycle_started = std::time::Instant::now();
        let now = hooks.now()?;
        let cycle = tokio::select! {
            _ = crate::shutdown_signal() => {
                println!("slack-collect: stopping; pending work remains resumable");
                break;
            }
            result = async {
                if let Some(start)=secondary_start.clone() {
                    if let Some(end)=backfill_end.clone() {
                        archive_sources::run_backfill_cycle(state_store,executor,target,config.clone(),bootstrap_start.clone(),start,end,now,fence,&gate).await
                    } else {
                        archive_sources::run_observation_cycle(state_store,executor,target,config.clone(),bootstrap_start.clone(),start,now,fence,&gate).await
                    }
                } else {
                    archive_sources::run_collector_cycle(state_store,executor,target,config.clone(),bootstrap_start.clone(),now,fence,&gate).await
                }
            } => result,
        };
        completed_cycles = completed_cycles.saturating_add(1);
        match cycle {
            Ok(CollectorCycleResult::Observed {
                scan_through,
                facts,
                ..
            }) => {
                println!(
                    "slack-collect: cycle={} lane={} observation_scan_through={} source_limited={} coverage_complete={} held={} uncertain={} unavailable_threads={}",
                    completed_cycles,
                    if backfill_end.is_some() {
                        "backfill"
                    } else {
                        "continuous"
                    },
                    scan_through,
                    facts.source_limited,
                    facts.page_coverage_complete,
                    facts.held_records,
                    facts.uncertain_events,
                    facts.unavailable_threads
                );
            }
            Ok(CollectorCycleResult::Advanced { watermark, .. }) => {
                println!(
                    "slack-collect: cycle={} state=complete watermark={}",
                    completed_cycles, watermark
                );
            }
            Ok(CollectorCycleResult::NotDue { next_due }) => {
                println!(
                    "slack-collect: cycle={} state=not_due next_due={}",
                    completed_cycles, next_due
                );
            }
            Ok(CollectorCycleResult::Stuck { reason, .. }) => {
                println!(
                    "slack-collect: cycle={} state=blocked reason={}",
                    completed_cycles,
                    blocked_reason_label(reason)
                );
                return Err(CliError::Runtime(
                    "collector window is blocked; watermark did not advance",
                ));
            }
            Ok(CollectorCycleResult::Blocked { reason, .. }) => {
                println!(
                    "slack-collect: cycle={} state=blocked reason={}",
                    completed_cycles,
                    blocked_reason_label(reason)
                );
                return Err(CliError::Runtime(
                    "collector window is blocked; use --retry-blocked after review",
                ));
            }
            Err(archive_sources::CollectorRunError::Execution(
                CollectorExecutionError::RateLimited { .. },
            )) => {
                println!("slack-collect: state=rate_limited durable_retry_deadline_retained");
            }
            Err(error) => {
                #[cfg(test)]
                {
                    let category = match &error {
                        archive_sources::CollectorRunError::State(_) => "state",
                        archive_sources::CollectorRunError::Persistence(_) => "persistence",
                        archive_sources::CollectorRunError::Execution(
                            archive_sources::CollectorExecutionError::SourceFailure,
                        ) => "source",
                        archive_sources::CollectorRunError::Execution(
                            archive_sources::CollectorExecutionError::ImportFailure,
                        ) => "import",
                        archive_sources::CollectorRunError::Execution(
                            archive_sources::CollectorExecutionError::Cancelled,
                        ) => "cancelled",
                        archive_sources::CollectorRunError::Execution(
                            archive_sources::CollectorExecutionError::ParserFailure,
                        ) => "parser",
                        archive_sources::CollectorRunError::Execution(
                            archive_sources::CollectorExecutionError::AccessRevoked,
                        ) => "access_revoked",
                        archive_sources::CollectorRunError::Execution(
                            archive_sources::CollectorExecutionError::RateLimited { .. },
                        ) => "rate_limited",
                        archive_sources::CollectorRunError::AlreadyRunning => "already_running",
                    };
                    eprintln!("collector-cli-test: cycle-failure={category}");
                }
                #[cfg(not(test))]
                let _ = error;
                return Err(CliError::Runtime(
                    "collector cycle failed; the reserved window remains resumable",
                ));
            }
        }

        if max_cycles.is_some_and(|limit| completed_cycles >= limit) {
            break;
        }
        tokio::select! {
            _ = crate::shutdown_signal() => {
                println!("slack-collect: stopping after cycle; pending work remains resumable");
                break;
            }
            _ = hooks.sleep(if secondary_start.is_some() {config.interval().saturating_sub(cycle_started.elapsed())}else{config.interval()}) => {}
        }
    }

    println!("slack-collect: stopped cycles={completed_cycles}");
    Ok(completed_cycles)
}

/// No environment endpoint override exists. This opt-in path accepts only the
/// fixed synthetic fixture mapping and never reads a caller's Slack secret.
fn d0_synthetic_source(
    url: &str,
    team_id: &str,
    workspace_id: Uuid,
    channel_id: Uuid,
) -> Result<SlackWebApiSource, CliError> {
    crate::require_d0_mode()?;
    if std::env::var_os(crate::SLACK_TOKEN_ENV).is_some()
        || std::env::var_os(crate::SLACK_TOKEN_FILE_ENV).is_some()
    {
        return Err(CliError::Config(
            "D0 synthetic collector rejects Slack secret configuration",
        ));
    }
    let fixture = archive_core::synthetic_fixture();
    if team_id != "T_SYN_A"
        || workspace_id != fixture.workspace_a
        || channel_id != fixture.channel_a
    {
        return Err(CliError::Config(
            "D0 synthetic collector requires fixture-A target",
        ));
    }
    // Parse the literal authority, not a DNS name or URL-normalized alias.
    // The fixed API path also rules out userinfo, query, fragment and escapes.
    let authority = url
        .strip_prefix("http://")
        .and_then(|rest| rest.strip_suffix("/api/"))
        .ok_or(CliError::Config("D0 synthetic Slack endpoint is invalid"))?;
    let address = authority
        .parse::<std::net::SocketAddr>()
        .map_err(|_| CliError::Config("D0 synthetic Slack endpoint is invalid"))?;
    if address.ip() != std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST)
        || address.port() == 0
        || authority != address.to_string()
    {
        return Err(CliError::Config("D0 synthetic Slack endpoint is invalid"));
    }
    let config = SlackApiConfig::new("d0-synthetic", "T_SYN_A", "C_SYN_A")
        .map_err(|_| CliError::Config("D0 synthetic Slack configuration is invalid"))?;
    let token = archive_sources::SlackToken::from_secret("d0-synthetic-not-a-slack-secret")
        .map_err(|_| CliError::Config("D0 synthetic Slack configuration is invalid"))?;
    SlackWebApiSource::from_loopback_base_url(token, config, url)
        .map_err(|_| CliError::Config("D0 synthetic Slack endpoint is invalid"))
}

fn validate_production_cutover(
    cutoff: Option<&SlackTs>,
    start: Option<&SlackTs>,
) -> Result<(), CliError> {
    let cutoff = cutoff.ok_or(CliError::Config(
        "recorded backfill cutoff required before continuous mode",
    ))?;
    let start = start.ok_or(CliError::Config("observation start required"))?;
    if start > cutoff {
        return Err(CliError::Config(
            "observation start leaves gap after backfill cutoff",
        ));
    }
    Ok(())
}

fn blocked_reason_label(reason: archive_sources::BlockedReason) -> &'static str {
    match reason {
        archive_sources::BlockedReason::EnumerationIncomplete => "enumeration_incomplete",
        archive_sources::BlockedReason::PageCoverageIncomplete => "page_coverage_incomplete",
        archive_sources::BlockedReason::HeldRecords => "held_records",
        archive_sources::BlockedReason::StoreUncertain => "store_uncertain",
        archive_sources::BlockedReason::SourceLimited => "source_limited",
        archive_sources::BlockedReason::UnavailableThreads => "unavailable_threads",
    }
}

fn map_persistence_error(error: CollectorPersistenceError) -> CliError {
    match error {
        CollectorPersistenceError::StaleFence => CliError::Runtime("collector lease is stale"),
        CollectorPersistenceError::FenceTargetMismatch => {
            CliError::Runtime("collector fence is bound to another target")
        }
        CollectorPersistenceError::Unavailable => CliError::Database,
        CollectorPersistenceError::Conflict => {
            CliError::Config("collector target mapping is unavailable or changed")
        }
        CollectorPersistenceError::InvalidState => CliError::Runtime("collector state is invalid"),
    }
}

/// A small source-side boundary makes every bounded window repeat auth/channel
/// preflight. The production implementation uses the fixed Slack API config;
/// synthetic tests can inject the existing in-memory MockSlackSource.
#[async_trait]
pub(super) trait CollectorTransport: SlackSource {
    async fn preflight_collector(&mut self, target: &CollectorTarget) -> Result<(), SourceError>;
}

#[async_trait]
impl CollectorTransport for SlackWebApiSource {
    async fn preflight_collector(&mut self, target: &CollectorTarget) -> Result<(), SourceError> {
        // The first 429 must reach the fenced state writer before any wait/retry.
        let probe = self.probe().await?;
        if probe.auth.team_id != target.team_id()
            || probe.conversation.channel_id != target.slack_channel_id()
        {
            return Err(SourceError::WorkspaceMismatch);
        }
        Ok(())
    }
}

#[async_trait]
impl CollectorTransport for archive_sources::MockSlackSource {
    async fn preflight_collector(&mut self, _target: &CollectorTarget) -> Result<(), SourceError> {
        Ok(())
    }
}

struct SlackCollectorExecutor<S> {
    store: PgStore,
    source: S,
    target: CollectorTarget,
    fence: CollectorFence,
    mapping: ImportMapping,
}

impl<S> SlackCollectorExecutor<S> {
    fn new(
        store: PgStore,
        source: S,
        target: CollectorTarget,
        fence: CollectorFence,
        mapping: ImportMapping,
    ) -> Self {
        Self {
            store,
            source,
            target,
            fence,
            mapping,
        }
    }
}

#[async_trait]
impl<S> CollectorWindowExecutor for SlackCollectorExecutor<S>
where
    S: CollectorTransport + Send,
{
    async fn execute_window(
        &mut self,
        target: &CollectorTarget,
        window: &archive_sources::PendingWindow,
    ) -> Result<WindowCompletion, CollectorExecutionError> {
        if target != &self.target {
            return Err(CollectorExecutionError::ImportFailure);
        }
        if crate::production_runtime::active() {
            crate::production_runtime::collector_readiness(self.store.pool())
                .await
                .map_err(|_| CollectorExecutionError::AccessRevoked)?;
        }
        self.source
            .preflight_collector(target)
            .await
            .map_err(map_source_failure)?;
        let mut import_store = FencedPgImportStore {
            store: self.store.clone(),
            target: target.clone(),
            fence: self.fence,
        };
        super::run_collector_history_and_replies_import(
            &mut self.source,
            &self.store,
            &mut import_store,
            &ImportParser::default(),
            &self.mapping,
            target.workspace_id(),
            target.channel_id(),
            window.oldest().clone(),
            window.latest().clone(),
            DEFAULT_HISTORY_LIMIT,
            DEFAULT_REPLIES_LIMIT,
            DEFAULT_MAX_HISTORY_PAGES,
            DEFAULT_MAX_REPLIES_PAGES,
            DEFAULT_MAX_THREADS,
            DEFAULT_MAX_CURSOR_RECOVERIES,
            true,
            window,
        )
        .await
        .map_err(map_import_failure)
    }
}

pub(super) struct FencedPgImportStore {
    pub(super) store: PgStore,
    pub(super) target: CollectorTarget,
    pub(super) fence: CollectorFence,
}

#[async_trait]
impl ImportStore for FencedPgImportStore {
    async fn commit_page(
        &mut self,
        page: IngestPage,
        metadata: ImportPageMetadata,
        scope: ImportScope,
        source_state: ImportSourcePageState,
        scope_link: Option<ImportScopeLink>,
    ) -> Result<ImportCommitOutcome, StoreError> {
        self.store
            .ingest_import_page_scoped_fenced(
                page,
                metadata,
                scope,
                source_state,
                scope_link,
                &self.target,
                self.fence,
            )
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
        if workspace_id != self.target.workspace_id() || channel_id != self.target.channel_id() {
            return Err(StoreError::Archive(ArchiveError::InvalidInput(
                "collector_target_mismatch",
            )));
        }
        self.store
            .mark_import_cursor_expired_fenced(&self.target, self.fence, checkpoint_key)
            .await
            .map_err(StoreError::from)
    }
}

pub(super) fn map_source_failure(error: SourceError) -> CollectorExecutionError {
    match error {
        SourceError::RateLimited {
            retry_after_seconds,
        } => CollectorExecutionError::RateLimited {
            retry_not_before_micros: Utc::now().timestamp_micros().saturating_add(
                i64::try_from(retry_after_seconds)
                    .unwrap_or(i64::MAX)
                    .saturating_mul(1_000_000),
            ),
        },
        SourceError::InvalidAuth
        | SourceError::MissingScope
        | SourceError::WorkspaceMismatch
        | SourceError::ChannelNotAllowed => CollectorExecutionError::AccessRevoked,
        _ => CollectorExecutionError::SourceFailure,
    }
}

pub(super) fn map_import_failure(error: CliError) -> CollectorExecutionError {
    match error {
        CliError::Slack(error) => map_source_failure(error),
        CliError::Parse(_) => CollectorExecutionError::ParserFailure,
        CliError::Archive(_) | CliError::Database => CollectorExecutionError::ImportFailure,
        CliError::Usage(_) | CliError::Config(_) | CliError::Filesystem | CliError::Runtime(_) => {
            CollectorExecutionError::ImportFailure
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{connect, require_d0_mode};
    use async_trait::async_trait;
    use chrono::{TimeZone, Timelike};
    use clap::Parser as _;
    use sqlx::{PgPool, Row};
    use std::str::FromStr;
    use std::{collections::VecDeque, io::Write, process::Stdio, time::Duration};
    use tokio::io::{AsyncBufReadExt, BufReader};

    const TEST_CURSOR_KEY: [u8; 32] = [83; 32];
    const TEST_BOOTSTRAP_START: &str = "1700000000.000001";
    const TEST_FIRST_WINDOW_END: &str = "1700000600.000000";
    const TEST_PAGE_CURSOR: &str = "synthetic-next-page";
    const TEST_CHILD_MODE_ENV: &str = "SLACKLOGGER_COLLECTOR_CLI_TEST_CHILD";
    const TEST_WORKSPACE_ENV: &str = "SLACKLOGGER_COLLECTOR_CLI_TEST_WORKSPACE";
    const TEST_CHANNEL_ENV: &str = "SLACKLOGGER_COLLECTOR_CLI_TEST_CHANNEL";

    #[test]
    fn bootstrap_uses_calendar_month_clamping_and_microsecond_precision() {
        let now = Utc
            .with_ymd_and_hms(2024, 3, 31, 12, 34, 56)
            .single()
            .unwrap()
            .with_nanosecond(123_456_000)
            .unwrap();
        let start = default_bootstrap_start(now).unwrap();
        assert_eq!(start.as_str(), "1709210096.123456");
    }

    #[test]
    fn collector_cli_bounds_intervals_retries_and_cycle_limits() {
        let default = build_collector_config(300, 600).unwrap();
        assert_eq!(default.interval(), Duration::from_secs(300));
        assert_eq!(default.overlap(), Duration::from_secs(600));
        assert_eq!(
            build_collector_config(3600, 600).unwrap().interval(),
            Duration::from_secs(3600)
        );
        assert!(build_collector_config(0, 600).is_err());
        assert!(build_collector_config(3601, 600).is_err());
        assert!(build_collector_config(300, 3601).is_err());
        assert!(validate_cycle_bounds(false, Some(1)).is_ok());
        assert!(validate_cycle_bounds(false, Some(0)).is_err());
        assert!(validate_cycle_bounds(true, Some(2)).is_err());
    }

    #[test]
    fn collector_runtime_never_reads_secret_environment_during_option_validation() {
        use crate::{SLACK_TOKEN_ENV, SLACK_TOKEN_FILE_ENV};

        assert_ne!(SLACK_TOKEN_ENV, SLACK_TOKEN_FILE_ENV);
        assert!(parse_oldest(Some("not-a-slack-ts")).is_err());
        assert_eq!(
            parse_oldest(Some("1700000000.000001"))
                .unwrap()
                .unwrap()
                .as_str(),
            "1700000000.000001"
        );
    }

    #[tokio::test]
    async fn scripted_transport_preflight_is_network_free() {
        let mut source = archive_sources::MockSlackSource::new(std::iter::empty());
        let target =
            CollectorTarget::new(Uuid::from_u128(1), Uuid::from_u128(2), "T_SYN_A", "C_SYN_A")
                .unwrap();
        source.preflight_collector(&target).await.unwrap();
        assert!(source.requests().is_empty());
    }

    #[test]
    fn production_cutover_rejects_missing_cutoff_and_gap() {
        let cutoff = SlackTs::parse(TEST_FIRST_WINDOW_END).unwrap();
        let earlier = SlackTs::parse(TEST_BOOTSTRAP_START).unwrap();
        let later = SlackTs::parse("1700000601.000000").unwrap();
        assert!(validate_production_cutover(None, Some(&earlier)).is_err());
        assert!(validate_production_cutover(Some(&cutoff), Some(&later)).is_err());
        assert!(validate_production_cutover(Some(&cutoff), None).is_err());
        assert!(validate_production_cutover(Some(&cutoff), Some(&cutoff)).is_ok());
        assert!(validate_production_cutover(Some(&cutoff), Some(&earlier)).is_ok());
    }

    #[tokio::test]
    async fn collector_preflight_first_429_returns_without_sleep_or_retry() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = [0; 4096];
            let mut received = 0;
            loop {
                assert!(
                    received < request.len(),
                    "synthetic HTTP headers exceed limit"
                );
                let count = socket.read(&mut request[received..]).await.unwrap();
                assert!(count > 0, "synthetic HTTP request ended before headers");
                received += count;
                if request[..received]
                    .windows(4)
                    .any(|bytes| bytes == b"\r\n\r\n")
                {
                    break;
                }
            }
            socket.write_all(b"HTTP/1.1 429 Too Many Requests\r\nRetry-After: 300\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await.unwrap();
        });
        let fixture = archive_core::synthetic_fixture();
        let config = SlackApiConfig::new("d0-synthetic", "T_SYN_A", "C_SYN_A").unwrap();
        let source = SlackWebApiSource::from_loopback_base_url(
            archive_sources::SlackToken::from_secret("synthetic-no-secret").unwrap(),
            config,
            format!("http://{addr}/api/"),
        )
        .unwrap();
        let target =
            CollectorTarget::new(fixture.workspace_a, fixture.channel_a, "T_SYN_A", "C_SYN_A")
                .unwrap();
        // JSON-backed synthetic fenced writer uses the real cycle persistence path.
        // Restart drops transport/gate and reloads only persisted bytes.
        struct JsonFenceStore {
            json: Option<String>,
        }
        #[async_trait]
        impl CollectorStateStore for JsonFenceStore {
            async fn load(
                &mut self,
                target: &CollectorTarget,
                fence: CollectorFence,
            ) -> Result<Option<archive_sources::CollectorState>, CollectorPersistenceError>
            {
                if fence != CollectorFence::new(target, 1).unwrap() {
                    return Err(CollectorPersistenceError::StaleFence);
                }
                Ok(self.json.as_ref().map(|j| serde_json::from_str(j).unwrap()))
            }
            async fn persist(
                &mut self,
                state: &archive_sources::CollectorState,
                fence: CollectorFence,
            ) -> Result<(), CollectorPersistenceError> {
                if fence != CollectorFence::new(state.target(), 1).unwrap() {
                    return Err(CollectorPersistenceError::StaleFence);
                }
                self.json = Some(serde_json::to_string(state).unwrap());
                Ok(())
            }
        }
        struct ProbeExecutor {
            source: SlackWebApiSource,
            calls: usize,
        }
        #[async_trait]
        impl CollectorWindowExecutor for ProbeExecutor {
            async fn execute_window(
                &mut self,
                target: &CollectorTarget,
                _window: &archive_sources::PendingWindow,
            ) -> Result<WindowCompletion, CollectorExecutionError> {
                self.calls += 1;
                self.source
                    .preflight_collector(target)
                    .await
                    .map_err(map_source_failure)?;
                Ok(WindowCompletion::complete())
            }
        }
        let now = parse_oldest(Some(&format!(
            "{}.{:06}",
            Utc::now().timestamp(),
            Utc::now().timestamp_subsec_micros()
        )))
        .unwrap()
        .unwrap();
        let start = SlackTs::parse(TEST_BOOTSTRAP_START).unwrap();
        let config = build_collector_config(60, 600).unwrap();
        let fence = CollectorFence::new(&target, 1).unwrap();
        let mut store = JsonFenceStore { json: None };
        let mut executor = ProbeExecutor { source, calls: 0 };
        let gate = CollectorCycleGate::default();
        let result = tokio::time::timeout(
            Duration::from_secs(2),
            archive_sources::run_observation_cycle(
                &mut store,
                &mut executor,
                &target,
                config.clone(),
                start.clone(),
                start.clone(),
                now.clone(),
                fence,
                &gate,
            ),
        )
        .await
        .expect("first 429 must return immediately");
        assert!(result.is_err());
        assert_eq!(executor.calls, 1);
        let persisted: archive_sources::CollectorState =
            serde_json::from_str(store.json.as_ref().unwrap()).unwrap();
        let deadline = persisted.retry_not_before().unwrap().clone();
        assert!(deadline.micros() >= now.micros() + 300_000_000);
        let pending = serde_json::to_value(&persisted).unwrap()["observation"]["pending"].clone();
        assert!(!pending.is_null());
        // Process restart: replace store and gate, carrying only persisted JSON.
        let mut restarted = JsonFenceStore {
            json: store.json.take(),
        };
        let restarted_gate = CollectorCycleGate::default();
        drop(executor);
        let source = SlackWebApiSource::from_loopback_base_url(
            archive_sources::SlackToken::from_secret("synthetic-no-secret").unwrap(),
            SlackApiConfig::new("d0-synthetic", "T_SYN_A", "C_SYN_A").unwrap(),
            format!("http://{addr}/api/"),
        )
        .unwrap();
        let mut executor = ProbeExecutor { source, calls: 0 };
        let result = archive_sources::run_observation_cycle(
            &mut restarted,
            &mut executor,
            &target,
            config,
            start.clone(),
            start,
            now,
            fence,
            &restarted_gate,
        )
        .await
        .unwrap();
        assert!(matches!(result, CollectorCycleResult::NotDue { .. }));
        assert_eq!(executor.calls, 0);
        let retained = restarted.load(&target, fence).await.unwrap().unwrap();
        assert_eq!(retained.retry_not_before(), Some(&deadline));
        assert_eq!(
            serde_json::to_value(retained).unwrap()["observation"]["pending"],
            pending
        );
        server.await.unwrap();
    }

    #[tokio::test]
    async fn collector_history_and_replies_first_429_returns_without_sleep_or_retry() {
        let fixture = archive_core::synthetic_fixture();
        let mapping =
            ImportMapping::single(fixture.workspace_a, fixture.channel_a, "T_SYN_A", "C_SYN_A")
                .unwrap();
        for replies in [false, true] {
            let mut source =
                archive_sources::MockSlackSource::new([archive_sources::MockReply::rate_limited(
                    7201,
                )]);
            let mut store = archive_sources::MockImportStore::default();
            let parser = ImportParser::default();
            let operation = async {
                if replies {
                    super::super::run_reply_import(
                        &mut source,
                        &mut store,
                        &parser,
                        &mapping,
                        SlackTs::parse(TEST_BOOTSTRAP_START).unwrap(),
                        None,
                        None,
                        None,
                        "synthetic-replies".into(),
                        None,
                        10,
                        10,
                        0,
                        0,
                        false,
                    )
                    .await
                } else {
                    super::super::run_history_import(
                        &mut source,
                        &mut store,
                        &parser,
                        &mapping,
                        None,
                        None,
                        None,
                        "synthetic-history".into(),
                        10,
                        10,
                        0,
                        0,
                    )
                    .await
                }
            };
            let error = tokio::time::timeout(Duration::from_secs(2), operation)
                .await
                .expect("first page 429 must return immediately")
                .unwrap_err();
            assert!(matches!(
                error,
                CliError::Slack(SourceError::RateLimited {
                    retry_after_seconds: 7201
                })
            ));
            assert_eq!(source.requests().len(), 1);
            assert!(matches!(
                map_import_failure(error),
                CollectorExecutionError::RateLimited { .. }
            ));
        }
    }

    #[derive(Default)]
    struct VirtualRuntimeHooks {
        times: VecDeque<SlackTs>,
        sleeps: Vec<Duration>,
    }

    #[async_trait]
    impl CollectorRuntimeHooks for VirtualRuntimeHooks {
        fn now(&mut self) -> Result<SlackTs, CliError> {
            self.times
                .pop_front()
                .ok_or(CliError::Runtime("synthetic collector clock exhausted"))
        }

        async fn sleep(&mut self, duration: Duration) {
            self.sleeps.push(duration);
        }
    }

    struct SignalRuntimeHooks {
        announce_sleep: bool,
    }

    #[async_trait]
    impl CollectorRuntimeHooks for SignalRuntimeHooks {
        fn now(&mut self) -> Result<SlackTs, CliError> {
            collector_now()
        }

        async fn sleep(&mut self, duration: Duration) {
            if self.announce_sleep {
                println!("collector-cli-test: sleep-started");
                let _ = std::io::stdout().flush();
            }
            tokio::time::sleep(duration).await;
        }
    }

    struct BlockingAfterFirstPageSource {
        first_page: Option<Vec<u8>>,
    }

    #[async_trait]
    impl SlackSource for BlockingAfterFirstPageSource {
        async fn fetch_page(
            &mut self,
            request: archive_sources::SourceRequest,
        ) -> Result<archive_sources::SourcePage, SourceError> {
            if request.cursor.is_none() {
                return Ok(archive_sources::SourcePage {
                    payload: self.first_page.take().ok_or(SourceError::InvalidRequest)?,
                    next_cursor: Some(TEST_PAGE_CURSOR.to_owned()),
                    enumeration_complete: false,
                    source_limited: false,
                });
            }
            println!("collector-cli-test: import-blocked-after-checkpoint");
            let _ = std::io::stdout().flush();
            std::future::pending::<Result<archive_sources::SourcePage, SourceError>>().await
        }
    }

    #[async_trait]
    impl CollectorTransport for BlockingAfterFirstPageSource {
        async fn preflight_collector(
            &mut self,
            _target: &CollectorTarget,
        ) -> Result<(), SourceError> {
            Ok(())
        }
    }

    struct CollectorTestDb {
        owner: PgPool,
        store: PgStore,
    }

    #[derive(Clone)]
    struct ParsedCollectorCli {
        team_id: String,
        workspace_id: Uuid,
        channel_id: Uuid,
        bootstrap_start: SlackTs,
        config: CollectorConfig,
        once: bool,
        max_cycles: Option<u32>,
    }

    fn empty_history_payload() -> Vec<u8> {
        br#"{"ok":true,"messages":[]}"#.to_vec()
    }

    /// The scan that follows a completed window: older parents with late
    /// replies, over the lookback that ends at that window's oldest.
    fn assert_late_reply_scan(
        scan: &archive_sources::SourceRequest,
        window: &archive_sources::SourceRequest,
    ) {
        assert_eq!(scan.limit, archive_sources::MAX_HISTORY_PAGE_LIMIT);
        assert!(scan.cursor.is_none());
        let (
            archive_sources::SourceRequestKind::History {
                oldest,
                latest,
                inclusive,
            },
            archive_sources::SourceRequestKind::History {
                oldest: window_oldest,
                ..
            },
        ) = (&scan.kind, &window.kind)
        else {
            panic!("late reply scan and its window use history requests");
        };
        let window_oldest = window_oldest.as_ref().unwrap();
        assert_eq!(latest.as_ref().unwrap(), window_oldest);
        assert_eq!(
            oldest.as_ref().unwrap().micros(),
            window_oldest.micros() - archive_adapters::LATE_THREAD_LOOKBACK_SECONDS * 1_000_000
        );
        assert!(!inclusive);
    }

    fn test_message_payload(timestamp: &str) -> Vec<u8> {
        format!(
            r#"{{"ok":true,"messages":[{{"type":"message","user":"U_SYN_COLLECTOR","text":"synthetic collector runtime fixture","ts":"{timestamp}","thread_ts":"1700000580.000001","channel":"{}"}}]}}"#,
            archive_sources::APPROVED_CHANNEL_ID
        )
        .into_bytes()
    }

    fn parse_test_collector_cli(
        workspace_id: Uuid,
        channel_id: Uuid,
        extras: &[&str],
    ) -> ParsedCollectorCli {
        let mut args = vec![
            "slacklogger".to_owned(),
            "slack-collect".to_owned(),
            "--team-id".to_owned(),
            "T_SYN_A".to_owned(),
            "--archive-workspace-id".to_owned(),
            workspace_id.to_string(),
            "--archive-channel-id".to_owned(),
            channel_id.to_string(),
            "--oldest".to_owned(),
            TEST_BOOTSTRAP_START.to_owned(),
            "--interval-seconds".to_owned(),
            "1".to_owned(),
            "--overlap-seconds".to_owned(),
            "600".to_owned(),
        ];
        args.extend(extras.iter().map(|value| (*value).to_owned()));
        let cli = crate::Cli::try_parse_from(args).expect("parse actual slack-collect CLI flags");
        let crate::Command::SlackCollect {
            team_id,
            archive_workspace_id,
            archive_channel_id,
            oldest,
            interval_seconds,
            overlap_seconds,
            once,
            max_cycles,
            ..
        } = cli.command
        else {
            panic!("parsed command is slack-collect");
        };
        validate_cycle_bounds(once, max_cycles).expect("CLI cycle bounds");
        ParsedCollectorCli {
            team_id,
            workspace_id: Uuid::parse_str(&archive_workspace_id).unwrap(),
            channel_id: Uuid::parse_str(&archive_channel_id).unwrap(),
            bootstrap_start: parse_oldest(oldest.as_deref())
                .expect("valid --oldest")
                .expect("explicit test bootstrap bound"),
            config: build_collector_config(interval_seconds, overlap_seconds)
                .expect("bounded CLI interval and overlap"),
            once,
            max_cycles,
        }
    }

    fn test_target(cli: &ParsedCollectorCli) -> CollectorTarget {
        CollectorTarget::new(
            cli.workspace_id,
            cli.channel_id,
            cli.team_id.clone(),
            archive_sources::APPROVED_CHANNEL_ID,
        )
        .expect("fixed allowlisted synthetic collector target")
    }

    fn test_executor<S>(
        store: &PgStore,
        source: S,
        target: &CollectorTarget,
        fence: CollectorFence,
    ) -> SlackCollectorExecutor<S> {
        let mapping = ImportMapping::single(
            target.workspace_id(),
            target.channel_id(),
            target.team_id(),
            target.slack_channel_id(),
        )
        .expect("single fixed-source import mapping");
        SlackCollectorExecutor::new(store.clone(), source, target.clone(), fence, mapping)
    }

    async fn connect_collector_test_db(migrate: bool) -> CollectorTestDb {
        require_d0_mode().expect("SLACKLOGGER_MODE=d0");
        let owner_url = std::env::var("TEST_DATABASE_URL")
            .expect("dedicated synthetic test owner URL is configured");
        let app_url = std::env::var("TEST_APP_DATABASE_URL")
            .expect("dedicated synthetic test app URL is configured");
        assert_dedicated_pg17_test_database_pair(&owner_url, &app_url);
        let owner = connect(&owner_url, crate::DatabaseRole::MigrationOwner)
            .await
            .expect("dedicated synthetic test owner connection");
        if migrate {
            PgStore::migrate(&owner)
                .await
                .expect("migrate only the dedicated synthetic test database");
        }
        let app_pool = connect(&app_url, crate::DatabaseRole::Application)
            .await
            .expect("dedicated synthetic test app connection");
        let store =
            PgStore::new(app_pool, TEST_CURSOR_KEY.to_vec()).expect("synthetic test cursor key");
        CollectorTestDb { owner, store }
    }

    fn assert_dedicated_pg17_test_database_pair(owner_url: &str, app_url: &str) {
        let owner = sqlx::postgres::PgConnectOptions::from_str(owner_url)
            .expect("owner URL parses for exact synthetic PG17 guard");
        let app = sqlx::postgres::PgConnectOptions::from_str(app_url)
            .expect("app URL parses for exact synthetic PG17 guard");
        assert!(
            owner.get_socket().is_none()
                && app.get_socket().is_none()
                && owner.get_host() == "127.0.0.1"
                && app.get_host() == "127.0.0.1"
                && owner.get_port() == 55433
                && app.get_port() == 55433
                && owner.get_database() == Some("slacklogger_tde_test")
                && app.get_database() == Some("slacklogger_tde_test")
                && owner.get_username() == "slacklogger_owner"
                && app.get_username() == "slacklogger_app",
            "runtime integration test requires exact private PG17 TDE test DB roles"
        );
    }

    async fn seed_test_workspace(owner: &PgPool) -> Uuid {
        let workspace_id = Uuid::new_v4();
        sqlx::query(
            "INSERT INTO workspaces (id, slack_team_id, display_name, state)
             VALUES ($1, 'T_SYN_A', 'synthetic collector CLI test', 'enabled')",
        )
        .bind(workspace_id)
        .execute(owner)
        .await
        .expect("seed synthetic collector workspace");
        workspace_id
    }

    async fn seed_test_target(owner: &PgPool, workspace_id: Uuid) -> (Uuid, CollectorTarget) {
        let channel_id = Uuid::new_v4();
        sqlx::query(
            "INSERT INTO channels
                (id, workspace_id, slack_channel_id, name, kind, archived, collected)
             VALUES ($1, $2, $3, 'collector-cli-test', 'public', false, true)",
        )
        .bind(channel_id)
        .bind(workspace_id)
        .bind(archive_sources::APPROVED_CHANNEL_ID)
        .execute(owner)
        .await
        .expect("seed fixed synthetic collector channel");
        sqlx::query(
            "INSERT INTO collection_targets (workspace_id, channel_id, approved_scope, enabled)
             VALUES ($1, $2, 'messages', true)",
        )
        .bind(workspace_id)
        .bind(channel_id)
        .execute(owner)
        .await
        .expect("seed enabled synthetic collector target");
        let target = CollectorTarget::new(
            workspace_id,
            channel_id,
            "T_SYN_A",
            archive_sources::APPROVED_CHANNEL_ID,
        )
        .expect("fixed synthetic collector target");
        (channel_id, target)
    }

    async fn assert_test_target_mapping(
        store: &PgStore,
        cli: &ParsedCollectorCli,
    ) -> CollectorTarget {
        let target = test_target(cli);
        validate_slack_import_target_in_db(store, cli.workspace_id, cli.channel_id, &cli.team_id)
            .await
            .expect("production target DB guard accepts only the fixed allowlist mapping");
        target
    }

    async fn message_count(store: &PgStore, target: &CollectorTarget, ts: &str) -> i64 {
        sqlx::query_scalar(
            "SELECT count(*) FROM messages
             WHERE workspace_id = $1 AND channel_id = $2 AND source_ts = $3",
        )
        .bind(target.workspace_id())
        .bind(target.channel_id())
        .bind(ts)
        .fetch_one(store.pool())
        .await
        .expect("count only the synthetic test message")
    }

    async fn checkpoint_state(
        store: &PgStore,
        target: &CollectorTarget,
        checkpoint_key: &str,
    ) -> (Option<String>, String) {
        let row = sqlx::query(
            "SELECT next_cursor, state FROM ingest_checkpoints
             WHERE workspace_id = $1 AND channel_id = $2 AND checkpoint_key = $3",
        )
        .bind(target.workspace_id())
        .bind(target.channel_id())
        .bind(checkpoint_key)
        .fetch_one(store.pool())
        .await
        .expect("read only the synthetic import checkpoint");
        (
            row.try_get("next_cursor")
                .expect("checkpoint cursor column"),
            row.try_get("state").expect("checkpoint state column"),
        )
    }

    async fn delete_test_workspace(owner: &PgPool, workspace_id: Uuid) {
        sqlx::query("DELETE FROM workspaces WHERE id = $1")
            .bind(workspace_id)
            .execute(owner)
            .await
            .expect("remove only the generated synthetic test workspace");
    }

    fn child_test_command(
        mode: &str,
        target: &CollectorTarget,
        capture_stdout: bool,
    ) -> tokio::process::Command {
        let executable = std::env::current_exe().expect("current Rust test-binary path");
        let mut command = tokio::process::Command::new(executable);
        command
            .args([
                "--exact",
                "collector_runtime::tests::collector_cli_test_child",
                "--nocapture",
                "--test-threads=1",
            ])
            .env(TEST_CHILD_MODE_ENV, mode)
            .env(TEST_WORKSPACE_ENV, target.workspace_id().to_string())
            .env(TEST_CHANNEL_ENV, target.channel_id().to_string())
            .env_remove(crate::SLACK_TOKEN_ENV)
            .env_remove(crate::SLACK_TOKEN_FILE_ENV)
            .env_remove("DATABASE_URL")
            .env_remove("MIGRATION_DATABASE_URL")
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        if capture_stdout {
            command.stdout(Stdio::piped());
        } else {
            command.stdout(Stdio::null());
        }
        command
    }

    async fn run_child_test(mode: &str, target: &CollectorTarget) {
        let mut command = child_test_command(mode, target, true);
        command.stderr(Stdio::piped());
        let child = command
            .spawn()
            .expect("spawn bounded Rust test-binary child");
        let output = tokio::time::timeout(Duration::from_secs(30), child.wait_with_output())
            .await
            .expect("bounded Rust test-binary child exit")
            .expect("read Rust test-binary child output");
        let diagnostics = [output.stdout, output.stderr]
            .concat()
            .split(|byte| *byte == b'\n')
            .filter_map(|line| std::str::from_utf8(line).ok())
            .filter_map(|line| {
                if let Some((thread, location)) = line.split_once(" panicked at ") {
                    let location = location.split(':').take(3).collect::<Vec<_>>().join(":");
                    Some(format!("{thread} panicked at {location}:"))
                } else if line.contains("two successful synthetic CLI cycles") {
                    let category = ["SourceFailure", "ImportFailure", "Cancelled"]
                        .into_iter()
                        .find(|category| line.contains(category))
                        .unwrap_or("unknown");
                    Some(format!(
                        "collector child cycles failure category={category}"
                    ))
                } else if line.contains("FAILED")
                    || line.contains("test result:")
                    || line.contains("collector-cli-test:")
                {
                    Some(line.to_owned())
                } else {
                    None
                }
            })
            .take(8)
            .collect::<Vec<_>>()
            .join(" | ");
        assert!(
            output.status.success(),
            "synthetic collector child test failed in mode {mode}; safe diagnostics: {diagnostics}"
        );
    }

    async fn run_signal_child(mode: &str, target: &CollectorTarget, marker: &str) {
        let mut child = child_test_command(mode, target, true)
            .spawn()
            .expect("spawn bounded Rust signal-test child");
        let stdout = child.stdout.take().expect("captured child test output");
        let (marker_tx, marker_rx) = tokio::sync::oneshot::channel();
        let marker = marker.to_owned();
        let reader = tokio::spawn(async move {
            let mut lines = BufReader::new(stdout).lines();
            let mut marker_tx = Some(marker_tx);
            while let Ok(Some(line)) = lines.next_line().await {
                if line.contains(&marker)
                    && let Some(sender) = marker_tx.take()
                {
                    let _ = sender.send(());
                }
            }
        });
        tokio::time::timeout(Duration::from_secs(30), marker_rx)
            .await
            .expect("signal-test child reached bounded readiness marker")
            .expect("signal-test child output reader remained active");
        // Let Tokio poll and register its process signal listener before
        // injecting SIGINT; the child remains inside the indicated wait.
        tokio::time::sleep(Duration::from_millis(100)).await;
        let pid = child.id().expect("signal-test child process id");
        // SAFETY: pid is the child process spawned above; no unrelated PID is targeted.
        let signal_result = unsafe { libc::kill(pid as libc::pid_t, libc::SIGINT) };
        assert_eq!(signal_result, 0, "deliver SIGINT only to the test child");
        let status = tokio::time::timeout(Duration::from_secs(30), child.wait())
            .await
            .expect("SIGINT child exits within the bound")
            .expect("read SIGINT child status");
        reader.await.expect("drain child output to EOF");
        assert!(
            status.success(),
            "synthetic SIGINT child test failed in mode {mode}"
        );
    }

    fn parsed_cli_for_child(mode: &str, target: &CollectorTarget) -> ParsedCollectorCli {
        let extras: &[&str] = match mode {
            "cycles" => &["--max-cycles", "2"],
            "once" => &["--once"],
            "failure" | "restart" | "fence" => &["--max-cycles", "1"],
            "sigint-import" | "sigint-sleep" => &[],
            _ => panic!("unknown synthetic child mode"),
        };
        parse_test_collector_cli(target.workspace_id(), target.channel_id(), extras)
    }

    #[tokio::test]
    #[ignore = "requires the new isolated synthetic PG17 test database; run by the sole WSL owner"]
    async fn collector_cli_runtime_entrypoint_runs_cycles_restart_fence_and_sigint() {
        let mut db = connect_collector_test_db(true).await;
        let mut workspace = seed_test_workspace(&db.owner).await;

        let (channel, cycles_target) = seed_test_target(&db.owner, workspace).await;
        let cycles_cli = parse_test_collector_cli(workspace, channel, &["--max-cycles", "2"]);
        assert!(!cycles_cli.once);
        assert_eq!(cycles_cli.max_cycles, Some(2));
        assert_eq!(cycles_cli.config.interval(), Duration::from_secs(1));
        assert_eq!(cycles_cli.config.overlap(), Duration::from_secs(600));
        assert_test_target_mapping(&db.store, &cycles_cli).await;
        run_child_test("cycles", &cycles_target).await;
        let cycles_session = db
            .store
            .acquire_collector_session(&cycles_target)
            .await
            .expect("reopen generated two-cycle target");
        let cycles_state = db
            .store
            .load(&cycles_target, cycles_session.fence())
            .await
            .expect("read two-cycle target state")
            .expect("two-cycle state persisted");
        assert_eq!(
            cycles_state.watermark().map(SlackTs::as_str),
            Some("1700000601.000000")
        );
        assert!(cycles_state.pending_window().is_none());
        assert_eq!(
            message_count(&db.store, &cycles_target, "1700000590.000001").await,
            1,
            "overlap replay imported the same synthetic message only once"
        );
        cycles_session
            .release()
            .await
            .expect("release two-cycle verification session");

        run_child_test("once", &cycles_target).await;
        let once_session = db
            .store
            .acquire_collector_session(&cycles_target)
            .await
            .expect("reopen generated once target");
        let once_state = db
            .store
            .load(&cycles_target, once_session.fence())
            .await
            .expect("read bounded once state")
            .expect("once state persisted");
        assert_eq!(
            once_state.watermark().map(SlackTs::as_str),
            Some("1700000602.000000")
        );
        assert!(once_state.pending_window().is_none());
        assert_eq!(
            message_count(&db.store, &cycles_target, "1700000590.000001").await,
            1
        );
        once_session
            .release()
            .await
            .expect("release bounded once verification session");

        delete_test_workspace(&db.owner, workspace).await;
        workspace = seed_test_workspace(&db.owner).await;
        let (channel, restart_target) = seed_test_target(&db.owner, workspace).await;
        let restart_cli = parse_test_collector_cli(workspace, channel, &["--max-cycles", "1"]);
        assert_test_target_mapping(&db.store, &restart_cli).await;
        run_child_test("failure", &restart_target).await;
        let failed_session = db
            .store
            .acquire_collector_session(&restart_target)
            .await
            .expect("acquire target after failed CLI process exited");
        let pending = db
            .store
            .load(&restart_target, failed_session.fence())
            .await
            .expect("read failed-cycle collector state")
            .expect("reserved window survived failed process");
        let pending_window = pending
            .pending_window()
            .expect("failed source keeps its exact window pending")
            .clone();
        assert!(pending.watermark().is_none());
        assert_eq!(pending_window.latest().as_str(), TEST_FIRST_WINDOW_END);
        assert_eq!(
            checkpoint_state(&db.store, &restart_target, pending_window.scope_key()).await,
            (Some(TEST_PAGE_CURSOR.to_owned()), "active".to_owned()),
            "the first page committed its resume cursor before source failure"
        );
        assert_eq!(
            message_count(&db.store, &restart_target, "1700000590.000001").await,
            1
        );
        failed_session
            .release()
            .await
            .expect("release after reading failure checkpoint");

        run_child_test("restart", &restart_target).await;
        let restarted_session = db
            .store
            .acquire_collector_session(&restart_target)
            .await
            .expect("acquire target after restarted CLI process exited");
        let restarted = db
            .store
            .load(&restart_target, restarted_session.fence())
            .await
            .expect("read restarted collector state")
            .expect("restarted state persists");
        assert_eq!(restarted.watermark(), Some(pending_window.latest()));
        assert!(restarted.pending_window().is_none());
        assert_eq!(
            checkpoint_state(&db.store, &restart_target, pending_window.scope_key()).await,
            (None, "complete".to_owned())
        );
        assert_eq!(
            message_count(&db.store, &restart_target, "1700000590.000001").await,
            1
        );
        assert_eq!(
            message_count(&db.store, &restart_target, "1700000591.000001").await,
            1
        );
        restarted_session
            .release()
            .await
            .expect("release restarted target session");

        delete_test_workspace(&db.owner, workspace).await;
        workspace = seed_test_workspace(&db.owner).await;
        let (channel, fence_target) = seed_test_target(&db.owner, workspace).await;
        let fence_cli = parse_test_collector_cli(workspace, channel, &["--max-cycles", "1"]);
        assert_test_target_mapping(&db.store, &fence_cli).await;
        let held_session = db
            .store
            .acquire_collector_session(&fence_target)
            .await
            .expect("first synthetic CLI instance owns target fence");
        let first_epoch = held_session.fence().epoch();
        run_child_test("fence", &fence_target).await;
        held_session
            .release()
            .await
            .expect("release first synthetic instance");
        let next_session = db
            .store
            .acquire_collector_session(&fence_target)
            .await
            .expect("second instance may acquire only after release");
        assert!(next_session.fence().epoch() > first_epoch);
        next_session
            .release()
            .await
            .expect("release post-fence synthetic instance");

        delete_test_workspace(&db.owner, workspace).await;
        workspace = seed_test_workspace(&db.owner).await;
        let (channel, interrupt_target) = seed_test_target(&db.owner, workspace).await;
        let interrupt_cli = parse_test_collector_cli(workspace, channel, &[]);
        assert_test_target_mapping(&db.store, &interrupt_cli).await;
        run_signal_child(
            "sigint-import",
            &interrupt_target,
            "import-blocked-after-checkpoint",
        )
        .await;
        let interrupted_session = db
            .store
            .acquire_collector_session(&interrupt_target)
            .await
            .expect("SIGINT during import released the target session lock");
        let interrupted_state = db
            .store
            .load(&interrupt_target, interrupted_session.fence())
            .await
            .expect("read SIGINT-import state")
            .expect("SIGINT-import reservation remains durable");
        let interrupted_window = interrupted_state
            .pending_window()
            .expect("SIGINT during page import preserves pending window")
            .clone();
        assert!(interrupted_state.watermark().is_none());
        assert_eq!(
            checkpoint_state(&db.store, &interrupt_target, interrupted_window.scope_key()).await,
            (Some(TEST_PAGE_CURSOR.to_owned()), "active".to_owned())
        );
        interrupted_session
            .release()
            .await
            .expect("release post-import-SIGINT verification session");

        delete_test_workspace(&db.owner, workspace).await;
        workspace = seed_test_workspace(&db.owner).await;
        let (channel, sleep_target) = seed_test_target(&db.owner, workspace).await;
        let sleep_cli = parse_test_collector_cli(workspace, channel, &[]);
        assert_test_target_mapping(&db.store, &sleep_cli).await;
        run_signal_child("sigint-sleep", &sleep_target, "sleep-started").await;
        let sleep_session = db
            .store
            .acquire_collector_session(&sleep_target)
            .await
            .expect("SIGINT during sleep released the target session lock");
        let sleep_state = db
            .store
            .load(&sleep_target, sleep_session.fence())
            .await
            .expect("read SIGINT-sleep state")
            .expect("completed sleep-cycle state remains durable");
        assert!(sleep_state.pending_window().is_none());
        assert!(sleep_state.watermark().is_some());
        sleep_session
            .release()
            .await
            .expect("release post-sleep-SIGINT verification session");

        delete_test_workspace(&db.owner, workspace).await;
    }

    #[tokio::test]
    async fn collector_cli_test_child() {
        let Ok(mode) = std::env::var(TEST_CHILD_MODE_ENV) else {
            return;
        };
        let workspace_id = Uuid::parse_str(
            &std::env::var(TEST_WORKSPACE_ENV).expect("synthetic child workspace identifier"),
        )
        .expect("valid synthetic child workspace identifier");
        let channel_id = Uuid::parse_str(
            &std::env::var(TEST_CHANNEL_ENV).expect("synthetic child channel identifier"),
        )
        .expect("valid synthetic child channel identifier");
        let cli = parsed_cli_for_child(
            &mode,
            &CollectorTarget::new(
                workspace_id,
                channel_id,
                "T_SYN_A",
                archive_sources::APPROVED_CHANNEL_ID,
            )
            .expect("fixed target values passed by the parent test"),
        );
        let db = connect_collector_test_db(false).await;
        let target = assert_test_target_mapping(&db.store, &cli).await;

        if mode == "fence" {
            assert!(matches!(
                db.store.acquire_collector_session(&target).await,
                Err(ArchiveError::Conflict)
            ));
            println!("collector-cli-test: second-instance-fenced");
            return;
        }

        let session = db
            .store
            .acquire_collector_session(&target)
            .await
            .expect("synthetic CLI process acquired target session");
        let fence = session.fence();
        let mut state_store = db.store.clone();

        match mode.as_str() {
            "cycles" => {
                let payload = test_message_payload("1700000590.000001");
                let source = archive_sources::MockSlackSource::new([
                    archive_sources::MockReply::page(None, payload.clone(), None),
                    archive_sources::MockReply::page(None, empty_history_payload(), None),
                    archive_sources::MockReply::page(None, payload, None),
                    archive_sources::MockReply::page(None, empty_history_payload(), None),
                ]);
                let mut executor = test_executor(&db.store, source, &target, fence);
                let mut hooks = VirtualRuntimeHooks {
                    times: VecDeque::from([
                        SlackTs::parse(TEST_FIRST_WINDOW_END).unwrap(),
                        SlackTs::parse("1700000601.000000").unwrap(),
                    ]),
                    sleeps: Vec::new(),
                };
                assert_eq!(
                    run_collector_loop(
                        &mut state_store,
                        &mut executor,
                        &target,
                        cli.config.clone(),
                        cli.bootstrap_start.clone(),
                        fence,
                        cli.once,
                        cli.max_cycles,
                        &mut hooks,
                    )
                    .await
                    .expect("two successful synthetic CLI cycles"),
                    2
                );
                assert_eq!(hooks.sleeps, [Duration::from_secs(1)]);
                let requests = executor.source.requests();
                assert_eq!(requests.len(), 4);
                assert_late_reply_scan(&requests[1], &requests[0]);
                assert_late_reply_scan(&requests[3], &requests[2]);
                for (request, expected_latest) in [&requests[0], &requests[2]]
                    .into_iter()
                    .zip([TEST_FIRST_WINDOW_END, "1700000601.000000"])
                {
                    assert_eq!(request.channel_id, archive_sources::APPROVED_CHANNEL_ID);
                    let archive_sources::SourceRequestKind::History {
                        oldest,
                        latest,
                        inclusive,
                    } = &request.kind
                    else {
                        panic!("collector cycle uses history requests");
                    };
                    assert_eq!(oldest.as_ref().unwrap().as_str(), TEST_BOOTSTRAP_START);
                    assert_eq!(latest.as_ref().unwrap().as_str(), expected_latest);
                    assert!(!inclusive);
                }
                assert_eq!(
                    state_store
                        .load(&target, fence)
                        .await
                        .expect("reload two-cycle state")
                        .unwrap()
                        .watermark()
                        .map(SlackTs::as_str),
                    Some("1700000601.000000")
                );
                assert_eq!(
                    message_count(&db.store, &target, "1700000590.000001").await,
                    1
                );
                session.release().await.expect("release two-cycle session");
            }
            "once" => {
                assert!(cli.once);
                let source = archive_sources::MockSlackSource::new([
                    archive_sources::MockReply::page(
                        None,
                        test_message_payload("1700000590.000001"),
                        None,
                    ),
                    archive_sources::MockReply::page(None, empty_history_payload(), None),
                ]);
                let mut executor = test_executor(&db.store, source, &target, fence);
                let mut hooks = VirtualRuntimeHooks {
                    times: VecDeque::from([SlackTs::parse("1700000602.000000").unwrap()]),
                    sleeps: Vec::new(),
                };
                assert_eq!(
                    run_collector_loop(
                        &mut state_store,
                        &mut executor,
                        &target,
                        cli.config.clone(),
                        cli.bootstrap_start.clone(),
                        fence,
                        cli.once,
                        cli.max_cycles,
                        &mut hooks,
                    )
                    .await
                    .expect("--once executes one real synthetic collector cycle"),
                    1
                );
                assert!(hooks.sleeps.is_empty());
                assert_eq!(executor.source.requests().len(), 2);
                let requests = executor.source.requests();
                assert_late_reply_scan(&requests[1], &requests[0]);
                assert_eq!(
                    state_store
                        .load(&target, fence)
                        .await
                        .expect("reload --once state")
                        .unwrap()
                        .watermark()
                        .map(SlackTs::as_str),
                    Some("1700000602.000000")
                );
                assert_eq!(
                    message_count(&db.store, &target, "1700000590.000001").await,
                    1
                );
                session.release().await.expect("release --once session");
            }
            "failure" => {
                let source = archive_sources::MockSlackSource::new([
                    archive_sources::MockReply::page(
                        None,
                        test_message_payload("1700000590.000001"),
                        Some(TEST_PAGE_CURSOR.to_owned()),
                    ),
                    archive_sources::MockReply::mid_stream_failure(),
                ]);
                let mut executor = test_executor(&db.store, source, &target, fence);
                let mut hooks = VirtualRuntimeHooks {
                    times: VecDeque::from([SlackTs::parse(TEST_FIRST_WINDOW_END).unwrap()]),
                    sleeps: Vec::new(),
                };
                assert!(matches!(
                    run_collector_loop(
                        &mut state_store,
                        &mut executor,
                        &target,
                        cli.config.clone(),
                        cli.bootstrap_start.clone(),
                        fence,
                        cli.once,
                        cli.max_cycles,
                        &mut hooks,
                    )
                    .await,
                    Err(CliError::Runtime(
                        "collector cycle failed; the reserved window remains resumable"
                    ))
                ));
                let state = state_store
                    .load(&target, fence)
                    .await
                    .expect("load post-failure state")
                    .expect("failed cycle leaves state row");
                let window = state
                    .pending_window()
                    .expect("failed cycle window remains pending");
                assert!(state.watermark().is_none());
                assert_eq!(window.latest().as_str(), TEST_FIRST_WINDOW_END);
                assert_eq!(
                    checkpoint_state(&db.store, &target, window.scope_key()).await,
                    (Some(TEST_PAGE_CURSOR.to_owned()), "active".to_owned())
                );
                assert_eq!(
                    message_count(&db.store, &target, "1700000590.000001").await,
                    1
                );
                session
                    .release()
                    .await
                    .expect("release failed collector process");
            }
            "restart" => {
                let before = state_store
                    .load(&target, fence)
                    .await
                    .expect("load pending state before restart")
                    .expect("pending state survived former process exit");
                let window = before
                    .pending_window()
                    .expect("restart resumes existing reserved window")
                    .clone();
                assert!(before.watermark().is_none());
                assert_eq!(window.latest().as_str(), TEST_FIRST_WINDOW_END);
                assert_eq!(
                    checkpoint_state(&db.store, &target, window.scope_key()).await,
                    (Some(TEST_PAGE_CURSOR.to_owned()), "active".to_owned())
                );
                let source = archive_sources::MockSlackSource::new([
                    archive_sources::MockReply::page(
                        Some(TEST_PAGE_CURSOR.to_owned()),
                        test_message_payload("1700000591.000001"),
                        None,
                    ),
                    archive_sources::MockReply::page(None, empty_history_payload(), None),
                ]);
                let mut executor = test_executor(&db.store, source, &target, fence);
                let mut hooks = VirtualRuntimeHooks {
                    times: VecDeque::from([SlackTs::parse("1700001200.000000").unwrap()]),
                    sleeps: Vec::new(),
                };
                assert_eq!(
                    run_collector_loop(
                        &mut state_store,
                        &mut executor,
                        &target,
                        cli.config.clone(),
                        cli.bootstrap_start.clone(),
                        fence,
                        cli.once,
                        cli.max_cycles,
                        &mut hooks,
                    )
                    .await
                    .expect("restart retries the exact pending scope"),
                    1
                );
                assert_eq!(executor.source.requests().len(), 2);
                assert_eq!(
                    executor.source.requests()[0].cursor.as_deref(),
                    Some(TEST_PAGE_CURSOR)
                );
                let requests = executor.source.requests();
                assert_late_reply_scan(&requests[1], &requests[0]);
                let after = state_store
                    .load(&target, fence)
                    .await
                    .expect("load completed retry state")
                    .expect("retry retains target state row");
                assert_eq!(after.watermark(), Some(window.latest()));
                assert!(after.pending_window().is_none());
                assert_eq!(
                    checkpoint_state(&db.store, &target, window.scope_key()).await,
                    (None, "complete".to_owned())
                );
                assert_eq!(
                    message_count(&db.store, &target, "1700000590.000001").await,
                    1
                );
                assert_eq!(
                    message_count(&db.store, &target, "1700000591.000001").await,
                    1
                );
                session
                    .release()
                    .await
                    .expect("release restarted collector process");
            }
            "sigint-import" => {
                let source = BlockingAfterFirstPageSource {
                    first_page: Some(test_message_payload("1700000590.000001")),
                };
                let mut executor = test_executor(&db.store, source, &target, fence);
                let mut hooks = SignalRuntimeHooks {
                    announce_sleep: false,
                };
                assert_eq!(
                    run_collector_loop(
                        &mut state_store,
                        &mut executor,
                        &target,
                        cli.config.clone(),
                        cli.bootstrap_start.clone(),
                        fence,
                        cli.once,
                        cli.max_cycles,
                        &mut hooks,
                    )
                    .await
                    .expect("SIGINT cancels the active import and exits cleanly"),
                    0
                );
                let pending = state_store
                    .load(&target, fence)
                    .await
                    .expect("read SIGINT-import state")
                    .expect("reserved state survives active-import cancellation");
                let window = pending
                    .pending_window()
                    .expect("active-import SIGINT keeps its exact pending scope")
                    .clone();
                assert!(pending.watermark().is_none());
                assert_eq!(
                    checkpoint_state(&db.store, &target, window.scope_key()).await,
                    (Some(TEST_PAGE_CURSOR.to_owned()), "active".to_owned())
                );
                assert_eq!(
                    message_count(&db.store, &target, "1700000590.000001").await,
                    1
                );
                session
                    .release()
                    .await
                    .expect("release after active-import SIGINT");
                let replacement = db
                    .store
                    .acquire_collector_session(&target)
                    .await
                    .expect("SIGINT released advisory session lock");
                assert!(replacement.fence().epoch() > fence.epoch());
                replacement
                    .release()
                    .await
                    .expect("release replacement after active-import SIGINT");
            }
            "sigint-sleep" => {
                let source = archive_sources::MockSlackSource::new([
                    archive_sources::MockReply::page(
                        None,
                        test_message_payload("1700000590.000001"),
                        None,
                    ),
                    archive_sources::MockReply::page(None, empty_history_payload(), None),
                ]);
                let mut executor = test_executor(&db.store, source, &target, fence);
                let mut hooks = SignalRuntimeHooks {
                    announce_sleep: true,
                };
                assert_eq!(
                    run_collector_loop(
                        &mut state_store,
                        &mut executor,
                        &target,
                        cli.config.clone(),
                        cli.bootstrap_start.clone(),
                        fence,
                        cli.once,
                        cli.max_cycles,
                        &mut hooks,
                    )
                    .await
                    .expect("SIGINT during interval sleep exits cleanly"),
                    1
                );
                let completed = state_store
                    .load(&target, fence)
                    .await
                    .expect("read SIGINT-sleep state")
                    .expect("completed cycle remains durable");
                assert!(completed.watermark().is_some());
                assert!(completed.pending_window().is_none());
                session
                    .release()
                    .await
                    .expect("release after interval-sleep SIGINT");
                let replacement = db
                    .store
                    .acquire_collector_session(&target)
                    .await
                    .expect("sleep SIGINT released advisory session lock");
                assert!(replacement.fence().epoch() > fence.epoch());
                replacement
                    .release()
                    .await
                    .expect("release replacement after sleep SIGINT");
            }
            _ => panic!("unknown synthetic child test mode"),
        }
    }
}
