//! In-memory synthetic protocol tests only: no HTTP listener, credentials, or DB.

use std::{
    collections::{BTreeSet, VecDeque},
    sync::{Arc, Mutex},
    time::Duration,
};

use archive_core::membership::{
    CompleteMembershipSnapshot, MembershipAttempt, MembershipScope, MembershipSource,
    MembershipSyncError, MembershipViewer,
};
use archive_sources::membership::{
    MEMBERSHIP_MAX_INPUT_BYTES, MEMBERSHIP_MAX_RESPONSE_BYTES, MembershipFetchLimits,
    MembershipHttpResponse, MembershipHttpTransport, MembershipRequest, MembershipToken,
    SlackMembershipSource,
};
use async_trait::async_trait;
use serde_json::{Value, json};
use uuid::Uuid;

type Reply = Result<MembershipHttpResponse, MembershipSyncError>;

#[derive(Default)]
struct FakeTransport {
    replies: Mutex<VecDeque<Reply>>,
    requests: Mutex<Vec<MembershipRequest>>,
}

impl FakeTransport {
    fn new(replies: impl IntoIterator<Item = Reply>) -> Arc<Self> {
        Arc::new(Self {
            replies: Mutex::new(replies.into_iter().collect()),
            requests: Mutex::new(Vec::new()),
        })
    }

    fn requests(&self) -> Vec<MembershipRequest> {
        self.requests.lock().unwrap().clone()
    }
}

#[async_trait]
impl MembershipHttpTransport for FakeTransport {
    async fn execute(&self, request: MembershipRequest) -> Reply {
        self.requests.lock().unwrap().push(request);
        self.replies
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or(Err(MembershipSyncError::Unavailable))
    }
}

fn scope() -> MembershipScope {
    MembershipScope {
        workspace_id: Uuid::from_u128(1),
        channel_id: Uuid::from_u128(2),
        slack_team_id: "TSYN1".into(),
        slack_channel_id: "CSYN1".into(),
        viewers: ["USYN1", "WSYN2", "USYN3"]
            .iter()
            .enumerate()
            .map(|(i, id)| MembershipViewer {
                principal_id: Uuid::from_u128(10 + i as u128),
                identity_link_id: Uuid::from_u128(20 + i as u128),
                slack_user_id: (*id).into(),
            })
            .collect(),
    }
}

fn attempt(scope: MembershipScope) -> MembershipAttempt {
    let observed_at = std::time::SystemTime::now();
    MembershipAttempt {
        scope,
        revision: Uuid::from_u128(100),
        run_id: Uuid::new_v4(),
        fence: 1,
        observed_at: observed_at.into(),
        fresh_until: (observed_at + Duration::from_secs(600)).into(),
        channel_private: false,
    }
}

fn response(value: Value) -> Reply {
    MembershipHttpResponse::new(200, None, serde_json::to_vec(&value).unwrap())
}

fn auth() -> Reply {
    response(json!({"ok": true, "team_id": "TSYN1"}))
}

fn channel() -> Value {
    json!({"ok": true, "channel": {
        "id": "CSYN1", "context_team_id": "TSYN1", "is_channel": true,
        "is_group": false, "is_im": false, "is_mpim": false, "is_private": false,
        "is_archived": false, "is_shared": false, "is_org_shared": false,
        "is_ext_shared": false
    }})
}

fn page(members: &[&str], cursor: &str) -> Reply {
    response(json!({"ok": true, "members": members, "response_metadata": {"next_cursor": cursor}}))
}

fn user(id: &str) -> Value {
    json!({"ok": true, "user": {"id": id, "team_id": "TSYN1", "deleted": false,
        "is_bot": false, "is_app_user": false,
        "profile": {"email": "synthetic-ignored@example.invalid", "display_name": "ignored"}
    }})
}

fn source(transport: Arc<FakeTransport>) -> SlackMembershipSource {
    SlackMembershipSource::with_transport(&scope(), MembershipFetchLimits::default(), transport)
        .unwrap()
}

fn error(result: Result<CompleteMembershipSnapshot, MembershipSyncError>) -> MembershipSyncError {
    match result {
        Ok(_) => panic!("unexpected completed membership evidence"),
        Err(error) => error,
    }
}

#[tokio::test]
async fn complete_multiple_pages_filters_allowlist_and_checks_only_present_viewers() {
    let transport = FakeTransport::new([
        auth(),
        response(channel()),
        page(&["USYN1", "UOTHER"], "cursor-one"),
        page(&[], "cursor-two"),
        page(&["WSYN2"], ""),
        response(user("USYN1")),
        response(user("WSYN2")),
        response(channel()),
    ]);
    let claim = attempt(scope());
    let snapshot = source(transport.clone()).acquire(&claim).await.unwrap();
    assert!(snapshot.matches_attempt(&claim));
    assert_eq!(snapshot.pages(), 3);
    assert_eq!(
        snapshot.scope_fingerprint(),
        &scope().fingerprint().unwrap()
    );
    assert_eq!(
        snapshot.active_users(),
        &BTreeSet::from(["USYN1".into(), "WSYN2".into()])
    );
    assert_eq!(
        transport.requests(),
        vec![
            MembershipRequest::AuthTest,
            MembershipRequest::ConversationInfo {
                channel_id: "CSYN1".into()
            },
            MembershipRequest::ConversationMembers {
                channel_id: "CSYN1".into(),
                cursor: None
            },
            MembershipRequest::ConversationMembers {
                channel_id: "CSYN1".into(),
                cursor: Some("cursor-one".into())
            },
            MembershipRequest::ConversationMembers {
                channel_id: "CSYN1".into(),
                cursor: Some("cursor-two".into())
            },
            MembershipRequest::UserInfo {
                user_id: "USYN1".into()
            },
            MembershipRequest::UserInfo {
                user_id: "WSYN2".into()
            },
            MembershipRequest::ConversationInfo {
                channel_id: "CSYN1".into()
            },
        ]
    );
}

#[tokio::test]
async fn newer_same_scope_claim_requires_fresh_acquisition_and_cannot_replay_evidence() {
    let transport = FakeTransport::new([
        auth(),
        response(channel()),
        page(&["USYN1"], ""),
        response(user("USYN1")),
        response(channel()),
        auth(),
        response(channel()),
        page(&[], ""),
        response(channel()),
        Err(MembershipSyncError::Unavailable),
    ]);
    let source = source(transport.clone());
    let claim = attempt(scope());
    let original = source.acquire(&claim).await.unwrap();
    assert!(original.matches_attempt(&claim));
    assert_eq!(original.active_users(), &BTreeSet::from(["USYN1".into()]));
    assert_eq!(transport.requests().len(), 5);

    let mut newer = claim.clone();
    newer.run_id = Uuid::new_v4();
    // A new run alone invalidates the proof, even before its other claim
    // metadata advances and even though the scope fingerprint is identical.
    assert!(!original.matches_attempt(&newer));
    newer.fence += 1;
    newer.observed_at += Duration::from_secs(1);
    newer.fresh_until += Duration::from_secs(1);
    let refreshed = source.acquire(&newer).await.unwrap();
    assert!(refreshed.matches_attempt(&newer));
    assert!(!refreshed.matches_attempt(&claim));
    assert!(!original.matches_attempt(&newer));
    assert_eq!(original.scope_fingerprint(), refreshed.scope_fingerprint());
    assert!(refreshed.active_users().is_empty());
    assert_eq!(transport.requests().len(), 9);
    assert_eq!(transport.requests()[5], MembershipRequest::AuthTest);

    let mut third = newer.clone();
    third.run_id = Uuid::new_v4();
    assert!(!refreshed.matches_attempt(&third));
    assert_eq!(
        error(source.acquire(&third).await),
        MembershipSyncError::Unavailable
    );
    assert_eq!(transport.requests().len(), 10);
    assert_eq!(transport.requests()[9], MembershipRequest::AuthTest);
}

#[tokio::test]
async fn early_presence_never_authorizes_after_later_page_or_account_or_recheck_failure() {
    for replies in [
        vec![
            auth(),
            response(channel()),
            page(&["USYN1", "WSYN2", "USYN3"], "later"),
            Err(MembershipSyncError::Unavailable),
        ],
        vec![
            auth(),
            response(channel()),
            page(&["USYN1", "WSYN2"], ""),
            response(user("USYN1")),
            Err(MembershipSyncError::Unavailable),
        ],
        vec![
            auth(),
            response(channel()),
            page(&["USYN1"], ""),
            response(user("USYN1")),
            Err(MembershipSyncError::Unavailable),
        ],
    ] {
        let transport = FakeTransport::new(replies);
        assert_eq!(
            error(source(transport.clone()).acquire(&attempt(scope())).await),
            MembershipSyncError::Unavailable
        );
        assert!(transport.replies.lock().unwrap().is_empty());
    }
}

#[tokio::test]
async fn explicit_empty_cursor_completes_empty_members_but_missing_or_malformed_metadata_does_not()
{
    let transport = FakeTransport::new([
        auth(),
        response(channel()),
        page(&[], ""),
        response(channel()),
    ]);
    let snapshot = source(transport).acquire(&attempt(scope())).await.unwrap();
    assert_eq!(snapshot.pages(), 1);
    assert!(snapshot.active_users().is_empty());
    for invalid in [
        json!({"ok":true,"members":[]}),
        json!({"ok":true,"members":[],"response_metadata":{}}),
        json!({"ok":true,"members":[],"response_metadata":null}),
        json!({"ok":true,"members":[],"response_metadata":{"next_cursor":null}}),
        json!({"ok":true,"members":[],"response_metadata":{"next_cursor":123}}),
        json!({"ok":true,"members":[],"response_metadata":{"next_cursor":" "}}),
        json!({"ok":true,"members":[],"response_metadata":{"next_cursor":"bad\n"}}),
        json!({"ok":true,"members":[],"response_metadata":{"next_cursor":"x".repeat(4097)}}),
        json!({"ok":true,"members":[],"response_metadata":{"next_cursor":""},"has_more":true}),
        json!({"ok":true,"members":[],"response_metadata":{"next_cursor":""},"is_limited":true}),
    ] {
        let transport = FakeTransport::new([auth(), response(channel()), response(invalid)]);
        assert_eq!(
            error(source(transport).acquire(&attempt(scope())).await),
            MembershipSyncError::Incomplete
        );
    }
}

#[tokio::test]
async fn cursor_cycles_duplicates_and_malformed_member_ids_fail_closed() {
    for pages in [
        vec![page(&[], "a"), page(&[], "a")],
        vec![page(&[], "a"), page(&[], "b"), page(&[], "a")],
        vec![page(&["USYN1", "USYN1"], "")],
        vec![page(&["USYN1"], "a"), page(&["USYN1"], "")],
        vec![page(&["U_SYN"], "")],
        vec![page(&["usyn1"], "")],
        vec![page(&["CSYN1"], "")],
        vec![page(&["USYN1 "], "")],
        vec![response(
            json!({"ok":true,"members":[null],"response_metadata":{"next_cursor":""}}),
        )],
        vec![response(
            json!({"ok":true,"members":"USYN1","response_metadata":{"next_cursor":""}}),
        )],
    ] {
        let mut replies = vec![auth(), response(channel())];
        replies.extend(pages);
        let transport = FakeTransport::new(replies);
        assert_eq!(
            error(source(transport).acquire(&attempt(scope())).await),
            MembershipSyncError::Incomplete
        );
    }
}

#[tokio::test]
async fn scope_and_limits_are_checked_before_any_transport_call() {
    let transport = FakeTransport::new([]);
    let source = source(transport.clone());
    let mut other = scope();
    other.slack_team_id = "TOTHER".into();
    assert_eq!(
        error(source.acquire(&attempt(other)).await),
        MembershipSyncError::ScopeRejected
    );
    other = scope();
    other.viewers[0].identity_link_id = Uuid::from_u128(100);
    assert_eq!(
        error(source.acquire(&attempt(other)).await),
        MembershipSyncError::ScopeRejected
    );
    other = scope();
    other.viewers[0].slack_user_id = "U_INVALID".into();
    assert_eq!(
        error(source.acquire(&attempt(other)).await),
        MembershipSyncError::Configuration
    );
    other = scope();
    other.viewers[0].slack_user_id = other.viewers[1].slack_user_id.clone();
    assert!(
        SlackMembershipSource::with_transport(
            &other,
            MembershipFetchLimits::default(),
            transport.clone()
        )
        .is_err()
    );
    for limits in [
        MembershipFetchLimits {
            max_pages: 0,
            ..Default::default()
        },
        MembershipFetchLimits {
            max_pages: 1001,
            ..Default::default()
        },
        MembershipFetchLimits {
            max_input_bytes: 0,
            ..Default::default()
        },
        MembershipFetchLimits {
            max_input_bytes: MEMBERSHIP_MAX_INPUT_BYTES + 1,
            ..Default::default()
        },
        MembershipFetchLimits {
            max_member_entries: 0,
            ..Default::default()
        },
        MembershipFetchLimits {
            max_member_entries: 200_001,
            ..Default::default()
        },
        MembershipFetchLimits {
            timeout: Duration::ZERO,
            ..Default::default()
        },
        MembershipFetchLimits {
            timeout: Duration::from_secs(301),
            ..Default::default()
        },
    ] {
        assert!(matches!(
            SlackMembershipSource::with_transport(&scope(), limits, transport.clone()),
            Err(MembershipSyncError::Configuration)
        ));
    }
    for invalid in 0..4 {
        let mut claim = attempt(scope());
        match invalid {
            0 => claim.revision = Uuid::nil(),
            1 => claim.run_id = Uuid::nil(),
            2 => claim.fence = 0,
            _ => claim.fresh_until = claim.observed_at,
        }
        assert_eq!(
            error(source.acquire(&claim).await),
            MembershipSyncError::ScopeRejected
        );
    }
    assert!(transport.requests().is_empty());
}

#[tokio::test]
async fn configured_viewer_reordering_is_equivalent() {
    let transport = FakeTransport::new([
        auth(),
        response(channel()),
        page(&[], ""),
        response(channel()),
    ]);
    let source = source(transport);
    let claim = attempt(scope());
    let mut reordered = claim.clone();
    reordered.scope.viewers.reverse();
    let snapshot = source.acquire(&reordered).await.unwrap();
    assert!(snapshot.matches_attempt(&reordered));
    assert!(snapshot.matches_attempt(&claim));
}

#[tokio::test]
async fn auth_and_channel_identity_must_match_and_context_team_must_be_inside_channel() {
    let transport = FakeTransport::new([response(json!({"ok": true, "team_id": "TOTHER"}))]);
    assert_eq!(
        error(source(transport.clone()).acquire(&attempt(scope())).await),
        MembershipSyncError::Blocked
    );
    assert_eq!(transport.requests().len(), 1);
    for (field, value) in [("id", "COTHER"), ("context_team_id", "TOTHER")] {
        let mut info = channel();
        info["channel"][field] = json!(value);
        let transport = FakeTransport::new([auth(), response(info)]);
        assert_eq!(
            error(source(transport).acquire(&attempt(scope())).await),
            MembershipSyncError::Blocked
        );
    }
    let mut info = channel();
    info["channel"]
        .as_object_mut()
        .unwrap()
        .remove("context_team_id");
    info["context_team_id"] = json!("TSYN1");
    let transport = FakeTransport::new([auth(), response(info)]);
    assert_eq!(
        error(source(transport).acquire(&attempt(scope())).await),
        MembershipSyncError::Incomplete
    );
}

#[tokio::test]
async fn every_channel_kind_flag_is_required_typed_and_rechecked() {
    for name in [
        "is_channel",
        "is_group",
        "is_im",
        "is_mpim",
        "is_private",
        "is_shared",
        "is_org_shared",
        "is_ext_shared",
        "is_archived",
    ] {
        for value in [None, Some(json!(null)), Some(json!("false"))] {
            let mut info = channel();
            match value {
                None => {
                    info["channel"].as_object_mut().unwrap().remove(name);
                }
                Some(value) => info["channel"][name] = value,
            }
            let transport = FakeTransport::new([auth(), response(info)]);
            assert_eq!(
                error(source(transport).acquire(&attempt(scope())).await),
                MembershipSyncError::Incomplete
            );
        }
        if name == "is_archived" {
            continue;
        }
        let mut info = channel();
        info["channel"][name] = json!(name != "is_channel");
        let transport = FakeTransport::new([auth(), response(info.clone())]);
        assert_eq!(
            error(source(transport).acquire(&attempt(scope())).await),
            MembershipSyncError::Blocked
        );
        let transport =
            FakeTransport::new([auth(), response(channel()), page(&[], ""), response(info)]);
        assert_eq!(
            error(source(transport).acquire(&attempt(scope())).await),
            MembershipSyncError::Blocked
        );
    }
}

#[tokio::test]
async fn archived_channel_is_complete_negative_initially_or_on_recheck() {
    let mut archived = channel();
    archived["channel"]["is_archived"] = json!(true);
    let transport = FakeTransport::new([auth(), response(archived.clone())]);
    let claim = attempt(scope());
    let snapshot = source(transport.clone()).acquire(&claim).await.unwrap();
    assert!(snapshot.matches_attempt(&claim));
    assert!(snapshot.active_users().is_empty());
    assert_eq!(snapshot.pages(), 0);
    assert_eq!(transport.requests().len(), 2);
    let transport = FakeTransport::new([
        auth(),
        response(channel()),
        page(&["USYN1"], ""),
        response(user("USYN1")),
        response(archived),
    ]);
    let snapshot = source(transport).acquire(&claim).await.unwrap();
    assert!(snapshot.matches_attempt(&claim));
    assert!(snapshot.active_users().is_empty());
    assert_eq!(snapshot.pages(), 1);
}

#[tokio::test]
async fn account_flags_and_exact_identity_prevent_confused_or_disabled_account_grants() {
    for name in ["deleted", "is_bot", "is_app_user"] {
        let mut account = user("USYN1");
        account["user"][name] = json!(true);
        let transport = FakeTransport::new([
            auth(),
            response(channel()),
            page(&["USYN1"], ""),
            response(account),
            response(channel()),
        ]);
        assert!(
            source(transport)
                .acquire(&attempt(scope()))
                .await
                .unwrap()
                .active_users()
                .is_empty()
        );
        for value in [None, Some(json!(0))] {
            let mut account = user("USYN1");
            match value {
                None => {
                    account["user"].as_object_mut().unwrap().remove(name);
                }
                Some(value) => account["user"][name] = value,
            }
            let transport = FakeTransport::new([
                auth(),
                response(channel()),
                page(&["USYN1"], ""),
                response(account),
            ]);
            assert_eq!(
                error(source(transport).acquire(&attempt(scope())).await),
                MembershipSyncError::Incomplete
            );
        }
    }
    for (field, value) in [("id", "UOTHER"), ("team_id", "TOTHER")] {
        let mut account = user("USYN1");
        account["user"][field] = json!(value);
        let transport = FakeTransport::new([
            auth(),
            response(channel()),
            page(&["USYN1"], ""),
            response(account),
        ]);
        assert_eq!(
            error(source(transport).acquire(&attempt(scope())).await),
            MembershipSyncError::Blocked
        );
    }
}

#[tokio::test]
async fn page_member_and_cumulative_byte_bounds_prevent_completed_proof() {
    let transport = FakeTransport::new([auth(), response(channel()), page(&[], "more")]);
    let limited = SlackMembershipSource::with_transport(
        &scope(),
        MembershipFetchLimits {
            max_pages: 1,
            ..Default::default()
        },
        transport.clone(),
    )
    .unwrap();
    assert_eq!(
        error(limited.acquire(&attempt(scope())).await),
        MembershipSyncError::Incomplete
    );
    assert_eq!(transport.requests().len(), 3);
    let transport =
        FakeTransport::new([auth(), response(channel()), page(&["USYN1", "WSYN2"], "")]);
    let limited = SlackMembershipSource::with_transport(
        &scope(),
        MembershipFetchLimits {
            max_member_entries: 1,
            ..Default::default()
        },
        transport,
    )
    .unwrap();
    assert_eq!(
        error(limited.acquire(&attempt(scope())).await),
        MembershipSyncError::Incomplete
    );
    let transport = FakeTransport::new([auth()]);
    let limited = SlackMembershipSource::with_transport(
        &scope(),
        MembershipFetchLimits {
            max_input_bytes: 1,
            ..Default::default()
        },
        transport,
    )
    .unwrap();
    assert_eq!(
        error(limited.acquire(&attempt(scope())).await),
        MembershipSyncError::Incomplete
    );
    let ids: Vec<String> = (0..201).map(|i| format!("U{i}")).collect();
    let refs: Vec<&str> = ids.iter().map(String::as_str).collect();
    let transport = FakeTransport::new([auth(), response(channel()), page(&refs, "")]);
    assert_eq!(
        error(source(transport).acquire(&attempt(scope())).await),
        MembershipSyncError::Incomplete
    );

    // Auth + channel + eight individually legal pages exceed the cumulative cap.
    let mut replies = vec![auth(), response(channel())];
    for i in 0..8 {
        let mut body = serde_json::to_vec(&json!({"ok": true, "members": [],
            "response_metadata": {"next_cursor": format!("cursor{i}")}}))
        .unwrap();
        body.resize(MEMBERSHIP_MAX_RESPONSE_BYTES, b' ');
        replies.push(MembershipHttpResponse::new(200, None, body));
    }
    let transport = FakeTransport::new(replies);
    assert_eq!(
        error(source(transport.clone()).acquire(&attempt(scope())).await),
        MembershipSyncError::Incomplete
    );
    assert_eq!(transport.requests().len(), 10);
}

#[tokio::test]
async fn rate_limits_preserve_seconds_do_not_retry_and_errors_are_sanitized() {
    for status in [200, 429] {
        for seconds in ["7201", "4294967295"] {
            let transport = FakeTransport::new([MembershipHttpResponse::new(
                status,
                Some(seconds),
                br#"{"ok":false,"error":"ratelimited"}"#.to_vec(),
            )]);
            assert_eq!(
                error(source(transport.clone()).acquire(&attempt(scope())).await),
                MembershipSyncError::RateLimited {
                    retry_after_seconds: seconds.parse().unwrap()
                }
            );
            assert_eq!(transport.requests().len(), 1);
        }
    }
    let transport = FakeTransport::new([MembershipHttpResponse::new(429, None, Vec::new())]);
    assert_eq!(
        error(source(transport).acquire(&attempt(scope())).await),
        MembershipSyncError::Incomplete
    );
    for code in [
        "invalid_auth",
        "token_revoked",
        "token_expired",
        "account_inactive",
        "missing_scope",
        "not_in_channel",
        "no_permission",
        "channel_not_found",
        "team_access_not_granted",
    ] {
        let transport = FakeTransport::new([response(json!({"ok":false,"error":code}))]);
        assert_eq!(
            error(source(transport).acquire(&attempt(scope())).await),
            MembershipSyncError::Blocked
        );
    }
    for (status, expected) in [
        (401, MembershipSyncError::Blocked),
        (403, MembershipSyncError::Blocked),
        (302, MembershipSyncError::Unavailable),
        (500, MembershipSyncError::Unavailable),
    ] {
        let transport = FakeTransport::new([MembershipHttpResponse::new(
            status,
            None,
            b"synthetic-secret-canary".to_vec(),
        )]);
        assert_eq!(
            error(source(transport).acquire(&attempt(scope())).await),
            expected
        );
    }
    let transport = FakeTransport::new([response(
        json!({"ok":false,"error":"synthetic-secret-canary"}),
    )]);
    let failure = error(source(transport).acquire(&attempt(scope())).await);
    assert_eq!(failure, MembershipSyncError::Unavailable);
    assert!(!format!("{failure:?} {failure}").contains("synthetic-secret-canary"));
}

#[test]
fn response_and_token_boundaries_are_redacted_and_bounded() {
    let token = MembershipToken::from_secret("synthetic-secret-canary").unwrap();
    assert!(!format!("{token:?}").contains("synthetic-secret-canary"));
    for token in [
        "".to_owned(),
        "x".repeat(4097),
        "with space".to_owned(),
        "with\0control".to_owned(),
        "日本語".to_owned(),
    ] {
        assert!(matches!(
            MembershipToken::from_secret(token),
            Err(MembershipSyncError::Configuration)
        ));
    }
    let response =
        MembershipHttpResponse::new(200, None, b"synthetic-secret-canary".to_vec()).unwrap();
    assert!(!format!("{response:?}").contains("synthetic-secret-canary"));
    let request = MembershipRequest::ConversationMembers {
        channel_id: "CSYN1".into(),
        cursor: Some("synthetic-secret-canary".into()),
    };
    assert!(!format!("{request:?}").contains("synthetic-secret-canary"));
    assert!(!format!("{request:?}").contains("CSYN1"));
    assert!(matches!(
        MembershipHttpResponse::new(200, None, vec![0; MEMBERSHIP_MAX_RESPONSE_BYTES + 1]),
        Err(MembershipSyncError::Incomplete)
    ));
    assert!(matches!(
        MembershipHttpResponse::new(600, None, Vec::new()),
        Err(MembershipSyncError::Incomplete)
    ));
    let too_long = "1".repeat(21);
    for header in ["", "-1", "1.5", "tomorrow", " 7", "7\n", too_long.as_str()] {
        assert!(matches!(
            MembershipHttpResponse::new(429, Some(header), Vec::new()),
            Err(MembershipSyncError::Incomplete)
        ));
    }
    assert!(matches!(
        MembershipHttpResponse::new(429, Some("4294967296"), Vec::new()),
        Err(MembershipSyncError::Blocked)
    ));
}

struct NeverResponds;

#[async_trait]
impl MembershipHttpTransport for NeverResponds {
    async fn execute(&self, _request: MembershipRequest) -> Reply {
        std::future::pending().await
    }
}

#[tokio::test]
async fn whole_acquisition_deadline_cancels_an_unresponsive_transport() {
    let source = SlackMembershipSource::with_transport(
        &scope(),
        MembershipFetchLimits {
            timeout: Duration::from_millis(1),
            ..Default::default()
        },
        Arc::new(NeverResponds),
    )
    .unwrap();
    assert_eq!(
        error(source.acquire(&attempt(scope())).await),
        MembershipSyncError::Unavailable
    );
}
