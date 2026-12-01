//! Synthetic in-memory only: no HTTP listener, database, token, or real data.

use archive_core::chrono::{TimeDelta, Utc};
use archive_core::{
    directory::{DirectoryAccountKind, DirectoryScope, DirectorySource},
    membership::{
        CompleteMembershipSnapshot, DirectoryAccountEvidenceRow, MembershipAttempt,
        MembershipScope, MembershipSource, MembershipSyncError, MembershipViewer,
        VerifiedWorkspaceDirectoryEvidence,
    },
    slack_budget::SlackBudgetScope,
};
use archive_sources::{
    directory::{
        DirectoryFetchLimits, DirectoryHttpResponse, DirectoryHttpTransport, DirectoryRequest,
        SlackDirectorySource,
    },
    membership::{
        MembershipFetchLimits, MembershipHttpResponse, MembershipHttpTransport, MembershipRequest,
        SlackMembershipSource,
    },
};
use async_trait::async_trait;
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};
use uuid::Uuid;

const TEAM: &str = "TSYNTHETIC";
const BOT: &str = "UCOLLECTORBOT";

struct DirectoryTransport {
    requests: Mutex<Vec<DirectoryRequest>>,
}
#[async_trait]
impl DirectoryHttpTransport for DirectoryTransport {
    async fn execute(
        &self,
        request: DirectoryRequest,
    ) -> Result<DirectoryHttpResponse, archive_core::directory::DirectoryError> {
        self.requests.lock().unwrap().push(request.clone());
        let value = match request {
            DirectoryRequest::AuthTest => {
                json!({"ok":true,"team_id":TEAM,"team":"synthetic-workspace","bot_id":"BCOLLECTOR","user_id":BOT})
            }
            DirectoryRequest::UsersList { cursor: None } => json!({"ok":true,
                "members":(0..162).map(|i| json!({"id":format!("UPERSON{i}"),"team_id":TEAM,"deleted":false,
                    "is_bot":false,"is_app_user":false,"is_restricted":false,"is_ultra_restricted":false})).collect::<Vec<_>>(),
                "response_metadata":{"next_cursor":""}}),
            DirectoryRequest::UsersList { cursor: Some(_) } => {
                return Err(archive_core::directory::DirectoryError::Incomplete);
            }
        };
        Ok(DirectoryHttpResponse {
            status: 200,
            retry_after_seconds: None,
            body: serde_json::to_vec(&value).unwrap(),
        })
    }
}

fn scope(viewers: Vec<MembershipViewer>, index: u128) -> MembershipScope {
    MembershipScope {
        workspace_id: Uuid::from_u128(1),
        channel_id: Uuid::from_u128(10000 + index),
        slack_team_id: TEAM.into(),
        slack_channel_id: format!("CAPPROVED{index}"),
        viewers,
    }
}

fn claim(scope: MembershipScope) -> MembershipAttempt {
    let now = Utc::now();
    MembershipAttempt {
        scope,
        revision: Uuid::new_v4(),
        run_id: Uuid::new_v4(),
        fence: 1,
        observed_at: now,
        fresh_until: now + TimeDelta::seconds(600),
        channel_private: false,
    }
}

fn proof(
    viewers: &[MembershipViewer],
    observed_at: archive_core::chrono::DateTime<Utc>,
    fresh_until: archive_core::chrono::DateTime<Utc>,
    database_now: archive_core::chrono::DateTime<Utc>,
) -> VerifiedWorkspaceDirectoryEvidence {
    let revision = Uuid::from_u128(42);
    let rows: Vec<_> = viewers
        .iter()
        .map(|v| DirectoryAccountEvidenceRow {
            slack_user_id: v.slack_user_id.clone(),
            source_team_id: TEAM.into(),
            identity_link_id: Some(v.identity_link_id),
            principal_id: Some(v.principal_id),
            eligible: true,
            kind: DirectoryAccountKind::Personal,
            revision,
            observed_at,
            fresh_until,
        })
        .collect();
    let digest = VerifiedWorkspaceDirectoryEvidence::digest_accounts(
        Uuid::from_u128(1),
        TEAM,
        revision,
        observed_at,
        fresh_until,
        &rows,
    )
    .unwrap();
    VerifiedWorkspaceDirectoryEvidence::from_verified_database_snapshot(
        Uuid::from_u128(1),
        TEAM.into(),
        revision,
        observed_at,
        fresh_until,
        rows,
        digest,
        database_now,
    )
    .unwrap()
}

struct Transport {
    binding: SlackBudgetScope,
    users: Vec<String>,
    requests: Mutex<Vec<MembershipRequest>>,
    channel_override: Mutex<Option<(String, Value)>>,
    defer_final: Mutex<bool>,
    info_calls: Mutex<u32>,
}
impl Transport {
    fn new(users: Vec<String>) -> Arc<Self> {
        Arc::new(Self {
            binding: SlackBudgetScope::new(Uuid::from_u128(1), TEAM.into()).unwrap(),
            users,
            requests: Mutex::new(Vec::new()),
            channel_override: Mutex::new(None),
            defer_final: Mutex::new(false),
            info_calls: Mutex::new(0),
        })
    }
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
        let value = match request {
            MembershipRequest::AuthTest => {
                json!({"ok":true,"team_id":TEAM,"bot_id":"BCOLLECTOR","user_id":BOT})
            }
            MembershipRequest::ConversationInfo { channel_id } => {
                let mut calls = self.info_calls.lock().unwrap();
                *calls += 1;
                let mut defer = self.defer_final.lock().unwrap();
                if *calls == 2 && *defer {
                    *defer = false;
                    return Err(MembershipSyncError::RateLimited {
                        retry_after_seconds: 7,
                    });
                }
                let mut response = json!({"ok":true,"channel":{"id":channel_id,"context_team_id":TEAM,"is_channel":true,
                    "is_group":false,"is_im":false,"is_mpim":false,"is_private":false,"is_shared":false,
                    "is_ext_shared":false,"is_org_shared":false,"is_archived":false,"is_member":true}});
                if let Some((field, value)) = &*self.channel_override.lock().unwrap() {
                    response["channel"][field] = value.clone();
                }
                response
            }
            MembershipRequest::ConversationMembers { cursor: None, .. } => {
                let mut users = self.users.clone();
                users.push(BOT.into());
                json!({"ok":true,"members":users,"response_metadata":{"next_cursor":""}})
            }
            MembershipRequest::ConversationMembers {
                cursor: Some(_), ..
            } => return Err(MembershipSyncError::Incomplete),
            MembershipRequest::UserInfo { .. } => panic!("verified batch must not call users.info"),
        };
        MembershipHttpResponse::new(200, None, serde_json::to_vec(&value).unwrap())
    }
}

async fn finish(
    source: &SlackMembershipSource,
    attempt: &MembershipAttempt,
) -> CompleteMembershipSnapshot {
    for _ in 0..8 {
        match source.acquire(attempt).await {
            Ok(snapshot) => return snapshot,
            Err(MembershipSyncError::Deferred { .. }) => {}
            Err(error) => panic!("synthetic directory step failed: {error}"),
        }
    }
    panic!("synthetic bounded traversal did not terminate")
}

#[tokio::test]
async fn one_complete_directory_observation_serves_140_channels_with_zero_users_info() {
    let directory_transport = Arc::new(DirectoryTransport {
        requests: Mutex::new(Vec::new()),
    });
    let directory =
        SlackDirectorySource::new(directory_transport.clone(), DirectoryFetchLimits::default())
            .unwrap();
    let workspace = DirectoryScope {
        workspace_id: Uuid::from_u128(1),
        team_id: TEAM.into(),
        channel_id: Uuid::from_u128(2),
        channel_slack_id: "CINITIAL".into(),
    }
    .workspace_scope();
    let snapshot = directory.acquire_workspace(&workspace).await.unwrap();
    assert_eq!(snapshot.account_kinds().unwrap().len(), 162);
    assert!(
        snapshot
            .account_kinds()
            .unwrap()
            .iter()
            .all(|(_, kind)| *kind == DirectoryAccountKind::Personal)
    );
    let viewers: Vec<_> = snapshot
        .members()
        .iter()
        .enumerate()
        .map(|(i, member)| MembershipViewer {
            principal_id: Uuid::from_u128(100 + i as u128),
            identity_link_id: Uuid::from_u128(1000 + i as u128),
            slack_user_id: member.user_id.clone(),
        })
        .collect();
    // Synthetic stand-in for the trusted DB adapter; separate ignored PG tests
    // exercise actual locked issuance, mutation and publication revalidation.
    let evidence = Arc::new(proof(
        &viewers,
        snapshot.observed_at(),
        snapshot.observed_at() + TimeDelta::seconds(900),
        Utc::now(),
    ));
    let transport = Transport::new(viewers.iter().map(|v| v.slack_user_id.clone()).collect());
    for index in 0..140 {
        let scope = scope(viewers.clone(), index);
        let source = SlackMembershipSource::with_directory_evidence(
            &scope,
            MembershipFetchLimits::default(),
            transport.clone(),
            evidence.clone(),
        )
        .unwrap();
        let attempt = claim(scope);
        let snapshot = finish(&source, &attempt).await;
        assert!(snapshot.matches_attempt(&attempt));
        assert_eq!(snapshot.active_users().len(), 162);
        assert!(snapshot.directory_evidence() == Some(evidence.stamp()));
    }
    assert_eq!(directory_transport.requests.lock().unwrap().len(), 2); // auth + one users.list
    let requests = transport.requests.lock().unwrap();
    assert_eq!(
        requests
            .iter()
            .filter(|r| matches!(r, MembershipRequest::ConversationMembers { .. }))
            .count(),
        140
    );
    assert_eq!(
        requests
            .iter()
            .filter(|r| matches!(r, MembershipRequest::ConversationInfo { .. }))
            .count(),
        280
    );
    assert!(
        !requests
            .iter()
            .any(|r| matches!(r, MembershipRequest::UserInfo { .. }))
    );
}

fn viewers() -> Vec<MembershipViewer> {
    vec![MembershipViewer {
        principal_id: Uuid::from_u128(100),
        identity_link_id: Uuid::from_u128(1000),
        slack_user_id: "UPERSON".into(),
    }]
}

#[tokio::test]
async fn shared_budget_final_check_defers_without_repeating_members_or_reusing_a_new_claim() {
    let viewers = viewers();
    let scope = scope(viewers.clone(), 0);
    let now = Utc::now();
    let evidence = Arc::new(proof(
        &viewers,
        now - TimeDelta::seconds(1),
        now + TimeDelta::seconds(900),
        now,
    ));
    let transport = Transport::new(vec!["UPERSON".into()]);
    *transport.defer_final.lock().unwrap() = true;
    let source = SlackMembershipSource::with_directory_evidence(
        &scope,
        MembershipFetchLimits::default(),
        transport.clone(),
        evidence,
    )
    .unwrap();
    let attempt = claim(scope);
    for _ in 0..3 {
        assert!(matches!(
            source.acquire(&attempt).await,
            Err(MembershipSyncError::Deferred { .. })
        ));
    }
    assert_eq!(
        source.acquire(&attempt).await.err(),
        Some(MembershipSyncError::RateLimited {
            retry_after_seconds: 7
        })
    );
    let mut newer = attempt.clone();
    newer.run_id = Uuid::new_v4();
    assert_eq!(
        source.acquire(&newer).await.err(),
        Some(MembershipSyncError::StaleAttempt)
    );
    assert!(
        source
            .acquire(&attempt)
            .await
            .unwrap()
            .matches_attempt(&attempt)
    );
    assert_eq!(
        transport
            .requests
            .lock()
            .unwrap()
            .iter()
            .filter(|r| matches!(r, MembershipRequest::ConversationMembers { .. }))
            .count(),
        1
    );
}

#[tokio::test]
async fn private_shared_archived_departed_or_unknown_current_flags_refuse_publication() {
    for (field, value) in [
        ("is_private", json!(true)),
        ("is_shared", json!(true)),
        ("is_ext_shared", json!(true)),
        ("is_org_shared", json!(true)),
        ("is_archived", json!(true)),
        ("is_member", json!(false)),
        ("is_member", Value::Null),
        ("is_pending_ext_shared", json!(true)),
        ("context_team_id", json!("TOTHER")),
    ] {
        let viewers = viewers();
        let scope = scope(viewers.clone(), 0);
        let now = Utc::now();
        let evidence = Arc::new(proof(
            &viewers,
            now - TimeDelta::seconds(1),
            now + TimeDelta::seconds(900),
            now,
        ));
        let transport = Transport::new(vec!["UPERSON".into()]);
        *transport.channel_override.lock().unwrap() = Some((field.into(), value));
        let source = SlackMembershipSource::with_directory_evidence(
            &scope,
            MembershipFetchLimits::default(),
            transport.clone(),
            evidence,
        )
        .unwrap();
        let attempt = claim(scope);
        assert!(matches!(
            source.acquire(&attempt).await,
            Err(MembershipSyncError::Deferred { .. })
        ));
        assert!(matches!(
            source.acquire(&attempt).await,
            Err(MembershipSyncError::Blocked | MembershipSyncError::Incomplete)
        ));
        assert!(
            !transport
                .requests
                .lock()
                .unwrap()
                .iter()
                .any(|r| matches!(r, MembershipRequest::ConversationMembers { .. }))
        );
    }
}

#[test]
fn constructors_refuse_expired_wrong_team_wrong_budget_or_partial_binding() {
    struct Unbudgeted;
    #[async_trait]
    impl MembershipHttpTransport for Unbudgeted {
        async fn execute(
            &self,
            _: MembershipRequest,
        ) -> Result<MembershipHttpResponse, MembershipSyncError> {
            panic!("constructor must refuse before HTTP")
        }
    }
    let viewers = viewers();
    let scope = scope(viewers.clone(), 0);
    let now = Utc::now();
    let evidence = Arc::new(proof(
        &viewers,
        now - TimeDelta::seconds(1),
        now + TimeDelta::seconds(900),
        now,
    ));
    assert_eq!(
        SlackMembershipSource::with_directory_evidence(
            &scope,
            MembershipFetchLimits::default(),
            Arc::new(Unbudgeted),
            evidence.clone()
        )
        .err(),
        Some(MembershipSyncError::Configuration)
    );
    let mut wrong = scope.clone();
    wrong.slack_team_id = "TOTHER".into();
    assert_eq!(
        SlackMembershipSource::with_directory_evidence(
            &wrong,
            MembershipFetchLimits::default(),
            Transport::new(vec![]),
            evidence.clone()
        )
        .err(),
        Some(MembershipSyncError::StaleAttempt)
    );
    let expired = Arc::new(proof(
        &viewers,
        now - TimeDelta::seconds(901),
        now - TimeDelta::seconds(1),
        now - TimeDelta::seconds(900),
    ));
    assert_eq!(
        SlackMembershipSource::with_directory_evidence(
            &scope,
            MembershipFetchLimits::default(),
            Transport::new(vec![]),
            expired
        )
        .err(),
        Some(MembershipSyncError::StaleAttempt)
    );
    let mut partial = scope.clone();
    partial.viewers[0].identity_link_id = Uuid::new_v4();
    assert_eq!(
        SlackMembershipSource::with_directory_evidence(
            &partial,
            MembershipFetchLimits::default(),
            Transport::new(vec![]),
            evidence
        )
        .err(),
        Some(MembershipSyncError::StaleAttempt)
    );
    let bad = Arc::new(Transport {
        binding: SlackBudgetScope::new(Uuid::from_u128(99), TEAM.into()).unwrap(),
        users: vec![],
        requests: Mutex::new(vec![]),
        channel_override: Mutex::new(None),
        defer_final: Mutex::new(false),
        info_calls: Mutex::new(0),
    });
    let good = Arc::new(proof(
        &viewers,
        now - TimeDelta::seconds(1),
        now + TimeDelta::seconds(900),
        now,
    ));
    assert_eq!(
        SlackMembershipSource::with_directory_evidence(
            &scope,
            MembershipFetchLimits::default(),
            bad.clone(),
            good
        )
        .err(),
        Some(MembershipSyncError::ScopeRejected)
    );
    assert!(bad.requests.lock().unwrap().is_empty());
}

#[tokio::test]
async fn final_channel_departure_or_sharing_change_denies_the_already_walked_members() {
    for field in ["is_member", "is_private", "is_shared", "is_archived"] {
        let viewers = viewers();
        let scope = scope(viewers.clone(), 0);
        let now = Utc::now();
        let evidence = Arc::new(proof(
            &viewers,
            now - TimeDelta::seconds(1),
            now + TimeDelta::seconds(900),
            now,
        ));
        let transport = Transport::new(vec!["UPERSON".into()]);
        let source = SlackMembershipSource::with_directory_evidence(
            &scope,
            MembershipFetchLimits::default(),
            transport.clone(),
            evidence,
        )
        .unwrap();
        let attempt = claim(scope);
        for _ in 0..3 {
            assert!(matches!(
                source.acquire(&attempt).await,
                Err(MembershipSyncError::Deferred { .. })
            ));
        }
        *transport.channel_override.lock().unwrap() =
            Some((field.into(), json!(field != "is_member")));
        assert_eq!(
            source.acquire(&attempt).await.err(),
            Some(MembershipSyncError::Blocked)
        );
        assert_eq!(
            transport
                .requests
                .lock()
                .unwrap()
                .iter()
                .filter(|r| matches!(r, MembershipRequest::ConversationMembers { .. }))
                .count(),
            1
        );
    }
}

struct PagedTransport {
    binding: SlackBudgetScope,
    pages: Mutex<std::collections::VecDeque<Value>>,
    requests: Mutex<Vec<MembershipRequest>>,
}
#[async_trait]
impl MembershipHttpTransport for PagedTransport {
    fn budget_scope(&self) -> Option<&SlackBudgetScope> {
        Some(&self.binding)
    }
    async fn execute(
        &self,
        request: MembershipRequest,
    ) -> Result<MembershipHttpResponse, MembershipSyncError> {
        self.requests.lock().unwrap().push(request.clone());
        let value = match request {
            MembershipRequest::AuthTest => {
                json!({"ok":true,"team_id":TEAM,"bot_id":"BCOLLECTOR","user_id":BOT})
            }
            MembershipRequest::ConversationInfo { channel_id } => {
                json!({"ok":true,"channel":{"id":channel_id,"context_team_id":TEAM,
                "is_channel":true,"is_group":false,"is_im":false,"is_mpim":false,"is_private":false,"is_shared":false,
                "is_ext_shared":false,"is_org_shared":false,"is_archived":false,"is_member":true}})
            }
            MembershipRequest::ConversationMembers { .. } => self
                .pages
                .lock()
                .unwrap()
                .pop_front()
                .expect("bounded synthetic members page"),
            MembershipRequest::UserInfo { .. } => {
                panic!("directory pagination must not fall back to users.info")
            }
        };
        MembershipHttpResponse::new(200, None, serde_json::to_vec(&value).unwrap())
    }
}

#[tokio::test]
async fn complete_members_pagination_is_required_and_never_publishes_partial_repeated_or_limited_pages()
 {
    let cases = vec![
        (
            vec![
                json!({"ok":true,"members":["UPERSON"],"response_metadata":{"next_cursor":"next"}}),
                json!({"ok":true,"members":[BOT],"response_metadata":{"next_cursor":""}}),
            ],
            true,
        ),
        (
            vec![json!({"ok":true,"members":["UPERSON",BOT],"response_metadata":{}})],
            false,
        ),
        (
            vec![
                json!({"ok":true,"members":["UPERSON",BOT],"response_metadata":{"next_cursor":""},"has_more":true}),
            ],
            false,
        ),
        (
            vec![
                json!({"ok":true,"members":["UPERSON",BOT],"response_metadata":{"next_cursor":""},"is_limited":true}),
            ],
            false,
        ),
        (
            vec![
                json!({"ok":true,"members":["UPERSON",BOT],"response_metadata":{"next_cursor":"","warnings":["synthetic_partial"]}}),
            ],
            false,
        ),
        (
            vec![
                json!({"ok":true,"members":["UPERSON"],"response_metadata":{"next_cursor":"next"}}),
                json!({"ok":true,"members":[BOT],"response_metadata":{"next_cursor":"next"}}),
            ],
            false,
        ),
        (
            vec![
                json!({"ok":true,"members":["UPERSON"],"response_metadata":{"next_cursor":"next"}}),
                json!({"ok":true,"members":["UPERSON",BOT],"response_metadata":{"next_cursor":""}}),
            ],
            false,
        ),
        // is_member=true alone cannot substitute for the exact authenticated bot
        // actually appearing in the complete current channel membership walk.
        (
            vec![json!({"ok":true,"members":["UPERSON"],"response_metadata":{"next_cursor":""}})],
            false,
        ),
    ];
    for (pages, valid) in cases {
        let viewers = viewers();
        let scope = scope(viewers.clone(), 0);
        let now = Utc::now();
        let evidence = Arc::new(proof(
            &viewers,
            now - TimeDelta::seconds(1),
            now + TimeDelta::seconds(900),
            now,
        ));
        let transport = Arc::new(PagedTransport {
            binding: SlackBudgetScope::new(Uuid::from_u128(1), TEAM.into()).unwrap(),
            pages: Mutex::new(pages.into()),
            requests: Mutex::new(Vec::new()),
        });
        let source = SlackMembershipSource::with_directory_evidence(
            &scope,
            MembershipFetchLimits::default(),
            transport.clone(),
            evidence,
        )
        .unwrap();
        let attempt = claim(scope);
        let mut outcome = None;
        for _ in 0..6 {
            match source.acquire(&attempt).await {
                Err(MembershipSyncError::Deferred { .. }) => {}
                result => {
                    outcome = Some(result);
                    break;
                }
            }
        }
        let result = outcome.expect("bounded synthetic traversal");
        if valid {
            let snapshot = result.unwrap();
            assert_eq!(snapshot.pages(), 2);
            assert_eq!(snapshot.active_users().len(), 1);
            assert!(transport.requests.lock().unwrap().iter().any(|r| matches!(r,MembershipRequest::ConversationMembers {cursor:Some(cursor),..} if cursor=="next")));
        } else {
            assert!(matches!(
                result,
                Err(MembershipSyncError::Incomplete | MembershipSyncError::Blocked)
            ));
        }
    }
}
