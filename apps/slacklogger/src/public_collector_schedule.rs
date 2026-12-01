//! Pure, durable 4-hour phase scheduling. No source or database operations.
use std::collections::BTreeSet;

use archive_sources::PUBLIC_COLLECTOR_INTERVAL_MICROS;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::{CliError, Lane, TurnOutcome, rejected};

/// Must equal the windows `interval_seconds` and the collector's public period.
pub(super) const PERIOD_SECONDS: i64 = 14_400;
pub(super) const PERIOD_MICROS: i64 = PERIOD_SECONDS * 1_000_000;
const _: () = assert!(PERIOD_MICROS == PUBLIC_COLLECTOR_INTERVAL_MICROS as i64);

#[derive(Clone)]
pub(super) struct SchedulePolicy {
    pub identity: String,
    pub epoch: i64,
    pub minimum_gap: i64,
    pub continuation_gap: i64,
    pub turn_timeout: i64,
}

#[derive(Clone, Copy)]
pub(super) struct PhaseGrid {
    pub first: i64,
}

impl PhaseGrid {
    pub fn new(epoch: i64, index: usize, count: usize, backfill: bool) -> Result<Self, CliError> {
        if epoch < 0 || count == 0 || count > 512 || index >= count {
            return Err(rejected());
        }
        let offset = PERIOD_MICROS
            .checked_mul(index as i64)
            .ok_or_else(rejected)?
            / count as i64;
        let separation = if backfill {
            PERIOD_MICROS / count as i64 / 2
        } else {
            0
        };
        let first = epoch
            .checked_add(offset)
            .and_then(|t| t.checked_add(separation))
            .ok_or_else(rejected)?;
        Ok(Self { first })
    }

    pub fn at_or_after(self, now: i64) -> Result<i64, CliError> {
        if now < 0 {
            return Err(rejected());
        }
        if now <= self.first {
            return Ok(self.first);
        }
        let delta = now.checked_sub(self.first).ok_or_else(rejected)?;
        let periods = delta / PERIOD_MICROS + i64::from(delta % PERIOD_MICROS != 0);
        self.first
            .checked_add(periods.checked_mul(PERIOD_MICROS).ok_or_else(rejected)?)
            .ok_or_else(rejected)
    }

    pub fn at_or_before(self, now: i64) -> Option<i64> {
        if now < self.first {
            return None;
        }
        Some(self.first + ((now - self.first) / PERIOD_MICROS) * PERIOD_MICROS)
    }
}

#[derive(Clone, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct LaneRecord {
    pub next_due: i64,
    pub cutoff: Option<i64>,
    pub continuation: bool,
    pub failures: u32,
    pub blocked: bool,
    #[serde(default)]
    pub cursor_recovery_held: bool,
    pub complete: bool,
    pub last_sequence: u64,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct TargetRecord {
    pub channel_id: Uuid,
    pub observation: LaneRecord,
    pub backfill: LaneRecord,
}

impl TargetRecord {
    pub fn lane(&self, lane: Lane) -> &LaneRecord {
        match lane {
            Lane::Observation => &self.observation,
            Lane::Backfill => &self.backfill,
        }
    }
    pub fn lane_mut(&mut self, lane: Lane) -> &mut LaneRecord {
        match lane {
            Lane::Observation => &mut self.observation,
            Lane::Backfill => &mut self.backfill,
        }
    }
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ScheduleState {
    pub version: u32,
    pub identity: String,
    pub next_turn: i64,
    pub last_clock: i64,
    pub sequence: u64,
    pub targets: Vec<TargetRecord>,
}

impl ScheduleState {
    pub fn new(ids: &[Uuid], policy: &SchedulePolicy, now: i64) -> Result<Self, CliError> {
        let targets = ids
            .iter()
            .enumerate()
            .map(|(index, id)| {
                Ok(TargetRecord {
                    channel_id: *id,
                    observation: LaneRecord {
                        next_due: PhaseGrid::new(policy.epoch, index, ids.len(), false)?
                            .at_or_after(now)?,
                        ..LaneRecord::default()
                    },
                    backfill: LaneRecord {
                        next_due: PhaseGrid::new(policy.epoch, index, ids.len(), true)?
                            .at_or_after(now)?,
                        ..LaneRecord::default()
                    },
                })
            })
            .collect::<Result<Vec<_>, CliError>>()?;
        let state = Self {
            version: 1,
            identity: policy.identity.clone(),
            next_turn: now.checked_add(policy.minimum_gap).ok_or_else(rejected)?,
            last_clock: now,
            sequence: 0,
            targets,
        };
        state.validate(ids, policy)?;
        Ok(state)
    }

    pub fn validate(&self, ids: &[Uuid], policy: &SchedulePolicy) -> Result<(), CliError> {
        if self.version != 1
            || self.identity != policy.identity
            || self.targets.len() != ids.len()
            || self.next_turn < 0
            || self.last_clock < 0
            || ids.is_empty()
            || ids.len() > 512
        {
            return Err(rejected());
        }
        for (record, id) in self.targets.iter().zip(ids) {
            if record.channel_id != *id {
                return Err(rejected());
            }
            for lane in [&record.observation, &record.backfill] {
                if lane.next_due < 0
                    || lane.cutoff.is_some_and(|t| t < 0)
                    || lane.last_sequence > self.sequence
                    || (lane.complete && lane.continuation)
                    || (lane.cursor_recovery_held
                        && (!lane.blocked || !lane.continuation || lane.complete))
                {
                    return Err(rejected());
                }
            }
            if record.observation.complete
                || record.observation.continuation != record.observation.cutoff.is_some()
                || record.backfill.cutoff.is_some()
            {
                return Err(rejected());
            }
        }
        Ok(())
    }

    /// An idle lane whose slot passed while the collector was down becomes due
    /// at once, instead of waiting for its next slot (up to a whole period
    /// later). Several missed slots of one lane still collapse into a single
    /// turn: the lane observes from its durable scan checkpoint up to the
    /// latest phase boundary. The per-turn minimum gap, not this grid, bounds
    /// how fast the missed lanes are worked off, one request per gap.
    /// Pending windows keep their cutoff and resume only after continuation gap.
    pub fn restart(
        &mut self,
        policy: &SchedulePolicy,
        now: i64,
        retry_blocked: bool,
    ) -> Result<(), CliError> {
        self.next_turn = self
            .next_turn
            .max(now.checked_add(policy.minimum_gap).ok_or_else(rejected)?);
        for target in self.targets.iter_mut() {
            for lane in [Lane::Observation, Lane::Backfill] {
                let record = target.lane_mut(lane);
                if retry_blocked {
                    record.blocked = false;
                    record.cursor_recovery_held = false;
                }
                if record.continuation {
                    record.next_due = record.next_due.max(
                        now.checked_add(policy.continuation_gap)
                            .ok_or_else(rejected)?,
                    );
                } else if !record.complete && record.next_due < now {
                    // Missed while down: due now. The turn computes its cutoff
                    // from the grid, so the lane returns to its phase afterwards.
                    record.next_due = now;
                }
            }
        }
        // A backwards wall clock cannot lower the persisted high-water clock.
        self.last_clock = self.last_clock.max(now);
        Ok(())
    }

    /// Make only the listed channels' blocked observation lanes eligible again,
    /// for an operator-reviewed reissue. Backfill lanes and every other target
    /// keep their blocks, unlike `restart(.., retry_blocked = true)`. Returns
    /// how many lanes were blocked.
    pub fn unblock_observation(&mut self, channels: &BTreeSet<Uuid>) -> usize {
        let mut unblocked = 0;
        for target in &mut self.targets {
            if channels.contains(&target.channel_id) && target.observation.blocked {
                target.observation.blocked = false;
                unblocked += 1;
            }
        }
        unblocked
    }

    /// Call and durably commit before acquiring a target or issuing HTTP.
    pub fn reserve(
        &mut self,
        policy: &SchedulePolicy,
        index: usize,
        lane: Lane,
        now: i64,
    ) -> Result<i64, CliError> {
        if now < self.last_clock || now < self.next_turn {
            return Err(rejected());
        }
        let count = self.targets.len();
        let grid = PhaseGrid::new(policy.epoch, index, count, lane == Lane::Backfill)?;
        let record = self
            .targets
            .get_mut(index)
            .ok_or_else(rejected)?
            .lane_mut(lane);
        if record.blocked || record.complete || now < record.next_due {
            return Err(rejected());
        }
        self.sequence = self.sequence.checked_add(1).ok_or_else(rejected)?;
        if lane == Lane::Observation && !record.continuation {
            record.cutoff = Some(grid.at_or_before(now).ok_or_else(rejected)?);
        }
        record.continuation = true;
        record.last_sequence = self.sequence;
        record.next_due = now
            .checked_add(policy.continuation_gap)
            .ok_or_else(rejected)?;
        self.next_turn = now.checked_add(policy.minimum_gap).ok_or_else(rejected)?;
        self.last_clock = now;
        Ok(record.cutoff.unwrap_or(now))
    }

    /// Outcomes are stored without erasing the reserved source scope. Completion
    /// means a committed receipt, not a cursor/quota/timeout or nominal slot.
    pub fn finish(
        &mut self,
        policy: &SchedulePolicy,
        index: usize,
        lane: Lane,
        outcome: TurnOutcome,
        now: i64,
    ) -> Result<(), CliError> {
        if matches!(outcome, TurnOutcome::BackfillComplete) && lane != Lane::Backfill
            || matches!(outcome, TurnOutcome::Observed { .. }) && lane != Lane::Observation
        {
            return Err(rejected());
        }
        let stepped_forward = now
            .checked_sub(self.last_clock)
            .is_some_and(|delta| delta > PERIOD_MICROS);
        let clock = now.max(self.last_clock);
        if let TurnOutcome::Observed { through } = outcome
            && (through < 0 || through > clock)
        {
            return Err(rejected());
        }
        self.last_clock = clock;
        self.next_turn = self
            .next_turn
            .max(clock.checked_add(policy.minimum_gap).ok_or_else(rejected)?);
        let count = self.targets.len();
        let grid = PhaseGrid::new(policy.epoch, index, count, lane == Lane::Backfill)?;
        let record = self
            .targets
            .get_mut(index)
            .ok_or_else(rejected)?
            .lane_mut(lane);
        let continuation_due = clock
            .checked_add(policy.continuation_gap)
            .ok_or_else(rejected)?;
        match outcome {
            TurnOutcome::Observed { through } => {
                record.failures = 0;
                let cutoff = record.cutoff.ok_or_else(rejected)?;
                let newer_phase = grid
                    .at_or_before(clock)
                    .filter(|latest| *latest > cutoff && through < *latest);
                if through < cutoff {
                    record.next_due = continuation_due;
                } else if let Some(latest) = newer_phase {
                    // The window reached its cutoff, but a whole phase boundary
                    // has passed since that cutoff was fixed (a window that took
                    // longer than a period, or a reissued lane whose old cutoff
                    // was kept). Keep going to the latest boundary now instead
                    // of idling until the next slot, which could be a period away.
                    record.cutoff = Some(latest);
                    record.next_due = continuation_due;
                } else {
                    record.continuation = false;
                    record.cutoff = None;
                    // The next canonical phase, not completion+period (which would
                    // drift) or an off-phase old 60s pending cutoff+period (which
                    // could accidentally skip an additional whole period).
                    let earliest = clock.checked_add(1).ok_or_else(rejected)?;
                    record.next_due = grid.at_or_after(earliest)?;
                }
            }
            TurnOutcome::BackfillComplete => {
                record.complete = true;
                record.continuation = false;
                record.failures = 0;
            }
            TurnOutcome::NotDue { until } => {
                record.next_due = continuation_due.max(until);
                record.failures = 0;
            }
            TurnOutcome::Pending => {
                record.next_due = continuation_due;
                record.failures = 0;
            }
            TurnOutcome::Blocked | TurnOutcome::TargetBlocked => {
                record.blocked = true;
            }
            TurnOutcome::CursorRecoveryHeld => {
                record.blocked = true;
                record.cursor_recovery_held = true;
            }
            TurnOutcome::Failed => {
                record.failures = record.failures.saturating_add(1);
                let seconds = (60_i64 << record.failures.saturating_sub(1).min(5)).min(1800);
                record.next_due = continuation_due.max(
                    clock
                        .checked_add(seconds * 1_000_000)
                        .ok_or_else(rejected)?,
                );
            }
        }
        if outcome == TurnOutcome::TargetBlocked {
            self.targets[index].observation.blocked = true;
            self.targets[index].backfill.blocked = true;
        }
        if stepped_forward {
            // Clock steps can also happen while a source request is in flight.
            // Committing this turn must not silently make every other idle lane
            // overdue; keep pending cutoffs and redistribute idle future slots.
            self.restart(policy, clock, false)?;
        }
        Ok(())
    }
}
