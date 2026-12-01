//! Durable incremental Slack collection state and a transport-independent
//! asynchronous runner.
//!
//! The state machine reserves immutable, exact Slack timestamp bounds.
//! A caller must persist that reservation before it asks an executor to fetch
//! anything.  The executor is expected to reuse `run_import` and its durable
//! page checkpoints; this module deliberately owns neither transport nor DB
//! details.  Bootstrap lookback (one calendar month by default) is calculated
//! by the CLI with a checked calendar operation and passed to [`CollectorState`].
//!
//! State JSON is a serialization boundary, not a durability mechanism.  The
//! production [`CollectorStateStore`] must store it transactionally in the
//! archive DB and enforce the supplied fencing epoch on every load/write.

use std::{
    fmt,
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};

use archive_core::{SlackTs, normalize_identifier};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use uuid::Uuid;

pub const COLLECTOR_STATE_VERSION: u16 = 2;
pub const DEFAULT_COLLECTOR_INTERVAL_MICROS: u64 = 5 * 60 * 1_000_000;
pub const DEFAULT_COLLECTOR_OVERLAP_MICROS: u64 = 10 * 60 * 1_000_000;
pub const MAX_COLLECTOR_INTERVAL_MICROS: u64 = 60 * 60 * 1_000_000;
pub const PUBLIC_COLLECTOR_INTERVAL_MICROS: u64 = 4 * 60 * 60 * 1_000_000;
/// How often a channel's observation window also reads older history and
/// replied threads again.
pub const PUBLIC_REVISIT_PERIOD_MICROS: u64 = 48 * 60 * 60 * 1_000_000;
const _: () =
    assert!(PUBLIC_REVISIT_PERIOD_MICROS.is_multiple_of(PUBLIC_COLLECTOR_INTERVAL_MICROS));

/// One independently checkpointed collection target.
///
/// Internal and external identities are both part of the key.  Do not derive
/// this from a channel name or share state between similarly named channels.
#[derive(Clone, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct CollectorTarget {
    workspace_id: Uuid,
    channel_id: Uuid,
    team_id: String,
    slack_channel_id: String,
}

impl CollectorTarget {
    pub fn new(
        workspace_id: Uuid,
        channel_id: Uuid,
        team_id: impl Into<String>,
        slack_channel_id: impl Into<String>,
    ) -> Result<Self, CollectorError> {
        let target = Self {
            workspace_id,
            channel_id,
            team_id: team_id.into(),
            slack_channel_id: slack_channel_id.into(),
        };
        target.validate()?;
        Ok(target)
    }

    pub fn workspace_id(&self) -> Uuid {
        self.workspace_id
    }

    pub fn channel_id(&self) -> Uuid {
        self.channel_id
    }

    pub fn team_id(&self) -> &str {
        &self.team_id
    }

    pub fn slack_channel_id(&self) -> &str {
        &self.slack_channel_id
    }

    pub fn validate(&self) -> Result<(), CollectorError> {
        if self.workspace_id.is_nil() || self.channel_id.is_nil() {
            return Err(CollectorError::InvalidTarget);
        }
        validate_external_id(&self.team_id)?;
        validate_external_id(&self.slack_channel_id)?;
        Ok(())
    }
}

fn validate_external_id(value: &str) -> Result<(), CollectorError> {
    let normalized = normalize_identifier(value).map_err(|_| CollectorError::InvalidTarget)?;
    if normalized != value {
        return Err(CollectorError::InvalidTarget);
    }
    Ok(())
}

/// Exact microsecond polling configuration. Overlap may be longer than the
/// interval (the default intentionally is), causing safe idempotent replay.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct CollectorConfig {
    interval_micros: u64,
    overlap_micros: u64,
    /// Only the explicit public constructor opts into external durable cadence.
    /// Missing on v1/v2 legacy JSON; false is omitted to preserve that format.
    #[serde(default, skip_serializing_if = "is_false")]
    externally_scheduled: bool,
}

fn is_false(value: &bool) -> bool {
    !*value
}

impl CollectorConfig {
    pub fn new(interval: Duration, overlap: Duration) -> Result<Self, CollectorError> {
        let interval_micros = duration_micros(interval)?;
        let overlap_micros = duration_micros(overlap)?;
        Self::from_micros(interval_micros, overlap_micros)
    }

    pub fn from_micros(interval_micros: u64, overlap_micros: u64) -> Result<Self, CollectorError> {
        let config = Self {
            interval_micros,
            overlap_micros,
            externally_scheduled: false,
        };
        config.validate()?;
        Ok(config)
    }

    /// Fixed 4-hour PUBLIC cadence, controlled by an external durable phase
    /// scheduler. Never use the legacy constructors to admit this interval.
    /// Replay overlap must be 1..=3600 seconds. A positive overlap prevents an
    /// exclusive endpoint's phase-boundary timestamp from falling between both
    /// adjacent windows. Legacy constructors keep their existing zero allowance.
    /// New observation windows cover at most 4 hours plus replay overlap;
    /// already-persisted pending windows are never changed or truncated.
    pub fn public_schedule(overlap: Duration) -> Result<Self, CollectorError> {
        let config = Self {
            interval_micros: PUBLIC_COLLECTOR_INTERVAL_MICROS,
            overlap_micros: duration_micros(overlap)?,
            externally_scheduled: true,
        };
        config.validate()?;
        Ok(config)
    }

    pub fn interval(&self) -> Duration {
        Duration::from_micros(self.interval_micros)
    }

    pub fn overlap(&self) -> Duration {
        Duration::from_micros(self.overlap_micros)
    }

    pub const fn interval_micros(&self) -> u64 {
        self.interval_micros
    }

    pub const fn overlap_micros(&self) -> u64 {
        self.overlap_micros
    }

    pub fn validate(&self) -> Result<(), CollectorError> {
        let interval_allowed = if self.externally_scheduled {
            self.interval_micros == PUBLIC_COLLECTOR_INTERVAL_MICROS
        } else {
            self.interval_micros > 0 && self.interval_micros <= MAX_COLLECTOR_INTERVAL_MICROS
        };
        if !interval_allowed
            || self.overlap_micros > MAX_COLLECTOR_INTERVAL_MICROS
            || (self.externally_scheduled && self.overlap_micros < 1_000_000)
        {
            return Err(CollectorError::InvalidConfig);
        }
        Ok(())
    }
}

impl Default for CollectorConfig {
    fn default() -> Self {
        Self {
            interval_micros: DEFAULT_COLLECTOR_INTERVAL_MICROS,
            overlap_micros: DEFAULT_COLLECTOR_OVERLAP_MICROS,
            externally_scheduled: false,
        }
    }
}

fn duration_micros(duration: Duration) -> Result<u64, CollectorError> {
    let nanos = duration.as_nanos();
    if !nanos.is_multiple_of(1_000) {
        return Err(CollectorError::InvalidConfig);
    }
    u64::try_from(nanos / 1_000).map_err(|_| CollectorError::InvalidConfig)
}

/// Immutable exact source bounds captured when a polling cycle is
/// reserved. `scope_key` changes for every new range and is stable on retry.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PendingWindow {
    oldest: SlackTs,
    latest: SlackTs,
    scope_key: String,
    #[serde(default)]
    observation: bool,
    #[serde(default)]
    reconciliation: bool,
}

impl PendingWindow {
    pub fn oldest(&self) -> &SlackTs {
        &self.oldest
    }

    pub fn latest(&self) -> &SlackTs {
        &self.latest
    }

    /// History import scope key, suitable for `ImportRunOptions::scope` and
    /// its checkpoint key. It is target- and window-specific but contains no
    /// source payload or credential.
    pub fn scope_key(&self) -> &str {
        &self.scope_key
    }

    /// A stable per-parent scope key for replies discovered in this window.
    /// The root timestamp is hashed into the key rather than appended, keeping
    /// it within the core import scope's length limit.
    pub fn replies_scope_key(&self, root_ts: &SlackTs) -> String {
        let mut digest = Sha256::new();
        digest.update(b"slacklogger.collector.replies-scope.v1\0");
        update_len_prefixed(&mut digest, self.scope_key.as_bytes());
        digest.update(root_ts.micros().to_be_bytes());
        format!("collector-v1-{}", lower_hex(&digest.finalize()))
    }

    /// Whether this window belongs to the observation lane.
    pub fn is_observation(&self) -> bool {
        self.observation
    }

    /// Whether this window also reads older history and replied threads
    /// again.  Of a channel's observation windows, those do whose end falls in
    /// one period-long slot of each revisit period; the slot differs from
    /// channel to channel.  Window ends advance by at most one collection
    /// period, so no slot is passed over.  A backfill window does, and so does
    /// a window wider than any this period reserves, left pending from a longer
    /// one.  The answer depends only on the stored bounds, so a resumed window
    /// gets the same one.
    pub fn reads_older(&self, channel_id: Uuid) -> bool {
        let widest = PUBLIC_COLLECTOR_INTERVAL_MICROS + MAX_COLLECTOR_INTERVAL_MICROS;
        if !self.observation || (self.latest.micros() - self.oldest.micros()) as u64 > widest {
            return true;
        }
        let mut digest = Sha256::new();
        digest.update(b"slacklogger.collector.revisit-slot.v1\0");
        digest.update(channel_id.as_bytes());
        let mut head = [0_u8; 8];
        head.copy_from_slice(&digest.finalize()[..8]);
        let offset = u64::from_be_bytes(head) % PUBLIC_REVISIT_PERIOD_MICROS;
        (self.latest.micros() as u64 + offset) % PUBLIC_REVISIT_PERIOD_MICROS
            < PUBLIC_COLLECTOR_INTERVAL_MICROS
    }

    /// Scope key of the older-history read made once per window that reads
    /// older history.
    pub fn older_history_scope_key(&self) -> String {
        self.derived_scope_key("older-history", &[])
    }

    /// Scope key for re-reading one thread during this window.
    pub fn revisit_replies_scope_key(&self, root_ts: &SlackTs) -> String {
        self.derived_scope_key("revisit-replies", &root_ts.micros().to_be_bytes())
    }

    /// Scope key that records that this window re-read all its chosen threads.
    pub fn revisit_done_scope_key(&self) -> String {
        self.derived_scope_key("revisit-done", &[])
    }

    fn derived_scope_key(&self, kind: &str, extra: &[u8]) -> String {
        let mut digest = Sha256::new();
        digest.update(b"slacklogger.collector.revisit-scope.v1\0");
        update_len_prefixed(&mut digest, kind.as_bytes());
        update_len_prefixed(&mut digest, self.scope_key.as_bytes());
        digest.update(extra);
        format!("{kind}-v1-{}", lower_hex(&digest.finalize()))
    }

    fn new(
        target: &CollectorTarget,
        oldest: SlackTs,
        latest: SlackTs,
    ) -> Result<Self, CollectorError> {
        if oldest >= latest {
            return Err(CollectorError::InvalidWindowBounds);
        }
        Ok(Self {
            scope_key: stable_scope_key(target, &oldest, &latest),
            oldest,
            latest,
            observation: false,
            reconciliation: false,
        })
    }

    fn new_observation(
        target: &CollectorTarget,
        oldest: SlackTs,
        latest: SlackTs,
    ) -> Result<Self, CollectorError> {
        let mut window = Self::new(target, oldest, latest)?;
        window.observation = true;
        window.scope_key = format!("observation-{}", window.scope_key);
        Ok(window)
    }

    fn new_backfill(
        target: &CollectorTarget,
        oldest: SlackTs,
        latest: SlackTs,
    ) -> Result<Self, CollectorError> {
        let mut w = Self::new(target, oldest, latest)?;
        w.reconciliation = true;
        w.scope_key = format!("backfill-{}", w.scope_key);
        Ok(w)
    }
    fn validate_for(&self, target: &CollectorTarget) -> Result<(), CollectorError> {
        if self.oldest >= self.latest
            || (self.observation && self.reconciliation)
            || self.scope_key
                != if self.observation {
                    format!(
                        "observation-{}",
                        stable_scope_key(target, &self.oldest, &self.latest)
                    )
                } else if self.reconciliation {
                    format!(
                        "backfill-{}",
                        stable_scope_key(target, &self.oldest, &self.latest)
                    )
                } else {
                    stable_scope_key(target, &self.oldest, &self.latest)
                }
        {
            return Err(CollectorError::InvalidState);
        }
        Ok(())
    }
}

fn stable_scope_key(target: &CollectorTarget, oldest: &SlackTs, latest: &SlackTs) -> String {
    let mut digest = Sha256::new();
    digest.update(b"slacklogger.collector.scope.v1\0");
    digest.update(target.workspace_id.as_bytes());
    digest.update(target.channel_id.as_bytes());
    update_len_prefixed(&mut digest, target.team_id.as_bytes());
    update_len_prefixed(&mut digest, target.slack_channel_id.as_bytes());
    digest.update(oldest.micros().to_be_bytes());
    digest.update(latest.micros().to_be_bytes());
    format!("collector-v1-{}", lower_hex(&digest.finalize()))
}

fn update_len_prefixed(digest: &mut Sha256, bytes: &[u8]) {
    digest.update((bytes.len() as u64).to_be_bytes());
    digest.update(bytes);
}

fn lower_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut output = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        output.push(HEX[(byte >> 4) as usize] as char);
        output.push(HEX[(byte & 0x0f) as usize] as char);
    }
    output
}

/// Safe reason a completed-looking window could not advance its watermark.
/// The pending scope remains pinned until an operator explicitly retries it.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum BlockedReason {
    EnumerationIncomplete,
    PageCoverageIncomplete,
    HeldRecords,
    StoreUncertain,
    SourceLimited,
    UnavailableThreads,
}

/// Coverage facts aggregated by the executor across history and all reply
/// scopes in a window. Counts are metadata only and never include message text.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct WindowCompletion {
    pub enumeration_complete: bool,
    pub page_coverage_complete: bool,
    #[serde(default)]
    pub page_integrity_complete: bool,
    pub held_records: u64,
    pub uncertain_events: u64,
    pub source_limited: bool,
    pub unavailable_threads: u64,
    /// Duplicate events are expected with overlap and do not block advancement.
    pub duplicate_events: u64,
}

impl WindowCompletion {
    pub fn complete() -> Self {
        Self {
            enumeration_complete: true,
            page_coverage_complete: true,
            page_integrity_complete: true,
            ..Self::default()
        }
    }

    fn blocked_reason(&self) -> Option<BlockedReason> {
        if !self.enumeration_complete {
            Some(BlockedReason::EnumerationIncomplete)
        } else if self.source_limited {
            // Preserve the specific upstream completeness limit instead of
            // hiding it behind the consequent generic page-coverage gap.
            Some(BlockedReason::SourceLimited)
        } else if !self.page_coverage_complete {
            Some(BlockedReason::PageCoverageIncomplete)
        } else if self.held_records > 0 {
            Some(BlockedReason::HeldRecords)
        } else if self.uncertain_events > 0 {
            Some(BlockedReason::StoreUncertain)
        } else if self.unavailable_threads > 0 {
            Some(BlockedReason::UnavailableThreads)
        } else {
            None
        }
    }
}

/// Observation progress is not a completeness claim. Historical pending stays independent.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ObservationState {
    start: SlackTs,
    scan_through: Option<SlackTs>,
    pending: Option<PendingWindow>,
    blocked: Option<BlockedReason>,
}
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct CollectorAttempt {
    pub window: PendingWindow,
    pub completion: Option<WindowCompletion>,
    pub failure: Option<CollectorExecutionError>,
    #[serde(default)]
    pub last_window: Option<PendingWindow>,
    #[serde(default = "one_attempt")]
    pub occurrences: u64,
}
fn one_attempt() -> u64 {
    1
}

/// Versioned, serializable state for exactly one target.
///
/// Persist it in the DB-backed `CollectorStateStore`; serializing this value
/// to an external cache alone is not sufficient for collector durability.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct CollectorState {
    schema_version: u16,
    target: CollectorTarget,
    config: CollectorConfig,
    bootstrap_start: SlackTs,
    watermark: Option<SlackTs>,
    pending: Option<PendingWindow>,
    blocked: Option<BlockedReason>,
    #[serde(default)]
    observation: Option<ObservationState>,
    #[serde(default)]
    reconciliation: Option<ObservationState>,
    #[serde(default)]
    attempts: Vec<CollectorAttempt>,
    #[serde(default)]
    retry_not_before: Option<SlackTs>,
}

impl CollectorState {
    pub fn new(
        target: CollectorTarget,
        config: CollectorConfig,
        bootstrap_start: SlackTs,
    ) -> Result<Self, CollectorError> {
        target.validate()?;
        config.validate()?;
        Ok(Self {
            schema_version: COLLECTOR_STATE_VERSION,
            target,
            config,
            bootstrap_start,
            watermark: None,
            pending: None,
            blocked: None,
            observation: None,
            reconciliation: None,
            attempts: Vec::new(),
            retry_not_before: None,
        })
    }

    pub fn schema_version(&self) -> u16 {
        self.schema_version
    }

    pub fn target(&self) -> &CollectorTarget {
        &self.target
    }

    pub fn config(&self) -> &CollectorConfig {
        &self.config
    }

    pub fn bootstrap_start(&self) -> &SlackTs {
        &self.bootstrap_start
    }

    pub fn watermark(&self) -> Option<&SlackTs> {
        self.watermark.as_ref()
    }

    pub fn pending_window(&self) -> Option<&PendingWindow> {
        self.pending.as_ref()
    }

    pub fn blocked_reason(&self) -> Option<BlockedReason> {
        self.blocked
    }

    /// Configuration changes affect future reservations only. Any already
    /// reserved range remains immutable and is resumed unchanged.
    pub fn set_config(&mut self, config: CollectorConfig) -> Result<(), CollectorError> {
        config.validate()?;
        self.config = config;
        Ok(())
    }

    pub fn validate(&self) -> Result<(), CollectorError> {
        if ![1, COLLECTOR_STATE_VERSION].contains(&self.schema_version) {
            return Err(CollectorError::UnsupportedStateVersion);
        }
        self.target.validate()?;
        self.config.validate()?;
        for attempt in &self.attempts {
            attempt.window.validate_for(&self.target)?;
            if attempt.occurrences == 0 {
                return Err(CollectorError::InvalidState);
            }
            if let Some(last) = &attempt.last_window {
                last.validate_for(&self.target)?;
                if last.latest < attempt.window.latest
                    || !last.observation
                    || !attempt.window.observation
                {
                    return Err(CollectorError::InvalidState);
                }
            }
            if attempt.completion.is_some() == attempt.failure.is_some() {
                return Err(CollectorError::InvalidState);
            }
        }
        if let Some(o) = &self.observation {
            if self.schema_version != COLLECTOR_STATE_VERSION
                || o.scan_through.as_ref().is_some_and(|t| t < &o.start)
            {
                return Err(CollectorError::InvalidState);
            }
            if o.blocked.is_some() && o.pending.is_none() {
                return Err(CollectorError::InvalidState);
            }
            if let Some(p) = &o.pending {
                p.validate_for(&self.target)?;
                if !p.observation
                    || p.oldest < o.start
                    || o.scan_through.as_ref().is_some_and(|t| &p.latest <= t)
                {
                    return Err(CollectorError::InvalidState);
                }
            }
        }
        if let Some(o) = &self.reconciliation {
            if self.schema_version != COLLECTOR_STATE_VERSION
                || o.blocked.is_some() && o.pending.is_none()
            {
                return Err(CollectorError::InvalidState);
            }
            if let Some(p) = &o.pending {
                p.validate_for(&self.target)?;
                if !p.reconciliation || p.oldest != o.start {
                    return Err(CollectorError::InvalidState);
                }
            }
        }
        if let Some(watermark) = &self.watermark
            && watermark < &self.bootstrap_start
        {
            return Err(CollectorError::InvalidState);
        }
        match (&self.pending, self.blocked) {
            (None, Some(_)) => return Err(CollectorError::InvalidState),
            (Some(pending), _) => {
                pending.validate_for(&self.target)?;
                if let Some(watermark) = &self.watermark
                    && (pending.latest <= *watermark || pending.oldest > *watermark)
                {
                    return Err(CollectorError::InvalidState);
                }
                if pending.oldest < self.bootstrap_start {
                    return Err(CollectorError::InvalidState);
                }
            }
            (None, None) => {}
        }
        Ok(())
    }

    pub fn validate_for_target(&self, target: &CollectorTarget) -> Result<(), CollectorError> {
        self.validate()?;
        target.validate()?;
        if &self.target != target {
            return Err(CollectorError::TargetMismatch);
        }
        Ok(())
    }

    /// Plan the next cycle or return the immutable pending reservation.
    ///
    /// The caller must persist state after this returns `Run` and before any
    /// source request is issued. If state already has a pending window, `now`
    /// never changes its bounds or scope key.
    pub fn plan_cycle(&mut self, now: SlackTs) -> Result<CollectorPlan, CollectorError> {
        self.validate()?;
        if let Some(retry) = &self.retry_not_before
            && &now < retry
        {
            return Ok(CollectorPlan::NotDue {
                next_due: retry.clone(),
            });
        }

        if let Some(pending) = &self.pending {
            if now < pending.latest {
                return Err(CollectorError::ClockWentBackwards);
            }
            if let Some(reason) = self.blocked {
                return Ok(CollectorPlan::Blocked {
                    window: pending.clone(),
                    reason,
                });
            }
            return Ok(CollectorPlan::Run(pending.clone()));
        }

        let oldest = if let Some(watermark) = &self.watermark {
            if now < *watermark {
                return Err(CollectorError::ClockWentBackwards);
            }
            let interval = i64::try_from(self.config.interval_micros)
                .map_err(|_| CollectorError::TimeOverflow)?;
            let next_due_micros = watermark
                .micros()
                .checked_add(interval)
                .ok_or(CollectorError::TimeOverflow)?;
            let next_due = slack_ts_from_micros(next_due_micros)?;
            if now < next_due {
                return Ok(CollectorPlan::NotDue { next_due });
            }

            let overlap = i64::try_from(self.config.overlap_micros)
                .map_err(|_| CollectorError::TimeOverflow)?;
            let candidate = watermark
                .micros()
                .checked_sub(overlap)
                .ok_or(CollectorError::TimeOverflow)?;
            // Slack timestamps cannot be negative, and polling must not move
            // earlier than the operator-selected bootstrap lower bound.
            if candidate < 0 {
                self.bootstrap_start.clone()
            } else {
                slack_ts_from_micros(candidate)?.max(self.bootstrap_start.clone())
            }
        } else {
            if now < self.bootstrap_start {
                return Err(CollectorError::InvalidInitialBounds);
            }
            if now == self.bootstrap_start {
                return Err(CollectorError::InvalidWindowBounds);
            }
            self.bootstrap_start.clone()
        };

        if oldest >= now {
            return Err(CollectorError::InvalidWindowBounds);
        }
        let window = PendingWindow::new(&self.target, oldest, now)?;
        self.pending = Some(window.clone());
        self.blocked = None;
        self.validate()?;
        Ok(CollectorPlan::Run(window))
    }

    /// Resolve the current pending window. Unsafe or partial outcomes pin the
    /// watermark and retain the pending window with an explicit stuck reason.
    pub fn complete_success(
        &mut self,
        window: &PendingWindow,
        completion: WindowCompletion,
    ) -> Result<AdvanceDecision, CollectorError> {
        self.validate()?;
        let pending = self
            .pending
            .as_ref()
            .ok_or(CollectorError::NoPendingWindow)?;
        if pending != window {
            return Err(CollectorError::PendingWindowMismatch);
        }

        self.schema_version = COLLECTOR_STATE_VERSION;
        self.retain_attempt(CollectorAttempt {
            window: window.clone(),
            completion: Some(completion.clone()),
            failure: None,
            last_window: None,
            occurrences: 1,
        });
        if let Some(reason) = completion.blocked_reason() {
            self.blocked = Some(reason);
            self.validate()?;
            return Ok(AdvanceDecision::Stuck { reason });
        }

        self.watermark = Some(window.latest.clone());
        self.pending = None;
        self.blocked = None;
        self.validate()?;
        Ok(AdvanceDecision::Advanced {
            watermark: window.latest.clone(),
        })
    }

    pub fn plan_backfill(
        &mut self,
        start: SlackTs,
        end: SlackTs,
        now: SlackTs,
    ) -> Result<CollectorPlan, CollectorError> {
        self.validate()?;
        if end > now {
            return Err(CollectorError::InvalidWindowBounds);
        }
        if let Some(r) = &self.retry_not_before
            && now < *r
        {
            return Ok(CollectorPlan::NotDue {
                next_due: r.clone(),
            });
        }
        self.schema_version = COLLECTOR_STATE_VERSION;
        let o = self.reconciliation.get_or_insert(ObservationState {
            start: start.clone(),
            scan_through: None,
            pending: None,
            blocked: None,
        });
        if o.start != start {
            return Err(CollectorError::InvalidInitialBounds);
        }
        if let Some(p) = &o.pending {
            if p.latest != end {
                return Err(CollectorError::PendingWindowMismatch);
            }
            return Ok(if let Some(reason) = o.blocked {
                CollectorPlan::Blocked {
                    window: p.clone(),
                    reason,
                }
            } else {
                CollectorPlan::Run(p.clone())
            });
        }
        if let Some(done) = &o.scan_through {
            if *done != end {
                return Err(CollectorError::InvalidWindowBounds);
            }
            return Ok(CollectorPlan::NotDue { next_due: now });
        }
        let w = PendingWindow::new_backfill(&self.target, start, end)?;
        o.pending = Some(w.clone());
        self.validate()?;
        Ok(CollectorPlan::Run(w))
    }
    fn complete_backfill(
        &mut self,
        w: &PendingWindow,
        facts: WindowCompletion,
    ) -> Result<Option<BlockedReason>, CollectorError> {
        self.validate()?;
        let o = self
            .reconciliation
            .as_ref()
            .ok_or(CollectorError::InvalidState)?;
        if o.pending.as_ref() != Some(w) {
            return Err(CollectorError::PendingWindowMismatch);
        }
        self.retain_attempt(CollectorAttempt {
            window: w.clone(),
            completion: Some(facts.clone()),
            failure: None,
            last_window: None,
            occurrences: 1,
        });
        let o = self
            .reconciliation
            .as_mut()
            .ok_or(CollectorError::InvalidState)?;
        if let Some(reason) = facts.blocked_reason() {
            o.blocked = Some(reason);
            return Ok(Some(reason));
        }
        o.scan_through = Some(w.latest.clone());
        o.pending = None;
        o.blocked = None;
        self.validate()?;
        Ok(None)
    }
    pub fn retry_secondary_blocked(&mut self, backfill: bool) -> Result<(), CollectorError> {
        self.validate()?;
        let o = if backfill {
            self.reconciliation.as_mut()
        } else {
            self.observation.as_mut()
        }
        .ok_or(CollectorError::WindowNotBlocked)?;
        if o.blocked.take().is_none() {
            return Err(CollectorError::WindowNotBlocked);
        }
        self.validate()
    }
    /// Operator-reviewed replacement of a blocked observation window.
    ///
    /// `retry_secondary_blocked` re-evaluates the same window and therefore the
    /// same append-only page receipts. When those receipts can never pass (for
    /// example a page parsed by an older parser revision that held records the
    /// current revision stores), the window is reissued instead: the same
    /// `latest` and an `oldest` one microsecond earlier. The new bounds give a
    /// new scope key, so history, replies and checkpoints start fresh under the
    /// current parser while the blocked window's receipts stay for audit. The
    /// replacement is an ordinary observation window, so the state stays
    /// readable by the previous collector binary.
    pub fn reissue_blocked_observation(&mut self) -> Result<PendingWindow, CollectorError> {
        self.validate()?;
        let target = self.target.clone();
        let o = self
            .observation
            .as_mut()
            .ok_or(CollectorError::WindowNotBlocked)?;
        if o.blocked.is_none() {
            return Err(CollectorError::WindowNotBlocked);
        }
        let blocked = o.pending.as_ref().ok_or(CollectorError::NoPendingWindow)?;
        let oldest_micros = blocked
            .oldest
            .micros()
            .checked_sub(1)
            .ok_or(CollectorError::InvalidWindowBounds)?;
        if oldest_micros < o.start.micros() {
            return Err(CollectorError::InvalidWindowBounds);
        }
        let window = PendingWindow::new_observation(
            &target,
            slack_ts_from_micros(oldest_micros)?,
            blocked.latest.clone(),
        )?;
        o.pending = Some(window.clone());
        o.blocked = None;
        self.validate()?;
        Ok(window)
    }
    pub fn observation_scan_through(&self) -> Option<&SlackTs> {
        self.observation
            .as_ref()
            .and_then(|o| o.scan_through.as_ref())
    }
    pub fn observation_pending(&self) -> Option<&PendingWindow> {
        self.observation.as_ref().and_then(|o| o.pending.as_ref())
    }
    pub fn attempts(&self) -> &[CollectorAttempt] {
        &self.attempts
    }
    pub fn retry_not_before(&self) -> Option<&SlackTs> {
        self.retry_not_before.as_ref()
    }
    pub fn backfill_cutoff(&self) -> Option<&SlackTs> {
        self.reconciliation.as_ref().and_then(|r| {
            r.pending
                .as_ref()
                .map(|p| &p.latest)
                .or(r.scan_through.as_ref())
        })
    }
    pub fn backfill_pending(&self) -> Option<&PendingWindow> {
        self.reconciliation
            .as_ref()
            .and_then(|r| r.pending.as_ref())
    }

    pub fn plan_observation(
        &mut self,
        start: SlackTs,
        now: SlackTs,
    ) -> Result<CollectorPlan, CollectorError> {
        self.plan_observation_inner(start, now.clone(), now)
    }

    /// External cadence uses wall-clock `now` for retries and an independent
    /// fixed source cutoff. A stale cutoff cannot bypass Retry-After or rewrite
    /// a pending window. Legacy configurations cannot enter this API.
    pub fn plan_scheduled_observation(
        &mut self,
        start: SlackTs,
        now: SlackTs,
        cutoff: SlackTs,
    ) -> Result<CollectorPlan, CollectorError> {
        if !self.config.externally_scheduled || cutoff > now {
            return Err(CollectorError::InvalidConfig);
        }
        self.plan_observation_inner(start, now, cutoff)
    }

    fn plan_observation_inner(
        &mut self,
        start: SlackTs,
        now: SlackTs,
        cutoff: SlackTs,
    ) -> Result<CollectorPlan, CollectorError> {
        self.validate()?;
        if let Some(retry) = &self.retry_not_before
            && &now < retry
        {
            return Ok(CollectorPlan::NotDue {
                next_due: retry.clone(),
            });
        }
        self.schema_version = COLLECTOR_STATE_VERSION;
        if self.reconciliation.as_ref().is_some_and(|r| {
            r.pending
                .as_ref()
                .map(|p| start > p.latest)
                .unwrap_or_else(|| r.scan_through.as_ref().is_some_and(|t| start > *t))
        }) {
            return Err(CollectorError::InvalidInitialBounds);
        }
        let o = self.observation.get_or_insert(ObservationState {
            start: start.clone(),
            scan_through: None,
            pending: None,
            blocked: None,
        });
        if o.start != start {
            return Err(CollectorError::InvalidInitialBounds);
        }
        if let Some(p) = &o.pending {
            if now < p.latest {
                return Err(CollectorError::ClockWentBackwards);
            }
            return Ok(if let Some(reason) = o.blocked {
                CollectorPlan::Blocked {
                    window: p.clone(),
                    reason,
                }
            } else {
                CollectorPlan::Run(p.clone())
            });
        }
        let oldest = if let Some(checkpoint) = &o.scan_through {
            let due = slack_ts_from_micros(
                checkpoint
                    .micros()
                    .checked_add(self.config.interval_micros as i64)
                    .ok_or(CollectorError::TimeOverflow)?,
            )?;
            if now < *checkpoint {
                return Err(CollectorError::ClockWentBackwards);
            }
            if cutoff <= *checkpoint {
                return Ok(CollectorPlan::NotDue { next_due: due });
            }
            if !self.config.externally_scheduled && now < due {
                return Ok(CollectorPlan::NotDue { next_due: due });
            }
            slack_ts_from_micros(
                checkpoint
                    .micros()
                    .saturating_sub(self.config.overlap_micros as i64)
                    .max(o.start.micros()),
            )?
        } else {
            o.start.clone()
        };
        let latest = if self.config.externally_scheduled {
            let basis = o.scan_through.as_ref().unwrap_or(&o.start);
            let capped = slack_ts_from_micros(
                basis
                    .micros()
                    .checked_add(PUBLIC_COLLECTOR_INTERVAL_MICROS as i64)
                    .ok_or(CollectorError::TimeOverflow)?,
            )?;
            cutoff.min(capped)
        } else {
            cutoff
        };
        let window = PendingWindow::new_observation(&self.target, oldest, latest)?;
        o.pending = Some(window.clone());
        self.validate()?;
        Ok(CollectorPlan::Run(window))
    }
    pub fn complete_observation(
        &mut self,
        window: &PendingWindow,
        facts: WindowCompletion,
    ) -> Result<Option<BlockedReason>, CollectorError> {
        self.validate()?;
        let o = self
            .observation
            .as_ref()
            .ok_or(CollectorError::InvalidState)?;
        if o.pending.as_ref() != Some(window) {
            return Err(CollectorError::PendingWindowMismatch);
        }
        self.retain_attempt(CollectorAttempt {
            window: window.clone(),
            completion: Some(facts.clone()),
            failure: None,
            last_window: None,
            occurrences: 1,
        });
        // Only isolated source retention limits may permit another observation window.
        // Held, uncertain, incomplete enumeration and replies remain pinned and blocked.
        let unsafe_reason = if !facts.enumeration_complete {
            Some(BlockedReason::EnumerationIncomplete)
        } else if facts.held_records > 0 {
            Some(BlockedReason::HeldRecords)
        } else if facts.uncertain_events > 0 {
            Some(BlockedReason::StoreUncertain)
        } else if facts.unavailable_threads > 0 {
            Some(BlockedReason::UnavailableThreads)
        } else if !facts.page_integrity_complete
            || (!facts.page_coverage_complete && !facts.source_limited)
        {
            Some(BlockedReason::PageCoverageIncomplete)
        } else {
            None
        };
        let o = self
            .observation
            .as_mut()
            .ok_or(CollectorError::InvalidState)?;
        if let Some(reason) = unsafe_reason {
            o.blocked = Some(reason);
            return Ok(Some(reason));
        }
        o.scan_through = Some(window.latest.clone());
        o.pending = None;
        o.blocked = None;
        self.validate()?;
        Ok(None)
    }
    fn retain_attempt(&mut self, attempt: CollectorAttempt) {
        if attempt
            .completion
            .as_ref()
            .is_some_and(|f| f.blocked_reason().is_none())
        {
            return;
        }
        if let Some(last) = self.attempts.last_mut() {
            if last.window == attempt.window
                && last.completion == attempt.completion
                && last.failure == attempt.failure
            {
                last.occurrences = last.occurrences.saturating_add(1);
                return;
            }
            let limit_only = |a: &CollectorAttempt| {
                a.failure.is_none()
                    && a.window.observation
                    && a.completion.as_ref().is_some_and(|f| {
                        f.source_limited
                            && f.enumeration_complete
                            && f.page_integrity_complete
                            && f.held_records == 0
                            && f.uncertain_events == 0
                            && f.unavailable_threads == 0
                    })
            };
            let end = last.last_window.as_ref().unwrap_or(&last.window);
            if limit_only(last)
                && limit_only(&attempt)
                && attempt.window.oldest <= end.latest
                && attempt.window.latest > end.latest
            {
                last.occurrences = last.occurrences.saturating_add(1);
                if let (Some(a), Some(b)) = (&mut last.completion, &attempt.completion) {
                    a.duplicate_events = a.duplicate_events.saturating_add(b.duplicate_events);
                }
                last.last_window = Some(attempt.window);
                return;
            }
        }
        self.attempts.push(attempt);
    }
    fn record_failure(
        &mut self,
        window: &PendingWindow,
        error: CollectorExecutionError,
    ) -> Result<(), CollectorError> {
        self.schema_version = COLLECTOR_STATE_VERSION;
        self.retain_attempt(CollectorAttempt {
            window: window.clone(),
            completion: None,
            failure: Some(error),
            last_window: None,
            occurrences: 1,
        });
        if let CollectorExecutionError::RateLimited {
            retry_not_before_micros,
        } = error
        {
            self.retry_not_before = Some(slack_ts_from_micros(retry_not_before_micros)?);
        }
        self.validate()
    }

    /// Explicitly allow an operator-directed retry after fixing a blocked
    /// coverage condition. The same pending bounds and scope key are retained.
    pub fn retry_blocked(&mut self) -> Result<PendingWindow, CollectorError> {
        self.validate()?;
        if self.blocked.take().is_none() {
            return Err(CollectorError::WindowNotBlocked);
        }
        let pending = self
            .pending
            .clone()
            .ok_or(CollectorError::NoPendingWindow)?;
        self.validate()?;
        Ok(pending)
    }
}

fn slack_ts_from_micros(micros: i64) -> Result<SlackTs, CollectorError> {
    if micros < 0 {
        return Err(CollectorError::TimestampOutOfRange);
    }
    let seconds = micros / 1_000_000;
    let fraction = micros % 1_000_000;
    SlackTs::parse(&format!("{seconds}.{fraction:06}"))
        .map_err(|_| CollectorError::TimestampOutOfRange)
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum CollectorPlan {
    NotDue {
        next_due: SlackTs,
    },
    Run(PendingWindow),
    Blocked {
        window: PendingWindow,
        reason: BlockedReason,
    },
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum AdvanceDecision {
    Advanced { watermark: SlackTs },
    Stuck { reason: BlockedReason },
}

/// A caller-owned persistent lease epoch bound to one internal collector
/// target. Epoch zero is reserved as invalid; stores must reject older epochs
/// atomically on every write. A fence minted for another target is rejected
/// even when its epoch number happens to match, because equality of epochs
/// across targets carries no authority.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct CollectorFence {
    workspace_id: Uuid,
    channel_id: Uuid,
    epoch: u64,
}

impl CollectorFence {
    pub fn new(target: &CollectorTarget, epoch: u64) -> Result<Self, CollectorError> {
        if epoch == 0 {
            return Err(CollectorError::InvalidFence);
        }
        Ok(Self {
            workspace_id: target.workspace_id(),
            channel_id: target.channel_id(),
            epoch,
        })
    }

    pub const fn epoch(self) -> u64 {
        self.epoch
    }

    /// True only when this fence was minted for exactly this internal target.
    pub fn is_bound_to(self, target: &CollectorTarget) -> bool {
        self.workspace_id == target.workspace_id() && self.channel_id == target.channel_id()
    }

    /// Permission-boundary check run before any state read or write.
    pub fn ensure_bound_to(
        self,
        target: &CollectorTarget,
    ) -> Result<(), CollectorPersistenceError> {
        if self.is_bound_to(target) {
            Ok(())
        } else {
            Err(CollectorPersistenceError::FenceTargetMismatch)
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CollectorPersistenceError {
    StaleFence,
    FenceTargetMismatch,
    Unavailable,
    Conflict,
    InvalidState,
}

impl fmt::Display for CollectorPersistenceError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::StaleFence => "collector fencing epoch is stale",
            Self::FenceTargetMismatch => "collector fence is bound to another target",
            Self::Unavailable => "collector state persistence is unavailable",
            Self::Conflict => "collector state persistence conflicted",
            Self::InvalidState => "collector state persistence rejected invalid state",
        })
    }
}

impl std::error::Error for CollectorPersistenceError {}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CollectorExecutionError {
    SourceFailure,
    ImportFailure,
    ParserFailure,
    AccessRevoked,
    RateLimited { retry_not_before_micros: i64 },
    Cancelled,
}

impl fmt::Display for CollectorExecutionError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::SourceFailure => "collector source execution failed",
            Self::ImportFailure => "collector import execution failed",
            Self::ParserFailure => "collector parser failed",
            Self::AccessRevoked => "collector access revoked",
            Self::RateLimited { .. } => "collector rate limited",
            Self::Cancelled => "collector execution was cancelled",
        })
    }
}

impl std::error::Error for CollectorExecutionError {}

/// The DB-backed implementation must verify that `fence` is still the active
/// per-target lease epoch on both reads and writes. In particular, `persist`
/// must update the JSON/columns and checkpoint state atomically with that test.
#[async_trait]
pub trait CollectorStateStore: Send {
    async fn load(
        &mut self,
        target: &CollectorTarget,
        fence: CollectorFence,
    ) -> Result<Option<CollectorState>, CollectorPersistenceError>;

    async fn persist(
        &mut self,
        state: &CollectorState,
        fence: CollectorFence,
    ) -> Result<(), CollectorPersistenceError>;
}

/// Adapter that connects one reserved range to `run_import` (history and
/// per-parent replies). It should return aggregate coverage only after every
/// expected page/thread operation has completed normally.
#[async_trait]
pub trait CollectorWindowExecutor: Send {
    async fn execute_window(
        &mut self,
        target: &CollectorTarget,
        window: &PendingWindow,
    ) -> Result<WindowCompletion, CollectorExecutionError>;
}

/// In-process scheduler guard. It prevents overlapping cycles through this
/// gate; DB leases/fencing remain necessary for multiple processes or hosts.
#[derive(Debug, Default)]
pub struct CollectorCycleGate {
    running: AtomicBool,
}

impl CollectorCycleGate {
    pub fn try_enter(&self) -> Option<CollectorCyclePermit<'_>> {
        self.running
            .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .ok()
            .map(|_| CollectorCyclePermit { gate: self })
    }
}

pub struct CollectorCyclePermit<'a> {
    gate: &'a CollectorCycleGate,
}

impl Drop for CollectorCyclePermit<'_> {
    fn drop(&mut self) {
        self.gate.running.store(false, Ordering::Release);
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum CollectorCycleResult {
    NotDue {
        next_due: SlackTs,
    },
    Advanced {
        window: PendingWindow,
        watermark: SlackTs,
    },
    Observed {
        window: PendingWindow,
        scan_through: SlackTs,
        facts: WindowCompletion,
    },
    Stuck {
        window: PendingWindow,
        reason: BlockedReason,
    },
    Blocked {
        window: PendingWindow,
        reason: BlockedReason,
    },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CollectorError {
    InvalidTarget,
    InvalidConfig,
    InvalidState,
    UnsupportedStateVersion,
    TargetMismatch,
    ClockWentBackwards,
    InvalidInitialBounds,
    InvalidWindowBounds,
    TimeOverflow,
    TimestampOutOfRange,
    NoPendingWindow,
    PendingWindowMismatch,
    WindowNotBlocked,
    InvalidFence,
}

impl fmt::Display for CollectorError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::InvalidTarget => "collector target is invalid",
            Self::InvalidConfig => "collector configuration is invalid",
            Self::InvalidState => "collector state is invalid",
            Self::UnsupportedStateVersion => "collector state version is unsupported",
            Self::TargetMismatch => "collector state does not match its target",
            Self::ClockWentBackwards => "collector clock moved behind its reserved watermark",
            Self::InvalidInitialBounds => "collector bootstrap starts after the current time",
            Self::InvalidWindowBounds => "collector time window is empty or invalid",
            Self::TimeOverflow => "collector time arithmetic overflowed",
            Self::TimestampOutOfRange => "collector timestamp is out of range",
            Self::NoPendingWindow => "collector has no pending window",
            Self::PendingWindowMismatch => "collector pending window does not match",
            Self::WindowNotBlocked => "collector window is not blocked",
            Self::InvalidFence => "collector fencing epoch is invalid",
        })
    }
}

impl std::error::Error for CollectorError {}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CollectorRunError {
    State(CollectorError),
    Persistence(CollectorPersistenceError),
    Execution(CollectorExecutionError),
    AlreadyRunning,
}

impl fmt::Display for CollectorRunError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::State(error) => fmt::Display::fmt(error, formatter),
            Self::Persistence(error) => fmt::Display::fmt(error, formatter),
            Self::Execution(error) => fmt::Display::fmt(error, formatter),
            Self::AlreadyRunning => formatter.write_str("collector cycle is already running"),
        }
    }
}

impl std::error::Error for CollectorRunError {}

impl From<CollectorError> for CollectorRunError {
    fn from(error: CollectorError) -> Self {
        Self::State(error)
    }
}

impl From<CollectorPersistenceError> for CollectorRunError {
    fn from(error: CollectorPersistenceError) -> Self {
        Self::Persistence(error)
    }
}

impl From<CollectorExecutionError> for CollectorRunError {
    fn from(error: CollectorExecutionError) -> Self {
        Self::Execution(error)
    }
}

/// Run at most one cycle for a target.
///
/// `bootstrap_start` is consumed only when no persisted state exists. `config`
/// is persisted as the current target configuration; changing it never alters
/// an already reserved window. Any executor error leaves the durable pending
/// reservation for an exact-scope retry. `now` is supplied by the caller so
/// tests and the CLI use the same explicit clock boundary.
#[allow(clippy::too_many_arguments)]
pub async fn run_collector_cycle<S, E>(
    state_store: &mut S,
    executor: &mut E,
    target: &CollectorTarget,
    config: CollectorConfig,
    bootstrap_start: SlackTs,
    now: SlackTs,
    fence: CollectorFence,
    gate: &CollectorCycleGate,
) -> Result<CollectorCycleResult, CollectorRunError>
where
    S: CollectorStateStore,
    E: CollectorWindowExecutor,
{
    let _permit = gate.try_enter().ok_or(CollectorRunError::AlreadyRunning)?;
    target.validate()?;
    fence.ensure_bound_to(target)?;
    config.validate()?;

    let loaded = state_store.load(target, fence).await?;
    let mut state = match loaded {
        Some(state) => {
            state.validate_for_target(target)?;
            state
        }
        None => CollectorState::new(target.clone(), config.clone(), bootstrap_start)?,
    };
    let config_changed = state.config != config;
    if config_changed {
        state.set_config(config)?;
    }

    match state.plan_cycle(now)? {
        CollectorPlan::NotDue { next_due } => {
            if config_changed {
                state_store.persist(&state, fence).await?;
            }
            Ok(CollectorCycleResult::NotDue { next_due })
        }
        CollectorPlan::Blocked { window, reason } => {
            if config_changed {
                state_store.persist(&state, fence).await?;
            }
            Ok(CollectorCycleResult::Blocked { window, reason })
        }
        CollectorPlan::Run(window) => {
            // Reservation must reach durable storage before fetch. A restart
            // loads precisely this immutable window and deterministic scope.
            state_store.persist(&state, fence).await?;
            let completion = match executor.execute_window(target, &window).await {
                Ok(facts) => facts,
                Err(error) => {
                    state.record_failure(&window, error)?;
                    state_store.persist(&state, fence).await?;
                    return Err(error.into());
                }
            };
            match state.complete_success(&window, completion)? {
                AdvanceDecision::Advanced { watermark } => {
                    state_store.persist(&state, fence).await?;
                    Ok(CollectorCycleResult::Advanced { window, watermark })
                }
                AdvanceDecision::Stuck { reason } => {
                    state_store.persist(&state, fence).await?;
                    Ok(CollectorCycleResult::Stuck { window, reason })
                }
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_secondary_cycle<S: CollectorStateStore, E: CollectorWindowExecutor>(
    store: &mut S,
    executor: &mut E,
    target: &CollectorTarget,
    config: CollectorConfig,
    historical_start: SlackTs,
    observation_start: SlackTs,
    now: SlackTs,
    fence: CollectorFence,
    gate: &CollectorCycleGate,
    backfill_end: Option<SlackTs>,
    observation_cutoff: Option<SlackTs>,
) -> Result<CollectorCycleResult, CollectorRunError> {
    let _permit = gate.try_enter().ok_or(CollectorRunError::AlreadyRunning)?;
    target.validate()?;
    fence.ensure_bound_to(target)?;
    let mut state = match store.load(target, fence).await? {
        Some(s) => s,
        None => CollectorState::new(target.clone(), config.clone(), historical_start)?,
    };
    state.validate_for_target(target)?;
    state.set_config(config)?;
    let plan = if let Some(end) = backfill_end.clone() {
        state.plan_backfill(observation_start, end, now)?
    } else if let Some(cutoff) = observation_cutoff {
        state.plan_scheduled_observation(observation_start, now, cutoff)?
    } else {
        state.plan_observation(observation_start, now)?
    };
    match plan {
        CollectorPlan::NotDue { next_due } => {
            store.persist(&state, fence).await?;
            Ok(CollectorCycleResult::NotDue { next_due })
        }
        CollectorPlan::Blocked { window, reason } => {
            store.persist(&state, fence).await?;
            Ok(CollectorCycleResult::Blocked { window, reason })
        }
        CollectorPlan::Run(window) => {
            store.persist(&state, fence).await?;
            let facts = match executor.execute_window(target, &window).await {
                Ok(f) => f,
                Err(e) => {
                    state.record_failure(&window, e)?;
                    store.persist(&state, fence).await?;
                    return Err(e.into());
                }
            };
            let reason = if backfill_end.is_some() {
                state.complete_backfill(&window, facts.clone())?
            } else {
                state.complete_observation(&window, facts.clone())?
            };
            store.persist(&state, fence).await?;
            Ok(if let Some(reason) = reason {
                CollectorCycleResult::Stuck { window, reason }
            } else {
                CollectorCycleResult::Observed {
                    scan_through: window.latest.clone(),
                    window,
                    facts,
                }
            })
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub async fn run_observation_cycle<S: CollectorStateStore, E: CollectorWindowExecutor>(
    store: &mut S,
    exec: &mut E,
    target: &CollectorTarget,
    config: CollectorConfig,
    historical_start: SlackTs,
    start: SlackTs,
    now: SlackTs,
    fence: CollectorFence,
    gate: &CollectorCycleGate,
) -> Result<CollectorCycleResult, CollectorRunError> {
    run_secondary_cycle(
        store,
        exec,
        target,
        config,
        historical_start,
        start,
        now,
        fence,
        gate,
        None,
        None,
    )
    .await
}
#[allow(clippy::too_many_arguments)]
pub async fn run_backfill_cycle<S: CollectorStateStore, E: CollectorWindowExecutor>(
    store: &mut S,
    exec: &mut E,
    target: &CollectorTarget,
    config: CollectorConfig,
    historical_start: SlackTs,
    start: SlackTs,
    end: SlackTs,
    now: SlackTs,
    fence: CollectorFence,
    gate: &CollectorCycleGate,
) -> Result<CollectorCycleResult, CollectorRunError> {
    run_secondary_cycle(
        store,
        exec,
        target,
        config,
        historical_start,
        start,
        now,
        fence,
        gate,
        Some(end),
        None,
    )
    .await
}

/// Explicit public scheduler entry. Retry deadlines use actual wall clock;
/// source coverage uses the independently pinned phase cutoff and bounded spans.
#[allow(clippy::too_many_arguments)]
pub async fn run_scheduled_observation_cycle<S: CollectorStateStore, E: CollectorWindowExecutor>(
    store: &mut S,
    exec: &mut E,
    target: &CollectorTarget,
    config: CollectorConfig,
    historical_start: SlackTs,
    start: SlackTs,
    now: SlackTs,
    cutoff: SlackTs,
    fence: CollectorFence,
    gate: &CollectorCycleGate,
) -> Result<CollectorCycleResult, CollectorRunError> {
    run_secondary_cycle(
        store,
        exec,
        target,
        config,
        historical_start,
        start,
        now,
        fence,
        gate,
        None,
        Some(cutoff),
    )
    .await
}

#[cfg(test)]
mod tests {
    use std::collections::{HashMap, VecDeque};

    use super::*;

    const WORKSPACE_A: &str = "11111111-1111-4111-8111-111111111111";
    const CHANNEL_A: &str = "22222222-2222-4222-8222-222222222222";
    const WORKSPACE_B: &str = "33333333-3333-4333-8333-333333333333";
    const CHANNEL_B: &str = "44444444-4444-4444-8444-444444444444";
    const ONE_MONTH_START: &str = "1700000000.000000";

    fn ts(raw: &str) -> SlackTs {
        SlackTs::parse(raw).expect("synthetic timestamp")
    }

    fn target_a() -> CollectorTarget {
        CollectorTarget::new(
            Uuid::parse_str(WORKSPACE_A).unwrap(),
            Uuid::parse_str(CHANNEL_A).unwrap(),
            "T_SYN_A",
            "C_SYN_A",
        )
        .unwrap()
    }

    fn target_b() -> CollectorTarget {
        CollectorTarget::new(
            Uuid::parse_str(WORKSPACE_B).unwrap(),
            Uuid::parse_str(CHANNEL_B).unwrap(),
            "T_SYN_B",
            "C_SYN_B",
        )
        .unwrap()
    }

    fn observation_between(oldest: i64, latest: i64) -> PendingWindow {
        PendingWindow::new_observation(
            &target_a(),
            slack_ts_from_micros(oldest).unwrap(),
            slack_ts_from_micros(latest).unwrap(),
        )
        .unwrap()
    }

    #[test]
    fn each_channel_reads_older_history_once_in_every_revisit_period() {
        let period = PUBLIC_COLLECTOR_INTERVAL_MICROS as i64;
        let revisit = PUBLIC_REVISIT_PERIOD_MICROS as i64;
        let per_revisit = revisit / period;
        assert_eq!(per_revisit, 12);
        let (start, overlap) = (1_700_000_000_123_456_i64, 300_000_000_i64);
        let channels: Vec<Uuid> = (1..=172_u128).map(Uuid::from_u128).collect();
        let windows = 12 * per_revisit;
        let mut slots = std::collections::BTreeMap::new();
        for channel in &channels {
            let reading: Vec<i64> = (0..windows)
                .filter(|index| {
                    let latest = start + (index + 1) * period;
                    observation_between(latest - period - overlap, latest).reads_older(*channel)
                })
                .collect();
            assert_eq!(reading.len(), 12);
            assert!(
                reading
                    .windows(2)
                    .all(|pair| pair[1] - pair[0] == per_revisit)
            );
            *slots.entry(reading[0]).or_insert(0_u32) += 1;
        }
        // The channels are spread over all twelve slots, not read at once.
        assert_eq!(slots.len(), 12);
        assert!(slots.values().all(|count| *count < 30), "{slots:?}");
    }

    #[test]
    fn no_revisit_slot_is_passed_over_when_window_ends_advance_by_less_than_a_period() {
        let period = PUBLIC_COLLECTOR_INTERVAL_MICROS as i64;
        let revisit = PUBLIC_REVISIT_PERIOD_MICROS as i64;
        let channel = Uuid::from_u128(7);
        let start = 1_700_000_000_000_000_i64;
        let mut latest = start;
        let mut read_at = vec![];
        // Uneven steps, as catching up and a moved phase grid make them.
        for step in (0..400_i64).map(|n| period - (n * 7_919_000_017) % (period - 1_000_000)) {
            let oldest = latest;
            latest += step;
            let window = observation_between(oldest, latest);
            if window.reads_older(channel) {
                read_at.push(latest);
            }
            // The same stored bounds give the same answer on every resume.
            assert_eq!(
                window.reads_older(channel),
                window.clone().reads_older(channel)
            );
        }
        assert!(read_at.len() >= ((latest - start) / revisit) as usize);
        assert!(
            read_at
                .windows(2)
                .all(|pair| pair[1] - pair[0] <= revisit + period),
            "a slot was passed over"
        );
    }

    #[test]
    fn backfill_and_wider_pending_windows_always_read_older_history() {
        let hour = 3_600_000_000_i64;
        let start = 1_700_000_000_000_000_i64;
        let channels: Vec<Uuid> = (1..=24_u128).map(Uuid::from_u128).collect();
        // A 48-hour window left pending from the longer period, with overlap.
        let wide = observation_between(start, start + 48 * hour + 300_000_000);
        assert!(channels.iter().all(|channel| wide.reads_older(*channel)));
        let backfill = PendingWindow::new_backfill(
            &target_a(),
            slack_ts_from_micros(start).unwrap(),
            slack_ts_from_micros(start + hour).unwrap(),
        )
        .unwrap();
        assert!(
            channels
                .iter()
                .all(|channel| backfill.reads_older(*channel))
        );
        // The widest window this period reserves does not count as wider.
        let widest = observation_between(start, start + 5 * hour);
        assert!(channels.iter().any(|channel| !widest.reads_older(*channel)));
    }

    #[test]
    fn public_4h_constructor_is_explicit_and_legacy_json_and_bounds_stay_unchanged() {
        let period = Duration::from_secs(14400);
        assert!(CollectorConfig::new(period, Duration::from_secs(600)).is_err());
        assert!(
            CollectorConfig::from_micros(PUBLIC_COLLECTOR_INTERVAL_MICROS, 600_000_000).is_err()
        );
        let public = CollectorConfig::public_schedule(Duration::from_secs(600)).unwrap();
        assert_eq!(public.interval(), period);
        assert!(CollectorConfig::public_schedule(Duration::from_secs(3601)).is_err());
        for overlap in [Duration::ZERO, Duration::from_micros(999_999)] {
            assert!(CollectorConfig::public_schedule(overlap).is_err());
        }
        assert!(CollectorConfig::public_schedule(Duration::from_secs(1)).is_ok());
        assert!(CollectorConfig::public_schedule(Duration::from_secs(3600)).is_ok());
        assert!(CollectorConfig::new(Duration::from_secs(60), Duration::ZERO).is_ok());
        let legacy: CollectorConfig =
            serde_json::from_str(r#"{"interval_micros":60000000,"overlap_micros":600000000}"#)
                .unwrap();
        assert!(legacy.validate().is_ok());
        assert!(!legacy.externally_scheduled);
        assert!(
            serde_json::to_value(&legacy)
                .unwrap()
                .get("externally_scheduled")
                .is_none()
        );
        let encoded = serde_json::to_string(&public).unwrap();
        assert!(
            serde_json::from_str::<CollectorConfig>(&encoded)
                .unwrap()
                .validate()
                .is_ok()
        );
        let malformed: CollectorConfig = serde_json::from_str(
            r#"{"interval_micros":60000000,"overlap_micros":0,"externally_scheduled":true}"#,
        )
        .unwrap();
        assert!(malformed.validate().is_err());
        let unsafe_public: CollectorConfig = serde_json::from_str(
            r#"{"interval_micros":172800000000,"overlap_micros":0,"externally_scheduled":true}"#,
        )
        .unwrap();
        assert!(unsafe_public.validate().is_err());
    }

    #[test]
    fn public_positive_overlap_recovers_exclusive_phase_boundary_in_next_window() {
        let start = ts(ONE_MONTH_START);
        let boundary =
            slack_ts_from_micros(start.micros() + PUBLIC_COLLECTOR_INTERVAL_MICROS as i64).unwrap();
        let next =
            slack_ts_from_micros(boundary.micros() + PUBLIC_COLLECTOR_INTERVAL_MICROS as i64)
                .unwrap();
        let mut state = CollectorState::new(
            target_a(),
            CollectorConfig::public_schedule(Duration::from_secs(1)).unwrap(),
            start.clone(),
        )
        .unwrap();
        let CollectorPlan::Run(first) = state
            .plan_scheduled_observation(start.clone(), boundary.clone(), boundary.clone())
            .unwrap()
        else {
            panic!("first phase")
        };
        assert_eq!(first.latest(), &boundary);
        state
            .complete_observation(&first, WindowCompletion::complete())
            .unwrap();
        let CollectorPlan::Run(second) = state
            .plan_scheduled_observation(start, next.clone(), next)
            .unwrap()
        else {
            panic!("second phase")
        };
        // Both endpoints remain exclusive: the excluded first latest is strictly
        // inside the following scope, without changing any original source ts.
        assert_eq!(second.oldest().micros(), boundary.micros() - 1_000_000);
        assert!(second.oldest() < &boundary && &boundary < second.latest());
    }

    #[test]
    fn scheduled_source_windows_are_bounded_and_bridge_backlog_without_skipping_the_tail() {
        let start = ts(ONE_MONTH_START);
        let cutoff = slack_ts_from_micros(
            start.micros() + PUBLIC_COLLECTOR_INTERVAL_MICROS as i64 * 2 + 123_000_000,
        )
        .unwrap();
        let mut state = CollectorState::new(
            target_a(),
            CollectorConfig::public_schedule(Duration::from_secs(600)).unwrap(),
            start.clone(),
        )
        .unwrap();
        for index in 0..3 {
            let CollectorPlan::Run(window) = state
                .plan_scheduled_observation(start.clone(), cutoff.clone(), cutoff.clone())
                .unwrap()
            else {
                panic!("bounded backlog")
            };
            assert!(
                window.latest().micros() - window.oldest().micros()
                    <= PUBLIC_COLLECTOR_INTERVAL_MICROS as i64 + 600_000_000
            );
            if index == 0 {
                assert_eq!(window.oldest(), &start);
            }
            if index == 2 {
                assert_eq!(window.latest(), &cutoff);
            }
            state
                .complete_observation(&window, WindowCompletion::complete())
                .unwrap();
        }
        assert_eq!(state.observation_scan_through(), Some(&cutoff));
        assert!(state.watermark().is_none());
        assert!(
            state
                .plan_scheduled_observation(
                    start,
                    cutoff.clone(),
                    slack_ts_from_micros(cutoff.micros() + 1).unwrap()
                )
                .is_err()
        );
    }

    #[test]
    fn old_60s_pending_window_and_retry_deadline_survive_public_upgrade_and_restart() {
        let start = ts(ONE_MONTH_START);
        let end =
            slack_ts_from_micros(start.micros() + PUBLIC_COLLECTOR_INTERVAL_MICROS as i64 * 3)
                .unwrap();
        let mut state = CollectorState::new(
            target_a(),
            CollectorConfig::new(Duration::from_secs(60), Duration::from_secs(600)).unwrap(),
            start.clone(),
        )
        .unwrap();
        let CollectorPlan::Run(window) =
            state.plan_observation(start.clone(), end.clone()).unwrap()
        else {
            panic!("legacy pending")
        };
        state
            .set_config(CollectorConfig::public_schedule(Duration::from_secs(600)).unwrap())
            .unwrap();
        let retry = slack_ts_from_micros(end.micros() + 3_600_000_000).unwrap();
        state
            .record_failure(
                &window,
                CollectorExecutionError::RateLimited {
                    retry_not_before_micros: retry.micros(),
                },
            )
            .unwrap();
        let mut restarted: CollectorState =
            serde_json::from_str(&serde_json::to_string(&state).unwrap()).unwrap();
        assert!(matches!(
            restarted
                .plan_scheduled_observation(start.clone(), end.clone(), end.clone())
                .unwrap(),
            CollectorPlan::NotDue { .. }
        ));
        let CollectorPlan::Run(resumed) = restarted
            .plan_scheduled_observation(start, retry, end)
            .unwrap()
        else {
            panic!("resume after actual deadline")
        };
        assert_eq!(resumed, window);
        assert!(
            resumed.latest().micros() - resumed.oldest().micros()
                > PUBLIC_COLLECTOR_INTERVAL_MICROS as i64
        );
    }

    #[derive(Default)]
    struct MemoryCollectorStateStore {
        states: HashMap<CollectorTarget, CollectorState>,
        epochs: HashMap<CollectorTarget, u64>,
        persistence_calls: usize,
        fail_next_persist: bool,
        fail_on_persist_call: Option<usize>,
    }

    impl MemoryCollectorStateStore {
        fn acquire_test_lease(&mut self, target: &CollectorTarget, epoch: u64) {
            self.epochs.insert(target.clone(), epoch);
        }

        fn check_fence(
            &self,
            target: &CollectorTarget,
            fence: CollectorFence,
        ) -> Result<(), CollectorPersistenceError> {
            fence.ensure_bound_to(target)?;
            match self.epochs.get(target) {
                Some(epoch) if *epoch == fence.epoch() => Ok(()),
                _ => Err(CollectorPersistenceError::StaleFence),
            }
        }

        fn state(&self, target: &CollectorTarget) -> Option<&CollectorState> {
            self.states.get(target)
        }
    }

    #[async_trait]
    impl CollectorStateStore for MemoryCollectorStateStore {
        async fn load(
            &mut self,
            target: &CollectorTarget,
            fence: CollectorFence,
        ) -> Result<Option<CollectorState>, CollectorPersistenceError> {
            self.check_fence(target, fence)?;
            Ok(self.states.get(target).cloned())
        }

        async fn persist(
            &mut self,
            state: &CollectorState,
            fence: CollectorFence,
        ) -> Result<(), CollectorPersistenceError> {
            self.check_fence(state.target(), fence)?;
            state
                .validate()
                .map_err(|_| CollectorPersistenceError::InvalidState)?;
            let next_call = self.persistence_calls.saturating_add(1);
            if self.fail_next_persist || self.fail_on_persist_call == Some(next_call) {
                self.fail_next_persist = false;
                self.fail_on_persist_call = None;
                return Err(CollectorPersistenceError::Unavailable);
            }
            self.persistence_calls = next_call;
            self.states.insert(state.target.clone(), state.clone());
            Ok(())
        }
    }

    enum MockExecutionReply {
        Complete(WindowCompletion),
        Fail(CollectorExecutionError),
    }

    #[derive(Default)]
    struct MockWindowExecutor {
        replies: VecDeque<MockExecutionReply>,
        windows: Vec<PendingWindow>,
    }

    #[async_trait]
    impl CollectorWindowExecutor for MockWindowExecutor {
        async fn execute_window(
            &mut self,
            _target: &CollectorTarget,
            window: &PendingWindow,
        ) -> Result<WindowCompletion, CollectorExecutionError> {
            self.windows.push(window.clone());
            match self
                .replies
                .pop_front()
                .unwrap_or(MockExecutionReply::Complete(WindowCompletion::complete()))
            {
                MockExecutionReply::Complete(completion) => Ok(completion),
                MockExecutionReply::Fail(error) => Err(error),
            }
        }
    }

    fn fence_for(target: &CollectorTarget) -> CollectorFence {
        CollectorFence::new(target, 1).unwrap()
    }

    #[tokio::test]
    async fn fence_bound_to_another_target_is_refused_even_with_equal_epoch() {
        let target = target_a();
        let other = target_b();
        // Both channels sit at epoch 1: equal epoch numbers alone grant nothing.
        let mut store = MemoryCollectorStateStore::default();
        store.acquire_test_lease(&target, 1);
        store.acquire_test_lease(&other, 1);
        let foreign = fence_for(&other);
        assert_eq!(foreign.epoch(), fence_for(&target).epoch());
        assert!(!foreign.is_bound_to(&target));
        assert_eq!(
            foreign.ensure_bound_to(&target),
            Err(CollectorPersistenceError::FenceTargetMismatch)
        );
        assert!(matches!(
            store.load(&target, foreign).await,
            Err(CollectorPersistenceError::FenceTargetMismatch)
        ));
        let mut executor = MockWindowExecutor::default();
        let gate = CollectorCycleGate::default();
        let result = run_collector_cycle(
            &mut store,
            &mut executor,
            &target,
            CollectorConfig::default(),
            ts(ONE_MONTH_START),
            ts("1700000600.000000"),
            foreign,
            &gate,
        )
        .await;
        assert_eq!(
            result,
            Err(CollectorRunError::Persistence(
                CollectorPersistenceError::FenceTargetMismatch
            ))
        );
        assert!(executor.windows.is_empty());
        assert!(store.state(&target).is_none());
        assert!(store.state(&other).is_none());
        // The same target's fence keeps its normal authority.
        assert!(fence_for(&target).is_bound_to(&target));
        assert!(fence_for(&target).ensure_bound_to(&target).is_ok());
    }

    #[test]
    fn defaults_are_five_minute_interval_and_ten_minute_overlap() {
        let config = CollectorConfig::default();
        assert_eq!(config.interval_micros(), 300_000_000);
        assert_eq!(config.overlap_micros(), 600_000_000);
        assert!(config.validate().is_ok());
    }

    #[test]
    fn config_rejects_zero_oversized_and_submicrosecond_durations() {
        assert_eq!(
            CollectorConfig::new(Duration::ZERO, Duration::from_secs(1)),
            Err(CollectorError::InvalidConfig)
        );
        assert_eq!(
            CollectorConfig::new(Duration::from_secs(3_601), Duration::ZERO),
            Err(CollectorError::InvalidConfig)
        );
        assert_eq!(
            CollectorConfig::new(Duration::from_nanos(1), Duration::ZERO),
            Err(CollectorError::InvalidConfig)
        );
    }

    #[test]
    fn state_serialization_is_versioned_and_validated() {
        let state =
            CollectorState::new(target_a(), CollectorConfig::default(), ts(ONE_MONTH_START))
                .unwrap();
        let json = serde_json::to_string(&state).unwrap();
        assert!(json.contains("\"schema_version\":2"));
        assert!(json.contains("\"bootstrap_start\":\"1700000000.000000\""));
        assert_eq!(
            serde_json::from_str::<CollectorState>(&json)
                .unwrap()
                .validate(),
            Ok(())
        );

        let mut future: serde_json::Value = serde_json::from_str(&json).unwrap();
        future["schema_version"] = serde_json::json!(3);
        let future: CollectorState = serde_json::from_value(future).unwrap();
        assert_eq!(
            future.validate(),
            Err(CollectorError::UnsupportedStateVersion)
        );
    }

    #[test]
    fn bootstrap_reserves_exact_window_and_resume_keeps_its_scope() {
        let mut state =
            CollectorState::new(target_a(), CollectorConfig::default(), ts(ONE_MONTH_START))
                .unwrap();
        let first = match state.plan_cycle(ts("1700000600.000123")).unwrap() {
            CollectorPlan::Run(window) => window,
            plan => panic!("unexpected plan: {plan:?}"),
        };
        assert_eq!(first.oldest(), &ts(ONE_MONTH_START));
        assert_eq!(first.latest(), &ts("1700000600.000123"));
        let later_now = ts("1700000900.000456");
        let resumed = match state.plan_cycle(later_now).unwrap() {
            CollectorPlan::Run(window) => window,
            plan => panic!("unexpected plan: {plan:?}"),
        };
        assert_eq!(resumed, first);
        assert_eq!(resumed.scope_key(), first.scope_key());
        assert_eq!(
            resumed.replies_scope_key(&ts("1700000600.000001")),
            first.replies_scope_key(&ts("1700000600.000001"))
        );
    }

    #[test]
    fn two_successful_cycles_overlap_idempotently_but_use_new_scope_keys() {
        let mut state =
            CollectorState::new(target_a(), CollectorConfig::default(), ts(ONE_MONTH_START))
                .unwrap();
        let first = match state.plan_cycle(ts("1700000600.000000")).unwrap() {
            CollectorPlan::Run(window) => window,
            plan => panic!("unexpected plan: {plan:?}"),
        };
        let mut completion = WindowCompletion::complete();
        completion.duplicate_events = 4;
        assert_eq!(
            state.complete_success(&first, completion).unwrap(),
            AdvanceDecision::Advanced {
                watermark: ts("1700000600.000000")
            }
        );

        assert_eq!(
            state.plan_cycle(ts("1700000899.999999")).unwrap(),
            CollectorPlan::NotDue {
                next_due: ts("1700000900.000000")
            }
        );
        let second = match state.plan_cycle(ts("1700000900.000000")).unwrap() {
            CollectorPlan::Run(window) => window,
            plan => panic!("unexpected plan: {plan:?}"),
        };
        assert_eq!(second.oldest(), &ts("1700000000.000000"));
        assert_eq!(second.latest(), &ts("1700000900.000000"));
        assert_ne!(first.scope_key(), second.scope_key());
        assert_eq!(
            state.complete_success(&second, WindowCompletion::complete()),
            Ok(AdvanceDecision::Advanced {
                watermark: ts("1700000900.000000")
            })
        );
    }

    #[test]
    fn source_limited_precedes_page_gap_and_preserves_pending_watermark_and_facts() {
        let mut state =
            CollectorState::new(target_a(), CollectorConfig::default(), ts(ONE_MONTH_START))
                .unwrap();
        let first = match state.plan_cycle(ts("1700000600.000000")).unwrap() {
            CollectorPlan::Run(window) => window,
            _ => panic!("synthetic first window"),
        };
        state
            .complete_success(&first, WindowCompletion::complete())
            .unwrap();
        let watermark = state.watermark().cloned();
        let window = match state.plan_cycle(ts("1700000900.000000")).unwrap() {
            CollectorPlan::Run(window) => window,
            _ => panic!("synthetic next window"),
        };
        let facts = WindowCompletion {
            enumeration_complete: true,
            page_coverage_complete: false,
            page_integrity_complete: true,
            source_limited: true,
            held_records: 2,
            uncertain_events: 3,
            unavailable_threads: 4,
            duplicate_events: 5,
        };
        let retained: WindowCompletion =
            serde_json::from_str(&serde_json::to_string(&facts).unwrap()).unwrap();
        assert_eq!(retained, facts);
        assert_eq!(facts.blocked_reason(), Some(BlockedReason::SourceLimited));
        assert_eq!(
            state.complete_success(&window, facts.clone()),
            Ok(AdvanceDecision::Stuck {
                reason: BlockedReason::SourceLimited
            })
        );
        assert_eq!(state.watermark().cloned(), watermark);
        assert_eq!(state.pending_window(), Some(&window));
        assert_eq!(state.blocked_reason(), Some(BlockedReason::SourceLimited));
        assert_eq!(facts, retained);
        assert_eq!(
            state.plan_cycle(ts("1700001200.000000")).unwrap(),
            CollectorPlan::Blocked {
                window,
                reason: BlockedReason::SourceLimited
            }
        );
    }

    #[test]
    fn partial_coverage_sticks_fail_closed_and_explicit_retry_keeps_same_scope() {
        let cases = [
            (
                WindowCompletion {
                    enumeration_complete: false,
                    ..WindowCompletion::complete()
                },
                BlockedReason::EnumerationIncomplete,
            ),
            (
                WindowCompletion {
                    page_coverage_complete: false,
                    ..WindowCompletion::complete()
                },
                BlockedReason::PageCoverageIncomplete,
            ),
            (
                WindowCompletion {
                    held_records: 1,
                    ..WindowCompletion::complete()
                },
                BlockedReason::HeldRecords,
            ),
            (
                WindowCompletion {
                    uncertain_events: 1,
                    ..WindowCompletion::complete()
                },
                BlockedReason::StoreUncertain,
            ),
            (
                WindowCompletion {
                    source_limited: true,
                    ..WindowCompletion::complete()
                },
                BlockedReason::SourceLimited,
            ),
            (
                WindowCompletion {
                    enumeration_complete: true,
                    page_coverage_complete: false,
                    source_limited: true,
                    ..WindowCompletion::default()
                },
                BlockedReason::SourceLimited,
            ),
            (
                WindowCompletion {
                    unavailable_threads: 1,
                    ..WindowCompletion::complete()
                },
                BlockedReason::UnavailableThreads,
            ),
        ];

        for (completion, expected_reason) in cases {
            let mut state =
                CollectorState::new(target_a(), CollectorConfig::default(), ts(ONE_MONTH_START))
                    .unwrap();
            let window = match state.plan_cycle(ts("1700000600.000000")).unwrap() {
                CollectorPlan::Run(window) => window,
                plan => panic!("unexpected plan: {plan:?}"),
            };
            assert_eq!(
                state.complete_success(&window, completion),
                Ok(AdvanceDecision::Stuck {
                    reason: expected_reason
                })
            );
            assert_eq!(state.watermark(), None);
            assert_eq!(state.blocked_reason(), Some(expected_reason));
            assert_eq!(
                state.plan_cycle(ts("1700000900.000000")).unwrap(),
                CollectorPlan::Blocked {
                    window: window.clone(),
                    reason: expected_reason,
                }
            );
            assert_eq!(state.retry_blocked().unwrap(), window);
            assert_eq!(state.blocked_reason(), None);
            assert_eq!(
                state.plan_cycle(ts("1700000900.000000")).unwrap(),
                CollectorPlan::Run(window)
            );
        }
    }

    #[tokio::test]
    async fn failed_fetch_and_crash_restart_resume_the_durable_same_scope() {
        let target = target_a();
        let mut store = MemoryCollectorStateStore::default();
        store.acquire_test_lease(&target, 1);
        let mut executor = MockWindowExecutor {
            replies: VecDeque::from([MockExecutionReply::Fail(
                CollectorExecutionError::SourceFailure,
            )]),
            ..MockWindowExecutor::default()
        };
        let gate = CollectorCycleGate::default();
        let first_result = run_collector_cycle(
            &mut store,
            &mut executor,
            &target,
            CollectorConfig::default(),
            ts(ONE_MONTH_START),
            ts("1700000600.000000"),
            fence_for(&target),
            &gate,
        )
        .await;
        assert_eq!(
            first_result,
            Err(CollectorRunError::Execution(
                CollectorExecutionError::SourceFailure
            ))
        );
        let reserved = store
            .state(&target)
            .and_then(CollectorState::pending_window)
            .cloned()
            .expect("reservation persisted before source call");
        assert_eq!(executor.windows, vec![reserved.clone()]);

        // Simulate process death by discarding all caller state. The durable
        // store reloads the pending reservation with its original bounds/key.
        let restarted_state = store
            .load(&target, fence_for(&target))
            .await
            .unwrap()
            .expect("persisted state survives restart");
        assert_eq!(restarted_state.pending_window(), Some(&reserved));
        let mut retry_executor = MockWindowExecutor::default();
        let retry = run_collector_cycle(
            &mut store,
            &mut retry_executor,
            &target,
            CollectorConfig::default(),
            ts("1700000100.000000"), // ignored for an existing target state
            ts("1700001200.000000"),
            fence_for(&target),
            &gate,
        )
        .await
        .unwrap();
        assert!(matches!(retry, CollectorCycleResult::Advanced { .. }));
        assert_eq!(retry_executor.windows, vec![reserved.clone()]);
        assert_eq!(
            store.state(&target).unwrap().watermark(),
            Some(reserved.latest())
        );

        // Simulate a crash after durable reservation but before executor entry.
        let target_crash = target_b();
        store.acquire_test_lease(&target_crash, 1);
        let mut crash_state = CollectorState::new(
            target_crash.clone(),
            CollectorConfig::default(),
            ts(ONE_MONTH_START),
        )
        .unwrap();
        let crash_window = match crash_state.plan_cycle(ts("1700000700.000000")).unwrap() {
            CollectorPlan::Run(window) => window,
            plan => panic!("unexpected plan: {plan:?}"),
        };
        store
            .persist(&crash_state, fence_for(&target_crash))
            .await
            .unwrap();
        drop(crash_state);
        let mut after_crash = MockWindowExecutor::default();
        let result = run_collector_cycle(
            &mut store,
            &mut after_crash,
            &target_crash,
            CollectorConfig::default(),
            ts(ONE_MONTH_START),
            ts("1700000800.000000"),
            fence_for(&target_crash),
            &gate,
        )
        .await
        .unwrap();
        assert!(matches!(result, CollectorCycleResult::Advanced { .. }));
        assert_eq!(after_crash.windows, vec![crash_window]);
    }

    #[tokio::test]
    async fn reservation_write_failure_never_contacts_the_executor() {
        let target = target_a();
        let mut store = MemoryCollectorStateStore {
            fail_next_persist: true,
            ..MemoryCollectorStateStore::default()
        };
        store.acquire_test_lease(&target, 1);
        let mut executor = MockWindowExecutor::default();
        let result = run_collector_cycle(
            &mut store,
            &mut executor,
            &target,
            CollectorConfig::default(),
            ts(ONE_MONTH_START),
            ts("1700000600.000000"),
            fence_for(&target),
            &CollectorCycleGate::default(),
        )
        .await;
        assert_eq!(
            result,
            Err(CollectorRunError::Persistence(
                CollectorPersistenceError::Unavailable
            ))
        );
        assert!(executor.windows.is_empty());
        assert_eq!(store.state(&target), None);
    }

    #[tokio::test]
    async fn completion_persist_failure_keeps_imported_window_pending_for_idempotent_retry() {
        let target = target_a();
        let mut store = MemoryCollectorStateStore {
            fail_on_persist_call: Some(2),
            ..MemoryCollectorStateStore::default()
        };
        store.acquire_test_lease(&target, 1);
        let mut executor = MockWindowExecutor::default();
        let result = run_collector_cycle(
            &mut store,
            &mut executor,
            &target,
            CollectorConfig::default(),
            ts(ONE_MONTH_START),
            ts("1700000600.000000"),
            fence_for(&target),
            &CollectorCycleGate::default(),
        )
        .await;
        assert_eq!(
            result,
            Err(CollectorRunError::Persistence(
                CollectorPersistenceError::Unavailable
            ))
        );
        let imported_window = executor.windows[0].clone();
        assert_eq!(executor.windows.len(), 1);
        assert_eq!(
            store.state(&target).and_then(CollectorState::watermark),
            None
        );
        assert_eq!(
            store
                .state(&target)
                .and_then(CollectorState::pending_window),
            Some(&imported_window)
        );

        // The repeated window/scope is safe because the page import boundary
        // is idempotent; duplicate outcomes do not block a complete retry.
        let mut retry_executor = MockWindowExecutor {
            replies: VecDeque::from([MockExecutionReply::Complete(WindowCompletion {
                duplicate_events: 2,
                ..WindowCompletion::complete()
            })]),
            ..MockWindowExecutor::default()
        };
        assert!(matches!(
            run_collector_cycle(
                &mut store,
                &mut retry_executor,
                &target,
                CollectorConfig::default(),
                ts(ONE_MONTH_START),
                ts("1700001200.000000"),
                fence_for(&target),
                &CollectorCycleGate::default(),
            )
            .await,
            Ok(CollectorCycleResult::Advanced { .. })
        ));
        assert_eq!(retry_executor.windows, vec![imported_window]);
    }

    #[tokio::test]
    async fn target_states_are_isolated_and_next_window_checkpoint_changes() {
        let target_a = target_a();
        let target_b = target_b();
        let mut store = MemoryCollectorStateStore::default();
        store.acquire_test_lease(&target_a, 1);
        store.acquire_test_lease(&target_b, 1);
        let mut executor = MockWindowExecutor::default();
        let gate = CollectorCycleGate::default();

        let result_a = run_collector_cycle(
            &mut store,
            &mut executor,
            &target_a,
            CollectorConfig::default(),
            ts(ONE_MONTH_START),
            ts("1700000600.000000"),
            fence_for(&target_a),
            &gate,
        )
        .await
        .unwrap();
        let result_b = run_collector_cycle(
            &mut store,
            &mut executor,
            &target_b,
            CollectorConfig::default(),
            ts("1700000300.000000"),
            ts("1700000600.000000"),
            fence_for(&target_b),
            &gate,
        )
        .await
        .unwrap();
        let (
            CollectorCycleResult::Advanced {
                window: window_a, ..
            },
            CollectorCycleResult::Advanced {
                window: window_b, ..
            },
        ) = (result_a, result_b)
        else {
            panic!("both targets should advance independently");
        };
        assert_ne!(window_a.scope_key(), window_b.scope_key());
        assert_eq!(store.states.len(), 2);

        // A complete scope uses its own window-specific import checkpoint.
        let next_a = run_collector_cycle(
            &mut store,
            &mut executor,
            &target_a,
            CollectorConfig::default(),
            ts(ONE_MONTH_START),
            ts("1700000900.000000"),
            fence_for(&target_a),
            &gate,
        )
        .await
        .unwrap();
        assert!(matches!(
            next_a,
            CollectorCycleResult::Advanced { window, .. }
                if window.scope_key() != window_a.scope_key()
        ));
        assert_eq!(
            store.state(&target_b).unwrap().watermark(),
            Some(&ts("1700000600.000000"))
        );
    }

    #[tokio::test]
    async fn persistent_fence_rejects_stale_collector_epoch() {
        let target = target_a();
        let mut store = MemoryCollectorStateStore::default();
        store.acquire_test_lease(&target, 2);
        let mut executor = MockWindowExecutor::default();
        let error = run_collector_cycle(
            &mut store,
            &mut executor,
            &target,
            CollectorConfig::default(),
            ts(ONE_MONTH_START),
            ts("1700000600.000000"),
            fence_for(&target),
            &CollectorCycleGate::default(),
        )
        .await;
        assert_eq!(
            error,
            Err(CollectorRunError::Persistence(
                CollectorPersistenceError::StaleFence
            ))
        );
        assert!(executor.windows.is_empty());
    }

    #[test]
    fn scheduler_gate_prevents_local_overlap_and_releases_after_drop() {
        let gate = CollectorCycleGate::default();
        let permit = gate.try_enter().expect("first cycle enters");
        assert!(gate.try_enter().is_none(), "concurrent cycle is rejected");
        drop(permit);
        assert!(gate.try_enter().is_some(), "later cycle may enter");
    }

    #[test]
    fn clock_bounds_underflow_and_overflow_are_explicit() {
        let mut initial = CollectorState::new(
            target_a(),
            CollectorConfig::default(),
            ts("1700000001.000000"),
        )
        .unwrap();
        assert_eq!(
            initial.plan_cycle(ts("1700000000.000000")),
            Err(CollectorError::InvalidInitialBounds)
        );
        assert_eq!(
            initial.plan_cycle(ts("1700000001.000000")),
            Err(CollectorError::InvalidWindowBounds)
        );

        let mut backwards =
            CollectorState::new(target_a(), CollectorConfig::default(), ts(ONE_MONTH_START))
                .unwrap();
        let window = match backwards.plan_cycle(ts("1700000600.000000")).unwrap() {
            CollectorPlan::Run(window) => window,
            plan => panic!("unexpected plan: {plan:?}"),
        };
        backwards
            .complete_success(&window, WindowCompletion::complete())
            .unwrap();
        assert_eq!(
            backwards.plan_cycle(ts("1700000599.999999")),
            Err(CollectorError::ClockWentBackwards)
        );

        let mut near_zero =
            CollectorState::new(target_a(), CollectorConfig::default(), ts("0.000000")).unwrap();
        let first = match near_zero.plan_cycle(ts("0.000100")).unwrap() {
            CollectorPlan::Run(window) => window,
            plan => panic!("unexpected plan: {plan:?}"),
        };
        near_zero
            .complete_success(&first, WindowCompletion::complete())
            .unwrap();
        let after = match near_zero.plan_cycle(ts("300.000100")).unwrap() {
            CollectorPlan::Run(window) => window,
            plan => panic!("unexpected plan: {plan:?}"),
        };
        assert_eq!(after.oldest(), &ts("0.000000"));

        let mut near_max = CollectorState::new(
            target_a(),
            CollectorConfig::default(),
            ts("9223372036853.775807"),
        )
        .unwrap();
        let max_window = match near_max.plan_cycle(ts("9223372036854.775807")).unwrap() {
            CollectorPlan::Run(window) => window,
            plan => panic!("unexpected plan: {plan:?}"),
        };
        near_max
            .complete_success(&max_window, WindowCompletion::complete())
            .unwrap();
        assert_eq!(
            near_max.plan_cycle(ts("9223372036854.775807")),
            Err(CollectorError::TimeOverflow)
        );
    }

    #[test]
    fn deserialized_state_must_match_target_and_pending_scope() {
        let mut state =
            CollectorState::new(target_a(), CollectorConfig::default(), ts(ONE_MONTH_START))
                .unwrap();
        state.plan_cycle(ts("1700000600.000000")).unwrap();
        let mut value = serde_json::to_value(&state).unwrap();
        value["pending"]["scope_key"] = serde_json::json!("wrong-checkpoint");
        let decoded: CollectorState = serde_json::from_value(value).unwrap();
        assert_eq!(decoded.validate(), Err(CollectorError::InvalidState));

        let mut value = serde_json::to_value(&state).unwrap();
        value["bootstrap_start"] = serde_json::json!("1700000000.000001");
        let decoded: CollectorState = serde_json::from_value(value).unwrap();
        assert_eq!(decoded.validate(), Err(CollectorError::InvalidState));
        assert_eq!(
            state.validate_for_target(&target_b()),
            Err(CollectorError::TargetMismatch)
        );
    }

    #[test]
    fn reply_checkpoint_is_stable_but_parent_and_target_sensitive() {
        let mut state =
            CollectorState::new(target_a(), CollectorConfig::default(), ts(ONE_MONTH_START))
                .unwrap();
        let window = match state.plan_cycle(ts("1700000600.000000")).unwrap() {
            CollectorPlan::Run(window) => window,
            plan => panic!("unexpected plan: {plan:?}"),
        };
        let root = ts("1700000100.000001");
        let first = window.replies_scope_key(&root);
        assert_eq!(first, window.replies_scope_key(&root));
        assert_ne!(first, window.replies_scope_key(&ts("1700000100.000002")));
        let other_target_window =
            match CollectorState::new(target_b(), CollectorConfig::default(), ts(ONE_MONTH_START))
                .unwrap()
                .plan_cycle(ts("1700000600.000000"))
                .unwrap()
            {
                CollectorPlan::Run(window) => window,
                plan => panic!("unexpected plan: {plan:?}"),
            };
        assert_ne!(first, other_target_window.replies_scope_key(&root));
    }
    fn minute_config() -> CollectorConfig {
        CollectorConfig::new(Duration::from_secs(60), Duration::from_secs(600)).unwrap()
    }
    fn limited() -> WindowCompletion {
        WindowCompletion {
            enumeration_complete: true,
            page_coverage_complete: false,
            page_integrity_complete: true,
            source_limited: true,
            ..WindowCompletion::default()
        }
    }
    #[test]
    fn split_lanes_keep_legacy_gap_and_watermark_and_backfill_limit() {
        let mut s = CollectorState::new(target_a(), minute_config(), ts(ONE_MONTH_START)).unwrap();
        let legacy = match s.plan_cycle(ts("1700000300.000000")).unwrap() {
            CollectorPlan::Run(w) => w,
            _ => panic!(),
        };
        s.complete_success(&legacy, limited()).unwrap();
        let backfill = match s
            .plan_backfill(
                ts("1699999000.000000"),
                ts("1700000600.000000"),
                ts("1700000600.000000"),
            )
            .unwrap()
        {
            CollectorPlan::Run(w) => w,
            _ => panic!(),
        };
        assert_eq!(
            s.complete_backfill(&backfill, limited()).unwrap(),
            Some(BlockedReason::SourceLimited)
        );
        let observation = match s
            .plan_observation(ts("1700000599.000000"), ts("1700000660.000000"))
            .unwrap()
        {
            CollectorPlan::Run(w) => w,
            _ => panic!(),
        };
        assert_eq!(
            s.complete_observation(&observation, limited()).unwrap(),
            None
        );
        assert_eq!(s.watermark(), None);
        assert_eq!(s.pending_window(), Some(&legacy));
        assert_eq!(
            s.reconciliation.as_ref().unwrap().pending.as_ref(),
            Some(&backfill)
        );
        assert_eq!(s.observation_scan_through(), Some(&ts("1700000660.000000")));
        let restored: CollectorState =
            serde_json::from_str(&serde_json::to_string(&s).unwrap()).unwrap();
        assert_eq!(restored, s);
        assert_eq!(restored.attempts.len(), 3);
        assert_ne!(
            PendingWindow::new(
                &target_a(),
                observation.oldest.clone(),
                observation.latest.clone()
            )
            .unwrap()
            .scope_key,
            observation.scope_key
        );
    }
    #[test]
    fn source_limit_cannot_cover_other_observation_failures() {
        let mut cases = Vec::new();
        let mut f = limited();
        f.enumeration_complete = false;
        cases.push((f, BlockedReason::EnumerationIncomplete));
        let mut f = limited();
        f.held_records = 1;
        cases.push((f, BlockedReason::HeldRecords));
        let mut f = limited();
        f.uncertain_events = 1;
        cases.push((f, BlockedReason::StoreUncertain));
        let mut f = limited();
        f.unavailable_threads = 1;
        cases.push((f, BlockedReason::UnavailableThreads));
        let mut f = limited();
        f.page_integrity_complete = false;
        cases.push((f, BlockedReason::PageCoverageIncomplete));
        let mut f = limited();
        f.source_limited = false;
        cases.push((f, BlockedReason::PageCoverageIncomplete));
        for (f, reason) in cases {
            let mut s =
                CollectorState::new(target_a(), minute_config(), ts(ONE_MONTH_START)).unwrap();
            let w = match s
                .plan_observation(ts(ONE_MONTH_START), ts("1700000600.000000"))
                .unwrap()
            {
                CollectorPlan::Run(w) => w,
                _ => panic!(),
            };
            assert_eq!(s.complete_observation(&w, f.clone()).unwrap(), Some(reason));
            assert_eq!(s.observation_scan_through(), None);
            assert_eq!(s.observation.as_ref().unwrap().pending.as_ref(), Some(&w));
            assert_eq!(s.attempts[0].completion, Some(f));
        }
    }
    #[test]
    fn blocked_observation_is_reissued_with_a_fresh_scope_and_the_same_latest() {
        let mut s = CollectorState::new(target_a(), minute_config(), ts(ONE_MONTH_START)).unwrap();
        let first = match s
            .plan_observation(ts(ONE_MONTH_START), ts("1700001200.000000"))
            .unwrap()
        {
            CollectorPlan::Run(w) => w,
            plan => panic!("unexpected plan: {plan:?}"),
        };
        assert_eq!(s.complete_observation(&first, limited()).unwrap(), None);
        let blocked = match s
            .plan_observation(ts(ONE_MONTH_START), ts("1700001300.000000"))
            .unwrap()
        {
            CollectorPlan::Run(w) => w,
            plan => panic!("unexpected plan: {plan:?}"),
        };
        assert!(blocked.oldest().micros() > ts(ONE_MONTH_START).micros());
        let mut held = limited();
        held.held_records = 1;
        assert_eq!(
            s.complete_observation(&blocked, held).unwrap(),
            Some(BlockedReason::HeldRecords)
        );
        let reissued = s.reissue_blocked_observation().unwrap();
        assert_eq!(reissued.latest(), blocked.latest());
        assert_eq!(reissued.oldest().micros() + 1, blocked.oldest().micros());
        assert_ne!(reissued.scope_key(), blocked.scope_key());
        assert!(reissued.observation && !reissued.reconciliation);
        // The blocked attempt stays for audit, and the state round-trips.
        assert_eq!(s.attempts.last().unwrap().window, blocked);
        let restored: CollectorState =
            serde_json::from_str(&serde_json::to_string(&s).unwrap()).unwrap();
        assert_eq!(restored, s);
        restored.validate().unwrap();
        // Only a blocked lane is reissued.
        assert_eq!(
            s.reissue_blocked_observation(),
            Err(CollectorError::WindowNotBlocked)
        );
        assert_eq!(
            s.plan_observation(ts(ONE_MONTH_START), ts("1700001400.000000"))
                .unwrap(),
            CollectorPlan::Run(reissued.clone())
        );
        assert_eq!(s.complete_observation(&reissued, limited()).unwrap(), None);
        assert_eq!(s.observation_scan_through(), Some(blocked.latest()));
    }
    #[test]
    fn reissue_never_reaches_before_the_observation_start() {
        let mut s = CollectorState::new(target_a(), minute_config(), ts(ONE_MONTH_START)).unwrap();
        let first = match s
            .plan_observation(ts(ONE_MONTH_START), ts("1700000600.000000"))
            .unwrap()
        {
            CollectorPlan::Run(w) => w,
            plan => panic!("unexpected plan: {plan:?}"),
        };
        let mut held = limited();
        held.held_records = 1;
        assert_eq!(
            s.complete_observation(&first, held).unwrap(),
            Some(BlockedReason::HeldRecords)
        );
        let before = s.clone();
        assert_eq!(
            s.reissue_blocked_observation(),
            Err(CollectorError::InvalidWindowBounds)
        );
        assert_eq!(s, before);
        let mut fresh =
            CollectorState::new(target_a(), minute_config(), ts(ONE_MONTH_START)).unwrap();
        assert_eq!(
            fresh.reissue_blocked_observation(),
            Err(CollectorError::WindowNotBlocked)
        );
    }
    #[test]
    fn old_state_upgrade_preserves_bounds_and_complete_watermark() {
        let mut s = CollectorState::new(target_a(), minute_config(), ts(ONE_MONTH_START)).unwrap();
        let w = match s.plan_cycle(ts("1700000600.000000")).unwrap() {
            CollectorPlan::Run(w) => w,
            _ => panic!(),
        };
        s.complete_success(&w, WindowCompletion::complete())
            .unwrap();
        let mut v = serde_json::to_value(&s).unwrap();
        v["schema_version"] = serde_json::json!(1);
        for k in [
            "observation",
            "reconciliation",
            "attempts",
            "retry_not_before",
        ] {
            v.as_object_mut().unwrap().remove(k);
        }
        let mut old: CollectorState = serde_json::from_value(v).unwrap();
        old.validate().unwrap();
        old.plan_observation(ts("1700000600.000000"), ts("1700000660.000000"))
            .unwrap();
        assert_eq!(old.watermark(), s.watermark());
        assert_eq!(old.bootstrap_start(), s.bootstrap_start());
        assert_eq!(old.schema_version(), 2);
    }
    #[tokio::test]
    async fn observation_commit_response_loss_restarts_same_scope_and_duplicate_safe() {
        let target = target_a();
        let mut store = MemoryCollectorStateStore {
            fail_on_persist_call: Some(2),
            ..Default::default()
        };
        store.acquire_test_lease(&target, 1);
        let gate = CollectorCycleGate::default();
        let mut exec = MockWindowExecutor::default();
        assert!(
            run_observation_cycle(
                &mut store,
                &mut exec,
                &target,
                minute_config(),
                ts(ONE_MONTH_START),
                ts(ONE_MONTH_START),
                ts("1700000600.000000"),
                fence_for(&target),
                &gate
            )
            .await
            .is_err()
        );
        assert_eq!(
            store.state(&target).unwrap().observation_scan_through(),
            None
        );
        let scope = exec.windows[0].clone();
        exec.replies
            .push_back(MockExecutionReply::Complete(WindowCompletion {
                duplicate_events: 2,
                ..limited()
            }));
        let r = run_observation_cycle(
            &mut store,
            &mut exec,
            &target,
            minute_config(),
            ts(ONE_MONTH_START),
            ts(ONE_MONTH_START),
            ts("1700000900.000000"),
            fence_for(&target),
            &gate,
        )
        .await
        .unwrap();
        assert!(matches!(r, CollectorCycleResult::Observed { .. }));
        assert_eq!(exec.windows[1], scope);
        assert_eq!(store.state(&target).unwrap().watermark(), None);
        assert_eq!(
            store.state(&target).unwrap().observation_scan_through(),
            Some(scope.latest())
        );
        let count = exec.windows.len();
        run_observation_cycle(
            &mut store,
            &mut exec,
            &target,
            minute_config(),
            ts(ONE_MONTH_START),
            ts(ONE_MONTH_START),
            ts("1700000630.000000"),
            fence_for(&target),
            &gate,
        )
        .await
        .unwrap();
        assert_eq!(exec.windows.len(), count);
    }
    #[tokio::test]
    async fn rate_deadline_is_durable_shared_between_phases_and_gate_excludes_overlap() {
        let target = target_a();
        let mut store = MemoryCollectorStateStore::default();
        store.acquire_test_lease(&target, 1);
        let gate = CollectorCycleGate::default();
        let mut exec = MockWindowExecutor {
            replies: VecDeque::from([MockExecutionReply::Fail(
                CollectorExecutionError::RateLimited {
                    retry_not_before_micros: ts("1700001200.000000").micros(),
                },
            )]),
            ..Default::default()
        };
        assert!(
            run_observation_cycle(
                &mut store,
                &mut exec,
                &target,
                minute_config(),
                ts(ONE_MONTH_START),
                ts(ONE_MONTH_START),
                ts("1700000600.000000"),
                fence_for(&target),
                &gate
            )
            .await
            .is_err()
        );
        let retained: CollectorState =
            serde_json::from_str(&serde_json::to_string(store.state(&target).unwrap()).unwrap())
                .unwrap();
        assert_eq!(retained.retry_not_before(), Some(&ts("1700001200.000000")));
        assert!(matches!(
            retained.attempts[0].failure,
            Some(CollectorExecutionError::RateLimited { .. })
        ));
        assert!(matches!(
            run_backfill_cycle(
                &mut store,
                &mut exec,
                &target,
                minute_config(),
                ts(ONE_MONTH_START),
                ts(ONE_MONTH_START),
                ts("1700000600.000000"),
                ts("1700000900.000000"),
                fence_for(&target),
                &gate
            )
            .await
            .unwrap(),
            CollectorCycleResult::NotDue { .. }
        ));
        assert_eq!(exec.windows.len(), 1);
        let permit = gate.try_enter().unwrap();
        assert_eq!(
            run_observation_cycle(
                &mut store,
                &mut exec,
                &target,
                minute_config(),
                ts(ONE_MONTH_START),
                ts(ONE_MONTH_START),
                ts("1700001200.000000"),
                fence_for(&target),
                &gate
            )
            .await,
            Err(CollectorRunError::AlreadyRunning)
        );
        drop(permit);
    }
}
