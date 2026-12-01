//! Sequential bounded provider steps over a frozen explicit target list.
//! Partial pagination is bound to one durable lease/proof and is never authority.

use std::{
    cmp::Reverse,
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
    time::Duration,
};

use archive_adapters::membership_sync::PgMembershipSync;
use archive_core::{
    directory::{DirectoryScope, MAX_DIRECTORY_TARGETS},
    membership::{
        DirectoryEvidenceStamp, DirectoryMembershipSyncStore, MembershipAttempt, MembershipScope,
        MembershipSource, MembershipSyncError, VerifiedWorkspaceDirectoryEvidence,
    },
};
use archive_sources::membership::{
    ChannelPrivacy, MembershipFetchLimits, MembershipHttpTransport, SlackMembershipSource,
};
use async_trait::async_trait;
use chrono::{DateTime, TimeDelta, Utc};
use uuid::Uuid;

use super::CycleReport;

const MAX_PENDING: usize = 4;
const MAX_TURNS: usize = 8;
type Key = (Uuid, Uuid);

/// Internal seam only: existing core/source public APIs remain unchanged.
trait WorkerClock: Send + Sync {
    fn now(&self) -> DateTime<Utc>;
}
struct SystemClock;
impl WorkerClock for SystemClock {
    fn now(&self) -> DateTime<Utc> {
        Utc::now()
    }
}

trait SourceFactory: Send + Sync {
    fn create(
        &self,
        scope: &MembershipScope,
        timeout: Duration,
        transport: Arc<dyn MembershipHttpTransport>,
        evidence: Arc<VerifiedWorkspaceDirectoryEvidence>,
        channel_private: bool,
    ) -> Result<Box<dyn MembershipSource>, MembershipSyncError>;
}
struct LiveSourceFactory;
impl SourceFactory for LiveSourceFactory {
    fn create(
        &self,
        scope: &MembershipScope,
        timeout: Duration,
        transport: Arc<dyn MembershipHttpTransport>,
        evidence: Arc<VerifiedWorkspaceDirectoryEvidence>,
        channel_private: bool,
    ) -> Result<Box<dyn MembershipSource>, MembershipSyncError> {
        Ok(Box::new(
            SlackMembershipSource::with_directory_evidence(
                scope,
                MembershipFetchLimits {
                    timeout,
                    ..MembershipFetchLimits::default()
                },
                transport,
                evidence,
            )?
            .with_channel_privacy(channel_privacy(channel_private)),
        ))
    }
}

/// The accepted channel shape follows the claim's kind, read in the same
/// transaction that admitted the claim. A public claim never accepts the
/// private-group shape, and a private claim accepts only that shape.
fn channel_privacy(channel_private: bool) -> ChannelPrivacy {
    if channel_private {
        ChannelPrivacy::AdmittedPrivateGroup
    } else {
        ChannelPrivacy::PublicChannel
    }
}

#[async_trait]
pub(super) trait WorkerStore: DirectoryMembershipSyncStore {
    /// Returns true ONLY after the adapter verifies a complete newer directory
    /// proof for this exact current claim/scope. No partial work is published.
    async fn discard_obsolete_directory_attempt(
        &self,
        attempt: &MembershipAttempt,
        stamp: &DirectoryEvidenceStamp,
    ) -> Result<bool, MembershipSyncError>;
}
#[async_trait]
impl WorkerStore for PgMembershipSync {
    async fn discard_obsolete_directory_attempt(
        &self,
        attempt: &MembershipAttempt,
        stamp: &DirectoryEvidenceStamp,
    ) -> Result<bool, MembershipSyncError> {
        PgMembershipSync::discard_obsolete_directory_attempt(self, attempt, stamp).await
    }
}

struct Pending {
    attempt: MembershipAttempt,
    evidence: Arc<VerifiedWorkspaceDirectoryEvidence>,
    source: Box<dyn MembershipSource>,
    retry_at: DateTime<Utc>,
    expires_at: DateTime<Utc>,
    last_defer: Option<MembershipSyncError>,
    steps: u32,
}

pub(super) struct DirectoryMembershipWorker {
    targets: Vec<DirectoryScope>,
    transports: BTreeMap<Uuid, Arc<dyn MembershipHttpTransport>>,
    pending: BTreeMap<Key, Pending>,
    candidate_retry: BTreeMap<Key, DateTime<Utc>>,
    retry_candidates: BTreeSet<Key>,
    terminal: BTreeSet<Key>,
    once: bool,
    timeout: Duration,
    cursor: usize,
    favor_retry: bool,
    clock: Arc<dyn WorkerClock>,
    factory: Arc<dyn SourceFactory>,
}

impl DirectoryMembershipWorker {
    pub(super) fn new(
        targets: Vec<DirectoryScope>,
        transports: BTreeMap<Uuid, Arc<dyn MembershipHttpTransport>>,
        timeout: Duration,
        once: bool,
    ) -> Result<Self, MembershipSyncError> {
        Self::with_components(
            targets,
            transports,
            timeout,
            once,
            Arc::new(SystemClock),
            Arc::new(LiveSourceFactory),
        )
    }

    fn with_components(
        targets: Vec<DirectoryScope>,
        transports: BTreeMap<Uuid, Arc<dyn MembershipHttpTransport>>,
        timeout: Duration,
        once: bool,
        clock: Arc<dyn WorkerClock>,
        factory: Arc<dyn SourceFactory>,
    ) -> Result<Self, MembershipSyncError> {
        if targets.is_empty()
            || targets.len() > MAX_DIRECTORY_TARGETS
            || timeout.is_zero()
            || timeout > Duration::from_secs(300)
        {
            return Err(MembershipSyncError::Configuration);
        }
        let mut keys = BTreeSet::new();
        let mut external = BTreeSet::new();
        for target in &targets {
            target
                .validate()
                .map_err(|_| MembershipSyncError::Configuration)?;
            if !keys.insert((target.workspace_id, target.channel_id))
                || !external.insert((target.workspace_id, target.channel_slack_id.clone()))
            {
                return Err(MembershipSyncError::Configuration);
            }
            let binding = transports
                .get(&target.workspace_id)
                .and_then(|t| t.budget_scope())
                .ok_or(MembershipSyncError::Configuration)?;
            if binding.workspace_id() != target.workspace_id || binding.team_id() != target.team_id
            {
                return Err(MembershipSyncError::ScopeRejected);
            }
        }
        Ok(Self {
            targets,
            transports,
            pending: BTreeMap::new(),
            candidate_retry: BTreeMap::new(),
            retry_candidates: BTreeSet::new(),
            terminal: BTreeSet::new(),
            once,
            timeout,
            cursor: 0,
            favor_retry: true,
            clock,
            factory,
        })
    }

    /// Existing ready claims first, nearest deadline then furthest protocol
    /// progress. New admissions advance a separate round-robin cursor. At most
    /// four claims and eight target visits; no target gets two steps in a round.
    pub(super) async fn cycle(&mut self, store: &dyn WorkerStore) -> CycleReport {
        let mut report = CycleReport::default();
        let mut evidence_by_workspace: BTreeMap<
            Uuid,
            Result<Arc<VerifiedWorkspaceDirectoryEvidence>, MembershipSyncError>,
        > = BTreeMap::new();
        let now = self.clock.now();
        let mut ready: Vec<_> = self
            .pending
            .iter()
            .filter(|(_, p)| p.retry_at <= now || p.expires_at <= now)
            .map(|(key, p)| (*key, p.expires_at, Reverse(p.steps)))
            .collect();
        ready.sort_by_key(|(key, expires, steps)| (*expires, *steps, *key));
        let mut visited = BTreeSet::new();
        let mut turns = 0;
        for (key, _, _) in ready {
            if turns == MAX_TURNS {
                break;
            }
            visited.insert(key);
            turns += 1;
            self.step(store, key, &mut report).await;
        }
        // Memory-only scanning is bounded by the fixed list; DB/source work is
        // independently capped at eight visits even for 140 blocked/deferred rows.
        let mut scanned = 0;
        while turns < MAX_TURNS && self.pending.len() < MAX_PENDING {
            let retry = self
                .retry_candidates
                .iter()
                .filter(|key| !visited.contains(*key) && self.eligible(**key))
                .min_by_key(|key| (self.candidate_retry.get(*key).copied(), **key))
                .copied();
            let mut target = if self.favor_retry {
                retry.map(|key| self.target(key).clone())
            } else {
                None
            };
            while target.is_none() && scanned < self.targets.len() {
                let next = self.targets[self.cursor].clone();
                self.cursor = (self.cursor + 1) % self.targets.len();
                scanned += 1;
                let key = (next.workspace_id, next.channel_id);
                if !visited.contains(&key) && self.eligible(key) {
                    target = Some(next);
                }
            }
            let Some(target) = target.or_else(|| retry.map(|key| self.target(key).clone())) else {
                break;
            };
            self.favor_retry = !self.favor_retry;
            let key = (target.workspace_id, target.channel_id);
            visited.insert(key);
            turns += 1;
            self.admit(store, target, &mut evidence_by_workspace, &mut report)
                .await;
            if self.pending.contains_key(&key) {
                self.step(store, key, &mut report).await;
            }
        }
        for pending in self.pending.values() {
            deadline(&mut report, pending.retry_at.min(pending.expires_at));
        }
        for (key, at) in &self.candidate_retry {
            if !self.terminal.contains(key) {
                deadline(&mut report, *at);
            }
        }
        // Continue bounded admission scans promptly instead of sleeping 30s
        // between chunks of a once wave whose remaining targets are ready.
        if self.pending.len() < MAX_PENDING
            && self.targets.iter().any(|target| {
                let key = (target.workspace_id, target.channel_id);
                !self.pending.contains_key(&key)
                    && !self.terminal.contains(&key)
                    && self
                        .candidate_retry
                        .get(&key)
                        .is_none_or(|at| *at <= self.clock.now())
            })
        {
            deadline(&mut report, self.clock.now());
        }
        report
    }

    fn target(&self, key: Key) -> &DirectoryScope {
        self.targets
            .iter()
            .find(|t| (t.workspace_id, t.channel_id) == key)
            .expect("fixed membership target")
    }
    fn eligible(&self, key: Key) -> bool {
        !self.pending.contains_key(&key)
            && !self.terminal.contains(&key)
            && self
                .candidate_retry
                .get(&key)
                .is_none_or(|at| *at <= self.clock.now())
    }

    async fn admit(
        &mut self,
        store: &dyn WorkerStore,
        target: DirectoryScope,
        evidence_cache: &mut BTreeMap<
            Uuid,
            Result<Arc<VerifiedWorkspaceDirectoryEvidence>, MembershipSyncError>,
        >,
        report: &mut CycleReport,
    ) {
        let key = (target.workspace_id, target.channel_id);
        self.candidate_retry.remove(&key);
        let scope = match store.load_directory_scope(&target).await {
            Ok(Some(scope)) => scope,
            Ok(None) => {
                self.finish_candidate(
                    key,
                    MembershipSyncError::Deferred {
                        retry_at: self.clock.now() + TimeDelta::seconds(30),
                    },
                    report,
                );
                return;
            }
            Err(error) => {
                self.finish_candidate(key, error, report);
                return;
            }
        };
        if let std::collections::btree_map::Entry::Vacant(vacant) =
            evidence_cache.entry(target.workspace_id)
        {
            let loaded = store
                .load_workspace_directory_evidence(&target.workspace_scope())
                .await
                .map(Arc::new);
            vacant.insert(loaded);
        }
        let evidence = match evidence_cache.get(&target.workspace_id).cloned() {
            Some(Ok(evidence)) => evidence,
            Some(Err(error)) => {
                self.finish_candidate(key, error, report);
                return;
            }
            None => {
                self.finish_candidate(key, MembershipSyncError::Unavailable, report);
                return;
            }
        };
        let Some(transport) = self.transports.get(&target.workspace_id).cloned() else {
            self.finish_candidate(key, MembershipSyncError::Configuration, report);
            return;
        };
        // The claim comes first: its channel_private flag (read in the admitting
        // transaction) selects the only channel shape the source may accept.
        let attempt = match store.begin(&scope).await {
            Ok(attempt) => attempt,
            Err(error) => {
                self.finish_candidate(key, error, report);
                return;
            }
        };
        let Some(expires_at) = attempt
            .observed_at
            .checked_add_signed(TimeDelta::seconds(self.timeout.as_secs() as i64))
        else {
            let recorded = store
                .record_directory_failure(&attempt, MembershipSyncError::Unavailable)
                .await;
            self.finish_candidate(
                key,
                recorded.err().unwrap_or(MembershipSyncError::Unavailable),
                report,
            );
            return;
        };
        let source = match self.factory.create(
            &scope,
            self.timeout,
            transport,
            evidence.clone(),
            attempt.channel_private,
        ) {
            Ok(source) => source,
            Err(error) => {
                let recorded = store.record_directory_failure(&attempt, error).await;
                self.finish_candidate(key, recorded.err().unwrap_or(error), report);
                return;
            }
        };
        self.pending.insert(
            key,
            Pending {
                attempt,
                evidence,
                source,
                retry_at: self.clock.now(),
                expires_at,
                last_defer: None,
                steps: 0,
            },
        );
        self.retry_candidates.remove(&key);
    }

    async fn step(&mut self, store: &dyn WorkerStore, key: Key, report: &mut CycleReport) {
        let Some(mut pending) = self.pending.remove(&key) else {
            return;
        };
        if self.clock.now() >= pending.expires_at {
            let error = pending
                .last_defer
                .unwrap_or(MembershipSyncError::Unavailable);
            let before = report.failed;
            self.fail_pending(store, key, pending, error, report).await;
            if report.failed == before {
                report.failed += 1;
            } // acquisition expired, not a successful/deferred completion
            return;
        }
        // Recheck exact current target/scope as well as the immutable directory
        // stamp BEFORE every further request. A refresh never rebases partials.
        let target = self
            .targets
            .iter()
            .find(|t| (t.workspace_id, t.channel_id) == key)
            .expect("fixed membership target");
        let scope = store.load_directory_scope(target).await;
        let check = match scope {
            Ok(Some(scope))
                if scope.fingerprint().ok() == pending.attempt.scope.fingerprint().ok() =>
            {
                store
                    .validate_directory_attempt(&pending.attempt, pending.evidence.stamp())
                    .await
            }
            Ok(_) => Err(MembershipSyncError::StaleAttempt),
            Err(error) => Err(error),
        };
        if let Err(error) = check {
            self.fail_pending(store, key, pending, error, report).await;
            return;
        }
        match pending.source.acquire(&pending.attempt).await {
            Ok(snapshot) => {
                // Wall-clock bound is not renewed at each page/provider step.
                if self.clock.now() >= pending.expires_at {
                    self.fail_pending(
                        store,
                        key,
                        pending,
                        MembershipSyncError::Unavailable,
                        report,
                    )
                    .await;
                    return;
                }
                match store.commit(&pending.attempt, &snapshot).await {
                    Ok(summary) => {
                        report.completed += 1;
                        report.active += summary.active;
                        report.inactive += summary.inactive;
                        report.pages += summary.pages;
                        self.terminal_candidate(key);
                    }
                    Err(error) => self.fail_pending(store, key, pending, error, report).await,
                }
            }
            Err(error @ MembershipSyncError::Deferred { retry_at }) => {
                if retry_at >= pending.expires_at {
                    let before = report.failed;
                    self.fail_pending(store, key, pending, error, report).await;
                    if report.failed == before {
                        report.failed += 1;
                    }
                    return;
                }
                pending.retry_at = retry_at;
                if retry_at > self.clock.now() {
                    pending.last_defer = Some(error);
                } else {
                    pending.steps = pending.steps.saturating_add(1);
                }
                report.deferred += 1;
                self.pending.insert(key, pending);
            }
            Err(
                error @ MembershipSyncError::RateLimited {
                    retry_after_seconds,
                },
            ) => {
                if let Some(at) = self
                    .clock
                    .now()
                    .checked_add_signed(TimeDelta::seconds(i64::from(retry_after_seconds)))
                {
                    if at >= pending.expires_at {
                        // This claim cannot finish within its original bound.
                        // Persist the provider wait, drop partials and free the
                        // small admission pool instead of holding it for 240s.
                        let before = report.failed;
                        self.fail_pending(store, key, pending, error, report).await;
                        if report.failed == before {
                            report.failed += 1;
                        }
                        return;
                    }
                    pending.retry_at = at;
                    pending.last_defer = Some(error);
                    report.deferred += 1;
                    self.pending.insert(key, pending);
                } else {
                    self.fail_pending(
                        store,
                        key,
                        pending,
                        MembershipSyncError::Unavailable,
                        report,
                    )
                    .await;
                }
            }
            Err(error) => self.fail_pending(store, key, pending, error, report).await,
        }
    }

    async fn fail_pending(
        &mut self,
        store: &dyn WorkerStore,
        key: Key,
        pending: Pending,
        error: MembershipSyncError,
        report: &mut CycleReport,
    ) {
        // Alternate due failed claims with new round-robin candidates. A normal
        // refresh must not postpone an unfinished target behind a whole renewal
        // pass of channels that have already completed.
        if !self.once {
            self.retry_candidates.insert(key);
        }
        if error == MembershipSyncError::StaleAttempt {
            match store
                .discard_obsolete_directory_attempt(&pending.attempt, pending.evidence.stamp())
                .await
            {
                Ok(true) => {
                    self.finish_candidate(
                        key,
                        MembershipSyncError::Deferred {
                            retry_at: self.clock.now() + TimeDelta::seconds(1),
                        },
                        report,
                    );
                    return;
                }
                Ok(false) => {}
                Err(failure) => {
                    // A replaced claim cannot touch the new run. Other errors
                    // remain visible; no successful retry persistence is claimed.
                    self.finish_candidate(key, failure, report);
                    return;
                }
            }
        }
        let recorded = store
            .record_directory_failure(&pending.attempt, error)
            .await;
        self.finish_candidate(key, recorded.err().unwrap_or(error), report);
    }

    fn terminal_candidate(&mut self, key: Key) {
        if self.once {
            self.terminal.insert(key);
        }
    }
    fn finish_candidate(&mut self, key: Key, error: MembershipSyncError, report: &mut CycleReport) {
        let now = self.clock.now();
        let retry = match error {
            MembershipSyncError::Deferred { retry_at } => retry_at,
            MembershipSyncError::RateLimited {
                retry_after_seconds,
            } => now
                .checked_add_signed(TimeDelta::seconds(i64::from(retry_after_seconds)))
                .unwrap_or(now + TimeDelta::seconds(30)),
            MembershipSyncError::Blocked => now + TimeDelta::seconds(30),
            _ => now + TimeDelta::seconds(5),
        };
        self.candidate_retry.insert(key, retry);
        self.terminal_candidate(key);
        classify(report, error, now);
    }

    pub(super) fn wave_finished(&self) -> bool {
        self.once && self.terminal.len() == self.targets.len() && self.pending.is_empty()
    }
    #[cfg(test)]
    fn has_pending(&self) -> bool {
        !self.pending.is_empty()
    }
}

fn deadline(report: &mut CycleReport, value: DateTime<Utc>) {
    report.next_retry = Some(report.next_retry.map_or(value, |old| old.min(value)));
}

fn classify(report: &mut CycleReport, error: MembershipSyncError, now: DateTime<Utc>) {
    match error {
        MembershipSyncError::Deferred { retry_at } => {
            report.deferred += 1;
            deadline(report, retry_at);
        }
        MembershipSyncError::RateLimited {
            retry_after_seconds,
        } => {
            report.deferred += 1;
            if let Some(at) =
                now.checked_add_signed(TimeDelta::seconds(i64::from(retry_after_seconds)))
            {
                deadline(report, at);
            }
        }
        MembershipSyncError::Blocked => report.blocked += 1,
        // No proof/no current claim can be repaired by a fresh complete snapshot;
        // do not turn a freshness/conflict wait into a permanent channel block.
        MembershipSyncError::StaleAttempt => report.failed += 1,
        _ => report.failed += 1,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use archive_core::{
        directory::{DirectoryAccountKind, WorkspaceDirectoryScope},
        membership::{
            CompleteMembershipSnapshot, DirectoryAccountEvidenceRow, DirectoryEvidenceStamp,
            MembershipScope, MembershipSyncStore, MembershipSyncSummary, MembershipViewer,
        },
        slack_budget::SlackBudgetScope,
    };
    use archive_sources::membership::{MembershipHttpResponse, MembershipRequest};
    use async_trait::async_trait;
    use serde_json::json;
    use std::sync::{
        Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    };

    struct Store {
        evidence: VerifiedWorkspaceDirectoryEvidence,
        targets: Vec<DirectoryScope>,
        claims: Mutex<Vec<MembershipAttempt>>,
        completed: Mutex<BTreeSet<Uuid>>,
        failures: Mutex<Vec<(Uuid, MembershipSyncError)>>,
        /// Channel ids whose claims carry `channel_private = true`.
        private_claims: Mutex<BTreeSet<Uuid>>,
        removed: AtomicBool,
        changed: AtomicBool,
        proof_loads: AtomicUsize,
    }

    impl Store {
        fn new() -> Self {
            let now = Utc::now();
            let observed_at = now - TimeDelta::seconds(1);
            let fresh_until = now + TimeDelta::seconds(900);
            let revision = Uuid::from_u128(9);
            let workspace_id = Uuid::from_u128(1);
            let rows = vec![DirectoryAccountEvidenceRow {
                slack_user_id: "UPERSON".into(),
                source_team_id: "TTEST".into(),
                identity_link_id: Some(Uuid::from_u128(3)),
                principal_id: Some(Uuid::from_u128(4)),
                eligible: true,
                kind: DirectoryAccountKind::Personal,
                revision,
                observed_at,
                fresh_until,
            }];
            let digest = VerifiedWorkspaceDirectoryEvidence::digest_accounts(
                workspace_id,
                "TTEST",
                revision,
                observed_at,
                fresh_until,
                &rows,
            )
            .unwrap();
            let evidence = VerifiedWorkspaceDirectoryEvidence::from_verified_database_snapshot(
                workspace_id,
                "TTEST".into(),
                revision,
                observed_at,
                fresh_until,
                rows,
                digest,
                now,
            )
            .unwrap();
            let targets = (0..2)
                .map(|index| DirectoryScope {
                    workspace_id,
                    team_id: "TTEST".into(),
                    channel_id: Uuid::from_u128(100 + index),
                    channel_slack_id: format!("CTARGET{index}"),
                })
                .collect();
            Self {
                evidence,
                targets,
                claims: Mutex::new(Vec::new()),
                completed: Mutex::new(BTreeSet::new()),
                failures: Mutex::new(Vec::new()),
                private_claims: Mutex::new(BTreeSet::new()),
                removed: AtomicBool::new(false),
                changed: AtomicBool::new(false),
                proof_loads: AtomicUsize::new(0),
            }
        }
    }

    #[async_trait]
    impl MembershipSyncStore for Store {
        async fn begin(
            &self,
            scope: &MembershipScope,
        ) -> Result<MembershipAttempt, MembershipSyncError> {
            if self.completed.lock().unwrap().contains(&scope.channel_id) {
                return Err(MembershipSyncError::Deferred {
                    retry_at: Utc::now() + TimeDelta::seconds(120),
                });
            }
            let now = Utc::now();
            let attempt = MembershipAttempt {
                scope: scope.clone(),
                revision: Uuid::new_v4(),
                run_id: Uuid::new_v4(),
                fence: 1,
                observed_at: now,
                fresh_until: now + TimeDelta::seconds(600),
                channel_private: self
                    .private_claims
                    .lock()
                    .unwrap()
                    .contains(&scope.channel_id),
            };
            self.claims.lock().unwrap().push(attempt.clone());
            Ok(attempt)
        }
        async fn commit(
            &self,
            attempt: &MembershipAttempt,
            snapshot: &CompleteMembershipSnapshot,
        ) -> Result<MembershipSyncSummary, MembershipSyncError> {
            self.validate_directory_attempt(attempt, snapshot.directory_evidence().unwrap())
                .await?;
            assert!(snapshot.matches_attempt(attempt));
            self.completed
                .lock()
                .unwrap()
                .insert(attempt.scope.channel_id);
            Ok(MembershipSyncSummary {
                active: snapshot.active_users().len() as u32,
                inactive: 0,
                pages: snapshot.pages(),
            })
        }
        async fn record_failure(
            &self,
            _: &MembershipAttempt,
            _: MembershipSyncError,
        ) -> Result<(), MembershipSyncError> {
            panic!("verified worker must use its explicit directory failure path")
        }
    }
    #[async_trait]
    impl DirectoryMembershipSyncStore for Store {
        async fn load_directory_scope(
            &self,
            target: &DirectoryScope,
        ) -> Result<Option<MembershipScope>, MembershipSyncError> {
            if self.removed.load(Ordering::SeqCst)
                && target.channel_id == self.targets[0].channel_id
            {
                return Ok(None);
            }
            Ok(Some(MembershipScope {
                workspace_id: target.workspace_id,
                slack_team_id: target.team_id.clone(),
                channel_id: target.channel_id,
                slack_channel_id: target.channel_slack_id.clone(),
                viewers: vec![MembershipViewer {
                    principal_id: Uuid::from_u128(4),
                    identity_link_id: Uuid::from_u128(3),
                    slack_user_id: "UPERSON".into(),
                }],
            }))
        }
        async fn load_workspace_directory_evidence(
            &self,
            _: &WorkspaceDirectoryScope,
        ) -> Result<VerifiedWorkspaceDirectoryEvidence, MembershipSyncError> {
            self.proof_loads.fetch_add(1, Ordering::SeqCst);
            Ok(self.evidence.clone())
        }
        async fn validate_directory_attempt(
            &self,
            attempt: &MembershipAttempt,
            stamp: &DirectoryEvidenceStamp,
        ) -> Result<(), MembershipSyncError> {
            if self.changed.load(Ordering::SeqCst)
                || stamp != self.evidence.stamp()
                || (self.removed.load(Ordering::SeqCst)
                    && attempt.scope.channel_id == self.targets[0].channel_id)
            {
                return Err(MembershipSyncError::StaleAttempt);
            }
            self.evidence.validate_scope(&attempt.scope, Utc::now())
        }
        async fn record_directory_failure(
            &self,
            attempt: &MembershipAttempt,
            error: MembershipSyncError,
        ) -> Result<(), MembershipSyncError> {
            self.failures
                .lock()
                .unwrap()
                .push((attempt.scope.channel_id, error));
            Ok(())
        }
    }

    #[async_trait]
    impl WorkerStore for Store {
        async fn discard_obsolete_directory_attempt(
            &self,
            _: &MembershipAttempt,
            _: &DirectoryEvidenceStamp,
        ) -> Result<bool, MembershipSyncError> {
            Ok(false)
        }
    }

    struct Transport {
        binding: SlackBudgetScope,
        requests: Mutex<Vec<MembershipRequest>>,
    }
    #[async_trait]
    impl MembershipHttpTransport for Transport {
        fn budget_scope(&self) -> Option<&SlackBudgetScope> {
            Some(&self.binding)
        }
        async fn execute(
            &self,
            request: MembershipRequest,
        ) -> Result<MembershipHttpResponse, MembershipSyncError> {
            self.requests.lock().unwrap().push(request.clone());
            let response = match request {
                MembershipRequest::AuthTest => {
                    json!({"ok":true,"team_id":"TTEST","bot_id":"BCOLLECTOR","user_id":"UBOT"})
                }
                MembershipRequest::ConversationInfo { channel_id } if channel_id == "CTARGET0" => {
                    return Err(MembershipSyncError::RateLimited {
                        retry_after_seconds: 60,
                    });
                }
                MembershipRequest::ConversationInfo { channel_id } => {
                    json!({"ok":true,"channel":{"id":channel_id,
                    "context_team_id":"TTEST","is_channel":true,"is_group":false,"is_im":false,"is_mpim":false,
                    "is_private":false,"is_shared":false,"is_ext_shared":false,"is_org_shared":false,"is_archived":false,"is_member":true}})
                }
                MembershipRequest::ConversationMembers { cursor: None, .. } => {
                    json!({"ok":true,"members":["UPERSON","UBOT"],"response_metadata":{"next_cursor":""}})
                }
                MembershipRequest::ConversationMembers {
                    cursor: Some(_), ..
                } => panic!("unexpected synthetic second page"),
                MembershipRequest::UserInfo { .. } => panic!("verified batch repeated users.info"),
            };
            MembershipHttpResponse::new(200, None, serde_json::to_vec(&response).unwrap())
        }
    }

    fn worker(store: &Store) -> (DirectoryMembershipWorker, Arc<Transport>) {
        let transport = Arc::new(Transport {
            binding: SlackBudgetScope::new(Uuid::from_u128(1), "TTEST".into()).unwrap(),
            requests: Mutex::new(Vec::new()),
        });
        let transports: BTreeMap<_, Arc<dyn MembershipHttpTransport>> = [(
            Uuid::from_u128(1),
            transport.clone() as Arc<dyn MembershipHttpTransport>,
        )]
        .into();
        (
            DirectoryMembershipWorker::new(
                store.targets.clone(),
                transports,
                Duration::from_secs(240),
                false,
            )
            .unwrap(),
            transport,
        )
    }

    /// Synthetic Slack responses. `private` selects the admitted private-group
    /// shape (is_group, is_private, not is_channel) for conversations.info.
    struct ShapeTransport {
        binding: SlackBudgetScope,
        private: bool,
        requests: Mutex<Vec<MembershipRequest>>,
    }
    #[async_trait]
    impl MembershipHttpTransport for ShapeTransport {
        fn budget_scope(&self) -> Option<&SlackBudgetScope> {
            Some(&self.binding)
        }
        async fn execute(
            &self,
            request: MembershipRequest,
        ) -> Result<MembershipHttpResponse, MembershipSyncError> {
            self.requests.lock().unwrap().push(request.clone());
            let is_private = self.private;
            let response = match request {
                MembershipRequest::AuthTest => {
                    json!({"ok":true,"team_id":"TTEST","bot_id":"BCOLLECTOR","user_id":"UBOT"})
                }
                MembershipRequest::ConversationInfo { channel_id } => json!({"ok":true,"channel":{
                    "id":channel_id,"context_team_id":"TTEST",
                    "is_channel":!is_private,"is_group":is_private,"is_private":is_private,
                    "is_im":false,"is_mpim":false,"is_shared":false,"is_ext_shared":false,
                    "is_org_shared":false,"is_archived":false,"is_member":true}}),
                MembershipRequest::ConversationMembers { cursor: None, .. } => {
                    json!({"ok":true,"members":["UPERSON","UBOT"],"response_metadata":{"next_cursor":""}})
                }
                _ => panic!("unexpected synthetic request"),
            };
            MembershipHttpResponse::new(200, None, serde_json::to_vec(&response).unwrap())
        }
    }

    /// Records the claim flag each source is built for, then builds the live source.
    struct RecordingFactory {
        seen: Mutex<Vec<(Uuid, bool)>>,
    }
    impl SourceFactory for RecordingFactory {
        fn create(
            &self,
            scope: &MembershipScope,
            timeout: Duration,
            transport: Arc<dyn MembershipHttpTransport>,
            evidence: Arc<VerifiedWorkspaceDirectoryEvidence>,
            channel_private: bool,
        ) -> Result<Box<dyn MembershipSource>, MembershipSyncError> {
            self.seen
                .lock()
                .unwrap()
                .push((scope.channel_id, channel_private));
            LiveSourceFactory.create(scope, timeout, transport, evidence, channel_private)
        }
    }

    /// A source that cannot be built after its claim was taken.
    struct RefusingFactory;
    impl SourceFactory for RefusingFactory {
        fn create(
            &self,
            _: &MembershipScope,
            _: Duration,
            _: Arc<dyn MembershipHttpTransport>,
            _: Arc<VerifiedWorkspaceDirectoryEvidence>,
            _: bool,
        ) -> Result<Box<dyn MembershipSource>, MembershipSyncError> {
            Err(MembershipSyncError::ScopeRejected)
        }
    }

    fn shape_transports(
        private: bool,
    ) -> (
        Arc<ShapeTransport>,
        BTreeMap<Uuid, Arc<dyn MembershipHttpTransport>>,
    ) {
        let transport = Arc::new(ShapeTransport {
            binding: SlackBudgetScope::new(Uuid::from_u128(1), "TTEST".into()).unwrap(),
            private,
            requests: Mutex::new(Vec::new()),
        });
        let transports = [(
            Uuid::from_u128(1),
            transport.clone() as Arc<dyn MembershipHttpTransport>,
        )]
        .into();
        (transport, transports)
    }

    #[tokio::test]
    async fn live_source_accepts_the_private_shape_only_for_a_private_claim() {
        let store = Store::new();
        let scope = store
            .load_directory_scope(&store.targets[0])
            .await
            .unwrap()
            .unwrap();
        let evidence = Arc::new(store.evidence.clone());
        // (claim is private, Slack reports a private group). Only matching kinds
        // are accepted; a mismatch in either direction is refused before members.
        for (channel_private, slack_private) in
            [(true, true), (true, false), (false, true), (false, false)]
        {
            let transport = Arc::new(ShapeTransport {
                binding: SlackBudgetScope::new(Uuid::from_u128(1), "TTEST".into()).unwrap(),
                private: slack_private,
                requests: Mutex::new(Vec::new()),
            });
            let source = LiveSourceFactory
                .create(
                    &scope,
                    Duration::from_secs(240),
                    transport.clone(),
                    evidence.clone(),
                    channel_private,
                )
                .unwrap();
            let now = Utc::now();
            let attempt = MembershipAttempt {
                scope: scope.clone(),
                revision: Uuid::from_u128(9),
                run_id: Uuid::from_u128(10),
                fence: 1,
                observed_at: now,
                fresh_until: now + TimeDelta::seconds(600),
                channel_private,
            };
            // auth.test, then the conversations.info shape decision, then members.
            assert!(matches!(
                source.acquire(&attempt).await,
                Err(MembershipSyncError::Deferred { .. })
            ));
            let shape = source.acquire(&attempt).await;
            let members_requested = |requests: &Mutex<Vec<MembershipRequest>>| {
                requests
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|r| matches!(r, MembershipRequest::ConversationMembers { .. }))
            };
            if channel_private == slack_private {
                assert!(
                    matches!(shape, Err(MembershipSyncError::Deferred { .. })),
                    "claim {channel_private} slack {slack_private}"
                );
                assert!(matches!(
                    source.acquire(&attempt).await,
                    Err(MembershipSyncError::Deferred { .. })
                ));
                assert!(members_requested(&transport.requests));
            } else {
                assert!(
                    matches!(shape, Err(MembershipSyncError::Blocked)),
                    "claim {channel_private} slack {slack_private}"
                );
                assert!(!members_requested(&transport.requests));
            }
        }
    }

    #[tokio::test]
    async fn the_factory_receives_the_flag_of_the_claim_it_serves() {
        let store = Store::new();
        store
            .private_claims
            .lock()
            .unwrap()
            .insert(store.targets[0].channel_id);
        let factory = Arc::new(RecordingFactory {
            seen: Mutex::new(Vec::new()),
        });
        // Only the factory arguments are asserted, so the transport shape is unused.
        let (_transport, transports) = shape_transports(false);
        let mut worker = DirectoryMembershipWorker::with_components(
            store.targets.clone(),
            transports,
            Duration::from_secs(240),
            false,
            Arc::new(SystemClock),
            factory.clone(),
        )
        .unwrap();
        worker.cycle(&store).await;
        let seen = factory.seen.lock().unwrap().clone();
        assert!(
            seen.contains(&(store.targets[0].channel_id, true)),
            "{seen:?}"
        );
        assert!(
            seen.contains(&(store.targets[1].channel_id, false)),
            "{seen:?}"
        );
    }

    #[tokio::test]
    async fn a_source_refused_after_its_claim_is_recorded_against_that_claim() {
        let store = Store::new();
        let (_transport, transports) = shape_transports(false);
        let mut worker = DirectoryMembershipWorker::with_components(
            store.targets.clone(),
            transports,
            Duration::from_secs(240),
            false,
            Arc::new(SystemClock),
            Arc::new(RefusingFactory),
        )
        .unwrap();
        worker.cycle(&store).await;
        let claims = store.claims.lock().unwrap().len();
        let failures = store.failures.lock().unwrap().clone();
        assert!(claims > 0);
        assert_eq!(failures.len(), claims);
        assert!(
            failures
                .iter()
                .all(|(_, error)| *error == MembershipSyncError::ScopeRejected)
        );
        assert!(worker.pending.is_empty());
    }

    #[tokio::test]
    async fn a_deferred_target_yields_to_next_channel_without_consuming_or_restarting_its_claim() {
        let store = Store::new();
        let (mut worker, transport) = worker(&store);
        assert_eq!(worker.cycle(&store).await.deferred, 2); // auth once each
        assert_eq!(store.proof_loads.load(Ordering::SeqCst), 1); // shared full workspace proof
        assert_eq!(worker.cycle(&store).await.deferred, 2); // second progresses, first budget defer
        worker.cycle(&store).await;
        let report = worker.cycle(&store).await;
        assert_eq!(report.completed, 1);
        assert_eq!(report.active, 1);
        assert_eq!(store.claims.lock().unwrap().len(), 2);
        assert!(store.failures.lock().unwrap().is_empty());
        assert_eq!(worker.pending.len(), 1);
        let requests = transport.requests.lock().unwrap();
        assert_eq!(requests.iter().filter(|r| matches!(r,MembershipRequest::ConversationInfo { channel_id } if channel_id=="CTARGET0")).count(),1);
        assert_eq!(
            requests
                .iter()
                .filter(|r| matches!(r, MembershipRequest::ConversationMembers { .. }))
                .count(),
            1
        );
        assert!(
            !requests
                .iter()
                .any(|r| matches!(r, MembershipRequest::UserInfo { .. }))
        );
    }

    #[tokio::test]
    async fn removed_binding_and_changed_directory_revision_discard_partial_work_before_more_http()
    {
        let store = Store::new();
        let (mut worker, transport) = worker(&store);
        worker.cycle(&store).await;
        store.removed.store(true, Ordering::SeqCst);
        store.changed.store(true, Ordering::SeqCst);
        let before = transport.requests.lock().unwrap().len();
        let report = worker.cycle(&store).await;
        assert_eq!(report.completed, 0);
        assert_eq!(transport.requests.lock().unwrap().len(), before);
        assert!(!worker.has_pending());
        assert_eq!(store.failures.lock().unwrap().len(), 2);
    }

    /// One injected UTC clock drives claims, leases, directory revisions,
    /// protocol deadlines, budget slots and the coordinator. These tests model
    /// provider steps (not Slack quotas); the two tests above exercise the real
    /// directory-backed source/parser without network.
    mod paced {
        use super::*;
        use archive_core::slack_budget::{
            BudgetDecision, SlackBudgetError, SlackMethod, SlackMethodPolicy, SlackRequestBudget,
        };
        use std::sync::atomic::AtomicU64;

        struct Clock {
            base: DateTime<Utc>,
            millis: AtomicU64,
        }
        impl Clock {
            fn new() -> Arc<Self> {
                // Proof constructors additionally consult system UTC. Keep all
                // synthetic observations <= system UTC during the <900s cases;
                // the injected timeline itself still has the production 900s TTL.
                Arc::new(Self {
                    base: Utc::now() - TimeDelta::seconds(600),
                    millis: AtomicU64::new(0),
                })
            }
            fn advance(&self, wait: Duration) {
                self.millis
                    .fetch_add(wait.as_millis() as u64, Ordering::SeqCst);
            }
            fn elapsed(&self) -> u64 {
                self.millis.load(Ordering::SeqCst)
            }
        }
        impl WorkerClock for Clock {
            fn now(&self) -> DateTime<Utc> {
                self.base + TimeDelta::milliseconds(self.elapsed() as i64)
            }
        }

        struct Budget {
            clock: Arc<Clock>,
            scope: SlackBudgetScope,
            slots: Mutex<BTreeMap<SlackMethod, DateTime<Utc>>>,
            grants: Mutex<Vec<(SlackMethod, DateTime<Utc>)>>,
        }
        #[async_trait]
        impl SlackRequestBudget for Budget {
            fn scope(&self) -> &SlackBudgetScope {
                &self.scope
            }
            async fn reserve(
                &self,
                method: SlackMethod,
                minimum_interval_ms: u64,
            ) -> Result<BudgetDecision, SlackBudgetError> {
                let now = self.clock.now();
                let mut slots = self.slots.lock().unwrap();
                if let Some(next) = slots.get(&method)
                    && *next > now
                {
                    return Ok(BudgetDecision::Deferred {
                        retry_after: (*next - now).to_std().unwrap(),
                    });
                }
                slots.insert(
                    method,
                    now + TimeDelta::milliseconds(minimum_interval_ms as i64),
                );
                self.grants.lock().unwrap().push((method, now));
                Ok(BudgetDecision::Granted)
            }
            async fn defer(
                &self,
                method: SlackMethod,
                wait: Duration,
            ) -> Result<(), SlackBudgetError> {
                let next = self.clock.now() + TimeDelta::from_std(wait).unwrap();
                let mut slots = self.slots.lock().unwrap();
                slots
                    .entry(method)
                    .and_modify(|old| *old = (*old).max(next))
                    .or_insert(next);
                Ok(())
            }
            async fn block(&self, _: SlackMethod) -> Result<(), SlackBudgetError> {
                panic!("unexpected model budget block")
            }
        }

        #[derive(Clone)]
        struct Row {
            claim: Option<MembershipAttempt>,
            next: DateTime<Utc>,
            fence: i64,
            failures: u32,
            completions: u32,
        }
        /// Seconds. Defaults model the old trial windows; `production()` models
        /// membership 48h/72h under directory 6h/96h.
        #[derive(Clone, Copy)]
        struct Policy {
            interval: i64,
            freshness: i64,
            directory_interval: i64,
            directory_freshness: i64,
        }
        impl Policy {
            const TRIAL: Self = Self {
                interval: 120,
                freshness: 600,
                directory_interval: 300,
                directory_freshness: 900,
            };
            const PRODUCTION: Self = Self {
                interval: 172_800,
                freshness: 259_200,
                directory_interval: 21_600,
                directory_freshness: 345_600,
            };
        }
        struct ModelStore {
            clock: Arc<Clock>,
            targets: Vec<DirectoryScope>,
            refresh: bool,
            policy: Policy,
            rows: Mutex<BTreeMap<Uuid, Row>>,
            begins: Mutex<Vec<(Uuid, DateTime<Utc>)>>,
            completed: Mutex<BTreeSet<Uuid>>,
            discarded: Mutex<Vec<Uuid>>,
            failures: Mutex<Vec<Uuid>>,
            loads: AtomicUsize,
            max_active: AtomicUsize,
        }
        impl ModelStore {
            fn new(clock: Arc<Clock>, count: usize, refresh: bool, policy: Policy) -> Self {
                let targets = (0..count)
                    .map(|index| DirectoryScope {
                        workspace_id: Uuid::from_u128(1),
                        team_id: "TTEST".into(),
                        channel_id: Uuid::from_u128(100 + index as u128),
                        channel_slack_id: format!("CTARGET{index}"),
                    })
                    .collect();
                Self {
                    clock,
                    targets,
                    refresh,
                    policy,
                    rows: Mutex::new(BTreeMap::new()),
                    begins: Mutex::new(Vec::new()),
                    completed: Mutex::new(BTreeSet::new()),
                    discarded: Mutex::new(Vec::new()),
                    failures: Mutex::new(Vec::new()),
                    loads: AtomicUsize::new(0),
                    max_active: AtomicUsize::new(0),
                }
            }
            fn evidence(&self) -> VerifiedWorkspaceDirectoryEvidence {
                let step = self.policy.directory_interval;
                let period = if self.refresh {
                    self.clock.elapsed() / (step as u64 * 1000)
                } else {
                    0
                };
                let observed = self.clock.base + TimeDelta::seconds(period as i64 * step);
                let fresh = observed + TimeDelta::seconds(self.policy.directory_freshness);
                let revision = Uuid::from_u128(900 + period as u128);
                let rows = vec![DirectoryAccountEvidenceRow {
                    slack_user_id: "UPERSON".into(),
                    source_team_id: "TTEST".into(),
                    identity_link_id: Some(Uuid::from_u128(3)),
                    principal_id: Some(Uuid::from_u128(4)),
                    eligible: true,
                    kind: DirectoryAccountKind::Personal,
                    revision,
                    observed_at: observed,
                    fresh_until: fresh,
                }];
                let digest = VerifiedWorkspaceDirectoryEvidence::digest_accounts(
                    Uuid::from_u128(1),
                    "TTEST",
                    revision,
                    observed,
                    fresh,
                    &rows,
                )
                .unwrap();
                VerifiedWorkspaceDirectoryEvidence::from_verified_database_snapshot(
                    Uuid::from_u128(1),
                    "TTEST".into(),
                    revision,
                    observed,
                    fresh,
                    rows,
                    digest,
                    self.clock.now(),
                )
                .unwrap()
            }
            fn valid_claim(&self, attempt: &MembershipAttempt) -> Result<(), MembershipSyncError> {
                let now = self.clock.now();
                let rows = self.rows.lock().unwrap();
                let current = rows
                    .get(&attempt.scope.channel_id)
                    .and_then(|r| r.claim.as_ref())
                    .ok_or(MembershipSyncError::StaleAttempt)?;
                if current.run_id != attempt.run_id
                    || current.fence != attempt.fence
                    || current.observed_at != attempt.observed_at
                    || current.scope.fingerprint()? != attempt.scope.fingerprint()?
                    || now < attempt.observed_at
                    || now >= attempt.observed_at + TimeDelta::seconds(300)
                    || now >= attempt.fresh_until
                {
                    return Err(MembershipSyncError::StaleAttempt);
                }
                Ok(())
            }
        }
        #[async_trait]
        impl MembershipSyncStore for ModelStore {
            async fn begin(
                &self,
                scope: &MembershipScope,
            ) -> Result<MembershipAttempt, MembershipSyncError> {
                let now = self.clock.now();
                let mut rows = self.rows.lock().unwrap();
                let row = rows.entry(scope.channel_id).or_insert(Row {
                    claim: None,
                    next: now,
                    fence: 0,
                    failures: 0,
                    completions: 0,
                });
                if row.next > now {
                    return Err(MembershipSyncError::Deferred { retry_at: row.next });
                }
                assert!(row.claim.is_none(), "second simultaneous claim");
                row.fence += 1;
                let attempt = MembershipAttempt {
                    scope: scope.clone(),
                    revision: Uuid::from_u128(42),
                    run_id: Uuid::new_v4(),
                    fence: row.fence,
                    observed_at: now,
                    fresh_until: now + TimeDelta::seconds(self.policy.freshness),
                    channel_private: false,
                };
                row.claim = Some(attempt.clone());
                row.next = now + TimeDelta::seconds(300);
                self.begins.lock().unwrap().push((scope.channel_id, now));
                self.max_active.fetch_max(
                    rows.values().filter(|r| r.claim.is_some()).count(),
                    Ordering::SeqCst,
                );
                Ok(attempt)
            }
            async fn commit(
                &self,
                attempt: &MembershipAttempt,
                snapshot: &CompleteMembershipSnapshot,
            ) -> Result<MembershipSyncSummary, MembershipSyncError> {
                self.validate_directory_attempt(attempt, snapshot.directory_evidence().unwrap())
                    .await?;
                assert!(snapshot.matches_attempt(attempt));
                assert!(self.clock.now() - attempt.observed_at < TimeDelta::seconds(240));
                assert_eq!(
                    attempt.fresh_until - attempt.observed_at,
                    TimeDelta::seconds(self.policy.freshness)
                );
                let mut rows = self.rows.lock().unwrap();
                let row = rows.get_mut(&attempt.scope.channel_id).unwrap();
                row.claim = None;
                row.next = self.clock.now() + TimeDelta::seconds(self.policy.interval);
                row.failures = 0;
                row.completions += 1;
                self.completed
                    .lock()
                    .unwrap()
                    .insert(attempt.scope.channel_id);
                Ok(MembershipSyncSummary {
                    active: snapshot.active_users().len() as u32,
                    inactive: 0,
                    pages: snapshot.pages(),
                })
            }
            async fn record_failure(
                &self,
                _: &MembershipAttempt,
                _: MembershipSyncError,
            ) -> Result<(), MembershipSyncError> {
                panic!("legacy failure path")
            }
        }
        #[async_trait]
        impl DirectoryMembershipSyncStore for ModelStore {
            async fn load_directory_scope(
                &self,
                target: &DirectoryScope,
            ) -> Result<Option<MembershipScope>, MembershipSyncError> {
                self.loads.fetch_add(1, Ordering::SeqCst);
                Ok(Some(MembershipScope {
                    workspace_id: target.workspace_id,
                    channel_id: target.channel_id,
                    slack_team_id: target.team_id.clone(),
                    slack_channel_id: target.channel_slack_id.clone(),
                    viewers: vec![MembershipViewer {
                        principal_id: Uuid::from_u128(4),
                        identity_link_id: Uuid::from_u128(3),
                        slack_user_id: "UPERSON".into(),
                    }],
                }))
            }
            async fn load_workspace_directory_evidence(
                &self,
                _: &WorkspaceDirectoryScope,
            ) -> Result<VerifiedWorkspaceDirectoryEvidence, MembershipSyncError> {
                Ok(self.evidence())
            }
            async fn validate_directory_attempt(
                &self,
                attempt: &MembershipAttempt,
                stamp: &DirectoryEvidenceStamp,
            ) -> Result<(), MembershipSyncError> {
                self.valid_claim(attempt)?;
                let evidence = self.evidence();
                evidence.validate_scope(&attempt.scope, self.clock.now())?;
                if stamp != evidence.stamp() {
                    return Err(MembershipSyncError::StaleAttempt);
                }
                Ok(())
            }
            async fn record_directory_failure(
                &self,
                attempt: &MembershipAttempt,
                error: MembershipSyncError,
            ) -> Result<(), MembershipSyncError> {
                self.valid_claim(attempt)?;
                let mut rows = self.rows.lock().unwrap();
                let row = rows.get_mut(&attempt.scope.channel_id).unwrap();
                row.claim = None;
                row.failures += 1;
                let provider = match error {
                    MembershipSyncError::RateLimited {
                        retry_after_seconds,
                    } => i64::from(retry_after_seconds),
                    _ => 0,
                };
                row.next = self.clock.now()
                    + TimeDelta::seconds(
                        (self.policy.interval << row.failures.saturating_sub(1).min(4))
                            .min(1800)
                            .max(provider),
                    );
                self.failures.lock().unwrap().push(attempt.scope.channel_id);
                Ok(())
            }
        }
        #[async_trait]
        impl WorkerStore for ModelStore {
            async fn discard_obsolete_directory_attempt(
                &self,
                attempt: &MembershipAttempt,
                old: &DirectoryEvidenceStamp,
            ) -> Result<bool, MembershipSyncError> {
                self.valid_claim(attempt)?;
                let current = self.evidence();
                current.validate_scope(&attempt.scope, self.clock.now())?;
                if current.stamp() == old || current.stamp().observed_at() <= old.observed_at() {
                    return Ok(false);
                }
                let mut rows = self.rows.lock().unwrap();
                let row = rows.get_mut(&attempt.scope.channel_id).unwrap();
                row.claim = None;
                row.next = self.clock.now() + TimeDelta::seconds(1);
                self.discarded
                    .lock()
                    .unwrap()
                    .push(attempt.scope.channel_id);
                Ok(true)
            }
        }

        struct ProtocolFactory {
            clock: Arc<Clock>,
            budget: Arc<Budget>,
            pages: u32,
            fail_once: Arc<Mutex<BTreeSet<Uuid>>>,
            calls: Arc<AtomicUsize>,
        }
        struct Protocol {
            clock: Arc<Clock>,
            budget: Arc<Budget>,
            policy: SlackMethodPolicy,
            evidence: Arc<VerifiedWorkspaceDirectoryEvidence>,
            deadline: DateTime<Utc>,
            stage: tokio::sync::Mutex<u32>,
            pages: u32,
            fail_once: Arc<Mutex<BTreeSet<Uuid>>>,
            calls: Arc<AtomicUsize>,
        }
        impl SourceFactory for ProtocolFactory {
            fn create(
                &self,
                scope: &MembershipScope,
                timeout: Duration,
                _: Arc<dyn MembershipHttpTransport>,
                evidence: Arc<VerifiedWorkspaceDirectoryEvidence>,
                _: bool,
            ) -> Result<Box<dyn MembershipSource>, MembershipSyncError> {
                evidence.validate_scope(scope, self.clock.now())?;
                Ok(Box::new(Protocol {
                    clock: self.clock.clone(),
                    budget: self.budget.clone(),
                    policy: SlackMethodPolicy::new([250, 1500, 1500, 750, 1500, 1500, 1500, 750])
                        .unwrap(),
                    evidence,
                    deadline: self.clock.now() + TimeDelta::from_std(timeout).unwrap(),
                    stage: tokio::sync::Mutex::new(0),
                    pages: self.pages,
                    fail_once: self.fail_once.clone(),
                    calls: self.calls.clone(),
                }))
            }
        }
        #[async_trait]
        impl MembershipSource for Protocol {
            async fn acquire(
                &self,
                attempt: &MembershipAttempt,
            ) -> Result<CompleteMembershipSnapshot, MembershipSyncError> {
                self.calls.fetch_add(1, Ordering::SeqCst);
                if self.clock.now() >= self.deadline {
                    return Err(MembershipSyncError::Unavailable);
                }
                self.evidence
                    .validate_scope(&attempt.scope, self.clock.now())?;
                let mut stage = self.stage.lock().await;
                if *stage == 3
                    && self
                        .fail_once
                        .lock()
                        .unwrap()
                        .remove(&attempt.scope.channel_id)
                {
                    return Err(MembershipSyncError::Unavailable); // first member page exists, no snapshot
                }
                let method = match *stage {
                    0 => SlackMethod::AuthTest,
                    1 => SlackMethod::ConversationsInfo,
                    n if n == 2 + self.pages => SlackMethod::ConversationsInfo,
                    _ => SlackMethod::ConversationsMembers,
                };
                match self
                    .budget
                    .reserve(method, self.policy.minimum_interval_ms(method))
                    .await
                    .unwrap()
                {
                    BudgetDecision::Deferred { retry_after } => {
                        return Err(MembershipSyncError::RateLimited {
                            retry_after_seconds: retry_after
                                .as_secs()
                                .saturating_add(u64::from(retry_after.subsec_nanos() != 0))
                                as u32,
                        });
                    }
                    BudgetDecision::Blocked => return Err(MembershipSyncError::Blocked),
                    BudgetDecision::Granted => {}
                }
                if *stage == 2 + self.pages {
                    return CompleteMembershipSnapshot::from_directory(
                        attempt,
                        &self.evidence,
                        BTreeSet::from(["UPERSON".into()]),
                        self.pages,
                    );
                }
                *stage += 1;
                Err(MembershipSyncError::Deferred {
                    retry_at: self.clock.now(),
                })
            }
        }

        fn setup(
            count: usize,
            once: bool,
            refresh: bool,
            pages: u32,
        ) -> (
            DirectoryMembershipWorker,
            ModelStore,
            Arc<Clock>,
            Arc<ProtocolFactory>,
        ) {
            setup_with(count, once, refresh, pages, Policy::TRIAL)
        }
        fn setup_with(
            count: usize,
            once: bool,
            refresh: bool,
            pages: u32,
            policy: Policy,
        ) -> (
            DirectoryMembershipWorker,
            ModelStore,
            Arc<Clock>,
            Arc<ProtocolFactory>,
        ) {
            let clock = Clock::new();
            let store = ModelStore::new(clock.clone(), count, refresh, policy);
            let budget = Arc::new(Budget {
                clock: clock.clone(),
                scope: SlackBudgetScope::new(Uuid::from_u128(1), "TTEST".into()).unwrap(),
                slots: Mutex::new(BTreeMap::new()),
                grants: Mutex::new(Vec::new()),
            });
            let factory = Arc::new(ProtocolFactory {
                clock: clock.clone(),
                budget,
                pages,
                fail_once: Arc::new(Mutex::new(BTreeSet::new())),
                calls: Arc::new(AtomicUsize::new(0)),
            });
            // Only scope binding is used by the model factory; no HTTP endpoint.
            let transport = Arc::new(Transport {
                binding: SlackBudgetScope::new(Uuid::from_u128(1), "TTEST".into()).unwrap(),
                requests: Mutex::new(Vec::new()),
            });
            let transports = [(
                Uuid::from_u128(1),
                transport as Arc<dyn MembershipHttpTransport>,
            )]
            .into();
            let worker = DirectoryMembershipWorker::with_components(
                store.targets.clone(),
                transports,
                Duration::from_secs(240),
                once,
                clock.clone(),
                factory.clone(),
            )
            .unwrap();
            (worker, store, clock, factory)
        }
        async fn tick(
            worker: &mut DirectoryMembershipWorker,
            store: &ModelStore,
            clock: &Clock,
            factory: &ProtocolFactory,
        ) -> CycleReport {
            let before = store.loads.load(Ordering::SeqCst);
            let calls = factory.calls.load(Ordering::SeqCst);
            let report = worker.cycle(store).await;
            assert!(worker.pending.len() <= MAX_PENDING);
            assert!(store.loads.load(Ordering::SeqCst) - before <= MAX_TURNS * 2);
            assert!(factory.calls.load(Ordering::SeqCst) - calls <= MAX_TURNS);
            if !worker.wave_finished() {
                clock.advance(report.idle_wait(clock.now()));
            }
            report
        }

        #[tokio::test]
        async fn rolling_140_once_two_pages_respects_pacing_deadlines_and_never_reclaims_after_120s()
         {
            let (mut worker, store, clock, factory) = setup(140, true, false, 2);
            let mut completed = 0;
            for _ in 0..800 {
                let report = tick(&mut worker, &store, &clock, &factory).await;
                completed += report.completed;
                assert_eq!(report.failed + report.blocked, 0);
                if worker.wave_finished() {
                    break;
                }
            }
            assert!(worker.wave_finished());
            assert_eq!(completed, 140);
            assert!(clock.elapsed() > 120_000 && clock.elapsed() < 600_000);
            assert_eq!(store.begins.lock().unwrap().len(), 140);
            assert_eq!(store.max_active.load(Ordering::SeqCst), MAX_PENDING);
            assert!(
                store
                    .rows
                    .lock()
                    .unwrap()
                    .values()
                    .all(|row| row.completions == 1 && row.failures == 0)
            );
            {
                let grants = factory.budget.grants.lock().unwrap();
                for method in SlackMethod::ALL {
                    let times: Vec<_> = grants
                        .iter()
                        .filter(|(m, _)| *m == method)
                        .map(|(_, at)| *at)
                        .collect();
                    let spacing =
                        SlackMethodPolicy::new([250, 1500, 1500, 750, 1500, 1500, 1500, 750])
                            .unwrap()
                            .minimum_interval_ms(method);
                    assert!(
                        times.windows(2).all(
                            |pair| pair[1] - pair[0] >= TimeDelta::milliseconds(spacing as i64)
                        )
                    );
                    let expected = match method {
                        SlackMethod::AuthTest => 140,
                        SlackMethod::ConversationsInfo | SlackMethod::ConversationsMembers => 280,
                        _ => 0,
                    };
                    assert_eq!(times.len(), expected);
                }
            }
            clock.advance(Duration::from_secs(121));
            assert_eq!(worker.cycle(&store).await.completed, 0);
            assert_eq!(store.begins.lock().unwrap().len(), 140);
        }

        #[tokio::test]
        async fn normal_revision_discards_partial_without_failure_backoff_or_any_publication() {
            let (mut worker, store, clock, factory) = setup(4, true, true, 2);
            clock.advance(Duration::from_secs(290));
            tick(&mut worker, &store, &clock, &factory).await;
            assert_eq!(store.begins.lock().unwrap().len(), 4);
            clock.advance(Duration::from_secs(20));
            let calls = factory.calls.load(Ordering::SeqCst);
            let report = tick(&mut worker, &store, &clock, &factory).await;
            assert!(worker.wave_finished());
            assert_eq!(report.failed, 0);
            assert_eq!(report.completed, 0);
            assert_eq!(factory.calls.load(Ordering::SeqCst), calls);
            assert_eq!(store.discarded.lock().unwrap().len(), 4);
            assert!(store.completed.lock().unwrap().is_empty());
            assert!(store.failures.lock().unwrap().is_empty());
            assert!(
                store
                    .rows
                    .lock()
                    .unwrap()
                    .values()
                    .all(|row| row.failures == 0 && row.completions == 0 && row.claim.is_none())
            );
        }

        #[tokio::test]
        async fn rolling_140_with_300s_revision_refresh_retries_unfinished_targets_before_renewal_pass()
         {
            let (mut worker, store, clock, factory) = setup(140, false, true, 2);
            for _ in 0..800 {
                tick(&mut worker, &store, &clock, &factory).await;
                if store.completed.lock().unwrap().len() == 140 {
                    break;
                }
            }
            assert_eq!(store.completed.lock().unwrap().len(), 140);
            assert!(
                clock.elapsed() < 600_000,
                "normal revision churn delayed first complete wave beyond freshness horizon"
            );
            assert!(!store.discarded.lock().unwrap().is_empty());
            assert!(store.failures.lock().unwrap().is_empty());
            assert!(
                store
                    .rows
                    .lock()
                    .unwrap()
                    .values()
                    .all(|row| row.failures == 0)
            );
        }

        #[tokio::test]
        async fn failed_second_page_is_terminal_for_once_and_retry_does_not_starve_healthy_targets()
        {
            let (mut worker, store, clock, factory) = setup(140, true, false, 2);
            let failed = store.targets[0].channel_id;
            factory.fail_once.lock().unwrap().insert(failed);
            let mut failures = 0;
            for _ in 0..800 {
                failures += tick(&mut worker, &store, &clock, &factory).await.failed;
                if worker.wave_finished() {
                    break;
                }
            }
            assert!(worker.wave_finished());
            assert_eq!(failures, 1);
            assert_eq!(store.completed.lock().unwrap().len(), 139);
            assert!(!store.completed.lock().unwrap().contains(&failed));
            assert_eq!(store.begins.lock().unwrap().len(), 140);
            assert_eq!(store.rows.lock().unwrap()[&failed].completions, 0);
            let mut retry = DirectoryMembershipWorker::with_components(
                store.targets.clone(),
                worker.transports.clone(),
                Duration::from_secs(240),
                false,
                clock.clone(),
                factory.clone(),
            )
            .unwrap();
            for _ in 0..40 {
                tick(&mut retry, &store, &clock, &factory).await;
                if store.completed.lock().unwrap().contains(&failed) {
                    break;
                }
            }
            assert!(store.completed.lock().unwrap().contains(&failed));
            assert_eq!(
                store
                    .begins
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|(id, _)| *id == failed)
                    .count(),
                2
            );
        }

        #[tokio::test]
        async fn once_judges_140_not_due_targets_in_bounded_chunks_without_claims_or_provider_calls()
         {
            let (mut worker, store, clock, factory) = setup(140, true, false, 2);
            for target in &store.targets {
                store.rows.lock().unwrap().insert(
                    target.channel_id,
                    Row {
                        claim: None,
                        next: clock.now() + TimeDelta::seconds(120),
                        fence: 0,
                        failures: 0,
                        completions: 0,
                    },
                );
            }
            let mut deferred = 0;
            let mut rounds = 0;
            while !worker.wave_finished() && rounds < 20 {
                let report = tick(&mut worker, &store, &clock, &factory).await;
                deferred += report.deferred;
                rounds += 1;
                assert_eq!(report.completed + report.failed + report.blocked, 0);
            }
            assert!(worker.wave_finished());
            assert_eq!(rounds, 18);
            assert_eq!(deferred, 140);
            assert!(store.begins.lock().unwrap().is_empty());
            assert_eq!(factory.calls.load(Ordering::SeqCst), 0);
            clock.advance(Duration::from_secs(121));
            worker.cycle(&store).await;
            assert!(store.begins.lock().unwrap().is_empty());
            assert_eq!(factory.calls.load(Ordering::SeqCst), 0);
        }

        #[tokio::test]
        async fn retry_after_beyond_original_deadline_releases_claim_and_bounds_once_without_partial_publish()
         {
            let (mut worker, store, clock, factory) = setup(12, true, false, 2);
            factory.budget.slots.lock().unwrap().insert(
                SlackMethod::ConversationsInfo,
                clock.now() + TimeDelta::seconds(3600),
            );
            let mut failed = 0;
            for _ in 0..80 {
                failed += tick(&mut worker, &store, &clock, &factory).await.failed;
                if worker.wave_finished() {
                    break;
                }
            }
            assert!(worker.wave_finished());
            assert_eq!(failed, 12);
            assert!(clock.elapsed() < 80_000);
            assert!(store.completed.lock().unwrap().is_empty());
            assert_eq!(store.begins.lock().unwrap().len(), 12);
            assert!(store.rows.lock().unwrap().values().all(
                |row| row.claim.is_none() && row.next >= clock.base + TimeDelta::seconds(3600)
            ));
        }

        fn restarted(
            worker: &DirectoryMembershipWorker,
            store: &ModelStore,
            clock: &Arc<Clock>,
            factory: &Arc<ProtocolFactory>,
        ) -> DirectoryMembershipWorker {
            DirectoryMembershipWorker::with_components(
                store.targets.clone(),
                worker.transports.clone(),
                Duration::from_secs(240),
                true,
                clock.clone(),
                factory.clone(),
            )
            .unwrap()
        }

        async fn finish_wave(
            worker: &mut DirectoryMembershipWorker,
            store: &ModelStore,
            clock: &Arc<Clock>,
            factory: &Arc<ProtocolFactory>,
        ) {
            for _ in 0..800 {
                tick(worker, store, clock, factory).await;
                if worker.wave_finished() {
                    return;
                }
            }
            panic!("wave did not finish");
        }

        #[tokio::test]
        async fn production_windows_run_each_row_48h_after_its_completion_and_restart_is_not_a_burst()
         {
            let (mut worker, store, clock, factory) =
                setup_with(140, true, false, 2, Policy::PRODUCTION);
            finish_wave(&mut worker, &store, &clock, &factory).await;
            assert_eq!(store.completed.lock().unwrap().len(), 140);
            assert_eq!(store.begins.lock().unwrap().len(), 140);
            // The first wave is the only burst: about the same minutes as before,
            // far inside the 24h margin between 48h interval and 72h freshness.
            assert!(clock.elapsed() > 120_000 && clock.elapsed() < 1_800_000);
            let first_next: BTreeMap<Uuid, DateTime<Utc>> = store
                .rows
                .lock()
                .unwrap()
                .iter()
                .map(|(id, row)| {
                    assert!(row.claim.is_none() && row.failures == 0 && row.completions == 1);
                    (*id, row.next)
                })
                .collect();
            let earliest = *first_next.values().min().unwrap();
            let latest = *first_next.values().max().unwrap();
            assert!(earliest >= clock.base + TimeDelta::seconds(172_800));
            assert!(latest - earliest > TimeDelta::seconds(60));
            assert!(latest - earliest < TimeDelta::seconds(1800));

            // Restarting the worker (and again 47 hours later) claims nothing:
            // the schedule is the durable per-row next attempt, not process state.
            let mut again = restarted(&worker, &store, &clock, &factory);
            finish_wave(&mut again, &store, &clock, &factory).await;
            clock.advance(Duration::from_secs(47 * 3600));
            let mut again = restarted(&worker, &store, &clock, &factory);
            finish_wave(&mut again, &store, &clock, &factory).await;
            assert_eq!(store.begins.lock().unwrap().len(), 140);

            // At the first due time the second wave starts; no row runs early.
            let wait = (earliest - clock.now()).to_std().unwrap();
            clock.advance(wait);
            for _ in 0..3 {
                let mut next_wave = restarted(&worker, &store, &clock, &factory);
                finish_wave(&mut next_wave, &store, &clock, &factory).await;
                if store.begins.lock().unwrap().len() == 280 {
                    break;
                }
                clock.advance(Duration::from_secs(300));
            }
            let begins = store.begins.lock().unwrap().clone();
            assert_eq!(begins.len(), 280);
            let second: Vec<_> = begins[140..].to_vec();
            assert!(second.iter().all(|(id, at)| *at >= first_next[id]));
            let first_second = second.iter().map(|(_, at)| *at).min().unwrap();
            let last_second = second.iter().map(|(_, at)| *at).max().unwrap();
            assert!(last_second - first_second < TimeDelta::seconds(1800));
            assert!(store.failures.lock().unwrap().is_empty());
            assert!(
                store
                    .rows
                    .lock()
                    .unwrap()
                    .values()
                    .all(|row| row.completions == 2 && row.claim.is_none())
            );
        }

        #[tokio::test]
        async fn production_failure_retries_within_30_minutes_and_leaves_other_rows_unchanged() {
            let (mut worker, store, clock, factory) =
                setup_with(140, true, false, 2, Policy::PRODUCTION);
            let failed = store.targets[0].channel_id;
            factory.fail_once.lock().unwrap().insert(failed);
            finish_wave(&mut worker, &store, &clock, &factory).await;
            assert_eq!(store.completed.lock().unwrap().len(), 139);
            let others: BTreeMap<Uuid, DateTime<Utc>> = store
                .rows
                .lock()
                .unwrap()
                .iter()
                .filter(|(id, _)| **id != failed)
                .map(|(id, row)| (*id, row.next))
                .collect();
            assert!(
                others
                    .values()
                    .all(|next| *next >= clock.base + TimeDelta::seconds(172_800))
            );
            let retry = store.rows.lock().unwrap()[&failed].next;
            // The failure is scheduled within 30 minutes, not at the next 48h slot.
            assert!(retry > clock.base && retry <= clock.now() + TimeDelta::seconds(1800));
            assert!(retry < clock.base + TimeDelta::seconds(172_800));

            clock.advance((retry - clock.now()).to_std().unwrap());
            let mut next_wave = restarted(&worker, &store, &clock, &factory);
            finish_wave(&mut next_wave, &store, &clock, &factory).await;
            assert!(store.completed.lock().unwrap().contains(&failed));
            let begins = store.begins.lock().unwrap();
            assert_eq!(begins.iter().filter(|(id, _)| *id == failed).count(), 2);
            assert_eq!(begins.len(), 141);
            let rows = store.rows.lock().unwrap();
            for (id, next) in &others {
                assert_eq!(rows[id].next, *next);
                assert_eq!(rows[id].completions, 1);
            }
        }
    }
}
