//! Synthetic scheduling/state/approval regressions. No DB proof. Only the
//! source-admission tests at the end use a loopback mock (127.0.0.1), never Slack.
use super::*;
use crate::slack_import_regression_tests::synthetic_http_server;
use archive_sources::{CollectorFence, CollectorPersistenceError, CollectorState, SlackToken};
use clap::Parser;
use std::{
    collections::{HashMap, VecDeque},
    sync::{Arc, Mutex},
};

// NOW minus one 4-hour period: each channel starts with exactly one period of backlog.
const START: &str = "1699986200.000000";
const NOW: &str = "1700000600.000000";

fn ts(value: &str) -> SlackTs {
    SlackTs::parse(value).unwrap()
}
fn later(seconds: i64) -> SlackTs {
    ts_from_micros(ts(NOW).micros() + seconds * 1_000_000).unwrap()
}

fn fixture_count(count: usize) -> (PublicCollectionPlan, PublicCollectorWindows, String) {
    let workspace_id = Uuid::from_u128(1);
    let database_identity = Uuid::from_u128(2);
    let plan = PublicCollectionPlan {
        version: 1,
        database_identity,
        db_logical_hash: hash(
            &serde_json::to_vec(&("slacklogger.ledger.database.v1", database_identity)).unwrap(),
        ),
        workspace_id,
        slack_team_id: "T00000001".into(),
        targets: (0..count)
            .map(|index| PublicTargetBinding {
                workspace_id,
                channel_id: Uuid::from_u128(3 + index as u128),
                slack_team_id: "T00000001".into(),
                slack_channel_id: format!("C{:08}", index + 1),
                mapping_evidence_hash: "b".repeat(64),
                channel_kind: archive_core::public_collection::PublicChannelKind::Public,
            })
            .collect(),
    };
    let pin = hash(&serde_json::to_vec(&plan).unwrap());
    let windows = PublicCollectorWindows {
        version: 2,
        plan_sha256: pin.clone(),
        workspace_slug: "synthetic".into(),
        interval_seconds: PERIOD_SECONDS as u64,
        schedule_epoch: ts(START),
        minimum_turn_gap_seconds: 60,
        continuation_gap_seconds: 120,
        overlap_seconds: 600,
        round_interval_seconds: 60,
        max_turns_per_round: 1,
        page_requests_per_turn: 1,
        turn_timeout_seconds: 30,
        method_minimum_intervals_ms: [1000; 8],
        targets: plan
            .targets
            .iter()
            .map(|b| PublicTargetWindow {
                channel_id: b.channel_id,
                enabled: true,
                bootstrap_start: ts(START),
                observation_start: Some(ts(START)),
                backfill: None,
            })
            .collect(),
    };
    (plan, windows, pin)
}

fn fixture() -> (PublicCollectionPlan, PublicCollectorWindows, String) {
    fixture_count(2)
}

fn scheduler(
    plan: &PublicCollectionPlan,
    windows: &PublicCollectorWindows,
    pin: &str,
) -> FairScheduler {
    FairScheduler::new(plan, windows, pin, &ts(NOW)).unwrap()
}

/// Explicitly model multiple already-overdue records for failure/fairness tests.
/// Production initial/restart phase distribution is tested without this helper.
fn overdue_observations(scheduler: &mut FairScheduler) {
    for record in &mut scheduler.state.targets {
        record.observation.next_due = ts(NOW).micros();
    }
}

#[derive(Default, Clone)]
struct MemorySchedule {
    json: Arc<Mutex<Option<String>>>,
    writes: usize,
    fail_write: Option<usize>,
}

#[async_trait]
impl SchedulePersistence for MemorySchedule {
    async fn load(&mut self) -> Result<Option<ScheduleState>, CliError> {
        self.json
            .lock()
            .unwrap()
            .as_ref()
            .map(|json| serde_json::from_str(json).map_err(|_| rejected()))
            .transpose()
    }
    async fn persist(&mut self, state: &ScheduleState) -> Result<(), CliError> {
        self.writes += 1;
        if self.fail_write == Some(self.writes) {
            return Err(CliError::Database);
        }
        *self.json.lock().unwrap() = Some(serde_json::to_string(state).unwrap());
        Ok(())
    }
}

#[derive(Default, Clone)]
struct MemoryStore {
    rows: Arc<Mutex<HashMap<CollectorTarget, String>>>,
}

#[async_trait]
impl CollectorStateStore for MemoryStore {
    async fn load(
        &mut self,
        target: &CollectorTarget,
        _fence: CollectorFence,
    ) -> Result<Option<CollectorState>, CollectorPersistenceError> {
        self.rows
            .lock()
            .unwrap()
            .get(target)
            .map(|bytes| {
                serde_json::from_str(bytes).map_err(|_| CollectorPersistenceError::InvalidState)
            })
            .transpose()
    }
    async fn persist(
        &mut self,
        state: &CollectorState,
        _fence: CollectorFence,
    ) -> Result<(), CollectorPersistenceError> {
        self.rows.lock().unwrap().insert(
            state.target().clone(),
            serde_json::to_string(state).unwrap(),
        );
        Ok(())
    }
}

enum Script {
    Complete,
    Fail,
    Yield,
    Block,
    AccessRevoked,
    GateDatabase,
    AtomicDatabase,
    AtomicRevoked,
    RateLimit(i64),
    Wait(tokio::sync::oneshot::Sender<()>),
}

struct WindowExecutor {
    script: Option<Script>,
    scopes: Arc<Mutex<Vec<(Uuid, PendingWindow)>>>,
}

#[async_trait]
impl CollectorWindowExecutor for WindowExecutor {
    async fn execute_window(
        &mut self,
        target: &CollectorTarget,
        window: &PendingWindow,
    ) -> Result<WindowCompletion, CollectorExecutionError> {
        self.scopes
            .lock()
            .unwrap()
            .push((target.channel_id(), window.clone()));
        match self.script.take().unwrap_or(Script::Complete) {
            Script::Complete => Ok(WindowCompletion::complete()),
            Script::Fail => Err(CollectorExecutionError::SourceFailure),
            Script::Yield => Err(CollectorExecutionError::Cancelled),
            Script::Block => Ok(WindowCompletion {
                held_records: 1,
                ..WindowCompletion::complete()
            }),
            Script::AccessRevoked => Err(CollectorExecutionError::AccessRevoked),
            Script::GateDatabase => Err(target_gate_failure(
                role_admission_result::<()>(Err(())).unwrap_err(),
            )),
            Script::AtomicDatabase => public_window_result(
                Err(CliError::Archive(ArchiveError::Unavailable)),
                false,
                false,
                &mut false,
            ),
            Script::AtomicRevoked => public_window_result(
                Err(CliError::Archive(ArchiveError::Forbidden)),
                false,
                false,
                &mut false,
            ),
            Script::RateLimit(until) => Err(CollectorExecutionError::RateLimited {
                retry_not_before_micros: until,
            }),
            Script::Wait(started) => {
                let _ = started.send(());
                std::future::pending().await
            }
        }
    }
}

#[derive(Default)]
struct ScriptedTurns {
    store: MemoryStore,
    scripts: HashMap<Uuid, VecDeque<Script>>,
    scopes: Arc<Mutex<Vec<(Uuid, PendingWindow)>>>,
    calls: Vec<(Uuid, Lane)>,
    completion_delay_seconds: i64,
}

fn collector_target(binding: &PublicTargetBinding) -> CollectorTarget {
    CollectorTarget::new(
        binding.workspace_id,
        binding.channel_id,
        &binding.slack_team_id,
        &binding.slack_channel_id,
    )
    .unwrap()
}

#[async_trait]
impl PublicTurnExecutor for ScriptedTurns {
    async fn execute_turn(
        &mut self,
        binding: &PublicTargetBinding,
        window: &PublicTargetWindow,
        lane: Lane,
        now: SlackTs,
        cutoff: SlackTs,
    ) -> TurnOutcome {
        self.calls.push((binding.channel_id, lane));
        let target = collector_target(binding);
        let config = CollectorConfig::public_schedule(Duration::from_secs(600)).unwrap();
        let fence = CollectorFence::new(&target, 1).unwrap();
        // Mirror the live executor's committed-checkpoint fast path. A lost
        // scheduler completion response cannot issue another source window.
        if lane == Lane::Observation
            && let Some(mut state) = self.store.load(&target, fence).await.unwrap()
            && state.observation_pending().is_none()
            && state
                .observation_scan_through()
                .is_some_and(|through| through >= &cutoff)
        {
            let through = state.observation_scan_through().unwrap().micros();
            state.set_config(config).unwrap();
            self.store.persist(&state, fence).await.unwrap();
            return TurnOutcome::Observed { through };
        }
        let script = self
            .scripts
            .entry(binding.channel_id)
            .or_default()
            .pop_front()
            .unwrap_or(Script::Complete);
        let yielding = matches!(&script, Script::Yield);
        let mut executor = WindowExecutor {
            script: Some(script),
            scopes: self.scopes.clone(),
        };
        let gate = CollectorCycleGate::default();
        let result = match lane {
            Lane::Observation => {
                archive_sources::run_scheduled_observation_cycle(
                    &mut self.store,
                    &mut executor,
                    &target,
                    config,
                    window.bootstrap_start.clone(),
                    window.observation_start.clone().unwrap(),
                    now.clone(),
                    cutoff,
                    fence,
                    &gate,
                )
                .await
            }
            Lane::Backfill => {
                let bounds = window.backfill.as_ref().unwrap();
                archive_sources::run_backfill_cycle(
                    &mut self.store,
                    &mut executor,
                    &target,
                    config,
                    window.bootstrap_start.clone(),
                    bounds.oldest.clone(),
                    bounds.latest.clone(),
                    now.clone(),
                    fence,
                    &gate,
                )
                .await
            }
        };
        cycle_outcome(result, lane, &now, yielding, false)
    }
    fn completion_time(&mut self, started: &SlackTs) -> Result<SlackTs, CliError> {
        ts_from_micros(started.micros() + self.completion_delay_seconds * 1_000_000)
    }
}

#[test]
fn all_140_phases_are_evenly_spaced_and_stable_when_configuration_order_changes() {
    let (mut plan, mut windows, pin) = fixture_count(140);
    let first = scheduler(&plan, &windows, &pin);
    let phases: Vec<_> = first
        .state
        .targets
        .iter()
        .map(|t| t.observation.next_due)
        .collect();
    assert_eq!(phases[0], ts(NOW).micros());
    let mut gaps: Vec<_> = phases.windows(2).map(|w| w[1] - w[0]).collect();
    gaps.push(phases[0] + PERIOD_MICROS - phases[139]);
    assert_eq!(gaps.iter().sum::<i64>(), PERIOD_MICROS);
    assert!(
        gaps.iter()
            .all(|gap| *gap == PERIOD_MICROS / 140 || *gap == PERIOD_MICROS / 140 + 1)
    );
    assert_eq!(PERIOD_MICROS / 140, 102_857_142);
    plan.targets.reverse();
    windows.targets.reverse();
    let changed_pin = hash(&serde_json::to_vec(&plan).unwrap());
    windows.plan_sha256 = changed_pin.clone();
    let reordered = scheduler(&plan, &windows, &changed_pin);
    assert_eq!(first.policy.identity, reordered.policy.identity);
    assert_eq!(first.ids(), reordered.ids());
    assert_eq!(
        phases,
        reordered
            .state
            .targets
            .iter()
            .map(|t| t.observation.next_due)
            .collect::<Vec<_>>()
    );
    windows
        .targets
        .iter_mut()
        .skip(2)
        .for_each(|t| t.enabled = false);
    let staged = scheduler(&plan, &windows, &changed_pin);
    assert_eq!(staged.policy.identity, first.policy.identity);
    assert_eq!(
        staged.state.targets[100].observation.next_due,
        first.state.targets[100].observation.next_due
    );
}

#[tokio::test]
async fn full_140_target_period_runs_one_channel_at_each_phase_and_wraps_without_drift() {
    let (plan, mut windows, pin) = fixture_count(140);
    // 14400 s / 140 is about 102.9 s per phase. The turn-gap floor keeps a turn
    // at NOW+60 s from blocking the next phase.
    windows.minimum_turn_gap_seconds = MIN_TURN_GAP_SECONDS;
    for (index, window) in windows.targets.iter_mut().enumerate() {
        let first = PhaseGrid::new(ts(START).micros(), index, 140, false)
            .unwrap()
            .first;
        window.observation_start = Some(ts_from_micros(first).unwrap());
    }
    let mut schedule = scheduler(&plan, &windows, &pin);
    let mut persistence = MemorySchedule::default();
    let mut turns = ScriptedTurns::default();
    for index in 0..140 {
        let phase = ts(NOW).micros() + PERIOD_MICROS * index as i64 / 140;
        let now = ts_from_micros(if index == 0 {
            phase + 60_000_000
        } else {
            phase
        })
        .unwrap();
        let summary = schedule
            .run_round(&mut turns, &mut persistence, now.clone())
            .await
            .unwrap();
        assert_eq!(summary.turns, 1);
        assert_eq!(summary.observed, 1);
        assert_eq!(summary.pending, 0);
        assert_eq!(turns.calls[index].0, plan.targets[index].channel_id);
        assert_eq!(
            schedule
                .run_round(&mut turns, &mut persistence, now)
                .await
                .unwrap()
                .turns,
            0
        );
        assert_eq!(
            schedule.state.targets[index].observation.next_due,
            phase + PERIOD_MICROS
        );
    }
    assert_eq!(turns.scopes.lock().unwrap().len(), 140);
    let next = ts_from_micros(ts(NOW).micros() + PERIOD_MICROS).unwrap();
    assert_eq!(
        schedule
            .run_round(&mut turns, &mut persistence, next)
            .await
            .unwrap()
            .observed,
        1
    );
    assert_eq!(turns.calls.last().unwrap().0, plan.targets[0].channel_id);
    assert_eq!(
        schedule.state.targets[0].observation.next_due,
        ts(NOW).micros() + PERIOD_MICROS * 2
    );
}

#[tokio::test]
async fn once_does_not_bypass_future_phases_or_request_all_targets_on_startup() {
    let (plan, windows, pin) = fixture_count(140);
    let start = later(300);
    let mut schedule = FairScheduler::new(&plan, &windows, &pin, &start).unwrap();
    let mut persistence = MemorySchedule::default();
    let mut turns = ScriptedTurns::default();
    assert_eq!(
        schedule
            .run_round(&mut turns, &mut persistence, start.clone())
            .await
            .unwrap()
            .turns,
        0
    );
    assert!(turns.calls.is_empty());
    // Phases are about 103 s apart at 140 targets, so probe relative to the first due phase
    // instead of fixed seconds: nothing may run before it.
    let earliest = schedule
        .state
        .targets
        .iter()
        .map(|t| t.observation.next_due)
        .min()
        .unwrap();
    assert!(earliest > start.micros());
    let before = ts_from_micros(earliest - 1_000_000).unwrap();
    assert_eq!(
        schedule
            .run_round(&mut turns, &mut persistence, before)
            .await
            .unwrap()
            .turns,
        0
    );
    assert!(turns.calls.is_empty());
    assert!(
        schedule
            .state
            .targets
            .iter()
            .all(|t| t.observation.next_due >= earliest)
    );
}

#[tokio::test]
async fn one_failed_target_does_not_stop_healthy_target_and_backoff_is_independent() {
    let (plan, windows, pin) = fixture();
    let mut schedule = scheduler(&plan, &windows, &pin);
    overdue_observations(&mut schedule);
    let mut persistence = MemorySchedule::default();
    let mut turns = ScriptedTurns::default();
    turns
        .scripts
        .insert(plan.targets[0].channel_id, VecDeque::from([Script::Fail]));
    assert_eq!(
        schedule
            .run_round(&mut turns, &mut persistence, later(60))
            .await
            .unwrap()
            .failed,
        1
    );
    assert_eq!(
        schedule
            .run_round(&mut turns, &mut persistence, later(119))
            .await
            .unwrap()
            .turns,
        0
    );
    assert_eq!(
        schedule
            .run_round(&mut turns, &mut persistence, later(120))
            .await
            .unwrap()
            .observed,
        1
    );
    assert_eq!(turns.calls[1].0, plan.targets[1].channel_id);
    assert_eq!(
        schedule.state.targets[0].observation.next_due,
        later(180).micros()
    );
    assert_eq!(
        schedule
            .run_round(&mut turns, &mut persistence, later(180))
            .await
            .unwrap()
            .observed,
        1
    );
    assert_eq!(
        schedule.state.targets[0].observation.next_due,
        ts(NOW).micros() + PERIOD_MICROS
    );
}

#[tokio::test]
async fn transient_role_query_and_atomic_db_failure_retry_the_same_pending_without_blocking() {
    for fault in [Script::GateDatabase, Script::AtomicDatabase] {
        let (plan, mut windows, pin) = fixture();
        windows.targets[0].backfill = Some(PublicBackfillWindow {
            oldest: ts(START),
            latest: later(-100),
        });
        let mut schedule = scheduler(&plan, &windows, &pin);
        overdue_observations(&mut schedule);
        let mut persistence = MemorySchedule::default();
        let mut turns = ScriptedTurns::default();
        turns
            .scripts
            .insert(plan.targets[0].channel_id, VecDeque::from([fault]));
        let failed = schedule
            .run_round(&mut turns, &mut persistence, later(60))
            .await
            .unwrap();
        assert_eq!(failed.failed, 1);
        assert_eq!(failed.blocked, 0);
        assert!(!schedule.state.targets[0].observation.blocked);
        assert!(!schedule.state.targets[0].backfill.blocked);
        let target = collector_target(&plan.targets[0]);
        let fence = CollectorFence::new(&target, 1).unwrap();
        let state = turns.store.load(&target, fence).await.unwrap().unwrap();
        let pending = state.observation_pending().unwrap().clone();
        assert!(state.observation_scan_through().is_none());
        assert!(state.watermark().is_none());
        assert_eq!(
            state.attempts().last().unwrap().failure,
            Some(CollectorExecutionError::ImportFailure)
        );
        let saved = schedule.state.clone();
        let mut after = scheduler(&plan, &windows, &pin);
        after
            .restore(&mut persistence, &later(90), false)
            .await
            .unwrap();
        assert_eq!(after.state.targets[0].observation.failures, 1);
        assert!(!after.state.targets[0].observation.blocked);
        assert!(RunFailures::default().finish(true, &after).is_err());
        // The periodic loop isolates this target. The real core runner resumes
        // its original window, and the successful retry clears the backoff.
        schedule.state = saved;
        assert_eq!(
            schedule
                .run_round(&mut turns, &mut persistence, later(120))
                .await
                .unwrap()
                .observed,
            1
        );
        assert_eq!(
            schedule
                .run_round(&mut turns, &mut persistence, later(180))
                .await
                .unwrap()
                .observed,
            1
        );
        assert_eq!(turns.scopes.lock().unwrap().last().unwrap().1, pending);
        assert_eq!(schedule.state.targets[0].observation.failures, 0);
        let mut bounded = RunFailures::default();
        bounded.record(&failed);
        assert!(bounded.finish(true, &schedule).is_err());
        assert!(bounded.finish(false, &schedule).is_ok());
    }
}

#[test]
fn gate_errors_do_not_turn_database_or_non_authority_faults_into_revocation() {
    assert!(role_admission_result::<()>(Ok(true)).is_ok());
    assert!(matches!(
        role_admission_result::<()>(Ok(false)),
        Err(CliError::Config(_))
    ));
    assert!(matches!(
        role_admission_result::<()>(Err(())),
        Err(CliError::Database)
    ));
    assert_eq!(
        target_gate_failure(rejected()),
        CollectorExecutionError::AccessRevoked
    );
    for fault in [
        CliError::Database,
        CliError::Archive(ArchiveError::Unavailable),
        CliError::Archive(ArchiveError::Conflict),
        CliError::Archive(ArchiveError::Internal),
    ] {
        assert_eq!(
            target_gate_failure(fault),
            CollectorExecutionError::ImportFailure
        );
        assert_eq!(
            public_import_failure(fault),
            CollectorExecutionError::ImportFailure
        );
    }
    assert_eq!(
        public_import_failure(CliError::Archive(ArchiveError::Forbidden)),
        CollectorExecutionError::AccessRevoked
    );
    assert_eq!(
        public_import_failure(CliError::Config("synthetic source construction failure")),
        CollectorExecutionError::ImportFailure
    );
}

#[tokio::test]
async fn atomic_authority_revocation_blocks_both_lanes_and_bounded_run_is_not_success() {
    let (plan, mut windows, pin) = fixture();
    windows.targets[0].backfill = Some(PublicBackfillWindow {
        oldest: ts(START),
        latest: later(-100),
    });
    let mut schedule = scheduler(&plan, &windows, &pin);
    overdue_observations(&mut schedule);
    let mut persistence = MemorySchedule::default();
    let mut turns = ScriptedTurns::default();
    turns.scripts.insert(
        plan.targets[0].channel_id,
        VecDeque::from([Script::AtomicRevoked]),
    );
    let stopped = schedule
        .run_round(&mut turns, &mut persistence, later(60))
        .await
        .unwrap();
    assert_eq!(stopped.blocked, 1);
    assert_eq!(stopped.failed, 0);
    assert!(
        schedule.state.targets[0].observation.blocked && schedule.state.targets[0].backfill.blocked
    );
    let mut failures = RunFailures::default();
    failures.record(&stopped);
    assert!(failures.finish(true, &schedule).is_err());
    assert!(failures.finish(false, &schedule).is_ok());
    assert_eq!(
        schedule
            .run_round(&mut turns, &mut persistence, later(120))
            .await
            .unwrap()
            .observed,
        1
    );
    let state = turns
        .store
        .load(
            &collector_target(&plan.targets[0]),
            CollectorFence::new(&collector_target(&plan.targets[0]), 1).unwrap(),
        )
        .await
        .unwrap()
        .unwrap();
    assert!(state.observation_pending().is_some());
    assert!(state.observation_scan_through().is_none());
}

#[tokio::test]
async fn bounded_idle_not_due_and_quota_pending_are_distinct_from_failed_or_blocked() {
    let (plan, windows, pin) = fixture();
    for script in [Script::Yield, Script::RateLimit(later(3600).micros())] {
        let pending = matches!(&script, Script::Yield);
        let mut schedule = scheduler(&plan, &windows, &pin);
        let mut persistence = MemorySchedule::default();
        let mut turns = ScriptedTurns::default();
        turns
            .scripts
            .insert(plan.targets[0].channel_id, VecDeque::from([script]));
        let mut failures = RunFailures::default();
        let idle = schedule
            .run_round(&mut turns, &mut persistence, ts(NOW))
            .await
            .unwrap();
        failures.record(&idle);
        assert_eq!(idle.turns, 0);
        assert!(failures.finish(true, &schedule).is_ok());
        let result = schedule
            .run_round(&mut turns, &mut persistence, later(60))
            .await
            .unwrap();
        failures.record(&result);
        assert_eq!(result.pending, usize::from(pending));
        assert_eq!(result.not_due, usize::from(!pending));
        assert_eq!(result.failed, 0);
        assert_eq!(result.blocked, 0);
        assert!(failures.finish(true, &schedule).is_ok());
        assert!(schedule.state.targets[0].observation.continuation);
    }
}

#[tokio::test]
async fn blocked_target_does_not_block_healthy_target_and_departure_blocks_both_lanes() {
    for script in [Script::Block, Script::AccessRevoked] {
        let (plan, mut windows, pin) = fixture();
        windows.targets[0].backfill = Some(PublicBackfillWindow {
            oldest: ts(START),
            latest: later(-100),
        });
        let access = matches!(&script, Script::AccessRevoked);
        let mut schedule = scheduler(&plan, &windows, &pin);
        overdue_observations(&mut schedule);
        let mut persistence = MemorySchedule::default();
        let mut turns = ScriptedTurns::default();
        turns
            .scripts
            .insert(plan.targets[0].channel_id, VecDeque::from([script]));
        assert_eq!(
            schedule
                .run_round(&mut turns, &mut persistence, later(60))
                .await
                .unwrap()
                .blocked,
            1
        );
        assert_eq!(
            schedule
                .run_round(&mut turns, &mut persistence, later(120))
                .await
                .unwrap()
                .observed,
            1
        );
        assert!(schedule.state.targets[0].observation.blocked);
        assert_eq!(schedule.state.targets[0].backfill.blocked, access);
        assert!(!schedule.state.targets[1].observation.blocked);
    }
}

#[tokio::test]
async fn restart_preserves_pending_scope_after_three_periods_and_the_missed_idle_lane_runs_first() {
    let (plan, windows, pin) = fixture();
    let mut schedule = scheduler(&plan, &windows, &pin);
    let mut persistence = MemorySchedule::default();
    let mut turns = ScriptedTurns::default();
    turns
        .scripts
        .insert(plan.targets[0].channel_id, VecDeque::from([Script::Yield]));
    assert_eq!(
        schedule
            .run_round(&mut turns, &mut persistence, later(60))
            .await
            .unwrap()
            .pending,
        1
    );
    let target = collector_target(&plan.targets[0]);
    let state = turns
        .store
        .load(&target, CollectorFence::new(&target, 1).unwrap())
        .await
        .unwrap()
        .unwrap();
    assert!(state.observation_scan_through().is_none());
    assert!(state.watermark().is_none());
    let pending = state.observation_pending().unwrap().clone();
    let restarted_at = later(PERIOD_SECONDS * 3 + 30);
    let mut restarted = FairScheduler::new(&plan, &windows, &pin, &restarted_at).unwrap();
    assert!(
        !restarted
            .restore(&mut persistence, &restarted_at, false)
            .await
            .unwrap()
    );
    let mut after = ScriptedTurns {
        store: turns.store.clone(),
        ..ScriptedTurns::default()
    };
    // No turn before the minimum gap has passed since the restart.
    assert_eq!(
        restarted
            .run_round(&mut after, &mut persistence, restarted_at.clone())
            .await
            .unwrap()
            .turns,
        0
    );
    // The idle lane (target 1) missed three slots while down: it is due at once
    // and runs first. The pending lane waits for its continuation gap.
    assert_eq!(
        restarted.state.targets[1].observation.next_due,
        restarted_at.micros()
    );
    let first = ts_from_micros(restarted_at.micros() + 60_000_000).unwrap();
    assert_eq!(
        restarted
            .run_round(&mut after, &mut persistence, first.clone())
            .await
            .unwrap()
            .observed,
        1
    );
    assert_eq!(after.calls[0].0, plan.targets[1].channel_id);
    assert_ne!(after.scopes.lock().unwrap()[0].1, pending);
    assert!(restarted.state.targets[1].observation.next_due > first.micros());
    // The pending lane resumes its exact persisted scope after the continuation gap.
    let due = ts_from_micros(restarted_at.micros() + 120_000_000).unwrap();
    assert_eq!(
        restarted
            .run_round(&mut after, &mut persistence, due.clone())
            .await
            .unwrap()
            .observed,
        1
    );
    assert_eq!(after.calls[1].0, plan.targets[0].channel_id);
    assert_eq!(after.scopes.lock().unwrap()[1].1, pending);
    // The pending window ended at a cutoff fixed three periods ago. Newer phase
    // boundaries have passed since, so the lane keeps continuing to the latest
    // one right away instead of idling until its slot at NOW + 4 periods.
    let latest = PhaseGrid::new(restarted.policy.epoch, 0, 2, false)
        .unwrap()
        .at_or_before(due.micros())
        .unwrap();
    assert_eq!(latest, ts(NOW).micros() + PERIOD_MICROS * 3);
    assert!(restarted.state.targets[0].observation.continuation);
    assert_eq!(restarted.state.targets[0].observation.cutoff, Some(latest));
    assert_eq!(
        restarted.state.targets[0].observation.next_due,
        due.micros() + 120_000_000
    );
    // Both lanes now work off period-sized windows, paced by the gaps: target 1
    // from its start, target 0 from its old cutoff to the rolled-forward one.
    // Run rounds until target 0 is idle again; it must not wait for a new slot.
    let mut clock = due.micros();
    let mut rounds = 0;
    while restarted.state.targets[0].observation.continuation {
        clock += 60_000_000;
        rounds += 1;
        assert!(
            rounds <= 12,
            "target 0 did not finish its rolled-forward window"
        );
        restarted
            .run_round(&mut after, &mut persistence, ts_from_micros(clock).unwrap())
            .await
            .unwrap();
    }
    assert_eq!(
        restarted.state.targets[0].observation.next_due,
        ts(NOW).micros() + PERIOD_MICROS * 4
    );
    let rolled = after
        .scopes
        .lock()
        .unwrap()
        .iter()
        .filter(|(channel, _)| *channel == plan.targets[0].channel_id)
        .filter(|(_, window)| window != &pending)
        .count();
    assert!(rolled >= 1);
    assert!(restarted.state.targets[1].observation.next_due > due.micros());
}

#[tokio::test]
async fn repeated_pending_turns_are_paced_and_commit_response_loss_retains_the_cutoff() {
    let (plan, windows, pin) = fixture();
    let mut schedule = scheduler(&plan, &windows, &pin);
    let mut persistence = MemorySchedule::default();
    let mut turns = ScriptedTurns::default();
    turns.scripts.insert(
        plan.targets[0].channel_id,
        VecDeque::from([Script::Yield, Script::Yield]),
    );
    assert_eq!(
        schedule
            .run_round(&mut turns, &mut persistence, later(60))
            .await
            .unwrap()
            .pending,
        1
    );
    for _ in 0..100 {
        assert_eq!(
            schedule
                .run_round(&mut turns, &mut persistence, later(61))
                .await
                .unwrap()
                .turns,
            0
        );
    }
    assert_eq!(turns.scopes.lock().unwrap().len(), 1);
    assert_eq!(
        schedule
            .run_round(&mut turns, &mut persistence, later(180))
            .await
            .unwrap()
            .pending,
        1
    );
    {
        let scopes = turns.scopes.lock().unwrap();
        assert_eq!(scopes[0].1, scopes[1].1);
    }
    assert_eq!(
        schedule.state.targets[0].observation.cutoff,
        Some(ts(NOW).micros())
    );
    turns.completion_delay_seconds = 90;
    assert_eq!(
        schedule
            .run_round(&mut turns, &mut persistence, later(300))
            .await
            .unwrap()
            .observed,
        1
    );
    assert_eq!(schedule.state.next_turn, later(450).micros());
    assert_eq!(
        schedule.state.targets[0].observation.next_due,
        ts(NOW).micros() + PERIOD_MICROS
    );
}

#[tokio::test]
async fn lost_scheduler_completion_response_resumes_from_committed_core_checkpoint_without_http() {
    let (plan, windows, pin) = fixture();
    let mut schedule = scheduler(&plan, &windows, &pin);
    let mut persistence = MemorySchedule {
        fail_write: Some(2),
        ..MemorySchedule::default()
    };
    let mut turns = ScriptedTurns::default();
    assert!(
        schedule
            .run_round(&mut turns, &mut persistence, later(60))
            .await
            .is_err()
    );
    let saved: ScheduleState =
        serde_json::from_str(persistence.json.lock().unwrap().as_ref().unwrap()).unwrap();
    assert!(saved.targets[0].observation.continuation);
    let mut after = FairScheduler::new(&plan, &windows, &pin, &later(120)).unwrap();
    after
        .restore(&mut persistence, &later(120), false)
        .await
        .unwrap();
    let mut restarted = ScriptedTurns {
        store: turns.store.clone(),
        ..ScriptedTurns::default()
    };
    assert_eq!(
        after
            .run_round(&mut restarted, &mut persistence, later(239))
            .await
            .unwrap()
            .turns,
        0
    );
    assert_eq!(
        after
            .run_round(&mut restarted, &mut persistence, later(240))
            .await
            .unwrap()
            .observed,
        1
    );
    assert!(restarted.scopes.lock().unwrap().is_empty());
    assert!(!after.state.targets[0].observation.continuation);
    assert_eq!(
        after.state.targets[0].observation.next_due,
        ts(NOW).micros() + PERIOD_MICROS
    );
}

#[tokio::test]
async fn durable_retry_after_uses_real_clock_not_the_old_source_cutoff() {
    let (plan, windows, pin) = fixture();
    let mut schedule = scheduler(&plan, &windows, &pin);
    let mut persistence = MemorySchedule::default();
    let mut turns = ScriptedTurns::default();
    turns.scripts.insert(
        plan.targets[0].channel_id,
        VecDeque::from([Script::RateLimit(later(3600).micros())]),
    );
    assert_eq!(
        schedule
            .run_round(&mut turns, &mut persistence, later(60))
            .await
            .unwrap()
            .turns,
        1
    );
    assert_eq!(
        schedule.state.targets[0].observation.next_due,
        later(3600).micros()
    );
    let mut after = scheduler(&plan, &windows, &pin);
    after
        .restore(&mut persistence, &later(120), false)
        .await
        .unwrap();
    let mut restarted = ScriptedTurns {
        store: turns.store.clone(),
        ..ScriptedTurns::default()
    };
    assert_eq!(
        after
            .run_round(&mut restarted, &mut persistence, later(3599))
            .await
            .unwrap()
            .turns,
        0
    );
    assert_eq!(
        after
            .run_round(&mut restarted, &mut persistence, later(3600))
            .await
            .unwrap()
            .observed,
        1
    );
    assert_eq!(restarted.scopes.lock().unwrap()[0].1.latest(), &ts(NOW));
}

#[tokio::test]
async fn cancellation_retains_both_durable_turn_reservation_and_source_pending_window() {
    let (plan, windows, pin) = fixture();
    let mut schedule = scheduler(&plan, &windows, &pin);
    let mut persistence = MemorySchedule::default();
    let mut turns = ScriptedTurns::default();
    let (started, observed_start) = tokio::sync::oneshot::channel();
    turns.scripts.insert(
        plan.targets[0].channel_id,
        VecDeque::from([Script::Wait(started)]),
    );
    let mut core = turns.store.clone();
    let serialized = persistence.json.clone();
    let mut active = Box::pin(schedule.run_round(&mut turns, &mut persistence, later(60)));
    tokio::select! { _=observed_start=>{}, _=&mut active=>panic!("must remain pending") }
    drop(active);
    let saved: ScheduleState =
        serde_json::from_str(serialized.lock().unwrap().as_ref().unwrap()).unwrap();
    assert!(saved.targets[0].observation.continuation);
    assert_eq!(saved.targets[0].observation.next_due, later(180).micros());
    let target = collector_target(&plan.targets[0]);
    assert!(
        core.load(&target, CollectorFence::new(&target, 1).unwrap())
            .await
            .unwrap()
            .unwrap()
            .observation_pending()
            .is_some()
    );
    assert_eq!(
        schedule
            .run_round(&mut turns, &mut persistence, later(120))
            .await
            .unwrap()
            .turns,
        0
    );
    assert_eq!(
        schedule
            .run_round(&mut turns, &mut persistence, later(180))
            .await
            .unwrap()
            .observed,
        1
    );
}

#[tokio::test]
async fn wallclock_backwards_pauses_and_large_forward_jump_is_bounded_not_catchup_burst() {
    let (plan, windows, pin) = fixture();
    let mut schedule = scheduler(&plan, &windows, &pin);
    let mut persistence = MemorySchedule::default();
    let mut turns = ScriptedTurns::default();
    assert_eq!(
        schedule
            .run_round(&mut turns, &mut persistence, later(60))
            .await
            .unwrap()
            .observed,
        1
    );
    assert_eq!(
        schedule
            .run_round(&mut turns, &mut persistence, later(1000))
            .await
            .unwrap()
            .turns,
        0
    );
    assert!(
        schedule
            .run_round(&mut turns, &mut persistence, later(900))
            .await
            .unwrap()
            .clock_paused
    );
    let jump = later(PERIOD_SECONDS * 500 + 60);
    assert_eq!(
        schedule
            .run_round(&mut turns, &mut persistence, jump.clone())
            .await
            .unwrap()
            .turns,
        0
    );
    assert_eq!(
        schedule
            .run_round(&mut turns, &mut persistence, jump)
            .await
            .unwrap()
            .turns,
        0
    );
    // Within one period of the jump (a longer step is itself a clock jump), and exactly the
    // first due phase of target 0.
    let first_phase = later(PERIOD_SECONDS * 500 + PERIOD_SECONDS - 60);
    assert_eq!(
        schedule
            .run_round(&mut turns, &mut persistence, first_phase.clone())
            .await
            .unwrap()
            .turns,
        1
    );
    assert_eq!(
        schedule
            .run_round(&mut turns, &mut persistence, first_phase)
            .await
            .unwrap()
            .turns,
        0
    );
    let scopes = turns.scopes.lock().unwrap();
    for (_, window) in scopes.iter() {
        assert!(window.latest().micros() - window.oldest().micros() <= PERIOD_MICROS + 600_000_000);
    }
    assert!(PhaseGrid::new(i64::MAX - 1, 1, 2, false).is_err());
    assert!(
        PhaseGrid::new(0, 0, 2, false)
            .unwrap()
            .at_or_after(i64::MAX)
            .is_err()
    );
}

#[tokio::test]
async fn large_forward_clock_step_during_a_turn_makes_the_missed_idle_target_due_at_once() {
    let (plan, windows, pin) = fixture();
    let mut schedule = scheduler(&plan, &windows, &pin);
    let mut persistence = MemorySchedule::default();
    let mut turns = ScriptedTurns {
        completion_delay_seconds: PERIOD_SECONDS * 500,
        ..ScriptedTurns::default()
    };
    assert_eq!(
        schedule
            .run_round(&mut turns, &mut persistence, later(60))
            .await
            .unwrap()
            .observed,
        1
    );
    let finished = later(PERIOD_SECONDS * 500 + 60);
    assert_eq!(schedule.state.last_clock, finished.micros());
    let observed = turns.calls[0].0;
    for target in &schedule.state.targets {
        if target.channel_id == observed {
            // The lane just observed waits for its next canonical slot.
            assert!(target.observation.next_due > finished.micros());
        } else {
            // The idle lane missed hundreds of slots while the clock stepped; it
            // is due at once (one turn, not one per missed slot).
            assert_eq!(target.observation.next_due, finished.micros());
        }
    }
    // The minimum gap still paces the catch-up: nothing before finished + gap.
    assert_eq!(
        schedule
            .run_round(
                &mut turns,
                &mut persistence,
                later(PERIOD_SECONDS * 500 + 90)
            )
            .await
            .unwrap()
            .turns,
        0
    );
    assert_eq!(
        schedule
            .run_round(
                &mut turns,
                &mut persistence,
                later(PERIOD_SECONDS * 500 + 120)
            )
            .await
            .unwrap()
            .turns,
        1
    );
    assert_eq!(turns.calls.len(), 2);
    assert_ne!(turns.calls[1].0, observed);
    let now = later(PERIOD_SECONDS * 500 + 120).micros();
    assert!(
        schedule
            .state
            .targets
            .iter()
            .all(|t| t.observation.next_due > now)
    );
}

#[test]
fn restart_makes_missed_idle_lanes_due_now_and_keeps_future_and_pending_lanes() {
    let (plan, windows, pin) = fixture();
    let mut schedule = scheduler(&plan, &windows, &pin);
    let policy = schedule.policy.clone();
    let now = ts(NOW).micros();
    schedule.state.targets[0].observation.next_due = now - 3_600_000_000;
    schedule.state.targets[1].observation.next_due = now + 3_600_000_000;
    schedule.state.targets[1].backfill.continuation = true;
    schedule.state.targets[1].backfill.next_due = now - 100_000_000;
    schedule.state.restart(&policy, now, false).unwrap();
    assert_eq!(schedule.state.targets[0].observation.next_due, now);
    assert_eq!(
        schedule.state.targets[1].observation.next_due,
        now + 3_600_000_000
    );
    assert_eq!(
        schedule.state.targets[1].backfill.next_due,
        now + policy.continuation_gap
    );
    assert!(schedule.state.next_turn >= now + policy.minimum_gap);
    schedule.state.validate(&schedule.ids(), &policy).unwrap();
}

#[test]
fn finishing_at_a_stale_cutoff_rolls_the_cutoff_forward_and_keeps_continuing() {
    let (plan, windows, pin) = fixture();
    let mut schedule = scheduler(&plan, &windows, &pin);
    let policy = schedule.policy.clone();
    let grid = PhaseGrid::new(policy.epoch, 0, 2, false).unwrap();
    let old_cutoff = grid.at_or_before(ts(NOW).micros()).unwrap();
    let now = ts(NOW).micros() + 2 * PERIOD_MICROS + 1_000_000;
    let latest = grid.at_or_before(now).unwrap();
    assert!(latest > old_cutoff);
    {
        let lane = &mut schedule.state.targets[0].observation;
        lane.continuation = true;
        lane.cutoff = Some(old_cutoff);
    }
    schedule.state.last_clock = now - 1_000;
    schedule
        .state
        .finish(
            &policy,
            0,
            Lane::Observation,
            TurnOutcome::Observed {
                through: old_cutoff,
            },
            now,
        )
        .unwrap();
    let lane = &schedule.state.targets[0].observation;
    assert!(lane.continuation);
    assert_eq!(lane.cutoff, Some(latest));
    assert_eq!(lane.next_due, now + policy.continuation_gap);
    schedule.state.validate(&schedule.ids(), &policy).unwrap();
    // Reaching the rolled-forward cutoff completes the lane as usual.
    let later_now = now + 60_000_000;
    schedule
        .state
        .finish(
            &policy,
            0,
            Lane::Observation,
            TurnOutcome::Observed { through: latest },
            later_now,
        )
        .unwrap();
    let lane = &schedule.state.targets[0].observation;
    assert!(!lane.continuation);
    assert_eq!(lane.cutoff, None);
    assert!(lane.next_due > later_now);
    assert_eq!(lane.next_due, grid.at_or_after(later_now + 1).unwrap());
}

#[tokio::test]
async fn backfill_is_sequential_fair_and_yields_to_near_due_observations() {
    let (plan, mut windows, pin) = fixture();
    for target in &mut windows.targets {
        target.backfill = Some(PublicBackfillWindow {
            oldest: ts(START),
            latest: later(-100),
        });
    }
    let mut schedule = scheduler(&plan, &windows, &pin);
    for record in &mut schedule.state.targets {
        record.backfill.next_due = ts(NOW).micros();
    }
    schedule.state.targets[0].observation.next_due = later(150).micros();
    let mut persistence = MemorySchedule::default();
    let mut turns = ScriptedTurns::default();
    assert_eq!(
        schedule
            .run_round(&mut turns, &mut persistence, later(60))
            .await
            .unwrap()
            .turns,
        0
    );
    assert_eq!(
        schedule
            .run_round(&mut turns, &mut persistence, later(150))
            .await
            .unwrap()
            .observed,
        1
    );
    for binding in &plan.targets {
        turns.scripts.insert(
            binding.channel_id,
            VecDeque::from([Script::Yield, Script::Yield]),
        );
    }
    assert_eq!(
        schedule
            .run_round(&mut turns, &mut persistence, later(210))
            .await
            .unwrap()
            .pending,
        1
    );
    assert_eq!(
        schedule
            .run_round(&mut turns, &mut persistence, later(270))
            .await
            .unwrap()
            .pending,
        1
    );
    assert_eq!(turns.calls[1], (plan.targets[0].channel_id, Lane::Backfill));
    assert_eq!(turns.calls[2], (plan.targets[1].channel_id, Lane::Backfill));
    assert_eq!(
        schedule
            .run_round(&mut turns, &mut persistence, later(330))
            .await
            .unwrap()
            .pending,
        1
    );
    assert!(!schedule.all_backfills_complete());
}

/// Lane-only executor: decides no source behavior, so these tests isolate the
/// scheduler's lane choice. Observation completes its cutoff; backfill yields,
/// which keeps the lane incomplete and due again.
#[derive(Default)]
struct LaneTurns {
    lanes: Vec<(Uuid, Lane)>,
}

#[async_trait]
impl PublicTurnExecutor for LaneTurns {
    async fn execute_turn(
        &mut self,
        binding: &PublicTargetBinding,
        _window: &PublicTargetWindow,
        lane: Lane,
        _now: SlackTs,
        cutoff: SlackTs,
    ) -> TurnOutcome {
        self.lanes.push((binding.channel_id, lane));
        match lane {
            Lane::Observation => TurnOutcome::Observed {
                through: cutoff.micros(),
            },
            Lane::Backfill => TurnOutcome::Pending,
        }
    }
}

fn with_backfill(windows: &mut PublicCollectorWindows) {
    for target in &mut windows.targets {
        target.backfill = Some(PublicBackfillWindow {
            oldest: ts(START),
            latest: later(-100),
        });
    }
}

/// Models a continuous observation backlog: every observation lane is due.
fn keep_backfills_due(scheduler: &mut FairScheduler) {
    for record in &mut scheduler.state.targets {
        record.backfill.next_due = ts(NOW).micros();
    }
}

fn lane_sequence(turns: &LaneTurns) -> Vec<Lane> {
    turns.lanes.iter().map(|(_, lane)| *lane).collect()
}

#[tokio::test]
async fn continuously_due_observations_still_give_a_backfill_turn_after_four_observation_turns() {
    use Lane::{Backfill as B, Observation as O};
    let (plan, mut windows, pin) = fixture();
    with_backfill(&mut windows);
    let mut schedule = scheduler(&plan, &windows, &pin);
    let mut persistence = MemorySchedule::default();
    let mut turns = LaneTurns::default();
    for round in 1..=10 {
        overdue_observations(&mut schedule);
        keep_backfills_due(&mut schedule);
        let summary = schedule
            .run_round(&mut turns, &mut persistence, later(60 * round))
            .await
            .unwrap();
        assert_eq!(summary.turns, 1);
    }
    assert_eq!(lane_sequence(&turns), [O, O, O, O, B, O, O, O, O, B]);
    // The two eligible backfill lanes alternate by least recent reservation.
    let backfilled: Vec<Uuid> = turns
        .lanes
        .iter()
        .filter(|(_, lane)| *lane == B)
        .map(|(id, _)| *id)
        .collect();
    assert_eq!(
        backfilled,
        [plan.targets[0].channel_id, plan.targets[1].channel_id]
    );
}

#[tokio::test]
async fn observation_is_chosen_when_no_backfill_lane_is_eligible_after_the_streak() {
    use Lane::Observation as O;
    // No backfill window configured.
    let (plan, windows, pin) = fixture();
    let mut schedule = scheduler(&plan, &windows, &pin);
    let mut persistence = MemorySchedule::default();
    let mut turns = LaneTurns::default();
    for round in 1..=6 {
        overdue_observations(&mut schedule);
        schedule
            .run_round(&mut turns, &mut persistence, later(60 * round))
            .await
            .unwrap();
    }
    assert_eq!(lane_sequence(&turns), [O; 6]);

    // Configured, but not due until long after the rounds below.
    let (plan, mut windows, pin) = fixture();
    with_backfill(&mut windows);
    let mut schedule = scheduler(&plan, &windows, &pin);
    for record in &mut schedule.state.targets {
        record.backfill.next_due = later(3600).micros();
    }
    let mut persistence = MemorySchedule::default();
    let mut turns = LaneTurns::default();
    for round in 1..=6 {
        overdue_observations(&mut schedule);
        schedule
            .run_round(&mut turns, &mut persistence, later(60 * round))
            .await
            .unwrap();
    }
    assert_eq!(lane_sequence(&turns), [O; 6]);

    // Configured and due, but already complete.
    let (plan, mut windows, pin) = fixture();
    with_backfill(&mut windows);
    let mut schedule = scheduler(&plan, &windows, &pin);
    for record in &mut schedule.state.targets {
        record.backfill.complete = true;
    }
    let mut persistence = MemorySchedule::default();
    let mut turns = LaneTurns::default();
    for round in 1..=6 {
        overdue_observations(&mut schedule);
        schedule
            .run_round(&mut turns, &mut persistence, later(60 * round))
            .await
            .unwrap();
    }
    assert_eq!(lane_sequence(&turns), [O; 6]);
}

#[tokio::test]
async fn blocked_backfill_lane_is_never_selected_even_when_the_streak_is_due() {
    use Lane::{Backfill as B, Observation as O};
    let (plan, mut windows, pin) = fixture();
    with_backfill(&mut windows);
    let mut schedule = scheduler(&plan, &windows, &pin);
    schedule.state.targets[0].backfill.blocked = true;
    let mut persistence = MemorySchedule::default();
    let mut turns = LaneTurns::default();
    for round in 1..=10 {
        overdue_observations(&mut schedule);
        keep_backfills_due(&mut schedule);
        schedule
            .run_round(&mut turns, &mut persistence, later(60 * round))
            .await
            .unwrap();
    }
    assert_eq!(lane_sequence(&turns), [O, O, O, O, B, O, O, O, O, B]);
    assert!(
        turns
            .lanes
            .iter()
            .filter(|(_, lane)| *lane == B)
            .all(|(id, _)| *id == plan.targets[1].channel_id)
    );

    // Every backfill lane blocked: observation only.
    let (plan, mut windows, pin) = fixture();
    with_backfill(&mut windows);
    let mut schedule = scheduler(&plan, &windows, &pin);
    for record in &mut schedule.state.targets {
        record.backfill.blocked = true;
    }
    let mut persistence = MemorySchedule::default();
    let mut turns = LaneTurns::default();
    for round in 1..=6 {
        overdue_observations(&mut schedule);
        keep_backfills_due(&mut schedule);
        schedule
            .run_round(&mut turns, &mut persistence, later(60 * round))
            .await
            .unwrap();
    }
    assert_eq!(lane_sequence(&turns), [O; 6]);
}

#[tokio::test]
async fn observation_streak_survives_a_restart_from_persisted_state() {
    use Lane::{Backfill as B, Observation as O};
    let (plan, mut windows, pin) = fixture();
    with_backfill(&mut windows);
    let mut schedule = scheduler(&plan, &windows, &pin);
    let mut persistence = MemorySchedule::default();
    let mut turns = LaneTurns::default();
    for round in 1..=3 {
        overdue_observations(&mut schedule);
        keep_backfills_due(&mut schedule);
        schedule
            .run_round(&mut turns, &mut persistence, later(60 * round))
            .await
            .unwrap();
    }
    let mut restarted = scheduler(&plan, &windows, &pin);
    restarted
        .restore(&mut persistence, &later(180), false)
        .await
        .unwrap();
    for round in 4..=5 {
        overdue_observations(&mut restarted);
        keep_backfills_due(&mut restarted);
        restarted
            .run_round(&mut turns, &mut persistence, later(60 * round))
            .await
            .unwrap();
    }
    assert_eq!(lane_sequence(&turns), [O, O, O, O, B]);
}

#[tokio::test]
async fn no_source_request_occurs_if_durable_schedule_reservation_fails() {
    let (plan, windows, pin) = fixture();
    let mut schedule = scheduler(&plan, &windows, &pin);
    let mut persistence = MemorySchedule {
        fail_write: Some(1),
        ..MemorySchedule::default()
    };
    let mut turns = ScriptedTurns::default();
    assert!(
        schedule
            .run_round(&mut turns, &mut persistence, later(60))
            .await
            .is_err()
    );
    assert!(turns.calls.is_empty());
    assert!(turns.store.rows.lock().unwrap().is_empty());
}

#[tokio::test]
async fn budget_barrier_is_awaited_on_success_failure_and_cancelled_worker_and_failure_is_not_ignored()
 {
    use std::sync::atomic::{AtomicBool, Ordering};
    for worker in [
        Ok(()),
        Err(CliError::Database),
        Err(CliError::Runtime("synthetic cancellation")),
    ] {
        let failed = worker.is_err();
        let awaited = AtomicBool::new(false);
        let result = finish_with_budget_barrier(worker, async {
            awaited.store(true, Ordering::SeqCst);
            Ok(())
        })
        .await;
        assert!(awaited.load(Ordering::SeqCst));
        assert_eq!(result.is_err(), failed);
    }
    let result = finish_with_budget_barrier(Ok(()), async {
        Err(archive_sources::avatar::SourceError::BudgetUnavailable)
    })
    .await;
    assert!(matches!(
        result,
        Err(CliError::Runtime(
            "public collector budget durability not confirmed"
        ))
    ));
    let result = finish_with_budget_barrier(Err(CliError::Database), async {
        Err(archive_sources::avatar::SourceError::BudgetUnavailable)
    })
    .await;
    assert!(matches!(
        result,
        Err(CliError::Runtime(
            "public collector budget durability not confirmed"
        ))
    ));
}

#[tokio::test]
async fn legacy_60s_pending_state_is_resumed_without_rebasing_or_truncation() {
    let (plan, windows, pin) = fixture();
    let target = collector_target(&plan.targets[0]);
    let mut old = CollectorState::new(
        target.clone(),
        CollectorConfig::new(Duration::from_secs(60), Duration::from_secs(600)).unwrap(),
        ts(START),
    )
    .unwrap();
    let archive_sources::CollectorPlan::Run(pending) =
        old.plan_observation(ts(START), later(10)).unwrap()
    else {
        panic!("reserve")
    };
    let mut turns = ScriptedTurns::default();
    turns
        .store
        .persist(&old, CollectorFence::new(&target, 1).unwrap())
        .await
        .unwrap();
    let mut schedule = scheduler(&plan, &windows, &pin);
    schedule.state.targets[0].observation.continuation = true;
    schedule.state.targets[0].observation.cutoff = Some(later(10).micros());
    schedule.state.targets[0].observation.next_due = later(60).micros();
    let mut persistence = MemorySchedule::default();
    assert_eq!(
        schedule
            .run_round(&mut turns, &mut persistence, later(60))
            .await
            .unwrap()
            .observed,
        1
    );
    assert_eq!(turns.scopes.lock().unwrap()[0].1, pending);
    let saved = turns
        .store
        .load(&target, CollectorFence::new(&target, 1).unwrap())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        saved.config().interval(),
        Duration::from_secs(PERIOD_SECONDS as u64)
    );
    assert_eq!(saved.bootstrap_start(), &ts(START));
    assert!(saved.watermark().is_none());
    assert_eq!(
        schedule.state.targets[0].observation.next_due,
        ts(NOW).micros() + PERIOD_MICROS
    );
}

#[tokio::test]
async fn page_quota_never_forwards_outside_plan_or_fakes_a_terminal_page() {
    let (plan, _, _) = fixture();
    let binding = &plan.targets[0];
    let mock = archive_sources::MockSlackSource::new([
        archive_sources::MockReply::page(
            None,
            br#"{"ok":true,"messages":[]}"#.to_vec(),
            Some("synthetic-next".into()),
        ),
        archive_sources::MockReply::page(
            Some("synthetic-next".into()),
            br#"{"ok":true,"messages":[]}"#.to_vec(),
            None,
        ),
    ]);
    let mut source = TurnSource {
        source: mock,
        target: collector_target(binding),
        remaining: 1,
        yielded: false,
        cursor_expired: false,
    };
    let request = SourceRequest {
        team_id: binding.slack_team_id.clone(),
        channel_id: binding.slack_channel_id.clone(),
        kind: archive_sources::SourceRequestKind::History {
            oldest: Some(ts(START)),
            latest: Some(ts(NOW)),
            inclusive: false,
        },
        cursor: None,
        limit: 100,
    };
    let mut outside = request.clone();
    outside.channel_id = plan.targets[1].slack_channel_id.clone();
    assert_eq!(
        source.fetch_page(outside).await.unwrap_err(),
        SourceError::ChannelNotAllowed
    );
    assert!(source.source.requests().is_empty());
    let page = source.fetch_page(request.clone()).await.unwrap();
    assert!(!page.enumeration_complete);
    let mut next = request;
    next.cursor = page.next_cursor;
    assert_eq!(
        source.fetch_page(next).await.unwrap_err(),
        SourceError::MidStreamFailure
    );
    assert!(source.yielded);
    assert_eq!(source.source.requests().len(), 1);
}

#[tokio::test]
async fn page_quota_is_not_spent_by_a_budget_deferral() {
    let (plan, _, _) = fixture();
    let binding = &plan.targets[0];
    let mock = archive_sources::MockSlackSource::new([
        archive_sources::MockReply::rate_limited(5),
        archive_sources::MockReply::page(None, br#"{"ok":true,"messages":[]}"#.to_vec(), None),
        archive_sources::MockReply::mid_stream_failure(),
    ]);
    let mut source = TurnSource {
        source: mock,
        target: collector_target(binding),
        remaining: 2,
        yielded: false,
        cursor_expired: false,
    };
    let request = SourceRequest {
        team_id: binding.slack_team_id.clone(),
        channel_id: binding.slack_channel_id.clone(),
        kind: archive_sources::SourceRequestKind::History {
            oldest: Some(ts(START)),
            latest: Some(ts(NOW)),
            inclusive: false,
        },
        cursor: None,
        limit: 100,
    };
    // Deferred by the budget: the slot is given back.
    assert_eq!(
        source.fetch_page(request.clone()).await.unwrap_err(),
        SourceError::RateLimited {
            retry_after_seconds: 5
        }
    );
    assert_eq!(source.remaining, 2);
    // A successful request spends one slot.
    source.fetch_page(request.clone()).await.unwrap();
    assert_eq!(source.remaining, 1);
    // Any other error still spends the slot.
    assert_eq!(
        source.fetch_page(request).await.unwrap_err(),
        SourceError::MidStreamFailure
    );
    assert_eq!(source.remaining, 0);
    assert!(!source.yielded);
}

#[tokio::test]
async fn page_quota_is_spent_by_an_error_that_is_not_a_deferral() {
    let (plan, _, _) = fixture();
    let binding = &plan.targets[0];
    // The mock answers an unexpected cursor with InvalidPage, a non-deferral error.
    let mock = archive_sources::MockSlackSource::new([archive_sources::MockReply::page(
        Some("synthetic-other".into()),
        br#"{"ok":true,"messages":[]}"#.to_vec(),
        None,
    )]);
    let mut source = TurnSource {
        source: mock,
        target: collector_target(binding),
        remaining: 3,
        yielded: false,
        cursor_expired: false,
    };
    let request = SourceRequest {
        team_id: binding.slack_team_id.clone(),
        channel_id: binding.slack_channel_id.clone(),
        kind: archive_sources::SourceRequestKind::History {
            oldest: Some(ts(START)),
            latest: Some(ts(NOW)),
            inclusive: false,
        },
        cursor: None,
        limit: 100,
    };
    assert_eq!(
        source.fetch_page(request).await.unwrap_err(),
        SourceError::InvalidPage
    );
    assert_eq!(source.remaining, 2);
}

/// Exercise the actual transport parser/commit/recovery loop with the public
/// one-request quota, then the actual core + scheduler. Only the DB adapter and
/// HTTP endpoint are replaced with deterministic in-memory fakes.
struct CursorWindow {
    source: TurnSource<archive_sources::MockSlackSource>,
    pages: archive_sources::MockImportStore,
    root: Option<SlackTs>,
    yielded: bool,
}

#[async_trait]
impl CollectorWindowExecutor for CursorWindow {
    async fn execute_window(
        &mut self,
        target: &CollectorTarget,
        window: &PendingWindow,
    ) -> Result<WindowCompletion, CollectorExecutionError> {
        self.source.remaining = 1;
        self.source.yielded = false;
        self.source.cursor_expired = false;
        self.yielded = false;
        let mapping = ImportMapping::single(
            target.workspace_id(),
            target.channel_id(),
            target.team_id(),
            target.slack_channel_id(),
        )
        .unwrap();
        let (key, method, kind) = match &self.root {
            None => (
                window.scope_key().to_owned(),
                "history",
                archive_sources::SourceRequestKind::History {
                    oldest: Some(window.oldest().clone()),
                    latest: Some(window.latest().clone()),
                    inclusive: false,
                },
            ),
            Some(root) => (
                window.replies_scope_key(root),
                "replies",
                archive_sources::SourceRequestKind::Replies {
                    thread_ts: root.clone(),
                    oldest: Some(window.oldest().clone()),
                    latest: Some(window.latest().clone()),
                    inclusive: false,
                },
            ),
        };
        let scope = ImportScope::new(
            key.clone(),
            target.team_id(),
            target.slack_channel_id(),
            method,
            Some(window.oldest().clone()),
            Some(window.latest().clone()),
            self.root.clone(),
        )
        .unwrap();
        let options = archive_sources::ImportRunOptions {
            initial_cursor: self.pages.checkpoint().map(str::to_owned),
            request_kind: kind,
            scope: Some(scope),
            max_cursor_recoveries: PUBLIC_CURSOR_RECOVERIES,
            max_rate_limit_retries: 0,
            ..archive_sources::ImportRunOptions::default()
        };
        let provenance = archive_sources::ImportProvenance::new(
            "synthetic public cursor fault",
            NOW,
            archive_core::SourceKind::History,
        )
        .unwrap();
        let result = archive_sources::run_import_with_sleeper(
            &mut self.source,
            &mut self.pages,
            &ImportParser::default(),
            &mapping,
            archive_core::SourceKind::History,
            provenance,
            key,
            options,
            &mut archive_sources::MockSleeper::default(),
        )
        .await
        .map(|_| WindowCompletion::complete())
        .map_err(crate::map_import_run_error);
        public_window_result(
            result,
            self.source.yielded,
            self.source.cursor_expired,
            &mut self.yielded,
        )
    }
}

struct CursorTurns {
    state_store: MemoryStore,
    window: CursorWindow,
}

#[async_trait]
impl PublicTurnExecutor for CursorTurns {
    async fn execute_turn(
        &mut self,
        binding: &PublicTargetBinding,
        window: &PublicTargetWindow,
        lane: Lane,
        now: SlackTs,
        cutoff: SlackTs,
    ) -> TurnOutcome {
        assert_eq!(lane, Lane::Observation);
        let target = collector_target(binding);
        let result = archive_sources::run_scheduled_observation_cycle(
            &mut self.state_store,
            &mut self.window,
            &target,
            CollectorConfig::public_schedule(Duration::from_secs(600)).unwrap(),
            window.bootstrap_start.clone(),
            window.observation_start.clone().unwrap(),
            now.clone(),
            cutoff,
            CollectorFence::new(&target, 1).unwrap(),
            &CollectorCycleGate::default(),
        )
        .await;
        cycle_outcome(
            result,
            lane,
            &now,
            self.window.yielded,
            self.window.source.cursor_expired,
        )
    }
}

#[tokio::test]
async fn cursor_expiring_every_turn_holds_history_or_replies_without_replaying_the_first_page() {
    for root in [None, Some(ts("1699827801.000000"))] {
        let (plan, windows, pin) = fixture_count(1);
        let target = collector_target(&plan.targets[0]);
        let mock = archive_sources::MockSlackSource::new([
            archive_sources::MockReply::page(
                None,
                br#"{"ok":true,"messages":[{"type":"message","ts":"1699827801.000000","user":"U00000001","text":"synthetic cursor fixture"}]}"#.to_vec(),
                Some("synthetic-expiring-cursor".into()),
            ),
            archive_sources::MockReply::ExpiredCursor,
            // A faulty reset would reach this again. It must remain unused.
            archive_sources::MockReply::page(
                None,
                br#"{"ok":true,"messages":[]}"#.to_vec(),
                Some("synthetic-expiring-cursor".into()),
            ),
        ]);
        let mut turns = CursorTurns {
            state_store: MemoryStore::default(),
            window: CursorWindow {
                source: TurnSource {
                    source: mock,
                    target: target.clone(),
                    remaining: 1,
                    yielded: false,
                    cursor_expired: false,
                },
                pages: archive_sources::MockImportStore::default(),
                root,
                yielded: false,
            },
        };
        let mut schedule = scheduler(&plan, &windows, &pin);
        let mut persistence = MemorySchedule::default();
        let first = schedule
            .run_round(&mut turns, &mut persistence, later(60))
            .await
            .unwrap();
        assert_eq!(first.pending, 1);
        assert_eq!(turns.window.source.source.requests().len(), 1);
        let fence = CollectorFence::new(&target, 1).unwrap();
        let original = turns
            .state_store
            .load(&target, fence)
            .await
            .unwrap()
            .unwrap()
            .observation_pending()
            .unwrap()
            .clone();
        let expected_scope = turns.window.pages.committed_scopes()[0].clone();
        let second = schedule
            .run_round(&mut turns, &mut persistence, later(180))
            .await
            .unwrap();
        assert_eq!(second.cursor_recovery_held, 1);
        assert_eq!(second.blocked, 1);
        assert_eq!(second.observed, 0);
        assert_eq!(turns.window.source.source.requests().len(), 2);
        assert_eq!(turns.window.pages.committed_pages().len(), 1);
        assert_eq!(
            turns.window.pages.committed_pages()[0].events[0]
                .source
                .ts
                .as_str(),
            "1699827801.000000"
        );
        assert_eq!(
            turns.window.pages.checkpoint(),
            Some("synthetic-expiring-cursor")
        );
        assert!(!turns.window.pages.checkpoint_was_reset());
        assert!(!turns.window.pages.checkpoint_is_complete());
        assert_eq!(turns.window.pages.committed_scopes()[0], expected_scope);
        let held = turns
            .state_store
            .load(&target, fence)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(held.observation_pending(), Some(&original));
        assert!(held.observation_scan_through().is_none());
        assert!(held.watermark().is_none());
        let facts = held.attempts().last().unwrap().completion.as_ref().unwrap();
        assert!(
            !facts.enumeration_complete
                && !facts.page_coverage_complete
                && !facts.page_integrity_complete
        );
        assert_eq!(facts.held_records, 0); // Expiry is NOT a fabricated held record.
        let requests = turns.window.source.source.requests();
        assert_eq!(requests[0].kind, requests[1].kind);
        assert!(requests[0].cursor.is_none());
        assert_eq!(
            requests[1].cursor.as_deref(),
            Some("synthetic-expiring-cursor")
        );
        let mut restored = scheduler(&plan, &windows, &pin);
        restored
            .restore(&mut persistence, &later(240), false)
            .await
            .unwrap();
        assert_eq!(restored.cursor_recovery_held_lanes(), 1);
        assert!(matches!(
            RunFailures::default().finish(true, &restored),
            Err(CliError::Runtime(
                "public collector cursor recovery held; forward progress unresolved"
            ))
        ));
        for round in 0..100 {
            assert_eq!(
                restored
                    .run_round(&mut turns, &mut persistence, later(360 + round * 120))
                    .await
                    .unwrap()
                    .turns,
                0
            );
        }
        assert_eq!(turns.window.source.source.requests().len(), 2);
        // Also model a crash after the core hold but before scheduler finish:
        // restoring only the core still returns Blocked without another page.
        let result = archive_sources::run_scheduled_observation_cycle(
            &mut turns.state_store,
            &mut turns.window,
            &target,
            CollectorConfig::public_schedule(Duration::from_secs(600)).unwrap(),
            ts(START),
            ts(START),
            later(3600),
            ts(NOW),
            fence,
            &CollectorCycleGate::default(),
        )
        .await
        .unwrap();
        assert!(matches!(result, CollectorCycleResult::Blocked { .. }));
        assert_eq!(turns.window.source.source.requests().len(), 2);
    }
}

#[test]
fn pinned_plan_rejects_outside_binding_changed_evidence_and_window_expansion() {
    let (plan, mut windows, pin) = fixture();
    assert!(windows.validate(&plan, &pin).is_ok());
    let mut outside = plan.targets[0].clone();
    outside.slack_channel_id = "C00000009".into();
    assert!(ensure_binding_in_plan(&plan, &outside).is_err());
    outside = plan.targets[0].clone();
    outside.mapping_evidence_hash = "c".repeat(64);
    assert!(ensure_binding_in_plan(&plan, &outside).is_err());
    windows.targets[0].channel_id = Uuid::from_u128(99);
    assert!(windows.validate(&plan, &pin).is_err());
    let (_, mut windows, _) = fixture();
    windows.targets.pop();
    assert!(windows.validate(&plan, &pin).is_err());
    let (_, mut windows, _) = fixture();
    windows.targets[1] = windows.targets[0].clone();
    assert!(windows.validate(&plan, &pin).is_err());
    let (_, mut windows, _) = fixture();
    windows.plan_sha256 = "c".repeat(64);
    assert!(windows.validate(&plan, &pin).is_err());
}

#[test]
fn public_atomic_adapter_requires_an_exact_binding_from_the_approved_plan() {
    let (plan, _, pin) = fixture();
    assert!(PublicCollectorAdmission::new(&plan, &pin, &plan.targets[0]).is_ok());
    for outside in [
        PublicTargetBinding {
            slack_channel_id: "C00000009".into(),
            ..plan.targets[0].clone()
        },
        PublicTargetBinding {
            slack_team_id: "T00000009".into(),
            ..plan.targets[0].clone()
        },
        PublicTargetBinding {
            channel_id: plan.targets[1].channel_id,
            ..plan.targets[0].clone()
        },
        PublicTargetBinding {
            mapping_evidence_hash: "c".repeat(64),
            ..plan.targets[0].clone()
        },
    ] {
        assert!(PublicCollectorAdmission::new(&plan, &pin, &outside).is_err());
    }
}

#[test]
fn public_window_overlap_is_one_to_3600_seconds_while_legacy_zero_remains_valid() {
    let (plan, windows, pin) = fixture();
    for value in [0, 3601, u64::MAX] {
        let mut bad = windows.clone();
        bad.overlap_seconds = value;
        assert!(bad.validate(&plan, &pin).is_err());
        assert!(bad.collector_config().is_err());
    }
    for value in [1, 3600] {
        let mut valid = windows.clone();
        valid.overlap_seconds = value;
        assert!(valid.validate(&plan, &pin).is_ok());
        assert!(valid.collector_config().is_ok());
    }
    assert!(CollectorConfig::new(Duration::from_secs(60), Duration::ZERO).is_ok());
    let legacy: CollectorConfig =
        serde_json::from_str(r#"{"interval_micros":60000000,"overlap_micros":0}"#).unwrap();
    assert!(legacy.validate().is_ok());
}

#[test]
fn old_schedule_json_defaults_cursor_hold_but_held_flag_cannot_claim_completion() {
    let (plan, windows, pin) = fixture();
    let normal = scheduler(&plan, &windows, &pin);
    let mut json = serde_json::to_value(&normal.state).unwrap();
    for target in json["targets"].as_array_mut().unwrap() {
        for lane in ["observation", "backfill"] {
            target[lane]
                .as_object_mut()
                .unwrap()
                .remove("cursor_recovery_held");
        }
    }
    let legacy: ScheduleState = serde_json::from_value(json).unwrap();
    assert!(legacy.validate(&normal.ids(), &normal.policy).is_ok());
    let mut invalid = legacy.clone();
    invalid.targets[0].observation.cursor_recovery_held = true;
    assert!(invalid.validate(&normal.ids(), &normal.policy).is_err());
    invalid.targets[0].observation.blocked = true;
    invalid.targets[0].observation.continuation = true;
    invalid.targets[0].observation.cutoff = Some(ts(NOW).micros());
    assert!(invalid.validate(&normal.ids(), &normal.policy).is_ok());
    invalid.targets[0].observation.complete = true;
    assert!(invalid.validate(&normal.ids(), &normal.policy).is_err());
}

#[test]
fn schema_v2_rejects_legacy_frequency_bursts_short_gaps_and_unknown_fields() {
    let (plan, windows, pin) = fixture();
    for interval in [60, 86400, 172800, 14401] {
        let mut bad = windows.clone();
        bad.interval_seconds = interval;
        assert!(bad.validate(&plan, &pin).is_err());
    }
    let mut bad = windows.clone();
    bad.version = 1;
    assert!(bad.validate(&plan, &pin).is_err());
    let mut bad = windows.clone();
    bad.max_turns_per_round = 2;
    assert!(bad.validate(&plan, &pin).is_err());
    let mut bad = windows.clone();
    bad.minimum_turn_gap_seconds = MIN_TURN_GAP_SECONDS - 1;
    assert!(bad.validate(&plan, &pin).is_err());
    let mut bad = windows.clone();
    bad.minimum_turn_gap_seconds = MIN_TURN_GAP_SECONDS;
    bad.continuation_gap_seconds = MIN_TURN_GAP_SECONDS;
    assert!(bad.validate(&plan, &pin).is_ok());
    let mut bad = windows.clone();
    bad.continuation_gap_seconds = 59;
    assert!(bad.validate(&plan, &pin).is_err());
    let mut bad = windows.clone();
    bad.page_requests_per_turn = MAX_PAGE_REQUESTS + 1;
    assert!(bad.validate(&plan, &pin).is_err());
    let mut bad = windows.clone();
    bad.page_requests_per_turn = 0;
    assert!(bad.validate(&plan, &pin).is_err());
    let mut bad = windows.clone();
    bad.turn_timeout_seconds = MAX_TURN_TIMEOUT_SECONDS + 1;
    assert!(bad.validate(&plan, &pin).is_err());
    let mut fast = windows.clone();
    fast.minimum_turn_gap_seconds = MIN_TURN_GAP_SECONDS;
    fast.continuation_gap_seconds = MIN_TURN_GAP_SECONDS;
    fast.page_requests_per_turn = MAX_PAGE_REQUESTS;
    fast.turn_timeout_seconds = MAX_TURN_TIMEOUT_SECONDS;
    fast.round_interval_seconds = 5;
    assert!(fast.validate(&plan, &pin).is_ok());
    let mut bad = windows.clone();
    bad.method_minimum_intervals_ms[0] = 0;
    assert!(bad.validate(&plan, &pin).is_err());
    let mut bad = windows.clone();
    bad.targets[0].observation_start = Some(later(1));
    assert!(bad.validate_time_bounds(&ts(NOW)).is_err());
    assert!(serde_json::from_value::<PublicTargetWindow>(serde_json::json!({ "channel_id":plan.targets[0].channel_id,
        "enabled":true,"bootstrap_start":START,"observation_start":START,"backfill":null,"auto_join":true })).is_err());
    let mut saved = scheduler(&plan, &windows, &pin).state;
    saved.targets.reverse();
    assert!(
        saved
            .validate(
                &scheduler(&plan, &windows, &pin).ids(),
                &scheduler(&plan, &windows, &pin).policy
            )
            .is_err()
    );
    let normal = scheduler(&plan, &windows, &pin);
    let mut saved = normal.state.clone();
    saved.targets[0].observation.continuation = true;
    assert!(saved.validate(&normal.ids(), &normal.policy).is_err());
    let mut saved = normal.state.clone();
    saved.targets[0].observation.cutoff = Some(ts(NOW).micros());
    assert!(saved.validate(&normal.ids(), &normal.policy).is_err());
    let mut saved = normal.state.clone();
    saved.targets[0].backfill.cutoff = Some(ts(NOW).micros());
    assert!(saved.validate(&normal.ids(), &normal.policy).is_err());
}

#[test]
fn public_command_remains_separate_from_legacy_api_ledger_and_owner_admission() {
    let cli = crate::Cli::try_parse_from([
        "slacklogger",
        "slack-collect-public",
        "--plan",
        "/private/plan.json",
        "--plan-sha256",
        &"a".repeat(64),
        "--windows",
        "/private/windows.json",
        "--windows-sha256",
        &"b".repeat(64),
        "--once",
    ])
    .unwrap();
    assert!(crate::validate_command_mode(Some(MODE), &cli.command).is_ok());
    for mode in [None, Some("d0"), Some("production-k22")] {
        assert!(crate::validate_command_mode(mode, &cli.command).is_err());
    }
    for args in [
        vec!["slacklogger", "serve"],
        vec!["slacklogger", "migrate"],
        vec![
            "slacklogger",
            "ledger-status",
            "--batch-id",
            "00000000-0000-0000-0000-000000000001",
        ],
    ] {
        assert!(
            crate::validate_command_mode(
                Some(MODE),
                &crate::Cli::try_parse_from(args).unwrap().command
            )
            .is_err()
        );
    }
    let options = PgConnectOptions::new()
        .host("127.0.0.1")
        .port(55434)
        .database("slacklogger_k22")
        .username("slacklogger_app");
    assert!(validate_database_options(&options).is_ok());
    assert!(validate_database_options(&options.clone().username("slacklogger_owner")).is_err());
    assert!(validate_database_options(&options.clone().port(55435)).is_err());
    assert!(validate_database_options(&options.clone().host("localhost")).is_err());
    assert!(validate_database_options(&options.database("slacklogger_test")).is_err());
}

#[test]
fn private_loader_requires_exact_pin_owner_modes_regular_file_and_no_links() {
    use std::os::unix::fs::{PermissionsExt, symlink};
    let dir = std::env::temp_dir().join(format!(
        "slacklogger-public-collector-synthetic-{}",
        Uuid::new_v4()
    ));
    std::fs::create_dir(&dir).unwrap();
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    let dir = dir.canonicalize().unwrap();
    let path = dir.join("plan.json");
    std::fs::write(&path, b"synthetic metadata").unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
    let pin = hash(b"synthetic metadata");
    assert!(read_pinned(&path, &pin).is_ok());
    assert!(read_pinned(&path, &"a".repeat(64)).is_err());
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
    assert!(read_pinned(&path, &pin).is_err());
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
    symlink(&path, dir.join("symlink")).unwrap();
    assert!(read_pinned(&dir.join("symlink"), &pin).is_err());
    std::fs::hard_link(&path, dir.join("hardlink")).unwrap();
    assert!(read_pinned(&path, &pin).is_err());
    assert!(read_pinned(Path::new("relative.json"), &pin).is_err());
    assert!(
        read_pinned(
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("Cargo.toml")
                .as_path(),
            &pin
        )
        .is_err()
    );
}

/// Cross-language golden value: the same plan and windows are rebuilt by
/// scripts/generate_plan_migration.py (schedule_identity) and must give the same digest.
/// If this changes, the offline replica used to build the schedule row must change too.
#[test]
fn schedule_identity_golden_matches_the_offline_replica() {
    let (mut plan, mut windows, pin) = fixture_count(3);
    plan.targets[1].channel_kind = archive_core::public_collection::PublicChannelKind::Private;
    windows.targets[2].backfill = Some(PublicBackfillWindow {
        oldest: ts(START),
        latest: ts(NOW),
    });
    let scheduler = FairScheduler::new(&plan, &windows, &pin, &ts(NOW)).unwrap();
    assert_eq!(
        scheduler.policy.identity,
        "7f70fc8347ac170784fe04d510454ef0202d03c524d5da05fa5b54a866bd55bd"
    );
}

const SYNTHETIC_TEAM: &str = "T00000001";
const SYNTHETIC_CHANNEL: &str = "C00000002";

/// Synthetic auth.test body for the loopback mock. No real workspace is named.
fn synthetic_auth_body() -> serde_json::Value {
    serde_json::json!({
        "ok": true,
        "url": "https://synthetic.slack.com/",
        "team": "Synthetic",
        "team_id": SYNTHETIC_TEAM,
        "user_id": "U00000001"
    })
}

/// Synthetic conversations.info body: a private channel the bot is a member of,
/// with every flag present. Overrides replace the defaults for one case.
fn synthetic_private_info_body(overrides: &[(&str, bool)]) -> serde_json::Value {
    let mut channel = serde_json::json!({
        "id": SYNTHETIC_CHANNEL,
        "name": "synthetic-private",
        "is_private": true,
        "is_im": false,
        "is_mpim": false,
        "is_channel": true,
        "is_group": false,
        "is_member": true,
        "is_archived": false,
        "is_shared": false,
        "is_ext_shared": false,
        "is_org_shared": false
    });
    for (name, value) in overrides {
        channel[*name] = serde_json::json!(value);
    }
    serde_json::json!({
        "ok": true,
        "context_team_id": SYNTHETIC_TEAM,
        "channel": channel
    })
}

fn synthetic_source(config: SlackApiConfig, base_url: &str) -> SlackWebApiSource {
    SlackWebApiSource::from_loopback_base_url(
        SlackToken::from_secret("synthetic-collector-token").unwrap(),
        config,
        base_url,
    )
    .unwrap()
}

#[test]
fn source_admission_follows_only_the_approved_binding_kind() {
    let public = public_source_config(
        "synthetic",
        SYNTHETIC_TEAM,
        "C00000001",
        PublicChannelKind::Public,
    )
    .unwrap();
    assert_eq!(public.private_channel, PrivateChannelAdmission::Denied);
    let private = public_source_config(
        "synthetic",
        SYNTHETIC_TEAM,
        SYNTHETIC_CHANNEL,
        PublicChannelKind::Private,
    )
    .unwrap();
    assert_eq!(private.private_channel, PrivateChannelAdmission::Allowed);
    assert_eq!(private.workspace_slug, "synthetic");
    assert_eq!(private.expected_team_id, SYNTHETIC_TEAM);
    assert_eq!(private.allowed_channel_id, SYNTHETIC_CHANNEL);
    // Identifier validation is the same for both kinds.
    assert!(
        public_source_config("synthetic", SYNTHETIC_TEAM, "", PublicChannelKind::Private).is_err()
    );
    assert!(
        public_source_config(
            "",
            SYNTHETIC_TEAM,
            SYNTHETIC_CHANNEL,
            PublicChannelKind::Public
        )
        .is_err()
    );
}

#[tokio::test]
async fn approved_private_binding_is_probed_and_a_public_binding_refuses_the_same_shape() {
    let private = public_source_config(
        "synthetic",
        SYNTHETIC_TEAM,
        SYNTHETIC_CHANNEL,
        PublicChannelKind::Private,
    )
    .unwrap();
    let (base_url, server) = synthetic_http_server(vec![
        synthetic_auth_body(),
        synthetic_private_info_body(&[]),
    ])
    .await;
    let mut source = synthetic_source(private, &base_url);
    let probe = source
        .probe()
        .await
        .expect("an approved private member channel is admitted");
    assert!(probe.conversation.is_private);
    assert!(source.is_preflighted());
    assert_eq!(server.await.unwrap().len(), 2);

    // The same private response under a public binding is still rejected, so a
    // probe response alone can never widen the admission.
    let public = public_source_config(
        "synthetic",
        SYNTHETIC_TEAM,
        SYNTHETIC_CHANNEL,
        PublicChannelKind::Public,
    )
    .unwrap();
    let (base_url, server) = synthetic_http_server(vec![
        synthetic_auth_body(),
        synthetic_private_info_body(&[]),
    ])
    .await;
    let mut source = synthetic_source(public, &base_url);
    assert_eq!(
        source.probe().await.unwrap_err(),
        SourceError::ChannelNotAllowed
    );
    assert!(!source.is_preflighted());
    assert_eq!(server.await.unwrap().len(), 2);
}

#[tokio::test]
async fn approved_private_binding_still_refuses_archived_shared_dm_and_non_member_channels() {
    let unsafe_shapes: [&[(&str, bool)]; 5] = [
        &[("is_archived", true)],
        &[("is_ext_shared", true)],
        &[("is_member", false)],
        &[("is_im", true)],
        &[("is_mpim", true), ("is_channel", false)],
    ];
    for overrides in unsafe_shapes {
        let private = public_source_config(
            "synthetic",
            SYNTHETIC_TEAM,
            SYNTHETIC_CHANNEL,
            PublicChannelKind::Private,
        )
        .unwrap();
        let (base_url, server) = synthetic_http_server(vec![
            synthetic_auth_body(),
            synthetic_private_info_body(overrides),
        ])
        .await;
        let mut source = synthetic_source(private, &base_url);
        assert_eq!(
            source.probe().await.unwrap_err(),
            SourceError::ChannelNotAllowed,
            "unsafe shape {overrides:?} must stay fail-closed"
        );
        assert!(!source.is_preflighted());
        assert_eq!(server.await.unwrap().len(), 2);
    }
}

#[test]
fn reissue_unblocks_only_the_listed_observation_lanes() {
    let (plan, windows, pin) = fixture();
    let mut schedule = scheduler(&plan, &windows, &pin);
    for target in &mut schedule.state.targets {
        target.observation.blocked = true;
        target.backfill.blocked = true;
    }
    let listed: std::collections::BTreeSet<Uuid> =
        [plan.targets[0].channel_id].into_iter().collect();
    assert_eq!(schedule.state.unblock_observation(&listed), 1);
    assert!(!schedule.state.targets[0].observation.blocked);
    assert!(schedule.state.targets[0].backfill.blocked);
    for target in schedule.state.targets.iter().skip(1) {
        assert!(target.observation.blocked);
        assert!(target.backfill.blocked);
    }
    // A lane that is already eligible is not counted again.
    assert_eq!(schedule.state.unblock_observation(&listed), 0);
    let unknown: std::collections::BTreeSet<Uuid> = [Uuid::from_u128(1)].into_iter().collect();
    assert_eq!(schedule.state.unblock_observation(&unknown), 0);
}

fn failure(class: &'static str, detail: Option<&str>) -> TurnFailure {
    TurnFailure::new(class, detail.map(str::to_owned))
}

#[test]
fn a_failed_turn_is_classified_without_leaking_what_failed() {
    let cases = [
        (CliError::Filesystem, failure("filesystem", None)),
        (CliError::Database, failure("db", None)),
        (
            CliError::Config("Slack token file must be outside the repository"),
            failure(
                "config",
                Some("Slack token file must be outside the repository"),
            ),
        ),
        (
            CliError::Runtime("public collector budget durability not confirmed"),
            failure(
                "runtime",
                Some("public collector budget durability not confirmed"),
            ),
        ),
        (
            CliError::Archive(ArchiveError::InvalidInput("too_many_files")),
            failure("archive", Some("too_many_files")),
        ),
        (
            CliError::Parse(ArchiveError::Unavailable),
            failure("parse", Some("archive_unavailable")),
        ),
        (
            CliError::Slack(SourceError::Timeout),
            failure("timeout", None),
        ),
        (
            CliError::Slack(SourceError::HttpFailure { status: 503 }),
            failure("slack_http", Some("503")),
        ),
        (
            CliError::Slack(SourceError::ApiError("internal_error")),
            failure("slack_api", Some("internal_error")),
        ),
        (
            CliError::Slack(SourceError::ApiFailure),
            failure("slack_api", None),
        ),
        (
            CliError::Slack(SourceError::TransportFailure),
            failure("slack_transport", None),
        ),
        (
            CliError::Slack(SourceError::InvalidResponse),
            failure("slack_source", Some("invalid_response")),
        ),
    ];
    for (error, expected) in cases {
        assert_eq!(TurnFailure::of_cli(&error), expected, "{error}");
    }
    assert_eq!(
        failure("filesystem", None).line(Lane::Observation),
        "slack-collect-public: turn_failed lane=observation class=filesystem"
    );
    assert_eq!(
        failure("slack_api", Some("internal_error")).line(Lane::Backfill),
        "slack-collect-public: turn_failed lane=backfill class=slack_api detail=\"internal_error\""
    );
    // Whatever a detail holds, the line keeps to plain words.
    let line = failure(
        "runtime",
        Some("https://example.invalid/x?token=xoxb-SECRET&channel=C0123456789 #general"),
    )
    .line(Lane::Observation);
    for forbidden in [':', '/', '?', '=', '&', '#'] {
        let tail = line.split("detail=").nth(1).unwrap();
        assert!(!tail.contains(forbidden), "{line}");
    }
    assert!(line.len() < 200, "{line}");
}

#[test]
fn a_failed_cycle_uses_the_recorded_cause_only_for_its_own_window_failures() {
    let cause = failure("slack_http", Some("500"));
    for error in [
        CollectorExecutionError::SourceFailure,
        CollectorExecutionError::ImportFailure,
        CollectorExecutionError::ParserFailure,
    ] {
        let result = Err(CollectorRunError::Execution(error));
        assert_eq!(
            TurnFailure::of_cycle(&result, Some(cause.clone())),
            cause,
            "{error}"
        );
    }
    // Without a recorded cause the class says which stage failed.
    assert_eq!(
        TurnFailure::of_cycle(
            &Err(CollectorRunError::Execution(
                CollectorExecutionError::SourceFailure
            )),
            None
        ),
        failure("source", None)
    );
    assert_eq!(
        TurnFailure::of_cycle(
            &Err(CollectorRunError::Execution(
                CollectorExecutionError::ParserFailure
            )),
            None
        ),
        failure("parser", None)
    );
    // Other failures are not explained by an earlier window error.
    assert_eq!(
        TurnFailure::of_cycle(
            &Err(CollectorRunError::Persistence(
                CollectorPersistenceError::Unavailable
            )),
            Some(cause.clone())
        ),
        failure("collector_persistence", Some("Unavailable"))
    );
    assert_eq!(
        TurnFailure::of_cycle(
            &Err(CollectorRunError::State(
                archive_sources::CollectorError::InvalidState
            )),
            Some(cause.clone())
        ),
        failure("collector_state", Some("InvalidState"))
    );
    assert_eq!(
        TurnFailure::of_cycle(&Err(CollectorRunError::AlreadyRunning), Some(cause.clone())),
        failure("collector_busy", None)
    );
    assert_eq!(
        TurnFailure::of_cycle(
            &Err(CollectorRunError::Execution(
                CollectorExecutionError::Cancelled
            )),
            Some(cause)
        ),
        failure("cancelled", None)
    );
}
