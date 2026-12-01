//! In-memory synchronization contracts, not evidence of PostgreSQL fencing.
use archive_core::membership::{
    CompleteMembershipSnapshot, MAX_MEMBERSHIP_VIEWERS, MembershipAttempt, MembershipScope,
    MembershipSource, MembershipSyncError, MembershipSyncStore, MembershipSyncSummary,
    MembershipViewer, synchronize_membership, valid_slack_id,
};
use async_trait::async_trait;
use chrono::{Duration as ChronoDuration, Utc};
use std::{
    collections::BTreeSet,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::Duration,
};
use tokio::sync::Notify;
use uuid::Uuid;

fn scope() -> MembershipScope {
    MembershipScope {
        workspace_id: Uuid::from_u128(1),
        slack_team_id: "TTEST".into(),
        channel_id: Uuid::from_u128(2),
        slack_channel_id: "CTEST".into(),
        viewers: vec![
            MembershipViewer {
                principal_id: Uuid::from_u128(3),
                identity_link_id: Uuid::from_u128(4),
                slack_user_id: "UTEST".into(),
            },
            MembershipViewer {
                principal_id: Uuid::from_u128(5),
                identity_link_id: Uuid::from_u128(6),
                slack_user_id: "WTEST".into(),
            },
        ],
    }
}

fn attempt() -> MembershipAttempt {
    let observed_at = Utc::now();
    MembershipAttempt {
        scope: scope(),
        revision: Uuid::from_u128(701),
        run_id: Uuid::from_u128(702),
        fence: 1,
        observed_at,
        fresh_until: observed_at + ChronoDuration::seconds(600),
        channel_private: false,
    }
}

#[test]
fn fingerprint_is_order_invariant_but_binds_every_scope_and_identity_field() {
    let original = scope();
    let fingerprint = original.fingerprint().unwrap();
    let mut reversed = original.clone();
    reversed.viewers.reverse();
    assert_eq!(reversed.fingerprint().unwrap(), fingerprint);
    let mut variants = vec![original.clone(); 8];
    variants[0].workspace_id = Uuid::from_u128(101);
    variants[1].slack_team_id = "TOTHER".into();
    variants[2].channel_id = Uuid::from_u128(102);
    variants[3].slack_channel_id = "COTHER".into();
    variants[4].viewers[0].principal_id = Uuid::from_u128(103);
    variants[5].viewers[0].identity_link_id = Uuid::from_u128(104);
    variants[6].viewers[0].slack_user_id = "UOTHER".into();
    variants[7].viewers.pop();
    for variant in variants {
        assert_ne!(variant.fingerprint().unwrap(), fingerprint);
    }
    let roundtrip: MembershipScope =
        serde_json::from_slice(&serde_json::to_vec(&original).unwrap()).unwrap();
    assert_eq!(roundtrip.fingerprint().unwrap(), fingerprint);
}

#[test]
fn scopes_require_non_nil_exact_ids_and_unique_explicit_viewer_bindings() {
    assert!(scope().validate().is_ok());
    let mut variants = vec![scope(); 12];
    variants[0].workspace_id = Uuid::nil();
    variants[1].channel_id = Uuid::nil();
    variants[2].slack_team_id = "*".into();
    variants[3].slack_channel_id = "GPRIVATE".into();
    variants[4].viewers.clear();
    variants[5].viewers[0].principal_id = Uuid::nil();
    variants[6].viewers[0].identity_link_id = Uuid::nil();
    variants[7].viewers[0].slack_user_id = "utest".into();
    variants[8].viewers[1].principal_id = variants[8].viewers[0].principal_id;
    variants[9].viewers[1].identity_link_id = variants[9].viewers[0].identity_link_id;
    variants[10].viewers[1].slack_user_id = variants[10].viewers[0].slack_user_id.clone();
    variants[11].viewers[0].slack_user_id = "BTEST".into();
    for variant in variants {
        assert_eq!(variant.validate(), Err(MembershipSyncError::Configuration));
        assert_eq!(
            variant.fingerprint(),
            Err(MembershipSyncError::Configuration)
        );
    }
    let mut bounded = scope();
    bounded.viewers = (0..MAX_MEMBERSHIP_VIEWERS)
        .map(|index| MembershipViewer {
            principal_id: Uuid::from_u128(100 + index as u128),
            identity_link_id: Uuid::from_u128(10000 + index as u128),
            slack_user_id: format!("U{index}"),
        })
        .collect();
    assert!(bounded.validate().is_ok());
    bounded.viewers.push(MembershipViewer {
        principal_id: Uuid::from_u128(90000),
        identity_link_id: Uuid::from_u128(90001),
        slack_user_id: "WEXTRA".into(),
    });
    assert_eq!(bounded.validate(), Err(MembershipSyncError::Configuration));
}

#[test]
fn slack_ids_support_u_and_w_users_without_wildcards_or_case_aliases() {
    for value in ["U1", "W1", "UTEST123", "WTEST123"] {
        assert!(valid_slack_id(value, b"UW"));
    }
    assert!(valid_slack_id(&format!("U{}", "A".repeat(63)), b"UW"));
    for value in [
        "", "U", "*", "U*", "uTEST", "UTest", "U TEST", "U_TEST", "Ué", "U1\n", "BTEST",
    ] {
        assert!(!valid_slack_id(value, b"UW"));
    }
    assert!(!valid_slack_id(&format!("U{}", "A".repeat(64)), b"UW"));
}

#[test]
fn scope_and_viewer_deserialization_deny_unknown_duplicate_and_missing_fields() {
    let original = serde_json::to_value(scope()).unwrap();
    for key in [
        "workspace_id",
        "slack_team_id",
        "channel_id",
        "slack_channel_id",
        "viewers",
    ] {
        let mut value = original.clone();
        value.as_object_mut().unwrap().remove(key);
        assert!(serde_json::from_value::<MembershipScope>(value).is_err());
    }
    for pointer in ["", "/viewers/0"] {
        let mut value = original.clone();
        value.pointer_mut(pointer).unwrap()["complete"] = serde_json::json!(true);
        assert!(serde_json::from_value::<MembershipScope>(value).is_err());
    }
    for key in ["principal_id", "identity_link_id", "slack_user_id"] {
        let mut value = original.clone();
        value["viewers"][0].as_object_mut().unwrap().remove(key);
        assert!(serde_json::from_value::<MembershipScope>(value).is_err());
    }
    let encoded = serde_json::to_string(&original).unwrap();
    let duplicate = encoded.replace(
        "\"slack_team_id\":\"TTEST\"",
        "\"slack_team_id\":\"TTEST\",\"slack_team_id\":\"TTEST\"",
    );
    assert!(serde_json::from_str::<MembershipScope>(&duplicate).is_err());
}

#[test]
fn complete_snapshots_bind_the_exact_scope_and_only_explicit_viewers() {
    let attempt = attempt();
    let active = BTreeSet::from(["UTEST".to_owned()]);
    let snapshot = CompleteMembershipSnapshot::new(&attempt, active.clone(), 3).unwrap();
    assert_eq!(
        snapshot.scope_fingerprint(),
        &attempt.scope.fingerprint().unwrap()
    );
    assert!(snapshot.matches_attempt(&attempt));
    assert_eq!(snapshot.active_users(), &active);
    assert_eq!(snapshot.pages(), 3);
    assert!(matches!(
        CompleteMembershipSnapshot::new(&attempt, BTreeSet::from(["UOTHER".into()]), 1),
        Err(MembershipSyncError::ScopeRejected)
    ));
    assert!(matches!(
        CompleteMembershipSnapshot::new(&attempt, active, 1001),
        Err(MembershipSyncError::ScopeRejected)
    ));
    assert!(CompleteMembershipSnapshot::new(&attempt, BTreeSet::new(), 1000).is_ok());
}

#[test]
fn snapshots_bind_every_claim_field_but_preserve_canonical_viewer_order() {
    let original = attempt();
    let snapshot = CompleteMembershipSnapshot::new(&original, BTreeSet::new(), 1).unwrap();
    let mut reordered = original.clone();
    reordered.scope.viewers.reverse();
    assert!(snapshot.matches_attempt(&reordered));
    let mut variants = vec![original; 6];
    variants[0].scope.channel_id = Uuid::from_u128(999);
    variants[1].revision = Uuid::from_u128(703);
    variants[2].run_id = Uuid::from_u128(704);
    variants[3].fence += 1;
    variants[4].observed_at += ChronoDuration::seconds(1);
    variants[5].fresh_until += ChronoDuration::seconds(1);
    for changed in variants {
        assert!(!snapshot.matches_attempt(&changed));
        // Each replacement remains a valid claim; rejection is evidence binding,
        // not a malformed-attempt check.
        assert!(CompleteMembershipSnapshot::new(&changed, BTreeSet::new(), 1).is_ok());
    }
}

#[test]
fn malformed_claims_cannot_construct_complete_evidence() {
    let original = attempt();
    let mut variants = vec![original.clone(); 6];
    variants[0].revision = Uuid::nil();
    variants[1].run_id = Uuid::nil();
    variants[2].fence = 0;
    variants[3].fence = -1;
    variants[4].fresh_until = original.observed_at;
    variants[5].fresh_until = original.observed_at - ChronoDuration::seconds(1);
    for invalid in variants {
        assert!(matches!(
            CompleteMembershipSnapshot::new(&invalid, BTreeSet::new(), 1),
            Err(MembershipSyncError::ScopeRejected)
        ));
    }
}

#[derive(Default)]
struct State {
    begins: usize,
    commits: usize,
    publications: usize,
    current: Option<MembershipAttempt>,
    failures: Vec<MembershipSyncError>,
}

struct Store {
    state: Arc<Mutex<State>>,
    rejection: Option<MembershipSyncError>,
    wrong_scope: bool,
}

impl Store {
    fn new() -> Self {
        Self {
            state: Arc::new(Mutex::new(State::default())),
            rejection: None,
            wrong_scope: false,
        }
    }
}

#[async_trait]
impl MembershipSyncStore for Store {
    async fn begin(
        &self,
        scope: &MembershipScope,
    ) -> Result<MembershipAttempt, MembershipSyncError> {
        let mut state = self.state.lock().unwrap();
        state.begins += 1;
        if let Some(error) = self.rejection {
            return Err(error);
        }
        let now = Utc::now();
        let mut attempt = MembershipAttempt {
            scope: scope.clone(),
            revision: Uuid::from_u128(701),
            run_id: Uuid::new_v4(),
            fence: state.begins as i64,
            observed_at: now,
            fresh_until: now + ChronoDuration::seconds(600),
            channel_private: false,
        };
        if self.wrong_scope {
            attempt.scope.channel_id = Uuid::from_u128(999);
        }
        state.current = Some(attempt.clone());
        Ok(attempt)
    }

    async fn commit(
        &self,
        attempt: &MembershipAttempt,
        snapshot: &CompleteMembershipSnapshot,
    ) -> Result<MembershipSyncSummary, MembershipSyncError> {
        let mut state = self.state.lock().unwrap();
        state.commits += 1;
        let current = state
            .current
            .as_ref()
            .ok_or(MembershipSyncError::StaleAttempt)?;
        if current.revision != attempt.revision
            || current.run_id != attempt.run_id
            || current.fence != attempt.fence
            || current.scope != attempt.scope
            || current.observed_at != attempt.observed_at
            || current.fresh_until != attempt.fresh_until
        {
            return Err(MembershipSyncError::StaleAttempt);
        }
        if !snapshot.matches_attempt(attempt) {
            return Err(MembershipSyncError::StaleAttempt);
        }
        let summary = MembershipSyncSummary {
            active: snapshot.active_users().len() as u32,
            inactive: (attempt.scope.viewers.len() - snapshot.active_users().len()) as u32,
            pages: snapshot.pages(),
        };
        state.current = None;
        state.publications += 1;
        Ok(summary)
    }

    async fn record_failure(
        &self,
        _: &MembershipAttempt,
        failure: MembershipSyncError,
    ) -> Result<(), MembershipSyncError> {
        self.state.lock().unwrap().failures.push(failure);
        Ok(())
    }
}

struct Source {
    calls: AtomicUsize,
    seen: Mutex<Vec<MembershipScope>>,
    failure: Option<MembershipSyncError>,
    wrong_scope: bool,
    supersede: Option<Arc<Mutex<State>>>,
    replay_first_snapshot: bool,
    cached: Mutex<Option<CompleteMembershipSnapshot>>,
}

impl Source {
    fn new() -> Self {
        Self {
            calls: AtomicUsize::new(0),
            seen: Mutex::new(Vec::new()),
            failure: None,
            wrong_scope: false,
            supersede: None,
            replay_first_snapshot: false,
            cached: Mutex::new(None),
        }
    }
}

#[async_trait]
impl MembershipSource for Source {
    async fn acquire(
        &self,
        attempt: &MembershipAttempt,
    ) -> Result<CompleteMembershipSnapshot, MembershipSyncError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.seen.lock().unwrap().push(attempt.scope.clone());
        if let Some(error) = self.failure {
            return Err(error);
        }
        if let Some(state) = &self.supersede {
            state.lock().unwrap().current.as_mut().unwrap().fence += 1;
        }
        let mut attempt = attempt.clone();
        if self.wrong_scope {
            attempt.scope.channel_id = Uuid::from_u128(999);
        }
        if self.replay_first_snapshot {
            let mut cached = self.cached.lock().unwrap();
            if let Some(snapshot) = cached.as_ref() {
                return Ok(snapshot.clone());
            }
            let snapshot =
                CompleteMembershipSnapshot::new(&attempt, BTreeSet::from(["UTEST".into()]), 2)?;
            *cached = Some(snapshot.clone());
            return Ok(snapshot);
        }
        CompleteMembershipSnapshot::new(&attempt, BTreeSet::from(["UTEST".into()]), 2)
    }
}

#[tokio::test]
async fn invalid_scope_or_timeout_never_begins_or_acquires() {
    let store = Store::new();
    let source = Source::new();
    for timeout in [Duration::ZERO, Duration::from_secs(301)] {
        assert_eq!(
            synchronize_membership(&store, &source, &scope(), timeout).await,
            Err(MembershipSyncError::Configuration)
        );
    }
    let mut invalid = scope();
    invalid.viewers.clear();
    assert_eq!(
        synchronize_membership(&store, &source, &invalid, Duration::from_secs(1)).await,
        Err(MembershipSyncError::Configuration)
    );
    assert_eq!(store.state.lock().unwrap().begins, 0);
    assert_eq!(source.calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn deferred_blocked_and_rejected_admission_never_touch_source_or_failure_metadata() {
    for failure in [
        MembershipSyncError::Deferred {
            retry_at: Utc::now() + ChronoDuration::seconds(120),
        },
        MembershipSyncError::Blocked,
        MembershipSyncError::ScopeRejected,
        MembershipSyncError::Unavailable,
    ] {
        let mut store = Store::new();
        store.rejection = Some(failure);
        let source = Source::new();
        assert_eq!(
            synchronize_membership(&store, &source, &scope(), Duration::from_secs(1)).await,
            Err(failure)
        );
        assert_eq!(source.calls.load(Ordering::SeqCst), 0);
        let state = store.state.lock().unwrap();
        assert_eq!(state.commits, 0);
        assert!(state.failures.is_empty());
    }
}

#[tokio::test]
async fn a_store_claim_for_another_scope_is_rejected_before_source_acquisition() {
    let mut store = Store::new();
    store.wrong_scope = true;
    let source = Source::new();
    assert_eq!(
        synchronize_membership(&store, &source, &scope(), Duration::from_secs(1)).await,
        Err(MembershipSyncError::ScopeRejected)
    );
    assert_eq!(source.calls.load(Ordering::SeqCst), 0);
    let state = store.state.lock().unwrap();
    assert_eq!((state.begins, state.commits, state.publications), (1, 0, 0));
    assert!(state.failures.is_empty());
}

#[tokio::test]
async fn success_acquires_exact_scope_and_forwards_unchanged_claim_for_one_atomic_commit() {
    let store = Store::new();
    let source = Source::new();
    let scope = scope();
    let summary = synchronize_membership(&store, &source, &scope, Duration::from_secs(300))
        .await
        .unwrap();
    assert_eq!(
        summary,
        MembershipSyncSummary {
            active: 1,
            inactive: 1,
            pages: 2
        }
    );
    assert_eq!(*source.seen.lock().unwrap(), vec![scope]);
    let state = store.state.lock().unwrap();
    assert_eq!((state.begins, state.commits, state.publications), (1, 1, 1));
    assert!(state.current.is_none());
    assert!(state.failures.is_empty());
}

#[tokio::test]
async fn same_scope_snapshot_replay_cannot_publish_or_refresh_a_fresh_claim() {
    let store = Store::new();
    let mut source = Source::new();
    source.replay_first_snapshot = true;
    let scope = scope();
    let first = synchronize_membership(&store, &source, &scope, Duration::from_secs(1))
        .await
        .unwrap();
    assert_eq!(
        first,
        MembershipSyncSummary {
            active: 1,
            inactive: 1,
            pages: 2
        }
    );

    // A legitimate second admission has the identical viewer/channel scope but
    // a new run ID and fence. The source deliberately reuses prior complete
    // evidence; core must reject it before the store's commit is ever called.
    let second = synchronize_membership(&store, &source, &scope, Duration::from_secs(1)).await;
    assert_eq!(second, Err(MembershipSyncError::StaleAttempt));
    assert_eq!(source.calls.load(Ordering::SeqCst), 2);
    assert_eq!(*source.seen.lock().unwrap(), vec![scope.clone(), scope]);
    let state = store.state.lock().unwrap();
    assert_eq!((state.begins, state.commits, state.publications), (2, 1, 1));
    assert_eq!(state.failures, vec![MembershipSyncError::StaleAttempt]);
    let new_claim = state.current.as_ref().unwrap();
    assert_eq!(new_claim.fence, 2);
    let cached = source.cached.lock().unwrap();
    let old_evidence = cached.as_ref().unwrap();
    assert_eq!(
        old_evidence.scope_fingerprint(),
        &new_claim.scope.fingerprint().unwrap()
    );
    assert!(!old_evidence.matches_attempt(new_claim));
}

#[tokio::test]
async fn incomplete_and_provider_errors_record_failure_without_committing() {
    for failure in [
        MembershipSyncError::Incomplete,
        MembershipSyncError::Unavailable,
        MembershipSyncError::RateLimited {
            retry_after_seconds: 123,
        },
        MembershipSyncError::Blocked,
    ] {
        let store = Store::new();
        let mut source = Source::new();
        source.failure = Some(failure);
        assert_eq!(
            synchronize_membership(&store, &source, &scope(), Duration::from_secs(1)).await,
            Err(failure)
        );
        let state = store.state.lock().unwrap();
        assert_eq!(state.commits, 0);
        assert_eq!(state.publications, 0);
        assert_eq!(state.failures, vec![failure]);
    }
}

#[tokio::test]
async fn mismatched_evidence_is_rejected_before_commit_and_superseded_claims_at_commit() {
    for superseded in [false, true] {
        let store = Store::new();
        let mut source = Source::new();
        if superseded {
            source.supersede = Some(store.state.clone());
        } else {
            source.wrong_scope = true;
        }
        let failure = MembershipSyncError::StaleAttempt;
        assert_eq!(
            synchronize_membership(&store, &source, &scope(), Duration::from_secs(1)).await,
            Err(failure)
        );
        let state = store.state.lock().unwrap();
        assert_eq!(state.commits, usize::from(superseded));
        assert_eq!(state.publications, 0);
        assert_eq!(state.failures, vec![failure]);
    }
}

struct PendingSource {
    entered: Notify,
    dropped: AtomicBool,
}

struct Dropped<'a>(&'a AtomicBool);
impl Drop for Dropped<'_> {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

#[async_trait]
impl MembershipSource for PendingSource {
    async fn acquire(
        &self,
        _: &MembershipAttempt,
    ) -> Result<CompleteMembershipSnapshot, MembershipSyncError> {
        let _guard = Dropped(&self.dropped);
        self.entered.notify_one();
        std::future::pending().await
    }
}

#[tokio::test]
async fn acquisition_timeout_drops_fetch_and_records_failure_without_publication() {
    let store = Store::new();
    let source = PendingSource {
        entered: Notify::new(),
        dropped: AtomicBool::new(false),
    };
    assert_eq!(
        synchronize_membership(&store, &source, &scope(), Duration::from_millis(1)).await,
        Err(MembershipSyncError::Unavailable)
    );
    assert!(source.dropped.load(Ordering::SeqCst));
    let state = store.state.lock().unwrap();
    assert_eq!(state.commits, 0);
    assert_eq!(state.publications, 0);
    assert_eq!(state.failures, vec![MembershipSyncError::Unavailable]);
}

#[tokio::test]
async fn dropped_cycle_cancels_acquisition_without_completion_or_freshness_update() {
    let store = Store::new();
    let source = PendingSource {
        entered: Notify::new(),
        dropped: AtomicBool::new(false),
    };
    let scope = scope();
    {
        let cycle = synchronize_membership(&store, &source, &scope, Duration::from_secs(300));
        tokio::pin!(cycle);
        tokio::select! {
            result = &mut cycle => panic!("pending acquisition completed: {result:?}"),
            _ = source.entered.notified() => {},
        }
    }
    assert!(source.dropped.load(Ordering::SeqCst));
    let state = store.state.lock().unwrap();
    assert_eq!((state.begins, state.commits, state.publications), (1, 0, 0));
    assert!(state.failures.is_empty());
    assert!(state.current.is_some());
}
