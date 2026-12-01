//! Explicit, pinned, ordinary-public collection; never channel discovery.
//!
//! The scheduler holds at most one target session. Each turn reloads the
//! existing fenced state, reserves its exact window durably, and yields after
//! bounded page requests. A yield is an interrupted attempt, not completion.
//! Browser membership and legacy k22 admission remain separate and unchanged.

use std::{
    collections::HashSet,
    ffi::CString,
    fs::File,
    io::Read,
    os::{
        fd::{AsRawFd, FromRawFd},
        unix::{ffi::OsStrExt, fs::MetadataExt},
    },
    path::{Component, Path},
    str::FromStr,
    sync::Arc,
    time::Duration,
};

use archive_adapters::{PgStore, PublicCollectorAdmission, slack_budget::PgSlackRequestBudget};
use archive_core::slack_budget::{SlackBudgetScope, SlackMethodPolicy, SlackRequestBudget};
use archive_core::{
    ArchiveError, ImportPageMetadata, ImportScope, ImportScopeLink, ImportSourcePageState,
    IngestPage, SlackTs,
    public_collection::{PublicChannelKind, PublicCollectionPlan, PublicTargetBinding},
};
use archive_sources::{
    CollectorConfig, CollectorCycleGate, CollectorCycleResult, CollectorExecutionError,
    CollectorRunError, CollectorStateStore, CollectorTarget, CollectorWindowExecutor,
    ImportCommitOutcome, ImportMapping, ImportParser, ImportStore,
    PUBLIC_COLLECTOR_PARSER_REVISION, PendingWindow, PrivateChannelAdmission, SlackApiConfig,
    SlackHttpClient, SlackSource, SlackWebApiSource, SourceError, SourcePage, SourceRequest,
    StoreError, WindowCompletion,
};
use async_trait::async_trait;
use chrono::Utc;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use sqlx::{
    ConnectOptions, PgPool, Row,
    postgres::{PgConnectOptions, PgPoolOptions},
};
use uuid::Uuid;

use crate::{
    CliError,
    collector_runtime::{CollectorTransport, map_import_failure, map_source_failure},
};

pub(super) const MODE: &str = "production-public-collector";
const METADATA_LIMIT: usize = 2 * 1024 * 1024;
const MAX_ROUNDS: u32 = 100_000;
/// Upper bound for `--reissue-blocked-observation` in one start.
const MAX_REISSUED_OBSERVATION_TARGETS: usize = 32;
const MAX_TURNS: usize = 1;
/// Upper bound of `page_requests_per_turn`: data requests (history pages and
/// thread replies) one turn may issue. Pacing between requests of one method
/// is `method_minimum_intervals_ms`, between turns `minimum_turn_gap_seconds`.
/// Slack rates internal (customer-built) apps at Tier 3, 50+ requests per
/// minute per method; ten requests per turn at a 10 s gap stays far below.
const MAX_PAGE_REQUESTS: u32 = 10;
/// Lower bound of `minimum_turn_gap_seconds` and therefore of
/// `continuation_gap_seconds`.
const MIN_TURN_GAP_SECONDS: u64 = 10;
/// Upper bound of `turn_timeout_seconds`; several requests per turn need room.
const MAX_TURN_TIMEOUT_SECONDS: u64 = 180;
// The generic legacy recovery clears the cursor and replays the first page.
// With one data request per turn that can loop forever when every cursor expires
// before its next turn. Public collection holds that exact scope instead; a
// timestamp/segment receipt recovery requires a separately reviewed store API.
const PUBLIC_CURSOR_RECOVERIES: u32 = 0;
// Observation keeps priority, but a continuously due observation backlog must
// not starve historical backfill. After this many consecutive observation turns,
// one eligible backfill turn runs. Observation delay is bounded by one backfill
// turn per this many observation turns (at most about 20% of turns).
const OBSERVATION_TURNS_BEFORE_BACKFILL: u64 = 4;

#[path = "public_collector_schedule.rs"]
mod schedule;
use schedule::{PERIOD_MICROS, PERIOD_SECONDS, PhaseGrid, SchedulePolicy, ScheduleState};

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct PublicCollectorWindows {
    pub version: u32,
    pub plan_sha256: String,
    pub workspace_slug: String,
    pub interval_seconds: u64,
    pub schedule_epoch: SlackTs,
    pub minimum_turn_gap_seconds: u64,
    pub continuation_gap_seconds: u64,
    pub overlap_seconds: u64,
    /// Idle scheduling poll only, NEVER the per-channel acquisition frequency.
    pub round_interval_seconds: u64,
    pub max_turns_per_round: usize,
    pub page_requests_per_turn: u32,
    pub turn_timeout_seconds: u64,
    /// Explicit scheduling spacings in SlackMethod::ALL order, not claimed quotas.
    pub method_minimum_intervals_ms: [u64; 8],
    pub targets: Vec<PublicTargetWindow>,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct PublicTargetWindow {
    pub channel_id: Uuid,
    /// Staging is explicit within the same full pinned set; phase rank is never
    /// recomputed from only enabled channels. This does not enable DB targets.
    pub enabled: bool,
    pub bootstrap_start: SlackTs,
    pub observation_start: Option<SlackTs>,
    pub backfill: Option<PublicBackfillWindow>,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct PublicBackfillWindow {
    pub oldest: SlackTs,
    pub latest: SlackTs,
}

fn rejected() -> CliError {
    CliError::Config("public collector admission rejected")
}

fn hash(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn sha_ok(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn ts_from_micros(micros: i64) -> Result<SlackTs, CliError> {
    if micros < 0 {
        return Err(rejected());
    }
    SlackTs::parse(&format!("{}.{:06}", micros / 1_000_000, micros % 1_000_000))
        .map_err(|_| rejected())
}

fn wall_clock() -> Result<SlackTs, CliError> {
    ts_from_micros(Utc::now().timestamp_micros())
}

impl PublicCollectorWindows {
    pub(super) fn validate(
        &self,
        plan: &PublicCollectionPlan,
        plan_sha: &str,
    ) -> Result<(), CliError> {
        plan.validate().map_err(|_| rejected())?;
        if self.version != 2
            || !sha_ok(plan_sha)
            || self.plan_sha256 != plan_sha
            || self.interval_seconds != PERIOD_SECONDS as u64
            || !(1..=3600).contains(&self.overlap_seconds)
            || !(5..=60).contains(&self.round_interval_seconds)
            || !(MIN_TURN_GAP_SECONDS..=3600).contains(&self.minimum_turn_gap_seconds)
            || self.minimum_turn_gap_seconds > self.interval_seconds / plan.targets.len() as u64
            || !(self.minimum_turn_gap_seconds..=3600).contains(&self.continuation_gap_seconds)
            || !(1..=MAX_TURNS).contains(&self.max_turns_per_round)
            || !(1..=MAX_PAGE_REQUESTS).contains(&self.page_requests_per_turn)
            || !(1..=MAX_TURN_TIMEOUT_SECONDS).contains(&self.turn_timeout_seconds)
            || self
                .method_minimum_intervals_ms
                .iter()
                .any(|ms| *ms == 0 || *ms > 3_600_000)
            || self.targets.len() != plan.targets.len()
        {
            return Err(rejected());
        }
        SlackMethodPolicy::new(self.method_minimum_intervals_ms).map_err(|_| rejected())?;
        PhaseGrid::new(
            self.schedule_epoch.micros(),
            plan.targets.len() - 1,
            plan.targets.len(),
            true,
        )?;
        let mut seen = HashSet::new();
        for window in &self.targets {
            let binding = plan
                .targets
                .iter()
                .find(|b| b.channel_id == window.channel_id)
                .ok_or_else(rejected)?;
            if !seen.insert(window.channel_id)
                || (window.observation_start.is_none() && window.backfill.is_none())
                || window
                    .observation_start
                    .as_ref()
                    .is_some_and(|start| start < &window.bootstrap_start)
                || window.backfill.as_ref().is_some_and(|b| {
                    b.oldest < window.bootstrap_start
                        || b.oldest >= b.latest
                        || window
                            .observation_start
                            .as_ref()
                            .is_some_and(|start| start > &b.latest)
                })
            {
                return Err(rejected());
            }
            // This constructor uses only the exact plan binding, never approved constants.
            SlackApiConfig::new(
                &self.workspace_slug,
                &binding.slack_team_id,
                &binding.slack_channel_id,
            )
            .map_err(|_| rejected())?;
        }
        Ok(())
    }

    fn collector_config(&self) -> Result<CollectorConfig, CliError> {
        if self.interval_seconds != PERIOD_SECONDS as u64 {
            return Err(rejected());
        }
        CollectorConfig::public_schedule(Duration::from_secs(self.overlap_seconds))
            .map_err(|_| rejected())
    }

    fn validate_time_bounds(&self, now: &SlackTs) -> Result<(), CliError> {
        if self.targets.iter().any(|window| {
            &window.bootstrap_start >= now
                || window
                    .observation_start
                    .as_ref()
                    .is_some_and(|start| start >= now)
                || window
                    .backfill
                    .as_ref()
                    .is_some_and(|backfill| &backfill.latest > now)
        }) {
            return Err(rejected());
        }
        Ok(())
    }
}

/// Same component-relative private-file boundary as the legacy pinned loader.
/// No symlink in any component, hardlink, checkout input, broad directory,
/// special file, or metadata change during the bounded read is accepted.
fn read_pinned(path: &Path, pin: &str) -> Result<Vec<u8>, CliError> {
    if !sha_ok(pin) || !path.is_absolute() {
        return Err(rejected());
    }
    let repo = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .ok_or_else(rejected)?;
    if path.starts_with(repo) {
        return Err(rejected());
    }
    let components: Vec<_> = path.components().collect();
    if components.len() < 2
        || components
            .iter()
            .skip(1)
            .any(|c| !matches!(c, Component::Normal(_)))
    {
        return Err(rejected());
    }
    let mut directory = File::open("/").map_err(|_| rejected())?;
    for (index, component) in components.iter().enumerate().skip(1) {
        let Component::Normal(name) = component else {
            return Err(rejected());
        };
        let name = CString::new(name.as_bytes()).map_err(|_| rejected())?;
        let last = index == components.len() - 1;
        let flags = libc::O_RDONLY
            | libc::O_CLOEXEC
            | libc::O_NOFOLLOW
            | libc::O_NONBLOCK
            | if last { 0 } else { libc::O_DIRECTORY };
        // SAFETY: owned parent FD and a NUL-terminated single-component name.
        let fd = unsafe { libc::openat(directory.as_raw_fd(), name.as_ptr(), flags) };
        if fd < 0 {
            return Err(rejected());
        }
        // SAFETY: openat returned a new, uniquely owned FD.
        let file = unsafe { File::from_raw_fd(fd) };
        if !last {
            directory = file;
            continue;
        }
        let before = file.metadata().map_err(|_| rejected())?;
        let parent = directory.metadata().map_err(|_| rejected())?;
        // SAFETY: geteuid has no preconditions and only reads the effective UID.
        let uid = unsafe { libc::geteuid() };
        if !before.is_file()
            || before.nlink() != 1
            || before.len() > METADATA_LIMIT as u64
            || before.mode() & 0o7777 != 0o600
            || before.uid() != uid
            || parent.mode() & 0o7777 != 0o700
            || parent.uid() != uid
        {
            return Err(rejected());
        }
        let mut bytes = Vec::new();
        (&file)
            .take(METADATA_LIMIT as u64 + 1)
            .read_to_end(&mut bytes)
            .map_err(|_| rejected())?;
        let after = file.metadata().map_err(|_| rejected())?;
        if bytes.len() > METADATA_LIMIT
            || bytes.len() as u64 != before.len()
            || before.len() != after.len()
            || before.mtime() != after.mtime()
            || before.mtime_nsec() != after.mtime_nsec()
            || before.ctime() != after.ctime()
            || before.ctime_nsec() != after.ctime_nsec()
            || before.nlink() != after.nlink()
            || before.mode() != after.mode()
            || before.uid() != after.uid()
            || hash(&bytes) != pin
        {
            return Err(rejected());
        }
        return Ok(bytes);
    }
    Err(rejected())
}

/// A pinned document is not permission to choose another database endpoint.
pub(super) fn validate_database_options(options: &PgConnectOptions) -> Result<(), CliError> {
    let fixed = slacklogger::production_admission::HOST;
    if options.get_socket().is_some()
        || options.get_host() != fixed
        || options.get_port() != slacklogger::production_admission::DATABASE_PORT
        || options.get_database() != Some(slacklogger::production_admission::DATABASE)
        || options.get_username() != crate::APP_ROLE
    {
        return Err(rejected());
    }
    Ok(())
}

async fn validate_database_identity(
    pool: &PgPool,
    plan: &PublicCollectionPlan,
) -> Result<(), CliError> {
    let allowed: bool = sqlx::query_scalar(
        "SELECT current_database() = $1 AND current_user::text = $2
          AND NOT pg_has_role(current_user, 'slacklogger_owner', 'MEMBER')
          AND NOT EXISTS (SELECT 1 FROM pg_roles r
            WHERE (r.rolsuper OR r.rolbypassrls OR r.rolcreaterole OR r.rolcreatedb)
              AND pg_has_role(current_user, r.rolname, 'MEMBER'))",
    )
    .bind(slacklogger::production_admission::DATABASE)
    .bind(crate::APP_ROLE)
    .fetch_one(pool)
    .await
    .map_err(|_| CliError::Database)?;
    role_admission_result(
        archive_adapters::public_worker_admission::public_worker_role_is_allowed(
            pool,
            archive_adapters::public_worker_admission::PublicWorkerKind::Collector,
        )
        .await,
    )?;
    let identity: Uuid = sqlx::query_scalar(
        "SELECT identity_id FROM public.ingestion_ledger_database_identity WHERE singleton",
    )
    .fetch_one(pool)
    .await
    .map_err(|_| CliError::Database)?;
    let bytes = serde_json::to_vec(&("slacklogger.ledger.database.v1", identity))
        .map_err(|_| rejected())?;
    if !allowed || identity != plan.database_identity || hash(&bytes) != plan.db_logical_hash {
        return Err(rejected());
    }
    Ok(())
}

fn role_admission_result<E>(result: Result<bool, E>) -> Result<(), CliError> {
    match result {
        Ok(true) => Ok(()),
        Ok(false) => Err(rejected()),
        Err(_) => Err(CliError::Database),
    }
}

fn ensure_binding_in_plan(
    plan: &PublicCollectionPlan,
    binding: &PublicTargetBinding,
) -> Result<(), CliError> {
    if !plan.targets.iter().any(|approved| approved == binding) {
        return Err(rejected());
    }
    Ok(())
}

/// The Slack source admits a private group only for a binding approved as
/// private. Callers reach this after `validate_target` in the same turn, which
/// requires the row kind, the enabled workspace policy (`channel_kind_admitted`),
/// the enabled target and a fresh admission row of the same kind. A public
/// binding stays `Denied`, so no probe response can widen the admission.
fn public_source_config(
    workspace_slug: &str,
    slack_team_id: &str,
    slack_channel_id: &str,
    channel_kind: PublicChannelKind,
) -> Result<SlackApiConfig, CliError> {
    let admission = match channel_kind {
        PublicChannelKind::Public => PrivateChannelAdmission::Denied,
        PublicChannelKind::Private => PrivateChannelAdmission::Allowed,
    };
    SlackApiConfig::new(workspace_slug, slack_team_id, slack_channel_id)
        .map(|config| config.with_private_channel_admission(admission))
        .map_err(|_| rejected())
}

/// Repeat for every window, before auth/channel probing. No viewer membership
/// join exists here: collection is explicit-target + bot-capability authority.
async fn validate_target(
    store: &PgStore,
    plan: &PublicCollectionPlan,
    plan_sha: &str,
    binding: &PublicTargetBinding,
) -> Result<(), CliError> {
    ensure_binding_in_plan(plan, binding)?;
    if !sha_ok(plan_sha) {
        return Err(rejected());
    }
    validate_database_identity(store.pool(), plan).await?;
    // Same gate for both kinds: the row kind must equal the approved kind, and a
    // private kind is admitted only by the workspace policy (checked in SQL).
    crate::validate_collection_target_channel_in_db(
        store,
        binding.workspace_id,
        binding.channel_id,
        &binding.slack_team_id,
        &binding.slack_channel_id,
        binding.channel_kind,
    )
    .await?;
    let source_bound: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM public.workspace_directory_targets
          WHERE workspace_id = $1 AND channel_id = $2 AND enabled
            AND source_team_id = $3 AND source_channel_id = $4)
          AND NOT EXISTS (SELECT 1 FROM public.collector_channel_state
          WHERE workspace_id = $1 AND channel_id = $2
            AND (source_team_id <> $3 OR source_channel_id <> $4))",
    )
    .bind(binding.workspace_id)
    .bind(binding.channel_id)
    .bind(&binding.slack_team_id)
    .bind(&binding.slack_channel_id)
    .fetch_one(store.pool())
    .await
    .map_err(|_| CliError::Database)?;
    let admitted: bool = sqlx::query_scalar(archive_adapters::PUBLIC_COLLECTOR_ADMISSION_GATE_SQL)
        .bind(binding.workspace_id)
        .bind(binding.channel_id)
        .bind(&binding.slack_team_id)
        .bind(&binding.slack_channel_id)
        .bind(&binding.mapping_evidence_hash)
        .bind(plan_sha)
        .bind(binding.channel_kind.database_kind())
        .fetch_one(store.pool())
        .await
        .map_err(|_| CliError::Database)?;
    if !source_bound || !admitted {
        return Err(rejected());
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Lane {
    Observation,
    Backfill,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum TurnOutcome {
    Observed {
        through: i64,
    },
    BackfillComplete,
    NotDue {
        until: i64,
    },
    Pending,
    Blocked,
    /// Exact pending/checkpoint retained; no automatic first-page replay and no
    /// claim that cursor-independent forward progress has been established.
    CursorRecoveryHeld,
    TargetBlocked,
    Failed,
}

#[async_trait]
trait PublicTurnExecutor: Send {
    async fn execute_turn(
        &mut self,
        binding: &PublicTargetBinding,
        window: &PublicTargetWindow,
        lane: Lane,
        now: SlackTs,
        source_cutoff: SlackTs,
    ) -> TurnOutcome;
    fn completion_time(&mut self, started: &SlackTs) -> Result<SlackTs, CliError> {
        Ok(started.clone())
    }
}

struct ScheduledTarget {
    binding: PublicTargetBinding,
    window: PublicTargetWindow,
}

impl ScheduledTarget {
    fn configured(&self, lane: Lane) -> bool {
        self.window.enabled
            && match lane {
                Lane::Observation => self.window.observation_start.is_some(),
                Lane::Backfill => self.window.backfill.is_some(),
            }
    }
}

#[derive(Default)]
struct RoundSummary {
    turns: usize,
    observed: usize,
    backfills: usize,
    not_due: usize,
    pending: usize,
    blocked: usize,
    cursor_recovery_held: usize,
    failed: usize,
    clock_paused: bool,
}

#[derive(Default)]
struct RunFailures {
    failed: usize,
    blocked: usize,
    cursor_recovery_held: usize,
}

impl RunFailures {
    fn record(&mut self, summary: &RoundSummary) {
        self.failed = self.failed.saturating_add(summary.failed);
        self.blocked = self.blocked.saturating_add(summary.blocked);
        self.cursor_recovery_held = self
            .cursor_recovery_held
            .saturating_add(summary.cursor_recovery_held);
    }

    fn finish(&self, bounded: bool, scheduler: &FairScheduler) -> Result<(), CliError> {
        if !bounded {
            return Ok(());
        }
        if self.cursor_recovery_held > 0 || scheduler.cursor_recovery_held_lanes() > 0 {
            return Err(CliError::Runtime(
                "public collector cursor recovery held; forward progress unresolved",
            ));
        }
        if self.blocked > 0 || scheduler.blocked_lanes() > 0 {
            return Err(CliError::Runtime(
                "public collector bounded run contains blocked targets",
            ));
        }
        if self.failed > 0 || scheduler.failed_lanes() > 0 {
            return Err(CliError::Runtime(
                "public collector bounded run contains failed turns",
            ));
        }
        // NotDue and a quota/timeout Pending are explicitly not failures or a
        // completeness claim. Bounded execution need not fetch every target.
        Ok(())
    }
}

#[async_trait]
trait SchedulePersistence: Send {
    async fn load(&mut self) -> Result<Option<ScheduleState>, CliError>;
    async fn persist(&mut self, state: &ScheduleState) -> Result<(), CliError>;
}

struct FairScheduler {
    targets: Vec<ScheduledTarget>,
    state: ScheduleState,
    policy: SchedulePolicy,
}

impl FairScheduler {
    fn new(
        plan: &PublicCollectionPlan,
        windows: &PublicCollectorWindows,
        plan_sha: &str,
        now: &SlackTs,
    ) -> Result<Self, CliError> {
        windows.validate(plan, plan_sha)?;
        let mut bindings = plan.targets.clone();
        bindings.sort_by(|a, b| {
            (&a.slack_channel_id, a.channel_id).cmp(&(&b.slack_channel_id, b.channel_id))
        });
        let targets = bindings
            .iter()
            .map(|binding| {
                let window = windows
                    .targets
                    .iter()
                    .find(|w| w.channel_id == binding.channel_id)
                    .ok_or_else(rejected)?;
                Ok(ScheduledTarget {
                    binding: binding.clone(),
                    window: window.clone(),
                })
            })
            .collect::<Result<Vec<_>, CliError>>()?;
        // Canonical identity excludes input ordering, file pins and enabled flags.
        // Staging changes activation, not approval, window identity or phase rank.
        let bound_windows: Vec<_> = targets
            .iter()
            .map(|t| {
                (
                    &t.binding,
                    &t.window.bootstrap_start,
                    &t.window.observation_start,
                    &t.window.backfill,
                )
            })
            .collect();
        let canonical = serde_json::to_vec(&(
            "public-collector-schedule-v1",
            plan.database_identity,
            &plan.db_logical_hash,
            &bound_windows,
            windows.schedule_epoch.micros(),
            windows.interval_seconds,
            windows.overlap_seconds,
            windows.minimum_turn_gap_seconds,
            windows.continuation_gap_seconds,
            windows.turn_timeout_seconds,
            windows.method_minimum_intervals_ms,
        ))
        .map_err(|_| rejected())?;
        let policy = SchedulePolicy {
            identity: hash(&canonical),
            epoch: windows.schedule_epoch.micros(),
            minimum_gap: windows.minimum_turn_gap_seconds as i64 * 1_000_000,
            continuation_gap: windows.continuation_gap_seconds as i64 * 1_000_000,
            turn_timeout: windows.turn_timeout_seconds as i64 * 1_000_000,
        };
        let ids: Vec<_> = targets.iter().map(|t| t.binding.channel_id).collect();
        let state = ScheduleState::new(&ids, &policy, now.micros())?;
        Ok(Self {
            targets,
            state,
            policy,
        })
    }

    fn ids(&self) -> Vec<Uuid> {
        self.targets.iter().map(|t| t.binding.channel_id).collect()
    }

    async fn restore<P: SchedulePersistence>(
        &mut self,
        persistence: &mut P,
        now: &SlackTs,
        retry_blocked: bool,
    ) -> Result<bool, CliError> {
        let loaded = persistence.load().await?;
        let fresh = loaded.is_none();
        if let Some(state) = loaded {
            state.validate(&self.ids(), &self.policy)?;
            self.state = state;
        }
        self.state
            .restart(&self.policy, now.micros(), retry_blocked)?;
        if !fresh {
            persistence.persist(&self.state).await?;
        }
        Ok(fresh)
    }

    fn next(&self, lane: Lane, now: i64) -> Option<usize> {
        self.targets
            .iter()
            .enumerate()
            .filter(|(i, t)| {
                let state = self.state.targets[*i].lane(lane);
                t.configured(lane) && !state.complete && !state.blocked && now >= state.next_due
            })
            .min_by_key(|(i, _)| {
                let state = self.state.targets[*i].lane(lane);
                if lane == Lane::Observation {
                    (state.next_due, state.last_sequence, *i)
                } else {
                    (0, state.last_sequence, *i)
                }
            })
            .map(|(i, _)| i)
    }

    fn next_observation_due(&self) -> Option<i64> {
        self.targets
            .iter()
            .enumerate()
            .filter(|(i, t)| {
                t.configured(Lane::Observation) && !self.state.targets[*i].observation.blocked
            })
            .map(|(i, _)| self.state.targets[i].observation.next_due)
            .min()
    }

    /// Observation turns reserved since the last backfill reservation. Every
    /// reservation advances `sequence` by one and stamps its lane's
    /// `last_sequence`, so this is derived from the persisted state and needs no
    /// new field (existing schedule JSON and a rollback stay valid).
    fn observation_turns_since_backfill(&self) -> u64 {
        let last_backfill = self
            .state
            .targets
            .iter()
            .map(|target| target.backfill.last_sequence)
            .max()
            .unwrap_or(0);
        self.state.sequence.saturating_sub(last_backfill)
    }

    /// Exactly one channel/one bounded page turn. Durable reservation precedes
    /// target session/token/HTTP. New observation phases outrank backfill and
    /// near-due observations reserve their headroom instead of competing for it.
    /// After OBSERVATION_TURNS_BEFORE_BACKFILL consecutive observation turns, an
    /// eligible backfill lane takes the next turn even while observations are due.
    async fn run_round<E: PublicTurnExecutor, P: SchedulePersistence>(
        &mut self,
        executor: &mut E,
        persistence: &mut P,
        now: SlackTs,
    ) -> Result<RoundSummary, CliError> {
        let mut summary = RoundSummary::default();
        if now.micros() < self.state.last_clock {
            summary.clock_paused = true;
            return Ok(summary);
        }
        if now.micros() - self.state.last_clock > PERIOD_MICROS {
            // Suspend/resume or a huge forward wall-clock step must not turn
            // all missed idle phases into a catch-up queue. Pending scopes stay
            // pinned; idle targets re-enter the fixed future phase distribution.
            self.state.restart(&self.policy, now.micros(), false)?;
            persistence.persist(&self.state).await?;
            return Ok(summary);
        }
        self.state.last_clock = now.micros();
        if now.micros() < self.state.next_turn {
            return Ok(summary);
        }
        let forced_backfill =
            if self.observation_turns_since_backfill() >= OBSERVATION_TURNS_BEFORE_BACKFILL {
                self.next(Lane::Backfill, now.micros())
            } else {
                None
            };
        let candidate = forced_backfill
            .map(|i| (i, Lane::Backfill))
            .or_else(|| {
                self.next(Lane::Observation, now.micros())
                    .map(|i| (i, Lane::Observation))
            })
            .or_else(|| {
                let headroom = now
                    .micros()
                    .checked_add(self.policy.turn_timeout)?
                    .checked_add(self.policy.minimum_gap)?;
                if self
                    .next_observation_due()
                    .is_some_and(|due| due <= headroom)
                {
                    return None;
                }
                self.next(Lane::Backfill, now.micros())
                    .map(|i| (i, Lane::Backfill))
            });
        let Some((index, lane)) = candidate else {
            return Ok(summary);
        };
        let cutoff = self
            .state
            .reserve(&self.policy, index, lane, now.micros())?;
        persistence.persist(&self.state).await?;
        let target = &self.targets[index];
        let outcome = executor
            .execute_turn(
                &target.binding,
                &target.window,
                lane,
                now.clone(),
                ts_from_micros(cutoff)?,
            )
            .await;
        let finished = executor.completion_time(&now)?;
        self.state
            .finish(&self.policy, index, lane, outcome, finished.micros())?;
        persistence.persist(&self.state).await?;
        summary.turns = 1;
        match outcome {
            TurnOutcome::Observed { .. } => {
                summary.observed = 1;
                summary.pending = usize::from(self.state.targets[index].observation.continuation);
            }
            TurnOutcome::BackfillComplete => summary.backfills = 1,
            TurnOutcome::Pending => summary.pending = 1,
            TurnOutcome::Blocked | TurnOutcome::TargetBlocked => summary.blocked = 1,
            TurnOutcome::CursorRecoveryHeld => {
                summary.blocked = 1;
                summary.cursor_recovery_held = 1;
            }
            TurnOutcome::Failed => summary.failed = 1,
            TurnOutcome::NotDue { .. } => summary.not_due = 1,
        }
        Ok(summary)
    }

    fn all_backfills_complete(&self) -> bool {
        self.targets
            .iter()
            .enumerate()
            .all(|(i, t)| !t.configured(Lane::Backfill) || self.state.targets[i].backfill.complete)
    }

    fn blocked_lanes(&self) -> usize {
        self.targets
            .iter()
            .enumerate()
            .map(|(i, target)| {
                usize::from(
                    target.configured(Lane::Observation)
                        && self.state.targets[i].observation.blocked,
                ) + usize::from(
                    target.configured(Lane::Backfill) && self.state.targets[i].backfill.blocked,
                )
            })
            .sum()
    }

    fn failed_lanes(&self) -> usize {
        self.targets
            .iter()
            .enumerate()
            .map(|(i, target)| {
                usize::from(
                    target.configured(Lane::Observation)
                        && self.state.targets[i].observation.failures > 0,
                ) + usize::from(
                    target.configured(Lane::Backfill)
                        && self.state.targets[i].backfill.failures > 0,
                )
            })
            .sum()
    }

    fn cursor_recovery_held_lanes(&self) -> usize {
        self.targets
            .iter()
            .enumerate()
            .map(|(i, target)| {
                [Lane::Observation, Lane::Backfill]
                    .into_iter()
                    .filter(|lane| {
                        target.configured(*lane)
                            && self.state.targets[i].lane(*lane).cursor_recovery_held
                    })
                    .count()
            })
            .sum()
    }

    fn pending_lanes(&self) -> usize {
        self.targets
            .iter()
            .enumerate()
            .map(|(i, target)| {
                [Lane::Observation, Lane::Backfill]
                    .into_iter()
                    .filter(|lane| {
                        let state = self.state.targets[i].lane(*lane);
                        target.configured(*lane) && state.continuation && !state.complete
                    })
                    .count()
            })
            .sum()
    }
}

/// One workspace-global session lock prevents two instances from scheduling
/// different channels concurrently. Target-specific sessions/fences still own
/// every source window and page. Two pinned connections leave six in the pool.
struct ScheduleSession {
    connection: sqlx::pool::PoolConnection<sqlx::Postgres>,
    backend_pid: i32,
}

impl ScheduleSession {
    async fn acquire(store: &PgStore, workspace_id: Uuid) -> Result<Self, CliError> {
        let mut connection = store
            .pool()
            .acquire()
            .await
            .map_err(|_| CliError::Database)?;
        connection.close_on_drop();
        let key = format!("slacklogger:public-collector-schedule:v1:{workspace_id}");
        let acquired: bool =
            sqlx::query_scalar("SELECT pg_try_advisory_lock(hashtextextended($1,0))")
                .bind(key)
                .fetch_one(&mut *connection)
                .await
                .map_err(|_| CliError::Database)?;
        if !acquired {
            return Err(CliError::Runtime(
                "public collector schedule is already running",
            ));
        }
        let backend_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(&mut *connection)
            .await
            .map_err(|_| CliError::Database)?;
        Ok(Self {
            connection,
            backend_pid,
        })
    }

    /// Never silently continue on other pool connections after the global lock
    /// session disappears. Cancellation retains both schedule/core reservations.
    async fn verify_held(&mut self) -> Result<(), CliError> {
        let same_backend: bool = tokio::time::timeout(
            Duration::from_secs(5),
            sqlx::query_scalar("SELECT pg_backend_pid()=$1")
                .bind(self.backend_pid)
                .fetch_one(&mut *self.connection),
        )
        .await
        .map_err(|_| CliError::Database)?
        .map_err(|_| CliError::Database)?;
        if !same_backend {
            return Err(CliError::Database);
        }
        Ok(())
    }

    async fn monitor_turn(&mut self) -> Result<(), CliError> {
        loop {
            tokio::time::sleep(Duration::from_secs(5)).await;
            self.verify_held().await?;
        }
    }
}

struct PgSchedulePersistence {
    store: PgStore,
    workspace_id: Uuid,
    team_id: String,
    identity: String,
}

#[async_trait]
impl SchedulePersistence for PgSchedulePersistence {
    async fn load(&mut self) -> Result<Option<ScheduleState>, CliError> {
        let row = sqlx::query("SELECT source_team_id,schedule_sha256,state_json FROM public.public_collector_schedule WHERE workspace_id=$1")
            .bind(self.workspace_id).fetch_optional(self.store.pool()).await.map_err(|_| CliError::Database)?;
        let Some(row) = row else {
            return Ok(None);
        };
        let team: String = row
            .try_get("source_team_id")
            .map_err(|_| CliError::Database)?;
        let identity: String = row
            .try_get("schedule_sha256")
            .map_err(|_| CliError::Database)?;
        if team != self.team_id || identity != self.identity {
            return Err(rejected());
        }
        let json: serde_json::Value = row.try_get("state_json").map_err(|_| CliError::Database)?;
        serde_json::from_value(json)
            .map(Some)
            .map_err(|_| rejected())
    }

    async fn persist(&mut self, state: &ScheduleState) -> Result<(), CliError> {
        if state.identity != self.identity {
            return Err(rejected());
        }
        let json = serde_json::to_value(state).map_err(|_| rejected())?;
        let written: Option<Uuid> = sqlx::query_scalar(
            "INSERT INTO public.public_collector_schedule(workspace_id,source_team_id,schedule_sha256,state_json)
              SELECT id,slack_team_id,$3,$4 FROM public.workspaces WHERE id=$1 AND slack_team_id=$2 AND state='enabled'
              ON CONFLICT (workspace_id) DO UPDATE SET state_json=EXCLUDED.state_json,updated_at=clock_timestamp()
              WHERE public_collector_schedule.source_team_id=EXCLUDED.source_team_id
                AND public_collector_schedule.schedule_sha256=EXCLUDED.schedule_sha256
              RETURNING workspace_id"
        ).bind(self.workspace_id).bind(&self.team_id).bind(&self.identity).bind(json)
            .fetch_optional(self.store.pool()).await.map_err(|_| CliError::Database)?;
        if written != Some(self.workspace_id) {
            return Err(rejected());
        }
        Ok(())
    }
}

/// Metadata-only adoption of existing 60s/legacy pending scopes. It is not a
/// source authorization grant; the actual turn still obtains a fresh fence and
/// repeats all current target gates before probing Slack. No bodies are read.
async fn adopt_existing_pending(
    store: &PgStore,
    scheduler: &mut FairScheduler,
    now: &SlackTs,
) -> Result<(), CliError> {
    let rows = sqlx::query(
        "SELECT channel_id,state_json FROM public.collector_channel_state
        WHERE workspace_id=$1 AND channel_id=ANY($2) AND state_json IS NOT NULL",
    )
    .bind(scheduler.targets[0].binding.workspace_id)
    .bind(scheduler.ids())
    .fetch_all(store.pool())
    .await
    .map_err(|_| CliError::Database)?;
    for row in rows {
        let channel_id: Uuid = row.try_get("channel_id").map_err(|_| CliError::Database)?;
        let index = scheduler
            .targets
            .iter()
            .position(|t| t.binding.channel_id == channel_id)
            .ok_or_else(rejected)?;
        let binding = &scheduler.targets[index].binding;
        let target = CollectorTarget::new(
            binding.workspace_id,
            binding.channel_id,
            &binding.slack_team_id,
            &binding.slack_channel_id,
        )
        .map_err(|_| rejected())?;
        let json: serde_json::Value = row.try_get("state_json").map_err(|_| CliError::Database)?;
        let state: archive_sources::CollectorState =
            serde_json::from_value(json).map_err(|_| rejected())?;
        state.validate_for_target(&target).map_err(|_| rejected())?;
        let retry = state.retry_not_before().map_or(0, SlackTs::micros);
        if let Some(pending) = state.observation_pending() {
            let phase = PhaseGrid::new(
                scheduler.policy.epoch,
                index,
                scheduler.targets.len(),
                false,
            )?;
            let record = &mut scheduler.state.targets[index].observation;
            record.continuation = true;
            record.cutoff = Some(
                phase
                    .at_or_before(now.micros())
                    .unwrap_or(pending.latest().micros()),
            );
            record.next_due = now
                .micros()
                .checked_add(scheduler.policy.continuation_gap)
                .ok_or_else(rejected)?
                .max(retry);
            scheduler.state.last_clock = scheduler.state.last_clock.max(pending.latest().micros());
        }
        if state.backfill_pending().is_some() {
            let record = &mut scheduler.state.targets[index].backfill;
            record.continuation = true;
            record.next_due = now
                .micros()
                .checked_add(scheduler.policy.continuation_gap)
                .ok_or_else(rejected)?
                .max(retry);
        }
    }
    Ok(())
}

/// Factory seam for transport-level shared workspace/method budget injection.
/// A factory must not discover targets, join channels, or change their config.
pub(super) trait PublicCollectorSourceFactory: Send {
    fn make_source(&mut self, config: SlackApiConfig) -> Result<SlackWebApiSource, CliError>;
}

struct LiveSourceFactory {
    budget: Arc<dyn SlackRequestBudget>,
    policy: SlackMethodPolicy,
    /// Lives as long as the worker: every turn's source reuses its connections.
    http: SlackHttpClient,
}
impl PublicCollectorSourceFactory for LiveSourceFactory {
    fn make_source(&mut self, config: SlackApiConfig) -> Result<SlackWebApiSource, CliError> {
        SlackWebApiSource::with_http_client(crate::load_slack_token()?, config, &self.http)
            .map_err(|_| rejected())?
            .with_budget(self.budget.clone(), self.policy)
            .map_err(|_| rejected())
    }
}

/// This is a per-turn work quota, NOT a rate limiter. Shared method budgets
/// belong in the underlying HTTP transport, including both preflight calls.
/// A request deferred by the shared budget (RateLimited) never reached Slack
/// and does not consume the quota.
struct TurnSource<S> {
    source: S,
    target: CollectorTarget,
    remaining: u32,
    yielded: bool,
    cursor_expired: bool,
}

#[async_trait]
impl<S: SlackSource + Send> SlackSource for TurnSource<S> {
    async fn fetch_page(&mut self, request: SourceRequest) -> Result<SourcePage, SourceError> {
        if request.team_id != self.target.team_id()
            || request.channel_id != self.target.slack_channel_id()
        {
            return Err(SourceError::ChannelNotAllowed);
        }
        if self.remaining == 0 {
            self.yielded = true;
            return Err(SourceError::MidStreamFailure);
        }
        self.remaining -= 1;
        let result = self.source.fetch_page(request).await;
        if matches!(&result, Err(SourceError::CursorExpired)) {
            self.cursor_expired = true;
        }
        if matches!(&result, Err(SourceError::RateLimited { .. })) {
            // Deferred by the budget before reaching Slack: give the slot back.
            self.remaining += 1;
        }
        result
    }
}

/// Admission is rechecked and locked in the same transaction as every public
/// page/cursor mutation, not merely before the HTTP request. The legacy adapter
/// remains unchanged. Forbidden is the atomic adapter's authority-revocation
/// contract; temporary DB failures/fence conflicts must use distinct errors.
struct PublicFencedPgImportStore {
    store: PgStore,
    target: CollectorTarget,
    fence: archive_sources::CollectorFence,
    admission: PublicCollectorAdmission,
}

#[async_trait]
impl ImportStore for PublicFencedPgImportStore {
    async fn commit_page(
        &mut self,
        page: IngestPage,
        metadata: ImportPageMetadata,
        scope: ImportScope,
        source_state: ImportSourcePageState,
        scope_link: Option<ImportScopeLink>,
    ) -> Result<ImportCommitOutcome, StoreError> {
        self.store
            .ingest_public_import_page_scoped_fenced(
                page,
                metadata,
                scope,
                source_state,
                scope_link,
                &self.target,
                self.fence,
                &self.admission,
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
            .mark_public_import_cursor_expired_fenced(
                &self.target,
                self.fence,
                checkpoint_key,
                &self.admission,
            )
            .await
            .map_err(StoreError::from)
    }
}

fn target_gate_failure(error: CliError) -> CollectorExecutionError {
    match error {
        CliError::Config(_) => CollectorExecutionError::AccessRevoked,
        _ => map_import_failure(error),
    }
}

fn public_import_failure(error: CliError) -> CollectorExecutionError {
    match error {
        CliError::Archive(ArchiveError::Forbidden) => CollectorExecutionError::AccessRevoked,
        _ => map_import_failure(error),
    }
}

fn public_window_result(
    result: Result<WindowCompletion, CliError>,
    source_yielded: bool,
    cursor_expired: bool,
    yielded: &mut bool,
) -> Result<WindowCompletion, CollectorExecutionError> {
    if cursor_expired {
        // No terminal receipt exists. Default facts are all incomplete, with no
        // fabricated held-record count. The core durably blocks this exact lane
        // and retains its original window. Its checkpoint is NOT reset.
        return Ok(WindowCompletion::default());
    }
    if source_yielded {
        *yielded = true;
        return Err(CollectorExecutionError::Cancelled);
    }
    let completion = result.map_err(public_import_failure)?;
    if !completion.enumeration_complete
        && completion.held_records == 0
        && completion.uncertain_events == 0
        && completion.unavailable_threads == 0
    {
        *yielded = true;
        return Err(CollectorExecutionError::Cancelled);
    }
    Ok(completion)
}

/// Why a turn failed, for the journal.  A fixed class plus, when there is one,
/// a finer value taken only from fixed names: a static program message, a
/// status number, or Slack's own `error` value when it is in the table.  Never
/// a channel, a name, message text, a token, a URL or an external service's
/// error text.
#[derive(Clone, Debug, Eq, PartialEq)]
struct TurnFailure {
    class: &'static str,
    detail: Option<String>,
}

impl TurnFailure {
    fn new(class: &'static str, detail: Option<String>) -> Self {
        Self { class, detail }
    }

    fn of_source(error: SourceError) -> Self {
        match error {
            SourceError::Timeout => Self::new("timeout", None),
            SourceError::HttpFailure { .. } => Self::new("slack_http", error.detail()),
            SourceError::ApiError(_) | SourceError::ApiFailure => {
                Self::new("slack_api", error.detail())
            }
            SourceError::TransportFailure => Self::new("slack_transport", None),
            other => Self::new("slack_source", Some(other.code().to_owned())),
        }
    }

    fn of_cli(error: &CliError) -> Self {
        match error {
            CliError::Usage(message) => Self::new("usage", Some((*message).to_owned())),
            CliError::Config(message) => Self::new("config", Some((*message).to_owned())),
            CliError::Database => Self::new("db", None),
            CliError::Filesystem => Self::new("filesystem", None),
            CliError::Archive(error) => Self::new("archive", Some(error.code().to_owned())),
            CliError::Parse(error) => Self::new("parse", Some(error.code().to_owned())),
            CliError::Slack(error) => Self::of_source(*error),
            CliError::Runtime(message) => Self::new("runtime", Some((*message).to_owned())),
        }
    }

    /// `cause` is what the window executor recorded for its own failure; it
    /// stands in only when the cycle failed because of that window.
    fn of_cycle(
        result: &Result<CollectorCycleResult, CollectorRunError>,
        cause: Option<TurnFailure>,
    ) -> Self {
        match result {
            Ok(_) => Self::new("advanced_incomplete", None),
            Err(CollectorRunError::Execution(error)) => {
                let (class, known) = match error {
                    CollectorExecutionError::SourceFailure => ("source", true),
                    CollectorExecutionError::ImportFailure => ("import", true),
                    CollectorExecutionError::ParserFailure => ("parser", true),
                    CollectorExecutionError::AccessRevoked => ("access_revoked", false),
                    CollectorExecutionError::RateLimited { .. } => ("rate_limited", false),
                    CollectorExecutionError::Cancelled => ("cancelled", false),
                };
                match cause {
                    Some(cause) if known => cause,
                    _ => Self::new(class, None),
                }
            }
            // Unit-only enums: the variant name carries no data.
            Err(CollectorRunError::State(error)) => {
                Self::new("collector_state", Some(format!("{error:?}")))
            }
            Err(CollectorRunError::Persistence(error)) => {
                Self::new("collector_persistence", Some(format!("{error:?}")))
            }
            Err(CollectorRunError::AlreadyRunning) => Self::new("collector_busy", None),
        }
    }

    fn line(&self, lane: Lane) -> String {
        let lane = match lane {
            Lane::Observation => "observation",
            Lane::Backfill => "backfill",
        };
        match &self.detail {
            Some(detail) => format!(
                "slack-collect-public: turn_failed lane={lane} class={} detail=\"{}\"",
                self.class,
                printable(detail)
            ),
            None => format!(
                "slack-collect-public: turn_failed lane={lane} class={}",
                self.class
            ),
        }
    }
}

/// Keeps a journal value to plain words even if a detail ever came from
/// somewhere less fixed than today's sources.
fn printable(value: &str) -> String {
    value
        .chars()
        .take(80)
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | ' ') {
                c
            } else {
                '_'
            }
        })
        .collect()
}

fn cycle_outcome(
    result: Result<CollectorCycleResult, CollectorRunError>,
    lane: Lane,
    now: &SlackTs,
    yielded: bool,
    cursor_expired: bool,
) -> TurnOutcome {
    match result {
        Ok(CollectorCycleResult::Observed { scan_through, .. }) => match lane {
            Lane::Observation => TurnOutcome::Observed {
                through: scan_through.micros(),
            },
            Lane::Backfill => TurnOutcome::BackfillComplete,
        },
        Ok(CollectorCycleResult::NotDue { next_due })
            if lane == Lane::Backfill && &next_due <= now =>
        {
            TurnOutcome::BackfillComplete
        }
        Ok(CollectorCycleResult::NotDue { next_due }) => TurnOutcome::NotDue {
            until: next_due.micros(),
        },
        Ok(CollectorCycleResult::Blocked { .. } | CollectorCycleResult::Stuck { .. })
            if cursor_expired =>
        {
            TurnOutcome::CursorRecoveryHeld
        }
        Ok(CollectorCycleResult::Blocked { .. } | CollectorCycleResult::Stuck { .. }) => {
            TurnOutcome::Blocked
        }
        Err(CollectorRunError::Execution(CollectorExecutionError::Cancelled)) if yielded => {
            TurnOutcome::Pending
        }
        Err(CollectorRunError::Execution(CollectorExecutionError::RateLimited {
            retry_not_before_micros,
        })) => TurnOutcome::NotDue {
            until: retry_not_before_micros,
        },
        Err(CollectorRunError::Execution(CollectorExecutionError::AccessRevoked)) => {
            TurnOutcome::TargetBlocked
        }
        Ok(CollectorCycleResult::Advanced { .. }) | Err(_) => TurnOutcome::Failed,
    }
}

struct PublicWindowExecutor<'a> {
    store: PgStore,
    plan: &'a PublicCollectionPlan,
    plan_sha: &'a str,
    binding: &'a PublicTargetBinding,
    target: CollectorTarget,
    fence: archive_sources::CollectorFence,
    source: TurnSource<SlackWebApiSource>,
    yielded: bool,
    timeout: Duration,
    /// `page_requests_per_turn`: also the most threads one turn may start.
    page_requests: u32,
    /// Why the last window attempt failed, for the journal line of a failed
    /// turn.  The error types the cycle returns do not carry it.
    failure: Option<TurnFailure>,
}

#[async_trait]
impl CollectorWindowExecutor for PublicWindowExecutor<'_> {
    async fn execute_window(
        &mut self,
        target: &CollectorTarget,
        window: &PendingWindow,
    ) -> Result<WindowCompletion, CollectorExecutionError> {
        if target != &self.target {
            return Err(CollectorExecutionError::AccessRevoked);
        }
        self.failure = None;
        let result = tokio::time::timeout(self.timeout, async {
            validate_target(&self.store, self.plan, self.plan_sha, self.binding)
                .await
                .map_err(|error| {
                    self.failure = Some(TurnFailure::of_cli(&error));
                    target_gate_failure(error)
                })?;
            // probe requires current bot membership, ordinary public visibility,
            // exact team/channel and (via the transport) shared/archive rejection.
            self.source
                .source
                .preflight_collector(target)
                .await
                .map_err(|error| {
                    self.failure = Some(TurnFailure::of_source(error));
                    map_source_failure(error)
                })?;
            let mapping = ImportMapping::single(
                target.workspace_id(),
                target.channel_id(),
                target.team_id(),
                target.slack_channel_id(),
            )
            .map_err(|_| CollectorExecutionError::ImportFailure)?;
            let admission = PublicCollectorAdmission::new(self.plan, self.plan_sha, self.binding)
                .map_err(|_| CollectorExecutionError::ImportFailure)?;
            let mut fenced = PublicFencedPgImportStore {
                store: self.store.clone(),
                target: target.clone(),
                fence: self.fence,
                admission,
            };
            let parser = ImportParser::new(PUBLIC_COLLECTOR_PARSER_REVISION)
                .map_err(|_| CollectorExecutionError::ImportFailure)?;
            let result = crate::run_collector_history_and_replies_import(
                &mut self.source,
                &self.store,
                &mut fenced,
                &parser,
                &mapping,
                target.workspace_id(),
                target.channel_id(),
                window.oldest().clone(),
                window.latest().clone(),
                100,
                100,
                100_000,
                100_000,
                self.page_requests,
                PUBLIC_CURSOR_RECOVERIES,
                false,
                window,
            )
            .await;
            if let Err(error) = &result {
                self.failure = Some(TurnFailure::of_cli(error));
            }
            // Root-selection/quota interruption is Pending; an expired cursor
            // instead needs an operator-reviewed recovery, never an empty page.
            public_window_result(
                result,
                self.source.yielded,
                self.source.cursor_expired,
                &mut self.yielded,
            )
        })
        .await;
        match result {
            Ok(result) => result,
            Err(_) => {
                self.yielded = true;
                Err(CollectorExecutionError::Cancelled)
            }
        }
    }
}

struct PgTurnExecutor<F> {
    store: PgStore,
    plan: PublicCollectionPlan,
    plan_sha: String,
    windows: PublicCollectorWindows,
    factory: F,
    retry_blocked: bool,
    retried: HashSet<(Uuid, bool)>,
    reissue_observation: std::collections::BTreeSet<Uuid>,
    reissued: HashSet<Uuid>,
}

#[async_trait]
impl<F: PublicCollectorSourceFactory> PublicTurnExecutor for PgTurnExecutor<F> {
    async fn execute_turn(
        &mut self,
        binding: &PublicTargetBinding,
        window: &PublicTargetWindow,
        lane: Lane,
        now: SlackTs,
        source_cutoff: SlackTs,
    ) -> TurnOutcome {
        match tokio::time::timeout(
            Duration::from_secs(self.windows.turn_timeout_seconds),
            self.turn(binding, window, lane, now, source_cutoff),
        )
        .await
        {
            Ok(Ok(outcome)) => outcome,
            Ok(Err(error)) => {
                println!("{}", TurnFailure::of_cli(&error).line(lane));
                TurnOutcome::Failed
            }
            // Drop closes an acquired target session, and any durable reservation
            // and committed page cursor remain available to the next turn.
            Err(_) => TurnOutcome::Pending,
        }
    }
    fn completion_time(&mut self, _started: &SlackTs) -> Result<SlackTs, CliError> {
        wall_clock()
    }
}

impl<F: PublicCollectorSourceFactory> PgTurnExecutor<F> {
    async fn turn(
        &mut self,
        binding: &PublicTargetBinding,
        window: &PublicTargetWindow,
        lane: Lane,
        now: SlackTs,
        source_cutoff: SlackTs,
    ) -> Result<TurnOutcome, CliError> {
        // Gate before token loading as well as in the actual window executor.
        if let Err(error) = validate_target(&self.store, &self.plan, &self.plan_sha, binding).await
        {
            return match target_gate_failure(error) {
                CollectorExecutionError::AccessRevoked => Ok(TurnOutcome::TargetBlocked),
                _ => Err(error),
            };
        }
        if window.channel_id != binding.channel_id {
            return Err(rejected());
        }
        let target = CollectorTarget::new(
            binding.workspace_id,
            binding.channel_id,
            &binding.slack_team_id,
            &binding.slack_channel_id,
        )
        .map_err(|_| rejected())?;
        let session = self.store.acquire_collector_session(&target).await?;
        let fence = session.fence();
        let mut state_store = self.store.clone();
        let existing = state_store
            .load(&target, fence)
            .await
            .map_err(|_| CliError::Database)?;
        let bootstrap = existing
            .as_ref()
            .map(|s| s.bootstrap_start().clone())
            .unwrap_or_else(|| window.bootstrap_start.clone());
        if self.retry_blocked
            && self
                .retried
                .insert((binding.channel_id, lane == Lane::Backfill))
            && let Some(mut state) = existing.clone()
        {
            // A nonblocked lane is not an error and no deadline is reset.
            if state
                .retry_secondary_blocked(lane == Lane::Backfill)
                .is_ok()
            {
                state_store
                    .persist(&state, fence)
                    .await
                    .map_err(|_| CliError::Database)?;
            }
        }
        if lane == Lane::Observation
            && self.reissue_observation.contains(&binding.channel_id)
            && self.reissued.insert(binding.channel_id)
            && let Some(mut state) = existing.clone()
        {
            // Only a lane that is still blocked is replaced; any other state is
            // left exactly as it is. The cycle below loads the persisted state.
            if state.reissue_blocked_observation().is_ok() {
                state_store
                    .persist(&state, fence)
                    .await
                    .map_err(|_| CliError::Database)?;
                println!("slack-collect-public: observation window reissued");
            }
        }
        let config = self.windows.collector_config()?;
        // A crash after successful core commit but before scheduler completion
        // needs no additional HTTP replay or a new source window at that cutoff.
        if lane == Lane::Observation
            && let Some(mut state) = existing
            && state.observation_pending().is_none()
            && state
                .observation_scan_through()
                .is_some_and(|through| through >= &source_cutoff)
        {
            let through = state
                .observation_scan_through()
                .ok_or_else(rejected)?
                .micros();
            state.set_config(config).map_err(|_| rejected())?;
            state_store
                .persist(&state, fence)
                .await
                .map_err(|_| CliError::Database)?;
            session.release().await?;
            return Ok(TurnOutcome::Observed { through });
        }
        // validate_target above has already enforced the workspace policy and the
        // admission for binding.channel_kind; only that kind may widen the source.
        let source_config = public_source_config(
            &self.windows.workspace_slug,
            target.team_id(),
            target.slack_channel_id(),
            binding.channel_kind,
        )?;
        let source = self.factory.make_source(source_config.clone())?;
        if source.config() != &source_config {
            return Err(rejected());
        }
        let mut executor = PublicWindowExecutor {
            store: self.store.clone(),
            plan: &self.plan,
            plan_sha: &self.plan_sha,
            binding,
            target: target.clone(),
            fence,
            source: TurnSource {
                source,
                target: target.clone(),
                remaining: self.windows.page_requests_per_turn,
                yielded: false,
                cursor_expired: false,
            },
            yielded: false,
            timeout: Duration::from_secs(self.windows.turn_timeout_seconds),
            page_requests: self.windows.page_requests_per_turn,
            failure: None,
        };
        let gate = CollectorCycleGate::default();
        let result = match lane {
            Lane::Observation => {
                archive_sources::run_scheduled_observation_cycle(
                    &mut state_store,
                    &mut executor,
                    &target,
                    config,
                    bootstrap,
                    window.observation_start.clone().ok_or_else(rejected)?,
                    now.clone(),
                    source_cutoff,
                    fence,
                    &gate,
                )
                .await
            }
            Lane::Backfill => {
                let backfill = window.backfill.as_ref().ok_or_else(rejected)?;
                archive_sources::run_backfill_cycle(
                    &mut state_store,
                    &mut executor,
                    &target,
                    config,
                    bootstrap,
                    backfill.oldest.clone(),
                    backfill.latest.clone(),
                    now.clone(),
                    fence,
                    &gate,
                )
                .await
            }
        };
        let failure = TurnFailure::of_cycle(&result, executor.failure.take());
        let outcome = cycle_outcome(
            result,
            lane,
            &now,
            executor.yielded,
            executor.source.cursor_expired,
        );
        if outcome == TurnOutcome::Failed {
            println!("{}", failure.line(lane));
        }
        // No session from one target is held while another target is scheduled.
        session.release().await?;
        Ok(outcome)
    }
}

/// The pool, global session and the same shared-budget Arc outlive this barrier.
/// Worker failure must not skip settlement; settlement failure must not report
/// successful shutdown or a durably retained Retry-After.
async fn finish_with_budget_barrier(
    worker: Result<(), CliError>,
    barrier: impl std::future::Future<Output = Result<(), archive_sources::avatar::SourceError>>,
) -> Result<(), CliError> {
    match tokio::time::timeout(Duration::from_secs(15), barrier).await {
        Ok(Ok(())) => worker,
        Ok(Err(_)) => Err(CliError::Runtime(
            "public collector budget durability not confirmed",
        )),
        Err(_) => Err(CliError::Runtime(
            "public collector budget settlement timed out",
        )),
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn slack_collect_public(
    plan_path: &Path,
    plan_sha: &str,
    windows_path: &Path,
    windows_sha: &str,
    once: bool,
    max_rounds: Option<u32>,
    retry_blocked: bool,
    reissue_blocked_observation: &[Uuid],
) -> Result<(), CliError> {
    if std::env::var("SLACKLOGGER_MODE").ok().as_deref() != Some(MODE)
        || max_rounds.is_some_and(|n| n == 0 || n > MAX_ROUNDS)
        || (once && max_rounds.is_some_and(|n| n > 1))
    {
        return Err(rejected());
    }
    let reissue: std::collections::BTreeSet<Uuid> =
        reissue_blocked_observation.iter().copied().collect();
    if reissue.len() != reissue_blocked_observation.len()
        || reissue.len() > MAX_REISSUED_OBSERVATION_TARGETS
        || (retry_blocked && !reissue.is_empty())
    {
        return Err(rejected());
    }
    let plan: PublicCollectionPlan =
        serde_json::from_slice(&read_pinned(plan_path, plan_sha)?).map_err(|_| rejected())?;
    let windows: PublicCollectorWindows =
        serde_json::from_slice(&read_pinned(windows_path, windows_sha)?).map_err(|_| rejected())?;
    windows.validate(&plan, plan_sha)?;
    let startup = wall_clock()?;
    windows.validate_time_bounds(&startup)?;
    let options = PgConnectOptions::from_str(&crate::required_env("DATABASE_URL")?)
        .map_err(|_| rejected())?
        .disable_statement_logging();
    validate_database_options(&options)?;
    let pool = PgPoolOptions::new()
        .max_connections(8)
        .acquire_timeout(Duration::from_secs(10))
        .connect_with(options)
        .await
        .map_err(|_| CliError::Database)?;
    validate_database_identity(&pool, &plan).await?;
    let store = crate::build_store(pool, crate::cursor_signing_key()?, None)?;
    let mut schedule_session = ScheduleSession::acquire(&store, plan.workspace_id).await?;
    // Resolve initial phases only after DB/session readiness, not from a stale
    // timestamp taken before a potentially slow connection attempt.
    let startup = wall_clock()?;
    let mut scheduler = FairScheduler::new(&plan, &windows, plan_sha, &startup)?;
    let known: std::collections::BTreeSet<Uuid> = scheduler.ids().into_iter().collect();
    if !reissue.is_subset(&known) {
        return Err(rejected());
    }
    let mut persistence = PgSchedulePersistence {
        store: store.clone(),
        workspace_id: plan.workspace_id,
        team_id: plan.slack_team_id.clone(),
        identity: scheduler.policy.identity.clone(),
    };
    if scheduler
        .restore(&mut persistence, &startup, retry_blocked)
        .await?
    {
        adopt_existing_pending(&store, &mut scheduler, &startup).await?;
        scheduler
            .state
            .validate(&scheduler.ids(), &scheduler.policy)?;
        persistence.persist(&scheduler.state).await?;
    }
    if !reissue.is_empty() {
        // Only the listed observation lanes become eligible again. Each one is
        // reissued by its first turn, under that target's session and fence.
        let unblocked = scheduler.state.unblock_observation(&reissue);
        scheduler
            .state
            .validate(&scheduler.ids(), &scheduler.policy)?;
        persistence.persist(&scheduler.state).await?;
        println!(
            "slack-collect-public: reissue_requested={} schedule_unblocked={}",
            reissue.len(),
            unblocked
        );
    }
    let scope = SlackBudgetScope::new(plan.workspace_id, plan.slack_team_id.clone())
        .map_err(|_| rejected())?;
    let budget: Arc<dyn SlackRequestBudget> =
        Arc::new(PgSlackRequestBudget::new(store.pool().clone(), scope).map_err(|_| rejected())?);
    let policy =
        SlackMethodPolicy::new(windows.method_minimum_intervals_ms).map_err(|_| rejected())?;
    let http = SlackHttpClient::new().map_err(|_| rejected())?;
    // Keep the original Arc outside the worker; transports receive only clones.
    let mut rounds = 0_u32;
    let mut failures = RunFailures::default();
    let worker_result = async {
    let mut executor = PgTurnExecutor { store, plan, plan_sha: plan_sha.to_owned(), windows: windows.clone(), factory: LiveSourceFactory { budget: budget.clone(), policy, http },
        retry_blocked, retried: HashSet::new(), reissue_observation: reissue.clone(),
        reissued: HashSet::new() };
    let shutdown = crate::shutdown_signal();
    tokio::pin!(shutdown);
    let limit = if once { Some(1) } else { max_rounds };
    loop {
        schedule_session.verify_held().await?;
        let now = wall_clock()?;
        let summary = tokio::select! {
            _ = &mut shutdown => break,
            result = schedule_session.monitor_turn() => { result?; return Err(CliError::Database); },
            result = scheduler.run_round(&mut executor, &mut persistence, now) => result?,
        };
        rounds = rounds.saturating_add(1);
        failures.record(&summary);
        if summary.turns > 0 || limit.is_some() || summary.clock_paused {
        println!("slack-collect-public: round={} targets={} enabled_targets={} turns={} observed={} backfills={} not_due={} pending={} blocked={} cursor_recovery_held={} failed={} clock_paused={} blocked_lanes_total={} failed_lanes_total={} pending_lanes_total={} cursor_recovery_held_lanes_total={} all_backfills_complete={}",
            rounds, scheduler.targets.len(), scheduler.targets.iter().filter(|t|t.window.enabled).count(), summary.turns, summary.observed, summary.backfills,
            summary.not_due, summary.pending, summary.blocked, summary.cursor_recovery_held, summary.failed, summary.clock_paused, scheduler.blocked_lanes(), scheduler.failed_lanes(), scheduler.pending_lanes(), scheduler.cursor_recovery_held_lanes(), scheduler.all_backfills_complete());
        }
        if limit.is_some_and(|n| rounds >= n) { break; }
        tokio::select! {
            _ = &mut shutdown => break,
            _ = tokio::time::sleep(Duration::from_secs(windows.round_interval_seconds)) => {},
        }
    }
    failures.finish(limit.is_some(), &scheduler)
    }.await;
    finish_with_budget_barrier(
        worker_result,
        archive_sources::avatar::settle_budget(&budget),
    )
    .await?;
    println!(
        "slack-collect-public: stopped rounds={} blocked_lanes_total={} failed_lanes_total={} pending_lanes_total={} cursor_recovery_held_lanes_total={} all_backfills_complete={} budget_settled=true",
        rounds,
        scheduler.blocked_lanes(),
        scheduler.failed_lanes(),
        scheduler.pending_lanes(),
        scheduler.cursor_recovery_held_lanes(),
        scheduler.all_backfills_complete()
    );
    Ok(())
}

#[cfg(test)]
#[path = "public_collector_runtime_tests.rs"]
mod tests;
